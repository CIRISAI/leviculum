//! What the users of a relay notice of a stranger who floods it (+ciris,
//! leviculum#48).
//!
//! Real nodes over TCP on loopback, all in this process. Two have a link through
//! the relay, a third has one with the relay itself, and a stranger writes frames
//! of one kind, each different, as fast as the relay takes them.
//!
//! - **call**: 200 bytes each 5 ms over the link through the relay. How long
//!   they took, and how many never came.
//! - **its own**: the same for the relay itself, from its neighbour.
//! - **stream**: a bulk stream through the relay as fast as it goes, in a run of
//!   its own.
//! - **others got**: what the relay had to say to its neighbour meanwhile.
//! - **reached it**: what came to the one that takes the call.
//! - **dials**: how often the stranger connected. It has an address of its own,
//!   and as soon as the relay ends its connection it dials again.
//!
//! ```text
//! cargo test --release -p leviculum-std --test relay_flood -- \
//!   --ignored --nocapture
//! SECS=5 ONLY="announces"
//! DOWN=20     # Mbit/s from the relay to the one that takes the call
//! LIMITS=off  # no limit for a neighbour, and nobody is blocked
//! ```

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::framing::hdlc::append_frame;
use leviculum_core::DestinationHash;
use leviculum_std::bulk::BulkError;
use leviculum_std::driver::{LinkHandle, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::PeerLimits;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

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
use pairs::{join, start, TestNode};

/// Where the stranger is, as its connections say.
const ITS_ADDRESS: [u8; 4] = [127, 0, 0, 9];

/// What a stranger got rid of.
#[derive(Default)]
struct Flood {
    frames: u64,
    bytes: u64,
    dials: u64,
}

impl Flood {
    /// `stranger` floods the relay until `stop`, and dials again when the relay
    /// has thrown it out.
    fn of(mut stranger: Stranger, relay: SocketAddr, stop: &AtomicBool) -> Flood {
        let mut flood = Flood::default();
        while !stop.load(Ordering::Relaxed) {
            let line = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None);
            let line = line.expect("socket");
            let here = SocketAddr::from((ITS_ADDRESS, 0)); // port-handoff: any
            line.bind(&here.into()).expect("bind");
            flood.dials += 1;
            if line.connect(&relay.into()).is_ok() {
                flood.goes_over(line.into(), &mut stranger, stop);
            }
        }
        flood
    }

    fn goes_over(&mut self, mut line: TcpStream, stranger: &mut Stranger, stop: &AtomicBool) {
        line.set_write_timeout(Some(Duration::from_millis(50)))
            .expect("write timeout");
        let mut answers = line.try_clone().expect("the other half");
        let reader = std::thread::spawn(move || {
            let mut heard = vec![0; 65_536];
            while matches!(answers.read(&mut heard), Ok(1..)) {}
        });
        let mut batch = Vec::new();
        'open: while !stop.load(Ordering::Relaxed) {
            batch.clear();
            let mut said = 0;
            while batch.len() < 32_768 {
                let Some(packet) = stranger.say() else { break };
                append_frame(&packet, &mut batch);
                said += 1;
            }
            if batch.is_empty() {
                std::thread::sleep(Duration::from_millis(10));
                continue;
            }
            let mut left = &batch[..];
            while !left.is_empty() && !stop.load(Ordering::Relaxed) {
                match line.write(left) {
                    Ok(written) => left = &left[written..],
                    Err(e) if matches!(e.kind(), ErrorKind::WouldBlock | ErrorKind::TimedOut) => {}
                    Err(_) => break 'open,
                }
            }
            self.frames += said;
            self.bytes += (batch.len() - left.len()) as u64;
        }
        let _ = line.shutdown(Shutdown::Both);
        let _ = reader.join();
    }
}

/// The two ends of the call, the relay, and its neighbour.
struct World {
    a: ReticulumNode,
    b: ReticulumNode,
    relay: ReticulumNode,
    neighbour: ReticulumNode,
    /// What `a` is called for the call, and what the relay is called.
    dest: DestinationHash,
    own_dest: DestinationHash,
    link: Arc<LinkHandle>,
    call: Arc<Talk>,
    own_link: Arc<LinkHandle>,
    own: Arc<Talk>,
    announces: Vec<Vec<u8>>,
    _storage: Vec<tempfile::TempDir>,
}

/// A line to `to` that carries `mbit` Mbit/s toward whoever dials the address it
/// has here, in segments as on the internet. What comes faster waits on the other
/// side.
async fn slow_line(to: SocketAddr, mbit: f64) -> SocketAddr {
    let listener = TcpListener::bind(ports::LOOPBACK_ANY_PORT)
        .await
        .expect("bind");
    let here = listener.local_addr().expect("address");
    tokio::spawn(async move {
        while let Ok((near, _)) = listener.accept().await {
            let far = socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None);
            let far = far.expect("socket");
            far.set_recv_buffer_size(32 * 1024).expect("buffer");
            far.set_tcp_mss(1_460).expect("segment size");
            far.connect(&to.into()).expect("connect");
            far.set_nonblocking(true).expect("nonblocking");
            let far = tokio::net::TcpStream::from_std(far.into()).expect("tokio's");
            let (mut from_near, mut to_near) = near.into_split();
            let (mut from_far, mut to_far) = far.into_split();
            tokio::spawn(async move { tokio::io::copy(&mut from_near, &mut to_far).await });
            tokio::spawn(async move {
                let mut heard = [0; 1_460];
                let mut free_at = tokio::time::Instant::now();
                while let Ok(len @ 1..) = from_far.read(&mut heard).await {
                    if to_near.write_all(&heard[..len]).await.is_err() {
                        return;
                    }
                    let takes = Duration::from_secs_f64(len as f64 * 8.0 / 1e6 / mbit);
                    // What a late timer has cost is made up for.
                    let slept = tokio::time::Instant::now() - Duration::from_millis(5);
                    free_at = free_at.max(slept) + takes;
                    tokio::time::sleep_until(free_at).await;
                }
            });
        }
    });
    here
}

impl World {
    async fn new(announces: usize) -> World {
        let end = || ReticulumNodeBuilder::new();
        // The stranger's address is a private one too.
        let limits = match std::env::var("LIMITS").as_deref() {
            Ok("off") => PeerLimits::new().key_work(0),
            _ => PeerLimits::new().private_addresses(true),
        };
        let relay = end().enable_transport(true).peer_limits(limits);
        let relay = start(relay.add_tcp_server(ports::LOOPBACK_ANY_PORT)).await;
        let to = ports::bound_tcp_addr(&relay.node.tcp_listen_addrs());
        let of_a = match std::env::var("DOWN") {
            Ok(mbit) => slow_line(to, mbit.parse().expect("a number")).await,
            Err(_) => to,
        };
        let leaf = |to| start(end().enable_transport(false).add_tcp_client(to));
        let (a, mut b, mut neighbour) = (leaf(of_a).await, leaf(to).await, leaf(to).await);
        tokio::time::sleep(Duration::from_millis(600)).await;
        let (link, dest) = join(&a, &mut b).await;
        let (own_link, own_dest) = join(&relay, &mut neighbour).await;

        let [call, own, quiet] = [(); 3].map(|()| Arc::new(Talk::default()));
        let mut storage = Vec::new();
        let mut hears = |node: TestNode, talk: &Arc<Talk>| {
            let (node, events, dir) = node.split();
            talk.listen(events);
            storage.push(dir);
            node
        };
        World {
            a: hears(a, &call),
            b: hears(b, &quiet),
            relay: hears(relay, &own),
            neighbour: hears(neighbour, &quiet),
            dest,
            own_dest,
            link: Arc::new(link),
            call,
            own_link: Arc::new(own_link),
            own,
            announces: strangers(announces),
            _storage: storage,
        }
    }

    fn addr(&self) -> SocketAddr {
        ports::bound_tcp_addr(&self.relay.tcp_listen_addrs())
    }

    fn stranger(&self, kind: Kind) -> Stranger {
        Stranger::new(
            kind,
            self.relay.identity_hash(),
            self.dest.into_bytes(),
            self.own_dest.into_bytes(),
            self.announces.clone(),
        )
    }

    /// Both talks for `secs` while the stranger does its worst. What it got
    /// through, and what the neighbour and `a` were told meanwhile in bytes.
    async fn talk_through(&self, kind: Kind, secs: f64) -> (Flood, [u64; 2]) {
        let stop = Arc::new(AtomicBool::new(false));
        let heard = || {
            [&self.neighbour, &self.a].map(|node| -> u64 {
                let stats = node.interface_stats();
                stats.iter().map(|on| on.rx_bytes).sum()
            })
        };
        let before = heard();
        let (stranger, addr, until) = (self.stranger(kind), self.addr(), Arc::clone(&stop));
        let flood = tokio::task::spawn_blocking(move || Flood::of(stranger, addr, &until));
        let talks = [(&self.call, &self.link), (&self.own, &self.own_link)];
        let talks = talks.map(|(talk, link)| {
            tokio::spawn(Arc::clone(talk).say(Arc::clone(link), Arc::clone(&stop)))
        });
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        stop.store(true, Ordering::Relaxed);
        for talk in talks {
            talk.await.expect("a talk");
        }
        let flood = flood.await.expect("the flood");
        let now = heard();
        let told = [now[0] - before[0], now[1] - before[1]];
        // For what is still on its way.
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        (flood, told)
    }

    /// A stream through the relay for `secs`, in Mbit/s, or why there is none.
    async fn stream_through(&self, kind: Kind, secs: f64) -> Result<f64, BulkError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (stranger, addr, until) = (self.stranger(kind), self.addr(), Arc::clone(&stop));
        let flood = tokio::task::spawn_blocking(move || Flood::of(stranger, addr, &until));
        let mut reader = self.a.bulk_incoming();
        let stream = self.b.open_bulk(self.link.link_id(), &[0]);
        let mut stream = match stream.await {
            Ok(stream) => stream,
            Err(why) => {
                stop.store(true, Ordering::Relaxed);
                flood.await.expect("the flood");
                return Err(why);
            }
        };
        let got = Arc::new(AtomicU64::new(0));
        let into = Arc::clone(&got);
        let since = Instant::now();
        let reading = tokio::spawn(async move {
            let mut stream = reader.next().await.expect("the stream");
            while let Ok(Some(chunk)) = stream.chunk().await {
                into.fetch_add(chunk.len() as u64, Ordering::Relaxed);
            }
        });
        let piece = vec![0xB7; 1 << 20];
        while since.elapsed().as_secs_f64() < secs {
            let write = stream.write(piece.clone());
            let left = Duration::from_secs_f64((secs - since.elapsed().as_secs_f64()).max(0.0));
            if let Ok(Err(why)) = tokio::time::timeout(left, write).await {
                eprintln!("the stream ended: {why}");
                break;
            }
        }
        let mbit = got.load(Ordering::Relaxed) as f64 * 8.0 / 1e6 / since.elapsed().as_secs_f64();
        stop.store(true, Ordering::Relaxed);
        flood.await.expect("the flood");
        drop(stream);
        reading.abort();
        tokio::time::sleep(Duration::from_millis(300)).await;
        Ok(mbit)
    }
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
async fn a_relay_under_a_flood() {
    let secs = std::env::var("SECS").map_or(4.0, |s| s.parse().expect("a number"));
    let only = std::env::var("ONLY").unwrap_or_default().to_lowercase();
    println!(
        "{:<26} {:>18} {:>26} {:>26} {:>9} {:>11} {:>8} {:>12} {:>7}",
        "the stranger sends",
        "k/s   Mbit/s",
        "call ms: 1/2 19/20 all lost",
        "its own ms",
        "stream",
        "others got",
        "memory",
        "reached it",
        "dials"
    );
    for kind in KINDS {
        let name = format!("{kind:?}");
        if !name.to_lowercase().contains(&only) && kind != Kind::Nothing {
            continue;
        }
        let world = World::new(40_000).await;
        let before = memory();
        let (flood, told) = world.talk_through(kind, secs).await;
        let grew = memory() - before;
        let line = |talk: &Talk| {
            let (half, most, all, lost) = talk.told();
            format!("{half:.2} {most:.2} {all:.1} {lost}")
        };
        let (call, own) = (line(&world.call), line(&world.own));
        print!(
            "{name:<26} {:>7.0} {:>8.0} {call:>28} {own:>28}",
            flood.frames as f64 / secs / 1e3,
            flood.bytes as f64 * 8.0 / secs / 1e6,
        );
        let stream = match world.stream_through(kind, secs).await {
            Ok(mbit) => format!("{mbit:.0}"),
            Err(why) => why.to_string(),
        };
        let [others, it] = told.map(|bytes| bytes as f64 / secs);
        println!(
            " {stream:>9} {others:>8.0} B/s {grew:>5.0} MB {:>5.0} Mbit/s {:>7}",
            it * 8.0 / 1e6,
            flood.dials
        );
    }
}
