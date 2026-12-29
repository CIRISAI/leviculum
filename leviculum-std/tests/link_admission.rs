//! +ciris (leviculum#79): the host's rule on link requests, in a running node.
//!
//! What is asked, when, and what a no costs is proven in
//! `leviculum-core/src/node/mvr_link_admission.rs`. Here is what the driver
//! adds: the address a request comes from, for each kind of connection that has
//! one, and a node that outlives a rule that breaks. The callers are plain
//! sockets with a request made by hand, so a test knows their address and can
//! read whatever comes back.

use std::future::Future;
use std::io::Write;
use std::net::SocketAddr;
use std::sync::Arc;
use std::time::Duration;

use leviculum_core::framing::hdlc::{frame, DeframeResult, Deframer};
use leviculum_core::link::Link;
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{LinkDecision, LinkRequest, NextHop};
use rand_core::OsRng;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::mpsc;
use tokio::time::sleep;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

const NO: LinkDecision = LinkDecision::Refuse { reason: "unwanted" };

async fn in_time<T>(what: &str, happens: impl Future<Output = T>) -> T {
    match tokio::time::timeout(Duration::from_secs(20), happens).await {
        Ok(it) => it,
        Err(_) => panic!("not in time: {what}"),
    }
}

fn destination(identity: &Identity) -> Destination {
    let mut dest = Destination::new(
        Some(identity.clone()),
        Direction::In,
        DestinationType::Single,
        "ciris",
        &["asked"],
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

/// A rule that says `answer` to everything, and what it is asked.
fn asked_of(node: &ReticulumNode, answer: LinkDecision) -> mpsc::UnboundedReceiver<LinkRequest> {
    let (ask, asked) = mpsc::unbounded_channel();
    node.set_link_admission(Some(Box::new(move |request| {
        ask.send(*request).expect("the test waits for it");
        answer
    })));
    asked
}

/// A link request for `dest` as it is on the wire, and the link it asks for.
fn request_for(dest: &DestinationHash) -> (Vec<u8>, [u8; 16]) {
    let keys = Identity::generate(&mut OsRng).public_key_bytes();
    let packet = [&[0x02, 0x00], &dest.as_bytes()[..], &[0x00], &keys[..]].concat();
    let link = *Link::calculate_link_id(&packet).as_bytes();
    (packet, link)
}

fn on_the_line(packet: &[u8]) -> Vec<u8> {
    let mut framed = Vec::new();
    frame(packet, &mut framed);
    framed
}

/// Everything there is to know of a request made by hand.
fn known(
    dest: &DestinationHash,
    link: [u8; 16],
    interface: usize,
    from: SocketAddr,
    dialled: bool,
) -> LinkRequest {
    LinkRequest {
        link_id: link,
        destination_hash: *dest.as_bytes(),
        interface,
        hops: 1,
        direct: false,
        remote_addr: Some(from),
        dialled,
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn the_rule_is_told_the_address_a_request_comes_from() {
    let storage = tempfile::tempdir().expect("tempdir");
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let far_server = listener.local_addr().expect("address");
    let node = started(
        ReticulumNodeBuilder::new()
            .add_tcp_server(ports::LOOPBACK_ANY_PORT)
            .add_tcp_client(far_server),
        &storage,
    )
    .await;
    let open = destination(&Identity::generate(&mut OsRng));
    let dest = *open.hash();
    node.register_destination(open);
    let mut asked = asked_of(&node, NO);

    // Somebody who has connected to the node.
    let mut line = TcpStream::connect(ports::bound_tcp_addr(&node.tcp_listen_addrs()))
        .await
        .expect("connect");
    let (packet, link) = request_for(&dest);
    line.write_all(&on_the_line(&packet)).await.expect("write");
    let request = in_time("asked, TCP server", asked.recv()).await.unwrap();
    let from = line.local_addr().unwrap();
    assert_eq!(request, known(&dest, link, request.interface, from, false));

    // Somebody the node has connected to.
    let (mut line, _) = in_time("the node dials", listener.accept()).await.unwrap();
    let (packet, link) = request_for(&dest);
    line.write_all(&on_the_line(&packet)).await.expect("write");
    let request = in_time("asked, TCP client", asked.recv()).await.unwrap();
    assert_eq!(
        request,
        known(&dest, link, request.interface, far_server, true)
    );
}

/// The same over WebSocket.
#[cfg(feature = "websocket")]
#[tokio::test(flavor = "multi_thread")]
async fn the_rule_is_told_the_address_behind_a_websocket() {
    use futures::SinkExt;
    use leviculum_std::config::InterfaceConfig;
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::Message;

    let storage = tempfile::tempdir().expect("tempdir");
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let far_server = listener.local_addr().expect("address");
    let node = started(
        ReticulumNodeBuilder::new()
            .add_websocket_server(ports::LOOPBACK_ANY_PORT)
            .add_interface_config(InterfaceConfig {
                name: "Out".to_string(),
                interface_type: "WebSocketClientInterface".to_string(),
                target_host: Some(far_server.ip().to_string()),
                target_port: Some(far_server.port()),
                ..Default::default()
            }),
        &storage,
    )
    .await;
    let open = destination(&Identity::generate(&mut OsRng));
    let dest = *open.hash();
    node.register_destination(open);
    let mut asked = asked_of(&node, NO);

    let server = node.websocket_listen_addrs()[0];
    let line = TcpStream::connect(server).await.expect("connect");
    let from = line.local_addr().unwrap();
    let (mut line, _) = tokio_tungstenite::client_async(format!("ws://{server}/"), line)
        .await
        .expect("handshake");
    let (packet, link) = request_for(&dest);
    line.send(Message::binary(packet)).await.expect("send");
    let request = in_time("asked, WebSocket server", asked.recv())
        .await
        .unwrap();
    assert_eq!(request, known(&dest, link, request.interface, from, false));

    let (line, _) = in_time("the node dials", listener.accept()).await.unwrap();
    // The framing the node asks for is the one it gets.
    #[allow(clippy::result_large_err)]
    let agree = |request: &Request, mut response: Response| -> Result<Response, ErrorResponse> {
        let framing = request.headers()["Sec-WebSocket-Protocol"].clone();
        response
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", framing);
        Ok(response)
    };
    let mut line = tokio_tungstenite::accept_hdr_async(line, agree)
        .await
        .expect("handshake");
    let (packet, link) = request_for(&dest);
    line.send(Message::binary(packet)).await.expect("send");
    let request = in_time("asked, WebSocket client", asked.recv())
        .await
        .unwrap();
    assert_eq!(
        request,
        known(&dest, link, request.interface, far_server, true)
    );
}

/// A caller that has hung up by the time its connection is taken is named too.
/// The system has no address for such a socket any more, but still hands out
/// what was sent on it: a request without an address would get past any limit by
/// address.
///
/// One thread, so the node does nothing until the caller is gone. The rule is in
/// place before the node starts, as a host sets it that wants no gap.
#[tokio::test(flavor = "current_thread")]
async fn a_caller_that_has_hung_up_is_named_too() {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut node = ReticulumNodeBuilder::new()
        .add_tcp_server(ports::LOOPBACK_ANY_PORT)
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build");
    let open = destination(&Identity::generate(&mut OsRng));
    let dest = *open.hash();
    node.register_destination(open);
    let mut asked = asked_of(&node, NO);
    node.start().await.expect("start");

    let (packet, link) = request_for(&dest);
    let server = ports::bound_tcp_addr(&node.tcp_listen_addrs());
    let mut line = std::net::TcpStream::connect(server).expect("connect");
    let from = line.local_addr().unwrap();
    line.write_all(&on_the_line(&packet)).expect("write");
    // The connection ends with a reset, not with a goodbye.
    socket2::SockRef::from(&line)
        .set_linger(Some(Duration::ZERO))
        .expect("linger");
    drop(line);

    let request = in_time("asked", asked.recv()).await.unwrap();
    assert_eq!(request, known(&dest, link, request.interface, from, false));
}

/// A rule that panics, and one that calls its own node, refuse what they were
/// asked about. The node goes on, and asks again about the next one.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_outlives_a_rule_that_breaks() {
    let storage = tempfile::tempdir().expect("tempdir");
    let node = started(
        ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT),
        &storage,
    )
    .await;
    let open = destination(&Identity::generate(&mut OsRng));
    let dest = *open.hash();
    node.register_destination(open);
    let node = Arc::new(node);
    let its_own = Arc::downgrade(&node);
    let mut asked_before = 0;
    node.set_link_admission(Some(Box::new(move |_| {
        asked_before += 1;
        match asked_before {
            1 => panic!("the rule is broken"),
            2 => drop(its_own.upgrade().expect("the node is up").link_list()),
            _ => {}
        }
        LinkDecision::Accept
    })));

    let mut line = TcpStream::connect(ports::bound_tcp_addr(&node.tcp_listen_addrs()))
        .await
        .expect("connect");
    let requests = [(); 3].map(|()| request_for(&dest));
    for (packet, _) in &requests {
        line.write_all(&on_the_line(packet)).await.expect("write");
    }
    // The first link to be answered, by the proof that comes back.
    let answered = in_time("an answer", async {
        let mut deframer = Deframer::new();
        let mut buf = [0u8; 4096];
        loop {
            let n = line.read(&mut buf).await.expect("read");
            assert_ne!(n, 0, "the node has hung up");
            for result in deframer.process(&buf[..n]) {
                match result {
                    DeframeResult::Frame(p) if p[0] & 0b11 == 0b11 => return p[2..18].to_vec(),
                    _ => {}
                }
            }
        }
    })
    .await;
    assert_eq!(answered, requests[2].1);
    assert_eq!(node.link_refusals(), 2);
    assert_eq!(node.link_lifecycle().rejected, 2);
}

/// What another node makes of a refusal: its dial runs out of time. With the
/// rule gone, the same dial gets through.
#[tokio::test(flavor = "multi_thread")]
async fn a_node_that_is_refused_runs_out_of_time() {
    let storage = [(); 2].map(|()| tempfile::tempdir().expect("tempdir"));
    let host = started(
        ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT),
        &storage[0],
    )
    .await;
    let caller = started(
        ReticulumNodeBuilder::new().add_tcp_client(ports::bound_tcp_addr(&host.tcp_listen_addrs())),
        &storage[1],
    )
    .await;
    let identity = Identity::generate(&mut OsRng);
    let key = identity.ed25519_verifying().to_bytes();
    let open = destination(&identity);
    let dest = *open.hash();
    host.register_destination(open);
    in_time("the destination is heard of", async {
        while !caller.has_path(&dest) {
            let announced = host.announce_destination(&dest, None).await;
            announced.expect("announce");
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
    // One request, one second.
    let budget = Some(Duration::from_secs(1));
    let dial = || caller.connect_toward(&dest, &key, NextHop::Neighbour(dest), budget);

    let mut asked = asked_of(&host, NO);
    let link = dial().await.expect("the request goes out");
    let end = in_time("the end", caller.await_link_established(link.link_id())).await;
    assert!(end.is_err(), "refused, yet up");
    assert!(asked.recv().await.is_some());
    assert_eq!((host.link_refusals(), host.link_list().len()), (1, 0));

    host.set_link_admission(None);
    let link = dial().await.expect("the request goes out");
    in_time("the link", caller.await_link_established(link.link_id()))
        .await
        .expect("comes up");
    assert_eq!(host.link_refusals(), 1);
}
