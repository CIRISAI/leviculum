//! A bounded map that keeps what was used last (+ciris leviculum#124).

use alloc::vec::Vec;
use core::hash::Hash;

use super::table::{Table, WhenFull, FOR_GOOD};

/// Map held to a number of entries, of which the one unused for longest goes
/// first: a cache.
///
/// Inserting an entry, [`Self::get`] and [`Self::get_mut`] use it.
/// [`Self::peek`] only looks at it.
///
/// ```
/// use leviculum_core::bounded_map::LruMap;
///
/// let mut sessions = LruMap::new(2);
/// sessions.insert("ann", 1);
/// sessions.insert("bob", 2);
/// assert_eq!(sessions.get(&"ann"), Some(&1)); // used
/// assert_eq!(sessions.peek(&"bob"), Some(&2)); // not used
/// assert_eq!(sessions.insert("cid", 3), Some(("bob", 2)));
/// ```
///
/// [`Self::pin`] keeps an entry however long it is unused. Where the choice
/// depends on more than that, the caller makes the room itself:
///
/// ```
/// use leviculum_core::bounded_map::{LruMap, WhenFull};
///
/// let mut sessions = LruMap::new(2).when_full(WhenFull::Refuse);
/// sessions.insert("ann", "busy");
/// sessions.insert("bob", "idle");
///
/// // An idle session makes room for a new one, a busy one does not.
/// let idle = |_: &_, state: &_| *state == "idle";
/// assert_eq!(sessions.evict_lru_where(idle), Some(("bob", "idle")));
/// assert!(sessions.try_insert("cid", "busy").is_ok());
///
/// assert_eq!(sessions.evict_lru_where(idle), None);
/// assert!(sessions.try_insert("dan", "busy").is_err());
/// ```
pub struct LruMap<K, V> {
    table: Table<K, V>,
}

impl<K, V> LruMap<K, V> {
    /// A map that holds at most `capacity` entries. A `capacity` of 0 is raised
    /// to 1.
    pub fn new(capacity: usize) -> Self {
        Self {
            table: Table::new(capacity),
        }
    }

    /// Choose what an insert does when there is no room for another entry.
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

    pub fn len(&self) -> usize {
        self.table.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// How many entries had to go for another since the map was made. See
    /// [`BoundedMap::evicted`](super::BoundedMap::evicted).
    pub fn evicted(&self) -> u64 {
        self.table.evicted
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

    /// The entry unused for longest, without using it. A pinned one is none.
    pub fn peek_lru(&self) -> Option<(&K, &V)> {
        let entries = &self.table.entries;
        let at = entries.oldest()?;
        Some((entries.key(at), entries.value(at)))
    }

    /// Every entry, without using it: first the pinned ones, in no particular
    /// order, then the others from the one unused for longest on.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        self.table.iter()
    }
}

impl<K: Hash + Eq, V> LruMap<K, V> {
    /// Whether there is such an entry. Does not use it.
    pub fn contains_key(&self, key: &K) -> bool {
        self.table.entries.find(key).is_some()
    }

    /// Look at an entry without using it.
    pub fn peek(&self, key: &K) -> Option<&V> {
        let at = self.table.entries.find(key)?;
        Some(self.table.entries.value(at))
    }

    /// Use an entry.
    pub fn get(&mut self, key: &K) -> Option<&V> {
        self.get_mut(key).map(|value| &*value)
    }

    /// Use an entry, to change it.
    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let at = self.table.entries.find(key)?;
        self.table.entries.move_to_back(at);
        Some(self.table.entries.value_mut(at))
    }

    /// Insert, and return the pair that had to make way, if any: the entry
    /// unused for longest, or the new one itself if none may go for it, because
    /// the map refuses ([`WhenFull::Refuse`]) or they are all pinned.
    ///
    /// Where a [`Self::max_weight`] makes more than one entry go, this returns
    /// the last of them. [`Self::try_insert`] returns all.
    pub fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        self.table.insert(key, value, FOR_GOOD, |_, _| None)
    }

    /// Insert, and learn everything that came of it: the entries that had to
    /// go, or the new pair itself if there is no room for it. A pair that is
    /// turned away changes nothing.
    pub fn try_insert(&mut self, key: K, value: V) -> Result<Vec<(K, V)>, (K, V)> {
        self.insert_with_cap(key, value, self.capacity())
    }

    /// Insert as if the map held only `cap` entries. See
    /// [`BoundedMap::insert_with_cap`](super::BoundedMap::insert_with_cap).
    pub fn insert_with_cap(&mut self, key: K, value: V, cap: usize) -> Result<Vec<(K, V)>, (K, V)> {
        self.table.try_insert(key, value, cap, FOR_GOOD)
    }

    /// Use an entry and change its value, where that can change what it
    /// weighs. See [`BoundedMap::update`](super::BoundedMap::update).
    pub fn update(&mut self, key: &K, change: impl FnOnce(&mut V)) -> Option<Vec<(K, V)>> {
        let at = self.table.entries.find(key)?;
        self.table.entries.move_to_back(at);
        Some(self.table.update(at, (), change))
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.table.remove(key)
    }

    /// Evict the entry unused for longest among those `may_go` accepts. A
    /// pinned entry is not asked for. `None` if there is no other to evict.
    ///
    /// The cost is that of the entries `may_go` turns down on the way.
    pub fn evict_lru_where(&mut self, mut may_go: impl FnMut(&K, &V) -> bool) -> Option<(K, V)> {
        let entries = &mut self.table.entries;
        let at = entries
            .in_order()
            .find(|&at| may_go(entries.key(at), entries.value(at)))?;
        self.table.evicted += 1;
        Some(entries.remove(at))
    }

    /// Take out the entries unused for longest for as long as `may_go` accepts
    /// them, which costs what comes out and one look more. A pinned entry is
    /// not asked for. See
    /// [`BoundedMap::pop_oldest_while`](super::BoundedMap::pop_oldest_while).
    pub fn pop_lru_while<'a>(
        &'a mut self,
        mut may_go: impl FnMut(&K, &V) -> bool + 'a,
    ) -> impl Iterator<Item = (K, V)> + 'a {
        core::iter::from_fn(move || {
            let entries = &mut self.table.entries;
            let at = entries.oldest()?;
            may_go(entries.key(at), entries.value(at)).then(|| entries.remove(at))
        })
    }

    /// Keep an entry until it is unpinned or removed. An insert under its key
    /// changes its value and leaves it pinned. `false` if there is no such
    /// entry.
    pub fn pin(&mut self, key: &K) -> bool {
        let found = self.table.entries.find(key);
        if let Some(at) = found {
            self.table.entries.pin(at);
        }
        found.is_some()
    }

    /// Let a pinned entry go like any other, but not before those that are here
    /// now: it counts as used. `false` if there is no such entry, or if it is
    /// not pinned.
    pub fn unpin(&mut self, key: &K) -> bool {
        let entries = &mut self.table.entries;
        let found = entries.find(key).filter(|&at| entries.is_pinned(at));
        if let Some(at) = found {
            entries.unpin(at);
        }
        found.is_some()
    }

    pub fn is_pinned(&self, key: &K) -> bool {
        self.table.is_pinned(key)
    }

    /// Keep the entries `keep` accepts and drop the rest, pinned or not. It
    /// sees them in the order they lie in memory, and does not use them.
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
        assert_lists, config, one_pair, rules, weigh, Entry, Model, Rules,
    };
    use super::super::table::Reinsert;
    use super::*;

    const KEYS: u16 = 10;

    #[derive(Debug, Clone)]
    enum Op {
        Insert(u16, u16),
        TryInsert(u16, u16),
        InsertWithCap(u16, u16, usize),
        Get(u16),
        /// Uses the entry, and changes it behind the back of the weight.
        GetMut(u16, u16),
        Update(u16, u16),
        Remove(u16),
        /// Evicts an entry whose value the number divides.
        EvictWhere(u16),
        /// Takes out what the number does not divide, up to the first it does.
        PopWhile(u16),
        Pin(u16),
        Unpin(u16),
        /// Keeps the values that leave a remainder.
        Retain(u16),
        Clear,
    }

    fn op() -> impl Strategy<Value = Op> {
        let key = || 0..KEYS;
        let pair = || (0..KEYS, any::<u16>());
        prop_oneof![
            8 => pair().prop_map(|(k, v)| Op::Insert(k, v)),
            4 => pair().prop_map(|(k, v)| Op::TryInsert(k, v)),
            3 => (pair(), 0..10usize).prop_map(|((k, v), cap)| Op::InsertWithCap(k, v, cap)),
            6 => key().prop_map(Op::Get),
            2 => pair().prop_map(|(k, v)| Op::GetMut(k, v)),
            3 => pair().prop_map(|(k, v)| Op::Update(k, v)),
            1 => key().prop_map(Op::Remove),
            3 => (1u16..4).prop_map(Op::EvictWhere),
            1 => (2u16..5).prop_map(Op::PopWhile),
            2 => key().prop_map(Op::Pin),
            2 => key().prop_map(Op::Unpin),
            1 => (2u16..5).prop_map(Op::Retain),
            1 => Just(Op::Clear),
        ]
    }

    /// What `peek` and its like say, which must not count as use: if it did,
    /// the next look at the order would tell.
    fn assert_same(map: &LruMap<u16, u16>, model: &Model) -> Result<(), TestCaseError> {
        map.table.entries.check();
        prop_assert_eq!(map.len(), model.entries.len());
        prop_assert_eq!(map.is_empty(), model.entries.is_empty());
        prop_assert_eq!(map.capacity(), model.rules.capacity);
        let weight = model.rules.max_weight.map_or(0, |_| model.weight());
        prop_assert_eq!(map.weight(), weight);
        for key in 0..KEYS {
            prop_assert_eq!(map.peek(&key).copied(), model.value(key));
            prop_assert_eq!(map.contains_key(&key), model.value(key).is_some());
            let held = model.position(key).map(|at| model.entries[at]);
            prop_assert_eq!(map.is_pinned(&key), held.is_some_and(|e| e.pinned));
        }
        let oldest = model.entries.iter().find(|e| !e.pinned).map(|e| e.pair());
        prop_assert_eq!(map.peek_lru().map(|(k, v)| (*k, *v)), oldest);
        assert_lists(map.iter().map(|(k, v)| (*k, *v)).collect(), model)
    }

    /// Moves an entry to the hot end of the list.
    fn touch(model: &mut Model, key: u16) -> Option<u16> {
        let at = model.position(key)?;
        model.refresh(at, u64::MAX);
        model.value(key)
    }

    fn run(rules: Rules, ops: &[Op]) -> Result<(), TestCaseError> {
        let mut map = LruMap::new(rules.capacity).when_full(rules.when_full);
        if let Some(max) = rules.max_weight {
            map = map.max_weight(max, weigh);
        }
        let entries = Vec::new();
        let mut model = Model { entries, rules };
        for op in ops {
            match *op {
                Op::Insert(k, v) => {
                    let expected = one_pair(model.insert(k, v, rules.capacity, 0, |_| false));
                    prop_assert_eq!(map.insert(k, v), expected);
                }
                Op::TryInsert(k, v) => {
                    let expected = model.insert(k, v, rules.capacity, 0, |_| false);
                    prop_assert_eq!(map.try_insert(k, v), expected);
                }
                Op::InsertWithCap(k, v, cap) => {
                    let expected = model.insert(k, v, cap, 0, |_| false);
                    prop_assert_eq!(map.insert_with_cap(k, v, cap), expected);
                }
                Op::Get(k) => {
                    prop_assert_eq!(map.get(&k).copied(), touch(&mut model, k));
                }
                Op::GetMut(k, v) => {
                    let held = map.get_mut(&k);
                    prop_assert_eq!(held.as_deref().copied(), touch(&mut model, k));
                    if let (Some(held), Some(at)) = (held, model.position(k)) {
                        (*held, model.entries[at].value) = (v, v);
                    }
                }
                Op::Update(k, v) => {
                    touch(&mut model, k);
                    let expected = model.update(k, v, 0);
                    prop_assert_eq!(map.update(&k, |held| *held = v), expected);
                }
                Op::Remove(k) => prop_assert_eq!(map.remove(&k), model.remove(k)),
                Op::EvictWhere(n) => {
                    let may_go = |e: &&Entry| !e.pinned && e.value.is_multiple_of(n);
                    let victim = model.entries.iter().find(may_go).map(|e| e.pair());
                    if let Some((key, _)) = victim {
                        model.remove(key);
                    }
                    prop_assert_eq!(map.evict_lru_where(|_, v| v % n == 0), victim);
                }
                Op::PopWhile(n) => {
                    let others = model.entries.iter().filter(|e| !e.pinned);
                    let gone = others.take_while(|e| !e.value.is_multiple_of(n));
                    let gone: Vec<_> = gone.map(|e| e.pair()).collect();
                    for (key, _) in &gone {
                        model.remove(*key);
                    }
                    let popped: Vec<_> = map.pop_lru_while(|_, v| v % n != 0).collect();
                    prop_assert_eq!(popped, gone);
                }
                Op::Pin(k) => {
                    let found = model.position(k);
                    if let Some(at) = found {
                        model.entries[at].pinned = true;
                    }
                    prop_assert_eq!(map.pin(&k), found.is_some());
                }
                Op::Unpin(k) => {
                    let found = model.position(k).filter(|&at| model.entries[at].pinned);
                    if let Some(at) = found {
                        model.entries[at].pinned = false;
                        model.refresh(at, u64::MAX);
                    }
                    prop_assert_eq!(map.unpin(&k), found.is_some());
                }
                Op::Retain(n) => {
                    model.drain(|v| v % n != 0);
                    map.retain(|_, v| v % n != 0);
                }
                Op::Clear => {
                    model.entries.clear();
                    map.clear();
                }
            }
            assert_same(&map, &model)?;
        }
        Ok(())
    }

    /// +ciris (leviculum#48).
    #[test]
    fn what_goes_for_another_is_counted() {
        let mut map = LruMap::new(2);
        for n in 0..4 {
            map.insert(n, ());
        }
        assert_eq!(map.evicted(), 2);
        assert_eq!(map.evict_lru_where(|_, _| true), Some((2, ())));
        assert_eq!(map.evicted(), 3, "the caller made room");
        assert_eq!(map.pop_lru_while(|_, _| true).count(), 1);
        assert_eq!(map.evicted(), 3, "it ran out");
    }

    proptest! {
        #![proptest_config(config(1024))]

        #[test]
        fn an_lru_map_does_what_the_list_does(
            rules in rules(1usize..7),
            ops in prop::collection::vec(op(), 1..150),
        ) {
            // An insert uses the entry, so there is no other rule to choose.
            run(Rules { reinsert: Reinsert::Refresh, ..rules }, &ops)?;
        }
    }
}
