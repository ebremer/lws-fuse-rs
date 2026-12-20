//! A real mount on Linux, as Linux and its programs use it.

#![cfg(target_os = "linux")]

mod common;

use std::ffi::OsStr;
use std::fs::{File, OpenOptions};
use std::io::{Error, ErrorKind, Read, Seek, SeekFrom, Write};
use std::os::fd::{AsRawFd, IntoRawFd};
use std::os::unix::ffi::OsStrExt;
use std::os::unix::fs::MetadataExt;
use std::process::Command;
use std::time::{Duration, Instant};

use common::{Mounted, PATIENCE, lws_fuse, pattern, requested};
use lws_mock::{Failure, MockServer, ROOT};

/// Runs a shell script in the mounted directory, and returns what it printed.
fn shell(mounted: &Mounted, script: &str) -> String {
    let out = Command::new("bash")
        .args(["-euc", script])
        .current_dir(&mounted.at)
        .output()
        .unwrap();
    assert!(out.status.success(), "{script}: {out:?}");
    String::from_utf8_lossy(&out.stdout).trim_end().to_owned()
}

/// Closes a file, and returns what the system says about it, which Rust does not.
fn close(file: File) -> std::io::Result<()> {
    // SAFETY: the descriptor is open, and nothing else will close it.
    match unsafe { libc::close(file.into_raw_fd()) } {
        0 => Ok(()),
        _ => Err(Error::last_os_error()),
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_commands_save_files_with_one_upload_each() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = shell(
        &mounted,
        "echo one > a.txt; echo two >> a.txt; echo three > a.txt
         (sleep 2.5; echo slow) > b.txt
         cp a.txt c.txt
         mkdir -p sub/deeper; cp -r sub sub2; tee sub/deeper/d.txt < a.txt > /dev/null
         truncate -s 3 c.txt
         printf 'X' | dd of=c.txt bs=1 seek=1 conv=notrunc status=none
         touch -d 2001-01-01 a.txt; chmod 600 a.txt
         cat a.txt c.txt",
    );
    assert_eq!(shown, "three\ntXr");
    for (name, content, uploads) in [
        ("a.txt", "three\n", 3),
        ("b.txt", "slow\n", 1),
        ("c.txt", "tXr", 3),
        ("sub/deeper/d.txt", "three\n", 1),
    ] {
        let url = format!("/alice/{name}");
        assert_eq!(server.text(&url).as_deref(), Some(content), "{name}");
        assert_eq!(server.uploads(&url), uploads, "{name}");
    }
    assert!(server.exists("/alice/sub2/deeper/"));
    shell(&mounted, "touch new; rm a.txt new; rm -r sub sub2; ls");
    assert_eq!(shell(&mounted, "ls"), "b.txt\nc.txt");
}

/// Some programs look at the date of a file they have saved, to notice when somebody else changes it.
#[tokio::test(flavor = "multi_thread")]
async fn a_saved_file_has_the_date_that_the_server_gives_it() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("a.txt");
    let mut file = File::create(&path).unwrap();
    file.write_all(b"x").unwrap();
    file.metadata().unwrap();
    close(file).unwrap();
    let saved = std::fs::metadata(&path).unwrap().modified().unwrap();
    tokio::time::sleep(Duration::from_millis(1200)).await; // longer than the kernel remembers
    let later = std::fs::metadata(&path).unwrap().modified().unwrap();
    assert_eq!(later, saved);
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_keeps_its_name_where_the_server_gives_it_another() {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    let mounted = Mounted::new(&server.root(), &[]);
    let mut file = File::create(mounted.path("x.txt")).unwrap();
    file.write_all(b"one").unwrap();
    file.sync_all().unwrap();
    file.write_all(b", two").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 8);
    close(file).unwrap();
    assert_eq!(shell(&mounted, "ls; cat x.txt"), "x.txt\none, two");
    assert_eq!(server.created()[0], "/alice/x.txt-srv");
}

/// Programs that check for it, such as editors, can tell the user.
#[tokio::test(flavor = "multi_thread")]
async fn closing_a_file_says_whether_it_was_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "old");
    let mounted = Mounted::new(&server.root(), &[]);
    let write = |content: &str| {
        let mut file = File::create(mounted.path("doc.txt")).unwrap();
        file.write_all(content.as_bytes()).unwrap();
        close(file)
    };
    write("fine").unwrap();
    server.set(|s| s.write_status = Some(403));
    let e = write("refused").unwrap_err();
    assert_eq!(e.kind(), ErrorKind::PermissionDenied);
    server.set(|s| s.write_status = Some(507));
    assert_eq!(
        write("too much").unwrap_err().kind(),
        ErrorKind::StorageFull
    );
}

#[tokio::test(flavor = "multi_thread")]
async fn what_the_server_does_not_delete_stays() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "old");
    let mounted = Mounted::new(&server.root(), &[]);
    server.set(|s| s.delete_status = Some(403));
    let refused = std::fs::remove_file(mounted.path("doc.txt")).unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    assert_eq!(
        std::fs::read_to_string(mounted.path("doc.txt")).unwrap(),
        "old"
    );
}

/// Programs delete temporary files as soon as they have opened them.
#[tokio::test(flavor = "multi_thread")]
async fn a_deleted_file_can_be_used_as_long_as_it_is_open() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("temporary");
    let open = || {
        let mut options = OpenOptions::new();
        options.read(true).write(true).create_new(true);
        options.open(&path).unwrap()
    };
    let mut first = open();
    first.write_all(b"first").unwrap();
    std::fs::remove_file(&path).unwrap();
    assert!(!path.exists());
    let mut second = open(); // with the same name
    second.write_all(b"the second").unwrap();

    first.write_all(b" and more").unwrap();
    first.seek(SeekFrom::Start(0)).unwrap();
    let mut content = String::new();
    first.read_to_string(&mut content).unwrap();
    assert_eq!(content, "first and more");
    let (a, b) = (first.metadata().unwrap(), second.metadata().unwrap());
    assert_eq!((a.len(), b.len()), (14, 10));
    assert_ne!(a.ino(), b.ino());
    first.set_len(5).unwrap();
    assert_eq!(first.metadata().unwrap().len(), 5);
    close(first).unwrap();
    assert!(server.created().is_empty(), "it was never uploaded");
    close(second).unwrap();
    assert_eq!(
        server.text("/alice/temporary").as_deref(),
        Some("the second")
    );
}

/// The kernel writes such changes back, and not the program.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_changed_in_memory_is_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/mapped.txt", "in the file");
    let mounted = Mounted::new(&server.root(), &[]);
    // What is written to this file goes to its end, but what is changed in memory stays in its place.
    let mut options = OpenOptions::new();
    let file = options.read(true).append(true);
    let file = file.open(mounted.path("mapped.txt")).unwrap();
    // SAFETY: the mapping is not larger than the file, and only used until it is unmapped, with the
    // size it was made with.
    unsafe {
        let shared = (libc::PROT_READ | libc::PROT_WRITE, libc::MAP_SHARED);
        let null = std::ptr::null_mut();
        let memory = libc::mmap(null, 11, shared.0, shared.1, file.as_raw_fd(), 0);
        assert_ne!(memory, libc::MAP_FAILED, "{}", Error::last_os_error());
        let bytes = memory.cast::<u8>();
        bytes.write(b'I');
        close(file).unwrap(); // which does not end the mapping
        bytes.add(7).write(b'F');
        assert_eq!(libc::munmap(memory, 11), 0);
    }
    let started = Instant::now();
    while server.text("/alice/mapped.txt").as_deref() != Some("In the File") {
        assert!(started.elapsed() < PATIENCE, "{:?}", server.requests());
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

/// The kernel knows an old size, but what is appended goes to the end that the file has now.
#[tokio::test(flavor = "multi_thread")]
async fn appending_does_not_overwrite_what_someone_else_has_added() {
    let server = MockServer::start().await;
    server.put_file("/alice/log.txt", "one, ");
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("log.txt");
    assert_eq!(std::fs::metadata(&path).unwrap().len(), 5);
    server.put_file("/alice/log.txt", "one, two, ");
    let mut file = OpenOptions::new().append(true).open(&path).unwrap();
    file.write_all(b"three").unwrap();
    close(file).unwrap();
    let text = server.text("/alice/log.txt");
    assert_eq!(text.as_deref(), Some("one, two, three"));
}

#[tokio::test(flavor = "multi_thread")]
async fn space_can_be_reserved() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let mut file = File::create(mounted.path("a.txt")).unwrap();
    file.write_all(b"abc").unwrap();
    let reserve = |mode, from, length| {
        // SAFETY: the descriptor is open, and the call takes no pointers.
        let result = unsafe { libc::fallocate(file.as_raw_fd(), mode, from, length) };
        match result {
            0 => Ok(file.metadata().unwrap().len()),
            _ => Err(Error::last_os_error().raw_os_error()),
        }
    };
    assert_eq!(reserve(0, 0, 2), Ok(3));
    assert_eq!(reserve(libc::FALLOC_FL_KEEP_SIZE, 0, 5), Ok(3));
    assert_eq!(reserve(0, 2, 3), Ok(5));
    let hole = libc::FALLOC_FL_PUNCH_HOLE | libc::FALLOC_FL_KEEP_SIZE;
    assert_eq!(reserve(hole, 0, 1), Err(Some(libc::EOPNOTSUPP)));
    close(file).unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("abc\0\0"));
}

/// Some programs tell by the number of a file whether it is still the same one.
#[tokio::test(flavor = "multi_thread")]
async fn files_keep_their_numbers() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/a.txt", "a");
    let numbers = |mounted: &Mounted| {
        shell(
            mounted,
            "stat -c '%i %n' . d d/a.txt; ls -ai1 d | sort -k 2",
        )
        .lines()
        .map(|line| line.trim().to_owned())
        .collect::<Vec<_>>()
    };
    let mounted = Mounted::new(&server.root(), &[]);
    let first = numbers(&mounted);
    assert_eq!(first[0], "1 .");
    let number = |line: &str| line.split_once(' ').unwrap().0.to_owned();
    // `.`, `..` and the file in the directory, as `ls` lists them.
    let listed: Vec<_> = first[3..].iter().map(|line| number(line)).collect();
    assert_eq!(listed, [number(&first[1]), "1".into(), number(&first[2])]);
    let again = Mounted::new(&server.root(), &[]);
    assert_eq!(numbers(&again), first);
    assert_eq!(numbers(&mounted), first);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_belong_to_the_user_and_only_they_have_access() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = shell(
        &mounted,
        "stat -c '%u %g %A' a.txt .; id -u; id -g; umask 0",
    );
    let lines: Vec<_> = shown.lines().collect();
    let me = format!("{} {}", lines[2], lines[3]);
    assert_eq!(lines[0], format!("{me} -rw-r--r--"));
    assert_eq!(lines[1], format!("{me} drwxr-xr-x"));
    let mounts = std::fs::read_to_string("/proc/mounts").unwrap();
    let at = mounted.at.to_str().unwrap();
    let mount = mounts.lines().find(|line| line.contains(at)).unwrap();
    assert!(!mount.contains("allow_other"), "{mount}");
    // Everybody can read this.
    let origin = server.origin();
    assert!(mount.starts_with(&format!("{origin} ")), "{mount}");
    assert!(mount.contains("fuse.lws"), "{mount}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_name_that_is_not_utf_8_is_refused() {
    let server = MockServer::start().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.at.join(OsStr::from_bytes(b"caf\xe9"));
    let e = std::fs::read(&path).unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
    let e = std::fs::write(&path, "x").unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EILSEQ));
    let e = std::fs::create_dir(&path).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EILSEQ));
    server.put_file("/alice/a.txt", "a");
    let e = std::fs::rename(mounted.path("a.txt"), &path).unwrap_err();
    assert_eq!(e.raw_os_error(), Some(libc::EILSEQ));
    assert!(server.created().is_empty());
}

#[tokio::test(flavor = "multi_thread")]
async fn shell_commands_rename_files() {
    let server = MockServer::start().await;
    server.put_file("/alice/old.txt", "content\n");
    server.put_file("/alice/other.txt", "other\n");
    server.put_file("/alice/d/x.txt", "x\n");
    server.mkdir("/alice/empty/");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = shell(
        &mounted,
        "mv old.txt new.txt; mv -n new.txt other.txt 2> /dev/null || true; cat new.txt other.txt; \
         mv -T d empty; mv empty e; cat e/x.txt; \
         sed -i s/con/in/ new.txt; cat new.txt; mv new.txt e; ls -R",
    );
    let expected = "content\nother\nx\nintent\n.:\ne\nother.txt\n\n./e:\nnew.txt\nx.txt";
    assert_eq!(shown, expected);
    assert_eq!(server.text("/alice/e/new.txt").as_deref(), Some("intent\n"));
}

/// Calls `renameat2`, and returns the errno if it fails.
fn rename_with(mounted: &Mounted, from: &str, to: &str, flags: u32) -> Option<i32> {
    let [from, to] = [from, to].map(|name| {
        let path = mounted.path(name).into_os_string().into_encoded_bytes();
        std::ffi::CString::new(path).unwrap()
    });
    let here = libc::AT_FDCWD;
    // SAFETY: both paths end with a NUL, and live longer than the call.
    let result = unsafe { libc::renameat2(here, from.as_ptr(), here, to.as_ptr(), flags) };
    (result != 0).then(|| Error::last_os_error().raw_os_error().unwrap())
}

#[tokio::test(flavor = "multi_thread")]
async fn a_program_can_ask_not_to_replace_a_file() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/b.txt", "b");
    let mounted = Mounted::new(&server.root(), &[]);
    let rename = |from, to, flags| rename_with(&mounted, from, to, flags);
    let kept = rename("a.txt", "b.txt", libc::RENAME_NOREPLACE);
    assert_eq!(kept, Some(libc::EEXIST));
    assert_eq!(rename("a.txt", "c.txt", libc::RENAME_NOREPLACE), None);
    // To exchange them is not possible.
    let exchanged = rename("c.txt", "b.txt", libc::RENAME_EXCHANGE);
    assert_eq!(exchanged, Some(libc::EINVAL));
    for (name, content) in [("b.txt", "b"), ("c.txt", "a")] {
        let text = server.text(&format!("/alice/{name}"));
        assert_eq!(text.as_deref(), Some(content), "{name}");
    }
    assert!(!server.exists("/alice/a.txt"));
}

/// Some programs tell by the number whether a file is still the same one.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_renamed_keeps_its_number() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/x.txt", "x");
    server.put_file("/alice/y.txt", "y");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = shell(
        &mounted,
        "exec 3<y.txt; stat -c %i d d/x.txt; mv d e; stat -c %i e e/x.txt; \
         mv e/x.txt y.txt; stat -c %i y.txt; stat -L -c %i /dev/fd/3 || echo gone; \
         echo new > e/x.txt; stat -c %i e/x.txt",
    );
    let numbers: Vec<_> = shown.lines().collect();
    let [d, x, e, ex, y, replaced, new] = numbers[..] else {
        panic!("{shown}");
    };
    assert_eq!((e, ex, y), (d, x, x));
    assert_ne!(new, x, "another file where it was");
    assert_ne!(replaced, x, "what it has replaced");
}

/// Both go on with the file that they have opened.
#[tokio::test(flavor = "multi_thread")]
async fn those_who_use_a_file_are_not_confused_by_one_that_replaces_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a\n");
    server.put_file("/alice/b.txt", "b\n");
    let mounted = Mounted::new(&server.root(), &[]);
    let shown = shell(
        &mounted,
        "exec 3>>b.txt 4<>a.txt; echo stale >&3; mv a.txt b.txt; echo more >&3; \
         read line <&4; echo \"$line\"; echo appended >&4; exec 3>&- 4>&-; cat b.txt",
    );
    assert_eq!(shown, "a\na\nappended");
    let text = server.text("/alice/b.txt");
    assert_eq!(text.as_deref(), Some("a\nappended\n"));
    assert!(!server.exists("/alice/a.txt"));
}

#[tokio::test(flavor = "multi_thread")]
async fn a_request_that_takes_long_does_not_hold_up_others() {
    let server = MockServer::start().await;
    server.put_file("/alice/slow.txt", "slow");
    server.put_file("/alice/other.txt", "other");
    server.put_file("/alice/d/x.txt", "x");
    let mounted = Mounted::new(&server.root(), &[]);
    std::fs::metadata(mounted.path("slow.txt")).unwrap();
    std::fs::metadata(mounted.path("d")).unwrap();
    // One reads a file, and one looks for a file in a directory.
    for (slow, request) in [
        ("slow.txt", "GET /alice/slow.txt"),
        ("d/x.txt", "GET /alice/d/"),
    ] {
        server.fail_next(1, Failure::Stall);
        let slow = mounted.path(slow);
        std::thread::spawn(move || std::fs::read(slow));
        requested(&server, request).await;
    }
    let started = Instant::now();
    let other = std::fs::read_to_string(mounted.path("other.txt"));
    assert_eq!(other.unwrap(), "other");
    assert_eq!(std::fs::read_dir(&mounted.at).unwrap().count(), 3);
    let elapsed = started.elapsed();
    assert!(elapsed < Duration::from_secs(5), "{elapsed:?}");
}

/// Reading with several programs at once, and back and forth.
#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_is_read_intact_however_it_is_read() {
    let server = MockServer::start().await;
    let data = pattern(5_000_000);
    server.add_file("/alice/big.bin", ROOT, data.clone(), "image/png");
    let mounted = Mounted::new(&server.root(), &[]);
    let path = mounted.path("big.bin");
    std::thread::scope(|scope| {
        for start in 0..4 {
            let (path, data) = (&path, &data);
            scope.spawn(move || {
                let mut file = File::open(path).unwrap();
                for i in 0..40 {
                    let from = (start * 977_777 + i * 1_234_567) % (data.len() - 70_000);
                    let mut piece = vec![0; 70_000];
                    file.seek(SeekFrom::Start(from as u64)).unwrap();
                    file.read_exact(&mut piece).unwrap();
                    assert!(piece == data[from..from + 70_000], "from {from}");
                }
                assert!(std::fs::read(path).unwrap() == *data);
            });
        }
    });
}

/// With `fusermount3 -u`, or because the system shuts down.
#[tokio::test(flavor = "multi_thread")]
async fn the_program_ends_once_it_is_unmounted_by_someone_else() {
    let server = MockServer::start().await;
    server.put_file("/alice/cleared.txt", "old");
    let mut mounted = Mounted::new(&server.root(), &[]);
    shell(&mounted, ": > cleared.txt"); // which waits for a moment
    let mut unmount = Command::new("fusermount3");
    let unmounted = unmount.arg("-u").arg(&mounted.at).status().unwrap();
    assert!(unmounted.success());
    let (succeeded, log) = mounted.end();
    assert!(succeeded, "{log}");
    assert!(log.contains("was unmounted"), "{log}");
    assert!(!log.contains("WARN"), "{log}");
    assert_eq!(server.text("/alice/cleared.txt").as_deref(), Some(""));
    assert!(!mounted.at.exists());
}

#[tokio::test(flavor = "multi_thread")]
async fn what_a_killed_program_leaves_behind_is_explained() {
    let server = MockServer::start().await;
    let mut mounted = Mounted::new(&server.root(), &[]);
    mounted.kill();
    let mut again = lws_fuse();
    let again = again.args(["mount", &server.root()]).arg(&mounted.at);
    let out = again.output().unwrap();
    assert_eq!(out.status.code(), Some(1));
    let log = String::from_utf8(out.stderr).unwrap();
    let help = format!("fusermount3 -u {}", mounted.at.display());
    assert!(log.contains(&help), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_missing_fusermount_is_explained() {
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let at = directory.path().join("mnt");
    let _turn = common::turn::Turn::wait();
    let mut without = lws_fuse();
    let without = without.env("FUSERMOUNT_PATH", directory.path().join("missing"));
    let out = without.args(["mount", &server.root()]).arg(&at).output();
    let out = out.unwrap();
    assert_eq!(out.status.code(), Some(1));
    let log = String::from_utf8(out.stderr).unwrap();
    assert!(log.contains("fuse3"), "{log}");
    assert!(!at.exists());
}

/// The kernel tries some operations that FUSE does not need, which is nobody's concern.
#[tokio::test(flavor = "multi_thread")]
async fn ordinary_use_logs_nothing() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    let mut mounted = Mounted::new(&server.root(), &[]);
    shell(
        &mounted,
        "ls -la; cp -a a.txt b.txt; cat b.txt; rm b.txt; find . -type f; df .",
    );
    let refused = shell(
        &mounted,
        "for made in 'mkfifo p' 'ln -s a.txt l' 'ln a.txt h'; do $made 2>&1 || true; done; ls",
    );
    let refused: Vec<_> = refused.lines().collect();
    assert_eq!(refused.len(), 4, "{refused:?}");
    assert!(
        refused[..3]
            .iter()
            .all(|line| line.contains("not permitted")),
        "{refused:?}"
    );
    assert_eq!(
        refused[3], "a.txt",
        "there are no pipes and links in a storage"
    );
    // Not the usual way to create a file.
    shell(
        &mounted,
        "python3 -c 'import os; os.mknod(\"n\")'; test -f n",
    );
    let space = shell(&mounted, "stat -f -c '%S %a %l' .");
    assert_eq!(space, format!("4096 {} 255", 1u64 << 40), "room for more");
    let log = mounted.stop();
    let lines = log.lines().filter(|line| !line.contains("INFO"));
    assert_eq!(lines.count(), 0, "{log}");
}
