//! Creating with `PUT`, which gives a file the name that was asked for.
//!
//! LWS creates with a `POST` to a container, for which a name is only a hint: the server chooses the URL,
//! and the name with it. It has `PUT` for what exists. But it lets a server create what a `PUT` does not
//! find, and what comes of that has the URL that it asked for. A server cannot say whether it does that, so it
//! is tried.

use std::sync::{Arc, Mutex, MutexGuard};

use lws_client::constants::{rel, types};
use lws_client::headers::Link;
use lws_client::model::{ResourceMetadata, UpdateResult};
use lws_client::{Body, Error as RequestError, Url};
use tracing::{debug, warn};

use super::Storage;
use super::moving::status;
use super::request::Twice;
use super::write::{Created, Expected, New, content, exists};
use crate::path::conventional_url;
use crate::{Error, Result, StoragePath};

/// How often a `PUT` may fail, for whatever reason, before the first one has worked.
const CHANCES: u8 = 3;

/// How servers call what belongs to a resource, after that resource: its access rules, its links and its
/// description. A `PUT` there would not create a file, but change who has access, for example.
const RESERVED: [&str; 4] = [".acl", ".acr", ".meta", ".desc"];

/// How often creating with `PUT` may still fail before it is given up; `None` once it has worked.
#[derive(Debug)]
pub(super) struct Chances(Mutex<Option<u8>>);

impl Default for Chances {
    fn default() -> Self {
        Self(Mutex::new(Some(CHANCES)))
    }
}

impl Chances {
    fn left(&self) -> MutexGuard<'_, Option<u8>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn are_left(&self) -> bool {
        *self.left() != Some(0)
    }

    fn are_proven(&self) {
        *self.left() = None;
    }

    /// Takes one away, or `all` of them, unless it has worked before.
    fn lose(&self, all: bool) {
        if let Some(left) = &mut *self.left() {
            *left = if all { 0 } else { left.saturating_sub(1) };
        }
    }
}

/// What came of creating something with `PUT`.
pub(super) enum Put {
    /// It is there now.
    Created(Created),
    /// The server has answered with this status, and nothing was created.
    Refused(u16),
}

impl Storage {
    /// Where a `PUT` would create `name` in `container`, if it makes sense to try.
    pub(super) fn url_to_put(&self, container: &Url, name: &str, directory: bool) -> Option<Url> {
        let lower = name.to_ascii_lowercase();
        let reserved = RESERVED.iter().any(|suffix| lower.ends_with(suffix));
        let holds_names = container.path().ends_with('/') && container.query().is_none();
        if reserved || !holds_names || !self.chances.are_left() {
            return None;
        }
        let path = StoragePath::root().child(name).ok()?;
        Some(conventional_url(container, &path, directory))
    }

    /// Creates `path`, which is in `container`, with a `PUT` to `url`, if there is nothing at that URL.
    pub(super) async fn put_new(
        &self,
        path: &StoragePath,
        container: &Url,
        url: &Url,
        new: New<'_>,
    ) -> Result<Put> {
        let put = || async {
            let sent = Arc::default();
            let request = match new {
                New::Directory => {
                    let kind = Url::parse(types::CONTAINER).expect("a valid constant");
                    let request = self.client.update(url, Body::empty(), "text/turtle");
                    request.link(Link::new(kind, rel::TYPE))
                }
                New::File { source, media_type } => {
                    let (body, length) = content(source, &sent).await?;
                    let request = self.client.update(url, body, media_type);
                    request.header("content-length", &length.to_string())
                }
            };
            let answer = request.if_none_match("*").send();
            self.while_sending("PUT", url, &sent, answer).await
        };
        // Once more would do no harm here. But it would be refused if only the answer was lost, as if
        // somebody else had taken the name.
        let put = || self.with_valid_token(put);
        match self.retrying(Twice::Harmful, put).await {
            Ok(answer) => self.put_made(path, container, url, new, answer).await,
            Err(e) => self.put_failed(path, e).await,
        }
    }

    /// Looks at what a `PUT` has made. It has to be in the container: that a URL begins with that of a
    /// container means nothing in LWS.
    async fn put_made(
        &self,
        path: &StoragePath,
        container: &Url,
        url: &Url,
        new: New<'_>,
        answer: UpdateResult,
    ) -> Result<Put> {
        let directory = new.is_directory();
        let made = &answer.metadata;
        let stated = Some(made.subject()).filter(|at| self.is_ours(at));
        let stated = stated.unwrap_or_else(|| url.clone());
        let fits = made.parent() == Some(container) && is_directory(made) == Some(directory);
        let place = if fits {
            Some(stated.clone())
        } else {
            // The answer does not say so, but the container may.
            self.tree.forget(path);
            let listed = self.member(path).await?;
            let listed = listed.filter(|member| member.directory == directory);
            listed.map(|member| member.url)
        };
        if let Some(place) = place {
            self.chances.are_proven();
            self.look_for_description(made);
            return Ok(Put::Created(Created {
                url: place,
                modified: made.last_modified_time(),
                etag: answer.etag,
            }));
        }
        // Only if it is certain that this was not there before.
        if answer.status == 201 {
            let mut delete = self.client.delete(&stated);
            if let Expected::Version(etag) = Expected::version(answer.etag.as_deref()) {
                delete = delete.if_match(etag);
            }
            if let Err(e) = self.within("DELETE", &stated, delete.send()).await {
                warn!("{stated} is left over from an attempt to create {path}: {e}");
            }
        }
        Ok(Put::Refused(404))
    }

    /// Finds out what the failure of a `PUT` means: it may be a reason to try a `POST`.
    async fn put_failed(&self, path: &StoragePath, error: Error) -> Result<Put> {
        let status = status(&error);
        if let Some(status @ 300..=501) = status {
            // Something has the URL, which need not be in this directory, or had it before it was moved. Or
            // something has gone wrong in the server, perhaps after it was created.
            let taken = matches!(status, 412 | 500) && {
                self.tree.forget(path);
                self.member(path).await?.is_some()
            };
            // For the same reason a `POST` would fail.
            let hopeless = matches!(status, 408 | 413 | 429);
            if !taken && !hopeless {
                debug!("{path} cannot be created with PUT: {error}");
                return Ok(Put::Refused(status));
            }
            return Err(if status == 412 { exists(path) } else { error });
        }
        // Whether it was created is not known.
        self.tree.forget(path);
        // A server that always ends the connection would never get anything. But that it cannot be
        // reached says nothing.
        if matches!(error.request(), Some(RequestError::Transport(e)) if !e.is_connect()) {
            self.chances.lose(false);
        }
        Err(error)
    }

    /// Notes that a `POST` has created what a `PUT` could not, which was refused with `status`.
    pub(super) fn put_was_refused(&self, status: u16) {
        // This is what it says if it only looks for what exists. Others can be about this name.
        self.chances.lose(matches!(status, 404 | 405 | 501));
    }
}

/// Whether an answer is about a directory, if it says.
fn is_directory(answer: &ResourceMetadata) -> Option<bool> {
    let (container, data) = (answer.is_container(), answer.is_data_resource());
    (container || data).then_some(container)
}
