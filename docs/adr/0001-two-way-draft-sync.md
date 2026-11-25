# ADR 0001: Two-way draft sync via outbox mirror with last-write-wins

**Status:** Accepted
**Date:** 2026-11-23

## Context
Drafts live only in pige's local outbox, so they are invisible in webmail and on other devices, and drafts written elsewhere never reach pige. The three provider backends differ sharply: IMAP Drafts are plain MIME messages, Gmail has a drafts API keyed by draft id, and Proton stores drafts as encrypted server-side entities with their own lifecycle.

## Decision
The local outbox remains the local source of truth. Each draft row gains provider identity (remote id, remote folder) and a stable Message-ID used to dedup against server drafts. A new DraftService provider trait (create / update / delete / list) reconciles both directions during account sync. Conflicts resolve last-write-wins using provider timestamps; server-only drafts are imported as outbox rows; deletions propagate in both directions; sending or discarding a draft deletes its server copy.

## Alternatives Considered
- **Server-authoritative drafts** (Drafts folder as truth): rejected — abandons the durable offline outbox queue and makes offline editing a special case.
- **Push-only mirror**: rejected as insufficient — drafts written in webmail must appear in pige.
- **Field-level merge**: rejected — plain-text drafts, tiny conflict surface; LWW is predictable.

## Consequences
- Outbox schema migration required (remote identity + sync-state columns).
- Pull must not re-mark reconciled rows dirty, or push/pull echo loops appear.
- A draft deleted in webmail disappears locally without confirmation (LWW cost).
- Proton drafts and submissions share server entities; deleting an already-sent draft may be a no-op and must be treated as success.
