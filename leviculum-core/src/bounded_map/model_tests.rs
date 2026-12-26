//! The maps against models written the slow and obvious way.
//!
//! A model is a plain list, oldest entry first, and every operation scans it.
//! It makes room the other way round than the map does: it puts the new entry
//! in, lets others go until everything fits, and restores the list if that
//! fails. Random operation sequences run on the map and on the model side by
//! side, and after each one everything a caller can see has to agree. Keys,
//! limits and weights are small on purpose: that is where refreshes,
//! evictions, removals and refusals meet on the same few entries.

extern crate std;

use std::cell::Cell;
use std::prelude::v1::*;

use proptest::prelude::*;

use super::{BoundedMap, Reinsert, WhenFull};

pub(super) type Pair = (u16, u16);

pub(super) fn config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        // A failing case is printed. Writing it to a file would fail on wasm.
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

pub(super) fn weigh(_key: &u16, value: &u16) -> usize {
    usize::from(value % 8)
}

/// What a map was told to do when it was made.
#[derive(Debug, Clone, Copy)]
pub(super) struct Rules {
    pub(super) capacity: usize,
    pub(super) reinsert: Reinsert,
    pub(super) when_full: WhenFull,
    pub(super) max_weight: Option<usize>,
    /// How long an entry stays. `u64::MAX` in a map without a clock.
    pub(super) ttl: u64,
}

pub(super) fn rules(capacity: impl Strategy<Value = usize>) -> impl Strategy<Value = Rules> {
    let reinsert = prop_oneof![Just(Reinsert::Refresh), Just(Reinsert::KeepPosition)];
    let when_full = prop_oneof![2 => Just(WhenFull::Evict), 1 => Just(WhenFull::Refuse)];
    (capacity, reinsert, when_full, prop::option::of(0usize..24)).prop_map(
        |(capacity, reinsert, when_full, max_weight)| Rules {
            capacity,
            reinsert,
            when_full,
            max_weight,
            ttl: u64::MAX,
        },
    )
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Entry {
    pub(super) key: u16,
    pub(super) value: u16,
    /// As it was when the entry was last weighed.
    weight: usize,
    pub(super) deadline: u64,
    /// Where a pinned entry stands in the list means nothing.
    pub(super) pinned: bool,
}

impl Entry {
    fn set(&mut self, value: u16) {
        self.value = value;
        self.weight = weigh(&self.key, &value);
    }

    pub(super) fn has_expired(&self, now: u64) -> bool {
        !self.pinned && self.deadline <= now
    }

    pub(super) fn pair(self) -> Pair {
        (self.key, self.value)
    }
}

/// A map as one list, oldest first.
pub(super) struct Model {
    pub(super) entries: Vec<Entry>,
    pub(super) rules: Rules,
}

impl Model {
    pub(super) fn position(&self, key: u16) -> Option<usize> {
        self.entries.iter().position(|e| e.key == key)
    }

    pub(super) fn value(&self, key: u16) -> Option<u16> {
        self.position(key).map(|at| self.entries[at].value)
    }

    pub(super) fn weight(&self) -> usize {
        self.entries.iter().map(|e| e.weight).sum()
    }

    fn too_heavy(&self) -> bool {
        self.rules.max_weight.is_some_and(|max| self.weight() > max)
    }

    pub(super) fn remove(&mut self, key: u16) -> Option<u16> {
        let at = self.position(key)?;
        Some(self.entries.remove(at).value)
    }

    /// When an entry that comes now expires, not before one that is here.
    pub(super) fn deadline(&self, now: u64) -> u64 {
        let others = self.entries.iter().filter(|e| !e.pinned);
        let latest = others.map(|e| e.deadline).max().unwrap_or(0);
        now.saturating_add(self.rules.ttl).max(latest)
    }

    /// Moves an entry to the end of the list, with a new deadline.
    pub(super) fn refresh(&mut self, at: usize, deadline: u64) {
        let entry = self.entries.remove(at);
        self.entries.push(Entry { deadline, ..entry });
    }

    /// Lets one entry go for the one under `key`. `false` if none may.
    fn make_room(
        &mut self,
        key: u16,
        now: u64,
        prefer: impl Fn(u16) -> bool,
        gone: &mut Vec<Pair>,
    ) -> bool {
        let others = || self.entries.iter().filter(|e| e.key != key && !e.pinned);
        let preferred = others().find(|e| gone.is_empty() && prefer(e.value));
        let Some(victim) = preferred.or_else(|| others().next()).copied() else {
            return false;
        };
        if self.rules.when_full == WhenFull::Refuse && !victim.has_expired(now) {
            return false;
        }
        self.remove(victim.key);
        gone.push(victim.pair());
        true
    }

    /// What had to go for the pair, or the pair if there is no room for it.
    pub(super) fn insert(
        &mut self,
        key: u16,
        value: u16,
        cap: usize,
        now: u64,
        prefer: impl Fn(u16) -> bool,
    ) -> Result<Vec<Pair>, Pair> {
        let before = self.entries.clone();
        let full = self.entries.len() >= cap.clamp(1, self.rules.capacity);
        let deadline = self.deadline(now);
        let mut gone = Vec::new();
        if let Some(at) = self
            .position(key)
            .filter(|&at| self.entries[at].has_expired(now))
        {
            gone.push(self.entries.remove(at).pair());
        }
        let is_new = self.position(key).is_none();
        if let Some(at) = self.position(key) {
            self.entries[at].set(value);
            if self.rules.reinsert == Reinsert::Refresh {
                self.refresh(at, deadline);
            }
        } else {
            self.entries.push(Entry {
                key,
                value,
                weight: weigh(&key, &value),
                deadline,
                pinned: false,
            });
        }
        while (is_new && full && gone.is_empty()) || self.too_heavy() {
            if !self.make_room(key, now, &prefer, &mut gone) {
                self.entries = before;
                return Err((key, value));
            }
        }
        Ok(gone)
    }

    /// What had to go for the new value: others, or the entry itself.
    pub(super) fn update(&mut self, key: u16, value: u16, now: u64) -> Option<Vec<Pair>> {
        let at = self.position(key)?;
        self.entries[at].set(value);
        let before = self.entries.clone();
        let mut gone = Vec::new();
        while self.too_heavy() {
            if !self.make_room(key, now, |_| false, &mut gone) {
                self.entries = before;
                self.remove(key);
                return Some(vec![(key, value)]);
            }
        }
        Some(gone)
    }

    pub(super) fn drain(&mut self, keep: impl Fn(u16) -> bool) -> Vec<Pair> {
        let entries = self.entries.drain(..);
        let (kept, dropped): (Vec<Entry>, Vec<Entry>) = entries.partition(|e| keep(e.value));
        self.entries = kept;
        dropped.into_iter().map(Entry::pair).collect()
    }
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u16, u16),
    TryInsert(u16, u16),
    InsertWithCap(u16, u16, usize),
    /// Prefers to evict an entry whose value the third number divides, of as
    /// many of the oldest as the last one says.
    InsertPreferring(u16, u16, u16, usize),
    InsertIfAbsent(u16, u16),
    Update(u16, u16),
    /// Behind the back of the weight.
    Overwrite(u16, u16),
    Remove(u16),
    Take(u16),
    PopOldest,
    /// Takes the oldest entries as long as they do not divide.
    PopOldestWhile(u16),
    /// Keeps the values that leave a remainder.
    Retain(u16),
    DrainRejected(u16),
    Clear,
}

/// `often` is how much more often one entry is touched than all of them: a
/// large map only fills up if few sweeps come in between.
fn op(keys: u16, often: u32) -> impl Strategy<Value = Op> {
    let pair = || (0..keys, any::<u16>());
    // Rare enough for the eviction scan to find none among the oldest.
    let divisor = prop_oneof![Just(2u16), Just(64)];
    prop_oneof![
        8 * often => pair().prop_map(|(k, v)| Op::Insert(k, v)),
        4 * often => pair().prop_map(|(k, v)| Op::TryInsert(k, v)),
        3 * often => (pair(), 0..10usize).prop_map(|((k, v), cap)| Op::InsertWithCap(k, v, cap)),
        4 * often => (pair(), divisor, prop_oneof![1..4usize, Just(usize::MAX)])
            .prop_map(|((k, v), n, among)| Op::InsertPreferring(k, v, n, among)),
        3 * often => pair().prop_map(|(k, v)| Op::InsertIfAbsent(k, v)),
        3 * often => pair().prop_map(|(k, v)| Op::Update(k, v)),
        2 * often => pair().prop_map(|(k, v)| Op::Overwrite(k, v)),
        2 * often => (0..keys).prop_map(Op::Remove),
        often => (0..keys).prop_map(Op::Take),
        often => Just(Op::PopOldest),
        often => (2u16..5).prop_map(Op::PopOldestWhile),
        1 => (2u16..5).prop_map(Op::Retain),
        1 => (2u16..5).prop_map(Op::DrainRejected),
        1 => Just(Op::Clear),
    ]
}

/// Everything a caller can read, against the model.
fn assert_same(map: &BoundedMap<u16, u16>, model: &Model, keys: u16) -> Result<(), TestCaseError> {
    map.table.entries.check();
    prop_assert_eq!(map.len(), model.entries.len());
    prop_assert_eq!(map.is_empty(), model.entries.is_empty());
    prop_assert_eq!(map.capacity(), model.rules.capacity);
    let weight = model.rules.max_weight.map_or(0, |_| model.weight());
    prop_assert_eq!(map.weight(), weight);
    let listed: Vec<Pair> = map.iter().map(|(k, v)| (*k, *v)).collect();
    let expected: Vec<Pair> = model.entries.iter().map(|e| e.pair()).collect();
    prop_assert_eq!(&listed, &expected, "iter runs oldest first");
    prop_assert!(map.keys().eq(listed.iter().map(|(k, _)| k)));
    prop_assert!(map.values().eq(listed.iter().map(|(_, v)| v)));
    for key in 0..keys {
        prop_assert_eq!(map.get(&key).copied(), model.value(key));
        prop_assert_eq!(map.contains_key(&key), model.value(key).is_some());
    }
    let mut sorted = listed;
    sorted.sort_unstable();
    prop_assert!(map
        .iter_after(None)
        .map(|(k, v)| (*k, *v))
        .eq(sorted.iter().copied()));
    let middle = keys / 2;
    prop_assert!(map
        .iter_after(Some(&middle))
        .map(|(k, v)| (*k, *v))
        .eq(sorted.iter().copied().filter(|(k, _)| *k > middle)));
    Ok(())
}

/// What a map that knows pins has to list: those entries in any order, then
/// the others from the oldest on.
pub(super) fn assert_lists(mut listed: Vec<Pair>, model: &Model) -> Result<(), TestCaseError> {
    let (mut pinned, others): (Vec<Entry>, Vec<Entry>) =
        model.entries.iter().partition(|e| e.pinned);
    prop_assert_eq!(listed.len(), model.entries.len());
    listed[..pinned.len()].sort_unstable();
    pinned.sort_unstable_by_key(|e| e.key);
    let expected = pinned.iter().chain(&others).map(|e| e.pair());
    prop_assert_eq!(listed, expected.collect::<Vec<Pair>>());
    Ok(())
}

/// What an insert that names one pair says of an outcome.
pub(super) fn one_pair(outcome: Result<Vec<Pair>, Pair>) -> Option<Pair> {
    match outcome {
        Ok(mut gone) => gone.pop(),
        Err(refused) => Some(refused),
    }
}

fn run(rules: Rules, keys: u16, ops: &[Op]) -> Result<(), TestCaseError> {
    let mut map = BoundedMap::new(rules.capacity)
        .on_reinsert(rules.reinsert)
        .when_full(rules.when_full);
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
            Op::InsertPreferring(k, v, n, among) => {
                let asked = Cell::new(0);
                let prefer = |v| asked.replace(asked.get() + 1) < among && v % n == 0;
                let expected = one_pair(model.insert(k, v, rules.capacity, 0, prefer));
                let evicted = match among {
                    usize::MAX => map.insert_preferring(k, v, |_, v| v % n == 0),
                    _ => map.insert_preferring_among(among, k, v, |_, v| v % n == 0),
                };
                prop_assert_eq!(evicted, expected);
            }
            Op::InsertIfAbsent(k, v) => {
                let expected = model.position(k).is_none()
                    && model.insert(k, v, rules.capacity, 0, |_| false).is_ok();
                prop_assert_eq!(map.insert_if_absent(k, v), expected);
            }
            Op::Update(k, v) => {
                prop_assert_eq!(map.update(&k, |held| *held = v), model.update(k, v, 0));
            }
            Op::Overwrite(k, v) => {
                let held = map.get_mut(&k);
                prop_assert_eq!(held.as_deref().copied(), model.value(k));
                if let (Some(held), Some(at)) = (held, model.position(k)) {
                    (*held, model.entries[at].value) = (v, v);
                }
            }
            Op::Remove(k) => prop_assert_eq!(map.remove(&k), model.remove(k)),
            Op::Take(k) => prop_assert_eq!(map.take(&k), model.remove(k)),
            Op::PopOldest => {
                let oldest = model.entries.first().map(|e| e.pair());
                model.entries.drain(..1.min(model.entries.len()));
                prop_assert_eq!(map.pop_oldest(), oldest);
            }
            Op::PopOldestWhile(n) => {
                let stays = |e: &Entry| e.value.is_multiple_of(n);
                let first = model.entries.iter().position(stays);
                let gone = model.entries.drain(..first.unwrap_or(model.entries.len()));
                prop_assert!(map
                    .pop_oldest_while(|_, v| v % n != 0)
                    .eq(gone.map(Entry::pair)));
            }
            Op::Retain(n) => {
                model.drain(|v| v % n != 0);
                map.retain(|_, v| v % n != 0);
            }
            Op::DrainRejected(n) => prop_assert_eq!(
                map.drain_rejected(|_, v| v % n != 0),
                model.drain(|v| v % n != 0)
            ),
            Op::Clear => {
                model.entries.clear();
                map.clear();
            }
        }
        assert_same(&map, &model, keys)?;
    }
    Ok(())
}

proptest! {
    #![proptest_config(config(1024))]

    #[test]
    fn a_bounded_map_does_what_the_list_does(
        rules in rules(1usize..8),
        ops in prop::collection::vec(op(12, 1), 1..120),
    ) {
        run(rules, 12, &ops)?;
    }
}

proptest! {
    #![proptest_config(config(48))]

    /// Large enough that whoever has to go is often far from the oldest.
    #[test]
    fn a_long_map_does_what_the_list_does(
        capacity in 64usize..70,
        ops in prop::collection::vec(op(160, 100), 200..600),
    ) {
        let rules = Rules {
            capacity,
            reinsert: Reinsert::Refresh,
            when_full: WhenFull::Evict,
            max_weight: None,
            ttl: u64::MAX,
        };
        run(rules, 160, &ops)?;
    }
}
