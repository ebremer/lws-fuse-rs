//! A real mount of the mock LWS server, used through the operating system: what holds on every system.

#![cfg(any(windows, target_os = "linux"))]

mod common;

use std::fs::OpenOptions;
use std::io::{ErrorKind, Read, Seek, SeekFrom, Write};
use std::time::{Duration, Instant, UNIX_EPOCH};

use common::{Mounted, PATIENCE, lws_fuse, pattern, requested};
use lws_mock::{AccessRules, Failure, MockServer, PutCreates, ROOT};

/// How a `:` is shown, which Windows does not allow in a name.
const COLON: char = if cfg!(windows) { '\u{f03a}' } else { ':' };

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
    let colon = format!("a{COLON}b é.txt");
    assert_eq!(names("docs"), [colon.as_str()]);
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
    assert_eq!(read(&format!("docs/{colon}")).unwrap(), "A colon");
    for missing in ["nope.txt", "HELLO.TXT", "docs/nope/deeper"] {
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

/// A server that wants a token and gives files other names has saving a file take the most steps. They have to fit on
/// the stacks of the threads that answer the system.
#[tokio::test(flavor = "multi_thread")]
async fn a_new_file_is_saved_where_the_server_wants_a_token_and_gives_other_names() {
    let server = MockServer::start().await;
    server.set(|s| {
        s.required_token = Some("a-token".into());
        s.rename_on_create = true;
    });
    let directory = tempfile::tempdir().unwrap();
    let token = directory.path().join("token");
    std::fs::write(&token, "a-token\n").unwrap();
    let options = ["--token-file".as_ref(), token.as_os_str()];
    let mut mounted = Mounted::new(&server.root(), &options);
    for name in ["a b.txt", "c.txt"] {
        std::fs::write(mounted.path(name), name).unwrap();
    }
    std::fs::create_dir(mounted.path("d e")).unwrap();
    let mut names: Vec<_> = std::fs::read_dir(&mounted.at)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    names.sort();
    assert_eq!(names, ["a b.txt", "c.txt", "d e"]);
    let log = mounted.stop();
    let text = server.text("/alice/a%20b.txt-srv");
    assert_eq!(text.as_deref(), Some("a b.txt"), "{log}");
    assert!(server.exists("/alice/lws-fuse-names.json-srv"), "{log}");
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

/// The checks that the system and programs make all the time cost no request each.
/// A large file, and a server that takes only what has changed of it.
async fn patching_server() -> (MockServer, Vec<u8>) {
    let server = MockServer::start().await;
    server.set(|s| s.patch_window = Some(8 << 20));
    let content = pattern(40_000_000);
    server.add_file("/alice/large.bin", ROOT, content.clone(), "image/tiff");
    (server, content)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_large_file_is_changed_without_being_transferred() {
    let (server, mut content) = patching_server().await;
    let mounted = Mounted::new(&server.root(), &[]);
    let mut options = OpenOptions::new();
    let file = options.read(true).write(true);
    let mut file = file.open(mounted.path("large.bin")).unwrap();
    let mut piece = [0; 1000];
    for at in [35_000_000, 12_345] {
        file.seek(SeekFrom::Start(at as u64)).unwrap();
        file.write_all(b"changed").unwrap();
        content[at..at + 7].copy_from_slice(b"changed");
        file.seek(SeekFrom::Start(at as u64 - 500)).unwrap();
        file.read_exact(&mut piece).unwrap();
        assert!(piece == content[at - 500..at + 500]);
    }
    file.seek(SeekFrom::End(0)).unwrap();
    file.write_all(b"appended").unwrap();
    content.extend(b"appended");
    drop(file);
    assert!(server.content("/alice/large.bin").unwrap() == content);
    assert_eq!(server.uploads("/alice/large.bin"), 1);
    let patch = server.patches()[0].len();
    let sent = server.sent();
    assert!(
        patch < 1000 && sent < 5_000_000,
        "{patch} bytes there, and {sent} back"
    );
    assert!(std::fs::read(mounted.path("large.bin")).unwrap() == content);
}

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

/// Programs look for a file under the name that they have given it.
#[tokio::test(flavor = "multi_thread")]
async fn names_are_kept_if_the_server_creates_with_put() {
    let server = MockServer::start().await;
    server.set(|s| {
        s.put_creates = PutCreates::WhatIsAskedFor;
        s.rename_on_create = true; // whatever else it creates
    });
    let mounted = Mounted::new(&server.root(), &[]);
    let path = |name: &str| mounted.path(name);
    std::fs::create_dir(path("My docs")).unwrap();
    for name in ["caf\u{e9} (1).txt", "100%.txt", ".hidden", "notes.txt~"] {
        let (new, old) = (path("My docs").join(name), path("My docs/old"));
        std::fs::write(&new, name).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), name);
        std::fs::rename(&new, &old).unwrap();
        std::fs::rename(&old, &new).unwrap();
        assert_eq!(std::fs::read_to_string(&new).unwrap(), name);
    }
    // Windows refuses to rename a folder while a file in it is open, which Windows Defender does with each new one
    // for a moment. Explorer tries again, too.
    let started = std::time::Instant::now();
    while let Err(e) = std::fs::rename(path("My docs"), path("Others")) {
        let busy = e.kind() == std::io::ErrorKind::PermissionDenied && cfg!(windows);
        assert!(busy && started.elapsed().as_secs() < 2, "{e}");
        std::thread::sleep(std::time::Duration::from_millis(20));
    }
    let names = std::fs::read_dir(path("Others")).unwrap();
    assert_eq!(names.count(), 4);
    let url = "/alice/Others/caf%C3%A9%20(1).txt";
    assert_eq!(server.text(url).as_deref(), Some("caf\u{e9} (1).txt"));
    assert_eq!(server.count_method("POST"), 0);
}

#[tokio::test(flavor = "multi_thread")]
async fn files_and_directories_are_created_and_deleted() {
    let server = MockServer::start().await;
    server.put_file("/alice/full/x.txt", "x");
    let mounted = Mounted::new(&server.root(), &[]);
    let path = |name: &str| mounted.path(name);
    let kind = |result: std::io::Result<()>| result.err().map(|e| e.kind());

    let colon = format!("new/a{COLON}b");
    std::fs::create_dir_all(path(&colon)).unwrap();
    assert!(server.exists("/alice/new/a:b/"), "{:?}", server.created());
    std::fs::write(path(&(colon + "/é.txt")), "x").unwrap();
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
}

/// Few programs look whether closing a file failed, and Windows does not even tell them. So the changes
/// are kept and saved.
#[tokio::test(flavor = "multi_thread")]
async fn files_and_directories_are_renamed() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/d/sub/x.txt", "x");
    server.mkdir("/alice/empty/");
    let mounted = Mounted::new(&server.root(), &[]);
    let rename = |from: &str, to: &str| std::fs::rename(mounted.path(from), mounted.path(to));
    let names = |directory: &str| {
        let entries = std::fs::read_dir(mounted.path(directory)).unwrap();
        let name = |e: std::io::Result<std::fs::DirEntry>| e.unwrap().file_name();
        let names = entries.map(|e| name(e).into_string().unwrap());
        let mut names: Vec<_> = names.collect();
        names.sort();
        names
    };
    let read = |p: &str| std::fs::read_to_string(mounted.path(p)).unwrap();

    rename("a.txt", "b.txt").unwrap();
    assert_eq!(names(""), ["b.txt", "d", "empty"]);
    assert_eq!(read("b.txt"), "a");
    assert!(!mounted.path("a.txt").exists());
    rename("d", "e").unwrap();
    assert_eq!(names(""), ["b.txt", "e", "empty"]);
    assert_eq!(read("e/sub/x.txt"), "x");
    rename("e/sub", "empty/sub").unwrap();
    assert_eq!(read("empty/sub/x.txt"), "x");

    // As many programs save a file.
    for content in ["first", "second"] {
        std::fs::write(mounted.path("b.txt.tmp"), content).unwrap();
        rename("b.txt.tmp", "b.txt").unwrap();
        assert_eq!(read("b.txt"), content);
        assert_eq!(server.text("/alice/b.txt").as_deref(), Some(content));
    }
    assert_eq!(names(""), ["b.txt", "e", "empty"]);

    let refused = |from, to| rename(from, to).unwrap_err().kind();
    assert_eq!(refused("missing", "new"), ErrorKind::NotFound);
    assert!(rename("b.txt", "e").is_err());
    assert!(rename("e", "b.txt").is_err());
    assert!(rename("e", "empty").is_err());
    assert!(rename("empty", "empty/sub/inner").is_err());
    server.refuse_delete("/alice/b.txt");
    assert_eq!(refused("b.txt", "c.txt"), ErrorKind::PermissionDenied);
    assert_eq!(names(""), ["b.txt", "e", "empty"]);
    assert_eq!(read("b.txt"), "second");
}

/// Programs are told that they may not, and the log says why.
#[tokio::test(flavor = "multi_thread")]
async fn what_has_access_rules_of_its_own_is_only_renamed_if_the_user_wants_to_lose_them() {
    let server = MockServer::start().await;
    server.set(|s| s.access_rules = AccessRules::Linked);
    server.put_file("/alice/private.txt", "mine");
    server.put_file("/alice/folder/private.txt", "mine");
    server.add_rules("/alice/private.txt");
    server.add_rules("/alice/folder/private.txt");
    let names = [("private.txt", "other.txt"), ("folder", "other")];
    {
        let mut mounted = Mounted::new(&server.root(), &[]);
        for (from, to) in names {
            let renamed = std::fs::rename(mounted.path(from), mounted.path(to));
            let refused = renamed.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::PermissionDenied, "{from}");
            assert!(mounted.path(from).exists() && !mounted.path(to).exists());
        }
        // A program that copies it then, and wants to delete the original, does not get that far at once.
        std::fs::copy(mounted.path("private.txt"), mounted.path("other.txt")).unwrap();
        let refused = std::fs::remove_file(mounted.path("private.txt")).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
        assert!(server.has_rules("/alice/private.txt"));
        mounted.logs("/private.txt is not deleted");
        std::fs::remove_file(mounted.path("other.txt")).unwrap();
        mounted.logs("/private.txt has access rules of its own, which would be lost");
        mounted.logs("/folder/private.txt has access rules of its own, which would be lost");
        assert_eq!(server.created(), ["/alice/other.txt"], "by the program");
    }
    let mut mounted = Mounted::new(&server.root(), &["--lose-access-rules".as_ref()]);
    for (from, to) in names {
        std::fs::rename(mounted.path(from), mounted.path(to)).unwrap();
        assert!(!mounted.path(from).exists());
    }
    mounted.logs("/private.txt has access rules of its own, which are lost");
    let read = |name: &str| std::fs::read_to_string(mounted.path(name)).unwrap();
    assert_eq!(read("other.txt"), "mine");
    assert_eq!(read("other/private.txt"), "mine");
}

#[tokio::test(flavor = "multi_thread")]
async fn what_has_access_rules_that_the_user_may_not_see_is_said_once() {
    let server = MockServer::start().await;
    server.set(|s| (s.access_rules, s.rules_status) = (AccessRules::Linked, Some(403)));
    server.put_file("/alice/a", "a");
    server.put_file("/alice/b", "b");
    let mut mounted = Mounted::new(&server.root(), &[]);
    for (from, to) in [("a", "c"), ("b", "d")] {
        std::fs::rename(mounted.path(from), mounted.path(to)).unwrap();
    }
    let log = mounted.logs("You may not see the access rules of /a.");
    assert_eq!(log.matches("You may not see").count(), 1, "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_file_can_be_renamed_while_it_is_open() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "old");
    let mounted = Mounted::new(&server.root(), &[]);
    let mut options = OpenOptions::new();
    let mut file = options
        .read(true)
        .append(true)
        .open(mounted.path("a.txt"))
        .unwrap();
    let mut new = options
        .create_new(true)
        .open(mounted.path("new.tmp"))
        .unwrap();
    file.write_all(b", and").unwrap();
    new.write_all(b"new").unwrap();
    for (from, to) in [("a.txt", "b.txt"), ("new.tmp", "new.txt")] {
        std::fs::rename(mounted.path(from), mounted.path(to)).unwrap();
    }
    file.write_all(b" more").unwrap();
    new.write_all(b"er").unwrap();
    assert_eq!(file.metadata().unwrap().len(), 13);
    let mut content = String::new();
    file.seek(SeekFrom::Start(0)).unwrap();
    file.read_to_string(&mut content).unwrap();
    assert_eq!(content, "old, and more");
    drop((file, new));
    for (name, content) in [("b.txt", "old, and more"), ("new.txt", "newer")] {
        let shown = std::fs::read_to_string(mounted.path(name)).unwrap();
        assert_eq!(shown, content);
        let text = server.text(&format!("/alice/{name}"));
        assert_eq!(text.as_deref(), Some(content));
    }
    assert_eq!(std::fs::read_dir(&mounted.at).unwrap().count(), 2);
    assert!(!server.created().contains(&"/alice/new.tmp".to_owned()));
}

#[tokio::test(flavor = "multi_thread")]
async fn the_server_moves_what_only_gets_another_directory() {
    let server = MockServer::start().await;
    server.set(|s| s.movable = vec!["DataResource", "Container"]);
    server.put_file("/alice/a/x.txt", "x");
    server.put_file("/alice/a/sub/y.txt", "y");
    server.mkdir("/alice/b/");
    let mounted = Mounted::new(&server.root(), &[]);
    for moved in ["x.txt", "sub"] {
        let (from, to) = (format!("a/{moved}"), format!("b/{moved}"));
        std::fs::rename(mounted.path(&from), mounted.path(&to)).unwrap();
    }
    assert_eq!(server.count_method("PATCH"), 2);
    assert_eq!(
        server.count_method("POST") + server.count_method("DELETE"),
        0
    );
    for (name, content) in [("b/x.txt", "x"), ("b/sub/y.txt", "y")] {
        let shown = std::fs::read_to_string(mounted.path(name)).unwrap();
        assert_eq!(shown, content);
    }
    assert_eq!(std::fs::read_dir(mounted.path("a")).unwrap().count(), 0);
}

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
    mounted.has_saved(1).await;
    assert_eq!(mounted.saved(), ["important"]);

    // A program that asks for it does learn of the failure.
    let mut asking = OpenOptions::new().append(true).open(&file).unwrap();
    asking.write_all(b" edits").unwrap();
    let refused = asking.sync_all().unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    drop(asking);
    mounted.has_saved(2).await;

    server.set(|s| s.write_status = None);
    let log = mounted.stop();
    let text = server.text("/alice/doc.txt");
    assert_eq!(text.as_deref(), Some("important edits"), "{log}");
    assert!(mounted.saved().is_empty(), "{log}");
    assert!(log.contains("Cannot upload /doc.txt"), "{log}");
}

/// Windows Defender looks at each new file once it is closed. If that started another upload, the file
/// would be closed later once more, and be looked at again.
#[tokio::test(flavor = "multi_thread")]
async fn an_upload_that_is_refused_is_not_tried_again_all_the_time() {
    let server = MockServer::start().await;
    let mut mounted = Mounted::new(&server.root(), &[]);
    server.set(|s| s.write_status = Some(403));
    let _ = std::fs::write(mounted.path("new.txt"), "important");
    mounted.has_saved(1).await;
    tokio::time::sleep(Duration::from_secs(1)).await;
    let sent = server.count_method("POST");
    let log = mounted.stop();
    assert!(sent <= 3, "{sent} uploads: {log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn an_interrupt_unmounts() {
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

/// Whoever does not want to wait for the last uploads can press Ctrl-C again, and a system that shuts
/// down does not wait either. By then the changes have been saved.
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
        if closed {
            requested(&server, "PUT /alice/open.txt").await; // as part of closing the file, for which unmounting waits
        }
        mounted.interrupt();
        let started = Instant::now();
        while mounted.saved() != ["unsaved"] {
            assert!(started.elapsed() < PATIENCE, "closed: {closed}");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        mounted.interrupt();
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

/// What is not here must not be taken for zeros by the next run.
#[tokio::test(flavor = "multi_thread")]
async fn a_change_to_a_large_file_is_not_lost_if_the_program_is_killed() {
    let (server, mut content) = patching_server().await;
    let mut mounted = Mounted::new(&server.root(), &[]);
    let file = OpenOptions::new()
        .write(true)
        .open(mounted.path("large.bin"));
    let mut file = file.unwrap();
    file.seek(SeekFrom::Start(30_000_000)).unwrap();
    file.write_all(b"changed").unwrap();
    content[30_000_000..30_000_007].copy_from_slice(b"changed");
    server.set(|s| s.unanswered = Some("PATCH"));
    let closing = std::thread::spawn(move || drop(file));
    requested(&server, "PATCH /alice/large.bin").await;
    server.set(|s| s.unanswered = None);
    mounted.killed_and_started_again(&server.root());
    closing.join().unwrap();
    let started = Instant::now();
    while server.content("/alice/large.bin").unwrap() != content {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    mounted.has_saved(0).await;
    assert_eq!(server.count_method("PUT"), 0);
    let sent = server.sent();
    assert!(sent < 5_000_000, "{sent}");
}

/// By the user, or by the system because there is no memory left.
#[tokio::test(flavor = "multi_thread")]
async fn nothing_is_lost_if_the_program_is_killed() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "old");
    let mut mounted = Mounted::new(&server.root(), &[]);
    let mut unfinished = std::fs::File::create(mounted.path("unfinished.txt")).unwrap();
    unfinished.write_all(b"beginning").unwrap();
    server.fail_next(1, Failure::Stall);
    let doc = mounted.path("doc.txt");
    let closing = std::thread::spawn(move || std::fs::write(doc, "new"));
    requested(&server, "PUT /alice/doc.txt").await;
    let spool = || {
        let temporary = std::fs::read_dir(mounted.spool()).unwrap();
        temporary.count()
    };
    assert_eq!((mounted.saved().len(), spool()), (0, 1));

    mounted.killed_and_started_again(&server.root());
    let _ = closing.join();
    drop(unfinished);
    let started = Instant::now();
    while server.text("/alice/doc.txt").as_deref() != Some("new") {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    mounted.has_saved(1).await; // the copy of the other one is deleted a moment later
    assert_eq!(mounted.saved(), ["beginning"]);
    let doc = std::fs::read_to_string(mounted.path("doc.txt")).unwrap();
    assert_eq!(doc, "new");
    let log = mounted.stop();
    for expected in [
        "/doc.txt was not uploaded the last time, so that is done now",
        "still writing /unfinished.txt when lws-fuse ended",
    ] {
        assert!(log.contains(expected), "{log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn what_cannot_be_mounted_is_explained() {
    #[cfg(unix)]
    let _turn = common::turn::Turn::wait();
    let server = MockServer::start().await;
    let directory = tempfile::tempdir().unwrap();
    let run = |url: &str, at: &std::path::Path| {
        let out = lws_fuse().args(["mount", url]).arg(at).output().unwrap();
        assert_eq!(out.status.code(), Some(1), "{out:?}");
        String::from_utf8(out.stderr).unwrap()
    };
    std::fs::create_dir(directory.path().join("taken")).unwrap();
    let free = directory.path().join("free");
    let nothing = server.origin() + "/nothing";
    let log = run(&nothing, &free);
    assert!(log.contains(&nothing) && log.contains("404"), "{log}");
    let log = run(&server.root(), directory.path());
    let expected = if cfg!(windows) {
        "a directory that does not exist yet"
    } else {
        "the directory is not empty"
    };
    assert!(log.contains(expected), "{log}");
}

/// A server dates a directory by what is in it. A program that looks at one right after something was created in it
/// must see the date that it has, or `tar`, for one, finds that it has changed while it read it.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_has_its_new_date_at_once_without_a_request_for_each_file() {
    let server = MockServer::start().await;
    server.set(|s| (s.touches_containers, s.precise_dates) = (true, true));
    server.put_file("/alice/d/a.txt", "a");
    let mounted = Mounted::new(&server.root(), &[]);
    let date = || {
        std::fs::metadata(mounted.path("d"))
            .unwrap()
            .modified()
            .unwrap()
    };
    let before = date();
    let asked = || {
        server
            .requests()
            .iter()
            .filter(|r| *r == "HEAD /alice/d/")
            .count()
    };
    for i in 0..5 {
        std::fs::write(mounted.path(&format!("d/f{i}.txt")), "x").unwrap();
    }
    assert!(asked() <= 1, "{:?}", server.requests()); // or one, if it took a while
    let after = date();
    assert!(after > before);
    // When what it says is read again from the listing.
    tokio::time::sleep(Duration::from_millis(2500)).await;
    assert_eq!(date(), after);
}
