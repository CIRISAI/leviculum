//! What an operation costs as the map grows.

extern crate std;

use std::prelude::v1::*;

use core::cell::Cell;
use core::cmp::Ordering;
use core::hash::{Hash, Hasher};

use super::{
    BoundedMap, Denied, ExpiringMap, LruMap, RateRule, RateWindow, Reinsert, WhenFull, WindowStart,
};

std::thread_local! {
    static WORK: Cell<u64> = const { Cell::new(0) };
}

/// Called for each key operation, and by the slab for each step along the
/// order and each look at a deadline.
pub(super) fn count_work() {
    WORK.with(|n| n.set(n.get() + 1));
}

/// A key that counts every time it is hashed or compared. Counted work is the
/// same on a busy machine as on an idle one, which a clock is not.
#[derive(Clone, Copy, Debug)]
struct Counted(u64);

impl Hash for Counted {
    fn hash<H: Hasher>(&self, state: &mut H) {
        count_work();
        self.0.hash(state);
    }
}

impl PartialEq for Counted {
    fn eq(&self, other: &Self) -> bool {
        count_work();
        self.0 == other.0
    }
}

impl Eq for Counted {}

impl Ord for Counted {
    fn cmp(&self, other: &Self) -> Ordering {
        count_work();
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for Counted {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Work per call of `op` on a map that was filled first, averaged over four
/// times the capacity: long enough for the index to have cleaned up after
/// itself.
fn work_per_call(
    mut map: BoundedMap<Counted, u64>,
    mut op: impl FnMut(&mut BoundedMap<Counted, u64>, u64),
) -> u64 {
    let capacity = map.capacity() as u64;
    for n in 0..capacity {
        map.insert(Counted(n), n);
    }
    let calls = 4 * capacity;
    WORK.with(|n| n.set(0));
    for n in 0..calls {
        op(&mut map, n);
    }
    assert_eq!(map.len() as u64, capacity, "the map stayed full");
    WORK.with(Cell::get).div_ceil(calls)
}

/// +ciris (leviculum#124): on a full map an insert and a refresh each do a
/// fixed handful of key operations, at a hundred entries and at a hundred
/// thousand alike.
#[test]
fn an_insert_and_a_refresh_at_capacity_do_not_grow_with_the_map() {
    for capacity in [100, 3_000, 100_000] {
        let map = || BoundedMap::new(capacity as usize);
        let insert = work_per_call(map(), |map, n| {
            let evicted = map.insert(Counted(capacity + n), n);
            assert_eq!(evicted.map(|(k, _)| k.0), Some(n), "the oldest goes");
        });
        let refresh = work_per_call(map(), |map, n| {
            assert!(map.insert(Counted(n * 7 % capacity), n).is_none());
        });
        assert!(
            insert <= 8 && refresh <= 8,
            "at {capacity} entries an insert takes {insert} key operations and a refresh {refresh}"
        );
    }
}

/// Nor does what the other rules make of an insert.
#[test]
fn no_rule_makes_an_insert_grow_with_the_map() {
    for capacity in [100, 10_000] {
        let map = || BoundedMap::new(capacity as usize);
        let weighted = || map().max_weight(capacity as usize, |_, _| 1);
        let new = |n| Counted(capacity + n);
        let known = |n| Counted(n * 7 % capacity);
        let work = [
            work_per_call(map().on_reinsert(Reinsert::KeepPosition), |map, n| {
                assert!(map.insert(known(n), n).is_none());
            }),
            work_per_call(map().when_full(WhenFull::Refuse), |map, n| {
                assert!(map.try_insert(new(n), n).is_err());
            }),
            work_per_call(map(), |map, n| {
                let evicted = map.insert_with_cap(new(n), n, 50).unwrap();
                assert_eq!(evicted.len(), 1);
            }),
            work_per_call(weighted(), |map, n| {
                assert_eq!(map.try_insert(new(n), n).unwrap().len(), 1);
            }),
            work_per_call(weighted(), |map, n| {
                assert!(map.update(&known(n), |v| *v = n).unwrap().is_empty());
            }),
        ];
        assert!(
            work.iter().all(|calls| *calls <= 12),
            "at {capacity} entries: {work:?}"
        );
    }
}

/// Expiry costs what there is to expire, not what the map holds.
#[test]
fn expiry_does_not_grow_with_the_map() {
    for capacity in [100, 10_000] {
        let mut map = ExpiringMap::new(capacity as usize, capacity);
        for n in 0..capacity {
            map.insert(Counted(n), n, n);
        }
        WORK.with(|n| n.set(0));
        assert_eq!(map.next_expiry(), Some(capacity));
        assert_eq!(map.expire(capacity - 1).count(), 0);
        let expired: Vec<u64> = map.expire(capacity + 2).map(|(_, n)| n).collect();
        assert_eq!(expired, [0, 1, 2]);
        let work = WORK.with(Cell::get);
        assert!(work <= 16, "at {capacity} entries: {work}");

        let mut map = BoundedMap::new(capacity as usize);
        for n in 0..capacity {
            map.insert(Counted(n), n);
        }
        WORK.with(|n| n.set(0));
        let expired = map.pop_oldest_while(|key, _| *key < Counted(3)).count();
        let work = WORK.with(Cell::get);
        assert_eq!(expired, 3);
        assert!(work <= 16, "at {capacity} entries: {work}");
    }
}

/// Using an entry costs the same in any map, and so does evicting one past
/// those that are pinned.
#[test]
fn an_lru_map_does_not_get_slower_as_it_grows() {
    for capacity in [100, 10_000] {
        let mut map = LruMap::new(capacity as usize);
        for n in 0..capacity {
            map.insert(Counted(n), n);
        }
        // The cold half is pinned, and what comes after it may not go at once.
        for n in 0..capacity / 2 {
            assert!(map.pin(&Counted(n)));
        }
        WORK.with(|n| n.set(0));
        assert_eq!(map.get(&Counted(capacity - 2)), Some(&(capacity - 2)));
        let evicted = map.evict_lru_where(|_, n| *n > capacity / 2 + 1);
        assert_eq!(evicted.map(|(_, n)| n), Some(capacity / 2 + 2));
        let work = WORK.with(Cell::get);
        assert!(work <= 16, "at {capacity} entries: {work}");
    }
}

/// A charge costs the same however many keys there are, also when their
/// windows have all ended at once.
#[test]
fn a_charge_does_not_grow_with_the_keys() {
    for max_keys in [100, 10_000] {
        let mut limiter = RateWindow::new(RateRule {
            limit: 1,
            window: 1_000,
            start: WindowStart::Aligned,
            denied: Denied::Ignore,
            max_keys: max_keys as usize,
            when_full: WhenFull::Evict,
        });
        for n in 0..max_keys {
            assert!(limiter.charge(Counted(n), 1, 0));
        }
        for (key, now) in [(max_keys, 1), (max_keys + 1, 1_000)] {
            WORK.with(|n| n.set(0));
            assert!(limiter.charge(Counted(key), 1, now));
            let work = WORK.with(Cell::get);
            assert!(work <= 24, "at {max_keys} keys: {work}");
        }
    }
}

/// A full map has no room to spare but in its index, and a burst that has
/// passed does not keep its memory.
#[test]
fn a_map_holds_no_more_memory_than_its_entries_need() {
    const ENTRY: usize = 8 + 8 + 8; // key, value, neighbours
    const CAPACITY: usize = 1_025; // where doubling would end at 2 048
    let mut map: BoundedMap<u64, u64> = BoundedMap::new(CAPACITY);
    assert_eq!(map.heap_bytes(), 0);
    for n in 0..5_000 {
        map.insert(n, n);
    }
    let full = map.heap_bytes();
    // The index holds 5 bytes a bucket, and at most 4.6 buckets an entry.
    assert!(
        full > CAPACITY * ENTRY && full < CAPACITY * (ENTRY + 23),
        "{full}"
    );

    map.retain(|n, _| n % 100 == 0);
    assert_eq!(map.len(), 10);
    assert!(map.heap_bytes() < full / 20, "{}", map.heap_bytes());
    map.clear();
    assert_eq!(map.heap_bytes(), 0);
}
