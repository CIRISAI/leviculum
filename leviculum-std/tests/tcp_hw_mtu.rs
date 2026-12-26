//! +ciris (leviculum#81): the MTU of a TCP interface, over loopback.

use std::net::SocketAddr;
use std::time::Duration;

use leviculum_core::{Destination, DestinationType, Direction, Identity, ResourceStrategy};
use leviculum_std::config::InterfaceConfig;
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{Error, EventReceiver, LinkId, NodeEvent, SendError};

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

/// What a Channel message costs beside its payload.
const CHANNEL_HEADER: usize = 6;

const WAIT: Duration = Duration::from_secs(20);

/// One end of a [`Pair`]'s link.
struct End {
    node: ReticulumNode,
    events: EventReceiver,
    link: LinkId,
    _storage: tempfile::TempDir,
}

/// A TCP server and a client that has a link to it.
struct Pair {
    server: End,
    client: End,
}

type Started = (ReticulumNode, EventReceiver, tempfile::TempDir);

async fn start(builder: ReticulumNodeBuilder) -> Started {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut node = builder
        .enable_transport(false)
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build");
    node.start().await.expect("start");
    let events = node.take_event_receiver().expect("events");
    (node, events, storage)
}

/// The first event `pick` takes, or a panic that says what was missing.
async fn event<T>(
    events: &mut EventReceiver,
    what: &str,
    mut pick: impl FnMut(NodeEvent) -> Option<T>,
) -> T {
    let found = async {
        loop {
            let event = events.recv().await.expect("the node runs");
            if let Some(found) = pick(event) {
                return found;
            }
        }
    };
    tokio::time::timeout(WAIT, found)
        .await
        .unwrap_or_else(|_| panic!("{what} never came"))
}

/// A node that listens, with `hw_mtu` when there is one.
fn server(hw_mtu: Option<u32>) -> ReticulumNodeBuilder {
    with_mtu(
        ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT),
        hw_mtu,
    )
}

/// A node that connects to `addr`, with `hw_mtu` when there is one.
fn client(addr: SocketAddr, hw_mtu: Option<u32>) -> ReticulumNodeBuilder {
    with_mtu(ReticulumNodeBuilder::new().add_tcp_client(addr), hw_mtu)
}

fn with_mtu(builder: ReticulumNodeBuilder, hw_mtu: Option<u32>) -> ReticulumNodeBuilder {
    match hw_mtu {
        Some(bytes) => builder.interface_hw_mtu(bytes),
        None => builder,
    }
}

impl Pair {
    async fn link(
        server: ReticulumNodeBuilder,
        client: impl FnOnce(SocketAddr) -> ReticulumNodeBuilder,
    ) -> Pair {
        let server = start(server).await;
        let addr = ports::bound_tcp_addr(&server.0.tcp_listen_addrs());
        Pair::between(server, start(client(addr)).await).await
    }

    async fn between(server: Started, client: Started) -> Pair {
        let (server, mut server_events, server_storage) = server;
        let (client, mut client_events, client_storage) = client;

        let identity = Identity::generate(&mut rand_core::OsRng);
        let key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "hwmtu",
            &["test"],
        )
        .expect("destination");
        dest.set_accepts_links(true);
        let hash = *dest.hash();
        server.register_destination(dest);
        // The client may not be connected yet when the first one goes out.
        let announced = async {
            while !client.has_path(&hash) {
                server.announce_destination(&hash, None).await.unwrap();
                tokio::time::sleep(Duration::from_millis(200)).await;
            }
        };
        tokio::time::timeout(WAIT, announced)
            .await
            .expect("the client hears the server");

        client.connect(&hash, &key).await.expect("connect");
        let up = |event| match event {
            NodeEvent::LinkEstablished { link_id, .. } => Some(link_id),
            _ => None,
        };
        let at_client = event(&mut client_events, "the client's link", up).await;
        let at_server = event(&mut server_events, "the server's link", up).await;
        Pair {
            server: End {
                node: server,
                events: server_events,
                link: at_server,
                _storage: server_storage,
            },
            client: End {
                node: client,
                events: client_events,
                link: at_client,
                _storage: client_storage,
            },
        }
    }

    /// Both ends have this MTU, a Channel message and a datagram as large as it
    /// allows get across in both directions, and one byte more is refused.
    async fn carries(&mut self, mtu: u32) {
        for end in [&self.server, &self.client] {
            assert_eq!(end.node.link_negotiated_mtu(&end.link), Some(mtu));
        }
        self.server.fills_what_it_sends(&mut self.client).await;
        self.client.fills_what_it_sends(&mut self.server).await;
    }
}

fn bytes(len: usize) -> Vec<u8> {
    (0..len).map(|i| (i % 251) as u8).collect()
}

impl End {
    /// The largest payload this end's Channel takes. Its length field has 16
    /// bits, whatever the link's packets hold.
    fn limit(&self) -> usize {
        let mdu = self.node.link_mdu(&self.link).expect("the link is up");
        (mdu - CHANNEL_HEADER).min(u16::MAX as usize)
    }

    async fn fills_what_it_sends(&self, to: &mut End) {
        self.fills_a_message(&mut to.events).await;
        self.fills_a_datagram(&mut to.events).await;
    }

    async fn fills_a_message(&self, to: &mut EventReceiver) {
        let link = self.node.link_handle(&self.link);
        let full = bytes(self.limit());
        link.send(&full).await.expect("a full message is taken");
        let what = format!("a message of {} bytes", full.len());
        let got = event(to, &what, |event| match event {
            NodeEvent::MessageReceived { data, .. } => Some(data),
            _ => None,
        })
        .await;
        assert!(got == full, "{what} came with other bytes");
        let refused = link.try_send(&bytes(full.len() + 1)).await;
        assert!(
            matches!(refused, Err(Error::Send(SendError::TooLarge))),
            "a byte more than {what}: {refused:?}"
        );
    }

    async fn fills_a_datagram(&self, to: &mut EventReceiver) {
        let link = self.node.link_handle(&self.link);
        let full = bytes(self.node.link_datagram_mdu(&self.link).expect("a link"));
        link.try_send_unordered(&full).expect("a full datagram");
        let what = format!("a datagram of {} bytes", full.len());
        let got = event(to, &what, |event| match event {
            NodeEvent::LinkDatagramReceived { data, .. } => Some(data),
            _ => None,
        })
        .await;
        assert!(got == full, "{what} came with other bytes");
        let refused = link.try_send_unordered(&bytes(full.len() + 1));
        assert!(
            matches!(refused, Err(Error::Send(SendError::TooLarge))),
            "a byte more than {what}: {refused:?}"
        );
    }
}

/// The access code comes on top of what the MTU counts, as in the reference
/// (`HW_MTU + ifac_size`, `TCPInterface.check_frame_len` in 1.5.2): a full
/// message has to fit beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_message_crosses_an_interface_with_an_access_code() {
    for (ifac_size, hw_mtu) in [
        (16, None),
        (64, None),
        (64, Some(500)),
        (64, Some(262_144)),
        (64, Some(524_288)),
    ] {
        let network = Some("overlay");
        let server = ReticulumNodeBuilder::new().add_tcp_server_ifac(
            ports::LOOPBACK_ANY_PORT,
            network,
            "secret",
            ifac_size,
        );
        Pair::link(with_mtu(server, hw_mtu), |addr| {
            let client = ReticulumNodeBuilder::new();
            with_mtu(
                client.add_tcp_client_ifac(addr, network, "secret", ifac_size),
                hw_mtu,
            )
        })
        .await
        .carries(hw_mtu.unwrap_or(16_384))
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_that_sets_nothing_negotiates_16384() {
    let mut pair = Pair::link(server(None), |addr| client(addr, None)).await;
    assert_eq!(pair.client.limit(), 16_297);
    pair.carries(16_384).await;
}

/// The packet sizes of a radio link, on loopback.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn one_end_set_to_500_brings_the_link_down_to_it() {
    for (at_server, at_client) in [(Some(500), Some(500)), (Some(500), None), (None, Some(500))] {
        let mut pair = Pair::link(server(at_server), |addr| client(addr, at_client)).await;
        for end in [&pair.server, &pair.client] {
            assert_eq!(end.node.link_mdu(&end.link), Some(431));
            assert_eq!(end.limit(), 425);
        }
        pair.carries(500).await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_larger_mtu_takes_both_ends() {
    for (at_server, at_client, negotiated) in [
        (Some(262_144), Some(262_144), 262_144),
        (Some(262_144), None, 16_384),
        (None, Some(262_144), 16_384),
        (Some(524_288), Some(262_144), 262_144),
        (Some(524_288), Some(524_288), 524_288),
    ] {
        let mut pair = Pair::link(server(at_server), |addr| client(addr, at_client)).await;
        pair.carries(negotiated).await;

        // A resource goes in parts of the MTU too.
        let (from, to) = (&pair.client, &mut pair.server);
        to.node
            .set_resource_strategy(&to.link, ResourceStrategy::AcceptAll)
            .expect("the link is up");
        let sent = bytes(1_000_000);
        from.node
            .send_resource(&from.link, &sent, None, false)
            .await
            .expect("the resource is taken");
        let got = event(&mut to.events, "the resource", |event| match event {
            NodeEvent::ResourceCompleted { data, .. } => Some(data),
            _ => None,
        })
        .await;
        assert!(got == sent, "the resource came with other bytes");
    }
}

/// What `build` says to an interface with this MTU.
async fn refusal(builder: ReticulumNodeBuilder) -> String {
    let storage = tempfile::tempdir().expect("tempdir");
    let built = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await;
    match built {
        Err(Error::Config(what)) => what,
        Err(other) => panic!("another error: {other}"),
        Ok(_) => panic!("it was built"),
    }
}

#[tokio::test]
async fn an_mtu_out_of_range_is_refused_before_the_start() {
    let addr = ports::LOOPBACK_ANY_PORT;
    for bytes in [0, 499, 524_289, u32::MAX] {
        let range = format!("fixed_mtu must be 500 to 524288 bytes, not {bytes}");
        let said = refusal(server(Some(bytes))).await;
        assert!(
            said.contains(&range) && said.contains("TCPServerInterface"),
            "{said}"
        );
        let said = refusal(client(addr, Some(bytes))).await;
        assert!(
            said.contains(&range) && said.contains("TCPClientInterface"),
            "{said}"
        );
    }
    let udp = ReticulumNodeBuilder::new().add_udp_interface(ports::LOOPBACK_ANY_PORT, addr);
    for (what, builder) in [
        ("the least", server(Some(500))),
        ("the most", server(Some(524_288))),
        ("another kind of interface", udp.interface_hw_mtu(499)),
    ] {
        let storage = tempfile::tempdir().expect("tempdir");
        let built = builder
            .storage_path(storage.path().to_path_buf())
            .build()
            .await;
        assert!(built.is_ok(), "{what} is refused");
    }
}

/// A config file with this one TCP section.
fn file(dir: &tempfile::TempDir, section: &str) -> ReticulumNodeBuilder {
    let path = dir.path().join("config");
    let text = format!(
        "[reticulum]\n  enable_transport = No\n  share_instance = No\n\n\
         [interfaces]\n  [[Fast]]\n    enabled = yes\n{section}"
    );
    std::fs::write(&path, text).expect("write the config");
    ReticulumNodeBuilder::new().config_file(path)
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_config_file_sets_it() {
    for (mtu, negotiated) in [(262_144, 262_144), (0, 16_384)] {
        let (at_server, at_client) = (tempfile::tempdir().unwrap(), tempfile::tempdir().unwrap());
        let server = file(
            &at_server,
            &format!(
                "    type = TCPServerInterface\n    listen_ip = 127.0.0.1\n    \
                 listen_port = 0\n    fixed_mtu = {mtu}\n"
            ),
        );
        let mut pair = Pair::link(server, |addr| {
            file(
                &at_client,
                &format!(
                    "    type = TCPClientInterface\n    target_host = {}\n    \
                     target_port = {}\n    fixed_mtu = {mtu}\n",
                    addr.ip(),
                    addr.port()
                ),
            )
        })
        .await;
        pair.carries(negotiated).await;
    }
    let dir = tempfile::tempdir().unwrap();
    for kind in ["TCPServerInterface", "WebSocketServerInterface"] {
        let small = format!("    type = {kind}\n    listen_port = 0\n    fixed_mtu = 499\n");
        let said = refusal(file(&dir, &small)).await;
        assert!(said.contains("'Fast'"), "it names the section: {said}");
        assert!(said.contains("not 499"), "{kind}: {said}");
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_running_node_takes_an_interface_with_an_mtu() {
    let tcp = |kind: &str, hw_mtu| InterfaceConfig {
        interface_type: kind.to_string(),
        name: kind.to_string(),
        hw_mtu: Some(hw_mtu),
        ..Default::default()
    };
    let server = start(ReticulumNodeBuilder::new()).await;
    let listen = |hw_mtu| InterfaceConfig {
        listen_ip: Some("127.0.0.1".to_string()),
        listen_port: Some(0),
        ..tcp("TCPServerInterface", hw_mtu)
    };
    let refused = server.0.spawn_interface(listen(499));
    assert!(matches!(refused, Err(Error::Config(_))), "{refused:?}");
    let _ = server.0.spawn_interface(listen(500)).expect("listens");
    let addr = ports::bound_tcp_addr(&server.0.tcp_listen_addrs());

    let client = start(ReticulumNodeBuilder::new()).await;
    let dial = |hw_mtu| InterfaceConfig {
        target_host: Some(addr.ip().to_string()),
        target_port: Some(addr.port()),
        ..tcp("TCPClientInterface", hw_mtu)
    };
    let refused = client.0.spawn_interface(dial(524_289));
    assert!(matches!(refused, Err(Error::Config(_))), "{refused:?}");
    let _ = client.0.spawn_interface(dial(262_144)).expect("dials");

    Pair::between(server, client).await.carries(500).await;
}
