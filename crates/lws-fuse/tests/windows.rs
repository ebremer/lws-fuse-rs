//! A real mount on Windows, as Windows and its programs use it.

#![cfg(windows)]

mod common;

use std::cell::RefCell;
use std::fs::{File, OpenOptions};
use std::io::{ErrorKind, Seek, SeekFrom, Write};
use std::os::windows::fs::OpenOptionsExt;
use std::os::windows::io::AsRawHandle;
use std::process::Command;
use std::ptr::null;
use std::time::{Duration, Instant, UNIX_EPOCH};

use common::{Mounted, PATIENCE, pattern};
use lws_mock::{MockServer, ROOT};
use windows_sys::Win32::Foundation::CloseHandle;
use windows_sys::Win32::Storage::FileSystem::{
    FILE_ALLOCATION_INFO, FileAllocationInfo, SetFileInformationByHandle,
};
use windows_sys::Win32::System::Memory::{
    CreateFileMappingW, FILE_MAP_WRITE, FlushViewOfFile, MEMORY_MAPPED_VIEW_ADDRESS, MapViewOfFile,
    PAGE_READWRITE, UnmapViewOfFile,
};

const FILE_FLAG_BACKUP_SEMANTICS: u32 = 0x0200_0000;
const FILE_FLAG_DELETE_ON_CLOSE: u32 = 0x0400_0000;
const DELETE: u32 = 0x0001_0000;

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

/// A file that is mapped into memory, as far as it goes.
struct Mapped {
    memory: MEMORY_MAPPED_VIEW_ADDRESS,
    size: usize,
}

impl Mapped {
    fn new(file: &File) -> Self {
        let size = file.metadata().unwrap().len() as usize;
        // SAFETY: the handles are open, and the pointers that are null can be.
        let memory = unsafe {
            let file = file.as_raw_handle();
            let mapping = CreateFileMappingW(file, null(), PAGE_READWRITE, 0, 0, null());
            assert!(!mapping.is_null(), "{}", std::io::Error::last_os_error());
            let memory = MapViewOfFile(mapping, FILE_MAP_WRITE, 0, 0, size);
            assert!(
                !memory.Value.is_null(),
                "{}",
                std::io::Error::last_os_error()
            );
            CloseHandle(mapping);
            memory
        };
        Self { memory, size }
    }

    /// Changes it there, and has Windows write that to the file.
    fn change(&self, at: usize, data: &str) {
        assert!(at + data.len() <= self.size);
        // SAFETY: this is within what is mapped, and nobody else uses it.
        let flushed = unsafe {
            let place = self.memory.Value.cast::<u8>().add(at);
            place.copy_from(data.as_ptr(), data.len());
            FlushViewOfFile(place.cast(), data.len())
        };
        assert_ne!(flushed, 0, "{}", std::io::Error::last_os_error());
    }
}

impl Drop for Mapped {
    fn drop(&mut self) {
        // SAFETY: it is mapped, and not used any more.
        unsafe { UnmapViewOfFile(self.memory) };
    }
}

/// Windows writes what is changed in memory through the handle with which the file was first mapped. That can be
/// closed since, and others can have changed the file: here, or on another computer.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_changed_in_memory_goes_to_the_newest_version() {
    const SIZE: usize = 60_000;
    const URL: &str = "/alice/f.bin";
    let server = MockServer::start().await;
    let content = RefCell::new(vec![b'.'; SIZE]);
    server.put_file(URL, content.borrow().clone());
    let mounted = Mounted::new(&server.root(), &[]);
    let open = || {
        let mut options = OpenOptions::new();
        let opened = options.read(true).write(true).open(mounted.path("f.bin"));
        opened.unwrap()
    };
    let expect = |at: usize, data: &str| {
        content.borrow_mut()[at..at + data.len()].copy_from_slice(data.as_bytes());
    };
    let arrives = async |what: &str| {
        let started = Instant::now();
        while server.content(URL).unwrap() != *content.borrow() {
            assert!(started.elapsed() < PATIENCE, "{what}");
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let write = |at: usize, data: &str| {
        let mut file = open();
        std::io::copy(&mut file, &mut std::io::sink()).unwrap();
        file.seek(SeekFrom::Start(at as u64)).unwrap();
        file.write_all(data.as_bytes()).unwrap();
        expect(at, data);
    };
    let change_in_memory = |at: usize, data: &str| {
        let file = open();
        Mapped::new(&file).change(at, data);
        expect(at, data);
    };

    for (at, what) in [(1_000, "first"), (2_000, "second")] {
        write(at, "written");
        arrives(&format!("what was written {what}")).await;
        change_in_memory(at + 20_000, "mapped");
        arrives(&format!("what was changed in memory {what}")).await;
    }

    // Another computer changes it next to what is changed here then.
    expect(30_000, "theirs");
    server.put_file(URL, content.borrow().clone());
    change_in_memory(30_010, "ours");
    arrives("both").await;

    // It stays in memory after it has been closed.
    let file = open();
    let memory = Mapped::new(&file);
    drop(file);
    memory.change(40_000, "late");
    expect(40_000, "late");
    arrives("what was changed after it had been closed").await;
    write(3_000, "written");
    arrives("what was written meanwhile").await;
    memory.change(50_000, "later");
    expect(50_000, "later");
    arrives("what was changed after that").await;
    drop(memory);
    assert!(mounted.saved().is_empty(), "there was no conflict");
}

/// Windows reads the rest of each page that is changed.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_can_be_changed_in_memory() {
    let server = MockServer::start().await;
    server.set(|s| s.patch_window = Some(8 << 20));
    let mut content = pattern(20_000_000);
    server.add_file("/alice/large.bin", ROOT, content.clone(), "image/tiff");
    let mounted = Mounted::new(&server.root(), &[]);
    let mut options = OpenOptions::new();
    let opened = options.read(true).write(true);
    let file = opened.open(mounted.path("large.bin")).unwrap();
    let memory = Mapped::new(&file);
    for at in [10, 9_999_999, 19_999_990] {
        memory.change(at, "changed");
        content[at..at + 7].copy_from_slice(b"changed");
    }
    drop(memory);
    drop(file);
    let started = Instant::now();
    while server.content("/alice/large.bin").unwrap() != content {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(server.count_method("PUT"), 0);
    assert!(server.sent() < 10_000_000, "{}", server.sent());
    assert!(mounted.saved().is_empty());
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

/// A temporary file is never uploaded.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_can_be_deleted_by_closing_it() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("temporary");
    let mut temporary = OpenOptions::new()
        .access_mode(0x4000_0000 | DELETE) // GENERIC_WRITE
        .create_new(true)
        .write(true)
        .custom_flags(FILE_FLAG_DELETE_ON_CLOSE)
        .open(&path)
        .unwrap();
    temporary.write_all(b"x").unwrap();
    drop(temporary);
    assert!(!path.exists());
    assert!(!server.requests().iter().any(|r| r.starts_with("POST")));
}

#[tokio::test(flavor = "multi_thread")]
async fn windows_programs_rename_files() {
    let server = MockServer::start().await;
    server.put_file("/alice/old.txt", "content");
    server.put_file("/alice/other.txt", "other");
    server.put_file("/alice/d/sub/x.txt", "x");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = powershell(
        &mounted,
        "Rename-Item $at/old.txt new.txt; \
         try { Rename-Item $at/new.txt other.txt } catch { 'refused' }; \
         cmd /c \"ren $at\\d e\"; cmd /c \"move $at\\new.txt $at\\e\\\" | Out-Null; \
         Move-Item $at/e $at/f; Move-Item -Force $at/other.txt $at/f/new.txt; \
         Rename-Item $at/f/new.txt NEW.TXT; \
         (Get-ChildItem -Recurse -Name $at | Sort-Object) -join ' '",
    );
    let (refused, names) = shown.split_once("\r\n").unwrap();
    assert_eq!(refused, "refused");
    assert_eq!(names, r"f f\NEW.TXT f\sub f\sub\x.txt");
    assert_eq!(server.text("/alice/f/NEW.TXT").as_deref(), Some("other"));
}

/// Office and .NET save a file in this way, which also keeps what it was before.
#[tokio::test(flavor = "multi_thread")]
async fn a_file_is_replaced_as_a_whole() {
    let server = MockServer::start().await;
    server.add_file("/alice/doc", "/alice/", "v1", "text/turtle");
    let mounted = Mounted::new(&server.root(), &[]);
    powershell(
        &mounted,
        "[IO.File]::WriteAllText(\"$at\\doc.tmp\", 'v2'); \
         [IO.File]::Replace(\"$at\\doc.tmp\", \"$at\\doc\", \"$at\\doc.bak\")",
    );
    assert_eq!(server.text("/alice/doc").as_deref(), Some("v2"));
    assert_eq!(server.text("/alice/doc.bak").as_deref(), Some("v1"));
    assert!(!server.exists("/alice/doc.tmp"));
}

/// Windows does nothing else on the drive until it has an answer.
#[tokio::test(flavor = "multi_thread")]
async fn a_rename_that_takes_long_does_not_hold_up_the_drive() {
    let server = MockServer::start().await;
    for i in 0..40 {
        server.put_file(&format!("/alice/photos/p{i}.jpg"), "a photo");
    }
    server.put_file("/alice/other.txt", "other");
    let mut mounted = Mounted::new(&server.root(), &[]);
    let path = |name: &str| mounted.path(name);
    assert_eq!(std::fs::read_dir(path("photos")).unwrap().count(), 40);
    let names = || {
        let names = std::fs::read_dir(&mounted.at).unwrap();
        let names = names.map(|e| e.unwrap().file_name().into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    };
    server.set(|s| s.delay = Duration::from_millis(250));
    let renaming = Instant::now();
    std::fs::rename(path("photos"), path("Holidays")).unwrap();
    let answered = renaming.elapsed();
    assert!(answered < Duration::from_millis(1900), "{answered:?}");
    assert!(server.exists("/alice/photos/"), "it is too quick");

    // It looks renamed, and everything else goes on. Each of these takes the server a few answers.
    let working = Instant::now();
    assert_eq!(names(), ["Holidays", "other.txt"]);
    let photo = std::fs::read_to_string(path("Holidays/p7.jpg")).unwrap();
    assert_eq!(photo, "a photo");
    assert_eq!(std::fs::read_to_string(path("other.txt")).unwrap(), "other");
    std::fs::write(path("new.txt"), "new").unwrap();
    std::fs::write(path("Holidays/note.txt"), "a note").unwrap();
    let worked = working.elapsed();
    assert!(server.exists("/alice/photos/"), "not after {worked:?}");
    let refused = std::fs::metadata(path("photos"));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::NotFound);

    server.set(|s| s.delay = Duration::ZERO);
    let started = Instant::now();
    while server.exists("/alice/photos/") || !server.exists("/alice/Holidays/note.txt") {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let note = server.text("/alice/Holidays/note.txt");
    assert_eq!(note.as_deref(), Some("a note"));
    assert_eq!(names(), ["Holidays", "new.txt", "other.txt"]);
    let photos = std::fs::read_dir(path("Holidays")).unwrap();
    assert_eq!(photos.count(), 41);
    let log = mounted.stop();
    assert!(log.contains("/photos is being copied"), "{log}");
}

/// Explorer, for one, has the directories open that it shows.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_can_be_renamed_while_it_is_open() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/sub/x.txt", "x");
    let mounted = Mounted::new(&server.root(), &[]);
    let open = |p: &str| {
        let mut options = OpenOptions::new();
        options.read(true).custom_flags(FILE_FLAG_BACKUP_SEMANTICS);
        options.open(mounted.path(p)).unwrap()
    };
    let directory = open("d");
    std::fs::rename(mounted.path("d"), mounted.path("e")).unwrap();
    assert!(
        directory.metadata().unwrap().is_dir(),
        "found by its new path"
    );
    let others = open("e/sub");
    drop(directory);
    // Not while something in it is open: so it is on any drive.
    let refused = std::fs::rename(mounted.path("e"), mounted.path("f"));
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::PermissionDenied);
    assert!(others.metadata().unwrap().is_dir());
    drop(others);
    std::fs::rename(mounted.path("e"), mounted.path("f")).unwrap();
    assert_eq!(server.text("/alice/f/sub/x.txt").as_deref(), Some("x"));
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
