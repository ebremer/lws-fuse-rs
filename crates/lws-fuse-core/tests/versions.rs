//! Telling versions apart where a server has no strong `ETag`s, and while a file is read, against the mock LWS
//! server.

mod common;

use std::time::{Duration, SystemTime};

use common::{MOMENT, Mounted, path, requested};
use lws_client::Url;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::storage::{Expected, Options, Storage};
use lws_mock::MockServer;

/// The kinds of servers, by what they say about the version of a file.
async fn servers() -> [(&'static str, MockServer); 3] {
    let (strong, weak, none) = tokio::join!(
        MockServer::start(),
        MockServer::start(),
        MockServer::start()
    );
    weak.set(|s| s.weak_etags = true);
    none.set(|s| s.no_etags = true);
    [("strong", strong), ("weak", weak), ("dated", none)]
}

fn storage_of(server: &MockServer) -> Storage {
    let options = Options {
        backoff: Duration::from_millis(10),
        ..Options::default()
    };
    Storage::at(Url::parse(&server.root()).unwrap(), None, options).unwrap()
}

/// When the files that the tests add to the mock were last modified: 1 January 2025.
fn new_year() -> SystemTime {
    SystemTime::UNIX_EPOCH + Duration::from_secs(1_735_689_600)
}

// ---------------------------------------------------------------------- changing

#[tokio::test]
async fn without_a_strong_etag_a_change_needs_the_date_of_the_version() {
    for (kind, server) in servers().await {
        if kind == "strong" {
            continue;
        }
        server.put_file("/alice/a.txt", "old");
        let storage = storage_of(&server);
        let local = tempfile::NamedTempFile::new().unwrap();
        std::fs::write(local.path(), "mine").unwrap();
        let at = Expected::Dated(new_year());
        let a = path("/a.txt");
        let stored = storage.upload(&a, local.path(), "text/plain", &at).await;
        let stored = stored.unwrap();
        assert_eq!(
            server.text("/alice/a.txt").as_deref(),
            Some("mine"),
            "{kind}"
        );
        assert!(stored.modified.is_some(), "{kind}");
        // It was asked for the date before, as the server may not look at it. With a weak ETag and a date the answer
        // says which version it has now. Without an ETag it may have one for a `HEAD`, as LWS only wants it there.
        let asked = if kind == "weak" { 1 } else { 2 };
        assert_eq!(server.count("HEAD /alice/a.txt"), asked, "{kind}");
        let now = Expected::of(stored.etag.as_deref(), stored.modified);
        assert!(matches!(now, Expected::Dated(_)), "{kind}: {now:?}");

        server.change("/alice/a.txt", "theirs");
        let refused = storage.upload(&a, local.path(), "text/plain", &now).await;
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        let refused = storage.delete_version(&a, &now).await;
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        assert_eq!(
            server.text("/alice/a.txt").as_deref(),
            Some("theirs"),
            "{kind}"
        );
    }
}

/// The server is told, too, as somebody else can change the file after it has been asked.
#[tokio::test]
async fn the_date_goes_with_the_change() {
    let server = MockServer::start().await;
    server.set(|s| s.weak_etags = true);
    server.put_file("/alice/a.txt", "old");
    let storage = storage_of(&server);
    storage.stat(&path("/a.txt")).await.unwrap();
    server.set(|s| s.delay = MOMENT);
    let local = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(local.path(), "mine").unwrap();
    let at = Expected::Dated(new_year());
    let a = path("/a.txt");
    let (uploaded, ()) = tokio::join!(storage.upload(&a, local.path(), "text/plain", &at), async {
        requested(&server, "HEAD /alice/a.txt").await;
        server.change("/alice/a.txt", "theirs"); // while the answer is on its way
    });
    assert_eq!(uploaded.unwrap_err().kind(), ErrorKind::Changed);
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("theirs"));
    assert_eq!(server.count("PUT /alice/a.txt"), 1, "refused by the server");
}

#[tokio::test]
async fn without_a_strong_etag_a_change_by_somebody_else_is_not_overwritten() {
    for (kind, server) in servers().await {
        server.put_file("/alice/a.txt", "old");
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/a.txt"));
        vfs.write(&file, "+mine").await;
        server.change("/alice/a.txt", "theirs");
        let closed = vfs.close(&file).await;
        assert_eq!(closed.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        assert_eq!(
            server.text("/alice/a.txt").as_deref(),
            Some("theirs"),
            "{kind}"
        );
        assert_eq!(vfs.saved(), ["old+mine"], "{kind}");

        // What it has uploaded itself, it knows the version of.
        vfs.save("/a.txt", "first").await.unwrap();
        vfs.save("/a.txt", "second").await.unwrap();
        assert_eq!(
            server.text("/alice/a.txt").as_deref(),
            Some("second"),
            "{kind}"
        );
        let file = vfs.open(path("/a.txt"));
        vfs.write(&file, "!").await;
        server.change("/alice/a.txt", "theirs again");
        assert!(vfs.close(&file).await.is_err(), "{kind}");
        let text = server.text("/alice/a.txt");
        assert_eq!(text.as_deref(), Some("theirs again"), "{kind}");
    }
}

/// What a program goes on writing after an upload is for the version that it has uploaded.
#[tokio::test]
async fn a_file_that_stays_open_knows_the_version_that_it_has_uploaded() {
    for (kind, server) in servers().await {
        server.put_file("/alice/a.txt", "old");
        let vfs = Mounted::of(&server);
        for (p, new) in [("/a.txt", false), ("/new.txt", true)] {
            let file = if new {
                vfs.create(path(p)).await.unwrap()
            } else {
                vfs.open(path(p))
            };
            vfs.write(&file, "+1").await;
            vfs.sync(&file).await.unwrap();
            server.change(&format!("/alice{p}"), "theirs");
            vfs.write(&file, "+2").await;
            let closed = vfs.close(&file).await;
            assert_eq!(closed.unwrap_err().kind(), ErrorKind::Changed, "{kind} {p}");
            let text = server.text(&format!("/alice{p}"));
            assert_eq!(text.as_deref(), Some("theirs"), "{kind} {p}");
        }
    }
}

/// Such as `lws-server`, which would refuse an upload that does not say which version it replaces.
#[tokio::test]
async fn a_server_that_asks_which_version_is_told_the_date() {
    let server = MockServer::start().await;
    server.set(|s| (s.weak_etags, s.versions_required) = (true, true));
    server.put_file("/alice/a.txt", "old");
    let vfs = Mounted::of(&server);
    vfs.save("/a.txt", "new").await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
}

/// The original is only deleted if it is still the version that was copied.
#[tokio::test]
async fn without_a_strong_etag_a_renamed_file_is_deleted_only_as_it_was_copied() {
    for (kind, server) in servers().await {
        server.put_file("/alice/a.txt", "old");
        let storage = storage_of(&server);
        let found = storage.stat(&path("/a.txt")).await.unwrap().unwrap();
        server.change("/alice/a.txt", "theirs");
        let etag = match kind {
            "strong" => Some("\"v1\"".to_owned()),
            _ => None,
        };
        let was = Expected::of(etag.as_deref(), found.modified);
        let refused = storage.delete_version(&path("/a.txt"), &was).await;
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        assert!(server.exists("/alice/a.txt"), "{kind}");
    }
}

// ---------------------------------------------------------------------- reading

/// Some content of a file, in which every place differs from those around it.
fn content(seed: u8) -> Vec<u8> {
    (0..1_000_000u32).map(|i| (i % 251) as u8 ^ seed).collect()
}

#[tokio::test]
async fn a_file_changed_while_it_is_read_is_not_read_as_a_mix() {
    for (kind, server) in servers().await {
        server.add_file(
            "/alice/big",
            "/alice/",
            content(0),
            "application/octet-stream",
        );
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/big"));
        let first = vfs.read(&file, 0, 4096).await.unwrap();
        assert_eq!(first, content(0)[..4096], "{kind}");
        server.change("/alice/big", content(1));
        let later = vfs.read(&file, 500_000, 4096).await;
        assert_eq!(later.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        vfs.close(&file).await.unwrap();

        // Opened again at once, it is the new one: what was kept of the old one is not any more.
        let again = vfs.open(path("/big"));
        let read = vfs.read(&again, 0, 1_000_000).await.unwrap();
        assert!(read == content(1), "{kind}");
        vfs.close(&again).await.unwrap();
    }
}

/// A server can send less than it was asked for, and is asked for the rest then.
#[tokio::test]
async fn a_file_changed_while_one_read_is_answered_in_pieces_is_not_read_as_a_mix() {
    for (kind, server) in servers().await {
        server.add_file(
            "/alice/big",
            "/alice/",
            content(0),
            "application/octet-stream",
        );
        server.set(|s| (s.max_range, s.delay) = (Some(1000), MOMENT));
        let storage = storage_of(&server);
        storage.stat(&path("/big")).await.unwrap();
        let big = path("/big");
        let (read, ()) = tokio::join!(storage.read_range(&big, 0, 10_000), async {
            requested(&server, "GET /alice/big").await;
            server.change("/alice/big", content(1));
        });
        assert_eq!(read.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
    }
}

/// What one program has read of a file is kept for a moment, for the next. That has to be of the same version, too.
#[tokio::test]
async fn the_beginning_that_another_program_has_read_counts_as_read() {
    for (kind, server) in servers().await {
        server.add_file(
            "/alice/big",
            "/alice/",
            content(0),
            "application/octet-stream",
        );
        let vfs = Mounted::of(&server);
        let first = vfs.open(path("/big"));
        vfs.read(&first, 0, 4096).await.unwrap();
        vfs.close(&first).await.unwrap();
        server.change("/alice/big", content(1));
        let next = vfs.open(path("/big"));
        let beginning = vfs.read(&next, 0, 4096).await.unwrap();
        assert_eq!(beginning, content(0)[..4096], "{kind}: as it was kept");
        let later = vfs.read(&next, 500_000, 4096).await;
        assert_eq!(later.unwrap_err().kind(), ErrorKind::Changed, "{kind}");
        vfs.close(&next).await.unwrap();
        let again = vfs.open(path("/big"));
        let read = vfs.read(&again, 0, 1_000_000).await.unwrap();
        assert!(
            read == content(1),
            "{kind}: once it is known that it has changed"
        );
        vfs.close(&again).await.unwrap();
    }
}

/// A copy is another resource, with another version.
#[tokio::test]
async fn a_file_that_is_renamed_while_it_is_read_is_read_on() {
    for (kind, server) in servers().await {
        server.add_file(
            "/alice/big",
            "/alice/",
            content(0),
            "application/octet-stream",
        );
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/big"));
        vfs.read(&file, 0, 4096).await.unwrap();
        vfs.rename(&path("/big"), &path("/moved"), false)
            .await
            .unwrap();
        assert!(server.exists("/alice/moved"), "{kind}");
        let later = vfs.read(&file, 500_000, 4096).await.unwrap();
        assert_eq!(later, content(0)[500_000..504_096], "{kind}");
        vfs.close(&file).await.unwrap();
    }
}
