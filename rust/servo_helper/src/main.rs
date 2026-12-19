//! `pige-servo-helper`: renders sanitized HTML mail with Servo for pige.
//!
//! A long-lived process driven over stdin/stdout, one request at a time.
//! Every integer is a little-endian u32 length prefix.
//!
//! Request:  len + JSON `{"width":u32,"scale":f32,"max_height":u32}`,
//!           len + HTML bytes (UTF-8).
//! Response: len + JSON `{"ok":bool,"error":str?,"css_width":u32,
//!           "css_height":u32,"pixel_width":u32,"pixel_height":u32,
//!           "truncated":bool,"links":[{"x","y","width","height","href"}]}`,
//!           len + raw RGBA8 (`pixel_width * pixel_height * 4` bytes, or 0
//!           on error).
//!
//! Logs go to stderr only (`RUST_LOG` filters them). The process exits
//! cleanly when stdin reaches EOF.

mod engine;

use std::fs::File;
use std::io::{self, BufReader, BufWriter, Read, Write};
use std::os::fd::FromRawFd;
use std::sync::mpsc;

use serde::{Deserialize, Serialize};

use engine::{Msg, RenderRequest, RenderedPage};

/// Largest request frame accepted (the HTML is capped by pige long before).
const MAX_FRAME: u32 = 256 * 1024 * 1024;

#[derive(Deserialize)]
struct Header {
    width: u32,
    scale: f32,
    max_height: u32,
}

#[derive(Serialize, Default)]
struct Reply {
    ok: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    error: Option<String>,
    css_width: u32,
    css_height: u32,
    pixel_width: u32,
    pixel_height: u32,
    truncated: bool,
    links: Vec<Link>,
}

#[derive(Serialize)]
struct Link {
    x: f32,
    y: f32,
    width: f32,
    height: f32,
    href: String,
}

fn main() {
    env_logger::Builder::from_env(env_logger::Env::default().default_filter_or("error"))
        .target(env_logger::Target::Stderr)
        .init();

    let output = match protocol_stdout() {
        Ok(output) => output,
        Err(error) => {
            eprintln!("pige-servo-helper: cannot set up stdout: {error}");
            std::process::exit(1);
        },
    };

    let (sender, receiver) = mpsc::channel();
    let waker = sender.clone();
    std::thread::Builder::new()
        .name("protocol".into())
        .spawn(move || serve(sender, output))
        .expect("spawn protocol thread");

    // Servo is not Send: it lives on the main thread.
    engine::run(receiver, waker);
}

/// Take stdout for the protocol alone. The original descriptor is
/// duplicated for our use and fd 1 is pointed at stderr, so anything a
/// native library prints cannot corrupt the frames.
fn protocol_stdout() -> io::Result<File> {
    unsafe extern "C" {
        fn dup(fd: i32) -> i32;
        fn dup2(old: i32, new: i32) -> i32;
    }
    // SAFETY: plain descriptor calls on the process's own stdio.
    unsafe {
        let private = dup(1);
        if private < 0 {
            return Err(io::Error::last_os_error());
        }
        if dup2(2, 1) < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(File::from_raw_fd(private))
    }
}

/// Read requests from stdin, hand them to the engine, write the replies.
fn serve(engine: mpsc::Sender<Msg>, output: File) {
    let mut input = BufReader::new(io::stdin().lock());
    let mut output = BufWriter::new(output);
    loop {
        let request = match read_request(&mut input) {
            Ok(Some(request)) => request,
            Ok(None) => break,
            Err(error) => {
                log::error!("bad request: {error}");
                break;
            },
        };
        let (reply, result) = mpsc::channel();
        if engine.send(Msg::Render(request, reply)).is_err() {
            break;
        }
        let result = result
            .recv()
            .unwrap_or_else(|_| Err(engine::RenderError::Failed("engine stopped".into())));
        if let Err(error) = write_reply(&mut output, result) {
            log::error!("cannot write reply: {error}");
            break;
        }
    }
    // EOF (or a broken pipe): shut Servo down and let main return.
    let (ack, done) = mpsc::channel();
    if engine.send(Msg::Shutdown(ack)).is_ok() {
        let _ = done.recv();
    }
}

fn read_frame(input: &mut impl Read) -> io::Result<Option<Vec<u8>>> {
    let mut len = [0u8; 4];
    match input.read_exact(&mut len) {
        Ok(()) => {},
        Err(error) if error.kind() == io::ErrorKind::UnexpectedEof => return Ok(None),
        Err(error) => return Err(error),
    }
    let len = u32::from_le_bytes(len);
    if len > MAX_FRAME {
        return Err(io::Error::new(io::ErrorKind::InvalidData, "frame too large"));
    }
    let mut frame = vec![0u8; len as usize];
    input.read_exact(&mut frame)?;
    Ok(Some(frame))
}

fn read_request(input: &mut impl Read) -> io::Result<Option<RenderRequest>> {
    let Some(header) = read_frame(input)? else {
        return Ok(None);
    };
    let header: Header = serde_json::from_slice(&header)
        .map_err(|error| io::Error::new(io::ErrorKind::InvalidData, error))?;
    let html = read_frame(input)?
        .ok_or_else(|| io::Error::new(io::ErrorKind::UnexpectedEof, "missing html frame"))?;
    Ok(Some(RenderRequest {
        html: String::from_utf8_lossy(&html).into_owned(),
        width: header.width,
        scale: header.scale,
        max_height: header.max_height,
    }))
}

fn write_frame(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidData, "frame too large"))?;
    output.write_all(&len.to_le_bytes())?;
    output.write_all(bytes)
}

fn write_reply(
    output: &mut impl Write,
    result: Result<RenderedPage, engine::RenderError>,
) -> io::Result<()> {
    let (reply, rgba) = match result {
        Ok(page) => (
            Reply {
                ok: true,
                error: None,
                css_width: page.css_width,
                css_height: page.css_height,
                pixel_width: page.pixel_width,
                pixel_height: page.pixel_height,
                truncated: page.truncated,
                links: page
                    .links
                    .into_iter()
                    .map(|link| Link {
                        x: link.x,
                        y: link.y,
                        width: link.width,
                        height: link.height,
                        href: link.href,
                    })
                    .collect(),
            },
            page.rgba,
        ),
        Err(error) => (
            Reply {
                error: Some(error.to_string()),
                ..Reply::default()
            },
            Vec::new(),
        ),
    };
    let json = serde_json::to_vec(&reply).map_err(io::Error::other)?;
    write_frame(output, &json)?;
    write_frame(output, &rgba)?;
    output.flush()
}
