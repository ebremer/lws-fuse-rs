//! Changing a storage, against the mock LWS server.

mod common;

use std::net::SocketAddr;
use std::path::PathBuf;
use std::sync::Arc;
use std::time::{Duration, Instant};

use common::Renewed;
use lws_client::Url;
use lws_client::auth::Authenticator;
use lws_fuse_core::storage::{Expected, Options, Storage, Stored};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::{Failure, MockServer, PutCreates, ROOT};
use tempfile::TempDir;

fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

/// Quick to give up, so that the tests are too.
fn options() -> Options {
    Options {
        timeout: Duration::from_secs(5),
        backoff: Duration::from_millis(10),
        max_wait: Duration::from_secs(2),
        ..Options::default()
    }
}

/// A storage, and a place for the files to upload.
struct Client {
    storage: Storage,
    local: TempDir,
}

impl Client {
    fn of(server: &MockServer) -> Self {
        Self::with(server, None, options())
    }

    fn with(
        server: &MockServer,
        authenticator: Option<Arc<dyn Authenticator>>,
        options: Options,
    ) -> Self {
        let root = Url::parse(&server.root()).unwrap();
        Self {
            storage: Storage::at(root, authenticator, options).unwrap(),
            local: tempfile::tempdir().unwrap(),
        }
    }

    fn file(&self, content: impl AsRef<[u8]>) -> PathBuf {
        let file = self.local.path().join("content");
        std::fs::write(&file, content).unwrap();
        file
    }

    async fn upload(&self, p: &str, content: &str, expected: &Expected) -> Result<Stored> {
        let file = self.file(content);
        self.storage
            .upload(&path(p), &file, "text/plain", expected)
            .await
    }

    /// As [`upload`](Self::upload), which has to succeed.
    async fn saved(&self, p: &str, content: &str, expected: &Expected) -> Stored {
        self.upload(p, content, expected).await.unwrap()
    }

    /// The kind of failure that an upload ends with.
    async fn refused(&self, p: &str, content: &str, expected: &Expected) -> ErrorKind {
        let refused = self.upload(p, content, expected).await;
        refused.unwrap_err().kind()
    }

    async fn names(&self, directory: &str) -> Vec<String> {
        let listing = self.storage.list(&path(directory)).await.unwrap();
        listing.members().map(|m| m.name.clone()).collect()
    }
}

fn version(stored: &Stored) -> Expected {
    let expected = Expected::version(stored.etag.as_deref());
    assert_ne!(expected, Expected::Anything, "{stored:?} has an ETag");
    expected
}

// ---------------------------------------------------------------------- creating

#[tokio::test]
async fn new_resources_are_posted_to_their_container_with_a_name() {
    let server = MockServer::start().await;
    server.set(|s| s.length_required = true);
    let client = Client::of(&server);
    let docs = client.storage.create_directory(&path("/my docs")).await;
    assert_eq!(docs.unwrap(), path("/my docs"));
    let name = "/my docs/a b:c%é.txt";
    let url = "/alice/my%20docs/a%20b:c%25%C3%A9.txt";
    let stored = client.saved(name, "data", &Expected::Nothing).await;
    assert_eq!(stored.path, path(name));

    assert_eq!(server.created(), ["/alice/my%20docs/", url]);
    let expected = [
        "GET /alice/",
        "PUT /alice/my%20docs/", // which shows that this server does not create with it
        "POST /alice/",
        "GET /alice/my%20docs/",
        "POST /alice/my%20docs/",
    ];
    assert_eq!(server.requests(), expected);
    assert_eq!(server.text(url).as_deref(), Some("data"));
    assert_eq!(server.media_type(url).as_deref(), Some("text/plain"));
    assert_eq!(client.names("/my docs").await, ["a b:c%é.txt"]);

    let stored = client.saved(name, "more", &Expected::Anything).await;
    assert_eq!(stored.path, path(name));
    assert_eq!(server.count(&format!("PUT {url}")), 1);
    assert_eq!(server.text(url).as_deref(), Some("more"));
    let empty = client.saved("/empty", "", &Expected::Anything).await;
    assert_eq!(empty.path, path("/empty"));
    assert_eq!(server.text("/alice/empty").as_deref(), Some(""));
}

/// Nothing is asked again where the answer to a `POST` said it all.
#[tokio::test]
async fn a_new_resource_is_known_at_once() {
    let server = MockServer::start().await;
    server.set(|s| s.flat_ids = true);
    let client = Client::of(&server);
    client.storage.create_directory(&path("/d")).await.unwrap();
    let stored = client.saved("/d/a.txt", "v1", &Expected::Nothing).await;
    let before = server.requests().len();
    client.saved("/d/a.txt", "v2", &version(&stored)).await;
    let requests = server.requests().split_off(before);
    let created = server.created();
    assert_eq!(requests, [format!("PUT {}", created[1])]);
    assert!(created.iter().all(|p| p.starts_with("/id/")), "{created:?}");
    let listed = client.storage.stat(&path("/d/a.txt")).await.unwrap();
    assert_eq!(listed.unwrap().size, 2);
}

#[tokio::test]
async fn a_name_that_the_server_does_not_take_is_kept_all_the_same() {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    let client = Client::of(&server);
    let stored = client.saved("/wanted.txt", "x", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/wanted.txt"));
    assert_eq!(server.text("/alice/wanted.txt-srv").as_deref(), Some("x"));
    let directory = client.storage.create_directory(&path("/d")).await;
    assert_eq!(directory.unwrap(), path("/d"));
    assert_eq!(client.names("/").await, ["d", "wanted.txt"]);
    assert!(server.exists("/alice/d-srv/"));
}

#[tokio::test]
async fn a_resource_whose_place_is_not_stated_is_looked_up() {
    let server = MockServer::start().await;
    server.set(|s| {
        s.omit_location = true;
        s.flat_ids = true;
    });
    let client = Client::of(&server);
    let stored = client.saved("/n.txt", "v1", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/n.txt"));
    let stored = client.saved("/n.txt", "v2", &version(&stored)).await;
    assert_eq!(stored.path, path("/n.txt"));
    assert_eq!(server.text(&server.created()[0]).as_deref(), Some("v2"));
    let directory = client.storage.create_directory(&path("/d")).await;
    assert_eq!(directory.unwrap(), path("/d"));

    // Under another name it cannot be found, but it has been stored.
    server.set(|s| s.rename_on_create = true);
    let stored = client.saved("/m.txt", "m", &Expected::Nothing).await;
    assert_eq!(stored.etag, None);
    let e = client.storage.create_directory(&path("/e")).await;
    assert_eq!(e.unwrap_err().kind(), ErrorKind::Io);
}

/// Requests there would carry the storage's credentials to another server.
#[tokio::test]
async fn a_resource_placed_on_another_origin_is_not_followed() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = MockServer::start().await;
        server.set(|s| {
            s.put_creates = put_creates;
            s.location_origin = Some("http://elsewhere.invalid".into());
        });
        let client = Client::of(&server);
        let stored = client.saved("/n.txt", "n", &Expected::Nothing).await;
        assert_eq!(stored.path, path("/n.txt"));
        let target = client.local.path().join("copy");
        let found = client.storage.download(&path("/n.txt"), &target).await;
        let found = found.unwrap().expect("found in the listing");
        assert!(stored.etag.is_some());
        assert_eq!(found.etag, stored.etag);
    }
}

#[tokio::test]
async fn creating_in_a_missing_directory_is_not_found() {
    let server = MockServer::start().await;
    let client = Client::of(&server);
    for expected in [Expected::Nothing, Expected::Anything] {
        let kind = client.refused("/no/such/file.txt", "x", &expected).await;
        assert_eq!(kind, ErrorKind::NotFound);
    }
    // One that is gone since it was listed.
    server.mkdir("/alice/d/");
    client.names("/").await;
    server.remove("/alice/d/");
    let kind = client.refused("/d/x.txt", "x", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::NotFound);
}

#[tokio::test]
async fn what_exists_is_not_created_again() {
    let server = MockServer::start().await;
    server.mkdir("/alice/d/");
    server.put_file("/alice/f.txt", "theirs");
    let client = Client::of(&server);
    for p in ["/d", "/f.txt", "/"] {
        let refused = client.storage.create_directory(&path(p)).await;
        assert_eq!(refused.unwrap_err().kind(), ErrorKind::Exists, "{p}");
    }
    let kind = client.refused("/f.txt", "mine", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::Exists);
    server.set(|s| s.write_status = Some(409));
    let kind = client.refused("/taken", "mine", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::Exists, "a conflict is about the name");
    assert_eq!(server.count_method("POST"), 1);
    assert_eq!(server.text("/alice/f.txt").as_deref(), Some("theirs"));
}

/// The path was known, but someone else has deleted the file.
#[tokio::test]
async fn a_name_that_has_become_free_can_be_used_again() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "old");
    server.put_file("/alice/b.txt", "old");
    let quick = Options {
        listing_ttl: Duration::ZERO,
        ..options()
    };
    let client = Client::with(&server, None, quick);
    client.names("/").await;
    server.remove("/alice/a.txt");
    server.remove("/alice/b.txt");
    server.set(|s| s.flat_ids = true);
    for (p, expected) in [
        ("/a.txt", Expected::Nothing),
        ("/b.txt", Expected::Anything),
    ] {
        let stored = client.saved(p, "new", &expected).await;
        assert_eq!(stored.path, path(p));
    }
    assert_eq!(client.names("/").await, ["a.txt", "b.txt"]);
    assert_eq!(server.created().len(), 2);
}

#[tokio::test]
async fn one_directory_that_refuses_new_files_says_nothing_about_others() {
    let server = MockServer::start().await;
    server.mkdir("/alice/ro/");
    server.set(|s| s.refuse_post_to = Some("/alice/ro/".into()));
    let client = Client::of(&server);
    let kind = client.refused("/ro/x.txt", "x", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::Forbidden);
    client.saved("/ok.txt", "ok", &Expected::Nothing).await;
}

// ---------------------------------------------------------------------- creating with PUT

/// A server that creates with `PUT`. It chooses another name for what is created with `POST`.
async fn putting_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| {
        s.put_creates = PutCreates::WhatIsAskedFor;
        s.rename_on_create = true;
        s.length_required = true;
    });
    server
}

#[tokio::test]
async fn a_name_is_kept_if_the_server_creates_with_put() {
    let server = putting_server().await;
    let client = Client::of(&server);
    let docs = client.storage.create_directory(&path("/My docs")).await;
    assert_eq!(docs.unwrap(), path("/My docs"));
    let names = [
        (".git", ".git"),
        ("100%.txt", "100%25.txt"),
        ("a#b?c.txt", "a%23b%3Fc.txt"),
        ("caf\u{e9}.txt", "caf%C3%A9.txt"),
        ("notes.txt~", "notes.txt~"),
    ];
    let mut expected = vec!["/alice/My%20docs/".to_owned()];
    for (name, encoded) in names {
        let p = format!("/My docs/{name}");
        let stored = client.saved(&p, name, &Expected::Nothing).await;
        assert_eq!(stored.path, path(&p));
        let url = format!("/alice/My%20docs/{encoded}");
        assert_eq!(server.text(&url).as_deref(), Some(name));
        assert_eq!(server.media_type(&url).as_deref(), Some("text/plain"));
        client.saved(&p, "changed", &version(&stored)).await;
        assert_eq!(server.text(&url).as_deref(), Some("changed"));
        expected.push(url);
    }
    assert_eq!(client.names("/My docs").await, names.map(|(name, _)| name));
    assert_eq!(server.created(), expected);
    assert_eq!(server.count_method("POST"), 0);
    let found = client.storage.stat(&path("/My docs")).await.unwrap();
    assert!(found.unwrap().directory);
}

#[tokio::test]
async fn nothing_is_overwritten_by_creating_with_put() {
    let server = putting_server().await;
    server.mkdir("/alice/d/");
    let client = Client::of(&server);
    client.names("/").await;
    // Since then somebody else has created it.
    server.put_file("/alice/a.txt", "theirs");
    server.mkdir("/alice/e/");
    let kind = client.refused("/a.txt", "mine", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::Exists);
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("theirs"));
    let refused = client.storage.create_directory(&path("/e")).await;
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::Exists);
    assert_eq!(server.created(), [""; 0]);

    // What has the URL is in another directory, as if it had been moved there.
    server.add_file("/alice/b.txt", "/alice/d/", "moved", "text/plain");
    let stored = client.saved("/b.txt", "mine", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/b.txt"));
    let chosen = server.text("/alice/b.txt-srv");
    assert_eq!(chosen.as_deref(), Some("mine"), "the server has to choose");
    let elsewhere = client.storage.stat(&path("/b.txt-srv")).await.unwrap();
    assert_eq!(
        elsewhere, None,
        "it was listed so before it was known what it is called"
    );
    assert_eq!(server.text("/alice/b.txt").as_deref(), Some("moved"));
    let stored = client.saved("/c.txt", "mine", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/c.txt"), "which is only about that URL");
}

/// A server can refuse a `PUT` because of the name, or of what this user may do, or since it has no use for it.
#[tokio::test]
async fn what_cannot_be_created_with_put_is_posted() {
    for status in [
        400, 401, 403, 404, 405, 409, 412, 414, 415, 422, 428, 500, 501,
    ] {
        let only_replaces = matches!(status, 404 | 405 | 501);
        for proven in [false, true] {
            let server = putting_server().await;
            let client = Client::of(&server);
            if proven {
                client.saved("/first", "1", &Expected::Nothing).await;
            }
            client.names("/").await;
            server.fail_next(1, Failure::Status(status));
            let stored = client.saved("/a.txt", "a", &Expected::Nothing).await;
            assert_eq!(stored.path, path("/a.txt"), "{status}");
            assert!(server.exists("/alice/a.txt-srv"), "{status}");
            let stored = client.saved("/b.txt", "b", &Expected::Nothing).await;
            assert_eq!(stored.path, path("/b.txt"), "{status}");
            let given_up = only_replaces && !proven;
            let expected = if given_up {
                "/alice/b.txt-srv"
            } else {
                "/alice/b.txt"
            };
            assert!(server.exists(expected), "{status}, proven: {proven}");
            assert_eq!(client.names("/").await.len(), 2 + usize::from(proven));
        }
    }
}

/// Each time the content is sent twice.
#[tokio::test]
async fn a_server_that_never_creates_with_put_is_not_asked_forever() {
    let server = putting_server().await;
    let client = Client::of(&server);
    for i in 0..5 {
        client.names("/").await;
        server.plan((i < 3).then_some(Some(Failure::Status(403))));
        let stored = client
            .saved(&format!("/{i}"), "x", &Expected::Nothing)
            .await;
        assert_eq!(stored.path, path(&format!("/{i}")));
        assert!(server.exists(&format!("/alice/{i}-srv")));
    }
    assert_eq!(server.count_method("PUT"), 3);

    // This says nothing about it, as a `POST` is refused, too.
    let server = putting_server().await;
    server.set(|s| s.write_status = Some(403));
    let client = Client::of(&server);
    for _ in 0..4 {
        let kind = client.refused("/a", "x", &Expected::Nothing).await;
        assert_eq!(kind, ErrorKind::Forbidden);
    }
    server.set(|s| s.write_status = None);
    let stored = client.saved("/a", "x", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/a"));

    // It may end the connection instead of answering.
    let server = putting_server().await;
    server.set(|s| s.put_creates = PutCreates::Nothing);
    let client = Client::of(&server);
    for _ in 0..3 {
        client.names("/").await;
        server.fail_next(1, Failure::Disconnect);
        let kind = client.refused("/a", "x", &Expected::Nothing).await;
        assert_eq!(kind, ErrorKind::Io);
    }
    client.saved("/a", "x", &Expected::Nothing).await;
    assert_eq!(server.count_method("PUT"), 3);
}

/// As on a laptop that is not connected for a while.
#[tokio::test]
async fn a_server_that_is_away_has_not_refused_anything() {
    let server = putting_server().await;
    let client = Client::with(
        &server,
        None,
        Options {
            attempts: 1,
            listing_ttl: Duration::from_secs(60),
            ..options()
        },
    );
    client.names("/").await;
    let port = server.origin().rsplit_once(':').unwrap().1.parse().unwrap();
    server.stop().await;
    let upload = async |p| client.refused(p, "x", &Expected::Nothing).await;
    let kinds = tokio::join!(upload("/a"), upload("/b"), upload("/c"), upload("/d"));
    assert_eq!(
        kinds,
        (ErrorKind::Io, ErrorKind::Io, ErrorKind::Io, ErrorKind::Io)
    );
    let started = Instant::now();
    let server = loop {
        match MockServer::start_on(port).await {
            Ok(server) => break server,
            Err(e) => assert!(started.elapsed() < Duration::from_secs(10), "{e}"),
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    server.set(|s| {
        (s.put_creates, s.rename_on_create) = (PutCreates::WhatIsAskedFor, true);
    });
    let stored = client.saved("/a", "x", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/a"));
}

/// Large content would be sent twice in vain.
#[tokio::test]
async fn what_a_post_would_not_change_is_not_posted() {
    for (status, expected) in [
        (408, ErrorKind::Io),
        (413, ErrorKind::TooLarge),
        (429, ErrorKind::Busy),
        (502, ErrorKind::Io),
        (503, ErrorKind::Busy),
        (507, ErrorKind::NoSpace),
    ] {
        let server = putting_server().await;
        server.set(|s| s.write_status = Some(status));
        let client = Client::of(&server);
        for _ in 0..3 {
            let kind = client.refused("/a", "x", &Expected::Nothing).await;
            assert_eq!(kind, expected, "{status}");
        }
        // Nor does it say anything about creating with `PUT`.
        server.set(|s| s.write_status = None);
        let stored = client.saved("/a", "x", &Expected::Nothing).await;
        assert_eq!(stored.path, path("/a"), "{status}");
        assert_eq!(server.count_method("POST"), 0, "{status}");
    }
    // It was created before something went wrong.
    let server = putting_server().await;
    let client = Client::of(&server);
    client.names("/").await;
    server.put_file("/alice/a", "x");
    server.fail_next(1, Failure::Status(500));
    let kind = client.refused("/a", "x", &Expected::Nothing).await;
    assert_eq!(kind, ErrorKind::Io);
    assert_eq!(server.count_method("POST"), 0);
}

/// That a URL begins with that of a container means nothing in LWS.
#[tokio::test]
async fn what_put_creates_has_to_be_what_and_where_it_should() {
    for (put_creates, file) in [
        (PutCreates::InTheRoot, true),
        (PutCreates::OnlyFiles, false),
    ] {
        let server = putting_server().await;
        server.mkdir("/alice/d/");
        server.set(|s| s.put_creates = put_creates);
        let client = Client::of(&server);
        let created = if file {
            client.saved("/d/new", "x", &Expected::Nothing).await.path
        } else {
            let created = client.storage.create_directory(&path("/d/new")).await;
            created.unwrap()
        };
        assert_eq!(created, path("/d/new"));
        assert_eq!(client.names("/d").await, ["new"]);
        let posted = if file {
            "/alice/d/new-srv"
        } else {
            "/alice/d/new-srv/"
        };
        assert!(server.exists(posted), "{posted}");
        assert_eq!(client.names("/").await, ["d"], "deleted again");
        let found = client.storage.stat(&created).await.unwrap().unwrap();
        assert_eq!(found.directory, !file);
        client.saved("/d/next", "x", &Expected::Nothing).await;
        assert_eq!(server.count_method("PUT"), 1);
    }
    // It may have been there before if it was not created now.
    let server = putting_server().await;
    let client = Client::of(&server);
    client.names("/").await;
    server.fail_next(1, Failure::Status(204));
    let stored = client.saved("/a", "x", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/a"));
    assert!(server.exists("/alice/a-srv"));
    assert_eq!(server.count_method("DELETE"), 0);
}

/// Something can happen to it before it is deleted again.
#[tokio::test]
async fn what_was_misplaced_stays_if_somebody_else_has_changed_it() {
    let server = putting_server().await;
    server.mkdir("/alice/d/");
    let client = Client::of(&server);
    client.names("/d").await;
    server.set(|s| {
        (s.put_creates, s.delay) = (PutCreates::InTheRoot, Duration::from_millis(60));
    });
    let (stored, ()) = tokio::join!(client.saved("/d/new", "mine", &Expected::Nothing), async {
        while !server.exists("/alice/new") {
            tokio::time::sleep(Duration::from_millis(1)).await;
        }
        server.put_file("/alice/new", "theirs");
    });
    assert_eq!(stored.path, path("/d/new"));
    assert_eq!(server.text("/alice/d/new-srv").as_deref(), Some("mine"));
    assert_eq!(server.text("/alice/new").as_deref(), Some("theirs"));
}

#[tokio::test]
async fn an_answer_need_not_say_where_put_has_created_something() {
    let server = putting_server().await;
    server.set(|s| {
        (s.links_on_creation, s.omit_location) = (false, true);
        s.etag_on_writes = false;
    });
    let client = Client::of(&server);
    let directory = client.storage.create_directory(&path("/d")).await;
    assert_eq!(directory.unwrap(), path("/d"));
    let stored = client.saved("/d/a.txt", "v1", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/d/a.txt"));
    client.saved("/d/a.txt", "v2", &version(&stored)).await;
    assert_eq!(server.text("/alice/d/a.txt").as_deref(), Some("v2"));
    assert_eq!(server.count_method("POST"), 0);
}

/// A `PUT` there could change who has access to `a.txt`.
#[tokio::test]
async fn a_name_that_may_have_a_meaning_for_the_server_is_posted() {
    let server = putting_server().await;
    let client = Client::of(&server);
    for name in ["a.txt.acl", "a.txt.acr", ".meta", "A.TXT.DESC"] {
        let p = format!("/{name}");
        let stored = client.saved(&p, "x", &Expected::Nothing).await;
        assert_eq!(stored.path, path(&p));
        assert!(server.exists(&format!("/alice/{name}-srv")), "{name}");
    }
    assert_eq!(server.count_method("PUT"), 0);
}

#[tokio::test]
async fn a_container_whose_url_is_no_prefix_is_posted_to() {
    let server = putting_server().await;
    server.set(|s| s.flat_ids = true);
    server.add("/id/7f3a", Some(ROOT));
    let client = Client::of(&server);
    let stored = client.saved("/7f3a/a.txt", "x", &Expected::Nothing).await;
    assert_eq!(stored.path, path("/7f3a/a.txt"));
    assert_eq!(server.requests().last().unwrap(), "POST /id/7f3a");
    assert_eq!(server.count_method("PUT"), 0);
}

// ---------------------------------------------------------------------- replacing

#[tokio::test]
async fn a_change_made_by_someone_else_is_not_overwritten() {
    let server = MockServer::start().await;
    let client = Client::of(&server);
    let first = client.saved("/c.txt", "mine", &Expected::Nothing).await;
    let first = version(&first);
    server.put_file("/alice/c.txt", "theirs");
    let kind = client.refused("/c.txt", "mine", &first).await;
    assert_eq!(kind, ErrorKind::Changed);
    assert_eq!(server.text("/alice/c.txt").as_deref(), Some("theirs"));

    let second = client.saved("/c.txt", "mine", &Expected::Anything).await;
    let second = version(&second);
    server.remove("/alice/c.txt");
    for _ in 0..2 {
        let kind = client.refused("/c.txt", "mine", &second).await;
        assert_eq!(kind, ErrorKind::Changed, "deleting it was a change too");
    }
    // One that does not know the URL any more.
    let other = Client::of(&server);
    let kind = other.refused("/c.txt", "mine", &second).await;
    assert_eq!(kind, ErrorKind::Changed);
    assert!(!server.exists("/alice/c.txt"));
}

/// The server has deleted one resource, and given its name to another.
#[tokio::test]
async fn the_resource_that_has_the_name_now_is_the_one_changed() {
    let server = MockServer::start().await;
    server.add_file("/id/1/a.txt", ROOT, "old", "text/plain");
    let client = Client::of(&server);
    client.names("/").await;
    server.remove("/id/1/a.txt");
    server.add_file("/id/2/a.txt", ROOT, "another", "text/plain");
    let stored = client.saved("/a.txt", "new", &Expected::Anything).await;
    assert_eq!(stored.path, path("/a.txt"));
    assert_eq!(server.text("/id/2/a.txt").as_deref(), Some("new"));
    assert_eq!(server.count_method("POST"), 0);
}

#[test]
fn a_weak_etag_is_no_condition_but_a_date_is() {
    assert_eq!(Expected::version(Some("W/\"1\"")), Expected::Anything);
    assert_eq!(Expected::version(None), Expected::Anything);
    let strong = Expected::Version("\"1\"".into());
    assert_eq!(Expected::version(Some("\"1\"")), strong);
    let at = std::time::SystemTime::UNIX_EPOCH + Duration::from_secs(1);
    assert_eq!(Expected::of(Some("\"1\""), Some(at)), strong);
    assert_eq!(Expected::of(Some("W/\"1\""), Some(at)), Expected::Dated(at));
    assert_eq!(Expected::of(None, Some(at)), Expected::Dated(at));
    assert_eq!(Expected::of(Some("W/\"1\""), None), Expected::Anything);
}

/// `lws-server` does, for one.
#[tokio::test]
async fn a_server_that_asks_which_version_is_replaced_is_told() {
    let server = MockServer::start().await;
    server.set(|s| s.versions_required = true);
    server.put_file("/alice/a.txt", "theirs");
    server.put_file("/alice/b.txt", "theirs");
    let client = Client::of(&server);
    let stored = client.saved("/a.txt", "mine", &Expected::Anything).await;
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("mine"));
    client.saved("/a.txt", "next", &version(&stored)).await;
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("next"));

    client.saved("/b.txt", "mine", &Expected::Anything).await;
    assert_eq!(server.text("/alice/b.txt").as_deref(), Some("mine"));
    let sent = server.count("PUT /alice/b.txt");
    assert_eq!(sent, 1, "it was known by then that the server asks");
}

/// The version that the server was told is not the current one any more when the upload arrives.
#[tokio::test]
async fn a_file_to_be_overwritten_may_change_until_then() {
    for (refusals, arrives) in [(2, true), (3, false)] {
        let server = MockServer::start().await;
        server.set(|s| s.versions_required = true);
        server.put_file("/alice/a.txt", "theirs");
        let client = Client::of(&server);
        client.names("/").await;
        // After this the client knows that it has to ask before each upload.
        client.saved("/a.txt", "first", &Expected::Anything).await;
        // It asks for the version each time, and is then told that this is not the one any more.
        let late = [None, Some(Failure::Status(412))];
        server.plan(late.iter().cloned().cycle().take(2 * refusals));
        let second = client.upload("/a.txt", "second", &Expected::Anything).await;
        let content = server.text("/alice/a.txt");
        if arrives {
            second.unwrap();
            assert_eq!(content.as_deref(), Some("second"));
        } else {
            assert_eq!(second.unwrap_err().kind(), ErrorKind::Changed);
            assert_eq!(content.as_deref(), Some("first"));
        }
    }
}

/// LWS requires one only on the answers to `GET` and `HEAD`.
#[tokio::test]
async fn an_etag_missing_after_a_change_is_asked_for() {
    let server = MockServer::start().await;
    server.set(|s| s.etag_on_writes = false);
    let client = Client::of(&server);
    let created = client.saved("/e.txt", "one", &Expected::Nothing).await;
    let updated = client.saved("/e.txt", "two", &version(&created)).await;
    let updated = version(&updated);
    server.put_file("/alice/e.txt", "theirs");
    let kind = client.refused("/e.txt", "three", &updated).await;
    assert_eq!(kind, ErrorKind::Changed);
    assert_eq!(server.text("/alice/e.txt").as_deref(), Some("theirs"));
}

#[tokio::test]
async fn a_changed_file_is_listed_again() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "1");
    let client = Client::of(&server);
    let size = async || {
        let found = client.storage.stat(&path("/a.txt")).await;
        found.unwrap().map(|a| a.size)
    };
    assert_eq!(size().await, Some(1));
    client.saved("/a.txt", "12345", &Expected::Anything).await;
    assert_eq!(size().await, Some(5));
    client.storage.delete(&path("/a.txt"), false).await.unwrap();
    assert_eq!(size().await, None);
}

// ---------------------------------------------------------------------- the listing

/// A client that only reads a directory again after a minute, unless it has to.
fn rarely_listing(server: &MockServer) -> Client {
    let rarely = Options {
        listing_ttl: Duration::from_secs(60),
        ..options()
    };
    Client::with(server, None, rarely)
}

/// With many files in it, reading the directory again after each change would take ever longer.
#[tokio::test]
async fn a_directory_is_not_read_again_after_each_change() {
    for (put_creates, stated) in [
        (PutCreates::Nothing, true),
        (PutCreates::WhatIsAskedFor, true),
        (PutCreates::WhatIsAskedFor, false), // neither an `ETag` nor a date
    ] {
        let server = MockServer::start().await;
        server.set(|s| (s.put_creates, s.etag_on_writes) = (put_creates, stated));
        server.put_file("/alice/there.txt", "there since 2025");
        let client = rarely_listing(&server);
        let storage = &client.storage;
        client.saved("/there.txt", "new", &Expected::Anything).await;
        for i in 0..20 {
            let p = format!("/f{i}.txt");
            assert_eq!(storage.stat(&path(&p)).await.unwrap(), None);
            let stored = client.saved(&p, "new", &Expected::Nothing).await;
            if i % 2 == 0 {
                client.saved(&p, "changed", &version(&stored)).await;
            }
            if i % 5 == 0 {
                storage.delete(&path(&p), false).await.unwrap();
            }
        }
        if stated {
            storage.create_directory(&path("/d")).await.unwrap();
            storage.create_directory(&path("/e")).await.unwrap();
            storage.delete(&path("/e"), true).await.unwrap();
        }
        // All of this is known without asking again, and is what the server says, too.
        let fresh = Client::of(&server);
        let names = fresh.names("/").await;
        assert_eq!(names.len(), 17 + usize::from(stated));
        for name in names {
            let p = path(&format!("/{name}"));
            let known = storage.stat(&p).await.unwrap();
            assert!(known.is_some(), "{name}");
            assert_eq!(known, fresh.storage.stat(&p).await.unwrap(), "{name}");
        }
        for gone in ["/f0.txt", "/f5.txt", "/e"] {
            assert_eq!(storage.stat(&path(gone)).await.unwrap(), None, "{gone}");
        }
        assert_eq!(server.count("GET /alice/"), 2, "one by each client");
    }
}

/// LWS does not require a server to state it then.
#[tokio::test]
async fn the_date_of_something_new_is_asked_for_if_it_is_not_stated() {
    let server = MockServer::start().await;
    server.set(|s| s.etag_on_writes = false);
    let client = rarely_listing(&server);
    client.names("/").await;
    client.storage.create_directory(&path("/d")).await.unwrap();
    client.saved("/a.txt", "new", &Expected::Nothing).await;
    let fresh = Client::of(&server);
    for p in ["/d", "/a.txt"] {
        let known = client.storage.stat(&path(p)).await.unwrap().unwrap();
        assert!(known.modified.is_some(), "{p}");
        assert_eq!(Some(known), fresh.storage.stat(&path(p)).await.unwrap());
    }
}

#[tokio::test]
async fn nothing_is_shown_any_more_where_a_directory_was_moved_from() {
    let server = MockServer::start().await;
    server.set(|s| s.movable = vec!["Container"]);
    server.put_file("/alice/a/sub/x.txt", "x");
    server.mkdir("/alice/b/");
    let client = rarely_listing(&server);
    for directory in ["/", "/a", "/a/sub", "/b"] {
        client.names(directory).await;
    }
    let storage = &client.storage;
    let moved = storage.relocate(&path("/a"), true, &path("/b")).await;
    assert_eq!(moved.unwrap(), Some(path("/b/a")));
    for gone in ["/a", "/a/sub", "/a/sub/x.txt"] {
        assert_eq!(storage.stat(&path(gone)).await.unwrap(), None, "{gone}");
    }
    let there = storage.stat(&path("/b/a/sub/x.txt")).await.unwrap();
    assert_eq!(there.unwrap().size, 1);
}

/// It can tell how things were before the change.
#[tokio::test]
async fn a_listing_that_was_asked_for_before_a_change_is_not_kept() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    let client = Arc::new(rarely_listing(&server));
    client.names("/").await;
    server.set(|s| s.delay = Duration::from_millis(300));
    let before = server.count("GET /alice/");
    let slow = tokio::spawn({
        let client = client.clone();
        async move { client.names("/").await }
    });
    while server.count("GET /alice/") == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    server.set(|s| s.delay = Duration::ZERO);
    let storage = &client.storage;
    storage.delete(&path("/a.txt"), false).await.unwrap();
    assert_eq!(slow.await.unwrap(), ["a.txt"]);
    assert_eq!(storage.stat(&path("/a.txt")).await.unwrap(), None);
}

/// A directory of the mount has room for one of them.
#[tokio::test]
async fn another_member_with_the_name_of_one_that_was_deleted_shows() {
    let server = MockServer::start().await;
    server.add_file("/id/1/a.txt", ROOT, "first", "text/plain");
    server.add_file("/id/2/a.txt", ROOT, "the second", "text/plain");
    let client = rarely_listing(&server);
    let size = async || {
        let found = client.storage.stat(&path("/a.txt")).await;
        found.unwrap().map(|a| a.size)
    };
    assert_eq!(size().await, Some(5));
    let delete = async || client.storage.delete(&path("/a.txt"), false).await;
    delete().await.unwrap();
    assert_eq!(size().await, Some(10));
    delete().await.unwrap();
    assert_eq!(size().await, None);
}

/// A directory can take the place of a file, and the other way round.
#[tokio::test]
async fn what_was_in_a_directory_is_forgotten_with_it() {
    let server = MockServer::start().await;
    server.put_file("/alice/a/x.txt", "x");
    let client = rarely_listing(&server);
    let storage = &client.storage;
    client.names("/a").await;
    storage.delete(&path("/a/x.txt"), false).await.unwrap();
    storage.delete(&path("/a"), true).await.unwrap();
    client.saved("/a", "a file", &Expected::Nothing).await;
    assert_eq!(storage.stat(&path("/a/x.txt")).await.unwrap(), None);
    storage.delete(&path("/a"), false).await.unwrap();
    storage.create_directory(&path("/a")).await.unwrap();
    client.saved("/a/x.txt", "longer", &Expected::Nothing).await;
    let found = storage.stat(&path("/a/x.txt")).await.unwrap();
    assert_eq!(found.unwrap().size, 6);
}

// ---------------------------------------------------------------------- deleting

#[tokio::test]
async fn a_directory_with_members_is_not_deleted() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/x.txt", "x");
    let client = Client::of(&server);
    let delete = async |p: &str, directory| {
        let deleted = client.storage.delete(&path(p), directory).await;
        deleted.map_err(|e| e.kind())
    };
    assert_eq!(delete("/d", true).await, Err(ErrorKind::NotEmpty));
    assert!(server.exists("/alice/d/x.txt"));
    assert_eq!(delete("/d/x.txt", false).await, Ok(()));
    assert_eq!(delete("/d", true).await, Ok(()));
    assert!(!server.exists("/alice/d/"));
    assert_eq!(delete("/d", true).await, Err(ErrorKind::NotFound));
    assert_eq!(delete("/", true).await, Err(ErrorKind::Forbidden));
    assert_eq!(server.count("DELETE /alice/"), 0);
}

#[tokio::test]
async fn what_is_gone_is_deleted() {
    let server = MockServer::start().await;
    for status in [404, 410] {
        server.put_file("/alice/g.txt", "g");
        let client = Client::of(&server);
        client.names("/").await;
        server.set(|s| s.delete_status = Some(status));
        client.storage.delete(&path("/g.txt"), false).await.unwrap();
        server.set(|s| s.delete_status = None);
    }
}

#[tokio::test]
async fn a_conflict_over_a_file_is_not_about_a_full_directory() {
    let server = MockServer::start().await;
    server.put_file("/alice/c.txt", "c");
    server.set(|s| s.delete_status = Some(409));
    let client = Client::of(&server);
    let refused = client.storage.delete(&path("/c.txt"), false).await;
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::Conflict);
}

// ---------------------------------------------------------------------- failures

#[tokio::test]
async fn a_change_that_the_server_puts_off_is_tried_again() {
    let later = Failure::RetryAfter(503, "0".into());
    for (put_creates, requests) in [
        (PutCreates::Nothing, [4, 3, 3]), // the first `PUT` is refused at once
        (PutCreates::WhatIsAskedFor, [6, 0, 3]),
    ] {
        let server = MockServer::start().await;
        server.set(|s| s.put_creates = put_creates);
        let client = Client::of(&server);
        client.names("/").await;
        server.fail_next(2, later.clone());
        if put_creates == PutCreates::Nothing {
            server.plan([None, Some(later.clone()), Some(later.clone())]);
        }
        let created = client.saved("/a.txt", "v1", &Expected::Nothing).await;
        server.fail_next(2, later.clone());
        client.saved("/a.txt", "v2", &version(&created)).await;
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some("v2"));
        server.fail_next(2, later.clone());
        client.storage.delete(&path("/a.txt"), false).await.unwrap();
        let sent = ["PUT", "POST", "DELETE"].map(|method| server.count_method(method));
        assert_eq!(sent, requests, "{put_creates:?}");
        assert_eq!(server.created().len(), 1);
    }
}

/// The answer was lost, so the resource may have been created: again would make two of them.
#[tokio::test]
async fn a_new_file_is_not_sent_again_after_a_lost_connection() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = MockServer::start().await;
        server.set(|s| s.put_creates = put_creates);
        let client = Client::of(&server);
        client.names("/").await;
        // The answer to the request that creates it.
        let refused = usize::from(put_creates == PutCreates::Nothing);
        server.fail_after(refused, Failure::Disconnect);
        let kind = client.refused("/a.txt", "v1", &Expected::Nothing).await;
        assert_eq!(kind, ErrorKind::Io);
        assert_eq!(server.created(), ["/alice/a.txt"]);

        // The next attempt finds it. Replacing or deleting twice does no harm.
        let kind = client.refused("/a.txt", "v1", &Expected::Nothing).await;
        assert_eq!(kind, ErrorKind::Exists);
        assert_eq!(server.count("PUT /alice/a.txt"), 1);
        server.fail_next(1, Failure::Disconnect);
        client.saved("/a.txt", "v2", &Expected::Anything).await;
        assert_eq!(server.count("PUT /alice/a.txt"), 3);
        server.fail_next(1, Failure::Disconnect);
        client.storage.delete(&path("/a.txt"), false).await.unwrap();
        assert_eq!(server.count("DELETE /alice/a.txt"), 2);
    }
}

/// Where no connection was made, nothing was created.
#[tokio::test]
async fn a_new_file_is_sent_again_if_the_server_could_not_be_reached() {
    let server = MockServer::start().await;
    server.set(|s| s.close_connections = true); // or the file could be sent on an old one
    let patient = Options {
        attempts: 20,
        ..options()
    };
    let client = Client::with(&server, None, patient);
    client.names("/").await;
    let address: SocketAddr = server.origin()["http://".len()..].parse().unwrap();
    server.stop().await;
    // Windows itself tries to connect for some 2 s before it reports that nobody answers.
    let down = Duration::from_millis(if cfg!(windows) { 2500 } else { 50 });
    let restarted = async {
        tokio::time::sleep(down).await;
        loop {
            // Until the port is free.
            if let Ok(server) = MockServer::start_on(address.port()).await {
                return server;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    };
    let upload = client.saved("/a.txt", "v1", &Expected::Nothing);
    let (_, server) = tokio::join!(upload, restarted);
    assert_eq!(server.requests(), ["PUT /alice/a.txt", "POST /alice/"]);
}

#[tokio::test]
async fn a_large_upload_may_take_its_time_but_not_stand_still() {
    let server = MockServer::start().await;
    let timeout = Duration::from_millis(200);
    let options = Options {
        timeout,
        ..options()
    };
    let client = Client::with(&server, None, options);
    let content = "0123456789abcdef".repeat(4 * 1024 * 1024); // more than the system buffers
    let file = client.file(&content);
    let upload = async || {
        let started = Instant::now();
        let stored = client
            .storage
            .upload(&path("/big"), &file, "text/plain", &Expected::Anything)
            .await;
        (stored.map_err(|e| e.kind()), started.elapsed())
    };
    server.set(|s| s.read_pause = Duration::from_millis(5));
    let (stored, took) = upload().await;
    assert_eq!(stored.unwrap().path, path("/big"));
    assert!(took > timeout * 2, "the test is too quick: {took:?}");
    assert!(server.text("/alice/big").unwrap() == content);

    server.set(|s| s.read_pause = Duration::ZERO);
    server.fail_next(1, Failure::Stall);
    let (stored, took) = upload().await;
    assert_eq!(stored, Err(ErrorKind::Io));
    assert!(took < timeout * 20, "{took:?}");
}

#[tokio::test]
async fn an_upload_whose_token_is_refused_is_sent_again_with_a_new_one() {
    let server = MockServer::start().await;
    server.set(|s| s.put_creates = PutCreates::WhatIsAskedFor);
    server.put_file("/alice/a.txt", "v1");
    for (p, expected) in [
        ("/a.txt", Expected::Anything),
        ("/b.txt", Expected::Nothing),
    ] {
        server.set(|s| s.required_token = Some("first".into()));
        let tokens = Arc::new(Renewed::from("first"));
        let client = Client::with(&server, Some(tokens), options());
        client.names("/").await;
        server.set(|s| s.required_token = Some("second".into()));
        client.saved(p, "v2", &expected).await;
        server.set(|s| s.required_token = Some("third".into()));
        let kind = client.refused("/a.txt", "v3", &Expected::Anything).await;
        assert_eq!(kind, ErrorKind::Forbidden);
    }
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("v2"));
    assert_eq!(server.text("/alice/b.txt").as_deref(), Some("v2"));
    assert_eq!(server.created(), [ROOT.to_owned() + "b.txt"]);
    assert_eq!(server.count_method("POST"), 0, "for want of a token");
}
