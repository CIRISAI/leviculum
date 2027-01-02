//! Bulk sessions over a simulated path: what this module's tests run on.
//!
//! A path is a bottleneck each way. Packets wait for it, up to a limit, leave
//! at its rate and arrive a delay later; it may lose, repeat and hold up some
//! of them. A host takes packets in batches, spends time on each, has a
//! socket buffer that overflows and a timer as coarse as a real one's. Any
//! number of sessions can share one path.
//!
//! Every byte a reader gets is compared with what the writer put there.

use alloc::collections::{BTreeMap, BinaryHeap, VecDeque};
use alloc::sync::Arc;
use alloc::vec::Vec;
use core::cmp::Ordering;

use super::*;

/// The largest plaintext of a link on a path of 1500 bytes, about.
pub(super) const PACKET: usize = 1360;
const MS: u64 = 1_000_000;
const BATCH: usize = 64;

/// One direction of a path.
#[derive(Debug, Clone, Copy)]
pub(super) struct Way {
    /// Bytes a second through its narrowest place.
    pub(super) rate: f64,
    /// Bytes that can wait there.
    pub(super) buffer: f64,
    /// From there to the other end, microseconds.
    pub(super) delay_us: f64,
    /// The share of packets lost, repeated, and held up by up to `late_us`.
    pub(super) lost: f64,
    pub(super) twice: f64,
    pub(super) late: f64,
    pub(super) late_us: f64,
    /// What came in so many microseconds is handed over in one moment, as
    /// radios do. 0: each packet when it is there.
    pub(super) clump_us: f64,
    /// How long it takes at the most until a socket sends what it was given.
    /// Each host has its own, so that two packets may change places.
    pub(super) socket_us: f64,
    /// The peers take turns in the narrow place, as they do in a router with
    /// fair queueing. Otherwise all goes in the order in which it came.
    pub(super) turns: bool,
    /// And nobody may have a queue there for long, as in fq_codel.
    pub(super) codel: bool,
}

impl Way {
    pub(super) fn new(mbit: f64, delay_ms: f64, buffer_ms: f64) -> Self {
        let rate = mbit * 125_000.0;
        Way {
            rate,
            buffer: (rate * buffer_ms / 1e3).max(16.0 * PACKET as f64),
            delay_us: delay_ms * 1e3,
            lost: 0.0,
            twice: 0.0,
            late: 0.0,
            late_us: 0.0,
            clump_us: 0.0,
            socket_us: 0.0,
            turns: false,
            codel: false,
        }
    }
}

/// A segment of a TCP connection.
const SEGMENT: f64 = 1_400.0;

/// A TCP connection, one way of it, as the sender's kernel has it: bytes in
/// their order, and no more on their way than its window. That doubles in a
/// round trip while it is what holds things up, until a buffer was full, and
/// then grows by a segment in one or as CUBIC has it.
#[derive(Debug, Clone)]
struct Tcp {
    window: f64,
    doubles_to: f64,
    under_way: f64,
    /// What it was given and has not sent, and what is left of the first.
    waiting: VecDeque<Given>,
    rest: f64,
    /// When all is there that it has sent, and until when a full buffer is no
    /// news.
    there_at: f64,
    heeded_until: f64,
    cubic: Option<Cubic>,
}

#[derive(Debug, Clone, Default)]
struct Given {
    to: usize,
    packet: Vec<u8>,
    /// Its session is to hear of its place on the wire, by this number.
    number: Option<u64>,
    /// It did not leave at once.
    held: bool,
}

/// How the window of nearly every kernel's TCP grows today (RFC 9438 and
/// 9406). Times are nanoseconds.
#[derive(Debug, Clone, Default)]
struct Cubic {
    /// The window at which a buffer was full, and since when it grows again.
    lost_at: f64,
    since: Option<f64>,
    /// While it doubles: what is acknowledged of a round trip and how much that
    /// will be, in how many segments, and how long the quickest waited.
    acked: f64,
    round: f64,
    segments: u32,
    waited: f64,
}

impl Cubic {
    /// It need not wait for a loss if the first segments of a round trip all
    /// stood in a queue.
    fn fills(&mut self, bytes: f64, waited: f64, under_way: f64) -> bool {
        if self.acked >= self.round {
            (self.acked, self.segments, self.round) = (0.0, 0, under_way);
        }
        self.acked += bytes;
        self.segments += 1;
        if self.segments == 1 || self.segments <= 8 && waited < self.waited {
            self.waited = waited;
        }
        self.segments == 8 && self.waited > 4e6
    }

    /// The window that it grows to, when it was `from` after the last loss.
    fn grows_to(&mut self, from: f64, now: f64, waited: f64) -> f64 {
        let t = (now - *self.since.get_or_insert(now)) / 1e9;
        let (most, from) = (self.lost_at / SEGMENT, from / SEGMENT);
        let back = ((most - from) / 0.4).max(0.0).cbrt();
        let by_time = 0.4 * (t - back).powi(3) + most;
        let like_others = from + 0.53 * t / (0.03 + waited / 1e9);
        by_time.max(like_others) * SEGMENT
    }
}

impl Tcp {
    fn new(window: f64, cubic: bool) -> Self {
        Tcp {
            window,
            doubles_to: f64::INFINITY,
            under_way: 0.0,
            waiting: VecDeque::new(),
            rest: 0.0,
            there_at: 0.0,
            heeded_until: 0.0,
            cubic: cubic.then(Cubic::default),
        }
    }

    /// `waited`: how long these bytes stood in a queue.
    fn on_acked(&mut self, bytes: f64, waited: f64, now: f64) {
        let used = 2.0 * self.under_way >= self.window;
        self.under_way -= bytes;
        let doubles = self.window < self.doubles_to;
        if let Some(cubic) = self.cubic.as_mut().filter(|_| doubles) {
            if cubic.fills(bytes, waited, self.under_way) {
                (self.doubles_to, cubic.lost_at) = (self.window, self.window);
            }
        }
        if self.window < self.doubles_to {
            self.window += if used { bytes } else { 0.0 };
        } else if !self.waiting.is_empty() {
            let more = match &mut self.cubic {
                Some(cubic) => {
                    let to = cubic.grows_to(self.doubles_to, now, waited);
                    (to - self.window).max(SEGMENT / 100.0)
                }
                None => SEGMENT,
            };
            self.window += more * bytes / self.window;
        }
    }

    /// A buffer was full.
    fn on_lost(&mut self) {
        if let Some(cubic) = &mut self.cubic {
            (cubic.lost_at, cubic.since) = (self.window, None);
        }
        self.window = (self.window * 0.7).max(2.0 * SEGMENT);
        self.doubles_to = self.window;
    }
}

/// Something to send, and what became of it.
#[derive(Debug, Clone)]
pub(super) struct Job {
    pub(super) at_us: u64,
    pub(super) bytes: u64,
    pub(super) priority: u8,
    pub(super) id: Option<u64>,
    pub(super) written: u64,
    pub(super) delivered_us: Option<u64>,
    pub(super) stopped: Option<u64>,
    /// Given up by the writer itself.
    pub(super) reset: bool,
    /// Shares its turns with others of this group.
    pub(super) group: Option<u64>,
    /// Given up this long after `at_us`, and when that was.
    pub(super) within_us: Option<u64>,
    pub(super) late_us: Option<u64>,
}

/// What a reader got of one stream.
#[derive(Debug, Clone, Default)]
pub(super) struct Got {
    pub(super) bytes: u64,
    pub(super) ended_us: Option<u64>,
    pub(super) reset: Option<u64>,
    /// Given up by the reader itself.
    pub(super) stopped: bool,
}

pub(super) struct Host {
    pub(super) session: Session,
    pub(super) packet: usize,
    /// Time each packet costs, handled or sent.
    pub(super) cost_ns: u64,
    /// What the socket holds until the host looks.
    pub(super) socket: usize,
    pub(super) overflowed: u64,
    pub(super) jobs: Vec<Job>,
    pub(super) got: BTreeMap<u64, Got>,
    /// Streams the reader does not look at.
    pub(super) unread: Vec<u64>,
    /// Whether the host grants wider windows.
    pub(super) generous: bool,
    pub(super) read: u64,
    pub(super) most_held: usize,
    pub(super) polled: u64,
    /// Bytes of packets that ask for an answer.
    asked: u64,
    /// How far its clock is ahead, and how fast it runs.
    pub(super) ahead_us: u64,
    pub(super) clock_rate: f64,
    inbox: VecDeque<Vec<u8>>,
    inbox_bytes: usize,
    free_at: u64,
    wake_at: Option<u64>,
    /// Bytes of its own that wait for the node's uplink ([`World::ranked`]),
    /// how long that had sent when the first of them became the first, and
    /// what left since the host last looked: which packet, when, and for how long
    /// others had gone before it.
    at_home: usize,
    first_since: u64,
    left: Vec<(u64, u64, u64)>,
    /// Which of its packets went out since then, and what the node had put on the
    /// wire before it.
    placed: Vec<(u64, u64)>,
    /// It waits for room there, and since the node had sent so long.
    wants_since: Option<u64>,
    /// When its socket has sent all it was given.
    socket_at: u64,
    /// What waits for its pace alone, of which priority, and since when. And the
    /// longest that any of each did, microseconds.
    held: Option<(usize, u64)>,
    pub(super) held_us: [u64; 4],
}

enum What {
    /// A host puts a packet on the path.
    Enter {
        to: usize,
        packet: Vec<u8>,
        rank: u8,
        since: u64,
        number: u64,
    },
    /// A host has done what it could, and would send this if there were room in
    /// its node's own queue.
    Looked {
        host: usize,
        wants: Option<(u8, Option<u64>)>,
    },
    /// The narrow place of a node's own uplink has sent a packet.
    Free {
        way: usize,
    },
    /// Where the peers take turns the next is due.
    Next {
        way: usize,
    },
    /// A socket sends it.
    Sent {
        way: usize,
        to: usize,
        packet: Vec<u8>,
    },
    /// It arrives.
    Arrive {
        to: usize,
        packet: Vec<u8>,
    },
    Wake {
        host: usize,
    },
    /// The other end's kernel has so much more of a TCP connection.
    Acked {
        of: (usize, u64),
        bytes: f64,
        waited: f64,
    },
    /// The one of somebody else's with this number has.
    OtherAcked {
        n: usize,
        waited: f64,
    },
    Sample,
}

struct Entry {
    at: u64,
    order: u64,
    what: What,
}

impl PartialEq for Entry {
    fn eq(&self, other: &Self) -> bool {
        self.cmp(other) == Ordering::Equal
    }
}
impl Eq for Entry {}
impl PartialOrd for Entry {
    fn partial_cmp(&self, other: &Self) -> Option<Ordering> {
        Some(self.cmp(other))
    }
}
impl Ord for Entry {
    fn cmp(&self, other: &Self) -> Ordering {
        // The heap gives out its greatest: the earliest, in order.
        (other.at, other.order).cmp(&(self.at, self.order))
    }
}

pub(super) struct World {
    /// Nanoseconds.
    pub(super) now: u64,
    pub(super) ways: [Way; 2],
    free_at: [f64; 2],
    /// Everything goes through TCP connections: the window each begins with, and
    /// whether every peer has its own ([`World::over_tcp`]).
    tcp: Option<(f64, bool)>,
    /// By the way and the peer.
    tcps: BTreeMap<(usize, u64), Tcp>,
    /// How much the first node has put on the wire in all, and how much it let go
    /// that its connections hold back.
    wire: u64,
    held: u64,
    pub(super) dropped: [u64; 2],
    pub(super) entered: [u64; 2],
    /// Two for each session: the end that opened the link and the other.
    pub(super) hosts: Vec<Host>,
    /// Which node each of them is part of. A node knows what all its sessions
    /// have under way. Each its own, unless a test says otherwise.
    pub(super) node: Vec<usize>,
    company: BTreeMap<usize, Company>,
    /// How long a packet would have waited, sampled every millisecond.
    pub(super) queue_us: [Vec<f32>; 2],
    /// What the path carries beside each packet's plaintext.
    pub(super) headers: usize,
    /// The narrow place is the sender's own uplink, whose queue knows what
    /// matters: the session with the most important packet goes first, and
    /// what only acknowledges before all.
    pub(super) ranked: bool,
    /// How much of the way's rate the hosts there think their uplink has.
    pub(super) told: f64,
    /// The same for the first node, which has to find out what its uplink
    /// takes; until it knows, all goes on at once.
    pub(super) finds: Option<Uplink>,
    lines: [Line; 2],
    /// Who is at each host: who has two sessions with the first node is still
    /// one peer to it.
    pub(super) peer: Vec<u64>,
    /// What each peer's own line takes behind the narrow place, bytes a second,
    /// and when it is free.
    pub(super) own_line: BTreeMap<u64, (f64, f64)>,
    turns: [Turns; 2],
    /// TCP connections of somebody else's that share the way of the first node,
    /// and until when they have something to send.
    others: Vec<Tcp>,
    others_until: u64,
    /// TCP connections grow as CUBIC has it, unless a test says otherwise.
    pub(super) cubic: bool,
    pub(super) timer_ns: u64,
    events: BinaryHeap<Entry>,
    order: u64,
    dice: u64,
    pattern: Arc<Vec<u8>>,
}

/// How long a tick of a driver's clock is, nanoseconds.
const TICK: u64 = 1_000_000;

/// What waits for a node's own uplink ([`World::ranked`]).
#[derive(Default)]
struct Line {
    waiting: Vec<Waiting>,
    bytes: f64,
    busy: bool,
    /// How long it has sent, nanoseconds, and how much.
    sent: u64,
    bytes_sent: u64,
    /// Bytes that may go by now, when that was reckoned and when it is looked at
    /// again, and what of files may go first ([`World::leave_by_ticks`]).
    tokens: f64,
    reckoned: u64,
    tick: Option<u64>,
    credit: f64,
    /// The hosts that wait for room.
    waiters: Vec<Waiter>,
    /// What those may still put in that are looking at it at the moment, and
    /// whether that is of files.
    promised: BTreeMap<usize, (bool, usize)>,
}

/// When a packet came, in nanoseconds, and for which host it is: from [`OTHERS`] on,
/// of somebody else's TCP connection.
type Queued = (f64, usize, Vec<u8>);
type Packets = VecDeque<Queued>;
const OTHERS: usize = 1 << 24;

/// What keeps a queue short (RFC 8289): once packets have waited for longer than
/// [`TARGET`] for [`INTERVAL`], one is dropped now and then, and more and more often.
/// Times are nanoseconds.
#[derive(Debug, Default, Clone, Copy)]
struct Codel {
    /// From when on that is so, if it has begun.
    long_from: Option<f64>,
    drops: bool,
    next: f64,
    /// How many it has dropped since it does, and when it began last.
    count: u32,
    before: u32,
}

const TARGET: f64 = 5e6;
const INTERVAL: f64 = 100e6;

impl Codel {
    fn after(at: f64, count: u32) -> f64 {
        at + INTERVAL / f64::from(count).sqrt()
    }

    /// The first packet of a queue, and whether it may be dropped.
    fn first(&mut self, queue: &mut Packets, now: f64) -> (Option<Queued>, bool) {
        let first = queue.pop_front();
        let long = first
            .as_ref()
            .is_some_and(|(came, ..)| now - came >= TARGET);
        if !long || queue.is_empty() {
            self.long_from = None;
            return (first, false);
        }
        let from = *self.long_from.get_or_insert(now + INTERVAL);
        (first, now >= from)
    }

    /// The packet that goes next, and those that are dropped before it.
    fn takes(&mut self, queue: &mut Packets, now: f64) -> (Option<Queued>, Packets) {
        let mut dropped = Packets::new();
        let (mut packet, mut may_drop) = self.first(queue, now);
        if self.drops {
            self.drops = may_drop;
            while self.drops && now >= self.next {
                dropped.extend(packet);
                self.count += 1;
                (packet, may_drop) = self.first(queue, now);
                self.drops = may_drop;
                if may_drop {
                    self.next = Self::after(self.next, self.count);
                }
            }
        } else if may_drop {
            dropped.extend(packet);
            (packet, _) = self.first(queue, now);
            self.drops = true;
            let lately = self.count - self.before;
            let goes_on = lately > 1 && now - self.next < 16.0 * INTERVAL;
            self.count = if goes_on { lately } else { 1 };
            self.before = self.count;
            self.next = Self::after(now, self.count);
        }
        (packet, dropped)
    }
}

/// What waits in a narrow place in which the peers take turns
/// ([`Way::turns`]).
#[derive(Default)]
struct Turns {
    /// The peers in the order of their turns, what waits for each, and how many
    /// bytes of its turn are left.
    peers: VecDeque<(u64, Packets, f64)>,
    /// So many at the front have not had one yet.
    new: usize,
    bytes: f64,
    busy: bool,
    codel: BTreeMap<u64, Codel>,
}

/// What a peer may send in its turn.
const TURN: f64 = 1_514.0;

#[derive(Clone, Copy)]
struct Waiter {
    host: usize,
    /// How important what it has is, and since when it is there or, if that
    /// does not matter, since when it waits.
    rank: (u8, u64),
    /// It was told that there is some.
    called: bool,
}

struct Waiting {
    rank: u8,
    /// When its picture was begun, or when it came.
    since: u64,
    to: usize,
    packet: Vec<u8>,
    number: u64,
}

/// The rank of what only acknowledges; the streams' are higher by one, and those
/// from there on are files.
const QUIET: u8 = 0;
const FILES: u8 = 3;

impl Line {
    /// Which goes next of those that rank so low or lower. Those of one session
    /// keep their order: the first of them goes when the most important is due.
    fn next(&self, rank: u8) -> Option<usize> {
        let waiting = self.waiting.iter().filter(|w| w.rank >= rank);
        let due = waiting.min_by_key(|w| (w.rank, w.since, w.to))?;
        let first = |w: &Waiting| w.to == due.to && (due.rank == QUIET) == (w.rank == QUIET);
        self.waiting.iter().position(first)
    }
}

/// How much may wait for a node's uplink, of what goes before a packet: as much
/// as leaves in this many milliseconds, and nothing in any case.
const HOME_MS: f64 = 2.5;

/// How much one is thought to bring that was told there is room.
const CALLED_FOR: usize = 32_768;

/// Prime, so that no packet size lines up with it.
const PATTERN: usize = 65_521;

impl World {
    pub(super) fn new(ways: [Way; 2], pairs: usize, config: Config, seed: u64) -> Self {
        let mut world = World {
            now: 0,
            ways,
            free_at: [0.0; 2],
            tcp: None,
            tcps: BTreeMap::new(),
            wire: 0,
            held: 0,
            dropped: [0; 2],
            entered: [0; 2],
            hosts: Vec::new(),
            node: (0..2 * pairs).collect(),
            company: BTreeMap::new(),
            queue_us: Default::default(),
            headers: 0,
            ranked: false,
            told: 1.0,
            finds: None,
            lines: Default::default(),
            peer: (0..2 * pairs as u64).collect(),
            own_line: BTreeMap::new(),
            turns: Default::default(),
            others: Vec::new(),
            others_until: 0,
            cubic: true,
            timer_ns: MS,
            events: BinaryHeap::new(),
            order: 0,
            dice: seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1,
            pattern: Arc::new(
                (0..2 * PATTERN)
                    .map(|i| {
                        ((i % PATTERN) as u32)
                            .wrapping_mul(2_654_435_761)
                            .to_be_bytes()[0]
                    })
                    .collect(),
            ),
        };
        for i in 0..2 * pairs {
            let dice = world.random_u64();
            world.hosts.push(Host {
                session: Session::new(i % 2 == 0, config, PACKET, dice),
                packet: PACKET,
                cost_ns: 200,
                socket: 4 << 20,
                overflowed: 0,
                jobs: Vec::new(),
                got: BTreeMap::new(),
                unread: Vec::new(),
                generous: true,
                read: 0,
                most_held: 0,
                polled: 0,
                asked: 0,
                ahead_us: 0,
                clock_rate: 1.0,
                inbox: VecDeque::new(),
                inbox_bytes: 0,
                free_at: 0,
                wake_at: None,
                at_home: 0,
                first_since: 0,
                left: Vec::new(),
                placed: Vec::new(),
                wants_since: None,
                socket_at: 0,
                held: None,
                held_us: [0; 4],
            });
        }
        world.at(MS, What::Sample);
        world
    }

    fn random_u64(&mut self) -> u64 {
        // splitmix64
        self.dice = self.dice.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.dice;
        z = (z ^ (z >> 30)).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ (z >> 27)).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ (z >> 31)
    }

    /// No two sessions count from the same moment, which is how it is in a
    /// node: each begins to when its link gets one.
    pub(super) fn clocks_differ(&mut self) {
        for h in 0..self.hosts.len() {
            self.hosts[h].ahead_us = self.random_u64() % 1_000_000_000;
        }
    }

    pub(super) fn random(&mut self) -> f64 {
        (self.random_u64() >> 11) as f64 / (1u64 << 53) as f64
    }

    pub(super) fn now_us(&self) -> u64 {
        self.now / 1000
    }

    fn at(&mut self, at: u64, what: What) {
        self.order += 1;
        self.events.push(Entry {
            at,
            order: self.order,
            what,
        });
    }

    /// Have `host` send `bytes` on a stream of its own, from `at_us` on.
    pub(super) fn send(&mut self, host: usize, at_us: u64, bytes: u64, priority: u8) -> usize {
        self.hosts[host].jobs.push(Job {
            at_us,
            bytes,
            priority,
            id: None,
            written: 0,
            delivered_us: None,
            stopped: None,
            reset: false,
            group: None,
            within_us: None,
            late_us: None,
        });
        self.wake(host, (at_us * 1000).max(self.now));
        self.hosts[host].jobs.len() - 1
    }

    pub(super) fn wake(&mut self, host: usize, at: u64) {
        let at = at.max(self.hosts[host].free_at).max(self.now);
        if self.hosts[host].wake_at.is_none_or(|w| at < w) {
            self.hosts[host].wake_at = Some(at);
            self.at(at, What::Wake { host });
        }
    }

    /// Nothing passes the narrow place that way for so long, as when a radio
    /// looks for other networks; what comes waits there.
    pub(super) fn hold_up(&mut self, way: usize, for_us: u64) {
        let from = self.free_at[way].max(self.now as f64);
        self.free_at[way] = from + (for_us * 1_000) as f64;
    }

    pub(super) fn run_until_us(&mut self, until_us: u64) {
        self.run(until_us, |_| false);
    }

    /// Run until `done`, asked whenever a host did something, or until the
    /// time is up. Returns whether it was `done`.
    pub(super) fn run(&mut self, until_us: u64, mut done: impl FnMut(&World) -> bool) -> bool {
        if done(self) {
            return true;
        }
        let until = until_us * 1000;
        while self.events.peek().is_some_and(|e| e.at <= until) {
            let Some(event) = self.events.pop() else {
                break;
            };
            self.now = event.at;
            match event.what {
                What::Enter {
                    to,
                    packet,
                    rank,
                    since,
                    number,
                } => self.enter(to, packet, (rank, since), number),
                What::Looked { host, wants } => {
                    let way = host % 2;
                    let line = &mut self.lines[way];
                    line.promised.remove(&host);
                    let old = line.waiters.iter().position(|w| w.host == host);
                    let old = old.map(|at| line.waiters.remove(at));
                    let old = old.filter(|w| !w.called).map(|w| w.rank);
                    let rank = wants.map(|wants| Self::rank(wants, old, self.now));
                    line.waiters.extend(rank.map(|rank| Waiter {
                        host,
                        rank,
                        called: false,
                    }));
                    let sent = line.sent;
                    let host = &mut self.hosts[host];
                    let since = host.wants_since.unwrap_or(sent);
                    host.wants_since = wants.filter(|_| host.at_home == 0).map(|_| since);
                    self.call(way);
                }
                What::Free { way } => {
                    let line = &mut self.lines[way];
                    line.busy = false;
                    line.tick.take_if(|at| *at <= self.now);
                    self.leave(way);
                }
                What::Next { way } => {
                    self.turns[way].busy = false;
                    self.next_turn(way);
                }
                What::Sent { way, to, packet } => self.pass(way, to, packet, None),
                What::Arrive { to, packet } => {
                    let host = &mut self.hosts[to];
                    if host.inbox_bytes + packet.len() > host.socket {
                        host.overflowed += 1;
                        continue;
                    }
                    host.inbox_bytes += packet.len();
                    host.inbox.push_back(packet);
                    self.wake(to, self.now + 10_000);
                }
                What::Wake { host } => {
                    if self.hosts[host].wake_at == Some(event.at) {
                        self.hosts[host].wake_at = None;
                        self.serve(host);
                        if done(self) {
                            return true;
                        }
                    }
                }
                What::Acked { of, bytes, waited } => {
                    if let Some(tcp) = self.tcps.get_mut(&of) {
                        tcp.on_acked(bytes, waited, self.now as f64);
                    }
                    self.tcp_sends(of);
                }
                What::OtherAcked { n, waited } => {
                    self.others[n].on_acked(SEGMENT, waited, self.now as f64);
                    self.other_sends(n);
                }
                What::Sample => {
                    for way in 0..2 {
                        let line = self.lines[way].bytes + self.turns[way].bytes;
                        let line = line * 1e9 / self.ways[way].rate;
                        let wait = (self.free_at[way] - self.now as f64).max(0.0) + line;
                        let wait = wait / 1e3;
                        self.queue_us[way].push(wait as f32);
                    }
                    self.at(self.now + MS, What::Sample);
                }
            }
        }
        self.now = until;
        false
    }

    fn enter(&mut self, to: usize, packet: Vec<u8>, (rank, since): (u8, u64), number: u64) {
        let way = 1 - to % 2;
        self.entered[way] += 1;
        if self.is_ranked(way) {
            self.reckon(way);
            let line = &mut self.lines[way];
            if !line.waiting.iter().any(|w| w.to == to && w.rank != QUIET) {
                let host = &mut self.hosts[to ^ 1];
                host.first_since = host.wants_since.take().unwrap_or(line.sent);
            }
            line.bytes += (packet.len() + self.headers) as f64;
            line.waiting.push(Waiting {
                rank,
                since,
                to,
                packet,
                number,
            });
            self.leave(way);
            return;
        }
        self.pass(way, to, packet, None);
    }

    /// Whether what goes that way waits in the node, by its rank.
    fn is_ranked(&self, way: usize) -> bool {
        self.ranked || way == 0 && self.finds.is_some()
    }

    /// How fast a node's own queue empties that way. `None`: at once.
    fn uplink(&mut self, way: usize) -> Option<f64> {
        let now = self.now_us();
        match &mut self.finds {
            Some(uplink) if way == 0 => uplink.limit(now),
            _ => Some(self.ways[way].rate * self.told),
        }
    }

    /// How much more `host` may put in its node's own queue.
    fn room_at_home(&mut self, host: usize) -> Option<HomeRoom> {
        if !self.is_ranked(host % 2) {
            return None;
        }
        let Some(most) = self.most_at_home(host % 2) else {
            return (self.hosts[host].at_home > 0).then_some([0; 4]);
        };
        // What waits, as important as what comes behind it in its session.
        let mut before = [0; 4];
        let mut ranks = BTreeMap::new();
        let waiting = &self.lines[host % 2].waiting;
        for w in waiting.iter().rev().filter(|w| w.rank != QUIET) {
            if self.node[w.to ^ 1] == self.node[host] {
                let rank = ranks.entry(w.to).or_insert(w.rank);
                *rank = w.rank.min(*rank);
                before[usize::from(*rank) - 1] += w.packet.len();
            }
        }
        // Files have a share of the uplink whatever else there is, so that some
        // of them always waits.
        let mut promised = [0; 2];
        for (files, bytes) in self.lines[host % 2].promised.values() {
            promised[usize::from(*files)] += bytes;
        }
        before[1] += before[0] + promised[0];
        before[2] += promised[1];
        before[3] += before[2];
        Some(before.map(|before| most.saturating_sub(before)))
    }

    /// `None`: whatever comes goes at once.
    fn most_at_home(&mut self, way: usize) -> Option<usize> {
        let rate = self.uplink(way)?;
        Some(((rate * HOME_MS / 1e3) as usize).max(1))
    }

    /// Where a host is in line whose next stream is this. `old`: where it was.
    fn rank(next: (u8, Option<u64>), old: Option<(u8, u64)>, now: u64) -> (u8, u64) {
        match next {
            (priority, Some(since)) => (priority, since),
            (priority, None) => old
                .filter(|old| old.0 == priority)
                .unwrap_or((priority, now)),
        }
    }

    /// What `host`, whose next stream is this, may put in its node's own queue
    /// now: nothing if somebody waits who goes first.
    fn look(&mut self, host: usize, next: Option<(u8, Option<u64>)>) -> Option<HomeRoom> {
        let room = self.room_at_home(host)?;
        let (Some(next), Some(_)) = (next, self.most_at_home(host % 2)) else {
            return Some(room);
        };
        let line = &mut self.lines[host % 2];
        let old = line.waiters.iter().find(|w| w.host == host);
        let rank = Self::rank(next, old.map(|w| w.rank), self.now);
        let mut room = room;
        for w in line.waiters.iter().filter(|w| w.host != host) {
            // What this one has goes behind it, if not by its rank.
            for priority in next.0..4 {
                let first = priority > next.0 || (w.rank, w.host) < (rank, host);
                if first && w.rank.0 <= priority && w.rank.0 / 2 == priority / 2 {
                    room[usize::from(priority)] = 0;
                }
            }
        }
        let most = BATCH * self.hosts[host].packet;
        let promised = room[usize::from(next.0)].min(most);
        line.promised.insert(host, (next.0 >= 2, promised));
        Some(room)
    }

    /// Have those come that wait for room, in the order of what they have, as
    /// long as there is some for them.
    fn call(&mut self, way: usize) {
        let half = self.most_at_home(way).map(|most| most.div_ceil(2));
        let mut expected = [0; 2];
        self.lines[way].waiters.sort_by_key(|w| (w.rank, w.host));
        for n in 0..self.lines[way].waiters.len() {
            let Waiter { host, rank, called } = self.lines[way].waiters[n];
            let expected = &mut expected[usize::from(rank.0 / 2)];
            let room = self.room_at_home(host).zip(half);
            if room.is_some_and(|(room, half)| room[usize::from(rank.0)] < half + *expected) {
                // Nor for those behind it.
                *expected = usize::MAX / 2;
                continue;
            }
            if !called {
                self.lines[way].waiters[n].called = true;
                self.wake(host, self.now + 50_000);
            }
            if !self.lines[way].promised.contains_key(&host) {
                *expected += CALLED_FOR;
            }
        }
    }

    /// Send the next of those that wait for a node's own uplink, if that is
    /// free.
    fn leave(&mut self, way: usize) {
        if way == 0 && self.finds.is_some() {
            self.leave_by_ticks();
            return;
        }
        while !self.lines[way].busy {
            let Some(at) = self.lines[way].next(QUIET) else {
                return;
            };
            let rate = self.uplink(way);
            let (next, takes) = self.let_go(way, at, rate);
            self.go_out(way, next);
            if rate.is_some() {
                self.lines[way].busy = true;
                let free = match self.told < 1.0 {
                    true => self.now as f64 + takes,
                    false => self.free_at[way],
                };
                self.at(free as u64, What::Free { way });
            }
        }
    }

    /// The same at a node that finds out what its uplink takes, as its driver does
    /// it. It lets go what may by now, and looks again when somebody has more or its
    /// clock ticks. What goes at one moment leaves connection by connection, in
    /// whatever order those have their turns. A tenth is for files.
    fn leave_by_ticks(&mut self) {
        let mut go = Vec::new();
        loop {
            self.reckon(0);
            let rate = self.uplink(0);
            let line = &mut self.lines[0];
            if let Some(rate) = rate.filter(|_| line.tokens < 0.0 && !line.waiting.is_empty()) {
                let due = self.now as f64 - line.tokens * 1e9 / rate;
                let at = (due as u64 / TICK + 1) * TICK;
                if line.tick.is_none_or(|tick| at < tick) {
                    line.tick = Some(at);
                    self.at(at, What::Free { way: 0 });
                }
                break;
            }
            let size = |at: usize| (line.waiting[at].packet.len() + self.headers) as f64;
            let of_files = line.next(FILES).map(|at| (at, size(at)));
            let first = of_files.filter(|(_, size)| line.credit >= *size);
            let Some((at, size)) = first.or(line.next(QUIET).map(|at| (at, size(at)))) else {
                break;
            };
            match of_files {
                Some(file) if file.0 == at => line.credit = (line.credit - size).max(0.0),
                Some((_, file)) => {
                    line.credit = (line.credit + size / 9.0).min(file.max(1_500.0));
                }
                None => line.credit = line.credit.min(1_500.0),
            }
            line.tokens -= rate.map_or(0.0, |_| size);
            go.push(self.let_go(0, at, rate).0);
        }
        while !go.is_empty() {
            let to = go[(self.random() * go.len() as f64) as usize].to;
            let (now, rest): (Vec<_>, Vec<_>) = go.into_iter().partition(|w| w.to == to);
            for next in now {
                if self.tcp.is_none() {
                    let number = (next.rank != QUIET).then_some(next.number);
                    self.is_out(to, number, next.packet.len());
                }
                self.go_out(0, next);
            }
            for tcp in self.tcps.iter_mut().filter(|(of, _)| of.0 == 0) {
                for given in tcp.1.waiting.iter_mut().filter(|given| !given.held) {
                    given.held = true;
                    self.held += (given.packet.len() + self.headers) as u64;
                }
            }
            go = rest;
        }
    }

    /// A packet for `to` leaves the first node, and its session hears of its place.
    fn is_out(&mut self, to: usize, number: Option<u64>, len: usize) {
        let place = number.map(|number| (number, self.wire));
        self.hosts[to ^ 1].placed.extend(place);
        self.wire += (len + self.headers) as u64;
    }

    /// What may go by now. While nothing waits there is no more to come than in a
    /// millisecond.
    fn reckon(&mut self, way: usize) {
        if way != 0 || self.finds.is_none() {
            return;
        }
        let rate = self.uplink(way);
        let line = &mut self.lines[way];
        let passed = (self.now - line.reckoned) as f64 / 1e9;
        line.reckoned = self.now;
        if let Some(rate) = rate {
            let idle = line.waiting.is_empty() && line.waiters.is_empty();
            let most = rate * if idle { 1e-3 } else { 2.5e-3 };
            line.tokens = (line.tokens + rate * passed).min(most.max(1_500.0));
        }
    }

    /// The packet there goes. Says how long that takes.
    fn let_go(&mut self, way: usize, at: usize, rate: Option<f64>) -> (Waiting, f64) {
        let line = &mut self.lines[way];
        let next = line.waiting.remove(at);
        let size = (next.packet.len() + self.headers) as f64;
        line.bytes -= size;
        let before = line.sent;
        let takes = rate.map_or(0.0, |rate| size * 1e9 / rate);
        line.sent += takes as u64;
        line.bytes_sent += size as u64;
        let (sent, now) = (line.bytes_sent - size as u64 - self.held, self.now);
        if let Some(uplink) = self.finds.as_mut().filter(|_| way == 0) {
            let of_a_call = line.waiting.iter().any(|w| (1..FILES).contains(&w.rank))
                || line.waiters.iter().any(|w| w.rank.0 < 2);
            let waits = if of_a_call {
                Waits::Calls
            } else if line.waiting.is_empty() && line.waiters.is_empty() {
                Waits::Nothing
            } else {
                Waits::Files
            };
            uplink.on_sent(sent, size as usize, waits, now / 1000);
        }
        if next.rank != QUIET {
            let from = next.to ^ 1;
            let host = &mut self.hosts[from];
            let yielded = before - host.first_since;
            host.first_since = self.lines[way].sent;
            host.left.push((next.number, now, yielded));
            host.at_home -= next.packet.len();
            if host.at_home == 0 {
                // Now it waits for answers.
                self.wake(from, now + 50_000);
            }
            self.call(way);
        }
        (next, takes)
    }

    /// It leaves the node, now or when its socket comes to it.
    fn go_out(&mut self, way: usize, next: Waiting) {
        let number = (next.rank != QUIET).then_some(next.number);
        let Waiting { to, packet, .. } = next;
        if self.ways[way].socket_us > 0.0 {
            let after = self.random() * self.ways[way].socket_us * 1e3;
            let host = &mut self.hosts[to ^ 1];
            host.socket_at = host.socket_at.max(self.now + after as u64);
            let at = host.socket_at;
            self.at(at, What::Sent { way, to, packet });
        } else {
            self.pass(way, to, packet, number);
        }
    }

    /// Everything goes through a TCP connection that has a window of so many
    /// segments: ten if it is new. All peers are behind one, or each has its own
    /// (`each`). Sessions fill larger packets there, as over the driver's.
    pub(super) fn over_tcp(&mut self, segments: f64, each: bool) {
        self.tcp = Some((segments * SEGMENT, each));
        self.cut_packets(16_000);
    }

    /// Every session starts anew, with packets of so many bytes.
    pub(super) fn cut_packets(&mut self, packet: usize) {
        for n in 0..self.hosts.len() {
            let dice = self.random_u64();
            let session = Session::new(n % 2 == 0, Config::default(), packet, dice);
            (self.hosts[n].packet, self.hosts[n].session) = (packet, session);
        }
    }

    /// What the kernel of a TCP connection sends now, a segment at a time. One
    /// that finds no room in the path goes again a round trip later, and all
    /// behind it waits.
    fn tcp_sends(&mut self, of: (usize, u64)) {
        let way = of.0;
        let w = self.ways[way];
        let trip = (w.delay_us + self.ways[1 - way].delay_us) * 1e3;
        let Some(mut tcp) = self.tcps.remove(&of) else {
            return;
        };
        while let Some(given) = tcp.waiting.front() {
            if tcp.rest <= 0.0 {
                tcp.rest = (given.packet.len() + self.headers) as f64;
            }
            let size = tcp.rest.min(SEGMENT);
            if tcp.under_way + size > tcp.window.max(SEGMENT) {
                break;
            }
            let now = self.now as f64;
            let start = self.free_at[way].max(now);
            let mut at = start + size * 1e9 / w.rate + w.delay_us * 1e3;
            if (start - now) * w.rate / 1e9 + size > w.buffer || self.random() < w.lost {
                self.dropped[way] += 1;
                at += trip;
                if now >= tcp.heeded_until {
                    // Once for all that is on its way with it.
                    tcp.heeded_until = tcp.there_at.max(at) + trip;
                    tcp.on_lost();
                }
            } else {
                self.free_at[way] = start + size * 1e9 / w.rate;
            }
            tcp.there_at = tcp.there_at.max(at);
            tcp.under_way += size;
            tcp.rest -= size;
            let back = tcp.there_at + self.ways[1 - way].delay_us * 1e3;
            let (bytes, waited) = (size, start - now);
            self.at(back as u64, What::Acked { of, bytes, waited });
            if tcp.rest <= 0.0 {
                if let Some(given) = tcp.waiting.pop_front() {
                    let Given { to, packet, .. } = given;
                    if way == 0 {
                        let held = (packet.len() + self.headers) as u64;
                        self.held -= if given.held { held } else { 0 };
                        let number = given.number.filter(|_| !given.held);
                        self.is_out(to, number, packet.len());
                    }
                    self.at(tcp.there_at as u64, What::Arrive { to, packet });
                }
            }
        }
        self.tcps.insert(of, tcp);
    }

    /// Somebody else sends on so many TCP connections from now on, and has
    /// enough until then.
    pub(super) fn others_until_us(&mut self, many: usize, until_us: u64) {
        self.others_until = until_us * 1000;
        for _ in 0..many {
            let mut tcp = Tcp::new(10.0 * SEGMENT, self.cubic);
            tcp.waiting.push_back(Given::default());
            self.others.push(tcp);
            self.other_sends(self.others.len() - 1);
        }
    }

    fn other_sends(&mut self, n: usize) {
        let w = self.ways[0];
        let trip = (w.delay_us + self.ways[1].delay_us) * 1e3;
        if self.now >= self.others_until {
            return;
        }
        if w.turns {
            while self.others[n].under_way + SEGMENT <= self.others[n].window.max(SEGMENT) {
                self.others[n].under_way += SEGMENT;
                let segment = alloc::vec![0; SEGMENT as usize - self.headers];
                self.waits_for_turn(0, u64::MAX - n as u64, OTHERS + n, segment);
            }
            self.next_turn(0);
            return;
        }
        let mut tcp = self.others[n].clone();
        while tcp.under_way + SEGMENT <= tcp.window.max(SEGMENT) {
            let now = self.now as f64;
            let start = self.free_at[0].max(now);
            let mut at = start + SEGMENT * 1e9 / w.rate + w.delay_us * 1e3;
            if (start - now) * w.rate / 1e9 + SEGMENT > w.buffer {
                at += trip;
                if now >= tcp.heeded_until {
                    tcp.heeded_until = tcp.there_at.max(at) + trip;
                    tcp.on_lost();
                }
            } else {
                self.free_at[0] = start + SEGMENT * 1e9 / w.rate;
            }
            tcp.there_at = tcp.there_at.max(at);
            tcp.under_way += SEGMENT;
            let back = tcp.there_at + self.ways[1].delay_us * 1e3;
            let waited = start - now;
            self.at(back as u64, What::OtherAcked { n, waited });
        }
        self.others[n] = tcp;
    }

    /// Through the narrow place, behind what is there.
    fn pass(&mut self, way: usize, to: usize, packet: Vec<u8>, number: Option<u64>) {
        if let Some((window, each)) = self.tcp {
            let of = (way, if each { self.peer[to] } else { 0 });
            let cubic = self.cubic;
            let tcp = self.tcps.entry(of);
            let tcp = tcp.or_insert_with(|| Tcp::new(window, cubic));
            tcp.waiting.push_back(Given {
                to,
                packet,
                number,
                held: false,
            });
            self.tcp_sends(of);
            return;
        }
        let w = self.ways[way];
        let now = self.now as f64;
        let start = self.free_at[way].max(now);
        let size = (packet.len() + self.headers) as f64;
        let waits = (start - now) * w.rate / 1e9 + self.turns[way].bytes;
        if w.turns {
            self.waits_for_turn(way, self.peer[to], to, packet);
            self.next_turn(way);
            return;
        }
        if waits + size > w.buffer {
            self.dropped[way] += 1;
            return;
        }
        self.free_at[way] = start + size * 1e9 / w.rate;
        self.goes_on(way, to, packet);
    }

    /// It goes behind what its peer has there. If there is no room, one of whoever
    /// has the most goes instead, or this one where that does not matter.
    fn waits_for_turn(&mut self, way: usize, peer: u64, to: usize, packet: Vec<u8>) {
        let w = self.ways[way];
        let size = (packet.len() + self.headers) as f64;
        let now = self.now as f64;
        while self.turns[way].bytes + size > w.buffer {
            let peers = self.turns[way].peers.iter_mut().filter(|_| w.codel);
            let most = peers.max_by_key(|(_, waiting, _)| waiting.len());
            let first = most.and_then(|(_, waiting, _)| waiting.pop_front());
            let Some((came, whose, lost)) = first else {
                self.is_dropped(way, now, to);
                return;
            };
            self.turns[way].bytes -= (lost.len() + self.headers) as f64;
            self.is_dropped(way, came, whose);
        }
        let turns = &mut self.turns[way];
        turns.bytes += size;
        match turns.peers.iter_mut().find(|(who, ..)| *who == peer) {
            Some((_, waiting, _)) => waiting.push_back((now, to, packet)),
            None => {
                let waiting = VecDeque::from([(now, to, packet)]);
                turns.peers.insert(turns.new, (peer, waiting, TURN));
                turns.new += 1;
            }
        }
    }

    fn is_dropped(&mut self, way: usize, came: f64, to: usize) {
        match to.checked_sub(OTHERS) {
            Some(n) => self.other_left(n, came, true),
            None => self.dropped[way] += 1,
        }
    }

    /// Where the peers take turns the narrow place sends the next packet, if it
    /// is free.
    fn next_turn(&mut self, way: usize) {
        let now = self.now as f64;
        while !self.turns[way].busy {
            let codel = self.ways[way].codel;
            let headers = self.headers;
            let turns = &mut self.turns[way];
            let Some((peer, mut waiting, left)) = turns.peers.pop_front() else {
                return;
            };
            let is_new = turns.new > 0;
            turns.new -= usize::from(is_new);
            let first = waiting
                .front()
                .map(|(.., packet)| (packet.len() + headers) as f64);
            if let Some(size) = first {
                if left < size {
                    // That is for its next turn.
                    turns.peers.push_back((peer, waiting, left + TURN));
                    continue;
                }
            }
            let (packet, dropped) = if codel {
                turns
                    .codel
                    .entry(peer)
                    .or_default()
                    .takes(&mut waiting, now)
            } else {
                (waiting.pop_front(), Packets::new())
            };
            for (.., packet) in &dropped {
                turns.bytes -= (packet.len() + headers) as f64;
            }
            if let Some((came, to, packet)) = packet {
                let size = (packet.len() + headers) as f64;
                // It has a place in line until it is due again and has nothing.
                turns.peers.push_front((peer, waiting, left - size));
                turns.new += usize::from(is_new);
                turns.bytes -= size;
                turns.busy = true;
                self.free_at[way] = now + size * 1e9 / self.ways[way].rate;
                self.at(self.free_at[way] as u64, What::Next { way });
                match to.checked_sub(OTHERS) {
                    Some(n) => self.other_left(n, came, false),
                    None => self.goes_on(way, to, packet),
                }
            }
            for (came, to, _) in dropped {
                self.is_dropped(way, came, to);
            }
        }
    }

    /// A segment of somebody else's connection has left the narrow place, where it
    /// came at `came`, or was lost there and is sent once more.
    fn other_left(&mut self, n: usize, came: f64, lost: bool) {
        let trip = (self.ways[0].delay_us + self.ways[1].delay_us) * 1e3;
        let now = self.now as f64;
        let leaves = self.free_at[0].max(now);
        let mut at = leaves + self.ways[0].delay_us * 1e3;
        let tcp = &mut self.others[n];
        if lost {
            at += trip;
            if now >= tcp.heeded_until {
                tcp.heeded_until = tcp.there_at.max(at) + trip;
                tcp.on_lost();
            }
        }
        tcp.there_at = tcp.there_at.max(at);
        let back = tcp.there_at + self.ways[1].delay_us * 1e3;
        let waited = (now - came).max(0.0);
        self.at(back as u64, What::OtherAcked { n, waited });
    }

    /// Behind the narrow place, which it has left when that is free, and to the
    /// other end.
    fn goes_on(&mut self, way: usize, to: usize, packet: Vec<u8>) {
        let w = self.ways[way];
        let size = (packet.len() + self.headers) as f64;
        let copies =
            usize::from(self.random() >= w.lost) * (1 + usize::from(self.random() < w.twice));
        let mut through = self.free_at[way];
        let own = self.own_line.get_mut(&self.peer[to]).filter(|_| way == 0);
        if let Some((rate, free)) = own {
            *free = free.max(through) + size * 1e9 / *rate;
            through = *free;
        }
        for _ in 0..copies {
            let mut at = through + w.delay_us * 1e3;
            if w.late > 0.0 && self.random() < w.late {
                at += self.random() * w.late_us * 1e3;
            }
            if w.clump_us > 0.0 {
                let clump = w.clump_us * 1e3;
                at = (at / clump).ceil() * clump;
            }
            self.at(
                at as u64,
                What::Arrive {
                    to,
                    packet: packet.clone(),
                },
            );
        }
    }

    fn serve(&mut self, h: usize) {
        let mut t = self.now;
        let ranked = self.is_ranked(h % 2);
        // What the application has begun by now.
        self.hosts[h].app(&self.pattern, t / 1000);
        let next = self.hosts[h].next_stream();
        let room = self.look(h, next);
        let most = room.and(self.most_at_home(h % 2));
        let host = &mut self.hosts[h];
        for (number, at, yielded) in core::mem::take(&mut host.left) {
            let at = host.clock(at);
            host.session.left(number, at, yielded / 1000);
        }
        for (number, before) in core::mem::take(&mut host.placed) {
            host.session.placed(number, before);
        }
        host.session.set_room_at_home(room);
        host.session.set_most_at_home(most);
        for _ in 0..BATCH {
            let Some(packet) = host.inbox.pop_front() else {
                break;
            };
            host.inbox_bytes -= packet.len();
            t += host.cost_ns;
            host.session.handle(packet, host.clock(t));
            let uplink = self.finds.as_mut().filter(|_| h.is_multiple_of(2));
            if let (Some(mut packet), Some(uplink)) = (host.session.through(), uplink) {
                packet.left_us = host.when(packet.left_us) / 1000;
                uplink.on_through(self.peer[h ^ 1], h as u64, packet, t / 1000);
            }
        }
        for _ in 0..4 {
            let clock = host.clock(t);
            if host.session.next_timeout().is_some_and(|at| at <= clock) {
                host.session.on_timeout(clock);
            }
        }
        host.app(&self.pattern, t / 1000);
        let company = self.company.entry(self.node[h]).or_default();
        let clock = host.clock(t);
        let own = host.session.traffic(clock);
        host.session
            .set_company(company.meet(h as u64, own, clock, t / 1000));
        host.most_held = host.most_held.max(host.session.held());
        let mut buf = [0u8; 20_000];
        let mut sent = 0;
        let mut out = Vec::new();
        while sent < BATCH {
            let size = host.packet;
            let clock = host.clock(t);
            let due = host.session.is_due(clock);
            let packet = host.session.poll(clock, &mut buf[..size]);
            assert!(due || packet.is_none(), "a host may ask before it polls");
            let Some(Packet {
                len,
                quiet,
                priority,
                since_us,
                number,
            }) = packet
            else {
                break;
            };
            let rank = if quiet { QUIET } else { priority + 1 };
            assert!(len <= size);
            t += host.cost_ns;
            let since = since_us.map_or(t, |at| host.when(at));
            out.push((t, buf[..len].to_vec(), rank, since, number));
            sent += 1;
            if !quiet {
                host.asked += len as u64;
                host.at_home += if ranked { len } else { 0 };
            }
        }
        if host.session.failure().is_none() {
            assert_eq!(host.session.accounted(), host.asked);
        }
        host.polled += 1;
        host.free_at = t;
        if let Some((priority, since)) = host.held {
            let longest = &mut host.held_us[priority];
            *longest = (*longest).max((t - since) / 1_000);
        }
        let held = host.session.held_by_pace(host.clock(t));
        host.held = held.map(|priority| match host.held {
            Some((before, since)) if before == priority && sent == 0 => (priority, since),
            _ => (priority, t),
        });
        let busy = sent == BATCH || !host.inbox.is_empty();
        let next = host.session.next_timeout().map(|at| host.when(at));
        let job = host
            .jobs
            .iter()
            .filter(|j| j.id.is_none() && j.at_us * 1000 > t)
            .map(|j| j.at_us * 1000)
            .min();
        let wants = host.session.waits_for_room(host.clock(t));
        let wants = wants.map(|(priority, since)| (priority, since.map(|at| host.when(at))));
        for (at, packet, rank, since, number) in out {
            let to = h ^ 1;
            self.at(
                at,
                What::Enter {
                    to,
                    packet,
                    rank,
                    since,
                    number,
                },
            );
        }
        if ranked {
            self.at(t, What::Looked { host: h, wants });
        }
        if busy {
            self.wake(h, t);
        } else if let Some(at) = next {
            let grain = self.timer_ns;
            self.wake(h, at.max(t).div_ceil(grain) * grain);
        }
        if let Some(at) = job {
            self.wake(h, at);
        }
    }

    /// Have `host`'s reader look at stream `id` now.
    pub(super) fn read(&mut self, host: usize, id: u64) {
        let pattern = self.pattern.clone();
        let now = self.now_us();
        self.hosts[host].read(id, &pattern, now);
        self.wake(host, 0);
    }

    /// The queueing delay in milliseconds that a share of `share` of the
    /// samples since `from_us` did not exceed.
    pub(super) fn queue_ms(&self, way: usize, from_us: u64, share: f64) -> f64 {
        let mut all: Vec<f32> = self.queue_us[way]
            .iter()
            .skip((from_us / 1000) as usize)
            .copied()
            .collect();
        all.sort_by(f32::total_cmp);
        let at = ((all.len() - 1) as f64 * share) as usize;
        f64::from(all[at]) / 1e3
    }

    /// Something else of this node has `traffic` under way, on a path of its
    /// own.
    pub(super) fn meet(&mut self, node: usize, traffic: Traffic) {
        let now = self.now_us();
        self.company
            .entry(node)
            .or_default()
            .meet(u64::MAX, traffic, now, now);
    }

    /// Whether no host waits for anything: nothing under way, no timer set.
    pub(super) fn quiet(&self) -> bool {
        self.hosts.iter().all(|h| {
            // A session waits for no time while packets of its own are at home.
            h.at_home == 0
                && h.wake_at.is_none()
                && h.inbox.is_empty()
                && h.session.next_timeout().is_none()
        })
    }
}

fn clock(ahead_us: u64, rate: f64, ns: u64) -> u64 {
    ahead_us + (ns as f64 * rate / 1e3) as u64
}

impl Host {
    /// What its clock says at `ns` of the world's, microseconds, and when it
    /// says so.
    fn clock(&self, ns: u64) -> u64 {
        clock(self.ahead_us, self.clock_rate, ns)
    }

    fn when(&self, clock_us: u64) -> u64 {
        ((clock_us - self.ahead_us) as f64 * 1e3 / self.clock_rate).ceil() as u64
    }

    /// The stream whose turn it is, by the world's time.
    fn next_stream(&self) -> Option<(u8, Option<u64>)> {
        let (priority, since) = self.session.next_stream()?;
        Some((priority, since.map(|at| self.when(at))))
    }

    fn app(&mut self, pattern: &[u8], now_us: u64) {
        while let Some(event) = self.session.next_event() {
            match event {
                Event::Incoming(id) => {
                    assert!(
                        self.got.insert(id, Got::default()).is_none(),
                        "opened twice"
                    );
                }
                Event::Readable(id) => self.read(id, pattern, now_us),
                Event::Writable(_) | Event::MayOpen => {}
                Event::Delivered(id) => {
                    if let Some(job) = self.jobs.iter_mut().find(|j| j.id == Some(id)) {
                        assert!(job.delivered_us.is_none(), "delivered twice");
                        assert_eq!(job.written, job.bytes);
                        job.delivered_us = Some(now_us);
                    }
                }
                Event::Late(id) => {
                    if let Some(job) = self.jobs.iter_mut().find(|j| j.id == Some(id)) {
                        assert!(job.late_us.is_none(), "late twice");
                        job.late_us = Some(now_us);
                    }
                }
                Event::Stopped { id, code } => {
                    if let Some(job) = self.jobs.iter_mut().find(|j| j.id == Some(id)) {
                        assert!(job.stopped.is_none(), "stopped twice");
                        job.stopped = Some(code);
                    }
                }
            }
        }
        if self.generous && self.session.window_wanted().is_some() {
            self.session.widen();
        }
        let now = clock(self.ahead_us, self.clock_rate, now_us * 1000);
        self.session.set_now(now);
        for job in &mut self.jobs {
            if job.at_us > now_us || job.written == job.bytes && job.id.is_some() {
                continue;
            }
            if job.id.is_none() {
                job.id = self.session.open(job.priority, now);
                if let Some(id) = job.id {
                    self.session.set_group(id, job.group);
                    let deadline = job.within_us.map(|us| (job.at_us + us) * 1000);
                    let deadline = deadline.map(|ns| clock(self.ahead_us, self.clock_rate, ns));
                    self.session.set_deadline(id, deadline);
                }
            }
            let Some(id) = job.id else {
                continue;
            };
            while job.written < job.bytes {
                let room = match self.session.room(id) {
                    Some(0) => break,
                    Some(room) => room.min(65_536).min(job.bytes - job.written),
                    None => {
                        // Given up: nothing more to do for it.
                        job.written = job.bytes;
                        break;
                    }
                };
                let from = ((id * 977 + job.written) % PATTERN as u64) as usize;
                let from = from..from + room.min(PATTERN as u64) as usize;
                let piece = &pattern[from];
                assert!(self.session.write(id, piece.to_vec()));
                job.written += piece.len() as u64;
            }
            if job.written == job.bytes {
                self.session.finish(id);
            }
        }
    }

    pub(super) fn read(&mut self, id: u64, pattern: &[u8], now_us: u64) {
        if self.unread.contains(&id) {
            return;
        }
        let Some(got) = self.got.get_mut(&id) else {
            return;
        };
        loop {
            match self.session.read(id) {
                Read::Chunk(chunk) => {
                    assert!(got.ended_us.is_none() && got.reset.is_none());
                    let from = ((id * 977 + got.bytes) % PATTERN as u64) as usize;
                    assert!(
                        chunk[..] == pattern[from..from + chunk.len()],
                        "stream {id}: other bytes than were written at {}",
                        got.bytes
                    );
                    got.bytes += chunk.len() as u64;
                    self.read += chunk.len() as u64;
                }
                Read::End => {
                    got.ended_us = Some(now_us);
                    break;
                }
                Read::Reset(code) => {
                    got.reset = Some(code);
                    break;
                }
                Read::Pending | Read::Gone => break,
            }
        }
    }

    /// Whether everything it was to send has arrived.
    pub(super) fn all_delivered(&self) -> bool {
        self.jobs.iter().all(|j| j.delivered_us.is_some())
    }
}

/// One long transfer from the first host to the second: the share of the
/// path's rate it reached between `from_us` and `to_us`.
pub(super) fn share(world: &mut World, from_us: u64, to_us: u64) -> f64 {
    world.send(0, 0, u64::MAX >> 8, 1);
    world.run_until_us(from_us);
    let before = world.hosts[1].read;
    world.run_until_us(to_us);
    (world.hosts[1].read - before) as f64 / ((to_us - from_us) as f64 / 1e6) / world.ways[0].rate
}

#[cfg(test)]
mod explore {
    extern crate std;

    use super::*;
    use std::println;

    fn line(name: &str, w: &mut World, from: u64, to: u64) {
        let share = share(w, from, to);
        let s = w.hosts[0].session.stats();
        println!(
            "{name:32} {:5.1}%  queue p50 {:6.1} p95 {:6.1} ms  sent {:8} lost {:5.2}% overtaken {} drop {} overflow {} rate {:.0} Mbit rtt {}/{} us win {} KB flight {} KB held {} KB rwin {} KB",
            share * 100.0,
            w.queue_ms(0, from, 0.5),
            w.queue_ms(0, from, 0.95),
            s.sent_packets,
            100.0 * s.lost_bytes as f64 / s.sent_bytes.max(1) as f64,
            s.overtaken_packets,
            w.dropped[0],
            w.hosts[1].overflowed,
            s.rate as f64 / 125_000.0,
            s.rtt_us,
            s.min_rtt_us,
            s.window / 1024,
            s.in_flight / 1024,
            w.hosts[1].most_held / 1024,
            w.hosts[1].session.promised() / 1024,
        );
    }

    /// `MBIT`, `RTT`, `BUF` (milliseconds), `LOSS`, `SECS`, `STEP`.
    #[test]
    #[ignore = "prints one transfer step by step"]
    fn trace() {
        let var =
            |name: &str, or: f64| std::env::var(name).map_or(or, |v| v.parse().expect("a number"));
        let mut way = Way::new(
            var("MBIT", 1000.0),
            var("RTT", 40.0) / 2.0,
            var("BUF", 100.0),
        );
        way.lost = var("LOSS", 0.0);
        let mut w = World::new([way, way], 2, Config::default(), var("SEED", 7.0) as u64);
        let window = var("TCP", 0.0);
        if window > 0.0 {
            w.over_tcp(window, false);
        }
        w.send(
            0,
            (var("AT", 0.0) * 1e3) as u64,
            u64::MAX >> 8,
            var("PRIO", 1.0) as u8,
        );
        let mut calls = Vec::new();
        if var("CALL", 0.0) > 0.0 {
            w.node[2] = 0;
            let until = (var("SECS", 1.0) * 1e6) as u64;
            for at in (0..until).step_by(5_000) {
                calls.push(w.send(2, at, 200, 0));
            }
        }
        let step = (var("STEP", 20.0) * 1e3) as u64;
        let mut read = 0;
        let mut at = 0;
        while at < (var("SECS", 1.0) * 1e6) as u64 {
            at += step;
            w.run_until_us(at);
            let s = w.hosts[0].session.stats();
            println!(
                "{:5} ms {:5.1}% rate {:6.1} rtt {:6.1}/{:5.1} flight {:6}K win {:6}K queue {:5.1} | {}",
                at / 1000,
                (w.hosts[1].read - read) as f64 / (step as f64 / 1e6) / way.rate * 100.0,
                s.rate as f64 / 125_000.0,
                s.rtt_us as f64 / 1e3,
                s.min_rtt_us as f64 / 1e3,
                s.in_flight / 1024,
                s.window / 1024,
                w.queue_us[0].last().copied().unwrap_or(0.0) / 1e3,
                w.hosts[0].session.describe(),
            );
            read = w.hosts[1].read;
        }
        let mut waits: Vec<u64> = Vec::new();
        for &n in &calls {
            let job = &w.hosts[2].jobs[n];
            let Some(delivered) = job.delivered_us else {
                continue;
            };
            waits.push(delivered - job.at_us);
            if var("SLOW", 0.0) > 0.0 && (delivered - job.at_us) as f64 > var("SLOW", 0.0) * 1e3 {
                println!(
                    "   from {:.1} ms on: {:.1} ms",
                    job.at_us as f64 / 1e3,
                    waits[waits.len() - 1] as f64 / 1e3
                );
            }
        }
        waits.sort_unstable();
        if let Some(last) = waits.len().checked_sub(1) {
            let at = |part: f64| waits[(last as f64 * part) as usize] as f64 / 1e3;
            println!(
                "call, there and back: {:.1} {:.1} {:.1}",
                at(0.5),
                at(0.95),
                at(1.0)
            );
        }
    }

    /// Two hosts on one fast wire: the slower of them is the bottleneck.
    #[test]
    #[ignore = "prints what limited hosts do"]
    fn hosts() {
        for (send_ns, take_ns) in [(1500, 3000), (3000, 1500), (3000, 3000), (800, 900)] {
            for socket in [212_992 / 2, 1 << 20, 4 << 20] {
                for rtt_ms in [0.1, 2.0, 20.0] {
                    let way = Way::new(10_000.0, rtt_ms / 2.0, 50.0);
                    let mut w = World::new([way, way], 1, Config::default(), 7);
                    w.hosts[0].cost_ns = send_ns;
                    w.hosts[1].cost_ns = take_ns;
                    for h in &mut w.hosts {
                        h.socket = socket;
                    }
                    let most = PACKET as f64 * 8.0 / send_ns.max(take_ns) as f64 * 1e3;
                    let name = std::format!(
                        "{send_ns}/{take_ns} ns {}K {rtt_ms} ms, {most:.0}M",
                        socket / 1024
                    );
                    line(&name, &mut w, 300_000, 1_000_000);
                }
            }
        }
    }

    #[test]
    #[ignore = "prints how the paths are used"]
    fn matrix() {
        let only = std::env::var("ONLY").unwrap_or_default();
        for (mbit, rtt_ms) in [
            (2.0, 40.0),
            (10.0, 20.0),
            (50.0, 60.0),
            (200.0, 10.0),
            (1000.0, 1.0),
            (1000.0, 40.0),
            (3000.0, 0.2),
            (3000.0, 20.0),
        ] {
            for (kind, buffer_ms, lost) in [
                ("deep", 500.0, 0.0),
                ("bdp", rtt_ms, 0.0),
                ("shallow", rtt_ms / 5.0, 0.0),
                ("1% loss", 100.0, 0.01),
                ("5% loss", 100.0, 0.05),
                ("10% loss", 100.0, 0.1),
            ] {
                let name = std::format!("{mbit}M {rtt_ms}ms {kind}");
                if !name.contains(&only) {
                    continue;
                }
                let mut way = Way::new(mbit, rtt_ms / 2.0, buffer_ms);
                way.lost = lost;
                let mut w = World::new([way, way], 1, Config::default(), 7);
                let secs = if mbit > 500.0 { 2 } else { 12 };
                let start = std::time::Instant::now();
                line(&name, &mut w, secs * 250_000, secs * 1_000_000);
                println!("    took {:?}", start.elapsed());
            }
        }
    }
}
