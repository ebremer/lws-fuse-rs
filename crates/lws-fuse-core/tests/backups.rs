//! A file keeps its links and its description when an editor saves it by renaming the old one to a backup.

mod common;

use std::time::Duration;

use common::{LONG, Mounted, kind, path};
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{Descriptions, Failure, MockServer, PutCreates};
use serde_json::json;

const A: &str = "/alice/a.txt";
const BACKUP: &str = "/alice/a.txt~";

/// Renames something, replacing what is there.
async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<()> {
    vfs.rename(&path(from), &path(to), true).await.map(drop)
}

async fn remove(vfs: &Mounted, p: &str) -> Result<()> {
    vfs.remove_file(&path(p)).await
}

/// A server with a file `/a.txt` that has a licence and a title.
async fn server() -> MockServer {
    let server = MockServer::start().await;
    server.put_file(A, "old");
    server.link(A, "", "license", json!({"href": "urn:l"}));
    server.describe(A, "<a.txt> <urn:title> \"A\" .");
    server
}

/// What belongs to the file at `path`: its links, and what is said about itself.
fn beside(server: &MockServer, path: &str) -> Vec<String> {
    let mut beside = server.links(path);
    let own = format!("<{}{path}> ", server.origin());
    let said = server.described(path);
    beside.extend(said.lines().map(|line| line.replace(&own, "")));
    beside
}

fn all() -> [&'static str; 2] {
    ["license 'urn:l'", "<urn:title> \"A\" ."]
}

/// How long an editor may take in some of these tests, and what is clearly longer. A busy computer needs its time,
/// too.
const SOON: Duration = Duration::from_secs(1);
const LATER: Duration = Duration::from_millis(1500);

/// Mounts the storage for editors that take no longer.
fn soon(server: &MockServer) -> Mounted {
    Mounted::but(server, |options| options.save_time = SOON)
}

/// How many requests there were about the links and the description of what is at `path`, or for its headers.
fn looks(server: &MockServer, path: &str) -> usize {
    let about = [".meta", ".desc"].map(|ending| format!(" {path}{ending}"));
    let head = format!("HEAD {path}");
    let requests = server.requests().into_iter();
    let looks = requests.filter(|r| *r == head || about.iter().any(|a| r.ends_with(a)));
    looks.count()
}

// ---------------------------------------------------------------------- how editors save

#[tokio::test]
async fn a_file_keeps_everything_when_vim_saves_it() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        // It takes another name if there is something with the first.
        for backup in ["/a.txt~", "/a.txtz", "/backups/a"] {
            let server = server().await;
            server.set(|s| s.put_creates = put_creates);
            server.mkdir("/alice/backups/");
            let vfs = Mounted::of(&server);
            for content in ["new", "newer"] {
                rename(&vfs, "/a.txt", backup).await.unwrap();
                vfs.save_new("/a.txt", content).await.unwrap();
                remove(&vfs, backup).await.unwrap();
                assert_eq!(server.text(A).as_deref(), Some(content));
                assert_eq!(beside(&server, A), all(), "{backup}");
                assert_eq!(vfs.names("/").await, ["a.txt", "backups"]);
            }
            assert!(vfs.saved().is_empty());
        }
    }
}

/// As Emacs does, and vim if it is told to. Nobody deletes it then.
#[tokio::test]
async fn a_file_keeps_everything_if_the_backup_stays() {
    for backup in ["/a.txt~", "/a.txt.~1~"] {
        let server = server().await;
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", backup).await.unwrap();
        vfs.save_new("/a.txt", "new").await.unwrap();
        assert_eq!(beside(&server, A), all(), "{backup}");
        let backup = format!("/alice{backup}");
        assert_eq!(beside(&server, &backup), all(), "the backup, too");
        assert_eq!(server.text(&backup).as_deref(), Some("old"));

        // That was all. It can be deleted at any time.
        let before = looks(&server, &backup);
        remove(&vfs, backup.trim_start_matches("/alice"))
            .await
            .unwrap();
        assert_eq!(looks(&server, &backup), before);
        assert_eq!(beside(&server, A), all());
    }
}

/// Others write the new file first, under a name of its own.
#[tokio::test]
async fn a_file_keeps_everything_if_the_new_one_is_renamed() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/new.tmp", "new").await.unwrap();
    rename(&vfs, "/a.txt", "/old.tmp").await.unwrap();
    rename(&vfs, "/new.tmp", "/a.txt").await.unwrap();
    remove(&vfs, "/old.tmp").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some("new"));
    assert_eq!(beside(&server, A), all());

    // What the new one had already stays.
    vfs.save_new("/new.tmp", "newer").await.unwrap();
    server.link("/alice/new.tmp", "", "license", json!({"href": "urn:k"}));
    rename(&vfs, "/a.txt", "/old.tmp").await.unwrap();
    rename(&vfs, "/new.tmp", "/a.txt").await.unwrap();
    remove(&vfs, "/old.tmp").await.unwrap();
    let expected = ["license 'urn:k'", all()[0], all()[1]];
    assert_eq!(beside(&server, A), expected);
}

/// It is only uploaded a moment later, in case somebody writes to it. The backup can be deleted before.
#[tokio::test]
async fn an_empty_file_keeps_everything_too() {
    let server = server().await;
    let vfs = Mounted::with(&server, LONG, LONG);
    rename(&vfs, "/a.txt", "/a.txt~").await.unwrap();
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.close(&file).await.unwrap();
    assert!(!server.exists(A));
    remove(&vfs, "/a.txt~").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some(""));
    assert_eq!(beside(&server, A), all());
}

/// As on Windows, where the rename may still be under way when the new file is created.
#[tokio::test]
async fn a_file_keeps_everything_if_the_rename_takes_long() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.delay = Duration::from_millis(20));
    let (file, backup) = (path("/a.txt"), path("/old"));
    let renamed = vfs.rename_within(Duration::ZERO, &file, &backup, false);
    assert_eq!(renamed.await.unwrap(), backup);
    vfs.save_new("/a.txt", "new").await.unwrap();
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some("new"));
    assert_eq!(beside(&server, A), all());
}

#[tokio::test]
async fn a_file_keeps_everything_if_the_server_moves_the_old_one() {
    let server = server().await;
    server.set(|s| (s.movable, s.new_ids_on_move) = (vec!["DataResource"], true));
    server.mkdir("/alice/old/");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old/a.txt").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    // A move leaves the description as it is, with the old URL.
    remove(&vfs, "/old/a.txt").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some("new"));
    assert_eq!(beside(&server, A), all());
}

#[tokio::test]
async fn a_file_keeps_its_links_on_a_server_without_descriptions() {
    for links_apart in [false, true] {
        let server = server().await;
        server.set(|s| (s.descriptions, s.links_apart) = (Descriptions::None, links_apart));
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/old").await.unwrap();
        vfs.save_new("/a.txt", "new").await.unwrap();
        remove(&vfs, "/old").await.unwrap();
        assert_eq!(server.links(A), all()[..1]);
    }
}

/// The end of writing the new file and the deletion of the backup can come at the same time, as on Linux.
#[tokio::test]
async fn everything_is_only_handed_back_once() {
    let server = server().await;
    server.describe(A, "<a.txt> <urn:by> [ <urn:name> \"Me\" ] .");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/a.txt~").await.unwrap();
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "new").await;
    vfs.sync(&file).await.unwrap();
    let (closed, removed) = tokio::join!(vfs.close(&file), remove(&vfs, "/a.txt~"));
    closed.and(removed).unwrap();
    assert_eq!(server.count("PUT /alice/a.txt.desc"), 1);
    assert_eq!(server.described(A).matches("\"Me\"").count(), 1);
    assert_eq!(server.links(A), all()[..1]);
}

// ---------------------------------------------------------------------- what is not a backup

#[tokio::test]
async fn a_file_that_is_only_renamed_keeps_everything_for_itself() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    vfs.save_new("/a.txt", "another").await.unwrap();
    assert_eq!(beside(&server, A), [""; 0]);
    assert_eq!(beside(&server, "/alice/b.txt"), all());
}

#[tokio::test]
async fn a_file_that_comes_long_after_a_rename_has_nothing_to_do_with_it() {
    let server = server().await;
    let vfs = soon(&server);
    rename(&vfs, "/a.txt", "/a.txt~").await.unwrap();
    tokio::time::sleep(LATER).await;
    vfs.save_new("/a.txt", "another").await.unwrap();
    remove(&vfs, "/a.txt~").await.unwrap();
    assert_eq!(beside(&server, A), [""; 0]);
}

#[tokio::test]
async fn a_file_that_is_deleted_long_after_another_took_its_place_was_no_backup() {
    let server = server().await;
    let vfs = soon(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    vfs.save_new("/a.txt", "another").await.unwrap();
    tokio::time::sleep(LATER).await;
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(beside(&server, A), [""; 0]);
}

#[tokio::test]
async fn it_does_not_matter_how_long_the_new_file_takes_to_be_uploaded() {
    let server = server().await;
    let vfs = soon(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    let file = vfs.create(path("/a.txt")).await.unwrap();
    vfs.write(&file, "new").await;
    tokio::time::sleep(LATER).await;
    vfs.close(&file).await.unwrap();
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(beside(&server, A), all());
}

/// Either of them is worth it.
#[tokio::test]
async fn a_file_keeps_its_links_or_its_description_if_it_only_has_one_of_them() {
    for has_links in [true, false] {
        let server = MockServer::start().await;
        server.put_file(A, "old");
        if has_links {
            server.link(A, "", "license", json!({"href": "urn:l"}));
        } else {
            server.describe(A, "<a.txt> <urn:title> \"A\" .");
        }
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/old").await.unwrap();
        vfs.save_new("/a.txt", "new").await.unwrap();
        remove(&vfs, "/old").await.unwrap();
        assert_eq!(beside(&server, A), [all()[usize::from(!has_links)]]);
    }
}

#[tokio::test]
async fn a_file_with_nothing_beside_it_costs_no_request_more() {
    let server = MockServer::start().await;
    server.put_file(A, "old");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/a.txt~").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    remove(&vfs, "/a.txt~").await.unwrap();
    assert_eq!(looks(&server, BACKUP), 0);
    assert_eq!(looks(&server, A), 1, "to rename it");
}

#[tokio::test]
async fn a_backup_can_be_renamed_back_or_deleted_without_a_new_file() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    // As if the new file could not be written.
    rename(&vfs, "/a.txt", "/a.txt~").await.unwrap();
    rename(&vfs, "/a.txt~", "/a.txt").await.unwrap();
    assert_eq!(beside(&server, A), all());

    rename(&vfs, "/a.txt", "/old").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    remove(&vfs, "/a.txt").await.unwrap();
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(vfs.names("/").await, [""; 0]);

    // Without a new file there is nothing to look for.
    let server = self::server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    let before = server.requests().len();
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(server.requests().split_off(before), ["DELETE /alice/old"]);
}

/// No editor here has anything to do with that.
#[tokio::test]
async fn a_file_that_somebody_else_has_put_there_is_not_given_anything() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    server.put_file(A, "theirs");
    vfs.storage().list(&path("/")).await.unwrap(); // so that it is known here
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some("theirs"));
    assert_eq!(beside(&server, A), [""; 0]);
}

/// What is at the path of the backup by then is something else.
#[tokio::test]
async fn a_file_that_replaces_the_backup_is_none() {
    let server = server().await;
    server.put_file("/alice/c.txt", "c");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    rename(&vfs, "/old", "/older").await.unwrap();
    rename(&vfs, "/c.txt", "/old").await.unwrap();
    let before = looks(&server, "/alice/old");
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(looks(&server, "/alice/old"), before);
    assert_eq!(beside(&server, A), [""; 0]);
    assert_eq!(beside(&server, "/alice/older"), all());
}

// ---------------------------------------------------------------------- what fails

/// It has what would be lost.
#[tokio::test]
async fn a_backup_stays_as_long_as_it_cannot_be_handed_back() {
    for backup in ["/a.txt~", "/old"] {
        let server = server().await;
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", backup).await.unwrap();
        server.set(|s| s.description_write_status = Some(500));
        vfs.save_new("/a.txt", "new").await.unwrap();
        let refused = remove(&vfs, backup).await;
        assert_eq!(kind(refused), Some(ErrorKind::Io), "{backup}");
        let there = format!("/alice{backup}");
        assert_eq!(beside(&server, &there), all());
        assert_eq!(server.text(A).as_deref(), Some("new"), "it is saved");

        server.set(|s| s.description_write_status = None);
        remove(&vfs, backup).await.unwrap();
        assert!(!server.exists(&there));
        assert_eq!(beside(&server, A), all());
        assert!(vfs.saved().is_empty());
    }
}

#[tokio::test]
async fn what_the_server_does_not_take_back_is_saved_on_this_computer() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    server.set(|s| s.description_write_status = Some(403));
    vfs.save_new("/a.txt", "new").await.unwrap();
    remove(&vfs, "/old").await.unwrap();
    assert!(!server.exists("/alice/old"));
    assert_eq!(server.links(A), all()[..1]);
    let expected = format!("<{}{A}> <urn:title> \"A\" .\n", server.origin());
    assert_eq!(vfs.saved(), [expected]);
}

/// It may have been deleted elsewhere. Then there is nothing to hand back, and nothing to delete.
#[tokio::test]
async fn a_backup_that_is_gone_already_is_not_found() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    server.remove("/alice/old");
    let missing = remove(&vfs, "/old").await;
    assert_eq!(kind(missing), Some(ErrorKind::NotFound));
    assert_eq!(server.text(A).as_deref(), Some("new"));
}

/// The new file is only here then, and the old one is the only one that the server has.
#[tokio::test]
async fn a_backup_stays_if_the_new_file_cannot_be_uploaded() {
    for backup in ["/a.txt~", "/old"] {
        let server = server().await;
        let vfs = soon(&server);
        rename(&vfs, "/a.txt", backup).await.unwrap();
        let before = server.count_method("POST");
        server.set(|s| s.write_status = Some(500));
        vfs.save_new("/a.txt", "new").await.unwrap_err();
        let attempts = server.count_method("POST") - before;
        assert_eq!(attempts, 1, "not again at once for a backup");
        tokio::time::sleep(LATER).await; // which makes no difference
        let refused = remove(&vfs, backup).await;
        assert_eq!(kind(refused), Some(ErrorKind::Io), "{backup}");
        let there = format!("/alice{backup}");
        assert_eq!(server.text(&there).as_deref(), Some("old"));
        server.set(|s| s.write_status = None);
        remove(&vfs, backup).await.unwrap();
        assert_eq!(server.text(A).as_deref(), Some("new"));
        assert_eq!(beside(&server, A), all());
    }
}

#[tokio::test]
async fn without_a_connection_for_a_moment_everything_is_handed_back_all_the_same() {
    let server = server().await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/old").await.unwrap();
    vfs.save_new("/a.txt", "new").await.unwrap();
    server.fail_next(1, Failure::Disconnect);
    remove(&vfs, "/old").await.unwrap();
    assert_eq!(beside(&server, A), all());
}
