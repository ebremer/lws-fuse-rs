//! What an OpenID provider says about itself, and asking it for tokens.

use std::fmt;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use form_urlencoded::Serializer;
use lws_client::Url;
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use serde_json::Value;

use super::Client;
use crate::auth::{is_secure, same_issuer};
use crate::{Error, ErrorKind, Result};

/// How long the provider may take to answer.
const TIMEOUT: Duration = Duration::from_secs(30);
const JSON: &str = "application/json";

/// A provider, as its configuration describes it.
pub(super) struct Provider {
    http: reqwest::Client,
    /// Where users log in, if they can do that with a browser.
    pub authorization_endpoint: Option<Url>,
    token_endpoint: Url,
    /// It promises to say who it is when it sends the user back (RFC 9207).
    pub names_itself: bool,
}

/// What the provider has issued.
#[derive(Default)]
pub(super) struct Tokens {
    /// Says who the user is. This is what is exchanged for access to a storage.
    pub id_token: Option<String>,
    /// For the next ID token.
    pub refresh_token: Option<String>,
}

/// Why there are no tokens.
#[derive(Debug)]
pub(super) enum Failure {
    /// What the tokens were asked for with is not valid any more.
    Spent(String),
    Other(String),
}

impl fmt::Display for Failure {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        let (Self::Spent(why) | Self::Other(why)) = self;
        f.write_str(why)
    }
}

impl Provider {
    /// Reads the configuration of the client's provider.
    ///
    /// # Errors
    /// If it is the configuration of another, which the tokens must not be sent to.
    pub async fn find(client: &Client) -> Result<Self> {
        let issuer = &client.issuer;
        let invalid = |why: String| {
            let message = format!("cannot log in at {issuer}: {why}");
            Error::new(ErrorKind::Invalid, message)
        };
        let failed = |why: String| {
            let message = format!("cannot log in at {issuer}: {why}");
            Error::new(ErrorKind::Forbidden, message)
        };
        let base = issuer.strip_suffix('/').unwrap_or(issuer);
        let url = Url::parse(&format!("{base}/.well-known/openid-configuration"));
        let url = url.map_err(|e| invalid(format!("that is no URL ({e})")))?;
        let secure = |url: Url, what: &str| {
            let checked = is_secure(&url).then_some(url.clone());
            checked.ok_or_else(|| invalid(format!("{what} {url} is not an https URL")))
        };
        let url = secure(url, "its configuration")?;
        // It must not lead the tokens anywhere else.
        let redirects = reqwest::redirect::Policy::none();
        let http = reqwest::Client::builder()
            .redirect(redirects)
            .timeout(TIMEOUT)
            .user_agent(concat!("lws-fuse/", env!("CARGO_PKG_VERSION")));
        let http = http.build().map_err(|e| failed(e.to_string()))?;

        let answer = http.get(url.clone()).header(ACCEPT, JSON).send().await;
        let answer = answer.map_err(|e| failed(causes(&e)))?;
        if !answer.status().is_success() {
            return Err(failed(format!("{url} answers {}", answer.status())));
        }
        let body = answer.bytes().await.map_err(|e| failed(causes(&e)))?;
        let found = serde_json::from_slice::<Value>(&body);
        let found = found.map_err(|e| failed(format!("{url} is no JSON document ({e})")))?;
        let text = |name: &str| found.get(name).and_then(Value::as_str);
        let named = text("issuer").unwrap_or_default();
        if !same_issuer(named, issuer) {
            return Err(invalid(format!(
                "{url} is about {named:?}, which is another provider"
            )));
        }
        let endpoint = |name: &str| {
            let endpoint = text(name).map(Url::parse).transpose();
            let endpoint = endpoint.map_err(|e| invalid(format!("its {name} is no URL ({e})")));
            endpoint?.map(|url| secure(url, "its")).transpose()
        };
        let promise = "authorization_response_iss_parameter_supported";
        let token_endpoint = endpoint("token_endpoint")?;
        Ok(Self {
            authorization_endpoint: endpoint("authorization_endpoint")?,
            token_endpoint: token_endpoint
                .ok_or_else(|| invalid(format!("{url} names no token_endpoint")))?,
            names_itself: found.get(promise).and_then(Value::as_bool) == Some(true),
            http,
        })
    }

    /// Asks for tokens, with what is in `form`.
    pub async fn tokens(
        &self,
        client: &Client,
        form: &[(&str, &str)],
    ) -> std::result::Result<Tokens, Failure> {
        let mut request = self.http.post(self.token_endpoint.clone());
        let mut id = None;
        match &client.secret {
            Some(secret) => {
                let encoded = |s: &str| form_urlencoded::byte_serialize(s.as_bytes()).collect();
                let (id, secret): (String, String) = (encoded(&client.id), encoded(secret));
                let credentials = STANDARD.encode(format!("{id}:{secret}"));
                request = request.header(AUTHORIZATION, format!("Basic {credentials}"));
            }
            None => id = Some(("client_id", client.id.as_str())),
        }
        let body = Serializer::new(String::new())
            .extend_pairs(form)
            .extend_pairs(id)
            .finish();
        let other = |why: String| Failure::Other(format!("{}: {why}", self.token_endpoint));
        let answer = request
            .header(CONTENT_TYPE, "application/x-www-form-urlencoded")
            .header(ACCEPT, JSON)
            .body(body)
            .send()
            .await
            .map_err(|e| other(causes(&e)))?;
        let status = answer.status();
        let body = answer.bytes().await.map_err(|e| other(causes(&e)))?;
        let found: Value = serde_json::from_slice(&body).unwrap_or_default();
        let text = |name: &str| found.get(name).and_then(Value::as_str);
        if !status.is_success() {
            let error = text("error");
            let mut why = error.map_or_else(|| status.to_string(), str::to_owned);
            if let Some(description) = text("error_description") {
                why = format!("{why}: {description}");
            }
            return Err(match error {
                Some("invalid_grant") => Failure::Spent(why),
                _ => other(why),
            });
        }
        if !found.is_object() {
            return Err(other("the answer is no JSON document".into()));
        }
        Ok(Tokens {
            id_token: text("id_token").map(str::to_owned),
            refresh_token: text("refresh_token").map(str::to_owned),
        })
    }
}

/// An error with what has caused it, since the first of them only says that a request has failed.
fn causes(error: &dyn std::error::Error) -> String {
    let mut message = error.to_string();
    let mut cause = error.source();
    while let Some(error) = cause {
        message = format!("{message}: {error}");
        cause = error.source();
    }
    message
}
