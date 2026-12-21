//! A storage as a filesystem: what the adapters serve to the operating system.

mod backups;
mod changes;
mod files;
mod journal;
mod media_type;
mod open_file;
mod open_files;
mod partial;
mod read_ahead;
mod recovery;
mod renames;
mod renaming;
mod restoring;

use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};
use std::time::{Duration, Instant, SystemTime};

use futures_util::{StreamExt, stream};
use tokio::sync::watch;

use crate::storage::{Attributes, Member, Storage};
use crate::{Error, ErrorKind, Result, StoragePath};
use backups::Backups;
use journal::Spool;
use open_file::OpenFile;
use open_files::OpenFiles;
use read_ahead::Block;
use renames::Renames;

pub use files::File;
pub use open_file::Position;

/// How long attributes and the beginnings of files are kept: long enough for the burst of questions an
/// operating system has around every operation. Windows Defender, for one, opens a file some 15 times
/// once it is saved, to read its first bytes.
const RECENT: Duration = Duration::from_millis(1500);
/// How long a directory is shown without asking the server again. Programs read the same one several
/// times in a row.
const DIRECTORY_TTL: Duration = Duration::from_secs(1);
/// With more attributes than this, the old ones are cleared out, at most once a second.
const MANY_ATTRIBUTES: usize = 4096;
/// How many beginnings of files to keep, which have 128 KiB at most.
const MOST_BEGINNINGS: usize = 64;
/// How often to list a directory again in which something is being changed.
const LISTINGS: usize = 2;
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
    /// This is how the file is here. Once it is uploaded, the server has its own date for it, say.
    pub local: bool,
}

/// A file or directory in a directory.
#[derive(Debug, Clone, PartialEq)]
pub struct Entry {
    /// Its name there.
    pub name: String,
    /// What it is.
    pub info: Info,
}

/// How a filesystem deals with changes.
#[derive(Debug, Clone)]
pub struct Options {
    /// Where to keep the local copies of changed files, in a directory of its own.
    pub spool: PathBuf,
    /// Where to save changes that could not be uploaded.
    pub recovery: PathBuf,
    /// When the computer was started, if that is known. What was not on the disk when it went down can be
    /// broken, and is not uploaded by itself.
    pub started: Option<SystemTime>,
    /// How long to wait for something to be written to a file that has been cleared or created, before
    /// it is uploaded empty; for more changes to a file that nobody has open, as Windows makes them; and before
    /// the names that the server did not take are noted on it. Many programs only need a file for a moment.
    pub empty_delay: Duration,
    /// Of a file from this size on, only what is read is downloaded before it is changed, if the server takes changes
    /// without the rest.
    pub partial_from: u64,
    /// How long to wait after a failed upload before trying again; twice that after the next failure,
    /// and so on.
    pub retry_delay: Duration,
    /// Rename what has access rules of its own, too, although its copy does not have them. Otherwise that is
    /// refused.
    pub lose_rules: bool,
    /// How long it may take an editor at most from one step of saving a file to the next: to rename the old file
    /// to a backup, to create the new one, and to delete the backup once that is uploaded.
    pub save_time: Duration,
}

impl Default for Options {
    /// Saves changes in `.lws/recovery` in the user's home directory.
    fn default() -> Self {
        let home = std::env::home_dir().unwrap_or_else(std::env::temp_dir);
        Self {
            spool: std::env::temp_dir(),
            recovery: home.join(".lws").join("recovery"),
            started: None,
            empty_delay: Duration::from_secs(2),
            partial_from: 8 << 20,
            retry_delay: Duration::from_secs(30),
            lose_rules: false,
            save_time: Duration::from_secs(10),
        }
    }
}

/// A mounted storage.
pub struct Vfs {
    storage: Storage,
    options: Options,
    mounted: SystemTime,
    recent: Mutex<Recent>,
    /// To be locked before the state of a file, where both are needed.
    files: Mutex<OpenFiles>,
    /// A rename waits for the uploads of what it copies. So an upload that has begun must not wait for a
    /// rename.
    renames: Renames,
    /// Set when the filesystem is shut down.
    ending: watch::Sender<bool>,
    /// It was reported that this user may not see the access rules of something.
    rules_hidden: AtomicBool,
    /// What was not renamed, as it would have lost access rules, with the path that it was to have.
    refused: Mutex<HashMap<StoragePath, StoragePath>>,
    /// What was renamed, and may be the backup of a file that is being saved. To be locked before `files`, where
    /// both are needed.
    backups: Backups,
    /// The directory for the local copies.
    spool: Arc<Spool>,
    /// The names that the server did not take are about to be noted on it.
    saving_names: AtomicBool,
    /// Itself, for what it does later.
    me: Weak<Self>,
}

impl Vfs {
    /// Mounts a storage. Its operations have to run on a tokio runtime.
    pub fn new(storage: Storage, options: Options) -> Result<Arc<Self>> {
        let spool = Spool::new_in(&options.spool, &options.recovery, storage.root());
        let spool = spool.map_err(|e| {
            let place = options.spool.display();
            Error::local(format!("cannot create a directory in {place}"), &e)
        })?;
        let vfs = Arc::new_cyclic(|me| Self {
            storage,
            options,
            mounted: SystemTime::now(),
            recent: Mutex::default(),
            files: Mutex::default(),
            renames: Renames::default(),
            ending: watch::Sender::new(false),
            rules_hidden: AtomicBool::new(false),
            refused: Mutex::default(),
            backups: Backups::default(),
            spool,
            saving_names: AtomicBool::new(false),
            me: me.clone(),
        });
        let me = Arc::downgrade(&vfs);
        vfs.storage.when_names_change(move || {
            if let Some(vfs) = me.upgrade() {
                vfs.save_names_later();
            }
        });
        Ok(vfs)
    }

    /// Has the names that the server did not take noted on it in a moment, and again later if that fails.
    fn save_names_later(&self) {
        if self.saving_names.swap(true, Ordering::Relaxed) {
            return;
        }
        let (vfs, mut delay) = (self.me.clone(), self.options.empty_delay);
        tokio::spawn(async move {
            let mut failures = 0;
            loop {
                tokio::time::sleep(delay).await;
                let Some(vfs) = vfs.upgrade() else {
                    return;
                };
                // What is changed from now on is saved as well.
                vfs.saving_names.store(false, Ordering::Relaxed);
                let Err(e) = vfs.storage.save_names().await else {
                    return;
                };
                failures += 1;
                let doubled = 2u32.saturating_pow(failures - 1);
                delay = vfs.options.retry_delay.saturating_mul(doubled);
                delay = delay.min(Duration::from_secs(15 * 60));
                tracing::info!(
                    "Some names cannot be noted on the server yet, trying again in {delay:?}: {e}"
                );
                if vfs.saving_names.swap(true, Ordering::Relaxed) || *vfs.ending.borrow() {
                    return; // which is seen to elsewhere
                }
            }
        });
    }

    /// The storage that is mounted.
    pub fn storage(&self) -> &Storage {
        &self.storage
    }

    /// What is at `path`.
    pub async fn stat(&self, path: &StoragePath) -> Result<Info> {
        self.stat_with(path, true).await
    }

    /// The same, but the date of a directory in which something has changed lately can be old. Asking for it costs a
    /// request, which is not worth it for what only needs to know whether something is there, and what. Windows asks
    /// that of a directory before each file that is created in it.
    pub async fn look_up(&self, path: &StoragePath) -> Result<Info> {
        self.stat_with(path, false).await
    }

    async fn stat_with(&self, path: &StoragePath, dated: bool) -> Result<Info> {
        loop {
            let place = self.renames.place_of(path);
            let found = match &place {
                Some(place) => self.find_with(place, dated).await?,
                None => None,
            };
            if found.is_some() || !self.renames.is_elsewhere(path, place.as_ref()).await {
                return found.ok_or_else(|| missing(path));
            }
        }
    }

    /// What is at `path` on the server, which only differs from what is shown there while something is being
    /// renamed. The other functions that are not public take such paths, too.
    async fn look_at(&self, path: &StoragePath) -> Result<Info> {
        self.find(path).await?.ok_or_else(|| missing(path))
    }

    async fn find(&self, path: &StoragePath) -> Result<Option<Info>> {
        self.find_with(path, true).await
    }

    async fn find_with(&self, path: &StoragePath, dated: bool) -> Result<Option<Info>> {
        let open = self.files().get(path).cloned();
        if let Some(info) = open.and_then(|open| self.local_info(&open)) {
            return Ok(Some(info));
        }
        let (known, changes) = {
            let recent = self.recent();
            (recent.attributes(path), recent.changes)
        };
        let found = match known {
            Some(known) => known,
            None => {
                let found = match dated {
                    true => self.storage.stat(path).await?,
                    false => self.storage.stat_as_listed(path).await?,
                };
                // Not a directory whose date is old.
                let is_old = |a: &Attributes| a.directory && self.storage.date_is_old(path);
                if dated || !found.as_ref().is_some_and(is_old) {
                    self.recent().put_attributes(changes, path, found.clone());
                }
                found
            }
        };
        Ok(found.map(|a| self.info_of(a.directory, a.size, a.modified)))
    }

    fn files(&self) -> MutexGuard<'_, OpenFiles> {
        self.files.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Forgets what is known about `path`, after a change there.
    fn forget(&self, path: &StoragePath) {
        self.recent().forget(path);
    }

    fn recent(&self) -> MutexGuard<'_, Recent> {
        self.recent.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn info_of(&self, directory: bool, size: u64, modified: Option<SystemTime>) -> Info {
        Info {
            directory,
            size,
            modified: modified.unwrap_or(self.mounted),
            local: false,
        }
    }

    /// What is in the directory at `path`, in the order of the names. That includes the files created
    /// here that have not been uploaded yet.
    pub async fn read_dir(&self, path: &StoragePath) -> Result<Vec<Entry>> {
        let (mut entries, (gone, come)) = loop {
            let changes = self.renames.changes_in(path);
            let place = self.renames.place_of(path).ok_or_else(|| missing(path))?;
            let entries = match self.entries_of(&place).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    if !self.renames.is_elsewhere(path, Some(&place)).await {
                        return Err(e);
                    }
                    continue;
                }
                entries => entries?,
            };
            // What has been renamed meanwhile can still have its old name in there.
            if self.renames.changes_in(path) == changes {
                break (entries, changes);
            }
        };
        entries.retain(|entry| !gone.contains(&entry.name) && !come.contains(&entry.name));
        for name in come {
            let info = self.stat(&path.child(&name)?).await;
            if let Ok(info) = info {
                let place = entries.partition_point(|e| e.name < name);
                entries.insert(place, Entry { name, info });
            }
        }
        Ok(entries)
    }

    async fn entries_of(&self, path: &StoragePath) -> Result<Vec<Entry>> {
        let only_here = || {
            let open = self.open_in(path).into_iter();
            let here = open.filter(|(_, file)| file.state().length().is_some());
            let names = here.filter_map(|(file, _)| {
                let (directory, name) = file.split()?;
                (directory == *path).then(|| name.to_owned())
            });
            names.collect::<Vec<_>>()
        };
        for _ in 0..LISTINGS {
            let before = only_here();
            let entries = self.list_now(path).await?;
            // What was uploaded just now can be missing in an answer from before that.
            let is_missing = |name: &String| !entries.iter().any(|e| e.name == *name);
            if !before.iter().any(is_missing) {
                return Ok(entries);
            }
        }
        self.list_now(path).await
    }

    async fn list_now(&self, path: &StoragePath) -> Result<Vec<Entry>> {
        let listing = self.storage.listing(path, DIRECTORY_TTL).await?;
        let members: Vec<Member> = listing.members().cloned().collect();
        let entries = stream::iter(members).map(|member| self.entry(path, member));
        let entries = entries
            .buffered(SIZES_AT_ONCE)
            .filter_map(std::future::ready);
        let mut entries: Vec<Entry> = entries.collect().await;

        for (file, open) in self.open_in(path) {
            let name = file.split().filter(|(directory, _)| directory == path);
            let (Some((_, name)), Some(info)) = (name, self.local_info(&open)) else {
                continue;
            };
            let place = entries.binary_search_by(|e| e.name.as_str().cmp(name));
            let entry = Entry {
                name: name.to_owned(),
                info,
            };
            match place {
                Ok(i) => entries[i] = entry,
                Err(i) => entries.insert(i, entry),
            }
        }
        Ok(entries)
    }

    /// The open files in the directory at `path`, and in those below it.
    fn open_in(&self, path: &StoragePath) -> Vec<(StoragePath, Arc<OpenFile>)> {
        let mut open = self.files().at(path);
        open.retain(|(p, _)| p != path);
        open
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
                self.info_of(false, 0, member.modified)
            }
            None if member.directory => {
                let modified = self.storage.date_of(&path, &member).await;
                self.info_of(true, 0, modified)
            }
            None => {
                let size = member.size.unwrap_or_default();
                self.info_of(false, size, member.modified)
            }
        };
        let name = member.name;
        Some(Entry { name, info })
    }

    /// Creates the directory `path`, whose path is returned. This can be another than asked for: the
    /// server chooses the name.
    ///
    /// # Errors
    /// [`ErrorKind::Exists`] if there is something at `path`.
    pub async fn create_dir(&self, path: &StoragePath) -> Result<StoragePath> {
        self.renames.shown_ended(path).await;
        if self.find(path).await?.is_some() {
            return Err(Error::new(ErrorKind::Exists, format!("{path} exists")));
        }
        let created = self.storage.create_directory(path).await;
        self.forget(path);
        let created = created?;
        self.forget(&created);
        Ok(created)
    }

    /// Deletes the directory at `path`, which has to be empty.
    ///
    /// # Errors
    /// Those of [`check_empty`](Self::check_empty).
    pub async fn remove_dir(&self, path: &StoragePath) -> Result<()> {
        // The server has to refuse this if there is something in it. But if it did not, that would be
        // lost.
        self.check_empty(path).await?;
        self.storage.delete(path, true).await?;
        self.forget(path);
        Ok(())
    }

    /// Checks that a directory is empty, as it has to be to be deleted.
    ///
    /// # Errors
    /// [`ErrorKind::NotEmpty`] if it is not. A file counts that has not been uploaded yet. And those of
    /// [`check_kept`](Self::check_kept).
    pub async fn check_empty(&self, path: &StoragePath) -> Result<()> {
        self.renames.shown_ended(path).await;
        self.check_empty_now(path).await?;
        self.check_kept(path).await
    }

    async fn check_empty_now(&self, path: &StoragePath) -> Result<()> {
        let open = self.open_in(path);
        let here = open.iter().any(|(_, f)| f.state().length().is_some());
        let listing = self.storage.listing(path, DIRECTORY_TTL).await?;
        if here || listing.members().next().is_some() {
            let message = format!("{path} is not empty");
            return Err(Error::new(ErrorKind::NotEmpty, message));
        }
        Ok(())
    }
}

fn missing(path: &StoragePath) -> Error {
    let message = format!("no such file or directory: {path}");
    Error::new(ErrorKind::NotFound, message)
}

/// What was learned from the server lately.
struct Recent {
    /// By path; `None` where there was nothing.
    attributes: HashMap<StoragePath, (Instant, Option<Attributes>)>,
    beginnings: HashMap<StoragePath, (Instant, Block)>,
    /// How often something was changed here. What was asked for before the last change is not kept, as
    /// it may be how things were before.
    changes: u64,
    cleared: Instant,
}

impl Default for Recent {
    fn default() -> Self {
        Self {
            attributes: HashMap::new(),
            beginnings: HashMap::new(),
            changes: 0,
            cleared: Instant::now(),
        }
    }
}

impl Recent {
    fn attributes(&self, path: &StoragePath) -> Option<Option<Attributes>> {
        let (at, found) = self.attributes.get(path)?;
        (at.elapsed() < RECENT).then(|| found.clone())
    }

    /// Keeps what was found after `changes` changes.
    fn put_attributes(&mut self, changes: u64, path: &StoragePath, found: Option<Attributes>) {
        if changes != self.changes {
            return;
        }
        let now = Instant::now();
        self.attributes.insert(path.clone(), (now, found));
        let due = now.duration_since(self.cleared) >= Duration::from_secs(1);
        if self.attributes.len() > MANY_ATTRIBUTES && due {
            self.attributes
                .retain(|_, (at, _)| now.duration_since(*at) < RECENT);
            self.cleared = now;
        }
    }

    fn beginning(&self, path: &StoragePath) -> Option<Block> {
        let (at, block) = self.beginnings.get(path)?;
        (at.elapsed() < RECENT).then(|| block.clone())
    }

    /// Keeps what was read after `changes` changes.
    fn put_beginning(&mut self, changes: u64, path: &StoragePath, block: Block) {
        if changes != self.changes {
            return;
        }
        self.beginnings.retain(|_, (at, _)| at.elapsed() < RECENT);
        if self.beginnings.len() < MOST_BEGINNINGS {
            let entry = (Instant::now(), block);
            self.beginnings.insert(path.clone(), entry);
        }
    }

    /// Forgets `path`, everything below it, and the directory it is in.
    fn forget(&mut self, path: &StoragePath) {
        let parent = path.split().map(|(parent, _)| parent);
        self.attributes
            .retain(|p, _| !path.contains(p) && Some(p) != parent.as_ref());
        self.beginnings.retain(|p, _| !path.contains(p));
        self.changes += 1;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(i: usize) -> StoragePath {
        StoragePath::parse(&format!("/f{i}")).unwrap()
    }

    #[test]
    fn old_attributes_are_cleared_out() {
        let mut recent = Recent::default();
        for i in 0..=MANY_ATTRIBUTES {
            recent.put_attributes(0, &path(i), None);
        }
        assert_eq!(recent.attributes.len(), MANY_ATTRIBUTES + 1);
        assert_eq!(recent.attributes(&path(0)), Some(None));

        std::thread::sleep(RECENT);
        assert_eq!(recent.attributes(&path(0)), None, "too old");
        recent.put_attributes(0, &path(0), None);
        assert_eq!(recent.attributes.len(), 1);
    }

    #[test]
    fn only_so_many_beginnings_are_kept() {
        let mut recent = Recent::default();
        for i in 0..MOST_BEGINNINGS * 2 {
            recent.put_beginning(0, &path(i), Block::default());
        }
        assert_eq!(recent.beginnings.len(), MOST_BEGINNINGS);
        std::thread::sleep(RECENT);
        recent.put_beginning(0, &path(0), Block::default());
        assert_eq!(recent.beginnings.len(), 1);
    }

    #[test]
    fn what_was_asked_before_a_change_is_not_kept() {
        let mut recent = Recent::default();
        recent.forget(&path(1));
        recent.put_attributes(0, &path(0), None);
        recent.put_beginning(0, &path(0), Block::default());
        assert_eq!(recent.attributes(&path(0)), None);
        assert!(recent.beginning(&path(0)).is_none());
        recent.put_beginning(1, &path(0), Block::default());
        assert!(recent.beginning(&path(0)).is_some());
        recent.forget(&path(0));
        assert!(recent.beginning(&path(0)).is_none());
    }
}
