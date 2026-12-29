//! Somebody floods a node and is blocked for it, and whoever has a call with the
//! node keeps it (+ciris, leviculum#48).
//!
//! Real nodes and real sockets. To Linux all of 127.0.0.0/8 is this machine, so
//! everybody here can have an address of their own.
#![cfg(all(target_os = "linux", feature = "websocket"))]

use std::io;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::os::fd::BorrowedFd;
use std::sync::Arc;
use std::time::Duration;

use futures::{SinkExt, StreamExt};
use leviculum_core::framing::hdlc::append_frame;
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::config::InterfaceConfig;
use leviculum_std::driver::ReticulumNodeBuilder;
use leviculum_std::{BlockedAddress, NodeEvent, PeerLimits};
use rand_core::{OsRng, RngCore};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpSocket, TcpStream};
use tokio::time::timeout;
use tokio_tungstenite::tungstenite::Message;
use tokio_tungstenite::WebSocketStream;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

use pairs::{join, start, TestNode};

const STRANGER: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 2));
const FRIEND: IpAddr = IpAddr::V4(Ipv4Addr::new(127, 0, 0, 3));

const SOON: Duration = Duration::from_secs(10);

/// The kinds of server.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Tcp,
    WebSocket,
}

const KINDS: [Kind; 2] = [Kind::Tcp, Kind::WebSocket];

/// A connection to a node that says whatever it is told to.
enum Line {
    Tcp(TcpStream),
    WebSocket(Box<WebSocketStream<TcpStream>>),
}

impl Line {
    async fn dial(node: &TestNode, kind: Kind, from: IpAddr) -> io::Result<Line> {
        let to = match kind {
            Kind::Tcp => node.node.tcp_listen_addrs(),
            Kind::WebSocket => node.node.websocket_listen_addrs(),
        };
        let socket = TcpSocket::new_v4()?;
        socket.bind(SocketAddr::new(from, 0))?;
        let stream = socket.connect(to[0]).await?;
        if kind == Kind::Tcp {
            return Ok(Line::Tcp(stream));
        }
        let url = format!("ws://{}/", to[0]);
        let shaken = tokio_tungstenite::client_async(url, stream).await;
        let (line, _) = shaken.map_err(io::Error::other)?;
        Ok(Line::WebSocket(Box::new(line)))
    }

    /// As far as the node takes it.
    async fn says(&mut self, packets: &[Vec<u8>]) {
        for some in packets.chunks(64) {
            let said = match self {
                Line::Tcp(line) => {
                    let mut frames = Vec::new();
                    some.iter().for_each(|p| append_frame(p, &mut frames));
                    line.write_all(&frames).await.is_ok()
                }
                Line::WebSocket(line) => {
                    let mut said = true;
                    for packet in some {
                        let message = Message::Binary(packet.clone().into());
                        said &= line.feed(message).await.is_ok();
                    }
                    said && line.flush().await.is_ok()
                }
            };
            if !said {
                return;
            }
        }
    }

    /// Whether the node hangs up in this time.
    async fn ends(&mut self, within: Duration) -> bool {
        let end = async {
            match self {
                Line::Tcp(line) => {
                    let mut heard = [0; 4_096];
                    while matches!(line.read(&mut heard).await, Ok(1..)) {}
                }
                Line::WebSocket(line) => while matches!(line.next().await, Some(Ok(_))) {},
            }
        };
        timeout(within, end).await.is_ok()
    }
}

/// Whether a server of the node lets somebody in and keeps them.
async fn lets_in(node: &TestNode, kind: Kind, from: IpAddr) -> bool {
    match Line::dial(node, kind, from).await {
        Ok(mut line) => !line.ends(Duration::from_millis(300)).await,
        Err(_) => false,
    }
}

/// What a node with a server of each kind is made of, each server taking as many
/// connections from one address as `places` says.
fn servers(limits: PeerLimits, places: Option<usize>) -> ReticulumNodeBuilder {
    let server = |kind: &str| InterfaceConfig {
        name: format!("{kind} server"),
        interface_type: format!("{kind}ServerInterface"),
        listen_ip: Some("127.0.0.1".to_string()),
        listen_port: Some(0),
        max_connections_per_source: places,
        ..Default::default()
    };
    ReticulumNodeBuilder::new()
        .enable_transport(true)
        .peer_limits(limits)
        .add_interface_config(server("TCP"))
        .add_interface_config(server("WebSocket"))
}

/// The same, running. 16 connections from one address unless `places` says so.
async fn node(limits: PeerLimits, places: Option<usize>) -> TestNode {
    start(servers(limits, places)).await
}

/// Here every address stands for one neighbour.
fn limits() -> PeerLimits {
    PeerLimits::new().private_addresses(true)
}

/// Somebody else's node, connected from an address of its own.
async fn friend_of(node: &TestNode) -> TestNode {
    let from = SocketAddr::new(FRIEND, 0).into();
    let bind = move |fd| {
        // SAFETY: the driver lends the socket for this call.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        socket2::SockRef::from(&fd).bind(&from).expect("bind");
    };
    let friend = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .outbound_socket_hook(Arc::new(bind))
        .add_tcp_client(node.node.tcp_listen_addrs()[0]);
    let friend = start(friend).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    friend
}

/// Packets that are none but for the first two bytes, each different.
fn packets(how_many: usize, flags: u8, hops: u8) -> Vec<Vec<u8>> {
    let one = |_| {
        let mut packet = vec![0; 200];
        OsRng.fill_bytes(&mut packet);
        packet[..2].copy_from_slice(&[flags, hops]);
        // The context, after the destination.
        packet[18] = 0;
        packet
    };
    (0..how_many).map(one).collect()
}

const ANNOUNCE: u8 = 0x01;
const LINK_REQUEST: u8 = 0x02;
const WITH_A_CODE: u8 = 0x80;

fn blocked(event: &NodeEvent) -> Option<(IpAddr, &'static str, u64)> {
    match event {
        NodeEvent::PeerBlocked {
            address,
            reason,
            seconds,
        } => Some((*address, reason, *seconds)),
        _ => None,
    }
}

/// Everything there is to it, at each kind of server: the stranger announces
/// what nobody signed, is sent away and let in nowhere until the host says so,
/// and the friend's call with the node goes on all the while.
#[tokio::test(flavor = "multi_thread")]
async fn who_forges_is_blocked_and_a_call_beside_it_goes_on() {
    for kind in KINDS {
        let mut node = node(limits(), None).await;
        let mut friend = friend_of(&node).await;
        let (link, _) = join(&node, &mut friend).await;

        let call = tokio::spawn(async move {
            let mut each = tokio::time::interval(Duration::from_millis(5));
            for n in 0..400u32 {
                each.tick().await;
                link.send_unordered(&n.to_le_bytes()).await.expect("send");
            }
            link
        });
        let mut stranger = Line::dial(&node, kind, STRANGER).await.expect("connect");
        stranger.says(&packets(120, ANNOUNCE, 0)).await;

        let (mut heard, mut told) = (Vec::new(), Vec::new());
        let last = node.next(SOON, |event| {
            told.extend(blocked(event));
            let NodeEvent::LinkDatagramReceived { data, .. } = event else {
                return false;
            };
            heard.push(u32::from_le_bytes(data[..].try_into().unwrap()));
            heard.len() == 400
        });
        assert!(last.await.is_some(), "{kind:?}: {} of 400", heard.len());
        assert_eq!(heard, Vec::from_iter(0..400), "{kind:?}");
        assert_eq!(told, [(STRANGER, "forged", 600)], "{kind:?}");

        assert!(stranger.ends(SOON).await, "{kind:?}");
        let [BlockedAddress {
            address,
            remaining: Some(remaining),
            by_host: false,
            ..
        }] = node.node.blocked_addresses()[..]
        else {
            panic!("{kind:?}: {:?}", node.node.blocked_addresses());
        };
        assert_eq!(address, STRANGER);
        assert!(remaining > Duration::from_secs(580), "{remaining:?}");
        for other in KINDS {
            assert!(!lets_in(&node, other, STRANGER).await, "{kind:?}");
            assert!(lets_in(&node, other, FRIEND).await, "{kind:?}");
        }
        assert!(node.node.unblock_address(STRANGER));
        assert!(!node.node.unblock_address(STRANGER));
        assert!(lets_in(&node, kind, STRANGER).await, "{kind:?}");
        let _link = call.await.expect("the call");
    }
}

/// An honest neighbour passes on what others sent. If that is forged, or far too
/// much, nobody is blocked.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_blocked_for_what_others_sent_through_them() {
    let node = node(limits().key_work(10), None).await;
    for kind in KINDS {
        let mut neighbour = Line::dial(&node, kind, STRANGER).await.expect("connect");
        neighbour.says(&packets(3_000, ANNOUNCE, 1)).await;
        assert!(!neighbour.ends(Duration::from_secs(2)).await, "{kind:?}");
        assert!(lets_in(&node, kind, STRANGER).await, "{kind:?}");
    }
    assert!(node.node.blocked_addresses().is_empty());
}

/// Far more than allowed, over several connections at once. Each costs a tenth
/// of what the node bears, so the tenth is too much, and all of them have to go.
#[tokio::test(flavor = "multi_thread")]
async fn who_sends_far_too_much_is_blocked() {
    for kind in KINDS {
        let mut node = node(limits().key_work(20), None).await;
        let mut lines = Vec::new();
        for _ in 0..12 {
            lines.push(Line::dial(&node, kind, STRANGER).await.expect("connect"));
        }
        for line in &mut lines {
            line.says(&packets(500, LINK_REQUEST, 0)).await;
        }
        let event = node.next(SOON, |event| blocked(event).is_some()).await;
        let told = event.as_ref().and_then(blocked);
        assert_eq!(told, Some((STRANGER, "flood", 600)), "{kind:?}");
        // Who is left hears of it when they go on.
        for line in &mut lines {
            line.says(&packets(500, LINK_REQUEST, 0)).await;
            assert!(line.ends(SOON).await, "{kind:?}");
        }
        assert!(!lets_in(&node, kind, STRANGER).await, "{kind:?}");
    }
}

/// On this machine and inside a network nobody is blocked if the host does not
/// say so. What is above the limit is dropped and counted all the same, and a
/// flood is not even read.
#[tokio::test(flavor = "multi_thread")]
async fn what_is_too_much_is_dropped_and_counted() {
    for kind in KINDS {
        let node = node(PeerLimits::new().key_work(100), None).await;
        let mut stranger = Line::dial(&node, kind, STRANGER).await.expect("connect");
        stranger.says(&packets(900, LINK_REQUEST, 0)).await;
        let refused = || -> u64 {
            let stats = node.node.interface_stats();
            stats.iter().map(|on| on.refused_packets).sum()
        };
        let deadline = tokio::time::Instant::now() + SOON;
        while refused() < 780 && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        // A hundred at once, and what the time it took is worth.
        assert!((780..=800).contains(&refused()), "{kind:?}: {}", refused());

        // The rest of a flood, and what comes behind it a second later.
        stranger.says(&packets(400, LINK_REQUEST, 0)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        let before = refused();
        stranger.says(&packets(400, LINK_REQUEST, 0)).await;
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert_eq!(refused(), before, "{kind:?}: it is read");
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        assert!(refused() > before, "{kind:?}: it is never read");
        assert!(!stranger.ends(Duration::from_millis(100)).await, "{kind:?}");
        assert!(node.node.blocked_addresses().is_empty());
    }
}

/// Another access code is of no use here, but it may be a mistake: the neighbour
/// is sent away, and may come again with the right one.
#[tokio::test(flavor = "multi_thread")]
async fn another_access_code_ends_the_connection_only() {
    let coded = |kind: &str| InterfaceConfig {
        name: format!("{kind} server"),
        interface_type: format!("{kind}ServerInterface"),
        listen_ip: Some("127.0.0.1".to_string()),
        listen_port: Some(0),
        networkname: Some("limits".to_string()),
        passphrase: Some("an access code".to_string()),
        ifac_size: Some(16),
        ..Default::default()
    };
    let node = ReticulumNodeBuilder::new()
        .peer_limits(limits())
        .add_interface_config(coded("TCP"))
        .add_interface_config(coded("WebSocket"));
    let mut node = start(node).await;
    for kind in KINDS {
        let mut neighbour = Line::dial(&node, kind, STRANGER).await.expect("connect");
        neighbour.says(&packets(90, WITH_A_CODE, 0)).await;
        assert!(!neighbour.ends(Duration::from_millis(500)).await);
        neighbour.says(&packets(30, WITH_A_CODE, 0)).await;
        assert!(neighbour.ends(SOON).await, "{kind:?}");
        assert!(lets_in(&node, kind, STRANGER).await, "{kind:?}");
    }
    assert!(node.node.blocked_addresses().is_empty());
    let told = node.next(Duration::from_millis(100), |event| blocked(event).is_some());
    assert!(told.await.is_none());
}

/// To connect all the time: four times what an address may hold, in sixteen
/// seconds.
#[tokio::test(flavor = "multi_thread")]
async fn who_connects_all_the_time_is_let_in_no_more() {
    let node = node(limits(), Some(2)).await;
    for kind in KINDS {
        for n in 0..8 {
            let line = Line::dial(&node, kind, STRANGER).await;
            let mut line = line.unwrap_or_else(|e| panic!("{kind:?} number {n}: {e}"));
            assert!(!line.ends(Duration::from_millis(50)).await);
            drop(line);
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert!(!lets_in(&node, kind, STRANGER).await, "{kind:?}");
        assert!(lets_in(&node, kind, FRIEND).await, "{kind:?}");
    }
    assert!(node.node.blocked_addresses().is_empty());
}

/// A host says once how many may come from one address. A server with a number of
/// its own keeps to that.
#[tokio::test(flavor = "multi_thread")]
async fn one_number_is_for_every_server() {
    for (own, most) in [(None, 3), (Some(2), 2)] {
        let node = servers(limits(), own).max_connections_per_source(3);
        let node = start(node).await;
        for kind in KINDS {
            let mut lines = Vec::new();
            for n in 0..most {
                let line = Line::dial(&node, kind, STRANGER).await;
                let mut line = line.unwrap_or_else(|e| panic!("{kind:?} number {n}: {e}"));
                assert!(!line.ends(Duration::from_millis(50)).await);
                lines.push(line);
            }
            assert!(!lets_in(&node, kind, STRANGER).await, "{kind:?}, {most}");
            assert!(lets_in(&node, kind, FRIEND).await, "{kind:?}");
        }
    }
}

/// What the host says of an address holds at every server and for whoever is
/// there, for as long as it says.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_blocks_an_address() {
    let mut node = node(PeerLimits::new(), None).await;
    let mut lines = Vec::new();
    for from in [STRANGER, FRIEND] {
        for kind in KINDS {
            lines.push(Line::dial(&node, kind, from).await.expect("connect"));
        }
    }
    tokio::time::sleep(Duration::from_millis(100)).await;
    node.node.block_address(STRANGER, None);
    for (n, line) in lines.iter_mut().enumerate() {
        let within = [SOON, Duration::from_millis(200)][n / 2];
        assert_eq!(line.ends(within).await, n < 2, "line {n}");
    }
    for kind in KINDS {
        assert!(!lets_in(&node, kind, STRANGER).await, "{kind:?}");
        assert!(lets_in(&node, kind, FRIEND).await, "{kind:?}");
    }
    let blocked_now = node.node.blocked_addresses();
    let [ref one] = blocked_now[..] else {
        panic!("{blocked_now:?}");
    };
    assert_eq!(
        (one.address, one.remaining, one.by_host),
        (STRANGER, None, true)
    );

    // The newest word counts, and this one passes.
    let a_while = Duration::from_millis(1_500);
    node.node.block_address(STRANGER, Some(a_while));
    assert!(!lets_in(&node, Kind::Tcp, STRANGER).await);
    tokio::time::sleep(a_while).await;
    assert!(lets_in(&node, Kind::Tcp, STRANGER).await);
    assert!(node.node.blocked_addresses().is_empty());
    assert!(!node.node.unblock_address(STRANGER));
    // It knows that already.
    let told = node.next(Duration::from_millis(100), |event| blocked(event).is_some());
    assert!(told.await.is_none());
}

/// A friend shares an address with somebody who forges, and cannot come back. The
/// host knows the friend by their link and says so. Then the address is blocked no
/// more, whatever else comes from there, until the host takes that back.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_lets_in_whom_it_knows() {
    let mut node = node(limits(), None).await;
    let mut friend = friend_of(&node).await;
    let (mut link, _) = join(&node, &mut friend).await;
    let forge = async |kind| {
        let mut line = Line::dial(&node, kind, FRIEND).await.expect("connect");
        line.says(&packets(300, ANNOUNCE, 0)).await;
        line
    };
    let mut line = forge(Kind::Tcp).await;
    assert!(line.ends(SOON).await);
    for kind in KINDS {
        assert!(!lets_in(&node, kind, FRIEND).await, "{kind:?}");
    }

    assert!(node.node.vouch_for_link(link.link_id(), None));
    assert_eq!(node.node.vouched_addresses(), [(FRIEND, None)]);
    assert!(node.node.blocked_addresses().is_empty());
    for kind in KINDS {
        let mut line = forge(kind).await;
        assert!(!line.ends(Duration::from_secs(1)).await, "{kind:?}");
        assert!(lets_in(&node, kind, FRIEND).await, "{kind:?}");
    }

    assert!(node.node.unvouch_for_address(FRIEND));
    assert!(node.node.vouched_addresses().is_empty());
    let mut line = forge(Kind::WebSocket).await;
    assert!(line.ends(SOON).await);
    assert!(!lets_in(&node, Kind::Tcp, FRIEND).await);

    link.close().await.expect("close");
    let closed = |event: &NodeEvent| matches!(event, NodeEvent::LinkClosed { .. });
    assert!(node.next(SOON, closed).await.is_some());
    assert!(!node.node.vouch_for_link(link.link_id(), None), "gone");
    assert!(node.node.vouched_addresses().is_empty());
}

/// Behind a proxy all have its address, and behind a gateway with a private one many
/// may. To vouch for somebody there would be to vouch for all of them.
#[tokio::test(flavor = "multi_thread")]
async fn nobody_is_vouched_for_by_an_address_of_many() {
    let behind_a_proxy = (limits(), Some(0));
    for (limits, places) in [behind_a_proxy, (PeerLimits::new(), None)] {
        let node = node(limits, places).await;
        let mut friend = friend_of(&node).await;
        let (link, _) = join(&node, &mut friend).await;
        assert!(!node.node.vouch_for_link(link.link_id(), None));
        assert!(node.node.vouched_addresses().is_empty());
    }
}

/// An identity that is blocked is not heard of, and its destinations cannot be
/// reached.
#[tokio::test(flavor = "multi_thread")]
async fn a_host_blocks_an_identity() {
    let mut node = node(PeerLimits::new(), None).await;
    let friend = friend_of(&node).await;
    let identity = Identity::generate(&mut OsRng);
    let who = *identity.hash();
    let (way, kind) = (Direction::In, DestinationType::Single);
    let dest = Destination::new(Some(identity), way, kind, "limits", &["friend"]).unwrap();
    let dest_hash = *dest.hash();
    friend.node.register_destination(dest);
    async fn is_heard(
        node: &mut TestNode,
        friend: &TestNode,
        dest: &leviculum_core::DestinationHash,
    ) -> bool {
        friend
            .node
            .announce_destination(dest, None)
            .await
            .expect("announce");
        let heard = node.next(Duration::from_secs(2), |event| {
            matches!(event, NodeEvent::AnnounceReceived { announce, .. }
                if *announce.destination_hash() == *dest.as_bytes())
        });
        heard.await.is_some()
    }
    assert!(is_heard(&mut node, &friend, &dest_hash).await);
    assert!(node.node.has_path(&dest_hash));

    node.node.block_identity(who, None);
    assert!(!node.node.has_path(&dest_hash));
    assert!(!is_heard(&mut node, &friend, &dest_hash).await);
    assert_eq!(node.node.blocked_identities(), [who]);

    assert!(node.node.unblock_identity(&who));
    assert!(!node.node.unblock_identity(&who));
    assert!(is_heard(&mut node, &friend, &dest_hash).await);
    assert!(node.node.has_path(&dest_hash));

    node.node.block_identity(who, Some(Duration::MAX));
    assert_eq!(node.node.blocked_identities(), [who]);
}
