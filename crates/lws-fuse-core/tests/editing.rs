//! Changing files through the filesystem, against the mock LWS server and without an operating system.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path, requested};
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::Position;
use lws_mock::{Failure, MockServer, PutCreates, ROOT};

// ---------------------------------------------------------------------- saving

#[tokio::test]
async fn a_new_file_is_uploaded_when_it_is_closed() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = MockServer::start().await;
        server.set(|s| s.put_creates = put_creates);
        let vfs = Mounted::of(&server);
        let file = vfs.create(path("/data.ttl")).await.unwrap();
        vfs.write(&file, "<a> <b> ").await;
        vfs.write(&file, "<c> .").await;
        assert!(!server.exists("/alice/data.ttl"));
        assert_eq!(vfs.copies(), 1);
        vfs.close(&file).await.unwrap();

        let text = server.text("/alice/data.ttl");
        assert_eq!(text.as_deref(), Some("<a> <b> <c> ."));
        let media_type = server.media_type("/alice/data.ttl");
        assert_eq!(media_type.as_deref(), Some("text/turtle"), "by its name");
        let mut expected = vec!["GET /alice/", "PUT /alice/data.ttl"];
        if put_creates == PutCreates::Nothing {
            expected.push("POST /alice/");
        }
        assert_eq!(server.requests(), expected);
        assert!(vfs.saved().is_empty());
        drop(file);
        assert_eq!(vfs.copies(), 0);
        let spool = vfs.local.path().join("spool");
        drop(vfs.vfs);
        assert_eq!(std::fs::read_dir(spool).unwrap().count(), 0);
    }
}

#[tokio::test]
async fn a_change_begins_with_what_the_server_has() {
    let server = MockServer::start().await;
    server.put_file("/alice/h.txt", "hello world");
    let vfs = Mounted::of(&server);
    vfs.size("/h.txt").await; // as systems do before they open a file
    let file = vfs.open(path("/h.txt"));
    let mut written = 0;
    for (offset, data) in [(0, "J"), (6, "W")] {
        let write = vfs.vfs.write(&file, Position::At(offset), data.as_bytes());
        written += write.await.unwrap();
    }
    assert_eq!(written, 2);
    assert_eq!(vfs.info(&file).await.unwrap().size, 11);
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/h.txt").as_deref(), Some("Jello World"));
    assert_eq!(server.count("GET /alice/h.txt"), 1);
    assert_eq!(server.uploads("/alice/h.txt"), 1);
    assert_eq!(vfs.shown("/h.txt").await, "Jello World");
}

#[tokio::test]
async fn a_file_that_is_cleared_first_is_not_downloaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/big.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.save("/big.txt", "new").await.unwrap();
    assert_eq!(server.text("/alice/big.txt").as_deref(), Some("new"));
    assert_eq!(server.count("GET /alice/big.txt"), 0);
    assert_eq!(server.uploads("/alice/big.txt"), 1);
}

#[tokio::test]
async fn a_file_that_is_only_read_is_not_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.set(|s| s.ignore_range = true); // so that there is a copy
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    for _ in 0..2 {
        assert_eq!(vfs.text(&file).await, "a");
    }
    vfs.close(&file).await.unwrap();
    let before = server.requests().len();
    let file = vfs.open(path("/a.txt"));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.requests().len(), before, "opening costs nothing");
    assert_eq!(server.uploads("/alice/a.txt"), 0);
}

#[tokio::test]
async fn the_servers_media_type_is_kept() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    // Only the file itself has the whole of it. The listing leaves out any parameters.
    let whole = "text/markdown; charset=iso-8859-1";
    server.add_file("/alice/changed.txt", ROOT, "x", whole);
    for name in ["known.txt", "unknown.txt"] {
        server.add_file(&format!("/alice/{name}"), ROOT, "x", "text/markdown");
    }
    let file = vfs.open(path("/changed.txt"));
    vfs.write(&file, "y").await;
    vfs.close(&file).await.unwrap();
    vfs.stat(&path("/known.txt")).await.unwrap();
    vfs.save("/known.txt", "y").await.unwrap();
    vfs.save("/unknown.txt", "y").await.unwrap();
    for (name, expected) in [
        ("changed.txt", whole),
        ("known.txt", "text/markdown"),
        ("unknown.txt", "text/markdown"),
    ] {
        let url = format!("/alice/{name}");
        assert_eq!(server.uploads(&url), 1, "{name}");
        assert_eq!(server.media_type(&url).as_deref(), Some(expected), "{name}");
    }
}

#[tokio::test]
async fn a_file_can_be_saved_several_times_while_it_is_open() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    for etags in [true, false] {
        server.set(|s| s.etag_on_writes = etags);
        let name = format!("/s{etags}.txt");
        let url = format!("/alice/s{etags}.txt");
        let file = vfs.create(path(&name)).await.unwrap();
        for text in ["one", " two", " three"] {
            vfs.write(&file, text).await;
            vfs.sync(&file).await.unwrap();
            vfs.sync(&file).await.unwrap(); // nothing new
        }
        assert_eq!(server.text(&url).as_deref(), Some("one two three"));
        assert_eq!(server.uploads(&url), 3);

        server.put_file(&url, "theirs");
        vfs.write(&file, "!").await;
        assert_eq!(kind(vfs.sync(&file).await), Some(ErrorKind::Changed));
        assert_eq!(server.text(&url).as_deref(), Some("theirs"));
        assert_eq!(vfs.text(&file).await, "one two three!", "still there");
    }
}

#[tokio::test]
async fn a_change_during_an_upload_is_uploaded_next() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "first").await;
    server.set(|s| s.delay = Duration::from_millis(300));
    let upload = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.sync(&file).await }
    });
    requested(&server, "POST /alice/").await;
    vfs.write(&file, " and second").await;
    assert_eq!(vfs.text(&file).await, "first and second", "without waiting");
    assert!(!upload.is_finished());
    upload.await.unwrap().unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("first"));
    vfs.close(&file).await.unwrap();
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("first and second"));
    assert_eq!(server.uploads("/alice/f.txt"), 2);
}

/// What a program has not finished writing yet is not for others to see.
#[tokio::test]
async fn closing_a_file_does_not_upload_what_the_next_program_writes() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let first = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&first, "whole").await;
    server.set(|s| s.delay = Duration::from_millis(300));
    let task = |work: &'static str| {
        let (vfs, first) = (vfs.vfs.clone(), first.clone());
        tokio::spawn(async move {
            match work {
                "save" => vfs.sync(&first).await,
                _ => vfs.close(&first).await,
            }
        })
    };
    let saving = task("save");
    requested(&server, "POST /alice/").await;
    let closing = task("close"); // which has to wait for that
    tokio::time::sleep(Duration::from_millis(50)).await;
    let second = vfs.open(path("/f.txt"));
    vfs.write(&second, " and a ha").await;
    saving.await.unwrap().unwrap();
    closing.await.unwrap().unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("whole"));
    vfs.write(&second, "lf").await;
    vfs.close(&second).await.unwrap();
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("whole and a half"));
    assert_eq!(server.uploads("/alice/f.txt"), 2);
}

/// Writes to a file mapped into memory can come after the program has closed it.
#[tokio::test]
async fn what_is_written_after_the_file_was_closed_is_uploaded_too() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&file, "early").await;
    vfs.close(&file).await.unwrap();
    vfs.write(&file, ", late").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("early, late"));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.uploads("/alice/f.txt"), 2);

    vfs.write(&file, ", last").await;
    assert_eq!(vfs.size("/f.txt").await, Some(17));
    vfs.shut_down().await; // without closing it again
    let text = server.text("/alice/f.txt");
    assert_eq!(text.as_deref(), Some("early, late, last"));
}

/// Windows keeps the handle with which a file was first mapped into memory, and writes through it what others
/// change in that, too.
#[tokio::test]
async fn an_old_handle_reads_and_writes_the_newest_version() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "first");
    let vfs = Mounted::of(&server);
    let old = vfs.open(path("/f.txt"));
    assert_eq!(vfs.text(&old).await, "first");
    vfs.write(&old, "!").await;
    vfs.close(&old).await.unwrap();
    for (content, expected) in [("second one", "second One"), ("third", "third  O")] {
        vfs.save("/f.txt", content).await.unwrap();
        assert_eq!(vfs.text(&old).await, content);
        let program = vfs.open(path("/f.txt"));
        assert_eq!(vfs.text(&old).await, content);
        let written = vfs.vfs.write(&old, Position::At(7), b"O").await;
        assert_eq!(written.unwrap(), 1);
        let expected = expected.replace("  ", "\0\0");
        assert_eq!(vfs.text(&program).await, expected);
        vfs.close(&program).await.unwrap();
        assert_eq!(server.text("/alice/f.txt"), Some(expected));
    }
    assert!(vfs.saved().is_empty());
}

/// What was read ahead can be of an older version.
#[tokio::test]
async fn an_old_handle_does_not_show_what_it_has_read_before() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "one");
    let vfs = Mounted::of(&server);
    let old = vfs.open(path("/f.txt"));
    assert_eq!(vfs.text(&old).await, "one");
    vfs.close(&old).await.unwrap();
    vfs.save("/f.txt", "two").await.unwrap();
    let program = vfs.open(path("/f.txt"));
    assert_eq!(vfs.text(&old).await, "two");
    vfs.close(&program).await.unwrap();
}

/// Windows may keep the handle for as long as it likes.
#[tokio::test]
async fn what_is_written_through_an_old_handle_is_uploaded_by_itself() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT * 5, LONG);
    vfs.save_new("/f.txt", "theirs").await.unwrap();
    let old = vfs.open(path("/f.txt"));
    vfs.close(&old).await.unwrap();
    vfs.save("/f.txt", "in memory").await.unwrap();
    let uploads = server.uploads("/alice/f.txt");
    for (at, data) in [(0, b"I"), (3, b"M")] {
        tokio::time::sleep(MOMENT).await; // in which it could upload the one before
        let write = vfs.vfs.write(&old, Position::Within(at), data);
        assert_eq!(write.await.unwrap(), 1);
    }
    arrives(&server, "/alice/f.txt", "In Memory").await;
    assert_eq!(server.uploads("/alice/f.txt"), uploads + 1);
    vfs.close(&old).await.unwrap();
    assert_eq!(server.uploads("/alice/f.txt"), uploads + 1);
    drop(old);
    assert_eq!(vfs.copies(), 0);
}

#[tokio::test]
async fn an_old_handle_begins_with_what_others_have_uploaded_once_the_file_is_opened_again() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let old = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&old, "ours").await;
    vfs.close(&old).await.unwrap();
    server.put_file("/alice/f.txt", "theirs");
    let program = vfs.open(path("/f.txt"));
    let written = vfs.vfs.write(&old, Position::At(0), b"T").await;
    assert_eq!(written.unwrap(), 1);
    vfs.close(&program).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("Theirs"));
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn an_old_handle_follows_the_file_to_its_new_name() {
    for moved_by_server in [false, true] {
        let server = MockServer::start().await;
        if moved_by_server {
            server.set(|s| s.movable = vec!["DataResource", "Container"]);
        }
        server.mkdir("/alice/a/");
        server.mkdir("/alice/b/");
        let vfs = Mounted::of(&server);
        let old = vfs.create(path("/a/f.txt")).await.unwrap();
        vfs.write(&old, "content").await;
        vfs.close(&old).await.unwrap();
        for (from, to, now) in [
            ("/a/f.txt", "/b/f.txt", "/b/f.txt"),
            ("/b", "/a/b", "/a/b/f.txt"),
            ("/a/b/f.txt", "/g.txt", "/g.txt"),
        ] {
            vfs.rename(&path(from), &path(to), false).await.unwrap();
            let program = vfs.open(path(now));
            vfs.write(&old, "!").await;
            vfs.close(&program).await.unwrap();
            // A resource can keep its URL when it is moved, so this looks at it as another computer does.
            let shown = Mounted::of(&server).shown(now).await;
            assert_eq!(shown, vfs.text(&old).await, "{from} to {to}");
        }
        // Nobody opens it at its new name before that.
        vfs.rename(&path("/g.txt"), &path("/h.txt"), false)
            .await
            .unwrap();
        vfs.write(&old, "!").await;
        assert_eq!(vfs.text(&old).await, "content!!!!");
        arrives(&server, "/alice/h.txt", "content!!!!").await;
        assert!(vfs.saved().is_empty());
    }
}

/// The same name can belong to another file by then.
#[tokio::test]
async fn an_old_handle_of_a_file_that_is_gone_changes_no_other() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    for how in ["deleted", "replaced"] {
        let p = format!("/{how}.txt");
        let url = format!("/alice/{how}.txt");
        let old = vfs.create(path(&p)).await.unwrap();
        vfs.write(&old, "old").await;
        vfs.close(&old).await.unwrap();
        if how == "deleted" {
            vfs.remove_file(&path(&p)).await.unwrap();
            vfs.write(&old, "!").await;
            vfs.close(&old).await.unwrap();
            tokio::time::sleep(MOMENT * 2).await;
            assert!(!server.exists(&url));
            vfs.save_new(&p, "new").await.unwrap();
        } else {
            vfs.save_new("/new.txt", "new").await.unwrap();
            let renamed = vfs.rename(&path("/new.txt"), &path(&p), true).await;
            assert_eq!(renamed.unwrap(), path(&p));
        }
        let program = vfs.open(path(&p));
        vfs.write(&old, "!").await;
        vfs.close(&old).await.unwrap();
        vfs.write(&program, "er").await;
        vfs.close(&program).await.unwrap();
        tokio::time::sleep(MOMENT * 2).await;
        assert_eq!(server.text(&url).as_deref(), Some("newer"), "{how}");
        vfs.write(&old, "!").await; // now that nobody has the other one open
        tokio::time::sleep(MOMENT * 2).await;
        assert_eq!(vfs.shown(&p).await, "newer", "{how}");
        assert_eq!(server.text(&url).as_deref(), Some("newer"), "{how}");
    }
    assert!(vfs.saved().is_empty());
}

/// The name can also come from the server, if somebody else has just taken the one that was asked for, or with a file
/// that it moves there.
#[tokio::test]
async fn an_old_handle_does_not_change_what_gets_the_name_by_chance() {
    for moved in [false, true] {
        let server = MockServer::start().await;
        server.mkdir("/alice/a/");
        let vfs = Mounted::of(&server);
        // The old one is called as the new one will be.
        let (name, url) = if moved {
            server.set(|s| s.movable = vec!["DataResource"]);
            vfs.save_new("/a/f.txt", "new").await.unwrap();
            ("/f.txt", "/alice/f.txt")
        } else {
            server.set(|s| s.rename_on_create = true);
            ("/f.txt-srv", "/alice/f.txt-srv-srv")
        };
        let old = vfs.create(path(name)).await.unwrap();
        vfs.write(&old, "old").await;
        vfs.close(&old).await.unwrap();
        let name = vfs.path_of(&old);
        server.remove(url);
        // Until then the old one is still shown, as it was there a moment ago.
        let started = std::time::Instant::now();
        while vfs.size(name.as_str()).await.is_some() {
            assert!(started.elapsed() < PATIENCE);
            tokio::time::sleep(MOMENT).await;
        }
        // With a closed handle of its own, as it would be on Windows.
        let new = if moved {
            let new = vfs.open(path("/a/f.txt"));
            vfs.close(&new).await.unwrap();
            vfs.rename(&path("/a/f.txt"), &name, false).await.unwrap();
            new
        } else {
            let new = vfs.create(path("/f.txt")).await.unwrap();
            vfs.write(&new, "new").await;
            // So the new one goes by the name that the server gives it.
            server.put_file("/alice/f.txt", "theirs");
            vfs.close(&new).await.unwrap();
            new
        };
        assert_eq!(vfs.path_of(&new), name, "the same as before");
        vfs.write(&old, "!").await;
        tokio::time::sleep(MOMENT * 2).await;
        assert_eq!(vfs.shown(name.as_str()).await, "new");
        assert!(vfs.saved().is_empty());
        vfs.write(&new, "er").await;
        vfs.shut_down().await;
        assert_eq!(Mounted::of(&server).shown(name.as_str()).await, "newer");
    }
}

/// Windows still takes it for the same file.
#[tokio::test]
async fn an_old_handle_of_a_file_that_was_deleted_elsewhere_is_one_on_the_new_file() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let old = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&old, "old").await;
    vfs.close(&old).await.unwrap();
    server.remove("/alice/f.txt");
    let new = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&new, "new").await;
    vfs.write(&old, "er").await;
    vfs.close(&new).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("newer"));
}

/// Without an error, nobody would learn that what comes after a conflict is lost.
#[tokio::test]
async fn after_a_conflict_an_old_handle_is_of_use_once_the_file_is_opened_again() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let old = vfs.create(path("/f.txt")).await.unwrap();
    vfs.write(&old, "ours").await;
    vfs.close(&old).await.unwrap();
    server.put_file("/alice/f.txt", "theirs");
    vfs.write(&old, "!").await;
    let started = Instant::now();
    while vfs.saved().is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(vfs.saved(), ["ours!"]);
    let refused = async || vfs.vfs.write(&old, Position::End, b"?").await.map(|_| ());
    while kind(refused().await).is_none() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(kind(refused().await), Some(ErrorKind::Changed));
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("theirs"));
    vfs.rename(&path("/f.txt"), &path("/g.txt"), false)
        .await
        .unwrap();
    assert_eq!(kind(refused().await), Some(ErrorKind::Changed), "nor there");

    let program = vfs.open(path("/g.txt"));
    vfs.write(&old, "!").await;
    assert_eq!(vfs.text(&program).await, "theirs!");
    vfs.close(&program).await.unwrap();
    assert_eq!(server.text("/alice/g.txt").as_deref(), Some("theirs!"));
    assert_eq!(vfs.saved(), ["ours!"], "that is still the user's");
}

#[tokio::test]
async fn a_file_opened_again_begins_with_what_the_server_has() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/r.txt", "v1").await.unwrap();
    server.put_file("/alice/r.txt", "changed elsewhere");
    assert_eq!(vfs.shown("/r.txt").await, "changed elsewhere");
}

// ---------------------------------------------------------------------- empty files

/// Many programs save a file by clearing it, closing it, and opening it again.
#[tokio::test]
async fn a_file_cleared_before_it_is_written_is_uploaded_once() {
    let server = MockServer::start().await;
    server.put_file("/alice/t.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/t.txt"), 0).await.unwrap();
    assert_eq!(vfs.size("/t.txt").await, Some(0));
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("old content"));

    let file = vfs.open(path("/t.txt"));
    vfs.write(&file, "new").await;
    tokio::time::sleep(MOMENT * 3).await;
    assert_eq!(server.uploads("/alice/t.txt"), 0, "not while it is written");
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("new"));
    tokio::time::sleep(MOMENT * 2).await;
    assert_eq!(server.uploads("/alice/t.txt"), 1);
    assert_eq!(server.count("GET /alice/t.txt"), 0);
}

/// A shell opens a file, makes a copy of the handle for the command, and closes the first. Linux reports
/// that, but the file is still open, and the command can take its time.
#[tokio::test]
async fn an_empty_file_waits_for_who_has_it_open() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/f.txt")).await.unwrap();
    vfs.flush(&file).await.unwrap();
    tokio::time::sleep(MOMENT * 3).await;
    assert_eq!(server.count_method("POST"), 0);
    vfs.write(&file, "x").await;
    vfs.flush(&file).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(server.uploads("/alice/f.txt"), 1);
}

/// On Linux several programs can share a handle, and each closes it.
#[tokio::test]
async fn whoever_closes_a_file_learns_whether_it_was_uploaded() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "x").await;
    server.set(|s| {
        s.delay = Duration::from_millis(200);
        s.write_status = Some(403);
    });
    let other = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.flush(&file).await }
    });
    requested(&server, "POST /alice/").await;
    // While that is under way, it cannot be known.
    let flushed = vfs.flush(&file).await;
    assert_eq!(kind(flushed), Some(ErrorKind::Forbidden));
    assert_eq!(kind(other.await.unwrap()), Some(ErrorKind::Forbidden));
    server.set(|s| s.write_status = None);
    vfs.flush(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("x"));
    vfs.close(&file).await.unwrap();
}

/// As the log of a build, which each command writes to, and closes when it ends.
#[tokio::test]
async fn a_file_that_is_closed_all_the_time_is_not_uploaded_each_time() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/build.log")).await.unwrap();
    let mut log = String::new();
    for i in 0..200 {
        let line = format!("command {i}\n");
        vfs.write(&file, &line).await;
        vfs.flush(&file).await.unwrap();
        log += &line;
    }
    let uploads = server.uploads("/alice/build.log");
    assert!(uploads <= 4, "{uploads}");
    vfs.close(&file).await.unwrap();
    assert!(server.text("/alice/build.log").unwrap() == log);
}

#[tokio::test]
async fn a_file_that_stays_empty_is_uploaded_after_a_moment() {
    let server = MockServer::start().await;
    server.put_file("/alice/cleared.txt", "old content");
    server.put_file("/alice/open.txt", "old content");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/cleared.txt"), 0).await.unwrap();
    let new = vfs.create(path("/new.txt")).await.unwrap();
    vfs.close(&new).await.unwrap();
    let reader = vfs.open(path("/open.txt"));
    vfs.truncate(&path("/open.txt"), 0).await.unwrap();
    assert_eq!(server.count_method("PUT") + server.count_method("POST"), 0);
    for name in ["cleared.txt", "new.txt", "open.txt"] {
        arrives(&server, &format!("/alice/{name}"), "").await;
        assert_eq!(vfs.size(&format!("/{name}")).await, Some(0));
    }
    vfs.close(&reader).await.unwrap();
    assert_eq!(server.uploads("/alice/open.txt"), 1);

    // Unless a program asks for it.
    let file = vfs.create(path("/now.txt")).await.unwrap();
    vfs.sync(&file).await.unwrap();
    assert_eq!(server.text("/alice/now.txt").as_deref(), Some(""));
    vfs.close(&file).await.unwrap();
}

#[tokio::test]
async fn a_file_is_cut_off_or_filled_up_without_being_open() {
    let server = MockServer::start().await;
    server.put_file("/alice/t.txt", "0123456789");
    let vfs = Mounted::of(&server);
    vfs.truncate(&path("/t.txt"), 4).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("0123"));
    vfs.truncate(&path("/t.txt"), 6).await.unwrap();
    assert_eq!(server.text("/alice/t.txt").as_deref(), Some("0123\0\0"));
    vfs.truncate(&path("/t.txt"), 6).await.unwrap();
    assert_eq!(server.uploads("/alice/t.txt"), 2, "that was its size");
    let missing = vfs.truncate(&path("/nope.txt"), 6).await;
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
}

// ---------------------------------------------------------------------- several handles

#[tokio::test]
async fn handles_on_one_file_share_its_content() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let writer = vfs.create(path("/shared.txt")).await.unwrap();
    let reader = vfs.open(path("/shared.txt"));
    vfs.write(&writer, "shared").await;
    assert_eq!(vfs.text(&reader).await, "shared");
    vfs.close(&writer).await.unwrap();
    let text = server.text("/alice/shared.txt");
    assert_eq!(text.as_deref(), Some("shared"), "saved by who changed it");
    assert_eq!(vfs.text(&reader).await, "shared");
    vfs.close(&reader).await.unwrap();
    assert_eq!(server.uploads("/alice/shared.txt"), 1);
}

#[tokio::test]
async fn closing_a_handle_that_changed_nothing_uploads_nothing() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let writer = vfs.create(path("/w.txt")).await.unwrap();
    vfs.write(&writer, "not finished").await;
    let reader = vfs.open(path("/w.txt"));
    vfs.flush(&reader).await.unwrap();
    vfs.close(&reader).await.unwrap();
    assert!(!server.exists("/alice/w.txt"));
    vfs.flush(&writer).await.unwrap();
    assert!(server.exists("/alice/w.txt"));
    vfs.close(&writer).await.unwrap();
    assert_eq!(server.uploads("/alice/w.txt"), 1);
}

#[tokio::test]
async fn everything_open_is_uploaded_when_asked_for() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let mut open = Vec::new();
    for i in 0..3 {
        let file = vfs.create(path(&format!("/{i}.txt"))).await.unwrap();
        vfs.write(&file, "x").await;
        open.push(file);
    }
    vfs.sync_all().await.unwrap();
    assert_eq!(server.created().len(), 3);
    for (i, file) in open.iter().enumerate() {
        vfs.close(file).await.unwrap();
        assert_eq!(server.uploads(&format!("/alice/{i}.txt")), 1);
    }
}

// ---------------------------------------------------------------------- what is shown

#[tokio::test]
async fn a_file_is_shown_before_it_is_uploaded() {
    let server = MockServer::start().await;
    for name in ["a.txt", "c.txt"] {
        server.put_file(&format!("/alice/{name}"), "old");
    }
    server.mkdir("/alice/d/");
    let vfs = Mounted::of(&server);
    let before = SystemTime::now();
    let new = vfs.create(path("/b.txt")).await.unwrap();
    vfs.write(&new, "fresh").await;
    let below = vfs.create(path("/d/below.txt")).await.unwrap();
    let changed = vfs.open(path("/c.txt"));
    vfs.write(&changed, " and new").await;

    let entries = vfs.read_dir(&path("/")).await.unwrap();
    let sizes: Vec<_> = entries
        .iter()
        .map(|e| (&*e.name, e.info.size, e.info.directory))
        .collect();
    let file = |name, size| (name, size, false);
    assert_eq!(
        sizes,
        [
            file("a.txt", 3),
            file("b.txt", 5),
            file("c.txt", 11),
            ("d", 0, true)
        ]
    );
    assert_eq!(vfs.names("/d").await, ["below.txt"]);
    let shown = vfs.stat(&path("/b.txt")).await.unwrap();
    assert_eq!(shown, entries[1].info);
    assert!(shown.modified >= before);
    tokio::time::sleep(Duration::from_millis(20)).await;
    let again = vfs.info(&new).await.unwrap();
    assert_eq!(again, shown, "modified when it was, not whenever asked");
    for file in [&new, &below, &changed] {
        vfs.close(file).await.unwrap();
    }
}

#[tokio::test]
async fn a_saved_file_is_shown_as_the_server_has_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "1");
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.size("/a.txt").await, Some(1));
    assert_eq!(vfs.size("/b.txt").await, None);
    vfs.save("/a.txt", "12345").await.unwrap();
    vfs.save_new("/b.txt", "123").await.unwrap();
    assert_eq!(vfs.size("/a.txt").await, Some(5));
    assert_eq!(vfs.size("/b.txt").await, Some(3));
    let other = Mounted::of(&server);
    for p in ["/a.txt", "/b.txt"] {
        let (shown, there) = (vfs.stat(&path(p)).await, other.stat(&path(p)).await);
        assert_eq!(shown.unwrap(), there.unwrap(), "{p}");
    }
}

/// With the size of what was uploaded, programs would not read all of it.
#[tokio::test]
async fn a_file_that_the_server_has_changed_has_its_size_there() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = MockServer::start().await;
        server.set(|s| (s.put_creates, s.rewrite_turtle) = (put_creates, true));
        let vfs = Mounted::of(&server);
        for (p, content) in [("/a.ttl", "<a> <b> 1 ."), ("/b.txt", "a text")] {
            vfs.save_new(p, "").await.unwrap();
            vfs.save(p, content).await.unwrap();
            vfs.save(p, content).await.unwrap();
            let there = server.text(&format!("/alice{p}")).unwrap();
            assert!(there.ends_with(content));
            assert_eq!(vfs.size(p).await, Some(there.len() as u64), "{p}");
            let entries = vfs.read_dir(&path("/")).await.unwrap();
            let entry = entries.iter().find(|e| p.ends_with(&e.name)).unwrap();
            assert_eq!(entry.info.size, there.len() as u64, "{p}");
            assert_eq!(vfs.shown(p).await, there);
        }
        assert!(vfs.size("/a.ttl").await.unwrap() > 11, "it was changed");
    }
}

/// Once it is uploaded, it is not only here any more. But the server may have been asked before that.
#[tokio::test]
async fn a_file_that_is_uploaded_while_its_directory_is_listed_is_shown() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    server.put_file("/alice/other.txt", "other");
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/new.txt")).await.unwrap();
    vfs.write(&file, "x").await;
    // To list it takes a while, as the size of this one has to be asked for.
    server.set(|s| s.delay = Duration::from_millis(300));
    let listed = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.read_dir(&path("/")).await }
    });
    requested(&server, "HEAD /alice/other.txt").await;
    server.set(|s| s.delay = Duration::ZERO);
    vfs.close(&file).await.unwrap();
    let listed = listed.await.unwrap().unwrap();
    let names: Vec<_> = listed.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["new.txt", "other.txt"]);
}

/// A slow answer may tell how things were before the change.
#[tokio::test]
async fn an_answer_older_than_a_change_is_not_kept() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "1");
    let vfs = Mounted::of(&server);
    server.set(|s| s.delay = Duration::from_millis(300));
    let slow = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.stat(&path("/a.txt")).await }
    });
    requested(&server, "GET /alice/").await;
    server.set(|s| s.delay = Duration::ZERO);
    // Its directory is being listed, so saving it has to find another way than to wait for that.
    let file = vfs.open(path("/a.txt"));
    vfs.write(&file, "2345").await;
    vfs.close(&file).await.unwrap();
    slow.await.unwrap().unwrap();
    assert_eq!(vfs.size("/a.txt").await, Some(5));
}

// ---------------------------------------------------------------------- conflicts

#[tokio::test]
async fn what_someone_else_saved_meanwhile_is_not_overwritten() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "base");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/doc.txt"));
    vfs.write(&file, ", mine").await;
    let new = vfs.create(path("/new.txt")).await.unwrap();
    vfs.write(&new, "my new one").await;
    server.put_file("/alice/doc.txt", "theirs");
    server.put_file("/alice/new.txt", "their new1"); // as long as the other
    tokio::time::sleep(Duration::from_millis(2100)).await; // so that the directory is listed again

    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Changed));
    assert_eq!(kind(vfs.close(&new).await), Some(ErrorKind::Exists));
    assert_eq!(server.text("/alice/doc.txt").as_deref(), Some("theirs"));
    let new = server.text("/alice/new.txt");
    assert_eq!(new.as_deref(), Some("their new1"));
    assert_eq!(server.created(), [""; 0]);
    assert_eq!(vfs.shown("/doc.txt").await, "theirs");
    assert_eq!(vfs.shown("/new.txt").await, "their new1");
    let mut saved = vfs.saved();
    saved.sort();
    assert_eq!(saved, ["base, mine", "my new one"]);
    vfs.shut_down().await;
    assert_eq!(server.text("/alice/doc.txt").as_deref(), Some("theirs"));
    assert_eq!(vfs.saved().len(), 2);
}

/// Their changes would go nowhere if the file was given up then.
#[tokio::test]
async fn who_opens_a_file_during_a_conflict_does_not_lose_anything() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "base");
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.open(path("/doc.txt")));
    vfs.write(&file, ", mine").await;
    server.put_file("/alice/doc.txt", "theirs");
    server.set(|s| s.delay = Duration::from_millis(100));
    let closing = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.close(&file).await }
    });
    requested(&server, "PUT /alice/doc.txt").await;
    let second = vfs.open(path("/doc.txt"));
    assert_eq!(
        kind(closing.await.unwrap()),
        Some(ErrorKind::Changed),
        "the conflict is there"
    );
    assert_eq!(vfs.text(&second).await, "base, mine");
    vfs.write(&second, ", and more").await;
    assert_eq!(kind(vfs.close(&second).await), Some(ErrorKind::Changed));
    assert_eq!(vfs.saved().last().unwrap(), "base, mine, and more");
    assert_eq!(vfs.shown("/doc.txt").await, "theirs");
}

/// The upload succeeded, but its answer was lost: trying again finds the name taken, or another
/// version. There is nothing to settle, as the server has what it should have.
#[tokio::test]
async fn an_upload_whose_answer_was_lost_is_no_conflict() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        lose_answers(put_creates).await;
    }
}

async fn lose_answers(put_creates: PutCreates) {
    let server = MockServer::start().await;
    server.set(|s| s.put_creates = put_creates);
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "v1").await;
    // To the request that creates it.
    let refused = usize::from(put_creates == PutCreates::Nothing);
    server.fail_after(refused, Failure::Disconnect);
    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Io));
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("v1"));
    assert_eq!(vfs.saved(), ["v1"], "for now");
    drop(file);
    let started = Instant::now();
    while vfs.copies() > 0 || !vfs.saved().is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.created(), ["/alice/a.txt"]);

    let file = vfs.open(path("/a.txt"));
    for (more, content) in [(" and v2", "v1 and v2"), (", v3", "v1 and v2, v3")] {
        vfs.write(&file, more).await;
        server.fail_next(1, Failure::Disconnect);
        vfs.sync(&file).await.unwrap();
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some(content));
    }
    vfs.close(&file).await.unwrap();
    assert!(vfs.saved().is_empty());
}

/// Nor is it one if the server cannot be asked what it has.
#[tokio::test]
async fn what_cannot_be_compared_for_now_is_no_conflict() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "v1").await;
    let failed = || Some(Failure::Status(502));
    server.plan([
        None,                      // a `PUT`, which creates nothing
        Some(Failure::Disconnect), // the `POST`, which does
        None,                      // half a moment later the directory is listed, and has it
        failed(),                  // but it cannot be read
        None,
        failed(),
    ]);
    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Io));
    drop(file);
    let started = Instant::now();
    while vfs.copies() > 0 || !vfs.saved().is_empty() {
        assert!(started.elapsed() < PATIENCE, "{:?}", vfs.saved());
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(server.created(), ["/alice/a.txt"]);
    assert!(server.count("GET /alice/a.txt") > 1);
}

#[tokio::test]
async fn a_file_that_is_gone_is_not_replaced_by_an_empty_one() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "long content");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    let file = vfs.open(path("/a.txt"));
    server.remove("/alice/a.txt");
    let written = vfs.vfs.write(&file, Position::At(5), b"X").await;
    assert_eq!(written.unwrap_err().kind(), ErrorKind::NotFound);
    vfs.close(&file).await.unwrap();
    assert!(!server.exists("/alice/a.txt"));
}

// ---------------------------------------------------------------------- failures

#[tokio::test]
async fn a_failed_upload_is_kept_and_saved_until_it_succeeds() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(503));
    let failed = vfs.save_new("/docs.txt", "important").await;
    assert_eq!(kind(failed), Some(ErrorKind::Busy));
    assert!(!server.exists("/alice/docs.txt"));
    assert_eq!(vfs.shown("/docs.txt").await, "important");
    assert_eq!(vfs.size("/docs.txt").await, Some(9));
    assert_eq!(vfs.names("/").await, ["docs.txt"]);
    assert_eq!(vfs.saved(), ["important"], "once");

    // Changed again, and failed again.
    let file = vfs.open(path("/docs.txt"));
    vfs.write(&file, " edits").await;
    assert!(vfs.close(&file).await.is_err());
    assert_eq!(vfs.saved(), ["important", "important edits"]);

    server.set(|s| s.write_status = None);
    vfs.sync_all().await.unwrap();
    assert_eq!(vfs.shown("/docs.txt").await, "important edits");
    let text = server.text("/alice/docs.txt");
    assert_eq!(text.as_deref(), Some("important edits"));
    assert!(vfs.saved().is_empty(), "not needed any more");
    assert_eq!(server.created().len(), 1);
}

/// Virus scanners do, each time that a file has been closed.
#[tokio::test]
async fn who_only_reads_a_file_does_not_start_another_attempt() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(403));
    vfs.save_new("/a.txt", "a").await.unwrap_err();
    for _ in 0..5 {
        assert_eq!(vfs.shown("/a.txt").await, "a");
    }
    assert_eq!(server.count_method("POST"), 1);
    vfs.save("/a.txt", "b").await.unwrap_err();
    assert_eq!(server.count_method("POST"), 2, "a change does");
}

/// Whoever wrote them could not save them, as somebody else still had the file open.
#[tokio::test]
async fn changes_made_since_the_last_attempt_are_kept_too() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(403));
    vfs.save_new("/a.txt", "a").await.unwrap_err();
    let (reader, writer) = (vfs.open(path("/a.txt")), vfs.open(path("/a.txt")));
    vfs.write(&writer, " and b").await;
    vfs.close(&writer).await.unwrap_err();
    assert_eq!(vfs.saved(), ["a"]);
    vfs.close(&reader).await.unwrap_err();
    assert_eq!(vfs.saved(), ["a", "a and b"]);
}

/// Or the local copy would hide what others change from then on.
#[tokio::test]
async fn a_file_that_was_uploaded_after_all_is_not_kept() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(403));
    vfs.save_new("/a.txt", "mine").await.unwrap_err();
    server.set(|s| s.write_status = None);
    let reader = vfs.open(path("/a.txt"));
    vfs.sync(&reader).await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("mine"));
    vfs.close(&reader).await.unwrap();
    drop(reader);
    assert_eq!(vfs.copies(), 0);
    server.put_file("/alice/a.txt", "theirs");
    assert_eq!(vfs.shown("/a.txt").await, "theirs");
}

/// The other half of it: whoever has it open does not prevent one either.
#[tokio::test]
async fn an_attempt_that_is_due_while_a_file_is_open_is_made_when_it_is_closed() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    server.set(|s| s.write_status = Some(500));
    let failed = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&failed, "a").await;
    let reader = vfs.open(path("/a.txt"));
    vfs.close(&failed).await.unwrap_err();
    vfs.close(&reader).await.unwrap_err(); // the last one, so now it is kept
    let reader = vfs.open(path("/a.txt"));
    tokio::time::sleep(MOMENT * 3).await;
    assert_eq!(server.count_method("POST"), 2);
    server.set(|s| s.write_status = None);
    vfs.close(&reader).await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("a"));
}

#[tokio::test]
async fn an_upload_that_failed_for_now_is_tried_again_in_a_while() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    server.set(|s| s.write_status = Some(500));
    let failed = vfs.save_new("/a.txt", "a").await;
    assert_eq!(kind(failed), Some(ErrorKind::Io));
    let started = Instant::now();
    while server.count_method("POST") < 4 {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    let elapsed = started.elapsed();
    // After one moment, two and four, instead of one each time.
    assert!(elapsed >= MOMENT * 6, "{elapsed:?}");
    server.set(|s| s.write_status = None);
    arrives(&server, "/alice/a.txt", "a").await;
}

#[tokio::test]
async fn however_often_an_upload_fails_there_is_one_next_attempt() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT * 3);
    server.set(|s| s.write_status = Some(500));
    vfs.save_new("/a.txt", "a").await.unwrap_err();
    for _ in 0..2 {
        vfs.save("/a.txt", "a").await.unwrap_err();
    }
    assert_eq!(server.count_method("POST"), 3);
    server.set(|s| s.write_status = Some(403)); // not to be tried again by itself
    tokio::time::sleep(MOMENT * 15).await;
    assert_eq!(server.count_method("POST"), 4);
}

#[tokio::test]
async fn an_upload_that_is_not_allowed_waits_for_the_user() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, MOMENT, Duration::from_millis(5));
    server.set(|s| s.write_status = Some(403));
    let failed = vfs.save_new("/a.txt", "a").await;
    assert_eq!(kind(failed), Some(ErrorKind::Forbidden));
    tokio::time::sleep(MOMENT * 2).await;
    assert_eq!(server.count_method("POST"), 1);
    vfs.shut_down().await;
    assert_eq!(server.count_method("POST"), 2);
    assert_eq!(vfs.saved(), ["a"]);
}

#[tokio::test]
async fn shutting_down_uploads_what_is_left() {
    let server = MockServer::start().await;
    server.put_file("/alice/cleared.txt", "old");
    let vfs = Mounted::with(&server, LONG, LONG);
    let open = vfs.create(path("/open.txt")).await.unwrap();
    vfs.write(&open, "unsaved").await;
    vfs.truncate(&path("/cleared.txt"), 0).await.unwrap();
    server.set(|s| s.write_status = Some(503));
    assert!(vfs.save_new("/failed.txt", "failed").await.is_err());
    server.set(|s| s.write_status = None);
    vfs.shut_down().await;
    for (name, content) in [
        ("open.txt", "unsaved"),
        ("cleared.txt", ""),
        ("failed.txt", "failed"),
    ] {
        let text = server.text(&format!("/alice/{name}"));
        assert_eq!(text.as_deref(), Some(content), "{name}");
    }
    assert!(vfs.saved().is_empty());
}

/// Two programs can close a file at once, such as one that saved it and a virus scanner.
#[tokio::test]
async fn changes_are_saved_only_once() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "a").await;
    tokio::join!(vfs.save_changes(), vfs.save_changes());
    assert_eq!(vfs.saved(), ["a"]);
    vfs.sync(&file).await.unwrap();
    assert!(
        vfs.saved().is_empty(),
        "uploaded, though the file is still open"
    );
    vfs.close(&file).await.unwrap();
}

/// The system may end the program before a slow upload does.
#[tokio::test]
async fn changes_are_saved_before_the_last_attempt_to_upload_them() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let open = vfs.create(path("/open.txt")).await.unwrap();
    vfs.write(&open, "unsaved").await;
    server.fail_next(1, Failure::Stall);
    let shutting_down = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.shut_down().await }
    });
    requested(&server, "PUT /alice/open.txt").await;
    assert_eq!(vfs.saved(), ["unsaved"]);
    shutting_down.abort();
}

// ---------------------------------------------------------------------- deleting

#[tokio::test]
async fn a_file_deleted_while_it_is_open_does_not_come_back() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "old");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/f.txt"));
    let unread = vfs.open(path("/f.txt"));
    vfs.write(&file, " and new").await;
    vfs.remove_file(&path("/f.txt")).await.unwrap();
    assert_eq!(vfs.size("/f.txt").await, None);
    assert_eq!(vfs.names("/").await, [""; 0]);
    assert_eq!(vfs.text(&file).await, "old and new", "for who has it open");
    assert_eq!(vfs.info(&file).await.unwrap().size, 11);
    vfs.write(&file, "er").await;

    // Another with its name has nothing to do with it.
    vfs.save_new("/f.txt", "another").await.unwrap();
    vfs.close(&file).await.unwrap();
    vfs.close(&unread).await.unwrap();
    vfs.shut_down().await;
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("another"));
    assert_eq!(server.uploads("/alice/f.txt"), 1);
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn a_file_that_was_never_uploaded_can_be_deleted() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/scratch.tmp")).await.unwrap();
    vfs.write(&file, "x").await;
    vfs.remove_file(&path("/scratch.tmp")).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(server.count_method("POST"), 0);
    assert_eq!(vfs.size("/scratch.tmp").await, None);
    let missing = vfs.remove_file(&path("/scratch.tmp")).await;
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
}

#[tokio::test]
async fn a_file_deleted_during_its_upload_does_not_come_back() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = Arc::new(vfs.create(path("/f.txt")).await.unwrap());
    vfs.write(&file, "x").await;
    server.set(|s| s.read_pause = Duration::from_millis(200));
    let upload = tokio::spawn({
        let (vfs, file) = (vfs.vfs.clone(), file.clone());
        async move { vfs.close(&file).await }
    });
    requested(&server, "POST /alice/").await;
    vfs.remove_file(&path("/f.txt")).await.unwrap();
    upload.await.unwrap().unwrap();
    assert!(!server.exists("/alice/f.txt"));
    assert_eq!(vfs.names("/").await, [""; 0]);
}

#[tokio::test]
async fn a_file_that_cannot_be_deleted_stays() {
    let server = MockServer::start().await;
    server.put_file("/alice/f.txt", "old");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/f.txt"));
    vfs.write(&file, " and new").await;
    server.set(|s| s.delete_status = Some(403));
    let refused = vfs.remove_file(&path("/f.txt")).await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("old and new"));
}

#[tokio::test]
async fn only_an_empty_directory_is_deleted() {
    let server = MockServer::start().await;
    // Such a server would delete everything in it.
    server.set(|s| s.delete_members_too = true);
    server.put_file("/alice/d/x.txt", "x");
    let vfs = Mounted::of(&server);
    let d = path("/d");
    assert_eq!(kind(vfs.remove_dir(&d).await), Some(ErrorKind::NotEmpty));
    assert!(server.exists("/alice/d/x.txt"));
    vfs.remove_file(&path("/d/x.txt")).await.unwrap();
    let file = vfs.create(path("/d/new.txt")).await.unwrap();
    let refused = vfs.remove_dir(&d).await;
    assert_eq!(kind(refused), Some(ErrorKind::NotEmpty), "one not uploaded");
    vfs.remove_file(&path("/d/new.txt")).await.unwrap();
    vfs.close(&file).await.unwrap();
    vfs.check_empty(&d).await.unwrap();
    vfs.remove_dir(&d).await.unwrap();
    assert!(!server.exists("/alice/d/"));
    assert_eq!(vfs.names("/").await, [""; 0]);
}

// ---------------------------------------------------------------------- servers of different kinds

#[tokio::test]
async fn what_exists_is_not_created() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/f.txt", "f");
    let vfs = Mounted::of(&server);
    let open = vfs.create(path("/new.txt")).await.unwrap();
    for p in ["/d", "/d/f.txt", "/new.txt", "/"] {
        let refused = vfs.create(path(p)).await.map(|_| ());
        assert_eq!(kind(refused), Some(ErrorKind::Exists), "{p}");
        let refused = vfs.create_dir(&path(p)).await.map(|_| ());
        assert_eq!(kind(refused), Some(ErrorKind::Exists), "{p}");
    }
    vfs.close(&open).await.unwrap();
    assert_eq!(server.text("/alice/d/f.txt").as_deref(), Some("f"));
}

/// The usual life of a file, whatever its URL.
#[tokio::test]
async fn everyday_work_does_not_depend_on_the_urls() {
    for (flat, put_creates) in [
        (false, PutCreates::Nothing),
        (true, PutCreates::Nothing),
        (false, PutCreates::WhatIsAskedFor),
    ] {
        let server = MockServer::start().await;
        server.set(|s| (s.flat_ids, s.put_creates) = (flat, put_creates));
        let vfs = Mounted::of(&server);
        let docs = vfs.create_dir(&path("/docs")).await.unwrap();
        assert!(vfs.stat(&docs).await.unwrap().directory);
        vfs.save_new("/docs/a.txt", "alpha").await.unwrap();
        assert_eq!(vfs.names("/docs").await, ["a.txt"]);
        assert_eq!(vfs.shown("/docs/a.txt").await, "alpha");
        vfs.save("/docs/a.txt", "beta").await.unwrap();
        assert_eq!(vfs.shown("/docs/a.txt").await, "beta");
        vfs.remove_file(&path("/docs/a.txt")).await.unwrap();
        vfs.remove_dir(&docs).await.unwrap();
        assert_eq!(vfs.names("/").await, [""; 0]);
        let created = server.created();
        assert_eq!(created[1].starts_with("/id/"), flat, "{created:?}");
        assert!(created.iter().all(|url| !server.exists(url)));
    }
}

#[tokio::test]
async fn a_file_keeps_its_name_where_the_server_gives_it_another() {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/x.txt")).await.unwrap();
    let other = vfs.open(path("/x.txt"));
    vfs.write(&file, "x").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(other.path(), path("/x.txt"));
    assert_eq!(vfs.names("/").await, ["x.txt"]);
    assert_eq!(vfs.size("/x.txt-srv").await, None);
    vfs.write(&other, "y").await;
    assert_eq!(vfs.size("/x.txt").await, Some(2));
    vfs.close(&other).await.unwrap();
    assert_eq!(server.text("/alice/x.txt-srv").as_deref(), Some("xy"));
    assert_eq!(server.created()[0], "/alice/x.txt-srv");
    let directory = vfs.create_dir(&path("/d")).await.unwrap();
    assert_eq!(directory, path("/d"));
    assert!(server.exists("/alice/d-srv/"));
    vfs.shut_down().await;
    assert_eq!(Mounted::of(&server).names("/").await, ["d", "x.txt"]);
}
