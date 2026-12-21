//! Renaming and moving.
//!
//! LWS can move a resource to another container, if the server allows that, but has no way to give it
//! another name. So for another name a file is copied, and the original deleted once the copy is there;
//! a directory likewise, with everything in it. Whatever fails on the way, the content is at one of the
//! two places at least.
//!
//! The copy is also given the links that clients have made to the original, and the description that they have
//! written. What of that the server does not take ends up in the recovery directory.
//!
//! Access rules that the original has of its own are given to the copy before anything is in it, if they are those
//! of Web Access Control. Otherwise it is not renamed, unless the user wants that.
//!
//! That takes time, and for some systems too much: see [`Vfs::rename_within`].

use std::collections::HashMap;
use std::io::Write;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, MutexGuard};
use std::time::{Duration, SystemTime};

use futures_util::{StreamExt, stream};
use lws_client::Url;
use tokio::sync::{MutexGuard as AsyncGuard, oneshot};
use tokio::task::JoinError;
use tokio::time::timeout;
use tracing::{debug, error, info, warn};

use super::files::{local, not_found};
use super::journal::LocalFile;
use super::open_file::OpenFile;
use super::partial::LocalCopy;
use super::renames::Rename;
use super::{Vfs, media_type, recovery};
use crate::storage::{
    Beside, Described, Expected, Linked, New, OwnRules, Refused, Rules, Stored, Version, to_linkset,
};
use crate::{Error, ErrorKind, Result, StoragePath};

/// A directory with more in it than this is not copied here. A program that is told so can do it itself,
/// as if to another drive, and show how far it is.
const MOST_ENTRIES: usize = 1000;
/// How many files to copy, or to delete, at once.
const AT_ONCE: usize = 8;
/// The longest wait before another attempt at something that has failed for now.
const LAST_RETRY_DELAY: Duration = Duration::from_secs(5 * 60);

/// A file to copy, as it was when it was read.
struct Original {
    copy: LocalCopy,
    media_type: Option<String>,
    /// The `ETag` that it had on the server.
    version: Option<String>,
    /// When it was last modified on the server, if that is known.
    modified: Option<SystemTime>,
    /// If this is the local copy of an open file: how many changes had been made to it by then.
    changes: Option<u64>,
    /// What belongs to it.
    beside: Beside,
}

/// A file of which there is a copy now.
struct Copied {
    from: StoragePath,
    version: Option<String>,
    modified: Option<SystemTime>,
    changes: Option<u64>,
    /// What belongs to the original.
    beside: Beside,
    /// Where the copy is.
    stored: Stored,
    media_type: String,
}

/// Something in a directory that is renamed, or that a rename has created.
struct Item {
    path: StoragePath,
    directory: bool,
}

/// What the server lists in a directory, and in those below it.
#[derive(Default)]
struct Inside {
    /// Each directory comes before what is in it.
    items: Vec<Item>,
    /// What belongs to each directory, with the uppermost one.
    beside: Vec<(StoragePath, Beside)>,
    /// There is more than that, and too much to be copied here.
    has_more: bool,
}

/// Where each directory is after it was copied, or each file, too.
type Places = HashMap<StoragePath, StoragePath>;

/// The access rules that things have of their own, which their copies are to have, by the paths of the originals.
type Kept = HashMap<StoragePath, OwnRules>;

impl Vfs {
    /// Gives the file or directory at `from` the path `to`. The path that it has then is returned, which
    /// can be another: the server chooses the name of what is copied. Those who have the file open, or
    /// one in the directory, go on with it there.
    ///
    /// If `replace` is set, a file takes the place of the one at `to`, and a directory that of an empty
    /// one.
    ///
    /// # Errors
    /// - [`ErrorKind::Exists`] if there is something at `to` that is not to be replaced;
    /// - [`ErrorKind::IsDirectory`], [`ErrorKind::NotDirectory`] and [`ErrorKind::NotEmpty`] if it
    ///   cannot be;
    /// - [`ErrorKind::Invalid`] if `to` is in the directory `from`;
    /// - [`ErrorKind::Forbidden`] if access rules [would be lost](super::Options::lose_rules);
    /// - [`ErrorKind::CrossesDevices`] if the directory would have to be copied, but has too much in it.
    pub async fn rename(
        &self,
        from: &StoragePath,
        to: &StoragePath,
        replace: bool,
    ) -> Result<StoragePath> {
        let rename = self.renames.begin(from, to).await;
        self.rename_in_turn(&rename, replace).await
    }

    /// The same, but the result is `to` if it takes longer than `patience`. Then it goes on, and the
    /// filesystem looks as if it were done: what is shown at `to` is the original as long as that is being
    /// copied. For a system that does nothing else on the drive until it has an answer.
    ///
    /// What fails after that is only logged, and shows as the old name that is there again. If it fails for
    /// now, as without a connection, it is tried again.
    pub async fn rename_within(
        &self,
        patience: Duration,
        from: &StoragePath,
        to: &StoragePath,
        replace: bool,
    ) -> Result<StoragePath> {
        let Some(vfs) = self.me.upgrade() else {
            return self.rename(from, to, replace).await;
        };
        let (begun, beginning) = oneshot::channel();
        let (source, target) = (from.clone(), to.clone());
        let mut renaming = tokio::spawn(async move {
            let rename = vfs.renames.begin(&source, &target).await;
            let _ = begun.send(Arc::clone(&rename));
            let renamed = vfs.rename_in_turn(&rename, replace).await;
            let is_shown = rename.is_shown();
            drop(rename);
            match &renamed {
                Err(e) if is_shown => error!(
                    "{source} could not be renamed to {target} after all, so it has its old name again: {e}"
                ),
                Ok(now) if is_shown => info!("{source} is {now} now on the server, too"),
                _ => {}
            }
            renamed
        });
        let broken = |e: JoinError| Error::new(ErrorKind::Io, format!("cannot rename {from}: {e}"));
        if let Ok(rename) = beginning.await {
            if let Ok(renamed) = timeout(patience, &mut renaming).await {
                return renamed.map_err(broken)?;
            }
            if rename.show() {
                info!(
                    "{from} is being copied to be renamed to {to}, which goes on in the background"
                );
                return Ok(to.clone());
            }
        }
        renaming.await.map_err(broken)?
    }

    async fn rename_in_turn(&self, rename: &Rename, replace: bool) -> Result<StoragePath> {
        let (from, to) = (&rename.from, &rename.to);
        let renamed = self.rename_now(rename, replace).await;
        self.forget(from);
        self.forget(to);
        if let Ok(now) = &renamed {
            self.backups.replaced(now, self.options.save_time);
            self.tidy_up(now);
            if now != to {
                self.forget(now);
                warn!("The server has given {from} the name {now}, and not {to}");
            }
        }
        renamed
    }

    async fn rename_now(&self, rename: &Rename, replace: bool) -> Result<StoragePath> {
        let (from, to) = (&rename.from, &rename.to);
        self.refused().remove(from);
        self.backups.forget(from);
        let directory = self.look_at(from).await?.directory;
        if from == to {
            return Ok(to.clone());
        }
        let refuse = |kind, why: &str| Err(Error::new(kind, format!("{from} to {to}: {why}")));
        if directory && from.contains(to) {
            return refuse(
                ErrorKind::Invalid,
                "a directory cannot be moved into itself",
            );
        }
        let target = self.find(to).await?;
        match &target {
            None => {}
            Some(_) if !replace => return refuse(ErrorKind::Exists, "there is something already"),
            Some(target) => match (directory, target.directory) {
                (false, false) => {}
                (true, true) => self.check_empty_now(to).await?,
                (false, true) => return refuse(ErrorKind::IsDirectory, "that is a directory"),
                (true, false) => return refuse(ErrorKind::NotDirectory, "that is a file"),
            },
        }
        if directory {
            self.rename_directory(rename, target.is_some()).await
        } else {
            self.rename_file(rename, target.is_some()).await
        }
    }

    /// Takes a step of a rename, again and again if it fails for now, once nobody waits for the rename any
    /// more. The step is told whether an earlier attempt may have succeeded.
    async fn persist<T, S, A>(&self, rename: &Rename, mut step: S) -> Result<T>
    where
        S: FnMut(bool) -> A,
        A: Future<Output = Result<T>>,
    {
        let mut delay = self.options.retry_delay.min(LAST_RETRY_DELAY);
        let mut uncertain = false;
        loop {
            let failure = match step(uncertain).await {
                Err(e) if matches!(e.kind(), ErrorKind::Io | ErrorKind::Busy) => e,
                result => return result,
            };
            let mut ending = self.ending.subscribe();
            if !rename.is_shown() || *ending.borrow() {
                return Err(failure);
            }
            let (from, to) = (&rename.from, &rename.to);
            warn!("{from} cannot be renamed to {to} yet; trying again in {delay:?}: {failure}");
            let _ = timeout(delay, ending.wait_for(|ending| *ending)).await;
            delay = (delay * 2).min(LAST_RETRY_DELAY);
            uncertain = true;
        }
    }

    async fn rename_file(&self, rename: &Rename, replace: bool) -> Result<StoragePath> {
        let (from, to) = (&rename.from, &rename.to);
        let (source, target) = {
            let files = self.files();
            (files.get(from).cloned(), files.get(to).cloned())
        };
        // Or an upload under way would bring the file back, or overwrite the one that replaces it.
        let _source = uploads_paused(source.as_ref()).await;
        let _target = uploads_paused(target.as_ref()).await;

        let mut from = from.clone();
        if let Some(open) = source.as_ref().filter(|open| !open.state().is_gone()) {
            if self.persist(rename, |_| self.is_only_here(open)).await? {
                // There is nothing to copy. The first upload goes to the new path.
                self.check_parent(to).await?;
                from = open.state().path.clone();
                let mut files = self.files();
                files.follow(&from, to, |state| state.expected = expected_at(replace));
                return Ok(to.clone());
            }
            self.persist(rename, |_| self.store_changes(open)).await?;
            from = open.state().path.clone();
            if from == *to {
                return Ok(from); // the server has just chosen that name for it
            }
            rename.is_from(&from);
        }
        if !replace {
            if self.take_servers_name(&from, to).await? {
                return Ok(to.clone());
            }
            if let Some(now) = self.relocate(&from, false, to).await? {
                self.may_be_backup(&now, &from);
                return Ok(now);
            }
        }
        self.copy_and_delete(rename, &from, replace).await
    }

    async fn copy_and_delete(
        &self,
        rename: &Rename,
        from: &StoragePath,
        replace: bool,
    ) -> Result<StoragePath> {
        let to = &rename.to;
        // Before a large file is transferred for nothing.
        let checked = self.storage.shows_rules();
        let mut kept = Kept::new();
        if checked {
            let file = (from.clone(), None);
            kept = Box::pin(self.rules_to_copy(rename, vec![file])).await?;
        }
        let original = self.persist(rename, |_| self.original(from));
        let original = original.await?.ok_or_else(|| not_found(from))?;
        if !checked {
            kept = Box::pin(self.rules_of_original(rename, from, &original)).await?;
        }
        let replaced = if replace {
            let replaced = self.persist(rename, |_| self.storage.stat(to));
            replaced.await?.and_then(|found| found.media_type)
        } else {
            None
        };
        let media_type = media_type_after(from, to, original.media_type.as_deref(), replaced);
        let expected = expected_at(replace);
        let rules = kept.get(from);
        let stored = self.put_copy(
            rename,
            from,
            to,
            &original,
            &media_type,
            Some(&expected),
            rules,
        );
        let stored = stored.await?;
        self.files().let_go(to);
        let now = stored.path.clone();
        let copied = original.copied(from, stored, media_type);
        let beside = self.copy_beside_file(rename, replace, &copied).await;
        let has_beside = *beside.as_ref().unwrap_or(&false);
        if let Err(e) = beside {
            if replace {
                warn!(
                    "{from} has been copied to {now}, but stays, as its links and its description have \
                     not been: {e}"
                );
            } else {
                self.delete_again(from, &[Item::file(&now)], &e).await;
            }
            return Err(e);
        }
        rename.is_deleting(true);
        if let Err(e) = self.delete_original(rename, &copied).await {
            // What was at `to` before cannot be brought back, though.
            if !replace && self.is_kept(from, &e).await {
                self.delete_again(from, &[Item::file(&now)], &e).await;
            } else {
                left_behind(from, &now, &e);
            }
            return Err(e);
        }
        self.go_on_with_copy(rename, &now, &[copied], &Places::new());
        if has_beside {
            self.may_be_backup(&now, from);
        }
        Ok(now)
    }

    /// Uploads a copy of the `original`, which is at `from`, to `to`, where the server has to have what is `expected`.
    /// Without that it is in a directory that was created for the purpose, where nothing can have its name.
    ///
    /// If the copy is to have access `rules`, it is created empty first, and is only given the content once it has
    /// them. Otherwise others could read it in the meantime, who may not read the original.
    #[allow(clippy::too_many_arguments)]
    async fn put_copy(
        &self,
        rename: &Rename,
        from: &StoragePath,
        to: &StoragePath,
        original: &Original,
        media_type: &str,
        expected: Option<&Expected>,
        rules: Option<&OwnRules>,
    ) -> Result<Stored> {
        match rules {
            None => {
                self.upload_copy(rename, to, &original.copy, media_type, expected)
                    .await
            }
            // Boxed, or each rename would take that much more of the stack.
            Some(rules) => {
                let copy =
                    self.put_copy_with(rename, from, to, original, media_type, expected, rules);
                Box::pin(copy).await
            }
        }
    }

    /// The same, for a copy that is to have access `rules`.
    #[allow(clippy::too_many_arguments)]
    async fn put_copy_with(
        &self,
        rename: &Rename,
        from: &StoragePath,
        to: &StoragePath,
        original: &Original,
        media_type: &str,
        expected: Option<&Expected>,
        rules: &OwnRules,
    ) -> Result<Stored> {
        let is_there = match expected {
            Some(expected) if *expected != Expected::Nothing => self
                .persist(rename, |_| self.storage.stat(to))
                .await?
                .is_some(),
            _ => false,
        };
        let (place, version) = if is_there {
            (to.clone(), expected.cloned().unwrap_or(Expected::Anything))
        } else {
            let empty = LocalFile::new(&self.spool).map_err(|e| local(to, &e))?;
            let empty = LocalCopy::whole(empty, 0);
            let stored = self
                .upload_copy(rename, to, &empty, media_type, expected)
                .await?;
            let version = Expected::of(stored.etag.as_deref(), stored.modified);
            (stored.path, version)
        };
        if let Err(e) = self.give_rules(rename, from, &place, rules).await {
            if !is_there {
                let deleted = self.storage.delete(&place, false).await;
                deleted.unwrap_or_else(|e| warn!("{place} is left over from a rename: {e}"));
            }
            return Err(e);
        }
        let (source, place_now, version) = (original.copy.file.path(), &place, &version);
        let stored = self.persist(rename, |uncertain| async move {
            let stored = self
                .storage
                .upload(place_now, source, media_type, version)
                .await;
            match stored {
                Err(e) if uncertain && e.kind() == ErrorKind::Changed => {
                    self.unless_stored(place_now, &original.copy, e).await
                }
                stored => stored,
            }
        });
        let stored = stored.await;
        if stored.is_err() && !is_there {
            // Rather than an empty file in its place.
            let deleted = self.storage.delete(&place, false).await;
            deleted.unwrap_or_else(|e| warn!("{place} is left over from a rename: {e}"));
        }
        stored
    }

    /// Gives the copy at `place` of what is at `from` the access `rules` of that. If that cannot be done, they are lost
    /// if the user wants that, or else nothing is renamed.
    async fn give_rules(
        &self,
        rename: &Rename,
        from: &StoragePath,
        place: &StoragePath,
        rules: &OwnRules,
    ) -> Result<()> {
        let given = self.persist(rename, |_| self.storage.give_rules(place, rules));
        let e = match given.await {
            Err(e) if !matches!(e.kind(), ErrorKind::Io | ErrorKind::Busy) => e,
            given => return given,
        };
        if self.options.lose_rules {
            warn!(
                "{from} has access rules of its own, which cannot be given to {place}, and are lost: {e}"
            );
            return Ok(());
        }
        let (whole, to) = (&rename.from, &rename.to);
        let message = format!(
            "{from} has access rules of its own, which cannot be given to its copy ({e}), so {whole} is not \
             renamed to {to} (see --lose-access-rules)"
        );
        self.refused().insert(whole.clone(), to.clone());
        if !rename.is_shown() {
            warn!("{message}"); // the program is only told that it is not allowed to
        }
        Err(Error::new(ErrorKind::Forbidden, message))
    }

    /// Uploads `copy` to `to`, as [`put_copy`](Self::put_copy) does without access rules.
    async fn upload_copy(
        &self,
        rename: &Rename,
        to: &StoragePath,
        copy: &LocalCopy,
        media_type: &str,
        expected: Option<&Expected>,
    ) -> Result<Stored> {
        self.persist(rename, |uncertain| async move {
            let source = copy.file.path();
            let stored = match expected {
                None if !uncertain => {
                    let new = New::File { source, media_type };
                    self.storage.create(to, new).await
                }
                _ => {
                    let expected = expected.unwrap_or(&Expected::Nothing);
                    self.storage.upload(to, source, media_type, expected).await
                }
            };
            match stored {
                Err(e) if uncertain && e.kind() == ErrorKind::Exists => {
                    self.unless_stored(to, copy, e).await
                }
                stored => stored,
            }
        })
        .await
    }

    /// Goes on with the copy instead of the original, of which the first piece has been deleted. Those who have
    /// something of it open do so, too, and everything is at `now`.
    fn go_on_with_copy(
        &self,
        rename: &Rename,
        now: &StoragePath,
        copied: &[Copied],
        places: &Places,
    ) {
        let mut files = self.files();
        for copy in copied {
            let etag = copy.stored.etag.as_deref();
            files.follow(&copy.from, &copy.stored.path, |state| {
                match copy.changes {
                    Some(changes) => state.is_uploaded(changes, etag, copy.stored.modified),
                    None => state.is_now(copy.version.as_deref(), etag),
                }
                state.media_type = Some(copy.media_type.clone());
            });
        }
        // What is left are the files that are only here yet.
        for (path, _) in files.at(&rename.from) {
            let place = path.split().and_then(|(directory, name)| {
                let place = places.get(&directory)?;
                place.child(name).ok()
            });
            if let Some(place) = place {
                files.follow(&path, &place, |_| {});
            }
        }
        rename.is_at(now);
        drop(files);
        self.forget(&rename.from);
        self.forget(now);
    }

    /// Moves a directory, or copies it. What is in it is copied first, all of it, and only then deleted.
    async fn rename_directory(&self, rename: &Rename, replace: bool) -> Result<StoragePath> {
        let (from, to) = (&rename.from, &rename.to);
        let open = self.files().at(from);
        let open: Vec<_> = open.into_iter().map(|(_, open)| open).collect();
        let mut paused = Vec::new();
        for open in &open {
            paused.push(uploads_paused(Some(open)).await);
        }
        for open in &open {
            let gone = open.state().is_gone();
            if !gone && !self.persist(rename, |_| self.is_only_here(open)).await? {
                self.persist(rename, |_| self.store_changes(open)).await?;
            }
        }
        if !replace {
            if self.take_servers_name(from, to).await? {
                return Ok(to.clone());
            }
            if let Some(now) = self.relocate(from, true, to).await? {
                return Ok(now);
            }
        }

        let inside = self.persist(rename, |_| self.everything_in(from));
        let Inside {
            items: inside,
            beside,
            has_more,
        } = inside.await?;
        let checked = self.storage.shows_rules();
        let mut kept = Kept::new();
        if checked {
            let directories = beside.iter().filter_map(|(path, beside)| {
                let link = beside.rules.clone()?;
                Some((path.clone(), Some(link)))
            });
            let files = inside.iter().filter(|item| !item.directory);
            let files = files.map(|item| (item.path.clone(), None));
            let all = directories.chain(files).collect();
            kept = Box::pin(self.rules_to_copy(rename, all)).await?;
        }
        if has_more {
            info!("{from} has too much in it to be copied here; the program has to do that");
            let message = format!("{from} has more than {MOST_ENTRIES} entries");
            return Err(Error::new(ErrorKind::CrossesDevices, message));
        }
        let mut created = Vec::new();
        let copied = async {
            let copied = self.copy_tree(rename, replace, &kept, checked, &inside, &mut created);
            let (copied, places) = copied.await?;
            self.copy_beside_tree(rename, replace, beside, &copied, &places)
                .await?;
            Ok((copied, places))
        };
        let (copied, places) = match copied.await {
            Ok(copied) => copied,
            Err(e) => {
                self.delete_again(from, &created, &e).await;
                return Err(e);
            }
        };
        let now = place_of(&places, from, to);
        let directories = inside.iter().filter(|item| item.directory);
        let directories: Vec<_> = directories.map(|item| &item.path).collect();
        self.delete_tree(rename, &now, directories, &copied, &created, &places)
            .await?;
        Ok(now)
    }

    /// Creates a directory for a rename. If it is in one that was created for that, nothing can have its name.
    async fn put_directory(
        &self,
        rename: &Rename,
        path: &StoragePath,
        inside: bool,
    ) -> Result<StoragePath> {
        self.persist(rename, |uncertain| async move {
            let created = if inside && !uncertain {
                let created = self.storage.create(path, New::Directory).await;
                created.map(|stored| stored.path)
            } else {
                self.storage.create_directory(path).await
            };
            match created {
                // By the attempt before, as nobody else knows of it.
                Err(e) if uncertain && e.kind() == ErrorKind::Exists => Ok(path.clone()),
                created => created,
            }
        })
        .await
    }

    /// Finds what of this has access rules of its own, and reads them, so that the copies can be given them. If some
    /// cannot be, as they are not those of Web Access Control, nothing is renamed, unless the user wants that all the
    /// same. Where the rules are is found out if that is not known yet.
    async fn rules_to_copy(
        &self,
        rename: &Rename,
        all: Vec<(StoragePath, Option<Url>)>,
    ) -> Result<Kept> {
        let (from, to) = (&rename.from, &rename.to);
        let looks = all.into_iter().map(|(path, link)| async move {
            let link = match link {
                Some(link) => Some(link),
                None => {
                    self.persist(rename, |_| self.storage.rules_of(&path))
                        .await?
                }
            };
            let Some(link) = link else {
                return Ok((path, Rules::Inherited, None));
            };
            let rules = self.persist(rename, |_| self.storage.rules_at(&link));
            let rules = rules.await?;
            if rules != Rules::Own {
                return Ok((path, rules, None));
            }
            let read = self.persist(rename, |_| self.read_rules(&path, &link));
            match read.await {
                Ok(Some(own)) => Ok((path, Rules::Own, Some(Ok(own)))),
                Ok(None) => Ok((path, Rules::Inherited, None)), // they are gone
                Err(e) if matches!(e.kind(), ErrorKind::Io | ErrorKind::Busy) => Err(e),
                Err(e) => Ok((path, Rules::Own, Some(Err(e)))),
            }
        });
        let found: Result<Vec<_>> = several(looks.collect()).await.into_iter().collect();
        let mut found = found?;
        found.sort_by(|(a, ..), (b, ..)| a.as_str().cmp(b.as_str()));
        let mut kept = Kept::new();
        let mut lost = Vec::new();
        for (path, _, read) in &mut found {
            match read.take() {
                Some(Ok(own)) => {
                    kept.insert(path.clone(), own);
                }
                Some(Err(e)) => lost.push((path.clone(), e)),
                None => {}
            }
        }
        if let Some((first, why)) = lost.first() {
            let have = match lost.len() {
                1 => format!("{first} has access rules of its own"),
                n => format!(
                    "{first} and {} more in {from} have access rules of their own",
                    n - 1
                ),
            };
            if !self.options.lose_rules {
                let message = format!(
                    "{have}, which would be lost if {from} were renamed to {to} (see --lose-access-rules), as \
                     they cannot be copied: {why}"
                );
                self.refused().insert(from.clone(), to.clone());
                if !rename.is_shown() {
                    warn!("{message}"); // the program is only told that it is not allowed to
                }
                return Err(Error::new(ErrorKind::Forbidden, message));
            }
            warn!(
                "{have}, which are lost, as {from} is renamed to {to}, and cannot be copied: {why}"
            );
        }
        let hidden = found.iter().filter(|(_, rules, _)| *rules == Rules::Hidden);
        if let Some((path, ..)) = hidden.into_iter().next() {
            if !self.rules_hidden.swap(true, Ordering::Relaxed) {
                warn!(
                    "You may not see the access rules of {path}. If it has any of its own, they are lost now that \
                     {from} is renamed to {to}. The same goes for everything else whose rules you may not see"
                );
            }
        }
        Ok(kept)
    }

    /// The access rules at `link`, which what is at `path` has of its own. `None` if there are none any more.
    async fn read_rules(&self, path: &StoragePath, link: &Url) -> Result<Option<OwnRules>> {
        match self.storage.url_of(path).await? {
            Some(resource) => self.storage.own_rules(link, &resource).await,
            None => Ok(None),
        }
    }

    /// What was not renamed for its access rules is not to lose them in another way. Some programs, such as vim,
    /// copy what they are not allowed to rename, and then delete the original. So it cannot be deleted once
    /// there is something at the path that it was to have. The second attempt is up to the user.
    ///
    /// # Errors
    /// [`ErrorKind::Forbidden`] if the file or directory at `path` is to stay for that reason.
    pub async fn check_kept(&self, path: &StoragePath) -> Result<()> {
        self.renames.shown_ended(path).await;
        let concerned = {
            let refused = self.refused();
            let mut refused = refused.iter();
            let concerned = refused.find(|(from, _)| from.contains(path));
            concerned.map(|(from, to)| (from.clone(), to.clone()))
        };
        let Some((from, to)) = concerned else {
            return Ok(());
        };
        if matches!(self.find(&to).await, Ok(None)) {
            return Ok(());
        }
        self.refused().remove(&from);
        let message = format!(
            "{path} is not deleted: it looks as if a program has copied {from} to {to}, where it does not have \
             its access rules. Delete it once more if it is to go all the same"
        );
        warn!("{message}");
        Err(Error::new(ErrorKind::Forbidden, message))
    }

    fn refused(&self) -> MutexGuard<'_, HashMap<StoragePath, StoragePath>> {
        self.refused.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// The same for a file that has been read, of which nobody could know before that it may have some.
    async fn rules_of_original(
        &self,
        rename: &Rename,
        path: &StoragePath,
        original: &Original,
    ) -> Result<Kept> {
        let Some(link) = original.beside.rules.clone() else {
            return Ok(Kept::new());
        };
        self.rules_to_copy(rename, vec![(path.clone(), Some(link))])
            .await
    }

    /// Copies a directory with everything `inside`. What that creates is added to `created`. Each copy that is to have
    /// the access rules that were `kept` has them before anything is in it. If it is not `checked` yet whether the
    /// files have rules of their own, that is done.
    async fn copy_tree(
        &self,
        rename: &Rename,
        replace: bool,
        kept: &Kept,
        checked: bool,
        inside: &[Item],
        created: &mut Vec<Item>,
    ) -> Result<(Vec<Copied>, Places)> {
        let (from, to) = (&rename.from, &rename.to);
        let mut places = Places::new();
        let place = if replace {
            to.clone()
        } else {
            let place = self.put_directory(rename, to, false).await?;
            created.push(Item::directory(&place));
            place
        };
        if let Some(rules) = kept.get(from) {
            Box::pin(self.give_rules(rename, from, &place, rules)).await?;
        }
        places.insert(from.clone(), place);
        // Each comes after the one that it is in.
        let (directories, files): (Vec<_>, Vec<_>) = inside.iter().partition(|i| i.directory);
        for item in directories {
            let place = new_place(&places, &item.path)?;
            let place = self.put_directory(rename, &place, true).await?;
            created.push(Item::directory(&place));
            if let Some(rules) = kept.get(&item.path) {
                Box::pin(self.give_rules(rename, &item.path, &place, rules)).await?;
            }
            places.insert(item.path.clone(), place);
        }

        // After a failure, no other file is begun. Those under way are waited for, to know what was
        // created.
        let failed = AtomicBool::new(false);
        let copies = files.into_iter().map(|item| {
            let (place, failed) = (new_place(&places, &item.path), &failed);
            async move {
                if failed.load(Ordering::Relaxed) {
                    return Ok(None);
                }
                let copied = match place {
                    Ok(place) => {
                        let rules = kept.get(&item.path);
                        let copied = self.copy_into(rename, &item.path, &place, checked, rules);
                        copied.await
                    }
                    Err(e) => Err(e),
                };
                copied.inspect_err(|_| failed.store(true, Ordering::Relaxed))
            }
        });
        let (mut copied, mut result) = (Vec::new(), Ok(()));
        for copy in several(copies.collect()).await {
            match copy {
                Ok(Some(copy)) => {
                    created.push(Item::file(&copy.stored.path));
                    copied.push(copy);
                }
                Ok(None) => {} // it has been deleted since it was listed
                Err(e) => result = result.and(Err(e)),
            }
        }
        result.map(|()| (copied, places))
    }

    /// Copies a file into a directory that was created for the purpose, with the access `rules` that it has of its own.
    /// If it is not `checked` yet whether it has some, that is done.
    async fn copy_into(
        &self,
        rename: &Rename,
        from: &StoragePath,
        to: &StoragePath,
        checked: bool,
        rules: Option<&OwnRules>,
    ) -> Result<Option<Copied>> {
        let original = self.persist(rename, |_| self.original(from));
        let Some(original) = original.await? else {
            return Ok(None);
        };
        let mut found = Kept::new();
        if !checked {
            found = Box::pin(self.rules_of_original(rename, from, &original)).await?;
        }
        let rules = rules.or(found.get(from));
        let media_type = media_type_after(from, to, original.media_type.as_deref(), None);
        let stored = self.put_copy(rename, from, to, &original, &media_type, None, rules);
        let stored = stored.await?;
        Ok(Some(original.copied(from, stored, media_type)))
    }

    /// Gives the file that was renamed to a backup before, and has been written anew, what belongs to the backup.
    /// The `rename` is the way back.
    pub(super) async fn copy_beside_backup(&self, rename: &Rename, beside: Beside) -> Result<()> {
        let copies = Places::from([(rename.from.clone(), rename.to.clone())]);
        let all = vec![(rename.from.clone(), beside)];
        self.copy_beside(rename, true, all, &copies).await?;
        Ok(())
    }

    /// Gives the copy of a file what belongs to the original. Returns whether there was anything.
    async fn copy_beside_file(
        &self,
        rename: &Rename,
        replace: bool,
        copied: &Copied,
    ) -> Result<bool> {
        let copies = Places::from([(copied.from.clone(), copied.stored.path.clone())]);
        let all = vec![(copied.from.clone(), copied.beside.clone())];
        self.copy_beside(rename, replace, all, &copies).await
    }

    /// The same for the copies of directories, and of the files in them, which were `copied`. What belongs to the
    /// directories is `all`.
    async fn copy_beside_tree(
        &self,
        rename: &Rename,
        replace: bool,
        mut all: Vec<(StoragePath, Beside)>,
        copied: &[Copied],
        places: &Places,
    ) -> Result<()> {
        let mut copies = places.clone();
        for copy in copied {
            copies.insert(copy.from.clone(), copy.stored.path.clone());
            all.push((copy.from.clone(), copy.beside.clone()));
        }
        self.copy_beside(rename, replace, all, &copies).await?;
        Ok(())
    }

    async fn copy_beside(
        &self,
        rename: &Rename,
        replace: bool,
        all: Vec<(StoragePath, Beside)>,
        copies: &Places,
    ) -> Result<bool> {
        let (mut linked, mut described) = (Vec::new(), Vec::new());
        for (path, beside) in all {
            linked.extend(beside.linked.map(|l| (path.clone(), l)));
            described.extend(beside.described.map(|d| (path, d)));
        }
        let links = self.copy_links(rename, replace, linked, copies);
        let has_links = links.await?;
        let descriptions = self.copy_descriptions(rename, replace, described, copies);
        Ok(descriptions.await? || has_links)
    }

    /// Gives the links of what is `linked` to its copies. Those that lead to something that was copied, too,
    /// then lead to the copy of that. Returns whether there are any.
    ///
    /// An existing file or directory that is replaced has its own links, and keeps them.
    async fn copy_links(
        &self,
        rename: &Rename,
        replace: bool,
        linked: Vec<(StoragePath, Linked)>,
        copies: &Places,
    ) -> Result<bool> {
        let read = linked.into_iter().map(|(from, linked)| async move {
            let links = self.persist(rename, |_| self.storage.links_of(&linked));
            links.await.map(|links| (from, links))
        });
        let read: Result<Vec<_>> = several(read.collect()).await.into_iter().collect();
        let mut read = read?;
        read.retain(|(_, links)| !links.is_empty());
        if read.is_empty() {
            return Ok(false);
        }
        let urls = self.persist(rename, |_| self.storage.urls_of(copies));
        let urls = &urls.await?;
        let give = read.into_iter().map(|(from, links)| async move {
            let Some(to) = copies.get(&from) else {
                return Ok(());
            };
            let links: Vec<_> = links.into_iter().map(|link| link.after(urls)).collect();
            let is_new = !replace || *to != rename.to;
            let add = |_| self.storage.add_links(to, &links, is_new);
            let refused = self.persist(rename, add).await?;
            if !refused.is_empty() {
                self.save_refused(&from, to, Refused::Links(refused)).await;
            }
            Ok(())
        });
        let given: Result<Vec<()>> = several(give.collect()).await.into_iter().collect();
        given.map(|_| true)
    }

    /// Gives what the descriptions of what is `described` say to those of the copies. What they say about something
    /// that was copied, too, is about the copy then. Returns whether they say anything.
    ///
    /// An existing file or directory that is replaced has its own description, and that stays as well.
    async fn copy_descriptions(
        &self,
        rename: &Rename,
        replace: bool,
        described: Vec<(StoragePath, Described)>,
        copies: &Places,
    ) -> Result<bool> {
        let read = described.into_iter().map(|(from, described)| async move {
            let description = self.persist(rename, |_| self.storage.description_of(&described));
            let description = description.await?;
            Ok(description.map(|description| (from, described, description)))
        });
        let read: Result<Vec<_>> = several(read.collect()).await.into_iter().collect();
        let read: Vec<_> = read?.into_iter().flatten().collect();
        if read.is_empty() {
            return Ok(false);
        }
        let urls = self.persist(rename, |_| self.storage.urls_of(copies));
        let urls = &urls.await?;
        let give = read
            .into_iter()
            .map(|(from, described, description)| async move {
                let Some(to) = copies.get(&from) else {
                    return Ok(());
                };
                let is_new = !replace || *to != rename.to;
                let (described, description) = (&described, &description);
                let give = |sent| {
                    let storage = &self.storage;
                    storage.describe(to, described, description, urls, is_new, sent)
                };
                if let Some(refused) = self.persist(rename, give).await? {
                    self.save_refused(&from, to, refused).await;
                }
                Ok(())
            });
        let given: Result<Vec<()>> = several(give.collect()).await.into_iter().collect();
        given.map(|_| true)
    }

    /// Saves what belonged to `from` in the recovery directory, if its copy `to` could not be given it.
    async fn save_refused(&self, from: &StoragePath, to: &StoragePath, refused: Refused) {
        let (what, ending, text) = match refused {
            Refused::Links(links) => {
                let linkset = to_linkset(&links).to_string();
                ("Links", "linkset.json", linkset.into_bytes())
            }
            Refused::Description(text) => ("The description", "description.ttl", text),
        };
        let (spool, directory) = (self.spool.clone(), self.options.recovery.clone());
        let (content, path) = (text.clone(), to.clone());
        let save = move || {
            let file = LocalFile::new(&spool)?;
            file.as_file().write_all(&content)?;
            let path = path.split().and_then(|(directory, name)| {
                let name = format!("{name}.{ending}");
                directory.child(&name).ok()
            });
            let path = path.ok_or(std::io::ErrorKind::InvalidInput)?;
            recovery::save(file.path(), None, &path, &directory)
        };
        let saved = tokio::task::spawn_blocking(save).await;
        match saved.unwrap_or_else(|e| Err(e.into())) {
            Ok(copy) => warn!(
                "{what} of {from} could not be given to {to}; saved in {}",
                copy.display()
            ),
            Err(e) => {
                let text = String::from_utf8_lossy(&text);
                error!("{what} of {from} could not be given to {to}, or saved ({e}): {text}");
            }
        }
    }

    /// Deletes the directory `from` with the files that were `copied`, one by one, the innermost
    /// first. To delete all of it at once would also delete what the server has not listed, because this
    /// user may not see it, or what has been added since; so the directory stays with that.
    ///
    /// If nothing at all can be deleted, what was `created` is, so that everything is as it was.
    async fn delete_tree(
        &self,
        rename: &Rename,
        now: &StoragePath,
        inside: Vec<&StoragePath>,
        copied: &[Copied],
        created: &[Item],
        places: &Places,
    ) -> Result<()> {
        let from = &rename.from;
        // The innermost is the last.
        let mut directories: Vec<_> = [from].into_iter().chain(inside).collect();
        // One thing alone first. If that is refused, all of the original is still there.
        rename.is_deleting(true);
        let (first, deleted) = match copied.first() {
            Some(first) => (&first.from, self.delete_original(rename, first).await),
            None => {
                let first = directories.pop().unwrap_or(from);
                (first, self.delete_directory(rename, first).await)
            }
        };
        if let Err(e) = deleted {
            if self.is_kept(first, &e).await {
                self.delete_again(from, created, &e).await;
            } else {
                left_behind(from, now, &e);
            }
            return Err(e);
        }
        self.go_on_with_copy(rename, now, copied, places);
        let files = copied.iter().skip(1);
        let files = files.map(|copy| self.delete_original(rename, copy));
        let mut result: Result<()> = several(files.collect()).await.into_iter().collect();
        while let (Ok(()), Some(directory)) = (&result, directories.pop()) {
            result = self.delete_directory(rename, directory).await;
        }
        result.inspect_err(|e| left_behind(from, now, e))
    }

    async fn delete_directory(&self, rename: &Rename, path: &StoragePath) -> Result<()> {
        self.persist(rename, |_| self.storage.delete(path, true))
            .await
    }

    /// Deletes a file of which there is a copy, if it is still the version that was copied.
    async fn delete_original(&self, rename: &Rename, copied: &Copied) -> Result<()> {
        let version = Expected::of(copied.version.as_deref(), copied.modified);
        let delete = |_| self.storage.delete_version(&copied.from, &version);
        self.persist(rename, delete).await
    }

    /// Whether what is at `path` is certainly still there, after the `error` of an attempt to delete it.
    async fn is_kept(&self, path: &StoragePath, error: &Error) -> bool {
        // Without an answer, the server may still be about to do it. And if it has done it before, it may
        // refuse to do it again.
        let refused = !matches!(error.kind(), ErrorKind::Io | ErrorKind::Busy);
        refused && self.storage.etag(path).await.is_ok()
    }

    /// Deletes what was created to rename `from`, which came to nothing because of `error`.
    async fn delete_again(&self, from: &StoragePath, created: &[Item], error: &Error) {
        info!("{from} stays where it is: {error}");
        for item in created.iter().rev() {
            let deleted = self.storage.delete(&item.path, item.directory).await;
            if let Err(e) = deleted {
                let path = &item.path;
                warn!("{path} is left over from a rename that failed, and cannot be deleted: {e}");
                return;
            }
        }
    }

    /// Shows what is at `from` under the name that the server has given it, if that is the one at `to`. Returns
    /// whether it was so. Those who have something of it open go on there.
    async fn take_servers_name(&self, from: &StoragePath, to: &StoragePath) -> Result<bool> {
        if !self.storage.take_servers_name(from, to).await? {
            return Ok(false);
        }
        let mut files = self.files();
        for path in files.paths_at(from) {
            if let Some(place) = path.moved(from, to) {
                files.follow(&path, &place, |_| {});
            }
        }
        Ok(true)
    }

    /// Has the server move what is at `from` to `to`, if that is only another directory, and the server
    /// does such things. Returns its path then, or `None` if it has to be copied.
    async fn relocate(
        &self,
        from: &StoragePath,
        directory: bool,
        to: &StoragePath,
    ) -> Result<Option<StoragePath>> {
        let (Some((_, old_name)), Some((parent, name))) = (from.split(), to.split()) else {
            return Ok(None);
        };
        if old_name != name || !self.storage.can_move(directory).await {
            return Ok(None);
        }
        // The server may give it another `ETag`. So it has to be known which local copies are of what is
        // there now.
        let mut current = HashMap::new();
        let open = self.files().at(from);
        for (path, open) in open {
            let version = open.state().version().map(str::to_owned);
            if let Some(version) = version {
                let found = self.storage.etag(&path).await.unwrap_or_default();
                if found.as_ref() == Some(&version) {
                    current.insert(path, version);
                }
            }
        }
        let now = self.storage.relocate(from, directory, &parent).await?;
        let Some(now) = now else {
            return Ok(None);
        };
        debug!("The server has moved {from} to {now}");
        let paths = self.files().paths_at(from);
        for path in paths {
            let Some(place) = path.moved(from, &now) else {
                continue;
            };
            let was = current.remove(&path);
            let etag = match &was {
                Some(was) => {
                    let found = self.storage.etag(&place).await;
                    found.unwrap_or_else(|_| Some(was.clone()))
                }
                None => None,
            };
            self.files().follow(&path, &place, |state| {
                state.is_now(was.as_deref(), etag.as_deref());
            });
        }
        Ok(Some(now))
    }

    /// The content of the file at `path`: the local copy, if that is of what the server has now, or else
    /// a new one. `None` if there is nothing at `path`.
    async fn original(&self, path: &StoragePath) -> Result<Option<Original>> {
        let open = self.files().get(path).cloned();
        let copy = open.and_then(|open| open.state().snapshot());
        if let Some(copy) = copy.filter(|local| local.copy.is_whole()) {
            if let Expected::Version(version) = copy.expected {
                let found = self.storage.version(path).await.ok();
                let is_current = |now: &Version| now.etag.as_ref() == Some(&version);
                if let Some(now) = found.filter(is_current) {
                    return Ok(Some(Original {
                        copy: copy.copy,
                        media_type: copy.media_type,
                        version: Some(version),
                        modified: None, // as the ETag tells the version
                        changes: Some(copy.changes),
                        beside: now.beside,
                    }));
                }
            }
        }
        let file = LocalFile::new(&self.spool).map_err(|e| local(path, &e))?;
        let found = self.storage.download(path, file.path()).await?;
        Ok(found.map(|found| Original {
            copy: LocalCopy::whole(file, found.length),
            media_type: found.media_type,
            version: found.etag,
            modified: found.modified,
            changes: None,
            beside: found.beside,
        }))
    }

    /// Everything in the directory at `path` that the server lists, as far as it can be copied here.
    async fn everything_in(&self, path: &StoragePath) -> Result<Inside> {
        let mut found = Inside::default();
        let mut next = vec![path.clone()];
        while let Some(directory) = next.pop() {
            let listing = self.storage.list(&directory).await?;
            let beside = listing.beside().clone();
            found.beside.push((directory.clone(), beside));
            for member in listing.members() {
                if found.items.len() == MOST_ENTRIES {
                    found.has_more = true;
                    return Ok(found);
                }
                let path = directory.child(&member.name)?;
                if member.directory {
                    found.items.push(Item::directory(&path));
                    next.push(path);
                } else {
                    found.items.push(Item::file(&path));
                }
            }
        }
        Ok(found)
    }

    /// Whether a file was created here, and the server has never got it.
    async fn is_only_here(&self, open: &OpenFile) -> Result<bool> {
        let (new, failures, path) = {
            let state = open.state();
            let new = state.expected == Expected::Nothing;
            (new, state.failures, state.path.clone())
        };
        // An upload that failed can have succeeded, and only the answer was lost.
        Ok(new && (failures == 0 || self.storage.stat(&path).await?.is_none()))
    }

    /// Checks that there is a directory for `path`.
    async fn check_parent(&self, path: &StoragePath) -> Result<()> {
        let parent = path.split().map(|(parent, _)| parent);
        let parent = parent.unwrap_or_else(StoragePath::root);
        if self.look_at(&parent).await?.directory {
            return Ok(());
        }
        let message = format!("{parent} is not a directory");
        Err(Error::new(ErrorKind::NotDirectory, message))
    }

    /// Sees to the files at `path`, after a rename, that nobody has open. If one has been uploaded, there
    /// is no need for the local copy. If it could not be uploaded before, it may be possible now.
    fn tidy_up(&self, path: &StoragePath) {
        let open = self.files().at(path);
        for (_, open) in open {
            self.drop_unused(&open);
            let waiting = {
                let state = open.state();
                state.is_changed() && !state.is_cleared()
            };
            if waiting && open.handles.load(Ordering::Relaxed) == 0 {
                self.upload_later(&open, Duration::ZERO);
            }
        }
    }

    /// Where an open file is now, if it is not at `path` any more. A rename of it that is under way is waited
    /// for.
    pub(super) async fn renamed_since(
        &self,
        open: &OpenFile,
        path: &StoragePath,
    ) -> Option<StoragePath> {
        self.renames.copied(path).await;
        let state = open.state();
        (!state.is_gone() && state.path != *path).then(|| state.path.clone())
    }
}

impl Item {
    fn file(path: &StoragePath) -> Self {
        Self {
            path: path.clone(),
            directory: false,
        }
    }

    fn directory(path: &StoragePath) -> Self {
        Self {
            path: path.clone(),
            directory: true,
        }
    }
}

impl Original {
    fn copied(self, from: &StoragePath, stored: Stored, media_type: String) -> Copied {
        Copied {
            from: from.clone(),
            version: self.version,
            modified: self.modified,
            changes: self.changes,
            beside: self.beside,
            stored,
            media_type,
        }
    }
}

/// Logs that a rename has ended halfway. Everything is at `now`, and some of it still at `from`.
fn left_behind(from: &StoragePath, now: &StoragePath, error: &Error) {
    warn!(
        "{from} has been copied to {now}, but cannot be deleted, at least not all of it: {error}"
    );
}

/// Does all of this `work`, some of it at once. The results come in the order in which it was done.
async fn several<W: Future>(work: Vec<W>) -> Vec<W::Output> {
    let results = stream::iter(work).buffer_unordered(AT_ONCE);
    results.collect().await
}

/// Waits for an upload of the file that is under way. There is no other until the result is dropped.
async fn uploads_paused(open: Option<&Arc<OpenFile>>) -> Option<AsyncGuard<'_, ()>> {
    match open {
        Some(open) => Some(open.uploading.lock().await),
        None => None,
    }
}

/// What an upload to the new path has to find there.
fn expected_at(replace: bool) -> Expected {
    if replace {
        Expected::Anything
    } else {
        Expected::Nothing
    }
}

/// Where the directory `path` is now, or else at `otherwise`.
fn place_of(places: &Places, path: &StoragePath, otherwise: &StoragePath) -> StoragePath {
    places.get(path).unwrap_or(otherwise).clone()
}

/// Where to put the copy of what is at `path`, in a directory that has been copied.
fn new_place(places: &Places, path: &StoragePath) -> Result<StoragePath> {
    let (directory, name) = path.split().ok_or_else(|| not_found(path))?;
    let place = places.get(&directory);
    place.ok_or_else(|| not_found(&directory))?.child(name)
}

/// The media type of a file that is copied. It stays what it was, unless that was evidently a guess from
/// the old name: then it is that of the file which is `replaced`, or else a guess from the new name.
/// Many editors save a file under another name first, and then replace the old one with it.
fn media_type_after(
    from: &StoragePath,
    to: &StoragePath,
    current: Option<&str>,
    replaced: Option<String>,
) -> String {
    let guess = |path: &StoragePath| media_type::guess(path.split().map_or("", |(_, name)| name));
    let explicit = current.filter(|current| {
        let plain = current.split(';').next().unwrap_or_default().trim();
        !plain.is_empty() && !plain.eq_ignore_ascii_case(guess(from))
    });
    match explicit {
        Some(explicit) => explicit.to_owned(),
        None => replaced.unwrap_or_else(|| guess(to).to_owned()),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const BINARY: &str = "application/octet-stream";

    fn after(names: (&str, &str), current: Option<&str>, replaced: Option<&str>) -> String {
        let path = |p| StoragePath::parse(p).unwrap();
        let replaced = replaced.map(str::to_owned);
        media_type_after(&path(names.0), &path(names.1), current, replaced)
    }

    #[test]
    fn a_guessed_media_type_is_guessed_again_and_an_explicit_one_is_kept() {
        for (current, expected) in [
            (Some("text/plain"), "text/turtle"),
            (Some("Text/Plain; charset=utf-8"), "text/turtle"),
            (Some("text/markdown"), "text/markdown"),
            (Some("text/html; charset=utf-8"), "text/html; charset=utf-8"),
            (Some(""), "text/turtle"),
            (None, "text/turtle"),
        ] {
            let media_type = after(("/a.txt", "/a.ttl"), current, None);
            assert_eq!(media_type, expected, "{current:?}");
        }
    }

    #[test]
    fn a_file_that_takes_the_place_of_another_gets_its_media_type() {
        let saved = ("/data.tmp", "/data");
        for (current, replaced, expected) in [
            (BINARY, Some("text/turtle"), "text/turtle"),
            (BINARY, None, BINARY),
            ("text/csv", Some("text/turtle"), "text/csv"),
        ] {
            let media_type = after(saved, Some(current), replaced);
            assert_eq!(media_type, expected, "{current} for {replaced:?}");
        }
    }
}
