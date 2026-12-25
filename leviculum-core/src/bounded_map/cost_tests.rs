//! What an operation costs as the map grows.

extern crate std;

use core::cell::Cell;
use core::cmp::Ordering;
use core::hash::{Hash, Hasher};

use super::BoundedMap;

std::thread_local! {
    static KEY_WORK: Cell<u64> = const { Cell::new(0) };
}

fn count_key_work() {
    KEY_WORK.with(|n| n.set(n.get() + 1));
}

/// A key that counts every time it is hashed or compared. Counted work is the
/// same on a busy machine as on an idle one, which a clock is not.
#[derive(Clone, Copy, Debug)]
struct Counted(u64);

impl Hash for Counted {
    fn hash<H: Hasher>(&self, state: &mut H) {
        count_key_work();
        self.0.hash(state);
    }
}

impl PartialEq for Counted {
    fn eq(&self, other: &Self) -> bool {
        count_key_work();
        self.0 == other.0
    }
}

impl Eq for Counted {}

impl Ord for Counted {
    fn cmp(&self, other: &Self) -> Ordering {
        count_key_work();
        self.0.cmp(&other.0)
    }
}

impl PartialOrd for Counted {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}

/// Key operations per call of `op`, averaged over four times the capacity:
/// long enough for the index to have cleaned up after itself.
fn work_per_call(capacity: u64, mut op: impl FnMut(&mut BoundedMap<Counted, u64>, u64)) -> u64 {
    let mut map = BoundedMap::new(capacity as usize);
    for n in 0..capacity {
        map.insert(Counted(n), n);
    }
    let calls = 4 * capacity;
    KEY_WORK.with(|n| n.set(0));
    for n in 0..calls {
        op(&mut map, n);
    }
    assert_eq!(map.len() as u64, capacity, "the map stayed full");
    KEY_WORK.with(Cell::get).div_ceil(calls)
}

/// +ciris (leviculum#124): on a full map an insert and a refresh each do a
/// fixed handful of key operations, at a hundred entries and at a hundred
/// thousand alike.
#[test]
fn an_insert_and_a_refresh_at_capacity_do_not_grow_with_the_map() {
    for capacity in [100, 3_000, 100_000] {
        let insert = work_per_call(capacity, |map, n| {
            let evicted = map.insert(Counted(capacity + n), n);
            assert_eq!(evicted.map(|(k, _)| k.0), Some(n), "the oldest goes");
        });
        let refresh = work_per_call(capacity, |map, n| {
            assert!(map.insert(Counted(n * 7 % capacity), n).is_none());
        });
        assert!(
            insert <= 8 && refresh <= 8,
            "at {capacity} entries an insert takes {insert} key operations and a refresh {refresh}"
        );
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
