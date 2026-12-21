//! An LWS storage, addressed by paths.
//!
//! The server assigns the URLs, which need not mirror the hierarchy. So a path is resolved the way
//! the protocol describes: from the storage's root, through each container's listing, to the member
//! with that name.

mod creating;
pub(crate) mod delta;
mod descriptions;
mod discovery;
mod links;
mod listing;
mod moving;
mod names;
mod navigation;
mod patching;
mod read;
mod request;
mod rules;
mod write;

use std::collections::HashMap;
use std::sync::atomic::AtomicBool;
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime};

use lws_client::auth::{Authenticator, same_origin};
use lws_client::model::ResourceMetadata;
use lws_client::{Client, Error as RequestError, Url};
use tokio::sync::OnceCell;

use crate::{Error, ErrorKind, Result};

pub use descriptions::Described;
pub(crate) use descriptions::Refused;
pub use links::Linked;
pub(crate) use links::{UserLink, to_linkset};
pub use listing::Member;
pub use navigation::Listing;
pub(crate) use read::Validator;
pub use read::{Download, RangeRead, Version};
pub(crate) use rules::{OwnRules, Rules};
pub(crate) use write::New;
pub use write::{Expected, Stored};

/// `lws-client` always limits the time of a whole request, body included, which would cut off large
/// transfers. So its limit is put out of the way, and `request` sets one on each answer and each
/// piece of a body instead.
const NO_LIMIT: Duration = Duration::from_secs(365 * 24 * 60 * 60);

/// What this program calls itself when it talks to a server.
const NAME: &str = concat!("lws-fuse/", env!("CARGO_PKG_VERSION"));

/// How a storage is accessed.
#[derive(Debug, Clone)]
pub struct Options {
    /// How long the server may take to begin its answer, and to send each further piece of it or
    /// receive one of a file.
    pub timeout: Duration,
    /// How often a request is sent before its failure is reported, at least once.
    pub attempts: u32,
    /// How long to wait before the second attempt; twice that before the third, and so on.
    pub backoff: Duration,
    /// The longest wait before another attempt. A server that asks for more is not asked again.
    pub max_wait: Duration,
    /// How long a listing answers lookups before it is read again.
    pub listing_ttl: Duration,
}

impl Default for Options {
    fn default() -> Self {
        Self {
            timeout: Duration::from_secs(60),
            attempts: 3,
            backoff: Duration::from_millis(500),
            max_wait: Duration::from_secs(10),
            listing_ttl: Duration::from_secs(2),
        }
    }
}

/// What is known about a file or directory.
#[derive(Debug, Clone, PartialEq)]
pub struct Attributes {
    /// A container, rather than a data resource.
    pub directory: bool,
    /// The size in bytes; 0 for a directory, or if the server would not say.
    pub size: u64,
    /// When it was last modified, if the server said.
    pub modified: Option<SystemTime>,
    /// The media type of a file, if the server said.
    pub media_type: Option<String>,
}

impl Attributes {
    fn directory(modified: Option<SystemTime>) -> Self {
        Self {
            directory: true,
            size: 0,
            modified,
            media_type: None,
        }
    }
}

/// What belongs to a file or directory on the server, but is not in it. A copy does not have it.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct Beside {
    /// What may have been linked to it.
    pub linked: Option<Linked>,
    /// Where its description is.
    pub described: Option<Described>,
    /// Where its access rules are, if it has any of its own.
    pub rules: Option<Url>,
}

/// A mounted storage, or a container in one.
pub struct Storage {
    client: Client,
    /// For the requests that `client` cannot make. It follows no redirect, and knows no credentials.
    plain: reqwest::Client,
    /// Adds credentials to the requests. `client` has it, too.
    authenticator: Option<Arc<dyn Authenticator>>,
    /// It was reported that the server wants some, if they carry none.
    reported: AtomicBool,
    /// The server wants to be told which version a change replaces.
    asks_for_versions: AtomicBool,
    /// The server sees to the descriptions of what is created.
    has_descriptions: AtomicBool,
    /// The server has said where the access rules of something are.
    shows_rules: AtomicBool,
    /// The server may create with `PUT`.
    chances: creating::Chances,
    /// The root of the mount, exactly as the server or the user named it.
    root: Url,
    options: Options,
    tree: navigation::Tree,
    /// The names that the server did not take.
    names: names::Names,
    /// What the storage can do, once that was needed and the server has said.
    abilities: OnceCell<discovery::Abilities>,
    /// The server has refused a patch, as it would any other.
    refuses_patches: AtomicBool,
    /// Whether it takes patches for files of a media type, as far as it was asked.
    patched_types: Mutex<HashMap<String, bool>>,
}

impl Storage {
    /// Opens the storage at `url`: the root container it names, if it is a storage description, or
    /// else the container at `url` itself.
    ///
    /// # Errors
    /// If nothing is there, if the user cannot be signed in, or if the description names no usable root.
    /// After another failure, the server being unreachable for one, the container at `url` is assumed,
    /// with a warning.
    pub async fn open(
        url: Url,
        authenticator: Option<Arc<dyn Authenticator>>,
        options: Options,
    ) -> Result<Self> {
        let mut storage = Self::at(url, authenticator, options)?;
        match storage.find_root().await {
            Ok(root) => storage.root = root,
            Err(e) if matches!(e.kind(), ErrorKind::NotFound | ErrorKind::Invalid) => {
                return Err(e);
            }
            // Nothing could be done with the storage, and the user is still there to see why.
            Err(e) if matches!(e.request(), Some(RequestError::Authentication { .. })) => {
                return Err(e);
            }
            Err(e) => tracing::warn!(
                "Could not check whether {} is a storage description ({e}); taking it for a container",
                storage.root
            ),
        }
        Ok(storage)
    }

    /// The storage whose root container is `root`, without asking the server.
    pub fn at(
        mut root: Url,
        authenticator: Option<Arc<dyn Authenticator>>,
        options: Options,
    ) -> Result<Self> {
        if !matches!(root.scheme(), "http" | "https") {
            let message = format!("{root} is not an http or https URL");
            return Err(Error::new(ErrorKind::Invalid, message));
        }
        if has_credentials(&root) {
            let message = "a storage's URL cannot hold a user name or password";
            return Err(Error::new(ErrorKind::Invalid, message));
        }
        root.set_fragment(None);
        let mut client = Client::builder().user_agent(NAME).timeout(NO_LIMIT);
        if let Some(authenticator) = &authenticator {
            client = client.authenticator_arc(authenticator.clone());
        }
        let plain = reqwest::Client::builder().user_agent(NAME);
        let plain = plain.redirect(reqwest::redirect::Policy::none()).build();
        Ok(Self {
            client: client.build()?,
            plain: plain.map_err(lws_client::Error::from)?,
            authenticator,
            reported: AtomicBool::new(false),
            asks_for_versions: AtomicBool::new(false),
            has_descriptions: AtomicBool::new(false),
            shows_rules: AtomicBool::new(false),
            chances: creating::Chances::default(),
            root,
            options,
            tree: navigation::Tree::default(),
            names: names::Names::default(),
            abilities: OnceCell::new(),
            refuses_patches: AtomicBool::new(false),
            patched_types: Mutex::default(),
        })
    }

    /// The URL of the root container.
    pub fn root(&self) -> &Url {
        &self.root
    }

    /// What the headers of a resource say about what belongs to it.
    fn beside(&self, found: &ResourceMetadata) -> Beside {
        Beside {
            linked: Linked::from_headers(found),
            described: Described::from_headers(found),
            rules: self.rules_link(found),
        }
    }

    /// Whether `url` is on the storage's origin. Nothing else is listed or followed, so that a
    /// listing cannot lead the client, and its credentials, to another server.
    fn is_ours(&self, url: &Url) -> bool {
        same_origin(url, &self.root) && !has_credentials(url)
    }
}

/// Whether `url` names a user, whose password would be sent as a credential.
fn has_credentials(url: &Url) -> bool {
    !url.username().is_empty() || url.password().is_some()
}
