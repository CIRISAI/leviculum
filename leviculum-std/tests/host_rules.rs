//! +ciris (leviculum#93): a node outlives a rule of its host that breaks.
//!
//! The event loop asks them, so a panic in one would end it. `link_admission.rs`
//! shows it for the links others open to the node. Here are the two other
//! rules: which links it passes on, and which of its destinations it announces.

use std::future::Future;
use std::time::Duration;

use leviculum_core::{
    AnnounceControl, Destination, DestinationHash, DestinationType, Direction, Identity,
};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use rand_core::OsRng;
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

/// A node, and its storage, which goes after it.
async fn started(builder: ReticulumNodeBuilder) -> (ReticulumNode, tempfile::TempDir) {
    let storage = tempfile::tempdir().expect("tempdir");
    let builder = builder.storage_path(storage.path().to_path_buf());
    let mut node = builder.build().await.expect("build");
    node.start().await.expect("start");
    (node, storage)
}

fn destination(identity: &Identity) -> Destination {
    let (own, single) = (Some(identity.clone()), DestinationType::Single);
    let mut dest = Destination::new(own, Direction::In, single, "ciris", &["ruled"]).unwrap();
    dest.set_accepts_links(true);
    dest
}

async fn heard_of(listener: &ReticulumNode, speaker: &ReticulumNode, dest: &DestinationHash) {
    in_time("the destination is heard of", async {
        while !listener.has_path(dest) {
            speaker.announce_destination(dest, None).await.unwrap();
            sleep(Duration::from_millis(200)).await;
        }
    })
    .await;
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_on_what_is_passed_on_that_panics_refuses() {
    let server = ReticulumNodeBuilder::new().enable_transport(true);
    let (relay, _relay) = started(server.add_tcp_server(ports::LOOPBACK_ANY_PORT)).await;
    let to = ports::bound_tcp_addr(&relay.tcp_listen_addrs());
    let (host, _host) = started(ReticulumNodeBuilder::new().add_tcp_client(to)).await;
    let (caller, _caller) = started(ReticulumNodeBuilder::new().add_tcp_client(to)).await;
    let identity = Identity::generate(&mut OsRng);
    let key = identity.ed25519_verifying().to_bytes();
    let open = destination(&identity);
    let dest = *open.hash();
    host.register_destination(open);
    heard_of(&caller, &host, &dest).await;
    let by = caller.relay_routes(&dest)[0].relay;
    // One request, one second.
    let budget = Some(Duration::from_secs(1));

    relay.set_forward_admission(Some(Box::new(|_| panic!("the rule is broken"))));
    let link = caller.connect_via(&dest, &key, by, budget).await.unwrap();
    let end = in_time("the end", caller.await_link_established(link.link_id())).await;
    assert!(end.is_err(), "refused, yet up");
    assert_eq!(relay.forward_refusals(), 1);

    relay.set_forward_admission(None);
    let link = caller.connect_via(&dest, &key, by, budget).await.unwrap();
    in_time("the link", caller.await_link_established(link.link_id()))
        .await
        .expect("the relay goes on");
}

struct Broken;

impl AnnounceControl for Broken {
    fn should_suppress_announce(&self, _: &DestinationHash) -> bool {
        panic!("the rule is broken")
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_on_what_is_announced_that_panics_withholds() {
    let server = ReticulumNodeBuilder::new().add_tcp_server(ports::LOOPBACK_ANY_PORT);
    let (node, _node) = started(server).await;
    let to = ports::bound_tcp_addr(&node.tcp_listen_addrs());
    let own = destination(&Identity::generate(&mut OsRng));
    let dest = *own.hash();
    node.register_destination(own);
    let (first, _first) = started(ReticulumNodeBuilder::new().add_tcp_client(to)).await;
    heard_of(&first, &node, &dest).await;

    // Somebody who has just come is told of what was announced before.
    node.set_announce_control(Some(Box::new(Broken)));
    let (late, _late) = started(ReticulumNodeBuilder::new().add_tcp_client(to)).await;
    sleep(Duration::from_secs(1)).await;
    assert!(!late.has_path(&dest), "announced without a yes");

    node.set_announce_control(None);
    heard_of(&late, &node, &dest).await;
}
