//! A bounded map whose entries also run out of time (+ciris leviculum#124).

use alloc::vec::Vec;
use core::hash::Hash;

use super::table::{Reinsert, Stay, Table, WhenFull};

/// Map held to a number of entries, each of which stays for a fixed time.
///
/// Every entry gets the same time, so they expire in the order they came:
/// finding the expired ones means looking at the oldest, and nothing ever
/// walks the map.
///
/// The map has no clock. The caller says what time it is, in the unit it gave
/// the time to live in, and best from a clock that is never set back: if that
/// happens, entries stay longer than they should. None goes early.
///
/// ```
/// use leviculum_core::bounded_map::ExpiringMap;
///
/// // Requests waiting for an answer, for 15 seconds at most.
/// let mut waiting = ExpiringMap::new(1024, 15_000);
/// waiting.insert("ping", 1, 1_000);
/// waiting.insert("pong", 2, 4_000);
/// assert_eq!(waiting.next_expiry(), Some(16_000)); // when to look again
///
/// assert_eq!(waiting.take(&"pong", 5_000), Some(2)); // answered in time
/// assert_eq!(waiting.get(&"ping", 16_000), None); // too late
/// let timed_out: Vec<_> = waiting.expire(16_000).collect();
/// assert_eq!(timed_out, [("ping", 1)]);
/// ```
///
/// An entry that has expired is no longer there for anyone who asks for it. It
/// stays in memory, and counts in [`Self::len`], until [`Self::expire`] hands
/// it out, an insert needs its place, or it is removed.
///
/// [`Self::pin`] keeps an entry for as long as it takes: it neither expires
/// nor makes room for another.
pub struct ExpiringMap<K, V> {
    table: Table<K, V, u64>,
    ttl: u64,
}

impl<K, V> ExpiringMap<K, V> {
    /// A map that holds at most `capacity` entries, and each of them for `ttl`.
    /// A `capacity` of 0 is raised to 1.
    pub fn new(capacity: usize, ttl: u64) -> Self {
        Self {
            table: Table::new(capacity),
            ttl,
        }
    }

    /// Choose what an insert does to an entry that is already there:
    /// [`Reinsert::Refresh`] gives it its full time again,
    /// [`Reinsert::KeepPosition`] lets it expire when it would have anyway.
    pub fn on_reinsert(mut self, rule: Reinsert) -> Self {
        self.table.reinsert = rule;
        self
    }

    /// Choose what an insert does when there is no room for another entry. One
    /// that has expired makes room under either rule.
    pub fn when_full(mut self, rule: WhenFull) -> Self {
        self.table.when_full = rule;
        self
    }

    /// Limit what the entries weigh together, beside their number. See
    /// [`BoundedMap::max_weight`](super::BoundedMap::max_weight).
    pub fn max_weight(mut self, max: usize, weigh: fn(&K, &V) -> usize) -> Self {
        self.table.limit_weight(max, weigh);
        self
    }

    pub fn capacity(&self) -> usize {
        self.table.capacity
    }

    /// The entries held, with those that have expired and are still here.
    pub fn len(&self) -> usize {
        self.table.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// What the entries weigh together. 0 without a [`Self::max_weight`].
    pub fn weight(&self) -> usize {
        self.table.entries.weight()
    }

    /// The bytes this map holds from the allocator, on top of what its keys
    /// and values own themselves.
    pub fn heap_bytes(&self) -> usize {
        self.table.entries.heap_bytes()
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }

    /// Every entry held, expired or not: first the pinned ones, in no
    /// particular order, then the others from the oldest on.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table.iter()
    }

    /// When the next entry expires, which is when to call [`Self::expire`].
    /// `None` if no entry ever will.
    pub fn next_expiry(&self) -> Option<u64> {
        let entries = &self.table.entries;
        let next = entries.oldest().map(|at| entries.deadline(at));
        next.filter(|&at| at != u64::MAX)
    }

    /// From `now` on for the time to live.
    fn stay(&self, now: u64) -> Stay<u64> {
        self.stay_until(now, now.saturating_add(self.ttl))
    }

    /// Never shorter than an entry that came earlier, even if the caller's
    /// clock has been set back: the order is the order they expire in.
    fn stay_until(&self, now: u64, until: u64) -> Stay<u64> {
        let latest = self.table.entries.latest_deadline().unwrap_or(0);
        Stay {
            from: now,
            until: until.max(latest),
        }
    }
}

impl<K: Hash + Eq, V> ExpiringMap<K, V> {
    /// The slot of an entry that has not expired.
    fn live(&self, key: &K, now: u64) -> Option<usize> {
        let entries = &self.table.entries;
        entries
            .find(key)
            .filter(|&at| !entries.has_expired(at, now))
    }

    pub fn contains_key(&self, key: &K, now: u64) -> bool {
        self.live(key, now).is_some()
    }

    pub fn get(&self, key: &K, now: u64) -> Option<&V> {
        let at = self.live(key, now)?;
        Some(self.table.entries.value(at))
    }

    pub fn get_mut(&mut self, key: &K, now: u64) -> Option<&mut V> {
        let at = self.live(key, now)?;
        Some(self.table.entries.value_mut(at))
    }

    /// Insert, and return the pair that had to make way, if any: the oldest
    /// entry, or the new one itself if none may go for it, because the map
    /// refuses ([`WhenFull::Refuse`]) or they are all pinned. An entry that has
    /// expired is the first to go, and one under the same key always goes.
    ///
    /// Where a [`Self::max_weight`] makes more than one entry go, this returns
    /// the last of them. [`Self::try_insert`] returns all.
    pub fn insert(&mut self, key: K, value: V, now: u64) -> Option<(K, V)> {
        self.table.insert(key, value, self.stay(now), |_, _| None)
    }

    /// Insert, and learn everything that came of it: the entries that had to
    /// go, or the new pair itself if there is no room for it. A pair that is
    /// turned away changes nothing.
    pub fn try_insert(&mut self, key: K, value: V, now: u64) -> Result<Vec<(K, V)>, (K, V)> {
        self.insert_with_cap(key, value, self.capacity(), now)
    }

    /// Insert as if the map held only `cap` entries. See
    /// [`BoundedMap::insert_with_cap`](super::BoundedMap::insert_with_cap).
    pub fn insert_with_cap(
        &mut self,
        key: K,
        value: V,
        cap: usize,
        now: u64,
    ) -> Result<Vec<(K, V)>, (K, V)> {
        self.table.try_insert(key, value, cap, self.stay(now))
    }

    /// Insert only when there is no entry under the key, or only one that has
    /// expired. Returns `true` when the entry was created.
    ///
    /// ```
    /// use leviculum_core::bounded_map::ExpiringMap;
    ///
    /// // Act on a message once, however often it arrives within a minute.
    /// let mut seen = ExpiringMap::new(4096, 60_000);
    /// assert!(seen.insert_if_absent([7; 16], (), 0));
    /// assert!(!seen.insert_if_absent([7; 16], (), 59_999));
    /// assert!(seen.insert_if_absent([7; 16], (), 60_000));
    /// ```
    pub fn insert_if_absent(&mut self, key: K, value: V, now: u64) -> bool {
        let until = now.saturating_add(self.ttl);
        !self.contains_key(&key, now) && self.insert_until(key, value, now, until)
    }

    /// Insert with a deadline of its own. Returns whether there was room.
    pub(super) fn insert_until(&mut self, key: K, value: V, now: u64, until: u64) -> bool {
        let (capacity, stay) = (self.table.capacity, self.stay_until(now, until));
        self.table
            .admit(key, value, capacity, stay, |_, _| None, drop)
            .is_ok()
    }

    /// Change a value in place, where that can change what its entry weighs.
    /// See [`BoundedMap::update`](super::BoundedMap::update). The entry keeps
    /// its deadline.
    pub fn update(
        &mut self,
        key: &K,
        now: u64,
        change: impl FnOnce(&mut V),
    ) -> Option<Vec<(K, V)>> {
        let at = self.live(key, now)?;
        Some(self.table.update(at, now, change))
    }

    /// Use an entry up: its value, once, and not after it has expired.
    pub fn take(&mut self, key: &K, now: u64) -> Option<V> {
        let at = self.live(key, now)?;
        Some(self.table.entries.remove(at).1)
    }

    /// Remove an entry, whether it has expired or not.
    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.table.remove(key)
    }

    /// Remove the entry that would be the next to go, expired or not. A pinned
    /// one stays.
    pub fn pop_oldest(&mut self) -> Option<(K, V)> {
        let at = self.table.entries.oldest()?;
        Some(self.table.entries.remove(at))
    }

    /// Take out the entries that have expired, the oldest first. The cost is
    /// that of the entries taken, whatever else the map holds.
    ///
    /// Each one goes as the iterator reaches it. A caller that stops early
    /// finds the rest here the next time.
    pub fn expire(&mut self, now: u64) -> impl Iterator<Item = (K, V)> + '_ {
        core::iter::from_fn(move || {
            let entries = &mut self.table.entries;
            let at = entries
                .oldest()
                .filter(|&at| entries.has_expired(at, now))?;
            Some(entries.remove(at))
        })
    }

    /// Keep an entry until it is unpinned or removed. An insert under its key
    /// changes its value and leaves it pinned. `false` if there is no such
    /// entry, or only one that has expired.
    pub fn pin(&mut self, key: &K, now: u64) -> bool {
        let found = self.live(key, now);
        if let Some(at) = found {
            self.table.entries.pin(at);
        }
        found.is_some()
    }

    /// Give a pinned entry its full time from `now` on. `false` if there is no
    /// such entry, or if it is not pinned.
    pub fn unpin(&mut self, key: &K, now: u64) -> bool {
        let until = self.stay(now).until;
        let entries = &mut self.table.entries;
        let found = entries.find(key).filter(|&at| entries.is_pinned(at));
        if let Some(at) = found {
            entries.unpin(at);
            entries.set_deadline(at, until);
        }
        found.is_some()
    }

    pub fn is_pinned(&self, key: &K) -> bool {
        self.table.is_pinned(key)
    }

    /// Keep the entries `keep` accepts and drop the rest, pinned or not. It
    /// sees them in the order they lie in memory.
    pub fn retain(&mut self, keep: impl FnMut(&K, &V) -> bool) {
        self.table.entries.retain(keep);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::prelude::v1::*;

    use proptest::prelude::*;

    use super::super::model_tests::{
        assert_lists, config, one_pair, rules, weigh, Model, Pair, Rules,
    };
    use super::*;

    const KEYS: u16 = 10;

    #[derive(Debug, Clone)]
    enum Op {
        Insert(u16, u16),
        TryInsert(u16, u16),
        InsertWithCap(u16, u16, usize),
        InsertIfAbsent(u16, u16),
        Update(u16, u16),
        /// Behind the back of the weight.
        Overwrite(u16, u16),
        Take(u16),
        Remove(u16),
        PopOldest,
        /// Takes at most so many.
        Expire(usize),
        Pin(u16),
        Unpin(u16),
        /// Keeps the values that leave a remainder.
        Retain(u16),
        Clear,
        Later(u64),
        /// The caller's clock is set back.
        Earlier(u64),
    }

    fn op() -> impl Strategy<Value = Op> {
        let key = || 0..KEYS;
        let pair = || (0..KEYS, any::<u16>());
        prop_oneof![
            8 => pair().prop_map(|(k, v)| Op::Insert(k, v)),
            4 => pair().prop_map(|(k, v)| Op::TryInsert(k, v)),
            3 => (pair(), 0..10usize).prop_map(|((k, v), cap)| Op::InsertWithCap(k, v, cap)),
            3 => pair().prop_map(|(k, v)| Op::InsertIfAbsent(k, v)),
            3 => pair().prop_map(|(k, v)| Op::Update(k, v)),
            1 => pair().prop_map(|(k, v)| Op::Overwrite(k, v)),
            1 => key().prop_map(Op::Take),
            1 => key().prop_map(Op::Remove),
            1 => Just(Op::PopOldest),
            2 => (0..4usize).prop_map(Op::Expire),
            2 => key().prop_map(Op::Pin),
            2 => key().prop_map(Op::Unpin),
            1 => (2u16..5).prop_map(Op::Retain),
            1 => Just(Op::Clear),
            8 => (0..12u64).prop_map(Op::Later),
            1 => (0..12u64).prop_map(Op::Earlier),
        ]
    }

    fn assert_same(
        map: &ExpiringMap<u16, u16>,
        model: &Model,
        now: u64,
    ) -> Result<(), TestCaseError> {
        map.table.entries.check();
        prop_assert_eq!(map.is_empty(), model.entries.is_empty());
        prop_assert_eq!(map.capacity(), model.rules.capacity);
        let weight = model.rules.max_weight.map_or(0, |_| model.weight());
        prop_assert_eq!(map.weight(), weight);
        assert_lists(map.iter().map(|(k, v)| (*k, *v)).collect(), model)?;
        let deadlines = model
            .entries
            .iter()
            .filter(|e| !e.pinned)
            .map(|e| e.deadline);
        prop_assert_eq!(
            map.next_expiry(),
            deadlines.min().filter(|&at| at != u64::MAX)
        );
        for key in 0..KEYS {
            let held = model.position(key).map(|at| model.entries[at]);
            let live = held.filter(|e| !e.has_expired(now)).map(|e| e.value);
            prop_assert_eq!(map.get(&key, now).copied(), live);
            prop_assert_eq!(map.contains_key(&key, now), live.is_some());
            prop_assert_eq!(map.is_pinned(&key), held.is_some_and(|e| e.pinned));
        }
        Ok(())
    }

    fn run(rules: Rules, ops: &[Op]) -> Result<(), TestCaseError> {
        let mut map = ExpiringMap::new(rules.capacity, rules.ttl)
            .on_reinsert(rules.reinsert)
            .when_full(rules.when_full);
        if let Some(max) = rules.max_weight {
            map = map.max_weight(max, weigh);
        }
        let entries = Vec::new();
        let mut model = Model { entries, rules };
        let mut now = 100;
        for op in ops {
            let live = |model: &Model, key| {
                let at = model.position(key);
                at.filter(|&at| !model.entries[at].has_expired(now))
            };
            match *op {
                Op::Insert(k, v) => {
                    let expected = one_pair(model.insert(k, v, rules.capacity, now, |_| false));
                    prop_assert_eq!(map.insert(k, v, now), expected);
                }
                Op::TryInsert(k, v) => {
                    let expected = model.insert(k, v, rules.capacity, now, |_| false);
                    prop_assert_eq!(map.try_insert(k, v, now), expected);
                }
                Op::InsertWithCap(k, v, cap) => {
                    let expected = model.insert(k, v, cap, now, |_| false);
                    prop_assert_eq!(map.insert_with_cap(k, v, cap, now), expected);
                }
                Op::InsertIfAbsent(k, v) => {
                    let expected = live(&model, k).is_none()
                        && model.insert(k, v, rules.capacity, now, |_| false).is_ok();
                    prop_assert_eq!(map.insert_if_absent(k, v, now), expected);
                }
                Op::Update(k, v) => {
                    let expected = live(&model, k).and_then(|_| model.update(k, v, now));
                    prop_assert_eq!(map.update(&k, now, |held| *held = v), expected);
                }
                Op::Overwrite(k, v) => {
                    let held = map.get_mut(&k, now);
                    prop_assert_eq!(held.is_some(), live(&model, k).is_some());
                    if let (Some(held), Some(at)) = (held, live(&model, k)) {
                        (*held, model.entries[at].value) = (v, v);
                    }
                }
                Op::Take(k) => {
                    let expected = live(&model, k).and_then(|_| model.remove(k));
                    prop_assert_eq!(map.take(&k, now), expected);
                }
                Op::Remove(k) => prop_assert_eq!(map.remove(&k), model.remove(k)),
                Op::PopOldest => {
                    let oldest = model.entries.iter().find(|e| !e.pinned).map(|e| e.pair());
                    if let Some((key, _)) = oldest {
                        model.remove(key);
                    }
                    prop_assert_eq!(map.pop_oldest(), oldest);
                }
                Op::Expire(most) => {
                    let expired = model.entries.iter().filter(|e| e.has_expired(now));
                    let expired: Vec<Pair> = expired.take(most).map(|e| e.pair()).collect();
                    for (key, _) in &expired {
                        model.remove(*key);
                    }
                    let taken: Vec<Pair> = map.expire(now).take(most).collect();
                    prop_assert_eq!(taken, expired);
                }
                Op::Pin(k) => {
                    let found = live(&model, k);
                    if let Some(at) = found {
                        model.entries[at].pinned = true;
                    }
                    prop_assert_eq!(map.pin(&k, now), found.is_some());
                }
                Op::Unpin(k) => {
                    let deadline = model.deadline(now);
                    let found = model.position(k).filter(|&at| model.entries[at].pinned);
                    if let Some(at) = found {
                        model.entries[at].pinned = false;
                        model.refresh(at, deadline);
                    }
                    prop_assert_eq!(map.unpin(&k, now), found.is_some());
                }
                Op::Retain(n) => {
                    model.drain(|v| v % n != 0);
                    map.retain(|_, v| v % n != 0);
                }
                Op::Clear => {
                    model.entries.clear();
                    map.clear();
                }
                Op::Later(by) => now += by,
                Op::Earlier(by) => now = now.saturating_sub(by),
            }
            assert_same(&map, &model, now)?;
        }
        Ok(())
    }

    proptest! {
        #![proptest_config(config(1024))]

        #[test]
        fn an_expiring_map_does_what_the_list_does(
            rules in rules(1usize..7),
            ttl in prop_oneof![9 => 0u64..60, 1 => Just(u64::MAX)],
            ops in prop::collection::vec(op(), 1..150),
        ) {
            run(Rules { ttl, ..rules }, &ops)?;
        }
    }
}
