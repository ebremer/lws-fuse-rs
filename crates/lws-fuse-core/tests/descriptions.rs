//! The descriptions that clients have written about files and directories go with them when they are renamed.

mod common;

use std::time::{Duration, Instant};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path};
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{Descriptions, Failure, MockServer, PutCreates};
use serde_json::json;

const A: &str = "/alice/a.txt";
const B: &str = "/alice/b.txt";

/// Renames something, replacing what is there, and returns the path that it has then.
async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<String> {
    let now = vfs.rename(&path(from), &path(to), true).await?;
    Ok(now.as_str().to_owned())
}

/// That what is at `path` has this title.
fn title(server: &MockServer, path: &str, title: &str) -> String {
    let url = format!("{}{path}", server.origin());
    format!("<{url}> <http://purl.org/dc/terms/title> \"{title}\" .\n")
}

/// A server with a file `/a.txt` that has a title.
async fn server_with_title() -> MockServer {
    let server = MockServer::start().await;
    server.put_file(A, "content");
    server.describe(A, "<a.txt> <http://purl.org/dc/terms/title> \"A\" .");
    server
}

/// The requests about the description of what is at `path`.
fn looks(server: &MockServer, path: &str) -> usize {
    let about = format!(" {path}.desc");
    let requests = server.requests().into_iter();
    requests.filter(|r| r.ends_with(&about)).count()
}

/// The content of the only file in the recovery directory, whose name ends like this.
fn saved(vfs: &Mounted, ending: &str) -> String {
    let files = std::fs::read_dir(vfs.local.path().join("recovery")).unwrap();
    let files = files.map(|f| f.unwrap().path()).filter(|f| f.is_file());
    let files: Vec<_> = files.collect();
    assert_eq!(files.len(), 1, "{files:?}");
    assert!(files[0].to_str().unwrap().ends_with(ending), "{files:?}");
    std::fs::read_to_string(&files[0]).unwrap()
}

/// Waits until something `is_so`.
async fn until(is_so: impl Fn() -> bool) {
    let started = Instant::now();
    while !is_so() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------- what is copied

#[tokio::test]
async fn a_renamed_file_keeps_its_description() {
    for put_creates in [PutCreates::Nothing, PutCreates::WhatIsAskedFor] {
        let server = server_with_title().await;
        server.set(|s| s.put_creates = put_creates);
        let vfs = Mounted::of(&server);
        assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
        assert_eq!(server.described(B), title(&server, B, "A"), "the new URL");
        assert_eq!(server.text(B).as_deref(), Some("content"));
        assert!(!server.exists(A));
        assert_eq!(server.count("PUT /alice/b.txt.desc"), 1);
        assert!(vfs.saved().is_empty());

        // And again, with what this client has written.
        rename(&vfs, "/b.txt", "/a.txt").await.unwrap();
        assert_eq!(server.described(A), title(&server, A, "A"));
    }
}

/// That is all that is needed to see that nobody has written anything.
#[tokio::test]
async fn a_file_without_a_description_costs_at_most_one_request_more() {
    for (descriptions, links_apart, asked) in [
        (Descriptions::OfEverything, false, 1),
        (Descriptions::None, false, 0),
        (Descriptions::None, true, 0),
    ] {
        let server = MockServer::start().await;
        server.set(|s| (s.descriptions, s.links_apart) = (descriptions, links_apart));
        server.put_file(A, "content");
        server.put_file("/alice/d/x", "x");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        for (old, new) in [
            (A, B),
            ("/alice/d/", "/alice/e/"),
            ("/alice/d/x", "/alice/e/x"),
        ] {
            assert_eq!(looks(&server, old), asked, "{old} {descriptions:?}");
            assert_eq!(looks(&server, new), 0);
            assert_eq!(server.count(&format!("HEAD {new}")), 0);
        }
    }
}

#[tokio::test]
async fn everything_in_a_renamed_directory_keeps_its_description() {
    for flat_ids in [false, true] {
        let server = MockServer::start().await;
        server.set(|s| (s.flat_ids, s.page_size) = (flat_ids, 1));
        server.put_file("/alice/d/x", "x");
        server.put_file("/alice/d/sub/y", "y");
        server.put_file("/alice/d/none", "");
        server.put_file("/alice/z", "z");
        let next = |to: &str| format!("<> <http://purl.org/dc/terms/relation> <{to}> .");
        // What is below the description's own URL is about something that was renamed, too, or that stays.
        server.describe("/alice/d/", &next("/alice/d/sub/"));
        server.describe("/alice/d/sub/", &next("/alice/d/x#part"));
        server.describe("/alice/d/x", &next("sub/y"));
        server.describe("/alice/d/sub/y", &next("/alice/z"));

        let vfs = Mounted::of(&server);
        assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
        let e = server.member("/alice/", "e").unwrap();
        let member = |container: &str, name: &str| server.member(container, name).unwrap();
        let (sub, x) = (member(&e, "sub"), member(&e, "x"));
        let (y, none) = (member(&sub, "y"), member(&e, "none"));
        let origin = server.origin();
        for (of, to) in [
            (&e, &sub),
            (&sub, &format!("{x}#part")),
            (&x, &y),
            (&y, &"/alice/z".into()),
        ] {
            // `<>` is the description itself, which is another now, too.
            let expected = format!(
                "<{origin}{of}.desc> <http://purl.org/dc/terms/relation> <{origin}{to}> .\n"
            );
            assert_eq!(server.described(of), expected);
        }
        assert_eq!(server.described(&none), "");
        assert!(!server.exists("/alice/d/"));
        assert!(vfs.saved().is_empty());
    }
}

/// As many editors save a file. What has just been written has no title, but the file does.
#[tokio::test]
async fn a_file_that_is_replaced_keeps_its_description_and_gets_the_other() {
    let server = server_with_title().await;
    server.put_file(B, "b");
    server.describe(B, "<b.txt> <http://purl.org/dc/terms/title> \"B\" .");
    let vfs = Mounted::of(&server);
    vfs.save_new("/a.tmp", "new").await.unwrap();
    let was = server.described(A);
    rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
    assert_eq!(server.text(A).as_deref(), Some("new"));
    assert_eq!(server.described(A), was);
    assert_eq!(looks(&server, A), 0);

    rename(&vfs, "/b.txt", "/a.txt").await.unwrap();
    let both = title(&server, A, "A").replace("\"A\"", "\"A\" , \"B\"");
    assert_eq!(server.described(A), both);
    assert!(vfs.saved().is_empty());

    // If both say the same, there is nothing to add.
    server.put_file(B, "b");
    server.describe(B, "<b.txt> <http://purl.org/dc/terms/title> \"B\" .");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/b.txt", "/a.txt").await.unwrap();
    assert_eq!(server.described(A), both);
    assert_eq!(server.count("PUT /alice/a.txt.desc"), 1);
}

#[tokio::test]
async fn an_open_file_keeps_its_description() {
    let server = server_with_title().await;
    let vfs = Mounted::of(&server);
    let file = vfs.open(path("/a.txt"));
    vfs.write(&file, "+").await;
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    vfs.write(&file, "+").await;
    vfs.close(&file).await.unwrap();
    assert_eq!(server.text(B).as_deref(), Some("content++"));
    assert_eq!(server.described(B), title(&server, B, "A"));
}

#[tokio::test]
async fn what_the_server_moves_keeps_its_description_as_it_is() {
    let server = server_with_title().await;
    server.set(|s| s.movable = vec!["DataResource"]);
    server.mkdir("/alice/d/");
    let was = server.described(A);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/d/a.txt").await.unwrap();
    assert_eq!(server.described(A), was, "the same resource");
    assert_eq!(looks(&server, A), 0);
}

// ---------------------------------------------------------------------- what is no description beside it

/// LWS allows a server to take RDF for its own description. Then it is in the content, which is copied as it is.
#[tokio::test]
async fn a_file_that_is_its_own_description_is_not_changed() {
    let server = MockServer::start().await;
    server.set(|s| s.descriptions = Descriptions::OfTurtleItself);
    let content = "<a.ttl> a <#Thing> .";
    server.add_file("/alice/a.ttl", "/alice/", content, "text/turtle");
    server.put_file(A, "<c> <d> <e> .");
    server.describe(A, "<a.txt> <http://purl.org/dc/terms/title> \"A\" .");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.ttl", "/b.ttl").await.unwrap();
    assert_eq!(server.text("/alice/b.ttl").as_deref(), Some(content));
    assert_eq!(server.uploads("/alice/b.ttl"), 1);
    assert_eq!(server.count("GET /alice/a.ttl"), 1, "as a file only");
    assert!(vfs.saved().is_empty());

    // Here only the copy is. To give it the description of the original would overwrite it.
    rename(&vfs, "/a.txt", "/c.ttl").await.unwrap();
    let there = server.text("/alice/c.ttl");
    assert_eq!(there.as_deref(), Some("<c> <d> <e> ."));
    let lost = saved(&vfs, "Z-c.ttl.description.ttl");
    assert_eq!(lost, title(&server, "/alice/c.ttl", "A"));
}

/// In earlier drafts clients used the same relation for what they liked, and many files can share that.
#[tokio::test]
async fn a_schema_that_a_client_has_linked_to_is_linked_to_again() {
    let schema = "<http://x.example/S> a <http://www.w3.org/ns/shacl#NodeShape> .";
    for place in [
        "/alice/schema.ttl",
        "/alice/schema.json",
        "/alice/missing",
        "https://elsewhere.example/schema",
    ] {
        let server = MockServer::start().await;
        server.set(|s| s.descriptions = Descriptions::None);
        server.add_file("/alice/schema.ttl", "/alice/", schema, "text/turtle");
        server.add_file("/alice/schema.json", "/alice/", "{}", "application/json");
        let target = match place.strip_prefix('/') {
            Some(_) => format!("{}{place}", server.origin()),
            None => place.to_owned(),
        };
        let target = json!({"href": target, "title": "Schema"});
        for file in [A, "/alice/d/x"] {
            server.put_file(file, "content");
            server.link(file, "", "describedby", target.clone());
            server.link(file, "", "license", json!({"href": "urn:l"}));
        }
        let was = server.links(A);
        assert_eq!(was.len(), 2);
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        for now in [B, "/alice/e/x"] {
            assert_eq!(server.links(now), was, "{place}");
        }
        assert_eq!(server.text("/alice/schema.ttl").as_deref(), Some(schema));
        assert_eq!(server.uploads("/alice/schema.ttl"), 0);
        assert!(vfs.saved().is_empty());
    }
}

#[tokio::test]
async fn such_a_link_that_is_refused_is_saved_as_a_link() {
    let server = MockServer::start().await;
    server.set(|s| (s.descriptions, s.move_status) = (Descriptions::None, Some(403)));
    server.put_file(A, "content");
    server.link(A, "", "describedby", json!({"href": "urn:schema"}));
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert!(!server.exists(A));
    let lost = saved(&vfs, "Z-b.txt.linkset.json");
    assert!(lost.contains("urn:schema"), "{lost}");
}

/// Nothing says that it belongs to the file that is replaced. It may be the schema of many others.
#[tokio::test]
async fn what_may_be_a_schema_is_never_changed() {
    let server = MockServer::start().await;
    server.set(|s| s.descriptions = Descriptions::None);
    for name in ["a", "b"] {
        let schema = format!("/alice/{name}.ttl");
        let says = format!("<urn:{name}> a <urn:Shape> .");
        server.add_file(&schema, "/alice/", says, "text/turtle");
        let file = format!("/alice/{name}.txt");
        server.put_file(&file, name);
        let url = format!("{}{schema}", server.origin());
        server.link(&file, "", "describedby", json!({ "href": url }));
    }
    let vfs = Mounted::of(&server);
    vfs.save_new("/new", "without a description").await.unwrap();
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.text(B).as_deref(), Some("a"));
    for name in ["a", "b"] {
        let says = server.text(&format!("/alice/{name}.ttl"));
        assert_eq!(says, Some(format!("<urn:{name}> a <urn:Shape> .")));
    }
    let lost = saved(&vfs, "Z-b.txt.description.ttl");
    assert_eq!(lost, "<urn:a> a <urn:Shape> .\n");
}

/// Either the server has shown that new files get one, or the description says itself what it belongs to.
#[tokio::test]
async fn the_description_of_a_replaced_file_is_changed_if_it_is_certain_that_it_is_one() {
    for (says_so, has_created, put_creates) in [
        (false, false, PutCreates::Nothing),
        (true, false, PutCreates::Nothing),
        (false, true, PutCreates::Nothing),
        (false, true, PutCreates::WhatIsAskedFor),
    ] {
        let server = server_with_title().await;
        server.set(|s| (s.says_what_is_described, s.put_creates) = (says_so, put_creates));
        server.put_file(B, "b");
        let vfs = Mounted::of(&server);
        if has_created {
            vfs.save_new("/new", "x").await.unwrap();
        }
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        let expected = title(&server, B, "A");
        if says_so || has_created {
            assert_eq!(server.described(B), expected);
            assert!(vfs.saved().is_empty());
        } else {
            assert_eq!(server.described(B), "");
            assert_eq!(saved(&vfs, "Z-b.txt.description.ttl"), expected);
        }
        assert!(!server.exists(A));
    }
}

/// Nor need the answer to their creation show that. Then the copy itself does.
#[tokio::test]
async fn what_is_new_certainly_has_a_description_of_its_own() {
    let server = server_with_title().await;
    server.set(|s| s.links_on_creation = false);
    server.put_file("/alice/d/x", "x");
    server.describe("/alice/d/x", "<x> <http://purl.org/dc/terms/title> \"X\" .");
    server.mkdir("/alice/e/");
    rename(&Mounted::of(&server), "/a.txt", "/b.txt")
        .await
        .unwrap();
    assert_eq!(server.described(B), title(&server, B, "A"));
    // It is in a directory that was there before, but is new itself.
    let vfs = Mounted::of(&server);
    rename(&vfs, "/d", "/e").await.unwrap();
    let x = "/alice/e/x";
    assert_eq!(server.described(x), title(&server, x, "X"));
    assert!(vfs.saved().is_empty());
}

// ---------------------------------------------------------------------- what the server does not take

#[tokio::test]
async fn a_description_that_is_refused_is_saved_on_this_computer() {
    for status in [400, 403, 404, 405, 409, 412, 413, 415, 428, 501] {
        let server = server_with_title().await;
        server.set(|s| s.description_write_status = Some(status));
        let vfs = Mounted::of(&server);
        assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
        assert_eq!(server.text(B).as_deref(), Some("content"));
        assert!(!server.exists(A), "{status}");
        // 412 only means that it has changed, but there is an end to that.
        let attempts = if status == 412 { 3 } else { 1 };
        assert_eq!(server.count("PUT /alice/b.txt.desc"), attempts, "{status}");
        let lost = saved(&vfs, "Z-b.txt.description.ttl");
        assert_eq!(lost, title(&server, B, "A"));
        assert_eq!(vfs.copies(), 0);
    }
}

#[tokio::test]
async fn a_description_that_the_server_drops_silently_is_saved_too() {
    let server = server_with_title().await;
    server.set(|s| s.forgets_descriptions = true);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    let lost = saved(&vfs, "Z-b.txt.description.ttl");
    assert_eq!(lost, title(&server, B, "A"));
    assert_eq!(server.count("PUT /alice/b.txt.desc"), 1);
}

#[tokio::test]
async fn a_description_that_cannot_be_understood_is_saved_to_the_letter() {
    let server = server_with_title().await;
    let says = "<a.txt> is what? # comment";
    server.describe(A, says);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert!(!server.exists(A));
    assert_eq!(server.described(B), "");
    assert_eq!(saved(&vfs, "Z-b.txt.description.ttl"), says);

    // Nor is one changed that is there.
    let server = server_with_title().await;
    server.set(|s| s.says_what_is_described = true);
    server.put_file(B, "b");
    server.describe(B, says);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.described(B), says);
    let lost = saved(&vfs, "Z-b.txt.description.ttl");
    assert_eq!(lost, title(&server, B, "A"));
}

#[tokio::test]
async fn a_description_that_nobody_may_read_does_not_keep_a_file_from_being_renamed() {
    for status in [Some(403), Some(404), Some(406), Some(501), None] {
        let server = server_with_title().await;
        server.set(|s| {
            s.description_status = status;
            s.description_type = "text/html";
        });
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert!(!server.exists(A), "{status:?}");
        assert_eq!(server.text(B).as_deref(), Some("content"));
        assert_eq!(server.count("PUT /alice/b.txt.desc"), 0);
        assert!(vfs.saved().is_empty());
    }
}

/// Another server would get the user's credentials.
#[tokio::test]
async fn a_description_on_another_server_is_not_asked_for() {
    let elsewhere = MockServer::start().await;
    let server = server_with_title().await;
    server.set(|s| s.description_origin = Some(elsewhere.origin()));
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert!(!server.exists(A));
    assert_eq!(elsewhere.requests(), [""; 0]);
    assert_eq!(looks(&server, B), 0);
}

#[tokio::test]
async fn n_triples_are_turtle_too() {
    for media_type in ["application/n-triples", "Text/Turtle; charset=utf-8"] {
        let server = server_with_title().await;
        server.describe(A, &title(&server, A, "A"));
        server.set(|s| s.description_type = media_type);
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.described(B), title(&server, B, "A"));
    }
}

// ---------------------------------------------------------------------- what fails for now

#[tokio::test]
async fn a_file_whose_description_cannot_be_copied_now_stays_where_it_is() {
    for (reading, status, expected) in [
        (true, 500, ErrorKind::Io),
        (true, 401, ErrorKind::Forbidden),
        (true, 429, ErrorKind::Busy),
        (false, 500, ErrorKind::Io),
        (false, 401, ErrorKind::Forbidden),
        (false, 429, ErrorKind::Busy),
    ] {
        let server = server_with_title().await;
        server.put_file("/alice/d/x", "x");
        server.describe("/alice/d/x", "<x> a <urn:X> .");
        server.set(|s| {
            let setting = if reading {
                &mut s.description_status
            } else {
                &mut s.description_write_status
            };
            *setting = Some(status);
        });
        let was = server.described(A);
        let vfs = Mounted::of(&server);
        for (from, to) in [("/a.txt", "/b.txt"), ("/d", "/e")] {
            let renamed = rename(&vfs, from, to).await.map(drop);
            assert_eq!(kind(renamed), Some(expected), "{from} {status}");
        }
        assert_eq!(vfs.names("/").await, ["a.txt", "d"]);
        assert_eq!(server.described(A), was);
        assert!(vfs.saved().is_empty());

        server.set(|s| (s.description_status, s.description_write_status) = (None, None));
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.described(B), title(&server, B, "A"));
    }
}

/// Has the description of `/a.txt` say something about something without a name.
fn describe_with_blank_node(server: &MockServer) {
    server.describe(A, "<a.txt> <urn:by> [ <urn:name> \"Me\" ] .");
}

/// How often the description of `/b.txt` says that.
fn times(server: &MockServer) -> usize {
    server.described(B).matches("\"Me\"").count()
}

#[tokio::test]
async fn a_description_is_looked_at_again_if_somebody_changes_it_or_an_answer_is_lost() {
    for (failure, writes) in [(Failure::Status(412), 2), (Failure::Disconnect, 1)] {
        let server = server_with_title().await;
        describe_with_blank_node(&server);
        let vfs = Mounted::of(&server);
        assert_eq!(vfs.names("/").await, ["a.txt"]);
        // The file, two attempts to create the copy, its description, the copy, and its description.
        server.fail_after(6, failure.clone());
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        assert_eq!(server.count("PUT /alice/b.txt.desc"), writes, "{failure:?}");
        assert_eq!(times(&server), 1, "{failure:?}");
        assert!(vfs.saved().is_empty());
    }
}

/// Nobody waits for the rename by then, so it goes on until it is done.
#[tokio::test]
async fn descriptions_are_copied_in_the_background_as_soon_as_that_is_possible() {
    for reading in [false, true] {
        let server = server_with_title().await;
        describe_with_blank_node(&server);
        server.set(|s| {
            let setting = if reading {
                &mut s.description_status
            } else {
                &mut s.description_write_status
            };
            *setting = Some(500);
        });
        let vfs = Mounted::with(&server, LONG, MOMENT);
        let (from, to) = (path("/a.txt"), path("/b.txt"));
        let renamed = vfs.rename_within(Duration::ZERO, &from, &to, false);
        assert_eq!(renamed.await.unwrap(), to);
        arrives(&server, B, "content").await;
        let attempts = || match reading {
            true => looks(&server, A),
            false => server.count("PUT /alice/b.txt.desc"),
        };
        until(|| attempts() >= 2).await;
        assert!(server.exists(A), "as long as the description is missing");
        server.set(|s| (s.description_status, s.description_write_status) = (None, None));
        until(|| !server.exists(A)).await;
        assert_eq!(times(&server), 1);
        assert!(vfs.saved().is_empty());
    }
}

/// The next attempt must not write it a second time.
#[tokio::test]
async fn a_description_that_was_written_without_an_answer_is_not_written_twice() {
    let server = server_with_title().await;
    describe_with_blank_node(&server);
    let vfs = Mounted::with(&server, LONG, MOMENT);
    assert_eq!(vfs.names("/").await, ["a.txt"]);
    server.set(|s| s.delay = Duration::from_millis(20)); // so that nobody waits any more
    // As above. Then the answer to the `PUT` is lost, and looking again fails for now.
    let mut plan = vec![None; 6];
    plan.extend([Some(Failure::Disconnect), Some(Failure::Status(500))]);
    server.plan(plan);
    let (from, to) = (path("/a.txt"), path("/b.txt"));
    let renamed = vfs.rename_within(Duration::ZERO, &from, &to, false);
    assert_eq!(renamed.await.unwrap(), to);
    until(|| !server.exists(A)).await;
    assert_eq!(server.count("PUT /alice/b.txt.desc"), 1);
    assert_eq!(times(&server), 1);
}
