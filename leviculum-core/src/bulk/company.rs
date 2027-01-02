//! What a node's sessions have to know of each other.
//!
//! Two links of one node nearly always share the narrowest place on their way:
//! what leaves shares the node's uplink, what comes its downlink. No session
//! sees that by itself, so each says which priorities it has under way, and how
//! much of each, and hears about the others. It then makes room for what is
//! more important ([`super::control`]), takes no more from what is less
//! important than that has, and tells its peer, whose streams share the
//! downlink here with others that the peer knows nothing of.

use super::session::{PICTURES, PRIORITIES};

/// How long after the last bytes of its streams a priority counts as under
/// way: longer than between two pictures of a screen where little happens.
pub(super) const UNDER_WAY_US: u64 = 5_000_000;
/// How long one counts as short after it said so last.
const SHORT_US: u64 = 250_000;
/// And how long its calls insist.
const INSISTS_US: u64 = 50_000;

/// Something for each priority.
pub(super) type Each = [u64; PRIORITIES];

/// The rate of a priority of which the peer did not say it.
const UNKNOWN: u64 = u64::MAX;

/// How much of each priority there was over the last 200 to 400 ms: a few
/// pictures of a call, so that one alone does not make a rate.
#[derive(Debug, Clone, Copy, Default)]
pub(super) struct Meter {
    /// Which fifth of a second it is, what that saw so far and the one before.
    slot: u64,
    now: Each,
    before: Each,
}

impl Meter {
    const SLOT_US: u64 = 200_000;

    pub(super) fn count(&mut self, bytes: Each, now_us: u64) {
        self.turn(now_us);
        for (all, more) in self.now.iter_mut().zip(bytes) {
            *all += more;
        }
    }

    /// Bytes a second.
    pub(super) fn rates(mut self, now_us: u64) -> Each {
        self.turn(now_us);
        let left = Self::SLOT_US - now_us % Self::SLOT_US;
        core::array::from_fn(|n| {
            let lately = self.now[n] + self.before[n] * left / Self::SLOT_US;
            lately * (1_000_000 / Self::SLOT_US)
        })
    }

    fn turn(&mut self, now_us: u64) {
        let slot = now_us / Self::SLOT_US;
        if slot > self.slot {
            let next = slot == self.slot + 1;
            self.before = if next { self.now } else { Each::default() };
            self.now = Each::default();
            self.slot = slot;
        }
    }
}

/// A rate as a frame carries it: a byte that grows by eight for each doubling,
/// 0 for one that is not said.
fn coded(rate: u64) -> u8 {
    if rate == UNKNOWN {
        return 0;
    }
    let kilobits = (rate / 125 + 1).min(1 << 31);
    let doublings = kilobits.ilog2();
    let eighths = (kilobits << 3 >> doublings) - 8;
    (1 + 8 * u64::from(doublings) + eighths) as u8
}

fn decoded(code: u8) -> u64 {
    let Some(code) = code.checked_sub(1).map(u64::from) else {
        return UNKNOWN;
    };
    (((8 + code % 8) << (code / 8) >> 3) - 1) * 125
}

/// The priorities of which streams are under way, how much of each, and those
/// of them that are short: that wait for their path, and have for longer than
/// a round trip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flows {
    /// A bit for each priority under way, four more for those that are short.
    kinds: u8,
    /// Bytes a second of each.
    pub(super) rates: Each,
    /// Bytes of each since the session said so last.
    pub(super) moved: Each,
}

impl Flows {
    const ALL: u8 = (1 << PRIORITIES) - 1;

    /// One of `priority` (0 to 3) is under way, and maybe short.
    pub fn add(&mut self, priority: usize, short: bool) {
        let bits = 1 | u8::from(short) << PRIORITIES;
        self.kinds |= bits << priority.min(PRIORITIES - 1);
    }

    /// So many bytes of `priority` moved since this was said last. A session
    /// says so by itself; this is for what the node sends or gets besides.
    pub fn count(&mut self, priority: usize, bytes: u64) {
        self.moved[priority.min(PRIORITIES - 1)] += bytes;
    }

    /// Bytes a second of `priority`, if it is under way and that is known.
    pub fn rate(self, priority: usize) -> Option<u64> {
        let under_way = priority < PRIORITIES && self.kinds & 1 << priority != 0;
        let rate = self.rates.get(priority).filter(|_| under_way)?;
        Some(*rate).filter(|rate| *rate != UNKNOWN)
    }

    fn of(kinds: u8) -> Flows {
        Flows {
            kinds,
            ..Flows::default()
        }
    }

    /// These and those of another place on the way. Of each there is as much
    /// as where there is more: only one place is the narrowest.
    pub(super) fn with(self, other: Flows) -> Flows {
        Flows {
            kinds: self.kinds | other.kinds,
            rates: core::array::from_fn(|n| self.rates[n].max(other.rates[n])),
            moved: Each::default(),
        }
    }

    pub(super) fn is_empty(self) -> bool {
        self.kinds & Self::ALL == 0
    }

    /// Whether there are several, so that the bytes alone do not say which
    /// they belong to.
    pub(super) fn is_mixed(self) -> bool {
        (self.kinds & Self::ALL).count_ones() > 1
    }

    /// The most important priority under way, and the least.
    pub(super) fn first(self) -> Option<usize> {
        let first = (self.kinds & Self::ALL).trailing_zeros() as usize;
        (first < PRIORITIES).then_some(first)
    }

    /// The most important of those that take a share of the path: all but the
    /// first, which is for what is small.
    pub(super) fn first_large(self) -> Option<usize> {
        Flows::of(self.kinds & !1).first()
    }

    pub(super) fn last(self) -> Option<usize> {
        (self.kinds & Self::ALL)
            .checked_ilog2()
            .map(|last| last as usize)
    }

    /// The sound and the pictures of these.
    pub(super) fn of_call(self) -> Flows {
        let call = (1 << (PICTURES + 1)) - 1;
        let mut flows = Flows::of(self.kinds & (call | call << PRIORITIES));
        let rates = flows.rates.iter_mut().zip(self.rates);
        for (rate, all) in rates.take(PICTURES + 1) {
            *rate = all;
        }
        flows
    }

    /// The part of `bytes` that they are, if as much of each went as lately.
    pub(super) fn call_of(self, bytes: u64) -> u64 {
        let [call, all] = [self.of_call(), self].map(|flows| flows.known() as f64);
        match self.last() {
            Some(last) if last > PICTURES => (bytes as f64 * call / all.max(1.0)) as u64,
            Some(_) => bytes,
            None => 0,
        }
    }

    /// The most important priority that is short.
    pub(super) fn first_short(self) -> Option<usize> {
        Flows::of(self.kinds >> PRIORITIES).first()
    }

    /// Bytes a second of all that is less important than `priority`: without
    /// end if some of it is not known.
    pub(super) fn below(self, priority: usize) -> u64 {
        let less = self.rates.iter().skip(priority + 1);
        less.fold(0, |all, rate| all.saturating_add(*rate))
    }

    /// Bytes a second of all of which that is known.
    pub(super) fn known(self) -> u64 {
        self.rates.iter().filter(|rate| **rate != UNKNOWN).sum()
    }

    /// Which of `bytes` that came belong to which priority. If the peer did
    /// not say how much it sends of each, all are of the least important: that
    /// is what there is most of.
    pub(super) fn share(self, bytes: u64) -> Each {
        let all = self.rates.iter().map(|rate| *rate as f64).sum::<f64>();
        if self.is_mixed() && all > 0.0 && !self.rates.contains(&UNKNOWN) {
            return self.rates.map(|r| (bytes as f64 * r as f64 / all) as u64);
        }
        let mut each = Each::default();
        each[self.last().unwrap_or(PRIORITIES - 1)] = bytes;
        each
    }

    /// The same without saying how much there is of each.
    pub(super) fn unmeasured(self) -> Flows {
        Flows::heard(u64::from(self.kinds))
    }

    /// Whether these are others than `told`, or, if `measured`, one of the
    /// rates another by a quarter or more.
    pub(super) fn is_news(self, told: Flows, measured: bool) -> bool {
        let far = |n: usize| coded(self.rates[n]).abs_diff(coded(told.rates[n])) > 2;
        self.kinds != told.kinds || measured && (0..PRIORITIES).any(far)
    }

    /// As a frame carries them: the kinds in the lowest byte, and in one more
    /// for each priority how much there is of it.
    pub(super) fn said(self) -> u64 {
        let mut said = [0; 8];
        said[0] = self.kinds;
        for n in 0..PRIORITIES {
            if self.kinds & 1 << n != 0 {
                said[1 + n] = coded(self.rates[n]);
            }
        }
        u64::from_le_bytes(said)
    }

    pub(super) fn heard(said: u64) -> Self {
        let said = said.to_le_bytes();
        let mut flows = Flows::of(said[0]);
        for n in 0..PRIORITIES {
            if flows.kinds & 1 << n != 0 {
                flows.rates[n] = decoded(said[1 + n]);
            }
        }
        flows
    }
}

/// What a session, or all of a node, sends and gets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Traffic {
    pub sends: Flows,
    pub gets: Flows,
    pub(super) calls: Calls,
}

/// What the calls of a node tell each other so that they go on together beside
/// somebody else's queue ([`super::insist`]). How much something is: of a
/// session what it was since it said so last, of all together bytes a second.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Calls {
    /// What came through of all that the node sends, and what of its calls.
    pub(super) through: u64,
    pub(super) own: u64,
    /// What these were given to send.
    pub(super) needs: u64,
    pub(super) insists: Option<Insists>,
    /// When one of them found last that it brings nothing.
    pub(super) in_vain_at: u64,
    /// What the node has sent since there is it, in bytes.
    pub(super) sent: u64,
    /// A queue stands on the way of this session. Of all others: on that of each
    /// that sends, as it does if what is narrow is the node's own line.
    pub(super) queued: bool,
}

/// The calls of a node go on with what they need whatever queue there is.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(super) struct Insists {
    /// Since when, and what came through before of all that it sends.
    pub(super) since: u64,
    pub(super) before: u64,
    /// Until when they are sure that somebody else has what they lack.
    pub(super) sure_until: u64,
}

/// Who said something last, and when. Two are enough to tell anybody whether
/// somebody else did.
#[derive(Debug, Clone, Copy, Default)]
struct Last([Option<(u64, u64)>; 2]);

impl Last {
    fn note(&mut self, who: u64, now: u64) {
        let known = self
            .0
            .iter()
            .position(|s| s.is_some_and(|(by, _)| by == who));
        // The older one goes; none is older than any.
        let older = usize::from(self.0[1].map(|(_, at)| at) < self.0[0].map(|(_, at)| at));
        self.0[known.unwrap_or(older)] = Some((who, now));
    }

    fn by_somebody_else(&self, who: u64, since: u64) -> bool {
        let mut all = self.0.iter().flatten();
        all.any(|(by, at)| *by != who && *at > since)
    }
}

/// What all sessions of a node have under way. The host keeps one, and tells
/// it the time by one clock for all of them. What the node sends besides, such
/// as a call's datagrams, can be entered like a session.
#[derive(Debug, Default)]
pub struct Company {
    sends: All,
    gets: All,
    calls: AllCalls,
}

/// Who sends or gets what, and how much all together.
#[derive(Debug, Default)]
struct All {
    /// One for each bit of [`Flows::kinds`].
    said: [Last; 2 * PRIORITIES],
    moved: Meter,
}

impl All {
    fn meet(&mut self, who: u64, own: Flows, now: u64) -> Flows {
        let mut others = Flows::default();
        for (bit, last) in self.said.iter_mut().enumerate() {
            if own.kinds & 1 << bit != 0 {
                last.note(who, now);
            }
            let holds = if bit < PRIORITIES {
                UNDER_WAY_US
            } else {
                SHORT_US
            };
            if last.by_somebody_else(who, now.saturating_sub(holds)) {
                others.kinds |= 1 << bit;
            }
        }
        self.moved.count(own.moved, now);
        let rates = self.moved.rates(now);
        others.rates = core::array::from_fn(|n| rates[n].saturating_sub(own.rates[n]));
        others
    }
}

/// How the calls of a node fare.
#[derive(Debug, Default)]
struct AllCalls {
    moved: Meter,
    /// And when one of them said so last.
    insists: Option<(Insists, u64)>,
    in_vain_at: u64,
    sent: u64,
    /// Who sent into a queue, and who found none.
    queued: Last,
    clear: Last,
}

impl Calls {
    /// The same with its times by a clock that shows `to` when the one they
    /// are by shows `from`. 0 stays: it is no time.
    fn by_clock(mut self, from: u64, to: u64) -> Calls {
        let by = |at: u64| match at {
            0 => 0,
            at => (at.saturating_add(to)).saturating_sub(from).max(1),
        };
        if let Some(insists) = &mut self.insists {
            insists.since = by(insists.since);
            insists.sure_until = by(insists.sure_until);
        }
        self.in_vain_at = by(self.in_vain_at);
        self
    }
}

impl AllCalls {
    fn meet(&mut self, who: u64, own: Calls, sent: Each, now: u64) -> Calls {
        self.moved.count([own.through, own.own, own.needs, 0], now);
        let [through, calls, needs, _] = self.moved.rates(now);
        let still = |(_, at): &(Insists, u64)| now <= at + INSISTS_US;
        self.insists = self.insists.filter(still);
        if let Some(own) = own.insists {
            let mut all = self.insists.map_or(own, |(all, _)| all);
            all.sure_until = all.sure_until.max(own.sure_until);
            self.insists = Some((all, now));
        }
        self.in_vain_at = self.in_vain_at.max(own.in_vain_at);
        self.sent = sent.iter().fold(self.sent, |all, n| all.saturating_add(*n));
        if sent != Each::default() {
            let found = match own.queued {
                true => &mut self.queued,
                false => &mut self.clear,
            };
            found.note(who, now);
        }
        let lately = |last: &Last| last.by_somebody_else(who, now.saturating_sub(SHORT_US));
        Calls {
            through,
            own: calls,
            needs,
            insists: self.insists.map(|(all, _)| all),
            in_vain_at: self.in_vain_at,
            sent: self.sent,
            queued: lately(&self.queued) && !lately(&self.clear),
        }
    }
}

impl Company {
    /// Session `who` has `own` under way at `now_us` ([`Session::traffic`]),
    /// when its own clock says `its_us`. Returns what the others have, for
    /// [`Session::set_company`].
    ///
    /// [`Session::traffic`]: super::Session::traffic
    /// [`Session::set_company`]: super::Session::set_company
    pub fn meet(&mut self, who: u64, own: Traffic, its_us: u64, now_us: u64) -> Traffic {
        // From 1 on, so that what is said at 0 counts as well.
        let now = now_us + 1;
        let calls = own.calls.by_clock(its_us, now);
        Traffic {
            sends: self.sends.meet(who, own.sends, now),
            gets: self.gets.meet(who, own.gets, now),
            calls: self
                .calls
                .meet(who, calls, own.sends.moved, now)
                .by_clock(now, its_us),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn flows(all: &[(usize, bool)]) -> Flows {
        let mut flows = Flows::default();
        for (priority, short) in all {
            flows.add(*priority, *short);
        }
        flows
    }

    #[test]
    fn flows_name_the_first_and_the_last() {
        let none = Flows::default();
        assert!(none.is_empty());
        assert_eq!(
            (none.first(), none.last(), none.first_short()),
            (None, None, None)
        );
        let all = flows(&[(1, false), (2, true)]);
        assert_eq!((all.first(), all.last()), (Some(1), Some(2)));
        assert_eq!(all.first_short(), Some(2));
        assert_eq!(all.with(flows(&[(1, true)])).first_short(), Some(1));
        assert!(all.is_mixed() && !flows(&[(1, true)]).is_mixed());
    }

    #[test]
    fn a_call_is_the_sound_and_the_pictures() {
        let mut all = flows(&[(0, false), (1, true), (3, true)]);
        all.rates = [1_000, 3_000, 0, 4_000];
        let call = all.of_call();
        assert_eq!((call.last(), call.first_short()), (Some(1), Some(1)));
        assert_eq!(call.rates, [1_000, 3_000, 0, 0]);
        // Half of what came through was a file's.
        assert_eq!((all.call_of(600), call.call_of(600)), (300, 600));
        let mut file = flows(&[(2, true)]);
        file.rates[2] = 4_000;
        assert_eq!((file.of_call(), file.call_of(600)), (Flows::default(), 0));
        assert_eq!(Flows::default().call_of(600), 0);
    }

    #[test]
    fn a_rate_goes_into_a_byte() {
        let mut before = 0;
        for shift in 0..36 {
            for rate in [1u64 << shift, 3 << shift, 5 << shift] {
                let heard = decoded(coded(rate));
                assert!(
                    heard <= rate && rate <= heard + heard / 8 + 125,
                    "{rate}: {heard}"
                );
            }
            assert!(coded(1 << shift) >= before);
            before = coded(1 << shift);
        }
        assert_eq!((coded(0), decoded(1)), (1, 0));
        assert_eq!((coded(UNKNOWN), decoded(0)), (0, UNKNOWN));
        // Whatever a peer may say.
        assert!((0..=255).all(|code| decoded(code) == UNKNOWN || decoded(code) < 1 << 39));
        assert_eq!(coded(UNKNOWN - 1), coded(1 << 39));
    }

    #[test]
    fn a_frame_carries_how_much_there_is_of_each() {
        let mut all = flows(&[(0, false), (2, true)]);
        all.rates = [4_000, 0, 1_000_000, 0];
        let heard = Flows::heard(all.said());
        assert_eq!(heard.kinds, all.kinds);
        assert!(!heard.is_news(all, true) && !all.is_news(heard, true));
        assert!(heard.rates[0] <= 4_000 && heard.rates[2] > 880_000);
        assert_eq!((heard.rates[1], heard.rates[3]), (0, 0));
        assert_eq!((heard.below(1), heard.below(2)), (heard.rates[2], 0));

        // The lowest byte is all that a peer before this reads and says.
        assert_eq!(all.said() as u8, 0b0100_0101);
        let old = Flows::heard(0b0100_0101);
        assert_eq!(old, all.unmeasured());
        assert_eq!((old.below(1), old.below(2)), (UNKNOWN, 0));
        assert_eq!(old.with(all).below(0), UNKNOWN);

        // More or less of one is news, but not at once.
        let mut more = all;
        more.rates[2] = 1_100_000;
        assert!(!more.is_news(all, true));
        more.rates[2] = 1_500_000;
        assert!(more.is_news(all, true) && !more.is_news(all, false));
        assert!(flows(&[(0, false)]).is_news(all, false));
    }

    #[test]
    fn what_comes_is_told_apart_by_what_the_peer_says() {
        let mut all = flows(&[(0, false), (2, false)]);
        all.rates = [1_000, 0, 3_000, 0];
        assert_eq!(all.share(400), [100, 0, 300, 0]);
        // One that says nothing of it, or sends of one kind only.
        assert_eq!(all.unmeasured().share(400), [0, 0, 400, 0]);
        assert_eq!(flows(&[(1, false)]).share(400), [0, 400, 0, 0]);
        assert_eq!(Flows::default().share(400), [0, 0, 0, 400]);
    }

    #[test]
    fn a_meter_forgets_within_half_a_second() {
        let mut meter = Meter::default();
        assert_eq!(meter.rates(0), [0; 4]);
        for n in 0..100 {
            meter.count([10, 0, 1_000, 0], n * 10_000);
            if n >= 40 {
                let rates = meter.rates(n * 10_000);
                assert!((900..=1_100).contains(&rates[0]), "{rates:?}");
                assert!((90_000..=110_000).contains(&rates[2]), "{rates:?}");
            }
        }
        assert!(meter.rates(1_100_000)[2] > 40_000);
        assert_eq!(meter.rates(1_400_000), [0; 4]);
        assert_eq!(meter.rates(90_000_000), [0; 4]);
    }

    #[test]
    fn a_session_hears_how_much_the_others_have() {
        let own = |rate: u64, moved: u64| {
            let mut sends = flows(&[(3, false)]);
            sends.rates[3] = rate;
            sends.moved[3] = moved;
            Traffic {
                sends,
                ..Traffic::default()
            }
        };
        let mut all = Company::default();
        for n in 0..100 {
            // Two that send 100 kB and 300 kB a second.
            let first = all.meet(1, own(100_000, 1_000), n * 10_000, n * 10_000);
            let second = all.meet(2, own(300_000, 3_000), n * 10_000, n * 10_000);
            if n >= 40 {
                assert!(
                    (270_000..=330_000).contains(&first.sends.rates[3]),
                    "{first:?}"
                );
                assert!(
                    (70_000..=130_000).contains(&second.sends.rates[3]),
                    "{second:?}"
                );
            }
        }
        // It has nothing to hear of when it is alone.
        let alone = all.meet(1, own(0, 0), 100 * UNDER_WAY_US, 100 * UNDER_WAY_US);
        assert_eq!((alone.sends, alone.gets), Default::default());
    }

    /// What is narrow is the node's own line if a queue stands on the way of all
    /// that it sends.
    #[test]
    fn a_session_hears_whether_all_others_wait() {
        let mut all = Company::default();
        let mut hears = |who: u64, bytes: u64, queued: bool, now_us: u64| {
            let mut own = Traffic::default();
            own.sends.moved[1] = bytes;
            own.calls.queued = queued;
            all.meet(who, own, now_us, now_us).calls.queued
        };
        // The first is alone. The second hears that the first waits, and finds no
        // queue itself: so it is elsewhere, until that is long ago.
        assert!(!hears(1, 1_000, true, 0));
        assert!(hears(2, 1_000, false, 10));
        assert!(!hears(1, 1_000, true, 20));
        assert!(hears(2, 1_000, true, SHORT_US));
        assert!(hears(1, 1_000, true, SHORT_US + 10));
        // One that sends nothing has nothing to say of its way.
        assert!(hears(3, 0, false, SHORT_US + 20));
        assert!(hears(1, 1_000, true, SHORT_US + 30));
        assert!(hears(3, 1_000, false, SHORT_US + 40));
        assert!(!hears(1, 1_000, true, SHORT_US + 50));
    }

    #[test]
    fn a_session_hears_of_the_others_and_not_of_itself() {
        let sends = |all: &[(usize, bool)]| Traffic {
            sends: flows(all),
            ..Traffic::default()
        };
        let (video, file) = (sends(&[(1, false)]), sends(&[(3, false)]));
        let none = Traffic::default();
        let mut all = Company::default();
        assert_eq!(all.meet(1, video, 0, 0), none);
        assert_eq!(all.meet(1, video, 10, 10), none);
        assert_eq!(all.meet(2, file, 20, 20), video);
        assert_eq!(all.meet(1, video, 30, 30), file);
        // However many there are, each hears of another.
        for n in 0..50 {
            let heard = all.meet(1 + n % 5, video, 100 + n, 100 + n);
            let both = sends(&[(1, false), (3, false)]);
            let expected = if n == 0 {
                file
            } else if n % 5 == 1 {
                video
            } else {
                both
            };
            assert_eq!(heard, expected, "{n}");
        }
        // One that has nothing under way counts for nothing, and what is over
        // is forgotten.
        assert_eq!(all.meet(9, none, 200, 200).sends.first(), Some(1));
        assert_eq!(
            all.meet(9, none, 149 + UNDER_WAY_US, 149 + UNDER_WAY_US),
            none
        );
        // What comes is another matter than what goes.
        let gets = Traffic {
            gets: flows(&[(2, true)]),
            ..Traffic::default()
        };
        let later = 20 * UNDER_WAY_US;
        assert_eq!(all.meet(1, gets, later, later), none);
        assert_eq!(all.meet(2, video, later, later), gets);
        assert_eq!(all.meet(1, gets, later, later), video);
        // Being short is soon over.
        let heard = all.meet(2, video, later + SHORT_US, later + SHORT_US);
        assert_eq!(heard.gets, flows(&[(2, false)]));
    }
}
