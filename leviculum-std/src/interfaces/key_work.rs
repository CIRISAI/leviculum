//! What costs a key operation waits behind what does not (+ciris,
//! leviculum#48).
//!
//! An announce, a link request, and a packet sealed for a destination cost the
//! node 40 to 150 µs each, and anybody can send them, in a hundred bytes that
//! need not mean anything. A packet of a link costs a few. Taken in the order
//! they came, a stranger's 40 Mbit/s of the former left a node no time for its
//! calls: they come over the same lines, those of a stranger behind a relay as
//! well.
//!
//! So the intake puts them aside here, whatever [`Traffic`] says costs a key, and
//! goes on to what came behind them. One of them has its turn when nothing else
//! is there, and a quarter of the time when something always is. The interfaces
//! take turns, and in a full room the one that has more than its share waiting
//! makes the room.
//!
//! A link proof is of them too: a relay checks each one that comes for a link
//! request it passed on, right or wrong. But somebody asked for it, so it goes
//! before the rest of its line and is the last one to make room.

use std::collections::{BTreeMap, VecDeque};
use std::ops::Bound;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::packet::PacketHeader;
use leviculum_core::traffic::{Sender, Traffic};
use leviculum_core::InterfaceId;

use super::IncomingPacket;

/// What may wait in all, in bytes. The shortest counts for [`LEAST`], so they
/// are 2,048 at the most: a fifth of a second.
const ROOM: usize = 1 << 20;
const LEAST: usize = 512;

/// The others have this many times what the last one took before the next one
/// goes ahead of them.
const OTHERS: u32 = 3;

/// No one of them counts for more, whatever else the node did meanwhile.
const LONGEST: Duration = Duration::from_millis(10);

#[derive(Default)]
struct Line {
    /// Those that somebody asked for.
    asked: VecDeque<IncomingPacket>,
    waiting: VecDeque<IncomingPacket>,
    holds: usize,
}

impl Line {
    fn first(&mut self) -> Option<IncomingPacket> {
        self.asked.pop_front().or_else(|| self.waiting.pop_front())
    }

    fn last(&mut self) -> Option<IncomingPacket> {
        self.waiting.pop_back().or_else(|| self.asked.pop_back())
    }

    fn is_empty(&self) -> bool {
        self.asked.is_empty() && self.waiting.is_empty()
    }
}

/// See the module.
#[derive(Default)]
pub(crate) struct KeyWork {
    lines: BTreeMap<InterfaceId, Line>,
    holds: usize,
    /// Whose turn was last.
    last: Option<InterfaceId>,
    /// When the node got the last one.
    began: Option<Instant>,
    /// Until when the others go first.
    others_until: Option<Instant>,
    /// Those there was no room for.
    shed: Arc<AtomicU64>,
}

/// Who sent `frame`, if the node has to use a key for it, as far as its header
/// says.
fn costs_a_key(frame: &[u8]) -> Option<Sender> {
    let rule = Traffic::of(&PacketHeader::parse(frame).ok()?).rule();
    rule.costs_a_key.then_some(rule.from)
}

fn counts_for(packet: &IncomingPacket) -> usize {
    packet.data.len().max(LEAST)
}

impl KeyWork {
    /// Count those there is no room for in `shed` from now on.
    pub(crate) fn count_shed_in(&mut self, shed: &Arc<AtomicU64>) {
        self.shed = Arc::clone(shed);
    }

    /// Put `packet` aside if it is one of those, else give it back.
    pub(crate) fn put_aside(
        &mut self,
        on: InterfaceId,
        packet: IncomingPacket,
    ) -> Option<IncomingPacket> {
        let Some(from) = costs_a_key(&packet.data) else {
            return Some(packet);
        };
        let asked = from == Sender::Asked;
        let holds = counts_for(&packet);
        if self.make_room(on, holds, asked) {
            let line = self.lines.entry(on).or_default();
            let queue = if asked {
                &mut line.asked
            } else {
                &mut line.waiting
            };
            queue.push_back(packet);
            line.holds += holds;
            self.holds += holds;
        } else {
            self.shed.fetch_add(1, Ordering::Relaxed);
        }
        None
    }

    /// Whether there is room for one more from `on`, once those with more than
    /// their share have given up what came last. One that somebody `asked` for
    /// has the room of another of its line.
    fn make_room(&mut self, on: InterfaceId, needs: usize, asked: bool) -> bool {
        while self.holds + needs > ROOM {
            let own = self.lines.get(&on);
            let share = ROOM / (self.lines.len() + usize::from(own.is_none()));
            let has = own.map_or(0, |line| line.holds);
            let gives = if has + needs <= share {
                let mut lines = self.lines.iter();
                lines
                    .find(|(_, line)| line.holds > share)
                    .map(|(&on, _)| on)
            } else {
                own.filter(|own| asked && !own.waiting.is_empty())
                    .map(|_| on)
            };
            let Some(gives) = gives else {
                return false;
            };
            self.take(gives, Line::last);
            self.shed.fetch_add(1, Ordering::Relaxed);
        }
        true
    }

    /// Take one out of the line of `on`.
    fn take(
        &mut self,
        on: InterfaceId,
        which: fn(&mut Line) -> Option<IncomingPacket>,
    ) -> Option<IncomingPacket> {
        let line = self.lines.get_mut(&on)?;
        let packet = which(line)?;
        line.holds -= counts_for(&packet);
        self.holds -= counts_for(&packet);
        if line.is_empty() {
            self.lines.remove(&on);
        }
        Some(packet)
    }

    /// The next one, if its time has come whatever else is there.
    pub(crate) fn first(&mut self) -> Option<(InterfaceId, IncomingPacket)> {
        if self.began.is_none() && self.lines.is_empty() {
            return None;
        }
        self.first_at(Instant::now())
    }

    fn first_at(&mut self, now: Instant) -> Option<(InterfaceId, IncomingPacket)> {
        if let Some(began) = self.began.take() {
            let took = now.saturating_duration_since(began).min(LONGEST);
            self.others_until = Some(now + took * OTHERS);
        }
        if self.others_until.is_some_and(|until| now < until) {
            return None;
        }
        self.next_at(now)
    }

    /// The next one: nothing else is there.
    pub(crate) fn next(&mut self) -> Option<(InterfaceId, IncomingPacket)> {
        if self.lines.is_empty() {
            return None;
        }
        self.next_at(Instant::now())
    }

    fn next_at(&mut self, now: Instant) -> Option<(InterfaceId, IncomingPacket)> {
        let behind = self.last.map_or(Bound::Unbounded, Bound::Excluded);
        let mut behind = self.lines.range((behind, Bound::Unbounded));
        let (&on, _) = behind.next().or_else(|| self.lines.iter().next())?;
        self.last = Some(on);
        let packet = self.next_of(on)?;
        self.began = Some(now);
        Some((on, packet))
    }

    /// The next one that came in on `on`.
    pub(crate) fn next_of(&mut self, on: InterfaceId) -> Option<IncomingPacket> {
        self.take(on, Line::first)
    }

    /// `on` is gone, and what came in on it.
    pub(crate) fn forget(&mut self, on: InterfaceId) {
        if let Some(line) = self.lines.remove(&on) {
            self.holds -= line.holds;
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use leviculum_core::egress::PATH_REQUEST_DEST;
    use leviculum_core::packet::{PacketContext, PacketType};
    use leviculum_core::Destination;
    use proptest::prelude::*;

    const A: InterfaceId = InterfaceId(1);
    const B: InterfaceId = InterfaceId(2);
    const C: InterfaceId = InterfaceId(3);

    /// A link request, which one of those of its line, and its length.
    fn request(number: u32, len: usize) -> IncomingPacket {
        let mut data = vec![0; len];
        data[0] = PacketType::LinkRequest as u8;
        data[1..5].copy_from_slice(&number.to_be_bytes());
        IncomingPacket {
            data,
            peer: None,
            radio: None,
        }
    }

    fn number(packet: &IncomingPacket) -> u32 {
        u32::from_be_bytes(packet.data[1..5].try_into().unwrap())
    }

    fn put(work: &mut KeyWork, on: InterfaceId, numbers: std::ops::Range<u32>) {
        for n in numbers {
            assert!(work.put_aside(on, request(n, 100)).is_none());
        }
    }

    impl Line {
        fn queued(&self) -> impl Iterator<Item = &IncomingPacket> {
            self.asked.iter().chain(&self.waiting)
        }
    }

    fn shed(work: &KeyWork) -> u64 {
        work.shed.load(Ordering::Relaxed)
    }

    fn as_link_proof(mut packet: IncomingPacket) -> IncomingPacket {
        packet.data[0] = PacketType::Proof as u8 | 0x0c;
        packet.data[18] = PacketContext::Lrproof.to_byte();
        packet
    }

    fn is_proof(packet: &IncomingPacket) -> bool {
        packet.data[0] & 3 == PacketType::Proof as u8
    }

    fn link_proof(number: u32) -> IncomingPacket {
        as_link_proof(request(number, 118))
    }

    /// Whatever the rules say costs a key, and nothing else. What is no packet
    /// costs nothing: the node drops it as it sees it.
    #[test]
    fn it_is_for_what_costs_a_key() {
        let tunnel = Destination::compute_name_hash("rnstransport", &["tunnel", "synthesize"]);
        let to = [
            [0x11; 16],
            PATH_REQUEST_DEST,
            leviculum_core::crypto::truncated_hash(&tunnel),
        ];
        let headers = (0..=0x7f).flat_map(|f| (0..=0xff).map(move |c| (f, c)));
        let mut kinds = std::collections::HashSet::new();
        for (to, (flags, context)) in to
            .iter()
            .flat_map(|to| headers.clone().map(move |h| (to, h)))
        {
            let mut packet = request(0, 90);
            packet.data[0] = flags;
            let at = if flags & 0x40 == 0 { 2 } else { 18 };
            packet.data[at..at + 16].copy_from_slice(to);
            packet.data[at + 16] = context;
            let kind = Traffic::of(&PacketHeader::parse(&packet.data).expect("a packet"));
            let mut work = KeyWork::default();
            let costs = work.put_aside(A, packet).is_none();
            assert_eq!(costs, kind.rule().costs_a_key, "{kind:?}");
            assert_eq!(work.next().is_some(), costs, "{kind:?}");
            kinds.insert(kind);
        }
        assert_eq!(kinds.len(), Traffic::ALL.len(), "{kinds:?}");

        for len in [0, 1, 18] {
            let mut broken = request(0, 90);
            broken.data.truncate(len);
            assert!(KeyWork::default().put_aside(A, broken).is_some(), "{len}");
        }
    }

    /// Somebody waits for a link proof, and it answers a link request that went
    /// through here: it goes before the rest of its line, and is the last to go
    /// when there is no room.
    #[test]
    fn a_link_proof_goes_before_the_rest_of_its_line() {
        let all = (ROOM / LEAST) as u32;
        let mut work = KeyWork::default();
        put(&mut work, A, 0..5);
        put(&mut work, B, 0..5);
        for n in 5..7 {
            assert!(work.put_aside(A, link_proof(n)).is_none());
        }
        let order: Vec<_> = std::iter::from_fn(|| work.next())
            .take(6)
            .map(|(on, packet)| (on, number(&packet)))
            .collect();
        let expected = [(A, 5), (B, 0), (A, 6), (B, 1), (A, 0), (B, 2)];
        assert_eq!(order, expected);

        let mut work = KeyWork::default();
        put(&mut work, A, 0..all);
        assert!(work.put_aside(A, link_proof(all)).is_none());
        assert_eq!(shed(&work), 1, "the last of the others made room");
        put(&mut work, B, 0..all);
        assert_eq!(number(&work.next_of(A).unwrap()), all);
        assert_eq!(number(&work.next_of(A).unwrap()), 0);

        // It has no more room than the rest.
        let mut work = KeyWork::default();
        for n in 0..all + 5 {
            assert!(work.put_aside(A, link_proof(n)).is_none());
        }
        assert_eq!((work.holds, shed(&work)), (ROOM, 5));
        put(&mut work, B, 0..1);
        assert_eq!(shed(&work), 6);
        assert_eq!(work.next_of(B).map(|packet| number(&packet)), Some(0));
    }

    #[test]
    fn interfaces_take_turns_and_each_keeps_its_order() {
        let mut work = KeyWork::default();
        put(&mut work, A, 0..5);
        put(&mut work, C, 0..2);
        put(&mut work, B, 0..1);
        let order: Vec<_> = std::iter::from_fn(|| work.next())
            .map(|(on, packet)| (on, number(&packet)))
            .collect();
        let expected = [
            (A, 0),
            (B, 0),
            (C, 0),
            (A, 1),
            (C, 1),
            (A, 2),
            (A, 3),
            (A, 4),
        ];
        assert_eq!(order, expected);
        assert_eq!((work.holds, shed(&work)), (0, 0));
    }

    /// While something else is always there, each of these is followed by three
    /// times as long for the rest as it took itself.
    #[test]
    fn when_the_rest_is_always_there_these_get_a_quarter_of_the_time() {
        let us = Duration::from_micros;
        let start = Instant::now();
        let mut work = KeyWork::default();
        put(&mut work, A, 0..1_000);
        let (mut now, mut spent) = (start, Duration::ZERO);
        while now < start + Duration::from_millis(100) {
            if work.first_at(now).is_some() {
                now += us(100);
                spent += us(100);
            } else {
                now += us(5);
            }
        }
        let share = spent.as_secs_f64() / 0.1;
        assert!((0.23..=0.26).contains(&share), "{share}");

        // The rest had its time and there was none: the next one goes at once.
        let _ = work.first_at(now + us(1_000));
        assert!(work.first_at(now + us(1_100)).is_none());
        assert!(work.first_at(now + us(1_500)).is_some());

        // Whatever kept the node after one of them counts for 10 ms.
        let late = now + us(1_500) + Duration::from_secs(5);
        assert!(work.first_at(late).is_none());
        assert!(work.first_at(late + LONGEST * OTHERS).is_some());
    }

    /// One line alone may have all of the room. When others come it gives up
    /// what is more than its share, the newest first.
    #[test]
    fn a_full_room_is_made_by_the_line_with_more_than_its_share() {
        let all = (ROOM / LEAST) as u32;
        let mut work = KeyWork::default();
        put(&mut work, A, 0..all);
        assert_eq!(shed(&work), 0);
        put(&mut work, A, all..all + 3);
        assert_eq!((shed(&work), work.lines[&A].waiting.len()), (3, 2_048));

        put(&mut work, B, 0..all);
        assert_eq!(work.lines[&A].waiting.len(), 1_024);
        assert_eq!(work.lines[&B].waiting.len(), 1_024);
        assert_eq!(shed(&work), 3 + 2_048);
        assert_eq!(number(&work.lines[&A].waiting[1_023]), 1_023);
        assert_eq!(number(&work.lines[&B].waiting[1_023]), 1_023);

        // Who asks for little gets in whatever the others send.
        put(&mut work, C, 0..1);
        assert_eq!(work.lines[&C].waiting.len(), 1);
        assert!(work.holds <= ROOM);
    }

    #[test]
    fn a_long_packet_counts_for_what_it_is() {
        let mut work = KeyWork::default();
        for n in 0..5 {
            assert!(work.put_aside(A, request(n, ROOM / 4)).is_none());
        }
        assert_eq!((work.holds, shed(&work)), (ROOM, 1));
        assert!(work.put_aside(B, request(0, 2 * ROOM)).is_none());
        assert_eq!((work.holds, shed(&work)), (ROOM, 2));
    }

    #[test]
    fn what_came_in_on_an_interface_that_is_gone_goes_with_it() {
        let mut work = KeyWork::default();
        put(&mut work, A, 0..10);
        put(&mut work, B, 0..1);
        assert_eq!(number(&work.next_of(A).unwrap()), 0);
        work.forget(A);
        assert!(work.next_of(A).is_none());
        assert_eq!(work.next().map(|(on, _)| on), Some(B));
        assert!(work.next().is_none());
        assert_eq!(work.holds, 0);
        work.forget(A);
    }

    #[derive(Debug, Clone)]
    enum Step {
        Put(usize, usize, bool),
        Next,
        NextOf(usize),
        Forget(usize),
    }

    proptest! {
        /// The sums are right, the room is kept to, and every packet is given
        /// back in its line's order, after the link proofs that were there, or
        /// gone with its interface, or counted.
        #[test]
        fn nothing_is_lost_uncounted(
            steps in prop::collection::vec(
                prop_oneof![
                    6 => (0usize..5, 19usize..300_000, any::<bool>())
                        .prop_map(|(on, len, proof)| Step::Put(on, len, proof)),
                    2 => Just(Step::Next),
                    1 => (0usize..5).prop_map(Step::NextOf),
                    1 => (0usize..5).prop_map(Step::Forget),
                ],
                1..200,
            ),
        ) {
            let mut work = KeyWork::default();
            let mut given = [[None; 2]; 5];
            let (mut came, mut went) = (0, 0);
            for step in steps {
                let proofs: Vec<bool> = (0..5)
                    .map(|on| work.lines.get(&InterfaceId(on)))
                    .map(|line| line.is_some_and(|line| !line.asked.is_empty()))
                    .collect();
                let mut got = |on: usize, packet: IncomingPacket| {
                    let n = number(&packet);
                    let proof = is_proof(&packet);
                    assert_eq!(proof, proofs[on], "link proofs first");
                    let last = &mut given[on][usize::from(proof)];
                    assert!(last.is_none_or(|last| last < n), "{on} is out of order");
                    *last = Some(n);
                    went += 1;
                };
                match step {
                    Step::Put(on, len, proof) => {
                        let mut packet = request(came, len);
                        if proof {
                            packet = as_link_proof(packet);
                        }
                        prop_assert!(work.put_aside(InterfaceId(on), packet).is_none());
                        came += 1;
                    }
                    Step::Next => {
                        if let Some((InterfaceId(on), packet)) = work.next() {
                            got(on, packet);
                        }
                    }
                    Step::NextOf(on) => {
                        if let Some(packet) = work.next_of(InterfaceId(on)) {
                            got(on, packet);
                        }
                    }
                    Step::Forget(on) => {
                        let line = work.lines.get(&InterfaceId(on));
                        went += line.map_or(0, |line| line.queued().count() as u32);
                        work.forget(InterfaceId(on));
                    }
                }
                let mut holds = 0;
                let mut waiting = 0;
                for line in work.lines.values() {
                    let sum: usize = line.queued().map(counts_for).sum();
                    prop_assert_eq!(sum, line.holds);
                    prop_assert!(sum > 0);
                    holds += sum;
                    waiting += line.queued().count() as u32;
                }
                prop_assert_eq!(holds, work.holds);
                prop_assert!(holds <= ROOM);
                prop_assert_eq!(u64::from(came), u64::from(went + waiting) + shed(&work));
            }
        }
    }
}
