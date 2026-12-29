//! mvr: a link upgrades onto a direct interface, falls back off it, and
//! a refused or stalled upgrade leaves the link exactly as it was
//! (+ciris, leviculum#70).
//!
//! Sans-I/O: the two endpoints share one mock mesh interface standing in
//! for the relayed path; the driver's probe and punch are played by hand,
//! each side gaining a second mock interface as its punched socket.

extern crate std;

use std::string::String;
use std::vec::Vec;

use core::net::SocketAddr;

use rand_core::OsRng;

use super::direct_link::HELD_PATH_MS;
use crate::destination::{Destination, DestinationType, Direction};
use crate::direct_link::wire::{self, REJECT_POLICY};
use crate::direct_link::{Failure, ProbeProtocol};
use crate::identity::Identity;
use crate::link::{LinkCloseReason, LinkId};
use crate::link_admission::LinkDecision;
use crate::node::{
    DirectLinkConfig, DirectLinkError, DirectLinkJob, DirectLinkPolicy, NextHop, NodeCore,
    NodeCoreBuilder, NodeEvent, MAX_ATTEMPTS_FOR_PEERS,
};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::transport::{Action, InterfaceId, TickOutput};

pub(super) type Node<S = crate::traits::NoStorage> = NodeCore<OsRng, MockClock, S>;

pub(super) fn add_iface<S: crate::traits::Storage>(
    node: &mut Node<S>,
    name: &'static str,
) -> usize {
    let idx = node
        .transport
        .register_interface(std::boxed::Box::new(MockInterface::new(name, 0)));
    node.set_interface_name(idx, String::from(name));
    idx
}

/// Packets the tick put on the wire, with the interface each left on
/// (`None` for a broadcast).
fn sent(output: &TickOutput) -> Vec<(Option<usize>, Vec<u8>)> {
    output
        .actions
        .iter()
        .map(|a| match a {
            Action::SendPacket { iface, data, .. } => (Some(iface.0), data.clone()),
            Action::Broadcast { data, .. } => (None, data.clone()),
        })
        .collect()
}

fn packets(output: &TickOutput) -> Vec<Vec<u8>> {
    sent(output).into_iter().map(|(_, d)| d).collect()
}

/// Deliver, collecting what comes back and the events raised.
fn deliver(target: &mut Node, iface: usize, pkts: Vec<Vec<u8>>) -> (Vec<Vec<u8>>, Vec<NodeEvent>) {
    let mut out = Vec::new();
    let mut events = Vec::new();
    for pkt in pkts {
        let tick = target.handle_packet(InterfaceId(iface), &pkt);
        out.extend(packets(&tick));
        events.extend(tick.events);
    }
    (out, events)
}

struct Pair {
    a: Node,
    b: Node,
    a_mesh: usize,
    b_mesh: usize,
    link: LinkId,
    dest: crate::destination::DestinationHash,
    signing_key: [u8; 32],
    a_events: Vec<NodeEvent>,
    b_events: Vec<NodeEvent>,
}

impl Pair {
    fn new() -> Self {
        let identity = Identity::generate(&mut OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut b = NodeCoreBuilder::new().build(
            OsRng,
            MockClock::new(TEST_TIME_MS),
            crate::traits::NoStorage,
        );
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "mvrapp",
            &["directlink"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        let dest_hash = *dest.hash();
        b.register_destination(dest);
        let mut a = NodeCoreBuilder::new().build(
            OsRng,
            MockClock::new(TEST_TIME_MS),
            crate::traits::NoStorage,
        );
        let b_mesh = add_iface(&mut b, "B_mesh");
        let a_mesh = add_iface(&mut a, "A_mesh");
        let (link, _, out) = a.connect(dest_hash, &signing_key).expect("connect");
        let mut pair = Pair {
            a,
            b,
            a_mesh,
            b_mesh,
            link,
            dest: dest_hash,
            signing_key,
            a_events: Vec::new(),
            b_events: Vec::new(),
        };
        pair.pump_from_a(packets(&out));
        assert_eq!(pair.a.active_link_count(), 1);
        assert_eq!(pair.b.active_link_count(), 1);
        pair
    }

    /// Carry packets back and forth over the mesh until both go quiet.
    fn pump_from_a(&mut self, mut to_b: Vec<Vec<u8>>) {
        for _ in 0..16 {
            if to_b.is_empty() {
                return;
            }
            let (to_a, ev) = deliver(&mut self.b, self.b_mesh, to_b);
            self.b_events.extend(ev);
            let (next, ev) = deliver(&mut self.a, self.a_mesh, to_a);
            self.a_events.extend(ev);
            to_b = next;
        }
    }

    fn pump_from_b(&mut self, to_a: Vec<Vec<u8>>) {
        let (to_b, ev) = deliver(&mut self.a, self.a_mesh, to_a);
        self.a_events.extend(ev);
        self.pump_from_a(to_b);
    }

    fn configure(&mut self, b_policy: DirectLinkPolicy) {
        self.a.set_direct_link_config(DirectLinkConfig::new(
            DirectLinkPolicy::Reject,
            Some(facilitator()),
            ProbeProtocol::Rnsp,
        ));
        // +ciris (CC 5.4.6): B answers by probing its own facilitator.
        self.b.set_direct_link_config(DirectLinkConfig::new(
            b_policy,
            Some(facilitator()),
            ProbeProtocol::Rnsp,
        ));
    }

    fn propose(&mut self) {
        let out = self
            .a
            .propose_direct_link(&self.link)
            .expect("proposal starts");
        self.a_events.extend(out.events.clone());
        self.pump_from_a(packets(&out));
    }

    /// Let `ms` pass a second at a time, running both nodes' timers and
    /// carrying what they send, so keepalives hold the link up.
    fn advance(&mut self, ms: u64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(1_000);
            left -= step;
            self.a.transport.clock().advance(step);
            self.b.transport.clock().advance(step);
            let out = self.a.handle_timeout();
            self.a_events.extend(out.events.clone());
            let a_out = packets(&out);
            let out = self.b.handle_timeout();
            self.b_events.extend(out.events.clone());
            let b_out = packets(&out);
            self.pump_from_a(a_out);
            self.pump_from_b(b_out);
        }
    }
}

pub(super) fn facilitator() -> SocketAddr {
    "203.0.113.7:4343".parse().unwrap()
}
pub(super) fn a_public() -> SocketAddr {
    "198.51.100.1:40001".parse().unwrap()
}
pub(super) fn b_public() -> SocketAddr {
    "192.0.2.9:50002".parse().unwrap()
}

fn only_probe(jobs: &[DirectLinkJob]) -> [u8; 16] {
    match jobs {
        [DirectLinkJob::Probe {
            session,
            server,
            protocol: ProbeProtocol::Rnsp,
        }] if *server == facilitator() => *session,
        other => panic!("expected one probe of the facilitator, got {other:?}"),
    }
}

fn only_punch(jobs: &[DirectLinkJob]) -> ([u8; 16], SocketAddr, [u8; 32]) {
    match jobs {
        [DirectLinkJob::Punch {
            session,
            peer,
            token,
            ..
        }] => (*session, *peer, *token),
        other => panic!("expected one punch, got {other:?}"),
    }
}

/// Run an upgrade to the point where both sides are punching.
fn to_punch(pair: &mut Pair) -> ([u8; 16], [u8; 32]) {
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());

    // A learns its address; REQUEST goes out and B accepts.
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);

    // B learns its address; READY goes out and both punch.
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    let (b_session, b_peer, b_token) = only_punch(&pair.b.take_direct_link_jobs());
    pair.pump_from_b(packets(&out));
    let (a_session, a_peer, a_token) = only_punch(&pair.a.take_direct_link_jobs());

    assert_eq!((a_session, b_session), (session, session));
    assert_eq!(a_peer, b_public(), "A punches toward B's reflexive address");
    assert_eq!(b_peer, a_public(), "B punches toward A's reflexive address");
    assert_eq!(
        a_token, b_token,
        "both ends derive one token from the link key"
    );
    (session, a_token)
}

#[test]
fn an_upgrade_moves_the_link_and_a_lost_interface_moves_it_back() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);

    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);

    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkEstablished { link_id, interface_index, proposed: true, .. }
            if *link_id == pair.link && *interface_index == a_direct
    )));
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkEstablished { interface_index, proposed: false, .. }
            if *interface_index == b_direct
    )));
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));

    // Link traffic now leaves on the direct interface (once the channel's
    // pacing after the signals has passed).
    pair.a.transport.clock().advance(1_000);
    let out = pair
        .a
        .send_on_link(&pair.link, b"over the punched path")
        .unwrap();
    let wire = sent(&out);
    assert!(!wire.is_empty());
    assert!(
        wire.iter().all(|(iface, _)| *iface == Some(a_direct)),
        "link packets leave on the direct interface: {wire:?}"
    );
    // And B, receiving them there, delivers them.
    let (_, ev) = deliver(
        &mut pair.b,
        b_direct,
        wire.into_iter().map(|(_, d)| d).collect(),
    );
    assert!(ev.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"over the punched path"
    )));

    // The direct interface dies: the link goes back to the mesh.
    let out = pair.a.handle_interface_down(InterfaceId(a_direct));
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkLost { interface_index, .. } if *interface_index == a_direct
    )));
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"relayed again").unwrap();
    assert!(sent(&out)
        .iter()
        .all(|(iface, _)| *iface == Some(pair.a_mesh)));
}

#[test]
fn signals_never_reach_the_application() {
    let mut pair = Pair::new();
    to_punch(&mut pair);
    let leaked = |events: &[NodeEvent]| {
        events.iter().any(|e| {
            matches!(e, NodeEvent::MessageReceived { msgtype, .. }
                if wire::is_signal_msgtype(*msgtype))
        })
    };
    assert!(!leaked(&pair.a_events), "A saw a signal as a message");
    assert!(!leaked(&pair.b_events), "B saw a signal as a message");
}

/// +ciris (CC 5.4.6): a responder probes its OWN facilitator, never the one
/// the REQUEST names; with none of its own it refuses (UNSUPPORTED) and the
/// link stays relayed.
#[test]
fn a_responder_probes_its_own_facilitator_not_the_one_named() {
    let own: SocketAddr = "198.51.100.200:4343".parse().unwrap();
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AcceptAll,
        Some(own),
        ProbeProtocol::Rnsp,
    ));
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    // A's REQUEST names A's facilitator.
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    match pair.b.take_direct_link_jobs().as_slice() {
        [DirectLinkJob::Probe {
            session: s, server, ..
        }] => {
            assert_eq!(*s, session);
            assert_eq!(*server, own, "B probes its own facilitator");
            assert_ne!(*server, facilitator(), "never the one A named");
        }
        other => panic!("expected one probe, got {other:?}"),
    }
}

/// +ciris (review item 2): the spray goes to an IP the peer reported, so a
/// node answering under accept_all never sprays, even when the peer asks
/// ("b"); one answering identified peers (here ask_host) does.
#[test]
fn only_a_node_answering_identified_peers_sprays() {
    for (policy, sprays) in [
        (DirectLinkPolicy::AcceptAll, false),
        (DirectLinkPolicy::AskHost, true),
    ] {
        let mut pair = Pair::new();
        pair.configure(policy);
        pair.propose();
        let session = only_probe(&pair.a.take_direct_link_jobs());
        // A's NAT is random: its REQUEST asks to be sprayed.
        let out = pair.a.direct_link_probed_with_candidates(
            &session,
            Some(a_public()),
            Vec::new(),
            Vec::new(),
            true,
        );
        pair.pump_from_a(packets(&out));
        if policy == DirectLinkPolicy::AskHost {
            let out = pair.b.accept_direct_link(&pair.link).expect("accept");
            pair.pump_from_b(packets(&out));
        }
        let _ = only_probe(&pair.b.take_direct_link_jobs());
        let _ = pair.b.direct_link_probed(&session, Some(b_public()));
        match pair.b.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { spray, .. }] => {
                assert_eq!(*spray, sprays, "{policy:?}");
            }
            other => panic!("expected one punch, got {other:?}"),
        }
    }
}

/// +ciris (third review, the gate): escalation follows trust in the peer,
/// not the answer policy. A initiated the link to a peer it chose, so its
/// punch may escalate even under the default Reject policy (which only says
/// how A answers); the host's decision overrides the rule either way.
#[test]
fn escalation_is_decided_by_trust_in_the_peer_not_the_answer_policy() {
    for (host, escalates) in [(None, true), (Some(false), false), (Some(true), true)] {
        let mut pair = Pair::new();
        pair.configure(DirectLinkPolicy::AcceptAll); // A: Reject; B: accept_all
        if let Some(h) = host {
            pair.a.set_direct_link_escalation(&pair.link, Some(h));
        }
        pair.propose();
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed(&session, Some(a_public()));
        pair.pump_from_a(packets(&out));
        let _ = only_probe(&pair.b.take_direct_link_jobs());
        let out = pair.b.direct_link_probed(&session, Some(b_public()));
        // B answers under accept_all: it never escalates.
        match pair.b.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { escalate, .. }] => assert!(!*escalate, "accept_all"),
            other => panic!("expected one punch, got {other:?}"),
        }
        pair.pump_from_b(packets(&out));
        match pair.a.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { escalate, .. }] => assert_eq!(*escalate, escalates, "{host:?}"),
            other => panic!("expected one punch, got {other:?}"),
        }
    }
}

#[test]
fn a_responder_with_no_facilitator_of_its_own_refuses() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AcceptAll,
        None,
        ProbeProtocol::Rnsp,
    ));
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(
        pair.b.take_direct_link_jobs().is_empty(),
        "B probes nothing"
    );
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::Rejected(wire::REJECT_UNSUPPORTED),
            proposed: true,
            ..
        }
    )));
}

/// +ciris (fourth review item 1): a facilitator configured but not resolved
/// yet is "not now", under its own reason, and A's retry stays alive.
#[test]
fn an_unresolved_facilitator_is_refused_by_name_and_the_retry_lives() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.b.set_direct_link_config(
        DirectLinkConfig::new(DirectLinkPolicy::AcceptAll, None, ProbeProtocol::Rnsp)
            .with_facilitator_configured(true),
    );
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(
        pair.b.take_direct_link_jobs().is_empty(),
        "B probes nothing"
    );
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::Rejected(wire::REJECT_NO_FACILITATOR_YET),
            proposed: true,
            ..
        }
    )));
    assert!(pair.a.direct_links.retries[&pair.link].due_ms.is_some());
}

/// +ciris (fourth review item 1): UNSUPPORTED (none configured) is not
/// final either: the peer may gain a facilitator, so A asks again, rarely.
#[test]
fn unsupported_is_asked_again_after_the_long_backoff() {
    use crate::traits::Clock;
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AcceptAll,
        None,
        ProbeProtocol::Rnsp,
    ));
    let start = pair.a.transport.clock().now_ms();
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    let due = pair.a.direct_links.retries[&pair.link]
        .due_ms
        .expect("a retry is scheduled");
    assert!(
        due >= start + super::direct_link::UNSUPPORTED_RETRY_MS,
        "not before the long backoff (jittered): {due} vs {start}"
    );
    assert_eq!(
        pair.a.direct_links.retries[&pair.link].attempt, 0,
        "no backoff step is spent"
    );
}

/// +ciris: both ends give the link a key of their hosts'.
fn give_host_key(pair: &mut Pair, ends: [bool; 2]) {
    if ends[0] {
        let (_, out) = pair.a.set_host_key(&pair.link, 0, &[7; 32]).unwrap();
        pair.pump_from_a(packets(&out));
    }
    if ends[1] {
        let (_, out) = pair.b.set_host_key(&pair.link, 0, &[7; 32]).unwrap();
        pair.pump_from_b(packets(&out));
    }
}

/// +ciris: a node that does without the links' own keys lets no address onto a
/// link before both its ends seal under a key of their hosts'.
#[test]
fn addresses_wait_for_the_hosts_key() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.a.set_links_need_host_key(true);
    let refused = |pair: &mut Pair| {
        let e = pair.a.propose_direct_link(&pair.link).unwrap_err();
        e == DirectLinkError::NoHostKey && pair.a.take_direct_link_jobs().is_empty()
    };
    assert!(refused(&mut pair));
    give_host_key(&mut pair, [true, false]);
    assert!(refused(&mut pair), "the peer has none");
    give_host_key(&mut pair, [false, true]);
    to_punch(&mut pair);
    // A second key takes nothing back.
    let mut pair = Pair::new();
    pair.a.set_links_need_host_key(true);
    pair.b.set_links_need_host_key(true);
    give_host_key(&mut pair, [true, true]);
    let _ = pair.a.set_host_key(&pair.link, 1, &[8; 32]).unwrap();
    to_punch(&mut pair);
}

/// +ciris: nor does it take one. The peer hears that it is too soon, and can
/// ask again at once.
#[test]
fn a_request_from_before_the_hosts_key_is_answered_with_not_yet() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.b.set_links_need_host_key(true);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(pair.b.take_direct_link_jobs().is_empty());
    let too_soon = Failure::Rejected(wire::REJECT_NOT_YET);
    assert!(pair.a_events.iter().any(|event| {
        matches!(event, NodeEvent::DirectLinkFailed { failure, .. } if *failure == too_soon)
    }));
    let _ = pair.a.take_direct_link_jobs();
    give_host_key(&mut pair, [true, true]);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
}

#[test]
fn the_default_policy_refuses_and_leaves_the_link_alone() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::default());
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));

    assert!(pair.b.take_direct_link_jobs().is_empty(), "B never probes");
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::Rejected(REJECT_POLICY),
            proposed: true,
            ..
        }
    )));
    assert_eq!(
        pair.a.take_direct_link_jobs(),
        [DirectLinkJob::Release { session }],
        "A drops its probe socket"
    );
    // The link still works on the mesh.
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"still here").unwrap();
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    assert!(ev.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"still here"
    )));
}

#[test]
fn identified_only_accepts_once_the_peer_identifies() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::IdentifiedOnly);

    // A is anonymous on this link: B refuses.
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(pair.b.take_direct_link_jobs().is_empty());

    // A identifies, waits out the cooldown, and B now accepts.
    let identity = Identity::generate(&mut OsRng);
    let out = pair
        .a
        .identify_link(&pair.link, &identity)
        .expect("identify");
    pair.pump_from_a(packets(&out));
    pair.advance(crate::node::PROPOSAL_COOLDOWN_MS);
    let _ = pair.a.take_direct_link_jobs();
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
}

/// +ciris (fourth review B): under identified_only, an identity costs
/// nothing to make, so being identified is no trust: B accepts the
/// identified peer but does not escalate toward it, unless its host says
/// so. The Punch job carries the peer's identity for the budget.
#[test]
fn identified_only_does_not_escalate_without_the_hosts_decision() {
    for host in [None, Some(true)] {
        let mut pair = Pair::new();
        pair.configure(DirectLinkPolicy::IdentifiedOnly);
        let identity = Identity::generate(&mut OsRng);
        let out = pair
            .a
            .identify_link(&pair.link, &identity)
            .expect("identify");
        pair.pump_from_a(packets(&out));
        if let Some(h) = host {
            pair.b.set_direct_link_escalation(&pair.link, Some(h));
        }
        pair.propose();
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed(&session, Some(a_public()));
        pair.pump_from_a(packets(&out));
        assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
        let _ = pair.b.direct_link_probed(&session, Some(b_public()));
        match pair.b.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch {
                escalate,
                peer_identity,
                ..
            }] => {
                assert_eq!(*escalate, host == Some(true), "{host:?}");
                assert_eq!(*peer_identity, Some(*identity.hash()));
            }
            other => panic!("expected one punch, got {other:?}"),
        }
    }
}

/// +ciris (fourth review B): proposing is not trust. B never initiated the
/// link, so when it proposes (ask_host, no host decision) its punch does
/// not escalate: a stranger's link to a node that proposes by default
/// cannot aim its spray.
#[test]
fn a_proposer_on_a_link_it_did_not_open_does_not_escalate() {
    let mut pair = Pair::new();
    pair.a.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AcceptAll,
        Some(facilitator()),
        ProbeProtocol::Rnsp,
    ));
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AskHost,
        Some(facilitator()),
        ProbeProtocol::Rnsp,
    ));
    let out = pair.b.propose_direct_link(&pair.link).expect("B proposes");
    pair.pump_from_b(packets(&out));
    let session = only_probe(&pair.b.take_direct_link_jobs());
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    pair.pump_from_b(packets(&out));
    assert_eq!(only_probe(&pair.a.take_direct_link_jobs()), session);
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    let _ = pair.a.take_direct_link_jobs();
    pair.pump_from_a(packets(&out));
    match pair.b.take_direct_link_jobs().as_slice() {
        [DirectLinkJob::Punch { escalate, .. }] => assert!(!*escalate),
        other => panic!("expected one punch, got {other:?}"),
    }
}

/// +ciris (strategy review, the commit race): the peer's commit wait ran
/// out while its COMPLETE was still crossing the relay; this side moved on
/// that COMPLETE, then hears the peer's REJECT for the same session. A
/// direct side honours it and goes back to the relay instead of staying
/// direct alone.
#[test]
fn a_direct_side_honours_the_peers_abort_for_its_own_session() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_iface(&mut pair.a, "A_direct");
    let b_direct = add_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    // A stale REJECT from another session changes nothing.
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    let other = crate::direct_link::Signal::Reject {
        session: [0x99; 16],
        reason: wire::REJECT_PUNCH_FAILED,
    };
    assert!(pair.a.send_direct_link_signal(&pair.link, &other, now));
    pair.advance(1_000);
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    let abort = crate::direct_link::Signal::Reject {
        session,
        reason: wire::REJECT_PUNCH_FAILED,
    };
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    assert!(pair.a.send_direct_link_signal(&pair.link, &abort, now));
    pair.advance(1_000);
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        None,
        "B left the direct path"
    );
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkLost { interface_index, .. } if *interface_index == b_direct
    )));
}

/// +ciris (review pass 5, item 1): the commit race again, for the link MTU.
/// B moves on A's COMPLETE (and lowers); A's commit wait runs out with B's
/// COMPLETE still on the relay (A sends REJECT, B comes back); B's COMPLETE
/// then reaches A. A side lowers exactly when it holds both COMPLETEs, so A
/// lowers then and the two ends agree on the link MDU.
#[test]
fn after_the_commit_race_both_ends_agree_on_the_mtu() {
    let mut pair = Pair::new();
    // A link over TCP-sized MTU, which a move lowers.
    large_mtu(&mut pair, 16_384);
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_iface(&mut pair.a, "A_direct");
    let b_direct = add_iface(&mut pair.b, "B_direct");
    // A's punch succeeds: COMPLETE to B, which is still punching.
    let out = pair.a.direct_link_punched(&session, Some(a_direct));
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    pair.b_events.extend(ev);
    // B's succeeds: it holds A's COMPLETE, so it moves at once. Its own
    // COMPLETE is held back from A.
    let out = pair.b.direct_link_punched(&session, Some(b_direct));
    let mut held_complete = packets(&out);
    // The COMPLETE may wait out the channel's pacing: B's next tick sends it.
    pair.b.transport.clock().advance(1_000);
    held_complete.extend(packets(&pair.b.handle_timeout()));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    let b_mtu = pair.b.links.get(&pair.link).unwrap().negotiated_mtu();
    // A's commit wait runs out: REJECT to B, which comes back.
    let wait = crate::direct_link::session::COMMIT_TIMEOUT_MS
        + crate::direct_link::session::NOMINATION_GRACE_MS;
    pair.a.transport.clock().advance(wait + 1_000);
    let out = pair.a.handle_timeout();
    pair.a_events.extend(out.events.clone());
    assert!(a_failed(&pair).contains(&Failure::Timeout));
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    pair.b_events.extend(ev);
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        None,
        "B came back"
    );
    // B's COMPLETE arrives late: A lowers to match.
    let a_before = pair.a.links.get(&pair.link).unwrap().negotiated_mtu();
    assert_ne!(a_before, b_mtu, "the disagreement the fix removes");
    let _ = deliver(&mut pair.a, pair.a_mesh, held_complete);
    let a_after = pair.a.links.get(&pair.link).unwrap().negotiated_mtu();
    assert_eq!(a_after, b_mtu, "both ends at one MTU");
}

/// +ciris (strategy model): a miss is retried whichever verdict lands
/// first: the peer's REJECT PUNCH_FAILED arriving before this side's own
/// punch ends schedules the retry exactly as this side's own PunchFailed does.
#[test]
fn a_miss_is_retried_whichever_verdict_lands_first() {
    for peer_first in [true, false] {
        let mut pair = Pair::new();
        let (session, _) = to_punch(&mut pair);
        if peer_first {
            let out = pair.b.direct_link_punched(&session, None);
            pair.pump_from_b(packets(&out));
            // The REJECT may wait out the channel's pacing after READY.
            pair.advance(2_000);
            assert!(
                a_failed(&pair).contains(&Failure::Rejected(wire::REJECT_PUNCH_FAILED)),
                "{:?}",
                a_failed(&pair)
            );
        } else {
            let out = pair.a.direct_link_punched(&session, None);
            pair.a_events.extend(out.events.clone());
            pair.pump_from_a(packets(&out));
            assert!(a_failed(&pair).contains(&Failure::PunchFailed));
        }
        let retry = pair
            .a
            .direct_links
            .retries
            .get(&pair.link)
            .expect("the retry lives");
        assert!(retry.due_ms.is_some(), "peer_first={peer_first}");
        assert_eq!(retry.attempt, 1, "one backoff step, either way");
    }
}

/// +ciris (fourth review): at most MAX_DEFAULT_ESCALATIONS punches escalate
/// at once on the default rule; a third runs plain (escalate false, so no
/// knocks, spray or birthday sockets) instead of failing, and a host's yes
/// is not held to the cap. Ending a session frees its place.
#[test]
fn a_third_default_rule_escalation_runs_plain() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AskHost);
    let mut links = std::vec![pair.link];
    for _ in 0..3 {
        let (link, _, out) = pair
            .a
            .connect(pair.dest, &pair.signing_key)
            .expect("connect");
        pair.pump_from_a(packets(&out));
        links.push(link);
    }
    pair.b.set_direct_link_escalation(&links[3], Some(true));
    // A may escalate on every link, so its spray follows B's "b" alone.
    for link in &links {
        pair.a.set_direct_link_escalation(link, Some(true));
    }
    let mut escalates = Vec::new();
    let mut sprays = Vec::new();
    for link in &links {
        let out = pair.a.propose_direct_link(link).expect("propose");
        pair.pump_from_a(packets(&out));
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed(&session, Some(a_public()));
        pair.pump_from_a(packets(&out));
        let out = pair.b.accept_direct_link(link).expect("accept");
        pair.pump_from_b(packets(&out));
        let _ = only_probe(&pair.b.take_direct_link_jobs());
        // B's NAT is random: it would say "b" (review pass 5, item 5).
        let out = pair.b.direct_link_probed_with_candidates(
            &session,
            Some(b_public()),
            Vec::new(),
            Vec::new(),
            true,
        );
        match pair.b.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { escalate, .. }] => escalates.push(*escalate),
            other => panic!("expected one punch, got {other:?}"),
        }
        let _ = pair.a.take_direct_link_jobs();
        pair.pump_from_b(packets(&out));
        match pair.a.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { spray, .. }] => sprays.push(*spray),
            other => panic!("expected A's punch, got {other:?}"),
        }
    }
    assert_eq!(
        sprays,
        [true, true, false, true],
        "B promises \"b\" only with a place under the cap (pass 5, item 5)"
    );
    assert_eq!(
        escalates,
        [true, true, false, true],
        "two on the default rule, the third plain; the host's yes is not capped"
    );
    assert_eq!(super::direct_link::MAX_DEFAULT_ESCALATIONS, 2);
}

/// +ciris: a stranger with many links does not start as many attempts, each a
/// socket of this node's and packets to an address the stranger chose. One too
/// many hears "not now"; the end of another makes room.
#[test]
fn a_stranger_with_many_links_starts_only_so_many_attempts() {
    let asks = |pair: &mut Pair| {
        let (link, _, out) = pair
            .a
            .connect(pair.dest, &pair.signing_key)
            .expect("connect");
        pair.pump_from_a(packets(&out));
        let out = pair.a.propose_direct_link(&link).expect("propose");
        pair.pump_from_a(packets(&out));
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed(&session, Some(a_public()));
        pair.pump_from_a(packets(&out));
        (link, session, pair.b.take_direct_link_jobs())
    };
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    let mut last = None;
    for n in 0..MAX_ATTEMPTS_FOR_PEERS {
        let (_, session, jobs) = asks(&mut pair);
        assert_eq!(only_probe(&jobs), session, "attempt {n}");
        last = Some(session);
    }
    for _ in 0..2 {
        let (link, _, jobs) = asks(&mut pair);
        assert!(jobs.is_empty(), "{jobs:?}");
        assert!(pair.a_events.iter().any(|e| matches!(
            e,
            NodeEvent::DirectLinkFailed { link_id, failure, .. }
                if *link_id == link && *failure == Failure::Rejected(wire::REJECT_TOO_MANY)
        )));
        let retry = pair.a.direct_links.retries.get(&link);
        assert!(retry.is_some_and(|r| r.due_ms.is_some()), "it asks again");
        let _ = pair.a.take_direct_link_jobs();
    }

    let _ = pair.b.direct_link_probed(&last.unwrap(), None);
    let _ = pair.b.take_direct_link_jobs();
    let (_, session, jobs) = asks(&mut pair);
    assert_eq!(only_probe(&jobs), session);
}

/// +ciris (fourth review E): "b" asks the peer to spray toward us, which
/// helps only if this end may open its birthday sockets: with its own gate
/// closed A does not say it, so B (which would spray) does not.
#[test]
fn birthday_is_advertised_only_when_this_ends_gate_allows() {
    for (a_gate, b_sprays) in [(Some(false), false), (None, true)] {
        let mut pair = Pair::new();
        pair.configure(DirectLinkPolicy::AskHost);
        if let Some(g) = a_gate {
            pair.a.set_direct_link_escalation(&pair.link, Some(g));
        }
        pair.propose();
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed_with_candidates(
            &session,
            Some(a_public()),
            Vec::new(),
            Vec::new(),
            true,
        );
        pair.pump_from_a(packets(&out));
        let out = pair.b.accept_direct_link(&pair.link).expect("accept");
        pair.pump_from_b(packets(&out));
        let _ = only_probe(&pair.b.take_direct_link_jobs());
        let _ = pair.b.direct_link_probed(&session, Some(b_public()));
        match pair.b.take_direct_link_jobs().as_slice() {
            [DirectLinkJob::Punch { spray, .. }] => assert_eq!(*spray, b_sprays, "{a_gate:?}"),
            other => panic!("expected one punch, got {other:?}"),
        }
    }
}

/// +ciris (fourth review D): a host's "no" given while the link is still
/// establishing survives the establishment retry's re-key (#66) instead of
/// silently becoming the default "allow"; a decision for a link that does
/// not exist is not kept.
#[test]
fn the_hosts_no_survives_the_establishment_rekey() {
    let identity = Identity::generate(&mut OsRng);
    let signing_key = identity.ed25519_verifying().to_bytes();
    let mut b = NodeCoreBuilder::new().build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        crate::traits::NoStorage,
    );
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "mvrapp",
        &["directlink"],
    )
    .unwrap();
    dest.set_accepts_links(true);
    let dest_hash = *dest.hash();
    b.register_destination(dest);
    let mut a = NodeCoreBuilder::new().build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        crate::traits::NoStorage,
    );
    let b_mesh = add_iface(&mut b, "B_mesh");
    let a_mesh = add_iface(&mut a, "A_mesh");
    let (link, _, _lost) = a.connect(dest_hash, &signing_key).expect("connect");
    a.set_direct_link_escalation(&link, Some(false));
    // The first request is lost; A retries under a fresh id.
    let mut retry = Vec::new();
    for _ in 0..120 {
        a.transport.clock().advance(1_000);
        retry = packets(&a.handle_timeout());
        if a.resolve_link_id(&link) != link {
            break;
        }
    }
    let new_id = a.resolve_link_id(&link);
    assert_ne!(new_id, link, "the establishment re-keyed");
    assert_eq!(a.direct_links.escalation_trust.get(&new_id), Some(&false));
    assert!(
        !a.direct_links.escalation_trust.contains_key(&link),
        "no orphan"
    );
    let mut pair = Pair {
        a,
        b,
        a_mesh,
        b_mesh,
        link,
        dest: dest_hash,
        signing_key,
        a_events: Vec::new(),
        b_events: Vec::new(),
    };
    pair.pump_from_a(retry);
    assert_eq!(pair.a.active_link_count(), 1);
    assert!(!pair
        .a
        .direct_link_escalation_allowed(&link, crate::direct_link::Role::Initiator));
    // A decision for a link nobody holds is dropped.
    let unknown = LinkId::new([0xEE; 16]);
    pair.a.set_direct_link_escalation(&unknown, Some(true));
    assert!(!pair.a.direct_links.escalation_trust.contains_key(&unknown));
}

#[test]
fn proposals_need_a_facilitator_and_respect_the_cooldown() {
    let mut pair = Pair::new();
    assert_eq!(
        pair.a.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NoFacilitator
    );
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    assert_eq!(
        pair.a.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::AlreadyUpgrading
    );
    // The facilitator never answers: the session times out on its own.
    pair.advance(crate::direct_link::session::DISCOVER_TIMEOUT_MS);
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::ProbeFailed,
            ..
        }
    )));
    assert_eq!(
        pair.a.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::CoolingDown
    );
    assert_eq!(
        pair.a
            .propose_direct_link(&LinkId::new([9; 16]))
            .unwrap_err(),
        DirectLinkError::NoActiveLink
    );
}

#[test]
fn a_peer_that_goes_quiet_times_the_upgrade_out() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    // B accepted but its facilitator probe never comes back; A gives up
    // waiting for READY, B gives up probing.
    pair.advance(crate::direct_link::session::READY_TIMEOUT_MS);
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::Timeout,
            proposed: true,
            ..
        }
    )));
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::ProbeFailed,
            proposed: false,
            ..
        }
    )));
}

#[test]
fn a_failed_punch_ends_both_sessions_quietly() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let out = pair.a.direct_link_punched(&session, None);
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::PunchFailed,
            ..
        }
    )));
    assert_eq!(
        pair.a.take_direct_link_jobs(),
        [DirectLinkJob::Release { session }]
    );
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
}

#[test]
fn closing_the_link_retires_its_direct_interface() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    b_commits_first(&mut pair, &session);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let _ = pair.a.direct_link_punched(&session, Some(a_direct));
    let _ = pair.a.take_direct_link_jobs();

    let _ = pair.a.close_link(&pair.link);
    // +ciris (leviculum#136): held for a link that may be coming up there.
    assert_eq!(pair.a.take_direct_link_jobs(), []);
    pair.a.transport.clock().advance(HELD_PATH_MS);
    let _ = pair.a.handle_timeout();
    assert_eq!(
        pair.a.take_direct_link_jobs(),
        [DirectLinkJob::CloseInterface {
            interface_index: a_direct
        }]
    );
}

#[test]
fn a_punch_that_lands_after_the_link_closed_hands_its_interface_back() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let _ = pair.a.close_link(&pair.link);
    assert_eq!(
        pair.a.take_direct_link_jobs(),
        [DirectLinkJob::Release { session }]
    );
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let _ = pair.a.direct_link_punched(&session, Some(a_direct));
    assert_eq!(
        pair.a.take_direct_link_jobs(),
        [
            DirectLinkJob::CloseInterface {
                interface_index: a_direct
            },
            DirectLinkJob::Release { session }
        ]
    );
}

/// Bring both sides of a punched pair onto their direct interfaces.
/// Both sides' punches succeed, and their COMPLETEs cross over the relay
/// (the two-sided commit, leviculum#89): A finishes first, B then finds A's
/// COMPLETE waiting and moves at once, and A moves on B's.
fn punch_both(
    pair: &mut Pair,
    session: &crate::direct_link::SessionId,
    a_direct: usize,
    b_direct: usize,
) {
    let out = pair.a.direct_link_punched(session, Some(a_direct));
    pair.a_events.extend(out.events.clone());
    let to_b = packets(&out);
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, to_b);
    pair.b_events.extend(ev);
    let out = pair.b.direct_link_punched(session, Some(b_direct));
    pair.b_events.extend(out.events.clone());
    pair.pump_from_b(packets(&out));
    // B's COMPLETE may wait a tick behind its channel's pacing.
    for _ in 0..10 {
        if pair.a.direct_link_interface(&pair.link).is_some() {
            break;
        }
        pair.advance(200);
    }
}

/// B's punch succeeds first and its COMPLETE reaches A over the relay, so
/// A's own punch verdict alone decides A (the two-sided commit,
/// leviculum#89). B is left waiting on A's COMPLETE, which these tests do
/// not deliver.
fn b_commits_first(pair: &mut Pair, session: &crate::direct_link::SessionId) {
    let b_direct = add_direct_iface(&mut pair.b, "B_direct_first");
    let out = pair.b.direct_link_punched(session, Some(b_direct));
    let mut to_a = packets(&out);
    for _ in 0..10 {
        if !to_a.is_empty() {
            break;
        }
        // The COMPLETE may wait a tick behind B's channel pacing.
        pair.b.transport.clock().advance(200);
        pair.a.transport.clock().advance(200);
        to_a = packets(&pair.b.handle_timeout());
    }
    let (_, ev) = deliver(&mut pair.a, pair.a_mesh, to_a);
    pair.a_events.extend(ev);
}

fn established(pair: &mut Pair) -> (usize, usize) {
    let (session, _) = to_punch(pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(pair, &session, a_direct, b_direct);
    (a_direct, b_direct)
}

#[test]
fn a_full_application_sink_does_not_hold_back_signals() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    // B's host has no room for one more message.
    pair.b.set_channel_delivery_budget(Some(0));
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert_eq!(
        only_probe(&pair.b.take_direct_link_jobs()),
        session,
        "B took the REQUEST although its application sink is full"
    );
    // An application message is still refused.
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"waits").unwrap();
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    assert!(!ev
        .iter()
        .any(|e| matches!(e, NodeEvent::MessageReceived { .. })));
}

#[test]
fn a_direct_link_whose_fallback_died_closes_when_the_direct_path_dies() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    // The relayed interface goes first; the link carries on directly.
    let _ = pair.a.handle_interface_down(InterfaceId(pair.a_mesh));
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    assert_eq!(pair.a.active_link_count(), 1);
    // Then the direct one: nothing left to fall back to.
    let out = pair.a.handle_interface_down(InterfaceId(a_direct));
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::LinkClosed { link_id, .. } if *link_id == pair.link
    )));
    assert_eq!(
        pair.a.active_link_count(),
        0,
        "not pinned to a dead interface"
    );
}

#[test]
fn moving_onto_a_direct_interface_lowers_a_large_link_mtu_on_both_ends() {
    let mut pair = Pair::new();
    for node in [&mut pair.a, &mut pair.b] {
        let link = node.links.get_mut(&pair.link).unwrap();
        link.set_negotiated_mtu_for_test(16_384);
    }
    established(&mut pair);
    let a = pair.a.links.get(&pair.link).unwrap();
    let b = pair.b.links.get(&pair.link).unwrap();
    assert_eq!(a.negotiated_mtu(), crate::direct_link::DIRECT_LINK_MTU);
    assert_eq!(b.negotiated_mtu(), crate::direct_link::DIRECT_LINK_MTU);
    assert_eq!(a.mdu(), b.mdu(), "both ends agree on the MDU");
}

#[test]
fn a_restarted_driver_abandons_every_direct_link_and_session() {
    let mut pair = Pair::new();
    established(&mut pair);
    let out = pair.a.abandon_direct_links();
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert!(pair.a.take_direct_link_jobs().is_empty());
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"relayed").unwrap();
    assert!(sent(&out)
        .iter()
        .all(|(iface, _)| *iface == Some(pair.a_mesh)));

    // A session in flight fails instead of waiting on a socket that is gone.
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let _ = pair.a.take_direct_link_jobs();
    let out = pair.a.abandon_direct_links();
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkFailed { proposed: true, .. })));
}

#[test]
fn a_busy_channel_delays_signals_instead_of_failing_the_upgrade() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    // B's channel is saturated: messages it sent are unproved (lost on the
    // way), so when the REQUEST arrives the ACCEPT cannot go at once.
    let mut saturated = false;
    for _ in 0..64 {
        if pair.b.send_on_link(&pair.link, b"busy").is_err() {
            saturated = true;
            break;
        }
    }
    assert!(saturated, "B's channel pushes back");
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert_eq!(
        only_probe(&pair.b.take_direct_link_jobs()),
        session,
        "B's session survived the backpressure"
    );
    assert_eq!(
        pair.b.direct_link_outbox_len(),
        1,
        "the ACCEPT is held, not dropped"
    );
    // B's earlier messages are retransmitted and proved, its window opens,
    // and the tick flushes the ACCEPT, all inside A's proposal timeout.
    for _ in 0..18 {
        if pair.b.direct_link_outbox_len() == 0 {
            break;
        }
        pair.advance(500);
    }
    assert_eq!(pair.b.direct_link_outbox_len(), 0, "flushed on a tick");
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    pair.pump_from_b(packets(&out));
    pair.advance(2_000);
    let _ = only_punch(&pair.b.take_direct_link_jobs());
    let _ = only_punch(&pair.a.take_direct_link_jobs());
    assert!(!pair
        .a_events
        .iter()
        .chain(pair.b_events.iter())
        .any(|e| matches!(e, NodeEvent::DirectLinkFailed { .. })));
}

#[test]
fn a_link_gone_stale_on_its_direct_path_falls_back_and_nudges_the_peer() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    let _ = pair.a.take_direct_link_jobs();
    // The direct path dies: nothing A sends arrives, nothing arrives at A.
    let mut out_on_mesh = false;
    let mut stale = false;
    for _ in 0..600 {
        pair.a.transport.clock().advance(1_000);
        let out = pair.a.handle_timeout();
        if out
            .events
            .iter()
            .any(|e| matches!(e, NodeEvent::LinkStale { .. }))
        {
            stale = true;
            assert!(out
                .events
                .iter()
                .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
            out_on_mesh = sent(&out)
                .iter()
                .any(|(iface, _)| *iface == Some(pair.a_mesh));
            break;
        }
    }
    assert!(stale, "the link went stale");
    assert!(out_on_mesh, "a keepalive went out over the relay at once");
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert!(pair
        .a
        .take_direct_link_jobs()
        .contains(&DirectLinkJob::CloseInterface {
            interface_index: a_direct
        }));
    assert_eq!(
        pair.a.link_count(),
        1,
        "stale, waiting on the relay, not closed"
    );
}

/// +ciris (leviculum#131): B went back to the relay and its word of it was
/// lost. What B sends there meanwhile does not bring A back, since a late
/// packet looks the same, but A answers it where it came from, so B's window
/// opens; and the word, repeated by B's channel, does.
#[test]
fn a_returned_peers_traffic_is_answered_over_the_relay_and_its_word_brings_the_end_back() {
    let mut pair = Pair::new();
    let (a_direct, b_direct) = established(&mut pair);
    let _ = pair.a.take_direct_link_jobs();
    pair.b.transport.clock().advance(1_000);
    pair.a.transport.clock().advance(1_000);
    // The word leaves at once, and gets lost.
    let lost = pair.b.handle_interface_down(InterfaceId(b_direct));
    assert!(has_mesh_channel_packet(&lost, pair.b_mesh));

    for (text, wait) in [("early", 200), ("late", crate::node::FALLBACK_GRACE_MS)] {
        pair.b.transport.clock().advance(wait);
        pair.a.transport.clock().advance(wait);
        let out = pair.b.send_on_link(&pair.link, text.as_bytes()).unwrap();
        let mut answers = Vec::new();
        for pkt in packets(&out) {
            let tick = pair.a.handle_packet(InterfaceId(pair.a_mesh), &pkt);
            answers.extend(sent(&tick));
        }
        assert_eq!(answers.len(), 1, "one proof for {text}");
        assert_eq!(answers[0].0, Some(pair.a_mesh), "over the relay");
        assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
        // B's keepalive, asked on the relay, is answered there too.
        let probe = pair.b.links[&pair.link].build_keepalive_packet().unwrap();
        let echo = pair.a.handle_packet(InterfaceId(pair.a_mesh), &probe);
        assert!(sent(&echo).iter().all(|(i, _)| *i == Some(pair.a_mesh)));
        let _ = deliver(
            &mut pair.b,
            pair.b_mesh,
            answers.into_iter().map(|(_, d)| d).collect(),
        );
        let channel = pair.b.links[&pair.link].channel().unwrap();
        assert_eq!(channel.outstanding(), 1, "only its word is unproven");
    }

    // B's channel repeats the word: it is all A was missing.
    let out = pair.b.handle_timeout();
    let (_, ev) = deliver(&mut pair.a, pair.a_mesh, packets(&out));
    assert!(ev
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
    let heard: Vec<&[u8]> = ev
        .iter()
        .filter_map(|e| match e {
            NodeEvent::MessageReceived { data, .. } => Some(data.as_slice()),
            _ => None,
        })
        .collect();
    assert_eq!(heard, [&b"early"[..], &b"late"[..]]);
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert!(closes(&pair.a.take_direct_link_jobs(), a_direct));
}

/// B moves on its own verdict, for a proposer that does not know the
/// two-sided commit (rns-rs, leviculum before leviculum#89). Returns B's
/// direct interface.
fn b_moves_alone(pair: &mut Pair) -> usize {
    pair.configure(DirectLinkPolicy::AcceptAll);
    let session = [7; 16];
    let request = crate::direct_link::Signal::request(
        session,
        facilitator(),
        a_public(),
        ProbeProtocol::Rnsp,
    );
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    assert!(pair.a.send_direct_link_signal(&pair.link, &request, now));
    let out = pair.a.handle_timeout();
    pair.pump_from_a(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    pair.pump_from_b(packets(&out));
    let _ = only_punch(&pair.b.take_direct_link_jobs());
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    let _ = pair.b.direct_link_punched(&session, Some(b_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    b_direct
}

/// Without the two-sided commit a peer whose own punch failed never moved,
/// and does not say so: its relayed traffic past the grace is all there is.
#[test]
fn a_peer_without_the_commit_that_never_moved_brings_the_moved_end_back() {
    let mut pair = Pair::new();
    let b_direct = b_moves_alone(&mut pair);
    pair.advance(1_000);
    let early = packets(&pair.a.send_on_link(&pair.link, b"early").unwrap());
    let _ = deliver(&mut pair.b, pair.b_mesh, early);
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        Some(b_direct),
        "inside the grace it may be a straggler"
    );
    pair.b
        .transport
        .clock()
        .advance(crate::node::FALLBACK_GRACE_MS);
    pair.a
        .transport
        .clock()
        .advance(crate::node::FALLBACK_GRACE_MS);
    let late = packets(&pair.a.send_on_link(&pair.link, b"late").unwrap());
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, late);
    assert!(ev
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);
}

/// Heard over the direct path, that peer did move: what still comes over the
/// relay from it is late. An rns-rs peer never goes back, so an end that read
/// it as a return left the peer alone on the path for good.
#[test]
fn a_peer_without_the_commit_heard_on_the_direct_path_is_only_late_on_the_relay() {
    let mut pair = Pair::new();
    let b_direct = b_moves_alone(&mut pair);
    pair.advance(1_000);
    let late = packets(&pair.a.send_on_link(&pair.link, b"late").unwrap());
    pair.b.transport.clock().advance(1_000);
    pair.a.transport.clock().advance(1_000);
    let direct = packets(&pair.a.send_on_link(&pair.link, b"direct").unwrap());
    let _ = deliver(&mut pair.b, b_direct, direct);
    pair.b
        .transport
        .clock()
        .advance(crate::node::FALLBACK_GRACE_MS);
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, late);
    assert!(ev.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"late"
    )));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
}

#[test]
fn the_stale_ends_nudge_alone_brings_the_peer_back_and_a_forged_keepalive_does_not() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    let _ = pair.a.take_direct_link_jobs();
    let _ = pair.b.take_direct_link_jobs();

    // A forged keepalive for the link, injected on B's relay past the grace:
    // keepalives are not encrypted, so it proves nothing about the peer.
    pair.b
        .transport
        .clock()
        .advance(crate::node::FALLBACK_GRACE_MS + 1_000);
    let forged = pair
        .a
        .links
        .get(&pair.link)
        .unwrap()
        .build_keepalive_packet()
        .unwrap();
    let _ = pair.b.handle_packet(InterfaceId(pair.b_mesh), &forged);
    assert!(
        pair.b.direct_link_interface(&pair.link).is_some(),
        "an unauthenticated packet must not pull B off its direct path"
    );
    // Nor does a channel packet that fails to decrypt: a real one from A,
    // tampered with on the way.
    pair.a.transport.clock().advance(1_000);
    let mut tampered = packets(&pair.a.send_on_link(&pair.link, b"x").unwrap());
    let last = tampered[0].len() - 1;
    tampered[0][last] ^= 0x55;
    let _ = pair.b.handle_packet(InterfaceId(pair.b_mesh), &tampered[0]);
    assert!(
        pair.b.direct_link_interface(&pair.link).is_some(),
        "a packet that does not decrypt must not pull B off its direct path"
    );

    // A's direct path dies; it goes stale, falls back, and nudges over the
    // relay. Nothing A sends reaches B except over the relay.
    let mut nudge = Vec::new();
    let mut fell_back = false;
    for _ in 0..600 {
        pair.a.transport.clock().advance(1_000);
        let out = pair.a.handle_timeout();
        fell_back |= out
            .events
            .iter()
            .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. }));
        if fell_back {
            nudge.extend(
                sent(&out)
                    .into_iter()
                    .filter(|(iface, _)| *iface == Some(pair.a_mesh))
                    .map(|(_, d)| d),
            );
            // The signal may wait a tick in the outbox behind channel pacing.
            if nudge.len() >= 2 {
                break;
            }
        }
    }
    assert!(nudge.len() >= 2, "a keepalive and an authenticated signal");
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    let _ = a_direct;

    // B, still direct, hears the authenticated nudge over the relay and
    // follows.
    pair.b.transport.clock().advance(1_000);
    let (_, ev) = deliver(&mut pair.b, pair.b_mesh, nudge);
    assert!(ev
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })));
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);
}

#[test]
fn a_session_id_in_use_on_another_link_is_refused() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    // A second link between the same two nodes.
    let (second, _, out) = pair
        .a
        .connect(pair.dest, &pair.signing_key)
        .expect("connect");
    pair.pump_from_a(packets(&out));
    pair.a.transport.clock().advance(1_000);
    pair.b.transport.clock().advance(1_000);

    let request = |session| crate::direct_link::Signal::Request {
        session,
        facilitator: facilitator(),
        initiator_public: a_public(),
        protocol: ProbeProtocol::Rnsp,
        initiator_local: Vec::new(),
        commit: false,
        initiator_predicted: alloc::vec::Vec::new(),
        host_payload: None,
        initiator_birthday: false,
        initiator_nominates: false,
        nomination_secret: None,
        initiator_reachable: None,
        initiator_reverses: false,
    };
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    assert!(pair
        .a
        .send_direct_link_signal(&pair.link, &request([7; 16]), now));
    assert!(pair
        .a
        .send_direct_link_signal(&second, &request([7; 16]), now));
    let out = pair.a.handle_timeout();
    pair.pump_from_a(packets(&out));
    let probes = pair
        .b
        .take_direct_link_jobs()
        .into_iter()
        .filter(|j| matches!(j, DirectLinkJob::Probe { .. }))
        .count();
    assert_eq!(probes, 1, "the reused id must not start a second session");
}

#[test]
fn an_expired_sessions_held_request_is_never_sent() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    // A's channel is saturated; its REQUEST will have to wait.
    let mut saturated = false;
    for _ in 0..64 {
        if pair.a.send_on_link(&pair.link, b"busy").is_err() {
            saturated = true;
            break;
        }
    }
    assert!(saturated);
    let _ = pair
        .a
        .propose_direct_link(&pair.link)
        .expect("proposal starts");
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let _ = pair.a.direct_link_probed(&session, Some(a_public()));
    assert_eq!(pair.a.direct_link_outbox_len(), 1, "the REQUEST is held");
    // Nothing gets through; the proposal times out.
    for _ in 0..12 {
        pair.a.transport.clock().advance(1_000);
        let _ = pair.a.handle_timeout();
    }
    assert_eq!(
        pair.a.direct_link_outbox_len(),
        0,
        "the dead session's REQUEST is dropped, not sent later"
    );
}

#[test]
fn a_link_with_no_fallback_that_goes_stale_retires_its_direct_interface() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    let _ = pair.a.take_direct_link_jobs();
    let _ = pair.a.handle_interface_down(InterfaceId(pair.a_mesh));
    let mut closed = false;
    for _ in 0..600 {
        pair.a.transport.clock().advance(1_000);
        let out = pair.a.handle_timeout();
        if out
            .events
            .iter()
            .any(|e| matches!(e, NodeEvent::LinkClosed { .. }))
        {
            closed = true;
            break;
        }
    }
    assert!(closed, "no route left: the link closes");
    assert!(pair
        .a
        .take_direct_link_jobs()
        .contains(&DirectLinkJob::CloseInterface {
            interface_index: a_direct
        }));
}

#[test]
fn a_link_that_went_stale_during_the_punch_is_live_again_when_it_lands() {
    // The relayed link went quiet while the punch ran (the punch window is
    // ten seconds; a fast link's stale time can be shorter).
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    pair.a
        .links
        .get_mut(&pair.link)
        .unwrap()
        .set_state(crate::link::LinkState::Stale);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    assert!(pair
        .a_events
        .iter()
        .any(|e| matches!(e, NodeEvent::LinkRecovered { .. })));
    assert_eq!(
        pair.a.links.get(&pair.link).unwrap().state(),
        crate::link::LinkState::Active
    );
}

fn has_mesh_channel_packet(out: &TickOutput, mesh: usize) -> bool {
    sent(out).iter().any(|(iface, data)| {
        *iface == Some(mesh)
            && crate::packet::Packet::unpack(data)
                .is_ok_and(|p| p.context == crate::packet::PacketContext::Channel)
    })
}

#[test]
fn a_dead_direct_interface_nudges_the_peer_over_the_relay() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.handle_interface_down(InterfaceId(a_direct));
    assert!(
        has_mesh_channel_packet(&out, pair.a_mesh) || pair.a.direct_link_outbox_len() == 1,
        "the authenticated nudge goes out (or waits its turn) over the relay"
    );
}

#[test]
fn a_full_sink_still_reproves_a_duplicate_signal() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    // The REQUEST reaches B, but B's proof of it is lost.
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    let _lost = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    pair.b.set_channel_delivery_budget(Some(0));
    // A retransmits; B must prove the duplicate although its sink is full.
    let mut proved = false;
    for _ in 0..20 {
        pair.a.transport.clock().advance(500);
        pair.b.transport.clock().advance(500);
        let retx = packets(&pair.a.handle_timeout());
        let (back, _) = deliver(&mut pair.b, pair.b_mesh, retx);
        if back.iter().any(|d| {
            crate::packet::Packet::unpack(d)
                .is_ok_and(|p| p.flags.packet_type == crate::packet::PacketType::Proof)
        }) {
            proved = true;
            break;
        }
    }
    assert!(proved, "the duplicate REQUEST is proved");
}

#[test]
fn a_responders_queued_reject_survives_its_session() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    // B's channel is saturated before the REQUEST lands.
    let mut saturated = false;
    for _ in 0..64 {
        if pair.b.send_on_link(&pair.link, b"busy").is_err() {
            saturated = true;
            break;
        }
    }
    assert!(saturated);
    let _ = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    let _ = pair.b.take_direct_link_jobs();
    // Its probe fails: the session ends, its REJECT must still go.
    let _ = pair.b.direct_link_probed(&session, None);
    assert_eq!(
        pair.b.direct_link_outbox_len(),
        1,
        "the REJECT waits for the channel; the stale ACCEPT does not"
    );
}

#[test]
fn a_channel_message_too_big_for_udp_holds_the_link_on_the_relay() {
    let mut pair = Pair::new();
    for node in [&mut pair.a, &mut pair.b] {
        node.links
            .get_mut(&pair.link)
            .unwrap()
            .set_negotiated_mtu_for_test(16_384);
    }
    let (session, _) = to_punch(&mut pair);
    b_commits_first(&mut pair, &session);
    // A big message sized for the TCP-era MTU is out and not yet proved.
    pair.a.transport.clock().advance(1_000);
    let big = std::vec![9u8; 4_000];
    let out = pair.a.send_on_link(&pair.link, &big).expect("send");
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let punched = pair.a.direct_link_punched(&session, Some(a_direct));
    assert!(
        !punched
            .events
            .iter()
            .any(|e| matches!(e, NodeEvent::DirectLinkEstablished { .. })),
        "not while it could be retransmitted at a size UDP cannot carry"
    );
    // It is delivered and proved over the relay; the link then moves.
    pair.pump_from_a(packets(&out));
    pair.advance(2_000);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
}

#[test]
fn the_heap_census_counts_direct_link_state() {
    let mut pair = Pair::new();
    let before = pair.a.heap_census().links;
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    assert!(
        pair.a.heap_census().links > before,
        "a running session shows in the links component"
    );
}

#[test]
fn a_peer_cannot_propose_again_inside_the_cooldown() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    // A first proposal fails at the punch; the peer proposes again at once.
    let (session, _) = to_punch(&mut pair);
    let _ = pair.b.direct_link_punched(&session, None);
    let _ = pair.b.take_direct_link_jobs();
    let request = crate::direct_link::Signal::Request {
        session: [9; 16],
        facilitator: facilitator(),
        initiator_public: a_public(),
        protocol: ProbeProtocol::Rnsp,
        initiator_local: Vec::new(),
        commit: false,
        initiator_predicted: alloc::vec::Vec::new(),
        host_payload: None,
        initiator_birthday: false,
        initiator_nominates: false,
        nomination_secret: None,
        initiator_reachable: None,
        initiator_reverses: false,
    };
    pair.a.transport.clock().advance(1_000);
    pair.b.transport.clock().advance(1_000);
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    assert!(pair.a.send_direct_link_signal(&pair.link, &request, now));
    let out = pair.a.handle_timeout();
    pair.pump_from_a(packets(&out));
    assert!(
        !pair
            .b
            .take_direct_link_jobs()
            .iter()
            .any(|j| matches!(j, DirectLinkJob::Probe { .. })),
        "B refuses to probe again inside the cooldown"
    );
}

#[test]
fn a_nudge_inside_the_grace_still_brings_the_peer_back() {
    let mut pair = Pair::new();
    let (_, b_direct) = established(&mut pair);
    // B loses its direct interface a second after the upgrade and nudges.
    pair.a.transport.clock().advance(1_000);
    pair.b.transport.clock().advance(1_000);
    let mut nudge = Vec::new();
    for step in 0..6 {
        let out = if step == 0 {
            pair.b.handle_interface_down(InterfaceId(b_direct))
        } else {
            pair.b.transport.clock().advance(200);
            pair.b.handle_timeout()
        };
        nudge.extend(
            sent(&out)
                .into_iter()
                .filter(|(iface, _)| *iface == Some(pair.b_mesh))
                .map(|(_, d)| d),
        );
    }
    assert!(!nudge.is_empty());
    let (_, ev) = deliver(&mut pair.a, pair.a_mesh, nudge);
    assert!(
        ev.iter()
            .any(|e| matches!(e, NodeEvent::DirectLinkLost { .. })),
        "the authenticated nudge counts during the grace"
    );
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
}

/// +ciris (leviculum#131): B moved and went back at once, and its word, a
/// COMPLETE for the same session, overtook the COMPLETE that moves A and says
/// at what MTU. Released from the channel's ring by it, the word is read
/// after it: the other way round A moved, and went back, at an MTU B does not
/// have.
#[test]
fn a_word_that_overtook_the_commit_is_read_after_it() {
    let mut pair = Pair::new();
    large_mtu(&mut pair, 16_384);
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface_at(&mut pair.a, "A_direct", Some(1_280));
    let b_direct = add_direct_iface_at(&mut pair.b, "B_direct", Some(1_280));
    pair.advance(1_000);
    let out = pair.a.direct_link_punched(&session, Some(a_direct));
    let _ = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    let commit = pair.b.direct_link_punched(&session, Some(b_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    let back = pair.b.retire_direct_link(&pair.link).unwrap();

    let _ = deliver(&mut pair.a, pair.a_mesh, packets(&back));
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    let (_, ev) = deliver(&mut pair.a, a_direct, packets(&commit));
    let of_a: Vec<&str> = ev
        .iter()
        .filter_map(|e| match e {
            NodeEvent::DirectLinkEstablished { .. } => Some("moved"),
            NodeEvent::DirectLinkLost { .. } => Some("back"),
            _ => None,
        })
        .collect();
    assert_eq!(of_a, ["moved", "back"]);
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    let mtu = |node: &Node| node.links[&pair.link].negotiated_mtu();
    assert_eq!((mtu(&pair.a), mtu(&pair.b)), (1_280, 1_280));
}

#[test]
fn a_fallback_that_died_before_the_move_is_no_fallback() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    b_commits_first(&mut pair, &session);
    // The relay goes while the punch runs.
    let _ = pair.a.handle_interface_down(InterfaceId(pair.a_mesh));
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let _ = pair.a.direct_link_punched(&session, Some(a_direct));
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    // So losing the direct path closes the link rather than repointing it
    // at the dead relay index.
    let out = pair.a.handle_interface_down(InterfaceId(a_direct));
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::LinkClosed { .. })));
}

/// +ciris (leviculum#136): a link that waits for the peer's verdict is closed
/// over the path it was punched toward as well. Where the notice over the relay
/// is lost, a peer that has moved already still hears of it.
#[test]
fn a_link_closed_before_it_has_moved_is_closed_over_both_ways() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let _ = pair.a.direct_link_punched(&session, Some(a_direct));
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    let notices = sent(&pair.a.close_link(&pair.link));
    let over: Vec<_> = notices.iter().map(|(iface, _)| *iface).collect();
    assert_eq!(over, [Some(pair.a_mesh), Some(a_direct)]);
    assert_eq!(notices[0].1, notices[1].1);
}

#[test]
fn a_pending_resource_advertisement_holds_the_link_on_the_relay() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    pair.b
        .set_resource_strategy(&pair.link, crate::resource::ResourceStrategy::AcceptApp)
        .unwrap();
    pair.a.transport.clock().advance(1_000);
    let (_, tick) = pair
        .a
        .send_resource(&pair.link, &[5u8; 2_000], None, true)
        .unwrap();
    let _ = deliver(&mut pair.b, pair.b_mesh, packets(&tick));
    assert!(pair.b.links.get(&pair.link).unwrap().has_pending_resource());
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    let _ = pair.b.direct_link_punched(&session, Some(b_direct));
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        None,
        "not while the application has not answered the advertisement"
    );
}

#[test]
fn a_restart_takes_the_old_direct_interface_down_in_full() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    assert!(pair.a.transport.interface_name(a_direct).is_some());
    let out = pair.a.abandon_direct_links();
    assert!(out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::InterfaceDown(i) if *i == a_direct)));
    assert!(
        pair.a.transport.interface_name(a_direct).is_none(),
        "transport forgets the interface, not only the link's attachment"
    );
}

// ─── +ciris leviculum#82: the host decides (AskHost) ───────────────────

/// Run A's proposal up to B receiving its REQUEST, B holding `AskHost`.
fn asked(pair: &mut Pair) -> [u8; 16] {
    pair.configure(DirectLinkPolicy::AskHost);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    session
}

fn requested(events: &[NodeEvent], link: LinkId) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, NodeEvent::DirectLinkRequested { link_id, .. } if *link_id == link))
        .count()
}

fn a_failed(pair: &Pair) -> Vec<Failure> {
    pair.a_events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::DirectLinkFailed {
                failure,
                proposed: true,
                ..
            } => Some(*failure),
            _ => None,
        })
        .collect()
}

#[test]
fn ask_host_holds_the_request_and_does_nothing_else_until_answered() {
    let mut pair = Pair::new();
    let session = asked(&mut pair);
    assert_eq!(
        requested(&pair.b_events, pair.link),
        1,
        "B asks its host once"
    );
    assert!(
        pair.b.take_direct_link_jobs().is_empty(),
        "nothing probed before the host answers"
    );
    assert!(a_failed(&pair).is_empty(), "A is still waiting");

    // The host accepts: the existing flow, through to both sides punching.
    let out = pair.b.accept_direct_link(&pair.link).expect("accept");
    pair.pump_from_b(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    let (_, b_peer, _) = only_punch(&pair.b.take_direct_link_jobs());
    pair.pump_from_b(packets(&out));
    let (_, a_peer, _) = only_punch(&pair.a.take_direct_link_jobs());
    assert_eq!(a_peer, b_public());
    assert_eq!(b_peer, a_public());
    assert_eq!(
        pair.b.accept_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NoPendingRequest,
        "answered once"
    );
}

fn confirming(policy: DirectLinkPolicy) -> DirectLinkConfig {
    DirectLinkConfig::new(policy, Some(facilitator()), ProbeProtocol::Rnsp)
        .with_confirm_address(true)
}

fn address_due(events: &[NodeEvent], link: LinkId, by_us: bool) -> usize {
    events
        .iter()
        .filter(|e| {
            matches!(e, NodeEvent::DirectLinkAddressDue { link_id, proposed }
                if *link_id == link && *proposed == by_us)
        })
        .count()
}

/// The host's word holds back the reachable address (`"e"`, gap 1) with the
/// probed one: it rides the same REQUEST or READY. Would catch a merge of the
/// two lines that asks before one address goes out and sends the other.
#[test]
fn the_reachable_address_waits_for_the_hosts_word_too() {
    let mapped: SocketAddr = "203.0.113.77:50123".parse().unwrap();
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AskHost);
    pair.a
        .set_direct_link_config(confirming(DirectLinkPolicy::Reject));
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    pair.a.note_direct_link_reachable(&session, Some(mapped));
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    assert_eq!(packets(&out).len(), 0, "nothing leaves unasked");
    assert_eq!(address_due(&out.events, pair.link, true), 1);
    pair.advance(1_000);
    assert_eq!(requested(&pair.b_events, pair.link), 0, "B heard of it");
    // The host's yes sends the REQUEST, with both.
    let out = pair.a.show_direct_link_address(&pair.link).expect("held");
    pair.pump_from_a(packets(&out));
    assert_eq!(requested(&pair.b_events, pair.link), 1);
}

/// The host's no, or its "not yet", in the seconds between its yes and the
/// address going out: the peer never gets the address, whichever end proposed,
/// whether the probe still runs or is done, and whether a facilitator named the
/// address (IPv4) or it is the node's own global IPv6. Would catch a contact
/// removed during the probe who still learns where this node is.
#[test]
fn a_no_before_the_address_goes_out_keeps_it_from_the_peer() {
    use super::DirectLinkRefusal as R;
    let v6: SocketAddr = "[2001:db8::7]:40001".parse().unwrap();
    for (refusal, reason) in [
        (R::Policy, REJECT_POLICY),
        (R::NotYet, wire::REJECT_NOT_YET),
    ] {
        for address in [a_public(), v6] {
            for probe_done in [false, true] {
                // This node proposed.
                let mut pair = Pair::new();
                pair.configure(DirectLinkPolicy::AskHost);
                pair.a
                    .set_direct_link_config(confirming(DirectLinkPolicy::Reject));
                pair.propose();
                let session = only_probe(&pair.a.take_direct_link_jobs());
                let probed = |node: &mut Node| node.direct_link_probed(&session, Some(address));
                if probe_done {
                    let out = probed(&mut pair.a);
                    assert_eq!(packets(&out).len(), 0, "nothing leaves unasked");
                    assert_eq!(address_due(&out.events, pair.link, true), 1);
                }
                let out = pair.a.end_direct_link_attempt(&pair.link, refusal).unwrap();
                pair.a_events.extend(out.events.clone());
                pair.pump_from_a(packets(&out));
                if !probe_done {
                    let out = probed(&mut pair.a);
                    pair.pump_from_a(packets(&out));
                }
                pair.advance(3_000);
                assert_eq!(requested(&pair.b_events, pair.link), 0, "B heard of it");
                assert!(pair.b.take_direct_link_jobs().is_empty());
                assert_eq!(a_failed(&pair), [Failure::Ended(reason)]);
                assert_eq!(
                    pair.a.show_direct_link_address(&pair.link).unwrap_err(),
                    DirectLinkError::NoAttempt,
                    "a yes after the no sends nothing"
                );

                // This node answered.
                let mut pair = Pair::new();
                let session = asked(&mut pair);
                pair.b
                    .set_direct_link_config(confirming(DirectLinkPolicy::AskHost));
                let out = pair.b.accept_direct_link(&pair.link).unwrap();
                pair.pump_from_b(packets(&out));
                assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
                let probed = |node: &mut Node| node.direct_link_probed(&session, Some(address));
                if probe_done {
                    let out = probed(&mut pair.b);
                    assert_eq!(packets(&out).len(), 0, "nothing leaves unasked");
                    assert_eq!(address_due(&out.events, pair.link, false), 1);
                }
                let out = pair.b.end_direct_link_attempt(&pair.link, refusal).unwrap();
                pair.b_events.extend(out.events.clone());
                pair.pump_from_b(packets(&out));
                if !probe_done {
                    let out = probed(&mut pair.b);
                    pair.pump_from_b(packets(&out));
                }
                pair.advance(3_000);
                assert!(
                    !pair
                        .a
                        .take_direct_link_jobs()
                        .iter()
                        .any(|j| matches!(j, DirectLinkJob::Punch { .. })),
                    "A has no address to punch"
                );
                assert_eq!(a_failed(&pair), [Failure::Rejected(reason)]);
                assert_eq!(b_failed(&pair), [Failure::Ended(reason)]);
            }
        }
    }
}

/// With the host's yes the attempt goes on as it does without the question.
#[test]
fn a_yes_sends_the_address_and_the_attempt_goes_on() {
    let mut pair = Pair::new();
    pair.a
        .set_direct_link_config(confirming(DirectLinkPolicy::Reject));
    pair.b
        .set_direct_link_config(confirming(DirectLinkPolicy::AcceptAll));
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let _ = pair.a.direct_link_probed(&session, Some(a_public()));
    let out = pair.a.show_direct_link_address(&pair.link).unwrap();
    pair.pump_from_a(packets(&out));
    assert_eq!(only_probe(&pair.b.take_direct_link_jobs()), session);
    let _ = pair.b.direct_link_probed(&session, Some(b_public()));
    let out = pair.b.show_direct_link_address(&pair.link).unwrap();
    pair.pump_from_b(packets(&out));
    let (_, b_peer, _) = only_punch(&pair.b.take_direct_link_jobs());
    let (_, a_peer, _) = only_punch(&pair.a.take_direct_link_jobs());
    assert_eq!((a_peer, b_peer), (b_public(), a_public()));
}

/// A host that does not say ends the attempt, and the peer is told.
#[test]
fn an_address_nobody_answers_for_is_not_sent() {
    let mut pair = Pair::new();
    let session = asked(&mut pair);
    pair.b
        .set_direct_link_config(confirming(DirectLinkPolicy::AskHost));
    let out = pair.b.accept_direct_link(&pair.link).unwrap();
    pair.pump_from_b(packets(&out));
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    assert_eq!(packets(&out).len(), 0);
    pair.advance(crate::node::ASK_ADDRESS_TIMEOUT_MS);
    assert_eq!(b_failed(&pair), [Failure::Ended(wire::REJECT_NO_ANSWER)]);
    assert_eq!(a_failed(&pair), [Failure::Rejected(wire::REJECT_NO_ANSWER)]);
    assert_eq!(
        pair.b.show_direct_link_address(&pair.link).unwrap_err(),
        DirectLinkError::NoAttempt
    );
}

/// The proposer's host takes the attempt back while the peer decides, probes or
/// punches: the peer stops too, and shows its own address to nobody.
#[test]
fn an_attempt_ended_by_the_proposer_ends_at_the_peer() {
    use super::DirectLinkRefusal as R;
    // Undecided.
    let mut pair = Pair::new();
    asked(&mut pair);
    let out = pair
        .a
        .end_direct_link_attempt(&pair.link, R::Policy)
        .unwrap();
    pair.pump_from_a(packets(&out));
    assert_eq!(
        pair.b.accept_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NoPendingRequest
    );
    // Probing.
    let mut pair = Pair::new();
    let session = asked(&mut pair);
    let out = pair.b.accept_direct_link(&pair.link).unwrap();
    pair.pump_from_b(packets(&out));
    pair.b.take_direct_link_jobs();
    let out = pair
        .a
        .end_direct_link_attempt(&pair.link, R::Policy)
        .unwrap();
    pair.pump_from_a(packets(&out));
    assert_eq!(b_failed(&pair), [Failure::Rejected(REJECT_POLICY)]);
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    assert_eq!(packets(&out).len(), 0);
    // Punching.
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let out = pair
        .a
        .end_direct_link_attempt(&pair.link, R::Policy)
        .unwrap();
    pair.pump_from_a(packets(&out));
    let released = [DirectLinkJob::Release { session }];
    assert_eq!(pair.a.take_direct_link_jobs(), released);
    assert_eq!(pair.b.take_direct_link_jobs(), released);
    assert_eq!(b_failed(&pair), [Failure::Rejected(REJECT_POLICY)]);
    assert_eq!(
        pair.a
            .end_direct_link_attempt(&pair.link, R::Policy)
            .unwrap_err(),
        DirectLinkError::NoAttempt
    );
}

#[test]
fn a_refusing_host_rejects_and_no_address_is_exchanged() {
    let mut pair = Pair::new();
    asked(&mut pair);
    let out = pair.b.reject_direct_link(&pair.link).expect("reject");
    pair.pump_from_b(packets(&out));
    assert_eq!(a_failed(&pair), [Failure::Rejected(REJECT_POLICY)]);
    assert!(
        pair.b.take_direct_link_jobs().is_empty(),
        "B never probed: it learned and sent no address"
    );
    assert_eq!(
        pair.b.accept_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NoPendingRequest
    );
}

#[test]
fn a_silent_host_rejects_before_the_proposer_times_out() {
    let mut pair = Pair::new();
    asked(&mut pair);
    pair.advance(crate::node::ASK_HOST_TIMEOUT_MS);
    assert_eq!(
        a_failed(&pair),
        [Failure::Rejected(wire::REJECT_NO_ANSWER)],
        "heard as a REJECT, not a timeout, and not as a no"
    );
    assert!(pair.b.take_direct_link_jobs().is_empty());
    assert_eq!(
        pair.b.accept_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NoPendingRequest,
        "too late"
    );
}

/// Every answer of a host that is not a yes reaches the proposer under its own
/// reason. Would catch a "not yet" heard as a no, which ends the proposer's
/// retries.
#[test]
fn each_refusal_of_a_host_reaches_the_peer_by_name() {
    use super::DirectLinkRefusal as R;
    for (refusal, reason, retried) in [
        (R::Policy, REJECT_POLICY, false),
        (R::NotYet, wire::REJECT_NOT_YET, true),
        (R::TooMany, wire::REJECT_TOO_MANY, true),
    ] {
        let mut pair = Pair::new();
        asked(&mut pair);
        let out = pair
            .b
            .reject_direct_link_as(&pair.link, refusal)
            .expect("reject");
        pair.pump_from_b(packets(&out));
        assert_eq!(a_failed(&pair), [Failure::Rejected(reason)]);
        assert!(pair.b.take_direct_link_jobs().is_empty(), "B never probed");
        assert_eq!(
            pair.a
                .direct_links
                .retries
                .get(&pair.link)
                .is_some_and(|r| r.due_ms.is_some()),
            retried,
            "{refusal:?}"
        );
    }
}

/// A "not yet" does not hold the link for the cooldown: A proposes again at
/// once, and so can B, whose own yes is the news. A no still holds it. Would
/// catch a contact accepted a second after the refusal that stays relayed for
/// a minute.
#[test]
fn a_not_yet_lifts_the_cooldown_at_both_ends_and_a_no_does_not() {
    use super::DirectLinkRefusal as R;
    for (refusal, lifted) in [(R::NotYet, true), (R::Policy, false), (R::TooMany, false)] {
        for from_b in [false, true] {
            let mut pair = Pair::new();
            asked(&mut pair);
            let out = pair.b.reject_direct_link_as(&pair.link, refusal).unwrap();
            pair.pump_from_b(packets(&out));
            pair.a.take_direct_link_jobs();
            if from_b {
                both_may_propose(&mut pair, DirectLinkPolicy::AcceptAll);
                let _ = pair.b.propose_direct_link(&pair.link).unwrap();
                let session = only_probe(&pair.b.take_direct_link_jobs());
                let sent = b_requests(&mut pair, &session);
                pair.pump_from_b(sent);
                let probes = pair.a.take_direct_link_jobs();
                assert_eq!(
                    probes
                        .iter()
                        .any(|j| matches!(j, DirectLinkJob::Probe { .. })),
                    lifted,
                    "{refusal:?}: A takes B's proposal"
                );
                let refused = [Failure::Rejected(wire::REJECT_COOLING_DOWN)];
                assert_eq!(b_failed(&pair), if lifted { &[][..] } else { &refused[..] });
            } else {
                let again = pair.a.propose_direct_link(&pair.link);
                assert_eq!(again.is_ok(), lifted, "{refusal:?}");
                if !lifted {
                    assert_eq!(again.unwrap_err(), DirectLinkError::CoolingDown);
                }
            }
        }
    }
}

/// Two hosts whose answers alternate cannot propose without end: in one
/// cooldown the first proposal and [`MAX_NOT_YET_LIFTS`] more go out, and the
/// next waits for its end.
#[test]
fn not_yet_lifts_the_cooldown_a_bounded_number_of_times() {
    use super::{DirectLinkRefusal, MAX_NOT_YET_LIFTS, PROPOSAL_COOLDOWN_MS};
    let mut pair = Pair::new();
    asked(&mut pair);
    pair.a.set_direct_link_retry(false);
    let mut proposals = 1;
    loop {
        let out = pair
            .b
            .reject_direct_link_as(&pair.link, DirectLinkRefusal::NotYet)
            .unwrap_or_else(|e| panic!("{e:?} at {proposals}: {:?}", a_failed(&pair)));
        pair.pump_from_b(packets(&out));
        pair.a.take_direct_link_jobs();
        match pair.a.propose_direct_link(&pair.link) {
            Ok(out) => {
                proposals += 1;
                pair.pump_from_a(packets(&out));
            }
            Err(e) => {
                assert_eq!(e, DirectLinkError::CoolingDown);
                break;
            }
        }
        assert!(proposals <= 10, "no bound");
        let session = only_probe(&pair.a.take_direct_link_jobs());
        let out = pair.a.direct_link_probed(&session, Some(a_public()));
        pair.pump_from_a(packets(&out));
        // The channel paces what it sends: the REQUEST may wait for its turn.
        pair.advance(1_000);
    }
    assert_eq!(proposals, 1 + usize::from(MAX_NOT_YET_LIFTS));
    pair.advance(PROPOSAL_COOLDOWN_MS);
    assert!(
        pair.a.propose_direct_link(&pair.link).is_ok(),
        "the cooldown ended"
    );
}

/// A proposal inside the cooldown of the last one is refused as that, not as
/// an upgrade that is running.
#[test]
fn a_proposal_inside_the_cooldown_is_refused_by_name() {
    let mut pair = Pair::new();
    both_may_propose(&mut pair, DirectLinkPolicy::AskHost);
    let now = crate::traits::Clock::now_ms(pair.b.transport.clock());
    pair.b.direct_links.note_proposal_for_test(pair.link, now);
    let _ = pair.a.propose_direct_link(&pair.link).unwrap();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let sent = a_requests(&mut pair, &session);
    pair.pump_from_a(sent);
    assert_eq!(
        a_failed(&pair),
        [Failure::Rejected(wire::REJECT_COOLING_DOWN)]
    );
}

#[test]
fn a_held_request_blocks_our_own_proposal() {
    let mut pair = Pair::new();
    asked(&mut pair);
    // B could propose itself (it has a facilitator), but not over a request
    // it is still holding.
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AskHost,
        Some(facilitator()),
        ProbeProtocol::Rnsp,
    ));
    assert_eq!(
        pair.b.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::AlreadyUpgrading
    );
}

// ─── +ciris leviculum#83: the host retires a direct link ───────────────

#[test]
fn retire_moves_a_direct_link_back_and_the_peer_follows() {
    let mut pair = Pair::new();
    assert_eq!(
        pair.a.retire_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NotDirect,
        "not direct: an error, nothing changes"
    );
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    pair.a_events.clear();
    pair.b_events.clear();
    // The proposal's own cooldown runs out while the link is direct, so the
    // cooldown asserted below is the retire's.
    pair.a
        .transport
        .clock()
        .advance(crate::node::PROPOSAL_COOLDOWN_MS);
    pair.b
        .transport
        .clock()
        .advance(crate::node::PROPOSAL_COOLDOWN_MS);

    let out = pair.a.retire_direct_link(&pair.link).expect("retire");
    pair.a_events.extend(out.events.clone());
    let lost = |events: &[NodeEvent]| {
        events
            .iter()
            .filter(|e| matches!(e, NodeEvent::DirectLinkLost { .. }))
            .count()
    };
    assert_eq!(lost(&pair.a_events), 1, "DirectLinkLost fires once");
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    // The nudge goes out over the relay; B, hearing it there, follows.
    let wire = sent(&out);
    assert!(
        wire.iter().all(|(iface, _)| *iface == Some(pair.a_mesh)),
        "the nudge rides the relay: {wire:?}"
    );
    pair.pump_from_a(wire.into_iter().map(|(_, d)| d).collect());
    assert_eq!(lost(&pair.b_events), 1, "B converged");
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);

    // The same link carries on over the relay.
    pair.a.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"after retire").unwrap();
    let wire = sent(&out);
    assert!(wire.iter().all(|(iface, _)| *iface == Some(pair.a_mesh)));
    let (_, ev) = deliver(
        &mut pair.b,
        pair.b_mesh,
        wire.into_iter().map(|(_, d)| d).collect(),
    );
    assert!(ev.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"after retire"
    )));
    assert_eq!(
        pair.a.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::CoolingDown,
        "the usual cooldown applies"
    );
    assert_eq!(
        pair.a.retire_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::NotDirect
    );
}

// ─── +ciris leviculum#89: the two-sided commit ─────────────────────────

/// The 2026-10-31 incident: A's punch succeeded, B's did not. Before, A moved
/// alone and its replies went into the socket B had released. Now A waits
/// for B's verdict, hears B's REJECT, and neither side moves.
#[test]
fn a_punch_that_succeeds_on_one_side_only_moves_neither() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let out = pair.a.direct_link_punched(&session, Some(a_direct));
    pair.a_events.extend(out.events.clone());
    assert_eq!(
        pair.a.direct_link_interface(&pair.link),
        None,
        "A's punch alone does not move the link"
    );
    let _ = deliver(&mut pair.b, pair.b_mesh, packets(&out));
    // B's punch fails; it says so over the relay.
    let out = pair.b.direct_link_punched(&session, None);
    pair.b_events.extend(out.events.clone());
    pair.pump_from_b(packets(&out));
    pair.advance(1_000);

    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);
    assert!(a_failed(&pair).contains(&Failure::Rejected(
        crate::direct_link::wire::REJECT_PUNCH_FAILED
    )));
    assert!(
        pair.a
            .take_direct_link_jobs()
            .contains(&DirectLinkJob::CloseInterface {
                interface_index: a_direct
            }),
        "A's punched interface is closed, never used"
    );
    // The link still works over the relay.
    pair.advance(2_000);
    let out = pair.b.send_on_link(&pair.link, b"still relayed").unwrap();
    let (_, ev) = deliver(&mut pair.a, pair.a_mesh, packets(&out));
    assert!(ev.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"still relayed"
    )));
}

/// A side whose punch succeeded but never hears the peer's verdict gives up
/// and stays relayed.
#[test]
fn a_silent_peer_after_the_punch_moves_nothing() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let _ = pair.a.direct_link_punched(&session, Some(a_direct));
    // Past the commit wait (which covers an escalated peer's window), the
    // relayed link kept alive meanwhile: B says nothing about its punch.
    pair.advance(
        crate::direct_link::session::COMMIT_TIMEOUT_MS
            + crate::direct_link::session::NOMINATION_GRACE_MS
            + 2_000,
    );
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert!(a_failed(&pair).contains(&Failure::Timeout));
    assert!(pair
        .a
        .take_direct_link_jobs()
        .contains(&DirectLinkJob::CloseInterface {
            interface_index: a_direct
        }));
}

/// The peer finishing first changes nothing: whichever order the verdicts
/// cross in, both sides move once both succeeded.
#[test]
fn both_sides_move_whichever_punch_finishes_first() {
    for b_first in [false, true] {
        let mut pair = Pair::new();
        let (session, _) = to_punch(&mut pair);
        let a_direct = add_direct_iface(&mut pair.a, "A_direct");
        let b_direct = add_direct_iface(&mut pair.b, "B_direct");
        if b_first {
            let out = pair.b.direct_link_punched(&session, Some(b_direct));
            let _ = deliver(&mut pair.a, pair.a_mesh, packets(&out));
            let out = pair.a.direct_link_punched(&session, Some(a_direct));
            pair.pump_from_a(packets(&out));
        } else {
            punch_both(&mut pair, &session, a_direct, b_direct);
        }
        pair.advance(2_000);
        assert_eq!(
            pair.a.direct_link_interface(&pair.link),
            Some(a_direct),
            "{b_first}"
        );
        assert_eq!(
            pair.b.direct_link_interface(&pair.link),
            Some(b_direct),
            "{b_first}"
        );
    }
}

// ─── +ciris leviculum#88: a host payload rides the REQUEST ─────────────

#[test]
fn a_host_payload_reaches_the_asking_host() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AskHost);
    let grant = std::vec![0xA5u8; 6_000];
    // A TCP-sized MTU, so a 6 KB grant fits the channel MDU.
    for node in [&mut pair.a, &mut pair.b] {
        node.links
            .get_mut(&pair.link)
            .unwrap()
            .set_negotiated_mtu_for_test(16_384);
    }
    let out = pair
        .a
        .propose_direct_link_with(&pair.link, Some(grant.clone()))
        .expect("proposal starts");
    pair.a_events.extend(out.events);
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkRequested { host_payload: Some(p), .. } if *p == grant
    )));
}

/// +ciris (leviculum#87): a proposal asks the facilitator it names, also where
/// none is configured, and so do its retries. The next proposal that names none
/// asks the configured one again.
#[test]
fn a_proposal_asks_the_facilitator_it_names() {
    let named: SocketAddr = "192.0.2.77:3478".parse().unwrap();
    let configured: SocketAddr = "192.0.2.78:4343".parse().unwrap();
    let asked = |pair: &mut Pair| -> Vec<(SocketAddr, ProbeProtocol)> {
        let jobs = pair.a.take_direct_link_jobs();
        jobs.iter()
            .filter_map(|job| match job {
                DirectLinkJob::Probe {
                    server, protocol, ..
                } => Some((*server, *protocol)),
                _ => None,
            })
            .collect()
    };
    for default in [None, Some(configured)] {
        let mut pair = Pair::new();
        let policy = DirectLinkPolicy::AcceptAll;
        let config = DirectLinkConfig::new(policy, default, ProbeProtocol::Rnsp);
        pair.a.set_direct_link_config(config);
        let via = Some((named, ProbeProtocol::Stun));
        let _ = pair
            .a
            .propose_direct_link_via(&pair.link, via, None)
            .expect("proposal starts");
        assert_eq!(asked(&mut pair), [(named, ProbeProtocol::Stun)]);
        assert_eq!(pair.a.direct_link_config().facilitator, default);

        // It stayed silent: the retry asks it again.
        let session = *pair.a.direct_links.sessions[&pair.link].id();
        let _ = pair.a.direct_link_probed(&session, None);
        let mut again = Vec::new();
        for _ in 0..300 {
            pair.advance(1_000);
            again = asked(&mut pair);
            if !again.is_empty() {
                break;
            }
        }
        assert_eq!(again, [(named, ProbeProtocol::Stun)], "the retry");

        // The host proposes anew and names none.
        let session = *pair.a.direct_links.sessions[&pair.link].id();
        let _ = pair.a.direct_link_probed(&session, None);
        let clock = pair.a.transport.clock();
        clock.advance(super::direct_link::PROPOSAL_COOLDOWN_MS);
        let again = pair.a.propose_direct_link(&pair.link);
        match default {
            None => assert_eq!(again.err(), Some(DirectLinkError::NoFacilitator)),
            Some(_) => assert!(again.is_ok()),
        }
        let expect: Vec<_> = default
            .map(|d| (d, ProbeProtocol::Rnsp))
            .into_iter()
            .collect();
        assert_eq!(asked(&mut pair), expect);
    }
}

#[test]
fn a_host_payload_that_cannot_fit_is_refused_up_front() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AskHost);
    // Base MTU: the link MDU is a few hundred bytes.
    assert_eq!(
        pair.a
            .propose_direct_link_with(&pair.link, Some(std::vec![0u8; 2_000]))
            .err(),
        Some(DirectLinkError::PayloadTooLarge)
    );
    assert_eq!(
        pair.a
            .propose_direct_link_with(
                &pair.link,
                Some(std::vec![0u8; crate::direct_link::wire::MAX_HOST_PAYLOAD + 1])
            )
            .err(),
        Some(DirectLinkError::PayloadTooLarge)
    );
}

/// +ciris: a proposal whose punch failed is made again after the first
/// backoff, by the node that proposed, with nothing from the host.
#[test]
fn a_failed_punch_is_proposed_again_after_the_backoff() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let out = pair.a.direct_link_punched(&session, None);
    pair.pump_from_a(packets(&out));
    pair.a.take_direct_link_jobs();
    pair.b.take_direct_link_jobs();

    let first = super::direct_link::RETRY_BACKOFF_MS[0];
    pair.advance(first - 1_000);
    assert!(
        !pair
            .a
            .take_direct_link_jobs()
            .iter()
            .any(|j| matches!(j, DirectLinkJob::Probe { .. })),
        "nothing before the backoff ends"
    );
    pair.advance(first / 4 + 1_000);
    let jobs = pair.a.take_direct_link_jobs();
    let again = only_probe(&jobs[..1]);
    assert_ne!(again, session, "a new session");
    assert!(
        pair.b.take_direct_link_jobs().is_empty(),
        "the responder never retries"
    );
}

/// +ciris: a refusal is final, and so is a node with retries turned off.
#[test]
fn a_refused_proposal_and_a_node_with_retry_off_ask_no_more() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::Reject);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed {
            failure: Failure::Rejected(_),
            ..
        }
    )));
    pair.a.take_direct_link_jobs();
    pair.advance(super::direct_link::RETRY_BACKOFF_MS[0] + 1_000);
    assert!(!pair
        .a
        .take_direct_link_jobs()
        .iter()
        .any(|j| matches!(j, DirectLinkJob::Probe { .. })));

    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    pair.a.set_direct_link_retry(false);
    let out = pair.a.direct_link_punched(&session, None);
    pair.pump_from_a(packets(&out));
    pair.a.take_direct_link_jobs();
    pair.advance(super::direct_link::RETRY_BACKOFF_MS[0] + 1_000);
    assert!(!pair
        .a
        .take_direct_link_jobs()
        .iter()
        .any(|j| matches!(j, DirectLinkJob::Probe { .. })));
}

/// +ciris: two leviculum nodes both run the commit, so their punched
/// interfaces may use the fast, acked liveness check.
#[test]
fn both_punches_ask_for_fast_liveness_between_committing_peers() {
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let out = pair.a.direct_link_probed(&session, Some(a_public()));
    pair.pump_from_a(packets(&out));
    pair.b.take_direct_link_jobs();
    let out = pair.b.direct_link_probed(&session, Some(b_public()));
    let b_jobs = pair.b.take_direct_link_jobs();
    pair.pump_from_b(packets(&out));
    let a_jobs = pair.a.take_direct_link_jobs();
    for jobs in [&a_jobs, &b_jobs] {
        assert!(
            matches!(
                jobs.as_slice(),
                [DirectLinkJob::Punch {
                    fast_liveness: true,
                    start_delay_ms,
                    ..
                }] if *start_delay_ms <= super::direct_link::RESPONDER_START_DELAY_MAX_MS
            ),
            "{jobs:?}"
        );
    }
}

// ─── +ciris leviculum#96: two proposals crossing on one link ───────────

/// Both ends may propose and accept; each has started a proposal and is
/// probing. A initiated the link, so A's proposal is the one that stands.
fn both_propose(pair: &mut Pair) -> ([u8; 16], [u8; 16]) {
    both_may_propose(pair, DirectLinkPolicy::AcceptAll);
    let a_out = pair.a.propose_direct_link(&pair.link).expect("A proposes");
    pair.a_events.extend(a_out.events.clone());
    let b_out = pair.b.propose_direct_link(&pair.link).expect("B proposes");
    pair.b_events.extend(b_out.events.clone());
    (
        only_probe(&pair.a.take_direct_link_jobs()),
        only_probe(&pair.b.take_direct_link_jobs()),
    )
}

fn both_may_propose(pair: &mut Pair, b_policy: DirectLinkPolicy) {
    pair.a.set_direct_link_config(DirectLinkConfig::new(
        DirectLinkPolicy::AcceptAll,
        Some(facilitator()),
        ProbeProtocol::Rnsp,
    ));
    pair.b.set_direct_link_config(DirectLinkConfig::new(
        b_policy,
        Some(facilitator()),
        ProbeProtocol::Rnsp,
    ));
}

fn a_requests(pair: &mut Pair, session: &[u8; 16]) -> Vec<Vec<u8>> {
    let request = packets(&pair.a.direct_link_probed(session, Some(a_public())));
    assert!(!request.is_empty(), "A's REQUEST leaves");
    request
}

fn b_requests(pair: &mut Pair, session: &[u8; 16]) -> Vec<Vec<u8>> {
    let request = packets(&pair.b.direct_link_probed(session, Some(b_public())));
    assert!(!request.is_empty(), "B's REQUEST leaves");
    request
}

fn b_failed(pair: &Pair) -> Vec<Failure> {
    pair.b_events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::DirectLinkFailed { failure, .. } => Some(*failure),
            _ => None,
        })
        .collect()
}

/// One session is left, A's, and with B's probe of it the upgrade goes the
/// whole way: the link moves on both ends and neither proposes again.
fn only_as_session_proceeds(pair: &mut Pair, session: &[u8; 16]) {
    assert_eq!(a_failed(pair), [], "A's proposal stands");
    assert_eq!(b_failed(pair), [Failure::Glare], "B's gives way, once");
    assert!(
        pair.b
            .take_direct_link_jobs()
            .contains(&DirectLinkJob::Probe {
                session: *session,
                server: facilitator(),
                protocol: ProbeProtocol::Rnsp,
            }),
        "B takes up A's session"
    );
    pair.advance(1_000);
    let out = pair.b.direct_link_probed(session, Some(b_public()));
    assert_eq!(only_punch(&pair.b.take_direct_link_jobs()).0, *session);
    pair.pump_from_b(packets(&out));
    pair.advance(1_000);
    assert_eq!(only_punch(&pair.a.take_direct_link_jobs()).0, *session);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(pair, session, a_direct, b_direct);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    assert!(pair
        .a_events
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkEstablished { proposed: true, .. })));
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkEstablished {
            proposed: false,
            ..
        }
    )));

    // B's retry of the proposal that gave way finds the link direct.
    pair.a.take_direct_link_jobs();
    pair.b.take_direct_link_jobs();
    pair.advance(super::direct_link::RETRY_BACKOFF_MS[0] * 5 / 4 + 1_000);
    assert!(!pair
        .b
        .take_direct_link_jobs()
        .iter()
        .any(|j| matches!(j, DirectLinkJob::Probe { .. })));
    assert_eq!(a_failed(pair), []);
}

#[test]
fn crossing_proposals_end_in_one_session_when_as_request_lands_first() {
    let mut pair = Pair::new();
    let (a_session, b_session) = both_propose(&mut pair);
    let from_a = a_requests(&mut pair, &a_session);
    let from_b = b_requests(&mut pair, &b_session);
    pair.pump_from_a(from_a);
    pair.pump_from_b(from_b);
    only_as_session_proceeds(&mut pair, &a_session);
}

#[test]
fn crossing_proposals_end_in_one_session_when_bs_request_lands_first() {
    let mut pair = Pair::new();
    let (a_session, b_session) = both_propose(&mut pair);
    let from_a = a_requests(&mut pair, &a_session);
    let from_b = b_requests(&mut pair, &b_session);
    pair.pump_from_b(from_b);
    pair.pump_from_a(from_a);
    only_as_session_proceeds(&mut pair, &a_session);
}

/// B's REQUEST beats A's probe: A refuses it before A's own REQUEST exists,
/// and that REQUEST then arrives inside the cooldown of B's lost proposal.
#[test]
fn a_crossing_refused_before_the_winner_has_asked_leaves_the_loser_able_to_accept() {
    let mut pair = Pair::new();
    let (a_session, b_session) = both_propose(&mut pair);
    let from_b = b_requests(&mut pair, &b_session);
    pair.pump_from_b(from_b);
    pair.advance(1_000);
    assert_eq!(b_failed(&pair), [Failure::Glare]);
    let from_a = a_requests(&mut pair, &a_session);
    pair.pump_from_a(from_a);
    only_as_session_proceeds(&mut pair, &a_session);
}

/// A's REQUEST beats B's probe: B gives way with nothing sent.
#[test]
fn a_proposal_still_probing_gives_way_without_a_word() {
    let mut pair = Pair::new();
    let (a_session, b_session) = both_propose(&mut pair);
    let from_a = a_requests(&mut pair, &a_session);
    pair.pump_from_a(from_a);
    let jobs = pair.b.take_direct_link_jobs();
    assert!(jobs.contains(&DirectLinkJob::Release { session: b_session }));
    let _ = pair.b.direct_link_probed(&b_session, Some(b_public()));
    assert_eq!(
        pair.b.direct_links.sessions.get(&pair.link).unwrap().id(),
        &a_session,
        "the late probe of the proposal that gave way changes nothing"
    );
    let probe = jobs
        .iter()
        .find(|j| matches!(j, DirectLinkJob::Probe { .. }))
        .cloned()
        .expect("B probes for A's session");
    pair.b.direct_links.jobs.push_back(probe);
    only_as_session_proceeds(&mut pair, &a_session);
}

/// A node gives way only to a proposal it would take: without that it keeps
/// its own, and the refusal is the policy's, not the tie-break's.
#[test]
fn a_node_that_would_refuse_the_peer_does_not_give_way() {
    let mut pair = Pair::new();
    both_may_propose(&mut pair, DirectLinkPolicy::Reject);
    let _ = pair.a.propose_direct_link(&pair.link).unwrap();
    let _ = pair.b.propose_direct_link(&pair.link).unwrap();
    let a_session = only_probe(&pair.a.take_direct_link_jobs());
    let b_session = only_probe(&pair.b.take_direct_link_jobs());
    let from_a = a_requests(&mut pair, &a_session);
    pair.pump_from_a(from_a);
    assert_eq!(
        pair.b.direct_links.sessions.get(&pair.link).unwrap().id(),
        &b_session
    );
    assert_eq!(a_failed(&pair), [Failure::Rejected(REJECT_POLICY)]);
    assert_eq!(b_failed(&pair), []);
}

/// Under `AskHost` the host sees the crossing proposal: leviculum no longer
/// refuses it first.
#[test]
fn an_asking_host_hears_the_proposal_its_own_gave_way_to() {
    let mut pair = Pair::new();
    both_may_propose(&mut pair, DirectLinkPolicy::AskHost);
    let _ = pair.a.propose_direct_link(&pair.link).unwrap();
    let _ = pair.b.propose_direct_link(&pair.link).unwrap();
    let a_session = only_probe(&pair.a.take_direct_link_jobs());
    only_probe(&pair.b.take_direct_link_jobs());
    let from_a = a_requests(&mut pair, &a_session);
    pair.pump_from_a(from_a);
    assert_eq!(requested(&pair.b_events, pair.link), 1);
    assert_eq!(b_failed(&pair), [Failure::Glare]);
    assert!(pair.b.direct_links.sessions.is_empty());
    let _ = pair.b.accept_direct_link(&pair.link).unwrap();
    let jobs = pair.b.take_direct_link_jobs();
    assert!(jobs.contains(&DirectLinkJob::Probe {
        session: a_session,
        server: facilitator(),
        protocol: ProbeProtocol::Rnsp,
    }));
}

/// Past the point of no return a proposal does not yield, on either end of
/// the link: a REQUEST there is BUSY, as it always was.
#[test]
fn a_session_already_punching_stays_busy() {
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let late = crate::direct_link::Signal::Request {
        session: [9; 16],
        facilitator: facilitator(),
        initiator_public: b_public(),
        protocol: ProbeProtocol::Rnsp,
        initiator_local: Vec::new(),
        commit: true,
        initiator_predicted: alloc::vec::Vec::new(),
        host_payload: None,
        initiator_birthday: false,
        initiator_nominates: false,
        nomination_secret: None,
        initiator_reachable: None,
        initiator_reverses: false,
    };
    pair.b.transport.clock().advance(1_000);
    pair.a.transport.clock().advance(1_000);
    let now = crate::traits::Clock::now_ms(pair.b.transport.clock());
    assert!(pair.b.send_direct_link_signal(&pair.link, &late, now));
    let out = pair.b.handle_timeout();
    pair.pump_from_b(packets(&out));
    assert_eq!(
        pair.a.direct_links.sessions.get(&pair.link).unwrap().id(),
        &session
    );
}

/// A peer without the tie-break still refuses with BUSY. Facing a link
/// initiator running it, both proposals end as they did before: refused, and
/// no session left behind.
#[test]
fn an_old_style_peers_busy_ends_a_link_initiators_proposal_cleanly() {
    let mut pair = Pair::new();
    both_may_propose(&mut pair, DirectLinkPolicy::AcceptAll);
    let out = pair.a.propose_direct_link(&pair.link).unwrap();
    pair.a_events.extend(out.events);
    let a_session = only_probe(&pair.a.take_direct_link_jobs());
    let _ = a_requests(&mut pair, &a_session); // lost: the old peer refuses it.
    pair.a.take_direct_link_jobs();

    let old_peers = crate::direct_link::Signal::Reject {
        session: a_session,
        reason: wire::REJECT_BUSY,
    };
    let now = crate::traits::Clock::now_ms(pair.b.transport.clock());
    assert!(pair.b.send_direct_link_signal(&pair.link, &old_peers, now));
    pair.advance(1_000);
    assert_eq!(a_failed(&pair), [Failure::Rejected(wire::REJECT_BUSY)]);
    assert!(pair.a.direct_links.sessions.is_empty());
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert!(pair
        .a
        .take_direct_link_jobs()
        .contains(&DirectLinkJob::Release { session: a_session }));
    // BUSY says "not now", so A's retry is still alive.
    pair.advance(super::direct_link::RETRY_BACKOFF_MS[0] * 5 / 4 + 1_000);
    assert!(pair
        .a
        .take_direct_link_jobs()
        .iter()
        .any(|j| matches!(j, DirectLinkJob::Probe { .. })));
}

/// A link initiator that does not know the tie-break refuses this node's
/// REQUEST with BUSY and carries on with its own: this node has already given
/// way, so the BUSY finds no session and A's proposal goes through.
#[test]
fn an_old_style_link_initiators_busy_finds_the_responder_already_yielded() {
    let mut pair = Pair::new();
    let (_, b_session) = both_propose(&mut pair);
    let from_b = b_requests(&mut pair, &b_session);
    drop(from_b); // A refuses it below, as an old node would.
    let request = crate::direct_link::Signal::Request {
        session: [7; 16],
        facilitator: facilitator(),
        initiator_public: a_public(),
        protocol: ProbeProtocol::Rnsp,
        initiator_local: Vec::new(),
        commit: true,
        initiator_predicted: alloc::vec::Vec::new(),
        host_payload: None,
        initiator_birthday: false,
        initiator_nominates: false,
        nomination_secret: None,
        initiator_reachable: None,
        initiator_reverses: false,
    };
    let busy = crate::direct_link::Signal::Reject {
        session: b_session,
        reason: wire::REJECT_BUSY,
    };
    pair.a.direct_links.sessions.clear(); // An old node's session is its own.
    let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
    assert!(pair.a.send_direct_link_signal(&pair.link, &request, now));
    assert!(pair.a.send_direct_link_signal(&pair.link, &busy, now));
    pair.advance(2_000);
    assert_eq!(b_failed(&pair), [Failure::Glare]);
    let session = pair.b.direct_links.sessions.get(&pair.link).unwrap();
    assert_eq!(session.id(), &[7; 16]);
    assert_eq!(session.role(), crate::direct_link::Role::Responder);
}

/// Two nodes that failed in the same instant do not try again in the same
/// instant, and no retry comes sooner than the cooldown allows.
#[test]
fn retries_after_a_shared_failure_are_not_in_lockstep() {
    let first = super::direct_link::RETRY_BACKOFF_MS[0];
    let mut waits = Vec::new();
    for _ in 0..8 {
        let mut pair = Pair::new();
        let (session, _) = to_punch(&mut pair);
        let _ = pair.a.direct_link_punched(&session, None);
        let now = crate::traits::Clock::now_ms(pair.a.transport.clock());
        let due = pair.a.direct_links.retries[&pair.link].due_ms.unwrap();
        waits.push(due - now);
    }
    assert!(
        waits.iter().all(|w| (first..=first * 5 / 4).contains(w)),
        "{waits:?}"
    );
    assert!(waits.iter().any(|w| *w != waits[0]), "{waits:?}");
}

// ─── +ciris leviculum#98: a Resource across the move ───────────────────

/// A pair's two paths, carried for real: what leaves on a direct interface
/// arrives on the other end's direct interface, and only what fits a UDP
/// datagram may leave there.
struct Paths {
    a_direct: usize,
    b_direct: usize,
}

impl Paths {
    fn add(pair: &mut Pair) -> Self {
        Paths {
            a_direct: add_direct_iface(&mut pair.a, "A_direct"),
            b_direct: add_direct_iface(&mut pair.b, "B_direct"),
        }
    }

    fn carry(
        &self,
        pair: &mut Pair,
        mut from_a: Vec<(Option<usize>, Vec<u8>)>,
        mut from_b: Vec<(Option<usize>, Vec<u8>)>,
    ) {
        for _ in 0..512 {
            if from_a.is_empty() && from_b.is_empty() {
                return;
            }
            let mut next_a = Vec::new();
            for (iface, data) in core::mem::take(&mut from_a) {
                let direct = iface == Some(self.a_direct);
                assert!(!direct || data.len() <= crate::direct_link::DIRECT_LINK_MTU as usize);
                let to = if direct { self.b_direct } else { pair.b_mesh };
                let tick = pair.b.handle_packet(InterfaceId(to), &data);
                from_b.extend(sent(&tick));
                pair.b_events.extend(tick.events);
            }
            for (iface, data) in core::mem::take(&mut from_b) {
                let direct = iface == Some(self.b_direct);
                assert!(!direct || data.len() <= crate::direct_link::DIRECT_LINK_MTU as usize);
                let to = if direct { self.a_direct } else { pair.a_mesh };
                let tick = pair.a.handle_packet(InterfaceId(to), &data);
                next_a.extend(sent(&tick));
                pair.a_events.extend(tick.events);
            }
            from_a = next_a;
        }
    }

    fn run(&self, pair: &mut Pair, ms: u64) {
        let mut left = ms;
        while left > 0 {
            let step = left.min(200);
            left -= step;
            pair.a.transport.clock().advance(step);
            pair.b.transport.clock().advance(step);
            let a_out = pair.a.handle_timeout();
            pair.a_events.extend(a_out.events.clone());
            let b_out = pair.b.handle_timeout();
            pair.b_events.extend(b_out.events.clone());
            self.carry(pair, sent(&a_out), sent(&b_out));
        }
    }
}

fn large_mtu(pair: &mut Pair, mtu: u32) {
    for node in [&mut pair.a, &mut pair.b] {
        let link = node.links.get_mut(&pair.link).unwrap();
        link.set_negotiated_mtu_for_test(mtu);
    }
}

/// Both punches succeed and both COMPLETEs cross; A holds a transfer, so B
/// moves and A does not.
fn b_moves_and_a_holds(pair: &mut Pair, paths: &Paths, session: &[u8; 16]) {
    let out = pair.b.direct_link_punched(session, Some(paths.b_direct));
    pair.b_events.extend(out.events.clone());
    paths.carry(pair, Vec::new(), sent(&out));
    paths.run(pair, 400);
    let out = pair.a.direct_link_punched(session, Some(paths.a_direct));
    pair.a_events.extend(out.events.clone());
    paths.carry(pair, sent(&out), Vec::new());
    paths.run(pair, 400);
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        Some(paths.b_direct)
    );
    assert_eq!(pair.a.direct_link_interface(&pair.link), None, "A holds");
}

fn completed(events: &[NodeEvent], sender: bool) -> usize {
    events
        .iter()
        .filter(
            |e| matches!(e, NodeEvent::ResourceCompleted { is_sender, .. } if *is_sender == sender),
        )
        .count()
}

fn lost(events: &[NodeEvent]) -> usize {
    events
        .iter()
        .filter(|e| matches!(e, NodeEvent::DirectLinkLost { .. }))
        .count()
}

/// The two ends cross the move at different moments, so a Resource each way
/// is cut for an MTU its receiver no longer, or does not yet, have. At these
/// sizes the first MTU tells the part size from the advertisement alone; the
/// second cannot, and the parts settle it.
#[test]
fn a_punched_link_with_a_transfer_under_way_moves_once_it_is_done() {
    for (mtu, a_sends, b_sends) in [(16_384, 60_000, 5_000), (1_500, 3_500, 3_500)] {
        let mut pair = Pair::new();
        large_mtu(&mut pair, mtu);
        let (session, _) = to_punch(&mut pair);
        for node in [&mut pair.a, &mut pair.b] {
            node.set_resource_strategy(&pair.link, crate::resource::ResourceStrategy::AcceptAll)
                .unwrap();
        }
        let paths = Paths::add(&mut pair);
        // A's advertisement is on its way while the move happens.
        let (_, tick) = pair
            .a
            .send_resource(&pair.link, &std::vec![7u8; a_sends], None, false)
            .expect("send_resource");
        let held_adv = sent(&tick);
        b_moves_and_a_holds(&mut pair, &paths, &session);
        assert!(
            !pair
                .a_events
                .iter()
                .any(|e| matches!(e, NodeEvent::DirectLinkEstablished { .. })),
            "not while the transfer runs"
        );
        assert_eq!(
            pair.b.links.get(&pair.link).unwrap().negotiated_mtu(),
            crate::direct_link::DIRECT_LINK_MTU
        );
        assert_eq!(pair.a.links.get(&pair.link).unwrap().negotiated_mtu(), mtu);

        // A's parts are cut for the MTU B has left, B's for the one A has
        // not reached.
        let (_, tick) = pair
            .b
            .send_resource(&pair.link, &std::vec![8u8; b_sends], None, false)
            .expect("B sends");
        paths.carry(&mut pair, held_adv, sent(&tick));
        paths.run(&mut pair, 4_000);

        assert_eq!(completed(&pair.b_events, false), 1, "B took A's resource");
        assert_eq!(completed(&pair.a_events, false), 1, "A took B's resource");
        assert_eq!(completed(&pair.a_events, true), 1);
        assert_eq!(completed(&pair.b_events, true), 1);
        assert_eq!(
            pair.a.direct_link_interface(&pair.link),
            Some(paths.a_direct),
            "the transfer done, A moves too"
        );
        assert_eq!(
            pair.b.direct_link_interface(&pair.link),
            Some(paths.b_direct)
        );
        let a = pair.a.links.get(&pair.link).unwrap();
        let b = pair.b.links.get(&pair.link).unwrap();
        assert_eq!(a.mdu(), b.mdu(), "both ends agree on the MDU");
    }
}

/// The moved end took a transfer longer than the fallback grace, while the
/// held end's traffic kept arriving over the relay. The held end said it is
/// holding, so that is no fallback: if it were, the moved end would leave and
/// the held end then move alone.
#[test]
fn a_held_peers_relayed_traffic_past_the_grace_keeps_the_moved_end_direct() {
    let mut pair = Pair::new();
    large_mtu(&mut pair, 16_384);
    let (session, _) = to_punch(&mut pair);
    pair.b
        .set_resource_strategy(&pair.link, crate::resource::ResourceStrategy::AcceptApp)
        .unwrap();
    let paths = Paths::add(&mut pair);
    let (_, tick) = pair
        .a
        .send_resource(&pair.link, &[7u8; 40_000], None, false)
        .unwrap();
    let held_adv = sent(&tick);
    b_moves_and_a_holds(&mut pair, &paths, &session);
    paths.carry(&mut pair, held_adv, Vec::new());

    paths.run(&mut pair, crate::node::FALLBACK_GRACE_MS + 1_000);
    pair.a.transport.clock().advance(1_000);
    pair.b.transport.clock().advance(1_000);
    let out = pair.a.send_on_link(&pair.link, b"still relayed").unwrap();
    assert!(sent(&out).iter().all(|(i, _)| *i != Some(paths.a_direct)));
    paths.carry(&mut pair, sent(&out), Vec::new());
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::MessageReceived { data, .. } if data == b"still relayed"
    )));
    assert_eq!(lost(&pair.b_events), 0, "B stays direct");

    let out = pair.b.accept_resource(&pair.link).expect("B accepts late");
    paths.carry(&mut pair, Vec::new(), sent(&out));
    paths.run(&mut pair, 4_000);
    assert_eq!(completed(&pair.b_events, false), 1);
    assert_eq!(
        pair.a.direct_link_interface(&pair.link),
        Some(paths.a_direct)
    );
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        Some(paths.b_direct)
    );
}

/// A with an advertisement its application never answers, so nothing ends
/// the hold but the deadline; B with nothing holding it.
fn held_for_good(pair: &mut Pair) -> (Paths, [u8; 16]) {
    large_mtu(pair, 16_384);
    let (session, _) = to_punch(pair);
    pair.a
        .set_resource_strategy(&pair.link, crate::resource::ResourceStrategy::AcceptApp)
        .unwrap();
    pair.a.transport.clock().advance(1_000);
    pair.b.transport.clock().advance(1_000);
    let (_, tick) = pair
        .b
        .send_resource(&pair.link, &[5u8; 2_000], None, false)
        .unwrap();
    let _ = deliver(&mut pair.a, pair.a_mesh, packets(&tick));
    pair.b
        .links
        .get_mut(&pair.link)
        .unwrap()
        .clear_outgoing_resource();
    assert!(pair.a.links.get(&pair.link).unwrap().has_pending_resource());
    let paths = Paths::add(pair);
    b_moves_and_a_holds(pair, &paths, &session);
    (paths, session)
}

fn closes(jobs: &[DirectLinkJob], index: usize) -> bool {
    jobs.contains(&DirectLinkJob::CloseInterface {
        interface_index: index,
    })
}

#[test]
fn a_held_move_gives_up_at_its_deadline_and_brings_the_moved_end_back() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    pair.a.take_direct_link_jobs();
    assert!(
        pair.a.direct_link_next_deadline().is_some(),
        "the deadline wakes the node"
    );
    paths.run(&mut pair, crate::node::DEFERRED_MOVE_TIMEOUT_MS - 2_000);
    assert_eq!(a_failed(&pair), [], "not before the deadline");
    paths.run(&mut pair, 4_000);
    assert_eq!(a_failed(&pair), [Failure::HeldTooLong]);
    assert!(closes(&pair.a.take_direct_link_jobs(), paths.a_direct));
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert_eq!(pair.b.direct_link_interface(&pair.link), None, "B is back");
    assert_eq!(lost(&pair.b_events), 1);
    let a = pair.a.links.get(&pair.link).unwrap();
    let b = pair.b.links.get(&pair.link).unwrap();
    assert_eq!(a.mdu(), b.mdu(), "both ends agree on the MDU");
    assert!(pair.a.direct_links.retries.contains_key(&pair.link));
    assert!(pair.a.direct_links.retries[&pair.link].due_ms.is_some());
}

#[test]
fn a_held_links_lost_interface_is_named_and_brings_the_moved_end_back() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    let out = pair.a.handle_interface_down(InterfaceId(paths.a_direct));
    pair.a_events.extend(out.events.clone());
    paths.carry(&mut pair, sent(&out), Vec::new());
    paths.run(&mut pair, 2_000);
    assert_eq!(a_failed(&pair), [Failure::InterfaceLost]);
    assert_eq!(pair.b.direct_link_interface(&pair.link), None, "B is back");
    let a = pair.a.links.get(&pair.link).unwrap();
    let b = pair.b.links.get(&pair.link).unwrap();
    assert_eq!(a.mdu(), b.mdu(), "both ends agree on the MDU");
}

/// What an end says about it leaves with the call that takes the interface
/// down, and the host is told of the link by the id it knows: a link that was
/// dialled again keeps its first one there.
#[test]
fn the_end_of_a_direct_path_is_said_at_once_and_of_the_link_the_host_knows() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    let known = LinkId::new([0x5A; 16]);
    pair.a.link_origin_ids.insert(pair.link, known);
    let out = pair.a.handle_interface_down(InterfaceId(paths.a_direct));
    let told = out.events.iter().filter_map(|event| match event {
        NodeEvent::DirectLinkFailed { link_id, .. } => Some(*link_id),
        _ => None,
    });
    assert_eq!(told.collect::<Vec<_>>(), [known]);
    let to_the_peer = sent(&out);
    assert!(!to_the_peer.is_empty());
    assert!(to_the_peer
        .iter()
        .all(|(iface, _)| *iface == Some(pair.a_mesh)));
}

/// The moved end loses its path while the other holds: the held end must not
/// then move alone onto a path nobody is on.
#[test]
fn a_held_link_whose_peer_fell_back_never_moves() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    pair.a.take_direct_link_jobs();
    let out = pair.b.handle_interface_down(InterfaceId(paths.b_direct));
    pair.b_events.extend(out.events.clone());
    paths.carry(&mut pair, Vec::new(), sent(&out));
    paths.run(&mut pair, 2_000);
    assert_eq!(a_failed(&pair), [Failure::PeerFellBack]);
    assert!(closes(&pair.a.take_direct_link_jobs(), paths.a_direct));

    let _ = pair.a.reject_resource(&pair.link).expect("the hold ends");
    paths.run(&mut pair, 2_000);
    assert_eq!(pair.a.direct_link_interface(&pair.link), None);
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);
}

/// +ciris (leviculum#136): a transfer holds A's move back, the next link is up
/// on the path already, and A closes the link that was punched. The next one has
/// the path then, at both ends. A took the path away from under it: the punched
/// link was not on the path yet, and nobody looked who was.
#[test]
fn a_held_link_that_is_closed_leaves_its_path_to_the_next() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    let on_the_path = NextHop::Interface(InterfaceId(paths.a_direct));
    let (next, out) = pair
        .a
        .connect_toward(pair.dest, &pair.signing_key, on_the_path, None)
        .unwrap();
    paths.carry(&mut pair, sent(&out), Vec::new());
    let out = pair.a.close_link(&pair.link);
    paths.carry(&mut pair, sent(&out), Vec::new());
    paths.run(&mut pair, HELD_PATH_MS + 1_000);
    for (node, index) in [(&mut pair.a, paths.a_direct), (&mut pair.b, paths.b_direct)] {
        assert_eq!(node.direct_link_interface(&next), Some(index));
        assert!(!closes(&node.take_direct_link_jobs(), index));
    }
}

/// A link waiting on a transfer is no link to start another upgrade on.
#[test]
fn a_held_move_keeps_the_link_busy() {
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    paths.run(&mut pair, crate::node::PROPOSAL_COOLDOWN_MS);
    assert_eq!(
        pair.a.propose_direct_link(&pair.link).unwrap_err(),
        DirectLinkError::AlreadyUpgrading
    );
}

/// leviculum#104: after an upgrade, a link to a destination the peer never
/// announced (a derived one-hop address) goes out as one broadcast at the
/// base MTU on the shared media plus one copy at 1400 on the direct
/// interface, which the broadcast leaves out. The peer answers the direct
/// copy and both ends run at 1400, a plain UDP interface on the dialler
/// notwithstanding.
#[test]
fn a_derived_link_after_an_upgrade_runs_at_the_direct_mtu() {
    use crate::direct_link::DIRECT_LINK_MTU;
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_udp = add_iface(&mut pair.a, "A_udp");
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    // What the std driver registers for a DirectPeer interface.
    pair.a.set_interface_hw_mtu(a_direct, DIRECT_LINK_MTU);
    pair.b.set_interface_hw_mtu(b_direct, DIRECT_LINK_MTU);
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));

    // B's derived destination, never announced.
    let identity = Identity::generate(&mut OsRng);
    let key = identity.ed25519_verifying().to_bytes();
    let mut derived = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "mvrapp",
        &["derived"],
    )
    .unwrap();
    derived.set_accepts_links(true);
    let derived_hash = *derived.hash();
    pair.b.register_destination(derived);

    let (link, routed, out) = pair.a.connect(derived_hash, &key).unwrap();
    assert!(!routed);
    let mut broadcasts = Vec::new();
    let mut on_direct = Vec::new();
    for action in &out.actions {
        match action {
            Action::Broadcast {
                data,
                exclude_ifaces,
                ..
            } => broadcasts.push((data.clone(), exclude_ifaces.clone())),
            Action::SendPacket { iface, data, .. } => {
                assert_eq!(iface.0, a_direct, "only the direct interface gets a copy");
                on_direct.push(data.clone());
            }
        }
    }
    let mtu = |p: &[u8]| {
        let tail: [u8; 3] = p[p.len() - 3..].try_into().unwrap();
        crate::link::decode_signaling_bytes(&tail).0
    };
    assert_eq!(broadcasts.len(), 1, "one broadcast, as before");
    assert_eq!(mtu(&broadcasts[0].0), crate::constants::MTU as u32);
    assert_eq!(broadcasts[0].1, std::vec![InterfaceId(a_direct)]);
    assert_eq!(on_direct.len(), 1);
    assert_eq!(mtu(&on_direct[0]), DIRECT_LINK_MTU);
    let _ = a_udp;

    let (proof, _) = deliver(&mut pair.b, b_direct, on_direct);
    let (rtt, _) = deliver(&mut pair.a, a_direct, proof);
    let _ = deliver(&mut pair.b, b_direct, rtt);
    assert_eq!(
        pair.a.link(&link).unwrap().negotiated_mtu(),
        DIRECT_LINK_MTU
    );
    assert_eq!(
        pair.b.link(&link).unwrap().negotiated_mtu(),
        DIRECT_LINK_MTU
    );
}

/// leviculum#102 review: a datagram captured on the relay before an upgrade
/// and replayed there afterwards (once the packet-hash dedup has forgotten
/// it, which this harness's `NoStorage` models from the start) is refused by
/// the replay window. Without the window it would decrypt, count as the peer
/// speaking over the relay, and pull the link off its direct path.
#[test]
fn a_replayed_relay_datagram_does_not_pull_the_link_back() {
    let mut pair = Pair::new();
    // A datagram over the relay, captured on the way.
    let (_, out) = pair.a.send_unordered(&pair.link, b"before").unwrap();
    let captured = packets(&out);
    let _ = deliver(&mut pair.b, pair.b_mesh, captured.clone());

    let (session, _) = to_punch(&mut pair);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    pair.advance(crate::node::FALLBACK_GRACE_MS + 1_000);
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));

    // The peer keeps talking on the direct path.
    let (_, out) = pair.a.send_unordered(&pair.link, b"after").unwrap();
    let _ = deliver(&mut pair.b, b_direct, packets(&out));

    let (_, events) = deliver(&mut pair.b, pair.b_mesh, captured);
    assert!(
        !events
            .iter()
            .any(|e| matches!(e, NodeEvent::LinkDatagramReceived { .. })),
        "the replay is not delivered"
    );
    assert_eq!(
        pair.b.direct_link_interface(&pair.link),
        Some(b_direct),
        "the link stays on its direct path"
    );
    assert_eq!(pair.b.link_datagram_stats(&pair.link).unwrap().replayed, 1);
}

/// A punched interface, registered with the MTU the driver's probe found on
/// a path that carries `DIRECT_LINK_MTU` (+ciris, leviculum#104/#107).
pub(super) fn add_direct_iface(node: &mut Node, name: &'static str) -> usize {
    add_direct_iface_at(node, name, Some(crate::direct_link::DIRECT_LINK_MTU))
}

/// [`add_direct_iface`] on a path the probe found carrying `mtu`; `None`
/// when no probe step was acked, so the interface signals no MTU.
pub(super) fn add_direct_iface_at<S: crate::traits::Storage>(
    node: &mut Node<S>,
    name: &'static str,
    mtu: Option<u32>,
) -> usize {
    let idx = add_iface(node, name);
    if let Some(mtu) = mtu {
        node.set_interface_hw_mtu(idx, mtu);
    }
    idx
}

/// +ciris (leviculum#107): a link whose relayed leg negotiated far more
/// than UDP carries, upgraded over direct interfaces whose probes found
/// `a_mtu` and `b_mtu`. Returns both ends' MTU after the move.
fn upgraded_at(pair: &mut Pair, a_mtu: Option<u32>, b_mtu: Option<u32>) -> (u32, u32) {
    for node in [&mut pair.a, &mut pair.b] {
        let link = node.links.get_mut(&pair.link).unwrap();
        link.set_negotiated_mtu_for_test(16_384);
    }
    let (session, _) = to_punch(pair);
    let a_direct = add_direct_iface_at(&mut pair.a, "A_direct", a_mtu);
    let b_direct = add_direct_iface_at(&mut pair.b, "B_direct", b_mtu);
    punch_both(pair, &session, a_direct, b_direct);
    assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), Some(b_direct));
    let a = pair.a.links.get(&pair.link).unwrap();
    let b = pair.b.links.get(&pair.link).unwrap();
    assert_eq!(a.mdu(), b.mdu(), "both ends agree on the MDU");
    (a.negotiated_mtu(), b.negotiated_mtu())
}

/// +ciris (leviculum#107): a message of the full channel MDU leaves A on the
/// direct interface in datagrams no larger than `path_mtu`, and B delivers
/// it; one byte more is refused rather than sent.
fn full_mdu_crosses(pair: &mut Pair, path_mtu: u32) {
    use crate::constants::CHANNEL_ENVELOPE_HEADER_SIZE;
    let a_direct = pair.a.direct_link_interface(&pair.link).unwrap();
    let b_direct = pair.b.direct_link_interface(&pair.link).unwrap();
    let mdu = pair.a.links.get(&pair.link).unwrap().mdu() - CHANNEL_ENVELOPE_HEADER_SIZE;
    pair.a.transport.clock().advance(1_000);
    assert!(
        pair.a
            .send_on_link(&pair.link, &std::vec![0x5A; mdu + 1])
            .is_err(),
        "past the channel MDU"
    );
    let payload = std::vec![0xA5; mdu];
    let out = pair.a.send_on_link(&pair.link, &payload).unwrap();
    let wire = sent(&out);
    assert!(!wire.is_empty());
    for (iface, data) in &wire {
        assert_eq!(*iface, Some(a_direct), "on the direct interface");
        assert!(
            data.len() <= path_mtu as usize,
            "{} > {path_mtu}",
            data.len()
        );
    }
    let (_, ev) = deliver(
        &mut pair.b,
        b_direct,
        wire.into_iter().map(|(_, d)| d).collect(),
    );
    assert!(
        ev.iter().any(|e| matches!(
            e,
            NodeEvent::MessageReceived { data, .. } if *data == payload
        )),
        "B delivers the full-MDU message"
    );
}

/// +ciris (leviculum#107): both ends' COMPLETEs carry their probe's find, and
/// the link moves at the smaller, whichever side found it. Before, both
/// ends lowered to 1400 whatever the probes found, and on a 1280 path the
/// link's large frames were lost.
#[test]
fn an_upgrade_moves_at_the_smaller_probed_path_mtu() {
    for (a_mtu, b_mtu) in [(1280, 1400), (1400, 1280), (1280, 1280)] {
        let mut pair = Pair::new();
        assert_eq!(
            upgraded_at(&mut pair, Some(a_mtu), Some(b_mtu)),
            (1280, 1280),
            "A found {a_mtu}, B found {b_mtu}"
        );
        full_mdu_crosses(&mut pair, 1280);
    }
    let mut pair = Pair::new();
    assert_eq!(upgraded_at(&mut pair, Some(1400), Some(1400)), (1400, 1400));
    full_mdu_crosses(&mut pair, 1400);
}

/// +ciris (leviculum#107): a side whose probe had no step acked registers
/// its interface with no MTU; its COMPLETE says 500 and the link moves at
/// the base MTU.
#[test]
fn an_upgrade_over_a_path_no_probe_step_crossed_moves_at_the_base() {
    let base = crate::constants::MTU as u32;
    for (a_mtu, b_mtu) in [(None, Some(1400)), (Some(1280), None), (None, None)] {
        let mut pair = Pair::new();
        assert_eq!(upgraded_at(&mut pair, a_mtu, b_mtu), (base, base));
        full_mdu_crosses(&mut pair, base);
    }
}

/// +ciris (leviculum#107): a peer from before the field sends COMPLETE
/// without `"m"` and lowers to 1400 whatever it found. This side does the
/// same, so the two still agree on the MDU, and the link works.
#[test]
fn an_upgrade_with_a_peer_that_sends_no_path_mtu_moves_at_1400() {
    use crate::direct_link::DIRECT_LINK_MTU;
    for legacy_a in [false, true] {
        let mut pair = Pair::new();
        if legacy_a {
            pair.a.direct_links.legacy_complete = true;
        } else {
            pair.b.direct_links.legacy_complete = true;
        }
        assert_eq!(
            upgraded_at(&mut pair, Some(1280), Some(1280)),
            (DIRECT_LINK_MTU, DIRECT_LINK_MTU),
            "legacy A: {legacy_a}"
        );
        full_mdu_crosses(&mut pair, DIRECT_LINK_MTU);
    }
}

/// +ciris (leviculum#100): a report for `session` with the mapping `mapped`
/// from each of `servers` (`None`: no answer), off a socket on port 40001.
fn nat_report(mapped: &[Option<&str>]) -> crate::direct_link::NatReport {
    let probes = mapped
        .iter()
        .enumerate()
        .map(|(i, m)| crate::direct_link::NatProbe {
            server: SocketAddr::new([203, 0, 113, 7 + i as u8].into(), 4343),
            mapped: m.map(|s| s.parse().unwrap()),
        })
        .collect();
    crate::direct_link::NatReport::from_probes(
        probes,
        40001,
        std::vec!["10.0.0.2:40001".parse().unwrap()],
        0,
        None,
    )
}

/// +ciris (leviculum#100): each attempt's end is recorded beside its
/// session's NAT verdict, under the link id the application holds, and
/// both an established path and its later loss count.
#[test]
fn outcomes_are_recorded_with_the_sessions_nat_type() {
    use crate::direct_link::{DirectLinkOutcome, NatMapping};
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let report = nat_report(&[Some("198.51.100.1:40001"), Some("198.51.100.1:40001")]);
    assert_eq!(report.mapping, NatMapping::EndpointIndependent);
    let _ = pair.a.record_nat_report(Some(&session), report);
    let a_direct = add_direct_iface(&mut pair.a, "A_direct");
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    punch_both(&mut pair, &session, a_direct, b_direct);
    let _ = pair.a.handle_interface_down(InterfaceId(a_direct));

    let a = pair.a.direct_link_outcomes();
    assert_eq!((a.established, a.lost), (1, 1));
    let outcomes: Vec<_> = a.recent.iter().map(|r| (r.outcome, r.nat)).collect();
    assert_eq!(
        outcomes,
        std::vec![
            (
                DirectLinkOutcome::Established,
                Some(NatMapping::EndpointIndependent)
            ),
            (
                DirectLinkOutcome::Lost,
                Some(NatMapping::EndpointIndependent)
            ),
        ]
    );
    assert!(a
        .recent
        .iter()
        .all(|r| r.proposed && r.link_id == pair.link));
    // B never reported a NAT type: its record says so.
    let b = pair.b.direct_link_outcomes();
    assert_eq!(b.established, 1);
    assert_eq!(b.recent[0].nat, None);
    assert!(!b.recent[0].proposed);
}

/// +ciris (leviculum#100): a failed punch is recorded as such.
#[test]
fn a_failed_punch_is_recorded_beside_the_nat_type() {
    use crate::direct_link::{DirectLinkOutcome, NatMapping};
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let _ = pair.a.record_nat_report(
        Some(&session),
        nat_report(&[Some("198.51.100.1:51000"), Some("198.51.100.1:51004")]),
    );
    let _ = pair.a.direct_link_punched(&session, None);
    let a = pair.a.direct_link_outcomes();
    assert_eq!(a.punch_failed, 1);
    assert_eq!(a.recent[0].outcome, DirectLinkOutcome::PunchFailed);
    assert_eq!(a.recent[0].nat, Some(NatMapping::EndpointDependent));
}

/// +ciris (leviculum#100): the first report raises the change event, a
/// repeat does not, a different known type does, and an unknown probe after
/// a known one updates the report without raising anything.
#[test]
fn the_nat_type_event_fires_on_a_change_of_known_type() {
    use crate::direct_link::{NatMapping, NatUnknown};
    let mut pair = Pair::new();
    let changes = |out: &TickOutput| -> Vec<(Option<NatMapping>, NatMapping)> {
        out.events
            .iter()
            .filter_map(|e| match e {
                NodeEvent::NatTypeChanged { previous, report } => Some((*previous, report.mapping)),
                _ => None,
            })
            .collect()
    };
    assert!(pair.a.nat_report().is_none());
    let cone = || nat_report(&[Some("198.51.100.1:40001"), Some("198.51.100.1:40001")]);
    let sym = || nat_report(&[Some("198.51.100.1:51000"), Some("198.51.100.1:51004")]);
    let out = pair.a.record_nat_report(None, cone());
    assert_eq!(
        changes(&out),
        std::vec![(None, NatMapping::EndpointIndependent)]
    );
    assert!(changes(&pair.a.record_nat_report(None, cone())).is_empty());
    assert_eq!(
        changes(&pair.a.record_nat_report(None, sym())),
        std::vec![(
            Some(NatMapping::EndpointIndependent),
            NatMapping::EndpointDependent
        )]
    );
    let out = pair
        .a
        .record_nat_report(None, nat_report(&[Some("198.51.100.1:51000"), None]));
    assert!(changes(&out).is_empty());
    assert_eq!(
        pair.a.nat_report().map(|r| r.mapping),
        Some(NatMapping::Unknown(NatUnknown::OneAnswered))
    );
    // Back to the last known type: nothing changed.
    assert!(changes(&pair.a.record_nat_report(None, sym())).is_empty());
}

/// +ciris (GAP 1): what a probe found reaches the host as one
/// `DirectLinkProbed`, classes and counts only, for a session still running;
/// a probe whose session is gone says nothing.
#[test]
fn a_probe_reports_its_classes_as_an_event() {
    use crate::direct_link::{EdmEvidence, NatClass, NatFiltering, ProbeFindings};
    let mut pair = Pair::new();
    pair.configure(DirectLinkPolicy::AcceptAll);
    pair.propose();
    let session = only_probe(&pair.a.take_direct_link_jobs());
    let findings = ProbeFindings {
        mapping: NatClass::EndpointDependent,
        evidence: EdmEvidence::None,
        second_observer_answered: true,
        distinct_ip_observer: true,
        pooled: false,
        filtering: NatFiltering::AddressDependent,
    };
    let out = pair.a.direct_link_probed_found(
        &session,
        Some(a_public()),
        Vec::new(),
        std::vec![40_000, 40_001],
        false,
        findings,
    );
    let probed: Vec<&NodeEvent> = out
        .events
        .iter()
        .filter(|e| matches!(e, NodeEvent::DirectLinkProbed { .. }))
        .collect();
    assert_eq!(probed.len(), 1);
    assert!(matches!(
        probed[0],
        NodeEvent::DirectLinkProbed {
            link_id,
            mapping: NatClass::EndpointDependent,
            evidence: EdmEvidence::None,
            predicted: 2,
            birthday: false,
            second_observer_answered: true,
            distinct_ip_observer: true,
            pooled: false,
            filtering: NatFiltering::AddressDependent,
        } if *link_id == pair.link
    ));
    let out = pair.a.direct_link_probed_found(
        &[0xEE; 16],
        Some(a_public()),
        Vec::new(),
        Vec::new(),
        false,
        findings,
    );
    assert!(!out
        .events
        .iter()
        .any(|e| matches!(e, NodeEvent::DirectLinkProbed { .. })));
}

/// +ciris (GAP 1): the attempt's closing event carries what this side's
/// punch sent: `DirectLinkEstablished` on success, `DirectLinkFailed` on a
/// failed punch, and zero on a side that reported no counts.
#[test]
fn the_closing_event_carries_the_punch_counts() {
    use crate::direct_link::PunchCounts;
    let counts = PunchCounts {
        knocks: 7,
        sprayed_ports: 5,
        birthday_sockets: 3,
        ..Default::default()
    };
    // Success: A counted, B did not.
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let a_direct = add_iface(&mut pair.a, "A_direct");
    let b_direct = add_iface(&mut pair.b, "B_direct");
    pair.a.note_direct_link_punch(&session, counts);
    punch_both(&mut pair, &session, a_direct, b_direct);
    assert!(pair.a_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkEstablished { punch, .. } if *punch == counts
    )));
    assert!(pair.b_events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkEstablished { punch, .. } if *punch == PunchCounts::default()
    )));
    // Failure: A's punch got nowhere.
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let out = pair.a.direct_link_punched_counted(&session, None, counts);
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::DirectLinkFailed { punch, .. } if *punch == counts
    )));
}

/// +ciris (leviculum#72): the initiator of a link that has moved onto a punched
/// path asks there for the way to the destination it dialled. Not if it dialled
/// toward one neighbour: that is not the interface it named.
#[test]
fn a_link_dialled_toward_one_neighbour_asks_for_nothing_on_its_direct_path() {
    for confined in [false, true] {
        let mut pair = Pair::new();
        if confined {
            let on_the_mesh = NextHop::Interface(InterfaceId(pair.a_mesh));
            let (link, out) = pair
                .a
                .connect_toward(pair.dest, &pair.signing_key, on_the_mesh, None)
                .unwrap();
            pair.pump_from_a(packets(&out));
            pair.link = link;
        }
        let (session, _) = to_punch(&mut pair);
        b_commits_first(&mut pair, &session);
        let a_direct = add_direct_iface(&mut pair.a, "A_direct");
        let out = pair.a.direct_link_punched(&session, Some(a_direct));
        assert_eq!(pair.a.direct_link_interface(&pair.link), Some(a_direct));
        let names_it = |frame: &[u8]| frame.windows(16).any(|w| w == pair.dest.as_bytes());
        let asked = sent(&out)
            .iter()
            .any(|(iface, frame)| *iface == Some(a_direct) && names_it(frame));
        assert_eq!(asked, !confined, "confined={confined}");
    }
}

/// +ciris (leviculum#72): the direct path is lost while a dial toward the
/// neighbour behind it waits for its answer. The dial ends with the path, and
/// the interfaces that are left hear nothing of it.
#[test]
fn a_dial_over_a_direct_path_ends_with_the_path() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    let hidden = crate::DestinationHash::new([0x72; 16]);
    let on_the_path = NextHop::Interface(InterfaceId(a_direct));
    let (dial, _) = pair
        .a
        .connect_toward(hidden, &pair.signing_key, on_the_path, None)
        .unwrap();
    let mut out = pair.a.handle_interface_down(InterfaceId(a_direct));
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::LinkClosed { link_id, reason: LinkCloseReason::InterfaceRemoved, .. }
            if *link_id == dial
    )));
    for _ in 0..60 {
        pair.a.transport.clock().advance(1_000);
        out.merge(pair.a.handle_timeout());
    }
    let named = |frame: &[u8]| frame.windows(16).any(|w| w == hidden.as_bytes());
    assert!(!packets(&out).iter().any(|frame| named(frame)));
}

/// +ciris (leviculum#72): the link that was punched is closed while such a dial
/// waits. The path does not pass to the dial, as it would to a link that is up:
/// the dial takes a new id with its next request, and nothing would close the
/// interface after it. It is held for a while (leviculum#136), and the dial ends
/// with it.
#[test]
fn a_waiting_dial_does_not_inherit_a_direct_path() {
    let mut pair = Pair::new();
    let (a_direct, _) = established(&mut pair);
    let _ = pair.a.take_direct_link_jobs();
    let on_the_path = NextHop::Interface(InterfaceId(a_direct));
    let (dial, _) = pair
        .a
        .connect_toward(pair.dest, &pair.signing_key, on_the_path, None)
        .unwrap();
    let _ = pair.a.close_link(&pair.link);
    assert_eq!(pair.a.direct_link_interface(&dial), None);
    pair.a.transport.clock().advance(HELD_PATH_MS);
    let out = pair.a.handle_timeout();
    assert!(out.events.iter().any(|e| matches!(
        e,
        NodeEvent::LinkClosed { link_id, reason: LinkCloseReason::InterfaceRemoved, .. }
            if *link_id == dial
    )));
    assert!(pair
        .a
        .take_direct_link_jobs()
        .contains(&DirectLinkJob::CloseInterface {
            interface_index: a_direct
        }));
}

/// +ciris (leviculum#79): what `node`'s host is told of a link request that comes
/// in on `iface`: whether that is a direct path.
fn told_direct(node: &mut Node, iface: usize) -> bool {
    let identity = Identity::generate(&mut OsRng);
    let signing_key = identity.ed25519_verifying().to_bytes();
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "mvrapp",
        &["asked"],
    )
    .unwrap();
    dest.set_accepts_links(true);
    let hash = *dest.hash();
    node.register_destination(dest);
    let (told, asked) = std::sync::mpsc::channel();
    node.set_link_admission(Some(std::boxed::Box::new(move |request| {
        told.send((request.interface, request.direct)).unwrap();
        LinkDecision::Refuse { reason: "asked" }
    })));
    let mut caller = NodeCoreBuilder::new().build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        crate::traits::NoStorage,
    );
    add_iface(&mut caller, "caller");
    let (_, _, out) = caller.connect(hash, &signing_key).unwrap();
    let _ = deliver(node, iface, packets(&out));
    let (on, direct) = asked.try_recv().expect("the host is asked");
    assert_eq!(on, iface);
    direct
}

/// +ciris (leviculum#79): a request over a direct path is told as one from the
/// moment this end has punched, wherever the link is that it was punched for.
#[test]
fn a_host_is_told_of_a_request_over_a_direct_path() {
    // The link waits for the peer's COMPLETE.
    let mut pair = Pair::new();
    let (session, _) = to_punch(&mut pair);
    let b_direct = add_direct_iface(&mut pair.b, "B_direct");
    let _ = pair.b.direct_link_punched(&session, Some(b_direct));
    assert_eq!(pair.b.direct_link_interface(&pair.link), None);
    assert!(told_direct(&mut pair.b, b_direct), "committing");
    assert!(!told_direct(&mut pair.b, pair.b_mesh));

    // It is on the path.
    let mut pair = Pair::new();
    let (_, b_direct) = established(&mut pair);
    assert!(told_direct(&mut pair.b, b_direct), "attached");
    assert!(!told_direct(&mut pair.b, pair.b_mesh));

    // It waits for a transfer to end.
    let mut pair = Pair::new();
    let (paths, _) = held_for_good(&mut pair);
    assert!(told_direct(&mut pair.a, paths.a_direct), "held");
    assert!(!told_direct(&mut pair.a, pair.a_mesh));
}
