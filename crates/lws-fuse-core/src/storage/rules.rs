//! Whether a file or directory has access rules of its own, and giving them to a copy.
//!
//! LWS leaves it to the server who may do what. One with Web Access Control can keep rules beside each
//! resource, where a link with the relation `acl` leads, whether there are any or not. Without rules of its
//! own, a resource has those of the directory that it is in. A copy is without: so others may be able to read
//! it who could not read the original.
//!
//! So a copy is given the rules of the original, with what they say about that said about the copy. Nothing in
//! LWS says how a server takes them, so that is only done with those of Web Access Control. The copy has to have
//! them before it has anything in it.

use std::collections::HashMap;
use std::sync::atomic::Ordering;

use lws_client::Url;
use lws_client::constants::media_type::TURTLE;
use lws_client::model::ResourceMetadata;
use oxrdf::{Term, Triple};

use super::Storage;
use super::descriptions::{Statements, without_fragment};
use super::moving::status;
use super::request::Twice;
use super::write::Expected;
use crate::{Error, ErrorKind, Result, StoragePath};

/// What rules are asked for in. N-Triples first, which has every URL in full.
const ACCEPT: &str = "application/n-triples, text/turtle;q=0.9";
const TYPE: &str = "http://www.w3.org/1999/02/22-rdf-syntax-ns#type";
/// What Web Access Control calls a rule.
const AUTHORIZATION: &str = "http://www.w3.org/ns/auth/acl#Authorization";
/// How the names of Access Control Policies begin. Such rules are not those of Web Access Control.
const POLICIES: &str = "http://www.w3.org/ns/solid/acp#";

/// The access rules that a resource has of its own, as Web Access Control has them.
#[derive(Debug, Clone)]
pub(crate) struct OwnRules {
    /// Where they are.
    link: Url,
    /// What has them.
    resource: Url,
    statements: Statements,
}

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

    /// The access rules at `link`, which the resource at `resource` has of its own, so that a copy can be given them.
    /// `None` if there are none any more.
    ///
    /// # Errors
    /// [`ErrorKind::Unsupported`] if they are not those of Web Access Control, or cannot be read as RDF, and the
    /// error of the request if they cannot be read at all.
    pub(crate) async fn own_rules(&self, link: &Url, resource: &Url) -> Result<Option<OwnRules>> {
        if !self.is_ours(link) {
            let message =
                format!("the access rules of {resource} are on another server, at {link}");
            return Err(Error::new(ErrorKind::Forbidden, message));
        }
        let (found, text) = match self.document(link, ACCEPT).await {
            Ok(found) => found,
            Err(e) if e.kind() == ErrorKind::NotFound => return Ok(None),
            Err(e) => return Err(e),
        };
        let unsupported = |why: &str| {
            let message = format!("the access rules of {resource} {why}");
            Error::new(ErrorKind::Unsupported, message)
        };
        let statements = Statements::parse(&text, &found.url);
        let statements = statements.map_err(|e| unsupported(&format!("cannot be read: {e}")))?;
        if !is_access_control(&statements) {
            return Err(unsupported("are not those of Web Access Control"));
        }
        Ok(Some(OwnRules {
            link: link.clone(),
            resource: resource.clone(),
            statements,
        }))
    }

    /// Gives what is at `path`, which has just been created, or is replaced, the access `rules` of another, which are
    /// about it then. They are read again afterwards, as they are not to be other than intended.
    pub(crate) async fn give_rules(&self, path: &StoragePath, rules: &OwnRules) -> Result<()> {
        let no_rules = || {
            let message = format!("the server shows no place for the access rules of {path}");
            Error::new(ErrorKind::Unsupported, message)
        };
        let version = self.version(path).await?;
        let link = version.beside.rules.ok_or_else(no_rules)?;
        let resource = self.url_of(path).await?;
        let resource = resource.ok_or_else(|| Error::new(ErrorKind::NotFound, path.to_string()))?;
        if !self.is_ours(&link) {
            let message =
                format!("the access rules of {path} would be on another server, at {link}");
            return Err(Error::new(ErrorKind::Forbidden, message));
        }
        let moved = HashMap::from([
            (rules.resource.clone(), resource.clone()),
            (without_fragment(&rules.link), without_fragment(&link)),
        ]);
        let wanted = rules.statements.after(&moved);
        let text = wanted.to_turtle();
        // Whatever is there, which a server can want to be told: it replaces nothing else then.
        let there = match self.head(&link).await {
            Ok(found) => Some(Expected::version(found.etag.as_deref())),
            Err(e) if e.kind() == ErrorKind::NotFound => None,
            Err(e) => return Err(e),
        };
        let send = || {
            let request = self.client.update(&link, text.clone(), TURTLE);
            let request = match &there {
                None => request.if_none_match("*"),
                Some(Expected::Version(etag)) => request.if_match(etag),
                Some(_) => request,
            };
            self.within("PUT", &link, request.send())
        };
        self.retrying(Twice::Harmless, send).await?;
        let given = self.own_rules(&link, &resource).await;
        let given = given.ok().flatten().map(|given| given.statements);
        let missing = given.map(|given| wanted.missing(&given, true));
        if missing.is_none_or(|missing| !missing.is_empty()) {
            let message =
                format!("the server has not taken the access rules of {path} as they were sent");
            return Err(Error::new(ErrorKind::Unsupported, message));
        }
        Ok(())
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

/// Whether these are rules of Web Access Control, and of nothing else.
fn is_access_control(statements: &Statements) -> bool {
    let named =
        |term: &Term, iri: &str| matches!(term, Term::NamedNode(node) if node.as_str() == iri);
    let is_rule = |t: &Triple| t.predicate.as_str() == TYPE && named(&t.object, AUTHORIZATION);
    let of_policies = |t: &Triple| {
        let object =
            matches!(&t.object, Term::NamedNode(node) if node.as_str().starts_with(POLICIES));
        t.predicate.as_str().starts_with(POLICIES) || object
    };
    let triples = statements.triples();
    triples.iter().any(is_rule) && !triples.iter().any(of_policies)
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
