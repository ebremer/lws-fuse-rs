//! Files for secrets: keys, saved logins, and what a user has not uploaded yet.
//!
//! Only the user can read them, from the moment they exist: the access rules are given when a file or
//! directory is created, never changed afterwards, or somebody could be faster. On Unix they are the
//! modes `0600` and `0700`. On Windows it is a list of who has access: the user, and the system and
//! administrators, who could give themselves access anyway. It replaces what would be inherited.

use std::fs::{self, File};
use std::io::{self, Write};
use std::path::{Component, Path, PathBuf};
use std::time::Duration;

use tempfile::TempPath;

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{access_rules, current_user};

/// How often to try to replace a file that somebody else has open, and how long to wait before each attempt
/// but the first.
const ATTEMPTS: usize = 100;
const PAUSE: Duration = Duration::from_millis(20);

/// Creates `directory`, and those above it that are missing. One that exists is left as it is.
pub fn create_dir_all(directory: &Path) -> io::Result<()> {
    if directory.as_os_str().is_empty() || directory.is_dir() {
        return Ok(());
    }
    if let Some(above) = directory.parent() {
        create_dir_all(above)?;
    }
    match create_dir(directory) {
        // Somebody else was faster, or it is the directory itself, as in `a/.`.
        Err(_) if directory.is_dir() => Ok(()),
        created => created,
    }
}

/// Creates the file at `path` for writing, in a directory that exists.
///
/// # Errors
/// [`io::ErrorKind::AlreadyExists`] if there is something at `path`, which is left as it is.
pub fn create_new(path: &Path) -> io::Result<File> {
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        let mut options = File::options();
        options.write(true).create_new(true).mode(0o600).open(path)
    }
    #[cfg(windows)]
    {
        windows::create_new(path)
    }
}

/// Gives a new, empty file this `length`. What is never written to it reads as zeros. It takes no space, and no time,
/// unless the file system cannot do that.
pub fn set_len_sparse(file: &File, length: u64) -> io::Result<()> {
    // Or Windows would write zeros to everything before the first place that is written to.
    #[cfg(windows)]
    let _ = windows::make_sparse(file);
    file.set_len(length)
}

/// Creates the file at `path` with this content, and the directories above it that are missing.
///
/// # Errors
/// [`io::ErrorKind::AlreadyExists`] if there is something at `path`, which is left as it is.
pub fn write_new(path: &Path, content: &[u8]) -> io::Result<()> {
    create_dir_all(&directory_of(path))?;
    // Under another name until it is complete, so that nobody reads a part of it.
    let complete = written_beside(path, content)?;
    let made = fs::hard_link(&complete, path);
    match made {
        Err(e) if e.kind() != io::ErrorKind::AlreadyExists => {
            // Not every file system has links.
            create_new(path).and_then(|mut file| file.write_all(content))
        }
        made => made,
    }
}

/// Puts a file with this content at `path`, in the place of one that is there. Whoever reads it finds
/// either the old content or the new.
pub fn replace(path: &Path, content: &[u8]) -> io::Result<()> {
    create_dir_all(&directory_of(path))?;
    let complete = written_beside(path, content)?;
    for _ in 1..ATTEMPTS {
        match fs::rename(&complete, path) {
            // On Windows nobody can replace a file that is open, unless whoever has opened it allows that. Virus
            // scanners look at each new file for a moment.
            Err(e) if is_in_use(&e, path) => std::thread::sleep(PAUSE),
            renamed => return renamed,
        }
    }
    fs::rename(&complete, path)
}

/// Whether this may be why the file at `path` cannot be replaced. It may be impossible even to look at it.
fn is_in_use(error: &io::Error, path: &Path) -> bool {
    cfg!(windows) && error.kind() == io::ErrorKind::PermissionDenied && !path.is_dir()
}

/// A new file with this content in the directory of `path`, which is deleted once it is not needed any
/// more, unless it has another name by then.
fn written_beside(path: &Path, content: &[u8]) -> io::Result<TempPath> {
    let directory = directory_of(path);
    let name = path.file_name().ok_or(io::ErrorKind::InvalidInput)?;
    let mut prefix = std::ffi::OsString::from(".");
    prefix.push(name);
    let mut builder = tempfile::Builder::new();
    let builder = builder.prefix(&prefix).suffix(".tmp");
    let made = builder.make_in(&directory, create_new)?;
    let (mut file, path) = made.into_parts();
    file.write_all(content)?;
    file.sync_all()?;
    Ok(path)
}

fn directory_of(path: &Path) -> PathBuf {
    match path.parent() {
        Some(directory) if !directory.as_os_str().is_empty() => directory.to_owned(),
        _ => Component::CurDir.as_os_str().into(),
    }
}

#[cfg(unix)]
fn create_dir(directory: &Path) -> io::Result<()> {
    use std::os::unix::fs::DirBuilderExt;
    fs::DirBuilder::new().mode(0o700).create(directory)
}

#[cfg(windows)]
fn create_dir(directory: &Path) -> io::Result<()> {
    windows::create_dir(directory)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn names(directory: &Path) -> Vec<String> {
        let entries = fs::read_dir(directory).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    }

    /// Who has access to this, as the system's own tool says it.
    #[cfg(windows)]
    fn access(path: &Path) -> Vec<String> {
        let out = std::process::Command::new("icacls").arg(path).output();
        let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
        let shown = path.to_str().unwrap();
        let lines = out.lines().take_while(|line| !line.trim().is_empty());
        let mut rules: Vec<_> = lines
            .map(|line| line.trim_start_matches(shown).trim().to_owned())
            .collect();
        rules.sort();
        rules
    }

    #[cfg(windows)]
    fn assert_private(path: &Path) {
        let rules = access(path);
        let who: Vec<_> = rules
            .iter()
            .map(|rule| rule.split_once(":(").unwrap_or((rule, "")).0)
            .collect();
        assert_eq!(who.len(), 3, "{rules:?}");
        let me = std::process::Command::new("whoami").output().unwrap();
        let me = String::from_utf8_lossy(&me.stdout).trim().to_lowercase();
        assert!(who.iter().any(|w| w.to_lowercase() == me), "{me}: {who:?}");
        assert!(!rules.iter().any(|rule| rule.contains("(I)")), "{rules:?}");
        assert_closed(path);
    }

    /// Checks that nobody has access who should not: everybody, all users, those who are logged in.
    #[cfg(windows)]
    fn assert_closed(path: &Path) {
        for group in ["*S-1-1-0", "*S-1-5-32-545", "*S-1-5-11"] {
            let mut command = std::process::Command::new("icacls");
            let out = command.arg(path).args(["/findsid", group]).output();
            let out = String::from_utf8_lossy(&out.unwrap().stdout).into_owned();
            assert!(!out.contains(path.to_str().unwrap()), "{group}: {out}");
        }
    }

    #[cfg(unix)]
    fn assert_private(path: &Path) {
        use std::os::unix::fs::PermissionsExt;
        let found = fs::metadata(path).unwrap();
        let expected = if found.is_dir() { 0o700 } else { 0o600 };
        let mode = found.permissions().mode() & 0o777;
        assert_eq!(mode, expected, "{path:?}: {mode:o}");
    }

    #[test]
    fn files_and_directories_are_private_from_the_start() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("a/b/key");
        write_new(&file, b"secret").unwrap();
        for path in [
            &directory.path().join("a"),
            &directory.path().join("a/b"),
            &file,
        ] {
            assert_private(path);
        }
        replace(&file, b"another").unwrap();
        assert_private(&file);
        // Others find the directory open to them, but not what is put there.
        let open = directory.path().join("open");
        fs::create_dir(&open).unwrap();
        #[cfg(windows)]
        {
            let grant = ["/grant", "*S-1-5-32-545:(OI)(CI)R"]; // all users
            let out = std::process::Command::new("icacls")
                .arg(&open)
                .args(grant)
                .output();
            assert!(out.unwrap().status.success());
        }
        let file = open.join("new");
        drop(create_new(&file).unwrap());
        assert_private(&file);
        // What other programs put in a private directory is private, too. (On Unix it is enough that
        // nobody gets into the directory.)
        #[cfg(windows)]
        {
            let inside = directory.path().join("a/b/by-others");
            fs::write(&inside, "x").unwrap();
            let rules = access(&inside);
            let inherited = rules.iter().all(|rule| rule.contains("(I)"));
            assert!(rules.len() == 3 && inherited, "{rules:?}");
            assert_closed(&inside);
        }
        // The user does have access.
        fs::write(&file, "changed").unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"changed");
        fs::remove_file(&file).unwrap();
    }

    #[test]
    fn what_exists_is_never_overwritten_by_a_new_file() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("key");
        write_new(&file, b"first").unwrap();
        let refused = write_new(&file, b"second").unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        let refused = create_new(&file).unwrap_err();
        assert_eq!(refused.kind(), io::ErrorKind::AlreadyExists);
        assert_eq!(fs::read(&file).unwrap(), b"first");
        assert_eq!(names(directory.path()), ["key"]);
    }

    #[test]
    fn replacing_a_file_leaves_nothing_else_behind() {
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("logins");
        for content in [&b"first"[..], b"second, and longer", b"3"] {
            replace(&file, content).unwrap();
            assert_eq!(fs::read(&file).unwrap(), content);
            assert_eq!(names(directory.path()), ["logins"]);
        }
        // There is a directory where the file should go.
        replace(directory.path(), b"x").unwrap_err();
        assert_eq!(names(directory.path()), ["logins"]);
    }

    /// As virus scanners do with each new file.
    #[cfg(windows)]
    #[test]
    fn a_file_that_somebody_looks_at_for_a_moment_is_replaced() {
        use std::os::windows::fs::OpenOptionsExt;
        let directory = tempfile::tempdir().unwrap();
        let file = directory.path().join("logins");
        replace(&file, b"first").unwrap();
        let only_to_read = 1;
        let open = || {
            File::options()
                .read(true)
                .share_mode(only_to_read)
                .open(&file)
        };
        let opened = open().unwrap();
        let refused = fs::rename(written_beside(&file, b"x").unwrap(), &file);
        assert_eq!(refused.unwrap_err().kind(), io::ErrorKind::PermissionDenied);
        let looking = std::thread::spawn(move || {
            std::thread::sleep(5 * PAUSE);
            drop(opened);
        });
        replace(&file, b"second").unwrap();
        looking.join().unwrap();
        assert_eq!(fs::read(&file).unwrap(), b"second");

        // But there is an end to that.
        let _open = open().unwrap();
        replace(&file, b"third").unwrap_err();
        assert_eq!(fs::read(&file).unwrap(), b"second");
        assert_eq!(names(directory.path()), ["logins"]);
    }

    #[test]
    fn a_directory_that_exists_is_left_as_it_is() {
        let directory = tempfile::tempdir().unwrap();
        let inner = directory.path().join("a/b");
        create_dir_all(&inner).unwrap();
        fs::write(inner.join("file"), "x").unwrap();
        create_dir_all(&inner).unwrap();
        create_dir_all(&inner.join(".")).unwrap();
        assert_eq!(names(&inner), ["file"]);
        let file = inner.join("file");
        create_dir_all(&file).unwrap_err();
        create_dir_all(&file.join("below")).unwrap_err();
        assert_eq!(directory_of(Path::new("file")), Path::new("."));
    }
}
