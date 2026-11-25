# Repo memory

Situational facts that bite in one area of the codebase. One fact per file; each listed here with a one-line hook.

- [verify-providers.md](verify-providers.md) — how provider work is verified; run `all` before claiming done; `scripts/build.sh` is authoritative for Android env.
- [outbox-uncertain-no-retry.md](outbox-uncertain-no-retry.md) — `Uncertain` submissions are never auto-retried.
- [attachment-limits.md](attachment-limits.md) — 25 MiB per-part and total attachment caps.
- [android-bridge.md](android-bridge.md) — NativeActivity, no androidx.activity; SAF/JNI bridge conventions for platform features.
- [test-fakes.md](test-fakes.md) — fakes must model real server semantics (folder modeling, pinned Date headers).
- [draft-sync-lww.md](draft-sync-lww.md) — pushed drafts must report the timestamp their next listing shows.
