//! Logging in with the user's browser.
//!
//! The browser shows the provider's own page, so this program never sees a password, and whatever the
//! provider asks for works. The provider then sends the browser on to an address on this computer, where
//! this program waits for it (RFC 8252). Nobody who finds the code that comes with that can use it: it
//! takes a secret that only this program has (PKCE, RFC 7636).

use std::collections::HashMap;
use std::time::Duration;

use base64::Engine;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use lws_client::crypto::fill_random;
use sha2::{Digest, Sha256};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;

use super::provider::{Provider, Tokens};
use super::{Browser, Client};
use crate::auth::same_issuer;
use crate::{Error, ErrorKind, Result};

/// What to ask for if the user does not say: an ID token, and a refresh token for the next one.
const SCOPE: &str = "openid offline_access";
/// A request of a browser to the local address is not longer than this.
const LONGEST: usize = 32 * 1024;
/// How long a browser may take to send its request. Some open a connection only in case they need it.
const PATIENCE: Duration = Duration::from_secs(10);

/// Has the user log in.
pub(super) async fn log_in(
    client: &Client,
    provider: &Provider,
    browser: &Browser<'_>,
) -> Result<Tokens> {
    let failed = |why: &str| {
        // Not everybody may have a login that lasts, and not every provider just leaves that out then.
        let too_much = ["invalid_scope", "not_allowed"]
            .iter()
            .any(|e| why.contains(e));
        let hint = if too_much && client.scope.is_none() {
            ". Perhaps it allows no login that lasts; then --scope openid asks for less"
        } else {
            ""
        };
        let message = format!("the login at {} failed: {why}{hint}", client.issuer);
        Error::new(ErrorKind::Forbidden, message)
    };
    let Some(endpoint) = &provider.authorization_endpoint else {
        return Err(failed("nobody can log in there with a browser"));
    };
    let listener = TcpListener::bind(("127.0.0.1", 0)).await;
    let listener = listener.map_err(|e| failed(&e.to_string()))?;
    let port = listener.local_addr().map_err(|e| failed(&e.to_string()))?;
    let redirect = format!("http://{port}/callback");
    let (state, verifier) = (random()?, random()?);
    let challenge = URL_SAFE_NO_PAD.encode(Sha256::digest(&verifier));
    let mut url = endpoint.clone();
    url.query_pairs_mut()
        .append_pair("response_type", "code")
        .append_pair("client_id", &client.id)
        .append_pair("redirect_uri", &redirect)
        .append_pair("scope", client.scope.as_deref().unwrap_or(SCOPE))
        .append_pair("state", &state)
        .append_pair("code_challenge", &challenge)
        .append_pair("code_challenge_method", "S256");

    let login = Login {
        state,
        issuer: client.issuer.clone(),
        issuer_is_promised: provider.names_itself,
    };
    let answered = answer_browser(listener, login);
    (browser.open)(&url);
    let answered = tokio::time::timeout(browser.patience, answered).await;
    let code = answered
        .map_err(|_| failed("nobody has logged in"))?
        .map_err(|why| failed(&why))?;
    let form = [
        ("grant_type", "authorization_code"),
        ("code", &code),
        ("redirect_uri", &redirect),
        ("code_verifier", &verifier),
    ];
    let tokens = provider.tokens(client, &form).await;
    tokens.map_err(|e| failed(&e.to_string()))
}

/// 256 random bits, as text.
fn random() -> Result<String> {
    let mut bytes = [0; 32];
    fill_random(&mut bytes)?;
    Ok(URL_SAFE_NO_PAD.encode(bytes))
}

/// The login that the browser is expected to come back from.
#[derive(Clone)]
struct Login {
    /// Comes back unchanged, which shows that it is this login.
    state: String,
    issuer: String,
    issuer_is_promised: bool,
}

/// The code, or why there is none.
type Outcome = std::result::Result<String, String>;

/// Answers the requests of browsers, until one comes back from the login.
async fn answer_browser(listener: TcpListener, login: Login) -> Outcome {
    let (found, mut outcome) = mpsc::channel(1);
    loop {
        tokio::select! {
            connection = listener.accept() => {
                let Ok((connection, _)) = connection else {
                    continue;
                };
                let (login, found) = (login.clone(), found.clone());
                tokio::spawn(async move {
                    let answered = tokio::time::timeout(PATIENCE, login.answer(connection));
                    if let Ok(Some(outcome)) = answered.await {
                        let _ = found.try_send(outcome);
                    }
                });
            }
            Some(outcome) = outcome.recv() => return outcome,
        }
    }
}

impl Login {
    /// Answers one request, and says how the login went if that is what it is about.
    async fn answer(&self, mut connection: TcpStream) -> Option<Outcome> {
        let target = read_target(&mut connection).await?;
        let (_, query) = target.split_once('?').unwrap_or_default();
        let (status, message, outcome) = self.judge(query);
        let page = page(&message);
        let answer = format!(
            "HTTP/1.1 {status}\r\nContent-Type: text/html; charset=utf-8\r\n\
             Content-Length: {}\r\nContent-Security-Policy: default-src 'none'; style-src 'unsafe-inline'\r\n\
             Cache-Control: no-store\r\nReferrer-Policy: no-referrer\r\nConnection: close\r\n\r\n{page}",
            page.len()
        );
        // The login counts even if the browser does not wait for this.
        let _ = connection.write_all(answer.as_bytes()).await;
        let _ = connection.shutdown().await;
        outcome
    }

    /// What to make of what a browser has brought with it: the status and the text to answer, and how
    /// the login went.
    fn judge(&self, query: &str) -> (&'static str, String, Option<Outcome>) {
        let mut parameters = HashMap::new();
        for (name, value) in form_urlencoded::parse(query.as_bytes()) {
            parameters.entry(name).or_insert(value);
        }
        let get = |name: &str| parameters.get(name).map(|value| value.as_ref());
        if get("state") != Some(&self.state) {
            // Anything on this computer can send one, which must not end the login.
            let message = "This does not belong to the login that is under way.";
            return ("400 Bad Request", message.into(), None);
        }
        let outcome = if let Some(error) = get("error") {
            let description = get("error_description").filter(|d| !d.is_empty());
            Err(match description {
                Some(description) => format!("{error} ({description})"),
                None => error.to_owned(),
            })
        } else {
            let issuer = get("iss");
            let expected = match issuer {
                Some(issuer) => same_issuer(issuer, &self.issuer),
                None => !self.issuer_is_promised,
            };
            if expected {
                let code = get("code").filter(|code| !code.is_empty());
                code.map(str::to_owned).ok_or("no code came with it".into())
            } else {
                // Another provider that the user has logged in at may want this one's code (RFC 9207).
                let issuer = issuer.unwrap_or("nobody in particular");
                Err(format!("the answer came from {issuer}"))
            }
        };
        let message = match &outcome {
            Ok(_) => "That is all here. You can close this page, and lws-fuse goes on.".into(),
            Err(why) => format!("The login failed: {why}"),
        };
        ("200 OK", message, Some(outcome))
    }
}

/// The path and the query of a `GET` request, if this is one.
async fn read_target(connection: &mut TcpStream) -> Option<String> {
    let mut request = Vec::new();
    while !request.windows(4).any(|end| end == b"\r\n\r\n") {
        if request.len() > LONGEST || connection.read_buf(&mut request).await.ok()? == 0 {
            return None;
        }
    }
    let line = request.split(|byte| *byte == b'\r').next()?;
    let mut line = std::str::from_utf8(line).ok()?.split(' ');
    let target = (line.next()? == "GET").then(|| line.next())??;
    Some(target.to_owned())
}

/// A page with this text, which can come from anybody.
fn page(message: &str) -> String {
    let message = message
        .replace('&', "&amp;")
        .replace('<', "&lt;")
        .replace('>', "&gt;");
    format!(
        "<!DOCTYPE html><html lang=\"en\"><meta charset=\"utf-8\"><title>lws-fuse</title>\
         <body style=\"font: 1.2em system-ui, sans-serif; margin: 4em; text-align: center\">\
         <p>{message}</p>"
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    fn login() -> Login {
        Login {
            state: "the-state".into(),
            issuer: "https://op.example".into(),
            issuer_is_promised: false,
        }
    }

    fn judged(login: &Login, query: &str) -> Option<Outcome> {
        login.judge(query).2
    }

    #[test]
    fn only_what_belongs_to_the_login_ends_it() {
        let login = login();
        for query in [
            "",
            "code=x",
            "code=x&state=other",
            "state=other&state=the-state&code=x",
            "error=access_denied&state=",
        ] {
            assert_eq!(judged(&login, query), None, "{query}");
        }
        let code = judged(&login, "code=a%2Bb&state=the-state");
        assert_eq!(code, Some(Ok("a+b".into())));
        let none = judged(&login, "code=&state=the-state").unwrap();
        assert!(none.is_err());
    }

    #[test]
    fn the_code_of_another_provider_is_not_used() {
        let mut login = login();
        let right = "code=x&state=the-state&iss=https%3A%2F%2Fop.example%2F";
        let wrong = "code=x&state=the-state&iss=https%3A%2F%2Fevil.example";
        let silent = "code=x&state=the-state";
        assert!(judged(&login, right).unwrap().is_ok());
        assert!(judged(&login, wrong).unwrap().is_err());
        assert!(judged(&login, silent).unwrap().is_ok());
        login.issuer_is_promised = true;
        assert!(judged(&login, right).unwrap().is_ok());
        assert!(judged(&login, silent).unwrap().is_err());
    }

    #[test]
    fn what_the_provider_says_is_shown_as_text() {
        let query = "state=the-state&error=denied&error_description=%3Cscript%3E%26";
        let (_, message, outcome) = login().judge(query);
        assert_eq!(outcome, Some(Err("denied (<script>&)".into())));
        let page = page(&message);
        assert!(page.contains("denied (&lt;script&gt;&amp;)"), "{page}");
        assert!(!page.contains("<script"), "{page}");
    }
}
