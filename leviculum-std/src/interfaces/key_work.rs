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
//! is there, and a quarter of the time when something always is. Each interface
//! has a line of its own ([`Lines`]).
//!
//! A link proof is of them too: a relay checks each one that comes for a link
//! request it passed on, right or wrong. But somebody asked for it, so it goes
//! before the rest of its line and is the last one to make room.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::packet::PacketHeader;
use leviculum_core::traffic::{Sender, Traffic};
use leviculum_core::InterfaceId;

use super::lines::Lines;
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

/// See the module.
pub(crate) struct KeyWork {
    lines: Lines<InterfaceId, IncomingPacket>,
    /// When the node got the last one.
    began: Option<Instant>,
    /// Until when the others go first.
    others_until: Option<Instant>,
    /// Those there was no room for.
    shed: Arc<AtomicU64>,
}

impl Default for KeyWork {
    fn default() -> Self {
        Self {
            lines: Lines::new(ROOM, counts_for),
            began: None,
            others_until: None,
            shed: Arc::default(),
        }
    }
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
        let gone = self.lines.put(on, packet, from == Sender::Asked);
        if gone > 0 {
            self.shed.fetch_add(gone as u64, Ordering::Relaxed);
        }
        None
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
        let next = self.lines.next()?;
        self.began = Some(now);
        Some(next)
    }

    /// Whether something waits that came in on `on`.
    pub(crate) fn has_some_of(&self, on: InterfaceId) -> bool {
        self.lines.has_some_of(on)
    }

    /// `on` is gone, and what came in on it.
    pub(crate) fn forget(&mut self, on: InterfaceId) {
        self.lines.forget(on);
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use leviculum_core::egress::PATH_REQUEST_DEST;
    use leviculum_core::packet::{PacketContext, PacketType};
    use leviculum_core::Destination;

    const A: InterfaceId = InterfaceId(1);
    const B: InterfaceId = InterfaceId(2);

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

    fn shed(work: &KeyWork) -> u64 {
        work.shed.load(Ordering::Relaxed)
    }

    fn as_link_proof(mut packet: IncomingPacket) -> IncomingPacket {
        packet.data[0] = PacketType::Proof as u8 | 0x0c;
        packet.data[18] = PacketContext::Lrproof.to_byte();
        packet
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
        assert_eq!(number(&work.next().unwrap().1), all);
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

    /// The shortest count for 512 bytes, so that 2,048 are all that wait. What
    /// there is no room for is counted, and what came in on an interface that is
    /// gone is not.
    #[test]
    fn what_waits_is_bounded_and_the_rest_is_counted() {
        let mut work = KeyWork::default();
        put(&mut work, A, 0..2_048);
        assert_eq!(shed(&work), 0);
        put(&mut work, A, 2_048..2_051);
        assert_eq!(shed(&work), 3);
        put(&mut work, B, 0..10);
        assert_eq!(shed(&work), 13);
        work.forget(A);
        assert_eq!(shed(&work), 13);
        for n in 0..4 {
            assert!(work.put_aside(A, request(n, ROOM / 4)).is_none());
        }
        assert_eq!(shed(&work), 13 + 1);
    }
}
