//! Attributes and content.

use std::io;
use std::path::Path;
use std::time::SystemTime;

use lws_client::Url;
use lws_client::model::ResourceMetadata;
use tokio::fs::File;
use tokio::io::AsyncWriteExt;
use tracing::debug;

use super::{Attributes, Beside, Storage};
use crate::{Error, ErrorKind, Result, StoragePath};

/// The bytes of a range.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RangeRead {
    /// Fewer bytes than asked for only at the end of the file.
    pub data: Vec<u8>,
    /// The server sent the file from its beginning instead of the range. Reading it range by range
    /// transfers it again each time, so it is better [downloaded](Storage::download) once.
    pub range_ignored: bool,
    /// The `ETag` of the version that this is of.
    pub etag: Option<String>,
    /// When the version that this is of was last modified.
    pub modified: Option<SystemTime>,
}

impl RangeRead {
    /// What tells the version that this is of, if the server says.
    pub(crate) fn validator(&self) -> Option<Validator> {
        Validator::of(self.etag.as_deref(), self.modified)
    }
}

/// What tells one version of a file from another, as far as the server says.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum Validator {
    /// Its `ETag`, without what says that it is weak. A weak one can stay the same for another version, if the server
    /// takes that for as good, but one that is not the same is certainly of another (RFC 9110, 8.8.3.2).
    Tag(String),
    /// Without an `ETag`, when it was last modified. That has whole seconds, so another version in the same second is
    /// not seen.
    Date(SystemTime),
}

impl Validator {
    fn of(etag: Option<&str>, modified: Option<SystemTime>) -> Option<Self> {
        match (etag, modified) {
            (Some(etag), _) => Some(Self::Tag(etag.trim_start_matches("W/").to_owned())),
            (None, Some(at)) => Some(Self::Date(at)),
            (None, None) => None,
        }
    }
}

/// A file that was [downloaded](Storage::download).
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Download {
    /// The size in bytes.
    pub length: u64,
    /// The `ETag` of the version downloaded.
    pub etag: Option<String>,
    /// The `Content-Type`, with any parameters.
    pub media_type: Option<String>,
    /// When it was last modified.
    pub modified: Option<SystemTime>,
    /// What belongs to it.
    pub beside: Beside,
}

/// What a file is at the moment, and what belongs to it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Version {
    /// Its `ETag`, if the server says.
    pub etag: Option<String>,
    /// What belongs to it.
    pub beside: Beside,
}

/// One answer to a range request.
struct Part {
    data: Vec<u8>,
    range_ignored: bool,
    /// The size of the whole file, if the answer says so.
    total: Option<u64>,
    etag: Option<String>,
    modified: Option<SystemTime>,
}

impl Storage {
    /// The attributes of what is at `path`, or `None` if there is nothing. They come from the listing
    /// of its directory; the file itself is only asked for when that leaves out the size, and a directory when
    /// its date has changed since (see [`date_of`](Self::date_of)).
    pub async fn stat(&self, path: &StoragePath) -> Result<Option<Attributes>> {
        self.stat_with(path, true).await
    }

    /// The same, but the date of a directory is the one in the listing, which can be old. For what only needs
    /// to know whether something is there, and what.
    pub async fn stat_as_listed(&self, path: &StoragePath) -> Result<Option<Attributes>> {
        self.stat_with(path, false).await
    }

    async fn stat_with(&self, path: &StoragePath, dated: bool) -> Result<Option<Attributes>> {
        if path.is_root() {
            return match self.head(&self.root).await {
                Ok(found) => Ok(Some(Attributes::directory(found.last_modified_time()))),
                Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
                Err(e) => Err(e),
            };
        }
        let Some(member) = self.member(path).await? else {
            return Ok(None);
        };
        if member.directory {
            let modified = match dated {
                true => self.date_of(path, &member).await,
                false => member.modified,
            };
            return Ok(Some(Attributes::directory(modified)));
        }
        let mut attributes = Attributes {
            directory: false,
            size: member.size.unwrap_or_default(),
            modified: member.modified,
            media_type: member.media_type,
        };
        if member.size.is_none() {
            let found = match self.head(&member.url).await {
                Ok(found) => found,
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    self.forget_if_missing(path, &e);
                    return Ok(None);
                }
                Err(e) => return Err(e),
            };
            attributes.size = self.size_of(&member.url, &found).await;
            attributes.modified = found.last_modified_time().or(attributes.modified);
            attributes.media_type = found.content_type.or(attributes.media_type);
        }
        Ok(Some(attributes))
    }

    /// The `ETag` of the file at `path` now, if the server says.
    pub async fn etag(&self, path: &StoragePath) -> Result<Option<String>> {
        Ok(self.headers_of(path).await?.etag)
    }

    /// What the file at `path` is now, without its content.
    pub async fn version(&self, path: &StoragePath) -> Result<Version> {
        let found = self.headers_of(path).await?;
        Ok(Version {
            beside: self.beside(&found),
            etag: found.etag,
        })
    }

    /// What a [download](Self::download) of the file at `path` would say about it now, if the server also sends parts
    /// of it. This asks for one of them, as the `Content-Length` of a `HEAD` can be of something else, such as a
    /// compressed form.
    pub(crate) async fn about(&self, path: &StoragePath) -> Result<Option<Download>> {
        let Some(url) = self.url_of(path).await? else {
            return Ok(None);
        };
        let answer = self
            .with_retries(|| self.get(&url, None, Some((0, 0))))
            .await?;
        let found = answer.metadata;
        let length = total(found.content_range()).filter(|_| found.status == 206);
        Ok(length.map(|length| self.downloaded(length, found)))
    }

    fn downloaded(&self, length: u64, found: ResourceMetadata) -> Download {
        Download {
            length,
            beside: self.beside(&found),
            modified: found.last_modified_time(),
            etag: found.etag,
            media_type: found.content_type,
        }
    }

    async fn headers_of(&self, path: &StoragePath) -> Result<ResourceMetadata> {
        let Some(url) = self.url_of(path).await? else {
            let message = format!("no such file: {path}");
            return Err(Error::new(ErrorKind::NotFound, message));
        };
        let found = self.head(&url).await;
        found.inspect_err(|e| self.forget_if_missing(path, e))
    }

    /// The size of the file at `url`, whose headers are `found`. HTTP lets a server leave out the
    /// `Content-Length` of a `HEAD`; LWS servers must support ranges, whose answers state the size.
    /// 0 if that does not help either.
    pub(super) async fn size_of(&self, url: &Url, found: &ResourceMetadata) -> u64 {
        if let Some(size) = found.content_length {
            return size;
        }
        let answer = self
            .with_retries(|| self.get(url, None, Some((0, 0))))
            .await;
        let size = match &answer {
            Ok(part) if part.metadata.status == 206 => total(part.metadata.content_range()),
            Ok(whole) => whole.metadata.content_length,
            // Out of range: the file is empty, and the answer says that too.
            Err(e) => unsatisfied(e),
        };
        if size.is_none() {
            debug!("The server does not say how large {url} is");
        }
        size.unwrap_or_default()
    }

    /// Reads up to `length` bytes from `offset`: all of them, unless the file ends before.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if the server sends them in pieces, and the file is replaced meanwhile.
    pub async fn read_range(
        &self,
        path: &StoragePath,
        offset: u64,
        length: usize,
    ) -> Result<RangeRead> {
        let Some(url) = self.url_of(path).await? else {
            let message = format!("no such file: {path}");
            return Err(Error::new(ErrorKind::NotFound, message));
        };
        let mut read = RangeRead {
            data: Vec::new(),
            range_ignored: false,
            etag: None,
            modified: None,
        };
        while read.data.len() < length {
            let from = offset + read.data.len() as u64;
            let wanted = length - read.data.len();
            let part = match self
                .with_retries(|| self.read_part(&url, from, wanted))
                .await
            {
                Ok(part) => part,
                Err(e) if unsatisfied(&e).is_some() => break, // beyond the end
                Err(e) => {
                    self.forget_if_missing(path, &e);
                    return Err(e);
                }
            };
            let end = from + part.data.len() as u64;
            let progress = !part.data.is_empty();
            if read.data.is_empty() {
                (read.etag, read.modified) = (part.etag, part.modified);
            } else {
                let now = Validator::of(part.etag.as_deref(), part.modified);
                if let (Some(was), Some(now)) = (read.validator(), now) {
                    if was != now {
                        let message =
                            format!("{path} has been changed on the server while it was read");
                        return Err(Error::new(ErrorKind::Changed, message));
                    }
                }
            }
            read.data.extend(part.data);
            read.range_ignored = part.range_ignored;
            // A server may send less than it was asked for. That must not look like the end.
            if !progress || part.total.is_none_or(|total| end >= total) {
                break;
            }
        }
        Ok(read)
    }

    async fn read_part(&self, url: &Url, offset: u64, length: usize) -> Result<Part> {
        let last = offset.saturating_add(length as u64 - 1);
        let mut response = self.get(url, None, Some((offset, last))).await?;
        let range_ignored = response.metadata.status != 206;
        let mut skip = if range_ignored { offset } else { 0 };
        let stated = response.metadata.content_range();
        if !range_ignored && first(stated).is_some_and(|first| first != offset) {
            let message = format!("GET {url}: asked for bytes from {offset}, got {stated:?}");
            return Err(Error::new(ErrorKind::Io, message));
        }
        let total = total(stated);
        let mut data = Vec::new();
        while data.len() < length {
            // Leaving the rest unread abandons the transfer.
            let Some(chunk) = self.chunk(&mut response).await? else {
                break;
            };
            let skipped = skip.min(chunk.len() as u64);
            skip -= skipped;
            let chunk = &chunk[skipped as usize..];
            data.extend_from_slice(&chunk[..chunk.len().min(length - data.len())]);
        }
        Ok(Part {
            data,
            range_ignored,
            total,
            modified: response.metadata.last_modified_time(),
            etag: response.metadata.etag,
        })
    }

    /// Saves the file at `path` in the local file `target`, replacing what that holds; `None` if there
    /// is nothing at `path`.
    ///
    /// # Errors
    /// [`ErrorKind::NoSpace`] if the file is larger than the free space there, before anything is
    /// transferred.
    pub async fn download(&self, path: &StoragePath, target: &Path) -> Result<Option<Download>> {
        let Some(url) = self.url_of(path).await? else {
            return Ok(None);
        };
        match self.with_retries(|| self.save(&url, target)).await {
            Ok(download) => Ok(Some(download)),
            Err(e) if e.kind() == ErrorKind::NotFound => {
                self.forget_if_missing(path, &e);
                Ok(None)
            }
            Err(e) => Err(e),
        }
    }

    async fn save(&self, url: &Url, target: &Path) -> Result<Download> {
        let mut response = self.get(url, None, None).await?;
        if let (Some(size), Some(free)) = (response.metadata.content_length, free_space(target)) {
            if size > free {
                let message = format!("{url} has {size} bytes, and only {free} are free locally");
                return Err(Error::new(ErrorKind::NoSpace, message));
            }
        }
        let failed = |e: io::Error| Error::local(format!("cannot save {url} locally"), &e);
        let mut file = File::create(target).await.map_err(failed)?;
        let mut length = 0;
        while let Some(chunk) = self.chunk(&mut response).await? {
            file.write_all(&chunk).await.map_err(failed)?;
            length += chunk.len() as u64;
        }
        file.flush().await.map_err(failed)?; // or the last write's failure would be lost
        Ok(self.downloaded(length, response.metadata))
    }
}

fn free_space(target: &Path) -> Option<u64> {
    fs4::available_space(target.parent()?).ok()
}

/// Where a `Content-Range` such as `bytes 5-9/100` begins.
fn first(content_range: Option<&str>) -> Option<u64> {
    let range = content_range?.trim().strip_prefix("bytes ")?;
    range.split_once('-')?.0.trim().parse().ok()
}

/// The size of the whole that a `Content-Range` such as `bytes 5-9/100` or `bytes */100` states.
fn total(content_range: Option<&str>) -> Option<u64> {
    content_range?.rsplit_once('/')?.1.trim().parse().ok()
}

/// For a `416`, an answer to a range beyond the end: the size of the file, or 0 if not stated.
fn unsatisfied(error: &Error) -> Option<u64> {
    let http = error.request()?.http_error()?;
    (http.status == 416).then(|| {
        let range = http.headers.get("content-range");
        total(range.and_then(|r| r.to_str().ok())).unwrap_or_default()
    })
}
