//! Signing in: where the tokens come from that go along with the requests.
//!
//! A storage names the authorization server that it trusts. There, a credential is exchanged for an
//! access token, which is all that the storage ever gets. [`Access`] does that with any of these
//! credentials: an OpenID login ([`OpenId`]), a token that the user signs with a key of their own
//! ([`SelfIssued`]), or a SAML assertion ([`SamlAssertion`]). [`FixedToken`] is for an access token that
//! was obtained in another way.

mod access;
mod fixed;
mod openid;
mod recipients;
mod saml;
mod self_issued;

use std::fs::File;
use std::io;
use std::net::IpAddr;
use std::path::{Path, PathBuf};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use fs4::{FileExt, TryLockError};
use lws_client::Url;
use lws_client::crypto::jwt;
use serde_json::Value;

pub use access::Access;
pub use fixed::FixedToken;
pub use openid::{Browser, Client, Logins, OpenId};
pub use recipients::Recipients;
pub use saml::SamlAssertion;
pub use self_issued::{SelfIssued, signing_key};

/// A token that expires within this time is replaced, since it could be refused already when it arrives.
const MARGIN: Duration = Duration::from_secs(30);
/// How long another program may take that uses one of our files.
const PATIENCE: Duration = Duration::from_secs(60);

/// A failure to sign in, as `lws-client` has it.
fn refused(message: impl Into<String>) -> lws_client::Error {
    lws_client::Error::Authentication {
        message: message.into(),
        error: None,
        error_description: None,
    }
}

/// Whether what is sent there can only be read by the one it is meant for: over HTTPS, or on this
/// computer.
fn is_secure(url: &Url) -> bool {
    url.scheme() == "https" || (url.scheme() == "http" && is_loopback(url))
}

/// Whether this is the computer itself, going by the name alone.
fn is_loopback(url: &Url) -> bool {
    let host = url.host_str().unwrap_or_default();
    let address = host.trim_matches(['[', ']']).parse::<IpAddr>();
    host.eq_ignore_ascii_case("localhost") || address.is_ok_and(|a| a.is_loopback())
}

/// Waits until no other program uses `file`, which it shares with them, and keeps them from it as long as
/// what this returns lives.
async fn lock_beside(file: &Path) -> io::Result<File> {
    // Not the file itself, which is replaced whenever something is saved.
    let mut name = file.as_os_str().to_owned();
    name.push(".lock");
    let name = PathBuf::from(name);
    if let Some(directory) = name.parent() {
        private_files::create_dir_all(directory)?;
    }
    let lock = match private_files::create_new(&name) {
        Err(e) if e.kind() == io::ErrorKind::AlreadyExists => {
            File::options().write(true).open(&name)?
        }
        created => created?,
    };
    let started = Instant::now();
    loop {
        match FileExt::try_lock(&lock) {
            Ok(()) => return Ok(lock),
            Err(TryLockError::WouldBlock) if started.elapsed() < PATIENCE => {}
            Err(e) => return Err(e.into()),
        }
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
}

/// The issuers of tokens are compared as they are written, but for a `/` at the end, which users
/// write or leave out.
fn same_issuer(a: &str, b: &str) -> bool {
    let plain = |issuer: &str| issuer.strip_suffix('/').unwrap_or(issuer).to_owned();
    plain(a) == plain(b)
}

/// What a token (a JWT) says. Nobody has checked its signature, which is for those to do whom it is
/// meant for.
fn claims(token: &str) -> Option<Value> {
    jwt::decode_unverified(token).ok().map(|(_, claims)| claims)
}

/// Whether a token is over, or will be within `margin`. One that does not say is taken to be valid.
fn expires_within(token: &str, margin: Duration) -> bool {
    let expiry = claims(token).and_then(|claims| claims.get("exp")?.as_f64());
    let now = SystemTime::now().duration_since(UNIX_EPOCH);
    let then = now.unwrap_or_default() + margin;
    expiry.is_some_and(|expiry| expiry <= then.as_secs_f64())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn secrets_are_only_sent_where_nobody_else_can_read_them() {
        for (url, secure) in [
            ("https://op.example/", true),
            ("http://op.example/", false),
            ("http://localhost:8081/auth", true),
            ("http://127.0.0.1:1/", true),
            ("http://127.1.2.3/", true),
            ("http://[::1]:8080/", true),
            ("http://localhost.example/", false),
            ("http://127.0.0.1.example/", false),
            ("http://10.0.0.1/", false),
            ("file:///etc/passwd", false),
            ("ms-settings:display", false),
        ] {
            assert_eq!(is_secure(&Url::parse(url).unwrap()), secure, "{url}");
        }
    }

    #[test]
    fn issuers_may_be_written_with_a_slash_or_without() {
        assert!(same_issuer("https://op.example/a/", "https://op.example/a"));
        assert!(!same_issuer(
            "https://op.example/a//",
            "https://op.example/a"
        ));
        assert!(!same_issuer("https://op.example/A", "https://op.example/a"));
    }
}
