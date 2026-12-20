//! The links that clients have given a file or directory: its licence, its author, what it is about.
//!
//! LWS keeps them in a linkset (RFC 9264) beside the resource, together with those that the server sees to
//! itself. A copy is another resource with a linkset of its own, so it has to be given them. That is done
//! with a patch once it is there. They could be sent as headers with the `POST` that creates it, but not those
//! about a part of it, whose URL is not known by then, and a `PUT` would not take them.

use std::collections::HashMap;

use lws_client::constants::rel;
use lws_client::model::ResourceMetadata;
use lws_client::{JsonPatch, JsonPointer, Url};
use serde_json::{Map, Value, json};
use tracing::{debug, info, warn};

use super::Storage;
use super::moving::{LINKSET, is_answer_lost, status};
use super::names;
use super::request::Twice;
use super::write::Expected;
use crate::{Error, ErrorKind, Result, StoragePath};

/// The types and relations in these are for servers to state: those of LWS itself, and of what some servers
/// of LWS are, too.
const NAMESPACES: [&str; 4] = [
    "https://www.w3.org/ns/lws#",
    "http://www.w3.org/ns/ldp#",
    "http://www.w3.org/ns/pim/space#",
    "http://www.w3.org/ns/solid/terms#",
];
/// How often to look again if somebody else changes the links, too, or an answer is lost.
const ATTEMPTS: usize = 3;

/// Something that may have links from clients, and where they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Linked {
    place: Place,
    /// Those that were in the headers of the resource.
    shown: Vec<String>,
}

/// Where the links of a resource are, and what is needed to tell whose they are.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Place {
    resource: Url,
    container: bool,
    linkset: Url,
    /// The description that belongs to the resource. The server sees to the link to it.
    description: Option<Url>,
}

impl Linked {
    /// What the headers of a resource say about its links. `None` if it has none from clients.
    pub(super) fn from_headers(found: &ResourceMetadata) -> Option<Self> {
        let linked = Self::at(Place::from_headers(found)?, found);
        (!linked.shown.is_empty() || !linked.place.is_in_headers()).then_some(linked)
    }

    /// The same if the server does not know of descriptions, so that the link to one is from a client.
    pub(super) fn of_earlier_draft(found: &ResourceMetadata) -> Option<Self> {
        let place = Place {
            description: None,
            ..Place::from_headers(found)?
        };
        Some(Self::at(place, found))
    }

    fn at(place: Place, found: &ResourceMetadata) -> Self {
        let shown = found.links.iter().filter(|link| {
            let is_own = link.is_about(&found.url, &place.resource);
            !is_own || !place.is_from_server(&link.rel, link.href.as_str())
        });
        let shown = shown.map(|link| link.to_header_value()).collect();
        Self { place, shown }
    }
}

impl Place {
    pub fn from_headers(found: &ResourceMetadata) -> Option<Self> {
        Some(Self {
            resource: found.subject(),
            container: found.is_container(),
            linkset: found.linkset()?.clone(),
            description: found.described_by().cloned(),
        })
    }

    /// Whether all links are in the headers of the resource, too. So it is since the draft that has descriptions, of
    /// 14 December 2026. Other servers have to be asked.
    pub fn is_in_headers(&self) -> bool {
        self.description.is_some()
    }

    /// Whether a link of the resource is one that clients have nothing to do with, or that only this one has made
    /// for itself.
    fn is_from_server(&self, relation: &str, target: &str) -> bool {
        let is = |other: &str| relation.eq_ignore_ascii_case(other);
        let in_namespace = |name: &str| NAMESPACES.iter().any(|n| name.starts_with(n));
        if is(rel::TYPE) {
            return in_namespace(target); // clients can add others
        }
        if is(rel::DESCRIBEDBY) {
            // Before there were descriptions, clients used this for a schema, say.
            let target = Url::parse(target).ok();
            return target.is_some() && target == self.description;
        }
        let pages = [rel::FIRST, rel::PREV, rel::NEXT, rel::LAST];
        [rel::LINKSET, rel::UP, "acl", names::RELATION]
            .into_iter()
            .any(is)
            || (self.container && pages.into_iter().any(is))
            || in_namespace(relation)
    }
}

/// A link that a client has made.
#[derive(Debug, Clone, PartialEq)]
pub(crate) struct UserLink {
    /// What it is about: the resource itself, or a part of it, or anything else.
    about: Url,
    relation: String,
    /// Where it leads, in full.
    href: String,
    attributes: Map<String, Value>,
}

impl UserLink {
    /// The same link once things are somewhere else: what was at each URL in `moved` is now at the one that
    /// belongs to it.
    pub fn after(mut self, moved: &HashMap<Url, Url>) -> Self {
        self.about = moved_url(moved, &self.about).unwrap_or(self.about);
        let href = Url::parse(&self.href).ok();
        if let Some(href) = href.and_then(|href| moved_url(moved, &href)) {
            self.href = href.into();
        }
        self
    }

    fn target(&self) -> Value {
        let mut target = self.attributes.clone();
        target.insert("href".into(), self.href.as_str().into());
        target.into()
    }

    fn is_same(&self, other: &Self) -> bool {
        let same_url =
            |a: &str, b: &str| a == b || Url::parse(a).is_ok_and(|a| Url::parse(b) == Ok(a));
        self.about == other.about
            && is_same_relation(&self.relation, &other.relation)
            && same_url(&self.href, &other.href)
            && self.attributes == other.attributes
    }
}

/// Where that is now which was at `url`, or a part of it, if it was `moved`.
pub(super) fn moved_url(moved: &HashMap<Url, Url>, url: &Url) -> Option<Url> {
    let mut whole = url.clone();
    whole.set_fragment(None);
    let mut now = moved.get(&whole)?.clone();
    now.set_fragment(url.fragment());
    Some(now)
}

/// Whether two names are of the same relation. Those that are URLs have to be the same to the letter.
fn is_same_relation(a: &str, b: &str) -> bool {
    a == b || (!a.contains(':') && a.eq_ignore_ascii_case(b))
}

/// Some links as a linkset.
pub(crate) fn to_linkset(links: &[UserLink]) -> Value {
    json!({ "linkset": contexts(links) })
}

/// Some links, by what they are about.
fn contexts(links: &[UserLink]) -> Vec<Value> {
    let mut contexts: Vec<(&Url, Map<String, Value>)> = Vec::new();
    for link in links {
        let known = contexts.iter().position(|(about, _)| *about == &link.about);
        let known = known.unwrap_or_else(|| {
            let anchor = ("anchor".to_owned(), link.about.as_str().into());
            contexts.push((&link.about, Map::from_iter([anchor])));
            contexts.len() - 1
        });
        let targets = contexts[known].1.entry(link.relation.as_str());
        if let Value::Array(targets) = targets.or_insert_with(|| json!([])) {
            targets.push(link.target());
        }
    }
    contexts
        .into_iter()
        .map(|(_, links)| links.into())
        .collect()
}

/// A linkset as the server has it.
pub(super) struct Linkset {
    place: Place,
    etag: Option<String>,
    contexts: Vec<Map<String, Value>>,
}

impl Linkset {
    /// What the links in one of the contexts are about.
    fn about(&self, context: &Map<String, Value>) -> Option<Url> {
        match context.get("anchor") {
            Some(anchor) => self.place.linkset.join(anchor.as_str()?).ok(),
            None => Some(self.place.resource.clone()), // as it could be in earlier drafts
        }
    }

    /// The links that clients have made.
    fn user_links(&self) -> Vec<UserLink> {
        let mut links = Vec::new();
        for context in &self.contexts {
            let Some(about) = self.about(context) else {
                continue;
            };
            let is_own = about == self.place.resource;
            for (relation, targets) in context {
                for target in targets.as_array().into_iter().flatten() {
                    let Some(href) = target["href"].as_str() else {
                        continue;
                    };
                    let href = match self.place.linkset.join(href) {
                        Ok(url) if Url::parse(href).is_err() => url.into(),
                        _ => href.to_owned(), // to the letter
                    };
                    if is_own && self.place.is_from_server(relation, &href) {
                        continue;
                    }
                    let mut attributes = target.as_object().cloned().unwrap_or_default();
                    attributes.remove("href");
                    links.push(UserLink {
                        about: about.clone(),
                        relation: relation.clone(),
                        href,
                        attributes,
                    });
                }
            }
        }
        links
    }

    /// Which of these `links` it does not have.
    fn missing(&self, links: &[UserLink]) -> Vec<UserLink> {
        let there = self.user_links();
        let is_missing = |link: &&UserLink| !there.iter().any(|t| t.is_same(link));
        links.iter().filter(is_missing).cloned().collect()
    }

    /// Whether it has another link with the relation of this one, about the same. Clients can add to the types
    /// of a resource, so those do not count.
    fn has_relation_of(&self, link: &UserLink) -> bool {
        let is_like = |there: UserLink| {
            there.about == link.about && is_same_relation(&there.relation, &link.relation)
        };
        let is_type = is_same_relation(&link.relation, rel::TYPE);
        !is_type && self.user_links().into_iter().any(is_like)
    }

    /// Where the links of the resource with this relation lead.
    pub fn targets(&self, relation: &str) -> Vec<Url> {
        let own = self.own().into_iter().flat_map(|(_, links)| links);
        let targets = own.filter(|(r, _)| is_same_relation(r, relation));
        let targets = targets.flat_map(|(_, targets)| targets.as_array().into_iter().flatten());
        let href = |target: &Value| self.place.linkset.join(target["href"].as_str()?).ok();
        targets.filter_map(href).collect()
    }

    /// The patch after which the resource has only these `targets` with this relation, or none. `None` if there is
    /// nothing to do, or nothing that the links are in.
    pub fn with_own(&self, relation: &str, targets: Option<Value>) -> Option<JsonPatch> {
        let (i, links) = self.own()?;
        let place = JsonPointer::root().push("linkset").push(i);
        let mut patch = JsonPatch::new();
        if let Some(anchor) = links.get("anchor") {
            patch = patch.test(place.clone().push("anchor"), anchor.clone());
        }
        let known = links.keys().find(|r| is_same_relation(r, relation));
        let place = place.push(known.map_or(relation, String::as_str));
        match targets {
            Some(targets) => Some(patch.add(place, targets)), // which replaces what is there
            None => known.map(|_| patch.remove(place)),
        }
    }

    /// The links of the resource itself, and where they are in the linkset.
    fn own(&self) -> Option<(usize, &Map<String, Value>)> {
        let mut contexts = self.contexts.iter().enumerate();
        contexts.find(|(_, context)| self.about(context).as_ref() == Some(&self.place.resource))
    }

    /// The patch that adds these `links`.
    fn patch(&self, links: &[UserLink]) -> JsonPatch {
        let root = JsonPointer::root().push("linkset");
        let mut patch = JsonPatch::new();
        let mut left = links.to_vec();
        for (i, context) in self.contexts.iter().enumerate() {
            let Some(about) = self.about(context) else {
                continue;
            };
            let (here, others): (Vec<_>, _) = left.into_iter().partition(|l| l.about == about);
            left = others;
            let place = root.clone().push(i);
            if let Some(anchor) = context.get("anchor").filter(|_| !here.is_empty()) {
                // The patch goes by the position, where by now there can be another.
                patch = patch.test(place.clone().push("anchor"), anchor.clone());
            }
            let mut relations: Vec<_> = context.keys().cloned().collect();
            for link in here {
                let mut known = relations.iter();
                if let Some(relation) = known.find(|r| is_same_relation(r, &link.relation)) {
                    let end = place.clone().push(relation).push("-");
                    patch = patch.add(end, link.target());
                } else {
                    let targets = json!([link.target()]);
                    patch = patch.add(place.clone().push(&link.relation), targets);
                    relations.push(link.relation);
                }
            }
        }
        for context in contexts(&left) {
            patch = patch.add(root.clone().push("-"), context);
        }
        patch
    }
}

impl Storage {
    /// The links that clients have made.
    ///
    /// There are none either if the server does not let anybody read them, as it seems. That is only logged.
    pub(crate) async fn links_of(&self, linked: &Linked) -> Result<Vec<UserLink>> {
        let resource = &linked.place.resource;
        match self.linkset(&linked.place).await {
            Ok(linkset) => Ok(linkset.user_links()),
            Err(e) if !is_final(&e) => Err(e),
            Err(e) if linked.shown.is_empty() => {
                debug!("Whether {resource} has links cannot be found out: {e}");
                Ok(Vec::new())
            }
            Err(e) => {
                let shown = linked.shown.join(", ");
                warn!(
                    "The links of {resource} are not copied, as they cannot be read ({shown}): {e}"
                );
                Ok(Vec::new())
            }
        }
    }

    /// Adds `links` to those that the file or directory at `path` has. Returns those that the server does not
    /// take. It can leave out some without saying so.
    ///
    /// If it `is_new`, all links that it has already are the server's, so that its others with their relations
    /// are, too. A server can have more of them than those that LWS defines.
    pub(crate) async fn add_links(
        &self,
        path: &StoragePath,
        links: &[UserLink],
        is_new: bool,
    ) -> Result<Vec<UserLink>> {
        let gone = || Error::new(ErrorKind::NotFound, format!("no such file: {path}"));
        let url = self.url_of(path).await?.ok_or_else(gone)?;
        let found = self.head(&url).await?;
        let Some(place) = Place::from_headers(&found) else {
            warn!("The server has no place for the links of {path}");
            return Ok(links.to_vec());
        };
        let mut missing = links.to_vec();
        let mut added = self.add_missing(&place, &mut missing, is_new).await;
        if let Some(e) = added.as_ref().err().filter(|_| !is_new) {
            if matches!(status(e), Some(409 | 422)) {
                // As servers answer if somebody wants to change their own links.
                info!("{e}; so the relations that {path} has already seem to be the server's");
                added = self.add_missing(&place, &mut missing, true).await;
            }
        }
        match added {
            Err(e) if is_final(&e) => warn!("The server does not take the links of {path}: {e}"),
            added => added?,
        }
        Ok(missing)
    }

    /// Adds the links that are `missing` at this `place`, and takes out those that are there then.
    async fn add_missing(
        &self,
        place: &Place,
        missing: &mut Vec<UserLink>,
        is_new: bool,
    ) -> Result<()> {
        let mut linkset = self.linkset(place).await?;
        if is_new {
            missing.retain(|link| !linkset.has_relation_of(link));
        }
        for left in (0..ATTEMPTS).rev() {
            *missing = linkset.missing(missing);
            if missing.is_empty() {
                return Ok(());
            }
            let patched = self.patch_links(&linkset, &linkset.patch(missing)).await;
            match patched {
                Ok(()) => {
                    *missing = self.linkset(place).await?.missing(missing);
                    return Ok(());
                }
                Err(e) if left > 0 && (e.kind() == ErrorKind::Changed || is_answer_lost(&e)) => {
                    debug!("{e}; looking at the links of {} again", place.resource);
                }
                Err(e) => return Err(e),
            }
            linkset = self.linkset(place).await?;
        }
        Ok(())
    }

    pub(super) async fn patch_links(&self, linkset: &Linkset, patch: &JsonPatch) -> Result<()> {
        let url = &linkset.place.linkset;
        let expected = Expected::version(linkset.etag.as_deref());
        let send = || {
            let mut request = self.client.patch_linkset(url, patch);
            if let Expected::Version(etag) = &expected {
                request = request.if_match(etag);
            }
            self.within("PATCH", url, request.send())
        };
        // A second one would add the links once more.
        self.retrying(Twice::Harmful, send).await?;
        Ok(())
    }

    pub(super) async fn linkset(&self, place: &Place) -> Result<Linkset> {
        let invalid = |why: &str| {
            let message = format!(
                "{}, the linkset of {}, {why}",
                place.linkset, place.resource
            );
            Error::new(ErrorKind::Invalid, message)
        };
        if !self.is_ours(&place.linkset) {
            return Err(invalid("is outside the storage"));
        }
        let (found, body) = self.document(&place.linkset, LINKSET).await?;
        let document: Value = serde_json::from_slice(&body).unwrap_or_default();
        let Some(contexts) = document["linkset"].as_array() else {
            return Err(invalid("is none"));
        };
        let linkset = Linkset {
            place: Place {
                linkset: found.url,
                ..place.clone()
            },
            etag: found.etag,
            contexts: contexts
                .iter()
                .filter_map(Value::as_object)
                .cloned()
                .collect(),
        };
        // Or else the server's own links would be taken for those of somebody else.
        let mut about = linkset
            .contexts
            .iter()
            .map(|context| linkset.about(context));
        if !contexts.is_empty() && !about.any(|a| a.as_ref() == Some(&place.resource)) {
            return Err(invalid("says nothing about it"));
        }
        Ok(linkset)
    }

    /// The URLs of what was copied, each with that of its copy.
    pub(crate) async fn urls_of(
        &self,
        copies: &HashMap<StoragePath, StoragePath>,
    ) -> Result<HashMap<Url, Url>> {
        let mut urls = HashMap::new();
        for (from, to) in copies {
            if let (Some(from), Some(to)) = (self.url_of(from).await?, self.url_of(to).await?) {
                urls.insert(from, to);
            }
        }
        Ok(urls)
    }
}

/// Whether the server would say the same again.
pub(super) fn is_final(error: &Error) -> bool {
    match status(error) {
        Some(401 | 408 | 429) => false,
        Some(status) => matches!(status, 400..=499 | 501),
        None => error.kind() == ErrorKind::Invalid,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, StatusCode};

    const FILE: &str = "https://s.example/a/f";
    const LWS: &str = "https://www.w3.org/ns/lws#";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    /// What the headers of `/a/f` say, with these links besides the one to its linkset.
    fn linked(links: &[&str]) -> Option<Linked> {
        let mut headers = HeaderMap::new();
        headers.append("link", r#"<f.meta>; rel="linkset""#.parse().unwrap());
        for link in links {
            headers.append("link", link.parse().unwrap());
        }
        let found = ResourceMetadata::from_parts(url(FILE), StatusCode::OK, headers);
        Linked::from_headers(&found)
    }

    fn linkset(contexts: Value) -> Linkset {
        let contexts = contexts.as_array().unwrap().iter();
        Linkset {
            place: Place {
                resource: url(FILE),
                container: false,
                linkset: url("https://s.example/a/f.meta"),
                description: Some(url("https://s.example/a/f.desc")),
            },
            etag: None,
            contexts: contexts.map(|c| c.as_object().unwrap().clone()).collect(),
        }
    }

    /// Links in short: what they are about, their relation, where they lead.
    fn short(links: &[UserLink]) -> Vec<String> {
        let short = |l: &UserLink| {
            let about = l.about.as_str().replace("https://s.example", "");
            let href = l.href.replace("https://s.example", "");
            format!("{about} {} {href}", l.relation)
        };
        links.iter().map(short).collect()
    }

    #[test]
    fn the_headers_tell_whether_there_are_links_from_clients() {
        let described = r#"<f.desc>; rel="describedby""#;
        let own = [
            described,
            r#"<.>; rel="up""#,
            r#"<f.acl>; rel="acl""#,
            r#"<https://www.w3.org/ns/lws#DataResource>; rel="type""#,
            r#"<http://www.w3.org/ns/ldp#Resource>; rel="Type""#,
            r#"</>; rel="https://www.w3.org/ns/lws#storage""#,
            r#"</>; rel="http://www.w3.org/ns/pim/space#storage""#,
        ];
        assert_eq!(linked(&own), None);
        for from_client in [
            r#"<https://l.example/>; rel="license""#,
            r#"<https://schema.org/Person>; rel="type""#,
            r#"<.>; rel="up"; anchor="other""#,
            r##"<https://l.example/>; rel="license"; anchor="#part""##,
            r#"<https://schema.example/f.json>; rel="describedby""#,
            r#"<g>; rel="next""#,
            r#"<g>; rel="http://www.w3.org/ns/prov#wasDerivedFrom""#,
        ] {
            let links = [&own[..], &[from_client]].concat();
            let found = linked(&links).expect(from_client);
            assert_eq!(found.shown.len(), 1, "{:?}", found.shown);
        }
        // This may be a server of an earlier draft, which need not show them.
        let found = linked(&own[1..]).unwrap();
        assert_eq!(found.shown, [""; 0]);
    }

    #[test]
    fn the_pages_of_a_directory_are_not_links_from_clients() {
        let container = format!(r#"<{LWS}Container>; rel="type""#);
        let links = [
            &container,
            r#"<f.desc>; rel="describedby""#,
            r#"<?p=2>; rel="next""#,
        ];
        assert_eq!(linked(&links), None);
    }

    #[test]
    fn links_of_the_server_are_told_from_those_of_clients() {
        let found = linkset(json!([
            {
                "anchor": "f",
                "linkset": [{"href": "f.meta"}],
                "describedby": [{"href": "f.desc"}, {"href": "https://schema.example/"}],
                "up": [{"href": "."}],
                "type": [{"href": format!("{LWS}DataResource")}, {"href": "https://schema.org/Person"}],
                "license": [{"href": "https://l.example/é", "title": "L"}, {"title": "without href"}],
                "title": "My document"
            },
            {"anchor": "#part", "up": [{"href": "x"}]},
            {"anchor": 5, "license": [{"href": "https://l.example/"}]},
        ]));
        let expected = [
            "/a/f describedby https://schema.example/",
            "/a/f license https://l.example/é",
            "/a/f type https://schema.org/Person",
            "/a/f.meta#part up /a/x",
        ];
        let mut links = short(&found.user_links());
        links.sort();
        assert_eq!(links, expected);
    }

    #[test]
    fn a_linkset_of_the_earlier_drafts_has_no_description_and_need_not_say_whose_it_is() {
        let mut found = linkset(json!([
            {"up": [{"href": "."}], "describedby": [{"href": "f.desc"}], "license": [{"href": "l"}]},
        ]));
        found.place.description = None;
        let mut links = short(&found.user_links());
        links.sort();
        assert_eq!(links, ["/a/f describedby /a/f.desc", "/a/f license /a/l"]);
    }

    /// To tell the links that a server has given to something new from those that it lets clients make.
    #[test]
    fn a_relation_is_there_if_something_else_has_it_about_the_same() {
        let there = linkset(json!([
            {"anchor": FILE, "quota": [{"href": "q"}], "type": [{"href": "https://t.example/"}]},
            {"anchor": "/other", "license": [{"href": "l"}]},
        ]));
        for (wanted, is_there) in [
            (json!({"anchor": FILE, "Quota": [{"href": "q2"}]}), true),
            (
                json!({"anchor": "/other", "quota": [{"href": "q2"}]}),
                false,
            ),
            (json!({"anchor": FILE, "license": [{"href": "l"}]}), false),
            (
                json!({"anchor": FILE, "type": [{"href": "https://schema.org/Person"}]}),
                false,
            ),
        ] {
            let link = linkset(json!([wanted])).user_links().remove(0);
            assert_eq!(there.has_relation_of(&link), is_there, "{wanted}");
        }
    }

    #[test]
    fn links_go_with_what_they_are_about_and_lead_to() {
        let found = linkset(json!([
            {"anchor": FILE, "related": [{"href": "g#x"}, {"href": "h"}, {"href": "#y"}, {"href": "urn:a:b"}]},
            {"anchor": "f#part", "related": [{"href": FILE}]},
            {"anchor": "/else", "related": [{"href": FILE}]},
        ]));
        let moved = [("/a/f", "/b/1"), ("/a/g", "/b/2")];
        let full = |p: &str| url(&format!("https://s.example{p}"));
        let moved = moved.map(|(from, to)| (full(from), full(to))).into();
        let links = found.user_links().into_iter().map(|l| l.after(&moved));
        let expected = [
            "/b/1 related /b/2#x",
            "/b/1 related /a/h",
            "/b/1 related /a/f.meta#y",
            "/b/1 related urn:a:b",
            "/b/1#part related /b/1",
            "/else related /b/1",
        ];
        assert_eq!(short(&links.collect::<Vec<_>>()), expected);
    }

    #[test]
    fn only_what_is_missing_is_added() {
        let wanted = linkset(json!([
            {"anchor": "f", "license": [{"href": "https://l.example"}, {"href": "https://l.example/2", "title": "2"}]},
            {"anchor": "f", "author": [{"href": "https://a.example/"}, {"href": "https://b.example/"}]},
            {"anchor": "/x", "p:q/r": [{"href": "https://p.example/"}, {"href": "https://q.example/"}]},
            {"anchor": "/y", "p:q": [{"href": "https://p.example/"}]},
        ]));
        let there = linkset(json!([
            {"anchor": "/y", "p:Q": [{"href": "https://p.example/"}]},
            {"anchor": "/other", "license": [{"href": "https://l.example/2", "title": "2"}]},
            {"anchor": FILE, "License": [{"href": "https://l.example/"}, {"href": "https://l.example/2"}],
             "next": [{"href": "https://a.example/"}]},
        ]));
        let missing = there.missing(&wanted.user_links());
        let patch = there.patch(&missing).to_json();
        let expected = json!([
            {"op": "test", "path": "/linkset/0/anchor", "value": "/y"},
            {"op": "add", "path": "/linkset/0/p:q", "value": [{"href": "https://p.example/"}]},
            {"op": "test", "path": "/linkset/2/anchor", "value": FILE},
            {"op": "add", "path": "/linkset/2/License/-",
             "value": {"href": "https://l.example/2", "title": "2"}},
            {"op": "add", "path": "/linkset/2/author", "value": [{"href": "https://a.example/"}]},
            {"op": "add", "path": "/linkset/2/author/-", "value": {"href": "https://b.example/"}},
            {"op": "add", "path": "/linkset/-", "value": {
                "anchor": "https://s.example/x",
                "p:q/r": [{"href": "https://p.example/"}, {"href": "https://q.example/"}]
            }},
        ]);
        assert_eq!(patch, expected);
        assert_eq!(wanted.missing(&wanted.user_links()), []);
    }
}
