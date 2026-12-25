//! Capacity-bounded map with FIFO drop-oldest eviction (Codeberg #421).
//!
//! The host storage's tables were bounded by expiry alone, so every ceiling
//! was arrival rate times expiry window: on a field node the reverse table
//! held 73 901 entries in one 8 minute window, and doubling the neighbours'
//! traffic doubled it. This type is the ceiling.
//!
//! It is the `std`-side sibling of `embedded_storage::OrderedMap`, which has
//! done the same job on the board since `ab45458d8`, and it keeps that type's
//! two semantics deliberately:
//!
//! * **Ring buffer, not refusal.** A full table accepts the new entry and
//!   drops an old one. A node that stops learning because a table filled is
//!   worse than a node that forgot something recoverable.
//! * **Refresh on re-insert.** Re-inserting a key moves it to the back of the
//!   FIFO. Every table here is keyed by something that is re-announced,
//!   re-used or re-touched while it matters, so refresh turns plain FIFO into
//!   drop-least-recently-refreshed without any table needing to say so.
//!
//! The one thing it does NOT share with `OrderedMap` is how order is stored.
//! `OrderedMap` scans its (at most 32) slots to find the oldest, which is free
//! at board capacities and quadratic at host ones — a 200 000 entry reverse
//! table at 154 inserts per second would scan 31 million entries per second.
//! Here the entries form a linked list from oldest to newest, and a hash index
//! finds one by its key (+ciris leviculum#124). Insert, refresh, remove and
//! evict each cost the same at ten entries and at a hundred thousand, and each
//! key is held once. Now and then an insert rebuilds the index, which is one
//! pass over the entries and rare enough not to show in the average.
//!
//! Every listing runs from the oldest entry to the newest, so it follows from
//! what was done to the map and from nothing else. [`BoundedMap::iter_after`]
//! alone runs in key order, and sorts for it.

extern crate alloc;

use alloc::collections::BinaryHeap;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::hash::Hash;

mod hash;
mod slab;

pub use hash::set_hash_key;
use slab::Slab;

/// How many of the oldest entries a policy-driven eviction inspects before it
/// gives up and drops the plain oldest.
///
/// Policies here express a *preference* (drop a terminal receipt before a
/// pending one, an unvalidated link before a live one), not a prohibition, so
/// the scan may legitimately find no preferred victim. Scanning the whole
/// table for one would make an insert O(n) exactly when the table is full,
/// which is the case the ceiling exists for. Sixty-four is far more than any
/// table needs in practice — a receipts table where none of the 64 oldest
/// entries has reached a terminal state is a table with 64 genuinely
/// outstanding proofs — and it bounds the work regardless.
const EVICTION_SCAN: usize = 64;

/// Map held to `capacity` entries, evicting the oldest to make room.
///
/// The keys are hashed under a key of this process, see [`set_hash_key`].
pub struct BoundedMap<K, V> {
    entries: Slab<K, V>,
    capacity: usize,
}

impl<K, V> BoundedMap<K, V> {
    /// A map that holds at most `capacity` entries.
    ///
    /// A `capacity` of 0 is raised to 1: a table that cannot hold the entry
    /// just written would make every read miss, and the operator who typed a
    /// zero meant "as small as possible", not "disable this table".
    pub fn new(capacity: usize) -> Self {
        Self {
            entries: Slab::new(),
            capacity: capacity.clamp(1, slab::MAX_ENTRIES),
        }
    }

    /// The configured ceiling, for the storage census.
    pub fn capacity(&self) -> usize {
        self.capacity
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every entry, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let entries = &self.entries;
        entries
            .in_order()
            .map(|at| (entries.key(at), entries.value(at)))
    }

    /// Every key, oldest entry first.
    pub fn keys(&self) -> impl Iterator<Item = &K> {
        self.iter().map(|(key, _)| key)
    }

    /// Every value, oldest entry first.
    pub fn values(&self) -> impl Iterator<Item = &V> {
        self.iter().map(|(_, value)| value)
    }

    /// Every key, in the order they lie in memory.
    pub(crate) fn keys_as_stored(&self) -> &[K] {
        self.entries.keys()
    }

    pub fn clear(&mut self) {
        self.entries = Slab::new();
    }

    /// The bytes this map holds from the allocator, spare room included, on
    /// top of what its keys and values own themselves.
    pub fn heap_bytes(&self) -> usize {
        self.entries.heap_bytes()
    }
}

impl<K: Hash + Eq, V> BoundedMap<K, V> {
    pub fn contains_key(&self, key: &K) -> bool {
        self.entries.find(key).is_some()
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        self.entries.find(key).map(|at| self.entries.value(at))
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let at = self.entries.find(key)?;
        Some(self.entries.value_mut(at))
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        let at = self.entries.find(key)?;
        Some(self.entries.remove(at).1)
    }

    /// Insert with refresh-on-re-insert and drop-oldest eviction.
    ///
    /// Returns the evicted `(key, value)` when the insert had to make room,
    /// so a caller that owes something to a dropped entry (a receipt owes its
    /// timeout) can still deliver it.
    pub fn insert(&mut self, key: K, value: V) -> Option<(K, V)> {
        self.insert_over(key, value, Slab::oldest)
    }

    /// Insert, preferring to evict the oldest entry `prefer` accepts.
    ///
    /// The scan runs from oldest to newest over at most `EVICTION_SCAN`
    /// entries and takes the first `prefer` returns `true` for; if none does,
    /// the plain oldest goes. A preference is never a veto — the insert
    /// always succeeds, which is the whole point of a ring buffer.
    pub fn insert_preferring(
        &mut self,
        key: K,
        value: V,
        prefer: impl Fn(&K, &V) -> bool,
    ) -> Option<(K, V)> {
        self.insert_over(key, value, |entries| {
            entries
                .in_order()
                .take(EVICTION_SCAN)
                .find(|&at| prefer(entries.key(at), entries.value(at)))
                .or(entries.oldest())
        })
    }

    /// Insert only when the key is absent, leaving an existing entry (and its
    /// FIFO position) untouched. Returns `true` when the entry was created.
    ///
    /// This is the "first request wins" shape two tables need; an update would
    /// change their meaning, so they must not get refresh-on-re-insert.
    pub fn insert_if_absent(&mut self, key: K, value: V) -> bool {
        if self.contains_key(&key) {
            return false;
        }
        self.insert(key, value);
        true
    }

    /// Insert or refresh. On a full map the new entry takes the place of the
    /// one `victim` picks.
    fn insert_over(
        &mut self,
        key: K,
        value: V,
        victim: impl FnOnce(&Slab<K, V>) -> Option<usize>,
    ) -> Option<(K, V)> {
        if let Some(at) = self.entries.find(&key) {
            *self.entries.value_mut(at) = value;
            self.entries.move_to_back(at);
            return None;
        }
        if self.len() >= self.capacity {
            if let Some(at) = victim(&self.entries) {
                return Some(self.entries.replace(at, key, value));
            }
        }
        self.entries.push(key, value, self.capacity);
        None
    }

    /// Retain entries matching `keep`, dropping the rest.
    ///
    /// `keep` sees the entries in the order they lie in memory, which is not
    /// the order of their age.
    pub fn retain(&mut self, keep: impl FnMut(&K, &V) -> bool) {
        self.entries.retain(keep);
    }

    /// Drop every entry `keep` rejects and return them, oldest first.
    ///
    /// Used by the expiry sweeps that must report what they dropped
    /// (`expire_paths`, `expire_receipts`, `expire_link_entries`).
    pub fn drain_rejected(&mut self, mut keep: impl FnMut(&K, &V) -> bool) -> Vec<(K, V)> {
        let mut dropped = Vec::new();
        let mut next = self.entries.oldest();
        while let Some(at) = next {
            next = self.entries.newer(at);
            if !keep(self.entries.key(at), self.entries.value(at)) {
                let last = self.len() - 1;
                dropped.push(self.entries.remove(at));
                if next == Some(last) {
                    // The last entry has just moved into the freed slot.
                    next = Some(at);
                }
            }
        }
        dropped
    }
}

impl<K: Hash + Eq + Ord, V> BoundedMap<K, V> {
    /// The entries whose key sorts strictly after `after` (all of them for
    /// `None`), in key order. A caller that walks a large table in slices
    /// resumes from the last key it saw.
    ///
    /// The map keeps no key order, so each call looks at every key once and
    /// sorts as far as it is read.
    pub fn iter_after(&self, after: Option<&K>) -> impl Iterator<Item = (&K, &V)> {
        let keys = self.entries.keys().iter().enumerate();
        let mut later: BinaryHeap<_> = keys
            .filter(|(_, key)| after.is_none_or(|after| *key > after))
            .map(|(at, key)| Reverse((key, at)))
            .collect();
        core::iter::from_fn(move || {
            let Reverse((key, at)) = later.pop()?;
            Some((key, self.entries.value(at)))
        })
    }
}

#[cfg(test)]
mod cost_tests;
#[cfg(test)]
mod model_tests;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn iter_after_resumes_past_the_last_key_in_key_order() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(8);
        for k in [5, 1, 4, 2, 3] {
            m.insert(k, k * 10);
        }
        let all: Vec<u32> = m.iter_after(None).map(|(k, _)| *k).collect();
        assert_eq!(
            all,
            [1, 2, 3, 4, 5],
            "None walks the whole map in key order"
        );
        let rest: Vec<(u32, u32)> = m.iter_after(Some(&2)).map(|(k, v)| (*k, *v)).collect();
        assert_eq!(
            rest,
            [(3, 30), (4, 40), (5, 50)],
            "the cursor key itself is excluded"
        );
        assert_eq!(
            m.iter_after(Some(&5)).count(),
            0,
            "past the last key nothing is left"
        );
        assert_eq!(
            m.iter_after(Some(&0)).count(),
            5,
            "a cursor that is not in the map still resumes by order"
        );
    }

    #[test]
    fn a_full_map_accepts_the_new_entry_and_drops_the_oldest() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(4);
        for i in 0..4 {
            assert!(m.insert(i, i).is_none());
        }
        assert_eq!(m.len(), 4);

        let evicted = m.insert(4, 4);
        assert_eq!(evicted, Some((0, 0)), "the oldest entry is handed back");
        assert_eq!(m.len(), 4, "the ceiling holds");
        assert_eq!(m.get(&4), Some(&4), "the new entry is in");
        assert_eq!(m.get(&0), None, "the oldest is out");
    }

    #[test]
    fn sustained_insert_pressure_never_grows_the_map() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(8);
        for i in 0..10_000 {
            m.insert(i, i);
            assert!(m.len() <= 8);
        }
        assert_eq!(m.len(), 8);
        assert_eq!(m.get(&9_999), Some(&9_999));
    }

    #[test]
    fn re_inserting_a_key_refreshes_its_place_in_the_queue() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(3);
        m.insert(1, 10);
        m.insert(2, 20);
        m.insert(3, 30);
        // Refresh 1: it must now outlive 2.
        m.insert(1, 11);
        assert_eq!(m.len(), 3, "a refresh is not a growth");

        let evicted = m.insert(4, 40);
        assert_eq!(evicted, Some((2, 20)));
        assert_eq!(m.get(&1), Some(&11), "the refreshed entry survived");
    }

    #[test]
    fn insert_if_absent_keeps_the_first_value_and_its_position() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(2);
        assert!(m.insert_if_absent(1, 10));
        assert!(!m.insert_if_absent(1, 99));
        assert_eq!(m.get(&1), Some(&10));

        m.insert_if_absent(2, 20);
        m.insert_if_absent(3, 30);
        assert_eq!(m.get(&1), None, "1 kept its age and went first");
        assert_eq!(m.get(&2), Some(&20));
    }

    #[test]
    fn a_preference_picks_the_oldest_entry_it_accepts() {
        // Values >= 100 are "droppable"; 1 is the oldest but not droppable.
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(3);
        m.insert(1, 1);
        m.insert(2, 100);
        m.insert(3, 101);

        let evicted = m.insert_preferring(4, 4, |_, v| *v >= 100);
        assert_eq!(evicted, Some((2, 100)), "oldest droppable, not oldest");
        assert_eq!(m.get(&1), Some(&1), "the protected entry stayed");
    }

    #[test]
    fn a_preference_no_entry_satisfies_still_makes_room() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(3);
        m.insert(1, 1);
        m.insert(2, 2);
        m.insert(3, 3);

        let evicted = m.insert_preferring(4, 4, |_, _| false);
        assert_eq!(evicted, Some((1, 1)), "falls back to the plain oldest");
        assert_eq!(m.len(), 3);
        assert_eq!(m.get(&4), Some(&4), "the insert still succeeded");
    }

    #[test]
    fn removing_and_retaining_keep_the_order_index_in_step() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(4);
        for i in 0..4 {
            m.insert(i, i);
        }
        assert_eq!(m.remove(&0), Some(0));
        m.retain(|k, _| *k != 1);
        assert_eq!(m.len(), 2);

        // 2 is now the oldest; filling up must evict it, not a ghost.
        m.insert(10, 10);
        m.insert(11, 11);
        let evicted = m.insert(12, 12);
        assert_eq!(evicted, Some((2, 2)));
    }

    #[test]
    fn a_zero_capacity_still_holds_one_entry() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(0);
        m.insert(1, 1);
        assert_eq!(m.get(&1), Some(&1));
        m.insert(2, 2);
        assert_eq!(m.len(), 1);
        assert_eq!(m.get(&2), Some(&2));
    }

    #[test]
    fn drain_rejected_hands_back_what_it_dropped() {
        let mut m: BoundedMap<u32, u32> = BoundedMap::new(8);
        for i in 0..6 {
            m.insert(i, i * 10);
        }
        let mut dropped = m.drain_rejected(|_, v| *v >= 30);
        dropped.sort_unstable();
        assert_eq!(dropped, alloc::vec![(0, 0), (1, 10), (2, 20)]);
        assert_eq!(m.len(), 3);
    }
}
