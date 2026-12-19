//! The Blitz engine: Stylo for CSS, Taffy for layout, Parley for text and
//! vello_cpu for rasterising. No network provider is installed, so nothing
//! the page references remotely is ever fetched.
//!
//! Blitz documents are not shared across threads, so one worker thread owns
//! them. It keeps the last few documents so a click can be hit-tested against
//! the real layout (inline links have no box of their own to precompute).

use std::collections::VecDeque;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex, OnceLock};

use anyrender::{PaintScene as _, render_to_buffer};
use anyrender_vello_cpu::VelloCpuImageRenderer;
use blitz_dom::{BaseDocument, DocumentConfig, Node};
use blitz_html::HtmlDocument;
use blitz_paint::paint_scene;
use blitz_traits::shell::{ColorScheme, Viewport};

use crate::{
    Engine, HtmlRenderer, LinkArea, PageId, RenderError, RenderRequest, RenderedPage, clamp_height,
    next_page_id,
};

/// Documents kept for hit testing.
const RETAINED: usize = 6;

enum Job {
    Render(RenderRequest, Sender<Result<RenderedPage, RenderError>>),
    Hit(PageId, f32, f32, Sender<Option<String>>),
}

pub(crate) struct BlitzRenderer {
    jobs: Mutex<Sender<Job>>,
}

pub(crate) fn shared() -> Arc<dyn HtmlRenderer> {
    static SHARED: OnceLock<Arc<BlitzRenderer>> = OnceLock::new();
    SHARED
        .get_or_init(|| {
            let (sender, receiver) = mpsc::channel();
            std::thread::Builder::new()
                .name("pige-blitz".to_string())
                .spawn(move || worker(receiver))
                .expect("spawn the Blitz worker");
            Arc::new(BlitzRenderer {
                jobs: Mutex::new(sender),
            })
        })
        .clone()
}

impl BlitzRenderer {
    fn send(&self, job: Job) -> bool {
        self.jobs
            .lock()
            .map(|jobs| jobs.send(job).is_ok())
            .unwrap_or(false)
    }
}

impl HtmlRenderer for BlitzRenderer {
    fn engine(&self) -> Engine {
        Engine::Blitz
    }

    fn render(&self, request: RenderRequest) -> Result<RenderedPage, RenderError> {
        let (reply, result) = mpsc::channel();
        if !self.send(Job::Render(request, reply)) {
            return Err(RenderError::Failed("the Blitz worker stopped".to_string()));
        }
        result
            .recv()
            .unwrap_or_else(|_| Err(RenderError::Failed("the Blitz worker stopped".to_string())))
    }

    fn link_at(&self, page: PageId, x: f32, y: f32) -> Option<String> {
        let (reply, result) = mpsc::channel();
        if !self.send(Job::Hit(page, x, y, reply)) {
            return None;
        }
        result.recv().ok().flatten()
    }
}

fn worker(jobs: Receiver<Job>) {
    // One font context for the worker: scanning system fonts per document
    // would dominate render time.
    let fonts = parley_fonts();
    let mut retained: VecDeque<(PageId, HtmlDocument)> = VecDeque::new();
    while let Ok(job) = jobs.recv() {
        match job {
            Job::Render(request, reply) => {
                // A panic inside a beta engine must not take the worker (and
                // every later render) down with it.
                let fonts = fonts.clone();
                let outcome = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    render_page(&request, fonts)
                }));
                let result = match outcome {
                    Ok(Ok((page, document))) => {
                        retained.push_back((page.id, document));
                        while retained.len() > RETAINED {
                            retained.pop_front();
                        }
                        Ok(page)
                    }
                    Ok(Err(error)) => Err(error),
                    Err(_) => Err(RenderError::Failed("the Blitz engine panicked".to_string())),
                };
                let _ = reply.send(result);
            }
            Job::Hit(page, x, y, reply) => {
                let link = retained
                    .iter()
                    .find(|(id, _)| *id == page)
                    .and_then(|(_, document)| {
                        std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                            link_under(document, x, y)
                        }))
                        .ok()
                        .flatten()
                    });
                let _ = reply.send(link);
            }
        }
    }
}

fn parley_fonts() -> Option<blitz_dom::FontContext> {
    std::panic::catch_unwind(blitz_dom::FontContext::default).ok()
}

/// Widest layout a page is widened to when its content overflows the
/// requested width (fixed 600–800 px newsletter tables, mostly).
const MAX_FIT_WIDTH: u32 = 1280;

/// The width HTML mail is designed for on desktop.
const DESKTOP_MAIL_WIDTH: u32 = 600;

fn render_page(
    request: &RenderRequest,
    fonts: Option<blitz_dom::FontContext>,
) -> Result<(RenderedPage, HtmlDocument), RenderError> {
    let css_width = request.width.clamp(120, 4096);
    let scale = request.scale.clamp(0.5, 4.0);
    // Responsive mail (it has `@media` rules) is laid out at the desktop
    // width it is designed for: its phone rules turn tables into stacked
    // blocks, which Blitz's table layout cannot follow, and the result was
    // collapsed or cut-off pages. The viewer scales it down to fit.
    let first_width = if request.html.contains("@media") {
        css_width.max(DESKTOP_MAIL_WIDTH)
    } else {
        css_width
    };
    let document = layout_document(request, first_width, scale, fonts.clone());
    // Like a mobile browser: content wider than the viewport is laid out at
    // its own width and the viewer scales the page down to fit.
    let content = page_width(&document).ceil() as u32;
    let wide = if content > first_width + 1 && first_width < MAX_FIT_WIDTH {
        content.min(MAX_FIT_WIDTH)
    } else {
        first_width
    };
    if wide > css_width {
        // The page is shown scaled down by `css_width / wide`; paint at that
        // resolution plus zoom headroom, but never past the full screen
        // scale, which would spend memory on pixels nobody sees.
        let fit = css_width as f32 / wide as f32;
        drop(document);
        let probe = layout_document(request, wide, (scale * fit).max(1.0), fonts.clone());
        let zoom_scale = zoom_headroom_scale(wide, page_height(&probe), (scale * fit).max(1.0))
            .min(scale)
            .max(1.0);
        drop(probe);
        let document = layout_document(request, wide, zoom_scale, fonts);
        return paint_page(request, wide, zoom_scale, document);
    }
    // Paint with room to pinch-zoom before text turns soft, when the page is
    // small enough to afford it.
    let zoom_scale = zoom_headroom_scale(css_width, page_height(&document), scale);
    if zoom_scale > scale + 0.01 {
        drop(document);
        let document = layout_document(request, css_width, zoom_scale, fonts);
        return paint_page(request, css_width, zoom_scale, document);
    }
    paint_page(request, css_width, scale, document)
}

/// How much sharper than the screen a page is painted, so pinch zoom up to
/// this factor stays crisp.
const ZOOM_HEADROOM: f32 = 2.0;

/// Device pixels a page may spend on zoom headroom (about 48 MB of RGBA);
/// longer pages get less headroom rather than being cut short.
const ZOOM_PIXEL_BUDGET: f32 = 12_000_000.0;

/// The paint scale for a `css_width` × `css_height` page shown at `scale`:
/// up to [`ZOOM_HEADROOM`] times sharper within [`ZOOM_PIXEL_BUDGET`], and
/// never below `scale` itself.
fn zoom_headroom_scale(css_width: u32, css_height: f32, scale: f32) -> f32 {
    let area = (css_width as f32 * css_height.max(1.0)).max(1.0);
    let affordable = (ZOOM_PIXEL_BUDGET / area).sqrt();
    (scale * ZOOM_HEADROOM).min(affordable).min(4.0).max(scale)
}

fn layout_document(
    request: &RenderRequest,
    css_width: u32,
    scale: f32,
    fonts: Option<blitz_dom::FontContext>,
) -> HtmlDocument {
    let pixel_width = (css_width as f32 * scale).round().max(1.0) as u32;
    let viewport_height = (1_000.0 * scale) as u32;

    let mut document = HtmlDocument::from_markup(
        &request.html,
        DocumentConfig {
            viewport: Some(Viewport::new(
                pixel_width,
                viewport_height,
                scale,
                ColorScheme::Light,
            )),
            // No network: remote resources never load.
            net_provider: None,
            font_ctx: fonts,
            ..Default::default()
        },
    );
    document.resolve_at_time_origin();
    document
}

fn paint_page(
    request: &RenderRequest,
    css_width: u32,
    scale: f32,
    mut document: HtmlDocument,
) -> Result<(RenderedPage, HtmlDocument), RenderError> {
    let pixel_width = (css_width as f32 * scale).round().max(1.0) as u32;
    let content_height = page_height(&document);
    let (css_height, truncated) =
        clamp_height(request.max_height, css_width, scale, content_height);
    let pixel_height = (css_height as f32 * scale).ceil().max(1.0) as u32;

    let rgba = render_to_buffer::<VelloCpuImageRenderer, _>(
        |scene| {
            scene.fill(
                peniko::Fill::NonZero,
                Default::default(),
                peniko::Color::WHITE,
                Default::default(),
                &kurbo::Rect::new(0.0, 0.0, pixel_width as f64, pixel_height as f64),
                anyrender::AntiAliasing::Enabled,
            );
            // The device scale is already in the document's viewport;
            // `paint_scene`'s factor is an extra visual zoom on top of it,
            // so passing the scale again drew everything at scale squared
            // and cropped it.
            paint_scene(scene, &mut document, 1.0, pixel_width, pixel_height, 0, 0);
        },
        pixel_width,
        pixel_height,
    );
    if rgba.len() != (pixel_width as usize) * (pixel_height as usize) * 4 {
        return Err(RenderError::Failed(
            "the Blitz raster had an unexpected size".to_string(),
        ));
    }

    let page = RenderedPage {
        id: next_page_id(),
        engine: Engine::Blitz,
        css_width,
        css_height,
        pixel_width,
        pixel_height,
        rgba,
        links: block_links(&document, css_height as f32),
        truncated,
    };
    Ok((page, document))
}

/// The right edge of the widest laid-out box, in CSS pixels.
fn page_width(document: &BaseDocument) -> f32 {
    // Text can spill past its element's box; the root's scrollable overflow
    // covers that.
    let root = document.root_element().final_layout();
    let mut width = root.size.width + root.scroll_width();
    document.visit(|_, node| {
        if node.element_data().is_none() {
            return;
        }
        let size = node.final_layout().size;
        if size.width > 0.0 && size.height > 0.0 {
            width = width.max(node.absolute_position(0.0, 0.0).x + size.width);
        }
    });
    width
}

/// The laid-out height of the document in CSS pixels: the lowest edge of
/// any element, not just the root's box. Mail often overflows its root
/// (fixed heights, floats, positioned blocks), and measuring only the root
/// cut such messages off part-way.
fn page_height(document: &BaseDocument) -> f32 {
    let root = document.root_element().final_layout();
    let mut height = root.size.height + root.scroll_height();
    document.visit(|_, node| {
        if node.element_data().is_none() {
            return;
        }
        let size = node.final_layout().size;
        if size.width > 0.0 && size.height > 0.0 {
            height = height.max(node.absolute_position(0.0, 0.0).y + size.height);
        }
    });
    height.max(1.0)
}

fn is_tag(node: &Node, tag: &str) -> bool {
    node.element_data()
        .is_some_and(|element| &*element.name.local == tag)
}

fn href(node: &Node) -> Option<String> {
    node.attrs()?
        .iter()
        .find(|attribute| &*attribute.name.local == "href")
        .map(|attribute| attribute.value.trim().to_string())
        .filter(|href| !href.is_empty())
}

/// Boxes of links that have their own layout box (block or inline-block
/// anchors, typically buttons). Inline text links are resolved on click by
/// [`link_under`].
fn block_links(document: &BaseDocument, max_height: f32) -> Vec<LinkArea> {
    let mut links = Vec::new();
    document.visit(|_, node| {
        if !is_tag(node, "a") {
            return;
        }
        let Some(href) = href(node) else { return };
        let size = node.final_layout().size;
        if size.width <= 0.0 || size.height <= 0.0 {
            return;
        }
        let origin = node.absolute_position(0.0, 0.0);
        if origin.y > max_height {
            return;
        }
        links.push(LinkArea {
            x: origin.x,
            y: origin.y,
            width: size.width,
            height: size.height,
            href,
        });
    });
    links
}

/// The `href` of the nearest anchor at or above the node under a point.
fn link_under(document: &BaseDocument, x: f32, y: f32) -> Option<String> {
    let hit = document.hit(x, y)?;
    let mut current = document.get_node(hit.node_id);
    while let Some(node) = current {
        if is_tag(node, "a")
            && let Some(href) = href(node)
        {
            return Some(href);
        }
        current = node.parent.and_then(|parent| document.get_node(parent));
    }
    None
}

#[cfg(test)]
mod tests {

    #[test]
    fn zoom_headroom_doubles_short_pages_and_shrinks_for_long_ones() {
        assert_eq!(super::zoom_headroom_scale(400, 800.0, 1.5), 3.0);
        let long = super::zoom_headroom_scale(400, 20_000.0, 2.5);
        assert_eq!(long, 2.5, "a long page keeps the screen scale");
        let middle = super::zoom_headroom_scale(400, 3_000.0, 2.5);
        assert!(middle > 2.5 && middle < 5.0);
    }
    use super::*;

    const MAIL: &str = r#"<html><body style="margin:0">
        <table width="100%" cellpadding="0" cellspacing="0"><tr><td style="padding:20px">
        <p style="font-size:16px">Hello, read <a href="https://example.com/inline">this inline link</a> now.</p>
        <a href="https://example.com/button" style="display:block;width:200px;height:40px;background:#1a73e8;color:#fff">Button</a>
        </td></tr></table></body></html>"#;

    fn request() -> RenderRequest {
        RenderRequest {
            html: MAIL.to_string(),
            width: 500,
            scale: 1.0,
            max_height: 10_000,
        }
    }

    #[test]
    fn renders_a_page_with_links() {
        let renderer = shared();
        let page = renderer.render(request()).expect("render");
        assert_eq!(page.css_width, 500);
        assert!(page.css_height > 50, "page height {}", page.css_height);
        assert_eq!(
            page.rgba.len(),
            (page.pixel_width * page.pixel_height * 4) as usize
        );
        // Something other than the white background was painted.
        assert!(page.rgba.chunks(4).any(|px| px[0] < 200));

        let button = page
            .links
            .iter()
            .find(|link| link.href.ends_with("/button"))
            .expect("the block link has a box");
        let (cx, cy) = (button.x + 10.0, button.y + 10.0);
        assert_eq!(
            crate::link_at(&page, cx, cy).as_deref(),
            Some("https://example.com/button")
        );
        assert_eq!(crate::link_at(&page, 490.0, 5.0), None);
    }

    #[test]
    fn inline_text_links_resolve_on_click() {
        let renderer = shared();
        let page = renderer.render(request()).expect("render");
        let found = (0..40).any(|row| {
            (0..100).any(|column| {
                let (x, y) = (column as f32 * 4.0, 20.0 + row as f32 * 2.0);
                crate::link_at(&page, x, y).as_deref() == Some("https://example.com/inline")
            })
        });
        assert!(found, "the inline link is found by hit testing");
    }

    #[test]
    fn fixed_width_content_widens_the_layout() {
        let renderer = shared();
        let page = renderer
            .render(RenderRequest {
                html: "<html><body style=\"margin:0\"><table width=\"600\" style=\"width:600px\">\
                       <tr><td>Newsletter</td></tr></table></body></html>"
                    .to_string(),
                width: 360,
                scale: 2.5,
                max_height: 10_000,
            })
            .expect("render");
        assert!(page.css_width >= 600, "laid out at {}", page.css_width);
        // Rastered with zoom headroom over the fitted resolution, but never
        // above the requested 2.5x.
        let scale = page.pixel_width as f32 / page.css_width as f32;
        assert!((1.0..=2.5).contains(&scale), "scale {scale}");
    }

    #[test]
    fn boxes_paint_at_the_raster_scale_not_its_square() {
        let renderer = shared();
        let page = renderer
            .render(RenderRequest {
                html: "<html><body style=\"margin:0;background:#fff\">\
                       <div style=\"width:100px;height:20px;background:#f00\"></div>\
                       </body></html>"
                    .to_string(),
                width: 300,
                scale: 2.0,
                max_height: 1_000,
            })
            .expect("render");
        let scale = page.pixel_width as f32 / page.css_width as f32;
        let width = page.pixel_width as usize;
        let row = (5.0 * scale) as usize;
        let red = page.rgba[row * width * 4..(row + 1) * width * 4]
            .chunks(4)
            .filter(|pixel| pixel[0] > 200 && pixel[1] < 50)
            .count() as f32;
        assert!(
            (red - 100.0 * scale).abs() <= 2.0,
            "a 100px box is {red} device pixels at scale {scale}"
        );
    }

    #[test]
    fn responsive_mail_lays_out_at_desktop_width() {
        let renderer = shared();
        let page = renderer
            .render(RenderRequest {
                html: "<html><head><style>@media (max-width:480px){td{display:block!important}}\
                       </style></head><body><table width=\"600\"><tr><td>One</td><td>Two</td>\
                       </tr></table></body></html>"
                    .to_string(),
                width: 360,
                scale: 2.0,
                max_height: 10_000,
            })
            .expect("render");
        assert!(page.css_width >= 600, "laid out at {}", page.css_width);
    }

    #[test]
    fn scale_multiplies_the_raster() {
        let renderer = shared();
        let mut doubled = request();
        doubled.scale = 2.0;
        let page = renderer.render(doubled).expect("render");
        assert_eq!(page.css_width, 500);
        // At least the requested 2x; a short page also gets zoom headroom.
        let scale = page.pixel_width as f32 / page.css_width as f32;
        assert!((2.0..=4.0).contains(&scale), "scale {scale}");
    }
}
