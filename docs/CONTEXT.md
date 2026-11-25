# Glossary

## Outbox
- **Definition:** Local SQLite queue (`outbox` table) holding every outgoing message and draft with a durable state machine (Draft → Queued → Preparing → Submitting → Accepted → Complete, plus Rejected/Uncertain).
- **Boundary:** Local source of truth for drafts and submissions; not a mirror of any server folder.

## SubmissionService
- **Definition:** Provider trait that turns a prepared message into a sent message (prepare / submit / reconcile / finalize_sent).
- **Boundary:** One implementation per backend (IMAP/SMTP, Gmail, Proton); the UI never sees provider differences.

## DraftService
- **Definition:** Provider trait for two-way draft sync: create, update, delete, list provider drafts.
- **Boundary:** Handles draft persistence only; sending still goes through SubmissionService.

## Draft sync
- **Definition:** Two-way reconciliation between outbox draft rows and the provider's Drafts store. Dedup by Message-ID; conflicts resolve last-write-wins on provider timestamps.
- **Boundary:** Server-only drafts are imported into the outbox; server-deleted drafts are removed locally; no field-level merge.

## Compose pane
- **Definition:** The composer presented as a navigation step replacing the reader pane on desktop; full-screen on mobile.
- **Boundary:** Not a modal and not a separate window; Back returns to the pane the composer came from.

## Save all
- **Definition:** Writes every attachment of a message into one user-chosen folder (desktop) or directory tree (Android SAF), overwriting existing files.
- **Boundary:** Distinct from per-chip Save-as, which prompts per file with a native dialog.
