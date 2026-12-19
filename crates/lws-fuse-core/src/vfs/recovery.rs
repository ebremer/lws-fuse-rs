//! Saving on this computer what the server did not take.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lws_client::datetime::format_rfc3339;

use crate::StoragePath;

/// The most bytes of a path to use in the name of its copy, which can have 255 on most systems.
const LONGEST: usize = 200;
/// What the name of a copy ends with until it is complete.
const INCOMPLETE: &str = ".part";

/// Copies the local file `content`, meant for `path` in the storage, to a new file in `directory`. Its
/// name tells the time (in UTC) and the path. It only gets that once it is complete, so that a part of it
/// is not mistaken for all if this program is ended meanwhile.
pub(super) fn save(content: &Path, path: &StoragePath, directory: &Path) -> io::Result<PathBuf> {
    create_private(directory)?;
    let now = SystemTime::now();
    let whole_seconds = httpdate::fmt_http_date(now);
    let now = httpdate::parse_http_date(&whole_seconds).unwrap_or(now);
    let time = format_rfc3339(now).replace(['-', ':'], "");
    let mut number = 1;
    let (copy, part, mut target) = loop {
        let name = match number {
            1 => format!("{time}-{}", flat(path)),
            _ => format!("{time}-{number}-{}", flat(path)),
        };
        let copy = directory.join(&name);
        let part = directory.join(name + INCOMPLETE);
        match private().open(&part) {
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
        io::copy(&mut content, &mut target)?;
        target.sync_all()
    });
    drop(target);
    if let Err(e) = copied.and_then(|()| fs::rename(&part, &copy)) {
        let _ = fs::remove_file(part);
        return Err(e);
    }
    Ok(copy)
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

/// Creates a file for this user only. (On Windows it has the access rules of its directory, which is in
/// the user's own.)
fn private() -> OpenOptions {
    let mut options = OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    std::os::unix::fs::OpenOptionsExt::mode(&mut options, 0o600);
    options
}

fn create_private(directory: &Path) -> io::Result<()> {
    let mut builder = DirBuilder::new();
    builder.recursive(true);
    #[cfg(unix)]
    std::os::unix::fs::DirBuilderExt::mode(&mut builder, 0o700);
    builder.create(directory)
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

        let copies = [0; 3].map(|_| save(&content, &path, &recovery).unwrap());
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
    fn a_failed_copy_leaves_nothing_behind() {
        let directory = tempfile::tempdir().unwrap();
        let path = StoragePath::parse("/a.txt").unwrap();
        let recovery = directory.path().join("recovery");
        save(&directory.path().join("missing"), &path, &recovery).unwrap_err();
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
            let saving = scope.spawn(|| save(&content, &path, &recovery).unwrap());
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
