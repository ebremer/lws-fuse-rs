//! Going on with what an earlier run of this program has not uploaded.
//!
//! It may have been killed, or the server could not be reached before it ended. What programs had finished is
//! uploaded then, if the server still has what it replaces. All else is in the recovery directory, under a
//! name that tells what it is.

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::{Duration, SystemTime};

use tracing::{debug, error, info, warn};

use super::Vfs;
use super::changes::Parts;
use super::files::plural;
use super::journal::{Abandoned, Unsent};
use super::open_file::{OpenFile, Rescued};
use super::recovery::{self, Note, Noted};
use crate::storage::Expected;

impl Vfs {
    /// Uploads what an earlier run has not, if that can be done without anybody's help, and tells the user
    /// about the rest. To be called once, before anything uses the filesystem.
    pub async fn restore(&self) {
        let recovery = self.options.recovery.clone();
        let started = self.options.started;
        let found = tokio::task::spawn_blocking(move || {
            for abandoned in Abandoned::all_in(&recovery) {
                save_all(abandoned, &recovery, started);
            }
            Note::all_in(&recovery)
        });
        let found = found.await.unwrap_or_else(|e| {
            error!("Cannot look for what was not uploaded the last time: {e}");
            Vec::new()
        });
        let here = self.storage.root().as_str();
        let (here, others): (Vec<_>, Vec<_>) = found
            .into_iter()
            .partition(|noted| noted.note.root() == here);
        // The latest first, as two runs at once can both have left changes to a file.
        for noted in here.into_iter().rev() {
            self.take_up(noted);
        }
        let mut roots: Vec<_> = others.iter().map(|noted| noted.note.root()).collect();
        roots.sort_unstable();
        for same in roots.chunk_by(|a, b| a == b) {
            let files = plural(same.len(), "file");
            info!(
                "There are changes to {files} of {} to upload. Mount that for it",
                same[0]
            );
        }
    }

    /// Uploads a copy as if its file had just been closed.
    fn take_up(&self, noted: Noted) {
        let mut unsent = noted.note.unsent().clone();
        let (path, copy) = (unsent.path.clone(), recovery::described(&noted.copy));
        let Some(expected) = expected_later(&unsent) else {
            noted.note.delete();
            return warn!(
                "{path} was not uploaded the last time, and it is not known which version it replaces. \
                 It is saved as {copy}"
            );
        };
        unsent.expected = expected;
        let older = noted.note.older().iter().map(|copy| Rescued {
            changes: 1,
            copy: copy.clone(),
            missing: Parts::default(),
            note: None,
        });
        let mut rescued: Vec<_> = older.collect();
        rescued.push(Rescued {
            changes: 2,
            copy: noted.copy,
            missing: unsent.missing.clone(),
            note: Some(noted.note),
        });
        let open = match OpenFile::restored(unsent, rescued) {
            Ok(open) => Arc::new(open),
            Err(e) => {
                return warn!("{path} was not uploaded the last time, and cannot be now: {e}");
            }
        };
        {
            let mut files = self.files();
            if files.get(&path).is_some() {
                let last = open.state().rescued.pop();
                last.and_then(|last| last.note)
                    .into_iter()
                    .for_each(Note::delete);
                return info!("{copy} has an earlier version of {path}, which is not uploaded");
            }
            files.add(path.clone(), open.clone());
        }
        info!(
            "{path} was not uploaded the last time, so that is done now. Until then it is {copy}"
        );
        self.upload_later(&open, Duration::ZERO);
    }
}

/// Puts all local copies of an earlier run that have changes in the directory `recovery`. Those that can be
/// uploaded get a note. `started` is when the computer was.
fn save_all(abandoned: Abandoned, recovery: &Path, started: Option<SystemTime>) {
    // What was not on the disk yet is lost if the computer goes down. A file can then have its size, but
    // not its content.
    let is_whole = started.is_some_and(|started| started < abandoned.until);
    let mut lost = false;
    for (local, entry) in &abandoned.entries {
        if entry.is_saved {
            continue;
        }
        let path = &entry.unsent.path;
        let size = match std::fs::metadata(local) {
            // It was created, or cleared, and nothing had been written to it.
            Ok(found) if found.len() == 0 && !entry.complete => continue,
            Ok(found) => found.len(),
            Err(e) => {
                error!("The changes to {path} from the last time are lost: {e}");
                continue;
            }
        };
        let missing = &entry.unsent.missing;
        let parts = match entry.complete {
            _ if missing.is_empty() => None,
            true => Some(missing.others(size)),
            false => Some(vec![(0, size)]), // only the file itself tells what had been written by then
        };
        let copy = match recovery::save(local, parts.as_deref(), path, recovery) {
            Ok(copy) => copy,
            Err(e) => {
                lost = true;
                let (local, recovery) = (local.display(), recovery.display());
                error!(
                    "{path} was not uploaded the last time. It is {local}, as it could not be saved in {recovery}: {e}"
                );
                continue;
            }
        };
        if entry.complete && is_whole {
            if let Err(e) = note(&copy, &abandoned.root, &entry.unsent, &entry.saved) {
                let copy = recovery::described(&copy);
                warn!(
                    "{path} was not uploaded the last time. It is saved as {copy}, and has to be copied from there: {e}"
                );
            }
            continue;
        }
        let copy = recovery::described(&copy);
        if entry.complete {
            warn!(
                "{path} was not uploaded before the computer went down. It is saved as {copy}. Look at it \
                 before you use it, as not all of it may have been on the disk"
            );
        } else {
            warn!(
                "A program was still writing {path} when lws-fuse ended the last time. What there was of it \
                 is saved as {copy}"
            );
        }
    }
    if !lost {
        abandoned.remove();
    }
}

/// Has the `copy` uploaded instead of the `older` ones.
fn note(copy: &Path, root: &str, unsent: &Unsent, older: &[PathBuf]) -> std::io::Result<()> {
    for older in older {
        Note::delete_for(older);
    }
    Note::write(copy, root, unsent, older).map(|_| debug!("{} is to be uploaded", copy.display()))
}

/// What the server has to have if changes are uploaded long after they were made. `None` if nobody can say
/// what it had then.
fn expected_later(unsent: &Unsent) -> Option<Expected> {
    match &unsent.expected {
        Expected::Anything => unsent.replaces.map(Expected::Dated),
        known => Some(known.clone()),
    }
}

#[cfg(test)]
mod tests {
    use super::super::journal::{Entry, LocalFile, Spool};
    use super::*;
    use crate::StoragePath;
    use lws_client::Url;

    /// What was saved before the program was killed is not saved once more.
    #[test]
    fn only_what_is_nowhere_else_is_saved() {
        let directory = tempfile::tempdir().unwrap();
        let recovery = directory.path().join("recovery");
        let root = Url::parse("https://storage.example/").unwrap();
        let spool = Spool::new_in(directory.path(), &recovery, &root).unwrap();
        let copies = [("/saved", true), ("/unsaved", false)].map(|(path, is_saved)| {
            let copy = LocalFile::new(&spool).unwrap();
            std::fs::write(copy.path(), path).unwrap();
            copy.note(Some(Entry {
                unsent: Unsent {
                    path: StoragePath::parse(path).unwrap(),
                    media_type: None,
                    expected: Expected::Nothing,
                    replaces: None,
                    missing: Parts::default(),
                },
                complete: true,
                saved: Vec::new(),
                is_saved,
            }));
            copy
        });
        spool.kill();
        for abandoned in Abandoned::all_in(&recovery) {
            save_all(abandoned, &recovery, Some(SystemTime::UNIX_EPOCH));
        }
        let saved = std::fs::read_dir(&recovery).unwrap();
        let saved = saved.map(|f| f.unwrap().path()).filter(|f| f.is_file());
        let saved: Vec<_> = saved.map(|f| std::fs::read_to_string(f).unwrap()).collect();
        assert_eq!(saved, ["/unsaved"]);
        assert_eq!(Note::all_in(&recovery).len(), 1);
        assert!(!spool.path().exists());
        drop(copies);
    }
}
