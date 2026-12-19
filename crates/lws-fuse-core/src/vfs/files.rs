//! Opening, reading and changing files.
//!
//! Changes are uploaded when the file is closed. One that fails is not lost: the changes are kept, for
//! another attempt, and saved in a local file, in case that one comes to nothing as well.

use std::path::PathBuf;
use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::Duration;

use futures_util::{StreamExt, stream};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, error, info, warn};

use super::open_file::{OpenFile, Pending, Position, are_equal, local_file};
use super::read_ahead::ReadAhead;
use super::{Info, Vfs, media_type, recovery};
use crate::storage::{Expected, Stored};
use crate::{Error, ErrorKind, Result, StoragePath};

/// The longest wait before another attempt to upload a file.
const LAST_RETRY_DELAY: Duration = Duration::from_secs(15 * 60);
/// How many files to upload at once when the filesystem is shut down.
const UPLOADS_AT_ONCE: usize = 8;

/// A handle on an open file. It has to be [closed](Vfs::close).
pub struct File {
    open: Arc<OpenFile>,
    ahead: AsyncMutex<ReadAhead>,
    /// Something was changed through this handle.
    changed: AtomicBool,
    closed: AtomicBool,
}

impl File {
    fn on(open: Arc<OpenFile>, changed: bool) -> Self {
        Self {
            open,
            ahead: AsyncMutex::default(),
            changed: AtomicBool::new(changed),
            closed: AtomicBool::new(false),
        }
    }

    /// Where the file is now. The server can give a new file another name than it was created with.
    pub fn path(&self) -> StoragePath {
        self.open.state().path.clone()
    }
}

impl Vfs {
    /// Opens the file at `path`.
    pub fn open(&self, path: StoragePath) -> File {
        let known = self.recent().attributes(&path).flatten();
        let mut files = self.files();
        let open = files.entry(path.clone());
        let open = open.or_insert_with(|| Arc::new(OpenFile::existing(path, known)));
        open.handles.fetch_add(1, Ordering::Relaxed);
        File::on(open.clone(), false)
    }

    /// Creates a file and opens it. The server only gets it once it is closed.
    ///
    /// # Errors
    /// [`ErrorKind::Exists`] if there is something at `path`.
    pub async fn create(&self, path: StoragePath) -> Result<File> {
        let exists = || Error::new(ErrorKind::Exists, format!("{path} exists"));
        if self.find(&path).await?.is_some() {
            return Err(exists());
        }
        let open = OpenFile::new(path.clone(), self.spool.path());
        let open = Arc::new(open.map_err(|e| local(&path, &e))?);
        open.handles.fetch_add(1, Ordering::Relaxed);
        let mut files = self.files();
        if let Some(present) = files.get(&path) {
            let mut present = present.state();
            if present.length().is_some() {
                return Err(exists()); // created just now
            }
            present.gone = true; // open here, but deleted on the server
        }
        files.insert(path, open.clone());
        Ok(File::on(open, true))
    }

    /// What is known about an open file.
    pub async fn info(&self, file: &File) -> Result<Info> {
        if let Some(info) = self.local_info(&file.open) {
            return Ok(info);
        }
        self.stat(&on_server(&file.open)?).await
    }

    /// What is known about a file from its local copy, if there is one.
    pub(super) fn local_info(&self, open: &OpenFile) -> Option<Info> {
        let state = open.state();
        Some(self.info_of(false, state.length()?, state.modified))
    }

    /// Reads up to `length` bytes from `offset`: all of them, unless the file ends before.
    pub async fn read(&self, file: &File, offset: u64, length: usize) -> Result<Vec<u8>> {
        let whole = file.open.state().whole;
        if whole {
            self.load(&file.open).await?;
        }
        let copied = file.open.state().read(offset, length);
        if let Some(read) = copied {
            return read.map_err(|e| local(&file.path(), &e));
        }
        let path = on_server(&file.open)?;
        let mut ahead = file.ahead.lock().await;
        let changes = {
            let recent = self.recent();
            if ahead.is_new() {
                if let Some(block) = recent.beginning(&path) {
                    ahead.begin_with(block);
                }
            }
            recent.changes
        };
        let mut fetched = false;
        let fetch = |from, length| {
            fetched = true;
            self.storage.read_range(&path, from, length)
        };
        let read = ahead.read(offset, length, fetch).await?;
        if read.range_ignored {
            debug!("The server ignores ranges; {path} is read whole");
            file.open.state().whole = true;
        } else if let Some(block) = ahead.beginning().filter(|_| fetched) {
            self.recent().put_beginning(changes, &path, block);
        }
        Ok(read.data)
    }

    /// Writes to a file, and returns how much was written: less than all of `data` only with
    /// [`Position::Within`].
    pub async fn write(&self, file: &File, position: Position, data: &[u8]) -> Result<usize> {
        self.load(&file.open).await?;
        if file.closed.load(Ordering::Relaxed) && !file.open.state().gone {
            // Windows may write what was changed in memory only now. Back on the table, it is uploaded
            // even if the handle is not closed again.
            let mut files = self.files();
            let place = files.entry(file.path());
            place.or_insert_with(|| file.open.clone());
        }
        file.changed.store(true, Ordering::Relaxed);
        let mut state = file.open.state();
        let written = state.write(position, data, self.spool.path());
        written.map_err(|e| local(&state.path, &e))
    }

    /// Cuts a file off at `size`, or fills it up with zeros.
    pub async fn resize(&self, file: &File, size: u64) -> Result<()> {
        if size > 0 {
            self.load(&file.open).await?; // to clear a file, its content is not needed
        }
        file.changed.store(true, Ordering::Relaxed);
        let mut state = file.open.state();
        let resized = state.resize(size, self.spool.path());
        resized.map_err(|e| local(&state.path, &e))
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
        let path = on_server(open)?;
        let file = local_file(self.spool.path()).map_err(|e| local(&path, &e))?;
        let found = self.storage.download(&path, file.path()).await?;
        // To go on with an empty file instead would lose what was in it.
        let found = found.ok_or_else(|| not_found(&path))?;
        open.state().load(file, found);
        Ok(())
    }

    /// Uploads what was changed through this handle, as far as it has not been.
    ///
    /// Only that a file is now empty can wait: it is uploaded a moment later, unless it is written to
    /// before, as many programs do to save a file. So that is one upload, and if it fails, the server
    /// is not left with an empty file.
    pub async fn flush(&self, file: &File) -> Result<()> {
        if !file.changed.swap(false, Ordering::Relaxed) {
            return Ok(());
        }
        if file.open.state().is_cleared() {
            self.upload_later(&file.open, self.options.empty_delay);
            return Ok(());
        }
        self.upload(&file.open).await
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
        }
        result
    }

    /// Closes a handle. The changes made through it are uploaded, as by [`flush`](Self::flush), and
    /// with the last handle all that are left.
    ///
    /// If that fails, the changes are kept and saved, and the failure has been logged. A handle can be
    /// closed again if it was written to after the first time.
    pub async fn close(&self, file: &File) -> Result<()> {
        let open = &file.open;
        let others = {
            let _files = self.files();
            if !file.closed.swap(true, Ordering::Relaxed) {
                open.handles.fetch_sub(1, Ordering::Relaxed);
            }
            open.handles.load(Ordering::Relaxed)
        };
        if others > 0 {
            let flushed = self.flush(file).await;
            return flushed.inspect_err(|e| warn!("Cannot upload {} yet: {e}", file.path()));
        }
        file.changed.store(false, Ordering::Relaxed);
        if open.state().is_cleared() {
            self.upload_later(open, self.options.empty_delay);
            return Ok(());
        }
        self.finish(open).await
    }

    /// Uploads what is left to upload of a file that nobody has open any more, and forgets it. If that
    /// is not possible, sees to it that nothing is lost.
    async fn finish(&self, open: &Arc<OpenFile>) -> Result<()> {
        let result = self.upload(open).await;
        match &result {
            Ok(()) => self.discard_saved(open),
            Err(e) if is_conflict(e) => self.give_way(open, e).await,
            Err(e) => self.keep(open, e).await,
        }
        let mut files = self.files();
        if open.handles.load(Ordering::Relaxed) == 0 && !open.state().is_changed() {
            remove(&mut files, open);
        }
        result
    }

    /// Uploads the changes to a file, if there are any. If that fails, they are still to be uploaded.
    async fn upload(&self, open: &Arc<OpenFile>) -> Result<()> {
        let _uploading = open.uploading.lock().await;
        let pending = open.state().pending();
        let Some(pending) = pending else {
            return Ok(());
        };
        let media_type = self.media_type(&pending).await;
        let (path, file) = (&pending.path, pending.file.path());
        let stored = self
            .storage
            .upload(path, file, &media_type, &pending.expected);
        let stored = match stored.await {
            Err(e) if is_conflict(&e) => self.already_stored(&pending).await.ok_or(e),
            stored => stored,
        };
        let stored = stored.inspect_err(|_| open.state().failures += 1)?;
        open.state().media_type = Some(media_type);
        let changes = pending.changes;
        drop(pending); // or the next change would have to make a copy
        self.settle(open, changes, stored);
        Ok(())
    }

    /// What the server holds, if that is what was to be uploaded. So it is if an earlier attempt
    /// succeeded, but the connection was lost before the answer came.
    async fn already_stored(&self, pending: &Pending) -> Option<Stored> {
        let ours = pending.file.clone();
        let length = ours.as_file().metadata().ok()?.len();
        let found = self.storage.stat(&pending.path).await.ok()??;
        if found.directory || found.size != length {
            return None;
        }
        let theirs = local_file(self.spool.path()).ok()?;
        let found = self.storage.download(&pending.path, theirs.path()).await;
        let etag = found.ok()??.etag;
        let same = tokio::task::spawn_blocking(move || are_equal(ours.path(), theirs.path()));
        let same = same.await.ok()?.ok()?;
        same.then(|| Stored {
            path: pending.path.clone(),
            etag,
        })
    }

    /// Notes that the server has the first `changes` changes to a file, and where.
    fn settle(&self, open: &Arc<OpenFile>, changes: u64, stored: Stored) {
        let mut files = self.files();
        let path = open.state().path.clone();
        if stored.path != path && remove(&mut files, open) {
            let place = files.entry(stored.path.clone());
            place.or_insert_with(|| open.clone());
        }
        let mut state = open.state();
        state.is_uploaded(changes, stored.etag.as_deref());
        state.path = stored.path.clone();
        drop(state);
        drop(files);
        self.forget(&path);
        self.forget(&stored.path);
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

    /// Keeps changes that could not be uploaded. Whoever opens the file sees them, and closing it
    /// uploads them, as does unmounting. If the failure may pass, it is also tried again in a while.
    async fn keep(&self, open: &Arc<OpenFile>, failure: &Error) {
        let (path, failures) = {
            let state = open.state();
            (state.path.clone(), state.failures)
        };
        match self.rescue(open).await {
            Ok((copy, true)) => {
                let copy = copy.display();
                error!(
                    "Cannot upload {path}: {failure}. The changes are kept, and saved as {copy}"
                );
            }
            Ok((_, false)) => debug!("Still cannot upload {path}: {failure}"),
            Err(e) => error!("Cannot upload {path}: {failure}. The changes are kept, but: {e}"),
        }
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
        let copy = copy.display();
        error!("{conflict}, so your changes are not uploaded, but saved as {copy}");
        let path = open.state().path.clone();
        let mut files = self.files();
        if open.handles.load(Ordering::Relaxed) == 0 {
            remove(&mut files, open);
            open.state().gone = true;
        }
        drop(files);
        self.forget(&path);
    }

    /// Deletes what was saved of changes that the server has by now.
    fn discard_saved(&self, open: &OpenFile) {
        let (path, saved) = {
            let mut state = open.state();
            if state.is_changed() || state.gone {
                return;
            }
            (state.path.clone(), std::mem::take(&mut state.rescued))
        };
        if !saved.is_empty() {
            info!("{path} has been uploaded after all");
        }
        for (_, copy) in saved {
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
            (state.pending(), state.rescued.last().cloned())
        };
        let changes = pending.as_ref().map(|pending| pending.changes);
        if let Some((_, copy)) = last.filter(|(at, _)| changes.is_none_or(|c| c == *at)) {
            return Ok((copy, false));
        }
        let pending = pending.ok_or_else(|| failed(std::io::ErrorKind::NotFound.into()))?;
        let directory = directory.clone();
        let save = move || recovery::save(pending.file.path(), &pending.path, &directory);
        let saved = tokio::task::spawn_blocking(save).await;
        let copy = saved.unwrap_or_else(|e| Err(e.into())).map_err(failed)?;
        let mut state = open.state();
        state.rescued.push((pending.changes, copy.clone()));
        Ok((copy, true))
    }

    /// Uploads a file after `delay`, unless somebody is writing to it then, who will close it. This
    /// replaces an earlier call for the same file.
    fn upload_later(&self, open: &Arc<OpenFile>, delay: Duration) {
        let put_off = {
            let mut state = open.state();
            state.put_off += 1;
            state.put_off
        };
        let (vfs, open) = (self.me.clone(), open.clone());
        tokio::spawn(async move {
            tokio::time::sleep(delay).await;
            let Some(vfs) = vfs.upgrade() else {
                return;
            };
            if open.state().put_off != put_off {
                return;
            }
            if open.handles.load(Ordering::Relaxed) == 0 {
                let _ = vfs.finish(&open).await; // which logs a failure
            } else if open.state().is_cleared() {
                if let Err(e) = vfs.upload(&open).await {
                    warn!("Cannot upload {} yet: {e}", open.state().path);
                }
            }
        });
    }

    /// Deletes the file at `path`. Those who have it open can go on using what they changed, but that
    /// is not uploaded any more.
    pub async fn remove_file(&self, path: &StoragePath) -> Result<()> {
        let open = self.files().get(path).cloned();
        let Some(open) = open else {
            self.storage.delete(path, false).await?;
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
        remove(&mut self.files(), &open);
        open.state().gone = true;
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

    /// Deletes the local copies, for a program that ends without [shutting down](Self::shut_down).
    pub fn discard_copies(&self) {
        let _ = std::fs::remove_dir_all(self.spool.path());
    }

    /// Uploads everything that is still to be uploaded. To be called once nothing uses the filesystem
    /// any more. What cannot be uploaded is left in the recovery directory.
    pub async fn shut_down(&self) {
        let open = self.open_files().into_iter();
        let changed = open.filter(|open| open.state().is_changed());
        let uploads = stream::iter(changed);
        let uploads = uploads.for_each_concurrent(UPLOADS_AT_ONCE, |open| async move {
            // Saved first of all, in case there is no time for the upload: a system that shuts down,
            // say, leaves a few seconds.
            let saved = self.rescue(&open).await;
            let path = open.state().path.clone();
            match (self.upload(&open).await, saved) {
                (Ok(()), _) => self.discard_saved(&open),
                (Err(e), Ok((copy, _))) => {
                    let copy = copy.display();
                    error!("Could not upload {path}: {e}. The changes are saved as {copy}");
                }
                (Err(e), Err(lost)) => {
                    error!("Could not upload {path}: {e}. The changes are lost: {lost}");
                }
            }
        });
        uploads.await;
    }

    fn open_files(&self) -> Vec<Arc<OpenFile>> {
        self.files().values().cloned().collect()
    }
}

/// Takes a file off the table of open files, and says whether it was there.
fn remove(files: &mut super::OpenFiles, open: &Arc<OpenFile>) -> bool {
    let path = open.state().path.clone();
    let there = files.get(&path).is_some_and(|f| Arc::ptr_eq(f, open));
    if there {
        files.remove(&path);
    }
    there
}

/// Whether the server has something else than an upload expected.
fn is_conflict(error: &Error) -> bool {
    matches!(error.kind(), ErrorKind::Changed | ErrorKind::Exists)
}

/// The path of an open file that there is no local copy of.
fn on_server(open: &OpenFile) -> Result<StoragePath> {
    let state = open.state();
    if state.gone {
        return Err(not_found(&state.path));
    }
    Ok(state.path.clone())
}

fn not_found(path: &StoragePath) -> Error {
    Error::new(ErrorKind::NotFound, format!("no such file: {path}"))
}

fn local(path: &StoragePath, error: &std::io::Error) -> Error {
    Error::local(format!("the local copy of {path} cannot be used"), error)
}
