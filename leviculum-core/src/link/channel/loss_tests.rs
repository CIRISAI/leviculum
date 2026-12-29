//! A link lives through every loss that its tries cover, and a dead one is
//! given up all the same (+ciris, leviculum#113).
//!
//! While the peer is heard from, the messages behind the oldest one out wait
//! at their timers and are not resent: they may only be queued. What was not
//! sent again was not tried, so it must not end the link.

use super::sim::{explore, Choices, Event, Fate, Sim};
use super::*;

/// A short path's stale bound.
const BOUND: u64 = 10_000;

/// A path with the round trip `rtt` that loses `most` transmissions (or
/// their proofs) at most, whichever this run chooses.
fn lossy<'a>(c: &'a mut Choices, rtt: u64, most: usize) -> impl FnMut(u64) -> Fate + 'a {
    let mut lost = 0;
    move |_| {
        let options = [Fate::Proved(rtt), Fate::Lost];
        let fate = if lost == most {
            options[0]
        } else {
            c.of(&options)
        };
        lost += usize::from(fate == Fate::Lost);
        fate
    }
}

/// How often this message was sent, the first send included.
fn sends(sim: &Sim, seq: u16) -> usize {
    let of_it = |e: &&Event| match e {
        Event::Send { seq: s, .. } | Event::Resend { seq: s, .. } => *s == seq,
        _ => false,
    };
    sim.log.iter().filter(of_it).count()
}

/// When this message was first sent again.
fn sent_again(sim: &Sim, seq: u16) -> Option<u64> {
    sim.log.iter().find_map(|e| match e {
        Event::Resend { at, seq: s, .. } if *s == seq => Some(*at),
        _ => None,
    })
}

/// A link whose last `samples` messages took `rtt`, one after the other.
fn used(handshake: u64, rtt: u64, samples: usize) -> Sim {
    let mut sim = Sim::new(handshake, BOUND);
    for _ in 0..samples {
        sim.measure(rtt);
    }
    sim.log.clear();
    sim
}

/// The end of a talk: the last message that is answered is answered late, by
/// a queue or a busy peer, as others may have been before. Two more follow
/// and lose, both together, fewer transmissions than one message has tries.
/// Every way in which they can. Nothing else is heard from the peer.
#[test]
fn a_link_lives_through_fewer_losses_than_a_message_has_tries() {
    let most = usize::from(CHANNEL_MAX_TRIES) - 1;
    let mut runs = 0;
    let mut torn = Vec::new();
    for handshake in [10, 40, 150] {
        for (late, before) in [(handshake, 0), (320, 0), (320, 12), (500, 0), (500, 12)] {
            for rtt in [handshake, late] {
                for gaps in [
                    [1, 1],
                    [1, late],
                    [1, 2 * late],
                    [60, late],
                    [late / 2, late],
                ] {
                    runs += explore(|c| {
                        let mut sim = used(handshake, handshake, 3);
                        let mut answers_late = |_| Fate::Proved(late);
                        for _ in 0..before {
                            sim.send(&mut answers_late);
                            sim.run_until(sim.now + late + 1, &mut answers_late);
                        }
                        sim.log.clear();
                        sim.send(&mut answers_late);
                        let mut network = lossy(c, rtt, most);
                        for gap in gaps {
                            sim.run_until(sim.now + gap, &mut network);
                            if sim.torn_at.is_none() {
                                sim.send(&mut network);
                            }
                        }
                        sim.run_until(sim.now + 6 * BOUND, &mut network);
                        if sim.torn_at.is_some() || !sim.all_proved() {
                            torn.push(alloc::format!(
                                "{handshake} ms, late {late} (1 + {before}), now {rtt}; after {gaps:?}\n{}",
                                sim.story()
                            ));
                        }
                    });
                }
            }
        }
    }
    let least = torn.iter().min_by_key(|story| story.lines().count());
    assert!(
        torn.is_empty(),
        "{} of {runs}: {}",
        torn.len(),
        least.unwrap()
    );
    assert!(runs > 1_000, "{runs} runs");
}

/// Messages that were sent again and again on a path that died have the tries
/// of new ones where the link moves to: it lives through as many losses there,
/// whenever it moves.
#[test]
fn messages_have_their_tries_again_on_a_new_path() {
    // The last send on the old path is the first try on the new one.
    let most = usize::from(CHANNEL_MAX_TRIES) - 2;
    let mut runs = 0;
    for (handshake, rtt) in [(40, 5), (10, 40), (40, 40), (10, 300)] {
        let on_the_old_path = |until: Option<u64>| {
            let mut sim = used(handshake, handshake, 3);
            let mut dead = |_| Fate::Lost;
            let died = sim.now;
            for after in [0, handshake] {
                sim.run_until(died + after, &mut dead);
                sim.send(&mut dead);
            }
            sim.run_until(until.map_or(died + 10 * BOUND, |at| died + at), &mut dead);
            (sim.torn_at.map(|at| at - died), sim)
        };
        let end = on_the_old_path(None).0.expect("a dead link is torn down");
        for after in (handshake..end).step_by(41).chain([end - 1]) {
            runs += explore(|c| {
                let (_, mut sim) = on_the_old_path(Some(after));
                sim.move_path();
                sim.run_until(sim.now + 8 * BOUND, &mut lossy(c, rtt, most));
                assert!(
                    sim.torn_at.is_none() && sim.all_proved(),
                    "{handshake} ms, then {rtt}, moved after {after}\n{}",
                    sim.story()
                );
            });
        }
    }
    assert!(runs > 1_000, "{runs} runs");
}

/// How long a message without an answer may take, wait by wait, with the
/// round trips the link knows from first sends. `queue`: how many were out
/// with it when it was sent, itself included.
fn cold_waits(sim: &Sim, handshake: u64, queue: usize) -> [u64; 5] {
    let rtt = sim.channel.effective_rtt_ms(handshake);
    // The window shrinks by one a resend, which makes the later waits longer.
    let least = sim.channel.window_min;
    [1, 2, 3, 4, 5].map(|k| calculate_timeout(k, rtt, queue, least))
}

/// The peer is gone. What it left unanswered was still heard from, so it is
/// held to the stale bound; but one more message is sent after that, or in the
/// very millisecond, and it tells that nobody is there: after as many tries as
/// a message has, all of them sent, the first of them as soon as the oldest
/// message is overdue. Or at the stale bound, if that is sooner.
#[test]
fn a_peer_that_is_gone_is_given_up_after_tries_that_were_sent() {
    let paths = [
        (10, 10),
        (10, 300),
        (40, 320),
        (150, 500),
        (40, 3_000),
        (40, 6_000),
    ];
    let mut late = [0; 2];
    for (handshake, rtt) in paths {
        for (samples, silent) in [(1, 1), (3, 0), (3, 1), (12, 1)] {
            for after in [2, 60, 250, 900] {
                let mut sim = used(handshake, rtt, samples);
                let start = sim.now;
                let mut nothing = |_| Fate::Lost;
                sim.send(&mut nothing);
                sim.peer_every_ms = Some(1);
                sim.peer_until = start + after - silent;
                sim.run_until(start + after, &mut nothing);
                let last = sim.send(&mut nothing);
                let waits = cold_waits(&sim, handshake, 2);
                sim.run_until(start + 20 * BOUND, &mut nothing);
                let story = || {
                    let case = alloc::format!("{handshake} {rtt} {samples} {silent} {after}");
                    alloc::format!("{case}\n{}", sim.story())
                };
                let torn = sim.torn_at.unwrap_or_else(|| panic!("kept: {}", story()));
                let (overdue, stale) = (start + 2 * rtt, sim.peer_until + BOUND);
                let own = start + after + waits[0];
                late[0] += usize::from(overdue > own);
                late[1] += usize::from(overdue > stale);
                let from = overdue.min(stale);
                let first = own.max(from);
                let again = sent_again(&sim, last);
                let in_time = again.is_some_and(|at| (from..=first).contains(&at));
                assert!(in_time, "not from {from} to {first}: {}", story());
                let by = first + waits[1..].iter().sum::<u64>();
                match sends(&sim, last) {
                    5 => assert!(torn <= by, "at {torn}, not by {by}: {}", story()),
                    _ => assert!(torn >= stale && by > torn, "{}", story()),
                }
            }
        }
    }
    assert!(late.iter().all(|runs| *runs > 5), "late: {late:?} runs");
}

/// Who waits for the message that decides need not wait for one that has
/// expired: its marker goes out at its own timer.
#[test]
fn the_marker_of_an_expired_message_does_not_wait_for_the_oldest() {
    let mut sim = used(10, 300, 3);
    let start = sim.now;
    let mut nothing = |_| Fate::Lost;
    sim.send(&mut nothing);
    sim.peer_every_ms = Some(1);
    sim.peer_until = start + 1;
    sim.run_until(start + 2, &mut nothing);
    let expires = sim.send(&mut nothing);
    let own = sim.now + cold_waits(&sim, 10, 2)[0];
    let out = sim.channel.tx_ring.back_mut().expect("one is out");
    out.deadline_ms = Some(sim.now + 50);
    // Something wakes the node when it expires.
    sim.tick_ms = Some(10);
    sim.run_until(start + 500, &mut nothing);
    let again = sent_again(&sim, expires);
    assert!(again.is_some_and(|at| at <= own), "{}", sim.story());
}

/// What waits behind an older message is not sent again at its timers, but the
/// node wakes for each. So they come ever less often.
#[test]
fn what_waits_behind_another_wakes_the_node_ever_less_often() {
    let mut sim = used(40, 40, 3);
    let start = sim.now;
    let mut late = |at: u64| Fate::Proved(start + 8_000 - at);
    let behind = [0, 1].map(|after| {
        sim.run_until(start + after, &mut late);
        sim.send(&mut late)
    })[1];
    sim.peer_every_ms = Some(100);
    sim.peer_until = start + 8_000;
    sim.run_until(start + 7_900, &mut late);
    let timeouts = sim.channel.tx_ring[1].tries - 1;
    assert_eq!(sends(&sim, behind), 1, "{}", sim.story());
    // Five waits that take 1.8 s together, and 2 s each from then on.
    assert!((5..=9).contains(&timeouts), "{timeouts} timeouts");
}

/// A resend may be needless, and a second one of the same message slows the
/// link down. That it waited behind another does not count as one.
#[test]
fn the_first_resend_after_a_wait_does_not_slow_the_link_down() {
    let mut sim = used(40, 40, 3);
    let start = sim.now;
    sim.send(&mut |_| Fate::Proved(800));
    sim.run_until(start + 1, &mut |_| Fate::Lost);
    let lost = sim.send(&mut |_| Fate::Lost);
    sim.peer_every_ms = Some(100);
    sim.peer_until = start + BOUND;
    while sends(&sim, lost) < 2 {
        assert!(sim.now < start + BOUND, "{}", sim.story());
        sim.run_until(sim.now + 1, &mut |_| Fate::Lost);
    }
    assert!(sim.channel.tx_ring[0].tries > 3, "it did not wait");
    let paced = sim.channel.pacing_interval_ms;
    let pacing_rtt = sim.channel.pacing_rtt_ms(40);
    sim.channel.recalculate_pacing(pacing_rtt);
    assert_eq!(paced, sim.channel.pacing_interval_ms);
}

/// Nothing has been heard since a burst was sent, as a queue has set in. Its
/// first message is sent again, and tells whether the peer is there. No other.
#[test]
fn of_a_burst_only_the_first_message_is_sent_again() {
    for (handshake, answered) in [(10, 900), (40, 1_200), (150, 3_000)] {
        let mut sim = used(handshake, handshake, 12);
        let from = sim.now;
        let mut late = |at: u64| Fate::Proved(from + answered - at);
        let burst: Vec<u16> = (0..5)
            .map(|_| {
                let seq = sim.send(&mut late);
                sim.run_until(sim.now + 1, &mut late);
                seq
            })
            .collect();
        sim.run_until(from + answered - 1, &mut late);
        let again: Vec<usize> = burst.iter().map(|seq| sends(&sim, *seq) - 1).collect();
        assert!(again[0] > 1, "{}", sim.story());
        assert_eq!(again[1..], [0; 4], "{}", sim.story());
        sim.run_until(from + 4 * BOUND, &mut late);
        assert!(sim.all_proved(), "{}", sim.story());
    }
}

/// A queue sets in: what was measured is far too short for it, and the peer's
/// proofs are late. Of what is out only two messages are sent again at their
/// timers, the oldest and the first since the peer was last heard from: the
/// others would only make the queue longer.
#[test]
fn a_queue_that_sets_in_gets_two_messages_again_and_no_more() {
    let mut sim = used(10, 10, 12);
    let start = sim.now;
    // A message every 20 ms, 30 of them. The queue takes in 1.8 times what
    // it drains, and what it holds is proved in the order it was sent.
    let queue = |at: u64| Fate::Proved(10 + (at - start) * 4 / 5);
    let mut network = |at: u64| queue(at);
    for _ in 0..30 {
        sim.send(&mut network);
        sim.run_until(sim.now + 20, &mut network);
    }
    sim.run_until(start + 6 * BOUND, &mut network);
    assert_eq!(sim.torn_at, None, "{}", sim.story());
    assert!(sim.all_proved(), "{}", sim.story());
    let resent = sim
        .log
        .iter()
        .filter(|e| matches!(e, Event::Resend { .. }))
        .count();
    assert!(resent <= 12, "{resent} resends\n{}", sim.story());
}
