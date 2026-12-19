//! Finding the storage's root container from the URL the user gave.

use lws_client::Url;
use lws_client::constants::{service, spec, types};
use lws_client::model::StorageDescription;
use lws_client::types::has_type;
use serde_json::Value;
use tracing::{info, warn};

use super::Storage;
use super::listing::{is_json, strings};
use crate::{Error, ErrorKind, Result};

/// A storage description, or else the JSON that a container is listed in. `application/lws+cid` and
/// `application/lws+json` are what the drafts before 23 November 2026 called them.
const ACCEPT: &str = "application/cid, application/lws+cid;q=0.9, application/ld+json;q=0.8, \
                      application/lws+json;q=0.7, application/json;q=0.6";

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
        self.versions.is_empty() || self.versions.iter().any(|v| v == spec::CORE)
    }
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
        let Some(root) = parse(&here, &body)? else {
            return Ok(here);
        };
        info!("{url} describes a storage; its root is {}", root.url);
        if !root.is_known() {
            warn!(
                "The storage implements {}, not LWS 1.0 ({}), which this client does; \
                 some operations may fail",
                root.versions.join(", "),
                spec::CORE
            );
        }
        Ok(root.url)
    }
}

fn can_take_slash(url: &Url) -> bool {
    !url.path().ends_with('/') && url.query().is_none()
}

/// Reads the storage description at `url`; `None` if the document is not one.
fn parse(url: &Url, body: &[u8]) -> Result<Option<Root>> {
    let Ok(Value::Object(mut document)) = serde_json::from_slice(body) else {
        return Ok(None);
    };
    if !has_type(&strings(document.get("type")), types::STORAGE) {
        return Ok(None);
    }
    document.entry("id").or_insert_with(|| url.as_str().into());
    let invalid = |why: &str| {
        let message = format!("the storage description {url} cannot be used: {why}");
        Error::new(ErrorKind::Invalid, message)
    };
    let description = StorageDescription::from_json(url, document.into());
    let description = description.map_err(|e| invalid(&e.to_string()))?;
    let root = description
        .service(service::STORAGE_ROOT)
        .ok_or_else(|| invalid("it names no valid storage root"))?;
    let versions = root.conforms_to().into_iter();
    Ok(Some(Root {
        url: root.service_endpoint.clone(),
        versions: versions.filter(|v| Url::parse(v).is_ok()).collect(),
    }))
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    const NEXT: &str = "https://specs.example/lws-core/next/";

    fn parse_json(document: Value) -> Result<Option<Root>> {
        let url = Url::parse("https://s.example/").unwrap();
        parse(&url, document.to_string().as_bytes())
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
    fn other_documents_are_not_descriptions() {
        for document in [json!({"type": "Container"}), json!([]), json!({})] {
            assert_eq!(parse_json(document.clone()).unwrap(), None, "{document}");
        }
        let url = Url::parse("https://s.example/").unwrap();
        assert_eq!(parse(&url, b"<html>").unwrap(), None);
    }
}
