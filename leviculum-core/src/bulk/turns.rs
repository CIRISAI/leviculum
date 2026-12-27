//! Whose turn it is among the streams of one priority.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};

/// The streams of one priority that have something to send. Each has a place
/// in line, or shares one with the others of its group: that comes round as
/// often as any, and the oldest stream of the group takes it.
#[derive(Debug, Default)]
pub(super) struct Turns {
    line: VecDeque<Place>,
    /// When the first one came into an empty line.
    since: u64,
    /// Since then one of them was late.
    late: bool,
    /// The streams behind each group's place; at least one.
    groups: BTreeMap<u64, BTreeSet<u64>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Place {
    Stream(u64),
    Group(u64),
}

impl Turns {
    pub(super) fn is_empty(&self) -> bool {
        self.line.is_empty()
    }

    /// Since when there has always been somebody in line.
    pub(super) fn since(&self) -> Option<u64> {
        (!self.is_empty()).then_some(self.since)
    }

    /// One of them did not get out in time.
    pub(super) fn note_late(&mut self) {
        self.late = true;
    }

    /// Whether more waits than gets out in time: one was late since the line
    /// was last empty, and somebody is behind the one whose turn it is.
    pub(super) fn is_late(&self) -> bool {
        self.late && (self.line.len() > 1 || self.groups.values().any(|streams| streams.len() > 1))
    }

    /// Put stream `id`, which is not there, in line.
    pub(super) fn add(&mut self, id: u64, group: Option<u64>, now: u64) {
        if self.is_empty() {
            self.since = now;
            self.late = false;
        }
        let Some(group) = group else {
            self.line.push_back(Place::Stream(id));
            return;
        };
        let streams = self.groups.entry(group).or_default();
        if streams.is_empty() {
            self.line.push_back(Place::Group(group));
        }
        streams.insert(id);
    }

    /// Take stream `id` out of the line.
    pub(super) fn remove(&mut self, id: u64, group: Option<u64>) {
        let place = group.map_or(Place::Stream(id), Place::Group);
        if self.leave(id, place) {
            self.line.retain(|p| *p != place);
        }
    }

    /// The stream whose turn it is. They are numbered in the order in which
    /// they were opened.
    pub(super) fn first(&self) -> Option<u64> {
        match self.line.front()? {
            Place::Stream(id) => Some(*id),
            Place::Group(group) => self.groups.get(group)?.first().copied(),
        }
    }

    /// Take the stream whose turn it is out of the line.
    pub(super) fn remove_first(&mut self) {
        let (Some(id), Some(place)) = (self.first(), self.line.front().copied()) else {
            return;
        };
        if self.leave(id, place) {
            self.line.pop_front();
        }
    }

    /// The first in line has had its turn.
    pub(super) fn pass(&mut self) {
        if !self.line.is_empty() {
            self.line.rotate_left(1);
        }
    }

    /// Stream `id` leaves its place. Whether nobody has that any more.
    fn leave(&mut self, id: u64, place: Place) -> bool {
        let Place::Group(group) = place else {
            return true;
        };
        let Some(streams) = self.groups.get_mut(&group) else {
            return false;
        };
        streams.remove(&id);
        let empty = streams.is_empty();
        if empty {
            self.groups.remove(&group);
        }
        empty
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::vec::Vec;

    fn turns(t: &mut Turns, n: usize) -> Vec<u64> {
        let turn = |_| {
            let id = t.first().unwrap();
            t.pass();
            id
        };
        (0..n).map(turn).collect()
    }

    #[test]
    fn a_group_shares_a_place_and_its_oldest_goes_first() {
        let mut t = Turns::default();
        t.add(8, Some(1), 5);
        t.add(2, None, 6);
        t.add(4, Some(1), 7);
        t.add(6, Some(2), 8);
        assert_eq!(turns(&mut t, 6), [4, 2, 6, 4, 2, 6]);
        t.remove_first();
        assert_eq!(turns(&mut t, 6), [8, 2, 6, 8, 2, 6]);
        // One in the middle, and one that is not there.
        t.remove(2, None);
        t.remove(2, None);
        t.remove(10, Some(1));
        t.remove(10, Some(9));
        assert_eq!(turns(&mut t, 4), [8, 6, 8, 6]);
        t.remove(8, Some(1));
        assert_eq!(t.since(), Some(5));
        t.remove_first();
        assert!(t.is_empty() && t.groups.is_empty());
        assert_eq!(t.since(), None);
        assert_eq!(t.first(), None);
        t.remove_first();
        t.pass();
    }

    #[test]
    fn it_is_late_while_somebody_waits_behind() {
        let mut t = Turns::default();
        t.add(2, Some(1), 5);
        t.note_late();
        assert!(!t.is_late());
        t.add(4, Some(1), 6);
        assert!(t.is_late());
        t.remove_first();
        assert!(!t.is_late());
        t.add(6, None, 7);
        assert!(t.is_late());
        // Everybody got out, and it begins anew.
        t.remove_first();
        t.remove_first();
        t.add(8, None, 8);
        t.add(10, None, 9);
        assert!(!t.is_late());
    }
}
