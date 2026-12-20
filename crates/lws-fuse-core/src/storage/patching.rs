//! Changing a part of a file.
//!
//! LWS has `PATCH` for that, but only names a format for JSON. A server can take others, and VCDIFF (RFC 3284)
//! is one for files of any type: see [`delta`](super::delta). The server makes the new content from what it has
//! and the little that it is sent. If it does not, for whatever reason, the whole file can still be uploaded.

use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::Ordering;
use std::time::Duration;

use tracing::{debug, info};

use super::discovery::USUAL_WINDOW;
use super::moving::status;
use super::write::{changed, content};
use super::{Storage, Stored};
use crate::{Result, StoragePath};

/// The RFC registers no media type. This is the one that Halcyon goes by.
pub(super) const VCDIFF: &str = "application/vcdiff";
/// How many bytes a second even a slow server can read and write again.
const SLOWEST: u64 = 10_000_000;

impl Storage {
    /// Whether the server takes such a patch for the file at `path`, which has this `media_type`. Then this is how
    /// much of the file a patch may make at a time.
    ///
    /// No specification says that a server has to, and LWS not how to find out. So this looks for it in two
    /// places: the storage description, and what the server says that it accepts for this file, as any HTTP
    /// server can (RFC 5789, section 3.1). That is asked once for each media type, as it can depend on it.
    pub(crate) async fn can_patch(&self, path: &StoragePath, media_type: &str) -> Option<usize> {
        if self.refuses_patches.load(Ordering::Relaxed) {
            return None;
        }
        // If it does not answer now, another question would only take time.
        let described = self.abilities().await?.patch_window;
        if described.is_some() {
            return described;
        }
        let known = || self.patched_types.lock().unwrap_or_else(|e| e.into_inner());
        let essence = media_type.split(';').next().unwrap_or_default();
        let essence = essence.trim().to_ascii_lowercase();
        let before = known().get(&essence).copied();
        let accepted = match before {
            Some(accepted) => accepted,
            None => {
                let url = self.url_of(path).await.ok()??;
                let formats = match self.patch_formats(&url).await {
                    Ok(formats) => formats,
                    Err(e) => {
                        debug!("Cannot find out how {path} can be changed: {e}");
                        return None;
                    }
                };
                let accepted = formats.iter().any(|format| format == VCDIFF);
                debug!("Patches for {essence}: {formats:?}");
                known().insert(essence, accepted);
                accepted
            }
        };
        accepted.then_some(USUAL_WINDOW)
    }

    /// Changes the file at `path` as the local file `delta` says, which makes it `length` bytes long. Only to be
    /// called if the server [takes that](Self::can_patch). It has to be applied to the version with this `etag`.
    ///
    /// Returns `None` if that has not worked, for a reason that does not keep anybody from uploading the whole
    /// file.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`](crate::ErrorKind::Changed) if the server has another version.
    pub(crate) async fn patch_file(
        &self,
        path: &StoragePath,
        delta: &Path,
        length: u64,
        etag: &str,
    ) -> Result<Option<Stored>> {
        let Some(url) = &self.url_of(path).await? else {
            return Ok(None);
        };
        // It reads all of the file, and writes it again, before it says anything.
        let timeout = self.options.timeout + Duration::from_secs(length / SLOWEST);
        let patch = || async {
            let sent = Arc::default();
            let (body, length) = content(delta, &sent).await?;
            let request = self.client.patch_with(url, body, VCDIFF).if_match(etag);
            let request = request.header("content-length", &length.to_string());
            self.while_working("PATCH", url, &sent, timeout, request.send())
                .await
        };
        let patched = self.with_retries(|| self.with_valid_token(patch)).await;
        let error = match patched {
            Ok(patched) => {
                let sent = std::fs::metadata(delta)
                    .map(|m| m.len())
                    .unwrap_or_default();
                debug!("Sent {sent} bytes with what has changed in {path}, which has {length}");
                let modified = patched.metadata.last_modified_time();
                return Ok(Some(self.replaced(path, url, patched.etag, modified).await));
            }
            Err(e) => e,
        };
        self.tree.forget_listing_of(path); // it may have been changed all the same
        match status(&error) {
            Some(412) => return Err(changed(path, error)),
            // An upload would fail as well.
            Some(401 | 429 | 503 | 507) => return Err(error),
            // So it would be each time: every patch is made in the same way.
            Some(400 | 405 | 415 | 422 | 501) => {
                info!("{error}; uploading whole files from now on");
                self.refuses_patches.store(true, Ordering::Relaxed);
            }
            _ => info!("{error}; uploading all of {path} instead"),
        }
        Ok(None)
    }
}
