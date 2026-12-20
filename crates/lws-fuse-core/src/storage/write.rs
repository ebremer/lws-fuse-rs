//! Creating, replacing and deleting.

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};

use bytes::BytesMut;
use futures_util::stream;
use lws_client::auth::{RequestParts, ResponseParts};
use lws_client::{Body, Error as RequestError, HttpError, Url};
use reqwest::header::{AUTHORIZATION, HeaderMap};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tracing::{debug, warn};

use super::Storage;
use super::creating::Put;
use super::moving::status;
use super::request::Twice;
use crate::path::name_of;
use crate::{Error, ErrorKind, Result, StoragePath};

/// How much of a file to send at once.
const PIECE: usize = 64 * 1024;
/// How often to try to replace a file that someone else keeps changing.
const OVERWRITES: usize = 3;

/// What an upload has to find on the server. It fails otherwise, instead of overwriting what someone
/// else has put there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    /// Nothing has the name yet.
    Nothing,
    /// The version with this `ETag`.
    Version(String),
    /// Whatever it is, a missing file too.
    Anything,
}

impl Expected {
    /// The version with `etag`. Without one anything goes, and so it does with a weak one, which never
    /// satisfies an `If-Match` (RFC 9110, 13.1.1).
    pub fn version(etag: Option<&str>) -> Self {
        let strong = etag.filter(|etag| !etag.starts_with("W/"));
        strong.map_or(Self::Anything, |etag| Self::Version(etag.to_owned()))
    }
}

/// Where the server put an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    /// Its path. For a new file this can be another than asked for: the server chooses the name.
    pub path: StoragePath,
    /// The `ETag` of the new version, if the server says.
    pub etag: Option<String>,
}

/// What a new resource holds.
#[derive(Clone, Copy)]
pub(crate) enum New<'a> {
    Directory,
    File {
        source: &'a Path,
        media_type: &'a str,
    },
}

impl New<'_> {
    pub(super) fn is_directory(self) -> bool {
        matches!(self, New::Directory)
    }
}

impl Storage {
    /// Uploads the local file `source`, which must not change meanwhile, to the file at `path`. A
    /// missing one is created.
    ///
    /// # Errors
    /// [`ErrorKind::Exists`] and [`ErrorKind::Changed`] if the server does not have what is
    /// `expected`.
    pub async fn upload(
        &self,
        path: &StoragePath,
        source: &Path,
        media_type: &str,
        expected: &Expected,
    ) -> Result<Stored> {
        if *expected == Expected::Nothing {
            // The server would not refuse a name that is taken, but choose another. So look, and at
            // a recent listing rather than at what was once found there.
            if self.member(path).await?.is_some() {
                return Err(exists(path));
            }
            return self.create(path, New::File { source, media_type }).await;
        }
        // Twice, as the file can have been replaced by another with its name.
        for _ in 0..2 {
            let Some(url) = self.url_of(path).await? else {
                break;
            };
            let replaced = match expected {
                Expected::Anything => self.overwrite(path, &url, source, media_type).await,
                _ => self.replace(path, &url, source, media_type, expected).await,
            };
            match replaced {
                Err(e) if e.kind() == ErrorKind::NotFound => self.tree.forget(path),
                result => return result,
            }
            if *expected != Expected::Anything {
                break;
            }
        }
        if *expected != Expected::Anything {
            let message = format!("{path} was deleted on the server since it was read");
            return Err(Error::new(ErrorKind::Changed, message));
        }
        self.create(path, New::File { source, media_type }).await
    }

    /// Replaces the content of the resource at `url`, whatever it is.
    ///
    /// A server can insist on being told which version that is (`428`, RFC 6585), so that nobody
    /// overwrites by mistake what they have not seen. This is no mistake, so it is told the one that it
    /// has at the moment.
    async fn overwrite(
        &self,
        path: &StoragePath,
        url: &Url,
        source: &Path,
        media_type: &str,
    ) -> Result<Stored> {
        if !self.asks_for_versions.load(Ordering::Relaxed) {
            let anything = &Expected::Anything;
            match self.replace(path, url, source, media_type, anything).await {
                // From now on it is told at once, instead of being sent everything twice.
                Err(e) if status(&e) == Some(428) => {
                    self.asks_for_versions.store(true, Ordering::Relaxed);
                }
                result => return result,
            }
        }
        let mut left = OVERWRITES;
        loop {
            left -= 1;
            let current = Expected::version(self.head(url).await?.etag.as_deref());
            match self.replace(path, url, source, media_type, &current).await {
                Err(e) if e.kind() == ErrorKind::Changed && left > 0 => {}
                result => return result,
            }
        }
    }

    /// Replaces the content of the resource at `url`.
    async fn replace(
        &self,
        path: &StoragePath,
        url: &Url,
        source: &Path,
        media_type: &str,
        expected: &Expected,
    ) -> Result<Stored> {
        let put = || async {
            let sent = Arc::default();
            let (body, length) = content(source, &sent).await?;
            let mut request = self.client.update(url, body, media_type);
            request = request.header("content-length", &length.to_string());
            if let Expected::Version(etag) = expected {
                request = request.if_match(etag);
            }
            self.while_sending("PUT", url, &sent, request.send()).await
        };
        let replaced = self.with_retries(|| self.with_valid_token(put)).await;
        // After a failure too: the file may have been replaced, by this or by someone else.
        self.tree.forget_listing_of(path);
        let replaced = replaced.map_err(|e| match e.kind() {
            ErrorKind::Changed => e.meaning(
                ErrorKind::Changed,
                format!("{path} was changed on the server since it was read"),
            ),
            _ => e,
        })?;
        Ok(Stored {
            path: path.clone(),
            etag: self.etag_after(url, replaced.etag).await,
        })
    }

    /// Creates the directory `path`, whose path is returned. This can be another than asked for: the
    /// server chooses the name.
    ///
    /// # Errors
    /// [`ErrorKind::Exists`] if there is something at `path`.
    pub async fn create_directory(&self, path: &StoragePath) -> Result<StoragePath> {
        if path.is_root() || self.member(path).await?.is_some() {
            return Err(exists(path));
        }
        Ok(self.create(path, New::Directory).await?.path)
    }

    /// Creates a resource, which has the name that was asked for if the server creates with `PUT`. If it
    /// does not, the server has the last word. It chooses another name if there is something with this
    /// one, so this is only for names that are certainly not taken.
    pub(crate) async fn create(&self, path: &StoragePath, new: New<'_>) -> Result<Stored> {
        let Some((parent, name)) = path.split() else {
            return Err(exists(path));
        };
        let container = &self.container_url(&parent).await?;
        let mut refused = None;
        if let Some(url) = self.url_to_put(container, name, new.is_directory()) {
            match self.put_new(path, container, &url, new).await? {
                Put::Created(url, etag) => return Ok(self.settled(path, new, url, etag).await),
                Put::Refused(status) => refused = Some(status),
            }
        }
        let stored = self.post_new(path, container, new).await?;
        if let Some(status) = refused {
            self.put_was_refused(status);
        }
        Ok(stored)
    }

    /// Creates `path` with a `POST` to the `container` it is in. The name is only a hint for that.
    async fn post_new(&self, path: &StoragePath, container: &Url, new: New<'_>) -> Result<Stored> {
        let Some((parent, name)) = path.split() else {
            return Err(exists(path));
        };
        let post = || async {
            let sent = Arc::default();
            let request = match new {
                New::Directory => self.client.create_container(container),
                New::File { source, media_type } => {
                    let (body, length) = content(source, &sent).await?;
                    let request = self.client.create(container, body, media_type);
                    request.header("content-length", &length.to_string())
                }
            };
            let answer = request.slug(name).send();
            self.while_sending("POST", container, &sent, answer).await
        };
        let post = || self.with_valid_token(post);
        let created = self.retrying(Twice::Harmful, post).await;
        // After a failure too: if only the answer was lost, the resource exists now.
        self.tree.forget(path);
        let created = match created {
            Ok(created) => Ok(created),
            // It was created, but the answer does not say where.
            Err(e) if matches!(e.request(), Some(RequestError::Protocol(_))) => Err(e),
            Err(e) => {
                return Err(match e.kind() {
                    ErrorKind::Conflict => exists(path),
                    ErrorKind::NotFound => {
                        self.tree.forget(&parent);
                        e.meaning(ErrorKind::NotFound, format!("no such directory: {parent}"))
                    }
                    _ => e,
                });
            }
        };
        let (url, etag) = match created {
            Ok(created) if self.is_ours(&created.location) => {
                (created.location, created.metadata.etag)
            }
            unknown => {
                // Not followed to another origin, where requests would take the credentials along.
                let Some(member) = self.member(path).await.unwrap_or_default() else {
                    return match unknown {
                        Err(e) if new.is_directory() => Err(e),
                        _ => {
                            warn!("The server does not say where in the storage it put {path}");
                            Ok(Stored {
                                path: path.clone(),
                                etag: None,
                            })
                        }
                    };
                };
                (member.url, None)
            }
        };
        Ok(self.settled(path, new, url, etag).await)
    }

    /// Notes that what was to be created at `path` is now at `url`, which says what it is called.
    async fn settled(
        &self,
        path: &StoragePath,
        new: New<'_>,
        url: Url,
        etag: Option<String>,
    ) -> Stored {
        let chosen = name_of(&url).and_then(|name| path.split()?.0.child(&name).ok());
        let chosen = chosen.unwrap_or_else(|| path.clone());
        if chosen != *path {
            warn!("The server chose another name for {path}: {chosen}");
        }
        self.tree.place(&chosen, url.clone(), new.is_directory());
        Stored {
            path: chosen,
            etag: if new.is_directory() {
                None
            } else {
                self.etag_after(&url, etag).await
            },
        }
    }

    /// The `ETag` after a change, which the answer has to state for a `GET` or `HEAD` only. Without it
    /// the next change could not be made conditional.
    async fn etag_after(&self, url: &Url, stated: Option<String>) -> Option<String> {
        if stated.is_some() {
            return stated;
        }
        match self.head(url).await {
            Ok(found) => found.etag,
            Err(e) => {
                debug!("The new ETag of {url} is unknown: {e}");
                None
            }
        }
    }

    /// Deletes the file or the empty directory at `path`.
    ///
    /// # Errors
    /// [`ErrorKind::NotEmpty`] if a directory has members. The server may know of some that it does
    /// not list, since this user has no access to them.
    pub async fn delete(&self, path: &StoragePath, directory: bool) -> Result<()> {
        self.delete_if(path, directory, &Expected::Anything).await
    }

    /// Deletes the file at `path`, if it is what is `expected`.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if it has been changed since. It is certainly still there then.
    pub async fn delete_version(&self, path: &StoragePath, expected: &Expected) -> Result<()> {
        self.delete_if(path, false, expected).await
    }

    async fn delete_if(
        &self,
        path: &StoragePath,
        directory: bool,
        expected: &Expected,
    ) -> Result<()> {
        if path.is_root() {
            let message = "the root of the storage cannot be deleted";
            return Err(Error::new(ErrorKind::Forbidden, message));
        }
        let Some(url) = self.url_of(path).await? else {
            let message = format!("no such file or directory: {path}");
            return Err(Error::new(ErrorKind::NotFound, message));
        };
        let delete = || {
            let mut request = self.client.delete(&url);
            if let Expected::Version(etag) = expected {
                request = request.if_match(etag);
            }
            self.within("DELETE", &url, request.send())
        };
        match self.with_retries(delete).await {
            // That it is gone was the point, whoever did it. (LWS also lets a server say it this way.)
            Err(e) if e.kind() == ErrorKind::NotFound => {}
            // So can this mean, if the answer to the first attempt was lost: what is gone has no version.
            Err(e) if e.kind() == ErrorKind::Changed => match self.head(&url).await {
                Err(gone) if gone.kind() == ErrorKind::NotFound => {}
                Err(unknown) => return Err(unknown),
                Ok(_) => {
                    self.tree.forget_listing_of(path);
                    let message = format!("{path} was changed on the server since it was read");
                    return Err(e.meaning(ErrorKind::Changed, message));
                }
            },
            Err(e) if e.kind() == ErrorKind::Conflict && directory => {
                return Err(e.meaning(ErrorKind::NotEmpty, format!("{path} is not empty")));
            }
            result => result?,
        }
        self.tree.forget(path);
        Ok(())
    }

    /// Makes a request with a streamed body, and once more if it was refused for want of a token, or of
    /// another one, and there is one. With a body that it can send again, `lws-client` does that itself.
    pub(super) async fn with_valid_token<T, F, A>(&self, mut attempt: F) -> Result<T>
    where
        F: FnMut() -> A,
        A: Future<Output = Result<T>>,
    {
        let error = match attempt().await {
            Err(e) => e,
            made => return made,
        };
        let refused = match error.request() {
            Some(RequestError::Unauthorized(refused)) => refused,
            _ => return Err(error),
        };
        if self.sign_in_for(refused).await? {
            return attempt().await;
        }
        Err(error)
    }

    /// Does what the refusal of a request says, to get a token for the next attempt.
    async fn sign_in_for(&self, refused: &HttpError) -> Result<bool> {
        let Some(authenticator) = &self.authenticator else {
            return Ok(false);
        };
        let mut request = RequestParts {
            method: refused.method.clone(),
            url: refused.url.clone(),
            headers: HeaderMap::new(),
        };
        let response = ResponseParts {
            status: refused.status,
            url: refused.url.clone(),
            headers: refused.headers.clone(),
        };
        // As it was when it was refused.
        authenticator.authorize(&mut request).await?;
        if !authenticator.handle_challenge(&request, &response).await? {
            return Ok(false);
        }
        // It keeps the token that it gives out here, and the next attempt gets the same.
        request.headers.remove(AUTHORIZATION);
        authenticator.authorize_retry(&mut request).await?;
        Ok(true)
    }
}

pub(super) fn exists(path: &StoragePath) -> Error {
    let message = format!("there is something at {path} already");
    Error::new(ErrorKind::Exists, message)
}

/// The content of the local file `source` as a request's body, and its length. Each piece sent is
/// counted in `sent`.
pub(super) async fn content(source: &Path, sent: &Arc<AtomicU64>) -> Result<(Body, u64)> {
    let failed = |e: io::Error| Error::local("cannot read the local copy to upload", &e);
    let file = File::open(source).await.map_err(failed)?;
    let length = file.metadata().await.map_err(failed)?.len();
    let pieces = stream::try_unfold((file, sent.clone()), |(mut file, sent)| async move {
        let mut piece = BytesMut::with_capacity(PIECE);
        let read = file.read_buf(&mut piece).await?;
        sent.fetch_add(1, Ordering::Relaxed);
        Ok::<_, io::Error>((read > 0).then(|| (piece.freeze(), (file, sent))))
    });
    let body = reqwest::Body::wrap_stream(pieces);
    Ok((Body::from_reqwest(body), length))
}
