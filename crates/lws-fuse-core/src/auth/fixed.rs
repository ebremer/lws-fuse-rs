//! An access token that was obtained elsewhere.

use std::sync::atomic::{AtomicBool, Ordering};

use lws_client::Url;
use lws_client::auth::{Authenticator, BoxFuture, RequestParts, ResponseParts, same_origin};
use lws_client::headers::parse_www_authenticate;
use reqwest::header::{AUTHORIZATION, HeaderValue, WWW_AUTHENTICATE};
use tracing::warn;

use crate::{Error, ErrorKind, Result};

/// Sends a token along with every request to one origin, and to no other.
pub struct FixedToken {
    header: HeaderValue,
    origin: Url,
    /// It was reported that the server does not accept it.
    reported: AtomicBool,
}

impl FixedToken {
    /// Sends `token` to the origin of `url`.
    ///
    /// # Errors
    /// [`ErrorKind::Invalid`] if it has characters that no token has.
    pub fn new(token: &str, url: &Url) -> Result<Self> {
        let header = HeaderValue::try_from(format!("Bearer {token}"));
        let mut header = header.map_err(|_| {
            let message = "the access token has characters that no token can have";
            Error::new(ErrorKind::Invalid, message)
        })?;
        header.set_sensitive(true);
        Ok(Self {
            header,
            origin: url.clone(),
            reported: AtomicBool::new(false),
        })
    }
}

impl Authenticator for FixedToken {
    fn authorize<'a>(
        &'a self,
        request: &'a mut RequestParts,
    ) -> BoxFuture<'a, lws_client::Result<()>> {
        if same_origin(&request.url, &self.origin) {
            let header = self.header.clone();
            request.headers.entry(AUTHORIZATION).or_insert(header);
        }
        Box::pin(std::future::ready(Ok(())))
    }

    /// Nothing can be done about it, but the user should know.
    fn handle_challenge<'a>(
        &'a self,
        request: &'a RequestParts,
        response: &'a ResponseParts,
    ) -> BoxFuture<'a, lws_client::Result<bool>> {
        let sent = request.headers.contains_key(AUTHORIZATION);
        if sent && !self.reported.swap(true, Ordering::Relaxed) {
            let values = response.headers.get_all(WWW_AUTHENTICATE).iter();
            let challenges = parse_www_authenticate(values.filter_map(|v| v.to_str().ok()));
            let why = challenges
                .iter()
                .find_map(|c| c.error_description().or(c.error()));
            let why = why.map(|why| format!(" ({why})")).unwrap_or_default();
            warn!("The server does not accept the access token{why}. It may have expired");
        }
        Box::pin(std::future::ready(Ok(false)))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn a_token_is_sent_to_the_storages_origin_only() {
        let url = |u| Url::parse(u).unwrap();
        let token = FixedToken::new("a-token", &url("https://storage.example/alice/?x=1#y"));
        let token = token.unwrap();
        for (target, sent) in [
            ("https://storage.example/alice/a.txt", true),
            ("https://storage.example/elsewhere", true),
            ("https://storage.example:444/alice/", false),
            ("http://storage.example/alice/", false),
            ("https://evil.example/alice/", false),
        ] {
            let mut request = RequestParts {
                method: Default::default(),
                url: url(target),
                headers: Default::default(),
            };
            token.authorize(&mut request).await.unwrap();
            let carries = request.headers.contains_key("authorization");
            assert_eq!(carries, sent, "{target}");
        }
    }

    #[test]
    fn what_cannot_be_a_token_is_refused() {
        let url = Url::parse("https://storage.example/").unwrap();
        let refused = FixedToken::new("two\nlines", &url).err().unwrap();
        assert_eq!(refused.kind(), ErrorKind::Invalid);
    }
}
