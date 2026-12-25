//! Entries in the order they came, each found by its key in constant time:
//! the store the bounded maps share (+ciris leviculum#124).
//!
//! An entry is a slot number. Its key, its value and the slots of the next
//! older and the next newer entry stand at that position of three arrays, and
//! the index maps a key to its slot. Each key is held once, and adding an
//! entry, removing one and moving one to the back cost the same at ten entries
//! and at a hundred thousand.
//!
//! The arrays have no gaps: when an entry goes, the last one moves into its
//! slot. So a slot number is good until the next removal, and a pass over all
//! entries is a pass over plain arrays.

use alloc::vec::Vec;
use core::hash::Hash;
use core::mem;

use hashbrown::HashTable;

use super::hash::KeyedHash;

/// No such entry: the neighbour of the oldest and of the newest one.
const NONE: u32 = u32::MAX;

/// As many entries as a slot number can tell apart from [`NONE`].
pub(super) const MAX_ENTRIES: usize = (u32::MAX - 1) as usize;

/// Below this many slots, spare memory is not worth giving back.
const MIN_SLOTS: usize = 16;

/// When an entry has had its time. `()` is the answer of a map without a
/// clock: never.
pub(super) trait Deadline: Copy {
    fn has_passed(self, now: Self) -> bool;
}

impl Deadline for () {
    fn has_passed(self, _now: ()) -> bool {
        false
    }
}

impl Deadline for u64 {
    fn has_passed(self, now: u64) -> bool {
        self <= now
    }
}

/// The slots of an entry's neighbours in the order, and its deadline. A pinned
/// entry is out of the order, and its own neighbour on both sides.
#[derive(Clone, Copy)]
struct Links<T> {
    older: u32,
    newer: u32,
    deadline: T,
}

/// What the entry in each slot weighs, and all of them together.
#[derive(Default)]
struct Weights {
    each: Vec<usize>,
    total: usize,
}

pub(super) struct Slab<K, V, T = ()> {
    index: HashTable<u32>,
    hash: KeyedHash,
    keys: Vec<K>,
    values: Vec<V>,
    links: Vec<Links<T>>,
    /// Kept only by a map that limits the weight.
    weights: Option<Weights>,
    oldest: u32,
    newest: u32,
}

fn slot(raw: u32) -> Option<usize> {
    (raw != NONE).then_some(raw as usize)
}

impl<K, V, T: Deadline> Slab<K, V, T> {
    pub(super) fn new() -> Self {
        Self {
            index: HashTable::new(),
            hash: KeyedHash::current(),
            keys: Vec::new(),
            values: Vec::new(),
            links: Vec::new(),
            weights: None,
            oldest: NONE,
            newest: NONE,
        }
    }

    pub(super) fn len(&self) -> usize {
        self.keys.len()
    }

    pub(super) fn key(&self, slot: usize) -> &K {
        &self.keys[slot]
    }

    pub(super) fn value(&self, slot: usize) -> &V {
        &self.values[slot]
    }

    pub(super) fn value_mut(&mut self, slot: usize) -> &mut V {
        &mut self.values[slot]
    }

    /// Keep the weight of each entry from now on, starting with what `weigh`
    /// says of those already here.
    pub(super) fn keep_weights(&mut self, weigh: impl Fn(&K, &V) -> usize) {
        let entries = self.keys.iter().zip(&self.values);
        let each: Vec<usize> = entries.map(|(key, value)| weigh(key, value)).collect();
        let total = each.iter().sum();
        self.weights = Some(Weights { each, total });
    }

    /// The weight of all entries together.
    pub(super) fn weight(&self) -> usize {
        self.weights.as_ref().map_or(0, |weights| weights.total)
    }

    pub(super) fn weight_of(&self, at: usize) -> usize {
        self.weights.as_ref().map_or(0, |weights| weights.each[at])
    }

    pub(super) fn set_weight(&mut self, at: usize, weight: usize) {
        if let Some(weights) = &mut self.weights {
            weights.total = weights.total - weights.each[at] + weight;
            weights.each[at] = weight;
        }
    }

    pub(super) fn keys(&self) -> &[K] {
        &self.keys
    }

    pub(super) fn oldest(&self) -> Option<usize> {
        slot(self.oldest)
    }

    /// The entry that came after this one.
    pub(super) fn newer(&self, at: usize) -> Option<usize> {
        #[cfg(test)]
        super::cost_tests::count_work();
        slot(self.links[at].newer)
    }

    /// Every slot in the order, oldest entry first.
    pub(super) fn in_order(&self) -> impl Iterator<Item = usize> + '_ {
        core::iter::successors(self.oldest(), |&at| self.newer(at))
    }

    /// Bytes asked of the allocator, whatever the keys and values own on top.
    pub(super) fn heap_bytes(&self) -> usize {
        let weights = self.weights.as_ref().map_or(0, |w| w.each.capacity());
        self.keys.capacity() * mem::size_of::<K>()
            + self.values.capacity() * mem::size_of::<V>()
            + self.links.capacity() * mem::size_of::<Links<T>>()
            + weights * mem::size_of::<usize>()
            + self.index.allocation_size()
    }

    /// Make two entries neighbours. [`NONE`] on one side makes the other the
    /// oldest or the newest.
    fn join(&mut self, older: u32, newer: u32) {
        match self.links.get_mut(older as usize) {
            Some(links) => links.newer = newer,
            None => self.oldest = newer,
        }
        match self.links.get_mut(newer as usize) {
            Some(links) => links.older = older,
            None => self.newest = older,
        }
    }

    fn unlink(&mut self, at: usize) {
        let Links { older, newer, .. } = self.links[at];
        self.join(older, newer);
    }

    fn link_as_newest(&mut self, at: usize) {
        self.join(self.newest, at as u32);
        self.join(at as u32, NONE);
    }

    /// Make this entry the newest. A pinned one stays out of the order.
    pub(super) fn move_to_back(&mut self, at: usize) {
        if !self.is_pinned(at) {
            self.unlink(at);
            self.link_as_newest(at);
        }
    }

    pub(super) fn is_pinned(&self, at: usize) -> bool {
        self.links[at].older == at as u32
    }

    /// Take this entry out of the order, so that nothing that goes by the
    /// order meets it.
    pub(super) fn pin(&mut self, at: usize) {
        if !self.is_pinned(at) {
            self.unlink(at);
            self.links[at].older = at as u32;
            self.links[at].newer = at as u32;
        }
    }

    /// Put a pinned entry back into the order, as the newest.
    pub(super) fn unpin(&mut self, at: usize) {
        if self.is_pinned(at) {
            self.link_as_newest(at);
        }
    }

    /// Every slot: the pinned entries, then the order from the oldest on.
    pub(super) fn pinned_then_in_order(&self) -> impl Iterator<Item = usize> + '_ {
        let pinned = (0..self.len()).filter(|&at| self.is_pinned(at));
        pinned.chain(self.in_order())
    }

    pub(super) fn deadline(&self, at: usize) -> T {
        self.links[at].deadline
    }

    pub(super) fn set_deadline(&mut self, at: usize, deadline: T) {
        self.links[at].deadline = deadline;
    }

    /// The deadline of the entry at the back of the order.
    pub(super) fn latest_deadline(&self) -> Option<T> {
        slot(self.newest).map(|at| self.deadline(at))
    }

    pub(super) fn has_expired(&self, at: usize, now: T) -> bool {
        #[cfg(test)]
        super::cost_tests::count_work();
        !self.is_pinned(at) && self.deadline(at).has_passed(now)
    }
}

impl<K: Hash + Eq, V, T: Deadline> Slab<K, V, T> {
    pub(super) fn find(&self, key: &K) -> Option<usize> {
        let held = self
            .index
            .find(self.hash.of(key), |&at| self.keys[at as usize] == *key);
        held.map(|&at| at as usize)
    }

    fn add_to_index(&mut self, at: usize) {
        let Self {
            index, hash, keys, ..
        } = self;
        index.insert_unique(hash.of(&keys[at]), at as u32, |&at| {
            hash.of(&keys[at as usize])
        });
    }

    fn drop_from_index(&mut self, at: usize) {
        let hash = self.hash.of(&self.keys[at]);
        if let Ok(entry) = self.index.find_entry(hash, |&held| held == at as u32) {
            entry.remove();
        }
    }

    /// Add an entry as the newest. The caller knows that the key is not held
    /// and that there are fewer than `capacity` entries.
    pub(super) fn push(&mut self, key: K, value: V, weight: usize, deadline: T, capacity: usize) {
        let at = self.keys.len();
        if at == 0 {
            // Nothing is indexed, so a map built before the host set its key
            // can still take it.
            self.hash = KeyedHash::current();
        }
        if at == self.links.capacity() {
            // Doubling, but never past the ceiling: a full map has no spare
            // memory.
            let more = at.max(4).min(capacity.saturating_sub(at));
            self.keys.reserve_exact(more);
            self.values.reserve_exact(more);
            self.links.reserve_exact(more);
        }
        if let Some(weights) = &mut self.weights {
            weights.each.push(weight);
            weights.total += weight;
        }
        self.keys.push(key);
        self.values.push(value);
        self.links.push(Links {
            older: NONE,
            newer: NONE,
            deadline,
        });
        self.add_to_index(at);
        self.link_as_newest(at);
    }

    /// Put a new entry, as the newest, in the place of this one, which is
    /// handed back.
    pub(super) fn replace(
        &mut self,
        at: usize,
        key: K,
        value: V,
        weight: usize,
        deadline: T,
    ) -> (K, V) {
        self.drop_from_index(at);
        let old = (
            mem::replace(&mut self.keys[at], key),
            mem::replace(&mut self.values[at], value),
        );
        self.set_weight(at, weight);
        self.set_deadline(at, deadline);
        self.add_to_index(at);
        self.move_to_back(at);
        old
    }

    /// Take an entry out. The last slot's entry moves into this slot.
    pub(super) fn remove(&mut self, at: usize) -> (K, V) {
        let entry = self.take_out(at);
        self.give_back_memory();
        entry
    }

    fn take_out(&mut self, at: usize) -> (K, V) {
        self.drop_from_index(at);
        if !self.is_pinned(at) {
            self.unlink(at);
        }
        let last = self.keys.len() - 1;
        let Links { older, newer, .. } = self.links[last];
        self.links.swap_remove(at);
        if let Some(weights) = &mut self.weights {
            weights.total -= weights.each.swap_remove(at);
        }
        if at != last {
            let hash = self.hash.of(&self.keys[last]);
            if let Some(held) = self.index.find_mut(hash, |&held| held == last as u32) {
                *held = at as u32;
            }
            if older == last as u32 {
                self.links[at].older = at as u32;
                self.links[at].newer = at as u32;
            } else {
                self.join(older, at as u32);
                self.join(at as u32, newer);
            }
        }
        (self.keys.swap_remove(at), self.values.swap_remove(at))
    }

    /// Drop the entries `keep` rejects. It sees them in slot order.
    pub(super) fn retain(&mut self, mut keep: impl FnMut(&K, &V) -> bool) {
        let mut at = 0;
        while at < self.keys.len() {
            if keep(&self.keys[at], &self.values[at]) {
                at += 1;
            } else {
                self.take_out(at);
            }
        }
        self.give_back_memory();
    }

    /// A burst that has passed keeps at most four times what is left of it.
    fn give_back_memory(&mut self) {
        let len = self.keys.len();
        let slots = self.links.capacity();
        if slots <= MIN_SLOTS || len > slots / 4 {
            return;
        }
        let slots = (2 * len).max(MIN_SLOTS);
        self.keys.shrink_to(slots);
        self.values.shrink_to(slots);
        self.links.shrink_to(slots);
        if let Some(weights) = &mut self.weights {
            weights.each.shrink_to(slots);
        }
        let Self {
            index, hash, keys, ..
        } = self;
        index.shrink_to(slots, |&at| hash.of(&keys[at as usize]));
    }
}

#[cfg(test)]
impl<K: Hash + Eq, V, T: Deadline> Slab<K, V, T> {
    pub(super) fn hash(&self) -> KeyedHash {
        self.hash
    }

    /// Panics unless the arrays, the order and the index agree.
    pub(super) fn check(&self) {
        let len = self.keys.len();
        assert_eq!(
            (self.values.len(), self.links.len(), self.index.len()),
            (len, len, len)
        );
        let mut older = NONE;
        let mut met = (0..len).filter(|&at| self.is_pinned(at)).count();
        for at in self.in_order().take(len + 1) {
            assert_eq!(self.links[at].older, older, "slot {at} knows its elder");
            older = at as u32;
            met += 1;
        }
        assert_eq!((met, self.newest), (len, older), "the order is complete");
        for (at, key) in self.keys.iter().enumerate() {
            assert_eq!(self.find(key), Some(at), "slot {at} is indexed");
        }
        if let Some(Weights { each, total }) = &self.weights {
            assert_eq!((each.len(), each.iter().sum()), (len, *total));
        }
    }
}
