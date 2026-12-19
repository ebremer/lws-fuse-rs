//! A real mount of the mock LWS server, used through the operating system.

#![cfg(windows)]

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Seek, SeekFrom};
use std::os::windows::process::CommandExt;
use std::path::PathBuf;
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant, UNIX_EPOCH};

use lws_mock::{MockServer, ROOT};
use tempfile::TempDir;
use windows_sys::Win32::System::Console::{CTRL_BREAK_EVENT, GenerateConsoleCtrlEvent};

const CREATE_NEW_PROCESS_GROUP: u32 = 0x200;
const PATIENCE: Duration = Duration::from_secs(30);

/// A running `lws-fuse mount`, ended with the test.
struct Mounted {
    process: Child,
    /// The mount point.
    at: PathBuf,
    _directory: TempDir,
}

impl Mounted {
    fn new(url: &str, options: &[&OsStr]) -> Self {
        let directory = tempfile::tempdir().unwrap();
        let at = directory.path().join("mnt");
        let mut process = Command::new(env!("CARGO_BIN_EXE_lws-fuse"))
            .args(["mount", url])
            .arg(&at)
            .args(options)
            .env_remove("LWS_TOKEN")
            .env_remove("RUST_LOG")
            .stderr(Stdio::piped())
            .creation_flags(CREATE_NEW_PROCESS_GROUP)
            .spawn()
            .unwrap();
        let started = Instant::now();
        while !at.exists() {
            let ended = process.try_wait().unwrap();
            assert!(ended.is_none(), "{}", log(&mut process));
            assert!(started.elapsed() < PATIENCE, "not mounted in {PATIENCE:?}");
            std::thread::sleep(Duration::from_millis(20));
        }
        Self {
            process,
            at,
            _directory: directory,
        }
    }

    fn path(&self, name: &str) -> PathBuf {
        self.at.join(name)
    }
}

impl Drop for Mounted {
    fn drop(&mut self) {
        let _ = self.process.kill(); // which unmounts it too
        let _ = self.process.wait();
    }
}

fn log(process: &mut Child) -> String {
    let mut log = String::new();
    let stderr = process.stderr.as_mut().unwrap();
    stderr.read_to_string(&mut log).unwrap();
    log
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

    let refused = [
        std::fs::write(mounted.path("hello.txt"), "changed"),
        std::fs::write(mounted.path("new.txt"), "new"),
        std::fs::remove_file(mounted.path("hello.txt")),
        std::fs::rename(mounted.path("hello.txt"), mounted.path("b.txt")),
        std::fs::create_dir(mounted.path("new")),
        std::fs::remove_dir(mounted.path("docs")),
    ];
    for refused in refused {
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::PermissionDenied);
    }
    let changes = |r: &String| !r.starts_with("GET ") && !r.starts_with("HEAD ");
    assert!(!server.requests().iter().any(changes));
    assert_eq!(read("hello.txt").unwrap(), "Hello");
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
    // SAFETY: the call takes no pointers. The process is in a group of its own, so that the test is
    // not stopped as well.
    let sent = unsafe { GenerateConsoleCtrlEvent(CTRL_BREAK_EVENT, mounted.process.id()) };
    assert_ne!(sent, 0, "{}", std::io::Error::last_os_error());
    let started = Instant::now();
    let status = loop {
        if let Some(status) = mounted.process.try_wait().unwrap() {
            break status;
        }
        assert!(started.elapsed() < PATIENCE, "still running");
        std::thread::sleep(Duration::from_millis(20));
    };
    let log = log(&mut mounted.process);
    assert!(status.success(), "{status}: {log}");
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
