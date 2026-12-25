//! A set of numbers kept as sorted, disjoint, half-open ranges: which packets
//! arrived, which bytes were acknowledged, which have to go again.

use alloc::collections::VecDeque;

/// Ranges `(start, end)`, `start < end`, none touching the next.
#[derive(Debug, Default, Clone, PartialEq, Eq)]
pub(super) struct Ranges {
    all: VecDeque<(u64, u64)>,
}

impl Ranges {
    pub(super) fn is_empty(&self) -> bool {
        self.all.is_empty()
    }

    pub(super) fn len(&self) -> usize {
        self.all.len()
    }

    pub(super) fn clear(&mut self) {
        self.all.clear();
    }

    /// Lowest first.
    pub(super) fn iter(&self) -> impl DoubleEndedIterator<Item = (u64, u64)> + '_ {
        self.all.iter().copied()
    }

    pub(super) fn first(&self) -> Option<(u64, u64)> {
        self.all.front().copied()
    }

    pub(super) fn pop_first(&mut self) -> Option<(u64, u64)> {
        self.all.pop_front()
    }

    pub(super) fn contains(&self, value: u64) -> bool {
        let at = self.all.partition_point(|(_, end)| *end <= value);
        self.all.get(at).is_some_and(|(start, _)| *start <= value)
    }

    /// Add `start..end`, joining what it overlaps or touches.
    pub(super) fn insert(&mut self, mut start: u64, mut end: u64) {
        if start >= end {
            return;
        }
        // Arrivals are mostly in order: the last range grows.
        if let Some(last) = self.all.back_mut() {
            if start > last.1 {
                self.all.push_back((start, end));
                return;
            }
            if start >= last.0 {
                last.1 = last.1.max(end);
                return;
            }
        }
        let from = self.all.partition_point(|(_, e)| *e < start);
        let to = self.all.partition_point(|(s, _)| *s <= end);
        if from < to {
            start = start.min(self.all[from].0);
            end = end.max(self.all[to - 1].1);
            self.all[from] = (start, end);
            self.all.drain(from + 1..to);
        } else {
            self.all.insert(from, (start, end));
        }
    }

    /// Take `start..end` out, splitting what it cuts.
    pub(super) fn remove(&mut self, start: u64, end: u64) {
        if start >= end {
            return;
        }
        let from = self.all.partition_point(|(_, e)| *e <= start);
        let to = self.all.partition_point(|(s, _)| *s < end);
        if from >= to {
            return;
        }
        let left = (self.all[from].0 < start).then_some((self.all[from].0, start));
        let right = (self.all[to - 1].1 > end).then_some((end, self.all[to - 1].1));
        self.all.drain(from..to);
        for part in [right, left].into_iter().flatten() {
            self.all.insert(from, part);
        }
    }

    /// The parts of `start..end` that are not in the set, lowest first.
    pub(super) fn missing(&self, start: u64, end: u64) -> impl Iterator<Item = (u64, u64)> + '_ {
        let mut next = self.all.partition_point(|(_, e)| *e <= start);
        let mut at = start;
        core::iter::from_fn(move || {
            while at < end {
                let (s, e) = self.all.get(next).copied().unwrap_or((end, end));
                let gap = (at, s.min(end));
                at = e.max(at);
                next += 1;
                if gap.0 < gap.1 {
                    return Some(gap);
                }
            }
            None
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use alloc::collections::BTreeSet;
    use alloc::vec::Vec;
    use proptest::prelude::*;

    proptest! {
        /// Against a plain set of numbers: every operation, and after each
        /// the ranges are sorted, disjoint and never touch.
        #[test]
        fn ranges_are_the_set_they_stand_for(
            ops in proptest::collection::vec((0u8..3, 0u64..60, 0u64..12), 1..80),
        ) {
            let mut ranges = Ranges::default();
            let mut model = BTreeSet::new();
            for (op, start, len) in ops {
                let end = start + len;
                match op {
                    0 => {
                        ranges.insert(start, end);
                        model.extend(start..end);
                    }
                    1 => {
                        ranges.remove(start, end);
                        model.retain(|v| !(start..end).contains(v));
                    }
                    _ => {
                        let missing: Vec<u64> =
                            ranges.missing(start, end).flat_map(|(s, e)| s..e).collect();
                        let want: Vec<u64> =
                            (start..end).filter(|v| !model.contains(v)).collect();
                        prop_assert_eq!(missing, want);
                    }
                }
                let all: Vec<_> = ranges.iter().collect();
                prop_assert!(all.iter().all(|(s, e)| s < e));
                prop_assert!(all.windows(2).all(|w| w[0].1 < w[1].0), "{:?}", all);
                let have: Vec<u64> = all.iter().flat_map(|(s, e)| *s..*e).collect();
                prop_assert_eq!(&have, &model.iter().copied().collect::<Vec<_>>());
                for v in 0..75 {
                    prop_assert_eq!(ranges.contains(v), model.contains(&v));
                }
            }
        }
    }
}
