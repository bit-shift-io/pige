//! Render a small table-based mail with Servo and write it to a PNG.
//!
//! cargo run -p pige_render --features servo --example servo_render -- [out.png] [mail.html] [scale]

use std::time::Instant;

use pige_render::{Engine, RenderRequest};

const IMAGE: &str = "data:image/png;base64,iVBORw0KGgoAAAANSUhEUgAAAFAAAAAoCAIAAADmAupWAAAATElEQVR4nO3PAQkAIBDAQOMYwv4pDGMMYX+wALt1zx7V+n4ADAwMDAwMPCbgesD1gOsB1wOuB1wPuB5wPeB6wPWA6wHXA64HXA+43gOt/qDiIJIseQAAAABJRU5ErkJggg==";

fn html() -> String {
    format!(
        r#"<!DOCTYPE html>
<html><head><style>
body {{ margin: 0; font-family: sans-serif; background: #eef1f5; }}
.card {{ background: #fff; border: 1px solid #ccd; }}
.btn {{ display: inline-block; background: #2a6ef0; color: #fff; padding: 10px 18px;
        border-radius: 6px; text-decoration: none; font-weight: bold; }}
td {{ padding: 12px; vertical-align: top; }}
</style></head>
<body>
<table width="100%" cellspacing="0" cellpadding="0"><tr><td align="center">
  <table class="card" width="560" cellspacing="0">
    <tr><td style="background:#1d2b44;color:#fff;font-size:22px">Pige weekly</td></tr>
    <tr><td>
      <table width="100%"><tr>
        <td width="90"><img src="{IMAGE}" width="80" height="40" alt="red box"></td>
        <td>This paragraph has an inline link that should wrap across two lines:
          <a href="https://example.com/a-long-inline-link">read the full story about
          table layouts in HTML email and why they still matter today</a> and then
          some trailing text.</td>
      </tr></table>
    </td></tr>
    <tr><td align="center"><a class="btn" href="https://example.com/button">Open dashboard</a></td></tr>
    <tr><td style="color:#667;font-size:12px">Tracking pixel (must be blocked):
      <img src="https://tracker.example.com/pixel.gif" width="1" height="1"></td></tr>
  </table>
</td></tr></table>
</body></html>"#
    )
}

fn main() {
    let out = std::env::args()
        .nth(1)
        .unwrap_or_else(|| "servo_render.png".into());
    let html = match std::env::args().nth(2) {
        Some(path) => std::fs::read_to_string(path).expect("read html"),
        None => html(),
    };
    let request = RenderRequest {
        html,
        width: 600,
        scale: std::env::args()
            .nth(3)
            .and_then(|scale| scale.parse().ok())
            .unwrap_or(1.0),
        max_height: 20_000,
    };

    for round in 0..2 {
        let started = Instant::now();
        let page = pige_render::render(Engine::Servo, request.clone()).expect("render");
        println!("round {round}: {page:?} in {:?}", started.elapsed());
        if round == 1 {
            for link in &page.links {
                println!(
                    "  link {:>6.1},{:>6.1} {:>6.1}x{:<5.1} {}",
                    link.x, link.y, link.width, link.height, link.href
                );
            }
            let file = std::fs::File::create(&out).expect("create png");
            let mut encoder = png::Encoder::new(
                std::io::BufWriter::new(file),
                page.pixel_width,
                page.pixel_height,
            );
            encoder.set_color(png::ColorType::Rgba);
            encoder.set_depth(png::BitDepth::Eight);
            encoder
                .write_header()
                .and_then(|mut writer| writer.write_image_data(&page.rgba))
                .expect("write png");
            println!("wrote {out}");
        }
    }
}
