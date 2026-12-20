//! What is still to be uploaded, written down for the next start of this program.
//!
//! The server gets a change only once a program has closed the file. Until then it is in a local copy without
//! a name that says anything. If this program is killed, the copy stays, and the journal tells what it is.
//! [`Vfs::restore`](super::Vfs::restore) reads it.
//!
//! It is in the recovery directory, which only the user can write to, and not with the copies: others can
//! often write to the directory for temporary files, and must not get their files uploaded.

use std::collections::HashMap;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::SystemTime;

use fs4::FileExt;
use lws_client::Url;
use lws_client::datetime::{format_rfc3339, parse_rfc3339};
use serde_json::{Map, Value, json};
use tempfile::{NamedTempFile, TempPath};
use tracing::{debug, warn};

use super::changes::Parts;
use crate::StoragePath;
use crate::storage::Expected;

/// Where in the recovery directory it is.
pub(super) const DIRECTORY: &str = ".unsent";
const EXTENSION: &str = "journal";
/// What the names of the directories for local copies begin with.
const PREFIX: &str = "lws-fuse-";
/// A journal that has grown to this size is written anew, without what is not true any more.
const LARGE: u64 = 1 << 20;

/// What there is to know about a file to upload it later.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Unsent {
    pub path: StoragePath,
    pub media_type: Option<String>,
    /// What the server has to have for that.
    pub expected: Expected,
    /// When the version that the changes replace was last modified, if the server had said that.
    pub replaces: Option<SystemTime>,
    /// What is not in the copy, as it has not been downloaded.
    pub missing: Parts,
}

impl Unsent {
    pub fn to_json(&self) -> Map<String, Value> {
        let expected = match &self.expected {
            Expected::Anything => Value::Null,
            Expected::Nothing => json!("nothing"),
            Expected::Version(etag) => json!({ "etag": etag }),
            Expected::Dated(at) => json!({ "modified": format_rfc3339(*at) }),
        };
        let mut written = Map::new();
        written.insert("path".into(), self.path.as_str().into());
        written.insert("media_type".into(), json!(self.media_type));
        written.insert("expected".into(), expected);
        written.insert("replaces".into(), json!(self.replaces.map(format_rfc3339)));
        if !self.missing.is_empty() {
            let missing: Vec<_> = self.missing.within(u64::MAX).collect();
            written.insert("missing".into(), json!(missing));
        }
        written
    }

    pub fn from_json(written: &Value) -> Option<Self> {
        let date = |value: &Value| parse_rfc3339(value.as_str()?);
        let text = |value: &Value| value.as_str().map(str::to_owned);
        let expected = match &written["expected"] {
            Value::Null => Expected::Anything,
            Value::String(nothing) if nothing == "nothing" => Expected::Nothing,
            version => match text(&version["etag"]) {
                Some(etag) => Expected::Version(etag),
                None => Expected::Dated(date(&version["modified"])?),
            },
        };
        let missing = match &written["missing"] {
            Value::Null => Parts::default(),
            missing => {
                let parts = missing.as_array()?.iter();
                let parts = parts.map(|part| Some((part[0].as_u64()?, part[1].as_u64()?)));
                parts.collect::<Option<_>>()?
            }
        };
        Some(Self {
            path: StoragePath::parse(written["path"].as_str()?).ok()?,
            media_type: text(&written["media_type"]),
            expected,
            replaces: date(&written["replaces"]),
            missing,
        })
    }
}

/// A local copy with changes that the server does not have.
#[derive(Debug, Clone, PartialEq)]
pub(super) struct Entry {
    pub unsent: Unsent,
    /// It is as a program has left it, rather than as it was while one was still writing it.
    pub complete: bool,
    /// Copies of it in the recovery directory, and whether the last one has all changes.
    pub saved: Vec<PathBuf>,
    pub is_saved: bool,
}

impl Entry {
    fn to_json(&self) -> Map<String, Value> {
        let mut written = self.unsent.to_json();
        written.insert("complete".into(), self.complete.into());
        let saved = self.saved.iter().map(|copy| copy.to_string_lossy());
        written.insert("saved".into(), saved.collect());
        written.insert("is_saved".into(), self.is_saved.into());
        written
    }

    fn from_json(written: &Value) -> Option<Self> {
        let saved = written["saved"].as_array()?.iter();
        Some(Self {
            unsent: Unsent::from_json(written)?,
            complete: written["complete"].as_bool()?,
            saved: saved
                .filter_map(|copy| Some(copy.as_str()?.into()))
                .collect(),
            is_saved: written["is_saved"].as_bool()?,
        })
    }
}

/// The directory for the local copies, with its journal. Both are deleted with this, unless there are changes
/// that are nowhere else.
pub(super) struct Spool {
    path: PathBuf,
    journal: Mutex<Option<Journal>>,
    /// This program is about to end, so what is still to be uploaded is left for the next start.
    ending: AtomicBool,
}

struct Journal {
    /// Locked as long as this program runs.
    file: File,
    path: PathBuf,
    /// The first line, which says what the others are about.
    heading: String,
    /// The last line about each copy that has changes, by the name of the copy.
    lines: HashMap<String, (Entry, String)>,
    size: u64,
}

impl Spool {
    /// Creates a directory in `parent` for the local copies of files in the storage at `root`, and its journal
    /// in the directory `recovery`. Without a journal it works as well, but nothing is restored.
    pub fn new_in(parent: &Path, recovery: &Path, root: &Url) -> io::Result<Arc<Self>> {
        let directory = tempfile::Builder::new().prefix(PREFIX).tempdir_in(parent)?;
        let journal = Journal::new_in(&recovery.join(DIRECTORY), directory.path(), root);
        let journal = journal.inspect_err(|e| {
            let recovery = recovery.display();
            warn!(
                "Cannot write down in {recovery} what is still to be uploaded ({e}). It would have to be \
                 searched for if lws-fuse was killed"
            );
        });
        Ok(Arc::new(Self {
            journal: Mutex::new(journal.ok()),
            path: directory.keep(),
            ending: AtomicBool::new(false),
        }))
    }

    pub fn path(&self) -> &Path {
        &self.path
    }

    fn journal(&self) -> MutexGuard<'_, Option<Journal>> {
        self.journal.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Writes down what the local copy called `name` is, or that the server has all that is in it.
    fn note(&self, name: &str, entry: Option<Entry>) {
        let mut journal = self.journal();
        let Some(open) = journal.as_mut() else {
            return;
        };
        if let Err(e) = open.note(name, entry) {
            warn!("Cannot write down any more what is still to be uploaded: {e}");
            *journal = None;
        }
    }

    /// Whether the local copy called `name` has changes that the next start is to care for.
    fn is_left(&self, name: &str) -> bool {
        let journal = self.journal();
        let entry = journal.as_ref().and_then(|open| open.lines.get(name));
        self.ending.load(Ordering::Relaxed) && entry.is_some_and(|(entry, _)| !entry.is_saved)
    }

    /// What is written down now, by the name of the copy.
    #[cfg(test)]
    pub fn entries(&self) -> Vec<(String, Entry)> {
        let journal = self.journal();
        let lines = journal.as_ref().unwrap().lines.iter();
        lines
            .map(|(name, (entry, _))| (name.clone(), entry.clone()))
            .collect()
    }

    /// Leaves everything as it is, as if the program had been killed.
    #[cfg(test)]
    pub fn kill(&self) {
        self.journal().take();
    }

    /// Deletes the copies and the journal, as this program is about to end, unless there are changes that
    /// are nowhere else.
    pub fn remove(&self) {
        self.ending.store(true, Ordering::Relaxed);
        let mut journal = self.journal();
        if let Some(open) = journal.as_ref() {
            if open.lines.values().any(|(entry, _)| !entry.is_saved) {
                return;
            }
        }
        let _ = fs::remove_dir_all(&self.path);
        if let Some(open) = journal.take() {
            let _ = fs::remove_file(open.path);
        }
    }
}

impl Drop for Spool {
    fn drop(&mut self) {
        self.remove(); // again, as something may have been in use before
    }
}

impl Journal {
    fn new_in(directory: &Path, copies: &Path, root: &Url) -> io::Result<Self> {
        private_files::create_dir_all(directory)?;
        // Nobody can have another journal with this name.
        let name = copies.file_name().ok_or(io::ErrorKind::InvalidInput)?;
        let path = directory.join(name).with_extension(EXTENSION);
        let file = private_files::create_new(&path)?;
        FileExt::lock(&file)?;
        let mut journal = Self {
            file,
            path,
            heading: json!({ "copies": copies.to_string_lossy(), "root": root.as_str() })
                .to_string()
                + "\n",
            lines: HashMap::new(),
            size: 0,
        };
        let heading = journal.heading.clone();
        journal.append(&heading)?;
        Ok(journal)
    }

    fn append(&mut self, lines: &str) -> io::Result<()> {
        self.file.write_all(lines.as_bytes())?;
        self.size += lines.len() as u64;
        Ok(())
    }

    fn note(&mut self, name: &str, entry: Option<Entry>) -> io::Result<()> {
        let known = self.lines.get(name).map(|(entry, _)| entry);
        if known == entry.as_ref() {
            return Ok(());
        }
        let mut written = entry.as_ref().map(Entry::to_json).unwrap_or_default();
        written.insert("copy".into(), name.into());
        let line = Value::Object(written).to_string() + "\n";
        self.append(&line)?;
        match entry {
            Some(entry) => drop(self.lines.insert(name.to_owned(), (entry, line))),
            None => drop(self.lines.remove(name)),
        }
        let current: usize = self.lines.values().map(|(_, line)| line.len()).sum();
        if self.size > LARGE.max(2 * current as u64) {
            let lines = self.lines.values().map(|(_, line)| line.as_str());
            let lines: String = [self.heading.as_str()].into_iter().chain(lines).collect();
            self.file.set_len(0)?;
            self.file.seek(SeekFrom::Start(0))?;
            self.size = 0;
            self.append(&lines)?;
        }
        Ok(())
    }
}

/// A local copy of a file.
pub(super) struct LocalFile {
    file: NamedTempFile,
    /// Where it is, and is deleted once it is not needed any more. `None` for one that is not to be touched.
    spool: Option<Arc<Spool>>,
}

impl LocalFile {
    /// A new, empty one.
    pub fn new(spool: &Arc<Spool>) -> io::Result<Self> {
        let file = tempfile::Builder::new()
            .prefix("lws-")
            .tempfile_in(spool.path())?;
        Ok(Self {
            file,
            spool: Some(spool.clone()),
        })
    }

    /// A new one for a file of this `length`, of which nothing is there yet.
    pub fn with_gaps(spool: &Arc<Spool>, length: u64) -> io::Result<Self> {
        let file = Self::new(spool)?;
        private_files::set_len_sparse(file.as_file(), length)?;
        Ok(file)
    }

    /// The file at `path`, which stays as it is.
    pub fn at(path: &Path) -> io::Result<Self> {
        let mut file = NamedTempFile::from_parts(File::open(path)?, TempPath::try_from_path(path)?);
        file.disable_cleanup(true);
        Ok(Self { file, spool: None })
    }

    /// Whether it can be changed.
    pub fn is_changeable(&self) -> bool {
        self.spool.is_some()
    }

    pub fn path(&self) -> &Path {
        self.file.path()
    }

    pub fn as_file(&self) -> &File {
        self.file.as_file()
    }

    /// Where it is, and its name there.
    fn place(&self) -> Option<(&Arc<Spool>, &str)> {
        let name = self.path().file_name()?.to_str()?;
        Some((self.spool.as_ref()?, name))
    }

    /// Writes down what it is, or that the server has all that is in it.
    pub fn note(&self, entry: Option<Entry>) {
        if let Some((spool, name)) = self.place() {
            spool.note(name, entry);
        }
    }
}

impl Drop for LocalFile {
    fn drop(&mut self) {
        let is_left = self
            .place()
            .is_some_and(|(spool, name)| spool.is_left(name));
        if is_left {
            self.file.disable_cleanup(true);
        } else {
            self.note(None);
        }
    }
}

/// What another run of this program has left behind, which did not get to end properly.
pub(super) struct Abandoned {
    journal: PathBuf,
    /// Locked, so that only one program cares for it.
    _locked: File,
    /// The directory with the local copies.
    copies: PathBuf,
    /// The URL of the storage that was mounted.
    pub root: String,
    /// When something was last written down.
    pub until: SystemTime,
    /// The local copies that have changes, and what they are.
    pub entries: Vec<(PathBuf, Entry)>,
}

impl Abandoned {
    /// All of them, as the journals in the directory `recovery` say.
    pub fn all_in(recovery: &Path) -> Vec<Self> {
        let journals = fs::read_dir(recovery.join(DIRECTORY)).into_iter().flatten();
        let journals = journals.filter_map(|file| Some(file.ok()?.path()));
        let journals = journals.filter(|path| path.extension().is_some_and(|e| e == EXTENSION));
        let read = |path: PathBuf| match Self::read(&path) {
            Ok(abandoned) => abandoned,
            Err(e) => {
                debug!("Cannot read {}: {e}", path.display());
                None
            }
        };
        journals.filter_map(read).collect()
    }

    /// `None` if the program that writes this journal is still running.
    fn read(path: &Path) -> io::Result<Option<Self>> {
        let mut file = File::open(path)?;
        if FileExt::try_lock(&file).is_err() {
            return Ok(None);
        }
        let until = file.metadata()?.modified()?;
        let mut text = Vec::new();
        file.read_to_end(&mut text)?;
        // A line that was not completed says nothing.
        let text = String::from_utf8_lossy(&text);
        let mut lines = text
            .lines()
            .map_while(|line| serde_json::from_str(line).ok());
        let heading: Value = lines.next().ok_or(io::ErrorKind::InvalidData)?;
        let text = |name: &str| heading[name].as_str().ok_or(io::ErrorKind::InvalidData);
        let copies = PathBuf::from(text("copies")?);
        let mut entries = HashMap::new();
        for line in lines {
            let Some(name) = line["copy"]
                .as_str()
                .filter(|name| !name.contains(['/', '\\']))
            else {
                continue;
            };
            match Entry::from_json(&line) {
                Some(entry) => drop(entries.insert(copies.join(name), entry)),
                None => drop(entries.remove(&copies.join(name))),
            }
        }
        Ok(Some(Self {
            root: text("root")?.to_owned(),
            entries: entries.into_iter().collect(),
            journal: path.to_owned(),
            _locked: file,
            copies,
            until,
        }))
    }

    /// Deletes it, as everything in it is somewhere else by now.
    pub fn remove(self) {
        let name = self.copies.file_name().and_then(|name| name.to_str());
        if name.is_some_and(|name| name.starts_with(PREFIX)) {
            let _ = fs::remove_dir_all(&self.copies);
        }
        if let Err(e) = fs::remove_file(&self.journal) {
            debug!("Cannot delete {}: {e}", self.journal.display());
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::time::Duration;
    use tempfile::TempDir;

    fn unsent(path: &str, expected: Expected) -> Unsent {
        Unsent {
            path: StoragePath::parse(path).unwrap(),
            media_type: Some("text/plain; charset=utf-8".into()),
            expected,
            replaces: Some(SystemTime::UNIX_EPOCH + Duration::from_millis(1_735_689_600_250)),
            missing: Parts::from_iter([(5, 10), (10, 1 << 40)]),
        }
    }

    fn entry(path: &str) -> Entry {
        Entry {
            unsent: unsent(path, Expected::Nothing),
            complete: true,
            saved: Vec::new(),
            is_saved: false,
        }
    }

    fn new_spool() -> (Arc<Spool>, TempDir) {
        let directory = tempfile::tempdir().unwrap();
        let root = Url::parse("https://storage.example/alice/").unwrap();
        let spool = Spool::new_in(directory.path(), directory.path(), &root).unwrap();
        (spool, directory)
    }

    fn journals(directory: &TempDir) -> usize {
        let journals = fs::read_dir(directory.path().join(DIRECTORY));
        journals.unwrap().count()
    }

    #[test]
    fn what_is_written_down_is_read_again() {
        let at = SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        for expected in [
            Expected::Anything,
            Expected::Nothing,
            Expected::Version("\"a b\"".into()),
            Expected::Dated(at),
        ] {
            let unsent = unsent("/docs/a \u{e9}\"\\\n.txt", expected);
            let written = Value::Object(unsent.to_json()).to_string();
            let read: Value = serde_json::from_str(&written).unwrap();
            assert_eq!(Unsent::from_json(&read), Some(unsent));
        }
    }

    /// As after the program has been killed.
    #[test]
    fn a_journal_tells_what_is_left() {
        let (spool, directory) = new_spool();
        let copies = [(); 4].map(|()| LocalFile::new(&spool).unwrap());
        let [uploaded, renamed, kept, partly] = &copies;
        uploaded.note(Some(entry("/uploaded")));
        uploaded.note(None);
        renamed.note(Some(entry("/old")));
        renamed.note(Some(entry("/new")));
        let saved = Entry {
            complete: false,
            saved: vec!["copy".into()],
            is_saved: true,
            ..entry("/kept")
        };
        kept.note(Some(saved.clone()));
        partly.note(Some(entry("/partly")));
        assert!(Abandoned::all_in(directory.path()).is_empty(), "in use");

        let journal = spool.journal().take().unwrap().path;
        let text = fs::read_to_string(&journal).unwrap();
        fs::write(&journal, &text[..text.len() - 5]).unwrap(); // the last line was not completed
        let found = Abandoned::all_in(directory.path()).pop().unwrap();
        assert_eq!(found.root, "https://storage.example/alice/");
        let mut entries = found.entries.clone();
        entries.sort_by_key(|(_, entry)| entry.unsent.path.as_str().to_owned());
        let expected = [(kept.path(), saved), (renamed.path(), entry("/new"))];
        let expected = expected.map(|(path, entry)| (path.to_owned(), entry));
        assert_eq!(entries, expected);
        let again = Abandoned::all_in(directory.path());
        assert!(again.is_empty(), "somebody cares for it");
        found.remove();
        assert!(!spool.path().exists() && !journal.exists());
    }

    /// A storage can be mounted for months.
    #[test]
    fn a_journal_does_not_grow_forever() {
        let (spool, directory) = new_spool();
        let kept = LocalFile::new(&spool).unwrap();
        let changing = LocalFile::new(&spool).unwrap();
        kept.note(Some(entry("/kept")));
        let mut largest = 0;
        for _ in 0..10_000 {
            changing.note(Some(entry("/changing")));
            changing.note(None);
            largest = largest.max(spool.journal().as_ref().unwrap().size);
        }
        assert!((LARGE - 1000..=LARGE).contains(&largest), "{largest}");
        let journal = spool.journal().take().unwrap();
        assert_eq!(fs::metadata(&journal.path).unwrap().len(), journal.size);
        drop(journal);
        let found = Abandoned::all_in(directory.path()).pop().unwrap();
        assert_eq!(found.entries, [(kept.path().to_owned(), entry("/kept"))]);
    }

    #[test]
    fn nothing_is_left_behind_unless_it_is_nowhere_else() {
        for (complete, is_saved) in [(true, false), (false, false), (true, true)] {
            let (spool, directory) = new_spool();
            let path = spool.path().to_owned();
            let copy = LocalFile::new(&spool).unwrap();
            copy.note(Some(Entry {
                complete,
                is_saved,
                ..entry("/a")
            }));
            let clean = LocalFile::new(&spool).unwrap();
            spool.remove();
            assert_eq!(path.exists(), !is_saved, "even while it is in use");
            drop((copy, clean, spool));
            assert_eq!(path.exists(), !is_saved);
            assert_eq!(journals(&directory), usize::from(!is_saved));
            if !is_saved {
                assert_eq!(fs::read_dir(path).unwrap().count(), 1);
            }
        }
    }

    /// A journal could be broken.
    #[test]
    fn only_a_directory_for_local_copies_is_deleted() {
        let directory = tempfile::tempdir().unwrap();
        let precious = directory.path().join("precious");
        fs::create_dir(&precious).unwrap();
        let journal = directory.path().join(DIRECTORY).join("a.journal");
        let heading = json!({ "copies": precious.to_str().unwrap(), "root": "x" });
        private_files::write_new(&journal, heading.to_string().as_bytes()).unwrap();
        let found = Abandoned::all_in(directory.path()).pop().unwrap();
        found.remove();
        assert!(precious.exists() && !journal.exists());
    }
}
