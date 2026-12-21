//! What has access rules of its own on the server does not lose them without anybody knowing: a copy has none, so
//! that others may be able to read it.

mod common;

use std::time::{Duration, Instant};

use common::{LONG, MOMENT, Mounted, PATIENCE, arrives, kind, path};
use lws_fuse_core::{ErrorKind, Result};
use lws_mock::{AccessRules, Failure, MockServer};
use serde_json::json;

/// What servers that have access rules say about them.
const KINDS: [AccessRules; 2] = [AccessRules::Linked, AccessRules::LinkedIfAny];

/// Renames something, replacing what is there, and returns the path that it has then.
async fn rename(vfs: &Mounted, from: &str, to: &str) -> Result<String> {
    let now = vfs.rename(&path(from), &path(to), true).await?;
    Ok(now.as_str().to_owned())
}

/// A server with access rules, and with a file `/a.txt` that has none of its own.
async fn server_with(access_rules: AccessRules) -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.access_rules = access_rules);
    server.put_file("/alice/a.txt", "content");
    server
}

/// The same, where the file has some.
async fn server_with_private_file(access_rules: AccessRules) -> MockServer {
    let server = server_with(access_rules).await;
    server.add_rules("/alice/a.txt");
    server
}

/// The requests about the resource at `path` itself and about its access rules.
fn requests_about(server: &MockServer, path: &str) -> Vec<String> {
    let mut requests = server.requests();
    requests.retain(|r| {
        let target = r.split_once(' ').unwrap().1;
        target.strip_suffix(".acl").unwrap_or(target) == path
    });
    requests
}

/// Waits until something `is_so`.
async fn until(is_so: impl Fn() -> bool) {
    let started = Instant::now();
    while !is_so() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

// ---------------------------------------------------------------------- what is refused

#[tokio::test]
async fn a_file_with_access_rules_of_its_own_keeps_its_name() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        server.put_file("/alice/there", "there");
        let vfs = Mounted::of(&server);
        for to in ["/b.txt", "/there"] {
            let refused = rename(&vfs, "/a.txt", to).await.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Forbidden, "{refused}");
            let message = refused.to_string();
            let expected = format!(
                "/a.txt has access rules of its own, which would be lost if /a.txt were renamed to {to}"
            );
            assert!(message.starts_with(&expected), "{message}");
            assert!(message.contains("--lose-access-rules"), "{message}");
        }
        assert_eq!(vfs.names("/").await, ["a.txt", "there"]);
        assert_eq!(vfs.shown("/a.txt").await, "content");
        assert_eq!(server.text("/alice/there").as_deref(), Some("there"));
        assert!(server.has_rules("/alice/a.txt"));
        for method in ["PUT", "POST", "DELETE", "PATCH"] {
            assert_eq!(server.count_method(method), 0, "{method}");
        }
        assert_eq!(vfs.copies(), 0);
        assert!(vfs.saved().is_empty());
    }
}

/// It may be large.
#[tokio::test]
async fn a_file_is_not_downloaded_before_its_access_rules_are_known() {
    let server = server_with_private_file(AccessRules::Linked).await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap_err();
    // And the rules themselves, to see whether they can be copied.
    let expected = [
        "HEAD /alice/a.txt",
        "HEAD /alice/a.txt.acl",
        "GET /alice/a.txt.acl",
    ];
    assert_eq!(requests_about(&server, "/alice/a.txt"), expected);
}

/// The rules of a directory hold for what is in it, too, so nothing may be copied then.
#[tokio::test]
async fn a_directory_keeps_its_name_if_anything_in_it_has_access_rules_of_its_own() {
    for access_rules in KINDS {
        for private in ["/alice/d/", "/alice/d/sub/", "/alice/d/x", "/alice/d/sub/y"] {
            let server = server_with(access_rules).await;
            server.put_file("/alice/d/x", "x");
            server.put_file("/alice/d/sub/y", "y");
            server.add_rules(private);
            let vfs = Mounted::of(&server);
            let refused = rename(&vfs, "/d", "/e").await.unwrap_err();
            assert_eq!(refused.kind(), ErrorKind::Forbidden, "{private}: {refused}");
            let named = private.trim_start_matches("/alice").trim_end_matches('/');
            let expected = format!("{named} has access rules of its own");
            assert!(refused.to_string().starts_with(&expected), "{refused}");

            assert_eq!(vfs.names("/").await, ["a.txt", "d"], "{private}");
            assert_eq!(vfs.shown("/d/sub/y").await, "y");
            assert!(server.has_rules(private));
            assert!(!server.exists("/alice/e/"));
            assert_eq!(server.uploads(&private.replace("/d/", "/e/")), 0);
            if access_rules == AccessRules::Linked {
                // Then that is known before anything is copied.
                assert_eq!(server.created(), [""; 0], "{private}");
                assert_eq!(server.count("GET /alice/d/x"), 0);
            }
        }
    }
}

#[tokio::test]
async fn how_much_has_access_rules_of_its_own_is_said() {
    let server = server_with(AccessRules::Linked).await;
    for name in ["x", "y", "z"] {
        server.put_file(&format!("/alice/d/{name}"), name);
    }
    server.add_rules("/alice/d/z");
    server.add_rules("/alice/d/y");
    let vfs = Mounted::of(&server);
    let refused = rename(&vfs, "/d", "/e").await.unwrap_err().to_string();
    let expected = "/d/y and 1 more in /d have access rules of their own, which would be lost";
    assert!(refused.starts_with(expected), "{refused}");
}

/// Otherwise `mv` would go on to copy them itself.
#[tokio::test]
async fn a_directory_with_too_much_in_it_is_refused_for_its_access_rules_first() {
    let server = server_with(AccessRules::Linked).await;
    for i in 0..=1000 {
        server.put_file(&format!("/alice/huge/f{i:04}"), "");
    }
    let vfs = Mounted::of(&server);
    let refused = rename(&vfs, "/huge", "/large").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::CrossesDevices));
    for private in ["/alice/huge/f0999", "/alice/huge/"] {
        server.add_rules(private);
        let refused = rename(&vfs, "/huge", "/large").await.map(drop);
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden), "{private}");
    }
    assert_eq!(server.created(), [""; 0]);
}

#[tokio::test]
async fn an_open_file_that_keeps_its_name_can_be_saved_afterwards() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        let vfs = Mounted::of(&server);
        let file = vfs.open(path("/a.txt"));
        vfs.write(&file, "+").await;
        let refused = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
        vfs.write(&file, "+").await;
        vfs.close(&file).await.unwrap();
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some("content++"));
        assert!(server.has_rules("/alice/a.txt"));
        assert_eq!(vfs.names("/").await, ["a.txt"]);
        assert!(vfs.saved().is_empty());
    }
}

/// Nothing that the server has said before shows them then.
#[tokio::test]
async fn an_open_file_can_get_access_rules_meanwhile() {
    let server = server_with(AccessRules::LinkedIfAny).await;
    let vfs = Mounted::of(&server);
    vfs.size("/a.txt").await; // as systems do before they open a file
    let file = vfs.open(path("/a.txt"));
    vfs.write(&file, "+").await;
    vfs.sync(&file).await.unwrap();
    server.add_rules("/alice/a.txt");
    let refused = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert_eq!(server.count("GET /alice/a.txt"), 1, "there is a local copy");
    vfs.close(&file).await.unwrap();
    assert_eq!(vfs.names("/").await, ["a.txt"]);
}

/// As on Windows, where the rename looks as if it were done before that is known.
#[tokio::test]
async fn what_is_refused_in_the_background_has_its_old_name_again() {
    let server = server_with_private_file(AccessRules::Linked).await;
    let vfs = Mounted::of(&server);
    server.set(|s| s.delay = MOMENT);
    let (from, to) = (path("/a.txt"), path("/b.txt"));
    let renamed = vfs.rename_within(Duration::ZERO, &from, &to, false);
    assert_eq!(renamed.await.unwrap(), to);
    server.set(|s| s.delay = Duration::ZERO);
    until(|| server.count("HEAD /alice/a.txt.acl") == 1).await;
    let started = Instant::now();
    while vfs.names("/").await != ["a.txt"] {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert!(server.has_rules("/alice/a.txt"));
    assert_eq!(server.created(), [""; 0]);
}

// ---------------------------------------------------------------------- what is then copied

/// Copies a file as a program does that is not allowed to rename it.
async fn copy(vfs: &Mounted, from: &str, to: &str) {
    let content = vfs.shown(from).await;
    vfs.save_new(to, &content).await.unwrap();
}

/// It wants to rename the old file to its backup. If that is refused, it copies it, deletes it, and writes a new one.
#[tokio::test]
async fn vim_saves_a_file_without_its_losing_its_access_rules() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/a.txt~").await.unwrap_err();
        copy(&vfs, "/a.txt", "/a.txt~").await;
        let refused = vfs.remove_file(&path("/a.txt")).await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Forbidden, "{refused}");
        let expected =
            "/a.txt is not deleted: it looks as if a program has copied /a.txt to /a.txt~";
        assert!(refused.to_string().starts_with(expected), "{refused}");
        // It does not notice, and the file is still there when it creates the new one.
        vfs.save("/a.txt", "new").await.unwrap();
        vfs.remove_file(&path("/a.txt~")).await.unwrap();
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
        assert!(server.has_rules("/alice/a.txt"));
        assert_eq!(vfs.names("/").await, ["a.txt"]);

        // That was about this one time.
        copy(&vfs, "/a.txt", "/a.txt~").await;
        vfs.remove_file(&path("/a.txt")).await.unwrap();
        assert_eq!(vfs.names("/").await, ["a.txt~"]);
    }
}

#[tokio::test]
async fn a_directory_that_is_copied_instead_is_not_deleted_at_once_either() {
    let server = server_with(AccessRules::Linked).await;
    server.put_file("/alice/d/sub/x", "x");
    server.mkdir("/alice/empty/");
    server.add_rules("/alice/d/");
    server.add_rules("/alice/empty/");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/d", "/e").await.unwrap_err();
    rename(&vfs, "/empty", "/f").await.unwrap_err();
    vfs.create_dir(&path("/e")).await.unwrap();
    vfs.create_dir(&path("/f")).await.unwrap();
    let refused = vfs.remove_file(&path("/d/sub/x")).await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert!(server.exists("/alice/d/sub/x"));
    vfs.remove_file(&path("/d/sub/x")).await.unwrap();
    vfs.remove_dir(&path("/d/sub")).await.unwrap();
    vfs.remove_dir(&path("/d")).await.unwrap();

    let refused = vfs.remove_dir(&path("/empty")).await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert!(server.exists("/alice/empty/"));
    vfs.remove_dir(&path("/empty")).await.unwrap();
    assert_eq!(vfs.names("/").await, ["a.txt", "e", "f"]);
}

#[tokio::test]
async fn what_keeps_its_name_can_be_deleted_if_it_was_not_copied() {
    let server = server_with_private_file(AccessRules::Linked).await;
    server.put_file("/alice/c.txt", "c");
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap_err();
    vfs.save_new("/other.txt", "other").await.unwrap();
    vfs.remove_file(&path("/c.txt")).await.unwrap();
    vfs.remove_file(&path("/a.txt")).await.unwrap();
    assert_eq!(vfs.names("/").await, ["other.txt"]);
}

/// What was refused before does not matter any more.
#[tokio::test]
async fn what_was_renamed_after_all_can_be_deleted_under_its_old_name() {
    let server = server_with_private_file(AccessRules::Linked).await;
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap_err();
    server.remove_rules("/alice/a.txt");
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    vfs.save_new("/a.txt", "another").await.unwrap();
    vfs.remove_file(&path("/a.txt")).await.unwrap();
    assert_eq!(vfs.names("/").await, ["b.txt"]);
}

// ---------------------------------------------------------------------- what is not refused

#[tokio::test]
async fn whoever_wants_to_lose_access_rules_can() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        server.put_file("/alice/d/sub/y", "y");
        server.add_rules("/alice/d/");
        server.add_rules("/alice/d/sub/y");
        let vfs = Mounted::but(&server, |options| options.lose_rules = true);
        assert_eq!(rename(&vfs, "/a.txt", "/b.txt").await.unwrap(), "/b.txt");
        assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
        assert_eq!(vfs.names("/").await, ["b.txt", "e"]);
        assert_eq!(vfs.shown("/b.txt").await, "content");
        assert_eq!(vfs.shown("/e/sub/y").await, "y");
        for now in ["/alice/b.txt", "/alice/e/", "/alice/e/sub/y"] {
            assert!(server.exists(now) && !server.has_rules(now), "{now}");
        }
    }
}

#[tokio::test]
async fn a_file_without_access_rules_of_its_own_costs_two_requests_more_at_most() {
    for (access_rules, more) in [
        (AccessRules::None, 0),
        (AccessRules::LinkedIfAny, 0),
        (AccessRules::Linked, 2),
    ] {
        let server = server_with(access_rules).await;
        server.put_file("/alice/d/x", "x");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        for old in ["/alice/a.txt", "/alice/d/x"] {
            let expected = [
                &[format!("HEAD {old}"), format!("HEAD {old}.acl")][..more],
                &[format!("GET {old}"), format!("DELETE {old}")],
            ];
            let requests = requests_about(&server, old);
            assert_eq!(requests, expected.concat(), "{access_rules:?}");
        }
        // Where those of a directory would be is in the headers of its listing.
        let asked = server.count("HEAD /alice/d/.acl");
        assert_eq!(asked, more / 2, "{access_rules:?}");
        assert_eq!(server.count("HEAD /alice/d/"), 0);
    }
}

/// As many editors save. The rules belong to the file that stays.
#[tokio::test]
async fn a_file_that_is_replaced_keeps_its_access_rules() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        let vfs = Mounted::of(&server);
        vfs.save_new("/a.tmp", "new").await.unwrap();
        rename(&vfs, "/a.tmp", "/a.txt").await.unwrap();
        assert_eq!(server.text("/alice/a.txt").as_deref(), Some("new"));
        assert!(server.has_rules("/alice/a.txt"));
        assert_eq!(vfs.names("/").await, ["a.txt"]);

        server.put_file("/alice/d/x", "x");
        server.mkdir("/alice/e/");
        server.add_rules("/alice/e/");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/d", "/e").await.unwrap();
        assert!(server.has_rules("/alice/e/"));
        assert_eq!(vfs.names("/e").await, ["x"]);
    }
}

#[tokio::test]
async fn what_the_server_moves_keeps_its_access_rules() {
    for access_rules in KINDS {
        let server = server_with_private_file(access_rules).await;
        server.set(|s| s.movable = vec!["DataResource", "Container"]);
        server.put_file("/alice/d/x", "x");
        server.add_rules("/alice/d/");
        server.mkdir("/alice/e/");
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/e/a.txt").await.unwrap();
        rename(&vfs, "/d", "/e/d").await.unwrap();
        assert_eq!(vfs.names("/e").await, ["a.txt", "d"]);
        assert!(server.has_rules("/alice/a.txt"), "the same resource");
        assert!(server.has_rules("/alice/d/"));
        let asked = server.requests().into_iter();
        assert_eq!(asked.filter(|r| r.ends_with(".acl")).count(), 0);

        // It only moves them, though.
        let refused = rename(&vfs, "/e/a.txt", "/e/b.txt").await.map(drop);
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    }
}

/// The server has never heard of it.
#[tokio::test]
async fn nobody_is_asked_about_a_file_that_was_just_created() {
    let server = server_with(AccessRules::Linked).await;
    let vfs = Mounted::with(&server, LONG, LONG);
    let file = vfs.create(path("/new.txt")).await.unwrap();
    rename(&vfs, "/new.txt", "/newer.txt").await.unwrap();
    vfs.write(&file, "new").await;
    vfs.close(&file).await.unwrap();
    arrives(&server, "/alice/newer.txt", "new").await;
    let asked = server.requests().into_iter();
    assert_eq!(asked.filter(|r| r.ends_with(".acl")).count(), 0);
}

/// Anybody can say where the access rules of something else are.
#[tokio::test]
async fn links_about_something_else_say_nothing_about_a_file() {
    let server = server_with(AccessRules::None).await;
    server.put_file("/alice/rules", "");
    let to_rules = json!({ "href": format!("{}rules", server.root()) });
    server.link("/alice/a.txt", "#part", "acl", to_rules);
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(server.count("HEAD /alice/rules"), 0);
}

// ---------------------------------------------------------------------- what cannot be known

/// Most people who may write in somebody else's directory may not see who else does. They could not rename
/// anything, if that were a reason to refuse it.
#[tokio::test]
async fn access_rules_that_the_user_may_not_see_do_not_keep_a_file_from_being_renamed() {
    for status in [401, 403, 405, 501] {
        let server = server_with(AccessRules::Linked).await;
        server.put_file("/alice/d/x", "x");
        server.set(|s| s.rules_status = Some(status));
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
        rename(&vfs, "/d", "/e").await.unwrap();
        assert_eq!(vfs.names("/").await, ["b.txt", "e"], "{status}");
        assert_eq!(server.count("HEAD /alice/a.txt.acl"), 1);
    }
    for status in [404, 410] {
        let server = server_with(AccessRules::Linked).await;
        server.set(|s| s.rules_status = Some(status));
        let vfs = Mounted::of(&server);
        rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    }
}

/// Another server would get the user's credentials.
#[tokio::test]
async fn access_rules_on_another_server_are_not_asked_for() {
    let elsewhere = MockServer::start().await;
    let server = server_with_private_file(AccessRules::Linked).await;
    server.set(|s| s.rules_origin = Some(elsewhere.origin()));
    let vfs = Mounted::of(&server);
    rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
    assert_eq!(elsewhere.requests(), [""; 0]);
}

#[tokio::test]
async fn what_may_have_access_rules_stays_where_it_is_if_that_cannot_be_found_out_now() {
    for access_rules in KINDS {
        for (status, expected) in [
            (500, ErrorKind::Io),
            (408, ErrorKind::Io),
            (429, ErrorKind::Busy),
        ] {
            let server = server_with_private_file(access_rules).await;
            server.put_file("/alice/d/x", "x");
            server.add_rules("/alice/d/x");
            server.set(|s| s.rules_status = Some(status));
            // Even then, as it is not known whether there are any.
            let vfs = Mounted::but(&server, |options| options.lose_rules = true);
            for (from, to) in [("/a.txt", "/b.txt"), ("/d", "/e")] {
                let refused = rename(&vfs, from, to).await.map(drop);
                assert_eq!(kind(refused), Some(expected), "{from} {status}");
            }
            assert_eq!(vfs.names("/").await, ["a.txt", "d"]);
            server.set(|s| s.rules_status = None);
            rename(&vfs, "/a.txt", "/b.txt").await.unwrap();
            rename(&vfs, "/d", "/e").await.unwrap();
            assert_eq!(vfs.names("/").await, ["b.txt", "e"]);
        }
    }
}

#[tokio::test]
async fn a_file_that_goes_while_its_access_rules_are_looked_for_is_left_out() {
    let server = server_with(AccessRules::Linked).await;
    server.put_file("/alice/d/x", "x");
    server.put_file("/alice/d/y", "y");
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.names("/d").await, ["x", "y"]);
    // The listing that the rename begins with still has it, and then it is gone.
    let listed = server.requests().len();
    let shared = vfs.vfs.clone();
    server.set(|s| s.delay = MOMENT);
    let renaming =
        tokio::spawn(async move { shared.rename(&path("/d"), &path("/e"), false).await });
    until(|| server.requests().len() > listed).await;
    server.remove("/alice/d/x");
    server.set(|s| s.delay = Duration::ZERO);
    assert_eq!(renaming.await.unwrap().unwrap(), path("/e"));
    assert_eq!(vfs.names("/e").await, ["y"]);
}

#[tokio::test]
async fn looking_for_access_rules_is_tried_again_without_a_connection() {
    let server = server_with_private_file(AccessRules::Linked).await;
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.names("/").await, ["a.txt"]);
    // The file itself is found, but then the connection is lost.
    server.fail_after(1, Failure::Disconnect);
    let refused = rename(&vfs, "/a.txt", "/b.txt").await.map(drop);
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert_eq!(server.count("HEAD /alice/a.txt.acl"), 2);
}

/// Nobody waits for the rename by then, so it goes on once that is possible.
#[tokio::test]
async fn access_rules_are_looked_for_again_in_the_background() {
    for of_file in [true, false] {
        let server = server_with(AccessRules::Linked).await;
        let vfs = Mounted::with(&server, LONG, MOMENT);
        assert_eq!(vfs.names("/").await, ["a.txt"]);
        server.set(|s| s.delay = MOMENT);
        // First the file itself is asked where its rules are.
        server.fail_after(usize::from(!of_file), Failure::Status(500));
        let (from, to) = (path("/a.txt"), path("/b.txt"));
        let renamed = vfs.rename_within(Duration::ZERO, &from, &to, false);
        assert_eq!(renamed.await.unwrap(), to);
        arrives(&server, "/alice/b.txt", "content").await;
        until(|| !server.exists("/alice/a.txt")).await;
        let looks = server.count("HEAD /alice/a.txt") + server.count("HEAD /alice/a.txt.acl");
        assert_eq!(looks, 3, "one of them twice");
    }
}

// ---------------------------------------------------------------------- what is copied with its rules

/// Rules of Web Access Control, as a server can have them for the resource that is `named` so, in Turtle with IRIs that
/// are relative to where the rules are.
fn rules_of(named: &str) -> String {
    format!(
        "@prefix acl: <http://www.w3.org/ns/auth/acl#>.\n\
         <#owner> a acl:Authorization; acl:agent <https://alice.example/#me>;\n  \
         acl:accessTo <{named}>; acl:mode acl:Read, acl:Write, acl:Control.\n\
         <#group> a acl:Authorization; acl:agentGroup <https://alice.example/friends#them>;\n  \
         acl:accessTo <{named}>; acl:mode acl:Read.\n"
    )
}

/// The same with a rule for what is in a directory, too.
fn rules_of_directory() -> String {
    rules_of("./")
        + "<#inside> a <http://www.w3.org/ns/auth/acl#Authorization>; \
                      <http://www.w3.org/ns/auth/acl#default> <./>.\n"
}

/// What rules say, as N-Triples in the order of the alphabet, so that they can be compared.
fn said(server: &MockServer, path: &str) -> Vec<String> {
    let rules = server.rules(path).expect("access rules");
    let base = format!("{}{path}.acl", server.origin());
    let parser = oxttl::TurtleParser::new().with_base_iri(base).unwrap();
    let mut lines: Vec<_> = parser
        .for_slice(rules.as_bytes())
        .map(|triple| triple.unwrap().to_string())
        .collect();
    lines.sort();
    lines
}

/// What the rules of the original said, about the copy at `now` instead.
fn moved(before: &[String], server: &MockServer, was: &str, now: &str) -> Vec<String> {
    let origin = server.origin();
    let (was, now) = (format!("{origin}{was}"), format!("{origin}{now}"));
    let mut after: Vec<_> = before.iter().map(|line| line.replace(&was, &now)).collect();
    after.sort();
    after
}

/// A server with access control, where `/d/a.txt` has rules of its own.
async fn server_with_rules(access_rules: AccessRules) -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.access_rules = access_rules);
    server.put_file("/alice/d/a.txt", "secret");
    server.set_rules("/alice/d/a.txt", &rules_of("a.txt"));
    server
}

#[tokio::test]
async fn a_file_gets_its_access_rules_before_anything_is_in_it() {
    let server = server_with_rules(AccessRules::Linked).await;
    let before = said(&server, "/alice/d/a.txt");
    let vfs = Mounted::of(&server);
    assert_eq!(
        rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap(),
        "/d/b.txt"
    );
    assert_eq!(server.text("/alice/d/b.txt").as_deref(), Some("secret"));
    assert_eq!(server.text("/alice/d/a.txt"), None);
    let expected = moved(&before, &server, "/alice/d/a.txt", "/alice/d/b.txt");
    assert_eq!(said(&server, "/alice/d/b.txt"), expected);
    assert_eq!(server.rules_written(), [("/alice/d/b.txt".to_owned(), 0)]);
    assert_eq!(vfs.shown("/d/b.txt").await, "secret");
}

#[tokio::test]
async fn a_directory_and_what_is_in_it_get_their_access_rules_before_anything_is_in_them() {
    let server = server_with_rules(AccessRules::Linked).await;
    server.set_rules("/alice/d/", &rules_of_directory());
    server.put_file("/alice/d/sub/c.txt", "c");
    server.set_rules("/alice/d/sub/", &rules_of_directory());
    server.put_file("/alice/d/open.txt", "for all");
    let rules = |path| said(&server, path);
    let (d, sub, a) = (
        rules("/alice/d/"),
        rules("/alice/d/sub/"),
        rules("/alice/d/a.txt"),
    );
    let vfs = Mounted::of(&server);
    assert_eq!(rename(&vfs, "/d", "/e").await.unwrap(), "/e");
    assert_eq!(vfs.names("/e").await, ["a.txt", "open.txt", "sub"]);
    assert_eq!(
        rules("/alice/e/"),
        moved(&d, &server, "/alice/d/", "/alice/e/")
    );
    let sub_after = moved(&sub, &server, "/alice/d/sub/", "/alice/e/sub/");
    assert_eq!(rules("/alice/e/sub/"), sub_after);
    let a_after = moved(&a, &server, "/alice/d/a.txt", "/alice/e/a.txt");
    assert_eq!(rules("/alice/e/a.txt"), a_after);
    assert_eq!(server.rules("/alice/e/open.txt"), None);
    let mut written = server.rules_written();
    written.sort();
    let expected = [
        ("/alice/e/", 0),
        ("/alice/e/a.txt", 0),
        ("/alice/e/sub/", 0),
    ];
    assert_eq!(
        written,
        expected.map(|(path, size)| (path.to_owned(), size))
    );
    // The rules of each directory were there before anything was created in it.
    let requests = server.requests();
    let at = |request: &str| {
        requests
            .iter()
            .position(|r| r.starts_with(request))
            .unwrap()
    };
    assert!(at("PUT /alice/e/.acl") < at("POST /alice/e/"));
    assert!(at("PUT /alice/e/sub/.acl") < at("POST /alice/e/sub/"));
    assert_eq!(server.text("/alice/e/sub/c.txt").as_deref(), Some("c"));
}

#[tokio::test]
async fn a_file_that_replaces_another_gives_it_its_access_rules_first() {
    let server = server_with_rules(AccessRules::Linked).await;
    server.put_file("/alice/d/b.txt", "old");
    let before = said(&server, "/alice/d/a.txt");
    let vfs = Mounted::of(&server);
    assert_eq!(
        rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap(),
        "/d/b.txt"
    );
    assert_eq!(server.text("/alice/d/b.txt").as_deref(), Some("secret"));
    let expected = moved(&before, &server, "/alice/d/a.txt", "/alice/d/b.txt");
    assert_eq!(said(&server, "/alice/d/b.txt"), expected);
    assert_eq!(server.rules_written(), [("/alice/d/b.txt".to_owned(), 3)]);
}

/// A server can want to be told which version of the rules is replaced, as `lws-server` does.
#[tokio::test]
async fn a_file_that_replaces_one_with_rules_of_its_own_gives_it_its_own() {
    let server = server_with_rules(AccessRules::Linked).await;
    server.set(|s| s.versions_required = true);
    server.put_file("/alice/d/b.txt", "old");
    server.set_rules("/alice/d/b.txt", &rules_of("nothing.txt"));
    let before = said(&server, "/alice/d/a.txt");
    let vfs = Mounted::of(&server);
    assert_eq!(
        rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap(),
        "/d/b.txt"
    );
    assert_eq!(server.text("/alice/d/b.txt").as_deref(), Some("secret"));
    let expected = moved(&before, &server, "/alice/d/a.txt", "/alice/d/b.txt");
    assert_eq!(said(&server, "/alice/d/b.txt"), expected);
}

/// Then nobody can tell what the rules are to say, so they are not copied.
#[tokio::test]
async fn rules_that_are_not_those_of_web_access_control_are_not_copied() {
    let policies = "@prefix acp: <http://www.w3.org/ns/solid/acp#>.\n\
                    <#policy> a acp:Policy; acp:allow <http://www.w3.org/ns/auth/acl#Read>.\n";
    let both = rules_of("a.txt") + policies;
    for (rules, why) in [
        (policies, "are not those of Web Access Control"),
        (both.as_str(), "are not those of Web Access Control"),
        ("<a> <b", "cannot be read"),
    ] {
        let server = server_with_rules(AccessRules::Linked).await;
        server.set_rules("/alice/d/a.txt", rules);
        let vfs = Mounted::of(&server);
        let refused = rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Forbidden);
        let message = refused.to_string();
        assert!(message.contains("--lose-access-rules"), "{message}");
        assert!(message.contains(why), "{message}");
        assert_eq!(vfs.names("/d").await, ["a.txt"]);
        assert!(server.rules_written().is_empty());
    }
}

#[tokio::test]
async fn a_file_whose_rules_the_server_does_not_take_keeps_its_name() {
    for (forgets, status) in [(false, Some(403)), (false, Some(405)), (true, None)] {
        let server = server_with_rules(AccessRules::Linked).await;
        server.set(|s| (s.forgets_rules, s.rules_write_status) = (forgets, status));
        let vfs = Mounted::of(&server);
        let refused = rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::Forbidden, "{status:?}");
        let message = refused.to_string();
        assert!(message.contains("cannot be given to its copy"), "{message}");
        assert_eq!(vfs.names("/d").await, ["a.txt"], "{status:?}");
        assert_eq!(server.text("/alice/d/a.txt").as_deref(), Some("secret"));
        assert!(server.has_rules("/alice/d/a.txt"));
        // Nothing of it is elsewhere: only what was empty was there for a moment.
        let created = server.created();
        let copy = created
            .iter()
            .find(|c| c.starts_with("/alice/d/b"))
            .unwrap();
        assert_eq!(server.text(copy), None, "{status:?}");
        assert_eq!(server.uploads(copy), 1, "{status:?}");
    }
}

#[tokio::test]
async fn whoever_wants_to_lose_access_rules_that_cannot_be_given_can() {
    let server = server_with_rules(AccessRules::Linked).await;
    server.set(|s| s.rules_write_status = Some(403));
    let vfs = Mounted::but(&server, |options| options.lose_rules = true);
    assert_eq!(
        rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap(),
        "/d/b.txt"
    );
    assert_eq!(server.text("/alice/d/b.txt").as_deref(), Some("secret"));
    assert_eq!(server.text("/alice/d/a.txt"), None);
}

/// Where a server only links to rules that are there, nobody can tell where those of a copy would be.
#[tokio::test]
async fn rules_are_only_copied_where_the_copy_shows_where_they_go() {
    let server = server_with_rules(AccessRules::LinkedIfAny).await;
    let vfs = Mounted::of(&server);
    let refused = rename(&vfs, "/d/a.txt", "/d/b.txt").await.unwrap_err();
    assert_eq!(refused.kind(), ErrorKind::Forbidden);
    assert!(
        refused
            .to_string()
            .contains("no place for the access rules"),
        "{refused}"
    );
    assert_eq!(vfs.names("/d").await, ["a.txt"]);
}
