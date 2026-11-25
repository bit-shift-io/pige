# Test Plan — main (uncommitted feature work)
**Date:** 2026-11-25
**Branch:** main · **Range:** everything currently uncommitted on top of `de09b744` — attachment saving (desktop + Android), the new compose pane, and two-way draft sync

## Summary
Email attachments on received mail can now be saved to a real location instead of only opened: a per-attachment Save dialog and a "Save all to folder" action, native on both desktop (KDE shows the Qt dialog) and Android. Writing mail moved from a popup into the main window like reading a message does, with a back arrow that auto-saves. Drafts now live in both places: a draft saved in pige appears in the mail provider's Drafts (webmail), drafts written in webmail appear in pige, and edits reconcile by newest-wins. Overall risk: **High** (the send path and the local mail database were both touched).

## Before you start
- Desktop: run pige with `bash run.sh` from the project folder. Use an account that already has mail in it (the first launch upgrades the local mail database — this is expected and must not lose data; see case 19).
- For the webmail checks you need access to the **same account's** webmail in a browser (Gmail web or Proton web).
- For the Android cases you need a device with the app installed: `bash run_adb.sh debug` builds, installs and launches it.
- Have at least one received email with **several** attachments ready, and a folder on disk containing a file with the same name as one of those attachments (for the overwrite check).
- For the offline check: be able to turn the network off and back on (Wi-Fi toggle is fine).

## Areas that could be affected
| Area / screen | Risk | Why |
|---|---|---|
| Sending mail | High | The send pipeline was reworked around draft cleanup; a duplicate Sent copy or lost mail is the worst-case regression |
| Existing local data | High | The mail database gains new internal bookkeeping on first launch of the new version |
| Background sync | High | Draft reconciling now runs inside the normal account sync |
| Reader attachment buttons | Medium | The chip row gained a Save action |
| Compose screens | Medium | Reply/forward/new mail now use the in-window composer |
| Android file saving | Medium | New system-file-dialog integration |

## Test cases

### Saving attachments — desktop
- [ ] **[HIGH]** Save a single attachment where you choose
  - **Steps:**
    1. Open a received email with attachments.
    2. On an attachment chip, click the save (disk) icon at its right edge.
    3. A native save dialog opens with the attachment's original filename filled in. Choose your Documents folder and confirm.
  - **Expected result:** the file appears in Documents with the same name and the same size shown on the chip; opening it shows the correct content.
  - **Checks:** per-attachment save works end to end.

- [ ] **[HIGH]** Save every attachment at once, including overwriting
  - **Steps:**
    1. Open the multi-attachment email. Click "Save all" in the attachments section.
    2. Pick a folder that already contains a file with the same name as one of the attachments.
  - **Expected result:** every attachment is written into the chosen folder, and the pre-existing same-named file now contains the attachment's content (overwritten, no "name (1)" copy).
  - **Checks:** Save all + overwrite behaviour.

- [ ] **[MEDIUM]** Attachment with an awkward name
  - **Steps:** Save an attachment whose name contains spaces or unusual characters.
  - **Expected result:** the dialog proposes the original name; the saved file keeps a sensible, usable name.
  - **Checks:** filename handling.

### Compose pane
- [ ] **[HIGH]** Replying happens in the window, and Back keeps your work
  - **Steps:**
    1. Open a message, click Reply.
    2. The composer takes the place of the message view (the folder list and message list stay visible). Type a line of text. Click the back arrow at the top of the composer.
  - **Expected result:** you return to the message you were reading; a draft with your text now exists in Drafts.
  - **Checks:** in-window compose + auto-save on back.

- [ ] **[HIGH]** New mail and drafts open in the same place
  - **Steps:**
    1. Click the compose (new mail) button; click the back arrow without typing anything.
    2. Compose again, type a subject only, go back.
    3. Open Drafts in the list, open the draft you just made, change something, go back.
  - **Expected result:** empty composer → nothing saved; subject-only composer → a draft exists; opening a draft shows the saved content and edits are kept after Back.
  - **Checks:** composer origins (list vs draft) and the empty-form rule.

- [ ] **[MEDIUM]** Forward keeps its current behaviour
  - **Steps:** Open a message, click Forward.
  - **Expected result:** the composer opens in the pane, quoted text prefilled, subject starts with Fwd:. (Attachments are not carried over — that is known and intended for now.)
  - **Checks:** forward path unchanged.

### Drafts sync with webmail
- [ ] **[HIGH]** A draft written in pige appears in webmail
  - **Steps:** Compose mail, type recipient/subject/body, click "Save draft". Wait up to a minute with the app online. Open the account's webmail Drafts.
  - **Expected result:** the draft is there, matching content.
  - **Checks:** push to provider.

- [ ] **[HIGH]** Editing that draft updates the same webmail draft
  - **Steps:** In pige, change the draft's body and save again. Wait for a sync. Look at webmail Drafts.
  - **Expected result:** one updated draft — not two, and not an outdated copy.
  - **Checks:** update-in-place.

- [ ] **[HIGH]** A draft written in webmail appears in pige and can be sent
  - **Steps:** In webmail, create a draft. Wait up to a sync cycle in pige (folder list → Drafts). Open it in pige, adjust the text, send it.
  - **Expected result:** the draft shows up in pige's draft list, opens prefilled, sends normally, and disappears from webmail Drafts after sending.
  - **Checks:** pull from provider, edit-in-pane, send cleanup of the server copy.

- [ ] **[HIGH]** Deleting a draft in webmail removes it in pige
  - **Steps:** Create a draft in pige, wait for it to reach webmail, delete it in webmail. Wait for a pige sync.
  - **Expected result:** the draft disappears from pige's draft list (as long as you did not change it in pige afterwards).
  - **Checks:** server-side delete propagation.

- [ ] **[HIGH]** Editing on both sides at once: newest wins
  - **Steps:** Make a draft. With the network disconnected, edit it in pige. In webmail (another device or the same account), edit it differently. Reconnect and wait for a sync.
  - **Expected result:** exactly one draft survives, matching whichever edit was saved last by the provider's clock; no duplicates.
  - **Checks:** conflict handling (last-write-wins).

- [ ] **[MEDIUM]** Offline draft saves catch up
  - **Steps:** With the network off, save a draft in pige. Reconnect and wait.
  - **Expected result:** nothing is lost while offline; after reconnect the draft lands in webmail Drafts.
  - **Checks:** offline queueing.

### Sending still works (regression)
- [ ] **[HIGH]** A normal send produces exactly one Sent copy
  - **Steps:** Send an email to yourself (IMAP account). Check the recipient inbox and the account's Sent folder.
  - **Expected result:** mail arrives once; Sent shows exactly one copy; no stray draft remains in Drafts if you sent a draft.
  - **Checks:** send pipeline + draft cleanup after send.

- [ ] **[HIGH]** Bcc stays hidden
  - **Steps:** Send mail with one To recipient and one Bcc recipient.
  - **Expected result:** both receive it; the delivered copy (check the Bcc recipient's source/headers) contains no visible Bcc line.
  - **Checks:** Bcc handling in the new draft/send MIME path.

### Android
- [ ] **[HIGH]** Saving an attachment lands where you picked
  - **Steps:** On the device, open an email with an attachment, tap the save icon on the chip, use the system file dialog to pick a location.
  - **Expected result:** the file is created in the chosen location with the attachment's name and content.
  - **Checks:** SAF single save.

- [ ] **[MEDIUM]** Save all on Android
  - **Steps:** Tap "Save all", pick a folder in the system dialog.
  - **Expected result:** all attachments appear in that folder.
  - **Checks:** SAF folder write.

- [ ] **[MEDIUM]** Opening attachments still works as before
  - **Steps:** Tap an attachment chip (not the save icon).
  - **Expected result:** the file opens in a viewer app, as it did before.
  - **Checks:** no regression on the existing open path.

### First launch after upgrading
- [ ] **[HIGH]** Existing data survives the upgrade
  - **Steps:** Launch the new version with the account(s) and mail you already had. Check accounts, recent messages, and any drafts you had saved locally before.
  - **Expected result:** everything still there; locally saved drafts gradually appear in webmail Drafts over the following syncs (this is the new feature doing its job).
  - **Checks:** database upgrade + push of pre-existing drafts.
