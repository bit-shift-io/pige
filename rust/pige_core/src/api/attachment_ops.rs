//! Opening and saving attachments, and opening links.

use super::*;

/// Open a URL with the platform's default handler. Synchronous because the
/// opener resolves immediately.
pub fn open_url(url: &str) -> Result<(), String> {
    let guard = lock_state();
    let state = guard
        .as_ref()
        .ok_or_else(|| "pige api is not initialized".to_string())?;
    // Every platform opener gets only http(s) and mailto URLs with a host or
    // address: a message body cannot launch `file:` or custom handlers.
    let url = crate::platform::opener::checked_url(url)?;
    state.config.opener.open_url(url)
}

/// Fetch and cache one attachment, returning its on-disk cache file.
///
/// Cached bytes are reused across opens and saves. The first resolution
/// fetches the raw message, extracts the requested part, writes it below
/// `cache_dir/attachments`, records the metadata and cache path, and only then
/// returns the file path. Parts over [`crate::mail::MAX_ATTACHMENT_BYTES`] are
/// rejected before they are written.
pub(super) async fn attachment_cache_path(
    message: &MessageId,
    part: &str,
) -> Result<PathBuf, String> {
    let (config, account, remote, cached_path, ctx) = {
        let guard = lock_state();
        let state = guard
            .as_ref()
            .ok_or_else(|| "pige api is not initialized".to_string())?;

        let stored_message = state
            .store
            .message(message)
            .map_err(|error| format!("read message: {error}"))?
            .ok_or_else(|| format!("unknown message {message}"))?;
        let account = find_account(&state.store, &stored_message.account_id)?;
        // The remote identity names the attachment fetch; the provider resolves
        // the part within the message it owns.
        let remote = state.store.remote_message(&account.id, message).ok();
        let cached_path = state
            .store
            .attachment(message, part)
            .map_err(|error| format!("read attachment: {error}"))?
            .and_then(|attachment| attachment.cached_path)
            .and_then(|path| verified_cached_attachment(&state.config.cache_dir, &path));
        let ctx = state
            .sessions
            .context(&account.id, INTERACTIVE_TIMEOUT)
            .ok();
        (state.config.clone(), account, remote, cached_path, ctx)
    };

    let path = match cached_path {
        Some(path) => path,
        None => {
            let Some(remote) = remote else {
                return Err("this message has no remote identity to fetch".to_string());
            };
            let Some(ctx) = ctx else {
                return Err(not_initialized_message());
            };

            // The provider body fetch records each part's metadata and remote
            // id; without it there is nothing to name the fetch or the file.
            let metadata = {
                let guard = lock_state();
                let state = guard.as_ref().ok_or_else(not_initialized_message)?;
                state
                    .store
                    .attachment(message, part)
                    .map_err(|error| format!("read attachment: {error}"))?
            };
            // When the part was not cached yet, fetch the body once to learn its
            // descriptors. Its original bytes (when the provider supplies them)
            // are reused so an IMAP message is never downloaded twice for the
            // same open; a provider with no raw form falls back to an explicit
            // `attachment` fetch named by the persisted remote descriptor.
            let (metadata, prefetched) = match metadata {
                Some(metadata) => (metadata, None),
                None => {
                    let providers = config.providers.clone();
                    let account = account.clone();
                    let remote_body = remote.clone();
                    let content = body::fetch_body(&providers, &account, &ctx, &remote_body)
                        .await
                        .map_err(|error| error.to_string())?;
                    let guard = lock_state();
                    let state = guard.as_ref().ok_or_else(not_initialized_message)?;
                    body::cache_body_content(&state.store, message, &content);
                    let metadata = state
                        .store
                        .attachment(message, part)
                        .map_err(|error| format!("read attachment: {error}"))?
                        .ok_or_else(|| {
                            format!("attachment part {part} is not present in the message")
                        })?;
                    (metadata, Some(content))
                }
            };

            // Reject a known oversized part before downloading it again.
            check_attachment_size(metadata.part.size).map_err(|error| error.to_string())?;

            let bytes = match prefetched.as_ref().and_then(|content| content.raw.clone()) {
                Some(raw) => attachment_bytes(&raw, &metadata.part.part_id).ok_or_else(|| {
                    format!(
                        "attachment part {} could not be decoded",
                        metadata.part.part_id
                    )
                })?,
                None => {
                    // Prefer the provider's remote id; fall back to the local
                    // MIME part id for a part cached before the remote id column
                    // existed.
                    let remote_attachment = {
                        let guard = lock_state();
                        let state = guard.as_ref().ok_or_else(not_initialized_message)?;
                        state
                            .store
                            .attachment_remote_id(message, part)
                            .map_err(|error| format!("read attachment remote id: {error}"))?
                            .unwrap_or_else(|| RemoteAttachmentId::from(part.to_string()))
                    };

                    let providers = config.providers.clone();
                    let account = account.clone();
                    let remote_message = remote.clone();
                    let remote_attachment_for_fetch = remote_attachment.clone();
                    body::fetch_attachment(
                        &providers,
                        &account,
                        &ctx,
                        &remote_message,
                        &remote_attachment_for_fetch,
                    )
                    .await?
                }
            };
            check_attachment_size(bytes.len() as u64).map_err(|error| error.to_string())?;

            let path = cache_attachment(&config.cache_dir, message, &metadata.part, &bytes)
                .map_err(|error| error.to_string())?;

            {
                let guard = lock_state();
                let state = guard.as_ref().ok_or_else(not_initialized_message)?;
                state
                    .store
                    .set_attachment_cached_path(message, &metadata.part.part_id, &path)
                    .map_err(|error| format!("store attachment path: {error}"))?;
            }

            path
        }
    };
    Ok(path)
}

/// Fetch one attachment into the cache and return its file, without opening
/// it. The in-app image preview reads the file from here.
pub async fn attachment_file(message: &MessageId, part: &str) -> Result<PathBuf, String> {
    attachment_cache_path(message, part).await
}

/// Open one attachment through the platform viewer.
pub async fn open_attachment(message: &MessageId, part: &str) -> Result<PathBuf, String> {
    let path = attachment_cache_path(message, part).await?;
    let opener = {
        let guard = lock_state();
        guard
            .as_ref()
            .ok_or_else(not_initialized_message)?
            .config
            .opener
            .clone()
    };
    opener.open_file(&path)?;
    Ok(path)
}

/// Save one attachment to the user-chosen `destination`, replacing any
/// existing file. The verified cache/fetch pipeline is shared with
/// [`open_attachment`], so an attachment already in the cache is never
/// re-downloaded.
pub async fn save_attachment_to(
    message: &MessageId,
    part_id: &str,
    destination: &Path,
) -> Result<PathBuf, String> {
    let cached = attachment_cache_path(message, part_id).await?;
    write_saved_attachment(&cached, destination)?;
    Ok(destination.to_path_buf())
}

/// Save all: write every named attachment part into `directory`, each under
/// its hardened filename, replacing existing files. Returns the written paths
/// in MIME order.
pub async fn save_attachments_to(
    message: &MessageId,
    parts: &[AttachmentPart],
    directory: &Path,
) -> Result<Vec<PathBuf>, String> {
    let mut written: Vec<PathBuf> = Vec::with_capacity(parts.len());
    for part in parts {
        let cached = attachment_cache_path(message, &part.part_id).await?;
        let base = safe_attachment_filename(&part.filename, "attachment");
        // Never replace a file already in the folder, nor one written earlier
        // in this batch (two parts named `image.png`): number the copy instead.
        let name = unique_file_name(&base, |candidate| {
            let path = directory.join(candidate);
            path.exists() || written.contains(&path)
        });
        let destination = directory.join(name);
        write_new_attachment(&cached, &destination)?;
        written.push(destination);
    }
    Ok(written)
}

/// `name`, or `name (1).ext`, `name (2).ext`, ... — the first that `taken`
/// does not reject.
pub(crate) fn unique_file_name(name: &str, taken: impl Fn(&str) -> bool) -> String {
    if !taken(name) {
        return name.to_string();
    }
    let (stem, extension) = match name.rfind('.') {
        Some(dot) if dot > 0 => (&name[..dot], &name[dot..]),
        _ => (name, ""),
    };
    (1..10_000)
        .map(|n| format!("{stem} ({n}){extension}"))
        .find(|candidate| !taken(candidate))
        .unwrap_or_else(|| format!("{stem} ({}){extension}", std::process::id()))
}

/// Copy one cached attachment to a destination that must not exist yet.
pub(super) fn write_new_attachment(cached: &Path, destination: &Path) -> Result<(), String> {
    use std::io::Write as _;
    let bytes = std::fs::read(cached).map_err(|error| format!("read attachment: {error}"))?;
    check_attachment_size(bytes.len() as u64).map_err(|error| error.to_string())?;
    let mut file = std::fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(destination)
        .map_err(|error| format!("write attachment: {error}"))?;
    file.write_all(&bytes)
        .map_err(|error| format!("write attachment: {error}"))
}

/// Save one attachment's bytes to `uri`, a SAF document the user picked on
/// Android. The bytes cross the bridge in one call and the target is never
/// stored. The verified cache/fetch pipeline is shared with
/// [`save_attachment_to`], so a cached attachment is never re-downloaded.
pub async fn save_attachment_to_uri(
    message: &MessageId,
    part_id: &str,
    uri: &str,
    name: &str,
    mime: &str,
    picker: &dyn DocumentPicker,
) -> Result<(), String> {
    let bytes = cached_attachment_bytes(message, part_id).await?;
    picker.write_to_uri(uri, name, mime, &bytes)
}

/// Save all into `tree_uri`, a SAF document tree the user picked on Android:
/// one document per named attachment part, each under its hardened filename,
/// in MIME order. The tree target is never stored.
pub async fn save_attachments_to_tree(
    message: &MessageId,
    parts: &[AttachmentPart],
    tree_uri: &str,
    picker: &dyn DocumentPicker,
) -> Result<(), String> {
    let mut used: Vec<String> = Vec::with_capacity(parts.len());
    for part in parts {
        let bytes = cached_attachment_bytes(message, &part.part_id).await?;
        let base = safe_attachment_filename(&part.filename, "attachment");
        let name = unique_file_name(&base, |candidate| used.iter().any(|n| n == candidate));
        picker.write_to_uri(tree_uri, &name, &part.content_type, &bytes)?;
        used.push(name);
    }
    Ok(())
}

/// One attachment's bytes through the same verified cache-first pipeline as
/// [`open_attachment`], capped like every other attachment write.
pub(super) async fn cached_attachment_bytes(
    message: &MessageId,
    part_id: &str,
) -> Result<Vec<u8>, String> {
    let cached = attachment_cache_path(message, part_id).await?;
    let bytes = std::fs::read(&cached).map_err(|error| format!("read attachment: {error}"))?;
    check_attachment_size(bytes.len() as u64).map_err(|error| error.to_string())?;
    Ok(bytes)
}

/// Copy one cached attachment file over `destination`. The 25 MiB cap is
/// enforced again on the bytes actually copied.
pub(super) fn write_saved_attachment(cached: &Path, destination: &Path) -> Result<(), String> {
    let bytes = std::fs::read(cached).map_err(|error| format!("read attachment: {error}"))?;
    check_attachment_size(bytes.len() as u64).map_err(|error| error.to_string())?;
    std::fs::write(destination, bytes).map_err(|error| format!("write attachment: {error}"))?;
    Ok(())
}

/// Accept a recorded cache path only when it still resolves to a regular file
/// below the attachments directory. This keeps a stale or tampered row from
/// handing an arbitrary file to the platform opener.
pub(super) fn verified_cached_attachment(cache_dir: &Path, path: &Path) -> Option<PathBuf> {
    let root = cache_dir.join("attachments");
    if !path.starts_with(&root) || !path.is_file() {
        return None;
    }
    let metadata = std::fs::metadata(path).ok()?;
    if check_attachment_size(metadata.len()).is_err() {
        return None;
    }
    let canonical_root = std::fs::canonicalize(&root).ok()?;
    let canonical_path = std::fs::canonicalize(path).ok()?;
    canonical_path
        .starts_with(&canonical_root)
        .then(|| path.to_path_buf())
}
