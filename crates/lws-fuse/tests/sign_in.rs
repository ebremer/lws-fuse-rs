//! Real mounts of a storage that wants to know who the user is.

mod common;

use std::ffi::OsStr;
use std::io::{ErrorKind, Read, Write};
use std::net::TcpStream;

use common::Mounted;
use lws_mock::{CLIENT, MockProvider, MockServer, Protection, claims};

/// A storage that only lets those in who come with a token of the provider.
async fn protected() -> (MockServer, MockProvider) {
    let (server, provider) = (MockServer::start().await, MockProvider::start().await);
    server.put_file("/alice/secret.txt", "for me only");
    let protection = Protection {
        servers: vec![provider.issuer()],
        realm: server.root(),
        ..Protection::default()
    };
    server.set(|s| s.protected = Some(protection));
    provider.set(|s| s.realm = Some(server.root()));
    (server, provider)
}

fn options<'a>(options: &[&'a str]) -> Vec<&'a OsStr> {
    options.iter().map(|option| OsStr::new(*option)).collect()
}

/// Reads and changes the storage.
fn use_it(server: &MockServer, mounted: &Mounted) {
    let read = std::fs::read_to_string(mounted.path("secret.txt"));
    assert_eq!(read.unwrap(), "for me only");
    std::fs::write(mounted.path("new.txt"), "new").unwrap();
    assert_eq!(server.text("/alice/new.txt").as_deref(), Some("new"));
}

/// The target of the redirect that a `GET` of `url` is answered with, or else the page.
fn get(url: &str) -> Result<String, String> {
    let (host, target) = url
        .strip_prefix("http://")
        .unwrap()
        .split_once('/')
        .unwrap();
    let mut connection = TcpStream::connect(host).unwrap();
    let request = format!("GET /{target} HTTP/1.1\r\nHost: {host}\r\nConnection: close\r\n\r\n");
    connection.write_all(request.as_bytes()).unwrap();
    let mut answer = String::new();
    connection.read_to_string(&mut answer).unwrap();
    let location = answer.lines().find_map(|line| {
        let (name, value) = line.split_once(": ")?;
        name.eq_ignore_ascii_case("location")
            .then(|| value.to_owned())
    });
    location.ok_or(answer)
}

#[tokio::test(flavor = "multi_thread")]
async fn a_key_of_ones_own_is_an_identity() {
    let (server, provider) = protected().await;
    let mut mounted = Mounted::new(&server.root(), &options(&["--auth", "did-key"]));
    use_it(&server, &mounted);
    assert_eq!(provider.requests().len(), 1);
    let credential = provider.requests()[0]["subject_token"].clone();
    let me = claims(&credential).unwrap()["sub"].clone();
    let key = std::fs::read_to_string(mounted.home(".lws/did-key.jwk")).unwrap();
    let key: String = key
        .split('"')
        .skip_while(|s| *s != "d")
        .nth(2)
        .unwrap()
        .into();
    let log = mounted.stop();
    assert!(
        log.contains(&format!("You are {}", me.as_str().unwrap())),
        "{log}"
    );
    assert!(log.contains("Signed in to"), "{log}");
    for secret in [key, credential, server.tokens()[0].clone()] {
        assert!(!log.contains(&secret), "a secret in the log: {log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_user_logs_in_with_their_browser() {
    let (server, provider) = protected().await;
    let issuer = provider.issuer();
    let arguments = [
        "--auth",
        "openid",
        "--issuer",
        &issuer,
        "--client-id",
        CLIENT,
        "--no-browser",
    ];
    let mut mounted = Mounted::starting(&server.description(), &options(&arguments));
    let log = mounted.logs("code_challenge_method=S256");
    let address = log.lines().find(|line| line.trim().starts_with("http://"));
    let back = get(address.unwrap().trim()).expect("sent back");
    let page = get(&back).expect_err("a page");
    assert!(page.contains("You can close this page"), "{page}");
    mounted.logs("Mounted ");
    use_it(&server, &mounted);
    let saved = std::fs::read_to_string(mounted.home(".lws/logins.json")).unwrap();
    let refresh_token = provider.refresh_token().unwrap();
    assert!(
        saved.contains(&refresh_token) && saved.contains(CLIENT),
        "{saved}"
    );
    let noted = std::fs::read_to_string(mounted.home(".lws/authorization-servers.json")).unwrap();
    assert!(noted.contains(&issuer), "{noted}");
    let log = mounted.stop();
    assert!(
        log.contains("and to no other authorization server"),
        "{log}"
    );
    let id_token = provider.requests()[1]["subject_token"].clone();
    for secret in [refresh_token, id_token, server.tokens()[0].clone()] {
        assert!(!log.contains(&secret), "a secret in the log: {log}");
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn waiting_for_a_login_can_be_interrupted() {
    let (server, provider) = protected().await;
    let issuer = provider.issuer();
    let arguments = [
        "--auth",
        "openid",
        "--issuer",
        &issuer,
        "--client-id",
        CLIENT,
        "--no-browser",
    ];
    let mut mounted = Mounted::starting(&server.root(), &options(&arguments));
    mounted.logs("code_challenge_method=S256");
    let log = mounted.stop();
    assert!(log.contains("Stopped before anything was mounted"), "{log}");
}

#[tokio::test(flavor = "multi_thread")]
async fn a_login_from_elsewhere_and_an_assertion_do_as_well() {
    let (server, provider) = protected().await;
    let directory = tempfile::tempdir().unwrap();
    let file = directory.path().join("secret");
    let name = file.to_str().unwrap();
    let issuer = provider.issuer();
    let openid = [
        "--auth",
        "openid",
        "--issuer",
        &issuer,
        "--client-id",
        CLIENT,
        "--no-browser", // or it would open one if it did not use the file
    ];
    std::fs::write(&file, provider.new_refresh_token()).unwrap();
    let mounted = Mounted::new(
        &server.root(),
        &options(&[&openid[..], &["--refresh-token-file", name]].concat()),
    );
    use_it(&server, &mounted);
    drop(mounted);
    std::fs::write(&file, "<assertion/>").unwrap();
    let saml = [
        "--auth",
        "saml",
        "--saml-assertion",
        name,
        "--auth-server",
        &issuer,
    ];
    use_it(&server, &Mounted::new(&server.root(), &options(&saml)));
}

#[tokio::test(flavor = "multi_thread")]
async fn why_nobody_is_signed_in_is_said_once() {
    let (server, provider) = protected().await;
    let anonymous = Mounted::new(&server.root(), &[]);
    for _ in 0..3 {
        let refused = std::fs::read_dir(&anonymous.at).map(drop).unwrap_err();
        assert_eq!(refused.kind(), ErrorKind::PermissionDenied);
    }
    let log = { anonymous }.stop();
    assert_eq!(
        log.matches("you have not signed in (see --auth)").count(),
        1,
        "{log}"
    );

    provider.set(|s| s.token_error = Some((400, "invalid_grant")));
    let mut refused = Mounted::starting(&server.root(), &options(&["--auth", "did-key"]));
    let (succeeded, log) = refused.end();
    assert!(!succeeded);
    assert!(log.contains("invalid_grant on purpose"), "{log}");
}
