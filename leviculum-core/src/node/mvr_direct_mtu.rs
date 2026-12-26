//! mvr: a link's MTU, learnt after the link moved onto its direct path
//! (+ciris, leviculum#133).
//!
//! The two ends hear at different moments what the path carries, tell each
//! other over a line with a delay, and go on sending what they cut for the MTU
//! each has right then; and either may go back to the relay before the other's
//! word has arrived. So this runs the two real nodes ([`World`]) through the
//! orders all that can happen in. After each run everything sent has arrived,
//! nothing went onto a path that does not carry it, and both ends are at the
//! same MTU.

extern crate std;

use std::format;
use std::string::String;
use std::vec::Vec;

use super::mvr_direct_return::{choices, Fate, Who, World, BOTH};
use crate::constants::MTU;
use crate::link::LinkId;
use crate::node::NodeEvent;
use crate::resource::{ResourceError, ResourceStrategy};
use crate::transport::TickOutput;

/// Resource sizes. Several of the sizes a path can have cut the same number of
/// parts of some, and only one of them of others.
const SIZES: [usize; 5] = [200, 1_300, 2_400, 3_400, 5_000];

#[derive(Clone, Copy, Debug)]
struct Case {
    /// What the link negotiated over its relay.
    relayed: u32,
    /// What each end's probe finds of its path before the move.
    finds: [Option<u32>; 2],
    /// What the path shows later, and how long after the interface came up.
    shows: [Option<(u64, u32)>; 2],
    /// One-way delays.
    relay_ms: u64,
    direct_ms: u64,
    /// This end's host takes the link back to the relay, that long after both
    /// ends had moved.
    leaves: Option<(Who, u64)>,
    /// These ends are from before leviculum#133.
    old: [bool; 2],
}

const CASE: Case = Case {
    // More than a datagram carries.
    relayed: 4_096,
    finds: [None; 2],
    shows: [None; 2],
    relay_ms: 75,
    direct_ms: 20,
    leaves: None,
    old: [false; 2],
};

impl Case {
    fn world(&self) -> World {
        let mut world = World::new(self.relay_ms, self.direct_ms);
        for who in BOTH {
            let i = who as usize;
            world.end_mut(who).node.direct_links.legacy_path_mtu = self.old[i];
            world.act(who, |node, link| {
                let link = *link;
                let l = node.links.get_mut(&link).unwrap();
                l.set_negotiated_mtu_for_test(self.relayed);
                node.set_resource_strategy(&link, ResourceStrategy::AcceptAll)
                    .unwrap();
                TickOutput::empty()
            });
        }
        self.path(&mut world);
        world
    }

    /// The path the next upgrade makes.
    fn path(&self, world: &mut World) {
        for who in BOTH {
            let i = who as usize;
            let (finds, shows) = (self.finds[i], self.shows[i]);
            let end = world.end_mut(who);
            (end.finds, end.shows) = (finds, shows);
            let most = finds.unwrap_or(MTU as u32);
            end.carries = shows.map_or(most, |(_, mtu)| mtu.max(most)) as usize;
        }
    }

    /// The MTU both ends come to on a path that stays.
    fn comes_to(&self) -> u32 {
        let carries = BOTH.map(|who| {
            let i = who as usize;
            let later = self.shows[i].filter(|_| self.old == [false; 2]);
            let found = self.finds[i].unwrap_or(MTU as u32);
            later.map_or(found, |(_, mtu)| mtu.max(found))
        });
        carries[0].min(carries[1]).min(self.relayed)
    }
}

/// The resources one end sends, one after the other.
struct Sender {
    who: Who,
    link: LinkId,
    left: Vec<usize>,
    sent: Vec<Vec<u8>>,
}

impl Sender {
    fn new(world: &World, who: Who, left: Vec<usize>) -> Self {
        Sender {
            who,
            link: world.link,
            left,
            sent: Vec::new(),
        }
    }

    fn poll(&mut self, world: &mut World) {
        let Some(size) = self.left.last() else { return };
        let mark = self.sent.len() * 2 + self.who as usize;
        let data: Vec<u8> = (0..*size).map(|i| (i * 7 + i / 251 + mark) as u8).collect();
        let node = &mut world.end_mut(self.who).node;
        match node.send_resource(&self.link, &data, None, false) {
            Ok((_, out)) => {
                self.left.pop();
                self.sent.push(data);
                world.act(self.who, |_, _| out);
            }
            Err(ResourceError::TransferInProgress) => {}
            Err(e) => panic!("{:?}: {e:?}", self.who),
        }
    }

    /// What is wrong with what the other end got of it.
    fn not_carried(&self, world: &World) -> Option<String> {
        let got: Vec<&Vec<u8>> = world
            .end(self.who.other())
            .events
            .iter()
            .filter_map(|(_, e)| match e {
                NodeEvent::ResourceCompleted {
                    data,
                    is_sender: false,
                    ..
                } => Some(data),
                _ => None,
            })
            .collect();
        let sizes = |all: &[&Vec<u8>]| -> Vec<usize> { all.iter().map(|d| d.len()).collect() };
        let sent: Vec<&Vec<u8>> = self.sent.iter().collect();
        (got != sent || !self.left.is_empty()).then(|| {
            format!(
                "{:?} sent {:?} and has {:?} left, {:?} arrived",
                self.who,
                sizes(&sent),
                self.left,
                sizes(&got)
            )
        })
    }
}

fn mtus(world: &World) -> [u32; 2] {
    BOTH.map(|who| world.end(who).node.links[&world.link].negotiated_mtu())
}

/// One run: a proposal, and `sends_at` after it both ends start to send
/// resources, those of `SIZES` from `first` on. What went wrong.
fn run(case: Case, sends_at: u64, first: usize, fates: &[(usize, Fate)]) -> Vec<String> {
    let mut world = case.world();
    world.fates = fates.to_vec();
    world.counted = Some(0);
    let sizes = |from: usize| Vec::from([0, 1].map(|i| SIZES[(from + i) % SIZES.len()]));
    let mut senders = [(Who::A, first), (Who::B, first + 3)]
        .map(|(who, from)| Sender::new(&world, who, sizes(from)));
    let start = world.now;
    world.propose(Who::A);
    let mut leaves = case.leaves;
    let mut moved = None;
    // The last of it: a transfer that lost its advertisement or its proof to a
    // path that is given up starts again after seconds.
    while world.now < start + 90_000 {
        let ends = moved.filter(|_| leaves.is_none());
        let done = ends.is_some_and(|at| world.now > at + 2_000);
        if done && senders.iter().all(|s| s.not_carried(&world).is_none()) {
            break;
        }
        world.run(if done { 100 } else { 5 });
        if world.now >= start + sends_at {
            for sender in &mut senders {
                sender.poll(&mut world);
            }
        }
        if moved.is_none() && BOTH.iter().all(|who| world.is_direct(*who)) {
            moved = Some(world.now);
        }
        if let (Some((who, after)), Some(moved)) = (leaves, moved) {
            if world.now >= moved + after {
                leaves = None;
                world.act(who, |node, link| node.retire_direct_link(link).unwrap());
            }
        }
    }
    let mut wrong: Vec<String> = world.closed().into_iter().collect();
    if fates.is_empty() && moved.is_none() {
        wrong.push("the link never moved".into());
    }
    wrong.extend(senders.iter().filter_map(|s| s.not_carried(&world)));
    if !world.oversize.is_empty() {
        wrong.push(format!("too large for the path: {:?}", world.oversize));
    }
    let [a, b] = mtus(&world);
    let stayed = fates.is_empty() && case.leaves.is_none();
    if a != b || (stayed && a != case.comes_to()) {
        wrong.push(format!("the MTU is {a} at A and {b} at B"));
    }
    wrong
}

/// When, after a proposal, resources can start and meet the move, the first
/// words about the path and the way back in every order.
fn moments(case: Case) -> impl Iterator<Item = u64> {
    let mut world = case.world();
    let start = world.now;
    let both = world.upgrade().expect("both ends on the direct path") - start;
    let trip = 2 * (case.relay_ms + case.direct_ms);
    (both.saturating_sub(trip + 50)..both + trip + 300).step_by(50)
}

/// Runs `cases` with resources starting at each of their [`moments`]. `vary`
/// makes of a case what the n-th run is to be.
fn holds(cases: &[Case], vary: impl Fn(usize, Case) -> Case) {
    let mut wrong = Vec::new();
    let mut runs = 0;
    for case in cases {
        for sends_at in moments(*case) {
            let case = vary(runs, *case);
            let bad = run(case, sends_at, runs, &[]);
            runs += 1;
            if !bad.is_empty() {
                wrong.push(format!("{case:?} from {sends_at} ms on: {bad:?}"));
            }
        }
    }
    let shown = &wrong[..wrong.len().min(8)];
    assert!(
        wrong.is_empty(),
        "{} of {runs} runs: {shown:#?}",
        wrong.len()
    );
}

/// When an end hears more of its path, after its interface came up: at once
/// (an answer that was late), around the time the peer's words are on their
/// way, much later, or never.
const HEARD: [Option<u64>; 4] = [Some(0), Some(90), Some(400), None];

/// Every case of what the probes find and the ends hear later: neither knows
/// its path at first, one does not, or each knows a part of it.
fn cases() -> Vec<Case> {
    let hears = |at: Option<u64>| at.map(|at| (at, 1_400));
    let mut all = Vec::new();
    for a in HEARD.map(hears) {
        for b in HEARD.map(hears) {
            all.push(Case {
                shows: [a, b],
                ..CASE
            });
        }
        for (finds, shows) in [
            ([None, Some(1_400)], [a, None]),
            ([Some(1_400), None], [None, a]),
            ([Some(1_232), Some(1_280)], [a, hears(Some(90))]),
        ] {
            all.push(Case {
                finds,
                shows,
                ..CASE
            });
        }
    }
    all
}

/// Which end goes back to the relay, and how long after the move, in the n-th
/// run.
fn leaves(n: usize) -> Option<(Who, u64)> {
    Some((BOTH[n % 2], [0, 30, 100, 180, 420][n / 2 % 5]))
}

/// leviculum#133: whenever an end hears that its path carries more, both come
/// to the smaller of the two, and what they send meanwhile arrives.
#[test]
fn both_ends_come_to_what_the_path_carries() {
    holds(&cases(), |_, case| case);
}

/// And if one of them goes back to the relay in the middle of it, there too.
#[test]
fn a_link_that_goes_back_meanwhile_keeps_one_mtu() {
    holds(&cases(), |n, case| Case {
        leaves: leaves(n),
        ..case
    });
}

/// An end from before leviculum#133 is never told, and its link stays at what
/// the COMPLETEs agreed, at both ends.
#[test]
fn a_link_with_an_older_peer_keeps_the_mtu_it_moved_at() {
    let all = cases();
    let some: Vec<Case> = all.iter().step_by(3).copied().collect();
    for old in [[true, false], [false, true]] {
        holds(&some, |n, case| Case {
            old,
            leaves: leaves(n).filter(|_| n % 3 == 0),
            ..case
        });
    }
}

/// Whatever one packet meets on the relay: held up for seconds or lost, it may
/// end an upgrade that one end has moved on, and both ends still come to one
/// MTU, and all that was sent arrives.
#[test]
fn one_mtu_whatever_is_late_or_lost_on_the_relay() {
    for (shows, sends_at) in [
        // Both hear it as they come up, before their words have arrived.
        ([Some((0, 1_400)), Some((0, 1_400))], 0),
        ([None, Some((0, 1_400))], 1_150),
        ([Some((30, 1_400)), None], 1_150),
    ] {
        for finds in [[None; 2], [None, Some(1_400)], [Some(1_400), None]] {
            let case = Case {
                finds,
                shows,
                ..CASE
            };
            let mut world = case.world();
            world.counted = Some(0);
            world.upgrade().expect("both ends on the direct path");
            let packets = world.counted.unwrap();
            assert!(packets >= 10, "{packets}");
            for (n, fates) in choices(0..packets, 1).into_iter().enumerate() {
                let wrong = run(case, sends_at, n, &fates);
                assert!(wrong.is_empty(), "{case:?} {fates:?}: {wrong:?}");
            }
        }
    }
}

/// A link whose next upgrade finds another path comes to the MTU of that one,
/// up or down; with an older peer it only ever comes down.
#[test]
fn the_next_path_sets_the_mtu_anew() {
    let paths = [Some(1_400), Some(1_232), None];
    for old in [[false; 2], [true, false], [false, true]] {
        for (first, next) in paths
            .into_iter()
            .flat_map(|first| paths.map(|next| (first, next)))
        {
            let [first, next] = [first, next].map(|carries| Case {
                finds: [carries, Some(1_400)],
                old,
                ..CASE
            });
            let mut world = first.world();
            world.upgrade().expect("both ends on the direct path");
            assert_eq!(mtus(&world), [first.comes_to(); 2], "{first:?}");
            world.act(Who::B, |b, link| b.retire_direct_link(link).unwrap());
            world.run(crate::node::PROPOSAL_COOLDOWN_MS + 1_000);
            assert_eq!(mtus(&world), [first.comes_to(); 2], "on the relay again");

            next.path(&mut world);
            // An older end misreads what was cut for the first path once it is
            // on the next one, so there is nothing under way with one.
            let new = old == [false; 2];
            let sizes = |size: usize| std::vec![SIZES[size]; if new { 4 } else { 0 }];
            let mut senders =
                [(Who::A, 2), (Who::B, 4)].map(|(who, size)| Sender::new(&world, who, sizes(size)));
            world.propose(Who::A);
            for _ in 0..1_200 {
                world.run(5);
                for sender in &mut senders {
                    sender.poll(&mut world);
                }
            }
            for sender in &senders {
                assert_eq!(sender.not_carried(&world), None, "{first:?} {next:?}");
            }
            let expect = if new {
                next.comes_to()
            } else {
                next.comes_to().min(first.comes_to())
            };
            assert_eq!(mtus(&world), [expect; 2], "{first:?} {next:?}");
            assert_eq!(world.oversize, []);
        }
    }
}

/// An end that said its punch came through, and lost the punched interface
/// before the peer's word was there, follows a peer that moved on its own, and
/// each reads what the other cut for the MTU it had right then.
#[test]
fn an_end_that_lost_its_interface_while_it_waited_follows_the_peer() {
    let mut world = CASE.world();
    world.counted = Some(0);
    world.upgrade().expect("both ends on the direct path");
    let packets = world.counted.unwrap();
    let mut waited = 0;
    for fates in choices(0..packets, 1) {
        for who in BOTH {
            let mut world = CASE.world();
            world.counted = Some(0);
            world.fates.clone_from(&fates);
            world.propose(Who::A);
            let start = world.now;
            let alone = |w: &World| w.is_direct(who.other()) && !w.is_direct(who);
            while world.now < start + 10_000 && !alone(&world) {
                world.run(5);
            }
            if !alone(&world) {
                continue;
            }
            waited += 1;
            world.lose_direct(who);
            let mut senders = BOTH.map(|who| Sender::new(&world, who, SIZES.to_vec()));
            for _ in 0..12_000 {
                world.run(5);
                for sender in &mut senders {
                    sender.poll(&mut world);
                }
            }
            for sender in &senders {
                assert_eq!(sender.not_carried(&world), None, "{who:?} {fates:?}");
            }
            let [a, b] = mtus(&world);
            assert_eq!(a, b, "{who:?} lost it, {fates:?}");
            assert_eq!(world.closed(), None);
        }
    }
    assert!(waited > 0, "an end waited alone");
}

/// The same where the peer is from before leviculum#133 and an earlier path was
/// narrower than this one: such a peer never raises its link, so this end must
/// not follow its late word up.
#[test]
fn an_older_peers_late_word_raises_nothing() {
    let mut waited = [0; 2];
    for who in BOTH {
        let mut old = [true; 2];
        old[who as usize] = false;
        let narrow = Case { old, ..CASE };
        let wide = Case {
            finds: [Some(1_400); 2],
            ..narrow
        };
        for fates in choices(0..12, 1) {
            let mut world = narrow.world();
            world.upgrade().expect("both ends on the direct path");
            world.act(Who::B, |b, link| b.retire_direct_link(link).unwrap());
            world.run(crate::node::PROPOSAL_COOLDOWN_MS + 1_000);
            assert_eq!(mtus(&world), [500; 2], "on the relay again");

            wide.path(&mut world);
            world.counted = Some(0);
            world.fates.clone_from(&fates);
            world.propose(Who::A);
            let start = world.now;
            let alone = |w: &World| w.is_direct(who.other()) && !w.is_direct(who);
            while world.now < start + 10_000 && !alone(&world) {
                world.run(5);
            }
            if !alone(&world) {
                continue;
            }
            waited[who as usize] += 1;
            world.lose_direct(who);
            world.run(30_000);
            assert_eq!(mtus(&world), [500; 2], "{who:?} lost it, {fates:?}");
        }
    }
    assert!(waited.iter().all(|n| *n > 0), "{waited:?} waited alone");
}

/// A link never comes to more than its relay carries, for it may go back there
/// any time with everything it has on its way.
#[test]
fn a_link_stays_within_what_its_relay_carries() {
    for relayed in [500, 1_064, 1_300] {
        let case = Case {
            relayed,
            shows: [Some((0, 1_400)), Some((90, 1_400))],
            ..CASE
        };
        holds(&[case], |_, case| case);
        holds(&[case], |n, case| Case {
            leaves: leaves(n),
            ..case
        });
    }
}

/// The word about the path waits like any other where the link is busy, and is
/// not forgotten with the upgrade it follows.
#[test]
fn a_busy_link_hears_of_its_path_too() {
    for shows in [
        [Some((0, 1_400)), Some((0, 1_400))],
        [Some((90, 1_400)), Some((0, 1_400))],
    ] {
        for every in [15, 40, 90] {
            let case = Case { shows, ..CASE };
            let mut world = case.world();
            world.say_every = Some(every);
            world.upgrade().expect("both ends on the direct path");
            world.run(3_000);
            world.say_every = None;
            world.run(3_000);
            assert_eq!(world.not_carried(), Vec::<String>::new());
            assert_eq!(mtus(&world), [1_400; 2], "{case:?}, every {every} ms");
        }
    }
}
