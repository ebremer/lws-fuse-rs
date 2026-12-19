//! Sending requests: time limits, and another attempt after a passing failure.

use std::future::Future;
use std::time::{Duration, SystemTime};

use bytes::Bytes;
use lws_client::model::{ResourceMetadata, StreamingResource};
use lws_client::{HttpError, Url};
use tracing::debug;

use super::Storage;
use crate::{Error, ErrorKind, Result};

impl Storage {
    /// Repeats `attempt` while it fails in a way that may pass: a `429` or `503`, after as long as
    /// the server asks or else a short wait, or a lost connection. A server that does not answer in
    /// time is not asked again, since whoever waits for the answer has waited long enough. Only for
    /// requests that can be repeated without harm.
    pub(super) async fn with_retries<T, F, A>(&self, mut attempt: F) -> Result<T>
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
            let wait = self.wait_after(&error, made);
            let Some(wait) = wait.filter(|_| made < self.options.attempts) else {
                return Err(error);
            };
            debug!("{error}; trying again in {wait:?}");
            tokio::time::sleep(wait).await;
            made += 1;
        }
    }

    /// How long to wait after `error`, the failure of attempt number `made`; `None` if trying again
    /// is no use.
    fn wait_after(&self, error: &Error, made: u32) -> Option<Duration> {
        let backoff = self.options.backoff * 2u32.saturating_pow(made - 1);
        let wait = match error.request()? {
            lws_client::Error::Transport(e) if !e.is_timeout() && !e.is_builder() => backoff,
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
    async fn within<T>(
        &self,
        method: &str,
        url: &Url,
        step: impl Future<Output = lws_client::Result<T>>,
    ) -> Result<T> {
        match tokio::time::timeout(self.options.timeout, step).await {
            Ok(result) => Ok(result?),
            Err(_) => {
                let message = format!("{method} {url}: no answer in {:?}", self.options.timeout);
                Err(Error::new(ErrorKind::Io, message))
            }
        }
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
