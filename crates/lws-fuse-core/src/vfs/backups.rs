//! What becomes of the links and the description of a file when an editor saves it.
//!
//! Some editors rename the old file to a backup, and write a new one. vim deletes the backup then, and others,
//! such as Emacs, keep it. What belongs to a file on the server goes with it when it is renamed, so the backup has
//! that, and the new file does not. But it was said about the file that is edited, and not about its backup.
//!
//! So the new file gets it, too: before the backup is deleted, if that is done at once, or as soon as the new file
//! is uploaded, if the backup is called like one. A file that is only renamed keeps it for itself.

use std::collections::HashMap;
use std::sync::{Mutex, MutexGuard};
use std::time::{Duration, Instant};

use tracing::{debug, warn};

use super::Vfs;
use crate::storage::Beside;
use crate::{Result, StoragePath};

/// The files that were renamed lately, and had something that belongs to them, by the path that they have now.
#[derive(Default)]
pub(super) struct Backups(Mutex<HashMap<StoragePath, Backup>>);

/// One of them, which may be a backup.
struct Backup {
    /// The path that it had before.
    of: StoragePath,
    /// There has been another file at that path since.
    is_replaced: bool,
    /// When the last of all that happened.
    at: Instant,
}

impl Backups {
    fn all(&self) -> MutexGuard<'_, HashMap<StoragePath, Backup>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Notes that a file that was at `of` is at `path` now. The others are forgotten that nothing can come of any
    /// more: those that were renamed longer ago than `in_time`, unless there is a new file that `is_to_upload`.
    fn add(
        &self,
        path: &StoragePath,
        of: &StoragePath,
        in_time: Duration,
        is_to_upload: impl Fn(&StoragePath) -> bool,
    ) {
        let backup = Backup {
            of: of.clone(),
            is_replaced: false,
            at: Instant::now(),
        };
        let mut all = self.all();
        all.retain(|_, b| b.at.elapsed() < in_time || is_to_upload(&b.of));
        all.insert(path.clone(), backup);
    }

    /// Notes that the file at `path` is another one now, or none.
    pub fn forget(&self, path: &StoragePath) {
        self.all().remove(path);
    }

    /// Notes that a file has come to `path`, where nothing was. That only counts at most `in_time` after the one
    /// before was renamed.
    pub fn replaced(&self, path: &StoragePath, in_time: Duration) {
        let mut all = self.all();
        for backup in all.values_mut().filter(|b| b.of == *path) {
            if backup.at.elapsed() < in_time {
                (backup.is_replaced, backup.at) = (true, Instant::now());
            }
        }
    }

    /// Notes that the file at `path` has been uploaded, which can have taken long.
    pub fn uploaded(&self, path: &StoragePath) {
        let mut all = self.all();
        let backups = all.values_mut().filter(|b| b.of == *path && b.is_replaced);
        backups.for_each(|backup| backup.at = Instant::now());
    }

    /// The backup of the file at `path`, if there is one whose name says so.
    fn named_after(&self, path: &StoragePath) -> Option<StoragePath> {
        let all = self.all();
        let mut backups = all.iter().filter(|(_, b)| b.of == *path && b.is_replaced);
        let backup = backups.find(|(backup, _)| is_named_after(backup, path));
        backup.map(|(backup, _)| backup.clone())
    }
}

/// Whether the name of `backup` is the one that editors give a backup of the file at `path`, such as `a.txt~`, or
/// `a.txt.~1~` if there are several.
fn is_named_after(backup: &StoragePath, path: &StoragePath) -> bool {
    let (Some((_, backup)), Some((_, name))) = (backup.split(), path.split()) else {
        return false;
    };
    let is_number = |text: &str| !text.is_empty() && text.bytes().all(|b| b.is_ascii_digit());
    let ending = backup.strip_prefix(name);
    ending.is_some_and(|ending| {
        let number = ending.strip_prefix(".~").and_then(|e| e.strip_suffix('~'));
        ending == "~" || number.is_some_and(is_number)
    })
}

impl Vfs {
    /// Notes that a file that was at `of` is at `path` now, with what belongs to it.
    pub(super) fn may_be_backup(&self, path: &StoragePath, of: &StoragePath) {
        let is_to_upload = |path: &StoragePath| self.is_to_upload(path);
        let in_time = self.options.save_time;
        self.backups.add(path, of, in_time, is_to_upload);
    }

    /// Whether there are changes to the file at `path` that the server does not have yet.
    fn is_to_upload(&self, path: &StoragePath) -> bool {
        let open = self.files().get(path).cloned();
        open.is_some_and(|open| open.state().is_changed())
    }

    /// The file that the one at `path` is a backup of, if an editor is just saving that.
    fn saved_with_backup(&self, path: &StoragePath) -> Option<StoragePath> {
        let (file, at) = {
            let all = self.backups.all();
            let backup = all.get(path).filter(|b| b.is_replaced)?;
            (backup.of.clone(), backup.at)
        };
        let is_recent = at.elapsed() < self.options.save_time;
        (is_recent || self.is_to_upload(&file)).then_some(file)
    }

    /// Gives a file what belongs to its backup at `path`, if that is one. To be called before that is deleted, as
    /// it would be lost then.
    pub(super) async fn hand_back(&self, path: &StoragePath) -> Result<()> {
        let Some(file) = self.saved_with_backup(path) else {
            return Ok(());
        };
        let rename = self.renames.begin(path, &file).await;
        if self.saved_with_backup(path).is_none() {
            return Ok(()); // somebody else has seen to that meanwhile
        }
        let open = self.files().get(&file).cloned();
        if let Some(open) = open {
            self.upload(&open).await?; // or there is nothing on the server yet
        }
        let found = self.find(&file).await?;
        if found.is_some_and(|found| !found.directory) {
            let found = self.storage.version(path).await?;
            let beside = Beside {
                rules: None,
                ..found.beside
            };
            self.copy_beside_backup(&rename, beside).await?;
            debug!("{file} has what belongs to its backup {path}");
        }
        self.backups.forget(path);
        Ok(())
    }

    /// The same once the file at `path` has been uploaded, for a backup that may stay.
    pub(super) async fn hand_back_to(&self, path: &StoragePath) {
        let Some(backup) = self.backups.named_after(path) else {
            return;
        };
        if let Err(e) = self.hand_back(&backup).await {
            // It is tried again if the backup is deleted.
            warn!("The links and the description of {path} are only at its backup {backup}: {e}");
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> StoragePath {
        StoragePath::parse(p).unwrap()
    }

    #[test]
    fn only_those_are_remembered_that_something_can_come_of() {
        let (long, none) = (Duration::from_secs(3600), Duration::ZERO);
        let backups = Backups::default();
        let add = |name: &str, in_time| {
            let is_to_upload = |of: &StoragePath| *of == path("/unsent");
            let backup = path(&format!("{name}~"));
            backups.add(&backup, &path(name), in_time, is_to_upload);
            let all = backups.all();
            let mut all: Vec<_> = all.keys().map(|p| p.as_str().to_owned()).collect();
            all.sort();
            all
        };
        add("/unsent", long);
        assert_eq!(add("/a", long), ["/a~", "/unsent~"]);
        assert_eq!(add("/b", none), ["/b~", "/unsent~"]);
    }

    #[test]
    fn backups_are_known_by_their_names() {
        for (backup, expected) in [
            ("/d/a.txt~", true),
            ("/backups/a.txt~", true),
            ("/d/a.txt.~1~", true),
            ("/d/a.txt.~12~", true),
            ("/d/a.txt", false),
            ("/d/a.txt~~", false),
            ("/d/a.txt.~~", false),
            ("/d/a.txt.~x~", false),
            ("/d/a.txt.~1", false),
            ("/d/a.txt.bak", false),
            ("/d/b.txt~", false),
            ("/d/aa.txt~", false),
            ("/", false),
        ] {
            assert_eq!(
                is_named_after(&path(backup), &path("/d/a.txt")),
                expected,
                "{backup}"
            );
        }
        assert!(!is_named_after(&path("/~"), &path("/")));
    }
}
