//! Logging in with OpenID Connect, against the mock provider, with something that acts as a browser.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use lws_client::Url;
use lws_client::auth::{AuthorizationServerMetadata, CredentialContext, CredentialProvider};
use lws_fuse_core::auth::{Access, Browser, Client, Logins, OpenId};
use lws_fuse_core::storage::{Options, Storage};
use lws_fuse_core::{ErrorKind, Result, StoragePath};
use lws_mock::{ALICE, CLIENT, MockProvider, MockServer, Protection, claims};
use serde_json::json;
use tempfile::TempDir;

fn client(provider: &MockProvider) -> Client {
    Client {
        issuer: provider.issuer(),
        id: CLIENT.into(),
        secret: None,
        scope: None,
    }
}

/// Somebody with a browser, who is logged in at the provider already.
#[derive(Clone, Default)]
struct User {
    /// What the browser was sent to.
    opened: Arc<Mutex<Vec<Url>>>,
    /// What it showed in the end.
    pages: Arc<Mutex<Vec<String>>>,
    /// Somebody else sends this to the address that waits for the browser, before it comes.
    forged: Option<&'static str>,
    /// The browser opens a connection there in case it needs one, and says nothing on it.
    prepares: bool,
}

impl User {
    fn open(&self, url: &Url) {
        self.opened.lock().unwrap().push(url.clone());
        let (user, url) = (self.clone(), url.clone());
        tokio::spawn(async move {
            let mut query = url.query_pairs();
            let back = query.find(|(name, _)| name == "redirect_uri").unwrap().1;
            let back = back.into_owned();
            if let Some(forged) = user.forged {
                let answer = reqwest::get(format!("{back}{forged}")).await.unwrap();
                assert!(answer.status().is_client_error());
            }
            let address = Url::parse(&back).unwrap().port().unwrap();
            let _prepared = match user.prepares {
                true => tokio::net::TcpStream::connect(("127.0.0.1", address))
                    .await
                    .ok(),
                false => None,
            };
            if let Ok(page) = reqwest::get(url).await {
                let page = page.text().await.unwrap_or_default();
                user.pages.lock().unwrap().push(page);
            }
        });
    }

    fn opened(&self) -> usize {
        self.opened.lock().unwrap().len()
    }

    async fn logs_in(&self, client: Client, logins: &Logins, again: bool) -> Result<OpenId> {
        let open = |url: &Url| self.open(url);
        let browser = Browser {
            open: &open,
            patience: Duration::from_secs(10),
        };
        OpenId::log_in(client, logins.clone(), again, &browser).await
    }
}

fn logins() -> (Logins, TempDir) {
    let directory = tempfile::tempdir().unwrap();
    let logins = Logins::in_file(directory.path().join(".lws/logins.json"));
    (logins, directory)
}

/// Saves a login, as an earlier run has.
fn save(file: &Path, provider: &MockProvider, refresh_token: &str) {
    let saved = json!({provider.issuer(): {CLIENT: {"refresh_token": refresh_token}}});
    std::fs::create_dir_all(file.parent().unwrap()).unwrap();
    std::fs::write(file, saved.to_string()).unwrap();
}

fn saved(logins: &Logins, provider: &MockProvider) -> Option<String> {
    let text = std::fs::read(logins.file()).ok()?;
    let saved: serde_json::Value = serde_json::from_slice(&text).unwrap();
    let token = &saved[provider.issuer()][CLIENT]["refresh_token"];
    token.as_str().map(str::to_owned)
}

/// The ID token that it would exchange now, or why there is none.
async fn id_token(login: &OpenId) -> Result<String, String> {
    let metadata =
        json!({"issuer": "https://as.example", "token_endpoint": "https://as.example/t"});
    let metadata = AuthorizationServerMetadata::from_json(metadata).unwrap();
    let context = CredentialContext {
        issuer: metadata.issuer.clone(),
        storage: "https://storage.example/".into(),
        metadata: Arc::new(metadata),
    };
    let token = login.subject_token(&context).await;
    token.map_err(|e| e.to_string())
}

fn message<T>(result: Result<T>) -> String {
    result.err().expect("an error").to_string()
}

// ---------------------------------------------------------------------- with the browser

#[tokio::test]
async fn the_user_logs_in_once_and_the_login_is_saved() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let token = id_token(&login).await.unwrap();
    assert_eq!(claims(&token).unwrap()["sub"], ALICE);
    assert_eq!(provider.count("refresh_token"), 0, "it came with the login");
    let asked = &provider.logins()[0];
    assert_eq!(asked["scope"], "openid offline_access");
    assert!(asked["state"].len() >= 43 && asked["code_challenge"].len() == 43);
    assert_eq!(saved(&logins, &provider), provider.refresh_token());
    let mut tries = 0;
    while user.pages.lock().unwrap().is_empty() && tries < 100 {
        tokio::time::sleep(Duration::from_millis(20)).await;
        tries += 1;
    }
    let pages = user.pages.lock().unwrap().clone();
    assert!(pages[0].contains("You can close this page"), "{pages:?}");

    // The next time nobody is asked, and what is saved is up to date.
    for times in 1..3 {
        let login = user
            .logs_in(client(&provider), &logins, false)
            .await
            .unwrap();
        assert!(id_token(&login).await.is_ok());
        assert_eq!((user.opened(), provider.count("refresh_token")), (1, times));
        assert_eq!(saved(&logins, &provider), provider.refresh_token());
    }
}

#[tokio::test]
async fn the_user_can_log_in_again_and_has_to_if_the_login_is_over() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    let token = provider.new_refresh_token();
    save(logins.file(), &provider, &token);
    user.logs_in(client(&provider), &logins, true)
        .await
        .unwrap();
    assert_eq!((user.opened(), provider.count("refresh_token")), (1, 0));
    assert_eq!(saved(&logins, &provider), provider.refresh_token());

    save(logins.file(), &provider, "spent");
    user.logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    assert_eq!((user.opened(), provider.count("refresh_token")), (2, 1));
    assert_eq!(saved(&logins, &provider), provider.refresh_token());
}

/// That would not help, and would look as if it was the user's fault.
#[tokio::test]
async fn the_user_is_not_asked_to_log_in_when_something_else_is_wrong() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    save(logins.file(), &provider, "token");
    provider.set(|s| s.token_error = Some((503, "temporarily_unavailable")));
    let refused = user.logs_in(client(&provider), &logins, false).await;
    let message = message(refused);
    assert!(
        message.contains("temporarily_unavailable on purpose"),
        "{message}"
    );
    assert_eq!(user.opened(), 0);
    assert_eq!(saved(&logins, &provider).as_deref(), Some("token"));
}

#[tokio::test]
async fn a_login_that_fails_says_why() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    let denied = ("access_denied".to_owned(), "<b>No</b>".to_owned());
    provider.set(|s| s.login_error = Some(denied));
    let refused = user.logs_in(client(&provider), &logins, false).await;
    let message = message(refused);
    assert!(message.contains("access_denied (<b>No</b>)"), "{message}");
    assert_eq!(provider.requests().len(), 0);
    assert_eq!(saved(&logins, &provider), None);
}

/// As Keycloak does it with users who have no role for that.
#[tokio::test]
async fn a_provider_that_allows_no_lasting_login_can_be_asked_for_less() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    provider.set(|s| s.token_error = Some((400, "not_allowed")));
    for (scope, hint) in [(None, true), (Some("openid".to_owned()), false)] {
        let client = Client {
            scope,
            ..client(&provider)
        };
        let refused = user.logs_in(client, &logins, false).await;
        let message = message(refused);
        assert_eq!(message.contains("--scope openid"), hint, "{message}");
    }
}

#[tokio::test]
async fn a_login_cannot_be_ended_by_somebody_else() {
    let provider = MockProvider::start().await;
    for forged in [
        "?error=access_denied&state=x",
        "?code=theirs",
        "/x?code=theirs",
        "",
    ] {
        let (logins, _directory) = logins();
        let user = User {
            forged: Some(forged),
            ..User::default()
        };
        let login = user.logs_in(client(&provider), &logins, false).await;
        assert!(login.is_ok(), "{forged}");
    }
}

#[tokio::test]
async fn a_connection_that_is_not_used_does_not_hold_up_the_login() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User {
        prepares: true,
        ..User::default()
    };
    let login = user.logs_in(client(&provider), &logins, false);
    // Waiting for that connection would take 10 s.
    let login = tokio::time::timeout(Duration::from_secs(9), login).await;
    assert!(login.expect("without waiting for it").is_ok());
}

/// The code, or the refresh token, would go to somebody else.
#[tokio::test]
async fn the_provider_cannot_send_the_tokens_request_on() {
    let (provider, other) = (MockProvider::start().await, MockProvider::start().await);
    let (logins, _directory) = logins();
    let user = User::default();
    let elsewhere = format!("{}/token", other.issuer());
    provider.set(|s| s.token_redirect = Some(elsewhere));
    let refused = user.logs_in(client(&provider), &logins, false).await;
    assert!(message(refused).contains("307"));
    let token = provider.new_refresh_token();
    let refused = OpenId::with_refresh_token(client(&provider), token).await;
    assert!(message(refused).contains("307"));
    assert!(other.requests().is_empty());
}

#[tokio::test]
async fn an_answer_from_another_provider_is_not_used() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    provider.set(|s| s.names_itself = true);
    let login = user.logs_in(client(&provider), &logins, false).await;
    assert!(login.is_ok());
    let sent = provider.requests().len();
    provider.set(|s| s.claimed_iss = Some("https://evil.example".into()));
    let refused = user.logs_in(client(&provider), &logins, true).await;
    let message = message(refused);
    assert!(message.contains("https://evil.example"), "{message}");
    assert_eq!(provider.requests().len(), sent, "the code was not used");
}

#[tokio::test]
async fn a_user_who_does_not_log_in_is_not_waited_for_forever() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let nothing = |_: &Url| {};
    let browser = Browser {
        open: &nothing,
        patience: Duration::from_millis(100),
    };
    let refused = OpenId::log_in(client(&provider), logins, false, &browser).await;
    let message = message(refused);
    assert!(message.contains("nobody has logged in"), "{message}");
}

/// The system opens all kinds of things with such an address: programs, for one.
#[tokio::test]
async fn only_web_pages_are_opened() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    for endpoint in [
        "http://op.example/login",
        "file:///C:/Windows/notepad.exe",
        "ms-settings:",
    ] {
        provider.set(|s| s.authorization_endpoint = Some(endpoint.into()));
        let refused = user.logs_in(client(&provider), &logins, false).await;
        assert_eq!(
            refused.err().unwrap().kind(),
            ErrorKind::Invalid,
            "{endpoint}"
        );
    }
    assert_eq!(user.opened(), 0);
}

#[tokio::test]
async fn a_provider_has_to_be_the_one_that_was_meant() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    provider.set(|s| s.openid_issuer = Some("https://evil.example".into()));
    let refused = user.logs_in(client(&provider), &logins, false).await;
    assert!(message(refused).contains("evil.example"));
    provider.set(|s| s.openid_issuer = None);
    for (issuer, usable) in [
        (provider.issuer() + "/", true),
        ("http://op.example".into(), false),
        ("op.example".into(), false),
    ] {
        let client = Client {
            issuer: issuer.clone(),
            ..client(&provider)
        };
        let login = user.logs_in(client, &logins, false).await;
        assert_eq!(login.is_ok(), usable, "{issuer}");
    }
}

#[tokio::test]
async fn a_client_with_a_secret_shows_it() {
    let provider = MockProvider::start().await;
    let (logins, _directory) = logins();
    let user = User::default();
    let secret = "a secret: 100%";
    provider.set(|s| s.secret = Some(secret.into()));
    assert!(
        user.logs_in(client(&provider), &logins, false)
            .await
            .is_err()
    );
    let client = Client {
        secret: Some(secret.into()),
        scope: Some("openid lws".into()),
        ..client(&provider)
    };
    user.logs_in(client.clone(), &logins, false).await.unwrap();
    assert_eq!(provider.logins()[1]["scope"], "openid lws");
    user.logs_in(client, &logins, false).await.unwrap();
    let refreshed = provider.requests().pop().unwrap();
    assert_eq!(refreshed["scope"], "openid lws");
    assert!(!refreshed.contains_key("client_id"));
}

// ---------------------------------------------------------------------- staying logged in

/// As much later as it takes for an ID token with this lifetime to be replaced.
async fn until_due() {
    tokio::time::sleep(Duration::from_millis(1600)).await;
}
const SHORT: Duration = Duration::from_secs(31);

#[tokio::test]
async fn a_new_id_token_comes_before_the_old_one_expires() {
    let provider = MockProvider::start().await;
    provider.set(|s| s.lifetime = SHORT);
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let first = id_token(&login).await.unwrap();
    until_due().await;
    provider.set(|s| s.lifetime = Duration::from_secs(300));
    let second = id_token(&login).await.unwrap();
    assert_ne!(second, first);
    assert_eq!(saved(&logins, &provider), provider.refresh_token());
    // And this one is used until it is due, too.
    let renewed = provider.count("refresh_token");
    assert!(renewed > 0);
    assert_eq!(id_token(&login).await.unwrap(), second);
    assert_eq!(provider.count("refresh_token"), renewed);
}

/// Each refresh token can be used only once, and both have the same login.
#[tokio::test]
async fn two_mounts_can_share_a_login() {
    let provider = MockProvider::start().await;
    provider.set(|s| (s.lifetime, s.delay) = (SHORT, Duration::from_millis(50)));
    let (logins, _directory) = logins();
    let user = User::default();
    let one = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let two = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    for _ in 0..2 {
        until_due().await;
        let (one, two) = tokio::join!(id_token(&one), id_token(&two));
        one.unwrap();
        two.unwrap();
    }
    assert_eq!(user.opened(), 1);
    assert_eq!(saved(&logins, &provider), provider.refresh_token());
}

#[tokio::test]
async fn a_login_that_is_over_is_reported_as_that() {
    let provider = MockProvider::start().await;
    provider.set(|s| s.lifetime = SHORT);
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    until_due().await;
    provider.new_refresh_token(); // the one that is saved is not valid any more
    let why = id_token(&login).await.unwrap_err();
    assert!(why.contains("is over (invalid_grant"), "{why}");
    assert!(why.contains("mount the storage again"), "{why}");
}

/// Nobody must go on as another user than the one who has mounted the storage.
#[tokio::test]
async fn somebody_else_who_logs_in_does_not_take_over_a_mount() {
    let provider = MockProvider::start().await;
    provider.set(|s| s.lifetime = SHORT);
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    provider.set(|s| s.id_claims = json!({"sub": "https://id.example/bob"}));
    user.logs_in(client(&provider), &logins, true)
        .await
        .unwrap();
    until_due().await;
    let why = id_token(&login).await.unwrap_err();
    assert!(why.contains("somebody else has logged in"), "{why}");
}

#[tokio::test]
async fn a_provider_that_issues_no_new_id_token_is_reported() {
    let provider = MockProvider::start().await;
    provider.set(|s| (s.lifetime, s.no_id_token_on_refresh) = (SHORT, true));
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    until_due().await;
    assert!(id_token(&login).await.is_ok(), "the first is still valid");
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let why = id_token(&login).await.unwrap_err();
    assert!(
        why.contains("no ID token") && why.contains("openid"),
        "{why}"
    );
}

#[tokio::test]
async fn an_id_token_without_a_signature_is_not_used() {
    let provider = MockProvider::start().await;
    provider.set(|s| s.id_algorithm = "none");
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let why = id_token(&login).await.unwrap_err();
    assert!(why.contains("without a signature"), "{why}");
}

/// Only the authorization server can say whether it minds.
#[tokio::test]
async fn an_id_token_that_is_not_as_it_should_be_is_still_tried() {
    let provider = MockProvider::start().await;
    let odd = json!({"azp": null, "aud": "somebody", "sub": "alice"});
    provider.set(|s| s.id_claims = odd);
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let token = id_token(&login).await.unwrap();
    assert_eq!(claims(&token).unwrap()["sub"], "alice");
}

// ---------------------------------------------------------------------- without the browser

#[tokio::test]
async fn a_refresh_token_from_elsewhere_does_as_well() {
    let provider = MockProvider::start().await;
    provider.set(|s| s.lifetime = SHORT);
    let token = provider.new_refresh_token();
    let login = OpenId::with_refresh_token(client(&provider), token.clone());
    let login = login.await.unwrap();
    assert!(id_token(&login).await.is_ok());
    until_due().await;
    assert!(
        id_token(&login).await.is_ok(),
        "with the one that replaced it"
    );
    let again = OpenId::with_refresh_token(client(&provider), token).await;
    let message = message(again);
    assert!(
        message.contains("does not accept the refresh token"),
        "{message}"
    );
}

#[tokio::test]
async fn a_storage_is_used_with_the_login() {
    let (server, provider) = (MockServer::start().await, MockProvider::start().await);
    server.put_file("/alice/a.txt", "content");
    let protection = Protection {
        servers: vec![provider.issuer()],
        realm: server.root(),
        ..Protection::default()
    };
    server.set(|s| s.protected = Some(protection));
    provider.set(|s| s.realm = Some(server.root()));
    let (logins, _directory) = logins();
    let user = User::default();
    let login = user
        .logs_in(client(&provider), &logins, false)
        .await
        .unwrap();
    let root = Url::parse(&server.root()).unwrap();
    let access = Arc::new(Access::new(login, None));
    let storage = Storage::open(root, Some(access), Options::default()).await;
    let a = StoragePath::parse("/a.txt").unwrap();
    let read = storage.unwrap().read_range(&a, 0, 100).await.unwrap();
    assert_eq!(read.data, b"content");
    let exchanged = provider.requests().pop().unwrap();
    let id_token = "urn:ietf:params:oauth:token-type:id_token";
    assert_eq!(exchanged["subject_token_type"], id_token);
    let access = claims(&server.tokens()[0]).unwrap();
    assert_eq!(access["sub"], ALICE);
}
