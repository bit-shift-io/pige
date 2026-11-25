---
name: verify-providers
description: How provider work is verified — scripts/verify-providers.sh default|all gates
metadata:
  type: convention
---

**Why:** Provider code sits behind feature gates (`provider-google`, `provider-proton`) that a default `cargo test` never compiles; work can be "done" while other feature combinations no longer build.
**How to apply:** Before claiming any `pige_core` provider or platform work is finished.

Run `bash scripts/verify-providers.sh default` (fast, no provider features) and `bash scripts/verify-providers.sh all` (every feature): workspace tests, fmt, clippy, per-feature `cargo check -p pige_core` gates (`--no-default-features`, `provider-google`, `provider-proton`, both, `--all-features`), plus Android/host dependency-boundary checks. Android-side builds go through `scripts/build.sh`, which probes for a complete NDK — a stale `ANDROID_NDK_HOME` in the environment is not authoritative.
