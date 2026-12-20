//! Going on with what an earlier run has not uploaded, against the mock LWS server.

mod common;

use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path};
use lws_fuse_core::ErrorKind;
use lws_fuse_core::vfs::{File, Options, Position};
use lws_mock::{Failure, MockServer, PutCreates};
use serde_json::json;
use tempfile::TempDir;

/// Leaves the local files as they are when the program is killed.
async fn killed(mounted: Mounted) -> TempDir {
    let Mounted { vfs, local } = mounted;
    let started = Instant::now();
    while Arc::strong_count(&vfs) > 1 {
        assert!(started.elapsed() < PATIENCE, "something still uses it");
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    vfs.discard_copies();
    drop(vfs);
    local
}

/// The same, while the server takes its time with the upload of this file, which was closed.
async fn killed_while_closing(mounted: Mounted, server: &MockServer, file: File) -> TempDir {
    let before = server.requests().len();
    server.fail_next(1, Failure::Stall);
    let closing = tokio::spawn({
        let vfs = mounted.vfs.clone();
        async move { vfs.close(&file).await }
    });
    while server.requests().len() == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    closing.abort();
    let _ = closing.await;
    killed(mounted).await
}

fn options(local: &TempDir) -> Options {
    Options {
        spool: local.path().join("spool"),
        recovery: local.path().join("recovery"),
        started: Some(UNIX_EPOCH),
        empty_delay: MOMENT,
        partial_from: 8 << 20,
        retry_delay: LONG,
        lose_rules: false,
        save_time: LONG,
    }
}

/// The next run, which finds those `local` files.
async fn next(server: &MockServer, local: TempDir) -> Mounted {
    next_with(server, options(&local), local).await
}

async fn next_with(server: &MockServer, options: Options, local: TempDir) -> Mounted {
    let mounted = Mounted::at(&server.root(), local, options);
    mounted.restore().await;
    mounted
}

/// Waits until all changes have been uploaded, and checks that nothing is left of them here.
async fn done(mounted: Mounted) {
    mounted.shut_down().await;
    mounted.discard_copies();
    assert_eq!(mounted.saved(), [""; 0]);
    for directory in ["recovery/.unsent", "spool"] {
        let left = std::fs::read_dir(mounted.local.path().join(directory)).unwrap();
        let left: Vec<_> = left.map(|f| f.unwrap().path()).collect();
        assert!(left.is_empty(), "{left:?}");
    }
}

/// Has the server refuse uploads for now, or not any more.
fn refuse(server: &MockServer, refuse: bool) {
    server.set(|s| s.write_status = refuse.then_some(503));
}

// ---------------------------------------------------------------------- uploading

#[tokio::test]
async fn an_upload_that_was_cut_short_is_made_by_the_next_run() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    let file = first.create(path("/new.ttl")).await.unwrap();
    first.write(&file, "<a> <b> <c> .").await;
    let local = killed_while_closing(first, &server, file).await;

    let second = next(&server, local).await;
    assert_eq!(second.shown("/new.ttl").await, "<a> <b> <c> .", "at once");
    arrives(&server, "/alice/new.ttl", "<a> <b> <c> .").await;
    let media_type = server.media_type("/alice/new.ttl");
    assert_eq!(media_type.as_deref(), Some("text/turtle"));
    done(second).await;
    assert_eq!(server.created(), ["/alice/new.ttl"]);
}

/// The next run only knows that something has changed in it, and not what. So it does not say that nothing has.
#[tokio::test]
async fn a_large_file_is_uploaded_whole_by_the_next_run() {
    let server = MockServer::start().await;
    server.set(|s| s.patch_window = Some(1 << 20));
    let mut content = "0123456789".repeat(50_000);
    server.put_file("/alice/big.txt", content.clone());
    let first = Mounted::of(&server);
    let file = first.open(path("/big.txt"));
    let written = first.vfs.write(&file, Position::At(250_000), b"!").await;
    assert_eq!(written.unwrap(), 1);
    let local = killed_while_closing(first, &server, file).await;

    let second = next(&server, local).await;
    content.replace_range(250_000..250_001, "!");
    arrives(&server, "/alice/big.txt", &content).await;
    done(second).await;
    assert_eq!(server.count_method("PATCH"), 0);
    assert_eq!(server.count_method("PUT"), 1);
}

#[tokio::test]
async fn what_could_not_be_uploaded_before_the_end_is_uploaded_by_the_next_run() {
    let server = MockServer::start().await;
    server.put_file("/alice/old.txt", "old");
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/new.txt", "new").await.unwrap_err();
    assert_eq!(first.size("/old.txt").await, Some(3));
    first.save("/old.txt", "older").await.unwrap_err();
    first.shut_down().await;
    assert_eq!(first.saved(), ["new", "older"]);

    // It may take more than one.
    let second = next(&server, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(second.saved(), ["new", "older"]);
    refuse(&server, false);
    let third = next(&server, killed(second).await).await;
    arrives(&server, "/alice/new.txt", "new").await;
    arrives(&server, "/alice/old.txt", "older").await;
    done(third).await;
}

#[tokio::test]
async fn only_the_latest_changes_are_uploaded() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "one").await.unwrap_err();
    first.save("/a.txt", "two").await.unwrap_err();
    assert_eq!(first.saved(), ["one", "two"]);
    // Nor does it matter if the last ones had not been saved yet.
    let file = first.open(path("/a.txt"));
    first.write(&file, " and three").await;
    refuse(&server, false);
    let second = next(&server, killed_while_closing(first, &server, file).await).await;
    arrives(&server, "/alice/a.txt", "two and three").await;
    done(second).await;
    assert_eq!(server.uploads("/alice/a.txt"), 1);
}

/// Even if both copies were made in the same second.
#[tokio::test]
async fn changes_after_a_failed_upload_are_uploaded_instead_of_those_before() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "one").await.unwrap_err();
    refuse(&server, false);
    let file = first.open(path("/a.txt"));
    first.write(&file, ", two").await;
    let second = next(&server, killed_while_closing(first, &server, file).await).await;
    done(second).await;
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("one, two"));
    assert_eq!(server.uploads("/alice/a.txt"), 1);
}

/// Unmounting does not wait for who does not close it.
#[tokio::test]
async fn what_was_open_until_the_end_is_uploaded_by_the_next_run() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    let file = first.create(path("/a.txt")).await.unwrap();
    first.write(&file, "a").await;
    refuse(&server, true);
    first.save_changes().await; // before it was known whether somebody writes more
    first.shut_down().await;
    drop(file);
    assert_eq!(first.saved(), ["a"]);
    refuse(&server, false);
    let second = next(&server, killed(first).await).await;
    done(second).await;
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("a"));
}

/// The changes that have arrived are not to be uploaded again, whatever came after them.
#[tokio::test]
async fn what_the_server_has_by_now_is_forgotten() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "one").await.unwrap_err();
    refuse(&server, false);
    let file = Arc::new(first.open(path("/a.txt")));
    server.set(|s| s.delay = MOMENT);
    let before = server.requests().len();
    let saving = tokio::spawn({
        let (vfs, file) = (first.vfs.clone(), file.clone());
        async move { vfs.sync(&file).await }
    });
    while server.requests().len() == before {
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    first.write(&file, ", tw").await;
    first.save_changes().await;
    assert_eq!(first.saved(), ["one", "one, tw"]);
    saving.await.unwrap().unwrap();
    server.set(|s| s.delay = Duration::ZERO);
    assert_eq!(first.saved(), ["one, tw"], "which has not arrived");
    drop(file);
    let before = server.count_method("PUT");
    let second = next(&server, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(second.saved(), ["one, tw"]);
    assert_eq!(server.count_method("PUT"), before);

    // Nor is what was saved while the file was open, and then uploaded.
    let file = second.open(path("/a.txt"));
    second.write(&file, ", two").await;
    second.sync(&file).await.unwrap();
    drop(file);
    let before = server.count_method("PUT");
    let third = next(&server, killed(second).await).await;
    third.shut_down().await;
    assert_eq!(third.saved().len(), 1);
    assert_eq!(server.count_method("PUT"), before);
}

#[tokio::test]
async fn changes_go_where_the_file_was_renamed_to() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "v1");
    let first = Mounted::of(&server);
    let rename = async |from: &str, to: &str| {
        let renamed = first.rename(&path(from), &path(to), false).await;
        renamed.unwrap();
    };
    let new = first.create(path("/new.tmp")).await.unwrap();
    first.write(&new, "new").await;
    rename("/new.tmp", "/new.txt").await;
    let file = first.open(path("/a.txt"));
    first.write(&file, ", v2").await;
    rename("/a.txt", "/b.txt").await;
    refuse(&server, true);
    first.close(&new).await.unwrap_err();
    first.write(&file, ", v3").await;
    first.close(&file).await.unwrap_err();
    rename("/new.txt", "/newer.txt").await;
    drop((new, file));
    tokio::time::sleep(MOMENT * 3).await; // the rename has it uploaded again, which fails
    refuse(&server, false);
    let second = next(&server, killed(first).await).await;
    arrives(&server, "/alice/newer.txt", "new").await;
    arrives(&server, "/alice/b.txt", "v1, v2, v3").await;
    done(second).await;
    let names = Mounted::of(&server).names("/").await;
    assert_eq!(names, ["b.txt", "newer.txt"]);
}

/// The upload had succeeded, and only the answer was missing.
#[tokio::test]
async fn what_the_server_has_already_is_no_conflict() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    // After the listing, and the `PUT` that shows how the server creates.
    server.fail_after(2, Failure::Disconnect);
    let failed = first.save_new("/new.txt", "x").await;
    assert_eq!(kind(failed), Some(ErrorKind::Io));
    assert_eq!(server.text("/alice/new.txt").as_deref(), Some("x"));
    let second = next(&server, killed(first).await).await;
    done(second).await;
    assert_eq!(server.created(), ["/alice/new.txt"]);
}

/// The copy in the recovery directory stays as it is.
#[tokio::test]
async fn a_file_that_waits_to_be_uploaded_can_be_changed() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "one").await.unwrap_err();
    let second = next(&server, killed(first).await).await;
    let file = second.open(path("/a.txt"));
    second.write(&file, ", two").await;
    assert_eq!(second.saved(), ["one"]);
    second.close(&file).await.unwrap_err();
    assert_eq!(second.saved(), ["one", "one, two"]);
    drop(file);
    // And once more, as there are two copies now.
    let third = next(&server, killed(second).await).await;
    assert_eq!(third.text(&third.open(path("/a.txt"))).await, "one, two");
    refuse(&server, false);
    third.sync_all().await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("one, two"));
    done(third).await;
}

// ---------------------------------------------------------------------- not uploading

/// The content can make no sense, and the program is not there any more to complete it.
#[tokio::test]
async fn what_a_program_was_still_writing_is_saved_and_not_uploaded() {
    let server = MockServer::start().await;
    server.put_file("/alice/doc.txt", "whole");
    let first = Mounted::of(&server);
    let doc = first.open(path("/doc.txt"));
    first.write(&doc, " and a ha").await;
    let new = first.create(path("/new.txt")).await.unwrap();
    first.write(&new, "beginning").await;
    let empty = first.create(path("/empty.txt")).await.unwrap();
    drop((doc, new, empty));

    let second = next(&server, killed(first).await).await;
    let mut saved = second.saved();
    saved.sort();
    assert_eq!(saved, ["beginning", "whole and a ha"]);
    assert_eq!(second.shown("/doc.txt").await, "whole");
    assert_eq!(second.names("/").await, ["doc.txt"]);
    second.shut_down().await;
    // They are for the user now.
    let third = next(&server, killed(second).await).await;
    third.shut_down().await;
    assert_eq!(third.saved().len(), 2);
    assert_eq!(server.count_method("PUT") + server.count_method("POST"), 0);
}

/// Ctrl-C has everything saved first, and after a second one nothing more is done.
#[tokio::test]
async fn what_was_saved_while_a_program_was_writing_is_not_uploaded() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    let (a, b) = (
        first.create(path("/a")).await,
        first.create(path("/b")).await,
    );
    let (a, b) = (a.unwrap(), b.unwrap());
    first.write(&a, "one").await;
    first.write(&b, "one").await;
    first.save_changes().await;
    first.write(&b, ", tw").await;
    drop((a, b));
    let second = next(&server, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(second.saved(), ["one", "one", "one, tw"]);
    assert_eq!(server.created(), [""; 0]);
}

/// Both have left their changes to the same file.
#[tokio::test]
async fn of_two_runs_the_later_changes_are_uploaded() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    let beside = next_with(&server, options(&first.local), tempfile::tempdir().unwrap()).await;
    refuse(&server, true);
    first.save_new("/a.txt", "earlier").await.unwrap_err();
    tokio::time::sleep(MOMENT).await;
    beside.save_new("/a.txt", "later").await.unwrap_err();
    refuse(&server, false);
    killed(beside).await;
    let second = next(&server, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("later"));
    assert_eq!(second.saved(), ["earlier"]);
    let third = next(&server, killed(second).await).await;
    third.shut_down().await;
    assert_eq!(server.uploads("/alice/a.txt"), 1);
}

/// It turns out only then.
#[tokio::test]
async fn a_conflict_at_the_end_is_left_to_the_user() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "v1");
    let first = Mounted::of(&server);
    let file = first.open(path("/a.txt"));
    first.write(&file, ", mine").await;
    server.put_file("/alice/a.txt", "theirs");
    first.shut_down().await;
    drop(file);
    assert_eq!(first.saved(), ["v1, mine"]);
    let before = server.count_method("PUT");
    let second = next(&server, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(server.count_method("PUT"), before);
    assert_eq!(second.saved(), ["v1, mine"]);
}

#[tokio::test]
async fn what_was_complete_before_is_uploaded_even_if_there_was_more_to_come() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "one").await.unwrap_err();
    let file = first.open(path("/a.txt"));
    first.write(&file, ", tw").await;
    drop(file);
    refuse(&server, false);
    let second = next(&server, killed(first).await).await;
    arrives(&server, "/alice/a.txt", "one").await;
    second.shut_down().await;
    assert_eq!(second.saved(), ["one, tw"]);
}

#[tokio::test]
async fn what_somebody_else_has_changed_since_is_not_overwritten() {
    let server = MockServer::start().await;
    for name in ["loaded.txt", "cleared.txt", "deleted.txt"] {
        server.put_file(&format!("/alice/{name}"), "v1");
    }
    let first = Mounted::of(&server);
    refuse(&server, true);
    for p in ["/loaded.txt", "/deleted.txt"] {
        let file = first.open(path(p));
        first.write(&file, ", mine").await;
        first.close(&file).await.unwrap_err();
    }
    assert_eq!(first.size("/cleared.txt").await, Some(2)); // as the system looks before it opens a file
    first.save("/cleared.txt", "mine").await.unwrap_err();
    first.save_new("/new.txt", "mine").await.unwrap_err();
    let local = killed(first).await;

    refuse(&server, false);
    let other = Mounted::of(&server);
    for p in ["/loaded.txt", "/cleared.txt"] {
        other.save(p, "theirs").await.unwrap();
    }
    other.save_new("/new.txt", "theirs").await.unwrap();
    server.remove("/alice/deleted.txt");
    let second = next(&server, local).await;
    second.shut_down().await;
    for name in ["loaded.txt", "cleared.txt", "new.txt"] {
        let text = server.text(&format!("/alice/{name}"));
        assert_eq!(text.as_deref(), Some("theirs"), "{name}");
    }
    assert!(!server.exists("/alice/deleted.txt"));
    let mut saved = second.saved();
    saved.sort();
    assert_eq!(saved, ["mine", "mine", "v1, mine", "v1, mine"]);
    // That was settled, so it is not tried again.
    let local = killed(second).await;
    let before = server.count_method("PUT");
    let third = next(&server, local).await;
    third.shut_down().await;
    assert_eq!(server.count_method("PUT"), before);
    assert_eq!(third.saved().len(), 4);
}

/// Many programs clear a file before they write it. Then only its date tells which version that was.
#[tokio::test]
async fn a_file_that_was_replaced_as_a_whole_is_uploaded_if_its_date_is_the_same() {
    let server = MockServer::start().await;
    server.put_file("/alice/dated.txt", "v1");
    server.put_file("/alice/unknown.txt", "v1");
    // A listing can be more precise than a header.
    let member = |name: &str| {
        json!({"id": format!("/alice/{name}"), "type": "DataResource",
            "modified": "2025-01-01T00:00:00.25Z", "representations": [{"format": "text/plain", "size": 2}]})
    };
    let listed = json!({
        "@context": "https://www.w3.org/ns/lws/v1", "id": "/alice/", "type": "Container",
        "totalItems": 2, "items": [member("dated.txt"), member("unknown.txt")],
    });
    server.override_listing("/alice/", listed.to_string());
    let first = Mounted::of(&server);
    refuse(&server, true);
    assert_eq!(first.size("/dated.txt").await, Some(2));
    first.save("/dated.txt", "v2").await.unwrap_err();
    first.save("/unknown.txt", "v2").await.unwrap_err(); // nobody has looked at it before
    let local = killed(first).await;
    refuse(&server, false);
    let second = next(&server, local).await;
    second.shut_down().await;
    assert_eq!(server.text("/alice/dated.txt").as_deref(), Some("v2"));
    assert_eq!(server.text("/alice/unknown.txt").as_deref(), Some("v1"));
    assert_eq!(second.saved(), ["v2"]);
}

#[tokio::test]
async fn what_was_deleted_does_not_come_back() {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "v1");
    let first = Mounted::of(&server);
    let file = first.open(path("/a.txt"));
    let scratch = first.create(path("/scratch")).await.unwrap();
    for (file, p) in [(&file, "/a.txt"), (&scratch, "/scratch")] {
        first.write(file, "x").await;
        first.remove_file(&path(p)).await.unwrap();
    }
    first.write(&scratch, "y").await;
    drop((file, scratch));
    let second = next(&server, killed(first).await).await;
    done(second).await;
    assert_eq!(server.created(), [""; 0]);
    assert!(!server.exists("/alice/a.txt"));
}

/// After a power failure a file can have the right size, and zeros in it.
#[tokio::test]
async fn what_may_be_broken_is_not_uploaded() {
    let server = MockServer::start().await;
    server.set(|s| s.put_creates = PutCreates::WhatIsAskedFor);
    for started in [None, Some(SystemTime::now() + LONG)] {
        let first = Mounted::of(&server);
        let file = first.create(path("/a.txt")).await.unwrap();
        first.write(&file, "perhaps").await;
        let local = killed_while_closing(first, &server, file).await;
        let restarted = Options {
            started,
            ..options(&local)
        };
        let second = next_with(&server, restarted, local).await;
        assert_eq!(second.saved(), ["perhaps"]);
        second.shut_down().await;
        // Nor after the next start, although that copy was written with care.
        let third = next(&server, killed(second).await).await;
        third.shut_down().await;
        assert!(!server.exists("/alice/a.txt"));
    }
    // What had been saved in the recovery directory is sure to be whole.
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/b.txt", "surely").await.unwrap_err();
    refuse(&server, false);
    let local = killed(first).await;
    let restarted = Options {
        started: None,
        ..options(&local)
    };
    let second = next_with(&server, restarted, local).await;
    arrives(&server, "/alice/b.txt", "surely").await;
    done(second).await;
}

#[tokio::test]
async fn changes_wait_until_their_storage_is_mounted() {
    let (server, other) = (MockServer::start().await, MockServer::start().await);
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "mine").await.unwrap_err();
    refuse(&server, false);
    let second = next(&other, killed(first).await).await;
    second.shut_down().await;
    assert_eq!(second.saved(), ["mine"]);
    assert_eq!(other.created(), [""; 0]);
    let third = next(&server, killed(second).await).await;
    arrives(&server, "/alice/a.txt", "mine").await;
    done(third).await;
}

/// The same storage can be mounted twice.
#[tokio::test]
async fn another_run_that_goes_on_is_left_alone() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "failed").await.unwrap_err();
    let open = first.create(path("/b.txt")).await.unwrap();
    first.write(&open, "unfinished").await;
    refuse(&server, false);

    let second = next_with(&server, options(&first.local), tempfile::tempdir().unwrap()).await;
    second.shut_down().await;
    assert_eq!(server.created(), [""; 0]);
    assert_eq!(first.saved(), ["failed"]);
    first.close(&open).await.unwrap();
    first.sync_all().await.unwrap();
    assert_eq!(server.created().len(), 2);
}

/// Who has seen to a copy in the recovery directory deletes it.
#[tokio::test]
async fn a_copy_that_the_user_has_deleted_is_not_uploaded() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    first.save_new("/a.txt", "a").await.unwrap_err();
    refuse(&server, false);
    let local = killed(first).await;
    let recovery = std::fs::read_dir(local.path().join("recovery")).unwrap();
    let copies = recovery
        .map(|f| f.unwrap().path())
        .filter(|f| f.is_file())
        .map(std::fs::remove_file);
    assert_eq!(copies.map(Result::unwrap).count(), 1);
    let second = next(&server, local).await;
    done(second).await;
    assert_eq!(server.created(), [""; 0]);
}

/// Then at least the local copy stays.
#[tokio::test]
async fn what_cannot_be_saved_in_the_recovery_directory_is_restored_too() {
    let server = MockServer::start().await;
    let first = Mounted::of(&server);
    refuse(&server, true);
    let file = first.create(path("/a.txt")).await.unwrap();
    first.write(&file, "a").await;
    let recovery = first.local.path().join("recovery");
    let saved = |writable: bool| {
        let mut permissions = std::fs::metadata(&recovery).unwrap().permissions();
        #[cfg(unix)]
        std::os::unix::fs::PermissionsExt::set_mode(
            &mut permissions,
            if writable { 0o700 } else { 0o500 },
        );
        #[cfg(windows)]
        permissions.set_readonly(!writable);
        std::fs::set_permissions(&recovery, permissions).unwrap();
    };
    saved(false);
    first.close(&file).await.unwrap_err();
    first.shut_down().await;
    drop(file);
    let was_saved = !first.saved().is_empty();
    let local = killed(first).await;
    saved(true);
    // Windows takes no notice of that for a directory, so there it was saved.
    assert_eq!(was_saved, cfg!(windows));
    let spool = std::fs::read_dir(local.path().join("spool")).unwrap();
    assert_eq!(spool.count(), usize::from(!was_saved));
    refuse(&server, false);
    let second = next(&server, local).await;
    arrives(&server, "/alice/a.txt", "a").await;
    done(second).await;
}
