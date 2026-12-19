//! End-to-end render through the Servo helper process. Skipped unless
//! `PIGE_SERVO_HELPER` points at a built `pige-servo-helper`.
#![cfg(all(feature = "servo", not(target_os = "android")))]

use pige_render::{Engine, RenderRequest};

#[test]
fn renders_through_helper() {
    if std::env::var_os("PIGE_SERVO_HELPER").is_none() {
        eprintln!("PIGE_SERVO_HELPER not set; skipping");
        return;
    }
    let html = r#"<html><body style="margin:0">
        <div style="height:300px;background:#cde">top</div>
        <p style="width:200px">Some text with <a href="https://example.com/wrap">a link
        that wraps across more than one line of text</a>.</p>
        <img src="https://tracker.example.com/pixel.gif" width="1" height="1">
        <script>document.body.style.height = '5000px'</script>
        </body></html>"#;
    let request = RenderRequest {
        html: html.into(),
        width: 400,
        scale: 2.0,
        max_height: 10_000,
    };
    for _ in 0..2 {
        let page = pige_render::render(Engine::Servo, request.clone()).expect("render");
        assert_eq!(page.engine, Engine::Servo);
        assert_eq!((page.css_width, page.pixel_width), (400, 800));
        // Content is ~300px + a paragraph; the blocked script did not run.
        assert!(
            (330..1000).contains(&page.css_height),
            "height {}",
            page.css_height
        );
        assert_eq!(
            page.rgba.len(),
            (page.pixel_width * page.pixel_height * 4) as usize
        );
        let boxes: Vec<_> = page
            .links
            .iter()
            .filter(|l| l.href == "https://example.com/wrap")
            .collect();
        assert!(
            boxes.len() >= 2,
            "wrapped link should have several boxes: {:?}",
            page.links
        );
        assert!(boxes.iter().all(|l| l.y > 300.0));
        let first = boxes[0];
        assert_eq!(
            pige_render::link_at(&page, first.x + 1.0, first.y + 1.0).as_deref(),
            Some("https://example.com/wrap")
        );
    }
}
