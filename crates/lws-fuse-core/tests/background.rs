//! Renaming something that takes long, for a system that does not wait for it, against the mock LWS server.

mod common;

use std::time::{Duration, Instant};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path, requested};
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{Failure, MockServer};

/// How long the system waits here.
const SOON: Duration = Duration::from_millis(20);

async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<String> {
    let now = vfs
        .rename_within(SOON, &path(from), &path(to), false)
        .await?;
    Ok(now.as_str().to_owned())
}

/// Waits until all renames are done on the server, too.
async fn ended(server: &MockServer, gone: &str) {
    let started = Instant::now();
    while server.exists(gone) {
        assert!(started.elapsed() < PATIENCE, "{gone} is still there");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A server that takes this long for each answer.
fn slow(server: &MockServer, delay: Duration) {
    server.set(|s| s.delay = delay);
}

/// The names in a directory, with the sizes of the files.
async fn shown(vfs: &Mounted, directory: &str) -> Vec<String> {
    let entries = vfs.read_dir(&path(directory)).await.unwrap();
    let show = |e: lws_fuse_core::vfs::Entry| match e.info.directory {
        true => format!("{}/", e.name),
        false => format!("{} {}", e.name, e.info.size),
    };
    entries.into_iter().map(show).collect()
}

#[tokio::test]
async fn what_is_quick_is_done_before_the_answer() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/b.txt", "b");
    let vfs = Mounted::of(&server);
    let renamed = |from: &'static str, to: &'static str| {
        let vfs = vfs.vfs.clone();
        async move {
            vfs.rename_within(PATIENCE, &path(from), &path(to), false)
                .await
        }
    };
    assert_eq!(renamed("/a.txt", "/c.txt").await.unwrap(), path("/c.txt"));
    assert!(!server.exists("/alice/a.txt"));
    let refused = renamed("/c.txt", "/b.txt").await;
    assert_eq!(kind(refused.map(drop)), Some(ErrorKind::Exists));
    server.refuse_delete("/alice/c.txt");
    let refused = renamed("/c.txt", "/d.txt").await;
    assert_eq!(kind(refused.map(drop)), Some(ErrorKind::Forbidden));
    assert_eq!(vfs.names("/").await, ["b.txt", "c.txt"]);
}

#[tokio::test]
async fn a_file_that_is_still_being_copied_looks_renamed() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/a.txt", "content");
    server.put_file("/alice/e/z.txt", "z");
    let vfs = Mounted::of(&server);
    vfs.names("/d").await;
    slow(&server, MOMENT);
    assert_eq!(
        rename(&vfs, "/d/a.txt", "/e/b.txt").await.unwrap(),
        "/e/b.txt"
    );
    assert!(server.exists("/alice/d/a.txt") && !server.exists("/alice/e/b.txt"));
    assert_eq!(shown(&vfs, "/d").await, [""; 0]);
    assert_eq!(shown(&vfs, "/e").await, ["b.txt 7", "z.txt 1"]);
    assert_eq!(vfs.size("/d/a.txt").await, None);
    assert_eq!(vfs.size("/e/b.txt").await, Some(7));
    let file = vfs.open(path("/e/b.txt"));
    assert_eq!(vfs.path_of(&file), path("/e/b.txt"));
    assert_eq!(vfs.text(&file).await, "content");
    ended(&server, "/alice/d/a.txt").await;
    slow(&server, Duration::ZERO);
    // All the time, and afterwards.
    loop {
        assert_eq!(vfs.text(&file).await, "content");
        assert_eq!(shown(&vfs, "/d").await, [""; 0]);
        assert_eq!(shown(&vfs, "/e").await, ["b.txt 7", "z.txt 1"]);
        assert_eq!(vfs.path_of(&file), path("/e/b.txt"));
        if file.path() == path("/e/b.txt") {
            break;
        }
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/e/b.txt").as_deref(), Some("content"));
}

/// Whenever somebody looks, the directory is there once, with everything in it.
#[tokio::test(flavor = "multi_thread")]
async fn a_directory_always_looks_complete_while_it_is_copied() {
    let server = MockServer::start().await;
    for i in 0..30 {
        server.put_file(&format!("/alice/old/sub/f{i:02}"), "x");
    }
    server.put_file("/alice/old/a.txt", "a");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    slow(&server, Duration::from_millis(10));
    assert_eq!(rename(&vfs, "/old", "/new").await.unwrap(), "/new");
    let mut looked = 0;
    while server.exists("/alice/old/") {
        assert_eq!(vfs.names("/").await, ["new"]);
        assert_eq!(shown(&vfs, "/new").await, ["a.txt 1", "sub/"]);
        assert_eq!(vfs.names("/new/sub").await.len(), 30);
        for p in ["/new/a.txt", "/new/sub/f00", "/new/sub/f29"] {
            assert_eq!(vfs.size(p).await, Some(1), "{p}, after {looked} times");
        }
        assert_eq!(vfs.size("/old/a.txt").await, None);
        assert_eq!(vfs.size("/new/sub/nothing").await, None);
        looked += 1;
    }
    assert!(looked > 3, "{looked}");
    assert_eq!(vfs.names("/").await, ["new"]);
    assert_eq!(vfs.names("/new/sub").await.len(), 30);
    assert_eq!(server.text("/alice/new/sub/f07").as_deref(), Some("x"));
}

/// Nothing of that waits for the rename, as everything else on the drive would wait with it.
#[tokio::test]
async fn files_can_be_changed_and_created_meanwhile() {
    let server = MockServer::start().await;
    for name in ["a.txt", "b.txt", "sub/c.txt"] {
        server.put_file(&format!("/alice/old/{name}"), "v1");
    }
    let vfs = Mounted::of(&server);
    vfs.names("/old").await;
    vfs.names("/old/sub").await;
    slow(&server, MOMENT);
    rename(&vfs, "/old", "/new").await.unwrap();
    let started = Instant::now();
    vfs.save("/new/a.txt", "v2").await.unwrap();
    let file = vfs.open(path("/new/sub/c.txt"));
    vfs.write(&file, ", and more").await;
    vfs.close(&file).await.unwrap();
    vfs.save_new("/new/d.txt", "new").await.unwrap();
    vfs.save_new("/new/sub/e.txt", "new, too").await.unwrap();
    let exists = vfs.create(path("/new/b.txt")).await;
    assert_eq!(kind(exists.map(drop)), Some(ErrorKind::Exists));
    assert!(started.elapsed() < MOMENT * 8, "{:?}", started.elapsed());
    assert!(server.exists("/alice/old/"), "it is too quick");
    let expected = ["a.txt 2", "b.txt 2", "d.txt 3", "sub/"];
    assert_eq!(shown(&vfs, "/new").await, expected);
    assert_eq!(vfs.size("/new/sub/c.txt").await, Some(12));

    slow(&server, Duration::ZERO);
    ended(&server, "/alice/old/").await;
    for (name, content) in [
        ("a.txt", "v2"),
        ("b.txt", "v1"),
        ("d.txt", "new"),
        ("sub/c.txt", "v1, and more"),
        ("sub/e.txt", "new, too"),
    ] {
        arrives(&server, &format!("/alice/new/{name}"), content).await;
    }
    assert_eq!(shown(&vfs, "/new").await, expected);
    assert!(vfs.saved().is_empty());
}

/// Once everything is copied, there is no reason to wait any longer, although the originals still are to be
/// deleted.
#[tokio::test]
async fn changes_are_uploaded_as_soon_as_everything_is_copied() {
    let server = MockServer::start().await;
    for i in 0..40 {
        server.put_file(&format!("/alice/old/f{i}"), "x");
    }
    let vfs = Mounted::of(&server);
    vfs.names("/old").await;
    slow(&server, MOMENT / 2);
    rename(&vfs, "/old", "/new").await.unwrap();
    vfs.save_new("/new/note", "a note").await.unwrap();
    arrives(&server, "/alice/new/note", "a note").await;
    assert!(server.exists("/alice/old/"));
}

/// The first original has been deleted, but nobody has been told that yet.
#[tokio::test]
async fn what_is_just_being_deleted_is_found_in_its_new_place() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true); // so that each file is asked for
    server.put_file("/alice/old/a.txt", "a");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    slow(&server, MOMENT);
    rename(&vfs, "/old", "/new").await.unwrap();
    requested(&server, "DELETE /alice/old/a.txt").await;
    assert_eq!(vfs.size("/new/a.txt").await, Some(1));
}

/// The server chooses the name of a new file, and tells it only once it has been uploaded.
#[tokio::test]
async fn an_upload_that_gives_the_original_another_name_is_followed() {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "content").await;
    slow(&server, MOMENT);
    let closing = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.close(&file).await }
    });
    requested(&server, "POST /alice/").await;
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    let started = Instant::now();
    while server.member("/alice/", "b.txt-srv").is_none() {
        assert_eq!(vfs.size("/b.txt").await, Some(7));
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    closing.await.unwrap().unwrap();
    ended(&server, "/alice/a.txt-srv").await;
    assert_eq!(server.text("/alice/b.txt-srv").as_deref(), Some("content"));
}

/// Otherwise the server would not have it yet, or it would come back.
#[tokio::test]
async fn what_is_deleted_or_added_meanwhile_waits_until_it_is_copied() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    for name in ["old/x.txt", "old/y.txt", "gone/z.txt"] {
        server.put_file(&format!("/alice/{name}"), "x");
    }
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    slow(&server, MOMENT / 2);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    vfs.remove_file(&path("/b.txt")).await.unwrap();
    rename(&vfs, "/old", "/new").await.unwrap();
    vfs.remove_file(&path("/new/x.txt")).await.unwrap();
    rename(&vfs, "/gone", "/going").await.unwrap();
    let inside = vfs.create_dir(&path("/going/sub")).await;
    assert_eq!(inside.unwrap(), path("/going/sub"));
    rename(&vfs, "/new", "/newer").await.unwrap();
    vfs.remove_file(&path("/newer/y.txt")).await.unwrap();
    vfs.remove_dir(&path("/newer")).await.unwrap();
    slow(&server, Duration::ZERO);
    let fresh = Mounted::of(&server);
    assert_eq!(fresh.names("/").await, ["going"]);
    assert_eq!(fresh.names("/going").await, ["sub", "z.txt"]);
}

/// Many programs save a file by giving the old one another name first.
#[tokio::test]
async fn what_needs_the_old_name_waits() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc", "v1");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    slow(&server, MOMENT);
    rename(&vfs, "/doc", "/doc.bak").await.unwrap();
    let new = vfs.create(path("/doc")).await.unwrap();
    assert!(!server.exists("/alice/doc"), "it had to be free");
    vfs.write(&new, "v2").await;
    slow(&server, Duration::ZERO);
    vfs.close(&new).await.unwrap();
    assert_eq!(shown(&vfs, "/").await, ["doc 2", "doc.bak 2"]);
    assert_eq!(server.text("/alice/doc").as_deref(), Some("v2"));
    assert_eq!(server.text("/alice/doc.bak").as_deref(), Some("v1"));
}

/// But of what has nothing to do with it, nothing waits.
#[tokio::test]
async fn other_things_can_be_renamed_meanwhile() {
    let server = MockServer::start().await;
    server.put_file("/alice/long", "long");
    server.put_file("/alice/short", "short");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    server.fail_next(1, Failure::Stall);
    rename(&vfs, "/long", "/longer").await.unwrap();
    let (from, to) = (path("/short"), path("/shorter"));
    let quick = vfs.rename_within(PATIENCE, &from, &to, false).await;
    assert_eq!(quick.unwrap(), to);
    assert!(server.exists("/alice/shorter") && server.exists("/alice/long"));
    assert_eq!(shown(&vfs, "/").await, ["longer 4", "shorter 5"]);
    // This has to do with it.
    let again = rename(&vfs, "/longer", "/longest");
    let waiting = tokio::time::timeout(MOMENT, again).await;
    assert!(waiting.is_err());
}

#[tokio::test]
async fn what_is_refused_in_the_end_has_its_old_name_again() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/d/x.txt", "x");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    vfs.names("/d").await;
    slow(&server, MOMENT);
    server.set(|s| s.write_status = Some(403));
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    rename(&vfs, "/d", "/e").await.unwrap();
    assert_eq!(vfs.names("/").await, ["b.txt", "e"]);
    let file = vfs.open(path("/b.txt"));
    let started = Instant::now();
    while vfs.size("/a.txt").await.is_none() || vfs.size("/d/x.txt").await.is_none() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    slow(&server, Duration::ZERO);
    assert_eq!(vfs.names("/").await, ["a.txt", "d"]);
    assert_eq!(vfs.path_of(&file), path("/a.txt"));
    assert_eq!(vfs.text(&file).await, "a");
}

/// It was copied, but cannot be deleted. Nobody can be told any more, so it is not there twice.
#[tokio::test]
async fn what_cannot_be_deleted_then_is_not_there_twice_either() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/d/x.txt", "x");
    let vfs = Mounted::of(&server);
    vfs.names("/").await;
    vfs.names("/d").await;
    slow(&server, MOMENT / 2);
    for (from, to) in [("/a.txt", "/b.txt"), ("/d", "/e")] {
        server.refuse_delete(&format!("/alice{from}"));
        rename(&vfs, from, to).await.unwrap();
        assert_eq!(
            vfs.stat(&path(from)).await.err().map(|e| e.kind()),
            Some(ErrorKind::NotFound)
        );
        let started = Instant::now();
        while vfs.stat(&path(from)).await.is_err() {
            assert!(started.elapsed() < PATIENCE);
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
    }
    assert_eq!(vfs.names("/").await, ["a.txt", "d"]);
    let fresh = Mounted::of(&server);
    assert_eq!(fresh.names("/").await, ["a.txt", "d"]);
}

/// Without a connection, say. Whoever asked for it thinks that it is done.
#[tokio::test]
async fn what_fails_for_now_is_tried_again() {
    for lost in [false, true] {
        let server = MockServer::start().await;
        server.put_file("/alice/a.txt", "a");
        for name in ["x.txt", "sub/y.txt"] {
            server.put_file(&format!("/alice/d/{name}"), name);
        }
        let vfs = Mounted::with(&server, MOMENT, SOON / 10);
        vfs.names("/").await;
        vfs.names("/d").await;
        vfs.names("/d/sub").await;
        slow(&server, MOMENT);
        // Every other request, whatever it is for.
        let failure = if lost {
            Failure::Disconnect
        } else {
            Failure::Status(502)
        };
        server.plan([None, Some(failure)].into_iter().cycle().take(24));
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        slow(&server, Duration::ZERO);
        ended(&server, "/alice/a.txt").await;
        ended(&server, "/alice/d/").await;
        server.plan([]);
        assert_eq!(vfs.names("/").await, ["b.txt", "e"], "lost answers: {lost}");
        let fresh = Mounted::of(&server);
        assert_eq!(fresh.names("/").await, ["b.txt", "e"]);
        assert_eq!(fresh.names("/e").await, ["sub", "x.txt"]);
        assert_eq!(fresh.shown("/b.txt").await, "a");
        assert_eq!(fresh.shown("/e/x.txt").await, "x.txt");
        assert_eq!(fresh.shown("/e/sub/y.txt").await, "sub/y.txt");
    }
}

#[tokio::test]
async fn the_end_waits_for_a_rename_but_not_for_a_server_that_is_away() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    let vfs = Mounted::with(&server, MOMENT, LONG);
    vfs.names("/").await;
    slow(&server, MOMENT);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    vfs.shut_down().await;
    assert!(server.exists("/alice/b.txt") && !server.exists("/alice/a.txt"));

    let vfs = Mounted::with(&server, MOMENT, LONG);
    vfs.names("/").await;
    server.set(|s| s.write_status = Some(502));
    let before = server.count_method("PUT");
    rename(&vfs, "/b.txt", "/c.txt").await.unwrap();
    while server.count_method("PUT") == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    tokio::time::sleep(MOMENT * 2).await; // now it waits for an hour
    assert_eq!(vfs.names("/").await, ["c.txt"]);
    let started = Instant::now();
    vfs.shut_down().await;
    assert!(started.elapsed() < PATIENCE);
    assert_eq!(vfs.names("/").await, ["b.txt"]);
    requested(&server, "GET /alice/b.txt").await;
}
