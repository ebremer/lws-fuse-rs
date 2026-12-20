//! Moving to another directory.
//!
//! In LWS a resource is moved by changing the `up` link in its linkset, which leads to the container it
//! is in. That is one step for the server, whatever the size, and the resource stays what it is. Not
//! every storage allows it, and there is no such thing for another name.

use lws_client::model::UpdateResult;
use lws_client::{Error as RequestError, JsonPatch, JsonPointer, Url};
use serde_json::Value;
use tracing::{debug, info, warn};

use super::request::Twice;
use super::write::Expected;
use super::{Member, Storage};
use crate::{Error, ErrorKind, Result, StoragePath};

pub(super) const LINKSET: &str = "application/linkset+json";

/// What is to be changed to move a resource.
struct Links {
    /// The URL of the resource.
    resource: Url,
    /// The URL of its linkset.
    linkset: Url,
    etag: Option<String>,
    up: UpLink,
}

/// The link to the container that a resource is in, as its linkset has it.
#[derive(Debug, PartialEq)]
struct UpLink {
    /// Where in the linkset the links of this resource are. There can be those of others, too.
    context: JsonPointer,
    /// The resource that they are said to be about, as it is written there.
    anchor: Option<String>,
    /// Where in the linkset the link's target is, and the target as it is written there.
    target: JsonPointer,
    href: String,
}

impl Storage {
    /// Whether the server lets clients move files, or directories, to another directory. It has to say
    /// so, in a version of LWS that this client knows.
    pub async fn can_move(&self, directory: bool) -> bool {
        let movable = self.abilities().await.unwrap_or_default().movable;
        if directory {
            movable.directories
        } else {
            movable.files
        }
    }

    /// Moves the file or directory at `path`, with everything in it, into the directory at `to`, where
    /// it keeps its name. Only to be called if it [can be moved](Self::can_move), and if there is
    /// nothing with this name in `to`.
    ///
    /// Returns its new path, or `None` if the server has refused, for a reason that does not keep
    /// anybody from copying it.
    pub async fn relocate(
        &self,
        path: &StoragePath,
        directory: bool,
        to: &StoragePath,
    ) -> Result<Option<StoragePath>> {
        let Some((_, name)) = path.split() else {
            let message = "the root of the storage cannot be moved";
            return Err(Error::new(ErrorKind::Forbidden, message));
        };
        let wanted = to.child(name)?;
        let was = self.url_of(path).await?;
        let relocated = self.change_parent(path, to).await;
        let now = match relocated {
            Ok(Some(now)) if self.is_ours(&now) => now,
            other => {
                // If only the answer was lost, it has been moved.
                self.tree.forget(path);
                self.tree.forget(&wanted);
                let Some(now) = other? else {
                    return Ok(None);
                };
                warn!("The server has moved {path} out of the storage, to {now}");
                return Ok(Some(wanted));
            }
        };
        let chosen = self.place_of_new(&wanted, &now, directory).await;
        self.tree.remove(path);
        if let (Some(was), Some((parent, _))) = (was, path.split()) {
            self.names.remove(&parent, name, &was);
            if directory {
                self.names.moved(path, &chosen, &was, &now);
            }
        }
        let member = Member {
            name: chosen.split().map_or(name, |(_, name)| name).to_owned(),
            url: now,
            directory,
            // The server is asked for these when somebody wants to know.
            size: None,
            modified: None,
            media_type: None,
        };
        self.tree.put(&chosen, member);
        Ok(Some(chosen))
    }

    /// Changes the `up` link of what is at `path`. Returns its URL after that, or `None` if the server
    /// has refused.
    async fn change_parent(&self, path: &StoragePath, to: &StoragePath) -> Result<Option<Url>> {
        let missing = || Error::new(ErrorKind::NotFound, format!("no such file: {path}"));
        let url = self.url_of(path).await?.ok_or_else(missing)?;
        let destination = self.container_url(to).await?;
        let mut first = true;
        loop {
            let Some(links) = self.links(path, &url).await? else {
                return Ok(None);
            };
            let parent = links.linkset.join(&links.up.href);
            if !first && parent.is_ok_and(|parent| parent == destination) {
                return Ok(Some(links.resource)); // the answer was lost, or someone else was faster
            }
            let refused = match self.patch(&links, &destination).await {
                Ok(answer) => {
                    let now = new_url(&links.resource, &destination, &answer);
                    return Ok(Some(now.unwrap_or(links.resource)));
                }
                Err(e) => e,
            };
            if first && (refused.kind() == ErrorKind::Changed || is_answer_lost(&refused)) {
                debug!("{refused}; looking at the links of {path} again");
                first = false;
                continue;
            }
            return match status(&refused) {
                // Everything else that a server can say to a move that it does not make.
                Some(400 | 405 | 409 | 415 | 422 | 428 | 501) => {
                    info!("{refused}; copying {path} instead of moving it");
                    Ok(None)
                }
                Some(412) => Err(refused.meaning(
                    ErrorKind::Changed,
                    format!("{path} keeps changing on the server, so it is not moved"),
                )),
                _ => Err(refused),
            };
        }
    }

    /// The links of the resource at `url`, or `None` if they cannot be changed here.
    async fn links(&self, path: &StoragePath, url: &Url) -> Result<Option<Links>> {
        let found = self.head(url).await?;
        let Some(linkset) = found.linkset().filter(|url| self.is_ours(url)) else {
            info!("{path} has no linkset in the storage, so it is copied instead of moved");
            return Ok(None);
        };
        let (here, document) = match self.document(linkset, LINKSET).await {
            Ok((here, body)) => (here, serde_json::from_slice(&body).unwrap_or_default()),
            Err(e) if matches!(status(&e), None | Some(401 | 403 | 429 | 500..)) => return Err(e),
            Err(e) => {
                info!("{e}; copying {path} instead of moving it");
                return Ok(None);
            }
        };
        // The server may have answered for another URL, which is what it calls this resource now.
        let resource = if self.is_ours(&found.url) {
            found.url.clone()
        } else {
            url.clone()
        };
        let Some(up) = up_link(&document, &here.url, &resource) else {
            info!("The linkset of {path} has no link to change, so it is copied instead of moved");
            return Ok(None);
        };
        Ok(Some(Links {
            resource,
            linkset: here.url,
            etag: here.etag,
            up,
        }))
    }

    /// Has the `up` link lead to `destination`, if it still is where it was, and what it was: the patch
    /// names it by its position, and others can add links of their own.
    async fn patch(&self, links: &Links, destination: &Url) -> Result<UpdateResult> {
        let up = &links.up;
        let mut patch = JsonPatch::new();
        if let Some(anchor) = &up.anchor {
            patch = patch.test(up.context.clone().push("anchor"), anchor.as_str());
        }
        let patch = patch
            .test(up.target.clone(), up.href.as_str())
            .replace(up.target.clone(), destination.as_str());
        let expected = Expected::version(links.etag.as_deref());
        let send = || {
            let mut request = self.client.patch_linkset(&links.linkset, &patch);
            if let Expected::Version(etag) = &expected {
                request = request.if_match(etag);
            }
            self.within("PATCH", &links.linkset, request.send())
        };
        // A second one would be refused, and look as if the resource had not been moved.
        self.retrying(Twice::Harmful, send).await
    }
}

/// The status that the server has answered with, if it has answered.
pub(super) fn status(error: &Error) -> Option<u16> {
    Some(error.request()?.http_error()?.status.as_u16())
}

/// Whether the server may have done what it was asked to, although there is no answer.
pub(super) fn is_answer_lost(error: &Error) -> bool {
    matches!(error.request(), Some(RequestError::Transport(_)))
}

/// Finds the `up` link of `resource` in a linkset (RFC 9264) that was read from `linkset`. The links of
/// others that it can hold are passed over, even those of a fragment of the resource. (In the drafts
/// before 14 December 2026 there were no others, and it did not have to say whose they are.)
fn up_link(document: &Value, linkset: &Url, resource: &Url) -> Option<UpLink> {
    let contexts = document.get("linkset")?.as_array()?;
    let links = JsonPointer::root().push("linkset");
    contexts.iter().enumerate().find_map(|(i, links_of_one)| {
        let anchor = links_of_one.get("anchor");
        let about = anchor.and_then(|a| linkset.join(a.as_str()?).ok());
        let is_own = match &about {
            Some(about) => about == resource,
            None => anchor.is_none() && contexts.len() == 1,
        };
        if !is_own {
            return None;
        }
        let context = links.clone().push(i);
        let (relation, j, href) = up_target(links_of_one)?;
        Some(UpLink {
            target: context.clone().push(relation).push(j).push("href"),
            context,
            anchor: anchor.and_then(Value::as_str).map(str::to_owned),
            href: href.to_owned(),
        })
    })
}

/// The `up` relation among the links of one resource as it is written, and the position and the URL of
/// its first target.
fn up_target(links: &Value) -> Option<(&str, usize, &str)> {
    let mut relations = links.as_object()?.iter();
    let (relation, targets) = relations.find(|(name, _)| name.eq_ignore_ascii_case("up"))?;
    let mut targets = targets.as_array()?.iter().enumerate();
    let (i, href) = targets.find_map(|(i, target)| Some((i, target.get("href")?.as_str()?)))?;
    Some((relation, i, href))
}

/// The URL of `resource` after it has been moved to `destination`, if the answer says. A server that
/// gives it another has to send the new linkset, and where that is now.
fn new_url(resource: &Url, destination: &Url, answer: &UpdateResult) -> Option<Url> {
    let here = &answer.metadata.url;
    let linkset = answer.metadata.header("content-location");
    let linkset = linkset.and_then(|l| here.join(l).ok());
    let linkset = linkset.as_ref().unwrap_or(here);
    let document: Value = serde_json::from_slice(&answer.body).ok()?;
    let contexts = document.get("linkset")?.as_array()?.iter();
    let moved = contexts.filter_map(|links| {
        let (_, _, parent) = up_target(links)?;
        let about = linkset.join(links.get("anchor")?.as_str()?).ok()?;
        let parent = linkset.join(parent).ok()?;
        // A part of a resource can have links, too.
        (parent == *destination && about.fragment().is_none()).then_some(about)
    });
    let moved: Vec<Url> = moved.collect();
    let kept = moved.iter().find(|url| *url == resource);
    kept.or(moved.first()).cloned()
}

#[cfg(test)]
mod tests {
    use super::*;
    use lws_client::model::ResourceMetadata;
    use serde_json::json;

    const LINKS: &str = "https://s.example/meta/1";
    const RESOURCE: &str = "https://s.example/r";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    fn find(linkset: Value) -> Option<UpLink> {
        let document = json!({"linkset": linkset});
        up_link(&document, &url(LINKS), &url(RESOURCE))
    }

    #[test]
    fn the_up_link_is_found_among_the_links_of_the_resource() {
        let up = find(json!([
            {"anchor": "/other", "up": [{"href": "/c/"}]},
            {"anchor": RESOURCE, "type": [{"href": "x"}], "up": [{"title": "no href"}, {"href": "/a/"}]},
        ]));
        let up = up.unwrap();
        assert_eq!(up.target.as_str(), "/linkset/1/up/1/href");
        assert_eq!(up.href, "/a/");
        assert_eq!(up.context.as_str(), "/linkset/1");
        assert_eq!(up.anchor.as_deref(), Some(RESOURCE), "as written");
    }

    /// Anybody may add links about something else, such as a part of the resource.
    #[test]
    fn the_up_links_of_others_are_passed_over() {
        let up = find(json!([
            {"anchor": "https://s.example/r#it", "up": [{"href": "/elsewhere/"}]},
            {"anchor": "#it", "license": [{"href": "https://l.example/"}]},
            {"anchor": RESOURCE, "license": [{"href": "https://l.example/"}]},
            {"up": [{"href": "/whose/"}]},
            {"anchor": "/r", "Up": [{"href": "/a/"}]},
        ]));
        let up = up.unwrap();
        assert_eq!(up.target.as_str(), "/linkset/4/Up/0/href");
        assert_eq!(up.href, "/a/");
        assert_eq!(up.anchor.as_deref(), Some("/r"));
    }

    #[test]
    fn a_linkset_of_the_earlier_drafts_need_not_say_whose_it_is() {
        let up = find(json!([{"up": [{"href": "/a/"}]}])).unwrap();
        assert_eq!(up.target.as_str(), "/linkset/0/up/0/href");
        assert_eq!(up.anchor, None);
        assert_eq!(find(json!([{"up": [{"href": "/a/"}]}, {}])), None);
    }

    /// What the answer to a patch of `/r.meta`, which moves `/r` to `/b/`, says about where it is now.
    fn moved_to(linkset: Option<&str>, body: &str) -> Option<String> {
        let mut headers = http::HeaderMap::new();
        if let Some(linkset) = linkset {
            headers.insert("content-location", linkset.parse().unwrap());
        }
        let patched = url("https://s.example/r.meta");
        let status = http::StatusCode::OK;
        let metadata = ResourceMetadata::from_parts(patched, status, headers);
        let answer = UpdateResult {
            status,
            etag: None,
            metadata,
            body: body.to_owned().into(),
        };
        let now = new_url(&url(RESOURCE), &url("https://s.example/b/"), &answer);
        now.map(String::from)
    }

    #[test]
    fn the_new_url_is_that_of_the_resource_which_is_now_in_the_destination() {
        let body = json!({"linkset": [
            {"anchor": "https://s.example/b/r#it", "up": [{"href": "/b/"}]},
            {"anchor": "/other", "up": [{"href": "/a/"}]},
            {"up": [{"href": "/b/"}]},
            {"anchor": "r", "up": [{"href": "."}]},
        ]});
        let now = moved_to(Some("/b/r.meta"), &body.to_string());
        assert_eq!(now.as_deref(), Some("https://s.example/b/r"));
    }

    #[test]
    fn without_a_new_url_it_is_the_old_one() {
        let kept = json!({"linkset": [
            {"anchor": "/other", "up": [{"href": "/b/"}]},
            {"anchor": "/r", "up": [{"href": "/b/"}]},
        ]});
        let now = moved_to(None, &kept.to_string());
        assert_eq!(now.as_deref(), Some(RESOURCE));
        for body in ["", "<html>", "{}", r#"{"linkset": [{"anchor": "/r"}]}"#] {
            assert_eq!(moved_to(None, body), None, "{body}");
        }
    }

    #[test]
    fn without_an_up_link_there_is_nothing_to_change() {
        for linkset in [
            json!([]),
            json!([{"anchor": "/r"}]),
            json!([{"anchor": "/r", "up": []}]),
            json!([{"anchor": "/r", "up": "/a/"}]),
            json!([{"anchor": 7, "up": [{"href": "/a/"}]}]),
            json!("/a/"),
        ] {
            assert_eq!(find(linkset.clone()), None, "{linkset}");
        }
    }
}
