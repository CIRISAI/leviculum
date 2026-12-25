//! What one link carries at full speed (+ciris).
//!
//! `transport_fanout_bench` measures a node under many links. This one
//! measures a single link pushed as hard as it goes, on the two paths a
//! downstream node uses for bulk data and 4K media: a punched direct path
//! (UDP, 1400 byte packets) and a TCP interface. Both shapes run on each:
//!
//! - **datagrams**: `send_unordered` in a tight loop. Reports what arrived,
//!   not what was offered, and the loss.
//! - **bulk**: one resource, from the call to the peer's completion proof.
//!
//! Real nodes, real sockets, loopback, both ends in this process: the rates
//! are what the two ends together manage on this machine, so they understate
//! two machines.
//!
//! ```text
//! cargo test --release -p leviculum-std --test high_rate_bench -- \
//!   --ignored --nocapture --test-threads=1
//! SECS=5 BULK_MIB=256 HIGH_RATE_JSON=out.json   # knobs
//! ```

use std::net::{SocketAddr, TcpListener as StdTcpListener, UdpSocket as StdUdpSocket};
use std::sync::atomic::{AtomicU16, AtomicU64, Ordering};
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::direct_link::ProbeProtocol;
use leviculum_core::node::DirectLinkPolicy;
use leviculum_core::resource::ResourceStrategy;
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity, LinkId};
use leviculum_std::direct_link::DirectLinkSettings;
use leviculum_std::driver::{LinkHandle, ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::{EventReceiver, NodeEvent};

static PORT_COUNTER: AtomicU16 = AtomicU16::new(62600);

fn next_port() -> u16 {
    loop {
        let candidate = PORT_COUNTER.fetch_add(1, Ordering::Relaxed);
        if candidate >= 63200 {
            PORT_COUNTER.store(62600, Ordering::Relaxed);
            continue;
        }
        if StdTcpListener::bind(("127.0.0.1", candidate)).is_ok()
            && StdUdpSocket::bind(("0.0.0.0", candidate)).is_ok()
        {
            return candidate;
        }
    }
}

fn env_u64(key: &str, default: u64) -> u64 {
    std::env::var(key)
        .ok()
        .and_then(|v| v.parse().ok())
        .unwrap_or(default)
}

/// CPU seconds this process has used, user and system.
fn cpu_seconds() -> f64 {
    let stat = std::fs::read_to_string("/proc/self/stat").unwrap_or_default();
    let after = stat.rsplit(')').next().unwrap_or("");
    let f: Vec<&str> = after.split_whitespace().collect();
    let ticks = |i: usize| f.get(i).and_then(|v| v.parse::<f64>().ok()).unwrap_or(0.0);
    (ticks(11) + ticks(12)) / 100.0
}

async fn start(builder: ReticulumNodeBuilder) -> (ReticulumNode, EventReceiver) {
    let storage = tempfile::tempdir().expect("tempdir");
    let mut node = builder
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("build node");
    std::mem::forget(storage);
    node.start().await.expect("start node");
    let rx = node.take_event_receiver().expect("event rx");
    (node, rx)
}

async fn next_event(
    rx: &mut EventReceiver,
    window: Duration,
    mut pred: impl FnMut(&NodeEvent) -> bool,
) -> Option<NodeEvent> {
    let deadline = tokio::time::Instant::now() + window;
    loop {
        match tokio::time::timeout_at(deadline, rx.recv()).await {
            Ok(Some(ev)) if pred(&ev) => return Some(ev),
            Ok(Some(_)) => {}
            Ok(None) | Err(_) => return None,
        }
    }
}

/// One link between two nodes, and what keeps it up.
struct Pair {
    /// Takes the traffic.
    a: ReticulumNode,
    a_rx: EventReceiver,
    /// Sends it.
    b: ReticulumNode,
    b_rx: EventReceiver,
    link: LinkId,
    handle: LinkHandle,
    _relay: Option<(ReticulumNode, EventReceiver)>,
}

fn destination() -> (Destination, [u8; 32], DestinationHash) {
    let identity = Identity::generate(&mut rand_core::OsRng);
    let key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
    let mut dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "bench",
        &["highrate"],
    )
    .expect("destination");
    dest.set_accepts_links(true);
    let hash = *dest.hash();
    (dest, key, hash)
}

async fn link(
    a: &ReticulumNode,
    b: &ReticulumNode,
    b_rx: &mut EventReceiver,
) -> (LinkHandle, DestinationHash) {
    let (dest, key, hash) = destination();
    a.register_destination(dest);
    a.announce_destination(&hash, Some(b"a"))
        .await
        .expect("announce");
    next_event(b_rx, Duration::from_secs(8), |ev| {
        matches!(ev, NodeEvent::AnnounceReceived { announce, .. }
            if *announce.destination_hash() == *hash.as_bytes())
    })
    .await
    .expect("b learns a's destination");
    let handle = b.connect(&hash, &key).await.expect("connect");
    b.await_link_established(handle.link_id())
        .await
        .expect("link");
    (handle, hash)
}

/// a listens on TCP, b dials it.
async fn tcp_pair() -> Pair {
    let addr: SocketAddr = format!("127.0.0.1:{}", next_port()).parse().unwrap();
    let (a, a_rx) = start(
        ReticulumNodeBuilder::new()
            .enable_transport(false)
            .add_tcp_server(addr),
    )
    .await;
    let (b, mut b_rx) = start(
        ReticulumNodeBuilder::new()
            .enable_transport(false)
            .add_tcp_client(addr),
    )
    .await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (handle, _) = link(&a, &b, &mut b_rx).await;
    Pair {
        link: *handle.link_id(),
        a,
        a_rx,
        b,
        b_rx,
        handle,
        _relay: None,
    }
}

/// a and b meet through a relay, then punch; the link runs on the direct path.
async fn direct_pair() -> Pair {
    let (tcp, facilitator) = (next_port(), next_port());
    let relay = start(
        ReticulumNodeBuilder::new()
            .enable_transport(true)
            .add_tcp_server(format!("127.0.0.1:{tcp}").parse().unwrap())
            .direct_link({
                let mut s = DirectLinkSettings::default();
                s.facilitator_port = Some(facilitator);
                s
            }),
    )
    .await;
    let leaf = |accept: bool| {
        let mut s = DirectLinkSettings::default();
        s.facilitator = Some(format!("127.0.0.1:{facilitator}"));
        s.protocol = ProbeProtocol::Rnsp;
        if accept {
            s.policy = DirectLinkPolicy::AcceptAll;
        }
        ReticulumNodeBuilder::new()
            .enable_transport(false)
            .add_tcp_client(format!("127.0.0.1:{tcp}").parse().unwrap())
            .direct_link(s)
    };
    let (a, mut a_rx) = start(leaf(true)).await;
    let (b, mut b_rx) = start(leaf(false)).await;
    tokio::time::sleep(Duration::from_millis(600)).await;
    let (handle, hash) = link(&a, &b, &mut b_rx).await;
    let id = *handle.link_id();
    b.propose_direct_link(&id).await.expect("propose");
    for rx in [&mut b_rx, &mut a_rx] {
        let up = next_event(rx, Duration::from_secs(20), |ev| {
            matches!(
                ev,
                NodeEvent::DirectLinkEstablished { .. } | NodeEvent::DirectLinkFailed { .. }
            )
        })
        .await;
        assert!(
            matches!(up, Some(NodeEvent::DirectLinkEstablished { .. })),
            "the punch: {up:?}"
        );
    }
    let deadline = tokio::time::Instant::now() + Duration::from_secs(8);
    while b.hops_to(&hash) != Some(1) && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(50)).await;
    }
    assert_eq!(b.hops_to(&hash), Some(1), "on the direct path");
    Pair {
        link: id,
        a,
        a_rx,
        b,
        b_rx,
        handle,
        _relay: Some(relay),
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
                     \"loss\":{:.5},\"cpu_s_per_gbit\":{:.3}}}",
                    r.name, r.unit_bytes, r.gbit_s, r.units_s, r.loss, r.cpu_s_per_gbit
                )
            })
            .collect();
        let _ = std::fs::write(path, format!("[{}]\n", body.join(",\n ")));
    }
}

/// `send_unordered` as fast as the link takes it, for `SECS`.
async fn datagrams(name: &'static str, pair: Pair) -> Row {
    let secs = env_u64("SECS", 5);
    let mdu = pair.b.link_datagram_mdu(&pair.link).expect("mdu");
    let payload = vec![0x5Au8; mdu];
    let got = Arc::new(AtomicU64::new(0));
    let got_bytes = Arc::new(AtomicU64::new(0));
    let mut a_rx = pair.a_rx;
    let mut b_rx = pair.b_rx;
    let (n, b) = (Arc::clone(&got), Arc::clone(&got_bytes));
    let drain = tokio::spawn(async move {
        while let Some(ev) = a_rx.recv().await {
            if let NodeEvent::LinkDatagramReceived { data, .. } = ev {
                n.fetch_add(1, Ordering::Relaxed);
                b.fetch_add(data.len() as u64, Ordering::Relaxed);
            }
        }
    });
    let quiet = tokio::spawn(async move { while b_rx.recv().await.is_some() {} });

    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let mut sent = 0u64;
    let mut refused = 0u64;
    while t0.elapsed() < Duration::from_secs(secs) {
        match pair.handle.send_unordered(&payload).await {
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
    let stats = pair.a.link_datagram_stats(&pair.link);
    let gbit = bytes as f64 * 8.0 / 1e9;
    drain.abort();
    quiet.abort();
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
async fn bulk(name: &'static str, pair: Pair) -> Row {
    let mib = env_u64("BULK_MIB", 64) as usize;
    let data: Vec<u8> = (0..mib * 1024 * 1024)
        .map(|i| ((i * 31) >> 3) as u8)
        .collect();
    let mut a_rx = pair.a_rx;
    let mut b_rx = pair.b_rx;
    pair.a
        .set_resource_strategy(&pair.link, ResourceStrategy::AcceptAll)
        .expect("strategy");
    let drain = tokio::spawn(async move { while a_rx.recv().await.is_some() {} });
    let quiet = tokio::spawn(async move { while b_rx.recv().await.is_some() {} });
    let cpu0 = cpu_seconds();
    let t0 = Instant::now();
    let limit = Duration::from_secs(env_u64("BULK_LIMIT_SECS", 60));
    let outcome = tokio::time::timeout(limit, async {
        let (_, sent) = pair
            .b
            .send_resource_awaited(&pair.link, &data, None, false)
            .await
            .map_err(|e| format!("{e}"))?;
        sent.await.map_err(|e| format!("{e:?}")).map(|_| ())
    })
    .await;
    let elapsed = t0.elapsed().as_secs_f64();
    let cpu = cpu_seconds() - cpu0;
    drain.abort();
    quiet.abort();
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

/// Every shape on every path, or the ones `ONLY` names (`direct`, `tcp`,
/// `datagrams`, `bulk`).
#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
#[ignore = "throughput benchmark; run explicitly with --ignored --nocapture"]
async fn one_link_at_full_speed() {
    let only = std::env::var("ONLY").unwrap_or_default();
    let wants = |name: &str| only.split(' ').all(|w| name.contains(w));
    let mut rows = Vec::new();
    if wants("direct/datagrams") {
        rows.push(datagrams("direct/datagrams", direct_pair().await).await);
    }
    if wants("direct/bulk") {
        rows.push(bulk("direct/bulk", direct_pair().await).await);
    }
    if wants("tcp/datagrams") {
        rows.push(datagrams("tcp/datagrams", tcp_pair().await).await);
    }
    if wants("tcp/bulk") {
        rows.push(bulk("tcp/bulk", tcp_pair().await).await);
    }
    report(&rows);
}
