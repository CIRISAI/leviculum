//! Who sends to a plain UDP interface (+ciris, leviculum#48).
//!
//! Anybody can send to its socket, and write any address on what they send. So
//! nothing is held against an address here and nobody is blocked for it, but
//! nobody can push out what others sent either. Before the event loop hears of a
//! packet it is put down to one of these:
//!
//! 1. **A link**, if this node sent something of it out here as well. Then both of
//!    its ends are there, and only who saw a packet of it can know its number. All
//!    of it is taken, whatever address it comes from. What costs a key is none of
//!    it, whatever number it has.
//! 2. **An address that this interface sends to.** It may bring as much as a
//!    neighbour on a connection ([`guard`](super::guard)).
//! 3. **Everybody else.** Together they may bring as much as one neighbour, and an
//!    address no more than a tenth of that while it is short.
//!
//! What is above that is dropped, and so is what is no packet. The rest waits for
//! the event loop in lines that take turns ([`Lines`]): one for each link, one for
//! each of those addresses and one for everybody else.
//!
//! In a flood of everybody else's the kernel drops the most of it, before it takes
//! up the room of what this node waits for ([`udp_filter`]). It lets in all from the
//! addresses that this interface sends to, and from where the links have their other
//! ends: the last two addresses of a link, and none that a flood comes from as well.

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::bounded_map::LruMap;
use leviculum_core::link::Link;
use leviculum_core::packet::PacketHeader;
use leviculum_core::traffic::{Sender, Traffic};
use leviculum_core::DestinationType;
use tokio::net::UdpSocket;
use tokio::sync::mpsc;
use tokio::sync::mpsc::error::TrySendError;

use super::guard::{has_access_code, Allowance, Budget, Guard, Neighbour, LITTLE};
use super::lines::Lines;
use super::tcp_admission::SourceKey;
use super::udp::UDP_MTU;
use super::udp_filter::{self, Sieve};
use super::{Counter64, IncomingPacket, InterfaceCounters};

/// What may wait in all, in bytes: a picture of a 4K call. The shortest count for
/// [`LEAST`], so they are 2,048 at the most.
const ROOM: usize = 1 << 20;
const LEAST: usize = 512;

/// So many links are known here, those that were used last.
const LINKS: usize = 4096;

/// And so many addresses of everybody else's.
const ADDRESSES: usize = 4096;

/// So much of what everybody else may bring is for one address.
const EACH: f64 = 0.1;

/// So many packets of a link are taken before both of its ends are known to be
/// there: the answer to a link request, and what the two say first.
const FIRST: u8 = 3;

/// In a flood the kernel lets in so many times what everybody else may bring of
/// packets that cost no key.
const LET_IN: f64 = 2.0;

/// And all that comes from where this interface sends to, and from so many
/// addresses where links have their other ends, those that were heard last.
const ENDS: usize = 64;

/// The other end of a link is where it was until nothing has come from there for
/// so long. While it is heard more often than that, nobody who has seen the link's
/// number can put themselves in its place.
const MOVES: Duration = Duration::from_secs(1);

/// Whose line a packet waits in.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Whose {
    Link([u8; 16]),
    /// Of a link that is just being made.
    New,
    Known(SourceKey),
    Others,
}

/// What this interface knows of a link by what went out for it.
#[derive(Debug, Default)]
struct Seen {
    /// Both of its ends are there.
    both: bool,
    /// How many of [`FIRST`] came.
    first: u8,
    /// Where the other end is, and when something came from there.
    end: Option<(SourceKey, Instant)>,
    /// And where it was before. Whoever took its place in a quiet second has not
    /// put it out.
    before: Option<SourceKey>,
}

/// What a packet of a link says about the address it came from.
enum End {
    /// The other end is there. It was `gone` two moves ago.
    Here { gone: Option<SourceKey> },
    /// It is somewhere else.
    Elsewhere,
}

impl Seen {
    /// Something of the link came `from` there.
    fn came(&mut self, from: SourceKey, now: Instant) -> End {
        let mut gone = None;
        match self.end {
            Some((end, heard)) if end != from => {
                if now.saturating_duration_since(heard) < MOVES {
                    return End::Elsewhere;
                }
                gone = self.before.replace(end);
            }
            _ => {}
        }
        self.end = Some((from, now));
        End::Here { gone }
    }
}

/// What everybody else brings.
struct Others {
    /// What each address may bring in a second.
    each: f64,
    all: Budget,
    addresses: LruMap<SourceKey, Budget>,
}

impl Others {
    fn new(rate: f64, now: Instant) -> Self {
        Self {
            each: rate * EACH,
            all: Budget::new(rate, now).that_keeps_nothing(),
            addresses: LruMap::new(ADDRESSES),
        }
    }

    /// Whether what one address may bring is enough for this.
    fn pays_alone(&mut self, from: SourceKey, costs: f64, now: Instant) -> bool {
        if !self.addresses.contains_key(&from) {
            let budget = Budget::new(self.each, now).that_keeps_nothing();
            self.addresses.insert(from, budget);
        }
        let own = self.addresses.get_mut(&from);
        own.is_some_and(|own| own.pays(costs, now))
    }

    fn pays(&mut self, from: SourceKey, costs: f64, now: Instant) -> bool {
        let has_own = self.pays_alone(from, costs, now);
        (has_own || self.all.has_half(now)) && self.all.pays(costs, now)
    }

    /// Whether a flood comes from there.
    fn is_flooded_by(&mut self, from: &SourceKey, now: Instant) -> bool {
        let own = self.addresses.get_mut(from);
        own.is_some_and(|own| own.floods(now))
    }
}

/// See the module.
pub(super) struct Senders {
    guard: Arc<Guard>,
    counters: Arc<InterfaceCounters>,
    /// Where it is counted what was not taken.
    everybody: Arc<Neighbour>,
    /// What one neighbour may bring in a second.
    rate: f64,
    known: HashMap<SourceKey, Allowance>,
    others: Others,
    links: LruMap<[u8; 16], Seen>,
    /// Where links have their other ends, if this interface does not send there,
    /// and the last link that was heard from each. The kernel lets in all from there.
    ends: LruMap<SourceKey, [u8; 16]>,
    sieve: Sieve,
    /// The kernel does not know all addresses that it is to let in.
    names_changed: bool,
    waiting: Lines<Whose, IncomingPacket>,
}

/// How many packets of everybody else's in a second are enough.
fn enough(rate: f64) -> f64 {
    rate / LITTLE * LET_IN
}

/// Why a packet is not taken.
enum Refused {
    Blocked,
    /// Its access code is missing, or this interface has none.
    AccessCode,
    Broken,
    TooMuch,
}

fn weigh(packet: &IncomingPacket) -> usize {
    packet.data.len().max(LEAST)
}

fn count(what: &Counter64, how_many: u64) {
    what.fetch_add(how_many, Ordering::Relaxed);
}

impl Senders {
    pub(super) fn new(guard: &Arc<Guard>, counters: &Arc<InterfaceCounters>, now: Instant) -> Self {
        let everybody = Neighbour::by_udp(guard, now);
        counters.connects_from(Arc::clone(&everybody));
        let rate = guard.rate();
        Self {
            guard: Arc::clone(guard),
            counters: Arc::clone(counters),
            everybody,
            rate,
            known: HashMap::new(),
            others: Others::new(rate, now),
            links: LruMap::new(LINKS),
            ends: LruMap::new(ENDS),
            sieve: Sieve::new(enough(rate), now),
            names_changed: false,
            waiting: Lines::new(ROOM, weigh),
        }
    }

    /// This interface sends to these addresses, and to no other one any more.
    pub(super) fn sends_to(&mut self, addresses: impl Iterator<Item = IpAddr>, now: Instant) {
        let mut before = std::mem::take(&mut self.known);
        for from in addresses.map(SourceKey::from) {
            let allowance = before.remove(&from);
            let allowance = allowance.unwrap_or_else(|| Allowance::new(self.rate, now));
            self.known.entry(from).or_insert(allowance);
        }
        self.names_changed = true;
    }

    /// The host may have set other limits since the last packets.
    pub(super) fn keeps_to_the_limits(&mut self, now: Instant) {
        let rate = self.guard.rate();
        if rate != self.rate {
            self.rate = rate;
            self.sieve.is_enough(enough(rate));
            self.others = Others::new(rate, now);
            for allowance in self.known.values_mut() {
                allowance.keeps_to(rate, now);
            }
        }
    }

    /// `packet` goes out here.
    pub(super) fn sent(&mut self, packet: &[u8]) {
        if has_access_code(packet) {
            return;
        }
        let Ok(header) = PacketHeader::parse(packet) else {
            return;
        };
        let (link, both) = match Traffic::of(&header) {
            Traffic::LinkRequest => (Link::calculate_link_id(packet).into_bytes(), false),
            kind if header.flags.dest_type == DestinationType::Link => {
                (header.destination_hash, kind != Traffic::LinkProof)
            }
            _ => return,
        };
        match self.links.get_mut(&link) {
            Some(seen) => seen.both |= both,
            None => {
                let seen = Seen {
                    both,
                    ..Seen::default()
                };
                self.links.insert(link, seen);
            }
        }
    }

    /// `packet` came `from` there. It waits for the event loop if it is taken.
    pub(super) fn came(&mut self, packet: &[u8], from: IpAddr, now: Instant) {
        let from = SourceKey::from(from);
        let known = self.known.contains_key(&from);
        let is_end = !known && self.ends.get(&from).is_some();
        self.sieve.came(known || is_end);
        let gone = match self.whose(packet, from, known, now) {
            Ok(whose) => {
                let packet = IncomingPacket {
                    data: packet.to_vec(),
                    peer: None,
                    radio: None,
                };
                self.waiting.put(whose, packet, false)
            }
            Err(why) => {
                match why {
                    Refused::AccessCode => count(&self.everybody.counts.wrong_codes, 1),
                    Refused::Broken => count(&self.everybody.counts.wrong, 1),
                    Refused::Blocked | Refused::TooMuch => {}
                }
                if is_end {
                    self.is_let_in_no_more(from, why, now);
                }
                1
            }
        };
        if gone > 0 {
            count(&self.everybody.counts.refused, gone as u64);
        }
    }

    /// The other end of `link` is there.
    fn is_let_in(&mut self, from: SourceKey, link: [u8; 16], now: Instant) {
        if let Some(last) = self.ends.get_mut(&from) {
            *last = link;
        } else if !self.others.is_flooded_by(&from, now) {
            self.ends.insert(from, link);
            self.names_changed = true;
        }
    }

    /// The other end of `link` is there no more. Another one may be: then its
    /// packets put it back.
    fn has_left(&mut self, from: SourceKey, link: [u8; 16]) {
        if self.ends.peek(&from) == Some(&link) {
            self.ends.remove(&from);
            self.names_changed = true;
        }
    }

    /// Something from where a link has its other end was not taken. A flood from
    /// there is one, whatever else comes from there.
    fn is_let_in_no_more(&mut self, from: SourceKey, why: Refused, now: Instant) {
        if !matches!(why, Refused::TooMuch) {
            self.others.pays_alone(from, LITTLE, now);
        }
        if matches!(why, Refused::Blocked) || self.others.is_flooded_by(&from, now) {
            self.ends.remove(&from);
            self.names_changed = true;
        }
    }

    /// Whose a packet is, `known` if this interface sends to where it came from.
    fn whose(
        &mut self,
        packet: &[u8],
        from: SourceKey,
        known: bool,
        now: Instant,
    ) -> Result<Whose, Refused> {
        // The host blocked it, whatever it says.
        if !self.guard.lets_in(from, false, now) {
            return Err(Refused::Blocked);
        }
        let somebody = if known {
            Whose::Known(from)
        } else {
            Whose::Others
        };
        if packet.is_empty() || packet.len() > UDP_MTU {
            return Err(Refused::Broken);
        }
        let coded = has_access_code(packet);
        if self.counters.masked().is_some_and(|masked| masked != coded) {
            return Err(Refused::AccessCode);
        }
        if coded {
            // Only the node can tell what it is.
            return Ok(somebody);
        }
        let header = PacketHeader::parse(packet).map_err(|_| Refused::Broken)?;
        let rule = Traffic::of(&header).rule();
        // An announce that has a link's number is an announce all the same.
        if header.flags.dest_type == DestinationType::Link && rule.from != Sender::Anybody {
            let link = header.destination_hash;
            if let Some(seen) = self.links.get_mut(&link) {
                if seen.both && !rule.costs_a_key {
                    if let End::Here { gone } = seen.came(from, now) {
                        if let Some(gone) = gone {
                            self.has_left(gone, link);
                        }
                        if !known {
                            self.is_let_in(from, link, now);
                        }
                    }
                    return Ok(Whose::Link(link));
                }
                if seen.first < FIRST {
                    seen.first += 1;
                    return Ok(Whose::New);
                }
            }
        }
        let costs = if rule.costs_a_key { 1.0 } else { LITTLE };
        let pays = match self.known.get_mut(&from) {
            Some(allowance) => allowance.pays(packet, rule.from, costs, now),
            // Also blocked is who did something on a connection, where nobody can
            // fake an address.
            None if !self.guard.lets_in(from, true, now) => return Err(Refused::Blocked),
            None => self.others.pays(from, costs, now),
        };
        pays.then_some(somebody).ok_or(Refused::TooMuch)
    }

    /// Whether the kernel drops something for this node.
    fn sieves(&self) -> bool {
        self.sieve.share() < 1.0
    }

    /// When to look again whether it is still to do that, if it does.
    pub(super) fn sieves_until(&self) -> Option<Instant> {
        self.sieves().then(|| self.sieve.next_turn())
    }

    /// Have the kernel drop what is far too much of everybody else's, and no more
    /// when it is not. `is_read`: nothing is left at the socket.
    pub(super) fn sieve(&mut self, socket: &UdpSocket, is_read: bool, now: Instant) {
        let Some((turns, dropped)) = self.sieve.turns(is_read, now) else {
            return;
        };
        count(&self.everybody.counts.refused, dropped);
        if !turns && !(self.sieves() && self.names_changed) {
            return;
        }
        self.names_changed = false;
        let ends = self.ends.iter().map(|(from, _)| from);
        let named = self.known.keys().chain(ends).copied();
        if let Err(e) = udp_filter::let_in(socket, named, self.sieve.share()) {
            tracing::debug!("the kernel drops nothing for a UDP socket: {e}");
            self.sieve.gives_up();
        }
    }

    /// Whether something waits for the event loop.
    pub(super) fn has_some(&self) -> bool {
        !self.waiting.is_empty()
    }

    /// The next one for the event loop.
    pub(super) fn next(&mut self) -> Option<IncomingPacket> {
        self.waiting.next().map(|(_, packet)| packet)
    }

    /// Give the event loop as many as it takes now. An error is that it is gone.
    pub(super) fn hand_on(&mut self, to: &mpsc::Sender<IncomingPacket>) -> Result<(), ()> {
        while self.has_some() {
            match to.try_reserve() {
                Ok(room) => {
                    if let Some(packet) = self.next() {
                        room.send(packet);
                    }
                }
                Err(TrySendError::Full(())) => break,
                Err(TrySendError::Closed(())) => return Err(()),
            }
        }
        Ok(())
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use proptest::prelude::*;

    use super::super::guard::packets::*;
    use super::super::guard::{Offence, PeerLimits};
    use super::*;

    /// What one neighbour may bring in a second by default.
    const RATE: usize = 1_000;

    /// Where the socket sends to.
    const TARGET: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 88, 98, 1));

    fn stranger(n: u8) -> IpAddr {
        IpAddr::from([192, 88, 99, n])
    }

    /// `packet` with this link as its destination.
    fn of(mut packet: Vec<u8>, link: [u8; 16]) -> Vec<u8> {
        packet[2..18].copy_from_slice(&link);
        packet
    }

    struct Socket {
        senders: Senders,
        guard: Arc<Guard>,
        counters: Arc<InterfaceCounters>,
        now: Instant,
    }

    impl Socket {
        fn new() -> Self {
            let now = Instant::now();
            let (guard, counters) = (Guard::quiet(), Arc::new(InterfaceCounters::new()));
            let mut senders = Senders::new(&guard, &counters, now);
            senders.sends_to([TARGET].into_iter(), now);
            Self {
                senders,
                guard,
                counters,
                now,
            }
        }

        /// So many of `packet` come from there at once, to an event loop that takes
        /// them as they come. How many it gets.
        fn comes(&mut self, packet: &[u8], from: IpAddr, count: usize) -> usize {
            let mut gets = 0;
            for _ in 0..count {
                self.senders.came(packet, from, self.now);
                while self.senders.next().is_some() {
                    gets += 1;
                }
            }
            gets
        }

        /// Strangers bring all that they may for now.
        fn flooded(mut self) -> Self {
            (0..=u8::MAX).for_each(|n| {
                self.comes(&sealed(0), stranger(n), 100);
            });
            assert_eq!(self.comes(&sealed(0), stranger(1), 1), 0);
            self
        }

        /// This node asks for a link, or gives the answer to who asked. Its number.
        fn makes_a_link(&mut self, asks: bool) -> [u8; 16] {
            let request = link_request(0);
            let link = Link::calculate_link_id(&request).into_bytes();
            if asks {
                self.senders.sent(&request);
            } else {
                assert_eq!(self.comes(&request, stranger(1), 1), 1);
                self.senders.sent(&of(link_proof(0), link));
            }
            link
        }

        /// One that both of its ends have used.
        fn has_a_link(&mut self) -> [u8; 16] {
            let link = self.makes_a_link(true);
            assert_eq!(self.comes(&of(link_proof(0), link), stranger(1), 1), 1);
            self.senders.sent(&of(datagram(), link));
            link
        }

        /// Some time goes by, and the kernel hears what it is to let in.
        #[cfg(any(target_os = "linux", target_os = "android"))]
        fn is_sieved(&mut self, bound: &UdpSocket) {
            self.now += Sieve::PERIOD;
            let now = self.now;
            self.senders.sieve(bound, true, now);
            // Nothing of what comes next has waited there.
            self.senders.sieve(bound, true, now);
        }

        fn counted(&self) -> [u64; 3] {
            let counts = &self.counters.neighbour().expect("who sends here").counts;
            [&counts.refused, &counts.wrong, &counts.wrong_codes]
                .map(|count| count.load(Ordering::Relaxed))
        }
    }

    #[test]
    fn a_link_with_both_ends_is_taken_whatever_else_comes() {
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let mut socket = socket.flooded();
        for from in [stranger(1), stranger(77), TARGET] {
            assert_eq!(socket.comes(&of(datagram(), link), from, 5_000), 5_000);
            assert_eq!(socket.comes(&of(proof_on_a_link(), link), from, 10), 10);
        }
        // Whatever anybody can send is that, though it may say that it is of the
        // link: this would cost a key each time.
        for mut packet in [announce(0), link_request(0), announce(1)] {
            packet[0] |= (DestinationType::Link as u8) << 2;
            assert_eq!(socket.comes(&of(packet, link), stranger(9), 10), 0);
        }
        // An answer to a link request costs a key, whatever number is on it. One
        // of the first three came.
        assert_eq!(
            socket.comes(&of(link_proof(0), link), stranger(9), 10),
            usize::from(FIRST) - 1
        );
    }

    #[test]
    fn the_first_packets_of_a_new_link_are_taken_too() {
        for asks in [true, false] {
            let mut socket = Socket::new();
            let link = socket.makes_a_link(asks);
            let mut socket = socket.flooded();
            let packet = of(datagram(), link);
            assert_eq!(
                socket.comes(&packet, stranger(7), 10),
                usize::from(FIRST),
                "before this node has said anything on it"
            );
            assert_eq!(socket.comes(&of(datagram(), [9; 16]), stranger(7), 10), 0);
            socket.senders.sent(&packet);
            assert_eq!(socket.comes(&packet, stranger(7), 10), 10);
        }
    }

    #[test]
    fn whom_this_node_sends_to_has_a_limit_of_its_own() {
        let mut socket = Socket::new().flooded();
        assert_eq!(socket.comes(&sealed(0), TARGET, 5_000), RATE);
        assert_eq!(socket.comes(&sealed(3), TARGET, 20_000), 10 * RATE);
        // What it does not use it can use later, and a stranger can't.
        socket.now += Duration::from_secs(60);
        assert_eq!(socket.comes(&sealed(0), TARGET, 20_000), 10 * RATE);
        assert_eq!(socket.comes(&sealed(0), stranger(1), 5_000), RATE / 2 + 1);

        // It keeps what it has left when others come to the list, and off the list
        // it is a stranger.
        let now = socket.now;
        let two = [TARGET, stranger(2)];
        socket.senders.sends_to(two.into_iter(), now);
        assert_eq!(socket.comes(&sealed(0), TARGET, 10), 0);
        assert_eq!(socket.comes(&sealed(0), stranger(2), 5_000), RATE);
        socket.senders.sends_to([stranger(2)].into_iter(), now);
        assert_eq!(socket.comes(&sealed(0), TARGET, 1_000), RATE / 10);
    }

    /// Half of it at once, for somebody else may come, and then all of it.
    #[test]
    fn a_stranger_alone_may_bring_what_a_neighbour_may() {
        let mut socket = Socket::new();
        assert_eq!(socket.comes(&sealed(0), stranger(1), 5_000), RATE / 2 + 1);
        let mut gets = 0;
        for _ in 0..10 {
            socket.now += Duration::from_millis(100);
            gets += socket.comes(&sealed(0), stranger(1), 1_000);
        }
        assert!((RATE - 1..=RATE + 1).contains(&gets), "{gets}");
        // What costs no key counts for a tenth.
        let mut socket = Socket::new();
        let gets = socket.comes(&path_request(0), stranger(1), 20_000);
        assert!((5 * RATE..=5 * RATE + 2).contains(&gets), "{gets}");
    }

    #[test]
    fn beside_a_flood_each_stranger_has_a_tenth_of_it() {
        let mut socket = Socket::new();
        let mut get = 0;
        for _ in 0..200 {
            socket.now += Duration::from_millis(10);
            socket.comes(&sealed(0), stranger(1), 1_000);
            for n in 2..=5 {
                get += socket.comes(&sealed(0), stranger(n), 1);
            }
        }
        assert_eq!(get, 4 * 200, "a hundred a second each");
    }

    #[test]
    fn a_flood_from_any_number_of_addresses_brings_no_more_than_one() {
        let mut socket = Socket::new();
        let mut gets = 0;
        for n in 0..50_000u32 {
            socket.now += Duration::from_micros(20);
            let from = IpAddr::from((0x0b00_0000 + n).to_be_bytes());
            gets += socket.comes(&sealed(0), from, 1);
        }
        assert!((2 * RATE - 1..=2 * RATE + 1).contains(&gets), "{gets}");
        assert_eq!(socket.counted()[0], 50_000 - gets as u64);
    }

    #[test]
    fn a_packet_has_an_access_code_if_the_interface_has_one() {
        let coded = |mut packet: Vec<u8>| {
            packet[0] |= 0x80;
            packet
        };
        // It is not known before the interface is in the node's list.
        let mut socket = Socket::new();
        assert_eq!(socket.comes(&coded(sealed(0)), stranger(1), 5_000), 5_000);
        assert_eq!(socket.comes(&sealed(0), stranger(1), 1), 1);
        assert_eq!(socket.counted(), [0; 3]);
        for (has_one, right, wrong) in [
            (true, coded(sealed(0)), sealed(0)),
            (false, sealed(0), coded(sealed(0))),
        ] {
            let mut socket = Socket::new();
            socket.counters.set_masked(has_one);
            assert_eq!(socket.comes(&right, stranger(1), 100), 100);
            assert_eq!(socket.comes(&wrong, TARGET, 10), 0);
            assert_eq!(socket.counted(), [10, 0, 10]);
        }
    }

    #[test]
    fn what_is_no_packet_is_dropped_and_counted() {
        let mut socket = Socket::new();
        assert_eq!(socket.comes(&broken(0), stranger(1), 10), 0);
        assert_eq!(socket.comes(&[0; 5], TARGET, 10), 0);
        assert_eq!(socket.comes(&[], TARGET, 1), 0);
        let mut longest = sealed(0);
        longest.resize(UDP_MTU, 0);
        assert_eq!(socket.comes(&longest, TARGET, 1), 1);
        longest.push(0);
        assert_eq!(socket.comes(&longest, TARGET, 1), 0);
        assert_eq!(socket.counted(), [22, 22, 0]);
    }

    /// Whom this node blocks has done something on a connection. Links go on, for
    /// anybody can write its address on a packet.
    #[test]
    fn a_blocked_address_brings_nothing_but_its_links() {
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let (guard, now, packet) = (Arc::clone(&socket.guard), socket.now, of(datagram(), link));
        for ip in [stranger(1), TARGET] {
            let dismiss = Box::new(|| {});
            let there = Neighbour::new(&guard, ip, true, dismiss, Arc::default(), now);
            (0..100).for_each(|_| there.blame(Offence::Broken, now));
            assert!(!guard.lets_in(ip, true, now));
        }
        assert_eq!(socket.comes(&sealed(0), stranger(1), 10), 0);
        assert_eq!(socket.comes(&packet, stranger(1), 10), 10);
        assert_eq!(socket.comes(&sealed(0), TARGET, 10), 10, "it was named");

        // What the host blocks brings nothing at all.
        for ip in [stranger(1), TARGET] {
            guard.block(ip, None, now);
            assert_eq!(socket.comes(&packet, ip, 10), 0);
            assert_eq!(socket.comes(&sealed(0), ip, 10), 0);
            assert!(guard.unblock(ip, now));
            assert_eq!(socket.comes(&packet, ip, 10), 10);
            assert_eq!(socket.comes(&sealed(0), ip, 10), 10);
        }
    }

    #[test]
    fn other_limits_hold_for_the_next_packets() {
        let mut socket = Socket::new().flooded();
        for (rate, target, strangers) in [(10, 10, 6), (0, 5_000, 5_000), (100, 100, 51)] {
            socket.guard.set_limits(PeerLimits::new().key_work(rate));
            let now = socket.now;
            socket.senders.keeps_to_the_limits(now);
            assert_eq!(socket.comes(&sealed(0), TARGET, 5_000), target);
            assert_eq!(socket.comes(&sealed(0), stranger(1), 5_000), strangers);
            // The same ones again are no new start.
            socket.senders.keeps_to_the_limits(now);
            let more = socket.comes(&sealed(0), TARGET, 1);
            assert_eq!(more, usize::from(rate == 0));
        }
    }

    /// The event loop is busy, and somebody fills the room meanwhile.
    #[test]
    fn what_waits_is_not_pushed_out_by_somebody_else() {
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let (now, room) = (socket.now, ROOM / LEAST);
        for _ in 0..5_000 {
            socket.senders.came(&sealed(1), TARGET, now);
        }
        assert_eq!(socket.counted()[0], (5_000 - room) as u64);
        for _ in 0..1_000 {
            socket.senders.came(&of(datagram(), link), stranger(1), now);
        }
        // Who has more made the room, and they take turns.
        let (tx, mut rx) = mpsc::channel(room);
        assert_eq!(socket.senders.hand_on(&tx), Ok(()));
        let came: Vec<bool> = std::iter::from_fn(|| rx.try_recv().ok())
            .map(|packet| packet.data[2..18] == link)
            .collect();
        assert_eq!(came.len(), room);
        assert_eq!(came.iter().filter(|link| **link).count(), 1_000);
        assert_eq!(came[..2_000].iter().filter(|link| **link).count(), 1_000);

        // Nor does a stranger push out what comes from where the interface sends
        // to. Without a limit, for with one there is no filling the room.
        let mut socket = Socket::new();
        socket.guard.set_limits(PeerLimits::new().key_work(0));
        socket.senders.keeps_to_the_limits(now);
        for (packet, from, count) in [(1, stranger(1), 5_000), (2, TARGET, 500)] {
            for _ in 0..count {
                socket.senders.came(&sealed(packet), from, now);
            }
        }
        let waits: Vec<u8> = std::iter::from_fn(|| socket.senders.next())
            .map(|packet| packet.data[1])
            .collect();
        assert_eq!(waits.len(), room);
        assert_eq!(waits.iter().filter(|from| **from == 2).count(), 500);
        assert_eq!(
            waits[..1_000].iter().filter(|from| **from == 2).count(),
            500
        );
    }

    /// Whoever is at the other end of a link, or has seen its number, may bring as
    /// much as they like with it. That is no other link's loss, and nobody else's.
    #[test]
    fn each_link_waits_in_a_line_of_its_own() {
        let mut socket = Socket::new();
        let (now, room) = (socket.now, ROOM / LEAST);
        let [much, some] = [[1; 16], [2; 16]].map(|link| of(datagram(), link));
        for packet in [&much, &some] {
            socket.senders.sent(packet);
        }
        let new = of(link_proof(0), socket.makes_a_link(true));
        let brings = [(much, 5_000), (some, 500), (sealed(0), 500), (new, 1)];
        for (packet, count) in &brings {
            for _ in 0..*count {
                socket.senders.came(packet, stranger(1), now);
            }
        }
        let waits: Vec<_> = std::iter::from_fn(|| socket.senders.next())
            .map(|packet| packet.data)
            .collect();
        let of_each = brings.map(|(packet, _)| waits.iter().filter(|w| **w == packet).count());
        assert_eq!(of_each, [room - 1_001, 500, 500, 1]);
    }

    /// Strangers may ask for so many paths at once that the room is full of it. The
    /// answer to a link request has its place all the same.
    #[test]
    fn a_new_link_waits_in_another_line_than_everybody_else() {
        let mut socket = Socket::new();
        let link = socket.makes_a_link(true);
        let (now, room) = (socket.now, ROOM / LEAST);
        for _ in 0..room {
            socket.senders.came(&path_request(0), stranger(1), now);
        }
        assert_eq!(socket.counted()[0], 0);
        socket
            .senders
            .came(&of(link_proof(0), link), stranger(1), now);
        let answers = std::iter::from_fn(|| socket.senders.next())
            .filter(|packet| packet.data[2..18] == link)
            .count();
        assert_eq!((answers, socket.counted()[0]), (1, 1));
    }

    #[test]
    fn the_event_loop_gets_as_many_as_it_takes() {
        let mut socket = Socket::new();
        let now = socket.now;
        let (tx, mut rx) = mpsc::channel(3);
        assert!(!socket.senders.has_some());
        for _ in 0..5 {
            socket.senders.came(&sealed(0), TARGET, now);
        }
        for (gets, more) in [(3, true), (2, false), (0, false)] {
            assert_eq!(socket.senders.hand_on(&tx), Ok(()));
            let got = std::iter::from_fn(|| rx.try_recv().ok()).count();
            assert_eq!((got, socket.senders.has_some()), (gets, more));
        }
        drop(rx);
        assert_eq!(socket.senders.hand_on(&tx), Ok(()), "nothing to tell it");
        socket.senders.came(&sealed(0), TARGET, now);
        assert_eq!(socket.senders.hand_on(&tx), Err(()));
    }

    /// A new link has room for its first packets, and nothing else takes it.
    #[test]
    fn the_room_for_a_new_link_is_for_nothing_else() {
        let mut socket = Socket::new();
        let link = socket.makes_a_link(true);
        let mut socket = socket.flooded();
        let mut request = of(link_request(0), link);
        request[0] |= (DestinationType::Link as u8) << 2;
        assert_eq!(socket.comes(&request, stranger(9), 10), 0);
        let answer = of(link_proof(0), link);
        assert_eq!(socket.comes(&answer, stranger(7), 1), 1);
    }

    /// Named to the kernel are the addresses that this interface sends to, and
    /// where its links have their other ends.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn in_a_flood_the_kernel_lets_in_whom_this_node_waits_for() {
        use super::super::udp_filter::tests::get_in;
        let ip = |n| IpAddr::from([127, 0, 0, n]);
        let bound = bound().await;
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let now = socket.now;
        socket.senders.sends_to([ip(2)].into_iter(), now);
        // A flood of 100,000 in a period of the sieve, or none.
        let goes_on = |socket: &mut Socket, flood: usize| {
            socket.comes(&sealed(0), stranger(1), flood);
            socket.is_sieved(&bound);
        };

        goes_on(&mut socket, 100);
        assert!(!socket.senders.sieves());
        assert_eq!(get_in(&bound, "127.0.0.4", 100).await, 100);
        goes_on(&mut socket, 100_000);
        assert!(socket.senders.sieves());
        assert_eq!(get_in(&bound, "127.0.0.2", 100).await, 100);
        assert!(get_in(&bound, "127.0.0.3", 100).await < 20);

        // The link has an end there now.
        let before = socket.counted()[0];
        assert_eq!(socket.comes(&of(datagram(), link), ip(3), 1), 1);
        goes_on(&mut socket, 1_000);
        assert_eq!(get_in(&bound, "127.0.0.3", 100).await, 100);
        assert_eq!(get_in(&bound, "127.0.0.2", 100).await, 100);
        // And the interface sends to nobody.
        let now = socket.now;
        socket.senders.sends_to([].into_iter(), now);
        goes_on(&mut socket, 1_000);
        assert!(socket.senders.sieves());
        assert_eq!(get_in(&bound, "127.0.0.3", 100).await, 100);
        assert!(get_in(&bound, "127.0.0.2", 100).await < 20);
        // What the kernel dropped is counted too: 99 for each that got in.
        let dropped = socket.counted()[0] - before;
        assert!((195_000..205_000).contains(&dropped), "{dropped}");

        // It is over, and it takes the sieve a while to be sure of that.
        for sieves in [true, false] {
            goes_on(&mut socket, 0);
            assert_eq!(socket.senders.sieves(), sieves);
        }
        assert_eq!(get_in(&bound, "127.0.0.4", 100).await, 100);

        // A call is no flood, however much it brings, and whom this node sends to is
        // none that the kernel can help with.
        assert_eq!(socket.comes(&of(datagram(), link), ip(3), 100_000), 100_000);
        goes_on(&mut socket, 0);
        assert!(!socket.senders.sieves());
        let now = socket.now;
        socket.senders.sends_to([ip(2)].into_iter(), now);
        socket.comes(&sealed(0), ip(2), 100_000);
        goes_on(&mut socket, 0);
        assert!(!socket.senders.sieves());
        // What one is depends on the limits.
        for (limit, flood, sieves) in [(10, 100, true), (0, 100_000, false)] {
            socket.guard.set_limits(PeerLimits::new().key_work(limit));
            let now = socket.now;
            socket.senders.keeps_to_the_limits(now);
            goes_on(&mut socket, flood);
            assert_eq!(socket.senders.sieves(), sieves, "{flood} with {limit}");
        }
    }

    #[cfg(any(target_os = "linux", target_os = "android"))]
    async fn bound() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").await.unwrap()
    }

    /// Somebody has a link here and floods beside it. That address is then like
    /// any other to the kernel, though the link goes on, and what is no packet
    /// counts as well.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn a_link_brings_no_flood_in() {
        use super::super::udp_filter::tests::get_in;
        let bound = bound().await;
        let from = IpAddr::from([127, 0, 0, 3]);
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let of_the_link = of(datagram(), link);
        for flood in [sealed(0), path_request(0), broken(0)] {
            for _ in 0..3 {
                assert_eq!(socket.comes(&of_the_link, from, 1), 1);
                socket.comes(&flood, from, 50_000);
                assert_eq!(socket.comes(&of_the_link, from, 1), 1);
                socket.is_sieved(&bound);
                assert!(socket.senders.sieves(), "{flood:?}");
                let get_in = get_in(&bound, "127.0.0.3", 100).await;
                assert!(get_in < 20, "{get_in} of a flood of {flood:?}");
            }
            // A while after that it is no flood any more. Somebody else's is.
            socket.now += Duration::from_secs(10);
            assert_eq!(socket.comes(&of_the_link, from, 1), 1);
            socket.comes(&flood, stranger(1), 50_000);
            socket.is_sieved(&bound);
            assert!(socket.senders.sieves());
            assert_eq!(get_in(&bound, "127.0.0.3", 100).await, 100);
        }
        // What the host blocks is out at once.
        socket.guard.block(from, None, socket.now);
        assert_eq!(socket.comes(&of_the_link, from, 1), 0);
        socket.comes(&sealed(0), stranger(1), 50_000);
        socket.is_sieved(&bound);
        assert!(get_in(&bound, "127.0.0.3", 100).await < 20);
    }

    /// Somebody has seen the link's number and sends what looks like the link's,
    /// from as many addresses as they like. The link's end is where it was for as
    /// long as it is heard there, and all that comes from there gets in.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn nobody_takes_the_place_of_a_links_end() {
        use super::super::udp_filter::tests::get_in;
        let bound = bound().await;
        let [here, there] = [3, 4].map(|n| IpAddr::from([127, 0, 0, n]));
        let mut socket = Socket::new();
        let link = socket.has_a_link();
        let packet = of(datagram(), link);
        // It has not been there for a while, and moves.
        for (end, name, other) in [
            (here, "127.0.0.3", "127.0.0.4"),
            (there, "127.0.0.4", "127.0.0.5"),
        ] {
            for _ in 0..3 {
                assert_eq!(socket.comes(&packet, end, 1), 1);
                for n in 0..=u8::MAX {
                    assert_eq!(socket.comes(&packet, stranger(n), 100), 100);
                }
                socket.is_sieved(&bound);
            }
            assert!(socket.senders.sieves());
            assert_eq!(get_in(&bound, name, 100).await, 100);
            assert!(get_in(&bound, other, 100).await < 20);
            socket.now += MOVES;
        }
    }

    /// The kernel hears it when a link has left a place, also when it is now where
    /// this interface sends to, which takes none.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn the_kernel_hears_of_a_place_that_was_left() {
        use super::super::udp_filter::tests::get_in;
        let bound = bound().await;
        let [target, first, second] = [2, 3, 4].map(|n| IpAddr::from([127, 0, 0, n]));
        let mut socket = Socket::new();
        let (link, now) = (socket.has_a_link(), socket.now);
        socket.senders.sends_to([target].into_iter(), now);
        // The flood stays the same, for which alone the kernel would hear nothing new.
        let time = (MOVES + Sieve::PERIOD).as_secs_f64();
        let gets_in = (enough(socket.senders.rate) * time) as usize;
        let mut share = None;
        for (from, get_ins) in [(first, true), (second, true), (target, false)] {
            assert_eq!(socket.comes(&of(datagram(), link), from, 1), 1);
            let flood = if share.is_none() { 100_000 } else { gets_in };
            socket.comes(&sealed(0), stranger(1), flood);
            socket.is_sieved(&bound);
            assert!(socket.senders.sieves());
            let before = share.replace(socket.senders.sieve.share());
            assert!(before.is_none() || before == share);
            let of_the_first = get_in(&bound, "127.0.0.3", 100).await;
            assert_eq!(of_the_first == 100, get_ins, "{of_the_first} from {from}");
            socket.now += MOVES;
        }
        assert_eq!(get_in(&bound, "127.0.0.4", 100).await, 100);
    }

    /// One link that moves all the time has two places, so it takes none of anybody
    /// else's. Whoever took its place while it was quiet for a second has not put it
    /// out: that takes two.
    #[test]
    fn a_link_has_two_places_at_the_most() {
        let mut socket = Socket::new();
        let [quiet, moves] = [[1; 16], [2; 16]];
        for link in [quiet, moves] {
            socket.senders.sent(&of(datagram(), link));
        }
        let at = |socket: &Socket| {
            let ends = socket.senders.ends.iter();
            let mut at: Vec<SourceKey> = ends.map(|(from, _)| *from).collect();
            at.sort();
            at
        };
        let sorted = |of: &[u8]| -> Vec<SourceKey> {
            let mut of: Vec<_> = of.iter().map(|n| stranger(*n).into()).collect();
            of.sort();
            of
        };
        assert_eq!(socket.comes(&of(datagram(), quiet), stranger(200), 1), 1);
        for n in 0..100 {
            assert_eq!(socket.comes(&of(datagram(), moves), stranger(n), 1), 1);
            let expected = if n == 0 {
                vec![0, 200]
            } else {
                vec![n - 1, n, 200]
            };
            assert_eq!(at(&socket), sorted(&expected));
            socket.now += MOVES;
        }
        // Back and forth is no third place.
        for n in [98, 99, 98] {
            assert_eq!(socket.comes(&of(datagram(), moves), stranger(n), 1), 1);
            assert_eq!(at(&socket), sorted(&[98, 99, 200]));
            socket.now += MOVES;
        }
        // Another link is heard from there since, and keeps the place.
        assert_eq!(socket.comes(&of(datagram(), quiet), stranger(98), 1), 1);
        for n in [1, 2] {
            assert_eq!(socket.comes(&of(datagram(), moves), stranger(n), 1), 1);
            socket.now += MOVES;
        }
        assert_eq!(at(&socket), sorted(&[1, 2, 98, 200]));
    }

    /// Whoever this interface sends to gets in anyway. So they take no place of who
    /// has a link here.
    #[test]
    fn whom_this_node_sends_to_takes_no_place() {
        let mut socket = Socket::new();
        let targets = (0..=u8::MAX).map(|n| IpAddr::from([127, 0, 1, n]));
        let now = socket.now;
        socket.senders.sends_to(targets.clone(), now);
        let link = socket.has_a_link();
        for (n, end) in std::iter::once(stranger(9)).chain(targets).enumerate() {
            assert_eq!(socket.comes(&of(datagram(), link), end, 1), 1);
            socket.now += MOVES;
            let ends: Vec<_> = socket.senders.ends.iter().map(|(from, _)| *from).collect();
            let expected = (n < 2).then(|| stranger(9).into());
            assert_eq!(ends, Vec::from_iter(expected), "after {n} moves");
        }
    }

    #[derive(Debug, Clone)]
    struct Step {
        after: Duration,
        /// The target, a stranger, or the link from anywhere.
        who: u8,
        what: u8,
        count: usize,
    }

    fn steps() -> impl Strategy<Value = Vec<Step>> {
        let step = (0..400u64, 0..6u8, 0..3u8, 1..400usize);
        let step = step.prop_map(|(after, who, what, count)| Step {
            after: Duration::from_millis(after),
            who,
            what,
            count,
        });
        prop::collection::vec(step, 1..80)
    }

    proptest! {
        #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

        /// Whatever comes in whatever order: a link has all, strangers together no
        /// more than their limit, and each of four what is its own.
        #[test]
        fn everybody_has_what_is_theirs(steps in steps()) {
            let mut socket = Socket::new();
            let link = socket.has_a_link();
            let start = socket.now;
            // What the link took of the strangers' limit until it had both ends.
            let mut taken = 1.0;
            let mut targets = 0.0;
            let mut own = [100.0f64; 4];
            for step in steps {
                socket.now += step.after;
                let earned = step.after.as_secs_f64() * 100.0;
                own.iter_mut().for_each(|own| *own = (*own + earned).min(100.0));
                let (packet, costs) = match step.what {
                    0 => (sealed(0), 1.0),
                    1 => (announce(0), 1.0),
                    _ => (path_request(0), LITTLE),
                };
                match step.who {
                    0 => targets += costs * socket.comes(&packet, TARGET, step.count) as f64,
                    n @ 1..=4 => {
                        let own = &mut own[usize::from(n) - 1];
                        for _ in 0..step.count {
                            let got = socket.comes(&packet, stranger(n), 1);
                            if *own >= costs + 1e-6 {
                                prop_assert_eq!(got, 1, "{} left for {}", own, n);
                            }
                            *own = (*own - costs).max(0.0);
                            taken += costs * got as f64;
                        }
                    }
                    _ => {
                        let packet = of(datagram(), link);
                        let from = stranger(step.what);
                        prop_assert_eq!(socket.comes(&packet, from, step.count), step.count);
                    }
                }
                let limit = RATE as f64 * (1.0 + (socket.now - start).as_secs_f64()) + 1e-3;
                prop_assert!(taken <= limit, "{} of {}", taken, limit);
                prop_assert!(targets <= limit, "{} of {}", targets, limit);
            }
        }
    }
}
