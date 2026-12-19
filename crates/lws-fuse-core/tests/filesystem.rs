//! The filesystem, against the mock LWS server and without an operating system.

use std::sync::Arc;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lws_client::Url;
use lws_fuse_core::storage::{self, Storage};
use lws_fuse_core::vfs::{File, Options, Vfs};
use lws_fuse_core::{ErrorKind, StoragePath};
use lws_mock::{Failure, MockServer, ROOT};

fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

fn mounted(server: &MockServer) -> Arc<Vfs> {
    let options = storage::Options {
        backoff: Duration::from_millis(10),
        ..storage::Options::default()
    };
    let root = Url::parse(&server.root()).unwrap();
    let storage = Storage::at(root, None, options).unwrap();
    Vfs::new(storage, Options::default()).unwrap()
}

fn pattern(size: usize) -> Vec<u8> {
    (0..size).map(|i| (i * 31 % 251) as u8).collect()
}

/// Reads a file to its end, `piece` bytes at a time.
async fn read_all(vfs: &Vfs, file: &File, piece: usize) -> Vec<u8> {
    let mut all = Vec::new();
    loop {
        let read = vfs.read(file, all.len() as u64, piece).await.unwrap();
        if read.is_empty() {
            return all;
        }
        all.extend(read);
    }
}

#[tokio::test]
async fn a_listing_answers_for_its_members_and_for_names_it_lacks() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "abc");
    server.mkdir("/alice/sub/");
    let vfs = mounted(&server);

    let entries = vfs.read_dir(&path("/")).await.unwrap();
    let names: Vec<_> = entries.iter().map(|e| e.name.as_str()).collect();
    assert_eq!(names, ["a.txt", "sub"]);
    let a = vfs.stat(&path("/a.txt")).await.unwrap();
    assert_eq!(a, entries[0].info);
    assert_eq!((a.directory, a.size), (false, 3));
    assert_eq!(a.modified, UNIX_EPOCH + Duration::from_secs(1_735_689_600));
    assert!(vfs.stat(&path("/sub")).await.unwrap().directory);
    for probe in ["/desktop.ini", "/Thumbs.db", "/.a.txt.swp", "/desktop.ini"] {
        let e = vfs.stat(&path(probe)).await.unwrap_err();
        assert_eq!(e.kind(), ErrorKind::NotFound, "{probe}");
    }
    assert_eq!(server.requests(), ["GET /alice/"]);
}

#[tokio::test]
async fn a_directory_read_again_at_once_is_not_asked_for_again() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "abc");
    let vfs = mounted(&server);
    for _ in 0..5 {
        assert_eq!(vfs.read_dir(&path("/")).await.unwrap().len(), 1);
    }
    assert_eq!(server.requests(), ["GET /alice/"]);
    server.put_file("/alice/b.txt", "b");
    tokio::time::sleep(Duration::from_millis(1100)).await;
    assert_eq!(vfs.read_dir(&path("/")).await.unwrap().len(), 2);
}

#[tokio::test]
async fn attributes_are_kept_for_a_moment() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    server.put_file("/alice/a.txt", "abc");
    let vfs = mounted(&server);
    for _ in 0..5 {
        assert_eq!(vfs.stat(&path("/a.txt")).await.unwrap().size, 3);
        assert!(vfs.stat(&path("/")).await.unwrap().directory);
    }
    assert_eq!(server.count("HEAD /alice/a.txt"), 1);
    assert_eq!(server.count("HEAD /alice/"), 1);
}

/// Windows shows the sizes along with the names, so they are needed at once.
#[tokio::test]
async fn sizes_a_listing_leaves_out_are_asked_for_together() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    for i in 0..20 {
        server.put_file(&format!("/alice/f{i:02}.txt"), "x".repeat(i));
    }
    server.mkdir("/alice/sub/");
    server.set(|s| s.delay = Duration::from_millis(50));
    let vfs = mounted(&server);

    let started = SystemTime::now();
    // As a task of its own, as an adapter may do it.
    let shared = vfs.clone();
    let listed = tokio::spawn(async move { shared.read_dir(&path("/")).await });
    let entries = listed.await.unwrap().unwrap();
    let sizes: Vec<_> = entries[..20].iter().map(|e| e.info.size).collect();
    assert_eq!(
        sizes,
        (0..20).collect::<Vec<_>>(),
        "in the order of the names"
    );
    assert!(entries[20].info.directory);
    assert_eq!(server.count_method("HEAD"), 20);
    let elapsed = started.elapsed().unwrap();
    assert!(elapsed < Duration::from_millis(600), "{elapsed:?}");
    assert_eq!(vfs.stat(&path("/f07.txt")).await.unwrap().size, 7);
    assert_eq!(server.count_method("HEAD"), 20, "kept from the listing");
}

#[tokio::test]
async fn a_file_that_cannot_be_looked_at_does_not_hide_its_directory() {
    let server = MockServer::start().await;
    server.set(|s| s.minimal_listing = true);
    server.put_file("/alice/a.txt", "abc");
    let vfs = mounted(&server);
    // The listing succeeds; the question for the size, which follows it, does not.
    server.fail_after(1, Failure::Status(500));
    let entries = vfs.read_dir(&path("/")).await.unwrap();
    assert_eq!(entries.len(), 1);
    assert_eq!(entries[0].info.size, 0);
}

#[tokio::test]
async fn a_file_without_a_date_shows_when_it_was_mounted() {
    let server = MockServer::start().await;
    let before = SystemTime::now();
    let listing =
        r#"{"type": "Container", "items": [{"id": "x", "type": "DataResource", "size": 1}]}"#;
    server.override_listing(ROOT, listing);
    server.add_file("/alice/x", ROOT, "x", "text/plain");
    let vfs = mounted(&server);
    let entries = vfs.read_dir(&path("/")).await.unwrap();
    assert_eq!(entries[0].name, "x");
    server.set(|s| s.minimal_listing = true);
    server.mkdir("/alice/sub/");
    server.override_listing(ROOT, r#"{"type": "Container", "items": [{"id": "sub/"}]}"#);
    let sub = &mounted(&server).read_dir(&path("/")).await.unwrap()[0];
    assert!(sub.info.modified >= before, "{:?}", sub.info.modified);
}

#[tokio::test]
async fn small_reads_in_sequence_need_few_requests() {
    let server = MockServer::start().await;
    let data = pattern(3 * 1024 * 1024);
    server.add_file(
        "/alice/big.bin",
        ROOT,
        data.clone(),
        "application/octet-stream",
    );
    let vfs = mounted(&server);
    let file = vfs.open(path("/big.bin"));
    assert!(read_all(&vfs, &file, 4096).await == data);
    assert!(server.count("GET /alice/big.bin") <= 6, "instead of 768");
}

/// As Windows Defender does with every file that was saved.
#[tokio::test]
async fn a_file_opened_again_and_again_is_not_fetched_each_time() {
    let server = MockServer::start().await;
    let data = pattern(1024 * 1024);
    server.add_file("/alice/big.bin", ROOT, data.clone(), "image/png");
    server.put_file("/alice/small.txt", "small");
    let vfs = mounted(&server);
    let read = async |name: &str, offset: u64, length| {
        let file = vfs.open(path(name));
        let read = vfs.read(&file, offset, length).await.unwrap();
        vfs.close(&file).await.unwrap();
        read
    };
    let fetched = |name: &str| server.count(&format!("GET /alice/{name}"));
    assert!(read("/big.bin", 0, 1024 * 1024).await == data);
    for _ in 0..15 {
        assert_eq!(read("/small.txt", 0, 64).await, b"small");
        assert_eq!(read("/small.txt", 3, 64).await, b"ll");
        assert_eq!(read("/big.bin", 0, 64).await, data[..64]);
    }
    assert_eq!((fetched("small.txt"), fetched("big.bin")), (1, 1));
    let end = 1024 * 1024 - 8;
    assert_eq!(read("/big.bin", end, 64).await, data[end as usize..]);
    assert_eq!(fetched("big.bin"), 2, "only the beginning is kept");

    server.put_file("/alice/small.txt", "other");
    tokio::time::sleep(Duration::from_millis(1600)).await;
    assert_eq!(read("/small.txt", 0, 64).await, b"other");
}

#[tokio::test]
async fn from_a_server_that_ignores_ranges_a_file_is_fetched_only_once_more() {
    let server = MockServer::start().await;
    server.set(|s| s.ignore_range = true);
    let data = pattern(1024 * 1024);
    server.add_file(
        "/alice/big.bin",
        ROOT,
        data.clone(),
        "application/octet-stream",
    );
    let vfs = mounted(&server);
    let file = vfs.open(path("/big.bin"));
    assert!(read_all(&vfs, &file, 4096).await == data);
    assert_eq!(server.count("GET /alice/big.bin"), 2);
    assert_eq!(vfs.read(&file, 5, 3).await.unwrap(), data[5..8]);
    assert_eq!(vfs.read(&file, 1 << 40, 3).await.unwrap(), b"");
}

#[tokio::test]
async fn reading_what_is_gone_is_not_found() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "abc");
    let vfs = mounted(&server);
    let file = vfs.open(path("/a.txt"));
    server.remove("/alice/a.txt");
    let e = vfs.read(&file, 0, 10).await.unwrap_err();
    assert_eq!(e.kind(), ErrorKind::NotFound);
}
