//! What a call over UDP notices of a stranger who floods the socket (+ciris,
//! leviculum#48).
//!
//! Real nodes over UDP on loopback, all in this process. The stranger sends
//! packets of one kind to the socket of the one that takes the call, each
//! different, as fast as the system takes them.
//!
//! - **call**: 200 bytes each 5 ms over the link. How long they took, and how
//!   many never came.
//! - **links**: new links meanwhile, one after the other: how many came up of how
//!   many tried, and how long the middle one took.
//! - **stream**: a bulk stream as fast as it goes, in a run of its own.
//!
//! ```text
//! cargo test --release -p leviculum-std --test udp_flood -- \
//!   --ignored --nocapture
//! SECS=5 PATHS="plain" ONLY="announces"
//! FAKED=250   # so many addresses the stranger says it has
//! THREADS=2   # that flood
//! ```
#![cfg(target_os = "linux")]

use std::net::{Ipv4Addr, SocketAddr, UdpSocket};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leviculum_core::DestinationHash;
use leviculum_std::driver::{LinkHandle, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{LinkDecision, LinkRequest};

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

#[path = "support/flood.rs"]
mod flood;

use flood::{memory, strangers, Kind, Stranger, Talk, KINDS};
use pairs::{join, start, Pair, Path, TestNode};

fn number(name: &str, else_: f64) -> f64 {
    std::env::var(name).map_or(else_, |n| n.parse().expect("a number"))
}

/// `stranger` floods `to` until `stop`, from addresses that are not the nodes'.
/// How many packets the system took.
fn flood(mut stranger: Stranger, to: SocketAddr, stop: &AtomicBool) -> u64 {
    let addresses = number("FAKED", 1.0) as u32;
    let first = u32::from(Ipv4Addr::new(127, 0, 1, 1));
    let from: Vec<UdpSocket> = (0..addresses)
        .map(|n| UdpSocket::bind((Ipv4Addr::from(first + n), 0)).expect("an address"))
        .collect();
    let mut sent = 0;
    for from in from.iter().cycle() {
        if stop.load(Ordering::Relaxed) {
            break;
        }
        match stranger.say() {
            Some(packet) => sent += u64::from(from.send_to(&packet, to).is_ok()),
            None => std::thread::sleep(Duration::from_millis(10)),
        }
    }
    sent
}

/// Where `node` hears from `other` on their direct path: the address `other`
/// has there.
async fn address_of(other: &mut TestNode, node: &TestNode) -> SocketAddr {
    let seen = Arc::new(Mutex::new(None));
    let sees = Arc::clone(&seen);
    let rule = move |request: &LinkRequest| {
        *sees.lock().unwrap() = request.remote_addr;
        LinkDecision::Accept
    };
    node.node.set_link_admission(Some(Box::new(rule)));
    for _ in 0..5 {
        let _ = join(node, other).await;
        if let Some(addr) = *seen.lock().unwrap() {
            return addr;
        }
    }
    panic!("no link over the direct path");
}

struct World {
    a: ReticulumNode,
    b: ReticulumNode,
    /// What `a` is called.
    dest: DestinationHash,
    key: [u8; 32],
    link: Arc<LinkHandle>,
    call: Arc<Talk>,
    /// Where `a` takes its packets.
    socket: SocketAddr,
    announces: Vec<Vec<u8>>,
    _others: Option<TestNode>,
    _storage: Vec<tempfile::TempDir>,
}

impl World {
    async fn new(path: &str, announces: usize) -> World {
        let (a, b, relay, link, dest, socket) = match path {
            "plain" => {
                // port-handoff: each end is told the other's before either has it.
                let port = || port_alloc::try_free_udp_port().expect("a port");
                let [at_a, at_b] =
                    [port(), port()].map(|port| SocketAddr::from(([127, 0, 0, 1], port)));
                let end = |here, there| {
                    let end = ReticulumNodeBuilder::new().enable_transport(false);
                    start(end.add_udp_interface(here, there))
                };
                let (a, mut b) = (end(at_a, at_b).await, end(at_b, at_a).await);
                tokio::time::sleep(Duration::from_millis(300)).await;
                let (link, dest) = join(&a, &mut b).await;
                (a, b, None, link, dest, at_a)
            }
            _ => {
                let mut pair = Pair::new(Path::Direct).await;
                let socket = address_of(&mut pair.a, &pair.b).await;
                (pair.a, pair.b, pair.relay, pair.handle, pair.dest, socket)
            }
        };
        let call = Arc::new(Talk::default());
        let mut storage = Vec::new();
        let mut hears = |node: TestNode, talk: &Arc<Talk>| {
            let (node, events, dir) = node.split();
            talk.listen(events);
            storage.push(dir);
            node
        };
        let quiet = Arc::new(Talk::default());
        let (a, b) = (hears(a, &call), hears(b, &quiet));
        let key = b.get_identity(&dest).expect("known").public_key_bytes()[32..].to_vec();
        World {
            a,
            b,
            dest,
            key: key.try_into().unwrap(),
            link: Arc::new(link),
            call,
            socket,
            announces: strangers(announces),
            _others: relay,
            _storage: storage,
        }
    }

    fn floods(&self, kind: Kind, stop: &Arc<AtomicBool>) -> Vec<tokio::task::JoinHandle<u64>> {
        let threads = 0..number("THREADS", 1.0) as usize;
        let to = self.socket;
        let floods = threads.map(|_| {
            let known = self.dest.into_bytes();
            let relay = self.a.identity_hash();
            let stranger = Stranger::new(kind, relay, known, known, self.announces.clone());
            let stop = Arc::clone(stop);
            tokio::task::spawn_blocking(move || flood(stranger, to, &stop))
        });
        floods.collect()
    }

    /// New links until `stop`: how long each took, in ms, or none.
    async fn links(&self, stop: &AtomicBool) -> Vec<Option<f64>> {
        let mut took = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            let since = Instant::now();
            let up = async {
                let link = self.b.connect(&self.dest, &self.key).await.ok()?;
                let up = self.b.await_link_established(link.link_id()).await;
                up.ok().map(|_| link)
            };
            let link = tokio::time::timeout(Duration::from_secs(3), up).await;
            let link = link.ok().flatten();
            took.push(link.as_ref().map(|_| since.elapsed().as_secs_f64() * 1e3));
            if let Some(mut link) = link {
                let _ = link.close().await;
            }
            tokio::time::sleep(Duration::from_millis(100)).await;
        }
        took
    }

    async fn stream(&self, kind: Kind, secs: f64) -> String {
        let stop = Arc::new(AtomicBool::new(false));
        let floods = self.floods(kind, &stop);
        let mut reader = self.a.bulk_incoming();
        let opened = self.b.open_bulk(self.link.link_id(), &[0]).await;
        let told = match opened {
            Err(why) => why.to_string(),
            Ok(mut stream) => {
                let got = Arc::new(AtomicU64::new(0));
                let into = Arc::clone(&got);
                let since = Instant::now();
                let reading = tokio::spawn(async move {
                    let Some(mut stream) = reader.next().await else {
                        return;
                    };
                    while let Ok(Some(chunk)) = stream.chunk().await {
                        into.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                    }
                });
                let piece = vec![0xB7; 1 << 18];
                while since.elapsed().as_secs_f64() < secs {
                    let left = (secs - since.elapsed().as_secs_f64()).max(0.0);
                    let write = stream.write(piece.clone());
                    if let Ok(Err(why)) =
                        tokio::time::timeout(Duration::from_secs_f64(left), write).await
                    {
                        eprintln!("the stream ended: {why}");
                        break;
                    }
                }
                let bits = got.load(Ordering::Relaxed) as f64 * 8.0;
                reading.abort();
                format!("{:.0}", bits / 1e6 / since.elapsed().as_secs_f64())
            }
        };
        stop.store(true, Ordering::Relaxed);
        for flood in floods {
            flood.await.expect("a flood");
        }
        told
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
async fn a_call_over_udp_under_a_flood() {
    let secs = number("SECS", 4.0);
    let only = std::env::var("ONLY").unwrap_or_default().to_lowercase();
    let paths = std::env::var("PATHS").unwrap_or("plain direct".into());
    println!(
        "{:<7} {:<26} {:>7} {:>28} {:>18} {:>8} {:>7}",
        "path",
        "the stranger sends",
        "k/s",
        "call ms: 1/2 19/20 all lost",
        "links",
        "stream",
        "memory"
    );
    for path in paths.split_whitespace() {
        for kind in KINDS {
            let name = format!("{kind:?}");
            if !name.to_lowercase().contains(&only) && kind != Kind::Nothing {
                continue;
            }
            // Those are for whoever passes something on.
            if name.contains("OneOfThem") {
                continue;
            }
            let world = World::new(path, 40_000).await;
            let before = memory();
            let stop = Arc::new(AtomicBool::new(false));
            let floods = world.floods(kind, &stop);
            let talk = Arc::clone(&world.call).say(Arc::clone(&world.link), Arc::clone(&stop));
            let talk = tokio::spawn(talk);
            let until = Arc::clone(&stop);
            let clock = tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs_f64(secs)).await;
                until.store(true, Ordering::Relaxed);
            });
            let links = world.links(&stop).await;
            clock.await.expect("the clock");
            talk.await.expect("the call");
            let mut sent = 0;
            for flood in floods {
                sent += flood.await.expect("a flood");
            }
            let grew = memory() - before;
            tokio::time::sleep(Duration::from_millis(1_000)).await;
            let (half, most, all, lost) = world.call.told();
            let mut took: Vec<f64> = links.iter().flatten().copied().collect();
            took.sort_by(f64::total_cmp);
            let middle = took.get(took.len() / 2).copied().unwrap_or(f64::NAN);
            let up = format!("{} of {} {middle:.0} ms", took.len(), links.len());
            let stream = world.stream(kind, secs).await;
            println!(
                "{path:<7} {name:<26} {:>7.0} {:>28} {up:>18} {stream:>8} {grew:>4.0} MB",
                sent as f64 / secs / 1e3,
                format!("{half:.2} {most:.2} {all:.1} {lost}"),
            );
        }
    }
}
