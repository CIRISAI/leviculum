//! What bulk sessions have to do, on paths of every kind.

use alloc::vec;
use alloc::vec::Vec;
use proptest::prelude::*;

use super::sim::{share, Way, World, PACKET};
use super::wire::{Frame, Reader, Writer, VARINT_MAX};
use super::*;

extern crate std;

mod calls;

const SEC: u64 = 1_000_000;

fn both(way: Way) -> [Way; 2] {
    [way, way]
}

// What is delivered.

/// What the property test does to a stream while it is under way.
#[derive(Debug, Clone)]
enum Meddle {
    /// The writer gives it up.
    Reset(usize, usize),
    /// The reader wants no more of it, or does not look at it for a while.
    Stop(usize, usize),
    Ignore(usize, usize),
    /// The writer gives it another priority and group, or so many
    /// microseconds to arrive.
    Shift(usize, usize, u8, Option<u64>),
    Hurry(usize, usize, u64),
    /// The path moves, and packets have another size from now on.
    Move(usize),
    /// Nothing gets through any more, or again.
    Silence(bool),
}

fn way() -> impl Strategy<Value = Way> {
    (
        prop_oneof![1.0f64..20.0, 20.0f64..500.0],
        0.0f64..100.0,
        1.0f64..200.0,
        prop_oneof![Just(0.0), 0.0f64..0.2],
        prop_oneof![Just(0.0), 0.0f64..0.1],
        prop_oneof![Just(0.0), 0.0f64..0.3],
        0.0f64..50_000.0,
    )
        .prop_map(|(mbit, delay, buffer, lost, twice, late, late_us)| Way {
            lost,
            twice,
            late,
            late_us,
            ..Way::new(mbit, delay, buffer)
        })
}

fn meddle() -> impl Strategy<Value = Meddle> {
    prop_oneof![
        (0usize..2, 0usize..12).prop_map(|(h, j)| Meddle::Reset(h, j)),
        (0usize..2, 0usize..12).prop_map(|(h, j)| Meddle::Stop(h, j)),
        (0usize..2, 0usize..12).prop_map(|(h, j)| Meddle::Ignore(h, j)),
        (0usize..2, 0usize..12, 0u8..5, proptest::option::of(0u64..3))
            .prop_map(|(h, j, priority, group)| Meddle::Shift(h, j, priority, group)),
        (0usize..2, 0usize..12, 0u64..1_000_000).prop_map(|(h, j, us)| Meddle::Hurry(h, j, us)),
        prop_oneof![350usize..500, 500usize..8900].prop_map(Meddle::Move),
        any::<bool>().prop_map(Meddle::Silence),
    ]
}

/// A quarter of the usual number of cases, which `PROPTEST_CASES` sets.
fn fewer() -> ProptestConfig {
    let usual = ProptestConfig::default();
    ProptestConfig {
        cases: usual.cases / 4,
        ..usual
    }
}

proptest! {
    #![proptest_config(fewer())]

    /// Whatever the path loses, repeats, holds up and overtakes, whatever is
    /// given up, wherever the link moves and however long nothing gets
    /// through: a stream that both ends left alone arrives whole, in order
    /// and once, its writer is told, and then neither end has anything left
    /// to wait for.
    #[test]
    fn every_byte_arrives_once_whatever_the_path_does(
        ways in (way(), way()),
        jobs in proptest::collection::vec(
            (
                0usize..2,
                0u64..3_000_000,
                prop_oneof![0u64..3000, 0u64..400_000],
                0u8..4,
                proptest::option::of(0u64..3),
            ),
            1..24,
        ),
        meddles in proptest::collection::vec((0u64..4_000_000, meddle()), 0..8),
        windows in (0u64..300_000, 0u64..2_000_000),
        streams in 0u64..40,
        socket in 20_000usize..4_000_000,
        clocks in ((0u64..1 << 40, 0.999f64..1.001), (0u64..1 << 40, 0.999f64..1.001)),
        ranked in any::<bool>(),
        seed in any::<u64>(),
    ) {
        let config = Config {
            first_window: windows.0,
            window: windows.0 + windows.1,
            streams,
            ..Config::default()
        };
        let ways = [ways.0, ways.1];
        let mut w = World::new(ways, 1, config, seed);
        w.ranked = ranked;
        for (h, (ahead, rate)) in w.hosts.iter_mut().zip([clocks.0, clocks.1]) {
            h.socket = socket;
            h.ahead_us = ahead;
            h.clock_rate = rate;
        }
        for (host, at, bytes, priority, group) in &jobs {
            let job = w.send(*host, *at, *bytes, *priority);
            w.hosts[*host].jobs[job].group = *group;
        }
        let mut meddles = meddles;
        meddles.sort_by_key(|(at, _)| *at);
        // The two sides of each stream that somebody gave up.
        let mut given_up = Vec::new();
        for (at, meddle) in meddles {
            w.run_until_us(at);
            match meddle {
                Meddle::Reset(host, job) => {
                    let id = w.hosts[host].jobs.get(job).and_then(|j| j.id);
                    if let Some(id) = id {
                        w.hosts[host].session.reset(id, 7);
                        w.hosts[host].jobs[job].reset = true;
                        given_up.push(id);
                        w.wake(host, 0);
                    }
                }
                Meddle::Stop(host, n) => {
                    let id = w.hosts[host].got.keys().nth(n).copied();
                    if let Some(id) = id {
                        w.hosts[host].session.stop(id, 9);
                        w.hosts[host].got.get_mut(&id).unwrap().stopped = true;
                        given_up.push(id);
                        w.wake(host, 0);
                    }
                }
                Meddle::Shift(host, job, priority, group) => {
                    let id = w.hosts[host].jobs.get(job).and_then(|j| j.id);
                    if let Some(id) = id {
                        w.hosts[host].session.set_priority(id, priority);
                        w.hosts[host].session.set_group(id, group);
                        w.wake(host, 0);
                    }
                }
                Meddle::Hurry(host, job, us) => {
                    let id = w.hosts[host].jobs.get(job).and_then(|j| j.id);
                    if let Some(id) = id {
                        let at = w.hosts[host].ahead_us + w.now_us() + us;
                        w.hosts[host].session.set_deadline(id, Some(at));
                        given_up.push(id);
                        w.wake(host, 0);
                    }
                }
                Meddle::Ignore(host, n) => {
                    let id = (n as u64) << 1 | (host as u64 ^ 1);
                    w.hosts[host].unread.push(id);
                }
                Meddle::Move(size) => {
                    for host in 0..2 {
                        let now = w.now_us();
                        w.hosts[host].packet = size;
                        w.hosts[host].session.path_changed(size, now);
                        w.wake(host, 0);
                    }
                }
                Meddle::Silence(on) => {
                    for (way, usual) in w.ways.iter_mut().zip(&ways) {
                        way.lost = if on { 1.0 } else { usual.lost };
                    }
                }
            }
        }
        w.run_until_us(w.now_us().max(4 * SEC));
        w.ways = ways;
        for host in 0..2 {
            for id in core::mem::take(&mut w.hosts[host].unread) {
                w.read(host, id);
            }
        }
        let quiet = w.run(3600 * SEC, |w| {
            w.quiet() && w.hosts.iter().all(|h| h.jobs.iter().all(|j| j.id.is_some()))
        });
        for (i, h) in w.hosts.iter().enumerate() {
            prop_assert_eq!(h.session.failure(), None);
            for (n, job) in h.jobs.iter().enumerate() {
                let id = job.id.expect("opened");
                let got = w.hosts[i ^ 1].got.get(&id);
                if given_up.contains(&id) {
                    // Whoever gave it up, both ends know how it ended.
                    let got = got.cloned().unwrap_or_default();
                    let reset = job.reset || job.stopped.is_some() || job.late_us.is_some();
                    prop_assert!(job.delivered_us.is_some() || reset, "job {}: {:?}", n, job);
                    prop_assert!(
                        got.ended_us.is_some() || got.reset.is_some() || got.stopped,
                        "job {}: {:?}, {:?}", n, job, got
                    );
                    continue;
                }
                prop_assert!(job.delivered_us.is_some(), "host {} job {}: {:?}", i, n, job);
                let got = got.expect("the peer saw it");
                prop_assert_eq!(got.bytes, job.bytes);
                prop_assert!(got.ended_us.is_some());
            }
            prop_assert_eq!(h.session.held(), 0);
        }
        prop_assert!(quiet, "still waiting: {}", w.hosts[0].session.describe());
    }

    /// Whatever an authenticated peer makes up, a session neither panics nor
    /// holds more than it promised, and it says so when the rules are broken.
    #[test]
    fn made_up_frames_do_no_harm(
        packets in proptest::collection::vec(
            (0u64..200, proptest::collection::vec(made_up(), 1..6)),
            1..60,
        ),
        window in 0u64..200_000,
    ) {
        let config = Config { first_window: window, window, streams: 0, ..Config::default() };
        let mut s = Session::new(true, config, PACKET, 1);
        for bytes in [10usize, 4000, 200_000] {
            let id = s.open(1, 0).unwrap();
            s.write(id, vec![1; bytes]);
            s.finish(id);
        }
        let mut buf = [0u8; PACKET];
        let mut now = 0;
        for (number, frames) in packets {
            now += 1000;
            while s.poll(now, &mut buf).is_some() {}
            let mut packet = vec![0u8; PACKET];
            let mut w = Writer::new(&mut packet, 1, number).unwrap();
            for f in &frames {
                match f {
                    MadeUp::Control(f) => {
                        w.control(f);
                    }
                    MadeUp::Stream { id, offset, len, fin } => {
                        let room = w.stream_room(*id, *offset);
                        if room.is_some_and(|room| room >= *len) {
                            w.stream(*id, *offset, *len, *fin, |b| b.fill(3));
                        }
                    }
                    MadeUp::Ack { delay, ranges } => {
                        w.ack(*delay, ranges.iter().rev().copied());
                    }
                }
            }
            let len = w.len();
            packet.truncate(len);
            let failed = s.failure().is_some();
            let taken = s.handle(packet, now);
            if failed {
                prop_assert!(matches!(taken, Taken::Ended | Taken::Repeat | Taken::Malformed));
            }
            prop_assert!(s.held() as u64 <= 2 * s.promised() + FIRST_CREDIT);
            while let Some(event) = s.next_event() {
                if let Event::Readable(id) = event {
                    while let Read::Chunk(_) = s.read(id) {}
                }
            }
            if s.next_timeout().is_some_and(|at| at <= now) {
                s.on_timeout(now);
            }
        }
    }
}

#[derive(Debug, Clone)]
enum MadeUp {
    Control(Frame<'static>),
    Stream {
        id: u64,
        offset: u64,
        len: usize,
        fin: bool,
    },
    Ack {
        delay: u64,
        ranges: Vec<(u64, u64)>,
    },
}

fn made_up() -> impl Strategy<Value = MadeUp> {
    let big = || prop_oneof![0u64..8, 0u64..300_000, 0..=VARINT_MAX];
    prop_oneof![
        4 => (0u64..40, prop_oneof![0u64..3000, 0u64..250_000, 0..VARINT_MAX / 2], 0usize..1200, any::<bool>())
            .prop_map(|(id, offset, len, fin)| MadeUp::Stream { id, offset, len, fin }),
        2 => (big(), proptest::collection::vec((2u64..20, 0u64..20), 1..5)).prop_map(|(delay, steps)| {
            let mut at = 0;
            let ranges = steps.into_iter().map(|(gap, run)| {
                let first = at + gap;
                at = first + run;
                (first, at)
            }).collect();
            MadeUp::Ack { delay, ranges }
        }),
        1 => (big(), big(), big()).prop_map(|(a, b, c)| MadeUp::Control(Frame::Hello {
            version: 1, max_data: a, max_stream_data: b, max_streams: c,
        })),
        1 => big().prop_map(|max| MadeUp::Control(Frame::MaxData { max })),
        1 => (0u64..12, big()).prop_map(|(id, max)| MadeUp::Control(Frame::MaxStreamData { id, max })),
        1 => big().prop_map(|max| MadeUp::Control(Frame::MaxStreams { max })),
        1 => (0u64..40, big(), big()).prop_map(|(id, code, size)| MadeUp::Control(Frame::Reset { id, code, size })),
        1 => (0u64..12, big()).prop_map(|(id, code)| MadeUp::Control(Frame::Stop { id, code })),
        1 => Just(MadeUp::Control(Frame::Ping)),
        1 => (big(), big()).prop_map(|(sends, gets)| MadeUp::Control(Frame::Traffic { sends, gets })),
        1 => big().prop_map(|at_us| MadeUp::Control(Frame::Arrived { at_us })),
    ]
}

// How fast.

/// A long transfer fills a clean path, slow or fast, short or long, and keeps
/// the queue at its narrowest place short, however much that would hold.
#[test]
fn a_transfer_fills_the_path_and_not_its_buffers() {
    for (mbit, rtt_ms, from, to) in [
        (2.0, 40.0, 5 * SEC, 20 * SEC),
        (50.0, 60.0, 2 * SEC, 5 * SEC),
        (300.0, 5.0, SEC / 2, SEC),
        (1000.0, 40.0, SEC, 2 * SEC),
        (3000.0, 0.3, SEC / 10, SEC / 4),
    ] {
        let way = Way::new(mbit, rtt_ms / 2.0, 1000.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        let share = share(&mut w, from, to);
        let queue = w.queue_ms(0, from, 0.95);
        assert!(share > 0.95, "{mbit} Mbit/s, {rtt_ms} ms: {share}");
        assert!(queue < 40.0, "{mbit} Mbit/s, {rtt_ms} ms: queue {queue} ms");
        assert_eq!(w.hosts[0].session.stats().lost_bytes, 0);
    }
}

/// Loss that is not congestion costs what was lost and little more.
#[test]
fn a_path_that_loses_packets_is_filled_too() {
    for (mbit, rtt_ms, lost, least) in [
        (50.0, 60.0, 0.01, 0.93),
        (50.0, 60.0, 0.05, 0.80),
        (500.0, 10.0, 0.01, 0.93),
        (500.0, 10.0, 0.05, 0.80),
    ] {
        let mut way = Way::new(mbit, rtt_ms / 2.0, 100.0);
        way.lost = lost;
        let mut w = World::new(both(way), 1, Config::default(), 3);
        let share = share(&mut w, SEC, 5 * SEC / 2);
        assert!(share > least, "{mbit} Mbit/s, {lost} lost: {share}");
    }
}

/// Where the narrowest place holds next to nothing, the transfer still fills
/// it, and does not live on losing packets there.
#[test]
fn a_shallow_buffer_is_filled_without_flooding_it() {
    for (mbit, rtt_ms) in [(100.0, 20.0), (1000.0, 2.0)] {
        let way = Way::new(mbit, rtt_ms / 2.0, rtt_ms / 5.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        let share = share(&mut w, SEC / 2, SEC * 3 / 2);
        let stats = w.hosts[0].session.stats();
        let lost = stats.lost_bytes as f64 / stats.sent_bytes as f64;
        assert!(share > 0.9, "{mbit} Mbit/s: {share}");
        assert!(lost < 0.08, "{mbit} Mbit/s: {lost} lost");
    }
}

/// Transfers that share a path share its rate and still keep its queue short,
/// however deep that could be and whenever they begin. One that comes later
/// finds the others' queue there, and gets most of the path for as long as it
/// takes that for a part of the way.
#[test]
fn transfers_share_a_path() {
    for rtt_ms in [4.0, 30.0] {
        let mut leasts = 0.0;
        for apart in [300_000, SEC, 1_700_000] {
            let way = Way::new(100.0, rtt_ms / 2.0, 300.0);
            let mut w = World::new(both(way), 3, Config::default(), 5);
            for pair in 0..3u64 {
                w.send(2 * pair as usize, pair * apart, u64::MAX >> 8, 1);
            }
            let from = 2 * apart + 3 * SEC;
            w.run_until_us(from);
            let before: Vec<u64> = w.hosts.iter().map(|h| h.read).collect();
            w.run_until_us(from + 5 * SEC);
            // Of what would be everybody's.
            let shares: Vec<f64> = [1, 3, 5]
                .iter()
                .map(|h| (w.hosts[*h].read - before[*h]) as f64 / 5.0 / way.rate * 3.0)
                .collect();
            let least = shares.iter().copied().fold(1.0, f64::min);
            let name = std::format!("{rtt_ms} ms, {apart} us apart: {shares:?}");
            assert!(shares.iter().sum::<f64>() > 2.7, "{name}");
            assert!(least > 0.33, "{name}");
            leasts += least / 3.0;
            let queue = w.queue_ms(0, from, 0.95);
            assert!(queue < 100.0, "{name}, a queue of {queue} ms");
        }
        assert!(leasts > 0.6, "{rtt_ms} ms: {leasts} at the least");
    }
}

/// The path gets four times slower, and later as fast as it was, and nobody
/// says so: the transfer follows both ways.
#[test]
fn a_transfer_follows_a_path_that_changes_its_rate() {
    let way = Way::new(80.0, 10.0, 1000.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(3 * SEC);
    w.ways[0].rate /= 4.0;
    w.run_until_us(4 * SEC);
    let before = w.hosts[1].read;
    w.run_until_us(6 * SEC);
    let slow = (w.hosts[1].read - before) as f64 / 2.0 / w.ways[0].rate;
    assert!(slow > 0.9, "after slowing down: {slow}");
    let queue = w.queue_ms(0, 4 * SEC, 0.9);
    assert!(queue < 60.0, "a queue of {queue} ms stayed");
    w.ways[0].rate *= 4.0;
    w.run_until_us(8 * SEC);
    let before = w.hosts[1].read;
    w.run_until_us(10 * SEC);
    let fast = (w.hosts[1].read - before) as f64 / 2.0 / w.ways[0].rate;
    assert!(fast > 0.85, "after speeding up: {fast}");
}

/// The route behind an unchanged address gets longer: a round trip measured
/// on the short one is not believed for ever.
#[test]
fn a_transfer_follows_a_path_that_gets_longer() {
    let way = Way::new(80.0, 5.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(3 * SEC);
    for way in &mut w.ways {
        way.delay_us += 45_000.0;
    }
    w.run_until_us(16 * SEC);
    let before = w.hosts[1].read;
    w.run_until_us(18 * SEC);
    let share = (w.hosts[1].read - before) as f64 / 2.0 / way.rate;
    assert!(share > 0.9, "{share}");
}

/// A small message of a higher priority overtakes a big transfer on the same
/// link: it takes a round trip and the short queue, not the transfer's time.
#[test]
fn a_small_message_does_not_wait_for_a_big_one() {
    let way = Way::new(20.0, 20.0, 1000.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 2);
    let small: Vec<usize> = (0..20u64)
        .map(|n| w.send(0, 3 * SEC + n * 97_000, 2000, 1))
        .collect();
    w.run_until_us(6 * SEC);
    let mut took: Vec<u64> = small
        .iter()
        .map(|j| {
            let job = &w.hosts[0].jobs[*j];
            let got = &w.hosts[1].got[&job.id.unwrap()];
            got.ended_us.expect("arrived") - job.at_us
        })
        .collect();
    took.sort_unstable();
    assert!(took[10] < 50_000, "half took over {} us", took[10]);
    assert!(took[19] < 80_000, "the slowest took {} us", took[19]);
}

// What gives way.

/// The path falls silent for ten seconds. Hardly anything is sent into the
/// silence, and the transfer goes on soon after it.
#[test]
fn a_transfer_outlives_a_silence() {
    let way = Way::new(50.0, 15.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 60_000_000, 1);
    w.run_until_us(3 * SEC);
    for way in &mut w.ways {
        way.lost = 1.0;
    }
    w.run_until_us(3 * SEC + SEC / 2);
    let sent = w.hosts[0].session.stats().sent_packets;
    w.run_until_us(13 * SEC);
    let probes = w.hosts[0].session.stats().sent_packets - sent;
    assert!(
        (3..30).contains(&probes),
        "{probes} packets into the silence"
    );
    for way in &mut w.ways {
        way.lost = 0.0;
    }
    let read = w.hosts[1].read;
    assert!(w.run(17 * SEC, |w| w.hosts[1].read > read));
    // What got lost in the silence says nothing about the path after it: that
    // is found full within a second, of which this takes four fifths.
    let back = w.now_us();
    assert!(w.run(back + SEC, |w| w.hosts[1].read > read + 5_000_000));
    assert!(w.run(30 * SEC, |w| w.hosts[0].all_delivered()));
}

/// The link moves from a slow relay to a fast direct path whose packets are
/// larger, and back. Nothing is lost by it but time, and the new path's own
/// rate is found at once.
#[test]
fn a_transfer_moves_with_its_link() {
    let relay = Way::new(10.0, 40.0, 200.0);
    let direct = Way::new(400.0, 3.0, 50.0);
    let mut w = World::new(both(relay), 1, Config::default(), 3);
    for h in &mut w.hosts {
        h.packet = 400;
    }
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(4 * SEC);
    for (ways, packet) in [(direct, PACKET), (relay, 400)] {
        w.ways = both(ways);
        for h in 0..2 {
            let now = w.now_us();
            w.hosts[h].packet = packet;
            w.hosts[h].session.path_changed(packet, now);
            w.wake(h, 0);
        }
        w.run_until_us(w.now_us() + SEC);
        let before = w.hosts[1].read;
        w.run_until_us(w.now_us() + SEC);
        let share = (w.hosts[1].read - before) as f64 / ways.rate;
        assert!(share > 0.85, "{} bytes/s: {share}", ways.rate);
    }
}

/// A link that moves asks the new path at once what the old one lost, instead
/// of waiting for answers that cannot come.
#[test]
fn a_move_finds_at_once_what_the_old_path_lost() {
    let way = Way::new(100.0, 5.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 100_000, 1);
    assert!(w.run(SEC, |w| w.hosts[0].all_delivered()));
    w.run_until_us(SEC);
    w.ways[0].lost = 1.0;
    w.send(0, SEC, 20_000, 1);
    w.run_until_us(SEC + 10_000);
    w.ways[0].lost = 0.0;
    for h in 0..2 {
        let now = w.now_us();
        w.hosts[h].session.path_changed(PACKET, now);
        w.wake(h, 0);
    }
    assert!(w.run(3 * SEC, |w| w.hosts[0].all_delivered()));
    let took = w.now_us() - SEC - 10_000;
    assert!(took < 40_000, "{took} us");
}

/// A path that comes back from a silence much slower than it was does not get
/// the old rate poured into it.
#[test]
fn a_path_that_comes_back_slower_is_measured_anew() {
    let way = Way::new(200.0, 15.0, 2000.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(2 * SEC);
    for way in &mut w.ways {
        way.lost = 1.0;
    }
    w.run_until_us(3 * SEC);
    for way in &mut w.ways {
        way.lost = 0.0;
        way.rate /= 20.0;
    }
    assert!(w.run(6 * SEC, |w| w.hosts[0].session.stats().in_flight > 100_000));
    let back = w.now_us();
    w.run_until_us(back + 3 * SEC);
    let queue = w.queue_ms(0, 3 * SEC, 1.0);
    assert!(queue < 150.0, "a queue of {queue} ms");
}

/// A peer that never answers, because it does not know bulk streams, costs a
/// handful of packets, and the opener can tell.
#[test]
fn a_peer_that_never_answers_costs_little() {
    let mut way = Way::new(100.0, 10.0, 100.0);
    way.lost = 1.0;
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 10_000_000, 1);
    w.run_until_us(4 * SEC);
    let stats = w.hosts[0].session.stats();
    assert!(!w.hosts[0].session.answered());
    assert!(stats.sent_packets < 60, "{} packets", stats.sent_packets);
}

/// A reader that stops reading holds its stream's window and no more; other
/// streams go on, and when it reads again it gets everything.
#[test]
fn a_reader_that_stops_holds_up_only_its_own_stream() {
    let config = Config {
        window: 1 << 20,
        ..Config::default()
    };
    let way = Way::new(200.0, 5.0, 100.0);
    let mut w = World::new(both(way), 1, config, 3);
    w.hosts[1].unread.push(0);
    w.send(0, 0, 8_000_000, 1);
    w.send(0, SEC / 10, 8_000_000, 1);
    assert!(w.run(4 * SEC, |w| w.hosts[0].jobs[1].delivered_us.is_some()));
    assert_eq!(w.hosts[1].read, 8_000_000);
    let held = w.hosts[1].most_held as u64;
    let promised = w.hosts[1].session.promised();
    assert!(held >= 1 << 20 && held < 2 * promised, "{held} bytes held");
    let sent = w.hosts[0].session.stats().sent_packets;
    w.run_until_us(w.now_us() + 10 * SEC);
    let more = w.hosts[0].session.stats().sent_packets - sent;
    assert!(more < 3, "{more} packets to a full reader");
    w.hosts[1].unread.clear();
    w.read(1, 0);
    assert!(w.run(30 * SEC, |w| w.hosts[0].all_delivered()));
    assert_eq!(w.hosts[1].read, 16_000_000);
}

/// Bytes that the host holds on to, such as the names of streams nobody has
/// taken yet, count against what the peer may send until it lets them go.
#[test]
fn bytes_kept_leave_the_peer_no_room() {
    let config = Config {
        first_window: 100_000,
        window: 100_000,
        ..Config::default()
    };
    let mut w = World::new(both(Way::new(100.0, 5.0, 100.0)), 1, config, 3);
    w.hosts[1].unread.push(0);
    w.send(0, 0, 400_000, 1);
    let keep = |w: &mut World| {
        let mut bytes = 0;
        for _ in 0..5 {
            while let Read::Chunk(chunk) = w.hosts[1].session.read_keep(0) {
                bytes += chunk.len() as u64;
            }
            w.wake(1, 0);
            w.run_until_us(w.now_us() + SEC);
        }
        bytes
    };
    w.run_until_us(SEC);
    let kept = keep(&mut w);
    // All that both windows allow, a packet more or less.
    assert!((148_000..=150_000).contains(&kept), "{kept}");
    assert!(w.hosts[1].session.held() as u64 >= kept);
    assert!(w.hosts[1].session.starved([0]).is_some());
    w.hosts[1].session.release(kept);
    assert_eq!(w.hosts[1].session.held(), 0);
    let more = keep(&mut w);
    assert!((148_000..=151_000).contains(&more), "{more}");
    w.hosts[1].session.release(more);
    assert_eq!(kept + more + keep(&mut w), 400_000);
}

/// Whoever gives a stream up, the reader's memory and the session's credit
/// come back: many of them leave as much room as there was.
#[test]
fn a_stream_given_up_gives_its_room_back() {
    let config = Config {
        first_window: 100_000,
        window: 100_000,
        ..Config::default()
    };
    for by_reader in [true, false] {
        let mut w = World::new(both(Way::new(100.0, 5.0, 100.0)), 1, config, 3);
        for n in 0..20u64 {
            w.hosts[1].unread.push(n << 1);
            let job = w.send(0, w.now_us(), 300_000, 1);
            let arrived = |w: &World| w.hosts[1].session.held() >= 90_000;
            assert!(w.run(60 * SEC, arrived), "{n}");
            let id = w.hosts[0].jobs[job].id.unwrap();
            assert_eq!(id, n << 1);
            let (host, now) = (usize::from(by_reader), w.now_us());
            if by_reader {
                w.hosts[1].session.stop(id, 1);
                assert_eq!(w.hosts[1].session.held(), 0);
            } else {
                w.hosts[0].session.reset(id, 1);
            }
            w.wake(host, now);
            w.run_until_us(now + 100_000);
            w.hosts[1].unread.clear();
            w.read(1, id);
            assert_eq!(w.hosts[1].session.held(), 0);
        }
        let start = w.now_us();
        let last = w.send(0, start, 1_000_000, 1);
        assert!(w.run(start + 2 * SEC, |w| w.hosts[0].jobs[last]
            .delivered_us
            .is_some()));
    }
}

/// The word that nobody reads a stream any more is lost: it goes again until
/// the writer has it.
#[test]
fn a_lost_stop_goes_again() {
    let mut w = World::new(both(Way::new(100.0, 5.0, 100.0)), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(SEC);
    w.ways[1].lost = 1.0;
    w.hosts[1].session.stop(0, 4);
    w.wake(1, w.now_us());
    w.run_until_us(SEC + 20_000);
    w.ways[1].lost = 0.0;
    assert_eq!(w.hosts[0].jobs[0].stopped, None);
    assert!(w.run(2 * SEC, |w| w.hosts[0].jobs[0].stopped == Some(4)));
    assert!(w.run(3 * SEC, |w| w.hosts[1].session.held() == 0));
}

/// A writer that has little to say for a while measures only itself: what the
/// path takes is remembered for when it has much again.
#[test]
fn a_quiet_spell_does_not_slow_what_follows() {
    let way = Way::new(200.0, 10.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 25_000_000, 1);
    assert!(w.run(3 * SEC, |w| w.hosts[0].all_delivered()));
    let start = w.now_us();
    for n in 0..400 {
        w.send(0, start + n * 10_000, 2_000, 1);
    }
    w.run_until_us(start + 4 * SEC);
    let last = w.send(0, start + 4 * SEC, 12_500_000, 1);
    assert!(w.run(start + 10 * SEC, |w| w.hosts[0].jobs[last]
        .delivered_us
        .is_some()));
    let took = w.now_us() - start - 4 * SEC;
    // Half a second at the path's rate.
    assert!(took < 700_000, "{took} us");
}

/// Pictures with sound between them never fill the path, so the first packets
/// after a pause say nothing about it. Taken for what it carries, they would
/// slow every picture.
#[test]
fn small_things_between_do_not_slow_what_follows() {
    for (mbit, rtt_ms) in [(1000.0, 4.0), (100.0, 20.0)] {
        let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        for n in 0..500 {
            w.send(0, 2 * SEC + n * 20_000, 160, 0);
        }
        let sent = pictures(&mut w, 0, 2 * SEC, 12 * SEC, 160_000);
        w.run_until_us(13 * SEC);
        let best = 160_000.0 / way.rate * 1e3 + rtt_ms / 2.0;
        let took = waits(&w, 0, &sent);
        assert!(took.0 < 1.1 * best, "{mbit} Mbit/s: {took:?}, not {best}");
    }
}

/// Hosts that just began to talk answer quicker each time. That each round
/// trip is the shortest so far does not make the path a slow one.
#[test]
fn a_path_that_gets_quicker_is_not_taken_for_slow() {
    for (packet, bytes) in [(PACKET, 1_000), (PACKET, 20_000), (16_000, 20_000)] {
        let way = Way::new(100.0, 9.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.cut_packets(packet);
        // Hosts greet each other before they open a stream.
        w.wake(0, 0);
        let sent = pictures(&mut w, 0, 25_000, SEC, bytes);
        for n in 0..200 {
            w.run_until_us(n * 5_000);
            for way in &mut w.ways {
                way.delay_us = (9_000.0 * 0.9f64.powi(n as i32)).max(100.0);
            }
        }
        w.run_until_us(3 * SEC);
        let took = waits(&w, 0, &sent);
        assert!(took.1 < 12.0, "{bytes} in packets of {packet}: {took:?} ms");
    }
}

/// Small things say how much there was to send, not what the path carries.
/// With a file of somebody else's in its queue the first large picture still
/// goes as fast as on a new link.
#[test]
fn small_things_do_not_slow_the_first_large_one() {
    for (bytes, seed) in [(300, 1), (300, 2), (300, 3), (3_000, 1), (3_000, 2)] {
        let way = Way::new(100.0, 10.0, 500.0);
        let mut w = World::new(both(way), 2, Config::default(), seed);
        w.node = vec![0, 1, 0, 2];
        w.cut_packets(16_000);
        w.wake(0, 0);
        w.send(2, 0, FILE, 3);
        pictures(&mut w, 0, SEC, 3 * SEC, bytes);
        let sent = pictures(&mut w, 0, 3 * SEC, 4 * SEC, 160_000);
        w.run_until_us(6 * SEC);
        // Alone each takes 23 ms.
        let took = waits(&w, 0, &sent);
        assert!(took.1 < 110.0, "after {bytes} bytes at a time: {took:?} ms");
    }
}

/// Pictures are all there is, and take half of the path. The window grows with
/// what the first ones show, not with what little they send, also where they
/// wait for the node's uplink.
#[test]
fn pictures_alone_are_soon_as_quick_as_the_path() {
    // Alone they take 37 and 67 ms.
    for (rtt_ms, longest, ranked) in [
        (40.0, 140.0, false),
        (100.0, 390.0, false),
        (40.0, 140.0, true),
        (100.0, 390.0, true),
    ] {
        let way = Way::new(100.0, rtt_ms / 2.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.ranked = ranked;
        let bytes = (way.rate * 0.5 / 30.0) as u64;
        let sent = pictures(&mut w, 0, 0, 3 * SEC, bytes);
        w.run_until_us(4 * SEC);
        let start = waits(&w, 0, &sent[..30]);
        let name = std::format!("{rtt_ms} ms, ranked: {ranked}");
        assert!(start.1 < longest, "{name}: {start:?} ms to begin with");
        let took = waits(&w, 0, &sent[30..]);
        let best = rtt_ms / 2.0 + 17.0;
        assert!(took.1 < best + 5.0, "{name}: {took:?} ms, best {best}");
    }
}

/// A call that begins while a file has just filled a short buffer loses most of
/// its first packets. That says nothing about what the path has for it.
#[test]
fn a_call_that_finds_the_buffer_full_begins_all_the_same() {
    for start in 0..24u64 {
        let way = Way::new(100.0, 50.0, 20.0);
        let mut w = World::new(both(way), 2, Config::default(), 3);
        w.node = vec![0, 1, 0, 2];
        w.send(2, 0, FILE, 3);
        let from = SEC + start * 100_000;
        let bytes = (way.rate * 0.2 / 30.0) as u64;
        let sent = pictures(&mut w, 0, from, from + 3 * SEC / 2, bytes);
        w.run_until_us(from + 5 * SEC / 2);
        let took = waits(&w, 0, &sent);
        // Four round trips: two until the path is known, one more because of
        // the file, and the picture's own way.
        assert!(took.1 < 600.0, "begun at {from} us: {took:?} ms");
    }
}

/// Pictures that take a tenth of the path show what it carries, alone, beside
/// sound and beside a file, on a radio that hands them over in clumps as well,
/// and from a host in which they wait for the uplink.
#[test]
fn small_pictures_show_what_the_path_carries() {
    for (mbit, rtt_ms) in [(20.0, 40.0), (100.0, 40.0), (1000.0, 10.0)] {
        for beside in [
            "nothing",
            "sound",
            "a file",
            "nothing, in clumps",
            "nothing, ranked",
        ] {
            let mut way = Way::new(mbit, rtt_ms / 2.0, 500.0);
            if beside.contains("clumps") {
                way.clump_us = 5_000.0;
            }
            let mut w = World::new(both(way), 2, Config::default(), 3);
            w.node = vec![0, 1, 0, 2];
            w.ranked = beside.contains("ranked");
            w.wake(0, 0);
            if beside == "a file" {
                w.send(2, 0, FILE, 3);
            }
            let bytes = (way.rate * 0.1 / 30.0) as u64;
            pictures(&mut w, 0, SEC, 5 * SEC, bytes);
            if beside == "sound" {
                speak(&mut w);
            }
            w.run_until_us(4 * SEC);
            let known = w.hosts[0].session.stats().rate as f64 / way.rate;
            let name = std::format!("{mbit} Mbit/s, {rtt_ms} ms, beside {beside}");
            assert!((0.6..1.5).contains(&known), "{name}: {known} known");
        }
    }
}

/// More streams than the peer takes at a time: the rest wait their turn,
/// also when the word that it takes more is lost.
#[test]
fn streams_beyond_the_limit_wait_their_turn() {
    let config = Config {
        streams: FIRST_STREAMS,
        ..Config::default()
    };
    for seed in 0..20 {
        let mut way = Way::new(50.0, 5.0, 100.0);
        way.lost = if seed == 0 { 0.0 } else { 0.4 };
        let mut w = World::new(both(way), 1, config, seed);
        for _ in 0..60 {
            w.send(0, 0, 3_000, 1);
        }
        assert!(w.run(60 * SEC, |w| w.hosts[0].all_delivered()), "{seed}");
        assert_eq!(w.hosts[1].got.len(), 60);
    }
}

/// The last packet of a message is lost, so nothing behind it can show the
/// gap: the bytes themselves go again when the wait is over, not a question
/// whether they arrived.
#[test]
fn a_lost_last_packet_costs_one_wait() {
    let way = Way::new(50.0, 25.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 100_000, 1);
    assert!(w.run(SEC, |w| w.hosts[0].all_delivered()));
    w.run_until_us(SEC);
    w.ways[0].lost = 1.0;
    w.send(0, SEC, 500, 1);
    w.run_until_us(SEC + 10_000);
    w.ways[0].lost = 0.0;
    assert!(w.run(3 * SEC, |w| w.hosts[1].read == 100_500));
    let took = w.now_us() - SEC;
    // A round trip and its spread, a held-back answer, and half a round trip.
    // What was sent before stood in its own queue for up to 16 ms.
    assert!(took < 120_000, "{took} us");
}

// Who goes first.

/// Pictures of `bytes`, thirty a second, from `host` between two times.
fn pictures(w: &mut World, host: usize, from: u64, to: u64, bytes: u64) -> Vec<usize> {
    (0..(to - from) * 30 / SEC)
        .map(|n| w.send(host, from + n * SEC / 30, bytes, 1))
        .collect()
}

/// How long pictures were on their way, milliseconds: 19 in 20 no longer than
/// the first number, none longer than the second. All of them came.
fn waits(w: &World, host: usize, pictures: &[usize]) -> (f64, f64) {
    let mut all: Vec<f64> = pictures
        .iter()
        .map(|n| {
            let job = &w.hosts[host].jobs[*n];
            let got = &w.hosts[host ^ 1].got[&job.id.unwrap()];
            (got.ended_us.unwrap() - job.at_us) as f64 / 1e3
        })
        .collect();
    all.sort_by(f64::total_cmp);
    (all[all.len() * 19 / 20], all[all.len() - 1])
}

const FILE: u64 = u64::MAX >> 8;

/// A call and a file on two links that share the sender's uplink, or the
/// receiver's downlink, and nothing else: the file makes room for the
/// pictures, takes what they leave, and has it all when the call is over.
#[test]
fn a_file_makes_room_for_a_call_on_another_link() {
    // Alone a picture takes 23, 63 and 32 ms.
    for (mbit, rtt_ms, bytes, usual, longest) in [
        (100.0, 20.0, 160_000, 60.0, 250.0),
        (100.0, 100.0, 160_000, 90.0, 900.0),
        (20.0, 40.0, 30_000, 60.0, 200.0),
    ] {
        for node in [vec![0, 1, 0, 2], vec![0, 1, 2, 1]] {
            let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
            let mut w = World::new(both(way), 2, Config::default(), 3);
            w.node = node;
            w.send(2, 0, FILE, 3);
            // The first pictures find the path full; later ones do not.
            let first = pictures(&mut w, 0, 2 * SEC, 4 * SEC, bytes);
            let rest = pictures(&mut w, 0, 4 * SEC, 12 * SEC, bytes);
            w.run_until_us(4 * SEC);
            let read = [w.hosts[1].read, w.hosts[3].read];
            w.run_until_us(12 * SEC);
            let read = [w.hosts[1].read - read[0], w.hosts[3].read - read[1]];
            w.run_until_us(13 * SEC);
            let name = std::format!("{mbit} Mbit/s, {rtt_ms} ms, nodes {:?}", w.node);
            let start = waits(&w, 0, &first);
            assert!(start.1 < longest, "{name}: {start:?} ms to begin with");
            let took = waits(&w, 0, &rest);
            assert!(took.0 < usual, "{name}: {took:?} ms");
            let used = (read[0] + read[1]) as f64 / 8.0 / way.rate;
            assert!(used > 0.7, "{name}: {used} used, {read:?}");
            // Five seconds after the last picture the file may be sure, and
            // then a few round trips do.
            let read = w.hosts[3].read;
            w.run_until_us(19 * SEC);
            let before = w.hosts[3].read;
            assert!(before > read);
            w.run_until_us(22 * SEC);
            let share = (w.hosts[3].read - before) as f64 / 3.0 / way.rate;
            assert!(share > 0.9, "{name}: {share} after the call");
        }
    }
}

/// The same with twelve viewers, whose pictures take four fifths of the
/// uplink, all of them at the same time.
#[test]
fn a_file_makes_room_for_a_call_with_many_viewers() {
    let way = Way::new(100.0, 10.0, 500.0);
    let bytes = (way.rate * 0.8 / 12.0 / 30.0) as u64;
    for file in [false, true] {
        let mut w = World::new(both(way), 13, Config::default(), 3);
        w.node = (0..26).map(|h| if h % 2 == 0 { 0 } else { h }).collect();
        if file {
            w.send(24, 0, FILE, 3);
        }
        let sent: Vec<_> = (0..12)
            .map(|v| pictures(&mut w, 2 * v, 2 * SEC, 8 * SEC, bytes))
            .collect();
        w.run_until_us(9 * SEC);
        for (v, sent) in sent.iter().enumerate() {
            // All twelve of a moment take 37 ms at the path's rate.
            let took = waits(&w, 2 * v, sent);
            assert!(took.0 < 65.0, "viewer {v}, file {file}: {took:?} ms");
            assert!(took.1 < 150.0, "viewer {v}, file {file}: {took:?} ms");
        }
    }
}

/// A word on another link now and then goes at once, and is no reason for a file
/// to hold back. It has not waited since the last one, when its session had a turn.
#[test]
fn a_word_now_and_then_costs_a_file_nothing() {
    let way = Way::new(100.0, 10.0, 200.0);
    let mut w = World::new(both(way), 2, Config::default(), 3);
    w.node = vec![0, 1, 0, 3];
    w.send(0, 0, FILE, 3);
    for n in 0..20 {
        w.send(2, 3 * SEC + n * 200_000, 1_000, 1);
    }
    w.run_until_us(3 * SEC);
    let before = w.hosts[1].read;
    w.run_until_us(7 * SEC);
    let share = (w.hosts[1].read - before) as f64 / 4.0 / way.rate;
    assert!(share > 0.93, "{share}");
}

/// A call begins while a file on another link is still finding out what the
/// path carries. It halves what it has found so far, as it would later.
#[test]
fn a_file_that_has_just_begun_makes_room_too() {
    for (mbit, rtt_ms) in [(100.0, 20.0), (1000.0, 10.0)] {
        let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
        let mut w = World::new(both(way), 2, Config::default(), 3);
        w.node = vec![0, 1, 0, 2];
        w.wake(0, 0);
        w.send(2, SEC, FILE, 3);
        let from = SEC + 3 * (rtt_ms * 1e3) as u64;
        let bytes = (way.rate * 0.5 / 30.0) as u64;
        let sent = pictures(&mut w, 0, from, from + 2 * SEC, bytes);
        w.run_until_us(from + 3 * SEC);
        let took = waits(&w, 0, &sent);
        assert!(took.1 < 110.0, "{mbit} Mbit/s, {rtt_ms} ms: {took:?} ms");
    }
}

/// A call of which all goes through one line, and nothing else through it:
/// what one viewer gets from many, each on a link of its own, or what one
/// sends to many.
#[derive(Debug, Clone, Copy)]
struct Crowd {
    up: bool,
    /// The one looked at sends a coarse picture (14 % of the line) at priority
    /// 0 and a fine one at 2, on one link or on two.
    joined: bool,
    /// So many others send small ones (35 % together) at priority 1.
    others: usize,
    /// How much of the line all pictures take.
    load: f64,
    /// Beside a file at priority 3.
    file: bool,
}

/// How pictures of one kind fared: how long 19 in 20 took and the longest,
/// milliseconds, and how many in a hundred were given up.
type Fared = (f64, f64, f64);

/// How the coarse picture, the small ones and the fine one fare, all of which
/// are worth nothing after 250 ms, and what the file gets of the line in a
/// hundred.
fn crowd(way: Way, crowd: Crowd, seed: u64) -> ([Fared; 3], f64) {
    let pairs = crowd.others + 3;
    let mut w = World::new(both(way), pairs, Config::default(), seed);
    let shared = usize::from(!crowd.up);
    w.node = (0..2 * pairs)
        .map(|h| if h % 2 == shared { shared } else { h })
        .collect();
    let layer = |w: &mut World, pair: usize, share: f64, priority: u8| {
        let from = SEC + (w.random() * 33_000.0) as u64;
        let sent = pictures(
            w,
            2 * pair,
            from,
            from + 9 * SEC,
            (way.rate * share / 30.0) as u64,
        );
        for n in &sent {
            let job = &mut w.hosts[2 * pair].jobs[*n];
            job.priority = priority;
            job.group = Some(u64::from(priority));
            job.within_us = Some(250_000);
        }
        (2 * pair, sent)
    };
    let (own, last) = (pairs - 2, pairs - 1);
    if crowd.file {
        w.send(2 * last, 0, FILE, 3);
    }
    let coarse = layer(&mut w, 0, 0.14, 0);
    let fine = if crowd.joined { 0 } else { own };
    let fine = layer(&mut w, fine, crowd.load - 0.49, 2);
    let small = 0.35 / crowd.others as f64;
    let small: Vec<_> = (1..=crowd.others)
        .map(|pair| layer(&mut w, pair, small, 1))
        .collect();
    w.run_until_us(4 * SEC);
    let read = w.hosts[2 * last + 1].read;
    w.run_until_us(10 * SEC);
    let file = (w.hosts[2 * last + 1].read - read) as f64 / 6.0 / way.rate;
    w.run_until_us(11 * SEC);
    // After two seconds, in which all find their place.
    let fared = |all: &[(usize, Vec<usize>)]| {
        let jobs = all
            .iter()
            .flat_map(|(h, sent)| sent[60..].iter().map(|n| (*h, *n)));
        let took: Vec<Option<f64>> = jobs
            .map(|(h, n)| {
                let job = &w.hosts[h].jobs[n];
                let got = w.hosts[h ^ 1].got.get(&job.id?)?;
                Some((got.ended_us? - job.at_us) as f64 / 1e3)
            })
            .collect();
        let mut came: Vec<f64> = took.iter().flatten().copied().collect();
        came.sort_by(f64::total_cmp);
        let at = |n: usize| came.get(n).copied().unwrap_or(f64::INFINITY);
        let lost = (took.len() - came.len()) as f64 / took.len() as f64;
        (
            at(came.len() * 19 / 20),
            at(came.len().saturating_sub(1)),
            100.0 * lost,
        )
    };
    let fares = [fared(&[coarse]), fared(&small), fared(&[fine])];
    (fares, 100.0 * file)
}

/// The fine picture is short of its line and a file is about, that could make
/// room. It takes from the file what that has, and leaves the small pictures
/// of the others alone, which are more important, however much it lacks.
#[test]
fn who_is_short_takes_only_from_lesser_ones() {
    let way = Way::new(20.0, 20.0, 300.0);
    for (up, load) in [(false, 0.9), (false, 1.2), (true, 1.2)] {
        let all = Crowd {
            up,
            joined: true,
            others: 7,
            load,
            file: true,
        };
        let ([coarse, small, _], _) = crowd(way, all, 1);
        for fared in [coarse, small] {
            assert!(fared.1 < 90.0, "up {up}, load {load}: {fared:?}");
            assert_eq!(fared.2, 0.0, "up {up}, load {load}: {fared:?}");
        }
    }
}

/// Where there is room for all pictures, the fine one has its share as well,
/// and a file most of what is left.
#[test]
fn what_is_least_important_of_a_call_has_its_share() {
    for (mbit, rtt_ms) in [(5.0, 60.0), (20.0, 40.0)] {
        let way = Way::new(mbit, rtt_ms / 2.0, 300.0);
        for file in [true, false] {
            let all = Crowd {
                up: false,
                joined: file,
                others: 7,
                load: 0.75,
                file,
            };
            let ([.., fine], share) = crowd(way, all, 1);
            let name = std::format!("{mbit} Mbit/s, file {file}");
            assert!(fine.0 < 90.0 && fine.2 == 0.0, "{name}: {fine:?}");
            assert!(!file || share > 10.0, "{name}: {share} %");
        }
    }
}

/// All pictures fit on the line, if only just, and none of them waits long:
/// not on a thin line, and not beside a file, whichever way the call goes.
#[test]
fn a_call_that_fits_is_in_time() {
    let thin = Way::new(5.0, 30.0, 300.0);
    let quick = Way::new(200.0, 10.0, 100.0);
    for (way, up, others, load, file) in [
        (thin, false, 7, 0.75, false),
        (thin, false, 2, 0.75, true),
        (quick, true, 2, 0.9, true),
    ] {
        let all = Crowd {
            up,
            joined: true,
            others,
            load,
            file,
        };
        // A file that tries whether there is room again makes some of them take
        // 100 ms or more, in one run in ten.
        let runs = [1, 2, 3, 4].map(|seed| crowd(way, all, seed).0[2]);
        let mean = |of: fn(&Fared) -> f64| runs.iter().map(of).sum::<f64>() / 4.0;
        let (most, longest) = (mean(|run| run.0), mean(|run| run.1));
        assert!(most < 90.0 && longest < 130.0, "{all:?}: {runs:?}");
        assert!(runs.iter().all(|run| run.2 == 0.0), "{all:?}: {runs:?}");
    }
}

/// More pictures than the line takes. One that cannot get out in time is not
/// begun, and most of the others do.
#[test]
fn a_picture_that_would_be_late_makes_no_other_late() {
    for (mbit, rtt_ms, up, joined) in [
        (5.0, 30.0, false, true),
        (5.0, 60.0, true, true),
        (20.0, 30.0, false, false),
        (200.0, 30.0, false, false),
    ] {
        let way = Way::new(mbit, rtt_ms / 2.0, 300.0);
        let all = Crowd {
            up,
            joined,
            others: 7,
            load: 1.2,
            file: false,
        };
        let ([.., fine], _) = crowd(way, all, 1);
        assert!(fine.2 < 50.0, "{mbit} Mbit/s, {rtt_ms} ms: {fine:?}");
    }
}

/// A radio that is away for a third of a second makes most pictures of that
/// time late, and no others: that the rate is low when it is back does not say
/// that those which wait would be.
#[test]
fn after_an_outage_pictures_are_in_time_again() {
    for mbit in [5.0, 20.0, 200.0] {
        let way = Way::new(mbit, 15.0, 300.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        let bytes = (way.rate * 0.5 / 30.0) as u64;
        let sent = pictures(&mut w, 0, SEC, 8 * SEC, bytes);
        for n in &sent {
            let job = &mut w.hosts[0].jobs[*n];
            job.group = Some(1);
            job.within_us = Some(250_000);
        }
        for outage in [2 * SEC, 4 * SEC, 6 * SEC] {
            w.run_until_us(outage);
            w.hold_up(0, 350_000);
            w.run_until_us(outage + 2 * SEC);
            let of = |from: u64, to: u64| {
                let asked = |n: &usize| w.hosts[0].jobs[*n].at_us;
                let all = sent.iter().copied();
                all.filter(move |n| (outage + from..outage + to).contains(&asked(n)))
            };
            let came = |n: &usize| {
                let id = w.hosts[0].jobs[*n].id.unwrap();
                let got = w.hosts[1].got.get(&id);
                got.is_some_and(|got| got.ended_us.is_some())
            };
            let late = of(0, 600_000).filter(|n| !came(n)).count();
            assert!(late <= 6, "{mbit} Mbit/s: {late} late");
            // Those that waited are through a third of a second after it.
            let after: Vec<usize> = of(700_000, 3 * SEC / 2).collect();
            let took = waits(&w, 0, &after);
            assert!(took.1 < 60.0, "{mbit} Mbit/s: {took:?} ms");
        }
    }
}

/// How the parts of a call fare that share a line, beside a file and without.
#[test]
#[ignore = "a measurement"]
fn how_a_crowd_fares() {
    const SEEDS: u64 = 4;
    let ways = [
        (5.0, 60.0, 300.0),
        (20.0, 40.0, 300.0),
        (50.0, 30.0, 100.0),
        (200.0, 20.0, 100.0),
    ];
    let mut cases = Vec::new();
    for up in [false, true] {
        for way in ways {
            for load in [0.75, 0.9, 1.2] {
                for file in [true, false] {
                    for (joined, others) in [(true, 7), (false, 7), (true, 2)] {
                        let all = Crowd {
                            up,
                            joined,
                            others,
                            load,
                            file,
                        };
                        cases.push((way, all));
                    }
                }
            }
        }
    }
    let next = core::sync::atomic::AtomicUsize::new(0);
    let done = std::sync::Mutex::new(std::vec![None; cases.len()]);
    std::thread::scope(|scope| {
        for _ in 0..3 {
            scope.spawn(|| loop {
                let n = next.fetch_add(1, core::sync::atomic::Ordering::Relaxed);
                let Some(((mbit, rtt_ms, buffer), all)) = cases.get(n).copied() else {
                    break;
                };
                let way = Way::new(mbit, rtt_ms / 2.0, buffer);
                let mut sum = ([(0.0f64, 0.0f64, 0.0f64); 3], 0.0);
                for seed in 1..=SEEDS {
                    let (fares, file) = crowd(way, all, seed);
                    sum.1 += file / SEEDS as f64;
                    for (sum, one) in sum.0.iter_mut().zip(fares) {
                        sum.0 = sum.0.max(one.0);
                        sum.1 = sum.1.max(one.1);
                        sum.2 += one.2 / SEEDS as f64;
                    }
                }
                done.lock().unwrap()[n] = Some(sum);
            });
        }
    });
    std::println!("coarse, small, fine: 19 in 20 / the longest, ms, given up; the file's share");
    for ((way, all), sum) in cases.iter().zip(done.into_inner().unwrap()) {
        let (fares, file) = sum.unwrap();
        std::print!(
            "{} {:3} Mbit/s load {:4} {} {} others:",
            if all.up { "up  " } else { "down" },
            way.0,
            all.load,
            if all.joined { "one link " } else { "two links" },
            all.others,
        );
        for (usual, longest, lost) in fares {
            std::print!("{usual:5.0}/{longest:3.0} {lost:4.1} %");
        }
        match all.file {
            true => std::println!("  file {file:4.1} %"),
            false => std::println!(),
        }
    }
}

/// The first node sends sound, on some other link of its own.
fn speak(w: &mut World) {
    let mut own = Traffic::default();
    own.sends.add(0, false);
    w.meet(0, own);
}

/// Somebody begins to speak. Sound wants a short queue and no share of the
/// path, so the pictures beside it need not make room for it.
#[test]
fn who_speaks_takes_nothing_from_the_pictures() {
    let way = Way::new(100.0, 20.0, 500.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    let bytes = (way.rate * 0.7 / 30.0) as u64;
    let sent = pictures(&mut w, 0, 0, 5 * SEC, bytes);
    w.run_until_us(3 * SEC);
    speak(&mut w);
    w.run_until_us(6 * SEC);
    // One takes 23 ms to send and 20 on its way.
    let took = waits(&w, 0, &sent[60..]);
    assert!(took.1 < 50.0, "{took:?} ms");
}

/// A file that begins beside a call on another link sends a few packets, and
/// more only when it has heard of them. The 32 that it sends when it is alone
/// would hold up a picture for a fifth of a second.
#[test]
fn a_file_that_begins_beside_a_call_sends_little_at_first() {
    let way = Way::new(20.0, 2.5, 500.0);
    let mut w = World::new(both(way), 2, Config::default(), 3);
    w.node = vec![0, 1, 0, 2];
    w.cut_packets(16_000);
    let bytes = (way.rate * 0.6 / 30.0) as u64;
    let sent = pictures(&mut w, 0, 0, 4 * SEC, bytes);
    w.send(2, 2 * SEC + 10_000, FILE, 3);
    w.run_until_us(5 * SEC);
    let took = waits(&w, 0, &sent[60..]);
    assert!(took.1 < 120.0, "{took:?} ms");
}

/// A TCP connection has ten segments on their way in its first round trip, and
/// twice as many in each that follows if there is enough to send. What waits for
/// that in the sender's kernel looks like the queue of a full path. The file
/// goes on doubling all the same, and is as fast as the path when the connection
/// is. Who speaks on another link of the node hardly waits for it.
#[test]
fn a_file_is_soon_up_to_speed_over_tcp() {
    for (segments, speaks) in [
        (10.0, false),
        (10.0, true),
        (4_000.0, false),
        (4_000.0, true),
    ] {
        let way = Way::new(400.0, 40.0, 40.0);
        let mut w = World::new(both(way), 2, Config::default(), 3);
        w.node = vec![0, 1, 0, 2];
        w.over_tcp(segments, false);
        let words: Vec<_> = (0..300)
            .filter(|_| speaks)
            .map(|n| w.send(0, n * 10_000, 200, 0))
            .collect();
        w.send(2, SEC, FILE, 5);
        let share = left_for_a_file(&mut w, 2 * SEC, 3 * SEC, 0.0);
        assert!(share > 0.7, "{segments} segments, speaks {speaks}: {share}");
        w.run_until_us(3 * SEC + SEC / 4);
        if speaks {
            let took = waits(&w, 0, &words);
            // 40 ms on the way. As much stands in the path's buffer when it is full.
            assert!(took.1 < 75.0, "{segments} segments: {took:?} ms");
        }
    }
}

/// What a file beside a call tries in vain when it looks for more is no more
/// than what it may leave in the queue.
#[test]
fn a_file_beside_a_call_tries_little_more() {
    for (rtt_ms, alone) in [(40.0, 28.0), (100.0, 58.0)] {
        let way = Way::new(20.0, rtt_ms / 2.0, 500.0);
        let mut w = World::new(both(way), 2, Config::default(), 3);
        w.node = vec![0, 1, 0, 2];
        w.send(2, 0, FILE, 3);
        pictures(&mut w, 0, 3 * SEC, 4 * SEC, 20_000);
        let sent = pictures(&mut w, 0, 4 * SEC, 13 * SEC, 20_000);
        w.run_until_us(14 * SEC);
        let took = waits(&w, 0, &sent);
        assert!(took.0 < alone + 14.0, "{rtt_ms} ms: {took:?} ms");
    }
}

/// Once a call is over, the file does not feel its way up from what the call
/// had left. Of the path it knows nothing any more, and starts over. So it
/// does if only the camera was switched off, though it takes longer then: the
/// queue it may keep beside sound is short.
#[test]
fn a_file_starts_over_after_a_call() {
    for (speaks, least) in [(false, 0.85), (true, 0.85)] {
        let way = Way::new(100.0, 50.0, 500.0);
        let mut w = World::new(both(way), 2, Config::default(), 3);
        w.node = vec![0, 1, 0, 2];
        w.send(2, 0, FILE, 3);
        pictures(&mut w, 0, SEC, 6 * SEC, (way.rate * 0.5 / 30.0) as u64);
        for second in (0..12).filter(|_| speaks) {
            w.run_until_us(second * SEC);
            speak(&mut w);
        }
        // It is sure after four seconds.
        let share = left_for_a_file(&mut w, 11 * SEC + SEC / 2, 13 * SEC, 0.0);
        assert!(share > least, "{share} of the path, speaks: {speaks}");
    }
}

/// Sound alone wants a short queue and no share. A file beside it keeps the
/// path full all the same.
#[test]
fn a_file_beside_sound_fills_the_path() {
    let way = Way::new(20.0, 20.0, 300.0);
    let mut w = World::new(both(way), 2, Config::default(), 3);
    w.node = vec![0, 1, 0, 2];
    w.send(2, 0, FILE, 3);
    let mut least = f64::INFINITY;
    for second in 0..12 {
        w.run_until_us(second * SEC);
        speak(&mut w);
        if second >= 3 {
            let share = left_for_a_file(&mut w, second * SEC, (second + 1) * SEC, 0.0);
            least = least.min(share);
        }
    }
    assert!(least > 0.9, "{least} of the path");
}

/// A call begins beside a screen share that has only little to send, and much
/// three seconds later. It takes neither the call's queue nor the little it
/// sent itself for all that the path can carry: its pictures wait for one of
/// the call's now and then, and the first large ones for a round trip more.
#[test]
fn a_screen_that_shows_much_at_last_is_in_time() {
    // Line, how much of it the screen takes at first and later, and the call.
    for (mbit, rtt_ms, buffer, little, much, call) in [
        (5.0, 60.0, 300.0, 0.05, 0.5, 0.3),
        (5.0, 60.0, 300.0, 0.02, 0.4, 0.4),
        (20.0, 40.0, 300.0, 0.05, 0.5, 0.3),
        (50.0, 30.0, 100.0, 0.02, 0.4, 0.4),
    ] {
        let way = Way::new(mbit, rtt_ms / 2.0, buffer);
        let of = |share: f64| (way.rate * share / 30.0) as u64;
        for seed in 1..=4 {
            let mut w = World::new(both(way), 2, Config::default(), seed);
            w.node = vec![0, 1, 0, 2];
            let mut screen = pictures(&mut w, 2, 0, 6 * SEC, of(little));
            screen.extend(pictures(&mut w, 2, 6 * SEC, 10 * SEC, of(much)));
            for n in &screen {
                let job = &mut w.hosts[2].jobs[*n];
                (job.priority, job.group) = (2, Some(2));
            }
            let from = 3 * SEC + (w.random() * 33_000.0) as u64;
            pictures(&mut w, 0, from, from + 7 * SEC, of(call));
            w.run_until_us(14 * SEC);
            for sent in [&screen[90..180], &screen[180..]] {
                let took = waits(&w, 2, sent);
                let more = (took.0 - rtt_ms / 2.0, took.1 - rtt_ms / 2.0);
                let name = std::format!("{mbit} Mbit/s, {little} to {much}, seed {seed}");
                assert!(more.0 < 45.0 && more.1 < 90.0, "{name}: {took:?} ms");
            }
        }
    }
}

/// What the file of a node gets of what a call on another of its links leaves,
/// between two times. Everything waits at the node's own uplink.
fn left_for_a_file(w: &mut World, from: u64, to: u64, call: f64) -> f64 {
    w.run_until_us(from);
    let before = w.hosts[3].read;
    w.run_until_us(to);
    let took = (w.hosts[3].read - before) as f64 / ((to - from) as f64 / 1e6);
    took / (w.ways[0].rate * (1.0 - call))
}

/// A call takes all there is for a while, and then less. The file, which had
/// nothing but a packet now and then, is back soon: at an uplink where first
/// come is first served, and at one that sends what is important first.
#[test]
fn a_file_is_back_soon_when_a_call_takes_less() {
    for (mbit, rtt_ms) in [(20.0, 1.0), (20.0, 20.0), (100.0, 20.0), (100.0, 60.0)] {
        for (packet, ranked) in [(PACKET, false), (PACKET, true), (16_000, true)] {
            let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
            let mut w = World::new(both(way), 2, Config::default(), 3);
            w.node = vec![0, 1, 0, 2];
            w.ranked = ranked;
            w.cut_packets(packet);
            w.send(2, 0, FILE, 3);
            pictures(&mut w, 0, 2 * SEC, 5 * SEC, (way.rate * 1.1 / 30.0) as u64);
            pictures(&mut w, 0, 5 * SEC, 12 * SEC, (way.rate * 0.4 / 30.0) as u64);
            let share = left_for_a_file(&mut w, 7 * SEC, 9 * SEC, 0.4);
            let name = std::format!("{mbit} Mbit/s, {rtt_ms} ms, packets of {packet}, {ranked}");
            assert!(share > 0.7, "{name}: {share} of what is left");
        }
    }
}

/// Where a node knows what its uplink takes and sends the most important
/// first, pictures take no longer than alone, and a file for somebody else
/// still gets all they leave, however little that is.
#[test]
fn an_uplink_by_priority_keeps_pictures_on_time() {
    for (mbit, rtt_ms) in [(20.0, 1.0), (20.0, 60.0), (100.0, 20.0), (1000.0, 10.0)] {
        for packet in [PACKET, 16_000] {
            for load in [0.2, 0.7] {
                let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
                let mut w = World::new(both(way), 2, Config::default(), 3);
                w.node = vec![0, 1, 0, 2];
                w.ranked = true;
                w.cut_packets(packet);
                w.send(2, 0, FILE, 3);
                let bytes = (way.rate * load / 30.0) as u64;
                pictures(&mut w, 0, SEC, 3 * SEC, bytes);
                let sent = pictures(&mut w, 0, 3 * SEC, 6 * SEC, bytes);
                let share = left_for_a_file(&mut w, 3 * SEC, 6 * SEC, load);
                w.run_until_us(7 * SEC);
                let name = std::format!("{mbit} Mbit/s, {rtt_ms} ms, packets of {packet}, {load}");
                assert!(share > 0.93, "{name}: {share} of what is left");
                let alone = (load / 30.0 * 1e3) + rtt_ms / 2.0;
                let one = packet as f64 / way.rate * 1e3;
                let took = waits(&w, 0, &sent);
                assert!(
                    took.1 < alone + one + 2.0,
                    "{name}: {took:?} ms for {alone}"
                );
            }
        }
    }
}

/// On a slow path a large packet takes longer than a small one, which is no
/// queue; and small ones alone show when a queue is gone.
#[test]
fn the_size_of_a_packet_is_no_queue() {
    let mut w = World::new(both(Way::new(20.0, 10.0, 500.0)), 1, Config::default(), 3);
    w.cut_packets(16_000);
    // One full packet and a small one, or a small one alone: a packet has two
    // milliseconds here, 5 KB.
    for n in 0..200 {
        w.send(0, n * 20_000, if n % 2 == 0 { 100 } else { 6_000 }, 1);
    }
    w.run_until_us(4 * SEC);
    let queue = w.hosts[0].session.stats().queue_us;
    assert!(queue < 1_000, "{queue} us where nothing waits");
    w.send(0, 4 * SEC, 10_000_000, 1);
    w.run_until_us(7 * SEC);
    let queue = w.hosts[0].session.stats().queue_us;
    assert!(queue > 5_000, "{queue} us where a file waits");
    assert!(w.run(12 * SEC, |w| w.hosts[0].all_delivered()));
    let end = w.now_us();
    for n in 0..100 {
        w.send(0, end + n * 20_000, 100, 1);
    }
    w.run_until_us(end + 2 * SEC);
    let queue = w.hosts[0].session.stats().queue_us;
    assert!(queue < 1_000, "{queue} us after the file");
}

/// Of the pictures of one moment for many viewers each goes whole, so that
/// all but the last arrive sooner than if they took turns.
#[test]
fn pictures_for_many_go_one_after_the_other() {
    let way = Way::new(100.0, 10.0, 500.0);
    let bytes = (way.rate * 0.8 / 8.0 / 30.0) as u64;
    let mut middle = vec![];
    for group in [None, Some(1)] {
        let mut w = World::new(both(way), 8, Config::default(), 3);
        w.node = (0..16).map(|h| if h % 2 == 0 { 0 } else { h }).collect();
        w.ranked = true;
        let sent: Vec<_> = (0..8)
            .map(|v| pictures(&mut w, 2 * v, SEC, 3 * SEC, bytes))
            .collect();
        for host in &mut w.hosts {
            for job in &mut host.jobs {
                job.group = group;
            }
        }
        w.run_until_us(4 * SEC);
        let took: Vec<f64> = (0..8).map(|v| waits(&w, 2 * v, &sent[v]).0).collect();
        // All of a moment take 27 ms and half a round trip.
        assert!(took.iter().all(|ms| *ms < 39.0), "{group:?}: {took:?} ms");
        middle.push(took.iter().sum::<f64>() / 8.0);
    }
    assert!(middle[1] < middle[0] - 8.0, "{middle:?} ms");
}

/// A session's packets keep their order, so that sound takes along the
/// pictures of its link which are in the node's queue already. Those are few,
/// however many links there are whose pictures begin at one moment.
#[test]
fn sound_does_not_wait_for_the_pictures_of_its_link() {
    // A file is on its way too: for a fifth peer, or for one of those who see
    // the pictures. And the paths may take ten times as much as the uplink.
    for (mbit, rtt_ms, packet, told, file) in [
        (20.0, 30.0, PACKET, 1.0, 8),
        (100.0, 20.0, PACKET, 1.0, 8),
        (200.0, 5.0, 16_000, 0.1, 8),
        (200.0, 5.0, 16_000, 0.1, 0),
    ] {
        let way = Way::new(mbit, rtt_ms / 2.0, 200.0);
        let mut w = World::new(both(way), 5, Config::default(), 3);
        w.node = (0..10).map(|h| if h % 2 == 0 { 0 } else { h }).collect();
        (w.ranked, w.told) = (true, told);
        w.cut_packets(packet);
        w.send(file, 0, FILE, 3);
        let bytes = (way.rate * told * 0.6 / 4.0 / 30.0) as u64;
        let mut said = vec![];
        for v in 0..4 {
            pictures(&mut w, 2 * v, SEC, 5 * SEC, bytes);
            let words = (0..250).map(|n| w.send(2 * v, n * 20_000 + 7_000, 160, 0));
            said.push(words.collect::<Vec<_>>());
        }
        w.run_until_us(6 * SEC);
        for (v, words) in said.iter().enumerate() {
            let (_, longest) = waits(&w, 2 * v, &words[100..]);
            let waited = longest - rtt_ms / 2.0;
            let case = std::format!("{mbit} Mbit/s, {packet}, {file}, viewer {v}");
            // One packet that is on its way, and what its own link has there,
            // which is a packet more than there was room for at most.
            let most = if told < 1.0 { 10.0 } else { 5.0 };
            assert!(waited < most, "{case}: {waited} ms");
        }
    }
}

/// What only acknowledges goes ahead of the data that waits at the node's
/// uplink. The data it overtakes is not lost.
#[test]
fn what_its_own_answers_overtake_is_not_lost() {
    for packet in [PACKET, 16_000] {
        let mut w = World::new(both(Way::new(20.0, 5.0, 500.0)), 1, Config::default(), 3);
        w.ranked = true;
        w.cut_packets(packet);
        w.send(0, 0, 5_000_000, 2);
        w.send(1, 0, 5_000_000, 2);
        assert!(w.run(20 * SEC, |w| w.hosts.iter().all(|h| h.all_delivered())));
        for host in &w.hosts {
            let stats = host.session.stats();
            assert_eq!(stats.lost_bytes, 0, "packets of {packet}: {stats:?}");
        }
    }
}

/// Files of one priority on several links share the uplink, whoever began,
/// and nobody makes room for his equals.
#[test]
fn equals_make_no_room_for_each_other() {
    let way = Way::new(100.0, 10.0, 300.0);
    let mut w = World::new(both(way), 2, Config::default(), 5);
    w.node = vec![0, 1, 0, 2];
    w.send(0, 0, FILE, 2);
    w.send(2, SEC, FILE, 2);
    w.run_until_us(8 * SEC);
    let before = [w.hosts[1].read, w.hosts[3].read];
    w.run_until_us(20 * SEC);
    let share = |i: usize| (w.hosts[2 * i + 1].read - before[i]) as f64 / 12.0 / way.rate;
    let shares = [share(0), share(1)];
    assert!(shares[0] + shares[1] > 0.95, "{shares:?}");
    assert!(shares[0].min(shares[1]) > 0.25, "{shares:?}");
}

/// Who uploads on a line that is slow one way still downloads at full speed,
/// and the other way round: neither waits for the other's queue, and the
/// answers to the download leave the upload its room.
#[test]
fn up_and_down_do_not_hold_each_other_up() {
    // What a link, its token and UDP put around a plaintext, about.
    const HEADERS: usize = 110;
    for (down, up, rtt_ms) in [
        (100.0, 5.0, 40.0),
        (100.0, 10.0, 20.0),
        (500.0, 20.0, 10.0),
        (50.0, 50.0, 40.0),
        (250.0, 25.0, 100.0),
    ] {
        let ways = [
            Way::new(up, rtt_ms / 2.0, 500.0),
            Way::new(down, rtt_ms / 2.0, 500.0),
        ];
        let mut w = World::new(ways, 1, Config::default(), 3);
        w.headers = HEADERS;
        w.send(0, 0, FILE, 2);
        w.send(1, 0, FILE, 2);
        w.run_until_us(3 * SEC);
        let before = [w.hosts[1].read, w.hosts[0].read];
        w.run_until_us(8 * SEC);
        let after = [w.hosts[1].read, w.hosts[0].read];
        let whole = 5.0 * PACKET as f64 / (PACKET + HEADERS) as f64;
        let share = |i: usize| (after[i] - before[i]) as f64 / whole / ways[i].rate;
        let shares = [share(0), share(1)];
        let name = std::format!("{down} down, {up} up, {rtt_ms} ms");
        assert!(shares[0] > 0.9, "{name}: {shares:?}");
        assert!(shares[1] > 0.9, "{name}: {shares:?}");
        for way in 0..2 {
            let queue = w.queue_ms(way, 3 * SEC, 0.95);
            assert!(queue < 70.0, "{name}: queue {queue} ms on way {way}");
        }
    }
}

/// The ends tell each other when packets arrived, each by a clock of its own.
/// One that is hours ahead, or gains a tenth of a millisecond every second,
/// looks like no queue and hides none.
#[test]
fn clocks_need_not_agree() {
    for rate in [1.0, 1.0001, 0.9999] {
        let way = Way::new(100.0, 10.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.hosts[1].ahead_us = 20_000 * SEC;
        w.hosts[1].clock_rate = rate;
        let share = share(&mut w, 5 * SEC, 25 * SEC);
        let queue = w.queue_ms(0, 5 * SEC, 0.95);
        assert!(share > 0.95, "rate {rate}: {share}");
        assert!(queue < 40.0, "rate {rate}: queue {queue} ms");
    }
}

/// One end sleeps, and a clock that stood still meanwhile is a minute behind
/// the other: that is no queue of a minute.
#[test]
fn a_clock_that_jumps_is_no_queue() {
    for sleeper in 0..2 {
        let way = Way::new(100.0, 10.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.send(0, 0, FILE, 1);
        w.run_until_us(3 * SEC);
        w.hosts[1 - sleeper].ahead_us += 60 * SEC;
        w.run_until_us(3 * SEC + SEC / 2);
        let before = w.hosts[1].read;
        w.run_until_us(5 * SEC);
        let share = (w.hosts[1].read - before) as f64 / 1.5 / way.rate;
        assert!(share > 0.9, "end {sleeper} slept: {share}");
        let queue = w.queue_ms(0, 3 * SEC + SEC / 2, 0.95);
        assert!(queue < 40.0, "end {sleeper} slept: queue {queue} ms");
    }
}

/// A call elsewhere, that shares nothing with a file: the file cannot know,
/// and keeps its queue short, but still fills its path.
#[test]
fn making_room_for_nobody_costs_little() {
    for (mbit, rtt_ms) in [(20.0, 40.0), (100.0, 20.0), (100.0, 100.0), (1000.0, 4.0)] {
        let way = Way::new(mbit, rtt_ms / 2.0, 500.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.send(0, 0, FILE, 3);
        let mut call = Traffic::default();
        call.sends.add(1, false);
        let mut read = 0;
        for n in 0..100 {
            w.meet(0, call);
            w.run_until_us(n * SEC / 10);
            if n == 40 {
                read = w.hosts[1].read;
            }
        }
        let share = (w.hosts[1].read - read) as f64 / 5.9 / way.rate;
        assert!(share > 0.85, "{mbit} Mbit/s, {rtt_ms} ms: {share}");
    }
}

/// A peer of the first version takes a packet with a frame that it does not
/// know for no packet at all. It is sent none.
#[test]
fn an_older_peer_is_told_only_what_it_knows() {
    for version in [1, 2] {
        let mut s = Session::new(true, Config::default(), PACKET, 1);
        let id = s.open(1, 0).unwrap();
        s.write(id, vec![5; 100_000]);
        let hello = |w: &mut Writer<'_>| {
            w.control(&Frame::Hello {
                version,
                max_data: 1 << 20,
                max_stream_data: 1 << 20,
                max_streams: 64,
            });
        };
        s.handle(packet(1, 0, hello), 10);
        let mut other = Flows::default();
        other.add(0, false);
        s.set_company(Traffic {
            sends: other,
            gets: other,
            ..Traffic::default()
        });
        let mut news = 0;
        let mut buf = [0u8; PACKET];
        for number in 1..200 {
            let now = 10 + number * 1000;
            // Stream data, so that there is something to answer and to tell.
            let data = |w: &mut Writer<'_>| w.stream(1, number - 1, 1, false, |out| out.fill(0));
            s.handle(packet(1, number, data), now);
            while let Some(Packet { len, .. }) = s.poll(now, &mut buf) {
                let (_, _, mut reader) = Reader::new(&buf[..len]).unwrap();
                while let Some(frame) = reader.frame() {
                    let new = matches!(frame, Frame::Traffic { .. } | Frame::Arrived { .. });
                    news += usize::from(new);
                }
            }
        }
        assert_eq!(news > 0, version > 1, "version {version}: {news}");
        assert_eq!(s.failure(), None);
    }
}

/// The pictures of a camera that all wait for the path go one after another
/// if they are a group, and each is through as early as can be. Taking turns,
/// all would be late. A stream beside them gets its half either way.
#[test]
fn of_a_group_the_oldest_goes_first() {
    // 125 ms for each picture.
    let way = Way::new(20.0, 10.0, 100.0);
    for group in [None, Some(7)] {
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.send(0, 0, 1_500_000, 2);
        w.run_until_us(SEC);
        let sent: Vec<_> = (0..4)
            .map(|n| w.send(0, SEC + n * 1000, 312_500, 1))
            .collect();
        for n in &sent {
            w.hosts[0].jobs[*n].group = group;
        }
        let beside = w.send(0, SEC, 1_250_000, 1);
        assert!(w.run(4 * SEC, |w| w.hosts[0].all_delivered()));
        let took = |n: usize| (w.hosts[0].jobs[n].delivered_us.unwrap() - SEC) as f64 / 1e3;
        let took_all: Vec<f64> = sent.iter().map(|n| took(*n)).collect();
        // Behind one another they get every other packet, side by side each
        // every fifth.
        for (n, took) in took_all.iter().enumerate() {
            let expected = match group {
                Some(_) => 250.0 * (n + 1) as f64,
                None => 625.0,
            };
            let off = took - expected;
            assert!((-20.0..150.0).contains(&off), "{group:?}: {took_all:?}");
        }
        assert!(took(beside) < 1200.0, "{group:?}: {}", took(beside));
    }
}

/// More files on the link of a call than the session takes from their writers
/// at once. They do not keep the pictures from theirs.
#[test]
fn files_do_not_keep_pictures_from_their_writer() {
    let way = Way::new(100.0, 20.0, 200.0);
    for files in [1, 12] {
        let mut w = World::new(both(way), 1, Config::default(), 3);
        for _ in 0..files {
            w.send(0, 0, FILE, 3);
        }
        let sent = pictures(&mut w, 0, 2 * SEC, 4 * SEC, 80_000);
        w.run_until_us(5 * SEC);
        let took = waits(&w, 0, &sent);
        assert!(took.1 < 80.0, "{files} files: {took:?} ms");
    }
}

/// More pictures wait than the session takes from their writers. Those behind
/// do not keep the first one's bytes out.
#[test]
fn of_a_group_the_oldest_is_taken_from_its_writer_first() {
    let way = Way::new(200.0, 10.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 40_000_000, 2);
    w.run_until_us(SEC);
    // Each takes the path for a fifth longer than until the next one comes.
    let bytes = (way.rate * 0.04) as u64;
    let sent: Vec<_> = (0..60)
        .map(|n| w.send(0, SEC + n * 33_333, bytes, 1))
        .collect();
    for n in &sent {
        w.hosts[0].jobs[*n].group = Some(7);
    }
    assert!(w.run(9 * SEC, |w| w.hosts[0].all_delivered()));
    let took = |n: &usize| (w.hosts[0].jobs[*n].delivered_us.unwrap() - SEC) as f64 / 1e3;
    let took: Vec<f64> = sent.iter().map(took).collect();
    let apart: Vec<f64> = took.windows(2).map(|two| two[1] - two[0]).collect();
    assert!(
        apart.iter().all(|ms| (30.0..70.0).contains(ms)),
        "{apart:.0?}"
    );
}

/// A stream can be given another priority on its way: who speaks is seen
/// first, whoever was before.
#[test]
fn a_stream_can_change_its_priority() {
    let way = Way::new(50.0, 10.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, FILE, 1);
    w.send(0, 0, FILE, 2);
    let got = |w: &World| [0u64, 2].map(|id| w.hosts[1].got.get(&id).map_or(0, |g| g.bytes));
    w.run_until_us(2 * SEC);
    let before = got(&w);
    assert!(before[0] > 20 * before[1], "{before:?}");
    w.hosts[0].session.set_priority(2, 0);
    w.wake(0, 0);
    w.run_until_us(2 * SEC + 100_000);
    let before = got(&w);
    w.run_until_us(3 * SEC);
    let after = got(&w);
    let share = |i: usize| (after[i] - before[i]) as f64 / 0.9 / way.rate;
    assert!(share(1) > 0.9, "{} and {}", share(0), share(1));
}

/// A stream that has not arrived in time takes no more of the path, and both
/// ends know.
#[test]
fn a_late_stream_is_given_up() {
    let way = Way::new(20.0, 20.0, 200.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, 500_000, 1);
    assert!(w.run(2 * SEC, |w| w.hosts[0].all_delivered()));
    // Takes 220 ms.
    let picture = |w: &mut World, at, within| {
        let job = w.send(0, at, 500_000, 1);
        w.hosts[0].jobs[job].within_us = Some(within);
        job
    };
    let start = w.now_us() + 1000;
    let late = picture(&mut w, start, 100_000);
    let next = picture(&mut w, start + 100_000, 300_000);
    w.run_until_us(start + SEC);
    let job = &w.hosts[0].jobs[late];
    let given_up = job.late_us.unwrap() - start;
    assert!((100_000..102_000).contains(&given_up), "{given_up}");
    assert_eq!(w.hosts[1].got[&job.id.unwrap()].reset, Some(LATE));
    // What was under way of the first is all that the second had to wait for.
    let job = &w.hosts[0].jobs[next];
    let took = job.delivered_us.unwrap() - start - 100_000;
    assert!(took < 280_000, "{took} us");
    assert_eq!(job.late_us, None);
    // The writer had said all, and nothing was lost: it may arrive after its
    // time. If something was lost, it is not sent again.
    for lost in [false, true] {
        let start = w.now_us() + 1000;
        let last = w.send(0, start, 20_000, 1);
        w.hosts[0].jobs[last].within_us = Some(25_000);
        w.run_until_us(start + 2_000);
        let sent = w.hosts[0].session.stats().sent_bytes;
        w.ways[0].lost = f64::from(u8::from(lost));
        w.run_until_us(start + 12_000);
        w.ways[0].lost = 0.0;
        w.run_until_us(start + SEC);
        let job = &w.hosts[0].jobs[last];
        assert_eq!(job.late_us.is_some(), lost);
        assert_eq!(job.delivered_us.is_some(), !lost);
        let again = w.hosts[0].session.stats().sent_bytes - sent;
        assert!(again < 20_000, "{again} bytes after the first");
    }
    assert!(w.quiet());
}

/// Streams that never get their turn are given up, one after the other. The peer hears
/// of each at once, though others go before it, and none keeps a place: more streams
/// can be opened, however many there were.
#[test]
fn what_is_given_up_keeps_no_place() {
    let config = Config {
        streams: 32,
        ..Config::default()
    };
    for lost in [0.0, 0.05] {
        let mut way = Way::new(5.0, 15.0, 200.0);
        way.lost = lost;
        let mut w = World::new(both(way), 1, config, 3);
        // This has the path for itself.
        w.send(0, 0, FILE, 1);
        let (mut sound, mut in_vain) = (Vec::new(), Vec::new());
        for n in 0..200 {
            sound.push(w.send(0, n * 20_000, 160, 0));
            let job = w.send(0, n * 20_000 + 10_000, 5_000, 3);
            w.hosts[0].jobs[job].within_us = Some(100_000);
            in_vain.push(job);
        }
        w.run_until_us(5 * SEC);
        let jobs = &w.hosts[0].jobs;
        let took = sound.iter().map(|n| {
            let job = &jobs[*n];
            job.delivered_us.map_or(u64::MAX, |at| at - job.at_us)
        });
        let most = took.max().unwrap();
        assert!(most < 400_000, "{most} us with {lost} lost");
        for job in in_vain.iter().map(|n| &jobs[*n]) {
            let given_up = job.late_us.unwrap() - job.at_us;
            assert!(given_up < 110_000, "{given_up} us with {lost} lost");
            let got = &w.hosts[1].got[&job.id.unwrap()];
            assert_eq!((got.bytes, got.reset), (0, Some(LATE)));
        }
    }
}

/// Nor is it in line any more. The peer hears of it as soon as the pace lets a packet
/// go, and the host knows when that is.
#[test]
fn what_is_given_up_has_no_turn() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let id = a.open(2, 0).unwrap();
    a.write(id, vec![5; 40 * PACKET]);
    let mut buf = [0u8; PACKET];
    assert!(a.poll(0, &mut buf).is_some());
    while a.poll(0, &mut buf).is_some() {}
    assert_eq!(a.next_stream(), Some((2, None)));
    a.reset(id, 7);
    assert_eq!(a.next_stream(), None);
    let at = a.next_timeout().unwrap();
    assert!((1..1_000).contains(&at), "{at} us");
    assert!(!a.is_due(at - 1) && a.poll(at - 1, &mut buf).is_none());
    assert!(a.is_due(at));
    let packet = a.poll(at, &mut buf).unwrap();
    assert!(packet.len < 50, "{packet:?}");
    assert_eq!(a.poll(at + SEC / 100, &mut buf), None);
}

/// A host with nothing else to wait for has to come back by then.
#[test]
fn a_deadline_wakes_the_host() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let id = a.open(0, 0).unwrap();
    a.set_deadline(id, Some(40_000));
    let mut buf = [0u8; PACKET];
    while a.poll(0, &mut buf).is_some() {}
    assert_eq!(a.next_timeout(), Some(40_000));
    a.on_timeout(40_000);
    assert_eq!(a.next_event(), Some(Event::Late(id)));
}

/// What came in time leaves nothing to wake up for.
#[test]
fn a_deadline_goes_with_its_stream() {
    let mut w = World::new(both(Way::new(50.0, 5.0, 100.0)), 1, Config::default(), 3);
    let on_time = w.send(0, 0, 10_000, 1);
    let given_up = w.send(0, 0, FILE, 1);
    for job in &mut w.hosts[0].jobs {
        job.within_us = Some(60 * SEC);
    }
    w.run_until_us(SEC);
    assert!(w.hosts[0].jobs[on_time].delivered_us.is_some());
    let id = w.hosts[0].jobs[given_up].id.unwrap();
    w.hosts[0].session.reset(id, 7);
    w.wake(0, 0);
    w.run_until_us(2 * SEC);
    assert!(w.quiet(), "{:?}", w.hosts[0].session.next_timeout());
}

// A host in which packets wait their turn.

/// A session with `bytes` to send in one stream, and a host that has `room`.
fn at_home(room: usize, bytes: usize) -> Session {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let id = a.open(1, 0).unwrap();
    a.write(id, vec![5; bytes]);
    a.set_room_at_home(Some([room; 4]));
    a
}

/// Nothing of a session that has ended is under way, whatever waited then: the
/// node's others would leave it room.
#[test]
fn a_session_that_ended_has_nothing_under_way() {
    let mut a = at_home(0, 100_000);
    assert_eq!(a.traffic(SEC).sends.first(), Some(1));
    let end = packet(1, 0, |w| assert!(w.control(&Frame::Close { code: 1 })));
    assert_eq!(a.handle(end, SEC), Taken::Fresh);
    assert_eq!(a.failure(), Some(Failure::Closed(1)));
    assert_eq!(a.traffic(SEC).sends.first(), None);
}

/// All that goes in the 100 ms from `now` on, which is less than it waits for
/// an answer: the numbers of the packets and their bytes.
fn poll_all(a: &mut Session, now: u64) -> (Vec<u64>, usize) {
    let mut buf = [0u8; PACKET];
    let mut numbers = vec![];
    let mut bytes = 0;
    for step in 0..1000 {
        while let Some(packet) = a.poll(now + step * 100, &mut buf) {
            numbers.push(packet.number);
            bytes += packet.len;
        }
    }
    (numbers, bytes)
}

/// A session tells what its sound and pictures are given and how much of them
/// came through. The file beside them counts for neither.
#[test]
fn a_call_is_counted_without_the_file_beside_it() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let [picture, file] = [1, 3].map(|priority| a.open(priority, 0).unwrap());
    a.write(file, vec![5; 90_000]);
    a.write(picture, vec![5; 10_000]);
    assert_eq!(a.traffic(0).calls.needs, 10_000);
    let (numbers, bytes) = poll_all(&mut a, 0);
    a.traffic(100_000);
    acknowledge(&mut a, 0, numbers[numbers.len() - 1], 100_000);
    let calls = a.traffic(100_000).calls;
    assert_eq!((calls.needs, calls.through), (0, bytes as u64));
    assert!((9_500..11_500).contains(&calls.own), "{calls:?}");
}

fn acknowledge(a: &mut Session, number: u64, upto: u64, now: u64) {
    let p = packet(1, number, |w| assert!(w.ack(0, [(0, upto)].into_iter())));
    assert_eq!(a.handle(p, now), Taken::Fresh);
}

/// Without room nothing goes, and there is nothing to wake up for until the
/// host has some.
#[test]
fn a_host_without_room_is_left_alone() {
    let mut a = at_home(0, 60_000);
    // The peer has to hear of this end once.
    let (first, _) = poll_all(&mut a, 0);
    assert_eq!(first.len(), 1);
    a.left(first[0], 0, 0);
    acknowledge(&mut a, 0, 0, 100_000);
    for now in [200_000, 400_000, 90 * SEC] {
        a.on_timeout(now);
        assert!(!a.is_due(now));
        assert_eq!(poll_all(&mut a, now), (vec![], 0));
        assert_eq!(a.next_timeout(), None);
    }
    a.set_room_at_home(Some([1; 4]));
    assert!(a.is_due(91 * SEC));
    assert_eq!(poll_all(&mut a, 91 * SEC).0.len(), 1);
    assert_eq!(a.next_timeout(), None, "it is still there");
}

/// What the session sends at `now` if its host has `room`: the priority of each
/// packet, and its length.
fn goes(a: &mut Session, now: u64, room: HomeRoom) -> Vec<(u8, usize)> {
    let mut buf = [0; PACKET];
    a.set_room_at_home(Some(room));
    let polled = core::iter::from_fn(|| a.poll(now, &mut buf));
    polled.map(|packet| (packet.priority, packet.len)).collect()
}

/// The path has as much of the pictures as fits, and a sound goes all the same: an
/// answer may be a third of a second away. None of the pictures goes with it, and
/// only so much sound.
#[test]
fn sound_does_not_wait_for_an_answer() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let [sound, picture] = [0, 1].map(|priority| a.open(priority, 0).unwrap());
    a.write(picture, vec![5; 60_000]);
    let (_, bytes) = poll_all(&mut a, 0);
    let now = 100_000;
    assert!(bytes < 50_000 && !a.is_due(now), "{bytes}");
    let mut buf = [0; PACKET];
    let mut said = 0;
    loop {
        a.write(sound, vec![6; 160]);
        let Some(packet) = a.poll(now, &mut buf) else {
            break;
        };
        assert!(packet.priority == 0 && packet.len < 300, "{packet:?}");
        assert!(a.poll(now, &mut buf).is_none());
        said += packet.len;
    }
    assert!((6_000..6_300).contains(&said), "{said}");
}

/// What is urgent finds room though there is none for the rest. It takes no
/// piece of the rest along then, or each of many links would have a full packet
/// where it has a word to say.
#[test]
fn what_is_urgent_finds_room_at_home() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let [sound, picture, file] = [0, 1, 3].map(|priority| a.open(priority, 0).unwrap());
    let said = goes(&mut a, 0, [0; 4]);
    assert_eq!(said.len(), 1, "it says that it is there: {said:?}");
    a.write(file, vec![5; 5_000]);
    a.write(picture, vec![5; 5_000]);
    assert_eq!(a.next_stream(), Some((1, None)));
    assert_eq!(
        goes(&mut a, 10_000, [1, 0, 1, 1]),
        [],
        "the file is not first"
    );
    assert_eq!(a.waits_for_room(10_000), Some((1, None)));
    assert!(!a.is_due(10_000));

    a.write(sound, vec![5; 100]);
    assert!(a.is_due(10_000));
    assert_eq!(a.waits_for_room(10_000), None);
    let went = goes(&mut a, 10_000, [1, 0, 1, 1]);
    assert!(matches!(went[..], [(0, 100..200)]), "{went:?}");
    assert_eq!(a.waits_for_room(20_000), Some((1, None)));

    // With room for both it is as full as ever, and what is in it goes before
    // all that is less urgent.
    a.write(sound, vec![5; 100]);
    assert_eq!(goes(&mut a, 20_000, [1, 1, 1, 1]), [(0, PACKET)]);
    let pictures = [(1, PACKET); 2];
    assert_eq!(goes(&mut a, 30_000, [0, PACKET + 1, 1, 1]), pictures);

    // What takes the room of pictures leaves that of a sound.
    let mut buf = [0; PACKET];
    a.set_room_at_home(Some([1; 4]));
    assert_eq!(a.poll(40_000, &mut buf).unwrap().priority, 1);
    a.write(sound, vec![5; 100]);
    assert_eq!(a.poll(40_000, &mut buf).unwrap().priority, 0);
}

/// A session whose path takes no more would send nothing if its host had room.
/// So it does not ask for that.
#[test]
fn who_waits_for_answers_needs_no_room_at_home() {
    let mut a = at_home(usize::MAX, 1_000_000);
    let (went, _) = poll_all(&mut a, 0);
    assert!(went.len() > 10);
    assert_eq!(goes(&mut a, SEC, [0; 4]), []);
    assert_eq!(a.next_stream(), Some((1, None)));
    assert_eq!(a.waits_for_room(SEC), None);

    // Nor does one that keeps to its pace until that lets it go on.
    let mut a = at_home(1, 1_000_000);
    let mut buf = [0; PACKET];
    while a.poll(0, &mut buf).is_some() {
        a.set_room_at_home(Some([1; 4]));
    }
    let then = a.next_timeout().unwrap();
    assert!((1..10_000).contains(&then), "{then}");
    a.set_room_at_home(Some([0; 4]));
    assert_eq!(a.waits_for_room(then - 1), None);
    assert_eq!(a.waits_for_room(then), Some((1, None)));
    // Until then nobody knows that it does. From then on its host sees to it.
    assert_eq!(a.next_timeout(), Some(then));
    assert_eq!(a.poll(then, &mut buf), None);
    assert!(a.next_timeout().is_none_or(|at| at > then));
}

/// Nor does a packet that an acknowledgement fills take any of the room. It
/// goes ahead of the others, and nobody says when it left.
#[test]
fn an_acknowledgement_takes_no_room_at_home() {
    const SMALL: usize = 60;
    let mut a = Session::new(true, Config::default(), SMALL, 1);
    let id = a.open(1, 0).unwrap();
    a.write(id, vec![5; 10_000]);
    // Every other packet is missing: more to say than fits.
    for number in 0..60 {
        let p = packet(1, 2 * number, |w| assert!(w.control(&Frame::Ping)));
        assert_eq!(a.handle(p, 0), Taken::Fresh);
    }
    a.set_room_at_home(Some([1; 4]));
    let mut buf = [0u8; SMALL];
    assert!(a.poll(0, &mut buf).unwrap().quiet);
    let next = a.poll(0, &mut buf).expect("the room is still there");
    assert!(!next.quiet && next.len > SMALL / 2);
}

/// The wait for its turn is no part of a packet's journey: neither its answer
/// is late nor the path long.
#[test]
fn a_packet_that_waits_at_home_is_not_on_its_way() {
    let mut a = at_home(5_000, 60_000);
    let (numbers, _) = poll_all(&mut a, 0);
    assert_eq!(a.stats().in_flight, 0);
    assert_eq!(a.next_timeout(), None);
    let mut now = 0;
    for number in &numbers {
        now += SEC;
        a.left(*number, now, 0);
    }
    assert!(a.stats().in_flight > 4_000);
    assert!(a.next_timeout().unwrap() > now);
    a.set_room_at_home(Some([0; 4]));
    acknowledge(&mut a, 0, *numbers.last().unwrap(), now + 5_000);
    let stats = a.stats();
    assert_eq!((stats.rtt_us, stats.in_flight), (5_000, 0), "{stats:?}");
    assert!(stats.queue_us > SEC, "but told as a queue: {stats:?}");
}

/// A host that stops knows nothing any more of what waited there. Its session does
/// not wait to hear of it, and sends it again as it does with all that is lost.
#[test]
fn what_waited_at_home_is_missing_when_the_queue_is_gone() {
    let mut a = at_home(5_000, 60_000);
    let (numbers, bytes) = poll_all(&mut a, 0);
    a.left(numbers[0], 1_000, 0);
    assert_eq!(a.next_timeout(), None);
    a.queue_is_gone(SEC);
    assert_eq!(a.stats().in_flight, bytes as u64);
    let at = a.next_timeout().unwrap();
    assert!(at > SEC, "{at}");
    a.set_room_at_home(Some([5_000; 4]));
    a.on_timeout(at);
    assert!(!poll_all(&mut a, at).0.is_empty());
}

/// Nor is a path that others had meanwhile a slow one. But a rate needs some
/// time to be measured over, and what is left may be none.
#[test]
fn a_rate_is_not_measured_over_no_time() {
    let mut a = at_home(1 << 20, 1 << 20);
    let (numbers, bytes) = poll_all(&mut a, 0);
    // Others have all of it but the last tenth of a millisecond.
    let mut now = 100_000;
    a.left(numbers[0], now, now);
    for number in &numbers[1..] {
        now += 1_000;
        a.left(*number, now, 1_000);
    }
    acknowledge(&mut a, 0, *numbers.last().unwrap(), now + 100);
    let rate = a.stats().rate;
    assert!(rate > 0 && rate <= 500 * bytes as u64, "{rate} for {bytes}");
}

/// A session whose packets wait at home while others go is not one that had
/// nothing to send. What it writes meanwhile does not begin the measurement
/// anew: from the time since then the time of all those others would be taken
/// off, and the path would seem several times as fast.
#[test]
fn who_waits_for_others_is_not_idle() {
    let mut a = at_home(PACKET, 1 << 20);
    let mut buf = [0; PACKET];
    let first = a.poll(0, &mut buf).unwrap();
    a.set_room_at_home(Some([PACKET; 4]));
    let second = a.poll(40_000, &mut buf).unwrap();
    a.left(first.number, 50_000, 50_000);
    a.left(second.number, 50_100, 0);
    acknowledge(&mut a, 0, second.number, 60_000);
    // Both in the ten milliseconds that they were on their way.
    let rate = a.stats().rate;
    let real = (first.len + second.len) as u64 * 100;
    assert!(
        rate > real * 9 / 10 && rate < real * 11 / 10,
        "{rate} for {real}"
    );
}

/// What is urgent waits for all of the packet before it. So none is larger than
/// what the host's uplink soon takes, though this peer's path takes much more.
#[test]
fn a_packet_is_no_larger_than_the_uplink_likes() {
    for (mbit, least, most) in [
        (1.0, 1_300, 1_500),
        (20.0, 5_500, 6_250),
        (400.0, 14_000, 16_000),
    ] {
        let way = Way::new(1_000.0, 0.1, 50.0);
        let mut w = World::new(both(way), 1, Config::default(), 3);
        w.ranked = true;
        w.told = mbit / 1_000.0;
        w.cut_packets(16_000);
        w.send(0, 0, FILE, 2);
        w.run_until_us(SEC);
        let before = w.hosts[0].session.stats();
        w.run_until_us(2 * SEC);
        let now = w.hosts[0].session.stats();
        let packets = now.sent_packets - before.sent_packets;
        let is = (now.sent_bytes - before.sent_bytes) / packets;
        assert!((least..=most).contains(&is), "{is} at {mbit} Mbit/s");
    }
}

/// What goes while others have the uplink, or the room for it, says nothing
/// about the path: that would seem to carry a few bytes in all that time, and
/// once nothing else had been measured for a while all pictures would crawl.
#[test]
fn what_others_leave_is_no_measure_of_the_path() {
    // For how long others go before each packet and how much later it does, the
    // trip there and back, how many packets there is room for at a time, and
    // how many bytes are in each but the first.
    for case in [
        // The path is empty before each.
        (5_000, 0, 1_000, 2, 1),
        (5_000, 3_000, 1_000, 3, 1_340),
        (40_000, 3_000, 30_000, 3, 1_340),
        (0, 3_000, 1_000, 4, 1),
        // It is not, but in all that time next to nothing was this session's.
        (900, 0, 1_000, 6, 1_340),
        // The next one finds no room.
        (10_000, 3_000, 30_000, 1, 1_340),
        (3_000, 1_000, 10_000, 4, 1_340),
    ] {
        let (others, own, trip, room, bytes) = case;
        let mut a = at_home(1 << 20, 1 << 20);
        a.set_room_at_home(None);
        let hello = packet(1, 0, |w| {
            assert!(w.control(&Frame::Hello {
                version: wire::VERSION,
                max_data: 1 << 30,
                max_stream_data: 1 << 30,
                max_streams: 1 << 20,
            }));
        });
        assert_eq!(a.handle(hello, 0), Taken::Fresh);
        let (mut now, mut said) = (0, 1);
        let mut under_way = alloc::collections::VecDeque::new();
        let mut answers = |a: &mut Session, sent: Option<u64>, now: u64| {
            under_way.extend(sent.map(|number| (number, now + trip)));
            while let Some((upto, at)) = under_way.pop_front_if(|(_, at)| *at <= now) {
                acknowledge(a, said, upto, at);
                said += 1;
            }
            !under_way.is_empty()
        };
        let mut buf = [0; PACKET];
        // A file shows what the path takes.
        while answers(&mut a, None, now) || a.next_stream().is_some() {
            let polled = core::iter::from_fn(|| a.poll(now, &mut buf));
            let last = polled.last().map(|packet| packet.number);
            answers(&mut a, last, now);
            now += 100;
        }
        let known = a.stats().window;
        assert!(known > 100_000, "{known}");

        let write = |a: &mut Session, bytes| {
            let id = a.open(1, 0).unwrap();
            a.write(id, vec![7; bytes]);
            a.finish(id);
        };
        write(&mut a, 1_340);
        for _ in 0..200 {
            let mut at_home = vec![];
            for n in 0..room {
                a.set_room_at_home(Some([1; 4]));
                at_home.push(a.poll(now, &mut buf).unwrap().number);
                write(&mut a, if n + 1 == room { 1_340 } else { bytes });
            }
            a.set_room_at_home(Some([0; 4]));
            assert!(a.poll(now, &mut buf).is_none());
            for number in at_home {
                now += others + own;
                answers(&mut a, None, now);
                a.left(number, now, others);
                answers(&mut a, Some(number), now);
            }
            let window = a.stats().window;
            let say = a.describe();
            assert!(window >= known / 2, "{case:?}: {window} of {known}: {say}");
        }
    }
}

/// A peer may keep an answer for a while, to say more at once. The path is no
/// slower for it.
#[test]
fn an_answer_kept_back_makes_no_path_slower() {
    let rates = [0, 4_000].map(|kept| {
        let mut a = at_home(1 << 20, 1 << 20);
        a.set_room_at_home(None);
        let first = a.poll(0, &mut [0; PACKET]).unwrap();
        acknowledge(&mut a, 0, first.number, 10_000);
        let alone = a.stats().rate;
        let (numbers, _) = poll_all(&mut a, 10_000);
        let others = (numbers[0], *numbers.last().unwrap());
        let p = packet(1, 1, |w| assert!(w.ack(kept, [others].into_iter())));
        assert_eq!(a.handle(p, 120_000 + kept), Taken::Fresh);
        assert!(a.stats().rate > alone);
        a.stats().rate
    });
    assert_eq!(rates[0], rates[1]);
}

/// What has not left is not lost, whatever the peer says has arrived. Once it
/// has, it can be.
#[test]
fn what_waits_at_home_is_not_lost() {
    let mut a = at_home(1 << 20, 60_000);
    let (numbers, _) = poll_all(&mut a, 0);
    let last = *numbers.last().unwrap();
    assert!(last > 20);
    let answer = |a: &mut Session, number, newest, now| {
        let ranges = [newest, (0, 4)].into_iter();
        let p = packet(1, number, |w| assert!(w.ack(0, ranges)));
        assert_eq!(a.handle(p, now), Taken::Fresh);
        a.stats().lost_bytes
    };
    numbers[..5].iter().for_each(|n| a.left(*n, 100_000, 0));
    assert_eq!(answer(&mut a, 0, (15, 15), 110_000), 0);
    numbers[5..].iter().for_each(|n| a.left(*n, 120_000, 0));
    let lost = answer(&mut a, 1, (15, last), 130_000);
    assert!(lost > 9 * PACKET as u64, "{lost} bytes in 10 packets");
}

/// What the peer is to know waits at home like all else. However much news
/// there is, only so much is written ahead.
#[test]
fn news_does_not_pile_up_at_home() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let begins = packet(1, 0, |w| {
        assert!(w.control(&Frame::Hello {
            version: wire::VERSION,
            max_data: 1 << 20,
            max_stream_data: 1 << 20,
            max_streams: 8,
        }));
        assert!(w.control(&Frame::Traffic { sends: 2, gets: 0 }));
        w.stream(1, 0, 1, false, |out| out.fill(0));
    });
    assert_eq!(a.handle(begins, 0), Taken::Fresh);
    let mut buf = [0u8; PACKET];
    let mut written = 0;
    for n in 0..20_000 {
        // What this node gets on other links changes all the time.
        let mut others = Traffic::default();
        others.gets.add(n % 2, false);
        a.set_company(others);
        a.set_room_at_home(Some([0; 4]));
        while let Some(packet) = a.poll(n as u64 * 100, &mut buf) {
            written += packet.len as u64;
        }
    }
    let most = a.stats().window + 20_000;
    assert!((10_000..most).contains(&written), "{written} of {most}");
}

/// A host with much room, and a path with less: what waits at home is as good
/// as sent, and more than the path takes would only wait there.
#[test]
fn a_host_with_much_room_does_not_widen_the_path() {
    let mut a = at_home(1 << 20, 1 << 20);
    let window = a.stats().window as usize;
    let (numbers, bytes) = poll_all(&mut a, 0);
    assert!(bytes <= window, "{bytes} into a window of {window}");
    assert!(bytes + 2 * PACKET > window, "{bytes} of {window}");
    // Nor when it is asked again before they have left.
    a.set_room_at_home(Some([1 << 20; 4]));
    assert_eq!(poll_all(&mut a, 100_000).1, 0);
    for number in numbers {
        a.left(number, 200_000, 0);
    }
    assert_eq!(poll_all(&mut a, 200_000).1, 0);
}

/// Whoever acknowledges what he cannot have, or before the host has said that
/// it left, confuses nobody.
#[test]
fn an_answer_may_come_before_the_host_says_that_it_left() {
    for moved in [false, true] {
        let mut a = at_home(10_000, 60_000);
        let (numbers, _) = poll_all(&mut a, 0);
        let p = packet(1, 0, |w| assert!(w.ack(0, [(3, 3)].into_iter())));
        assert_eq!(a.handle(p, 105_000), Taken::Fresh);
        assert_eq!(a.stats().rtt_us, 0, "who knows when it left");
        if moved {
            a.path_changed(PACKET, 106_000);
        }
        for number in &numbers {
            a.left(*number, 110_000, 0);
            a.left(*number, 110_000, 0);
        }
        a.left(1000, 110_000, 0);
        acknowledge(&mut a, 1, *numbers.last().unwrap(), 115_000);
        assert_eq!(a.stats().in_flight, 0);
        assert!(!a.has_unanswered());
        a.set_room_at_home(Some([10_000; 4]));
        assert!(!poll_all(&mut a, SEC).0.is_empty());
    }
}

/// What belongs to no stream goes with the most important thing this end
/// does. What the peer claims has no part in it.
#[test]
fn a_packet_says_how_urgent_it_is() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let mut buf = [0u8; PACKET];
    let claim = packet(1, 0, |w| {
        assert!(w.control(&Frame::Hello {
            version: wire::VERSION,
            max_data: 1 << 20,
            max_stream_data: 1 << 20,
            max_streams: 8,
        }));
        assert!(w.control(&Frame::Traffic { sends: 1, gets: 0 }));
    });
    a.handle(claim, 0);
    let mut urgency = |a: &mut Session, now| {
        let packet = a.poll(now, &mut buf).unwrap();
        assert!(!packet.quiet);
        (packet.priority, packet.since_us)
    };
    assert_eq!(urgency(&mut a, 0), (2, None), "a word of its own");
    let file = a.open(3, 10_000).unwrap();
    a.write(file, vec![5; 60_000]);
    assert_eq!(urgency(&mut a, 20_000), (3, None));
    let picture = a.open(1, 30_000).unwrap();
    a.write(picture, vec![5; 100]);
    assert_eq!(urgency(&mut a, 40_000), (1, None));
    let live = a.open(1, 50_000).unwrap();
    a.set_group(live, Some(7));
    a.write(live, vec![5; 100]);
    assert_eq!(urgency(&mut a, 60_000), (1, Some(50_000)));
    assert_eq!(urgency(&mut a, 70_000), (3, None));
}

// The rules.

fn packet(role: u8, number: u64, write: impl FnOnce(&mut Writer<'_>)) -> Vec<u8> {
    let mut buf = vec![0u8; PACKET];
    let mut w = Writer::new(&mut buf, role, number).unwrap();
    write(&mut w);
    let len = w.len();
    buf.truncate(len);
    buf
}

/// Both ends seal with one key, so a packet can come back to its sender, and
/// any packet can be sent again by whoever saw it.
#[test]
fn its_own_packets_and_repeated_ones_are_told_apart() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let id = a.open(0, 0).unwrap();
    a.write(id, vec![5; 100]);
    let mut buf = [0u8; PACKET];
    let len = a.poll(0, &mut buf).unwrap().len;
    let first = buf[..len].to_vec();
    assert_eq!(a.handle(first.clone(), 10), Taken::Own);
    assert_eq!(b.handle(first.clone(), 10), Taken::Fresh);
    assert_eq!(b.handle(first.clone(), 20), Taken::Repeat);
    assert_eq!(b.next_event(), Some(Event::Incoming(id)));
    assert_eq!(b.next_event(), Some(Event::Readable(id)));
    assert!(matches!(b.read(id), Read::Chunk(c) if c[..] == [5; 100]));
    assert_eq!(b.read(id), Read::Pending);
    assert_eq!(b.handle(vec![], 30), Taken::Malformed);
    assert_eq!(b.handle(vec![0, 9], 30), Taken::Malformed, "no frame");
    assert_eq!(
        b.handle(vec![2, 9, 0x0A], 30),
        Taken::Malformed,
        "no such end"
    );
    let mut cut = first;
    cut.pop();
    cut[1] = 9;
    assert_eq!(b.handle(cut, 30), Taken::Malformed, "cut short");
    assert_eq!(b.failure(), None);
}

/// A reader that wanted no more of a stream is not told that this was its end,
/// however much of it is here. The word of it still goes to the writer.
#[test]
fn a_stream_that_its_reader_stopped_has_no_end() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let mut buf = [0u8; PACKET];
    let id = a.open(0, 0).unwrap();
    a.write(id, vec![5; 3 * PACKET]);
    a.finish(id);
    a.poll(0, &mut buf)
        .expect("the first packet, which is lost");
    for ms in 0..50 {
        if let Some(packet) = a.poll(ms * 1_000, &mut buf) {
            b.handle(buf[..packet.len].to_vec(), ms * 1_000);
        }
    }
    assert_eq!(b.read(id), Read::Pending);
    b.stop(id, 7);
    assert_eq!(b.read(id), Read::Gone);
    while let Some(packet) = b.poll(50_000, &mut buf) {
        a.handle(buf[..packet.len].to_vec(), 50_000);
    }
    let mut events = core::iter::from_fn(|| a.next_event());
    assert!(events.any(|e| e == Event::Stopped { id, code: 7 }));
}

/// A writer gives a stream up whose bytes have all arrived, only not been
/// acknowledged: its reader still gets the whole of it.
#[test]
fn a_reset_that_comes_too_late_takes_nothing_away() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let mut buf = [0u8; PACKET];
    let mut now = 0;
    for finished in [true, false] {
        let id = a.open(0, 0).unwrap();
        a.write(id, vec![5; 100]);
        if finished {
            a.finish(id);
        }
        now += 10_000;
        let len = a.poll(now, &mut buf).unwrap().len;
        b.handle(buf[..len].to_vec(), now);
        a.reset(id, 3);
        now += 10_000;
        let len = a.poll(now, &mut buf).unwrap().len;
        b.handle(buf[..len].to_vec(), now);
        if finished {
            assert!(matches!(b.read(id), Read::Chunk(c) if c[..] == [5; 100]));
            assert_eq!(b.read(id), Read::End);
        } else {
            assert_eq!(b.read(id), Read::Reset(3));
        }
        assert_eq!(b.read(id), Read::Gone);
        assert_eq!(b.held(), 0);
        let len = b.poll(now, &mut buf).unwrap().len;
        a.handle(buf[..len].to_vec(), now);
        assert!(!a.has_unanswered());
    }
    assert_eq!(a.failure().or(b.failure()), None);
}

/// Gaps enough to forget the oldest ranges: what lies below them is a repeat,
/// even if it never came.
#[test]
fn numbers_too_old_to_remember_count_as_repeated() {
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    for n in 0..100u64 {
        let p = packet(0, 10 + 2 * n, |w| assert!(w.control(&Frame::Ping)));
        assert_eq!(b.handle(p, n), Taken::Fresh);
    }
    for (number, taken) in [(11, Taken::Repeat), (3, Taken::Repeat), (207, Taken::Fresh)] {
        let p = packet(0, number, |w| assert!(w.control(&Frame::Ping)));
        assert_eq!(b.handle(p, 200), taken, "{number}");
    }
}

/// Every rule a peer can break ends the session, and the peer hears of it.
#[test]
fn a_peer_that_breaks_the_rules_is_told_so() {
    let window = FIRST_CREDIT;
    let config = Config {
        first_window: window,
        window,
        streams: FIRST_STREAMS,
        ..Config::default()
    };
    let stream = |id, offset, len, fin| {
        move |w: &mut Writer<'_>| w.stream(id, offset, len, fin, |b| b.fill(1))
    };
    type Write = alloc::boxed::Box<dyn Fn(&mut Writer<'_>)>;
    let cases: Vec<(&str, Vec<Write>)> = vec![
        (
            "sent on a stream of the other end",
            vec![alloc::boxed::Box::new(stream(1, 0, 5, false))],
        ),
        (
            "opened more streams than it may",
            vec![alloc::boxed::Box::new(stream(
                2 * FIRST_STREAMS,
                0,
                5,
                false,
            ))],
        ),
        (
            "sent more than a stream's credit",
            vec![alloc::boxed::Box::new(stream(0, window - 4, 5, false))],
        ),
        (
            "sent more than the session's credit",
            vec![
                alloc::boxed::Box::new(stream(0, window - 5, 5, false)),
                alloc::boxed::Box::new(stream(2, window / 2 - 4, 5, false)),
            ],
        ),
        (
            "changed the size of a stream",
            vec![
                alloc::boxed::Box::new(stream(0, 10, 5, true)),
                alloc::boxed::Box::new(stream(0, 20, 5, false)),
            ],
        ),
        (
            "changed the size of a stream",
            vec![
                alloc::boxed::Box::new(stream(0, 10, 5, false)),
                alloc::boxed::Box::new(stream(0, 5, 5, true)),
            ],
        ),
        (
            "reset a stream at an impossible size",
            vec![
                alloc::boxed::Box::new(stream(0, 10, 5, false)),
                alloc::boxed::Box::new(|w: &mut Writer<'_>| {
                    w.control(&Frame::Reset {
                        id: 0,
                        code: 1,
                        size: 5,
                    });
                }),
            ],
        ),
        (
            "stopped a stream that was never opened",
            vec![alloc::boxed::Box::new(|w: &mut Writer<'_>| {
                w.control(&Frame::Stop { id: 1, code: 1 });
            })],
        ),
        (
            "credited a stream that was never opened",
            vec![alloc::boxed::Box::new(|w: &mut Writer<'_>| {
                w.control(&Frame::MaxStreamData { id: 1, max: 1 });
            })],
        ),
        (
            "acknowledged a packet that was never sent",
            vec![alloc::boxed::Box::new(|w: &mut Writer<'_>| {
                w.ack(0, [(5, 5)].into_iter());
            })],
        ),
    ];
    for (why, packets) in cases {
        let mut b = Session::new(false, config, PACKET, 2);
        let last = packets.len() - 1;
        for (n, write) in packets.iter().enumerate() {
            assert_eq!(b.failure(), None, "{why}: too early");
            b.handle(packet(0, n as u64, |w| write(w)), 0);
            assert_eq!(b.failure().is_some(), n == last, "{why}");
        }
        assert_eq!(b.failure(), Some(Failure::Broken(why)));
        assert_eq!(b.next_timeout(), None);
        assert_eq!(b.open(0, 0), None);
        // The peer hears of it, once, and again when it goes on regardless.
        let mut a = Session::new(true, config, PACKET, 1);
        let mut buf = [0u8; PACKET];
        for number in [50, 51] {
            let len = b.poll(0, &mut buf).expect("a word to the peer").len;
            assert_eq!(b.poll(0, &mut buf), None);
            a.handle(buf[..len].to_vec(), 0);
            assert_eq!(a.failure(), Some(Failure::Closed(1)));
            let more = packet(0, number, |w| assert!(w.control(&Frame::Ping)));
            assert_eq!(b.handle(more, 0), Taken::Ended);
        }
        assert_eq!(
            a.poll(0, &mut buf),
            None,
            "two ends that closed fall silent"
        );
    }
}

/// An answer that does not fit into the packets of a link is not tried without
/// end.
#[test]
fn an_answer_that_does_not_fit_is_dropped() {
    let mut buf = [0; 15];
    let mut b = Session::new(false, Config::default(), buf.len(), 2);
    let p = packet(0, 1 << 61, |w| {
        assert!(w.control(&Frame::Traffic { sends: 0, gets: 0 }));
        assert!(w.control(&Frame::Hello {
            version: 2,
            max_data: 0,
            max_stream_data: 0,
            max_streams: 0,
        }));
    });
    assert_eq!(b.handle(p, 0), Taken::Fresh);
    for now in [0, SEC] {
        let sent = (0..10).take_while(|_| b.poll(now, &mut buf).is_some());
        assert!(sent.count() < 3);
        assert!(!b.is_due(now) && b.next_timeout().is_none_or(|at| at > now));
    }
}

/// A window grows with what a peer sends, not with what it leaves out: a byte
/// at the end of what each stream may have is a byte. Nor is it a reason to
/// give a waiting reader room beyond the windows.
#[test]
fn what_is_left_out_makes_no_room() {
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let window = Config::default().first_window;
    let ends = [window, window / 2];
    for (n, end) in (0..).zip(ends) {
        let p = packet(0, n, |w| w.stream(n << 1, end - 1, 1, false, |b| b.fill(1)));
        assert_eq!(b.handle(p, n * SEC), Taken::Fresh);
        assert_eq!(b.window_wanted(), None);
    }
    assert_eq!(b.failure(), None);
    assert_eq!(b.starved([0]), None);
}

/// A peer that writes a little at a time to a reader that is slow: whatever its
/// pieces, they take little more than their bytes.
#[test]
fn small_pieces_are_kept_together() {
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let mut at = 0;
    for n in 0..40_000 {
        let p = packet(0, n, |w| w.stream(0, at, 20, false, |b| b.fill(n as u8)));
        assert_eq!(b.handle(p, n), Taken::Fresh);
        assert_eq!(b.failure(), None, "after {at} bytes");
        at += 20;
    }
    assert!(b.held() as u64 <= at * 5 / 4, "{} for {at}", b.held());
    let mut read = 0;
    while let Read::Chunk(chunk) = b.read(0) {
        assert!(chunk.iter().all(|byte| {
            read += 1;
            *byte == ((read - 1) / 20) as u8
        }));
    }
    assert_eq!((read, b.held()), (at, 0));
}

/// Hearing again what is known costs next to nothing, however many packets it
/// is about, and also after a peer that named every second one of them.
#[test]
fn an_acknowledgement_said_again_is_cheap() {
    let way = Way::new(500.0, 50.0, 100.0);
    let mut w = World::new(both(way), 1, Config::default(), 3);
    w.send(0, 0, u64::MAX >> 8, 1);
    w.run_until_us(2 * SEC);
    let now = 2 * SEC + 1000;
    let a = &mut w.hosts[0].session;
    let newest = a.stats().sent_packets - 1;
    let out = a.stats().in_flight / PACKET as u64;
    let mut number = 1 << 20;
    let mut took = |first, last, times| {
        number += 1;
        let ack = packet(1, number, |w| {
            for _ in 0..times {
                assert!(w.ack(0, [(first, last)].into_iter()));
            }
        });
        let start = std::time::Instant::now();
        assert_eq!(a.handle(ack, now), Taken::Fresh);
        start.elapsed()
    };
    // Of the ones before nothing is heard, so the log still has them, and
    // these behind them.
    let (from, to) = (newest - out / 4 * 3, newest - out / 8);
    assert!((4_000..8_192).contains(&out), "{out} packets are out");
    let once = took(from, to, 1);
    // The newest first: their round trips are short, and would be the rule.
    for n in (1..out / 16).map(|k| newest - 2 * k) {
        took(n, n, 1);
    }
    let again = (0..5).map(|_| took(from, to, 100)).min().unwrap();
    assert!(again < once, "{once:?} the first time, 100 more {again:?}");
}

/// A piece of a stream that came with much else in its packet does not keep
/// the whole packet.
#[test]
fn what_lies_unread_takes_little_more_than_its_bytes() {
    for len in (1..PACKET - 20).step_by(9) {
        let mut b = Session::new(false, Config::default(), PACKET, 2);
        let p = packet(0, 0, |w| w.stream(0, 0, len, false, |b| b.fill(1)));
        assert_eq!(b.handle(p, 0), Taken::Fresh);
        assert_eq!(b.failure(), None);
        assert!(b.held() <= len + len / 7 + 130, "{} for {len}", b.held());
    }
}

/// What a peer gave up is counted once. Bytes of it that were overtaken by the
/// word that it is over neither end the reader's stream in silence nor cost the
/// session any of what it may take.
#[test]
fn what_comes_behind_a_reset_costs_nothing() {
    let window = FIRST_CREDIT;
    let config = Config {
        first_window: window,
        window,
        ..Config::default()
    };
    let mut b = Session::new(false, config, PACKET, 2);
    let mut number = 0;
    let mut take = |b: &mut Session, write: &dyn Fn(&mut Writer<'_>)| {
        assert_eq!(b.handle(packet(0, number, write), number), Taken::Fresh);
        assert_eq!(b.failure(), None, "at packet {number}");
        number += 1;
    };
    let rounds = 80;
    for id in (0..rounds).map(|n| n << 1) {
        take(&mut b, &|w| w.stream(id, 0, 500, false, |b| b.fill(1)));
        let (code, size) = (1, 1_000);
        take(&mut b, &|w| {
            assert!(w.control(&Frame::Reset { id, code, size }))
        });
        let held = b.held();
        take(&mut b, &|w| w.stream(id, 500, 500, false, |b| b.fill(1)));
        assert_eq!(b.held(), held, "nobody will read it");
        assert_eq!(b.read(id), Read::Reset(1));
        assert_eq!(b.held(), 0);
    }
    // All of the session's window but the quarter it says nothing of.
    let mut left = window + window / 2 - window / 4;
    for id in [rounds, rounds + 1].map(|n| n << 1) {
        for at in (0..window)
            .step_by(1_000)
            .take_while(|at| at + 1_000 <= window)
        {
            if left >= 1_000 {
                left -= 1_000;
                take(&mut b, &|w| w.stream(id, at, 1_000, false, |b| b.fill(1)));
            }
        }
    }
    assert!(left < 1_000);
}

/// A host that is asked for many files at once by a peer that then takes none
/// holds little of each.
#[test]
fn many_streams_share_what_is_written_ahead() {
    let mut a = Session::new(true, Config::default(), PACKET, 1);
    let hello = Frame::Hello {
        version: 1,
        max_data: 0,
        max_stream_data: 0,
        max_streams: 1_000,
    };
    a.handle(packet(1, 0, |w| assert!(w.control(&hello))), 0);
    let mut written = 0;
    let mut write = |a: &mut Session, id: u64| {
        let room = a.room(id).unwrap();
        a.write(id, vec![5; room as usize]);
        written += room;
        room
    };
    let first = a.open(1, 0).unwrap();
    let alone = write(&mut a, first);
    assert!(alone >= 200_000, "{alone}");
    let mut last = first;
    for _ in 0..500 {
        last = a.open(1, 0).unwrap();
        // Enough to go on with.
        assert!(write(&mut a, last) >= 10_000);
    }
    assert!(written < 10_000_000, "{written} bytes");
    // What is given up takes nothing from the next.
    for id in (first..=last).step_by(2) {
        a.reset(id, 1);
    }
    let next = a.open(1, 0).unwrap();
    assert_eq!(a.room(next), Some(alone));
}

/// Packets that each leave one out are not answered one by one: an answer to
/// each would be several times what they take.
#[test]
fn gaps_draw_no_flood_of_answers() {
    for finished in [false, true] {
        let mut b = Session::new(false, Config::default(), PACKET, 2);
        let mut buf = [0u8; PACKET];
        let mut answers = 0;
        for n in 0..1_000u64 {
            let now = n * 500;
            let p = packet(0, 2 * n, |w| match finished {
                true => w.stream(n << 1, 0, 1, true, |b| b.fill(1)),
                false => assert!(w.control(&Frame::Ping)),
            });
            assert_eq!(b.handle(p, now), Taken::Fresh);
            while let Some(packet) = b.poll(now, &mut buf) {
                answers += u32::from(packet.quiet);
            }
        }
        // In half a second.
        assert!((50..150).contains(&answers), "{answers}");
    }
}

/// What the sender waits to hear is said at once if nothing was said just
/// before: that a packet is missing, that it was only late, that a stream is
/// whole. That one more came in its order waits for the next.
#[test]
fn news_is_answered_at_once() {
    let mut b = Session::new(false, Config::default(), PACKET, 2);
    let mut buf = [0u8; PACKET];
    let mut now = 0;
    let mut answered = |number: u64, fin: bool| {
        now += 20_000;
        let sent = b.stats().sent_packets;
        let p = packet(0, number, |w| {
            assert!(sent == 0 || w.ack(0, [(0, sent - 1)].into_iter()));
            w.stream(0, number, 1, fin, |b| b.fill(1));
        });
        assert_eq!(b.handle(p, now), Taken::Fresh);
        let mut answers = 0;
        for later in [now, now + 15_000] {
            b.on_timeout(later);
            while let Some(packet) = b.poll(later, &mut buf) {
                answers += u32::from(packet.quiet && later == now);
            }
        }
        answers > 0
    };
    answered(0, false);
    assert!(!answered(1, false), "it came in its order");
    assert!(answered(3, false), "one is missing");
    assert!(answered(2, false), "it was only late");
    assert!(answered(4, true), "the end");
}

/// Pieces far smaller than their packets, or that overlap each other, are
/// charged for what they hold, not for what they add.
#[test]
fn crumbs_cannot_fill_the_memory() {
    let window = FIRST_CREDIT;
    let config = Config {
        first_window: window,
        window,
        ..Config::default()
    };
    let mut b = Session::new(false, config, PACKET, 2);
    // Every second byte, from the end: nothing ever joins up.
    for (number, at) in (0..).zip((1..window / 2).rev()) {
        let p = packet(0, number, |w| w.stream(0, 2 * at, 1, false, |b| b.fill(1)));
        b.handle(p, 0);
        if b.failure().is_some() {
            break;
        }
        assert!(b.held() as u64 <= b.promised() * 3 / 2 + FIRST_CREDIT);
        // The least a piece on its own can take: the place in a tree that is
        // half full, and the smallest piece of memory there is.
        assert!(b.held() as u64 >= (number + 1) * 120);
    }
    assert!(matches!(b.failure(), Some(Failure::Broken(_))));
    // One that has ended, for whatever reason, has nothing to give.
    assert_eq!(b.starved([0]), None);
}

/// A peer that goes on sending and acknowledges nothing, or only what this end
/// does not ask about: what this end remembers of its own packets stays small.
#[test]
fn a_peer_that_acknowledges_nothing_costs_no_memory() {
    for acknowledges in [false, true] {
        let mut b = Session::new(false, Config::default(), PACKET, 2);
        let mut buf = [0u8; PACKET];
        let mut quiet = Vec::new();
        let mut most = 0;
        for n in 0..50_000u64 {
            let now = n * 10;
            // A stream of one byte, over at once: worth an answer, and leave
            // to open another.
            let p = packet(0, n, |w| {
                w.stream(n << 1, 0, 1, true, |b| b.fill(1));
                if acknowledges {
                    // Every second one, so that nothing joins up.
                    let every_second = quiet.iter().rev().step_by(2);
                    w.ack(0, every_second.map(|number| (*number, *number)));
                }
            });
            assert_eq!(b.handle(p, now), Taken::Fresh);
            while b.next_event().is_some() {}
            while let Read::Chunk(_) = b.read(n << 1) {}
            if b.next_timeout().is_some_and(|at| at <= now) {
                b.on_timeout(now);
            }
            while let Some(Packet {
                len, quiet: only, ..
            }) = b.poll(now, &mut buf)
            {
                let (_, number, _) = Reader::new(&buf[..len]).unwrap();
                if only {
                    quiet.push(number);
                }
            }
            most = most.max(b.remembered());
        }
        assert_eq!(b.failure(), None);
        // What may be under way, and what may turn out to have been overtaken.
        assert!(most < 15_000, "{acknowledges}: {most} remembered");
    }
}

/// HELLO is said once and repeated until it arrives. A packet full of them
/// costs its receiver about as much as one, however many streams it has open.
#[test]
fn a_packet_full_of_hellos_is_cheap() {
    let hellos = |count: u64| {
        packet(1, count, |w| {
            for n in 0..count {
                assert!(w.control(&Frame::Hello {
                    version: 1,
                    max_data: 1000 + n,
                    max_stream_data: 1000 + n,
                    max_streams: 4000,
                }));
            }
        })
    };
    let mut took = [u128::MAX; 2];
    for _ in 0..5 {
        for (count, took) in [1, 150].into_iter().zip(&mut took) {
            let mut a = Session::new(true, Config::default(), PACKET, 1);
            a.handle(hellos(2), 0);
            while a.may_open() {
                a.open(1, 0);
            }
            let packet = hellos(count);
            let start = std::time::Instant::now();
            assert_eq!(a.handle(packet, 0), Taken::Fresh);
            *took = (*took).min(start.elapsed().as_nanos());
        }
    }
    let [one, many] = took;
    assert!(many < 20 * one, "one takes {one} ns, 150 take {many} ns");
}

/// The packet a session writes never exceeds the buffer, and says which end
/// wrote it under a number that never repeats.
#[test]
fn packets_are_numbered_and_fit() {
    let mut a = Session::new(false, Config::default(), 431, 1);
    for priority in 0..6 {
        let id = a.open(priority, 0).unwrap();
        assert_eq!(id & 1, 1);
        a.write(id, vec![priority; 5000]);
        a.finish(id);
    }
    let mut now = 0;
    let mut next = 0;
    let mut buf = [0u8; 431];
    while now < 5 * SEC {
        while let Some(Packet { len, .. }) = a.poll(now, &mut buf) {
            let (role, number, r) = Reader::new(&buf[..len]).unwrap();
            assert_eq!((role, number), (1, next));
            assert!(r.is_whole());
            next += 1;
        }
        now = a.next_timeout().unwrap().max(now + 1);
        a.on_timeout(now);
    }
    assert!(next > 32);
}

/// Eight streams of three windows each, read one after another, with a host
/// that gives a waiting reader room (`relieves`) or does not. Says how many
/// streams were read to their end, and the most the reader held unread.
fn read_one_at_a_time(relieves: bool) -> (usize, usize) {
    let window = FIRST_CREDIT;
    let config = Config {
        first_window: window,
        window,
        ..Config::default()
    };
    let mut a = Session::new(true, config, PACKET, 1);
    let mut b = Session::new(false, config, PACKET, 2);
    // b speaks first, or a may open nothing.
    let mut buf = [0u8; PACKET];
    let mut ids = Vec::new();
    let mut incoming = Vec::new();
    let (mut done, mut most) = (0, 0);
    for now in (0..60 * SEC).step_by(1000) {
        for a_sends in [true, false] {
            let (from, to) = match a_sends {
                true => (&mut a, &mut b),
                false => (&mut b, &mut a),
            };
            if from.next_timeout().is_some_and(|at| at <= now) {
                from.on_timeout(now);
            }
            while let Some(Packet { len, .. }) = from.poll(now, &mut buf) {
                to.handle(buf[..len].to_vec(), now);
            }
        }
        while ids.len() < 8 && a.answered() {
            let Some(id) = a.open(2, 0) else { break };
            a.write(id, vec![ids.len() as u8; 3 * window as usize]);
            a.finish(id);
            ids.push(id);
        }
        while let Some(event) = b.next_event() {
            if let Event::Incoming(id) = event {
                incoming.push(id);
            }
        }
        most = most.max(b.held());
        // The last stream first: the others arrive and lie unread.
        while let Some(id) = incoming
            .last()
            .copied()
            .filter(|_| incoming.len() + done == 8)
        {
            match b.read(id) {
                Read::Chunk(_) => {}
                Read::End => {
                    incoming.pop();
                    done += 1;
                    if done == 8 {
                        assert_eq!(b.relief(), 0, "what was given is read");
                        return (done, most);
                    }
                }
                Read::Pending => {
                    if let Some(bytes) = b.starved([id]).filter(|_| relieves) {
                        assert_eq!(bytes, window);
                        b.relieve(bytes);
                    }
                    break;
                }
                other => panic!("{other:?}"),
            }
        }
    }
    (done, most)
}

/// A reader that takes its streams one after another: what lies unread of
/// the others uses up all the session takes, and the stream it waits for
/// gets nothing, for ever. A host that gives it room is asked for no more
/// than the streams hold, and gets it back.
#[test]
fn a_reader_of_one_stream_at_a_time_is_given_room() {
    let window = FIRST_CREDIT as usize;
    let (done, _) = read_one_at_a_time(false);
    assert!(done < 8, "no longer needs the host: {done}");
    let (done, most) = read_one_at_a_time(true);
    assert_eq!(done, 8);
    // Seven streams of a window each lie unread at the most, and their cost.
    assert!(most <= 2 * 8 * window, "{most}");
}
