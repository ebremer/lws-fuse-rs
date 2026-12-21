//! Reading a storage, against the mock LWS server.

mod common;

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::{Duration, Instant, UNIX_EPOCH};

use common::{MOMENT, requested};
use lws_client::auth::{Authenticator, BoxFuture, RequestParts, ResponseParts};
use lws_client::{Error as RequestError, Url};
use lws_fuse_core::storage::{Options, RangeRead, Storage};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::{Failure, MockServer, ROOT};
use serde_json::json;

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

fn mounted(server: &MockServer) -> Storage {
    with(server, options())
}

fn with(server: &MockServer, options: Options) -> Storage {
    Storage::at(Url::parse(&server.root()).unwrap(), None, options).unwrap()
}

async fn open(url: &str) -> Result<Storage> {
    Storage::open(Url::parse(url).unwrap(), None, options()).await
}

/// The names in a directory, and whether each is a directory.
async fn names(storage: &Storage, directory: &str) -> BTreeMap<String, bool> {
    let listing = storage.list(&path(directory)).await.unwrap();
    let members = listing.members().map(|m| (m.name.clone(), m.directory));
    members.collect()
}

fn are(expected: &[(&str, bool)]) -> BTreeMap<String, bool> {
    let expected = expected.iter().map(|(n, d)| ((*n).to_owned(), *d));
    expected.collect()
}

async fn read(storage: &Storage, p: &str, offset: u64, length: usize) -> Result<String> {
    let read = storage.read_range(&path(p), offset, length).await?;
    Ok(String::from_utf8(read.data).unwrap())
}

// ---------------------------------------------------------------------- attributes

#[tokio::test]
async fn attributes_come_from_the_listing_of_the_directory() {
    let server = MockServer::start().await;
    server.put_file("/alice/notes.txt", "hello");
    server.mkdir("/alice/docs/");
    let storage = mounted(&server);

    let file = storage.stat(&path("/notes.txt")).await.unwrap().unwrap();
    assert!(!file.directory);
    assert_eq!(file.size, 5);
    let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
    assert_eq!(file.modified, Some(new_year));
    assert_eq!(file.media_type.as_deref(), Some("text/plain"));
    let docs = storage.stat(&path("/docs")).await.unwrap().unwrap();
    assert!(docs.directory);
    assert_eq!(storage.stat(&path("/nope")).await.unwrap(), None);
    assert_eq!(storage.stat(&path("/nope/deeper")).await.unwrap(), None);
    assert_eq!(storage.stat(&path("/notes.txt/x")).await.unwrap(), None);
    assert_eq!(server.requests(), ["GET /alice/"], "one listing for all");

    let root = storage.stat(&path("/")).await.unwrap().unwrap();
    assert!(root.directory);
}

#[tokio::test]
async fn a_size_the_listing_leaves_out_comes_from_the_headers() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    server.put_file("/alice/notes.txt", "hello");
    let storage = mounted(&server);

    let file = storage.stat(&path("/notes.txt")).await.unwrap().unwrap();
    assert_eq!(file.size, 5);
    assert!(file.modified.is_some());
    assert_eq!(server.count("HEAD /alice/notes.txt"), 1);
    assert_eq!(server.count_method("GET"), 1);
}

#[tokio::test]
async fn a_size_the_headers_leave_out_too_comes_from_a_range() {
    let server = MockServer::start().await;
    server.set(|s| {
        s.minimal_listing = true;
        s.content_length_on_head = false;
    });
    server.put_file("/alice/s.txt", "12345");
    server.put_file("/alice/empty.txt", "");
    let storage = mounted(&server);

    for (file, size) in [("/s.txt", 5), ("/empty.txt", 0)] {
        let found = storage.stat(&path(file)).await.unwrap().unwrap();
        assert_eq!(found.size, size, "{file}");
    }
    server.set(|s| s.ignore_range = true);
    let found = mounted(&server).stat(&path("/s.txt")).await.unwrap();
    assert_eq!(found.unwrap().size, 5);
}

// ---------------------------------------------------------------------- listings

#[tokio::test]
async fn a_listing_says_what_each_member_is() {
    let server = MockServer::start().await;
    server.add_file("/alice/a.ttl", ROOT, "<s> <p> <o> .", "text/turtle");
    server.put_file("/alice/sub/inner.txt", "not a direct member");
    for earlier_drafts in [false, true] {
        server.set(|s| s.earlier_draft_media = earlier_drafts);
        let storage = mounted(&server);
        let expected = are(&[("a.ttl", false), ("sub", true)]);
        assert_eq!(names(&storage, "/").await, expected);
        let listing = storage.list(&path("/")).await.unwrap();
        let a = listing.get("a.ttl").unwrap();
        assert_eq!(a.size, Some(13));
        assert_eq!(a.media_type.as_deref(), Some("text/turtle"));
        assert_eq!(a.url.as_str(), server.root() + "a.ttl");
    }
}

#[tokio::test]
async fn members_elsewhere_and_the_container_itself_are_left_out() {
    let server = MockServer::start().await;
    let (root, origin) = (server.root(), server.origin());
    let with_user = origin.replace("http://", "http://user:secret@");
    let items = json!([
        {"id": format!("{root}x.json"), "type": ["DataResource", "http://example.org/Custom"]},
        {"id": "/alice/dir/", "type": "https://www.w3.org/ns/lws#Container"},
        {"id": "http://evil.example/alice/stolen.txt", "type": "DataResource"},
        {"id": origin.replace("http:", "https:") + "/alice/other-scheme.txt", "type": "DataResource"},
        {"id": format!("{with_user}/alice/with-user.txt"), "type": "DataResource"},
        {"id": root, "type": "Container"},
        {"type": "DataResource"},
        {"id": "/elsewhere/x.json", "type": "DataResource", "size": 99},
    ]);
    let listing = json!({"type": "Container", "items": items});
    server.override_listing(ROOT, listing.to_string());
    let storage = mounted(&server);

    let expected = are(&[("x.json", false), ("x (2).json", false), ("dir", true)]);
    assert_eq!(names(&storage, "/").await, expected);
    let listing = storage.list(&path("/")).await.unwrap();
    let first = listing.get("x.json").unwrap();
    assert_eq!(
        first.url.as_str(),
        root + "x.json",
        "where the hierarchy has it"
    );
    let second = listing.get("x (2).json").unwrap();
    assert_eq!(second.url.as_str(), origin + "/elsewhere/x.json");
}

#[tokio::test]
async fn a_listing_is_read_to_its_last_page() {
    let server = MockServer::start().await;
    server.set(|s| s.page_size = 2);
    for i in 0..5 {
        server.put_file(&format!("/alice/f{i}.txt"), "x");
    }
    assert_eq!(names(&mounted(&server), "/").await.len(), 5);
    let pages = ["GET /alice/", "GET /alice/?page=1", "GET /alice/?page=2"];
    assert_eq!(server.requests(), pages);
}

/// Answers repeat every link in the resource's linkset, those about other resources too: a `next`
/// about another resource is not the listing's next page.
#[tokio::test]
async fn only_a_next_link_about_the_page_is_followed() {
    let server = MockServer::start().await;
    server.set(|s| {
        s.user_defined_links = true;
        s.page_size = 2;
    });
    server.put_file("/alice/a.txt", "a");
    server.put_file("/alice/b.txt", "b");
    server.mkdir("/alice/sub/");

    let expected = are(&[("a.txt", false), ("b.txt", false), ("sub", true)]);
    assert_eq!(names(&mounted(&server), "/").await, expected);
    assert_eq!(server.requests(), ["GET /alice/", "GET /alice/?page=1"]);
}

/// Or a listing could lead the client, and its credentials, to another server.
#[tokio::test]
async fn a_listing_that_continues_on_another_origin_is_refused() {
    let server = MockServer::start().await;
    let other_scheme = server.root().replace("http:", "https:");
    for next in ["http://evil.example/alice/?page=1", &other_scheme] {
        server.set(|s| s.next_page = Some(next.to_owned()));
        let e = mounted(&server).list(&path("/")).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Io);
        let message = e.to_string();
        assert!(
            message.contains("outside the storage's origin"),
            "{message}"
        );
    }
}

#[tokio::test]
async fn a_listing_whose_pages_go_round_in_a_circle_ends() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.set(|s| s.next_page = Some("/alice/?page=0".into()));
    assert_eq!(names(&mounted(&server), "/").await.len(), 1);
    assert_eq!(server.requests(), ["GET /alice/", "GET /alice/?page=0"]);
}

#[tokio::test]
async fn exposed_metadata_does_not_replace_the_servers_own() {
    let server = MockServer::start().await;
    server.set(|s| s.exposed_metadata = true);
    server.put_file("/alice/notes.txt", "hello");
    let file = mounted(&server).stat(&path("/notes.txt")).await.unwrap();
    let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
    assert_eq!(file.unwrap().modified, Some(new_year), "not 1999");
}

/// For lookups a listing lasts a while. Listing a directory always asks the server.
#[tokio::test]
async fn a_listing_is_read_again_when_it_is_too_old_or_asked_for() {
    let server = MockServer::start().await;
    let listing_ttl = Duration::from_millis(500);
    let storage = with(
        &server,
        Options {
            listing_ttl,
            ..options()
        },
    );
    assert_eq!(storage.stat(&path("/a.txt")).await.unwrap(), None);
    server.put_file("/alice/a.txt", "a");
    assert_eq!(storage.stat(&path("/a.txt")).await.unwrap(), None);
    assert_eq!(server.requests().len(), 1);

    tokio::time::sleep(listing_ttl).await;
    assert!(storage.stat(&path("/a.txt")).await.unwrap().is_some());
    server.put_file("/alice/b.txt", "b");
    assert_eq!(names(&storage, "/").await.len(), 2);
}

#[tokio::test]
async fn listing_what_is_not_there_is_not_found() {
    let server = MockServer::start().await;
    server.put_file("/alice/file.txt", "x");
    let storage = mounted(&server);
    for p in ["/missing", "/file.txt"] {
        let e = storage.list(&path(p)).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{p}");
    }
}

#[tokio::test]
async fn lookups_at_once_share_one_listing() {
    let server = Arc::new(MockServer::start().await);
    server.put_file("/alice/docs/a.txt", "a");
    server.set(|s| s.delay = Duration::from_millis(50));
    let storage = Arc::new(mounted(&server));
    let lookups: Vec<_> = (0..20)
        .map(|_| {
            let storage = storage.clone();
            tokio::spawn(async move { storage.stat(&path("/docs/a.txt")).await })
        })
        .collect();
    for lookup in lookups {
        assert_eq!(lookup.await.unwrap().unwrap().unwrap().size, 1);
    }
    assert_eq!(server.requests(), ["GET /alice/", "GET /alice/docs/"]);
}

/// With the server gone, those waiting for the same listing must not each wait for it in turn.
#[tokio::test]
async fn lookups_at_once_share_a_failure_too() {
    let server = MockServer::start().await;
    server.fail_next(1000, Failure::Stall);
    let timeout = Duration::from_millis(300);
    let storage = Arc::new(with(
        &server,
        Options {
            timeout,
            ..options()
        },
    ));
    let started = Instant::now();
    let lookups: Vec<_> = (0..10)
        .map(|_| {
            let storage = storage.clone();
            tokio::spawn(async move { storage.stat(&path("/a.txt")).await })
        })
        .collect();
    for lookup in lookups {
        assert_eq!(lookup.await.unwrap().unwrap_err().kind(), ErrorKind::Io);
    }
    assert_eq!(server.requests().len(), 1);
    assert!(started.elapsed() < timeout * 3, "{:?}", started.elapsed());

    server.fail_next(0, Failure::Stall);
    server.put_file("/alice/a.txt", "back");
    let found = storage.stat(&path("/a.txt")).await.unwrap();
    assert!(found.is_some(), "a failure is not remembered");
}

// ---------------------------------------------------------------------- navigation

#[tokio::test]
async fn paths_are_resolved_through_listings_where_urls_do_not_mirror_the_hierarchy() {
    let server = MockServer::start().await;
    server.add("/id/1/docs", Some(ROOT));
    server.add("/id/2/deep/", Some("/id/1/docs"));
    server.add_file("/id/3/note.txt", "/id/2/deep/", "flat", "text/plain");
    let storage = mounted(&server);

    assert_eq!(
        read(&storage, "/docs/deep/note.txt", 0, 99).await.unwrap(),
        "flat"
    );
    let note = storage.stat(&path("/docs/deep/note.txt")).await.unwrap();
    assert_eq!(note.unwrap().size, 4);
    let requests = [
        "GET /alice/",
        "GET /id/1/docs",
        "GET /id/2/deep/",
        "GET /id/3/note.txt",
    ];
    assert_eq!(server.requests(), requests);
}

#[tokio::test]
async fn a_file_that_is_gone_is_looked_up_again() {
    let server = MockServer::start().await;
    server.add_file("/old/note.txt", ROOT, "old", "text/plain");
    let storage = mounted(&server);
    assert_eq!(read(&storage, "/note.txt", 0, 99).await.unwrap(), "old");

    server.remove("/old/note.txt");
    server.add_file("/new/note.txt", ROOT, "new", "text/plain");
    let e = read(&storage, "/note.txt", 0, 99).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound, "its URL was remembered");
    assert_eq!(read(&storage, "/note.txt", 0, 99).await.unwrap(), "new");
}

/// Where a listing is private, its members are looked for at the URLs that mirror the hierarchy, and
/// the `type` links about each tell its kind, not those about others.
#[tokio::test]
async fn members_of_a_private_listing_are_found_by_their_usual_url() {
    let server = MockServer::start().await;
    server.set(|s| s.user_defined_links = true);
    server.put_file("/alice/f.txt", "four");
    server.mkdir("/alice/d/");
    let storage = mounted(&server);

    server.fail_next(1, Failure::Status(403));
    let file = storage.stat(&path("/f.txt")).await.unwrap().unwrap();
    assert!(!file.directory);
    assert_eq!(file.size, 4);
    server.fail_next(1, Failure::Status(403));
    let directory = storage.stat(&path("/d")).await.unwrap().unwrap();
    assert!(directory.directory);
    server.add("/alice/no-slash", Some(ROOT));
    server.fail_next(1, Failure::Status(403));
    let directory = storage.stat(&path("/no-slash")).await.unwrap().unwrap();
    assert!(directory.directory);
    server.fail_next(1, Failure::Status(403));
    assert_eq!(storage.stat(&path("/nope")).await.unwrap(), None);
}

// ---------------------------------------------------------------------- content

/// Somebody can change the file between two requests for parts of it. That is not passed on as one.
#[tokio::test]
async fn what_is_read_of_two_versions_is_refused() {
    let server = MockServer::start().await;
    server.put_file("/alice/digits.txt", "0123456789");
    server.set(|s| (s.max_range, s.delay) = (Some(5), MOMENT));
    let storage = mounted(&server);
    let digits = path("/digits.txt");
    let change = async {
        requested(&server, "GET /alice/digits.txt").await;
        tokio::time::sleep(MOMENT / 2).await; // the answer is made by then, but not sent
        server.put_file("/alice/digits.txt", "abcdefghij");
    };
    let (read, ()) = tokio::join!(storage.read_range(&digits, 0, 10), change);
    assert_eq!(read.unwrap_err().kind(), ErrorKind::Changed);
    let read = storage.read_range(&digits, 0, 10).await.unwrap();
    assert_eq!(read.data, b"abcdefghij");
    assert!(read.etag.is_some());
}

#[tokio::test]
async fn reads_only_the_range_asked_for() {
    let server = MockServer::start().await;
    server.put_file("/alice/digits.txt", "0123456789");
    let storage = mounted(&server);

    let part = storage
        .read_range(&path("/digits.txt"), 2, 3)
        .await
        .unwrap();
    let expected = RangeRead {
        data: b"234".to_vec(),
        range_ignored: false,
        etag: storage.etag(&path("/digits.txt")).await.unwrap(),
        modified: storage
            .stat(&path("/digits.txt"))
            .await
            .unwrap()
            .unwrap()
            .modified,
    };
    assert!(expected.etag.is_some() && expected.modified.is_some());
    assert_eq!(part, expected);
    for (offset, length, text) in [
        (8, 100, "89"),
        (0, 10, "0123456789"),
        (10, 5, ""), // at the end, and beyond it
        (99, 5, ""),
        (3, 0, ""),
    ] {
        let got = read(&storage, "/digits.txt", offset, length).await.unwrap();
        assert_eq!(got, text, "{length} bytes from {offset}");
    }
    let e = read(&storage, "/nope", 0, 10).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
}

#[tokio::test]
async fn a_server_that_ignores_ranges_is_noticed() {
    let server = MockServer::start().await;
    server.set(|s| s.ignore_range = true);
    server.put_file("/alice/digits.txt", "0123456789");
    let storage = mounted(&server);

    let part = storage
        .read_range(&path("/digits.txt"), 2, 3)
        .await
        .unwrap();
    assert_eq!(part.data, b"234");
    assert!(part.range_ignored);
    assert_eq!(read(&storage, "/digits.txt", 20, 3).await.unwrap(), "");
}

/// A short answer must not look like the end of the file.
#[tokio::test]
async fn a_server_that_sends_less_than_asked_is_asked_for_the_rest() {
    let server = MockServer::start().await;
    server.set(|s| s.max_range = Some(4));
    server.put_file("/alice/digits.txt", "0123456789");
    let storage = mounted(&server);
    let got = read(&storage, "/digits.txt", 1, 100).await.unwrap();
    assert_eq!(got, "123456789");
    assert_eq!(server.count("GET /alice/digits.txt"), 3);
    assert_eq!(read(&storage, "/digits.txt", 1, 5).await.unwrap(), "12345");
}

/// Taking it for the one asked for would corrupt the file.
#[tokio::test]
async fn another_range_than_the_one_asked_for_is_an_error() {
    let server = MockServer::start().await;
    server.put_file("/alice/digits.txt", "0123456789");
    server.set(|s| s.range_shift = 1);
    let e = read(&mounted(&server), "/digits.txt", 2, 3).await;
    assert_eq!(e.unwrap_err().kind(), ErrorKind::Io);
}

#[tokio::test]
async fn a_download_too_large_for_the_disk_fails_before_it_starts() {
    let server = MockServer::start().await;
    server.put_file("/alice/huge.bin", "not really");
    let storage = mounted(&server);
    storage.stat(&path("/huge.bin")).await.unwrap();
    server.set(|s| s.claimed_length = Some(1 << 62));
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("huge.bin");
    let e = storage.download(&path("/huge.bin"), &target).await;
    assert_eq!(e.unwrap_err().kind(), ErrorKind::NoSpace);
    assert!(!target.exists());
}

#[tokio::test]
async fn a_download_is_saved_with_what_the_server_says_about_it() {
    let server = MockServer::start().await;
    server.add_file("/alice/d.bin", ROOT, vec![1, 2, 3], "application/x-thing");
    let storage = mounted(&server);
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("d.bin");
    std::fs::write(&target, "something longer").unwrap();

    let saved = storage.download(&path("/d.bin"), &target).await.unwrap();
    let saved = saved.unwrap();
    assert_eq!(saved.length, 3);
    assert_eq!(saved.media_type.as_deref(), Some("application/x-thing"));
    assert!(saved.etag.is_some() && saved.modified.is_some());
    assert_eq!(std::fs::read(&target).unwrap(), [1, 2, 3]);
    let missing = storage.download(&path("/missing"), &target).await;
    assert_eq!(missing.unwrap(), None);
}

// ---------------------------------------------------------------------- failures

/// The requests for `r.txt` and the result of reading it, after its path has been resolved, while
/// the server fails.
async fn while_failing(
    times: usize,
    failure: Failure,
    options: Options,
) -> (usize, Result<String>) {
    let server = MockServer::start().await;
    server.put_file("/alice/r.txt", "all right");
    let storage = with(&server, options);
    storage.stat(&path("/r.txt")).await.unwrap();
    server.fail_next(times, failure);
    let result = read(&storage, "/r.txt", 0, 99).await;
    (server.count("GET /alice/r.txt"), result)
}

#[tokio::test]
async fn passing_failures_are_tried_again() {
    for failure in [
        Failure::RetryAfter(503, "0".into()),
        Failure::RetryAfter(429, "Wed, 01 Jan 2025 00:00:00 GMT".into()),
        Failure::Status(503),
        Failure::Disconnect,
        Failure::CutBody,
    ] {
        let (requests, result) = while_failing(2, failure.clone(), options()).await;
        assert_eq!(result.unwrap(), "all right", "{failure:?}");
        assert_eq!(requests, 3, "{failure:?}");
    }
}

#[tokio::test]
async fn lasting_failures_are_reported_after_three_attempts() {
    for (failure, kind) in [
        (Failure::Status(429), ErrorKind::Busy),
        (Failure::Disconnect, ErrorKind::Io),
    ] {
        let (requests, result) = while_failing(10, failure.clone(), options()).await;
        assert_eq!(result.unwrap_err().kind(), kind, "{failure:?}");
        assert_eq!(requests, 3, "{failure:?}");
    }
}

#[tokio::test]
async fn other_failures_are_reported_at_once() {
    for (failure, kind) in [
        (Failure::RetryAfter(503, "3600".into()), ErrorKind::Busy),
        (Failure::Status(500), ErrorKind::Io),
        (Failure::Status(403), ErrorKind::Forbidden),
    ] {
        let (requests, result) = while_failing(1, failure.clone(), options()).await;
        assert_eq!(result.unwrap_err().kind(), kind, "{failure:?}");
        assert_eq!(requests, 1, "{failure:?}");
    }
}

#[tokio::test]
async fn a_server_that_goes_silent_is_given_up_on() {
    for failure in [Failure::Stall, Failure::StallBody] {
        let timeout = Duration::from_millis(200);
        let options = Options {
            timeout,
            ..options()
        };
        let started = Instant::now();
        let (requests, result) = while_failing(1, failure.clone(), options).await;
        let e = result.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::Io, "{failure:?}");
        assert!(e.to_string().contains("no answer"), "{e}");
        assert_eq!(requests, 1, "{failure:?}");
        assert!(started.elapsed() < Duration::from_secs(3), "{failure:?}");
    }
}

/// The time limit is on silence, not on the whole transfer.
#[tokio::test]
async fn a_slow_transfer_is_not_cut_off() {
    let server = MockServer::start().await;
    let content = "0123456789".repeat(8);
    server.put_file("/alice/slow.txt", content.clone());
    let timeout = Duration::from_millis(400);
    let storage = with(
        &server,
        Options {
            timeout,
            ..options()
        },
    );
    storage.stat(&path("/slow.txt")).await.unwrap();
    server.set(|s| s.trickle = Some(Duration::from_millis(50)));

    let started = Instant::now();
    let got = read(&storage, "/slow.txt", 0, 999).await.unwrap();
    assert_eq!(got, content);
    assert!(started.elapsed() > timeout * 2, "{:?}", started.elapsed());
}

/// Cannot obtain a credential.
struct NoCredentials;

impl Authenticator for NoCredentials {
    fn authorize<'a>(&'a self, _: &'a mut RequestParts) -> BoxFuture<'a, lws_client::Result<()>> {
        Box::pin(async {
            Err(RequestError::Authentication {
                message: "the token endpoint is unreachable".into(),
                error: None,
                error_description: None,
            })
        })
    }

    fn handle_challenge<'a>(
        &'a self,
        _: &'a RequestParts,
        _: &'a ResponseParts,
    ) -> BoxFuture<'a, lws_client::Result<bool>> {
        Box::pin(async { Ok(false) })
    }
}

#[tokio::test]
async fn without_a_credential_permission_is_denied_and_nothing_is_sent() {
    let server = MockServer::start().await;
    let root = Url::parse(&server.root()).unwrap();
    let storage = Storage::at(root, Some(Arc::new(NoCredentials)), options()).unwrap();
    let e = storage.stat(&path("/x")).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::Forbidden);
    assert!(server.requests().is_empty());
}

// ---------------------------------------------------------------------- discovery

#[tokio::test]
async fn a_storage_description_leads_to_its_root() {
    let server = MockServer::start().await;
    server.put_file("/alice/x.txt", "x");
    for earlier_drafts in [false, true] {
        server.set(|s| s.earlier_draft_media = earlier_drafts);
        let storage = open(&server.description()).await.unwrap();
        assert_eq!(storage.root().as_str(), server.root());
        assert_eq!(read(&storage, "/x.txt", 0, 9).await.unwrap(), "x");
        let storage = open(&server.root()).await.unwrap();
        assert_eq!(
            storage.root().as_str(),
            server.root(),
            "a container is itself"
        );
    }
    server.set(|s| s.root_conforms_to = json!(["https://specs.example/lws-core/next/"]));
    let storage = open(&server.description()).await.unwrap();
    assert_eq!(storage.root().as_str(), server.root(), "an unknown version");
}

/// The description is public. `lws-server` says that the root does not exist to who may not read it.
#[tokio::test]
async fn a_storage_whose_root_is_hidden_is_not_opened() {
    let server = MockServer::start().await;
    server.remove(ROOT);
    let hidden = open(&server.description()).await.map(drop).unwrap_err();
    assert_eq!(hidden.kind(), ErrorKind::NotFound);
    let message = hidden.to_string();
    assert!(message.contains("you may not see it"), "{message}");
}

/// Its members can be found without a listing.
#[tokio::test]
async fn a_storage_whose_root_cannot_be_listed_is_opened() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "a");
    server.fail_after(1, Failure::Status(403));
    let storage = open(&server.description()).await.unwrap();
    assert_eq!(read(&storage, "/a.txt", 0, 10).await.unwrap(), "a");
}

#[tokio::test]
async fn a_root_is_used_exactly_as_the_description_names_it() {
    let server = MockServer::start().await;
    let unslashed = server.root().trim_end_matches('/').to_owned();
    server.add("/alice", None);
    server.set(|s| s.description_root = Some(unslashed.clone()));
    let storage = open(&server.description()).await.unwrap();
    assert_eq!(storage.root().as_str(), unslashed);
}

#[tokio::test]
async fn a_typed_url_without_its_last_slash_still_finds_the_container() {
    let server = MockServer::start().await;
    let storage = open(server.root().trim_end_matches('/')).await.unwrap();
    assert_eq!(storage.root().as_str(), server.root());
}

#[tokio::test]
async fn a_url_that_cannot_be_mounted_is_an_error() {
    let server = MockServer::start().await;
    let kind = |result: Result<Storage>| result.err().map(|e| e.kind());
    let nothing = open(&(server.origin() + "/nothing")).await;
    assert_eq!(kind(nothing), Some(ErrorKind::NotFound));
    for url in [
        "ftp://storage.example/",
        "https://user:secret@storage.example/",
    ] {
        assert_eq!(kind(open(url).await), Some(ErrorKind::Invalid), "{url}");
    }
    server.set(|s| s.description_root = Some("http://[bad".into()));
    let malformed = open(&server.description()).await;
    assert_eq!(kind(malformed), Some(ErrorKind::Invalid));
}

#[tokio::test]
async fn a_url_that_cannot_be_checked_is_taken_for_a_container() {
    let server = MockServer::start().await;
    server.put_file("/alice/x.txt", "x");
    server.fail_next(1, Failure::Status(500));
    let storage = open(&server.root()).await.unwrap();
    assert_eq!(names(&storage, "/").await, are(&[("x.txt", false)]));
}
