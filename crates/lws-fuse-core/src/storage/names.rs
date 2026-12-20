//! The names that files and directories were to have, where the server has given them others.
//!
//! In LWS the server chooses the URL of what is created, and so its name. Programs look for a file under the name
//! that they gave it, so that is the one to show. For this to last until the next mount, and to be the same on
//! other computers, the names are kept on the server: in a small document in the directory, which its listing tells
//! by the media type. So a directory without such names costs nothing.
//!
//! The linkset of the directory would be the place for it, but all that is in there goes with each answer about the
//! directory as a header, so that servers do not take much of it. Those of the files could only be read one by one.
//!
//! Some may add files to a directory, and no more. With a document like that they could have the files of others
//! look like something else. So it only counts if the linkset of the directory leads to it, which nobody can change
//! who may not change the directory.

use std::collections::hash_map::Entry;
use std::collections::{BTreeMap, HashMap};
use std::sync::{Mutex, MutexGuard, OnceLock};
use std::time::Duration;

use lws_client::Url;
use lws_client::model::ResourceMetadata;
use serde_json::{Map, Value, json};
use tokio::sync::Mutex as AsyncMutex;
use tracing::{debug, info, warn};

use super::links::{Linkset, Place, is_final};
use super::moving::{is_answer_lost, status};
use super::request::Twice;
use super::write::Expected;
use super::{Listing, Member, Storage};
use crate::path::{conventional_url, name_of};
use crate::{Error, ErrorKind, Result, StoragePath};

/// The media type of such a document. It is not registered, which `x.` says (RFC 6838, 3.4).
const NAMES: &str = "application/x.lws-fuse.names+json";
const ACCEPT: &str = "application/x.lws-fuse.names+json, application/json;q=0.5, */*;q=0.1";
/// The relation of the link from a directory to its document.
pub(super) const RELATION: &str = "urn:lws-fuse:names";
/// How the document would like to be called.
const FILE_NAME: &str = "lws-fuse-names.json";
/// What it says about itself, as others see it, too.
const ABOUT: &str = "lws-fuse shows these files and directories under the names on the right, which they were given. \
                     The server has chosen those on the left. Without this file they have only those.";
/// How often to look again if somebody else changes a document, too, or an answer is lost.
const ATTEMPTS: usize = 3;

/// The document with the names in a directory, as the server has it.
#[derive(Debug, Clone)]
pub(super) struct Document {
    url: Url,
    etag: Option<String>,
    names: BTreeMap<Url, String>,
}

/// What has changed about the names, and is not in the documents yet.
#[derive(Default)]
pub(super) struct Names {
    /// By directory.
    changes: Mutex<HashMap<StoragePath, Changes>>,
    /// Locked while a document is written.
    writing: AsyncMutex<()>,
    /// To be called after each change.
    changed: OnceLock<Box<dyn Fn() + Send + Sync>>,
}

#[derive(Default)]
struct Changes {
    /// The name that each was to have; `None` if it goes by that of the server again, or is gone.
    names: BTreeMap<Url, Option<String>>,
    /// The server does not take them, so they only hold as long as the storage is mounted.
    stay_here: bool,
}

impl Names {
    fn all(&self) -> MutexGuard<'_, HashMap<StoragePath, Changes>> {
        self.changes.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// What has changed in this directory.
    pub fn changes_in(&self, directory: &StoragePath) -> BTreeMap<Url, Option<String>> {
        let all = self.all();
        all.get(directory)
            .map(|c| c.names.clone())
            .unwrap_or_default()
    }

    /// Where that is in this directory which was given this `name` lately.
    pub fn place_of(&self, directory: &StoragePath, name: &str) -> Option<Url> {
        let all = self.all();
        let mut names = all.get(directory)?.names.iter();
        let (url, _) = names.find(|(_, given)| given.as_deref() == Some(name))?;
        Some(url.clone())
    }

    fn set(&self, directory: &StoragePath, url: &Url, name: Option<&str>) {
        let stay_here = {
            let mut all = self.all();
            let changes = all.entry(directory.clone()).or_default();
            changes.names.insert(url.clone(), name.map(str::to_owned));
            changes.stay_here
        };
        if let Some(changed) = self.changed.get().filter(|_| !stay_here) {
            changed();
        }
    }

    /// Notes that what was at `url` in this directory, and shown under this `name`, is not there any more.
    pub fn remove(&self, directory: &StoragePath, name: &str, url: &Url) {
        if name_of(url).as_deref() != Some(name) {
            self.set(directory, url, None);
        }
    }

    /// Forgets the directory at `path`, and those below it.
    pub fn forget(&self, path: &StoragePath) {
        self.all().retain(|directory, _| !path.contains(directory));
    }

    /// Notes that the directory which was at `from`, with the URL `was`, is at `to` now, and has the URL `now`.
    pub fn moved(&self, from: &StoragePath, to: &StoragePath, was: &Url, now: &Url) {
        let mut all = self.all();
        let moved: Vec<_> = all.keys().filter(|d| from.contains(d)).cloned().collect();
        for directory in moved {
            let place = directory.moved(from, to);
            let (Some(mut changes), Some(place)) = (all.remove(&directory), place) else {
                continue;
            };
            let names = std::mem::take(&mut changes.names).into_iter();
            changes.names = names
                .map(|(url, name)| {
                    let rest = url.as_str().strip_prefix(was.as_str());
                    let place = rest.and_then(|rest| Url::parse(&format!("{now}{rest}")).ok());
                    (place.unwrap_or(url), name)
                })
                .collect();
            all.insert(place, changes);
        }
    }

    /// The directories whose documents are to be written.
    fn unsaved(&self) -> Vec<StoragePath> {
        let all = self.all();
        let unsaved = all.iter().filter(|(_, c)| !c.stay_here);
        unsaved.map(|(directory, _)| directory.clone()).collect()
    }

    /// Notes that the document of this directory has these `changes`.
    fn are_saved(&self, directory: &StoragePath, saved: &BTreeMap<Url, Option<String>>) {
        let mut all = self.all();
        let Some(changes) = all.get_mut(directory) else {
            return;
        };
        changes
            .names
            .retain(|url, name| saved.get(url) != Some(name));
        if changes.names.is_empty() {
            all.remove(directory);
        }
    }

    /// Notes that the server does not take the names in this directory. Returns one of them, and where it is.
    fn stay_here(&self, directory: &StoragePath) -> Option<(String, Url)> {
        let mut all = self.all();
        let changes = all.get_mut(directory)?;
        changes.stay_here = true;
        let mut names = changes.names.iter();
        names.find_map(|(url, name)| Some((name.clone()?, url.clone())))
    }
}

impl Document {
    /// Reads the document at `url`. What makes no sense in it is left out.
    fn parse(url: &Url, etag: Option<String>, text: &[u8]) -> Self {
        let document: Value = serde_json::from_slice(text).unwrap_or_default();
        let names = document["names"].as_object().into_iter().flatten();
        let names = names.filter_map(|(place, name)| {
            let name = name.as_str()?;
            StoragePath::root().child(name).ok()?;
            Some((url.join(place).ok()?, name.to_owned()))
        });
        Self {
            names: names.collect(),
            url: url.clone(),
            etag,
        }
    }

    /// The text of a document at `url` with these `names`. They go by URLs relative to that, so that they are right
    /// if the directory is moved with everything in it.
    fn text(url: &Url, names: &BTreeMap<Url, String>) -> String {
        let names = names.iter().map(|(place, name)| {
            let relative = url.make_relative(place);
            // One such as `a:b` would be read as another URL.
            let relative = relative.filter(|r| url.join(r).as_ref() == Ok(place));
            let place = relative.unwrap_or_else(|| place.to_string());
            (place, Value::from(name.as_str()))
        });
        let document = json!({ "about": ABOUT, "names": Map::from_iter(names) });
        format!("{document:#}\n")
    }

    /// Whether it is known which version this is, so that a change by somebody else is noticed.
    pub fn has_version(&self) -> bool {
        Expected::version(self.etag.as_deref()) != Expected::Anything
    }

    /// Whether it has a name for what is at `url`.
    pub fn has(&self, url: &Url) -> bool {
        self.names.contains_key(url)
    }
}

/// The names that something in a directory was to have: those in its `document`, and what has changed since. What
/// had changed `before` the document was read counts as well, as it may have been written into it only then.
fn together(
    document: Option<&Document>,
    before: &BTreeMap<Url, Option<String>>,
    now: &BTreeMap<Url, Option<String>>,
) -> Vec<(Url, String)> {
    let mut changes = before.clone();
    changes.extend(now.clone());
    let known = document.into_iter().flat_map(|d| &d.names);
    let known = known.filter(|(url, _)| !changes.contains_key(url));
    let mut names: Vec<_> = known.map(|(u, n)| (u.clone(), n.clone())).collect();
    names.extend(changes.into_iter().filter_map(|(u, n)| Some((u, n?))));
    names
}

/// Shows the `members` of a directory under the `names` that they were to have. If there are two with the same
/// name, the first of them has it. But what goes by the name of the server keeps that. Returns whether one of them
/// cannot be shown under its name.
fn give(members: &mut [Member], names: Vec<(Url, String)>) -> bool {
    let places = members.iter().enumerate();
    let places: HashMap<Url, usize> = places.map(|(i, m)| (m.url.clone(), i)).collect();
    let (mut given, mut left_out) = (HashMap::new(), false);
    let mut rest: Vec<bool> = vec![true; members.len()];
    for (url, name) in names {
        let Some(&i) = places.get(&url) else {
            continue;
        };
        match given.entry(name) {
            Entry::Occupied(_) => left_out = true,
            Entry::Vacant(free) => {
                free.insert(i);
                rest[i] = false;
            }
        }
    }
    let mut rest: Vec<usize> = (0..members.len()).filter(|i| rest[*i]).collect();
    while let Some(i) = rest.pop() {
        if let Some(other) = given.remove(&members[i].name) {
            left_out = true;
            rest.push(other); // so it goes by that of the server, too
        }
    }
    for (name, i) in given {
        members[i].name = name;
    }
    left_out
}

fn is_document(member: &Member) -> bool {
    let essence = member.media_type.as_deref().unwrap_or_default();
    let essence = essence.split(';').next().unwrap_or_default().trim();
    !member.directory && essence.eq_ignore_ascii_case(NAMES)
}

impl Storage {
    /// Has `changed` called whenever there is something to [save](Self::save_names).
    pub(crate) fn when_names_change(&self, changed: impl Fn() + Send + Sync + 'static) {
        let _ = self.names.changed.set(Box::new(changed));
    }

    /// Shows the `members` of a directory, whose headers are in `page`, under the names that they were to have.
    /// What had changed `before` they were listed is to be given. Returns the document with the names, which is not
    /// one of the members then, and whether a name could not be given.
    pub(super) async fn give_names(
        &self,
        directory: &StoragePath,
        page: &ResourceMetadata,
        members: &mut Vec<Member>,
        before: &BTreeMap<Url, Option<String>>,
    ) -> Result<(Option<Document>, bool)> {
        let (place, document) = self.names_of(page, members).await?;
        if let Some(place) = place {
            members.retain(|member| member.url != place);
        }
        let now = self.names.changes_in(directory);
        let names = together(document.as_ref(), before, &now);
        Ok((document, give(members, names)))
    }

    /// Where the document with the names in a directory is, if it has one among its `members`, and what it says, if
    /// that can be read.
    async fn names_of(
        &self,
        page: &ResourceMetadata,
        members: &[Member],
    ) -> Result<(Option<Url>, Option<Document>)> {
        let mut linked: Vec<Url> = page.links_with(RELATION).map(|l| l.href.clone()).collect();
        if linked.is_empty() && members.iter().any(is_document) {
            linked = self.linked_names(page).await?;
        }
        let is_member = |url: &&Url| members.iter().any(|m| m.url == **url && !m.directory);
        let Some(url) = linked.into_iter().find(|url| is_member(&url)) else {
            return Ok((None, None));
        };
        match self.document(&url, ACCEPT).await {
            Ok((found, text)) => {
                let document = Document::parse(&url, found.etag, &text);
                Ok((Some(url), Some(document)))
            }
            Err(e) if is_final(&e) => {
                warn!("Some names in {} are unknown: {e}", page.url);
                Ok((Some(url), None))
            }
            Err(e) => Err(e),
        }
    }

    /// Where the linkset of a directory says that the document is, for a server that does not have all links in the
    /// headers.
    async fn linked_names(&self, page: &ResourceMetadata) -> Result<Vec<Url>> {
        let place = Place::from_headers(page).filter(|place| !place.is_in_headers());
        let Some(place) = place else {
            return Ok(Vec::new());
        };
        match self.linkset(&place).await {
            Ok(linkset) => Ok(linkset.targets(RELATION)),
            Err(e) if is_final(&e) => {
                debug!("Whether the names in {} count is unknown: {e}", page.url);
                Ok(Vec::new())
            }
            Err(e) => Err(e),
        }
    }

    /// The path of something new that was to be at `path`, now that the server has put it at `url`. This is another
    /// only if somebody else was faster, and has that one.
    pub(super) async fn place_of_new(
        &self,
        path: &StoragePath,
        url: &Url,
        directory: bool,
    ) -> StoragePath {
        let Some((parent, name)) = path.split() else {
            return path.clone();
        };
        let Some(chosen) = name_of(url).filter(|chosen| chosen != name) else {
            if self.tree.has_name_for(&parent, url) {
                self.names.set(&parent, url, None); // which was for something else with this URL
            }
            return path.clone();
        };
        if self.is_taken(path, directory).await {
            let place = parent.child(&chosen).unwrap_or_else(|_| path.clone());
            warn!("Somebody else has just created {path}, so this is {place}");
            return place;
        }
        debug!("The server calls {path} {chosen}");
        self.names.set(&parent, url, Some(name));
        path.clone()
    }

    /// Whether somebody else has something at `path`, which the listing that was read before does not say.
    async fn is_taken(&self, path: &StoragePath, directory: bool) -> bool {
        let Some((parent, name)) = path.split() else {
            return true;
        };
        let (Ok(container), Ok(name)) = (
            self.container_url(&parent).await,
            StoragePath::root().child(name),
        ) else {
            return false;
        };
        if !container.path().ends_with('/') || container.query().is_some() {
            return false; // its URL says nothing about those of what is in it
        }
        // To list it all for each new file would take long in a large directory.
        let found = self
            .head(&conventional_url(&container, &name, directory))
            .await;
        if matches!(found.err().as_ref().and_then(status), Some(404 | 410)) {
            return false;
        }
        self.tree.forget(path);
        matches!(self.member(path).await, Ok(Some(_)))
    }

    /// Gives what is at `from` the name that the server has given it, if that is the one at `to`, in the same
    /// directory. Then nothing has to be copied. Returns whether it was so.
    pub async fn take_servers_name(&self, from: &StoragePath, to: &StoragePath) -> Result<bool> {
        let (Some((parent, name)), Some((destination, wanted))) = (from.split(), to.split()) else {
            return Ok(false);
        };
        if parent != destination || name == wanted {
            return Ok(false);
        }
        let member = self.member(from).await?;
        let Some(member) = member.filter(|m| name_of(&m.url).as_deref() == Some(wanted)) else {
            return Ok(false);
        };
        self.names.set(&parent, &member.url, None);
        if member.directory {
            self.names.moved(from, to, &member.url, &member.url);
        }
        self.tree.remove(from);
        let member = Member {
            name: wanted.to_owned(),
            ..member
        };
        self.tree.put(to, member);
        Ok(true)
    }

    /// Writes what has changed about the names into the documents of the directories. A [filesystem](crate::vfs::Vfs)
    /// does that by itself.
    ///
    /// # Errors
    /// If something has failed for now. What the server refuses is only logged, and not tried again.
    pub async fn save_names(&self) -> Result<()> {
        let mut result = Ok(());
        for directory in self.names.unsaved() {
            match self.save_names_in(&directory).await {
                Err(e) if e.kind() == ErrorKind::NotFound => self.names.forget(&directory),
                Err(e) if is_refusal(&e) => {
                    if let Some((name, url)) = self.names.stay_here(&directory) {
                        let chosen = name_of(&url).unwrap_or_default();
                        warn!(
                            "The server has given some files in {directory} other names, and does not let \
                             lws-fuse note the right ones there. So {name} is called {chosen} after the next \
                             mount, for one: {e}"
                        );
                    }
                }
                saved => result = result.and(saved),
            }
        }
        result
    }

    async fn save_names_in(&self, directory: &StoragePath) -> Result<()> {
        let _writing = self.names.writing.lock().await;
        let mut age = self.options.listing_ttl;
        let mut left = ATTEMPTS;
        loop {
            left -= 1;
            let changes = self.names.changes_in(directory);
            if changes.is_empty() {
                return Ok(());
            }
            let listing = self.listing(directory, age).await?;
            let (names, lost) = changed(&listing, &changes);
            let is_new = age.is_zero();
            let written = self.write_names(directory, &listing, names, is_new).await;
            let written = written.map_err(|e| match e.kind() {
                // Somebody has deleted the document, or the whole directory.
                ErrorKind::NotFound => e.meaning(ErrorKind::Changed, "the names are gone"),
                _ => e,
            });
            match written {
                Ok(document) => {
                    self.names.are_saved(directory, &changes);
                    self.tree.has_document(directory, document);
                    for (url, name) in lost {
                        let chosen = name_of(&url).unwrap_or_default();
                        warn!(
                            "{name} in {directory} is now what somebody else has created there, and this one is \
                             called {chosen}"
                        );
                        if let Ok(path) = directory.child(&name) {
                            self.tree.forget(&path);
                        }
                    }
                    return Ok(());
                }
                Err(e) if left > 0 && (e.kind() == ErrorKind::Changed || is_answer_lost(&e)) => {
                    debug!("{e}; looking at the names in {directory} again");
                    age = Duration::ZERO;
                }
                Err(e) => {
                    self.tree.forget_listing(directory);
                    return Err(e);
                }
            }
        }
    }

    /// Has these `names` in the document of a directory, as far as the `listing` does not have them yet. There is no
    /// document without names. If the listing `is_new`, it was read just for that.
    async fn write_names(
        &self,
        directory: &StoragePath,
        listing: &Listing,
        names: BTreeMap<Url, String>,
        is_new: bool,
    ) -> Result<Option<Document>> {
        let Some(document) = listing.document() else {
            if names.is_empty() {
                return Ok(None);
            }
            return self.add_document(directory, names, is_new).await;
        };
        if document.names == names {
            return Ok(Some(document.clone()));
        }
        if !names.is_empty() {
            return Ok(Some(self.replace_document(document, names).await?));
        }
        let url = &document.url;
        let expected = Expected::version(document.etag.as_deref());
        let delete = || {
            let mut request = self.client.delete(url);
            if let Expected::Version(etag) = &expected {
                request = request.if_match(etag);
            }
            self.within("DELETE", url, request.send())
        };
        self.with_retries(delete).await?;
        let linkset = self.linkset_of(directory).await?;
        self.link_names(&linkset, None).await?;
        Ok(None)
    }

    /// Creates the document of a directory, and links to it.
    async fn add_document(
        &self,
        directory: &StoragePath,
        names: BTreeMap<Url, String>,
        is_new: bool,
    ) -> Result<Option<Document>> {
        let container = self.container_url(directory).await?;
        let linkset = self.linkset_of(directory).await?;
        if let Some(other) = linkset.targets(RELATION).into_iter().next() {
            if !is_new {
                let message = format!("{directory} has got {other}, with names in it");
                return Err(Error::new(ErrorKind::Changed, message));
            }
            match self.head(&other).await {
                Err(e) if e.kind() == ErrorKind::NotFound => {}
                Err(e) => return Err(e),
                Ok(_) => {
                    let message =
                        format!("{directory} should have {other}, but does not show that");
                    return Err(Error::new(ErrorKind::Forbidden, message));
                }
            }
        }
        // The others are relative to its URL, which is not known before it is there.
        let text = Document::text(&container, &names);
        let create = || {
            let request = self.client.create(&container, text.clone(), NAMES);
            self.within("POST", &container, request.slug(FILE_NAME).send())
        };
        let created = self.retrying(Twice::Harmful, create).await?;
        let url = created.location;
        if !self.is_ours(&url) {
            let message = format!("the server has put the names in {directory} at {url}");
            return Err(Error::new(ErrorKind::Forbidden, message));
        }
        let mut document = Document::parse(&url, created.metadata.etag, text.as_bytes());
        let finish = async {
            if document.names != names {
                // This server does not keep files below their directories.
                document = self.replace_document(&document, names).await?;
            }
            self.link_names(&linkset, Some(&url)).await
        };
        if let Err(e) = finish.await {
            // Without the link it is a file like any other.
            let delete = || self.within("DELETE", &url, self.client.delete(&url).send());
            if let Err(left) = self.with_retries(delete).await {
                info!(
                    "{url} is left over from an attempt to note the names in {directory}: {left}"
                );
            }
            return Err(e);
        }
        Ok(Some(document))
    }

    /// Writes other names into a document, if it is still the same.
    async fn replace_document(
        &self,
        document: &Document,
        names: BTreeMap<Url, String>,
    ) -> Result<Document> {
        let url = &document.url;
        let text = Document::text(url, &names);
        let expected = Expected::version(document.etag.as_deref());
        let put = || {
            let mut request = self.client.update(url, text.clone(), NAMES);
            if let Expected::Version(etag) = &expected {
                request = request.if_match(etag);
            }
            self.within("PUT", url, request.send())
        };
        let written = self.with_retries(put).await?;
        Ok(Document {
            url: url.clone(),
            etag: written.etag,
            names,
        })
    }

    /// The links of a directory, as they are now.
    async fn linkset_of(&self, directory: &StoragePath) -> Result<Linkset> {
        let found = self.head(&self.container_url(directory).await?).await?;
        let Some(place) = Place::from_headers(&found) else {
            let message = format!("the server has no place for the links of {directory}");
            return Err(Error::new(ErrorKind::Unsupported, message));
        };
        self.linkset(&place).await
    }

    /// Has the link from a directory to the document with its names lead to `to`, or takes it away.
    async fn link_names(&self, linkset: &Linkset, to: Option<&Url>) -> Result<()> {
        let target = to.map(|url| json!([{ "href": url.as_str(), "type": NAMES }]));
        match linkset.with_own(RELATION, target) {
            Some(patch) => self.patch_links(linkset, &patch).await,
            None if to.is_none() => Ok(()),
            None => {
                let message = "the linkset of a directory has no place for its own links";
                Err(Error::new(ErrorKind::Unsupported, message))
            }
        }
    }

    /// Deletes the document with the names in the directory at `path`, if there is nothing else in there. Returns
    /// whether there was one.
    pub(super) async fn delete_names(&self, path: &StoragePath) -> bool {
        let _writing = self.names.writing.lock().await;
        let Ok(listing) = self.list(path).await else {
            return false;
        };
        let document = listing.document().filter(|_| listing.is_empty());
        let Some(url) = document.map(|document| &document.url) else {
            return false;
        };
        self.names.forget(path);
        let delete = || self.within("DELETE", url, self.client.delete(url).send());
        match self.with_retries(delete).await {
            Err(e) if e.kind() != ErrorKind::NotFound => {
                debug!("The names in {path} cannot be deleted: {e}");
                false
            }
            _ => true,
        }
    }
}

/// The names in a directory after these `changes`, as far as the `listing` is up to date. Where somebody else has
/// given the same name to something in there, that came first. Those that are `lost` for this reason come second.
fn changed(
    listing: &Listing,
    changes: &BTreeMap<Url, Option<String>>,
) -> (BTreeMap<Url, String>, Vec<(Url, String)>) {
    let names = listing.document().map(|d| d.names.clone());
    let mut names = names.unwrap_or_default();
    names.retain(|url, _| !changes.contains_key(url));
    let places = names.iter().map(|(url, name)| (name.clone(), url.clone()));
    let mut places: HashMap<String, Url> = places.collect();
    let mut lost = Vec::new();
    for (url, name) in changes {
        let Some(name) = name else {
            continue;
        };
        if let Some(other) = places.get(name) {
            if listing.members().any(|member| member.url == *other) {
                lost.push((url.clone(), name.clone()));
                continue;
            }
            names.remove(other); // which is gone
        }
        places.insert(name.clone(), url.clone());
        names.insert(url.clone(), name.clone());
    }
    (names, lost)
}

/// Whether the server does not let this user write the names down, rather than that something has failed for now.
fn is_refusal(error: &Error) -> bool {
    match error.kind() {
        ErrorKind::Changed | ErrorKind::Busy | ErrorKind::NoSpace => false,
        ErrorKind::Io => is_final(error),
        // Not if the user could not be signed in.
        ErrorKind::Forbidden => error.request().is_none() || is_final(error),
        _ => true,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn url(s: &str) -> Url {
        Url::parse("https://s.example/d/").unwrap().join(s).unwrap()
    }

    fn member(place: &str) -> Member {
        Member {
            name: name_of(&url(place)).unwrap(),
            url: url(place),
            directory: place.ends_with('/'),
            size: None,
            modified: None,
            media_type: None,
        }
    }

    fn names(names: &[(&str, &str)]) -> Vec<(Url, String)> {
        let names = names.iter();
        names.map(|(u, n)| (url(u), (*n).to_owned())).collect()
    }

    /// Under which names the members at these places are shown.
    fn shown(places: &[&str], given: &[(&str, &str)]) -> (Vec<String>, bool) {
        let mut members: Vec<_> = places.iter().map(|p| member(p)).collect();
        let left_out = give(&mut members, names(given));
        (members.into_iter().map(|m| m.name).collect(), left_out)
    }

    #[test]
    fn what_was_given_a_name_is_shown_under_that() {
        let (shown, left_out) = shown(
            &["a-b", "r-git/", "c"],
            &[("a-b", "a b"), ("r-git/", ".git"), ("gone", "c")],
        );
        assert_eq!(shown, ["a b", ".git", "c"]);
        assert!(!left_out);
    }

    /// `x~` was created first, and the server has called it `x`. So the real `x` had to be something else.
    #[test]
    fn a_name_of_the_server_is_free_if_nothing_is_shown_under_it() {
        let given = [("x", "x~"), ("x-2", "x")];
        assert_eq!(
            shown(&["x", "x-2"], &given),
            (vec!["x~".into(), "x".into()], false)
        );
    }

    #[test]
    fn nothing_is_shown_under_the_name_of_something_else() {
        for (places, given, expected) in [
            // Two were to have the same name.
            (
                &["1", "2"][..],
                &[("1", "a"), ("2", "a")][..],
                &["a", "2"][..],
            ),
            // The server calls something else so.
            (&["1", "a"], &[("1", "a")], &["1", "a"]),
            // So the next one cannot be called like the one before either.
            (
                &["a", "b", "c"],
                &[("b", "a"), ("c", "b")],
                &["a", "b", "c"],
            ),
        ] {
            let (shown, left_out) = shown(places, given);
            assert_eq!(shown, expected, "{given:?}");
            assert!(left_out, "{given:?}");
        }
    }

    #[test]
    fn a_document_is_read_as_it_was_written() {
        let here = url("lws-fuse-names.json");
        let given = [
            ("My-notes.txt", "My notes.txt"),
            ("r-git/", ".git"),
            ("a%20b", "a  b"),
            ("/elsewhere/1", "one"),
            ("./a:b", "a:b\u{e9}"),
            ("https://other.example/x", "x"),
        ];
        let given: BTreeMap<_, _> = names(&given).into_iter().collect();
        let text = Document::text(&here, &given);
        assert!(text.contains(r#""My-notes.txt": "My notes.txt""#), "{text}");
        assert!(text.contains(r#""r-git/": ".git""#), "{text}");
        let read = Document::parse(&here, None, text.as_bytes());
        assert_eq!(read.names, given);

        // Wherever the directory is by now.
        let moved = Url::parse("https://s.example/e/lws-fuse-names.json").unwrap();
        let read = Document::parse(&moved, None, text.as_bytes());
        let notes = Url::parse("https://s.example/e/My-notes.txt").unwrap();
        assert_eq!(
            read.names.get(&notes).map(String::as_str),
            Some("My notes.txt")
        );
    }

    #[test]
    fn what_makes_no_sense_in_a_document_is_left_out() {
        let here = url("names");
        for text in [
            "",
            "[]",
            "{}",
            r#"{"names": ["a"]}"#,
            r#"{"names": {"a": 1}}"#,
        ] {
            let read = Document::parse(&here, None, text.as_bytes());
            assert_eq!(read.names.len(), 0, "{text}");
        }
        let text =
            r#"{"names": {"a": "..", "b": "x/y", "c": "", "http://[bad": "d", "e": "good"}}"#;
        let read = Document::parse(&here, None, text.as_bytes());
        assert_eq!(read.names, names(&[("e", "good")]).into_iter().collect());
    }

    #[test]
    fn what_has_changed_since_a_document_was_written_counts_more() {
        let document = Document {
            url: url("names"),
            etag: None,
            names: names(&[("1", "one"), ("2", "two"), ("3", "three")])
                .into_iter()
                .collect(),
        };
        let change = |changes: &[(&str, Option<&str>)]| {
            let changes = changes.iter();
            let changes = changes.map(|(u, n)| (url(u), n.map(str::to_owned)));
            changes.collect::<BTreeMap<_, _>>()
        };
        let before = change(&[("2", None), ("4", Some("four")), ("5", Some("five"))]);
        let now = change(&[("1", Some("eins")), ("5", None)]);
        let all = together(Some(&document), &before, &now);
        assert_eq!(all, names(&[("3", "three"), ("1", "eins"), ("4", "four")]));
    }

    #[test]
    fn names_go_with_the_directory_that_they_are_in() {
        let path = |p| StoragePath::parse(p).unwrap();
        let all = Names::default();
        for (directory, place) in [("/d", "1"), ("/d/e", "e/2"), ("/dd", "/dd/3")] {
            all.set(&path(directory), &url(place), Some("x"));
        }
        all.set(&path("/d"), &url("/id/4"), Some("y"));
        let (was, now) = (url(""), url("/f/d/"));
        all.moved(&path("/d"), &path("/f/d"), &was, &now);
        let places = |directory| {
            let changes = all.changes_in(&path(directory));
            let places = changes.into_keys().map(|u| u.path().to_owned());
            places.collect::<Vec<_>>()
        };
        assert_eq!(places("/d"), [""; 0]);
        assert_eq!(places("/f/d"), ["/f/d/1", "/id/4"]);
        assert_eq!(places("/f/d/e"), ["/f/d/e/2"]);
        assert_eq!(places("/dd"), ["/dd/3"]);
        all.forget(&path("/f/d"));
        assert_eq!(all.unsaved(), [path("/dd")]);
    }
}
