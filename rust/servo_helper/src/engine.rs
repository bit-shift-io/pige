//! The Servo engine: one instance on the main thread, painted offscreen on
//! the CPU. Moved here from `pige_render` so Servo's dependency graph stays
//! out of pige's workspace (see README.md).
//!
//! Privacy: the page is served from a fixed internal URL by intercepting
//! that one load, and every other load except `data:` URIs is cancelled
//! before it reaches the network. The response also carries a CSP that
//! forbids scripts and remote subresources, as a second fence.
//!
//! Scripting: Servo 0.9 has no preference that turns the JS engine off, so
//! page scripts are blocked by the CSP (`script-src 'none'`). Measuring the
//! page (height, link boxes) uses the embedder's `evaluate_javascript`, which
//! CSP does not restrict.

use std::cell::{Cell, RefCell};
use std::collections::VecDeque;
use std::rc::Rc;
use std::sync::mpsc::{Receiver, RecvTimeoutError, Sender};
use std::time::{Duration, Instant};

use euclid::Scale;
use servo::{
    EventLoopWaker, JSValue, LoadStatus, RenderingContext, Servo, ServoBuilder,
    SoftwareRenderingContext, WebResourceLoad, WebResourceResponse, WebView, WebViewBuilder,
    WebViewDelegate,
};
use url::Url;

/// One page to render.
pub struct RenderRequest {
    pub html: String,
    /// Layout width in CSS pixels.
    pub width: u32,
    /// Device pixels per CSS pixel.
    pub scale: f32,
    /// Tallest page, in CSS pixels, before the rest is cut off.
    pub max_height: u32,
}

/// A link's box in CSS pixels from the page's top-left corner.
pub struct LinkArea {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub href: String,
}

/// A painted page: straight RGBA8 rows, top to bottom.
pub struct RenderedPage {
    pub css_width: u32,
    pub css_height: u32,
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rgba: Vec<u8>,
    pub links: Vec<LinkArea>,
    pub truncated: bool,
}

#[derive(Debug)]
pub enum RenderError {
    Failed(String),
}

impl std::fmt::Display for RenderError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        let RenderError::Failed(message) = self;
        f.write_str(message)
    }
}

/// Largest raster, in device pixels (about 160 MB of RGBA). Same budget as
/// `pige_render::MAX_PIXELS`.
const MAX_PIXELS: u64 = 40_000_000;

/// The CSS height to paint and whether the page was cut (mirrors
/// `pige_render::clamp_height`).
fn clamp_height(request: &RenderRequest, content_height: f32) -> (u32, bool) {
    let scale = request.scale.max(0.1);
    let pixel_width = (request.width as f32 * scale).ceil().max(1.0);
    let budget = (MAX_PIXELS as f32 / pixel_width / scale).floor() as u32;
    let limit = request.max_height.min(budget).max(1);
    let wanted = content_height.ceil().max(1.0) as u32;
    (wanted.min(limit), wanted > limit)
}

/// Longest a single render may take, load to readback. Kept under the
/// client's 10 s limit so a slow page is reported rather than killed.
const RENDER_TIMEOUT: Duration = Duration::from_secs(9);

/// Viewport height (CSS px) used while measuring, small so `scrollHeight`
/// reflects the content rather than the viewport.
const MEASURE_HEIGHT: u32 = 64;

/// Tallest viewport, in device pixels, painted in one go.
const TILE_PIXELS: u32 = 4096;

/// Origin the page is served from. `.invalid` can never resolve.
const PAGE_ORIGIN: &str = "https://pige.invalid/";

/// Belt-and-braces policy sent with the page: no scripts, nothing remote.
const CSP: &str = "default-src 'none'; img-src data:; style-src 'unsafe-inline' data:; \
                   font-src data:; media-src data:; script-src 'none'; object-src 'none'; \
                   frame-src 'none'; form-action 'none'; base-uri 'none'";

/// Collects page height and every link's client rects as nested arrays.
/// Hrefs are returned as written (relative ones would otherwise resolve
/// against the internal page URL).
const MEASURE_JS: &str = r#"(function () {
  var d = document.documentElement, b = document.body;
  var h = Math.max(d ? d.scrollHeight : 0, b ? b.scrollHeight : 0,
                   d ? d.getBoundingClientRect().height : 0);
  var sx = window.scrollX || 0, sy = window.scrollY || 0;
  var out = [];
  var links = document.querySelectorAll('a[href]');
  for (var i = 0; i < links.length; i++) {
    var a = links[i], href = (a.getAttribute('href') || '').trim();
    var rects = a.getClientRects();
    for (var j = 0; j < rects.length; j++) {
      var r = rects[j];
      if (r.width > 0 && r.height > 0) out.push([r.left + sx, r.top + sy, r.width, r.height, href]);
    }
  }
  return [h, out];
})()"#;

pub enum Msg {
    Render(RenderRequest, Sender<Result<RenderedPage, RenderError>>),
    /// Servo asked for its event loop to be spun.
    Wake,
    /// The process is exiting: drop Servo, then acknowledge.
    Shutdown(Sender<()>),
}

#[derive(Clone)]
pub struct Waker(pub Sender<Msg>);

impl EventLoopWaker for Waker {
    fn clone_box(&self) -> Box<dyn EventLoopWaker> {
        Box::new(self.clone())
    }

    fn wake(&self) {
        let _ = self.0.send(Msg::Wake);
    }
}

struct Worker {
    servo: Servo,
    context: Rc<SoftwareRenderingContext>,
    receiver: Receiver<Msg>,
    /// Renders that arrived while another was in progress.
    queued: VecDeque<(RenderRequest, Sender<Result<RenderedPage, RenderError>>)>,
    /// Set when a shutdown arrives; the worker stops at the next chance.
    shutdown: Option<Sender<()>>,
    next_page: Cell<u64>,
}

/// Run Servo on this thread until a `Shutdown` arrives or every sender is
/// gone. `waker` is a sender on the same channel, for Servo's wake-ups.
pub fn run(receiver: Receiver<Msg>, waker: Sender<Msg>) {
    let mut engine = match start(receiver, waker) {
        Ok(engine) => engine,
        Err((receiver, error)) => {
            log::error!("servo failed to start: {error}");
            // Answer every request with the start-up error.
            while let Ok(msg) = receiver.recv() {
                match msg {
                    Msg::Render(_, reply) => {
                        let _ = reply.send(Err(RenderError::Failed(error.clone())));
                    },
                    Msg::Shutdown(ack) => {
                        let _ = ack.send(());
                        return;
                    },
                    Msg::Wake => {},
                }
            }
            return;
        },
    };

    loop {
        if let Some(ack) = engine.shutdown.take() {
            for (_, reply) in engine.queued.drain(..) {
                let _ = reply.send(Err(RenderError::Failed("servo is shutting down".into())));
            }
            // Dropping Servo runs its shutdown handshake. The rendering
            // context is leaked on purpose: after Servo's painter has gone,
            // surfman asserts while destroying the surface, and the process
            // is exiting anyway.
            let Worker { servo, context, .. } = engine;
            drop(servo);
            std::mem::forget(context);
            let _ = ack.send(());
            return;
        }
        if let Some((request, reply)) = engine.queued.pop_front() {
            let result = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                engine.render(request)
            }))
            .unwrap_or_else(|_| Err(RenderError::Failed("servo panicked".into())));
            let _ = reply.send(result);
            continue;
        }
        match engine.receiver.recv() {
            Ok(Msg::Render(request, reply)) => engine.queued.push_back((request, reply)),
            Ok(Msg::Wake) => engine.servo.spin_event_loop(),
            Ok(Msg::Shutdown(ack)) => engine.shutdown = Some(ack),
            Err(_) => return,
        }
    }
}

fn start(
    receiver: Receiver<Msg>,
    waker: Sender<Msg>,
) -> Result<Worker, (Receiver<Msg>, String)> {
    let context = match SoftwareRenderingContext::new(dpi::PhysicalSize::new(600, MEASURE_HEIGHT))
    {
        Ok(context) => Rc::new(context),
        Err(error) => {
            return Err((
                receiver,
                format!("software rendering context: {error:?}"),
            ));
        },
    };
    if let Err(error) = context.make_current() {
        return Err((receiver, format!("make rendering context current: {error:?}")));
    }

    let mut prefs = servo::Preferences::default();
    // Nothing may leave the machine; interception cancels loads anyway, but
    // keep the network stack from caching or proxying.
    prefs.network_http_proxy_uri = String::new();
    prefs.network_https_proxy_uri = String::new();
    prefs.network_http_cache_disabled = true;
    prefs.js_wasm_enabled = false;
    prefs.js_asmjs_enabled = false;

    let servo = ServoBuilder::default()
        .preferences(prefs)
        .event_loop_waker(Box::new(Waker(waker)))
        .build();
    servo.set_delegate(Rc::new(ServoDelegate));

    Ok(Worker {
        servo,
        context,
        receiver,
        queued: VecDeque::new(),
        shutdown: None,
        next_page: Cell::new(1),
    })
}

/// Serves the one page and refuses everything else.
struct Delegate {
    page_url: Url,
    html: RefCell<Option<Vec<u8>>>,
    crashed: RefCell<Option<String>>,
}

impl WebViewDelegate for Delegate {
    fn load_web_resource(&self, _webview: WebView, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        if url == self.page_url {
            let body = self.html.borrow().clone().unwrap_or_default();
            let mut headers = http::HeaderMap::new();
            headers.insert(
                http::header::CONTENT_TYPE,
                http::HeaderValue::from_static("text/html; charset=utf-8"),
            );
            headers.insert(
                http::header::CONTENT_SECURITY_POLICY,
                http::HeaderValue::from_static(CSP),
            );
            let mut intercepted = load.intercept(WebResourceResponse::new(url).headers(headers));
            intercepted.send_body_data(body);
            intercepted.finish();
        } else if url.scheme() == "data" {
            // Inline content: let Servo decode it (dropping `load` means
            // "do not intercept").
        } else {
            log::debug!("servo: blocked {url}");
            load.intercept(WebResourceResponse::new(url)).cancel();
        }
    }

    fn notify_new_frame_ready(&self, webview: WebView) {
        webview.paint();
    }

    fn notify_crashed(&self, _webview: WebView, reason: String, _backtrace: Option<String>) {
        *self.crashed.borrow_mut() = Some(reason);
    }
}

/// Loads that happen outside any webview (none expected) are refused too.
struct ServoDelegate;

impl servo::ServoDelegate for ServoDelegate {
    fn load_web_resource(&self, load: WebResourceLoad) {
        let url = load.request().url.clone().into_url();
        if url.scheme() != "data" {
            load.intercept(WebResourceResponse::new(url)).cancel();
        }
    }
}

impl Worker {
    /// Spin Servo until `done` returns true or the deadline passes. Render
    /// requests that arrive meanwhile are queued.
    fn spin_until(&mut self, deadline: Instant, mut done: impl FnMut() -> bool) -> bool {
        loop {
            self.servo.spin_event_loop();
            if done() {
                return true;
            }
            if self.shutdown.is_some() {
                return false;
            }
            let now = Instant::now();
            if now >= deadline {
                return false;
            }
            // Wake-ups arrive on the channel; the short cap keeps us polling
            // even if Servo forgets to wake us.
            let wait = (deadline - now).min(Duration::from_millis(5));
            match self.receiver.recv_timeout(wait) {
                Ok(Msg::Render(request, reply)) => self.queued.push_back((request, reply)),
                Ok(Msg::Shutdown(ack)) => self.shutdown = Some(ack),
                Ok(Msg::Wake) | Err(RecvTimeoutError::Timeout) => {},
                Err(RecvTimeoutError::Disconnected) => return false,
            }
        }
    }

    fn evaluate(
        &mut self,
        webview: &WebView,
        deadline: Instant,
        script: &str,
    ) -> Result<JSValue, RenderError> {
        let slot: Rc<RefCell<Option<Result<JSValue, String>>>> = Rc::default();
        let callback_slot = slot.clone();
        webview.evaluate_javascript(script, move |result| {
            *callback_slot.borrow_mut() = Some(result.map_err(|error| format!("{error:?}")));
        });
        if !self.spin_until(deadline, || slot.borrow().is_some()) {
            return Err(RenderError::Failed("servo timed out evaluating the page".into()));
        }
        slot.take()
            .expect("checked above")
            .map_err(|error| RenderError::Failed(format!("servo script error: {error}")))
    }

    fn screenshot(
        &mut self,
        webview: &WebView,
        deadline: Instant,
    ) -> Result<servo::RgbaImage, RenderError> {
        let shot: Rc<RefCell<Option<Result<servo::RgbaImage, String>>>> = Rc::default();
        let shot_slot = shot.clone();
        webview.take_screenshot(None, move |result| {
            *shot_slot.borrow_mut() = Some(result.map_err(|error| format!("{error:?}")));
        });
        if !self.spin_until(deadline, || shot.borrow().is_some()) {
            return Err(RenderError::Failed("servo timed out painting the page".into()));
        }
        shot.take()
            .expect("checked above")
            .map_err(|error| RenderError::Failed(format!("servo screenshot failed: {error}")))
    }

    fn render(&mut self, request: RenderRequest) -> Result<RenderedPage, RenderError> {
        let deadline = Instant::now() + RENDER_TIMEOUT;
        let scale = request.scale.max(0.1);
        let width = request.width.max(1);
        let pixel_width = (width as f32 * scale).ceil().max(1.0) as u32;
        let device_height = |css: u32| ((css as f32 * scale).ceil() as u32).max(1);

        let n = self.next_page.get();
        self.next_page.set(n + 1);
        let page_url = Url::parse(&format!("{PAGE_ORIGIN}message/{n}")).expect("valid url");
        let delegate = Rc::new(Delegate {
            page_url: page_url.clone(),
            html: RefCell::new(Some(request.html.into_bytes())),
            crashed: RefCell::new(None),
        });
        let webview = WebViewBuilder::new(&self.servo, self.context.clone())
            .delegate(delegate.clone())
            .hidpi_scale_factor(Scale::new(scale))
            .url(page_url)
            .build();
        webview.resize(dpi::PhysicalSize::new(pixel_width, device_height(MEASURE_HEIGHT)));
        webview.show();

        let loaded = self.spin_until(deadline, || {
            delegate.crashed.borrow().is_some()
                || (matches!(webview.load_status(), LoadStatus::Complete)
                    && webview.url().as_ref() == Some(&delegate.page_url))
        });
        if let Some(reason) = delegate.crashed.borrow().clone() {
            return Err(RenderError::Failed(format!("servo crashed: {reason}")));
        }
        if !loaded {
            return Err(RenderError::Failed("servo timed out loading the page".into()));
        }

        let (content_height, mut links) = parse_measure(self.evaluate(&webview, deadline, MEASURE_JS)?)?;
        let (css_height, truncated) = clamp_height(
            &RenderRequest {
                html: String::new(),
                width,
                scale,
                max_height: request.max_height,
            },
            content_height,
        );
        let pixel_height = device_height(css_height);

        // GL surfaces have a maximum size (llvmpipe: 16384 px), so a tall
        // page is painted as a series of viewport-sized tiles, scrolling the
        // document between them.
        let tile_css = ((TILE_PIXELS as f32 / scale).floor() as u32).clamp(1, css_height);
        webview.resize(dpi::PhysicalSize::new(pixel_width, device_height(tile_css)));
        if tile_css != MEASURE_HEIGHT {
            // Measure the links again at the viewport they are painted in
            // (`vh` units and `min-height: 100%` depend on it).
            links = parse_measure(self.evaluate(&webview, deadline, MEASURE_JS)?)?.1;
        }
        let row_bytes = pixel_width as usize * 4;
        let mut rgba = vec![255u8; row_bytes * pixel_height as usize];
        let mut y = 0;
        while y < css_height {
            let scrolled = if y == 0 {
                0.0
            } else {
                let script = format!("window.scrollTo(0, {y}); window.scrollY");
                number(&self.evaluate(&webview, deadline, &script)?).unwrap_or(0.0)
            };
            let image = self.screenshot(&webview, deadline)?;
            let (image_width, image_height) = image.dimensions();
            let raw = image.into_raw();
            let first = (y as f32 * scale).round() as usize;
            let last = (((y + tile_css) as f32 * scale).round() as usize).min(pixel_height as usize);
            // Where row `first` sits in this screenshot: scrolling stops at
            // the end of the document, so the last tile may overlap.
            let skip = ((y as f32 - scrolled) * scale).round().max(0.0) as usize;
            let copy_bytes = row_bytes.min(image_width as usize * 4);
            for row in first..last {
                let src_row = skip + (row - first);
                if src_row >= image_height as usize {
                    break;
                }
                let src = src_row * image_width as usize * 4;
                let dst = row * row_bytes;
                rgba[dst..dst + copy_bytes].copy_from_slice(&raw[src..src + copy_bytes]);
            }
            y += tile_css;
        }

        links.retain(|link| link.y < css_height as f32);
        drop(webview);
        // Let Servo process the close before the next request.
        self.servo.spin_event_loop();

        Ok(RenderedPage {
            css_width: width,
            css_height,
            pixel_width,
            pixel_height,
            rgba,
            links,
            truncated,
        })
    }
}

fn number(value: &JSValue) -> Option<f32> {
    match value {
        JSValue::Number(n) if n.is_finite() => Some(*n as f32),
        _ => None,
    }
}

fn parse_measure(value: JSValue) -> Result<(f32, Vec<LinkArea>), RenderError> {
    let bad = || RenderError::Failed("servo returned an unexpected measurement".into());
    let JSValue::Array(parts) = value else {
        return Err(bad());
    };
    let [height, links] = parts.as_slice() else {
        return Err(bad());
    };
    let height = number(height).ok_or_else(bad)?;
    let JSValue::Array(links) = links else {
        return Err(bad());
    };
    let links = links
        .iter()
        .filter_map(|link| {
            let JSValue::Array(fields) = link else {
                return None;
            };
            let [x, y, w, h, JSValue::String(href)] = fields.as_slice() else {
                return None;
            };
            Some(LinkArea {
                x: number(x)?,
                y: number(y)?,
                width: number(w)?,
                height: number(h)?,
                href: href.clone(),
            })
        })
        .collect();
    Ok((height, links))
}
