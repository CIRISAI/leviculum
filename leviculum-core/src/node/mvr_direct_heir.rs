//! mvr: a direct path whose first link is closed, explored (+ciris,
//! leviculum#136).
//!
//! The two ends of a direct path do not see the same. Where one closes the link
//! the path was punched for, the other may have the next link up there already,
//! or have only just dialled it. [`run`] has two real nodes ([`World`]) dial
//! each other at a chosen time and one of them let the first link go at
//! another, and checks that no end keeps a link on a path the other has left,
//! and that both can dial each other afterwards.

extern crate std;

use std::collections::BTreeSet;
use std::format;
use std::string::String;
use std::vec::Vec;

use super::mvr_direct_return::{choices, Fate, Who, World, BOTH};
use crate::destination::DestinationHash;
use crate::link::{LinkId, LinkState};
use crate::memory_storage::MemoryStorage;
use crate::node::NodeEvent;
use crate::transport::TickOutput;

/// The destination at each end, and the key to dial it with.
type Dests = [(DestinationHash, [u8; 32]); 2];

/// How the first link leaves the path at one end.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    /// Its host closes it.
    Closes(Who),
    /// Its host takes it back to the relay.
    Retires(Who),
    /// The interface goes down.
    Loses(Who),
}

#[derive(Clone, Copy, Debug)]
struct Case {
    /// One-way delays.
    relay_ms: u64,
    direct_ms: u64,
    /// The path is up at one end for so long when the two times below begin.
    /// At 0 the first link has not moved yet.
    after_ms: u64,
    /// These ends dial the other, then.
    dials: [bool; 2],
    dial_ms: u64,
    scene: Scene,
    scene_ms: u64,
    /// The end that dialled proposes a path of its own for its link once that
    /// is up.
    proposes: bool,
    /// Both ends say something on every link they have up.
    talks: bool,
    /// These ends still go by the rule from before leviculum#136.
    old_rule: [bool; 2],
}

/// What a run did wrong, and what it did.
#[derive(Default, Debug)]
struct Ran {
    wrong: Vec<String>,
    /// How long each end had a link on a path the other had left, at a
    /// stretch.
    stranded: [u64; 2],
    /// How long after the dials every new link was up at each end.
    up: [Option<u64>; 2],
    /// Packets on the relay and on the direct path.
    packets: [usize; 2],
    log: Vec<String>,
}

fn dial(world: &mut World<MemoryStorage>, dests: &Dests, who: Who) -> LinkId {
    let (hash, key) = dests[who.other() as usize];
    let mut dialled = None;
    world.act(who, |node, _| {
        let (link, _, out) = node.connect(hash, &key).unwrap();
        dialled = Some(link);
        out
    });
    dialled.unwrap()
}

fn up(world: &World<MemoryStorage>, who: Who) -> BTreeSet<LinkId> {
    let links = world.end(who).node.links();
    links
        .filter(|(_, l)| l.state() == LinkState::Active)
        .map(|(id, _)| *id)
        .collect()
}

/// Whether the other end has the path of `who`'s direct interface `index` too,
/// and means to keep it.
fn both_have(world: &World<MemoryStorage>, who: Who, index: usize) -> bool {
    let here = world.end(who).direct.iter().find(|d| d.index == index);
    let mut there = world.end(who.other()).direct.iter();
    here.is_some_and(|h| there.any(|t| t.session == h.session && t.closes_at.is_none()))
}

/// Whether `who` has a link up on a direct path the other end has left.
fn is_stranded(world: &World<MemoryStorage>, who: Who) -> bool {
    let end = world.end(who);
    let mut links = end.node.links();
    links.any(|(_, l)| {
        l.state() == LinkState::Active
            && l.attached_interface()
                .is_some_and(|i| i != end.mesh && !both_have(world, who, i))
    })
}

/// Two ends with a link, and a direct path for it that is up at one end now.
fn punched(relay_ms: u64, direct_ms: u64) -> (World<MemoryStorage>, Dests) {
    let (mut world, dests) = World::of_two_that_dial(relay_ms, direct_ms);
    world.link = dial(&mut world, &dests, Who::A);
    world.run(8 * relay_ms + 1_000);
    assert_eq!(up(&world, Who::A), up(&world, Who::B));
    world.propose(Who::A);
    while BOTH.iter().all(|who| world.end(*who).direct.is_empty()) {
        world.run(5);
    }
    (world, dests)
}

/// One run of `case`, the packets on the relay and on the direct path (counted
/// from where its times begin) meeting `fates`.
fn run(case: Case, fates: [&[(usize, Fate)]; 2]) -> Ran {
    let (mut world, dests) = punched(case.relay_ms, case.direct_ms);
    for who in BOTH {
        world.end_mut(who).node.direct_links.legacy_close = case.old_rule[who as usize];
    }
    let first = world.link;
    world.run(case.after_ms);
    world.fates = fates[0].to_vec();
    world.counted = Some(0);
    world.direct_fates = fates[1].to_vec();
    world.counted_direct = Some(0);

    let begin = world.now;
    let mut ran = Ran::default();
    let mut dialled: Vec<(Who, LinkId)> = Vec::new();
    let (mut done, mut proposed) = (false, !case.proposes);
    let mut alone_since: [Option<u64>; 2] = [None; 2];
    let mut say_at = begin;
    let undisturbed = fates[0].is_empty() && fates[1].is_empty();
    // Past every wait of a link that carries nothing.
    let long = !undisturbed || case.old_rule != [false; 2];
    let end = begin + if long { 45_000 } else { 15_000 };
    while world.now < end {
        if dialled.is_empty() && world.now >= begin + case.dial_ms {
            for who in BOTH.into_iter().filter(|who| case.dials[*who as usize]) {
                dialled.push((who, dial(&mut world, &dests, who)));
            }
        }
        if !done && world.now >= begin + case.scene_ms {
            done = true;
            match case.scene {
                Scene::Closes(who) => world.act(who, |node, link| node.close_link(link)),
                // Refused where the link has not moved yet.
                Scene::Retires(who) => world.act(who, |node, link| {
                    node.retire_direct_link(link)
                        .unwrap_or_else(|_| TickOutput::empty())
                }),
                Scene::Loses(who) => world.lose_direct(who),
            }
        }
        if case.talks && world.now >= say_at {
            say_at += 1_000;
            for who in BOTH {
                for link in up(&world, who) {
                    world.act(who, |node, _| {
                        node.send_on_link(&link, &[0; 40])
                            .unwrap_or_else(|_| TickOutput::empty())
                    });
                }
            }
        }
        world.run(if world.now < begin + 5_000 { 10 } else { 100 });
        for who in BOTH {
            let i = who as usize;
            if is_stranded(&world, who) {
                let since = *alone_since[i].get_or_insert(world.now);
                ran.stranded[i] = ran.stranded[i].max(world.now - since);
            } else {
                alone_since[i] = None;
            }
            let new = up(&world, who).iter().filter(|id| **id != first).count();
            if ran.up[i].is_none() && !dialled.is_empty() && new >= dialled.len() {
                ran.up[i] = Some(world.now - begin - case.dial_ms);
            }
        }
        if let Some((who, link)) = dialled.first().copied().filter(|_| !proposed) {
            if up(&world, who).contains(&link) {
                proposed = true;
                world.act(who, |node, _| {
                    node.propose_direct_link(&link)
                        .unwrap_or_else(|_| TickOutput::empty())
                });
            }
        }
    }
    ran.packets = [world.counted.unwrap(), world.counted_direct.unwrap()];

    let slow = case.relay_ms.max(case.direct_ms);
    let [stranded, late] = if long {
        // As long as a path that carries nothing goes unnoticed, and a dial.
        [20_500 + case.direct_ms, 6 * slow + 25_000]
    } else if let Scene::Closes(_) = case.scene {
        // Until the word is there. A dial is not held up at all.
        [slow + 100, 3 * slow + 100]
    } else {
        // The word leaves with the driver's next call. A dial moves with it.
        [3 * slow + 1_000, 6 * slow + 2_100]
    };
    let event = |who: Who, is: &dyn Fn(&NodeEvent) -> bool| {
        let events = &world.end(who).events;
        events.iter().any(|(_, e)| is(e))
    };
    let closed = |who: Who, link: &LinkId| {
        event(
            who,
            &|e| matches!(e, NodeEvent::LinkClosed { link_id, .. } if link_id == link),
        )
    };
    let was_up = |who: Who, link: &LinkId| {
        event(
            who,
            &|e| matches!(e, NodeEvent::LinkEstablished { link_id, .. } if link_id == link),
        )
    };
    let mut kept = true;
    for (who, link) in &dialled {
        // A link that was up on the path goes with the path, and only then. A
        // dial goes another way.
        let goes = !matches!(case.scene, Scene::Closes(_)) && was_up(*who, link);
        let gone = closed(*who, link);
        kept &= !gone;
        if gone && !goes {
            ran.wrong.push(format!("the link of {who:?} is gone"));
        }
    }
    for who in BOTH {
        let i = who as usize;
        if ran.stranded[i] > stranded {
            ran.wrong
                .push(format!("{who:?} stranded for {}", ran.stranded[i]));
        }
        match ran.up[i] {
            Some(ms) if ms > late => ran.wrong.push(format!("{who:?} up after {ms}")),
            None if kept => ran.wrong.push(format!("{who:?} never up")),
            _ => {}
        }
        let here = world.end(who);
        for d in &here.direct {
            let mut links = here.node.links();
            if !links.any(|(_, l)| l.attached_interface() == Some(d.index)) {
                ran.wrong.push(format!("{who:?} keeps a path for nobody"));
            } else if !both_have(&world, who, d.index) {
                ran.wrong.push(format!("{who:?} is alone on a path"));
            }
        }
        let peer = dests[who.other() as usize].0;
        match here.node.transport.path(peer.as_bytes()) {
            None => ran.wrong.push(format!("{who:?} has no route")),
            Some(p) if p.interface_index == here.mesh => {}
            Some(p) if both_have(&world, who, p.interface_index) => {}
            Some(_) => ran.wrong.push(format!("{who:?} has a route to nowhere")),
        }
    }
    let new = BOTH.map(|who| {
        let mut links = up(&world, who);
        links.remove(&first);
        links
    });
    if new[0] != new[1] {
        ran.wrong.push(String::from("not the same links up"));
    }
    for who in BOTH {
        for (at, e) in &world.end(who).events {
            if let NodeEvent::LinkClosed {
                link_id, reason, ..
            } = e
            {
                let which = if *link_id == first { "first" } else { "second" };
                let at = *at as i64 - begin as i64;
                ran.log
                    .push(format!("{who:?}: {which} closed, {reason:?}, at {at}"));
            }
        }
    }
    ran
}

/// A fast direct path beside a fast relay, beside a slow one, and one slower
/// than the relay.
const DELAYS: [(u64, u64); 3] = [(75, 20), (600, 20), (75, 600)];

/// `scene` at either end beside each of `dials`, at pairs of times around the
/// move of the first link and long after it.
fn timings(scene: fn(Who) -> Scene, dials: &[[bool; 2]]) -> Vec<Case> {
    let mut cases = Vec::new();
    for (relay_ms, direct_ms) in DELAYS {
        let (r, d) = (relay_ms, direct_ms);
        let around = [2 * d + 5, 6 * d, r + d, 2 * (r + d)];
        let early = around
            .iter()
            .flat_map(|dial| around.map(|scene| (0, *dial, scene)));
        let settled = 3_000 + 4 * d;
        let apart = [0, d / 2, 2 * d + 5, 520, 2_100];
        let late = apart
            .iter()
            .flat_map(|ms| [(settled, 0, *ms), (settled, *ms, 0)]);
        for (after_ms, dial_ms, scene_ms) in early.chain(late) {
            for who in BOTH {
                cases.extend(dials.iter().map(|dials| Case {
                    relay_ms,
                    direct_ms,
                    after_ms,
                    dials: *dials,
                    dial_ms,
                    scene: scene(who),
                    scene_ms,
                    proposes: false,
                    talks: false,
                    old_rule: [false; 2],
                }));
            }
        }
    }
    cases
}

/// What went wrong in which of `cases`, and how many there were.
fn explore(cases: Vec<Case>) -> (Vec<String>, usize) {
    let runs = cases.len();
    let ran = cases.into_iter().map(|case| (case, run(case, [&[], &[]])));
    let wrong = ran
        .filter(|(_, ran)| !ran.wrong.is_empty())
        .map(|(case, ran)| format!("{case:?}: {:?}, {:?}", ran.wrong, ran.log))
        .collect();
    (wrong, runs)
}

/// [`explore`], and nothing may go wrong.
fn holds(cases: Vec<Case>) {
    let (wrong, runs) = explore(cases);
    assert!(
        wrong.is_empty(),
        "{} of {runs} runs: {wrong:#?}",
        wrong.len()
    );
}

/// leviculum#136: the link a path was punched for is closed, as the one too
/// many, at either end and at any time around the dial of the next one. The
/// next one comes up without delay and stays, and both ends have it on the same
/// path.
#[test]
fn a_path_is_kept_for_the_next_link() {
    let dials = [[true, false], [false, true], [true, true]];
    holds(timings(Scene::Closes, &dials));
}

/// The rule from before breaks what the test above holds the new one to. So the
/// exploration sees it.
#[test]
fn the_old_rule_leaves_a_link_on_a_path_the_peer_has_closed() {
    let cases = timings(Scene::Closes, &[[true, false], [false, true]]);
    let fast = cases.into_iter().filter(|c| c.relay_ms + c.direct_ms < 100);
    let (wrong, runs) = explore(
        fast.map(|case| Case {
            old_rule: [true; 2],
            ..case
        })
        .collect(),
    );
    assert!(wrong.len() * 2 > runs, "{} of {runs} runs", wrong.len());
}

/// leviculum#136, as it was seen: the link that was punched has not moved yet
/// at one end, here because it waits for the peer's word over the relay. The
/// next one is up on the path at both ends when the first is closed.
#[test]
fn a_link_that_is_closed_before_it_has_moved_leaves_its_path_to_the_next() {
    for who in BOTH {
        let case = Case {
            relay_ms: 600,
            direct_ms: 20,
            after_ms: 0,
            dials: [true, false],
            dial_ms: 65,
            scene: Scene::Closes(who),
            scene_ms: 250,
            proposes: false,
            talks: true,
            old_rule: [false; 2],
        };
        let ran = run(case, [&[], &[]]);
        assert_eq!(ran.wrong, Vec::<String>::new(), "{who:?} closes");
        let up = ran.up.map(|up| up.unwrap_or(u64::MAX));
        assert!(up.iter().all(|ms| *ms < 100), "{who:?} closes: {up:?}");
    }
}

/// leviculum#136: the next link gets a path of its own while the first link
/// leaves it the old one. It has one path in the end, at both ends the same,
/// and the other is closed.
#[test]
fn a_link_with_a_path_of_its_own_leaves_the_one_it_was_left() {
    let mut cases = Vec::new();
    for who in BOTH {
        for dials in [[true, false], [false, true]] {
            // From its proposal until it has moved.
            for scene_ms in [100, 400, 700, 900, 1_100, 1_500] {
                cases.push(Case {
                    relay_ms: 75,
                    direct_ms: 20,
                    after_ms: 3_000,
                    dials,
                    dial_ms: 0,
                    scene: Scene::Closes(who),
                    scene_ms,
                    proposes: true,
                    talks: false,
                    old_rule: [false; 2],
                });
            }
        }
    }
    holds(cases);
}

/// leviculum#136: the link that was left the path has no relay to go back to.
/// When its host takes it off the path it is closed, and the peer is told.
#[test]
fn a_link_that_was_left_the_path_ends_with_it_at_both_ends() {
    for who in BOTH {
        let (mut world, dests) = punched(75, 20);
        world.run(3_000);
        let next = dial(&mut world, &dests, Who::A);
        world.run(200);
        world.act(Who::B, |node, link| node.close_link(link));
        world.run(200);
        for who in BOTH {
            assert_eq!(up(&world, who), BTreeSet::from([next]), "{who:?}");
            assert!(world.end(who).node.direct_link_interface(&next).is_some());
        }
        world.act(who, |node, _| node.retire_direct_link(&next).unwrap());
        world.run(100);
        for end in BOTH {
            assert_eq!(up(&world, end), BTreeSet::new(), "{who:?} ends it: {end:?}");
        }
    }
}

/// leviculum#136: the path itself ends, by the host's word or by itself, while
/// the next link is being dialled over it. A link that is not up yet goes
/// another way, and one that is goes with the path, at both ends.
#[test]
fn a_dial_over_a_path_that_ends_goes_another_way() {
    let dials = [[true, false], [false, true]];
    holds(timings(Scene::Retires, &dials));
    holds(timings(Scene::Loses, &dials));
}

/// leviculum#136: such a dial goes out again once and then waits for its answer,
/// also where the other way has no room for it at that moment, as a radio
/// often has not. It is broadcast then, and used to spend all its tries at once.
#[test]
fn a_dial_that_lost_its_path_goes_out_again_once() {
    let on_the_relay = [0, 10_000].map(|busy_ms| {
        let (mut world, dests) = punched(75, 20);
        world.run(3_000);
        dial(&mut world, &dests, Who::A);
        world.counted = Some(0);
        let until = world.now + busy_ms;
        let a = world.end_mut(Who::A);
        a.node.set_interface_next_slot_ms(a.mesh, until);
        world.lose_direct(Who::A);
        world.run(50);
        world.counted.unwrap()
    });
    // The first link goes back as well.
    assert_eq!(on_the_relay, [3, 3]);
}

/// leviculum#136: the route over a direct path takes the place of the relay's,
/// and goes with the path. Both ends have the relay's again then, and a link
/// dialled later is up after three trips over the relay. Before, its request
/// had no route, and a relay passes on none that does not name it.
#[test]
fn the_peer_can_be_dialled_as_soon_as_the_path_has_ended() {
    for scene in [Scene::Closes, Scene::Retires, Scene::Loses] {
        for who in BOTH {
            for dials in [[true, false], [false, true]] {
                let case = Case {
                    relay_ms: 75,
                    direct_ms: 20,
                    after_ms: 3_000,
                    dials,
                    dial_ms: 3_000,
                    scene: scene(who),
                    scene_ms: 0,
                    proposes: false,
                    talks: false,
                    old_rule: [false; 2],
                };
                let ran = run(case, [&[], &[]]);
                assert_eq!(ran.wrong, Vec::<String>::new(), "{case:?}");
                let up = ran.up.map(|up| up.unwrap_or(u64::MAX));
                assert!(up.iter().all(|ms| *ms <= 3 * 75 + 20), "{case:?}: {up:?}");
                let old_rule = [true; 2];
                let before = run(Case { old_rule, ..case }, [&[], &[]]).up;
                let soon = before.iter().any(|up| up.is_some_and(|ms| ms < 20_000));
                assert!(!soon, "before, {case:?}: {before:?}");
            }
        }
    }
}

/// leviculum#136: one packet of either path is late or lost, whichever. An end
/// may then be alone on the path until it notices the silence there, and no
/// longer.
#[test]
fn no_end_stays_alone_on_a_path_whatever_is_late_or_lost() {
    for (scene, dial_ms, scene_ms) in [
        (Scene::Closes(Who::A), 0, 0),
        (Scene::Closes(Who::B), 0, 30),
        (Scene::Retires(Who::A), 0, 30),
        (Scene::Loses(Who::B), 0, 0),
    ] {
        let case = Case {
            relay_ms: 75,
            direct_ms: 20,
            after_ms: 3_000,
            dials: [true, false],
            dial_ms,
            scene,
            scene_ms,
            proposes: false,
            talks: true,
            old_rule: [false; 2],
        };
        let packets = run(case, [&[], &[]]).packets;
        assert!(packets.iter().all(|n| *n > 0), "{case:?}: {packets:?}");
        let [relayed, direct] = packets.map(|n| choices(0..n.min(12), 1));
        let relayed = relayed.iter().map(|fates| [&fates[..], &[]]);
        let direct = direct.iter().map(|fates| [&[][..], &fates[..]]);
        for fates in relayed.chain(direct) {
            let ran = run(case, fates);
            assert!(
                ran.wrong.is_empty(),
                "{case:?} {fates:?}: {:?}, {:?}",
                ran.wrong,
                ran.log
            );
        }
    }
}

/// The peer still goes by the old rule. It may close the path alone, and the
/// next link is lost then, as before. This end is not alone on the path for
/// longer than it takes to notice the silence there, and has a route to the
/// peer afterwards.
#[test]
fn beside_a_peer_from_before_this_end_does_not_stay_alone() {
    for peer in BOTH {
        for who in BOTH {
            for (dial_ms, scene_ms) in [(0, 0), (0, 30), (0, 200), (30, 0)] {
                let case = Case {
                    relay_ms: 75,
                    direct_ms: 20,
                    after_ms: 3_000,
                    dials: [true, false],
                    dial_ms,
                    scene: Scene::Closes(who),
                    scene_ms,
                    proposes: false,
                    talks: false,
                    old_rule: BOTH.map(|end| end == peer),
                };
                let mut ran = run(case, [&[], &[]]);
                let here = format!("{:?} ", peer.other());
                ran.wrong.retain(|wrong| wrong.starts_with(&here));
                assert!(ran.wrong.is_empty(), "{case:?}: {ran:?}");
            }
        }
    }
}
