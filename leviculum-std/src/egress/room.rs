//! How much of what the bulk sessions have waits in the node's queue (+ciris).
//!
//! What is in the queue has its place there: a session's packets keep their
//! order ([`super::lanes`]), so that a sound takes along the pictures of its
//! link which are in it already. So there is little, for all sessions together
//! as much as keeps the uplink busy ([`AT_HOME`]), and the rest waits with
//! them, where streams still go by their priority.
//!
//! A packet finds room if little waits of what goes before it, or with it. So
//! what is urgent does, however much else there is. Files are counted apart
//! from calls, for they are sent something of the uplink in any case
//! ([`super::EgressFloor`]), and something of theirs has to be there for that.
//!
//! Sessions look for room at the same moment, when the pictures for all viewers
//! of a camera begin. So what one may put in counts as there until it is done.
//! One that finds no room says what it has, and is called when its turn has
//! come: the most urgent first, whoever has it.

use std::collections::HashSet;
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::bulk::HomeRoom;
use leviculum_core::transport::InterfaceId;

use super::lanes::{tier, Rank};
use super::{Desk, State, LOW_TIER, TIERS};
#[cfg(test)]
use crate::sync_ext::MutexRecover;

/// How much of what the uplink takes may wait of what goes before a packet:
/// enough for a pump that a timer wakes, which is late by a millisecond or two.
pub(super) const AT_HOME: Duration = Duration::from_micros(2_500);

/// How much a session is thought to bring that was told there is room.
const CALLED_FOR: usize = 32 * 1024;

/// One that was told so and does not bring it for so long keeps nobody waiting.
/// What waited goes when the pump's timer fires: on Windows up to 16 ms later.
const COMES_WITHIN: Duration = Duration::from_millis(5);

/// What a session may put into the queue.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Room {
    pub(crate) streams: HomeRoom,
    /// What there is room for in all while nothing waits, if the uplink has a
    /// rate.
    pub(crate) most: Option<usize>,
}

/// What a session would send if there were room: the priority of the stream,
/// and when that was opened if of its like the oldest goes first.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Wants {
    pub(crate) priority: u8,
    pub(crate) since: Option<Instant>,
}

/// The sessions that have something for the queue, or are about to.
#[derive(Default)]
pub(super) struct Gate {
    /// Those that wait for room, the first in line first.
    waiting: Vec<Waiter>,
    /// Those that looked how much there is and are not done yet.
    busy: Vec<Busy>,
}

struct Waiter {
    desk: Arc<Desk>,
    interface: InterfaceId,
    /// Its place in line ([`Desk::rank`]).
    rank: Rank,
    priority: usize,
    /// When it was told that there is room.
    called: Option<Instant>,
}

struct Busy {
    desk: Arc<Desk>,
    /// What it may put in, and the tier of that.
    may: usize,
    tier: usize,
    /// When it looked.
    since: Instant,
}

/// Whether what has this tier is counted with the files.
const fn is_low(tier: usize) -> bool {
    tier >= LOW_TIER
}

impl Waiter {
    /// Whether nobody needs to wait for it.
    fn is_lost(&self, now: Instant) -> bool {
        let called = self.called.map(|at| now.saturating_duration_since(at));
        called.is_some_and(|since| since > COMES_WITHIN)
    }
}

impl Gate {
    /// Whether a session looked how much room there is, and seals what it brings.
    pub(super) fn anybody_seals(&self) -> bool {
        !self.busy.is_empty()
    }

    /// The session at `desk` no longer waits, and has put in what it may.
    fn take(&mut self, desk: &Arc<Desk>) {
        self.busy.retain(|busy| !Arc::ptr_eq(&busy.desk, desk));
        self.waiting
            .retain(|waiter| !Arc::ptr_eq(&waiter.desk, desk));
    }

    /// What those may still put in that looked, of calls and of files.
    fn promised(&self) -> [usize; 2] {
        let mut promised = [0; 2];
        for busy in &self.busy {
            promised[usize::from(is_low(busy.tier))] += busy.may;
        }
        promised
    }
}

impl State {
    /// How much may wait of what goes before a packet, at `rate` bytes a
    /// second. However slow that is, one packet may always wait.
    pub(super) fn most_at_home(rate: f64) -> usize {
        ((rate * AT_HOME.as_secs_f64()) as usize).max(1)
    }

    /// How much more of streams the queue takes for `interface`, by priority.
    /// What waits for another one that takes nothing is in nobody's way.
    fn room_for(&self, interface: InterfaceId, rate: f64) -> HomeRoom {
        let mut waits = [0; TIERS];
        for queue in &self.ifaces {
            if queue.port.id == interface || !queue.is_stuck() {
                for (all, bytes) in waits.iter_mut().zip(queue.streams) {
                    *all += bytes;
                }
            }
        }
        let mut before = [0, 1, 2, 3].map(|priority| waits[tier(priority)]);
        let [calls, files] = self.gate.promised();
        before[1] += before[0] + calls;
        before[2] += files;
        before[3] += before[2];
        let most = Self::most_at_home(rate);
        before.map(|before| most.saturating_sub(before))
    }

    /// The tier of whoever is first in line, but for those whose interface takes
    /// nothing.
    pub(super) fn first_in_line(&self) -> Option<usize> {
        let is_stuck = |id| self.ifaces.iter().any(|q| q.port.id == id && q.is_stuck());
        let mut line = self.gate.waiting.iter().filter(|w| !is_stuck(w.interface));
        line.next().map(|waiter| waiter.rank.0)
    }

    /// The interfaces that take nothing, though something waits for them.
    /// Whoever waits for room on one of them could do nothing with it, and
    /// nobody waits for that one.
    fn stuck(&self) -> HashSet<InterfaceId> {
        let stuck = self.ifaces.iter().filter(|queue| queue.is_stuck());
        stuck.map(|queue| queue.port.id).collect()
    }

    /// The session at `desk`, which would send this next on `interface`, looks
    /// how much room there is. Up to `batch` bytes of that are its own until it
    /// is done ([`Self::is_done`]).
    pub(super) fn looks(
        &mut self,
        interface: InterfaceId,
        desk: &Arc<Desk>,
        next: Option<Wants>,
        batch: usize,
        rate: f64,
        now: Instant,
    ) -> HomeRoom {
        self.gate.take(desk);
        let mut room = self.room_for(interface, rate);
        let Some(next) = next else {
            (0..4).for_each(|priority| desk.leaves_the_line(priority));
            return room;
        };
        let own = desk.rank(next, now);
        let first = usize::from(next.priority);
        let half = Self::most_at_home(rate).div_ceil(2);
        let stuck = self.stuck();
        for waiter in &self.gate.waiting {
            if waiter.is_lost(now) || stuck.contains(&waiter.interface) {
                continue;
            }
            // What else the session has goes behind the waiter's. There is room
            // for both if both would be called.
            for (priority, room) in room.iter_mut().enumerate().skip(first) {
                let behind = priority > first || waiter.rank < own;
                let same = is_low(waiter.rank.0) == is_low(tier(priority as u8));
                if behind && same && waiter.priority <= priority {
                    let left = room.saturating_sub(CALLED_FOR);
                    *room = if left >= half { left } else { 0 };
                }
            }
        }
        let may = room[first].min(batch);
        if may > 0 {
            desk.leaves_the_line(next.priority);
        }
        self.gate.busy.push(Busy {
            desk: Arc::clone(desk),
            may,
            tier: own.0,
            since: now,
        });
        room
    }

    /// Until when a packet of this tier waits for something more urgent that a
    /// session is about to bring. `None`: nobody is. What the uplink misses
    /// meanwhile goes after that.
    pub(super) fn waits_for_others(&mut self, tier: usize, now: Instant) -> Option<Instant> {
        let first = self.gate.waiting.first();
        if first.is_some_and(|first| first.rank.0 < tier) {
            self.call(now);
        }
        let waiting = self.gate.waiting.iter();
        let called = waiting.filter(|w| w.rank.0 < tier).filter_map(|w| w.called);
        let busy = self.gate.busy.iter();
        let seal = busy.filter(|b| b.tier < tier).map(|b| b.since);
        let until = called.chain(seal).max()? + COMES_WITHIN;
        (until > now).then_some(until)
    }

    /// The session at `desk` has put in what it could, and waits for room for
    /// this if there was none.
    pub(super) fn is_done(
        &mut self,
        desk: &Arc<Desk>,
        wants: Option<(InterfaceId, Wants)>,
        now: Instant,
    ) {
        self.gate.take(desk);
        desk.waits(wants.is_some(), self.sent);
        if let Some((interface, wants)) = wants {
            let rank = desk.rank(wants, now);
            let at = self.gate.waiting.partition_point(|w| w.rank <= rank);
            let waiter = Waiter {
                desk: Arc::clone(desk),
                interface,
                rank,
                priority: usize::from(wants.priority),
                called: None,
            };
            self.gate.waiting.insert(at, waiter);
        }
        self.call(now);
    }

    /// Tell those that wait for room that there is some, in their order and as
    /// long as there is.
    pub(super) fn call(&mut self, now: Instant) {
        if self.gate.waiting.is_empty() {
            return;
        }
        let Some(rate) = self.rate_bps.map(|rate| rate as f64 / 8.0) else {
            // Whatever comes goes on at once.
            for waiter in self.gate.waiting.drain(..) {
                waiter.desk.call();
            }
            return;
        };
        let half = Self::most_at_home(rate).div_ceil(2);
        let stuck = self.stuck();
        // What those bring that were told, of calls and of files. `None`: there
        // is no room for the first in line.
        let mut expected = [Some(0), Some(0)];
        for at in 0..self.gate.waiting.len() {
            let waiter = &self.gate.waiting[at];
            let expected = &mut expected[usize::from(is_low(waiter.rank.0))];
            let Some(others) = *expected else {
                continue;
            };
            if waiter.is_lost(now) || stuck.contains(&waiter.interface) {
                continue;
            }
            let room = self.room_for(waiter.interface, rate)[waiter.priority];
            *expected = (room >= half + others).then_some(others + CALLED_FOR);
            if expected.is_none() || waiter.called.is_some() {
                continue;
            }
            waiter.desk.call();
            self.gate.waiting[at].called = Some(now);
        }
    }
}

#[cfg(test)]
impl super::EgressScheduler {
    /// How many sessions wait for room, and how many look for it just now.
    pub(crate) fn at_the_gate(&self) -> (usize, usize) {
        let st = self.state.lock_recover();
        (st.gate.waiting.len(), st.gate.busy.len())
    }
}

#[cfg(test)]
mod tests {
    use super::super::lanes::tests::{rig, woken, Rig, RATE};
    use super::super::ports::tests::{drain, packet};
    use super::super::{EgressFloor, LaneQueue, StreamPacket, Told, Waits};
    use super::*;
    use crate::interfaces::OutgoingPacket;
    use leviculum_core::egress::{FrameClass, FrameHint};
    use proptest::prelude::*;
    use std::collections::VecDeque;

    /// A session of the rig.
    struct Peer {
        port: usize,
        desk: Arc<Desk>,
    }

    fn wants(priority: u8) -> Wants {
        Wants {
            priority,
            since: None,
        }
    }

    impl Rig {
        fn peer(&self, port: usize) -> Peer {
            Peer {
                port,
                desk: self.desk(),
            }
        }

        /// What room there is for `peer`, which would send `next`.
        fn looks(&self, ms: u64, peer: &Peer, next: Option<Wants>) -> Option<HomeRoom> {
            let port = self.ports.get(peer.port);
            let at = self.at(ms);
            self.egress
                .look_at(at, port, &peer.desk, next, 64_000, &mut Told::default())
                .map(|room| room.streams)
        }

        fn done(&self, ms: u64, peer: &Peer, wants: Option<Wants>) {
            let port = self.ports.get(peer.port);
            self.egress.done_at(self.at(ms), port, &peer.desk, wants);
        }

        /// It looks, puts in `packets`, and is done.
        fn puts(&self, ms: u64, peer: &Peer, packets: Vec<StreamPacket>) {
            self.looks(ms, peer, Some(wants(packets[0].priority)));
            self.offer(ms, peer.port, &peer.desk, packets);
            self.done(ms, peer, None);
        }
    }

    /// `n` packets of 500 bytes: half a millisecond each.
    fn some(n: u8, priority: u8) -> Vec<StreamPacket> {
        (0..n).map(|mark| packet(mark, 500, priority)).collect()
    }

    /// What waits for the uplink is the most urgent of what is in the queue and of
    /// what the sessions have. What waits for an interface that takes nothing would
    /// not leave sooner if there were more of the uplink.
    #[tokio::test]
    async fn it_is_known_what_waits_for_the_uplink() {
        let waits = |w: &Rig| w.egress.state.lock_recover().waits();
        // In the queue.
        for (priority, what) in [Waits::Calls, Waits::Calls, Waits::Files, Waits::Files]
            .into_iter()
            .enumerate()
        {
            let mut w = rig(2, RATE);
            w.add(1);
            assert_eq!(waits(&w), Waits::Nothing);
            w.fill(20, RATE);
            w.puts(1, &w.peer(0), some(1, priority as u8));
            assert_eq!(waits(&w), what, "{priority}");
            w.puts(1, &w.peer(1), some(1, 3));
            assert_eq!(waits(&w), what, "{priority}");
        }
        // With the sessions, and one of them at an interface that is stuck.
        for (priority, what) in [Waits::Calls, Waits::Calls, Waits::Files, Waits::Files]
            .into_iter()
            .enumerate()
        {
            let mut w = rig(1, RATE);
            w.add(1);
            let (one, other) = (w.peer(0), w.peer(1));
            w.done(1, &one, Some(wants(priority as u8)));
            assert_eq!(waits(&w), what, "{priority}");
            w.done(1, &one, None);
            assert_eq!(waits(&w), Waits::Nothing);

            w.puts(1, &other, some(2, 0));
            w.egress.run(w.at(1));
            w.done(1, &other, Some(wants(0)));
            assert_eq!(waits(&w), Waits::Nothing, "it is stuck");
            w.done(1, &one, Some(wants(priority as u8)));
            assert_eq!(waits(&w), what, "{priority}");
        }
    }

    /// All sessions together have as much in the queue as leaves in a few
    /// milliseconds, of what goes before a packet or with it. Files are counted
    /// apart.
    #[tokio::test]
    async fn there_is_room_for_what_goes_first() {
        let mut w = rig(2, RATE);
        let (one, other) = (w.peer(0), w.peer(1));
        assert_eq!(w.looks(0, &other, None), Some([2_500; 4]));
        w.fill(20, RATE);
        w.puts(1, &one, some(4, 1));
        assert_eq!(w.looks(1, &other, None), Some([2_500, 500, 2_500, 2_500]));
        // It takes the pictures along.
        w.puts(1, &one, some(1, 0));
        assert_eq!(w.looks(1, &other, None), Some([0, 0, 2_500, 2_500]));
        w.puts(1, &other, some(1, 3));
        assert_eq!(w.looks(1, &one, None), Some([0, 0, 2_500, 2_000]));
        w.puts(1, &one, some(1, 2));
        assert_eq!(w.looks(1, &other, None), Some([0, 0, 2_000, 1_500]));
        for ms in 2..40 {
            w.egress.run(w.at(ms));
        }
        assert_eq!(w.looks(40, &other, None), Some([2_500; 4]));

        // However slow, one packet may always wait.
        w.egress.set_rate(Some(1_000));
        assert_eq!(w.looks(40, &one, None), Some([1; 4]));
        w.egress.set_rate(None);
        assert_eq!(w.looks(40, &one, None), None, "nothing waits");
    }

    /// Sessions look at the same moment. What one may put in is there for the
    /// others until it is done, and also when it puts nothing in.
    #[tokio::test]
    async fn what_one_looks_at_is_its_own() {
        let mut w = rig(3, RATE);
        w.fill(20, RATE);
        let (one, other, file) = (w.peer(0), w.peer(1), w.peer(2));
        assert_eq!(w.looks(1, &one, Some(wants(1))), Some([2_500; 4]));
        let left = [2_500, 0, 2_500, 2_500];
        assert_eq!(w.looks(1, &other, Some(wants(1))), Some(left));
        w.done(1, &other, Some(wants(1)));
        assert!(!woken(&other.desk));
        // Of files it is their own as well.
        assert_eq!(w.looks(1, &file, Some(wants(3))), Some(left));
        assert_eq!(w.looks(1, &other, None), Some([2_500, 0, 0, 0]));
        w.done(1, &file, None);
        w.done(1, &other, Some(wants(1)));
        assert!(!woken(&other.desk));
        w.done(1, &one, None);
        assert!(woken(&other.desk));
        assert_eq!(w.looks(1, &other, Some(wants(1))), Some([2_500; 4]));

        // No more than it puts in at a time.
        let (port, next) = (w.ports.get(other.port), Some(wants(1)));
        let room = w.egress.look_at(
            w.at(2),
            port,
            &other.desk,
            next,
            1_000,
            &mut Told::default(),
        );
        let (streams, most) = ([2_500; 4], Some(2_500));
        assert_eq!(room, Some(Room { streams, most }));
        assert_eq!(w.looks(2, &one, None), Some([2_500, 1_500, 2_500, 2_500]));
    }

    /// Of those that wait the most urgent is called first, whoever has it, and
    /// of its like the oldest, or who has waited longest.
    #[tokio::test]
    async fn they_are_called_in_their_order() {
        let mut w = rig(6, RATE);
        w.fill(20, RATE);
        let all: Vec<_> = (0..6).map(|port| w.peer(port)).collect();
        w.puts(1, &all[0], some(5, 1));
        w.puts(1, &all[0], some(5, 2));
        let picture = |begun| Wants {
            since: Some(w.at(begun)),
            ..wants(1)
        };
        let next = [wants(3), wants(3), wants(2), picture(3), picture(2)];
        let looks = |w: &Rig, ms, n: usize| {
            let next = next[n - 1];
            let room = w.looks(ms, &all[n], Some(next)).unwrap();
            room[usize::from(next.priority)]
        };
        // The first comes again by itself, and stays where it is.
        for (ms, n) in [(4, 1), (5, 2), (6, 3), (7, 4), (8, 5), (9, 1)] {
            assert_eq!(looks(&w, ms, n), 0);
            w.done(ms, &all[n], Some(next[n - 1]));
            assert!(!woken(&all[n].desk));
        }
        let mut order = vec![];
        for ms in 10..80 {
            w.egress.run(w.at(ms));
            for n in 1..6 {
                if woken(&all[n].desk) && !order.contains(&n) {
                    assert!(looks(&w, ms, n) >= 1_250, "{n}");
                    let packets = some(5, next[n - 1].priority);
                    w.offer(ms, n, &all[n].desk, packets);
                    w.done(ms, &all[n], None);
                    order.push(n);
                }
            }
        }
        assert_eq!(order, [5, 4, 3, 1, 2]);
    }

    /// A session keeps its place while it waits, and no longer: once it has put
    /// something in, or has something else to send, it goes behind its like.
    #[tokio::test]
    async fn a_place_in_line_is_for_what_waits_there() {
        for something_else in [false, true] {
            let mut w = rig(3, RATE);
            w.fill(20, RATE);
            let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
            let priority = u8::from(!something_else);
            let next = Some(wants(priority));
            if something_else {
                w.puts(1, &full, some(5, priority));
                w.looks(2, &first, Some(wants(1)));
                w.done(2, &first, Some(wants(1)));
            } else {
                w.looks(2, &first, next);
            }
            w.looks(3, &second, next);
            w.done(3, &second, next);
            if something_else {
                w.looks(4, &first, next);
            } else {
                w.offer(4, first.port, &first.desk, some(5, priority));
            }
            w.done(4, &first, next);
            let mut ms = 4;
            while !woken(&second.desk) {
                assert!(!woken(&first.desk) && ms < 40, "{something_else}");
                ms += 1;
                w.egress.run(w.at(ms));
            }
            // It is told so once.
            w.egress.run(w.at(ms));
            assert!(!woken(&second.desk));
        }
    }

    /// Nor does a session keep its place that has nothing more to send for a while,
    /// or only something less important.
    #[tokio::test]
    async fn a_place_that_was_given_up_is_gone() {
        for meanwhile in [None, Some(wants(2))] {
            let mut w = rig(3, RATE);
            w.fill(20, RATE);
            let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
            let next = Some(wants(1));
            w.puts(1, &full, some(5, 1));
            for (ms, peer, has) in [
                (2, &first, next),
                (3, &first, meanwhile),
                (4, &second, next),
                (5, &first, next),
            ] {
                w.looks(ms, peer, has);
                w.done(ms, peer, has);
                // For what is less important there is room at once.
                woken(&peer.desk);
            }
            let mut ms = 5;
            while !woken(&second.desk) {
                assert!(!woken(&first.desk) && ms < 40, "{meanwhile:?}");
                ms += 1;
                w.egress.run(w.at(ms));
            }
        }
    }

    /// A session has a file, which waits, and pictures, which go first. The file
    /// keeps its place meanwhile, whether the pictures find room or wait as well.
    #[tokio::test]
    async fn something_urgent_in_between_costs_no_place() {
        for urgent_waits in [false, true] {
            let mut w = rig(4, RATE);
            w.fill(20, RATE);
            let [full, first, second, call] = [0, 1, 2, 3].map(|port| w.peer(port));
            let [picture, file] = [1, 2].map(wants);
            w.puts(1, &full, some(20, 2));
            for (ms, peer) in [(2, &first), (3, &second)] {
                assert_eq!(w.looks(ms, peer, Some(file)).unwrap()[2], 0);
                w.done(ms, peer, Some(file));
            }
            if urgent_waits {
                w.puts(3, &call, some(20, 1));
            }
            let room = w.looks(4, &first, Some(picture)).unwrap();
            assert_eq!(room[1] == 0, urgent_waits);
            let mut shows = urgent_waits;
            if urgent_waits {
                w.done(4, &first, Some(picture));
            } else {
                w.offer(4, first.port, &first.desk, some(1, 1));
                w.done(4, &first, Some(file));
            }
            let mut order = vec![];
            for ms in 5..80 {
                w.egress.run(w.at(ms));
                for peer in [&second, &first] {
                    if !woken(&peer.desk) || order.contains(&peer.port) {
                        continue;
                    }
                    let next = match shows && peer.port == first.port {
                        true => picture,
                        false => file,
                    };
                    let room = w.looks(ms, peer, Some(next)).unwrap();
                    let has_room = room[usize::from(next.priority)] > 0;
                    if has_room {
                        w.offer(ms, peer.port, &peer.desk, some(5, next.priority));
                    }
                    if has_room && next == picture {
                        shows = false;
                    } else if has_room {
                        order.push(peer.port);
                    }
                    let more = !order.contains(&peer.port);
                    let next = if shows && peer.port == first.port {
                        picture
                    } else {
                        file
                    };
                    w.done(ms, peer, more.then_some(next));
                }
            }
            assert_eq!(order, [first.port, second.port], "{urgent_waits}");
        }
    }

    /// What waits in the background takes nothing from the files of others.
    #[tokio::test]
    async fn the_background_is_in_nobodys_way() {
        let mut w = rig(3, RATE);
        w.fill(20, RATE);
        let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
        w.puts(1, &full, some(4, 3));
        w.looks(2, &first, Some(wants(3)));
        w.done(2, &first, Some(wants(3)));
        assert!(!woken(&first.desk), "not for half of the room and less");
        let room = w.looks(3, &second, Some(wants(0)));
        assert_eq!(room, Some([2_500, 2_500, 2_500, 0]));
    }

    /// However many sessions have something at one moment, little of it is in
    /// the queue.
    #[tokio::test]
    async fn little_waits_of_many() {
        let mut w = rig(40, RATE);
        w.fill(3, RATE);
        let all: Vec<_> = (0..40).map(|port| w.peer(port)).collect();
        let mut has = [4u8; 40];
        for (n, peer) in all.iter().enumerate() {
            assert_eq!(w.looks(0, peer, Some(wants(1))).unwrap()[1] > 0, n == 0);
        }
        for peer in &all {
            w.done(0, peer, Some(wants(1)));
        }
        for ms in 0..100 {
            w.egress.run(w.at(ms));
            for (peer, has) in all.iter().zip(&mut has) {
                if woken(&peer.desk) && *has > 0 {
                    let room = w.looks(ms, peer, Some(wants(1))).unwrap()[1];
                    let packets = room.div_ceil(500).min(usize::from(*has)) as u8;
                    *has -= packets;
                    w.offer(ms, peer.port, &peer.desk, some(packets, 1));
                    w.done(ms, peer, (*has > 0).then(|| wants(1)));
                }
            }
            let waits = w.egress.depth().total_bytes();
            assert!(waits < 2_500 + 500, "{waits} bytes");
            // Nor does it run dry while anybody has something.
            assert!(waits > 0 || has.iter().all(|has| *has == 0), "at {ms} ms");
        }
        assert_eq!(has, [0; 40]);
        assert!(w.rx.iter_mut().all(|rx| drain(rx).len() >= 4));
    }

    /// Pictures that wait for room keep no file waiting for its own, or it
    /// would lose what is guaranteed to it. Nor do files keep a call waiting.
    #[tokio::test]
    async fn calls_and_files_wait_apart() {
        for (waits, comes) in [(1, 3), (3, 1), (0, 2), (2, 0)] {
            let mut w = rig(3, RATE);
            w.fill(20, RATE);
            let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
            w.puts(1, &full, some(5, waits));
            let next = Some(wants(waits));
            assert_eq!(w.looks(2, &first, next).unwrap()[usize::from(waits)], 0);
            w.done(2, &first, next);
            let room = w.looks(3, &second, Some(wants(comes))).unwrap();
            assert_eq!(
                room[usize::from(comes)],
                2_500,
                "{waits} waits, {comes} comes"
            );
            w.done(3, &second, Some(wants(comes)));
            assert!(woken(&second.desk) && !woken(&first.desk));
        }
    }

    /// What is more urgent finds room though others wait, and what else its
    /// session has does not come with it before them.
    #[tokio::test]
    async fn who_comes_later_with_something_urgent_goes_first() {
        let mut w = rig(3, RATE);
        w.fill(20, RATE);
        let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
        w.puts(1, &full, some(4, 1));
        w.looks(2, &first, Some(wants(1)));
        w.done(2, &first, Some(wants(1)));
        assert!(!woken(&first.desk), "not for half of the room and less");
        let room = w.looks(3, &second, Some(wants(0)));
        assert_eq!(room, Some([2_500, 0, 2_500, 2_500]));
    }

    /// One that is told that there is room and does not come keeps the others
    /// waiting for a moment only.
    #[tokio::test]
    async fn nobody_waits_for_who_does_not_come() {
        let mut w = rig(3, RATE);
        w.fill(20, RATE);
        let [full, lost, next] = [0, 1, 2].map(|port| w.peer(port));
        w.puts(1, &full, some(5, 1));
        for (ms, peer) in [(2, &lost), (3, &next)] {
            w.looks(ms, peer, Some(wants(1)));
            w.done(ms, peer, Some(wants(1)));
        }
        for ms in 4..23 {
            w.egress.run(w.at(ms));
        }
        assert!(woken(&lost.desk) && !woken(&next.desk));
        assert_eq!(w.looks(24, &next, Some(wants(1))).unwrap()[1], 0);
        w.done(24, &next, Some(wants(1)));
        assert!(!woken(&next.desk));
        assert_eq!(w.looks(40, &next, Some(wants(1))).unwrap()[1], 2_500);
        w.done(40, &next, Some(wants(1)));
        assert!(woken(&next.desk));
    }

    /// Who is called finds room, though others were called before it that have
    /// not come yet: if not, it would be called again, and again at once. And who
    /// is not called finds none.
    #[tokio::test]
    async fn who_is_called_finds_room() {
        for (mbit, called) in [(100, 1), (200, 1), (220, 2), (500, 3), (1_000, 4)] {
            for nth in 0..4 {
                let w = rig(4, mbit * 1_000_000);
                let peers = [0, 1, 2, 3].map(|port| w.peer(port));
                for (ms, peer) in peers.iter().enumerate() {
                    w.done(ms as u64, peer, Some(wants(1)));
                }
                let all = [0, 1, 2, 3].map(|nth| woken(&peers[nth].desk));
                assert_eq!(all, [0, 1, 2, 3].map(|nth| nth < called), "{mbit} Mbit/s");
                let room = w.looks(4, &peers[nth], Some(wants(1))).unwrap()[1];
                assert_eq!(room > 0, all[nth], "{nth}: {room} at {mbit} Mbit/s");
            }
        }
    }

    /// What waits for an interface that takes nothing is in the way of nobody
    /// else. Its own session has no more room for that.
    #[tokio::test]
    async fn a_stuck_interface_takes_no_room() {
        let mut w = rig(1, RATE);
        w.add(2);
        w.fill(5, RATE);
        let (stuck, other) = (w.peer(1), w.peer(0));
        w.puts(0, &stuck, some(5, 1));
        assert_eq!(w.looks(0, &other, Some(wants(1))).unwrap()[1], 0);
        w.done(0, &other, Some(wants(1)));
        assert!(!woken(&other.desk));
        w.egress.run(w.at(20));
        assert_eq!(drain(&mut w.rx[1]).len(), 2);
        assert!(woken(&other.desk));
        assert_eq!(w.looks(20, &other, None), Some([2_500; 4]));
        assert_eq!(w.looks(20, &stuck, None).unwrap()[1], 1_000);
        // It takes something again, and the rest waits for the uplink.
        w.fill(3, RATE);
        w.egress.run(w.at(22));
        let waits = 3 - drain(&mut w.rx[1]).len();
        assert!(waits == 1 || waits == 2, "{waits}");
        assert_eq!(w.looks(22, &other, None).unwrap()[1], 2_500 - 500 * waits);
    }

    /// Nor does a session that waits for room there keep anybody else waiting,
    /// however long it has. It is called when its interface has taken what waits.
    #[tokio::test]
    async fn who_waits_for_a_stuck_interface_is_in_nobodys_way() {
        let mut w = rig(2, RATE);
        w.add(2);
        w.fill(5, RATE);
        let [one, other, stuck] = [0, 1, 2].map(|port| w.peer(port));
        let next = Some(wants(1));
        w.puts(0, &stuck, some(7, 1));
        w.egress.run(w.at(20));
        assert_eq!(w.looks(20, &stuck, next).unwrap()[1], 0);
        w.done(20, &stuck, next);

        assert_eq!(w.looks(21, &one, next).unwrap()[1], 2_500);
        w.offer(21, one.port, &one.desk, some(30, 1));
        w.done(21, &one, None);
        assert_eq!(w.looks(21, &other, next).unwrap()[1], 0);
        w.done(21, &other, next);
        for ms in 22..60 {
            w.egress.run(w.at(ms));
        }
        assert!(woken(&other.desk) && !woken(&stuck.desk));

        // Two of the seven fit in there at a time.
        for ms in [60, 62, 64] {
            assert!(!woken(&stuck.desk));
            assert_eq!(drain(&mut w.rx[2]).len(), 2);
            w.egress.run(w.at(ms));
        }
        assert!(woken(&stuck.desk));
    }

    /// The same if what it takes first is none of a stream's, whether that goes
    /// at once or has to wait for its turn.
    #[tokio::test]
    async fn an_interface_is_no_longer_stuck_when_it_takes_anything() {
        for at_once in [true, false] {
            let mut w = rig(1, RATE);
            w.add(2);
            w.fill(5, RATE);
            let (stuck, other) = (w.peer(1), w.peer(0));
            w.puts(0, &stuck, some(4, 1));
            w.egress.run(w.at(20));
            assert_eq!(drain(&mut w.rx[1]).len(), 2);
            assert_eq!(w.looks(20, &other, None), Some([2_500; 4]));
            if !at_once {
                w.fill(5, RATE);
            }
            let large = OutgoingPacket {
                data: Arc::from(vec![0; 40_000]),
                ..Default::default()
            };
            let control = FrameHint {
                class: FrameClass::Control,
                dst: [0; 16],
                fingerprint: 0,
                passing: false,
            };
            w.egress
                .submit_at(w.at(20), &w.ports[1], Some(control), large)
                .unwrap();
            assert_eq!(drain(&mut w.rx[1]).len(), usize::from(at_once));
            w.egress.run(w.at(30));
            assert_eq!(drain(&mut w.rx[1]).len(), usize::from(!at_once));
            assert_eq!(w.looks(30, &other, None).unwrap()[1], 1_500);
        }
    }

    /// When the rate is gone all go on at once, also one that has just looked.
    #[tokio::test]
    async fn nobody_waits_without_a_rate() {
        let mut w = rig(3, RATE);
        w.fill(20, RATE);
        let [full, first, second] = [0, 1, 2].map(|port| w.peer(port));
        w.puts(1, &full, some(5, 1));
        for peer in [&first, &second] {
            w.looks(2, peer, Some(wants(1)));
        }
        w.done(2, &first, Some(wants(1)));
        assert!(!woken(&first.desk));
        w.egress.set_rate(None);
        assert!(woken(&first.desk));
        w.done(3, &second, Some(wants(1)));
        assert!(woken(&second.desk));
        assert_eq!(w.looks(3, &first, Some(wants(1))), None);
        assert_eq!(w.looks(3, &full, Some(wants(1))), Some([0; 4]));
        w.egress.run(w.at(3));
        assert_eq!(w.looks(3, &full, Some(wants(1))), None);
    }

    /// A session whose way changes to one that the rate does not hold for, or
    /// that has none just now, does not go on waiting where it was.
    #[tokio::test]
    async fn who_goes_another_way_waits_for_nothing() {
        let mut w = rig(2, RATE);
        w.fill(20, RATE);
        let [full, other] = [0, 1].map(|port| w.peer(port));
        w.puts(1, &full, some(5, 1));
        w.looks(2, &other, Some(wants(1)));
        w.done(2, &other, Some(wants(1)));
        assert_eq!(w.egress.at_the_gate(), (1, 0));
        let gone = w.peer(9);
        let gone = Peer {
            desk: Arc::clone(&other.desk),
            ..gone
        };
        assert_eq!(w.looks(3, &gone, Some(wants(1))), None);
        assert_eq!(w.egress.at_the_gate(), (0, 0));
    }

    /// What an interface had goes with it, and there is room for the others.
    #[tokio::test]
    async fn an_interface_that_goes_away_makes_room() {
        let mut w = rig(2, RATE);
        w.fill(20, RATE);
        let [other, gone] = [0, 1].map(|port| w.peer(port));
        w.puts(1, &gone, some(5, 1));
        w.looks(2, &other, Some(wants(1)));
        w.done(2, &other, Some(wants(1)));
        assert!(!woken(&other.desk));
        assert!(w.registry.remove(InterfaceId(gone.port)));
        assert!(woken(&other.desk));
    }

    /// A pump that comes late makes up for it. What nobody used is gone: it
    /// would stand at the line at once, before all that comes next.
    #[tokio::test]
    async fn only_who_waits_saves_up() {
        let mut w = rig(2, RATE);
        w.fill(20, RATE);
        let (one, other) = (w.peer(0), w.peer(1));
        w.puts(1, &one, some(30, 1));
        w.egress.run(w.at(20));
        let before = drain(&mut w.rx[0]).len();
        w.egress.run(w.at(28));
        assert_eq!(drain(&mut w.rx[0]).len(), 16, "after {before}");
        w.egress.run(w.at(48));
        w.egress.run(w.at(49));
        drain(&mut w.rx[0]);
        w.offer(100, 0, &one.desk, some(20, 1));
        assert!(drain(&mut w.rx[0]).len() <= 4);
        w.egress.run(w.at(110));
        drain(&mut w.rx[0]);
        assert_eq!(w.egress.depth().total_bytes(), 0);

        // One that waits for room waits as well, and what looks for it after an
        // idle time finds nothing saved up.
        w.looks(200, &one, Some(wants(1)));
        w.done(200, &other, Some(wants(1)));
        w.offer(200, 0, &one.desk, some(20, 1));
        assert!(drain(&mut w.rx[0]).len() <= 4);
        w.done(200, &one, None);
        w.egress.run(w.at(220));
        assert_eq!(w.egress.depth().total_bytes(), 0);
        // It was called, and comes late.
        assert!(woken(&other.desk));
        w.offer(228, 1, &other.desk, some(20, 1));
        assert!(drain(&mut w.rx[1]).len() > 8);
    }

    /// Who waits for an interface that takes nothing has nobody save up either.
    #[tokio::test]
    async fn nobody_saves_up_for_a_stuck_interface() {
        for waits in [false, true] {
            let mut w = rig(1, RATE);
            w.add(1);
            let (one, stuck) = (w.peer(0), w.peer(1));
            w.puts(0, &stuck, some(3, 1));
            w.egress.run(w.at(2));
            w.done(3, &stuck, waits.then(|| wants(1)));
            (4..100).for_each(|ms| _ = w.egress.run(w.at(ms)));
            w.offer(100, 0, &one.desk, some(60, 1));
            let went = drain(&mut w.rx[0]).len();
            assert_eq!(went, 4, "one waits there: {waits}");
        }
    }

    /// What leaves in a second of sessions that always have more, one of each of
    /// these priorities, where a timer wakes the pump every `tick` microseconds
    /// only. To seal what they bring takes them a while. In thousandths of `rate`.
    fn leaves<const N: usize>(rate: u64, tick: u64, priorities: [u8; N]) -> [u64; N] {
        let mut w = rig(N, rate);
        let t0 = w.t0;
        let at = |us| t0 + Duration::from_micros(us);
        let peers = [0; N].map(|_| w.desk());
        let mut comes = vec![true; N];
        let (mut now, mut left) = (0, [0; N]);
        while now < 1_000_000 {
            if !comes.contains(&true) {
                now = (now / tick + 1) * tick;
                let next = w.egress.run(at(now)).next;
                assert!(next.is_none_or(|next| next > at(now)), "it would spin");
            }
            let all = || (0..N).zip(&peers).zip(priorities);
            let looks = |((port, desk), priority): ((usize, &Arc<Desk>), u8)| {
                let (port, next) = (Some(&w.ports[port]), Some(wants(priority)));
                let told = &mut Told::default();
                let room = w.egress.look_at(at(now), port, desk, next, 64_000, told);
                room.unwrap().streams[usize::from(priority)]
            };
            let rooms: Vec<_> = all()
                .map(|peer| comes[peer.0 .0].then(|| looks(peer)))
                .collect();
            now += 100;
            for (((port, desk), priority), room) in all().zip(&rooms) {
                if let Some(room) = room {
                    let all = &mut some(room.div_ceil(500) as u8, priority).into();
                    let (port, next) = (&w.ports[port], Some(wants(priority)));
                    w.egress.offer_at(at(now), port, desk, all);
                    w.egress.done_at(at(now), Some(port), desk, next);
                }
            }
            comes = peers.iter().map(|desk| woken(desk)).collect();
            for (rx, left) in w.rx.iter_mut().zip(&mut left) {
                *left += drain(rx).len() as u64 * 500 * 8;
            }
        }
        left.map(|left| left * 1_000 / rate)
    }

    /// The uplink gets all that it takes, however late a timer wakes the pump. Most
    /// are late by a millisecond or two, and on Windows by up to 16. What was missed
    /// goes then, and the sessions bring it: each is called again within that
    /// wake-up, until the uplink has had its due.
    #[tokio::test]
    async fn a_late_timer_costs_nothing_of_the_rate() {
        let mut wrong = vec![];
        for rate in [1_000_000, 8_000_000, 40_000_000] {
            for tick in [1_000, 10_000, 15_625] {
                let [left] = leaves(rate, tick, [1]);
                if !(980..=1_020).contains(&left) {
                    wrong.push((rate, tick, left));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
        // One that slept for longer does not flood the line: 20 ms of each 100.
        let [left] = leaves(RATE, 100_000, [1]);
        assert!((190..=220).contains(&left), "{left}");
    }

    /// And what goes then goes by its priority. A file has something there when the
    /// pictures have sent theirs, and waits until they have brought the next.
    #[tokio::test]
    async fn a_late_timer_gives_a_file_nothing_of_the_pictures() {
        let mut wrong = vec![];
        for priorities in [[3, 1], [1, 3], [2, 0], [3, 2]] {
            for tick in [1_000, 10_000, 15_625] {
                let left = leaves(20_000_000, tick, priorities);
                let [file, other] = match priorities[0] < priorities[1] {
                    true => [left[1], left[0]],
                    false => left,
                };
                // The floor of this rig is a hundredth.
                if file > 30 || !(950..=1_020).contains(&(file + other)) {
                    wrong.push((priorities, tick, file, other));
                }
            }
        }
        assert!(wrong.is_empty(), "{wrong:?}");
    }

    /// What is less urgent waits for who was called, and for who seals what it
    /// brings: until that one is done, and for 5 ms at the most. What the floor
    /// gives it goes all the same.
    #[tokio::test]
    async fn a_file_waits_for_pictures_that_come_and_no_longer() {
        let begun = || {
            let mut w = rig(2, RATE);
            w.fill(5, RATE);
            let (file, call) = (w.peer(0), w.peer(1));
            w.puts(1, &file, some(4, 3));
            w.looks(1, &call, Some(wants(1)));
            w.offer(1, call.port, &call.desk, some(5, 1));
            w.done(1, &call, Some(wants(1)));
            assert!(!woken(&call.desk));
            (w, call)
        };
        let went = |w: &mut Rig| [0, 1].map(|port| drain(&mut w.rx[port]).len());

        // It comes, and has nothing more.
        let (mut w, call) = begun();
        assert_eq!(w.egress.run(w.at(20)).next, Some(w.at(25)));
        assert_eq!(went(&mut w), [0, 5]);
        assert!(woken(&call.desk));
        w.looks(23, &call, Some(wants(1)));
        assert_eq!(w.egress.run(w.at(24)).next, Some(w.at(28)));
        assert_eq!(went(&mut w), [0, 0]);
        w.done(24, &call, None);
        assert_eq!(went(&mut w), [4, 0]);

        // What it has next is no more urgent than the file.
        let (mut w, call) = begun();
        w.egress.run(w.at(20));
        w.looks(21, &call, Some(wants(3)));
        assert_eq!(went(&mut w), [0, 5]);
        w.egress.run(w.at(21));
        assert_eq!(went(&mut w), [4, 0]);

        // It does not come.
        let (mut w, _call) = begun();
        for (ms, all) in [(20, [0, 5]), (24, [0, 0]), (25, [4, 0])] {
            w.egress.run(w.at(ms));
            assert_eq!(went(&mut w), all, "after {ms} ms");
        }

        // A sixth of what goes is for files: one packet when these five have gone.
        let (mut w, _call) = begun();
        w.egress.set_floor(EgressFloor {
            share_percent: 17,
            min_bps: 0,
        });
        w.egress.run(w.at(20));
        assert_eq!(went(&mut w), [1, 5]);
        w.egress.run(w.at(21));
        assert_eq!(went(&mut w), [0, 0]);
    }

    /// Nor does a Resource go before them, whose parts nobody asks about room for. A
    /// message does.
    #[tokio::test]
    async fn a_resource_waits_for_pictures_that_come() {
        let mut w = rig(3, RATE);
        w.fill(5, RATE);
        let call = w.peer(1);
        w.puts(1, &call, some(5, 1));
        w.done(1, &call, Some(wants(1)));
        w.egress.run(w.at(20));
        assert!(woken(&call.desk));
        let submit = |class| {
            let hint = FrameHint {
                class,
                dst: [0; 16],
                fingerprint: 0,
                passing: false,
            };
            let pkt = OutgoingPacket {
                data: Arc::from(vec![0; 500]),
                ..Default::default()
            };
            let (at, port) = (w.at(20), &w.ports[2]);
            w.egress.submit_at(at, port, Some(hint), pkt).unwrap();
        };
        (0..8).for_each(|_| submit(FrameClass::Bulk));
        submit(FrameClass::Control);
        assert_eq!(drain(&mut w.rx[1]).len(), 5);
        assert_eq!(drain(&mut w.rx[2]).len(), 1);
        w.puts(21, &call, some(3, 1));
        assert_eq!(drain(&mut w.rx[1]).len(), 3);
        assert_eq!(drain(&mut w.rx[2]).len(), 8);
    }

    /// The uplink gets its due by the clock, and with the timer, of the machine this
    /// runs on.
    #[tokio::test]
    async fn the_timer_of_this_machine_costs_nothing_of_the_rate() {
        let mut w = rig(1, RATE);
        let called = Arc::<tokio::sync::Notify>::default();
        let (desk, next) = (Desk::new(Arc::clone(&called)), Some(wants(1)));
        let mut tries = vec![];
        // It may have had something else to do.
        while tries.len() < 3 && tries.iter().all(|share| *share < 0.9) {
            let (began, mut left) = (Instant::now(), 0);
            while began.elapsed() < Duration::from_millis(500) {
                let (port, told) = (Some(&w.ports[0]), &mut Told::default());
                let room = w.egress.look(port, &desk, next, 64_000, told);
                let packets = some(room.unwrap().streams[1].div_ceil(500) as u8, 1);
                let all = &mut packets.into();
                w.egress.offer(&w.ports[0], &desk, all);
                w.egress.done(port, &desk, next);
                called.notified().await;
                left += drain(&mut w.rx[0]).len() * 500 * 8;
            }
            tries.push(left as f64 / began.elapsed().as_secs_f64() / RATE as f64);
        }
        assert!(tries.iter().any(|share| *share >= 0.9), "{tries:?}");
    }

    #[derive(Debug, Clone)]
    enum Step {
        /// A session has so many more packets.
        Write {
            session: usize,
            packets: usize,
            priority: u8,
            aged: bool,
        },
        Rate(Option<u64>),
        /// An interface takes nothing any more, or again.
        Stuck(usize, bool),
        /// A session's task is dropped.
        Ends(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
        let write = (0usize..6, 1usize..60, 0u8..4, any::<bool>());
        prop_oneof![
            8 => write.prop_map(|(session, packets, priority, aged)| Step::Write {
                session, packets, priority, aged
            }),
            1 => proptest::option::of(4_000_000u64..50_000_000).prop_map(Step::Rate),
            1 => (0usize..3, any::<bool>()).prop_map(|(port, stuck)| Step::Stuck(port, stuck)),
            1 => (0usize..6).prop_map(Step::Ends),
        ]
    }

    /// What a session has.
    #[derive(Default)]
    struct Has {
        /// Its streams by priority: when each was opened if its age matters,
        /// and how many packets it has.
        streams: [VecDeque<(Option<Instant>, usize)>; 4],
        /// What its interface had no room for.
        leaving: VecDeque<StreamPacket>,
    }

    impl Has {
        fn first(&self) -> Option<Wants> {
            let priority = self
                .streams
                .iter()
                .position(|streams| !streams.is_empty())?;
            Some(Wants {
                priority: priority as u8,
                since: self.streams[priority][0].0,
            })
        }

        /// One turn of its task, as [`crate::bulk`] has it. Says whether that
        /// goes on at once.
        fn turn(&mut self, w: &Rig, ms: u64, peer: &Peer) -> bool {
            let room = w.looks(ms, peer, self.first());
            let mut left = room.unwrap_or([usize::MAX; 4]);
            let mut polled = 0;
            while let Some(next) = self.first().filter(|_| self.leaving.len() == polled) {
                let priority = usize::from(next.priority);
                if left[priority] == 0 || polled == 16 {
                    break;
                }
                let behind = left[priority..].iter_mut();
                behind.for_each(|left| *left = left.saturating_sub(500));
                self.leaving.push_back(StreamPacket {
                    since: next.since,
                    ..packet(0, 500, next.priority)
                });
                polled += 1;
                let streams = &mut self.streams[priority];
                streams[0].1 -= 1;
                if streams[0].1 == 0 {
                    streams.pop_front();
                }
            }
            let port = &w.ports[peer.port];
            let leaving = &mut self.leaving;
            w.egress.offer_at(w.at(ms), port, &peer.desk, leaving);
            if room.is_some() {
                let next = self.first();
                let wants = next.filter(|next| left[usize::from(next.priority)] == 0);
                w.done(ms, peer, wants);
            }
            polled == 16
        }

        fn packets(&self) -> usize {
            let streams = self.streams.iter().flatten();
            streams.map(|stream| stream.1).sum::<usize>() + self.leaving.len()
        }
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 64, failure_persistence: None, ..ProptestConfig::default()
        })]

        /// Sessions that do what a session's task does, and only when they are
        /// woken, get everything out. The queue stays short all the while, and
        /// knows what is in it.
        #[test]
        fn whoever_waits_is_called(
            steps in proptest::collection::vec((0u64..12, step()), 1..60)
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let _here = runtime.enter();
            let mut w = rig(0, RATE);
            (0..3).for_each(|_| w.add(64));
            let peers: Vec<_> = (0..6).map(|n| w.peer(n % 3)).collect();
            let mut has: Vec<_> = (0..6).map(|_| Has::default()).collect();
            let mut stuck = [false; 3];
            let (mut now, mut written, mut came) = (0, [0; 3], [0; 3]);
            // Every session that is woken has its turns, and what the
            // interfaces have is sent. Says how much of each that was so far.
            let mut settle = |w: &mut Rig, now, has: &mut [Has], stuck: &[bool; 3]| {
                loop {
                    for (port, rx) in w.rx.iter_mut().enumerate() {
                        came[port] += if stuck[port] { 0 } else { drain(rx).len() };
                    }
                    let mut busy = false;
                    for (peer, has) in peers.iter().zip(&mut *has) {
                        // Its interface has room again, or nothing to do with it.
                        let retries = !has.leaving.is_empty() && !stuck[peer.port];
                        let mut goes_on = woken(&peer.desk) || retries;
                        busy |= goes_on;
                        while goes_on {
                            goes_on = has.turn(w, now, peer);
                        }
                    }
                    if !busy {
                        break came;
                    }
                }
            };
            for (later, step) in steps {
                for _ in 0..later {
                    now += 1;
                    w.egress.run(w.at(now));
                    settle(&mut w, now, &mut has, &stuck);
                }
                match step {
                    Step::Write { session, packets, priority, aged } => {
                        let since = aged.then(|| w.at(now));
                        written[session % 3] += packets;
                        has[session].streams[usize::from(priority)].push_back((since, packets));
                        // As its task is woken by what is written.
                        peers[session].desk.call();
                    }
                    Step::Rate(rate) => w.egress.set_rate(rate),
                    Step::Stuck(port, now) => stuck[port] = now,
                    Step::Ends(session) => {
                        written[session % 3] -= std::mem::take(&mut has[session]).packets();
                        w.done(now, &peers[session], None);
                    }
                }
                settle(&mut w, now, &mut has, &stuck);
                for queue in &w.egress.state.lock_recover().ifaces {
                    let bytes: usize = queue.lanes.iter().map(LaneQueue::bytes).sum();
                    prop_assert_eq!(queue.streams.iter().sum::<usize>(), bytes);
                }
            }
            // Also while other interfaces take nothing.
            for stuck in [stuck, [false; 3]] {
                let all = |came: [usize; 3]| {
                    let mut ports = (0..3).filter(|port| !stuck[*port]);
                    ports.all(|port| came[port] == written[port])
                };
                let mut came = [0; 3];
                for _ in 0..20_000 {
                    now += 1;
                    w.egress.run(w.at(now));
                    came = settle(&mut w, now, &mut has, &stuck);
                    if all(came) {
                        break;
                    }
                }
                prop_assert!(all(came), "{came:?} of {written:?}, {stuck:?}");
            }
            prop_assert_eq!(w.egress.at_the_gate(), (0, 0));
        }
    }
}
