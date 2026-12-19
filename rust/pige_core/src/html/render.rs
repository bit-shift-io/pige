//! Preparing HTML mail for a real rendering engine (see `pige_render`).
//!
//! The simplified reader ([`super::parse_html`]) strips all styling. A
//! rendering engine needs the sender's layout instead, so this profile keeps
//! presentational markup, inline `style` attributes and `<style>` blocks, while
//! still removing everything active or interactive: scripts, event handlers,
//! forms, frames, objects, `<link>`/`<meta>`/`<base>`.
//!
//! Engines are never given network access. Images are made self-contained by
//! [`inline_images`]: `cid:` parts and (only when the user asks) remote images
//! become `data:` URIs; anything unresolved is dropped, which also defeats
//! tracking pixels.

use std::collections::{HashMap, HashSet};

use ammonia::Builder;

use super::sanitize::MAX_INPUT_BYTES;

const RENDER_TAGS: &[&str] = &[
    "a",
    "abbr",
    "address",
    "article",
    "aside",
    "b",
    "bdi",
    "bdo",
    "big",
    "blockquote",
    "br",
    "caption",
    "center",
    "cite",
    "code",
    "col",
    "colgroup",
    "dd",
    "del",
    "details",
    "dfn",
    "div",
    "dl",
    "dt",
    "em",
    "figcaption",
    "figure",
    "font",
    "footer",
    "h1",
    "h2",
    "h3",
    "h4",
    "h5",
    "h6",
    "header",
    "hr",
    "i",
    "img",
    "ins",
    "kbd",
    "li",
    "main",
    "mark",
    "nav",
    "ol",
    "p",
    "pre",
    "q",
    "s",
    "samp",
    "section",
    "small",
    "span",
    "strike",
    "strong",
    "style",
    "sub",
    "summary",
    "sup",
    "table",
    "tbody",
    "td",
    "tfoot",
    "th",
    "thead",
    "time",
    "tr",
    "tt",
    "u",
    "ul",
    "var",
    "wbr",
];

/// Attributes kept on every element: presentation only.
const RENDER_ATTRIBUTES: &[&str] = &[
    "style",
    "class",
    "id",
    "dir",
    "lang",
    "title",
    "align",
    "valign",
    "width",
    "height",
    "bgcolor",
    "color",
    "border",
    "cellpadding",
    "cellspacing",
    "colspan",
    "rowspan",
    "face",
    "size",
    "nowrap",
    "role",
];

const DROPPED_SUBTREES: &[&str] = &[
    "script", "iframe", "form", "object", "embed", "link", "meta", "base", "title", "noscript",
    "template", "frame", "frameset", "applet", "audio", "video", "svg", "math", "canvas",
];

fn builder() -> Builder<'static> {
    let mut builder = Builder::default();
    builder.tags(RENDER_TAGS.iter().copied().collect::<HashSet<_>>());
    builder.clean_content_tags(DROPPED_SUBTREES.iter().copied().collect::<HashSet<_>>());
    builder.tag_attributes(HashMap::new());
    builder.generic_attributes(RENDER_ATTRIBUTES.iter().copied().collect::<HashSet<_>>());
    builder.add_tag_attributes("a", ["href"]);
    builder.add_tag_attributes("img", ["src", "alt"]);
    builder.url_schemes(
        ["http", "https", "mailto", "cid", "data"]
            .into_iter()
            .collect::<HashSet<_>>(),
    );
    builder.link_rel(None);
    // Keep class/id names as the sender wrote them so `<style>` rules apply.
    builder.strip_comments(true);
    builder
}

/// Sanitize HTML for a rendering engine, or an empty string over the size cap.
pub fn sanitize_for_render(input: &str) -> String {
    if input.len() > MAX_INPUT_BYTES {
        return String::new();
    }
    builder().clean(input).to_string()
}

/// Wrap sanitized body HTML into a full page with neutral reader defaults.
pub fn render_page(body: &str) -> String {
    format!(
        "<!DOCTYPE html><html><head><meta charset=\"utf-8\"><style>\
         html{{background:#ffffff}}\
         body{{margin:12px;color:#202124;font-family:sans-serif;font-size:15px;\
         line-height:1.45;overflow-wrap:anywhere}}\
         img{{max-width:100%}}\
         table{{max-width:100%}}\
         td:not(#pige-reader),th:not(#pige-reader){{float:none!important;display:table-cell!important}}\
         div[style*=\"display:table\"]:not(#pige-reader),div[style*=\"display: table\"]:not(#pige-reader){{display:block!important}}\
         blockquote{{margin:0 0 0 8px;padding-left:12px;border-left:3px solid #dadce0;color:#5f6368}}\
         pre{{white-space:pre-wrap}}\
         </style></head><body>{body}</body></html>"
    )
}

/// An `<img src>` found in sanitized HTML.
#[derive(Debug, Clone, PartialEq, Eq, Hash)]
pub enum ImageRef {
    /// `cid:` reference, without the scheme or angle brackets.
    Cid(String),
    /// An `http`/`https` URL (HTML entities decoded).
    Remote(String),
}

/// Every image source in sanitized HTML, in document order, deduplicated.
pub fn image_refs(html: &str) -> Vec<ImageRef> {
    let mut refs = Vec::new();
    for_each_src(html, |value| {
        if let Some(reference) = classify(value)
            && !refs.contains(&reference)
        {
            refs.push(reference);
        }
    });
    refs
}

/// Replace each image source with what `resolve` returns (a `data:` URI), or
/// drop the `src` when it returns `None`. `data:` sources are kept as they are.
pub fn inline_images(html: &str, mut resolve: impl FnMut(&ImageRef) -> Option<String>) -> String {
    let mut out = String::with_capacity(html.len());
    let mut rest = html;
    while let Some(index) = rest.find(" src=\"") {
        let value_start = index + " src=\"".len();
        let Some(value_len) = rest[value_start..].find('"') else {
            break;
        };
        let value = &rest[value_start..value_start + value_len];
        out.push_str(&rest[..index]);
        if value.starts_with("data:") {
            out.push_str(&rest[index..value_start + value_len + 1]);
        } else if let Some(data) = classify(value).as_ref().and_then(&mut resolve) {
            out.push_str(" src=\"");
            out.push_str(&data.replace('"', "%22"));
            out.push('"');
        }
        rest = &rest[value_start + value_len + 1..];
    }
    out.push_str(rest);
    out
}

fn for_each_src(html: &str, mut visit: impl FnMut(&str)) {
    let mut rest = html;
    while let Some(index) = rest.find(" src=\"") {
        let value_start = index + " src=\"".len();
        let Some(value_len) = rest[value_start..].find('"') else {
            break;
        };
        visit(&rest[value_start..value_start + value_len]);
        rest = &rest[value_start + value_len + 1..];
    }
}

fn classify(value: &str) -> Option<ImageRef> {
    let decoded = decode_entities(value.trim());
    let lower = decoded.to_ascii_lowercase();
    if lower.starts_with("cid:") {
        let id = decoded[4..].trim().trim_matches(['<', '>']).to_string();
        return (!id.is_empty()).then_some(ImageRef::Cid(id));
    }
    if lower.starts_with("https://") || lower.starts_with("http://") {
        return Some(ImageRef::Remote(decoded));
    }
    None
}

/// Undo the few entities the serializer writes inside attribute values.
fn decode_entities(value: &str) -> String {
    value
        .replace("&quot;", "\"")
        .replace("&lt;", "<")
        .replace("&gt;", ">")
        .replace("&#39;", "'")
        .replace("&amp;", "&")
}

/// Encode bytes as a `data:` URI.
pub fn data_uri(content_type: &str, bytes: &[u8]) -> String {
    use base64::Engine as _;
    let content_type = if content_type.starts_with("image/") {
        content_type
    } else {
        "application/octet-stream"
    };
    format!(
        "data:{content_type};base64,{}",
        base64::engine::general_purpose::STANDARD.encode(bytes)
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn keeps_layout_but_drops_active_content() {
        let clean = sanitize_for_render(
            "<style>.x{color:red}</style><table bgcolor=\"#eee\" width=\"600\" onclick=\"x()\">\
             <tr><td class=\"x\" style=\"padding:4px\">hi</td></tr></table>\
             <script>alert(1)</script><form><input></form><iframe src=\"https://x\"></iframe>",
        );
        assert!(clean.contains("<style>.x{color:red}</style>"), "{clean}");
        assert!(clean.contains("bgcolor=\"#eee\""));
        assert!(clean.contains("style=\"padding:4px\""));
        assert!(!clean.contains("onclick"));
        assert!(!clean.contains("script"));
        assert!(!clean.contains("input"));
        assert!(!clean.contains("iframe"));
    }

    #[test]
    fn style_blocks_cannot_smuggle_markup() {
        let clean = sanitize_for_render("<style>a{}</style><script>x</script><p>ok</p>");
        assert!(!clean.contains("<script"), "{clean}");
    }

    #[test]
    fn javascript_links_lose_their_href() {
        let clean = sanitize_for_render("<a href=\"javascript:alert(1)\">x</a>");
        assert!(!clean.contains("javascript"), "{clean}");
    }

    #[test]
    fn images_are_inlined_or_dropped() {
        let html = sanitize_for_render(
            "<img src=\"cid:logo@x\"><img src=\"https://t.example/p.gif?a=1&amp;b=2\">\
             <img src=\"data:image/png;base64,AA==\">",
        );
        assert_eq!(
            image_refs(&html),
            vec![
                ImageRef::Cid("logo@x".to_string()),
                ImageRef::Remote("https://t.example/p.gif?a=1&b=2".to_string()),
            ]
        );
        let out = inline_images(&html, |reference| match reference {
            ImageRef::Cid(_) => Some("data:image/png;base64,LOGO".to_string()),
            ImageRef::Remote(_) => None,
        });
        assert!(out.contains("data:image/png;base64,LOGO"), "{out}");
        assert!(!out.contains("t.example"), "{out}");
        assert!(out.contains("data:image/png;base64,AA=="), "{out}");
    }
}
