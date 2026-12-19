//! The state of an open file, shared by all handles on it.
//!
//! HTTP cannot change a part of a resource. So the first change has the whole file copied to a local
//! file, where this and every further change is made, until the copy is uploaded.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use tempfile::NamedTempFile;
use tokio::sync::Mutex as AsyncMutex;

use crate::StoragePath;
use crate::storage::{Attributes, Download, Expected};

/// Where a write goes.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Position {
    /// To this offset. The file grows as needed, and a gap before the data is filled with zeros.
    At(u64),
    /// To this offset, but without making the file longer: what does not fit is left out.
    Within(u64),
    /// To the end of the file.
    End,
}

/// An open file.
pub(super) struct OpenFile {
    /// Only changed while the table of open files is locked, so that nobody opens a file that is just
    /// being taken off the table.
    pub handles: AtomicUsize,
    /// Not held while waiting for the server.
    state: Mutex<State>,
    /// Held during a download, so that there is only one.
    pub loading: AsyncMutex<()>,
    /// Held during an upload, so that there is only one, and while the file is deleted.
    pub uploading: AsyncMutex<()>,
    /// Held while changes are saved in the recovery directory, so that it is only once.
    pub saving: AsyncMutex<()>,
}

pub(super) struct State {
    pub path: StoragePath,
    /// The file's content, once there is a local copy of it.
    copy: Option<Copy>,
    /// When it was last modified: here, or else on the server.
    pub modified: Option<SystemTime>,
    pub media_type: Option<String>,
    /// What the copy is based on.
    pub expected: Expected,
    /// How many changes were made here.
    changes: u64,
    /// How many of them have been uploaded.
    uploaded: u64,
    /// It was deleted, or given up for what the server has. Those who have it open can go on using the
    /// copy, but it is not uploaded any more.
    pub gone: bool,
    /// The server ignores ranges, so the file is better read from a copy.
    pub whole: bool,
    /// The failed attempts to upload it since the last one that succeeded.
    pub failures: u32,
    /// When its changes were last kept for a later attempt, and how many they were.
    kept: Option<(u64, Instant)>,
    /// How often an upload was put off. Only the last of them still counts.
    pub put_off: u64,
    /// Where the changes were saved when they could not be uploaded, and how many they were.
    pub rescued: Vec<(u64, PathBuf)>,
}

/// A local copy.
struct Copy {
    /// Shared with the upload under way, if there is one. It is not changed then: see
    /// [`writable`](Self::writable).
    file: Arc<NamedTempFile>,
    length: u64,
}

/// Changes to upload, and the file as it was then.
pub(super) struct Pending {
    pub path: StoragePath,
    pub file: Arc<NamedTempFile>,
    pub media_type: Option<String>,
    pub expected: Expected,
    /// How many there were. Those that come later are for the next upload.
    pub changes: u64,
}

/// A new local file in the directory `spool`.
pub(super) fn local_file(spool: &Path) -> io::Result<NamedTempFile> {
    tempfile::Builder::new().prefix("lws-").tempfile_in(spool)
}

impl Copy {
    fn empty(spool: &Path) -> io::Result<Self> {
        Ok(Self {
            file: Arc::new(local_file(spool)?),
            length: 0,
        })
    }

    /// The file to make a change in. While an upload reads the present one, that is a copy of it.
    fn writable(&mut self, spool: &Path) -> io::Result<&File> {
        if Arc::get_mut(&mut self.file).is_none() {
            let copy = local_file(spool)?;
            let mut original = self.file.as_file();
            original.seek(SeekFrom::Start(0))?;
            io::copy(&mut original, &mut copy.as_file())?;
            self.file = Arc::new(copy);
        }
        Ok(self.file.as_file())
    }
}

impl OpenFile {
    /// A file on the server, of which `known` is known.
    pub fn existing(path: StoragePath, known: Option<Attributes>) -> Self {
        let (modified, media_type) = known
            .map(|k| (k.modified, k.media_type))
            .unwrap_or_default();
        Self::with(State {
            path,
            copy: None,
            modified,
            media_type,
            expected: Expected::Anything,
            changes: 0,
            uploaded: 0,
            gone: false,
            whole: false,
            failures: 0,
            kept: None,
            put_off: 0,
            rescued: Vec::new(),
        })
    }

    /// A new, empty file, still to be uploaded.
    pub fn new(path: StoragePath, spool: &Path) -> io::Result<Self> {
        let file = Self::existing(path, None);
        let mut state = file.state();
        state.copy = Some(Copy::empty(spool)?);
        state.expected = Expected::Nothing;
        state.touch();
        drop(state);
        Ok(file)
    }

    fn with(state: State) -> Self {
        Self {
            handles: AtomicUsize::new(0),
            state: Mutex::new(state),
            loading: AsyncMutex::default(),
            uploading: AsyncMutex::default(),
            saving: AsyncMutex::default(),
        }
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State {
    /// The size of the local copy, if there is one.
    pub fn length(&self) -> Option<u64> {
        self.copy.as_ref().map(|copy| copy.length)
    }

    /// Whether there are changes to upload.
    pub fn is_changed(&self) -> bool {
        self.changes != self.uploaded && !self.gone
    }

    /// Notes that its changes could not be uploaded, and are kept for a later attempt.
    pub fn is_kept(&mut self) {
        self.kept = Some((self.changes, Instant::now()));
    }

    /// Whether it was tried less than `delay` ago to upload just these changes, in vain, and has not been
    /// done since.
    pub fn was_just_kept(&self, delay: Duration) -> bool {
        let same = |(changes, _): &(u64, Instant)| *changes == self.changes && self.is_changed();
        let kept = self.kept.filter(same);
        kept.is_some_and(|(_, at)| at.elapsed() < delay)
    }

    /// Whether the change to upload is that the file is now empty. Programs often clear a file, or
    /// create it, and write to it only then.
    pub fn is_cleared(&self) -> bool {
        self.is_changed() && self.length() == Some(0)
    }

    fn touch(&mut self) {
        self.changes += 1;
        self.modified = Some(SystemTime::now());
    }

    /// What there is to upload, if anything.
    pub fn pending(&self) -> Option<Pending> {
        self.snapshot().filter(|_| self.is_changed())
    }

    /// The local copy as it is now, if there is one.
    pub fn snapshot(&self) -> Option<Pending> {
        let copy = self.copy.as_ref()?;
        Some(Pending {
            path: self.path.clone(),
            file: copy.file.clone(),
            media_type: self.media_type.clone(),
            expected: self.expected.clone(),
            changes: self.changes,
        })
    }

    /// What is still to be uploaded of what was `pending` before, as another upload may have ended since.
    pub fn still_pending(&self, pending: Pending) -> Option<Pending> {
        let needed = self.is_changed() && pending.changes > self.uploaded;
        needed.then(|| Pending {
            path: self.path.clone(),
            media_type: self.media_type.clone(),
            expected: self.expected.clone(),
            ..pending
        })
    }

    /// Notes that the server has the first `changes` changes, in the version with this `ETag`.
    pub fn is_uploaded(&mut self, changes: u64, etag: Option<&str>) {
        self.uploaded = changes;
        self.expected = Expected::version(etag);
        self.failures = 0;
    }

    /// The `ETag` of the version that the local copy is based on, if it is known.
    pub fn version(&self) -> Option<&str> {
        match &self.expected {
            Expected::Version(etag) => Some(etag),
            _ => None,
        }
    }

    /// Notes that the version `was` of this file has the `ETag` `is` after a rename. A local copy that is
    /// based on another version stays so, and the server will refuse it, as it has to.
    pub fn is_now(&mut self, was: Option<&str>, is: Option<&str>) {
        if was.is_some() && self.version() == was {
            self.expected = Expected::version(is);
        }
    }

    /// Goes on with a `file` that holds what the server has, unless there is a copy by now.
    pub fn load(&mut self, file: NamedTempFile, found: Download) {
        if self.copy.is_none() {
            self.copy = Some(Copy {
                file: Arc::new(file),
                length: found.length,
            });
            self.expected = Expected::version(found.etag.as_deref());
            self.media_type = found.media_type.or(self.media_type.take());
            self.modified = found.modified.or(self.modified);
        }
    }

    /// Reads up to `length` bytes from `offset` of the local copy, if there is one: all of them,
    /// unless the file ends before.
    pub fn read(&self, offset: u64, length: usize) -> Option<io::Result<Vec<u8>>> {
        let mut file = self.copy.as_ref()?.file.as_file();
        Some((|| {
            file.seek(SeekFrom::Start(offset))?;
            let mut data = Vec::new();
            file.take(length as u64).read_to_end(&mut data)?;
            Ok(data)
        })())
    }

    /// Writes to the local copy, which there has to be. Returns how much was written.
    pub fn write(&mut self, position: Position, data: &[u8], spool: &Path) -> io::Result<usize> {
        let copy = self.copy.as_mut().ok_or(io::ErrorKind::NotFound)?;
        let length = copy.length;
        let (offset, data) = match position {
            Position::At(offset) => (offset, data),
            Position::End => (length, data),
            Position::Within(offset) => {
                let room = usize::try_from(length.saturating_sub(offset)).unwrap_or(usize::MAX);
                (offset, &data[..data.len().min(room)])
            }
        };
        if data.is_empty() {
            return Ok(0);
        }
        self.change(spool, |mut file| {
            if offset > length {
                file.set_len(offset)?; // which fills the gap with zeros
            }
            file.seek(SeekFrom::Start(offset))?;
            file.write_all(data)
        })?;
        Ok(data.len())
    }

    /// Cuts the local copy off at `size`, or fills it up with zeros. Without one, only clearing the
    /// file is possible, for which its content is not needed.
    pub fn resize(&mut self, size: u64, spool: &Path) -> io::Result<()> {
        match &self.copy {
            Some(copy) if copy.length == size => return Ok(()),
            None if size == 0 => {
                self.copy = Some(Copy::empty(spool)?);
                self.touch();
                return Ok(());
            }
            _ => {}
        }
        self.change(spool, |file| file.set_len(size))
    }

    fn change(
        &mut self,
        spool: &Path,
        make: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        let copy = self.copy.as_mut().ok_or(io::ErrorKind::NotFound)?;
        let file = copy.writable(spool)?;
        let made = make(file);
        // Of a change that failed, a part can have been made.
        let length = file.metadata().map(|m| m.len());
        copy.length = length.unwrap_or(copy.length);
        self.touch();
        made
    }
}

/// Whether two local files hold the same.
pub(super) fn are_equal(a: &Path, b: &Path) -> io::Result<bool> {
    let (mut a, mut b) = (File::open(a)?, File::open(b)?);
    if a.metadata()?.len() != b.metadata()?.len() {
        return Ok(false);
    }
    let (mut piece, mut other) = (vec![0; 1 << 16], vec![0; 1 << 16]);
    loop {
        let read = a.read(&mut piece)?;
        if read == 0 {
            return Ok(true);
        }
        b.read_exact(&mut other[..read])?;
        if piece[..read] != other[..read] {
            return Ok(false);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tempfile::TempDir;

    fn new_file() -> (OpenFile, TempDir) {
        let spool = tempfile::tempdir().unwrap();
        let path = StoragePath::parse("/f").unwrap();
        (OpenFile::new(path, spool.path()).unwrap(), spool)
    }

    fn read(state: &State) -> Vec<u8> {
        state.read(0, 100).unwrap().unwrap()
    }

    #[test]
    fn writing_beyond_the_end_fills_the_gap_with_zeros() {
        let (file, spool) = new_file();
        let mut state = file.state();
        let written = state.write(Position::At(5), b"abc", spool.path());
        assert_eq!(written.unwrap(), 3);
        assert_eq!(read(&state), b"\0\0\0\0\0abc");
        assert_eq!(state.length(), Some(8));
    }

    #[test]
    fn growing_after_shrinking_does_not_bring_old_data_back() {
        let (file, spool) = new_file();
        let mut state = file.state();
        state
            .write(Position::At(0), b"abcdef", spool.path())
            .unwrap();
        state.resize(2, spool.path()).unwrap();
        state.resize(5, spool.path()).unwrap();
        assert_eq!(read(&state), b"ab\0\0\0");
        state.resize(2, spool.path()).unwrap();
        state.write(Position::At(4), b"Z", spool.path()).unwrap();
        assert_eq!(read(&state), b"ab\0\0Z");
    }

    #[test]
    fn reads_end_with_the_file() {
        let (file, spool) = new_file();
        let mut state = file.state();
        state
            .write(Position::At(0), b"hello", spool.path())
            .unwrap();
        for (offset, length, expected) in [(1, 3, "ell"), (3, 100, "lo"), (5, 10, ""), (99, 1, "")]
        {
            let read = state.read(offset, length).unwrap().unwrap();
            assert_eq!(read, expected.as_bytes(), "{length} from {offset}");
        }
    }

    #[test]
    fn a_write_goes_where_it_is_told_to() {
        let (file, spool) = new_file();
        let mut state = file.state();
        let mut write = |position, data: &[u8]| state.write(position, data, spool.path()).unwrap();
        assert_eq!(write(Position::End, b"hello"), 5);
        assert_eq!(write(Position::End, b" world"), 6);
        assert_eq!(write(Position::Within(9), b"LDXX"), 2, "only what fits");
        assert_eq!(write(Position::Within(11), b"XX"), 0);
        assert_eq!(write(Position::Within(50), b"XX"), 0);
        assert_eq!(read(&state), b"hello worLD");
    }

    #[test]
    fn what_changes_nothing_is_no_change() {
        let (file, spool) = new_file();
        let mut state = file.state();
        let changes = state.changes;
        state.is_uploaded(changes, Some("\"1\""));
        assert!(!state.is_changed());
        state.resize(0, spool.path()).unwrap();
        state.write(Position::At(7), b"", spool.path()).unwrap();
        state
            .write(Position::Within(0), b"x", spool.path())
            .unwrap();
        assert!(!state.is_changed());
        assert!(state.pending().is_none());
        state.write(Position::End, b"x", spool.path()).unwrap();
        assert!(state.is_changed());
    }

    /// What an upload is reading must not change, and neither must those changes be taken for uploaded
    /// that come meanwhile.
    #[test]
    fn a_change_during_an_upload_is_kept_for_the_next() {
        let (file, spool) = new_file();
        let mut state = file.state();
        state
            .write(Position::At(0), b"first", spool.path())
            .unwrap();
        let pending = state.pending().unwrap();
        state
            .write(Position::At(5), b" and second", spool.path())
            .unwrap();
        assert_eq!(std::fs::read(pending.file.path()).unwrap(), b"first");
        assert_eq!(read(&state), b"first and second");

        state.is_uploaded(pending.changes, Some("\"1\""));
        assert!(state.is_changed());
        let pending = state.pending().unwrap();
        assert_eq!(pending.expected, Expected::Version("\"1\"".into()));
        let content = std::fs::read(pending.file.path()).unwrap();
        assert_eq!(content, b"first and second");
    }

    #[test]
    fn nothing_is_copied_for_an_upload_unless_there_is_a_change() {
        let (file, spool) = new_file();
        let mut state = file.state();
        let files = || std::fs::read_dir(spool.path()).unwrap().count();
        state.write(Position::At(0), b"1", spool.path()).unwrap();
        let pending = state.pending().unwrap();
        read(&state);
        assert_eq!(files(), 1);
        state.write(Position::At(0), b"2", spool.path()).unwrap();
        assert_eq!(files(), 2);
        drop(pending);
        state.write(Position::At(0), b"3", spool.path()).unwrap();
        assert_eq!(files(), 1);
        drop(state);
        drop(file);
        assert_eq!(files(), 0);
    }

    #[test]
    fn files_are_compared_by_their_content() {
        let directory = tempfile::tempdir().unwrap();
        let file = |name: &str, content: &[u8]| {
            let file = directory.path().join(name);
            std::fs::write(&file, content).unwrap();
            file
        };
        let long = vec![7; 200_000];
        let mut other = long.clone();
        other[199_999] = 8;
        let (a, b) = (file("a", &long), file("b", &long));
        assert!(are_equal(&a, &b).unwrap());
        assert!(!are_equal(&a, &file("c", &other)).unwrap());
        assert!(!are_equal(&a, &file("d", &long[1..])).unwrap());
        assert!(are_equal(&file("e", b""), &file("f", b"")).unwrap());
    }
}
