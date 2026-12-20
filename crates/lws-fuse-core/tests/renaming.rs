//! Renaming through the filesystem, against the mock LWS server and without an operating system.

mod common;

use std::time::Duration;

use common::{LONG, MOMENT, Mounted, arrives, kind, path, requested};
use lws_fuse_core::vfs::Position;
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{Failure, MockServer, PutCreates};
use serde_json::json;

/// Long enough for something to happen while the server takes its time to answer.
const PAUSE: Duration = Duration::from_millis(60);

/// Renames something, replacing what is there, and returns the path that it has then.
async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<String> {
    let now = vfs.rename(&path(from), &path(to), true).await?;
    Ok(now.as_str().to_owned())
}

async fn moving_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.movable = vec!["DataResource", "Container"]);
    server
}

/// The requests that change something, in their order.
fn changes(server: &MockServer) -> Vec<String> {
    let requests = server.requests().into_iter();
    let changes = requests.filter(|r| !r.starts_with("GET ") && !r.starts_with("HEAD "));
    changes.collect()
}

/// The paths of all files that the filesystem shows, with their content.
async fn everything(vfs: &Mounted) -> Vec<String> {
    let (mut next, mut found) = (vec!["/".to_owned()], Vec::new());
    while let Some(directory) = next.pop() {
        for entry in vfs.read_dir(&path(&directory)).await.unwrap() {
            let there = format!("{}/{}", directory.trim_end_matches('/'), entry.name);
            if entry.info.directory {
                next.push(there);
            } else {
                let content = vfs.shown(&there).await;
                found.push(format!("{there}={content}"));
            }
        }
    }
    found.sort();
    found
}

// ---------------------------------------------------------------------- a file

#[tokio::test]
async fn a_file_is_copied_and_then_deleted() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = MockServer::start().await;
        server.set(|s| s.put_creates = put_creates);
        server.put_file("/alice/a.txt", "content");
        let vfs = Mounted::of(&server);
        assert_eq!(vfs.size("/a.txt").await, Some(7));
        assert_eq!(vfs.size("/b.ttl").await, None);
        assert_eq!(rename(&vfs, "/a.txt", "/b.ttl").await.unwrap(), "/b.ttl");
        let mut expected = vec!["GET /alice/", "GET /alice/a.txt", "PUT /alice/b.ttl"];
        if put_creates == PutCreates::Nothing {
            expected.push("POST /alice/");
        }
        expected.extend(["GET /alice/a.txt.desc", "DELETE /alice/a.txt"]);
        assert_eq!(server.requests(), expected);

        // At once, although both were looked at just before.
        assert_eq!(vfs.size("/a.txt").await, None);
        assert_eq!(vfs.size("/b.ttl").await, Some(7));
        assert_eq!(vfs.names("/").await, ["b.ttl"]);
        assert_eq!(vfs.shown("/b.ttl").await, "content");
        let media_type = server.media_type("/alice/b.ttl");
        assert_eq!(media_type.as_deref(), Some("text/turtle"), "guessed again");
        assert_eq!(vfs.copies(), 0);
    }
}

#[tokio::test]
async fn an_explicit_media_type_is_kept() {
    let server = MockServer::start().await;
    server.add_file("/alice/notes.txt", "/alice/", "# a", "text/markdown");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/notes.txt", "/notes.bak").await.unwrap();
    let media_type = server.media_type("/alice/notes.bak");
    assert_eq!(media_type.as_deref(), Some("text/markdown"));
}

/// As many editors save a file: it stays the same resource, and what it is.
#[tokio::test]
async fn a_file_that_replaces_another_only_replaces_its_content() {
    let server = MockServer::start().await;
    server.add_file("/alice/data", "/alice/", "<a> <b> 1 .", "text/turtle");
    let vfs = Mounted::of(&server);
    vfs.save_new("/data.tmp", "<a> <b> 2 .").await.unwrap();
    assert_eq!(rename(&vfs, "/data.tmp", "/data").await.unwrap(), "/data");
    let expected = [
        "PUT /alice/data.tmp",
        "POST /alice/",
        "PUT /alice/data",
        "DELETE /alice/data.tmp",
    ];
    assert_eq!(changes(&server), expected);
    assert_eq!(server.text("/alice/data").as_deref(), Some("<a> <b> 2 ."));
    let media_type = server.media_type("/alice/data");
    assert_eq!(media_type.as_deref(), Some("text/turtle"));
    assert_eq!(vfs.names("/").await, ["data"]);
}

/// As many editors save.
#[tokio::test]
async fn a_file_is_replaced_on_a_server_that_asks_which_version() {
    let server = MockServer::start().await;
    server.set(|s| s.versions_required = true);
    server.put_file("/alice/a.txt", "old");
    server.put_file("/alice/a.tmp", "new");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
    assert!(!server.exists("/alice/a.tmp"));
}

#[tokio::test]
async fn what_cannot_be_renamed_stays_as_it_is() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/x", "x");
    server.put_file("/alice/full/y", "y");
    server.put_file("/alice/f", "f");
    server.put_file("/alice/g", "g");
    server.mkdir("/alice/empty/");
    let vfs = Mounted::of(&server);
    for (from, to, replace, expected) in [
        ("/missing", "/new", true, ErrorKind::NotFound),
        ("/f", "/g", false, ErrorKind::Exists),
        ("/d", "/empty", false, ErrorKind::Exists),
        ("/f", "/d", false, ErrorKind::Exists),
        ("/f", "/empty", true, ErrorKind::IsDirectory),
        ("/f", "/", true, ErrorKind::IsDirectory),
        ("/d", "/f", true, ErrorKind::NotDirectory),
        ("/d", "/full", true, ErrorKind::NotEmpty),
        ("/d", "/", true, ErrorKind::NotEmpty),
        ("/d", "/d/inner", true, ErrorKind::Invalid),
        ("/", "/new", true, ErrorKind::Invalid),
        ("/f", "/missing/f", true, ErrorKind::NotFound),
        ("/d", "/missing/d", true, ErrorKind::NotFound),
    ] {
        let refused = vfs.rename(&path(from), &path(to), replace).await;
        let refused = kind(refused.map(drop));
        assert_eq!(refused, Some(expected), "{from} to {to}");
    }
    assert_eq!(changes(&server), [""; 0]);
    for same in ["/f", "/d"] {
        assert_eq!(rename(&vfs, same, same).await.unwrap(), same);
    }
    assert_eq!(changes(&server), [""; 0]);
    let expected = ["/d/x=x", "/f=f", "/full/y=y", "/g=g"];
    assert_eq!(everything(&vfs).await, expected);
}

#[tokio::test]
async fn a_name_that_the_server_does_not_take_is_kept_all_the_same() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/d/x.txt", "x");
    server.set(|s| s.rename_on_create = true);
    let vfs = Mounted::of(&server);
    let now = rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(now, "/b.txt");
    assert_eq!(vfs.size(&now).await, Some(1));
    assert_eq!(vfs.size("/b.txt-srv").await, None);
    assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
    let expected = ["/b.txt=a", "/e/x.txt=x"];
    assert_eq!(everything(&vfs).await, expected);
    assert_eq!(server.text("/alice/e-srv/x.txt-srv").as_deref(), Some("x"));
    vfs.shut_down().await;
    assert_eq!(everything(&Mounted::of(&server)).await, expected);
}

/// It must not be copied onto itself then, and deleted. Nothing has to be: it is only shown under that name.
#[tokio::test]
async fn a_file_can_be_given_the_name_that_the_server_is_giving_it() {
    let server = MockServer::start().await;
    server.set(|s| (s.rename_on_create, s.delay) = (true, PAUSE));
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "content").await;
    let (closed, renamed) = tokio::join!(vfs.close(&file), async {
        requested(&server, "POST /alice/").await;
        rename(&vfs, "/a.txt", "/a.txt-srv").await
    });
    closed.unwrap();
    assert_eq!(renamed.unwrap(), "/a.txt-srv");
    assert_eq!(changes(&server), ["PUT /alice/a.txt", "POST /alice/"]);
    assert_eq!(everything(&vfs).await, ["/a.txt-srv=content"]);
}

#[tokio::test]
async fn urls_that_do_not_mirror_the_hierarchy_make_no_difference() {
    let server = MockServer::start().await;
    server.set(|s| s.flat_ids = true);
    server.add("/id/7/d/", Some("/alice/"));
    server.add("/id/8/sub/", Some("/id/7/d/"));
    server.add_file("/id/9/x.txt", "/id/8/sub/", "x", "text/plain");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/d", "/e").await.unwrap();
    rename(&vfs, "/e/sub/x.txt", "/e/sub/y.txt").await.unwrap();
    rename(&vfs, "/e/sub/y.txt", "/y.txt").await.unwrap();
    assert_eq!(everything(&vfs).await, ["/y.txt=x"]);
    assert_eq!(vfs.names("/e").await, ["sub"]);
    assert!(!server.exists("/id/7/d/"));
}

// ---------------------------------------------------------------------- a file that is open

#[tokio::test]
async fn an_open_file_is_renamed_for_those_who_have_it_open() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "old");
    let vfs = Mounted::of(&server);
    vfs.size("/a.txt").await; // as systems do before they open a file
    let file = vfs.open(path("/a.txt"));
    let reader = vfs.open(path("/a.txt"));
    vfs.write(&file, " draft").await;
    rename(&vfs, "/a.txt", "/b.md").await.unwrap();
    assert_eq!(server.text("/alice/b.md").as_deref(), Some("old draft"));
    assert!(!server.exists("/alice/a.txt"));
    assert_eq!(file.path(), path("/b.md"));
    assert_eq!(server.count("GET /alice/a.txt"), 1, "there was a copy here");

    vfs.write(&file, " final").await;
    assert_eq!(vfs.text(&reader).await, "old draft final");
    assert_eq!(vfs.info(&reader).await.unwrap().size, 15);
    vfs.close(&file).await.unwrap();
    vfs.close(&reader).await.unwrap();
    let text = server.text("/alice/b.md");
    assert_eq!(text.as_deref(), Some("old draft final"));
    let media_type = server.media_type("/alice/b.md");
    assert_eq!(media_type.as_deref(), Some("text/markdown"));
    assert!(
        !server.exists("/alice/a.txt"),
        "the old name is not used again"
    );
    assert!(vfs.saved().is_empty());
    assert_eq!(vfs.names("/").await, ["b.md"]);
    drop((file, reader));
    assert_eq!(vfs.copies(), 0);
}

#[tokio::test]
async fn a_file_that_is_only_read_is_followed_too() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(vfs.text(&file).await, "content");
    assert_eq!(vfs.info(&file).await.unwrap().size, 7);
    vfs.write(&file, " and more").await;
    vfs.close(&file).await.unwrap();
    let text = server.text("/alice/b.txt");
    assert_eq!(text.as_deref(), Some("content and more"));
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn a_new_file_is_uploaded_to_where_it_is_by_then() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/a.tmp")).await.unwrap();
    vfs.write(&file, "content").await;
    rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
    assert_eq!(vfs.names("/").await, ["a.txt"]);
    assert_eq!(changes(&server), [""; 0]);
    vfs.close(&file).await.unwrap();
    assert_eq!(server.created(), ["/alice/a.txt"]);
    let media_type = server.media_type("/alice/a.txt");
    assert_eq!(media_type.as_deref(), Some("text/plain"));
    assert_eq!(changes(&server), ["PUT /alice/a.txt", "POST /alice/"]);

    // In the place of one that the server has.
    let file = vfs.create(path("/b.tmp")).await.unwrap();
    vfs.write(&file, "another").await;
    rename(&vfs, "/b.tmp", "/a.txt").await.unwrap();
    assert_eq!(vfs.shown("/a.txt").await, "another");
    vfs.close(&file).await.unwrap();
    assert_eq!(changes(&server)[2..], ["PUT /alice/a.txt"]);
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("another"));
}

/// It is uploaded a moment after it was closed, and may be renamed before that.
#[tokio::test]
async fn an_empty_file_is_uploaded_to_where_it_is_by_then() {
    let server = MockServer::start().await;
    let vfs = Mounted::with(&server, PAUSE, LONG);
    vfs.save_new("/a.txt", "").await.unwrap();
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    arrives(&server, "/alice/b.txt", "").await;
    assert_eq!(server.created(), ["/alice/b.txt"]);
}

#[tokio::test]
async fn a_new_file_cannot_be_moved_to_where_there_is_no_directory() {
    let server = MockServer::start().await;
    server.put_file("/alice/f", "f");
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/new")).await.unwrap();
    for (to, expected) in [
        ("/missing/new", ErrorKind::NotFound),
        ("/f/new", ErrorKind::NotDirectory),
    ] {
        let refused = kind(rename(&vfs, "/new", to).await.map(drop));
        assert_eq!(refused, Some(expected), "{to}");
    }
    vfs.write(&file, "still here").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/new").as_deref(), Some("still here"));
}

/// Nobody knows then whether the server has it, so it is looked for.
#[tokio::test]
async fn a_new_file_whose_upload_failed_can_be_renamed() {
    let server = MockServer::start().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(403));
    let refused = vfs.save_new("/a:b.txt", "content").await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert_eq!(vfs.saved(), ["content"]);
    server.set(|s| s.write_status = None);
    rename(&vfs, "/a:b.txt", "/ab.txt").await.unwrap();
    arrives(&server, "/alice/ab.txt", "content").await; // without being opened again
    assert_eq!(server.created(), ["/alice/ab.txt"]);

    // This one was uploaded, but the answer was lost.
    let file = vfs.create(path("/c.tmp")).await.unwrap();
    vfs.write(&file, "there").await;
    server.fail_after(0, Failure::Disconnect);
    assert_eq!(kind(vfs.sync(&file).await), Some(ErrorKind::Io));
    rename(&vfs, "/c.tmp", "/c.txt").await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(everything(&vfs).await, ["/ab.txt=content", "/c.txt=there"]);
    assert!(!server.exists("/alice/c.tmp"));
    assert!(vfs.saved().is_empty());
}

/// Otherwise it would hide what others change on the server from then on.
#[tokio::test]
async fn the_local_copy_of_a_file_that_nobody_has_open_is_not_kept() {
    let server = moving_server().await;
    server.mkdir("/alice/d/");
    for (from, to) in [("/a.txt", "/b.txt"), ("/c.txt", "/d/c.txt")] {
        server.put_file(&format!("/alice{from}"), "old");
        let vfs = Mounted::of(&server);
        server.set(|s| s.write_status = Some(403));
        assert!(vfs.save(from, "new").await.is_err());
        server.set(|s| s.write_status = None);
        assert_eq!(vfs.copies(), 1);
        rename(&vfs, from, to).await.unwrap();
        assert_eq!(vfs.copies(), 0, "{to}");
        assert_eq!(vfs.shown(to).await, "new");
    }
}

#[tokio::test]
async fn changes_to_a_file_that_has_been_replaced_are_not_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/target.txt", "old");
    let vfs = Mounted::of(&server);
    let stale = vfs.open(path("/target.txt"));
    vfs.write(&stale, " and stale").await;
    vfs.save_new("/target.txt.tmp", "new").await.unwrap();
    rename(&vfs, "/target.txt.tmp", "/target.txt")
        .await
        .unwrap();
    assert_eq!(vfs.text(&stale).await, "old and stale", "still theirs");
    vfs.write(&stale, "!").await;
    vfs.close(&stale).await.unwrap();
    assert_eq!(server.text("/alice/target.txt").as_deref(), Some("new"));
    assert_eq!(vfs.shown("/target.txt").await, "new");

    // Neither by one that only exists here, nor by one that does.
    let stale = vfs.open(path("/target.txt"));
    vfs.write(&stale, " and stale").await;
    let newer = vfs.create(path("/newer")).await.unwrap();
    vfs.write(&newer, "newer").await;
    rename(&vfs, "/newer", "/target.txt").await.unwrap();
    vfs.close(&stale).await.unwrap();
    assert_eq!(server.text("/alice/target.txt").as_deref(), Some("new"));
    vfs.close(&newer).await.unwrap();
    assert_eq!(server.text("/alice/target.txt").as_deref(), Some("newer"));
    assert!(vfs.saved().is_empty());
}

// ---------------------------------------------------------------------- at the same time

#[tokio::test]
async fn a_rename_waits_for_the_upload_under_way() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "old");
    server.put_file("/alice/b.txt", "old");
    let vfs = Mounted::of(&server);
    for (from, to, changed) in [
        ("/a.txt", "/c.txt", "/a.txt"),
        ("/c.txt", "/b.txt", "/b.txt"),
    ] {
        let file = vfs.open(path(changed));
        vfs.write(&file, " and new").await;
        server.set(|s| s.read_pause = PAUSE);
        let upload = format!("PUT /alice{changed}");
        let (closed, renamed) = tokio::join!(vfs.close(&file), async {
            requested(&server, &upload).await;
            server.set(|s| s.read_pause = Duration::ZERO);
            rename(&vfs, from, to).await
        });
        closed.unwrap();
        renamed.unwrap();
        assert_eq!(vfs.shown(to).await, "old and new", "{changed}");
        assert!(!server.exists(&format!("/alice{from}")));
    }
    assert_eq!(vfs.names("/").await, ["b.txt"]);
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn what_is_written_during_a_rename_is_uploaded_afterwards() {
    // Also if there is no local copy yet, and the first is one of the original.
    for before in ["", " two"] {
        let server = MockServer::start().await;
        server.put_file("/alice/a.txt", "one");
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/a.txt"));
        if !before.is_empty() {
            vfs.write(&file, before).await;
        }
        server.set(|s| s.delay = PAUSE);
        let (renamed, ()) = tokio::join!(rename(&vfs, "/a.txt", "/b.txt"), async {
            requested(&server, "POST /alice/").await;
            vfs.write(&file, " three").await;
        });
        renamed.unwrap();
        server.set(|s| s.delay = Duration::ZERO);
        vfs.close(&file).await.unwrap();
        let expected = format!("/b.txt=one{before} three");
        assert_eq!(everything(&vfs).await, [expected]);
        assert!(vfs.saved().is_empty());
    }
}

/// Waits until the server has deleted this, and has it answer at once from then on. That it was deleted
/// is not known here yet.
async fn deleted(server: &MockServer, url: &str) {
    while server.exists(url) {
        tokio::time::sleep(Duration::from_millis(1)).await;
    }
    server.set(|s| s.delay = Duration::ZERO);
}

#[tokio::test]
async fn an_open_file_can_be_read_and_changed_while_it_is_renamed() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let vfs = Mounted::of(&server);
    let (reader, writer) = (vfs.open(path("/a.txt")), vfs.open(path("/a.txt")));
    let late = vfs.open(path("/a.txt"));
    server.set(|s| s.delay = PAUSE);
    let (renamed, read, info, ()) = tokio::join!(
        rename(&vfs, "/a.txt", "/b.txt"),
        async {
            deleted(&server, "/alice/a.txt").await;
            vfs.text(&reader).await
        },
        async {
            deleted(&server, "/alice/a.txt").await;
            vfs.info(&late).await
        },
        async {
            deleted(&server, "/alice/a.txt").await;
            vfs.write(&writer, " and more").await;
        }
    );
    renamed.unwrap();
    assert_eq!(read, "content");
    assert_eq!(info.unwrap().size, 7);
    for file in [&reader, &writer, &late] {
        vfs.close(file).await.unwrap();
    }
    assert_eq!(everything(&vfs).await, ["/b.txt=content and more"]);
    assert!(vfs.saved().is_empty());
}

/// What was known of it before is too old by then.
#[tokio::test]
async fn an_open_file_can_be_looked_at_while_a_slow_server_renames_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    server.set(|s| s.delay = Duration::from_millis(1100));
    let (renamed, info) = tokio::join!(rename(&vfs, "/a.txt", "/b.txt"), async {
        deleted(&server, "/alice/a.txt").await;
        vfs.info(&file).await
    });
    renamed.unwrap();
    assert_eq!(info.unwrap().size, 7);
    vfs.close(&file).await.unwrap();
}

/// The version that it has got is not the one that its changes are uploaded to.
#[tokio::test]
async fn a_file_can_be_renamed_while_it_is_downloaded_to_be_changed() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.size("/a.txt").await, Some(7));
    let file = vfs.open(path("/a.txt"));
    server.set(|s| s.trickle = Some(PAUSE * 3));
    let ((), renamed) = tokio::join!(vfs.write(&file, " and more"), async {
        requested(&server, "GET /alice/a.txt").await;
        server.set(|s| s.trickle = None);
        rename(&vfs, "/a.txt", "/b.txt").await
    });
    renamed.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(everything(&vfs).await, ["/b.txt=content and more"]);
    assert!(vfs.saved().is_empty());
}

// ---------------------------------------------------------------------- what can go wrong

#[tokio::test]
async fn a_file_that_cannot_be_copied_stays_where_it_is() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    let vfs = Mounted::of(&server);
    server.set(|s| s.write_status = Some(507));
    let refused = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::NoSpace));
    server.set(|s| s.write_status = None);
    assert_eq!(server.count_method("DELETE"), 0);
    assert_eq!(everything(&vfs).await, ["/a.txt=content"]);
    assert_eq!(vfs.copies(), 0);
}

#[tokio::test]
async fn what_cannot_be_deleted_is_not_there_twice() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/d/sub/x.txt", "x");
    server.mkdir("/alice/empty/");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    for (from, to) in [("/a.txt", "/b.txt"), ("/d", "/e"), ("/empty", "/void")] {
        assert_eq!(vfs.stat(&path(from)).await.err().map(|e| e.kind()), None);
        server.refuse_delete(&format!("/alice{from}"));
        let refused = rename(&vfs, from, to).await.map(drop);
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden), "{from}");
    }
    assert_eq!(everything(&vfs).await, ["/a.txt=a", "/d/sub/x.txt=x"]);
    assert_eq!(vfs.names("/").await, ["a.txt", "d", "empty"]);
    assert_eq!(file.path(), path("/a.txt"));
    vfs.close(&file).await.unwrap();
}

/// What it has replaced is gone, so this has to stay.
#[tokio::test]
async fn a_copy_that_has_replaced_a_file_stays() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/b.txt", "b");
    let vfs = Mounted::of(&server);
    server.refuse_delete("/alice/a.txt");
    let refused = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert_eq!(everything(&vfs).await, ["/a.txt=a", "/b.txt=a"]);
}

/// The server may have deleted the original, so the copy must not be.
#[tokio::test]
async fn without_an_answer_to_the_deletion_the_copy_stays() {
    let server = MockServer::start().await;
    for name in ["a", "c", "e"] {
        server.put_file(&format!("/alice/{name}.txt"), name);
    }
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.size("/a.txt").await, Some(1));
    assert_eq!(vfs.size("/b.txt").await, None);
    server.fail_after(4, Failure::Status(500)); // one more, as the server first shows how it creates
    let failed = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
    assert_eq!(kind(failed), Some(ErrorKind::Io));
    assert_eq!(server.count("DELETE /alice/a.txt"), 1);
    assert_eq!(server.text("/alice/b.txt").as_deref(), Some("a"));
    assert_eq!(vfs.size("/b.txt").await, Some(1), "and it is shown at once");

    // An answer that is lost, but the next attempt tells.
    assert!(vfs.size("/c.txt").await.is_some());
    server.fail_after(3, Failure::Disconnect);
    rename(&vfs, "/c.txt", "/d.txt").await.unwrap();
    assert_eq!(server.count("DELETE /alice/c.txt"), 2);

    // Or the next attempt is refused, and says nothing about the first.
    assert!(vfs.size("/e.txt").await.is_some());
    server.set(|s| s.delay = PAUSE);
    server.fail_after(3, Failure::Disconnect);
    let (failed, ()) = tokio::join!(rename(&vfs, "/e.txt", "/f.txt"), async {
        requested(&server, "DELETE /alice/e.txt").await;
        deleted(&server, "/alice/e.txt").await;
        server.refuse_delete("/alice/e.txt");
    });
    assert_eq!(kind(failed.map(drop)), Some(ErrorKind::Forbidden));
    let expected = ["/a.txt=a", "/b.txt=a", "/d.txt=c", "/f.txt=e"];
    assert_eq!(everything(&vfs).await, expected);
}

/// Deleting it would lose the changes of whoever else has made them. Without a strong `ETag`, its date tells.
#[tokio::test]
async fn an_original_that_has_changed_since_it_was_copied_is_not_deleted() {
    for etags in ["strong", "weak", "none"] {
        let server = MockServer::start().await;
        server.set(|s| (s.weak_etags, s.no_etags) = (etags == "weak", etags == "none"));
        server.put_file("/alice/a.txt", "v1");
        let vfs = Mounted::of(&server);
        server.set(|s| s.delay = PAUSE);
        let (renamed, ()) = tokio::join!(rename(&vfs, "/a.txt", "/b.txt"), async {
            requested(&server, "POST /alice/").await;
            server.change("/alice/a.txt", "v2");
        });
        assert_eq!(kind(renamed.map(drop)), Some(ErrorKind::Changed), "{etags}");
        server.set(|s| s.delay = Duration::ZERO);
        assert_eq!(everything(&vfs).await, ["/a.txt=v2"], "{etags}");
    }
}

/// A local copy can be older than what the server has, and that is what is to be renamed.
#[tokio::test]
async fn what_the_server_has_is_renamed_and_not_an_older_local_copy() {
    let server = moving_server().await;
    server.mkdir("/alice/d/");
    for (from, to, name) in [
        ("/a.txt", "/b.txt", "b.txt"),
        ("/c.txt", "/d/c.txt", "c.txt"),
    ] {
        server.put_file(&format!("/alice{from}"), "v1");
        let vfs = Mounted::of(&server);
        let file = vfs.open(path(from));
        vfs.write(&file, " mine").await;
        vfs.sync(&file).await.unwrap();
        server.put_file(&format!("/alice{from}"), "v2, by someone else");
        rename(&vfs, from, to).await.unwrap();
        let directory = format!("/alice{}", &to[..to.len() - name.len()]);
        let there = server.member(&directory, name).unwrap();
        let text = server.text(&there);
        assert_eq!(text.as_deref(), Some("v2, by someone else"), "{to}");

        // What is changed in the old copy does not replace that.
        vfs.write(&file, " more").await;
        let refused = kind(vfs.close(&file).await);
        assert_eq!(refused, Some(ErrorKind::Changed), "{to}");
        assert_eq!(vfs.shown(to).await, "v2, by someone else");
        assert_eq!(vfs.saved(), ["v1 mine more"]);
    }
}

// ---------------------------------------------------------------------- a directory

#[tokio::test]
async fn a_directory_is_renamed_with_everything_in_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/a.txt", "a");
    server.put_file("/alice/d/sub/b.txt", "b");
    server.put_file("/alice/d/sub/deep/c.txt", "c");
    server.mkdir("/alice/d/empty/");
    server.put_file("/alice/da.txt", "not in it");
    let vfs = Mounted::of(&server);
    let changed = vfs.open(path("/d/sub/b.txt"));
    vfs.write(&changed, "B").await;
    let new = vfs.create(path("/d/sub/new.txt")).await.unwrap();
    vfs.write(&new, "new").await;
    let reader = vfs.open(path("/d/a.txt"));

    assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
    assert_eq!(server.text("/alice/e/sub/b.txt").as_deref(), Some("bB"));
    for gone in ["/alice/d/", "/alice/d/a.txt", "/alice/d/sub/new.txt"] {
        assert!(!server.exists(gone), "{gone}");
    }
    assert!(
        !server.exists("/alice/e/sub/new.txt"),
        "still being written"
    );
    assert_eq!(vfs.names("/e").await, ["a.txt", "empty", "sub"]);
    assert_eq!(vfs.names("/e/sub").await, ["b.txt", "deep", "new.txt"]);

    assert_eq!(vfs.text(&reader).await, "a");
    vfs.write(&changed, "B").await;
    vfs.write(&new, "!").await;
    for file in [&changed, &new, &reader] {
        vfs.close(file).await.unwrap();
    }
    let expected = [
        "/da.txt=not in it",
        "/e/a.txt=a",
        "/e/sub/b.txt=bBB",
        "/e/sub/deep/c.txt=c",
        "/e/sub/new.txt=new!",
    ];
    assert_eq!(everything(&vfs).await, expected);
    assert!(vfs.saved().is_empty());
    // Each directory after what was in it, and nothing as a whole.
    let deleted = changes(&server);
    let deleted: Vec<_> = deleted.iter().filter(|r| r.starts_with("DELETE")).collect();
    assert_eq!(deleted.len(), 7, "{deleted:?}");
    assert_eq!(deleted[6], "DELETE /alice/d/");
}

#[tokio::test]
async fn a_directory_can_take_the_place_of_an_empty_one() {
    let server = moving_server().await;
    server.put_file("/alice/d/a.txt", "a");
    server.mkdir("/alice/e/");
    server.mkdir("/alice/f/d/");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/d", "/e").await.unwrap();
    assert_eq!(server.created(), ["/alice/e/a.txt"]);
    rename(&vfs, "/e", "/d").await.unwrap();
    rename(&vfs, "/d", "/f/d").await.unwrap();
    assert_eq!(
        server.count_method("PATCH"),
        0,
        "or it would be there twice"
    );
    assert_eq!(everything(&vfs).await, ["/f/d/a.txt=a"]);
    assert_eq!(vfs.names("/").await, ["f"]);
}

/// A program can copy it and show how far it is, instead of seeming to hang.
#[tokio::test]
async fn a_directory_with_very_much_in_it_is_left_to_the_program() {
    let server = MockServer::start().await;
    for i in 0..999 {
        server.put_file(&format!("/alice/huge/f{i}"), "x");
    }
    server.mkdir("/alice/huge/sub/");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/huge", "/large").await.unwrap();
    assert_eq!(server.count_method("POST"), 1001);
    assert_eq!(server.count_method("DELETE"), 1001);
    let listed = server.count("GET /alice/large/");
    assert!(
        listed < 3,
        "not read again for each file, but {listed} times"
    );

    server.put_file("/alice/large/sub/one-more", "x");
    let refused = rename(&vfs, "/large", "/larger").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::CrossesDevices));
    assert_eq!(server.count_method("POST"), 1001);
}

#[tokio::test]
async fn files_are_copied_several_at_a_time() {
    let server = MockServer::start().await;
    for i in 0..16 {
        server.put_file(&format!("/alice/d/f{i}"), "x");
    }
    server.set(|s| s.delay = PAUSE);
    let vfs = Mounted::of(&server);
    let shared = vfs.vfs.clone(); // a task of its own, as on Linux
    let renaming = async move { shared.rename(&path("/d"), &path("/e"), true).await };
    tokio::spawn(renaming).await.unwrap().unwrap();
    let most = server.most_at_once();
    assert!((2..=8).contains(&most), "{most} requests at a time");
}

#[tokio::test]
async fn a_directory_of_which_not_all_can_be_copied_stays_whole() {
    let server = MockServer::start().await;
    for i in 0..40 {
        server.put_file(&format!("/alice/d/sub/f{i}"), "x");
    }
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.names("/d/sub").await.len(), 40);
    // The listings, the directories, and some of the files.
    server.fail_after(12, Failure::Status(507));
    let refused = rename(&vfs, "/d", "/e").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::NoSpace));
    let posts = server.count_method("POST");
    assert!((3..20).contains(&posts), "only those under way: {posts}");
    assert_eq!(vfs.names("/").await, ["d"], "nothing is left over");
    assert_eq!(vfs.names("/d/sub").await.len(), 40);
}

/// The server does not list what this user may not see. To delete the directory with everything in it
/// would delete that, too.
#[tokio::test]
async fn what_is_not_listed_is_not_deleted() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/a.txt", "a");
    server.put_file("/alice/d/hidden.txt", "hidden");
    let listed = json!({
        "@context": "https://www.w3.org/ns/lws/v1", "id": "/alice/d/", "type": "Container",
        "totalItems": 1, "items": [{"id": "/alice/d/a.txt", "type": "DataResource",
            "representations": [{"format": "text/plain", "size": 1}]}],
    });
    server.override_listing("/alice/d/", listed.to_string());
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/d/a.txt"));
    let refused = rename(&vfs, "/d", "/e").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::NotEmpty));
    let hidden = server.text("/alice/d/hidden.txt");
    assert_eq!(hidden.as_deref(), Some("hidden"));
    assert_eq!(server.text("/alice/e/a.txt").as_deref(), Some("a"));
    assert!(!server.exists("/alice/d/a.txt"));
    // Whoever has the file open goes on with the copy.
    assert_eq!(vfs.text(&file).await, "a");
    vfs.write(&file, "!").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/e/a.txt").as_deref(), Some("a!"));
}

// ---------------------------------------------------------------------- moved by the server

#[tokio::test]
async fn the_server_moves_a_file_to_another_directory() {
    for new_ids in [false, true] {
        let server = moving_server().await;
        server.set(|s| s.new_ids_on_move = new_ids);
        server.put_file("/alice/a/x.txt", "x");
        server.mkdir("/alice/b/");
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/a/x.txt"));
        vfs.write(&file, "X").await;
        rename(&vfs, "/a/x.txt", "/b/x.txt").await.unwrap();
        let expected = ["PUT /alice/a/x.txt", "PATCH /alice/a/x.txt.meta"];
        assert_eq!(changes(&server), expected, "saved first, and not copied");
        assert_eq!(vfs.names("/a").await, [""; 0]);
        assert_eq!(vfs.names("/b").await, ["x.txt"]);

        vfs.write(&file, "Y").await;
        vfs.close(&file).await.unwrap();
        assert_eq!(everything(&vfs).await, ["/b/x.txt=xXY"]);
        assert!(vfs.saved().is_empty(), "no conflict");
        let there = server.member("/alice/b/", "x.txt").unwrap();
        assert_eq!(there == "/alice/a/x.txt", !new_ids);
        assert_eq!(server.count_method("POST"), 0);
    }
}

/// The server leads whoever asks for the old URL to the new one, whatever they want there.
#[tokio::test]
async fn a_new_file_or_directory_can_have_the_name_of_one_that_the_server_has_moved() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = moving_server().await;
        server.set(|s| (s.new_ids_on_move, s.put_creates) = (true, put_creates));
        server.put_file("/alice/a.txt", "a");
        server.put_file("/alice/d/x", "x");
        server.mkdir("/alice/old/");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/old/a.txt").await.unwrap();
        rename(&vfs, "/d", "/old/d").await.unwrap();
        vfs.save_new("/a.txt", "new").await.unwrap();
        vfs.create_dir(&path("/d")).await.unwrap();
        let expected = ["/a.txt=new", "/old/a.txt=a", "/old/d/x=x"];
        assert_eq!(everything(&vfs).await, expected);
        assert_eq!(vfs.names("/").await, ["a.txt", "d", "old"]);
        assert!(vfs.saved().is_empty());
    }
}

#[tokio::test]
async fn the_server_moves_a_directory_whatever_is_in_it() {
    let server = moving_server().await;
    for i in 0..=1000 {
        server.put_file(&format!("/alice/huge/f{i}"), "x");
    }
    server.put_file("/alice/huge/sub/b.txt", "b");
    server.mkdir("/alice/e/");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/huge/sub/b.txt"));
    vfs.write(&file, "B").await;
    let new = vfs.create(path("/huge/new.txt")).await.unwrap();
    vfs.write(&new, "new").await;
    rename(&vfs, "/huge", "/e/huge").await.unwrap();
    let expected = ["PUT /alice/huge/sub/b.txt", "PATCH /alice/huge/.meta"];
    assert_eq!(changes(&server), expected);
    assert_eq!(vfs.shown("/e/huge/sub/b.txt").await, "bB");
    assert_eq!(vfs.names("/").await, ["e"]);

    vfs.write(&file, "B").await;
    vfs.close(&file).await.unwrap();
    vfs.close(&new).await.unwrap();
    assert_eq!(server.text("/alice/huge/sub/b.txt").as_deref(), Some("bBB"));
    assert_eq!(vfs.shown("/e/huge/new.txt").await, "new");
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn what_the_server_does_not_move_is_copied() {
    let server = moving_server().await;
    server.set(|s| s.movable = vec!["DataResource"]);
    server.put_file("/alice/a/x.txt", "x");
    server.put_file("/alice/b/z.txt", "old");
    server.put_file("/alice/d/y.txt", "y");
    server.put_file("/alice/a/z.txt", "new");
    let vfs = Mounted::of(&server);
    for (from, to) in [
        ("/a/x.txt", "/b/y.txt"), // another name, too
        ("/b/y.txt", "/b/x.txt"), // only another name
        ("/d", "/b/d"),           // a directory
        ("/a/z.txt", "/b/z.txt"), // in the place of another file
    ] {
        rename(&vfs, from, to).await.unwrap();
    }
    assert_eq!(server.count_method("PATCH"), 0);
    let expected = ["/b/d/y.txt=y", "/b/x.txt=x", "/b/z.txt=new"];
    assert_eq!(everything(&vfs).await, expected);

    // It says that it would, but does not.
    server.set(|s| s.move_status = Some(409));
    rename(&vfs, "/b/x.txt", "/a/x.txt").await.unwrap();
    assert_eq!(server.count_method("PATCH"), 1);
    assert_eq!(vfs.shown("/a/x.txt").await, "x");
    assert_eq!(vfs.names("/b").await, ["d", "z.txt"]);

    // It may not be done.
    server.set(|s| s.move_status = Some(403));
    let refused = rename(&vfs, "/a/x.txt", "/b/x.txt").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert_eq!(vfs.names("/a").await, ["x.txt"]);
}

/// A handle at the place where it is moved to can be left of a file that is gone.
#[tokio::test]
async fn a_file_is_not_taken_for_one_that_was_there_before() {
    let server = moving_server().await;
    server.put_file("/alice/a/x.txt", "x");
    server.put_file("/alice/b/x.txt", "old");
    let vfs = Mounted::of(&server);
    let left = vfs.open(path("/b/x.txt"));
    let file = vfs.open(path("/a/x.txt"));
    server.remove("/alice/b/x.txt"); // by someone else
    rename(&vfs, "/a/x.txt", "/b/x.txt").await.unwrap();
    let written = vfs.vfs.write(&left, Position::End, b"stale").await;
    assert_eq!(kind(written.map(drop)), Some(ErrorKind::NotFound));
    vfs.write(&file, "!").await;
    for file in [&left, &file] {
        vfs.close(file).await.unwrap();
    }
    assert_eq!(vfs.shown("/b/x.txt").await, "x!");
}

/// The upload of an empty file waits for a moment, and what is renamed meanwhile is uploaded then.
#[tokio::test]
async fn a_file_that_waits_to_be_uploaded_moves_with_its_directory() {
    let server = moving_server().await;
    server.mkdir("/alice/a/");
    server.mkdir("/alice/b/");
    let vfs = Mounted::with(&server, MOMENT * 3, LONG);
    vfs.save_new("/a/__init__.py", "").await.unwrap();
    rename(&vfs, "/a", "/b/a").await.unwrap();
    rename(&vfs, "/b/a", "/c").await.unwrap();
    arrives(&server, "/alice/c/__init__.py", "").await;
    assert_eq!(
        server.count_method("POST"),
        2,
        "the directory, and the file"
    );
}
