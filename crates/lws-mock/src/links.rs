//! Linksets: the links of a resource, of which some are the server's, and the others are from clients.

use hyper::header::{CONTENT_TYPE, ETAG, IF_MATCH};
use hyper::http::request::Parts;
use hyper::{HeaderMap, Method};
use serde_json::{Map, Value, json};

use crate::answer::{Answer, LWS, text};
use crate::{Descriptions, Resource, Settings, State};

const LINKSET: &str = "application/linkset+json";

/// A link that a client has made.
#[derive(Debug, Clone, PartialEq)]
pub struct UserLink {
    /// What it is about: empty for the resource itself, `#...` for a part of it, or else a URI.
    pub about: String,
    pub relation: String,
    /// With `href` and any other attributes.
    pub target: Value,
}

impl UserLink {
    /// As a `Link` header of the resource at `url`.
    pub fn header(&self, url: &str) -> String {
        let href = self.target["href"].as_str().unwrap_or_default();
        let mut header = format!(r#"<{href}>; rel="{}""#, self.relation);
        if !self.about.is_empty() {
            header += &format!(r#"; anchor="{}""#, self.anchor(url));
        }
        for (name, value) in self.target.as_object().into_iter().flatten() {
            if let Some(value) = value.as_str().filter(|_| name != "href") {
                header += &format!(r#"; {name}="{value}""#);
            }
        }
        header
    }

    fn anchor(&self, url: &str) -> String {
        match self.about.as_str() {
            part if part.is_empty() || part.starts_with('#') => format!("{url}{part}"),
            other => other.to_owned(),
        }
    }
}

/// The path of the resource whose linkset would be at `path`.
pub fn linkset_of(path: &str) -> Option<&str> {
    path.strip_suffix(".meta")
}

/// The links of a linkset by whose they are.
struct Split {
    from_server: Map<String, Value>,
    from_clients: Vec<UserLink>,
}

impl State {
    /// Serves the linkset of the resource at `path`, or changes it.
    pub fn linkset(&mut self, request: &Parts, path: &str, body: &[u8], origin: &str) -> Answer {
        match request.method {
            Method::GET | Method::HEAD => match self.settings.linkset_status {
                Some(status) => Answer::status(status),
                None => self.links_at(path, origin),
            },
            Method::PATCH => {
                self.last_patch = serde_json::from_slice(body).ok();
                let patched = self.patch(&request.headers, text(request, IF_MATCH), path, origin);
                patched.unwrap_or_else(Answer::status)
            }
            _ => Answer::status(405),
        }
    }

    /// The answer with the linkset of the resource at `path`.
    pub fn links_at(&self, path: &str, origin: &str) -> Answer {
        let resource = &self.resources[path];
        let mut links = self.links(resource, path, origin);
        if let Some(elsewhere) = &self.settings.anchor_origin {
            for context in links["linkset"].as_array_mut().into_iter().flatten() {
                context["anchor"] = format!("{elsewhere}{path}").into();
            }
        }
        Answer::status(200)
            .header(CONTENT_TYPE, LINKSET)
            .header(ETAG, self.links_etag(resource))
            .body(links.to_string())
    }

    pub fn links_etag(&self, resource: &Resource) -> String {
        let weak = if self.settings.weak_linkset_etags {
            "W/"
        } else {
            ""
        };
        format!("{weak}\"links{}\"", resource.links_version)
    }

    fn links(&self, resource: &Resource, path: &str, origin: &str) -> Value {
        let link = |href: String| json!([{"href": href}]);
        let mut own = json!({
            "anchor": path,
            "type": link(format!("{LWS}{}", resource.kind())),
            "linkset": [{"href": format!("{path}.meta"), "type": LINKSET}],
        });
        if let Some(parent) = &resource.parent {
            own["up"] = link(parent.clone());
        }
        if let Some(place) = resource.description_place(path, &self.settings) {
            own["describedby"] = link(place);
        }
        if let Some(relation) = self.settings.own_relation {
            own[relation] = link(format!("{path}.own"));
        }
        let mut contexts = Vec::new();
        if self.settings.user_defined_links {
            // First, where a client that did not look at the anchors would take it for the resource's own.
            own["anchor"] = format!("{origin}{path}").into();
            contexts.push(json!({
                "anchor": format!("{origin}{path}#about"),
                "up": link(format!("{origin}/alice/elsewhere/")),
            }));
        }
        let first = contexts.len();
        contexts.push(own);
        for user_link in &resource.links {
            let anchor = user_link.anchor(&format!("{origin}{path}"));
            let place = if user_link.about.is_empty() {
                first
            } else {
                let known = contexts.iter().position(|c| c["anchor"] == anchor);
                known.unwrap_or_else(|| {
                    contexts.push(json!({ "anchor": anchor }));
                    contexts.len() - 1
                })
            };
            let targets = &mut contexts[place][&user_link.relation];
            match targets.as_array_mut() {
                Some(targets) => targets.push(user_link.target.clone()),
                None => *targets = json!([user_link.target]),
            }
        }
        json!({ "linkset": contexts })
    }

    /// Applies the last patch to the linkset of the resource at `path`. Of the server's own links it may
    /// only change where `up` leads, which moves the resource. An error is a status.
    fn patch(
        &mut self,
        headers: &HeaderMap,
        if_match: Option<&str>,
        path: &str,
        origin: &str,
    ) -> Result<Answer, u16> {
        if let Some(status) = self.settings.move_status {
            return Err(status);
        }
        let media_type = headers.get(CONTENT_TYPE).map(|m| m.as_bytes());
        if media_type != Some(b"application/json-patch+json") {
            return Err(415);
        }
        let resource = &self.resources[path];
        let etag = self.links_etag(resource);
        let weak = etag.starts_with("W/");
        if if_match.is_none() && !weak {
            return Err(428); // which the specification allows
        }
        if if_match.is_some_and(|wanted| wanted != etag || weak) {
            return Err(412);
        }
        let Some(Value::Array(operations)) = &self.last_patch else {
            return Err(400);
        };
        let mut links = self.links(resource, path, origin);
        let before = split(&links, path, origin, &self.settings)?.from_server;
        for operation in operations {
            apply(operation, &mut links)?;
        }
        let Split {
            mut from_server,
            mut from_clients,
        } = split(&links, path, origin, &self.settings)?;
        let up = from_server.get("up").and_then(|up| up[0]["href"].as_str());
        let up = up.map(|up| up.strip_prefix(origin).unwrap_or(up).to_owned());
        if let Some(was) = before.get("up") {
            from_server.insert("up".into(), was.clone());
        }
        if from_server != before || (up.is_none() && resource.parent.is_some()) {
            return Err(409); // these are the server's
        }
        if self.settings.simple_links {
            from_clients.retain(|link| link.about.is_empty());
            for link in &mut from_clients {
                link.target = json!({"href": link.target["href"]});
            }
        }
        let moved = up.filter(|up| Some(up) != resource.parent.as_ref());
        self.versions += 1;
        let version = self.versions;
        if let Some(resource) = self.resources.get_mut(path) {
            resource.links = from_clients;
            resource.links_version = version;
        }
        if let Some(destination) = moved {
            return self.relocate(path, &destination, origin);
        }
        let etag = self.links_etag(&self.resources[path]);
        Ok(Answer::status(204).header(ETAG, etag))
    }
}

/// Tells the links in the linkset of the resource at `path` apart.
fn split(linkset: &Value, path: &str, origin: &str, settings: &Settings) -> Result<Split, u16> {
    let mut split = Split {
        from_server: Map::new(),
        from_clients: Vec::new(),
    };
    for context in linkset["linkset"].as_array().ok_or(422u16)? {
        let anchor = context["anchor"].as_str().ok_or(422u16)?;
        let about = anchor.strip_prefix(origin).unwrap_or(anchor);
        let about = match about.strip_prefix(path) {
            Some(part) if part.is_empty() || part.starts_with('#') => part,
            _ => anchor,
        };
        for (relation, targets) in context.as_object().into_iter().flatten() {
            if relation == "anchor" {
                continue;
            }
            let has_descriptions =
                settings.descriptions != Descriptions::None && !settings.links_apart;
            let is_description = relation == "describedby" && has_descriptions;
            let of_server = is_description
                || ["linkset", "up"].contains(&relation.as_str())
                || settings.own_relation == Some(relation);
            let fixed = about == "#about" && settings.user_defined_links;
            if fixed || (about.is_empty() && of_server) {
                let name = if fixed { about } else { relation };
                split.from_server.insert(name.into(), targets.clone());
                continue;
            }
            for target in targets.as_array().ok_or(422u16)? {
                let href = target["href"].as_str().ok_or(422u16)?;
                if about.is_empty() && relation == "type" && href.starts_with(LWS) {
                    split.from_server.insert(href.into(), Value::Null);
                    continue;
                }
                split.from_clients.push(UserLink {
                    about: about.to_owned(),
                    relation: relation.clone(),
                    target: target.clone(),
                });
            }
        }
    }
    Ok(split)
}

/// Applies an operation of a JSON Patch (RFC 6902): those that clients need here.
fn apply(operation: &Value, document: &mut Value) -> Result<(), u16> {
    let path = operation["path"].as_str().ok_or(400u16)?;
    let value = operation["value"].clone();
    match operation["op"].as_str() {
        Some("test") if document.pointer(path) == Some(&value) => {}
        Some("test") => return Err(409),
        Some("replace") => *document.pointer_mut(path).ok_or(409u16)? = value,
        Some("remove") => {
            let (parent, name) = path.rsplit_once('/').ok_or(400u16)?;
            let name = name.replace("~1", "/").replace("~0", "~");
            let removed = match document.pointer_mut(parent).ok_or(409u16)? {
                Value::Object(members) => members.remove(&name),
                Value::Array(list) => {
                    let i: usize = name.parse().map_err(|_| 409u16)?;
                    (i < list.len()).then(|| list.remove(i))
                }
                _ => None,
            };
            removed.ok_or(409u16)?;
        }
        Some("add") => {
            let (parent, name) = path.rsplit_once('/').ok_or(400u16)?;
            let name = name.replace("~1", "/").replace("~0", "~");
            match document.pointer_mut(parent).ok_or(409u16)? {
                Value::Array(list) if name == "-" => list.push(value),
                Value::Object(members) => {
                    members.insert(name, value);
                }
                _ => return Err(409),
            }
        }
        _ => return Err(422),
    }
    Ok(())
}
