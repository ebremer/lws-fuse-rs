//! Linksets, and moving a resource by a change to the `up` link in its own.

use hyper::header::{CONTENT_LOCATION, CONTENT_TYPE, ETAG, IF_MATCH};
use hyper::http::request::Parts;
use hyper::{HeaderMap, Method};
use serde_json::{Value, json};

use crate::answer::{Answer, LWS, child, name, text};
use crate::{Resource, State};

const LINKSET: &str = "application/linkset+json";

/// The path of the resource whose linkset would be at `path`.
pub fn linkset_of(path: &str) -> Option<&str> {
    path.strip_suffix(".meta")
}

impl State {
    /// Serves the linkset of the resource at `path`, or changes it.
    pub fn linkset(&mut self, request: &Parts, path: &str, body: &[u8], origin: &str) -> Answer {
        match request.method {
            Method::GET | Method::HEAD => self.links_at(path, origin),
            Method::PATCH => {
                self.last_patch = serde_json::from_slice(body).ok();
                let patched = self.patch(&request.headers, text(request, IF_MATCH), path, origin);
                patched.unwrap_or_else(Answer::status)
            }
            _ => Answer::status(405),
        }
    }

    /// The answer with the linkset of the resource at `path`.
    fn links_at(&self, path: &str, origin: &str) -> Answer {
        let resource = &self.resources[path];
        Answer::status(200)
            .header(CONTENT_TYPE, LINKSET)
            .header(ETAG, self.links_etag(resource))
            .body(self.links(resource, path, origin).to_string())
    }

    fn links_etag(&self, resource: &Resource) -> String {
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
        if !self.settings.user_defined_links {
            return json!({"linkset": [own]});
        }
        // First, where a client that did not look at the anchors would take it for the resource's own.
        own["anchor"] = format!("{origin}{path}").into();
        let about = json!({
            "anchor": format!("{origin}{path}#about"),
            "up": link(format!("{origin}/alice/elsewhere/")),
        });
        json!({"linkset": [about, own]})
    }

    /// Applies the last patch to the linkset of the resource at `path`. All that it may change is where
    /// the resource's own `up` link leads, which moves the resource. An error is a status.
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
        let before = self.links(resource, path, origin);
        let own = usize::from(self.settings.user_defined_links);
        let up = format!("/linkset/{own}/up/0/href");
        let mut links = before.clone();
        for operation in operations {
            let at = operation["path"].as_str().ok_or(400u16)?;
            let target = links.pointer_mut(at).ok_or(409u16)?;
            match operation["op"].as_str() {
                Some("test") if *target == operation["value"] => {}
                Some("test") => return Err(409),
                Some("replace") => *target = operation["value"].clone(),
                _ => return Err(422),
            }
        }
        let wanted = links.pointer(&up).and_then(Value::as_str);
        let wanted = wanted.ok_or(409u16)?.to_owned();
        if let (Some(up), Some(was)) = (links.pointer_mut(&up), before.pointer(&up)) {
            *up = was.clone();
        }
        if links != before {
            return Err(409); // the other links are the server's
        }
        let destination = wanted.strip_prefix(origin).unwrap_or(&wanted);
        self.relocate(path, destination, origin)
    }

    /// Moves the resource at `path` into the container at `destination`.
    fn relocate(&mut self, path: &str, destination: &str, origin: &str) -> Result<Answer, u16> {
        let resource = &self.resources[path];
        let movable = self.settings.movable.contains(&resource.kind());
        let target = self.resources.get(destination).filter(|r| r.container);
        if !movable || target.is_none() || self.is_within(destination, path) {
            return Err(409);
        }
        let container = resource.container;
        let from = resource.parent.clone().unwrap_or_default();
        self.versions += 1;
        let version = self.versions;
        let mut now = path.to_owned();
        if self.settings.new_ids_on_move {
            now = child(destination, &name(path), container);
            if self.resources.contains_key(&now) {
                now = child(destination, &format!("{}-{version}", name(path)), container);
            }
        }
        for changed in [from.as_str(), destination] {
            if let Some(container) = self.resources.get_mut(changed) {
                container.version = version;
            }
        }
        if let Some(moved) = self.resources.get_mut(path) {
            moved.parent = Some(destination.to_owned());
            moved.links_version = version;
        }
        if now == path {
            let etag = self.links_etag(&self.resources[path]);
            return Ok(Answer::status(204).header(ETAG, etag));
        }
        self.rename(path, &now);
        let moved = self.links_at(&now, origin);
        Ok(moved.header(CONTENT_LOCATION, format!("{now}.meta")))
    }

    /// Whether the resource at `path` is the one at `container`, or somewhere in it.
    pub fn is_within(&self, path: &str, container: &str) -> bool {
        let parent = |path: &str| self.resources.get(path)?.parent.clone();
        path == container || parent(path).is_some_and(|p| self.is_within(&p, container))
    }

    /// Gives the resource at `path`, and everything below it, the path `now`.
    fn rename(&mut self, path: &str, now: &str) {
        let renamed = |p: &str| {
            let below = path.ends_with('/') || p.len() == path.len();
            let rest = p.strip_prefix(path).filter(|_| below)?;
            Some(format!("{now}{rest}"))
        };
        for (p, mut resource) in std::mem::take(&mut self.resources) {
            let parent = resource.parent.as_deref().and_then(renamed);
            resource.parent = parent.or(resource.parent);
            let present = renamed(&p).unwrap_or_else(|| p.clone());
            if present != p {
                self.versions += 1;
                resource.version = self.versions;
                self.renamed.insert(p, present.clone());
            }
            self.resources.insert(present, resource);
        }
    }
}
