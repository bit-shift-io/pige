//! Servo backend, as a client of the `pige-servo-helper` process.
//!
//! Servo cannot be linked into pige (its dependency graph collides with
//! pige's; see `rust/servo_helper/README.md`), so it runs as a long-lived
//! helper process spoken to over stdin/stdout. This side has no Servo
//! dependencies at all. A helper that errors, hangs or dies is killed and
//! started again on the next request, which also keeps a Servo crash out of
//! pige's own process.
//!
//! Protocol (lengths are little-endian u32):
//! request  = len + JSON `{width, scale, max_height}`, len + HTML bytes;
//! response = len + JSON `{ok, error?, css_width, css_height, pixel_width,
//!            pixel_height, truncated, links: [{x, y, width, height, href}]}`,
//!            len + raw RGBA8.

use std::io::{self, BufReader, BufWriter, Read, Write};
use std::path::PathBuf;
use std::process::{Child, ChildStdin, Command, Stdio};
use std::sync::mpsc::{self, Receiver, RecvTimeoutError};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::Duration;

use crate::{Engine, HtmlRenderer, LinkArea, RenderError, RenderRequest, RenderedPage};

/// File name of the helper binary.
pub const HELPER_NAME: &str = "pige-servo-helper";

/// Environment variable that overrides where the helper is found.
pub const HELPER_ENV: &str = "PIGE_SERVO_HELPER";

/// Longest a render may take once the helper is running.
const RENDER_TIMEOUT: Duration = Duration::from_secs(10);

/// Extra time for the first render of a fresh helper (Servo start-up).
const STARTUP_ALLOWANCE: Duration = Duration::from_secs(5);

/// Largest response frame accepted from the helper.
const MAX_FRAME: u32 = 512 * 1024 * 1024;

pub(crate) fn shared() -> Arc<dyn HtmlRenderer> {
    static SHARED: OnceLock<Arc<ServoClient>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            Arc::new(ServoClient {
                helper: Mutex::new(None),
            })
        })
        .clone()
}

struct ServoClient {
    helper: Mutex<Option<Helper>>,
}

/// A running helper process.
struct Helper {
    child: Child,
    stdin: BufWriter<ChildStdin>,
    /// Responses, decoded by the reader thread.
    responses: Receiver<io::Result<Response>>,
    /// No render has completed on this process yet.
    fresh: bool,
}

struct Response {
    header: Vec<u8>,
    rgba: Vec<u8>,
}

impl Drop for Helper {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

impl HtmlRenderer for ServoClient {
    fn engine(&self) -> Engine {
        Engine::Servo
    }

    fn render(&self, request: RenderRequest) -> Result<RenderedPage, RenderError> {
        let mut slot = self
            .helper
            .lock()
            .map_err(|_| RenderError::Failed("servo helper lock poisoned".into()))?;
        if slot.is_none() {
            *slot = Some(Helper::spawn()?);
        }
        let helper = slot.as_mut().expect("just set");
        match helper.render(&request) {
            Ok(page) => Ok(page),
            Err(HelperError::Render(message)) => Err(RenderError::Failed(message)),
            Err(HelperError::Broken(message)) => {
                // Unknown state: kill it; the next request starts a new one.
                *slot = None;
                log::warn!("servo helper: {message}; restarting it on the next render");
                Err(RenderError::Failed(format!(
                    "Servo helper failed: {message}"
                )))
            }
        }
    }
}

enum HelperError {
    /// The helper answered with an error; it is still usable.
    Render(String),
    /// I/O failure, timeout or garbage: the process must go.
    Broken(String),
}

impl Helper {
    fn spawn() -> Result<Self, RenderError> {
        let path = find_helper().ok_or_else(|| {
            RenderError::Failed(format!(
                "Servo helper not installed: put {HELPER_NAME} next to pige or on PATH, \
                 or set {HELPER_ENV}"
            ))
        })?;
        let mut child = Command::new(&path)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::inherit())
            .spawn()
            .map_err(|error| {
                RenderError::Failed(format!("could not start {}: {error}", path.display()))
            })?;
        let stdin = BufWriter::new(child.stdin.take().expect("piped stdin"));
        let stdout = child.stdout.take().expect("piped stdout");
        let (sender, responses) = mpsc::channel();
        std::thread::Builder::new()
            .name("servo-helper-reader".into())
            .spawn(move || {
                let mut stdout = BufReader::new(stdout);
                loop {
                    let response = read_response(&mut stdout);
                    let failed = response.is_err();
                    if sender.send(response).is_err() || failed {
                        return;
                    }
                }
            })
            .map_err(|error| RenderError::Failed(format!("servo helper reader: {error}")))?;
        log::info!("started servo helper {}", path.display());
        Ok(Self {
            child,
            stdin,
            responses,
            fresh: true,
        })
    }

    fn render(&mut self, request: &RenderRequest) -> Result<RenderedPage, HelperError> {
        let header = format!(
            "{{\"width\":{},\"scale\":{},\"max_height\":{}}}",
            request.width,
            if request.scale.is_finite() {
                request.scale
            } else {
                1.0
            },
            request.max_height
        );
        let broken = |error: io::Error| HelperError::Broken(error.to_string());
        write_frame(&mut self.stdin, header.as_bytes()).map_err(broken)?;
        write_frame(&mut self.stdin, request.html.as_bytes()).map_err(broken)?;
        self.stdin.flush().map_err(broken)?;

        let timeout = if self.fresh {
            RENDER_TIMEOUT + STARTUP_ALLOWANCE
        } else {
            RENDER_TIMEOUT
        };
        let response = match self.responses.recv_timeout(timeout) {
            Ok(Ok(response)) => response,
            Ok(Err(error)) => return Err(HelperError::Broken(error.to_string())),
            Err(RecvTimeoutError::Timeout) => {
                return Err(HelperError::Broken("timed out".into()));
            }
            Err(RecvTimeoutError::Disconnected) => {
                return Err(HelperError::Broken("the helper exited".into()));
            }
        };
        self.fresh = false;
        decode(response)
    }
}

/// `PIGE_SERVO_HELPER`, else next to the running executable, else PATH.
fn find_helper() -> Option<PathBuf> {
    if let Some(path) = std::env::var_os(HELPER_ENV) {
        let path = PathBuf::from(path);
        return path.is_file().then_some(path);
    }
    let file_name = format!("{HELPER_NAME}{}", std::env::consts::EXE_SUFFIX);
    if let Some(dir) = std::env::current_exe()
        .ok()
        .and_then(|exe| exe.parent().map(PathBuf::from))
    {
        let candidate = dir.join(&file_name);
        if candidate.is_file() {
            return Some(candidate);
        }
    }
    std::env::split_paths(&std::env::var_os("PATH")?)
        .map(|dir| dir.join(&file_name))
        .find(|candidate| candidate.is_file())
}

fn write_frame(output: &mut impl Write, bytes: &[u8]) -> io::Result<()> {
    let len = u32::try_from(bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "request too large"))?;
    output.write_all(&len.to_le_bytes())?;
    output.write_all(bytes)
}

fn read_frame(input: &mut impl Read) -> io::Result<Vec<u8>> {
    let mut len = [0u8; 4];
    input.read_exact(&mut len)?;
    let len = u32::from_le_bytes(len);
    if len > MAX_FRAME {
        return Err(io::Error::new(
            io::ErrorKind::InvalidData,
            "response frame too large",
        ));
    }
    let mut frame = vec![0u8; len as usize];
    input.read_exact(&mut frame)?;
    Ok(frame)
}

fn read_response(input: &mut impl Read) -> io::Result<Response> {
    let header = read_frame(input)?;
    let rgba = read_frame(input)?;
    Ok(Response { header, rgba })
}

fn decode(response: Response) -> Result<RenderedPage, HelperError> {
    let garbage = |what: &str| HelperError::Broken(format!("bad response from helper: {what}"));
    let text = std::str::from_utf8(&response.header).map_err(|_| garbage("not UTF-8"))?;
    let json = json::parse(text).map_err(|_| garbage("not JSON"))?;
    if json.get("ok").and_then(json::Value::as_bool) != Some(true) {
        let message = json
            .get("error")
            .and_then(json::Value::as_str)
            .unwrap_or("unknown error");
        return Err(HelperError::Render(format!("Servo: {message}")));
    }
    let int = |key: &str| {
        json.get(key)
            .and_then(json::Value::as_f64)
            .filter(|n| *n >= 0.0 && *n <= u32::MAX as f64)
            .map(|n| n as u32)
            .ok_or_else(|| garbage(key))
    };
    let (css_width, css_height) = (int("css_width")?, int("css_height")?);
    let (pixel_width, pixel_height) = (int("pixel_width")?, int("pixel_height")?);
    if response.rgba.len() as u64 != u64::from(pixel_width) * u64::from(pixel_height) * 4 {
        return Err(garbage("pixel buffer size"));
    }
    let links = json
        .get("links")
        .and_then(json::Value::as_array)
        .unwrap_or_default()
        .iter()
        .filter_map(|link| {
            let num = |key: &str| {
                link.get(key)
                    .and_then(json::Value::as_f64)
                    .map(|n| n as f32)
            };
            Some(LinkArea {
                x: num("x")?,
                y: num("y")?,
                width: num("width")?,
                height: num("height")?,
                href: link.get("href")?.as_str()?.to_owned(),
            })
        })
        .collect();
    Ok(RenderedPage {
        id: crate::next_page_id(),
        engine: Engine::Servo,
        css_width,
        css_height,
        pixel_width,
        pixel_height,
        rgba: response.rgba,
        links,
        truncated: json
            .get("truncated")
            .and_then(json::Value::as_bool)
            .unwrap_or(false),
    })
}

/// Just enough JSON to read the helper's replies, so this crate needs no
/// JSON dependency.
mod json {
    #[derive(Debug, Clone, PartialEq)]
    pub enum Value {
        Null,
        Bool(bool),
        Number(f64),
        String(String),
        Array(Vec<Value>),
        Object(Vec<(String, Value)>),
    }

    impl Value {
        pub fn get(&self, key: &str) -> Option<&Value> {
            match self {
                Value::Object(fields) => fields.iter().find(|(k, _)| k == key).map(|(_, v)| v),
                _ => None,
            }
        }

        pub fn as_bool(&self) -> Option<bool> {
            match self {
                Value::Bool(b) => Some(*b),
                _ => None,
            }
        }

        pub fn as_f64(&self) -> Option<f64> {
            match self {
                Value::Number(n) => Some(*n),
                _ => None,
            }
        }

        pub fn as_str(&self) -> Option<&str> {
            match self {
                Value::String(s) => Some(s),
                _ => None,
            }
        }

        pub fn as_array(&self) -> Option<&[Value]> {
            match self {
                Value::Array(items) => Some(items),
                _ => None,
            }
        }
    }

    pub struct Error;

    pub fn parse(text: &str) -> Result<Value, Error> {
        let mut parser = Parser {
            bytes: text.as_bytes(),
            pos: 0,
            depth: 0,
        };
        let value = parser.value()?;
        parser.whitespace();
        if parser.pos == parser.bytes.len() {
            Ok(value)
        } else {
            Err(Error)
        }
    }

    struct Parser<'a> {
        bytes: &'a [u8],
        pos: usize,
        depth: u32,
    }

    impl Parser<'_> {
        fn whitespace(&mut self) {
            while matches!(self.bytes.get(self.pos), Some(b' ' | b'\t' | b'\n' | b'\r')) {
                self.pos += 1;
            }
        }

        fn eat(&mut self, byte: u8) -> Result<(), Error> {
            self.whitespace();
            if self.bytes.get(self.pos) == Some(&byte) {
                self.pos += 1;
                Ok(())
            } else {
                Err(Error)
            }
        }

        fn literal(&mut self, word: &str, value: Value) -> Result<Value, Error> {
            if self.bytes[self.pos..].starts_with(word.as_bytes()) {
                self.pos += word.len();
                Ok(value)
            } else {
                Err(Error)
            }
        }

        fn value(&mut self) -> Result<Value, Error> {
            self.whitespace();
            self.depth += 1;
            if self.depth > 64 {
                return Err(Error);
            }
            let value = match self.bytes.get(self.pos).ok_or(Error)? {
                b'{' => self.object(),
                b'[' => self.array(),
                b'"' => self.string().map(Value::String),
                b't' => self.literal("true", Value::Bool(true)),
                b'f' => self.literal("false", Value::Bool(false)),
                b'n' => self.literal("null", Value::Null),
                _ => self.number(),
            };
            self.depth -= 1;
            value
        }

        fn object(&mut self) -> Result<Value, Error> {
            self.eat(b'{')?;
            let mut fields = Vec::new();
            self.whitespace();
            if self.bytes.get(self.pos) == Some(&b'}') {
                self.pos += 1;
                return Ok(Value::Object(fields));
            }
            loop {
                self.whitespace();
                let key = self.string()?;
                self.eat(b':')?;
                fields.push((key, self.value()?));
                self.whitespace();
                match self.bytes.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b'}') => {
                        self.pos += 1;
                        return Ok(Value::Object(fields));
                    }
                    _ => return Err(Error),
                }
            }
        }

        fn array(&mut self) -> Result<Value, Error> {
            self.eat(b'[')?;
            let mut items = Vec::new();
            self.whitespace();
            if self.bytes.get(self.pos) == Some(&b']') {
                self.pos += 1;
                return Ok(Value::Array(items));
            }
            loop {
                items.push(self.value()?);
                self.whitespace();
                match self.bytes.get(self.pos) {
                    Some(b',') => self.pos += 1,
                    Some(b']') => {
                        self.pos += 1;
                        return Ok(Value::Array(items));
                    }
                    _ => return Err(Error),
                }
            }
        }

        fn number(&mut self) -> Result<Value, Error> {
            let start = self.pos;
            while matches!(
                self.bytes.get(self.pos),
                Some(b'-' | b'+' | b'.' | b'e' | b'E' | b'0'..=b'9')
            ) {
                self.pos += 1;
            }
            std::str::from_utf8(&self.bytes[start..self.pos])
                .ok()
                .and_then(|s| s.parse().ok())
                .map(Value::Number)
                .ok_or(Error)
        }

        fn hex4(&mut self) -> Result<u32, Error> {
            let digits = self.bytes.get(self.pos..self.pos + 4).ok_or(Error)?;
            let digits = std::str::from_utf8(digits).map_err(|_| Error)?;
            let code = u32::from_str_radix(digits, 16).map_err(|_| Error)?;
            self.pos += 4;
            Ok(code)
        }

        fn string(&mut self) -> Result<String, Error> {
            if self.bytes.get(self.pos) != Some(&b'"') {
                return Err(Error);
            }
            self.pos += 1;
            let mut out = Vec::new();
            loop {
                let byte = *self.bytes.get(self.pos).ok_or(Error)?;
                self.pos += 1;
                match byte {
                    b'"' => return String::from_utf8(out).map_err(|_| Error),
                    b'\\' => {
                        let escape = *self.bytes.get(self.pos).ok_or(Error)?;
                        self.pos += 1;
                        let ch = match escape {
                            b'"' => '"',
                            b'\\' => '\\',
                            b'/' => '/',
                            b'b' => '\u{8}',
                            b'f' => '\u{c}',
                            b'n' => '\n',
                            b'r' => '\r',
                            b't' => '\t',
                            b'u' => {
                                let mut code = self.hex4()?;
                                if (0xD800..0xDC00).contains(&code)
                                    && self.bytes[self.pos..].starts_with(b"\\u")
                                {
                                    self.pos += 2;
                                    let low = self.hex4()?;
                                    if !(0xDC00..0xE000).contains(&low) {
                                        return Err(Error);
                                    }
                                    code = 0x10000 + ((code - 0xD800) << 10) + (low - 0xDC00);
                                }
                                char::from_u32(code).unwrap_or('\u{FFFD}')
                            }
                            _ => return Err(Error),
                        };
                        let mut buf = [0u8; 4];
                        out.extend_from_slice(ch.encode_utf8(&mut buf).as_bytes());
                    }
                    _ => out.push(byte),
                }
            }
        }
    }

    #[cfg(test)]
    mod tests {
        use super::*;

        #[test]
        fn parses_helper_reply() {
            let text = r#"{"ok":true,"css_width":600,"truncated":false,
                "links":[{"x":1.5,"y":-2e1,"width":3,"height":4,"href":"a\"b\u00e9\ud83d\ude00"}]}"#;
            let value = parse(text).ok().expect("parses");
            assert_eq!(value.get("ok").and_then(Value::as_bool), Some(true));
            assert_eq!(value.get("css_width").and_then(Value::as_f64), Some(600.0));
            let link = &value.get("links").and_then(Value::as_array).expect("links")[0];
            assert_eq!(link.get("y").and_then(Value::as_f64), Some(-20.0));
            assert_eq!(link.get("href").and_then(Value::as_str), Some("a\"bé😀"));
            assert!(parse("{\"ok\":tru}").is_err());
            assert!(parse("[1,]").is_err());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn missing_helper_is_reported() {
        // SAFETY: test-only; no other test in this crate reads this variable.
        unsafe { std::env::set_var(HELPER_ENV, "/nonexistent/pige-servo-helper") };
        let error = Helper::spawn().err().expect("no helper");
        assert!(
            error.to_string().contains("Servo helper not installed"),
            "{error}"
        );
        unsafe { std::env::remove_var(HELPER_ENV) };
    }
}
