//! What one link carries at full speed (+ciris).
//!
//! `transport_fanout_bench` measures a node under many links. This one
//! measures a single link pushed as hard as it goes, on the paths a
//! downstream node uses for files and 4K media: a punched direct path (UDP,
//! 1400 byte packets), a TCP interface, a WebSocket (`ws`), and two TCP hops
//! through a relay.
//!
//! - **datagrams**: `send_unordered` in a tight loop. Reports what arrived,
//!   not what was offered, and the loss.
//! - **resource**: one resource, from the call to the peer's completion
//!   proof.
//! - **stream**, **streams8**: one bulk stream, or eight side by side,
//!   written as fast as they take it for `SECS`. The loss column is what
//!   was sent again.
//! - **both**: one bulk stream each way at the same time, as fast as they are
//!   taken. Reports each direction, for a sender that starves its receiver.
//! - **frames**: a 4K call, both ways: thirty pictures a second of 160 KB
//!   and a keyframe of 2 MB each second, every picture a stream of its own
//!   that is given up after half a second. Reports how long a picture took
//!   from the call that sent it to its last byte read.
//! - **frames+stream**: the same call beside a file that takes what is left
//!   of the path.
//!
//! `a_call_over_a_slow_uplink` is about the other end of the scale: a node
//! that was told what its uplink takes (`set_egress_rate`) sends the pictures
//! of a call to several peers at once, over a TCP connection each, and a file
//! to one more, or to one of them.
//!
//! Real nodes, real sockets, loopback, both ends in this process: the rates
//! are what the two ends together manage on this machine, so they understate
//! two machines.
//!
//! ```text
//! cargo test --release -p leviculum-std --test high_rate_bench -- \
//!   --ignored --nocapture --test-threads=1
//! SECS=5 BULK_MIB=256 HIGH_RATE_JSON=out.json   # knobs
//! ONLY="tcp stream"                             # rows whose name has every word
//! MBIT=20,1000 VIEWERS=4,100 LOAD=60            # uplinks, how many watch, the pictures' share
//! PICTURES=0                                    # their priority
//! ```

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use leviculum_core::resource::ResourceStrategy;
use leviculum_core::LinkId;
use leviculum_std::bulk::{BulkError, BulkOptions, BulkReader, BulkWriter};
use leviculum_std::driver::{LinkHandle, ReticulumNode};
use leviculum_std::{EventReceiver, NodeEvent};
use tokio::io::AsyncWriteExt;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

use pairs::{Pair, Path, Star};

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// The numbers that `key` lists with commas between them, or the `usual` ones.
fn env_list(key: &str, usual: &[u64]) -> Vec<u64> {
    std::env::var(key).map_or(usual.to_vec(), |list| {
        list.split(',')
            .map(|n| n.trim().parse().expect("a number"))
            .collect()
    })
}

/// CPU seconds this process has used, user and system.
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or("");
    let f: Vec<&str> = after.split_whitespace().collect();
    let ticks = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (ticks(11) + ticks(12)) / 100.0
}

/// Microseconds since the first call.
fn micros() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// The two ends of a link, each to be used from tasks of its own.
struct Ends {
    /// Takes the traffic.
    a: Arc<ReticulumNode>,
    a_rx: Option<EventReceiver>,
    /// Sends it.
    b: Arc<ReticulumNode>,
    b_rx: Option<EventReceiver>,
    link: LinkId,
    handle: LinkHandle,
    _keep: Box<dyn std::any::Any + Send>,
}

async fn ends(name: &str) -> Ends {
    let path = match name.split('/').next() {
        Some("direct") => Path::Direct,
        Some("relay") => Path::Relayed,
        Some("ws") => Path::WebSocket,
        _ => Path::Tcp,
    };
    let Pair {
        a,
        b,
        link,
        handle,
        relay,
        ..
    } = Pair::new(path).await;
    let (a, a_rx, a_dir) = a.split();
    let (b, b_rx, b_dir) = b.split();
    Ends {
        a: Arc::new(a),
        a_rx: Some(a_rx),
        b: Arc::new(b),
        b_rx: Some(b_rx),
        link,
        handle,
        _keep: Box::new((a_dir, b_dir, relay.map(pairs::TestNode::split))),
    }
}

impl Ends {
    /// Throw away what the nodes report, on tasks of their own.
    fn quiet(&mut self) -> Vec<tokio::task::JoinHandle<()>> {
        [self.a_rx.take(), self.b_rx.take()]
            .into_iter()
            .flatten()
            .map(|mut rx| tokio::spawn(async move { while rx.recv().await.is_some() {} }))
            .collect()
    }
}

struct Row {
    name: &'static str,
    unit_bytes: usize,
    gbit_s: f64,
    units_s: f64,
    loss: f64,
    cpu_s_per_gbit: f64,
    note: String,
}

fn report(rows: &[Row]) {
    println!(
        "{:<26} {:>8} {:>9} {:>12} {:>7} {:>12}  note",
        "path/shape", "unit B", "Gbit/s", "units/s", "loss %", "CPU s/Gbit"
    );
    for r in rows {
        println!(
            "{:<26} {:>8} {:>9.3} {:>12.0} {:>7.2} {:>12.2}  {}",
            r.name,
            r.unit_bytes,
            r.gbit_s,
            r.units_s,
            r.loss * 100.0,
            r.cpu_s_per_gbit,
            r.note
        );
    }
    if let Ok(path) = std::env::var("HIGH_RATE_JSON") {
        let body: Vec<String> = rows
            .iter()
            .map(|r| {
                format!(
                    "{{\"name\":\"{}\",\"unit_bytes\":{},\"gbit_s\":{:.4},\"units_s\":{:.0},\
                     \"loss\":{:.5},\"cpu_s_per_gbit\":{:.3},\"note\":\"{}\"}}",
                    r.name, r.unit_bytes, r.gbit_s, r.units_s, r.loss, r.cpu_s_per_gbit, r.note
                )
            })
            .collect();
        let _ = std::fs::write(path, format!("[{}]\n", body.join(",\n ")));
    }
}

/// `send_unordered` as fast as the link takes it, for `SECS`.
async fn datagrams(name: &'static str, mut ends: Ends) -> Row {
    let secs = env_u64("SECS", 5);
    let mdu = ends.b.link_datagram_mdu(&ends.link).expect("mdu");
    let payload = vec![0x5Au8; mdu];
    let got = Arc::new(AtomicU64::new(0));
    let got_bytes = Arc::new(AtomicU64::new(0));
    let mut a_rx = ends.a_rx.take().unwrap();
    let (n, b) = (Arc::clone(&got), Arc::clone(&got_bytes));
    let drain = tokio::spawn(async move {
        while let Some(ev) = a_rx.recv().await {
            if let NodeEvent::LinkDatagramReceived { data, .. } = ev {
                n.fetch_add(1, Ordering::Relaxed);
                b.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
        }
    });
    let quiet = ends.quiet();

    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let mut sent = 0u64;
    let mut refused = 0u64;
    while t0.elapsed() < Duration::from_secs(secs) {
        match ends.handle.send_unordered(&payload).await {
            Ok(_) => sent += 1,
            Err(_) => {
                refused += 1;
                tokio::task::yield_now().await;
            }
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let bytes = got_bytes.load(Ordering::Relaxed);
    // What is still on its way counts for the loss, not for the rate.
    tokio::time::sleep(Duration::from_millis(500)).await;
    let cpu = cpu_seconds() - cpu0;
    let arrived = got.load(Ordering::Relaxed);
    let stats = ends.a.link_datagram_stats(&ends.link);
    let gbit = bytes as f64 * 8.0 / 1e9;
    drain.abort();
    quiet.iter().for_each(|t| t.abort());
    Row {
        name,
        unit_bytes: mdu,
        gbit_s: gbit / elapsed,
        units_s: bytes as f64 / mdu as f64 / elapsed,
        loss: 1.0 - arrived as f64 / sent.max(1) as f64,
        cpu_s_per_gbit: cpu / gbit.max(1e-9),
        note: format!(
            "offered {:.0}/s, refused {refused}, rx shed {} late {}",
            sent as f64 / elapsed,
            stats.map_or(0, |s| s.shed),
            stats.map_or(0, |s| s.late),
        ),
    }
}

/// One resource of `BULK_MIB`, from the call to the peer's completion proof.
async fn resource(name: &'static str, mut ends: Ends) -> Row {
    let mib = env_u64("BULK_MIB", 64) as usize;
    let data: Vec<u8> = (0..mib * 1024 * 1024)
        .map(|i| ((i * 31) >> 3) as u8)
        .collect();
    ends.a
        .set_resource_strategy(&ends.link, ResourceStrategy::AcceptAll)
        .expect("strategy");
    let quiet = ends.quiet();
    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let limit = Duration::from_secs(env_u64("BULK_LIMIT_SECS", 60));
    let outcome = tokio::time::timeout(limit, async {
        let (_, sent) = ends
            .b
            .send_resource_awaited(&ends.link, &data, None, false)
            .await
            .map_err(|e| format!("{e}"))?;
        sent.await.map_err(|e| format!("{e:?}")).map(|_| ())
    })
    .await;
    let elapsed = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    quiet.iter().for_each(|t| t.abort());
    let done = matches!(outcome, Ok(Ok(())));
    let gbit = data.len() as f64 * 8.0 / 1e9;
    Row {
        name,
        unit_bytes: data.len(),
        gbit_s: if done { gbit / elapsed } else { 0.0 },
        units_s: if done { 1.0 / elapsed } else { 0.0 },
        loss: 0.0,
        cpu_s_per_gbit: cpu / gbit,
        note: match outcome {
            Ok(Ok(())) => format!("{mib} MiB in {elapsed:.2} s"),
            Ok(Err(e)) => format!("failed: {e}"),
            Err(_) => format!("not done after {} s", limit.as_secs()),
        },
    }
}

/// The bytes of a stream as they are read, counted.
async fn count(mut stream: BulkReader, into: Arc<AtomicU64>) {
    while let Ok(Some(chunk)) = stream.chunk().await {
        into.fetch_add(chunk.len() as u64, Ordering::Relaxed);
    }
}

/// What one write hands over.
const PIECE: usize = 1 << 20;

/// A stream written as fast as it is taken, for `SECS`.
async fn pour(
    node: Arc<ReticulumNode>,
    link: LinkId,
    meta: u8,
    since: Instant,
) -> Result<BulkWriter, BulkError> {
    let secs = Duration::from_secs(env_u64("SECS", 5));
    let mut stream = node.open_bulk(&link, &[meta]).await?;
    let piece = vec![0xB7u8; PIECE];
    while since.elapsed() < secs {
        stream.write(piece.clone()).await?;
    }
    Ok(stream)
}

/// A stream each way at once, for `SECS`.
async fn both(name: &'static str, mut ends: Ends) -> Row {
    let quiet = ends.quiet();
    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let way = |from: &Arc<ReticulumNode>, to: &Arc<ReticulumNode>| {
        let got = Arc::new(AtomicU64::new(0));
        let mut incoming = to.bulk_incoming();
        let into = Arc::clone(&got);
        let reader = tokio::spawn(async move {
            if let Some(stream) = incoming.next().await {
                count(stream, into).await;
            }
        });
        let writer = tokio::spawn(pour(Arc::clone(from), ends.link, 0, t0));
        (got, writer, reader)
    };
    let ways = [way(&ends.a, &ends.b), way(&ends.b, &ends.a)];
    let mut rates = Vec::new();
    let mut open = Vec::new();
    for (got, writer, reader) in ways {
        let stream = writer.await.expect("writer");
        rates.push(got.load(Ordering::Relaxed) as f64 * 8.0 / 1e9 / t0.elapsed().as_secs_f64());
        open.push((stream, reader));
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    for (stream, reader) in open {
        stream.expect("written").finish().await.expect("ended");
        reader.await.expect("reader");
    }
    quiet.iter().for_each(|t| t.abort());
    let gbit_s = rates[0] + rates[1];
    Row {
        name,
        unit_bytes: PIECE,
        gbit_s,
        units_s: gbit_s * 1e9 / 8.0 / PIECE as f64,
        loss: 0.0,
        cpu_s_per_gbit: cpu / (gbit_s * elapsed).max(1e-9),
        note: format!("{:.2} Gbit/s one way, {:.2} the other", rates[0], rates[1]),
    }
}

/// `streams` bulk streams written as fast as they take it, for `SECS`.
async fn stream(name: &'static str, mut ends: Ends, streams: usize) -> Row {
    let quiet = ends.quiet();
    let got = Arc::new(AtomicU64::new(0));
    let mut incoming = ends.a.bulk_incoming();
    let into = Arc::clone(&got);
    let readers = tokio::spawn(async move {
        let mut all = Vec::new();
        for _ in 0..streams {
            let Some(stream) = incoming.next().await else {
                break;
            };
            all.push(tokio::spawn(count(stream, Arc::clone(&into))));
        }
        for reader in all {
            let _ = reader.await;
        }
    });

    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let writers: Vec<_> = (0..streams)
        .map(|n| tokio::spawn(pour(Arc::clone(&ends.b), ends.link, n as u8, t0)))
        .collect();
    let mut open = Vec::new();
    let mut failed = None;
    for writer in writers {
        match writer.await.expect("writer") {
            Ok(stream) => open.push(stream),
            Err(e) => failed = Some(e),
        }
    }
    let elapsed = t0.elapsed().as_secs_f64();
    let bytes = got.load(Ordering::Relaxed);
    let cpu = cpu_seconds() - cpu0;
    let stats = ends.b.bulk_stats(&ends.link).unwrap_or_default();
    // Every stream ends, and all of it arrives.
    let ended = tokio::time::timeout(Duration::from_secs(30), async {
        for stream in open {
            stream.finish().await?;
        }
        readers.await.expect("readers");
        Ok::<_, BulkError>(())
    })
    .await;
    quiet.iter().for_each(|t| t.abort());
    let gbit = bytes as f64 * 8.0 / 1e9;
    Row {
        name,
        unit_bytes: PIECE,
        gbit_s: gbit / elapsed,
        units_s: bytes as f64 / PIECE as f64 / elapsed,
        loss: stats.lost_bytes as f64 / stats.sent_bytes.max(1) as f64,
        cpu_s_per_gbit: cpu / gbit.max(1e-9),
        note: format!(
            "path taken for {:.2} Gbit/s, round trip {:.1} ms (least {:.1}){}{}",
            stats.rate as f64 * 8.0 / 1e9,
            stats.rtt_us as f64 / 1e3,
            stats.min_rtt_us as f64 / 1e3,
            match ended {
                Ok(Ok(())) => String::new(),
                Ok(Err(e)) => format!(", ending failed: {e}"),
                Err(_) => ", NOT ENDED after 30 s".into(),
            },
            failed.map_or(String::new(), |e| format!(", a writer failed: {e}")),
        ),
    }
}

/// What a call's pictures are.
const FPS: u64 = 30;
const PICTURE: usize = 160_000;
const KEYFRAME: usize = 2_000_000;
/// After this long a picture is given up.
const PICTURE_LIMIT: Duration = Duration::from_millis(500);
/// The code a picture is given up with.
const LATE: u32 = 1;

/// One side of a call: what it published and what came of it.
#[derive(Default)]
struct CallSide {
    offered: AtomicU64,
    given_up: AtomicU64,
    bytes: AtomicU64,
    /// Of each picture that arrived whole, microseconds from the call that
    /// sent it to its last byte read.
    took: Mutex<Vec<u64>>,
    /// Bytes of the file beside the call.
    file: Arc<AtomicU64>,
}

/// Publish pictures on `link` for `secs`, each a stream of its own.
async fn publish(node: Arc<ReticulumNode>, link: LinkId, secs: u64, side: Arc<CallSide>) {
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / FPS));
    let mut sending = Vec::new();
    for n in 0..secs * FPS {
        tick.tick().await;
        let len = if n % FPS == 0 { KEYFRAME } else { PICTURE };
        let (node, side) = (Arc::clone(&node), Arc::clone(&side));
        side.offered.fetch_add(1, Ordering::Relaxed);
        sending.push(tokio::spawn(async move {
            let meta = micros().to_be_bytes();
            let by = tokio::time::Instant::now() + PICTURE_LIMIT;
            let open = node.open_bulk_with_priority(&link, &meta, 1);
            let Ok(Ok(mut stream)) = tokio::time::timeout_at(by, open).await else {
                side.given_up.fetch_add(1, Ordering::Relaxed);
                return;
            };
            let sent = tokio::time::timeout_at(by, async {
                stream.write(vec![n as u8; len]).await?;
                stream.shutdown().await
            });
            if !matches!(sent.await, Ok(Ok(()))) {
                stream.reset(LATE);
                side.given_up.fetch_add(1, Ordering::Relaxed);
            }
        }));
    }
    for picture in sending {
        let _ = picture.await;
    }
}

/// Take what the peer publishes: pictures, and the file beside them.
async fn watch(node: Arc<ReticulumNode>, side: Arc<CallSide>) {
    let mut incoming = node.bulk_incoming();
    while let Some(stream) = incoming.next().await {
        let side = Arc::clone(&side);
        tokio::spawn(async move {
            let Ok(sent_at) = <[u8; 8]>::try_from(stream.meta()) else {
                return count(stream, Arc::clone(&side.file)).await;
            };
            if let Ok(Some(picture)) = stream.read_all(16 << 20).await {
                let took = micros().saturating_sub(u64::from_be_bytes(sent_at));
                side.bytes
                    .fetch_add(picture.len() as u64, Ordering::Relaxed);
                side.took.lock().unwrap().push(took);
            }
        });
    }
}

/// A 4K call both ways for `SECS`, `beside` a file from b to a or alone.
async fn frames(name: &'static str, mut ends: Ends, beside: bool) -> Row {
    let secs = env_u64("SECS", 5);
    let quiet = ends.quiet();
    // What a publishes, b watches, and the other way round.
    let (from_a, from_b) = (Arc::<CallSide>::default(), Arc::<CallSide>::default());
    let watching = [
        tokio::spawn(watch(Arc::clone(&ends.b), Arc::clone(&from_a))),
        tokio::spawn(watch(Arc::clone(&ends.a), Arc::clone(&from_b))),
    ];
    let file = beside.then(|| {
        let (node, link) = (Arc::clone(&ends.b), ends.link);
        tokio::spawn(async move {
            let Ok(mut stream) = node.open_bulk_with_priority(&link, b"file", 3).await else {
                return;
            };
            let piece = vec![0xF1u8; 1 << 20];
            while stream.write(piece.clone()).await.is_ok() {}
        })
    });

    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    tokio::join!(
        publish(Arc::clone(&ends.a), ends.link, secs, Arc::clone(&from_a)),
        publish(Arc::clone(&ends.b), ends.link, secs, Arc::clone(&from_b)),
    );
    let elapsed = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    let beside_bytes = from_b.file.load(Ordering::Relaxed);
    if let Some(file) = file {
        file.abort();
    }
    watching.iter().for_each(|t| t.abort());
    quiet.iter().for_each(|t| t.abort());

    let mut took: Vec<u64> = Vec::new();
    let (mut offered, mut given_up, mut bytes) = (0, 0, 0);
    for side in [&from_a, &from_b] {
        took.extend(side.took.lock().unwrap().iter());
        offered += side.offered.load(Ordering::Relaxed);
        given_up += side.given_up.load(Ordering::Relaxed);
        bytes += side.bytes.load(Ordering::Relaxed);
    }
    took.sort_unstable();
    let at = |share: f64| {
        let i = ((took.len() as f64 * share) as usize).min(took.len().saturating_sub(1));
        took.get(i).copied().unwrap_or(0) as f64 / 1e3
    };
    let gbit = (bytes + beside_bytes) as f64 * 8.0 / 1e9;
    Row {
        name,
        unit_bytes: PICTURE,
        gbit_s: bytes as f64 * 8.0 / 1e9 / elapsed,
        units_s: took.len() as f64 / elapsed,
        loss: 1.0 - took.len() as f64 / offered.max(1) as f64,
        cpu_s_per_gbit: cpu / gbit.max(1e-9),
        note: format!(
            "a picture took {:.1} ms, 99 in 100 under {:.1}, the longest {:.1}; \
             {given_up} of {offered} given up{}",
            at(0.5),
            at(0.99),
            at(1.0),
            if beside {
                format!(
                    "; the file beside it {:.2} Gbit/s",
                    beside_bytes as f64 * 8.0 / 1e9 / elapsed
                )
            } else {
                String::new()
            },
        ),
    }
}

/// Who gets a file while a call is on.
#[derive(Clone, Copy, Debug, PartialEq)]
enum File {
    Nobody,
    /// A peer who sees no pictures.
    AnotherPeer,
    /// The first of those who do, on the same link.
    AViewer,
}

/// The pictures of a call, one for each of `viewers` at the same moment and
/// `load` percent of an uplink of `mbit` together, beside a `file` or alone.
async fn call(mbit: u64, viewers: usize, load: u64, file: File) {
    let secs = env_u64("SECS", 5);
    let pictures = env_u64("PICTURES", 1) as u8;
    let Star { middle, others } = Star::new(viewers + 1).await;
    let node = Arc::new(middle.node);
    node.set_egress_rate(Some(mbit * 1_000_000));
    let each = (mbit * 125_000 * load / 100 / FPS) as usize / viewers;
    let sides: Vec<_> = others.iter().map(|_| Arc::<CallSide>::default()).collect();
    let links: Vec<_> = others.iter().map(|(_, end)| *end.link_id()).collect();
    let mut tasks = Vec::new();
    for ((other, end), side) in others.into_iter().zip(&sides) {
        let side = Arc::clone(side);
        tasks.push(tokio::spawn(async move {
            let _end = end;
            watch(Arc::new(other.node), side).await;
        }));
    }
    let takes = if file == File::AViewer { 0 } else { viewers };
    if file != File::Nobody {
        let to = links[takes];
        let node = Arc::clone(&node);
        tasks.push(tokio::spawn(async move {
            let options = BulkOptions::new().priority(3);
            let Ok(mut stream) = node.open_bulk_with(&to, b"file", options).await else {
                return;
            };
            while stream.write(vec![0xF1u8; 100_000]).await.is_ok() {}
        }));
    }
    // The first ones find the links new and the file alone.
    tokio::time::sleep(Duration::from_secs(1)).await;
    let mut tick = tokio::time::interval(Duration::from_micros(1_000_000 / FPS));
    let late = Arc::new(AtomicU64::new(0));
    let mut sending = Vec::new();
    let mut start = None;
    for n in 0..(1 + secs) * FPS {
        tick.tick().await;
        if n == FPS {
            let got = sides[takes].file.load(Ordering::Relaxed);
            start = Some((Instant::now(), got, cpu_seconds()));
            sides
                .iter()
                .for_each(|side| side.took.lock().unwrap().clear());
        }
        let meta = micros().to_be_bytes();
        for link in &links[..viewers] {
            let (node, link, late) = (Arc::clone(&node), *link, Arc::clone(&late));
            sending.push(tokio::spawn(async move {
                let options = BulkOptions::new().priority(pictures).group(1);
                let send = async {
                    let options = options.within(PICTURE_LIMIT);
                    let mut stream = node.open_bulk_with(&link, &meta, options).await?;
                    stream.write(vec![n as u8; each]).await?;
                    stream.finish().await
                };
                if send.await.is_err() {
                    late.fetch_add(1, Ordering::Relaxed);
                }
            }));
        }
    }
    let (at, before, cpu) = start.expect("more than a second of pictures");
    let got = sides[takes].file.load(Ordering::Relaxed) - before;
    let elapsed = at.elapsed().as_secs_f64();
    let rate = got as f64 * 8.0 / elapsed / 1e6;
    let cores = (cpu_seconds() - cpu) / elapsed;
    futures::future::join_all(sending).await;
    tasks.iter().for_each(|t| t.abort());

    let mut took: Vec<u64> = Vec::new();
    for side in &sides {
        took.extend(side.took.lock().unwrap().iter());
    }
    took.sort_unstable();
    let share = |share: f64| took[((took.len() - 1) as f64 * share) as usize] as f64 / 1e3;
    let mean = took.iter().sum::<u64>() as f64 / took.len() as f64 / 1e3;
    let all = each as f64 * viewers as f64 / (mbit as f64 * 125.0);
    let left = mbit as f64 * (100 - load) as f64 / 100.0;
    println!(
        "| {mbit} | {viewers} | {} | {all:.0} | {mean:.1} | {:.1} | {:.1} | {:.1} | {} | {} | {cores:.1} |",
        match file {
            File::Nobody => "no",
            File::AnotherPeer => "another peer",
            File::AViewer => "a viewer",
        },
        share(0.5),
        share(0.95),
        share(1.0),
        late.load(Ordering::Relaxed),
        if file == File::Nobody {
            "-".into()
        } else {
            format!("{:.0} %", rate / left * 100.0)
        },
    );
}

/// Pictures for several peers at an uplink that the node knows.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "benchmark; run explicitly with --ignored --nocapture"]
async fn a_call_over_a_slow_uplink() {
    let load = env_u64("LOAD", 60);
    println!("| uplink Mbit/s | viewers | a file for | all of a moment take ms | mean | middle | 95 in 100 | longest | late | the file has of the rest | cores, all nodes |");
    println!("|---|---|---|---|---|---|---|---|---|---|---|");
    for mbit in env_list("MBIT", &[20, 100, 500]) {
        for viewers in env_list("VIEWERS", &[1, 4, 12]) {
            for file in [File::Nobody, File::AnotherPeer, File::AViewer] {
                call(mbit, viewers as usize, load, file).await;
            }
        }
    }
}

/// Every shape on every path, or the ones `ONLY` names: each of its words
/// has to be in the row's name.
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "throughput benchmark; run explicitly with --ignored --nocapture"]
async fn one_link_at_full_speed() {
    let only = std::env::var("ONLY").unwrap_or_default();
    let wants = |name: &str| only.split(' ').all(|w| name.contains(w));
    let mut rows = Vec::new();
    for path in ["direct", "tcp", "ws", "relay"] {
        // Leaked: a row's name lives as long as the report.
        let named = |shape: &str| -> &'static str { format!("{path}/{shape}").leak() };
        let name = named("datagrams");
        if wants(name) {
            rows.push(datagrams(name, ends(name).await).await);
        }
        let name = named("resource");
        if wants(name) {
            rows.push(resource(name, ends(name).await).await);
        }
        let name = named("stream");
        if wants(name) {
            rows.push(stream(name, ends(name).await, 1).await);
        }
        let name = named("streams8");
        if wants(name) {
            rows.push(stream(name, ends(name).await, 8).await);
        }
        let name = named("both");
        if wants(name) {
            rows.push(both(name, ends(name).await).await);
        }
        let name = named("frames");
        if wants(name) {
            rows.push(frames(name, ends(name).await, false).await);
        }
        let name = named("frames+stream");
        if wants(name) {
            rows.push(frames(name, ends(name).await, true).await);
        }
    }
    report(&rows);
}
