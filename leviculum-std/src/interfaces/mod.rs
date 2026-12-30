//! Network interfaces
//!
//! Interfaces handle the physical layer communication for Reticulum.
//! Each interface type runs as a spawned tokio task communicating through
//! channels. `InterfaceHandle` represents the event loop's end of the
//! channel pair, and `InterfaceRegistry` manages all active handles.
//!
//! `InterfaceHandle` implements [`leviculum_core::traits::Interface`] so that
//! core's [`dispatch_actions()`](leviculum_core::transport::dispatch_actions)
//! can route packets to interfaces directly.

pub(crate) mod airtime;
pub mod auto_interface;
// BLE rides BlueZ over D-Bus, which exists only on Linux (see this crate's
// Cargo.toml for why the dependency is target-gated), and only with the `ble`
// feature (#463).
#[cfg(all(feature = "ble", target_os = "linux"))]
pub(crate) mod ble;
pub(crate) mod byte_channel;
pub(crate) mod census;
pub(crate) mod direct_udp;
pub(crate) mod firmware_request;
pub(crate) mod frame_out;
pub use byte_channel::ByteChannelHandle;
pub use firmware_request::{
    request_firmware, request_firmware_announce, request_firmware_media_restore,
    request_firmware_media_silence, request_firmware_reset, FirmwareRequest,
    FIRMWARE_ANNOUNCE_SIGNAL, FIRMWARE_MEDIA_RESTORE_SIGNAL, FIRMWARE_MEDIA_SILENCE_SIGNAL,
};
pub(crate) mod goodbye;
pub mod hdlc;
#[cfg(feature = "i2p")]
pub(crate) mod i2p;
pub(crate) use goodbye::{RadioGoodbyes, GOODBYE_BOUND};
pub(crate) mod inventory;
pub(crate) mod ipc;
pub use ipc::{set_shared_instance_transport, shared_instance_transport, SharedInstanceTransport};
// The byte-stream family below (kiss, pipe, rnode, serial) is the `serial`
// feature (#463).
#[cfg(feature = "serial")]
pub(crate) mod kiss;
pub(crate) mod local;
pub use local::{
    probe_shared_instance, shared_instance_rpc_socket_display, shared_instance_socket_display,
};
pub(crate) mod netdevice;
#[cfg(feature = "serial")]
pub(crate) mod pipe;
#[cfg(feature = "serial")]
pub use pipe::PipeClientHandle;
#[cfg(feature = "serial")]
pub(crate) mod rnode;
#[cfg(feature = "serial")]
pub use rnode::{
    RNodeChannelConfig, RNodeChannelFactory, RNodeChannelHalves, RNodeChannelHandle,
    RNodeChannelOpenFuture, TX_HOLD_SPREAD_SLOTS,
};
#[cfg(feature = "serial")]
pub(crate) mod serial;
#[cfg(feature = "serial")]
pub mod serial_mux;
#[cfg(feature = "serial")]
pub use serial::{radio_bring_up, radio_pricing_phy, remembered_media_profile, RadioBringUp};
pub(crate) mod tcp;
pub(crate) mod tcp_admission;
pub use tcp::{disable_fault_injection, enable_fault_injection, TcpClientHandle};
pub(crate) mod udp;
pub(crate) mod udp_batch;

use std::sync::atomic::{AtomicBool, AtomicU8, Ordering};
use std::sync::{Arc, Mutex, OnceLock};

use crate::counter64::Counter64;
use crate::sync_ext::MutexRecover;
use std::time::{Duration, Instant};

use leviculum_core::constants::HEADER_MINSIZE;
use leviculum_core::framing::hdlc::Deframer;
use leviculum_core::traits::{InterfaceError, InterfaceKind, InterfaceMode};
use leviculum_core::transport::InterfaceId;
use tokio::sync::{mpsc, oneshot, Notify};

use self::airtime::AirtimeCredit;

/// Monotonic wall-clock in milliseconds since the process-local anchor.
///
/// CRITICAL: this anchor MUST match Transport's SystemClock anchor so
/// that `last_update_ms` values stored by the credit bucket
/// (via try_send_prioritized) and `now_ms` values read by the retry
/// scheduler (via interface_next_slot_ms) are in the same frame.
/// A drift of even a few seconds flips `earliest_fit_time` into
/// returning "ready now" when the bucket is actually in deficit,
/// silently defeating retry deferral.
///
/// `init_clock_anchor` must be called from the driver with the
/// Transport SystemClock's start instant BEFORE any `now_ms()` call.
/// If `init_clock_anchor` was never called, we fall back to anchoring
/// at first `now_ms()` invocation, this is safe for unit tests that
/// never touch Transport's clock.
static CLOCK_ANCHOR: OnceLock<Instant> = OnceLock::new();

pub(crate) fn init_clock_anchor(anchor: Instant) {
    // First writer wins. If the driver calls this before any TX,
    // Transport and the bucket share a frame. If the bucket saw a
    // try_send BEFORE the driver called this, the OnceLock already
    // holds the bucket's fallback anchor, the driver's call is a
    // no-op. That's a programming error (driver must init first) but
    // does no harm: both frames are still self-consistent, just
    // offset by <1s.
    let _ = CLOCK_ANCHOR.set(anchor);
}

fn now_ms() -> u64 {
    let boot = CLOCK_ANCHOR.get_or_init(Instant::now);
    boot.elapsed().as_millis() as u64
}

/// Speed sampling state, updated every second by the traffic counter task.
struct SpeedState {
    prev_rx: u64,
    prev_tx: u64,
    prev_time: Instant,
    cached_rxs: f64,
    cached_txs: f64,
}

/// Latest radio statistics reported by an RNode over KISS `CMD_STAT_*`
/// (Codeberg #25).
///
/// Field names and units mirror Python `RNodeInterface`'s `r_*` attributes as
/// surfaced through `Reticulum.get_interface_stats()`, which copies them out
/// starting at `r_airtime_short` (Reticulum.py:1371-1420),
/// so rnstatus/lnstatus render the radio rows without special-casing:
///
/// - `airtime_short`/`airtime_long`, `channel_load_short`/`channel_load_long`:
///   percent (raw device u16 / 100.0), default `0.0` before the first report.
/// - `noise_floor`: dBm (`raw - 157`), `None` until the device reports it.
/// - `cpu_temp`: temperature in Celsius (`raw - 120`), clamped to `[-30, 90]`
///   and `None` outside that range (Python `r_temperature`/`cpu_temp`).
/// - `battery_state`/`battery_percent`: only surfaced once the state leaves
///   `Unknown` (Python only emits the keys when `r_battery_state != 0x00`).
/// - `last_rssi`/`last_snr`: most recent `CMD_STAT_RSSI` (dBm) and
///   `CMD_STAT_SNR` (dB, `raw * 0.25`). Python does not place these in the
///   `interface_stats` dict (they feed per-packet RSSI/SNR reporting); we
///   emit them as additive keys, omitted until the first report, so the
///   operator can read the last packet's signal off lnstatus (the instrument
///   for rig-verifying txpower changes, Codeberg #76).
#[derive(Debug, Clone, Copy, Default)]
pub(crate) struct RadioStats {
    pub airtime_short: f64,
    pub airtime_long: f64,
    pub channel_load_short: f64,
    pub channel_load_long: f64,
    pub noise_floor: Option<i16>,
    pub cpu_temp: Option<i16>,
    pub battery_state: leviculum_core::rnode::BatteryState,
    pub battery_percent: u8,
    pub last_rssi: Option<i16>,
    pub last_snr: Option<f64>,
}

/// Shared I/O counters for an interface, readable from the RPC handler.
///
/// Created by each interface spawn function, cloned into the I/O task.
/// The RPC handler reads these via `InterfaceStatsMap`.
///
/// `rx_bytes`/`tx_bytes` are written by I/O tasks through [`Counter64`],
/// which is a lock-free `AtomicU64` on every target that has one and a
/// mutex-guarded `u64` on the 32-bit targets that do not (Codeberg #415).
/// Either way they are 64 bits wide: byte totals that wrap at 4 GiB on a
/// long-running router are a reporting bug, not a portability saving.
/// `speed` is updated every second by a background task (see
/// `spawn_traffic_counter`) and read by the RPC handler.
///
/// `radio` holds the latest RNode `CMD_STAT_*` values (Codeberg #25). It is
/// `None` for non-radio interfaces (TCP/UDP/Auto/Local); RNode interfaces set
/// it to `Some(RadioStats::default())` at spawn so the stats keys are always
/// present (mirroring Python's `hasattr(interface, "r_airtime_short")` gate).
pub(crate) struct InterfaceCounters {
    pub rx_bytes: Counter64,
    pub tx_bytes: Counter64,
    /// Frames dropped by the TEST-ONLY `test_drop_direct_ingress` filter
    /// (see [`test_drop_direct_ingress_frame`]). Always 0 in production.
    /// Only the `serial` family arms the filter, so without that feature
    /// nothing reads it; the counter stays real either way (#463).
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub test_direct_ingress_drops: Counter64,
    /// Outgoing frames dropped from the RNode host-side send queue because
    /// it exceeded its cap while TX was held (a dropped frame must be
    /// counted, never silent).
    pub tx_queue_drops: Counter64,
    /// Payload bytes of those dropped frames, in the same currency as
    /// `tx_bytes` (Python `tx_dropped_bytes`, the `txdrb` stats key).
    pub tx_dropped_bytes: Counter64,
    /// Outgoing frames the RNode host-side send queue refused because the
    /// same bytes were already queued and not yet handed to the modem. Not a
    /// loss: the queued copy still goes out, so these are not drops either.
    pub tx_queue_dedup: Counter64,
    /// Outgoing frames the RNode host-side send queue threw away at dequeue
    /// because they had waited longer than
    /// `leviculum_queue_budget::HOLD_MAX_AGE_MS` behind a duty hold (#433).
    /// A loss, so each one is also in `tx_queue_drops`; this names the cause.
    pub tx_stale_drops: Counter64,
    /// Frames an RNode modem was handed and did not account for on its own
    /// airtime ledger: written over the serial line, never keyed, and never
    /// answered for (the RNode firmware is silent on six of its ten paths
    /// from an accepted frame to no transmission). Counted beside the drop
    /// counters rather than inside them because the interface re-hands such a
    /// frame once; only a frame unaccounted for twice is also counted as a
    /// drop. Always 0 on a medium whose driver keeps no airtime ledger.
    pub tx_unaccounted: Counter64,
    /// Packets shed by this interface's open outbound circuit (leviculum#66).
    /// Distinct from `tx_queue_drops`: a shed packet never reached a queue and
    /// never paid for IFAC masking.
    pub shed_packets: Counter64,
    /// Whether that circuit is currently open (shedding). Published by the
    /// event loop so `interface_stats()` can report it without taking the
    /// loop's own state under a lock.
    pub circuit_open: std::sync::atomic::AtomicBool,
    speed: std::sync::Mutex<SpeedState>,
    radio: std::sync::Mutex<Option<RadioStats>>,
    /// The owning task's latest census of its own tables (597), `None` for
    /// an interface that publishes none. See [`census`].
    census: std::sync::Mutex<Option<census::InterfaceCensus>>,
    /// Live carrier state, flipped by the owning interface task at its
    /// connect boundaries (L-0020). Interfaces without a carrier state
    /// machine (UDP, server listeners, local IPC) never touch it and stay
    /// at the construction default `true`, matching Python interfaces that
    /// set `self.online = True` in `__init__`. Reconnect-wrapper interfaces
    /// (TCP client, RNode, serial, I2P client) clear it while their carrier
    /// is down, so `rnstatus` shows `Down` instead of a forever-online
    /// corpse.
    online: AtomicBool,
    /// Whether this interface's TX gate currently holds frames for
    /// regulatory airtime budget (leviculum#493). Flipped by the RNode TX
    /// task at the hold's edges — a qualifying gate closure per
    /// [`leviculum_queue_budget::DutyHolds::holding`] — and by the serial
    /// interface from an LNode's `TYPE_DUTY_HOLD` notice (leviculum#501),
    /// cleared there when the port goes down; mirrored into
    /// the transport by `push_interface_state`, where it closes announce
    /// and path-response relay on the interface until the hold lifts.
    /// Interfaces without a duty gate never touch it and stay at `false`.
    duty_hold: AtomicBool,
    /// Whether the owning interface task honours [`kick_reconnect`]: set by a
    /// reconnecting TCP client when its loop starts (leviculum#84). Every
    /// other interface leaves it `false`, so a kick aimed at one is refused
    /// rather than silently ignored.
    ///
    /// [`kick_reconnect`]: Self::kick_reconnect
    reconnectable: AtomicBool,
    /// The host's "reconnect now" signal (leviculum#84): the network changed,
    /// so drop the socket and dial again at once. A `Notify` keeps one permit
    /// when nobody waits, so a kick that lands mid-connect is honoured right
    /// after that connect, never lost.
    reconnect_kick: Notify,
    /// +ciris: said by the owning task whenever it has taken packets off its
    /// outgoing channel ([`crate::egress::Port::room`]).
    room: Notify,
    /// What the scheduler gave it and it has not taken yet (+ciris).
    pub given: crate::egress::Given,
    /// The address at the other end, where there is one (+ciris, leviculum#79).
    pub remote: remote_addr::RemoteAddr,
    /// Whoever connected to a server of this node, if that is what this is
    /// (+ciris, leviculum#48).
    neighbour: OnceLock<Arc<guard::Neighbour>>,
    /// Whether this interface has an access code: 0 until the event loop knows,
    /// then 1 for no and 2 for yes (+ciris, leviculum#48).
    masked: AtomicU8,
}

/// The process's count of carrier changes, see [`carrier_changes`].
static CARRIER_CHANGES: OnceLock<tokio::sync::watch::Sender<u64>> = OnceLock::new();

fn carrier_sender() -> &'static tokio::sync::watch::Sender<u64> {
    CARRIER_CHANGES.get_or_init(|| tokio::sync::watch::Sender::new(0))
}

/// Said whenever an interface of any node in this process sees its carrier
/// come up or go down (1346): a TCP client that loses its connection marks
/// itself offline and redials on its own, as the reference's does, and
/// tells the core nothing, so no `InterfaceDown` reaches an application.
/// A phone that sleeps between its timers hears the loss here and then
/// looks at its own node's [`interface_stats`](crate::ReticulumNode::interface_stats);
/// a change of another node's interface wakes it for nothing.
pub fn carrier_changes() -> tokio::sync::watch::Receiver<u64> {
    carrier_sender().subscribe()
}

impl InterfaceCounters {
    pub(crate) fn new() -> Self {
        Self {
            rx_bytes: Counter64::new(0),
            tx_bytes: Counter64::new(0),
            test_direct_ingress_drops: Counter64::new(0),
            tx_queue_drops: Counter64::new(0),
            tx_dropped_bytes: Counter64::new(0),
            tx_queue_dedup: Counter64::new(0),
            tx_stale_drops: Counter64::new(0),
            tx_unaccounted: Counter64::new(0),
            shed_packets: Counter64::new(0),
            circuit_open: std::sync::atomic::AtomicBool::new(false),
            speed: std::sync::Mutex::new(SpeedState {
                prev_rx: 0,
                prev_tx: 0,
                prev_time: Instant::now(),
                cached_rxs: 0.0,
                cached_txs: 0.0,
            }),
            radio: std::sync::Mutex::new(None),
            census: std::sync::Mutex::new(None),
            online: AtomicBool::new(true),
            duty_hold: AtomicBool::new(false),
            reconnectable: AtomicBool::new(false),
            reconnect_kick: Notify::new(),
            room: Notify::new(),
            given: Default::default(),
            remote: Default::default(),
            neighbour: OnceLock::new(),
            masked: AtomicU8::new(0),
        }
    }

    /// Whether what comes in here has an access code, if that is known yet.
    pub(crate) fn masked(&self) -> Option<bool> {
        match self.masked.load(Ordering::Relaxed) {
            0 => None,
            known => Some(known == 2),
        }
    }

    pub(crate) fn set_masked(&self, masked: bool) {
        self.masked.store(1 + u8::from(masked), Ordering::Relaxed);
    }

    /// This is a connection that somebody made to a server of this node.
    pub(crate) fn connects_from(&self, neighbour: Arc<guard::Neighbour>) {
        let _ = self.neighbour.set(neighbour);
    }

    pub(crate) fn neighbour(&self) -> Option<&guard::Neighbour> {
        self.neighbour.get().map(Arc::as_ref)
    }

    /// Packets that whoever connected here sent and this node did not take.
    pub(crate) fn refused_packets(&self) -> u64 {
        let refused = |n: &guard::Neighbour| n.counts.refused.load(Ordering::Relaxed);
        self.neighbour().map_or(0, refused)
    }

    /// The owning task has taken `packets` off its outgoing channel. Every
    /// interface says so before it sends them: who found it full waits for that,
    /// and their places on the wire follow from it.
    pub(crate) fn made_room(&self, packets: &[OutgoingPacket]) {
        self.room.notify_waiters();
        self.given.takes(packets);
    }

    /// Resolves at the next [`made_room`](Self::made_room).
    pub(crate) fn room(&self) -> tokio::sync::futures::Notified<'_> {
        self.room.notified()
    }

    /// Declare that the owning task honours [`kick_reconnect`](Self::kick_reconnect).
    /// Called once by a reconnecting TCP client as its loop starts.
    pub(crate) fn enable_reconnect(&self) {
        self.reconnectable.store(true, Ordering::Release);
        self.remote.set_dialled();
    }

    /// Ask the owning task to drop its connection and dial again now,
    /// bypassing any backoff (leviculum#84). Returns `false`, and does
    /// nothing, for an interface whose task does not reconnect.
    pub(crate) fn kick_reconnect(&self) -> bool {
        if !self.reconnectable.load(Ordering::Acquire) {
            return false;
        }
        self.reconnect_kick.notify_one();
        true
    }

    /// Resolves when [`kick_reconnect`](Self::kick_reconnect) is called (or
    /// at once, if a kick is already pending). The owning task's side.
    pub(crate) async fn reconnect_kicked(&self) {
        self.reconnect_kick.notified().await;
    }

    /// Record the carrier coming up or going down. Called by the owning
    /// interface task only; readers use [`is_online`](Self::is_online).
    /// A change is said on [`carrier_changes`].
    pub(crate) fn set_online(&self, online: bool) {
        if self.swap_online(online) {
            carrier_sender().send_modify(|changes| *changes = changes.wrapping_add(1));
        }
    }

    /// Set the carrier, `true` when that changed it.
    fn swap_online(&self, online: bool) -> bool {
        self.online.swap(online, Ordering::AcqRel) != online
    }

    /// Whether the owning interface task currently considers its carrier up.
    pub(crate) fn is_online(&self) -> bool {
        self.online.load(Ordering::Acquire)
    }

    /// Record the duty hold opening or lifting (leviculum#493). Called by
    /// the owning interface task only, on the hold's edges; readers use
    /// [`duty_hold`](Self::duty_hold).
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub(crate) fn set_duty_hold(&self, held: bool) {
        self.duty_hold.store(held, Ordering::Release);
    }

    /// Whether the owning interface task currently reports a duty hold.
    pub(crate) fn duty_hold(&self) -> bool {
        self.duty_hold.load(Ordering::Acquire)
    }

    /// Mark this interface as radio-capable so `interface_stats` always emits
    /// the RNode radio keys (with their `0.0`/`None` defaults) even before the
    /// first `CMD_STAT_*` frame arrives. Called once at RNode spawn.
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub(crate) fn enable_radio_stats(&self) {
        let mut guard = self.radio.lock_recover();
        if guard.is_none() {
            *guard = Some(RadioStats::default());
        }
    }

    /// Apply an update to the stored radio stats, creating the record if the
    /// interface was not pre-marked. Called by the RNode I/O task on each
    /// parsed `CMD_STAT_*` frame.
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub(crate) fn update_radio(&self, f: impl FnOnce(&mut RadioStats)) {
        let mut guard = self.radio.lock_recover();
        f(guard.get_or_insert_with(RadioStats::default));
    }

    /// Snapshot the latest radio stats, or `None` for non-radio interfaces.
    pub(crate) fn radio_stats(&self) -> Option<RadioStats> {
        *self.radio.lock_recover()
    }

    /// Publish the owning task's census of its own tables (597), replacing
    /// the last one; `None` withdraws it (the tables are gone).
    ///
    /// Only the BLE interface publishes one, and it is Linux-only (BlueZ over
    /// D-Bus) and behind the `ble` feature, so off Linux or without it this
    /// has no caller. The census itself, and the
    /// dump that reads it, exist on every target.
    #[cfg_attr(not(all(feature = "ble", target_os = "linux")), allow(dead_code))]
    pub(crate) fn publish_census(&self, census: Option<census::InterfaceCensus>) {
        *self.census.lock_recover() = census;
    }

    /// The latest published census, `None` when the task publishes none.
    pub(crate) fn census(&self) -> Option<census::InterfaceCensus> {
        self.census.lock_recover().clone()
    }

    /// Sample current byte counters and recompute cached speeds.
    ///
    /// Called every second by the traffic counter task. Formula matches
    /// Python's `count_traffic_loop`: `(byte_diff * 8) / time_diff`.
    pub(crate) fn update_speed(&self) {
        let mut state = self.speed.lock_recover();
        let now = Instant::now();
        let elapsed = now.duration_since(state.prev_time).as_secs_f64();
        if elapsed > 0.0 {
            let rx = self.rx_bytes.load(Ordering::Relaxed);
            let tx = self.tx_bytes.load(Ordering::Relaxed);
            state.cached_rxs = (rx.saturating_sub(state.prev_rx) as f64 * 8.0) / elapsed;
            state.cached_txs = (tx.saturating_sub(state.prev_tx) as f64 * 8.0) / elapsed;
            state.prev_rx = rx;
            state.prev_tx = tx;
            state.prev_time = now;
        }
    }

    /// Return the cached rx/tx speeds in bits per second.
    ///
    /// Returns the values last computed by `update_speed()`.
    pub(crate) fn speeds(&self) -> (f64, f64) {
        let state = self.speed.lock_recover();
        (state.cached_rxs, state.cached_txs)
    }
}

/// Spawn a background worker that samples interface byte counters every second
/// and updates cached speeds. Mirrors Python's `Transport.count_traffic_loop()`.
///
/// Runs on a dedicated OS thread rather than a `tokio::spawn`d task: the work
/// is purely synchronous (atomic loads + a `std::sync::Mutex`), and using
/// `std::thread::sleep` instead of `tokio::time::interval` removes any
/// dependency on the host runtime's time driver. That dependency was a bug —
/// an embedder runtime built without `enable_time()` made `interval()` panic
/// on first poll, killing the counter. A library housekeeping task must not
/// assume how the host wired its runtime.
///
/// The thread holds only a `Weak` reference to the stats map, so it
/// self-terminates within ~1 s of the owning node dropping its last strong
/// reference (the driver retains `self.iface_stats_map`) — no leaked thread
/// per node.
pub(crate) fn spawn_traffic_counter(
    iface_stats_map: InterfaceStatsMap,
) -> Option<crate::driver::TrafficCounterHandle> {
    let stats = Arc::downgrade(&iface_stats_map);
    drop(iface_stats_map); // don't keep the map alive ourselves
                           // Ended by the node's stop (leviculum#90) as well as by its drop: one
                           // thread per run, not one per start for the life of the process.
    let stop = Arc::new(AtomicBool::new(false));
    let stopping = Arc::clone(&stop);
    let spawned = std::thread::Builder::new()
        .name("reticulum-traffic-counter".into())
        .spawn(move || loop {
            std::thread::park_timeout(std::time::Duration::from_secs(1));
            if stopping.load(std::sync::atomic::Ordering::Acquire) {
                break;
            }
            let Some(map) = stats.upgrade() else {
                break; // owning node dropped — nothing left to sample
            };
            for counters in map.lock_recover().values() {
                counters.update_speed();
            }
        });
    match spawned {
        Ok(thread) => Some(crate::driver::TrafficCounterHandle::new(stop, thread)),
        Err(e) => {
            // Speed reporting is observability-only; degrade rather than abort.
            tracing::warn!("traffic-counter thread not spawned: {e}");
            None
        }
    }
}

/// Shared map of interface counters, keyed by interface ID index.
///
/// Populated by the event loop when handles are registered.
/// Read by the RPC handler for byte counter reporting.
pub(crate) type InterfaceStatsMap =
    Arc<std::sync::Mutex<std::collections::BTreeMap<usize, Arc<InterfaceCounters>>>>;

/// Per-interface readiness signal.
///
/// Created by each interface spawn function and shared with the
/// driver via the `InterfaceReadyMap`.  Owners of an `Arc<ReadySignal>`
/// can:
///
/// - Call [`signal_ready`](Self::signal_ready) once the interface has
///   reached its readiness condition (TCP client: connect Ok; UDP /
///   server / immediate-ready interfaces: at construction).
/// - Call [`wait`](Self::wait) to await the readiness condition with
///   a timeout.
/// - Call [`is_ready`](Self::is_ready) for a non-blocking check.
///
/// The readiness contract per interface type is documented on
/// [`crate::driver::ReticulumNode::wait_for_interface_ready`].
pub struct ReadySignal {
    flag: AtomicBool,
    notify: Notify,
}

impl ReadySignal {
    /// Create a new `not yet ready` signal.
    pub fn new() -> Arc<Self> {
        Arc::new(Self {
            flag: AtomicBool::new(false),
            notify: Notify::new(),
        })
    }

    /// Create a signal that is already in the ready state.  Used by
    /// interface types whose readiness is established synchronously
    /// at construction (TCP server listener, UDP socket, local IPC
    /// shared-instance client) — the spawn function can return a
    /// pre-signaled handle.
    pub fn ready_immediate() -> Arc<Self> {
        let s = Self {
            flag: AtomicBool::new(true),
            notify: Notify::new(),
        };
        Arc::new(s)
    }

    /// Mark the interface ready and wake all waiters.
    ///
    /// Idempotent — repeat calls are no-ops once the flag is set.
    pub fn signal_ready(&self) {
        if !self.flag.swap(true, Ordering::Release) {
            self.notify.notify_waiters();
        }
    }

    /// Non-blocking readiness check.
    pub fn is_ready(&self) -> bool {
        self.flag.load(Ordering::Acquire)
    }

    /// Wait for the interface to become ready, or return `Err` after
    /// `timeout` elapses.  Returns immediately if already ready.
    pub async fn wait(&self, timeout: Duration) -> Result<(), tokio::time::error::Elapsed> {
        if self.is_ready() {
            return Ok(());
        }
        // Register the waiter BEFORE the second flag check to avoid a
        // race where signal_ready runs between the first check and
        // notified.await — Notify::notified() is permit-aware so a
        // wakeup that arrives between registration and await is still
        // delivered, but the second is_ready re-check covers the
        // permit-already-consumed case for callers waking after the
        // signal has been observable.
        let notified = self.notify.notified();
        if self.is_ready() {
            return Ok(());
        }
        tokio::time::timeout(timeout, notified).await
    }
}

/// Shared map of interface readiness signals, keyed by interface ID
/// index.  Populated by the driver when interfaces are spawned;
/// consumed by [`crate::driver::ReticulumNode::wait_for_interface_ready`]
/// and friends.
pub(crate) type InterfaceReadyMap =
    Arc<std::sync::Mutex<std::collections::BTreeMap<usize, Arc<ReadySignal>>>>;

/// Packet received from an interface, ready for the event loop
pub(crate) struct IncomingPacket {
    pub data: Vec<u8>,
    /// The peer link the packet arrived through, on a multi-peer interface
    /// (Codeberg #573): the identity the interface reports on peer-up, and
    /// the one it maps a delivery hint back to. Every single-peer
    /// interface leaves it `None`.
    pub peer: Option<[u8; leviculum_core::constants::TRUNCATED_HASHBYTES]>,
    /// The radio's readings for this packet, on a medium that has them (an
    /// RNode stamps its last RSSI/SNR report, as Python's
    /// `Transport.inbound` does, `reference/Reticulum/RNS/Transport.py:1458-1479`).
    /// The driver files them under the packet hash for the `packet_rssi`
    /// family of RPC verbs. Every other interface leaves it `None`.
    pub radio: Option<crate::rpc::radio_cache::PacketRadioStats>,
}

/// A peer-link transition on a multi-peer broadcast-domain interface
/// (Codeberg #365), reported by the interface that owns the link — only
/// it knows a single peer inside the domain came or went while the
/// interface itself stayed up. Today only the BLE interface reports;
/// the identity hash is the value the Columba handshake exchanges.
///
/// Both variants travel on ONE ordered channel on purpose: a link flap
/// is a `Lost` followed by an `Up`, and the loop must cull the stale
/// direct path (`Lost`) BEFORE it decides whether to pull a fresh one
/// (`Up`) — on separate channels the `Up` could win the race, see the
/// still-standing direct entry, skip the pull, and then have the `Lost`
/// cull re-arm exactly the trap the pull exists to clear.
///
/// Only the BLE interface constructs the variants, and it is Linux-only
/// (it needs BlueZ over D-Bus) and behind the `ble` feature, so off Linux
/// or without it they have no constructor.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[cfg_attr(not(all(feature = "ble", target_os = "linux")), allow(dead_code))]
pub(crate) enum PeerEvent {
    /// The identity gained its FIRST link on the interface; the loop
    /// counts it into the core's peer mirror and reports the arrival
    /// (`NodeCore::handle_interface_peer_up`; the pull there is opt-in).
    Up([u8; 16]),
    /// The identity's LAST link on the interface died; the loop culls
    /// the paths via that peer (`NodeCore::handle_interface_peer_lost`).
    Lost([u8; 16]),
}

/// TEST-ONLY range emulation for co-located rigs (the 3-node relay
/// scenario): with `test_drop_direct_ingress` on a LoRa-capable interface,
/// every deframed frame whose wire hops byte is 0 is dropped on ingress,
/// before it reaches the transport. The wire format is `flags(1) hops(1)
/// ...`, so the hops byte is `raw[1]` (`Packet::pack`/`unpack`,
/// leviculum-core/src/packet.rs). A frame transmitted by its originator
/// carries wire hops 0; a copy relayed by a transport hop carries >= 1 —
/// a filtered endpoint is deaf to co-located originators but hears every
/// relay, emulating out-of-range placement without attenuators. Frames
/// are dropped locally on RX only; nothing on the air changes, so this is
/// a test-harness affordance, not a wire or semantic deviation
/// (Python-RNS has no such option). Incompatible with IFAC, which
/// prepends material before the flags byte; the interface builder refuses
/// that combination (`driver::interface_build::build_interface`).
///
/// Returns `true` when the frame must be dropped, counting it in
/// `counters.test_direct_ingress_drops` with one debug event per drop.
/// Companion to [`test_drop_direct_ingress_frame`]: one unmistakable line
/// announcing that the TEST-ONLY range-emulation filter is live on this
/// interface. Called from the top of the io task that passes the very same
/// `enabled` flag to the drop filter — so the line's presence proves the
/// production drop path is armed, not merely that a config key parsed
/// (Codeberg #223: an old daemon silently ignoring the knob produced a
/// green run over an open channel). Info level, so it survives log
/// filtering that keeps only the default level: per-drop events are debug
/// volume, this is one line per connection.
#[cfg(feature = "serial")]
pub(crate) fn log_direct_ingress_filter_armed(enabled: bool, name: &str) {
    if enabled {
        tracing::info!("DIRECT_INGRESS_FILTER armed iface={name}");
    }
}

#[cfg(feature = "serial")]
pub(crate) fn test_drop_direct_ingress_frame(
    enabled: bool,
    name: &str,
    data: &[u8],
    counters: &InterfaceCounters,
) -> bool {
    if !enabled {
        return false;
    }
    // A frame too short to carry a hops byte is not dropped here; the
    // transport's own unpack validation rejects it.
    if data.len() < 2 || data[1] != 0 {
        return false;
    }
    let total = counters
        .test_direct_ingress_drops
        .fetch_add(1, Ordering::Relaxed)
        + 1;
    tracing::debug!(
        "DIRECT_INGRESS_DROP iface={name} len={} total={total}",
        data.len()
    );
    true
}

/// Python `optimise_mtu` (Interface.py:198-221), the hardware MTU an
/// autoconfiguring interface reports: derived from the interface bitrate, not
/// from the interface class constant. The class constant is only the value the
/// interface carries until `interface_post_init` (Reticulum.py:879) runs this
/// derivation over it.
///
/// The thresholds are the `>=` form Reticulum uses from 1.5.2 on. Up to and
/// including 1.5.0 they were strictly-greater, which is why the same 10 Mbps
/// TCP bitrate guess lands on 8192 against a 1.3.5 peer and on 16384 against a
/// 1.5.2 one — measured, both values, on the mixed path in Codeberg #355. A peer clamps a larger signalled MTU down to its own on
/// every hop it carries, so signalling the current-release value is what
/// interoperates cleanly in both directions.
///
/// `None` below 62500 bps mirrors Python's `HW_MTU = None`: too slow to carry
/// an upgraded link MTU at all, so links stay at the base protocol MTU.
pub(crate) const fn hw_mtu_for_bitrate(bitrate: i64) -> Option<u32> {
    if bitrate >= 1_000_000_000 {
        Some(524_288)
    } else if bitrate >= 750_000_000 {
        Some(262_144)
    } else if bitrate >= 400_000_000 {
        Some(131_072)
    } else if bitrate >= 200_000_000 {
        Some(65_536)
    } else if bitrate >= 100_000_000 {
        Some(32_768)
    } else if bitrate >= 10_000_000 {
        Some(16_384)
    } else if bitrate >= 5_000_000 {
        Some(8_192)
    } else if bitrate >= 2_000_000 {
        Some(4_096)
    } else if bitrate >= 1_000_000 {
        Some(2_048)
    } else if bitrate >= 62_500 {
        Some(1_024)
    } else {
        None
    }
}

/// Packet to send out through an interface
#[derive(Default, Clone)]
pub(crate) struct OutgoingPacket {
    /// The frame. Shared, not owned: a broadcast hands every interface the
    /// same allocation (`SharedFrame::share`, 513); a task that needs to
    /// change the bytes copies them itself.
    pub data: Arc<[u8]>,
    /// High-priority packets (link requests, proofs, channel data) are sent
    /// before normal-priority packets (announce rebroadcasts) on constrained
    /// interfaces like LoRa. Read by RNode send queue (behind `serial` feature).
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub high_priority: bool,
    /// The peer behind this interface the core addressed these bytes to
    /// (Codeberg #376), or `None` for a broadcast and for every interface
    /// that carries exactly one peer. Only the BLE interface reads it: it
    /// holds several point-to-point links at once, and delivering a routed
    /// packet on all of them costs airtime on links the packet was never
    /// meant for — and, in the field, a second copy relayed back to the
    /// addressee by the neighbour that received the stray one. Off Linux, or
    /// without the `ble` feature, there is no BLE interface, so nothing reads
    /// it there.
    #[cfg_attr(not(all(feature = "ble", target_os = "linux")), allow(dead_code))]
    pub peer: Option<[u8; leviculum_core::constants::TRUNCATED_HASHBYTES]>,
    /// The packet's journey correlator, the `ph` the core's `PKT_TX` named
    /// for these bytes, or `None` when the core computed none (T-0013).
    /// Opaque to every interface: the RNode interface prints it on its
    /// transmit and drop lines so a tool can say WHICH packet went out or
    /// died, and nothing may branch on it. Without the `serial` feature
    /// there is no RNode interface to print it.
    #[cfg_attr(not(feature = "serial"), allow(dead_code))]
    pub ph: Option<leviculum_core::traits::FrameTag>,
}

impl AsRef<[u8]> for OutgoingPacket {
    fn as_ref(&self) -> &[u8] {
        &self.data
    }
}

/// Metadata describing a registered interface
pub(crate) struct InterfaceInfo {
    pub id: InterfaceId,
    pub name: String,
    /// The hardware MTU this interface SIGNALS into link MTU negotiation
    /// (e.g. TCP=16384, derived by [`hw_mtu_for_bitrate`]).
    ///
    /// `None` means the interface signals nothing, so links crossing it stay
    /// at the base protocol MTU (500): a relay strips the signalling bytes
    /// onto such a next hop and a responder reached over one negotiates the
    /// base MTU. That is the reference's answer for every interface that
    /// leaves `AUTOCONFIGURE_MTU` and `FIXED_MTU` at the base class's `False`
    /// (Interface.py:93-94), whatever `self.HW_MTU` it carries for its own
    /// read path — UDP, at 1064, is that case (Codeberg #357).
    ///
    /// This is also the value the `mtu` stats key reports, so an interface
    /// that signals nothing reports nothing there.
    pub hw_mtu: Option<u32>,
    /// Whether this interface is a local IPC client (shared instance).
    /// Local clients receive announce forwarding and path request routing.
    pub is_local_client: bool,
    /// On-air bitrate in bits/sec (e.g., LoRa ~5468 bps for SF7/CR5/BW125kHz).
    /// `None` for interfaces without a fixed bitrate (TCP, UDP).
    pub bitrate: Option<u32>,
    /// Bits per second to register for announce bandwidth capping
    /// (`Transport::register_interface_bitrate`), or `None` for a medium on
    /// which an announce is cheap enough to need no cap (TCP, UDP, I2P,
    /// Local, BLE).
    ///
    /// Not [`Self::bitrate`], and deliberately a second number: `bitrate` is
    /// the nominal symbol rate, reported and never scheduled on, while the
    /// cap's holdoff (`len * 8 * 1000 / (bitrate * cap% / 100)`) needs the
    /// EFFECTIVE rate — the reference announce divided by the airtime it
    /// actually costs (`leviculum_core::rnode::announce_cap_bitrate_bps`).
    /// At SF10/BW125/CR4:5 the two differ by a third, and a cap built on the
    /// nominal rate buys that much less silence than it believes.
    ///
    /// Filled from the live radio settings by the interface that programmed
    /// them, because only the interface knows what a frame costs on its
    /// carrier; the driver routes the number to transport and decides
    /// nothing. An explicit `bitrate` key in the config still overrides it
    /// (Codeberg #404).
    pub announce_cap_bitrate: Option<u32>,
    /// Ceiling, in milliseconds, of everything one frame of a burst costs the
    /// frame behind it apart from that frame's own airtime: on a LoRa carrier
    /// the DIFS, the widest contention window, and the widest of the fresh
    /// per-frame spread the interface draws on top (`rnode::tx_hold`). `None`
    /// for interfaces that transmit as soon as they are asked (TCP, UDP,
    /// Local, Serial).
    ///
    /// Reported so a caller can size a delivery window from the interface's
    /// own contention bound; nothing schedules on it. Travels to transport as
    /// part of [`leviculum_core::transport::LinkProfile`].
    pub tx_jitter_max_ms: Option<u64>,
    /// How much of [`Self::tx_jitter_max_ms`] is the fresh per-frame spread
    /// (`rnode::tx_hold_spread_max_ms`), or `None` for an interface that
    /// draws none.
    ///
    /// Reported beside the ceiling rather than folded into it because the two
    /// terms are paid on different schedules: the contention part is drawn
    /// once per contest and grows with the CSMA band a burst climbs into,
    /// while the spread is drawn afresh for every frame and is therefore paid
    /// exactly once per frame. A caller pricing a burst that spans bands has
    /// to be able to split them (see
    /// [`leviculum_core::transport::LinkProfile::tx_hold_spread_max_ms`]).
    pub tx_hold_spread_max_ms: Option<u64>,
    /// What taking this carrier costs the frame that takes it, worst case,
    /// or `None` for every medium that transmits as soon as it is asked.
    ///
    /// Not [`Self::tx_jitter_max_ms`], and deliberately a second number:
    /// that one is the per-frame term a burst pays for each frame behind the
    /// first, this one is what the first frame pays once to take the channel.
    /// On an interface whose contention slots are floored at the airtime of
    /// the frame about to go out (#347 arm 3) the two differ by that airtime
    /// over a slot — trace 223 measured 5.03 s of acquisition where the
    /// per-frame ceiling was 360 ms.
    ///
    /// Filled by the interface that programmed the PHY and runs the policy;
    /// travels to transport as part of
    /// [`leviculum_core::transport::LinkProfile`] and as the
    /// `Interface::acquisition_max_ms` the resource timeout floors on.
    pub acquisition: Option<leviculum_core::transport::AcquisitionCeiling>,
    /// What one frame on this carrier costs the frame behind it, in
    /// milliseconds: the wait between handing the medium one frame and the
    /// next one being able to reach the air. `None` for every medium with no
    /// such wait (TCP, UDP, I2P, local, serial, BLE), which is the same as
    /// the `Interface::frame_turnaround_ms` trait default of zero.
    ///
    /// A LoRa interface fills it from its own `tx_hold` at the PHY it
    /// programmed, MTU-sized, because only the interface knows what a frame
    /// costs on its carrier. The driver mirrors it into transport and decides
    /// nothing; the receiver-side resource timeout reads it there so it never
    /// expects a requested window sooner than the sender can send it
    /// (Codeberg #36/#374).
    pub frame_turnaround_ms: Option<u64>,
    /// IFAC config inherited from the parent interface (e.g., TCP server listener).
    /// When a TCP server accepts a connection, the child interface inherits the
    /// parent's IFAC config so that IFAC verification/application works on the
    /// dynamically-created interface.
    pub ifac: Option<leviculum_core::ifac::IfacConfig>,
    /// Reticulum propagation mode for this interface (Codeberg #91/#104).
    /// Almost always `Full`; a TCP server listener passes its configured mode
    /// down to each accepted (spawned) child so the inbound-side mode rules
    /// apply to peers connecting to an AP/roaming/etc. server, mirroring Python
    /// `spawned_interface.mode = self.mode` (TCPInterface.py:625). The driver
    /// hands this value to `Transport::set_interface_mode` when the interface is
    /// registered.
    pub mode: InterfaceMode,
    /// Transport medium this interface runs over (TCP, UDP, I2P, LoRa, …). Set by
    /// the builder from the interface it constructs; the driver hands it to
    /// `Transport::set_interface_kind` at registration so status can group by
    /// transport rather than by the peer-label name.
    pub kind: InterfaceKind,
    /// Ingress-control flag this interface must be registered with, inherited
    /// from the listener that spawned it (Codeberg #189, Python
    /// `spawned_interface.ingress_control = self.ingress_control`,
    /// TCPInterface.py:582 / I2PInterface.py:951 / BackboneInterface.py:409).
    ///
    /// `None` means no listener declared one: statically registered interfaces
    /// carry `None` because the driver resolves their flag from the config by
    /// index at startup, and a local IPC client carries `Some(false)` because
    /// the reference never ingress-limits one
    /// (`LocalClientInterface.should_ingress_limit() -> False`,
    /// LocalInterface.py:137-138).
    pub ingress_control: Option<bool>,
    /// The route rule this interface's medium declares for competing copies
    /// of one announce emission (Codeberg #230, order 1380): `HopsAndLoss`
    /// on the radio interfaces (RNode, RNode multi vports, BLE), where a
    /// direct link can be marginal and its announce re-hear ratio says so,
    /// `Hops` on every other. The driver hands it to
    /// `Transport::set_interface_path_choice` at registration, a spawned
    /// interface's included; the `[reticulum] path_choice` key, when set,
    /// overrides it in the core (`TransportConfig::path_choice`).
    pub path_choice: leviculum_core::transport::PathChoice,
    /// Declared transit policy (leviculum#51), inherited by spawned children
    /// the same way `mode` is: a `transit: false` listener's accepted
    /// connections are leaf-only — the node never forwards through them and
    /// never rebroadcasts announces across them. `true` for every interface
    /// that doesn't declare otherwise (relay-by-default, leviculum#48).
    pub transit: bool,
}

impl InterfaceInfo {
    /// +ciris (leviculum#48): whether this is one connection to one peer, which
    /// can come back as another interface. Only that can carry a tunnel (the
    /// reference's `tunnels_allowed`, RNS 1.6.1, and our WebSocket). The driver
    /// hands it to `Transport::set_interface_carries_tunnel` at registration.
    pub(crate) fn carries_tunnel(&self) -> bool {
        use InterfaceKind::{I2p, Tcp, WebSocket};
        matches!(self.kind, Tcp | WebSocket | I2p)
    }
}

/// +ciris (leviculum#81): the longest frame taken from the peer of an interface
/// with this MTU. An access code (IFAC, a whole signature at the most) comes on
/// top of the packet the MTU counts. The reference allows for it too
/// (`HW_MTU + ifac_size`, `check_frame_len` of 1.5.2). Without that room every
/// full packet is lost where there is one.
pub(crate) const fn max_frame(hw_mtu: u32) -> usize {
    hw_mtu as usize + leviculum_core::constants::ED25519_SIGNATURE_SIZE
}

/// +ciris: what cuts a peer's byte stream into packets. A frame too short for
/// one is left out, as in the reference (`TCPInterface.read_loop`): a full read
/// of the shortest frames is twenty thousand packets that say nothing, and
/// takes twenty times its size.
pub(crate) fn deframer(hw_mtu: u32) -> Deframer {
    Deframer::with_max_frame(max_frame(hw_mtu)).with_min_frame(HEADER_MINSIZE)
}

/// Event loop's handle to a spawned interface task
pub(crate) struct InterfaceHandle {
    pub info: InterfaceInfo,
    pub incoming: mpsc::Receiver<IncomingPacket>,
    pub outgoing: mpsc::Sender<OutgoingPacket>,
    pub counters: Arc<InterfaceCounters>,
    /// Airtime budget for interfaces whose capacity is constrained by the
    /// radio physics (currently only LoRa-Serial). `None` for TCP, UDP,
    /// Local, RNode, AutoInterface, those are "always ready" from the
    /// backpressure-layer's perspective. Consumed by
    /// `try_send_prioritized` (credit-charge) and by Phase B4's
    /// `next_slot_ms` override. See `airtime.rs` for the bucket model.
    pub credit: Option<Arc<Mutex<AirtimeCredit>>>,
    /// Readiness signal — fires when the interface has completed any
    /// connection / bind / handshake step it needs before it can route
    /// packets.  TCP-client interfaces fire on connect Ok; immediate-
    /// ready interfaces (UDP, server listeners, local IPC) ship as
    /// pre-signaled.  Read by `ReticulumNode::wait_for_interface_ready`.
    pub ready: Arc<ReadySignal>,
    /// Carrier-teardown hook (#443 follow-on): the shutdown drain
    /// (`run_event_loop` Branch 4) fires it after the outgoing flush and
    /// waits — bounded — for the ack, so an interface whose CARRIER
    /// holds peer-visible connection state can close it while the
    /// runtime still polls its task. A BLE link a dying daemon leaves
    /// open costs every peer BlueZ's deferred-disconnect delay
    /// (measured 2.3-2.5 s on btvirt) before they learn of the
    /// departure; a socket dies with the process, so every socket-backed
    /// interface ships `None`.
    pub teardown: Option<CarrierTeardown>,
    /// The tag `dispatch_actions` handed for the frame it is about to send
    /// ([`leviculum_core::traits::Interface::tag_next_frame`]), taken by
    /// the next enqueue whatever its outcome, so it never outlives the one
    /// frame it names.
    pub next_tag: Option<leviculum_core::traits::FrameTag>,
    /// The node's egress scheduler and the hint for the next frame (+ciris,
    /// `crate::egress`). Default (no scheduler) until the registry adopts
    /// the handle, so a handle built outside a node sends as before.
    pub egress: EgressPort,
}

/// An interface handle's way into the node's egress scheduler (+ciris).
#[derive(Default)]
pub(crate) struct EgressPort {
    /// Set by [`InterfaceRegistry::register`], as is what it calls this interface.
    pub scheduler: Option<Arc<crate::egress::EgressScheduler>>,
    pub port: Option<crate::egress::Port>,
    /// The class `dispatch_actions` read for the frame it is about to send
    /// ([`leviculum_core::traits::Interface::hint_next_frame`]), taken by
    /// the next enqueue like [`InterfaceHandle::next_tag`].
    pub next_hint: Option<leviculum_core::egress::FrameHint>,
    /// The interface has an access code ([`InterfaceRegistry::mark_masked`]).
    pub masked: bool,
}

impl Drop for InterfaceHandle {
    fn drop(&mut self) {
        // Its queued frames, and the sender clone that keeps its channel
        // (and so its task) alive, go with it.
        if let Some(s) = &self.egress.scheduler {
            s.forget(self.info.id);
        }
    }
}

/// One interface's carrier-teardown hook: the driver sends the ack
/// channel, the interface task closes its carrier state and acks. See
/// [`InterfaceHandle::teardown`].
pub(crate) type CarrierTeardown = oneshot::Sender<oneshot::Sender<()>>;

impl leviculum_core::traits::Interface for InterfaceHandle {
    fn id(&self) -> InterfaceId {
        self.info.id
    }
    fn name(&self) -> &str {
        &self.info.name
    }
    fn mtu(&self) -> usize {
        leviculum_core::constants::MTU
    }
    fn mode(&self) -> InterfaceMode {
        self.info.mode
    }
    fn kind(&self) -> InterfaceKind {
        self.info.kind
    }
    fn is_online(&self) -> bool {
        !self.outgoing.is_closed()
    }
    fn try_send(&mut self, data: &[u8]) -> Result<(), InterfaceError> {
        self.try_send_prioritized(data, false)
    }
    fn try_send_prioritized(
        &mut self,
        data: &[u8],
        high_priority: bool,
    ) -> Result<(), InterfaceError> {
        self.try_send_to_peer(data, None, high_priority)
    }
    fn try_send_to_peer(
        &mut self,
        data: &[u8],
        peer: Option<&[u8; leviculum_core::constants::TRUNCATED_HASHBYTES]>,
        high_priority: bool,
    ) -> Result<(), InterfaceError> {
        // The task outlives this call, so a borrowed frame is copied here,
        // once, at the boundary.
        self.enqueue(data.len(), || Arc::from(data), peer, high_priority)
    }
    fn try_send_shared(
        &mut self,
        frame: &mut leviculum_core::traits::SharedFrame,
        high_priority: bool,
    ) -> Result<(), InterfaceError> {
        // A broadcast: every interface handle takes the one shared frame
        // instead of a copy each (513).
        let len = frame.as_bytes().len();
        self.enqueue(len, || frame.share(), None, high_priority)
    }

    fn tag_next_frame(&mut self, ph: Option<leviculum_core::traits::FrameTag>) {
        self.next_tag = ph;
    }

    fn hint_next_frame(&mut self, hint: leviculum_core::egress::FrameHint) {
        self.egress.next_hint = Some(hint);
    }

    fn frame_turnaround_ms(&self) -> u64 {
        // The interface stated it at spawn from the PHY it programmed;
        // absent means a medium with no post-TX wait.
        self.info.frame_turnaround_ms.unwrap_or(0)
    }

    fn acquisition_max_ms(&self) -> u64 {
        // Full-size, for the same reason the turnaround above is: a timeout
        // floored on it has to bound every frame the interface may be handed,
        // not the one it happens to hold.
        self.info.acquisition.map(|a| a.full_frame_ms).unwrap_or(0)
    }

    fn next_slot_ms(&self, size: usize, now_ms: u64) -> u64 {
        // LoRa-Serial: ask the credit bucket when it will next fit a
        // packet of this size. TCP/UDP/Local have credit == None and
        // fall through to the trait default's always-ready semantics.
        match &self.credit {
            Some(credit) => credit.lock_recover().earliest_fit_time(size as u32, now_ms),
            None => now_ms,
        }
    }
}

impl leviculum_core::traits::AsInterface for InterfaceHandle {
    fn as_interface(&mut self) -> &mut dyn leviculum_core::traits::Interface {
        self
    }
}

impl InterfaceHandle {
    /// Charge the airtime credit for `len` bytes and hand the frame `data`
    /// yields to the interface task. `data` is only called once the credit
    /// admits the frame, so a refused frame costs no allocation.
    fn enqueue(
        &mut self,
        len: usize,
        data: impl FnOnce() -> Arc<[u8]>,
        peer: Option<&[u8; leviculum_core::constants::TRUNCATED_HASHBYTES]>,
        high_priority: bool,
    ) -> Result<(), InterfaceError> {
        let ph = self.next_tag.take();
        let hint = self.egress.next_hint.take();
        // Airtime-credit check for constrained interfaces. LoRa-Serial
        // populates `credit`; TCP/UDP/Local leave it `None` and skip the
        // charge entirely. See `airtime.rs` for the bucket semantics.
        if let Some(credit) = &self.credit {
            let mut c = credit.lock_recover();
            if c.try_charge(len as u32, now_ms()).is_err() {
                return Err(InterfaceError::BufferFull);
            }
        }
        let packet = OutgoingPacket {
            data: data(),
            high_priority,
            peer: peer.copied(),
            ph,
        };
        // +ciris: a network interface's frame goes through the node's egress
        // scheduler, which hands it straight on when nothing is queued.
        if let (Some(scheduler), Some(port)) = (&self.egress.scheduler, &self.egress.port) {
            if !crate::egress::exempt(self.info.kind) {
                return scheduler.submit(port, hint, packet);
            }
        }
        match self.outgoing.try_send(packet) {
            Ok(()) => Ok(()),
            Err(tokio::sync::mpsc::error::TrySendError::Full(_)) => Err(InterfaceError::BufferFull),
            Err(tokio::sync::mpsc::error::TrySendError::Closed(_)) => {
                Err(InterfaceError::Disconnected)
            }
        }
    }
}

/// Registry of active interface handles with round-robin polling
pub(crate) struct InterfaceRegistry {
    handles: Vec<InterfaceHandle>,
    /// Round-robin start index to prevent busy interfaces from starving others
    poll_start: usize,
    /// The node's egress scheduler, handed to every handle registered
    /// (+ciris). `None` for a registry built outside a node (tests).
    egress: Option<Arc<crate::egress::EgressScheduler>>,
    /// The node's bulk sessions (+ciris).
    bulk: Option<Arc<crate::bulk::Hub>>,
    /// What came in and waits behind the rest (+ciris).
    key_work: key_work::KeyWork,
}

impl InterfaceRegistry {
    /// Create an empty registry
    pub(crate) fn new() -> Self {
        Self {
            handles: Vec::new(),
            poll_start: 0,
            egress: None,
            bulk: None,
            key_work: Default::default(),
        }
    }

    /// A registry whose handles share `egress` (+ciris).
    pub(crate) fn with_egress(egress: Arc<crate::egress::EgressScheduler>) -> Self {
        Self {
            egress: Some(egress),
            ..Self::new()
        }
    }

    /// Hand bulk packets to `bulk` rather than to the node (+ciris).
    pub(crate) fn with_bulk(self, bulk: Arc<crate::bulk::Hub>) -> Self {
        Self {
            bulk: Some(bulk),
            ..self
        }
    }

    /// The node's bulk sessions, when this registry has them (+ciris).
    pub(crate) fn bulk(&self) -> Option<&Arc<crate::bulk::Hub>> {
        self.bulk.as_ref()
    }

    /// Note which interfaces have an access code: only the node can tell
    /// whether what they bring has it (+ciris).
    pub(crate) fn mark_masked<T>(&mut self, codes: &std::collections::BTreeMap<usize, T>) {
        for handle in &mut self.handles {
            let masked = codes.contains_key(&handle.info.id.0);
            handle.egress.masked = masked;
            handle.counters.set_masked(masked);
        }
    }

    /// The node's egress scheduler, when this registry has one.
    pub(crate) fn egress(&self) -> Option<&Arc<crate::egress::EgressScheduler>> {
        self.egress.as_ref()
    }

    /// Register a new interface handle
    pub(crate) fn register(&mut self, mut handle: InterfaceHandle) {
        if handle.egress.scheduler.is_none() {
            handle.egress.scheduler = self.egress.clone();
        }
        if let Some(scheduler) = &handle.egress.scheduler {
            let port = scheduler.adopt(&handle);
            handle.egress.port = Some(port);
        }
        self.handles.push(handle);
    }

    /// Remove an interface by ID, returns true if found
    pub(crate) fn remove(&mut self, id: InterfaceId) -> bool {
        self.key_work.forget(id); // +ciris
        let before = self.handles.len();
        self.handles.retain(|h| h.info.id != id);
        let removed = self.handles.len() < before;
        if removed && !self.handles.is_empty() {
            self.poll_start %= self.handles.len();
        } else if self.handles.is_empty() {
            self.poll_start = 0;
        }
        removed
    }

    /// How many interfaces are registered (+ciris).
    pub(crate) fn count(&self) -> usize {
        self.handles.len()
    }

    /// Whether the registry has no interfaces
    pub(crate) fn is_empty(&self) -> bool {
        self.handles.is_empty()
    }

    /// Get the name of an interface by ID
    pub(crate) fn name_of(&self, id: InterfaceId) -> &str {
        self.handles
            .iter()
            .find(|h| h.info.id == id)
            .map(|h| h.info.name.as_str())
            .unwrap_or("unknown")
    }

    /// Immutable slice of all handles
    pub(crate) fn handles(&self) -> &[InterfaceHandle] {
        &self.handles
    }

    /// Mutable access to handles and poll_start for recv_any, and to what it
    /// has put aside
    pub(crate) fn handles_mut(
        &mut self,
    ) -> (
        &mut Vec<InterfaceHandle>,
        &mut usize,
        &mut key_work::KeyWork,
    ) {
        (&mut self.handles, &mut self.poll_start, &mut self.key_work)
    }

    /// Mutable slice of all handles for dispatch_actions()
    pub(crate) fn handles_mut_slice(&mut self) -> &mut [InterfaceHandle] {
        &mut self.handles
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Every rung of the reference's MTU ladder, and the boundary values that
    /// distinguish its `>=` form from the `>` form of Reticulum <= 1.5.0:
    /// the 10 Mbps TCP bitrate guess sits exactly on a threshold, which is the
    /// whole difference between 16384 and 8192 (Codeberg #355).
    #[test]
    fn hw_mtu_follows_the_reference_bitrate_ladder() {
        assert_eq!(hw_mtu_for_bitrate(10_000_000_000), Some(524_288));
        assert_eq!(hw_mtu_for_bitrate(1_000_000_000), Some(524_288));
        assert_eq!(hw_mtu_for_bitrate(999_999_999), Some(262_144));
        assert_eq!(hw_mtu_for_bitrate(750_000_000), Some(262_144));
        assert_eq!(hw_mtu_for_bitrate(400_000_000), Some(131_072));
        assert_eq!(hw_mtu_for_bitrate(200_000_000), Some(65_536));
        assert_eq!(hw_mtu_for_bitrate(100_000_000), Some(32_768));
        assert_eq!(hw_mtu_for_bitrate(10_000_000), Some(16_384));
        assert_eq!(hw_mtu_for_bitrate(9_999_999), Some(8_192));
        assert_eq!(hw_mtu_for_bitrate(5_000_000), Some(8_192));
        assert_eq!(hw_mtu_for_bitrate(2_000_000), Some(4_096));
        assert_eq!(hw_mtu_for_bitrate(1_000_000), Some(2_048));
        assert_eq!(hw_mtu_for_bitrate(62_500), Some(1_024));
        // Below the floor Python sets HW_MTU = None: no link MTU upgrade.
        assert_eq!(hw_mtu_for_bitrate(62_499), None);
        assert_eq!(hw_mtu_for_bitrate(0), None);
    }

    /// The TCP interface signals what `rnsd` 1.5.2 signals for the same
    /// bitrate guess, not `TCPInterface.HW_MTU`. Measured on the mixed path
    /// in Codeberg #355: the class value put 262144-byte frames on a hop
    /// where an all-Python mesh puts 16384-byte ones.
    #[test]
    fn tcp_hw_mtu_is_the_derived_value_not_the_class_constant() {
        assert_eq!(crate::interfaces::tcp::TCP_HW_MTU, 16_384);
        assert_eq!(
            hw_mtu_for_bitrate(crate::interfaces::tcp::TCP_BITRATE_GUESS),
            Some(crate::interfaces::tcp::TCP_HW_MTU)
        );
    }

    /// Build a bare-bones InterfaceHandle plus the kept-alive receiver
    /// for the outgoing channel. The receiver must stay in scope for
    /// the duration of any `try_send_prioritized` test, otherwise the
    /// channel closes and `try_send` returns `Disconnected`.
    ///
    /// Invariant: `credit` defaults to `None`; non-LoRa interfaces leave
    /// the bucket empty, which makes the `next_slot_ms` override return
    /// `now_ms` (always ready) for them.
    fn make_handle(id: usize) -> (InterfaceHandle, mpsc::Receiver<OutgoingPacket>) {
        let (_inc_tx, inc_rx) = mpsc::channel(4);
        let (out_tx, out_rx) = mpsc::channel(4);
        let handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(id),
                name: format!("test-{id}"),
                hw_mtu: None,
                is_local_client: false,
                bitrate: None,
                announce_cap_bitrate: None,
                tx_jitter_max_ms: None,
                tx_hold_spread_max_ms: None,
                acquisition: None,
                frame_turnaround_ms: None,
                ifac: None,
                mode: leviculum_core::traits::InterfaceMode::default(),
                kind: leviculum_core::traits::InterfaceKind::Unknown,
                ingress_control: None,
                path_choice: leviculum_core::transport::PathChoice::Hops,
            },
            incoming: inc_rx,
            outgoing: out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: ReadySignal::ready_immediate(),
            teardown: None,
        };
        (handle, out_rx)
    }

    /// A handle reports what its interface said: nothing, for every medium
    /// with no post-TX wait (TCP, UDP, I2P, local, serial, pipe, KISS, BLE,
    /// the auto interface), and the stated hold for the one that has one.
    ///
    /// Zero is not a placeholder here, it is the answer: on those carriers a
    /// frame does not hold the next frame back at all, so the receiver-side
    /// resource timeout that reads this figure keeps exactly the RTT-derived
    /// term it had before Codeberg #36/#374.
    #[test]
    fn frame_turnaround_is_zero_unless_the_interface_states_one() {
        use leviculum_core::traits::Interface;
        let (h, _rx) = make_handle(30);
        assert_eq!(h.info.frame_turnaround_ms, None);
        assert_eq!(h.frame_turnaround_ms(), 0);

        // The RNode interface's own figure at the SF7/BW62.5 carrier the
        // rotation cell runs on: `max_tx_hold(62_500, 7, 5).held_ms`, the owed
        // hold plus the whole spread. 1917 until #430, which is the same
        // number with the modem's split packets left unpriced.
        let (mut h, _rx) = make_handle(31);
        h.info.frame_turnaround_ms = Some(2_169);
        assert_eq!(h.frame_turnaround_ms(), 2_169);
    }

    /// The same, for what the frame that TAKES the carrier pays: absent
    /// unless the interface states it, and reported at the full-size figure
    /// the resource timeout has to bound every frame with.
    #[test]
    fn acquisition_is_zero_unless_the_interface_states_one() {
        use leviculum_core::traits::Interface;
        let (h, _rx) = make_handle(32);
        assert_eq!(h.info.acquisition, None);
        assert_eq!(h.acquisition_max_ms(), 0);

        let (mut h, _rx) = make_handle(33);
        h.info.acquisition = Some(leviculum_core::transport::AcquisitionCeiling {
            max_ms: 360,
            frame_slots: Some(15),
            full_frame_ms: 23_400,
        });
        assert_eq!(h.acquisition_max_ms(), 23_400);
    }

    #[test]
    fn interface_handle_defaults_to_no_credit() {
        let (h, _rx) = make_handle(7);
        assert!(h.credit.is_none());
    }

    /// Who found an interface full sleeps until that says that it has taken
    /// something ([`InterfaceCounters::made_room`]). One that never does makes
    /// them wait far longer than it has to.
    #[test]
    fn every_interface_says_when_it_has_room() {
        let sources = std::path::Path::new(env!("CARGO_MANIFEST_DIR")).join("src/interfaces");
        let (mut open, mut interfaces) = (vec![sources], 0);
        while let Some(path) = open.pop() {
            if path.is_dir() {
                let entries = std::fs::read_dir(&path).unwrap();
                open.extend(entries.map(|entry| entry.unwrap().path()));
                continue;
            }
            let source = std::fs::read_to_string(&path).unwrap();
            let code = source.split("\nmod tests {").next().unwrap();
            let mut lines = code.lines().map(str::trim).peekable();
            while let Some(line) = lines.next() {
                let takes = line.contains("outgoing_rx.recv") || line.contains("queued.recv_many");
                if !takes || line.starts_with("//") {
                    continue;
                }
                interfaces += 1;
                let mut next = std::iter::from_fn(|| lines.next()).take(8);
                assert!(
                    next.any(|line| line.contains(".made_room(")),
                    "{} takes a packet and does not say so: {line}",
                    path.display()
                );
            }
        }
        assert!(interfaces >= 12, "found {interfaces}");
    }

    /// Minimal reproduction of Codeberg #195: a reported speed of exactly 0 is
    /// NOT evidence that an interface has settled.
    ///
    /// `speeds()` returns whatever `update_speed()` last cached, and the
    /// sampler runs at 1 Hz (`spawn_traffic_counter`). So bytes that have
    /// already been received but not yet sampled read 0 — the same value the
    /// interface reads once it really has gone idle. Two sequential reads of a
    /// daemon in that pre-sample state can therefore straddle the one sampling
    /// tick that turns the number positive and disagree, which is exactly how
    /// the status_parity render comparison went red on one run in five.
    ///
    /// Nothing here is a product defect: Python's `count_traffic_loop` samples
    /// the same way, so a reader that treats `rxs == 0` as "frozen" is wrong
    /// against either stack. It is the freeze predicate that has to know the
    /// difference, and it can only get it by watching the value across at
    /// least one full sampling period.
    /// 1346: a carrier that changes is said; setting the state it already
    /// has is no change. The signal is the process's, so other tests'
    /// interfaces may say changes too: only the positive side is asserted
    /// on it, the repeat on the swap that decides.
    #[test]
    fn a_carrier_change_is_said_and_a_repeat_is_not() {
        let mut changes = carrier_changes();
        let counters = InterfaceCounters::new();
        assert!(!counters.swap_online(true), "online already");
        changes.mark_unchanged();
        counters.set_online(false);
        assert!(
            changes.has_changed().expect("the sender lives"),
            "down is said"
        );
        assert!(!counters.swap_online(false), "down again is no change");
        changes.mark_unchanged();
        counters.set_online(true);
        assert!(
            changes.has_changed().expect("the sender lives"),
            "up is said"
        );
    }

    #[test]
    fn a_zero_speed_reading_does_not_mean_the_bytes_have_been_accounted() {
        let counters = InterfaceCounters::new();
        counters.rx_bytes.store(6, Ordering::Relaxed);

        // State A: bytes are in, the sampler has not run yet.
        let (pre_sample, _) = counters.speeds();
        assert_eq!(pre_sample, 0.0, "an unsampled interface reads 0 bps");

        // The next tick turns the very same byte count into a positive rate.
        counters.update_speed();
        let (sampled, _) = counters.speeds();
        assert!(
            sampled > 0.0,
            "the first tick after the bytes arrived must report them, got {sampled}"
        );

        // State B: a further tick with no new bytes returns it to 0 — and this
        // zero, unlike the first one, is permanent.
        counters.update_speed();
        let (settled, _) = counters.speeds();
        assert_eq!(settled, 0.0, "an idle interface reads 0 bps");

        // The two zeros are indistinguishable to any reader of `rxs` alone;
        // only the positive reading between them separates them.
        assert_eq!(pre_sample, settled);
    }

    /// Regression: `spawn_traffic_counter` must not panic when the host
    /// runtime lacks a time driver.
    ///
    /// The old implementation built `tokio::time::interval` inside a
    /// `tokio::spawn`; under an embedder runtime built without
    /// `enable_time()` (e.g. a `new_current_thread().build()` with no time
    /// feature), the first poll panicked with "timers are disabled". The
    /// panic fired the embedder's panic hook and killed the counter task.
    /// A library housekeeping task must tolerate any host runtime, so this
    /// builds exactly that runtime and asserts zero panics escape.
    #[test]
    fn spawn_traffic_counter_survives_runtime_without_time_driver() {
        use std::collections::BTreeMap;
        use std::sync::atomic::AtomicUsize;

        // The panic hook is process-global and the std lib suite runs
        // multi-threaded, so the swapped hook must neither count an
        // UNRELATED test's panic (false RED here) nor swallow its
        // report. Both panic sources this regression guards run on
        // known-named threads — the pre-fix interval panic fires on
        // THIS test's thread (current-thread runtime inside block_on;
        // libtest names it after the test), the post-fix counter thread
        // is named "reticulum-traffic-counter" — so count only those
        // and delegate everything else to the previous hook. The
        // previous hook is restored exactly afterwards (Arc round-trip:
        // our installed closure holds the only other clone). No other
        // test in this workspace swaps the hook.
        let panics = Arc::new(AtomicUsize::new(0));
        let counter = Arc::clone(&panics);
        type PrevHook = Box<dyn Fn(&std::panic::PanicHookInfo<'_>) + Sync + Send>;
        let prev_hook: Arc<PrevHook> = Arc::new(std::panic::take_hook());
        let prev_for_hook = Arc::clone(&prev_hook);
        std::panic::set_hook(Box::new(move |info| {
            let thread = std::thread::current();
            let name = thread.name().unwrap_or("");
            if name.contains("spawn_traffic_counter_survives")
                || name.starts_with("reticulum-traffic-counter")
            {
                counter.fetch_add(1, Ordering::SeqCst);
            } else {
                prev_for_hook(info);
            }
        }));

        // Deliberately NO `.enable_time()` — mirrors the embedder runtime
        // that surfaced the bug. (`#[tokio::test]` would enable_all and hide
        // it.)
        let rt = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("build current-thread runtime");
        let map: InterfaceStatsMap = Arc::new(Mutex::new(BTreeMap::new()));
        rt.block_on(async move {
            spawn_traffic_counter(Arc::clone(&map));
            // Pump the scheduler so any spawned task is polled at least once;
            // the pre-fix `interval` panics on that first poll.
            for _ in 0..16 {
                tokio::task::yield_now().await;
            }
        });

        // Uninstall our hook (drops its Arc clone), then put the
        // original hook back exactly.
        drop(std::panic::take_hook());
        if let Ok(prev) = Arc::try_unwrap(prev_hook) {
            std::panic::set_hook(prev);
        }
        assert_eq!(
            panics.load(Ordering::SeqCst),
            0,
            "spawn_traffic_counter panicked under a runtime without the time driver"
        );
    }

    #[test]
    fn interface_handle_with_credit_attached_is_some() {
        let (mut h, _rx) = make_handle(8);
        let credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        h.credit = Some(Arc::new(Mutex::new(credit)));
        assert!(h.credit.is_some());
    }

    /// try_send_prioritized on a handle without a credit bucket behaves
    /// identically to the pre-B3 code path, pure mpsc dispatch.
    #[test]
    fn try_send_without_credit_goes_straight_to_mpsc() {
        use leviculum_core::traits::Interface;
        let (mut h, _rx) = make_handle(9);
        assert!(h.credit.is_none());
        h.try_send_prioritized(&[1, 2, 3, 4], false)
            .expect("no credit → should succeed via mpsc");
    }

    /// T-0013: the tag `dispatch_actions` hands before a send rides the
    /// channel beside that frame's bytes, and only that frame's: the next
    /// send, untagged, carries none, so a tag can never name the wrong
    /// packet on an interface's transmit line.
    #[test]
    fn a_frame_tag_rides_with_its_frame_and_no_further() {
        use leviculum_core::traits::Interface;
        let (mut h, mut rx) = make_handle(9);
        let tag = [0xa1, 0xb2, 0xc3, 0xd4, 0xe5, 0xf6, 0x07, 0x18];
        h.tag_next_frame(Some(tag));
        h.try_send_prioritized(&[1, 2, 3], true).expect("accepted");
        h.try_send_prioritized(&[4, 5, 6], true).expect("accepted");
        let first = rx.try_recv().expect("first frame queued");
        let second = rx.try_recv().expect("second frame queued");
        assert_eq!(&first.data[..], &[1, 2, 3]);
        assert_eq!(first.ph, Some(tag));
        assert_eq!(second.ph, None, "the tag named one frame, not the next");
    }

    /// try_send_prioritized on a LoRa handle with fresh credit succeeds
    /// and charges the bucket.
    ///
    /// Determinism note: the original version of this test read the bucket
    /// back via `current(now_ms())` and asserted `< 0`, relying on the global
    /// `CLOCK_ANCHOR` still being near zero. That is not portable. `now_ms()`
    /// is "ms since the process first read the anchor", and the bucket starts
    /// at `last_update_ms = 0`, so by the time the charge runs the bucket has
    /// silently regenerated `now_ms()` worth of idle credit — clamped at
    /// `max_credit_ms`. Once `now_ms()` ≳ a 50-byte SF10 packet cost, the
    /// accrued idle credit covers the charge and the post-charge balance is no
    /// longer negative; once `now_ms()` ≥ `max_credit_ms` the clamp pins it
    /// positive outright. On Windows MSVC (slower/coarser anchor init, plus a
    /// different test-binary startup cost) `now_ms()` was large enough at this
    /// point that the assertion flipped. The bug was the test's hidden
    /// dependence on a global, process-age-dependent clock — not the airtime
    /// logic, which is correct.
    ///
    /// Fix: charge at an explicit, fixed timestamp so no idle credit accrues,
    /// then observe at that same timestamp. This still drives the real
    /// `try_send_prioritized` path (the bucket is seeded so its baseline
    /// equals the clock instant), giving a deterministic deficit on every
    /// platform.
    #[test]
    fn try_send_with_fresh_credit_charges_bucket() {
        use leviculum_core::traits::Interface;
        let (mut h, _rx) = make_handle(10);
        let mut credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        // Anchor the bucket's baseline to "now" so it carries zero idle credit
        // when `try_send_prioritized` charges it via the global clock. Without
        // this, `current()` would add `now_ms()` ms of regenerated credit
        // (clamped at max_credit_ms) and the charge could land non-negative.
        credit.seed_last_update_ms(now_ms());
        h.credit = Some(Arc::new(Mutex::new(credit)));
        h.try_send_prioritized(&[0u8; 50], true)
            .expect("fresh credit + small packet → Ok");
        // Observe at the charge instant (`last_update_ms`): `current()` returns
        // `credit_ms` with no regen term, reflecting exactly what was deducted.
        let bucket = h.credit.as_ref().unwrap().lock().unwrap();
        let charged_at = bucket.last_update_ms();
        let current_ms = bucket.current(charged_at);
        assert!(
            current_ms < 0,
            "expected credit to be in deficit after charge, got {current_ms}"
        );
    }

    /// Empirical proof that the pre-fix observation was clock-fragile and that
    /// the seed fixes it. Reproduces both the old and the new observation at an
    /// explicit large clock value instead of relying on process age, so the
    /// flip is demonstrated deterministically.
    ///
    /// A 50-byte SF10 packet costs 887 ms of airtime. A fresh bucket left at
    /// `last_update_ms = 0` banks `now_ms()` worth of idle credit, so once the
    /// clock passes 887 ms the post-charge balance is no longer negative and
    /// the old `< 0` assertion would have failed.
    #[test]
    fn pre_fix_observation_is_clock_fragile_seed_fixes_it() {
        use leviculum_core::rnode::airtime_ms_with_preamble;

        let cost = airtime_ms_with_preamble(50, 125_000, 10, 8, 18) as i64;
        // A clock past the 50-byte packet cost: the regime the old test
        // silently entered the later it ran in the suite.
        let large_now = cost as u64 + 1;

        // Old path: fresh bucket (last_update_ms = 0), charge via the clock,
        // then re-read current() the way the original test did.
        let mut old_bucket = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        old_bucket
            .try_charge(50, large_now)
            .expect("charge succeeds");
        let old_observed = old_bucket.current(large_now);
        assert!(
            old_observed >= 0,
            "pre-fix observation should go non-negative under a large clock \
             (the latent flake), got {old_observed}"
        );

        // New path: seed the baseline to the clock so no idle credit accrues.
        // Same large clock now yields a deterministic deficit.
        let mut new_bucket = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        new_bucket.seed_last_update_ms(large_now);
        new_bucket
            .try_charge(50, large_now)
            .expect("charge succeeds");
        let charged_at = new_bucket.last_update_ms();
        let new_observed = new_bucket.current(charged_at);
        assert!(
            new_observed < 0,
            "seeded observation should be a deterministic deficit at any clock \
             value, got {new_observed}"
        );
        // The deficit is exactly the packet cost: no regen, no clock leakage.
        assert_eq!(new_observed, -cost);
    }

    /// LoRa handle with a fresh credit bucket at `now_ms` > 0 reports
    /// the interface as ready (the bucket has already regenerated past
    /// the small packet's cost thanks to the wall-clock baseline).
    #[test]
    fn next_slot_ms_lora_fresh_is_ready() {
        use leviculum_core::traits::Interface;
        let (mut h, _rx) = make_handle(20);
        let credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        h.credit = Some(Arc::new(Mutex::new(credit)));
        // A fresh bucket with no charge history: enough credit has
        // regenerated by `now_ms = 20_000` to fit a 50-byte packet.
        assert_eq!(h.next_slot_ms(50, 20_000), 20_000);
    }

    /// LoRa handle after a full-MTU charge reports a non-now slot.
    #[test]
    fn next_slot_ms_lora_saturated_returns_future() {
        use leviculum_core::traits::Interface;
        let (mut h, _rx) = make_handle(21);
        let mut credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        credit.try_charge(500, 0).expect("initial charge fits");
        let expected = credit.earliest_fit_time(50, 0);
        h.credit = Some(Arc::new(Mutex::new(credit)));
        // Bucket is at threshold; next_slot_ms at now=0 must match the
        // bucket's own earliest_fit_time for the same payload.
        let slot = h.next_slot_ms(50, 0);
        assert_eq!(slot, expected);
        assert!(
            slot > 0,
            "saturated bucket should yield future slot, got {slot}"
        );
    }

    /// Non-LoRa handle (credit == None) returns now_ms verbatim.    /// the Interface trait's default semantic.
    #[test]
    fn next_slot_ms_non_lora_returns_now() {
        use leviculum_core::traits::Interface;
        let (h, _rx) = make_handle(22);
        assert!(h.credit.is_none());
        assert_eq!(h.next_slot_ms(500, 9_999), 9_999);
    }

    /// A bucket manually exhausted to exactly threshold causes the next
    /// try_send_prioritized to return BufferFull without touching the
    /// mpsc. Case 4 (regen recovery) is covered by
    /// `airtime::tests::try_charge_succeeds_after_regen_wait`.
    #[test]
    fn try_send_with_exhausted_credit_returns_buffer_full() {
        use leviculum_core::traits::Interface;
        let (mut h, _rx) = make_handle(11);
        let mut credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        // Drive the bucket to its floor at a FAR-FUTURE instant, then let the
        // send read the real clock. `try_send_prioritized` charges against the
        // global `now_ms()`, which we can't inject; anchoring the exhaustion in
        // the future means the send sees zero (saturating) elapsed against
        // `last_update_ms`, so no wall-clock regeneration between here and the
        // send can lift the bucket back over the threshold. This removes the
        // timing race that made the test flaky on fast CI runners: at a fixed
        // t=0 the bucket had already regenerated (now_ms() is ms-since-anchor,
        // often large by the time this test runs), so the follow-up charge
        // wrongly succeeded. (Anchoring the charge at now_ms() — the previous
        // fix — still raced when the runner stalled between charge and send.)
        let exhaust_at = now_ms() + 60_000;
        while credit.try_charge(500, exhaust_at).is_ok() {}
        h.credit = Some(Arc::new(Mutex::new(credit)));

        // The bucket is at its floor as of a time strictly after any real
        // now_ms() the send can read, so the next charge must fail.
        let err = h
            .try_send_prioritized(&[0u8; 500], true)
            .expect_err("exhausted credit → BufferFull");
        assert!(matches!(err, InterfaceError::BufferFull));
    }

    /// +ciris egress scheduler: every handle a registry registers shares the
    /// node's scheduler. A frame is scheduled by the class dispatch read
    /// before the IFAC wrap (an IFAC'd datagram still queues as Video), an
    /// exempt kind (local IPC) bypasses the scheduler and its rate, and a
    /// handle that goes away takes its queued frames with it.
    #[test]
    fn registered_handles_share_the_egress_scheduler() {
        use crate::egress::{EgressClass, EgressScheduler};
        use leviculum_core::transport::{dispatch_actions, Action};
        let raw = |context: u8, len: usize| {
            let mut v = vec![0x0C, 0];
            v.extend_from_slice(&[0x42; 16]);
            v.push(context);
            v.resize(len, 0x5A);
            v
        };
        let egress = EgressScheduler::new();
        let mut reg = InterfaceRegistry::with_egress(Arc::clone(&egress));
        let (net, mut net_rx) = make_handle(0);
        let (mut local, mut local_rx) = make_handle(1);
        local.info.kind = InterfaceKind::Local;
        reg.register(net);
        reg.register(local);
        egress.set_rate(Some(1_000));
        let mut ifac = std::collections::BTreeMap::new();
        ifac.insert(
            0,
            leviculum_core::ifac::IfacConfig::new(Some("net"), Some("pass"), 16).unwrap(),
        );
        let send = |iface: usize, data: Vec<u8>| Action::SendPacket {
            iface: InterfaceId(iface),
            data,
            peer: None,
        };
        let actions = vec![
            // Takes the whole bucket and then some.
            send(0, raw(0x0E, 4_000)),
            // Waits for the rate, as Video although it leaves IFAC-masked.
            send(0, raw(0xF0, 200)),
            // Local IPC: not paced.
            send(1, raw(0xF0, 200)),
        ];
        let result = dispatch_actions(reg.handles_mut_slice(), actions, &ifac);
        assert!(result.is_clean());
        assert_eq!(net_rx.try_recv().unwrap().data.len(), 4_000 + 16);
        assert!(net_rx.try_recv().is_err(), "the datagram waits");
        assert_eq!(local_rx.try_recv().unwrap().data.len(), 200);
        let depth = egress.depth();
        assert_eq!(depth.class(EgressClass::Video).queued_packets, 1);
        assert_eq!(depth.class(EgressClass::Video).queued_bytes, 216);
        assert_eq!(depth.total_bytes(), 216);
        drop(reg);
        assert_eq!(egress.depth().total_bytes(), 0);
        assert_eq!(egress.stats().class(EgressClass::Video).dropped_packets, 1);
    }
}

// +ciris (#109): WebSocket interfaces, server and client.
#[cfg(feature = "websocket")]
pub(crate) mod websocket;
#[cfg(feature = "websocket")]
pub use websocket::{WsFraming, SUBPROTOCOL_HDLC, SUBPROTOCOL_RAW};
pub(crate) mod key_work; // +ciris leviculum#48, last so no cited line moves
pub(crate) mod remote_addr; // +ciris leviculum#79, last so no cited line moves

pub(crate) mod guard; // +ciris leviculum#48, last so no cited line moves

pub(crate) mod lines; // +ciris leviculum#48, last so no cited line moves

mod udp_filter; // +ciris leviculum#48, last so no cited line moves

mod udp_senders; // +ciris leviculum#48, last so no cited line moves

mod unsent; // +ciris, last so no cited line moves
