//! When a table has to be looked through (+ciris leviculum#48).
//!
//! The transport asks after every packet when it wants to be woken up, and
//! every timer looks for what has run out. Both used to look at every entry of
//! every table. With 30 000 paths that took longer than the packet did, and a
//! stranger who sends a link request now and then, each running out in its own
//! millisecond, took two thirds of a relay's time.

use alloc::collections::{BTreeMap, BTreeSet};
use alloc::vec::Vec;
use core::cell::{Cell, RefCell};

use crate::heap_census::{btree_map_bytes, btree_set_bytes, vec_bytes};

/// Up to when no entry of a table runs out.
///
/// An entry says when it comes how long it stays, and a look at them all says
/// it anew. An entry that has gone or stays longer by now is not taken back.
/// The time can be too early then, which costs a look, but not too late.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(crate) struct Due(u64);

impl Due {
    pub(crate) const NEVER: Self = Self(u64::MAX);
    /// Something changed that may be any time.
    pub(crate) const UNKNOWN: Self = Self(0);

    /// An entry that stays until `at_ms` is among them.
    pub(crate) fn note(&mut self, at_ms: u64) {
        self.0 = self.0.min(at_ms);
    }

    /// Whether an entry that stays until its time may have run out.
    pub(crate) fn has_passed(self, now_ms: u64) -> bool {
        now_ms > self.0
    }

    /// Whether what waits for its time may have to be done.
    pub(crate) fn has_come(self, now_ms: u64) -> bool {
        now_ms >= self.0
    }

    pub(crate) fn time(self) -> Option<u64> {
        (self != Self::NEVER).then_some(self.0)
    }
}

/// How long to wait after a look at `entries` entries before the next one, so
/// that looking takes a small share of the time however many there are. No
/// longer than a second, and with a few entries not at all.
pub(crate) fn pause_after_ms(entries: usize) -> u64 {
    const ENTRIES_A_MS: u64 = 16;
    (entries as u64 / ENTRIES_A_MS).min(crate::constants::MS_PER_SECOND)
}

struct Held<V> {
    value: V,
    /// Its place in `Times::order`, if it has one.
    at_ms: Cell<Option<u64>>,
    /// Whether it is in `Times::changed`.
    changed: Cell<bool>,
}

struct Times<K> {
    order: BTreeSet<(u64, K)>,
    changed: Vec<K>,
}

/// A map that knows which of its entries needs looking after first.
///
/// What tells an entry's time is up to the caller, always the same rule. An
/// entry is asked when it may have changed, and nobody has to say that it did:
/// [`Self::get_mut`] is the only way to change one.
pub(crate) struct DueMap<K, V> {
    all: BTreeMap<K, Held<V>>,
    times: RefCell<Times<K>>,
    /// Entries asked for their time.
    #[cfg(test)]
    pub(crate) asked: Cell<usize>,
}

impl<K: Copy + Ord, V> DueMap<K, V> {
    pub(crate) fn new() -> Self {
        let times = Times {
            order: BTreeSet::new(),
            changed: Vec::new(),
        };
        Self {
            all: BTreeMap::new(),
            times: RefCell::new(times),
            #[cfg(test)]
            asked: Cell::new(0),
        }
    }

    pub(crate) fn len(&self) -> usize {
        self.all.len()
    }

    #[cfg(test)]
    pub(crate) fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub(crate) fn contains_key(&self, key: &K) -> bool {
        self.all.contains_key(key)
    }

    pub(crate) fn get(&self, key: &K) -> Option<&V> {
        self.all.get(key).map(|held| &held.value)
    }

    pub(crate) fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let held = self.all.get_mut(key)?;
        if !held.changed.replace(true) {
            self.times.get_mut().changed.push(*key);
        }
        Some(&mut held.value)
    }

    pub(crate) fn insert(&mut self, key: K, value: V) -> Option<V> {
        let before = self.remove(&key);
        let held = Held {
            value,
            at_ms: Cell::new(None),
            changed: Cell::new(true),
        };
        self.all.insert(key, held);
        self.times.get_mut().changed.push(key);
        before
    }

    pub(crate) fn remove(&mut self, key: &K) -> Option<V> {
        let held = self.all.remove(key)?;
        if let Some(at_ms) = held.at_ms.get() {
            self.times.get_mut().order.remove(&(at_ms, *key));
        }
        Some(held.value)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.all.iter().map(|(key, held)| (key, &held.value))
    }

    pub(crate) fn keys(&self) -> impl Iterator<Item = &K> {
        self.all.keys()
    }

    pub(crate) fn values(&self) -> impl Iterator<Item = &V> {
        self.all.values().map(|held| &held.value)
    }

    /// The bytes held from the allocator, without what the entries hold.
    pub(crate) fn heap_bytes(&self) -> usize {
        let times = self.times.borrow();
        btree_map_bytes(&self.all) + btree_set_bytes(&times.order) + vec_bytes(&times.changed)
    }

    /// When the first entry needs looking after, going by `time_of`.
    pub(crate) fn next_due(&self, now_ms: u64, time_of: impl Fn(&V) -> Option<u64>) -> Option<u64> {
        let times = &mut *self.times.borrow_mut();
        self.ask_the_changed(times, &time_of);
        // The time may be one from now on, so whoever's has come is asked
        // again.
        while let Some(&(at_ms, key)) = times.order.first() {
            if at_ms > now_ms || self.ask(times, &key, &time_of) == Some(at_ms) {
                return Some(at_ms);
            }
        }
        None
    }

    /// The entries whose time has come, by key.
    pub(crate) fn due(&self, now_ms: u64, time_of: impl Fn(&V) -> Option<u64>) -> Vec<K> {
        let times = &mut *self.times.borrow_mut();
        self.ask_the_changed(times, &time_of);
        let come = times.order.iter().take_while(|(at_ms, _)| *at_ms <= now_ms);
        let mut due: Vec<K> = come.map(|(_, key)| *key).collect();
        due.sort_unstable();
        due
    }

    fn ask_the_changed(&self, times: &mut Times<K>, time_of: &impl Fn(&V) -> Option<u64>) {
        for key in core::mem::take(&mut times.changed) {
            self.ask(times, &key, time_of);
        }
    }

    /// Ask an entry for its time and move it to its place.
    fn ask(
        &self,
        times: &mut Times<K>,
        key: &K,
        time_of: &impl Fn(&V) -> Option<u64>,
    ) -> Option<u64> {
        #[cfg(test)]
        self.asked.set(self.asked.get() + 1);
        let held = self.all.get(key)?;
        held.changed.set(false);
        let at_ms = time_of(&held.value);
        let before = held.at_ms.replace(at_ms);
        if before != at_ms {
            if let Some(before) = before {
                times.order.remove(&(before, *key));
            }
            if let Some(at_ms) = at_ms {
                times.order.insert((at_ms, *key));
            }
        }
        at_ms
    }
}

impl<K: Copy + Ord, V> core::ops::Index<&K> for DueMap<K, V> {
    type Output = V;

    fn index(&self, key: &K) -> &V {
        self.get(key).expect("no entry found for key")
    }
}

#[cfg(test)]
mod tests {
    use proptest::prelude::*;

    use super::*;

    #[test]
    fn the_first_to_run_out_is_the_time() {
        let mut due = Due::NEVER;
        assert_eq!(due.time(), None);
        assert!(!due.has_passed(u64::MAX) && !due.has_come(u64::MAX - 1));
        due.note(500);
        due.note(700);
        assert_eq!(due.time(), Some(500));
        assert!(due.has_come(500) && !due.has_passed(500) && due.has_passed(501));
        assert!(Due::UNKNOWN.has_come(0));
    }

    #[test]
    fn a_large_table_is_looked_through_once_a_second() {
        let pauses = [0, 15, 16, 1_000, 16_000, 100_000].map(pause_after_ms);
        assert_eq!(pauses, [0, 0, 1, 62, 1_000, 1_000]);
    }
    /// An entry that wants looking after at a time, or so long from now on.
    #[derive(Clone, Copy, Debug)]
    enum Wants {
        At(u64),
        In(u64),
        Nothing,
    }

    impl Wants {
        fn time(self, now: u64) -> Option<u64> {
            match self {
                Self::At(at) => Some(at),
                Self::In(ms) => Some(now + ms),
                Self::Nothing => None,
            }
        }
    }

    #[derive(Clone, Debug)]
    enum Op {
        Insert(u8, Wants),
        Change(u8, Wants),
        Remove(u8),
        Pass(u64),
        Next,
        Due,
    }

    fn wants() -> impl Strategy<Value = Wants> {
        prop_oneof![
            3 => (0u64..200).prop_map(Wants::At),
            2 => (1u64..50).prop_map(Wants::In),
            1 => Just(Wants::Nothing),
        ]
    }

    fn op() -> impl Strategy<Value = Op> {
        prop_oneof![
            (0u8..12, wants()).prop_map(|(key, wants)| Op::Insert(key, wants)),
            (0u8..12, wants()).prop_map(|(key, wants)| Op::Change(key, wants)),
            (0u8..12).prop_map(Op::Remove),
            (0u64..40).prop_map(Op::Pass),
            Just(Op::Next),
            Just(Op::Due),
        ]
    }

    proptest! {
        /// Against a walk over all entries. One that wants something from now
        /// on has the time of the last question, which is not later.
        #[test]
        fn the_map_finds_whom_a_walk_finds(ops in proptest::collection::vec(op(), 1..80)) {
            let mut map: DueMap<u8, Wants> = DueMap::new();
            let mut model: BTreeMap<u8, Wants> = BTreeMap::new();
            let mut now = 0;
            for op in ops {
                match op {
                    Op::Insert(key, wants) => {
                        let before = map.insert(key, wants).is_some();
                        prop_assert_eq!(before, model.insert(key, wants).is_some());
                    }
                    Op::Change(key, wants) => {
                        let held = map.get_mut(&key).map(|held| *held = wants).is_some();
                        prop_assert_eq!(held, model.contains_key(&key));
                        if held {
                            model.insert(key, wants);
                        }
                    }
                    Op::Remove(key) => {
                        prop_assert_eq!(map.remove(&key).is_some(), model.remove(&key).is_some());
                    }
                    Op::Pass(ms) => now += ms,
                    Op::Next => {
                        let next = map.next_due(now, |wants| wants.time(now));
                        let first = model.values().filter_map(|wants| wants.time(now)).min();
                        prop_assert_eq!(next.is_some(), first.is_some());
                        prop_assert!(next <= first);
                        let fixed = |wants: &&Wants| !matches!(wants, Wants::In(_));
                        let fixed = model.values().filter(fixed);
                        let fixed = fixed.filter_map(|wants| wants.time(now)).min();
                        if next.is_some_and(|next| next <= now) {
                            prop_assert_eq!(next, fixed, "one from now on has not come");
                        }
                    }
                    Op::Due => {
                        let due = map.due(now, |wants| wants.time(now));
                        for (key, wants) in &model {
                            match wants {
                                Wants::At(at) => prop_assert_eq!(due.contains(key), *at <= now),
                                Wants::In(_) => {}
                                Wants::Nothing => prop_assert!(!due.contains(key)),
                            }
                        }
                        prop_assert!(due.is_sorted());
                        prop_assert!(due.iter().all(|key| model.contains_key(key)));
                    }
                }
                prop_assert_eq!(map.len(), model.len());
                prop_assert!(map.keys().eq(model.keys()));
                prop_assert!(map.times.borrow().order.len() <= map.len());
            }
        }
    }

    /// Only what changed is asked, and what has come.
    #[test]
    fn those_that_stay_as_they_are_are_not_asked() {
        let mut map: DueMap<u32, u64> = DueMap::new();
        for key in 0..1_000 {
            map.insert(key, 5_000 + u64::from(key));
        }
        let next = |map: &DueMap<u32, u64>, now| map.next_due(now, |at| Some(*at));
        assert_eq!(next(&map, 0), Some(5_000));
        assert_eq!(map.asked.take(), 1_000);
        for turn in 0..100 {
            *map.get_mut(&700).unwrap() = 9_000 + turn;
            *map.get_mut(&700).unwrap() += 1;
            assert_eq!(next(&map, turn), Some(5_000));
        }
        assert_eq!(map.asked.take(), 100);
        assert_eq!(map.due(5_002, |at| Some(*at)), [0, 1, 2]);
        assert_eq!(map.asked.take(), 0);
        assert_eq!(next(&map, 5_002), Some(5_000), "it is still due");
        assert_eq!(map.asked.take(), 1);
    }
}
