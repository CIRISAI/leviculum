//! Whether calls fill a line by themselves.
//!
//! A call that falls behind goes on with what it needs if somebody else seems
//! to have what it lacks ([`super::insist`]): a download would take whatever it
//! left. But where several calls meet on a line that is too narrow for all of
//! them, nobody is there who would give way. Each pushes the others aside in
//! turn, and with them the one that the viewer looks at.
//!
//! To each of them both look the same: a queue stands, and it gets less than it
//! needs. The difference is in what all calls get together: beside a download
//! that is less than the line carries, and alone they have all of it.
//!
//! How much it carries shows in the most that came through, but not for sure:
//! calls that get all they need never got more, however much is free. So it
//! counts only if trains of packets ([`super::trains`]) came in about as fast.
//! Over a radio that hands packets over in clumps they do not.
//!
//! Times are microseconds, rates bytes per second.

/// Calls that have this part of what the line carries fill it,
const FULL: f64 = 0.9;
/// and for so long after that: a gap that one leaves stays for a moment.
const FULL_US: u64 = 2_000_000;
/// What it carries is known if trains show this part of what came through,
const SHOWN: f64 = 0.9;
/// and if that has not become so many times more for so long.
const GROWS: f64 = 1.05;
const GROWN_US: u64 = 1_000_000;
/// What comes through is taken over about so long.
const CAME_US: f64 = 300_000.0;

/// What a line carried during one round of a session.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Load {
    /// Of calls, and of all that is known of.
    pub(super) calls: f64,
    pub(super) all: f64,
    /// What trains of packets show that it carries at the least.
    pub(super) shown: f64,
    /// One of the calls is short.
    pub(super) short: bool,
}

/// What a session knows of a line on which its calls meet others.
#[derive(Debug, Default, Clone)]
pub(super) struct Line {
    calls: f64,
    all: f64,
    /// The most of that, and of what trains showed, in the running while and in
    /// the one before.
    most: [f64; 2],
    shown: [f64; 2],
    /// What the line was known to carry when that became more, and when.
    grown_to: f64,
    grown_at: u64,
    full_until: u64,
    /// For how much longer than not calls were short while they filled it, in the
    /// running while.
    short_us: i64,
}

impl Line {
    pub(super) fn end_round(&mut self, load: Load, took_us: u64, now: u64) {
        let part = (took_us as f64 / CAME_US).min(1.0);
        self.calls += (load.calls - self.calls) * part;
        self.all += (load.all - self.all) * part;
        self.most[0] = self.most[0].max(self.all);
        self.shown[0] = self.shown[0].max(load.shown);
        let [most, shown] = [self.most, self.shown].map(|[now, before]| now.max(before));
        let carries = most.max(shown);
        if carries > GROWS * self.grown_to {
            (self.grown_to, self.grown_at) = (carries, now);
        }
        self.grown_to = self.grown_to.min(carries);
        let known = shown >= SHOWN * most && now >= self.grown_at + GROWN_US;
        let fill = self.calls >= FULL * carries;
        if known && fill {
            self.full_until = now + FULL_US;
        }
        self.short_us += match fill && load.short {
            true => took_us as i64,
            false => -(took_us as i64),
        };
    }

    /// Whether calls fill it, or did until a moment ago.
    pub(super) fn is_full(&self, now: u64) -> bool {
        now < self.full_until
    }

    /// A while is over, and the one before it no longer counts. But what trains
    /// showed then holds if calls still filled as much most of the time and were
    /// short: the trains of one that makes room are short and mixed with the packets
    /// of the others, and show less.
    pub(super) fn forgets(&mut self) {
        let ([most, _], [shown, before]) = (self.most, self.shown);
        let holds = core::mem::take(&mut self.short_us) > 0;
        self.most = [0.0, most];
        self.shown = [0.0, if holds { shown.max(before) } else { shown }];
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const SEC: u64 = 1_000_000;
    const ROUND_US: u64 = 30_000;
    /// What the line carries, bytes a second.
    const CARRIES: f64 = 1e6;

    /// For `secs` this is on the line. Says for how much of it calls filled it, in
    /// milliseconds.
    fn full_ms(line: &mut Line, now: &mut u64, load: Load, secs: u64) -> u64 {
        let rounds = (0..secs * SEC / ROUND_US).filter(|_| {
            *now += ROUND_US;
            line.end_round(load, ROUND_US, *now);
            line.is_full(*now)
        });
        rounds.count() as u64 * ROUND_US / 1_000
    }

    fn calls(part: f64, shown: f64) -> Load {
        Load {
            calls: part * CARRIES,
            all: part * CARRIES,
            shown: shown * CARRIES,
            short: true,
        }
    }

    /// It takes a second until what the line carries is known, and two until a gap
    /// is taken for one.
    #[test]
    fn calls_fill_a_line_that_carries_no_more() {
        let (mut line, mut now) = Default::default();
        let full = full_ms(&mut line, &mut now, calls(1.0, 1.0), 4);
        assert!((2_000..=3_000).contains(&full), "{full}");
        // Nine tenths will do.
        assert!(full_ms(&mut line, &mut now, calls(0.92, 1.0), 4) >= 3_960);
        let full = full_ms(&mut line, &mut now, calls(0.5, 1.0), 4);
        assert!((1_900..=2_200).contains(&full), "{full}");
    }

    /// Somebody else has a part of it, of whose bytes nobody knows: trains show what
    /// the line carries. Or it is a file that they know of: what came through does.
    #[test]
    fn beside_something_else_they_do_not() {
        let file = Load {
            all: CARRIES,
            ..calls(0.8, 1.0)
        };
        let unseen = Load {
            all: CARRIES,
            ..calls(0.8, 0.8)
        };
        for load in [calls(0.8, 1.0), file, unseen] {
            let (mut line, mut now) = Default::default();
            assert_eq!(full_ms(&mut line, &mut now, load, 20), 0, "{load:?}");
        }
    }

    /// Calls that get all they need get no more. Where trains show less than that,
    /// nobody knows how much more there would be.
    #[test]
    fn nobody_knows_what_a_line_carries_that_trains_do_not_show() {
        for (shown, full) in [(0.0, false), (0.85, false), (0.95, true)] {
            let (mut line, mut now) = Default::default();
            let found = full_ms(&mut line, &mut now, calls(1.0, shown), 20) > 0;
            assert_eq!(found, full, "{shown} of it");
        }
    }

    /// With a file they had all of it. Without that they have less than nine tenths,
    /// though that is as much of what trains showed. It counts for two whiles.
    #[test]
    fn the_most_that_came_through_counts_whosever_it_was() {
        let (mut line, mut now) = Default::default();
        let file = Load {
            all: CARRIES,
            ..calls(0.5, 0.92)
        };
        full_ms(&mut line, &mut now, file, 2);
        for forgotten in [false, false, true] {
            let full = full_ms(&mut line, &mut now, calls(0.88, 0.92), 4);
            assert_eq!(full > 0, forgotten);
            line.forgets();
        }
    }

    /// While more and more comes through, how much it will be is not known. That it
    /// is a little more each second does not matter.
    #[test]
    fn a_line_that_carries_more_and_more_is_not_full() {
        let (mut line, mut now) = Default::default();
        let grows = |line: &mut Line, now: &mut u64, from: f64, times: f64| {
            let parts = (0..12).map(|n| from * times.powi(n));
            let full = parts.map(|part| full_ms(line, now, calls(part, part), 1));
            full.sum::<u64>()
        };
        assert_eq!(grows(&mut line, &mut now, 0.2, 1.1), 0);
        assert!(grows(&mut line, &mut now, 0.6, 1.01) > 9_000);
        // It is narrow again, and after a second of that carries more and more.
        full_ms(&mut line, &mut now, calls(0.2, 0.2), 3);
        line.forgets();
        line.forgets();
        assert!(grows(&mut line, &mut now, 0.2, 1.1) < 3_500);
    }

    /// What trains showed once is known for as long as calls fill the line and are
    /// short most of the time, also if they show less from then on.
    #[test]
    fn what_trains_showed_holds_while_calls_are_short_there() {
        // For how many of ten seconds they are short.
        for (short_secs, holds) in [
            ([10; 4], true),
            ([6; 4], true),
            ([4; 4], false),
            ([0; 4], false),
            ([10, 10, 4, 4], false),
        ] {
            let (mut line, mut now) = Default::default();
            full_ms(&mut line, &mut now, calls(0.95, 1.0), 4);
            let short = calls(0.95, 0.5);
            let enough = Load {
                short: false,
                ..short
            };
            let whiles = short_secs.map(|secs| {
                line.forgets();
                full_ms(&mut line, &mut now, enough, 10 - secs)
                    + full_ms(&mut line, &mut now, short, secs)
            });
            assert_eq!(whiles[3] > 9_900, holds, "{short_secs:?}: {whiles:?}");
        }
    }

    /// The line has become half as wide. That shows when twice as much came
    /// through too long ago to count.
    #[test]
    fn what_a_line_carried_is_forgotten() {
        let (mut line, mut now) = Default::default();
        full_ms(&mut line, &mut now, calls(1.0, 1.0), 2);
        full_ms(&mut line, &mut now, calls(0.5, 0.5), 3);
        for forgotten in [false, false, true] {
            let full = full_ms(&mut line, &mut now, calls(0.5, 0.5), 4);
            assert_eq!(full > 0, forgotten);
            line.forgets();
        }
    }
}
