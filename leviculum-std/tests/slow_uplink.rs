//! A call through one narrow line, between real nodes (+ciris, leviculum#138).
//!
//! A node sends sound and pictures to several viewers and a file to one more, all
//! through the same uplink, and somebody else may send through it as well. Prints
//! how long each sound and picture took, without the way itself (half of them, 19
//! in 20, the longest), how fast the file was, and how many came too late.
//!
//! The line is made of TUN devices in network namespaces of their own, so this
//! needs Linux and root, and nothing of it is seen outside:
//!
//! ```text
//! KIND=ws LOAD=75 cargo test --release -p leviculum-std --test slow_uplink \
//!   -- --ignored --nocapture
//! ```
//!
//! What can be set in the environment, and what it is otherwise:
//!
//! - `KIND`: how the viewers are reached. `tcp`, `ws`, `udp`, or `direct`: links
//!   that begin over a relay behind the line and move to a direct path.
//! - `MBIT` (20), `RTT` (30 ms), `ROOM` of the router (200 ms), `LOSS` (0, of
//!   1,000 packets), `MTU` (1500).
//! - `VIEWERS` (4), `LOAD` (60: the pictures' part of the line, per cent), `SECS`
//!   (8). `FILE=0`: no file. `FILES`: so many viewers get one as well (0).
//! - `RATE`: `found` by the node, `none`, or `known`: it is told `SET` Mbit/s.
//! - `OTHER=2:6`: somebody else uploads from second 2 to 6, by `OTHERS` (1) TCP
//!   connections with `OTHERCC` (`cubic`).
//! - `FALL=5:10`: from second 5 on the line takes 10 Mbit/s.
//! - `CC`: how the TCP of the nodes themselves finds out how fast it may send.
//! - `TRACE=50`: a line each 50 ms. With `SESSIONS=1` also what each session sees.
//!
//! Beside somebody else's upload two runs can be far apart: compare a dozen.

#![cfg(target_os = "linux")]

use std::fs::File;
use std::io::{Read, Write};
use std::os::fd::AsRawFd;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use leviculum_core::direct_link::ProbeProtocol;
use leviculum_core::node::DirectLinkPolicy;
use leviculum_std::bulk::BulkOptions;
use leviculum_std::direct_link::DirectLinkSettings;
use leviculum_std::driver::ReticulumNodeBuilder;
use leviculum_std::NodeEvent;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;
#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;
#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

use pairs::{join, start};

fn number(name: &str, usual: f64) -> f64 {
    std::env::var(name).map_or(usual, |v| v.parse().expect("a number"))
}

fn word(name: &str, usual: &str) -> String {
    std::env::var(name).unwrap_or_else(|_| usual.into())
}

fn run(what: &str) {
    let mut words = what.split(' ');
    let done = std::process::Command::new(words.next().unwrap())
        .args(words)
        .status();
    assert!(done.unwrap().success(), "{what}");
}

/// Microseconds since the first call.
fn micros() -> u64 {
    static BEGAN: OnceLock<Instant> = OnceLock::new();
    BEGAN.get_or_init(Instant::now).elapsed().as_micros() as u64
}

struct Side {
    _space: File,
    line: File,
    rt: tokio::runtime::Runtime,
}

fn side(addrs: Vec<String>) -> Side {
    let made = std::thread::spawn(move || {
        assert_eq!(unsafe { libc::unshare(libc::CLONE_NEWNET) }, 0);
        let line = File::options()
            .read(true)
            .write(true)
            .open("/dev/net/tun")
            .unwrap();
        let mut request = [0u8; 40];
        request[..2].copy_from_slice(b"t0");
        request[16..18].copy_from_slice(&0x1001u16.to_ne_bytes());
        let set = unsafe { libc::ioctl(line.as_raw_fd(), 0x4004_54ca as _, request.as_ptr()) };
        assert_eq!(set, 0, "{}", std::io::Error::last_os_error());
        run("ip link set lo up");
        for addr in addrs {
            run(&format!("ip addr add {addr}/16 dev t0"));
        }
        run(&format!(
            "ip link set t0 up mtu {} txqueuelen 50000",
            word("MTU", "1500")
        ));
        if let Ok(cc) = std::env::var("CC") {
            std::fs::write("/proc/sys/net/ipv4/tcp_congestion_control", cc).unwrap();
        }
        let space = File::open("/proc/thread-self/ns/net").unwrap();
        let fd = space.as_raw_fd();
        let rt = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(2)
            .enable_all()
            .on_thread_start(move || assert_eq!(unsafe { libc::setns(fd, 0) }, 0))
            .build()
            .unwrap();
        Side {
            _space: space,
            line,
            rt,
        }
    });
    made.join().unwrap()
}

/// Who is at which address.
type Lines = Arc<Vec<([u8; 4], File)>>;

fn lines<'a>(sides: impl IntoIterator<Item = (&'a str, &'a Side)>) -> Lines {
    let ip = |at: &str| at.parse::<std::net::Ipv4Addr>().unwrap().octets();
    let line = |side: &Side| side.line.try_clone().unwrap();
    Arc::new(
        sides
            .into_iter()
            .map(|(at, side)| (ip(at), line(side)))
            .collect(),
    )
}

fn put(lines: &Lines, packet: &[u8]) -> bool {
    let line = lines
        .iter()
        .find(|(at, _)| packet.get(16..20) == Some(at.as_slice()));
    line.is_some_and(|(_, line)| (&*line).write(packet).is_ok())
}

/// One way of the line, `rate` in bits a second. Counts what found no room, and
/// notes how long the queue is. What is for one of `beside` does not go through it.
fn carry(
    from: &File,
    to: &Lines,
    beside: &Lines,
    rate: &Arc<AtomicU64>,
    lost: &Arc<AtomicU64>,
    long: &Arc<AtomicU64>,
) {
    let (mut from, to, beside) = (
        from.try_clone().unwrap(),
        Arc::clone(to),
        Arc::clone(beside),
    );
    let ms = |name, usual| Duration::from_secs_f64(number(name, usual) / 1e3);
    let (delay, room) = (ms("RTT", 30.0) / 2, ms("ROOM", 200.0));
    let loses = (number("LOSS", 0.0) * 1e6) as u64;
    let (tx, rx) = std::sync::mpsc::channel::<(Instant, Vec<u8>)>();
    let (lost, rate, long) = (Arc::clone(lost), Arc::clone(rate), Arc::clone(long));
    std::thread::spawn(move || {
        let mut heard = vec![0; 70_000];
        let mut free_at = Instant::now();
        let mut dice = 0x9E37_79B9_7F4A_7C15u64;
        while let Ok(len) = from.read(&mut heard) {
            if put(&beside, &heard[..len]) {
                continue;
            }
            let now = Instant::now();
            free_at = free_at.max(now);
            dice ^= dice << 13;
            dice ^= dice >> 7;
            dice ^= dice << 17;
            if free_at - now > room || dice % 1_000_000_000 < loses {
                lost.fetch_add(1, Ordering::Relaxed);
                continue;
            }
            long.fetch_max((free_at - now).as_micros() as u64, Ordering::Relaxed);
            free_at +=
                Duration::from_secs_f64(len as f64 * 8.0 / rate.load(Ordering::Relaxed) as f64);
            if tx.send((free_at + delay, heard[..len].to_vec())).is_err() {
                return;
            }
        }
    });
    std::thread::spawn(move || {
        for (at, packet) in rx {
            let now = Instant::now();
            if at > now {
                std::thread::sleep(at - now);
            }
            put(&to, &packet);
        }
    });
}

/// Somebody else's upload, by plain TCP, from `from` until `until`. Returns how
/// much of it is there.
fn others_upload(a: &Side, b: &Side, from: Instant, until: Instant) -> Arc<AtomicU64> {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let there = Arc::new(AtomicU64::new(0));
    for n in 0..number("OTHERS", 1.0) as u16 {
        let at: std::net::SocketAddr = format!("10.91.1.1:{}", 4200 + n).parse().unwrap();
        let count = Arc::clone(&there);
        b.rt.spawn(async move {
            // port-handoff: the network is this test's own, nobody else is in it
            let listener = tokio::net::TcpListener::bind(at).await.unwrap();
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut heard = vec![0u8; 100_000];
            while let Ok(len @ 1..) = stream.read(&mut heard).await {
                count.fetch_add(len as u64, Ordering::Relaxed);
            }
        });
        a.rt.spawn(async move {
            tokio::time::sleep_until(from.into()).await;
            let mut stream = tokio::net::TcpStream::connect(at).await.unwrap();
            let cc = word("OTHERCC", "cubic");
            socket2::SockRef::from(&stream)
                .set_tcp_congestion(cc.as_bytes())
                .unwrap();
            let some = vec![9u8; 100_000];
            let write = async { while stream.write_all(&some).await.is_ok() {} };
            let _ = tokio::time::timeout_at(until.into(), write).await;
            // What stands in its socket goes no more.
            socket2::SockRef::from(&stream)
                .set_linger(Some(Duration::ZERO))
                .unwrap();
        });
    }
    there
}

/// When each came and how long it took, microseconds.
type Times = Mutex<Vec<(u64, u64)>>;

/// What a viewer got.
#[derive(Default)]
struct Seen {
    sound: Times,
    pictures: Times,
    file: AtomicU64,
}

fn row(all: &mut [f64]) -> String {
    all.sort_by(f64::total_cmp);
    let Some(last) = all.len().checked_sub(1) else {
        return "    -     -      - ".into();
    };
    let at = |part: f64| all[(last as f64 * part) as usize];
    format!("{:5.1} {:5.1} {:6.1}", at(0.5), at(0.95), at(1.0))
}

#[test]
#[ignore = "measures by hand; needs root, see above"]
fn a_call_through_a_narrow_line() {
    let viewers = number("VIEWERS", 4.0) as usize;
    let (mbit, load) = (number("MBIT", 20.0), number("LOAD", 60.0));
    // Each viewer is a host of its own, and so is the relay.
    let there = |v: usize| format!("10.91.1.{}", v + 10);
    let a = side(vec!["10.91.0.1".into()]);
    let b = side(vec!["10.91.1.200".into(), "10.91.1.1".into()]);
    let hosts: Vec<(String, Side)> = (0..=viewers)
        .map(|v| (there(v), side(vec![there(v)])))
        .collect();
    let far = hosts.iter().map(|(at, side)| (at.as_str(), side));
    let far = lines(far.chain([("10.91.1.200", &b), ("10.91.1.1", &b)]));
    let near = lines([("10.91.0.1", &a)]);
    let rate = Arc::new(AtomicU64::new((mbit * 1e6) as u64));
    let counts = [(); 4].map(|()| Arc::new(AtomicU64::new(0)));
    carry(&a.line, &far, &lines([]), &rate, &counts[0], &counts[1]);
    let back = Arc::new(AtomicU64::new((mbit * 1e6) as u64));
    for side in hosts.iter().map(|(_, side)| side).chain([&b]) {
        carry(&side.line, &near, &far, &back, &counts[2], &counts[3]);
    }
    let kind = word("KIND", "tcp");
    let end = || ReticulumNodeBuilder::new().enable_transport(false);
    let mut middle = end();
    let settings = |policy| {
        let mut s = DirectLinkSettings::default();
        s.facilitator = Some("10.91.1.200:4200".into());
        s.protocol = ProbeProtocol::Rnsp;
        s.policy = policy;
        s
    };
    let relay: std::net::SocketAddr = "10.91.1.200:4201".parse().unwrap();
    let _relay = (kind == "direct").then(|| {
        let mut meets = DirectLinkSettings::default();
        meets.facilitator_port = Some(4200);
        let relay = ReticulumNodeBuilder::new()
            .enable_transport(true)
            // port-handoff: the network is this test's own, nobody else is in it
            .add_tcp_server(relay)
            .direct_link(meets);
        b.rt.block_on(b.rt.spawn(start(relay))).unwrap()
    });
    if kind == "direct" {
        middle = middle
            .add_tcp_client(relay)
            .direct_link(settings(DirectLinkPolicy::Reject));
    }
    let mut nodes = Vec::new();
    for (v, (_, side)) in hosts.iter().enumerate() {
        let port = 4300 + v;
        let at: std::net::SocketAddr = format!("{}:{port}", there(v)).parse().unwrap();
        let node = match kind.as_str() {
            "udp" => {
                let own: std::net::SocketAddr = format!("10.91.0.1:{port}").parse().unwrap();
                // port-handoff: as above
                middle = middle.add_udp_interface(own, at);
                // port-handoff: as above
                end().add_udp_interface(at, own)
            }
            "direct" => end()
                .add_tcp_client(relay)
                .direct_link(settings(DirectLinkPolicy::AcceptAll)),
            "ws" => {
                middle = middle.add_websocket_interface(format!("ws://{at}/"));
                end().add_websocket_server(at)
            }
            _ => {
                middle = middle.add_tcp_client(at);
                // port-handoff: as above
                end().add_tcp_server(at)
            }
        };
        nodes.push(side.rt.block_on(side.rt.spawn(start(node))).unwrap());
    }
    let secs = number("SECS", 8.0);
    let beside = number("FILE", 1.0) > 0.0;
    let main = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(2)
        .enable_all()
        .build()
        .unwrap();
    main.block_on(async {
        let mut middle = a.rt.spawn(start(middle)).await.unwrap();
        tokio::time::sleep(Duration::from_millis(900)).await;
        let how = word("RATE", "found");
        match how.as_str() {
            "known" => middle.node.set_egress_rate(Some((number("SET", mbit * 0.95) * 1e6) as u64)),
            "none" => middle.node.find_egress_rate(false),
            "found" => middle.node.find_egress_rate(true),
            _ => {}
        }
        let (mut links, mut handles, mut seen, mut kept) = (vec![], vec![], vec![], vec![]);
        for node in nodes {
            let (handle, _) = join(&node, &mut middle).await;
            if kind == "direct" {
                middle.node.propose_direct_link(handle.link_id()).await.expect("propose");
                let up = middle.next(Duration::from_secs(20), |ev| {
                    matches!(ev, NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. })
                });
                let up = up.await;
                assert!(matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })), "{up:?}");
            }
            links.push(*handle.link_id());
            handles.push(handle);
            let side = Arc::<Seen>::default();
            seen.push(Arc::clone(&side));
            let mut streams = node.node.bulk_incoming();
            kept.push(node);
            tokio::spawn(async move {
                while let Some(mut stream) = streams.next().await {
                    let side = Arc::clone(&side);
                    tokio::spawn(async move {
                        let meta = stream.meta().to_vec();
                        if meta[0] == b'f' {
                            while let Ok(Some(chunk)) = stream.chunk().await {
                                side.file.fetch_add(chunk.len() as u64, Ordering::Relaxed);
                            }
                            return;
                        }
                        if stream.read_all(1 << 24).await.is_ok() {
                            let sent = u64::from_be_bytes(meta[1..9].try_into().unwrap());
                            let took = (sent, micros() - sent);
                            let all = if meta[0] == b's' { &side.sound } else { &side.pictures };
                            all.lock().unwrap().push(took);
                        }
                    });
                }
            });
        }
        let node = Arc::new(middle.node);
        let files = number("FILES", 0.0) as usize;
        for link in links[..files].iter().chain(beside.then_some(&links[viewers])) {
            let (node, link) = (Arc::clone(&node), *link);
            tokio::spawn(async move {
                let options = BulkOptions::new().priority(3);
                let Ok(mut stream) = node.open_bulk_with(&link, b"f", options).await else { return };
                while stream.write(vec![0xF1u8; 100_000]).await.is_ok() {}
            });
        }
        let began = micros();
        let late = Arc::new(AtomicU64::new(0));
        let sends = |link, sort: u8, bytes: usize, options: BulkOptions| {
            let (node, late) = (Arc::clone(&node), Arc::clone(&late));
            let mut meta = vec![sort];
            meta.extend(micros().to_be_bytes());
            tokio::spawn(async move {
                let send = async {
                    let mut stream = node.open_bulk_with(&link, &meta, options).await?;
                    stream.write(vec![7u8; bytes]).await?;
                    stream.finish().await
                };
                if send.await.is_err() {
                    late.fetch_add(1, Ordering::Relaxed);
                }
            })
        };
        let each = (mbit * 125_000.0 * load / 100.0 / 30.0) as usize / viewers;
        let end = Duration::from_secs_f64(secs + 1.0);
        let other = std::env::var("OTHER").ok().map(|o| {
            let (from, until) = o.split_once(':').unwrap();
            let at = |s: &str| Duration::from_secs_f64(s.parse().unwrap());
            let now = Instant::now();
            let there = others_upload(&a, &b, now + at(from), now + at(until));
            (there, (at(until) - at(from)).as_secs_f64())
        });
        let calls = async {
            let mut pictures = tokio::time::interval(Duration::from_micros(33_333));
            let mut sound = tokio::time::interval(Duration::from_millis(20));
            loop {
                tokio::select! {
                    _ = pictures.tick() => links[..viewers].iter().for_each(|link| {
                        let options = BulkOptions::new().priority(1).group(1).within(Duration::from_millis(500));
                        sends(*link, b'p', each, options);
                    }),
                    _ = sound.tick() => links[..viewers].iter().for_each(|link| {
                        sends(*link, b's', 160, BulkOptions::new().priority(0));
                    }),
                }
            }
        };
        // Since when there was a limit, how often there was none after that, and
        // for how many steps of 50 ms.
        let (found_at, gone, none) = (AtomicU64::new(0), AtomicU64::new(0), AtomicU64::new(0));
        let trace = async {
            let mut had = false;
            let fall = std::env::var("FALL").ok();
            let fall: Option<(f64, f64)> = fall.map(|f| {
                let (at, to) = f.split_once(':').unwrap();
                (at.parse().unwrap(), to.parse().unwrap())
            });
            let step = number("TRACE", 0.0);
            loop {
                tokio::time::sleep(Duration::from_millis(if step > 0.0 { step as u64 } else { 50 })).await;
                let n = (micros() - began) as f64 / 1e6;
                let has = node.egress_rate().is_some();
                if has && found_at.load(Ordering::Relaxed) == 0 {
                    found_at.store((n * 1e3) as u64, Ordering::Relaxed);
                } else if !has && found_at.load(Ordering::Relaxed) > 0 {
                    none.fetch_add(1, Ordering::Relaxed);
                    gone.fetch_add(u64::from(had), Ordering::Relaxed);
                }
                had = has;
                if let Some((_, to)) = fall.filter(|(at, _)| n >= *at) {
                    rate.store((to * 1e6) as u64, Ordering::Relaxed);
                }
                if step > 0.0 {
                    let long = counts[1].swap(0, Ordering::Relaxed) as f64 / 1e3;
                    let set = node.egress_rate().map_or(0.0, |r| r as f64 / 1e6);
                    let held = node.egress_depth().total_bytes();
                    println!("TRACE {n:6.2} s: limit {set:7.2} Mbit/s, queue at the line {long:6.1} ms, waits here {held:6} B");
                    if std::env::var("SESSIONS").is_ok() {
                        let all: Vec<String> = links.iter().filter_map(|link| node.bulk_stats(link)).map(|s| {
                            let sent = s.sent_bytes / 1024;
                            format!("{:5.1}M {:3}/{:2}ms q{:3} {:3}/{:3}K {sent}", s.rate as f64 / 125e3, s.rtt_us / 1000, s.min_rtt_us / 1000, s.queue_us / 1000, s.in_flight / 1024, s.window / 1024)
                        }).collect();
                        println!("SESSIONS {n:6.2} | {}", all.join(" | "));
                    }
                }
            }
        };
        let read = async {
            tokio::time::sleep(Duration::from_secs(1)).await;
            seen.iter().map(|s| s.file.load(Ordering::Relaxed)).sum::<u64>()
        };
        let mut before = 0;
        let all = async {
            before = read.await;
            tokio::time::sleep(end - Duration::from_secs(1)).await;
        };
        tokio::select! { () = calls => {}, () = trace => {}, () = all => {} }
        let file = seen.iter().map(|s| s.file.load(Ordering::Relaxed)).sum::<u64>() - before;
        tokio::time::sleep(Duration::from_millis(600)).await;
        let half = number("RTT", 30.0) / 2.0;
        let took = |what: fn(&Seen) -> &Times| {
            let mut all = Vec::new();
            for side in &seen {
                let sent = what(side).lock().unwrap();
                let since = began + 1_000_000;
                all.extend(sent.iter().filter(|s| s.0 > since).map(|s| s.1 as f64 / 1e3 - half));
            }
            all
        };
        let (mut sound, mut pictures) = (took(|s| &s.sound), took(|s| &s.pictures));
        let left = mbit * (1.0 - load / 100.0);
        let file = file as f64 * 8.0 / 1e6 / secs;
        println!(
            "UPLINK {kind} {mbit:4} {viewers:3} {} {how:>5} | {} | {} | {file:6.1} Mbit/s, {:4.0} % | {} late, {} lost, limit {:?}, found {} ms, gone {} times, {} ms",
            if beside { "file" } else { "  - " },
            row(&mut sound), row(&mut pictures), file / left * 100.0,
            late.load(Ordering::Relaxed), counts[0].load(Ordering::Relaxed),
            node.egress_rate().map(|r| r / 10_000).map(|r| r as f64 / 100.0),
            found_at.load(Ordering::Relaxed), gone.load(Ordering::Relaxed),
            none.load(Ordering::Relaxed) * 50,
        );
        if let Some((there, secs)) = other {
            println!("OTHER {:.1} Mbit/s", there.load(Ordering::Relaxed) as f64 * 8.0 / 1e6 / secs);
        }
        // Nobody stops in order here. The line goes with the process.
        std::process::exit(0);
    });
}
