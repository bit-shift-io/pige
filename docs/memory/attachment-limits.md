---
name: attachment-limits
description: 25 MiB per-part and total caps on attachments, enforced both directions
metadata:
  type: convention
---

**Why:** Providers and the MIME builder assume the caps; bypassing them produces mail that sends locally but fails server-side.
**How to apply:** Touching `rust/pige_core/src/mail/attachment.rs`, `rust/pige_core/src/send/`, or any attachment save/import path.

Attachments are capped at 25 MiB per part and 25 MiB per message total (`MAX_ATTACHMENT_BYTES` in `rust/pige_core/src/mail/attachment.rs`, enforced by `validate_attachments` in `send/submission.rs`). The receiving side enforces the same cap during extraction; save/import paths must respect it and must not bypass validation of cached bytes.
