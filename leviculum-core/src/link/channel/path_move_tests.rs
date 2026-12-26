//! What a channel does with the messages still out when its link moves to
//! another path (+ciris, leviculum#119): from the relay it was made over to a
//! punched direct path, back when that path dies, and to and fro.
//!
//! Most tests here run every combination of losses, delays and move times
//! their scenario allows ([`explore`]) and hold each run against [`check`].

use super::sim::{explore, Choices, Event, Fate, Sim};
use super::*;

/// The link was made over the relay.
const HANDSHAKE: u64 = 150;
/// A short path's stale bound.
const BOUND: u64 = 10_000;
const DIRECT: u64 = 5;

/// What must hold however the move went, given that the new path works and
/// loses one transmission at most. `shown`: the longest RTT the path the link
/// left had shown, or what it is allowed when it had shown none.
fn check(sim: &Sim, out: &[u16], shown: u64) {
    let story = || sim.story();
    assert_eq!(sim.torn_at, None, "a live link was torn down\n{}", story());
    assert!(sim.all_proved(), "undelivered\n{}", story());
    for seq in 0..sim.channel.next_tx_sequence() {
        assert_eq!(sim.delivered.get(&seq), Some(&1), "seq {seq}\n{}", story());
        let (sent, proved) = sim.span(seq);
        assert!(proved.is_some_and(|p| p < sent + BOUND), "{}", story());
    }
    for seq in out {
        let (sent, _) = sim.span(*seq);
        let original = sim.log.iter().find_map(|e| match e {
            Event::Proof {
                at,
                seq: s,
                attempt: 1,
            } if s == seq => Some(*at),
            _ => None,
        });
        if let Some(arrived) = original.filter(|at| at - sent <= shown) {
            assert!(
                sim.judged_lost(*seq).iter().all(|at| *at >= arrived),
                "seq {seq} was resent while it was on its way\n{}",
                story()
            );
        }
    }
}

/// A path with the round trip `rtt` that loses one transmission at most,
/// whichever this run chooses.
fn lossy<'a>(c: &'a mut Choices, rtt: u64) -> impl FnMut(u64) -> Fate + 'a {
    let mut lost = false;
    move |_| {
        let options = [Fate::Proved(rtt), Fate::Lost];
        let fate = if lost { options[0] } else { c.of(&options) };
        lost |= fate == Fate::Lost;
        fate
    }
}

/// Three messages go out 20 ms apart, each meeting one of `fates`; `wait`
/// later the link moves to a path of round trip `rtt`, where two more go out.
/// Returns the three.
fn move_with_three_out(
    c: &mut Choices,
    sim: &mut Sim,
    fates: &[Fate],
    wait: u64,
    rtt: u64,
) -> Vec<u16> {
    let mut nothing_arrives = |_| Fate::Lost;
    let mut out = Vec::new();
    for _ in 0..3 {
        let fate = c.of(fates);
        out.push(sim.send(&mut |_| fate));
        sim.run_until(sim.now + 20, &mut nothing_arrives);
    }
    sim.run_until(sim.now + wait, &mut nothing_arrives);
    sim.move_path();
    let mut network = lossy(c, rtt);
    for then in [3 * rtt, 3 * BOUND] {
        if sim.torn_at.is_none() {
            sim.send(&mut network);
            sim.run_until(sim.now + then, &mut network);
        }
    }
    out
}

/// Item 2: the relay's RTT varies, or a queue on it comes and goes. What is
/// on its way there when the link gains a direct path is not resent within
/// the longest RTT the relay showed, whatever its last proof said; what is
/// lost there is recovered.
#[test]
fn an_upgrade_does_not_resend_what_the_relay_still_delivers() {
    let mut runs = 0;
    for samples in [
        &[150][..],
        &[250, 250, 250, 100],
        &[250, 50],
        &[1_000, 150, 150],
        &[3_000, 3_000],
    ] {
        let longest = samples.iter().copied().fold(0, u64::max);
        let latest = samples[samples.len() - 1];
        runs += explore(|c| {
            let mut sim = Sim::new(HANDSHAKE, BOUND);
            for rtt in samples {
                sim.measure(*rtt);
            }
            let fates = [Fate::Proved(longest), Fate::Proved(latest), Fate::Lost];
            let wait = c.of(&[0, 100]);
            let out = move_with_three_out(c, &mut sim, &fates, wait, DIRECT);
            check(&sim, &out, longest);
        });
    }
    assert!(runs > 1_000, "{runs} runs");
}

/// The other way (review 10 D8): the direct path dies, before or after it
/// proved anything and in the middle of a window or not, and the link falls
/// back to a relay that works.
#[test]
fn a_fallback_recovers_what_the_dead_path_lost() {
    let mut runs = 0;
    for relay in [150, 300, 1_000] {
        for measured in [true, false] {
            runs += explore(|c| {
                let mut sim = Sim::new(HANDSHAKE, BOUND);
                sim.measure(HANDSHAKE);
                sim.move_path();
                for _ in 0..if measured { 3 } else { 0 } {
                    sim.measure(DIRECT);
                }
                let fates = [Fate::Lost, Fate::Proved(DIRECT)];
                let wait = c.of(&[0, 100, 1_000]);
                let out = move_with_three_out(c, &mut sim, &fates, wait, relay);
                check(&sim, &out, DIRECT);
            });
        }
    }
    assert!(runs > 500, "{runs} runs");
}

/// Item 3: direct, relay, direct, and the stay on the relay is too short for
/// a proof. The relay now takes longer than the handshake did; what it was
/// given is not resent before a first try's wait is over.
#[test]
fn a_stay_too_short_to_measure_does_not_judge_what_it_sent() {
    let first_try = calculate_timeout(1, HANDSHAKE, 0, 1);
    assert_eq!(first_try, 375);
    let mut runs = 0;
    for relay in [150, 200, 300, 370] {
        runs += explore(|c| {
            let mut sim = Sim::new(HANDSHAKE, BOUND);
            sim.measure(HANDSHAKE);
            sim.move_path();
            sim.measure(DIRECT);
            sim.move_path();
            let fates = [Fate::Proved(relay), Fate::Lost];
            let wait = c.of(&[0, 80]);
            let out = move_with_three_out(c, &mut sim, &fates, wait, DIRECT);
            check(&sim, &out, first_try);
        });
    }
    assert!(runs > 200, "{runs} runs");
}

/// A move while messages from before the previous one are still out: the
/// relay's queue holds them for 2 s, and the direct path in between showed
/// 5 ms.
#[test]
fn messages_from_two_paths_ago_are_judged_by_the_slower_one() {
    let mut sim = Sim::new(HANDSHAKE, BOUND);
    sim.measure(2_000);
    let mut relay = |_| Fate::Proved(2_000);
    let out: Vec<u16> = (0..3).map(|_| sim.send(&mut relay)).collect();
    let mut direct = |_| Fate::Proved(DIRECT);
    for _ in 0..2 {
        sim.move_path();
        sim.send(&mut direct);
        sim.run_until(sim.now + 100, &mut direct);
    }
    sim.run_until(sim.now + BOUND, &mut direct);
    check(&sim, &out, 2_000);
}

/// The relay's queue grows by 0.3 s a second when the link moves, so every
/// message still on it takes longer than any before. The relay keeps
/// delivering them, and each of its proofs says how late the next may be.
#[test]
fn proofs_from_the_path_it_left_speak_for_what_is_behind_them() {
    let mut sim = Sim::new(HANDSHAKE, BOUND);
    let start = sim.now;
    let mut relay = |at: u64| Fate::Proved(HANDSHAKE + (at - start) * 3 / 10);
    let mut out = Vec::new();
    while sim.now < start + 2_000 {
        out.push(sim.send(&mut relay));
        sim.run_until(sim.now + 50, &mut relay);
    }
    assert!(sim.channel.outstanding() > 10);
    sim.move_path();
    let mut direct = |_| Fate::Proved(DIRECT);
    sim.send(&mut direct);
    sim.run_until(sim.now + BOUND, &mut direct);
    check(&sim, &out, u64::MAX);
}

/// A queue the relay had more than a stale bound ago is forgotten: what is
/// lost there now is judged by the RTT it has now.
#[test]
fn a_queue_that_drained_long_ago_does_not_delay_a_recovery() {
    let mut sim = Sim::new(HANDSHAKE, BOUND);
    sim.measure(4_000);
    sim.now += BOUND;
    sim.measure(HANDSHAKE);
    sim.channel.set_srtt_for_test(HANDSHAKE as f64);
    let sent = sim.now;
    let lost: Vec<u16> = (0..3).map(|_| sim.send(&mut |_| Fate::Lost)).collect();
    sim.move_path();
    let mut direct = |_| Fate::Proved(DIRECT);
    sim.send(&mut direct);
    sim.run_until(sim.now + BOUND, &mut direct);
    check(&sim, &[], 0);
    for seq in lost {
        let (_, proved) = sim.span(seq);
        assert!(proved.is_some_and(|p| p < sent + 300), "{}", sim.story());
    }
}

/// The relay queues for almost as long as the hold lasts (its messages are
/// resent while they wait, so only RACK sees the delay) when the direct path
/// comes up, and what was sent last is lost there. The direct path works, so
/// the link lives, even if it loses a resend.
#[test]
fn an_upgrade_from_a_long_queue_does_not_end_the_link() {
    let mut runs = 0;
    for queue in [3_000, 6_000, 9_500] {
        runs += explore(|c| {
            let mut sim = Sim::new(10, BOUND);
            sim.peer_every_ms = Some(100);
            let mut relay = |_| Fate::Proved(queue);
            for _ in 0..queue / 500 + 2 {
                sim.send(&mut relay);
                sim.run_until(sim.now + 500, &mut relay);
            }
            sim.peer_every_ms = None;
            let wait = c.of(&[0, 1_000]);
            let out = move_with_three_out(c, &mut sim, &[Fate::Lost], wait, DIRECT);
            check(&sim, &out, BOUND / 2);
        });
    }
    assert!(runs > 60, "{runs} runs");
}

/// A path dies with a window out, and the link moves, at whatever moment
/// before its messages would have ended it, to a path that works: it lives,
/// whether or not anything new is sent there. (The node that falls back to
/// the relay always sends something: the COMPLETE of
/// `release_direct_attachment`.) Before: a relay that died under a message
/// and a direct path 3.1 to 5.0 s later, nothing new to send, and the link
/// was torn down without having tried that message there once.
#[test]
fn a_link_that_moves_in_time_outlives_the_path_that_died() {
    let run = |from: u64, to: Fate, moved: Option<u64>, new: bool| {
        let mut sim = Sim::new(HANDSHAKE, BOUND);
        sim.measure(HANDSHAKE);
        if from == DIRECT {
            sim.move_path();
            sim.measure(DIRECT);
        }
        let died = sim.now;
        let mut dead = |_| Fate::Lost;
        for _ in 0..3 {
            sim.send(&mut dead);
        }
        if let Some(after) = moved {
            sim.run_until(died + after, &mut dead);
            sim.move_path();
            if new {
                sim.send(&mut |_| to);
            }
        }
        sim.run_until(died + 10 * BOUND, &mut |_| to);
        (sim, died)
    };
    for (from, to, new) in [
        (HANDSHAKE, DIRECT, false),
        (HANDSHAKE, DIRECT, true),
        (DIRECT, HANDSHAKE, true),
        (DIRECT, 1_000, true),
    ] {
        let (sim, died) = run(from, Fate::Lost, None, new);
        let end = sim.torn_at.expect("a dead link is torn down") - died;
        for after in (0..end).step_by(13).chain([end - 1]) {
            let (sim, _) = run(from, Fate::Proved(to), Some(after), new);
            check(&sim, &[], 0);
        }
        // A new path that is dead as well costs the link the tries of one
        // more message there (leviculum#122), timed by the handshake.
        let (alone, died) = run(HANDSHAKE, Fate::Lost, None, false);
        let ladder = alone.torn_at.expect("torn down") - died;
        for after in (0..end).step_by(97).chain([end - 1]) {
            let (sim, _) = run(from, Fate::Lost, Some(after), new);
            let torn = sim.torn_at.expect("torn down") - died;
            let held = crate::constants::CHANNEL_HELD_RETRY_MAX_MS;
            assert!(torn <= end.max(after) + ladder + held, "{}", sim.story());
        }
    }
}

/// The tries on a new path do not add up: a link moved to and fro between two
/// dead paths ends two stale bounds after the first send all the same.
#[test]
fn moving_between_dead_paths_does_not_keep_a_link() {
    let mut sim = Sim::new(HANDSHAKE, BOUND);
    let mut dead = |_| Fate::Lost;
    let sent = sim.now;
    sim.send(&mut dead);
    while sim.torn_at.is_none() && sim.now < sent + 10 * BOUND {
        sim.move_path();
        sim.run_until(sim.now + 1_000, &mut dead);
    }
    let held = crate::constants::CHANNEL_HELD_RETRY_MAX_MS;
    let torn = sim.torn_at.expect("torn down");
    assert!(torn <= sent + 2 * BOUND + held, "{}", sim.story());
}

/// Item 4: the relay's four proofs arrive one millisecond before the point at
/// which RACK gives them up, or one after. Before: nothing is resent. After:
/// one resend each, and the late proofs give back the window it cost.
#[test]
fn a_proof_one_millisecond_either_side_of_the_deadline() {
    let run = |relay: Fate, stops: &[u64]| {
        let mut sim = Sim::new(HANDSHAKE, BOUND);
        sim.measure(HANDSHAKE);
        let sent = sim.now;
        let out: Vec<u16> = (0..4).map(|_| sim.send(&mut |_| relay)).collect();
        sim.move_path();
        let mut direct = |_| Fate::Proved(DIRECT);
        sim.send(&mut direct);
        let mut windows = Vec::new();
        for at in stops {
            sim.run_until(*at, &mut direct);
            windows.push(sim.channel.window());
        }
        sim.run_until(sim.now + BOUND, &mut direct);
        check(&sim, &[], 0);
        let resent: Vec<_> = out.iter().map(|seq| sim.judged_lost(*seq)).collect();
        (sent, resent, windows)
    };
    // The deadline is where RACK resends when no proof comes at all.
    let (sent, resent, _) = run(Fate::Lost, &[]);
    let deadline = *resent[0].first().expect("given up once overdue");
    assert_eq!(resent, [[deadline]; 4]);
    let srtt = (HANDSHAKE * 7 + DIRECT) / 8;
    assert_eq!(deadline, sent + HANDSHAKE + srtt / 4);

    let (_, resent, _) = run(Fate::Proved(deadline - 1 - sent), &[]);
    assert_eq!(resent, [[]; 4], "a proof in time");

    let stops = [deadline - 1, deadline, deadline + 1];
    let (_, resent, windows) = run(Fate::Proved(deadline + 1 - sent), &stops);
    assert_eq!(resent, [[deadline]; 4], "one resend each");
    assert_eq!(windows[1], windows[0] - 4, "each cost one");
    assert_eq!(windows[2], windows[0], "and the late proof gave it back");
}

/// Item 1: a loss is woken for as soon as a proof shows it, also when the
/// channel was not polled since: that proof is itself the evidence the resend
/// needs. On a link that never had any, and on one that was idle for longer
/// than its bound.
#[test]
fn the_proof_that_shows_a_loss_is_enough_to_wake_for_it() {
    for idle in [None, Some(60_000)] {
        let mut sim = Sim::new(HANDSHAKE, BOUND);
        if let Some(idle) = idle {
            sim.measure(HANDSHAKE);
            let proved = Some(sim.now);
            let _ = sim
                .channel
                .poll_with_inbound(sim.now, HANDSHAKE, proved, BOUND);
            sim.now += idle;
        }
        let sent = sim.now;
        let lost = sim.send(&mut |_| Fate::Lost);
        let mut relay = |_| Fate::Proved(HANDSHAKE);
        sim.send(&mut relay);
        sim.run_until(sim.now + BOUND, &mut relay);
        assert_eq!(
            sim.judged_lost(lost),
            [sent + HANDSHAKE + HANDSHAKE / 4],
            "idle {idle:?}\n{}",
            sim.story()
        );
    }
}

/// Item 1, the other side: once the evidence is stale a loss is not woken
/// for, because the poll would resend nothing and the wake be asked for again
/// at once (`Sim::run_until` panics on that). The relay came out of a long
/// queue, which is in its longest RTT and, through SRTT, in the reorder
/// window: the loss falls due just past the bound.
#[test]
fn a_loss_that_falls_due_on_stale_evidence_is_not_woken_for() {
    let mut sim = Sim::new(HANDSHAKE, BOUND);
    sim.measure(6_000);
    sim.channel.set_srtt_for_test(24_000.0);
    let mut gone = |_| Fate::Lost;
    let out = [sim.send(&mut gone), sim.send(&mut gone)];
    sim.move_path();
    sim.send(&mut |_| Fate::Proved(DIRECT));
    // The peer is silent from here: their own timers end the link.
    sim.run_until(sim.now + 100 * BOUND, &mut gone);
    assert!(sim.torn_at.is_some(), "{}", sim.story());
    for seq in out {
        assert_eq!(sim.judged_lost(seq), [], "{}", sim.story());
    }
}

/// The channel asks for every wake it needs: what it does, and when, is the
/// same whether something else wakes the node every second, every 7 ms, or
/// never.
#[test]
fn what_a_channel_does_does_not_depend_on_who_else_wakes_the_node() {
    let logs = |tick_ms: Option<u64>| {
        let mut logs = Vec::new();
        explore(|c| {
            let mut sim = Sim::new(HANDSHAKE, BOUND);
            sim.tick_ms = tick_ms;
            sim.measure(250);
            sim.measure(HANDSHAKE);
            let fates = [Fate::Proved(250), Fate::Lost];
            let wait = c.of(&[0, 100]);
            move_with_three_out(c, &mut sim, &fates, wait, DIRECT);
            logs.push(sim.story());
        });
        logs
    };
    let alone = logs(None);
    assert!(alone.len() > 50, "{} runs", alone.len());
    for tick in [7, 1_000] {
        for (alone, ticked) in alone.iter().zip(logs(Some(tick))) {
            assert_eq!(*alone, ticked, "woken every {tick} ms");
        }
    }
}

#[test]
fn explore_runs_every_sequence_of_choices_once() {
    let mut seen = Vec::new();
    let runs = explore(|c| {
        let a = c.of(&[1, 2]);
        let b = if a == 1 { c.of(&[3, 4, 5]) } else { 0 };
        seen.push((a, b));
    });
    assert_eq!(runs, 4);
    assert_eq!(seen, [(1, 3), (1, 4), (1, 5), (2, 0)]);
}
