//! The dates of directories, against the mock LWS server.

mod common;

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use common::{Mounted, path};
use lws_client::Url;
use lws_fuse_core::storage::{Options, Storage};
use lws_mock::MockServer;

/// When everything that the mock has not been sent was last modified.
const NEW_YEAR: Duration = Duration::from_secs(1_735_689_600);

/// A server that dates a container by what is created in it, deleted or moved, as `lws-server` does, and lists dates
/// with fractions of a second, as it does, too.
async fn dating_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| (s.touches_containers, s.precise_dates) = (true, true));
    server.put_file("/alice/d/a.txt", "a");
    server.put_file("/alice/e/x.txt", "x");
    server
}

/// The date of what is at `p`, as the mount has it, without the moment for which the filesystem keeps it.
async fn date(mounted: &Mounted, p: &str) -> SystemTime {
    let found = mounted.storage().stat(&path(p)).await.unwrap().unwrap();
    found.modified.unwrap()
}

/// The date of what is at `p`, as a mount that has just begun has it.
async fn fresh(server: &MockServer, p: &str) -> SystemTime {
    let root = Url::parse(&server.root()).unwrap();
    let storage = Storage::at(root, None, Options::default()).unwrap();
    let found = storage.stat(&path(p)).await.unwrap().unwrap();
    found.modified.unwrap()
}

/// Or `tar` finds that it has changed while it read it.
#[tokio::test]
async fn a_directory_in_which_something_was_created_has_the_new_date_at_once() {
    let server = dating_server().await;
    let mounted = Mounted::of(&server);
    assert_eq!(date(&mounted, "/d").await, UNIX_EPOCH + NEW_YEAR);
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let after = mounted.stat(&path("/d")).await.unwrap().modified;
    assert!(after > UNIX_EPOCH + NEW_YEAR);
    assert_eq!(after, fresh(&server, "/d").await, "as in a listing");
    let entries = mounted.read_dir(&path("/")).await.unwrap();
    let listed = entries.iter().find(|entry| entry.name == "d").unwrap();
    assert_eq!(listed.info.modified, after);
}

#[tokio::test]
async fn a_directory_from_which_something_was_deleted_or_moved_has_the_new_date() {
    let server = dating_server().await;
    let mounted = Mounted::of(&server);
    for p in ["/d", "/e"] {
        assert_eq!(date(&mounted, p).await, UNIX_EPOCH + NEW_YEAR);
    }
    mounted.remove_file(&path("/d/a.txt")).await.unwrap();
    assert_eq!(date(&mounted, "/d").await, fresh(&server, "/d").await);
    let (from, to) = (path("/e/x.txt"), path("/d/x.txt"));
    mounted.rename(&from, &to, false).await.unwrap();
    for p in ["/d", "/e"] {
        let date = date(&mounted, p).await;
        assert!(date > UNIX_EPOCH + NEW_YEAR, "{p}");
        assert_eq!(date, fresh(&server, p).await, "{p}");
    }
}

#[tokio::test]
async fn the_date_of_a_directory_is_only_asked_for_after_a_change_in_it() {
    let server = dating_server().await;
    let mounted = Mounted::of(&server);
    date(&mounted, "/d").await;
    mounted.read_dir(&path("/")).await.unwrap();
    assert_eq!(server.count_method("HEAD"), 0);
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let heads = server.count_method("HEAD");
    date(&mounted, "/d").await;
    assert_eq!(server.count_method("HEAD"), heads + 1);
    date(&mounted, "/d").await;
    mounted.read_dir(&path("/")).await.unwrap();
    assert_eq!(server.count_method("HEAD"), heads + 1, "known then");
    // A listing that is read again after a change says it, too.
    mounted.save_new("/d/c.txt", "c").await.unwrap();
    let heads = server.count_method("HEAD");
    mounted.storage().list(&path("/")).await.unwrap();
    assert_eq!(date(&mounted, "/d").await, fresh(&server, "/d").await);
    assert_eq!(server.count_method("HEAD"), heads);
}

#[tokio::test]
async fn a_directory_that_the_server_lists_without_a_date_keeps_the_time_of_the_mount() {
    let server = dating_server().await;
    server.set(|s| s.minimal_listing = true);
    let mounted = Mounted::of(&server);
    let before = mounted.stat(&path("/d")).await.unwrap().modified;
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let heads = server.count_method("HEAD");
    assert_eq!(mounted.stat(&path("/d")).await.unwrap().modified, before);
    assert_eq!(server.count_method("HEAD"), heads);
}

/// A server that has no date in the headers of a directory, but in its listing.
#[tokio::test]
async fn a_directory_without_a_date_of_its_own_is_listed_again() {
    let server = dating_server().await;
    server.set(|s| s.no_dates_on_containers = true);
    let mounted = Mounted::of(&server);
    date(&mounted, "/d").await;
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let after = date(&mounted, "/d").await;
    assert!(after > UNIX_EPOCH + NEW_YEAR);
    assert_eq!(after, fresh(&server, "/d").await);
}

/// The document with the names that the server has not taken is in the directory, too.
#[tokio::test]
async fn a_directory_in_which_names_were_noted_has_the_new_date() {
    let server = dating_server().await;
    server.set(|s| s.rename_on_create = true);
    let mounted = Mounted::of(&server);
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let created = date(&mounted, "/d").await;
    mounted.storage().save_names().await.unwrap();
    assert!(server.text("/alice/d/lws-fuse-names.json-srv").is_some());
    let noted = date(&mounted, "/d").await;
    assert!(noted > created);
    assert_eq!(noted, fresh(&server, "/d").await);
}

#[tokio::test]
async fn a_directory_that_is_listed_after_a_change_in_it_has_the_new_date() {
    let server = dating_server().await;
    let mounted = Mounted::of(&server);
    mounted.read_dir(&path("/")).await.unwrap();
    mounted.save_new("/d/b.txt", "b").await.unwrap();
    let entries = mounted.read_dir(&path("/")).await.unwrap();
    let listed = entries.iter().find(|entry| entry.name == "d").unwrap();
    assert!(listed.info.modified > UNIX_EPOCH + NEW_YEAR);
    assert_eq!(listed.info.modified, fresh(&server, "/d").await);
}
