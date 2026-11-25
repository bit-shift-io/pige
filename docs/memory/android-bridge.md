---
name: android-bridge
description: Android is a NativeActivity — no androidx.activity; SAF and JNI bridge conventions for platform features
metadata:
  type: convention
---

**Why:** Reaching for `ActivityResultContracts` or assuming a `ComponentActivity` burns a session discovering the iced Android activity is a `NativeActivity` and androidx.activity is not a dependency.
**How to apply:** Touching `rust/pige/src/{jni,platform}.rs`, the Android Kotlin sources, or any Android platform feature (pickers, permissions, notifications).

The Android side is a `NativeActivity` (iced_android): no androidx.activity, so `ActivityResultContracts` are unavailable — use `startActivityForResult` + `onActivityResult` routed through `PigeBridge` (entry points must be `@JvmStatic`). Iced's update loop runs off the Android UI thread: wrap activity launches in `runOnUiThread`. SAF's createDocument never overwrites (it creates "name (1)"): to keep overwrite semantics, query the tree for an existing same-name child and write into it. Rust↔Kotlin results follow the back_pressed event pattern in `rust/pige_core/src/api/events.rs`.
