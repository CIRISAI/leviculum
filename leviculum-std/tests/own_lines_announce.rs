//! +ciris (CIRISEdge#1243): a node's own line to a peer does not take its
//! direct route at the server.
//!
//! ```text
//!   Alice ──TCP──► Server ◄──TCP── Bob (forwards)
//!     └──────────────TCP───────────►┘
//! ```
//!
//! Bob restarts. Alice's line to him comes back, and her announce on it reaches
//! the server by way of him, newer than the one it had from her. When he starts
//! again the server's route to her leads to himself, and his path request is not
//! answered: a first message took five seconds.

use std::net::SocketAddr;
use std::time::{Duration, Instant};

use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::NodeEvent;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

async fn node(listen: Option<SocketAddr>, dials: &[SocketAddr]) -> ReticulumNode {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut b = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .storage_path(storage.path().to_path_buf());
    std::mem::forget(storage);
    if let Some(addr) = listen {
        // port-handoff: any port, or the one Bob had before he restarted
        b = b.add_tcp_server(addr);
    }
    for addr in dials {
        b = b.add_tcp_client(*addr);
    }
    let mut n = b.build().await.expect("build");
    n.start().await.expect("start");
    n
}

/// Wait until `node` holds a path of `hops` to `dest`.
async fn hops_are(
    node: &ReticulumNode,
    dest: &DestinationHash,
    hops: u8,
    within: Duration,
) -> bool {
    let end = Instant::now() + within;
    while Instant::now() < end {
        if node.get_path_clone(dest).is_some_and(|p| p.hops == hops) {
            return true;
        }
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    false
}

/// Would catch: a server left with a route through somebody whose line came
/// back, which is gone the next time that one restarts.
#[tokio::test(flavor = "multi_thread")]
async fn a_line_to_a_peer_that_comes_back_leaves_the_servers_route_direct() {
    let server = node(Some(ports::LOOPBACK_ANY_PORT), &[]).await;
    let at_server = ports::bound_tcp_addr(&server.tcp_listen_addrs());
    let mut bob = node(Some(ports::LOOPBACK_ANY_PORT), &[at_server]).await;
    let at_bob = ports::bound_tcp_addr(&bob.tcp_listen_addrs());
    let mut alice = node(None, &[at_server, at_bob]).await;
    let mut events = alice.take_event_receiver().expect("events");
    let dest = Destination::new(
        Some(Identity::generate(&mut rand_core::OsRng)),
        Direction::In,
        DestinationType::Single,
        "ciris",
        &["ownlines"],
    )
    .expect("destination");
    let hers = *dest.hash();
    alice.register_destination(dest);
    tokio::time::sleep(Duration::from_millis(500)).await;
    alice
        .announce_destination(&hers, None)
        .await
        .expect("announce");
    let soon = Duration::from_secs(5);
    assert!(hops_are(&server, &hers, 1, soon).await, "heard from her");

    bob.stop().await.expect("stop");
    drop(bob);
    let _bob = node(Some(at_bob), &[at_server]).await;
    // Her line to him is back once she says so; until then nothing is to see.
    let back = async {
        while let Some(ev) = events.recv().await {
            if matches!(ev, NodeEvent::InterfaceReconnected(_)) {
                return true;
            }
        }
        false
    };
    let back = tokio::time::timeout(Duration::from_secs(20), back).await;
    assert_eq!(back, Ok(true), "her line to bob is back");
    // His copy of her announce takes a moment to reach the server.
    tokio::time::sleep(Duration::from_secs(3)).await;
    let path = server.get_path_clone(&hers).expect("a route to her");
    assert_eq!(path.hops, 1, "to her, and not by way of bob");
}
