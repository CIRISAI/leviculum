//! mvr (leviculum#79): the host says no to a link request, and its node has done
//! nothing for it.
//!
//! What a yes costs is two key pairs, a key exchange and a signature. The node
//! draws its halves of the pairs, so the tests hand it a source of randomness
//! that counts: where nothing was drawn, there was no key to exchange and none
//! to sign.

extern crate std;

use std::string::String;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::vec::Vec;

use rand_core::{CryptoRng, OsRng, RngCore};

use crate::constants::{LINK_REQUEST_MAX_RETRIES, MTU};
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::link::{Link, LinkCloseReason, LinkId};
use crate::link_admission::{LinkDecision, LinkRequest};
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder, NodeEvent};
use crate::packet::{HeaderType, Packet, PacketType, TransportType};
use crate::test_log_capture::with_captured_logs;
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::transport::{Action, InterfaceId, TickOutput};
use crate::DestinationHash;

type Node = NodeCore<Drawn, MockClock, MemoryStorage>;

/// The line the two nodes share, one behind the host, and one to a program on
/// the host's shared instance.
const LINE: usize = 0;
const BEHIND: usize = 1;
const PROGRAM: usize = 2;

const NO: LinkDecision = LinkDecision::Refuse { reason: "enough" };

/// The system's randomness, and how much of it was taken.
#[derive(Clone, Default)]
struct Drawn(Arc<AtomicUsize>);

impl RngCore for Drawn {
    fn next_u32(&mut self) -> u32 {
        self.0.fetch_add(4, Ordering::Relaxed);
        OsRng.next_u32()
    }
    fn next_u64(&mut self) -> u64 {
        self.0.fetch_add(8, Ordering::Relaxed);
        OsRng.next_u64()
    }
    fn fill_bytes(&mut self, dest: &mut [u8]) {
        self.0.fetch_add(dest.len(), Ordering::Relaxed);
        OsRng.fill_bytes(dest);
    }
    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

impl CryptoRng for Drawn {}

fn node(drawn: Drawn, transport: bool, max_links: Option<usize>) -> Node {
    let mut node = NodeCoreBuilder::new()
        .enable_transport(transport)
        .max_links(max_links)
        .build(
            drawn,
            MockClock::new(TEST_TIME_MS),
            MemoryStorage::with_defaults(),
        );
    node.set_interface_name(LINE, String::from("line"));
    node
}

fn destination(identity: &Identity, aspect: &str) -> Destination {
    let mut dest = Destination::new(
        Some(identity.clone()),
        Direction::In,
        DestinationType::Single,
        "mvr79",
        &[aspect],
    )
    .unwrap();
    dest.set_accepts_links(aspect != "closed");
    dest
}

fn frames(out: &TickOutput) -> Vec<Vec<u8>> {
    out.actions
        .iter()
        .map(|action| match action {
            Action::SendPacket { data, .. } | Action::Broadcast { data, .. } => data.clone(),
        })
        .collect()
}

/// A host with a destination, and a peer that dials it.
struct World {
    host: Node,
    peer: Node,
    identity: Identity,
    dest: DestinationHash,
    drawn: Drawn,
    /// What the rule was asked, in order.
    asked: Arc<Mutex<Vec<LinkRequest>>>,
    /// Link requests the host has read, what it drew for them, and how many
    /// frames it sent for them.
    requests: usize,
    cost: usize,
    answers: usize,
    host_events: Vec<NodeEvent>,
    peer_events: Vec<NodeEvent>,
}

impl World {
    fn new() -> Self {
        Self::with(false, None)
    }

    fn with(transport: bool, max_links: Option<usize>) -> Self {
        let drawn = Drawn::default();
        let mut host = node(drawn.clone(), transport, max_links);
        host.set_interface_name(BEHIND, String::from("behind"));
        host.set_interface_name(PROGRAM, String::from("program"));
        host.transport.set_local_client(PROGRAM, true);
        let identity = Identity::generate(&mut OsRng);
        let open = destination(&identity, "open");
        let dest = *open.hash();
        host.register_destination(open);
        Self {
            host,
            peer: node(Drawn::default(), false, None),
            identity,
            dest,
            drawn,
            asked: Arc::default(),
            requests: 0,
            cost: 0,
            answers: 0,
            host_events: Vec::new(),
            peer_events: Vec::new(),
        }
    }

    /// The host's rule: `answer`, by how often it was asked before.
    fn rule(&mut self, answer: fn(usize) -> LinkDecision) {
        let asked = Arc::clone(&self.asked);
        self.host
            .set_link_admission(Some(std::boxed::Box::new(move |request: &LinkRequest| {
                let mut asked = asked.lock().unwrap();
                asked.push(*request);
                answer(asked.len() - 1)
            })));
    }

    fn asked(&self) -> Vec<LinkRequest> {
        self.asked.lock().unwrap().clone()
    }

    /// A link request for one of the identity's destinations, from somebody who
    /// is not heard of again.
    fn a_request(&self, aspect: &str) -> Vec<u8> {
        let dest = *destination(&self.identity, aspect).hash();
        let key = self.identity.ed25519_verifying().to_bytes();
        let mut somebody = node(Drawn::default(), false, None);
        let (_, _, out) = somebody.connect(dest, &key).unwrap();
        frames(&out).remove(0)
    }

    /// The host reads a frame. Returns what it sends.
    fn host_reads(&mut self, line: usize, frame: &[u8]) -> Vec<Vec<u8>> {
        let before = self.drawn.0.load(Ordering::Relaxed);
        let out = self.host.handle_packet(InterfaceId(line), frame);
        let answers = frames(&out);
        if Packet::unpack(frame).unwrap().flags.packet_type == PacketType::LinkRequest {
            self.requests += 1;
            self.cost += self.drawn.0.load(Ordering::Relaxed) - before;
            self.answers += answers.len();
        }
        self.host_events.extend(out.events);
        answers
    }

    /// What the peer has just done reaches the host, and so on until neither
    /// has anything to say.
    fn carry(&mut self, out: TickOutput) {
        let mut from_peer = frames(&out);
        self.peer_events.extend(out.events);
        while !from_peer.is_empty() {
            for frame in core::mem::take(&mut from_peer) {
                for answer in self.host_reads(LINE, &frame) {
                    from_peer.extend(self.peer_reads(&answer));
                }
            }
        }
    }

    fn peer_reads(&mut self, frame: &[u8]) -> Vec<Vec<u8>> {
        let out = self.peer.handle_packet(InterfaceId(LINE), frame);
        self.peer_events.extend(out.events.iter().cloned());
        frames(&out)
    }

    fn dial(&mut self) -> LinkId {
        let key = self.identity.ed25519_verifying().to_bytes();
        let (link, _, out) = self.peer.connect(self.dest, &key).unwrap();
        self.carry(out);
        link
    }

    fn pass(&mut self, seconds: u64) {
        for _ in 0..seconds {
            self.peer.transport().clock().advance(1_000);
            self.host.transport().clock().advance(1_000);
            let out = self.host.handle_timeout();
            for frame in frames(&out) {
                assert!(self.peer_reads(&frame).is_empty());
            }
            self.host_events.extend(out.events);
            let out = self.peer.handle_timeout();
            self.carry(out);
        }
    }

    fn is_up(&self) -> bool {
        let up = |events: &[NodeEvent]| {
            events
                .iter()
                .any(|e| matches!(e, NodeEvent::LinkEstablished { .. }))
        };
        assert_eq!(up(&self.host_events), up(&self.peer_events));
        up(&self.peer_events)
    }
}

/// Nothing is drawn, sent or kept for a request the host does not want, and the
/// log and the count say that there was one.
#[test]
fn a_refused_request_costs_no_key_and_gets_no_answer() {
    let mut world = World::new();
    let wanted = world.a_request("open");
    world.host_reads(LINE, &wanted);
    assert!(world.cost >= 64, "a yes makes two keys");
    assert_eq!((world.answers, world.host.link_count()), (1, 1));

    world.cost = 0;
    world.rule(|_| NO);
    let unwanted = world.a_request("open");
    let ((), log) = with_captured_logs(|| {
        world.host_reads(LINE, &unwanted);
    });
    assert_eq!(world.cost, 0, "bytes drawn for a refused request");
    assert_eq!((world.answers, world.host.link_count()), (1, 1));
    assert!(world.host_events.is_empty());
    let link = Link::calculate_link_id(&unwanted);
    assert!(!world.host.transport().has_destination(link.as_bytes()));
    assert_eq!(world.host.link_refusals(), 1);
    assert_eq!(world.host.link_lifecycle().rejected, 1);
    assert_eq!(
        log.matches("LINK_REFUSED reason=enough iface=line").count(),
        1,
        "{log}"
    );
}

/// The host is told everything there is to go by.
#[test]
fn the_rule_is_told_what_is_known_of_a_request() {
    let mut world = World::new();
    world.rule(|_| NO);
    let next_door = world.a_request("open");
    // What the last relay on the way makes of one: its own hop is counted.
    let mut from_afar = world.a_request("open");
    from_afar[1] = 2;
    let from_a_program = world.a_request("open");
    let told = |frame: &[u8], interface, hops| LinkRequest {
        link_id: *Link::calculate_link_id(frame).as_bytes(),
        destination_hash: *world.dest.as_bytes(),
        interface,
        hops,
        direct: false,
        remote_addr: None,
    };
    let expected = [
        told(&next_door, LINE, 1),
        told(&from_afar, BEHIND, 3),
        told(&from_a_program, PROGRAM, 0),
    ];
    world.host_reads(LINE, &next_door);
    world.host_reads(BEHIND, &from_afar);
    world.host_reads(PROGRAM, &from_a_program);
    assert_eq!(world.asked(), expected);
}

/// The rule is for requests that would open a new link here, and for nothing
/// else. What the node does with the others does not change.
#[test]
fn only_a_request_that_would_open_a_link_is_asked_about() {
    let mut world = World::with(true, Some(1));
    world.rule(|_| LinkDecision::Accept);
    let closed = destination(&world.identity, "closed");
    world.host.register_destination(closed);
    for aspect in ["closed", "nobody has it"] {
        let request = world.a_request(aspect);
        assert!(world.host_reads(LINE, &request).is_empty());
    }
    assert_eq!(world.asked(), []);

    let request = world.a_request("open");
    assert_eq!(world.host_reads(LINE, &request).len(), 1);
    assert_eq!(world.asked().len(), 1);
    // The same request again gets what the first one got, on no new question.
    world.host_reads(LINE, &request);
    assert_eq!(world.asked().len(), 1);

    // The table is full.
    let one_more = world.a_request("open");
    assert!(world.host_reads(LINE, &one_more).is_empty());
    let refused_by_the_table = world
        .host_events
        .iter()
        .filter(|e| matches!(e, NodeEvent::LinkRefused { .. }))
        .count();
    assert_eq!(refused_by_the_table, 1);

    // A request this node passes on for somebody else.
    let elsewhere = destination(&world.identity, "elsewhere");
    let now = TEST_TIME_MS;
    let announce = elsewhere_announce(elsewhere, now);
    let _ = world.host.handle_packet(InterfaceId(BEHIND), &announce);
    let mut on_its_way = Packet::unpack(&world.a_request("elsewhere")).unwrap();
    on_its_way.flags.header_type = HeaderType::Type2;
    on_its_way.flags.transport_type = TransportType::Transport;
    on_its_way.transport_id = Some(*world.host.transport().identity().hash());
    assert_eq!(world.host_reads(LINE, &packed(on_its_way)).len(), 1);

    assert_eq!(world.asked().len(), 1);
    assert_eq!(world.host.link_refusals(), 0);
}

fn elsewhere_announce(mut dest: Destination, now_ms: u64) -> Vec<u8> {
    packed(
        dest.announce(None, &mut OsRng, now_ms, now_ms / 1_000)
            .unwrap(),
    )
}

fn packed(packet: Packet) -> Vec<u8> {
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

/// No is said to one request. The peer's next one is a new question, and with a
/// yes the link comes up, under the id the rule was told.
#[test]
fn every_repeat_is_a_question_of_its_own() {
    let mut world = World::new();
    world.rule(|asked_before| match asked_before {
        0 => NO,
        _ => LinkDecision::Accept,
    });
    let dialled = world.dial();
    assert!(!world.is_up());
    world.pass(16);
    assert!(world.is_up());

    let asked = world.asked();
    assert_eq!(asked.len(), 2);
    assert_ne!(asked[0].link_id, asked[1].link_id);
    assert!(world.host_events.iter().any(|e| matches!(
        e,
        NodeEvent::LinkEstablished { link_id, .. } if *link_id.as_bytes() == asked[1].link_id
    )));
    let at_the_peer = world.peer.wire_link_id(&dialled).unwrap();
    assert_eq!(*at_the_peer.as_bytes(), asked[1].link_id);
    assert_eq!(world.host.link_refusals(), 1);
}

/// What a peer sees that is refused each time: nothing, and then its own
/// time-out. The host is left as it was.
#[test]
fn a_refused_peer_sees_its_own_timeout() {
    let mut world = World::new();
    world.rule(|_| NO);
    let dialled = world.dial();
    world.pass(120);
    let ends: Vec<_> = world
        .peer_events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::LinkClosed {
                link_id, reason, ..
            } => Some((*link_id, *reason)),
            _ => None,
        })
        .collect();
    assert_eq!(ends, [(dialled, LinkCloseReason::Timeout)]);
    assert_eq!(world.requests, 1 + usize::from(LINK_REQUEST_MAX_RETRIES));
    assert_eq!(world.host.link_refusals(), world.requests as u64);
    assert_eq!((world.answers, world.cost), (0, 0));
    assert_eq!(world.host.link_count(), 0);
    // All it did is answer the path request that a failed dial ends in: a
    // refusal does not hide the destination.
    assert!(world.host_events.iter().all(|e| matches!(
        e,
        NodeEvent::PathRequestReceived { .. } | NodeEvent::AnnounceTransmitted { .. }
    )));
}

/// Taken away, the rule is gone, and what it refused stays counted.
#[test]
fn without_a_rule_every_request_is_answered() {
    let mut world = World::new();
    assert_eq!(world.host.link_refusals(), 0);
    world.rule(|_| NO);
    world.dial();
    assert!(!world.is_up());
    world.host.set_link_admission(None);
    world.dial();
    assert!(world.is_up());
    assert_eq!(world.asked().len(), 1);
    assert_eq!(world.host.link_refusals(), 1);
}

/// A copy of one request can arrive on every line there is to the peer. A no on
/// one says nothing about the others: they are other addresses. Nor does it
/// about the same one later, the node has kept nothing of it.
#[test]
fn a_copy_of_a_refused_request_is_a_question_of_its_own() {
    let mut world = World::new();
    world.rule(|asked_before| match asked_before {
        0 | 1 => NO,
        _ => LinkDecision::Accept,
    });
    let request = world.a_request("open");
    assert!(world.host_reads(LINE, &request).is_empty());
    assert!(world.host_reads(LINE, &request).is_empty());
    assert_eq!(world.host_reads(BEHIND, &request).len(), 1);
    let asked = world.asked();
    assert!(asked.iter().all(|a| a.link_id == asked[0].link_id));
    let on: Vec<_> = asked.iter().map(|a| a.interface).collect();
    assert_eq!(on, [LINE, LINE, BEHIND]);
    let link = LinkId::new(asked[0].link_id);
    let on = world.host.link(&link).unwrap().attached_interface();
    assert_eq!(on, Some(BEHIND));
}

/// A request that is let in, and then not finished by whoever sent it, ends as a
/// link does, under the id the rule was told: a host can count what it lets in.
#[test]
fn what_is_let_in_is_heard_of_again() {
    let mut world = World::new();
    world.rule(|_| LinkDecision::Accept);
    let request = world.a_request("open");
    world.host_reads(LINE, &request);
    assert_eq!(world.host.link_count(), 1);
    world.pass(400);
    let let_in = LinkId::new(world.asked()[0].link_id);
    assert!(world.host_events.iter().any(|e| matches!(
        e,
        NodeEvent::LinkClosed { link_id, reason: LinkCloseReason::Timeout, .. }
            if *link_id == let_in
    )));
}
