//! How much each key may do in a while (+ciris leviculum#124).

use core::hash::Hash;

use super::expiring::ExpiringMap;
use super::table::WhenFull;

/// When the window of a key starts.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum WindowStart {
    /// With the first charge, so each key has windows of its own.
    FirstUse,
    /// At the multiples of the window's length, at the same time for every
    /// key: a limit per calendar hour, for example.
    Aligned,
}

/// What a charge that is turned down adds to the count.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum Denied {
    /// Nothing. A smaller charge may still fit.
    Ignore,
    /// As much as any other. Whoever overdraws gets nothing more until the
    /// window ends.
    Count,
}

/// The rule of a [`RateWindow`]. Each field is a decision, so none has a
/// default.
#[derive(Clone, Copy, Debug)]
pub struct RateRule {
    /// How much a key may be charged in one window.
    pub limit: u64,
    /// The length of a window, in the unit of the caller's clock. 0 is raised
    /// to 1.
    pub window: u64,
    pub start: WindowStart,
    pub denied: Denied,
    /// How many keys have a window at a time. 0 is raised to 1.
    pub max_keys: usize,
    /// What a charge does for one key more than that. [`WhenFull::Evict`]
    /// forgets the oldest window, so its key starts afresh: a way round the
    /// limit for whoever can make up keys. [`WhenFull::Refuse`] turns the new
    /// key down, so whoever makes up keys locks others out for a window.
    /// Windows that have ended make room under either.
    pub when_full: WhenFull,
}

/// A limit per key and window of time.
///
/// ```
/// use leviculum_core::bounded_map::{Denied, RateRule, RateWindow, WhenFull, WindowStart};
///
/// // 100 bytes a second from each peer.
/// let mut inbound = RateWindow::new(RateRule {
///     limit: 100,
///     window: 1_000,
///     start: WindowStart::FirstUse,
///     denied: Denied::Ignore,
///     max_keys: 256,
///     when_full: WhenFull::Refuse,
/// });
/// assert!(inbound.charge("peer", 60, 0));
/// assert!(!inbound.charge("peer", 60, 10)); // all of it or nothing
/// assert!(inbound.charge("peer", 40, 20));
/// assert_eq!(inbound.count(&"peer", 20), 100);
/// assert!(inbound.charge("peer", 100, 1_000)); // the next window
/// ```
pub struct RateWindow<K> {
    counts: ExpiringMap<K, u64>,
    rule: RateRule,
}

impl<K> RateWindow<K> {
    pub fn new(rule: RateRule) -> Self {
        let window = rule.window.max(1);
        Self {
            counts: ExpiringMap::new(rule.max_keys, window).when_full(rule.when_full),
            rule: RateRule { window, ..rule },
        }
    }

    /// The keys with a window in memory. One that has ended may still be here.
    pub fn len(&self) -> usize {
        self.counts.len()
    }

    pub fn is_empty(&self) -> bool {
        self.counts.is_empty()
    }

    /// The bytes held from the allocator, on top of what the keys own.
    pub fn heap_bytes(&self) -> usize {
        self.counts.heap_bytes()
    }

    /// When a window that starts now ends.
    fn end(&self, now: u64) -> u64 {
        let window = self.rule.window;
        let start = match self.rule.start {
            WindowStart::FirstUse => now,
            WindowStart::Aligned => now - now % window,
        };
        start.saturating_add(window)
    }
}

impl<K: Hash + Eq> RateWindow<K> {
    /// Charge a key with `n`, all of it or nothing. `true` if it is within the
    /// limit.
    #[must_use = "a charge that is turned down has to stop something"]
    pub fn charge(&mut self, key: K, n: u64, now: u64) -> bool {
        // Two out for at most one in: what a burst of keys leaves behind goes
        // as the map is used, and no single charge pays for all of it.
        self.counts.expire(now).take(2).for_each(drop);
        let before = self.count(&key, now);
        let granted = n <= self.rule.limit.saturating_sub(before);
        if !granted && self.rule.denied == Denied::Ignore {
            return false;
        }
        let after = before.saturating_add(n);
        let kept = match self.counts.get_mut(&key, now) {
            Some(count) => {
                *count = after;
                true
            }
            None => n == 0 || self.counts.insert_until(key, after, now, self.end(now)),
        };
        granted && kept
    }

    /// What a key has been charged in its current window.
    pub fn count(&self, key: &K, now: u64) -> u64 {
        self.counts.get(key, now).copied().unwrap_or(0)
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::prelude::v1::*;

    use proptest::prelude::*;

    use super::super::model_tests::config;
    use super::*;

    /// A window as the list of the charges that counted in it.
    struct Window {
        key: u8,
        end: u64,
        charges: Vec<u64>,
    }

    /// Every window that has not ended, the oldest first.
    struct Model {
        windows: Vec<Window>,
        rule: RateRule,
    }

    impl Model {
        fn count(&self, key: u8, now: u64) -> u128 {
            let current = self.windows.iter().find(|w| w.key == key && w.end > now);
            current.map_or(0, |w| w.charges.iter().map(|n| u128::from(*n)).sum())
        }

        fn charge(&mut self, key: u8, n: u64, now: u64) -> bool {
            self.windows.retain(|w| w.end > now);
            let granted = n == 0 || self.count(key, now) + u128::from(n) <= self.rule.limit.into();
            if n == 0 || (!granted && self.rule.denied == Denied::Ignore) {
                return granted;
            }
            if let Some(window) = self.windows.iter_mut().find(|w| w.key == key) {
                window.charges.push(n);
                return granted;
            }
            if self.windows.len() == self.rule.max_keys {
                if self.rule.when_full == WhenFull::Refuse {
                    return false;
                }
                self.windows.remove(0);
            }
            let length = self.rule.window;
            let end = match self.rule.start {
                WindowStart::FirstUse => now + length,
                WindowStart::Aligned => (now / length + 1) * length,
            };
            let charges = vec![n];
            self.windows.push(Window { key, end, charges });
            granted
        }
    }

    fn rule() -> impl Strategy<Value = RateRule> {
        (
            0u64..12,
            1u64..20,
            prop_oneof![Just(WindowStart::FirstUse), Just(WindowStart::Aligned)],
            prop_oneof![Just(Denied::Ignore), Just(Denied::Count)],
            1usize..5,
            prop_oneof![Just(WhenFull::Evict), Just(WhenFull::Refuse)],
        )
            .prop_map(
                |(limit, window, start, denied, max_keys, when_full)| RateRule {
                    limit,
                    window,
                    start,
                    denied,
                    max_keys,
                    when_full,
                },
            )
    }

    proptest! {
        #![proptest_config(config(1024))]

        #[test]
        fn a_rate_window_counts_what_the_list_of_charges_says(
            rule in rule(),
            charges in prop::collection::vec(
                (0u8..7, prop_oneof![9 => 0u64..6, 1 => Just(u64::MAX)], 0u64..5),
                1..150,
            ),
        ) {
            let mut limiter = RateWindow::new(rule);
            let mut model = Model { windows: Vec::new(), rule };
            let mut now = 0;
            for (key, n, later) in charges {
                now += later;
                prop_assert_eq!(limiter.charge(key, n, now), model.charge(key, n, now));
                for key in 0..7 {
                    let expected = model.count(key, now).min(u64::MAX.into());
                    prop_assert_eq!(u128::from(limiter.count(&key, now)), expected);
                }
                prop_assert!(limiter.len() <= rule.max_keys);
            }
        }
    }

    /// What a burst of keys leaves behind goes while the limiter is used.
    #[test]
    fn windows_that_have_ended_are_given_back() {
        let mut limiter = RateWindow::new(RateRule {
            limit: 1,
            window: 10,
            start: WindowStart::FirstUse,
            denied: Denied::Ignore,
            max_keys: 1_000,
            when_full: WhenFull::Evict,
        });
        for key in 0..1_000 {
            assert!(limiter.charge(key, 1, 0));
        }
        let full = limiter.heap_bytes();
        for now in 10..1_010 {
            assert!(limiter.charge(7, u64::from(now % 10 == 0), now));
        }
        assert_eq!(limiter.len(), 1);
        assert!(limiter.heap_bytes() < full / 10);
    }
}
