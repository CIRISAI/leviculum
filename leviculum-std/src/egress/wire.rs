//! The order in which packets leave the node (+ciris).
//!
//! The scheduler lets several packets go at a time, and to several interfaces.
//! Each of these sends what it has when its task has its turn, all of it in one
//! go. So what is for one peer leaves together, and who comes next nobody says.
//!
//! Whoever finds out what the uplink takes ([`leviculum_core::bulk::Uplink`])
//! goes by how much the node sent between two packets that came through it, and
//! that is what went out between them. So each interface has a line of what it
//! was given, and what leaves of that is told its place.
//!
//! A TCP connection keeps what it was given for as long as its window is full.
//! That is not in the uplink's queue, and neither is what waits for a connection
//! that stands still. It is held back, and counts when it leaves.

use std::collections::VecDeque;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use tokio::sync::mpsc::{self, error::TrySendError};

use super::Desk;
use crate::counter64::Counter64;
use crate::interfaces::OutgoingPacket;
use crate::sync_ext::{MutexRecover, TrackedGuard};

/// Who is to hear of a packet's place: the session, and the packet's number.
pub(super) type Asks<'a> = Option<(&'a Arc<Desk>, u64)>;

/// How many bytes of those that count went out, over all interfaces of a node,
/// and how many the node let go and an interface holds back.
pub(super) struct Wire {
    out: Counter64,
    held: Counter64,
}

impl Default for Wire {
    fn default() -> Self {
        Wire {
            out: Counter64::new(0),
            held: Counter64::new(0),
        }
    }
}

/// What an interface was given to send through the uplink and has not sent yet,
/// while somebody finds out what that takes.
#[derive(Default)]
pub(crate) struct Given {
    /// Of its node, once that knows the interface.
    wire: OnceLock<Arc<Wire>>,
    line: Mutex<Line>,
    /// The interface says itself when that leaves which it took.
    says: AtomicBool,
}

#[derive(Default)]
struct Line {
    /// In the interface's channel.
    packets: VecDeque<Packet>,
    /// The interface took these, and they have not left as far as it said.
    taken: VecDeque<Packet>,
    /// The interface is gone.
    ended: bool,
}

struct Packet {
    /// Where its bytes are. No other packet has them there while it waits.
    at: usize,
    len: usize,
    asks: Option<(Arc<Desk>, u64)>,
    /// It was there already when somebody last looked.
    old: bool,
    /// It is held back. When it leaves is not known well enough to tell anybody.
    held: bool,
}

impl Packet {
    fn is(&self, packet: &OutgoingPacket) -> bool {
        self.at == at(&packet.data)
    }

    fn hold(&mut self, wire: &Wire) {
        if !std::mem::replace(&mut self.held, true) {
            wire.held.fetch_add(self.len as u64, Ordering::Relaxed);
        }
    }
}

fn at(data: &Arc<[u8]>) -> usize {
    Arc::as_ptr(data) as *const u8 as usize
}

/// The line, open for what its interface is given.
pub(super) struct Giving<'a> {
    wire: &'a Wire,
    line: TrackedGuard<'a, Line>,
}

impl Giving<'_> {
    /// Put `packet` into the interface's channel `tx`.
    pub(super) fn send(
        &mut self,
        tx: &mpsc::Sender<OutgoingPacket>,
        packet: OutgoingPacket,
        asks: Asks<'_>,
    ) -> Result<(), TrySendError<OutgoingPacket>> {
        let (at, len) = (at(&packet.data), packet.data.len());
        // The interface waits for the line before it says that it has it.
        tx.try_send(packet)?;
        let mut packet = Packet {
            at,
            len,
            asks: asks.map(|(desk, number)| (Arc::clone(desk), number)),
            old: false,
            held: false,
        };
        match self.line.ended {
            true => packet.hold(self.wire),
            false => self.line.packets.push_back(packet),
        }
        Ok(())
    }

    /// The first `many` of those that the interface took have left.
    fn left(&mut self, many: usize) {
        let left = self.line.taken.range(..many);
        let bytes = left.clone().map(|packet| packet.len as u64).sum();
        let held = left.filter(|packet| packet.held);
        let held: u64 = held.map(|packet| packet.len as u64).sum();
        let mut before = self.wire.out.fetch_add(bytes, Ordering::Relaxed);
        let less = held.wrapping_neg();
        self.wire.held.fetch_add(less, Ordering::Relaxed);
        for packet in self.line.taken.drain(..many) {
            if let Some((desk, number)) = packet.asks.filter(|_| !packet.held) {
                desk.placed(number, before);
            }
            before += packet.len as u64;
        }
    }
}

impl Wire {
    /// The node has sent `sent` bytes in all, and none of them is under way to
    /// an interface.
    pub(super) fn begin(&self, sent: u64) {
        self.out.store(sent, Ordering::Relaxed);
        self.held.store(0, Ordering::Relaxed);
    }

    /// How much of what the node let go an interface holds back.
    pub(super) fn held(&self) -> u64 {
        self.held.load(Ordering::Relaxed)
    }
}

impl Given {
    /// It is an interface of a node that counts with `wire`.
    pub(super) fn belongs_to(&self, wire: &Arc<Wire>) {
        let _ = self.wire.set(Arc::clone(wire));
    }

    pub(super) fn open(&self) -> Option<Giving<'_>> {
        Some(Giving {
            wire: self.wire.get()?,
            line: self.line.lock_recover(),
        })
    }

    /// The interface has a new connection, and says itself what leaves through that
    /// ([`Self::has_sent`]): of one that does not, all leaves as soon as it is
    /// taken. What an earlier connection has not sent never leaves.
    pub(crate) fn connects(&self) {
        self.says.store(true, Ordering::Relaxed);
        if let Some(mut open) = self.open() {
            for mut packet in open.line.taken.drain(..) {
                packet.hold(open.wire);
            }
        }
    }

    /// The interface took these off its channel.
    pub(crate) fn takes(&self, packets: &[OutgoingPacket]) {
        let Some(mut open) = self.open() else {
            return;
        };
        let line = &mut *open.line;
        for packet in packets {
            // Some do not count, as those from before anybody asked.
            if line.packets.front().is_some_and(|given| given.is(packet)) {
                line.taken.extend(line.packets.pop_front());
            }
        }
        if !self.says.load(Ordering::Relaxed) {
            let all = open.line.taken.len();
            open.left(all);
        }
    }

    /// All that the interface took has left, but for as many bytes at its end as
    /// `unsent` says. Returns whether anything is held back.
    pub(crate) fn has_sent(&self, unsent: impl FnOnce() -> usize) -> bool {
        let Some(mut open) = self.open().filter(|open| !open.line.taken.is_empty()) else {
            return false;
        };
        let mut unsent = unsent();
        let mut many = open.line.taken.len();
        while many > 0 && unsent > 0 {
            many -= 1;
            let packet = &mut open.line.taken[many];
            unsent = unsent.saturating_sub(packet.len);
            packet.hold(open.wire);
        }
        open.left(many);
        !open.line.taken.is_empty()
    }

    /// Called every now and then. What was there the last time already waits for
    /// a connection that stands still.
    pub(super) fn look(&self) {
        if let Some(mut open) = self.open() {
            let Line { packets, taken, .. } = &mut *open.line;
            for packet in taken.iter_mut().chain(packets) {
                match packet.old {
                    true => packet.hold(open.wire),
                    false => packet.old = true,
                }
            }
        }
    }

    /// The node counts anew.
    pub(super) fn begin(&self) {
        if let Some(mut open) = self.open() {
            open.line.packets.clear();
            open.line.taken.clear();
        }
    }

    /// The interface is gone, and what it had never leaves.
    pub(super) fn end(&self) {
        if let Some(mut open) = self.open() {
            let line = &mut *open.line;
            for mut packet in line.taken.drain(..).chain(line.packets.drain(..)) {
                packet.hold(open.wire);
            }
            line.ended = true;
        }
    }
}

/// For the tests of an interface, which has no node there.
#[cfg(test)]
impl Given {
    /// It counts, and `packet` goes into its channel. `asks`: who hears of its place,
    /// by which number.
    pub(crate) fn is_given(
        &self,
        tx: &mpsc::Sender<OutgoingPacket>,
        packet: OutgoingPacket,
        asks: Option<(&Arc<Desk>, u64)>,
    ) {
        self.wire.get_or_init(Arc::default);
        let mut open = self.open().expect("it counts");
        open.send(tx, packet, asks).expect("room in the channel");
    }

    /// How many bytes have left, and how many are held back.
    pub(crate) fn counted(&self) -> (u64, u64) {
        let wire = self.wire.get().expect("it counts");
        (wire.out.load(Ordering::Relaxed), wire.held())
    }
}

#[cfg(test)]
mod tests {
    use super::super::lanes::tests::{rig, Rig};
    use super::super::ports::tests::packet;
    use super::super::Told;
    use super::*;
    use leviculum_core::bulk::Through;
    use leviculum_core::transport::InterfaceId;
    use std::time::Duration;

    const LEN: usize = 1_000;

    /// A node that finds out what its uplink takes, and has no limit yet.
    fn finding(interfaces: usize) -> Rig {
        let w = rig(interfaces, 8_000_000);
        w.egress.set_rate(None);
        w.egress.may_find_rate(true);
        w.sends_to([0, 1]);
        w
    }

    /// Nothing that a session learned of its packets.
    const NOTHING: Through = Through {
        left_us: 0,
        before: 0,
        there_us: 0,
        least_us: 0,
        full: true,
    };

    impl Rig {
        /// Two peers have got something, so the node looks for the rate.
        fn sends_to(&self, peers: [usize; 2]) {
            let mut st = self.egress.state.lock_recover();
            for peer in peers {
                self.egress.sends_to(&mut st, &self.ports[peer], self.t0);
            }
            assert!(st.finds.is_some());
        }

        /// The node lets packet `number` go to a peer.
        fn lets_go(&self, peer: usize, desk: &Arc<Desk>, number: u8) {
            self.offer(0, peer, desk, vec![packet(number, LEN, 1)]);
        }

        /// Say how many a peer's interface took, when it had its turn.
        fn takes(&mut self, peer: usize) -> usize {
            self.ports[peer].takes(&mut self.rx[peer])
        }

        /// How much went out in all, as far as that is counted.
        pub(in crate::egress) fn sent(&self) -> u64 {
            self.egress.wire.out.load(Ordering::Relaxed)
        }

        /// A session hears something at this time.
        fn hears(&self, ms: u64) {
            let port = &self.ports[1];
            let now = self.at(ms);
            self.egress.came_through_at(now, port, 1, self.t0, NOTHING);
        }
    }

    /// The places that a session heard of.
    fn places(desk: &Desk) -> Vec<(u64, u64)> {
        let mut told = Told::default();
        desk.take(&mut told);
        told.placed
    }

    /// What two peers get is let go in turns, and goes out peer by peer, that
    /// first which is taken first.
    #[test]
    fn who_takes_first_goes_first() {
        let mut w = finding(2);
        let desks = [w.desk(), w.desk()];
        for number in 0..4 {
            let peer = usize::from(number % 2);
            w.lets_go(peer, &desks[peer], number);
        }
        assert_eq!((w.takes(1), w.takes(0)), (2, 2));
        assert_eq!(places(&desks[1]), [(1, 0), (3, 1_000)]);
        assert_eq!(places(&desks[0]), [(0, 2_000), (2, 3_000)]);
    }

    /// Who asks anew starts with nothing: what an interface holds back of the time
    /// before neither counts a second time nor stays held back.
    #[test]
    fn who_asks_anew_starts_with_nothing() {
        let mut w = finding(2);
        let desk = w.desk();
        let given = Arc::clone(&w.ports[0].counters);
        given.given.connects();
        w.lets_go(0, &desk, 1);
        w.takes(0);
        assert!(given.given.has_sent(|| 1));
        assert_eq!((w.sent(), w.egress.wire.held()), (0, 1_000));
        w.egress.may_find_rate(false);
        w.egress.may_find_rate(true);
        w.sends_to([0, 1]);
        for _ in 0..2 {
            assert_eq!((w.sent(), w.egress.wire.held()), (1_000, 0));
            assert!(!given.given.has_sent(|| 0));
        }
        w.lets_go(0, &desk, 2);
        w.takes(0);
        assert!(!given.given.has_sent(|| 0));
        assert_eq!(places(&desk), [(2, 1_000)]);
    }

    /// An interface has a while to take what it is given, however often a session
    /// hears something. After that it stands still.
    #[tokio::test]
    async fn one_that_takes_a_moment_does_not_stand_still() {
        for (takes_at, place) in [(20, Some((1, 0))), (31, None)] {
            let mut w = finding(2);
            let desk = w.desk();
            for ms in 1..takes_at {
                w.hears(ms);
                if ms == 1 {
                    w.lets_go(0, &desk, 1);
                }
            }
            assert_eq!(w.takes(0), 1);
            assert_eq!(places(&desk), Vec::from_iter(place), "at {takes_at} ms");
        }
    }

    /// What was let go before anybody asked has no place, and neither has what is
    /// for somebody near. Those after it have the right ones.
    #[test]
    fn what_does_not_count_has_no_place() {
        let mut w = rig(3, 8_000_000);
        w.egress.set_rate(None);
        w.egress.may_find_rate(true);
        let (desk, near) = (w.desk(), w.desk());
        w.lets_go(0, &desk, 1);
        w.sends_to([0, 2]);
        w.ports[1].answers_in(Duration::from_micros(300));
        w.lets_go(0, &desk, 2);
        w.lets_go(1, &near, 3);
        w.lets_go(0, &desk, 4);
        assert_eq!((w.takes(1), w.takes(0)), (1, 3));
        assert_eq!(places(&desk), [(2, 1_000), (4, 2_000)]);
        assert_eq!(places(&near), []);
        // It asks anew, and something is under way.
        w.lets_go(0, &desk, 5);
        w.egress.looks_who_takes();
        w.egress.may_find_rate(false);
        w.lets_go(0, &desk, 6);
        w.egress.may_find_rate(true);
        w.egress.looks_who_takes();
        w.lets_go(0, &desk, 7);
        assert_eq!(w.takes(0), 3);
        assert_eq!(places(&desk), [(7, 5_000)]);
    }

    /// An interface that has only taken something of before has taken nothing of
    /// what it was given since.
    #[test]
    fn what_is_still_in_the_channel_has_no_place_yet() {
        let (wire, given) = (Arc::new(Wire::default()), Given::default());
        given.belongs_to(&wire);
        let (tx, mut rx) = mpsc::channel(2);
        let desk = Desk::new(Arc::default());
        let one = |byte: u8| super::super::ports::outgoing(Arc::from([byte; LEN]));
        tx.try_send(one(1)).unwrap();
        let mut line = given.open().unwrap();
        line.send(&tx, one(2), Some((&desk, 2))).unwrap();
        drop(line);
        for place in [None, Some((2, 0))] {
            given.takes(&[rx.try_recv().unwrap()]);
            assert_eq!(places(&desk), Vec::from_iter(place));
        }
    }

    /// What a connection does not take is no queue at the uplink. It counts when
    /// it leaves, and nobody hears of its place.
    #[test]
    fn a_connection_that_stands_still_is_left_out() {
        let mut w = finding(2);
        let (stands, goes) = (w.desk(), w.desk());
        w.lets_go(0, &stands, 1);
        w.egress.looks_who_takes();
        w.lets_go(0, &stands, 2);
        w.lets_go(1, &goes, 3);
        w.takes(1);
        w.egress.looks_who_takes();
        w.lets_go(1, &goes, 4);
        w.takes(1);
        assert_eq!(places(&goes), [(3, 0), (4, 1_000)]);
        w.egress.looks_who_takes();
        assert_eq!(w.egress.wire.held(), 2_000);
        // One that is taken in time is not.
        w.lets_go(0, &stands, 5);
        assert_eq!(w.takes(0), 3);
        assert_eq!(places(&stands), [(5, 4_000)]);
        assert_eq!(w.egress.wire.held(), 0);
        w.egress.looks_who_takes();
        w.lets_go(1, &goes, 6);
        w.takes(1);
        assert_eq!(places(&goes), [(6, 5_000)]);
        // It goes on, and what it is given from then on is new.
        w.lets_go(0, &stands, 7);
        w.egress.looks_who_takes();
        assert_eq!(w.takes(0), 1);
        w.lets_go(0, &stands, 8);
        w.egress.looks_who_takes();
        assert_eq!(w.takes(0), 1);
        assert_eq!(places(&stands), [(7, 6_000), (8, 7_000)]);
    }

    /// An interface that is gone takes along what it had, and what it is given
    /// after that by whoever still has hold of it.
    #[test]
    fn what_a_gone_interface_had_is_gone() {
        let mut w = finding(2);
        let (gone, stays) = (w.desk(), w.desk());
        w.lets_go(0, &gone, 1);
        w.egress.forget(InterfaceId(0));
        w.lets_go(0, &gone, 2);
        w.lets_go(1, &stays, 3);
        w.takes(1);
        assert_eq!(places(&stays), [(3, 0)]);
        assert_eq!((w.takes(0), places(&gone)), (2, vec![]));
        assert_eq!((w.sent(), w.egress.wire.held()), (1_000, 2_000));
    }

    /// What a connection was given and its window does not let through counts when
    /// it leaves, and what goes to others until then is before it.
    #[test]
    fn what_a_full_window_keeps_counts_when_it_leaves() {
        let mut w = finding(2);
        let (full, goes) = (w.desk(), w.desk());
        let given = Arc::clone(&w.ports[0].counters);
        given.given.connects();
        for number in 0..4 {
            w.lets_go(0, &full, number);
        }
        assert_eq!((w.takes(0), places(&full)), (4, vec![]));
        assert_eq!((w.sent(), w.egress.wire.held()), (0, 0));
        // It has sent the first, and a half of the second.
        assert!(given.given.has_sent(|| 2_500));
        assert_eq!(places(&full), [(0, 0)]);
        assert_eq!((w.sent(), w.egress.wire.held()), (1_000, 3_000));
        w.lets_go(1, &goes, 4);
        w.takes(1);
        assert_eq!(places(&goes), [(4, 1_000)]);
        assert!(given.given.has_sent(|| 2_000));
        assert_eq!((w.sent(), w.egress.wire.held()), (3_000, 2_000));
        assert!(!given.given.has_sent(|| 0));
        assert_eq!((w.sent(), w.egress.wire.held()), (5_000, 0));
        assert_eq!(places(&full), []);
        // It is open again.
        w.lets_go(0, &full, 5);
        w.takes(0);
        assert!(!given.given.has_sent(|| 0));
        assert_eq!(places(&full), [(5, 5_000)]);
        // Nobody asks the system if there is nothing to ask for.
        assert!(!given.given.has_sent(|| unreachable!()));
    }

    /// What a connection had not sent when it ended is lost with it.
    #[test]
    fn a_new_connection_has_nothing_of_the_last_one() {
        let mut w = finding(2);
        let desk = w.desk();
        let given = Arc::clone(&w.ports[0].counters);
        given.given.connects();
        w.lets_go(0, &desk, 1);
        w.takes(0);
        assert!(given.given.has_sent(|| 1));
        w.lets_go(0, &desk, 2);
        w.takes(0);
        w.lets_go(0, &desk, 3);
        given.given.connects();
        assert_eq!((w.sent(), w.egress.wire.held()), (0, 2_000));
        w.takes(0);
        assert!(!given.given.has_sent(|| 0));
        assert_eq!(places(&desk), [(3, 0)]);
    }
}
