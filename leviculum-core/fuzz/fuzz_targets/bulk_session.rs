#![no_main]
//! Fuzz the two ends of a link's bulk streams (`bulk::Session`). The script
//! says what both applications do, how the packets fare on their way, and what
//! a peer that keeps to no rule says in place of its own. An end must never
//! panic, hold more than it promised, send without end or want to be woken
//! without end. As long as every packet that arrives is what the other end
//! wrote, neither may take the other for broken, and once the path is good
//! everything arrives as it was written.
use std::collections::{BTreeMap, VecDeque};

use leviculum_core::bulk::{Config, Event, Read, Session, Traffic, FIRST_CREDIT};
use libfuzzer_sys::fuzz_target;

mod script;
use script::Script;

const PACKET: usize = 1_200;
/// Small, so that a script of a few hundred bytes gets to every limit.
const CONFIG: Config = Config {
    first_window: 8 << 10,
    window: 64 << 10,
    streams: 6,
    send_buffer: 64 << 10,
    queue_delay_us: 25_000,
    first_rtt_us: 100_000,
};
/// Packets on their way at a time; what comes on top is lost.
const ON_THE_WAY: usize = 100;

/// A stream that an end writes.
#[derive(Debug, Default)]
struct Written {
    bytes: u64,
    finished: bool,
    /// By either end. What was finished before may arrive all the same.
    given_up: bool,
}

type Writes = BTreeMap<u64, Written>;

struct End {
    session: Session,
    /// Streams it opened.
    writes: Writes,
    /// Streams the other opened, and how much of them was read.
    reads: BTreeMap<u64, u64>,
    /// Streams it asked the other to stop, or read to their end.
    through: Vec<u64>,
    /// Bytes read that still count as held.
    kept: u64,
    on_the_way: VecDeque<Vec<u8>>,
}

/// The byte at `offset` of stream `id`.
fn byte_of(id: u64, offset: u64) -> u8 {
    (id * 31 + offset * 7 + (offset >> 8)) as u8
}

impl End {
    fn new(initiator: bool) -> Self {
        End {
            session: Session::new(initiator, CONFIG, PACKET, u64::from(initiator)),
            writes: BTreeMap::new(),
            reads: BTreeMap::new(),
            through: Vec::new(),
            kept: 0,
            on_the_way: VecDeque::new(),
        }
    }

    fn write(&mut self, id: u64, bytes: usize) {
        let Some(stream) = self.writes.get_mut(&id) else {
            return;
        };
        let room = self.session.room(id).unwrap_or(0);
        let end = stream.bytes + (bytes as u64).min(room);
        let data: Vec<u8> = (stream.bytes..end).map(|at| byte_of(id, at)).collect();
        if !data.is_empty() && self.session.write(id, data) {
            assert!(!stream.finished, "it took more after the end");
            stream.bytes = end;
        }
    }

    fn finish(&mut self, id: u64) {
        if let Some(stream) = self.writes.get_mut(&id) {
            self.session.finish(id);
            stream.finished |= !stream.given_up;
        }
    }

    /// Read a stream to where it goes on later. With `writer`, what comes has
    /// to be what that wrote.
    fn read(&mut self, id: u64, keep: bool, writer: Option<&Writes>) {
        if self.through.contains(&id) {
            assert_eq!(self.session.read(id), Read::Gone, "{id}");
            return;
        }
        loop {
            let read = match keep {
                true => self.session.read_keep(id),
                false => self.session.read(id),
            };
            let at = self.reads.entry(id).or_default();
            match read {
                Read::Chunk(chunk) => {
                    if writer.is_some() {
                        let right = (*at..)
                            .zip(chunk.iter())
                            .all(|(at, b)| *b == byte_of(id, at));
                        assert!(right, "stream {id} from {at}: not what was written");
                    }
                    *at += chunk.len() as u64;
                    self.kept += if keep { chunk.len() as u64 } else { 0 };
                }
                Read::Pending | Read::Gone => return,
                Read::End => {
                    if let Some(stream) = writer.map(|w| &w[&id]) {
                        assert!(
                            stream.finished && stream.bytes == *at,
                            "{id}: {at} {stream:?}"
                        );
                    }
                    self.through.push(id);
                    return;
                }
                Read::Reset(_) => {
                    if let Some(stream) = writer.map(|w| &w[&id]) {
                        assert!(stream.given_up, "{id}: {at} {stream:?}");
                    }
                    self.through.push(id);
                    return;
                }
            }
        }
    }

    /// Send what may go, and take note of what happened.
    fn settle(&mut self, now: u64) {
        for woken in 0.. {
            let mut buf = [0; PACKET];
            for sent in 0.. {
                let Some(packet) = self.session.poll(now, &mut buf) else {
                    break;
                };
                assert!(sent < 5_000, "it sends without end");
                if self.on_the_way.len() < ON_THE_WAY {
                    self.on_the_way.push_back(buf[..packet.len].to_vec());
                }
            }
            if self.session.next_timeout().is_none_or(|at| at > now) {
                break;
            }
            assert!(woken < 200, "it wants to be woken without end");
            self.session.on_timeout(now);
        }
        let most = 2 * self.session.promised() + FIRST_CREDIT;
        assert!(self.session.held() as u64 <= most, "it holds too much");
        while let Some(event) = self.session.next_event() {
            match event {
                Event::Incoming(id) => {
                    self.reads.entry(id).or_default();
                }
                Event::Stopped { id, .. } | Event::Late(id) => {
                    if let Some(stream) = self.writes.get_mut(&id) {
                        stream.given_up = true;
                    }
                }
                Event::Readable(_) | Event::Writable(_) | Event::Delivered(_) => {}
                Event::MayOpen => {}
            }
        }
    }

    fn receive(&mut self, packet: Vec<u8>, now: u64) {
        self.session.handle(packet, now);
        if self.session.window_wanted().is_some() {
            self.session.widen();
        }
    }
}

/// The end that is meant, and the other.
fn pair(ends: &mut [End; 2], me: usize) -> (&mut End, &mut End) {
    let [a, b] = ends;
    match me {
        0 => (a, b),
        _ => (b, a),
    }
}

/// How long the head of `packet` is: the role and the number.
fn head(packet: &[u8]) -> usize {
    1 + (1 << (packet[1] >> 6))
}

fuzz_target!(|data: &[u8]| {
    let mut script = Script(data);
    let mut ends = [End::new(true), End::new(false)];
    let mut now = 1_000_000;
    let mut honest = true;
    let mut made_up = 1 << 40;

    while let Some(step) = script.step() {
        // Which end this is about.
        let (me, other) = pair(&mut ends, usize::from(step >> 7));
        match step % 16 {
            // A packet arrives, not always the next.
            0 | 1 => {
                let n = if step & 1 == 0 { 0 } else { script.number() };
                let len = other.on_the_way.len().max(1);
                if let Some(packet) = other.on_the_way.remove(n % len) {
                    me.receive(packet, now);
                }
            }
            // All of them do.
            2 => {
                for packet in core::mem::take(&mut other.on_the_way) {
                    me.receive(packet, now);
                }
            }
            // One is lost, or comes twice.
            3 => drop(other.on_the_way.pop_front()),
            4 => {
                if let Some(packet) = other.on_the_way.front() {
                    let packet = packet.clone();
                    me.receive(packet, now);
                }
            }
            // One is not what the other end wrote.
            5 => {
                if let Some(mut packet) = other.on_the_way.pop_front() {
                    let at = script.number() % packet.len();
                    packet[at] ^= script.byte().max(1);
                    honest = false;
                    me.receive(packet, now);
                }
            }
            6 | 7 => {
                let mut packet = match other.on_the_way.pop_front() {
                    Some(mut packet) => {
                        packet.truncate(head(&packet));
                        packet
                    }
                    None => {
                        made_up += 1;
                        let role = u8::from(step >> 7 == 0);
                        let number = (made_up | 3u64 << 62).to_be_bytes();
                        [&[role][..], &number].concat()
                    }
                };
                packet.extend_from_slice(script.bytes());
                packet.truncate(PACKET);
                honest = false;
                me.receive(packet, now);
            }
            8 => now += 1 + (script.number() as u64) * 100,
            9 => {
                let priority = script.byte();
                if let Some(id) = me.session.open(priority % 8, now) {
                    me.writes.insert(id, Written::default());
                    me.write(id, script.number());
                    if priority & 8 != 0 {
                        me.finish(id);
                    }
                }
            }
            10 | 11 => {
                let ids: Vec<u64> = me.writes.keys().copied().collect();
                if let Some(id) = script.pick(&ids) {
                    match step % 16 {
                        10 => me.write(*id, script.number()),
                        _ => me.finish(*id),
                    }
                }
            }
            12 => {
                let keep = script.byte() & 1 == 1;
                let writer = honest.then_some(&other.writes);
                let ids: Vec<u64> = me.reads.keys().copied().collect();
                for id in ids.iter().filter(|_| script.byte() < 200) {
                    me.read(*id, keep, writer);
                }
                if !keep {
                    me.session.release(core::mem::take(&mut me.kept));
                }
            }
            // The application changes its mind.
            13 => {
                let ids: Vec<u64> = me.writes.keys().copied().collect();
                if let Some(id) = script.pick(&ids) {
                    let what = script.byte();
                    let how = u64::from(script.byte());
                    match what % 4 {
                        0 => me.session.set_priority(*id, how as u8),
                        1 => me.session.set_group(*id, how.checked_sub(100)),
                        2 => me.session.set_deadline(*id, Some(now + how * 1_000)),
                        _ => {
                            me.session.reset(*id, how);
                            if let Some(stream) = me.writes.get_mut(id) {
                                stream.given_up = true;
                            }
                        }
                    }
                }
            }
            14 => {
                let ids: Vec<u64> = me.reads.keys().copied().collect();
                if let Some(id) = script.pick(&ids) {
                    me.session.stop(*id, 7);
                    me.through.push(*id);
                }
            }
            _ => {
                let mut others = Traffic::default();
                let (sends, gets) = (script.byte(), script.byte());
                for priority in 0..4 {
                    if sends >> priority & 1 != 0 {
                        others.sends.add(priority, sends >> (4 + priority) & 1 != 0);
                    }
                    if gets >> priority & 1 != 0 {
                        others.gets.add(priority, gets >> (4 + priority) & 1 != 0);
                    }
                }
                me.session.set_company(others);
                let _ = me.session.traffic(now);
                if sends & gets & 1 != 0 {
                    let packet = 500 + usize::from(script.byte()) * 2;
                    me.session.path_changed(packet, now);
                }
            }
        }
        for end in &mut ends {
            end.settle(now);
        }
        if honest {
            for end in &ends {
                assert_eq!(end.session.failure(), None, "an honest peer was refused");
            }
        }
    }
    if !honest {
        return;
    }

    // From here on nothing is lost and both applications do their part.
    for step in 0.. {
        now += 10_000;
        for me in 0..2 {
            let (me, other) = pair(&mut ends, me);
            for packet in core::mem::take(&mut other.on_the_way) {
                me.receive(packet, now);
            }
            for id in me.writes.keys().copied().collect::<Vec<_>>() {
                me.finish(id);
            }
            me.session.release(core::mem::take(&mut me.kept));
            for id in me.reads.keys().copied().collect::<Vec<_>>() {
                me.read(id, false, Some(&other.writes));
            }
            me.settle(now);
            assert_eq!(me.session.failure(), None, "an honest peer was refused");
        }
        let all_there = |from: &End, to: &End| {
            let mut whole = from.writes.iter().filter(|(_, w)| !w.given_up);
            whole.all(|(id, _)| to.through.contains(id))
        };
        let [a, b] = &ends;
        if all_there(a, b) && all_there(b, a) {
            break;
        }
        assert!(step < 6_000, "a minute later it is still not there");
    }
});
