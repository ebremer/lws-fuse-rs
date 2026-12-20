//! Opening, reading and changing files.
//!
//! Changes are uploaded when the file is closed. One that fails is not lost: the changes are kept, for
//! another attempt, and saved in a local file, in case that one comes to nothing as well.

use std::fs;
use std::io::{self, BufWriter, Write};
use std::path::PathBuf;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use futures_util::{StreamExt, stream};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, info, warn};

use super::journal::{LocalFile, Unsent};
use super::open_file::{OpenFile, Pending, Position, Rescued, State};
use super::partial::LocalCopy;
use super::read_ahead::ReadAhead;
use super::recovery::{self, Note};
use super::{Info, Vfs, media_type};
use crate::storage::{Expected, Stored, delta};
use crate::{Error, ErrorKind, Result, StoragePath};

/// The longest wait before another attempt to upload a file.
const LAST_RETRY_DELAY: Duration = Duration::from_secs(15 * 60);
/// How often a handle can be flushed before that is made to wait.
const FLUSHES: u32 = 3;
/// The longest that it is made to wait.
const LAST_FLUSH_PAUSE: Duration = Duration::from_secs(60);
/// How many files to upload at once when the filesystem is shut down.
const UPLOADS_AT_ONCE: usize = 8;

/// A handle on an open file. It has to be [closed](Vfs::close).
pub struct File {
    open: Arc<OpenFile>,
    /// What was read ahead, and how often the file had [begun again](State::renew) by then.
    ahead: AsyncMutex<(u64, ReadAhead)>,
    /// Something was changed through this handle.
    changed: AtomicBool,
    closed: AtomicBool,
    /// How often changes were uploaded by a flush, and when last.
    flushed: Mutex<(u32, Instant)>,
}

impl File {
    fn on(open: Arc<OpenFile>, changed: bool) -> Self {
        Self {
            open,
            ahead: AsyncMutex::default(),
            changed: AtomicBool::new(changed),
            closed: AtomicBool::new(false),
            flushed: Mutex::new((0, Instant::now())),
        }
    }

    /// Whether to upload changes with this flush. On Linux every program that a program starts inherits
    /// its open files, and flushes them when it ends. The log of a build would be uploaded a thousand
    /// times, so that is done less and less often. Closing the handle uploads the rest.
    fn is_flush_due(&self) -> bool {
        let mut flushed = self.flushed.lock().unwrap_or_else(|e| e.into_inner());
        let (times, last) = *flushed;
        if let Some(more) = times.checked_sub(FLUSHES) {
            let pause = Duration::from_secs(2u64.saturating_pow(more));
            if last.elapsed() < pause.min(LAST_FLUSH_PAUSE) {
                return false;
            }
        }
        *flushed = (times + 1, Instant::now());
        true
    }

    /// Where the file is on the server. It can give a new file another name than it was created with.
    pub fn path(&self) -> StoragePath {
        self.open.state().path.clone()
    }
}

impl Vfs {
    /// Where an open file is shown: where it is, or where it is just being moved to.
    pub fn path_of(&self, file: &File) -> StoragePath {
        self.renames.shown_at(&file.path())
    }

    /// Opens the file at `path`.
    pub fn open(&self, path: StoragePath) -> File {
        let mut files = self.files(); // so that what is renamed does not get there meanwhile
        let path = self.renames.place_of(&path).unwrap_or(path);
        let known = self.recent().attributes(&path).flatten();
        let open = files.open(path, known);
        open.handles.fetch_add(1, Ordering::Relaxed);
        File::on(open, false)
    }

    /// Creates a file and opens it. The server only gets it once it is closed.
    ///
    /// # Errors
    /// [`ErrorKind::Exists`] if there is something at `path`.
    pub async fn create(&self, path: StoragePath) -> Result<File> {
        let shown = path;
        loop {
            if !self.renames.is_inside(&shown) {
                // To a directory that is being copied, a file can be added. But this would be in the way.
                self.renames.shown_ended(&shown).await;
            }
            let path = self.renames.place_of(&shown).unwrap_or(shown.clone());
            if let Some(created) = self.create_at(&shown, path).await? {
                return Ok(created);
            }
        }
    }

    /// Creates a file at `path` on the server, unless something else is `shown` there by then.
    async fn create_at(&self, shown: &StoragePath, path: StoragePath) -> Result<Option<File>> {
        let exists = || Error::new(ErrorKind::Exists, format!("{path} exists"));
        if self.find(&path).await?.is_some() {
            return Err(exists());
        }
        let empty = LocalFile::new(&self.spool).map_err(|e| local(&path, &e))?;
        let mut files = self.files();
        if self.renames.place_of(shown).as_ref() != Some(&path) {
            return Ok(None);
        }
        if let Some(present) = files.get(&path).cloned() {
            if present.state().length().is_some() {
                return Err(exists()); // created just now
            }
            files.let_go(&path); // open here, but deleted on the server
        }
        let open = files.open(path.clone(), None);
        open.state().create(empty);
        open.handles.fetch_add(1, Ordering::Relaxed);
        drop(files);
        self.backups.replaced(&path, self.options.save_time);
        Ok(Some(File::on(open, true)))
    }

    /// What is known about an open file.
    pub async fn info(&self, file: &File) -> Result<Info> {
        if let Some(info) = self.local_info(&file.open) {
            return Ok(info);
        }
        let mut path = on_server(&file.open)?;
        loop {
            match self.look_at(&path).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    path = self.renamed_since(&file.open, &path).await.ok_or(e)?;
                }
                info => return info,
            }
        }
    }

    /// What is known about a file from its local copy, if there is one.
    pub(super) fn local_info(&self, open: &OpenFile) -> Option<Info> {
        let state = open.state();
        let info = self.info_of(false, state.length()?, state.modified);
        Some(Info {
            local: true,
            ..info
        })
    }

    /// Reads up to `length` bytes from `offset`: all of them, unless the file ends before.
    pub async fn read(&self, file: &File, offset: u64, length: usize) -> Result<Vec<u8>> {
        let whole = file.open.state().whole;
        if whole {
            self.load(&file.open).await?;
        }
        loop {
            {
                let state = file.open.state();
                if state.missing(offset, length).is_none() {
                    match state.read(offset, length) {
                        Some(read) => return read.map_err(|e| local(&state.path, &e)),
                        None => break,
                    }
                }
            }
            self.fetch(&file.open, offset, length).await?;
        }
        let mut path = on_server(&file.open)?;
        loop {
            match self.read_at(file, &path, offset, length).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    path = self.renamed_since(&file.open, &path).await.ok_or(e)?;
                }
                read => return read,
            }
        }
    }

    /// Reads from the server, where the file is at `path`.
    async fn read_at(
        &self,
        file: &File,
        path: &StoragePath,
        offset: u64,
        length: usize,
    ) -> Result<Vec<u8>> {
        let mut ahead = file.ahead.lock().await;
        let renewed = file.open.state().renewed;
        if ahead.0 != renewed {
            *ahead = (renewed, ReadAhead::default()); // what was read is of an older version
        }
        let ahead = &mut ahead.1;
        let changes = {
            let recent = self.recent();
            if ahead.is_new() {
                if let Some(block) = recent.beginning(path) {
                    ahead.begin_with(path, block);
                }
            }
            recent.changes
        };
        let mut fetched = false;
        let fetch = |from, length| {
            fetched = true;
            self.storage.read_range(path, from, length)
        };
        let read = match ahead.read(path, offset, length, fetch).await {
            Err(e) if e.kind() == ErrorKind::Changed => {
                // What is kept of the file for the next program is of the version before, too.
                self.forget(path);
                return Err(e);
            }
            read => read?,
        };
        if read.range_ignored {
            debug!("The server ignores ranges; {path} is read whole");
            file.open.state().whole = true;
        } else if let Some(block) = ahead.beginning().filter(|_| fetched) {
            self.recent().put_beginning(changes, path, block);
        }
        Ok(read.data)
    }

    /// Writes to a file, and returns how much was written: less than all of `data` only with
    /// [`Position::Within`].
    pub async fn write(&self, file: &File, position: Position, data: &[u8]) -> Result<usize> {
        let write = |state: &mut State| state.write(position, data, &self.spool);
        self.change(file, true, write).await
    }

    /// Cuts a file off at `size`, or fills it up with zeros.
    pub async fn resize(&self, file: &File, size: u64) -> Result<()> {
        let resize = |state: &mut State| state.resize(size, &self.spool);
        self.change(file, size > 0, resize).await // to clear a file, its content is not needed
    }

    /// Makes a change to the local copy of a file. If it `needs_copy`, there has to be one.
    ///
    /// Windows may write what was changed in memory only after the handle was closed. It may never say that it is
    /// done with that, so such changes are uploaded after a moment without any.
    async fn change<T>(
        &self,
        file: &File,
        needs_copy: bool,
        make: impl FnOnce(&mut State) -> io::Result<T>,
    ) -> Result<T> {
        let open = &file.open;
        let is_late = file.closed.load(Ordering::Relaxed);
        let (made, has_many_gaps) = {
            let mut state = loop {
                if needs_copy {
                    self.load(open).await?;
                }
                let mut files = self.files();
                if is_late && files.is_closed(open) {
                    if open.state().is_gone() {
                        let message = format!(
                            "{} has been changed on the server as well, so no more changes are made to it",
                            file.path()
                        );
                        return Err(Error::new(ErrorKind::Changed, message));
                    }
                    files.take_back(open);
                }
                let state = open.state();
                if !needs_copy || state.length().is_some() {
                    break state;
                }
                // Somebody has just opened it, and begins with what the server has.
            };
            file.changed.store(true, Ordering::Relaxed);
            let made = make(&mut state).map_err(|e| local(&state.path, &e));
            (made, state.has_many_gaps())
        };
        if has_many_gaps {
            if let Err(e) = self.complete(open).await {
                debug!("Cannot complete the local copy of {}: {e}", file.path());
            }
        }
        if is_late {
            self.upload_later(open, self.options.empty_delay); // unless somebody has it open, who will close it
        }
        made
    }

    /// As [`resize`](Self::resize), for a file that need not be open.
    pub async fn truncate(&self, path: &StoragePath, size: u64) -> Result<()> {
        let file = self.open(path.clone());
        let resized = self.resize(&file, size).await;
        let closed = self.close(&file).await;
        resized.and(closed)
    }

    /// Makes sure that there is a local copy.
    async fn load(&self, open: &OpenFile) -> Result<()> {
        if open.state().length().is_some() {
            return Ok(());
        }
        let _loading = open.loading.lock().await;
        if open.state().length().is_some() {
            return Ok(());
        }
        let mut path = on_server(open)?;
        loop {
            let begun = match self.without_content(open, &path).await {
                None => {
                    let file = LocalFile::new(&self.spool).map_err(|e| local(&path, &e))?;
                    let found = self.storage.download(&path, file.path()).await?;
                    found.map(|found| (LocalCopy::whole(file, found.length), found))
                }
                begun => begun,
            };
            let Some((copy, found)) = begun else {
                // To go on with an empty file instead would lose what was in it.
                let renamed = self.renamed_since(open, &path).await;
                path = renamed.ok_or_else(|| not_found(&path))?;
                continue;
            };
            let mut state = open.state();
            if state.path == path {
                state.load(copy, found);
                return Ok(());
            }
            // Renamed meanwhile, and this is a version of what was there before.
            path = state.path.clone();
        }
    }

    /// Uploads what was changed through this handle, as far as it has not been.
    ///
    /// Only that a file is now empty can wait until it is closed, and a moment longer. Many programs
    /// clear a file, or create it, and write to it only then. So that is one upload, and if it fails,
    /// the server is not left with an empty file.
    pub async fn flush(&self, file: &File) -> Result<()> {
        if !file.changed.load(Ordering::Relaxed) {
            return Ok(());
        }
        // Those that another flush is uploading just now are still pending, so this waits for it.
        let pending = {
            let state = file.open.state();
            state.pending().filter(|_| !state.is_cleared())
        };
        if pending.is_some() && file.is_flush_due() {
            return self.upload_pending(&file.open, pending).await;
        }
        Ok(())
    }

    /// Uploads all changes to a file at once, whoever made them.
    pub async fn sync(&self, file: &File) -> Result<()> {
        self.upload(&file.open).await
    }

    /// Uploads all changes to all files at once.
    pub async fn sync_all(&self) -> Result<()> {
        let mut result = Ok(());
        for open in self.open_files() {
            result = result.and(self.upload(&open).await);
            self.drop_unused(&open);
        }
        result
    }

    /// Closes a handle. The changes made through it are uploaded, and with the last handle all that are
    /// left. An empty file is uploaded a moment later, unless somebody writes to it before.
    ///
    /// If that fails, the changes are kept and saved, and the failure has been logged. A handle can be
    /// closed again if it was written to after the first time.
    pub async fn close(&self, file: &File) -> Result<()> {
        let open = &file.open;
        let (last, pending) = {
            let _files = self.files();
            if !file.closed.swap(true, Ordering::Relaxed) {
                open.handles.fetch_sub(1, Ordering::Relaxed);
            }
            // As it is now: the next program may open it and write to it before this is uploaded.
            let last = open.handles.load(Ordering::Relaxed) == 0;
            (last, open.state().pending())
        };
        let changed = file.changed.swap(false, Ordering::Relaxed);
        if !last && !changed {
            return Ok(());
        }
        // Then this handle has changed nothing. Virus scanners look at each file that was changed, and
        // another attempt would have them look again, without end.
        if open.state().was_just_kept(self.options.retry_delay) {
            return Ok(());
        }
        if open.state().is_cleared() {
            self.upload_later(open, self.options.empty_delay);
            return Ok(());
        }
        let copying = self.renames.copying(&file.path());
        if copying.is_some_and(|rename| rename.is_shown()) {
            // That can take long, and the program has been told that it is done.
            if let Some(pending) = pending {
                open.state().is_complete(pending.changes);
            }
            self.upload_later(open, Duration::ZERO);
            return Ok(());
        }
        if last {
            return self.finish(open, pending).await;
        }
        let uploaded = self.upload_pending(open, pending).await;
        uploaded.inspect_err(|e| warn!("Cannot upload {} yet: {e}", file.path()))
    }

    /// Uploads what was `pending` when the last handle on a file was closed, and forgets the file. If
    /// that is not possible, sees to it that nothing is lost.
    async fn finish(&self, open: &Arc<OpenFile>, pending: Option<Pending>) -> Result<()> {
        let result = self.upload_pending(open, pending).await;
        match &result {
            Ok(()) => (),
            Err(e) if is_conflict(e) => self.give_way(open, e).await,
            Err(e) => self.keep(open, e).await,
        }
        self.drop_unused(open);
        if result.is_ok() {
            let path = open.state().path.clone();
            self.hand_back_to(&path).await;
        }
        result
    }

    /// Forgets a file, and with it the local copy, if nobody has it open and all of it is uploaded.
    pub(super) fn drop_unused(&self, open: &Arc<OpenFile>) {
        let mut files = self.files();
        if open.handles.load(Ordering::Relaxed) == 0 && !open.state().is_changed() {
            files.close(open);
        }
    }

    /// Uploads the changes made to a file until now, if there are any.
    pub(super) async fn upload(&self, open: &Arc<OpenFile>) -> Result<()> {
        let pending = open.state().pending();
        self.upload_pending(open, pending).await
    }

    /// Uploads what is `pending`, unless that has been done meanwhile. If it fails, the changes are
    /// still to be uploaded.
    async fn upload_pending(&self, open: &Arc<OpenFile>, pending: Option<Pending>) -> Result<()> {
        if let Some(pending) = pending {
            self.store(open, pending).await?;
        }
        self.discard_saved(open);
        Ok(())
    }

    async fn store(&self, open: &Arc<OpenFile>, pending: Pending) -> Result<()> {
        open.state().is_complete(pending.changes);
        let _uploading = loop {
            let path = open.state().path.clone();
            self.renames.copied(&path).await;
            let uploading = open.uploading.lock().await;
            // Or the copy would not have these changes, and the original could not be deleted.
            if self.renames.copying(&open.state().path).is_none() {
                break uploading;
            }
        };
        self.store_now(open, pending).await
    }

    /// Uploads the changes made to a file until now, if there are any. For those who have locked
    /// [`OpenFile::uploading`] already.
    pub(super) async fn store_changes(&self, open: &Arc<OpenFile>) -> Result<()> {
        let pending = open.state().pending();
        if let Some(pending) = pending {
            self.store_now(open, pending).await?;
        }
        self.discard_saved(open);
        Ok(())
    }

    async fn store_now(&self, open: &Arc<OpenFile>, pending: Pending) -> Result<()> {
        let pending = open.state().still_pending(pending);
        let Some(mut pending) = pending else {
            return Ok(());
        };
        let media_type = self.media_type(&pending).await;
        let stored = self.send(open, &mut pending, &media_type).await;
        let stored = match stored {
            Err(e) if is_conflict(&e) => self.unless_stored(&pending.path, &pending.copy, e).await,
            stored => stored,
        };
        let stored = stored.inspect_err(|_| open.state().failures += 1)?;
        open.state().media_type = Some(media_type);
        let changes = pending.changes;
        drop(pending); // or the next change would have to make a copy
        self.settle(open, changes, stored);
        Ok(())
    }

    /// Uploads only the changes, or else the whole file.
    async fn send(
        &self,
        open: &OpenFile,
        pending: &mut Pending,
        media_type: &str,
    ) -> Result<Stored> {
        if let Some(stored) = self.patch(open, pending, media_type).await? {
            return Ok(stored);
        }
        if !pending.copy.is_whole() {
            self.complete_pending(open, pending).await?;
        }
        let (path, file) = (&pending.path, pending.copy.file.path());
        let stored = self
            .storage
            .upload(path, file, media_type, &pending.expected);
        stored.await
    }

    /// Has the server change only what is different in a file, if it can do that, and if much is saved by it.
    /// `None` if the whole file is to be uploaded instead.
    async fn patch(
        &self,
        open: &OpenFile,
        pending: &mut Pending,
        media_type: &str,
    ) -> Result<Option<Stored>> {
        let length = pending.copy.length;
        if !matches!(pending.expected, Expected::Version(_)) {
            return Ok(None); // nobody knows what it would be applied to
        }
        if pending.copy.is_whole() && !pending.changed.are_worth_it(length) {
            return Ok(None);
        }
        let Some(window) = self.storage.can_patch(&pending.path, media_type).await else {
            return Ok(None);
        };
        if !self.fill_changed(open, pending).await? {
            return Ok(None);
        }
        let (Expected::Version(etag), path) = (&pending.expected, &pending.path) else {
            return Ok(None);
        };
        let delta = match self.delta(pending, window).await {
            Ok(delta) => delta,
            Err(e) => {
                debug!("Cannot write down what has changed in {path}: {e}");
                return Ok(None);
            }
        };
        let patched = self.storage.patch_file(path, delta.path(), length, etag);
        patched.await
    }

    /// Writes down what has changed in a file, for a server that makes at most `window` bytes of it at a time.
    async fn delta(&self, pending: &Pending, window: usize) -> io::Result<LocalFile> {
        let delta = LocalFile::new(&self.spool)?;
        let (copy, changed) = (pending.copy.clone(), pending.changed.clone());
        let write = move || {
            let mut new = fs::File::open(copy.file.path())?;
            let mut to = BufWriter::new(delta.as_file());
            let changed = changed.within(copy.length);
            let is_missing = |from, to| copy.missing.between(from, to).next().is_some();
            delta::write(&mut new, copy.length, changed, is_missing, window, &mut to)?;
            to.flush()?;
            drop(to);
            Ok(delta)
        };
        let written = tokio::task::spawn_blocking(write).await;
        written.unwrap_or_else(|e| Err(e.into()))
    }

    /// What to make of the `conflict` that the upload of `ours` to `path` has ended with. There is none if the
    /// server holds just that. So it is if an earlier attempt succeeded, but the connection was lost before
    /// the answer came.
    ///
    /// # Errors
    /// The `conflict`, or what keeps the server from being asked for now.
    pub(super) async fn unless_stored(
        &self,
        path: &StoragePath,
        ours: &LocalCopy,
        conflict: Error,
    ) -> Result<Stored> {
        match self.already_stored(path, ours).await {
            Ok(Some(stored)) => Ok(stored),
            Err(e) if matches!(e.kind(), ErrorKind::Io | ErrorKind::Busy) => Err(e),
            _ => Err(conflict),
        }
    }

    async fn already_stored(&self, path: &StoragePath, ours: &LocalCopy) -> Result<Option<Stored>> {
        let failed = |e: std::io::Error| local(path, &e);
        let length = ours.length;
        let found = self.storage.stat(path).await?;
        if found.is_none_or(|found| found.directory || found.size != length) {
            return Ok(None);
        }
        let theirs = LocalFile::new(&self.spool).map_err(failed)?;
        let found = self.storage.download(path, theirs.path()).await?;
        let ours = ours.clone();
        let same = tokio::task::spawn_blocking(move || ours.is_in(theirs.path()));
        let same = same
            .await
            .unwrap_or_else(|e| Err(e.into()))
            .map_err(failed)?;
        Ok(found.filter(|_| same).map(|found| Stored {
            path: path.clone(),
            etag: found.etag,
            modified: found.modified,
        }))
    }

    /// Notes that the server has the first `changes` changes to a file, and where.
    fn settle(&self, open: &Arc<OpenFile>, changes: u64, stored: Stored) {
        let mut files = self.files();
        let path = open.state().path.clone();
        files.is_at(open, &stored.path);
        let etag = stored.etag.as_deref();
        open.state().is_uploaded(changes, etag, stored.modified);
        drop(files);
        self.forget(&path);
        self.forget(&stored.path);
        self.backups.uploaded(&stored.path);
    }

    /// The media type to upload a file with: the one it has, or for a new file a guess.
    async fn media_type(&self, pending: &Pending) -> String {
        if let Some(known) = &pending.media_type {
            return known.clone();
        }
        let found = match pending.expected {
            Expected::Nothing => None,
            _ => self.storage.stat(&pending.path).await.ok().flatten(),
        };
        let name = pending.path.split().map(|(_, name)| name);
        let guess = || media_type::guess(name.unwrap_or_default()).to_owned();
        found.and_then(|f| f.media_type).unwrap_or_else(guess)
    }

    /// Keeps changes that could not be uploaded. Whoever opens the file sees them. They are uploaded
    /// with the next change, when unmounting, or when someone closes the file after a while. If the
    /// failure may pass, it is also tried again without that.
    async fn keep(&self, open: &Arc<OpenFile>, failure: &Error) {
        let (path, failures) = {
            let state = open.state();
            (state.path.clone(), state.failures)
        };
        match self.rescue(open).await {
            Ok((copy, true)) => {
                let copy = recovery::described(&copy);
                error!(
                    "Cannot upload {path}: {failure}. The changes are kept, and saved as {copy}"
                );
            }
            Ok((_, false)) => debug!("Still cannot upload {path}: {failure}"),
            Err(e) => error!("Cannot upload {path}: {failure}. The changes are kept, but: {e}"),
        }
        open.state().is_kept();
        if matches!(failure.kind(), ErrorKind::Io | ErrorKind::Busy) {
            let doubled = 2u32.saturating_pow(failures.saturating_sub(1));
            let delay = self.options.retry_delay.saturating_mul(doubled);
            self.upload_later(open, delay.min(LAST_RETRY_DELAY));
        }
    }

    /// Settles a conflict: the changes cannot be uploaded, since the file has been changed on the
    /// server as well. The server's version stays, and this one is saved locally. If someone has opened
    /// the file again by now, that is left for when they close it, or their changes would be lost.
    async fn give_way(&self, open: &Arc<OpenFile>, conflict: &Error) {
        let Ok((copy, _)) = self.rescue(open).await else {
            return self.keep(open, conflict).await; // better than losing them
        };
        forget_notes(open);
        let copy = recovery::described(&copy);
        error!("{conflict}, so your changes are not uploaded, but saved as {copy}");
        let path = open.state().path.clone();
        let mut files = self.files();
        if open.handles.load(Ordering::Relaxed) == 0 {
            files.close(open);
            open.state().let_go();
        }
        drop(files);
        self.forget(&path);
    }

    /// Deletes what was saved of changes that the server has by now.
    fn discard_saved(&self, open: &OpenFile) {
        let (path, saved, whole) = {
            let mut state = open.state();
            if state.is_gone() {
                return;
            }
            let saved = state.take_uploaded();
            (state.path.clone(), saved, !state.is_changed())
        };
        if whole && !saved.is_empty() {
            info!("{path} has been uploaded after all");
        }
        for Rescued { copy, note, .. } in saved {
            note.into_iter().for_each(Note::delete);
            if let Err(e) = std::fs::remove_file(&copy) {
                debug!("Cannot delete {}: {e}", copy.display());
            }
        }
    }

    /// Saves the changes to a file in the recovery directory, unless they are there already. Returns
    /// where they are, and whether that is new.
    async fn rescue(&self, open: &Arc<OpenFile>) -> Result<(PathBuf, bool)> {
        let _saving = open.saving.lock().await;
        let directory = &self.options.recovery;
        let failed = |e: std::io::Error| {
            let directory = directory.display();
            Error::local(format!("they could not be saved in {directory}"), &e)
        };
        let (pending, last) = {
            let state = open.state();
            let last = state.rescued.last().map(|r| (r.changes, r.copy.clone()));
            (state.pending(), last)
        };
        let Some(pending) = pending else {
            let copy = last.map(|(_, copy)| (copy, false));
            return copy.ok_or_else(|| failed(std::io::ErrorKind::NotFound.into()));
        };
        let last = last.filter(|(changes, _)| *changes == pending.changes);
        let (copy, is_new) = match last {
            Some((_, copy)) => (copy, false),
            None => {
                let (content, path, directory) = (
                    pending.copy.clone(),
                    pending.path.clone(),
                    directory.clone(),
                );
                let save = move || {
                    let parts = content.parts();
                    recovery::save(content.file.path(), parts.as_deref(), &path, &directory)
                };
                let saved = tokio::task::spawn_blocking(save).await;
                let copy = saved.unwrap_or_else(|e| Err(e.into())).map_err(failed)?;
                let mut state = open.state();
                state.rescued.push(Rescued {
                    changes: pending.changes,
                    copy: copy.clone(),
                    missing: pending.copy.missing.clone(),
                    note: None,
                });
                state.write_down();
                (copy, true)
            }
        };
        if pending.complete {
            self.upload_next_time(open, &pending).await;
        }
        Ok((copy, is_new))
    }

    /// Has the next start of this program upload what was just saved, if this one does not get to that.
    async fn upload_next_time(&self, open: &OpenFile, pending: &Pending) {
        let (copy, missing, older) = {
            let state = open.state();
            let Some((last, older)) = state.rescued.split_last() else {
                return;
            };
            if last.note.is_some() || last.changes != pending.changes {
                return;
            }
            let older: Vec<_> = older.iter().map(|r| r.copy.clone()).collect();
            (last.copy.clone(), last.missing.clone(), older)
        };
        let unsent = Unsent {
            missing, // as more can have been fetched since
            ..pending.unsent()
        };
        let (root, about) = (self.storage.root().to_string(), copy.clone());
        let write = move || Note::write(&about, &root, &unsent, &older);
        let written = tokio::task::spawn_blocking(write).await;
        let note = match written.unwrap_or_else(|e| Err(e.into())) {
            Ok(note) => note,
            Err(e) => return warn!("{} is not uploaded by itself: {e}", copy.display()),
        };
        let mut state = open.state();
        // With the note of an earlier copy, the next start would upload that as well.
        for rescued in &mut state.rescued {
            rescued.note.take().into_iter().for_each(Note::delete);
        }
        let is_needed = state.is_changed();
        match state.rescued.last_mut().filter(|last| last.copy == copy) {
            Some(last) if is_needed => last.note = Some(note),
            _ => note.delete(), // it has been uploaded since, or given up
        }
        state.write_down(); // it may have been renamed meanwhile
    }

    /// Uploads a file after `delay`, unless somebody is writing to it then, who will close it. This
    /// replaces an earlier call for the same file.
    pub(super) fn upload_later(&self, open: &Arc<OpenFile>, delay: Duration) {
        let put_off = {
            let mut state = open.state();
            state.put_off += 1;
            state.put_off
        };
        // As long as there is something to upload, it is on the table of open files.
        let (vfs, open) = (self.me.clone(), Arc::downgrade(open));
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let (Some(vfs), Some(open)) = (vfs.upgrade(), open.upgrade()) else {
                return;
            };
            if open.state().put_off != put_off {
                return;
            }
            let unused = {
                let _files = vfs.files();
                let unused = open.handles.load(Ordering::Relaxed) == 0;
                unused.then(|| open.state().pending())
            };
            if let Some(pending) = unused {
                let _ = vfs.finish(&open, pending).await; // which logs a failure
            } else if open.state().is_cleared() {
                if let Err(e) = vfs.upload(&open).await {
                    warn!("Cannot upload {} yet: {e}", open.state().path);
                }
            }
        });
    }

    /// Deletes the file at `path`. Those who have it open can go on using what they changed, but that
    /// is not uploaded any more.
    ///
    /// # Errors
    /// Those of [`check_kept`](Self::check_kept). And if it is the backup of a file that is being saved, and that
    /// file cannot be given its links and its description now. They would be lost.
    pub async fn remove_file(&self, path: &StoragePath) -> Result<()> {
        self.check_kept(path).await?;
        self.hand_back(path).await?;
        let open = self.files().get(path).cloned();
        let Some(open) = open else {
            self.storage.delete(path, false).await?;
            self.files().let_go_closed(path);
            self.forget(path);
            return Ok(());
        };
        // Or an upload under way would bring the file back.
        let _uploading = open.uploading.lock().await;
        let (path, has_copy) = {
            let state = open.state();
            (state.path.clone(), state.length().is_some())
        };
        match self.storage.delete(&path, false).await {
            Err(e) if e.kind() == ErrorKind::NotFound && has_copy => {} // it was only here
            result => result?,
        }
        self.files().remove(&open);
        open.state().let_go();
        self.forget(&path);
        Ok(())
    }

    /// Saves all changes that are still to be uploaded in the recovery directory, in case this program
    /// is about to be ended. Each is deleted there once it has been uploaded.
    pub async fn save_changes(&self) {
        for open in self.open_files() {
            if open.state().is_changed() {
                if let Err(e) = self.rescue(&open).await {
                    warn!("The changes to {}: {e}", open.state().path);
                }
            }
        }
    }

    /// Deletes the local copies, for a program that is about to end. Some may still be in use. They stay if
    /// there are changes in them that could not be saved in the recovery directory.
    pub fn discard_copies(&self) {
        for rename in self.renames.under_way() {
            let (from, to) = (&rename.from, &rename.to);
            warn!(
                "{from} has not been renamed yet. It is still there, and a part of it may be at {to}"
            );
        }
        self.spool.remove();
    }

    /// Uploads everything that is still to be uploaded. To be called once nothing uses the filesystem
    /// any more. What cannot be uploaded is left in the recovery directory.
    pub async fn shut_down(&self) {
        self.ending.send_replace(true);
        for rename in self.renames.under_way() {
            info!(
                "Waiting until {} has been copied to {}",
                rename.from, rename.to
            );
        }
        self.renames.all_ended().await;
        let uploads = stream::iter(self.open_files());
        let uploads = uploads.for_each_concurrent(UPLOADS_AT_ONCE, |open| async move {
            if !open.state().is_changed() {
                return self.discard_saved(&open);
            }
            // Nobody can change it any more.
            let changes = open.state().pending().map(|pending| pending.changes);
            open.state().is_complete(changes.unwrap_or_default());
            // Saved first of all, in case there is no time for the upload: a system that shuts down,
            // say, leaves a few seconds.
            let saved = self.rescue(&open).await;
            let path = open.state().path.clone();
            match (self.upload(&open).await, saved) {
                (Ok(()), _) => (),
                (Err(e), Ok((copy, _))) => {
                    let copy = recovery::described(&copy);
                    if is_conflict(&e) {
                        forget_notes(&open);
                        error!("Could not upload {path}: {e}. The changes are saved as {copy}");
                    } else {
                        error!(
                            "Could not upload {path}: {e}. The changes are saved as {copy}, and \
                             uploaded the next time you mount this"
                        );
                    }
                }
                (Err(e), Err(unsaved)) => {
                    let spool = self.spool.path().display();
                    error!("Could not upload {path}: {e}. The changes are in {spool}: {unsaved}");
                }
            }
        });
        uploads.await;
        if let Err(e) = self.storage.save_names().await {
            warn!(
                "Some files have other names on the server than here, and they cannot be noted there: {e}. \
                 After the next mount they are called as the server says"
            );
        }
    }

    fn open_files(&self) -> Vec<Arc<OpenFile>> {
        let all = self.files().at(&StoragePath::root());
        all.into_iter().map(|(_, open)| open).collect()
    }
}

/// Leaves it to the user what to do with the changes to a file that were saved.
fn forget_notes(open: &OpenFile) {
    for rescued in &mut open.state().rescued {
        rescued.note.take().into_iter().for_each(Note::delete);
    }
}

/// `1 file`, or `2 files`.
pub(super) fn plural(number: usize, what: &str) -> String {
    let s = if number == 1 { "" } else { "s" };
    format!("{number} {what}{s}")
}

/// Whether the server has something else than an upload expected.
fn is_conflict(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::Changed | ErrorKind::Exists)
}

/// The path of an open file that there is no local copy of.
pub(super) fn on_server(open: &OpenFile) -> Result<StoragePath> {
    let state = open.state();
    if state.is_gone() {
        return Err(not_found(&state.path));
    }
    Ok(state.path.clone())
}

pub(super) fn not_found(path: &StoragePath) -> Error {
    Error::new(ErrorKind::NotFound, format!("no such file: {path}"))
}

pub(super) fn local(path: &StoragePath, error: &std::io::Error) -> Error {
    Error::local(format!("the local copy of {path} cannot be used"), error)
}
