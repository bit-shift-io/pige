---
name: draft-sync-lww
description: A pushed draft's provider_updated_at must equal its next listing report, or LWW re-pulls every push
metadata:
  type: convention
---

**Why:** If push and listing report different timestamps for the same draft, every push looks stale and is immediately re-pulled, and webmail edits can never win.
**How to apply:** Touching `rust/pige_core/src/send/draft_sync.rs` or any provider drafts adapter.

Last-write-wins compares `DraftIdentity.provider_updated_at`. IMAP derives it from the stored bytes' Date header so a pushed row equals its own listing; Gmail uses `internalDate` (seconds); Proton uses the entity `Time`. Pull must never mark reconciled rows Dirty, and removal requires a Synced row whose identity is absent from both the listing's remote-ids and Message-IDs. Proton dedups on the entity's ExternalID (the RFC Message-ID).
