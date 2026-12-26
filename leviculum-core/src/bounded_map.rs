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
//!
//! # The other rules
//!
//! The two semantics above are what the storage tables need, and the default.
//! A table with other needs says so when it is made (+ciris leviculum#124), so
//! that no call site can get it wrong: [`Reinsert`] for an entry that is
//! already there, [`WhenFull`] for one there is no room for, and
//! [`BoundedMap::max_weight`] for a limit in bytes beside the one in entries.
//!
//! # The other tables
//!
//! What a table is for decides which type it is (+ciris leviculum#124). They
//! share their store and their rules, and each has the cost promised above.
//!
//! | The table | Type |
//! |---|---|
//! | forgets the oldest entry, or turns a new one away | [`BoundedMap`] |
//! | lets an entry go after a time | [`ExpiringMap`] |
//! | keeps what was used last | [`LruMap`] |
//! | limits how much each key may do in a while | [`RateWindow`] |

extern crate alloc;

use alloc::collections::BinaryHeap;
use alloc::vec::Vec;
use core::cmp::Reverse;
use core::hash::Hash;

mod expiring;
mod hash;
mod lru;
mod rate;
mod slab;
mod table;

pub use expiring::ExpiringMap;
pub use hash::set_hash_key;
pub use lru::LruMap;
pub use rate::{Denied, RateRule, RateWindow, WindowStart};
pub use table::{Reinsert, WhenFull};
use table::{Table, FOR_GOOD};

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
/// ```
/// use leviculum_core::bounded_map::BoundedMap;
///
/// let mut routes = BoundedMap::new(2);
/// routes.insert("a", 1);
/// routes.insert("b", 2);
/// routes.insert("a", 3); // heard again, so "b" is the oldest now
/// assert_eq!(routes.insert("c", 4), Some(("b", 2)));
/// ```
///
/// Both rules can be turned round (+ciris leviculum#124). A set of ids already
/// seen forgets them in the order they first came, and a mailbox turns a flood
/// away instead of dropping what it holds:
///
/// ```
/// use leviculum_core::bounded_map::{BoundedMap, Reinsert, WhenFull};
///
/// let mut seen = BoundedMap::new(4096).on_reinsert(Reinsert::KeepPosition);
/// assert!(seen.insert_if_absent([7; 16], ()));
/// assert!(!seen.insert_if_absent([7; 16], ()));
///
/// let mut mailbox = BoundedMap::new(1).when_full(WhenFull::Refuse);
/// assert_eq!(mailbox.try_insert("first", "hello"), Ok(vec![]));
/// assert_eq!(mailbox.try_insert("second", "spam"), Err(("second", "spam")));
/// ```
///
/// The keys are hashed under a key of this process, see [`set_hash_key`].
pub struct BoundedMap<K, V> {
    table: Table<K, V>,
}

impl<K, V> BoundedMap<K, V> {
    /// A map that holds at most `capacity` entries.
    ///
    /// A `capacity` of 0 is raised to 1: a table that cannot hold the entry
    /// just written would make every read miss, and the operator who typed a
    /// zero meant "as small as possible", not "disable this table".
    pub fn new(capacity: usize) -> Self {
        Self {
            table: Table::new(capacity),
        }
    }

    /// Choose what an insert does to an entry that is already there.
    pub fn on_reinsert(mut self, rule: Reinsert) -> Self {
        self.table.reinsert = rule;
        self
    }

    /// Choose what an insert does when there is no room for another entry.
    pub fn when_full(mut self, rule: WhenFull) -> Self {
        self.table.when_full = rule;
        self
    }

    /// Limit what the entries weigh together, beside their number. `weigh`
    /// says what one weighs, in bytes or whatever is scarce.
    ///
    /// An entry is weighed when it is inserted and in [`Self::update`], which
    /// is the way to change one whose weight changes with it. One that weighs
    /// more than `max` alone never gets in.
    ///
    /// ```
    /// use leviculum_core::bounded_map::BoundedMap;
    ///
    /// // Half-received messages: 64 of them, and 1000 bytes in all.
    /// let mut partial = BoundedMap::new(64).max_weight(1000, |_, data: &Vec<u8>| data.len());
    /// partial.insert("a", vec![0; 300]);
    /// partial.insert("b", vec![0; 300]);
    /// partial.update(&"b", |data| data.extend([0; 300]));
    /// assert_eq!(partial.weight(), 900);
    ///
    /// let evicted = partial.try_insert("c", vec![0; 200]).unwrap();
    /// assert_eq!(evicted, [("a", vec![0; 300])]);
    /// ```
    pub fn max_weight(mut self, max: usize, weigh: fn(&K, &V) -> usize) -> Self {
        self.table.limit_weight(max, weigh);
        self
    }

    /// The configured ceiling, for the storage census.
    pub fn capacity(&self) -> usize {
        self.table.capacity
    }

    /// How many entries had to go for another since the map was made. A
    /// number that grows says that the limit is too small for what comes.
    pub fn evicted(&self) -> u64 {
        self.table.evicted
    }

    /// What the entries weigh together. 0 without a [`Self::max_weight`].
    pub fn weight(&self) -> usize {
        self.table.entries.weight()
    }

    pub fn len(&self) -> usize {
        self.table.entries.len()
    }

    pub fn is_empty(&self) -> bool {
        self.len() == 0
    }

    /// Every entry, oldest first.
    pub fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let entries = &self.table.entries;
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
        self.table.entries.keys()
    }

    pub fn clear(&mut self) {
        self.table.clear();
    }

    /// The bytes this map holds from the allocator, spare room included, on
    /// top of what its keys and values own themselves.
    pub fn heap_bytes(&self) -> usize {
        self.table.entries.heap_bytes()
    }
}

impl<K: Hash + Eq, V> BoundedMap<K, V> {
    pub fn contains_key(&self, key: &K) -> bool {
        self.table.entries.find(key).is_some()
    }

    pub fn get(&self, key: &K) -> Option<&V> {
        let at = self.table.entries.find(key)?;
        Some(self.table.entries.value(at))
    }

    pub fn get_mut(&mut self, key: &K) -> Option<&mut V> {
        let at = self.table.entries.find(key)?;
        Some(self.table.entries.value_mut(at))
    }

    pub fn remove(&mut self, key: &K) -> Option<V> {
        self.table.remove(key)
    }

    /// Use an entry up: its value, once. The same as [`Self::remove`], under
    /// the name that says so where a second call must find nothing.
    pub fn take(&mut self, key: &K) -> Option<V> {
        self.remove(key)
    }

    /// Remove the entry that would be the next to go.
    pub fn pop_oldest(&mut self) -> Option<(K, V)> {
        let at = self.table.entries.oldest()?;
        Some(self.table.entries.remove(at))
    }

    /// Take out the oldest entries for as long as `may_go` accepts them, which
    /// costs what comes out and one look more.
    ///
    /// This is an expiry sweep for a table whose values carry the time they
    /// were inserted at. ([`ExpiringMap`] is the type that keeps it itself.)
    /// Each entry goes as the iterator reaches it.
    ///
    /// ```
    /// use leviculum_core::bounded_map::BoundedMap;
    ///
    /// let mut asked_at = BoundedMap::new(1024);
    /// asked_at.insert("a", 100);
    /// asked_at.insert("b", 200);
    /// asked_at.insert("c", 300);
    /// assert_eq!(asked_at.pop_oldest_while(|_, at| *at <= 200).count(), 2);
    /// ```
    pub fn pop_oldest_while<'a>(
        &'a mut self,
        mut may_go: impl FnMut(&K, &V) -> bool + 'a,
    ) -> impl Iterator<Item = (K, V)> + 'a {
        let entries = &mut self.table.entries;
        core::iter::from_fn(move || {
            let at = entries.oldest()?;
            may_go(entries.key(at), entries.value(at)).then(|| entries.remove(at))
        })
    }

    /// Insert with refresh-on-re-insert and drop-oldest eviction.
    ///
    /// Returns the evicted `(key, value)` when the insert had to make room,
    /// so a caller that owes something to a dropped entry (a receipt owes its
    /// timeout) can still deliver it. Where there is no room for the new pair,
    /// because the map refuses ([`WhenFull::Refuse`]) or the pair is too heavy
    /// ([`Self::max_weight`]), it is the one that comes back.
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

    /// Insert as if the map held only `cap` entries, which keeps the rest of
    /// it free for others. An entry that is already there needs no room.
    ///
    /// One insert costs at most one entry its place, however many more than
    /// `cap` there are. `cap` counts as 1 at least and as the capacity at most.
    ///
    /// ```
    /// use leviculum_core::bounded_map::{BoundedMap, WhenFull};
    ///
    /// // Two of the four places are for urgent messages only.
    /// let mut queue = BoundedMap::new(4).when_full(WhenFull::Refuse);
    /// assert!(queue.insert_with_cap(1, "chat", 2).is_ok());
    /// assert!(queue.insert_with_cap(2, "chat", 2).is_ok());
    /// assert!(queue.insert_with_cap(3, "chat", 2).is_err());
    /// assert!(queue.try_insert(4, "urgent").is_ok());
    /// ```
    pub fn insert_with_cap(&mut self, key: K, value: V, cap: usize) -> Result<Vec<(K, V)>, (K, V)> {
        self.table.try_insert(key, value, cap, FOR_GOOD)
    }

    /// Change a value in place, where that can change what its entry weighs.
    ///
    /// Returns the entries that had to go for it, or the entry itself if it
    /// has become too heavy to stay: alone, or on a map that refuses
    /// ([`WhenFull::Refuse`]). `None` if there is no such entry.
    pub fn update(&mut self, key: &K, change: impl FnOnce(&mut V)) -> Option<Vec<(K, V)>> {
        let at = self.table.entries.find(key)?;
        Some(self.table.update(at, (), change))
    }

    /// Insert, preferring to evict the oldest entry `prefer` accepts.
    ///
    /// The scan runs from oldest to newest over at most `EVICTION_SCAN`
    /// entries and takes the first `prefer` returns `true` for; if none does,
    /// the plain oldest goes. A preference is never a veto — the insert
    /// always succeeds, which is the whole point of a ring buffer. A map that
    /// refuses ([`WhenFull::Refuse`]) evicts nobody, preferred or not.
    pub fn insert_preferring(
        &mut self,
        key: K,
        value: V,
        prefer: impl Fn(&K, &V) -> bool,
    ) -> Option<(K, V)> {
        self.table.insert(key, value, FOR_GOOD, |entries, held| {
            let others = entries.in_order().filter(|&at| Some(at) != held);
            others
                .take(EVICTION_SCAN)
                .find(|&at| prefer(entries.key(at), entries.value(at)))
        })
    }

    /// Insert only when the key is absent, leaving an existing entry (and its
    /// FIFO position) untouched. Returns `true` when the entry was created.
    ///
    /// This is the "first request wins" shape two tables need; an update would
    /// change their meaning, so they must not get refresh-on-re-insert.
    pub fn insert_if_absent(&mut self, key: K, value: V) -> bool {
        let capacity = self.table.capacity;
        let absent = !self.contains_key(&key);
        absent
            && self
                .table
                .admit(key, value, capacity, FOR_GOOD, |_, _| None, drop)
                .is_ok()
    }

    /// Retain entries matching `keep`, dropping the rest.
    ///
    /// `keep` sees the entries in the order they lie in memory, which is not
    /// the order of their age.
    pub fn retain(&mut self, keep: impl FnMut(&K, &V) -> bool) {
        self.table.entries.retain(keep);
    }

    /// Drop every entry `keep` rejects and return them, oldest first.
    ///
    /// Used by the expiry sweeps that must report what they dropped
    /// (`expire_paths`, `expire_receipts`, `expire_link_entries`).
    pub fn drain_rejected(&mut self, mut keep: impl FnMut(&K, &V) -> bool) -> Vec<(K, V)> {
        let mut dropped = Vec::new();
        let entries = &mut self.table.entries;
        let mut next = entries.oldest();
        while let Some(at) = next {
            next = entries.newer(at);
            if !keep(entries.key(at), entries.value(at)) {
                let last = entries.len() - 1;
                dropped.push(entries.remove(at));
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
        let keys = self.keys_as_stored().iter().enumerate();
        let mut later: BinaryHeap<_> = keys
            .filter(|(_, key)| after.is_none_or(|after| *key > after))
            .map(|(at, key)| Reverse((key, at)))
            .collect();
        core::iter::from_fn(move || {
            let Reverse((key, at)) = later.pop()?;
            Some((key, self.table.entries.value(at)))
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

    /// +ciris (leviculum#48).
    #[test]
    fn what_goes_for_another_is_counted() {
        let mut map = BoundedMap::new(2);
        for n in 0..5 {
            map.insert(n, 1);
        }
        assert_eq!(map.evicted(), 3);
        // Heard again, taken out, expired: none of that is a table too small.
        map.insert(4, 1);
        map.remove(&4);
        map.insert(5, 1);
        map.retain(|_, _| false);
        assert_eq!(map.evicted(), 3);

        let mut full = BoundedMap::new(1).when_full(WhenFull::Refuse);
        assert!(full.try_insert(1, 1).is_ok() && full.try_insert(2, 1).is_err());
        assert_eq!(full.evicted(), 0);

        let mut heavy = BoundedMap::new(9).max_weight(10, |_, weight: &usize| *weight);
        for weight in [4, 4, 8] {
            heavy.insert(weight + heavy.len(), weight);
        }
        assert_eq!((heavy.len(), heavy.evicted()), (1, 2));
    }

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
