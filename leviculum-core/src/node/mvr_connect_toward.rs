//! mvr (leviculum#72): a dial toward one neighbour is heard by that neighbour
//! and by nobody else.
//!
//! The dialler has three lines. The neighbour on [`A`] has two destinations:
//! one it announces, which is how the dialler knows it, and one it never
//! announces, which the dialler works out for itself and dials. Every frame the
//! dialler hands to a line is kept, and the question is always the same: which
//! lines carried the hidden hash.
//!
//! A dial is more than its first request. It is repeated, it may find its line
//! gone, and a node that gives up on one asks everybody for the way. The tests
//! before the last take these one by one; [`no_order_of_events_leaks_the_dial`]
//! runs every short sequence of them over the real node.

extern crate std;

use std::collections::BTreeSet;
use std::format;
use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::constants::{LINK_REQUEST_MAX_RETRIES, MTU, TRUNCATED_HASHBYTES};
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::link::{LinkCloseReason, LinkId, LinkState};
use crate::memory_storage::MemoryStorage;
use crate::node::{ConnectTowardError, NextHop, NodeCore, NodeCoreBuilder, NodeEvent, Teardown};
use crate::packet::{HeaderType, Packet, PacketType, TransportType};
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::traits::{Clock, Storage};
use crate::transport::{Action, InterfaceId, TickOutput};
use crate::DestinationHash;

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;
type Hash = [u8; TRUNCATED_HASHBYTES];

/// The line the neighbour is on, and two with bystanders.
const A: usize = 0;
const B: usize = 1;
const C: usize = 2;

const RELAY: Hash = [0x5e; TRUNCATED_HASHBYTES];

/// Longer than one request waits for its answer, shorter than two do.
const ONE_TRY_MS: u64 = 16_000;

/// The requests of one dial that nobody answers.
const TRIES: usize = 1 + LINK_REQUEST_MAX_RETRIES as usize;

/// RNS.Destination.hash(None, "rnstransport", "path", "request").
const PATH_REQUEST_DEST: Hash = [
    0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27, 0x61,
];

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Announce,
    PathRequest,
    LinkRequest,
    Other,
}

impl Kind {
    fn of(frame: &[u8]) -> Self {
        match Packet::unpack(frame) {
            Ok(p) if p.flags.packet_type == PacketType::Announce => Kind::Announce,
            Ok(p) if p.destination_hash == PATH_REQUEST_DEST => Kind::PathRequest,
            Ok(p) if p.flags.packet_type == PacketType::LinkRequest => Kind::LinkRequest,
            _ => Kind::Other,
        }
    }
}

/// The keys, which a test with many runs makes once.
struct Keys {
    dialler: Identity,
    neighbour: Identity,
}

impl Keys {
    fn new() -> Self {
        Self {
            dialler: Identity::generate(&mut OsRng),
            neighbour: Identity::generate(&mut OsRng),
        }
    }
}

/// One of the neighbour's destinations: `"member"`, which it announces, or
/// `"hidden"`, which it does not.
fn destination(neighbour: &Identity, aspect: &str) -> Destination {
    Destination::new(
        Some(neighbour.clone()),
        Direction::In,
        DestinationType::Single,
        "mvr72",
        &[aspect],
    )
    .unwrap()
}

fn node(identity: &Identity, transport: bool, lines: &[usize]) -> Node {
    let mut node = NodeCoreBuilder::new()
        .identity(identity.clone())
        .enable_transport(transport)
        .build(
            OsRng,
            MockClock::new(TEST_TIME_MS),
            MemoryStorage::with_defaults(),
        );
    for line in lines {
        node.set_interface_name(*line, format!("line{line}"));
    }
    node
}

fn packed(packet: Packet) -> Vec<u8> {
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// What `out` puts on each of `lines`, with the peer it is for if it says one.
fn on_the_wire(out: &TickOutput, lines: &BTreeSet<usize>) -> Vec<Sent> {
    let mut sent = Vec::new();
    for action in &out.actions {
        match action {
            Action::SendPacket { iface, data, peer } => sent.push(Sent {
                line: iface.0,
                peer: *peer,
                frame: data.clone(),
            }),
            Action::Broadcast {
                data,
                exclude_iface,
                exclude_ifaces,
                ..
            } => sent.extend(
                lines
                    .iter()
                    .filter(|line| {
                        *exclude_iface != Some(InterfaceId(**line))
                            && !exclude_ifaces.contains(&InterfaceId(**line))
                    })
                    .map(|line| Sent {
                        line: *line,
                        peer: None,
                        frame: data.clone(),
                    }),
            ),
        }
    }
    sent
}

struct Sent {
    line: usize,
    peer: Option<Hash>,
    frame: Vec<u8>,
}

struct World {
    dialler: Node,
    neighbour: Node,
    identity: Identity,
    member: DestinationHash,
    hidden: DestinationHash,
    key: [u8; 32],
    lines: BTreeSet<usize>,
    /// What each of the dialler's lines was handed, in order.
    wire: Vec<Sent>,
    /// How much of it the neighbour has read.
    read: usize,
    events: Vec<NodeEvent>,
}

impl World {
    fn new(keys: &Keys, transport: bool) -> Self {
        let lines = BTreeSet::from([A, B, C]);
        let mut neighbour = node(&keys.neighbour, false, &[0]);
        let member = destination(&keys.neighbour, "member");
        let hidden = destination(&keys.neighbour, "hidden").never_announced();
        let world = Self {
            dialler: node(&keys.dialler, transport, &[A, B, C]),
            identity: keys.neighbour.clone(),
            member: *member.hash(),
            hidden: *hidden.hash(),
            key: keys.neighbour.ed25519_verifying().to_bytes(),
            lines,
            wire: Vec::new(),
            read: 0,
            events: Vec::new(),
            neighbour: {
                neighbour.register_destination(member);
                neighbour.register_destination(hidden);
                neighbour
            },
        };
        assert_ne!(world.member, world.hidden);
        world
    }

    /// The usual case: the neighbour's announce has been heard on [`A`].
    fn with_the_neighbour_heard(keys: &Keys, transport: bool) -> Self {
        let mut world = Self::new(keys, transport);
        world.hears("member", A);
        world
    }

    fn now(&self) -> u64 {
        self.dialler.transport().clock().now_ms()
    }

    fn tap(&mut self, out: TickOutput) {
        self.wire.extend(on_the_wire(&out, &self.lines));
        self.events.extend(out.events);
    }

    /// Time passes, with the timers a driver would run every `step` of it.
    fn pass_in_steps(&mut self, ms: u64, step: u64) {
        let end = self.now() + ms;
        while self.now() < end {
            let step = step.min(end - self.now());
            self.dialler.transport().clock().advance(step);
            self.neighbour.transport().clock().advance(step);
            let out = self.dialler.handle_timeout();
            self.tap(out);
        }
    }

    fn pass(&mut self, ms: u64) {
        self.pass_in_steps(ms, 250);
    }

    /// An announce of one of the neighbour's destinations, later than any
    /// before it. `passed_on`: how many relays it came through.
    fn an_announce(&mut self, aspect: &str, passed_on: u8) -> Vec<u8> {
        self.dialler.transport().clock().advance(1_000);
        self.neighbour.transport().clock().advance(1_000);
        let now = self.now();
        let mut packet = destination(&self.identity, aspect)
            .announce(None, &mut OsRng, now, now / 1_000)
            .unwrap();
        if passed_on > 0 {
            packet.hops = passed_on;
            packet.transport_id = Some(RELAY);
            packet.flags.header_type = HeaderType::Type2;
            packet.flags.transport_type = TransportType::Transport;
        }
        packed(packet)
    }

    fn hears(&mut self, aspect: &str, line: usize) {
        self.hears_from_afar(aspect, line, 0);
    }

    fn hears_from_afar(&mut self, aspect: &str, line: usize, passed_on: u8) {
        let frame = self.an_announce(aspect, passed_on);
        let out = self.dialler.handle_packet(InterfaceId(line), &frame);
        self.tap(out);
    }

    fn dial(&mut self, hop: NextHop, budget_ms: Option<u32>) -> Result<LinkId, ConnectTowardError> {
        let (link, out) = self
            .dialler
            .connect_toward(self.hidden, &self.key, hop, budget_ms)?;
        self.tap(out);
        Ok(link)
    }

    fn dial_the_neighbour(&mut self) -> LinkId {
        self.dial(NextHop::Neighbour(self.member), None).unwrap()
    }

    /// The same dial the way it was made before.
    fn dial_by_connect(&mut self) -> LinkId {
        let (link, _, out) = self.dialler.connect(self.hidden, &self.key).unwrap();
        self.tap(out);
        link
    }

    /// The neighbour reads what its line has carried and answers. The answers
    /// arrive on `line`.
    fn the_neighbour_answers_on(&mut self, line: usize) {
        loop {
            let unread: Vec<Vec<u8>> = self.wire[self.read..]
                .iter()
                .filter(|sent| sent.line == A)
                .map(|sent| sent.frame.clone())
                .collect();
            self.read = self.wire.len();
            if unread.is_empty() {
                return;
            }
            for frame in unread {
                let out = self.neighbour.handle_packet(InterfaceId(0), &frame);
                for answer in on_the_wire(&out, &BTreeSet::from([0])) {
                    let out = self.dialler.handle_packet(InterfaceId(line), &answer.frame);
                    self.tap(out);
                }
            }
        }
    }

    /// What its line has carried so far never reaches the neighbour.
    fn the_line_loses_it(&mut self) {
        self.read = self.wire.len();
    }

    /// The frames that carried the hidden hash, and where.
    fn told(&self) -> Vec<(Kind, usize)> {
        self.wire
            .iter()
            .filter(|sent| {
                sent.frame
                    .windows(TRUNCATED_HASHBYTES)
                    .any(|w| w == self.hidden.as_bytes())
            })
            .map(|sent| (Kind::of(&sent.frame), sent.line))
            .collect()
    }

    /// [`told`](Self::told) without the announces of the hidden destination
    /// that a test had the dialler hear and, on a relay, pass on.
    fn told_by_the_dial(&self) -> Vec<(Kind, usize)> {
        let mut told = self.told();
        told.retain(|(kind, _)| *kind != Kind::Announce);
        told
    }

    fn is_up(&self, link: LinkId) -> bool {
        self.dialler
            .link(&link)
            .is_some_and(|l| l.state() == LinkState::Active)
    }

    fn closed(&self, link: LinkId) -> Option<LinkCloseReason> {
        self.events.iter().find_map(|event| match event {
            NodeEvent::LinkClosed {
                link_id, reason, ..
            } if *link_id == link => Some(*reason),
            _ => None,
        })
    }
}

/// The issue's first case. The neighbour is known by the destination it
/// announces, the dial goes there, and the link comes up on that line.
#[test]
fn only_the_named_neighbour_hears_the_dial() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        assert_eq!(
            world.told(),
            [(Kind::LinkRequest, A)],
            "transport={transport}"
        );

        world.the_neighbour_answers_on(A);
        assert!(world.is_up(link), "transport={transport}");
        let on = world.dialler.link(&link).unwrap().attached_interface();
        assert_eq!(on, Some(A));

        // The neighbour falls silent, and the link goes the way of any other.
        world.pass(3_600_000);
        assert_eq!(world.closed(link), Some(LinkCloseReason::Stale));
        assert_eq!(world.told(), [(Kind::LinkRequest, A)]);
    }
}

/// The issue's second case: no way to the named hop, no request.
#[test]
fn with_no_way_to_the_neighbour_nothing_is_sent() {
    type Happened = fn(&mut World);
    let ways: [(&str, Happened); 5] = [
        ("never heard of", |_| {}),
        ("not heard of for too long", |world| {
            world.hears("member", A);
            let path = world.dialler.transport().path(world.member.as_bytes());
            let left = path.unwrap().expires_ms - world.now();
            // The table is swept by a timer that has not run yet.
            world.dialler.transport().clock().advance(left);
        }),
        ("its line has no carrier", |world| {
            world.hears("member", A);
            world.dialler.transport.set_interface_online(A, false);
        }),
        ("its line is down", |world| {
            world.hears("member", A);
            let out = world.dialler.handle_interface_down(InterfaceId(A));
            world.tap(out);
        }),
        ("its line is gone", |world| {
            world.hears("member", A);
            let out = world
                .dialler
                .handle_interface_teardown(InterfaceId(A), Teardown::Final);
            world.tap(out);
        }),
    ];
    let keys = Keys::new();
    for transport in [false, true] {
        for (what, happened) in ways {
            let mut world = World::new(&keys, transport);
            happened(&mut world);
            world.wire.clear();

            let dialled = world.dial(NextHop::Neighbour(world.member), None);
            assert_eq!(dialled, Err(ConnectTowardError::NoRouteToHop), "{what}");
            world.pass(120_000);
            assert_eq!(world.told(), [], "{what}, transport={transport}");
            if !transport {
                // An end node has nothing else to say either.
                assert!(world.wire.is_empty(), "{what}");
            }
            assert!(world.dialler.link_list().is_empty(), "{what}");
        }
    }
}

/// Nobody answers: every repeat goes where the first one went, and when the
/// node gives up it does not ask around for the way.
#[test]
fn a_silent_neighbour_is_asked_again_and_nobody_else_is() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        world.pass(120_000);
        assert_eq!(world.closed(link), Some(LinkCloseReason::Timeout));
        assert_eq!(
            world.told(),
            [(Kind::LinkRequest, A); TRIES],
            "transport={transport}"
        );
        world.pass(600_000);
        assert_eq!(world.told().len(), TRIES, "transport={transport}");
    }
}

/// What the tests here are measured against: the same dial by `connect`, in the
/// same world.
#[test]
fn the_same_dial_by_connect_is_heard_everywhere() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        world.dial_by_connect();
        world.pass(120_000);
        let told = world.told();
        for line in [A, B, C] {
            let requests = told
                .iter()
                .filter(|t| **t == (Kind::LinkRequest, line))
                .count();
            assert_eq!(requests, TRIES, "line {line}, transport={transport}");
        }
        // Only an end node asks for the way when it gives up.
        assert_eq!(
            told.contains(&(Kind::PathRequest, B)),
            !transport,
            "transport={transport}"
        );
    }
}

/// The first request is lost. The second reaches the neighbour, and the link
/// the host was given comes up.
#[test]
fn a_lost_request_is_repeated_to_the_same_neighbour() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        world.the_line_loses_it();
        world.pass(ONE_TRY_MS);
        world.the_neighbour_answers_on(A);
        assert!(world.is_up(link), "transport={transport}");
        assert_eq!(world.told(), [(Kind::LinkRequest, A); 2]);
    }
}

/// A host that sets the time for the hop gets one request, and its answer when
/// the time is up.
#[test]
fn a_budget_is_one_request_and_ends_on_time() {
    const BUDGET_MS: u32 = 3_000;
    let keys = Keys::new();
    let mut world = World::with_the_neighbour_heard(&keys, false);
    let started = world.now();
    let link = world
        .dial(NextHop::Neighbour(world.member), Some(BUDGET_MS))
        .unwrap();
    let ends = world.dialler.next_deadline().unwrap() - started;
    let longest = world
        .dialler
        .link(&link)
        .unwrap()
        .establishment_timeout_ms_with(core::num::NonZeroU32::new(BUDGET_MS));
    assert_eq!(ends, longest, "the driver sleeps until the node's deadline");

    world.pass(longest + 250);
    assert_eq!(world.closed(link), Some(LinkCloseReason::Timeout));
    world.pass(120_000);
    assert_eq!(world.told(), [(Kind::LinkRequest, A)]);
}

/// The path table has a way to the destination itself, over a line the host did
/// not name: an old announce that somebody replays, or another node with its
/// key. It is not taken, neither at once nor for a repeat, and it is not
/// thrown away for the failure of a dial that never used it. Nor does a
/// request name the relay it leads through: the neighbour takes it for its own.
#[test]
fn a_way_to_the_destination_itself_is_not_taken() {
    let keys = Keys::new();
    for (transport, passed_on) in [(false, 0), (false, 1), (true, 0), (true, 1)] {
        for before_the_dial in [true, false] {
            let mut world = World::with_the_neighbour_heard(&keys, transport);
            if before_the_dial {
                world.hears_from_afar("hidden", B, passed_on);
            }
            let link = world.dial_the_neighbour();
            if !before_the_dial {
                world.hears_from_afar("hidden", B, passed_on);
            }
            let hidden = *world.hidden.as_bytes();
            let way = world.dialler.transport().path(&hidden).unwrap();
            assert_eq!((way.interface_index, way.hops), (B, passed_on + 1));

            world.pass(120_000);
            assert_eq!(world.closed(link), Some(LinkCloseReason::Timeout));
            assert_eq!(world.told_by_the_dial(), [(Kind::LinkRequest, A); TRIES]);
            assert!(world.dialler.transport().path(&hidden).is_some());

            for lost in [false, true] {
                world.the_line_loses_it();
                let link = world.dial_the_neighbour();
                if lost {
                    world.the_line_loses_it();
                    world.pass(ONE_TRY_MS);
                }
                world.the_neighbour_answers_on(A);
                assert!(world.is_up(link), "passed_on={passed_on}, lost={lost}");
            }
        }
    }
}

/// A hop behind another node would have to be asked for by that node, which has
/// no way to a destination nobody announces: see
/// [`a_neighbour_that_does_not_have_it_tells_nobody`] for what it does then.
#[test]
fn a_hop_behind_another_node_is_refused() {
    let keys = Keys::new();
    for transport in [false, true] {
        for passed_on in [1, 2, 5] {
            let mut world = World::new(&keys, transport);
            world.hears_from_afar("member", A, passed_on);
            world.wire.clear();
            let hops = passed_on + 1;
            assert_eq!(
                world.dial(NextHop::Neighbour(world.member), None),
                Err(ConnectTowardError::HopNotDirect { hops })
            );
            world.pass(120_000);
            assert_eq!(world.told(), [], "transport={transport}");
        }
    }
}

/// A client of a shared instance: what the instance itself has is next to it,
/// what is one hop from the instance is behind it.
#[test]
fn behind_a_shared_instance_is_behind_another_node() {
    let keys = Keys::new();
    let mut world = World::new(&keys, false);
    world.dialler.set_interface_shared_instance(Some(A));
    world.hears("member", A);
    let link = world.dial_the_neighbour();
    world.the_neighbour_answers_on(A);
    assert!(world.is_up(link));
    assert_eq!(world.told(), [(Kind::LinkRequest, A)]);
    // The hop to the instance does not count, and the answer agrees.
    assert_eq!(world.dialler.link(&link).unwrap().hops(), 0);

    let mut world = World::new(&keys, false);
    world.dialler.set_interface_shared_instance(Some(A));
    world.hears_from_afar("member", A, 1);
    assert_eq!(
        world.dial(NextHop::Neighbour(world.member), None),
        Err(ConnectTowardError::HopNotDirect { hops: 1 })
    );
    assert_eq!(world.told(), []);
}

/// The host names the interface and nothing else. That needs no way to
/// anything, only an interface that is there.
#[test]
fn an_interface_can_be_the_hop() {
    let keys = Keys::new();
    let there = NextHop::Interface(InterfaceId(A));
    for transport in [false, true] {
        let mut world = World::new(&keys, transport);
        world.dialler.set_relay_route_bounds(4, 16);
        world.hears_from_afar("member", A, 1);
        let link = world.dial(there, None).unwrap();
        world.the_line_loses_it();
        world.pass(ONE_TRY_MS);
        world.the_neighbour_answers_on(A);
        assert!(world.is_up(link));
        assert_eq!(world.told(), [(Kind::LinkRequest, A); 2]);
        // There is a relay on this line, and the link is not through it.
        assert_eq!(world.dialler.link_via_relay(&link), None);

        let mut world = World::new(&keys, transport);
        let no_such = NextHop::Interface(InterfaceId(7));
        assert_eq!(
            world.dial(no_such, None),
            Err(ConnectTowardError::NoRouteToHop)
        );
        world.dialler.transport.set_interface_online(A, false);
        assert_eq!(
            world.dial(there, None),
            Err(ConnectTowardError::NoRouteToHop)
        );
        world.dialler.transport.set_interface_online(A, true);
        let out = world.dialler.handle_interface_down(InterfaceId(A));
        world.tap(out);
        assert_eq!(
            world.dial(there, None),
            Err(ConnectTowardError::NoRouteToHop)
        );
        world.pass(120_000);
        assert_eq!(world.told(), []);

        // Back under its index.
        world.dialler.set_interface_name(A, String::from("line0"));
        assert!(world.dial(there, None).is_ok());
    }
}

/// The line drops while the dial waits. A line that may return gets the
/// repeats, one that is gone for good ends the dial at once, and in neither
/// case does another line hear of it.
#[test]
fn a_line_lost_in_the_middle_is_not_replaced() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        world.the_line_loses_it();
        let out = world.dialler.handle_interface_down(InterfaceId(A));
        world.tap(out);
        world.pass(ONE_TRY_MS);
        world.the_line_loses_it();
        world.dialler.set_interface_name(A, String::from("line0"));
        let out = world.dialler.handle_interface_up(A);
        world.tap(out);
        world.pass(ONE_TRY_MS);
        world.the_neighbour_answers_on(A);
        assert!(world.is_up(link), "transport={transport}");
        assert_eq!(world.told(), [(Kind::LinkRequest, A); 3]);

        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        let out = world
            .dialler
            .handle_interface_teardown(InterfaceId(A), Teardown::Final);
        world.tap(out);
        assert_eq!(world.closed(link), Some(LinkCloseReason::InterfaceRemoved));
        world.pass(120_000);
        assert_eq!(world.told(), [(Kind::LinkRequest, A)]);
    }
}

/// Somebody who hears both lines carries the neighbour's answer over to the
/// other one. The link would come up there and everything it sends with it.
#[test]
fn an_answer_on_another_line_is_not_taken() {
    let keys = Keys::new();
    for transport in [false, true] {
        let mut world = World::with_the_neighbour_heard(&keys, transport);
        let link = world.dial_the_neighbour();
        world.the_neighbour_answers_on(B);
        assert!(!world.is_up(link), "transport={transport}");
        let stats = world.dialler.transport().stats();
        assert_eq!(stats.drops_link_iface_mismatch(), 1);

        world.pass(ONE_TRY_MS);
        world.the_neighbour_answers_on(A);
        assert!(world.is_up(link), "transport={transport}");
        assert_eq!(world.told(), [(Kind::LinkRequest, A); 2]);
    }
}

/// An interface with several peers behind it is told which one is meant, for
/// the first request and for a repeat.
#[test]
fn the_peer_behind_the_interface_is_named() {
    const PEER: Hash = [0x9e; TRUNCATED_HASHBYTES];
    let keys = Keys::new();
    let mut world = World::new(&keys, false);
    let frame = world.an_announce("member", 0);
    let out = world
        .dialler
        .handle_packet_from_peer(InterfaceId(A), PEER, &frame);
    world.tap(out);
    world.wire.clear();
    world.dial_the_neighbour();
    world.pass(120_000);
    let peers: Vec<_> = world.wire.iter().map(|sent| sent.peer).collect();
    assert_eq!(peers, [Some(PEER); TRIES]);
}

/// The request is made for the interface it goes out on, whatever the path
/// table has for the destination: its MTU, on a repeat as well, and the time
/// the interface takes.
#[test]
fn a_dial_is_sized_and_timed_by_the_named_interface() {
    let keys = Keys::new();
    let mut world = World::with_the_neighbour_heard(&keys, false);
    world.hears("hidden", B);
    world.dialler.set_interface_hw_mtu(A, 1_064);
    world.dialler.set_interface_hw_mtu(B, 8_192);
    world.neighbour.set_interface_hw_mtu(0, 262_144);
    let transport = &mut world.dialler.transport;
    transport.set_interface_frame_turnaround_ms(A, 40);
    transport.set_interface_frame_turnaround_ms(B, 4_000);
    transport.set_interface_acquisition_ms(A, 300);
    transport.set_interface_acquisition_ms(B, 30_000);
    for lost in [false, true] {
        let quick = world.dial_the_neighbour();
        let link = world.dialler.link(&quick).unwrap();
        let ms = link.establishment_timeout_ms();
        assert!(ms < 20_000, "{ms}");
        assert_eq!(
            (link.frame_turnaround_ms(), link.acquisition_ms()),
            (40, 300)
        );
        if lost {
            world.the_line_loses_it();
            world.pass(ONE_TRY_MS);
        }
        world.the_neighbour_answers_on(A);
        let link = world.dialler.link(&quick).unwrap();
        assert_eq!(link.negotiated_mtu(), 1_064, "lost={lost}");
    }

    // 500 bytes at 300 bit/s are more than thirteen seconds.
    for (slow, on_the_way) in [(B, false), (A, true)] {
        let transport = &mut world.dialler.transport;
        transport.register_interface_bitrate(slow, 300);
        let link = world.dial_the_neighbour();
        let link = world.dialler.link(&link).unwrap();
        let ms = link.establishment_timeout_ms();
        assert_eq!(ms > 25_000, on_the_way, "{ms}");
    }
}

/// A shared medium may give the node its own request back. It knows it again.
#[test]
fn its_own_request_coming_back_is_a_duplicate() {
    let keys = Keys::new();
    let mut world = World::with_the_neighbour_heard(&keys, true);
    world.dial_the_neighbour();
    let request = world.wire.last().unwrap().frame.clone();
    let out = world.dialler.handle_packet(InterfaceId(A), &request);
    world.tap(out);
    let stats = world.dialler.transport().stats();
    assert_eq!(stats.drops_duplicate(), 1);
    assert_eq!(world.told(), [(Kind::LinkRequest, A)]);
}

/// The named hop is a neighbour, but not the one that has the destination: the
/// host was wrong, or the line is a shared one. It is a relay with lines and a
/// program of its own, and passes nothing on, asks for nothing and keeps
/// nothing about it. Nor does it if the dialler is that program and named the
/// line to its shared instance.
///
/// Handed the same request as its next hop, it would ask on all its lines for
/// the way. That is what [`ConnectTowardError::HopNotDirect`] is for.
#[test]
fn a_neighbour_that_does_not_have_it_tells_nobody() {
    const PROGRAM: usize = 3;
    let keys = Keys::new();
    let mut world = World::new(&keys, false);
    let hidden = *world.hidden.as_bytes();
    let names_it = |frame: &[u8]| frame.windows(TRUNCATED_HASHBYTES).any(|w| w == hidden);

    let lines = BTreeSet::from([A, B, C, PROGRAM]);
    let mut other = node(&Identity::generate(&mut OsRng), true, &[A, B, C, PROGRAM]);
    other.transport.set_local_client(PROGRAM, true);
    for arrives_on in [A, PROGRAM] {
        world
            .dial(NextHop::Interface(InterfaceId(A)), None)
            .unwrap();
        let request = &world.wire.last().unwrap().frame;
        assert!(names_it(request));
        let mut out = other.handle_packet(InterfaceId(arrives_on), request);
        for _ in 0..600 {
            other.transport().clock().advance(1_000);
            out.merge(other.handle_timeout());
        }
        let told = on_the_wire(&out, &lines);
        assert!(!told.iter().any(|sent| names_it(&sent.frame)));
        for (place, holds_it) in other.transport().what_is_kept_about(&hidden) {
            assert!(!holds_it, "{place}");
        }
        let link = crate::link::Link::calculate_link_id(request);
        let storage = other.transport().storage();
        assert!(storage.get_link_entry(link.as_bytes()).is_none());
    }
    let stats = other.transport().stats();
    assert_eq!(stats.drops_overheard_transport_id(), 1);
    assert_eq!(stats.drops_no_path(), 1);

    world
        .dial(NextHop::Interface(InterfaceId(A)), None)
        .unwrap();
    let another = &world.wire.last().unwrap().frame;
    let mut as_next_hop = Packet::unpack(another).unwrap();
    as_next_hop.flags.header_type = HeaderType::Type2;
    as_next_hop.flags.transport_type = TransportType::Transport;
    as_next_hop.transport_id = Some(*other.transport().identity().hash());
    let out = other.handle_packet(InterfaceId(A), &packed(as_next_hop));
    let told: Vec<_> = on_the_wire(&out, &lines)
        .iter()
        .filter(|sent| names_it(&sent.frame))
        .map(|sent| (Kind::of(&sent.frame), sent.line))
        .collect();
    assert!(told.contains(&(Kind::PathRequest, B)), "{told:?}");
}

/// What can happen to a dial, in any order.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Step {
    /// The request waited long enough.
    Wait,
    /// The neighbour answers what it has been sent so far, on its own line or,
    /// carried over by somebody, on another.
    Answer,
    AnswerElsewhere,
    /// The hidden destination is heard on another line.
    HiddenHeardElsewhere,
    /// The neighbour has moved to another line.
    NeighbourElsewhere,
    LineDown,
    LineUp,
    LineGone,
    PeerElsewhere,
    HostCloses,
    /// A second dial, by the interface.
    DialAgain,
}

const STEPS: [Step; 11] = [
    Step::Wait,
    Step::Answer,
    Step::AnswerElsewhere,
    Step::HiddenHeardElsewhere,
    Step::NeighbourElsewhere,
    Step::LineDown,
    Step::LineUp,
    Step::LineGone,
    Step::PeerElsewhere,
    Step::HostCloses,
    Step::DialAgain,
];

impl World {
    fn take(&mut self, step: Step, links: &mut Vec<LinkId>) {
        match step {
            // In two jumps, so that a repeat and its own time-out are two waits.
            Step::Wait => self.pass_in_steps(ONE_TRY_MS, ONE_TRY_MS / 2),
            Step::Answer => self.the_neighbour_answers_on(A),
            Step::AnswerElsewhere => self.the_neighbour_answers_on(B),
            Step::HiddenHeardElsewhere => self.hears("hidden", B),
            Step::NeighbourElsewhere => self.hears("member", B),
            Step::LineDown => {
                let out = self.dialler.handle_interface_down(InterfaceId(A));
                self.tap(out);
            }
            Step::LineUp => {
                self.dialler.set_interface_name(A, String::from("line0"));
                let out = self.dialler.handle_interface_up(A);
                self.tap(out);
            }
            Step::LineGone => {
                let out = self
                    .dialler
                    .handle_interface_teardown(InterfaceId(A), Teardown::Final);
                self.tap(out);
            }
            Step::PeerElsewhere => {
                let out = self.dialler.handle_interface_peer_up(InterfaceId(B), RELAY);
                self.tap(out);
            }
            Step::HostCloses => {
                if let Some(link) = links.first() {
                    let out = self.dialler.close_link(link);
                    self.tap(out);
                }
            }
            Step::DialAgain => {
                if let Ok(link) = self.dial(NextHop::Interface(InterfaceId(A)), None) {
                    links.push(link);
                }
            }
        }
    }

    /// What must never be: the hash on another line, a question for the way to
    /// it on any, or a link that is up anywhere else.
    fn leaks(&self, links: &[LinkId]) -> Option<String> {
        let told = self.told_by_the_dial();
        if told.iter().any(|t| *t != (Kind::LinkRequest, A)) {
            return Some(format!("{told:?}"));
        }
        links
            .iter()
            .filter(|link| self.is_up(**link))
            .map(|link| self.dialler.link(link).unwrap().attached_interface())
            .find(|on| *on != Some(A))
            .map(|on| format!("a link is up on {on:?}"))
    }
}

/// Every sequence of up to three of [`STEPS`] after a dial, and then the time it
/// takes a node to give up, on an end node and on a relay.
#[test]
fn no_order_of_events_leaks_the_dial() {
    let keys = Keys::new();
    let mut came_up = 0;
    for transport in [false, true] {
        for first in STEPS {
            for second in STEPS {
                for third in STEPS {
                    let steps = [first, second, third];
                    let mut world = World::with_the_neighbour_heard(&keys, transport);
                    let mut links = std::vec![world.dial_the_neighbour()];
                    for (n, step) in steps.into_iter().enumerate() {
                        world.take(step, &mut links);
                        if let Some(leak) = world.leaks(&links) {
                            panic!("transport={transport}, {:?}: {leak}", &steps[..=n]);
                        }
                    }
                    came_up += usize::from(links.iter().any(|link| world.is_up(*link)));
                    for _ in 0..=TRIES {
                        world.take(Step::Wait, &mut links);
                    }
                    if let Some(leak) = world.leaks(&links) {
                        panic!("transport={transport}, {steps:?}, and then time: {leak}");
                    }
                }
            }
        }
    }
    // The sequences go through living links and not only through failures.
    assert!(came_up > 100, "{came_up}");
}
