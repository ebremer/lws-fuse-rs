//! An in-memory LWS server for the tests and for trying things by hand (`cargo run -p lws-mock`).
//! It follows the LWS 1.0 core protocol of 2026-12-18 (`w3c/lws-protocol` `e72696c`):
//!
//! - a container is listed as JSON-LD in the LWS profile, paged with `Link: rel="next"`;
//! - every `GET` and `HEAD` carries an `ETag`, and `Link` headers for `type`, `up`, `linkset` and the
//!   storage;
//! - a data resource is served whole or by `Range`;
//! - `POST` to a container creates a resource in it, named after the `Slug`; `PUT` only replaces the
//!   content of an existing one, unless [`PutCreates`] says more; `DELETE` refuses a container with
//!   members; both honor `If-Match`;
//! - `PATCH` changes a part of a data resource, if [`Settings::patch_window`] is set;
//! - `<resource>.meta` is the linkset of a resource. Where the server lets clients move resources, a
//!   JSON Patch of its `up` link does that;
//! - `<resource>.desc` is the description of a resource, in Turtle;
//! - `<resource>.acl` has the access rules of a resource, if it has any of its own, where the server has
//!   [such](AccessRules) at all;
//! - `/storage` is the storage description, whose `StorageRoot` is `/alice/`.
//!
//! [`Settings`] make it behave like other servers, and [`Failure`]s make it fail. With
//! [`Settings::protected`] it wants access tokens, such as those of a [`MockProvider`].
//!
//! Containment is kept apart from the URIs, as in LWS: see [`MockServer::add`].

#![forbid(unsafe_code)]

mod answer;
mod descriptions;
mod links;
mod moving;
mod patching;
mod protection;
mod provider;

use std::collections::BTreeMap;
use std::io;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use hyper::service::service_fn;
use hyper_util::rt::TokioIo;
use serde_json::{Value, json};
use tokio::net::TcpListener;
use tokio::task::{JoinHandle, JoinSet};

use links::UserLink;
pub use protection::Protection;
pub use provider::{ALICE, CLIENT, MockProvider, ProviderSettings, claims, token};

/// The path of the storage's root container.
pub const ROOT: &str = "/alice/";

/// When everything that was not written over HTTP was last modified: 1 January 2025.
const NEW_YEAR: Duration = Duration::from_secs(1_735_689_600);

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
    /// As in the drafts before that: nothing has a description, and the links that clients have made are only
    /// in the linksets, and not in the headers.
    pub links_apart: bool,
    /// What has a description.
    pub descriptions: Descriptions,
    /// The media type that it says descriptions have.
    pub description_type: &'static str,
    /// Answer every `GET` of a description with this status.
    pub description_status: Option<u16>,
    /// Answer every `PUT` of a description with this status.
    pub description_write_status: Option<u16>,
    /// Keep none of what is written to a description, without saying so.
    pub forgets_descriptions: bool,
    /// Say with each description what it is about, with a link that LWS does not define.
    pub says_what_is_described: bool,
    /// The origin in the links to descriptions.
    pub description_origin: Option<String>,
    /// What it says about access rules. They are only there to be looked at: everybody may do everything.
    pub access_rules: AccessRules,
    /// The origin in the links to access rules.
    pub rules_origin: Option<String>,
    /// Answer every request for access rules with this status.
    pub rules_status: Option<u16>,
    /// Answer every `PUT` of access rules with this status.
    pub rules_write_status: Option<u16>,
    /// Keep nothing of the access rules that are written, without saying so.
    pub forgets_rules: bool,
    /// Everything has a link with this relation, which only the server may change.
    pub own_relation: Option<&'static str>,
    /// Keep only the links about a resource itself, and only where they lead, without saying so.
    pub simple_links: bool,
    /// Answer every `GET` of a linkset with this status.
    pub linkset_status: Option<u16>,
    /// Every listed member carries a title and a modification date of 1999, as if from its
    /// description, under their full IRIs.
    pub exposed_metadata: bool,
    /// Answer a `Range` request with the whole body and `200`.
    pub ignore_range: bool,
    /// The answer with a range does not say which version that is of.
    pub anonymous_ranges: bool,
    /// The `ETag`s of files are weak.
    pub weak_etags: bool,
    /// Files have no `ETag` at all, which LWS does not allow, but a date.
    pub no_etags: bool,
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
    /// Refuse what does not carry a token of an authorization server that this names, and say where to
    /// get one.
    pub protected: Option<Protection>,
    /// Wait this long before each answer.
    pub delay: Duration,
    /// Requests with this method are never answered, or carried out.
    pub unanswered: Option<&'static str>,
    /// Send bodies in pieces of 4 bytes, this long apart.
    pub trickle: Option<Duration>,
    /// The description's `StorageRoot` endpoint; the root container when `None`.
    pub description_root: Option<String>,
    /// The `conformsTo` of the description's `StorageRoot`.
    pub root_conforms_to: Value,
    /// What clients can move to another container, such as `["DataResource", "Container"]`: the
    /// `appliesTo` of the description's `MoveResource` capability, which is left out when empty.
    pub movable: Vec<&'static str>,
    /// The `conformsTo` of that capability; none when null.
    pub move_conforms_to: Value,
    /// Give what is moved a new URI below that of its container, and a new `ETag`, and answer requests for
    /// the old one with `301`. Otherwise it keeps them.
    pub new_ids_on_move: bool,
    /// Answer every `PATCH` with this status, and move nothing.
    pub move_status: Option<u16>,
    /// Take patches in VCDIFF for data resources, as Halcyon does, which make at most this many bytes at a time.
    /// The answer to `OPTIONS` says so, and the description.
    pub patch_window: Option<u64>,
    /// Say nothing about that in the description.
    pub patches_undescribed: bool,
    /// Take such patches only for data resources of this media type.
    pub patched_type: Option<&'static str>,
    /// Answer every `OPTIONS` with this status.
    pub options_status: Option<u16>,
    /// Answer every `PATCH` of a data resource with this status, and change nothing.
    pub patch_status: Option<u16>,
    /// Make the `ETag`s of linksets weak, which no `If-Match` matches.
    pub weak_linkset_etags: bool,
    /// The origin in the links to linksets.
    pub linkset_origin: Option<String>,
    /// The origin in what linksets say that they are about, as with a server that does not know of the proxy
    /// before it.
    pub anchor_origin: Option<String>,
    /// Where the links to the storage description lead, which is served there too; to `/storage` when
    /// `None`.
    pub storage_link: Option<String>,
    /// Give created resources URIs that do not mirror the hierarchy: `/id/<number>/<name>`.
    pub flat_ids: bool,
    /// What is created in a container, deleted from it or moved into or out of it changes its date, as with
    /// `lws-server`.
    pub touches_containers: bool,
    /// Dates in listings have fractions of a second, as with `lws-server`. In headers they cannot.
    pub precise_dates: bool,
    /// Containers have no `Last-Modified`, but their dates are in the listings.
    pub no_dates_on_containers: bool,
    /// Choose another name than the `Slug` for a created resource: `<slug>-srv`.
    pub rename_on_create: bool,
    /// What to do with a `PUT` to where nothing is.
    pub put_creates: PutCreates,
    /// Leave the `Location` out of the answer when something is created.
    pub omit_location: bool,
    /// Put this origin in front of the `Location` of created resources.
    pub location_origin: Option<String>,
    /// Send an `ETag` and the date on answers to `POST` and `PUT`; LWS only requires an `ETag` on `GET` and
    /// `HEAD`.
    pub etag_on_writes: bool,
    /// Send links on the answer when something is created. LWS requires them after a `POST`.
    pub links_on_creation: bool,
    /// Answer every `POST` and `PUT` with this status, and store nothing.
    pub write_status: Option<u16>,
    /// Refuse with `428` a `PUT` that does not say which version it replaces, with an `ETag` or a date.
    pub versions_required: bool,
    /// Answer every `DELETE` with this status, and delete nothing.
    pub delete_status: Option<u16>,
    /// Refuse a `POST` to the container at this path with `405`.
    pub refuse_post_to: Option<String>,
    /// Delete a container with everything in it, even if not asked to with `Depth: infinity`. The
    /// specification forbids that.
    pub delete_members_too: bool,
    /// Refuse a request whose body has no `Content-Length` with `411`, as some servers do.
    pub length_required: bool,
    /// Wait this long after each piece of a request's body.
    pub read_pause: Duration,
    /// Store something else than what was sent for Turtle: the same with a line before it, as servers do that
    /// keep RDF as data, and write it in their own way.
    pub rewrite_turtle: bool,
    /// Close each new connection after its first answer.
    pub close_connections: bool,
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
            links_apart: false,
            descriptions: Descriptions::OfEverything,
            description_type: descriptions::TURTLE,
            description_status: None,
            description_write_status: None,
            forgets_descriptions: false,
            says_what_is_described: false,
            description_origin: None,
            access_rules: AccessRules::None,
            rules_origin: None,
            rules_status: None,
            rules_write_status: None,
            forgets_rules: false,
            own_relation: None,
            simple_links: false,
            linkset_status: None,
            exposed_metadata: false,
            ignore_range: false,
            anonymous_ranges: false,
            weak_etags: false,
            no_etags: false,
            max_range: None,
            range_shift: 0,
            claimed_length: None,
            content_length_on_head: true,
            required_token: None,
            protected: None,
            delay: Duration::ZERO,
            unanswered: None,
            trickle: None,
            description_root: None,
            root_conforms_to: json!(["https://www.w3.org/TR/lws10-core/"]),
            movable: Vec::new(),
            move_conforms_to: Value::Null,
            new_ids_on_move: false,
            move_status: None,
            patch_window: None,
            patches_undescribed: false,
            patched_type: None,
            options_status: None,
            patch_status: None,
            weak_linkset_etags: false,
            linkset_origin: None,
            anchor_origin: None,
            storage_link: None,
            flat_ids: false,
            touches_containers: false,
            precise_dates: false,
            no_dates_on_containers: false,
            rename_on_create: false,
            put_creates: PutCreates::Nothing,
            omit_location: false,
            location_origin: None,
            etag_on_writes: true,
            links_on_creation: true,
            write_status: None,
            versions_required: false,
            delete_status: None,
            refuse_post_to: None,
            delete_members_too: false,
            length_required: false,
            read_pause: Duration::ZERO,
            rewrite_turtle: false,
            close_connections: false,
            verbose: false,
        }
    }
}

/// What a `PUT` creates where nothing is. LWS leaves that to the server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PutCreates {
    /// Nothing: it is answered with `404`.
    Nothing,
    /// What it asks for, in the container that the URI says.
    WhatIsAskedFor,
    /// The same, but in the root container and with a URI there, whatever it asks for.
    InTheRoot,
    /// A data resource, even if it asks for a container.
    OnlyFiles,
}

/// What has a description, with a link to it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Descriptions {
    /// Nothing, as in the drafts before 14 December 2026. Clients can make links with that relation.
    None,
    /// Everything, beside it.
    OfEverything,
    /// The same, but a resource in Turtle is its own description, which LWS allows.
    OfTurtleItself,
}

/// What the server says about access rules, of which LWS says nothing.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessRules {
    /// It has no such thing.
    None,
    /// Everything has a link to where its own are, whether there are any or not, as with Web Access Control.
    Linked,
    /// Only what has some of its own has such a link.
    LinkedIfAny,
}

/// How a request fails, instead of being answered.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Failure {
    /// This status, without a body.
    Status(u16),
    /// This status, with this `Retry-After`.
    RetryAfter(u16, String),
    /// The connection is closed without an answer, after the request was carried out.
    Disconnect,
    /// The connection is closed halfway through the body.
    CutBody,
    /// The request's body is not read, and the answer never comes.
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
    /// The version of its linkset.
    links_version: u64,
    /// The links that clients have made.
    links: Vec<UserLink>,
    /// What its description says.
    description: String,
    description_version: u64,
    /// It has access rules of its own.
    own_rules: bool,
    /// What they say, in Turtle. Only that they are there, and nothing that is meant to be read, if this is empty.
    rules: String,
    modified: SystemTime,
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
    /// The access tokens that requests came with, in the order in which they did.
    tokens: Vec<String>,
    versions: u64,
    /// The paths of the resources created over HTTP.
    created: Vec<String>,
    /// The path of each resource whose content was stored over HTTP, once for each time.
    stored: Vec<String>,
    /// The present paths of the resources that a move has given another.
    renamed: BTreeMap<String, String>,
    last_patch: Option<Value>,
    /// The patches of data resources that were applied.
    patches: Vec<Bytes>,
    /// How many bytes of content the answers had.
    sent: u64,
    /// The paths of what may not be deleted, nor anything in it.
    undeletable: Vec<String>,
    /// How many requests are being answered, and the most that there were at a time.
    answering: usize,
    most_at_once: usize,
    /// The resources whose access rules were written over HTTP, with how much content each had then.
    rules_written: Vec<(String, usize)>,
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
                let keep_alive = !lock(&state).settings.close_connections;
                connections.spawn(async move {
                    let service = service_fn(move |request| {
                        let state = state.clone();
                        async move { answer::answer(request, address, &state).await }
                    });
                    // An error here is a client that went away, or a failure the test asked for.
                    let _ = hyper::server::conn::http1::Builder::new()
                        .keep_alive(keep_alive)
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
            links_version: state.versions,
            links: Vec::new(),
            description: String::new(),
            description_version: state.versions,
            own_rules: false,
            rules: String::new(),
            modified: UNIX_EPOCH + NEW_YEAR,
        };
        state.resources.insert(path.to_owned(), resource);
    }

    /// Adds a link to the linkset of the resource at `path`, as if from a client. It is `about` the resource
    /// itself if that is empty, about a part of it if it begins with `#`, or else about what has that URI. The
    /// `target` has an `href`, and can have other attributes.
    pub fn link(&self, path: &str, about: &str, relation: &str, target: Value) {
        let mut state = self.state();
        let resource = state.resources.get_mut(path).expect("a resource");
        resource.links.push(UserLink {
            about: about.to_owned(),
            relation: relation.to_owned(),
            target,
        });
    }

    /// Has the description of the resource at `path` say this.
    pub fn describe(&self, path: &str, turtle: &str) {
        let mut state = self.state();
        state.versions += 1;
        let version = state.versions;
        let resource = state.resources.get_mut(path).expect("a resource");
        resource.description = turtle.to_owned();
        resource.description_version = version;
    }

    /// What the description of the resource at `path` says, to the letter. Nothing if there is no such resource.
    pub fn described(&self, path: &str) -> String {
        let state = self.state();
        let resource = state.resources.get(path);
        resource.map_or_else(String::new, |r| r.description.clone())
    }

    /// Gives the resource at `path` access rules of its own.
    pub fn add_rules(&self, path: &str) {
        self.have_rules(path, true);
    }

    /// Gives the resource at `path` access rules of its own that say this, in Turtle.
    pub fn set_rules(&self, path: &str, turtle: &str) {
        let mut state = self.state();
        let resource = state.resources.get_mut(path).expect("a resource");
        (resource.own_rules, resource.rules) = (true, turtle.to_owned());
    }

    /// What the access rules of the resource at `path` say, if it has any of its own.
    pub fn rules(&self, path: &str) -> Option<String> {
        let state = self.state();
        let resource = state.resources.get(path)?;
        resource.own_rules.then(|| resource.rules.clone())
    }

    /// The resources whose access rules were written over HTTP, in the order in which they were, with how many bytes
    /// of content each had then.
    pub fn rules_written(&self) -> Vec<(String, usize)> {
        self.state().rules_written.clone()
    }

    /// Takes its own access rules from the resource at `path`.
    pub fn remove_rules(&self, path: &str) {
        self.have_rules(path, false);
    }

    fn have_rules(&self, path: &str, own_rules: bool) {
        let mut state = self.state();
        let resource = state.resources.get_mut(path).expect("a resource");
        resource.own_rules = own_rules;
    }

    /// Whether there is a resource at `path` with access rules of its own.
    pub fn has_rules(&self, path: &str) -> bool {
        let state = self.state();
        state.resources.get(path).is_some_and(|r| r.own_rules)
    }

    /// The links that the resource at `path` has from clients, in the form `[about] relation target`, in the
    /// order of the alphabet.
    pub fn links(&self, path: &str) -> Vec<String> {
        let state = self.state();
        let links = state.resources.get(path).map_or(&[][..], |r| &r.links);
        let links = links.iter().map(|link| {
            let start = format!("{} {}", link.about, link.relation);
            match link.target.as_object() {
                Some(target) if target.len() == 1 => format!("{start} {}", link.target["href"]),
                _ => format!("{start} {}", link.target),
            }
        });
        let mut links: Vec<_> = links.map(|l| l.trim_start().replace('"', "'")).collect();
        links.sort();
        links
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

    /// Refuses with `403` to delete the resource at `path`, which is a container's if there is one at
    /// `path/`, and anything in it.
    pub fn refuse_delete(&self, path: &str) {
        let mut state = self.state();
        let container = format!("{path}/");
        let known = state.resources.contains_key(&container);
        let kept = if known { container } else { path.to_owned() };
        state.undeletable.push(kept);
    }

    /// Whether there is a resource at `path`.
    pub fn exists(&self, path: &str) -> bool {
        self.state().resources.contains_key(path)
    }

    /// The content of the data resource at `path`, if there is one.
    pub fn content(&self, path: &str) -> Option<Bytes> {
        let state = self.state();
        let resource = state.resources.get(path).filter(|r| !r.container)?;
        Some(resource.data.clone())
    }

    /// As [`content`](Self::content), as text.
    pub fn text(&self, path: &str) -> Option<String> {
        let content = self.content(path)?;
        Some(String::from_utf8_lossy(&content).into_owned())
    }

    /// The media type of the data resource at `path`, if there is one.
    pub fn media_type(&self, path: &str) -> Option<String> {
        let state = self.state();
        let resource = state.resources.get(path).filter(|r| !r.container)?;
        Some(resource.media_type.clone())
    }

    /// The paths of the resources created over HTTP, in the order in which they were.
    pub fn created(&self) -> Vec<String> {
        self.state().created.clone()
    }

    /// How often the content of the resource at `path` was stored.
    pub fn uploads(&self, path: &str) -> usize {
        self.state().stored.iter().filter(|p| *p == path).count()
    }

    /// The path of the member of the container at `container` that is called `name`, if there is one.
    pub fn member(&self, container: &str, name: &str) -> Option<String> {
        self.state().member(container, name)
    }

    /// The body of the last `PATCH`, if it was JSON.
    pub fn last_patch(&self) -> Option<Value> {
        self.state().last_patch.clone()
    }

    /// How many bytes the bodies of all answers have had together.
    pub fn sent(&self) -> u64 {
        self.state().sent
    }

    /// The patches of data resources that were applied, in the order in which they were.
    pub fn patches(&self) -> Vec<Bytes> {
        self.state().patches.clone()
    }

    /// Replaces the content of the data resource at `path` as somebody else would, with another version, which was
    /// modified at least a second after the one before, so that a date tells them apart.
    pub fn change(&self, path: &str, content: impl Into<Bytes>) {
        let mut state = self.state();
        state.versions += 1;
        let version = state.versions;
        let resource = state.resources.get_mut(path).expect("a resource");
        resource.data = content.into();
        resource.version = version;
        let later = resource.modified + Duration::from_secs(1);
        resource.modified = SystemTime::now().max(later);
    }

    /// Replaces the content of the data resource at `path`, but not its `ETag`, as no server should.
    pub fn tamper(&self, path: &str, content: impl Into<Bytes>) {
        let mut state = self.state();
        let resource = state.resources.get_mut(path).expect("a resource");
        resource.data = content.into();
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

    /// Makes the next requests fail in this order, or answers those for which this is `None`.
    pub fn plan(&self, failures: impl IntoIterator<Item = Option<Failure>>) {
        let mut failures: Vec<_> = failures.into_iter().collect();
        failures.reverse();
        self.state().failures = failures;
    }

    /// Every request so far, such as `GET /alice/?page=1`.
    pub fn requests(&self) -> Vec<String> {
        self.state().requests.clone()
    }

    /// The most requests that were answered at the same time.
    pub fn most_at_once(&self) -> usize {
        self.state().most_at_once
    }

    /// The access tokens that requests came with, each once, in the order in which they did.
    pub fn tokens(&self) -> Vec<String> {
        self.state().tokens.clone()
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

    /// Stops the server. After this, nothing accepts connections at its address.
    pub async fn stop(mut self) {
        self.task.abort();
        let _ = (&mut self.task).await;
    }

    /// Serves until the process ends.
    pub async fn run_forever(mut self) {
        let _ = (&mut self.task).await;
    }
}

fn lock(state: &Mutex<State>) -> MutexGuard<'_, State> {
    state.lock().unwrap_or_else(|e| e.into_inner())
}
