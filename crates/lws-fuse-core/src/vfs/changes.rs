//! Which bytes of a file have been changed here, and which of them are here at all.
//!
//! The server may take just those that have changed, instead of the whole file. So what is not among them has to be
//! the same on the server, and in the same place. Where that is not certain, a byte counts as changed, which does no
//! harm.
//!
//! For those that are missing here, it is the other way round: what is not certain to be missing is not.

use std::collections::BTreeMap;

/// Unchanged bytes between two changes are not worth mentioning if there are no more of them than this.
const GAP: u64 = 16;
/// The most parts to remember. With more, those that are closest to each other become one.
const MOST: usize = 16 * 1024;
/// How much has to be saved by sending only what has changed, or else the whole file is sent.
const WORTH: u64 = 64 * 1024;

/// Parts of a file, in order and apart from each other: where each begins, and where it ends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(super) struct Parts {
    ends: BTreeMap<u64, u64>,
    /// Parts that are no farther apart than this are one.
    gap: u64,
}

impl Default for Parts {
    /// No part of it.
    fn default() -> Self {
        Self {
            ends: BTreeMap::new(),
            gap: GAP,
        }
    }
}

/// Exactly these, even if they are next to each other.
impl FromIterator<(u64, u64)> for Parts {
    fn from_iter<I: IntoIterator<Item = (u64, u64)>>(parts: I) -> Self {
        let parts = parts.into_iter().filter(|(from, to)| from < to);
        Self {
            ends: parts.collect(),
            gap: GAP,
        }
    }
}

impl Parts {
    /// All of the file, however long it is.
    pub fn everything() -> Self {
        Self::from_iter([(0, u64::MAX)])
    }

    pub fn is_empty(&self) -> bool {
        self.ends.is_empty()
    }

    /// How many there are.
    pub fn number(&self) -> usize {
        self.ends.len()
    }

    /// Takes out exactly the bytes from `from` up to `to`.
    pub fn remove(&mut self, from: u64, to: u64) {
        if from >= to {
            return;
        }
        while let Some((&start, &end)) = self.ends.range(..to).next_back() {
            if end <= from {
                break;
            }
            self.ends.remove(&start);
            if to < end {
                self.ends.insert(to, end);
            }
            if start < from {
                self.ends.insert(start, from);
            }
        }
    }

    /// What there is of them from `from` up to `to`.
    pub fn between(&self, from: u64, to: u64) -> impl Iterator<Item = (u64, u64)> {
        // The last one that begins before can reach into it.
        let before = self.ends.range(..from).next_back();
        let first = before.map_or(from, |(&start, _)| start);
        let there = self.ends.range(first..to.max(first));
        let there = there.map(move |(&start, &end)| (start.max(from), end.min(to)));
        there.filter(|(from, to)| from < to)
    }

    /// Everything in the first `length` bytes but them.
    pub fn others(&self, length: u64) -> Vec<(u64, u64)> {
        let (mut others, mut at) = (Vec::new(), 0);
        for (from, to) in self.within(length).chain([(length, length)]) {
            if at < from {
                others.push((at, from));
            }
            at = to;
        }
        others
    }

    fn add(&mut self, mut from: u64, mut to: u64) {
        if from >= to {
            return;
        }
        // Those that begin before its end, or soon after, from the last of them on.
        let near = to.saturating_add(self.gap);
        while let Some((&start, &end)) = self.ends.range(..=near).next_back() {
            if end.saturating_add(self.gap) < from {
                break;
            }
            (from, to) = (from.min(start), to.max(end));
            self.ends.remove(&start);
        }
        self.ends.insert(from, to);
        while self.ends.len() > MOST {
            self.gap *= 4;
            for (from, to) in std::mem::take(&mut self.ends) {
                match self.ends.last_entry() {
                    Some(mut last) if last.get().saturating_add(self.gap) >= from => {
                        last.insert(to);
                    }
                    _ => drop(self.ends.insert(from, to)),
                }
            }
        }
    }

    /// Those in the first `length` bytes.
    pub fn within(&self, length: u64) -> impl Iterator<Item = (u64, u64)> {
        let before = self.ends.range(..length);
        before.map(move |(&from, &to)| (from, to.min(length)))
    }

    /// Whether it is worth it to send only these parts of a file of this `length`. The server has to read and
    /// write all of it all the same.
    pub fn are_worth_it(&self, length: u64) -> bool {
        let changed: u64 = self.within(length).map(|(from, to)| to - from).sum();
        let saved = length - changed;
        saved >= WORTH && saved >= length / 4
    }
}

/// What can differ in a file from the version that the server has.
#[derive(Debug)]
pub(super) struct Changes {
    all: Parts,
    /// Those of them that are from after the first so many changes.
    later: (u64, Parts),
}

impl Changes {
    /// Of a file that is not known to have anything in common with the one on the server.
    pub fn everything() -> Self {
        Self {
            all: Parts::everything(),
            later: (0, Parts::default()),
        }
    }

    /// The same, but of these it is known that they are as on the server.
    pub fn everything_but(unchanged: &Parts) -> Self {
        let mut changes = Self::everything();
        for (from, to) in unchanged.within(u64::MAX) {
            changes.all.remove(from, to);
        }
        changes
    }

    /// Of a file that is as the server has it.
    pub fn nothing() -> Self {
        Self {
            all: Parts::default(),
            later: (0, Parts::default()),
        }
    }

    pub fn all(&self) -> &Parts {
        &self.all
    }

    /// The bytes from `from` up to `to` are to be changed. What a file grows by counts as changed, or else it
    /// could be taken for what had been there before the file was cut off.
    pub fn add(&mut self, from: u64, to: u64) {
        self.all.add(from, to);
        self.later.1.add(from, to);
    }

    /// The first `made` changes may be uploaded soon, and those that follow only with the next upload.
    pub fn begin(&mut self, made: u64) {
        self.later = (made, Parts::default());
    }

    /// The server has the first `uploaded` of the `made` changes now.
    pub fn are_uploaded(&mut self, uploaded: u64, made: u64) {
        if uploaded >= made {
            *self = Self::nothing();
        } else if uploaded >= self.later.0 {
            self.all = self.later.1.clone();
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn parts(added: &[(u64, u64)]) -> Parts {
        let mut parts = Parts::default();
        for &(from, to) in added {
            parts.add(from, to);
        }
        parts
    }

    fn all(parts: &Parts) -> Vec<(u64, u64)> {
        parts.within(u64::MAX).collect()
    }

    #[test]
    fn what_touches_or_nearly_does_is_one_part() {
        for (added, expected) in [
            (&[(100, 200), (200, 300)][..], &[(100, 300)][..]),
            (&[(100, 200), (216, 300)], &[(100, 300)]),
            (&[(100, 200), (217, 300)], &[(100, 200), (217, 300)]),
            (&[(216, 300), (100, 200)], &[(100, 300)]),
            (&[(217, 300), (100, 200)], &[(100, 200), (217, 300)]),
            (&[(100, 200), (120, 130)], &[(100, 200)]),
            (&[(120, 130), (100, 200)], &[(100, 200)]),
            (&[(100, 200), (150, 250)], &[(100, 250)]),
            (
                &[(0, 10), (100, 110), (200, 210), (90, 205)],
                &[(0, 10), (90, 210)],
            ),
            (&[(5, 5), (9, 7)], &[]),
        ] {
            assert_eq!(all(&parts(added)), expected, "{added:?}");
        }
    }

    #[test]
    fn parts_end_with_the_file() {
        let parts = parts(&[(10, 20), (100, 200)]);
        for (length, expected) in [
            (10, &[][..]),
            (11, &[(10, 11)]),
            (100, &[(10, 20)]),
            (150, &[(10, 20), (100, 150)]),
        ] {
            let found: Vec<_> = parts.within(length).collect();
            assert_eq!(found, expected, "{length}");
        }
        let everything: Vec<_> = Parts::everything().within(7).collect();
        assert_eq!(everything, [(0, 7)]);
    }

    #[test]
    fn exactly_what_is_taken_out_is_not_there_any_more() {
        let before = || Parts::from_iter([(10, 20), (20, 30), (40, 50)]);
        for (taken, expected) in [
            ((0, 10), &[(10, 20), (20, 30), (40, 50)][..]),
            ((0, 11), &[(11, 20), (20, 30), (40, 50)]),
            ((12, 13), &[(10, 12), (13, 20), (20, 30), (40, 50)]),
            ((10, 20), &[(20, 30), (40, 50)]),
            ((15, 45), &[(10, 15), (45, 50)]),
            ((30, 40), &[(10, 20), (20, 30), (40, 50)]),
            ((49, 99), &[(10, 20), (20, 30), (40, 49)]),
            ((0, u64::MAX), &[]),
            ((15, 15), &[(10, 20), (20, 30), (40, 50)]),
            ((15, 12), &[(10, 20), (20, 30), (40, 50)]),
        ] {
            let mut parts = before();
            parts.remove(taken.0, taken.1);
            assert_eq!(all(&parts), expected, "{taken:?}");
        }
    }

    #[test]
    fn parts_and_the_others_make_the_whole() {
        let parts = Parts::from_iter([(0, 5), (10, 20), (30, 40)]);
        for (length, expected) in [
            (0, &[][..]),
            (5, &[]),
            (7, &[(5, 7)]),
            (15, &[(5, 10)]),
            (30, &[(5, 10), (20, 30)]),
            (50, &[(5, 10), (20, 30), (40, 50)]),
        ] {
            assert_eq!(parts.others(length), expected, "{length}");
        }
        assert_eq!(Parts::default().others(9), [(0, 9)]);
        assert_eq!(Parts::everything().others(9), []);
    }

    #[test]
    fn parts_are_found_where_somebody_looks_for_them() {
        let parts = Parts::from_iter([(10, 20), (30, 40)]);
        for (looked, expected) in [
            ((0, 10), &[][..]),
            ((0, 11), &[(10, 11)]),
            ((12, 15), &[(12, 15)]),
            ((19, 31), &[(19, 20), (30, 31)]),
            ((20, 30), &[]),
            ((0, 99), &[(10, 20), (30, 40)]),
            ((40, 99), &[]),
            ((15, 15), &[]),
            ((15, 12), &[]),
        ] {
            let found: Vec<_> = parts.between(looked.0, looked.1).collect();
            assert_eq!(found, expected, "{looked:?}");
        }
    }

    #[test]
    fn what_is_missing_has_not_changed() {
        let changes = Changes::everything_but(&Parts::from_iter([(5, 10), (12, 20)]));
        assert_eq!(all(changes.all()), [(0, 5), (10, 12), (20, u64::MAX)]);
    }

    /// Nothing that was changed may be forgotten, however many places it is in.
    #[test]
    fn many_small_changes_become_fewer_larger_ones() {
        let most = MOST as u64;
        // As soon as there are too many, and after some more, which can be in between.
        for number in [most + 1, most * 3] {
            let mut parts = Parts::default();
            let places = (0..number).map(|i| i * 7919 % (most * 3) * 100);
            for from in places.clone() {
                parts.add(from, from + 1);
                assert!(parts.ends.len() <= MOST);
            }
            for from in places {
                let (_, &to) = parts.ends.range(..=from).next_back().unwrap();
                assert!(to > from, "{from} of {number}");
            }
            let found = all(&parts);
            assert!(found.windows(2).all(|two| two[0].1 < two[1].0));
        }
    }

    #[test]
    fn only_a_large_saving_is_worth_it() {
        const MIB: u64 = 1 << 20;
        for (changed, length, expected) in [
            (1, MIB, true),
            (MIB / 4 * 3, MIB, true),
            (MIB / 4 * 3 + 1, MIB, false),
            (1, WORTH, false),
            (1, WORTH + 1, true),
            (0, 0, false),
        ] {
            let parts = parts(&[(0, changed)]);
            assert_eq!(parts.are_worth_it(length), expected, "{changed}/{length}");
        }
        assert!(!Parts::everything().are_worth_it(100 * MIB));
    }

    #[test]
    fn what_was_changed_during_an_upload_is_left_after_it() {
        let mut changes = Changes::nothing();
        changes.add(0, 10);
        changes.add(100, 110);
        changes.begin(2);
        changes.add(500, 510);
        assert_eq!(all(changes.all()), [(0, 10), (100, 110), (500, 510)]);
        changes.are_uploaded(1, 3);
        assert_eq!(all(changes.all()).len(), 3, "not known which it was");
        changes.are_uploaded(2, 3);
        assert_eq!(all(changes.all()), [(500, 510)]);
        changes.are_uploaded(3, 3);
        assert_eq!(all(changes.all()), []);
        changes.add(7, 8);
        assert_eq!(all(changes.all()), [(7, 8)]);
    }
}
