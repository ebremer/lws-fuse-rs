//! A storage as a filesystem: what the adapters serve to the operating system. Read-only, for now.

mod read_ahead;

use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::sync::Mutex;
use std::time::{Duration, Instant, SystemTime};

use futures_util::{StreamExt, stream};
use tempfile::NamedTempFile;
use tokio::sync::Mutex as AsyncMutex;

use crate::storage::{Attributes, Member, Storage};
use crate::{Error, ErrorKind, Result, StoragePath};
use read_ahead::ReadAhead;

/// How long attributes are kept: long enough for the burst of questions an operating system has
/// around every operation.
const ATTRIBUTE_TTL: Duration = Duration::from_millis(1500);
/// How long a directory is shown without asking the server again. Programs read the same one several
/// times in a row.
const DIRECTORY_TTL: Duration = Duration::from_secs(1);
/// With more attributes than this, the old ones are cleared out, at most once a second.
const MANY_ATTRIBUTES: usize = 4096;
/// How many files of a directory to ask the server about at once.
const SIZES_AT_ONCE: usize = 16;

/// What a program sees of a file or directory.
#[derive(Debug, Clone, PartialEq)]
pub struct Info {
    /// A directory, rather than a file.
    pub directory: bool,
    /// The size in bytes; 0 for a directory.
    pub size: u64,
    /// When it was last modified. If the server does not say, when the storage was mounted: programs
    /// make more of that than of 1970.
    pub modified: SystemTime,
}

/// A file or directory in a directory.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Its name there.
    pub name: String,
    /// What it is.
    pub info: Info,
}

/// A mounted storage.
pub struct Vfs {
    storage: Storage,
    mounted: SystemTime,
    attributes: Mutex<AttributeCache>,
}

/// An open file.
pub struct File {
    path: StoragePath,
    content: AsyncMutex<Content>,
}

/// Where the content of an open file is read from.
enum Content {
    /// The server, range by range.
    Ranges(ReadAhead),
    /// A copy of the whole file, made when it is first needed: the server ignores ranges, and would
    /// send the file from its beginning for each.
    Copy(Option<NamedTempFile>),
}

impl Vfs {
    /// Mounts a storage.
    pub fn new(storage: Storage) -> Self {
        Self {
            storage,
            mounted: SystemTime::now(),
            attributes: Mutex::default(),
        }
    }

    /// The storage that is mounted.
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// What is at `path`.
    pub async fn stat(&self, path: &StoragePath) -> Result<Info> {
        self.find(path).await?.ok_or_else(|| {
            let message = format!("no such file or directory: {path}");
            Error::new(ErrorKind::NotFound, message)
        })
    }

    async fn find(&self, path: &StoragePath) -> Result<Option<Info>> {
        let known = self.attributes().get(path);
        let found = match known {
            Some(known) => known,
            None => {
                let found = self.storage.stat(path).await?;
                self.attributes().put(path, found.clone());
                found
            }
        };
        Ok(found.map(|a| self.info(a.directory, a.size, a.modified)))
    }

    fn attributes(&self) -> std::sync::MutexGuard<'_, AttributeCache> {
        self.attributes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn info(&self, directory: bool, size: u64, modified: Option<SystemTime>) -> Info {
        Info {
            directory,
            size,
            modified: modified.unwrap_or(self.mounted),
        }
    }

    /// What is in the directory at `path`, in the order of the names.
    pub async fn read_dir(&self, path: &StoragePath) -> Result<Vec<Entry>> {
        let listing = self.storage.listing(path, DIRECTORY_TTL).await?;
        let members: Vec<Member> = listing.members().cloned().collect();
        let entries = stream::iter(members).map(|member| self.entry(path, member));
        let entries = entries
            .buffered(SIZES_AT_ONCE)
            .filter_map(std::future::ready);
        Ok(entries.collect().await)
    }

    /// A listed member, whose size is asked for if the listing leaves it out. `None` if it has gone
    /// since.
    async fn entry(&self, directory: &StoragePath, member: Member) -> Option<Entry> {
        let known = member.directory || member.size.is_some();
        let path = directory.child(&member.name).ok()?;
        let found = if known {
            None
        } else {
            Some(self.find(&path).await)
        };
        let info = match found {
            Some(Ok(found)) => found?,
            // That one file cannot be looked at does not hide the directory.
            Some(Err(e)) => {
                tracing::debug!("The size of {path} is unknown: {e}");
                self.info(false, 0, member.modified)
            }
            None => {
                let size = member.size.unwrap_or_default();
                self.info(member.directory, size, member.modified)
            }
        };
        let name = member.name;
        Some(Entry { name, info })
    }

    /// Opens the file at `path`, for reading with [`read`](Self::read).
    pub fn open(&self, path: StoragePath) -> File {
        File {
            path,
            content: AsyncMutex::new(Content::Ranges(ReadAhead::default())),
        }
    }

    /// Reads up to `length` bytes from `offset`: all of them, unless the file ends before.
    pub async fn read(&self, file: &File, offset: u64, length: usize) -> Result<Vec<u8>> {
        let mut content = file.content.lock().await;
        let copy = match &mut *content {
            Content::Ranges(ahead) => {
                let fetch = |from, length| self.storage.read_range(&file.path, from, length);
                let read = ahead.read(offset, length, fetch).await?;
                if read.range_ignored {
                    tracing::debug!("The server ignores ranges; {} is read whole", file.path);
                    *content = Content::Copy(None);
                }
                return Ok(read.data);
            }
            Content::Copy(Some(copy)) => copy,
            Content::Copy(missing) => missing.insert(self.copy(&file.path).await?),
        };
        read_at(copy, offset, length).map_err(|e| local(&file.path, &e))
    }

    async fn copy(&self, path: &StoragePath) -> Result<NamedTempFile> {
        let mut builder = tempfile::Builder::new();
        let copy = builder.prefix("lws-fuse-").tempfile();
        let copy = copy.map_err(|e| local(path, &e))?;
        match self.storage.download(path, copy.path()).await? {
            Some(_) => Ok(copy),
            None => {
                let message = format!("no such file: {path}");
                Err(Error::new(ErrorKind::NotFound, message))
            }
        }
    }
}

fn local(path: &StoragePath, error: &io::Error) -> Error {
    let message = format!("the local copy of {path} cannot be used: {error}");
    Error::new(ErrorKind::Io, message)
}

fn read_at(copy: &NamedTempFile, offset: u64, length: usize) -> io::Result<Vec<u8>> {
    let mut copy = copy.as_file();
    copy.seek(SeekFrom::Start(offset))?;
    let mut data = Vec::new();
    copy.take(length as u64).read_to_end(&mut data)?;
    Ok(data)
}

/// What was found at each path lately, `None` where there was nothing.
struct AttributeCache {
    entries: HashMap<StoragePath, (Instant, Option<Attributes>)>,
    cleared: Instant,
}

impl Default for AttributeCache {
    fn default() -> Self {
        Self {
            entries: HashMap::new(),
            cleared: Instant::now(),
        }
    }
}

impl AttributeCache {
    fn get(&self, path: &StoragePath) -> Option<Option<Attributes>> {
        let (at, found) = self.entries.get(path)?;
        (at.elapsed() < ATTRIBUTE_TTL).then(|| found.clone())
    }

    fn put(&mut self, path: &StoragePath, found: Option<Attributes>) {
        let now = Instant::now();
        self.entries.insert(path.clone(), (now, found));
        let due = now.duration_since(self.cleared) >= Duration::from_secs(1);
        if self.entries.len() > MANY_ATTRIBUTES && due {
            self.entries
                .retain(|_, (at, _)| now.duration_since(*at) < ATTRIBUTE_TTL);
            self.cleared = now;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn old_attributes_are_cleared_out() {
        let mut cache = AttributeCache::default();
        let path = |i: usize| StoragePath::parse(&format!("/f{i}")).unwrap();
        for i in 0..=MANY_ATTRIBUTES {
            cache.put(&path(i), None);
        }
        assert_eq!(cache.entries.len(), MANY_ATTRIBUTES + 1);
        assert_eq!(cache.get(&path(0)), Some(None));

        std::thread::sleep(ATTRIBUTE_TTL);
        assert_eq!(cache.get(&path(0)), None, "too old");
        cache.put(&path(0), None);
        assert_eq!(cache.entries.len(), 1);
    }
}
