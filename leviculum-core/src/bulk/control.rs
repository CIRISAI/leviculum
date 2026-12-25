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
/// What may be in flight during startup, against what the path held a round
/// trip ago.
const STARTUP_WINDOW: f64 = 2.0;
/// Startup ends when the rate has not grown by this much for three rounds.
const STARTUP_GROWTH: f64 = 1.25;
const STARTUP_QUEUE_MIN_US: f64 = 5_000.0;
/// A probe goes on for as long as every round finds this much more.
const PROBE_GROWTH: f64 = 1.1;
/// How long a round-trip minimum is believed before it is measured anew.
const MIN_RTT_AGE_US: u64 = 10_000_000;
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

/// What one ACK said.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Acked {
    pub(super) now_us: u64,
    /// A round-trip measurement, its reported delay taken off.
    pub(super) rtt_us: Option<u64>,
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
}

/// What one round trip brought together.
#[derive(Debug, Default, Clone, Copy)]
struct Round {
    acked: u64,
    lost: u64,
    in_flight: u64,
    rate: f64,
    rtt_us: Option<u64>,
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
    queue_us: f64,
    packet: u64,
    mode: Mode,
    mode_at: u64,
    /// The highest delivery rate of this probe cycle and the one before.
    rates: [f64; 2],
    /// A lower rate an overloaded round forced, until the next probe.
    rate_cap: f64,
    /// Bytes in flight that a round overflowed at; probes grow it back.
    flight_cap: f64,
    /// The share of packets the path loses by itself.
    own_loss: f64,
    drain_gain: f64,
    min_rtt_us: Option<u64>,
    min_rtt_at: u64,
    /// The round trip as the last few answers show it.
    rtt_us: f64,
    round: Round,
    round_end: u64,
    rounds_here: u32,
    hold_rounds: u32,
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
            queue_us: queue_us.max(1_000) as f64,
            packet,
            mode: Mode::Startup,
            mode_at: 0,
            rates: [0.0; 2],
            rate_cap: f64::INFINITY,
            flight_cap: f64::INFINITY,
            own_loss: 0.0,
            drain_gain: DRAIN_GAIN,
            min_rtt_us: None,
            min_rtt_at: 0,
            rtt_us: 0.0,
            round: Round::default(),
            round_end: 0,
            rounds_here: 0,
            hold_rounds: 6,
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
        let mut fresh = Control::new(self.queue_us as u64, packet, self.dice);
        fresh.round_end = self.round_end;
        fresh.mode_at = now_us;
        *self = fresh;
    }

    /// The rate the path is believed to carry, once one was measured.
    pub(super) fn rate(&self) -> Option<f64> {
        let rate = self.rates[0].max(self.rates[1]);
        (rate > 0.0).then(|| rate.min(self.rate_cap))
    }

    pub(super) fn min_rtt_us(&self) -> Option<u64> {
        self.min_rtt_us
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

    /// Bytes the path itself holds.
    fn on_the_path(&self) -> Option<f64> {
        Some(self.rate()? * self.min_rtt_us? as f64 / 1e6)
    }

    /// Bytes that may be in flight.
    pub(super) fn window(&self) -> u64 {
        let least = (WINDOW_MIN_PACKETS * self.packet) as f64;
        let (Some(rate), Some(path)) = (self.rate(), self.on_the_path()) else {
            return self.startup_window as u64;
        };
        // The additive share keeps a small flow from starving beside a big one.
        let queue = rate * self.queue_us / 1e6 + self.crumb();
        let window = match self.mode {
            Mode::Startup => self
                .startup_window
                .min(STARTUP_WINDOW * path + queue)
                .max((FIRST_WINDOW_PACKETS * self.packet) as f64),
            Mode::Empty => self.empty_window,
            Mode::Probe => (path + queue)
                .max(PROBE_GAIN * path + self.crumb())
                .min(self.flight_cap * PROBE_GAIN),
            Mode::Drain | Mode::Hold => (path + queue).min(self.flight_cap),
        };
        window.max(least) as u64
    }

    /// Two packets: what one answer is given for.
    fn crumb(&self) -> f64 {
        (2 * self.packet) as f64
    }

    fn pace(&self) -> f64 {
        let rate = self.rate().unwrap_or(0.0);
        let pace = match self.mode {
            Mode::Startup => self.startup_pace,
            Mode::Probe => rate * PROBE_GAIN,
            Mode::Drain => rate * self.drain_gain,
            Mode::Hold | Mode::Empty => rate,
        };
        // Never so slow that a packet waits a second for the one before it.
        pace.max(self.packet as f64)
    }

    /// When the next packet may go. In the past: now.
    pub(super) fn release_us(&self) -> u64 {
        // Up, not down: woken a fraction early, the caller would find nothing
        // to do and ask again.
        let whole = self.release_us as u64;
        whole + u64::from((whole as f64) < self.release_us)
    }

    pub(super) fn on_sent(&mut self, bytes: u64, now_us: u64) {
        let from = self.release_us.max(now_us as f64 - CATCH_UP_US);
        self.release_us = from + bytes as f64 * 1e6 / self.pace();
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
        if let Some(rtt) = ack.rtt_us {
            round.rtt_us = Some(round.rtt_us.map_or(rtt, |r| r.min(rtt)));
            if self.min_rtt_us.is_none() {
                // The first window's pace was a guess of the round trip.
                self.startup_pace = STARTUP_GAIN * self.startup_window * 1e6 / rtt.max(1) as f64;
                self.rtt_us = rtt as f64;
            }
            self.rtt_us += (rtt as f64 - self.rtt_us) / 8.0;
            if self.min_rtt_us.is_none_or(|min| rtt <= min) {
                self.min_rtt_us = Some(rtt.max(1));
                self.min_rtt_at = now;
            }
        }
        if let Some((rate, held_back)) = ack.rate {
            round.rate = round.rate.max(rate);
            round.held_back |= held_back;
            // Held back, the measurement says what was offered, not what the
            // path takes: it only counts when it is higher anyway.
            if !held_back || rate > self.rates[0].max(self.rates[1]) {
                self.rates[0] = self.rates[0].max(rate);
            }
        }
        if self.mode == Mode::Startup {
            self.startup_window += ack.bytes as f64;
            // Early measurements of a round are low; they must not slow it.
            let pace = STARTUP_GAIN * self.rate().unwrap_or(0.0);
            self.startup_pace = self.startup_pace.max(pace);
        }
        if ack.delivered_before >= self.round_end {
            self.round_end = ack.delivered;
            let done = core::mem::take(&mut self.round);
            self.end_round(&done, now);
        }
        self.step(ack.in_flight.saturating_sub(ack.bytes + ack.lost), now);
    }

    fn enter(&mut self, mode: Mode, now: u64) {
        self.drain_gain = match self.mode {
            Mode::Startup => 1.0 / STARTUP_GAIN,
            _ => DRAIN_GAIN,
        };
        self.mode = mode;
        self.mode_at = now;
        self.rounds_here = 0;
        match mode {
            Mode::Probe => {
                // A cycle that measured nothing keeps what the last one did.
                if self.rates[0] > 0.0 {
                    self.rates = [0.0, self.rates[0]];
                }
                self.rate_cap = f64::INFINITY;
                self.best = self.rates[1];
                self.flat = 0;
            }
            Mode::Empty => {
                self.empty_window = self.on_the_path().unwrap_or(0.0) / 2.0;
                // What the round trip is without a queue is not known any
                // more: start over from what the last round showed.
                self.min_rtt_us = self.round.rtt_us.or(self.min_rtt_us);
                self.min_rtt_at = now;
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
        match (round.rtt_us, self.min_rtt_us) {
            (Some(rtt), Some(min)) => rtt.saturating_sub(min) as f64,
            _ => 0.0,
        }
    }

    fn end_round(&mut self, round: &Round, now: u64) {
        self.rounds_here += 1;
        let queued = self.queued_us(round);
        let overloaded = self.overloaded(round);
        if !round.held_back {
            let now = self.rates[0].max(self.rates[1]);
            let growth = match self.mode {
                Mode::Startup => STARTUP_GROWTH,
                _ => PROBE_GROWTH,
            };
            if now >= self.best * growth {
                self.best = now;
                self.flat = 0;
            } else {
                self.flat += 1;
            }
        }
        if self.mode == Mode::Startup {
            // While the rate still grows, a few lost packets are the path's.
            let full = overloaded && (self.flat > 0 || round.loss() > LOSS_STARTUP);
            if full {
                self.flight_cap = (round.in_flight as f64).max(self.on_the_path().unwrap_or(0.0));
            }
            if full || self.flat >= 3 {
                self.enter(Mode::Drain, now);
            }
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
        if overloaded || queued > 2.0 * self.queue_us {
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
    fn startup_queue_us(&self, min_rtt: u64) -> f64 {
        (min_rtt as f64 / 4.0)
            .max(STARTUP_QUEUE_MIN_US)
            .min(self.queue_us)
    }

    fn step(&mut self, in_flight: u64, now: u64) {
        let (Some(path), Some(rtt)) = (self.on_the_path(), self.min_rtt_us) else {
            return;
        };
        let here = now.saturating_sub(self.mode_at);
        let turn = rtt.max(STEP_MIN_US);
        match self.mode {
            Mode::Startup => {
                if self.rtt_us > rtt as f64 + self.startup_queue_us(rtt) {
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
                if here >= u64::from(self.hold_rounds) * turn {
                    if now.saturating_sub(self.min_rtt_at) > MIN_RTT_AGE_US {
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
                if here >= turn + 10_000 && self.rounds_here >= 2 || here >= 4 * turn + 10_000 {
                    self.enter(Mode::Probe, now);
                }
            }
        }
    }
}
