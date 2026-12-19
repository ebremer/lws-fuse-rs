//! Answering requests.

use std::io;
use std::net::SocketAddr;
use std::sync::Mutex;
use std::time::Duration;

use bytes::Bytes;
use http_body_util::channel::Channel;
use http_body_util::combinators::BoxBody;
use http_body_util::{BodyExt, Full};
use hyper::body::Incoming;
use hyper::header::{
    ACCEPT_RANGES, AUTHORIZATION, CONTENT_LENGTH, CONTENT_RANGE, CONTENT_TYPE, ETAG, HeaderName,
    LAST_MODIFIED, LINK, RANGE, RETRY_AFTER, WWW_AUTHENTICATE,
};
use hyper::{HeaderMap, Method, Request, Response, StatusCode};
use percent_encoding::percent_decode_str;
use serde_json::{Map, Value, json};

use crate::{Failure, Resource, Settings, State, lock};

const LWS: &str = "https://www.w3.org/ns/lws#";
const DCTERMS: &str = "http://purl.org/dc/terms/";
const PROFILE: &str = r#"application/ld+json; profile="https://www.w3.org/ns/lws/v1""#;
/// When everything was last modified, for `Last-Modified` and for listings.
const MODIFIED: (&str, &str) = ("Wed, 01 Jan 2025 00:00:00 GMT", "2025-01-01T00:00:00Z");

type Body = BoxBody<Bytes, io::Error>;

/// An answer before it is turned into HTTP.
struct Answer {
    status: StatusCode,
    headers: HeaderMap,
    body: Bytes,
}

impl Answer {
    fn status(status: u16) -> Self {
        Self {
            status: StatusCode::from_u16(status).expect("a valid status"),
            headers: HeaderMap::new(),
            body: Bytes::new(),
        }
    }

    fn header(mut self, name: HeaderName, value: impl AsRef<str>) -> Self {
        let value = value.as_ref().parse().expect("a valid header value");
        self.headers.append(name, value);
        self
    }

    fn body(mut self, body: impl Into<Bytes>) -> Self {
        self.body = body.into();
        self
    }
}

/// Answers one request. An error closes the connection.
pub async fn answer(
    request: Request<Incoming>,
    address: SocketAddr,
    state: &Mutex<State>,
) -> io::Result<Response<Body>> {
    let path = request.uri().path().to_owned();
    let query = request.uri().query().map(str::to_owned);
    let head = request.method() == Method::HEAD;
    let (answer, failure, settings) = {
        let mut state = lock(state);
        let target = request.uri().path_and_query().expect("a path");
        let line = format!("{} {target}", request.method());
        if state.settings.verbose {
            println!("{line}");
        }
        state.requests.push(line);
        let failure = state.failures.pop().flatten();
        let answer = match &failure {
            Some(Failure::Status(status)) => Answer::status(*status),
            Some(Failure::RetryAfter(status, after)) => {
                Answer::status(*status).header(RETRY_AFTER, after)
            }
            _ => state.serve(&request, &path, query.as_deref(), address),
        };
        (answer, failure, state.settings.clone())
    };
    tokio::time::sleep(settings.delay).await;
    match failure {
        Some(Failure::Disconnect) => return Err(io::Error::other("disconnected on purpose")),
        Some(Failure::Stall) => std::future::pending().await,
        _ => {}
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

impl State {
    fn serve(
        &self,
        request: &Request<Incoming>,
        path: &str,
        query: Option<&str>,
        address: SocketAddr,
    ) -> Answer {
        if !matches!(*request.method(), Method::GET | Method::HEAD) {
            return Answer::status(405);
        }
        let origin = format!("http://{address}");
        if path == "/storage" {
            return self.description(&origin);
        }
        if let Some(token) = &self.settings.required_token {
            let presented = request.headers().get(AUTHORIZATION);
            if presented.is_none_or(|p| *p != format!("Bearer {token}")) {
                return Answer::status(401).header(WWW_AUTHENTICATE, "Bearer");
            }
        }
        let Some(resource) = self.resources.get(path) else {
            return Answer::status(404);
        };
        if resource.container {
            self.listing(resource, path, query, &origin)
        } else {
            let answer = resource.describe(Answer::status(200), path, &self.settings, &origin);
            let range = request.headers().get(RANGE).and_then(|r| r.to_str().ok());
            resource.content(answer, range, &self.settings)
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
        let document = json!({
            "@context": ["https://www.w3.org/ns/cid/v1", "https://www.w3.org/ns/lws/v1"],
            "id": format!("{origin}/storage"),
            "type": "Storage",
            "service": [service],
        });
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
    fn kind(&self) -> &'static str {
        if self.container {
            "Container"
        } else {
            "DataResource"
        }
    }

    /// Adds the headers about the resource at `path`.
    fn describe(&self, answer: Answer, path: &str, settings: &Settings, origin: &str) -> Answer {
        let mut answer = answer
            .header(ETAG, format!("\"v{}\"", self.version))
            .header(LAST_MODIFIED, MODIFIED.0);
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
        answer = answer
            .header(LINK, format!(r#"<{LWS}{kind}>; rel="type"{own_type}"#))
            .header(
                LINK,
                format!(
                    r#"<{path}.meta>; rel="linkset"; type="application/linkset+json"{own_linkset}"#
                ),
            )
            .header(LINK, format!(r#"<{origin}/storage>; rel="{LWS}storage""#));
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
        answer.body(self.data.slice(first..end))
    }

    /// The resource at `path` as a member of its container's listing.
    fn listed(&self, path: &str, settings: &Settings) -> Value {
        let mut item = Map::new();
        item.insert("id".into(), path.into());
        item.insert("type".into(), self.kind().into());
        if settings.exposed_metadata {
            let name = path.trim_end_matches('/').rsplit('/').next();
            let name = percent_decode_str(name.unwrap_or_default()).decode_utf8_lossy();
            let title = json!({"@value": name, "@language": "en"});
            let date = "http://www.w3.org/2001/XMLSchema#dateTime";
            let modified = json!({"@value": "1999-12-31T23:59:59Z", "@type": date});
            item.insert(format!("{DCTERMS}title"), title);
            item.insert(format!("{DCTERMS}modified"), modified);
        }
        if !self.container {
            let mut representation = Map::new();
            representation.insert("format".into(), self.media_type.clone().into());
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
            item.insert("modified".into(), MODIFIED.1.into());
        }
        item.into()
    }
}
