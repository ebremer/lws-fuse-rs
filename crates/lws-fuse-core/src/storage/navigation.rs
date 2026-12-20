//! Finding the resource at a path, through the listings of the containers above it.

use std::collections::{BTreeMap, HashMap, HashSet};
use std::future::Future;
use std::num::NonZeroUsize;
use std::pin::Pin;
use std::sync::{Arc, Mutex, MutexGuard};
use std::time::{Duration, Instant};

use lru::LruCache;
use lws_client::Url;
use tokio::sync::Mutex as AsyncMutex;

use super::{Linked, Member, Storage, listing};
use crate::path::conventional_url;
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
    /// There are others that have the same name as one of these, and so cannot be shown.
    hides_some: bool,
    /// What may have been linked to the directory itself.
    linked: Option<Linked>,
    /// Where the access rules of the directory itself are, if it has any of its own.
    rules: Option<Url>,
}

impl Listing {
    /// What may have been linked to the directory itself.
    pub fn linked(&self) -> Option<&Linked> {
        self.linked.as_ref()
    }

    /// Where the access rules of the directory itself are, if it has any of its own.
    pub fn rules(&self) -> Option<&Url> {
        self.rules.as_ref()
    }

    /// The member with this name.
    pub fn get(&self, name: &str) -> Option<&Member> {
        self.members.get(name)
    }

    /// The members, in the order of their names.
    pub fn members(&self) -> impl Iterator<Item = &Member> {
        self.members.values()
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
}

impl Default for Tree {
    fn default() -> Self {
        Self {
            nodes: Mutex::new(LruCache::new(MAX_NODES)),
            listings: Mutex::default(),
        }
    }
}

impl Tree {
    fn nodes(&self) -> MutexGuard<'_, LruCache<StoragePath, Node>> {
        self.nodes.lock().unwrap_or_else(|e| e.into_inner())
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
        let parent = path.split().map(|(parent, _)| parent);
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        listings.retain(|p, _| !path.contains(p) && Some(p) != parent.as_ref());
    }

    /// Forgets the listing that `path` is in, after a change to its attributes.
    pub(super) fn forget_listing_of(&self, path: &StoragePath) {
        if let Some((parent, _)) = path.split() {
            let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
            listings.remove(&parent);
        }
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
            is_known.then(|| members.insert(member.name.clone(), member))
        });
        self.nodes().put(path.clone(), node);
    }

    /// Notes that this program has deleted what was at `path`.
    pub(super) fn remove(&self, path: &StoragePath) {
        self.forget_below(path);
        self.change_listing_of(path, |members| {
            let name = path.split()?.1;
            Some(members.remove(name))
        });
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
        let Some((directory, _)) = path.split() else {
            return;
        };
        let mut listings = self.listings.lock().unwrap_or_else(|e| e.into_inner());
        let Some(slot) = listings.get(&directory).cloned() else {
            return;
        };
        let changed = slot.try_lock().ok().and_then(|mut latest| {
            let listing = latest.as_mut()?.result.as_mut().ok()?;
            let listing = Arc::make_mut(listing);
            change(&mut listing.members).filter(|_| !listing.hides_some)
        });
        if changed.is_none() {
            listings.remove(&directory);
        }
    }

    /// Notes that this program has replaced the content of the file at `path`.
    pub(super) fn replaced(&self, path: &StoragePath) {
        self.change_listing_of(path, |members| {
            members.get_mut(path.split()?.1)?.size = None; // so that the server is asked
            Some(())
        });
    }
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
        let container = self.container_url(path).await?;
        let mut listing = Listing::default();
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
                listing.linked = Linked::from_headers(&page);
                listing.rules = self.rules_link(&page);
            }
            read.insert(url);
            for member in listing::parse(&page, &body)? {
                if member.url != container && self.is_ours(&member.url) {
                    self.add_member(path, member, &mut listing);
                }
            }
            next = page.link("next").map(|link| link.href.clone());
            if let Some(url) = next.as_ref().filter(|url| !self.is_ours(url)) {
                let message = format!(
                    "the listing of {path} continues at {url}, outside the storage's origin; \
                     not following it"
                );
                return Err(Error::new(ErrorKind::Io, message));
            }
        }
        Ok(listing)
    }

    /// Adds a member, unless another one has its name already.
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
            Err(e) if e.kind() == ErrorKind::Forbidden => self.probe(path, name).await,
            Err(e) => Err(e),
        }
    }

    /// Looks for `path` where a server whose URLs mirror the hierarchy would keep it.
    async fn probe(&self, path: &StoragePath, name: &str) -> Result<Option<Member>> {
        for container in [false, true] {
            let guess = conventional_url(&self.root, path, container);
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
    pub(super) async fn url_of(&self, path: &StoragePath) -> Result<Option<Url>> {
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
