//! The maps against models written the slow and obvious way.
//!
//! A model is a plain list, oldest entry first, and every operation scans it.
//! Random operation sequences run on the map and on the model side by side,
//! and after each one everything a caller can see has to agree. Keys and
//! capacities are small on purpose: that is where refreshes, evictions and
//! removals meet on the same few entries.

extern crate std;

use std::prelude::v1::*;

use proptest::prelude::*;

use super::{BoundedMap, EVICTION_SCAN};

fn config(cases: u32) -> ProptestConfig {
    ProptestConfig {
        cases,
        // A failing case is printed. Writing it to a file would fail on wasm.
        failure_persistence: None,
        ..ProptestConfig::default()
    }
}

/// `BoundedMap` as one list, oldest first.
struct Model {
    entries: Vec<(u16, u16)>,
    capacity: usize,
}

impl Model {
    fn position(&self, key: u16) -> Option<usize> {
        self.entries.iter().position(|(k, _)| *k == key)
    }

    fn insert(
        &mut self,
        key: u16,
        value: u16,
        prefer: impl Fn(u16, u16) -> bool,
    ) -> Option<(u16, u16)> {
        if let Some(at) = self.position(key) {
            self.entries.remove(at);
            self.entries.push((key, value));
            return None;
        }
        let evicted = (self.entries.len() == self.capacity).then(|| {
            let victim = self
                .entries
                .iter()
                .take(EVICTION_SCAN)
                .position(|(k, v)| prefer(*k, *v))
                .unwrap_or(0);
            self.entries.remove(victim)
        });
        self.entries.push((key, value));
        evicted
    }

    fn drain(&mut self, keep: impl Fn(u16, u16) -> bool) -> Vec<(u16, u16)> {
        let (kept, dropped) = self.entries.drain(..).partition(|(k, v)| keep(*k, *v));
        self.entries = kept;
        dropped
    }
}

#[derive(Debug, Clone)]
enum Op {
    Insert(u16, u16),
    /// Prefers to evict an entry whose value the last number divides.
    InsertPreferring(u16, u16, u16),
    InsertIfAbsent(u16, u16),
    Remove(u16),
    Overwrite(u16, u16),
    /// Keeps the values that leave a remainder.
    Retain(u16),
    DrainRejected(u16),
    Clear,
}

/// `often` is how much more often one entry is touched than all of them: a
/// large map only fills up if few sweeps come in between.
fn op(keys: u16, often: u32) -> impl Strategy<Value = Op> {
    let (key, value) = (0..keys, any::<u16>());
    // Rare enough for the eviction scan to find none among the oldest.
    let divisor = prop_oneof![Just(2u16), Just(64)];
    prop_oneof![
        8 * often => (key.clone(), value).prop_map(|(k, v)| Op::Insert(k, v)),
        4 * often => (key.clone(), value, divisor)
            .prop_map(|(k, v, n)| Op::InsertPreferring(k, v, n)),
        3 * often => (key.clone(), value).prop_map(|(k, v)| Op::InsertIfAbsent(k, v)),
        3 * often => key.clone().prop_map(Op::Remove),
        2 * often => (key, value).prop_map(|(k, v)| Op::Overwrite(k, v)),
        1 => (2u16..5).prop_map(Op::Retain),
        1 => (2u16..5).prop_map(Op::DrainRejected),
        1 => Just(Op::Clear),
    ]
}

/// Everything a caller can read, against the model.
fn assert_same(map: &BoundedMap<u16, u16>, model: &Model, keys: u16) -> Result<(), TestCaseError> {
    map.entries.check();
    prop_assert_eq!(map.len(), model.entries.len());
    prop_assert_eq!(map.is_empty(), model.entries.is_empty());
    prop_assert_eq!(map.capacity(), model.capacity);
    let listed: Vec<(u16, u16)> = map.iter().map(|(k, v)| (*k, *v)).collect();
    prop_assert_eq!(&listed, &model.entries, "iter runs oldest first");
    prop_assert!(map.keys().eq(listed.iter().map(|(k, _)| k)));
    prop_assert!(map.values().eq(listed.iter().map(|(_, v)| v)));
    for key in 0..keys {
        let expected = model.position(key).map(|at| model.entries[at].1);
        prop_assert_eq!(map.get(&key).copied(), expected);
        prop_assert_eq!(map.contains_key(&key), expected.is_some());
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

fn run(capacity: usize, keys: u16, ops: &[Op]) -> Result<(), TestCaseError> {
    let mut map = BoundedMap::new(capacity);
    let mut model = Model {
        entries: Vec::new(),
        capacity,
    };
    for op in ops {
        match *op {
            Op::Insert(k, v) => {
                prop_assert_eq!(map.insert(k, v), model.insert(k, v, |_, _| false));
            }
            Op::InsertPreferring(k, v, n) => prop_assert_eq!(
                map.insert_preferring(k, v, |_, v| v % n == 0),
                model.insert(k, v, |_, v| v % n == 0)
            ),
            Op::InsertIfAbsent(k, v) => {
                let absent = model.position(k).is_none();
                if absent {
                    model.insert(k, v, |_, _| false);
                }
                prop_assert_eq!(map.insert_if_absent(k, v), absent);
            }
            Op::Remove(k) => {
                let removed = model.position(k).map(|at| model.entries.remove(at).1);
                prop_assert_eq!(map.remove(&k), removed);
            }
            Op::Overwrite(k, v) => {
                let slot = model.position(k).map(|at| &mut model.entries[at].1);
                let held = map.get_mut(&k);
                prop_assert_eq!(&held, &slot);
                if let (Some(held), Some(slot)) = (held, slot) {
                    (*held, *slot) = (v, v);
                }
            }
            Op::Retain(n) => {
                model.drain(|_, v| v % n != 0);
                map.retain(|_, v| v % n != 0);
            }
            Op::DrainRejected(n) => prop_assert_eq!(
                map.drain_rejected(|_, v| v % n != 0),
                model.drain(|_, v| v % n != 0)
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
    #![proptest_config(config(512))]

    #[test]
    fn a_bounded_map_does_what_the_list_does(
        capacity in 1usize..8,
        ops in prop::collection::vec(op(12, 1), 1..120),
    ) {
        run(capacity, 12, &ops)?;
    }
}

proptest! {
    #![proptest_config(config(48))]

    /// Large enough for the eviction scan to end before the map does.
    #[test]
    fn a_map_longer_than_the_eviction_scan_does_what_the_list_does(
        capacity in EVICTION_SCAN..EVICTION_SCAN + 6,
        ops in prop::collection::vec(op(160, 100), 200..600),
    ) {
        run(capacity, 160, &ops)?;
    }
}
