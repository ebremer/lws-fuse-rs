//! An in-memory LWS server for the tests and for trying things by hand (`cargo run -p lws-mock`).
//! It follows the LWS 1.0 core protocol of 2026-12-18 (`w3c/lws-protocol` `e72696c`):
//!
//! - a container is listed as JSON-LD in the LWS profile, paged with `Link: rel="next"`;
//! - every `GET` and `HEAD` carries an `ETag`, and `Link` headers for `type`, `up`, `linkset` and the
//!   storage;
//! - a data resource is served whole or by `Range`;
//! - `/storage` is the storage description, whose `StorageRoot` is `/alice/`.
//!
//! [`Settings`] make it behave like other servers, and [`Failure`]s make it fail. It only serves what
//! is put into it, for now: writing comes with `P4`, moving with `P6` and authorization with `P7` of
//! `TODO.md`.
//!
//! Containment is kept apart from the URIs, as in LWS: see [`MockServer::add`].

#![forbid(unsafe_code)]

mod answer;

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use bytes::Bytes;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

/// The path of the storage's root container.
pub const ROOT: &str = "/alice/";

/// How the server behaves. The default is a server of the current drafts.
#[derive(Debug, Clone)]
pub struct Settings {
    /// List this many members to a page; all of them on one page when 0.
    pub page_size: usize,
    /// Where the `next` link of every listing leads, whatever the page.
    pub next_page: Option<String>,
    /// List only what the specification requires: no `size` and no `modified`.
    pub minimal_listing: bool,
    /// The media types and member shape of the drafts before 23 November 2026:
    /// `application/lws+json` listings whose members state their own `format` and `size`, and an
    /// `application/lws+cid` storage description without `conformsTo`.
    pub earlier_draft_media: bool,
    /// Links as the core draft of 14 December 2026 allows: every answer first has a `next` link and
    /// a `type` link of the other kind, anchored at `#about`, a fragment of the resource and so
    /// another resource. The resource's own links name it as their anchor.
    pub user_defined_links: bool,
    /// Every listed member carries a title and a modification date of 1999, as if from its
    /// description, under their full IRIs.
    pub exposed_metadata: bool,
    /// Answer a `Range` request with the whole body and `200`.
    pub ignore_range: bool,
    /// Send at most this many bytes of a range.
    pub max_range: Option<usize>,
    /// Begin every range this many bytes late, and say so in `Content-Range`.
    pub range_shift: usize,
    /// The `Content-Length` to claim, whatever is sent.
    pub claimed_length: Option<u64>,
    /// Send `Content-Length` on answers to `HEAD`, which HTTP lets a server leave out.
    pub content_length_on_head: bool,
    /// Refuse with `401` what does not carry this bearer token. Only the description is public.
    pub required_token: Option<String>,
    /// Wait this long before each answer.
    pub delay: Duration,
    /// Send bodies in pieces of 4 bytes, this long apart.
    pub trickle: Option<Duration>,
    /// The description's `StorageRoot` endpoint; the root container when `None`.
    pub description_root: Option<String>,
    /// The `conformsTo` of the description's `StorageRoot`.
    pub root_conforms_to: Value,
    /// Print each request to stdout.
    pub verbose: bool,
}

impl Default for Settings {
    fn default() -> Self {
        Self {
            page_size: 0,
            next_page: None,
            minimal_listing: false,
            earlier_draft_media: false,
            user_defined_links: false,
            exposed_metadata: false,
            ignore_range: false,
            max_range: None,
            range_shift: 0,
            claimed_length: None,
            content_length_on_head: true,
            required_token: None,
            delay: Duration::ZERO,
            trickle: None,
            description_root: None,
            root_conforms_to: json!(["https://www.w3.org/TR/lws10-core/"]),
            verbose: false,
        }
    }
}

/// How a request fails, instead of being answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// This status, without a body.
    Status(u16),
    /// This status, with this `Retry-After`.
    RetryAfter(u16, String),
    /// The connection is closed without an answer.
    Disconnect,
    /// The connection is closed halfway through the body.
    CutBody,
    /// The answer never comes.
    Stall,
    /// The body stops halfway, with the connection left open.
    StallBody,
}

/// A stored resource: a container, or a data resource with its content.
#[derive(Debug, Clone)]
struct Resource {
    container: bool,
    /// The path of the container it is in; `None` for the root.
    parent: Option<String>,
    data: Bytes,
    media_type: String,
    version: u64,
}

#[derive(Debug, Default)]
struct State {
    settings: Settings,
    /// By raw path, as in the URI.
    resources: BTreeMap<String, Resource>,
    listings: BTreeMap<String, String>,
    /// For the coming requests, the last of them first; `None` to answer one.
    failures: Vec<Option<Failure>>,
    requests: Vec<String>,
    versions: u64,
}

/// A running server. It stops when this is dropped.
#[derive(Debug)]
pub struct MockServer {
    address: SocketAddr,
    state: Arc<Mutex<State>>,
    task: JoinHandle<()>,
}

impl Drop for MockServer {
    fn drop(&mut self) {
        self.task.abort();
    }
}

impl MockServer {
    /// Starts a server on a free port, with an empty root container.
    pub async fn start() -> Self {
        Self::start_on(0).await.expect("a free loopback port")
    }

    /// Starts a server on `port`.
    pub async fn start_on(port: u16) -> io::Result<Self> {
        let listener = TcpListener::bind(("127.0.0.1", port)).await?;
        let address = listener.local_addr()?;
        let state = Arc::new(Mutex::new(State::default()));
        let shared = state.clone();
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new(); // dropped, and so ended, with this task
            while let Ok((stream, _)) = listener.accept().await {
                let state = shared.clone();
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let state = state.clone();
                        async move { answer::answer(request, address, &state).await }
                    });
                    // An error here is a client that went away, or a failure the test asked for.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .serve_connection(TokioIo::new(stream), service)
                        .await;
                });
                while connections.try_join_next().is_some() {}
            }
        });
        let server = Self {
            address,
            state,
            task,
        };
        server.add(ROOT, None);
        Ok(server)
    }

    /// `http://127.0.0.1:<port>`
    pub fn origin(&self) -> String {
        format!("http://{}", self.address)
    }

    /// The URL of the root container.
    pub fn root(&self) -> String {
        self.origin() + ROOT
    }

    /// The URL of the storage description.
    pub fn description(&self) -> String {
        self.origin() + "/storage"
    }

    /// Changes the server's behavior.
    pub fn set(&self, change: impl FnOnce(&mut Settings)) {
        change(&mut self.state().settings);
    }

    /// Adds a resource at `path`, a member of the container `parent` whether or not their paths say
    /// so: a container, or a data resource with content, if given.
    pub fn add(&self, path: &str, parent: Option<&str>) {
        self.insert(path, parent, None);
    }

    /// As [`add`](Self::add), for a data resource.
    pub fn add_file(&self, path: &str, parent: &str, content: impl Into<Bytes>, media_type: &str) {
        self.insert(path, Some(parent), Some((content.into(), media_type)));
    }

    fn insert(&self, path: &str, parent: Option<&str>, content: Option<(Bytes, &str)>) {
        let mut state = self.state();
        state.versions += 1;
        let resource = Resource {
            container: content.is_none(),
            parent: parent.map(str::to_owned),
            media_type: content.as_ref().map_or("", |(_, m)| m).to_owned(),
            data: content.map(|(data, _)| data).unwrap_or_default(),
            version: state.versions,
        };
        state.resources.insert(path.to_owned(), resource);
    }

    /// Stores a text file at `path`, in the container its path says, which is created if missing.
    pub fn put_file(&self, path: &str, content: impl Into<Bytes>) {
        let parent = &path[..path.rfind('/').expect("an absolute path") + 1];
        self.mkdir(parent);
        self.add_file(path, parent, content, "text/plain");
    }

    /// Creates the container `path`, which ends in `/`, and the missing ones above it.
    pub fn mkdir(&self, path: &str) {
        if self.state().resources.contains_key(path) {
            return;
        }
        let above = path.trim_end_matches('/');
        let parent = &path[..above.rfind('/').expect("a path in the storage") + 1];
        self.mkdir(parent);
        self.add(path, Some(parent));
    }

    /// Removes the resource at `path`.
    pub fn remove(&self, path: &str) {
        self.state().resources.remove(path);
    }

    /// Serves `body` as the listing of the container at `path`.
    pub fn override_listing(&self, path: &str, body: impl Into<String>) {
        self.state().listings.insert(path.to_owned(), body.into());
    }

    /// Makes the next `times` requests fail.
    pub fn fail_next(&self, times: usize, failure: Failure) {
        self.state().failures = vec![Some(failure); times];
    }

    /// Answers the next `answered` requests, and makes the one after them fail.
    pub fn fail_after(&self, answered: usize, failure: Failure) {
        let mut failures = vec![Some(failure)];
        failures.resize(answered + 1, None);
        self.state().failures = failures;
    }

    /// Every request so far, such as `GET /alice/?page=1`.
    pub fn requests(&self) -> Vec<String> {
        self.state().requests.clone()
    }

    /// How many requests were exactly this, such as `GET /alice/`.
    pub fn count(&self, request: &str) -> usize {
        let state = self.state();
        state.requests.iter().filter(|r| *r == request).count()
    }

    /// How many requests had this method.
    pub fn count_method(&self, method: &str) -> usize {
        let state = self.state();
        let method = format!("{method} ");
        let with = state.requests.iter().filter(|r| r.starts_with(&method));
        with.count()
    }

    fn state(&self) -> MutexGuard<'_, State> {
        lock(&self.state)
    }

    /// Serves until the process ends.
    pub async fn run_forever(mut self) {
        let _ = (&mut self.task).await;
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}
