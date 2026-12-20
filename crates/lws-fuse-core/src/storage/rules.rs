//! Whether a file or directory has access rules of its own.
//!
//! LWS leaves it to the server who may do what. One with Web Access Control can keep rules beside each
//! resource, where a link with the relation `acl` leads, whether there are any or not. Without rules of its
//! own, a resource has those of the directory that it is in. A copy is always without: so others may be able
//! to read it who could not read the original.

use std::sync::atomic::Ordering;

use lws_client::Url;
use lws_client::model::ResourceMetadata;

use super::Storage;
use super::moving::status;
use crate::{Error, ErrorKind, Result, StoragePath};

/// What a server says about the access rules of a file or directory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Rules {
    /// It has none of its own.
    Inherited,
    /// It has some of its own.
    Own,
    /// This user may not know.
    Hidden,
}

impl Storage {
    /// Where the access rules of a resource would be, as its headers say.
    pub(super) fn rules_link(&self, found: &ResourceMetadata) -> Option<Url> {
        let resource = found.subject();
        let mut links = found.links.iter();
        let link = links.find(|link| link.rel == "acl" && link.is_about(&found.url, &resource))?;
        self.shows_rules.store(true, Ordering::Relaxed);
        Some(link.href.clone())
    }

    /// Whether the server has shown for anything yet where its access rules are.
    pub(crate) fn shows_rules(&self) -> bool {
        self.shows_rules.load(Ordering::Relaxed)
    }

    /// Where the access rules of the file at `path` would be. `None` if the server does not say, or if there is
    /// no such file any more.
    pub(crate) async fn rules_of(&self, path: &StoragePath) -> Result<Option<Url>> {
        match self.version(path).await {
            Ok(found) => Ok(found.beside.rules),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// Whether there are access rules at `link`.
    pub(crate) async fn rules_at(&self, link: &Url) -> Result<Rules> {
        if !self.is_ours(link) {
            return Ok(Rules::Hidden); // another server is not to get the user's credentials
        }
        match self.head(link).await {
            Ok(_) => Ok(Rules::Own),
            Err(e) => after(e),
        }
    }
}

/// What it says about access rules that they could not be looked at. The same error if that is nothing.
fn after(error: Error) -> Result<Rules> {
    match error.kind() {
        ErrorKind::NotFound => Ok(Rules::Inherited),
        ErrorKind::Io | ErrorKind::Busy => Err(error),
        _ if status(&error).is_some() => Ok(Rules::Hidden),
        _ => Err(error), // the user could not be signed in
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::storage::Options;

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    /// Where the access rules of `https://s.example/a` are if it has this `Link` header.
    fn link(header: &str) -> (Option<String>, bool) {
        let storage = Storage::at(url("https://s.example/"), None, Options::default()).unwrap();
        let headers = [("link", header.parse().unwrap())];
        let headers = headers.map(|(name, value)| (http::HeaderName::from_static(name), value));
        let a = url("https://s.example/a");
        let found =
            ResourceMetadata::from_parts(a, http::StatusCode::OK, headers.into_iter().collect());
        let link = storage.rules_link(&found).map(String::from);
        (link, storage.shows_rules())
    }

    #[test]
    fn the_link_to_the_access_rules_is_found() {
        let expected = (Some("https://s.example/a.acl".to_owned()), true);
        for header in [
            r#"<a.acl>; rel="acl""#,
            r#"<https://s.example/a.acl>; rel=ACL; anchor="https://s.example/a""#,
            r##"<b>; rel="acl"; anchor="#b", <c>; rel="up", </a.acl>; rel="acl""##,
        ] {
            assert_eq!(link(header), expected, "{header}");
        }
        for header in [r#"<b>; rel="up""#, r##"<b>; rel="acl"; anchor="#b""##] {
            assert_eq!(link(header), (None, false), "{header}");
        }
    }

    #[test]
    fn without_a_credential_nothing_is_known_about_access_rules() {
        let error = lws_client::Error::Authentication {
            message: "the token exchange was refused".into(),
            error: None,
            error_description: None,
        };
        assert_eq!(
            after(error.into()).unwrap_err().kind(),
            ErrorKind::Forbidden
        );
    }
}
