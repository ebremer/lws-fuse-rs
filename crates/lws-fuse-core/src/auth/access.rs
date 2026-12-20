//! Exchanging a credential for access tokens.
//!
//! `lws-client` does the exchange, and checks that the authorization server is one that the storage has
//! named, and that a token is for this storage. What is here sees to it that a filesystem, which makes
//! very many requests, does not ask for a token with each of them.

use std::collections::{HashMap, HashSet};
use std::num::NonZeroUsize;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lru::LruCache;
use lws_client::auth::{
    Authenticator, BoxFuture, CredentialContext, CredentialProvider, RequestParts, ResponseParts,
    TokenExchangeAuthenticator,
};
use lws_client::headers::{AuthChallenge, parse_www_authenticate};
use lws_client::{Error, Url};
use reqwest::header::{AUTHORIZATION, HeaderValue, WWW_AUTHENTICATE};
use tracing::{info, warn};

use super::{MARGIN, Recipients, expires_within, refused, same_issuer};

/// A token that is refused sooner than this after it was issued has not expired: the user is not
/// permitted to do this. Another token would not change that.
const NEW: Duration = Duration::from_secs(10);
/// How long to leave an authorization server alone after it has failed.
const PAUSE: Duration = Duration::from_secs(10);
/// For how many URLs to remember which token they take.
const MOST_URLS: NonZeroUsize = NonZeroUsize::new(4096).expect("not zero");
/// How many different failures to report. After that, all of them can be reported once more.
const MOST_REPORTS: usize = 100;

/// Signs in with a credential wherever the storage asks for that.
pub struct Access {
    exchange: TokenExchangeAuthenticator,
    /// Those that may have the credential, if it is one that they could use themselves.
    recipients: Option<Arc<Recipients>>,
    known: Mutex<Known>,
}

/// What was learned from the challenges of the storage.
struct Known {
    /// The latest token for each realm, by the origin that has named the realm. Any server can name any
    /// realm, and must not get a token for another one in that way.
    tokens: HashMap<(String, String), Token>,
    /// The realm that a URL is in, as its `401` has said. A realm's name need not tell which URLs are in
    /// it. Where it does, this is not needed.
    realms: LruCache<Url, String>,
    /// The last failure to get a token, where, and when.
    failure: Option<(String, Instant, String)>,
    reported: HashSet<String>,
}

struct Token {
    header: HeaderValue,
    since: Instant,
}

impl Access {
    /// Signs in with these `credentials`: at any authorization server that the storage names, or `only`
    /// at this one.
    pub fn new(credentials: impl CredentialProvider + 'static, only: Option<Url>) -> Self {
        let mut exchange = TokenExchangeAuthenticator::builder(credentials);
        if let Some(only) = only {
            exchange = exchange.authorization_server_filter(move |server, _| {
                same_issuer(server.as_str(), only.as_str())
            });
        }
        Self::with(exchange.build(), None)
    }

    /// Signs in with `credentials` that any authorization server which gets them could use itself, as ID
    /// tokens and SAML assertions are. So they go to those `recipients` that have had them already, or to
    /// the first that a storage names, if none has yet. Or `only` to this one, which then has had them,
    /// too.
    pub fn confined(
        credentials: impl CredentialProvider + 'static,
        only: Option<Url>,
        recipients: Recipients,
    ) -> Self {
        let recipients = Arc::new(recipients);
        let confined = Confined {
            credentials,
            recipients: recipients.clone(),
            only: only.clone(),
        };
        let mut exchange = TokenExchangeAuthenticator::builder(confined);
        let chosen = recipients.clone();
        // Among those that a storage names, the one that has had them. The credentials see to it that
        // no other gets them, also if somebody else gave them to another one meanwhile.
        exchange = exchange.authorization_server_filter(move |server, _| match &only {
            Some(only) => same_issuer(server.as_str(), only.as_str()),
            None => chosen.may_have(server),
        });
        Self::with(exchange.build(), Some(recipients))
    }

    fn with(exchange: TokenExchangeAuthenticator, recipients: Option<Arc<Recipients>>) -> Self {
        Self {
            exchange,
            recipients,
            known: Mutex::new(Known {
                tokens: HashMap::new(),
                realms: LruCache::new(MOST_URLS),
                failure: None,
                reported: HashSet::new(),
            }),
        }
    }

    fn known(&self) -> MutexGuard<'_, Known> {
        self.known.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Adds the token that this URL has asked for before, if there is none yet.
    fn add_known(&self, request: &mut RequestParts) {
        if !request.headers.contains_key(AUTHORIZATION) {
            if let Some(header) = self.known().token_for(&request.url) {
                request.headers.insert(AUTHORIZATION, header);
            }
        }
    }

    /// Gets a token as the first of the `challenges` says that can be followed.
    async fn follow(
        &self,
        challenges: Vec<AuthChallenge>,
        request: &RequestParts,
        response: &ResponseParts,
    ) -> lws_client::Result<bool> {
        let sent = request.headers.get(AUTHORIZATION);
        let mut failure = None;
        for challenge in challenges {
            let realm = challenge.realm().map(str::to_owned);
            let realm = realm.unwrap_or_else(|| origin(&request.url));
            {
                let mut known = self.known();
                if known.is_new(&request.url, &realm, sent) {
                    return Ok(false);
                }
                if known.has_another(&request.url, &realm, sent) {
                    known.realms.put(request.url.clone(), realm);
                    return Ok(true);
                }
            }
            let mut alone = response.clone();
            alone.headers.insert(WWW_AUTHENTICATE, written(&challenge)?);
            match self.exchange.handle_challenge(request, &alone).await {
                Ok(true) => {
                    let mut known = self.known();
                    known.failure = None;
                    known.realms.put(request.url.clone(), realm);
                    return Ok(true);
                }
                Ok(false) => {}
                Err(e) => failure = failure.or(Some(e)),
            }
        }
        failure.map_or(Ok(false), Err)
    }
}

impl Access {
    /// What went wrong. If the credentials were not given to a server, that is why.
    fn reason(&self, error: &Error) -> String {
        let recipients = self.recipients.as_ref();
        let passed_over = error.to_string().contains("rejected by policy");
        let why = recipients.filter(|_| passed_over).and_then(|r| r.why_not());
        why.unwrap_or_else(|| reason(error))
    }
}

impl Known {
    fn token(&self, url: &Url, realm: &str) -> Option<&Token> {
        self.tokens.get(&(origin(url), realm.to_owned()))
    }

    /// Whether what was `sent` is a token for this realm that has only just been issued.
    fn is_new(&self, url: &Url, realm: &str, sent: Option<&HeaderValue>) -> bool {
        let token = self.token(url, realm);
        token.is_some_and(|t| sent == Some(&t.header) && t.since.elapsed() < NEW)
    }

    /// Whether there is a token for this realm, which is not the one that was `sent`.
    fn has_another(&self, url: &Url, realm: &str, sent: Option<&HeaderValue>) -> bool {
        let token = self.token(url, realm);
        token.is_some_and(|t| sent != Some(&t.header) && t.is_valid())
    }

    /// The token that this URL has asked for before.
    fn token_for(&mut self, url: &Url) -> Option<HeaderValue> {
        let realm = self.realms.get(url)?.clone();
        let token = self.token(url, &realm)?;
        token.is_valid().then(|| token.header.clone())
    }

    /// Notes the token that a request for `url` is sent with, after it was refused without.
    fn keep(&mut self, url: &Url, header: &HeaderValue) {
        let Some(realm) = self.realms.get(url).cloned() else {
            return;
        };
        let before = self.token(url, &realm);
        if before.is_some_and(|t| t.header == *header) {
            return;
        }
        if before.is_none() {
            info!("Signed in to {realm}");
        }
        let (header, since) = (header.clone(), Instant::now());
        let token = Token { header, since };
        self.tokens.insert((origin(url), realm), token);
    }

    /// Notes a failure, and whether it is one that has not been reported yet.
    fn fail(&mut self, origin: String, reason: &str) -> bool {
        self.failure = Some((origin, Instant::now(), reason.to_owned()));
        if self.reported.len() >= MOST_REPORTS {
            self.reported.clear();
        }
        self.reported.insert(reason.to_owned())
    }

    /// Why no token could be got for this origin a moment ago.
    fn recent_failure(&self, origin: &str) -> Option<&str> {
        let (failed, at, reason) = self.failure.as_ref()?;
        (failed == origin && at.elapsed() < PAUSE).then_some(reason)
    }
}

impl Token {
    /// Whether it will not expire before long.
    fn is_valid(&self) -> bool {
        let token = self.header.to_str().ok();
        let token = token.and_then(|header| header.strip_prefix("Bearer "));
        token.is_some_and(|token| !expires_within(token, MARGIN))
    }
}

impl Authenticator for Access {
    fn authorize<'a>(
        &'a self,
        request: &'a mut RequestParts,
    ) -> BoxFuture<'a, lws_client::Result<()>> {
        Box::pin(async move {
            self.exchange.authorize(request).await?;
            self.add_known(request);
            Ok(())
        })
    }

    fn handle_challenge<'a>(
        &'a self,
        request: &'a RequestParts,
        response: &'a ResponseParts,
    ) -> BoxFuture<'a, lws_client::Result<bool>> {
        Box::pin(async move {
            let challenges = challenges(response);
            let origin = origin(&request.url);
            if challenges.is_empty() {
                let reason = format!(
                    "{origin} wants to know who you are, but names no authorization server to sign in at"
                );
                if self.known().fail(origin, &reason) {
                    warn!("{reason}");
                }
                return Ok(false);
            }
            let scope = |c: &AuthChallenge| c.error() == Some("insufficient_scope");
            if challenges.iter().any(scope) {
                return Ok(false); // another token would permit no more
            }
            if let Some(reason) = self.known().recent_failure(&origin) {
                return Err(refused(reason));
            }
            let followed = self.follow(challenges, request, response).await;
            followed.map_err(|e| {
                let reason = self.reason(&e);
                if self.known().fail(origin.clone(), &reason) {
                    warn!("Cannot sign in to {origin}: {reason}");
                }
                refused(reason)
            })
        })
    }

    fn authorize_retry<'a>(
        &'a self,
        request: &'a mut RequestParts,
    ) -> BoxFuture<'a, lws_client::Result<()>> {
        Box::pin(async move {
            self.exchange.authorize_retry(request).await?;
            self.add_known(request);
            if let Some(header) = request.headers.get(AUTHORIZATION) {
                self.known().keep(&request.url, header);
            }
            Ok(())
        })
    }
}

/// Credentials that only some authorization servers get.
struct Confined<C> {
    credentials: C,
    recipients: Arc<Recipients>,
    /// The one that the user has named.
    only: Option<Url>,
}

impl<C: CredentialProvider> CredentialProvider for Confined<C> {
    fn token_type(&self) -> &str {
        self.credentials.token_type()
    }

    fn subject_token<'a>(
        &'a self,
        context: &'a CredentialContext,
    ) -> BoxFuture<'a, lws_client::Result<String>> {
        Box::pin(async move {
            let server = &context.issuer;
            let only = self.only.as_ref();
            let approved = only.is_some_and(|only| same_issuer(server, only.as_str()));
            let given = self.recipients.give(server, approved).await;
            given.map_err(refused)?;
            self.credentials.subject_token(context).await
        })
    }
}

/// The challenges that can be followed. One of the drafts before 19 October 2026 only counts if there is
/// no other.
fn challenges(response: &ResponseParts) -> Vec<AuthChallenge> {
    let values = response.headers.get_all(WWW_AUTHENTICATE).iter();
    let values = values.filter_map(|value| value.to_str().ok());
    let bearer = parse_www_authenticate(values).into_iter();
    let bearer = bearer.filter(AuthChallenge::is_bearer);
    let (mut current, mut earlier): (Vec<_>, Vec<_>) =
        bearer.partition(|challenge| challenge.resource_metadata().is_some());
    earlier.retain(|c| c.as_uri().is_some() && c.realm().is_some());
    if current.is_empty() {
        current = earlier;
    }
    current
}

/// A challenge as it is written in a header.
fn written(challenge: &AuthChallenge) -> lws_client::Result<HeaderValue> {
    let parameters = challenge.params.iter().map(|(name, value)| {
        let value = value.replace('\\', r"\\").replace('"', r#"\""#);
        format!("{name}=\"{value}\"")
    });
    let parameters: Vec<_> = parameters.collect();
    let header = format!("{} {}", challenge.scheme, parameters.join(", "));
    HeaderValue::try_from(header).map_err(|_| refused("the server's challenge cannot be read"))
}

/// What went wrong, with what the authorization server has to say about it.
fn reason(error: &Error) -> String {
    match error {
        Error::Authentication {
            message,
            error_description: Some(description),
            ..
        } => format!("{message}: {description}"),
        Error::Authentication { message, .. } => message.clone(),
        other => other.to_string(),
    }
}

fn origin(url: &Url) -> String {
    url.origin().ascii_serialization()
}

#[cfg(test)]
mod tests {
    use super::*;
    use reqwest::StatusCode;

    fn response(challenges: &[&str]) -> ResponseParts {
        let mut headers = reqwest::header::HeaderMap::new();
        for challenge in challenges {
            headers.append(WWW_AUTHENTICATE, challenge.parse().unwrap());
        }
        ResponseParts {
            status: StatusCode::UNAUTHORIZED,
            url: Url::parse("https://s.example/a").unwrap(),
            headers,
        }
    }

    /// For what is here, only the memory of the tokens matters.
    fn remembering() -> Access {
        let key = lws_client::crypto::SigningKey::generate_p256().unwrap();
        Access::new(super::super::SelfIssued::did_key(key), None)
    }

    fn url(u: &str) -> Url {
        Url::parse(u).unwrap()
    }

    #[test]
    fn a_token_is_only_known_where_it_was_asked_for() {
        let access = remembering();
        let mut known = access.known();
        let (a, b) = (url("https://s.example/a"), url("https://s.example/b"));
        let elsewhere = url("https://evil.example/a");
        let header = HeaderValue::from_static("Bearer x.e30.y");
        for url in [&a, &elsewhere] {
            known.realms.put(url.clone(), "realm".into());
        }
        known.keep(&a, &header);
        assert_eq!(known.token_for(&a), Some(header.clone()));
        assert_eq!(known.token_for(&b), None, "which has not said where it is");
        assert!(known.has_another(&b, "realm", None));
        assert!(!known.has_another(&b, "realm", Some(&header)));
        assert!(!known.has_another(&b, "other", None));
        assert_eq!(known.token_for(&elsewhere), None);
        assert!(!known.has_another(&elsewhere, "realm", None));
    }

    #[test]
    fn only_a_token_that_has_just_been_issued_is_taken_for_not_permitted() {
        let access = remembering();
        let mut known = access.known();
        let a = url("https://s.example/a");
        let header = HeaderValue::from_static("Bearer x.e30.y");
        known.realms.put(a.clone(), "realm".into());
        known.keep(&a, &header);
        assert!(known.is_new(&a, "realm", Some(&header)));
        assert!(!known.is_new(&a, "realm", None));
        let (since, token) = (NEW * 2, known.tokens.values_mut().next().unwrap());
        // A computer that was started a moment ago has no time before that.
        if let Some(earlier) = token.since.checked_sub(since) {
            token.since = earlier;
            known.keep(&a, &header); // sent again, which does not make it new
            assert!(!known.is_new(&a, "realm", Some(&header)));
        }
    }

    #[test]
    fn a_failure_is_reported_once_and_remembered_for_a_while() {
        let access = remembering();
        let mut known = access.known();
        let origin = || "https://s.example".to_owned();
        assert!(known.fail(origin(), "why"));
        assert!(!known.fail(origin(), "why"));
        assert!(known.fail(origin(), "another reason"));
        assert_eq!(known.recent_failure(&origin()), Some("another reason"));
        assert_eq!(known.recent_failure("https://other.example"), None);
        if let Some((_, at, _)) = &mut known.failure {
            if let Some(earlier) = at.checked_sub(PAUSE * 2) {
                *at = earlier;
                assert_eq!(known.recent_failure(&origin()), None);
            }
        }
        for i in 0..MOST_REPORTS * 2 {
            known.fail(origin(), &i.to_string());
        }
        assert!(known.reported.len() <= MOST_REPORTS);
    }

    #[test]
    fn a_challenge_of_an_earlier_draft_only_counts_if_there_is_no_other() {
        let earlier = r#"Bearer as_uri="https://as.example", realm="https://s.example/""#;
        let current = r#"Bearer realm="urn:x", resource_metadata="/m""#;
        let found = challenges(&response(&[earlier, r#"Basic realm="x""#, current]));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].resource_metadata(), Some("/m"));
        let found = challenges(&response(&[earlier, "Bearer"]));
        assert_eq!(found.len(), 1);
        assert_eq!(found[0].as_uri(), Some("https://as.example"));
        assert!(challenges(&response(&["Bearer", r#"Digest realm="x""#])).is_empty());
    }

    #[test]
    fn a_challenge_stays_the_same_when_it_is_written_again() {
        let odd =
            r#"Bearer realm="a \"b\" \\ c, d", resource_metadata="https://s.example/m?x=1,2""#;
        let found = challenges(&response(&[odd]));
        let again = written(&found[0]).unwrap();
        let again = challenges(&response(&[again.to_str().unwrap()]));
        assert_eq!(again, found);
        assert_eq!(found[0].realm(), Some(r#"a "b" \ c, d"#));
    }
}
