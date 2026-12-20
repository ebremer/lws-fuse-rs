//! The state of an open file, shared by all handles on it.
//!
//! Not every server can change a part of a resource. So the first change has the whole file copied to a local
//! file, where this and every further change is made, until the copy is uploaded, or what has changed in it. Of a large
//! file it [has gaps](super::partial) if the server takes just the changes.

use std::fs::File;
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::PathBuf;
use std::sync::atomic::AtomicUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use tokio::sync::Mutex as AsyncMutex;

use super::changes::{Changes, Parts};
use super::journal::{Entry, LocalFile, Spool, Unsent};
use super::partial::LocalCopy;
use super::read_ahead::Window;
use super::recovery::Note;
use crate::StoragePath;
use crate::storage::{Attributes, Download, Expected};

/// With more gaps than this in a local copy, it is better completed. All of them are written down each time.
const MOST_GAPS: usize = 4096;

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
    /// Held during a download, so that there is only one. How much to fetch of a file if the local copy has gaps.
    pub loading: AsyncMutex<Window>,
    /// Held during an upload, so that there is only one, and while the file is deleted.
    pub uploading: AsyncMutex<()>,
    /// Held while changes are saved in the recovery directory, so that it is only once.
    pub saving: AsyncMutex<()>,
}

pub(super) struct State {
    pub path: StoragePath,
    /// The file's content, once there is a local copy of it.
    copy: Option<LocalCopy>,
    /// When it was last modified: here, or else on the server.
    pub modified: Option<SystemTime>,
    pub media_type: Option<String>,
    /// How large it was on the server when it was opened, if that was known.
    pub size: Option<u64>,
    /// What the copy is based on.
    pub expected: Expected,
    /// What can differ in the copy from that.
    changed: Changes,
    /// When that was last modified, if the server said.
    replaces: Option<SystemTime>,
    /// How many changes were made here.
    changes: u64,
    /// How many of them have been uploaded.
    uploaded: u64,
    /// The copy is as a program has left it, rather than as it was while one was still writing it.
    complete: bool,
    /// It was deleted, or given up for what the server has. Those who have it open can go on using the
    /// copy, but it is not uploaded any more.
    gone: bool,
    /// The server ignores ranges, so the file is better read from a copy.
    pub whole: bool,
    /// The failed attempts to upload it since the last one that succeeded.
    pub failures: u32,
    /// When its changes were last kept for a later attempt, and how many they were.
    kept: Option<(u64, Instant)>,
    /// How often an upload was put off. Only the last of them still counts.
    pub put_off: u64,
    /// Where the changes were saved when they could not be uploaded.
    pub rescued: Vec<Rescued>,
    /// How often it began again with what the server has.
    pub renewed: u64,
    /// With more gaps than this, the local copy is completed.
    most_gaps: usize,
}

/// Changes that were saved in the recovery directory.
pub(super) struct Rescued {
    /// How many there were by then.
    pub changes: u64,
    pub copy: PathBuf,
    /// What is missing in that copy.
    pub missing: Parts,
    /// Has the next start of this program upload them, if this one does not get to that.
    pub note: Option<Note>,
}

/// Changes to upload, and the file as it was then.
pub(super) struct Pending {
    pub path: StoragePath,
    pub copy: LocalCopy,
    pub media_type: Option<String>,
    pub expected: Expected,
    /// What can differ from that.
    pub changed: Parts,
    replaces: Option<SystemTime>,
    /// How many there were. Those that come later are for the next upload.
    pub changes: u64,
    /// It is as a program has left it.
    pub complete: bool,
}

impl Pending {
    /// What there is to know to upload them later.
    pub fn unsent(&self) -> Unsent {
        Unsent {
            path: self.path.clone(),
            media_type: self.media_type.clone(),
            expected: self.expected.clone(),
            replaces: self.replaces,
            missing: self.copy.missing.clone(),
        }
    }
}

impl OpenFile {
    /// A file on the server, of which `known` is known.
    pub fn existing(path: StoragePath, known: Option<Attributes>) -> Self {
        Self {
            handles: AtomicUsize::new(0),
            state: Mutex::new(State::of(path, known)),
            loading: AsyncMutex::default(),
            uploading: AsyncMutex::default(),
            saving: AsyncMutex::default(),
        }
    }

    /// A file with changes that an earlier run of this program has not uploaded. The last of the `rescued`
    /// copies has them.
    pub fn restored(unsent: Unsent, rescued: Vec<Rescued>) -> io::Result<Self> {
        let last = rescued.last().ok_or(io::ErrorKind::NotFound)?;
        let file = LocalFile::at(&last.copy)?;
        let (found, changes) = (file.as_file().metadata()?, last.changes);
        let restored = Self::existing(unsent.path, None);
        let mut state = restored.state();
        state.changed = Changes::everything_but(&unsent.missing);
        state.copy = Some(LocalCopy::with_gaps(file, found.len(), unsent.missing));
        state.modified = found.modified().ok();
        state.media_type = unsent.media_type;
        state.expected = unsent.expected;
        state.replaces = unsent.replaces;
        (state.changes, state.complete) = (changes, true);
        state.rescued = rescued;
        drop(state);
        Ok(restored)
    }

    pub fn state(&self) -> MutexGuard<'_, State> {
        self.state.lock().unwrap_or_else(|e| e.into_inner())
    }
}

impl State {
    /// Of a file on the server, of which `known` is known.
    fn of(path: StoragePath, known: Option<Attributes>) -> Self {
        let size = known.as_ref().map(|k| k.size);
        let (modified, media_type) = known
            .map(|k| (k.modified, k.media_type))
            .unwrap_or_default();
        Self {
            path,
            copy: None,
            modified,
            media_type,
            size,
            expected: Expected::Anything,
            changed: Changes::everything(),
            replaces: modified,
            changes: 0,
            uploaded: 0,
            complete: false,
            gone: false,
            whole: false,
            failures: 0,
            kept: None,
            put_off: 0,
            rescued: Vec::new(),
            renewed: 0,
            most_gaps: MOST_GAPS,
        }
    }

    /// Begins again with what the server has, of which `known` is known. There must not be any changes to upload,
    /// unless they were given up.
    pub fn renew(&mut self, known: Option<Attributes>) {
        let renewed = Self::of(self.path.clone(), known);
        let before = std::mem::replace(self, renewed);
        (self.changes, self.uploaded) = (before.changes, before.changes);
        self.put_off = before.put_off;
        self.renewed = before.renewed + 1;
        if !before.gone {
            self.rescued = before.rescued;
        } // or else they are the user's, and stay where they are
    }

    /// Makes this a new file, whose content is the empty `file`, and which is still to be uploaded.
    pub fn create(&mut self, file: LocalFile) {
        self.copy = Some(LocalCopy::whole(file, 0));
        self.expected = Expected::Nothing;
        self.touch(true);
    }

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

    /// Notes a change. `elsewhere` if the local copy is another file since.
    fn touch(&mut self, elsewhere: bool) {
        let known = self.is_changed() && !self.complete && !self.is_saved();
        self.changes += 1;
        self.modified = Some(SystemTime::now());
        self.complete = false;
        if elsewhere || !known {
            self.write_down();
        }
    }

    /// Whether the last copy in the recovery directory has all changes.
    fn is_saved(&self) -> bool {
        let last = self.rescued.last();
        last.is_some_and(|last| last.changes == self.changes)
    }

    /// Notes that a program has left the file as it is after `changes` changes, unless there are more by now.
    pub fn is_complete(&mut self, changes: u64) {
        if changes == self.changes && !self.complete {
            self.complete = true;
            self.write_down();
        }
    }

    /// Writes down what there is to upload, for the next start of this program if this one is killed.
    pub fn write_down(&mut self) {
        let Some(pending) = self.pending() else {
            if let Some(copy) = &self.copy {
                copy.file.note(None);
            }
            return;
        };
        let mut unsent = pending.unsent();
        if !self.complete && !unsent.missing.is_empty() {
            unsent.missing = Parts::everything(); // more is written all the time, so only the file itself tells
        }
        // With a note there is another copy, which can have fewer changes, but belongs to the same file.
        for rescued in &mut self.rescued {
            if let Some(note) = &mut rescued.note {
                note.update(&unsent);
            }
        }
        pending.copy.file.note(Some(Entry {
            unsent,
            complete: self.complete,
            saved: self.rescued.iter().map(|r| r.copy.clone()).collect(),
            is_saved: self.is_saved(),
        }));
    }

    pub fn is_gone(&self) -> bool {
        self.gone
    }

    /// Notes that the file was deleted, or given up for what the server has.
    pub fn let_go(&mut self) {
        self.gone = true;
        self.write_down();
    }

    /// What there is to upload, if anything.
    pub fn pending(&self) -> Option<Pending> {
        self.snapshot().filter(|_| self.is_changed())
    }

    /// The local copy as it is now, if there is one.
    pub fn snapshot(&self) -> Option<Pending> {
        Some(Pending {
            path: self.path.clone(),
            copy: self.copy.clone()?,
            media_type: self.media_type.clone(),
            expected: self.expected.clone(),
            changed: self.changed.all().clone(),
            replaces: self.replaces,
            changes: self.changes,
            complete: self.complete,
        })
    }

    /// What is still to be uploaded of what was `pending` before, as another upload may have ended since. Less
    /// than it says can differ from the version that the server has then.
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
    pub fn is_uploaded(&mut self, changes: u64, etag: Option<&str>, modified: Option<SystemTime>) {
        self.uploaded = changes;
        self.expected = Expected::of(etag, modified);
        self.changed.are_uploaded(changes, self.changes);
        self.replaces = modified;
        self.failures = 0;
        self.write_down();
    }

    /// Takes the copies in the recovery directory that are not needed any more, as the server has all their
    /// changes.
    pub fn take_uploaded(&mut self) -> Vec<Rescued> {
        let uploaded = self.uploaded;
        let (done, left) = std::mem::take(&mut self.rescued)
            .into_iter()
            .partition(|rescued| rescued.changes <= uploaded);
        self.rescued = left;
        done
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

    /// Goes on with a `copy` of what the server has, which was `found`, unless there is one by now.
    pub fn load(&mut self, copy: LocalCopy, found: Download) {
        if self.copy.is_none() {
            self.copy = Some(copy);
            self.expected = Expected::of(found.etag.as_deref(), found.modified);
            self.changed = Changes::nothing();
            self.media_type = found.media_type.or(self.media_type.take());
            self.modified = found.modified.or(self.modified);
            self.replaces = found.modified;
        }
    }

    /// The first part that is missing in the local copy, if there is one, of the `length` bytes from `offset`.
    pub fn missing(&self, offset: u64, length: usize) -> Option<(u64, u64)> {
        let end = offset.saturating_add(length as u64);
        self.copy.as_ref()?.missing.between(offset, end).next()
    }

    /// Whether there are too many gaps in the local copy. That is said again only once there are many more.
    pub fn has_many_gaps(&mut self) -> bool {
        let gaps = self.copy.as_ref().map_or(0, |copy| copy.missing.number());
        let many = gaps > self.most_gaps;
        if many {
            self.most_gaps *= 4;
        }
        many
    }

    /// Fills gaps of the local copy with `data` from the server, which begins at `at`.
    pub fn fill(&mut self, at: u64, data: &[u8], spool: &Arc<Spool>) -> io::Result<()> {
        match &mut self.copy {
            Some(copy) => copy.fill(at, data, spool),
            None => Ok(()),
        }
    }

    /// Completes the local copy with `base`, which has all that the server has.
    pub fn complete(&mut self, base: LocalFile) -> io::Result<()> {
        let Some(copy) = self.copy.clone() else {
            return Ok(());
        };
        self.copy = Some(copy.complete(base)?);
        self.write_down(); // before the one with the gaps is deleted
        Ok(())
    }

    /// Goes on with the `completed` copy instead of the one with gaps, unless that has been changed since.
    pub fn adopt(&mut self, before: &LocalCopy, completed: &LocalCopy) {
        let copy = self.copy.as_mut();
        if let Some(copy) = copy.filter(|copy| Arc::ptr_eq(&copy.file, &before.file)) {
            *copy = completed.clone();
            self.write_down();
        }
    }

    /// Reads up to `length` bytes from `offset` of the local copy, if there is one: all of them,
    /// unless the file ends before. Nothing of that may be [missing](Self::missing).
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
    pub fn write(
        &mut self,
        position: Position,
        data: &[u8],
        spool: &Arc<Spool>,
    ) -> io::Result<usize> {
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
        let changed = (offset.min(length), offset.saturating_add(data.len() as u64));
        self.change(spool, changed, |mut file| {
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
    pub fn resize(&mut self, size: u64, spool: &Arc<Spool>) -> io::Result<()> {
        let length = match &self.copy {
            Some(copy) if copy.length == size => return Ok(()),
            Some(copy) => copy.length,
            None if size == 0 => {
                self.copy = Some(LocalCopy::whole(LocalFile::new(spool)?, 0));
                self.touch(true);
                return Ok(());
            }
            None => 0,
        };
        self.change(spool, (length, size), |file| file.set_len(size))
    }

    /// Makes a change to the bytes from the first place in `changed` up to the second, if that is after it.
    fn change(
        &mut self,
        spool: &Arc<Spool>,
        changed: (u64, u64),
        make: impl FnOnce(&File) -> io::Result<()>,
    ) -> io::Result<()> {
        let copy = self.copy.as_mut().ok_or(io::ErrorKind::NotFound)?;
        let before = Arc::as_ptr(&copy.file);
        let file = copy.writable(spool)?;
        let made = make(file);
        // Of a change that failed, a part can have been made. What was missing still is, as nobody knows how much.
        let length = file.metadata().map(|m| m.len());
        copy.length = length.unwrap_or(copy.length);
        if made.is_ok() {
            copy.missing.remove(changed.0, changed.1);
        }
        copy.missing.remove(copy.length, u64::MAX);
        let elsewhere = Arc::as_ptr(&copy.file) != before;
        if elsewhere {
            self.changed.begin(self.changes); // as somebody is uploading those before
        }
        self.changed.add(changed.0, changed.1);
        self.touch(elsewhere);
        made
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Beside;
    use lws_client::Url;
    use tempfile::TempDir;

    /// A new file, the spool that its local copy is in, and the directory for both that and the journal.
    fn new_file() -> (OpenFile, Arc<Spool>, TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let root = Url::parse("https://storage.example/").unwrap();
        let spool = Spool::new_in(directory.path(), directory.path(), &root).unwrap();
        let file = OpenFile::existing(StoragePath::parse("/f").unwrap(), None);
        file.state().create(LocalFile::new(&spool).unwrap());
        (file, spool, directory)
    }

    fn read(state: &State) -> Vec<u8> {
        state.read(0, 100).unwrap().unwrap()
    }

    #[test]
    fn writing_beyond_the_end_fills_the_gap_with_zeros() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let written = state.write(Position::At(5), b"abc", &spool);
        assert_eq!(written.unwrap(), 3);
        assert_eq!(read(&state), b"\0\0\0\0\0abc");
        assert_eq!(state.length(), Some(8));
    }

    #[test]
    fn growing_after_shrinking_does_not_bring_old_data_back() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        state.write(Position::At(0), b"abcdef", &spool).unwrap();
        state.resize(2, &spool).unwrap();
        state.resize(5, &spool).unwrap();
        assert_eq!(read(&state), b"ab\0\0\0");
        state.resize(2, &spool).unwrap();
        state.write(Position::At(4), b"Z", &spool).unwrap();
        assert_eq!(read(&state), b"ab\0\0Z");
    }

    #[test]
    fn reads_end_with_the_file() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        state.write(Position::At(0), b"hello", &spool).unwrap();
        for (offset, length, expected) in [(1, 3, "ell"), (3, 100, "lo"), (5, 10, ""), (99, 1, "")]
        {
            let read = state.read(offset, length).unwrap().unwrap();
            assert_eq!(read, expected.as_bytes(), "{length} from {offset}");
        }
    }

    #[test]
    fn a_write_goes_where_it_is_told_to() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let mut write = |position, data: &[u8]| state.write(position, data, &spool).unwrap();
        assert_eq!(write(Position::End, b"hello"), 5);
        assert_eq!(write(Position::End, b" world"), 6);
        assert_eq!(write(Position::Within(9), b"LDXX"), 2, "only what fits");
        assert_eq!(write(Position::Within(11), b"XX"), 0);
        assert_eq!(write(Position::Within(50), b"XX"), 0);
        assert_eq!(read(&state), b"hello worLD");
    }

    #[test]
    fn what_changes_nothing_is_no_change() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let changes = state.changes;
        state.is_uploaded(changes, Some("\"1\""), None);
        assert!(!state.is_changed());
        state.resize(0, &spool).unwrap();
        state.write(Position::At(7), b"", &spool).unwrap();
        state.write(Position::Within(0), b"x", &spool).unwrap();
        assert!(!state.is_changed());
        assert!(state.pending().is_none());
        state.write(Position::End, b"x", &spool).unwrap();
        assert!(state.is_changed());
    }

    /// There may be no space left, say, after only a part of it was written, or nothing.
    #[test]
    fn what_could_not_be_changed_is_still_missing() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let copy = LocalFile::with_gaps(&spool, 100).unwrap();
        let missing = Parts::from_iter([(0, 100)]);
        state.copy = Some(LocalCopy::with_gaps(copy, 100, missing));
        state.write(Position::At(10), b"here", &spool).unwrap();
        let full = |_: &File| Err(io::ErrorKind::StorageFull.into());
        state.change(&spool, (50, 60), full).unwrap_err();
        let missing = |state: &State, at| state.missing(at, 1).is_some();
        assert!(!missing(&state, 10) && missing(&state, 50));
        state.fill(45, &[7; 20], &spool).unwrap();
        assert_eq!(state.read(45, 20).unwrap().unwrap(), [7; 20]);
    }

    /// What an upload is reading must not change, and neither must those changes be taken for uploaded
    /// that come meanwhile.
    #[test]
    fn a_change_during_an_upload_is_kept_for_the_next() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        state.write(Position::At(0), b"first", &spool).unwrap();
        let pending = state.pending().unwrap();
        state
            .write(Position::At(5), b" and second", &spool)
            .unwrap();
        assert_eq!(std::fs::read(pending.copy.file.path()).unwrap(), b"first");
        assert_eq!(read(&state), b"first and second");

        state.is_uploaded(pending.changes, Some("\"1\""), None);
        assert!(state.is_changed());
        let pending = state.pending().unwrap();
        assert_eq!(pending.expected, Expected::Version("\"1\"".into()));
        let content = std::fs::read(pending.copy.file.path()).unwrap();
        assert_eq!(content, b"first and second");
    }

    /// An upload can be waiting for another one, while the file is closed, and opened again.
    #[test]
    fn what_begins_again_does_not_mix_up_what_was_before() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let rescued = |changes| Rescued {
            changes,
            copy: PathBuf::from("saved"),
            missing: Parts::default(),
            note: None,
        };
        state.write(Position::End, b"old", &spool).unwrap();
        let old = || state.pending().unwrap();
        let (waiting, pending) = (old(), old());
        state.is_uploaded(pending.changes, Some("\"1\""), None);
        (state.put_off, state.rescued) = (7, vec![rescued(1)]);
        state.renew(None);
        assert!(!state.is_changed() && state.length().is_none());
        assert_eq!((state.put_off, state.rescued.len()), (7, 1));
        state.resize(0, &spool).unwrap();
        state.write(Position::End, b"new", &spool).unwrap();
        assert!(state.still_pending(waiting).is_none());
        assert!(state.pending().is_some());

        // It was given up, so what was saved is not deleted with the next upload.
        state.let_go();
        state.renew(None);
        assert!(!state.is_changed() && !state.is_gone());
        assert!(state.rescued.is_empty());
    }

    /// What is written down about the local copy of a file, and whether that is complete.
    fn written(spool: &Spool, state: &State) -> Option<(Unsent, bool)> {
        let name = state.copy.as_ref()?.file.path().file_name()?.to_str()?;
        let entries = spool.entries();
        let (_, entry) = entries.into_iter().find(|(copy, _)| copy == name)?;
        Some((entry.unsent, entry.complete))
    }

    #[test]
    fn what_is_written_down_is_always_what_is_true() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let complete = |state: &State| written(&spool, state).map(|(_, complete)| complete);
        assert_eq!(complete(&state), Some(false), "from the beginning");
        state.write(Position::End, b"1", &spool).unwrap();
        let changes = state.changes;
        state.is_complete(changes);
        assert_eq!(complete(&state), Some(true));
        state.write(Position::End, b"2", &spool).unwrap();
        assert_eq!(complete(&state), Some(false), "somebody goes on writing");
        state.is_complete(changes);
        assert_eq!(
            complete(&state),
            Some(false),
            "that was about what was before"
        );

        // While that is uploaded, a change is made in another copy. Both are needed.
        let pending = state.pending().unwrap();
        state.write(Position::End, b"3", &spool).unwrap();
        assert_eq!(complete(&state), Some(false));
        assert_eq!(spool.entries().len(), 2);
        state.is_uploaded(pending.changes, Some("\"1\""), None);
        drop(pending);
        let (unsent, _) = written(&spool, &state).unwrap();
        assert_eq!(unsent.expected, Expected::Version("\"1\"".into()));
        assert_eq!(spool.entries().len(), 1);

        let changes = state.changes;
        state.is_uploaded(changes, Some("\"2\""), None);
        assert!(spool.entries().is_empty(), "the server has everything");
        state.write(Position::End, b"4", &spool).unwrap();
        assert_eq!(complete(&state), Some(false));
        state.let_go();
        assert!(spool.entries().is_empty(), "nobody wants it any more");
    }

    /// The next run must not take what is missing for zeros, or what was written for missing.
    #[test]
    fn it_is_only_written_down_what_is_missing_once_nobody_writes_any_more() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let changes = state.changes;
        state.is_uploaded(changes, Some("\"1\""), None);
        let copy = LocalFile::with_gaps(&spool, 100).unwrap();
        let missing = Parts::from_iter([(0, 100)]);
        state.copy = Some(LocalCopy::with_gaps(copy, 100, missing));
        let missing = |state: &State| written(&spool, state).map(|(unsent, _)| unsent.missing);
        for at in [10, 20] {
            state
                .write(Position::At(at), b"0123456789", &spool)
                .unwrap();
            assert_eq!(missing(&state), Some(Parts::everything()));
        }
        let changes = state.changes;
        state.is_complete(changes);
        let left = Parts::from_iter([(0, 10), (30, 100)]);
        assert_eq!(missing(&state), Some(left));
    }

    /// Only the date tells which version it was if the `ETag` is of no use.
    #[test]
    fn the_date_of_what_is_replaced_is_written_down() {
        let (_, spool, _directory) = new_file();
        let date = |days: u64| SystemTime::UNIX_EPOCH + Duration::from_secs(days * 86_400);
        let known = Attributes {
            directory: false,
            size: 1,
            modified: Some(date(1)),
            media_type: None,
        };
        let path = StoragePath::parse("/f").unwrap();
        let cleared = OpenFile::existing(path.clone(), Some(known.clone()));
        cleared.state().resize(0, &spool).unwrap();
        let loaded = OpenFile::existing(path, Some(known));
        let found = Download {
            length: 0,
            etag: Some("W/\"1\"".into()),
            media_type: None,
            modified: Some(date(2)),
            beside: Beside::default(),
        };
        let file = LocalFile::new(&spool).unwrap();
        let copy = LocalCopy::whole(file, 0);
        loaded.state().load(copy, found);
        loaded.state().write(Position::End, b"x", &spool).unwrap();
        let replaced = |file: &OpenFile| {
            let (unsent, _) = written(&spool, &file.state()).unwrap();
            (unsent.expected, unsent.replaces)
        };
        assert_eq!(replaced(&cleared), (Expected::Anything, Some(date(1))));
        // A weak ETag says nothing about the version that can be relied on, but the date does.
        assert_eq!(replaced(&loaded), (Expected::Dated(date(2)), Some(date(2))));
        // Of what was uploaded, the date is not known.
        let mut state = loaded.state();
        let changes = state.changes;
        state.is_uploaded(changes, Some("W/\"2\""), None);
        state.write(Position::End, b"y", &spool).unwrap();
        drop(state);
        assert_eq!(replaced(&loaded), (Expected::Anything, None));
    }

    #[test]
    fn nothing_is_copied_for_an_upload_unless_there_is_a_change() {
        let (file, spool, _directory) = new_file();
        let mut state = file.state();
        let files = || std::fs::read_dir(spool.path()).unwrap().count();
        state.write(Position::At(0), b"1", &spool).unwrap();
        let pending = state.pending().unwrap();
        read(&state);
        assert_eq!(files(), 1);
        state.write(Position::At(0), b"2", &spool).unwrap();
        assert_eq!(files(), 2);
        drop(pending);
        state.write(Position::At(0), b"3", &spool).unwrap();
        assert_eq!(files(), 1);
        drop(state);
        drop(file);
        assert_eq!(files(), 0);
    }
}
