//! What bulk sessions have in the node's queue (+ciris).
//!
//! A session's packets keep their order, whatever is in them: the session
//! takes one that a later one overtook for lost. So each session has a queue
//! of its own here, and a packet that is urgent takes along those of its
//! session that wait before it. Among the sessions the most urgent packet
//! goes first, whoever has it.
//!
//! The session does not see that queue. It would take the wait in it for a
//! path that is full, and send less than its turn allows. So its [`Desk`]
//! tells how much more the queue takes, when each packet left, and for how
//! long others went before it.

use std::collections::VecDeque;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use tokio::sync::Notify;

use super::{EgressClass, TIERS};
use crate::sync_ext::MutexRecover;

/// How much of what the uplink takes one session may have waiting: enough for
/// a pump that a timer wakes, which is late by a millisecond or two, and
/// little enough for what comes next to overtake it. The rest waits with the
/// session, where its streams still go by their priority.
const AT_HOME: Duration = Duration::from_micros(2_500);

/// Who goes first: the lower tier, and in one tier what is older.
pub(super) type Rank = (usize, Instant);

/// The tier of a stream: beside the class that has its use, and the sound of
/// a call before all of them.
const fn tier(priority: u8) -> usize {
    match priority {
        0 => EgressClass::Audio.tier() + 1,
        1 => EgressClass::Video.tier(),
        2 => EgressClass::Bulk.tier(),
        _ => TIERS - 1,
    }
}

/// A sealed packet of a bulk session.
#[derive(Debug, Clone)]
pub(crate) struct StreamPacket {
    pub(crate) data: Arc<[u8]>,
    /// Its number, if the session waits to hear that it left.
    pub(crate) number: Option<u64>,
    /// The priority of the most important stream in it, 0 to 3.
    pub(crate) priority: u8,
    /// When that was opened, if of its like the oldest goes first.
    pub(crate) since: Option<Instant>,
}

/// A packet left, or was thrown away.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Left {
    pub(crate) number: u64,
    pub(crate) at: Instant,
    /// How long, while it was the first of its session, others were sent.
    pub(crate) yielded: Duration,
}

/// Where a session hears of its packets in the queue. Used with the
/// scheduler's state locked, so that a session that has seen the answer to a
/// packet finds here that it left.
pub(crate) struct Desk {
    /// Wakes the session's task.
    wake: Arc<Notify>,
    state: Mutex<AtDesk>,
}

#[derive(Default)]
struct AtDesk {
    /// Bytes that wait, and how many may.
    bytes: usize,
    most: usize,
    left: Vec<Left>,
}

impl Desk {
    pub(crate) fn new(wake: Arc<Notify>) -> Arc<Self> {
        Arc::new(Desk {
            wake,
            state: Mutex::default(),
        })
    }

    /// `packets` go, or are lost, without having waited in the queue.
    pub(crate) fn pass<'a>(&self, packets: impl IntoIterator<Item = &'a StreamPacket>) {
        let at = Instant::now();
        let left = packets.into_iter().filter_map(|packet| {
            Some(Left {
                number: packet.number?,
                at,
                yielded: Duration::ZERO,
            })
        });
        let mut state = self.state.lock_recover();
        let before = state.left.len();
        state.left.extend(left);
        if state.left.len() > before {
            // It thinks that they wait.
            self.wake.notify_one();
        }
    }

    /// Give what was told since the last time to `left`, and say how many
    /// bytes more may wait at `rate` bytes a second. `None`: there is no rate
    /// and nothing waits, so whatever comes goes on at once.
    pub(super) fn look(&self, rate: Option<f64>, left: &mut Vec<Left>) -> Option<usize> {
        let mut state = self.state.lock_recover();
        left.append(&mut state.left);
        if rate.is_none() && state.bytes == 0 {
            return None;
        }
        let most = rate.unwrap_or(0.0) * AT_HOME.as_secs_f64();
        // However slow, one packet may always wait.
        state.most = (most as usize).max(1);
        Some(state.most.saturating_sub(state.bytes))
    }

    fn enters(&self, len: usize) {
        self.state.lock_recover().bytes += len;
    }

    /// One of `len` bytes no longer waits. The session is woken when it can
    /// put in as much again as is still here, and when nothing is: then it has
    /// to wait for answers.
    fn leaves(&self, len: usize, left: Option<Left>) {
        let mut state = self.state.lock_recover();
        let before = state.bytes;
        state.bytes -= len;
        state.left.extend(left);
        let half = state.most / 2;
        if state.bytes == 0 || state.bytes <= half && before > half {
            self.wake.notify_one();
        }
    }
}

struct Waiting {
    data: Arc<[u8]>,
    number: Option<u64>,
    at: Instant,
    seq: u64,
    /// Its own, or that of a more urgent one behind it.
    rank: Rank,
}

/// The packets of one session that wait for one interface, and never none.
pub(super) struct LaneQueue {
    desk: Arc<Desk>,
    packets: VecDeque<Waiting>,
    /// What the node had sent when the first of them became the first.
    /// `u64::MAX`: that has no part in how long it waits, for its interface
    /// takes nothing.
    first_since: u64,
}

/// How many packets wait in each tier, over all interfaces.
pub(super) type Tiers = [u64; TIERS];

impl LaneQueue {
    /// `sent`: the bytes the node has sent so far.
    pub(super) fn new(desk: Arc<Desk>, sent: u64) -> Self {
        LaneQueue {
            desk,
            packets: VecDeque::new(),
            first_since: sent,
        }
    }

    pub(super) fn is_of(&self, desk: &Arc<Desk>) -> bool {
        Arc::ptr_eq(&self.desk, desk)
    }

    pub(super) fn is_empty(&self) -> bool {
        self.packets.is_empty()
    }

    pub(super) fn push(&mut self, packet: StreamPacket, at: Instant, seq: u64, tiers: &mut Tiers) {
        let rank = (tier(packet.priority), packet.since.unwrap_or(at));
        // The ranks never fall from the first to the last, so that this ends
        // at the first one that need not wait for more urgent ones.
        let before = self.packets.iter_mut().rev();
        for waiting in before.take_while(|waiting| waiting.rank > rank) {
            tiers[waiting.rank.0] -= 1;
            tiers[rank.0] += 1;
            waiting.rank = rank;
        }
        tiers[rank.0] += 1;
        self.desk.enters(packet.data.len());
        self.packets.push_back(Waiting {
            data: packet.data,
            number: packet.number,
            at,
            seq,
            rank,
        });
    }

    /// The first packet: where it stands, when it came, and its bytes.
    pub(super) fn head(&self) -> Option<(Rank, u64, &Arc<[u8]>)> {
        let head = self.packets.front()?;
        Some((head.rank, head.seq, &head.data))
    }

    pub(super) fn oldest(&self) -> Option<Instant> {
        self.packets.front().map(|head| head.at)
    }

    /// The first packet was sent at `now`, or thrown away. Before it the node
    /// had sent `sent` bytes in all, at `rate` bytes a second.
    pub(super) fn pop(&mut self, now: Instant, sent: u64, rate: Option<f64>, tiers: &mut Tiers) {
        let Some(head) = self.packets.pop_front() else {
            return;
        };
        tiers[head.rank.0] -= 1;
        let others = sent.saturating_sub(self.first_since) as f64;
        let yielded = rate.map_or(0.0, |rate| others / rate);
        let len = head.data.len();
        self.first_since = sent + len as u64;
        let left = head.number.map(|number| Left {
            number,
            at: now,
            yielded: Duration::from_secs_f64(yielded),
        });
        self.desk.leaves(len, left);
    }

    /// Its interface takes nothing at the moment.
    pub(super) fn block(&mut self) {
        self.first_since = u64::MAX;
    }
}

#[cfg(test)]
mod tests {
    use super::super::ports::tests::{drain, handle, packet};
    use super::super::{EgressFloor, EgressScheduler, MediaKind, Port};
    use super::*;
    use crate::interfaces::{InterfaceRegistry, OutgoingPacket};
    use leviculum_core::egress::{classify_frame, FrameClass, FrameHint};
    use leviculum_core::traits::InterfaceKind;
    use leviculum_core::transport::InterfaceId;
    use proptest::prelude::*;
    use tokio::sync::mpsc;

    /// Interfaces of one node whose uplink takes `rate` bits a second.
    struct Rig {
        egress: Arc<EgressScheduler>,
        registry: InterfaceRegistry,
        ports: Vec<Port>,
        rx: Vec<mpsc::Receiver<OutgoingPacket>>,
        t0: Instant,
    }

    fn rig(interfaces: usize, rate: u64) -> Rig {
        let egress = EgressScheduler::new();
        let mut registry = InterfaceRegistry::with_egress(Arc::clone(&egress));
        let mut rx = vec![];
        for id in 0..interfaces {
            let (h, received) = handle(id, InterfaceKind::Udp, 4096);
            registry.register(h);
            rx.push(received);
        }
        // What is guaranteed to the last classes has its own test.
        egress.set_floor(EgressFloor {
            share_percent: 1,
            min_bps: 0,
        });
        egress.set_rate(Some(rate));
        Rig {
            ports: (0..interfaces)
                .map(|id| egress.port(InterfaceId(id)).unwrap())
                .collect(),
            egress,
            registry,
            rx,
            t0: Instant::now(),
        }
    }

    impl Rig {
        fn at(&self, ms: u64) -> Instant {
            self.t0 + Duration::from_millis(ms)
        }

        fn offer(&self, ms: u64, port: usize, desk: &Arc<Desk>, packets: Vec<StreamPacket>) {
            let offered = &mut packets.into();
            let port = &self.ports[port];
            self.egress.offer_at(self.at(ms), port, desk, offered);
            assert!(offered.is_empty());
        }

        /// One packet that takes the uplink for `ms` more milliseconds.
        fn fill(&mut self, ms: u64, rate: u64) {
            let len = (rate / 8 * ms / 1000) as usize;
            let packet = OutgoingPacket {
                data: Arc::from(vec![0; len]),
                ..Default::default()
            };
            let control = FrameHint {
                class: FrameClass::Control,
                dst: [0; 16],
                fingerprint: 0,
                passing: false,
            };
            let tx = &self.ports[0].channel();
            self.egress
                .submit_at(self.t0, InterfaceId(0), tx, Some(control), packet)
                .unwrap();
            assert_eq!(drain(&mut self.rx[0]).len(), 1);
        }

        fn look(&self, port: usize, desk: &Desk) -> (Option<usize>, Vec<Left>) {
            let mut left = vec![];
            let room = self.egress.look(Some(&self.ports[port]), desk, &mut left);
            (room, left)
        }

        fn desk(&self) -> Arc<Desk> {
            Desk::new(Arc::default())
        }
    }

    fn since(at: Instant, packet: StreamPacket) -> StreamPacket {
        StreamPacket {
            since: Some(at),
            ..packet
        }
    }

    fn woken(desk: &Desk) -> bool {
        std::pin::pin!(desk.wake.notified()).enable()
    }

    /// 8 Mbit/s: 1,000 bytes a millisecond.
    const RATE: u64 = 8_000_000;

    /// The queue is one for all links. Streams stand beside the class that
    /// has their use, and of pictures the older one goes first.
    #[tokio::test]
    async fn the_most_urgent_goes_first_whoever_has_it() {
        let mut w = rig(1, RATE);
        w.fill(30, RATE);
        let desks: Vec<_> = (0..5).map(|_| w.desk()).collect();
        w.offer(1, 0, &desks[0], vec![packet(9, 50, 3)]);
        w.offer(2, 0, &desks[1], vec![packet(8, 50, 2)]);
        let picture = |mark, begun| since(w.at(begun), packet(mark, 50, 1));
        w.offer(5, 0, &desks[2], vec![picture(5, 4)]);
        w.offer(6, 0, &desks[3], vec![picture(4, 3)]);
        w.offer(7, 0, &desks[4], vec![packet(2, 50, 0)]);
        let submit = |ms, first: u8, context: u8, mark: u8| {
            let mut data = vec![mark; 50];
            (data[0], data[1], data[18]) = (first, 0, context);
            let hint = classify_frame(&data);
            if mark == 1 {
                w.egress.hint_media(hint.fingerprint, MediaKind::Audio);
            }
            let packet = OutgoingPacket {
                data: data.into(),
                ..Default::default()
            };
            let tx = &w.ports[0].channel();
            let at = w.t0 + Duration::from_millis(ms);
            let sent = w
                .egress
                .submit_at(at, InterfaceId(0), tx, Some(hint), packet);
            sent.unwrap();
        };
        submit(8, 0x0C, 0x01, 7); // a Resource's part
        submit(9, 1, 0, 6); // an announce
        submit(10, 0x0C, 0xF0, 3); // a datagram, video
        submit(11, 0x0C, 0xF0, 1); // a datagram, audio
        submit(12, 0x0C, 0x0E, 0); // a Channel message
        assert!(w.rx[0].try_recv().is_err());
        w.egress.run(w.at(60));
        let order: Vec<u8> = std::iter::from_fn(|| w.rx[0].try_recv().ok())
            .map(|p| p.data[40])
            .collect();
        // Video: the pictures were begun before the datagram came.
        assert_eq!(order, [0, 1, 2, 4, 5, 3, 6, 8, 7, 9]);
    }

    /// Nothing of a session overtakes anything of it. What is urgent takes
    /// along what waits before it.
    #[tokio::test]
    async fn a_session_keeps_its_order() {
        let mut w = rig(2, RATE);
        w.fill(30, RATE);
        let (one, other) = (w.desk(), w.desk());
        w.offer(1, 0, &other, vec![packet(10, 50, 2), packet(11, 50, 2)]);
        let mixed = [(1, 3), (2, 2), (3, 3), (4, 1), (5, 3), (6, 2), (7, 3)];
        let mixed = mixed.map(|(mark, priority)| packet(mark, 50, priority));
        w.offer(2, 0, &one, mixed.to_vec());
        w.offer(3, 0, &other, vec![packet(12, 50, 2)]);
        w.egress.run(w.at(60));
        assert_eq!(drain(&mut w.rx[0]), [1, 2, 3, 4, 10, 11, 5, 6, 12, 7]);
        assert_eq!(w.egress.depth().total_bytes(), 0);
    }

    /// The session hears when each packet left, and for how long others went
    /// before it.
    #[tokio::test]
    async fn a_session_hears_what_left() {
        let mut w = rig(2, RATE);
        w.fill(20, RATE);
        let (file, picture) = (w.desk(), w.desk());
        w.offer(1, 0, &file, vec![packet(1, 1000, 3), packet(2, 1000, 3)]);
        let packets = (3..6).map(|mark| packet(mark, 1000, 1)).collect();
        w.offer(2, 1, &picture, packets);
        for ms in 3..30 {
            w.egress.run(w.at(ms));
        }
        let (_, left) = w.look(1, &picture);
        let numbers: Vec<u64> = left.iter().map(|left| left.number).collect();
        assert_eq!(numbers, [3, 4, 5]);
        assert!(left.iter().all(|left| left.yielded.is_zero()));
        let first = left[0].at;
        let (_, left) = w.look(0, &file);
        let ms = |t: Duration| t.as_secs_f64() * 1e3;
        let told: Vec<_> = left
            .iter()
            .map(|left| (left.number, ms(left.at - first), ms(left.yielded)))
            .collect();
        assert_eq!(told, [(1, 3.0, 3.0), (2, 4.0, 0.0)]);
        assert!(w.look(0, &file).1.is_empty(), "once");
    }

    /// What goes elsewhere while a session's own interface takes nothing did
    /// not go before it: it waits for its own path.
    #[tokio::test]
    async fn nobody_goes_before_who_waits_for_its_interface() {
        let mut w = rig(1, RATE);
        let (h, rx) = handle(1, InterfaceKind::Udp, 1);
        w.registry.register(h);
        w.rx.push(rx);
        w.ports.push(w.egress.port(InterfaceId(1)).unwrap());
        w.fill(5, RATE);
        let (stuck, other) = (w.desk(), w.desk());
        w.offer(1, 1, &stuck, vec![packet(1, 100, 1), packet(2, 100, 1)]);
        for ms in 2..20 {
            w.offer(ms, 0, &other, vec![packet(3, 1_000, 2)]);
            w.egress.run(w.at(ms));
        }
        assert_eq!(drain(&mut w.rx[1]), [1], "a channel for one packet");
        w.egress.run(w.at(40));
        assert_eq!(drain(&mut w.rx[1]), [2]);
        let (_, left) = w.look(1, &stuck);
        assert_eq!(left.len(), 2);
        assert!(left[1].yielded.is_zero(), "{:?}", left[1]);
    }

    /// Room is for what leaves in a few milliseconds, and for one packet
    /// however slow that is. A session without room is woken when there is
    /// some again, and when nothing of it is left.
    #[tokio::test]
    async fn a_session_hears_how_much_room_there_is() {
        let mut w = rig(1, RATE);
        let desk = w.desk();
        assert_eq!(w.look(0, &desk).0, Some(2_500));
        w.fill(20, RATE);
        let ten = (0..4).map(|mark| packet(mark, 500, 3)).collect();
        w.offer(1, 0, &desk, ten);
        assert_eq!(w.look(0, &desk).0, Some(500));
        w.offer(1, 0, &desk, vec![packet(4, 500, 3), packet(5, 500, 3)]);
        assert_eq!(w.look(0, &desk).0, Some(0));
        assert!(!woken(&desk));
        let mut told = vec![];
        for ms in 2..30 {
            w.egress.run(w.at(ms));
            if woken(&desk) {
                told.push(w.look(0, &desk).0.unwrap());
            }
        }
        assert_eq!(told.len(), 2, "{told:?}");
        assert!(told[0] >= 1_250 && told[1] == 2_500, "{told:?}");

        w.egress.set_rate(Some(1_000));
        assert_eq!(w.look(0, &desk).0, Some(1));
        w.egress.set_rate(None);
        assert_eq!(w.look(0, &desk).0, None, "nothing waits");
    }

    /// A session that thinks its packets wait is woken when they did not: the
    /// rate may go away between its question and its packets.
    #[tokio::test]
    async fn a_session_is_woken_for_what_did_not_wait() {
        let w = rig(1, RATE);
        let desk = w.desk();
        assert!(w.look(0, &desk).0.is_some());
        w.egress.set_rate(None);
        w.offer(1, 0, &desk, vec![packet(1, 100, 2)]);
        assert!(woken(&desk));
        assert_eq!(w.look(0, &desk).1.len(), 1);
        let unasked = StreamPacket {
            number: None,
            ..packet(2, 100, 2)
        };
        w.offer(2, 0, &desk, vec![unasked]);
        assert!(!woken(&desk));
    }

    /// Files beside a call that takes everything still get what the last
    /// classes are guaranteed.
    #[tokio::test]
    async fn the_floor_holds_for_streams() {
        let mut w = rig(2, RATE);
        w.egress.set_floor(EgressFloor {
            share_percent: 10,
            min_bps: 0,
        });
        w.fill(5, RATE);
        let (file, picture) = (w.desk(), w.desk());
        for ms in 1..=1000 {
            for (port, desk, mark) in [(0, &file, 3), (1, &picture, 1)] {
                while w.look(port, desk).0 > Some(0) {
                    w.offer(ms, port, desk, vec![packet(mark, 500, mark)]);
                }
            }
            w.egress.run(w.at(ms));
        }
        let [file, picture] = [0, 1].map(|i| drain(&mut w.rx[i]).len());
        assert!((1_900..2_050).contains(&(file + picture)));
        assert!((190..210).contains(&file), "{file} of {}", file + picture);
    }

    /// What waited for an interface that went away has left as well, or the
    /// session would wait for it for good.
    #[tokio::test]
    async fn an_interface_that_goes_away_leaves_nobody_waiting() {
        for closed in [false, true] {
            let mut w = rig(2, RATE);
            w.fill(20, RATE);
            let desk = w.desk();
            let packets = (1..4).map(|mark| packet(mark, 100, 2)).collect();
            w.offer(1, 1, &desk, packets);
            if closed {
                w.rx.pop();
                w.egress.run(w.at(30));
            } else {
                assert!(w.registry.remove(InterfaceId(1)));
            }
            assert!(woken(&desk));
            let (room, left) = w.look(0, &desk);
            let numbers: Vec<u64> = left.iter().map(|left| left.number).collect();
            assert_eq!((room, &numbers[..]), (Some(2_500), &[1, 2, 3][..]));
            assert_eq!(w.egress.depth().total_bytes(), 0);
            let bulk = w.egress.stats().class(EgressClass::Bulk);
            assert_eq!(bulk.dropped_packets, 3);
        }
    }

    #[derive(Debug, Clone)]
    enum Step {
        Offer {
            port: usize,
            session: usize,
            len: usize,
            priority: u8,
            /// Milliseconds ago.
            since: Option<u64>,
        },
        Run,
        Rate(Option<u64>),
        Take(usize),
        Remove(usize),
    }

    fn step() -> impl Strategy<Value = Step> {
        let since = proptest::option::of(0u64..20);
        let offer = (0usize..3, 0usize..4, 1usize..2_000, 0u8..4, since);
        prop_oneof![
            8 => offer.prop_map(|(port, session, len, priority, since)| Step::Offer {
                port, session, len, priority, since
            }),
            4 => Just(Step::Run),
            1 => proptest::option::of(100_000u64..50_000_000).prop_map(Step::Rate),
            2 => (0usize..3).prop_map(Step::Take),
            1 => (0usize..3).prop_map(Step::Remove),
        ]
    }

    proptest! {
        /// Whatever happens, each packet leaves once or is lost with its
        /// interface, those of a session in their order, and the session
        /// hears of each once.
        #[test]
        fn every_packet_leaves_once_and_in_its_order(
            steps in proptest::collection::vec((0u64..5, step()), 1..200)
        ) {
            let runtime = tokio::runtime::Builder::new_current_thread().build().unwrap();
            let _here = runtime.enter();
            // Channels that fill up.
            let mut w = rig(0, RATE);
            for id in 0..3 {
                let (h, rx) = handle(id, InterfaceKind::Udp, 8);
                w.registry.register(h);
                w.rx.push(rx);
                w.ports.push(w.egress.port(InterfaceId(id)).unwrap());
            }
            let desks: Vec<_> = (0..4).map(|_| w.desk()).collect();
            let mut numbers = [0u64; 4];
            let mut offered = vec![vec![vec![]; 4]; 3];
            let mut arrived = vec![vec![vec![]; 4]; 3];
            let mut told = vec![vec![]; 4];
            let mut now = 0;
            let mut take = |w: &mut Rig, port: usize, most: usize| {
                for _ in 0..most {
                    let Ok(packet) = w.rx[port].try_recv() else { break };
                    let session = usize::from(packet.data[0]);
                    let number = u64::from_le_bytes(packet.data[1..9].try_into().unwrap());
                    arrived[port][session].push(number);
                }
            };
            for (later, step) in steps {
                now += later;
                match step {
                    Step::Offer { port, session, len, priority, since } => {
                        let number = numbers[session];
                        let mut data = vec![session as u8; len + 9];
                        data[1..9].copy_from_slice(&number.to_le_bytes());
                        let since = since.map(|ago| w.at(now.saturating_sub(ago)));
                        let packet = StreamPacket {
                            data: data.into(),
                            number: Some(number),
                            priority,
                            since,
                        };
                        let mut packets = VecDeque::from([packet]);
                        let (port_, desk) = (&w.ports[port], &desks[session]);
                        w.egress.offer_at(w.at(now), port_, desk, &mut packets);
                        // Not taken: as if it had never been written.
                        if packets.is_empty() {
                            numbers[session] += 1;
                            offered[port][session].push(number);
                        }
                    }
                    Step::Run => {
                        w.egress.run(w.at(now));
                    }
                    Step::Rate(rate) => w.egress.set_rate(rate),
                    Step::Take(port) => take(&mut w, port, 3),
                    Step::Remove(port) => w.egress.forget(InterfaceId(port)),
                }
                for (desk, told) in desks.iter().zip(&mut told) {
                    let mut left = vec![];
                    w.egress.look(w.ports.first(), desk, &mut left);
                    told.extend(left.iter().map(|left| left.number));
                }
            }
            for _ in 0..2_000 {
                now += 50;
                w.egress.run(w.at(now));
                (0..3).for_each(|port| take(&mut w, port, 8));
            }
            prop_assert_eq!(w.egress.depth().total_bytes(), 0);
            for (session, desk) in desks.iter().enumerate() {
                let mut left = vec![];
                w.egress.look(w.ports.first(), desk, &mut left);
                told[session].extend(left.iter().map(|left| left.number));
                // Over several interfaces their order is nobody's.
                told[session].sort();
                prop_assert_eq!(&told[session], &(0..numbers[session]).collect::<Vec<_>>());
                for port in 0..3 {
                    let mut sent = offered[port][session].iter();
                    for number in &arrived[port][session] {
                        prop_assert!(sent.any(|n| n == number), "out of order or twice");
                    }
                }
            }
            let lost: u64 = w.egress.stats().class(EgressClass::Bulk).dropped_packets;
            let came: usize = arrived.iter().flatten().map(Vec::len).sum();
            prop_assert_eq!(came as u64 + lost, numbers.iter().sum::<u64>());
        }
    }
}
