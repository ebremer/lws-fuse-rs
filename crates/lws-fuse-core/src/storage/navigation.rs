//! Finding the resource at a path, through the listings of the containers above it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant, SystemTime};

use lru::LruCache;
use lws_client::Url;
use tokio::sync::Mutex as AsyncMutex;

use super::names::Document;
use super::{Beside, Member, Storage, listing};
use crate::path::{conventional_url, name_of};
use crate::{Error, ErrorKind, Result, StoragePath};

/// How many paths to remember the URLs of.
const MAX_NODES: NonZeroUsize = NonZeroUsize::new(100_000).expect("not zero");
/// How many listings to keep before the old ones are cleared out.
const MAX_LISTINGS: usize = 1024;
/// A listing with more pages than this is taken for one without an end.
const MAX_PAGES: usize = 10_000;

/// The members of a directory, by name.
#[derive(Debug, Default, Clone)]
pub struct Listing {
    members: BTreeMap<String, Member>,
    /// Some cannot be shown under their names, as others have them. Which those are depends on all members, so a
    /// change here is not made in the listing, which is read again.
    hides_some: bool,
    /// What belongs to the directory itself.
    beside: Beside,
    /// What has the names of some of these. It is not shown.
    document: Option<Document>,
}

impl Listing {
    /// What belongs to the directory itself.
    pub fn beside(&self) -> &Beside {
        &self.beside
    }

    /// The member with this name.
    pub fn get(&self, name: &str) -> Option<&Member> {
        self.members.get(name)
    }

    /// The members, in the order of their names.
    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.members.values()
    }

    /// Whether it has no members.
    pub fn is_empty(&self) -> bool {
        self.members.is_empty()
    }

    pub(super) fn document(&self) -> Option<&Document> {
        self.document.as_ref()
    }
}

/// Where a path leads.
#[derive(Debug, Clone)]
struct Node {
    url: Url,
    container: bool,
}

/// What the last attempt to list a directory gave, and when.
struct Outcome {
    result: Result<Arc<Listing>>,
    at: Instant,
}

/// The latest outcome for one directory. Whoever lists the directory holds the lock meanwhile, so
/// that others wait for the result instead of asking for the same.
type Slot = Arc<AsyncMutex<Option<Outcome>>>;

/// What is known about the storage's hierarchy.
pub(super) struct Tree {
    /// Kept until the server says otherwise, or the path changes here.
    nodes: Mutex<LruCache<StoragePath, Node>>,
    /// Kept for [`Options::listing_ttl`](super::Options::listing_ttl).
    listings: Mutex<HashMap<StoragePath, Slot>>,
    /// The directories in which this program has changed what is there since they were listed, by the number of the
    /// last such change. Servers date a directory by that, so the date that the listing has is old.
    stale: Mutex<HashMap<StoragePath, u64>>,
    /// How many such changes there have been.
    changes: AtomicU64,
}

impl Default for Tree {
    fn default() -> Self {
        Self {
            nodes: Mutex::new(LruCache::new(MAX_NODES)),
            listings: Mutex::default(),
            stale: Mutex::default(),
            changes: AtomicU64::new(0),
        }
    }
}

impl Tree {
    fn nodes(&self) -> MutexGuard<'_, LruCache<StoragePath, Node>> {
        self.nodes.lock().unwrap_or_else(|e| e.into_inner())
    }

    fn stale(&self) -> MutexGuard<'_, HashMap<StoragePath, u64>> {
        self.stale.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes that this program has changed what is in the directory at `path`.
    fn changed_in(&self, path: &StoragePath) {
        // The date of the root is asked for each time.
        if !path.is_root() {
            let number = self.changes.fetch_add(1, Ordering::SeqCst) + 1;
            self.stale().insert(path.clone(), number);
        }
    }

    /// The number of the last change in the directory at `path` since its date was known, if there was one.
    fn is_stale(&self, path: &StoragePath) -> Option<u64> {
        self.stale().get(path).copied()
    }

    /// Notes the `date` of the directory at `path`, which the server has given after the change `number`.
    fn dated(&self, path: &StoragePath, number: u64, date: SystemTime) {
        let mut stale = self.stale();
        if stale.get(path) != Some(&number) {
            return; // what it says is old again
        }
        stale.remove(path);
        drop(stale);
        self.change_listing_of(path, |members| {
            members.get_mut(path.split()?.1)?.modified = Some(date);
            Some(())
        });
    }

    /// Notes that the directory at `path` has been read after the change `number`, with what is in it: the dates of
    /// its directories are new.
    fn listed(&self, path: &StoragePath, number: u64, listing: &Listing) {
        let mut stale = self.stale();
        if stale.is_empty() {
            return;
        }
        for member in listing.members().filter(|member| member.directory) {
            if let Ok(child) = path.child(&member.name) {
                if stale.get(&child).is_some_and(|&changed| changed <= number) {
                    stale.remove(&child);
                }
            }
        }
    }

    fn slot(&self, path: &StoragePath, ttl: Duration) -> Slot {
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        if listings.len() >= MAX_LISTINGS {
            listings.retain(|_, slot| match slot.try_lock() {
                Ok(outcome) => outcome.as_ref().is_some_and(|o| o.at.elapsed() <= ttl),
                Err(_) => true, // being listed
            });
        }
        listings.entry(path.clone()).or_default().clone()
    }

    /// Forgets `path` and everything below it, and the listing it is in. A listing still under way
    /// is forgotten too: those who wait for it get it, but nobody after them.
    pub(super) fn forget(&self, path: &StoragePath) {
        let mut nodes = self.nodes();
        let below = nodes.iter().map(|(p, _)| p).filter(|p| path.contains(p));
        for p in below.cloned().collect::<Vec<_>>() {
            nodes.pop(&p);
        }
        drop(nodes);
        self.stale().retain(|p, _| !path.contains(p));
        let parent = path.split().map(|(parent, _)| parent);
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        listings.retain(|p, _| !path.contains(p) && Some(p) != parent.as_ref());
    }

    /// Forgets the listing that `path` is in, after a change to its attributes.
    pub(super) fn forget_listing_of(&self, path: &StoragePath) {
        if let Some((parent, _)) = path.split() {
            self.forget_listing(&parent);
        }
    }

    /// Forgets the listing of the directory at `path`.
    pub(super) fn forget_listing(&self, path: &StoragePath) {
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        listings.remove(path);
    }

    /// Notes that this program has put `member` at `path`, instead of what was there.
    pub(super) fn put(&self, path: &StoragePath, member: Member) {
        let node = Node {
            url: member.url.clone(),
            container: member.directory,
        };
        self.forget_below(path);
        self.change_listing_of(path, |members| {
            // Nobody else could be asked when a directory was last modified.
            let is_known = !member.directory || member.modified.is_some();
            // It may have been listed before it was known what it was to be called.
            let chosen = name_of(&member.url).filter(|chosen| *chosen != member.name);
            if let Some(chosen) = chosen {
                if members.get(&chosen).is_some_and(|m| m.url == member.url) {
                    members.remove(&chosen);
                }
            }
            is_known.then(|| members.insert(member.name.clone(), member))
        });
        self.nodes().put(path.clone(), node);
        if let Some((directory, _)) = path.split() {
            self.changed_in(&directory);
        }
    }

    /// Notes that this program has deleted what was at `path`.
    pub(super) fn remove(&self, path: &StoragePath) {
        self.forget_below(path);
        self.change_listing_of(path, |members| {
            let name = path.split()?.1;
            Some(members.remove(name))
        });
        if let Some((directory, _)) = path.split() {
            self.changed_in(&directory);
        }
    }

    /// Forgets `path` and everything below it, but not that its directory has it.
    fn forget_below(&self, path: &StoragePath) {
        let mut nodes = self.nodes();
        let was = nodes.pop(path);
        // There can be very many, and most of what is put somewhere or deleted is a file.
        if was.is_none_or(|node| node.container) {
            let below = nodes.iter().map(|(p, _)| p).filter(|p| path.contains(p));
            for p in below.cloned().collect::<Vec<_>>() {
                nodes.pop(&p);
            }
        }
        drop(nodes);
        self.stale().retain(|p, _| !path.contains(p));
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        listings.retain(|p, _| !path.contains(p));
    }

    /// Makes a change that this program has made in the directory of `path` in its listing, too, so that it
    /// need not be read again for that. It is forgotten if `change` returns `None`, and if it is just being
    /// read, as it may be from before the change.
    fn change_listing_of<T>(
        &self,
        path: &StoragePath,
        change: impl FnOnce(&mut BTreeMap<String, Member>) -> Option<T>,
    ) {
        if let Some((directory, _)) = path.split() {
            self.change_listing(&directory, |listing| {
                change(&mut listing.members).filter(|_| !listing.hides_some)
            });
        }
    }

    fn change_listing<T>(
        &self,
        directory: &StoragePath,
        change: impl FnOnce(&mut Listing) -> Option<T>,
    ) {
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = listings.get(directory).cloned() else {
            return;
        };
        let changed = slot.try_lock().ok().and_then(|mut latest| {
            let listing = latest.as_mut()?.result.as_mut().ok()?;
            change(Arc::make_mut(listing))
        });
        if changed.is_none() {
            listings.remove(directory);
        }
    }

    /// Notes that this program has written the names in a directory into this `document`, or deleted it.
    pub(super) fn has_document(&self, directory: &StoragePath, document: Option<Document>) {
        let is_known = document.as_ref().is_none_or(Document::has_version);
        self.change_listing(directory, |listing| {
            listing.document = document;
            is_known.then_some(()) // or the next change could overwrite what others have noted
        });
        self.changed_in(directory); // it is in there
    }

    /// Whether the last listing of a directory came with a name for what is at `url`.
    pub(super) fn has_name_for(&self, directory: &StoragePath, url: &Url) -> bool {
        let listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        let slot = listings.get(directory).cloned();
        drop(listings);
        slot.is_some_and(|slot| {
            let latest = slot.try_lock().ok();
            let listing = latest
                .as_ref()
                .and_then(|l| l.as_ref()?.result.as_ref().ok());
            listing.is_some_and(|l| l.document.as_ref().is_some_and(|d| d.has(url)))
        })
    }

    /// Notes that this program has replaced the content of the file at `path`.
    pub(super) fn replaced(&self, path: &StoragePath) {
        self.change_listing_of(path, |members| {
            members.get_mut(path.split()?.1)?.size = None; // so that the server is asked
            Some(())
        });
    }
}

/// Shows the `members` of the directory at `container` that have the same name under names of their own: with a
/// number, such as `x (2).txt`, that nothing else has. The one keeps the name that a server whose URLs mirror the
/// hierarchy would have there, or else the one whose URL comes first; the others are numbered in the order of their
/// URLs. So each is shown under the same name each time, as long as no other comes or goes. Returns whether one was
/// given another name.
fn tell_apart(container: &Url, members: &mut [Member]) -> bool {
    let mut alike: BTreeMap<String, Vec<usize>> = BTreeMap::new();
    for (i, member) in members.iter().enumerate() {
        alike.entry(member.name.clone()).or_default().push(i);
    }
    let mut taken: HashSet<String> = alike.keys().cloned().collect();
    let mut renamed = false;
    for (name, mut alike) in alike.into_iter().filter(|(_, alike)| alike.len() > 1) {
        let is_expected = |member: &Member| {
            let path = StoragePath::root().child(&name);
            path.is_ok_and(|path| {
                conventional_url(container, &path, member.directory) == member.url
            })
        };
        alike.sort_by_key(|&i| {
            (
                !is_expected(&members[i]),
                members[i].url.as_str().to_owned(),
            )
        });
        let mut number = 1;
        for &i in &alike[1..] {
            let numbered = loop {
                number += 1;
                let numbered = numbered(&name, number, members[i].directory);
                if taken.insert(numbered.clone()) {
                    break numbered;
                }
            };
            let url = &members[i].url;
            tracing::debug!(
                "{url} has the same name as another, {name}, so it is shown as {numbered}"
            );
            members[i].name = numbered;
            renamed = true;
        }
    }
    renamed
}

/// `name` with a `number`, before the extension of a file.
fn numbered(name: &str, number: usize, directory: bool) -> String {
    let dot = name.rfind('.').filter(|&dot| dot > 0 && !directory);
    let (stem, extension) = name.split_at(dot.unwrap_or(name.len()));
    format!("{stem} ({number}){extension}")
}

impl Storage {
    /// The members of the directory at `path`, as the server lists them now.
    pub async fn list(&self, path: &StoragePath) -> Result<Arc<Listing>> {
        self.listing(path, Duration::ZERO).await
    }

    /// The listing of the directory at `path`, at most `max_age` old.
    ///
    /// (Boxed, because finding a directory's URL takes the listing of the one above it.)
    pub(crate) fn listing<'a>(
        &'a self,
        path: &'a StoragePath,
        max_age: Duration,
    ) -> Pin<Box<dyn Future<Output = Result<Arc<Listing>>> + Send + 'a>> {
        Box::pin(async move {
            let asked = Instant::now();
            let slot = self.tree.slot(path, self.options.listing_ttl);
            let mut latest = slot.lock().await;
            if let Some(outcome) = &*latest {
                // An outcome that came while this waited is as good as its own, a failure too: or
                // else, with the server gone, each of those waiting would wait for it in turn.
                let recent = outcome.result.is_ok() && outcome.at.elapsed() < max_age;
                if recent || outcome.at >= asked {
                    return outcome.result.clone();
                }
            }
            let result = self.fetch_listing(path).await.map(Arc::new);
            *latest = Some(Outcome {
                result: result.clone(),
                at: Instant::now(),
            });
            result
        })
    }

    async fn fetch_listing(&self, path: &StoragePath) -> Result<Listing> {
        let changes = self.tree.changes.load(Ordering::SeqCst);
        let container = self.container_url(path).await?;
        let names_before = self.names.changes_in(path);
        let mut listing = Listing::default();
        let (mut first, mut members) = (None, Vec::new());
        let mut read = HashSet::new();
        let mut next = Some(container.clone());
        while let Some(url) = next.filter(|url| !read.contains(url)) {
            if read.len() == MAX_PAGES {
                let message = format!("the listing of {path} has more than {MAX_PAGES} pages");
                return Err(Error::new(ErrorKind::Io, message));
            }
            let (page, body) = self
                .document(&url, listing::ACCEPT)
                .await
                .inspect_err(|e| self.forget_if_missing(path, e))?;
            if read.is_empty() {
                listing.beside = self.beside(&page);
            }
            read.insert(url);
            let listed = listing::parse(&page, &body)?.into_iter();
            members.extend(listed.filter(|m| m.url != container && self.is_ours(&m.url)));
            next = page.link("next").map(|link| link.href.clone());
            if let Some(url) = next.as_ref().filter(|url| !self.is_ours(url)) {
                let message = format!(
                    "the listing of {path} continues at {url}, outside the storage's origin; \
                     not following it"
                );
                return Err(Error::new(ErrorKind::Io, message));
            }
            first.get_or_insert(page);
        }
        // One that is listed twice, on two pages for example, is one.
        let mut listed = HashSet::new();
        members.retain(|member| listed.insert(member.url.clone()));
        if let Some(page) = first {
            let names = self.give_names(path, &page, &mut members, &names_before);
            (listing.document, listing.hides_some) = names.await?;
        }
        if tell_apart(&container, &mut members) {
            listing.hides_some = true;
        }
        for member in members {
            self.add_member(path, member, &mut listing);
        }
        self.tree.listed(path, changes, &listing);
        Ok(listing)
    }

    /// Whether the date that the listing has for the directory at `path` is old, as this program has changed what
    /// is in it since.
    pub(crate) fn date_is_old(&self, path: &StoragePath) -> bool {
        self.tree.is_stale(path).is_some()
    }

    /// When the directory at `path`, which its directory lists as `member`, was last modified. Servers date a directory
    /// by what is in it. So if this program has changed that since, the date in the listing is old, and the server is
    /// asked again. Otherwise a program that looks at the directory soon after could find that it has changed while it
    /// read it: `tar` does. Where the listing has no date there is none to ask for, and the directory always has the
    /// time of the mount.
    pub(crate) async fn date_of(&self, path: &StoragePath, member: &Member) -> Option<SystemTime> {
        let (Some(listed), Some(number)) = (member.modified, self.tree.is_stale(path)) else {
            return member.modified;
        };
        let found = self.head(&member.url).await;
        if let Some(date) = found.ok().and_then(|found| found.last_modified_time()) {
            self.tree.dated(path, number, date);
            return Some(date);
        }
        // Then it is in the listing.
        let Some((parent, name)) = path.split() else {
            return Some(listed);
        };
        let listing = self.listing(&parent, Duration::ZERO).await;
        let again = listing.ok().and_then(|listing| listing.get(name)?.modified);
        again.or(Some(listed))
    }

    /// Adds a member, unless another one has its name already, which [`tell_apart`] has seen to.
    fn add_member(&self, directory: &StoragePath, member: Member, listing: &mut Listing) {
        let Ok(path) = directory.child(&member.name) else {
            return;
        };
        if listing.members.contains_key(&member.name) {
            tracing::debug!("{} has another {}: {}", directory, member.name, member.url);
            listing.hides_some = true;
            return;
        }
        let node = Node {
            url: member.url.clone(),
            container: member.directory,
        };
        self.tree.nodes().put(path, node);
        listing.members.insert(member.name.clone(), member);
    }

    /// The member at `path`, which is not the root, as its directory lists it.
    pub(super) async fn member(&self, path: &StoragePath) -> Result<Option<Member>> {
        let Some((parent, name)) = path.split() else {
            return Ok(None);
        };
        match self.listing(&parent, self.options.listing_ttl).await {
            Ok(listing) => Ok(listing.get(name).cloned()),
            Err(e) if e.kind() == ErrorKind::NotFound => Ok(None), // no directory, no member
            // The listing is private, but the member may not be.
            Err(e) if e.kind() == ErrorKind::Forbidden => self.probe(path, &parent, name).await,
            Err(e) => Err(e),
        }
    }

    /// Looks for `path`, which is `name` in the directory `parent`, where a server whose URLs mirror the hierarchy
    /// would keep it, or where this one is known to.
    async fn probe(
        &self,
        path: &StoragePath,
        parent: &StoragePath,
        name: &str,
    ) -> Result<Option<Member>> {
        let known = self.names.place_of(parent, name);
        let guesses = [false, true].map(|container| {
            let guess = conventional_url(&self.root, path, container);
            (known.clone().unwrap_or(guess), container)
        });
        for (guess, container) in guesses {
            let found = match self.head(&guess).await {
                Ok(found) => found,
                Err(e) if e.kind() == ErrorKind::NotFound => continue,
                Err(e) => return Err(e),
            };
            let directory = found.is_container() || (container && !found.is_data_resource());
            let redirected = self.is_ours(&found.url);
            let url = if redirected { found.url.clone() } else { guess };
            let node = Node {
                url: url.clone(),
                container: directory,
            };
            self.tree.nodes().put(path.clone(), node);
            let size = if directory {
                None
            } else {
                Some(self.size_of(&url, &found).await)
            };
            return Ok(Some(Member {
                name: name.to_owned(),
                url,
                directory,
                size,
                modified: found.last_modified_time(),
                media_type: found.content_type.filter(|_| !directory),
            }));
        }
        Ok(None)
    }

    async fn node(&self, path: &StoragePath) -> Result<Option<Node>> {
        if path.is_root() {
            return Ok(Some(Node {
                url: self.root.clone(),
                container: true,
            }));
        }
        let known = self.tree.nodes().get(path).cloned();
        if known.is_some() {
            return Ok(known);
        }
        let member = self.member(path).await?;
        Ok(member.map(|m| Node {
            url: m.url,
            container: m.directory,
        }))
    }

    /// The URL of what is at `path`, or `None` if there is nothing.
    pub(crate) async fn url_of(&self, path: &StoragePath) -> Result<Option<Url>> {
        Ok(self.node(path).await?.map(|node| node.url))
    }

    pub(super) async fn container_url(&self, path: &StoragePath) -> Result<Url> {
        match self.node(path).await? {
            Some(node) if node.container => Ok(node.url),
            _ => Err(Error::new(
                ErrorKind::NotFound,
                format!("no such directory: {path}"),
            )),
        }
    }

    /// Forgets what is known about `path` if `error` says that nothing is there any more.
    pub(super) fn forget_if_missing(&self, path: &StoragePath, error: &Error) {
        if error.kind() == ErrorKind::NotFound {
            self.tree.forget(path);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const CONTAINER: &str = "https://s.example/alice/d/";

    /// The names that members with these URLs and names are shown under, in the order given, and whether one is
    /// shown under another name.
    fn shown(members: &[(&str, &str)]) -> (Vec<String>, bool) {
        let container = Url::parse(CONTAINER).unwrap();
        let mut members: Vec<_> = members
            .iter()
            .map(|(url, name)| Member {
                name: (*name).into(),
                url: container.join(url).unwrap(),
                directory: url.ends_with('/'),
                size: None,
                modified: None,
                media_type: None,
            })
            .collect();
        let renamed = tell_apart(&container, &mut members);
        (members.into_iter().map(|m| m.name).collect(), renamed)
    }

    #[test]
    fn what_has_the_name_of_another_gets_a_number() {
        let x = [
            ("/elsewhere/x.txt", "x.txt"),
            ("x.txt", "x.txt"),
            ("/other/x.txt", "x.txt"),
        ];
        assert_eq!(
            shown(&x),
            (
                vec!["x (2).txt".into(), "x.txt".into(), "x (3).txt".into()],
                true
            )
        );
        // A file and a directory, both where the hierarchy has them: the URL that comes first.
        let both = [("x/", "x"), ("x", "x")];
        assert_eq!(shown(&both), (vec!["x (2)".into(), "x".into()], true));
        let directories = [("a.b/", "a.b"), ("/o/a.b/", "a.b")];
        assert_eq!(
            shown(&directories),
            (vec!["a.b".into(), "a.b (2)".into()], true)
        );
        let apart = [("y.txt", "y.txt"), ("/o/y.txt", "z.txt")];
        assert_eq!(shown(&apart), (vec!["y.txt".into(), "z.txt".into()], false));
    }

    #[test]
    fn a_number_that_another_has_is_skipped() {
        let members = [
            ("/o/x.txt", "x.txt"),
            ("x%20(2).txt", "x (2).txt"),
            ("x.txt", "x.txt"),
        ];
        let expected = ["x (3).txt", "x (2).txt", "x.txt"].map(String::from);
        assert_eq!(shown(&members), (expected.to_vec(), true));
    }

    #[test]
    fn they_are_shown_under_the_same_names_in_any_order() {
        let mut members = [("/a/n", "n"), ("/b/n", "n"), ("/c/n", "n"), ("n", "n")];
        let (first, _) = shown(&members);
        members.reverse();
        let (mut second, _) = shown(&members);
        second.reverse();
        assert_eq!(first, second);
        assert_eq!(first, ["n (2)", "n (3)", "n (4)", "n"]);
    }

    #[test]
    fn a_number_goes_before_the_extension_of_a_file() {
        assert_eq!(numbered("x.tar.gz", 2, false), "x.tar (2).gz");
        assert_eq!(numbered(".bashrc", 2, false), ".bashrc (2)");
        assert_eq!(numbered("v1.2", 3, true), "v1.2 (3)");
        assert_eq!(numbered("README", 2, false), "README (2)");
    }
}
