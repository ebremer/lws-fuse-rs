//! The kernel knows files by number, and the storage knows them by path.

use std::collections::HashMap;
use std::hash::{DefaultHasher, Hash, Hasher};
use std::sync::{Arc, Weak};

use lws_fuse_core::vfs::File;
use lws_fuse_core::{Result, StoragePath};

/// The number of the root.
pub const ROOT: u64 = 1;

/// A file or directory that the kernel knows.
struct Inode {
    path: StoragePath,
    directory: bool,
    /// How often the kernel was told its number. It says when it has forgotten that.
    lookups: u64,
    /// It was deleted, and its path may be another's by now. Who still has it open can go on using it.
    deleted: bool,
    /// The handles on it, some of which may have been released.
    open: Vec<Weak<File>>,
}

/// The numbers that the kernel knows.
pub struct Inodes {
    by_number: HashMap<u64, Inode>,
    /// Without those that are deleted.
    by_path: HashMap<StoragePath, u64>,
}

/// What a number stands for.
#[derive(Clone)]
pub enum Target {
    /// What is at this path.
    Path(StoragePath),
    /// A file that was deleted, but is still open.
    Open(Arc<File>),
}

impl Inodes {
    pub fn new() -> Self {
        let root = Inode {
            path: StoragePath::root(),
            directory: true,
            lookups: 1, // never forgotten
            deleted: false,
            open: Vec::new(),
        };
        Self {
            by_number: HashMap::from([(ROOT, root)]),
            by_path: HashMap::from([(StoragePath::root(), ROOT)]),
        }
    }

    /// The number for what is at `path`, if the kernel was to look at it now.
    ///
    /// It follows from the path, so that it stays the same after the kernel has forgotten it, and the
    /// next time that the storage is mounted: some programs tell by it whether a file was replaced.
    pub fn number(&self, path: &StoragePath, directory: bool) -> u64 {
        if let Some(&known) = self.by_path.get(path) {
            if self.by_number[&known].directory == directory {
                return known;
            }
        }
        let mut hash = DefaultHasher::new();
        (path, directory).hash(&mut hash);
        let mut number = hash.finish();
        // Taken by a file that was deleted but is still open, say.
        while number <= ROOT || self.by_number.contains_key(&number) {
            number = number.wrapping_add(1);
        }
        number
    }

    /// Notes that the kernel is being told the number for what is at `path`, which is returned.
    pub fn look_up(&mut self, path: &StoragePath, directory: bool) -> u64 {
        let number = self.number(path, directory);
        let inode = self.by_number.entry(number).or_insert_with(|| Inode {
            path: path.clone(),
            directory,
            lookups: 0,
            deleted: false,
            open: Vec::new(),
        });
        inode.lookups += 1;
        if let Some(before) = self.by_path.insert(path.clone(), number) {
            if before != number {
                // A file where there was a directory, or the other way round.
                if let Some(replaced) = self.by_number.get_mut(&before) {
                    replaced.deleted = true;
                }
            }
        }
        number
    }

    /// Notes that the kernel has forgotten `number`, as often as it was told it before.
    pub fn forget(&mut self, number: u64, lookups: u64) {
        let Some(inode) = self.by_number.get_mut(&number) else {
            return;
        };
        inode.lookups = inode.lookups.saturating_sub(lookups);
        if inode.lookups > 0 || number == ROOT {
            return;
        }
        if let Some(forgotten) = self.by_number.remove(&number) {
            if self.by_path.get(&forgotten.path) == Some(&number) {
                self.by_path.remove(&forgotten.path);
            }
        }
    }

    /// What `number` stands for; `None` if there is nothing any more.
    pub fn target(&self, number: u64) -> Option<Target> {
        let inode = self.by_number.get(&number)?;
        if inode.deleted {
            inode.open.iter().find_map(Weak::upgrade).map(Target::Open)
        } else {
            Some(Target::Path(inode.path.clone()))
        }
    }

    /// The path of `name` in the directory `number`.
    pub fn child(&self, number: u64, name: &str) -> Option<Result<StoragePath>> {
        let directory = self.by_number.get(&number).filter(|i| !i.deleted)?;
        Some(directory.path.child(name))
    }

    /// Notes that there is a new handle on `number`.
    pub fn opened(&mut self, number: u64, file: &Arc<File>) {
        if let Some(inode) = self.by_number.get_mut(&number) {
            inode.open.retain(|file| file.strong_count() > 0);
            inode.open.push(Arc::downgrade(file));
        }
    }

    /// Notes that what was at `path` has been deleted, with everything below it.
    pub fn deleted(&mut self, path: &StoragePath) {
        let gone = self.by_path.iter().filter(|(p, _)| path.contains(p));
        let gone: Vec<_> = gone.map(|(p, n)| (p.clone(), *n)).collect();
        for (path, number) in gone {
            self.by_path.remove(&path);
            if let Some(inode) = self.by_number.get_mut(&number) {
                inode.deleted = true;
            }
        }
    }

    /// Notes that what was at `from`, with everything below it, has taken the place of what was at `to`.
    pub fn renamed(&mut self, from: &StoragePath, to: &StoragePath) {
        if from == to {
            return;
        }
        self.deleted(to);
        let moved = self.by_path.iter();
        let moved = moved.filter_map(|(path, n)| Some((path.clone(), path.moved(from, to)?, *n)));
        let moved: Vec<_> = moved.collect();
        for (path, _, _) in &moved {
            self.by_path.remove(path);
        }
        for (_, path, number) in moved {
            if let Some(inode) = self.by_number.get_mut(&number) {
                inode.path = path.clone();
            }
            self.by_path.insert(path, number);
        }
    }

    /// Notes that `number` is at `path` now: the server has given a new file another name.
    pub fn moved(&mut self, number: u64, path: &StoragePath) {
        let Some(inode) = self.by_number.get_mut(&number) else {
            return;
        };
        if inode.deleted || inode.path == *path {
            return;
        }
        self.by_path.remove(&inode.path);
        inode.path = path.clone();
        self.by_path.insert(path.clone(), number);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn path(p: &str) -> StoragePath {
        StoragePath::parse(p).unwrap()
    }

    fn at(inodes: &Inodes, number: u64) -> Option<String> {
        match inodes.target(number)? {
            Target::Path(path) => Some(path.to_string()),
            Target::Open(_) => Some("open".into()),
        }
    }

    #[test]
    fn a_path_keeps_its_number() {
        let mut inodes = Inodes::new();
        let a = inodes.look_up(&path("/a"), false);
        assert!(a > ROOT);
        assert_eq!(inodes.look_up(&path("/a"), false), a);
        assert_ne!(inodes.look_up(&path("/b"), false), a);
        assert_eq!(at(&inodes, a).as_deref(), Some("/a"));
        assert_eq!(inodes.number(&path("/"), true), ROOT);
        let mut other = Inodes::new();
        other.look_up(&path("/z"), false);
        assert_eq!(other.number(&path("/a"), false), a, "the next time too");
    }

    #[test]
    fn a_number_is_forgotten_once_the_kernel_has_forgotten_it() {
        let mut inodes = Inodes::new();
        let a = inodes.look_up(&path("/a"), false);
        inodes.look_up(&path("/a"), false);
        inodes.look_up(&path("/a"), false);
        inodes.forget(a, 1);
        assert!(at(&inodes, a).is_some());
        inodes.forget(a, 2);
        assert!(at(&inodes, a).is_none());
        assert_eq!((inodes.by_number.len(), inodes.by_path.len()), (1, 1));
        inodes.forget(ROOT, 100);
        assert_eq!(at(&inodes, ROOT).as_deref(), Some("/"));
    }

    #[test]
    fn a_deleted_file_does_not_share_its_number_with_its_successor() {
        let mut inodes = Inodes::new();
        let first = inodes.look_up(&path("/d/a"), false);
        inodes.deleted(&path("/d"));
        assert_eq!(at(&inodes, first), None);
        let second = inodes.look_up(&path("/d/a"), false);
        assert_ne!(first, second);
        inodes.forget(first, 1);
        assert_eq!(at(&inodes, second).as_deref(), Some("/d/a"));
    }

    #[test]
    fn a_directory_in_the_place_of_a_file_is_something_else() {
        let mut inodes = Inodes::new();
        let file = inodes.look_up(&path("/a"), false);
        let directory = inodes.look_up(&path("/a"), true);
        assert_ne!(file, directory);
        assert_eq!(at(&inodes, file), None);
        assert_eq!(at(&inodes, directory).as_deref(), Some("/a"));
        assert!(inodes.child(file, "x").is_none());
        let child = inodes.child(directory, "x").unwrap();
        assert_eq!(child.unwrap(), path("/a/x"));
    }

    #[test]
    fn a_renamed_directory_keeps_its_number_and_so_does_what_is_in_it() {
        let mut inodes = Inodes::new();
        let a = inodes.look_up(&path("/a"), true);
        let x = inodes.look_up(&path("/a/x"), false);
        let other = inodes.look_up(&path("/ab"), false);
        inodes.renamed(&path("/a"), &path("/d/b"));
        assert_eq!(at(&inodes, a).as_deref(), Some("/d/b"));
        assert_eq!(at(&inodes, x).as_deref(), Some("/d/b/x"));
        assert_eq!(at(&inodes, other).as_deref(), Some("/ab"));
        assert_eq!(inodes.look_up(&path("/d/b/x"), false), x);
        assert_ne!(inodes.look_up(&path("/a/x"), false), x, "a new file");
        inodes.renamed(&path("/d/b"), &path("/d/b/c"));
        assert_eq!(at(&inodes, x).as_deref(), Some("/d/b/c/x"), "all at once");
    }

    #[test]
    fn a_file_that_replaces_another_keeps_its_own_number() {
        let mut inodes = Inodes::new();
        let a = inodes.look_up(&path("/a"), false);
        let b = inodes.look_up(&path("/b"), false);
        inodes.renamed(&path("/a"), &path("/b"));
        assert_eq!(at(&inodes, a).as_deref(), Some("/b"));
        assert_eq!(at(&inodes, b), None, "deleted");
        inodes.forget(b, 1);
        inodes.renamed(&path("/b"), &path("/b"));
        assert_eq!(at(&inodes, a).as_deref(), Some("/b"));
    }

    #[test]
    fn a_renamed_file_keeps_its_number() {
        let mut inodes = Inodes::new();
        let file = inodes.look_up(&path("/a"), false);
        inodes.moved(file, &path("/a-srv"));
        assert_eq!(at(&inodes, file).as_deref(), Some("/a-srv"));
        assert_eq!(inodes.look_up(&path("/a-srv"), false), file);
        assert_ne!(inodes.look_up(&path("/a"), false), file);
    }
}
