//! The renames that are under way, and what the filesystem looks like meanwhile.
//!
//! Windows does nothing else on a drive while something on it is renamed, and to copy it can take minutes. So
//! whoever asked for the rename can be told that it is done, although it goes on. Until it is, the
//! filesystem [looks](Renames::place_of) as if it were: the new path leads to the original, and the old one
//! nowhere.

use std::sync::{Arc, Mutex, MutexGuard};
use std::time::Duration;

use tokio::sync::watch;

use crate::StoragePath;

/// How long a request takes at most, usually.
const MOMENT: Duration = Duration::from_secs(2);

/// All that are under way. No two of them have anything to do with the same file or directory.
#[derive(Default)]
pub(super) struct Renames(Mutex<Vec<Arc<Rename>>>);

/// One of them.
pub(super) struct Rename {
    pub from: StoragePath,
    pub to: StoragePath,
    progress: watch::Sender<Progress>,
}

struct Progress {
    /// Whoever asked for it has been told that it is done.
    shown: bool,
    /// Where on the server that is which has the new path: the original first, and then the copy.
    place: StoragePath,
    /// The first piece of the original is being deleted. After that the copy takes its place.
    deleting: bool,
    copied: bool,
    done: bool,
}

/// Says that a rename is under way, until this is dropped.
pub(super) struct Turn<'a> {
    renames: &'a Renames,
    rename: Arc<Rename>,
}

impl std::ops::Deref for Turn<'_> {
    type Target = Arc<Rename>;

    fn deref(&self) -> &Arc<Rename> {
        &self.rename
    }
}

impl Drop for Turn<'_> {
    fn drop(&mut self) {
        let mut renames = self.renames.all();
        renames.retain(|rename| !Arc::ptr_eq(rename, &self.rename));
        self.rename.progress.send_modify(|now| now.done = true);
    }
}

impl Renames {
    fn all(&self) -> MutexGuard<'_, Vec<Arc<Rename>>> {
        self.0.lock().unwrap_or_else(|e| e.into_inner())
    }

    /// Begins to rename something, once no other rename has to do with it.
    pub async fn begin(&self, from: &StoragePath, to: &StoragePath) -> Turn<'_> {
        loop {
            let other = {
                let mut all = self.all();
                let other = all.iter().find(|r| r.concerns(from) || r.concerns(to));
                match other.cloned() {
                    Some(other) => other,
                    None => {
                        let rename = Arc::new(Rename {
                            from: from.clone(),
                            to: to.clone(),
                            progress: watch::Sender::new(Progress {
                                shown: false,
                                place: from.clone(),
                                deleting: false,
                                copied: false,
                                done: false,
                            }),
                        });
                        all.push(rename.clone());
                        return Turn {
                            renames: self,
                            rename,
                        };
                    }
                }
            };
            other.ended().await;
        }
    }

    /// One that looks as if it had ended already, and for which this holds.
    fn shown(&self, wanted: impl Fn(&Rename) -> bool) -> Option<Arc<Rename>> {
        let all = self.all();
        all.iter().find(|r| r.is_shown() && wanted(r)).cloned()
    }

    /// Waits until no rename has to do with `path` that looks as if it had ended already.
    pub async fn shown_ended(&self, path: &StoragePath) {
        while let Some(rename) = self.shown(|r| r.concerns(path)) {
            rename.ended().await;
        }
    }

    /// Waits until the file at `path` on the server is not just being copied.
    pub async fn copied(&self, path: &StoragePath) {
        while let Some(rename) = self.copying(path) {
            let mut progress = rename.progress.subscribe();
            let _ = progress.wait_for(|now| now.done || now.copied).await;
        }
    }

    /// The rename for which the file at `path` on the server is still to be copied.
    pub fn copying(&self, path: &StoragePath) -> Option<Arc<Rename>> {
        let all = self.all();
        let copying = all.iter().find(|r| {
            let now = r.progress.borrow();
            !now.done && !now.copied && now.place.contains(path)
        });
        copying.cloned()
    }

    /// Where on the server that is which the filesystem shows at `path`. `None` if it shows nothing there.
    pub fn place_of(&self, path: &StoragePath) -> Option<StoragePath> {
        for rename in self.all().iter() {
            let now = rename.progress.borrow();
            if !now.shown {
                continue;
            }
            if let Some(place) = path.moved(&rename.to, &now.place) {
                return Some(place);
            }
            if rename.from.contains(path) {
                return None;
            }
        }
        Some(path.clone())
    }

    /// Where the filesystem shows what is at `place` on the server.
    pub fn shown_at(&self, place: &StoragePath) -> StoragePath {
        for rename in self.all().iter() {
            let now = rename.progress.borrow();
            if now.shown {
                let shown = place.moved(&now.place, &rename.to);
                let shown = shown.or_else(|| place.moved(&rename.from, &rename.to));
                if let Some(shown) = shown {
                    return shown;
                }
            }
        }
        place.clone()
    }

    /// Whether `path` is in a directory that has been renamed as it looks.
    pub fn is_inside(&self, path: &StoragePath) -> bool {
        let inside = self.shown(|r| r.to.contains(path) && r.to != *path);
        inside.is_some()
    }

    /// What has left the directory at `path`, as it looks, and what has come into it: their names there.
    pub fn changes_in(&self, path: &StoragePath) -> (Vec<String>, Vec<String>) {
        let name_in = |p: &StoragePath| {
            let (directory, name) = p.split()?;
            (directory == *path).then(|| name.to_owned())
        };
        let all = self.all();
        let shown = || all.iter().filter(|r| r.is_shown());
        let gone = shown().filter_map(|r| name_in(&r.from)).collect();
        (gone, shown().filter_map(|r| name_in(&r.to)).collect())
    }

    /// Whether what is shown at `path` is somewhere else than at `place` by now, where nothing was found. If
    /// it is just being deleted there, that is waited for, but not forever.
    pub async fn is_elsewhere(&self, path: &StoragePath, place: Option<&StoragePath>) -> bool {
        if let Some(rename) = self.shown(|r| r.to.contains(path)) {
            let mut progress = rename.progress.subscribe();
            let settled = progress.wait_for(|now| now.done || !now.deleting);
            let _ = tokio::time::timeout(MOMENT, settled).await;
        }
        self.place_of(path).as_ref() != place
    }

    /// Those that are under way.
    pub fn under_way(&self) -> Vec<Arc<Rename>> {
        self.all().clone()
    }

    /// Waits until all of them have ended.
    pub async fn all_ended(&self) {
        loop {
            let one = self.all().first().cloned();
            match one {
                Some(rename) => rename.ended().await,
                None => return,
            }
        }
    }
}

impl Rename {
    fn concerns(&self, path: &StoragePath) -> bool {
        let near = |end: &StoragePath| end.contains(path) || path.contains(end);
        near(&self.from) || near(&self.to)
    }

    async fn ended(&self) {
        let _ = self.progress.subscribe().wait_for(|now| now.done).await;
    }

    pub fn is_shown(&self) -> bool {
        self.progress.borrow().shown
    }

    /// Has the filesystem look as if it had ended, unless it has. Returns whether it looks so now.
    pub fn show(&self) -> bool {
        self.progress.send_if_modified(|now| {
            now.shown = !now.done;
            now.shown
        })
    }

    /// Notes where the original is, if the server had given it another name.
    pub fn is_from(&self, place: &StoragePath) {
        self.progress.send_modify(|now| now.place = place.clone());
    }

    /// Notes that the original is about to be deleted, or that this came to nothing.
    pub fn is_deleting(&self, deleting: bool) {
        self.progress.send_modify(|now| now.deleting = deleting);
    }

    /// Notes that everything is at `place` from now on.
    pub fn is_at(&self, place: &StoragePath) {
        self.progress.send_modify(|now| {
            now.place = place.clone();
            (now.deleting, now.copied) = (false, true);
        });
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use futures_util::FutureExt;

    fn path(p: &str) -> StoragePath {
        StoragePath::parse(p).unwrap()
    }

    fn begin<'a>(renames: &'a Renames, from: &str, to: &str) -> Option<Turn<'a>> {
        renames.begin(&path(from), &path(to)).now_or_never()
    }

    #[test]
    fn a_rename_waits_for_those_that_have_to_do_with_the_same() {
        let renames = Renames::default();
        let first = begin(&renames, "/a/b", "/c").unwrap();
        for (from, to) in [
            ("/a/b", "/x"),
            ("/a/b/x", "/x"),
            ("/a", "/x"),
            ("/x", "/a/b/x"),
            ("/c", "/x"),
            ("/x", "/c"),
            ("/c/x", "/x"),
        ] {
            assert!(begin(&renames, from, to).is_none(), "{from} to {to}");
        }
        let other = begin(&renames, "/a/x", "/a/y").unwrap();
        assert!(begin(&renames, "/a", "/d").is_none(), "with both of them");
        assert!(begin(&renames, "/cc", "/bb").is_some(), "only similar");
        let ended = |p: &str| renames.shown_ended(&path(p)).now_or_never().is_some();
        assert!(ended("/a"), "nobody has been told so yet");
        assert!(first.show());
        assert!(!ended("/a") && !ended("/a/b/x") && !ended("/c") && ended("/a/x") && ended("/d"));
        drop(first);
        assert!(ended("/a"));
        assert!(begin(&renames, "/a/b", "/c").is_some());
        assert!(renames.all_ended().now_or_never().is_none());
        drop(other);
        assert!(renames.all_ended().now_or_never().is_some());
    }

    #[test]
    fn a_rename_that_is_shown_looks_as_if_it_had_ended() {
        let renames = Renames::default();
        let turn = begin(&renames, "/a/old", "/b/new").unwrap();
        let places = |paths: [&str; 4]| {
            paths.map(|p| renames.place_of(&path(p)).map(|p| p.as_str().to_owned()))
        };
        let same = |p: &str| Some(p.to_owned());
        let looked_for = ["/a/old/x", "/b/new", "/b/new/x", "/a/other"];
        assert_eq!(places(looked_for), looked_for.map(same), "not yet");
        assert_eq!(renames.changes_in(&path("/a")), (vec![], vec![]));
        assert!(!renames.is_inside(&path("/b/new/x")));

        assert!(turn.show());
        let expected = [None, same("/a/old"), same("/a/old/x"), same("/a/other")];
        assert_eq!(places(looked_for), expected);
        assert_eq!(renames.shown_at(&path("/a/old/x")), path("/b/new/x"));
        let names = |names: &[&str]| names.iter().map(|n| (*n).to_owned()).collect::<Vec<_>>();
        assert_eq!(renames.changes_in(&path("/a")), (names(&["old"]), vec![]));
        assert_eq!(renames.changes_in(&path("/b")), (vec![], names(&["new"])));
        assert!(renames.is_inside(&path("/b/new/x")) && !renames.is_inside(&path("/b/new")));

        assert!(renames.copying(&path("/a/old/x")).is_some());
        turn.is_at(&path("/b/new"));
        let expected = [None, same("/b/new"), same("/b/new/x"), same("/a/other")];
        assert_eq!(places(looked_for), expected);
        assert_eq!(renames.shown_at(&path("/b/new/x")), path("/b/new/x"));
        assert_eq!(renames.shown_at(&path("/a/old/x")), path("/b/new/x"));
        assert!(renames.copying(&path("/a/old/x")).is_none());

        let rename = turn.clone();
        drop(turn);
        assert_eq!(places(looked_for), looked_for.map(same));
        assert!(!rename.show(), "it has ended");
    }

    #[tokio::test]
    async fn those_that_are_not_shown_do_not_hide_one_that_is() {
        let renames = Renames::default();
        let _quick = begin(&renames, "/d/a", "/d/b").unwrap();
        let long = begin(&renames, "/d/c", "/d/e").unwrap();
        assert!(long.show());
        let ended = |p: &str| renames.shown_ended(&path(p)).now_or_never().is_some();
        assert!(!ended("/d") && !ended("/") && ended("/d/a"));
        assert!(renames.is_inside(&path("/d/e/x")) && !renames.is_inside(&path("/d/b/x")));
        long.is_at(&path("/d/e"));
        let (shown, before) = (path("/d/e"), path("/d/c"));
        assert!(renames.is_elsewhere(&shown, Some(&before)).await);
        assert!(!renames.is_elsewhere(&shown, Some(&shown)).await);
        drop(long);
        assert!(ended("/d"));
    }
}
