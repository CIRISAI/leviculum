//! Two nodes with a link between them, over each kind of path a link takes
//! (+ciris).
//!
//! Included by `#[path]` beside `port_alloc` and `ports`, which it needs at
//! the crate root. Real nodes, real sockets, loopback.

use std::net::SocketAddr;
use std::time::Duration;

use leviculum_core::direct_link::ProbeProtocol;
use leviculum_core::node::DirectLinkPolicy;
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity, LinkId};
use leviculum_std::bulk::BulkReader;
use leviculum_std::config::InterfaceConfig;
use leviculum_std::direct_link::DirectLinkSettings;
use leviculum_std::driver::{LinkHandle, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{EventReceiver, NodeEvent};
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc::{unbounded_channel, UnboundedSender};

use crate::ports::{bound_tcp_addr, LOOPBACK_ANY_PORT};

pub struct TestNode {
    pub node: ReticulumNode,
    pub rx: EventReceiver,
    /// Last, so it is removed after the node is dropped.
    _storage: tempfile::TempDir,
}

/// How long anything between them may take before it is taken for stuck.
pub const LIMIT: Duration = Duration::from_secs(60);

pub async fn within<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, work)
        .await
        .unwrap_or_else(|_| panic!("{what}: not done after {LIMIT:?}"))
}

/// All that a stream brings.
pub async fn whole(stream: BulkReader) -> Vec<u8> {
    let all = stream.read_all(usize::MAX).await;
    all.expect("the whole stream").expect("no limit")
}

/// The kinds of path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Path {
    /// b dials a's TCP server.
    Tcp,
    /// The same with an access code on the interface: every packet passes
    /// through the node to get it on or off.
    Coded,
    /// Each sends to the other's UDP interface.
    Udp,
    /// b dials a's WebSocket server.
    WebSocket,
    /// The same with an access code on the interface.
    CodedWebSocket,
    /// Both dial a transport node.
    Relayed,
    /// Over the transport node until a punch, then between their own UDP
    /// sockets.
    Direct,
}

/// One link between two nodes, and what keeps it up.
pub struct Pair {
    /// Was asked for the link.
    pub a: TestNode,
    /// Asked for it.
    pub b: TestNode,
    pub link: LinkId,
    pub handle: LinkHandle,
    pub relay: Option<TestNode>,
    pub dest: DestinationHash,
}

pub async fn start(builder: ReticulumNodeBuilder) -> TestNode {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut node = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build node");
    node.start().await.expect("start node");
    let rx = node.take_event_receiver().expect("event rx");
    TestNode {
        node,
        rx,
        _storage: storage,
    }
}

impl TestNode {
    pub async fn next(
        &mut self,
        window: Duration,
        mut pred: impl FnMut(&NodeEvent) -> bool,
    ) -> Option<NodeEvent> {
        let deadline = tokio::time::Instant::now() + window;
        loop {
            match tokio::time::timeout_at(deadline, self.rx.recv()).await {
                Ok(Some(ev)) if pred(&ev) => return Some(ev),
                Ok(Some(_)) => {}
                Ok(None) | Err(_) => return None,
            }
        }
    }

    fn addr(&self) -> SocketAddr {
        bound_tcp_addr(&self.node.tcp_listen_addrs())
    }

    /// The node, its events, and what has to outlive the node.
    pub fn split(self) -> (ReticulumNode, EventReceiver, tempfile::TempDir) {
        (self.node, self.rx, self._storage)
    }
}

impl Pair {
    pub async fn new(path: Path) -> Pair {
        Self::with(path, |builder| builder).await
    }

    /// [`Self::new`], with `extra` applied to both ends.
    pub async fn with(
        path: Path,
        extra: impl Fn(ReticulumNodeBuilder) -> ReticulumNodeBuilder,
    ) -> Pair {
        let end = || extra(ReticulumNodeBuilder::new().enable_transport(false));
        let (a, b, relay) = match path {
            Path::Tcp => {
                let a = start(end().add_tcp_server(LOOPBACK_ANY_PORT)).await;
                let b = start(end().add_tcp_client(a.addr())).await;
                (a, b, None)
            }
            Path::Coded => {
                let code = (Some("pairs"), "an access code", 16);
                let a = start(end().add_tcp_server_ifac(LOOPBACK_ANY_PORT, code.0, code.1, code.2));
                let a = a.await;
                let b = start(end().add_tcp_client_ifac(a.addr(), code.0, code.1, code.2)).await;
                (a, b, None)
            }
            Path::Udp => {
                // port-handoff: each is told where the other one is before
                // either of them is there.
                let port = || crate::port_alloc::try_free_udp_port().expect("a free UDP port");
                let [at_a, at_b] = [(); 2].map(|()| SocketAddr::from(([127, 0, 0, 1], port())));
                let a = start(end().add_udp_interface(at_a, at_b)).await;
                let b = start(end().add_udp_interface(at_b, at_a)).await;
                (a, b, None)
            }
            Path::WebSocket => {
                let a = start(end().add_websocket_server(LOOPBACK_ANY_PORT)).await;
                let url = format!("ws://{}/", a.node.websocket_listen_addrs()[0]);
                let b = start(end().add_websocket_interface(url)).await;
                (a, b, None)
            }
            Path::CodedWebSocket => {
                let coded = |kind: &str| InterfaceConfig {
                    name: "pairs".to_string(),
                    interface_type: format!("WebSocket{kind}Interface"),
                    networkname: Some("pairs".to_string()),
                    passphrase: Some("an access code".to_string()),
                    ifac_size: Some(16),
                    ..Default::default()
                };
                let a = start(end().add_interface_config(InterfaceConfig {
                    listen_ip: Some("127.0.0.1".to_string()),
                    listen_port: Some(0),
                    ..coded("Server")
                }))
                .await;
                let to = a.node.websocket_listen_addrs()[0];
                let b = start(end().add_interface_config(InterfaceConfig {
                    target_host: Some(to.ip().to_string()),
                    target_port: Some(to.port()),
                    ..coded("Client")
                }))
                .await;
                (a, b, None)
            }
            Path::Relayed | Path::Direct => {
                // port-handoff: the leaves are told the facilitator's UDP port
                // before anything could report it back.
                let facilitator = crate::port_alloc::try_free_udp_port().expect("a free UDP port");
                let mut meets = DirectLinkSettings::default();
                meets.facilitator_port = Some(facilitator);
                let relay = start(
                    ReticulumNodeBuilder::new()
                        .enable_transport(true)
                        .add_tcp_server(LOOPBACK_ANY_PORT)
                        .direct_link(meets),
                )
                .await;
                let leaf = |policy: Option<DirectLinkPolicy>| {
                    let mut s = DirectLinkSettings::default();
                    s.facilitator = Some(format!("127.0.0.1:{facilitator}"));
                    s.protocol = ProbeProtocol::Rnsp;
                    if let Some(policy) = policy {
                        s.policy = policy;
                    }
                    start(end().add_tcp_client(relay.addr()).direct_link(s))
                };
                let a = leaf(Some(DirectLinkPolicy::AcceptAll)).await;
                let b = leaf(None).await;
                (a, b, Some(relay))
            }
        };
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut pair = Self::link(a, b, relay).await;
        if path == Path::Direct {
            pair.punch().await;
        }
        pair
    }

    /// A pair over TCP with somebody on the way: what is given to them they
    /// say to `a` in `b`'s place.
    pub async fn with_someone_between() -> (Pair, UnboundedSender<Vec<u8>>) {
        let end = || ReticulumNodeBuilder::new().enable_transport(false);
        let a = start(end().add_tcp_server(LOOPBACK_ANY_PORT)).await;
        let listener = TcpListener::bind(LOOPBACK_ANY_PORT).await.expect("bind");
        let between = listener.local_addr().expect("address");
        let to = a.addr();
        let (said, mut to_say) = unbounded_channel::<Vec<u8>>();
        tokio::spawn(async move {
            let (b, _) = listener.accept().await.expect("accept");
            let a = TcpStream::connect(to).await.expect("connect");
            let (mut from_b, mut to_b) = b.into_split();
            let (mut from_a, mut to_a) = a.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut from_a, &mut to_b).await });
            let mut heard = vec![0; 65_536];
            loop {
                let bytes = tokio::select! {
                    got = from_b.read(&mut heard) => match got {
                        Ok(len @ 1..) => heard[..len].to_vec(),
                        _ => return,
                    },
                    Some(bytes) = to_say.recv() => bytes,
                };
                if to_a.write_all(&bytes).await.is_err() {
                    return;
                }
            }
        });
        let b = start(end().add_tcp_client(between)).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        (Self::link(a, b, None).await, said)
    }

    async fn link(a: TestNode, mut b: TestNode, relay: Option<TestNode>) -> Pair {
        let (handle, dest) = join(&a, &mut b).await;
        Pair {
            link: *handle.link_id(),
            handle,
            dest,
            a,
            b,
            relay,
        }
    }

    /// Move a relayed link to a direct path.
    pub async fn punch(&mut self) {
        self.b
            .node
            .propose_direct_link(&self.link)
            .await
            .expect("propose");
        for end in [&mut self.b, &mut self.a] {
            let up = end
                .next(Duration::from_secs(20), |ev| {
                    matches!(
                        ev,
                        NodeEvent::DirectLinkEstablished { .. }
                            | NodeEvent::DirectLinkFailed { .. }
                    )
                })
                .await;
            assert!(
                matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })),
                "the punch: {up:?}"
            );
        }
        let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
        while self.b.node.hops_to(&self.dest) != Some(1) && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        assert_eq!(
            self.b.node.hops_to(&self.dest),
            Some(1),
            "on the direct path"
        );
    }
}

/// A link from `b` to a new destination of `a`'s, and that destination.
pub async fn join(a: &TestNode, b: &mut TestNode) -> (LinkHandle, DestinationHash) {
    let identity = Identity::generate(&mut rand_core::OsRng);
    let key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "pairs",
        &["link"],
    )
    .expect("destination");
    dest.set_accepts_links(true);
    let hash = *dest.hash();
    a.node.register_destination(dest);
    a.node
        .announce_destination(&hash, Some(b"a"))
        .await
        .expect("announce");
    b.next(Duration::from_secs(8), |ev| {
        matches!(ev, NodeEvent::AnnounceReceived { announce, .. }
            if *announce.destination_hash() == *hash.as_bytes())
    })
    .await
    .expect("b learns a's destination");
    let handle = b.node.connect(&hash, &key).await.expect("connect");
    for end in [&b.node, &a.node] {
        end.await_link_established(handle.link_id())
            .await
            .expect("link");
    }
    (handle, hash)
}

/// One node with a link to each of several others, over TCP connections of
/// their own.
pub struct Star {
    pub middle: TestNode,
    /// Each with the middle's end of its link.
    pub others: Vec<(TestNode, LinkHandle)>,
}

impl Star {
    pub async fn new(others: usize) -> Star {
        let end = || ReticulumNodeBuilder::new().enable_transport(false);
        let mut middle = end();
        let mut nodes = Vec::new();
        for _ in 0..others {
            let node = start(end().add_tcp_server(LOOPBACK_ANY_PORT)).await;
            middle = middle.add_tcp_client(node.addr());
            nodes.push(node);
        }
        let mut middle = start(middle).await;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let mut others = Vec::new();
        for node in nodes {
            let (handle, _) = join(&node, &mut middle).await;
            others.push((node, handle));
        }
        Star { middle, others }
    }
}
