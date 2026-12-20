//! The links that clients have given files and directories go with them when they are renamed.

mod common;

use std::time::{Duration, Instant};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path};
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{Failure, MockServer, PutCreates};
use serde_json::{Value, json};

const LICENSE: &str = "https://l.example/by/4.0/";

/// Renames something, replacing what is there, and returns the path that it has then.
async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<String> {
    let now = vfs.rename(&path(from), &path(to), true).await?;
    Ok(now.as_str().to_owned())
}

/// A server with a file `/a.txt` that has a licence.
async fn server_with_links() -> MockServer {
    let server = MockServer::start().await;
    server.put_file("/alice/a.txt", "content");
    license(&server, "/alice/a.txt");
    server
}

fn license(server: &MockServer, path: &str) {
    server.link(path, "", "license", json!({ "href": LICENSE }));
}

fn licensed() -> Vec<String> {
    vec![format!("license '{LICENSE}'")]
}

/// How many requests there were about the linkset of what is at `path`.
fn looks(server: &MockServer, path: &str) -> usize {
    server.count(&format!("GET {path}.meta"))
}

// ---------------------------------------------------------------------- what is copied

#[tokio::test]
async fn a_renamed_file_keeps_its_links() {
    for links_apart in [false, true] {
        for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
            let server = server_with_links().await;
            server.set(|s| (s.links_apart, s.put_creates) = (links_apart, put_creates));
            let a = "/alice/a.txt";
            let person = json!({"href": "https://schema.org/Person"});
            server.link(a, "", "type", person);
            let author = json!({"href": "https://me.example/", "title": "Me"});
            server.link(a, "", "author", author);
            server.link(a, "#part", "related", json!({"href": "https://r.example/"}));
            server.link(a, "https://x.example/", "about", json!({"href": "urn:a:b"}));
            let was = server.links(a);
            assert_eq!(was.len(), 5);

            let vfs = Mounted::of(&server);
            assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
            assert_eq!(server.links("/alice/b.txt"), was, "apart: {links_apart}");
            assert_eq!(server.text("/alice/b.txt").as_deref(), Some("content"));
            assert!(!server.exists(a));
            assert_eq!(server.count_method("PATCH"), 1);
            assert!(vfs.saved().is_empty());
        }
    }
}

/// Such a server has to be asked, as it only shows the links in the linkset.
#[tokio::test]
async fn a_file_without_links_costs_at_most_one_request_more() {
    for links_apart in [false, true] {
        let server = MockServer::start().await;
        server.set(|s| s.links_apart = links_apart);
        server.put_file("/alice/a.txt", "content");
        server.put_file("/alice/d/x", "x");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        let asked = usize::from(links_apart);
        for old in ["/alice/a.txt", "/alice/d/", "/alice/d/x"] {
            assert_eq!(looks(&server, old), asked, "{old}");
        }
        let about_links = server.requests().into_iter();
        let about_links = about_links.filter(|r| r.contains(".meta"));
        assert_eq!(about_links.count(), 3 * asked);
    }
}

#[tokio::test]
async fn everything_in_a_renamed_directory_keeps_its_links() {
    for (flat_ids, links_apart) in [(false, false), (true, false), (false, true)] {
        let server = MockServer::start().await;
        server.set(|s| {
            (s.flat_ids, s.links_apart) = (flat_ids, links_apart);
            s.page_size = 1; // each page has the links of the whole directory in its headers
        });
        server.put_file("/alice/d/x", "x");
        server.put_file("/alice/d/sub/y", "y");
        server.put_file("/alice/d/none", "");
        server.put_file("/alice/z", "z");
        let linked = ["/alice/d/", "/alice/d/sub/", "/alice/d/x", "/alice/d/sub/y"];
        for path in linked {
            license(&server, path);
        }
        let full = |p: &str| json!({ "href": format!("{}{p}", server.origin()) });
        // To something else that is renamed, to a part of it, and to what stays. The last is relative.
        server.link("/alice/d/x", "", "next", full("/alice/d/sub/y#part"));
        server.link("/alice/d/x", "#part", "next", full("/alice/d/x"));
        server.link("/alice/d/x", "", "prev", json!({"href": "../z"}));
        server.link("/alice/d/x", "", "see", full("/alice/d/none"));
        server.link("/alice/d/", "", "cover", json!({"href": "sub/"}));

        let vfs = Mounted::of(&server);
        assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
        let e = server.member("/alice/", "e").unwrap();
        let sub = server.member(&e, "sub").unwrap();
        let x = server.member(&e, "x").unwrap();
        let y = server.member(&sub, "y").unwrap();
        let origin = server.origin();
        let with_license = |others: &[String]| {
            let mut links = [&licensed(), others].concat();
            links.sort();
            links
        };
        let cover = format!("cover '{origin}{sub}'");
        assert_eq!(server.links(&e), with_license(&[cover]), "{e}");
        assert_eq!(server.links(&sub), licensed());
        assert_eq!(server.links(&y), licensed());
        let none = server.member(&e, "none").unwrap();
        let others = [
            format!("see '{origin}{none}'"),
            format!("next '{origin}{y}#part'"),
            format!("#part next '{origin}{x}'"),
            format!("prev '{origin}/alice/z'"),
        ];
        assert_eq!(server.links(&x), with_license(&others));
        assert_eq!(server.links(&none), [""; 0]);
        assert_eq!(looks(&server, "/alice/d/none"), usize::from(links_apart));
        assert!(!server.exists("/alice/d/"));
    }
}

/// As many editors save a file. Its licence is not for what has just been written to be without.
#[tokio::test]
async fn a_file_that_is_replaced_keeps_its_links_and_gets_the_others() {
    let server = server_with_links().await;
    server.put_file("/alice/b.txt", "b");
    license(&server, "/alice/b.txt");
    let vfs = Mounted::of(&server);
    vfs.save_new("/a.tmp", "new").await.unwrap();
    rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
    assert_eq!(server.links("/alice/a.txt"), licensed());
    assert_eq!(server.count_method("PATCH"), 0);

    let other = |href: &str| json!({ "href": href });
    server.link("/alice/b.txt", "", "license", other("https://l.example/2"));
    server.link("/alice/b.txt", "", "author", other("https://me.example/"));
    rename(&vfs, "/b.txt", "/a.txt").await.unwrap();
    let mut expected = licensed();
    expected.insert(0, "author 'https://me.example/'".into());
    expected.insert(1, "license 'https://l.example/2'".into());
    assert_eq!(server.links("/alice/a.txt"), expected);
}

#[tokio::test]
async fn a_directory_that_takes_the_place_of_an_empty_one_keeps_its_links() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/x", "x");
    server.mkdir("/alice/e/");
    license(&server, "/alice/d/");
    let there = json!({"href": "https://l.example/2"});
    server.link("/alice/e/", "", "license", there);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/d", "/e").await.unwrap();
    let mut expected = licensed();
    expected.insert(0, "license 'https://l.example/2'".into());
    assert_eq!(server.links("/alice/e/"), expected);
}

/// Then the copy is made of the local content, and not of a download.
#[tokio::test]
async fn an_open_file_keeps_its_links_and_can_be_saved_afterwards() {
    let server = server_with_links().await;
    let vfs = Mounted::of(&server);
    vfs.size("/a.txt").await; // as systems do before they open a file
    let file = vfs.open(path("/a.txt"));
    vfs.write(&file, "+").await;
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.links("/alice/b.txt"), licensed());
    assert_eq!(server.count("GET /alice/a.txt"), 1, "for the change only");
    vfs.write(&file, "+").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text("/alice/b.txt").as_deref(), Some("content++"));
    assert_eq!(server.links("/alice/b.txt"), licensed());
}

#[tokio::test]
async fn what_the_server_moves_keeps_its_links_without_further_ado() {
    let server = server_with_links().await;
    server.set(|s| s.movable = vec!["DataResource"]);
    server.mkdir("/alice/d/");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/d/a.txt").await.unwrap();
    assert_eq!(
        server.links("/alice/a.txt"),
        licensed(),
        "the same resource"
    );
    assert_eq!(server.count_method("PATCH"), 1);
}

// ---------------------------------------------------------------------- what the server does not take

/// The specification lets servers have more links of their own than it defines.
#[tokio::test]
async fn links_that_only_the_server_makes_are_left_to_it() {
    for links_apart in [false, true] {
        let server = server_with_links().await;
        server.set(|s| {
            s.own_relation = Some("https://s.example/quota");
            s.links_apart = links_apart;
        });
        server.put_file("/alice/none", "");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.links("/alice/b.txt"), licensed());
        assert_eq!(server.count_method("PATCH"), 1);
        rename(&vfs, "/none", "/still-none").await.unwrap();
        assert_eq!(server.count_method("PATCH"), 1, "there is nothing to add");
        assert!(vfs.saved().is_empty());
    }
}

/// As many editors save. The new file has such a link, too, before it takes the place of the other one.
#[tokio::test]
async fn links_that_only_the_server_makes_do_not_get_in_the_way_of_replacing_a_file() {
    let server = server_with_links().await;
    server.set(|s| s.own_relation = Some("https://s.example/quota"));
    let vfs = Mounted::of(&server);
    vfs.save_new("/a.tmp", "new").await.unwrap();
    rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
    assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));

    vfs.save_new("/b.tmp", "newer").await.unwrap();
    let author = json!({"href": "https://me.example/"});
    server.link("/alice/b.tmp", "", "author", author);
    rename(&vfs, "/b.tmp", "/a.txt").await.unwrap();
    let mut expected = licensed();
    expected.insert(0, "author 'https://me.example/'".into());
    assert_eq!(server.links("/alice/a.txt"), expected);
    assert!(vfs.saved().is_empty());

    // What is in a directory that takes the place of an empty one is new.
    server.put_file("/alice/d/x", "x");
    license(&server, "/alice/d/x");
    server.mkdir("/alice/e/");
    let vfs = Mounted::of(&server);
    let before = server.count_method("PATCH");
    rename(&vfs, "/d", "/e").await.unwrap();
    assert_eq!(server.links("/alice/e/x"), licensed());
    let patches = server.count_method("PATCH") - before;
    assert_eq!(patches, 2, "one for /e, which is refused, and one for /e/x");
    assert!(vfs.saved().is_empty());
}

/// The links in the only file in the recovery directory.
fn rescued(vfs: &Mounted) -> Value {
    let saved = vfs.saved();
    assert_eq!(saved.len(), 1, "{saved:?}");
    serde_json::from_str(&saved[0]).unwrap()
}

#[tokio::test]
async fn links_that_are_refused_are_saved_on_this_computer() {
    for status in [400, 403, 404, 405, 409, 412, 415, 422, 428, 501] {
        let server = server_with_links().await;
        server.set(|s| s.move_status = Some(status));
        let vfs = Mounted::of(&server);
        assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
        assert_eq!(server.text("/alice/b.txt").as_deref(), Some("content"));
        assert!(!server.exists("/alice/a.txt"), "{status}");
        // 412 only means that they have changed, but there is an end to that.
        let attempts = if status == 412 { 3 } else { 1 };
        assert_eq!(server.count_method("PATCH"), attempts, "{status}");
        let expected = json!({"linkset": [{
            "anchor": format!("{}b.txt", server.root()),
            "license": [{ "href": LICENSE }],
        }]});
        assert_eq!(rescued(&vfs), expected);
        assert_eq!(vfs.copies(), 0);
        let recovery = std::fs::read_dir(vfs.local.path().join("recovery")).unwrap();
        let mut names = recovery.map(|f| f.unwrap().file_name().into_string().unwrap());
        assert!(names.any(|name| name.ends_with("Z-b.txt.linkset.json")));
    }
}

/// Nobody may change the links there, so that says nothing about whose they are.
#[tokio::test]
async fn a_link_that_a_replaced_file_could_not_be_given_is_saved_too() {
    let server = server_with_links().await;
    server.put_file("/alice/b.txt", "b");
    let other = json!({"href": "https://l.example/2"});
    server.link("/alice/b.txt", "", "license", other.clone());
    server.set(|s| s.move_status = Some(403));
    let vfs = Mounted::of(&server);
    rename(&vfs, "/b.txt", "/a.txt").await.unwrap();
    assert_eq!(server.links("/alice/a.txt"), licensed());
    assert_eq!(rescued(&vfs)["linkset"][0]["license"], json!([other]));
}

#[tokio::test]
async fn links_that_the_server_leaves_out_silently_are_saved_too() {
    let server = server_with_links().await;
    server.set(|s| s.simple_links = true);
    let part = json!({"href": "https://r.example/", "title": "R"});
    server.link("/alice/a.txt", "#part", "related", part.clone());
    server.link("/alice/a.txt", "#part", "related", json!({"href": "g"}));
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.links("/alice/b.txt"), licensed());
    let expected = json!({"linkset": [{
        "anchor": format!("{}b.txt#part", server.root()),
        "related": [part, {"href": format!("{}g", server.root())}],
    }]});
    assert_eq!(rescued(&vfs), expected);
}

#[tokio::test]
async fn links_that_nobody_may_read_do_not_keep_a_file_from_being_renamed() {
    for links_apart in [false, true] {
        for status in [403, 404, 406, 501] {
            let server = server_with_links().await;
            server.set(|s| (s.linkset_status, s.links_apart) = (Some(status), links_apart));
            let vfs = Mounted::of(&server);
            assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
            assert_eq!(server.text("/alice/b.txt").as_deref(), Some("content"));
            assert!(!server.exists("/alice/a.txt"), "{status}");
        }
        for of_anchors in [false, true] {
            let server = server_with_links().await;
            server.set(|s| {
                let setting = if of_anchors {
                    &mut s.anchor_origin
                } else {
                    &mut s.linkset_origin
                };
                *setting = Some("https://elsewhere.example".into());
                s.links_apart = links_apart;
            });
            let vfs = Mounted::of(&server);
            rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
            assert!(!server.exists("/alice/a.txt"));
            assert_eq!(server.count_method("PATCH"), 0);
            assert!(vfs.saved().is_empty());
        }
    }
}

// ---------------------------------------------------------------------- what fails for now

#[tokio::test]
async fn a_file_whose_links_cannot_be_copied_now_stays_where_it_is() {
    for (reading, status, expected) in [
        (true, 500, ErrorKind::Io),
        (true, 401, ErrorKind::Forbidden),
        (true, 429, ErrorKind::Busy),
        (false, 500, ErrorKind::Io),
        (false, 401, ErrorKind::Forbidden),
        (false, 429, ErrorKind::Busy),
    ] {
        let server = server_with_links().await;
        server.put_file("/alice/d/x", "x");
        license(&server, "/alice/d/x");
        server.put_file("/alice/there", "there");
        let failing = Some(status);
        server.set(|s| {
            let setting = if reading {
                &mut s.linkset_status
            } else {
                &mut s.move_status
            };
            *setting = failing;
        });
        let vfs = Mounted::of(&server);
        for (from, to) in [("/a.txt", "/b.txt"), ("/d", "/e")] {
            let renamed = rename(&vfs, from, to).await;
            assert_eq!(kind(renamed.map(|_| ())), Some(expected), "{from} {status}");
        }
        assert_eq!(vfs.names("/").await, ["a.txt", "d", "there"]);
        assert_eq!(server.links("/alice/a.txt"), licensed());
        assert_eq!(server.links("/alice/d/x"), licensed());

        // What was there before cannot be brought back. The original stays at least.
        rename(&vfs, "/a.txt", "/there").await.unwrap_err();
        assert_eq!(vfs.names("/").await, ["a.txt", "d", "there"]);
        assert_eq!(server.text("/alice/there").as_deref(), Some("content"));
        assert!(vfs.saved().is_empty());

        server.set(|s| (s.linkset_status, s.move_status) = (None, None));
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.links("/alice/b.txt"), licensed());
    }
}

#[tokio::test]
async fn without_a_connection_a_file_stays_where_it_is_with_its_links() {
    let server = server_with_links().await;
    let vfs = Mounted::of(&server);
    // The directory, the file, and two attempts to create the copy. Then there are three to read the links.
    let mut plan = vec![None; 4];
    plan.resize(7, Some(Failure::Disconnect));
    server.plan(plan);
    let renamed = rename(&vfs, "/a.txt", "/b.txt").await;
    assert_eq!(kind(renamed.map(|_| ())), Some(ErrorKind::Io));
    assert_eq!(looks(&server, "/alice/a.txt"), 3);
    assert_eq!(vfs.names("/").await, ["a.txt"]);
    assert_eq!(server.links("/alice/a.txt"), licensed());
}

/// Makes the attempt to add the links of `/b.txt` end in this way.
fn fail_to_add(server: &MockServer, failure: Failure) {
    // The same four, the links of the original, the copy, and its links.
    server.fail_after(7, failure);
}

#[tokio::test]
async fn links_are_looked_at_again_if_somebody_changes_them_or_an_answer_is_lost() {
    for (failure, patches) in [(Failure::Status(412), 2), (Failure::Disconnect, 1)] {
        let server = server_with_links().await;
        let vfs = Mounted::of(&server);
        fail_to_add(&server, failure.clone());
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.links("/alice/b.txt"), licensed(), "{failure:?}");
        assert_eq!(server.count_method("PATCH"), patches, "{failure:?}");
        assert!(vfs.saved().is_empty());
    }
}

#[tokio::test]
async fn a_weak_etag_does_not_keep_links_from_being_copied() {
    let server = server_with_links().await;
    server.set(|s| s.weak_linkset_etags = true);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.links("/alice/b.txt"), licensed());
}

/// Waits until something `is_so`.
async fn until(is_so: impl Fn() -> bool) {
    let started = Instant::now();
    while !is_so() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Nobody waits for the rename by then, so it goes on until it is done.
#[tokio::test]
async fn links_are_copied_in_the_background_as_soon_as_that_is_possible() {
    for reading in [false, true] {
        let server = server_with_links().await;
        server.set(|s| {
            let setting = if reading {
                &mut s.linkset_status
            } else {
                &mut s.move_status
            };
            *setting = Some(500);
        });
        let vfs = Mounted::with(&server, LONG, MOMENT);
        let (from, to) = (path("/a.txt"), path("/b.txt"));
        let renamed = vfs.rename_within(Duration::ZERO, &from, &to, false);
        assert_eq!(renamed.await.unwrap(), to);
        arrives(&server, "/alice/b.txt", "content").await;
        let attempts = || match reading {
            true => looks(&server, "/alice/a.txt"),
            false => server.count_method("PATCH"),
        };
        until(|| attempts() >= 2).await;
        assert!(
            server.exists("/alice/a.txt"),
            "as long as the links are missing"
        );
        assert_eq!(vfs.names("/").await, ["b.txt"]);
        server.set(|s| (s.linkset_status, s.move_status) = (None, None));
        until(|| !server.exists("/alice/a.txt")).await;
        assert_eq!(server.links("/alice/b.txt"), licensed());
        assert!(vfs.saved().is_empty());
    }
}
