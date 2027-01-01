//! What the packets that stood in the queue at an uplink say of it, all of them
//! together.
//!
//! While there is a queue a packet is through when all is that came before it:
//! what the node had sent by then, and what others had until it left. So by the
//! clocks of its session it was on its way for so long, but for something that is
//! the same for all packets of that session:
//!
//! ```text
//! before / takes - left * own / takes
//! ```
//!
//! `before` is how much the node sent before it, and `left` when it left. Of what
//! the uplink `takes` in a second the others leave the node `own`. These two are the
//! same for all sessions, and the straight lines that come closest to what most of
//! the packets say tell both.
//!
//! They do if the node did not always send as fast. If it did, a slow uplink of
//! its own looks just like a part of a fast one, and then many lines come as close.
//! So how far off they may be counts as much as where they are.

use super::{Sample, OTHERS, QUEUE_US};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Fewer packets than so many say nothing, and one for each session on top.
const LEAST_PACKETS: usize = 4;
/// How often the lines are drawn anew. Each time a packet counts the less the
/// further off it was, but nobody is closer than this, in microseconds.
const ROUNDS: usize = 10;
const CLOSE_US: f64 = 300.0;
/// Most packets are off by this at the least, and one that is so many times as far
/// off waited somewhere else. More than so many of them may not have.
const OFF_US: f64 = 200.0;
const FAR: f64 = 3.0;
const FEW: f64 = 0.15;
/// What others send comes in clumps, so packets that leave within so much time
/// are off together.
const CLUMP_US: f64 = 40_000.0;
/// What the uplink takes is known if it is off by no more than such a part of it.
const KNOWN: f64 = 0.03;
/// Others are there if their part is so many times as large as it may be off.
const CERTAIN: f64 = 4.0;
/// Nobody is if a part that matters would show: if it is off by no more than this,
/// or than this and the node sent so much more at times that it made up for so
/// many microseconds.
const NOBODY: f64 = 0.01;
const NOBODY_VARIED: f64 = 0.02;
const VARIED_US: f64 = 5_000.0;

/// What an uplink takes, and whether others send through it.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(super) struct Fit {
    /// Bytes a second.
    pub takes: f64,
    /// `None`: that is not certain.
    pub others: Option<bool>,
}

impl Fit {
    /// What these say that came through, in whatever order they are.
    pub(super) fn of<'a>(samples: impl Iterator<Item = &'a Sample>) -> Option<Self> {
        let mut points = Points::of(since_it_was_empty(samples.collect()))?;
        let both = points.lines(false)?;
        let part = 1.0 - both.own;
        let matters = 1.0 - 1.0 / OTHERS;
        let others = part > matters && part * part > CERTAIN * CERTAIN * both.own_off2;
        let is_off = |by: f64| both.own_off2 <= by * by;
        let varied = both.varied2 >= VARIED_US * VARIED_US;
        let nobody = part.abs() <= matters && (is_off(NOBODY) || varied && is_off(NOBODY_VARIED));
        // If they do not show, lines that leave them out say much better what the
        // uplink takes.
        let is_known = |lines: &Lines| lines.off2 <= KNOWN * KNOWN;
        let known = Some(both).filter(is_known)?;
        let known = match others {
            true => known,
            false => points.lines(true).filter(is_known)?,
        };
        Some(Fit {
            takes: known.takes,
            others: (others || nobody).then_some(others),
        })
    }
}

/// Those that left since the uplink last had nothing to do, or next to nothing, in
/// the order in which the node let them go.
fn since_it_was_empty(mut samples: Vec<&Sample>) -> Vec<&Sample> {
    samples.sort_unstable_by_key(|s| s.packet.before);
    let (mut first, mut through) = (0, 0);
    for (n, s) in samples.iter().enumerate() {
        let packet = &s.packet;
        if packet.left_us.saturating_add(QUEUE_US) > through {
            first = n;
        }
        let queued = packet.there_us.saturating_sub(packet.least_us).max(0);
        through = through.max(packet.left_us.saturating_add(queued as u64));
    }
    samples.split_off(first)
}

/// One packet, as far as the lines go.
#[derive(Debug, Clone, Copy)]
struct Point {
    /// To which peer it went, and which are alike: those of one session, if they
    /// are full ones or if they are not.
    who: usize,
    kind: usize,
    /// How much was sent before it, when it left and how long it was on its way.
    is: [f64; 3],
    /// The same without what those of its kind have in common.
    own: [f64; 3],
    /// How much it counts, and how far off it is.
    weight: f64,
    off: f64,
}

/// The packets that stood in one queue.
#[derive(Debug)]
struct Points {
    points: Vec<Point>,
    kinds: usize,
    peers: usize,
}

/// The straight lines that come closest to them, one for each kind.
#[derive(Debug, Clone, Copy)]
struct Lines {
    /// Bytes a second, and how far off that may be, as a part of it, squared.
    takes: f64,
    off2: f64,
    /// What the others leave the node, as a part of that, and how far off this may
    /// be, squared.
    own: f64,
    own_off2: f64,
    /// By how much what the node sent went up and down, in the time that the uplink
    /// takes for it, squared.
    varied2: f64,
}

impl Points {
    fn of(samples: Vec<&Sample>) -> Option<Self> {
        let first = samples.first()?.packet;
        let (mut peers, mut kinds) = (BTreeMap::new(), BTreeMap::new());
        let mut many: Vec<usize> = Vec::new();
        let mut points = Vec::with_capacity(samples.len());
        for s in samples {
            let next = peers.len();
            let who = *peers.entry(s.who).or_insert(next);
            let next = kinds.len();
            let kind = *kinds.entry((s.session, s.packet.full)).or_insert(next);
            many.resize(kinds.len(), 0);
            many[kind] += 1;
            let since = |now: u64, first: u64| now as f64 - first as f64;
            let is = [
                since(s.packet.before, first.before),
                since(s.packet.left_us, first.left_us),
                s.packet.there_us as f64 - first.there_us as f64,
            ];
            points.push(Point {
                who,
                kind,
                is,
                own: is,
                weight: 1.0,
                off: 0.0,
            });
        }
        // A single one of its kind says nothing.
        points.retain(|p| many[p.kind] > 1);
        let kinds = many.iter().filter(|&&many| many > 1).count();
        (points.len() >= kinds + LEAST_PACKETS).then_some(Points {
            points,
            kinds: many.len(),
            peers: peers.len(),
        })
    }

    /// `alone`: nobody else sends. `None`: these did not stand in one queue, or it
    /// does not show.
    fn lines(&mut self, alone: bool) -> Option<Lines> {
        self.points.iter_mut().for_each(|p| p.weight = 1.0);
        let (mut each, mut later) = (0.0, -1.0);
        for _ in 0..ROUNDS {
            let [bb, bt, tt, by, ty] = self.sums();
            if alone {
                each = (by + bt) / bb;
            } else {
                let both = bb * tt - bt * bt;
                if both <= 1e-9 * bb * tt {
                    return None;
                }
                each = (by * tt - ty * bt) / both;
                later = (ty * bb - by * bt) / both;
            }
            for p in &mut self.points {
                p.off = p.own[2] - each * p.own[0] - later * p.own[1];
                p.weight = 1.0 / p.off.abs().max(CLOSE_US);
            }
        }

        let mut offs: Vec<f64> = self.points.iter().map(|p| p.off.abs()).collect();
        offs.sort_unstable_by(f64::total_cmp);
        let usual = (1.5 * offs[offs.len() / 2]).max(OFF_US);
        for p in &mut self.points {
            p.weight = f64::from(u8::from(p.off.abs() <= FAR * usual));
        }
        if !self.are_in_one_queue() {
            return None;
        }

        // By how much either would be another one if a packet had been on its way for
        // longer.
        let [bb, bt, tt, ..] = self.sums();
        let tells = if alone {
            bb
        } else {
            bb - bt * bt / tt.max(1.0)
        };
        if !(each > 0.0 && tells > 0.0) {
            return None;
        }
        let turns = (tt - bt * bt / bb).max(1.0);
        let moves = |p: &Point| {
            let [b, t, _] = p.own;
            match alone {
                true => (b / bb, 0.0),
                false => (
                    (b - t * bt / tt.max(1.0)) / tells,
                    (t - b * bt / bb) / turns,
                ),
            }
        };
        let since = self.points.iter().fold(f64::MAX, |min, p| min.min(p.is[1]));
        let mut clumps: BTreeMap<u64, (f64, f64)> = BTreeMap::new();
        for p in &self.points {
            let off = p.weight * (p.own[2] - each * p.own[0] - later * p.own[1]);
            let (by_each, by_later) = moves(p);
            let clump = clumps.entry(((p.is[1] - since) / CLUMP_US) as u64);
            let clump = clump.or_insert((0.0, 0.0));
            *clump = (clump.0 + by_each * off, clump.1 + by_later * off);
        }
        let many = clumps.len() as f64;
        let free = many / (many - if alone { 2.0 } else { 3.0 }).max(1.0);
        let moved = clumps.values().fold((0.0, 0.0), |sum, by| {
            (sum.0 + by.0 * by.0, sum.1 + by.1 * by.1)
        });
        let each_off2 = (free * moved.0).max(usual * usual / tells);
        let later_off2 = (free * moved.1).max(usual * usual / turns);
        Some(Lines {
            takes: 1e6 / each,
            off2: each_off2 / (each * each),
            own: -later,
            own_off2: later_off2,
            varied2: tells / self.points.len() as f64 * each * each,
        })
    }

    /// Takes the mean of its kind off each. Says what is left of `before` and `left`,
    /// squared and one times the other, and either of them times how long it took.
    fn sums(&mut self) -> [f64; 5] {
        let mut means = alloc::vec![[0.0; 4]; self.kinds];
        for p in &self.points {
            let mean = &mut means[p.kind];
            mean[3] += p.weight;
            for (sum, is) in mean.iter_mut().zip(p.is) {
                *sum += p.weight * is;
            }
        }
        let mut sums = [0.0; 5];
        for p in &mut self.points {
            let mean = &means[p.kind];
            for ((own, is), sum) in p.own.iter_mut().zip(p.is).zip(mean) {
                *own = is - sum / mean[3].max(f64::MIN_POSITIVE);
            }
            let [b, t, y] = p.own;
            let all = [b * b, b * t, t * t, b * y, t * y];
            for (sum, one) in sums.iter_mut().zip(all) {
                *sum += p.weight * one;
            }
        }
        sums
    }

    /// Nearly all count, and most of those to a second peer do. A file to one with a
    /// slow line of its own is most of what the node sends at times, and nobody else
    /// waits for that.
    fn are_in_one_queue(&self) -> bool {
        let mut peers = alloc::vec![(0.0, 0.0); self.peers];
        for p in &self.points {
            let (count, all) = &mut peers[p.who];
            *count += p.weight;
            *all += 1.0;
        }
        let count: f64 = peers.iter().map(|(count, _)| count).sum();
        let most = peers.iter().filter(|(count, all)| 2.0 * count > *all);
        count >= (1.0 - FEW) * self.points.len() as f64 && most.count() > 1
    }
}

#[cfg(test)]
mod tests {
    use super::super::Through;
    use super::*;
    use proptest::prelude::*;

    const MBIT: f64 = 125_000.0;
    const PACKET: u64 = 1_200;

    /// A node that sends through a line that others may use as well.
    struct Line {
        takes: f64,
        /// When the line has nothing to do any more, and how much of the others' is
        /// sent in a second.
        free: f64,
        others: f64,
        now: f64,
        sent: u64,
        many: usize,
        /// How long the way of a packet takes by chance, at the most.
        varies_us: f64,
        dice: u64,
        samples: Vec<Sample>,
    }

    impl Line {
        /// Mbit/s.
        fn new(takes: f64, others: f64) -> Self {
            Line {
                takes: takes * MBIT,
                free: 0.0,
                others: others * MBIT,
                now: 5e6,
                sent: 1_000_000,
                many: 0,
                varies_us: 200.0,
                dice: 1,
                samples: Vec::new(),
            }
        }

        fn random(&mut self) -> f64 {
            self.dice = self.dice.wrapping_mul(6_364_136_223_846_793_005) + 1;
            (self.dice >> 32) as f64 / f64::from(u32::MAX)
        }

        /// The line has had nothing to do for so long, or has so much of the others'
        /// in it.
        fn queue(mut self, us: f64) -> Self {
            self.free = self.now + us;
            self
        }

        /// The node sends to its peers in turn, at so many Mbit/s for so long.
        fn sends(mut self, mbit: f64, ms: f64, peers: u64) -> Self {
            let until = self.now + ms * 1e3;
            while self.now < until {
                self.one(self.many as u64 % peers);
                let later = PACKET as f64 * 1e6 / (mbit * MBIT);
                self.goes_on(later);
            }
            self
        }

        /// Now many packets at once and now few, for so long, and about as much as the
        /// others leave it.
        fn sends_at_times(&mut self, ms: f64) {
            let until = self.now + ms * 1e3;
            while self.now < until {
                let many = (self.random() * 12.0) as u64;
                for n in 0..many {
                    self.one(n % 3);
                    self.goes_on(50.0);
                }
                let least = (many * PACKET) as f64 * 1e6 / (self.takes - self.others);
                let later = least * (0.6 + 0.8 * self.random());
                self.goes_on(later);
            }
        }

        fn goes_on(&mut self, us: f64) {
            self.now += us;
            self.free = self.free.max(self.now - us) + us * self.others / self.takes;
        }

        fn one(&mut self, who: u64) {
            let packet = PACKET as f64 * 1e6 / self.takes;
            self.free = self.free.max(self.now) + packet;
            let queued = self.free - self.now + self.varies_us * self.random();
            // Their clocks are far apart.
            let least_us = 15_000 - (who as i64 + 1) * 1_000_000_000;
            self.samples.push(Sample {
                who,
                session: who,
                at: self.now as u64,
                packet: Through {
                    left_us: self.now as u64,
                    before: self.sent,
                    there_us: least_us + queued as i64,
                    least_us,
                    full: true,
                },
            });
            self.sent += PACKET;
            self.many += 1;
        }

        fn fit(&self) -> Option<Fit> {
            Fit::of(self.samples.iter())
        }
    }

    /// What it takes and who else is there.
    fn is(fit: Option<Fit>, takes: f64, by: f64, others: Option<bool>) {
        let fit = fit.unwrap_or_else(|| panic!("nothing of {takes}"));
        let found = fit.takes / MBIT;
        assert!((found / takes - 1.0).abs() < by, "{found} of {takes}");
        assert_eq!(fit.others, others, "{found} of {takes}");
    }

    /// A node that sends now more and now less knows what its uplink takes, and that
    /// nobody else is there.
    #[test]
    fn a_node_that_is_alone_knows_it() {
        for takes in [5.0, 20.0, 100.0, 1_000.0] {
            for peers in [2, 5] {
                let line = Line::new(takes, 0.0).queue(20_000.0);
                let line = line.sends(1.4 * takes, 40.0, peers);
                let line = line.sends(0.8 * takes, 80.0, peers);
                is(line.fit(), takes, 0.01, Some(false));
            }
        }
    }

    /// If others are there it sees that, and what they leave it does not pass for what
    /// the uplink takes.
    #[test]
    fn a_node_that_is_not_alone_knows_it_as_well() {
        for (takes, others) in [(20.0, 6.0), (20.0, 12.0), (100.0, 40.0)] {
            let line = Line::new(takes, others).queue(50_000.0);
            let line = line.sends(takes - others, 40.0, 3);
            let line = line.sends(1.5 * (takes - others), 60.0, 3);
            let line = line.sends(0.5 * (takes - others), 60.0, 3);
            is(line.fit(), takes, 0.03, Some(true));
        }
    }

    /// One that always sends as fast cannot tell its own slow uplink from a part of a
    /// fast one, and does not say that it can.
    #[test]
    fn who_always_sends_as_fast_does_not_know() {
        for dice in 1..40 {
            for own in [0.5, 0.8, 1.0] {
                let mut line = Line::new(20.0, 20.0 * (1.0 - own)).queue(60_000.0);
                line.dice = dice;
                for n in 0..200 {
                    line.one(n % 3);
                    let later = PACKET as f64 * 1e6 / (20.0 * own * MBIT);
                    let later = later * (0.7 + 0.6 * line.random());
                    line.goes_on(later);
                }
                let fit = line.fit();
                assert!(fit.is_none_or(|fit| fit.others.is_none()), "{fit:?}");
            }
        }
    }

    /// However the node sends, now many at once and now few, it does not say that
    /// others are there if they are not, nor that they are not if they are. Mostly it
    /// knows.
    #[test]
    fn what_is_certain_is_right() {
        for others in [0.0, 4.0, 8.0, 12.0] {
            let (mut known, mut wrong) = (0, 0);
            for dice in 1..=400 {
                let mut line = Line::new(20.0, others).queue(40_000.0);
                (line.dice, line.varies_us) = (dice, 400.0);
                line.sends_at_times(150.0);
                if let Some(is) = line.fit().and_then(|fit| fit.others) {
                    known += 1;
                    wrong += usize::from(is != (others > 0.0));
                }
            }
            assert_eq!(wrong, 0, "of {known} with {others}");
            assert!(known > 200, "{known} of 400 with {others}");
        }
    }

    /// For a short time it may look by chance as if others had a part.
    #[test]
    fn what_chance_makes_is_not_certain() {
        for dice in 1..=4_000 {
            let mut line = Line::new(20.0, 0.0).queue(40_000.0);
            (line.dice, line.varies_us) = (dice, 800.0);
            line.sends_at_times(25.0);
            let others = line.fit().and_then(|fit| fit.others);
            assert_ne!(others, Some(true), "{dice}");
        }
    }

    /// It looks as if the node got more than there is, for the way gets shorter all
    /// the time. Then nothing is certain.
    #[test]
    fn who_gets_more_than_there_is_does_not_know() {
        let line = Line::new(20.0, 0.0).queue(20_000.0);
        let mut line = line.sends(28.0, 40.0, 3).sends(16.0, 80.0, 3);
        for s in &mut line.samples {
            s.packet.there_us -= (s.packet.left_us as i64 - 5_000_000) / 10;
        }
        assert_eq!(line.fit().and_then(|fit| fit.others), None);
    }

    /// Nothing holds any more of what was before the uplink had nothing to do: it may
    /// have been faster, or others may have been there.
    #[test]
    fn what_was_before_it_was_empty_does_not_count() {
        for before in [10.0, 40.0] {
            let line = Line::new(before, 4.0).queue(20_000.0);
            let mut line = line.sends(1.5 * before, 40.0, 3);
            line.goes_on(300_000.0);
            (line.takes, line.others) = (20.0 * MBIT, 0.0);
            let line = line.sends(28.0, 40.0, 3).sends(16.0, 40.0, 3);
            is(line.fit(), 20.0, 0.01, Some(false));
        }
    }

    /// Its queue may have been gone but for a moment, or nearly.
    #[test]
    fn what_was_before_it_was_nearly_empty_does_not_count_either() {
        let line = Line::new(20.0, 10.0).queue(20_000.0);
        let mut line = line.sends(15.0, 60.0, 3);
        line.others = 0.0;
        while line.free > line.now + 1_000.0 {
            line.goes_on(100.0);
        }
        let line = line.sends(28.0, 40.0, 3).sends(16.0, 40.0, 3);
        is(line.fit(), 20.0, 0.01, Some(false));
    }

    /// Most of what the node sends is for somebody with a slow line, and waits there.
    /// Nobody else's does, whether that is for one or for many. Two sessions with the
    /// same peer are no two peers.
    #[test]
    fn the_queue_of_one_peer_is_not_that_of_all() {
        for (every, others, sessions) in [(3, 1, 1), (10, 1, 1), (10, 100, 1), (10, 1, 2)] {
            let mut line = Line::new(1_000.0, 0.0);
            for n in 0..200 {
                let is_other = n % every == 0;
                line.one(if is_other { 1 + n / every % others } else { 0 });
                line.goes_on(if n < 100 { 1_000.0 } else { 2_500.0 });
            }
            let mut free = 0.0;
            for (s, n) in line.samples.iter_mut().zip(0..).filter(|(s, _)| s.who == 0) {
                let left = s.packet.left_us as f64;
                free = f64::max(free, left + 10_000.0) + PACKET as f64 * 1e6 / (5.0 * MBIT);
                s.packet.there_us += (free - left) as i64;
                s.session = 1_000 + n % sessions;
            }
            assert_eq!(line.fit(), None, "{every} {others} {sessions}");
        }
    }

    /// The lines go through a few packets in any case. They count if they are more
    /// than that.
    #[test]
    fn a_few_packets_say_nothing() {
        for (many, says) in [(5, false), (6, true)] {
            let line = Line::new(20.0, 0.0).queue(20_000.0);
            let mut line = line.sends(28.0, 60.0, 2).sends(10.0, 90.0, 2);
            let all = core::mem::take(&mut line.samples);
            let each = (all.len() / many) | 1;
            line.samples = all.into_iter().step_by(each).take(many).collect();
            assert_eq!(line.samples.len(), many);
            let points = Points::of(line.samples.iter().collect());
            assert_eq!(points.is_some(), says, "{many}");
        }
    }

    /// Some of them waited elsewhere, and that does not matter. If many did, they say
    /// nothing.
    #[test]
    fn a_few_that_waited_elsewhere_do_not_matter() {
        let line = || {
            let line = Line::new(20.0, 0.0).queue(20_000.0);
            line.sends(28.0, 40.0, 3).sends(16.0, 80.0, 3)
        };
        let late = |every: usize| {
            let mut line = line();
            for s in line.samples.iter_mut().step_by(every) {
                s.packet.there_us += 30_000;
            }
            line.fit()
        };
        is(late(10), 20.0, 0.01, Some(false));
        assert_eq!(late(4), None);
    }

    /// Small packets are on their way for another time than large ones, and each
    /// session has a clock of its own.
    #[test]
    fn only_those_of_one_kind_are_alike() {
        let line = Line::new(20.0, 0.0).queue(20_000.0);
        let mut line = line.sends(28.0, 40.0, 2).sends(16.0, 80.0, 2);
        for (n, s) in line.samples.iter_mut().enumerate() {
            if n % 5 < 2 {
                s.packet.full = false;
                s.packet.there_us -= 9_000;
            }
            if n % 3 == 0 {
                s.session += 100;
                s.packet.there_us += 5_000_000;
            }
        }
        is(line.fit(), 20.0, 0.01, Some(false));
    }

    proptest! {
        /// Whatever a peer says, it is a number.
        #[test]
        fn whatever_they_say_it_is_a_number(
            all in proptest::collection::vec(
                (0..4_u64, any::<bool>(), any::<[u64; 2]>(), any::<[i64; 2]>(), 0..60_u32),
                0..100,
            ),
        ) {
            let samples: Vec<Sample> = all
                .into_iter()
                .map(|(who, full, [left_us, before], [there_us, least_us], less)| Sample {
                    who,
                    session: who,
                    at: 0,
                    packet: Through {
                        left_us: left_us >> less,
                        before: before >> less,
                        there_us: there_us >> less,
                        least_us: least_us >> less,
                        full,
                    },
                })
                .collect();
            if let Some(fit) = Fit::of(samples.iter()) {
                prop_assert!(fit.takes > 0.0, "{fit:?}");
            }
        }
    }
}
