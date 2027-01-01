//! A key of the hosts' for all of a link, between real nodes over real sockets
//! (+ciris, `ReticulumNode::set_host_key`).
//!
//! What the two ends of a link make of it, whatever gets lost, overtakes
//! something or is forged, is tested in the core. Here it is that the node says
//! it, that streams go over with the rest though they have a cipher of their
//! own, and what a node does that will not do without.

use std::cell::Cell;
use std::time::{Duration, Instant};

use leviculum_core::node::DirectLinkError;
use leviculum_core::SendError;
use leviculum_std::bulk::{BulkError, BulkIncoming, BulkOptions, BulkWriter};
use leviculum_std::driver::ReticulumNode;
use leviculum_std::HostKeyState::{self, Holds, Sealing, Waiting};
use leviculum_std::{Error, HostKey, LinkId, NodeEvent};

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

use pairs::{Pair, Path, TestNode};

const LIMIT: Duration = Duration::from_secs(60);

async fn within<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, work)
        .await
        .unwrap_or_else(|_| panic!("{what}: not done after {LIMIT:?}"))
}

fn key(secret: u8) -> HostKey {
    HostKey::new([secret; 32])
}

/// A stream from one end to the other, with something on it already.
async fn stream(from: &ReticulumNode, to: &mut BulkIncoming, link: &LinkId) -> BulkWriter {
    let mut stream = within("open", from.open_bulk(link, b""))
        .await
        .expect("open");
    stream.write(vec![0; 100]).await.expect("write");
    let mut taken = within("next", to.next()).await.expect("a stream");
    tokio::spawn(async move { while let Ok(Some(_)) = taken.chunk().await {} });
    stream
}

/// Whether what a stream gets now arrives in that time.
async fn crosses(stream: &mut BulkWriter, node: &ReticulumNode, link: &LinkId, ms: u64) -> bool {
    let delivered = || node.bulk_stats(link).unwrap().delivered_bytes;
    let before = delivered();
    stream.write(vec![0; 10_000]).await.expect("write");
    for _ in 0..ms / 10 {
        tokio::time::sleep(Duration::from_millis(10)).await;
        if delivered() >= before + 10_000 {
            return true;
        }
    }
    false
}

/// What an end hears of its keys until the link holds one of that number.
async fn told(end: &mut TestNode, until: u32) -> Vec<(u32, HostKeyState)> {
    let mut told = Vec::new();
    end.next(Duration::from_secs(20), |event| {
        if let NodeEvent::LinkKeyed { key, state, .. } = event {
            told.push((*key, *state));
        }
        told.last() == Some(&(until, Holds))
    })
    .await
    .unwrap_or_else(|| panic!("told {told:?}"));
    told
}

/// Streams run both ways while the hosts give the link one key and then
/// another, each host in its own time. Nothing waits for the slower one.
async fn streams_go_over_with_the_link(path: Path) {
    let mut pair = Pair::new(path).await;
    let link = pair.link;
    let mut incoming = [&pair.a, &pair.b].map(|end| end.node.bulk_incoming());
    let mut streams = [
        stream(&pair.a.node, &mut incoming[1], &link).await,
        stream(&pair.b.node, &mut incoming[0], &link).await,
    ];
    pair.a.node.set_host_key(&link, 1, &key(7)).unwrap();
    tokio::time::sleep(Duration::from_millis(200)).await;
    assert_eq!(pair.a.node.host_key_state(&link), Some((1, Waiting)));
    assert_eq!(pair.b.node.host_key_state(&link), None);
    for round in 1..=2 {
        for (stream, end) in streams.iter_mut().zip([&pair.a, &pair.b]) {
            assert!(crosses(stream, &end.node, &link, 5_000).await, "{path:?}");
        }
        // The other host, and the next key from that one first.
        let secret = 6 + round as u8;
        let late = &[&pair.b, &pair.a][usize::from(round == 2)].node;
        late.set_host_key(&link, round, &key(secret)).unwrap();
        // The slower one finds the other's word there and goes over at once.
        let told = [
            told(&mut pair.a, round).await,
            told(&mut pair.b, round).await,
        ];
        let slower = &told[usize::from(round == 1)];
        assert_eq!(*slower, [(round, Sealing), (round, Holds)], "{path:?}");
        if round == 1 {
            pair.b.node.set_host_key(&link, 2, &key(8)).unwrap();
        }
    }
    // The first key is out of use a second later, and the link's own long since.
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    for (stream, end) in streams.iter_mut().zip([&pair.a, &pair.b]) {
        assert_eq!(end.node.host_key_state(&link), Some((2, Holds)));
        assert!(crosses(stream, &end.node, &link, 5_000).await, "{path:?}");
        let lost = end.node.bulk_stats(&link).unwrap().lost_bytes;
        assert!(lost == 0 || path == Path::Udp, "{path:?}: {lost}");
    }
    // One for the streams alone changes nothing any more.
    pair.a.node.set_bulk_key(&link, &key(9)).unwrap();
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    for (stream, end) in streams.iter_mut().zip([&pair.a, &pair.b]) {
        assert!(crosses(stream, &end.node, &link, 5_000).await, "{path:?}");
    }
}

/// Two handshakes that cross give the hosts two keys in opposite orders. The
/// link and its streams go over to the same one at both ends.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_hosts_may_get_their_keys_in_opposite_orders() {
    let mut pair = Pair::new(Path::Tcp).await;
    let link = pair.link;
    let mut incoming = [&pair.a, &pair.b].map(|end| end.node.bulk_incoming());
    let mut streams = [
        stream(&pair.a.node, &mut incoming[1], &link).await,
        stream(&pair.b.node, &mut incoming[0], &link).await,
    ];
    for (n_a, n_b) in [(2, 1), (1, 2)] {
        for (end, number) in [(&pair.a, n_a), (&pair.b, n_b)] {
            let secret = key(number as u8);
            end.node.set_host_key(&link, number, &secret).unwrap();
        }
        tokio::time::sleep(Duration::from_millis(100)).await;
        for (stream, end) in streams.iter_mut().zip([&pair.a, &pair.b]) {
            assert!(crosses(stream, &end.node, &link, 5_000).await);
        }
    }
    told(&mut pair.a, 2).await;
    told(&mut pair.b, 2).await;
    tokio::time::sleep(Duration::from_millis(1_500)).await;
    for (stream, end) in streams.iter_mut().zip([&pair.a, &pair.b]) {
        assert!(crosses(stream, &end.node, &link, 5_000).await);
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_go_over_with_the_link_on_every_kind_of_path() {
    tokio::join!(
        streams_go_over_with_the_link(Path::Tcp),
        streams_go_over_with_the_link(Path::Udp),
        streams_go_over_with_the_link(Path::Coded),
        streams_go_over_with_the_link(Path::Relayed),
    );
}

/// A host has the key in the middle of a step of its handshake, where it can wait for
/// nothing. So its node takes it, however much there is to send. And the node's word
/// goes ahead of the answer that gives the other host the key: the link is under it
/// there as soon as that host gives it.
///
/// On one thread, so that no node does anything before this waits.
#[tokio::test]
async fn a_key_is_given_in_the_step_that_makes_it() {
    let mut pair = Pair::new(Path::Tcp).await;
    let link = pair.link;
    let handle = pair.a.node.link_handle(&link);
    let full = (0..10_000).find_map(|_| handle.try_send_unordered(b"waits").err());
    assert!(
        matches!(full, Some(Error::Send(SendError::Busy))),
        "{full:?}"
    );
    pair.a.node.set_host_key(&link, 0, &key(7)).unwrap();
    within("send", handle.send(b"the answer")).await.unwrap();
    let answer = |event: &NodeEvent| matches!(event, NodeEvent::MessageReceived { .. });
    assert!(pair.b.next(LIMIT, answer).await.is_some());
    assert_eq!(pair.a.node.host_key_state(&link), Some((0, Waiting)));
    pair.b.node.set_host_key(&link, 0, &key(7)).unwrap();
    assert_eq!(pair.b.node.host_key_state(&link), Some((0, Sealing)));
    told(&mut pair.a, 0).await;
    told(&mut pair.b, 0).await;
}

/// What a node has to say of a key goes out at once, and not when it looks for work
/// by itself, once a second. That would be just then for two of five at the most.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_says_at_once_that_it_has_a_key() {
    let mut pair = Pair::new(Path::Tcp).await;
    let mut took = Vec::new();
    for number in 1..=5 {
        let pause = Duration::from_millis(300 + 97 * u64::from(number));
        tokio::time::sleep(pause).await;
        let begins = Instant::now();
        for end in [&pair.a, &pair.b] {
            let secret = key(number as u8);
            end.node.set_host_key(&pair.link, number, &secret).unwrap();
        }
        told(&mut pair.a, number).await;
        told(&mut pair.b, number).await;
        took.push(begins.elapsed());
    }
    took.sort();
    assert!(took[2] < Duration::from_millis(100), "{took:?}");
}

/// Two nodes, one of which takes no stream packet under the link's own key. So
/// the other seals its own under the hosts' if one crosses, and goes over
/// neither too early nor too late.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_is_under_the_hosts_key() {
    for strict in [0, 1] {
        let made = Cell::new(0);
        let pair = Pair::with(Path::Tcp, |builder| match made.replace(made.get() + 1) {
            n if n == strict => builder.links_need_host_key(),
            _ => builder,
        })
        .await;
        let link = &pair.link;
        let ends = [&pair.a.node, &pair.b.node];
        let mut incoming = ends.map(|end| end.bulk_incoming());
        let [will_not, other] = [ends[strict], ends[strict ^ 1]];
        assert_eq!(
            will_not.open_bulk(link, b"").await.err(),
            Some(BulkError::NoKey)
        );
        let soon = || BulkOptions::new().within(Duration::from_millis(300));
        let none = other.open_bulk_with(link, b"", soon()).await.err();
        assert_eq!(none, Some(BulkError::Late));
        // Nor does it once it has the key itself and the other one has not.
        will_not.set_host_key(link, 0, &key(7)).unwrap();
        let none = other.open_bulk_with(link, b"", soon()).await.err();
        assert_eq!(none, Some(BulkError::Late));
        other.set_host_key(link, 0, &key(7)).unwrap();
        let mut from_there = stream(other, &mut incoming[strict], link).await;
        assert!(crosses(&mut from_there, other, link, 5_000).await);
        let mut from_here = stream(will_not, &mut incoming[strict ^ 1], link).await;
        assert!(crosses(&mut from_here, will_not, link, 5_000).await);
    }
}

/// Whether the peer, which takes no stream, was asked. That takes some seconds.
async fn asks(pair: &Pair) -> bool {
    let begins = Instant::now();
    let opened = within("open", pair.b.node.open_bulk(&pair.link, b"")).await;
    assert_eq!(opened.err(), Some(BulkError::Unsupported));
    begins.elapsed() > Duration::from_secs(1)
}

/// A peer that answers no stream is left alone for a while, but not if it may
/// have got a key: one for the streams alone at any time, one for the link when
/// the link says so.
async fn a_silent_peer_is_asked_again(for_the_link: bool) {
    let made = Cell::new(0);
    let mut pair = Pair::with(Path::Tcp, |builder| match made.replace(made.get() + 1) {
        0 => builder.bulk_needs_key(),
        _ => builder,
    })
    .await;
    let link = pair.link;
    let mut incoming = pair.a.node.bulk_incoming();
    assert!(asks(&pair).await);
    assert!(!asks(&pair).await);
    if for_the_link {
        pair.b.node.set_host_key(&link, 1, &key(7)).unwrap();
        assert!(asks(&pair).await);
        tokio::time::sleep(Duration::from_millis(1_500)).await;
        assert!(!asks(&pair).await, "the link will say when it is there");
        pair.a.node.set_host_key(&link, 1, &key(7)).unwrap();
        told(&mut pair.b, 1).await;
    } else {
        for end in [&pair.a, &pair.b] {
            end.node.set_bulk_key(&link, &key(7)).unwrap();
        }
    }
    let begins = Instant::now();
    let mut stream = stream(&pair.b.node, &mut incoming, &link).await;
    assert!(crosses(&mut stream, &pair.b.node, &link, 5_000).await);
    assert!(begins.elapsed() < Duration::from_secs(3));
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_that_was_silent_is_asked_again_when_there_is_a_key() {
    tokio::join!(
        a_silent_peer_is_asked_again(false),
        a_silent_peer_is_asked_again(true),
    );
}

/// A node that does without the links' own keys tells no peer an address for a
/// direct path before a link has one of the hosts'. Then the punch goes as ever.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_direct_path_waits_for_the_hosts_key() {
    let strict =
        |builder: leviculum_std::driver::ReticulumNodeBuilder| builder.links_need_host_key();
    let mut pair = Pair::with(Path::Relayed, strict).await;
    let refused = pair.b.node.propose_direct_link(&pair.link).await;
    assert!(
        matches!(refused, Err(Error::DirectLink(DirectLinkError::NoHostKey))),
        "{refused:?}"
    );
    for end in [&pair.b, &pair.a] {
        end.node.set_host_key(&pair.link, 1, &key(7)).unwrap();
    }
    told(&mut pair.b, 1).await;
    told(&mut pair.a, 1).await;
    within("the punch", pair.punch()).await;
}

/// A link that is not up takes no key, and its end is the end of the one it had.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_goes_with_its_link() {
    let mut pair = Pair::new(Path::Tcp).await;
    let link = pair.link;
    let gone = LinkId::new([9; 16]);
    let refused = pair.a.node.set_host_key(&gone, 1, &key(7));
    assert!(matches!(refused, Err(Error::Link(_))), "{refused:?}");
    assert_eq!(pair.a.node.host_key_state(&gone), None);
    for end in [&pair.a, &pair.b] {
        end.node.set_host_key(&link, 1, &key(7)).unwrap();
    }
    told(&mut pair.a, 1).await;
    pair.b.node.close_link(&link).await.unwrap();
    let closed = |event: &NodeEvent| matches!(event, NodeEvent::LinkClosed { .. });
    assert!(pair.a.next(LIMIT, closed).await.is_some());
    for end in [&pair.a, &pair.b] {
        assert_eq!(end.node.host_key_state(&link), None);
        assert!(end.node.set_host_key(&link, 1, &key(7)).is_err());
    }
    assert_eq!(
        format!("{:?}", key(7)),
        "HostKey",
        "it says nothing of itself"
    );
}
