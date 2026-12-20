//! Sending requests: time limits, and another attempt after a passing failure.

use std::future::Future;
use std::pin::pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use lws_client::auth::RequestParts;
use lws_client::model::{ResourceMetadata, StreamingResource};
use lws_client::{HttpError, Url};
use reqwest::Method;
use reqwest::header::HeaderMap;
use tracing::{debug, warn};

use super::Storage;
use crate::{Error, ErrorKind, Result};

/// What sending a request twice would do.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Twice {
    /// The same as sending it once.
    Harmless,
    /// Something more, such as creating another resource.
    Harmful,
}

impl Storage {
    /// Repeats `attempt` while it fails in a way that may pass: a `429` or `503`, after as long as
    /// the server asks or else a short wait, or a lost connection. A server that does not answer in
    /// time is not asked again, since whoever waits for the answer has waited long enough. Only for
    /// requests that can be repeated without harm.
    pub(super) async fn with_retries<T, F, A>(&self, attempt: F) -> Result<T>
    where
        F: FnMut() -> A,
        A: Future<Output = Result<T>>,
    {
        self.retrying(Twice::Harmless, attempt).await
    }

    /// As [`with_retries`](Self::with_retries), for any request. One that would do harm twice is only
    /// repeated if the server has certainly not acted on it.
    pub(super) async fn retrying<T, F, A>(&self, twice: Twice, mut attempt: F) -> Result<T>
    where
        F: FnMut() -> A,
        A: Future<Output = Result<T>>,
    {
        let mut made = 1;
        loop {
            let error = match attempt().await {
                Ok(value) => return Ok(value),
                Err(error) => error,
            };
            let wait = self.wait_after(&error, twice, made);
            let Some(wait) = wait.filter(|_| made < self.options.attempts) else {
                return Err(error);
            };
            debug!("{error}; trying again in {wait:?}");
            tokio::time::sleep(wait).await;
            made += 1;
        }
    }

    /// How long to wait after `error`, the failure of attempt number `made`; `None` if trying again
    /// is no use, or could do harm.
    fn wait_after(&self, error: &Error, twice: Twice, made: u32) -> Option<Duration> {
        let backoff = self.options.backoff * 2u32.saturating_pow(made - 1);
        let wait = match error.request()? {
            lws_client::Error::Transport(e) if !e.is_timeout() && !e.is_builder() => {
                if twice == Twice::Harmful && !e.is_connect() {
                    return None; // the answer may have been lost, rather than the request
                }
                backoff
            }
            e => {
                let http = e.http_error()?;
                if !matches!(http.status.as_u16(), 429 | 503) {
                    return None;
                }
                retry_after(http).unwrap_or(backoff)
            }
        };
        Some(wait).filter(|w| *w <= self.options.max_wait)
    }

    /// Waits for one step of a request, for as long as the server may take.
    pub(super) async fn within<T>(
        &self,
        method: &str,
        url: &Url,
        step: impl Future<Output = lws_client::Result<T>>,
    ) -> Result<T> {
        self.while_sending(method, url, &AtomicU64::new(0), step)
            .await
    }

    /// Waits for the answer to a request with a body, of which `sent` pieces have been sent. Sending
    /// may take any time in all, as long as it goes on.
    pub(super) async fn while_sending<T>(
        &self,
        method: &str,
        url: &Url,
        sent: &AtomicU64,
        step: impl Future<Output = lws_client::Result<T>>,
    ) -> Result<T> {
        self.while_working(method, url, sent, self.options.timeout, step)
            .await
    }

    /// As [`while_sending`](Self::while_sending), where the server has so much to do that its answer may take
    /// this long.
    pub(super) async fn while_working<T>(
        &self,
        method: &str,
        url: &Url,
        sent: &AtomicU64,
        timeout: Duration,
        step: impl Future<Output = lws_client::Result<T>>,
    ) -> Result<T> {
        let mut step = pin!(step);
        let mut before = sent.load(Ordering::Relaxed);
        loop {
            if let Ok(result) = tokio::time::timeout(timeout, &mut step).await {
                return Ok(result.inspect_err(|e| self.report_unauthorized(e))?);
            }
            let now = sent.load(Ordering::Relaxed);
            if now == before {
                let message = format!("{method} {url}: no answer in {timeout:?}");
                return Err(Error::new(ErrorKind::Io, message));
            }
            before = now;
        }
    }

    /// Tells the user once that the server wants to know who they are, if they have not said.
    fn report_unauthorized(&self, error: &lws_client::Error) {
        let refused = matches!(error, lws_client::Error::Unauthorized(_));
        let wanted = refused && self.authenticator.is_none();
        if wanted && !self.reported.swap(true, Ordering::Relaxed) {
            let root = &self.root;
            warn!(
                "{root} does not let everybody do everything, and you have not signed in (see --auth)"
            );
        }
    }

    /// The media types of the patches that the server takes for the resource at `url`, as its answer to `OPTIONS`
    /// says. None at all if it does not say any. `lws-client` has nothing for that.
    pub(super) async fn patch_formats(&self, url: &Url) -> Result<Vec<String>> {
        let mut request = RequestParts {
            method: Method::OPTIONS,
            url: url.clone(),
            headers: HeaderMap::new(),
        };
        if let Some(authenticator) = &self.authenticator {
            authenticator.authorize(&mut request).await?;
        }
        let ask = self.plain.request(request.method, request.url);
        let ask = async { Ok(ask.headers(request.headers).send().await?) };
        let answer = self.within("OPTIONS", url, ask).await?;
        let status = answer.status();
        if matches!(status.as_u16(), 401 | 429 | 500..) {
            let message = format!("OPTIONS {url}: {status}");
            return Err(Error::new(ErrorKind::from_status(status.as_u16()), message));
        }
        let accepted = answer.headers().get_all("accept-patch").iter();
        let accepted = accepted.filter_map(|value| value.to_str().ok());
        let formats = accepted.flat_map(|value| value.split(','));
        let formats = formats.map(|format| format.split(';').next().unwrap_or_default());
        Ok(formats
            .map(|format| format.trim().to_ascii_lowercase())
            .collect())
    }

    /// The headers of the resource at `url`.
    pub(super) async fn head(&self, url: &Url) -> Result<ResourceMetadata> {
        self.with_retries(|| self.within("HEAD", url, self.client.head(url).send()))
            .await
    }

    /// The resource at `url`, or the bytes `range` of it, both ends included. One attempt, whose
    /// body is still to be read with [`chunk`](Self::chunk).
    pub(super) async fn get(
        &self,
        url: &Url,
        accept: Option<&str>,
        range: Option<(u64, u64)>,
    ) -> Result<StreamingResource> {
        let mut request = self.client.read(url);
        if let Some(accept) = accept {
            request = request.accept(accept);
        }
        if let Some((first, last)) = range {
            request = request.range(first, Some(last));
        }
        self.within("GET", url, request.send_streaming()).await
    }

    /// The next piece of a body, or `None` at its end.
    pub(super) async fn chunk(&self, response: &mut StreamingResource) -> Result<Option<Bytes>> {
        let url = response.metadata.url.clone();
        self.within("GET", &url, response.chunk()).await
    }

    /// A document, read whole.
    pub(super) async fn document(
        &self,
        url: &Url,
        accept: &str,
    ) -> Result<(ResourceMetadata, Vec<u8>)> {
        self.with_retries(|| async {
            let mut response = self.get(url, Some(accept), None).await?;
            let body = self.rest(&mut response).await?;
            Ok((response.metadata, body))
        })
        .await
    }

    /// What is left of a body.
    pub(super) async fn rest(&self, response: &mut StreamingResource) -> Result<Vec<u8>> {
        let mut body = Vec::new();
        while let Some(chunk) = self.chunk(response).await? {
            body.extend_from_slice(&chunk);
        }
        Ok(body)
    }
}

/// The `Retry-After` of an answer: seconds, or a date.
fn retry_after(http: &HttpError) -> Option<Duration> {
    let value = http.headers.get("retry-after")?.to_str().ok()?.trim();
    if let Ok(seconds) = value.parse() {
        return Some(Duration::from_secs(seconds));
    }
    let date = httpdate::parse_http_date(value).ok()?;
    let wait = date.duration_since(SystemTime::now());
    Some(wait.unwrap_or_default()) // already past
}
