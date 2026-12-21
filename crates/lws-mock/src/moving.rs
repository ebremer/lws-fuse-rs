//! Moving a resource, which is done by a change to the `up` link in its linkset.

use hyper::header::{CONTENT_LOCATION, ETAG};

use crate::State;
use crate::answer::{Answer, child, name};

impl State {
    /// Moves the resource at `path` into the container at `destination`.
    pub fn relocate(&mut self, path: &str, destination: &str, origin: &str) -> Result<Answer, u16> {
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
        self.touch(&from);
        self.touch(destination);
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
