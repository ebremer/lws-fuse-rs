//! Reading one page of a container's listing.
//!
//! A listing is JSON-LD in the LWS profile, whose shape the specification fixes, so it is read as
//! plain JSON: it advises clients not to fetch JSON-LD contexts.
//!
//! ```json
//! { "@context": "https://www.w3.org/ns/lws/v1", "id": "…", "type": "Container", "totalItems": 2,
//!   "items": [ { "id": "…", "type": "DataResource", "modified": "2025-11-24T12:00:00Z",
//!                "representations": [ { "format": "text/plain", "size": 47 } ] }, … ] }
//! ```
//!
//! Members may also carry properties that the storage copies from their descriptions, under full
//! IRIs. Those are ignored: they must not stand in for what the server itself says.
//!
//! `lws-client` reads listings too, but gives up on a page with one member it cannot read, which
//! would hide a whole directory.

use std::time::{Duration, SystemTime, UNIX_EPOCH};

use lws_client::Url;
use lws_client::constants::types::{CONTAINER, DATA_RESOURCE};
use lws_client::datetime::parse_rfc3339;
use lws_client::model::ResourceMetadata;
use lws_client::types::has_type;
use serde_json::{Map, Value};

use crate::path::name_of;
use crate::{Error, ErrorKind, Result};

/// The profile first: only that is sure to have the shape above, and servers must offer it. The others
/// are the same document from servers of earlier drafts.
pub(super) const ACCEPT: &str = r#"application/ld+json; profile="https://www.w3.org/ns/lws/v1", application/lws+json;q=0.9, application/json;q=0.8"#;

/// A member of a container, with what the listing says about it.
#[derive(Debug, Clone, PartialEq)]
pub struct Member {
    /// Its name in the directory: the last segment of its URL, or the one that it was to have, if the server has
    /// not taken that.
    pub name: String,
    /// Its URL.
    pub url: Url,
    /// A container, rather than a data resource.
    pub directory: bool,
    /// Its size in bytes, if stated.
    pub size: Option<u64>,
    /// When it was last modified, if stated.
    pub modified: Option<SystemTime>,
    /// Its media type, if stated.
    pub media_type: Option<String>,
}

/// The members on a page, in the order listed. One without a usable URL is left out.
pub(super) fn parse(page: &ResourceMetadata, body: &[u8]) -> Result<Vec<Member>> {
    let unusable = |why: &str| {
        let message = format!("{} is not a container listing: {why}", page.url);
        Error::new(ErrorKind::Io, message)
    };
    if !page.media_type().is_none_or(|t| is_json(&t)) {
        return Err(unusable(page.content_type.as_deref().unwrap_or_default()));
    }
    let document: Value = serde_json::from_slice(body).map_err(|e| unusable(&e.to_string()))?;
    if !page.is_container() && !has_type(&strings(document.get("type")), CONTAINER) {
        return Err(unusable("it is not typed as a container"));
    }
    let items = match document.get("items") {
        Some(Value::Array(items)) => items.as_slice(),
        _ => &[],
    };
    Ok(items.iter().filter_map(|i| member(i, &page.url)).collect())
}

/// Whether a media type, without parameters, is JSON.
pub(super) fn is_json(media_type: &str) -> bool {
    media_type == "application/json" || media_type.ends_with("+json")
}

/// The strings in a value that may be one string or a list.
pub(super) fn strings(value: Option<&Value>) -> Vec<&str> {
    match value {
        Some(Value::Array(values)) => values.iter().filter_map(Value::as_str).collect(),
        Some(value) => value.as_str().into_iter().collect(),
        None => Vec::new(),
    }
}

fn member(item: &Value, page: &Url) -> Option<Member> {
    let item = item.as_object()?;
    let url = page.join(item.get("id")?.as_str()?).ok()?;
    let types = strings(item.get("type"));
    let directory = has_type(&types, CONTAINER)
        || (!has_type(&types, DATA_RESOURCE) && url.path().ends_with('/'));
    let content = representation(item).filter(|_| !directory);
    Some(Member {
        name: name_of(&url)?,
        url,
        directory,
        size: content.and_then(|c| c.get("size")?.as_u64()),
        modified: item.get("modified").and_then(Value::as_str).and_then(time),
        media_type: content.and_then(format).map(str::to_owned),
    })
}

/// What holds the format and size of a data resource: its first representation with a format, or the
/// member itself, as in the drafts before 23 November 2026.
fn representation(item: &Map<String, Value>) -> Option<&Map<String, Value>> {
    let representations = match item.get("representations") {
        Some(Value::Array(list)) => list.as_slice(),
        Some(one) => std::slice::from_ref(one),
        None => &[],
    };
    let mut objects = representations.iter().filter_map(Value::as_object);
    objects.find(|r| format(r).is_some()).or(Some(item))
}

fn format(representation: &Map<String, Value>) -> Option<&str> {
    let format = representation.get("format")?.as_str()?.trim();
    Some(format).filter(|f| !f.is_empty())
}

/// An ISO 8601 time, in UTC if it names no zone. Only its whole seconds count, as the dates in the headers have no
/// more, and it has to be the same whether it comes from there or from here.
fn time(text: &str) -> Option<SystemTime> {
    let time = parse_rfc3339(text).or_else(|| parse_rfc3339(&format!("{}Z", text.trim())))?;
    match time.duration_since(UNIX_EPOCH) {
        Ok(since) => Some(UNIX_EPOCH + Duration::from_secs(since.as_secs())),
        Err(_) => Some(time),
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use http::{HeaderMap, StatusCode};

    const PROFILE: &str = r#"application/ld+json; profile="https://www.w3.org/ns/lws/v1""#;

    fn page(media_type: &str) -> ResourceMetadata {
        let mut headers = HeaderMap::new();
        headers.insert("content-type", media_type.parse().unwrap());
        let url = Url::parse("https://s.example/alice/").unwrap();
        ResourceMetadata::from_parts(url, StatusCode::OK, headers)
    }

    /// The members of a listing with these `items`.
    fn members(items: &str) -> Vec<Member> {
        let body = format!(r#"{{"id": "/alice/", "type": "Container", "items": [{items}]}}"#);
        parse(&page(PROFILE), body.as_bytes()).unwrap()
    }

    fn only(item: &str) -> Member {
        let mut members = members(item);
        assert_eq!(members.len(), 1, "{members:?}");
        members.remove(0)
    }

    #[test]
    fn a_data_resources_format_and_size_are_its_first_representations() {
        let m = only(
            r#"{"id": "a.txt", "type": "DataResource", "representations":
                [{"format": "text/plain", "size": 5}, {"format": "text/html", "size": 9}]}"#,
        );
        assert_eq!(m.media_type.as_deref(), Some("text/plain"));
        assert_eq!(m.size, Some(5));
        assert_eq!(m.url.as_str(), "https://s.example/alice/a.txt");
    }

    #[test]
    fn a_single_representation_counts_and_one_without_a_format_is_skipped() {
        let m = only(
            r#"{"id": "b", "type": "DataResource",
                "representations": {"format": "text/csv", "size": 3}}"#,
        );
        assert_eq!(
            (m.media_type.as_deref(), m.size),
            (Some("text/csv"), Some(3))
        );
        let m = only(
            r#"{"id": "c", "type": "DataResource",
                "representations": [{"size": 1}, {"format": "image/png"}]}"#,
        );
        assert_eq!((m.media_type.as_deref(), m.size), (Some("image/png"), None));
    }

    #[test]
    fn a_member_of_the_earlier_drafts_states_its_own() {
        let body = r#"{"type": "Container", "items":
            [{"id": "d.txt", "type": "DataResource", "format": "text/plain", "size": 7}]}"#;
        let members = parse(&page("application/lws+json"), body.as_bytes()).unwrap();
        assert_eq!(members[0].media_type.as_deref(), Some("text/plain"));
        assert_eq!(members[0].size, Some(7));
    }

    #[test]
    fn a_container_has_no_format() {
        let m = only(r#"{"id": "sub/", "type": "Container", "format": "text/turtle", "size": 9}"#);
        assert!(m.directory);
        assert_eq!((m.media_type, m.size), (None, None));
    }

    #[test]
    fn types_may_be_lists_prefixed_or_full_iris_and_else_the_slash_tells() {
        let directories = [
            r#"{"id": "x", "type": ["http://example.org/Custom", "Container"]}"#,
            r#"{"id": "x", "type": "https://www.w3.org/ns/lws#Container"}"#,
            r#"{"id": "x", "type": "lws:Container"}"#,
            r#"{"id": "x/"}"#,
        ];
        for item in directories {
            assert!(only(item).directory, "{item}");
        }
        for item in [r#"{"id": "x/", "type": "DataResource"}"#, r#"{"id": "x"}"#] {
            assert!(!only(item).directory, "{item}");
        }
    }

    #[test]
    fn properties_exposed_from_a_description_do_not_replace_the_servers_own() {
        let m = only(
            r#"{"id": "f.txt",
                "http://purl.org/dc/terms/modified": {"@value": "1999-12-31T23:59:59Z"},
                "http://purl.org/dc/terms/format": "text/html",
                "https://schema.org/size": 1,
                "http://www.w3.org/1999/02/22-rdf-syntax-ns#type":
                    {"@id": "https://www.w3.org/ns/lws#Container"},
                "type": "DataResource",
                "representations": [{"format": "text/plain", "size": 5}],
                "modified": "2025-01-01T00:00:00Z"}"#,
        );
        assert!(!m.directory);
        assert_eq!(
            (m.media_type.as_deref(), m.size),
            (Some("text/plain"), Some(5))
        );
        let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
        assert_eq!(m.modified, Some(new_year));
    }

    #[test]
    fn a_time_without_a_zone_is_in_utc() {
        for text in ["2025-01-01T01:00:00+01:00", "2025-01-01T00:00:00"] {
            let item = format!(r#"{{"id": "x", "modified": "{text}"}}"#);
            let new_year = UNIX_EPOCH + Duration::from_secs(1_735_689_600);
            assert_eq!(only(&item).modified, Some(new_year), "{text}");
        }
        assert_eq!(
            only(r#"{"id": "x", "modified": "yesterday"}"#).modified,
            None
        );
        let precise = only(r#"{"id": "x", "modified": "2025-01-01T00:00:00.999999Z"}"#);
        assert_eq!(
            precise.modified,
            Some(UNIX_EPOCH + Duration::from_secs(1_735_689_600))
        );
    }

    #[test]
    fn a_member_that_cannot_be_read_does_not_hide_the_others() {
        let members = members(
            r#"{"type": "DataResource"}, {"id": 42}, {"id": "http://[bad"}, null, "text",
               {"id": "/"}, {"id": "good.txt", "size": "many", "representations": 7}"#,
        );
        let names: Vec<_> = members.iter().map(|m| m.name.as_str()).collect();
        assert_eq!(names, ["good.txt"]);
        assert_eq!(members[0].size, None);
    }

    #[test]
    fn anything_but_a_container_is_an_error() {
        for (media_type, body) in [
            (PROFILE, r#"{"type": "Person", "items": []}"#),
            (PROFILE, r#"{"type": "Container""#),
            ("application/json", "[]"),
            ("text/html", "<html></html>"),
        ] {
            let e = parse(&page(media_type), body.as_bytes()).unwrap_err();
            assert_eq!(e.kind(), ErrorKind::Io, "{body}");
            assert!(e.to_string().contains("https://s.example/alice/"), "{e}");
        }
    }
}
