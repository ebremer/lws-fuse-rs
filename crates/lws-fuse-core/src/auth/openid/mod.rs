//! Logging in with OpenID Connect.
//!
//! The provider where the user has an account issues an ID token, which says who they are. That is the
//! credential to exchange for access to a storage. It only lasts some minutes, and then a refresh token
//! gets another one, for which nobody has to log in again.

mod browser;
mod logins;
mod provider;

use std::collections::HashSet;
use std::sync::Mutex;
use std::time::Duration;

use lws_client::Url;
use lws_client::auth::{BoxFuture, CredentialContext, CredentialProvider};
use lws_client::constants::oauth;
use lws_client::crypto::jwt;
use serde_json::Value;
use tokio::sync::Mutex as AsyncMutex;
use tracing::{info, warn};

use super::{MARGIN, claims, expires_within, refused};
use crate::{Error, ErrorKind, Result};
use provider::{Failure, Provider, Tokens};

pub use logins::Logins;

/// This program, as the provider knows it.
#[derive(Debug, Clone)]
pub struct Client {
    /// The provider's URL, as it writes it itself.
    pub issuer: String,
    /// What the provider calls this program.
    pub id: String,
    /// What this program shows that it is the client with. Most providers want none of a program that
    /// users run themselves, and could not keep it secret.
    pub secret: Option<String>,
    /// What to ask for, in the place of `openid offline_access`.
    pub scope: Option<String>,
}

/// How to have the user log in.
pub struct Browser<'a> {
    /// Shows the page at this address to the user. It is an `https` address, or one on this computer.
    pub open: &'a (dyn Fn(&Url) + Send + Sync),
    /// How long to wait for the user.
    pub patience: Duration,
}

/// A user who is logged in.
pub struct OpenId {
    client: Client,
    provider: Provider,
    /// Where the refresh token is saved.
    logins: Option<Logins>,
    session: AsyncMutex<Tokens>,
    reported: Mutex<HashSet<&'static str>>,
}

impl OpenId {
    /// Goes on with a login that was saved, or has the user log in, and saves that. If `again` is set,
    /// the user has to log in in any case, as somebody else for example.
    pub async fn log_in(
        client: Client,
        logins: Logins,
        again: bool,
        browser: &Browser<'_>,
    ) -> Result<Self> {
        let provider = Provider::find(&client).await?;
        let this = Self::new(client, provider, Some(logins), Tokens::default());
        let (issuer, name) = (&this.client.issuer, this.saved_in());
        let saved = this.logins.as_ref().filter(|_| !again);
        let is_saved = match saved {
            Some(logins) => logins.lock().await.refresh_token(&this.client).is_some(),
            None => false,
        };
        if is_saved {
            let mut session = this.session.lock().await;
            match this.renew(&mut session).await {
                Ok(()) => {
                    info!("Logged in at {issuer}, with the login saved in {name}");
                    drop(session);
                    return Ok(this);
                }
                Err(Failure::Spent(why)) => {
                    warn!("The login at {issuer} is over ({why}); please log in again");
                }
                Err(Failure::Other(why)) => {
                    let message = format!("cannot go on with the saved login at {issuer}: {why}");
                    return Err(Error::new(ErrorKind::Forbidden, message));
                }
            }
        }
        let tokens = browser::log_in(&this.client, &this.provider, browser).await?;
        match &tokens.refresh_token {
            Some(token) => {
                this.save(token).await;
                info!("Logged in at {issuer}; the login is saved in {name}");
            }
            None => warn!(
                "Logged in at {issuer}, but only for a short time, as it has issued no refresh token"
            ),
        }
        *this.session.lock().await = tokens;
        Ok(this)
    }

    /// Goes on with a login that was made elsewhere.
    pub async fn with_refresh_token(client: Client, refresh_token: String) -> Result<Self> {
        let provider = Provider::find(&client).await?;
        let session = Tokens {
            id_token: None,
            refresh_token: Some(refresh_token),
        };
        let this = Self::new(client, provider, None, session);
        // At once, so that the user learns now if it is not accepted.
        let renewed = this.renew(&mut *this.session.lock().await).await;
        renewed.map_err(|why| {
            let issuer = &this.client.issuer;
            let message = format!("{issuer} does not accept the refresh token: {why}");
            Error::new(ErrorKind::Forbidden, message)
        })?;
        Ok(this)
    }

    fn new(client: Client, provider: Provider, logins: Option<Logins>, session: Tokens) -> Self {
        Self {
            client,
            provider,
            logins,
            session: AsyncMutex::new(session),
            reported: Mutex::default(),
        }
    }

    fn saved_in(&self) -> String {
        let file = self.logins.as_ref().map(|logins| logins.file().display());
        file.map(|file| file.to_string()).unwrap_or_default()
    }

    async fn save(&self, refresh_token: &str) {
        if let Some(logins) = &self.logins {
            let saved = logins.lock().await.save(&self.client, refresh_token);
            saved.unwrap_or_else(|e| self.not_saved(&e));
        }
    }

    fn not_saved(&self, error: &std::io::Error) {
        let name = self.saved_in();
        warn!(
            "Cannot save the login in {name}, so you will have to log in again next time: {error}"
        );
    }

    /// Gets new tokens with the refresh token.
    async fn renew(&self, session: &mut Tokens) -> std::result::Result<(), Failure> {
        // Until the new one is saved. Another mount with this login would take the same, and the
        // provider may then take both for stolen.
        let locked = match &self.logins {
            Some(logins) => Some(logins.lock().await),
            None => None,
        };
        let saved = locked.as_ref().and_then(|l| l.refresh_token(&self.client));
        let token = saved.or(session.refresh_token.clone());
        let Some(token) = token else {
            let why = "there is no refresh token to get a new ID token with";
            return Err(Failure::Spent(why.into()));
        };
        let mut form = vec![("grant_type", "refresh_token"), ("refresh_token", &token)];
        if let Some(scope) = &self.client.scope {
            form.push(("scope", scope));
        }
        let tokens = self.provider.tokens(&self.client, &form).await?;
        let issued = tokens.refresh_token.filter(|issued| *issued != token);
        if let Some(issued) = &issued {
            match &locked {
                Some(locked) => {
                    let saved = locked.save(&self.client, issued);
                    saved.unwrap_or_else(|e| self.not_saved(&e));
                }
                None => self.report("rotated", || {
                    "The provider has replaced the refresh token, so the one you have cannot be used \
                     again. A login with the browser would be saved"
                        .into()
                }),
            }
        }
        session.refresh_token = Some(issued.unwrap_or(token));
        let Some(id_token) = tokens.id_token else {
            return Ok(()); // the one before may still do
        };
        let user = |token: &str| claims(token)?.get("sub").cloned();
        if let Some(before) = &session.id_token {
            if user(before) != user(&id_token) {
                let why =
                    "somebody else has logged in since; mount the storage again to go on as them";
                return Err(Failure::Other(why.into()));
            }
        }
        session.id_token = Some(id_token);
        Ok(())
    }

    /// An ID token that is valid for a while yet.
    async fn id_token(&self) -> std::result::Result<String, String> {
        let mut session = self.session.lock().await;
        let is_due = |token: &Option<String>| match token {
            Some(token) => expires_within(token, MARGIN),
            None => true,
        };
        let issuer = &self.client.issuer;
        if is_due(&session.id_token) {
            self.renew(&mut session).await.map_err(|e| match e {
                Failure::Spent(why) => {
                    format!(
                        "the login at {issuer} is over ({why}); mount the storage again to log in"
                    )
                }
                Failure::Other(why) => format!("cannot get a new ID token: {why}"),
            })?;
        }
        let Some(token) = &session.id_token else {
            return Err(format!(
                "{issuer} has issued no ID token; the scope has to include openid"
            ));
        };
        if expires_within(token, Duration::ZERO) {
            return Err(format!(
                "the ID token has expired, and {issuer} has issued no other; log in again"
            ));
        }
        self.check(token)?;
        Ok(token.clone())
    }

    /// Looks at what the LWS specification wants of an ID token. That the authorization server decides
    /// about, but if it refuses, the user should know why. It must never get one without a signature.
    fn check(&self, token: &str) -> std::result::Result<(), String> {
        let Ok((header, claims)) = jwt::decode_unverified(token) else {
            return Ok(());
        };
        let algorithm = header.get("alg").and_then(Value::as_str);
        if algorithm.is_none_or(|alg| alg.eq_ignore_ascii_case("none")) {
            return Err(format!(
                "{} has issued an ID token without a signature",
                self.client.issuer
            ));
        }
        let text = |name: &str| claims.get(name).and_then(Value::as_str);
        let is_uri = |text: &str| Url::parse(text).is_ok();
        let id = &self.client.id;
        let party = text("azp");
        if party.is_none() {
            self.report("azp", || {
                "The ID token does not say which client it was issued to (azp)".into()
            });
        }
        let party = party.unwrap_or(id);
        let audience = match claims.get("aud") {
            Some(Value::Array(several)) => several.iter().filter_map(Value::as_str).collect(),
            Some(Value::String(one)) => vec![one.as_str()],
            _ => Vec::new(),
        };
        if !audience.contains(&party) {
            self.report("aud", || {
                format!("The ID token is for {audience:?}, and not for the client {party}")
            });
        }
        if let Some(subject) = text("sub").filter(|subject| !is_uri(subject)) {
            self.report("sub", || {
                format!("The ID token calls the user {subject:?}, which is no URI")
            });
        }
        if !is_uri(id) {
            self.report("client", || format!("The client id {id:?} is no URI"));
        }
        Ok(())
    }

    /// Warns of something that the authorization server may object to, but only once.
    fn report(&self, what: &'static str, message: impl FnOnce() -> String) {
        let mut reported = self.reported.lock().unwrap_or_else(|e| e.into_inner());
        if reported.insert(what) {
            let message = message();
            if what == "rotated" {
                warn!("{message}");
            } else {
                warn!("{message}. LWS wants it otherwise, so you may be refused access");
            }
        }
    }
}

impl CredentialProvider for OpenId {
    fn token_type(&self) -> &str {
        oauth::TOKEN_TYPE_ID_TOKEN
    }

    fn subject_token<'a>(
        &'a self,
        _: &'a CredentialContext,
    ) -> BoxFuture<'a, lws_client::Result<String>> {
        Box::pin(async move { self.id_token().await.map_err(refused) })
    }
}
