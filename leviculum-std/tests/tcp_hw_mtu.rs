//! +ciris (leviculum#81): the MTU of a TCP interface, over loopback.

use std::net::SocketAddr;
use std::time::Duration;

use leviculum_core::{Destination, DestinationType, Direction, Identity};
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

async fn start(builder: ReticulumNodeBuilder) -> (ReticulumNode, EventReceiver, tempfile::TempDir) {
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

impl Pair {
    async fn link(
        server: ReticulumNodeBuilder,
        client: impl FnOnce(SocketAddr) -> ReticulumNodeBuilder,
    ) -> Pair {
        let (server, mut server_events, server_storage) = start(server).await;
        let addr = ports::bound_tcp_addr(&server.tcp_listen_addrs());
        let (client, mut client_events, client_storage) = start(client(addr)).await;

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

    /// Both ends have this MTU, a Channel message as large as it allows gets
    /// across in both directions, and one byte more is refused.
    async fn carries(&mut self, mtu: u32) {
        for end in [&self.server, &self.client] {
            assert_eq!(end.node.link_negotiated_mtu(&end.link), Some(mtu));
        }
        self.server.fills_a_message(&mut self.client).await;
        self.client.fills_a_message(&mut self.server).await;
    }
}

impl End {
    /// The largest payload this end's Channel takes.
    fn limit(&self) -> usize {
        self.node.link_mdu(&self.link).expect("the link is up") - CHANNEL_HEADER
    }

    async fn fills_a_message(&self, to: &mut End) {
        let link = self.node.link_handle(&self.link);
        let full: Vec<u8> = (0..self.limit()).map(|i| (i % 251) as u8).collect();
        link.send(&full).await.expect("a full message is taken");
        let what = format!("a message of {} bytes", full.len());
        let got = event(&mut to.events, &what, |event| match event {
            NodeEvent::MessageReceived { data, .. } => Some(data),
            _ => None,
        })
        .await;
        assert!(got == full, "{what} came with other bytes");
        let over = vec![0; full.len() + 1];
        let refused = link.try_send(&over).await;
        assert!(
            matches!(refused, Err(Error::Send(SendError::TooLarge))),
            "{} bytes: {refused:?}",
            over.len()
        );
    }
}

/// The access code comes on top of what the MTU counts, as in the reference
/// (`HW_MTU + ifac_size`, `TCPInterface.check_frame_len` in 1.5.2): a full
/// message has to fit beside it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_full_message_crosses_an_interface_with_an_access_code() {
    for ifac_size in [16, 64] {
        Pair::link(
            ReticulumNodeBuilder::new().add_tcp_server_ifac(
                ports::LOOPBACK_ANY_PORT,
                Some("overlay"),
                "secret",
                ifac_size,
            ),
            |addr| {
                ReticulumNodeBuilder::new().add_tcp_client_ifac(
                    addr,
                    Some("overlay"),
                    "secret",
                    ifac_size,
                )
            },
        )
        .await
        .carries(16_384)
        .await;
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_pair_that_sets_nothing_negotiates_16384() {
    let mut pair = Pair::link(
        ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT),
        |addr| ReticulumNodeBuilder::new().add_tcp_client(addr),
    )
    .await;
    assert_eq!(pair.client.limit(), 16_297);
    pair.carries(16_384).await;
}
