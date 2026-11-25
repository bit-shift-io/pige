---
name: test-fakes
description: Test fakes must model real server semantics — FakeTransport files appended messages, merge fixtures pin Date headers
metadata:
  type: convention
---

**Why:** A fake that "holds" nothing makes pull/merge logic silently diverge from reality — a pull pass saw an empty Drafts folder after every push and would have deleted synced rows.
**How to apply:** Extending `rust/pige_core/src/transport/fake.rs` or writing merge/sync fixtures in `rust/pige_core/tests/`.

`FakeTransport::append` must model the appended message into the folder it targets; folder searches are scripted independently via `search_results_by_folder`. Fixtures that compare timestamps pin Date headers explicitly (`webmail_draft()` in `tests/outbox.rs`) because `build_mime` stamps `Date: now`, which would beat any scripted "newer" date.
