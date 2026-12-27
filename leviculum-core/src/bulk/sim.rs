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
        }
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
    /// what left since the host last looked: which packet, when, and for how
    /// long others had gone before it.
    at_home: usize,
    first_since: u64,
    left: Vec<(u64, u64, u64)>,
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
    /// The narrow place of a node's own uplink has sent a packet.
    Free {
        way: usize,
    },
    /// It arrives.
    Arrive {
        to: usize,
        packet: Vec<u8>,
    },
    Wake {
        host: usize,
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
    lines: [Line; 2],
    pub(super) timer_ns: u64,
    events: BinaryHeap<Entry>,
    order: u64,
    dice: u64,
    pattern: Arc<Vec<u8>>,
}

/// What waits for a node's own uplink ([`World::ranked`]).
#[derive(Default)]
struct Line {
    waiting: Vec<Waiting>,
    bytes: f64,
    busy: bool,
    /// How long it has sent, nanoseconds.
    sent: u64,
}

struct Waiting {
    rank: u8,
    /// When its picture was begun, or when it came.
    since: u64,
    to: usize,
    packet: Vec<u8>,
    number: u64,
}

/// The rank of what only acknowledges; the streams' are higher by one.
const QUIET: u8 = 0;

/// What one session may have waiting for its node's uplink: as much as leaves
/// in this many milliseconds, and one packet in any case.
const HOME_MS: f64 = 2.5;

/// Prime, so that no packet size lines up with it.
const PATTERN: usize = 65_521;

impl World {
    pub(super) fn new(ways: [Way; 2], pairs: usize, config: Config, seed: u64) -> Self {
        let mut world = World {
            now: 0,
            ways,
            free_at: [0.0; 2],
            dropped: [0; 2],
            entered: [0; 2],
            hosts: Vec::new(),
            node: (0..2 * pairs).collect(),
            company: BTreeMap::new(),
            queue_us: Default::default(),
            headers: 0,
            ranked: false,
            lines: Default::default(),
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
                What::Free { way } => {
                    self.lines[way].busy = false;
                    self.leave(way);
                }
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
                What::Sample => {
                    for way in 0..2 {
                        let line = self.lines[way].bytes * 1e9 / self.ways[way].rate;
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
        if self.ranked {
            let line = &mut self.lines[way];
            if !line.waiting.iter().any(|w| w.to == to && w.rank != QUIET) {
                self.hosts[to ^ 1].first_since = line.sent;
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
        self.pass(way, to, packet);
    }

    /// How much more `host` may put in its node's own queue.
    fn room_at_home(&self, host: usize) -> Option<usize> {
        let most = (self.ways[host % 2].rate * HOME_MS / 1e3) as usize;
        let room = most.max(1).saturating_sub(self.hosts[host].at_home);
        self.ranked.then_some(room)
    }

    /// Send the next of those that wait for a node's own uplink, if that is
    /// free. Those of one session keep their order: the first of them goes
    /// when the most important is due.
    fn leave(&mut self, way: usize) {
        let line = &mut self.lines[way];
        if line.busy || line.waiting.is_empty() {
            return;
        }
        let due = line.waiting.iter().min_by_key(|w| (w.rank, w.since, w.to));
        let Some((best, to)) = due.map(|w| (w.rank, w.to)) else {
            return;
        };
        let first = |w: &Waiting| w.to == to && (best == QUIET) == (w.rank == QUIET);
        let Some(at) = line.waiting.iter().position(first) else {
            return;
        };
        let next = line.waiting.remove(at);
        let size = (next.packet.len() + self.headers) as f64;
        line.bytes -= size;
        line.busy = true;
        let before = line.sent;
        line.sent += (size * 1e9 / self.ways[way].rate) as u64;
        if next.rank != QUIET {
            let from = next.to ^ 1;
            let now = self.now;
            let host = &mut self.hosts[from];
            let yielded = before - host.first_since;
            host.first_since = line.sent;
            host.left.push((next.number, now, yielded));
            host.at_home -= next.packet.len();
            if self.room_at_home(from) >= Some(self.hosts[from].at_home) {
                self.wake(from, now + 50_000);
            }
        }
        self.pass(way, next.to, next.packet);
        self.at(self.free_at[way] as u64, What::Free { way });
    }

    /// Through the narrow place, behind what is there, and to the other end.
    fn pass(&mut self, way: usize, to: usize, packet: Vec<u8>) {
        let w = self.ways[way];
        let now = self.now as f64;
        let start = self.free_at[way].max(now);
        let size = (packet.len() + self.headers) as f64;
        if (start - now) * w.rate / 1e9 + size > w.buffer {
            self.dropped[way] += 1;
            return;
        }
        self.free_at[way] = start + size * 1e9 / w.rate;
        let copies =
            usize::from(self.random() >= w.lost) * (1 + usize::from(self.random() < w.twice));
        for _ in 0..copies {
            let mut at = self.free_at[way] + w.delay_us * 1e3;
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
        let room = self.room_at_home(h);
        let host = &mut self.hosts[h];
        for (number, at, yielded) in core::mem::take(&mut host.left) {
            let at = host.clock(at);
            host.session.left(number, at, yielded / 1000);
        }
        host.session.set_room_at_home(room);
        for _ in 0..BATCH {
            let Some(packet) = host.inbox.pop_front() else {
                break;
            };
            host.inbox_bytes -= packet.len();
            t += host.cost_ns;
            host.session.handle(packet, host.clock(t));
        }
        for _ in 0..4 {
            let clock = host.clock(t);
            if host.session.next_timeout().is_some_and(|at| at <= clock) {
                host.session.on_timeout(clock);
            }
        }
        host.app(&self.pattern, t / 1000);
        let company = self.company.entry(self.node[h]).or_default();
        let own = host.session.traffic(host.clock(t));
        host.session
            .set_company(company.meet(h as u64, own, t / 1000));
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
                host.at_home += if self.ranked { len } else { 0 };
            }
        }
        if host.session.failure().is_none() {
            assert_eq!(host.session.accounted(), host.asked);
        }
        host.polled += 1;
        host.free_at = t;
        let busy = sent == BATCH || !host.inbox.is_empty();
        let next = host.session.next_timeout().map(|at| host.when(at));
        let job = host
            .jobs
            .iter()
            .filter(|j| j.id.is_none() && j.at_us * 1000 > t)
            .map(|j| j.at_us * 1000)
            .min();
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
            .meet(u64::MAX, traffic, now);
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
        for job in &mut self.jobs {
            if job.at_us > now_us || job.written == job.bytes && job.id.is_some() {
                continue;
            }
            if job.id.is_none() {
                let now = clock(self.ahead_us, self.clock_rate, now_us * 1000);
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
        let mut w = World::new([way, way], 1, Config::default(), var("SEED", 7.0) as u64);
        w.send(0, 0, u64::MAX >> 8, 1);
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
