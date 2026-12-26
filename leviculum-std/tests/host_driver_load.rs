//! The host load of the base, measured through the std driver's own poll
//! loop (LV-1006, order A2, host part).
//!
//! # Why this file exists
//!
//! Audit 2516 found that the host figures of a per-call budget came from a
//! hand-written loop around `NodeCore::handle_timeout`. The daemon does not
//! poll that way: `run_event_loop` (`leviculum-std/src/driver/mod.rs`, the
//! timer branch "Branch 3") sleeps until `next_poll` and re-arms it from the
//! call's deadline with `delta.clamp(1, 1000)`, so a core that says "due
//! now" is polled again no sooner than 1 ms later. A budget that spreads
//! work over calls costs at least 1 ms per call there.
//!
//! This file measures the base before any such budget, through that loop
//! and nothing else. It starts a real `ReticulumNode`, whose `start()`
//! spawns `run_event_loop`, and observes it through a `CoreProcessor`: the
//! loop calls `CoreProcessor::on_tick` from the same timer branch, under the
//! same core lock, right after `handle_timeout` (`processor::run_tick`). One
//! `on_tick` is therefore one poll of the timer branch, and what the hook
//! reads of the core is the state that poll left.
//!
//! The hook installs each load straight into the core's storage, due at one
//! instant `T` a little in the future, so the loop's own deadline wakes it:
//!
//!  * case `a`: 10 000 paths whose `expires_ms` is `T`;
//!  * case `b`: 1000 relay rebroadcasts (announce-table entries, hops 2,
//!    `retransmit_at_ms = T`), ten UDP interfaces, none capped;
//!  * case `c`: the same with the announce-cap bitrate of an RNode at the
//!    default PHY registered on one interface, through the core call the
//!    driver makes for an RNode (`core.register_interface_bitrate`,
//!    `driver/mod.rs`, "Codeberg #404"), and nine uncapped ones.
//!
//! Per case it prints one line
//! `HOST_DRIVER case=<a|b|c> calls=<n> immediate=<n> wall_ms=<ms>
//! last_rebroadcast_delay_ms=<ms>`:
//!
//!  * `calls`: timer-branch polls from the first one at or after `T` to the
//!    one that finished the work, both included;
//!  * `immediate`: of those, the polls after which the core's
//!    `next_deadline()` was at or before its `now_ms()`, i.e. "due now";
//!  * `wall_ms`: wall time from `T` to the moment the hook ran in the poll
//!    that finished, i.e. after `handle_timeout` and the timer branch's
//!    sweeps, under the core lock, and BEFORE that poll's `dispatch_output`
//!    hands the actions to the interfaces: the dispatch is not in it;
//!  * `last_rebroadcast_delay_ms`: core clock at the poll in which the last
//!    of the 1000 entries fired, minus `T` (`-` for case `a`). "Fired" is
//!    the scheduler's decision (the entry's `retries` went up or the entry
//!    is gone), not the capped interface's queue reaching the air.
//!
//! The work is finished when the load is gone (no installed path left, or
//! every installed entry fired) AND the poll was not "due now", so work the
//! core still owes for the next call (a spread `PathLost` report) counts.
//!
//! A control line `HOST_DRIVER_CONTROL case=a1` runs case `a` with one
//! path. It gives the wake latency of the loop and the hook's fixed cost
//! only: the hook's scan of the installed hashes grows with the load, and
//! in the full cases that scan is inside `wall_ms`.
//!
//! These are measurements, not bounds: the test asserts only its premises
//! (the load was installed whole, the cap is registered where it should be,
//! the work finished within the wait).
//!
//! Run: `cargo test -p leviculum-std --test host_driver_load -- --nocapture`

use std::net::UdpSocket;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use rand_core::{OsRng, RngCore};

use leviculum_core::constants::{RANDOM_HASHBYTES, TRUNCATED_HASHBYTES};
use leviculum_core::node::NodeEvent;
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::rnode::{announce_cap_bitrate_bps, derive_preamble_symbols};
use leviculum_core::storage_types::{AnnounceEntry, PathEntry};
use leviculum_core::traits::Storage;
use leviculum_core::transport::TickOutput;
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::driver::{CoreProcessor, ReticulumNodeBuilder, StdNodeCore};

/// Host-wide listener-port allocator; `ports` needs it in scope.
#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

/// Every socket here binds port 0, the kernel picks, and the number is read
/// back: no number exists before something holds it (Codeberg nightly #509).
#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

/// Paths of case `a`.
const PATHS: usize = 10_000;
/// Relay rebroadcasts of cases `b` and `c`.
const REBROADCASTS: usize = 1000;
/// UDP interfaces of every case: in case `c` one capped, nine uncapped.
const INTERFACES: usize = 10;
/// How far past the install poll the load falls due, so that the loop's own
/// deadline, not the install poll, is what wakes it.
const DUE_AFTER_MS: u64 = 50;
/// How long a case may take before the test gives up on it.
const CASE_WAIT: Duration = Duration::from_secs(15);

type Hash = [u8; TRUNCATED_HASHBYTES];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Case {
    /// The control: case `a` with one path.
    A1,
    A,
    B,
    C,
}

impl Case {
    fn name(self) -> &'static str {
        match self {
            Case::A1 => "a1",
            Case::A => "a",
            Case::B => "b",
            Case::C => "c",
        }
    }
}

/// What the test hands the hook to install.
enum Load {
    Paths(Vec<Hash>),
    Rebroadcasts {
        entries: Vec<(Hash, Vec<u8>)>,
        capped: bool,
    },
}

/// What the hook found, per case.
#[derive(Debug, Clone)]
struct Measurement {
    calls: usize,
    immediate: usize,
    wall_ms: f64,
    last_rebroadcast_delay_ms: Option<u64>,
}

/// A load installed and not yet finished.
struct Armed {
    due_ms: u64,
    due_at: Instant,
    paths: Vec<Hash>,
    entries: Vec<Hash>,
    calls: usize,
    immediate: usize,
    last_fired_ms: Option<u64>,
}

#[derive(Default)]
struct ProbeState {
    pending: Option<Load>,
    armed: Option<Armed>,
    done: Option<Measurement>,
    /// Premise failures found inside the hook; the test asserts it empty.
    premise: Vec<String>,
    /// The core ids of the UDP interfaces, as the hook found them.
    interface_ids: Vec<usize>,
    /// The capped interface of case `c`.
    capped_id: Option<usize>,
}

struct Probe(Arc<Mutex<ProbeState>>);

/// The announce-cap bitrate an RNode at the default PHY registers
/// (869463000 Hz, BW 125000, SF8, CR 4:5).
fn rnode_default_bitrate() -> u32 {
    announce_cap_bitrate_bps(125_000, 8, 5, derive_preamble_symbols(8, 5, 125_000))
}

impl Probe {
    fn install(state: &mut ProbeState, core: &mut StdNodeCore, now_ms: u64, load: Load) {
        let ids: Vec<usize> = (0..256)
            .filter(|id| core.interface_name(*id).is_some())
            .collect();
        if ids.len() != INTERFACES {
            state.premise.push(format!(
                "expected the {INTERFACES} UDP interfaces in the core, found {:?}",
                ids.iter()
                    .map(|id| (*id, core.interface_name(*id).map(str::to_string)))
                    .collect::<Vec<_>>()
            ));
            return;
        }
        state.interface_ids = ids.clone();
        let due_ms = now_ms + DUE_AFTER_MS;
        let due_at = Instant::now() + Duration::from_millis(DUE_AFTER_MS);
        // Arrived on the last interface. A relayed announce is offered to
        // every interface, the arrival one included (`forward_on_all`,
        // `broadcast_announce_with_caps`): all ten send in case b, the
        // capped first one and nine uncapped in case c.
        let arrival = ids[INTERFACES - 1];
        let mut armed = Armed {
            due_ms,
            due_at,
            paths: Vec::new(),
            entries: Vec::new(),
            calls: 0,
            immediate: 0,
            last_fired_ms: None,
        };
        match load {
            Load::Paths(hashes) => {
                let before = core.storage().path_count();
                for hash in &hashes {
                    core.storage_mut().set_path(
                        *hash,
                        PathEntry {
                            hops: 2,
                            expires_ms: due_ms,
                            interface_index: arrival,
                            random_blobs: Vec::new(),
                            next_hop: Some([0x5a; TRUNCATED_HASHBYTES]),
                            via_peer: None,
                        },
                    );
                }
                let after = core.storage().path_count();
                if after != before + hashes.len() {
                    state.premise.push(format!(
                        "path table took {} of {} paths",
                        after - before,
                        hashes.len()
                    ));
                }
                armed.paths = hashes;
            }
            Load::Rebroadcasts { entries, capped } => {
                if capped {
                    let id = ids[0];
                    core.register_interface_bitrate(id, rnode_default_bitrate());
                    state.capped_id = Some(id);
                }
                for &id in &ids {
                    let want = capped && id == ids[0];
                    if core.interface_announce_cap(id).is_some() != want {
                        state.premise.push(format!(
                            "interface {id}: announce cap {:?}, wanted capped={want}",
                            core.interface_announce_cap(id)
                        ));
                    }
                }
                for (hash, raw) in &entries {
                    core.storage_mut().set_announce(
                        *hash,
                        AnnounceEntry {
                            timestamp_ms: now_ms,
                            hops: 2,
                            retries: 0,
                            retransmit_at_ms: Some(due_ms),
                            raw_packet: raw.clone(),
                            receiving_interface_index: arrival,
                            target_interface: None,
                            local_rebroadcasts: 0,
                            block_rebroadcasts: false,
                        },
                    );
                }
                let installed = entries
                    .iter()
                    .filter(|(h, _)| core.storage().get_announce(h).is_some())
                    .count();
                if installed != entries.len() {
                    state.premise.push(format!(
                        "announce table took {installed} of {} entries",
                        entries.len()
                    ));
                }
                armed.entries = entries.into_iter().map(|(h, _)| h).collect();
            }
        }
        state.armed = Some(armed);
    }
}

impl CoreProcessor for Probe {
    fn on_event(&mut self, _core: &mut StdNodeCore, _event: &NodeEvent) -> TickOutput {
        TickOutput::empty()
    }

    fn on_tick(&mut self, core: &mut StdNodeCore, now_ms: u64) -> TickOutput {
        let Ok(mut state) = self.0.lock() else {
            return TickOutput::empty();
        };
        if let Some(armed) = state.armed.as_mut() {
            if now_ms >= armed.due_ms {
                armed.calls += 1;
                let due_now = core.next_deadline().is_some_and(|d| d <= core.now_ms());
                if due_now {
                    armed.immediate += 1;
                }
                let paths_left = armed
                    .paths
                    .iter()
                    .any(|h| core.storage().get_path(h).is_some());
                let unfired = armed.entries.iter().any(|h| {
                    core.storage()
                        .get_announce(h)
                        .is_some_and(|e| e.retries == 0)
                });
                if !armed.entries.is_empty() && !unfired && armed.last_fired_ms.is_none() {
                    armed.last_fired_ms = Some(now_ms);
                }
                if !paths_left && !unfired && !due_now {
                    let wall = armed.due_at.elapsed();
                    let measurement = Measurement {
                        calls: armed.calls,
                        immediate: armed.immediate,
                        wall_ms: wall.as_secs_f64() * 1000.0,
                        last_rebroadcast_delay_ms: armed
                            .last_fired_ms
                            .map(|at| at.saturating_sub(armed.due_ms)),
                    };
                    state.armed = None;
                    state.done = Some(measurement);
                }
            }
        } else if let Some(load) = state.pending.take() {
            Self::install(&mut state, core, now_ms, load);
        }
        TickOutput::empty()
    }
}

/// A valid signed announce of a fresh destination, as it arrived over one
/// hop (Header 1, wire hops 1).
fn signed_announce() -> (Hash, Vec<u8>) {
    let identity = Identity::generate(&mut OsRng);
    let dest = Destination::new(
        Some(identity),
        Direction::In,
        DestinationType::Single,
        "hostload",
        &["relay"],
    )
    .expect("destination");
    let id = dest.identity().expect("identity");
    let mut random_hash = [0u8; RANDOM_HASHBYTES];
    OsRng.fill_bytes(&mut random_hash);
    let app_data = b"load";

    let mut signed = Vec::new();
    signed.extend_from_slice(dest.hash().as_bytes());
    signed.extend_from_slice(&id.public_key_bytes());
    signed.extend_from_slice(dest.name_hash());
    signed.extend_from_slice(&random_hash);
    signed.extend_from_slice(app_data);
    let signature = id.sign(&signed).expect("sign");

    let mut payload = Vec::new();
    payload.extend_from_slice(&id.public_key_bytes());
    payload.extend_from_slice(dest.name_hash());
    payload.extend_from_slice(&random_hash);
    payload.extend_from_slice(&signature);
    payload.extend_from_slice(app_data);

    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Single,
            packet_type: PacketType::Announce,
        },
        hops: 1,
        transport_id: None,
        destination_hash: dest.hash().into_bytes(),
        context: PacketContext::None,
        data: PacketData::Owned(payload),
    };
    let mut buf = vec![0u8; packet.packed_size()];
    let len = packet.pack(&mut buf).expect("pack");
    buf.truncate(len);
    (dest.hash().into_bytes(), buf)
}

fn random_hash() -> Hash {
    let mut h = [0u8; TRUNCATED_HASHBYTES];
    OsRng.fill_bytes(&mut h);
    h
}

/// Start a transport node with [`INTERFACES`] UDP interfaces that all send
/// to one sink socket, hand the hook `load`, and wait for its measurement.
async fn run_case(case: Case, load: Load) -> Measurement {
    // The sink the interfaces forward to; held for the whole case, so its
    // port exists only while something holds it.
    let sink = UdpSocket::bind(ports::LOOPBACK_ANY_PORT).expect("bind sink");
    let sink_addr = sink.local_addr().expect("sink addr");
    let storage = tempfile::tempdir().expect("tempdir");
    let state = Arc::new(Mutex::new(ProbeState::default()));
    let mut builder = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .storage_path(storage.path().to_path_buf())
        .core_processor(Probe(Arc::clone(&state)));
    for _ in 0..INTERFACES {
        builder = builder.add_udp_interface(ports::LOOPBACK_ANY_PORT, sink_addr);
    }
    let mut node = builder.build().await.expect("build");
    node.start().await.expect("start");
    // The daemon's application drains its events; so does this one.
    let mut events = node.take_event_receiver().expect("event receiver");
    let drain = tokio::spawn(async move { while events.recv().await.is_some() {} });

    state.lock().expect("state").pending = Some(load);
    let started = Instant::now();
    let measurement = loop {
        {
            let st = state.lock().expect("state");
            assert!(
                st.premise.is_empty(),
                "case {}: premise: {:?}",
                case.name(),
                st.premise
            );
            if let Some(m) = st.done.clone() {
                break m;
            }
        }
        assert!(
            started.elapsed() < CASE_WAIT,
            "case {}: the loop did not finish the load within {CASE_WAIT:?}",
            case.name()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    };
    if case == Case::C {
        let st = state.lock().expect("state");
        assert!(st.capped_id.is_some(), "case c registered no cap");
    }
    node.stop().await.expect("stop");
    drain.abort();
    measurement
}

fn print(case: Case, m: &Measurement) {
    let delay = m
        .last_rebroadcast_delay_ms
        .map_or_else(|| "-".to_string(), |d| d.to_string());
    let tag = if case == Case::A1 {
        "HOST_DRIVER_CONTROL"
    } else {
        "HOST_DRIVER"
    };
    println!(
        "{tag} case={} calls={} immediate={} wall_ms={:.3} last_rebroadcast_delay_ms={}",
        case.name(),
        m.calls,
        m.immediate,
        m.wall_ms,
        delay
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn host_load_through_the_driver_poll_loop() {
    let control = run_case(Case::A1, Load::Paths(vec![random_hash()])).await;
    print(Case::A1, &control);
    assert!(control.calls >= 1);

    let paths: Vec<Hash> = (0..PATHS).map(|_| random_hash()).collect();
    let a = run_case(Case::A, Load::Paths(paths)).await;
    print(Case::A, &a);
    assert!(a.calls >= 1);

    let announces: Vec<(Hash, Vec<u8>)> = (0..REBROADCASTS).map(|_| signed_announce()).collect();
    let b = run_case(
        Case::B,
        Load::Rebroadcasts {
            entries: announces.clone(),
            capped: false,
        },
    )
    .await;
    print(Case::B, &b);
    assert!(b.last_rebroadcast_delay_ms.is_some());

    let c = run_case(
        Case::C,
        Load::Rebroadcasts {
            entries: announces,
            capped: true,
        },
    )
    .await;
    print(Case::C, &c);
    assert!(c.last_rebroadcast_delay_ms.is_some());
}
