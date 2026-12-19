//! An OpenID provider, which is also an authorization server for LWS storages.
//!
//! - `/.well-known/openid-configuration` and `/.well-known/lws-configuration` describe it;
//! - `/authorize` logs `alice` in without asking, and sends the browser back with a code;
//! - `/token` takes such a code, with the PKCE verifier, or a refresh token, which it replaces each time,
//!   and issues an ID token. It also exchanges credentials for access tokens to a storage.
//!
//! Its tokens have no valid signature, which clients cannot check anyway.

use std::collections::HashMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use bytes::Bytes;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{AUTHORIZATION, CONTENT_TYPE, LOCATION};
use hyper::service::service_fn;
use hyper::{Request, Response};
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use sha2::{Digest, Sha256};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

/// The client that the provider knows.
pub const CLIENT: &str = "https://app.example/lws-fuse";
/// Who logs in.
pub const ALICE: &str = "https://id.example/alice";
const TYPE: &str = "urn:ietf:params:oauth:token-type:";

/// How the provider behaves.
#[derive(Debug, Clone)]
pub struct ProviderSettings {
    /// The `issuer` that the OpenID configuration claims; its own URL when `None`.
    pub openid_issuer: Option<String>,
    /// The `issuer` that the LWS configuration claims; its own URL when `None`.
    pub lws_issuer: Option<String>,
    /// The `authorization_endpoint` that it names; its own when `None`.
    pub authorization_endpoint: Option<String>,
    /// Promise to send `iss` with the code (RFC 9207), and do so.
    pub names_itself: bool,
    /// The `iss` to send in any case.
    pub claimed_iss: Option<String>,
    /// Answer logins with this error, and this description.
    pub login_error: Option<(String, String)>,
    /// How long ID tokens and access tokens are valid.
    pub lifetime: Duration,
    /// Issue no ID token when a token is refreshed.
    pub no_id_token_on_refresh: bool,
    /// Keep a refresh token valid, instead of replacing it.
    pub same_refresh_token: bool,
    /// Issue no refresh token at all.
    pub no_refresh_token: bool,
    /// What to change in the claims of ID tokens; a null takes one away.
    pub id_claims: Value,
    /// The `alg` in the header of ID tokens.
    pub id_algorithm: &'static str,
    /// The secret that the client has to show.
    pub secret: Option<String>,
    /// The last parts of the `subject_token_types_supported`.
    pub credentials: Vec<&'static str>,
    /// The `subject_identifier_types_supported`.
    pub identifiers: Vec<&'static str>,
    /// The realm that resources are in, which access tokens are for. Their own URL when `None`.
    pub realm: Option<String>,
    /// Answer requests for tokens with this status, and this error.
    pub token_error: Option<(u16, &'static str)>,
    /// Send requests for tokens on to this URL, with their content.
    pub token_redirect: Option<String>,
    /// Wait this long before answering a request for a token.
    pub delay: Duration,
}

impl Default for ProviderSettings {
    fn default() -> Self {
        Self {
            openid_issuer: None,
            lws_issuer: None,
            authorization_endpoint: None,
            names_itself: false,
            claimed_iss: None,
            login_error: None,
            lifetime: Duration::from_secs(300),
            no_id_token_on_refresh: false,
            same_refresh_token: false,
            no_refresh_token: false,
            id_claims: json!({}),
            id_algorithm: "ES256",
            secret: None,
            credentials: vec!["id_token", "jwt", "saml2"],
            identifiers: vec!["https", "did:key"],
            realm: None,
            token_error: None,
            token_redirect: None,
            delay: Duration::ZERO,
        }
    }
}

#[derive(Debug, Default)]
struct State {
    settings: ProviderSettings,
    /// The challenge of each code that can still be used, and where to it was sent.
    codes: HashMap<String, (String, String)>,
    /// The refresh token that is valid.
    refresh_token: Option<String>,
    issued: u64,
    requests: Vec<HashMap<String, String>>,
    logins: Vec<HashMap<String, String>>,
}

/// A running provider. It stops when this is dropped.
#[derive(Debug)]
pub struct MockProvider {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for MockProvider {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockProvider {
    /// Starts a provider on a free port.
    pub async fn start() -> Self {
        Self::start_on(0).await.expect("a free loopback port")
    }

    /// Starts a provider on `port`.
    pub async fn start_on(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let state = state.clone();
                        async move { answer(request, address, &state).await }
                    });
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
                while connections.try_join_next().is_some() {}
            }
        });
        Ok(Self {
            address,
            state,
            task,
        })
    }

    /// Its URL, such as `http://127.0.0.1:1234`.
    pub fn issuer(&self) -> String {
        format!("http://{}", self.address)
    }

    /// Changes how it behaves.
    pub fn set(&self, change: impl FnOnce(&mut ProviderSettings)) {
        change(&mut self.state().settings);
    }

    /// A refresh token that it accepts, in the place of the one before.
    pub fn new_refresh_token(&self) -> String {
        self.state().new_refresh_token()
    }

    /// The refresh token that it accepts now.
    pub fn refresh_token(&self) -> Option<String> {
        self.state().refresh_token.clone()
    }

    /// What was sent to the token endpoint, request by request, and the `Authorization` under that name.
    pub fn requests(&self) -> Vec<HashMap<String, String>> {
        self.state().requests.clone()
    }

    /// How often something was asked for with this grant: the last part of `grant_type`.
    pub fn count(&self, grant: &str) -> usize {
        let state = self.state();
        let asked = state.requests.iter().filter_map(|r| r.get("grant_type"));
        asked.filter(|g| g.ends_with(grant)).count()
    }

    /// The parameters that browsers came with to log in.
    pub fn logins(&self) -> Vec<HashMap<String, String>> {
        self.state().logins.clone()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}

fn parameters(encoded: &[u8]) -> HashMap<String, String> {
    form_urlencoded::parse(encoded).into_owned().collect()
}

/// A token with these claims, which looks as if it was signed.
pub fn token(algorithm: &str, claims: &Value) -> String {
    let encode = |part: &str| URL_SAFE_NO_PAD.encode(part);
    let header = json!({"alg": algorithm, "typ": "JWT", "kid": "k"}).to_string();
    let signature = if algorithm == "none" { "" } else { "signature" };
    format!(
        "{}.{}.{}",
        encode(&header),
        encode(&claims.to_string()),
        encode(signature)
    )
}

/// What a token says, if it is one.
pub fn claims(token: &str) -> Option<Value> {
    let payload = URL_SAFE_NO_PAD.decode(token.split('.').nth(1)?).ok()?;
    serde_json::from_slice(&payload).ok()
}

/// Seconds since 1970.
pub fn now() -> u64 {
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    now.unwrap_or_default().as_secs()
}

async fn answer(
    request: Request<Incoming>,
    address: SocketAddr,
    state: &Mutex<State>,
) -> io::Result<Response<Full<Bytes>>> {
    let (request, body) = request.into_parts();
    let here = format!("http://{address}");
    let json = |status: u16, body: Value| {
        let response = Response::builder().status(status);
        let response = response.header(CONTENT_TYPE, "application/json");
        Ok(response.body(body.to_string().into()).expect("a response"))
    };
    match request.uri.path() {
        "/.well-known/openid-configuration" => {
            let settings = lock(state).settings.clone();
            let login = settings.authorization_endpoint;
            let mut found = json!({
                "issuer": settings.openid_issuer.unwrap_or_else(|| here.clone()),
                "token_endpoint": format!("{here}/token"),
                "authorization_endpoint": login.unwrap_or_else(|| format!("{here}/authorize")),
            });
            if settings.names_itself {
                found["authorization_response_iss_parameter_supported"] = true.into();
            }
            json(200, found)
        }
        "/.well-known/lws-configuration" => {
            let settings = lock(state).settings.clone();
            let types = settings.credentials.iter().map(|t| format!("{TYPE}{t}"));
            let found = json!({
                "issuer": settings.lws_issuer.unwrap_or_else(|| here.clone()),
                "token_endpoint": format!("{here}/token"),
                "grant_types_supported": ["urn:ietf:params:oauth:grant-type:token-exchange"],
                "subject_token_types_supported": types.collect::<Vec<_>>(),
                "subject_identifier_types_supported": settings.identifiers,
            });
            json(200, found)
        }
        "/authorize" => {
            let query = parameters(request.uri.query().unwrap_or_default().as_bytes());
            let back = lock(state).authorize(query, &here);
            let response = Response::builder().status(302).header(LOCATION, back);
            Ok(response.body(Full::default()).expect("a response"))
        }
        "/token" => {
            let body = body.collect().await.map_err(io::Error::other)?.to_bytes();
            let mut form = parameters(&body);
            if let Some(header) = request.headers.get(AUTHORIZATION) {
                let header = header.to_str().unwrap_or_default().to_owned();
                form.insert("Authorization".into(), header);
            }
            let settings = lock(state).settings.clone();
            tokio::time::sleep(settings.delay).await;
            if let Some(elsewhere) = settings.token_redirect {
                let response = Response::builder().status(307);
                let response = response.header(LOCATION, elsewhere);
                return Ok(response.body(Full::default()).expect("a response"));
            }
            let mut state = lock(state);
            state.requests.push(form.clone());
            match state.issue(&form, &here) {
                Ok(tokens) => json(200, tokens),
                Err((status, error)) => {
                    let why = format!("{error} on purpose");
                    json(status, json!({"error": error, "error_description": why}))
                }
            }
        }
        _ => json(404, json!({})),
    }
}

impl State {
    fn next(&mut self, what: &str) -> String {
        self.issued += 1;
        format!("{what}-{}", self.issued)
    }

    fn new_refresh_token(&mut self) -> String {
        let token = self.next("refresh");
        self.refresh_token = Some(token.clone());
        token
    }

    /// Logs somebody in, and returns where to send them.
    fn authorize(&mut self, query: HashMap<String, String>, here: &str) -> String {
        let get = |name: &str| query.get(name).cloned().unwrap_or_default();
        let redirect = get("redirect_uri");
        let mut answer = vec![("state", get("state"))];
        let right = get("response_type") == "code"
            && get("client_id") == CLIENT
            && get("code_challenge_method") == "S256"
            && redirect.starts_with("http://127.0.0.1:");
        if let Some((error, why)) = self.settings.login_error.clone() {
            answer.extend([("error", error), ("error_description", why)]);
        } else if !right {
            answer.push(("error", "invalid_request".into()));
        } else {
            let code = self.next("code");
            let login = (get("code_challenge"), redirect.clone());
            self.codes.insert(code.clone(), login);
            answer.push(("code", code));
        }
        let named = self.settings.names_itself.then(|| here.to_owned());
        if let Some(iss) = self.settings.claimed_iss.clone().or(named) {
            answer.push(("iss", iss));
        }
        self.logins.push(query);
        let mut back = form_urlencoded::Serializer::new(String::new());
        format!("{redirect}?{}", back.extend_pairs(answer).finish())
    }

    fn issue(
        &mut self,
        form: &HashMap<String, String>,
        here: &str,
    ) -> Result<Value, (u16, &'static str)> {
        if let Some(error) = self.settings.token_error {
            return Err(error);
        }
        let get = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
        if get("grant_type").ends_with("token-exchange") {
            return self.exchange(form, here);
        }
        let shown = match &self.settings.secret {
            None => get("client_id") == CLIENT,
            Some(secret) => {
                let encode = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect();
                let (id, secret): (String, String) = (encode(CLIENT), encode(secret));
                let both =
                    base64::engine::general_purpose::STANDARD.encode(format!("{id}:{secret}"));
                get("Authorization") == format!("Basic {both}")
            }
        };
        if !shown {
            return Err((401, "invalid_client"));
        }
        let refreshed = get("grant_type") == "refresh_token";
        let valid = match get("grant_type") {
            "authorization_code" => {
                let login = self.codes.remove(get("code"));
                let digest = Sha256::digest(get("code_verifier"));
                let challenge = URL_SAFE_NO_PAD.encode(digest);
                login == Some((challenge, get("redirect_uri").to_owned()))
            }
            "refresh_token" => self.refresh_token.as_deref() == Some(get("refresh_token")),
            _ => return Err((400, "unsupported_grant_type")),
        };
        if !valid {
            return Err((400, "invalid_grant"));
        }
        let mut answer = json!({"access_token": "for-the-provider", "token_type": "Bearer"});
        if !(refreshed && self.settings.no_id_token_on_refresh) {
            answer["id_token"] = self.id_token(here).into();
        }
        if !self.settings.no_refresh_token && !(refreshed && self.settings.same_refresh_token) {
            answer["refresh_token"] = self.new_refresh_token().into();
        }
        Ok(answer)
    }

    fn id_token(&self, here: &str) -> String {
        let expires = now() + self.settings.lifetime.as_secs();
        let mut claims = json!({
            "iss": here, "sub": ALICE, "aud": [CLIENT], "azp": CLIENT,
            "iat": now(), "exp": expires,
        });
        for (name, value) in self.settings.id_claims.as_object().into_iter().flatten() {
            claims[name] = value.clone();
        }
        token(self.settings.id_algorithm, &claims)
    }

    /// Issues an access token, for the realm of the resource that is asked for.
    fn exchange(
        &mut self,
        form: &HashMap<String, String>,
        here: &str,
    ) -> Result<Value, (u16, &'static str)> {
        let get = |name: &str| form.get(name).map(String::as_str).unwrap_or_default();
        let credential = get("subject_token");
        let known = get("subject_token_type").strip_prefix(TYPE);
        let known = known.is_some_and(|t| self.settings.credentials.contains(&t));
        if !known || credential.is_empty() {
            return Err((400, "invalid_request"));
        }
        let claims = claims(credential).unwrap_or_default();
        let realm = self.settings.realm.clone();
        let realm = realm.unwrap_or_else(|| get("resource").to_owned());
        let id = self.next("access");
        let lifetime = self.settings.lifetime.as_secs();
        let access = json!({
            "iss": here, "sub": claims["sub"], "aud": [realm], "jti": id,
            "iat": now(), "exp": now() + lifetime,
        });
        Ok(json!({
            "access_token": token("ES256", &access), "token_type": "Bearer",
            "issued_token_type": format!("{TYPE}access_token"), "expires_in": lifetime,
        }))
    }
}
