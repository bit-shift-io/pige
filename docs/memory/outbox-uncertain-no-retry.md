---
name: outbox-uncertain-no-retry
description: Uncertain submission outcomes are never auto-retried
metadata:
  type: convention
---

**Why:** An Uncertain send (accepted or not, unknown) cannot be safely repeated — auto-retry risks duplicate mail, and pushes keyed off Uncertain states corrupt the outbox state machine.
**How to apply:** Any code touching `rust/pige_core/src/send/` — submissions, draft push, or sync.

`Uncertain` submission outcomes are never auto-retried (durable outbox state machine, `rust/pige_core/src/send/submission.rs`). No automatic retries, no draft pushes keyed off Uncertain states.
