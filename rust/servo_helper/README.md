# pige-servo-helper

Renders sanitized HTML mail with [Servo](https://servo.org) for pige's
"Servo" HTML engine. pige talks to it over stdin/stdout (protocol in
`src/main.rs`); the client is `pige_render/src/servo.rs`.

It is a separate workspace because servo 0.9 cannot share pige's
`Cargo.lock`: its `stylo` and `libsqlite3-sys` collide with Blitz's and
pige_core's, and mozjs pins icu 2.1.

## Build

```sh
cd rust/servo_helper
cargo build --release          # first build takes roughly 8 minutes
# binary: target/release/pige-servo-helper (about 140 MB)
```

Fedora build dependencies: `cmake clang python3 fontconfig-devel
zlib-ng-compat-devel` (the last provides the `zlib.h` needed by the bundled
FreeType). nasm and GStreamer are not needed. SpiderMonkey comes as a
prebuilt archive downloaded during the build. At runtime it needs Mesa's EGL
(llvmpipe) and fontconfig. It renders without a display.

## How pige finds it

In order:
1. `PIGE_SERVO_HELPER=/path/to/pige-servo-helper`
2. `pige-servo-helper` next to the pige executable
3. `pige-servo-helper` on `PATH`

If none exists, the Servo engine reports "Servo helper not installed". A
helper that errors, hangs (10 s per render) or exits is killed and restarted
on the next render.

## Test

```sh
cd rust
PIGE_SERVO_HELPER=$PWD/servo_helper/target/release/pige-servo-helper \
  cargo test -p pige_render --features blitz,servo --test servo_helper
PIGE_SERVO_HELPER=... cargo run -p pige_render --features servo \
  --example servo_render -- out.png [mail.html] [scale]
```
