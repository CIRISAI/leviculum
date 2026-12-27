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
//!
//! ```text
//! cargo test --release -p leviculum-std --test relay_flood -- \
//!   --ignored --nocapture
//! SECS=5 ONLY="announces"
//! DOWN=20     # Mbit/s from the relay to the one that takes the call
//! ```

use std::io::{ErrorKind, Read, Write};
use std::net::{Shutdown, SocketAddr, TcpStream};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use leviculum_core::constants::MTU;
use leviculum_core::framing::hdlc::append_frame;
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity};
use leviculum_std::bulk::BulkError;
use leviculum_std::driver::{LinkHandle, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{EventReceiver, NodeEvent};
use rand_core::{OsRng, RngCore};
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

use pairs::{join, start, TestNode};

type Hash = [u8; 16];

/// What a stranger sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Nothing,
    /// To pass on, for a destination that the relay does not know.
    Packets,
    /// Sealed for the one that takes the call, or so they look.
    PacketsForOneOfThem,
    PacketsForTheRelay,
    LinkRequests,
    LinkRequestsToOneOfThem,
    LinkRequestsToTheRelay,
    /// Of links that the relay does not know.
    LinkPackets,
    Announces,
    /// With a signature that does not fit.
    ForgedAnnounces,
    /// For the paths to destinations that nobody knows.
    Questions,
    QuestionsForOneOfThem,
    /// No packets at all.
    Noise,
}

const KINDS: [Kind; 13] = [
    Kind::Nothing,
    Kind::Packets,
    Kind::PacketsForOneOfThem,
    Kind::PacketsForTheRelay,
    Kind::LinkRequests,
    Kind::LinkRequestsToOneOfThem,
    Kind::LinkRequestsToTheRelay,
    Kind::LinkPackets,
    Kind::Announces,
    Kind::ForgedAnnounces,
    Kind::Questions,
    Kind::QuestionsForOneOfThem,
    Kind::Noise,
];

struct Stranger {
    kind: Kind,
    relay: Hash,
    /// The one that takes the call.
    known: Hash,
    /// The relay's own.
    own: Hash,
    /// Where questions for a path go.
    asks: Hash,
    announces: Vec<Vec<u8>>,
    /// How many it has sent of them.
    sent: usize,
    dice: u64,
}

impl Stranger {
    fn random<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        for part in bytes.chunks_mut(8) {
            self.dice ^= self.dice << 13;
            self.dice ^= self.dice >> 7;
            self.dice ^= self.dice << 17;
            part.copy_from_slice(&self.dice.to_le_bytes()[..part.len()]);
        }
        bytes
    }

    fn packet(&self, packet_type: PacketType, to: Hash, dest_type: DestinationType) -> Packet {
        let relayed = dest_type == DestinationType::Single && to != self.own;
        Packet {
            flags: PacketFlags {
                ifac_flag: false,
                header_type: [HeaderType::Type1, HeaderType::Type2][usize::from(relayed)],
                context_flag: false,
                transport_type: [TransportType::Broadcast, TransportType::Transport]
                    [usize::from(relayed)],
                dest_type,
                packet_type,
            },
            hops: 0,
            transport_id: relayed.then_some(self.relay),
            destination_hash: to,
            context: PacketContext::None,
            data: PacketData::Owned(Vec::new()),
        }
    }

    /// The next one, behind what `out` holds.
    fn say(&mut self, out: &mut Vec<u8>) {
        use {DestinationType as To, PacketType as Type};
        let somewhere = self.random::<16>();
        let (mut packet, data) = match self.kind {
            Kind::Nothing => return,
            Kind::Packets | Kind::PacketsForOneOfThem | Kind::PacketsForTheRelay => {
                let to = match self.kind {
                    Kind::Packets => somewhere,
                    Kind::PacketsForOneOfThem => self.known,
                    _ => self.own,
                };
                // A key, what fills whole blocks, and a code.
                (
                    self.packet(Type::Data, to, To::Single),
                    self.random::<{ 32 + 16 + 160 + 32 }>().to_vec(),
                )
            }
            Kind::LinkRequests | Kind::LinkRequestsToOneOfThem | Kind::LinkRequestsToTheRelay => {
                let to = match self.kind {
                    Kind::LinkRequests => somewhere,
                    Kind::LinkRequestsToOneOfThem => self.known,
                    _ => self.own,
                };
                (
                    self.packet(Type::LinkRequest, to, To::Single),
                    self.random::<64>().to_vec(),
                )
            }
            Kind::LinkPackets => (
                self.packet(Type::Data, somewhere, To::Link),
                self.random::<200>().to_vec(),
            ),
            Kind::Questions | Kind::QuestionsForOneOfThem => {
                let about =
                    [somewhere, self.known][usize::from(self.kind == Kind::QuestionsForOneOfThem)];
                let tag = self.random::<32>();
                (
                    self.packet(Type::Data, self.asks, To::Plain),
                    [&about[..], &tag[..]].concat(),
                )
            }
            Kind::Announces | Kind::ForgedAnnounces => {
                let n = self.sent;
                self.sent += 1;
                let mut raw = self.announces[n % self.announces.len()].clone();
                if self.kind == Kind::ForgedAnnounces {
                    // The random part, which the signature covers.
                    let other = self.random::<8>();
                    let at = 19 + 64 + 10;
                    raw[at..at + 8].copy_from_slice(&other);
                }
                return append_frame(&raw, out);
            }
            Kind::Noise => return out.extend_from_slice(&self.random::<200>()),
        };
        packet.data = PacketData::Owned(data);
        let mut raw = [0; MTU];
        let len = packet.pack(&mut raw).expect("a packet");
        append_frame(&raw[..len], out);
    }

    /// Floods the relay until `stop`. How much it took: frames, and bytes.
    fn flood(mut self, relay: SocketAddr, stop: &AtomicBool) -> (u64, u64) {
        let mut line = TcpStream::connect(relay).expect("connect");
        line.set_write_timeout(Some(Duration::from_millis(50)))
            .expect("write timeout");
        let mut answers = line.try_clone().expect("the other half");
        let reader = std::thread::spawn(move || {
            let mut heard = vec![0; 65_536];
            while matches!(answers.read(&mut heard), Ok(1..)) {}
        });
        let (mut frames, mut bytes) = (0, 0);
        let mut batch = Vec::new();
        while !stop.load(Ordering::Relaxed) {
            batch.clear();
            let mut said = 0;
            while batch.len() < 32_768 && self.kind != Kind::Nothing {
                self.say(&mut batch);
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
                    Err(e) => panic!("the relay hung up: {e}"),
                }
            }
            frames += said;
            bytes += (batch.len() - left.len()) as u64;
        }
        let _ = line.shutdown(Shutdown::Both);
        let _ = reader.join();
        (frames, bytes)
    }
}

fn micros() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// What this process holds, in MB.
fn memory() -> f64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages = statm.split_whitespace().nth(1);
    pages.and_then(|n| n.parse::<f64>().ok()).unwrap_or(0.0) * 4_096.0 / 1e6
}

/// How long the packets took that one end sent, in ms.
#[derive(Default)]
struct Talk {
    sent: AtomicU64,
    took: Mutex<Vec<f64>>,
}

impl Talk {
    /// Takes note of what comes, and the node's other events off its hands.
    fn listen(self: &Arc<Self>, mut events: EventReceiver) {
        let talk = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let NodeEvent::LinkDatagramReceived { data, .. } = event {
                    let sent_at = u64::from_le_bytes(data[..8].try_into().unwrap());
                    let ms = (micros() - sent_at) as f64 / 1e3;
                    talk.took.lock().unwrap().push(ms);
                }
            }
        });
    }

    async fn say(self: Arc<Self>, link: Arc<LinkHandle>, stop: Arc<AtomicBool>) {
        let mut each = tokio::time::interval(Duration::from_millis(5));
        while !stop.load(Ordering::Relaxed) {
            each.tick().await;
            let mut data = vec![0x5A; 200];
            data[..8].copy_from_slice(&micros().to_le_bytes());
            if link.send_unordered(&data).await.is_ok() {
                self.sent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Half of them, 19 in 20 and all took this long, and so many never came.
    fn told(&self) -> (f64, f64, f64, u64) {
        let mut took = std::mem::take(&mut *self.took.lock().unwrap());
        let lost = self.sent.swap(0, Ordering::Relaxed) - took.len() as u64;
        took.sort_by(f64::total_cmp);
        let at = |part: f64| {
            let last = took.len().saturating_sub(1);
            took.get((last as f64 * part) as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        (at(0.5), at(0.95), at(1.0), lost)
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
        let relay = end().enable_transport(true);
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
        let asks = Destination::new(
            None,
            Direction::In,
            DestinationType::Plain,
            "rnstransport",
            &["path", "request"],
        );
        Stranger {
            kind,
            relay: self.relay.identity_hash(),
            known: self.dest.into_bytes(),
            own: self.own_dest.into_bytes(),
            asks: asks.unwrap().hash().into_bytes(),
            announces: self.announces.clone(),
            sent: 0,
            dice: OsRng.next_u64() | 1,
        }
    }

    /// Both talks for `secs` while the stranger does its worst. What it got
    /// through, and what the neighbour and `a` were told meanwhile in bytes.
    async fn talk_through(&self, kind: Kind, secs: f64) -> (u64, u64, [u64; 2]) {
        let stop = Arc::new(AtomicBool::new(false));
        let heard = || {
            [&self.neighbour, &self.a].map(|node| -> u64 {
                let stats = node.interface_stats();
                stats.iter().map(|on| on.rx_bytes).sum()
            })
        };
        let before = heard();
        let (stranger, addr, until) = (self.stranger(kind), self.addr(), Arc::clone(&stop));
        let flood = tokio::task::spawn_blocking(move || stranger.flood(addr, &until));
        let talks = [(&self.call, &self.link), (&self.own, &self.own_link)];
        let talks = talks.map(|(talk, link)| {
            tokio::spawn(Arc::clone(talk).say(Arc::clone(link), Arc::clone(&stop)))
        });
        tokio::time::sleep(Duration::from_secs_f64(secs)).await;
        stop.store(true, Ordering::Relaxed);
        for talk in talks {
            talk.await.expect("a talk");
        }
        let (frames, bytes) = flood.await.expect("the flood");
        let now = heard();
        let told = [now[0] - before[0], now[1] - before[1]];
        // For what is still on its way.
        tokio::time::sleep(Duration::from_millis(1_000)).await;
        (frames, bytes, told)
    }

    /// A stream through the relay for `secs`, in Mbit/s, or why there is none.
    async fn stream_through(&self, kind: Kind, secs: f64) -> Result<f64, BulkError> {
        let stop = Arc::new(AtomicBool::new(false));
        let (stranger, addr, until) = (self.stranger(kind), self.addr(), Arc::clone(&stop));
        let flood = tokio::task::spawn_blocking(move || stranger.flood(addr, &until));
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

/// Announces of destinations that nobody has heard of.
fn strangers(how_many: usize) -> Vec<Vec<u8>> {
    let made = |many: usize| -> Vec<Vec<u8>> {
        let one = |_| {
            let identity = Some(Identity::generate(&mut OsRng));
            let (way, kind) = (Direction::In, DestinationType::Single);
            let mut one = Destination::new(identity, way, kind, "flood", &["one"]).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let packet = one
                .announce(None, &mut OsRng, now.as_millis() as u64, now.as_secs())
                .unwrap();
            let mut raw = [0; MTU];
            let len = packet.pack(&mut raw).unwrap();
            raw[..len].to_vec()
        };
        (0..many).map(one).collect()
    };
    std::thread::scope(|scope| {
        let parts: Vec<_> = (0..4).map(|_| scope.spawn(|| made(how_many / 4))).collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    })
}

#[tokio::test(flavor = "multi_thread")]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
async fn a_relay_under_a_flood() {
    let secs = std::env::var("SECS").map_or(4.0, |s| s.parse().expect("a number"));
    let only = std::env::var("ONLY").unwrap_or_default().to_lowercase();
    println!(
        "{:<26} {:>18} {:>26} {:>26} {:>9} {:>11} {:>8} {:>12}",
        "the stranger sends",
        "k/s   Mbit/s",
        "call ms: 1/2 19/20 all lost",
        "its own ms",
        "stream",
        "others got",
        "memory",
        "reached it"
    );
    for kind in KINDS {
        let name = format!("{kind:?}");
        if !name.to_lowercase().contains(&only) && kind != Kind::Nothing {
            continue;
        }
        let world = World::new(40_000).await;
        let before = memory();
        let (frames, bytes, told) = world.talk_through(kind, secs).await;
        let grew = memory() - before;
        let line = |talk: &Talk| {
            let (half, most, all, lost) = talk.told();
            format!("{half:.2} {most:.2} {all:.1} {lost}")
        };
        let (call, own) = (line(&world.call), line(&world.own));
        print!(
            "{name:<26} {:>7.0} {:>8.0} {call:>28} {own:>28}",
            frames as f64 / secs / 1e3,
            bytes as f64 * 8.0 / secs / 1e6,
        );
        let stream = match world.stream_through(kind, secs).await {
            Ok(mbit) => format!("{mbit:.0}"),
            Err(why) => why.to_string(),
        };
        let [others, it] = told.map(|bytes| bytes as f64 / secs);
        println!(
            " {stream:>9} {others:>8.0} B/s {grew:>5.0} MB {:>5.0} Mbit/s",
            it * 8.0 / 1e6
        );
    }
}
