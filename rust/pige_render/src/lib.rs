//! Pluggable renderers for HTML mail.
//!
//! Each engine paints already-sanitized, self-contained HTML (images inlined
//! as `data:` URIs by the caller) into an RGBA page. No engine is ever given
//! network access: whatever the page references remotely simply does not
//! load. Engines are compiled in by Cargo feature (`blitz`, `servo`), so a
//! build only pays for the ones it ships; [`available`] lists them.
//!
//! The API is blocking and engine work runs on each engine's own worker
//! thread; callers drive it from a background task, never the UI thread.

use std::sync::Arc;

#[cfg(feature = "blitz")]
mod blitz;
#[cfg(all(feature = "servo", not(target_os = "android")))]
mod servo;

/// A rendering engine pige can be built with.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Engine {
    Blitz,
    Servo,
}

impl Engine {
    /// The stable id stored in settings.
    pub fn id(self) -> &'static str {
        match self {
            Engine::Blitz => "blitz",
            Engine::Servo => "servo",
        }
    }

    pub fn from_id(id: &str) -> Option<Self> {
        match id {
            "blitz" => Some(Engine::Blitz),
            "servo" => Some(Engine::Servo),
            _ => None,
        }
    }

    pub fn label(self) -> &'static str {
        match self {
            Engine::Blitz => "Blitz",
            Engine::Servo => "Servo",
        }
    }
}

/// One page to render.
#[derive(Debug, Clone)]
pub struct RenderRequest {
    /// Sanitized, self-contained HTML.
    pub html: String,
    /// Layout width in CSS pixels.
    pub width: u32,
    /// Device pixels per CSS pixel; the page is rasterised at this density.
    pub scale: f32,
    /// Tallest page, in CSS pixels, before the rest is cut off.
    pub max_height: u32,
}

/// A link's box on the page, in CSS pixels from the page's top-left corner.
#[derive(Debug, Clone, PartialEq)]
pub struct LinkArea {
    pub x: f32,
    pub y: f32,
    pub width: f32,
    pub height: f32,
    pub href: String,
}

impl LinkArea {
    pub fn contains(&self, x: f32, y: f32) -> bool {
        x >= self.x && x <= self.x + self.width && y >= self.y && y <= self.y + self.height
    }
}

/// Identifies a rendered page for later hit testing.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub struct PageId(pub u64);

/// A rendered page: premultiplied-free RGBA8 rows, top to bottom.
#[derive(Clone)]
pub struct RenderedPage {
    pub id: PageId,
    pub engine: Engine,
    /// Size in CSS pixels (what the reader lays out).
    pub css_width: u32,
    pub css_height: u32,
    /// Size of `rgba` in device pixels.
    pub pixel_width: u32,
    pub pixel_height: u32,
    pub rgba: Vec<u8>,
    /// Link boxes the engine could measure. An engine may resolve more links
    /// on demand through [`HtmlRenderer::link_at`].
    pub links: Vec<LinkArea>,
    /// The page was taller than `max_height` and was cut off.
    pub truncated: bool,
}

impl std::fmt::Debug for RenderedPage {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("RenderedPage")
            .field("id", &self.id)
            .field("engine", &self.engine)
            .field("css", &(self.css_width, self.css_height))
            .field("pixels", &(self.pixel_width, self.pixel_height))
            .field("links", &self.links.len())
            .field("truncated", &self.truncated)
            .finish()
    }
}

#[derive(Debug, Clone, thiserror::Error)]
pub enum RenderError {
    #[error("the {0} engine is not part of this build")]
    Unavailable(&'static str),
    #[error("rendering failed: {0}")]
    Failed(String),
}

/// An HTML rendering engine.
pub trait HtmlRenderer: Send + Sync {
    fn engine(&self) -> Engine;

    /// Lay out and paint one page. Blocking.
    fn render(&self, request: RenderRequest) -> Result<RenderedPage, RenderError>;

    /// The link under a point (CSS pixels) of a page this renderer produced,
    /// if it still remembers the page. The default checks the page's
    /// measured link boxes, which the caller already has; engines that can
    /// hit-test their retained document override this.
    fn link_at(&self, _page: PageId, _x: f32, _y: f32) -> Option<String> {
        None
    }
}

/// The engines compiled into this build, in preference order.
pub fn available() -> Vec<Engine> {
    [
        (cfg!(feature = "blitz"), Engine::Blitz),
        (
            cfg!(all(feature = "servo", not(target_os = "android"))),
            Engine::Servo,
        ),
    ]
    .into_iter()
    .filter_map(|(built, engine)| built.then_some(engine))
    .collect()
}

/// The shared renderer for `engine`, started on first use. `None` when the
/// engine is not compiled in.
pub fn renderer(engine: Engine) -> Option<Arc<dyn HtmlRenderer>> {
    match engine {
        #[cfg(feature = "blitz")]
        Engine::Blitz => Some(blitz::shared()),
        #[cfg(all(feature = "servo", not(target_os = "android")))]
        Engine::Servo => Some(servo::shared()),
        #[allow(unreachable_patterns)]
        _ => None,
    }
}

/// Render with `engine`, or report that it is not part of this build.
pub fn render(engine: Engine, request: RenderRequest) -> Result<RenderedPage, RenderError> {
    renderer(engine)
        .ok_or(RenderError::Unavailable(engine.label()))?
        .render(request)
}

/// The link at a point of `page`: the page's measured link boxes first, then
/// the engine's own hit test.
pub fn link_at(page: &RenderedPage, x: f32, y: f32) -> Option<String> {
    if let Some(link) = page.links.iter().rev().find(|link| link.contains(x, y)) {
        return Some(link.href.clone());
    }
    renderer(page.engine)?.link_at(page.id, x, y)
}

/// A process-unique page id.
#[allow(dead_code)]
pub(crate) fn next_page_id() -> PageId {
    use std::sync::atomic::{AtomicU64, Ordering};
    static NEXT: AtomicU64 = AtomicU64::new(1);
    PageId(NEXT.fetch_add(1, Ordering::Relaxed))
}

/// Clamp a request to a raster the process can afford: at most
/// [`MAX_PIXELS`] device pixels, so a very long mail cannot allocate
/// gigabytes. Returns the CSS height to paint and whether it was cut.
#[allow(dead_code)]
pub(crate) fn clamp_height(
    max_height: u32,
    css_width: u32,
    scale: f32,
    content_height: f32,
) -> (u32, bool) {
    let scale = scale.max(0.1);
    let pixel_width = (css_width as f32 * scale).ceil().max(1.0);
    let budget = (MAX_PIXELS as f32 / pixel_width / scale).floor() as u32;
    let limit = max_height.min(budget).max(1);
    let wanted = content_height.ceil().max(1.0) as u32;
    (wanted.min(limit), wanted > limit)
}

/// Largest raster, in device pixels (about 160 MB of RGBA).
pub const MAX_PIXELS: u64 = 40_000_000;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn engine_ids_round_trip() {
        for engine in [Engine::Blitz, Engine::Servo] {
            assert_eq!(Engine::from_id(engine.id()), Some(engine));
        }
        assert_eq!(Engine::from_id("gecko"), None);
    }

    #[test]
    fn height_is_capped_by_pixel_budget() {
        let request = RenderRequest {
            html: String::new(),
            width: 1000,
            scale: 2.0,
            max_height: 1_000_000,
        };
        let (height, cut) =
            clamp_height(request.max_height, request.width, request.scale, 50_000.0);
        assert!(cut);
        assert!(u64::from(height) * 2 * 2000 <= MAX_PIXELS);
        assert_eq!(
            clamp_height(request.max_height, request.width, request.scale, 300.4),
            (301, false)
        );
    }
}
