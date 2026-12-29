//! Direct-link upgrade end to end (+ciris, leviculum#70).
//!
//! ```text
//!   A (destination) ──TCP──► T (transport + facilitator) ◄──TCP── B (proposes)
//!        ▲                                                         │
//!        └──────────────── punched UDP, after the upgrade ─────────┘
//! ```
//!
//! Real nodes, real sockets, loopback. Sends use `LinkHandle::send`, which
//! waits out the channel's pacing: right after the upgrade's signals a bare
//! `try_send` can meet `PacingDelay` on a busy or single-CPU host (3 in 10
//! suite runs pinned to one CPU, on the old code too). There is no NAT on loopback, so the
//! facilitator reports each socket's own address; everything else (probe,
//! signals over the relayed link, punch, the link moving onto the new
//! interface) runs exactly as it would across two NATs that allow a punch.

use std::net::{SocketAddr, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use leviculum_core::direct_link::wire::REJECT_POLICY;
use leviculum_core::direct_link::{Failure, ProbeProtocol};
use leviculum_core::node::DirectLinkPolicy;
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::direct_link::DirectLinkSettings;
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{EventReceiver, NodeEvent, PeerLimits};
use tokio::net::UdpSocket;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

struct TestNode {
    node: ReticulumNode,
    rx: EventReceiver,
}

async fn start(builder: ReticulumNodeBuilder) -> TestNode {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut node = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build node");
    std::mem::forget(storage);
    node.start().await.expect("start node");
    let rx = node.take_event_receiver().expect("event rx");
    TestNode { node, rx }
}

/// A relay that is a facilitator too, its TCP port and the facilitator's.
async fn transport_node() -> (TestNode, u16, u16) {
    let cfg = leviculum_std::config::InterfaceConfig {
        name: "Relay TCP Server".to_string(),
        interface_type: "TCPServerInterface".to_string(),
        listen_ip: Some("127.0.0.1".to_string()),
        listen_port: Some(0),
        ingress_control: Some(false),
        ..Default::default()
    };
    // port-handoff: a facilitator does not say which port it got
    let facilitator_port = port_alloc::free_udp_port();
    let relay = start(
        ReticulumNodeBuilder::new()
            .enable_transport(true)
            .add_interface_config(cfg)
            .direct_link({
                let mut s = DirectLinkSettings::default();
                s.facilitator_port = Some(facilitator_port);
                s
            }),
    )
    .await;
    let tcp_port = ports::bound_tcp_addr(&relay.node.tcp_listen_addrs()).port();
    (relay, tcp_port, facilitator_port)
}

async fn leaf(tcp_port: u16, settings: DirectLinkSettings) -> TestNode {
    leaf_with(tcp_port, settings, false).await
}

/// [`leaf`], with a plain UDPInterface beside its TCP one when `udp` is set:
/// an interface that signals no MTU (Codeberg #357), forwarding to a port
/// nobody listens on.
async fn leaf_with(tcp_port: u16, settings: DirectLinkSettings, udp: bool) -> TestNode {
    leaf_probing(tcp_port, settings, udp, Vec::new()).await
}

/// [`leaf_with`], probing `nat_servers` beside its facilitator
/// (leviculum#100).
async fn leaf_probing(
    tcp_port: u16,
    settings: DirectLinkSettings,
    udp: bool,
    nat_servers: Vec<String>,
) -> TestNode {
    let addr: SocketAddr = format!("127.0.0.1:{tcp_port}").parse().unwrap();
    let mut builder = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .add_tcp_client(addr)
        // Here the address of a neighbour is always a private one.
        .peer_limits(PeerLimits::new().private_addresses(true))
        .direct_link(settings)
        .nat_probe_servers(nat_servers);
    if udp {
        // port-handoff: nobody is to listen there
        let nowhere = port_alloc::free_udp_port();
        builder = builder.add_interface_config(leviculum_std::config::InterfaceConfig {
            name: "Plain UDP".to_string(),
            interface_type: "UDPInterface".to_string(),
            listen_ip: Some("127.0.0.1".to_string()),
            listen_port: Some(0),
            forward_ip: Some("127.0.0.1".to_string()),
            forward_port: Some(nowhere),
            ..Default::default()
        });
    }
    start(builder).await
}

fn proposer(facilitator_port: u16) -> DirectLinkSettings {
    let mut s = DirectLinkSettings::default();
    s.facilitator = Some(format!("127.0.0.1:{facilitator_port}"));
    s.protocol = ProbeProtocol::Rnsp;
    s
}

fn accepter() -> DirectLinkSettings {
    let mut s = DirectLinkSettings::default();
    s.policy = DirectLinkPolicy::AcceptAll;
    s
}

async fn next_event(
    rx: &mut EventReceiver,
    window: Duration,
    mut pred: impl FnMut(&NodeEvent) -> bool,
) -> Option<NodeEvent> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) if pred(&ev) => return Some(ev),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

fn received(text: &'static [u8]) -> impl FnMut(&NodeEvent) -> bool {
    move |ev| matches!(ev, NodeEvent::MessageReceived { data, .. } if data == text)
}

/// T, A and B up; A's destination announced and linked to from B through T.
/// Returns the link id and the handle B sends on.
///
/// `external` names a relay already running elsewhere, as its TCP port and
/// facilitator port; `None` starts a leviculum one.
async fn linked_through_relay(
    a_settings: DirectLinkSettings,
    external: Option<(u16, u16)>,
) -> (
    Option<TestNode>,
    TestNode,
    TestNode,
    leviculum_core::LinkId,
    leviculum_std::driver::LinkHandle,
    leviculum_core::DestinationHash,
) {
    linked_through_relay_with(a_settings, external, false, Vec::new()).await
}

/// [`linked_through_relay`], with B carrying a plain UDP interface too when
/// `b_udp` is set.
async fn linked_through_relay_with(
    a_settings: DirectLinkSettings,
    external: Option<(u16, u16)>,
    b_udp: bool,
    b_nat_servers: Vec<String>,
) -> (
    Option<TestNode>,
    TestNode,
    TestNode,
    leviculum_core::LinkId,
    leviculum_std::driver::LinkHandle,
    leviculum_core::DestinationHash,
) {
    let (t, tcp_port, facilitator_port) = match external {
        Some((tcp_port, facilitator_port)) => (None, tcp_port, facilitator_port),
        None => {
            let (relay, tcp_port, facilitator_port) = transport_node().await;
            (Some(relay), tcp_port, facilitator_port)
        }
    };
    // +ciris (CC 5.4.6): a responder probes its OWN facilitator; here, the
    // relay's, unless the test names one.
    let mut a_settings = a_settings;
    if a_settings.facilitator.is_none() {
        a_settings.facilitator = Some(format!("127.0.0.1:{facilitator_port}"));
    }
    let a = leaf(tcp_port, a_settings).await;
    let b = leaf_probing(tcp_port, proposer(facilitator_port), b_udp, b_nat_servers).await;
    link_up(t, a, b).await
}

/// A's destination announced to B through the relay both dial, and linked to.
async fn link_up(
    t: Option<TestNode>,
    mut a: TestNode,
    mut b: TestNode,
) -> (
    Option<TestNode>,
    TestNode,
    TestNode,
    leviculum_core::LinkId,
    leviculum_std::driver::LinkHandle,
    leviculum_core::DestinationHash,
) {
    tokio::time::sleep(Duration::from_millis(600)).await;

    let identity = Identity::generate(&mut rand_core::OsRng);
    let signing_key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "directlink",
        &["e2e"],
    )
    .expect("destination");
    dest.set_accepts_links(true);
    let hash = *dest.hash();
    a.node.register_destination(dest);
    a.node
        .announce_destination(&hash, Some(b"a"))
        .await
        .expect("announce");
    assert!(
        next_event(&mut b.rx, Duration::from_secs(8), |ev| matches!(
            ev,
            NodeEvent::AnnounceReceived { announce, .. }
                if *announce.destination_hash() == *hash.as_bytes()
        ))
        .await
        .is_some(),
        "B learns A's destination through T"
    );
    assert_eq!(
        b.node.hops_to(&hash),
        Some(2),
        "through the relay: two hops"
    );

    let handle = b.node.connect(&hash, &signing_key).await.expect("connect");
    let link_id = *handle.link_id();
    b.node
        .await_link_established(&link_id)
        .await
        .expect("link through the relay");
    handle.send(b"relayed").await.expect("send");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(8), received(b"relayed"))
            .await
            .is_some(),
        "the relayed link carries data before any upgrade"
    );
    (t, a, b, link_id, handle, hash)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_relayed_link_upgrades_and_outlives_its_relay() {
    let (t, a, b, link_id, handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade_and_drop_relay(t, a, b, link_id, handle, hash).await;
}

/// A second link from B to A, dialled once the path is punched, so it is born
/// on it: its handle at B, and its id.
async fn born_on_the_path(
    a: &mut TestNode,
    b: &TestNode,
) -> (leviculum_std::driver::LinkHandle, leviculum_core::LinkId) {
    let identity = Identity::generate(&mut rand_core::OsRng);
    let signing_key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut derived = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "directlink",
        &["second"],
    )
    .expect("destination");
    derived.set_accepts_links(true);
    let hash = *derived.hash();
    a.node.register_destination(derived);
    let born = b.node.connect(&hash, &signing_key).await.expect("connect");
    let id = *born.link_id();
    b.node.await_link_established(&id).await.expect("born link");
    assert!(
        next_event(
            &mut a.rx,
            Duration::from_secs(8),
            |ev| matches!(ev, NodeEvent::LinkEstablished { link_id, .. } if *link_id == id)
        )
        .await
        .is_some(),
        "A's end of the second link"
    );
    (born, id)
}

/// CIRISEdge#1214: of two links to one peer the one that was punched is closed,
/// as the one too many. The other runs over the same path, and goes on. The
/// path went with the punched link, and the other was dead with no word to
/// either end, for five seconds and more.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_over_the_path_outlives_the_link_that_was_punched() {
    // Closed at the end that dialled, and at the other.
    for by_b in [true, false] {
        let (t, mut a, mut b, link_id, _handle, hash) =
            linked_through_relay(accepter(), None).await;
        upgrade(&mut a, &mut b, &link_id, &hash).await;
        let (born, born_id) = born_on_the_path(&mut a, &b).await;
        let end = if by_b { &b } else { &a };
        end.node.close_link(&link_id).await.expect("close");
        // Longer than a closed path goes on sending.
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        born.send(b"still here").await.expect("send");
        assert!(
            next_event(&mut a.rx, Duration::from_secs(5), received(b"still here"))
                .await
                .is_some(),
            "closed by b: {by_b}"
        );
        // And it goes when it is closed itself, at both ends.
        b.node.close_link(&born_id).await.expect("close");
        let gone = next_event(
            &mut a.rx,
            Duration::from_secs(2),
            |ev| matches!(ev, NodeEvent::LinkClosed { link_id, .. } if *link_id == born_id),
        )
        .await;
        assert!(gone.is_some());
        assert!(b.node.direct_link_interface(&born_id).is_none());
        t.expect("the relay is ours")
            .node
            .stop()
            .await
            .expect("stop relay");
    }
}

/// Another link from B to the destination `hash` at A, not up yet.
async fn dial_again(
    b: &TestNode,
    hash: &leviculum_core::DestinationHash,
) -> (leviculum_std::driver::LinkHandle, leviculum_core::LinkId) {
    let known = b.node.get_identity(hash).expect("announced");
    let signing_key: [u8; 32] = known.public_key_bytes()[32..64].try_into().unwrap();
    let next = b.node.connect(hash, &signing_key).await.expect("connect");
    let id = *next.link_id();
    (next, id)
}

/// leviculum#136: the link that was punched is closed, as the one too many,
/// while the next one has been dialled over its path and the answer is on the
/// way. The next one has the path. It had come up there, at both ends, and
/// carried nothing: one end had seen no other link and closed the path.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_still_dialled_outlives_the_link_that_was_punched() {
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the path");
        return;
    }
    // Closed at the end that dials, and at the other.
    tokio::join!(
        the_next_link_has_the_path(true),
        the_next_link_has_the_path(false),
    );
}

async fn the_next_link_has_the_path(by_b: bool) {
    let (_t, tcp_port, _) = transport_node().await;
    let path = Path::new();
    path.delay_ms.store(100, Ordering::Relaxed);
    let mut settings = accepter();
    settings.facilitator = Some(format!("127.0.0.1:{}", path.facilitator("a").await));
    let for_b = path.facilitator("b").await;
    let (_, mut a, mut b, link_id, _handle, hash) =
        linked_through_relay(settings, Some((tcp_port, for_b))).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;

    let (next, next_id) = dial_again(&b, &hash).await;
    let end = if by_b { &b } else { &a };
    end.node.close_link(&link_id).await.expect("close");
    let up = b.node.await_link_established(&next_id);
    let up = tokio::time::timeout(Duration::from_secs(2), up).await;
    up.expect("in time").expect("the next link");
    // Longer than a path that no link has.
    tokio::time::sleep(Duration::from_secs(4)).await;
    for node in [&a.node, &b.node] {
        assert!(
            node.direct_link_interface(&next_id).is_some(),
            "closed by b: {by_b}"
        );
    }
    next.send(b"still here").await.expect("send");
    let heard = next_event(&mut a.rx, Duration::from_secs(5), received(b"still here"));
    assert!(heard.await.is_some(), "closed by b: {by_b}");
}

/// leviculum#136: the route over a direct path had taken the place of the
/// relay's, and went with the path: another link got nowhere until somebody
/// asked for the route again. The relay's is back at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_peer_is_dialled_through_its_relay_once_the_path_is_gone() {
    let (_t, mut a, mut b, link_id, _handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    b.node.close_link(&link_id).await.expect("close");
    assert_eq!(b.node.hops_to(&hash), Some(2), "through the relay");
    // And still when the path is gone.
    tokio::time::sleep(Duration::from_secs(4)).await;
    assert_eq!(b.node.hops_to(&hash), Some(2), "through the relay");
    let (next, next_id) = dial_again(&b, &hash).await;
    let up = b.node.await_link_established(&next_id);
    let up = tokio::time::timeout(Duration::from_secs(5), up).await;
    up.expect("in time").expect("the next link");
    next.send(b"relayed again").await.expect("send");
    let heard = next_event(
        &mut a.rx,
        Duration::from_secs(5),
        received(b"relayed again"),
    );
    assert!(heard.await.is_some());
}

/// CIRISEdge#1214: a direct path that is given up ends the links that were
/// dialled over it, at both ends and at once: they have no other way.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_given_up_closes_the_links_dialled_over_it() {
    let (t, mut a, mut b, link_id, handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    let (_born, born_id) = born_on_the_path(&mut a, &b).await;
    b.node.retire_direct_link(&link_id).await.expect("retire");
    for side in [&mut b, &mut a] {
        let gone = next_event(
            &mut side.rx,
            Duration::from_secs(2),
            |ev| matches!(ev, NodeEvent::LinkClosed { link_id, .. } if *link_id == born_id),
        )
        .await;
        assert!(gone.is_some(), "told of the second link's end");
    }
    // The punched one is back on the relay and carries.
    handle.send(b"relayed again").await.expect("send");
    assert!(next_event(
        &mut a.rx,
        Duration::from_secs(8),
        received(b"relayed again")
    )
    .await
    .is_some());
    t.expect("the relay is ours")
        .node
        .stop()
        .await
        .expect("stop relay");
}

/// CIRISEdge#1030: a link closed on its punched path is closed at the far end
/// too, within a moment and as closed by the peer. The notice was queued on the
/// interface that ended in the same instant, and never left; the far end sent
/// into the closed link for ten seconds and more, and held a good one back.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_close_on_the_punched_path_is_heard_at_the_far_end() {
    // With the relay there, and with nothing but the punched path left.
    for relay_gone in [false, true] {
        let (t, mut a, mut b, link_id, _handle, hash) =
            linked_through_relay(accepter(), None).await;
        upgrade(&mut a, &mut b, &link_id, &hash).await;
        let mut t = t.expect("the relay is ours");
        if relay_gone {
            t.node.stop().await.expect("stop relay");
            tokio::time::sleep(Duration::from_millis(300)).await;
        }
        b.node.close_link(&link_id).await.expect("close");
        let told = next_event(&mut a.rx, Duration::from_secs(2), |ev| {
            matches!(ev, NodeEvent::LinkClosed { .. })
        })
        .await;
        assert!(
            matches!(
                told,
                Some(NodeEvent::LinkClosed {
                    reason: leviculum_core::link::LinkCloseReason::PeerClosed,
                    ..
                })
            ),
            "relay gone: {relay_gone}: {told:?}"
        );
        if !relay_gone {
            t.node.stop().await.expect("stop relay");
        }
    }
}

/// CIRISEdge#1214: a host ends the links of a connection that was lost and is
/// back, for the far side knows them no more. The interface a link has just been
/// punched onto is not back from anything, also not when its announces are
/// repeated after one and four seconds; and a client that a server has just
/// accepted is not either. Told so, a host closed each direct link a second
/// after it had come up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_new_interface_is_never_told_as_one_that_is_back() {
    let (t, mut a, mut b, link_id, _handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    let mut t = t.expect("the relay is ours");
    let window = Duration::from_millis(5_500);
    let back = |ev: &NodeEvent| matches!(ev, NodeEvent::InterfaceReconnected(_));
    let (at_a, at_b, at_t) = tokio::join!(
        next_event(&mut a.rx, window, back),
        next_event(&mut b.rx, window, back),
        next_event(&mut t.rx, window, back),
    );
    assert!(at_a.is_none(), "A: {at_a:?}");
    assert!(at_b.is_none(), "B: {at_b:?}");
    assert!(at_t.is_none(), "the relay, which accepted two: {at_t:?}");
    assert!(b.node.direct_link_interface(&link_id).is_some());
    t.node.stop().await.expect("stop relay");
}

/// leviculum#104: once the path is punched, a link to a destination A never
/// announced (a derived one-hop address, as CIRISEdge's A/V legs dial) runs
/// at the punched interface's MTU, not the base 500, even with a plain UDP
/// interface on the dialling node. Before, the direct interface signalled no
/// MTU and the request, having no path, offered the base: both ends settled
/// on 500, a Channel MDU of 425.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_born_on_the_punched_path_runs_at_its_mtu() {
    use leviculum_core::constants::CHANNEL_ENVELOPE_HEADER_SIZE;
    use leviculum_core::direct_link::DIRECT_LINK_MTU;

    // B also runs a plain UDP interface, which signals no MTU: it must not
    // pull the punched leg down to the base.
    let (t, mut a, mut b, link_id, _handle, hash) =
        linked_through_relay_with(accepter(), None, true, Vec::new()).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;

    let identity = Identity::generate(&mut rand_core::OsRng);
    let signing_key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut derived = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "directlink",
        &["derived"],
    )
    .expect("destination");
    derived.set_accepts_links(true);
    let derived_hash = *derived.hash();
    a.node.register_destination(derived);
    assert_eq!(b.node.hops_to(&derived_hash), None, "never announced");

    let born = b
        .node
        .connect(&derived_hash, &signing_key)
        .await
        .expect("connect");
    let born_id = *born.link_id();
    b.node
        .await_link_established(&born_id)
        .await
        .expect("the derived address answers over the punched path");
    let a_id = next_event(
        &mut a.rx,
        Duration::from_secs(8),
        |ev| matches!(ev, NodeEvent::LinkEstablished { link_id, .. } if *link_id == born_id),
    )
    .await;
    assert!(a_id.is_some(), "A's end of the new link");

    let mdu = b.node.link_mdu(&born_id).expect("B's link");
    eprintln!(
        "born link: B mtu={:?} A mtu={:?} link_mdu={mdu} channel_mdu={}",
        b.node.link_negotiated_mtu(&born_id),
        a.node.link_negotiated_mtu(&born_id),
        mdu - CHANNEL_ENVELOPE_HEADER_SIZE
    );
    assert_eq!(b.node.link_negotiated_mtu(&born_id), Some(DIRECT_LINK_MTU));
    assert_eq!(a.node.link_negotiated_mtu(&born_id), Some(DIRECT_LINK_MTU));
    assert_eq!(mdu - CHANNEL_ENVELOPE_HEADER_SIZE, 1321);

    // And a payload past the base MDU crosses it.
    let big = vec![0xA5u8; 1200];
    born.send(&big).await.expect("send a 1200-byte message");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(8), |ev| matches!(
            ev,
            NodeEvent::MessageReceived { data, .. } if data.len() == 1200
        ))
        .await
        .is_some(),
        "the 1200-byte message arrives"
    );
    if let Some(mut t) = t {
        t.node.stop().await.expect("stop relay");
    }
}

/// leviculum#102: datagrams cross a punched path as one packet each, with
/// their sequence numbers, at up to the link MDU less four bytes, and the
/// counters on both ends agree.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn datagrams_cross_the_punched_path_with_their_sequence() {
    let (t, mut a, mut b, link_id, handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;

    let mdu = b.node.link_datagram_mdu(&link_id).expect("B's link");
    assert_eq!(mdu, b.node.link_mdu(&link_id).unwrap() - 4);
    const N: u32 = 20;
    for i in 0..N {
        // Half through the waiting send, half through the one that never
        // waits: one sequence either way.
        let seq = if i % 2 == 0 {
            handle.send_unordered(&vec![i as u8; mdu]).await
        } else {
            handle.try_send_unordered(&vec![i as u8; mdu])
        }
        .expect("send a datagram");
        assert_eq!(seq, i, "sequence numbers count from zero");
    }
    let mut seen = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while seen.len() < N as usize {
        match tokio::time::timeout_at(deadline, a.rx.recv()).await {
            Ok(Some(NodeEvent::LinkDatagramReceived {
                link_id: id,
                sequence,
                data,
            })) if id == link_id => {
                assert_eq!(data, vec![sequence as u8; mdu], "datagram {sequence}");
                seen.push(sequence);
            }
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => break,
        }
    }
    seen.sort_unstable();
    assert_eq!(seen, (0..N).collect::<Vec<_>>(), "every datagram arrives");
    let sent = b.node.link_datagram_stats(&link_id).unwrap();
    let got = a.node.link_datagram_stats(&link_id).unwrap();
    assert_eq!((sent.sent, got.received), (u64::from(N), u64::from(N)));
    assert_eq!(sent.sent_bytes, got.received_bytes);
    assert!(
        handle.send_unordered(&vec![0; mdu + 1]).await.is_err(),
        "one byte over the datagram MDU is refused"
    );
    if let Some(mut t) = t {
        t.node.stop().await.expect("stop relay");
    }
}

/// Propose the upgrade from B and wait until both ends report it and A is
/// one hop from B over the punched path.
async fn upgrade(
    a: &mut TestNode,
    b: &mut TestNode,
    link_id: &leviculum_core::LinkId,
    hash: &leviculum_core::DestinationHash,
) {
    b.node.propose_direct_link(link_id).await.expect("propose");
    for (side, proposed) in [(&mut *b, true), (&mut *a, false)] {
        let up = next_event(&mut side.rx, Duration::from_secs(20), |ev| {
            matches!(
                ev,
                NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
            )
        })
        .await;
        assert!(
            matches!(up, Some(NodeEvent::DirectLinkEstablished { proposed: p, .. }) if p == proposed),
            "upgrade (proposed={proposed}): {up:?}"
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while b.node.hops_to(hash) != Some(1) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        b.node.hops_to(hash),
        Some(1),
        "one hop over the punched path"
    );
}

/// Interop: the same upgrade with rns-rs (lelloman/rns-rs) as the relay and
/// the facilitator. Start its `rnsd` with `enable_transport = Yes`,
/// `probe_port = <P>` and a `TCPServerInterface` on 127.0.0.1:<T>, then run
/// with `LEVICULUM_INTEROP_RELAY=<T>:<P>`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs an external rns-rs rnsd; see the doc comment"]
async fn interop_rns_rs_relay_and_facilitator() {
    let spec = std::env::var("LEVICULUM_INTEROP_RELAY").expect("LEVICULUM_INTEROP_RELAY=tcp:probe");
    let (tcp, probe) = spec.split_once(':').expect("tcp:probe");
    let external = (tcp.parse().unwrap(), probe.parse().unwrap());
    let (t, a, b, link_id, handle, hash) = linked_through_relay(accepter(), Some(external)).await;
    upgrade_and_drop_relay(t, a, b, link_id, handle, hash).await;
}

async fn upgrade_and_drop_relay(
    t: Option<TestNode>,
    mut a: TestNode,
    mut b: TestNode,
    link_id: leviculum_core::LinkId,
    handle: leviculum_std::driver::LinkHandle,
    hash: leviculum_core::DestinationHash,
) {
    b.node.propose_direct_link(&link_id).await.expect("propose");

    let b_up = next_event(&mut b.rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(
            b_up,
            Some(NodeEvent::DirectLinkEstablished { proposed: true, .. })
        ),
        "B's upgrade: {b_up:?}"
    );
    let a_up = next_event(&mut a.rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(
            a_up,
            Some(NodeEvent::DirectLinkEstablished {
                proposed: false,
                ..
            })
        ),
        "A's side: {a_up:?}"
    );
    assert!(b.node.direct_link_interface(&link_id).is_some());

    // The new interface announced A's destination to B: one hop now.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while b.node.hops_to(&hash) != Some(1) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    assert_eq!(
        b.node.hops_to(&hash),
        Some(1),
        "A is one hop from B over the punched path"
    );
    // The link was asked for through the relay. Now each end knows where the
    // other one is.
    for end in [&a, &b] {
        assert!(end.node.vouch_for_link(&link_id, None));
        assert_eq!(end.node.vouched_addresses().len(), 1);
    }

    // Take the relay away (ours; an external one is the caller's to stop).
    // The link no longer needs it.
    if let Some(mut t) = t {
        t.node.stop().await.expect("stop relay");
    }
    tokio::time::sleep(Duration::from_millis(300)).await;
    handle.send(b"direct").await.expect("send after relay gone");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(8), received(b"direct"))
            .await
            .is_some(),
        "data crosses the punched path with the relay gone"
    );
}

fn asker() -> DirectLinkSettings {
    let mut s = DirectLinkSettings::default();
    s.policy = DirectLinkPolicy::AskHost;
    s
}

async fn outcome(rx: &mut EventReceiver) -> Option<NodeEvent> {
    next_event(rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await
}

/// +ciris leviculum#82/#83 over real sockets: A asks its host, the host
/// accepts, the link goes direct; then B's host retires it and both ends are
/// back on the relay, the link still carrying data.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_asking_host_accepts_and_a_retired_link_returns_to_the_relay() {
    let (_t, mut a, mut b, link_id, handle, _hash) = linked_through_relay(asker(), None).await;

    b.node.propose_direct_link(&link_id).await.expect("propose");
    let asked = next_event(&mut a.rx, Duration::from_secs(20), |ev| {
        matches!(ev, NodeEvent::DirectLinkRequested { .. })
    })
    .await;
    assert!(
        matches!(asked, Some(NodeEvent::DirectLinkRequested { link_id: l, .. }) if l == link_id),
        "A's host is asked: {asked:?}"
    );
    a.node.accept_direct_link(&link_id).await.expect("accept");
    assert!(matches!(
        outcome(&mut b.rx).await,
        Some(NodeEvent::DirectLinkEstablished { proposed: true, .. })
    ));
    assert!(matches!(
        outcome(&mut a.rx).await,
        Some(NodeEvent::DirectLinkEstablished {
            proposed: false,
            ..
        })
    ));
    assert!(b.node.direct_link_interface(&link_id).is_some());

    // B's host retires it.
    b.node.retire_direct_link(&link_id).await.expect("retire");
    let lost = |ev: &NodeEvent| matches!(ev, NodeEvent::DirectLinkLost { .. });
    assert!(next_event(&mut b.rx, Duration::from_secs(5), lost)
        .await
        .is_some());
    assert!(
        next_event(&mut a.rx, Duration::from_secs(10), lost)
            .await
            .is_some(),
        "A follows the nudge back onto the relay"
    );
    assert_eq!(b.node.direct_link_interface(&link_id), None);
    assert_eq!(a.node.direct_link_interface(&link_id), None);
    handle.send(b"after retire").await.expect("send");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(8), received(b"after retire"))
            .await
            .is_some(),
        "the same link carries on over the relay"
    );
    assert!(
        b.node.retire_direct_link(&link_id).await.is_err(),
        "not direct any more"
    );
}

/// +ciris leviculum#48: A's host blocks the address that B sends from. The path
/// ends, the link goes on through the relay, and there is no new path from there
/// until the host lets it in again.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_blocked_address_has_no_direct_path() {
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the path");
        return;
    }
    let (_t, mut a, mut b, link_id, handle, hash) = linked_through_relay(accepter(), None).await;
    let established = |ev: &Option<NodeEvent>| {
        assert!(
            matches!(ev, Some(NodeEvent::DirectLinkEstablished { .. })),
            "{ev:?}"
        );
    };
    let lost = |ev: &NodeEvent| matches!(ev, NodeEvent::DirectLinkLost { .. });
    let from: std::net::IpAddr = [127, 0, 0, 1].into();

    b.node.propose_direct_link(&link_id).await.expect("propose");
    established(&outcome(&mut b.rx).await);
    established(&outcome(&mut a.rx).await);
    a.node.block_address(from, None);
    for end in [&mut a, &mut b] {
        let heard = next_event(&mut end.rx, Duration::from_secs(30), lost).await;
        assert!(heard.is_some(), "both ends leave the path");
        assert_eq!(end.node.direct_link_interface(&link_id), None);
    }
    handle.send(b"after the block").await.expect("send");
    let window = Duration::from_secs(8);
    let heard = next_event(&mut a.rx, window, received(b"after the block")).await;
    assert!(heard.is_some(), "the same link, over the relay");

    // A link proposes once a minute, so these are others.
    for blocked in [true, false] {
        if !blocked {
            assert!(a.node.unblock_address(from));
        }
        let (_next, id) = dial_again(&b, &hash).await;
        b.node.await_link_established(&id).await.expect("a link");
        b.node.propose_direct_link(&id).await.expect("propose");
        let ends = outcome(&mut b.rx).await;
        if blocked {
            let failed = matches!(ends, Some(NodeEvent::DirectLinkFailed { .. }));
            assert!(failed, "{ends:?}");
        } else {
            established(&ends);
        }
    }
}

/// +ciris leviculum#82: the host refuses; the proposer hears `Rejected`.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_asking_host_refuses_and_the_proposer_hears_rejected() {
    let (_t, mut a, mut b, link_id, _handle, _hash) = linked_through_relay(asker(), None).await;
    b.node.propose_direct_link(&link_id).await.expect("propose");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(20), |ev| matches!(
            ev,
            NodeEvent::DirectLinkRequested { .. }
        ))
        .await
        .is_some()
    );
    a.node.reject_direct_link(&link_id).await.expect("reject");
    assert!(
        matches!(
            outcome(&mut b.rx).await,
            Some(NodeEvent::DirectLinkFailed {
                failure: Failure::Rejected(REJECT_POLICY),
                proposed: true,
                ..
            })
        ),
        "refused by the host"
    );
    assert_eq!(a.node.direct_link_interface(&link_id), None);
}

/// +ciris (third review N5): why a send right after the upgrade's signals
/// can meet `PacingDelay`, and that this is the Channel working, not a fault.
/// The upgrade signals (REQUEST, ACCEPT, READY, COMPLETE, REJECT) are Channel
/// messages on the link, paced like any other: after each send the Channel
/// holds the next for `pacing_interval_ms` = the path's RTT floor / window
/// (under loss up to 4 floors). On a starved host the measured RTT is long and
/// the window small, so the interval can reach
/// hundreds of milliseconds; a `try_send` (which never waits, by contract)
/// inside it reports `PacingDelay`. This witness: the first send after an
/// upgrade either goes, or meets pacing only while the link reports a
/// non-zero pacing interval, and goes once that interval has passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_first_send_after_an_upgrade_waits_at_most_one_pacing_interval() {
    let (_t, _a, mut b, link_id, handle, _hash) =
        linked_through_relay(DirectLinkSettings::default(), None).await;
    b.node.propose_direct_link(&link_id).await.expect("propose");
    let _ = next_event(&mut b.rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkFailed { .. } | NodeEvent::DirectLinkEstablished { .. }
        )
    })
    .await
    .expect("the upgrade ends");
    // The Channel clamps the base pacing interval to at most 1.25 x the RTT
    // floor (Channel::recalculate_pacing) and a loss may stretch it to 4
    // (pacing_cap_ms); the interval in force is the one set at the last send.
    // So the bound is the larger of the RTT and the interval, from now, and
    // nothing but pacing may hold it back.
    let stats = b.node.link_stats(&link_id).expect("the link");
    let rtt_ms = stats.rtt_ms().unwrap_or(0).max(stats.pacing_interval_ms());
    let deadline = tokio::time::Instant::now() + Duration::from_millis(2 * rtt_ms + 200);
    loop {
        match handle.try_send(b"first after the upgrade").await {
            Ok(()) => break,
            Err(leviculum_std::Error::Send(leviculum_core::node::SendError::PacingDelay {
                ..
            })) => {
                assert!(
                    tokio::time::Instant::now() < deadline,
                    "paced past one RTT ({rtt_ms} ms) after the upgrade"
                );
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
            Err(e) => panic!("the first send after an upgrade: {e:?}"),
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_refused_upgrade_leaves_the_relayed_link_working() {
    // A runs the default policy: refuse.
    let (_t, mut a, mut b, link_id, handle, _hash) =
        linked_through_relay(DirectLinkSettings::default(), None).await;

    b.node.propose_direct_link(&link_id).await.expect("propose");
    let outcome = next_event(&mut b.rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(
            outcome,
            Some(NodeEvent::DirectLinkFailed {
                failure: Failure::Rejected(REJECT_POLICY),
                proposed: true,
                ..
            })
        ),
        "refused by policy: {outcome:?}"
    );
    assert_eq!(b.node.direct_link_interface(&link_id), None);

    handle.send(b"still relayed").await.expect("send");
    assert!(
        next_event(
            &mut a.rx,
            Duration::from_secs(8),
            received(b"still relayed")
        )
        .await
        .is_some(),
        "the link keeps working on the relay after a refusal"
    );
    assert!(
        next_event(&mut a.rx, Duration::from_millis(300), |ev| matches!(
            ev,
            NodeEvent::MessageReceived { msgtype, .. }
                if leviculum_core::direct_link::wire::is_signal_msgtype(*msgtype)
        ))
        .await
        .is_none(),
        "the signal never reaches A's application"
    );
}

/// +ciris (leviculum#87): B's own facilitator is silent, so an upgrade can only
/// come from the one its proposal names, here by name. One that does not resolve
/// is refused at once.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposal_asks_the_facilitator_it_names() {
    let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
    let (mut t, tcp_port, serving) = transport_node().await;
    let mut a_settings = accepter();
    a_settings.facilitator = Some(format!("127.0.0.1:{serving}"));
    let external = Some((tcp_port, silent.local_addr().unwrap().port()));
    let (_, mut a, mut b, link_id, _handle, _hash) =
        linked_through_relay(a_settings, external).await;

    let nowhere = b
        .node
        .propose_direct_link_via(&link_id, "no-port-here", None)
        .await;
    assert!(
        matches!(
            nowhere,
            Err(leviculum_std::Error::DirectLink(
                leviculum_core::node::DirectLinkError::NoFacilitator
            ))
        ),
        "{nowhere:?}"
    );

    b.node
        .propose_direct_link_via(&link_id, &format!("localhost:{serving}"), None)
        .await
        .expect("propose");
    for side in [&mut b, &mut a] {
        let up = next_event(&mut side.rx, Duration::from_secs(20), |ev| {
            matches!(
                ev,
                NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
            )
        })
        .await;
        assert!(
            matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })),
            "{up:?}"
        );
    }
    t.node.stop().await.expect("stop relay");
}

/// +ciris: B has no word on direct links in its settings, and is up when its
/// host names a facilitator: `name` does that, and proposes.
async fn upgraded_from_no_settings(
    name: impl AsyncFnOnce(&leviculum_std::driver::ReticulumNode, &leviculum_core::LinkId, String),
) {
    let (t, tcp_port, serving) = transport_node().await;
    let serving = format!("127.0.0.1:{serving}");
    let mut a_settings = accepter();
    a_settings.facilitator = Some(serving.clone());
    let a = leaf(tcp_port, a_settings).await;
    let b = leaf(tcp_port, DirectLinkSettings::default()).await;
    let (t, mut a, mut b, link_id, _handle, _hash) = link_up(Some(t), a, b).await;

    name(&b.node, &link_id, serving).await;
    for side in [&mut b, &mut a] {
        let up = outcome(&mut side.rx).await;
        assert!(
            matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })),
            "{up:?}"
        );
    }
    t.unwrap().node.stop().await.expect("stop relay");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_proposal_that_names_a_facilitator_needs_no_settings() {
    upgraded_from_no_settings(async |b, link_id, serving| {
        b.propose_direct_link_via(link_id, &serving, None)
            .await
            .expect("propose");
    })
    .await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_facilitator_can_be_named_while_the_node_runs() {
    upgraded_from_no_settings(async |b, link_id, serving| {
        b.set_direct_link_facilitators(&[serving]);
        b.propose_direct_link(link_id).await.expect("propose");
    })
    .await;
}

/// The host's switch for the router's ports holds for a node that gets its
/// facilitator only while it runs, whichever comes first.
#[cfg(feature = "port-mapping")]
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn the_router_is_asked_once_there_is_a_facilitator() {
    for switch_first in [true, false] {
        // port-handoff: nobody is to listen there
        let tcp_port = port_alloc::free_tcp_port();
        let mut n = leaf(tcp_port, DirectLinkSettings::default()).await;
        let maps = || n.node.punch_port_mapping_stats().enabled;
        let silent = tokio::net::UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let nobody = silent.local_addr().unwrap().to_string();
        if switch_first {
            n.node.set_punch_port_mapping(true).expect("switch");
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!maps(), "a node without direct links has nothing to map");
            n.node.set_direct_link_facilitators(&[nobody]);
        } else {
            n.node.set_direct_link_facilitators(&[nobody]);
            tokio::time::sleep(Duration::from_millis(300)).await;
            assert!(!maps(), "the switch is off");
            n.node.set_punch_port_mapping(true).expect("switch");
        }
        assert!(until(Duration::from_secs(8), maps).await, "{switch_first}");
        n.node.stop().await.expect("stop");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn proposing_without_a_facilitator_is_an_error() {
    // port-handoff: nobody is to listen there
    let tcp_port = port_alloc::free_tcp_port();
    let n = leaf(tcp_port, DirectLinkSettings::default()).await;
    let err = n
        .node
        .propose_direct_link(&leviculum_core::LinkId::new([1; 16]))
        .await
        .unwrap_err();
    assert!(
        matches!(
            err,
            leviculum_std::Error::DirectLink(leviculum_core::node::DirectLinkError::NoFacilitator)
        ),
        "{err:?}"
    );
}

/// Interop, mixed pair: an rns-rs node owns the destination and accepts;
/// leviculum links to it through a relay and proposes.
///
/// `LEVICULUM_INTEROP_PEER=<relay tcp>:<facilitator udp>:<dest hex>:<sig pub hex>`.
/// With `LEVICULUM_INTEROP_RELAY_PID` set, the relay is killed once the
/// upgrade is up and a second message must still arrive.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs an external relay and rns-rs peer; see the doc comment"]
async fn interop_rns_rs_peer_accepts_our_proposal() {
    let spec = std::env::var("LEVICULUM_INTEROP_PEER").expect("LEVICULUM_INTEROP_PEER");
    let parts: Vec<&str> = spec.split(':').collect();
    let (tcp, probe) = (parts[0].parse().unwrap(), parts[1].parse::<u16>().unwrap());
    let dest_bytes: [u8; 16] = hex_bytes(parts[2]).try_into().unwrap();
    let sig_pub: [u8; 32] = hex_bytes(parts[3]).try_into().unwrap();
    let hash = leviculum_core::DestinationHash::new(dest_bytes);

    let mut b = leaf(tcp, proposer(probe)).await;
    assert!(
        b.node
            .wait_for_path(&hash, Duration::from_secs(20), Duration::from_secs(3))
            .await
            .expect("path request"),
        "path to the rns-rs destination"
    );
    let handle = b.node.connect(&hash, &sig_pub).await.expect("connect");
    let link_id = *handle.link_id();
    b.node
        .await_link_established(&link_id)
        .await
        .expect("link to rns-rs");
    b.node.propose_direct_link(&link_id).await.expect("propose");
    let outcome = next_event(&mut b.rx, Duration::from_secs(25), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(
            outcome,
            Some(NodeEvent::DirectLinkEstablished { proposed: true, .. })
        ),
        "upgrade with rns-rs: {outcome:?}"
    );
    handle.send(b"hello-from-leviculum").await.expect("send");
    if let Ok(pid) = std::env::var("LEVICULUM_INTEROP_RELAY_PID") {
        std::process::Command::new("kill")
            .arg(pid)
            .status()
            .unwrap();
        tokio::time::sleep(Duration::from_secs(2)).await;
        handle
            .send(b"relay-gone")
            .await
            .expect("send after relay gone");
    }
    // The rns-rs side prints what it receives; give it time to arrive.
    tokio::time::sleep(Duration::from_secs(3)).await;
}

/// Interop, mixed pair the other way: leviculum owns the destination and
/// accepts; an rns-rs node links to it and proposes.
///
/// `LEVICULUM_INTEROP_TCP=<relay tcp>`; the destination and signing key are
/// written to `LEVICULUM_INTEROP_OUT` for the rns-rs side to pick up.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "needs an external relay and rns-rs peer; see the doc comment"]
async fn interop_rns_rs_peer_proposes_to_us() {
    let tcp: u16 = std::env::var("LEVICULUM_INTEROP_TCP")
        .unwrap()
        .parse()
        .unwrap();
    let out = std::env::var("LEVICULUM_INTEROP_OUT").unwrap();
    let mut a = leaf(tcp, accepter()).await;
    let identity = Identity::generate(&mut rand_core::OsRng);
    let sig_pub: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "directlink",
        &["leviculum"],
    )
    .unwrap();
    dest.set_accepts_links(true);
    let hash = *dest.hash();
    a.node.register_destination(dest);
    a.node
        .announce_destination(&hash, Some(b"lev"))
        .await
        .unwrap();
    std::fs::write(
        &out,
        format!("{} {}", to_hex(hash.as_bytes()), to_hex(&sig_pub)),
    )
    .unwrap();

    let up = next_event(&mut a.rx, Duration::from_secs(60), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(
            up,
            Some(NodeEvent::DirectLinkEstablished {
                proposed: false,
                ..
            })
        ),
        "rns-rs proposed to us: {up:?}"
    );
    assert!(
        next_event(
            &mut a.rx,
            Duration::from_secs(30),
            received(b"hello-from-rns-rs")
        )
        .await
        .is_some(),
        "rns-rs's message arrives over the upgraded link"
    );
}

fn hex_bytes(s: &str) -> Vec<u8> {
    (0..s.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&s[i..i + 2], 16).unwrap())
        .collect()
}

fn to_hex(b: &[u8]) -> String {
    b.iter().map(|x| format!("{x:02x}")).collect()
}

/// +ciris: the path between two punched ends. Its facilitators answer a probe
/// with a proxy socket's address in place of the prober's own, so the peers
/// punch, probe and carry the link through the proxies: what reaches proxy X
/// from peer Y leaves Y's proxy for X's owner, as a NAT pair would carry it.
/// What else becomes of it a test changes while the path runs.
#[derive(Clone)]
struct Path {
    /// Datagrams over this many bytes are dropped (leviculum#107), and how
    /// many were.
    mtu: Arc<AtomicUsize>,
    too_large: Arc<AtomicUsize>,
    /// Everything takes this long, one way,
    delay_ms: Arc<AtomicU64>,
    /// but datagrams under so many bytes (leviculum#133).
    delayed_from: Arc<AtomicUsize>,
    /// How many bytes a second each way carries (leviculum#133).
    rate: Arc<AtomicU64>,
    holes: Arc<Mutex<Vec<Hole>>>,
}

/// One end's socket, as the path knows it.
#[derive(Clone)]
struct Hole {
    end: &'static str,
    owner: SocketAddr,
    proxy: Arc<UdpSocket>,
    /// What this end sends is lost.
    mute: Arc<AtomicBool>,
}

impl Path {
    fn new() -> Self {
        Path {
            mtu: Arc::new(AtomicUsize::new(usize::MAX)),
            too_large: Arc::default(),
            delay_ms: Arc::default(),
            delayed_from: Arc::default(),
            rate: Arc::new(AtomicU64::new(u64::MAX)),
            holes: Arc::default(),
        }
    }

    fn hole(&self, owner: SocketAddr) -> Option<Hole> {
        let holes = self.holes.lock().unwrap();
        holes.iter().rev().find(|h| h.owner == owner).cloned()
    }

    async fn carry(self, to: Hole) {
        let mut buf = vec![0u8; 65_535];
        let mut free = tokio::time::Instant::now();
        while let Ok((len, from)) = to.proxy.recv_from(&mut buf).await {
            let Some(via) = self.hole(from) else {
                continue;
            };
            if len > self.mtu.load(Ordering::Relaxed) {
                self.too_large.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            if via.mute.load(Ordering::Relaxed) {
                continue;
            }
            let now = tokio::time::Instant::now();
            let rate = self.rate.load(Ordering::Relaxed);
            free = free.max(now) + Duration::from_micros(len as u64 * 1_000_000 / rate);
            let delay = match self.delayed_from.load(Ordering::Relaxed) {
                from if len < from => 0,
                _ => self.delay_ms.load(Ordering::Relaxed),
            };
            let at = free + Duration::from_millis(delay);
            if at <= now {
                let _ = via.proxy.send_to(&buf[..len], to.owner).await;
            } else {
                let (datagram, owner) = (buf[..len].to_vec(), to.owner);
                tokio::spawn(async move {
                    tokio::time::sleep_until(at).await;
                    let _ = via.proxy.send_to(&datagram, owner).await;
                });
            }
        }
    }

    /// The port of a facilitator that puts whoever asks it on the path as
    /// `end`.
    async fn facilitator(&self, end: &'static str) -> u16 {
        use leviculum_core::direct_link::wire;
        let facilitator = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let port = facilitator.local_addr().unwrap().port();
        let path = self.clone();
        tokio::spawn(async move {
            let mut buf = [0u8; 576];
            while let Ok((len, owner)) = facilitator.recv_from(&mut buf).await {
                let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) else {
                    continue;
                };
                let known = path.hole(owner);
                let hole = match known.filter(|h| !h.mute.load(Ordering::Relaxed)) {
                    Some(hole) => hole,
                    None => {
                        let hole = Hole {
                            end,
                            owner,
                            proxy: Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()),
                            mute: Arc::default(),
                        };
                        path.holes.lock().unwrap().push(hole.clone());
                        tokio::spawn(path.clone().carry(hole.clone()));
                        hole
                    }
                };
                let answer = wire::rnsp_response(&nonce, &hole.proxy.local_addr().unwrap());
                let _ = facilitator.send_to(&answer, owner).await;
            }
        });
        port
    }

    /// What `end` sends over the path it has now is lost from now on. The
    /// next punch, from another socket, makes another path.
    fn cut(&self, end: &str) {
        let holes = self.holes.lock().unwrap();
        for hole in holes.iter().filter(|h| h.end == end) {
            hole.mute.store(true, Ordering::Relaxed);
        }
    }
}

/// +ciris (leviculum#107): a facilitator of a [`Path`] that drops every
/// datagram over `path_mtu` bytes. Returns its port.
async fn narrow_path_facilitator(path_mtu: usize) -> u16 {
    let path = Path::new();
    path.mtu.store(path_mtu, Ordering::Relaxed);
    path.facilitator("either").await
}

/// Whether this host has a global IPv6 address. Each end then offers it as
/// a host candidate, which the punch may take straight past the proxies of
/// [`narrow_path_facilitator`].
fn has_global_ipv6() -> bool {
    let Ok(socket) = StdUdpSocket::bind("[::]:0") else {
        return false;
    };
    socket.connect("[2001:4860:4860::8888]:53").is_ok()
        && socket.local_addr().is_ok_and(|a| match a.ip() {
            std::net::IpAddr::V6(ip) => ip.segments()[0] & 0xe000 == 0x2000,
            std::net::IpAddr::V4(_) => false,
        })
}

/// +ciris (leviculum#107): upgrade a relayed link over a path that carries
/// `path_mtu`-byte datagrams, drop the relay, and check the link moved at
/// `expect` on both ends and carries a message of its full channel MDU each
/// way. `None` when the host's global IPv6 would bypass the narrow path.
async fn upgrade_over_a_narrow_path(path_mtu: usize, expect: u32) -> Option<()> {
    use leviculum_core::constants::CHANNEL_ENVELOPE_HEADER_SIZE;
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the narrow path");
        return None;
    }
    let (mut t, tcp_port, _) = transport_node().await;
    let facilitator = narrow_path_facilitator(path_mtu).await;
    let (_, mut a, mut b, link_id, handle, hash) =
        linked_through_relay(accepter(), Some((tcp_port, facilitator))).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    assert_eq!(b.node.link_negotiated_mtu(&link_id), Some(expect), "B");
    assert_eq!(a.node.link_negotiated_mtu(&link_id), Some(expect), "A");
    t.node.stop().await.ok();

    let mdu = b.node.link_mdu(&link_id).expect("B's link") - CHANNEL_ENVELOPE_HEADER_SIZE;
    assert_eq!(a.node.link_mdu(&link_id), b.node.link_mdu(&link_id));
    let past = handle.send(&vec![0x5A; mdu + 1]).await;
    assert!(
        matches!(
            past,
            Err(leviculum_std::Error::Send(
                leviculum_core::node::SendError::TooLarge
            ))
        ),
        "past the channel MDU: {past:?}"
    );
    let full = vec![0xA5u8; mdu];
    handle.send(&full).await.expect("send the full MDU");
    assert!(
        next_event(&mut a.rx, Duration::from_secs(8), |ev| matches!(
            ev,
            NodeEvent::MessageReceived { data, .. } if *data == full
        ))
        .await
        .is_some(),
        "B's full-MDU message reaches A over the {path_mtu}-byte path"
    );
    let back = vec![0x3Cu8; mdu];
    a.node
        .link_handle(&link_id)
        .send(&back)
        .await
        .expect("send back");
    assert!(
        next_event(&mut b.rx, Duration::from_secs(8), |ev| matches!(
            ev,
            NodeEvent::MessageReceived { data, .. } if *data == back
        ))
        .await
        .is_some(),
        "and A's reaches B"
    );
    Some(())
}

/// +ciris (leviculum#107): a link that moves onto a path the probe found
/// carrying 1280 runs at 1280 on both ends, and its largest frames cross.
/// Before, both ends lowered it to 1400 whatever the probe found, and
/// frames over 1280 bytes were silently lost while small ones passed.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_over_a_1280_path_moves_at_1280() {
    upgrade_over_a_narrow_path(1300, 1280).await;
}

/// +ciris (leviculum#107): a path that carries no probe step moves the link
/// at the base 500.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_over_a_path_under_every_probe_step_moves_at_500() {
    upgrade_over_a_narrow_path(1000, 500).await;
}

/// +ciris (leviculum#100): a fake RNSP server on `ip`, as any facilitator
/// answers; `None` where the host has no such loopback address (macOS has
/// only 127.0.0.1).
async fn rnsp_server(ip: &str) -> Option<(String, tokio::task::JoinHandle<()>)> {
    use leviculum_core::direct_link::wire;
    let socket = tokio::net::UdpSocket::bind(format!("{ip}:0")).await.ok()?;
    let addr = socket.local_addr().unwrap().to_string();
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 576];
        while let Ok((len, src)) = socket.recv_from(&mut buf).await {
            if let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) {
                let _ = socket
                    .send_to(&wire::rnsp_response(&nonce, &src), src)
                    .await;
            }
        }
    });
    Some((addr, task))
}

/// +ciris (leviculum#100): B probes a second server, at another address,
/// beside the relay's facilitator, from its session socket, and classifies
/// its NAT: on loopback both see the socket's own address, which is no host
/// candidate there (loopback is left out), so the verdict is
/// endpoint-independent. A, with no server of its own, probes only the
/// facilitator (its own, the relay's here) and stays unknown. Each side records the upgrade
/// beside its verdict, and B raised the change event before the upgrade's
/// own. Once the path is up, each side re-probes with its new direct-link
/// peer among the servers, and the peer answers from its direct socket.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_reports_the_nat_type_and_reprobes_its_new_peer() {
    use leviculum_core::direct_link::{DirectLinkOutcome, NatMapping, NatUnknown};
    let Some((second, _server)) = rnsp_server("127.0.0.2").await else {
        return;
    };
    let (_t, mut a, mut b, link_id, _handle, _hash) =
        linked_through_relay_with(accepter(), None, false, vec![second.clone()]).await;
    assert!(b.node.nat_report().is_none(), "nothing probed yet");
    b.node.propose_direct_link(&link_id).await.expect("propose");
    let mut changed = None;
    let up = next_event(&mut b.rx, Duration::from_secs(20), |ev| {
        if let NodeEvent::NatTypeChanged { previous, report } = ev {
            changed = Some((*previous, report.mapping));
        }
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(
        matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })),
        "{up:?}"
    );
    assert_eq!(changed, Some((None, NatMapping::EndpointIndependent)));
    let report = b.node.nat_report().expect("B's report");
    assert_eq!(report.mapping, NatMapping::EndpointIndependent);
    assert_eq!(report.probes.len(), 2);
    assert!(report.probes.iter().all(|p| p.mapped.is_some()));
    assert!(!report.servers_share_ip);
    assert!(report.at_unix_secs.is_some());

    let up = next_event(&mut a.rx, Duration::from_secs(20), |ev| {
        matches!(
            ev,
            NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
        )
    })
    .await;
    assert!(matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })));
    let session_report = a.node.nat_report().expect("A's report");
    assert_eq!(
        session_report.mapping,
        NatMapping::Unknown(NatUnknown::OneServer)
    );

    for (side, nat, proposed) in [
        (&b, NatMapping::EndpointIndependent, true),
        (&a, NatMapping::Unknown(NatUnknown::OneServer), false),
    ] {
        let outcomes = side.node.direct_link_outcomes();
        assert_eq!(outcomes.established, 1);
        let record = outcomes.recent.last().expect("a record");
        assert_eq!(record.outcome, DirectLinkOutcome::Established);
        assert_eq!(record.nat, Some(nat));
        assert_eq!(record.proposed, proposed);
        assert_eq!(record.link_id, link_id);
    }

    // The re-probe: A's new peer B is asked at its direct socket, and B
    // answers it (on loopback B is at A's own address, so the verdict stays
    // one server).
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    let reprobed = loop {
        if let Some(r) = a.node.nat_report() {
            if r.at_ms > session_report.at_ms {
                break Some(r);
            }
        }
        if tokio::time::Instant::now() > deadline {
            break None;
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
    }
    .expect("A re-probed with its new peer");
    // A's server is its own facilitator (a responder probes its own, CC
    // 5.4.6; here the relay's, which the test hands it), and then the peer.
    assert_eq!(reprobed.probes.len(), 2, "{:?}", reprobed.probes);
    assert!(
        reprobed.probes.iter().all(|p| p.mapped.is_some()),
        "the facilitator and the peer answered: {:?}",
        reprobed.probes
    );
}

/// +ciris (leviculum#100): a NAT probe outside any session, from the host's
/// call: one facilitator alone cannot classify, a second server at another
/// address can, and an unanswering second server is reported as such.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_host_probes_its_nat_type_on_demand() {
    use leviculum_core::direct_link::{NatMapping, NatUnknown};
    let Some((two, _two)) = rnsp_server("127.0.0.2").await else {
        return;
    };
    // port-handoff: a facilitator does not say which port it got
    let one = port_alloc::free_udp_port();
    let _server = start(ReticulumNodeBuilder::new().direct_link({
        let mut s = DirectLinkSettings::default();
        s.facilitator_port = Some(one);
        s
    }))
    .await;
    let silent = StdUdpSocket::bind("127.0.0.3:0").unwrap();
    let silent = silent.local_addr().unwrap().to_string();
    let prober = |extra: Vec<String>| {
        start(
            ReticulumNodeBuilder::new()
                .direct_link(proposer(one))
                .nat_probe_servers(extra),
        )
    };
    let alone = prober(Vec::new()).await;
    assert_eq!(
        alone.node.probe_nat().await.unwrap().mapping,
        NatMapping::Unknown(NatUnknown::OneServer)
    );
    let paired = prober(vec![two]).await;
    let report = paired.node.probe_nat().await.unwrap();
    assert_eq!(report.mapping, NatMapping::EndpointIndependent);
    assert_eq!(paired.node.nat_report(), Some(report));
    let half = prober(vec![silent]).await;
    let report = half.node.probe_nat().await.unwrap();
    assert_eq!(report.mapping, NatMapping::Unknown(NatUnknown::OneAnswered));
    // Nothing to probe: no facilitator, no server, no peer.
    let none = start(ReticulumNodeBuilder::new()).await;
    assert!(none.node.probe_nat().await.is_err());
}

/// +ciris (leviculum#79): a host that is asked about each link request is told of
/// one over the punched path that it is one, and the address of the peer the path
/// was punched to.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_rule_is_told_of_a_request_over_the_punched_path() {
    let (t, mut a, mut b, link_id, _handle, hash) = linked_through_relay(accepter(), None).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    let (tell, told) = std::sync::mpsc::channel();
    a.node.set_link_admission(Some(Box::new(move |request| {
        tell.send(*request).unwrap();
        leviculum_std::LinkDecision::Accept
    })));
    let (_born, born_id) = born_on_the_path(&mut a, &b).await;
    let request = told.try_recv().expect("asked");
    assert_eq!(request.link_id, *born_id.as_bytes());
    assert_eq!(
        Some(request.interface),
        a.node.direct_link_interface(&link_id)
    );
    assert!(request.direct);
    let from = request.remote_addr.expect("the peer's address");
    let mut relay = t.expect("the relay is ours").node;
    assert!(from.ip().is_loopback(), "{from}");
    assert!(!relay.tcp_listen_addrs().contains(&from), "the relay's");
    relay.stop().await.expect("stop relay");
}

/// Everything `rx` brings from here on.
fn listen(mut rx: EventReceiver) -> Arc<Mutex<Vec<NodeEvent>>> {
    let events: Arc<Mutex<Vec<NodeEvent>>> = Arc::default();
    let heard = Arc::clone(&events);
    tokio::spawn(async move {
        while let Some(event) = rx.recv().await {
            heard.lock().unwrap().push(event);
        }
    });
    events
}

/// Until `done`, or `window` is over: whether it was done.
async fn until(window: Duration, mut done: impl FnMut() -> bool) -> bool {
    let deadline = tokio::time::Instant::now() + window;
    while !done() {
        if tokio::time::Instant::now() >= deadline {
            return false;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    true
}

/// +ciris (leviculum#122): the path a link was moved onto stops carrying what
/// `mute` ends send, while both ends are talking. Both come back to the
/// relay, everything said is heard there, once and in order, and the next
/// upgrade works.
async fn a_link_outlives_the_path(mute: &[&str], delay_ms: u64) {
    let (_t, tcp_port, _) = transport_node().await;
    let path = Path::new();
    path.delay_ms.store(delay_ms, Ordering::Relaxed);
    let mut settings = accepter();
    settings.facilitator = Some(format!("127.0.0.1:{}", path.facilitator("a").await));
    let for_b = path.facilitator("b").await;
    let (_, mut a, mut b, link_id, handle, hash) =
        linked_through_relay(settings, Some((tcp_port, for_b))).await;
    let proposed = tokio::time::Instant::now();
    upgrade(&mut a, &mut b, &link_id, &hash).await;

    let case = format!("{mute:?} mute, {delay_ms} ms");
    let ends = [
        (listen(a.rx), a.node.link_handle(&link_id)),
        (listen(b.rx), handle),
    ];
    let events = ends.each_ref().map(|(events, _)| Arc::clone(events));
    let count = |end: usize, wanted: fn(&NodeEvent) -> bool| {
        let events = events[end].lock().unwrap();
        events.iter().filter(|ev| wanted(ev)).count()
    };
    let lost = |ev: &NodeEvent| matches!(ev, NodeEvent::DirectLinkLost { .. });
    let up = |ev: &NodeEvent| matches!(ev, NodeEvent::DirectLinkEstablished { .. });

    // Both ends talk, before, during and after.
    let stop = Arc::new(AtomicBool::new(false));
    let talk = ends.map(|(_, handle)| {
        let stop = Arc::clone(&stop);
        tokio::spawn(async move {
            let mut said = 0u32;
            while !stop.load(Ordering::Relaxed) {
                handle.send(&said.to_be_bytes()).await?;
                said += 1;
                tokio::time::sleep(Duration::from_millis(150)).await;
            }
            Ok::<u32, leviculum_std::Error>(said)
        })
    });
    tokio::time::sleep(Duration::from_secs(2)).await;
    for end in mute {
        path.cut(end);
    }
    let back = until(Duration::from_secs(25), || {
        count(0, lost) > 0 && count(1, lost) > 0
    })
    .await;
    tokio::time::sleep(Duration::from_secs(2)).await;
    stop.store(true, Ordering::Relaxed);
    let [by_a, by_b] = talk;
    let said = [
        by_a.await
            .unwrap()
            .unwrap_or_else(|e| panic!("{case}: A's link: {e}")),
        by_b.await
            .unwrap()
            .unwrap_or_else(|e| panic!("{case}: B's link: {e}")),
    ];
    assert!(back, "{case}: both ends leave the dead path");
    assert_eq!(a.node.direct_link_interface(&link_id), None, "{case}");
    assert_eq!(b.node.direct_link_interface(&link_id), None, "{case}");
    let heard = |end: usize| -> Vec<u32> {
        let events = events[end].lock().unwrap();
        let messages = events.iter().filter_map(|ev| match ev {
            NodeEvent::MessageReceived { data, .. } => data.as_slice().try_into().ok(),
            _ => None,
        });
        messages.map(u32::from_be_bytes).collect()
    };
    let all = [(0..said[1]).collect::<Vec<u32>>(), (0..said[0]).collect()];
    until(Duration::from_secs(15), || {
        heard(0).len() >= all[0].len() && heard(1).len() >= all[1].len()
    })
    .await;
    assert_eq!(heard(0), all[0], "{case}: what B said");
    assert_eq!(heard(1), all[1], "{case}: what A said");

    // The next upgrade, once the first one's cooldown is over.
    tokio::time::sleep_until(proposed + Duration::from_secs(61)).await;
    b.node
        .propose_direct_link(&link_id)
        .await
        .unwrap_or_else(|e| panic!("{case}: the next proposal: {e}"));
    let again = until(Duration::from_secs(20), || {
        count(0, up) > 0 && count(1, up) > 0
    })
    .await;
    assert!(again, "{case}: the next upgrade");
    b.node
        .link_handle(&link_id)
        .send(b"over the new path")
        .await
        .unwrap();
    let new = |ev: &NodeEvent| matches!(ev, NodeEvent::MessageReceived { data, .. } if data == b"over the new path");
    assert!(
        until(Duration::from_secs(5), || count(0, new) > 0).await,
        "{case}"
    );
    let closed = |ev: &NodeEvent| matches!(ev, NodeEvent::LinkClosed { .. });
    assert_eq!((count(0, closed), count(1, closed)), (0, 0), "{case}");
}

/// +ciris (leviculum#122): see [`a_link_outlives_the_path`]. At once, since
/// each waits out the minute between two proposals.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_link_outlives_its_direct_path_and_takes_the_next_one() {
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the path");
        return;
    }
    tokio::join!(
        a_link_outlives_the_path(&["a", "b"], 0),
        a_link_outlives_the_path(&["a"], 0),
        a_link_outlives_the_path(&["b"], 100),
    );
}

/// +ciris (leviculum#133): the path is `during` the punch what makes the link
/// move at 500: a full datagram does not come through, or its answer comes after
/// the probe gave up. On the path as it is `after`, the link is at `expect`
/// `within` so many seconds.
async fn the_mtu_comes_to(
    expect: u32,
    within: u64,
    case: &str,
    during: impl Fn(&Path),
    after: impl Fn(&Path),
) {
    let (_t, tcp_port, _) = transport_node().await;
    let path = Path::new();
    during(&path);
    let facilitator = path.facilitator("either").await;
    let (_, mut a, mut b, link_id, _handle, hash) =
        linked_through_relay(accepter(), Some((tcp_port, facilitator))).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    let mtus = || [&a.node, &b.node].map(|node| node.link_negotiated_mtu(&link_id));
    assert_eq!(mtus(), [Some(500); 2], "{case}: not known at the move");
    after(&path);
    let asked = path.too_large.load(Ordering::Relaxed) + 2 * 3;
    let window = Duration::from_secs(within);
    if expect == 500 {
        let all = || path.too_large.load(Ordering::Relaxed) >= asked;
        assert!(until(window, all).await, "{case}: asked for each size");
    } else {
        until(window, || mtus() == [Some(expect); 2]).await;
    }
    assert_eq!(mtus(), [Some(expect); 2], "{case}");
    let full = vec![0x5Au8; expect as usize - 100];
    b.node
        .link_handle(&link_id)
        .send(&full)
        .await
        .expect("send");
    a.node
        .link_handle(&link_id)
        .send(&full)
        .await
        .expect("send");
    for side in [&mut a, &mut b] {
        let whole =
            |ev: &NodeEvent| matches!(ev, NodeEvent::MessageReceived { data, .. } if *data == full);
        assert!(
            next_event(&mut side.rx, Duration::from_secs(8), whole)
                .await
                .is_some(),
            "{case}: a message of that size arrives"
        );
    }
    assert!(b.node.direct_link_interface(&link_id).is_some(), "{case}");
}

/// +ciris (leviculum#133): see [`the_mtu_comes_to`].
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn a_path_whose_size_was_not_known_is_asked_again() {
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the path");
        return;
    }
    tokio::join!(
        the_mtu_comes_to(
            1400,
            20,
            "lost at first",
            |path| path.mtu.store(1000, Ordering::Relaxed),
            |path| path.mtu.store(usize::MAX, Ordering::Relaxed),
        ),
        the_mtu_comes_to(
            1400,
            // Before the path is asked again.
            4,
            "answered late",
            |path| {
                path.delayed_from.store(1000, Ordering::Relaxed);
                path.delay_ms.store(3_300, Ordering::Relaxed);
            },
            |path| path.delay_ms.store(0, Ordering::Relaxed),
        ),
        the_mtu_comes_to(
            500,
            20,
            "never carried",
            |path| path.mtu.store(1000, Ordering::Relaxed),
            |_| {},
        ),
    );
}

/// +ciris (leviculum#133): the line of the report, 200 kbit/s and 600 ms there
/// and back: the link moves at 1400 at both ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn an_upgrade_over_a_slow_line_moves_at_1400() {
    if has_global_ipv6() {
        eprintln!("skipped: a global IPv6 host candidate would bypass the path");
        return;
    }
    let (_t, tcp_port, _) = transport_node().await;
    let path = Path::new();
    path.rate.store(25_000, Ordering::Relaxed);
    path.delay_ms.store(300, Ordering::Relaxed);
    let facilitator = path.facilitator("either").await;
    let (_, mut a, mut b, link_id, _handle, hash) =
        linked_through_relay(accepter(), Some((tcp_port, facilitator))).await;
    upgrade(&mut a, &mut b, &link_id, &hash).await;
    assert_eq!(b.node.link_negotiated_mtu(&link_id), Some(1400), "B");
    assert_eq!(a.node.link_negotiated_mtu(&link_id), Some(1400), "A");
}
