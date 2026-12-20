//! Creating, replacing and deleting.

use std::future::Future;
use std::io;
use std::path::Path;
use std::sync::Arc;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::SystemTime;

use bytes::BytesMut;
use futures_util::stream;
use httpdate::fmt_http_date;
use lws_client::auth::{RequestParts, ResponseParts};
use lws_client::{Body, Error as RequestError, HttpError, Url};
use reqwest::header::{AUTHORIZATION, HeaderMap};
use tokio::fs::File;
use tokio::io::AsyncReadExt;
use tracing::{debug, warn};

use super::creating::Put;
use super::moving::status;
use super::request::Twice;
use super::{Member, Storage};
use crate::{Error, ErrorKind, Result, StoragePath};

/// How much of a file to send at once.
const PIECE: usize = 64 * 1024;
/// How often to try to replace a file that someone else keeps changing.
const OVERWRITES: usize = 3;
/// What a change is refused with if the server has a version that was modified later than the date in it. A date has
/// whole seconds, so a change in the same second is not noticed. It is only sent where there is no strong `ETag`.
const IF_UNMODIFIED_SINCE: &str = "if-unmodified-since";

/// What an upload has to find on the server. It fails otherwise, instead of overwriting what someone
/// else has put there.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Expected {
    /// Nothing has the name yet.
    Nothing,
    /// The version with this `ETag`.
    Version(String),
    /// The version that was last modified at this time, as far as the server's dates tell, which are whole
    /// seconds. For one without a usable `ETag`.
    Dated(SystemTime),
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

    /// The version with `etag`, if that is a strong one, or else the one that was last `modified` at that time, if
    /// the server has said so. Without either anything goes.
    pub fn of(etag: Option<&str>, modified: Option<SystemTime>) -> Self {
        match Self::version(etag) {
            Self::Anything => modified.map_or(Self::Anything, Self::Dated),
            version => version,
        }
    }
}

/// Where the server put an upload.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Stored {
    /// Its path. For a new file this can be another than asked for, if somebody else has just created something
    /// there.
    pub path: StoragePath,
    /// The `ETag` of the new version, if the server says.
    pub etag: Option<String>,
    /// When the new version was last modified, if the server says. Without a strong `ETag`, that tells it.
    pub modified: Option<SystemTime>,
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

/// Where the server has put something new, and what it says about that.
pub(super) struct Created {
    pub url: Url,
    pub etag: Option<String>,
    pub modified: Option<SystemTime>,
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
                Expected::Dated(at) => {
                    let expected = self.version_of(path, &url, *at).await;
                    match expected {
                        Ok(expected) => {
                            self.replace(path, &url, source, media_type, &expected)
                                .await
                        }
                        Err(e) => Err(e),
                    }
                }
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

    /// The version of the resource at `url`, if it was last modified at the time `at`: its `ETag`, if that is a strong
    /// one, or else that time. A server may not look at the time when it is sent, so it is compared here, too.
    async fn version_of(&self, path: &StoragePath, url: &Url, at: SystemTime) -> Result<Expected> {
        let found = self.head(url).await?;
        if found.last_modified_time().map(seconds) == Some(seconds(at)) {
            return Ok(Expected::of(found.etag.as_deref(), Some(at)));
        }
        let message = format!("{path} was changed on the server since it was read");
        Err(Error::new(ErrorKind::Changed, message))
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
            let found = self.head(url).await?;
            let current = Expected::of(found.etag.as_deref(), found.last_modified_time());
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
            request = match expected {
                Expected::Version(etag) => request.if_match(etag),
                Expected::Dated(at) => request.header(IF_UNMODIFIED_SINCE, &fmt_http_date(*at)),
                _ => request,
            };
            self.while_sending("PUT", url, &sent, request.send()).await
        };
        let replaced = self.with_retries(|| self.with_valid_token(put)).await;
        let replaced = replaced.map_err(|e| {
            // The file may have been replaced all the same, by this or by someone else.
            self.tree.forget_listing_of(path);
            match e.kind() {
                ErrorKind::Changed => changed(path, e),
                _ => e,
            }
        })?;
        let modified = replaced.metadata.last_modified_time();
        Ok(self.replaced(path, url, replaced.etag, modified).await)
    }

    /// Notes that the resource at `url` has other content now, in the version with this `ETag` and date, as far as
    /// they were stated.
    pub(super) async fn replaced(
        &self,
        path: &StoragePath,
        url: &Url,
        etag: Option<String>,
        modified: Option<SystemTime>,
    ) -> Stored {
        self.tree.replaced(path);
        let (etag, modified) = self.version_after(url, etag, modified).await;
        Stored {
            path: path.clone(),
            etag,
            modified,
        }
    }

    /// Creates the directory `path`, whose path is returned. This can be another than asked for, if somebody else
    /// has just created something there.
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
    /// does not, the server has the last word, and it is only [shown](super::names) under that name. This is for
    /// names that are not taken, as far as that is known.
    pub(crate) async fn create(&self, path: &StoragePath, new: New<'_>) -> Result<Stored> {
        let Some((parent, name)) = path.split() else {
            return Err(exists(path));
        };
        let container = &self.container_url(&parent).await?;
        let mut refused = None;
        if let Some(url) = self.url_to_put(container, name, new.is_directory()) {
            match self.put_new(path, container, &url, new).await? {
                Put::Created(created) => return Ok(self.settled(path, new, created).await),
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
        if created.is_err() {
            self.tree.forget(path); // if only the answer was lost, the resource exists now
        }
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
        if let Ok(created) = &created {
            self.look_for_description(&created.metadata);
        }
        let created = match created {
            Ok(created) if self.is_ours(&created.location) => Created {
                modified: created.metadata.last_modified_time(),
                url: created.location,
                etag: created.metadata.etag,
            },
            unknown => {
                self.tree.forget(path);
                // Not followed to another origin, where requests would take the credentials along.
                let Some(member) = self.member(path).await.unwrap_or_default() else {
                    return match unknown {
                        Err(e) if new.is_directory() => Err(e),
                        _ => {
                            warn!("The server does not say where in the storage it put {path}");
                            Ok(Stored {
                                path: path.clone(),
                                etag: None,
                                modified: None,
                            })
                        }
                    };
                };
                Created {
                    url: member.url,
                    etag: None,
                    modified: member.modified,
                }
            }
        };
        Ok(self.settled(path, new, created).await)
    }

    /// Notes where that is now which was to be created at `path`.
    async fn settled(&self, path: &StoragePath, new: New<'_>, created: Created) -> Stored {
        let Created {
            url,
            etag,
            modified,
        } = created;
        let place = self.place_of_new(path, &url, new.is_directory()).await;
        let media_type = match new {
            New::Directory => None,
            New::File { media_type, .. } => Some(media_type.to_owned()),
        };
        let name = place.split().map(|(_, name)| name.to_owned());
        let member = Member {
            name: name.unwrap_or_default(),
            url: url.clone(),
            directory: new.is_directory(),
            // The server is asked for it when somebody wants to know. It can be another than that of what was
            // uploaded: some store RDF as data, and write it differently.
            size: None,
            modified,
            media_type,
        };
        self.tree.put(&place, member);
        let (etag, modified) = if new.is_directory() {
            (None, None)
        } else {
            self.version_after(&url, etag, modified).await
        };
        Stored {
            path: place,
            etag,
            modified,
        }
    }

    /// What tells the version after a change: its `ETag`, and when it was last modified. The answer to a change need
    /// not state them, only that to a `GET` or `HEAD`. Without them the next change could not be made conditional.
    async fn version_after(
        &self,
        url: &Url,
        etag: Option<String>,
        modified: Option<SystemTime>,
    ) -> (Option<String>, Option<SystemTime>) {
        let is_strong = Expected::version(etag.as_deref()) != Expected::Anything;
        if is_strong || (etag.is_some() && modified.is_some()) {
            return (etag, modified);
        }
        match self.head(url).await {
            Ok(found) => {
                let modified = found.last_modified_time();
                (found.etag, modified)
            }
            Err(e) => {
                debug!("The new version of {url} is unknown: {e}");
                (etag, modified)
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
            let request = self.client.delete(&url);
            let request = match expected {
                Expected::Version(etag) => request.if_match(etag),
                Expected::Dated(at) => request.header(IF_UNMODIFIED_SINCE, &fmt_http_date(*at)),
                _ => request,
            };
            self.within("DELETE", &url, request.send())
        };
        let mut deleted = self.with_retries(delete).await;
        let is_not_empty = matches!(&deleted, Err(e) if e.kind() == ErrorKind::Conflict);
        if directory && is_not_empty && self.delete_names(path).await {
            deleted = self.with_retries(delete).await;
        }
        match deleted {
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
        self.tree.remove(path);
        if let Some((parent, name)) = path.split() {
            self.names.remove(&parent, name, &url);
        }
        if directory {
            self.names.forget(path);
        }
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

/// A time in whole seconds since 1970, as HTTP has them.
fn seconds(time: SystemTime) -> u64 {
    let since = time.duration_since(SystemTime::UNIX_EPOCH);
    since.unwrap_or_default().as_secs()
}

/// What a `412` to a change of the content of `path` means.
pub(super) fn changed(path: &StoragePath, error: Error) -> Error {
    let message = format!("{path} was changed on the server since it was read");
    error.meaning(ErrorKind::Changed, message)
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
