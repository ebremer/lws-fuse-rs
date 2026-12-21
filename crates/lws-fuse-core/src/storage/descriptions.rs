//! The descriptions that clients have given files and directories: a title, keywords, whatever can be said in
//! RDF.
//!
//! Since the draft of 14 December 2026, LWS has one beside each resource, where its link with the relation
//! `describedby` leads. It is there as long as the resource is, and empty until somebody writes to it. A copy has
//! an empty one of its own. So it has to be given what the original's says, which is about the copy then.
//!
//! In earlier drafts clients made such links themselves, to a schema for example, which many files can share.
//! Nothing is ever written to a description that may be such a thing.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::sync::atomic::Ordering;

use lws_client::Url;
use lws_client::constants::media_type::TURTLE;
use lws_client::constants::rel;
use lws_client::model::ResourceMetadata;
use oxrdf::{BlankNode, NamedNode, NamedOrBlankNode, Term, Triple};
use oxttl::{TurtleParser, TurtleSerializer, TurtleSyntaxError};
use tracing::{debug, info, warn};

use super::links::{is_final, moved_url};
use super::moving::is_answer_lost;
use super::request::Twice;
use super::write::Expected;
use super::{Linked, Storage, UserLink};
use crate::{Error, ErrorKind, Result, StoragePath};

/// Which other types there are for what can be read as Turtle.
const N_TRIPLES: &str = "application/n-triples";
/// How often to look again if somebody else changes a description, too, or an answer is lost.
const ATTEMPTS: usize = 3;

/// Something that has a description, and where that is.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Described {
    resource: Url,
    description: Url,
    /// What is linked to it if it turns out that the server does not know of descriptions, so that a client has
    /// made the link to this one.
    linked: Option<Linked>,
}

impl Described {
    /// What the headers of a resource say about its description.
    pub(super) fn from_headers(found: &ResourceMetadata) -> Option<Self> {
        Some(Self {
            resource: found.subject(),
            description: found.described_by()?.clone(),
            linked: Linked::of_earlier_draft(found),
        })
    }
}

/// What a description says.
#[derive(Debug)]
pub(crate) enum Description {
    Statements(Statements),
    /// This, which is not the Turtle that it is said to be.
    Unclear(Vec<u8>),
    /// It cannot be read, for this reason.
    Unreadable(String),
}

/// What a copy could not be given.
#[derive(Debug)]
pub(crate) enum Refused {
    /// A description, in Turtle.
    Description(Vec<u8>),
    Links(Vec<UserLink>),
}

/// Some statements in RDF.
#[derive(Debug, Clone, Default)]
pub(crate) struct Statements {
    triples: Vec<Triple>,
    /// Short names for how IRIs begin, so that others can read it more easily.
    prefixes: BTreeMap<String, String>,
}

impl Statements {
    /// These statements.
    pub(super) fn triples(&self) -> &[Triple] {
        &self.triples
    }

    pub(super) fn parse(text: &[u8], base: &Url) -> std::result::Result<Self, TurtleSyntaxError> {
        // Servers pass on what clients have written, with IRIs that are none to the letter.
        let parser = TurtleParser::new().lenient();
        let based = parser.clone().with_base_iri(base.as_str());
        let mut parser = based.unwrap_or(parser).for_slice(text);
        let mut triples = Vec::new();
        let mut known = HashSet::new();
        for triple in parser.by_ref() {
            let triple = triple?;
            if known.insert(triple.clone()) {
                triples.push(triple);
            }
        }
        let prefixes = parser.prefixes();
        let prefixes = prefixes.map(|(name, iri)| (name.to_owned(), iri.to_owned()));
        Ok(Self {
            prefixes: prefixes.collect(),
            triples,
        })
    }

    /// The same once things are somewhere else: what was at each URL in `moved` is now at the one that belongs to
    /// it. No blank node has the name of one in another description.
    pub(super) fn after(&self, moved: &HashMap<Url, Url>) -> Self {
        let now = |iri: &str| moved_url(moved, &Url::parse(iri).ok()?).map(String::from);
        let mut names: HashMap<_, BlankNode> = HashMap::new();
        let mut change = Change {
            iri: &now,
            node: &mut |node| names.entry(node.clone()).or_default().clone(),
        };
        let triples = self.triples.iter().map(|t| change.triple(t)).collect();
        let prefixes = self.prefixes.iter();
        let prefixes = prefixes.map(|(name, iri)| {
            let iri = now(iri).unwrap_or_else(|| iri.clone());
            (name.clone(), iri)
        });
        Self {
            prefixes: prefixes.collect(),
            triples,
        }
    }

    /// Which of these are not among those that are `there`.
    ///
    /// Servers give blank nodes other names, so one cannot tell whether two are the same. Only if these have
    /// been `sent` there already, it is enough that there are as many that only differ in that.
    pub(super) fn missing(&self, there: &Self, sent: bool) -> Vec<Triple> {
        let known: HashSet<&Triple> = there.triples.iter().collect();
        let all = self.triples.iter();
        let (nameless, named): (Vec<_>, Vec<_>) = all.partition(|t| form(t) != **t);
        let mut missing: Vec<_> = named.into_iter().filter(|t| !known.contains(t)).collect();
        let mut left = HashMap::new();
        for triple in &there.triples {
            *left.entry(form(triple)).or_insert(0usize) += 1;
        }
        let mut is_there = |triple: &&Triple| match left.get_mut(&form(triple)) {
            Some(left) if *left > 0 => {
                *left -= 1;
                true
            }
            _ => false,
        };
        if !sent || !nameless.iter().all(&mut is_there) {
            missing.extend(nameless);
        }
        missing.into_iter().cloned().collect()
    }

    /// These and `more` of them, with the short names of `other`, too.
    fn and(mut self, more: Vec<Triple>, other: &Self) -> Self {
        self.triples.extend(more);
        for (name, iri) in &other.prefixes {
            let known = self.prefixes.entry(name.clone());
            known.or_insert_with(|| iri.clone());
        }
        self
    }

    pub(super) fn to_turtle(&self) -> Vec<u8> {
        let mut serializer = TurtleSerializer::new();
        for (name, iri) in &self.prefixes {
            let with_prefix = serializer.clone().with_prefix(name, iri);
            serializer = with_prefix.unwrap_or(serializer);
        }
        let mut serializer = serializer.for_writer(Vec::new());
        for triple in &self.triples {
            let written = serializer.serialize_triple(triple);
            written.expect("there is enough memory");
        }
        serializer.finish().expect("there is enough memory")
    }
}

/// A statement without the names of its blank nodes, which say nothing.
fn form(triple: &Triple) -> Triple {
    let nameless = BlankNode::new_unchecked("x-nameless");
    let mut change = Change {
        iri: &|_| None,
        node: &mut |_| nameless.clone(),
    };
    change.triple(triple)
}

/// Gives what statements are about other names.
struct Change<'a> {
    /// The new IRI for one, if there is another.
    iri: &'a dyn Fn(&str) -> Option<String>,
    node: &'a mut dyn FnMut(&BlankNode) -> BlankNode,
}

impl Change<'_> {
    fn named(&self, node: &NamedNode) -> NamedNode {
        let now = (self.iri)(node.as_str());
        now.map_or_else(|| node.clone(), NamedNode::new_unchecked)
    }

    fn triple(&mut self, triple: &Triple) -> Triple {
        Triple {
            subject: match &triple.subject {
                NamedOrBlankNode::NamedNode(node) => self.named(node).into(),
                NamedOrBlankNode::BlankNode(node) => (self.node)(node).into(),
            },
            predicate: self.named(&triple.predicate),
            object: match &triple.object {
                Term::NamedNode(node) => self.named(node).into(),
                Term::BlankNode(node) => (self.node)(node).into(),
                Term::Literal(literal) => literal.clone().into(),
                Term::Triple(triple) => self.triple(triple).into(),
            },
        }
    }
}

impl Storage {
    /// Notes that something that was just created has a description, if it has. Then no client has made the
    /// link to it.
    pub(super) fn look_for_description(&self, created: &ResourceMetadata) {
        if created.link(rel::DESCRIBEDBY).is_some() {
            self.has_descriptions.store(true, Ordering::Relaxed);
        }
    }

    /// What the description of something says, or `None` if that is nothing.
    pub(crate) async fn description_of(
        &self,
        described: &Described,
    ) -> Result<Option<Description>> {
        let place = &described.description;
        if is_same(place, &described.resource) {
            return Ok(None); // a server may take RDF for its own description, so it is in the content
        }
        if !self.is_ours(place) {
            let reason = format!("{place} is outside the storage");
            return Ok(Some(Description::Unreadable(reason)));
        }
        let (_, description) = match self.description_at(place).await {
            Err(e) if is_final(&e) => {
                return Ok(Some(Description::Unreadable(e.to_string())));
            }
            found => found?,
        };
        match description {
            Description::Statements(said) if said.triples.is_empty() => Ok(None),
            description => Ok(Some(description)),
        }
    }

    async fn description_at(&self, place: &Url) -> Result<(ResourceMetadata, Description)> {
        let (found, text) = self.document(place, TURTLE).await?;
        let media_type = found.content_type.as_deref().unwrap_or_default();
        let kind = media_type.split(';').next().unwrap_or_default().trim();
        if ![TURTLE, N_TRIPLES]
            .iter()
            .any(|k| kind.eq_ignore_ascii_case(k))
        {
            let message = format!("{place} is not Turtle, but {media_type:?}");
            return Err(Error::new(ErrorKind::Invalid, message));
        }
        let description = match Statements::parse(&text, &found.url) {
            Ok(statements) => Description::Statements(statements),
            Err(e) => {
                debug!("{place} is not valid Turtle: {e}");
                Description::Unclear(text)
            }
        };
        Ok((found, description))
    }

    /// Gives the file or directory at `path`, the copy of something `described`, what the `description` of that
    /// says. What is at each URL in `moved` is then at the one that belongs to it. Returns what the server
    /// does not take.
    ///
    /// If it `is_new`, nobody else has had anything to do with it. If the description may have been `sent`
    /// before, it is not added once more.
    pub(crate) async fn describe(
        &self,
        path: &StoragePath,
        described: &Described,
        description: &Description,
        moved: &HashMap<Url, Url>,
        is_new: bool,
        sent: bool,
    ) -> Result<Option<Refused>> {
        let gone = || Error::new(ErrorKind::NotFound, format!("no such file: {path}"));
        let url = self.url_of(path).await?.ok_or_else(gone)?;
        let found = self.head(&url).await?;
        let Some(place) = found.described_by() else {
            return self.link_as_client(path, described, moved, is_new).await;
        };
        if is_new {
            self.look_for_description(&found);
        }
        let statements = match description {
            Description::Statements(statements) => statements,
            Description::Unclear(text) => return Ok(Some(Refused::Description(text.clone()))),
            Description::Unreadable(reason) => {
                let resource = &described.resource;
                warn!(
                    "The description of {resource} is not copied, as it cannot be read: {reason}"
                );
                return Ok(None);
            }
        };
        let mut moved = moved.clone();
        moved.insert(without_fragment(&described.description), place.clone());
        let statements = statements.after(&moved);
        let refused = Ok(Some(Refused::Description(statements.to_turtle())));
        if is_same(place, &found.subject()) {
            info!("{path} is its own description, so it cannot be given another");
            return refused;
        }
        if !self.is_ours(place) {
            warn!("The description of {path} is outside the storage, at {place}");
            return refused;
        }
        match self.add_statements(&url, place, &statements, sent).await {
            Err(e) if is_final(&e) => {
                warn!("The server does not take the description of {path}: {e}");
                refused
            }
            Ok(false) => refused,
            Ok(true) => Ok(None),
            Err(e) => Err(e),
        }
    }

    /// The server does not know of descriptions, as in earlier drafts. So the original had that link from a client,
    /// and the copy at `path` gets it like its others.
    async fn link_as_client(
        &self,
        path: &StoragePath,
        described: &Described,
        moved: &HashMap<Url, Url>,
        is_new: bool,
    ) -> Result<Option<Refused>> {
        let Some(linked) = &described.linked else {
            return Ok(None);
        };
        let links = self.links_of(linked).await?.into_iter();
        let links: Vec<_> = links.map(|link| link.after(moved)).collect();
        let refused = self.add_links(path, &links, is_new).await?;
        Ok((!refused.is_empty()).then_some(Refused::Links(refused)))
    }

    /// Adds statements to the description at `place`, which is that of `resource`. Returns whether they are there
    /// then.
    async fn add_statements(
        &self,
        resource: &Url,
        place: &Url,
        statements: &Statements,
        mut sent: bool,
    ) -> Result<bool> {
        let mut left = ATTEMPTS;
        loop {
            let (found, description) = self.description_at(place).await?;
            let Description::Statements(there) = description else {
                warn!("What is at {place} is not changed, as it cannot be understood");
                return Ok(false);
            };
            let missing = statements.missing(&there, sent);
            if missing.is_empty() {
                return Ok(true);
            }
            if left == 0 {
                warn!("The server leaves out something of what {place} is to say");
                return Ok(false);
            }
            if !self.is_certainly_of(&found, resource) {
                warn!("What is at {place} is not changed, as it may not only be about {resource}");
                return Ok(false);
            }
            let whole = there.and(missing, statements);
            match self.put_description(&found, &whole).await {
                Ok(()) => left = 0,
                Err(e) if left > 1 && (e.kind() == ErrorKind::Changed || is_answer_lost(&e)) => {
                    debug!("{e}; looking at {place} again");
                    left -= 1;
                }
                Err(e) => return Err(e),
            }
            sent = true;
        }
    }

    /// Whether the description that was `found` belongs to `resource` alone, and is not something that a client
    /// has linked it to.
    fn is_certainly_of(&self, found: &ResourceMetadata, resource: &Url) -> bool {
        let says_so = found
            .links_with("describes")
            .any(|link| is_same(&link.href, resource));
        says_so || self.has_descriptions.load(Ordering::Relaxed)
    }

    /// Replaces a description, if it is still what was `found`.
    async fn put_description(&self, found: &ResourceMetadata, whole: &Statements) -> Result<()> {
        let (url, text) = (&found.url, whole.to_turtle());
        let expected = Expected::version(found.etag.as_deref());
        let send = || {
            let mut request = self.client.update(url, text.clone(), TURTLE);
            if let Expected::Version(etag) = &expected {
                request = request.if_match(etag);
            }
            self.within("PUT", url, request.send())
        };
        // A second one would be refused, as if somebody else had changed it.
        self.retrying(Twice::Harmful, send).await?;
        Ok(())
    }
}

/// Whether two URLs are of the same document.
fn is_same(a: &Url, b: &Url) -> bool {
    without_fragment(a) == without_fragment(b)
}

pub(super) fn without_fragment(url: &Url) -> Url {
    let mut url = url.clone();
    url.set_fragment(None);
    url
}

#[cfg(test)]
mod tests {
    use super::*;

    const OLD: &str = "https://s.example/d/a.txt";
    const NEW: &str = "https://s.example/d/b%20c.txt";

    fn url(s: &str) -> Url {
        Url::parse(s).unwrap()
    }

    /// What the description of the old file says.
    fn says(turtle: &str) -> Statements {
        Statements::parse(turtle.as_bytes(), &url("https://s.example/d/a.txt.desc")).unwrap()
    }

    /// Each statement on a line of its own, in the order of the alphabet.
    fn lines(statements: &Statements) -> Vec<String> {
        let triples = statements.triples.iter();
        let mut lines: Vec<_> = triples.map(|t| form(t).to_string()).collect();
        lines.sort();
        lines
    }

    fn moved() -> HashMap<Url, Url> {
        let urls = [
            (OLD, NEW),
            ("https://s.example/d/", "https://s.example/e/"),
            ("https://s.example/d/é", "https://s.example/d/è"),
        ];
        urls.map(|(old, new)| (url(old), url(new))).into()
    }

    #[test]
    fn what_is_said_about_the_old_url_is_said_about_the_new_one() {
        let said = says(
            r#"
            @prefix : <a.txt#> .
            @prefix dct: <http://purl.org/dc/terms/> .
            <a.txt> dct:title "a.txt", "https://s.example/d/a.txt" ; dct:hasPart :part, [ :of <a.txt> ] .
            :part dct:isPartOf <a.txt>, <.> .
            <é> dct:relation <https://s.example/d/%C3%A9> .
            <http://other.example/d/a.txt> dct:source <a.txt?version=1>, <a.txt.old>, <urn:a:b>, <b> .
            :part dct:says << <a.txt> dct:title "x" >> .
            "#,
        );
        let now = said.after(&moved());
        let (dct, new) = ("http://purl.org/dc/terms/", NEW);
        let mut expected = vec![
            format!(r#"<{new}> <{dct}title> "a.txt""#),
            format!(r#"<{new}> <{dct}title> "https://s.example/d/a.txt""#),
            format!("<{new}> <{dct}hasPart> <{new}#part>"),
            format!("<{new}> <{dct}hasPart> _:x-nameless"),
            format!("_:x-nameless <{new}#of> <{new}>"),
            format!("<{new}#part> <{dct}isPartOf> <{new}>"),
            format!("<{new}#part> <{dct}isPartOf> <https://s.example/e/>"),
            format!("<https://s.example/d/%C3%A8> <{dct}relation> <https://s.example/d/%C3%A8>"),
        ];
        for other in [
            "https://s.example/d/a.txt?version=1",
            "https://s.example/d/a.txt.old",
            "urn:a:b",
            "https://s.example/d/b",
        ] {
            expected.push(format!(
                "<http://other.example/d/a.txt> <{dct}source> <{other}>"
            ));
        }
        let mut found = lines(&now);
        // A statement about a statement, which also has one of its own.
        let about: Vec<_> = found
            .extract_if(.., |l| l.contains("says") || l.contains("reifies"))
            .collect();
        assert_eq!(about.len(), 2, "{about:?}");
        assert!(
            about.iter().any(|l| l.contains(&format!("<<( <{new}> "))),
            "{about:?}"
        );
        expected.sort();
        assert_eq!(found, expected);
        assert_eq!(now.prefixes[""], format!("{NEW}#"));
        assert_eq!(now.prefixes["dct"], dct);
    }

    #[test]
    fn what_is_written_says_the_same_as_what_was_read() {
        for turtle in [
            "",
            "<> a <T> .",
            r#"@prefix x: <http://x.example/> . <a.txt> x:p 1, 1.50, true, "a\n\"b\\", "c"@de-AT, "2026-12-20"^^x:date, ( 1 2 ) ."#,
            "_:a <p> _:b . _:b <p> _:a, [ <q> _:a ] .",
            "<a.txt> <p> <not an IRI> .",
        ] {
            let said = says(turtle);
            let text = said.to_turtle();
            let again = says(&String::from_utf8(text.clone()).unwrap());
            assert_eq!(lines(&again), lines(&said), "{turtle}");
            assert_eq!(again.prefixes, said.prefixes);
        }
        let short = says("@prefix dct: <http://purl.org/dc/terms/> . <a.txt> dct:title \"A\" .");
        let text = String::from_utf8(short.to_turtle()).unwrap();
        assert!(text.contains("dct:title \"A\""), "{text}");
        Statements::parse(b"<a> <b>", &url(OLD)).unwrap_err();
    }

    #[test]
    fn what_is_there_already_is_not_missing() {
        let there = says(r#"<a.txt> <p> "1", "2" . [ <q> "3" ] ."#);
        let missing = |turtle: &str, sent| says(turtle).missing(&there, sent).len();
        for (turtle, at_first, once_sent) in [
            ("", 0, 0),
            (r#"<a.txt> <p> "1" ."#, 0, 0),
            (r#"<a.txt> <p> "1", "3" ."#, 1, 1),
            // This may be another that is like the one there.
            (r#"[ <q> "3" ] ."#, 1, 0),
            (r#"[ <q> "3" ] . [ <q> "3" ] ."#, 2, 2),
            (r#"[ <q> "3", "4" ] ."#, 2, 2),
        ] {
            assert_eq!(missing(turtle, false), at_first, "{turtle}");
            assert_eq!(missing(turtle, true), once_sent, "{turtle}");
        }
    }

    /// Or else two that have nothing to do with each other would be taken for one.
    #[test]
    fn blank_nodes_get_names_that_nobody_else_has() {
        let one = says(r#"_:a <p> "1" ; <q> _:b ."#);
        let other = one.after(&HashMap::new());
        let both = one.clone().and(other.triples.clone(), &other);
        let read = says(&String::from_utf8(both.to_turtle()).unwrap());
        let subjects: HashSet<_> = read.triples.iter().map(|t| t.subject.clone()).collect();
        assert_eq!((read.triples.len(), subjects.len()), (4, 2));
    }

    #[test]
    fn the_short_names_that_were_there_stay() {
        let there = says("@prefix x: <http://x.example/> . @prefix z: <http://z.example/> .");
        let more = says("@prefix x: <http://y.example/> . @prefix y: <http://y.example/> .");
        let both = there.and(Vec::new(), &more);
        let expected = [
            ("x", "http://x.example/"),
            ("y", "http://y.example/"),
            ("z", "http://z.example/"),
        ];
        let expected = expected.map(|(name, iri)| (name.to_owned(), iri.to_owned()));
        assert_eq!(both.prefixes, BTreeMap::from(expected));
    }
}
