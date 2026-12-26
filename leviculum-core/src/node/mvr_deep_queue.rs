//! mvr: a link lives through an uplink queue that is deeper than its stale
//! bound (+ciris, leviculum#113).
//!
//! ## Mechanism
//!
//! P publishes a call over an uplink that takes in 2.3 times what it drains.
//! For half a minute what enters it waits 1.3 s longer every second, up to
//! 39 s. Two clocks ended the link at both ends although everything arrived:
//! a message out of tries was held for one stale bound (10 s) after its first
//! send and no longer, and a receipt was dropped after 30 s, so the proof of
//! what had waited longer confirmed nothing and said nothing.
//!
//! The channel's own part of it, over every phase and moment of death:
//! `link/channel/uplink_queue_tests.rs`.
//!
//! Sans-I/O: two `NodeCore`s over `MockInterface`, no radio.

extern crate std;

use std::vec::Vec;

use super::mvr_channel_lap::{messages, packets, Pair, ANSWERED, DIALLED};
use crate::link::LinkCloseReason;
use crate::node::{NodeEvent, SendError};
use crate::test_utils::TEST_TIME_MS;
use crate::traits::Clock;
use crate::transport::TickOutput;

const RAMP: u64 = 30_000;
/// One way without the queue.
const TRAVEL: u64 = 5;
const STEP: u64 = 10;

/// How long something waits that enters P's uplink `into` ms after its queue
/// began to grow.
fn wait(into: u64) -> u64 {
    let deepest = into.min(RAMP) * 13 / 10;
    deepest.saturating_sub(into.saturating_sub(RAMP))
}

/// Two ends of a link with that round trip, and the stale time it gives them.
fn pair(rtt_ms: u64, stale_ms: u64) -> Pair {
    let mut pair = Pair::new();
    for end in &mut pair.ends {
        let link = end.link_mut(&pair.link_id).unwrap();
        link.set_rtt_ms(rtt_ms);
        link.update_keepalive_from_rtt(rtt_ms as f64 / 1_000.0);
        assert_eq!(link.stale_time_ms(), stale_ms);
    }
    pair
}

/// What the end that sends saw of the call.
#[derive(Debug, Default)]
struct Seen {
    sent: usize,
    confirmed: usize,
    /// What the other end was given, in order.
    delivered: Vec<Vec<u8>>,
    /// When, and why, either end's link was closed.
    closed: Option<(u64, LinkCloseReason)>,
    /// When something last arrived at the sender.
    last_heard: u64,
}

/// `sender` sends two messages a second while the queue grows, as far as its
/// window lets it. `gone`: from then on nothing leaves P's uplink any more.
/// `vouched`: the sender's host says all the time that the other end lives.
fn call(sender: usize, gone: Option<u64>, vouched: bool) -> Seen {
    let mut pair = pair(2 * TRAVEL, 10_000);
    let mut seen = Seen::default();
    // (when it arrives, at which end, the packet)
    let mut on_its_way: Vec<(u64, usize, Vec<u8>)> = Vec::new();
    let mut now = 0;
    while seen.closed.is_none() && now < 80_000 {
        for end in &pair.ends {
            end.transport().clock().set(TEST_TIME_MS + now);
        }
        let mut outs: Vec<(usize, TickOutput)> = Vec::new();
        let (due, later) = on_its_way.drain(..).partition(|(at, _, _)| *at <= now);
        on_its_way = later;
        for (_, to, raw) in due {
            if to == sender {
                seen.last_heard = now;
            }
            outs.push((to, pair.hand(to, &raw)));
        }
        if now < RAMP && now % 500 == 0 {
            let data = std::vec![seen.sent as u8; 8];
            match pair.ends[sender].send_on_link(&pair.link_id, &data) {
                Ok(out) => {
                    outs.push((sender, out));
                    seen.sent += 1;
                }
                Err(SendError::Busy | SendError::PacingDelay { .. }) => {}
                Err(e) => panic!("send: {e:?}"),
            }
        }
        if vouched {
            let link_id = pair.link_id;
            pair.ends[sender].note_peer_evidence(&link_id, TEST_TIME_MS + now);
        }
        for end in [DIALLED, ANSWERED] {
            outs.push((end, pair.ends[end].handle_timeout()));
        }
        for (from, out) in outs {
            if from != sender {
                let got = messages(&out).into_iter().map(|(_, data)| data);
                seen.delivered.extend(got);
            }
            for event in &out.events {
                match event {
                    NodeEvent::LinkDeliveryConfirmed { .. } => seen.confirmed += 1,
                    NodeEvent::LinkClosed { reason, .. } => seen.closed = Some((now, *reason)),
                    _ => {}
                }
            }
            for raw in packets(&out) {
                let there = now + TRAVEL + if from == DIALLED { wait(now) } else { 0 };
                if from == ANSWERED || gone.is_none_or(|at| there < at) {
                    on_its_way.push((there, 1 - from, raw));
                }
            }
        }
        now += STEP;
    }
    let left = pair.ends[sender].receipt_count_for_link(&pair.link_id);
    assert!(seen.closed.is_some() || left == seen.sent - seen.confirmed);
    seen
}

/// Both ends of the call, with nothing but the proofs of its own messages to
/// go by. Before: closed `ChannelExhausted` after 36 s.
#[test]
fn both_ends_of_a_call_live_through_a_queue_deeper_than_their_stale_bound() {
    for sender in [DIALLED, ANSWERED] {
        let seen = call(sender, None, false);
        assert_eq!(seen.closed, None, "{sender}: a live link was closed");
        assert!(seen.sent > 30, "{sender}: {} sent", seen.sent);
        assert_eq!(seen.confirmed, seen.sent, "{sender}");
        let expected: Vec<Vec<u8>> = (0..seen.sent as u8).map(|n| std::vec![n; 8]).collect();
        assert_eq!(seen.delivered, expected, "{sender}: each once, in order");
    }
}

/// The second clock alone, on a slower path (stale time 205 s). A receipt
/// lives as long as its message is out, and no longer: the proof of a first
/// send confirms it after 40 s, and half a minute later nothing is left.
/// Before, that proof matched nothing.
#[test]
fn a_proof_that_takes_longer_than_a_receipt_lives_still_confirms() {
    let mut pair = pair(500, 205_714);
    let link_id = pair.link_id;
    let out = pair.ends[DIALLED].send_on_link(&link_id, b"slow").unwrap();
    let first_send = packets(&out).remove(0);
    let pass = |pair: &mut Pair, seconds| {
        for _ in 0..seconds {
            let sender = &mut pair.ends[DIALLED];
            sender.transport().clock().advance(1_000);
            let now = sender.transport().clock().now_ms();
            assert!(sender.note_peer_evidence(&link_id, now), "the link is up");
            let _ = sender.handle_timeout();
        }
    };
    pass(&mut pair, 40);
    let out = pair.hand(ANSWERED, &first_send);
    let out = pair.hand(DIALLED, &packets(&out).remove(0));
    let confirmed = |e: &NodeEvent| matches!(e, NodeEvent::LinkDeliveryConfirmed { .. });
    assert!(out.events.iter().any(confirmed), "{:?}", out.events);
    pass(&mut pair, 31);
    let left = pair.ends[DIALLED].receipt_tracker.earliest_expiry();
    assert_eq!(left, None, "a receipt is left");
}

/// The control: the uplink dies in the middle of the queue. The link is
/// closed within its own stale time (10 s and 5 s of grace) of the last thing
/// that arrived on it, also when the host is told on another way that the
/// other end lives.
#[test]
fn a_dead_link_behind_a_deep_queue_is_still_closed() {
    for sender in [DIALLED, ANSWERED] {
        for vouched in [false, true] {
            for gone in [5_000, 20_000, 40_000] {
                let seen = call(sender, Some(gone), vouched);
                let what = (sender, vouched, gone);
                let (at, _) = seen.closed.expect("a dead link was kept");
                assert!(at <= seen.last_heard + 15_100, "{what:?}: {seen:?}");
                assert!(at >= gone, "{what:?}: closed while it was alive");
            }
        }
    }
}
