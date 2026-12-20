//! What a storage says about itself: where its root container is, and what it lets clients do.

use lws_client::Url;
use lws_client::constants::{service, spec, types};
use lws_client::model::StorageDescription;
use lws_client::types::has_type;
use serde_json::Value;
use tracing::{debug, info, warn};

use super::Storage;
use super::listing::{self, is_json, strings};
use super::patching::VCDIFF;
use crate::{Error, ErrorKind, Result};

/// A storage description, or else the JSON that a container is listed in. `application/lws+cid` and
/// `application/lws+json` are what the drafts before 23 November 2026 called them.
const ACCEPT: &str = "application/cid, application/lws+cid;q=0.9, application/ld+json;q=0.8, \
                      application/lws+json;q=0.7, application/json;q=0.6";

/// What Halcyon calls the capability to change a part of a file, for which LWS has no name: the formats of the
/// patches that it takes, and how much of a file it makes at a time.
const PATCH_FORMATS: &str = "https://halcyon.is/ns/PatchFormats";
const PATCH_FORMAT: &str = "https://halcyon.is/ns/patchFormat";
const MAX_PATCHABLE: &str = "https://halcyon.is/ns/maxPatchable";
/// How much is made at a time unless the server says: little enough for any that takes patches at all.
pub(super) const USUAL_WINDOW: usize = 1 << 20;
/// How much is made at a time at most, as it is held in memory here, too.
const LARGEST_WINDOW: usize = 4 << 20;

/// What a storage description says about the root.
#[derive(Debug, PartialEq)]
struct Root {
    url: Url,
    /// The versions of LWS it implements. None at all in the drafts before 18 December 2026.
    versions: Vec<String>,
}

impl Root {
    /// Whether the storage implements LWS 1.0, which this client does, as far as it says.
    fn is_known(&self) -> bool {
        is_known(&self.versions)
    }
}

/// What clients can move to another container.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Movable {
    pub files: bool,
    pub directories: bool,
}

/// What a storage can do beyond what each can.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Abilities {
    pub movable: Movable,
    /// It says that it takes patches for files of any type, with windows of at most this size.
    pub patch_window: Option<usize>,
}

impl Storage {
    /// The root container for the URL this storage was opened with: the one that its storage
    /// description names, or the URL itself, after any redirect. If nothing is there, the same URL
    /// with a `/` at its end is tried, which is easily left out when typing.
    pub(super) async fn find_root(&self) -> Result<Url> {
        let url = &self.root;
        match self.root_at(url).await {
            Err(e) if e.kind() == ErrorKind::NotFound && can_take_slash(url) => {
                let mut with_slash = url.clone();
                with_slash.set_path(&format!("{}/", url.path()));
                let root = self.root_at(&with_slash).await.map_err(|_| e)?;
                info!("Nothing at {url}; using {with_slash}");
                Ok(root)
            }
            result => result,
        }
    }

    async fn root_at(&self, url: &Url) -> Result<Url> {
        let document = self.with_retries(|| async {
            let mut response = self.get(url, Some(ACCEPT), None).await?;
            let media_type = response.metadata.media_type().unwrap_or_default();
            let json = is_json(&media_type)
                || matches!(
                    media_type.as_str(),
                    "application/cid" | "application/lws+cid"
                );
            // Anything else is not a description, and may be large.
            let body = if json && !response.metadata.is_container() {
                self.rest(&mut response).await?
            } else {
                Vec::new()
            };
            Ok((response.metadata.url, body))
        });
        let (here, body) = document.await?;
        let Some(description) = parse(&here, &body)? else {
            return Ok(here);
        };
        let root = root_of(&here, &description)?;
        info!("{url} describes a storage; its root is {}", root.url);
        if !root.is_known() {
            warn!(
                "The storage implements {}, not LWS 1.0 ({}), which this client does; \
                 some operations may fail",
                root.versions.join(", "),
                spec::CORE
            );
        }
        self.check(&root.url).await?;
        Ok(root.url)
    }

    /// Makes sure that the root is there, as the description is public: some servers say that a
    /// container does not exist to those who may not read it. Nothing could be done with it then.
    async fn check(&self, root: &Url) -> Result<()> {
        let listing = || self.get(root, Some(listing::ACCEPT), None);
        match self.with_retries(listing).await {
            Err(e) if e.kind() == ErrorKind::NotFound => {
                let message = format!(
                    "the storage has no {root}, or you may not see it. If you have access to \
                     something in it, mount that"
                );
                Err(e.meaning(ErrorKind::NotFound, message))
            }
            // What is in it can still be found at its usual URL, or the failure may pass.
            Err(e) => {
                warn!("Cannot list {root}: {e}");
                Ok(())
            }
            Ok(_) => Ok(()),
        }
    }

    /// What the storage that the root is in can do; `None` if that cannot be found out for now.
    pub(super) async fn abilities(&self) -> Option<Abilities> {
        let abilities = self.abilities.get_or_try_init(|| self.find_abilities());
        let abilities = abilities.await.copied();
        abilities
            .inspect_err(|e| debug!("Cannot find out what the storage can do: {e}"))
            .ok()
    }

    /// An error is one that may pass.
    async fn find_abilities(&self) -> Result<Abilities> {
        let found = match self.read_description().await {
            Ok(Some((url, body))) => parse(&url, &body),
            Ok(None) => Ok(None),
            Err(e) if matches!(e.kind(), ErrorKind::Io | ErrorKind::Busy) => return Err(e),
            Err(e) => Err(e),
        };
        let description = found.unwrap_or_else(|e| {
            debug!("No usable storage description: {e}");
            None
        });
        let abilities = description.as_ref().map(|description| Abilities {
            movable: movable(description),
            patch_window: patch_window(description),
        });
        Ok(abilities.unwrap_or_default())
    }

    /// Reads the storage description that the root leads to, if it does.
    async fn read_description(&self) -> Result<Option<(Url, Vec<u8>)>> {
        let root = self.head(&self.root).await?;
        let Some(url) = root.storage() else {
            return Ok(None);
        };
        let elsewhere;
        let reader = if self.is_ours(url) {
            self
        } else {
            // Without this storage's credentials.
            elsewhere = Self::at(url.clone(), None, self.options.clone())?;
            &elsewhere
        };
        let (found, body) = reader.document(url, ACCEPT).await?;
        Ok(Some((found.url, body)))
    }
}

/// Whether LWS 1.0 is among these versions, or there are none, as in the earlier drafts.
fn is_known(versions: &[String]) -> bool {
    versions.is_empty() || versions.iter().any(|v| v == spec::CORE)
}

/// What a `conformsTo` can name, without what is no URI.
fn versions(named: Vec<String>) -> Vec<String> {
    let versions = named.into_iter().filter(|v| Url::parse(v).is_ok());
    versions.collect()
}

fn can_take_slash(url: &Url) -> bool {
    !url.path().ends_with('/') && url.query().is_none()
}

/// Reads the storage description at `url`; `None` if the document is not one.
fn parse(url: &Url, body: &[u8]) -> Result<Option<StorageDescription>> {
    let Ok(Value::Object(mut document)) = serde_json::from_slice(body) else {
        return Ok(None);
    };
    if !has_type(&strings(document.get("type")), types::STORAGE) {
        return Ok(None);
    }
    document.entry("id").or_insert_with(|| url.as_str().into());
    let description = StorageDescription::from_json(url, document.into());
    description
        .map(Some)
        .map_err(|e| unusable(url, &e.to_string()))
}

fn unusable(url: &Url, why: &str) -> Error {
    let message = format!("the storage description {url} cannot be used: {why}");
    Error::new(ErrorKind::Invalid, message)
}

/// The root that the description at `url` names.
fn root_of(url: &Url, description: &StorageDescription) -> Result<Root> {
    let root = description.service(service::STORAGE_ROOT);
    let root = root.ok_or_else(|| unusable(url, "it names no valid storage root"))?;
    Ok(Root {
        url: root.service_endpoint.clone(),
        versions: versions(root.conforms_to()),
    })
}

/// What a storage with this description lets clients move: nothing unless it says so.
fn movable(description: &StorageDescription) -> Movable {
    let Some(capability) = description.move_capability() else {
        return Movable::default();
    };
    let versions = versions(capability.conforms_to.clone());
    if !is_known(&versions) {
        warn!(
            "The storage lets clients move resources as {} defines it, which this client does not \
             know; it copies them instead",
            versions.join(", ")
        );
        return Movable::default();
    }
    Movable {
        files: capability.moves_data_resources(),
        directories: capability.moves_containers(),
    }
}

/// The largest window of a patch that a storage with this description takes, if it takes any.
fn patch_window(description: &StorageDescription) -> Option<usize> {
    let capability = description.capability(PATCH_FORMATS)?;
    let formats = strings(capability.property(PATCH_FORMAT));
    if !formats.contains(&VCDIFF) {
        return None;
    }
    let largest = capability.property(MAX_PATCHABLE).and_then(Value::as_u64);
    let largest = largest.map_or(USUAL_WINDOW, |most| {
        usize::try_from(most).unwrap_or(LARGEST_WINDOW)
    });
    Some(largest.min(LARGEST_WINDOW)).filter(|window| *window > 0)
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NEXT: &str = "https://specs.example/lws-core/next/";

    fn parse_json(document: Value) -> Result<Option<Root>> {
        let url = Url::parse("https://s.example/").unwrap();
        let description = parse(&url, document.to_string().as_bytes())?;
        description.map(|d| root_of(&url, &d)).transpose()
    }

    /// What can be moved in a storage with this capability, whose root has this `conformsTo`.
    fn movable_with(capability: Value, root: Value) -> (bool, bool) {
        let url = Url::parse("https://s.example/").unwrap();
        let root = json!({"type": "StorageRoot", "serviceEndpoint": "/", "conformsTo": root});
        let document = json!({"type": "Storage", "service": [root], "capability": [capability]});
        let description = parse(&url, document.to_string().as_bytes()).unwrap();
        let movable = movable(&description.unwrap());
        (movable.files, movable.directories)
    }

    /// The root of a storage whose `StorageRoot` has this `conformsTo`.
    fn conforming_to(versions: Value) -> Root {
        let root =
            json!({"type": "StorageRoot", "serviceEndpoint": "/root/", "conformsTo": versions});
        let root = parse_json(json!({"type": "Storage", "service": [root]}));
        root.unwrap().expect("a description")
    }

    #[test]
    fn the_storage_root_names_the_versions_the_storage_implements() {
        assert!(conforming_to(json!([spec::CORE])).is_known());
        // A later version is listed alongside, not instead.
        let both = conforming_to(json!([NEXT, spec::CORE]));
        assert_eq!(both.versions, [NEXT, spec::CORE]);
        assert!(both.is_known());
    }

    #[test]
    fn a_storage_of_the_earlier_drafts_names_no_version() {
        let root = conforming_to(Value::Null);
        assert_eq!(root.versions, [""; 0]);
        assert!(root.is_known());
    }

    #[test]
    fn an_unknown_version_is_no_error() {
        let root = conforming_to(json!([NEXT]));
        assert_eq!(root.url.as_str(), "https://s.example/root/");
        assert!(!root.is_known());
    }

    #[test]
    fn values_that_are_not_uris_are_skipped() {
        let odd = json!([42, null, "not a uri", "lws10-core/", {"@value": "x"}, spec::CORE]);
        assert_eq!(conforming_to(odd).versions, [spec::CORE]);
        assert_eq!(conforming_to(json!(spec::CORE)).versions, [spec::CORE]);
        assert!(conforming_to(json!(["not a uri"])).is_known());
    }

    #[test]
    fn other_services_are_ignored() {
        let root = parse_json(json!({
            "id": "https://s.example/",
            "type": ["Storage"],
            "service": [
                {"type": "LinkedDomains", "serviceEndpoint": {"origins": ["https://a.example"]}},
                {"type": "NotificationService", "serviceEndpoint": "/n/", "conformsTo": [NEXT]},
                {"type": "StorageRoot", "serviceEndpoint": "/root/", "conformsTo": [spec::CORE]},
            ],
        }));
        let root = root.unwrap().expect("a description");
        assert_eq!(root.url.as_str(), "https://s.example/root/");
        assert_eq!(root.versions, [spec::CORE]);
    }

    #[test]
    fn a_description_without_a_usable_root_is_an_error() {
        for services in [
            json!([]),
            json!([{"type": "StorageRoot"}]),
            json!([{"type": "StorageRoot", "serviceEndpoint": "http://[bad"}]),
        ] {
            let document = json!({"type": "Storage", "service": services});
            let e = parse_json(document).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Invalid, "{services}");
        }
    }

    #[test]
    fn only_what_the_capability_names_can_be_moved() {
        let core = json!([spec::CORE]);
        for (applies_to, expected) in [
            (json!(["DataResource", "Container"]), (true, true)),
            (json!("Container"), (false, true)),
            (
                json!(["https://www.w3.org/ns/lws#DataResource"]),
                (true, false),
            ),
            (json!([]), (false, false)),
            (Value::Null, (true, false)), // as the specification has it
        ] {
            let capability = json!({"type": "MoveResource", "appliesTo": applies_to});
            let found = movable_with(capability, core.clone());
            assert_eq!(found, expected, "{applies_to}");
        }
        let other = json!({"type": "ExposedMetadata", "appliesTo": ["DataResource"]});
        assert_eq!(movable_with(other, core), (false, false));
    }

    #[test]
    fn a_capability_is_only_used_in_a_version_that_is_known() {
        let moving = |versions| json!({"type": "lws:MoveResource", "conformsTo": versions});
        let (core, next) = (json!([spec::CORE]), json!([NEXT]));
        let both = json!([NEXT, spec::CORE]);
        for (own, root, expected) in [
            (next.clone(), core.clone(), false),
            (both, next.clone(), true),
            (Value::Null, next, false), // then it is that of the root
            (Value::Null, core, true),
            (Value::Null, Value::Null, true), // an earlier draft
        ] {
            let found = movable_with(moving(own.clone()), root.clone());
            assert_eq!(found, (expected, false), "{own} in {root}");
        }
    }

    /// As Halcyon describes it.
    #[test]
    fn patches_are_only_made_as_the_storage_takes_them() {
        let window = |capability: Value| {
            let url = Url::parse("https://s.example/").unwrap();
            let document = json!({"type": "Storage", "capability": [capability]});
            let description = parse(&url, document.to_string().as_bytes()).unwrap();
            patch_window(&description.unwrap())
        };
        let both = json!(["application/json-patch+json", VCDIFF]);
        for (formats, largest, expected) in [
            (both.clone(), json!(8 << 20), Some(LARGEST_WINDOW)),
            (both.clone(), json!(1000), Some(1000)),
            (both.clone(), json!(u64::MAX), Some(LARGEST_WINDOW)),
            (both.clone(), json!(0), None),
            (both, Value::Null, Some(USUAL_WINDOW)),
            (json!(VCDIFF), json!("many"), Some(USUAL_WINDOW)),
            (json!(["application/json-patch+json"]), json!(1000), None),
            (Value::Null, json!(1000), None),
        ] {
            let capability = json!({
                "type": PATCH_FORMATS, PATCH_FORMAT: formats, MAX_PATCHABLE: largest
            });
            assert_eq!(window(capability.clone()), expected, "{capability}");
        }
        assert_eq!(
            window(json!({"type": "MoveResource", PATCH_FORMAT: VCDIFF})),
            None
        );
    }

    #[test]
    fn other_documents_are_not_descriptions() {
        for document in [json!({"type": "Container"}), json!([]), json!({})] {
            assert_eq!(parse_json(document.clone()).unwrap(), None, "{document}");
        }
        let url = Url::parse("https://s.example/").unwrap();
        assert!(parse(&url, b"<html>").unwrap().is_none());
    }
}
