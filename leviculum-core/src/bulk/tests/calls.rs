//! One node sends sound and pictures to several others, and a file to one more,
//! all through its uplink. What goes first there, and how the node finds out
//! what it takes.

use super::*;
use crate::bulk::uplink::Uplink;

/// Who sent what.
type Sent = Vec<(usize, Vec<usize>)>;

struct Calls {
    w: World,
    viewers: usize,
    sound: Sent,
    pictures: Sent,
    /// Who sends a file, and which of its streams that is.
    file: Option<(usize, usize)>,
    /// When the last of it is sent.
    ends: u64,
}

/// What they do and see from here on is looked at, when all have found their
/// place.
const LOOKED_AT: u64 = 3 * SEC;
const ENDS: u64 = 9 * SEC;
/// A picture is of no use after so long.
const LATE_US: u64 = 500_000;

impl Calls {
    /// From one second on so many see pictures that take the part `load` of
    /// `way`. Each hears sound besides, on a link of its own or on that of the
    /// pictures (`joined`). `down`: one sees many.
    fn new(way: Way, viewers: usize, load: f64, joined: bool, down: bool, seed: u64) -> Self {
        Self::until(ENDS, way, viewers, load, joined, down, seed)
    }

    /// The same with another end.
    fn until(
        ends: u64,
        way: Way,
        viewers: usize,
        load: f64,
        joined: bool,
        down: bool,
        seed: u64,
    ) -> Self {
        let pairs = 2 * viewers + 1;
        let mut w = World::new(both(way), pairs, Config::default(), seed);
        w.clocks_differ();
        let one = usize::from(down);
        w.node = (0..2 * pairs)
            .map(|h| if h % 2 == one { one } else { h })
            .collect();
        let whose = |h: usize| {
            if h / 2 == 2 * viewers {
                viewers
            } else {
                h / 2 % viewers
            }
        };
        w.peer = (0..2 * pairs).map(|h| whose(h) as u64).collect();
        let bytes = (way.rate * load / viewers as f64 / 30.0) as u64;
        let (mut sound, mut pictures) = (Vec::new(), Vec::new());
        for v in 0..viewers {
            // One camera for all, or each its own.
            let from = f64::from(u8::from(down)) * w.random() * 33_000.0;
            let sent = super::pictures(&mut w, 2 * v, SEC + from as u64, ends, bytes);
            for n in &sent {
                w.hosts[2 * v].jobs[*n].group = Some(1);
            }
            pictures.push((2 * v, sent));
            let host = if joined { 2 * v } else { 2 * (viewers + v) };
            let words = (0..ends / 20_000).map(|n| w.send(host, n * 20_000 + 7_000, 160, 0));
            sound.push((host, words.collect()));
        }
        Calls {
            w,
            viewers,
            sound,
            pictures,
            file: None,
            ends,
        }
    }

    /// A file for one more peer.
    fn with_file(self) -> Self {
        let one_more = 4 * self.viewers;
        self.with_file_from(one_more)
    }

    /// A file on the link of this host.
    fn with_file_from(mut self, host: usize) -> Self {
        self.file = Some((host, self.w.send(host, 0, FILE, 3)));
        self
    }

    /// Of each picture of the first so many only the part `lowest` is as important
    /// as it was. Over that comes a layer less important, and `upper` as large.
    fn in_layers(mut self, people: usize, lowest: f64, upper: f64) -> Self {
        for (h, sent) in &self.pictures[..people] {
            for n in sent {
                let job = &mut self.w.hosts[*h].jobs[*n];
                let (at, all) = (job.at_us, job.bytes as f64);
                job.bytes = (all * lowest) as u64;
                let n = self.w.send(*h, at, (all * upper) as u64, 2);
                let job = &mut self.w.hosts[*h].jobs[n];
                (job.group, job.within_us) = (Some(1), Some(LATE_US));
            }
        }
        self
    }

    /// Pictures that take longer than [`LATE_US`] are given up.
    fn gives_up_what_is_late(mut self) -> Self {
        for (h, sent) in &self.pictures {
            for n in sent {
                self.w.hosts[*h].jobs[*n].within_us = Some(LATE_US);
            }
        }
        self
    }

    /// They only speak: no picture ever begins.
    fn without_pictures(mut self) -> Self {
        for (h, sent) in core::mem::take(&mut self.pictures) {
            for n in sent {
                self.w.hosts[h].jobs[n].at_us = 1 << 50;
            }
        }
        self
    }

    /// How many of these did not come within that, in a hundred.
    fn late(&self, sent: &Sent) -> f64 {
        let took = self.all(sent);
        let late = took.iter().filter(|ms| **ms > LATE_US as f64 / 1e3);
        100.0 * late.count() as f64 / took.len() as f64
    }

    /// How many bytes of it are there.
    fn there(&self) -> u64 {
        let Some((host, n)) = self.file else {
            return 0;
        };
        let id = self.w.hosts[host].jobs[n].id;
        let got = id.and_then(|id| self.w.hosts[host ^ 1].got.get(&id));
        got.map_or(0, |got| got.bytes)
    }

    fn finds(mut self, finds: bool) -> Self {
        self.w.finds = finds.then(Uplink::default);
        self
    }

    /// Runs to the end. Says how fast the file went, Mbit/s.
    fn run(&mut self, mut meanwhile: impl FnMut(&mut World)) -> f64 {
        self.w.run_until_us(LOOKED_AT);
        let there = self.there();
        meanwhile(&mut self.w);
        self.w.run_until_us(self.ends);
        let there = self.there() - there;
        self.w.run_until_us(self.ends + 2 * SEC);
        there as f64 / (self.ends - LOOKED_AT) as f64 * 8.0
    }

    /// How much longer than on an empty line half of these took, 19 in 20 and
    /// all, milliseconds.
    fn took(&self, sent: &Sent) -> [f64; 3] {
        let ms = self.all(sent);
        [0.5, 0.95, 1.0].map(|part| ms[((ms.len() - 1) as f64 * part) as usize])
    }

    /// The same of each, the shortest first.
    fn all(&self, sent: &Sent) -> Vec<f64> {
        let mut ms: Vec<f64> = Vec::new();
        for (h, sent) in sent {
            for job in sent.iter().map(|n| &self.w.hosts[*h].jobs[*n]) {
                if job.at_us < LOOKED_AT {
                    continue;
                }
                let got = job.id.and_then(|id| self.w.hosts[h ^ 1].got.get(&id));
                let ended = got.and_then(|got| got.ended_us);
                let took = ended.map_or(f64::INFINITY, |at| (at - job.at_us) as f64);
                ms.push((took - self.w.ways[h % 2].delay_us) / 1e3);
            }
        }
        ms.sort_by(f64::total_cmp);
        ms
    }
}

/// 50 Mbit/s with four viewers and a file beside, 15 ms from each other.
fn usual(uplink: Way, finds: bool, seed: u64) -> Calls {
    let calls = Calls::new(uplink, 4, 0.4, false, false, seed);
    calls.with_file().finds(finds)
}

/// Sound need not wait behind the packets of all others once the node has found
/// out what its uplink takes, and the file has no less for it.
#[test]
fn who_finds_its_uplink_keeps_sound_in_time() {
    for (mbit, tcp) in [(5.0, false), (50.0, false), (50.0, true), (200.0, false)] {
        let [found, unknown] = [true, false].map(|finds| {
            let mut calls = usual(Way::new(mbit, 15.0, 200.0), finds, 3);
            if tcp {
                calls.w.over_tcp(10.0, true);
            }
            let file = calls.run(|_| {});
            (calls.took(&calls.sound)[1], file)
        });
        let case = std::format!("{mbit} Mbit/s, TCP {tcp}: {found:?} and {unknown:?}");
        assert!(found.0 < 0.7 * unknown.0, "{case}");
        assert!(found.1 > 0.95 * unknown.1, "{case}");
    }
}

/// In a router with fair queueing the peers take turns, so that a picture's
/// packets overtake those of the file that came before them. That says nothing
/// about how much was through by then, and the node finds out all the same.
#[test]
fn a_router_that_lets_the_peers_take_turns_misleads_nobody() {
    let mut way = Way::new(5.0, 15.0, 200.0);
    way.turns = true;
    let mut share = 0.0;
    for seed in 3..8 {
        let [found, unknown] = [true, false].map(|finds| {
            let mut calls = usual(way, finds, seed);
            calls.run(|_| {});
            calls.took(&calls.sound)[1]
        });
        share += found / unknown / 5.0;
    }
    assert!(share < 0.65, "{share} of the time");
}

/// It takes half as much all of a sudden, or twice as much.
#[test]
fn an_uplink_that_changes_is_found_again() {
    for falls in [true, false] {
        let half = Way::new(25.0, 15.0, 200.0);
        let (before, after) = if falls { (2.0, 1.0) } else { (1.0, 2.0) };
        let mut calls = usual(Way::new(50.0, 15.0, 200.0), true, 3);
        calls.run(|w| {
            w.ways[0].rate = before * half.rate;
            w.run_until_us(5 * SEC);
            w.ways[0].rate = after * half.rate;
        });
        let [_, usual, longest] = calls.took(&calls.sound);
        assert!(
            usual < 10.0 && longest < 80.0,
            "falls {falls}: {usual}, {longest} ms"
        );
    }
}

/// Each viewer has a line of its own that is narrow, and the uplink is wide. The
/// file, which goes elsewhere, is not held up.
#[test]
fn the_lines_of_the_viewers_are_not_the_uplink() {
    let [found, unknown] = [true, false].map(|finds| {
        let mut calls = Calls::new(Way::new(1_000.0, 15.0, 200.0), 4, 0.032, false, false, 3);
        for v in 0..4 {
            calls.w.own_line.insert(v, (20.0 * 125_000.0, 0.0));
        }
        calls.w.own_line.insert(4, (200.0 * 125_000.0, 0.0));
        let mut calls = calls.with_file().finds(finds);
        calls.run(|_| {})
    });
    assert!(found > 0.95 * unknown, "{found} and {unknown} Mbit/s");
}

/// A call for four viewers with a file beside, and somebody else's TCP uploads
/// on the same line of 20 Mbit/s.
struct Beside {
    load: f64,
    uploads: usize,
    cubic: bool,
    /// Over TCP connections, and not UDP.
    tcp: bool,
    /// For 300 ms the line takes half, when the uploads begin.
    hiccup: bool,
}

/// How many of the call's pictures did not come within half a second, in a
/// hundred, and the time in which 19 of 20 packets of sound came, milliseconds.
fn beside_uploads(case: &Beside, seed: u64) -> (f64, f64) {
    let way = Way::new(20.0, 15.0, 200.0);
    let calls = Calls::new(way, 4, case.load, true, false, seed);
    let mut calls = calls.with_file().gives_up_what_is_late();
    if case.tcp {
        calls.w.over_tcp(10.0, true);
    }
    calls.w.cubic = case.cubic;
    calls.run(|w| {
        w.others_until_us(case.uploads, ENDS);
        if case.hiccup {
            w.ways[0].rate = way.rate / 2.0;
            w.run_until_us(LOOKED_AT + 300_000);
            w.ways[0].rate = way.rate;
        }
    });
    let [_, sound, _] = calls.took(&calls.sound);
    (calls.late(&calls.pictures), sound)
}

/// Somebody else's TCP upload fills the queue at the uplink as far as that
/// goes, 200 ms here. A call beside it gets what it needs of the line all the
/// same, though it did get less and less while it kept its own queue short.
#[test]
fn a_call_goes_on_beside_somebody_elses_upload() {
    let usual = Beside {
        load: 0.6,
        uploads: 1,
        cubic: true,
        tcp: false,
        hiccup: false,
    };
    let cases = [
        (
            Beside {
                hiccup: true,
                ..usual
            },
            3.0,
        ),
        (
            Beside {
                cubic: false,
                load: 0.75,
                ..usual
            },
            15.0,
        ),
        (
            Beside {
                uploads: 4,
                ..usual
            },
            5.0,
        ),
        (
            Beside {
                cubic: false,
                tcp: true,
                ..usual
            },
            45.0,
        ),
    ];
    for (n, (case, most)) in cases.iter().enumerate() {
        let fared: Vec<_> = (5..9).map(|seed| beside_uploads(case, seed)).collect();
        let late = fared.iter().map(|(late, _)| late).sum::<f64>() / 4.0;
        let sound = fared.iter().map(|(_, ms)| ms).sum::<f64>() / 4.0;
        assert!(late < *most && sound < 260.0, "case {n}: {fared:?}");
    }
}

/// Nor does that end while the upload goes on, though no packet shows any more
/// what the way takes without a queue.
#[test]
fn a_call_goes_on_beside_an_upload_that_does_not_end() {
    let (way, ends) = (Way::new(20.0, 15.0, 200.0), 40 * SEC);
    let late = [3, 4, 5, 6].map(|seed| {
        let calls = Calls::until(ends, way, 4, 0.6, true, false, seed);
        let mut calls = calls.with_file().gives_up_what_is_late();
        calls.w.cubic = true;
        calls.w.run_until_us(LOOKED_AT);
        calls.w.others_until_us(1, ends);
        calls.w.run_until_us(ends + SEC);
        calls.late(&calls.pictures)
    });
    assert!(late.iter().sum::<f64>() < 4.0 * 0.3, "{late:.1?} %");
}

/// The way becomes longer for good, as when the internet takes another. That
/// is no queue. A call goes on, and the file beside it has the rest of the line
/// again.
#[test]
fn a_way_that_becomes_longer_is_not_taken_for_a_queue() {
    let (way, ends, last) = (Way::new(20.0, 15.0, 200.0), 40 * SEC, 10 * SEC);
    for (load, least) in [(0.4, 6.0), (0.6, 3.0)] {
        let fared = [3, 4, 5, 6].map(|seed| {
            let calls = Calls::until(ends, way, 4, load, true, false, seed);
            let mut calls = calls.with_file().gives_up_what_is_late();
            calls.w.run_until_us(8 * SEC);
            calls.w.ways[0].delay_us += 100_000.0;
            calls.w.run_until_us(ends - last);
            let there = calls.there();
            calls.w.run_until_us(ends);
            let file = (calls.there() - there) as f64 / last as f64 * 8.0;
            let (host, _) = calls.file.unwrap();
            let knows = calls.w.hosts[host].session.stats().min_rtt_us;
            assert!(knows > 130_000, "{knows} us there and back at the least");
            calls.w.run_until_us(ends + SEC);
            (calls.late(&calls.pictures), file)
        });
        let late = fared.iter().map(|(late, _)| late).sum::<f64>() / 4.0;
        let file = fared.iter().map(|(_, file)| file).sum::<f64>() / 4.0;
        let case = std::format!("{load}: {fared:.1?}");
        assert!(
            late < 0.5 && file > least,
            "{case}, {late:.1} and {file:.1}"
        );
    }
}

/// A file for one of the viewers, on the link of its pictures, does not hold
/// those back either. It has what is left while the upload lasts, and the rest of
/// the line soon after.
#[test]
fn a_call_with_a_file_on_its_link_goes_on_beside_an_upload() {
    let (way, ends, last) = (Way::new(20.0, 15.0, 200.0), 26 * SEC, SEC / 2);
    let fared = [3, 9, 10].map(|seed| {
        let calls = Calls::until(ends, way, 4, 0.6, true, false, seed);
        let mut calls = calls.with_file_from(0).gives_up_what_is_late();
        calls.w.cubic = true;
        calls.w.run_until_us(LOOKED_AT);
        calls.w.others_until_us(1, ends - 3 * SEC);
        calls.w.run_until_us(ends - last);
        let there = calls.there();
        calls.w.run_until_us(ends);
        let file = (calls.there() - there) as f64 / last as f64 * 8.0;
        calls.w.run_until_us(ends + SEC);
        (calls.late(&vec![calls.pictures[0].clone()]), file)
    });
    let late = fared.iter().map(|(late, _)| late).sum::<f64>() / 3.0;
    let file = fared.iter().map(|(_, file)| file).sum::<f64>() / 3.0;
    assert!(late < 2.0 && file > 3.0, "{fared:?}");
}

/// Nor does it hold back a voice. That needs so little that one packet of the
/// file would take its turns for a fifth of a second.
#[test]
fn a_voice_with_a_file_on_its_link_is_heard_beside_an_upload() {
    let (way, ends) = (Way::new(5.0, 15.0, 200.0), 30 * SEC);
    for tcp in [false, true] {
        let sound = [3, 4, 5].map(|seed| {
            let calls = Calls::until(ends, way, 4, 0.5, true, false, seed);
            let mut calls = calls.with_file_from(0).without_pictures();
            if tcp {
                calls.w.over_tcp(10.0, true);
            }
            calls.w.cubic = true;
            calls.w.run_until_us(LOOKED_AT);
            calls.w.others_until_us(1, ends);
            calls.w.run_until_us(ends + SEC);
            calls.took(&calls.sound)[1]
        });
        assert!(sound.iter().all(|ms| *ms < 260.0), "{tcp}: {sound:.0?} ms");
    }
}

/// The line changes all the time, and for moments it takes next to nothing. What
/// a call goes by then may be far too little. Nothing of it stands still for
/// that, nor does the file on its link.
#[test]
fn nothing_stands_still_when_the_line_changes_all_the_time() {
    for (tcp, seed) in [(false, 3), (false, 15), (true, 14), (true, 17)] {
        let way = Way::new(20.0, 0.05, 200.0);
        let mut calls = Calls::new(way, 4, 0.55, true, false, seed).with_file_from(0);
        if tcp {
            calls.w.over_tcp(10.0, true);
        }
        calls.w.ranked = true;
        calls.run(|w| {
            while w.now_us() < ENDS {
                let (least, more) = match (w.random() * 9.0) as u32 {
                    0 | 1 => (1.0, 3.0),
                    2..=4 => (5.0, 20.0),
                    5 | 6 => (50.0, 400.0),
                    7 => (1.0, 0.0),
                    _ => (2_000.0, 0.0),
                };
                w.ways[0].rate = (least + w.random() * more) * 125_000.0;
                let lasts = (w.random() * 120_000.0) as u64;
                w.run_until_us(w.now_us() + 1 + lasts);
            }
            w.ways[0].rate = 40.0 * 125_000.0;
        });
        let held = calls.w.hosts.iter().map(|host| host.held_us);
        let longest = held.fold([0; 4], |all, one| {
            core::array::from_fn(|priority| one[priority].max(all[priority]))
        });
        let case = std::format!("seed {seed}, TCP {tcp}");
        assert!(
            longest.iter().all(|us| *us < 40_000),
            "{case}: {longest:?} us"
        );
    }
}

/// What a call sends at the least is no more than its line has carried. Otherwise
/// it would be in its own way on a narrow one.
#[test]
fn a_call_gets_through_a_narrow_line_beside_an_upload() {
    let (way, ends) = (Way::new(0.5, 15.0, 200.0), 30 * SEC);
    let late = [3, 4, 5, 6].map(|seed| {
        let calls = Calls::until(ends, way, 1, 0.5, true, false, seed);
        let mut calls = calls.with_file_from(0).gives_up_what_is_late();
        calls.w.cubic = true;
        calls.w.run_until_us(LOOKED_AT);
        calls.w.others_until_us(1, ends);
        calls.w.run_until_us(ends + SEC);
        calls.late(&calls.pictures)
    });
    let all = late.iter().sum::<f64>() / late.len() as f64;
    assert!(all < 17.0, "{late:.0?} % late");
}

/// A call that wants more than there is, on a line that nobody else uses, finds
/// out that it stands in its own way, and all its links do when one of them has.
/// Sound does not wait behind its pictures.
#[test]
fn a_call_that_is_too_much_for_its_line_does_not_go_on() {
    let alone = Beside {
        load: 1.2,
        uploads: 0,
        cubic: true,
        tcp: false,
        hiccup: false,
    };
    let sound = |seed| beside_uploads(&alone, seed).1;
    let sound = [5, 6, 7, 8].map(sound);
    assert!(sound.iter().sum::<f64>() < 4.0 * 40.0, "{sound:.0?} ms");
}

/// The same when the node had found out before what the uplink takes.
#[test]
fn what_an_uplink_took_before_does_not_hold_a_call_back() {
    for seed in [3, 4, 6] {
        let mut calls = usual(Way::new(20.0, 15.0, 200.0), true, seed);
        calls.run(|w| w.others_until_us(1, 7 * SEC));
        let [_, usual, _] = calls.took(&calls.pictures);
        assert!(usual < 700.0, "seed {seed}: {usual} ms");
    }
}

/// Four people's pictures take so many times what the viewer's line of 20 Mbit/s
/// carries. Those of the first go at `first`, those of the others at `others`.
struct Crowd {
    way: Way,
    load: f64,
    first: u8,
    others: u8,
    /// So much of each picture goes at those, and the rest, its upper layers, at 2.
    lowest: f64,
    /// The first has upper layers besides, so many times as large as its pictures.
    besides: f64,
    ends: u64,
}

impl Crowd {
    fn new(load: f64, first: u8, others: u8) -> Self {
        Crowd {
            way: Way::new(20.0, 15.0, 200.0),
            load,
            first,
            others,
            lowest: 1.0,
            besides: 0.0,
            ends: ENDS,
        }
    }

    /// In the viewer's router the connections take turns, and no queue stands.
    fn in_turn(mut self) -> Self {
        (self.way.turns, self.way.codel) = (true, true);
        self
    }
}

/// How many pictures did not come within half a second, in a hundred: of the first
/// one's, and of the others'. And how long 19 in 20 pieces of everybody's sound took
/// at the most, milliseconds. `also` happens when it is looked at.
fn crowd(case: &Crowd, seed: u64, also: impl FnMut(&mut World)) -> [f64; 3] {
    let calls = Calls::until(case.ends, case.way, 4, case.load, true, true, seed);
    let mut calls = calls.gives_up_what_is_late();
    for (who, (h, sent)) in calls.pictures.iter().enumerate() {
        let priority = if who == 0 { case.first } else { case.others };
        for n in sent {
            calls.w.hosts[*h].jobs[*n].priority = priority;
        }
    }
    if case.lowest < 1.0 {
        calls = calls.in_layers(4, case.lowest, 1.0 - case.lowest);
    }
    if case.besides > 0.0 {
        calls = calls.in_layers(1, 1.0, case.besides);
    }
    calls.run(also);
    let others = calls.pictures.split_off(1);
    let [_, sound, _] = calls.took(&calls.sound);
    [calls.late(&calls.pictures), calls.late(&others), sound]
}

/// Nobody is there who would give way to them, so that none of them insists: each
/// would only push the others aside. At one and a fifth of the line a sixth has to
/// be late, at twice the line half.
#[test]
fn calls_share_a_line_that_is_too_narrow_for_them() {
    for (load, most) in [(1.2, 45.0), (2.0, 78.0)] {
        let case = Crowd::new(load, 1, 1);
        let late = (1..=6).map(|seed| {
            let [first, others, _] = crowd(&case, seed, |_| {});
            (first + 3.0 * others) / 4.0
        });
        let late = late.sum::<f64>() / 6.0;
        assert!(late < most, "at {load} of the line {late:.0} % are late");
    }
}

/// The one that the viewer looks at comes through, whichever priorities say so.
#[test]
fn the_one_looked_at_comes_through_a_line_too_narrow_for_all() {
    for (first, others) in [(0, 1), (1, 2)] {
        for load in [1.2, 2.0] {
            let case = Crowd::new(load, first, others);
            for seed in 1..=3 {
                let [late, _, sound] = crowd(&case, seed, |_| {});
                let case = std::format!("{first}/{others} at {load}, seed {seed}");
                assert!(late < 3.0, "{case}: {late} %");
                assert!(sound < 150.0, "{case}: sound took {sound} ms");
            }
        }
    }
}

/// Where a picture comes in layers, the lowest ones come through together, whatever
/// else there is.
#[test]
fn the_lowest_layers_come_through_a_line_too_narrow_for_all() {
    for first in [0, 1] {
        for load in [1.2, 2.0] {
            let case = Crowd {
                lowest: 0.4,
                ..Crowd::new(load, first, 1)
            };
            for seed in 1..=2 {
                let [one, others, _] = crowd(&case, seed, |_| {});
                let late = one.max(others);
                assert!(late < 1.0, "{first} at {load}, seed {seed}: {late} %");
            }
        }
    }
}

/// Who sends upper layers besides gives way with those first: the one looked at loses
/// nothing of the lowest by them.
#[test]
fn upper_layers_cost_the_one_looked_at_nothing() {
    let case = Crowd {
        besides: 1.0,
        ..Crowd::new(1.2, 0, 1)
    };
    let late = (1..=6).map(|seed| crowd(&case, seed, |_| {})[0]);
    let late: Vec<_> = late.collect();
    assert!(late.iter().all(|late| *late < 3.0), "{late:?}");
}

/// Where the connections take turns in the viewer's router no queue tells who fills
/// the line. The one looked at comes through all the same.
#[test]
fn the_one_looked_at_comes_through_a_router_that_takes_turns() {
    for (lowest, load, most) in [(1.0, 1.2, 2.0), (1.0, 2.0, 12.0), (0.4, 3.0, 1.0)] {
        let case = Crowd {
            lowest,
            ..Crowd::new(load, 0, 1).in_turn()
        };
        let late = (1..=4).map(|seed| crowd(&case, seed, |_| {})[0]);
        let late = late.sum::<f64>() / 4.0;
        assert!(late < most, "{lowest} at {load} of the line: {late:.1} %");
    }
}

/// The viewer looks at somebody else, and from then on that one comes through.
#[test]
fn who_is_looked_at_next_comes_through_at_once() {
    const TURNS: u64 = 6 * SEC;
    for seed in 1..=3 {
        let calls = Calls::new(Way::new(20.0, 15.0, 200.0), 4, 1.2, true, true, seed);
        let mut calls = calls.gives_up_what_is_late();
        for (who, (h, sent)) in calls.pictures.iter().enumerate() {
            for n in sent {
                let job = &mut calls.w.hosts[*h].jobs[*n];
                let looked_at = usize::from(job.at_us >= TURNS);
                job.priority = u8::from(who != looked_at);
            }
        }
        calls.run(|_| {});
        let next = calls.pictures.swap_remove(1);
        let jobs = &calls.w.hosts[next.0].jobs;
        let after = next.1.iter().filter(|n| jobs[**n].at_us >= TURNS);
        let late = calls.late(&std::vec![(next.0, after.copied().collect())]);
        assert!(late < 3.0, "seed {seed}: {late} %");
    }
}

/// What a node sends waits where somebody uploads something, and it knows.
#[test]
fn a_session_says_whether_it_finds_a_queue() {
    for upload in [false, true] {
        let way = Way::new(20.0, 15.0, 200.0);
        let mut w = Calls::new(way, 2, 0.4, true, false, 3).w;
        w.run_until_us(LOOKED_AT);
        w.others_until_us(usize::from(upload), ENDS);
        w.run_until_us(LOOKED_AT + 3 * SEC);
        let now = w.now_us();
        let queued = [0, 2].map(|h| w.hosts[h].session.traffic(now).calls.queued);
        assert_eq!(queued, [upload; 2]);
    }
}

/// Somebody else's download has what they lack: they go on, and get it.
#[test]
fn calls_go_on_beside_a_download_of_the_viewer() {
    for (load, cubic) in [(0.6, true), (0.6, false), (0.8, true)] {
        let case = Crowd::new(load, 1, 1);
        let late = (1..=4).map(|seed| {
            let [first, others, _] = crowd(&case, seed, |w| {
                w.cubic = cubic;
                w.others_until_us(1, ENDS);
            });
            (first + 3.0 * others) / 4.0
        });
        let late = late.sum::<f64>() / 4.0;
        assert!(late < 3.0, "at {load} of the line {late:.1} % are late");
    }
}

/// What the first loses and what the others, and how long their sound takes, for
/// `docs/src/concepts/bulk-streams.md`: in the first seconds, and over a minute, where
/// all wait in one queue and where the connections take turns. `CASE` says which, by
/// parts of the name.
#[test]
#[ignore = "a measurement"]
fn how_a_crowd_of_calls_fares() {
    let whole = [0.6, 0.8, 1.2, 2.0];
    for (who, first, others, lowest, loads) in [
        ("1/1", 1, 1, 1.0, whole),
        ("0/1", 0, 1, 1.0, whole),
        ("1/2", 1, 2, 1.0, whole),
        ("in layers", 0, 1, 0.4, [0.8, 1.2, 2.0, 3.0]),
    ] {
        let cases = [false, true].into_iter().flat_map(|turns| {
            let loads = loads.into_iter();
            let loads = loads.flat_map(move |load| [(turns, load, 0), (turns, load, 1)]);
            loads.flat_map(|(turns, load, downloads)| [9, 63].map(|s| (turns, load, downloads, s)))
        });
        for (turns, load, downloads, secs) in cases {
            let way = if turns { "in turn" } else { "one queue" };
            let case = std::format!("{who}, {way}, {load} beside {downloads}, {secs} s");
            if !asked("CASE", &case) {
                continue;
            }
            let mut crowds = Crowd {
                lowest,
                ends: secs * SEC,
                ..Crowd::new(load, first, others)
            };
            if turns {
                crowds = crowds.in_turn();
            }
            let fare = (1..=12).map(|seed| {
                crowd(&crowds, seed, |w| {
                    w.others_until_us(downloads, crowds.ends);
                })
            });
            let fare: Vec<_> = fare.collect();
            let [one, rest, sound] = [0, 1, 2].map(|n| {
                let sum = fare.iter().map(|all| all[n]).sum::<f64>();
                let most = fare.iter().map(|all| all[n]).fold(0.0, f64::max);
                std::format!("{:5.1} (worst {most:5.1})", sum / 12.0)
            });
            std::println!(
                "{case:45} late, %: the first {one}, the others {rest}; sound, ms: {sound}"
            );
        }
    }
}

/// Whether a measurement is asked for `case`: all that `name` says are parts of
/// that.
fn asked(name: &str, case: &str) -> bool {
    let only = std::env::var(name);
    only.map_or(true, |only| only.split(',').all(|part| case.contains(part)))
}

fn show(what: &str, calls: &mut Calls, file: f64) {
    let ms = |sent| {
        let [half, usual, longest] = calls.took(sent);
        std::format!("{half:5.1} {usual:5.1} {longest:6.1}")
    };
    let (sound, pictures) = (ms(&calls.sound), ms(&calls.pictures));
    std::println!("{what} | {sound} | {pictures} | {file:5.1}");
}

/// What it costs a call that nobody told the node what its uplink takes, and
/// what it costs one that sees many. `CASE` says which, by a part of the name.
#[test]
#[ignore = "a measurement"]
fn what_an_unknown_uplink_costs() {
    std::println!("sound and pictures: half/19 in 20/longest, ms; the file, Mbit/s");
    let mut cases = Vec::new();
    for (mbit, rtt_ms) in [(5, 40.0), (20, 30.0), (100, 20.0), (500, 20.0)] {
        for viewers in [1, 4, 12] {
            for file in ["alone", "a file"] {
                for links in ["one link", "two links"] {
                    for how in ["known", "found", "unknown", "down"] {
                        cases.push((mbit, rtt_ms, viewers, file, links, how));
                    }
                }
            }
        }
    }
    for (mbit, rtt_ms, viewers, file, links, how) in cases {
        let case = std::format!("{mbit} Mbit/s, {viewers} viewers, {file}, {links}, {how}");
        if !asked("CASE", &case) {
            continue;
        }
        let way = Way::new(f64::from(mbit), rtt_ms / 2.0, 200.0);
        let (joined, down) = (links == "one link", how == "down");
        let calls = Calls::new(way, viewers, 0.6, joined, down, 3);
        let mut calls = calls.finds(how == "found");
        calls.w.ranked = how == "known";
        if file == "a file" {
            calls = calls.with_file();
        }
        let read = calls.run(|_| {});
        show(&std::format!("{case:50}"), &mut calls, read);
    }
}

/// The same where the uplink is not what is narrow, or not alone, or takes
/// now this and now that. `CASE` says which, and `SEED` another chance.
#[test]
#[ignore = "a measurement"]
fn what_looking_for_an_uplink_costs() {
    std::println!("sound and pictures: half/19 in 20/longest, ms; the file, Mbit/s");
    let seed = std::env::var("SEED").map_or(3, |seed| seed.parse().unwrap());
    let worlds = [
        "lines 10 20 50 100",
        "lines 20 20 20 20",
        "lines 12 14 16 18",
        "lines 20 20 20 200",
        "other",
        "falls",
        "rises",
        "wavers",
        "clumps 5",
        "clumps 10",
        "late",
        "lossy",
        "tcp",
        "sockets 20",
        "sockets 50",
        "sockets 200",
        "turns 5",
        "turns 20",
        "turns 100",
        "one slow 3",
        "one slow 6",
        "little 0.1",
        "little 0.2",
        "little 0.3",
        "bursts 100",
        "bursts 200",
        "bursts 400",
    ];
    for world in worlds {
        for how in ["known", "found", "unknown"] {
            let case = std::format!("{world:18} {how:7}");
            if !asked("CASE", &case) {
                continue;
            }
            let (kind, of) = world.rsplit_once(" slow ").map_or_else(
                || world.split_once(' ').unwrap_or((world, "")),
                |(_, of)| ("slow", of),
            );
            let numbers: Vec<f64> = of.split_whitespace().map(|n| n.parse().unwrap()).collect();
            let mbit = match kind {
                "lines" => 1_000.0,
                "other" | "bursts" => 20.0,
                "sockets" | "turns" => numbers[0],
                _ => 50.0,
            };
            let mut way = Way::new(mbit, 15.0, 200.0);
            match kind {
                "clumps" => way.clump_us = numbers[0] * 1e3,
                "late" => (way.late, way.late_us) = (0.2, 8_000.0),
                "lossy" => way.lost = 0.01,
                "sockets" => way.socket_us = 1_000.0,
                "turns" => way.turns = true,
                "little" => way.clump_us = 5_000.0,
                _ => {}
            }
            let load = match kind {
                "lines" => 0.032,
                "little" => numbers[0],
                _ => 0.4,
            };
            let calls = Calls::new(way, 4, load, false, false, seed);
            let mut calls = calls.finds(how == "found");
            calls.w.ranked = how == "known";
            if kind != "little" {
                calls = calls.with_file();
            }
            if kind == "slow" {
                calls.w.own_line.insert(0, (numbers[0] * 125_000.0, 0.0));
            }
            if kind == "lines" {
                for (v, mbit) in numbers.iter().chain([&200.0]).enumerate() {
                    calls.w.own_line.insert(v as u64, (mbit * 125_000.0, 0.0));
                }
            }
            if kind == "tcp" {
                calls.w.over_tcp(10.0, true);
            }
            let read = calls.run(|w| match kind {
                "falls" => {
                    w.run_until_us(5 * SEC);
                    w.ways[0].rate = way.rate / 2.0;
                }
                "rises" => {
                    w.ways[0].rate = way.rate / 2.0;
                    w.run_until_us(5 * SEC);
                    w.ways[0].rate = way.rate;
                }
                "wavers" => {
                    for n in 0..60 {
                        w.ways[0].rate = way.rate * (0.5 + 0.5 * w.random());
                        w.run_until_us(LOOKED_AT + n * SEC / 10);
                    }
                }
                "other" => w.others_until_us(1, 7 * SEC),
                "bursts" => {
                    // Somebody else sends something every now and then.
                    for n in 0..6 {
                        let after = (w.random() * 400_000.0) as u64;
                        w.run_until_us(LOOKED_AT + n * SEC + after);
                        let now = w.now_us();
                        w.others_until_us(1, now + numbers[0] as u64 * 1_000);
                    }
                }
                _ => {}
            });
            show(&case, &mut calls, read);
        }
    }
}
