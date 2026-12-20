//! Moving to another directory on the server, against the mock LWS server.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use lws_client::Url;
use lws_client::auth::{Authenticator, BoxFuture, RequestParts, ResponseParts};
use lws_fuse_core::storage::{Expected, Options, Storage};
use lws_fuse_core::{ErrorKind, StoragePath};
use lws_mock::{Failure, MockServer};
use serde_json::{Value, json};

const CORE: &str = "https://www.w3.org/TR/lws10-core/";
const NEXT: &str = "https://specs.example/lws-core/next/";

fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

fn storage_with(server: &MockServer, authenticator: Option<Arc<dyn Authenticator>>) -> Storage {
    let options = Options {
        timeout: Duration::from_secs(2), // less is too short for a computer that is busy
        backoff: Duration::from_millis(10),
        listing_ttl: Duration::from_secs(60),
        ..Options::default()
    };
    let root = Url::parse(&server.root()).unwrap();
    Storage::at(root, authenticator, options).unwrap()
}

fn storage_of(server: &MockServer) -> Storage {
    storage_with(server, None)
}

/// A server that moves files and directories, with `/a/x.txt` and the empty directory `/b`.
async fn moving_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.movable = vec!["DataResource", "Container"]);
    server.put_file("/alice/a/x.txt", "x");
    server.mkdir("/alice/b/");
    server
}

/// Moves `/a/x.txt` to `/b`. Where everything is, and whether it can be moved, is known before, so that
/// this takes a `HEAD` and a `GET` for the links, and a `PATCH`.
async fn move_x(
    storage: &Storage,
    before: impl FnOnce(),
) -> Result<Option<StoragePath>, ErrorKind> {
    for p in ["/a/x.txt", "/b"] {
        assert!(storage.stat(&path(p)).await.unwrap().is_some());
    }
    assert!(storage.can_move(false).await);
    before();
    let (file, directory) = (path("/a/x.txt"), path("/b"));
    let moved = storage.relocate(&file, false, &directory).await;
    moved.map_err(|e| e.kind())
}

async fn read(storage: &Storage, p: &str) -> String {
    let read = storage.read_range(&path(p), 0, 100).await.unwrap();
    String::from_utf8(read.data).unwrap()
}

async fn names(storage: &Storage, directory: &str) -> Vec<String> {
    let listing = storage.list(&path(directory)).await.unwrap();
    listing.members().map(|m| m.name.clone()).collect()
}

fn writes(server: &MockServer) -> usize {
    let counts = ["POST", "PUT", "DELETE", "PATCH"].map(|m| server.count_method(m));
    counts.iter().sum()
}

// ---------------------------------------------------------------------- what can be moved

#[tokio::test]
async fn nothing_can_be_moved_unless_the_storage_says_so() {
    let server = MockServer::start().await;
    let storage = storage_of(&server);
    assert!(!storage.can_move(false).await);
    assert!(!storage.can_move(true).await);
    assert_eq!(server.count("GET /storage"), 1, "asked once");

    server.set(|s| s.movable = vec!["DataResource"]);
    let storage = storage_of(&server);
    assert!(storage.can_move(false).await);
    assert!(!storage.can_move(true).await);
}

#[tokio::test]
async fn a_move_as_another_version_defines_it_is_not_made() {
    let server = moving_server().await;
    server.set(|s| s.move_conforms_to = json!([NEXT]));
    assert!(!storage_of(&server).can_move(false).await);
    server.set(|s| s.move_conforms_to = json!([NEXT, CORE]));
    assert!(storage_of(&server).can_move(false).await);
    // A capability without its own follows the root's, which an earlier draft does not name either.
    for (root, movable) in [(json!([NEXT]), false), (Value::Null, true)] {
        server.set(|s| (s.move_conforms_to, s.root_conforms_to) = (Value::Null, root.clone()));
        let found = storage_of(&server).can_move(true).await;
        assert_eq!(found, movable, "{root}");
    }
}

/// Or else a server that is down for a moment would not be asked to move anything until it is mounted
/// again.
#[tokio::test]
async fn what_can_be_moved_is_asked_again_after_a_failure_that_may_pass() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    server.fail_next(3, Failure::Status(500));
    assert!(!storage.can_move(false).await);
    server.fail_next(0, Failure::Status(500));
    assert!(storage.can_move(false).await);

    let storage = storage_of(&server);
    server.fail_after(1, Failure::Status(404));
    assert!(!storage.can_move(false).await);
    assert!(!storage.can_move(false).await, "there is no description");
}

/// Notes the origins that credentials were wanted for.
#[derive(Default)]
struct Watching(Mutex<Vec<Option<u16>>>);

impl Authenticator for Watching {
    fn authorize<'a>(
        &'a self,
        request: &'a mut RequestParts,
    ) -> BoxFuture<'a, lws_client::Result<()>> {
        self.0.lock().unwrap().push(request.url.port());
        Box::pin(std::future::ready(Ok(())))
    }

    fn handle_challenge<'a>(
        &'a self,
        _: &'a RequestParts,
        _: &'a ResponseParts,
    ) -> BoxFuture<'a, lws_client::Result<bool>> {
        Box::pin(std::future::ready(Ok(false)))
    }
}

#[tokio::test]
async fn a_description_elsewhere_is_read_without_the_credentials() {
    let (server, other) = (moving_server().await, MockServer::start().await);
    other.set(|s| s.movable = vec!["DataResource"]);
    server.set(|s| s.storage_link = Some(other.description()));
    let watching = Arc::new(Watching::default());
    let storage = storage_with(&server, Some(watching.clone()));
    assert!(storage.can_move(false).await);
    assert!(!storage.can_move(true).await, "as the other server says");
    assert_eq!(other.requests(), ["GET /storage"]);
    let here = storage.root().port();
    assert_eq!(*watching.0.lock().unwrap(), [here], "only for the root");
}

// ---------------------------------------------------------------------- moving

#[tokio::test]
async fn a_file_is_moved_by_a_change_of_its_up_link() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    let moved = move_x(&storage, || {}).await;
    assert_eq!(moved, Ok(Some(path("/b/x.txt"))));
    let there = server.member("/alice/b/", "x.txt");
    assert_eq!(
        there.as_deref(),
        Some("/alice/a/x.txt"),
        "the same resource"
    );
    assert_eq!((server.count_method("PATCH"), writes(&server)), (1, 1));
    let patch = server.last_patch().unwrap();
    let expected = json!([
        {"op": "test", "path": "/linkset/0/anchor", "value": "/alice/a/x.txt"},
        {"op": "test", "path": "/linkset/0/up/0/href", "value": "/alice/a/"},
        {"op": "replace", "path": "/linkset/0/up/0/href", "value": format!("{}b/", server.root())},
    ]);
    assert_eq!(patch, expected);

    // At once, although the listings were read just before.
    assert_eq!(names(&storage, "/a").await, [""; 0]);
    assert_eq!(names(&storage, "/b").await, ["x.txt"]);
    assert!(storage.stat(&path("/a/x.txt")).await.unwrap().is_none());
    assert_eq!(read(&storage, "/b/x.txt").await, "x");
}

#[tokio::test]
async fn a_directory_is_moved_with_everything_in_it() {
    let server = moving_server().await;
    server.put_file("/alice/a/sub/f.txt", "f");
    let storage = storage_of(&server);
    assert_eq!(read(&storage, "/a/sub/f.txt").await, "f");
    let moved = storage.relocate(&path("/a"), true, &path("/b")).await;
    assert_eq!(moved.unwrap(), Some(path("/b/a")));
    assert_eq!(writes(&server), 1);
    assert_eq!(read(&storage, "/b/a/sub/f.txt").await, "f");
    assert_eq!(names(&storage, "/").await, ["b"]);
}

#[tokio::test]
async fn a_server_that_gives_what_is_moved_a_new_url_is_followed() {
    let server = moving_server().await;
    server.set(|s| s.new_ids_on_move = true);
    let storage = storage_of(&server);
    let moved = move_x(&storage, || {}).await;
    assert_eq!(moved, Ok(Some(path("/b/x.txt"))));
    assert!(server.exists("/alice/b/x.txt") && !server.exists("/alice/a/x.txt"));
    let before = server.requests().len();
    assert_eq!(read(&storage, "/b/x.txt").await, "x");
    assert_eq!(server.requests()[before..], ["GET /alice/b/x.txt"]);

    let moved = storage.relocate(&path("/b"), true, &path("/a")).await;
    assert_eq!(moved.unwrap(), Some(path("/a/b")));
    assert_eq!(read(&storage, "/a/b/x.txt").await, "x");

    // Something has the URL that it would get, although it is not there.
    server.put_file("/alice/y.txt", "y");
    server.mkdir("/alice/c/");
    server.add_file("/alice/a/y.txt", "/alice/c/", "another", "text/plain");
    let storage = storage_of(&server);
    let moved = storage.relocate(&path("/y.txt"), false, &path("/a")).await;
    let moved = moved.unwrap().unwrap();
    assert_eq!(moved, path("/a/y.txt"), "as it is not there");
    assert_eq!(names(&storage, "/a").await, ["b", "y.txt"]);
    assert_eq!(read(&storage, moved.as_str()).await, "y");
    assert!(!server.exists("/alice/y.txt"));
    let theirs = server.text("/alice/a/y.txt");
    assert_eq!(theirs.as_deref(), Some("another"), "which has the URL");
}

/// There can be links about something else in a linkset, which others add and delete. So the links of the
/// resource can be anywhere in it.
#[tokio::test]
async fn links_that_others_have_added_are_left_alone() {
    for new_ids in [false, true] {
        let server = moving_server().await;
        server.set(|s| (s.user_defined_links, s.new_ids_on_move) = (true, new_ids));
        let storage = storage_of(&server);
        let moved = move_x(&storage, || {}).await;
        assert_eq!(moved, Ok(Some(path("/b/x.txt"))), "new ids: {new_ids}");
        let patch = server.last_patch().unwrap();
        let anchor = format!("{}a/x.txt", server.root());
        let expected = json!({"op": "test", "path": "/linkset/1/anchor", "value": anchor});
        assert_eq!(patch[0], expected);
        assert_eq!(read(&storage, "/b/x.txt").await, "x");
    }
}

// ---------------------------------------------------------------------- what can go wrong

#[tokio::test]
async fn a_move_that_the_server_does_not_make_changes_nothing() {
    for status in [400, 405, 409, 415, 422, 428, 501] {
        let server = moving_server().await;
        server.set(|s| s.move_status = Some(status));
        let storage = storage_of(&server);
        assert_eq!(move_x(&storage, || {}).await, Ok(None), "{status}");
        assert_eq!(read(&storage, "/a/x.txt").await, "x");
    }
}

/// To copy it instead would be a way around that, or fail as well.
#[tokio::test]
async fn a_move_that_is_not_permitted_or_fails_is_an_error() {
    for (status, kind) in [
        (401, ErrorKind::Forbidden),
        (403, ErrorKind::Forbidden),
        (404, ErrorKind::NotFound),
        (500, ErrorKind::Io),
        (507, ErrorKind::NoSpace),
    ] {
        let server = moving_server().await;
        server.set(|s| s.move_status = Some(status));
        let moved = move_x(&storage_of(&server), || {}).await;
        assert_eq!(moved, Err(kind), "{status}");
        assert!(server.member("/alice/a/", "x.txt").is_some());
    }
}

#[tokio::test]
async fn links_that_cannot_be_used_have_it_copied() {
    let refuse = |answered, status| {
        move |server: &MockServer| server.fail_after(answered, Failure::Status(status))
    };
    for (after, status, expected) in [
        (0, 404, Err(ErrorKind::NotFound)), // the file itself
        (1, 404, Ok(None)),
        (1, 406, Ok(None)),
        (1, 403, Err(ErrorKind::Forbidden)),
        (1, 500, Err(ErrorKind::Io)),
    ] {
        let server = moving_server().await;
        let refuse = refuse(after, status);
        let moved = move_x(&storage_of(&server), || refuse(&server)).await;
        assert_eq!(moved, expected, "{status} after {after}");
        assert_eq!(server.count_method("PATCH"), 0);
    }
    let server = moving_server().await;
    server.set(|s| s.linkset_origin = Some("https://elsewhere.example".into()));
    assert_eq!(move_x(&storage_of(&server), || {}).await, Ok(None));
    assert_eq!(server.count_method("PATCH"), 0);
}

#[tokio::test]
async fn links_that_have_changed_are_read_again_once() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    let changed = || server.fail_after(2, Failure::Status(412));
    assert_eq!(move_x(&storage, changed).await, Ok(Some(path("/b/x.txt"))));
    assert_eq!(server.count("GET /alice/a/x.txt.meta"), 2);
    assert_eq!(server.count_method("PATCH"), 2);

    let server = moving_server().await;
    server.set(|s| s.move_status = Some(412));
    let moved = move_x(&storage_of(&server), || {}).await;
    assert_eq!(moved, Err(ErrorKind::Changed));
    assert_eq!(server.count_method("PATCH"), 2);
}

#[tokio::test]
async fn a_move_whose_answer_is_lost_has_still_been_made() {
    for new_ids in [false, true] {
        let server = moving_server().await;
        server.set(|s| s.new_ids_on_move = new_ids);
        let storage = storage_of(&server);
        let lost = || server.fail_after(2, Failure::Disconnect);
        let moved = move_x(&storage, lost).await;
        assert_eq!(moved, Ok(Some(path("/b/x.txt"))), "new ids: {new_ids}");
        assert_eq!(server.count_method("PATCH"), 1);
        assert_eq!(read(&storage, "/b/x.txt").await, "x");
    }
}

/// Nobody knows then whether it has been moved, so what was known of both places is forgotten.
#[tokio::test]
async fn after_a_move_without_an_answer_the_server_is_asked_where_things_are() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    assert_eq!(names(&storage, "/b").await, [""; 0]);
    let stalled = || server.fail_after(2, Failure::Stall);
    assert_eq!(move_x(&storage, stalled).await, Err(ErrorKind::Io));
    server.remove("/alice/a/x.txt");
    server.add_file("/alice/a/x.txt", "/alice/b/", "moved", "text/plain");
    assert!(storage.stat(&path("/a/x.txt")).await.unwrap().is_none());
    assert_eq!(read(&storage, "/b/x.txt").await, "moved");
}

#[tokio::test]
async fn a_weak_etag_does_not_keep_a_file_from_being_moved() {
    let server = moving_server().await;
    server.set(|s| s.weak_linkset_etags = true);
    let moved = move_x(&storage_of(&server), || {}).await;
    assert_eq!(moved, Ok(Some(path("/b/x.txt"))));
    assert_eq!(server.count_method("PATCH"), 1);
}

#[tokio::test]
async fn the_root_is_not_moved_and_nothing_into_a_file() {
    let server = moving_server().await;
    server.put_file("/alice/f", "f");
    let storage = storage_of(&server);
    for (from, to, kind) in [
        ("/", "/b", ErrorKind::Forbidden),
        ("/a", "/f", ErrorKind::NotFound),
        ("/a", "/missing", ErrorKind::NotFound),
        ("/missing", "/b", ErrorKind::NotFound),
    ] {
        let moved = storage.relocate(&path(from), true, &path(to)).await;
        assert_eq!(moved.unwrap_err().kind(), kind, "{from} to {to}");
    }
    assert_eq!(writes(&server), 0);
}

// ---------------------------------------------------------------------- deleting a certain version

#[tokio::test]
async fn only_the_version_that_is_meant_is_deleted() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    let file = path("/a/x.txt");
    let version = storage.etag(&file).await.unwrap();
    let version = Expected::version(version.as_deref());
    server.put_file("/alice/a/x.txt", "changed by someone else");
    let refused = storage.delete_version(&file, &version).await;
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::Changed);
    assert!(server.exists("/alice/a/x.txt"));

    let version = storage.etag(&file).await.unwrap();
    let version = Expected::version(version.as_deref());
    storage.delete_version(&file, &version).await.unwrap();
    assert!(!server.exists("/alice/a/x.txt"));
}

/// The second attempt finds nothing, and that is not the version that was meant either.
#[tokio::test]
async fn a_deletion_whose_answer_is_lost_has_still_been_made() {
    let server = moving_server().await;
    let storage = storage_of(&server);
    let file = path("/a/x.txt");
    let version = storage.etag(&file).await.unwrap();
    let version = Expected::version(version.as_deref());
    server.fail_next(1, Failure::Disconnect);
    storage.delete_version(&file, &version).await.unwrap();
    assert_eq!(server.count_method("DELETE"), 2);
    assert!(storage.stat(&file).await.unwrap().is_none());
}
