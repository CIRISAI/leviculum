//! +ciris (leviculum#72): a dial toward one neighbour, by a node as an
//! application runs it.
//!
//! The rules are proven one by one in
//! `leviculum-core/src/node/mvr_connect_toward.rs`. Here the dialler has two
//! TCP lines: one to the neighbour, and one to a raw socket that keeps all it
//! reads. The socket must never read the address that is dialled, whether the
//! link comes up, nobody answers, or the neighbour is gone. That it would have
//! is shown at the end, with the same dial by `connect`.

use std::future::Future;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use leviculum_core::framing::hdlc::{DeframeResult, Deframer};
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{Error, InterfaceId, NextHop, NodeEvent};
use rand_core::OsRng;
use tokio::io::AsyncReadExt;
use tokio::net::{TcpListener, TcpStream};
use tokio::time::sleep;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

async fn in_time<T>(what: &str, happens: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(20), happens).await {
        Ok(it) => it,
        Err(_) => panic!("not in time: {what}"),
    }
}

/// Every packet that has been read off a line.
struct Heard(Arc<Mutex<Vec<Vec<u8>>>>);

impl Heard {
    fn on(mut line: TcpStream) -> Self {
        let packets = Arc::<Mutex<Vec<_>>>::default();
        let log = Arc::clone(&packets);
        tokio::spawn(async move {
            let mut deframer = Deframer::new();
            let mut buf = [0u8; 4096];
            while let Ok(n @ 1..) = line.read(&mut buf).await {
                for result in deframer.process(&buf[..n]) {
                    if let DeframeResult::Frame(packet) = result {
                        log.lock().unwrap().push(packet);
                    }
                }
            }
        });
        Self(packets)
    }

    fn of(&self, hash: &DestinationHash) -> bool {
        let packets = self.0.lock().unwrap();
        let named = |p: &Vec<u8>| p.windows(16).any(|w| w == hash.as_bytes());
        packets.iter().any(named)
    }
}

fn destination(identity: &Identity, aspect: &str) -> Destination {
    let mut dest = Destination::new(
        Some(identity.clone()),
        Direction::In,
        DestinationType::Single,
        "ciris",
        &[aspect],
    )
    .expect("destination");
    dest.set_accepts_links(true);
    dest
}

async fn started(builder: ReticulumNodeBuilder, storage: &tempfile::TempDir) -> ReticulumNode {
    let mut node = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build");
    node.start().await.expect("start");
    node
}

#[tokio::test(flavor = "multi_thread")]
async fn no_other_line_of_a_running_node_hears_the_dial() {
    let storage = [(); 2].map(|()| tempfile::tempdir().expect("tempdir"));
    let mut neighbour = started(
        ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT),
        &storage[0],
    )
    .await;
    let mut events = neighbour.take_event_receiver().expect("events");
    let bystander = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let dialler = started(
        ReticulumNodeBuilder::new()
            .add_tcp_client(ports::bound_tcp_addr(&neighbour.tcp_listen_addrs()))
            .add_tcp_client(bystander.local_addr().expect("address")),
        &storage[1],
    )
    .await;
    let heard = Heard::on(bystander.accept().await.expect("accept").0);

    let identity = Identity::generate(&mut OsRng);
    let key = identity.ed25519_verifying().to_bytes();
    let member = destination(&identity, "member");
    let hidden = destination(&identity, "hidden").never_announced();
    let nobody_has = *destination(&identity, "elsewhere").hash();
    let (member_hash, hidden_hash) = (*member.hash(), *hidden.hash());
    neighbour.register_destination(member);
    neighbour.register_destination(hidden);
    let dial = || dialler.connect_toward(&hidden_hash, &key, NextHop::Neighbour(member_hash), None);

    // Nothing is known of the member yet.
    let refused = dial().await;
    assert!(matches!(refused, Err(Error::NoRouteToHop)));

    in_time("the member is heard of", async {
        while !dialler.has_path(&member_hash) {
            let announced = neighbour.announce_destination(&member_hash, None).await;
            announced.expect("announce");
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    let link = dial().await.expect("dial");
    in_time("the link", dialler.await_link_established(link.link_id()))
        .await
        .expect("comes up");
    link.try_send(b"found").await.expect("send");
    let said = in_time("the message", async {
        loop {
            if let Some(NodeEvent::MessageReceived { data, .. }) = events.recv().await {
                return data;
            }
        }
    });
    assert_eq!(said.await, b"found");

    // By the interface, for an address nobody has, and with a second to answer.
    let line = dialler.link_list()[0].interface_index.expect("attached");
    let unanswered = dialler
        .connect_toward(
            &nobody_has,
            &key,
            NextHop::Interface(InterfaceId(line)),
            Some(Duration::from_secs(1)),
        )
        .await
        .expect("dial");
    let gave_up = dialler.await_link_established(unanswered.link_id());
    in_time("the end of it", gave_up)
        .await
        .expect_err("nobody has it");

    neighbour.stop().await.expect("stop");
    in_time("the line goes down", async {
        while dial().await.is_ok() {
            sleep(Duration::from_millis(50)).await;
        }
    })
    .await;
    let refused = dial().await;
    assert!(matches!(refused, Err(Error::NoRouteToHop)));

    sleep(Duration::from_secs(2)).await;
    assert!(!heard.of(&hidden_hash) && !heard.of(&nobody_has));

    // The same dial by `connect` is one the other line would have heard.
    dialler.connect(&hidden_hash, &key).await.expect("connect");
    in_time("the bystander hears `connect`", async {
        while !heard.of(&hidden_hash) {
            sleep(Duration::from_millis(20)).await;
        }
    })
    .await;
}
