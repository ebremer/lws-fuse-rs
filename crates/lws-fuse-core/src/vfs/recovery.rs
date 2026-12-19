//! Saving on this computer what the server did not take.

use std::fs::{self, DirBuilder, File, OpenOptions};
use std::io;
use std::path::{Path, PathBuf};
use std::time::SystemTime;

use lws_client::datetime::format_rfc3339;

use crate::StoragePath;

/// The most bytes of a path to use in the name of its copy, which can have 255 on most systems.
const LONGEST: usize = 200;

/// Copies the local file `content`, meant for `path` in the storage, to a new file in `directory`. Its
/// name tells the time (in UTC) and the path.
pub(super) fn save(content: &Path, path: &StoragePath, directory: &Path) -> io::Result<PathBuf> {
    create_private(directory)?;
    let now = SystemTime::now();
    let whole_seconds = httpdate::fmt_http_date(now);
    let now = httpdate::parse_http_date(&whole_seconds).unwrap_or(now);
    let time = format_rfc3339(now).replace(['-', ':'], "");
    let mut number = 1;
    let (copy, mut target) = loop {
        let name = match number {
            1 => format!("{time}-{}", flat(path)),
            _ => format!("{time}-{number}-{}", flat(path)),
        };
        let copy = directory.join(name);
        match private().open(&copy) {
            Ok(file) => break (copy, file),
            Err(e) if e.kind() == io::ErrorKind::AlreadyExists => number += 1,
            Err(e) => return Err(e),
        }
    };
    let copied = File::open(content).and_then(|mut content| {
        io::copy(&mut content, &mut target)?;
        target.sync_all()
    });
    if let Err(e) = copied {
        drop(target);
        let _ = fs::remove_file(copy); // a part of it would be mistaken for all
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

    #[test]
    fn the_end_of_a_long_path_is_kept() {
        let path = format!("/{}/notes.txt", "é".repeat(300));
        let name = flat(&StoragePath::parse(&path).unwrap());
        assert!(name.len() <= LONGEST, "{}", name.len());
        assert!(name.ends_with("é_notes.txt"), "{name}");
    }
}
