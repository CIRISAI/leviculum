//! Who gets into a bounded map, and who has to go for it: the part the maps
//! share (+ciris leviculum#124).

use alloc::vec::Vec;
use core::hash::Hash;

use super::slab::{Deadline, Slab, MAX_ENTRIES};

/// What an insert does to an entry that is already there.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum Reinsert {
    /// The entry gets the new value and becomes the newest one.
    #[default]
    Refresh,
    /// The entry gets the new value and keeps its place, so it goes when it
    /// would have gone anyway.
    KeepPosition,
}

/// What an insert does when there is no room for another entry.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub enum WhenFull {
    /// The oldest entry makes room.
    #[default]
    Evict,
    /// No entry goes, and the new one is turned away.
    Refuse,
}

/// Who has to go for an entry: how many, `first` before the oldest ones.
#[derive(Default)]
struct Leaving {
    count: usize,
    first: Option<usize>,
}

/// How long an entry stays if nothing drives it out.
#[derive(Clone, Copy)]
pub(super) struct Stay<T> {
    pub(super) from: T,
    pub(super) until: T,
}

/// In a map without a clock.
pub(super) const FOR_GOOD: Stay<()> = Stay {
    from: (),
    until: (),
};

pub(super) struct Table<K, V, T = ()> {
    pub(super) entries: Slab<K, V, T>,
    pub(super) capacity: usize,
    pub(super) reinsert: Reinsert,
    pub(super) when_full: WhenFull,
    /// How many entries had to go for another.
    pub(super) evicted: u64,
    max_weight: usize,
    weigh: Option<fn(&K, &V) -> usize>,
}

impl<K, V, T: Deadline> Table<K, V, T> {
    pub(super) fn new(capacity: usize) -> Self {
        Self {
            entries: Slab::new(),
            capacity: capacity.clamp(1, MAX_ENTRIES),
            reinsert: Reinsert::default(),
            when_full: WhenFull::default(),
            evicted: 0,
            max_weight: usize::MAX,
            weigh: None,
        }
    }

    pub(super) fn limit_weight(&mut self, max: usize, weigh: fn(&K, &V) -> usize) {
        self.entries.keep_weights(weigh);
        self.max_weight = max;
        self.weigh = Some(weigh);
    }

    pub(super) fn clear(&mut self) {
        self.entries = Slab::new();
        if let Some(weigh) = self.weigh {
            self.entries.keep_weights(weigh);
        }
    }

    /// Every entry: the pinned ones, then the others from the oldest on.
    pub(super) fn iter(&self) -> impl Iterator<Item = (&K, &V)> {
        let entries = &self.entries;
        let slots = entries.pinned_then_in_order();
        slots.map(|at| (entries.key(at), entries.value(at)))
    }

    fn weigh(&self, key: &K, value: &V) -> usize {
        self.weigh.map_or(0, |weigh| weigh(key, value))
    }

    /// The oldest entry but `held`, the one an insert is about to change.
    fn oldest_but(&self, held: Option<usize>) -> Option<usize> {
        self.entries.in_order().find(|&at| Some(at) != held)
    }

    /// Who has to go so that an entry of `weight` fits, and at least
    /// `at_least`. `None` if it does not fit whoever goes. Nothing changes
    /// yet, so a refused insert leaves the map as it was.
    fn in_the_way(
        &self,
        weight: usize,
        held: Option<usize>,
        at_least: usize,
        now: T,
        first: impl FnOnce(&Slab<K, V, T>, Option<usize>) -> Option<usize>,
    ) -> Option<Leaving> {
        let room = self.max_weight.checked_sub(weight)?;
        let mut others = self.entries.weight() - held.map_or(0, |at| self.entries.weight_of(at));
        if at_least == 0 && others <= room {
            return Some(Leaving::default());
        }
        let first = first(&self.entries, held);
        let by_age = self.entries.in_order();
        let mut next = first
            .into_iter()
            .chain(by_age.filter(|&at| Some(at) != first && Some(at) != held));
        let mut count = 0;
        while count < at_least || others > room {
            let at = next.next()?;
            if self.when_full == WhenFull::Refuse && !self.entries.has_expired(at, now) {
                return None;
            }
            others -= self.entries.weight_of(at);
            count += 1;
        }
        Some(Leaving { count, first })
    }
}

impl<K: Hash + Eq, V, T: Deadline> Table<K, V, T> {
    /// Insert, and hand back one pair that had to make way: the last to go,
    /// or the new one if it was turned away.
    pub(super) fn insert(
        &mut self,
        key: K,
        value: V,
        stay: Stay<T>,
        first: impl FnOnce(&Slab<K, V, T>, Option<usize>) -> Option<usize>,
    ) -> Option<(K, V)> {
        let mut gone = None;
        let gone_last = |pair| gone = Some(pair);
        let turned_away = self.admit(key, value, self.capacity, stay, first, gone_last);
        turned_away.err().or(gone)
    }

    /// Insert, and hand back all that had to go, or the new pair if it was
    /// turned away.
    pub(super) fn try_insert(
        &mut self,
        key: K,
        value: V,
        cap: usize,
        stay: Stay<T>,
    ) -> Result<Vec<(K, V)>, (K, V)> {
        let mut gone = Vec::new();
        self.admit(key, value, cap, stay, |_, _| None, |pair| gone.push(pair))?;
        Ok(gone)
    }

    /// Let a pair in, or give the entry under its key the new value. What had
    /// to go for it is passed to `gone`. A pair there is no room for comes
    /// back. An entry that has expired makes room for any other, and for a new
    /// one under its key in any case.
    ///
    /// From `cap` entries on, a new one costs an old one. It never costs more
    /// than one, however far below the number of entries `cap` is. The one
    /// `first` picks goes before the oldest; it is asked only if one has to go,
    /// and told the slot of the entry that is about to change, which stays.
    pub(super) fn admit(
        &mut self,
        key: K,
        value: V,
        cap: usize,
        stay: Stay<T>,
        first: impl FnOnce(&Slab<K, V, T>, Option<usize>) -> Option<usize>,
        mut gone: impl FnMut((K, V)),
    ) -> Result<(), (K, V)> {
        let weight = self.weigh(&key, &value);
        let found = self.entries.find(&key);
        let expired = found.filter(|&at| self.entries.has_expired(at, stay.from));
        let held = found.filter(|_| expired.is_none());
        let full = self.entries.len() >= cap.clamp(1, self.capacity);
        let at_least = usize::from(held.is_none() && (full || expired.is_some()));
        let first = |entries: &_, held| expired.or_else(|| first(entries, held));
        let Some(leaving) = self.in_the_way(weight, held, at_least, stay.from, first) else {
            return Err((key, value));
        };
        self.evicted += leaving.count as u64;
        if held.is_none() && leaving.count == 1 {
            // What an insert into a full map comes to, so it is the quick way.
            if let Some(at) = leaving.first.or(self.entries.oldest()) {
                gone(self.entries.replace(at, key, value, weight, stay.until));
                return Ok(());
            }
        }
        match self.let_go(leaving, held, gone) {
            Some(at) => {
                *self.entries.value_mut(at) = value;
                self.entries.set_weight(at, weight);
                if self.reinsert == Reinsert::Refresh {
                    self.entries.move_to_back(at);
                    self.entries.set_deadline(at, stay.until);
                }
            }
            None => {
                let (entries, until) = (&mut self.entries, stay.until);
                entries.push(key, value, weight, until, self.capacity);
            }
        }
        Ok(())
    }

    /// Change the value in this slot and weigh its entry again. Hands back what
    /// had to go for it, or the entry itself if it does not fit any more.
    pub(super) fn update(&mut self, at: usize, now: T, change: impl FnOnce(&mut V)) -> Vec<(K, V)> {
        change(self.entries.value_mut(at));
        let weight = self.weigh(self.entries.key(at), self.entries.value(at));
        let mut gone = Vec::new();
        match self.in_the_way(weight, Some(at), 0, now, |_, _| None) {
            Some(leaving) => {
                self.evicted += leaving.count as u64;
                if let Some(at) = self.let_go(leaving, Some(at), |pair| gone.push(pair)) {
                    self.entries.set_weight(at, weight);
                }
            }
            None => gone.push(self.entries.remove(at)),
        }
        gone
    }

    pub(super) fn remove(&mut self, key: &K) -> Option<V> {
        let at = self.entries.find(key)?;
        Some(self.entries.remove(at).1)
    }

    pub(super) fn is_pinned(&self, key: &K) -> bool {
        let found = self.entries.find(key);
        found.is_some_and(|at| self.entries.is_pinned(at))
    }

    /// Take out those who have to go. Returns the slot `held` has afterwards.
    fn let_go(
        &mut self,
        leaving: Leaving,
        mut held: Option<usize>,
        mut gone: impl FnMut((K, V)),
    ) -> Option<usize> {
        let mut first = leaving.first;
        for _ in 0..leaving.count {
            let Some(at) = first.take().or_else(|| self.oldest_but(held)) else {
                break;
            };
            gone(self.entries.remove(at));
            if held == Some(self.entries.len()) {
                // The last entry has moved into the freed slot.
                held = Some(at);
            }
        }
        held
    }
}
