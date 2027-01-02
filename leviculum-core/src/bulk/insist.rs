//! When a call goes on with what it needs, whatever queue there is.
//!
//! A session makes room when a queue stands on its way ([`super::control`]).
//! Somebody else's TCP connection on the same line does not: it fills whatever
//! room the queue has, so that who gives way to it gets less and less. For a
//! file that is right. A call would fall seconds behind, though what it needs
//! is little; sent into the same queue it is as late as that is long.
//!
//! So a call that falls behind goes on with what it is given if somebody else
//! seems to have what it lacks, and all calls of its node with it. (A session's
//! sound and pictures are a call if all of them were on the way now and then, or
//! if it gives up what is late. A file that it sends as well has what they
//! leave.) It looks whether that helps. If not, the queue was its own, or the
//! line has become too narrow for it: nobody is there who would give way. Then
//! it makes room again, and each time waits twice as long before the next try.
//!
//! Nor does it where calls fill the peer's line by themselves ([`super::line`])
//! and one of them is short: there it would only push that one aside.
//!
//! In a router that lets the connections take turns none of this shows. No queue
//! stands there, each gets its part whatever it sends, and loses what is more than
//! that. So where packets are lost without a queue it makes room as soon as
//! something more important is short, whoever else is there.
//!
//! Whose a queue is shows neither in its length nor in how it grows: as much
//! comes through as was sent, less what it grew by, whoever made it. It shows
//! when the node happens to send less for a moment. Its own queue then gets
//! shorter by the time that was missing, somebody else's does not.
//!
//! Times are microseconds, rates bytes per second.

use super::company::{Calls, Flows, Insists};
use super::control::Room;
use super::line::{Line, Load};

/// A queue is somebody else's that has stood for so many rounds, as long as
/// this or so many times as long as the session would keep its own.
const THEIRS_ROUNDS: u32 = 2;
const THEIRS_US: f64 = 30_000.0;
const THEIRS_TIMES: f64 = 3.0;
/// No more rounds count, and one in which it got shorter as its own would takes
/// off so many.
const ROUNDS_MOST: u32 = 6;
const OURS: u32 = 2;
/// Its own gets shorter by the time that was missing. It has to be so much to
/// show, and half of it does: the rest comes in the next round.
const MISSING_US: f64 = 5_000.0;
const SHOWS: f64 = 0.5;
/// One no longer than this is none.
const NONE_US: f64 = 12_000.0;
/// The shortest way there and the most that came through are remembered for so
/// long at least, and for twice that at most.
const KNOWN_US: u64 = 10_000_000;
/// The first for so many times that, as long as a queue stands: ten minutes.
/// Then the clocks may have drifted apart by more than a queue is long.
const STOOD_MOST: u32 = 60;

/// Somebody else has what a call lacks if the node gets less than this part of
/// what the path is known to carry.
const LITTLE: f64 = 0.75;
/// And it does not send so many times what it would anyway for nothing.
const FASTER: f64 = 1.1;
/// It sends what has been waiting in about so long,
const CATCHES_UP_US: f64 = 500_000.0;
/// no more than so many times what it is given,
const MORE: f64 = 1.25;
const MORE_LEAST: f64 = 1.05;
/// nor than this part of it, if the path has never carried so much for all calls
/// of the node together: they would only be in each other's way,
const FAR: f64 = 2.0;
/// all calls of the node together no more than this part of what the path is
/// known to carry,
const FILLS: f64 = 0.95;
/// and where no queue stands no more than so many times what came through a
/// round trip ago: the path may carry less than it did.
const GROWS: f64 = 1.5;

/// After so long, and so many rounds, it has to have helped:
const TRIES_US: u64 = 500_000;
const TRIES_ROUNDS: u32 = 3;
/// the calls have this part of what they need, or this part of what the call
/// needs comes through besides what did before.
const ENOUGH: f64 = 0.95;
const HELPS: f64 = 0.1;
/// A router that lets the connections take turns drops what one of them has too much
/// of, and no queue stands. So it is where this part gets lost without one, taken over
/// about so long, and until so long after that.
const DROPS: f64 = 0.003;
const DROPS_US: f64 = 1_000_000.0;
const TURNS_US: u64 = 2_000_000;
/// Nobody makes room for one that loses more than this part of what it sends, or
/// than this one where calls fill the line by themselves; taken over about so long.
const LOST: f64 = 0.1;
const LOSES: f64 = 0.03;
const LOST_US: f64 = 500_000.0;
/// A queue that has become so much longer while no more came through than so
/// many times as much is its own.
const LONGER_US: f64 = 40_000.0;
const GAINS: f64 = 1.05;
/// How long it does not try again after one in vain, at first and at most, and
/// how long one that helped is not doubted.
const PAUSE_US: u64 = 2_000_000;
const PAUSE_MAX_US: u64 = 60_000_000;
const SURE_US: u64 = 5_000_000;
/// What comes through of its own is taken over about so long.
const CAME_US: f64 = 300_000.0;

/// What a call needs.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Needs {
    /// How much it is given, and how many bytes have not gone yet.
    pub(super) rate: u64,
    pub(super) waits: u64,
    /// Some of them have waited for longer than a round trip.
    pub(super) late: bool,
    /// The session sends a file as well, which would take whatever there is.
    pub(super) beside: bool,
}

/// What others send on the line where this session meets them.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(super) struct Beside {
    /// Calls, and all, bytes a second.
    pub(super) calls: u64,
    pub(super) all: u64,
    /// One of the calls is short.
    pub(super) short: bool,
}

impl Beside {
    pub(super) fn of(flows: Flows) -> Self {
        let calls = flows.of_call();
        Beside {
            calls: calls.known(),
            all: flows.known(),
            short: calls.first_short().is_some(),
        }
    }
}

/// What one round of a session brought.
#[derive(Debug, Clone, Copy)]
pub(super) struct Brought {
    pub(super) acked: u64,
    pub(super) took_us: u64,
    /// The share that was lost.
    pub(super) loss: f64,
    pub(super) held_back: bool,
    /// How fast it would go on, if that is known.
    pub(super) rate: f64,
    /// How long a queue the session would keep, and how long the one is that
    /// makes the round trip longer.
    pub(super) queue_us: f64,
    pub(super) stands_us: f64,
    /// It is looking for the rate of its path, or insists.
    pub(super) starts: bool,
    pub(super) insists: bool,
    /// What trains of packets show that the path carries at the least.
    pub(super) shown: f64,
}

/// What a session does next.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Turn {
    /// It makes room for whoever is there.
    MakesRoom,
    /// It sends what it needs, from now on or still.
    Insists,
    /// It has caught up, and looks for the rate of its path.
    Starts,
    /// It insisted in vain, and makes room again.
    GivesUp,
}

/// The packet of a round that waited the least: how long, when it left, and
/// what all of the node had sent before it.
#[derive(Debug, Clone, Copy)]
struct Low {
    waited_us: f64,
    left_us: u64,
    of_all: u64,
}

impl Low {
    /// Whether the queue got shorter since `before` as it would if only this
    /// node filled a path that carries `rate`.
    fn is_ours(&self, before: &Low, rate: f64) -> bool {
        let took = self.left_us.saturating_sub(before.left_us) as f64;
        let sent = self.of_all.saturating_sub(before.of_all) as f64;
        let missing = (took - sent * 1e6 / rate.max(1.0)).min(before.waited_us);
        missing >= MISSING_US && before.waited_us - self.waited_us > SHOWS * missing
    }
}

/// The queue on a session's way, and whose it is.
#[derive(Debug, Clone, Default)]
struct Queue {
    /// The shortest way there in the running while, and in those before that
    /// still count.
    least: [Option<i64>; 2],
    /// For how many of those one has stood all the time, and between what the
    /// packets of a round that waited the least did in the running one.
    stood: u32,
    lows: Option<[f64; 2]>,
    /// Of the running round, and of the one before.
    low: Option<Low>,
    before: Option<Low>,
    /// For how many rounds somebody else's has stood.
    theirs: u32,
}

impl Queue {
    /// How long a packet waited whose way there took `there_us`.
    fn waited_us(&mut self, there_us: i64) -> f64 {
        let least = self.least[0].map_or(there_us, |least| least.min(there_us));
        self.least[0] = Some(least);
        let least = self.least[1].map_or(least, |before| before.min(least));
        there_us.saturating_sub(least) as f64
    }

    /// A while is over. What the way took in those before still counts if a
    /// queue stood for all of it, as it did not show without one. A queue's length
    /// changes. What took as much longer all the time is the way.
    fn forgets(&mut self) {
        let lows = self.lows.take();
        let stood = lows.is_some_and(|[least, most]| least > NONE_US && most - least > NONE_US);
        self.stood = if stood { self.stood + 1 } else { 0 };
        let [now, before] = self.least;
        let before = before.filter(|_| (1..=STOOD_MOST).contains(&self.stood));
        self.least = [None, now.into_iter().chain(before).min()];
    }

    /// `tells`: the session did not make one of its own to find its rate.
    /// `long_us`: from what length on it counts. `rate`: what came through of
    /// all that the node sent.
    fn end_round(&mut self, tells: bool, long_us: f64, rate: f64) {
        let Some(low) = self.low.take() else {
            return;
        };
        let [least, most] = self.lows.unwrap_or([low.waited_us; 2]);
        self.lows = Some([least.min(low.waited_us), most.max(low.waited_us)]);
        let before = self.before.replace(low);
        if low.waited_us <= long_us {
            self.theirs = 0;
        } else if before.is_some_and(|before| low.is_ours(&before, rate)) {
            self.theirs = self.theirs.saturating_sub(OURS);
        } else if tells {
            self.theirs = (self.theirs + 1).min(ROUNDS_MOST);
        }
    }

    fn is_theirs(&self) -> bool {
        self.theirs >= THEIRS_ROUNDS
    }

    /// How long all packets of the last round waited at the least.
    fn stands_us(&self) -> f64 {
        self.before.map_or(0.0, |low| low.waited_us)
    }
}

/// What a session knows for that, and how it fares with it.
#[derive(Debug, Clone)]
pub(super) struct Insist {
    queue: Queue,
    /// The most that came through of all that the node sends, in the running
    /// while and in the one before, and since when that is.
    carried: [f64; 2],
    known_at: u64,
    /// What came through until the last round ended.
    all: f64,
    /// What comes through of the session's own, and in the last round if that
    /// is more.
    came: f64,
    through: f64,
    /// Since when all calls of the node insist, and what came through before.
    together: Insists,
    /// Since when this one does, for how many rounds, how much came through of
    /// its own before and how long the queue was.
    since: u64,
    rounds: u32,
    before: f64,
    waited_us: f64,
    /// The share that is lost.
    lost: f64,
    /// What came through when it last found that this brings nothing, when it
    /// may try again, and how long it waits after the next time.
    judged: f64,
    again_at: u64,
    pause_us: u64,
    sure_until: u64,
    in_vain_at: u64,
    /// The peer's.
    line: Line,
    /// The share that is lost, also while it does not insist, and until when its
    /// packets take turns with those of others.
    drops: f64,
    turns_until: u64,
}

impl Default for Insist {
    fn default() -> Self {
        Insist {
            queue: Queue::default(),
            carried: [0.0; 2],
            known_at: 0,
            all: 0.0,
            came: 0.0,
            through: 0.0,
            together: Insists::default(),
            since: 0,
            rounds: 0,
            before: 0.0,
            waited_us: 0.0,
            lost: 0.0,
            judged: 0.0,
            again_at: 0,
            pause_us: PAUSE_US,
            sure_until: 0,
            in_vain_at: 0,
            line: Line::default(),
            drops: 0.0,
            turns_until: 0,
        }
    }
}

impl Insist {
    /// A packet arrived whose way there took `there_us`, that left at `left_us`
    /// and before which the node had sent `of_all` bytes.
    pub(super) fn on_trip(&mut self, there_us: i64, left_us: u64, of_all: u64) {
        let waited_us = self.queue.waited_us(there_us);
        let low = self.queue.low;
        if low.is_none_or(|low| waited_us <= low.waited_us) {
            self.queue.low = Some(Low {
                waited_us,
                left_us,
                of_all,
            });
        }
    }

    /// What a way there takes is told by another clock from now on, or of other
    /// packets.
    pub(super) fn forget_way(&mut self) {
        self.queue = Queue::default();
    }

    /// Of all calls of the node, if this one insists.
    pub(super) fn together(&self) -> Insists {
        Insists {
            sure_until: self.sure_until,
            ..self.together
        }
    }

    /// When it last found that it brings nothing.
    pub(super) fn in_vain_at(&self) -> u64 {
        self.in_vain_at
    }

    /// Whether a queue stands on its way.
    pub(super) fn is_queued(&self) -> bool {
        self.queue.stands_us() > NONE_US
    }

    /// Whether a router on its way lets the connections take turns. What one of them
    /// leaves there goes to all that want more, and no queue tells of the others.
    pub(super) fn takes_turns(&self, now: u64) -> bool {
        now < self.turns_until
    }

    /// What comes through of its own.
    pub(super) fn came(&self) -> f64 {
        self.came
    }

    /// The same, or in the last round if that was more.
    pub(super) fn through(&self) -> f64 {
        self.through
    }

    fn carried(&self) -> f64 {
        self.carried[0].max(self.carried[1])
    }

    /// As much of `rate` as all calls of the node together may have.
    pub(super) fn no_more_than(&self, rate: f64) -> f64 {
        rate.min(FILLS * self.carried())
    }

    /// How fast it sends while it insists. `least`: no slower for what came
    /// through.
    pub(super) fn pace(&self, needs: Needs, calls: Calls, least: f64) -> f64 {
        let rate = needs.rate as f64;
        let mut all = rate + needs.waits as f64 * 1e6 / CATCHES_UP_US;
        if !needs.beside {
            // Its last picture goes as fast as those before it. A file would go
            // on with that as well.
            all = all.max(self.through);
        }
        let known = self.carried() / (calls.needs as f64).max(rate).max(1.0);
        let more = (FILLS * known).clamp(MORE_LEAST, MORE).min(FAR * known);
        let most = (rate * more).max(self.through);
        let grows = match self.queue.theirs {
            0 => (GROWS * self.through).max(least),
            _ => f64::INFINITY,
        };
        all.min(most).min(grows)
    }

    /// A round is over. `needs`: `None` if the session is no call.
    pub(super) fn end_round(
        &mut self,
        round: &Brought,
        needs: Option<Needs>,
        room: &Room,
        now: u64,
    ) -> Turn {
        let calls = room.calls;
        let took = round.took_us.max(1) as f64;
        let through = round.acked as f64 * 1e6 / took;
        self.came += (through - self.came) * (took / CAME_US).min(1.0);
        self.through = through.max(self.came);
        if now.saturating_sub(self.known_at) > KNOWN_US {
            self.known_at = now;
            self.carried = [0.0, self.carried[0]];
            self.queue.forgets();
            self.line.forgets();
        }
        let before = core::mem::replace(&mut self.all, (calls.through as f64).max(self.came));
        self.carried[0] = self.carried[0].max(self.all);
        // A file would fill the path. If the node gets less than that is known
        // to carry, somebody else has the rest, however short the queue is.
        let little = self.all < LITTLE * self.carried();
        let long_us = match little && needs.is_some_and(|needs| needs.beside) {
            true => NONE_US,
            false => (THEIRS_TIMES * round.queue_us).max(THEIRS_US),
        };
        // One that insists makes its own queue longer, which is no sign.
        let tells = match round.insists {
            true => self.queue.theirs > 0,
            false => !round.starts || round.held_back,
        };
        self.queue.end_round(tells, long_us, before);
        self.drops += (round.loss - self.drops) * (took / DROPS_US).min(1.0);
        if self.drops >= DROPS && self.queue.stands_us() <= NONE_US {
            self.turns_until = now + TURNS_US;
        }
        let crowded = self.is_crowded(round, needs, room, now);
        match needs.filter(|_| !crowded) {
            None if round.insists => Turn::GivesUp,
            None => Turn::MakesRoom,
            Some(needs) if round.insists => self.goes_on(round, needs, calls, now),
            Some(needs) if self.begins(round, needs, calls, now) => {
                self.together = calls.insists.unwrap_or(Insists {
                    since: now,
                    before: self.all as u64,
                    sure_until: self.sure_until,
                });
                (self.since, self.rounds, self.lost) = (now, 0, 0.0);
                (self.before, self.waited_us) = (self.came, self.queue.stands_us());
                Turn::Insists
            }
            Some(_) => Turn::MakesRoom,
        }
    }

    /// Whether calls fill the peer's line by themselves, this one among others, and
    /// one of those is short or this one loses too much. Where the connections take
    /// turns nobody knows who fills it, and a short buffer that somebody's download
    /// fills looks the same. There it is so only if something more important is short.
    fn is_crowded(&mut self, round: &Brought, needs: Option<Needs>, room: &Room, now: u64) -> bool {
        // A file of this session has what its call does not need.
        let own = needs.map_or(0.0, |needs| self.came.min(needs.rate as f64));
        let others = room.at_peer;
        let load = Load {
            calls: own + others.calls as f64,
            all: self.came + others.all as f64,
            shown: round.shown,
            short: others.short || needs.is_some_and(|needs| needs.late),
        };
        self.line.end_round(load, round.took_us, now);
        let loses = round.insists && self.lost >= LOSES;
        // If all that the node sends waits, it does so on the node's own line.
        let there = !room.calls.queued && self.line.is_full(now);
        let crowd = there && others.all > 0 && (others.short || loses);
        crowd || room.urgent && self.takes_turns(now)
    }

    /// Whether to send what it needs from now on.
    fn begins(&mut self, round: &Brought, needs: Needs, calls: Calls, now: u64) -> bool {
        let theirs = self.queue.is_theirs();
        if theirs && needs.late && self.all < LITTLE * self.judged {
            // It made room, and somebody else took that.
            self.sure_until = now + SURE_US;
            return true;
        }
        if now < self.again_at {
            return false;
        }
        if round.starts {
            // It does not hold back yet, and need not begin to.
            return theirs;
        }
        let none = self.queue.stands_us() <= NONE_US;
        let little = self.all < LITTLE * self.carried();
        let part = needs.rate as f64 / calls.needs.max(needs.rate).max(1) as f64;
        let could = self.pace(needs, calls, 0.0).min(self.carried() * part);
        let faster = could > FASTER * round.rate;
        calls.insists.is_some() || needs.late && little && faster && (none || theirs)
    }

    /// Whether to do so still.
    fn goes_on(&mut self, round: &Brought, needs: Needs, calls: Calls, now: u64) -> Turn {
        self.rounds += 1;
        self.lost += (round.loss - self.lost) * (round.took_us as f64 / LOST_US).min(1.0);
        if let Some(all) = calls.insists {
            self.sure_until = self.sure_until.max(all.sure_until);
        }
        let sure = now < self.sure_until;
        if calls.in_vain_at > self.together.since && !sure {
            // So another call of the node found.
            self.rests(now);
            return Turn::GivesUp;
        }
        let enough = calls.own as f64 >= ENOUGH * calls.needs as f64;
        let helps = HELPS * (needs.rate as f64).max(self.before);
        let gains = self.all >= self.together.before as f64 + helps;
        let tried = now >= self.since + TRIES_US;
        // One with a file as well always has something to send, and is done when
        // the queue is gone.
        let gone = needs.beside && round.stands_us <= NONE_US;
        let has_all = !needs.late && (round.held_back || gone);
        if has_all && self.queue.theirs == 0 && (enough || gains) {
            if tried {
                self.sure_until = now + SURE_US;
            }
            return Turn::Starts;
        }
        if !tried || self.rounds < TRIES_ROUNDS {
            return Turn::Insists;
        }
        let longer = self.queue.stands_us() > self.waited_us + LONGER_US;
        let own = longer && self.all < GAINS * self.together.before as f64;
        let has = self.came >= (self.before + helps).min(0.9 * needs.rate as f64);
        let loses = self.lost >= LOST;
        if loses {
            self.sure_until = now;
        }
        if (enough || has && gains && !own) && !loses {
            self.sure_until = now + SURE_US;
            self.pause_us = PAUSE_US;
        } else if (!sure || loses)
            && (needs.late || self.came < LITTLE * needs.rate as f64)
            && (self.queue.theirs == 0 || longer || loses)
        {
            self.in_vain_at = now;
            self.rests(now);
            return Turn::GivesUp;
        }
        Turn::Insists
    }

    /// It does not try again for a while.
    fn rests(&mut self, now: u64) {
        self.queue.theirs = 0;
        self.judged = self.all;
        self.again_at = now + self.pause_us;
        self.pause_us = (2 * self.pause_us).min(PAUSE_MAX_US);
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec::Vec;

    use super::*;

    const MS: u64 = 1_000;
    const SEC: u64 = 1_000_000;
    /// What the line carries, bytes a second: 30,000 in a round of 30 ms.
    const LINE: u64 = 1_000_000;

    /// A call on a line, one round trip of 30 ms after the other.
    struct Trial {
        insist: Insist,
        now: u64,
        /// What the node has sent.
        of_all: u64,
        needs: Needs,
        room: Room,
        round: Brought,
    }

    impl Trial {
        /// It is given half of what the line carries, and has got all of that
        /// for a while.
        fn new() -> Self {
            let mut trial = Trial {
                insist: Insist::default(),
                now: 0,
                of_all: 0,
                needs: Needs {
                    rate: LINE / 2,
                    ..Needs::default()
                },
                room: Room {
                    calls: Calls {
                        needs: LINE / 2,
                        ..Calls::default()
                    },
                    ..Room::default()
                },
                round: Brought {
                    acked: 0,
                    took_us: 30 * MS,
                    loss: 0.0,
                    held_back: false,
                    rate: LINE as f64 / 2.0,
                    queue_us: 8_000.0,
                    stands_us: 0.0,
                    starts: false,
                    insists: false,
                    shown: LINE as f64,
                },
            };
            // A file has the other half.
            for _ in 0..20 {
                assert_eq!(trial.goes(LINE, LINE / 2, 0), Turn::MakesRoom);
            }
            trial
        }

        /// One round in which `all` a second came through of the node's bytes,
        /// `own` of them this session's, and the luckiest packet waited
        /// `waited_ms`.
        fn goes(&mut self, all: u64, own: u64, waited_ms: u64) -> Turn {
            let of = |rate: u64| rate * self.round.took_us / SEC;
            self.now += self.round.took_us;
            self.of_all += of(all);
            let there = 15 * MS + waited_ms * MS;
            self.insist.on_trip(there as i64, self.now, self.of_all);
            self.round.acked = of(own);
            (self.room.calls.through, self.room.calls.own) = (all, own);
            let round = self.round;
            let turn = self
                .insist
                .end_round(&round, Some(self.needs), &self.room, self.now);
            self.round.insists = turn == Turn::Insists;
            self.room.calls.insists = self.round.insists.then(|| self.insist.together());
            turn
        }

        /// Somebody else's queue stands there, and the call has a fifth of what
        /// it needs and more and more behind it.
        fn is_squeezed(&mut self) -> Turn {
            (self.needs.late, self.needs.waits) = (true, 100_000);
            self.round.rate = LINE as f64 / 10.0;
            self.goes(LINE / 10, LINE / 10, 100)
        }
    }

    /// It goes on when somebody else's queue has stood for two rounds, and has
    /// what it needs again. Then it looks for the rate of its path.
    #[test]
    fn a_call_goes_on_until_it_has_what_it_needs() {
        let mut trial = Trial::new();
        assert_eq!(trial.is_squeezed(), Turn::MakesRoom);
        assert_eq!(trial.is_squeezed(), Turn::Insists);
        for _ in 0..40 {
            assert_eq!(trial.goes(LINE / 2, LINE / 2, 150), Turn::Insists);
        }
        // The queue goes, it has caught up, and has no more to send.
        trial.needs.late = false;
        trial.round.held_back = true;
        let turns: Vec<_> = (0..6).map(|_| trial.goes(LINE / 2, LINE / 2, 5)).collect();
        assert_eq!(turns[0], Turn::Starts, "{turns:?}");
    }

    /// With a file to send it is never held back. It is done when nothing is late
    /// any more and no queue stands.
    #[test]
    fn one_with_a_file_goes_on_until_the_queue_is_gone() {
        let mut trial = Trial::new();
        trial.needs.beside = true;
        while trial.is_squeezed() != Turn::Insists {}
        trial.needs.late = false;
        trial.round.stands_us = 100_000.0;
        for _ in 0..40 {
            assert_eq!(trial.goes(LINE / 2, LINE / 2, 5), Turn::Insists);
        }
        trial.round.stands_us = 5_000.0;
        let before = trial.insist.clone();
        assert_eq!(trial.goes(LINE / 2, LINE / 2, 5), Turn::Starts);
        // Not while something is late, nor is one without a file done then.
        for (late, beside) in [(true, true), (false, false)] {
            trial.insist = before.clone();
            trial.round.insists = true;
            (trial.needs.late, trial.needs.beside) = (late, beside);
            assert_eq!(trial.goes(LINE / 2, LINE / 2, 5), Turn::Insists);
        }
    }

    /// Who has a file to send would fill the line. If the node gets less, a short
    /// queue is somebody else's as well.
    #[test]
    fn a_file_shows_sooner_that_somebody_else_is_there() {
        let half = LINE / 2;
        for (beside, all, theirs) in [(true, half, 3), (true, LINE, 0), (false, half, 0)] {
            let mut trial = Trial::new();
            trial.needs.beside = beside;
            (0..3).for_each(|_| _ = trial.goes(all, LINE / 10, 20));
            let found = trial.insist.queue.theirs;
            assert_eq!(found, theirs, "a file: {beside}, {all} bytes a second");
        }
    }

    /// Nor does it as long as nothing is late, or nobody could have what it
    /// lacks.
    #[test]
    fn who_is_not_squeezed_makes_room() {
        let mut in_time = Trial::new();
        let mut alone = Trial::new();
        for _ in 0..20 {
            assert_eq!(in_time.goes(LINE / 10, LINE / 10, 100), Turn::MakesRoom);
            // All of the line is this node's.
            (alone.needs.late, alone.needs.waits) = (true, 100_000);
            assert_eq!(alone.goes(LINE, LINE / 10, 100), Turn::MakesRoom);
        }
    }

    /// What it does itself is in vain when no more comes through for it: the
    /// queue was its own. It makes room, and tries again after two seconds, then
    /// after four, and so on, a minute at the most.
    #[test]
    fn who_insists_in_vain_waits_longer_each_time() {
        let mut trial = Trial::new();
        let (mut begins, mut ends) = (Vec::new(), Vec::new());
        while trial.now < 400 * SEC {
            let before = trial.round.insists;
            // The line carries a tenth from now on, and this node has it all.
            let waited = 100 + 50 * u64::from(before);
            (trial.needs.late, trial.needs.waits) = (true, 100_000);
            trial.round.rate = LINE as f64 / 10.0;
            // What it knew of the line it still thinks true.
            trial.insist.carried = [LINE as f64; 2];
            trial.insist.judged = 0.0;
            match (before, trial.goes(LINE / 10, LINE / 10, waited)) {
                (false, Turn::Insists) => begins.push(trial.now),
                (true, Turn::GivesUp) => ends.push(trial.now),
                (true, Turn::Insists) | (false, Turn::MakesRoom) => {}
                other => panic!("{other:?}"),
            }
        }
        assert!(ends.len() >= 7, "{ends:?}");
        for (n, (begun, ended)) in begins.iter().zip(&ends).enumerate() {
            let tried = ended - begun;
            assert!((500 * MS..700 * MS).contains(&tried), "{tried}");
            let Some(next) = begins.get(n + 1) else { break };
            let rested = next - ended;
            let pause = ((2 * SEC) << n).min(60 * SEC);
            assert!((pause..pause + 200 * MS).contains(&rested), "{n}: {rested}");
        }
    }

    /// Two calls of a node find the same queue: when one begins or finds that it
    /// is in vain, so do both, unless this one is known to be right.
    #[test]
    fn the_calls_of_a_node_go_together() {
        let mut trial = Trial::new();
        for _ in 0..60 {
            trial.goes(LINE / 10, LINE / 10, 5);
        }
        trial.room.calls.insists = Some(Insists {
            since: trial.now,
            before: LINE / 10,
            sure_until: 0,
        });
        // Not late, and by itself it would wait for more.
        trial.needs = Needs {
            rate: LINE / 2,
            ..Needs::default()
        };
        assert_eq!(trial.goes(LINE / 10, LINE / 10, 5), Turn::Insists);
        let sure = trial.insist.clone();
        trial.needs.late = true;
        trial.room.calls.in_vain_at = trial.now + MS;
        assert_eq!(trial.goes(LINE / 10, LINE / 10, 100), Turn::GivesUp);
        // It rests as if it had found out itself.
        trial.room.calls.in_vain_at = 0;
        for _ in 0..60 {
            assert_eq!(trial.is_squeezed(), Turn::MakesRoom);
        }

        let mut trial = Trial {
            insist: sure,
            ..trial
        };
        trial.round.insists = true;
        trial.insist.sure_until = trial.now + SEC;
        trial.room.calls.in_vain_at = trial.now + MS;
        assert_eq!(trial.goes(LINE / 10, LINE / 10, 100), Turn::Insists);
    }

    /// The rest of the viewer's line is for other calls, and one of them is short as
    /// well. Nobody is there who would make room, so this one does not insist. It
    /// would if they were not short, or if somebody else had a part of the line.
    #[test]
    fn nobody_insists_where_calls_fill_the_line() {
        let rest = LINE * 9 / 10;
        for (calls, short, insists) in [
            (rest, true, false),
            (rest, false, true),
            (LINE / 2, true, true),
        ] {
            let mut trial = Trial::new();
            trial.room.at_peer = Beside {
                calls,
                all: rest,
                short,
            };
            // It takes two seconds to find out. Did it insist until then, it ends.
            (0..70).for_each(|_| _ = trial.is_squeezed());
            let turns: Vec<_> = (0..300).map(|_| trial.is_squeezed()).collect();
            let found = turns.contains(&Turn::Insists);
            assert_eq!(found, insists, "{calls} bytes a second, short {short}");
            assert!(insists || !trial.round.insists);
        }
    }

    /// A file is none, neither its own nor one of somebody else's for the same
    /// viewer. Both count for what the line carries.
    #[test]
    fn only_calls_fill_the_line_as_calls() {
        // Tenths of the line: what comes of its own, what its call needs, what the
        // others' calls are, all that comes of them, and what trains show.
        for (came, needs, calls, all, shown, full) in [
            (1, 5, 9, 9, 10, true),
            (5, 1, 5, 5, 10, false),
            (1, 5, 5, 9, 6, false),
            (5, 1, 5, 5, 6, false),
        ] {
            let [came, needs, calls, all, shown] =
                [came, needs, calls, all, shown].map(|tenths| tenths * LINE / 10);
            let mut trial = Trial::new();
            trial.insist.line = Line::default();
            trial.needs.rate = needs;
            trial.round.shown = shown as f64;
            trial.room.at_peer = Beside {
                calls,
                all,
                short: false,
            };
            (0..70).for_each(|_| _ = trial.goes(came, came, 100));
            let found = trial.insist.line.is_full(trial.now);
            assert_eq!(found, full, "{came} and {calls} of {all}, {shown} shown");
        }

        let mut flows = Flows::default();
        flows.add(1, false);
        flows.add(3, true);
        flows.rates = [0, 300, 0, 700];
        let mut beside = Beside {
            calls: 300,
            all: 1_000,
            short: false,
        };
        assert_eq!(Beside::of(flows), beside);
        flows.add(1, true);
        beside.short = true;
        assert_eq!(Beside::of(flows), beside);
    }

    /// When the viewer's line has become half as wide, that shows after a while.
    #[test]
    fn what_the_viewers_line_carried_is_forgotten() {
        let mut trial = Trial::new();
        for (calls, secs, full) in [(9, 3, true), (4, 3, false), (4, 20, true)] {
            trial.round.shown = ((calls + 1) * LINE / 10) as f64;
            trial.room.at_peer = Beside {
                calls: calls * LINE / 10,
                all: calls * LINE / 10,
                short: true,
            };
            (0..secs * 34).for_each(|_| _ = trial.is_squeezed());
            let found = trial.insist.line.is_full(trial.now);
            assert_eq!(found, full, "{calls} tenths for {secs} seconds");
        }
    }

    /// What trains showed there counts for longer if it is too little for a call,
    /// for this one or for another.
    #[test]
    fn what_the_viewers_line_carries_is_known_while_any_call_is_short() {
        for (others, own) in [(true, false), (false, true), (false, false)] {
            let mut trial = Trial::new();
            trial.needs.late = own;
            trial.room.at_peer = Beside {
                calls: LINE * 9 / 10,
                all: LINE * 9 / 10,
                short: others,
            };
            for (shown, secs) in [(LINE, 3), (LINE / 2, 40)] {
                trial.round.shown = shown as f64;
                (0..secs * 34).for_each(|_| _ = trial.goes(LINE / 10, LINE / 10, 0));
            }
            let found = trial.insist.line.is_full(trial.now);
            assert_eq!(found, others || own, "others short {others}, own {own}");
        }
    }

    /// One that insists there gives up as soon as it loses a little, and may try
    /// again when that is over.
    #[test]
    fn who_meets_only_calls_gives_up_sooner() {
        let half = LINE / 2;
        for (others, loss, goes_on) in [
            (half, 0.05, false),
            (half, 0.01, true),
            (LINE / 4, 0.05, true),
            (0, 0.05, true),
        ] {
            let mut trial = Trial::new();
            trial.room.at_peer = Beside {
                calls: others,
                all: others,
                short: false,
            };
            if others == 0 {
                // It fills the line alone.
                trial.insist.line = Line::default();
                trial.round.shown = half as f64;
            }
            while trial.is_squeezed() != Turn::Insists {}
            trial.round.loss = loss;
            let all = (0..70).all(|_| trial.goes(half, half, 150) == Turn::Insists);
            assert_eq!(all, goes_on, "beside {others}, {loss} lost");
            if !goes_on {
                // The others take what it leaves.
                let rest = LINE * 9 / 10;
                trial.round.loss = 0.0;
                (trial.room.at_peer.calls, trial.room.at_peer.all) = (rest, rest);
                let again = (0..30).any(|_| trial.is_squeezed() == Turn::Insists);
                assert!(again && trial.insist.line.is_full(trial.now));
            }
        }
    }

    /// If all that the node sends waits, that is on its own line. Somebody else's
    /// upload may be there, whatever fills the viewer's.
    #[test]
    fn the_viewers_line_does_not_count_if_the_queue_is_at_home() {
        for queued in [false, true] {
            let mut trial = Trial::new();
            trial.room.at_peer = Beside {
                calls: LINE * 9 / 10,
                all: LINE * 9 / 10,
                short: true,
            };
            trial.room.calls.queued = queued;
            (0..70).for_each(|_| _ = trial.is_squeezed());
            let found = (0..300).any(|_| trial.is_squeezed() == Turn::Insists);
            assert_eq!(found, queued);
        }
    }

    /// Where the connections take turns no queue stands, and who sends more than its
    /// turn carries loses some of it. What is more important goes first there as well,
    /// though nobody knows who fills the line. That is so for a while after the last
    /// loss.
    #[test]
    fn who_loses_some_without_a_queue_takes_turns() {
        for (loss, waited, urgent, turns) in [
            (0.01, 5, true, true),
            (0.01, 5, false, true),
            (0.002, 5, true, false),
            (0.01, 50, true, false),
        ] {
            let mut trial = Trial::new();
            trial.room.urgent = urgent;
            (trial.needs.late, trial.needs.waits) = (true, 100_000);
            trial.round.rate = LINE as f64 / 10.0;
            trial.round.loss = loss;
            let case = alloc::format!("{loss} lost, {waited} ms, urgent {urgent}");
            let mut goes = |rounds: usize| {
                let goes = |_| trial.goes(LINE / 10, LINE / 10, waited);
                let all: Vec<_> = (0..rounds).map(goes).collect();
                trial.round.loss = 0.0;
                let takes_turns = trial.insist.takes_turns(trial.now);
                (takes_turns, all.contains(&Turn::Insists))
            };
            assert_eq!(goes(100).0, turns, "{case}");
            // So it is for two seconds and a half, but not for six.
            assert_eq!(goes(85), (turns, !(turns && urgent)), "{case}, soon after");
            assert!(!goes(115).0, "{case}, later");
        }
    }

    /// Nobody makes room for one whose packets are lost.
    #[test]
    fn who_loses_too_much_gives_up() {
        let mut trial = Trial::new();
        while trial.is_squeezed() != Turn::Insists {}
        trial.round.loss = 0.3;
        let mut rounds = 0;
        while trial.goes(LINE / 2, LINE / 2, 150) == Turn::Insists {
            rounds += 1;
            assert!(rounds < 40, "it goes on");
        }
        assert!(rounds > 10, "after {rounds} rounds");
    }

    /// The node's own queue gets shorter when it sends less for a moment, and
    /// somebody else's does not.
    #[test]
    fn whose_a_queue_is_shows_when_less_is_sent() {
        for ours in [true, false] {
            let mut queue = Queue::default();
            let (mut left, mut of_all, mut waited) = (0, 0, 100_000.0);
            queue.waited_us(0);
            for round in 0..40 {
                // Every other round it sends half.
                let part = 1 + round % 2;
                left += 30 * MS;
                of_all += LINE * 30 / 1_000 / part;
                if ours {
                    waited += if part == 2 { -15_000.0 } else { 15_000.0 };
                }
                queue.low = Some(Low {
                    waited_us: waited,
                    left_us: left,
                    of_all,
                });
                queue.end_round(true, 30_000.0, LINE as f64);
                if round > 8 && !ours {
                    assert!(queue.is_theirs());
                }
            }
            assert_eq!(queue.theirs, if ours { 0 } else { ROUNDS_MOST });
            // One that is short is nobody's.
            queue.low = Some(Low {
                waited_us: 20_000.0,
                left_us: left,
                of_all,
            });
            queue.end_round(true, 30_000.0, LINE as f64);
            assert_eq!(queue.theirs, 0);
        }
    }

    /// While a queue stands the way without one does not show. It is not
    /// forgotten for that, for ten minutes. But a way that takes as much longer
    /// all the time has become longer.
    #[test]
    fn a_queue_that_stands_for_minutes_is_not_taken_for_the_way() {
        // Each packet waits so long, for so many seconds. How much shorter than it
        // is that seems in the last one, milliseconds.
        let missed = |trial: &mut Trial, secs: u64, waited_ms: &dyn Fn(u64) -> u64| {
            let (from, mut missed) = (trial.now, 0);
            while trial.now < from + secs * SEC {
                let waited_ms = waited_ms((trial.now - from) / MS);
                trial.goes(LINE, LINE / 2, waited_ms);
                missed = waited_ms - (trial.insist.queue.stands_us() / 1e3) as u64;
            }
            missed
        };
        // Up to 160 ms and back to 60, every four seconds.
        let tcp = |at: u64| 60 + (at % 4_000) / 40;
        let mut trial = Trial::new();
        assert_eq!(missed(&mut trial, 400, &tcp), 0);
        // It is gone for a moment, and stands for as long again and longer.
        assert_eq!(missed(&mut trial, 1, &|_| 0), 0);
        assert_eq!(missed(&mut trial, 590, &tcp), 0);
        // Now the clocks may have drifted apart.
        assert_eq!(missed(&mut trial, 40, &tcp), 60);

        // The way is longer, and a little shaky.
        let mut trial = Trial::new();
        missed(&mut trial, 30, &tcp);
        assert_eq!(missed(&mut trial, 25, &|at| 100 + at % 11), 100);
    }

    /// How fast it sends: what it is given and a part of what waits, but not much
    /// more than the first, no more than the line is known to carry for all calls
    /// of the node, and without a queue not much more than just came through.
    #[test]
    fn it_sends_what_it_needs_and_not_much_more() {
        let mut insist = Trial::new().insist;
        let needs = |rate: u64, waits: u64| Needs {
            rate,
            waits,
            late: true,
            beside: false,
        };
        let calls = |needs: u64| Calls {
            needs,
            ..Calls::default()
        };
        let half = LINE / 2;
        insist.queue.theirs = 2;
        let pace = |insist: &Insist, rate, waits, all| {
            (insist.pace(needs(rate, waits), calls(all), 0.0) / LINE as f64 * 1e3) as u64
        };
        assert_eq!(pace(&insist, half, 0, half), 500);
        assert_eq!(pace(&insist, half, 25_000, half), 550);
        assert_eq!(pace(&insist, half, 1_000_000, half), 625);
        // Others need the other half.
        assert_eq!(pace(&insist, half, 1_000_000, LINE), 525);
        // All together need four times what the line ever carried.
        insist.through = 0.0;
        assert_eq!(pace(&insist, half, 1_000_000, 4 * LINE), 250);
        // No queue, and little came through.
        (insist.queue.theirs, insist.through) = (0, LINE as f64 / 5.0);
        assert_eq!(pace(&insist, half, 1_000_000, half), 300);
        let least = insist.pace(needs(half, 1_000_000), calls(half), 0.4 * LINE as f64);
        assert_eq!(least, 0.4 * LINE as f64);
    }

    /// Between two pictures it is given nothing. What has not gone yet of the last
    /// one does not stand still for that: it goes as fast as what came through. A
    /// file has to wait.
    #[test]
    fn the_end_of_a_picture_goes_as_fast_as_the_rest() {
        let insist = Trial::new().insist;
        let pace = |rate, beside| {
            let needs = Needs {
                rate,
                waits: 1_000,
                late: false,
                beside,
            };
            insist.pace(needs, Calls::default(), 0.0) as u64
        };
        assert_eq!(pace(0, false), LINE / 2);
        assert_eq!(pace(0, true), 2_000);
        assert_eq!(pace(LINE / 4, true), LINE / 4 + 2_000);
    }
}
