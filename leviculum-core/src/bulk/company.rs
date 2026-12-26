//! What a node's sessions have to know of each other.
//!
//! Two links of one node nearly always share the narrowest place on their way:
//! what leaves shares the node's uplink, what comes its downlink. No session
//! sees that by itself, so each says which priorities it has under way and
//! hears about the others. It then makes room for what is more important
//! ([`super::control`]), and tells its peer, whose streams share the downlink
//! here with others that the peer knows nothing of.

use super::session::PRIORITIES;

/// How long after the last bytes of its streams a priority counts as under
/// way: longer than between two pictures of a screen where little happens.
pub(super) const UNDER_WAY_US: u64 = 5_000_000;
/// How long one counts as short after it said so last.
const SHORT_US: u64 = 250_000;

/// The priorities of which streams are under way, and those of them that are
/// short: that wait for their path, and have for longer than a round trip.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Flows(u8);

impl Flows {
    const ALL: u8 = (1 << PRIORITIES) - 1;

    /// One of `priority` (0 to 3) is under way, and maybe short.
    pub fn add(&mut self, priority: usize, short: bool) {
        let bits = 1 | u8::from(short) << PRIORITIES;
        self.0 |= bits << priority.min(PRIORITIES - 1);
    }

    pub(super) fn with(self, other: Flows) -> Flows {
        Flows(self.0 | other.0)
    }

    pub(super) fn is_empty(self) -> bool {
        self.0 & Self::ALL == 0
    }

    /// The most important priority under way, and the least.
    pub(super) fn first(self) -> Option<usize> {
        let first = (self.0 & Self::ALL).trailing_zeros() as usize;
        (first < PRIORITIES).then_some(first)
    }

    /// The most important of those that take a share of the path: all but the
    /// first, which is for what is small.
    pub(super) fn first_large(self) -> Option<usize> {
        Flows(self.0 & !1).first()
    }

    pub(super) fn last(self) -> Option<usize> {
        (self.0 & Self::ALL)
            .checked_ilog2()
            .map(|last| last as usize)
    }

    /// The most important priority that is short.
    pub(super) fn first_short(self) -> Option<usize> {
        Flows(self.0 >> PRIORITIES).first()
    }

    /// As a frame carries them.
    pub(super) fn said(self) -> u64 {
        u64::from(self.0)
    }

    pub(super) fn heard(said: u64) -> Self {
        Flows(said as u8)
    }
}

/// What a session, or all of a node, sends and gets.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct Traffic {
    pub sends: Flows,
    pub gets: Flows,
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
    /// One for each bit of [`Flows`].
    sends: [Last; 2 * PRIORITIES],
    gets: [Last; 2 * PRIORITIES],
}

impl Company {
    /// Session `who` has `own` under way at `now_us` ([`Session::traffic`]).
    /// Returns what the others have, for [`Session::set_company`].
    ///
    /// [`Session::traffic`]: super::Session::traffic
    /// [`Session::set_company`]: super::Session::set_company
    pub fn meet(&mut self, who: u64, own: Traffic, now_us: u64) -> Traffic {
        // From 1 on, so that what is said at 0 counts as well.
        let now = now_us + 1;
        let meet = |all: &mut [Last; 2 * PRIORITIES], own: Flows| {
            let mut others = Flows::default();
            for (bit, last) in all.iter_mut().enumerate() {
                if own.0 & 1 << bit != 0 {
                    last.note(who, now);
                }
                let holds = if bit < PRIORITIES {
                    UNDER_WAY_US
                } else {
                    SHORT_US
                };
                if last.by_somebody_else(who, now.saturating_sub(holds)) {
                    others.0 |= 1 << bit;
                }
            }
            others
        };
        Traffic {
            sends: meet(&mut self.sends, own.sends),
            gets: meet(&mut self.gets, own.gets),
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
        assert_eq!(Flows::heard(all.said()), all);
    }

    #[test]
    fn a_session_hears_of_the_others_and_not_of_itself() {
        let sends = |all: &[(usize, bool)]| Traffic {
            sends: flows(all),
            gets: Flows::default(),
        };
        let (video, file) = (sends(&[(1, false)]), sends(&[(3, false)]));
        let none = Traffic::default();
        let mut all = Company::default();
        assert_eq!(all.meet(1, video, 0), none);
        assert_eq!(all.meet(1, video, 10), none);
        assert_eq!(all.meet(2, file, 20), video);
        assert_eq!(all.meet(1, video, 30), file);
        // However many there are, each hears of another.
        for n in 0..50 {
            let heard = all.meet(1 + n % 5, video, 100 + n);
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
        assert_eq!(all.meet(9, none, 200).sends.first(), Some(1));
        assert_eq!(all.meet(9, none, 149 + UNDER_WAY_US), none);
        // What comes is another matter than what goes.
        let gets = Traffic {
            sends: Flows::default(),
            gets: flows(&[(2, true)]),
        };
        let later = 20 * UNDER_WAY_US;
        assert_eq!(all.meet(1, gets, later), none);
        assert_eq!(all.meet(2, video, later), gets);
        assert_eq!(all.meet(1, gets, later), video);
        // Being short is soon over.
        let heard = all.meet(2, video, later + SHORT_US);
        assert_eq!(heard.gets, flows(&[(2, false)]));
    }
}
