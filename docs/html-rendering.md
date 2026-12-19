# Rendering HTML mail

Status: implemented on desktop behind Cargo features and a setting
(Settings → HTML mail: Simplified / Blitz / Servo). Android still uses the
simplified reader. See "Implementation" below.

## Today

HTML mail is sanitized with ammonia and converted into a `MailDocument`
(`pige_core/src/html/`), which the reader draws as styled text blocks. Text
can be selected, dark mode works and nothing remote loads. But layout is lost:
table-based newsletters, columns, background colours and button styling all
come out as plain text.

## Options considered (December 2026)

| Engine | Fit | Cost |
|---|---|---|
| **Blitz** (DioxusLabs: Stylo CSS, Taffy layout, Parley text, Vello CPU raster) | Real CSS cascade, tables, flex and floats. No JavaScript. Network access is pluggable (`net_provider: None` fetches nothing). Pure Rust, so it builds for Android. | Beta (0.3.0-beta.8), and some presentational hints are missing (`border="1"` on a table draws no borders). About 317 crates, a ~19 MB release binary for the standalone demo, and a 1m42s clean release build. No GTK, WebKit, JS engine or wgpu in the tree. |
| Servo (`servo` 0.9 crate, `iced_servo`) | A full browser engine with offscreen rendering. | SpiderMonkey, 50–150 MB or more of binary, and cmake, clang and nasm at build time. Poor fit for Android. |
| litehtml (`litehtml-sys`, `iced_webview_v2`) | Light, and good at tables. | C++ with libclang bindings (a painful Android NDK cross-build), and limited CSS. |
| `iced_webview_v2` | Wraps the above, including a Blitz backend. | Its Blitz GPU path needs wgpu 28; pige's iced fork is on wgpu 27. Useful to read, not to depend on. |
| wry / WebKitGTK | — | Ruled out: it pulls in GTK. |

**Recommendation: Blitz, rasterised on the CPU.** CPU raster sidesteps the
wgpu version mismatch entirely. The prototype lays out and paints a
table-based newsletter at 700 px wide in about 23 ms (`sample.png`).

## Implementation

- **`rust/pige_render`** holds the `HtmlRenderer` trait (blocking
  `render(RenderRequest) -> RenderedPage` with RGBA, CSS size and link boxes,
  plus `link_at` for hit-testing). Engines are Cargo features:
  - `blitz`: in-process, on one worker thread that keeps a shared font
    context and the last few documents for click hit-testing (inline links
    have no box of their own). No `NetProvider` is installed, so nothing
    loads from the network. Panics are caught; the reader falls back.
  - `servo`: Servo 0.9 cannot be linked into this workspace (its stylo,
    rusqlite and icu versions collide with Blitz's and pige_core's), so it
    runs as the separate `pige-servo-helper` process from
    `rust/servo_helper` (its own workspace), spoken to over stdin/stdout.
    See `rust/servo_helper/README.md`.
- **Preparing HTML** (`pige_core::html::render`, `pige_core::api::render`):
  a second ammonia profile keeps layout markup, `style`, `class` and
  `<style>` but strips scripts, handlers, forms, frames, objects and
  `<link>/<meta>/<base>`. `cid:` images are inlined as `data:` URIs from the
  attachment cache; remote images are dropped unless the user presses
  "Load images" (build feature `remote-images`), which fetches them in the
  core, bounded in count, size and time, and inlines them too. Engines
  therefore never touch the network.
- **Reader** (`pige/src/html_render.rs`, `components/html_page.rs`): one
  render at a time, keyed by message, width (24 px buckets), device scale,
  engine and the remote-image choice. A resize shows the previous page scaled
  until the new one lands. Pages are cut into 2048-row tiles to stay under
  GPU texture limits; height is capped at 30,000 CSS px. Taps resolve through
  the measured link boxes, then the engine's hit test, then the normal
  open-URL path (mailto opens pige's composer). Each message has a
  "Simplified view" toggle, and a failed render falls back automatically.
- **Features**: `pige` has `html-blitz`, `html-servo` and `remote-images`;
  `run.sh` enables `html-blitz,remote-images`.

Not done yet: dark-mode handling for pages that declare `color-scheme`,
text selection in rendered pages, and an Android build with Blitz.

## Trade-offs to accept

- **No text selection.** Text in the rendered image can't be selected or
  copied. Keep a "Simplified view" one tap away.
- **Beta engine.** Expect rendering gaps on some newsletters. That is why the
  fallback and the per-message toggle matter.
- **Cost.** Build time and binary size grow (see the table).
