//! +ciris (leviculum#93): a node outlives a rule of its host that breaks.
//!
//! The event loop asks them, so a panic in one would end it. `link_admission.rs`
//! shows it for the links others open to the node. Here are the two other
//! rules: which links it passes on, and which of its destinations it announces.
//! And what the host decides about a link that is passed on already.

use std::future::Future;
use std::time::Duration;

use leviculum_core::forward_meter::ForwardDecision;
use leviculum_core::{
    AnnounceControl, Destination, DestinationHash, DestinationType, Direction, Identity,
};
use leviculum_std::driver::{EventReceiver, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{NodeEvent, PeerLimits};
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

/// A relay between two nodes, one of which can be called.
struct Between {
    relay: ReticulumNode,
    host: ReticulumNode,
    caller: ReticulumNode,
    dest: DestinationHash,
    key: [u8; 32],
    /// The relay as the caller names it.
    by: [u8; 16],
    _storage: [tempfile::TempDir; 3],
}

async fn between() -> Between {
    let server = ReticulumNodeBuilder::new().enable_transport(true);
    let (relay, one) = started(server.add_tcp_server(ports::LOOPBACK_ANY_PORT)).await;
    let to = ports::bound_tcp_addr(&relay.tcp_listen_addrs());
    let end = || {
        let any_address = PeerLimits::new().private_addresses(true);
        let end = ReticulumNodeBuilder::new().peer_limits(any_address);
        end.add_tcp_client(to)
    };
    let (host, two) = started(end()).await;
    let (caller, three) = started(end()).await;
    let identity = Identity::generate(&mut OsRng);
    let open = destination(&identity);
    let dest = *open.hash();
    host.register_destination(open);
    heard_of(&caller, &host, &dest).await;
    Between {
        by: caller.relay_routes(&dest)[0].relay,
        key: identity.ed25519_verifying().to_bytes(),
        relay,
        host,
        caller,
        dest,
        _storage: [one, two, three],
    }
}

#[tokio::test(flavor = "multi_thread")]
async fn a_rule_on_what_is_passed_on_that_panics_refuses() {
    let Between {
        relay,
        caller,
        dest,
        key,
        by,
        host: _host,
        _storage,
    } = between().await;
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

/// The relay's host ends a link that goes through, and lets it go on.
#[tokio::test(flavor = "multi_thread")]
async fn a_link_that_is_passed_on_can_be_ended() {
    let mut nodes = between().await;
    let mut events = nodes.host.take_event_receiver().expect("events");
    let (dest, key, by) = (nodes.dest, nodes.key, nodes.by);
    let link = nodes.caller.connect_via(&dest, &key, by, None).await;
    let link = link.expect("a link");
    let id = *link.link_id();
    in_time("the link", nodes.caller.await_link_established(&id))
        .await
        .expect("the link");
    in_time("the other end has it too", async {
        while !matches!(events.recv().await, Some(NodeEvent::LinkEstablished { .. })) {}
    })
    .await;
    let arrives = async |text: &'static [u8], events: &mut EventReceiver| {
        link.send_unordered(text).await.expect("sent");
        let comes = async {
            loop {
                match events.recv().await.expect("the node lives") {
                    NodeEvent::LinkDatagramReceived { data, .. } if data == text => break,
                    _ => {}
                }
            }
        };
        let while_we_look = Duration::from_millis(500);
        tokio::time::timeout(while_we_look, comes).await.is_ok()
    };
    assert!(arrives(b"before", &mut events).await);
    let no = ForwardDecision::Refuse;
    assert!(nodes.relay.set_forwarded_link(&id, no));
    assert!(!arrives(b"while it is ended", &mut events).await);
    assert_eq!(nodes.relay.forwarded_links()[0].decision, no);
    assert!(nodes.relay.set_forwarded_link(&id, ForwardDecision::ADMIT));
    assert!(arrives(b"after", &mut events).await);
    assert!(!nodes.host.set_forwarded_link(&id, no), "it ends there");

    // Each end's neighbour is the relay, and it is not the one the host knows.
    for end in [&nodes.host, &nodes.caller] {
        assert!(!end.vouch_for_link(&id, None));
        assert!(end.vouched_addresses().is_empty());
    }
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
