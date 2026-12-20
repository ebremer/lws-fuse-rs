//! Changing large files without downloading all of them, against the mock LWS server.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::{File, Options, Position};
use lws_mock::{Failure, MockServer, ROOT};
use tempfile::TempDir;

const FILE: &str = "/alice/big.bin";
const KIB: u64 = 1024;
/// The size of the file that is changed here.
const SIZE: u64 = 1024 * KIB;

fn content() -> Vec<u8> {
    Random(42).bytes(SIZE)
}

/// A server that takes patches, with a large file.
async fn patching_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.patch_window = Some(300 * KIB));
    server.add_file(FILE, ROOT, content(), "image/tiff");
    server
}

fn few_bytes(options: &mut Options) {
    options.partial_from = SIZE / 2;
}

fn mounted(server: &MockServer) -> Mounted {
    Mounted::but(server, few_bytes)
}

fn open(vfs: &Mounted) -> File {
    vfs.open(path("/big.bin"))
}

async fn read(vfs: &Mounted, file: &File, at: u64, length: usize) -> Vec<u8> {
    vfs.read(file, at, length).await.unwrap()
}

/// Reads a whole file piece by piece, as programs do.
async fn whole(vfs: &Mounted, file: &File) -> Vec<u8> {
    let mut whole = Vec::new();
    loop {
        let piece = read(vfs, file, whole.len() as u64, 100_000).await;
        if piece.is_empty() {
            return whole;
        }
        whole.extend(piece);
    }
}

/// How often something of the file was asked for. The first time it is one byte, to see whether the server sends parts.
fn gets(server: &MockServer) -> usize {
    server.count(&format!("GET {FILE}"))
}

fn uploads(server: &MockServer) -> (usize, usize) {
    (server.count_method("PATCH"), server.count_method("PUT"))
}

/// The copies in the recovery directory that have gaps, and how many others there are.
fn saved(vfs: &Mounted) -> (Vec<Vec<u8>>, usize) {
    let found = std::fs::read_dir(vfs.local.path().join("recovery"));
    let found = found.into_iter().flatten().map(|f| f.unwrap().path());
    let (partial, whole): (Vec<_>, Vec<_>) = found
        .filter(|f| f.is_file())
        .partition(|f| f.extension().is_some_and(|e| e == "partial"));
    let partial = partial.iter().map(|f| std::fs::read(f).unwrap());
    (partial.collect(), whole.len())
}

/// A file with only this in it, and zeros for the rest.
fn only(changes: &[(u64, &[u8])]) -> Vec<u8> {
    let mut content = vec![0; SIZE as usize];
    for (at, data) in changes {
        put(&mut content, *at, data);
    }
    content
}

// ---------------------------------------------------------------------- what is fetched

#[tokio::test]
async fn a_change_to_a_large_file_does_not_download_it() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    let file = open(&vfs);
    for (at, data) in [(0, &b"A"[..]), (500_000, b"BCDE"), (SIZE - 1, b"FG")] {
        write(&vfs, &file, at, data).await;
        put(&mut expected, at, data);
    }
    assert_eq!(vfs.info(&file).await.unwrap().size, SIZE + 1);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!((gets(&server), uploads(&server)), (1, (1, 0)));
    assert!(server.patches()[0].len() < 150);
    assert!(
        server.sent() < 10_000,
        "with the listing and the description"
    );
    assert_eq!(server.media_type(FILE).as_deref(), Some("image/tiff"));
    drop(file);
    assert_eq!(vfs.copies(), 0);
}

#[tokio::test]
async fn what_a_program_reads_is_fetched_once_and_has_the_changes() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    let file = open(&vfs);
    for at in [0, 100_000, 100_010, 777_777] {
        write(&vfs, &file, at, b"ours").await;
        put(&mut expected, at, b"ours");
    }
    assert_eq!(read(&vfs, &file, 100_000, 4).await, b"ours");
    assert_eq!(gets(&server), 1, "that is here");
    let piece = read(&vfs, &file, 99_990, 100).await;
    assert_eq!(piece, expected[99_990..100_090]);
    let first = gets(&server);
    assert!(first <= 4, "one for each gap");
    assert!(whole(&vfs, &file).await == expected);
    assert!(gets(&server) < first + 10, "more at a time as it goes on");
    let before = gets(&server);
    assert!(whole(&vfs, &file).await == expected);
    vfs.sync(&file).await.unwrap();
    assert!(whole(&vfs, &file).await == expected);
    assert_eq!(gets(&server), before);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!(uploads(&server), (1, 0));
}

#[tokio::test]
async fn a_file_is_fetched_with_few_requests() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    for (what, most) in [("all at once", 1), ("piece by piece", 5)] {
        let file = open(&vfs);
        write(&vfs, &file, 0, b"!").await;
        expected[0] = b'!';
        let before = gets(&server);
        let all = match most {
            1 => read(&vfs, &file, 0, SIZE as usize).await,
            _ => whole(&vfs, &file).await,
        };
        assert!(all == expected, "{what}");
        let asked = gets(&server) - before;
        assert!(asked <= most, "{what}: {asked}");
        vfs.close(&file).await.unwrap();
    }
}

/// Another program can have the file open, and see the changes.
#[tokio::test]
async fn after_an_upload_the_rest_is_of_the_new_version() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    let file = open(&vfs);
    let reader = open(&vfs);
    for (i, data) in [b"one", b"two", b"six"].into_iter().enumerate() {
        let at = i as u64 * 200_000;
        write(&vfs, &file, at, data).await;
        put(&mut expected, at, data);
        vfs.sync(&file).await.unwrap();
        let around = read(&vfs, &reader, at + 100_000, 10).await;
        assert_eq!(around, expected[at as usize + 100_000..][..10]);
    }
    vfs.close(&file).await.unwrap();
    assert!(whole(&vfs, &reader).await == expected);
    vfs.close(&reader).await.unwrap();
    assert_eq!(uploads(&server), (3, 0));
}

#[tokio::test]
async fn small_files_are_downloaded_before_they_are_changed() {
    let server = patching_server().await;
    server.add_file(FILE, ROOT, vec![7; SIZE as usize / 2 - 1], "image/tiff");
    for (is_known, asked) in [(true, 1), (false, 2)] {
        let vfs = mounted(&server);
        if is_known {
            vfs.size("/big.bin").await; // as systems do before they open a file
        }
        let (before, file) = (gets(&server), open(&vfs));
        write(&vfs, &file, 5, b"!").await;
        assert_eq!(read(&vfs, &file, 4, 3).await, b"\x07!\x07");
        assert_eq!(gets(&server) - before, asked, "{is_known}");
        vfs.close(&file).await.unwrap();
    }
    assert_eq!(uploads(&server), (2, 0));
}

/// The parts have to be of a version that is known, and the server has to take changes without the rest.
#[tokio::test]
async fn a_server_that_cannot_do_it_is_asked_for_the_whole_file() {
    for (what, patched) in [
        ("takes no patches", false),
        ("has weak ETags", false),
        ("ignores ranges", true),
        ("does not say of which version a part is", true),
    ] {
        let server = patching_server().await;
        server.set(|s| match what {
            "takes no patches" => s.patch_window = None,
            "has weak ETags" => s.weak_etags = true,
            "ignores ranges" => s.ignore_range = true,
            _ => s.anonymous_ranges = true,
        });
        let vfs = mounted(&server);
        let file = open(&vfs);
        write(&vfs, &file, 5, b"!").await;
        assert_eq!(gets(&server), 2, "{what}");
        let mut expected = content();
        expected[5] = b'!';
        assert!(whole(&vfs, &file).await == expected, "{what}");
        assert_eq!(gets(&server), 2, "{what}");
        vfs.close(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{what}");
        let counts = (usize::from(patched), usize::from(!patched));
        assert_eq!(uploads(&server), counts, "{what}");
    }
}

/// That is known from reading it, so nobody asks for another part before the download.
#[tokio::test]
async fn a_server_that_ignores_ranges_is_not_asked_for_a_part_again() {
    let server = patching_server().await;
    server.set(|s| s.ignore_range = true);
    let vfs = mounted(&server);
    let file = open(&vfs);
    assert_eq!(read(&vfs, &file, 5, 4).await, content()[5..9]);
    write(&vfs, &file, 5, b"!").await;
    assert_eq!(gets(&server), 2);
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (1, 0));
}

/// Another server can take over, say.
#[tokio::test]
async fn a_server_that_does_not_send_parts_any_more_sends_all_of_it_once() {
    for what in ["ignores ranges", "does not say of which version"] {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let file = open(&vfs);
        write(&vfs, &file, 5, b"!").await;
        write(&vfs, &file, SIZE, b"more").await;
        server.set(|s| match what {
            "ignores ranges" => s.ignore_range = true,
            _ => s.anonymous_ranges = true,
        });
        let mut expected = content();
        expected[5] = b'!';
        expected.extend(b"more");
        assert!(whole(&vfs, &file).await == expected, "{what}");
        assert_eq!(gets(&server), 3, "{what}");
        vfs.close(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{what}");
        assert_eq!(uploads(&server), (1, 0), "{what}");
    }
}

/// Some servers send less than they are asked for.
#[tokio::test]
async fn what_is_missing_can_come_in_small_pieces() {
    let server = patching_server().await;
    server.set(|s| s.max_range = Some(70_000));
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 500_000, b"!").await;
    let mut expected = content();
    expected[500_000] = b'!';
    assert!(whole(&vfs, &file).await == expected);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
}

// ---------------------------------------------------------------------- what is uploaded

/// What a program does to a file, and what comes of it, are compared with a list of bytes.
#[tokio::test]
async fn whatever_is_done_to_a_file_with_gaps_the_server_gets_it() {
    for seed in 1..=8 {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let mut random = Random(seed);
        let mut expected = content();
        let mut file = open(&vfs);
        for step in 0..120 {
            let length = expected.len() as u64;
            let at = random.below(length);
            match random.below(20) {
                0 => {
                    let size = random.below(SIZE / 2) + SIZE / 2;
                    vfs.resize(&file, size).await.unwrap();
                    expected.resize(size as usize, 0);
                }
                1..=3 => {
                    vfs.close(&file).await.unwrap();
                    assert!(server.content(FILE).unwrap() == expected, "{seed}, {step}");
                    file = open(&vfs);
                }
                // Reading and writing during an upload, after which the server has another version.
                4..=6 => {
                    let data = random.bytes(50);
                    let before = expected.clone();
                    put(&mut expected, at, &data);
                    let elsewhere = random.below(length);
                    server.set(|s| s.delay = Duration::from_millis(random.below(5)));
                    let later = async {
                        tokio::time::sleep(Duration::from_millis(random.below(12))).await;
                        write(&vfs, &file, at, &data).await;
                        let piece = read(&vfs, &file, elsewhere, 5000).await;
                        let end = expected.len().min(elsewhere as usize + 5000);
                        assert!(piece == expected[elsewhere as usize..end]);
                    };
                    let (synced, ()) = tokio::join!(vfs.sync(&file), later);
                    synced.unwrap();
                    server.set(|s| s.delay = Duration::ZERO);
                    let stored = server.content(FILE).unwrap();
                    assert!(stored == before || stored == expected, "{seed}, {step}");
                }
                7 => {
                    vfs.sync(&file).await.unwrap();
                    assert!(server.content(FILE).unwrap() == expected, "{seed}, {step}");
                }
                8..=11 => {
                    let size = [1, 5000, 200_000][random.below(3) as usize];
                    let piece = read(&vfs, &file, at, size).await;
                    let end = expected.len().min(at as usize + size);
                    assert!(piece == expected[at as usize..end], "{seed}, {step}");
                }
                _ => {
                    let at = random.below(length + 2000);
                    let size = [1, 20, 5000, 70_000][random.below(4) as usize];
                    let data = random.bytes(size);
                    write(&vfs, &file, at, &data).await;
                    put(&mut expected, at, &data);
                }
            }
        }
        vfs.close(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{seed}");
        let (patches, puts) = uploads(&server);
        assert!(patches > 10 && puts == 0, "{seed}: {patches} and {puts}");
        assert_eq!(server.patches().len(), patches, "none was refused");
        assert!(vfs.saved().is_empty());
    }
}

/// To send it whole, the little that has not changed would have to be downloaded.
#[tokio::test]
async fn a_file_with_gaps_is_patched_even_if_most_of_it_has_changed() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    let mut expected = content();
    let data = Random(3).bytes(SIZE / 10 * 9);
    write(&vfs, &file, 1000, &data).await;
    put(&mut expected, 1000, &data);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!((gets(&server), uploads(&server)), (1, (1, 0)));
}

/// What lies between two changes counts as changed if it is only a few bytes. It is not zeros, though.
#[tokio::test]
async fn what_is_between_two_changes_is_fetched_for_the_patch() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    let mut expected = content();
    for at in [1000, 1010, 1020] {
        write(&vfs, &file, at, b"!").await;
        expected[at as usize] = b'!';
    }
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!((gets(&server), uploads(&server)), (3, (1, 0)));
}

/// It said that it takes patches, but then it does not.
#[tokio::test]
async fn what_is_missing_is_downloaded_if_the_server_wants_all_of_the_file() {
    for status in [400, 403, 409, 413, 415, 500] {
        let server = patching_server().await;
        server.set(|s| s.patch_status = Some(status));
        let vfs = mounted(&server);
        let mut expected = content();
        let file = open(&vfs);
        // Zeros are content like any other.
        for (at, data) in [(5, &b"one"[..]), (200_000, &[0; 100])] {
            write(&vfs, &file, at, data).await;
            put(&mut expected, at, data);
        }
        vfs.resize(&file, SIZE - 10).await.unwrap();
        expected.truncate(SIZE as usize - 10);
        vfs.sync(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{status}");
        assert_eq!((gets(&server), uploads(&server)), (2, (1, 1)), "{status}");
        assert!(whole(&vfs, &file).await == expected, "{status}");
        assert_eq!(gets(&server), 2, "{status}: all of it is here now");
        write(&vfs, &file, 500_000, b"two").await;
        put(&mut expected, 500_000, b"two");
        vfs.close(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{status}");
    }
}

/// A program can go on writing while the rest is downloaded for an upload.
#[tokio::test]
async fn what_is_written_while_the_rest_is_downloaded_stays() {
    let server = patching_server().await;
    server.set(|s| s.patch_status = Some(415));
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    let mut first = content();
    put(&mut first, 5, b"one");
    let mut expected = first.clone();
    put(&mut expected, 700_000, b"two");
    server.set(|s| s.delay = Duration::from_millis(100));
    let later = async {
        requested(&server, &format!("PATCH {FILE}")).await;
        while gets(&server) < 2 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        write(&vfs, &file, 700_000, b"two").await;
    };
    let (synced, ()) = tokio::join!(vfs.sync(&file), later);
    synced.unwrap();
    server.set(|s| s.delay = Duration::ZERO);
    assert!(server.content(FILE).unwrap() == first);
    assert!(whole(&vfs, &file).await == expected);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
}

/// All gaps are written down with each upload, so there must not be too many.
#[tokio::test]
async fn with_too_many_gaps_the_rest_is_downloaded() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    let mut expected = content();
    let mut changes = 0;
    while gets(&server) < 2 {
        let at = changes * 100;
        assert!(at < SIZE, "never");
        write(&vfs, &file, at, b"!").await;
        expected[at as usize] = b'!';
        changes += 1;
    }
    assert!(changes > 4000, "{changes}");
    assert!(whole(&vfs, &file).await == expected);
    assert_eq!(gets(&server), 2);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
}

/// Otherwise each further change would wait for a download that fails.
#[tokio::test]
async fn a_rest_that_cannot_be_downloaded_is_not_asked_for_each_time() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 0, b"!").await;
    server.fail_next(10_000, Failure::Status(403));
    for i in 1..5000 {
        write(&vfs, &file, i * 100, b"!").await;
    }
    assert_eq!(gets(&server), 2);
}

/// If only the answer was lost, the server has what it should have.
#[tokio::test]
async fn a_patch_whose_answer_was_lost_is_found_on_the_server() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    server.fail_next(1, Failure::Disconnect);
    vfs.sync(&file).await.unwrap();
    write(&vfs, &file, 500_000, b"two").await;
    vfs.close(&file).await.unwrap();
    let mut expected = content();
    put(&mut expected, 5, b"one");
    put(&mut expected, 500_000, b"two");
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!(server.count_method("PUT"), 0);
    assert!(vfs.saved().is_empty());
}

// ---------------------------------------------------------------------- what others do

#[tokio::test]
async fn after_a_change_elsewhere_only_our_part_can_be_saved() {
    for patched in [true, false] {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let file = open(&vfs);
        write(&vfs, &file, 5, b"ours").await;
        let theirs = Random(7).bytes(SIZE);
        server.add_file(FILE, ROOT, theirs.clone(), "image/tiff");
        let kept = vfs.read(&file, 5, 4).await;
        assert_eq!(kept.unwrap(), b"ours");
        let lost = vfs.read(&file, 500_000, 4).await;
        assert_eq!(lost.map_err(|e| e.kind()), Err(ErrorKind::Changed));
        if !patched {
            server.set(|s| s.patch_status = Some(415));
        }
        assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Changed));
        assert!(server.content(FILE).unwrap() == theirs);
        let (partial, whole_ones) = saved(&vfs);
        assert!(partial == [only(&[(5, b"ours")])], "{patched}");
        assert_eq!(whole_ones, 0, "nothing that is neither theirs nor ours");
        let file = open(&vfs);
        assert!(whole(&vfs, &file).await == theirs);
        vfs.close(&file).await.unwrap();
    }
}

/// Nothing is lost if there are no changes, so there is no reason for an error either.
#[tokio::test]
async fn a_file_without_changes_goes_on_with_what_others_have_made_of_it() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"ours").await;
    vfs.sync(&file).await.unwrap();
    let mut theirs = Random(7).bytes(SIZE);
    server.add_file(FILE, ROOT, theirs.clone(), "image/tiff");
    assert_eq!(
        read(&vfs, &file, 500_000, 4).await,
        theirs[500_000..500_004]
    );
    assert_eq!(read(&vfs, &file, 5, 4).await, theirs[5..9]);
    write(&vfs, &file, 5, b"more").await;
    vfs.close(&file).await.unwrap();
    put(&mut theirs, 5, b"more");
    assert!(server.content(FILE).unwrap() == theirs);
    assert!(vfs.saved().is_empty());
}

#[tokio::test]
async fn a_file_that_was_deleted_elsewhere_is_a_conflict() {
    // With the second, what is between both would have to be fetched for a patch.
    let near = [(5, &b"ours"[..]), (15, b"ours, too")];
    for (changes, status) in [(&near[..1], None), (&near[..1], Some(415)), (&near, None)] {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let file = open(&vfs);
        for (at, data) in changes {
            write(&vfs, &file, *at, data).await;
        }
        server.set(|s| s.patch_status = status);
        server.remove(FILE);
        assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Changed));
        assert!(!server.exists(FILE));
        assert!(
            saved(&vfs).0 == [only(changes)],
            "{status:?}, {}",
            changes.len()
        );
    }
}

/// The copy on the server has to be whole, whatever is here.
#[tokio::test]
async fn a_renamed_file_has_all_of_its_content() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    let new = path("/new.bin");
    vfs.rename(&path("/big.bin"), &new, false).await.unwrap();
    let mut expected = content();
    put(&mut expected, 5, b"one");
    assert!(server.content("/alice/new.bin").unwrap() == expected);
    assert!(!server.exists(FILE));
    write(&vfs, &file, 500_000, b"two").await;
    put(&mut expected, 500_000, b"two");
    assert!(whole(&vfs, &file).await == expected);
    vfs.close(&file).await.unwrap();
    assert!(server.content("/alice/new.bin").unwrap() == expected);
}

/// The original is deleted a moment before it is known where the copy is.
#[tokio::test]
async fn a_file_can_be_read_while_it_is_renamed() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    vfs.sync(&file).await.unwrap();
    server.set(|s| s.delay = MOMENT);
    let reading = async {
        requested(&server, &format!("DELETE {FILE}")).await;
        read(&vfs, &file, 500_000, 10).await
    };
    let (from, to) = (path("/big.bin"), path("/new.bin"));
    let (renamed, piece) = tokio::join!(vfs.rename(&from, &to, false), reading);
    renamed.unwrap();
    assert_eq!(piece, content()[500_000..500_010]);
    assert_eq!(server.count("GET /alice/new.bin"), 1);
}

// ---------------------------------------------------------------------- another time

/// Leaves the local files as they are when the program is killed, and starts it again.
async fn killed_and_started_again(mounted: Mounted, server: &MockServer) -> Mounted {
    let Mounted { vfs, local } = mounted;
    let started = Instant::now();
    while Arc::strong_count(&vfs) > 1 {
        assert!(started.elapsed() < PATIENCE, "something still uses it");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    vfs.discard_copies();
    drop(vfs);
    started_again(local, server).await
}

async fn started_again(local: TempDir, server: &MockServer) -> Mounted {
    let mut options = Options {
        spool: local.path().join("spool"),
        recovery: local.path().join("recovery"),
        started: Some(std::time::UNIX_EPOCH),
        empty_delay: MOMENT,
        retry_delay: LONG,
        ..Options::default()
    };
    few_bytes(&mut options);
    let mounted = Mounted::at(&server.root(), local, options);
    mounted.restore().await;
    mounted
}

async fn is_stored(server: &MockServer, expected: &[u8]) {
    let started = Instant::now();
    while server.content(FILE).unwrap() != expected {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

#[tokio::test]
async fn what_was_not_uploaded_is_by_the_next_run() {
    for how in ["killed", "ended"] {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let file = open(&vfs);
        write(&vfs, &file, 5, b"one").await;
        write(&vfs, &file, SIZE + 5, b"two").await;
        read(&vfs, &file, 300_000, 10).await;
        let mut expected = content();
        put(&mut expected, 5, b"one");
        put(&mut expected, SIZE + 5, b"two");
        server.set(|s| s.patch_status = Some(503));
        assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Busy));
        drop(file);
        let vfs = if how == "ended" {
            vfs.shut_down().await;
            let Mounted { vfs, local } = vfs;
            vfs.discard_copies();
            drop(vfs);
            started_again(local, &server).await
        } else {
            killed_and_started_again(vfs, &server).await
        };
        assert!(server.content(FILE).unwrap() == content());
        server.set(|s| s.patch_status = None);
        // Whoever opens it now sees the changes, and can make others.
        let file = open(&vfs);
        assert!(whole(&vfs, &file).await == expected, "{how}");
        write(&vfs, &file, 700_000, b"three").await;
        put(&mut expected, 700_000, b"three");
        vfs.close(&file).await.unwrap();
        is_stored(&server, &expected).await;
        assert_eq!(server.count_method("PUT"), 0, "{how}");
        vfs.shut_down().await;
        assert!(saved(&vfs) == (vec![], 0), "{how}");
    }
}

/// As nobody waits for it, or opens the file.
#[tokio::test]
async fn the_next_run_uploads_changes_by_itself() {
    for patched in [true, false] {
        let server = patching_server().await;
        let vfs = mounted(&server);
        let file = open(&vfs);
        write(&vfs, &file, 5, b"one").await;
        server.fail_next(1, Failure::Status(503));
        server.set(|s| s.patch_status = Some(503));
        assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Busy));
        drop(file);
        server.set(|s| s.patch_status = (!patched).then_some(415));
        let vfs = killed_and_started_again(vfs, &server).await;
        let mut expected = content();
        put(&mut expected, 5, b"one");
        is_stored(&server, &expected).await;
        assert_eq!(server.count_method("PUT"), usize::from(!patched));
        vfs.shut_down().await;
        assert!(saved(&vfs) == (vec![], 0));
    }
}

/// What was read after a copy had been saved is not in that.
#[tokio::test]
async fn a_saved_copy_is_not_taken_for_more_than_it_has() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    vfs.save_changes().await;
    let mut expected = content();
    put(&mut expected, 5, b"one");
    assert!(whole(&vfs, &file).await == expected);
    server.set(|s| s.patch_status = Some(503));
    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Busy));
    drop(file);
    server.set(|s| s.patch_status = None);
    let vfs = killed_and_started_again(vfs, &server).await;
    is_stored(&server, &expected).await;
    vfs.shut_down().await;
    assert!(saved(&vfs) == (vec![], 0));
}

/// Nobody knows whether a program had written all that it wanted to.
#[tokio::test]
async fn what_a_program_was_still_writing_is_saved_as_it_was() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    write(&vfs, &file, 500_000, b"two").await;
    drop(file);
    let vfs = killed_and_started_again(vfs, &server).await;
    tokio::time::sleep(MOMENT * 2).await;
    assert!(server.content(FILE).unwrap() == content());
    let (partial, whole_ones) = saved(&vfs);
    assert!(partial == [only(&[(5, b"one"), (500_000, b"two")])]);
    assert_eq!(whole_ones, 0);
}

/// It is another file here then.
#[tokio::test]
async fn what_was_completed_is_not_lost_if_the_program_is_killed() {
    let mut expected = content();
    put(&mut expected, 5, b"one");

    // For a program that was still writing.
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    server.set(|s| s.ignore_range = true);
    assert!(whole(&vfs, &file).await == expected);
    drop(file);
    let vfs = killed_and_started_again(vfs, &server).await;
    assert_eq!(saved(&vfs), (vec![], 1));
    let names = std::fs::read_dir(vfs.local.path().join("recovery")).unwrap();
    let copy = names.map(|f| f.unwrap().path()).find(|f| f.is_file());
    assert!(std::fs::read(copy.unwrap()).unwrap() == expected);

    // For an upload.
    let server = patching_server().await;
    let vfs = mounted(&server);
    let file = open(&vfs);
    write(&vfs, &file, 5, b"one").await;
    server.set(|s| (s.patch_status, s.unanswered) = (Some(415), Some("PUT")));
    let closing = tokio::spawn({
        let vfs = vfs.vfs.clone();
        async move { vfs.close(&file).await }
    });
    requested(&server, &format!("PUT {FILE}")).await;
    closing.abort();
    let _ = closing.await;
    server.set(|s| s.unanswered = None);
    let vfs = killed_and_started_again(vfs, &server).await;
    is_stored(&server, &expected).await;
    vfs.shut_down().await;
    assert!(saved(&vfs) == (vec![], 0));
}

/// The last one is there once the server takes changes again.
#[tokio::test]
async fn changes_that_could_not_be_uploaded_are_with_the_next_ones() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    for (at, data, status) in [(5, b"one", Some(503)), (400_000, b"two", None)] {
        server.set(|s| s.patch_status = status);
        let file = open(&vfs);
        write(&vfs, &file, at, data).await;
        put(&mut expected, at, data);
        let closed = kind(vfs.close(&file).await);
        assert_eq!(closed, status.map(|_| ErrorKind::Busy));
    }
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!((gets(&server), server.count_method("PUT")), (1, 0));
    assert!(saved(&vfs) == (vec![], 0));
}

#[tokio::test]
async fn data_can_be_appended_without_reading_the_file() {
    let server = patching_server().await;
    let vfs = mounted(&server);
    let mut expected = content();
    for line in [&b"first\n"[..], b"second\n"] {
        let file = open(&vfs);
        let written = vfs.vfs.write(&file, Position::End, line).await;
        assert_eq!(written.unwrap(), line.len());
        vfs.close(&file).await.unwrap();
        expected.extend(line);
    }
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!((gets(&server), uploads(&server)), (2, (2, 0)));
}
