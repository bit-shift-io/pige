//! The reader's rendered-HTML view: which page is shown, which render is in
//! flight, and the per-message choices (simplified view, remote images).
//!
//! After every update [`App::ensure_html_render`] compares what the reader
//! needs (message, width, density, engine, remote images) with what it has
//! and starts at most one render at a time. A render that finishes for a
//! stale key is still kept if it is for the same message, so resizing shows
//! the previous page scaled until the new one lands.

use std::collections::HashSet;
use std::sync::Arc;

use iced::Task;
use pige_core::api;
use pige_core::api::MessageBody;
use pige_core::mail::MessageId;
use pige_core::settings::HtmlEngine;

use crate::app::App;
use crate::components::html_page::PageImage;
use crate::layout::Breakpoint;
use crate::message::Message;

/// Pane widths are bucketed so dragging a window edge does not re-render on
/// every pixel.
const WIDTH_STEP: u32 = 24;
const MIN_WIDTH: u32 = 240;
/// Pages taller than this (CSS px) are cut off with a note.
const MAX_PAGE_HEIGHT: u32 = 30_000;

/// What a page was rendered for.
#[derive(Debug, Clone, PartialEq)]
pub struct HtmlKey {
    pub message: MessageId,
    pub engine: pige_render::Engine,
    pub width: u32,
    pub scale: f32,
    pub remote: bool,
}

/// A finished render.
#[derive(Debug, Clone)]
pub struct HtmlOutcome {
    pub page: Arc<PageImage>,
    pub remote_images: usize,
    pub remote_loaded: bool,
}

#[derive(Debug, Default)]
pub struct HtmlState {
    /// Device pixels per logical point reported by the window system.
    pub window_scale: Option<f32>,
    pub shown: Option<(HtmlKey, HtmlOutcome)>,
    pub pending: Option<HtmlKey>,
    /// Messages with no HTML part: always the simplified view.
    pub plain: HashSet<MessageId>,
    /// Messages whose render failed, with the reason.
    pub failed: Vec<(MessageId, String)>,
    /// Messages the user switched to the simplified view.
    pub simplified: HashSet<MessageId>,
    /// Messages the user allowed to load remote images.
    pub remote: HashSet<MessageId>,
}

/// What the reader should show for the newest message's body.
pub enum HtmlView<'a> {
    /// Use pige's simplified document.
    Simplified,
    /// A render is in flight and nothing is shown yet.
    Pending,
    Page(&'a HtmlOutcome),
}

pub fn engine_for(setting: HtmlEngine) -> Option<pige_render::Engine> {
    let engine = match setting {
        HtmlEngine::Simplified => return None,
        HtmlEngine::Blitz => pige_render::Engine::Blitz,
        HtmlEngine::Servo => pige_render::Engine::Servo,
    };
    pige_render::available().contains(&engine).then_some(engine)
}

impl App {
    /// Device pixels per logical point for rendered pages.
    fn render_scale(&self) -> f32 {
        let window = self
            .html
            .window_scale
            .unwrap_or(if cfg!(target_os = "android") {
                2.5
            } else {
                1.0
            });
        (window * self.scale).clamp(1.0, 3.0)
    }

    /// The width, in CSS pixels, the reader body lays pages out at.
    fn render_width(&self) -> u32 {
        let breakpoint = Breakpoint::from_width(self.size.width);
        let padding = crate::theme::active().space.lg * 2.0;
        let width = (self.reader_pane_width(breakpoint) - padding).max(0.0) as u32;
        (width / WIDTH_STEP * WIDTH_STEP).max(MIN_WIDTH)
    }

    /// The page the reader needs now, if any.
    fn wanted_html(&self) -> Option<HtmlKey> {
        let engine = engine_for(self.settings.html_engine)?;
        let detail = self.snapshot.selected_conversation.as_ref()?;
        let latest = detail.messages.first()?;
        if !matches!(latest.body, Some(MessageBody::Document(_)))
            || self.html.plain.contains(&latest.id)
            || self.html.simplified.contains(&latest.id)
            || self.html.failed.iter().any(|(id, _)| *id == latest.id)
        {
            return None;
        }
        Some(HtmlKey {
            message: latest.id.clone(),
            engine,
            width: self.render_width(),
            scale: self.render_scale(),
            remote: self.html.remote.contains(&latest.id),
        })
    }

    /// How the reader should draw `message`'s body.
    pub(crate) fn html_view(&self, message: &MessageId) -> HtmlView<'_> {
        let Some(wanted) = self.wanted_html() else {
            return HtmlView::Simplified;
        };
        if wanted.message != *message {
            return HtmlView::Simplified;
        }
        match &self.html.shown {
            // The same message at another width or density: show it scaled
            // while the new render runs.
            Some((key, outcome)) if key.message == *message && key.remote == wanted.remote => {
                HtmlView::Page(outcome)
            }
            _ => HtmlView::Pending,
        }
    }

    pub(crate) fn html_failure(&self, message: &MessageId) -> Option<&str> {
        self.html
            .failed
            .iter()
            .find(|(id, _)| id == message)
            .map(|(_, reason)| reason.as_str())
    }

    /// Start the render the reader needs, unless it is shown or running.
    pub(crate) fn ensure_html_render(&mut self) -> Task<Message> {
        let Some(wanted) = self.wanted_html() else {
            return Task::none();
        };
        if self
            .html
            .shown
            .as_ref()
            .is_some_and(|(key, _)| *key == wanted)
        {
            return Task::none();
        }
        if self.html.pending.is_some() {
            // One render at a time; the result handler calls back in here.
            return Task::none();
        }
        self.html.pending = Some(wanted.clone());
        let key = wanted.clone();
        Task::perform(render(wanted), move |result| {
            Message::HtmlRendered(key.clone(), result)
        })
    }

    pub(crate) fn apply_html_render(
        &mut self,
        key: HtmlKey,
        result: Result<Option<HtmlOutcome>, String>,
    ) -> Task<Message> {
        if self.html.pending.as_ref() == Some(&key) {
            self.html.pending = None;
        }
        match result {
            Ok(Some(outcome)) => self.html.shown = Some((key, outcome)),
            Ok(None) => {
                self.html.plain.insert(key.message);
            }
            Err(error) => {
                log::warn!("HTML render failed: {error}");
                self.html.failed.retain(|(id, _)| *id != key.message);
                self.html.failed.push((key.message, error));
                if self.html.failed.len() > 64 {
                    self.html.failed.remove(0);
                }
            }
        }
        self.ensure_html_render()
    }

    /// Toggle the simplified view for one message.
    pub(crate) fn toggle_simplified(&mut self, message: MessageId) {
        if !self.html.simplified.remove(&message) {
            self.html.simplified.insert(message.clone());
        }
        // Retrying after a failure is part of switching back.
        self.html.failed.retain(|(id, _)| *id != message);
    }

    /// Resolve a tap on a page to a link, off the UI thread.
    pub(crate) fn html_tap(&self, page: pige_render::PageId, x: f32, y: f32) -> Task<Message> {
        let Some((_, outcome)) = self.html.shown.as_ref().filter(|(_, o)| o.page.id == page) else {
            return Task::none();
        };
        // Measured boxes answer most taps without a round trip.
        if let Some(link) = outcome.page.links.iter().rev().find(|l| l.contains(x, y)) {
            return Task::done(Message::OpenUrl(link.href.clone()));
        }
        let engine = self.html.shown.as_ref().map(|(key, _)| key.engine);
        Task::perform(
            async move {
                let engine = engine?;
                tokio::task::spawn_blocking(move || {
                    pige_render::renderer(engine)?.link_at(page, x, y)
                })
                .await
                .ok()
                .flatten()
            },
            |link| link.map_or(Message::Noop, Message::OpenUrl),
        )
    }
}

async fn render(key: HtmlKey) -> Result<Option<HtmlOutcome>, String> {
    let Some(renderable) = api::render::render_html(&key.message, key.remote).await? else {
        return Ok(None);
    };
    let request = pige_render::RenderRequest {
        html: renderable.html,
        width: key.width,
        scale: key.scale,
        max_height: MAX_PAGE_HEIGHT,
    };
    let engine = key.engine;
    let page = tokio::task::spawn_blocking(move || pige_render::render(engine, request))
        .await
        .map_err(|error| format!("render task: {error}"))?
        .map_err(|error| error.to_string())?;
    let page = tokio::task::spawn_blocking(move || PageImage::from_page(page))
        .await
        .map_err(|error| format!("render task: {error}"))?;
    Ok(Some(HtmlOutcome {
        page: Arc::new(page),
        remote_images: renderable.remote_images,
        remote_loaded: renderable.remote_loaded,
    }))
}

#[cfg(all(test, feature = "html-blitz", not(target_os = "android")))]
mod tests {
    use pige_core::html::render::{inline_images, render_page, sanitize_for_render};

    /// A newsletter-style message through the whole pipeline: sanitize,
    /// wrap, render, tile. `PIGE_RENDER_PNG=path` writes the page out.
    #[test]
    fn newsletter_renders_end_to_end() {
        let html = r##"<html><head><style>.hero{background:#0b5394;color:#fff;padding:24px;font-size:22px}
            .btn{display:inline-block;background:#e69138;color:#fff;padding:10px 18px;border-radius:4px;text-decoration:none}</style>
            <script>document.write('x')</script></head><body>
            <table width="600" align="center" cellpadding="0" cellspacing="0" style="border:1px solid #ddd">
            <tr><td class="hero">Spring sale <img src="https://tracker.example/p.gif" width="1" height="1"></td></tr>
            <tr><td style="padding:16px;font-family:Georgia,serif">
              <p>Hello there, our <a href="https://shop.example/new">new range</a> has landed.
              Everything is <b>20% off</b> this week.</p>
              <table width="100%"><tr><td width="50%" bgcolor="#f3f3f3" style="padding:8px">Left column text</td>
              <td width="50%" bgcolor="#d9ead3" style="padding:8px">Right column text</td></tr></table>
              <p style="text-align:center"><a class="btn" href="https://shop.example/buy">Shop now</a></p>
            </td></tr></table></body></html>"##;
        let clean = sanitize_for_render(html);
        assert!(!clean.contains("script"));
        let page = render_page(&inline_images(&clean, |_| None));
        assert!(!page.contains("tracker.example"));
        let rendered = pige_render::render(
            pige_render::Engine::Blitz,
            pige_render::RenderRequest {
                html: page,
                width: 640,
                scale: 1.0,
                max_height: 30_000,
            },
        )
        .expect("render");
        assert!(rendered.css_height > 150, "{rendered:?}");
        assert!(
            rendered
                .links
                .iter()
                .any(|l| l.href == "https://shop.example/buy"),
            "{:?}",
            rendered.links
        );
        if let Ok(path) = std::env::var("PIGE_RENDER_PNG") {
            image::save_buffer(
                path,
                &rendered.rgba,
                rendered.pixel_width,
                rendered.pixel_height,
                image::ColorType::Rgba8,
            )
            .unwrap();
        }
        let tiles = crate::components::html_page::PageImage::from_page(rendered);
        assert!(!tiles.tiles.is_empty());
    }
}
