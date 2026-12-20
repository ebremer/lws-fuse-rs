//! Local copies with gaps.
//!
//! To change a few bytes of a large file, the rest of it is not needed here, if the server takes the change without
//! that. So the local copy begins with nothing but gaps, and only what somebody reads is fetched. It has to be of the
//! version that the copy is based on.
//!
//! What is missing must never be taken for zeros. So a copy with gaps is not uploaded as a whole, or renamed, or said
//! to be the file. If all of it is needed after all, it is completed first.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::Path;
use std::sync::Arc;

use tracing::debug;

use super::Vfs;
use super::changes::Parts;
use super::files::{local, not_found, on_server};
use super::journal::{LocalFile, Spool};
use super::open_file::{OpenFile, Pending};
use crate::storage::{Download, Expected, RangeRead};
use crate::{Error, ErrorKind, Result, StoragePath};

/// How much to copy or to compare at a time.
const PIECE: usize = 1 << 16;

/// A local copy of a file.
#[derive(Clone)]
pub(super) struct LocalCopy {
    /// Shared with the upload under way, if there is one. Then nobody changes what is there, but gaps can be filled:
    /// see [`writable`](Self::writable).
    pub file: Arc<LocalFile>,
    pub length: u64,
    /// What has not been fetched from the server. The file has zeros there.
    pub missing: Parts,
}

impl LocalCopy {
    pub fn whole(file: LocalFile, length: u64) -> Self {
        Self::with_gaps(file, length, Parts::default())
    }

    pub fn with_gaps(file: LocalFile, length: u64, missing: Parts) -> Self {
        Self {
            file: Arc::new(file),
            length,
            missing,
        }
    }

    pub fn is_whole(&self) -> bool {
        self.missing.is_empty()
    }

    /// What is there.
    fn present(&self) -> Vec<(u64, u64)> {
        self.missing.others(self.length)
    }

    /// What of it to save where it can be found, or `None` for all.
    pub fn parts(&self) -> Option<Vec<(u64, u64)>> {
        (!self.is_whole()).then(|| self.present())
    }

    /// The file to make a change in. While an upload reads the present one, that is a copy of it.
    pub fn writable(&mut self, spool: &Arc<Spool>) -> io::Result<&File> {
        if Arc::get_mut(&mut self.file).is_none_or(|file| !file.is_changeable()) {
            self.file = Arc::new(self.copied(spool)?);
        }
        Ok(self.file.as_file())
    }

    fn copied(&self, spool: &Arc<Spool>) -> io::Result<LocalFile> {
        if !self.is_whole() {
            let copy = LocalFile::with_gaps(spool, self.length)?;
            copy_parts(self.file.as_file(), copy.as_file(), &self.present(), true)?;
            return Ok(copy);
        }
        let copy = LocalFile::new(spool)?;
        let mut original = self.file.as_file();
        original.seek(SeekFrom::Start(0))?;
        io::copy(&mut original, &mut copy.as_file())?;
        Ok(copy)
    }

    /// Fills gaps with `data` from the server, which begins at `at`. What is there already stays.
    pub fn fill(&mut self, at: u64, data: &[u8], spool: &Arc<Spool>) -> io::Result<()> {
        if !self.file.is_changeable() {
            self.file = Arc::new(self.copied(spool)?);
        }
        let end = at + data.len() as u64;
        let mut file = self.file.as_file();
        for (from, to) in self.missing.between(at, end) {
            file.seek(SeekFrom::Start(from))?;
            file.write_all(&data[(from - at) as usize..(to - at) as usize])?;
        }
        self.missing.remove(at, end);
        Ok(())
    }

    /// Completes it with `base`, which has all that the server has.
    pub fn complete(&self, base: LocalFile) -> io::Result<Self> {
        base.as_file().set_len(self.length)?;
        copy_parts(self.file.as_file(), base.as_file(), &self.present(), false)?;
        Ok(Self::whole(base, self.length))
    }

    /// Whether the file at `other` has the same, as far as it is known here.
    pub fn is_in(&self, other: &Path) -> io::Result<bool> {
        let (mut ours, mut theirs) = (File::open(self.file.path())?, File::open(other)?);
        if theirs.metadata()?.len() != self.length {
            return Ok(false);
        }
        let (mut piece, mut other) = (vec![0; PIECE], vec![0; PIECE]);
        for (from, to) in self.present() {
            ours.seek(SeekFrom::Start(from))?;
            theirs.seek(SeekFrom::Start(from))?;
            for length in pieces(from, to) {
                ours.read_exact(&mut piece[..length])?;
                theirs.read_exact(&mut other[..length])?;
                if piece[..length] != other[..length] {
                    return Ok(false);
                }
            }
        }
        Ok(true)
    }
}

/// Copies these `parts` of a file to the same places of another one. If that `has_zeros`, they need not be written.
pub(super) fn copy_parts(
    mut from: &File,
    mut to: &File,
    parts: &[(u64, u64)],
    has_zeros: bool,
) -> io::Result<()> {
    let mut piece = vec![0; PIECE];
    for &(start, end) in parts {
        from.seek(SeekFrom::Start(start))?;
        let mut at = start;
        for length in pieces(start, end) {
            let piece = &mut piece[..length];
            from.read_exact(piece)?;
            if !has_zeros || piece.iter().any(|byte| *byte != 0) {
                to.seek(SeekFrom::Start(at))?;
                to.write_all(piece)?;
            }
            at += length as u64;
        }
    }
    Ok(())
}

/// How long the pieces are of what is between two places.
fn pieces(from: u64, to: u64) -> impl Iterator<Item = usize> {
    let starts = (from..to).step_by(PIECE);
    starts.map(move |start| (to - start).min(PIECE as u64) as usize)
}

/// Whether a version of a file is the one that is `expected`, or may be.
fn fits(etag: Option<&str>, expected: &Expected) -> bool {
    match expected {
        Expected::Version(version) => etag == Some(version),
        _ => true, // nobody knows which that is
    }
}

fn changed(path: &StoragePath) -> Error {
    let message = format!("{path} has been changed on the server, or deleted");
    Error::new(ErrorKind::Changed, message)
}

impl Vfs {
    /// Begins a local copy without its content, if the file is large, and if the server will probably take the
    /// changes to it without the rest. Otherwise `None`, as if anything fails.
    pub(super) async fn without_content(
        &self,
        open: &OpenFile,
        path: &StoragePath,
    ) -> Option<(LocalCopy, Download)> {
        let is_large = |size| size >= self.options.partial_from;
        let (size, whole) = {
            let state = open.state();
            (state.size, state.whole)
        };
        if size.is_some_and(|size| !is_large(size)) || whole {
            return None;
        }
        let found = self.storage.about(path).await.ok()??;
        let known_version = matches!(
            Expected::version(found.etag.as_deref()),
            Expected::Version(_)
        );
        if !known_version || !is_large(found.length) {
            return None;
        }
        let media_type = found.media_type.clone().unwrap_or_default();
        self.storage.can_patch(path, &media_type).await?;
        let file = LocalFile::with_gaps(&self.spool, found.length);
        let file = file.inspect_err(|e| debug!("Cannot begin a copy of {path} with gaps: {e}"));
        let missing = Parts::from_iter([(0, found.length)]);
        let copy = LocalCopy::with_gaps(file.ok()?, found.length, missing);
        debug!(
            "{path} has {} bytes, and is only downloaded as far as it is read",
            found.length
        );
        Some((copy, found))
    }

    /// Fetches what is missing in the local copy of a file of the `length` bytes from `offset`, or at least a part of
    /// that. There may be no local copy afterwards: without changes there is no need to keep to a version that the
    /// server does not have any more.
    pub(super) async fn fetch(&self, open: &OpenFile, offset: u64, length: usize) -> Result<()> {
        let mut window = open.loading.lock().await;
        let mut path = on_server(open)?;
        loop {
            let (from, to, expected) = {
                let state = open.state();
                let Some((from, to)) = state.missing(offset, length) else {
                    return Ok(()); // somebody else has fetched it
                };
                (from, to, state.expected.clone())
            };
            let wanted = window.at(from).max((to - from) as usize);
            let read = match self.storage.read_range(&path, from, wanted).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {
                    path = self.renamed_since(open, &path).await.ok_or(e)?;
                    continue;
                }
                read => read?,
            };
            if is_no_help(&read, &expected) {
                return self.complete_now(open).await;
            }
            window.ends(from + read.data.len() as u64);
            if self
                .is_still_of(open, read.etag.as_deref(), &expected)
                .await?
            {
                let mut state = open.state();
                let filled = state.fill(from, &read.data, &self.spool);
                return filled.map_err(|e| local(&state.path, &e));
            }
            return Ok(());
        }
    }

    /// Whether what was fetched goes with the local copy, which was based on the version that was `expected` before
    /// that. If it does not, and there are no changes, the file begins again with what the server has.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if it does not, and there are changes.
    async fn is_still_of(
        &self,
        open: &OpenFile,
        etag: Option<&str>,
        expected: &Expected,
    ) -> Result<bool> {
        if fits(etag, expected) || fits(etag, &open.state().expected) {
            return Ok(true);
        }
        // An upload of changes can have made this version, and the answer to that is still to come.
        let _ended = open.uploading.lock().await;
        let mut state = open.state();
        if fits(etag, &state.expected) {
            return Ok(true);
        }
        if state.is_changed() {
            return Err(changed(&state.path));
        }
        state.renew(None);
        Ok(false)
    }

    /// Completes the local copy of a file.
    pub(super) async fn complete(&self, open: &OpenFile) -> Result<()> {
        let _loading = open.loading.lock().await;
        self.complete_now(open).await
    }

    /// The same for those who have locked [`OpenFile::loading`].
    async fn complete_now(&self, open: &OpenFile) -> Result<()> {
        let mut path = on_server(open)?;
        let expected = open.state().expected.clone();
        loop {
            let base = LocalFile::new(&self.spool).map_err(|e| local(&path, &e))?;
            let Some(found) = self.storage.download(&path, base.path()).await? else {
                let renamed = self.renamed_since(open, &path).await;
                path = renamed.ok_or_else(|| not_found(&path))?;
                continue;
            };
            if self
                .is_still_of(open, found.etag.as_deref(), &expected)
                .await?
            {
                let completed = open.state().complete(base);
                completed.map_err(|e| local(&path, &e))?;
            }
            return Ok(());
        }
    }

    /// Completes what is to be uploaded, as the server does not take only the changes. To be called with
    /// [`OpenFile::uploading`] locked.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if the server has another version by now.
    pub(super) async fn complete_pending(
        &self,
        open: &OpenFile,
        pending: &mut Pending,
    ) -> Result<()> {
        let path = &pending.path;
        let failed = |e: io::Error| local(path, &e);
        let base = LocalFile::new(&self.spool).map_err(failed)?;
        let found = self.storage.download(path, base.path()).await?;
        if !found.is_some_and(|found| fits(found.etag.as_deref(), &pending.expected)) {
            return Err(changed(path));
        }
        let mut state = open.state(); // which uses the same file, unless there have been changes since
        let completed = pending.copy.complete(base).map_err(failed)?;
        state.adopt(&pending.copy, &completed);
        pending.copy = completed;
        Ok(())
    }

    /// Fetches what is missing of what counts as changed: small gaps between changes do, too. Returns whether nothing
    /// is missing then. To be called with [`OpenFile::uploading`] locked.
    ///
    /// # Errors
    /// [`ErrorKind::Changed`] if the server has another version by now.
    pub(super) async fn fill_changed(
        &self,
        open: &OpenFile,
        pending: &mut Pending,
    ) -> Result<bool> {
        let copy = &pending.copy;
        let changed_parts = pending.changed.within(copy.length);
        let missing = changed_parts.flat_map(|(from, to)| copy.missing.between(from, to));
        for (mut from, to) in missing.collect::<Vec<_>>() {
            while from < to {
                let length = usize::try_from(to - from).unwrap_or(usize::MAX);
                let read = match self.storage.read_range(&pending.path, from, length).await {
                    Err(e) if e.kind() == ErrorKind::NotFound => {
                        return Err(changed(&pending.path));
                    }
                    read => read?,
                };
                if is_no_help(&read, &pending.expected) {
                    return Ok(false);
                }
                if !fits(read.etag.as_deref(), &pending.expected) {
                    return Err(changed(&pending.path));
                }
                let _state = open.state(); // which uses the same file, unless there have been changes since
                let filled = pending.copy.fill(from, &read.data, &self.spool);
                filled.map_err(|e| local(&pending.path, &e))?;
                from += read.data.len() as u64;
            }
        }
        Ok(true)
    }
}

/// Whether the server has not sent the range, or not said which version it is of.
fn is_no_help(read: &RangeRead, expected: &Expected) -> bool {
    let is_unknown = read.etag.is_none() && matches!(expected, Expected::Version(_));
    read.range_ignored || is_unknown || read.data.is_empty()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lws_client::Url;

    #[test]
    fn files_are_compared_by_what_is_known_of_them() {
        let directory = tempfile::tempdir().unwrap();
        let root = Url::parse("https://storage.example/").unwrap();
        let spool = Spool::new_in(directory.path(), directory.path(), &root).unwrap();
        let copy = |content: &[u8], missing: &[(u64, u64)]| {
            let file = LocalFile::new(&spool).unwrap();
            file.as_file().write_all(content).unwrap();
            let missing = Parts::from_iter(missing.iter().copied());
            LocalCopy::with_gaps(file, content.len() as u64, missing)
        };
        let content = vec![7; 200_000];
        let mut other = content.clone();
        other[199_999] = 8;
        let is_in = |ours: &LocalCopy, theirs: &[u8]| {
            let theirs = copy(theirs, &[]);
            ours.is_in(theirs.file.path()).unwrap()
        };
        let whole = copy(&content, &[]);
        assert!(is_in(&whole, &content));
        assert!(!is_in(&whole, &other));
        assert!(!is_in(&whole, &content[1..]));
        assert!(!is_in(&whole, &[&content[..], b"more"].concat()));
        assert!(is_in(&copy(b"", &[]), b""));
        assert!(is_in(
            &copy(&content, &[(5, 10), (199_999, 200_000)]),
            &other
        ));
        assert!(!is_in(
            &copy(&content, &[(5, 10), (199_998, 199_999)]),
            &other
        ));
    }
}
