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
/// With so little left of its rate it starts over when there is room again.
const CUT_FAR: f64 = 0.125;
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
const WINDOW_MIN_PACKETS: u64 = 4;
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
}

/// The rate model of one session on one path.
#[derive(Debug, Clone)]
pub(super) struct Control {
    /// The delay the session may add when nothing more important is about, and
    /// what it may now ([`Self::make_room`]).
    full_queue_us: f64,
    queue_us: f64,
    room: Room,
    packet: u64,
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
    round_end: u64,
    rounds_here: u32,
    hold_rounds: u32,
    /// Whether the last round was measured while there was more to send. If
    /// not, the rate may say how much there was, and the path carry any amount
    /// more.
    filled: bool,
    /// The best rate before the running round, and how many rounds it stood.
    best: f64,
    flat: u32,
    startup_window: f64,
    startup_pace: f64,
    empty_window: f64,
    release_us: f64,
    dice: u64,
}

impl Control {
    /// `queue_us`: the delay this session may add to its path. `packet`: the
    /// size of a full packet. `dice` seeds the spacing of the probes, so that
    /// sessions sharing a path do not probe together.
    pub(super) fn new(queue_us: u64, packet: u64, dice: u64) -> Self {
        let packet = packet.max(1);
        Control {
            full_queue_us: queue_us.max(1_000) as f64,
            queue_us: queue_us.max(1_000) as f64,
            room: Room::default(),
            packet,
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
            least_at: 0,
            least_age: LEAST_AGE_MIN_US,
            timed: false,
            full: false,
            queued_us: 0.0,
            rest_us: 0.0,
            speed: Speed::default(),
            round: Round::default(),
            round_end: 0,
            rounds_here: 0,
            hold_rounds: 6,
            filled: false,
            best: 0.0,
            flat: 0,
            startup_window: (FIRST_WINDOW_PACKETS * packet) as f64,
            // Nothing measured: the first window goes out as over a short
            // round trip.
            startup_pace: (FIRST_WINDOW_PACKETS * packet) as f64 / 0.001,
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
        if !room.large && before.large && self.min_rtt_us.is_some() {
            // The path is ours again, and what it carries is not known.
            self.enter(Mode::Startup, now_us);
        } else if room.large && !before.large {
            // Half of the path is free a round trip from now, before the
            // other has found out how much there is. What it leaves is soon
            // found again. One that does not fill the path may have less than
            // that anyway, and has if not even its trains show how much it is.
            let shown = self.speed.rate();
            if let Some(rate) = self.rate().filter(|_| self.filled || shown > 0.0) {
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

    /// The queue on the way there, as the last few answers show it.
    pub(super) fn queue_now_us(&self) -> u64 {
        self.queued_us as u64
    }

    #[cfg(test)]
    pub(super) fn describe(&self) -> alloc::string::String {
        alloc::format!(
            "{:?} best {:.0} cap {:.0} own {:.3} flat {} flight_cap {:.0}K",
            self.mode,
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
            Mode::Startup => self
                .startup_window
                .min(STARTUP_WINDOW * path.max(self.shown() * self.rest_us / 1e6) + queue)
                .max(self.first_window()),
            Mode::Empty => self.empty_window,
            Mode::Probe => (path + queue)
                .max(self.probe_gain * path + self.crumb())
                .min(self.flight_cap * self.probe_gain),
            Mode::Drain | Mode::Hold => (path + queue).min(self.flight_cap),
        };
        window.max(least) as u64
    }

    /// What goes into a path of which little is known.
    fn first_window(&self) -> f64 {
        let packets = match self.gives_way() {
            true => WINDOW_MIN_PACKETS,
            false => FIRST_WINDOW_PACKETS,
        };
        (packets * self.packet) as f64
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
        };
        // Never so slow that a packet waits a second for the one before it.
        pace.max(train).max(self.packet as f64)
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
        if self.mode == Mode::Startup {
            // Up to what trains show that the path holds, four times a round
            // trip; beyond that twice.
            let holds = self.shown() * self.rest_us / 1e6;
            let more = if self.startup_window < holds {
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
            if self.gives_way() && shows {
                // More than our own share stands in the queue: somebody more
                // important fills the path, or would if there was room.
                let queued = self.queued_us(&done) / self.queue_us;
                let left = match self.room.urgent {
                    true if queued > 1.0 => YIELD,
                    false if queued > 2.0 => YIELD_A_LITTLE,
                    _ => 1.0,
                };
                if left < 1.0 {
                    let rate = self.rate().unwrap_or(0.0);
                    self.cut(rate * left, ack.under_way);
                }
            }
            self.end_round(&done, now);
        }
        self.step(ack.in_flight.saturating_sub(ack.bytes + ack.lost), now);
    }

    fn on_trip(&mut self, trip: Trip, now: u64) {
        let rtt = trip.rtt_us.max(1);
        let there = trip.there_us.unwrap_or(rtt as i64);
        if self.min_rtt_us.is_none() {
            // The first window's pace was a guess of the round trip.
            self.startup_pace = STARTUP_GAIN * self.startup_window * 1e6 / rtt as f64;
        }
        self.min_rtt_us = Some(self.min_rtt_us.map_or(rtt, |min| min.min(rtt)));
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
        }
        // No queue is longer than the whole trip took. One of the clocks did
        // not go on, because its host slept.
        if self
            .least_us
            .is_some_and(|least| there.saturating_sub(least) > rtt as i64)
        {
            self.least_us = None;
            self.round.there_us = None;
        }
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
                // over from what the last round showed.
                self.min_rtt_us = self.round.rtt_us.or(self.min_rtt_us);
                self.least_us = self.round.there_us.or(self.least_us);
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

    fn end_round(&mut self, round: &Round, now: u64) {
        self.rounds_here += 1;
        let queued = self.queued_us(round);
        let overloaded = self.overloaded(round);
        // A round that measured nothing does not say that nothing grew.
        self.filled = !round.held_back && round.rate > 0.0;
        if self.filled {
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
        if self.mode == Mode::Startup {
            // While the rate still grows, a few lost packets are the path's,
            // and many of the first ones ran into somebody else's queue.
            let little = (2 * FIRST_WINDOW_PACKETS * self.packet) as f64;
            let many = round.loss() > LOSS_STARTUP && round.in_flight as f64 > little;
            let full = overloaded && (self.flat > 0 || many);
            if full {
                self.flight_cap = (round.in_flight as f64).max(self.on_the_path().unwrap_or(0.0));
            }
            if full || self.flat >= 3 {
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
                if self.filled && self.queued_us > self.startup_queue_us() {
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
                    // is not what stands in the way.
                    let old = now.saturating_sub(self.least_at) > self.least_age;
                    if old && self.filled {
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
        }
    }
}
