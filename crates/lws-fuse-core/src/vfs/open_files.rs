//! The table of open files.
//!
//! Windows can read and write a file long after a program has closed it. What programs change in mapped memory goes
//! through the handle with which the file was first mapped, and Windows keeps that for whoever maps the file next.
//! So there is only one [`OpenFile`] for a file as long as there is any handle on it, closed or not. With another
//! one, such changes would be made to an older version.

use std::collections::HashMap;
use std::sync::{Arc, Weak};

use super::open_file::{OpenFile, State};
use crate::StoragePath;
use crate::storage::Attributes;

/// The fewest closed files to clear out those that are not needed any more.
const MANY: usize = 64;

#[derive(Default)]
pub(super) struct OpenFiles {
    /// Those that somebody has open, or that still have changes to upload.
    used: HashMap<StoragePath, Arc<OpenFile>>,
    /// The others, as long as there are closed handles on them. They have no changes to upload.
    closed: HashMap<StoragePath, Weak<OpenFile>>,
    /// How many closed ones there were after they were last cleared out.
    left: usize,
}

impl OpenFiles {
    /// The file at `path`, if somebody has it open, or if it has changes to upload.
    pub fn get(&self, path: &StoragePath) -> Option<&Arc<OpenFile>> {
        self.used.get(path)
    }

    /// The files at `path`, or below it, that somebody has open, or that have changes to upload.
    pub fn at(&self, path: &StoragePath) -> Vec<(StoragePath, Arc<OpenFile>)> {
        let there = self.used.iter().filter(|(p, _)| path.contains(p));
        there.map(|(p, open)| (p.clone(), open.clone())).collect()
    }

    /// Where all files are that were at `path`, or below it, including those that are closed.
    pub fn paths_at(&self, path: &StoragePath) -> Vec<StoragePath> {
        let all = self.used.keys().chain(self.closed.keys());
        all.filter(|p| path.contains(p)).cloned().collect()
    }

    /// The file at `path`, of which `known` is known, for somebody who opens it now. If nobody had it open
    /// before, it begins with what the server has.
    pub fn open(&mut self, path: StoragePath, known: Option<Attributes>) -> Arc<OpenFile> {
        if let Some(open) = self.used.get(&path) {
            return open.clone();
        }
        let closed = self.closed.remove(&path);
        let open = match closed.and_then(|closed| closed.upgrade()) {
            Some(closed) => {
                closed.state().renew(known);
                closed
            }
            None => Arc::new(OpenFile::existing(path.clone(), known)),
        };
        self.used.insert(path, open.clone());
        open
    }

    /// Adds a file with changes to upload, where nobody has had one open yet.
    pub fn add(&mut self, path: StoragePath, open: Arc<OpenFile>) {
        self.used.insert(path, open);
    }

    /// Notes that nobody has a file open any more, and that there is nothing to upload.
    pub fn close(&mut self, open: &Arc<OpenFile>) {
        if !self.remove(open) {
            return;
        }
        let path = open.state().path.clone();
        self.closed.insert(path, Arc::downgrade(open));
        if self.closed.len() >= (self.left * 2).max(MANY) {
            self.closed.retain(|_, closed| closed.strong_count() > 0);
            self.left = self.closed.len();
        }
    }

    /// Whether a file is one that has been closed, and neither opened nor changed since.
    pub fn is_closed(&self, open: &Arc<OpenFile>) -> bool {
        let closed = self.closed.get(&open.state().path);
        closed.is_some_and(|closed| closed.as_ptr() == Arc::as_ptr(open))
    }

    /// Takes a closed file back, as it is about to be changed through a closed handle.
    pub fn take_back(&mut self, open: &Arc<OpenFile>) {
        if self.is_closed(open) {
            let path = open.state().path.clone();
            self.closed.remove(&path);
            self.used.insert(path, open.clone());
        }
    }

    /// Takes a file off the table, and says whether it was there.
    pub fn remove(&mut self, open: &Arc<OpenFile>) -> bool {
        let path = open.state().path.clone();
        let there = self.get(&path).is_some_and(|f| Arc::ptr_eq(f, open));
        if there {
            self.used.remove(&path);
        }
        there
    }

    /// Takes the file at `path` off the table, as it is not there any more, or another takes its place. Those who
    /// have it open can go on using what they changed, but that is not uploaded any more.
    pub fn let_go(&mut self, path: &StoragePath) {
        self.let_go_closed(path);
        if let Some(open) = self.used.remove(path) {
            open.state().let_go();
        }
    }

    /// The same if nobody has it open.
    pub fn let_go_closed(&mut self, path: &StoragePath) {
        let closed = self.closed.remove(path);
        if let Some(closed) = closed.and_then(|closed| closed.upgrade()) {
            closed.state().let_go();
        }
    }

    /// Notes that the server has given a file another path than it was to have.
    pub fn is_at(&mut self, open: &Arc<OpenFile>, path: &StoragePath) {
        if open.state().path == *path {
            return;
        }
        if self.remove(open) {
            self.let_go_closed(path);
            let place = self.used.entry(path.clone());
            place.or_insert_with(|| open.clone());
        }
        open.state().path = path.clone();
    }

    /// Has those who have the file at `from` open go on with it at `to`. What else there is to note about it is
    /// up to `note`.
    pub fn follow(&mut self, from: &StoragePath, to: &StoragePath, note: impl FnOnce(&mut State)) {
        if let Some(open) = self.used.remove(from) {
            let mut state = open.state();
            state.path = to.clone();
            note(&mut state);
            state.write_down();
            drop(state);
            self.let_go(to);
            self.used.insert(to.clone(), open);
        } else if let Some(closed) = self.closed.remove(from).and_then(|c| c.upgrade()) {
            let mut state = closed.state();
            state.path = to.clone();
            if !state.is_gone() {
                state.renew(None); // as what it has is of the version that was at the old path
            }
            drop(state);
            self.let_go(to);
            self.closed.insert(to.clone(), Arc::downgrade(&closed));
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn closed_files_that_nobody_needs_are_cleared_out() {
        let mut files = OpenFiles::default();
        let mut open = |i: usize| {
            let path = StoragePath::parse(&format!("/{i}")).unwrap();
            let open = files.open(path, None);
            files.close(&open);
            (open, files.closed.len())
        };
        let kept: Vec<_> = (0..MANY).map(&mut open).collect();
        assert_eq!(kept.last().map(|(_, closed)| *closed), Some(MANY));
        let most = (MANY..MANY * 20).map(|i| open(i).1).max().unwrap();
        assert!(most < MANY * 3, "{most}");
        for (open, _) in kept {
            assert!(files.is_closed(&open));
        }
    }
}
