//! How fast a bulk session sends.
//!
//! The path is modelled the way BBR does it: the highest rate at which bytes
//! were lately delivered, and the shortest round trip. Their product is what
//! the path itself holds; anything in flight beyond it stands in a queue, and
//! what stands in a queue delays a call that shares the path. So the session
//! keeps no more in flight than the path holds plus a fixed delay's worth
//! ([`Control::new`]'s `queue_us`), whatever kind of path it is: a punched
//! UDP one, a TCP interface whose kernel would take megabytes, or a relay.
//!
//! Loss alone is not congestion on a radio path, and a rate that halves on
//! every loss never fills a fast long one. What a path loses while the session
//! only holds its rate is the path's own; a round that lost [`LOSS_MAX`] more
//! than that is taken as an overflowing queue, and less is only repaired.
//!
//! Times are microseconds, rates bytes per second.

use super::company::{Calls, Insists};
use super::insist::{Beside, Brought, Insist, Needs, Turn};
use super::trains::{Came, Speed};

/// The share of a round that may be lost, beyond what the path loses anyway,
/// before it counts as overload.
const LOSS_MAX: f64 = 0.03;
/// The most that is put down to the path itself.
const LOSS_OWN_MAX: f64 = 0.15;
/// A startup round that lost this much ran into the end of a queue: it sent
/// nearly three times what it had measured.
const LOSS_STARTUP: f64 = 0.2;
/// Packets that make the path's own loss a sound measure.
const LOSS_SAMPLE_PACKETS: u64 = 256;
/// Packets lost in a round before its share means anything.
const LOSS_MIN_PACKETS: u64 = 4;
/// Pacing against the measured rate while the rate is not known yet: doubles
/// it every round trip (BBR's 2 / ln 2).
const STARTUP_GAIN: f64 = 2.89;
/// How much more is tried when looking for a higher rate, and how much less
/// is sent afterwards to give back what that queued.
const PROBE_GAIN: f64 = 1.25;
const DRAIN_GAIN: f64 = 0.75;
/// The most that is tried when others are to make room for it.
const PUSH_GAIN: f64 = 2.0;
/// What may be in flight during startup, against what the path held a round
/// trip ago.
const STARTUP_WINDOW: f64 = 2.0;
/// Startup ends when the rate has not grown by this much for three rounds.
const STARTUP_GROWTH: f64 = 1.25;
const STARTUP_QUEUE_MIN_US: f64 = 5_000.0;
/// A probe goes on for as long as every round finds this share of what it
/// tried.
const PROBE_FOUND: f64 = 0.4;
/// The least a probe tries.
const PROBE_LEAST: f64 = 0.05;
/// What is left of the rate when something more important begins to share the
/// path, or is short of it, and what after a round in which it only kept it
/// full.
const YIELD: f64 = 0.5;
const YIELD_A_LITTLE: f64 = 0.7;
/// The same where a router lets the connections take turns. No queue shows there that
/// more is sent than the path takes, but both are short.
const YIELD_IN_TURN: f64 = 0.8;
/// With so little left of its rate it starts over when there is room again.
const CUT_FAR: f64 = 0.125;
/// Over a stream what a call sends though a queue stands may wait there for so
/// long: longer than most queues on a line, and no matter to somebody who has
/// one of his own.
const STREAM_QUEUE_US: f64 = 250_000.0;
/// How long the shortest way is believed before it is measured anew: twice as
/// long each time, from the least to the most. A session that begins behind
/// others takes the queue they keep for a part of the way, and as long as it
/// does, it keeps more of the path than they do.
const LEAST_AGE_MIN_US: u64 = 500_000;
const LEAST_AGE_MAX_US: u64 = 10_000_000;
/// The shortest step of a probe: below it a round is made of the hosts' own
/// scheduling, not of the path.
const STEP_MIN_US: u64 = 5_000;
/// The first window: what [RFC 6928] and its followers send into an unknown
/// path.
const FIRST_WINDOW_PACKETS: u64 = 32;
/// No datagram on the way to a peer is as large.
const DATAGRAM_MAX: u64 = 9_000;
const WINDOW_MIN_PACKETS: u64 = 4;
/// Over a stream of bytes a packet may be large. It is no larger than what the
/// path takes in this time, as far as is known, or this much: what goes behind
/// it waits for all of it.
const PACKET_US: f64 = 2_000.0;
const PACKET_LEAST: u64 = 1_500;
/// A call that sends what it needs waits no longer for the packet before.
const CALL_PACKET_US: f64 = 20_000.0;
/// How far sending may fall behind its pace and catch up in one go: timers
/// are a millisecond coarse.
const CATCH_UP_US: f64 = 2_000.0;
/// A queue this short is none: hosts that work in batches always show it.
const SLACK_US: f64 = 2_000.0;
/// Acknowledgements in a round trip, how far apart they are at least and at
/// most, and the most packets one waits for: what the sender hears of late it
/// sends in one go.
const ANSWERS: f64 = 8.0;
const ANSWER_PAUSE_MIN_US: f64 = 1_000.0;
pub(super) const ANSWER_PAUSE_MAX_US: u64 = 5_000;
pub(super) const ANSWER_PACKETS_MAX: u32 = 32;
/// About what an answer takes that names all the gaps it can. News are worth
/// one at once if as much came since the last.
pub(super) const ANSWER_BYTES: u64 = 400;

/// How long an end lets pass between two acknowledgements when a round trip
/// takes `rtt_us`. Each takes room on the way back, and for most who download
/// that is the narrow one: at one for every other packet, 100 Mbit/s down need
/// 5 up. Over the shortest paths there is no need to save, and timers are too
/// coarse.
pub(super) fn answer_pause_us(rtt_us: f64) -> u64 {
    if rtt_us < 2.0 * ANSWER_PAUSE_MIN_US {
        return 0;
    }
    let pause = (rtt_us / ANSWERS).max(ANSWER_PAUSE_MIN_US) as u64;
    pause.min(ANSWER_PAUSE_MAX_US)
}

/// The same when there is news, a packet that is missing or late or an end,
/// and less than [`ANSWER_BYTES`] came: a peer could have an answer to each of
/// its smallest packets, ten times as large.
pub(super) fn news_pause_us(rtt_us: f64) -> u64 {
    ((rtt_us / ANSWERS) as u64).min(ANSWER_PAUSE_MAX_US)
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mode {
    /// Doubling every round trip until the path is full.
    Startup,
    /// Sending below the rate until the queue is gone.
    Drain,
    /// Sending at the rate.
    Hold,
    /// Sending above it, to see whether there is more.
    Probe,
    /// Sending little, to see the round trip without a queue.
    Empty,
    /// Sending what a call needs, whatever queue there is ([`super::insist`]).
    Insist,
}

/// Who else is about.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Room {
    /// By how many priorities what this session sends is less important than
    /// another stream of its own. It lets that go first, and knows the path of
    /// both.
    pub(super) here: usize,
    /// The same against another session's, whose share it can only leave free.
    pub(super) elsewhere: usize,
    /// And that has a share worth leaving. Priority 0 is for sound and the
    /// like: it wants a short queue and little else.
    pub(super) large: bool,
    /// And that one is short.
    pub(super) urgent: bool,
    /// What the sound and the pictures of this session need.
    pub(super) needs: Option<Needs>,
    /// How all calls of the node fare.
    pub(super) calls: Calls,
    /// What others send to the peer.
    pub(super) at_peer: Beside,
    /// What it was given that is as important as what it makes room for, or more,
    /// bytes a second. Only what is less important has to go.
    pub(super) keeps: u64,
    /// This session is short, and what is less important than what it is short
    /// of will make room: so many bytes a second are to be had there.
    pub(super) takes: Option<u64>,
    /// What all others are known to have where they meet this session, bytes a
    /// second.
    pub(super) others: u64,
}

/// How long a packet and its answer took.
#[derive(Debug, Clone, Copy)]
pub(super) struct Trip {
    /// There and back, less what the peer kept the answer for.
    pub(super) rtt_us: u64,
    /// There alone, from this end's clock to the peer's; how much those differ
    /// is part of it. `None` from a peer that does not tell.
    pub(super) there_us: Option<i64>,
    /// Whether the packet was a full one.
    pub(super) full: bool,
    /// How far its train had come in with it.
    pub(super) came: Option<Came>,
    /// When it left, and what all of the node had sent by then.
    pub(super) left_us: u64,
    pub(super) of_all: u64,
}

/// What one ACK said.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Acked {
    pub(super) now_us: u64,
    /// How long the newest packet took.
    pub(super) trip: Option<Trip>,
    /// The rate at which bytes were delivered since the newest packet it
    /// names was sent, and whether the sender had held back meanwhile.
    pub(super) rate: Option<(f64, bool)>,
    /// Bytes it newly acknowledged, and bytes it showed lost.
    pub(super) bytes: u64,
    pub(super) lost: u64,
    /// Bytes in flight before it.
    pub(super) in_flight: u64,
    /// Bytes delivered in all, now and when the newest packet it names was
    /// sent: how rounds are told apart.
    pub(super) delivered: u64,
    pub(super) delivered_before: u64,
    /// Bytes no longer in flight when that packet was sent, delivered or not,
    /// and how many there will be once all is that is in flight now.
    pub(super) gone_before: u64,
    pub(super) under_way: u64,
}

/// What one round trip brought together.
#[derive(Debug, Default, Clone, Copy)]
struct Round {
    acked: u64,
    lost: u64,
    in_flight: u64,
    rate: f64,
    /// The shortest there was.
    rtt_us: Option<u64>,
    there_us: Option<i64>,
    held_back: bool,
}

impl Round {
    /// The share of its packets that were lost.
    fn loss(&self) -> f64 {
        self.lost as f64 / ((self.acked + self.lost) as f64).max(1.0)
    }

    /// Whether it was measured while there was more to send. If not, the rate
    /// may say how much there was, and the path carry any amount more. One that
    /// measured nothing does not say that nothing grew.
    fn is_full(&self) -> bool {
        !self.held_back && self.rate > 0.0
    }
}

/// How much came through lately: bytes delivered in all, the newest first, at
/// moments a quarter of a round trip apart, and when that was.
#[derive(Debug, Default, Clone, Copy)]
struct Lately {
    marks: [(u64, u64); Lately::MARKS],
    known: usize,
}

impl Lately {
    /// In a round trip.
    const PARTS: usize = 4;
    const MARKS: usize = 2 * Lately::PARTS + 1;

    fn note(&mut self, delivered: u64, trip_us: f64, now: u64) {
        let pause = (trip_us / Lately::PARTS as f64) as u64;
        if self.known > 0 && now < self.marks[0].1 + pause.max(1) {
            return;
        }
        self.marks.rotate_right(1);
        self.marks[0] = (delivered, now);
        self.known = (self.known + 1).min(Lately::MARKS);
    }

    /// The rate between two marks.
    fn between(&self, newer: usize, older: usize) -> Option<f64> {
        if older >= self.known {
            return None;
        }
        let (newer, older) = (self.marks[newer], self.marks[older]);
        Some((newer.0 - older.0) as f64 * 1e6 / (newer.1 - older.1).max(1) as f64)
    }

    /// The rate of the last round trip.
    fn rate(&self) -> Option<f64> {
        self.between(0, Lately::PARTS.min(self.known.saturating_sub(1)).max(1))
    }

    /// Whether that was more than in the one before, as far as is known.
    fn grows(&self) -> bool {
        let before = self.between(Lately::PARTS, 2 * Lately::PARTS);
        match (self.rate(), before) {
            (Some(now), Some(before)) => now >= STARTUP_GROWTH * before,
            _ => true,
        }
    }
}

/// The rate model of one session on one path.
#[derive(Debug, Clone)]
pub(super) struct Control {
    /// The delay the session may add when nothing more important is about, and
    /// what it may now ([`Self::make_room`]).
    full_queue_us: f64,
    queue_us: f64,
    room: Room,
    /// How large a packet is now, may be on this link, and may be for the
    /// host's sake.
    packet: u64,
    largest: u64,
    most: u64,
    mode: Mode,
    mode_at: u64,
    /// The highest delivery rate of this probe cycle and the one before.
    rates: [f64; 2],
    /// A lower rate an overloaded round forced, until the next probe.
    rate_cap: f64,
    /// The highest rate it was cut from since it last started over.
    cut_from: f64,
    /// Once so many bytes are out of flight, what is measured shows the rate
    /// since it was last cut: before, it shows what was sent at the old one.
    cut_shows_from: u64,
    /// Bytes in flight that a round overflowed at; probes grow it back.
    flight_cap: f64,
    /// The share of packets the path loses by itself.
    own_loss: f64,
    drain_gain: f64,
    /// How much more than the rate the running probe tries.
    probe_gain: f64,
    min_rtt_us: Option<u64>,
    /// The shortest way there, and when it was seen last. What took longer
    /// stood in a queue. From a peer that does not tell, the whole round trip:
    /// then a queue on the way back counts as ours.
    least_us: Option<i64>,
    least_at: u64,
    least_age: u64,
    /// The shortest way there of packets that were not full.
    least_small_us: Option<i64>,
    /// The peer tells when a packet arrived.
    timed: bool,
    /// Only full packets are compared. On a slow path a packet takes the
    /// longer the larger it is, and that is no queue.
    full: bool,
    /// The queue on the way there, and all else of a round trip, as the last
    /// few answers show them.
    queued_us: f64,
    rest_us: f64,
    /// What the packets of one go show.
    speed: Speed,
    round: Round,
    /// The one before.
    last: Round,
    round_end: u64,
    /// The first one begins with the first packet.
    round_at: Option<u64>,
    rounds_here: u32,
    hold_rounds: u32,
    /// The best rate before the running round, and how many rounds it stood.
    best: f64,
    flat: u32,
    /// Whether a call sends what it needs though a queue stands.
    insist: Insist,
    startup_window: f64,
    startup_pace: f64,
    lately: Lately,
    /// Something on the way has a window of its own, which holds this one up
    /// and still grows: a TCP connection that is new, or was idle. What waits
    /// for it waits in the sender's kernel, and a call behind it.
    shut: bool,
    empty_window: f64,
    release_us: f64,
    dice: u64,
}

impl Control {
    /// `queue_us`: the delay this session may add to its path. `packet`: the
    /// size of a full packet. `dice` seeds the spacing of the probes, so that
    /// sessions sharing a path do not probe together.
    pub(super) fn new(queue_us: u64, packet: u64, dice: u64) -> Self {
        let largest = packet.max(1);
        let packet = largest.min(PACKET_LEAST);
        Control {
            full_queue_us: queue_us.max(1_000) as f64,
            queue_us: queue_us.max(1_000) as f64,
            room: Room::default(),
            packet,
            largest,
            most: u64::MAX,
            mode: Mode::Startup,
            mode_at: 0,
            rates: [0.0; 2],
            rate_cap: f64::INFINITY,
            cut_from: 0.0,
            cut_shows_from: 0,
            flight_cap: f64::INFINITY,
            own_loss: 0.0,
            drain_gain: DRAIN_GAIN,
            probe_gain: PROBE_GAIN,
            min_rtt_us: None,
            least_us: None,
            least_small_us: None,
            least_at: 0,
            least_age: LEAST_AGE_MIN_US,
            timed: false,
            full: false,
            queued_us: 0.0,
            rest_us: 0.0,
            speed: Speed::default(),
            round: Round::default(),
            last: Round::default(),
            round_end: 0,
            round_at: None,
            rounds_here: 0,
            hold_rounds: 6,
            best: 0.0,
            flat: 0,
            insist: Insist::default(),
            startup_window: (FIRST_WINDOW_PACKETS * packet) as f64,
            // Nothing measured: the first window goes out as over a short
            // round trip.
            startup_pace: (FIRST_WINDOW_PACKETS * packet) as f64 / 0.001,
            lately: Lately::default(),
            shut: false,
            empty_window: 0.0,
            release_us: 0.0,
            dice: dice | 1,
        }
    }

    /// Forget the path: it moved, or stopped answering.
    pub(super) fn restart(&mut self, packet: u64, now_us: u64) {
        let mut fresh = Control::new(self.full_queue_us as u64, packet, self.dice);
        fresh.queue_us = self.queue_us;
        fresh.room = self.room;
        fresh.round_end = self.round_end;
        fresh.mode_at = now_us;
        *self = fresh;
    }

    /// The session shares its path with something more important, and adds
    /// less delay the more there is in between.
    ///
    /// Of a full path everybody gets as much as he keeps waiting there. So
    /// whoever keeps less gives way, without knowing where the path is narrow
    /// or who else is there. And one that is short tries for no more than what
    /// is less important has: the rest it would take from those before it.
    ///
    /// `under_way`: as in [`Acked`].
    pub(super) fn make_room(&mut self, room: Room, under_way: u64, now_us: u64) {
        let before = core::mem::replace(&mut self.room, room);
        self.queue_us = self.queue_for(room.here.max(room.elsewhere));
        if self.min_rtt_us.is_none() {
            self.startup_window = self.first_window();
        }
        if !room.large && before.large && self.min_rtt_us.is_some() {
            // The path is ours again, and what it carries is not known.
            self.enter(Mode::Startup, now_us);
        } else if room.large && !before.large {
            // Half of the path is free a round trip from now, before the
            // other has found out how much there is. What it leaves is soon
            // found again. One that does not fill the path may have less than
            // that anyway, and has if not even its trains show how much it is.
            let shown = self.speed.rate();
            let full = self.last.is_full();
            if let Some(rate) = self.rate().filter(|_| full || shown > 0.0) {
                let half = rate.max(shown) * YIELD;
                if half < rate {
                    self.cut(half, under_way);
                    self.enter(Mode::Drain, now_us);
                }
            }
        }
    }

    /// Whether it leaves room for something, wherever that is.
    fn makes_room(&self) -> bool {
        self.room.here.max(self.room.elsewhere) > 0
    }

    /// Whether somebody else's streams are to have the path before its own.
    fn gives_way(&self) -> bool {
        self.room.elsewhere > 0
    }

    /// Take the path for one that carries `rate`, whatever was measured, or is
    /// before all that is under way is out of flight.
    fn cut(&mut self, rate: f64, under_way: u64) {
        self.cut_from = self.cut_from.max(self.rate().unwrap_or(0.0));
        self.rates = [rate; 2];
        self.rate_cap = f64::INFINITY;
        self.best = rate;
        self.cut_shows_from = under_way;
    }

    fn queue_for(&self, steps: usize) -> f64 {
        (self.full_queue_us / [1.0, 3.0, 8.0, 20.0][steps.min(3)]).max(1_000.0)
    }

    /// The rate the path is believed to carry, once one was measured.
    pub(super) fn rate(&self) -> Option<f64> {
        let rate = self.rates[0].max(self.rates[1]);
        (rate > 0.0).then(|| rate.min(self.rate_cap))
    }

    /// What trains show that the path carries for this session at the least.
    /// Beside something more important that is half of it, and only while the
    /// rate is looked for: once found, it is what the other leaves.
    fn shown(&self) -> f64 {
        let all = self.speed.rate();
        match self.mode {
            _ if !self.room.large => all,
            Mode::Startup => all * YIELD,
            _ => 0.0,
        }
    }

    /// The most that gets through. Not known while the rate is looked for:
    /// what was found so far is less, after an outage very little.
    pub(super) fn at_most(&self) -> Option<f64> {
        self.rate().filter(|_| self.mode != Mode::Startup)
    }

    /// What the path carries, as far as is known. `held_back`: the session has
    /// less to send than it could, so that only its trains tell.
    pub(super) fn carries(&self, held_back: bool) -> f64 {
        let (rate, shown) = (self.rate().unwrap_or(0.0), self.shown());
        match self.mode {
            _ if held_back && shown > 0.0 => shown,
            Mode::Startup => rate.max(shown),
            _ => rate,
        }
    }

    pub(super) fn min_rtt_us(&self) -> Option<u64> {
        self.min_rtt_us
    }

    /// How long a packet took on its way there, and how long one like it does
    /// that stands in no queue, as far as is known.
    pub(super) fn way_there(&self, trip: &Trip) -> Option<(i64, i64)> {
        let there = trip.there_us.unwrap_or(trip.rtt_us as i64);
        if self.timed != trip.there_us.is_some() {
            return None;
        }
        if !trip.full {
            // How long one takes that is not full depends on its size, which
            // makes little difference only where a full one is small.
            let least = self.least_small_us;
            let least = least.filter(|_| self.packet <= PACKET_LEAST);
            return least.map(|least| (there, least));
        }
        // The first full ones often stand in a queue, for a transfer begins
        // with many. Before them small ones may have gone that did not. A full
        // one takes longer than those by what the path needs for it.
        let rate = self.speed.exact_rate();
        let more = rate.map(|rate| (self.packet as f64 * 1e6 / rate) as i64);
        let by_small = self.least_small_us.zip(more);
        let by_small = by_small.map(|(least, more)| least.saturating_add(more));
        let least = self.least_us.filter(|_| self.full);
        let least = [least, by_small].into_iter().flatten().min()?;
        Some((there, least))
    }

    /// The queue on the way there, as the last few answers show it.
    pub(super) fn queue_now_us(&self) -> u64 {
        self.queued_us as u64
    }

    #[cfg(test)]
    pub(super) fn describe(&self) -> alloc::string::String {
        alloc::format!(
            "{:?}{} shown {:.0} best {:.0} cap {:.0} own {:.3} flat {} flight_cap {:.0}K",
            self.mode,
            if self.shut { "~" } else { "" },
            self.speed.rate() / 125_000.0,
            self.rates[0].max(self.rates[1]) / 125_000.0,
            self.rate_cap / 125_000.0,
            self.own_loss,
            self.flat,
            self.flight_cap / 1024.0,
        )
    }

    /// The size of a full packet.
    pub(super) fn packet(&self) -> u64 {
        self.packet
    }

    /// The most that a packet may ever be.
    pub(super) fn largest(&self) -> u64 {
        self.largest
    }

    /// No packet is larger than `most` bytes from now on, or than the least.
    pub(super) fn set_most(&mut self, most: u64) {
        if self.most != most {
            self.most = most;
            self.resize();
        }
    }

    fn resize(&mut self) {
        let mut fits = self.rate().unwrap_or(0.0) * PACKET_US / 1e6;
        if self.mode == Mode::Insist {
            fits = fits.min(self.insists_at() * CALL_PACKET_US / 1e6);
        }
        let least = self.largest.min(PACKET_LEAST);
        self.packet = (fits as u64).min(self.most).clamp(least, self.largest);
    }

    /// Bytes in flight that stand in no queue: the path holds them, or the
    /// peer does until it answers.
    fn on_the_path(&self) -> Option<f64> {
        self.least_us?;
        let rate = self.rate()?;
        let mut unanswered = 0.0;
        if self.timed {
            let pause = answer_pause_us(self.rest_us + self.queued_us) as f64;
            let most = u64::from(ANSWER_PACKETS_MAX) * self.packet;
            unanswered = (rate * pause / 1e6).min(most as f64);
        }
        Some(rate * self.rest_us / 1e6 + unanswered)
    }

    /// Bytes that may be in flight.
    pub(super) fn window(&self) -> u64 {
        self.window_with(self.queue_us)
    }

    /// The same for one of the session's streams that is to leave room for
    /// something `steps` more important.
    pub(super) fn window_for(&self, steps: usize) -> u64 {
        self.window_with(self.queue_for(steps))
    }

    fn window_with(&self, queue_us: f64) -> u64 {
        let least = (WINDOW_MIN_PACKETS * self.packet) as f64;
        let (Some(rate), Some(path)) = (self.rate(), self.on_the_path()) else {
            return self.startup_window.max(self.first_window()) as u64;
        };
        // The same for everybody, the crumb keeps a small flow from starving
        // beside a big one.
        let queue = rate * queue_us / 1e6 + self.crumb();
        let window = match self.mode {
            Mode::Startup => {
                let shown = self.shown() * self.rest_us / 1e6;
                let most = if self.is_shut() {
                    // What comes through, and a little more than what the path
                    // is known to hold is no use.
                    let comes = self.lately.rate().unwrap_or(0.0) * self.rest_us / 1e6;
                    let comes = path.max(comes);
                    let twice = STARTUP_WINDOW * comes;
                    match self.speed.exact_rate() {
                        Some(_) => twice.min((PROBE_GAIN * shown).max(comes)),
                        None => twice,
                    }
                } else {
                    STARTUP_WINDOW * path.max(shown)
                };
                self.startup_window
                    .min(most + queue)
                    .max(self.first_window())
            }
            Mode::Empty => self.empty_window,
            Mode::Probe => (path + queue)
                .max(self.probe_gain * path + self.crumb())
                .min(self.flight_cap * self.probe_gain),
            Mode::Drain | Mode::Hold => (path + queue).min(self.flight_cap),
            Mode::Insist => {
                let trip = self.rest_us + self.queued_us;
                let most = match self.is_stream() {
                    true => self.insist.through() * (self.rest_us + STREAM_QUEUE_US),
                    false => f64::INFINITY,
                };
                (STARTUP_WINDOW * self.insists_at() * trip).min(most) / 1e6 + self.crumb()
            }
        };
        window.max(least) as u64
    }

    /// What goes into a path of which little is known: little beside pictures,
    /// and beside sound if it is not what comes next to it.
    fn first_window(&self) -> f64 {
        let packets = match self.room.large || self.room.elsewhere > 1 {
            true => WINDOW_MIN_PACKETS,
            false => FIRST_WINDOW_PACKETS,
        };
        (packets * self.packet) as f64
    }

    /// The way there is a stream of bytes, a TCP connection.
    fn is_stream(&self) -> bool {
        self.largest > DATAGRAM_MAX
    }

    /// Whether to send no more than twice what comes through, whatever the
    /// path is known to carry.
    fn is_shut(&self) -> bool {
        self.shut || self.is_stream() && self.gives_way()
    }

    fn crumb(&self) -> f64 {
        self.packet as f64
    }

    fn pace(&self, held_back: bool) -> f64 {
        let rate = self.rate().unwrap_or(0.0);
        // What little there is to send is soon out, and has to be there soon.
        let train = match self.mode {
            _ if held_back && !self.room.large && !self.speed.is_the_paths() => {
                let first = (FIRST_WINDOW_PACKETS * self.packet) as f64 / 0.001;
                first.max(self.shown() * PUSH_GAIN)
            }
            Mode::Startup => self.shown() * PROBE_GAIN,
            Mode::Probe if held_back => self.shown() * PROBE_GAIN,
            _ if held_back => self.shown(),
            _ => 0.0,
        };
        let pace = match self.mode {
            Mode::Startup => self.startup_pace,
            Mode::Probe => rate * self.probe_gain,
            Mode::Drain => rate * self.drain_gain,
            Mode::Hold | Mode::Empty => rate,
            Mode::Insist => self.insists_at(),
        };
        // Never so slow that a packet waits a second for the one before it.
        pace.max(train).max(self.packet as f64)
    }

    /// The rate of a call that sends what it needs.
    fn insists_at(&self) -> f64 {
        let least = (WINDOW_MIN_PACKETS * self.packet) as f64 * 1e6 / self.rest_us.max(1_000.0);
        let needs = self.room.needs.unwrap_or_default();
        let pace = self.insist.pace(needs, self.room.calls, least);
        // It needs little, or nothing for the moment, and the packets of a file
        // beside it are large.
        let full = self.largest.min(PACKET_LEAST) as f64;
        pace.max(self.insist.no_more_than(full * 1e6 / CALL_PACKET_US))
    }

    /// Since when it does, if it does.
    pub(super) fn insists(&self) -> Option<Insists> {
        (self.mode == Mode::Insist).then(|| self.insist.together())
    }

    /// When it last found that this brings nothing.
    pub(super) fn in_vain_at(&self) -> u64 {
        self.insist.in_vain_at()
    }

    /// Whether a queue stands on its way.
    pub(super) fn is_queued(&self) -> bool {
        self.insist.is_queued()
    }

    /// When the next packet may go. In the past: now.
    pub(super) fn release_us(&self) -> u64 {
        // Up, not down: woken a fraction early, the caller would find nothing
        // to do and ask again.
        let whole = self.release_us as u64;
        whole + u64::from((whole as f64) < self.release_us)
    }

    /// `held_back`: as in [`Self::carries`].
    pub(super) fn on_sent(&mut self, bytes: u64, held_back: bool, now_us: u64) {
        self.round_at.get_or_insert(now_us);
        let from = self.release_us.max(now_us as f64 - CATCH_UP_US);
        self.release_us = from + bytes as f64 * 1e6 / self.pace(held_back);
    }

    /// Bytes were found lost by a timer, not an ACK.
    pub(super) fn on_lost(&mut self, bytes: u64) {
        self.round.lost += bytes;
    }

    pub(super) fn on_ack(&mut self, ack: &Acked) {
        let now = ack.now_us;
        let round = &mut self.round;
        round.acked += ack.bytes;
        round.lost += ack.lost;
        round.in_flight = round.in_flight.max(ack.in_flight);
        if let Some(trip) = ack.trip {
            self.on_trip(trip, now);
            if let (Some(came), Some(least)) = (trip.came, self.least_us) {
                let there = trip.there_us.unwrap_or(trip.rtt_us as i64);
                self.speed.on_came(came, there, least, self.packet, now);
            }
        }
        let round = &mut self.round;
        let shows = ack.gone_before >= self.cut_shows_from;
        if let Some((rate, held_back)) = ack.rate.filter(|_| shows) {
            round.rate = round.rate.max(rate);
            round.held_back |= held_back;
            // Held back, the measurement says what was offered, not what the
            // path takes: it only counts when it is higher anyway.
            if !held_back || rate > self.rates[0].max(self.rates[1]) {
                self.rates[0] = self.rates[0].max(rate);
            }
        }
        self.lately.note(ack.delivered, self.rest_us, now);
        if self.mode == Mode::Startup {
            // Up to what trains show that the path holds, four times a round
            // trip; beyond that twice.
            let holds = self.shown() * self.rest_us / 1e6;
            let more = if self.startup_window < holds && !self.is_shut() {
                3.0
            } else {
                1.0
            };
            self.startup_window += ack.bytes as f64 * more;
            // Early measurements of a round are low; they must not slow it.
            let pace = STARTUP_GAIN * self.rate().unwrap_or(0.0);
            self.startup_pace = self.startup_pace.max(pace);
        }
        if ack.delivered_before >= self.round_end {
            self.round_end = ack.delivered;
            let done = core::mem::take(&mut self.round);
            self.last = done;
            if self.gives_way() && shows && self.mode != Mode::Insist {
                // More than our own share stands in the queue: somebody more
                // important fills the path, or would if there was room.
                let queued = self.queued_us(&done) / self.queue_us;
                let short = self.room.needs.is_some_and(|needs| needs.late);
                let left = match self.room.urgent {
                    true if queued > 1.0 => YIELD,
                    true if short && self.insist.takes_turns(now) => YIELD_IN_TURN,
                    false if queued > 2.0 => YIELD_A_LITTLE,
                    _ => 1.0,
                };
                if left < 1.0 {
                    let rate = self.rate().unwrap_or(0.0);
                    let keeps = rate.min(self.room.keeps as f64);
                    self.cut((rate * left).max(keeps), ack.under_way);
                    if self.mode == Mode::Startup && self.room.urgent {
                        // The search would go on at the pace it had, and without
                        // end: after each cut what comes through looks like more.
                        self.enter(Mode::Drain, now);
                    }
                }
            }
            let began = self.round_at.replace(now).unwrap_or(now);
            let took = now.saturating_sub(began);
            self.end_round(&done, took, now);
        }
        self.step(ack.in_flight.saturating_sub(ack.bytes + ack.lost), now);
        self.resize();
    }

    fn on_trip(&mut self, trip: Trip, now: u64) {
        let rtt = trip.rtt_us.max(1);
        let there = trip.there_us.unwrap_or(rtt as i64);
        if self.min_rtt_us.is_none() {
            // The first window's pace was a guess of the round trip.
            self.startup_pace = STARTUP_GAIN * self.startup_window * 1e6 / rtt as f64;
        }
        self.min_rtt_us = Some(self.min_rtt_us.map_or(rtt, |min| min.min(rtt)));
        if self.timed != trip.there_us.is_some() {
            self.least_small_us = None;
        }
        if !trip.full {
            let least = self.least_small_us.map_or(there, |least| least.min(there));
            self.least_small_us = Some(least);
        }
        if self.full && !trip.full {
            // It took less than a full one would, so it can only show that
            // the queue is shorter than it was.
            let queued = self
                .least_us
                .map_or(0, |least| there.saturating_sub(least).max(0));
            self.queued_us += (queued as f64 - self.queued_us).min(0.0) / 8.0;
            return;
        }
        if self.full != trip.full || self.timed != trip.there_us.is_some() {
            self.full = trip.full;
            self.timed = trip.there_us.is_some();
            self.least_us = None;
            self.round.there_us = None;
            self.insist.forget_way();
        }
        // No queue is longer than the whole trip took. One of the clocks did
        // not go on, because its host slept.
        if self
            .least_us
            .is_some_and(|least| there.saturating_sub(least) > rtt as i64)
        {
            self.least_us = None;
            self.least_small_us = None;
            self.round.there_us = None;
            self.insist.forget_way();
        }
        self.insist.on_trip(there, trip.left_us, trip.of_all);
        let round = &mut self.round;
        round.rtt_us = Some(round.rtt_us.map_or(rtt, |least| least.min(rtt)));
        round.there_us = Some(round.there_us.map_or(there, |least| least.min(there)));
        let first = self.least_us.is_none();
        let least = self.least_us.map_or(there, |least| least.min(there));
        self.least_us = Some(least);
        let queued = there.saturating_sub(least) as f64;
        if queued <= SLACK_US / 2.0 {
            self.least_at = now;
        }
        let rest = (rtt as f64 - queued).max(1.0);
        self.queued_us += (queued - self.queued_us) / 8.0;
        if first || !self.timed {
            self.rest_us = rest;
        } else {
            self.rest_us += (rest - self.rest_us) / 8.0;
        }
    }

    fn enter(&mut self, mode: Mode, now: u64) {
        self.drain_gain = match self.mode {
            Mode::Startup => 1.0 / STARTUP_GAIN,
            Mode::Probe => (1.0 / self.probe_gain).min(DRAIN_GAIN),
            _ => DRAIN_GAIN,
        };
        self.mode = mode;
        self.mode_at = now;
        self.rounds_here = 0;
        match mode {
            Mode::Startup => {
                let rate = self.rate().unwrap_or(0.0);
                self.startup_window = self.on_the_path().unwrap_or(0.0);
                let first = self.first_window() * 1e6 / self.rest_us.max(1.0);
                self.startup_pace = STARTUP_GAIN * rate.max(first);
                self.best = rate;
                self.flat = 0;
                self.shut = false;
                self.cut_from = 0.0;
                // What stood in the queue lately was somebody else's.
                self.queued_us = 0.0;
            }
            Mode::Probe => {
                // A cycle that measured nothing keeps what the last one did.
                if self.rates[0] > 0.0 {
                    self.rates = [0.0, self.rates[0]];
                }
                self.rate_cap = f64::INFINITY;
                self.best = self.rates[1];
                self.flat = 0;
                // What a probe tries in vain stands in the queue. One that
                // gives way tries no more than it may leave there, to begin
                // with, unless it knows of more. The path carries at least
                // what all have, so the less of that is its own the sooner
                // the same share more of it is through.
                self.probe_gain = PROBE_GAIN;
                if self.makes_room() {
                    let all = 1.0 + self.room.others as f64 / self.best.max(1.0);
                    let more = self.queue_us / self.rest_us.max(1.0) * all;
                    self.probe_gain = 1.0 + more.clamp(PROBE_LEAST, PROBE_GAIN - 1.0);
                }
                if let Some(takes) = self.room.takes {
                    let more = takes as f64 / self.best.max(1.0);
                    self.probe_gain = self.probe_gain.max(1.0 + more).min(PUSH_GAIN);
                }
            }
            Mode::Empty => {
                self.empty_window = self.on_the_path().unwrap_or(0.0) / 2.0;
                // What the way is without a queue is not known any more: start
                // over from what this round showed, or the last one if this has
                // only just begun.
                let [this, last] = [self.round, self.last];
                self.min_rtt_us = this.rtt_us.or(last.rtt_us).or(self.min_rtt_us);
                self.least_us = this.there_us.or(last.there_us).or(self.least_us);
                self.least_small_us = None;
                self.least_at = now;
                self.least_age = (2 * self.least_age).min(LEAST_AGE_MAX_US);
            }
            Mode::Hold => {
                // xorshift64
                self.dice ^= self.dice << 13;
                self.dice ^= self.dice >> 7;
                self.dice ^= self.dice << 17;
                self.hold_rounds = 4 + (self.dice >> 32) as u32 % 5;
            }
            _ => {}
        }
    }

    fn overloaded(&self, round: &Round) -> bool {
        round.lost > LOSS_MIN_PACKETS * self.packet
            && round.loss() > LOSS_MAX + self.own_loss.min(LOSS_OWN_MAX)
    }

    /// The delay a round never went below, over what the path itself takes.
    fn queued_us(&self, round: &Round) -> f64 {
        match (round.there_us, self.least_us) {
            (Some(there), Some(least)) => there.saturating_sub(least) as f64,
            _ => 0.0,
        }
    }

    fn end_round(&mut self, round: &Round, took: u64, now: u64) {
        self.rounds_here += 1;
        let queued = self.queued_us(round);
        let overloaded = self.overloaded(round);
        if round.is_full() {
            let now = self.rates[0].max(self.rates[1]);
            let growth = match self.mode {
                Mode::Startup => STARTUP_GROWTH,
                _ => 1.0 + (self.probe_gain - 1.0) * PROBE_FOUND,
            };
            if now >= self.best * growth {
                self.best = now;
                self.flat = 0;
                // One that gives way may have been cut far below what there
                // is by now; it stops at the first sign of a queue.
                let most = if self.gives_way() {
                    PUSH_GAIN
                } else {
                    PROBE_GAIN
                };
                let more = (2.0 * self.probe_gain - 1.0).min(most);
                self.probe_gain = self.probe_gain.max(more);
            } else {
                self.flat += 1;
            }
        }
        if self.insist(round, took, now) {
            return;
        }
        if self.mode == Mode::Startup {
            // While the rate still grows, a few lost packets are the path's,
            // and many of the first ones ran into somebody else's queue.
            let little = (2 * FIRST_WINDOW_PACKETS * self.packet) as f64;
            let many = round.loss() > LOSS_STARTUP && round.in_flight as f64 > little;
            let full = overloaded && (self.flat > 0 || many);
            if full {
                self.flight_cap = (round.in_flight as f64).max(self.on_the_path().unwrap_or(0.0));
            }
            // Before a window that grows some of a round trip's packets do not
            // wait, and more of them come through than in the one before.
            let stands = self.shut && queued > self.startup_queue_us();
            let stands = stands && !self.lately.grows();
            if stands {
                self.rates[0] = self.rates[0].max(self.lately.rate().unwrap_or(0.0));
            }
            if full || stands || self.flat >= 3 {
                self.enter(Mode::Drain, now);
            }
            return;
        }
        if self.gives_way()
            && !self.room.urgent
            && queued <= self.queue_us
            && self.rate().unwrap_or(0.0) < self.cut_from * CUT_FAR
        {
            // There is room again, and with a packet now and then it would
            // take for ever to find out how much.
            self.enter(Mode::Startup, now);
            return;
        }
        if self.mode == Mode::Hold && self.rounds_here > 1 {
            let all = round.acked + round.lost;
            let weight = all as f64 / (LOSS_SAMPLE_PACKETS * self.packet) as f64;
            self.own_loss += (round.loss() - self.own_loss) * weight.min(0.25);
        }
        // Both say that more is under way than the path takes: it drops a
        // good part, or a queue twice as long as ours should be stands
        // through a whole round. What it did deliver is the better number.
        if overloaded || queued > 2.0 * self.queue_us && !self.gives_way() {
            let before = self.rate().unwrap_or(0.0);
            if round.rate > 0.0 {
                self.rate_cap = round.rate.max(before * 0.7).min(before);
            }
        }
        if overloaded {
            // Never below what the path itself holds: with that little in
            // flight nothing of ours overflows, and a path that merely loses
            // much would shrink its own measure round after round.
            let path = self.on_the_path().unwrap_or(0.0);
            self.flight_cap = (round.in_flight as f64 * 0.85).max(path);
            if self.mode == Mode::Probe {
                self.enter(Mode::Drain, now);
            }
        } else if self.mode == Mode::Probe && round.in_flight as f64 >= self.flight_cap * 0.9 {
            // As much as ever, and it went through.
            self.flight_cap *= 1.25;
        }
        if self.mode == Mode::Probe && queued > self.queue_us {
            self.enter(Mode::Drain, now);
        }
    }

    /// Whether a call sends what it needs, or did until now, whatever else a
    /// round says.
    fn insist(&mut self, round: &Round, took_us: u64, now: u64) -> bool {
        let brought = Brought {
            acked: round.acked,
            took_us,
            loss: round.loss(),
            held_back: round.held_back,
            rate: self.rate().unwrap_or(0.0),
            queue_us: self.queue_us,
            stands_us: self.queued_us,
            starts: self.mode == Mode::Startup,
            insists: self.mode == Mode::Insist,
            shown: self.speed.rate(),
        };
        let needs = self.room.needs;
        match self.insist.end_round(&brought, needs, &self.room, now) {
            Turn::MakesRoom => return false,
            Turn::Insists if brought.insists => {}
            Turn::Insists => self.enter(Mode::Insist, now),
            Turn::Starts => self.enter(Mode::Startup, now),
            Turn::GivesUp => {
                self.rates = [self.insist.came().max(1.0); 2];
                self.rate_cap = f64::INFINITY;
                self.flight_cap = f64::INFINITY;
                self.enter(Mode::Drain, now);
            }
        }
        true
    }

    /// The queue that says startup has filled the path. Above what hosts and
    /// radios add by themselves; stopping early costs little, a probe finds
    /// the rest.
    fn startup_queue_us(&self) -> f64 {
        (self.rest_us / 4.0)
            .max(STARTUP_QUEUE_MIN_US)
            .min(self.queue_us)
    }

    fn step(&mut self, in_flight: u64, now: u64) {
        let Some(path) = self.on_the_path() else {
            return;
        };
        let here = now.saturating_sub(self.mode_at);
        let turn = (self.rest_us as u64).max(STEP_MIN_US);
        match self.mode {
            Mode::Startup => {
                // As long as it sends only what there is, the queue is somebody
                // else's, and what it found is no rate to go on with.
                let waits = self.last.is_full() && self.queued_us > self.startup_queue_us();
                // In a stream it may wait for the window of that, which a
                // round trip as a whole shows (`end_round`).
                self.shut |= waits && self.is_stream();
                if waits && !self.shut {
                    // The path is full, which the last round trip as a whole
                    // does not show yet.
                    let goes = in_flight as f64 * 1e6 / (self.rest_us + self.queued_us);
                    self.rates[0] = self.rates[0].max(self.shown().min(goes));
                    self.enter(Mode::Drain, now);
                }
            }
            Mode::Drain => {
                let empty = path + self.rate().unwrap_or(0.0) * SLACK_US / 1e6 + self.crumb();
                // At three quarters of the rate a queue takes four times its
                // own length to go.
                let long = 3 * turn + 4 * self.queue_us as u64;
                if in_flight as f64 <= empty || here >= long {
                    self.enter(Mode::Hold, now);
                }
            }
            Mode::Hold => {
                let enough = if self.room.takes.is_some() {
                    self.rounds_here > 0
                } else {
                    here >= u64::from(self.hold_rounds) * turn
                };
                if enough {
                    // What a session that has little to send keeps in flight
                    // is not what stands in the way. If its call is late all
                    // the same, what it goes by may be wrong.
                    let late = self.room.needs.is_some_and(|needs| needs.late);
                    let old = now.saturating_sub(self.least_at) > self.least_age;
                    if old && (self.last.is_full() || late) {
                        self.enter(Mode::Empty, now);
                    } else {
                        self.enter(Mode::Probe, now);
                    }
                }
            }
            Mode::Probe => {
                if here >= turn && self.rounds_here >= 2 && self.flat > 0 || here >= 20 * turn {
                    self.enter(Mode::Drain, now);
                }
            }
            Mode::Empty => {
                if self.rounds_here >= 2 || here >= 4 * turn + 10_000 {
                    self.enter(Mode::Probe, now);
                }
            }
            Mode::Insist => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::bulk::trains::Trains;

    const PACKET: u64 = 1_360;
    /// The way there, and how long the path takes for a packet.
    const WAY_US: u64 = 15_000;
    const EACH_US: u64 = 250;
    /// The packets of a picture.
    const PICTURE: u64 = 24;

    /// A call that sends a picture each round trip, which is a sixth of what its
    /// path carries.
    struct Call {
        control: Control,
        trains: Trains,
        now: u64,
        /// The packets that came through.
        there: u64,
        pictures: u64,
        /// It loses a packet of each so many pictures.
        loses: u64,
    }

    impl Call {
        fn new() -> Self {
            Call {
                control: Control::new(25_000, PACKET, 1),
                trains: Trains::default(),
                now: 0,
                there: 0,
                pictures: 0,
                loses: u64::MAX,
            }
        }

        /// Send the next picture, which waits `queue_us` behind what somebody
        /// else has on the way, or what may go of it. Says how much that is.
        fn sends(&mut self, queue_us: u64) -> u64 {
            let (left, before) = (self.now, self.there);
            let packets = (self.control.window() / PACKET).min(PICTURE);
            self.trains.on_written(before, 0, left);
            self.trains.on_left(before, left);
            self.control.on_sent(packets * PACKET, true, left);
            self.pictures += 1;
            let loses = self.pictures.is_multiple_of(self.loses);
            for n in 0..packets {
                let there_us = WAY_US + queue_us + (n + 1) * EACH_US;
                let rtt_us = there_us + WAY_US;
                self.now = left + rtt_us;
                self.trains.on_arrived(before + n, PACKET);
                self.there += 1;
                let bytes = (self.there - before) * PACKET;
                self.control.on_ack(&Acked {
                    now_us: self.now,
                    trip: Some(Trip {
                        rtt_us,
                        there_us: Some(there_us as i64),
                        full: true,
                        came: self.trains.came(before + n, left),
                        left_us: left,
                        of_all: before * PACKET,
                    }),
                    rate: Some((bytes as f64 * 1e6 / rtt_us as f64, true)),
                    bytes: PACKET,
                    lost: if loses && n == 0 { PACKET } else { 0 },
                    in_flight: (packets - n) * PACKET,
                    delivered: self.there * PACKET,
                    delivered_before: before * PACKET,
                    gone_before: before * PACKET,
                    under_way: (before + packets) * PACKET,
                });
            }
            packets
        }
    }

    /// Who has less to send than the path takes never has to find out how much
    /// that is. It makes room all the same when something more important is short,
    /// until hardly anything is left of it, and tries for more now and then.
    #[test]
    fn who_still_looks_for_its_rate_makes_room_as_well() {
        for (elsewhere, urgent) in [(0, false), (1, false), (1, true)] {
            let mut call = Call::new();
            let alone = [(); 10].map(|()| call.sends(0));
            assert_eq!(alone[1..], [PICTURE; 9]);
            assert_eq!(call.control.mode, Mode::Startup);
            let room = Room {
                elsewhere,
                urgent,
                ..Room::default()
            };
            call.control.make_room(room, call.there * PACKET, call.now);
            let mut tries = false;
            let sends = [(); 10].map(|()| {
                let sends = call.sends(20_000);
                tries |= call.control.mode == Mode::Probe;
                sends
            });
            let left = if urgent { WINDOW_MIN_PACKETS } else { PICTURE };
            assert_eq!(sends[9], left, "{elsewhere}, {urgent}: {sends:?}");
            assert_eq!(tries, urgent, "{elsewhere}, {urgent}");
        }
    }

    /// What is as important as what the others lack stays.
    #[test]
    fn who_makes_room_keeps_what_is_as_important() {
        for (keeps, rate) in [(0, 13_532), (300_000, 300_000), (10_000_000, 906_666)] {
            let mut call = Call::new();
            (0..10).for_each(|_| _ = call.sends(0));
            let room = Room {
                elsewhere: 1,
                urgent: true,
                keeps,
                ..Room::default()
            };
            call.control.make_room(room, call.there * PACKET, call.now);
            (0..30).for_each(|_| _ = call.sends(20_000));
            let found = call.control.rate().map(|rate| rate as u64);
            assert_eq!(found, Some(rate), "{keeps}");
        }
    }

    /// Where the connections take turns no queue stands, and some packets are lost. Who
    /// is short there as something more important is sends a fifth less each round.
    #[test]
    fn who_is_short_and_takes_turns_makes_room() {
        for (loses, late, urgent, left) in [
            (3, true, true, WINDOW_MIN_PACKETS),
            (3, false, true, PICTURE),
            (3, true, false, PICTURE),
            (u64::MAX, true, true, PICTURE),
        ] {
            let mut call = Call::new();
            (0..10).for_each(|_| _ = call.sends(0));
            let needs = Needs {
                rate: 300_000,
                waits: 100_000,
                late,
                beside: false,
            };
            let room = Room {
                elsewhere: 1,
                urgent,
                needs: Some(needs),
                ..Room::default()
            };
            call.control.make_room(room, call.there * PACKET, call.now);
            call.loses = loses;
            let sends = [(); 30].map(|()| call.sends(0));
            let case = alloc::format!("{loses}, {late}, {urgent}: {sends:?}");
            assert_eq!(sends[29], left, "{case}");
            let on_its_way = sends.iter().filter(|n| (left + 1..PICTURE).contains(n));
            let rounds = if left < PICTURE { 8 } else { 0 };
            assert_eq!(on_its_way.count(), rounds, "{case}");
        }
    }
}
