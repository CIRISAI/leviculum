//! Lines that take turns (+ciris, leviculum#48).

use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;

/// One line: those that go before the rest, and the rest.
struct Line<T> {
    ahead: VecDeque<T>,
    rest: VecDeque<T>,
    holds: usize,
}

impl<T> Default for Line<T> {
    fn default() -> Self {
        Self {
            ahead: VecDeque::new(),
            rest: VecDeque::new(),
            holds: 0,
        }
    }
}

impl<T> Line<T> {
    fn first(&mut self) -> Option<T> {
        self.ahead.pop_front().or_else(|| self.rest.pop_front())
    }

    fn last(&mut self) -> Option<T> {
        self.rest.pop_back().or_else(|| self.ahead.pop_back())
    }
}

/// What waits, in the line of whoever brought it. The lines take turns. All of
/// them share one room: one alone may have all of it, and when it is full the
/// line with more than its share makes the room, the last ones first. So nobody
/// can push out what somebody else brought, whatever they bring.
pub(crate) struct Lines<K, T> {
    lines: BTreeMap<K, Line<T>>,
    holds: usize,
    room: usize,
    weigh: fn(&T) -> usize,
    /// Whose turn was last.
    last: Option<K>,
}

impl<K: Ord + Copy, T> Lines<K, T> {
    /// `room` is for what `weigh` says of each.
    pub(crate) fn new(room: usize, weigh: fn(&T) -> usize) -> Self {
        Self {
            lines: BTreeMap::new(),
            holds: 0,
            room,
            weigh,
            last: None,
        }
    }

    pub(crate) fn is_empty(&self) -> bool {
        self.lines.is_empty()
    }

    /// Whether the line of `of` has one.
    pub(crate) fn has_some_of(&self, of: K) -> bool {
        self.lines.contains_key(&of)
    }

    /// Put one into the line of `of`, `ahead` of the rest there or behind it. How
    /// many there was no room for, this one included.
    pub(crate) fn put(&mut self, of: K, item: T, ahead: bool) -> usize {
        let weighs = (self.weigh)(&item);
        let mut gone = 0;
        while self.holds + weighs > self.room {
            let Some(gives) = self.gives_way(&of, weighs, ahead) else {
                return gone + 1;
            };
            self.take(gives, Line::last);
            gone += 1;
        }
        let line = self.lines.entry(of).or_default();
        let part = if ahead {
            &mut line.ahead
        } else {
            &mut line.rest
        };
        part.push_back(item);
        line.holds += weighs;
        self.holds += weighs;
        gone
    }

    /// Who has to give up their last one for one more of `of`: a line with more
    /// than its share. One that goes ahead has the room of another of its own.
    fn gives_way(&self, of: &K, weighs: usize, ahead: bool) -> Option<K> {
        let own = self.lines.get(of);
        let share = self.room / (self.lines.len() + usize::from(own.is_none()));
        let has = own.map_or(0, |line| line.holds);
        if has + weighs <= share {
            let mut lines = self.lines.iter();
            let (&greedy, _) = lines.find(|(_, line)| line.holds > share)?;
            return Some(greedy);
        }
        (ahead && own.is_some_and(|own| !own.rest.is_empty())).then_some(*of)
    }

    fn take(&mut self, of: K, which: fn(&mut Line<T>) -> Option<T>) -> Option<T> {
        let line = self.lines.get_mut(&of)?;
        let item = which(line)?;
        let weighs = (self.weigh)(&item);
        line.holds -= weighs;
        self.holds -= weighs;
        if line.ahead.is_empty() && line.rest.is_empty() {
            self.lines.remove(&of);
        }
        Some(item)
    }

    /// The first one of the line whose turn it is.
    pub(crate) fn next(&mut self) -> Option<(K, T)> {
        let behind = self.last.map_or(Bound::Unbounded, Bound::Excluded);
        let mut behind = self.lines.range((behind, Bound::Unbounded));
        let (&of, _) = behind.next().or_else(|| self.lines.iter().next())?;
        self.last = Some(of);
        Some((of, self.next_of(of)?))
    }

    fn next_of(&mut self, of: K) -> Option<T> {
        self.take(of, Line::first)
    }

    /// Give up the line of `of`.
    pub(crate) fn forget(&mut self, of: K) {
        if let Some(line) = self.lines.remove(&of) {
            self.holds -= line.holds;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use proptest::prelude::*;

    const ROOM: usize = 100;

    /// Its number, and what it weighs.
    type Item = (u32, usize);

    fn lines() -> Lines<char, Item> {
        Lines::new(ROOM, |(_, weighs)| *weighs)
    }

    /// So many of weight 1, numbered.
    fn put(lines: &mut Lines<char, Item>, of: char, numbers: std::ops::Range<u32>) -> usize {
        numbers.map(|n| lines.put(of, (n, 1), false)).sum()
    }

    fn numbers(line: &VecDeque<Item>) -> Vec<u32> {
        line.iter().map(|(n, _)| *n).collect()
    }

    #[test]
    fn they_take_turns_and_each_keeps_its_order() {
        let mut lines = lines();
        put(&mut lines, 'a', 0..5);
        put(&mut lines, 'c', 0..2);
        put(&mut lines, 'b', 0..1);
        let order = std::iter::from_fn(|| lines.next());
        let order: Vec<_> = order.map(|(of, (n, _))| (of, n)).collect();
        let expected = [
            ('a', 0),
            ('b', 0),
            ('c', 0),
            ('a', 1),
            ('c', 1),
            ('a', 2),
            ('a', 3),
            ('a', 4),
        ];
        assert_eq!(order, expected);
        assert!(lines.is_empty());
    }

    /// One line alone may have all of the room. When others come it gives up
    /// what is more than its share, the newest first.
    #[test]
    fn a_full_room_is_made_by_the_line_with_more_than_its_share() {
        let mut lines = lines();
        assert_eq!(put(&mut lines, 'a', 0..100), 0);
        assert_eq!(put(&mut lines, 'a', 100..103), 3);
        assert_eq!(put(&mut lines, 'b', 0..100), 100);
        for of in ['a', 'b'] {
            let kept = numbers(&lines.lines[&of].rest);
            assert_eq!(kept, Vec::from_iter(0..50), "{of}");
        }
        // Who asks for little gets in whatever the others bring.
        assert_eq!(put(&mut lines, 'c', 0..1), 1);
        assert_eq!(lines.lines[&'c'].rest.len(), 1);
        assert_eq!(lines.holds, ROOM);
    }

    /// One that goes ahead is the last of its line to make room, and has the room
    /// of another of its line, not of another's.
    #[test]
    fn some_go_ahead_of_the_rest_of_their_line() {
        let mut lines = lines();
        put(&mut lines, 'a', 0..100);
        assert_eq!(lines.put('a', (100, 1), true), 1);
        assert_eq!(numbers(&lines.lines[&'a'].rest), Vec::from_iter(0..99));
        put(&mut lines, 'b', 0..50);
        assert_eq!(lines.next_of('a'), Some((100, 1)));
        assert_eq!(lines.next_of('a'), Some((0, 1)));

        let mut lines = self::lines();
        for n in 0..105 {
            assert_eq!(lines.put('a', (n, 1), true), usize::from(n >= 100));
        }
        assert_eq!(numbers(&lines.lines[&'a'].ahead), Vec::from_iter(0..100));
    }

    #[test]
    fn a_heavy_one_counts_for_what_it_weighs() {
        let mut lines = lines();
        assert_eq!(
            (0..5)
                .map(|n| lines.put('a', (n, 25), false))
                .sum::<usize>(),
            1
        );
        assert_eq!(lines.put('b', (0, 2 * ROOM), false), 1);
        assert_eq!(lines.holds, ROOM);
        assert!(!lines.lines.contains_key(&'b'));
        assert_eq!(lines.put('b', (0, 30), false), 2);
        assert_eq!(numbers(&lines.lines[&'a'].rest), [0, 1]);
    }

    #[test]
    fn a_line_that_is_given_up_is_gone() {
        let mut lines = lines();
        put(&mut lines, 'a', 0..10);
        put(&mut lines, 'b', 0..1);
        assert_eq!(lines.next_of('a'), Some((0, 1)));
        assert!(lines.has_some_of('a'));
        lines.forget('a');
        assert!(!lines.has_some_of('a') && lines.has_some_of('b'));
        assert_eq!(lines.next_of('a'), None);
        assert_eq!(lines.next(), Some(('b', (0, 1))));
        assert!(lines.next().is_none());
        assert_eq!(lines.holds, 0);
        lines.forget('a');
    }

    #[derive(Debug, Clone)]
    enum Step {
        Put(char, usize, bool),
        Next,
        NextOf(char),
        Forget(char),
    }

    fn who() -> impl Strategy<Value = char> {
        prop::char::range('a', 'e')
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

        /// The sums are right, the room is kept to, and every one is given back
        /// in its line's order, after those that went ahead, or given up with its
        /// line, or counted.
        #[test]
        fn nothing_is_lost_uncounted(
            steps in prop::collection::vec(
                prop_oneof![
                    6 => (who(), 1usize..40, any::<bool>())
                        .prop_map(|(of, weighs, ahead)| Step::Put(of, weighs, ahead)),
                    2 => Just(Step::Next),
                    1 => who().prop_map(Step::NextOf),
                    1 => who().prop_map(Step::Forget),
                ],
                1..200,
            ),
        ) {
            let mut lines = lines();
            // The last one given of each line, of those ahead and of the rest.
            let mut given = BTreeMap::new();
            let mut ahead = std::collections::BTreeSet::new();
            let (mut came, mut went, mut gone) = (0u32, 0, 0);
            for step in steps {
                let some_ahead: Vec<char> = lines
                    .lines
                    .iter()
                    .filter(|(_, line)| !line.ahead.is_empty())
                    .map(|(&of, _)| of)
                    .collect();
                let mut got = |of: char, (n, _): Item| {
                    let went_ahead = ahead.contains(&n);
                    assert_eq!(went_ahead, some_ahead.contains(&of), "those ahead first");
                    let last = given.insert((of, went_ahead), n);
                    assert!(last.is_none_or(|last| last < n), "{of} is out of order");
                    went += 1;
                };
                match step {
                    Step::Put(of, weighs, first) => {
                        if first {
                            ahead.insert(came);
                        }
                        gone += lines.put(of, (came, weighs), first);
                        came += 1;
                    }
                    Step::Next => {
                        if let Some((of, item)) = lines.next() {
                            got(of, item);
                        }
                    }
                    Step::NextOf(of) => {
                        if let Some(item) = lines.next_of(of) {
                            got(of, item);
                        }
                    }
                    Step::Forget(of) => {
                        let line = lines.lines.get(&of);
                        went += line.map_or(0, |line| line.ahead.len() + line.rest.len());
                        lines.forget(of);
                    }
                }
                let (mut holds, mut waiting) = (0, 0);
                for line in lines.lines.values() {
                    let all = || line.ahead.iter().chain(&line.rest);
                    let sum: usize = all().map(|(_, weighs)| weighs).sum();
                    prop_assert_eq!(sum, line.holds);
                    prop_assert!(sum > 0);
                    holds += sum;
                    waiting += all().count();
                }
                prop_assert_eq!(holds, lines.holds);
                prop_assert!(holds <= ROOM);
                prop_assert_eq!(came as usize, went + waiting + gone);
            }
        }
    }
}
