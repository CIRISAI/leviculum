//! A link whose uplink queues lives, however deep the queue, and a dead one
//! is noticed all the same (+ciris, leviculum#113).
//!
//! The shape of the issue: P publishes a call to A over an uplink that takes
//! in 2.3 times what it drains. For half a minute what enters it waits 1.3 s
//! longer every second, up to 39 s; then P sends no more and it drains. Both
//! ends of the leg meet that queue: P's messages wait in it and are proved at
//! once, A's arrive at once and their proofs wait in it. The same call over
//! two whole nodes: `node/mvr_deep_queue.rs`.

use super::sim::{Fate, Sim};

/// The path without the queue.
const RTT: u64 = 10;
/// A short path's stale bound.
const BOUND: u64 = 10_000;
/// The longest a held message waits for its next try: the fifth try's share
/// of the bound.
const HELD: u64 = 3_838;
const RAMP: u64 = 30_000;
/// All the waits of a message that is sent on this path and never answered.
const LADDER: u64 = 1_320;
/// Long after everything has arrived, or the link was given up.
const OVER: u64 = 20 * RAMP;

/// How long something waits that enters the uplink `into` ms after its queue
/// began to grow.
fn wait(into: u64) -> u64 {
    let deepest = into.min(RAMP) * 13 / 10;
    deepest.saturating_sub(into.saturating_sub(RAMP))
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum End {
    P,
    A,
}

/// What stops working.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Gone {
    /// The other end. What P had put in its uplink still reaches A.
    Peer,
    /// P's uplink, with all that is in it. P still hears A.
    Uplink,
}

/// One end's side of the call.
#[derive(Debug, Clone, Copy)]
struct Call {
    end: End,
    /// While the queue grows it sends one message this often, unless its
    /// window is full, the first one `first` ms after that began.
    every: u64,
    first: u64,
    /// It hears the other end apart from the proofs: P hears A's own leg, a
    /// control message a second. A hears P's media, late like everything
    /// from P, but it keeps coming.
    heard: bool,
    gone: Option<(Gone, u64)>,
}

impl Call {
    fn begin(self) -> Run {
        let mut sim = Sim::new(RTT, BOUND);
        for _ in 0..3 {
            sim.measure(RTT);
        }
        let start = sim.now;
        if self.heard {
            sim.peer_every_ms = Some(if self.end == End::P { 1_000 } else { 250 });
            sim.peer_until = match (self.end, self.gone) {
                (_, None) | (End::P, Some((Gone::Uplink, _))) => u64::MAX,
                (End::A, Some((Gone::Peer, at))) => start + at + wait(at),
                (_, Some((_, at))) => start + at,
            };
        }
        Run {
            call: self,
            sim,
            start,
            next: self.first,
        }
    }

    /// What becomes of a message sent `into` ms after the queue began to grow.
    fn meets(self, into: u64) -> Fate {
        let there = into + RTT / 2;
        let (there, back) = match self.end {
            End::P => (there + wait(into), into + RTT + wait(into)),
            End::A => (there, into + RTT + wait(there)),
        };
        let proved = match (self.end, self.gone) {
            (_, None) => true,
            (End::A, Some((Gone::Uplink, at))) => back < at,
            (_, Some((_, at))) => there < at,
        };
        if proved {
            Fate::Proved(back - into)
        } else {
            Fate::Lost
        }
    }
}

struct Run {
    call: Call,
    sim: Sim,
    /// The sim's time when the queue began to grow; the times below count
    /// from there.
    start: u64,
    next: u64,
}

impl Run {
    fn on_to(&mut self, until: u64, meets: impl Fn(u64) -> Fate) {
        let start = self.start;
        let mut network = |at: u64| meets(at - start);
        while self.next < until.min(RAMP) {
            self.sim.run_until(start + self.next, &mut network);
            let channel = &self.sim.channel;
            if self.sim.torn_at.is_none() && channel.outstanding() < channel.window() {
                self.sim.send(&mut network);
            }
            self.next += self.call.every;
        }
        self.sim.run_until(start + until, &mut network);
    }

    fn torn_at(&self) -> Option<u64> {
        self.sim.torn_at.map(|at| at - self.start)
    }

    /// When what is out ends the link at the latest: one held wait after its
    /// stale bound; or, on a path that takes longer, after twice that path's
    /// round trip, but then a stale bound after the last sign of life.
    fn ends_by(&self) -> u64 {
        let channel = &self.sim.channel;
        let oldest = channel.tx_ring[0].first_sent_ms;
        let rtt = match channel.on_this_path(oldest) {
            true => channel.rack.map_or(RTT, |(_, rtt, _)| rtt),
            false => channel.old_path_rtt_ms,
        };
        let last_heard = self.sim.evidence.unwrap_or_default();
        let overdue = (oldest + 2 * rtt).min(last_heard + BOUND);
        overdue.max(oldest + BOUND) + HELD - self.start
    }

    fn assert_lived(&self, what: &str) {
        let (sim, call) = (&self.sim, self.call);
        assert_eq!(self.torn_at(), None, "torn down: {what} {call:?}");
        assert!(sim.all_proved(), "undelivered: {what} {call:?}");
        for seq in 0..sim.channel.next_tx_sequence() {
            assert_eq!(
                sim.delivered.get(&seq),
                Some(&1),
                "seq {seq}: {what} {call:?}"
            );
        }
    }
}

/// Every phase of every message interval, at both ends. With nothing but its
/// own proofs to go by an end must send every 750 ms: one that sent less and
/// has heard nothing since its last message, while the queue sets in, cannot
/// tell it from a dead link (`poll_with_inbound`, known limits).
#[test]
fn a_queueing_uplink_does_not_end_a_live_link() {
    for end in [End::P, End::A] {
        for (heard, intervals) in [(false, [100, 500, 750]), (true, [500, 1_000, 5_000])] {
            for every in intervals {
                for first in (0..every).step_by(25.max(every as usize / 10)) {
                    let call = Call {
                        end,
                        every,
                        first,
                        heard,
                        gone: None,
                    };
                    let mut run = call.begin();
                    run.on_to(OVER, |into| call.meets(into));
                    run.assert_lived("");
                }
            }
        }
    }
}

/// The call to its end, when `gone` stops working `at` ms into the queue.
fn dying(end: End, gone: Gone, every: u64, heard: bool, at: u64) -> Run {
    let call = Call {
        end,
        every,
        first: 0,
        heard,
        gone: Some((gone, at)),
    };
    let mut run = call.begin();
    run.on_to(OVER, |into| call.meets(into));
    run
}

/// The control: how long a dead link is kept, to the millisecond, while the
/// queue is not deeper than half the stale bound. Allowing for a deeper one
/// changed none of these times. Tries that have to be sent did: once the
/// queue takes seconds they end a second later than `before`.
#[test]
fn a_link_that_dies_is_given_up_about_when_it_always_was() {
    for (end, gone, before, times) in [
        (
            End::P,
            Gone::Peer,
            [1_320, 1_320, 1_323, 2_088],
            [1_320, 1_320, 1_323, 3_080],
        ),
        (
            End::P,
            Gone::Uplink,
            [10_934, 10_934, 9_934, 9_069],
            [10_938, 10_938, 9_938, 9_165],
        ),
        (
            End::A,
            Gone::Peer,
            [1_320, 3_325, 5_093, 9_112],
            [1_320, 3_327, 5_975, 9_690],
        ),
        (
            End::A,
            Gone::Uplink,
            [1_320, 1_320, 1_323, 2_088],
            [1_320, 1_320, 1_323, 3_094],
        ),
    ] {
        for (i, at) in [0, 1_000, 2_000, 4_000].into_iter().enumerate() {
            let run = dying(end, gone, 1_000, true, at);
            assert_eq!(
                run.torn_at(),
                Some(at + times[i]),
                "{end:?} {gone:?} at {at}"
            );
            assert!(times[i] <= before[i] + LADDER, "{end:?} {gone:?} at {at}");
        }
    }
}

/// Behind a deeper one it is given up one stale bound after the last thing
/// heard from the other end, or, where that is heard all the time on another
/// way, once the oldest message is overdue; one held wait later at most.
#[test]
fn a_link_that_dies_behind_a_deep_queue_is_given_up() {
    let mut given_up = 0;
    for (end, gone) in [
        (End::P, Gone::Peer),
        (End::P, Gone::Uplink),
        (End::A, Gone::Peer),
        (End::A, Gone::Uplink),
    ] {
        for (every, heard) in [(500, false), (1_000, true)] {
            for at in (0..75_000).step_by(3_000) {
                let run = dying(end, gone, every, heard, at);
                let what = (end, gone, every, heard, at);
                let Some(torn) = run.torn_at() else {
                    assert!(run.sim.all_proved(), "kept for good: {what:?}");
                    continue;
                };
                given_up += 1;
                assert!(torn <= run.ends_by(), "{what:?}");
            }
        }
    }
    assert!(given_up > 150, "{given_up} of the links");
}

/// The link gets a path around the queue: at any moment, with something new
/// to send or not, and whether the queue still delivers what it holds or
/// not. By then what is in it may be older than the stale bound. Where the
/// peer is heard on another way too, the new path may lose all it gets for
/// longer than a held wait: one lost packet there does not end the link.
#[test]
fn a_path_around_a_deep_queue_keeps_the_link() {
    for (every, heard, loses) in [(500, false, 0), (1_000, true, 0), (1_000, true, HELD + 162)] {
        for at in (100..70_000).step_by(2_300) {
            for (drains, sends) in [(true, true), (true, false), (false, true), (false, false)] {
                let call = Call {
                    end: End::P,
                    every,
                    first: 0,
                    heard,
                    gone: None,
                };
                let mut run = call.begin();
                run.on_to(at, |into| call.meets(into));
                if !drains {
                    run.sim.lose_what_is_on_its_way();
                }
                if !sends {
                    run.next = OVER;
                }
                run.sim.move_path();
                run.on_to(OVER, |into| match into < at + loses {
                    true => Fate::Lost,
                    false => Fate::Proved(RTT),
                });
                run.assert_lived(&alloc::format!(
                    "moved at {at}, {drains}, {sends}, lost for {loses}"
                ));
            }
        }
    }
}

/// That path dies and the link is back behind the queue, which still
/// delivers what it holds. How long that takes was measured two moves ago.
#[test]
fn a_link_that_comes_back_to_a_deep_queue_lives() {
    for (every, heard) in [(500, false), (1_000, true), (5_000, true)] {
        for at in (100..60_000).step_by(2_300) {
            for (stay, lives) in [(1_000, 0), (4_000, 500), (8_000, 2_000), (12_000, 0)] {
                let call = Call {
                    end: End::P,
                    every,
                    first: 0,
                    heard,
                    gone: None,
                };
                let mut run = call.begin();
                run.on_to(at, |into| call.meets(into));
                run.next = OVER;
                run.sim.move_path();
                run.on_to(at + stay, |into| match into < at + lives {
                    true => Fate::Proved(RTT),
                    false => Fate::Lost,
                });
                run.sim.move_path();
                run.on_to(OVER, |into| call.meets(into));
                run.assert_lived(&alloc::format!(
                    "moved at {at}, for {stay}, worked for {lives}"
                ));
            }
        }
    }
}

/// The control: the path around the queue dies too, at once or later, and
/// what the queue still holds is lost. The link is given up, also where the
/// peer is heard on another way all the time. What was out when it moved had
/// new tries there (leviculum#122), one stale bound of them at most.
#[test]
fn a_path_around_a_deep_queue_that_dies_too_is_given_up() {
    let mut given_up = 0;
    for heard in [false, true] {
        for at in (100..60_000).step_by(2_300) {
            for lives in [0, 500, 4_000, 15_000] {
                let call = Call {
                    end: End::P,
                    every: 500,
                    first: 0,
                    heard,
                    gone: None,
                };
                let mut run = call.begin();
                run.on_to(at, |into| call.meets(into));
                run.sim.move_path();
                run.on_to(at + lives, |_| Fate::Proved(RTT));
                run.sim.lose_what_is_on_its_way();
                run.on_to(OVER, |_| Fate::Lost);
                let what = (heard, at, lives);
                let Some(torn) = run.torn_at() else {
                    assert!(run.sim.all_proved(), "kept for good: {what:?}");
                    continue;
                };
                given_up += 1;
                assert!(torn <= run.ends_by() + BOUND, "{what:?}: {torn}");
            }
        }
    }
    assert!(given_up > 100, "{given_up} of the links");
}
