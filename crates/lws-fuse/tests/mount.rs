//! A real mount of the mock LWS server, used through the operating system.

#![cfg(windows)]

use std::ffi::OsStr;
use std::fs::OpenOptions;
use std::io::{BufRead, BufReader, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::sync::{Arc, Mutex};
use std::thread::JoinHandle;
use std::time::{Duration, Instant, UNIX_EPOCH};

use lws_mock::{Failure, MockServer, ROOT};
use tempfile::TempDir;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
};
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const DELETE: u32 = 0x0001_0000;
const PATIENCE: Duration = Duration::from_secs(30);

/// A running `lws-fuse mount`, ended with the test.
struct Mounted {
    process: Child,
    /// What it has logged so far.
    log: Arc<Mutex<String>>,
    /// Reads the log until the process ends.
    logging: Option<JoinHandle<()>>,
    /// The mount point.
    at: PathBuf,
    /// It is in this directory, as are the home and the temporary directory of the process.
    directory: TempDir,
}

impl Mounted {
    fn new(url: &str, options: &[&OsStr]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let at = directory.path().join("mnt");
        std::fs::create_dir(directory.path().join("temp")).unwrap();
        let mut process = Command::new(env!("CARGO_BIN_EXE_lws-fuse"))
            .args(["mount", url])
            .arg(&at)
            .args(options)
            .env("USERPROFILE", directory.path().join("home"))
            .env("TMP", directory.path().join("temp"))
            .env_remove("LWS_TOKEN")
            .env_remove("RUST_LOG")
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .unwrap();
        let stderr = BufReader::new(process.stderr.take().unwrap());
        let log = Arc::new(Mutex::new(String::new()));
        let shared = log.clone();
        let logging = std::thread::spawn(move || {
            for line in stderr.lines().map_while(Result::ok) {
                *shared.lock().unwrap() += &(line + "\n");
            }
        });
        let mut mounted = Self {
            process,
            log,
            logging: Some(logging),
            at,
            directory,
        };
        // The directory alone proves nothing: it is there a moment before the files are.
        let started = Instant::now();
        while !mounted.log.lock().unwrap().contains("Mounted ") {
            let ended = mounted.process.try_wait().unwrap();
            assert!(ended.is_none(), "not mounted");
            assert!(started.elapsed() < PATIENCE, "not mounted in {PATIENCE:?}");
            std::thread::sleep(Duration::from_millis(5));
        }
        mounted
    }

    /// All that the process has logged, once it has ended.
    fn whole_log(&mut self) -> String {
        if let Some(logging) = self.logging.take() {
            logging.join().unwrap();
        }
        self.log.lock().unwrap().clone()
    }

    fn path(&self, name: &str) -> PathBuf {
        self.at.join(name)
    }

    /// The content of the files in the recovery directory.
    fn saved(&self) -> Vec<String> {
        let recovery = self.directory.path().join("home/.lws/recovery");
        let saved = std::fs::read_dir(recovery).into_iter().flatten();
        let saved = saved.map(|f| std::fs::read_to_string(f.unwrap().path()).unwrap());
        saved.collect()
    }

    /// Presses Ctrl-Break in the console of the process.
    fn ctrl_break(&self) {
        // SAFETY: the call takes no pointers. The process is in a group of its own, so that the test
        // is not stopped as well.
        let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, self.process.id()) };
        assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    }

    /// Has the process unmount and end, and returns what it logged.
    fn stop(&mut self) -> String {
        self.ctrl_break();
        let (succeeded, log) = self.end();
        assert!(succeeded, "{log}");
        log
    }

    /// Waits for the process to end, and returns whether it succeeded, and what it logged.
    fn end(&mut self) -> (bool, String) {
        let started = Instant::now();
        let status = loop {
            if let Some(status) = self.process.try_wait().unwrap() {
                break status;
            }
            assert!(started.elapsed() < PATIENCE, "still running");
            std::thread::sleep(Duration::from_millis(20));
        };
        let temporary = std::fs::read_dir(self.directory.path().join("temp"));
        assert_eq!(temporary.unwrap().count(), 0, "local copies are left");
        (status.success(), self.whole_log())
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let ended = self.process.try_wait();
        let _ = self.process.kill(); // which unmounts it too
        let _ = self.process.wait();
        if std::thread::panicking() {
            let log = self.whole_log();
            eprintln!("lws-fuse had ended before the test: {ended:?}. It logged:\n{log}");
        }
    }
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 31 % 251) as u8).collect()
}

#[tokio::test(flavor = "multi_thread")]
async fn a_storage_is_browsed_like_a_folder() {
    let server = MockServer::start().await;
    server.put_file("/alice/hello.txt", "Hello");
    server.put_file("/alice/empty.txt", "");
    server.put_file("/alice/docs/a%3Ab%20%C3%A9.txt", "A colon");
    server.put_file(&format!("/alice/docs/{}", "x".repeat(256)), "too long");
    for i in 0..300 {
        // More than fit into one answer to Windows.
        server.put_file(
            &format!("/alice/many/file-with-a-rather-long-name-{i:03}.txt"),
            "x",
        );
    }
    let mounted = Mounted::new(&server.description(), &[]);

    let names = |name: &str| {
        let entries = std::fs::read_dir(mounted.path(name)).unwrap();
        let mut names: Vec<_> = entries
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        names.sort();
        names
    };
    assert_eq!(names(""), ["docs", "empty.txt", "hello.txt", "many"]);
    assert_eq!(
        names("docs"),
        ["a\u{f03a}b é.txt"],
        "as Windows can show it"
    );
    assert_eq!(names("many").len(), 300);
    assert_eq!(names("many")[299], "file-with-a-rather-long-name-299.txt");

    let hello = std::fs::metadata(mounted.path("hello.txt")).unwrap();
    assert!(hello.is_file());
    assert_eq!(hello.len(), 5);
    let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
    assert_eq!(hello.modified().unwrap(), new_year);
    assert!(std::fs::metadata(mounted.path("docs")).unwrap().is_dir());

    let read = |name: &str| std::fs::read_to_string(mounted.path(name));
    assert_eq!(read("hello.txt").unwrap(), "Hello");
    assert_eq!(read("empty.txt").unwrap(), "");
    assert_eq!(read("docs\\a\u{f03a}b é.txt").unwrap(), "A colon");
    for missing in ["nope.txt", "HELLO.TXT", "docs\\nope\\deeper"] {
        assert_eq!(
            read(missing).unwrap_err().kind(),
            ErrorKind::NotFound,
            "{missing}"
        );
    }
    let local = mounted.at.with_file_name("copy.txt");
    assert_eq!(std::fs::copy(mounted.path("hello.txt"), &local).unwrap(), 5);
    let changes = |r: &String| !r.starts_with("GET ") && !r.starts_with("HEAD ");
    assert!(!server.requests().iter().any(changes));
}

/// Runs a PowerShell script, which finds the mount point in `$at`.
fn powershell(mounted: &Mounted, script: &str) -> String {
    let script = format!("$ErrorActionPreference = 'Stop'; $at = $env:AT; {script}");
    let out = Command::new("powershell")
        .args(["-NoProfile", "-Command", &script])
        .env("AT", &mounted.at)
        .output()
        .unwrap();
    assert!(out.status.success(), "{out:?}");
    String::from_utf8_lossy(&out.stdout).trim().to_owned()
}

/// Each way to save a file is one upload.
#[tokio::test(flavor = "multi_thread")]
async fn files_are_saved_with_one_upload_each() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let file = mounted.path("notes.md");
    let url = "/alice/notes.md";
    let mut uploads = 0;
    let mut saved = |content: &str| {
        uploads += 1;
        assert_eq!(server.text(url).as_deref(), Some(content));
        assert_eq!(server.uploads(url), uploads, "{content}");
        assert_eq!(std::fs::read_to_string(&file).unwrap(), content);
        let size = std::fs::metadata(&file).unwrap().len();
        assert_eq!(size, content.len() as u64);
    };
    let open = |options: &mut OpenOptions| options.open(&file).unwrap();

    std::fs::write(&file, "created").unwrap();
    saved("created");
    assert_eq!(server.media_type(url).as_deref(), Some("text/markdown"));
    std::fs::write(&file, "replaced").unwrap();
    saved("replaced");

    let mut appending = open(OpenOptions::new().append(true));
    appending.write_all(b", and").unwrap();
    appending.write_all(b" more").unwrap();
    drop(appending);
    saved("replaced, and more");

    let mut changing = open(OpenOptions::new().read(true).write(true));
    changing.seek(SeekFrom::Start(10)).unwrap();
    changing.write_all(b"AND").unwrap();
    let mut rest = String::new();
    changing.read_to_string(&mut rest).unwrap();
    assert_eq!(rest, " more");
    drop(changing);
    saved("replaced, AND more");

    let cutting = open(OpenOptions::new().write(true));
    cutting.set_len(8).unwrap();
    cutting.set_len(10).unwrap();
    drop(cutting);
    saved("replaced\0\0");

    // Cleared and closed, and then opened again to be written: as VS Code does it.
    drop(open(OpenOptions::new().write(true).truncate(true)));
    let mut writing = open(OpenOptions::new().read(true).write(true));
    writing.write_all(b"edited").unwrap();
    writing.sync_data().unwrap();
    drop(writing);
    saved("edited");

    let local = mounted.at.with_file_name("local.md");
    let long = "A longer text. ".repeat(100_000);
    std::fs::write(&local, &long).unwrap();
    std::fs::copy(&local, &file).unwrap();
    saved(&long);
    assert!(mounted.saved().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_programs_save_files_with_one_upload_each() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    powershell(
        &mounted,
        "Set-Content $at/a.txt 'one'; Add-Content $at/a.txt 'two'; Set-Content $at/a.txt 'three'; \
         'redirected' | Out-File -Encoding ascii $at/b.txt; \
         cmd /c \"echo by cmd> $at\\c.txt\"; \
         cmd /c \"copy /y $at\\c.txt $at\\d.txt\" | Out-Null; \
         [IO.File]::WriteAllText(\"$at/e.txt\", \"a longer text`r`n\"); \
         [IO.File]::WriteAllText(\"$at/e.txt\", \"short`r`n\"); \
         New-Item -ItemType Directory $at/sub | Out-Null; \
         Copy-Item $at/a.txt $at/sub/",
    );
    for (name, content, uploads) in [
        ("a.txt", "three", 3),
        ("b.txt", "redirected", 1),
        ("c.txt", "by cmd", 1),
        ("d.txt", "by cmd", 1),
        ("e.txt", "short", 2),
        ("sub/a.txt", "three", 1),
    ] {
        let url = format!("/alice/{name}");
        let text = server.text(&url).unwrap_or_default();
        assert_eq!(text, format!("{content}\r\n"), "{name}");
        assert_eq!(server.uploads(&url), uploads, "{name}");
    }
}

/// The system writes such changes, and not the program.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_changed_in_memory_is_uploaded_when_the_file_is_closed() {
    let server = MockServer::start().await;
    server.put_file("/alice/mapped.txt", "in the file");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = powershell(
        &mounted,
        "$file = [IO.MemoryMappedFiles.MemoryMappedFile]::CreateFromFile(\"$at/mapped.txt\"); \
         $view = $file.CreateViewAccessor(0, 11); \
         $view.Write(0, [byte][char]'I'); $view.Write(7, [byte][char]'F'); \
         $view.Dispose(); $file.Dispose(); Get-Content $at/mapped.txt",
    );
    assert_eq!(shown, "In the File");
    let text = server.text("/alice/mapped.txt");
    assert_eq!(text.as_deref(), Some("In the File"), "without waiting");
    assert_eq!(server.uploads("/alice/mapped.txt"), 1);
}

/// Programs reserve space for a file before they write it, which does not make it longer.
#[tokio::test(flavor = "multi_thread")]
async fn space_can_be_reserved_and_dates_set_without_changing_a_file() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("a.txt");
    let mut file = OpenOptions::new().write(true).open(&path).unwrap();
    let reserve = |size: i64| {
        let info = FILE_ALLOCATION_INFO {
            AllocationSize: size,
        };
        // SAFETY: the handle is open, and the pointer is to a structure of the kind and size stated.
        let reserved = unsafe {
            SetFileInformationByHandle(
                file.as_raw_handle(),
                FileAllocationInfo,
                (&raw const info).cast(),
                size_of_val(&info) as u32,
            )
        };
        assert_ne!(reserved, 0, "{}", std::io::Error::last_os_error());
        file.metadata().unwrap().len()
    };
    let modified = file.metadata().unwrap().modified().unwrap();
    file.set_modified(UNIX_EPOCH + Duration::from_secs(1_000_000_000))
        .unwrap();
    assert_eq!(reserve(1 << 20), 7);
    assert_eq!(file.metadata().unwrap().modified().unwrap(), modified);
    assert_eq!(server.count_method("PUT"), 0);
    assert_eq!(reserve(0), 0, "what has no space left is cut off");
    file.write_all(b"new").unwrap();
    drop(file);
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
}

#[tokio::test(flavor = "multi_thread")]
async fn files_and_directories_are_created_and_deleted() {
    let server = MockServer::start().await;
    server.put_file("/alice/full/x.txt", "x");
    let mounted = Mounted::new(&server.root(), &[]);
    let path = |name: &str| mounted.path(name);
    let kind = |result: std::io::Result<()>| result.err().map(|e| e.kind());

    std::fs::create_dir_all(path("new/a\u{f03a}b")).unwrap();
    assert!(server.exists("/alice/new/a:b/"), "{:?}", server.created());
    std::fs::write(path("new/a\u{f03a}b/é.txt"), "x").unwrap();
    assert!(server.exists("/alice/new/a:b/%C3%A9.txt"));
    for exists in ["new", "full", "full/x.txt"] {
        let refused = std::fs::create_dir(path(exists));
        assert_eq!(kind(refused), Some(ErrorKind::AlreadyExists), "{exists}");
    }
    let refused = OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(path("full/x.txt"));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::AlreadyExists);

    let refused = std::fs::remove_dir(path("full"));
    assert_eq!(kind(refused), Some(ErrorKind::DirectoryNotEmpty));
    assert!(server.exists("/alice/full/x.txt"));
    std::fs::remove_file(path("full/x.txt")).unwrap();
    std::fs::remove_dir(path("full")).unwrap();
    std::fs::remove_dir_all(path("new")).unwrap();
    let missing = std::fs::remove_file(path("nope.txt"));
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    assert_eq!(std::fs::read_dir(&mounted.at).unwrap().count(), 0);
    for url in ["/alice/full/", "/alice/new/"] {
        assert!(!server.exists(url), "{url}");
    }

    // A temporary file that is never uploaded.
    let mut temporary = OpenOptions::new()
        .access_mode(0x4000_0000 | DELETE) // GENERIC_WRITE
        .create_new(true)
        .write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(path("temporary"))
        .unwrap();
    temporary.write_all(b"x").unwrap();
    drop(temporary);
    assert!(!path("temporary").exists());
    assert!(!server.created().iter().any(|url| url.contains("temp")));
}

/// Renaming comes with Phase 6. Until then, programs that can are to copy the file.
#[tokio::test(flavor = "multi_thread")]
async fn a_renamed_file_is_copied_by_programs_that_can() {
    let server = MockServer::start().await;
    server.put_file("/alice/old.txt", "content");
    let mounted = Mounted::new(&server.root(), &[]);
    let refused = std::fs::rename(mounted.path("old.txt"), mounted.path("new.txt"));
    let message = refused.as_ref().unwrap_err().to_string();
    assert_eq!(
        refused.unwrap_err().kind(),
        ErrorKind::CrossesDevices,
        "{message}"
    );
    powershell(
        &mounted,
        "[IO.File]::Move(\"$at\\old.txt\", \"$at\\new.txt\")",
    );
    assert_eq!(server.text("/alice/new.txt").as_deref(), Some("content"));
    assert!(!server.exists("/alice/old.txt"));
}

/// Windows has no way to tell a program that closing a file failed. So the changes are kept and saved.
#[tokio::test(flavor = "multi_thread")]
async fn what_the_server_refuses_is_not_lost() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "old");
    let mut mounted = Mounted::new(&server.root(), &[]);
    server.set(|s| s.write_status = Some(403));
    let file = mounted.path("doc.txt");
    std::fs::write(&file, "important").unwrap();
    assert_eq!(server.text("/alice/doc.txt").as_deref(), Some("old"));
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "important");
    assert_eq!(mounted.saved(), ["important"]);

    // A program that asks for it does learn of the failure.
    let mut asking = OpenOptions::new().append(true).open(&file).unwrap();
    asking.write_all(b" edits").unwrap();
    let refused = asking.sync_all().unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    drop(asking);
    assert_eq!(mounted.saved().len(), 2);

    server.set(|s| s.write_status = None);
    let log = mounted.stop();
    let text = server.text("/alice/doc.txt");
    assert_eq!(text.as_deref(), Some("important edits"), "{log}");
    assert!(mounted.saved().is_empty(), "{log}");
    assert!(log.contains("Cannot upload /doc.txt"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_server_does_not_delete_stays() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "old");
    let mut mounted = Mounted::new(&server.root(), &[]);
    server.set(|s| s.delete_status = Some(403));
    let file = mounted.path("doc.txt");
    let _ = std::fs::remove_file(&file); // Windows has no way to say that this failed
    assert_eq!(std::fs::read_to_string(&file).unwrap(), "old");
    let log = mounted.stop();
    assert!(log.contains("/doc.txt was to be deleted"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn unmounting_uploads_what_is_still_open() {
    let server = MockServer::start().await;
    let mut mounted = Mounted::new(&server.root(), &[]);
    let mut file = std::fs::File::create(mounted.path("open.txt")).unwrap();
    file.write_all(b"unsaved").unwrap();
    let log = mounted.stop();
    let text = server.text("/alice/open.txt");
    assert_eq!(text.as_deref(), Some("unsaved"), "{log}");
    assert!(mounted.saved().is_empty());
}

/// Whoever does not want to wait for the last uploads can press Ctrl-C again, and Windows does not
/// wait either when it is shut down. By then the changes have been saved.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_if_the_last_uploads_are_cut_short() {
    for closed in [false, true] {
        let server = MockServer::start().await;
        let mut mounted = Mounted::new(&server.root(), &[]);
        let mut file = std::fs::File::create(mounted.path("open.txt")).unwrap();
        file.write_all(b"unsaved").unwrap();
        server.fail_next(1, Failure::Stall); // for a minute
        // Kept until the end, unless it is closed, which waits for the upload.
        let (closing, _open) = if closed {
            (Some(std::thread::spawn(|| drop(file))), None)
        } else {
            (None, Some(file))
        };
        let uploading = async || {
            let started = Instant::now();
            while server.count("POST /alice/") == 0 {
                assert!(started.elapsed() < PATIENCE);
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        if closed {
            uploading().await; // as part of closing the file, for which unmounting waits
        }
        mounted.ctrl_break();
        uploading().await;
        let started = Instant::now();
        while mounted.saved() != ["unsaved"] {
            assert!(started.elapsed() < PATIENCE, "closed: {closed}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        mounted.ctrl_break();
        let (succeeded, log) = mounted.end();
        assert!(!succeeded);
        assert!(
            log.contains("Stopped before everything was uploaded"),
            "{log}"
        );
        assert_eq!(mounted.saved(), ["unsaved"]);
        if let Some(closing) = closing {
            closing.join().unwrap();
        }
    }
}

/// WinFsp passes no file then.
#[tokio::test(flavor = "multi_thread")]
async fn the_whole_drive_can_be_flushed() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let mut file = std::fs::File::create(mounted.path("open.txt")).unwrap();
    file.write_all(b"unsaved").unwrap();
    let root = OpenOptions::new()
        .write(true)
        .custom_flags(FILE_FLAG_BACKUP_SEMANTICS)
        .open(&mounted.at)
        .unwrap();
    root.sync_all().unwrap();
    assert_eq!(server.text("/alice/open.txt").as_deref(), Some("unsaved"));
    drop(file);
    assert_eq!(server.uploads("/alice/open.txt"), 1);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_private_storage_is_read_with_a_token() {
    let server = MockServer::start().await;
    server.put_file("/alice/secret.txt", "for me only");
    server.set(|s| s.required_token = Some("a-token".into()));
    let directory = tempfile::tempdir().unwrap();
    let token = directory.path().join("token");
    std::fs::write(&token, "a-token\n").unwrap();

    let options = ["--token-file".as_ref(), token.as_os_str()];
    let mounted = Mounted::new(&server.description(), &options);
    let read = std::fs::read_to_string(mounted.path("secret.txt"));
    assert_eq!(read.unwrap(), "for me only");
    let without = Mounted::new(&server.description(), &[]);
    let refused = std::fs::read_to_string(without.path("secret.txt"));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::PermissionDenied);
}

/// Others must not read the storage with this user's credentials, nor may it look as if they could.
#[tokio::test(flavor = "multi_thread")]
async fn only_this_user_the_system_and_administrators_have_access() {
    let server = MockServer::start().await;
    server.put_file("/alice/hello.txt", "Hello");
    let mounted = Mounted::new(&server.root(), &[]);
    let file = mounted.path("hello.txt");
    let out = Command::new("powershell")
        .args([
            "-NoProfile",
            "-Command",
            "(Get-Acl -LiteralPath $env:FILE).Sddl",
        ])
        .env("FILE", file)
        .output()
        .unwrap();
    let rules = String::from_utf8_lossy(&out.stdout).into_owned();
    let (owner, access) = rules.trim().split_once("D:").expect("access rules");
    let me = owner.strip_prefix("O:").and_then(|o| o.split_once("G:"));
    let me = me.expect("an owner").0;
    let mut who: Vec<_> = access
        .split(')')
        .filter_map(|rule| rule.rsplit_once(';').map(|(_, who)| who))
        .collect();
    who.sort();
    let mut expected = ["BA", "SY", me];
    expected.sort();
    assert_eq!(who, expected, "{rules}");
}

/// Programs that hash files read them in pieces of 4 KiB.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_is_read_with_few_requests() {
    let server = MockServer::start().await;
    let data = pattern(3_000_000);
    server.add_file(
        "/alice/big.bin",
        ROOT,
        data.clone(),
        "application/octet-stream",
    );
    let mounted = Mounted::new(&server.root(), &[]);

    let mut file = std::fs::File::open(mounted.path("big.bin")).unwrap();
    let mut read = Vec::new();
    let mut piece = [0; 4096];
    loop {
        let n = file.read(&mut piece).unwrap();
        if n == 0 {
            break;
        }
        read.extend_from_slice(&piece[..n]);
    }
    assert!(read == data);
    let requests = server.count("GET /alice/big.bin");
    assert!(requests <= 7, "{requests} requests"); // 7 is the Java client's figure

    file.seek(SeekFrom::Start(1_234_567)).unwrap();
    file.read_exact(&mut piece).unwrap();
    assert!(piece == data[1_234_567..][..4096]);
    assert!(std::fs::read(mounted.path("big.bin")).unwrap() == data);
}

/// The checks that Windows and its programs make all the time cost no request each.
#[tokio::test(flavor = "multi_thread")]
async fn looking_around_costs_few_requests() {
    let server = MockServer::start().await;
    for i in 0..20 {
        server.put_file(&format!("/alice/f{i}.txt"), "x");
    }
    let mounted = Mounted::new(&server.root(), &[]);
    let before = server.requests().len();
    for entry in std::fs::read_dir(&mounted.at).unwrap() {
        let entry = entry.unwrap();
        assert_eq!(entry.metadata().unwrap().len(), 1);
        assert!(std::fs::metadata(entry.path()).unwrap().is_file());
    }
    for probe in ["desktop.ini", "Thumbs.db", "f1.txt.swp"] {
        assert!(!mounted.path(probe).exists());
    }
    let requests = server.requests().split_off(before);
    assert!(requests.len() <= 4, "{requests:?}");
}

/// Where the listing leaves out the sizes, it would take a request for each file in the directory.
#[tokio::test(flavor = "multi_thread")]
async fn looking_for_one_name_does_not_look_at_the_others() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    for i in 0..20 {
        server.put_file(&format!("/alice/f{i}.txt"), "x");
    }
    let mounted = Mounted::new(&server.root(), &[]);
    let dir = |name: &str| {
        let path = mounted.path(name);
        let out = Command::new("cmd")
            .args(["/c", "dir", "/b"])
            .arg(path)
            .output();
        String::from_utf8_lossy(&out.unwrap().stdout)
            .trim()
            .to_owned()
    };
    assert_eq!(dir("f7.txt"), "f7.txt");
    assert_eq!(dir("nope.txt"), "");
    let requests = server.requests();
    let looked_at = requests.iter().filter(|r| r.starts_with("HEAD /alice/f"));
    assert_eq!(looked_at.count(), 1, "{requests:?}");
}

#[tokio::test(flavor = "multi_thread")]
async fn ctrl_break_unmounts() {
    let server = MockServer::start().await;
    server.put_file("/alice/hello.txt", "Hello");
    let mut mounted = Mounted::new(&server.root(), &[]);
    assert!(mounted.path("hello.txt").exists());
    let log = mounted.stop();
    assert!(
        log.contains("Mounted") && log.contains("Unmounting"),
        "{log}"
    );
    assert!(!mounted.at.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_mounted_is_explained() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let run = |url: &str, at: &std::path::Path| {
        let out = Command::new(env!("CARGO_BIN_EXE_lws-fuse"))
            .args(["mount", url])
            .arg(at)
            .env_remove("RUST_LOG")
            .output()
            .unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    let free = directory.path().join("free");
    let nothing = server.origin() + "/nothing";
    let log = run(&nothing, &free);
    assert!(log.contains(&nothing) && log.contains("404"), "{log}");
    let log = run(&server.root(), directory.path());
    assert!(log.contains("a directory that does not exist yet"), "{log}");
}
