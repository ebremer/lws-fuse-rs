//! Answering requests.

use std::io;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use bytes::Bytes;
use http_body_util::channel::Channel;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{
    ACCEPT_RANGES, AUTHORIZATION, AsHeaderName, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG,
    HeaderName, IF_MATCH, IF_NONE_MATCH, IF_UNMODIFIED_SINCE, LAST_MODIFIED, LINK, LOCATION, RANGE,
    RETRY_AFTER, TRANSFER_ENCODING, WWW_AUTHENTICATE,
};
use hyper::http::request::Parts;
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use percent_encoding::{AsciiSet, NON_ALPHANUMERIC, percent_decode_str, utf8_percent_encode};
use serde_json::{Map, Value, json};

use crate::descriptions::described_at;
use crate::links::linkset_of;
use crate::patching::VCDIFF;
use crate::{AccessRules, Failure, PutCreates, Resource, Settings, State, lock};

pub const LWS: &str = "https://www.w3.org/ns/lws#";
const DCTERMS: &str = "http://purl.org/dc/terms/";
const PROFILE: &str = r#"application/ld+json; profile="https://www.w3.org/ns/lws/v1""#;
/// What stays as it is in a path (RFC 3986 `pchar`, but for `%`).
const ENCODED: &AsciiSet = &NON_ALPHANUMERIC
    .remove(b'-')
    .remove(b'.')
    .remove(b'_')
    .remove(b'~')
    .remove(b'!')
    .remove(b'$')
    .remove(b'&')
    .remove(b'\'')
    .remove(b'(')
    .remove(b')')
    .remove(b'*')
    .remove(b'+')
    .remove(b',')
    .remove(b';')
    .remove(b'=')
    .remove(b':')
    .remove(b'@');

type Body = BoxBody<Bytes, io::Error>;

/// An answer before it is turned into HTTP.
pub struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    pub fn status(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("a valid status"),
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }

    pub fn header(mut self, name: HeaderName, value: impl AsRef<str>) -> Self {
        let value = value.as_ref().parse().expect("a valid header value");
        self.headers.append(name, value);
        self
    }

    pub fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

/// Counts a request as being answered, as long as it lasts.
struct Answering<'a>(&'a Mutex<State>);

impl<'a> Answering<'a> {
    fn one_more(state: &'a Mutex<State>) -> Self {
        let mut counts = lock(state);
        counts.answering += 1;
        counts.most_at_once = counts.most_at_once.max(counts.answering);
        Self(state)
    }
}

impl Drop for Answering<'_> {
    fn drop(&mut self) {
        lock(self.0).answering -= 1;
    }
}

/// Answers one request. An error closes the connection.
pub async fn answer(
    request: Request<Incoming>,
    address: SocketAddr,
    state: &Mutex<State>,
) -> io::Result<Response<Body>> {
    let _answering = Answering::one_more(state);
    let (request, body) = request.into_parts();
    let head = request.method == Method::HEAD;
    let (failure, settings) = {
        let mut state = lock(state);
        let target = request.uri.path_and_query().expect("a path");
        let line = format!("{} {target}", request.method);
        if state.settings.verbose {
            println!("{line}");
        }
        state.requests.push(line);
        (state.failures.pop().flatten(), state.settings.clone())
    };
    if failure == Some(Failure::Stall) || settings.unanswered == Some(request.method.as_str()) {
        std::future::pending::<()>().await;
    }
    let body = received(body, settings.read_pause).await?;
    let answer = match &failure {
        Some(Failure::Status(status)) => Answer::status(*status),
        Some(Failure::RetryAfter(status, after)) => {
            Answer::status(*status).header(RETRY_AFTER, after)
        }
        _ => {
            let rewrite =
                settings.rewrite_turtle && text(&request, CONTENT_TYPE) == Some("text/turtle");
            let body = if rewrite && !body.is_empty() {
                [b"# As the server writes it\n", &body[..]].concat().into()
            } else {
                body
            };
            lock(state).serve(&request, body, address)
        }
    };
    wait(settings.delay).await;
    if failure == Some(Failure::Disconnect) {
        return Err(io::Error::other("disconnected on purpose"));
    }

    let mut response = Response::builder().status(answer.status);
    *response.headers_mut().expect("a valid response") = answer.headers;
    if !head || settings.content_length_on_head {
        let length = answer.body.len() as u64;
        response = response.header(CONTENT_LENGTH, settings.claimed_length.unwrap_or(length));
    }
    let body = if head {
        whole(Bytes::new())
    } else {
        lock(state).sent += answer.body.len() as u64;
        match (failure, settings.trickle) {
            (Some(Failure::CutBody), _) => half(answer.body, Duration::ZERO),
            (Some(Failure::StallBody), _) => half(answer.body, Duration::MAX),
            (_, Some(pause)) => trickled(answer.body, pause),
            // hyper checks the length of a body it knows the size of.
            _ if settings.claimed_length.is_some() => half(answer.body, Duration::MAX),
            _ => whole(answer.body),
        }
    };
    Ok(response.body(body).expect("a valid response"))
}

/// A request's body, read with a pause after each piece.
async fn received(mut body: Incoming, pause: Duration) -> io::Result<Bytes> {
    let mut received = Vec::new();
    while let Some(frame) = body.frame().await {
        if let Ok(piece) = frame.map_err(io::Error::other)?.into_data() {
            received.extend_from_slice(&piece);
        }
        wait(pause).await;
    }
    Ok(received.into())
}

/// Waits, but not at all for no time: on Windows that would take until the next tick of its clock, which can be
/// 15 ms away.
async fn wait(time: Duration) {
    if !time.is_zero() {
        tokio::time::sleep(time).await;
    }
}

fn whole(body: Bytes) -> Body {
    Full::new(body).map_err(|e| match e {}).boxed()
}

/// The first half of a body, then an error after `pause`.
fn half(body: Bytes, pause: Duration) -> Body {
    let (mut sender, channel) = Channel::new(1);
    tokio::spawn(async move {
        let _ = sender.send_data(body.slice(..body.len() / 2)).await;
        tokio::time::sleep(pause).await;
        sender.abort(io::Error::other("cut on purpose"));
    });
    channel.boxed()
}

fn trickled(body: Bytes, pause: Duration) -> Body {
    let (mut sender, channel) = Channel::new(1);
    tokio::spawn(async move {
        for piece in body.chunks(4) {
            tokio::time::sleep(pause).await;
            if sender.send_data(body.slice_ref(piece)).await.is_err() {
                return; // the client has read enough
            }
        }
    });
    channel.boxed()
}

pub fn text(request: &Parts, header: impl AsHeaderName) -> Option<&str> {
    request.headers.get(header)?.to_str().ok()
}

/// Whether a request is about a container, going by its links.
fn wants_container(request: &Parts) -> bool {
    let links = request.headers.get_all(LINK).iter();
    let container = format!("<{LWS}Container>");
    links.filter_map(|l| l.to_str().ok()).any(|link| {
        link.contains(&container) && (link.contains("rel=\"type\"") || link.contains("rel=type"))
    })
}

/// The name in a path: its last segment, decoded.
pub fn name(path: &str) -> String {
    let name = path.trim_end_matches('/').rsplit('/').next();
    let name = percent_decode_str(name.unwrap_or_default());
    name.decode_utf8_lossy().into_owned()
}

/// The path of `name` in the container at `parent`, where URIs mirror the hierarchy.
pub fn child(parent: &str, name: &str, container: bool) -> String {
    let encoded = utf8_percent_encode(name, ENCODED);
    format!("{parent}{encoded}{}", if container { "/" } else { "" })
}

impl State {
    fn serve(&mut self, request: &Parts, body: Bytes, address: SocketAddr) -> Answer {
        let path = request.uri.path();
        let origin = format!("http://{address}");
        let described = self.settings.storage_link.as_deref();
        if path == "/storage" || described.is_some_and(|url| url.ends_with(path)) {
            return self.description(&origin);
        }
        if let Some(token) = &self.settings.required_token {
            if text(request, AUTHORIZATION) != Some(&format!("Bearer {token}")) {
                return Answer::status(401).header(WWW_AUTHENTICATE, "Bearer");
            }
        }
        if let Some(refused) = self.check_access(request, &origin) {
            return refused;
        }
        let chunked = request.headers.contains_key(TRANSFER_ENCODING);
        if chunked && self.settings.length_required {
            return Answer::status(411);
        }
        if let Some(resource) = linkset_of(path).filter(|p| self.resources.contains_key(*p)) {
            return self.linkset(request, resource, &body, &origin);
        }
        if let Some(resource) = described_at(path) {
            let resource = self.resources.get_key_value(resource);
            let place = resource
                .and_then(|(p, r)| Some((p.clone(), r.description_place(p, &self.settings)?)));
            if let Some((resource, _)) = place.filter(|(_, place)| place == path) {
                return self.described(request, &resource, &body);
            }
        }
        if let Some(resource) = path
            .strip_suffix(".acl")
            .filter(|p| self.resources.contains_key(*p))
        {
            if self.settings.access_rules != AccessRules::None {
                return self.rules(request, resource, body);
            }
        }
        if !self.resources.contains_key(path) {
            if let Some(present) = self.renamed.get(path) {
                return Answer::status(301).header(LOCATION, present);
            }
        }
        match request.method {
            Method::POST => return self.create(request, path, body, &origin),
            Method::PUT => return self.replace(request, path, body, &origin),
            Method::DELETE => return self.delete(request, path),
            Method::PATCH => return self.patch_content(request, path, body),
            Method::OPTIONS => return self.patches_taken(path),
            Method::GET | Method::HEAD => {}
            _ => return Answer::status(405),
        }
        let Some(resource) = self.resources.get(path) else {
            return Answer::status(404);
        };
        if resource.container {
            self.listing(resource, path, request.uri.query(), &origin)
        } else {
            let answer = resource.describe(Answer::status(200), path, &self.settings, &origin);
            resource.content(answer, text(request, RANGE), &self.settings)
        }
    }

    /// Serves the access rules of the resource at `path`, if it has any of its own, or replaces them.
    fn rules(&mut self, request: &Parts, path: &str, body: Bytes) -> Answer {
        if request.method == Method::PUT {
            return self.write_rules(request, path, body);
        }
        let resource = &self.resources[path];
        match self.settings.rules_status {
            _ if !matches!(request.method, Method::GET | Method::HEAD) => Answer::status(405),
            Some(status) => Answer::status(status),
            None if !resource.own_rules => Answer::status(404),
            None if resource.rules.is_empty() => Answer::status(200)
                .header(CONTENT_TYPE, "text/turtle")
                .body("# Who may do what\n"),
            None => Answer::status(200)
                .header(CONTENT_TYPE, "text/turtle")
                .header(ETAG, rules_etag(&resource.rules))
                .body(resource.rules.clone()),
        }
    }

    /// Gives the resource at `path` the access rules in `body`, which is Turtle.
    fn write_rules(&mut self, request: &Parts, path: &str, body: Bytes) -> Answer {
        if let Some(status) = self.settings.rules_write_status {
            return Answer::status(status);
        }
        let media_type = text(request, CONTENT_TYPE).unwrap_or_default();
        if !["text/turtle", "application/n-triples"]
            .iter()
            .any(|t| media_type.starts_with(t))
        {
            return Answer::status(415);
        }
        let Ok(rules) = String::from_utf8(body.to_vec()) else {
            return Answer::status(400);
        };
        let forgets = self.settings.forgets_rules;
        let versions_required = self.settings.versions_required;
        let resource = self.resources.get_mut(path).expect("a resource");
        let content = resource.data.len();
        let had = resource.own_rules;
        let etag = had.then(|| rules_etag(&resource.rules));
        let if_match = text(request, IF_MATCH);
        let none = text(request, IF_NONE_MATCH) == Some("*");
        if (none && had) || if_match.is_some_and(|wanted| etag.as_deref() != Some(wanted)) {
            return Answer::status(412);
        }
        if versions_required && had && if_match.is_none() {
            return Answer::status(428);
        }
        if !forgets {
            (resource.own_rules, resource.rules) = (true, rules);
        }
        self.rules_written.push((path.to_owned(), content));
        Answer::status(if had { 204 } else { 201 })
    }

    /// Creates a resource in the container at `path`.
    fn create(&mut self, request: &Parts, path: &str, body: Bytes, origin: &str) -> Answer {
        if let Some(status) = self.settings.write_status {
            return Answer::status(status);
        }
        let Some(parent) = self.resources.get(path) else {
            return Answer::status(404);
        };
        if !parent.container || self.settings.refuse_post_to.as_deref() == Some(path) {
            return Answer::status(405);
        }
        let number = self.versions + 1;
        let container = wants_container(request);
        let mut wanted = text(request, "slug").map_or_else(|| format!("r{number}"), name);
        if self.settings.rename_on_create {
            wanted += "-srv";
        }
        let directory = if self.settings.flat_ids {
            format!("/id/{number}/")
        } else {
            path.to_owned()
        };
        let mut id = child(&directory, &wanted, container);
        // Taken by a member, or by one that has been moved to another container since.
        if self.member(path, &wanted).is_some() || self.resources.contains_key(&id) {
            id = child(&directory, &format!("{wanted}-{number}"), container);
        }
        self.add_new(request, &id, path, container, body, origin)
    }

    /// Creates the resource that a `PUT` to `path` did not find.
    fn create_at(&mut self, request: &Parts, path: &str, body: Bytes, origin: &str) -> Answer {
        let mut container = path.ends_with('/');
        if wants_container(request) != container {
            return Answer::status(400);
        }
        let above = path.trim_end_matches('/').rfind('/').unwrap_or(0);
        let (mut parent, mut id) = (&path[..=above], path.to_owned());
        match self.settings.put_creates {
            PutCreates::Nothing => return Answer::status(404),
            PutCreates::WhatIsAskedFor => {}
            PutCreates::InTheRoot => {
                parent = crate::ROOT;
                id = child(parent, &name(path), container);
            }
            PutCreates::OnlyFiles => container = false,
        }
        if !self.resources.get(parent).is_some_and(|r| r.container) {
            return Answer::status(404);
        }
        self.add_new(request, &id, parent, container, body, origin)
    }

    /// Adds a resource at `id` to the container at `parent`.
    fn add_new(
        &mut self,
        request: &Parts,
        id: &str,
        parent: &str,
        container: bool,
        body: Bytes,
        origin: &str,
    ) -> Answer {
        self.versions += 1;
        let resource = Resource {
            container,
            parent: Some(parent.to_owned()),
            data: if container { Bytes::new() } else { body },
            media_type: text(request, CONTENT_TYPE).unwrap_or_default().to_owned(),
            version: self.versions,
            links_version: self.versions,
            links: Vec::new(),
            description: String::new(),
            description_version: self.versions,
            own_rules: false,
            rules: String::new(),
            modified: SystemTime::now(),
        };
        let mut answer = resource.describe(Answer::status(201), id, &self.settings, origin);
        if !self.settings.links_on_creation {
            answer.headers.remove(LINK);
        }
        if !self.settings.omit_location {
            let elsewhere = self.settings.location_origin.as_deref().unwrap_or_default();
            answer = answer.header(LOCATION, format!("{elsewhere}{id}"));
        }
        if !self.settings.etag_on_writes {
            answer.headers.remove(ETAG);
            answer.headers.remove(LAST_MODIFIED);
        }
        self.resources.insert(id.to_owned(), resource);
        self.touch(parent);
        self.created.push(id.to_owned());
        self.stored.push(id.to_owned());
        answer
    }

    /// Replaces the content of the resource at `path`.
    fn replace(&mut self, request: &Parts, path: &str, body: Bytes, origin: &str) -> Answer {
        if let Some(status) = self.settings.write_status {
            return Answer::status(status);
        }
        let current = self.resources.get_mut(path);
        let etag = current.as_ref().map(|r| r.etag());
        let if_match = text(request, IF_MATCH);
        let refused = text(request, IF_NONE_MATCH) == Some("*") && etag.is_some();
        if refused || if_match.is_some_and(|wanted| etag.as_deref() != Some(wanted)) {
            return Answer::status(412);
        }
        let Some(resource) = current else {
            return self.create_at(request, path, body, origin);
        };
        if resource.container {
            return Answer::status(409);
        }
        if is_modified_since(request, resource.modified) {
            return Answer::status(412);
        }
        let dated = text(request, IF_UNMODIFIED_SINCE).is_some();
        if self.settings.versions_required && if_match.is_none() && !dated {
            return Answer::status(428);
        }
        self.versions += 1;
        resource.data = body;
        resource.media_type = text(request, CONTENT_TYPE).unwrap_or_default().to_owned();
        resource.version = self.versions;
        resource.modified = SystemTime::now();
        self.stored.push(path.to_owned());
        let answer = Answer::status(204);
        if !self.settings.etag_on_writes {
            return answer;
        }
        let modified = httpdate::fmt_http_date(resource.modified);
        let answer = answer.header(LAST_MODIFIED, modified);
        match resource.shown_etag(&self.settings) {
            Some(etag) => answer.header(ETAG, etag),
            None => answer,
        }
    }

    /// The path of the member of the container at `container` that is called `wanted`.
    pub fn member(&self, container: &str, wanted: &str) -> Option<String> {
        let mut members = self.resources.iter();
        let member =
            members.find(|(p, r)| r.parent.as_deref() == Some(container) && name(p) == wanted)?;
        Some(member.0.clone())
    }

    fn delete(&mut self, request: &Parts, path: &str) -> Answer {
        if let Some(status) = self.settings.delete_status {
            return Answer::status(status);
        }
        if path == crate::ROOT {
            return Answer::status(405);
        }
        if self
            .undeletable
            .iter()
            .any(|kept| self.is_within(path, kept))
        {
            return Answer::status(403);
        }
        let etag = self.resources.get(path).map(Resource::etag);
        let if_match = text(request, IF_MATCH);
        if if_match.is_some_and(|wanted| etag.as_deref() != Some(wanted)) {
            return Answer::status(412);
        }
        let modified = self.resources.get(path).map(|r| r.modified);
        if modified.is_some_and(|modified| is_modified_since(request, modified)) {
            return Answer::status(412);
        }
        if etag.is_none() {
            return Answer::status(404);
        }
        let whole = self.settings.delete_members_too || text(request, "depth") == Some("infinity");
        let mut members = self.resources.values();
        if !whole && members.any(|r| r.parent.as_deref() == Some(path)) {
            return Answer::status(409);
        }
        let parent = self.resources.get(path).and_then(|r| r.parent.clone());
        self.remove_with_members(path);
        if let Some(parent) = parent {
            self.touch(&parent);
        }
        Answer::status(204)
    }

    /// Notes that what is in the container at `path` has changed, if the server shows that in its date: at least a
    /// second after the one before, so that a date with whole seconds tells them apart.
    pub(crate) fn touch(&mut self, path: &str) {
        if !self.settings.touches_containers {
            return;
        }
        self.versions += 1;
        let version = self.versions;
        if let Some(container) = self.resources.get_mut(path) {
            let later = container.modified + Duration::from_secs(1);
            container.modified = SystemTime::now().max(later);
            container.version = version;
        }
    }

    fn remove_with_members(&mut self, path: &str) {
        self.resources.remove(path);
        let members = self.resources.iter();
        let members = members.filter(|(_, r)| r.parent.as_deref() == Some(path));
        for member in members.map(|(p, _)| p.clone()).collect::<Vec<_>>() {
            self.remove_with_members(&member);
        }
    }

    fn description(&self, origin: &str) -> Answer {
        let earlier = self.settings.earlier_draft_media;
        let root = self.settings.description_root.clone();
        let mut service = json!({
            "type": "StorageRoot",
            "serviceEndpoint": root.unwrap_or_else(|| format!("{origin}{}", crate::ROOT)),
        });
        if !earlier {
            service["conformsTo"] = self.settings.root_conforms_to.clone();
        }
        let mut document = json!({
            "@context": ["https://www.w3.org/ns/cid/v1", "https://www.w3.org/ns/lws/v1"],
            "id": format!("{origin}/storage"),
            "type": "Storage",
            "service": [service],
        });
        let mut capabilities = Vec::new();
        if !self.settings.movable.is_empty() {
            let mut capability = json!({
                "type": "MoveResource",
                "appliesTo": self.settings.movable,
                "preservesIdentifier": !self.settings.new_ids_on_move,
            });
            if !self.settings.move_conforms_to.is_null() {
                capability["conformsTo"] = self.settings.move_conforms_to.clone();
            }
            capabilities.push(capability);
        }
        let described = !self.settings.patches_undescribed;
        if let Some(window) = self.settings.patch_window.filter(|_| described) {
            capabilities.push(json!({
                "type": "https://halcyon.is/ns/PatchFormats",
                "https://halcyon.is/ns/patchFormat": ["application/json-patch+json", VCDIFF],
                "https://halcyon.is/ns/maxPatchable": window,
            }));
        }
        if !capabilities.is_empty() {
            document["capability"] = capabilities.into();
        }
        let media_type = if earlier {
            "application/lws+cid"
        } else {
            "application/cid"
        };
        Answer::status(200)
            .header(CONTENT_TYPE, media_type)
            .body(document.to_string())
    }

    /// One page of a container's listing.
    fn listing(
        &self,
        container: &Resource,
        path: &str,
        query: Option<&str>,
        origin: &str,
    ) -> Answer {
        let settings = &self.settings;
        let mut answer = container.describe(Answer::status(200), path, settings, origin);
        let members = self.resources.iter();
        let members = members.filter(|(_, r)| r.parent.as_deref() == Some(path));
        let mut members: Vec<_> = members.collect();
        let total = members.len();
        if settings.page_size > 0 {
            let page = query.and_then(|q| q.strip_prefix("page="));
            let page: usize = page.and_then(|p| p.parse().ok()).unwrap_or(0);
            let shown = page * settings.page_size..(page + 1) * settings.page_size;
            answer = answer.header(LINK, format!(r#"<{path}?page=0>; rel="first""#));
            if shown.end < total {
                let next = format!(r#"<{path}?page={}>; rel="next""#, page + 1);
                answer = answer.header(LINK, next);
            }
            members = members
                .drain(shown.start.min(total)..shown.end.min(total))
                .collect();
        }
        if let Some(next) = &settings.next_page {
            answer = answer.header(LINK, format!(r#"<{next}>; rel="next""#));
        }
        let items: Vec<_> = members.iter().map(|(p, r)| r.listed(p, settings)).collect();
        let document = json!({
            "@context": "https://www.w3.org/ns/lws/v1",
            "id": path,
            "type": "Container",
            "totalItems": total,
            "items": items,
        });
        let media_type = if settings.earlier_draft_media {
            "application/lws+json"
        } else {
            PROFILE
        };
        let overridden = self.listings.get(path).cloned();
        answer
            .header(CONTENT_TYPE, media_type)
            .body(overridden.unwrap_or_else(|| document.to_string()))
    }
}

impl Resource {
    pub fn kind(&self) -> &'static str {
        if self.container {
            "Container"
        } else {
            "DataResource"
        }
    }

    pub fn etag(&self) -> String {
        format!("\"v{}\"", self.version)
    }

    /// The `ETag` as the server shows it, if it does.
    fn shown_etag(&self, settings: &Settings) -> Option<String> {
        let weak = if settings.weak_etags { "W/" } else { "" };
        let shown = !settings.no_etags || self.container;
        shown.then(|| format!("{weak}{}", self.etag()))
    }

    /// Adds the headers about the resource at `path`.
    fn describe(&self, answer: Answer, path: &str, settings: &Settings, origin: &str) -> Answer {
        let mut answer = answer;
        if !(self.container && settings.no_dates_on_containers) {
            answer = answer.header(LAST_MODIFIED, httpdate::fmt_http_date(self.modified));
        }
        if let Some(etag) = self.shown_etag(settings) {
            answer = answer.header(ETAG, etag);
        }
        let kind = self.kind();
        let (mut own_type, mut own_linkset) = (String::new(), String::new());
        if settings.user_defined_links {
            // First, where a client that ignored anchors would take them for the resource's own.
            let other = if self.container {
                "DataResource"
            } else {
                "Container"
            };
            let about = format!("{origin}{path}#about");
            let next = format!(r#"<{origin}/alice/elsewhere>; rel="next"; anchor="{about}""#);
            let typed = format!(r#"<{LWS}{other}>; rel="type"; anchor="{about}""#);
            answer = answer.header(LINK, next).header(LINK, typed);
            own_type = format!(r#"; anchor="{path}""#);
            own_linkset = format!(r#"; anchor="{origin}{path}""#);
        }
        let linkset = settings.linkset_origin.as_deref().unwrap_or_default();
        let linkset = format!("<{linkset}{path}.meta>");
        let json = r#"type="application/linkset+json""#;
        let storage = settings.storage_link.clone();
        let storage = storage.unwrap_or_else(|| format!("{origin}/storage"));
        answer = answer
            .header(LINK, format!(r#"<{LWS}{kind}>; rel="type"{own_type}"#))
            .header(
                LINK,
                format!(r#"{linkset}; rel="linkset"; {json}{own_linkset}"#),
            )
            .header(LINK, format!(r#"<{storage}>; rel="{LWS}storage""#));
        if let Some(place) = self.description_place(path, settings) {
            let origin = settings.description_origin.as_deref().unwrap_or_default();
            answer = answer.header(LINK, format!(r#"<{origin}{place}>; rel="describedby""#));
        }
        if !settings.links_apart {
            for link in &self.links {
                answer = answer.header(LINK, link.header(&format!("{origin}{path}")));
            }
        }
        if let Some(relation) = settings.own_relation {
            answer = answer.header(LINK, format!(r#"<{path}.own>; rel="{relation}""#));
        }
        let shows_rules = match settings.access_rules {
            AccessRules::None => false,
            AccessRules::Linked => true,
            AccessRules::LinkedIfAny => self.own_rules,
        };
        if shows_rules {
            let origin = settings.rules_origin.as_deref().unwrap_or_default();
            answer = answer.header(LINK, format!(r#"<{origin}{path}.acl>; rel="acl""#));
        }
        match &self.parent {
            Some(parent) => answer.header(LINK, format!(r#"<{parent}>; rel="up""#)),
            None => answer,
        }
    }

    /// Adds the content, or the range of it asked for.
    fn content(&self, answer: Answer, range: Option<&str>, settings: &Settings) -> Answer {
        let answer = answer
            .header(CONTENT_TYPE, &self.media_type)
            .header(ACCEPT_RANGES, "bytes");
        let range = range.and_then(|r| r.strip_prefix("bytes=")?.split_once('-'));
        let range =
            range.and_then(|(a, b)| Some((a.parse::<usize>().ok()?, b.parse::<usize>().ok()?)));
        let Some((first, last)) = range.filter(|_| !settings.ignore_range) else {
            return answer.body(self.data.clone());
        };
        let (first, size) = (first + settings.range_shift, self.data.len());
        if first >= size {
            let mut answer = answer.header(CONTENT_RANGE, format!("bytes */{size}"));
            answer.status = StatusCode::RANGE_NOT_SATISFIABLE;
            return answer;
        }
        let mut end = last.saturating_add(1).min(size);
        if let Some(most) = settings.max_range {
            end = end.min(first + most);
        }
        let mut answer = answer.header(CONTENT_RANGE, format!("bytes {first}-{}/{size}", end - 1));
        answer.status = StatusCode::PARTIAL_CONTENT;
        if settings.anonymous_ranges {
            answer.headers.remove(ETAG);
        }
        answer.body(self.data.slice(first..end))
    }

    /// The resource at `path` as a member of its container's listing.
    fn listed(&self, path: &str, settings: &Settings) -> Value {
        let mut item = Map::new();
        item.insert("id".into(), path.into());
        item.insert("type".into(), self.kind().into());
        if settings.exposed_metadata {
            let title = json!({"@value": name(path), "@language": "en"});
            let date = "http://www.w3.org/2001/XMLSchema#dateTime";
            let modified = json!({"@value": "1999-12-31T23:59:59Z", "@type": date});
            item.insert(format!("{DCTERMS}title"), title);
            item.insert(format!("{DCTERMS}modified"), modified);
        }
        if !self.container {
            let mut representation = Map::new();
            let media_type = self.media_type.split(';').next().unwrap_or_default();
            representation.insert("format".into(), media_type.into());
            if !settings.minimal_listing {
                representation.insert("size".into(), self.data.len().into());
            }
            if settings.earlier_draft_media {
                item.extend(representation);
            } else {
                item.insert("representations".into(), json!([representation]));
            }
        }
        if !settings.minimal_listing {
            let mut modified = rfc3339(self.modified);
            if settings.precise_dates {
                let since = self.modified.duration_since(UNIX_EPOCH).unwrap_or_default();
                let fraction = format!(".{:09}Z", since.subsec_nanos());
                modified = modified.replace('Z', &fraction);
            }
            item.insert("modified".into(), modified.into());
        }
        item.into()
    }
}

/// The `ETag` of access rules that say this.
fn rules_etag(rules: &str) -> String {
    use std::hash::{DefaultHasher, Hash, Hasher};
    let mut hasher = DefaultHasher::new();
    rules.hash(&mut hasher);
    format!("\"rules-{:x}\"", hasher.finish())
}

/// Whether a change has to be refused, as what it is about was modified later than its `If-Unmodified-Since` says. As
/// in the header, only whole seconds count, and it does not count next to an `If-Match` (RFC 9110, 13.1.4).
fn is_modified_since(request: &Parts, modified: SystemTime) -> bool {
    let since = text(request, IF_UNMODIFIED_SINCE).and_then(|t| httpdate::parse_http_date(t).ok());
    let seconds = |time: SystemTime| {
        time.duration_since(UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    };
    let since = since.filter(|_| !request.headers.contains_key(IF_MATCH));
    since.is_some_and(|since| seconds(modified) > seconds(since))
}

/// A date such as `2025-01-01T00:00:00Z`.
fn rfc3339(time: SystemTime) -> String {
    const MONTHS: &str = "JanFebMarAprMayJunJulAugSepOctNovDec";
    let date = httpdate::fmt_http_date(time); // such as `Wed, 01 Jan 2025 00:00:00 GMT`
    let month = MONTHS.find(&date[8..11]).expect("a month") / 3 + 1;
    let (day, year, clock) = (&date[5..7], &date[12..16], &date[17..25]);
    format!("{year}-{month:02}-{day}T{clock}Z")
}
