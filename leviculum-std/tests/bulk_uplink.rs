//! Bulk streams at a node that was told what its uplink takes, or finds it out
//! (+ciris): how large its packets are, who goes first, and what a call gets
//! beside a file.
//!
//! These tests judge how long things take. So they are a program of their own, in
//! which one runs after the other. Beside others that send as fast as they can
//! they would say how busy a slow machine is, and not what the node does.

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leviculum_std::bulk::{BulkIncoming, BulkOptions};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::LinkId;
use tokio::net::UdpSocket;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

use pairs::{whole, within, Pair, Path, Star, LIMIT};

/// Held by the test that runs.
static MACHINE: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

/// Send `len` bytes over `link` each `every`, `count` times, as a call does its
/// pictures. Says how long each took from its time until it was there whole.
async fn pictures(
    (node, link): (&ReticulumNode, &LinkId),
    mut incoming: BulkIncoming,
    (len, every, count): (usize, Duration, u32),
) -> Vec<Duration> {
    let start = Instant::now();
    let send = async {
        let options = BulkOptions::new().priority(1).group(1);
        let all = (0..count).map(|n| async move {
            tokio::time::sleep_until((start + every * n).into()).await;
            let meta = n.to_be_bytes();
            let mut stream = node.open_bulk_with(link, &meta, options).await?;
            stream.write(vec![1; len]).await?;
            stream.finish().await
        });
        futures::future::try_join_all(all).await.unwrap();
    };
    let take = async {
        let mut took = vec![Duration::MAX; count as usize];
        for _ in 0..count {
            let stream = incoming.next().await.unwrap();
            let n = u32::from_be_bytes(stream.meta().try_into().unwrap());
            assert_eq!(whole(stream).await.len(), len);
            took[n as usize] = start.elapsed() - every * n;
        }
        took
    };
    within("the pictures", async { tokio::join!(send, take) })
        .await
        .1
}

/// What is urgent waits for all of the packet before it. So none is larger than
/// what an uplink takes in a moment, once the node was told how much that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packet_is_no_larger_than_the_uplink_likes() {
    let _machine = MACHINE.lock().await;
    let pair = Pair::new(Path::Tcp).await;
    let node = &pair.a.node;
    let mut incoming = pair.b.node.bulk_incoming();
    let mut sizes = vec![];
    for rate in [None, Some(20_000_000), None] {
        node.set_egress_rate(rate);
        let before = node.bulk_stats(&pair.link).unwrap_or_default();
        let send = async {
            let mut stream = node.open_bulk(&pair.link, b"").await?;
            stream.write(vec![1; 1_000_000]).await?;
            stream.finish().await
        };
        let take = async { whole(incoming.next().await.unwrap()).await.len() };
        let done = within("a file", async { tokio::join!(send, take) }).await;
        assert_eq!(done, (Ok(()), 1_000_000));
        let now = node.bulk_stats(&pair.link).unwrap();
        let packets = now.sent_packets - before.sent_packets;
        sizes.push((now.sent_bytes - before.sent_bytes) / packets);
    }
    // 2.5 ms of it are 6,250 bytes.
    assert!((5_000..=6_250).contains(&sizes[1]), "{sizes:?}");
    assert!(sizes[0] > 7_000 && sizes[2] > 10_000, "{sizes:?}");
}

/// Stands on the way from the node at `own` to the one at `other`, and passes on
/// what both send, after 15 ms. What `own` sends goes through a line that takes
/// `rate` bits a second, `free` says when it has nothing more to do, and there may
/// be more ways that go through the same.
async fn a_slow_line(
    own: SocketAddr,
    other: SocketAddr,
    rate: u64,
    free: Arc<Mutex<Instant>>,
) -> SocketAddr {
    const WAY: Duration = Duration::from_millis(15);
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
    let at = socket.local_addr().unwrap();
    let goes_to = |to: SocketAddr| {
        let socket = Arc::clone(&socket);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
        tokio::spawn(async move {
            while let Some((when, packet)) = rx.recv().await {
                tokio::time::sleep_until(when.into()).await;
                let _ = socket.send_to(&packet, to).await;
            }
        });
        tx
    };
    let (there, back) = (goes_to(other), goes_to(own));
    tokio::spawn(async move {
        let mut packet = [0; 2_048];
        loop {
            let Ok((len, from)) = socket.recv_from(&mut packet).await else {
                tokio::task::yield_now().await;
                continue;
            };
            let now = Instant::now();
            let (way, through) = match from == own {
                true => {
                    let mut free = free.lock().unwrap();
                    let takes = Duration::from_nanos(len as u64 * 8 * 1_000_000_000 / rate);
                    *free = now.max(*free) + takes;
                    (&there, *free)
                }
                false => (&back, now),
            };
            if way.send((through + WAY, packet[..len].to_vec())).is_err() {
                return;
            }
        }
    });
    at
}

/// A node that is asked to finds out how much its line takes when it sends files
/// to several others, and sends a little less than that from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_finds_out_what_its_uplink_takes() {
    let _machine = MACHINE.lock().await;
    const RATE: u64 = 8_000_000;
    let end = || ReticulumNodeBuilder::new().enable_transport(false);
    let free = Arc::new(Mutex::new(Instant::now()));
    let mut middle = end();
    let mut nodes = Vec::new();
    for _ in 0..3 {
        // port-handoff: whoever stands between has to know both.
        let port = || port_alloc::try_free_udp_port().expect("a free UDP port");
        let [own, other] = [(); 2].map(|()| SocketAddr::from(([127, 0, 0, 1], port())));
        let line = a_slow_line(own, other, RATE, Arc::clone(&free)).await;
        middle = middle.add_udp_interface(own, line);
        nodes.push(pairs::start(end().add_udp_interface(other, line)).await);
    }
    let mut middle = pairs::start(middle).await;
    let mut links = Vec::new();
    for node in &nodes {
        links.push(*pairs::join(node, &mut middle).await.0.link_id());
    }
    let node = &middle.node;
    assert_eq!(node.egress_rate(), None);
    node.find_egress_rate(true);
    let send = links.iter().map(|link| async move {
        let mut file = node.open_bulk(link, b"").await.expect("open");
        while file.write(vec![7; 20_000]).await.is_ok() {}
    });
    let take = nodes.iter().map(|other| async {
        let mut file = other.node.bulk_incoming().next().await.unwrap();
        while file.chunk().await.unwrap().is_some() {}
    });
    let found = async {
        let is_found = |rate: u64| (RATE * 7 / 10..RATE).contains(&rate);
        while !node.egress_rate().is_some_and(is_found) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let files = futures::future::join(
        futures::future::join_all(send),
        futures::future::join_all(take),
    );
    within(
        "the rate",
        futures::future::select(pin!(found), pin!(files)),
    )
    .await;
    node.find_egress_rate(false);
    assert_eq!(node.egress_rate(), None);
}

/// A node sends one peer a file and another peer pictures. They share its
/// uplink, and the pictures get what they need of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_to_one_peer_makes_room_for_pictures_to_another() {
    let _machine = MACHINE.lock().await;
    let star = Star::new(2).await;
    let node = &star.middle.node;
    // Pictures take 12 Mbit/s of it.
    node.set_egress_rate(Some(20_000_000));
    let link = |n: usize| *star.others[n].1.link_id();
    let mut files = star.others[0].0.node.bulk_incoming();
    let incoming = star.others[1].0.node.bulk_incoming();

    let file = async {
        let options = BulkOptions::new().priority(3);
        let mut stream = node.open_bulk_with(&link(0), b"", options).await.unwrap();
        loop {
            stream.write(vec![7; 100_000]).await.unwrap();
        }
    };
    let take_file = async {
        let mut stream = files.next().await.unwrap();
        while stream.chunk().await.unwrap().is_some() {}
    };
    let start = Instant::now();
    let (link_1, kind) = (link(1), (50_000, Duration::from_millis(33), 180));
    let mut last = tokio::select! {
        took = pictures((node, &link_1), incoming, kind) => took[90..].to_vec(),
        _ = async { tokio::join!(file, take_file) } => unreachable!(),
    };
    last.sort();
    let [sent, call] = [link(0), link_1].map(|link| node.bulk_stats(&link).unwrap());
    println!(
        "pictures after {:?} at the most, {:?} in the middle; the file: {sent:?}, the call: {call:?}",
        last.last(),
        last[last.len() / 2]
    );
    assert!(
        last[last.len() / 2] < Duration::from_millis(120),
        "{last:?}"
    );
    // And the file gets what they leave.
    let rate = sent.delivered_bytes as f64 * 8.0 / start.elapsed().as_secs_f64();
    assert!(rate > 3e6, "{rate} bit/s");
}

/// A call that needs half of the rate gets it, however late the machine's timer
/// wakes the node: on Windows by up to 16 ms, in which a good part of a picture
/// would leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pictures_come_in_time_at_a_set_rate() {
    let _machine = MACHINE.lock().await;
    let pair = Pair::new(Path::Tcp).await;
    let (node, incoming) = (&pair.a.node, pair.b.node.bulk_incoming());
    node.set_egress_rate(Some(8_000_000));
    let kind = (20_000, Duration::from_millis(40), 75);
    let mut took = pictures((node, &pair.link), incoming, kind).await;
    took.sort();
    let [middle, longest] = [took.len() / 2, took.len() - 1].map(|at| took[at]);
    println!("pictures after {middle:?} in the middle, {longest:?} at the most");
    // The rate lets one through in 20 ms.
    assert!(middle > Duration::from_millis(15), "no rate: {took:?}");
    assert!(middle < Duration::from_millis(80), "{took:?}");
}

/// A file keeps the queue of a slow uplink full. A link that has something to send
/// now and then gets its turn all the same, each time at once: not only when its
/// session wakes for its report, once a second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_that_was_idle_gets_its_turn_beside_a_file() {
    let _machine = MACHINE.lock().await;
    let star = Star::new(2).await;
    let node = &star.middle.node;
    node.set_egress_rate(Some(4_000_000));
    let link = |n: usize| *star.others[n].1.link_id();
    let mut files = star.others[0].0.node.bulk_incoming();
    let mut words = star.others[1].0.node.bulk_incoming();
    let file = async {
        let mut stream = node.open_bulk(&link(0), b"").await.unwrap();
        loop {
            stream.write(vec![7; 100_000]).await.unwrap();
        }
    };
    let take_file = async {
        let mut stream = files.next().await.unwrap();
        while stream.chunk().await.unwrap().is_some() {}
    };
    let word = async {
        let mut took = vec![];
        for n in 0..11 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let began = Instant::now();
            let send = async {
                let mut stream = node.open_bulk(&link(1), b"").await?;
                stream.write(vec![n; 5_000]).await?;
                stream.finish().await
            };
            let take = async { whole(words.next().await.unwrap()).await };
            let both = async { tokio::join!(send, take) };
            assert_eq!(both.await, (Ok(()), vec![n; 5_000]));
            took.push(began.elapsed());
        }
        took.sort();
        assert!(took[5] < Duration::from_millis(500), "{took:?}");
    };
    tokio::select! {
        () = word => {}
        _ = async { tokio::join!(file, take_file) } => unreachable!(),
    }
}

/// Streams on more links than there are threads for them all wait for a slow
/// uplink. None of them keeps the others from it, or what empties the queue
/// from its work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_links_share_a_slow_uplink() {
    let _machine = MACHINE.lock().await;
    const LEN: usize = 200_000;
    let star = Star::new(6).await;
    let node = &star.middle.node;
    // All six take 2.4 seconds.
    node.set_egress_rate(Some(4_000_000));
    let files = star.others.iter().map(|(other, handle)| async move {
        let mut incoming = other.node.bulk_incoming();
        let send = async {
            let mut stream = node.open_bulk(handle.link_id(), b"").await?;
            stream.write(vec![3; LEN]).await?;
            stream.finish().await
        };
        let take = async { whole(incoming.next().await.unwrap()).await.len() };
        tokio::join!(send, take)
    });
    let stats = || [0, 1, 2, 3, 4, 5].map(|n| node.bulk_stats(star.others[n].1.link_id()));
    let (mut waiting, mut rtt_us) = (0, 0);
    let look = async {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            waiting = waiting.max(node.egress_depth().total_bytes());
            let rtts = stats().map(|stats| stats.map_or(0, |stats| stats.rtt_us));
            rtt_us = rtt_us.max(*rtts.iter().min().unwrap());
        }
    };
    let at = Instant::now();
    let done = async {
        tokio::select! {
            done = futures::future::join_all(files) => done,
            () = look => unreachable!(),
        }
    };
    let done = tokio::time::timeout(LIMIT / 3, done).await;
    let done =
        done.unwrap_or_else(|_| panic!("not done: {:?} {:#?}", node.egress_depth(), stats()));
    for (sent, got) in done {
        assert_eq!((sent, got), (Ok(()), LEN));
    }
    let took = at.elapsed();
    assert!(
        took > Duration::from_secs(2),
        "faster than allowed: {took:?}"
    );
    // One packet of each link, however slow the uplink is. Their turns take
    // 200 ms, which no session takes for its path's.
    assert!(waiting < 6 * 17_000, "{waiting} bytes waited in the node");
    assert!(rtt_us < 60_000, "round trips of {rtt_us} us");
}
