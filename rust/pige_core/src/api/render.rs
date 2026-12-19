//! Self-contained HTML for the rendering engines (`pige_render`).
//!
//! The cached HTML body is sanitized with the rendering profile
//! ([`crate::html::render`]), and every image is made local: `cid:` parts are
//! read through the normal attachment cache, and remote images are fetched
//! here only when the user asked to load them. Whatever is not resolved is
//! dropped, so the engines never need (or get) network access.

use std::collections::HashMap;

use crate::html::render::{
    ImageRef, data_uri, image_refs, inline_images, render_page, sanitize_for_render,
};
use crate::mail::MessageId;

use super::{attachment_cache_path, lock_state, not_initialized_message};

/// Most bytes of images inlined into one page.
const MAX_INLINE_BYTES: u64 = 20 * 1024 * 1024;
/// Most remote images fetched for one page.
#[cfg(feature = "remote-images")]
const MAX_REMOTE_IMAGES: usize = 80;
/// Largest single remote image.
#[cfg(feature = "remote-images")]
const MAX_REMOTE_IMAGE_BYTES: usize = 5 * 1024 * 1024;

/// A page ready for an engine.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RenderableHtml {
    /// A full HTML document with every image inlined or removed.
    pub html: String,
    /// Remote images the message references.
    pub remote_images: usize,
    /// Whether remote images were fetched for this page.
    pub remote_loaded: bool,
}

/// Whether this build can fetch remote images at all.
pub fn remote_images_supported() -> bool {
    cfg!(feature = "remote-images")
}

/// Build the engine page for a message's cached HTML body. `Ok(None)` when
/// the message has no cached HTML part (plain-text mail, or not downloaded
/// yet); the reader then keeps the simplified view.
pub async fn render_html(
    message: &MessageId,
    load_remote: bool,
) -> Result<Option<RenderableHtml>, String> {
    let (html, attachments) = {
        let guard = lock_state();
        let state = guard.as_ref().ok_or_else(not_initialized_message)?;
        let body = state
            .store
            .body(message)
            .map_err(|error| format!("read body: {error}"))?;
        let attachments = state.store.attachments(message).unwrap_or_default();
        (body.and_then(|body| body.html), attachments)
    };
    let Some(html) = html else { return Ok(None) };
    // Sanitizing is CPU work on untrusted input; keep it off the async
    // executor's thread.
    let clean = tokio::task::spawn_blocking(move || sanitize_for_render(&html))
        .await
        .map_err(|error| format!("sanitize: {error}"))?;
    if clean.trim().is_empty() {
        return Ok(None);
    }

    let refs = image_refs(&clean);
    let remote_images = refs
        .iter()
        .filter(|reference| matches!(reference, ImageRef::Remote(_)))
        .count();
    let mut resolved: HashMap<ImageRef, String> = HashMap::new();
    let mut budget = MAX_INLINE_BYTES;

    for reference in &refs {
        let ImageRef::Cid(cid) = reference else {
            continue;
        };
        let Some(part) = attachments.iter().find(|part| {
            part.content_id
                .as_deref()
                .is_some_and(|id| id.trim().trim_matches(['<', '>']).eq_ignore_ascii_case(cid))
        }) else {
            continue;
        };
        if part.size > budget {
            continue;
        }
        match attachment_cache_path(message, &part.part_id).await {
            Ok(path) => match std::fs::read(&path) {
                Ok(bytes) if (bytes.len() as u64) <= budget => {
                    budget -= bytes.len() as u64;
                    resolved.insert(reference.clone(), data_uri(&part.content_type, &bytes));
                }
                Ok(_) => {}
                Err(error) => log::debug!("read inline image {}: {error}", part.part_id),
            },
            Err(error) => log::debug!("inline image {}: {error}", part.part_id),
        }
    }

    #[cfg(feature = "remote-images")]
    if load_remote {
        for (reference, uri) in fetch_remote(&refs, budget).await {
            resolved.insert(reference, uri);
        }
    }

    let html = inline_images(&clean, |reference| resolved.get(reference).cloned());
    Ok(Some(RenderableHtml {
        html: render_page(&html),
        remote_images,
        remote_loaded: load_remote && remote_images_supported(),
    }))
}

/// Fetch remote images as `data:` URIs, bounded in count, size and time.
/// Cookies are never stored or sent.
#[cfg(feature = "remote-images")]
async fn fetch_remote(refs: &[ImageRef], mut budget: u64) -> Vec<(ImageRef, String)> {
    use futures::StreamExt as _;

    let Ok(client) = reqwest::Client::builder()
        .timeout(std::time::Duration::from_secs(10))
        .redirect(reqwest::redirect::Policy::limited(4))
        .build()
    else {
        return Vec::new();
    };
    let urls: Vec<String> = refs
        .iter()
        .filter_map(|reference| match reference {
            ImageRef::Remote(url) => Some(url.clone()),
            ImageRef::Cid(_) => None,
        })
        .take(MAX_REMOTE_IMAGES)
        .collect();
    let fetched: Vec<Option<(ImageRef, String, Vec<u8>)>> = futures::stream::iter(urls)
        .map(|url: String| {
            let client = client.clone();
            async move {
                let mut response = client.get(&url).send().await.ok()?;
                if !response.status().is_success() {
                    return None;
                }
                let content_type = response
                    .headers()
                    .get(reqwest::header::CONTENT_TYPE)
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or("image/png")
                    .split(';')
                    .next()
                    .unwrap_or("image/png")
                    .trim()
                    .to_string();
                let mut bytes = Vec::new();
                while let Ok(Some(chunk)) = response.chunk().await {
                    bytes.extend_from_slice(&chunk);
                    if bytes.len() > MAX_REMOTE_IMAGE_BYTES {
                        return None;
                    }
                }
                Some((ImageRef::Remote(url), content_type, bytes))
            }
        })
        .buffer_unordered(6)
        .collect()
        .await;
    let mut out = Vec::new();
    for (reference, content_type, bytes) in fetched.into_iter().flatten() {
        if bytes.len() as u64 > budget {
            continue;
        }
        budget -= bytes.len() as u64;
        out.push((reference, data_uri(&content_type, &bytes)));
    }
    out
}
