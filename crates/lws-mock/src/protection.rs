//! A storage that wants access tokens, as the LWS OAuth profile has it.

use hyper::header::{AUTHORIZATION, CONTENT_TYPE, WWW_AUTHENTICATE};
use hyper::http::request::Parts;
use serde_json::{Value, json};

use crate::State;
use crate::answer::{Answer, text};
use crate::provider::{claims, now};

/// Below this, the metadata of a resource is at the path that it has itself.
const METADATA: &str = "/.well-known/oauth-protected-resource";

/// Who may use the storage.
#[derive(Debug, Clone, Default)]
pub struct Protection {
    /// The authorization servers whose tokens it accepts.
    pub servers: Vec<String>,
    /// The realm that everything in it is in, which tokens have to be for.
    pub realm: String,
    /// Let everybody read.
    pub public_read: bool,
    /// Challenges to send before its own.
    pub other_challenges: Vec<String>,
    /// The `error` in the challenge.
    pub error: Option<String>,
    /// The path of something that nobody may use, whatever token they have. They get a `401`, although a
    /// `403` would be better.
    pub forbidden: Option<String>,
    /// The tokens that are not valid any more.
    pub revoked: Vec<String>,
}

impl State {
    /// The answer to a request that may not be made, or that is for the metadata which says how it can be.
    pub fn check_access(&mut self, request: &Parts, origin: &str) -> Option<Answer> {
        let protection = self.settings.protected.clone()?;
        let path = request.uri.path();
        if let Some(resource) = path.strip_prefix(METADATA) {
            let found = json!({
                "resource": format!("{origin}{resource}"),
                "authorization_servers": protection.servers,
            });
            let answer = Answer::status(200).header(CONTENT_TYPE, "application/json");
            return Some(answer.body(found.to_string()));
        }
        let token = text(request, AUTHORIZATION).and_then(|h| h.strip_prefix("Bearer "));
        if let Some(token) = token {
            if !self.tokens.iter().any(|t| t == token) {
                self.tokens.push(token.to_owned());
            }
        }
        let public = protection.public_read && request.method.is_safe();
        let forbidden = protection.forbidden.as_deref() == Some(path);
        let valid = token.is_some_and(|token| protection.accepts(token));
        if !forbidden && (valid || (public && token.is_none())) {
            return None;
        }
        let mut answer = Answer::status(401);
        for challenge in &protection.other_challenges {
            answer = answer.header(WWW_AUTHENTICATE, challenge);
        }
        let error = protection.error.as_ref();
        let error = error
            .map(|e| format!(r#", error="{e}""#))
            .unwrap_or_default();
        let realm = &protection.realm;
        let own = format!(
            r#"Bearer realm="{realm}", resource_metadata="{origin}{METADATA}{path}"{error}"#
        );
        Some(answer.header(WWW_AUTHENTICATE, own))
    }
}

impl Protection {
    fn accepts(&self, token: &str) -> bool {
        let Some(claims) = claims(token) else {
            return false;
        };
        let issued_here = self.servers.iter().any(|s| claims["iss"] == *s);
        let audience = claims["aud"].as_array().cloned().unwrap_or_default();
        issued_here
            && audience.contains(&Value::from(self.realm.as_str()))
            && claims["exp"].as_u64().is_some_and(|exp| exp > now())
            && !self.revoked.iter().any(|r| r == token)
    }
}
