//! What a node's own uplink takes, from what its sessions see.
//!
//! What waits at home goes by its importance. What waits in the router behind
//! it goes in the order in which it came. So a node wants to send no faster
//! than the uplink takes, and nobody tells it how fast that is.
//!
//! But each session knows how long each of its packets stood in queues on the
//! way, and the node how much went out before each, in all. Packets to several
//! peers that stood in one queue at the same time stood at the uplink, and all of
//! them together say how much it takes, and which part of that the node has
//! (`fit.rs`). Where they say it for certain, that holds. Else the node goes by
//! what came through lately, so many bytes in so much time. None that left later
//! was through before, so what one of them waited longer than that, it waited
//! elsewhere.
//!
//! From then on the node sends a little less than that, and tries every now
//! and then with some packets at a higher rate whether it takes more.
//!
//! When a queue lets less through than that, the uplink has become slower, or
//! others send through it as well. To them the node must not give way: whatever
//! it leaves they take, and a call beside a large upload would starve. If the
//! packets together do not say who it is, a burst shows it, some packets that go
//! at once. Between those that the node sends one by one the packets of others
//! come in, and not between these. So if a burst comes through much faster than
//! the rest did, others are there, and as fast as it came is what the uplink
//! takes.

mod fit;

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;
use fit::Fit;

/// Of what is older nothing is concluded.
const LATELY_US: u64 = 100_000;
/// While there is no limit it takes more to know how high it has to be: so much
/// time in which the uplink had something to do, of the last so much.
const FIRST_US: u64 = 500_000;
const BUSY_US: u64 = 100_000;
/// When a packet was through is known no better than this.
const BLUR_US: u64 = 300;
/// One stood in the common queue alone if it was no later than so much.
const ALONE_US: u64 = 1_000;
/// A queue this long is one, and what a packet takes comes on top: a large one,
/// if the node sent such lately.
const QUEUE_US: u64 = 2_000;
const PACKET: f64 = 1_500.0;
const PACKETS: f64 = 100.0;
/// One that is so many times as long comes from more than some packets that
/// were sent too fast.
const DEEP: u64 = 3;
/// It does if the node sent nearly as much meanwhile as it may.
const NEARLY: f64 = 0.8;
/// What a queue lets through is measured over this long, and no less than that,
/// with so many packets.
const MEASURED_US: u64 = 50_000;
const LEAST_US: u64 = 10_000;
const LEAST_PACKETS: usize = 5;
/// How fast that was shows only if they were through at so many moments.
const LEAST_STEPS: usize = 4;
/// A queue stands if nobody was through without it for so long.
const STANDS_US: u64 = 50_000;

/// The one that may stay at the uplink, and how much time it may take until
/// it is no longer than that.
const REST_US: f64 = 1_000.0;
const DRAIN_US: f64 = 50_000.0;
/// How much of what the uplink takes is used, and at the least while a queue
/// there is to go.
const USED: f64 = 0.98;
const LEAST: f64 = 0.7;
/// Whether it takes more is tried with some packets at a higher rate: by so
/// much, and until that makes a queue half as long again as can be seen if it
/// does not.
const MORE: f64 = 0.5;
const TRIED: f64 = 1.5;
/// It takes this long at the most.
const TRIAL_MAX_US: u64 = 50_000;
/// It does if so much more was through.
const IS_MORE: f64 = 1.02;
/// How long nothing is tried after it was in vain, at first and at most.
const PAUSE_US: u64 = 200_000;
const PAUSE_MAX_US: u64 = 1_600_000;
/// What a session said of its way without a queue holds for this long, or up to
/// twice as long. By then a queue is gone in which it started over, and if that
/// was none and the way has become longer, there is a limit again before long.
const LEAST_AGE_US: u64 = 1_000_000;
/// How often what came is looked at.
const LOOK_US: u64 = 10_000;
/// Who fills a queue is asked if it lets less through than so much of what the
/// uplink takes.
const LOWER: f64 = 0.95;
/// Or if it does not show what it lets through, for that is too little, and it is
/// there for so long though the node sends less. A limit that is far too low would
/// never be found out otherwise.
const STAYS_US: u64 = 300_000;

/// What all packets together say of the uplink they say of so much time. If they
/// say that nobody else sends through it, nobody does for so long, unless that
/// shows.
const TOLD_US: u64 = 300_000;
const NOBODY_US: u64 = 2_000_000;
/// Others may look like nobody for a moment. So if it takes less than this of what
/// it did, that is certain when it still does after so long.
const AS_MUCH: f64 = 0.97;
const STILL_US: u64 = 100_000;

/// A burst is sent so many times as fast as the rest, takes the uplink so long,
/// and is over by then if the node has too little for it.
const BURST: f64 = 20.0;
const BURST_US: f64 = 12_000.0;
const BURST_MAX_US: u64 = 25_000;
/// Others are there if it came through so many times as fast as the rest. If they
/// send less than that, a call that needs nearly all of it lacks room.
const OTHERS: f64 = 1.08;
/// If it came clearly slower than what was sent right before it, it waited
/// somewhere else, as in a TCP connection.
const LOWEST: f64 = 0.8;
/// Before it the queue may get shorter, down to this, for so long: it makes that
/// longer again.
const SHORT_US: f64 = 5_000.0;
const WAIT_US: u64 = 60_000;
/// So long the node sends less while it is not known who that is, and so long it
/// waits for the answer. If there is none it asks again after a moment.
const DOUBT_US: u64 = 250_000;
const ANSWER_MAX_US: u64 = 500_000;
const NOT_KNOWN_US: u64 = 100_000;

/// Of those that were to go at once only they count that left at least so many
/// times as fast as the rest, and only if they tell of so much time.
const FASTER: f64 = 4.0;
const TELLS_US: u64 = 3_000;

/// How fast the rest came is what came through in so much time right before the
/// burst, for what others send varies.
const RIGHT_BEFORE_US: u64 = 30_000;
/// If it came so many times as fast as the uplink is known to take, that has to
/// show a second time: packets that were lost look like that. If nobody else seems
/// to be there and it was slower than [`LOWER`] allows, it has to as well, for a
/// TCP connection lets a burst wait at times.
const NEW: f64 = 1.15;
/// If others were there it is asked again after this. The node sends no less for
/// that, for they are most likely still there, up to twice as long.
const AGAIN_US: u64 = 2_000_000;
/// Something of a call lacks room if it has waited for so long.
const CALLS_WAIT_US: u64 = 30_000;
/// They are gone if there was no queue for so long, and as good as gone if as
/// much came through as the uplink takes, or nearly, for so long.
const GONE_US: u64 = 200_000;
const OVERALL_US: u64 = 300_000;
/// A limit that held up nothing for so long is none.
const IDLE_US: u64 = 3_000_000;
/// An uplink that takes this much needs none, 2 Gbit/s, and what comes through
/// is looked at again after so long.
const PLENTY: f64 = 250_000_000.0;
const PLENTY_US: u64 = 5_000_000;
const SAMPLES_MAX: usize = 512;

/// What a session learned of one of its packets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Through {
    /// When it left the node.
    pub left_us: u64,
    /// How much of the node's went out before it, in all.
    pub before: u64,
    /// How long it was on its way to the peer, by the clocks of both, so that
    /// how much those differ is part of it.
    pub there_us: i64,
    /// The same for one like it that stood in no queue, as far as the session
    /// knows by now. It starts over when it has seen none for a while.
    pub least_us: i64,
    /// Whether it was a full one. Others take less time.
    pub full: bool,
}

#[derive(Debug, Clone, Copy)]
struct Sample {
    who: u64,
    session: u64,
    /// When that was learned.
    at: u64,
    packet: Through,
}

/// How long a session's packets take on their way without a queue, as it said
/// in the last while and in the one before that.
#[derive(Debug, Clone, Copy)]
struct Least {
    since: u64,
    lately: i64,
    before: i64,
    /// Whether it knows. One that began in a queue, or started over there, takes
    /// that for a part of its way, and would say that nobody waits.
    knows: bool,
}

impl Least {
    fn new(least_us: i64, stands: bool, now_us: u64) -> Self {
        Least {
            since: now_us,
            lately: least_us,
            before: least_us,
            knows: !stands,
        }
    }

    /// The session says this now, and there is a queue if it `stands`.
    fn says(self, least_us: i64, stands: bool, now_us: u64) -> Self {
        if now_us <= self.since + LEAST_AGE_US {
            return Least {
                lately: self.lately.min(least_us),
                ..self
            };
        }
        let least = self.lately.min(self.before);
        let longer = least_us > least.saturating_add(QUEUE_US as i64);
        Least {
            since: now_us,
            lately: least_us,
            before: self.lately,
            knows: self.knows && !(longer && stands),
        }
    }
}

/// One of the packets that came through lately, in the order in which they
/// left.
#[derive(Debug, Clone, Copy)]
struct InLine {
    who: u64,
    left: u64,
    before: u64,
    /// When it was through the uplink at the latest.
    through: u64,
    /// Whether it was held up nowhere else.
    alone: bool,
}

/// What else the node has to send while something leaves.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Waits {
    Nothing,
    /// Files and the like.
    Files,
    /// Something of a call.
    Calls,
}

/// Whether the uplink takes more.
#[derive(Debug, Clone, Copy)]
enum Try {
    /// That is not tried before this.
    Pause { until: u64 },
    /// It is, until so many more bytes would be too many for it if it does not,
    /// and what it takes meanwhile.
    On(Trial, f64),
    /// It was.
    Over(Trial),
}

#[derive(Debug, Clone, Copy)]
struct Trial {
    /// When it began, and what the node had sent in all until then.
    since: u64,
    before: u64,
    /// The same of its end.
    until: u64,
    after: u64,
}

/// The uplink of one node.
#[derive(Debug)]
pub struct Uplink {
    samples: VecDeque<Sample>,
    /// By the session, and whether that is for full packets.
    least: BTreeMap<(u64, bool), Least>,
    /// What the node has sent in all, and the size of a large packet.
    sent: u64,
    packet: f64,
    /// The newest packet that came through and was held up nowhere else: when it
    /// left, what the node had sent before it, and how long it stood in the
    /// queue.
    newest: (u64, u64, u64),
    /// How much it takes, bytes a second, if that is known, and since when no
    /// more is sent.
    takes: Option<f64>,
    since: u64,
    /// How much it took when that was last certain: a queue that lets through
    /// clearly less says that it has become slower, or that others are there. 0:
    /// the limit is what came through a queue that may be that of others.
    sure: f64,
    /// The last burst said that it takes this, and that is clearly more.
    heard: Option<f64>,
    /// How many times as long as usual the next one is: twice as long as one that
    /// was through in no time, as they all are if the limit is far too low.
    longer: u32,
    /// Since when something of a call waits, if it does.
    calls_wait: Option<u64>,
    /// Since when there is a queue, if there is one, when one was last there, and
    /// what it lets through.
    stands: Option<u64>,
    seen: u64,
    lets: f64,
    /// How long the uplink pauses at times.
    pauses: u64,
    whose: Whose,
    /// Others are there most likely, until then, or nobody is.
    others_until: u64,
    nobody_until: u64,
    /// Since when it takes less than was certain, if it does.
    less: Option<u64>,
    trying: Try,
    /// How long the last pause was. 0: it took more when that was last tried.
    pause: u64,
    /// Nothing is looked at before this.
    rests_until: u64,
    look_at: u64,
    /// When the limit last held something up.
    held_up_at: u64,
}

impl Default for Uplink {
    fn default() -> Self {
        Uplink {
            samples: VecDeque::new(),
            least: BTreeMap::new(),
            sent: 0,
            packet: PACKET,
            newest: (0, 0, 0),
            takes: None,
            since: 0,
            sure: 0.0,
            heard: None,
            longer: 1,
            calls_wait: None,
            stands: None,
            seen: 0,
            lets: f64::MAX,
            pauses: 0,
            whose: Whose::Own,
            others_until: 0,
            nobody_until: 0,
            less: None,
            trying: Try::Pause { until: 0 },
            pause: 0,
            rests_until: 0,
            look_at: 0,
            held_up_at: 0,
        }
    }
}

/// Who fills the queue at the uplink.
#[derive(Debug, Clone, Copy)]
enum Whose {
    /// The node, or there is none.
    Own,
    /// That is asked since then with a burst. What was sent before came through
    /// at `rate`. The node sends less than that for a while, unless they are
    /// others `most likely`. `was_gone`: there was no queue for a moment.
    Unknown {
        rate: f64,
        since: u64,
        most_likely: bool,
        was_gone: bool,
    },
    /// Somebody else as well, and less from the node would not shorten it. When to
    /// ask again.
    Others { ask_at: u64 },
}

/// The queue in which packets to several peers stood lately.
#[derive(Debug, Default, Clone, Copy)]
struct Queue {
    /// How long it was at the most. 0: there was none that they had in common.
    most: u64,
    /// What it let through in the end, bytes a second, and what was sent then.
    /// 0: that took no time.
    rate: f64,
    sent: f64,
    /// How long it was at the least in the end, if several were there then.
    stands: Option<u64>,
    /// How long nothing was let through at times though something waited, as a
    /// radio does that hands over what it has every so often.
    pauses: u64,
}

impl Uplink {
    /// The node sends `bytes`, and so many are on the line in all `before` them:
    /// that may be fewer than a moment ago, if some of those turn out to be held
    /// back by the system. `waits`: what else has to wait for them.
    pub fn on_sent(&mut self, before: u64, bytes: usize, waits: Waits, now_us: u64) {
        self.sent = before + bytes as u64;
        self.packet = (self.packet * (1.0 - 1.0 / PACKETS)).max(bytes as f64);
        self.calls_wait = match waits {
            Waits::Calls => self.calls_wait.or(Some(now_us)),
            _ => None,
        };
        let Some(takes) = self.takes else {
            return;
        };
        let waits = waits != Waits::Nothing;
        if waits {
            self.held_up_at = now_us;
        }
        let (rate, queue_us, may) = match self.whose {
            Whose::Unknown {
                rate,
                since,
                most_likely,
                ..
            } => {
                let short = self.queue_now(rate, now_us) <= SHORT_US;
                let may = !self.gathers() && (most_likely || short);
                let may = may || now_us >= since + WAIT_US;
                (rate, BURST_US * f64::from(self.longer), may)
            }
            _ => {
                let short = self.queue_now(takes, now_us) <= REST_US;
                (takes, TRIED * self.least(takes) as f64, short)
            }
        };
        // While something of a call waits it is tried again after a short pause.
        let sooner = match self.a_call_lacks_room(now_us) {
            true => self.pause.saturating_sub(PAUSE_US),
            false => 0,
        };
        match &mut self.trying {
            Try::Pause { until } if waits && may && now_us + sooner >= *until => {
                let trial = Trial {
                    since: now_us,
                    before,
                    until: now_us,
                    after: before,
                };
                self.trying = Try::On(trial, rate * queue_us / 1e6 - bytes as f64);
            }
            Try::On(trial, rest) => {
                let went = rate * now_us.saturating_sub(trial.since) as f64 / 1e6;
                *rest -= bytes as f64;
                if *rest + went <= 0.0 {
                    (trial.until, trial.after) = (now_us, before);
                    self.trying = Try::Over(*trial);
                }
            }
            _ => {}
        }
    }

    /// The packets of `session` to `who` show this. Several sessions with the
    /// same peer tell of the same way.
    pub fn on_through(&mut self, who: u64, session: u64, packet: Through, now_us: u64) {
        let stands = self.stands.is_some();
        let least = self.least.entry((session, packet.full));
        let least = least.or_insert(Least::new(packet.least_us, stands, now_us));
        *least = least.says(packet.least_us, stands, now_us);
        let least_us = least.lately.min(least.before);
        let packet = Through { least_us, ..packet };
        if now_us < self.rests_until {
            return;
        }
        if self.samples.len() == SAMPLES_MAX && self.takes.is_none() {
            // Without a limit it matters more how far back they go than how
            // many there are: every other one of a session does.
            let mut stays = BTreeMap::new();
            self.samples.retain(|s| {
                let stays = stays.entry(s.session).or_insert(false);
                *stays = !*stays;
                *stays
            });
        }
        if self.samples.len() == SAMPLES_MAX {
            self.samples.pop_front();
        }
        self.samples.push_back(Sample {
            who,
            session,
            at: now_us,
            packet,
        });
        if now_us >= self.look_at {
            self.look_at = now_us + LOOK_US;
            self.least
                .retain(|_, least| now_us <= least.since + 2 * LEAST_AGE_US);
            self.look(now_us);
        }
    }

    /// What the node may send, bytes a second. `None`: as much as it has.
    pub fn limit(&mut self, now_us: u64) -> Option<f64> {
        if self.takes.is_some() && now_us > self.held_up_at.max(self.since) + IDLE_US {
            self.takes = None;
        }
        let takes = self.takes?;
        let asks = matches!(self.whose, Whose::Unknown { .. });
        if let Try::On(mut trial, _) = self.trying {
            let most = if asks { BURST_MAX_US } else { TRIAL_MAX_US };
            if now_us > trial.since + most {
                // The node has less to send than would show more than that.
                (trial.until, trial.after) = (now_us, self.sent);
                self.trying = Try::Over(trial);
            }
        }
        let shorter = |rate: f64| {
            let over = (self.queue_now(rate, now_us) - REST_US).max(0.0);
            rate * (USED - over / DRAIN_US).max(LEAST)
        };
        Some(match (self.trying, self.whose) {
            (Try::Pause { .. }, _) if asks && self.gathers() => takes * LEAST,
            (Try::On(..), _) if asks => takes * BURST,
            (Try::On(..), _) => takes * (1.0 + MORE),
            (_, Whose::Own) => shorter(takes),
            (
                _,
                Whose::Unknown {
                    rate,
                    since,
                    most_likely: false,
                    ..
                },
            ) if now_us < since + DOUBT_US => shorter(rate),
            _ => takes * USED,
        })
    }

    /// The same but for the moments in which more is tried or a queue has to go.
    pub fn usual_limit(&self) -> Option<f64> {
        self.takes.map(|takes| takes * USED)
    }

    /// How long the queue is by now, microseconds: what the newest packet stood
    /// in, and what was sent since.
    fn queue_now(&self, takes: f64, now_us: u64) -> f64 {
        let (left, before, queued) = self.newest;
        let since = self.sent.saturating_sub(before) as f64 * 1e6 / takes.min(self.lets);
        (queued as f64 + since - now_us.saturating_sub(left) as f64).max(0.0)
    }

    /// The packets that came through lately, in the order in which they left.
    fn line(&self, now_us: u64, lately_us: u64, all: bool) -> Vec<InLine> {
        let lately = self.samples.iter().rev();
        let lately = lately.take_while(|s| s.at + lately_us >= now_us);
        // Small ones take less time, each another, and are of use only where
        // there are not enough others.
        let mut full = lately.clone().filter(|s| s.packet.full).map(|s| s.who);
        let one = full.next();
        let several = full.any(|who| Some(who) != one);
        let lately = lately.filter(|s| s.packet.full || !several || all);
        // And those count that know how long their way is, if there are any.
        let knows = |s: &&Sample| {
            let least = self.least.get(&(s.session, s.packet.full));
            least.is_some_and(|least| least.knows)
        };
        let any_knows = lately.clone().any(|s| knows(&s));
        let lately = lately.filter(|s| !any_knows || knows(s));
        // What a session knows by now of its way without a queue holds for what
        // it sent before as well.
        let mut least = BTreeMap::new();
        let mut line: Vec<InLine> = lately
            .map(|s| {
                let alike = least.entry((s.session, s.packet.full));
                let least = *alike.or_insert(s.packet.least_us);
                let queued = s.packet.there_us.saturating_sub(least).max(0);
                InLine {
                    who: s.who,
                    left: s.packet.left_us,
                    before: s.packet.before,
                    through: s.packet.left_us + queued as u64,
                    alone: true,
                }
            })
            .collect();
        // By when the node let them go: they may have left through several
        // sockets, and in another order by a little.
        line.sort_unstable_by_key(|p| p.before);
        let mut left = 0;
        for packet in &mut line {
            left = left.max(packet.left);
            packet.left = left;
            packet.through = packet.through.max(left);
        }
        line
    }

    fn look(&mut self, now_us: u64) {
        let mut line = self.line(now_us, LATELY_US, false);
        in_order(&mut line);
        let Some(newest) = line.iter().rev().find(|p| p.alone) else {
            return;
        };
        let last = newest.left;
        self.newest = (last, newest.before, newest.through - last);
        let stands = self.newest.2 >= self.least(self.takes.unwrap_or(f64::MAX));
        if stands {
            self.seen = last;
            // That of one peer alone may be on its own line.
            let several = line.iter().any(|p| p.alone && p.who != newest.who);
            self.stands = self.stands.or(several.then_some(last));
        } else if self.stands.take().is_some() {
            // It is gone, so they all know by now.
            self.least.values_mut().for_each(|least| least.knows = true);
        }
        let asks = matches!(self.whose, Whose::Unknown { .. });
        if let Whose::Unknown { was_gone, .. } = &mut self.whose {
            *was_gone |= !stands;
        }
        // A burst that is on its way is waited for.
        let waits = asks && !matches!(self.trying, Try::Pause { .. });
        if last > self.seen + GONE_US && !waits {
            self.whose = Whose::Own;
            self.others_until = 0;
        }
        let Some(takes) = self.takes else {
            if !self.is_told(now_us) {
                self.find(now_us);
            }
            return;
        };
        let is_still = matches!(self.trying, Try::Pause { .. });
        if self.stands.is_some() && (is_still || asks) && self.is_told(now_us) {
            return;
        }
        let queue = queue(&line, takes, self.packet);
        self.pauses = queue.pauses;
        let least = self.least(takes);
        let stands = queue.stands.is_some_and(|queue| queue >= least);
        let deep = queue.most >= DEEP * least && queue.sent >= NEARLY * takes;
        // What is tried makes one that is no deeper than that.
        let stands = stands && matches!(self.trying, Try::Pause { .. });
        let lets = (stands || deep).then_some(queue.rate);
        let lets = lets.filter(|rate| *rate > 0.0);
        self.lets = lets.unwrap_or(f64::MAX);
        match (self.whose, self.trying) {
            // Not all tell at once what they got of the burst.
            (Whose::Unknown { .. }, Try::Over(trial)) if last >= trial.until + LOOK_US => {
                self.is_answered(&trial, now_us);
            }
            (Whose::Unknown { since, .. }, _) => {
                if now_us > since + ANSWER_MAX_US {
                    self.is_not_known(now_us);
                }
            }
            (_, Try::Over(trial))
                if last >= trial.until && self.has_tried(&line, trial, now_us) => {}
            (Whose::Others { ask_at }, _) => {
                let lately = self.lately(now_us);
                let as_good_as = lately.is_some_and(|rate| OTHERS * rate >= takes);
                if as_good_as && !self.a_call_lacks_room(now_us) {
                    self.whose = Whose::Own;
                } else if now_us >= ask_at {
                    self.ask(lately.unwrap_or(takes), now_us);
                }
            }
            (Whose::Own, _) => match lets {
                Some(rate) if rate < LOWER * self.sure => self.ask(rate, now_us),
                // All of them together say it better than those of the last while.
                Some(rate) if rate < takes => {
                    if now_us >= self.nobody_until {
                        self.set(rate, now_us);
                        self.pauses_trying(now_us);
                    }
                }
                None if queue.rate == 0.0
                    && self.stands.is_some_and(|since| last > since + STAYS_US) =>
                {
                    self.ask(takes, now_us);
                }
                _ => {}
            },
        }
    }

    /// How fast that came through which was sent in the last while.
    fn lately(&self, now_us: u64) -> Option<f64> {
        came(self.line(now_us, OVERALL_US, false), u64::MAX, MEASURED_US)
    }

    /// There is no limit yet. Sets one if what the uplink takes shows, and it has
    /// a queue. If that never was gone it may be that of others, and the limit
    /// holds until that is known.
    fn find(&mut self, now_us: u64) {
        let line = self.line(now_us, FIRST_US, true);
        let Some((rate, was_empty)) = busy(line, self.packet) else {
            return;
        };
        if !was_empty && now_us < self.others_until {
            return;
        }
        self.whose = Whose::Own;
        self.sure = if was_empty { rate } else { 0.0 };
        self.set(rate, now_us);
        self.pause = 0;
        self.trying = Try::Pause { until: now_us };
        if !was_empty {
            self.they_are_others(now_us);
            self.ask(rate, now_us);
        }
    }

    /// Asks who fills the queue that lets `rate` through.
    fn ask(&mut self, rate: f64, now_us: u64) {
        self.whose = Whose::Unknown {
            rate,
            since: now_us,
            most_likely: now_us < self.others_until,
            was_gone: false,
        };
        self.trying = Try::Pause { until: now_us };
    }

    /// While there was no limit nothing had to wait. So before the first burst the
    /// node gathers what is to go at once.
    fn gathers(&self) -> bool {
        self.sure == 0.0
    }

    /// Most likely, for a while.
    fn they_are_others(&mut self, now_us: u64) {
        self.others_until = self.others_until.max(now_us + AGAIN_US);
    }

    /// Goes by what all packets say together that stood in one queue. Says whether
    /// that was certain enough. Beside others it is not once there is a limit: they
    /// go by what the node does, and that blurs what the uplink takes.
    fn is_told(&mut self, now_us: u64) -> bool {
        let lately = self.samples.iter().rev();
        let lately = lately.take_while(|s| s.at + TOLD_US >= now_us);
        let Some(fit) = Fit::of(lately) else {
            return false;
        };
        match fit.others {
            Some(true) => (self.nobody_until, self.less) = (0, None),
            Some(false) => self.nobody_until = now_us + NOBODY_US,
            None => {}
        }
        if self.takes.is_some() && fit.others != Some(false) {
            return false;
        }
        let is_first = self.takes.is_none();
        let is_less = !is_first && fit.takes < AS_MUCH * self.sure;
        self.less = is_less.then(|| self.less.unwrap_or(now_us));
        if self.less.is_none_or(|since| now_us >= since + STILL_US) {
            (self.sure, self.less) = (fit.takes, None);
        }
        (self.longer, self.heard) = (1, None);
        if fit.others == Some(true) {
            self.whose = Whose::Others {
                ask_at: now_us + AGAIN_US,
            };
            self.others_until = now_us + 2 * AGAIN_US;
        } else {
            (self.whose, self.others_until) = (Whose::Own, 0);
        }
        self.set(fit.takes, now_us);
        if is_first || !matches!(self.trying, Try::Pause { .. }) {
            self.pauses_trying(now_us);
        }
        true
    }

    /// The burst has come through that was to tell who fills the queue.
    fn is_answered(&mut self, trial: &Trial, now_us: u64) {
        let Whose::Unknown {
            rate: asked,
            was_gone,
            ..
        } = self.whose
        else {
            return;
        };
        let mut line = self.line(now_us, LATELY_US, false);
        in_order(&mut line);
        let within = |p: &&InLine| p.left >= trial.since && p.left <= trial.until && p.alone;
        let sent: Vec<InLine> = line.iter().filter(within).copied().collect();
        // One of them alone may have a queue of its own.
        let several = sent.windows(2).any(|p| p[0].who != p[1].who);
        let burst = at_once(&sent, FASTER * asked, TELLS_US).filter(|_| several);
        let Some(burst) = burst else {
            self.is_not_known(now_us);
            // If the node had too little for a whole one, that is no wonder.
            let is_whole = trial.until <= trial.since + BURST_MAX_US;
            if is_whole && now_us >= self.nobody_until {
                let through = || sent.iter().map(|p| p.through);
                let took = through().max().unwrap_or(0) - through().min().unwrap_or(0);
                let most = sent.last().map_or(0, |last| last.before - sent[0].before);
                if took < TELLS_US && 2 * most >= trial.after.saturating_sub(trial.before) {
                    self.longer = self.longer.saturating_mul(2);
                }
                self.they_are_others(now_us);
            }
            return;
        };
        let before = line.into_iter().filter(|p| p.left < trial.since).collect();
        let rate = came(before, RIGHT_BEFORE_US, LEAST_US).unwrap_or(asked);
        if burst < LOWEST * rate {
            self.is_not_known(now_us);
            return;
        }

        let others = burst > OTHERS * rate;
        // Right before it less may have come through only because less was sent.
        let known = self.sure.max(asked).max(rate);
        let is_more = burst > NEW * known;
        let is_less = !others && burst.max(rate) < LOWER * self.sure;
        // It has to be the same both times.
        let heard = self.heard.take();
        let heard = heard.filter(|heard| (*heard > known) == is_more);
        if (is_more || is_less) && heard.is_none() {
            self.heard = Some(burst);
            if others {
                self.they_are_others(now_us);
            }
            self.ask(rate, now_us);
            return;
        }

        self.longer = 1;
        // Of two the one that is nearer to what was known.
        let heard = heard.filter(|_| is_more);
        let burst = heard.map_or(burst, |heard| burst.min(heard));
        // It takes no less because others are there.
        self.sure = burst.max(if others { self.sure } else { rate });
        // If the queue was gone for a moment and the burst came faster all the same,
        // the uplink takes more by now.
        if others && !was_gone {
            let ask_at = now_us + AGAIN_US;
            self.whose = Whose::Others { ask_at };
            self.others_until = now_us + 2 * AGAIN_US;
        } else {
            self.whose = Whose::Own;
            if !others {
                self.others_until = 0;
            }
        }
        self.set(self.sure, now_us);
        self.pauses_trying(now_us);
    }

    /// That has to show another time, and nothing changes by then, but that a
    /// limit that was never certain is none. The other is what was certain.
    fn is_not_known(&mut self, now_us: u64) {
        let ask_at = now_us + NOT_KNOWN_US;
        self.whose = Whose::Others { ask_at };
        if now_us < self.nobody_until {
            // A moment ago nobody else was there.
            (self.whose, self.others_until) = (Whose::Own, 0);
        }
        self.pauses_trying(now_us);
        self.takes = self.takes.filter(|_| self.sure > 0.0);
        if self.takes.is_some_and(|takes| takes < self.sure) {
            self.set(self.sure, now_us);
        }
    }

    /// It is known whether the uplink takes more. Says whether it does.
    fn has_tried(&mut self, line: &[InLine], trial: Trial, now_us: u64) -> bool {
        let takes = self.takes.unwrap_or(f64::MAX);
        let through = let_through(line, &trial).min(takes * (1.0 + MORE));
        let is_more = through > IS_MORE * takes;
        if is_more {
            self.set(through, now_us);
            self.pause = 0;
        } else {
            if self.pause > 0 {
                // The limit has held for a while by now.
                self.sure = self.sure.max(takes);
            }
            self.pause = (2 * self.pause).clamp(PAUSE_US, PAUSE_MAX_US);
        }
        self.trying = Try::Pause {
            until: now_us + self.pause,
        };
        is_more
    }

    /// Whether it takes more is tried after a while.
    fn pauses_trying(&mut self, now_us: u64) {
        self.pause = PAUSE_US;
        self.trying = Try::Pause {
            until: now_us + PAUSE_US,
        };
    }

    /// Something of a call has waited for a while.
    fn a_call_lacks_room(&self, now_us: u64) -> bool {
        self.calls_wait
            .is_some_and(|since| now_us >= since + CALLS_WAIT_US)
    }

    fn least(&self, takes: f64) -> u64 {
        least(takes, self.pauses, self.packet)
    }

    fn set(&mut self, takes: f64, now_us: u64) {
        if self.takes.is_none_or(|before| takes < before) {
            self.since = now_us;
        }
        self.takes = Some(takes);
        if takes > PLENTY {
            self.takes = None;
            self.rests_until = now_us + PLENTY_US;
        }
    }
}

/// None that left later was through before, so what one of them waited longer
/// than that, it waited elsewhere.
fn in_order(line: &mut [InLine]) {
    let mut through = u64::MAX;
    for packet in line.iter_mut().rev() {
        through = through.min(packet.through);
        packet.alone = packet.through <= through + ALONE_US;
        packet.through = through.max(packet.left);
    }
    // Nobody is behind the last ones to show that. If the one before them to the
    // same peer waited elsewhere, so do they.
    let last = line.last().map(|p| p.who);
    let end = line.iter().rposition(|p| Some(p.who) != last);
    let (before, end) = line.split_at_mut(end.map_or(0, |n| n + 1));
    let same = before.iter().rfind(|p| Some(p.who) == last);
    if same.is_some_and(|p| !p.alone) {
        end.iter_mut().for_each(|p| p.alone = false);
    }
}

/// How fast the uplink let through what it had, bytes a second, if packets to
/// several peers stood in a queue there.
///
/// They may have left through several sockets, or a router lets the peers take
/// turns, and then some overtake others: none says how much was through before
/// it. But when all is through that was sent, that is what the uplink took since
/// it last had nothing to do. The best of several such times counts, for in some
/// it may have waited for the node. If it always had something to do, what came
/// through while it had counts. Says which of the two it was: `true`, the first.
fn busy(mut line: Vec<InLine>, packet: f64) -> Option<(f64, bool)> {
    let newest = line.iter().map(|p| p.through).max()?;
    let longest = line.iter().map(|p| p.through - p.left).max()?;
    let (mut best, mut all_us) = (0.0, 0);
    let mut rest = &line[..];
    while let Some(first) = rest.first() {
        let mut through = first.through;
        let mut many = 1;
        while let Some(p) = rest
            .get(many)
            .filter(|p| p.left < through.saturating_add(QUEUE_US))
        {
            through = through.max(p.through);
            many += 1;
        }
        let bytes = (rest[many - 1].before - first.before) as f64 * 1e6;
        let began = rest.len() < line.len() || first.through <= first.left + BLUR_US;
        // Of what left in it all is known by then.
        let ended = newest - through >= longest;
        let took = through - first.left;
        if began && ended && took >= LEAST_US {
            best = f64::max(best, bytes / took as f64);
            all_us += took;
        }
        rest = &rest[many..];
    }
    in_order(&mut line);
    let alone: Vec<InLine> = line.iter().filter(|p| p.alone).copied().collect();
    let stood = stretches(&alone).filter_map(|line| came(line.to_vec(), u64::MAX, BUSY_US));
    let rate = match all_us >= BUSY_US {
        true => best,
        false => stood.fold(0.0, f64::max),
    };
    let long = least(rate, pauses(&line, rate), packet);
    (rate > 0.0 && waited(&line)? >= long).then_some((rate, all_us >= BUSY_US))
}

/// How fast that came through which was sent at `rate` or faster, bytes a second,
/// if it took as long as `least_us`. Others' packets come in between those of the
/// node that it sends one by one, but not between those that it sends at once.
///
/// They leave through several sockets, and so in another order than the node let
/// them go. But whichever goes first, they are as far apart, in bytes and in time.
fn at_once(line: &[InLine], rate: f64, least_us: u64) -> Option<f64> {
    let mut took = 0;
    let mut paces = Vec::new();
    let is_one = |a: &InLine, b: &InLine| {
        (b.before - a.before) as f64 * 1e6 >= rate * (b.left - a.left) as f64
    };
    for sent in line.chunk_by(is_one).filter(|sent| sent.len() > 1) {
        for (n, one) in sent.iter().enumerate() {
            let pace = |later: &InLine| {
                let us = later.through as f64 - one.through as f64;
                us / (later.before - one.before) as f64
            };
            paces.extend(sent[n + 1..].iter().map(pace));
        }
        let through = || sent.iter().map(|p| p.through);
        took += through().max().unwrap_or(0) - through().min().unwrap_or(0);
    }
    let tells = took >= least_us;
    // What most of them say of how far they are apart holds, however late one is.
    paces.sort_unstable_by(f64::total_cmp);
    let pace = *paces.get(paces.len() / 2)?;
    (tells && pace > 0.0).then(|| 1e6 / pace)
}

/// How fast those came through that were through last, bytes a second: of the
/// last `over_us`, if they took as long as `least_us`.
fn came(mut line: Vec<InLine>, over_us: u64, least_us: u64) -> Option<f64> {
    in_order(&mut line);
    line.retain(|p| p.alone);
    let last = line.last()?;
    let first = line
        .iter()
        .find(|p| p.through.saturating_add(over_us) >= last.through)?;
    let took = last.through - first.through;
    (took >= least_us).then(|| (last.before - first.before) as f64 * 1e6 / took as f64)
}

/// How long the queue was that these had in common: as the second of the peers
/// saw it, for one may have a queue of its own.
fn waited(line: &[InLine]) -> Option<u64> {
    let mut waited: Vec<(u64, u64)> = Vec::new();
    for p in line {
        let wait = p.through - p.left;
        match waited.iter_mut().find(|(who, _)| *who == p.who) {
            Some((_, most)) => *most = wait.max(*most),
            None => waited.push((p.who, wait)),
        }
    }
    waited.sort_unstable_by_key(|(_, most)| u64::MAX - most);
    Some(waited.get(1)?.1)
}

/// How long a queue has to be at an uplink that takes `rate` and pauses so long
/// at times, to be one.
fn least(rate: f64, pauses: u64, packet: f64) -> u64 {
    QUEUE_US + pauses + (packet.max(PACKET) * 1e6 / rate.max(PACKET)) as u64
}

/// How long nothing was let through at times though something waited: the second
/// longest, as once is no rule.
fn pauses(line: &[InLine], rate: f64) -> u64 {
    let (mut longest, mut second) = (0, 0);
    for p in line.windows(2) {
        let bytes = (p[1].before - p[0].before) as f64;
        let waited = p[1].through - p[1].left.max(p[0].through);
        let pause = waited.saturating_sub((bytes * 1e6 / rate) as u64);
        second = second.max(pause.min(longest));
        longest = longest.max(pause);
    }
    second
}

/// How fast these were let through, bytes a second: the straight line that
/// comes closest to how much had been sent before each and when it was through.
/// They may have left through several sockets, and those take turns as they
/// like, so that none of them says it alone. Of those that were through at one
/// moment the first counts: a radio hands over what it has every so often.
fn speed<'a>(line: impl Iterator<Item = &'a InLine>) -> Option<f64> {
    let mut steps: Vec<(f64, f64)> = Vec::new();
    let mut first = None;
    let mut last = 0;
    for p in line {
        if !steps.is_empty() && p.through <= last + BLUR_US {
            continue;
        }
        last = p.through;
        let (before, through) = *first.get_or_insert((p.before, p.through));
        steps.push(((p.before - before) as f64, (p.through - through) as f64));
    }
    if steps.len() < LEAST_STEPS {
        return None;
    }
    let all = steps.len() as f64;
    let sum = |a: (f64, f64), b: &(f64, f64)| (a.0 + b.0, a.1 + b.1);
    let (bytes, us) = steps.iter().fold((0.0, 0.0), sum);
    let (bytes, us) = (bytes / all, us / all);
    let (mut square, mut both) = (0.0, 0.0);
    for (b, t) in &steps {
        square += (b - bytes) * (b - bytes);
        both += (b - bytes) * (t - us);
    }
    (both > 0.0).then(|| square * 1e6 / both)
}

/// What the uplink let through at the least of what was sent in `trial`: the
/// best of what was through with any of the later ones, and no more than
/// [`speed`] says. If there were too few for that, one of them may have
/// overtaken the others on another socket, and the slowest counts.
fn let_through(line: &[InLine], trial: &Trial) -> f64 {
    let (since, before) = (trial.since, trial.before);
    let after = |p: &&InLine| p.alone && p.left >= since && p.before > before;
    let half = since + (trial.until - since) / 2;
    let later = line.iter().filter(after).filter(|p| p.left >= half);
    let rate = |p: &InLine| (p.before - before) as f64 * 1e6 / (p.through - since + BLUR_US) as f64;
    let later: Vec<f64> = later.map(rate).collect();
    match speed(line.iter().filter(after)) {
        Some(speed) => later
            .iter()
            .fold(0.0, |best, &rate| rate.max(best))
            .min(speed),
        None => later.iter().copied().reduce(f64::min).unwrap_or(0.0),
    }
}

/// From one moment at which it had nothing to do to the next.
fn stretches(line: &[InLine]) -> impl Iterator<Item = &[InLine]> {
    line.chunk_by(|a, b| b.left <= a.through + BLUR_US && b.through > b.left + BLUR_US)
}

/// The queue in which packets to several peers stood.
fn queue(line: &[InLine], takes: f64, packet: f64) -> Queue {
    let mut queue = Queue::default();
    let line: Vec<InLine> = line.iter().filter(|p| p.alone).copied().collect();
    let (mut one, mut several, mut stands) = (None, false, u64::MAX);
    let last = line.last().map_or(0, |p| p.left);
    for p in line.iter().filter(|p| p.left + STANDS_US >= last) {
        stands = stands.min(p.through - p.left);
        several |= *one.get_or_insert(p.who) != p.who;
    }
    queue.stands = several.then_some(stands);

    let doubt = LEAST_US + 3 * pauses(&line, takes);
    let mut slowest = takes;
    let stretches = stretches(&line).filter_map(Stretch::of);
    for stretch in stretches.filter(|s| s.took >= doubt) {
        slowest = slowest.min(stretch.rate);
        if stretch.waited >= least(stretch.rate, pauses(&line, stretch.rate), packet) {
            queue.most = stretch.waited;
            (queue.rate, queue.sent) = (stretch.rate, stretch.sent);
        }
    }
    queue.pauses = pauses(&line, slowest);
    queue
}

/// Packets that came one after the other, with no moment in between at which
/// none waited.
#[derive(Debug, Clone, Copy)]
struct Stretch {
    /// How long the queue was, as the second of the peers saw it.
    waited: u64,
    /// How fast they came through and how fast they were sent, bytes a second,
    /// and over what time.
    rate: f64,
    sent: f64,
    took: u64,
}

impl Stretch {
    fn of(line: &[InLine]) -> Option<Self> {
        let waited = waited(line)?;
        let last = line.last()?;
        let lately = |p: &InLine| p.through + MEASURED_US >= last.through;
        let line = &line[line.iter().position(lately)?..];
        let first = line.first().filter(|_| line.len() >= LEAST_PACKETS)?;
        let bytes = (last.before - first.before) as f64;
        Some(Stretch {
            waited,
            rate: speed(line.iter())?,
            sent: bytes * 1e6 / (last.left - first.left).max(BLUR_US) as f64,
            took: last.through - first.through,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    /// Bytes a second.
    const MBIT: f64 = 125_000.0;
    const PACKET: u64 = 1_200;
    /// A packet takes so long to each of the peers, and the answer as long. A
    /// peer answers so often at the most.
    const WAY_US: f64 = 15_000.0;
    const ANSWERS_US: f64 = 500.0;
    /// Without a limit it is the sessions themselves that see to it that the
    /// queue at the uplink stays below this, and is gone every so often for a
    /// moment.
    const CARE_US: f64 = 30_000.0;
    const EMPTY_US: f64 = 400_000.0;
    /// What may not leave yet waits at the node, at the most as much as it has in
    /// so much time.
    const AT_HOME_US: f64 = 60_000.0;

    /// One of those that the node sends to.
    #[derive(Clone)]
    struct Peer {
        /// What its own line takes behind the uplink, and when that has nothing
        /// any more.
        takes: f64,
        free: f64,
        /// How much later than it did it says that a packet came.
        lies_us: f64,
        /// The least time a packet took so far.
        least_us: i64,
        /// When its last answer left.
        told: f64,
    }

    /// A node that sends to its peers in turn.
    struct World {
        uplink: Uplink,
        now: f64,
        sent: u64,
        /// What waits at the node, bytes, and what that is.
        waits: f64,
        of: Waits,
        takes: f64,
        free: f64,
        /// Others keep a queue at the uplink that is no shorter than this: what the
        /// node leaves they take.
        others_us: f64,
        /// How often the sessions let it have nothing to do, without a limit.
        empty_us: f64,
        /// How long the rest of the way takes.
        way_us: f64,
        peers: Vec<Peer>,
        /// What they tell, by when that is here.
        told: BTreeMap<(u64, usize), Through>,
    }

    impl World {
        /// `takes`: Mbit/s.
        fn new(takes: f64, peers: usize) -> Self {
            let peer = Peer {
                takes: f64::MAX,
                free: 0.0,
                lies_us: 0.0,
                least_us: i64::MAX,
                told: 0.0,
            };
            World {
                uplink: Uplink::default(),
                // It has been there for a while.
                now: 10_000_000.0,
                sent: 0,
                waits: 0.0,
                of: Waits::Files,
                takes: takes * MBIT,
                free: 0.0,
                others_us: 0.0,
                empty_us: EMPTY_US,
                way_us: WAY_US,
                peers: alloc::vec![peer; peers],
                told: BTreeMap::new(),
            }
        }

        /// One that has found what its uplink takes.
        fn found(takes: f64, peers: usize) -> Self {
            let mut w = World::new(takes, peers);
            w.run(1_500, 1.5 * takes);
            let found = w.found_so_far();
            assert!((0.94..1.03).contains(&(found / takes)), "{found}");
            w
        }

        /// What the uplink takes as far as is known, Mbit/s. 0: that is not.
        fn found_so_far(&self) -> f64 {
            self.uplink.takes.unwrap_or(0.0) / MBIT
        }

        /// Mbit/s. 0: there is none.
        fn limit(&mut self) -> f64 {
            self.uplink.limit(self.now as u64).unwrap_or(0.0) / MBIT
        }

        /// How long the queue is at the uplink, in milliseconds.
        fn queue(&self) -> f64 {
            (self.free - self.now).max(0.0) / 1e3
        }

        /// The node has `offers` Mbit/s for `ms` milliseconds. Says how much it
        /// sent, and how long, in milliseconds, a packet waited at the uplink at
        /// the most.
        fn run(&mut self, ms: u64, offers: f64) -> (f64, f64) {
            let (began, before) = (self.now, self.sent);
            let offers = offers * MBIT;
            let mut longest: f64 = 0.0;
            while self.now < began + ms as f64 * 1e3 {
                let now = self.now as u64;
                while let Some(told) = self.told.first_entry().filter(|t| t.key().0 <= now) {
                    let who = told.key().1 as u64;
                    self.uplink.on_through(who, who, told.remove(), now);
                }
                let limit = self.uplink.limit(now);
                let queue_us = self.free - self.now;
                let cares = match self.now % self.empty_us < 60_000.0 {
                    _ if limit.is_some() => f64::MAX,
                    true if queue_us > 0.0 => 0.3,
                    _ if queue_us > CARE_US + self.others_us => 0.9,
                    _ => 1.5,
                };
                self.waits -= PACKET as f64;
                let waits = match self.waits >= PACKET as f64 {
                    true => self.of,
                    false => Waits::Nothing,
                };
                self.uplink.on_sent(self.sent, PACKET as usize, waits, now);
                let limit = self.uplink.limit(now);

                let who = (self.sent / PACKET) as usize % self.peers.len();
                let peer = &mut self.peers[who];
                let size = PACKET as f64 * 1e6;
                self.free = self.free.max(self.now + self.others_us) + size / self.takes;
                longest = longest.max(self.free - self.now);
                peer.free = peer.free.max(self.free) + size / peer.takes;
                let there = peer.free - self.now + self.way_us;
                // Its clock is far from the node's.
                let there_us = (there + peer.lies_us) as i64 - (who as i64 + 1) * 1_000_000_000;
                peer.least_us = peer.least_us.min(there_us);
                let packet = Through {
                    left_us: now,
                    before: self.sent,
                    there_us,
                    least_us: peer.least_us,
                    full: true,
                };
                let at = self.now + there + WAY_US;
                if at >= peer.told + ANSWERS_US {
                    peer.told = at;
                    self.told.insert((at as u64, who), packet);
                }
                self.sent += PACKET;
                // The next one leaves when it may and is there.
                let may = size / limit.unwrap_or(f64::MAX).min(cares * self.takes);
                let is_there = (PACKET as f64 - self.waits) * 1e6 / offers;
                let later = may.max(is_there);
                self.waits = (self.waits + later * offers / 1e6).min(AT_HOME_US * offers / 1e6);
                self.now += later;
            }
            let took = (self.sent - before) as f64 * 1e6 / (self.now - began);
            (took / MBIT, longest / 1e3)
        }
    }

    /// A node that has more than its uplink takes sends nearly as much as that
    /// after a moment, and next to nothing waits there.
    #[test]
    fn what_the_uplink_takes_is_found() {
        for takes in [2.0, 5.0, 20.0, 100.0, 1_000.0] {
            let mut w = World::new(takes, 3);
            assert_eq!(w.limit(), 0.0);
            w.run(1_000, 1.5 * takes);
            let (took, longest) = w.run(2_000, 1.5 * takes);
            assert!(took > 0.93 * takes && took < takes, "{took} of {takes}");
            // What it takes is tried with a queue of 2 ms and a packet, and half as
            // much again.
            let packet = PACKET as f64 / (takes * MBIT) * 1e3;
            assert!(longest < 1.5 * (3.0 + packet), "{longest} ms at {takes}");
        }
    }

    /// Files to several peers keep it busy all the time, and nothing of theirs goes
    /// at once.
    #[test]
    fn it_is_found_as_well_if_it_always_has_something_to_do() {
        for takes in [2.0, 20.0, 200.0] {
            let mut w = World::new(takes, 3);
            (w.empty_us, w.now) = (f64::MAX, 70_000.0);
            w.run(600, 1.5 * takes);
            let (took, longest) = w.run(1_000, 1.5 * takes);
            assert!(took > 0.93 * takes && took < takes, "{took} of {takes}");
            let packet = PACKET as f64 / (takes * MBIT) * 1e3;
            assert!(longest < 1.5 * (3.0 + packet), "{longest} ms at {takes}");
        }
    }

    /// The node has just as much as the uplink takes, so nothing waits when there is
    /// a limit for the first time. It gathers what is to go at once then, and knows
    /// before long whose the queue is.
    #[test]
    fn whose_the_first_queue_is_shows_before_long() {
        for takes in [5.0, 20.0, 200.0] {
            for offers in [0.99 * takes, takes, 1.1 * takes] {
                let mut w = World::new(takes, 3);
                (w.empty_us, w.now) = (f64::MAX, 70_000.0);
                w.run(20, 1.5 * takes);
                while w.found_so_far() == 0.0 {
                    w.run(5, offers);
                }
                let since = w.now;
                while w.uplink.sure == 0.0 {
                    w.run(5, offers);
                    assert!(w.found_so_far() > 0.0, "there is none any more");
                }
                let ms = (w.now - since) / 1e3;
                assert!(ms < 160.0, "{ms} ms with {offers} of {takes}");
            }
        }
    }

    /// One of the peers says that what it gets came later than it did, or has a
    /// queue of its own. What the uplink takes is found all the same.
    #[test]
    fn it_is_found_whatever_one_of_them_says() {
        for lies_us in [3_000.0, 30_000.0, 300_000.0, 10_000_000.0] {
            for empty_us in [EMPTY_US, f64::MAX] {
                let mut w = World::new(20.0, 3);
                (w.empty_us, w.now) = (empty_us, 10_070_000.0);
                w.run(300, 10.0);
                w.peers[1].lies_us = lies_us;
                for _ in 0..100 {
                    w.run(10, 30.0);
                    let found = w.found_so_far();
                    let is_right = found == 0.0 || (19.5..20.5).contains(&found);
                    assert!(is_right, "{found} with {lies_us} us");
                }
                assert!(w.found_so_far() > 0.0, "{lies_us} us");
            }
        }
    }

    /// It is found again when the uplink takes much more or much less than
    /// before, and the queue that this makes is gone soon.
    #[test]
    fn a_rate_that_changes_is_followed() {
        let mut w = World::found(100.0, 3);
        for takes in [60.0, 30.0, 15.0, 25.0, 45.0, 10.0, 100.0, 20.0] {
            w.takes = takes * MBIT;
            w.run(1_000, 1.5 * takes);
            assert!(w.queue() < 5.0, "{} ms at {takes}", w.queue());
            w.run(1_000, 1.5 * takes);
            let (took, longest) = w.run(1_000, 1.5 * takes);
            assert!(
                took > 0.9 * takes && longest < 7.0,
                "{took} of {takes}, {longest} ms"
            );
        }
    }

    /// Whatever is said of a queue in the next moment, less is sent as soon as it
    /// is seen, so that it is gone soon if it is the node's own.
    #[test]
    fn a_queue_is_gone_before_long_when_the_uplink_becomes_slower() {
        let mut w = World::found(50.0, 3);
        w.takes = 25.0 * MBIT;
        let (_, longest) = w.run(150, 60.0);
        assert!((40.0..80.0).contains(&longest), "{longest} ms");
        let mut ms = 150;
        while w.queue() > 10.0 {
            w.run(10, 60.0);
            ms += 10;
        }
        assert!(ms < 450, "{ms} ms");
    }

    /// It becomes slower once more while the node asks who fills the queue. The
    /// burst that asks comes slower than what was sent before it, and that is an
    /// answer.
    #[test]
    fn one_that_goes_on_becoming_slower_is_followed_as_well() {
        for later in [40, 80, 120, 160] {
            let mut w = World::found(50.0, 3);
            w.takes = 34.0 * MBIT;
            w.run(later, 60.0);
            w.takes = 20.0 * MBIT;
            w.run(500, 60.0);
            let found = w.found_so_far();
            assert!((17.0..21.0).contains(&found), "{later}: {found}");
        }
    }

    /// A radio link takes now this and now that. There is a limit all the time, and
    /// with sessions that hold back when the queue gets long, as they do, it never
    /// gets very long, and most of what the uplink takes is used.
    #[test]
    fn one_that_wavers_is_followed_as_well() {
        let takes = [38.0, 25.0, 33.0, 26.0, 50.0, 28.0, 25.0, 45.0, 30.0, 27.0];
        let all: f64 = takes.iter().sum();
        for later in (0..100).step_by(20) {
            let mut w = World::found(50.0, 3);
            w.run(later, 60.0);
            let (mut long, mut sent) = (0, 0.0);
            for takes in takes.iter().cycle().take(80) {
                w.takes = takes * MBIT;
                for _ in 0..10 {
                    let holds_back = w.queue() > 25.0;
                    sent += w.run(10, if holds_back { 20.0 } else { 60.0 }).0 / 10.0;
                    assert!(w.limit() > 0.0);
                    assert!(w.queue() < 80.0, "{later}: {} ms", w.queue());
                }
                long += usize::from(w.queue() > 25.0);
            }
            assert!(long < 40, "{later}: {long} of 80");
            assert!(sent > 0.85 * 8.0 * all, "{later}: {sent} of {all}");
        }
    }

    /// Beside somebody who fills whatever queue there is the node would get less
    /// and less by sending less. It asks who that is, and goes on with as much as
    /// the uplink takes.
    #[test]
    fn a_queue_that_others_keep_is_none_of_its_own() {
        for offers in [8.0, 12.0, 15.0, 30.0] {
            let mut w = World::found(20.0, 3);
            w.others_us = 100_000.0;
            w.run(400, offers);
            let mut asks = 0;
            for second in 0..12 {
                let mut took = 0.0;
                for _ in 0..20 {
                    took += w.run(50, offers).0 / 20.0;
                    // Who does not even need as much is held up by nothing, but for a
                    // moment now and then in which it asks whose the queue is.
                    let found = w.found_so_far();
                    let is_right = (17.0..23.0).contains(&found) || found == 0.0 && offers < 19.0;
                    asks += usize::from(!is_right);
                }
                // It looks now and then whether they are still there.
                let most = offers.min(0.86 * 20.0);
                assert!(took > 0.95 * most, "{second}: {took} of {offers}");
            }
            assert!(asks <= 24, "{asks} of 240");
        }
    }

    /// A call that needs nearly all of it gets that. What others send is so little
    /// then that it takes a closer look to see them.
    #[test]
    fn a_call_that_needs_nearly_all_gets_it_beside_others() {
        for offers in [17.0, 17.5, 18.0, 18.5] {
            for later in [0, 40, 80, 120, 160, 200] {
                let mut w = World::found(20.0, 3);
                w.others_us = 100_000.0;
                w.of = Waits::Calls;
                w.run(1_000 + later, offers);
                let mut all = 0.0;
                for second in 0..12 {
                    let (took, _) = w.run(1_000, offers);
                    assert!(took > 0.92 * offers, "{second}: {took} of {offers}");
                    all += took / 12.0;
                }
                assert!(all > 0.97 * offers, "{all} of {offers}");
            }
        }
    }

    /// They leave the uplink for a moment, as TCP does when it has lost
    /// something, and are there again. That is not worth a doubt each time.
    #[test]
    fn others_that_come_back_soon_are_believed_to_be_there() {
        for later in (0..200).step_by(20) {
            let mut w = World::found(20.0, 3);
            w.others_us = 100_000.0;
            w.run(800 + later, 15.0);
            let mut doubts = 0;
            for _ in 0..10 {
                w.others_us = 0.0;
                w.run(300, 15.0);
                w.others_us = 100_000.0;
                let (took, _) = w.run(300, 15.0);
                assert!(took > 12.9, "{later}: {took}");
                doubts += usize::from(took < 14.9);
            }
            assert!(doubts <= 5, "{later}: {doubts}");
        }
    }

    /// When they have gone, the node keeps the queue short again.
    #[test]
    fn when_others_have_gone_the_queue_is_short_again() {
        let mut w = World::found(20.0, 3);
        w.others_us = 100_000.0;
        w.run(3_000, 15.0);
        w.others_us = 0.0;
        w.run(1_000, 30.0);
        let (took, longest) = w.run(2_000, 30.0);
        assert!(took > 18.5 && longest < 6.0, "{took}, {longest} ms");
    }

    /// And if it becomes slower soon after, that is not taken for others.
    #[test]
    fn others_that_have_gone_are_forgotten() {
        let mut soon = 0;
        for later in (0..100).step_by(10) {
            let mut w = World::found(20.0, 3);
            w.others_us = 100_000.0;
            w.run(3_000, 25.0);
            w.others_us = 0.0;
            // It takes 700 ms until the queue is gone that they left.
            w.run(700 + 300 + later, 25.0);
            w.takes = 10.0 * MBIT;
            // How much it sends until it knows depends on how much of what it asks
            // about came through before.
            w.run(300, 25.0);
            soon += usize::from(w.queue() < 10.0);
            w.run(300, 25.0);
            assert!(w.queue() < 10.0, "{later}: {} ms", w.queue());
        }
        assert!(soon >= 7, "{soon} of 10");
    }

    /// One that takes less only for a moment is not taken for one that others use.
    #[test]
    fn one_that_was_slower_for_a_moment_is_its_own() {
        for for_ms in [30, 45, 60, 75, 90, 120] {
            let mut w = World::found(50.0, 3);
            w.takes = 25.0 * MBIT;
            w.run(for_ms, 60.0);
            w.takes = 50.0 * MBIT;
            w.run(1_000, 60.0);
            assert!(matches!(w.uplink.whose, Whose::Own), "{for_ms}");
            let (took, longest) = w.run(1_000, 60.0);
            assert!(took > 46.0 && longest < 7.0, "{for_ms}: {took}, {longest}");
        }
    }

    /// Two peers with packets that left and came through like this, in milliseconds
    /// and Mbit/s: for 60 ms at `before` one by one, and then a burst of 12 ms at
    /// `burst`, which went at once.
    fn asks(sure: f64, before: f64, burst: f64) -> (Uplink, Trial) {
        let mut uplink = Uplink {
            sure: sure * MBIT,
            ..Uplink::default()
        };
        uplink.set(sure * MBIT, 0);
        for who in 0..2 {
            let least = Least::new(0, false, 0);
            uplink.least.insert((who, true), least);
        }
        let (mut sent, mut through) = (0, 100_000.0);
        let mut goes = |uplink: &mut Uplink, left: u64, rate: f64| {
            let who = sent / PACKET % 2;
            uplink.samples.push_back(Sample {
                who,
                session: who,
                at: 200_000,
                packet: Through {
                    left_us: left,
                    before: sent,
                    there_us: through as i64 - left as i64,
                    least_us: 0,
                    full: true,
                },
            });
            sent += PACKET;
            through += PACKET as f64 * 1e6 / (rate * MBIT);
            sent
        };
        let each = |rate: f64| PACKET as f64 * 1e6 / (rate * MBIT);
        let many = |ms: f64, rate: f64| (ms * 1e3 / each(rate)) as u64;
        let mut goes_all = |many: u64, from: u64, each: f64, rate: f64| -> u64 {
            let goes = |n| goes(&mut uplink, from + (n as f64 * each) as u64, rate);
            (0..many).map(goes).last().unwrap_or(0)
        };
        let first = goes_all(many(60.0, before), 10_000, each(before), before);
        let after = goes_all(many(12.0, burst), 80_000, 1.0, burst);
        let trial = Trial {
            since: 80_000,
            before: first,
            until: 90_000,
            after,
        };
        uplink.whose = Whose::Unknown {
            rate: before * MBIT,
            since: 75_000,
            most_likely: false,
            was_gone: false,
        };
        uplink.trying = Try::Over(trial);
        (uplink, trial)
    }

    const NOW: u64 = 200_000;

    /// Who it is, what the uplink takes, Mbit/s, and when it asks again.
    fn told(uplink: &Uplink) -> (&'static str, f64, u64) {
        let takes = (uplink.takes.unwrap_or(0.0) / MBIT).round();
        match uplink.whose {
            Whose::Own => ("own", takes, 0),
            Whose::Unknown { .. } => ("asks", takes, 0),
            Whose::Others { ask_at, .. } => ("others", takes, ask_at - NOW),
        }
    }

    /// What a burst says that came at this rate after others that came at that one.
    #[test]
    fn a_burst_says_whose_the_queue_is() {
        let says = |sure, before, burst| {
            let (mut uplink, trial) = asks(sure, before, burst);
            // One that is new to it has said so before.
            uplink.heard = Some(burst * MBIT);
            uplink.others_until = NOW + 1;
            uplink.is_answered(&trial, NOW);
            let others = matches!(uplink.whose, Whose::Others { .. });
            let until = if others { NOW + 2 * AGAIN_US } else { 0 };
            assert_eq!(uplink.others_until, until);
            let tries_at = NOW + PAUSE_US;
            assert!(matches!(uplink.trying, Try::Pause { until } if until == tries_at));
            told(&uplink)
        };
        // It came as the others did, and so the uplink takes less by now.
        assert_eq!(says(50.0, 25.0, 25.0), ("own", 25.0, 0));
        // If in doubt it takes the more of the two.
        assert_eq!(says(50.0, 25.0, 20.5), ("own", 25.0, 0));
        assert_eq!(says(50.0, 25.0, 26.5), ("own", 27.0, 0));
        // It came faster: somebody else sends too, and the uplink takes this, or what
        // it was known to take.
        assert_eq!(says(26.0, 25.0, 28.0), ("others", 28.0, AGAIN_US));
        assert_eq!(says(50.0, 25.0, 28.0), ("others", 50.0, AGAIN_US));
        assert_eq!(says(50.0, 25.0, 50.0), ("others", 50.0, AGAIN_US));
    }

    /// It came much slower than what was sent right before it, and so it did not wait
    /// in the queue of those. That says nothing of the uplink.
    #[test]
    fn a_burst_that_waited_elsewhere_says_nothing() {
        let (mut uplink, trial) = asks(50.0, 25.0, 19.5);
        uplink.heard = Some(60.0 * MBIT);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("others", 50.0, NOT_KNOWN_US));
        assert_eq!(uplink.heard, Some(60.0 * MBIT));
    }

    /// One of three peers has a queue of its own. The other two say what the burst
    /// does. If only one is left, that may have such a queue as well.
    #[test]
    fn who_has_a_queue_of_its_own_is_left_out_of_a_burst() {
        for (peers, until) in [(3, AGAIN_US), (2, NOT_KNOWN_US)] {
            let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
            uplink.least.insert((2, true), Least::new(0, false, 0));
            for (s, n) in uplink.samples.iter_mut().zip(0..) {
                (s.who, s.session) = (n % peers, n % peers);
                s.packet.there_us += if s.who == 0 { 30_000 } else { 0 };
            }
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink), ("others", 50.0, until), "{peers}");
            assert_eq!(uplink.longer, 1);
        }
    }

    /// Not all tell at once what they got of a burst. It is looked at when they had
    /// some time for that.
    #[test]
    fn a_burst_is_looked_at_when_all_have_told() {
        for (now, waits) in [(124_000, true), (125_000, false)] {
            let mut trial = asks(1.0, 1.0, 1.0).1;
            trial.until = 100_000;
            let mut uplink = known(not_known_whose(true), Try::Over(trial));
            hears(&mut uplink, waiting(1_000, |_| 15_000), now);
            uplink.look(now);
            assert_eq!(matches!(uplink.whose, Whose::Unknown { .. }), waits);
        }
    }

    /// What came right before the burst counts, and not what came when it was asked.
    #[test]
    fn a_burst_is_compared_with_what_came_right_before() {
        for (when_asked, whose) in [(48.0, "others"), (15.0, "others"), (30.0, "others")] {
            let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
            if let Whose::Unknown { rate, .. } = &mut uplink.whose {
                *rate = when_asked * MBIT;
            }
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink).0, whose, "{when_asked}");
        }
        // What came some time before that was faster than the burst.
        let (mut uplink, trial) = asks(50.0, 25.0, 30.0);
        for s in &mut uplink.samples {
            let through = s.packet.left_us as i64 + s.packet.there_us;
            s.packet.there_us += (130_000 - through).max(0) / 2;
        }
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("others", 50.0, AGAIN_US));
    }

    /// Clearly more than the uplink was known to take is believed when it shows
    /// twice, one soon after the other: what was lost on the way counts as if it had
    /// come.
    #[test]
    fn a_burst_that_says_more_has_to_say_it_twice() {
        let (mut uplink, trial) = asks(20.0, 5.0, 40.0);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("asks", 20.0, 0));
        // Whoever fills it, there is no need to send less if it takes more.
        let Whose::Unknown { most_likely, .. } = uplink.whose else {
            unreachable!()
        };
        assert!(most_likely);
        // The next says so too, or it says something else.
        for (burst, takes) in [(30.0, 30.0), (60.0, 40.0), (20.0, 20.0), (10.0, 20.0)] {
            let (mut again, trial) = asks(20.0, 5.0, burst);
            again.heard = uplink.heard;
            again.is_answered(&trial, NOW);
            assert_eq!(told(&again), ("others", takes, AGAIN_US), "{burst}");
            assert_eq!(again.heard, None);
        }
        // Hardly more is believed at once. Less is not: others are there.
        for (burst, takes) in [(10.0, 20.0), (22.5, 23.0)] {
            let (mut uplink, trial) = asks(20.0, 5.0, burst);
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink), ("others", takes, AGAIN_US));
        }
        // It is hardly more either than what came right before, or what came when that
        // was asked. Which of them is less may be because less was sent.
        for (sure, before, when_asked) in [(20.0, 40.0, 5.0), (0.0, 20.0, 40.0)] {
            let (mut uplink, trial) = asks(20.0, before, 44.0);
            uplink.sure = sure * MBIT;
            if let Whose::Unknown { rate, .. } = &mut uplink.whose {
                *rate = when_asked * MBIT;
            }
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink), ("others", 44.0, AGAIN_US));
        }
    }

    /// If nobody else seems to be there and the uplink takes clearly less than it
    /// did, that has to show twice as well: a TCP connection may have held the burst
    /// back. Meanwhile the node asks again and sends less, for most likely it is so.
    #[test]
    fn a_burst_that_says_less_has_to_say_it_twice() {
        let (mut uplink, trial) = asks(40.0, 20.0, 21.0);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("asks", 40.0, 0));
        assert_eq!(uplink.sure, 40.0 * MBIT);
        let Whose::Unknown {
            rate, most_likely, ..
        } = uplink.whose
        else {
            unreachable!()
        };
        assert_eq!((most_likely, (rate / MBIT).round()), (false, 20.0));
        // The next says so too, or that others are there, or what came before.
        for (burst, whose, takes) in [
            (21.0, "own", 21.0),
            (18.0, "own", 20.0),
            (30.0, "others", 40.0),
            (39.0, "others", 40.0),
        ] {
            let (mut again, trial) = asks(40.0, 20.0, burst);
            again.heard = uplink.heard;
            again.is_answered(&trial, NOW);
            assert_eq!((told(&again).0, told(&again).1), (whose, takes), "{burst}");
            assert_eq!(again.heard, None);
        }
        // Of two that say less the second holds.
        let (mut uplink, trial) = asks(40.0, 20.0, 21.0);
        uplink.heard = Some(17.0 * MBIT);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("own", 21.0, 0));
        // Hardly less is believed at once.
        let (mut uplink, trial) = asks(21.5, 20.0, 21.0);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("own", 21.0, 0));
        // That it takes more, and then that it takes less, is not the same twice.
        let (mut uplink, trial) = asks(40.0, 20.0, 21.0);
        uplink.heard = Some(60.0 * MBIT);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink).0, "asks");
        assert_eq!(uplink.heard.map(|heard| (heard / MBIT).round()), Some(21.0));
    }

    /// The uplink becomes slower still while it is asked a second time. By then the
    /// first answer is of no use, and nobody else is there.
    #[test]
    fn of_two_answers_the_second_says_whose_the_queue_is() {
        let (mut uplink, trial) = asks(50.0, 20.0, 20.0);
        uplink.heard = Some(35.0 * MBIT);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("own", 20.0, 0));
    }

    /// The queue was gone since the node asked, and the burst is faster: then the
    /// uplink takes more again, and nobody else is there.
    #[test]
    fn a_queue_that_was_gone_is_nobody_elses() {
        let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
        if let Whose::Unknown { was_gone, .. } = &mut uplink.whose {
            *was_gone = true;
        }
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("own", 50.0, 0));
    }

    /// A burst of which too few tell says nothing. It is asked again after a moment,
    /// and until then the node goes on with what it had.
    #[test]
    fn a_burst_that_says_nothing_is_sent_again() {
        let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
        uplink
            .samples
            .retain(|s| s.packet.before <= trial.before + 1);
        uplink.is_answered(&trial, NOW);
        assert_eq!(uplink.sure, 50.0 * MBIT);
        assert_eq!(told(&uplink), ("others", 50.0, NOT_KNOWN_US));
        assert_eq!((uplink.longer, uplink.others_until), (1, NOW + AGAIN_US));
        uplink.they_are_others(NOW - 1);
        assert_eq!(uplink.others_until, NOW + AGAIN_US, "it knew more");
        // The node had too little for a whole one, and that is no sign of others.
        let (mut uplink, mut trial) = asks(50.0, 25.0, 50.0);
        trial.until = trial.since + BURST_MAX_US + 1;
        uplink.samples.retain(|s| s.packet.before <= trial.before);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("others", 50.0, NOT_KNOWN_US));
        assert_eq!((uplink.longer, uplink.others_until), (1, 0));
    }

    /// A limit that may be that of others ends if the burst says nothing. If it came
    /// no faster than the rest, that is certain at once, and if it did, the next one
    /// has to say so too.
    #[test]
    fn a_limit_that_is_not_certain_needs_an_answer() {
        for (burst, answer) in [(20.0, "own"), (40.0, "asks"), (0.0, "others")] {
            let (mut uplink, trial) = asks(20.0, 20.0, f64::max(burst, 1.0));
            uplink.sure = 0.0;
            if burst == 0.0 {
                uplink.samples.retain(|s| s.packet.before <= trial.before);
            }
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink).0, answer);
            let certain = if answer == "own" { 20.0 } else { 0.0 };
            assert_eq!((uplink.sure / MBIT).round(), certain);
            assert_eq!(uplink.takes.is_none(), burst == 0.0);
        }
    }

    /// It was through in no time. The next one is longer, until one says something.
    #[test]
    fn a_burst_that_was_too_short_is_followed_by_a_longer_one() {
        for longer in [1, 4, 1 << 31] {
            let (mut uplink, mut trial) = asks(50.0, 25.0, 200.0);
            uplink.longer = longer;
            trial.after = trial.before + 60_000;
            uplink.samples.retain(|s| s.packet.before < trial.after);
            uplink.is_answered(&trial, NOW);
            assert_eq!(told(&uplink), ("others", 50.0, NOT_KNOWN_US));
            assert_eq!(uplink.longer, longer.saturating_mul(2));
        }
        let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
        uplink.longer = 4;
        uplink.is_answered(&trial, NOW);
        assert_eq!((told(&uplink).0, uplink.longer), ("others", 1));
    }

    /// All connections stood still for a moment, and since then the node believes
    /// that the uplink takes next to nothing. Others fill its queue, so nothing is
    /// tried, and a burst at that speed is too short to say anything.
    #[test]
    fn a_limit_that_is_far_too_low_is_found_out() {
        for believes in [1.0, 2.0, 4.0] {
            let mut w = World::found(20.0, 3);
            w.others_us = 100_000.0;
            w.run(3_000, 15.0);
            w.uplink.sure = believes * MBIT;
            w.uplink.set(believes * MBIT, w.now as u64);
            w.run(3_000, 15.0);
            let found = w.found_so_far();
            assert!((17.0..23.0).contains(&found), "{believes}: {found}");
        }
    }

    /// The node cannot send all of a burst at once: some packets are not there yet.
    /// What others sent in between belongs to them.
    #[test]
    fn only_what_went_at_once_counts_in_a_burst() {
        let sent = [
            (0, 0),
            (1, 1_000),
            (2, 1_900),
            (9_000, 11_000),
            (9_001, 12_000),
        ];
        let line = in_a_burst(&sent);
        assert_eq!(at_once(&line, 20.0 * MBIT, 2_900), Some(EACH_MS));
        assert_eq!(at_once(&line, 20.0 * MBIT, 2_901), None);
        assert!(at_once(&line[3..], 20.0 * MBIT, 1_000).is_some(), "two");
        assert_eq!(at_once(&line[4..], 20.0 * MBIT, 0), None, "one");
    }

    /// Packets of 1,200 bytes: for whom, when they left and when they were through.
    fn these(line: impl IntoIterator<Item = (u64, u64, u64)>) -> Vec<InLine> {
        let each = line.into_iter().enumerate();
        let each = each.map(|(n, (who, left, through))| InLine {
            who,
            left,
            before: n as u64 * PACKET,
            through,
            alone: true,
        });
        each.collect()
    }

    /// All for one.
    fn in_a_burst(sent: &[(u64, u64)]) -> Vec<InLine> {
        these(sent.iter().map(|(left, through)| (1, *left, *through)))
    }

    /// Bytes a second, if one of `these` takes a millisecond.
    const EACH_MS: f64 = 1_200_000.0;

    /// Whoever waited longer than those behind it waited elsewhere, and says
    /// nothing of the uplink.
    #[test]
    fn who_was_held_up_elsewhere_does_not_count() {
        let mut line = these([
            (1, 0, 30_000),
            (2, 10, 2_900),
            (3, 20, 2_000),
            (2, 30, 3_000),
            (3, 40, 4_000),
        ]);
        let rate = came(line.clone(), u64::MAX, 2_000);
        assert_eq!(rate, Some(1.5 * EACH_MS), "three in 2 ms");
        assert_eq!(came(line.clone(), u64::MAX, 2_001), None);
        assert_eq!(came(line.clone(), 1_000, 1_000), Some(EACH_MS));
        in_order(&mut line);
        let says: Vec<_> = line.iter().map(|p| (p.through, p.alone)).collect();
        let first = [(2_000, false), (2_000, true), (2_000, true)];
        assert_eq!(says[..3], first);
        assert_eq!(says[3..], [(3_000, true), (4_000, true)]);
        // Nobody is behind the last ones to show that, but the one before them.
        let to_zero = [(0, 6_000, 36_000), (0, 7_000, 37_000)];
        let late = |n: u64| {
            (
                n % 3,
                n * 1_000,
                n * 1_000 + 30_000 * u64::from(n.is_multiple_of(3)),
            )
        };
        let mut line = these((0..6).map(late).chain(to_zero));
        in_order(&mut line);
        assert!(line.iter().all(|p| p.alone == (p.who != 0)));
        let mut line = these(to_zero);
        in_order(&mut line);
        assert!(line.iter().all(|p| p.alone), "there are no others");
    }

    /// The second of the peers says how long the queue is that they have in
    /// common.
    #[test]
    fn what_one_waited_for_is_its_own_queue() {
        let line = these([
            (1, 0, 9_000),
            (2, 0, 7_000),
            (1, 9_000, 9_100),
            (3, 9_000, 13_000),
            (2, 9_000, 9_100),
        ]);
        assert_eq!(waited(&line), Some(7_000));
        assert_eq!(waited(&line[..1]), None);
    }

    /// A radio hands over what it has every so often. A queue there has to be
    /// longer than its pauses. Once is no rule.
    #[test]
    fn a_queue_is_longer_than_the_pauses() {
        let through = [0, 1_000, 21_000, 22_000, 52_000, 53_000];
        let mut line = these(through.map(|through| (1, 0, through)));
        assert_eq!(pauses(&line, EACH_MS), 19_000);
        assert_eq!(pauses(&line[..4], EACH_MS), 0);
        // Nothing was there for so long.
        (line[2].left, line[4].left) = (20_000, 51_000);
        assert_eq!(pauses(&line, EACH_MS), 0);
        // And what one packet takes comes on top, a large one if there are such.
        let rate = 1_500_000.0;
        assert_eq!(least(rate, 19_000, 100.0), QUEUE_US + 19_000 + 1_000);
        assert_eq!(least(rate, 0, 30_000.0), QUEUE_US + 20_000);
    }

    /// Of what came at one moment the first counts, and it takes some moments to
    /// say how fast it came.
    #[test]
    fn what_comes_all_at_once_says_how_fast_all_the_same() {
        let line = these((0..12).map(|n| (1, 0, n / 3 * 10_000 + n % 3 * 100)));
        assert_eq!(speed(line.iter()), Some(0.3 * EACH_MS));
        assert_eq!(speed(line[..9].iter()), None);
    }

    /// The uplink takes no more, and a queue grows: that lets through as much as
    /// came since the trial began. The first of them had to wait for what was there
    /// before, or were let through because nothing was.
    #[test]
    fn what_a_trial_lets_through_shows_in_its_second_half() {
        let trial = Trial {
            since: 10_000,
            before: 0,
            until: 20_000,
            after: 0,
        };
        // A radio hands over what it has every 10 ms.
        let mut line = these([
            (1, 10_000, 19_000),
            (1, 10_500, 19_000),
            (1, 16_000, 25_000),
            (1, 17_000, 25_100),
            (1, 18_000, 35_000),
        ]);
        let half = |bytes: f64, us: f64| bytes * 1e6 / (us + BLUR_US as f64);
        assert_eq!(let_through(&line, &trial), half(2_400.0, 15_000.0));
        // One that was held up elsewhere says nothing.
        line[2].alone = false;
        assert_eq!(let_through(&line, &trial), half(4_800.0, 25_000.0));
        // Neither does one that left before.
        line[2].alone = true;
        line.push(InLine {
            left: 19_000,
            before: 6_000,
            through: 45_000,
            ..line[4]
        });
        (line[1].left, line[1].through) = (9_000, 9_500);
        assert_eq!(let_through(&line, &trial), half(2_400.0, 15_000.0));

        // Five are through at once, and one in a millisecond after that.
        let through = |n: u64| (n / 2).max(n.saturating_sub(4)) * 1_000 + n % 2 * 400;
        let line = these((0..20).map(|n| (1, 10_000 + n * 500, 10_000 + through(n))));
        let all = speed(line[1..].iter()).unwrap();
        assert_eq!(let_through(&line, &trial), all);
        assert!(all < 1.3 * EACH_MS, "{all}");
    }

    /// What two peers get in turn, twice as much as the uplink takes, from
    /// `from` on.
    fn too_much(from: u64, many: u64) -> impl Iterator<Item = (u64, u64, u64)> {
        (0..many).map(move |n| (n % 2, from + n * 500, from + n * 1_000))
    }

    /// How long a queue is, what it lets through, and what was sent meanwhile.
    #[test]
    fn a_queue_shows_what_it_lets_through() {
        let mut line = these(too_much(0, 40));
        let says = queue(&line, EACH_MS, PACKET as f64);
        assert_eq!((says.most, says.stands, says.pauses), (19_000, Some(0), 0));
        assert_eq!((says.rate, says.sent.round()), (EACH_MS, 2.0 * EACH_MS));
        // One is held up elsewhere.
        (line[39].through, line[38].alone) = (90_000, false);
        line[39].alone = false;
        assert_eq!(queue(&line, EACH_MS, PACKET as f64).most, 18_000);
        // It takes some packets, some time, and more than one peer.
        let none = |line: Vec<InLine>, takes: f64| {
            let says = queue(&line, takes, PACKET as f64);
            assert_eq!((says.most, says.rate), (0, 0.0));
            says.stands
        };
        assert_eq!(none(these(too_much(0, 10)), EACH_MS), Some(0));
        let few = [
            (0, 0, 0),
            (1, 100, 5_000),
            (0, 200, 10_000),
            (1, 300, 15_000),
        ];
        assert_eq!(none(these(few), 0.2 * EACH_MS), Some(0));
        let for_one = these(too_much(0, 40).map(|p| (1, p.1, p.2)));
        assert_eq!(none(for_one, EACH_MS), None);
        // A short one is none, however long it is there.
        let short = |n: u64| (n % 2, n * 1_000, n * 1_000 + 3_000);
        assert_eq!(none(these((0..40).map(short)), EACH_MS), Some(3_000));
    }

    /// One that stands is there for all of the last while, and not only since then.
    #[test]
    fn a_queue_stands_if_nobody_was_through_without_it() {
        let grows = too_much(0, 40).chain((40..80).map(|n| (n % 2, n * 1_000, n * 1_000 + 20_000)));
        let mut line = these(grows);
        assert_eq!(queue(&line, EACH_MS, 0.0).stands, Some(20_000));
        // Only one of them says so.
        line[25..].iter_mut().for_each(|p| p.who = 1);
        assert_eq!(queue(&line, EACH_MS, 0.0).stands, None);
    }

    /// A radio that pauses for 10 ms at times has no queue for that. And that
    /// the uplink has become slower is no pause.
    #[test]
    fn a_queue_takes_longer_than_the_pauses() {
        let through = |n: u64| n * 1_000 + n / 5 * 10_000;
        let line = |many: u64| these((0..many).map(|n| (n % 2, n * 500, through(n))));
        let says = queue(&line(15), EACH_MS, PACKET as f64);
        assert_eq!((says.rate, says.pauses), (0.0, 10_000));
        assert!(queue(&line(20), EACH_MS, PACKET as f64).rate > 0.0);
        let slower = these((0..40).map(|n| (n % 2, n * 500, n * 2_000)));
        let says = queue(&slower, EACH_MS, PACKET as f64);
        assert_eq!((says.rate, says.pauses), (0.5 * EACH_MS, 0));
    }

    /// The node sent eleven packets every 20 ms, and had nothing in between. By
    /// then the uplink had let through what it had. If it was busy for 100 ms in
    /// all, that says what it takes.
    fn every_so_often(many: u64) -> Vec<(u64, u64, u64)> {
        let at = |k| (0..11).map(move |n| (n % 2, k * 20_000, k * 20_000 + n * 1_000));
        (0..many).flat_map(at).collect()
    }

    #[test]
    fn an_uplink_that_was_busy_says_what_it_takes() {
        let busy = |line: &[(u64, u64, u64)]| busy(these(line.iter().copied()), PACKET as f64);
        // Of the last one nobody knows whether all has come that was sent.
        assert_eq!(busy(&every_so_often(10)), None);
        assert_eq!(busy(&every_so_often(11)), Some((EACH_MS, true)));
        // Of the first one nobody knows what was there before.
        let mut line = every_so_often(11);
        line[..11].iter_mut().for_each(|p| p.2 += 2_000);
        assert_eq!(busy(&line), None);
        // Once the uplink had to wait for the node, and once two packets were
        // through faster: it takes some time to say something.
        let mut line = every_so_often(13);
        line[11 * 12 + 1..].iter_mut().for_each(|p| p.2 += 1_500);
        line.extend([
            (0, 252_000, 252_000),
            (1, 252_000, 252_500),
            (0, 290_000, 290_000),
        ]);
        line.push((1, 330_000, 330_000));
        assert_eq!(busy(&line), Some((EACH_MS, true)));
        // Five are through in no time.
        let five = |n: u64| (n % 2, n / 5 * 20_000, n / 5 * 20_000 + n % 5 * 1_000);
        assert_eq!(busy(&(0..200).map(five).collect::<Vec<_>>()), None);
        // Every time the last but one is through last, or a radio starts late.
        let mut line = every_so_often(11);
        for some in line.chunks_mut(11) {
            (some[9].2, some[10].2) = (some[10].2, some[9].2);
        }
        assert_eq!(busy(&line), Some((EACH_MS, true)));
        let mut line = every_so_often(12);
        line.chunks_mut(11).for_each(|some| some[0].2 += 1_000);
        assert_eq!(busy(&line), Some((EACH_MS, true)));
    }

    /// If it always had something to do, it says so if it was for 100 ms.
    #[test]
    fn an_uplink_that_is_never_done_says_what_it_takes() {
        let one = |n: u64| (n % 2, n * 1_000, n * 1_000 + 5_000);
        let line = |many: u64| these((0..many).map(one));
        assert_eq!(busy(line(100), PACKET as f64), None);
        assert_eq!(busy(line(101), PACKET as f64), Some((EACH_MS, false)));
        // Of several such times the best one counts.
        let slower = (100..151).map(|n| (n % 2, n * 2_000, n * 2_000 + 5_000));
        let both = these((0..101).map(one).chain(slower));
        assert_eq!(busy(both, PACKET as f64), Some((EACH_MS, false)));
        // They are two all the same if one that left in the first waited elsewhere until
        // the second.
        let waits = (2, 119_000, 150_000);
        let both = (0..120).map(one).chain([waits]).chain((140..260).map(one));
        assert_eq!(busy(these(both), PACKET as f64), Some((EACH_MS, false)));
    }

    /// A radio hands over what it has every 20 ms, and the queue is no longer than
    /// that.
    #[test]
    fn a_radio_that_pauses_needs_no_limit() {
        let twenty = |every: u64, wait: u64| {
            let twenty = move |n: u64| (n % 2, n / 20 * every, n / 20 * every + n % 20 / 10 * wait);
            busy(these((0..200).map(twenty)), PACKET as f64)
        };
        assert_eq!(twenty(40_000, 20_000), None);
        // The way behind it is as long as that, and it had something to do.
        let slow = |n: u64| {
            (
                n % 2,
                n / 20 * 60_000,
                n / 20 * 60_000 + n % 20 / 5 * 10_000,
            )
        };
        let (rate, _) = busy(these((0..200).map(slow)), PACKET as f64).unwrap();
        assert!((0.6..0.7).contains(&(rate / EACH_MS)), "{rate}");
    }

    /// The node lets the packets for three peers go by turns, and what is for one
    /// goes in one piece. That makes the burst no faster, nor slower. Neither does it
    /// if some are late: most of them say how fast it was.
    #[test]
    fn a_burst_may_leave_in_another_order() {
        // 1,200 bytes take 1 ms at 9.6 Mbit/s.
        let at = |peer: u64, n: u64, each: u64| 1_000 * (peer * each + n);
        let few = [
            (0, 0),
            (0, 1),
            (1, 0),
            (0, 2),
            (1, 1),
            (2, 0),
            (1, 2),
            (2, 1),
            (2, 2),
        ];
        let few: Vec<(u64, u64)> = few.iter().map(|(peer, n)| (0, at(*peer, *n, 3))).collect();
        let burst = at_once(&in_a_burst(&few), 20.0 * MBIT, 3_000).unwrap() / MBIT;
        assert!((9.5..9.7).contains(&burst), "{burst}");
        for by in [1_000, 20_000] {
            let late = |n: u64| (0, 1_000 * n + by * u64::from(n.is_multiple_of(3)));
            let line: Vec<(u64, u64)> = (0..12).map(late).collect();
            let burst = at_once(&in_a_burst(&line), 20.0 * MBIT, 3_000);
            assert_eq!(burst, Some(EACH_MS), "{by} us late");
        }
        // The last came first.
        let line: Vec<(u64, u64)> = (0..12).map(|n| (0, 12_000 - 1_000 * n)).collect();
        assert_eq!(at_once(&in_a_burst(&line), 20.0 * MBIT, 3_000), None);
    }

    /// It takes a packet a millisecond as far as is known.
    fn known(whose: Whose, trying: Try) -> Uplink {
        let mut uplink = Uplink {
            whose,
            trying,
            sure: EACH_MS,
            ..Uplink::default()
        };
        uplink.set(EACH_MS, 0);
        uplink
    }

    fn not_known_whose(most_likely: bool) -> Whose {
        Whose::Unknown {
            rate: 0.5 * EACH_MS,
            since: 0,
            most_likely,
            was_gone: false,
        }
    }

    const NOT_YET: Try = Try::Pause { until: u64::MAX };

    /// A call lacks room if something of it had to wait all the time for a while.
    #[test]
    fn a_call_lacks_room_if_it_waits_for_long() {
        let mut uplink = known(Whose::Own, NOT_YET);
        let mut lacks_room = |ms: u64, waits| {
            uplink.on_sent(0, 100, waits, ms * 1_000);
            uplink.a_call_lacks_room(ms * 1_000)
        };
        assert!(!lacks_room(100, Waits::Calls));
        assert!(!lacks_room(129, Waits::Calls));
        assert!(lacks_room(130, Waits::Calls));
        assert!(!lacks_room(131, Waits::Files));
        assert!(!lacks_room(140, Waits::Calls));
        assert!(!lacks_room(171, Waits::Nothing));
    }

    /// Whether the uplink takes more is tried when something waits, and until there
    /// would be a queue that shows.
    #[test]
    fn it_is_tried_for_as_long_as_it_takes_to_show() {
        let mut uplink = known(Whose::Own, Try::Pause { until: 0 });
        uplink.on_sent(0, 1_200, Waits::Nothing, 0);
        assert!(matches!(uplink.trying, Try::Pause { .. }));
        // Half as much again as the uplink takes makes a queue of 400 bytes a
        // packet, and it shows with 3,250 us. Half of that comes on top.
        for n in 0..13 {
            assert!(!matches!(uplink.trying, Try::Over(..)), "{n}");
            let sent = 1_200 * (n + 1);
            uplink.newest = (n * 667, sent, 0);
            uplink.on_sent(sent, 1_200, Waits::Files, n * 667);
        }
        let Try::Over(trial) = uplink.trying else {
            panic!("it is over");
        };
        assert_eq!((trial.since, trial.until), (0, 12 * 667));
        assert_eq!((trial.before, trial.after), (1_200, 13 * 1_200));
    }

    /// What a packet takes at the uplink is no queue, and a large one takes more. Who
    /// sends such at times has them in mind for a while.
    #[test]
    fn a_queue_is_longer_than_a_large_packet_takes() {
        let mut uplink = known(Whose::Own, NOT_YET);
        assert_eq!(uplink.least(EACH_MS), QUEUE_US + 1_250);
        uplink.on_sent(0, 12_000, Waits::Nothing, 0);
        assert_eq!(uplink.least(EACH_MS), QUEUE_US + 10_000);
        for _ in 0..100 {
            uplink.on_sent(0, 1_200, Waits::Nothing, 0);
        }
        assert!((3_500..3_800).contains(&(uplink.least(EACH_MS) - QUEUE_US)));
    }

    /// If there is too little for that, it is over all the same.
    #[test]
    fn a_trial_takes_so_long_at_the_most() {
        let trial = Trial {
            since: 0,
            before: 0,
            until: 0,
            after: 0,
        };
        for (whose, most) in [
            (Whose::Own, TRIAL_MAX_US),
            (not_known_whose(true), BURST_MAX_US),
        ] {
            let mut uplink = known(whose, Try::On(trial, f64::MAX));
            uplink.sent = 5_000;
            uplink.limit(most);
            assert!(matches!(uplink.trying, Try::On(..)));
            uplink.limit(most + 1);
            let Try::Over(trial) = uplink.trying else {
                panic!("it is over");
            };
            assert_eq!((trial.until, trial.after), (most + 1, 5_000));
        }
    }

    /// Before the first burst the node sends less for a while, however short the
    /// queue is and whoever fills it, and before any other one only if that is long
    /// and most likely its own.
    #[test]
    fn what_goes_at_once_for_the_first_time_is_gathered() {
        for (sure, most_likely) in [(0.0, true), (0.0, false), (EACH_MS, true), (EACH_MS, false)] {
            let mut uplink = known(not_known_whose(most_likely), Try::Pause { until: 0 });
            uplink.sure = sure;
            let gathers = sure == 0.0;
            let limit = uplink.limit(0).unwrap() / EACH_MS;
            assert_eq!(limit == LEAST, gathers, "{limit}");
            let mut now = 0;
            while matches!(uplink.trying, Try::Pause { .. }) {
                uplink.on_sent(0, 1_000, Waits::Calls, now);
                now += 1_000;
            }
            assert_eq!(now - 1_000, if gathers { WAIT_US } else { 0 });
            assert_eq!(uplink.limit(now), Some(EACH_MS * BURST));
        }
    }

    /// While it is not known who fills the queue, the node sends as much as that
    /// lets through, for a while. It does not if others are there most likely. And
    /// only its own queue is a reason to send less.
    #[test]
    fn what_may_be_sent_depends_on_whose_the_queue_is() {
        let limit = |whose, queued, now| {
            let mut uplink = known(whose, NOT_YET);
            uplink.newest = (now, 0, queued);
            assert_eq!(uplink.usual_limit(), Some(EACH_MS * USED));
            uplink.limit(now).unwrap() / EACH_MS
        };
        let doubt = |now| limit(not_known_whose(false), 0, now);
        assert_eq!((doubt(0), doubt(DOUBT_US - 1)), (0.5 * USED, 0.5 * USED));
        assert_eq!(doubt(DOUBT_US), USED);
        assert_eq!(limit(not_known_whose(true), 50_000, 0), USED);
        assert_eq!(limit(Whose::Others { ask_at: 0 }, 50_000, 0), USED);
        assert_eq!(limit(Whose::Own, 0, 0), USED);
        assert_eq!(limit(Whose::Own, 11_000, 0), USED - 0.2);
        assert_eq!(limit(Whose::Own, 50_000, 0), LEAST);
    }

    /// What a session says: whose it is, whether of a full packet, when that left,
    /// how long it took and how long it takes without a queue.
    fn says(uplink: &mut Uplink, who: u64, full: bool, times: (u64, i64, i64), now: u64) {
        let (left_us, there_us, least_us) = times;
        let packet = Through {
            left_us,
            before: left_us,
            there_us,
            least_us,
            full,
        };
        uplink.on_through(who, who, packet, now);
    }

    /// It keeps no more than it needs: so many packets, and of nobody who said
    /// nothing for a while. If no limit is needed it looks at nothing for a while.
    #[test]
    fn it_does_not_remember_all_that_it_heard() {
        let mut uplink = known(Whose::Own, NOT_YET);
        for n in 0..3 * SAMPLES_MAX as u64 {
            says(&mut uplink, n / 2, true, (n, 0, 0), n);
        }
        assert_eq!(uplink.samples.len(), SAMPLES_MAX);
        assert_eq!(uplink.samples[0].packet.left_us, 2 * SAMPLES_MAX as u64);
        assert_eq!(uplink.least.len(), 3 * SAMPLES_MAX / 2);
        let later = 3 * LEAST_AGE_US;
        says(&mut uplink, 0, true, (later, 0, 0), later);
        assert_eq!(uplink.least.len(), 1);
        uplink.samples.clear();
        uplink.set(1.01 * PLENTY, later);
        assert!(uplink.takes.is_none());
        says(&mut uplink, 0, true, (later, 0, 0), later + PLENTY_US - 1);
        assert_eq!(uplink.samples.len(), 0);
        says(&mut uplink, 0, true, (later, 0, 0), later + PLENTY_US);
        assert_eq!(uplink.samples.len(), 1);
        // Until there is a limit it matters more how far back they go: of each session
        // every other one stays.
        let mut uplink = Uplink::default();
        for n in 0..=SAMPLES_MAX as u64 {
            says(&mut uplink, n % 2, true, (n, 0, 0), 0);
        }
        let kept = uplink.samples.iter().map(|s| s.packet.left_us);
        let some = (0..SAMPLES_MAX as u64).filter(|n| n % 4 < 2);
        assert!(kept.eq(some.chain([SAMPLES_MAX as u64])));
    }

    /// They may have left through several sockets, and in another order than the
    /// node let them go. None was through before it left.
    #[test]
    fn what_left_in_another_order_is_in_line() {
        let mut uplink = Uplink {
            look_at: u64::MAX,
            ..Uplink::default()
        };
        for (before, left, there) in [(2_400, 90, 5), (1_200, 120, 5), (0, 100, 40)] {
            let packet = Through {
                left_us: left,
                before,
                there_us: there,
                ..Through::default()
            };
            uplink.on_through(before, before, packet, 200);
        }
        let line = uplink.line(200, LATELY_US, true);
        let line: Vec<_> = line.iter().map(|p| (p.before, p.left, p.through)).collect();
        assert_eq!(line, [(0, 100, 140), (1_200, 120, 125), (2_400, 120, 120)]);
    }

    /// Small packets take less time, each another. They count if there are not full
    /// ones of several peers. And what a session knows by now holds for what it
    /// said before, for those of the same kind.
    #[test]
    fn small_packets_count_if_there_are_no_others() {
        let mut uplink = Uplink {
            look_at: u64::MAX,
            ..Uplink::default()
        };
        says(&mut uplink, 1, true, (100, 9_000, 5_000), 200);
        says(&mut uplink, 2, false, (110, 9_000, 1_000), 200);
        let who = |uplink: &Uplink, all| -> Vec<(u64, u64)> {
            let line = uplink.line(200, LATELY_US, all);
            line.iter().map(|p| (p.who, p.through - p.left)).collect()
        };
        assert_eq!(who(&uplink, false), [(1, 4_000), (2, 8_000)]);
        says(&mut uplink, 3, true, (120, 9_000, 2_000), 200);
        assert_eq!(who(&uplink, false), [(1, 4_000), (3, 7_000)]);
        assert_eq!(who(&uplink, true), [(1, 4_000), (2, 8_000), (3, 7_000)]);
        says(&mut uplink, 2, true, (130, 9_000, 3_000), 200);
        says(&mut uplink, 1, true, (140, 9_000, 4_000), 200);
        let all = [(1, 5_000), (2, 8_000), (3, 7_000), (2, 6_000), (1, 5_000)];
        assert_eq!(who(&uplink, true), all);
    }

    /// The node had nothing for a burst, or no answer came. Then that is asked
    /// another time, and until then it goes on with what it had.
    #[test]
    fn who_fills_the_queue_is_not_asked_for_ever() {
        for trying in [NOT_YET, Try::Over(asks(1.0, 1.0, 1.0).1)] {
            let mut uplink = known(not_known_whose(false), trying);
            let ends = ANSWER_MAX_US + 1;
            says(&mut uplink, 1, true, (1_000, 0, 0), ends - 1);
            assert!(matches!(uplink.whose, Whose::Unknown { .. }));
            uplink.look_at = 0;
            uplink.pause = PAUSE_MAX_US;
            says(&mut uplink, 1, true, (1_000, 0, 0), ends);
            let Whose::Others { ask_at } = uplink.whose else {
                panic!("it is not known");
            };
            assert_eq!(ask_at, ends + NOT_KNOWN_US);
            let Try::Pause { until } = uplink.trying else {
                panic!("nothing is tried");
            };
            assert_eq!((until, uplink.pause), (ends + PAUSE_US, PAUSE_US));
        }
    }

    /// It learns of these packets as they come through, until then. The way takes no
    /// time. To ten and those above it sends small ones.
    fn hears(uplink: &mut Uplink, line: impl IntoIterator<Item = (u64, u64, u64)>, until: u64) {
        let mut line = these(line);
        line.sort_by_key(|p| p.through);
        for p in line.into_iter().filter(|p| p.through <= until) {
            let packet = Through {
                left_us: p.left,
                before: p.before,
                there_us: (p.through - p.left) as i64,
                least_us: 0,
                full: p.who < 10,
            };
            uplink.look_at = u64::MAX;
            uplink.on_through(p.who, p.who, packet, p.through);
        }
    }

    /// The packets of two peers leave every `each` us, and wait for so long.
    fn waiting(each: u64, wait: impl Fn(u64) -> u64) -> impl Iterator<Item = (u64, u64, u64)> {
        (0..)
            .map(move |n| (n % 2, n * each, n * each + wait(n * each)))
            .take(400)
    }

    /// The node asks who fills a queue if that lets less through than the uplink
    /// takes. One that was not there all the time is only for the node to answer for
    /// if it sent nearly as much as it may.
    #[test]
    fn a_short_queue_of_others_is_no_reason_to_ask() {
        for (stands_for, asks) in [(60_000, false), (70_000, true)] {
            let mut uplink = known(Whose::Own, NOT_YET);
            let since = 200_000 - stands_for;
            let line = waiting(2_000, |at| if at < since { 0 } else { 15_000 });
            hears(&mut uplink, line, 200_000);
            uplink.look(200_000);
            assert_eq!(matches!(uplink.whose, Whose::Unknown { .. }), asks);
        }
    }

    /// A queue that does not go away is asked about as well if it is too little to
    /// show what it lets through, after a while.
    #[test]
    fn a_queue_that_stays_is_asked_about() {
        for (since, asks) in [(450_000 - STAYS_US, false), (449_999 - STAYS_US, true)] {
            let mut uplink = known(Whose::Own, NOT_YET);
            hears(&mut uplink, waiting(30_000, |_| 40_000), 500_000);
            uplink.stands = Some(since);
            uplink.look(500_000);
            assert_eq!((uplink.newest.0, uplink.lets), (450_000, f64::MAX));
            let rate = match uplink.whose {
                Whose::Unknown { rate, .. } => Some(rate),
                _ => None,
            };
            assert_eq!(rate, asks.then_some(EACH_MS));
        }
    }

    /// One peer alone says nothing of the uplink, for the queue may be on its own
    /// line. Nor does it make the others hide theirs who tell after it.
    #[test]
    fn the_queue_of_one_peer_is_not_that_of_all() {
        // And one of these two has another one on its own.
        for (peers, own, stands) in [(1, 0, None), (2, 0, Some(100_000)), (2, 20_000, None)] {
            let mut uplink = known(Whose::Own, NOT_YET);
            let wait = |n| 30_000 + n % peers * own;
            let line = (0..101).map(|n| (n % peers, n * 1_000, n * 1_000 + wait(n)));
            hears(&mut uplink, line, u64::MAX);
            uplink.look(130_000);
            assert_eq!((uplink.seen, uplink.stands), (100_000, stands));
        }
        // The node begins to look when there is one.
        let mut uplink = Uplink::default();
        for p in these(waiting(1_000, |_| 30_000)) {
            let packet = Through {
                left_us: p.left,
                before: p.before,
                there_us: 30_000,
                full: true,
                ..Through::default()
            };
            uplink.on_through(p.who, p.who, packet, p.through);
        }
        assert_eq!(uplink.takes, Some(EACH_MS));
    }

    /// What came through lately is what the node goes by when it asks again.
    #[test]
    fn it_asks_with_what_came_through_lately() {
        let mut uplink = known(Whose::Others { ask_at: 0 }, NOT_YET);
        hears(&mut uplink, waiting(2_000, |_| 15_000), 200_000);
        uplink.look(200_000);
        let Whose::Unknown { rate, .. } = uplink.whose else {
            panic!("it asks");
        };
        assert_eq!(rate, 0.5 * EACH_MS);
    }

    /// While a burst is on its way it does not matter that no queue is there: the
    /// next answer says more.
    #[test]
    fn who_waits_for_an_answer_waits_for_it() {
        let trial = asks(1.0, 1.0, 1.0).1;
        for (trying, waits) in [(NOT_YET, false), (Try::Over(trial), true)] {
            let mut uplink = known(not_known_whose(true), trying);
            if let Try::Over(trial) = &mut uplink.trying {
                trial.until = 400_000;
            }
            hears(&mut uplink, waiting(1_000, |_| 0), GONE_US + 1_000);
            uplink.look(GONE_US + 1_000);
            assert_eq!(matches!(uplink.whose, Whose::Unknown { .. }), waits);
        }
    }

    /// That it was gone in between is not forgotten.
    #[test]
    fn whether_the_queue_was_gone_is_known_when_the_answer_comes() {
        for (wait, gone) in [(15_000, false), (0, true)] {
            let mut uplink = known(not_known_whose(true), NOT_YET);
            hears(&mut uplink, waiting(2_000, |_| wait), 150_000);
            uplink.look(150_000);
            let Whose::Unknown { was_gone, .. } = uplink.whose else {
                panic!("no answer came");
            };
            assert_eq!(was_gone, gone);
        }
    }

    /// Two of three peers have a slow line, and all that they get waits there.
    #[test]
    fn who_is_slow_to_receive_is_no_reason_to_send_less() {
        let slow = |many: u64| (0..many).map(|n| (n % 3, n * 1_000, n * 1_000 + n % 3 * 20_000));
        let mut uplink = known(Whose::Own, NOT_YET);
        hears(&mut uplink, slow(400), 200_000);
        uplink.look(200_000);
        assert!(matches!(uplink.whose, Whose::Own));
        assert_eq!((uplink.takes, uplink.lets), (Some(EACH_MS), f64::MAX));
        // The last one is for one of these two, and does not say how long the queue
        // at the uplink is.
        let mut uplink = known(Whose::Own, NOT_YET);
        hears(&mut uplink, slow(200), u64::MAX);
        uplink.look(240_000);
        assert_eq!(uplink.newest, (198_000, 198 * PACKET, 0));
    }

    /// A queue lets through what it lets through, and by then it is shorter.
    #[test]
    fn a_queue_gets_shorter_as_fast_as_it_lets_through() {
        let mut uplink = known(Whose::Others { ask_at: u64::MAX }, NOT_YET);
        hears(&mut uplink, waiting(2_000, |_| 8_000), 200_000);
        uplink.look(200_000);
        assert_eq!(uplink.lets, 0.5 * EACH_MS);
        // Ten packets went since the one that waited for 20 ms.
        (uplink.newest, uplink.sent) = ((0, 0, 20_000), 10 * PACKET);
        let after = |uplink: &Uplink, us| uplink.queue_now(EACH_MS, us);
        assert_eq!(
            [0, 10_000, 50_000].map(|us| after(&uplink, us)),
            [40_000.0, 30_000.0, 0.0]
        );
        uplink.lets = f64::MAX;
        assert_eq!(
            [0, 10_000, 50_000].map(|us| after(&uplink, us)),
            [30_000.0, 20_000.0, 0.0]
        );
    }

    /// What is tried makes a queue, and that is none that says what gets through.
    #[test]
    fn the_queue_of_a_trial_says_nothing_until_it_is_over() {
        let trial = asks(1.0, 1.0, 1.0).1;
        let mut uplink = known(Whose::Own, Try::On(trial, f64::MAX));
        hears(&mut uplink, waiting(2_000, |_| 8_000), 200_000);
        uplink.look(200_000);
        assert!(matches!(uplink.whose, Whose::Own));
        assert_eq!((uplink.takes, uplink.lets), (Some(EACH_MS), f64::MAX));
        // Not even if it gets longer, unless it is much longer than what is tried makes.
        for (most, asks) in [(8_500, false), (15_000, true)] {
            let mut uplink = known(Whose::Own, Try::On(trial, f64::MAX));
            let wait = |left: u64| most * left.saturating_sub(30_000).min(170_000) / 170_000;
            hears(&mut uplink, waiting(1_100, wait), 210_000);
            uplink.look(200_000);
            assert_eq!(
                matches!(uplink.whose, Whose::Unknown { .. }),
                asks,
                "{most}"
            );
        }
    }

    /// What all packets say together counts while nothing is tried, or when it is
    /// asked whose the queue is. What is tried shows for itself.
    #[test]
    fn what_is_tried_is_not_cut_short() {
        let trial = asks(1.0, 1.0, 1.0).1;
        for (whose, trying, counts) in [
            (Whose::Own, NOT_YET, true),
            (Whose::Own, Try::On(trial, f64::MAX), false),
            (not_known_whose(false), Try::On(trial, f64::MAX), true),
        ] {
            let mut uplink = known(whose, trying);
            uplink.sure = 20.5 * MBIT;
            uplink.set(20.5 * MBIT, 0);
            uplink.nobody_until = NOW + 1;
            say_together(&mut uplink, 20.0, 0.0, NOW);
            uplink.look(NOW);
            let takes = if counts { 20.0 } else { 20.5 };
            assert!((uplink.takes.unwrap() / MBIT - takes).abs() < 0.1);
        }
    }

    /// If there was no queue for a while the others are gone, and the next one is not
    /// most likely theirs.
    #[test]
    fn others_are_gone_if_there_was_no_queue_for_a_while() {
        for (now, gone) in [(200_000, false), (202_000, true)] {
            let mut uplink = known(Whose::Others { ask_at: u64::MAX }, NOT_YET);
            uplink.others_until = u64::MAX;
            hears(&mut uplink, waiting(2_000, |_| 0), now);
            uplink.look(now);
            assert_eq!(matches!(uplink.whose, Whose::Own), gone);
            assert_eq!(uplink.others_until == 0, gone);
        }
    }

    /// The pauses of a radio count from then on.
    #[test]
    fn a_limit_knows_the_pauses_of_the_uplink() {
        let mut uplink = known(Whose::Own, NOT_YET);
        let radio = |n: u64| (n % 2, n * 500, n * 1_000 + n / 5 * 10_000);
        hears(&mut uplink, (0..15).map(radio), 60_000);
        uplink.look(60_000);
        assert_eq!(uplink.pauses, 10_000);
    }

    /// Others are as good as gone if as much comes through as the uplink takes. But
    /// a call that needs more than that says that they are not.
    #[test]
    fn others_that_take_nothing_away_are_as_good_as_gone() {
        for (waits, gone) in [
            (Waits::Nothing, true),
            (Waits::Files, true),
            (Waits::Calls, false),
        ] {
            let mut uplink = known(Whose::Others { ask_at: u64::MAX }, NOT_YET);
            for n in 0..200 {
                uplink.look_at = u64::MAX;
                uplink.on_sent(1_200 * n, 1_200, waits, n * 1_000);
                let packet = Through {
                    left_us: n * 1_000,
                    before: 1_200 * n,
                    there_us: 30_000,
                    least_us: 0,
                    full: true,
                };
                uplink.on_through(n % 2, n % 2, packet, n * 1_000);
            }
            assert!(matches!(uplink.whose, Whose::Others { .. }));
            uplink.look(200_000);
            assert_eq!(matches!(uplink.whose, Whose::Own), gone, "{waits:?}");
        }
    }

    /// While others are there the uplink takes more, or less, and that shows when
    /// they are asked for again.
    #[test]
    fn what_changes_while_others_are_there_is_found() {
        for (takes, offers) in [(40.0, 45.0), (12.0, 25.0)] {
            let mut w = World::found(20.0, 3);
            w.others_us = 100_000.0;
            w.run(3_000, 15.0);
            assert!((18.0..22.0).contains(&w.found_so_far()));
            w.takes = takes * MBIT;
            w.run(6_000, offers);
            let found = w.found_so_far() / takes;
            assert!((0.9..1.1).contains(&found), "{takes}: {found}");
        }
    }

    /// The packets do not say it together. The queue was there all the time when a
    /// limit is found, and so it may be that of others. The node asks at once, does
    /// not send less until it knows, and if it asked before does so only after a
    /// while. If the queue was gone in between it is its own.
    #[test]
    fn a_first_limit_may_be_that_of_others() {
        let six = |n: u64| (n % 2, n / 6 * 5_000, n * 1_000 + 5_000);
        let never_done: Vec<_> = (0..102).map(six).collect();
        for (line, asks) in [(never_done, true), (every_so_often(11), false)] {
            let mut uplink = Uplink {
                look_at: u64::MAX,
                ..Uplink::default()
            };
            // Most of them are small.
            let line = line.into_iter().enumerate();
            let small = |n| if n % 11 < 3 { 0 } else { 10 };
            let line = line.map(|(n, (who, left, through))| (who + small(n), left, through));
            hears(&mut uplink, line, u64::MAX);
            let now = uplink.samples.back().unwrap().at;
            uplink.others_until = now + 1;
            uplink.find(now);
            assert_eq!(uplink.takes.is_none(), asks);
            (uplink.takes, uplink.others_until) = (None, 0);
            uplink.pause = PAUSE_MAX_US;
            uplink.find(now);
            assert_eq!((uplink.takes, uplink.pause), (Some(EACH_MS), 0));
            assert!(matches!(uplink.trying, Try::Pause { until } if until == now));
            assert_eq!(uplink.sure, if asks { 0.0 } else { EACH_MS });
            let likely = matches!(
                uplink.whose,
                Whose::Unknown {
                    most_likely: true,
                    ..
                }
            );
            assert_eq!(likely, asks);
            let until = if asks { now + AGAIN_US } else { 0 };
            assert_eq!(uplink.others_until, until);
        }
    }

    /// Two peers say what a line lets through that takes so much and of which others
    /// send so much, Mbit/s, of 160 ms before `until`. What the node sends goes up and
    /// down, so that all of them together know both.
    fn say_together(uplink: &mut Uplink, takes: f64, others: f64, until: u64) {
        uplink.samples.clear();
        for who in 0..2 {
            uplink
                .least
                .insert((who, true), Least::new(0, false, until));
        }
        let own = 1.0 - others / takes;
        let (mut sent, mut since) = (0, 0.0);
        while since < 160_000.0 {
            let queued = 20_000.0 + sent as f64 * 1e6 / (takes * MBIT) - own * since;
            let who = sent / PACKET % 2;
            uplink.samples.push_back(Sample {
                who,
                session: who,
                at: until,
                packet: Through {
                    left_us: until - 200_000 + since as u64,
                    before: sent,
                    there_us: queued as i64,
                    least_us: 0,
                    full: true,
                },
            });
            sent += PACKET;
            let varies = if since % 40_000.0 < 20_000.0 {
                1.5
            } else {
                0.5
            };
            since += PACKET as f64 * 1e6 / (varies * own * takes * MBIT);
        }
    }

    /// What all packets say together is the first limit, whoever fills the queue, and
    /// they say that as well. If nobody else does, that holds for a while.
    #[test]
    fn what_all_packets_say_together_is_the_first_limit() {
        for (others, whose, until, nobody_until) in [
            (0.0, "own", 0, NOW + NOBODY_US),
            (8.0, "others", NOW + 2 * AGAIN_US, 0),
        ] {
            let mut uplink = Uplink::default();
            say_together(&mut uplink, 20.0, others, NOW);
            // Whether others were there most likely does not matter.
            (uplink.others_until, uplink.heard) = (NOW + 1, Some(1.0));
            uplink.look(NOW);
            assert_eq!((told(&uplink).0, told(&uplink).1), (whose, 20.0));
            assert_eq!(Some(uplink.sure), uplink.takes);
            assert_eq!(uplink.others_until, until);
            assert_eq!(uplink.nobody_until, nobody_until);
            assert_eq!((uplink.pause, uplink.heard), (PAUSE_US, None));
        }
    }

    /// Once there is a limit they change it if nobody else is there. Beside others
    /// what comes through goes by what the node does, and that blurs it.
    #[test]
    fn beside_others_they_do_not_change_a_limit() {
        for (others, takes, nobody) in [(0.0, 20.0, true), (8.0, 30.0, false)] {
            let (mut uplink, _) = asks(30.0, 20.0, 20.0);
            uplink.nobody_until = NOW + 1;
            say_together(&mut uplink, 20.0, others, NOW);
            assert_eq!(uplink.is_told(NOW), nobody);
            assert_eq!(told(&uplink).1, takes);
            assert_eq!(
                uplink.nobody_until,
                if nobody { NOW + NOBODY_US } else { 0 }
            );
        }
    }

    /// If they say that the uplink takes less the node sends less at once, but what
    /// is certain changes only when they still say so after a while: others may look
    /// like nobody for a moment.
    #[test]
    fn that_it_takes_less_is_certain_after_a_while() {
        let says = |uplink: &mut Uplink, takes, now| {
            say_together(uplink, takes, 0.0, now);
            assert!(uplink.is_told(now));
            assert!((uplink.takes.unwrap() / MBIT - takes).abs() < 0.1);
            (uplink.sure / MBIT).round()
        };
        let mut uplink = known(Whose::Own, NOT_YET);
        uplink.sure = 40.0 * MBIT;
        assert_eq!(says(&mut uplink, 20.0, NOW), 40.0);
        assert_eq!(says(&mut uplink, 21.0, NOW + STILL_US - 1), 40.0);
        assert_eq!(says(&mut uplink, 22.0, NOW + STILL_US), 22.0);
        // It was not so in between, and it is only a little less.
        let mut uplink = known(Whose::Own, NOT_YET);
        uplink.sure = 40.0 * MBIT;
        assert_eq!(says(&mut uplink, 20.0, NOW), 40.0);
        assert_eq!(says(&mut uplink, 39.0, NOW + 10_000), 39.0);
        assert_eq!(says(&mut uplink, 20.0, NOW + STILL_US), 39.0);
        assert_eq!(says(&mut uplink, 60.0, NOW + STILL_US + 1), 60.0);
        // Others were there in between.
        let mut uplink = known(Whose::Own, NOT_YET);
        uplink.sure = 40.0 * MBIT;
        assert_eq!(says(&mut uplink, 20.0, NOW), 40.0);
        say_together(&mut uplink, 20.0, 8.0, NOW + 10_000);
        assert!(!uplink.is_told(NOW + 10_000));
        assert_eq!(says(&mut uplink, 20.0, NOW + STILL_US), 40.0);
    }

    /// The uplink took more a while ago, and has had something to do ever since.
    #[test]
    fn what_all_said_a_while_ago_does_not_count() {
        for (ago, counts) in [(TOLD_US, true), (TOLD_US + 1, false)] {
            let mut uplink = known(Whose::Own, NOT_YET);
            say_together(&mut uplink, 40.0, 0.0, NOW);
            uplink.samples.back_mut().unwrap().packet.there_us = 1_000_000;
            let old = core::mem::take(&mut uplink.samples);
            let sent = old.back().unwrap().packet.before + PACKET;
            say_together(&mut uplink, 20.0, 0.0, NOW + ago);
            for s in &mut uplink.samples {
                s.packet.before += sent;
            }
            for s in old.into_iter().rev() {
                uplink.samples.push_front(s);
            }
            assert_eq!(uplink.is_told(NOW + ago), !counts);
        }
    }

    /// A burst says nothing. What is certain is the limit again. If all packets said
    /// a moment ago that nobody else is there, the queue is the node's own, and it
    /// goes on sending less until that is gone.
    #[test]
    fn a_burst_that_says_nothing_does_not_bring_others() {
        for (nobody_until, whose) in [(NOW, "others"), (NOW + 1, "own")] {
            let (mut uplink, trial) = asks(50.0, 25.0, 50.0);
            uplink.set(30.0 * MBIT, 0);
            uplink.nobody_until = nobody_until;
            uplink.samples.retain(|s| s.packet.before <= trial.before);
            uplink.is_answered(&trial, NOW);
            assert_eq!((told(&uplink).0, told(&uplink).1), (whose, 50.0));
            let likely = if whose == "own" { 0 } else { NOW + AGAIN_US };
            assert_eq!(uplink.others_until, likely);
        }
    }

    /// The queue lets a little less through than the uplink takes as far as is known.
    /// Then it takes that, and whether it takes more is tried after a while. But if all
    /// packets said how much it is, they know better.
    #[test]
    fn what_all_said_is_not_changed_by_a_little() {
        let after_a_while = 200_000 + PAUSE_US;
        for (nobody_until, takes, tries_at) in
            [(200_000, 0.97, after_a_while), (200_001, 1.0, u64::MAX)]
        {
            let mut uplink = known(Whose::Own, NOT_YET);
            uplink.nobody_until = nobody_until;
            hears(&mut uplink, waiting(1_031, |_| 15_000), 200_000);
            uplink.look(200_000);
            assert!(matches!(uplink.whose, Whose::Own));
            assert!(matches!(uplink.trying, Try::Pause { until } if until == tries_at));
            let is = uplink.takes.unwrap() / EACH_MS;
            assert!((is - takes).abs() < 0.002, "{is}");
        }
    }

    /// Trials in vain make the pauses longer. While something of a call waits it is
    /// tried again after the shortest one all the same.
    #[test]
    fn it_is_tried_soon_while_something_of_a_call_waits() {
        for (waits, tries_at) in [(Waits::Calls, 300_000), (Waits::Files, 1_700_000)] {
            let until = 100_000 + PAUSE_MAX_US;
            let mut uplink = known(Whose::Own, Try::Pause { until });
            uplink.pause = PAUSE_MAX_US;
            let mut now = 100_000;
            while matches!(uplink.trying, Try::Pause { .. }) {
                now += 10_000;
                uplink.on_sent(0, 100, waits, now);
            }
            assert_eq!(now, tries_at);
        }
    }

    /// A trial that says that the uplink takes more is followed by another one. One
    /// that says that it does not, by none for a while, and then for twice as long.
    /// If the limit held that long it is certain.
    #[test]
    fn a_trial_says_whether_the_uplink_takes_more() {
        let trial = Trial {
            since: 0,
            before: 0,
            until: 8_000,
            after: 12 * PACKET,
        };
        // How many came in a millisecond.
        let came = |rate: u64| these((0..12).map(|n| (n % 2, n * 667, n * 1_000 / rate)));
        let next = |uplink: &Uplink| match uplink.trying {
            Try::Pause { until } => until,
            _ => panic!("nothing is tried"),
        };
        let mut uplink = known(Whose::Own, Try::Over(trial));
        // What is as good as nothing is nothing.
        for (each, is_more) in [(960, false), (940, true)] {
            let line = these((0..12).map(|n| (n % 2, n * 667, n * each)));
            assert_eq!(uplink.has_tried(&line, trial, 100_000), is_more);
            uplink.set(EACH_MS, 0);
        }
        // It takes three times as much, and half as much again was tried.
        for takes in [1.5, 2.25] {
            uplink.pause = PAUSE_MAX_US;
            assert!(uplink.has_tried(&came(3), trial, 100_000));
            assert!((0.99..=1.0).contains(&(uplink.takes.unwrap() / EACH_MS / takes)));
            assert_eq!((next(&uplink), uplink.sure), (100_000, EACH_MS));
        }
        let takes = uplink.takes.unwrap();
        let pauses = [1, 2, 4, 8, 8].map(|n| n * PAUSE_US);
        for (pause, sure) in pauses
            .into_iter()
            .zip([EACH_MS, takes, takes, takes, takes])
        {
            assert!(!uplink.has_tried(&came(1), trial, 100_000));
            assert_eq!((next(&uplink), uplink.sure), (100_000 + pause, sure));
            assert_eq!(uplink.takes, Some(takes));
        }
        // It takes less by now, and was certain to take more.
        uplink.set(EACH_MS, 100_000);
        uplink.has_tried(&came(1), trial, 100_000);
        assert_eq!(uplink.sure, takes);
    }

    /// Whether it takes more is tried soon if the limit is new, however long the
    /// last one held.
    #[test]
    fn a_new_limit_is_tried_soon() {
        let mut w = World::new(20.0, 3);
        w.uplink.pause = PAUSE_MAX_US;
        while w.limit() == 0.0 {
            w.run(1, 30.0);
        }
        assert_eq!(w.uplink.pause, PAUSE_US);
    }

    /// Of the packets of a burst those count that went at once. If the node sent
    /// them as it sent the ones before, it says nothing, and that is not because it
    /// was too short.
    #[test]
    fn what_was_no_burst_says_nothing() {
        let (mut uplink, mut trial) = asks(50.0, 25.0, 50.0);
        trial.until += 10_000;
        let burst = uplink.samples.iter_mut();
        let burst = burst.filter(|s| s.packet.left_us >= trial.since);
        // 1,200 bytes in 300 us are 32 Mbit/s.
        burst
            .zip(0..)
            .for_each(|(s, n)| s.packet.left_us += 300 * n);
        uplink.is_answered(&trial, NOW);
        assert_eq!(told(&uplink), ("others", 50.0, NOT_KNOWN_US));
        assert_eq!(uplink.longer, 1);
    }

    /// What a session said of its way holds for a second or two after it says that
    /// this takes longer. While there is a queue, that may be why it says so.
    #[test]
    fn a_way_is_remembered_for_a_while() {
        for stands in [true, false] {
            let mut least = Least::new(0, false, 0);
            let mut says = |us: i64, ms: u64| {
                least = least.says(us, stands, ms * 1_000);
                (least.lately.min(least.before), least.knows)
            };
            assert_eq!(says(20_000, 1_000), (0, true));
            assert_eq!(says(20_000, 1_010), (0, !stands));
            assert_eq!(says(20_000, 2_010), (0, !stands));
            assert_eq!(says(20_000, 2_020), (20_000, !stands));
            assert_eq!(says(-5_000, 2_030), (-5_000, !stands), "it is shorter");
        }
    }

    /// And by that it counts how long a packet waited.
    #[test]
    fn a_packet_waited_longer_than_on_the_way_that_is_remembered() {
        let mut uplink = Uplink::default();
        let mut says = |least_us: i64, ms: u64| {
            let packet = Through {
                least_us,
                ..Through::default()
            };
            uplink.on_through(0, 0, packet, ms * 1_000);
            uplink.samples.back().unwrap().packet.least_us
        };
        assert_eq!(says(0, 0), 0);
        assert_eq!(says(20_000, 1_010), 0);
        assert_eq!(says(20_000, 2_020), 20_000);
    }

    /// Somebody who began to listen while a queue stood takes that for a part of
    /// the way, and would say that nobody waits. The others know better, until it
    /// was gone once.
    #[test]
    fn who_came_in_a_queue_hides_none() {
        let mut w = World::found(20.0, 3);
        w.others_us = 100_000.0;
        w.run(150, 15.0);
        let newcomer = Peer {
            least_us: i64::MAX,
            told: 0.0,
            ..w.peers[0].clone()
        };
        w.peers.push(newcomer);
        for _ in 0..300 {
            w.run(10, 15.0);
            assert!(
                w.limit() == 0.0 || w.uplink.stands.is_some(),
                "it is still there"
            );
        }
        w.others_us = 0.0;
        w.run(1_000, 15.0);
        assert!(w.uplink.stands.is_none() && w.uplink.least.values().all(|l| l.knows));
    }

    /// A session that saw a queue for a while takes that for its way as it is by
    /// now, and says from then on that nothing waits. The node remembers better.
    #[test]
    fn a_session_that_starts_over_in_the_queue_hides_none() {
        for forgets in [1, 3] {
            let mut w = World::found(50.0, 3);
            w.free = w.now + 80_000.0;
            w.run(60, 45.0);
            for peer in &mut w.peers[..forgets] {
                peer.least_us = i64::MAX;
            }
            for _ in 0..300 {
                w.run(1, 45.0);
                assert!(w.limit() > 0.0, "{forgets}");
            }
            let (_, longest) = w.run(700, 45.0);
            assert!(longest < 5.0, "{forgets}: {longest} ms");
        }
    }

    /// That one has just as much to send as a trial takes, or less, does not
    /// make it one without an end.
    #[test]
    fn a_trial_ends_when_there_is_too_little_for_it() {
        for offers in [55.0, 60.0, 70.0, 75.0, 80.0] {
            let mut w = World::found(50.0, 3);
            w.run(500, offers);
            let (took, longest) = w.run(3_000, offers);
            assert!(
                took > 46.0 && longest < 7.0,
                "{offers}: {took}, {longest} ms"
            );
        }
    }

    /// Who sends less than the uplink takes is not held up, and one who did not
    /// send more for a while has no limit any longer.
    #[test]
    fn a_limit_that_holds_up_nothing_ends() {
        let mut w = World::new(50.0, 3);
        w.run(1_000, 30.0);
        assert_eq!(w.limit(), 0.0);
        w.run(1_000, 75.0);
        assert!(w.limit() > 0.0);
        let (took, _) = w.run(2_900, 30.0);
        assert!(took > 29.9 && w.limit() > 0.0, "{took}");
        w.run(500, 30.0);
        assert_eq!(w.limit(), 0.0);
    }

    /// Only a queue that several peers see is one at the uplink, and only if
    /// nobody was through it without waiting. So nobody holds up the packets to
    /// others by saying that its own come late.
    #[test]
    fn who_says_that_it_waits_holds_up_nobody_else() {
        for lies in [1, 2] {
            let mut w = World::new(50.0, 3);
            w.run(300, 20.0);
            for peer in &mut w.peers[..lies] {
                peer.lies_us = 50_000.0;
            }
            for _ in 0..50 {
                let (took, _) = w.run(20, 20.0);
                assert!(took > 19.0 && w.limit() == 0.0, "{lies}");
            }
        }
    }

    /// Everybody is reached by a longer way all of a sudden. That looks like a
    /// queue, but only until they all say so.
    #[test]
    fn a_way_that_gets_longer_is_known_after_a_while() {
        let mut w = World::found(50.0, 3);
        w.way_us += 20_000.0;
        for peer in &mut w.peers {
            peer.least_us = i64::MAX;
        }
        w.run(3_000, 75.0);
        for _ in 0..200 {
            let (took, _) = w.run(10, 75.0);
            assert!(took > 45.0 && w.limit() > 45.0, "{took}, {}", w.limit());
        }
    }

    /// An uplink that takes as much as a data centre's needs no limit.
    #[test]
    fn one_that_takes_plenty_has_no_limit() {
        let mut w = World::new(5_000.0, 3);
        w.run(700, 7_500.0);
        assert_eq!(w.limit(), 0.0);
        assert!(w.uplink.rests_until > w.now as u64);
    }

    /// Packets that several sockets sent in another order said once that a line
    /// of 19 Mbit/s took 49: of the first few of a trial one was through before
    /// those that had left at the same moment.
    #[test]
    fn packets_that_changed_places_mislead_nobody() {
        let came = [
            (0, 2_658, 400, false),
            (0, 4_155, 400, true),
            (2_600, 13_914, 4_700, true),
            (3_500, 16_908, 7_300, true),
            (5_400, 21_885, 9_400, true),
            (8_300, 31_865, 13_800, true),
        ];
        let line = came.map(|(left, before, through, alone)| InLine {
            who: 1,
            left,
            before,
            through,
            alone,
        });
        let trial = Trial {
            since: 0,
            before: 0,
            until: 8_300,
            after: 31_865,
        };
        let through = let_through(&line, &trial) / MBIT;
        assert!((15.0..19.2).contains(&through), "{through}");
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256, failure_persistence: None, ..ProptestConfig::default()
        })]

        /// Whatever the peers say, and whenever, the node goes on.
        #[test]
        fn no_answer_upsets_it(
            steps in proptest::collection::vec(
                (0u64..50_000, 1usize..70_000, any::<bool>(), 0u64..3, 0u64..200_000,
                 0u64..500_000, any::<i64>(), any::<i64>(), any::<bool>()),
                1..200,
            )
        ) {
            let mut uplink = Uplink::default();
            let (mut now, mut sent) = (1_000_000, 0);
            for (later, bytes, waits, who, ago, before, there_us, least_us, full) in steps {
                now += later;
                let of = [Waits::Nothing, Waits::Files, Waits::Calls];
                uplink.on_sent(sent, bytes, of[usize::from(waits) * (1 + bytes % 2)], now);
                sent += bytes as u64;
                // Some are likely, or it would find nothing.
                let there_us = if full { there_us % 100_000 } else { there_us };
                let least_us = if waits { least_us % 1_000 } else { least_us };
                let packet = Through {
                    left_us: now - ago,
                    before: sent.saturating_sub(before),
                    there_us,
                    least_us,
                    full,
                };
                uplink.on_through(who, who, packet, now);
                if let Some(limit) = uplink.limit(now) {
                    prop_assert!(limit.is_finite() && limit > 0.0, "{limit}");
                }
            }
        }
    }
}
