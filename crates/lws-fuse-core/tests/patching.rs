//! Sending only what has changed in a file, against the mock LWS server.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant};

use common::*;
use lws_client::Url;
use lws_client::auth::Authenticator;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::auth::FixedToken;
use lws_fuse_core::storage::{self, Storage};
use lws_fuse_core::vfs::{File, Options, Position, Vfs};
use lws_mock::{Failure, MockServer, ROOT};

const FILE: &str = "/alice/big.bin";
const KIB: u64 = 1024;
/// The size of the file that is changed here.
const SIZE: u64 = 1024 * KIB;

/// Numbers that look random, but are the same each time (xorshift64).
struct Random(u64);

impl Random {
    fn below(&mut self, limit: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % limit
    }

    fn bytes(&mut self, length: u64) -> Vec<u8> {
        (0..length).map(|_| self.below(256) as u8).collect()
    }
}

fn content() -> Vec<u8> {
    Random(42).bytes(SIZE)
}

/// A server that takes patches, with a large file.
async fn patching_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| (s.patch_window, s.length_required) = (Some(300 * KIB), true));
    server.add_file(FILE, ROOT, content(), "image/tiff");
    server
}

/// As [`Mounted::of`], for a user who may have to sign in, and who waits this long for an answer.
fn mounted(
    server: &MockServer,
    authenticator: Option<Arc<dyn Authenticator>>,
    timeout: Duration,
) -> Mounted {
    let local = tempfile::tempdir().unwrap();
    std::fs::create_dir(local.path().join("spool")).unwrap();
    let options = Options {
        spool: local.path().join("spool"),
        recovery: local.path().join("recovery"),
        retry_delay: LONG,
        ..Options::default()
    };
    let quick = storage::Options {
        timeout,
        backoff: Duration::from_millis(10),
        ..storage::Options::default()
    };
    let root = Url::parse(&server.root()).unwrap();
    let storage = Storage::at(root, authenticator, quick).unwrap();
    Mounted {
        vfs: Vfs::new(storage, options).unwrap(),
        local,
    }
}

async fn write(vfs: &Vfs, file: &File, at: u64, data: &[u8]) {
    let written = vfs.write(file, Position::At(at), data).await;
    assert_eq!(written.unwrap(), data.len());
}

/// Changes the file as a program does that only writes to the places that it changes.
async fn change(vfs: &Vfs, changes: &[(u64, &[u8])]) -> lws_fuse_core::Result<()> {
    let file = vfs.open(path("/big.bin"));
    for (at, data) in changes {
        write(vfs, &file, *at, data).await;
    }
    vfs.close(&file).await
}

/// The size of each patch that was applied.
fn sizes(server: &MockServer) -> Vec<usize> {
    server.patches().iter().map(|patch| patch.len()).collect()
}

fn uploads(server: &MockServer) -> (usize, usize) {
    (server.count_method("PATCH"), server.count_method("PUT"))
}

#[tokio::test]
async fn only_what_has_changed_is_sent() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    // In the first window, over the end of one, and in the last.
    let edge = 300 * KIB - 2;
    let changes = [(0, &b"A"[..]), (edge, b"BCDE"), (SIZE - 1, b"F")];
    change(&vfs, &changes).await.unwrap();

    let mut expected = content();
    expected[0] = b'A';
    expected[edge as usize..][..4].copy_from_slice(b"BCDE");
    expected[SIZE as usize - 1] = b'F';
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!(uploads(&server), (1, 0));
    let sizes = sizes(&server);
    assert!(sizes[0] < 150, "{sizes:?}");
    assert_eq!(server.media_type(FILE).as_deref(), Some("image/tiff"));
    assert_eq!(vfs.size("/big.bin").await, Some(SIZE));
    assert_eq!(vfs.copies(), 0, "nor is the patch left");
}

/// Each patch is for the version that the one before has made.
#[tokio::test]
async fn a_file_can_be_patched_again_and_again() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    let mut expected = content();
    for i in 0..4 {
        // One longer each time, so that the last one would not fit into a patch of only its own changes if
        // those before were in there, too.
        let data = vec![b'x'; 1000];
        write(&vfs, &file, i * 50_000, &data).await;
        expected[i as usize * 50_000..][..1000].copy_from_slice(&data);
        vfs.sync(&file).await.unwrap();
        assert!(server.content(FILE).unwrap() == expected, "{i}");
    }
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (4, 0));
    let sizes = sizes(&server);
    assert!(sizes.iter().all(|size| *size < 1200), "{sizes:?}");
    assert_eq!(server.count_method("GET"), 3, "{:?}", server.requests());
}

#[tokio::test]
async fn a_file_that_grows_or_is_cut_off_is_patched() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let mut expected = content();
    let file = vfs.open(path("/big.bin"));

    vfs.write(&file, "more").await;
    expected.extend(b"more");
    vfs.sync(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected, "longer");

    // What was behind the new end must not come back.
    vfs.resize(&file, 900 * KIB).await.unwrap();
    vfs.resize(&file, 910 * KIB).await.unwrap();
    write(&vfs, &file, 920 * KIB, b"end").await;
    expected.truncate(900 * KIB as usize);
    expected.resize(920 * KIB as usize, 0);
    expected.extend(b"end");
    vfs.sync(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected, "cut off");

    vfs.resize(&file, 500 * KIB).await.unwrap();
    expected.truncate(500 * KIB as usize);
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == expected, "shorter");
    assert_eq!(uploads(&server), (3, 0));
    let sizes = sizes(&server);
    assert!(sizes[0] < 200 && sizes[2] < 200, "{sizes:?}");
}

/// What was uploaded meanwhile is not sent again.
#[tokio::test]
async fn a_change_during_an_upload_is_all_that_the_next_one_sends() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    let mut expected = content();
    write(&vfs, &file, 1000, &[1; 100_000]).await;
    put(&mut expected, 1000, &[1; 100_000]);
    server.set(|s| s.delay = Duration::from_millis(100));
    let later = async {
        requested(&server, &format!("PATCH {FILE}")).await;
        for at in [500_000, 600_000] {
            write(&vfs, &file, at, b"later").await;
        }
    };
    let (synced, ()) = tokio::join!(vfs.sync(&file), later);
    synced.unwrap();
    assert!(server.content(FILE).unwrap() == expected);
    vfs.close(&file).await.unwrap();
    put(&mut expected, 500_000, b"later");
    put(&mut expected, 600_000, b"later");
    assert!(server.content(FILE).unwrap() == expected);
    let sizes = sizes(&server);
    assert!(
        sizes.len() == 2 && sizes[0] > 100_000 && sizes[1] < 200,
        "{sizes:?}"
    );
}

/// What a program does to a file, and what comes of it, are compared with a list of bytes.
#[tokio::test]
async fn whatever_is_done_to_a_file_the_server_gets_it() {
    for seed in 1..=5 {
        let server = patching_server().await;
        let vfs = Mounted::of(&server);
        let mut random = Random(seed);
        let mut expected = content();
        let mut file = vfs.open(path("/big.bin"));
        for step in 0..150 {
            let length = expected.len() as u64;
            match random.below(20) {
                0 => {
                    let size = random.below(SIZE / 2) + SIZE / 2;
                    vfs.resize(&file, size).await.unwrap();
                    expected.resize(size as usize, 0);
                }
                1 => {
                    vfs.close(&file).await.unwrap();
                    assert!(server.content(FILE).unwrap() == expected, "{seed}, {step}");
                    file = vfs.open(path("/big.bin"));
                }
                // A change during an upload.
                2 | 3 => {
                    let at = random.below(length);
                    let data = random.bytes(50);
                    let before = expected.clone();
                    put(&mut expected, at, &data);
                    let later = async {
                        tokio::time::sleep(Duration::from_millis(random.below(4))).await;
                        write(&vfs, &file, at, &data).await;
                    };
                    let (synced, ()) = tokio::join!(vfs.sync(&file), later);
                    synced.unwrap();
                    let stored = server.content(FILE).unwrap();
                    assert!(stored == before || stored == expected, "{seed}, {step}");
                }
                4 => {
                    vfs.sync(&file).await.unwrap();
                    assert!(server.content(FILE).unwrap() == expected, "{seed}, {step}");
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
        assert!(
            patches > 10,
            "{seed}: {patches} patches, and {puts} uploads"
        );
        assert_eq!(server.patches().len(), patches, "none was refused");
    }
}

/// Writes to a list of bytes as to a file.
fn put(content: &mut Vec<u8>, at: u64, data: &[u8]) {
    let (from, to) = (at as usize, at as usize + data.len());
    content.resize(content.len().max(to), 0);
    content[from..to].copy_from_slice(data);
}

/// Nobody is asked what the server can do for a change that is sent whole anyway.
#[tokio::test]
async fn what_is_small_or_has_changed_much_is_uploaded_whole() {
    let server = patching_server().await;
    server.put_file("/alice/small.txt", "small");
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/small.txt"));
    vfs.write(&file, " file").await;
    vfs.close(&file).await.unwrap();
    change(&vfs, &[(10, &vec![1; 900 * KIB as usize])])
        .await
        .unwrap();
    // Cleared first, as most programs do.
    let file = vfs.open(path("/big.bin"));
    vfs.resize(&file, 0).await.unwrap();
    write(&vfs, &file, 0, &content()).await;
    vfs.close(&file).await.unwrap();
    assert!(server.content(FILE).unwrap() == content());
    assert_eq!(uploads(&server), (0, 3));
    assert_eq!(server.count("GET /storage"), 0, "{:?}", server.requests());
    assert_eq!(server.count_method("OPTIONS"), 0);
}

#[tokio::test]
async fn a_server_that_takes_no_patches_gets_the_whole_file() {
    let server = patching_server().await;
    server.set(|s| s.patch_window = None);
    let vfs = Mounted::of(&server);
    for data in [b"1", b"2"] {
        change(&vfs, &[(5, data)]).await.unwrap();
        assert_eq!(server.content(FILE).unwrap()[5], data[0]);
    }
    assert_eq!(uploads(&server), (0, 2));
    assert_eq!(server.count("GET /storage"), 1, "it says so once");
    assert_eq!(server.count(&format!("OPTIONS {FILE}")), 1);
}

/// LWS has no name for that in the description, but any HTTP server can say what it accepts.
#[tokio::test]
async fn a_server_is_asked_which_patches_it_takes() {
    let server = patching_server().await;
    server.set(|s| {
        s.patch_window = Some(SIZE);
        s.patches_undescribed = true;
        s.patched_type = Some("image/tiff");
    });
    server.add_file("/alice/data.ttl", ROOT, content(), "text/turtle");
    server.add_file("/alice/b.tif", ROOT, content(), "image/tiff; version=6");
    let vfs = Mounted::of(&server);
    for data in [b"1", b"2"] {
        for name in ["big.bin", "data.ttl", "b.tif"] {
            let file = vfs.open(path(&format!("/{name}")));
            write(&vfs, &file, 5, data).await;
            vfs.close(&file).await.unwrap();
            assert_eq!(
                server.content(&format!("/alice/{name}")).unwrap()[5],
                data[0]
            );
        }
    }
    assert_eq!(uploads(&server), (4, 2), "one of them takes others");
    assert_eq!(
        server.count_method("OPTIONS"),
        2,
        "once for each media type"
    );
}

/// Whoever does not answer for now is asked again, and until then gets the whole file.
#[tokio::test]
async fn a_server_that_cannot_say_what_it_takes_is_asked_again() {
    let server = patching_server().await;
    server.set(|s| {
        s.patch_window = Some(SIZE);
        s.patches_undescribed = true;
    });
    let vfs = Mounted::of(&server);
    for (status, patches) in [(Some(503), 0), (Some(401), 0), (None, 1), (Some(503), 2)] {
        server.set(|s| s.options_status = status);
        change(&vfs, &[(5, b"1")]).await.unwrap();
        assert_eq!(server.patches().len(), patches, "{status:?}");
    }
    // One that does not know the question takes none.
    let vfs = Mounted::of(&server);
    for status in [Some(405), None] {
        server.set(|s| s.options_status = status);
        change(&vfs, &[(5, b"1")]).await.unwrap();
        assert_eq!(server.patches().len(), 2, "{status:?}");
    }
}

/// Whoever waits for a file to be saved is not to wait for one question after the other.
#[tokio::test]
async fn a_server_that_does_not_answer_is_not_asked_more() {
    let server = patching_server().await;
    let vfs = mounted(&server, None, Duration::from_millis(300));
    let file = vfs.open(path("/big.bin"));
    write(&vfs, &file, 5, b"1").await;
    server.fail_next(1, Failure::Stall); // the one that leads to the description
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (0, 1));
    assert_eq!(server.count_method("OPTIONS"), 0);
    change(&vfs, &[(5, b"2")]).await.unwrap();
    assert_eq!(uploads(&server), (1, 1), "now it answers");
}

/// It has to read and write all of the file before it can say anything.
#[tokio::test]
async fn a_server_may_take_longer_for_a_larger_file() {
    let server = patching_server().await;
    server.add_file(FILE, ROOT, vec![7; 35_000_000], "image/tiff");
    let vfs = mounted(&server, None, Duration::from_millis(500));
    let file = vfs.open(path("/big.bin"));
    write(&vfs, &file, 5, b"1").await;
    vfs.sync(&file).await.unwrap(); // after that it is known what the server can do
    // Longer than two times what it may usually take, as that begins anew while something is sent.
    server.set(|s| s.delay = Duration::from_millis(1300));
    write(&vfs, &file, 5, b"2").await;
    vfs.sync(&file).await.unwrap();
    server.set(|s| s.delay = Duration::ZERO);
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (2, 0));
    assert_eq!(server.content(FILE).unwrap()[5], b'2');
}

#[tokio::test]
async fn a_patch_whose_token_is_refused_is_sent_again_with_a_new_one() {
    let server = patching_server().await;
    server.set(|s| s.required_token = Some("first".into()));
    let vfs = mounted(&server, Some(Arc::new(Renewed::from("first"))), PATIENCE);
    let file = vfs.open(path("/big.bin"));
    for (data, token) in [(b"1", "first"), (b"2", "second")] {
        write(&vfs, &file, 5, data).await;
        server.set(|s| s.required_token = Some(token.into()));
        vfs.sync(&file).await.unwrap();
    }
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (3, 0));
    assert_eq!(server.content(FILE).unwrap()[5], b'2');
}

/// The question is asked as everything else is: by the user, and not of another server.
#[tokio::test]
async fn who_asks_which_patches_there_are_is_signed_in() {
    let server = patching_server().await;
    server.set(|s| {
        s.patch_window = Some(SIZE);
        s.patches_undescribed = true;
        s.required_token = Some("secret".into());
    });
    let token = FixedToken::new("secret", &Url::parse(&server.root()).unwrap()).unwrap();
    let vfs = mounted(&server, Some(Arc::new(token)), PATIENCE);
    let file = vfs.open(path("/big.bin"));
    write(&vfs.vfs, &file, 5, b"1").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (1, 0));
}

/// A file that was created here is as the server has it once it is uploaded.
#[tokio::test]
async fn a_new_file_is_patched_after_its_first_upload() {
    let server = MockServer::start().await;
    server.set(|s| s.patch_window = Some(SIZE));
    let vfs = Mounted::of(&server);
    let file = vfs.create(path("/big.bin")).await.unwrap();
    write(&vfs, &file, 0, &content()).await;
    vfs.sync(&file).await.unwrap();
    write(&vfs, &file, 7, b"!").await;
    vfs.close(&file).await.unwrap();
    let mut expected = content();
    expected[7] = b'!';
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!(server.count_method("PATCH"), 1);
    assert_eq!(server.created(), [FILE]);
}

/// It may be a kind of server that takes other patches than these, or have trouble with this one.
#[tokio::test]
async fn a_patch_that_is_refused_is_no_failure() {
    for (status, asked_again) in [
        (400, false),
        (405, false),
        (415, false),
        (422, false),
        (501, false),
        (403, true),
        (404, true),
        (409, true),
        (413, true),
        (500, true),
        (504, true),
    ] {
        let server = patching_server().await;
        server.set(|s| s.patch_status = Some(status));
        let vfs = Mounted::of(&server);
        for (i, data) in [b"1", b"2"].into_iter().enumerate() {
            change(&vfs, &[(5, data)]).await.unwrap();
            assert_eq!(server.content(FILE).unwrap()[5], data[0], "{status}");
            let patches = if asked_again { i + 1 } else { 1 };
            assert_eq!(uploads(&server), (patches, i + 1), "{status}");
        }
        assert!(vfs.saved().is_empty());
    }
}

/// An upload would not do any better.
#[tokio::test]
async fn a_patch_that_fails_as_an_upload_would_is_kept() {
    for (status, kind_of) in [(507, ErrorKind::NoSpace), (503, ErrorKind::Busy)] {
        let server = patching_server().await;
        server.set(|s| s.patch_status = Some(status));
        let vfs = Mounted::of(&server);
        let closed = change(&vfs, &[(5, b"1")]).await;
        assert_eq!(kind(closed), Some(kind_of));
        assert_eq!(server.count_method("PUT"), 0, "{status}");
        server.set(|s| s.patch_status = None);
        vfs.shut_down().await;
        assert_eq!(server.content(FILE).unwrap()[5], b'1');
        assert_eq!(server.patches().len(), 1);
    }
}

#[tokio::test]
async fn what_someone_else_has_changed_is_not_patched() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    write(&vfs, &file, 5, b"mine").await;
    server.add_file(FILE, ROOT, "theirs", "image/tiff");
    assert_eq!(kind(vfs.close(&file).await), Some(ErrorKind::Changed));
    assert_eq!(server.text(FILE).as_deref(), Some("theirs"));
    assert_eq!(uploads(&server), (1, 0));
    let recovery = std::fs::read_dir(vfs.local.path().join("recovery")).unwrap();
    let saved = recovery.map(|f| f.unwrap().path()).find(|f| f.is_file());
    let saved = std::fs::read(saved.unwrap()).unwrap();
    assert_eq!((&saved[5..9], saved.len() as u64), (&b"mine"[..], SIZE));
}

/// Some servers store something else than they were sent, or send something else than they have.
#[tokio::test]
async fn a_patch_for_other_content_than_the_server_has_changes_nothing() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    write(&vfs, &file, 5, b"1").await;
    let mut other = content();
    other[500_000] ^= 1;
    server.tamper(FILE, other);
    vfs.close(&file).await.unwrap();
    let mut expected = content();
    expected[5] = b'1';
    assert!(server.content(FILE).unwrap() == expected);
    assert_eq!(uploads(&server), (1, 1));
    assert!(server.patches().is_empty());
}

/// If only the answer was lost, the server has what it should have.
#[tokio::test]
async fn a_patch_whose_answer_was_lost_is_no_conflict() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    for data in [b"1", b"2"] {
        write(&vfs, &file, 5, data).await;
        vfs.write(&file, "longer").await;
        let asked = usize::from(data == b"1") * 2; // what the server can do, the first time
        server.fail_after(asked, Failure::Disconnect);
        vfs.sync(&file).await.unwrap();
        assert_eq!(server.content(FILE).unwrap()[5], data[0]);
    }
    vfs.close(&file).await.unwrap();
    assert_eq!(server.patches().len(), 2);
    assert_eq!(server.count_method("PUT"), 0);
    assert!(vfs.saved().is_empty());
}

/// A server that never says anything, or ends the connection, is sent the whole file in the end.
#[tokio::test]
async fn a_patch_that_is_never_answered_is_no_failure() {
    for (failure, times) in [(Failure::Stall, 1), (Failure::CutBody, 0)] {
        let server = patching_server().await;
        let vfs = mounted(&server, None, Duration::from_millis(300));
        let file = vfs.open(path("/big.bin"));
        write(&vfs, &file, 5, b"1").await;
        if times > 0 {
            server.fail_after(2, failure); // after it was asked what it can do
        }
        let started = Instant::now();
        vfs.close(&file).await.unwrap();
        assert!(started.elapsed() < PATIENCE);
        assert_eq!(server.content(FILE).unwrap()[5], b'1');
        assert_eq!(uploads(&server), (1, times));
    }
}

/// With a weak `ETag`, or none, nobody can say what a patch is for.
#[tokio::test]
async fn a_patch_names_the_version_that_it_is_for() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    // Nothing is known of what the server has where a file was cleared.
    let file = vfs.open(path("/big.bin"));
    vfs.resize(&file, 0).await.unwrap();
    vfs.resize(&file, SIZE).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert_eq!(uploads(&server), (0, 1));
    assert!(server.content(FILE).unwrap() == vec![0; SIZE as usize]);
    // After that it is.
    change(&vfs, &[(5, b"1")]).await.unwrap();
    assert_eq!(uploads(&server), (1, 1));
}

/// What is in a file that was renamed is still what the server has.
#[tokio::test]
async fn a_renamed_file_is_patched() {
    let server = patching_server().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/big.bin"));
    write(&vfs, &file, 5, b"1").await;
    vfs.sync(&file).await.unwrap();
    vfs.rename(&path("/big.bin"), &path("/new.bin"), false)
        .await
        .unwrap();
    write(&vfs, &file, 6, b"2").await;
    vfs.close(&file).await.unwrap();
    vfs.shut_down().await;
    let mut expected = content();
    expected[5..7].copy_from_slice(b"12");
    assert!(server.content("/alice/new.bin").unwrap() == expected);
    assert!(!server.exists(FILE));
    assert_eq!(server.patches().len(), 2);
}
