//! Saving on this computer what the server did not take.

use std::ffi::OsStr;
use std::fs::{self, File};
use std::io::{self, Read, Seek, SeekFrom, Write};
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use fs4::FileExt;
use lws_client::datetime::format_rfc3339;
use serde_json::{Value, json};
use tracing::{debug, warn};

use super::journal::{DIRECTORY, Unsent};
use super::partial::copy_parts;
use crate::StoragePath;

/// The most bytes of a path to use in the name of its copy, which can have 255 on most systems.
const LONGEST: usize = 200;
/// What the name of a copy ends with until it is complete.
const INCOMPLETE: &str = ".part";
/// What the name of a note about a copy ends with.
const NOTE: &str = ".json";
/// What the name of a copy ends with that has gaps, so that nobody takes it for the file.
const PARTIAL: &str = ".partial";

/// What to say about a copy: where it is, and whether something is missing in it.
pub(super) fn described(copy: &Path) -> String {
    let place = copy.display();
    let is_partial = copy.extension() == Some(OsStr::new(&PARTIAL[1..]));
    if is_partial {
        format!(
            "{place} (only what was read or changed of the file, in its place, and zeros for the rest)"
        )
    } else {
        place.to_string()
    }
}

/// Copies the local file `content`, meant for `path` in the storage, to a new file in `directory`. Its
/// name tells the time (in UTC) and the path. It only gets that once it is complete, so that a part of it
/// is not mistaken for all if this program is ended meanwhile.
///
/// If only some `parts` are there, the rest is not copied.
pub(super) fn save(
    content: &Path,
    parts: Option<&[(u64, u64)]>,
    path: &StoragePath,
    directory: &Path,
) -> io::Result<PathBuf> {
    private_files::create_dir_all(directory)?;
    let now = SystemTime::now();
    let whole_seconds = httpdate::fmt_http_date(now);
    let now = httpdate::parse_http_date(&whole_seconds).unwrap_or(now);
    let time = format_rfc3339(now).replace(['-', ':'], "");
    let mut number = 1;
    let ending = if parts.is_some() { PARTIAL } else { "" };
    let (copy, part, mut target) = loop {
        let name = match number {
            1 => format!("{time}-{}{ending}", flat(path)),
            _ => format!("{time}-{number}-{}{ending}", flat(path)),
        };
        let copy = directory.join(&name);
        let part = directory.join(name + INCOMPLETE);
        match private_files::create_new(&part) {
            // Nobody else can complete a copy with this name now.
            Ok(file) if !copy.exists() => break (copy, part, file),
            Ok(file) => {
                drop(file);
                fs::remove_file(part)?;
            }
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {}
            Err(e) => return Err(e),
        }
        number += 1;
    };
    let copied = File::open(content).and_then(|mut content| {
        match parts {
            Some(parts) => {
                private_files::set_len_sparse(&target, content.metadata()?.len())?;
                copy_parts(&content, &target, parts, true)?;
            }
            None => drop(io::copy(&mut content, &mut target)?),
        }
        target.sync_all()
    });
    drop(target);
    if let Err(e) = copied.and_then(|()| fs::rename(&part, &copy)) {
        let _ = fs::remove_file(part);
        return Err(e);
    }
    Ok(copy)
}

/// Has the next start of this program upload a copy in the recovery directory. Until this one ends it keeps
/// the note locked, and cares for the copy itself.
pub(super) struct Note {
    path: PathBuf,
    file: File,
    /// The URL of the storage that the file belongs to.
    root: String,
    /// Other copies of the file, with fewer changes.
    older: Vec<PathBuf>,
    written: Unsent,
}

/// A copy that has a note, and what the note says.
pub(super) struct Noted {
    pub note: Note,
    pub copy: PathBuf,
}

impl Note {
    /// Writes the note about `copy`, which belongs to the storage at `root`.
    pub fn write(copy: &Path, root: &str, unsent: &Unsent, older: &[PathBuf]) -> io::Result<Self> {
        let path = Self::place(copy).ok_or(io::ErrorKind::InvalidInput)?;
        private_files::create_dir_all(path.parent().unwrap_or(&path))?;
        let file = private_files::create_new(&path)?;
        // Who reads it before it is complete, or if this program ends now, finds nothing in it.
        FileExt::lock(&file)?;
        let mut note = Self {
            path,
            file,
            root: root.to_owned(),
            older: older.to_vec(),
            written: unsent.clone(),
        };
        note.write_anew()?;
        Ok(note)
    }

    fn write_anew(&mut self) -> io::Result<()> {
        let names = self.older.iter().filter_map(|copy| copy.file_name());
        let names: Vec<_> = names.map(|name| name.to_string_lossy()).collect();
        let mut written = self.written.to_json();
        written.insert("root".into(), self.root.as_str().into());
        written.insert("older".into(), json!(names));
        self.file.set_len(0)?;
        self.file.seek(SeekFrom::Start(0))?;
        let text = Value::Object(written).to_string();
        self.file.write_all(text.as_bytes())?;
        self.file.sync_all()
    }

    /// Notes what is true by now: the file can have been renamed, say. What is missing in this copy of it stays so.
    pub fn update(&mut self, unsent: &Unsent) {
        let missing = self.written.missing.clone();
        let unsent = Unsent {
            missing,
            ..unsent.clone()
        };
        if self.written == unsent {
            return;
        }
        self.written = unsent;
        if let Err(e) = self.write_anew() {
            warn!("Cannot change {}: {e}", self.path.display());
        }
    }

    pub fn root(&self) -> &str {
        &self.root
    }

    pub fn older(&self) -> &[PathBuf] {
        &self.older
    }

    pub fn unsent(&self) -> &Unsent {
        &self.written
    }

    fn place(copy: &Path) -> Option<PathBuf> {
        let mut name = copy.file_name()?.to_owned();
        name.push(NOTE);
        Some(copy.parent()?.join(DIRECTORY).join(name))
    }

    /// Deletes it. The copy is not uploaded by itself any more.
    pub fn delete(self) {
        if let Err(e) = fs::remove_file(&self.path) {
            debug!("Cannot delete {}: {e}", self.path.display());
        }
    }

    /// Deletes the note about `copy`, if there is one that nobody else cares for.
    pub fn delete_for(copy: &Path) {
        let note = Self::place(copy).and_then(|path| Self::open(path).ok().flatten());
        note.into_iter().for_each(Self::delete);
    }

    /// The note at `path`. `None` if another program cares for it.
    fn open(path: PathBuf) -> io::Result<Option<Self>> {
        let mut file = File::options().read(true).write(true).open(&path)?;
        if FileExt::try_lock(&file).is_err() {
            return Ok(None);
        }
        let mut text = String::new();
        file.read_to_string(&mut text)?;
        let text: Value = serde_json::from_str(&text)?;
        let read = || {
            let names = text["older"].as_array()?.iter();
            let names = names.filter_map(|name| Path::new(name.as_str()?).file_name());
            let recovery = path.parent()?.parent()?;
            Some((
                text["root"].as_str()?.to_owned(),
                names.map(|name| recovery.join(name)).collect(),
                Unsent::from_json(&text)?,
            ))
        };
        let (root, older, written) = read().ok_or(io::ErrorKind::InvalidData)?;
        Ok(Some(Self {
            path,
            file,
            root,
            older,
            written,
        }))
    }

    /// All notes in the recovery directory that no other program cares for. Those about the oldest copies
    /// come first.
    pub fn all_in(recovery: &Path) -> Vec<Noted> {
        let notes = fs::read_dir(recovery.join(DIRECTORY)).into_iter().flatten();
        let names = notes.filter_map(|note| note.ok()?.file_name().into_string().ok());
        let read = |name: String| {
            let copy = recovery.join(name.strip_suffix(NOTE)?);
            let path = recovery.join(DIRECTORY).join(&name);
            let note = Self::open(path).unwrap_or_else(|e| {
                debug!("Cannot read {name}: {e}");
                None
            })?;
            let Ok(found) = fs::metadata(&copy) else {
                note.delete(); // the user has seen to it
                return None;
            };
            Some((found.modified().ok(), Noted { note, copy }))
        };
        let mut found: Vec<_> = names.filter_map(read).collect();
        found.sort_by_key(|(saved, _)| *saved);
        found.into_iter().map(|(_, noted)| noted).collect()
    }
}

/// A path as a file name. Of a long one the end is kept, which tells more.
fn flat(path: &StoragePath) -> String {
    let path = path.as_str().trim_start_matches('/');
    let mut start = path.len().saturating_sub(LONGEST);
    while !path.is_char_boundary(start) {
        start += 1;
    }
    path[start..].replace(|c: char| c.is_control() || r#"/\:*?"<>|"#.contains(c), "_")
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_copy_tells_the_time_and_the_path() {
        let directory = tempfile::tempdir().unwrap();
        let content = directory.path().join("content");
        fs::write(&content, "unsaved").unwrap();
        let recovery = directory.path().join("a/b");
        let path = StoragePath::parse("/docs/a:b?.txt").unwrap();

        let copies = [0; 3].map(|_| save(&content, None, &path, &recovery).unwrap());
        for copy in &copies {
            assert_eq!(fs::read_to_string(copy).unwrap(), "unsaved");
            let name = copy.file_name().unwrap().to_str().unwrap();
            let (time, rest) = name.split_once("Z-").expect(name);
            assert_eq!(time.len(), "20261219T153045".len(), "{name}");
            assert!(rest.ends_with("docs_a_b_.txt"), "{name}");
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt;
                let mode = |p: &Path| fs::metadata(p).unwrap().permissions().mode() & 0o777;
                assert_eq!(mode(copy), 0o600);
                assert_eq!(mode(&recovery), 0o700);
            }
        }
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 3);
    }

    #[test]
    fn a_copy_with_gaps_is_not_mistaken_for_the_file() {
        let directory = tempfile::tempdir().unwrap();
        let content = directory.path().join("content");
        fs::write(&content, "0123456789").unwrap();
        let recovery = directory.path().join("recovery");
        let path = StoragePath::parse("/a.txt").unwrap();
        let copy = save(&content, Some(&[(1, 3), (9, 10)]), &path, &recovery).unwrap();
        assert_eq!(fs::read(&copy).unwrap(), b"\x0012\0\0\0\0\0\09");
        assert!(copy.to_str().unwrap().ends_with("-a.txt.partial"));
        assert!(described(&copy).contains("zeros for the rest"));
        let whole = save(&content, None, &path, &recovery).unwrap();
        assert_eq!(described(&whole), whole.display().to_string());
    }

    #[test]
    fn a_failed_copy_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let path = StoragePath::parse("/a.txt").unwrap();
        let recovery = directory.path().join("recovery");
        save(&directory.path().join("missing"), None, &path, &recovery).unwrap_err();
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 0);
    }

    /// This program can be ended at any time, and what it leaves must not look complete if it is not.
    #[test]
    fn a_copy_has_its_name_only_once_it_is_complete() {
        const SIZE: usize = 20_000_000;
        let directory = tempfile::tempdir().unwrap();
        let content = directory.path().join("content");
        fs::write(&content, vec![7; SIZE]).unwrap();
        let recovery = directory.path().join("recovery");
        let path = StoragePath::parse("/a.bin").unwrap();
        std::thread::scope(|scope| {
            let saving = scope.spawn(|| save(&content, None, &path, &recovery).unwrap());
            let mut incomplete = 0;
            while !saving.is_finished() {
                for found in fs::read_dir(&recovery).into_iter().flatten().flatten() {
                    let Ok(size) = found.metadata().map(|m| m.len()) else {
                        continue; // it has just got its name
                    };
                    if found.file_name().to_string_lossy().ends_with(INCOMPLETE) {
                        incomplete += 1;
                    } else {
                        assert_eq!(size, SIZE as u64);
                    }
                }
            }
            assert!(incomplete > 0, "seen on the way");
        });
        assert_eq!(fs::read_dir(&recovery).unwrap().count(), 1);
    }

    #[test]
    fn the_end_of_a_long_path_is_kept() {
        let path = format!("/{}/notes.txt", "é".repeat(300));
        let name = flat(&StoragePath::parse(&path).unwrap());
        assert!(name.len() <= LONGEST, "{}", name.len());
        assert!(name.ends_with("é_notes.txt"), "{name}");
    }
}
