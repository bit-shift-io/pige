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
    Engine, HtmlRenderer, LinkArea, PageId, RenderError, RenderRequest, RenderedPage,
    clamp_height, next_page_id,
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

fn render_page(
    request: &RenderRequest,
    fonts: Option<blitz_dom::FontContext>,
) -> Result<(RenderedPage, HtmlDocument), RenderError> {
    let css_width = request.width.clamp(120, 4096);
    let scale = request.scale.clamp(0.5, 4.0);
    let document = layout_document(request, css_width, scale, fonts.clone());
    // Like a mobile browser: content wider than the viewport is laid out at
    // its own width and the viewer scales the page down to fit.
    let content = page_width(&document).ceil() as u32;
    if content > css_width + 1 && css_width < MAX_FIT_WIDTH {
        let wide = content.min(MAX_FIT_WIDTH);
        // The page is shown scaled down by `css_width / wide`; keep 1.5x of
        // that resolution for pinch-zoom instead of the full scale, which
        // would multiply the raster's memory for pixels nobody sees.
        let fit = css_width as f32 / wide as f32;
        let scale = (scale * fit * 1.5).clamp(1.0, scale);
        drop(document);
        let document = layout_document(request, wide, scale, fonts);
        return paint_page(request, wide, scale, document);
    }
    paint_page(request, css_width, scale, document)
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
    let (css_height, truncated) = clamp_height(request.max_height, css_width, scale, content_height);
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
            paint_scene(
                scene,
                &mut document,
                scale as f64,
                pixel_width,
                pixel_height,
                0,
                0,
            );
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
    let mut width = 0.0f32;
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

/// The laid-out height of the document in CSS pixels.
fn page_height(document: &BaseDocument) -> f32 {
    let root = document.root_element();
    root.final_layout().size.height.max(1.0)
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
        // Rastered at 1.5x the fitted resolution, not the full 2.5x.
        let scale = page.pixel_width as f32 / page.css_width as f32;
        assert!((1.0..2.5).contains(&scale), "scale {scale}");
    }

    #[test]
    fn scale_multiplies_the_raster() {
        let renderer = shared();
        let mut doubled = request();
        doubled.scale = 2.0;
        let page = renderer.render(doubled).expect("render");
        assert_eq!(page.pixel_width, 1000);
        assert_eq!(page.css_width, 500);
    }
}
