//! The names that a server does not take, against the mock LWS server.

mod common;

use std::time::{Duration, Instant};

use common::{LONG, MOMENT, Mounted, PATIENCE, path};
use lws_client::Url;
use lws_fuse_core::ErrorKind;
use lws_fuse_core::storage::{Expected, Options, Storage};
use lws_mock::{Descriptions, Failure, MockServer};
use serde_json::{Value, json};

const NAMES: &str = "application/x.lws-fuse.names+json";
const RELATION: &str = "urn:lws-fuse:names";
/// Where the mock puts the document with the names in the root container.
const DOCUMENT: &str = "/alice/lws-fuse-names.json-srv";

/// A server that gives what is created another name than asked for, as many do.
async fn renaming_server() -> MockServer {
    let server = MockServer::start().await;
    server.set(|s| s.rename_on_create = true);
    server
}

/// The kinds of servers, by what they do with links: as the drafts since 14 December 2026, as those before, where
/// they are only in the linksets, and as one that keeps nothing but the targets of the links about the resource
/// itself, and whose URLs do not mirror the hierarchy.
async fn servers() -> [(&'static str, MockServer); 3] {
    let earlier = renaming_server().await;
    earlier.set(|s| (s.links_apart, s.descriptions) = (true, Descriptions::None));
    let simple = renaming_server().await;
    simple.set(|s| {
        (s.links_apart, s.descriptions) = (true, Descriptions::None);
        (s.simple_links, s.flat_ids) = (true, true);
    });
    [
        ("current", renaming_server().await),
        ("earlier", earlier),
        ("simple", simple),
    ]
}

/// What the document at `url` says, from what the server calls something to the name that it was to have.
fn noted(server: &MockServer, url: &str) -> Vec<(String, String)> {
    let Some(text) = server.text(url) else {
        return Vec::new();
    };
    let document: Value = serde_json::from_str(&text).unwrap();
    let names = document["names"].as_object().unwrap().iter();
    let names = names.map(|(place, name)| (place.clone(), name.as_str().unwrap().to_owned()));
    names.collect()
}

fn pairs(pairs: &[(&str, &str)]) -> Vec<(String, String)> {
    let pairs = pairs.iter();
    pairs
        .map(|(a, b)| ((*a).to_owned(), (*b).to_owned()))
        .collect()
}

/// Waits until the document at `url` says this.
async fn noted_soon(server: &MockServer, url: &str, expected: &[(&str, &str)]) {
    let started = Instant::now();
    while noted(server, url) != pairs(expected) {
        assert!(started.elapsed() < PATIENCE, "{:?}", noted(server, url));
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// The relations of the links of the root container, as clients have made them.
fn root_links(server: &MockServer) -> Vec<String> {
    let links = server.links("/alice/").into_iter();
    links
        .map(|l| l.split(' ').next().unwrap().to_owned())
        .collect()
}

fn storage_of(server: &MockServer, listing_ttl: Duration) -> Storage {
    let options = Options {
        backoff: Duration::from_millis(10),
        listing_ttl,
        ..Options::default()
    };
    Storage::at(Url::parse(&server.root()).unwrap(), None, options).unwrap()
}

async fn listed(storage: &Storage, directory: &str) -> Vec<String> {
    let listing = storage.list(&path(directory)).await.unwrap();
    listing.members().map(|m| m.name.clone()).collect()
}

/// Uploads a new file with this content.
async fn upload(storage: &Storage, p: &str, content: &str) -> String {
    let local = tempfile::NamedTempFile::new().unwrap();
    std::fs::write(local.path(), content).unwrap();
    let p = path(p);
    let stored = storage.upload(&p, local.path(), "text/plain", &Expected::Nothing);
    stored.await.unwrap().path.as_str().to_owned()
}

// ---------------------------------------------------------------------- lasting

/// Once nothing is written to them any more, they are not noted on the server until the storage is unmounted.
#[tokio::test]
async fn names_that_the_server_did_not_take_are_there_after_the_next_mount() {
    for (kind, server) in servers().await {
        let vfs = Mounted::but(&server, |o| o.empty_delay = LONG);
        let git = vfs.create_dir(&path("/.git")).await.unwrap();
        assert_eq!(git, path("/.git"), "{kind}");
        vfs.save_new("/.git/HEAD", "ref").await.unwrap();
        vfs.save_new("/My notes.txt", "notes").await.unwrap();
        vfs.create_dir(&path("/a b")).await.unwrap();
        vfs.save_new("/a b/c d.txt", "c").await.unwrap();
        let shown = [".git", "My notes.txt", "a b"];
        assert_eq!(vfs.names("/").await, shown, "{kind}");
        assert_eq!(server.created().len(), 5, "nothing noted yet, {kind}");
        vfs.shut_down().await;

        // The one in the root. Each directory has one, as each file has another name.
        let created = server.created();
        let documents = created
            .iter()
            .filter(|url| url.contains("lws-fuse-names.json"));
        let mut documents =
            documents.filter(|d| noted(&server, d).iter().any(|(_, n)| n == ".git"));
        let document = documents
            .next()
            .unwrap_or_else(|| panic!("{kind}: {created:?}"));
        assert_eq!(
            server.media_type(document).as_deref(),
            Some(NAMES),
            "{kind}"
        );
        assert_eq!(root_links(&server), [RELATION], "{kind}");
        let mut noted = noted(&server, document);
        noted.sort_by(|a, b| a.1.cmp(&b.1));
        let names: Vec<_> = noted.iter().map(|(_, name)| name.as_str()).collect();
        assert_eq!(names, shown, "{kind}");
        if kind == "current" {
            let expected = [
                (".git-srv/", ".git"),
                ("My%20notes.txt-srv", "My notes.txt"),
                ("a%20b-srv/", "a b"),
            ];
            assert_eq!(noted, pairs(&expected));
        }

        let rewritten = server.count(&format!("PUT {document}"));
        assert_eq!(rewritten, usize::from(kind == "simple"), "{kind}");

        let writes = changes(&server);
        let again = Mounted::of(&server);
        assert_eq!(again.names("/").await, shown, "{kind}");
        assert_eq!(again.names("/a b").await, ["c d.txt"], "{kind}");
        assert_eq!(again.shown("/.git/HEAD").await, "ref", "{kind}");
        assert_eq!(again.shown("/My notes.txt").await, "notes", "{kind}");
        again.shut_down().await;
        assert_eq!(changes(&server), writes, "{kind}");
    }
}

/// How many requests have changed something.
fn changes(server: &MockServer) -> usize {
    let counts = ["POST", "PUT", "PATCH", "DELETE"].map(|m| server.count_method(m));
    counts.iter().sum()
}

#[tokio::test]
async fn a_directory_without_such_names_costs_nothing_more() {
    for (kind, server) in servers().await {
        server.set(|s| s.rename_on_create = false);
        server.put_file("/alice/a.txt", "a");
        server.put_file("/alice/b.json", "{}");
        let storage = storage_of(&server, Duration::ZERO);
        assert_eq!(listed(&storage, "/").await, ["a.txt", "b.json"], "{kind}");
        assert_eq!(server.requests(), ["GET /alice/"], "{kind}");
    }
}

#[tokio::test]
async fn a_directory_with_such_names_costs_a_request_more_or_two_where_links_are_apart() {
    for (kind, server) in servers().await {
        let vfs = Mounted::of(&server);
        vfs.save_new("/a b", "x").await.unwrap();
        vfs.shut_down().await;
        let storage = storage_of(&server, Duration::ZERO);
        let before = server.requests().len();
        assert_eq!(listed(&storage, "/").await, ["a b"], "{kind}");
        let requests = server.requests().split_off(before);
        let more = if kind == "current" { 1 } else { 2 };
        assert_eq!(requests.len(), 1 + more, "{kind}: {requests:?}");
    }
}

/// Some may only add files to a directory. They must not be able to make the files of others look like
/// something else.
#[tokio::test]
async fn names_count_only_if_the_directory_leads_to_them() {
    let names = json!({"names": {"x.txt-srv": "x.txt", "y.txt": "z.txt"}}).to_string();
    for links_apart in [false, true] {
        let server = MockServer::start().await;
        let descriptions = if links_apart {
            Descriptions::None
        } else {
            Descriptions::OfEverything
        };
        server.set(|s| (s.links_apart, s.descriptions) = (links_apart, descriptions));
        server.put_file("/alice/x.txt-srv", "x");
        server.put_file("/alice/y.txt", "y");
        server.add_file("/alice/names", "/alice/", names.clone(), NAMES);
        let storage = storage_of(&server, Duration::ZERO);
        let all = ["names", "x.txt-srv", "y.txt"];
        assert_eq!(listed(&storage, "/").await, all, "{links_apart}");
        // Where all links are in the headers, those say that there is none to it.
        let asked = if links_apart { 2 } else { 1 };
        assert_eq!(server.requests().len(), asked, "{links_apart}");

        // A link to something that is not in the directory.
        server.put_file("/alice/d/names", names.clone());
        let elsewhere = json!({"href": "/alice/d/names"});
        server.link("/alice/", "", RELATION, elsewhere);
        assert_eq!(
            listed(&storage, "/").await,
            ["d", "names", "x.txt-srv", "y.txt"]
        );

        server.link("/alice/", "", RELATION, json!({"href": "/alice/names"}));
        let all = ["d", "x.txt", "z.txt"];
        assert_eq!(listed(&storage, "/").await, all, "{links_apart}");
    }
}

// ---------------------------------------------------------------------- changing them

#[tokio::test]
async fn a_name_that_is_only_used_for_a_moment_is_never_noted() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/.notes.txt.swp", "x").await.unwrap();
    vfs.remove_file(&path("/.notes.txt.swp")).await.unwrap();
    let directory = vfs.create_dir(&path("/a b")).await.unwrap();
    vfs.remove_dir(&directory).await.unwrap();
    tokio::time::sleep(MOMENT * 3).await;
    vfs.shut_down().await;
    assert_eq!(server.created().len(), 2);
    assert_eq!(server.count_method("PATCH"), 0);

    // Nor is the document written again for it.
    let server = renaming_server().await;
    let vfs = Mounted::with(&server, Duration::from_secs(1), LONG);
    vfs.save_new("/a b", "a").await.unwrap();
    noted_soon(&server, DOCUMENT, &[("a%20b-srv", "a b")]).await;
    vfs.save_new("/.c d.swp", "x").await.unwrap();
    vfs.remove_file(&path("/.c d.swp")).await.unwrap();
    vfs.shut_down().await;
    assert_eq!(server.count(&format!("PUT {DOCUMENT}")), 0);
    assert_eq!(noted(&server, DOCUMENT), pairs(&[("a%20b-srv", "a b")]));
}

/// Nobody can say then which version of the document is replaced.
#[tokio::test]
async fn names_are_merged_without_strong_etags() {
    let server = renaming_server().await;
    server.set(|s| s.weak_etags = true);
    let (one, two) = (Mounted::of(&server), Mounted::of(&server));
    one.save_new("/a b", "a").await.unwrap();
    noted_soon(&server, DOCUMENT, &[("a%20b-srv", "a b")]).await;
    two.save_new("/c d", "c").await.unwrap();
    let both = [("a%20b-srv", "a b"), ("c%20d-srv", "c d")];
    noted_soon(&server, DOCUMENT, &both).await;
    one.save_new("/e f", "e").await.unwrap();
    let all = [both[0], both[1], ("e%20f-srv", "e f")];
    noted_soon(&server, DOCUMENT, &all).await;
}

#[tokio::test]
async fn the_document_goes_once_the_last_name_has_gone() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/a b", "a").await.unwrap();
    vfs.save_new("/c d", "c").await.unwrap();
    vfs.save_new("/ef", "e").await.unwrap();
    let both = [("a%20b-srv", "a b"), ("c%20d-srv", "c d"), ("ef-srv", "ef")];
    noted_soon(&server, DOCUMENT, &both).await;
    vfs.remove_file(&path("/a b")).await.unwrap();
    noted_soon(&server, DOCUMENT, &both[1..]).await;
    vfs.remove_file(&path("/c d")).await.unwrap();
    vfs.remove_file(&path("/ef")).await.unwrap();
    let started = Instant::now();
    while server.exists(DOCUMENT) || !root_links(&server).is_empty() {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    assert_eq!(vfs.names("/").await, [""; 0]);
}

/// Something in it may still be in the document, or the document may be about to be written.
#[tokio::test]
async fn a_directory_that_only_has_names_left_can_be_deleted() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.create_dir(&path("/d")).await.unwrap();
    vfs.save_new("/d/a b", "a").await.unwrap();
    noted_soon(
        &server,
        "/alice/d-srv/lws-fuse-names.json-srv",
        &[("a%20b-srv", "a b")],
    )
    .await;
    vfs.remove_file(&path("/d/a b")).await.unwrap();
    vfs.remove_dir(&path("/d")).await.unwrap();
    assert!(!server.exists("/alice/d-srv/"));

    // Whether its names have been noted by then or not.
    vfs.create_dir(&path("/e")).await.unwrap();
    vfs.save_new("/e/a b", "a").await.unwrap();
    vfs.remove_file(&path("/e/a b")).await.unwrap();
    vfs.remove_dir(&path("/e")).await.unwrap();
    tokio::time::sleep(MOMENT * 3).await;
    vfs.shut_down().await;
    assert_eq!(vfs.names("/").await, [""; 0]);
    assert!(!server.exists("/alice/e-srv/"));
}

/// The server would refuse it, but if it did not, what has a name of the server in there could not be found.
#[tokio::test]
async fn the_names_in_a_directory_go_only_with_the_last_of_it() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.create_dir(&path("/d")).await.unwrap();
    vfs.save_new("/d/a b", "a").await.unwrap();
    let document = "/alice/d-srv/lws-fuse-names.json-srv";
    noted_soon(&server, document, &[("a%20b-srv", "a b")]).await;
    noted_soon(&server, DOCUMENT, &[("d-srv/", "d")]).await; // or another program could not find it
    let storage = storage_of(&server, Duration::ZERO);
    let refused = storage.delete(&path("/d"), true).await;
    assert_eq!(refused.unwrap_err().kind(), ErrorKind::NotEmpty);
    assert!(server.exists(document));
    assert_eq!(listed(&storage, "/d").await, ["a b"]);
}

/// It is not shown all the same, or it would be overwritten as a file.
#[tokio::test]
async fn names_that_cannot_be_read_are_not_known_for_now() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/a b", "a").await.unwrap();
    vfs.shut_down().await;
    let storage = storage_of(&server, Duration::ZERO);
    server.fail_after(1, Failure::Status(403));
    assert_eq!(listed(&storage, "/").await, ["a b-srv"]);
    server.fail_after(1, Failure::Status(500));
    let listing = storage.list(&path("/")).await;
    assert_eq!(listing.unwrap_err().kind(), ErrorKind::Io);
    assert_eq!(listed(&storage, "/").await, ["a b"]);
}

#[tokio::test]
async fn a_file_given_the_name_that_the_server_gave_it_is_not_copied() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/a b", "a").await.unwrap();
    vfs.create_dir(&path("/c d")).await.unwrap();
    vfs.save_new("/c d/e", "e").await.unwrap();
    let file = vfs.open(path("/c d/e"));
    let before = server.requests().len();
    for (from, to) in [("/a b", "/a b-srv"), ("/c d", "/c d-srv")] {
        let now = vfs.rename(&path(from), &path(to), false).await.unwrap();
        assert_eq!(now, path(to));
    }
    let requests = server.requests().split_off(before);
    let changes = requests
        .iter()
        .filter(|r| !r.starts_with("GET ") && !r.starts_with("HEAD "));
    assert_eq!(changes.count(), 0, "{requests:?}");
    assert_eq!(vfs.names("/").await, ["a b-srv", "c d-srv"]);

    // In another directory that is not so.
    vfs.save_new("/f g", "f").await.unwrap();
    let now = vfs
        .rename(&path("/f g"), &path("/c d-srv/f g-srv"), false)
        .await;
    assert_eq!(now.unwrap(), path("/c d-srv/f g-srv"));
    assert!(server.exists("/alice/c%20d-srv/f%20g-srv-srv"), "copied");
    vfs.remove_file(&path("/c d-srv/f g-srv")).await.unwrap();
    assert_eq!(vfs.path_of(&file), path("/c d-srv/e"));
    assert_eq!(vfs.text(&file).await, "e");
    vfs.close(&file).await.unwrap();
    vfs.shut_down().await;
    assert!(!server.exists(DOCUMENT));
    let again = Mounted::of(&server);
    assert_eq!(again.names("/").await, ["a b-srv", "c d-srv"]);
}

/// Its URL changes, and with it those of everything in it.
#[tokio::test]
async fn names_go_with_a_directory_that_the_server_moves() {
    let server = renaming_server().await;
    server.set(|s| (s.movable, s.new_ids_on_move) = (vec!["DataResource", "Container"], true));
    let vfs = Mounted::but(&server, |o| o.empty_delay = LONG);
    vfs.create_dir(&path("/a b")).await.unwrap();
    vfs.save_new("/a b/c d", "c").await.unwrap();
    vfs.create_dir(&path("/e")).await.unwrap();
    let file = vfs.open(path("/a b/c d"));
    let now = vfs.rename(&path("/a b"), &path("/e/a b"), false).await;
    assert_eq!(now.unwrap(), path("/e/a b"));
    assert!(
        server.exists("/alice/e-srv/a%20b-srv/"),
        "moved, not copied"
    );
    assert_eq!(vfs.names("/e/a b").await, ["c d"]);
    assert_eq!(vfs.text(&file).await, "c");
    vfs.close(&file).await.unwrap();
    vfs.shut_down().await;
    let again = Mounted::of(&server);
    assert_eq!(again.names("/").await, ["e"]);
    assert_eq!(again.shown("/e/a b/c d").await, "c");
}

/// It keeps its URL there, and the old directory has nothing more to say about it.
#[tokio::test]
async fn names_go_with_a_file_that_the_server_moves() {
    let server = renaming_server().await;
    server.set(|s| s.movable = vec!["DataResource", "Container"]);
    let vfs = Mounted::of(&server);
    vfs.create_dir(&path("/e")).await.unwrap();
    vfs.save_new("/a b", "a").await.unwrap();
    noted_soon(&server, DOCUMENT, &[("a%20b-srv", "a b"), ("e-srv/", "e")]).await;
    let now = vfs.rename(&path("/a b"), &path("/e/a b"), false).await;
    assert_eq!(now.unwrap(), path("/e/a b"));
    vfs.shut_down().await;
    assert!(server.exists("/alice/a%20b-srv"), "moved, not copied");
    assert_eq!(noted(&server, DOCUMENT), pairs(&[("e-srv/", "e")]));
    let inside = noted(&server, "/alice/e-srv/lws-fuse-names.json-srv");
    assert_eq!(inside, pairs(&[("../a%20b-srv", "a b")]));
    assert_eq!(Mounted::of(&server).names("/e").await, ["a b"]);
}

/// The copy has a document of its own. The link to the other one is not copied with the links that clients have
/// made.
#[tokio::test]
async fn names_go_with_a_directory_that_is_copied() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.create_dir(&path("/d")).await.unwrap();
    vfs.save_new("/d/a b", "a").await.unwrap();
    vfs.shut_down().await;
    assert_eq!(server.links("/alice/d-srv/").len(), 1);
    let vfs = Mounted::but(&server, |o| o.empty_delay = LONG);
    let now = vfs.rename(&path("/d"), &path("/e"), false).await;
    assert_eq!(now.unwrap(), path("/e"));
    vfs.shut_down().await;
    assert_eq!(
        server.count("PATCH /alice/e-srv/.meta"),
        1,
        "only for the names"
    );
    let again = Mounted::of(&server);
    assert_eq!(again.names("/").await, ["e"]);
    assert_eq!(again.names("/e").await, ["a b"]);
}

/// It may be one that this user may not see in the listing. Then it is left alone, and the names hold for as long as
/// the storage is mounted.
#[tokio::test]
async fn a_document_that_the_listing_does_not_show_is_left_alone() {
    let server = renaming_server().await;
    server.put_file("/alice/d/names", "{}");
    server.link("/alice/", "", RELATION, json!({"href": "/alice/d/names"}));
    let vfs = Mounted::of(&server);
    vfs.save_new("/a b", "a").await.unwrap();
    assert_eq!(vfs.names("/").await, ["a b", "d"]);
    vfs.shut_down().await;
    let links = server.links("/alice/");
    assert!(
        links.len() == 1 && links[0].contains("/alice/d/names"),
        "{links:?}"
    );
    assert_eq!(server.created(), ["/alice/a%20b-srv"]);
    assert_eq!(Mounted::of(&server).names("/").await, ["a b-srv", "d"]);
}

// ---------------------------------------------------------------------- others

#[tokio::test]
async fn two_computers_keep_each_others_names() {
    let server = renaming_server().await;
    let (one, two) = (Mounted::of(&server), Mounted::of(&server));
    let (a, b) = tokio::join!(one.save_new("/a b", "one"), two.save_new("/c d", "two"));
    a.unwrap();
    b.unwrap();
    one.shut_down().await;
    two.shut_down().await;
    let expected = [("a%20b-srv", "a b"), ("c%20d-srv", "c d")];
    assert_eq!(noted(&server, DOCUMENT), pairs(&expected));
    assert_eq!(Mounted::of(&server).names("/").await, ["a b", "c d"]);
}

/// Both have created something with the same name at the same time, and the server has given them different ones.
/// The one that has noted it first has it.
#[tokio::test]
async fn a_name_that_two_computers_have_given_is_that_of_the_first_who_noted_it() {
    let server = renaming_server().await;
    let (one, two) = (Mounted::of(&server), Mounted::of(&server));
    one.names("/").await;
    two.names("/").await;
    one.save_new("/a b", "one").await.unwrap();
    two.save_new("/a b", "two").await.unwrap();
    assert_eq!(two.shown("/a b").await, "two");
    one.shut_down().await;
    two.shut_down().await;
    let created = server.created();
    let second = created[1].strip_prefix("/alice/").unwrap();
    assert_eq!(noted(&server, DOCUMENT), pairs(&[("a%20b-srv", "a b")]));
    let again = Mounted::of(&server);
    let second = second.replace("%20", " ");
    assert_eq!(again.names("/").await, ["a b", second.as_str()]);
    assert_eq!(again.shown("/a b").await, "one");
    // As it says, too, once it has forgotten what it read a moment ago.
    let started = Instant::now();
    while two.shown("/a b").await != "one" {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(MOMENT).await;
    }
}

#[tokio::test]
async fn a_name_that_somebody_else_has_just_taken_stays_theirs() {
    let server = renaming_server().await;
    let storage = storage_of(&server, Duration::from_secs(60));
    // Which shows that the server does not create with `PUT`, which would notice.
    assert_eq!(upload(&storage, "/first", "1").await, "/first");
    assert_eq!(listed(&storage, "/").await, ["first"]);
    server.put_file("/alice/x", "theirs");
    assert_eq!(upload(&storage, "/x", "mine").await, "/x-srv");
    assert_eq!(listed(&storage, "/").await, ["first", "x", "x-srv"]);
    assert_eq!(server.text("/alice/x").as_deref(), Some("theirs"));

    // To look for that costs a request, and not a listing.
    let before = server.requests().len();
    assert_eq!(upload(&storage, "/y", "y").await, "/y");
    let requests = server.requests().split_off(before);
    assert_eq!(requests, ["POST /alice/", "HEAD /alice/y"]);
}

/// Somebody else has deleted what had another name, and the server gives the URL to something new.
#[tokio::test]
async fn a_name_does_not_stay_with_a_url_that_is_used_again() {
    let server = renaming_server().await;
    let vfs = Mounted::of(&server);
    vfs.save_new("/a", "old").await.unwrap();
    vfs.shut_down().await;
    assert_eq!(noted(&server, DOCUMENT), pairs(&[("a-srv", "a")]));
    server.remove("/alice/a-srv");
    server.set(|s| s.rename_on_create = false);
    let vfs = Mounted::of(&server);
    assert_eq!(vfs.names("/").await, [""; 0]);
    vfs.save_new("/a-srv", "new").await.unwrap();
    assert_eq!(vfs.names("/").await, ["a-srv"]);
    vfs.shut_down().await;
    assert!(!server.exists(DOCUMENT));
    assert_eq!(Mounted::of(&server).names("/").await, ["a-srv"]);
}

/// They hold as long as it is mounted.
#[tokio::test]
async fn where_names_cannot_be_noted_they_are_not_tried_again() {
    let server = renaming_server().await;
    server.set(|s| s.move_status = Some(403)); // which refuses every change of links
    let vfs = Mounted::of(&server);
    vfs.save_new("/a b", "a").await.unwrap();
    let started = Instant::now();
    while server.count("DELETE /alice/lws-fuse-names.json-srv") == 0 {
        assert!(started.elapsed() < PATIENCE);
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    vfs.save_new("/c d", "c").await.unwrap();
    assert_eq!(vfs.names("/").await, ["a b", "c d"]);
    vfs.shut_down().await;
    assert_eq!(server.count_method("PATCH"), 1);
    assert!(!server.exists(DOCUMENT), "deleted again");
    assert_eq!(
        Mounted::of(&server).names("/").await,
        ["a b-srv", "c d-srv"]
    );
}

#[tokio::test]
async fn what_fails_for_now_is_tried_again() {
    let server = renaming_server().await;
    let vfs = Mounted::with(&server, MOMENT, MOMENT);
    vfs.save_new("/a b", "a").await.unwrap();
    server.set(|s| s.write_status = Some(503));
    tokio::time::sleep(MOMENT * 2).await;
    server.set(|s| s.write_status = None);
    noted_soon(&server, DOCUMENT, &[("a%20b-srv", "a b")]).await;
    assert!(server.count("POST /alice/") > 2, "{:?}", server.requests());
}

/// The server may not let this user list the directory.
#[tokio::test]
async fn what_was_given_a_name_is_found_without_a_listing() {
    let server = renaming_server().await;
    let storage = storage_of(&server, Duration::ZERO);
    assert_eq!(upload(&storage, "/a b", "a").await, "/a b");
    server.fail_next(1, Failure::Status(403));
    let found = storage.stat(&path("/a b")).await.unwrap();
    assert_eq!(found.map(|f| f.size), Some(1));
}

// ---------------------------------------------------------------------- members with the same name

/// Where URLs need not mirror the hierarchy, two members of a directory can end in the same name (C-25).
#[tokio::test]
async fn members_with_the_same_name_are_each_shown_under_one_of_their_own() {
    let server = MockServer::start().await;
    server.put_file("/alice/d/x.txt", "here");
    server.add_file(
        "/alice/elsewhere/x.txt",
        "/alice/d/",
        "elsewhere",
        "text/plain",
    );
    let mounted = Mounted::of(&server);
    assert_eq!(mounted.names("/d").await, ["x (2).txt", "x.txt"]);
    assert_eq!(mounted.shown("/d/x.txt").await, "here");
    assert_eq!(mounted.shown("/d/x (2).txt").await, "elsewhere");
    mounted.save("/d/x (2).txt", "changed").await.unwrap();
    let text = |url: &str| server.text(url);
    assert_eq!(text("/alice/elsewhere/x.txt").as_deref(), Some("changed"));
    assert_eq!(text("/alice/d/x.txt").as_deref(), Some("here"));
    assert_eq!(mounted.names("/d").await, ["x (2).txt", "x.txt"]);
    // Once it is the only one, it has the name.
    mounted.remove_file(&path("/d/x.txt")).await.unwrap();
    assert_eq!(mounted.names("/d").await, ["x.txt"]);
    assert_eq!(mounted.shown("/d/x.txt").await, "changed");
}

#[tokio::test]
async fn a_file_and_a_directory_with_the_same_name_are_both_shown() {
    let server = MockServer::start().await;
    server.put_file("/alice/x", "a file");
    server.put_file("/alice/x/inside.txt", "inside");
    let mounted = Mounted::of(&server);
    assert_eq!(mounted.names("/").await, ["x", "x (2)"]);
    assert_eq!(mounted.shown("/x").await, "a file");
    assert!(mounted.stat(&path("/x (2)")).await.unwrap().directory);
    assert_eq!(mounted.shown("/x (2)/inside.txt").await, "inside");
    // What is created there is in the directory that is shown.
    mounted.save_new("/x (2)/new.txt", "new").await.unwrap();
    assert_eq!(server.text("/alice/x/new.txt").as_deref(), Some("new"));
}

#[tokio::test]
async fn a_member_whose_url_ends_in_an_empty_segment_is_shown() {
    let server = MockServer::start().await;
    server.add("/alice/odd//", Some("/alice/"));
    server.add_file("/alice/odd//f.txt", "/alice/odd//", "f", "text/plain");
    let mounted = Mounted::of(&server);
    assert_eq!(mounted.names("/").await, ["odd"]);
    assert_eq!(mounted.shown("/odd/f.txt").await, "f");
}
