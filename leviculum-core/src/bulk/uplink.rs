//! What a node's own uplink takes, from what its sessions see.
//!
//! What waits at home goes by its importance. What waits in the router behind
//! it goes in the order in which it came. So a node wants to send no faster
//! than the uplink takes, and nobody tells it how fast that is.
//!
//! But each session knows how long each of its packets stood in queues on the
//! way, and the node how much it had sent in all before each. Where packets to
//! several peers stood in one queue, that let so many bytes through in so much
//! time. None that left later was through before, so what one of them waited
//! longer than that, it waited elsewhere.
//!
//! From then on the node sends a little less than that, and tries every now
//! and then with some packets at a higher rate whether it takes more. It gives
//! up for a while if the queue stays all the same: then others fill it.

use alloc::collections::{BTreeMap, VecDeque};
use alloc::vec::Vec;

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
/// much, at first and at most, and until that makes a queue half as long again
/// as can be seen if it does not.
const MORE: f64 = 0.5;
const MORE_MAX: f64 = 3.0;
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
/// A queue that stands this long, though the node sends less than it lets
/// through, is filled by others: or twice as long as it needs to go, if that is
/// more.
const OTHERS_US: u64 = 300_000;
/// It is as well if the node sends so much less for so long, and it gets no
/// shorter.
const CLEARLY_LESS: f64 = 0.8;
/// Both begin anew when the limit goes down by more than this: then the uplink
/// may have become slower once more.
const LOWER: f64 = 0.95;
const SHOWS_US: f64 = 60_000.0;
/// Until then the limit goes down to that part of what it was at the most: what
/// others leave is no measure of what the uplink takes.
const HALF: f64 = 0.5;
/// How long the node goes on without a limit after one was wrong, at first and
/// at most.
const WRONG_US: u64 = 5_000_000;
const WRONG_MAX_US: u64 = 60_000_000;
/// It was if the uplink took so much more, and no queue was seen.
const FAR_MORE: f64 = 2.0;
/// A limit that held up nothing for so long is none.
const IDLE_US: u64 = 3_000_000;
/// An uplink that takes this much needs none: 2 Gbit/s.
const PLENTY: f64 = 250_000_000.0;
const SAMPLES_MAX: usize = 512;

/// What a session learned of one of its packets.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub struct Through {
    /// When it left the node.
    pub left_us: u64,
    /// What the node had sent in all before it.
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
}

impl Least {
    /// The session says this now.
    fn says(self, least_us: i64, now_us: u64) -> Self {
        match self.since + LEAST_AGE_US {
            until if now_us <= until => Least {
                lately: self.lately.min(least_us),
                ..self
            },
            _ => Least {
                since: now_us,
                lately: least_us,
                before: self.lately,
            },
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

/// Whether the uplink takes more.
#[derive(Debug, Clone, Copy)]
enum Try {
    /// That is not tried before this.
    Pause(u64),
    /// It is, until there would be a queue of so many bytes if it does not.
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

impl Trial {
    /// How fast the node sent meanwhile, bytes a second.
    fn sent(&self) -> f64 {
        let took = self.until - self.since + BLUR_US;
        (self.after - self.before) as f64 * 1e6 / took as f64
    }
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
    /// How much it was when a queue was last seen, and what that lets through
    /// while it is there.
    found: f64,
    lets: f64,
    stands: Option<Stands>,
    /// How long the uplink pauses at times.
    pauses: u64,
    trying: Try,
    more: f64,
    pause: u64,
    /// No limit before this, how long that is the next time, and since when
    /// there has been one.
    not_before: u64,
    wrong: u64,
    began: u64,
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
            found: 0.0,
            lets: f64::MAX,
            stands: None,
            pauses: 0,
            trying: Try::Pause(0),
            more: MORE,
            pause: PAUSE_US,
            not_before: 0,
            wrong: WRONG_US,
            began: 0,
            look_at: 0,
            held_up_at: 0,
        }
    }
}

/// A queue in which packets stand. All times are those at which they left.
#[derive(Debug, Clone, Copy)]
struct Stands {
    /// Until when that is known, for how long it has stood by then, less the
    /// time without one since, and after how long it would be gone if it were
    /// the node's own.
    seen: u64,
    stood: u64,
    own: u64,
    /// How long it was at the most since then, microseconds.
    most: f64,
    /// The limit does not go below this.
    floor: f64,
    /// What it let through at first, and since when the node sends less.
    rate: f64,
    cut: u64,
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
    /// The node sends `bytes`, and has sent so many in all `before`. `waits`:
    /// something else has to wait for them.
    pub fn on_sent(&mut self, before: u64, bytes: usize, waits: bool, now_us: u64) {
        self.sent = before + bytes as u64;
        self.packet = (self.packet * (1.0 - 1.0 / PACKETS)).max(bytes as f64);
        let Some(takes) = self.takes else {
            return;
        };
        if waits {
            self.held_up_at = now_us;
        }
        match &mut self.trying {
            Try::Pause(until) => {
                if waits && now_us >= *until && self.queue_now(takes, now_us) <= REST_US {
                    let trial = Trial {
                        since: now_us,
                        before,
                        until: now_us,
                        after: before,
                    };
                    let queue = TRIED * self.least(takes) as f64;
                    self.trying = Try::On(trial, takes * queue / 1e6);
                }
            }
            Try::On(trial, queue) => {
                let went = takes * now_us.saturating_sub(trial.since) as f64 / 1e6;
                if (self.sent - trial.before) as f64 - went >= *queue {
                    (trial.until, trial.after) = (now_us, before);
                    self.trying = Try::Over(*trial);
                }
            }
            Try::Over(_) => {}
        }
    }

    /// The packets of `session` to `who` show this. Several sessions with the
    /// same peer tell of the same way.
    pub fn on_through(&mut self, who: u64, session: u64, packet: Through, now_us: u64) {
        let first = Least {
            since: now_us,
            lately: packet.least_us,
            before: packet.least_us,
        };
        let least = self.least.entry((session, packet.full)).or_insert(first);
        *least = least.says(packet.least_us, now_us);
        let least_us = least.lately.min(least.before);
        let packet = Through { least_us, ..packet };
        if now_us < self.not_before {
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
        if let Try::On(mut trial, _) = self.trying {
            if now_us > trial.since + TRIAL_MAX_US {
                // The node has less to send than would show more than that.
                (trial.until, trial.after) = (now_us, self.sent);
                self.trying = Try::Over(trial);
            }
        }
        let used = match self.trying {
            Try::On(..) => 1.0 + self.more,
            _ => {
                let over = (self.queue_now(takes, now_us) - REST_US).max(0.0);
                (USED - over / DRAIN_US).max(LEAST)
            }
        };
        Some(takes * used)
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
        let Some(newest) = line.last() else {
            return;
        };
        let last = newest.left;
        self.newest = (last, newest.before, newest.through - last);
        let Some(takes) = self.takes else {
            if let Some(rate) = busy(self.line(now_us, FIRST_US, true), self.packet) {
                (self.more, self.pause) = (MORE, PAUSE_US);
                self.trying = Try::Pause(now_us);
                self.stands = None;
                self.set(rate, now_us);
                self.found = rate;
            }
            return;
        };
        let queue = queue(&line, takes, self.packet);
        self.pauses = queue.pauses;
        let tried = match self.trying {
            Try::Over(trial) if last >= trial.until => Some(trial),
            _ => None,
        };
        if let Some(trial) = tried {
            let through = let_through(&line, &trial).min(takes * (1.0 + self.more));
            if through > IS_MORE * takes {
                self.more = (2.0 * self.more).min(MORE_MAX);
                self.trying = Try::Pause(now_us);
                self.set(through, now_us);
                if through > FAR_MORE * self.found {
                    self.give_up(now_us);
                }
                return;
            }
            self.pause = match self.more > MORE || trial.sent() < IS_MORE * takes {
                true => PAUSE_US,
                false => (2 * self.pause).min(PAUSE_MAX_US),
            };
            self.more = MORE;
            self.trying = Try::Pause(now_us + self.pause);
            if let Some(seen) = &mut self.stands {
                seen.cut = seen.cut.max(trial.until);
            }
        }
        self.found = self.found.max(queue.rate);
        let least = self.least(takes);
        let stands = queue.stands.is_some_and(|queue| queue >= least);
        let deep = queue.most >= DEEP * least && queue.sent >= NEARLY * takes;
        // What is tried makes one that is no deeper than that.
        let stands = stands && matches!(self.trying, Try::Pause(_));
        self.lets = match (stands || deep) && queue.rate > 0.0 {
            true => queue.rate,
            false => f64::MAX,
        };
        if !stands && !deep {
            self.stands = self.stands.and_then(|s| {
                let stood = s.stood.checked_sub(last.saturating_sub(s.seen))?;
                Some(Stands {
                    seen: last,
                    stood,
                    ..s
                })
            });
            return;
        }
        let queue_us = self.queue_now(takes, now_us);
        let to_go = 2.0 * queue_us / (1.0 - LEAST);
        let first = Stands {
            seen: last,
            stood: 0,
            own: OTHERS_US.max(to_go as u64),
            most: queue_us,
            floor: (HALF * takes).max(LEAST * queue.rate),
            rate: queue.rate,
            cut: now_us,
        };
        let seen = self.stands.get_or_insert(first);
        if seen.rate == 0.0 {
            // What it lets through shows only after a moment.
            let Stands { stood, own, .. } = *seen;
            *seen = Stands {
                stood,
                own,
                ..first
            };
        }
        seen.stood += last.saturating_sub(seen.seen);
        seen.seen = last;
        seen.most = seen.most.max(queue_us);
        let late = seen.stood > seen.own;
        if late && queue_us < LEAST * seen.most {
            // It goes all the same: somebody added to it.
            (seen.stood, seen.own, seen.most) = (0, first.own, queue_us);
        }
        if stands && (seen.stood > seen.own || is_filled(&line, seen)) {
            self.give_up(now_us);
        } else if queue.rate > 0.0 && queue.rate < takes {
            self.found = queue.rate.max(seen.floor).min(takes);
            if self.found < LOWER * seen.rate {
                // Whether it goes shows only from now on.
                let floor = seen.floor;
                let rate = self.found;
                *seen = Stands {
                    floor,
                    rate,
                    ..first
                };
            }
            self.set(self.found, now_us);
            (self.more, self.pause) = (MORE, PAUSE_US);
            self.trying = Try::Pause(now_us + PAUSE_US);
        }
    }

    fn least(&self, takes: f64) -> u64 {
        least(takes, self.pauses, self.packet)
    }

    fn set(&mut self, takes: f64, now_us: u64) {
        if self.takes.is_none() {
            self.began = now_us;
        }
        if self.takes.is_none_or(|before| takes < before) {
            self.since = now_us;
        }
        self.takes = Some(takes);
        if takes > PLENTY {
            self.takes = None;
            self.not_before = now_us + WRONG_US;
        }
    }

    /// The limit was wrong: go on without one for a while, and for longer the
    /// next time if that comes soon.
    fn give_up(&mut self, now_us: u64) {
        if now_us > self.began + self.wrong {
            self.wrong = WRONG_US;
        }
        self.takes = None;
        self.samples.clear();
        self.not_before = now_us + self.wrong;
        self.wrong = (2 * self.wrong).min(WRONG_MAX_US);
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
}

/// How fast the uplink let through what it had, bytes a second, if packets to
/// several peers stood in a queue there.
///
/// They may have left through several sockets, or a router lets the peers take
/// turns, and then some overtake others: none says how much was through before
/// it. But when all is through that was sent, that is what the uplink took since
/// it last had nothing to do. The best of several such times counts, for in some
/// it may have waited for the node.
fn busy(mut line: Vec<InLine>, packet: f64) -> Option<f64> {
    let newest = line.iter().map(|p| p.through).max()?;
    let longest = line.iter().map(|p| p.through - p.left).max()?;
    let (mut best, mut stood, mut all_us) = (0.0, 0.0, 0);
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
        let stands = through - first.through;
        if began && ended && took >= LEAST_US {
            best = f64::max(best, bytes / took as f64);
            all_us += took;
        } else if stands >= BUSY_US {
            stood = f64::max(stood, bytes / stands as f64);
        }
        rest = &rest[many..];
    }
    let rate = if all_us >= BUSY_US { best } else { stood };
    in_order(&mut line);
    let long = least(rate, pauses(&line, rate), packet);
    (rate > 0.0 && waited(&line)? >= long).then_some(rate)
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

/// Whether others fill that queue: the node sends clearly less than it let
/// through, and it gets shorter by less than half of what it should.
fn is_filled(line: &[InLine], queue: &Stands) -> bool {
    let since = line.iter().filter(|p| p.alone && p.left >= queue.cut);
    let since: Vec<&InLine> = since.collect();
    let (Some(first), Some(last)) = (since.first(), since.last()) else {
        return false;
    };
    let took = (last.left - first.left) as f64;
    let sent = (last.before - first.before) as f64 * 1e6 / took.max(1.0);
    if took < SHOWS_US || sent > CLEARLY_LESS * queue.rate {
        return false;
    }
    let half = since.partition_point(|p| (p.left - first.left) as f64 <= took / 2.0);
    let least = |of: &[&InLine]| of.iter().map(|p| p.through - p.left).min();
    let [Some(before), Some(after)] = [least(&since[..half]), least(&since[half..])] else {
        return false;
    };
    let shorter = took / 2.0 * (1.0 - sent / queue.rate);
    after as f64 > before as f64 - shorter / 2.0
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

    // From one moment at which it was empty to the next.
    let stretches: Vec<Stretch> = line
        .chunk_by(|a, b| b.left <= a.through + BLUR_US && b.through > b.left + BLUR_US)
        .filter_map(Stretch::of)
        .collect();
    let doubt = LEAST_US + 3 * pauses(&line, takes);
    let mut slowest = takes;
    for stretch in stretches.iter().filter(|s| s.took >= doubt) {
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
    /// queue at the uplink stays below this.
    const CARE_US: f64 = 30_000.0;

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
        takes: f64,
        free: f64,
        /// How much else there always is in the queue at the uplink.
        others_us: f64,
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
                now: 0.0,
                sent: 0,
                takes: takes * MBIT,
                free: 0.0,
                others_us: 0.0,
                way_us: WAY_US,
                peers: alloc::vec![peer; peers],
                told: BTreeMap::new(),
            }
        }

        fn limit(&mut self) -> Option<f64> {
            self.uplink.limit(self.now as u64).map(|limit| limit / MBIT)
        }

        /// The node has `offers` Mbit/s for `ms` milliseconds. Says how much it
        /// sent, and how long, in milliseconds, a packet waited at the uplink at
        /// the most.
        fn run(&mut self, ms: u64, offers: f64) -> (f64, f64) {
            let (began, before) = (self.now, self.sent);
            let mut longest: f64 = 0.0;
            while self.now < began + ms as f64 * 1e3 {
                let now = self.now as u64;
                while let Some(told) = self.told.first_entry().filter(|t| t.key().0 <= now) {
                    let who = told.key().1 as u64;
                    self.uplink.on_through(who, who, told.remove(), now);
                }
                let limit = self.uplink.limit(now);
                let offers = match self.free - self.now > CARE_US + self.others_us {
                    true => (offers * MBIT).min(0.9 * self.takes),
                    false => offers * MBIT,
                };
                let waits = limit.is_some_and(|limit| limit < offers);
                self.uplink.on_sent(self.sent, PACKET as usize, waits, now);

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
                self.now += size / limit.unwrap_or(f64::MAX).min(offers);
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
            assert_eq!(w.limit(), None);
            w.run(500, 1.5 * takes);
            let (took, longest) = w.run(2_000, 1.5 * takes);
            assert!(took > 0.93 * takes && took < takes, "{took} of {takes}");
            let packet = PACKET as f64 / (takes * MBIT) * 1e3;
            assert!(longest < 5.0 + packet, "{longest} ms at {takes}");
        }
    }

    /// It is found again when the uplink takes up to twice as much as before, or
    /// down to half of that.
    #[test]
    fn a_rate_that_changes_is_followed() {
        let mut w = World::new(100.0, 3);
        for takes in [100.0, 60.0, 30.0, 15.0, 25.0, 45.0] {
            w.takes = takes * MBIT;
            w.run(2_000, 1.5 * takes);
            let (took, longest) = w.run(1_000, 1.5 * takes);
            assert!(
                took > 0.9 * takes && longest < 7.0,
                "{took} of {takes}, {longest} ms"
            );
        }
    }

    /// One that takes far more than was found was never the one with the queue,
    /// and one with a queue that stays though the node sends half as much has it
    /// from others: that is all it can tell from one that takes a fifth of what
    /// it did. It goes on without a limit for some seconds, and finds it then.
    #[test]
    fn an_uplink_that_is_quite_another_has_no_limit_for_a_while() {
        for (before, takes) in [(10.0, 100.0), (100.0, 20.0)] {
            let mut w = World::new(before, 3);
            w.run(1_000, 1.5 * before);
            assert!(w.limit().is_some());
            w.takes = takes * MBIT;
            w.run(1_000, 1.5 * takes);
            assert_eq!(w.limit(), None);
            let (took, _) = w.run(3_500, 0.9 * takes);
            assert!(
                took > 0.89 * takes && w.limit().is_none(),
                "{took} of {takes}"
            );
            w.run(2_000, 1.5 * takes);
            let (took, longest) = w.run(1_000, 1.5 * takes);
            assert!(
                took > 0.9 * takes && longest < 5.0,
                "{took} of {takes}, {longest} ms"
            );
        }
    }

    /// A radio link that takes now this and now that has a queue that comes and
    /// goes. That is none that others keep: there is a limit nearly all the time.
    #[test]
    fn one_that_wavers_is_followed_as_well() {
        let mut w = World::new(50.0, 3);
        w.run(1_000, 60.0);
        let takes = [38.0, 25.0, 33.0, 26.0, 50.0, 28.0, 25.0, 45.0, 30.0, 27.0];
        let limits = takes.iter().cycle().take(80).filter(|takes| {
            w.takes = *takes * MBIT;
            w.run(100, 60.0);
            w.limit().is_some()
        });
        assert!(limits.count() > 70);
    }

    /// That one has just as much to send as a trial takes, or less, does not
    /// make it one without an end.
    #[test]
    fn a_trial_ends_when_there_is_too_little_for_it() {
        for offers in [55.0, 60.0, 70.0, 75.0, 80.0] {
            let mut w = World::new(50.0, 3);
            w.run(1_000, offers);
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
        assert_eq!(w.limit(), None);
        w.run(500, 75.0);
        assert!(w.limit().is_some());
        let (took, _) = w.run(2_900, 30.0);
        assert!(took > 29.9 && w.limit().is_some(), "{took}");
        w.run(200, 30.0);
        assert_eq!(w.limit(), None);
    }

    /// Beside somebody who fills whatever queue there is the node would get
    /// less and less by sending less. It sees that the queue gets no shorter,
    /// and goes on without a limit for a while, and for longer when it finds the
    /// same again.
    #[test]
    fn a_queue_that_others_keep_is_none_of_its_own() {
        let mut w = World::new(20.0, 3);
        w.run(1_000, 30.0);
        assert!(w.limit().is_some());
        w.others_us = 100_000.0;
        w.run(600, 15.0);
        assert_eq!(w.limit(), None);
        let (took, _) = w.run(4_800, 15.0);
        assert!(took > 14.9, "{took}");
        w.run(700, 15.0);
        assert_eq!(w.limit(), None);
        let (took, _) = w.run(9_000, 15.0);
        assert!(took > 14.9, "{took}");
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
                assert!(took > 19.0 && w.limit().is_none(), "{lies}");
            }
        }
    }

    /// A session that saw a queue for a while takes that for its way as it is by
    /// now, and says from then on that nothing waits. The node remembers better.
    /// Nor does it give up because the queue takes longer to go than it should:
    /// somebody else added to it once.
    #[test]
    fn a_session_that_starts_over_in_the_queue_hides_none() {
        for forgets in [1, 3] {
            let mut w = World::new(50.0, 3);
            while w.limit().is_none() {
                w.run(1, 100.0);
            }
            w.free += 80_000.0;
            w.run(130, 45.0);
            for peer in &mut w.peers[..forgets] {
                peer.least_us = i64::MAX;
            }
            for _ in 0..300 {
                w.run(1, 45.0);
                assert!(w.limit().is_some(), "{forgets}");
            }
            let (_, longest) = w.run(700, 45.0);
            assert!(longest < 5.0, "{forgets}: {longest} ms");
        }
    }

    /// Everybody is reached by a longer way all of a sudden. That looks like a
    /// queue that others keep, but only once.
    #[test]
    fn a_way_that_gets_longer_is_known_after_a_while() {
        let mut w = World::new(50.0, 3);
        w.run(1_000, 75.0);
        assert!(w.limit().is_some());
        w.way_us += 20_000.0;
        w.run(700, 75.0);
        assert_eq!(w.limit(), None);
        for peer in &mut w.peers {
            peer.least_us = i64::MAX;
        }
        w.run(200, 10.0);
        w.run(5_000, 75.0);
        for _ in 0..200 {
            w.run(10, 75.0);
            assert!(w.limit().is_some());
        }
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
                uplink.on_sent(sent, bytes, waits, now);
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
