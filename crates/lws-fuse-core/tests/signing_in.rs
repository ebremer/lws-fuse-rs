//! Getting access to a storage with a credential, against the mock LWS server and authorization server.

use std::path::PathBuf;
use std::sync::Arc;
use std::time::Duration;

use lws_client::Url;
use lws_client::crypto::SigningKey;
use lws_fuse_core::auth::{Access, FixedToken, Recipients, SamlAssertion, SelfIssued};
use lws_fuse_core::storage::{Expected, Options, Storage};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::{MockProvider, MockServer, Protection, claims};
use tempfile::TempDir;

fn path(p: &str) -> StoragePath {
    StoragePath::parse(p).unwrap()
}

fn url(u: &str) -> Url {
    Url::parse(u).unwrap()
}

/// A storage that wants the tokens of the authorization server, and has a few files.
async fn protected() -> (MockServer, MockProvider) {
    let (server, provider) = (MockServer::start().await, MockProvider::start().await);
    for i in 0..20 {
        server.put_file(&format!("/alice/d/f{i}.txt"), "content");
    }
    in_realm(&server, &provider, &server.root());
    (server, provider)
}

fn in_realm(server: &MockServer, provider: &MockProvider, realm: &str) {
    let protection = Protection {
        servers: vec![provider.issuer()],
        realm: realm.into(),
        ..Protection::default()
    };
    server.set(|s| s.protected = Some(protection));
    provider.set(|s| s.realm = Some(realm.into()));
}

fn change(server: &MockServer, change: impl FnOnce(&mut Protection)) {
    server.set(|s| change(s.protected.as_mut().unwrap()));
}

fn with_key() -> SelfIssued {
    SelfIssued::did_key(SigningKey::generate_p256().unwrap())
}

fn access() -> Access {
    Access::new(with_key(), None)
}

async fn open(server: &MockServer, access: Access) -> Result<Storage> {
    let quick = Options {
        backoff: Duration::from_millis(10),
        ..Options::default()
    };
    Storage::open(url(&server.root()), Some(Arc::new(access)), quick).await
}

async fn read(storage: &Storage, p: &str) -> Result<String> {
    let read = storage.read_range(&path(p), 0, 100).await?;
    Ok(String::from_utf8(read.data).unwrap())
}

fn kind<T>(result: Result<T>) -> Option<ErrorKind> {
    result.err().map(|e| e.kind())
}

// ---------------------------------------------------------------------- getting a token

#[tokio::test]
async fn a_credential_is_exchanged_for_a_token_to_the_storage() {
    let (server, provider) = protected().await;
    let me = with_key();
    let identity = me.identity().to_owned();
    let storage = open(&server, Access::new(me, None)).await.unwrap();
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
    assert_eq!(
        storage.list(&path("/d")).await.unwrap().members().count(),
        20
    );

    let asked = provider.requests();
    assert_eq!(asked.len(), 1, "one token for everything");
    assert_eq!(asked[0]["resource"], server.root(), "what was refused");
    let jwt = "urn:ietf:params:oauth:token-type:jwt";
    assert_eq!(asked[0]["subject_token_type"], jwt);
    let credential = claims(&asked[0]["subject_token"]).unwrap();
    assert_eq!(credential["sub"], identity);
    assert_eq!(credential["aud"][0], provider.issuer());
    // The storage has only seen the token that is for it.
    let tokens = server.tokens();
    assert_eq!(tokens.len(), 1);
    assert_eq!(claims(&tokens[0]).unwrap()["aud"][0], server.root());
}

#[tokio::test]
async fn many_requests_at_once_get_one_token() {
    let (server, provider) = protected().await;
    change(&server, |p| p.public_read = true);
    let storage = open(&server, access()).await.unwrap();
    storage.list(&path("/d")).await.unwrap();
    change(&server, |p| p.public_read = false);
    let reads = (0..20).map(|i| {
        let storage = &storage;
        async move { read(storage, &format!("/d/f{i}.txt")).await }
    });
    for read in futures_util::future::join_all(reads).await {
        assert_eq!(read.unwrap(), "content");
    }
    assert_eq!(provider.requests().len(), 1);
}

/// A realm's URI need not tell which URLs are in it, nor be a URL. Then each is refused once.
#[tokio::test]
async fn a_realm_can_have_any_name() {
    for realm in ["https://realms.example/one", "urn:example:realms:one"] {
        let (server, provider) = protected().await;
        in_realm(&server, &provider, realm);
        let storage = open(&server, access()).await.unwrap();
        storage.list(&path("/d")).await.unwrap();
        for times in [2, 1, 1] {
            let before = server.requests().len();
            assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
            assert_eq!(server.requests().len() - before, times, "{realm}");
        }
        assert_eq!(provider.requests().len(), 1, "{realm}");
    }
}

#[tokio::test]
async fn a_token_is_replaced_before_it_expires() {
    let (server, provider) = protected().await;
    provider.set(|s| s.lifetime = Duration::from_millis(32_000));
    let storage = open(&server, access()).await.unwrap();
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
    assert_eq!(provider.requests().len(), 1);
    tokio::time::sleep(Duration::from_millis(2500)).await; // 30 s before that
    provider.set(|s| s.lifetime = Duration::from_secs(300));
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
    assert_eq!(provider.requests().len(), 2);
}

/// Everybody may look, so that the first thing to be refused is a change.
#[tokio::test]
async fn a_storage_that_everybody_can_read_can_be_changed_after_signing_in() {
    let (server, provider) = protected().await;
    for realm in [server.root(), "https://realms.example/one".into()] {
        in_realm(&server, &provider, &realm);
        change(&server, |p| p.public_read = true);
        let storage = open(&server, access()).await.unwrap();
        let before = provider.requests().len();
        assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
        assert_eq!(provider.requests().len(), before, "nobody was asked");

        let local = tempfile::tempdir().unwrap();
        let file = local.path().join("content");
        std::fs::write(&file, "new").unwrap();
        for p in ["/new.txt", "/new.txt", "/d/f1.txt"] {
            let p = path(p);
            let upload = storage.upload(&p, &file, "text/plain", &Expected::Anything);
            upload.await.unwrap();
        }
        storage.delete(&path("/new.txt"), false).await.unwrap();
        assert_eq!(server.text("/alice/d/f1.txt").as_deref(), Some("new"));
        server.put_file("/alice/d/f1.txt", "content");
        assert_eq!(provider.requests().len(), before + 1, "{realm}");
    }
}

// ---------------------------------------------------------------------- where not to sign in

#[tokio::test]
async fn the_next_authorization_server_is_tried_if_the_first_cannot_be_used() {
    let (server, provider) = protected().await;
    let lost = format!(
        r#"Bearer realm="x", resource_metadata="{}/lost""#,
        server.origin()
    );
    let elsewhere = r#"Bearer realm="y", resource_metadata="https://evil.example/m""#;
    change(&server, |p| {
        p.other_challenges = vec![elsewhere.into(), lost, r#"Basic realm="z""#.into()];
    });
    let storage = open(&server, access()).await.unwrap();
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn only_the_authorization_server_that_the_user_names_is_used() {
    let (server, provider) = protected().await;
    let other = Some(url("https://as.example"));
    let refused = open(&server, Access::new(with_key(), other)).await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert!(provider.requests().is_empty(), "nothing was sent to it");

    let this = Some(url(&provider.issuer()));
    let storage = open(&server, Access::new(with_key(), this)).await.unwrap();
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
}

/// Or one storage could get at another with it.
#[tokio::test]
async fn a_token_for_something_else_is_not_sent() {
    for (realm, other) in [
        ("https://realms.example/", "https://bank.example/"),
        ("urn:example:realms:one", "urn:example:realms:two"),
    ] {
        let (server, provider) = protected().await;
        in_realm(&server, &provider, realm);
        provider.set(|s| s.realm = Some(other.into()));
        let refused = open(&server, access()).await;
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden), "{realm}");
        assert!(server.tokens().is_empty(), "{realm}");
    }
}

#[tokio::test]
async fn a_credential_that_the_server_does_not_take_is_not_sent() {
    let (server, provider) = protected().await;
    provider.set(|s| s.credentials = vec!["id_token"]);
    assert_eq!(
        kind(open(&server, access()).await),
        Some(ErrorKind::Forbidden)
    );
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn an_authorization_server_that_claims_to_be_another_is_not_used() {
    let (server, provider) = protected().await;
    provider.set(|s| s.lws_issuer = Some("https://as.example".into()));
    assert_eq!(
        kind(open(&server, access()).await),
        Some(ErrorKind::Forbidden)
    );
    assert!(provider.requests().is_empty());
}

// ---------------------------------------------------------------------- being refused

/// A `401` for something that this user may not do does not mean that their token has expired.
#[tokio::test]
async fn what_is_not_permitted_does_not_get_a_new_token_each_time() {
    let (server, provider) = protected().await;
    change(&server, |p| p.forbidden = Some("/alice/d/f1.txt".into()));
    let storage = open(&server, access()).await.unwrap();
    assert_eq!(read(&storage, "/d/f2.txt").await.unwrap(), "content");
    for _ in 0..5 {
        let refused = read(&storage, "/d/f1.txt").await;
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    }
    assert_eq!(read(&storage, "/d/f2.txt").await.unwrap(), "content");
    assert_eq!(provider.requests().len(), 1);
}

#[tokio::test]
async fn a_server_that_wants_more_permissions_does_not_get_another_token() {
    let (server, provider) = protected().await;
    change(&server, |p| {
        p.public_read = true;
        p.forbidden = Some("/alice/d/f1.txt".into());
        p.error = Some("insufficient_scope".into());
    });
    let storage = open(&server, access()).await.unwrap();
    let refused = read(&storage, "/d/f1.txt").await;
    assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    assert!(provider.requests().is_empty());
}

#[tokio::test]
async fn an_authorization_server_that_fails_is_left_alone_for_a_while() {
    let (server, provider) = protected().await;
    change(&server, |p| p.public_read = true);
    let storage = open(&server, access()).await.unwrap();
    storage.list(&path("/d")).await.unwrap();
    change(&server, |p| p.public_read = false);
    provider.set(|s| s.token_error = Some((503, "temporarily_unavailable")));
    for i in 0..5 {
        let refused = read(&storage, &format!("/d/f{i}.txt")).await;
        assert_eq!(kind(refused), Some(ErrorKind::Forbidden));
    }
    assert_eq!(provider.requests().len(), 1);
}

/// The user would otherwise look at an empty drive, and wonder why.
#[tokio::test]
async fn a_storage_is_not_opened_if_the_user_cannot_be_signed_in() {
    let (server, provider) = protected().await;
    provider.set(|s| s.token_error = Some((400, "invalid_grant")));
    let refused = open(&server, access()).await.err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::Forbidden);
    let message = refused.to_string();
    assert!(message.contains("invalid_grant on purpose"), "{message}");
}

// ---------------------------------------------------------------------- other credentials

#[tokio::test]
async fn a_saml_assertion_is_read_each_time() {
    let (server, provider) = protected().await;
    let directory: TempDir = tempfile::tempdir().unwrap();
    let file: PathBuf = directory.path().join("assertion.xml");
    assert!(SamlAssertion::in_file(&file).is_err());
    std::fs::write(&file, " ").unwrap();
    assert!(SamlAssertion::in_file(&file).is_err());
    for (n, (assertion, encoded)) in [("<a>?</a>", "PGE-PzwvYT4"), ("<b/>", "PGIvPg")]
        .into_iter()
        .enumerate()
    {
        std::fs::write(&file, assertion).unwrap();
        let saml = SamlAssertion::in_file(&file).unwrap();
        open(&server, Access::new(saml, None)).await.unwrap();
        let asked = &provider.requests()[n];
        assert_eq!(asked["subject_token"], encoded);
        let saml2 = "urn:ietf:params:oauth:token-type:saml2";
        assert_eq!(asked["subject_token_type"], saml2);
    }
}

#[tokio::test]
async fn a_token_from_elsewhere_is_never_exchanged() {
    let (server, provider) = protected().await;
    server.set(|s| {
        s.protected = None;
        s.required_token = Some("a-token".into());
    });
    for (token, refused) in [("a-token", None), ("another", Some(ErrorKind::Forbidden))] {
        let token = FixedToken::new(token, &url(&server.root())).unwrap();
        let token = Some(Arc::new(token) as _);
        let storage = Storage::open(url(&server.root()), token, Options::default());
        let storage = storage.await.unwrap();
        let listed = storage.list(&path("/d")).await;
        assert_eq!(kind(listed), refused);
    }
    assert!(provider.requests().is_empty());
}

// ---------------------------------------------------------------------- where an ID token or assertion goes

/// An assertion, which any authorization server that gets it could use itself, as it could an ID token.
struct Assertion {
    directory: TempDir,
}

impl Assertion {
    fn new() -> Self {
        let directory = tempfile::tempdir().unwrap();
        std::fs::write(directory.path().join("assertion.xml"), "<a/>").unwrap();
        Self { directory }
    }

    fn noted(&self) -> PathBuf {
        self.directory
            .path()
            .join(".lws/authorization-servers.json")
    }

    fn access(&self, only: Option<&MockProvider>) -> Access {
        let file = self.directory.path().join("assertion.xml");
        let saml = SamlAssertion::in_file(&file).unwrap();
        let recipients = Recipients::of_assertions(self.noted(), &file).unwrap();
        let only = only.map(|provider| url(&provider.issuer()));
        Access::confined(saml, only, recipients)
    }

    /// The servers that have had it.
    fn had(&self) -> Vec<String> {
        let noted = std::fs::read(self.noted()).unwrap();
        let noted: serde_json::Value = serde_json::from_slice(&noted).unwrap();
        let (_, had) = noted.as_object().unwrap().iter().next().unwrap();
        serde_json::from_value(had.clone()).unwrap()
    }
}

#[tokio::test]
async fn an_assertion_goes_to_the_first_authorization_server_and_others_only_if_the_user_says_so() {
    let assertion = Assertion::new();
    let (mine, my_server) = protected().await;
    assert!(open(&mine, assertion.access(None)).await.is_ok());
    assert_eq!(assertion.had(), [my_server.issuer()]);

    let (theirs, their_server) = protected().await;
    let refused = open(&theirs, assertion.access(None)).await;
    let refused = refused.err().unwrap();
    assert_eq!(refused.kind(), ErrorKind::Forbidden);
    let advice = format!("--auth-server {}", their_server.issuer());
    assert!(refused.to_string().contains(&advice), "{refused}");
    assert!(their_server.requests().is_empty(), "nothing was sent there");

    let approved = assertion.access(Some(&their_server));
    let storage = open(&theirs, approved).await.unwrap();
    assert_eq!(read(&storage, "/d/f1.txt").await.unwrap(), "content");
    assert_eq!(assertion.had(), [my_server.issuer(), their_server.issuer()]);
    for server in [&mine, &theirs] {
        assert!(open(server, assertion.access(None)).await.is_ok());
    }
    // A key is only good for the server it was signed for, so it goes wherever a storage says.
    assert!(open(&theirs, access()).await.is_ok());
}

#[tokio::test]
async fn of_the_authorization_servers_that_a_storage_names_the_one_that_has_had_it_is_used() {
    let assertion = Assertion::new();
    let (server, first) = protected().await;
    assert!(open(&server, assertion.access(None)).await.is_ok());
    let other = MockProvider::start().await;
    other.set(|s| s.realm = Some(server.root()));
    change(&server, |p| p.servers.insert(0, other.issuer()));
    let before = first.requests().len();
    let storage = open(&server, assertion.access(None)).await.unwrap();
    assert_eq!(read(&storage, "/d/f2.txt").await.unwrap(), "content");
    assert!(other.requests().is_empty());
    assert_eq!(first.requests().len(), before + 1);
}

/// Two mounts at the same time, of storages that trust different authorization servers.
#[tokio::test]
async fn an_assertion_that_nobody_has_had_yet_goes_to_one_server_also_from_two_mounts() {
    let assertion = Assertion::new();
    let ((a, server_a), (b, server_b)) = (protected().await, protected().await);
    let (opened_a, opened_b) = tokio::join!(
        open(&a, assertion.access(None)),
        open(&b, assertion.access(None))
    );
    assert!(opened_a.is_ok() != opened_b.is_ok(), "one of them");
    let had = assertion.had();
    assert_eq!(had.len(), 1);
    let given = server_a.requests().len() + server_b.requests().len();
    assert_eq!(given, 1, "{had:?}");
}

#[tokio::test]
async fn where_an_assertion_has_gone_is_noted_for_it_alone() {
    let (assertion, other) = (Assertion::new(), Assertion::new());
    let (server, _provider) = protected().await;
    assert!(open(&server, assertion.access(None)).await.is_ok());
    let (elsewhere, _other_provider) = protected().await;
    assert!(open(&elsewhere, other.access(None)).await.is_ok());
    // Another file is another credential, even in the same note.
    let file = other.directory.path().join("assertion.xml");
    let saml = SamlAssertion::in_file(&file).unwrap();
    let recipients = Recipients::of_assertions(assertion.noted(), &file).unwrap();
    let access = Access::confined(saml, None, recipients);
    assert!(open(&elsewhere, access).await.is_ok());
}
