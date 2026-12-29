//! Sans-I/O driver for Reticulum
//!
//! This module provides `ReticulumNode`, the async I/O driver that bridges the
//! pure state machine (`NodeCore` from leviculum-core) with actual network
//! interfaces. It owns the interfaces and dispatches `Action` values.
//!
//! # Architecture (Sans-I/O)
//!
//! `NodeCore` from leviculum-core is a pure state machine that never performs I/O
//! directly. Instead, it returns `Action` values (SendPacket, Broadcast) that this
//! driver dispatches to the actual network interfaces.
//!
//! The event loop awaits interface readability via `select!`:
//! 1. Wakes immediately when any interface has data (no polling delay)
//! 2. Feeds packets to `NodeCore::handle_packet()` → gets `TickOutput`
//! 3. Dispatches `TickOutput` from external callers (connect, send, close)
//! 4. Wakes on timer deadline for periodic maintenance
//! 5. Dispatches `Action`s from `TickOutput` to interfaces
//! 6. Forwards `NodeEvent`s to the application
//!
//! # Example
//!
//! ```no_run
//! use leviculum_std::driver::ReticulumNodeBuilder;
//!
//! #[tokio::main]
//! async fn main() -> Result<(), Box<dyn std::error::Error>> {
//!     // Create a node with a TCP interface
//!     let mut node = ReticulumNodeBuilder::new()
//!         .add_tcp_client("127.0.0.1:4242".parse()?)
//!         .build()
//!         .await?;
//!
//!     // Start the node
//!     node.start().await?;
//!
//!     // Take event receiver to handle events
//!     let mut events = node.take_event_receiver().unwrap();
//!
//!     // Process events
//!     while let Some(event) = events.recv().await {
//!         println!("Event: {:?}", event);
//!     }
//!
//!     Ok(())
//! }
//! ```

mod breaker;
mod builder;
mod completions;
mod interface_build;
mod processor;
mod remote_mgmt;
mod segments;
mod sender;
mod stream;

use completions::CompletionRegistry;
use remote_mgmt::RemoteMgmtResponder;
use segments::SegmentAssembler;

pub use builder::ReticulumNodeBuilder;
pub use completions::{
    Completion, CompletionError, EventTap, FilteredEventTap, LinkEstablishedFuture,
    RequestResponseFuture, ResourceSentFuture, ResourceSentInfo, ResponseInfo, TapEvent,
    DEFAULT_EVENT_TAP_CAPACITY,
};
pub use processor::{CoreProcessor, PROCESSOR_TICK_BUDGET};
pub use segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE;
pub use sender::PacketSender;
pub use stream::LinkHandle;

use std::collections::{BTreeMap, VecDeque};
use std::net::SocketAddr;

use crate::counter64::Counter64;
use crate::sync_ext::MutexRecover;
use std::net::ToSocketAddrs;
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::Poll;
use std::time::{Duration, Instant};

use tokio::sync::mpsc::{
    self,
    error::{TryRecvError, TrySendError},
};
use tokio::sync::watch;

use crate::interfaces::IncomingPacket;
use leviculum_announce_policy::{Decision, PeerAnnounceLimiter};
use leviculum_core::constants::TRUNCATED_HASHBYTES;
use leviculum_core::link::LinkId;
use leviculum_core::node::{EventClass, FrameDropReason, NodeCore, NodeEvent, Teardown};
use leviculum_core::traits::{InterfaceError, Storage as StorageTrait};
use leviculum_core::transport::{InterfaceId, TickOutput};
use leviculum_core::{AnnounceControl, Destination, DestinationHash};

use crate::clock::SystemClock;
use crate::config::InterfaceConfig;
use crate::error::Error;
use crate::interfaces::tcp::{
    spawn_tcp_client_with_reconnect, TcpClientConfig, TcpClientHandle, TcpLiveness, TcpTarget,
    DEFAULT_RECONNECT_MAX_INTERVAL, DEFAULT_TCP_CONNECT_TIMEOUT, TCP_DEFAULT_BUFFER_SIZE,
};
use crate::interfaces::{InterfaceHandle, InterfaceRegistry, InterfaceStatsMap};
use crate::storage::Storage;

/// Type alias for the concrete NodeCore used by std platforms.
///
/// Public because it is the handle a [`CoreProcessor`] is given (Codeberg
/// #196). It is the sans-io core: no async surface, and no channel back into
/// the driver's event loop.
///
/// Its two crate-local type parameters are re-exported below because they have
/// to be: naming a private type in the signature of a trait a downstream crate
/// implements is a hard error there, not merely a lint here. This is the public
/// surface design B costs, and the issue's own summary of B ("requires
/// publishing `&mut StdNodeCore`") is what it means concretely.
pub type StdNodeCore = NodeCore<rand_core::OsRng, SystemClock, Storage>;

// Re-exported solely so `StdNodeCore` is nameable and implementable downstream
// (Codeberg #196). A processor has no reason to touch either directly.
pub use crate::clock::SystemClock as StdClock;
pub use crate::storage::Storage as StdStorage;

/// Capacity of the internal action-dispatch channel that carries
/// `TickOutput`s produced outside the event loop (connect, send_on_link,
/// close_link, announce) into it. Each such call produces exactly one
/// `TickOutput` and the loop drains them every iteration, so this only
/// backs up if the loop is already blocked.
const ACTION_DISPATCH_CAPACITY: usize = 256;

/// Maximum packets per interface in the retry queue.
/// Sized to absorb announce-burst fan-out from transit peers; observed
/// peak >500 packets in a single event-loop tick on transit-active lnsd.
/// When full, oldest is dropped.
const RETRY_QUEUE_CAP: usize = 1024;

/// Depth at which `push_retry_with_warn` emits a one-shot tracing::warn
/// to flag that first-order backpressure may be mis-tuned. Held at
/// 12.5 % of `RETRY_QUEUE_CAP` so the warn fires well before drops do.
const RETRY_QUEUE_DEPTH_WARN: usize = 128;

/// One frame an interface refused with `BufferFull`, waiting in its retry
/// queue: the bytes and the journey correlator the refused attempt was
/// tagged with ([`leviculum_core::transport::SendRetry::ph`]). The drain
/// tags the re-send with it, so the interface's transmit line names a
/// retried frame by the same `ph` its `PKT_TX` printed. Opaque here as
/// everywhere: nothing in the queue reads it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct RetryFrame {
    pub(crate) data: Vec<u8>,
    pub(crate) ph: Option<leviculum_core::traits::FrameTag>,
    /// +ciris (leviculum#72): the one peer the refused attempt was for
    /// ([`leviculum_core::transport::SendRetry::peer`]).
    pub(crate) peer: Option<[u8; 16]>,
}

#[cfg(test)]
impl RetryFrame {
    /// A frame the core tagged with nothing (the journey target off).
    fn untagged(data: Vec<u8>) -> Self {
        Self {
            data,
            ph: None,
            peer: None,
        }
    }
}

/// One interface's `BufferFull` retry queue, oldest first.
pub(crate) type RetryQueue = VecDeque<RetryFrame>;

/// How long a stopping event loop waits for in-flight off-lock resource
/// assemblies before failing them (leviculum#71). An assembly of a ~1 MB
/// transfer takes tens of milliseconds; this bounds a pathological one.
const SHUTDOWN_ASSEMBLY_BOUND: Duration = Duration::from_secs(2);

/// Total wall-clock budget for the event loop's graceful drain on shutdown
/// (Codeberg #77). After draining `action_dispatch_rx` and dispatching the
/// queued outputs (e.g. a responder `close_link`), the loop waits up to this
/// long for the interface tasks to flush their outgoing queues to the socket
/// before the runtime aborts them. Caps teardown so a wedged or back-pressured
/// interface cannot hang shutdown; the common case exits in a couple of polls.
const SHUTDOWN_FLUSH_BOUND: Duration = Duration::from_millis(250);

/// Poll interval while waiting for the interface outgoing queues to drain
/// during the shutdown flush. Tight so teardown stays prompt; each poll yields
/// to the (co-scheduled) interface tasks so they can pop and write.
const SHUTDOWN_FLUSH_POLL: Duration = Duration::from_millis(1);

/// Write margin applied once the outgoing queues report empty: the interface
/// task has popped the last packet but may still be inside `write_all`. Yield
/// this long so the final frame reaches the socket before the task is aborted.
/// Generous slack over a sub-millisecond loopback write to absorb scheduler
/// latency on a loaded CI worker.
const SHUTDOWN_FLUSH_MARGIN: Duration = Duration::from_millis(25);

/// How often the event loop reconciles auto-connected interfaces against the
/// live discovered-interface registry (Codeberg #32, sub-task b). Python's
/// monitor job polls every 5 s; we poll faster so a discovered peer is
/// auto-connected promptly after its announce lands (local timing only, no
/// wire or semantic change).
const AUTOCONNECT_POLL_INTERVAL: Duration = Duration::from_secs(1);

/// Total wall-clock budget for the carrier-teardown acks on shutdown
/// (leviculum#443 follow-on). After the outgoing flush, Branch 4 fires every
/// interface's [`CarrierTeardown`] hook and waits up to this long, shared
/// across all of them, for the acks — long enough for a BLE interface's
/// handful of D-Bus `Disconnect` round trips (single-digit milliseconds
/// each), bounded so a wedged carrier cannot hang shutdown.
const CARRIER_TEARDOWN_BOUND: Duration = Duration::from_millis(250);

/// Total wall-clock budget the `Drop` path waits for the event loop to finish
/// its graceful drain+flush before aborting the runtime. Slightly larger than
/// the loop's own `SHUTDOWN_FLUSH_BOUND` + `SHUTDOWN_FLUSH_MARGIN` +
/// `CARRIER_TEARDOWN_BOUND` so the bounded flush and teardown can complete;
/// the wait early-exits the instant the runner finishes, so a clean teardown
/// costs only a few milliseconds.
const DROP_FLUSH_BOUND: Duration = Duration::from_millis(700);

/// Saturation state of every bounded structure the driver owns
/// (leviculum#60). Read it with [`ReticulumNode::plane_stats`].
///
/// Each limit here had the same failure shape before this existed: invisible
/// until exceeded, so "healthy" and "one event from lossy" looked identical.
/// The policy at saturation differs per structure and is stated once, here,
/// rather than in scattered comments:
///
/// | structure | limit | at saturation |
/// |---|---|---|
/// | control plane | `control_capacity` | **drop newest**, count it, and deliver a `ControlPlaneOverflow` marker carrying the total |
/// | data plane | `data_capacity` | **drop newest, silently** — backpressure is the point; lower layers own reliability |
/// | live-link mirror | `live_link_envelope` | **nothing is dropped**; the envelope is an alarm threshold only (leviculum#56) |
/// | recent-outcomes ring | `recent_outcomes_capacity` | **wrap**, oldest first: a late `await_*` for an aged-out outcome parks instead of resolving immediately, bounded by the caller's timeout |
/// | announces, link requests and sealed packets that came in | 1 MiB | **drop newest** of the interface with more than its share, and count it |
///
/// Queue depths are sampled, not latched: they are the instantaneous
/// occupancy at the moment of the call.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct PlaneStats {
    /// Configured control-plane capacity.
    pub control_capacity: usize,
    /// Control events currently queued for the consumer. +ciris: this can be
    /// half as much again as the capacity, with those that no stranger's packet
    /// raises (leviculum#48).
    pub control_queued: usize,
    /// Control events dropped since the node started.
    pub control_dropped_total: u64,
    /// Configured data-plane capacity.
    pub data_capacity: usize,
    /// Data events currently queued for the consumer.
    pub data_queued: usize,
    /// Data events dropped since the node started (normal backpressure).
    pub data_dropped_total: u64,
    /// Links currently established (the mirror's occupancy).
    pub live_links: usize,
    /// Expected live-link envelope — an alarm threshold, never an evictor.
    pub live_link_envelope: usize,
    /// Recent-terminal-outcomes ring occupancy.
    pub recent_outcomes: usize,
    /// Recent-terminal-outcomes ring capacity.
    pub recent_outcomes_capacity: usize,
    /// Packets queued for retry across all interfaces (leviculum#63). This
    /// is the number that climbs before drops begin — an interface that
    /// cannot drain as fast as it is handed packets shows here first.
    pub retry_queued: usize,
    /// Per-interface retry-queue cap. Reaching it discards the oldest
    /// queued packet for that interface.
    pub retry_queue_cap: usize,
    /// Packets discarded by a full retry queue since the node started.
    pub retry_dropped_total: u64,
    /// Packets shed by an open per-peer circuit since the node started
    /// (leviculum#66). A rising `shed_packets_total` with a flat
    /// `retry_dropped_total` is the breaker working: the same traffic is
    /// being discarded, but without paying to mask it first.
    pub shed_packets_total: u64,
    /// Packets that take a key to deal with (`Rule::costs_a_key`: announces,
    /// link requests and the like) and came in faster than the node can use it,
    /// dropped since it started (leviculum#48). They wait behind everything
    /// else that comes in, so a rising number is somebody who sends far too
    /// many, and not a node that neglects its links.
    pub key_work_shed_total: u64,
}

impl PlaneStats {
    /// Fraction of the control plane currently occupied, 0.0–1.0. The number
    /// a dashboard plots to see saturation coming.
    pub fn control_utilization(&self) -> f64 {
        if self.control_capacity == 0 {
            return 0.0;
        }
        // +ciris: what is kept beyond the capacity does not count as more.
        (self.control_queued as f64 / self.control_capacity as f64).min(1.0)
    }
}

/// Cumulative drop counters, shared between the node handle and the event
/// sink that lives in the runner task.
#[derive(Debug, Default)]
pub(crate) struct PlaneCounters {
    control_dropped: AtomicU64,
    data_dropped: AtomicU64,
    /// Packets discarded because a per-interface retry queue hit its cap
    /// (leviculum#63).
    retry_dropped: AtomicU64,
    /// Packets currently queued for retry across all interfaces — the
    /// number that climbs *before* drops start.
    retry_queued: AtomicUsize,
    /// Packets shed by an open per-peer circuit (leviculum#66). Unlike
    /// `retry_dropped`, these never paid for an IFAC signature and never
    /// entered a retry queue — that saving is the point of the breaker.
    shed_packets: AtomicU64,
    /// What there was no room for in the registry's `KeyWork` (leviculum#48).
    key_work_shed: Arc<AtomicU64>,
    mirror_alarms: AtomicU64, // leviculum#77: crate::telemetry::MirrorWatch alarms
}

/// Sender half of the split control/data node-event channels (Codeberg #71).
///
/// Lives in the event loop only (single owner). [`emit`](EventSink::emit)
/// classifies each [`NodeEvent`] with [`NodeEvent::event_class`] and routes
/// it:
///
/// * **Control** plane — delivered in full for as long as the consumer keeps
///   up, which a bounded channel can promise and no more. What it does
///   promise unconditionally is that a loss is *reported*: an event the full
///   channel cannot take is counted in `control_dropped`, and
///   [`EventReceiver`] hands the consumer a
///   [`NodeEvent::ControlPlaneOverflow`] carrying that count. The marker is
///   synthesised on the receiving side and never occupies a channel slot, so
///   a full plane cannot swallow the very notice that says it is full
///   (Codeberg #419).
/// * **Data** plane — droppable. A full data channel drops silently; that is
///   the intended backpressure.
///
/// One data-plane event is exempt from that: [`NodeEvent::MessageReceived`]
/// (Codeberg #280). A reliable channel message has already been proofed to the
/// sender by the time it reaches this sink, so dropping it destroys a message
/// the protocol confirmed. The flow control that keeps such an event from
/// reaching a full sink at all lives in the core
/// (`NodeCore::set_channel_delivery_budget`, fed from
/// [`data_capacity`](EventSink::data_capacity) on the inbound path); this sink
/// holds whatever still arrives rather than dropping it, so the slack between a
/// capacity reading and the emits that follow it costs latency, never a
/// message.
struct EventSink {
    /// Control plane: delivered while the consumer keeps up, every loss
    /// reported.
    control_tx: mpsc::Sender<NodeEvent>,
    /// Droppable data plane (backpressure).
    data_tx: mpsc::Sender<NodeEvent>,
    /// Configured control-channel capacity, for the overflow warn log.
    control_capacity: usize,
    /// Control events dropped since the last `ControlPlaneOverflow` marker
    /// was handed out. Shared with the [`EventReceiver`], which is where the
    /// marker is minted — the only place that needs no room in a full
    /// channel to do it (Codeberg #419).
    control_dropped: Arc<Counter64>,
    /// Reliable channel deliveries that found the data plane full, in arrival
    /// order. Retried ahead of every later data event so a channel's sequence
    /// order is preserved (#280).
    reliable_pending: VecDeque<NodeEvent>,
    /// Next drop count at which a per-drop warn is emitted — a doubling
    /// ladder (leviculum#60). One WARN per dropped event buried the aggregate
    /// `CONTROL_PLANE_OVERFLOW` marker 30:1 in the field (1014 near-identical
    /// lines in 2000). The count itself is never lost: every drop still
    /// increments `control_dropped`, and the marker carries the total.
    control_warn_at: u64,
    /// Cumulative drop counters shared with the node handle (leviculum#60).
    counters: Arc<PlaneCounters>,
    /// True once the control plane has crossed its high watermark and not
    /// yet recovered — so the pre-threshold warning fires on the way up,
    /// once per episode, instead of on every event near the line.
    control_watermarked: bool,
}

/// How soon the event loop comes back when the sink still holds a reliable
/// delivery the data plane had no room for (Codeberg #280). Short enough that
/// an application draining its events sees the held message promptly, long
/// enough not to spin while it is still busy.
const RELIABLE_HOLD_RETRY: Duration = Duration::from_millis(20);

impl EventSink {
    /// Route one event to the control or data plane by its class.
    fn emit(&mut self, event: NodeEvent) {
        match event.event_class() {
            EventClass::Control => self.emit_control(event),
            EventClass::Data => self.emit_data(event),
        }
    }

    /// Deliver a control-plane event, or count it as dropped so the receiver
    /// can report the loss via `ControlPlaneOverflow`.
    ///
    /// Counting is all this side does. The marker used to be enqueued here,
    /// behind the event that had just proved the channel had room — which
    /// made it reachable only for a consumer that frees two slots at once.
    /// A consumer that frees one slot at a time, or none at all, kept losing
    /// control events with nothing on its stream to say so; lnpnd's first
    /// field run dropped 466 announces that way and never surfaced a single
    /// marker (Codeberg #419).
    fn emit_control(&mut self, event: NodeEvent) {
        // +ciris (leviculum#48): not every event has all of the room.
        match planes::try_send(&self.control_tx, self.control_capacity, event) {
            Ok(()) => {
                self.check_control_watermark();
            }
            Err(TrySendError::Full(dropped_event)) => {
                self.counters
                    .control_dropped
                    .fetch_add(1, Ordering::Relaxed);
                let pending = self.control_dropped.fetch_add(1, Ordering::Relaxed) + 1;
                // The receiver swaps the count to zero when it mints the
                // overflow marker, so a count of one opens a new episode.
                if pending == 1 {
                    self.control_warn_at = 1;
                }
                // Log on a doubling ladder, not per drop (leviculum#60): the
                // first drop is the signal an operator must not miss, and
                // 1, 2, 4, 8 … keeps sustained loss visible without burying
                // the aggregate marker. `pending_dropped` still carries the
                // true total on every line that does survive.
                if pending >= self.control_warn_at {
                    // BUG-1 sibling: structured fields only, no trailing prose
                    // (the spaces would corrupt the canonical event-log line).
                    tracing::warn!(
                        event = "EVENT_CHANNEL_FULL",
                        queue_capacity = self.control_capacity,
                        dropped_event_type = dropped_event,
                        pending_dropped = pending,
                        next_report_at = self.control_warn_at.saturating_mul(2),
                    );
                    self.control_warn_at = self.control_warn_at.saturating_mul(2);
                }
            }
            Err(TrySendError::Closed(dropped_event)) => {
                tracing::warn!(
                    event = "EVENT_CHANNEL_CLOSED",
                    dropped_event_type = dropped_event,
                );
            }
        }
    }

    /// Room left on the data plane right now, minus anything already held.
    ///
    /// Read by the inbound path to tell the core how many more reliable
    /// channel messages it may deliver — and therefore proof — before this
    /// sink would have to hold them (Codeberg #280).
    fn data_capacity(&self) -> usize {
        self.data_tx
            .capacity()
            .saturating_sub(self.reliable_pending.len())
    }

    /// Pre-threshold signal for the control plane (leviculum#60): warn while
    /// there is still headroom, once per saturation episode, and re-arm only
    /// after the queue drains back below half. Without this the first signal
    /// an operator gets is the first *drop* — by which point the loss has
    /// already happened.
    fn check_control_watermark(&mut self) {
        let cap = self.control_capacity;
        if cap == 0 {
            return;
        }
        let queued = (self.control_tx.max_capacity()).saturating_sub(self.control_tx.capacity());
        let high = cap * 8 / 10;
        if !self.control_watermarked && queued >= high {
            self.control_watermarked = true;
            // The consumer is falling behind; drops begin at `queue_capacity`.
            tracing::warn!(
                event = "CONTROL_PLANE_WATERMARK",
                queued,
                queue_capacity = cap,
                queue_pct = queued * 100 / cap,
            );
        } else if self.control_watermarked && queued * 2 <= cap {
            self.control_watermarked = false;
        }
    }

    /// Deliver a data-plane event, dropping silently when full (backpressure).
    ///
    /// Exception (#280): a reliable channel delivery is never dropped here.
    /// The wire layer proofed it to the sender before it reached this sink, so
    /// the sender's channel has already retired it; discarding it would leave
    /// the message nowhere and the peer told it arrived. It is held instead and
    /// retried on the next emit. The core's delivery budget is what keeps that
    /// hold short — and bounded, because a sender that stops being proofed
    /// stops sending.
    fn emit_data(&mut self, event: NodeEvent) {
        self.flush_reliable();
        if matches!(event, NodeEvent::MessageReceived { .. }) {
            // Behind anything already waiting, so channel sequence order holds.
            if !self.reliable_pending.is_empty() {
                self.reliable_pending.push_back(event);
                return;
            }
            match self.data_tx.try_send(event) {
                Ok(()) => {}
                Err(TrySendError::Full(ev)) => self.reliable_pending.push_back(ev),
                Err(TrySendError::Closed(ev)) => {
                    tracing::warn!(
                        event = "EVENT_CHANNEL_CLOSED",
                        dropped_event_type = ev.variant_name(),
                    );
                }
            }
            return;
        }
        // +ciris (leviculum#48): half of it is not for everything either.
        let half = self.data_tx.max_capacity() / 2;
        let sent = if planes::gives_way(&event) && self.data_tx.capacity() <= half {
            Err(TrySendError::Full(event))
        } else {
            self.data_tx.try_send(event)
        };
        match sent {
            Ok(()) => {}
            Err(TrySendError::Full(ev)) => {
                self.counters
                    .data_dropped
                    .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                // Silent by design: data-plane drops are normal backpressure.
                tracing::trace!(
                    dropped_event_type = ev.variant_name(),
                    "data event dropped (backpressure)"
                );
            }
            Err(TrySendError::Closed(ev)) => {
                tracing::warn!(
                    event = "EVENT_CHANNEL_CLOSED",
                    dropped_event_type = ev.variant_name(),
                );
            }
        }
    }

    /// Push held reliable deliveries onto the data plane, oldest first, for as
    /// long as there is room. Stops at the first one that does not fit, so the
    /// order the sender sent them in is the order the application reads them.
    fn flush_reliable(&mut self) {
        while let Some(ev) = self.reliable_pending.pop_front() {
            match self.data_tx.try_send(ev) {
                Ok(()) => {}
                Err(TrySendError::Full(ev)) => {
                    self.reliable_pending.push_front(ev);
                    return;
                }
                // Receiver gone: nothing can observe these any more.
                Err(TrySendError::Closed(ev)) => {
                    tracing::warn!(
                        event = "EVENT_CHANNEL_CLOSED",
                        dropped_event_type = ev.variant_name(),
                    );
                    self.reliable_pending.clear();
                    return;
                }
            }
        }
    }
}

/// How rarely a saturated control plane repeats its overflow report
/// (Codeberg #419).
///
/// The marker coalesces — it carries the number of events dropped since the
/// last one — so suppressing it for a moment costs no information, only
/// timeliness. Without the gate a plane that stays full would hand the
/// consumer one marker per `recv()` and it would never reach the events
/// underneath: the alarm would become the flood. The first marker after a
/// quiet spell is never delayed, which is what an operator actually watches
/// for.
const OVERFLOW_MARKER_MIN_INTERVAL: Duration = Duration::from_secs(1);

/// Receiver half handed to the application by
/// [`ReticulumNode::take_event_receiver`] (Codeberg #71).
///
/// Merges the split control/data channels into a single stream, draining the
/// control plane with strict priority over the data plane so a flood of data
/// events can never starve discovery- or lifecycle-critical control events.
///
/// It also mints the [`NodeEvent::ControlPlaneOverflow`] marker for control
/// events the sink had to drop (Codeberg #419). Minting it here rather than
/// sending it through the channel is the whole point: the loss happens
/// precisely when the channel has no room, so anything that needs room to
/// report it cannot report it.
pub struct EventReceiver {
    /// Control plane (drained first).
    control: mpsc::Receiver<NodeEvent>,
    /// Droppable data plane.
    data: mpsc::Receiver<NodeEvent>,
    /// Control events the sink dropped and this receiver has not reported
    /// yet. Shared with [`EventSink`], which is the only writer besides the
    /// swap below.
    control_dropped: Arc<Counter64>,
    /// When the last overflow marker was handed out, for
    /// `overflow_marker_interval`.
    last_overflow_marker: Option<Instant>,
    /// Minimum spacing between two overflow markers. A field rather than a
    /// bare const so tests can drive the released-again path without
    /// sleeping; production always uses [`OVERFLOW_MARKER_MIN_INTERVAL`].
    overflow_marker_interval: Duration,
}

impl EventReceiver {
    /// Take the pending control-plane loss as a marker event, if there is one
    /// and the spacing gate allows it.
    ///
    /// `force` ignores the gate; it is used on the terminal path, where the
    /// planes are closed and this is the last chance to report anything.
    fn overflow_marker(&mut self, force: bool) -> Option<NodeEvent> {
        if self.control_dropped.load(Ordering::Relaxed) == 0 {
            return None;
        }
        if !force {
            if let Some(last) = self.last_overflow_marker {
                if last.elapsed() < self.overflow_marker_interval {
                    return None;
                }
            }
        }
        // Swap, so drops that race in after this point are reported by the
        // next marker instead of being counted twice or lost.
        let dropped_count = self.control_dropped.swap(0, Ordering::Relaxed);
        if dropped_count == 0 {
            return None;
        }
        self.last_overflow_marker = Some(Instant::now());
        tracing::warn!(event = "CONTROL_PLANE_OVERFLOW", dropped_count);
        Some(NodeEvent::ControlPlaneOverflow { dropped_count })
    }

    /// Receive the next event, control plane first.
    ///
    /// A pending control-plane loss is reported ahead of the queued events:
    /// the dropped events are newer than everything still buffered, but an
    /// alarm that waits for a full queue to drain is an alarm a saturated
    /// node never sees.
    ///
    /// Returns `None` only once both planes are closed and drained. Drop-safe
    /// for use in `tokio::select!`: a buffered control event is returned
    /// synchronously, otherwise both channels are awaited with the control
    /// plane biased, and `tokio::sync::mpsc::Receiver::recv` is cancel-safe.
    pub async fn recv(&mut self) -> Option<NodeEvent> {
        if let Some(marker) = self.overflow_marker(false) {
            return Some(marker);
        }
        match self.recv_events().await {
            Some(ev) => Some(ev),
            // Both planes closed: report a last counted loss before ending
            // the stream. Nothing follows it, so the spacing gate has
            // nothing left to protect.
            None => self.overflow_marker(true),
        }
    }

    /// The merged two-plane receive, without the overflow bookkeeping.
    async fn recv_events(&mut self) -> Option<NodeEvent> {
        // Strict priority: return any already-buffered control event first.
        match self.control.try_recv() {
            Ok(ev) => return Some(ev),
            Err(TryRecvError::Empty) => {}
            // Control closed and drained: serve the data plane to completion.
            Err(TryRecvError::Disconnected) => return self.data.recv().await,
        }
        // Nothing buffered on control; wait on both, control biased so a
        // control event that races in still wins.
        tokio::select! {
            biased;
            ev = self.control.recv() => match ev {
                Some(e) => Some(e),
                None => self.data.recv().await, // control closed
            },
            ev = self.data.recv() => match ev {
                Some(e) => Some(e),
                None => self.control.recv().await, // data closed
            },
        }
    }

    /// Non-blocking receive, control plane first. Mirrors
    /// [`tokio::sync::mpsc::Receiver::try_recv`], with the same
    /// overflow-marker precedence as [`recv`](EventReceiver::recv).
    pub fn try_recv(&mut self) -> Result<NodeEvent, TryRecvError> {
        if let Some(marker) = self.overflow_marker(false) {
            return Ok(marker);
        }
        let next = match self.control.try_recv() {
            Ok(ev) => Ok(ev),
            Err(TryRecvError::Empty) => self.data.try_recv(),
            // Control closed: fall back to whatever the data plane reports.
            Err(TryRecvError::Disconnected) => self.data.try_recv(),
        };
        match next {
            Err(TryRecvError::Disconnected) => {
                self.overflow_marker(true).ok_or(TryRecvError::Disconnected)
            }
            other => other,
        }
    }
}

/// Resolve the `lt_alock` u16 (long-term airtime lock) sent to the RNode
/// firmware from the configured `airtime_limit_long` percentage and the TX
/// `frequency` (Hz).
///
/// An explicit `airtime_limit_long` always wins, including `0` (which the
/// firmware reads as "unlimited"): `Some(p) -> p * 100`. When it is absent and
/// the frequency falls in an EU 863-870 MHz sub-band, the ETSI duty-cycle cap
/// becomes the default (lawful-by-default, Codeberg #55): the fraction from
/// `etsi_eu868_duty_cycle` maps to `fraction * 10000`. Non-EU / out-of-band
/// frequencies with no explicit limit stay off (`None`).
///
/// An explicit value *more permissive* than the lawful default for the band —
/// including `0`, which is the airtime lock's "unlimited" and therefore the
/// most permissive value there is, not the least — is warned about and then
/// honoured, the same way [`leviculum_core::rnode::resolve_tx_power`] treats a
/// `txpower` over the derived e.r.p. cap. No radio configuration is refused
/// for a radio-regulatory reason; a silent override is the other half of that
/// policy failing, so the warning is at WARN and needs no debug filter.
#[cfg(feature = "serial")]
fn resolve_lt_alock(airtime_limit_long: Option<f64>, frequency: u32) -> Option<u16> {
    match airtime_limit_long {
        Some(p) => {
            let alock = (p * 100.0) as u16;
            if let Some(fraction) = leviculum_core::rnode::etsi_eu868_duty_cycle(frequency as u64) {
                let lawful = (fraction * 10000.0) as u16;
                if alock == 0 || alock > lawful {
                    tracing::warn!(
                        "airtime_limit_long {} exceeds the ETSI EU868 lawful default {:.1}% \
                         for {} Hz; honouring the explicit value",
                        if alock == 0 {
                            "0% (unlimited)".to_string()
                        } else {
                            format!("{:.2}%", p)
                        },
                        fraction * 100.0,
                        frequency,
                    );
                }
            }
            Some(alock)
        }
        None => leviculum_core::rnode::etsi_eu868_duty_cycle(frequency as u64).map(|fraction| {
            let alock = (fraction * 10000.0) as u16;
            tracing::info!(
                "RNode: no airtime_limit_long set; applying ETSI EU868 lawful default \
                 for {} Hz -> {:.1}% duty cycle (lt_alock={})",
                frequency,
                fraction * 100.0,
                alock,
            );
            alock
        }),
    }
}

/// The IFAC size an interface type falls back to when the config names no
/// `ifac_size`, mirroring each Python class's `DEFAULT_IFAC_SIZE`.
///
/// This is not a stylistic preference: the size fixes the length of the access
/// code on every packet, so two peers that disagree reject each other's frames
/// outright — a silent, un-diagnosable dead link rather than a degraded one
/// (Codeberg #293). The grouping is therefore pinned type-by-type against the
/// reference in `test_default_ifac_size_matches_python_reference`, not inferred
/// from the transport medium.
///
/// Byte-serial family (8): `AX25KISSInterface.py:70`, `KISSInterface.py:63`,
/// `PipeInterface.py:57`, `RNodeInterface.py:110`,
/// `RNodeMultiInterface.py:137`, `SerialInterface.py:53`.
/// Network family (16): `AutoInterface.py:50`, `I2PInterface.py:839`,
/// `TCPInterface.py:77` (client) and `:454` (server), `UDPInterface.py:42`.
/// `BackboneInterface` / `BackboneClientInterface` need no arm: `ini_config`
/// rewrites them to `TCPServerInterface` / `TCPClientInterface` before the
/// driver sees them, and upstream all four are 16 (`BackboneInterface.py:54`,
/// `:508`), so the rewrite cannot change the answer.
fn default_ifac_size(interface_type: &str) -> usize {
    match interface_type {
        "AX25KISSInterface"
        | "KISSInterface"
        | "PipeInterface"
        | "RNodeInterface"
        | "RNodeMultiInterface"
        | "SerialInterface" => leviculum_core::constants::IFAC_DEFAULT_SIZE_SERIAL,
        // BLEInterface: not an upstream RNS class; the reference plugin
        // pins the network-family value itself (`ble-reticulum@07d94130`
        // `BLEInterface.py`, `DEFAULT_IFAC_SIZE = 16`).
        "AutoInterface" | "BLEInterface" | "I2PInterface" | "TCPClientInterface"
        | "TCPServerInterface" | "UDPInterface" => {
            leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK
        }
        // Deliberate default, not a fall-through: an unrecognised type is one
        // we do not build (`interface_build::build` warns and self-manages), or
        // a future addition. 16 is the safer of the two — it matches every
        // network-family class upstream, and the byte-serial exception is a
        // closed, hand-maintained list. A new type landing here silently takes
        // 16; the pinning test is what forces it to be classified on purpose.
        _ => leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK,
    }
}

/// Build an IfacConfig from interface configuration, if IFAC params are present.
fn build_ifac_config(config: &InterfaceConfig) -> Option<leviculum_core::ifac::IfacConfig> {
    if config.networkname.is_none() && config.passphrase.is_none() {
        return None;
    }
    let size = config
        .ifac_size
        .unwrap_or_else(|| default_ifac_size(&config.interface_type));
    match leviculum_core::ifac::IfacConfig::new(
        config.networkname.as_deref(),
        config.passphrase.as_deref(),
        size,
    ) {
        Ok(ifac) => Some(ifac),
        Err(e) => {
            tracing::warn!("Failed to create IFAC config: {:?}", e);
            None
        }
    }
}

/// At startup, IFAC for leaf interfaces is registered by index in the config
/// loop, which never runs for a runtime attach — without this, a runtime
/// interface configured with IFAC keys would silently come up unauthenticated.
/// Carry the IFAC on the handle instead: the dynamic-registration branch
/// applies `info.ifac` exactly like a server-accepted child. Handles that
/// already carry one (I2P children) keep theirs.
fn apply_runtime_ifac(config: &InterfaceConfig, handles: &mut [InterfaceHandle]) {
    let Some(ifac) = build_ifac_config(config) else {
        return;
    };
    for handle in handles.iter_mut() {
        if handle.info.ifac.is_none() {
            handle.info.ifac = Some(ifac.clone());
        }
    }
}

/// Hearing-interface IFAC per discovered endpoint (Codeberg #151):
/// `discovery_hash` -> the [`IfacConfig`](leviculum_core::ifac::IfacConfig) of
/// the interface the endpoint's discovery announce was last heard on under
/// IFAC protection.
type HeardIfacMap =
    BTreeMap<[u8; leviculum_core::discovery::STAMP_SIZE], leviculum_core::ifac::IfacConfig>;

/// IFAC resolution for an auto-connected discovered endpoint (Codeberg #151).
enum AutoConnectIfac {
    /// No IFAC anywhere: connect unauthenticated (open-network behaviour).
    Open,
    /// Spawn the client under this IFAC (boxed: the variant is much larger
    /// than the others, clippy `large_enum_variant`).
    Protected(Box<leviculum_core::ifac::IfacConfig>),
    /// Do not connect at all (fail closed), for the named reason.
    Refused { reason: &'static str },
}

/// Resolve the IFAC an auto-connected discovered TCP client must carry
/// (Codeberg #151, fail closed):
///
/// 1. The discovery record advertises `ifac_netname`/`ifac_netkey` -> use them
///    (Python `InterfaceDiscovery.autoconnect` passes both to `_add_interface`,
///    which derives the key with the interface-default IFAC size — 16 for
///    Backbone/TCP).
/// 2. Otherwise inherit the IFAC of the interface the announce was heard on
///    (the parent-child rule of `AutoInterface.py:559-561`: what is found
///    through a protected interface is spoken to under the same protection).
/// 3. Neither resolves but this node has operator-configured IFAC -> refuse.
///    An operator who closed their network must not get an open link opened
///    beside it by an automatism.
/// 4. No IFAC anywhere -> connect open, like today.
fn resolve_autoconnect_ifac(
    rec_netname: Option<&str>,
    rec_netkey: Option<&str>,
    heard_on: Option<&leviculum_core::ifac::IfacConfig>,
    operator_ifac_present: bool,
) -> AutoConnectIfac {
    if rec_netname.is_some() || rec_netkey.is_some() {
        // Python publishes the pair together (discovery_publish_ifac), but a
        // single present field still identifies a protected endpoint, and
        // `_add_interface` derives from whichever is set.
        return match leviculum_core::ifac::IfacConfig::new(
            rec_netname,
            rec_netkey,
            leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK,
        ) {
            Ok(cfg) => AutoConnectIfac::Protected(Box::new(cfg)),
            // The record claims protection we cannot derive: never fall back
            // to an open connection to a peer that declared itself closed.
            Err(_) => AutoConnectIfac::Refused {
                reason: "the record advertises IFAC material we cannot derive a key from",
            },
        };
    }
    if let Some(parent) = heard_on {
        return AutoConnectIfac::Protected(Box::new(parent.clone()));
    }
    if operator_ifac_present {
        return AutoConnectIfac::Refused {
            reason: "this node runs IFAC, but the record advertises none and the announce \
                     was not heard on an IFAC-protected interface",
        };
    }
    AutoConnectIfac::Open
}

/// Build an [`AnnounceRateConfig`] from interface configuration, applying
/// Python's validation and coupling (Reticulum.py:798-821). Returns `None`
/// when no `announce_rate_*` key was set (an absent entry resolves identically
/// to an all-`None` config). Codeberg #67 Stage 2a: read + report only.
///
/// - `announce_rate_target` is kept only when > 0 (Python `> 0`).
/// - `announce_rate_penalty` / `announce_rate_grace` are kept when >= 0 (always
///   true for the `u32` parse, which already rejects negatives).
/// - When a target is set but penalty/grace are unset, they default to 0.
fn build_announce_rate_config(
    config: &InterfaceConfig,
) -> Option<leviculum_core::transport::AnnounceRateConfig> {
    let target = config.announce_rate_target.filter(|&t| t > 0);
    let mut penalty = config.announce_rate_penalty;
    let mut grace = config.announce_rate_grace;

    if config.announce_rate_target.is_none()
        && config.announce_rate_penalty.is_none()
        && config.announce_rate_grace.is_none()
    {
        return None;
    }

    // Coupling: a configured target defaults an unset penalty/grace to 0.
    if target.is_some() {
        penalty.get_or_insert(0);
        grace.get_or_insert(0);
    }

    Some(leviculum_core::transport::AnnounceRateConfig {
        target,
        penalty,
        grace,
    })
}

/// Resolve the configured `announce_cap` percentage to the whole per cent the
/// transport's announce throttler keeps (Codeberg #92, Reticulum.py:713-716).
/// Returns `None` when the key was absent.
///
/// The ini layer already dropped values outside Python's `0 < v <= 100` window,
/// so this only bridges the representation: Python holds the share as a float,
/// the core as whole per cent. A fractional value is rounded to nearest, and a
/// value that would round down to zero resolves to 1% — the smallest share the
/// cap can express — because 0 would mean "no announces at all", which is not
/// what a sub-1% cap asks for.
fn announce_cap_percent_from_config(config: &InterfaceConfig) -> Option<u32> {
    config
        .announce_cap
        .map(|cap| (cap.round().max(1.0) as u32).min(100))
}

/// The `peer=` field of an `[ANNOUNCE]` event: the first four bytes of
/// the identity, the same eight hex digits the BLE interface's own lines
/// and the firmware's `[ANNOUNCE]` line carry, so one capture can be
/// grepped for a peer across both.
fn peer_hex8(identity: &[u8; 16]) -> String {
    identity
        .iter()
        .take(4)
        .map(|b| format!("{b:02x}"))
        .collect()
}

/// How many peer identities `lnsd`'s peer-up announce gate remembers.
///
/// Thirty-two, against the firmware's eight: a daemon's BLE adapter is
/// not bounded by four SoftDevice links, and on a PC the table costs 768
/// bytes. Overflowing it costs one extra announce for the peer whose own
/// announce is furthest in the past, never a wrongly withheld one — see
/// [`PeerAnnounceLimiter`].
const PEER_ANNOUNCE_SLOTS: usize = 32;

/// Announce this daemon's destinations to a peer whose first link on a
/// multi-peer interface just came up (Codeberg #376).
///
/// The daemon owns no `lxmf.delivery` destination the way a board does —
/// its destinations are whatever was registered on it (the probe and
/// management destinations) plus the cached announces of its IPC
/// clients — so "announce ourselves" means exactly the set interface
/// recovery re-announces, addressed at the one peer instead of put on the
/// whole interface. The delivery hint is what keeps a neighbour on the
/// same adapter from receiving a copy it would forward, which is the
/// relayed-announce race #376 opened with.
///
/// `clock_ok` and `now_ms` are read from the core by the caller and
/// passed in rather than taken here, so the two gates this function obeys
/// — the clock rule and the fifteen-minute per-identity limit — are
/// exercisable without a fake clock. On a PC `has_plausible_wall_clock`
/// is true from the first instruction; the gate still exists because the
/// same policy runs on a board that boots without one.
fn peer_up_announce(
    core: &mut StdNodeCore,
    gate: &mut PeerAnnounceLimiter<PEER_ANNOUNCE_SLOTS>,
    iface: InterfaceId,
    peer: [u8; 16],
    now_ms: u64,
    clock_ok: bool,
) -> leviculum_core::transport::TickOutput {
    match gate.peer_up(peer, now_ms, clock_ok) {
        Decision::Announce => {
            let (sent, output) = core.announce_local_destinations_to_peer(iface, peer);
            if sent > 0 {
                tracing::info!(
                    event = "ANNOUNCE_TX",
                    reason = "peer-up",
                    peer = %peer_hex8(&peer),
                    iface = iface.0,
                    count = sent,
                );
            }
            output
        }
        Decision::Withheld(reason) => {
            tracing::debug!(
                event = "ANNOUNCE_WITHHELD",
                reason = reason.as_str(),
                peer = %peer_hex8(&peer),
                iface = iface.0,
            );
            leviculum_core::transport::TickOutput::default()
        }
    }
}

/// Apply one interface section's configuration to the core, keyed by its
/// interface index.
///
/// Called for every enabled section at start-up, and again when a section is
/// re-attached at runtime (Codeberg #416: a `bootstrap_only` interface that
/// was detached and is brought back). `handle_interface_down` deregisters all
/// of this — mode, kind, IFAC, announce-rate, tunnel hash, announce cap — so a
/// re-attach that skipped it would bring the interface back stripped of
/// everything the operator configured.
///
/// `TCPServerInterface` sections are skipped: the listener never registers as
/// an interface, only its accepted connections do, and they inherit their
/// configuration through `InterfaceInfo` under dynamic ids.
/// The tunnel interface hash of the configured TCP client at `idx`: the hash
/// of the driver's internal name `tcp_client_<idx>`, never of the display
/// name, so naming the interface as the reference does
/// (`TCPInterface[<name>/<host>:<port>]`) leaves every tunnel id derived from
/// it unchanged. Takes the index alone so nothing else can move it.
fn tcp_client_tunnel_hash(idx: usize) -> [u8; 32] {
    leviculum_core::crypto::full_hash(format!("tcp_client_{idx}").as_bytes())
}

/// +ciris (#109): the same for the WebSocket client at `idx`.
#[cfg(feature = "websocket")]
fn ws_client_tunnel_hash(idx: usize) -> [u8; 32] {
    leviculum_core::crypto::full_hash(format!("ws_client_{idx}").as_bytes())
}

fn register_interface_config(core: &mut StdNodeCore, idx: usize, iface_config: &InterfaceConfig) {
    if iface_config.interface_type == "TCPServerInterface" {
        return; // IFAC passed to spawn_tcp_server in initialize_interfaces
    }
    // Tunnel-capable interfaces (Codeberg #64 initiator side): a
    // static TCP client registers a stable, peer-opaque interface
    // hash so it can initiate the synthesize handshake on connect and
    // reconnect. The hash is derived from the interface's stable name
    // (mirrors Python `interface.get_hash() = full_hash(str(self))`);
    // it only needs to stay constant across the interface's
    // reconnects so the derived tunnel id is stable. The medium
    // decision ("a non-KISS TCP client wants a tunnel") lives here in
    // the driver; transport treats the hash as opaque bytes.
    if iface_config.interface_type == "TCPClientInterface" {
        core.register_tunnel_interface(idx, tcp_client_tunnel_hash(idx));
    }
    #[cfg(feature = "websocket")]
    if iface_config.interface_type == interface_build::websocket::WS_CLIENT_TYPE {
        core.register_tunnel_interface(idx, ws_client_tunnel_hash(idx));
    }
    if let Some(ifac) = build_ifac_config(iface_config) {
        core.set_ifac_config(idx, ifac);
        tracing::info!(
            "IFAC enabled on interface {} (size={})",
            idx,
            iface_config
                .ifac_size
                .unwrap_or(leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK)
        );
    }
    // Announce-rate config (Codeberg #92): drives both status
    // reporting and per-destination rebroadcast rate limiting
    // (enforced per receiving interface in transport).
    if let Some(ar) = build_announce_rate_config(iface_config) {
        core.set_announce_rate_config(idx, ar);
    }
    apply_bitrate_and_announce_cap(core, idx, iface_config);
    // Transport medium, resolved from the configured interface type so
    // status can group by transport rather than by the peer-label name.
    core.set_interface_kind(idx, kind_from_interface_type(&iface_config.interface_type));
    // Interface propagation mode (Codeberg #91). Resolve the config
    // string to an InterfaceMode and hand it to transport, which
    // owns the per-interface mode map and applies the propagation
    // rules. An unrecognised value logs and keeps the Full default,
    // matching Python (which leaves the mode unchanged on an
    // unknown string).
    // leviculum#51: declared transit policy (CIRIS fork).
    if let Some(transit) = iface_config.transit {
        core.set_interface_transit(idx, transit);
        if !transit {
            tracing::info!("Interface {} declared no-transit (leaf only)", idx);
        }
    }
    if let Some(mode_str) = iface_config.mode.as_deref() {
        match leviculum_core::traits::InterfaceMode::from_config_str(mode_str) {
            Some(mode) => {
                core.set_interface_mode(idx, mode);
                if mode != leviculum_core::traits::InterfaceMode::Full {
                    tracing::info!("Interface {} mode: {}", idx, mode);
                }
            }
            None => {
                tracing::warn!("Interface {}: unknown mode '{}', using Full", idx, mode_str);
            }
        }
    }
    // Ingress control (Codeberg #8). The interface's medium decides
    // the default (point-to-point off, shared/broadcast on); an
    // explicit config value overrides it. The driver (media-aware)
    // resolves the flag and hands it to transport, which owns the
    // per-interface map and stays interface-type agnostic.
    let ingress_on = iface_config.resolve_ingress_control();
    core.set_interface_ingress_control(idx, ingress_on);
    if !ingress_on {
        tracing::info!("Interface {} ingress control: off", idx);
    }
    // Egress control (Codeberg #172). Off unless the operator sets
    // `egress_control`, matching the reference default
    // (`Interface.EGRESS_CONTROL = False`). No medium-class default
    // here: the reference has none either, and switching it on by
    // guess would silently drop path requests.
    let egress_on = iface_config
        .egress_control
        .unwrap_or(core.transport_config().default_egress_control);
    core.set_interface_egress_control(idx, egress_on);
    if egress_on {
        tracing::info!("Interface {} egress control: on", idx);
    }
}

/// Hand an interface's configured bitrate and announce cap to the core.
///
/// Split out of the interface-registration loop because the ordering is a
/// contract, not a formatting choice, and a contract with no test is a comment:
/// `register_interface_bitrate` (re)creates the cap entry at the registration
/// default, so a cap applied before it is silently discarded — the shape of the
/// Codeberg #92 bug this fixed.
///
/// - `bitrate` (Codeberg #93): a key that cleared `MINIMUM_BITRATE` overrides
///   the medium default and feeds announce bandwidth capping / timing, where
///   Python applies `configured_bitrate` (Reticulum.py:887, Transport.py:1257).
///   Media-agnostic: transport only sees bits per second. Since #404 it is an
///   override and no longer the only source: an interface that knows what an
///   announce costs on its carrier (`InterfaceInfo::announce_cap_bitrate`) has
///   already registered its own value in the handle loop, and this call
///   replaces it when the operator wrote a `bitrate` line. A config without
///   one is capped exactly like a config with one, which is what Python's
///   unconditional `self.bitrate` gives an RNode neighbour.
/// - `announce_cap` (Codeberg #92, Reticulum.py:713-716, 774): the setter
///   reports `false` when the interface has no cap entry at all — with no
///   configured bitrate there is nothing to take a share of, so say that rather
///   than dropping the key silently.
fn apply_bitrate_and_announce_cap(core: &mut StdNodeCore, idx: usize, config: &InterfaceConfig) {
    if let Some(bitrate) = config.bitrate {
        let bps = bitrate.min(u32::MAX as u64) as u32;
        core.register_interface_bitrate(idx, bps);
        tracing::info!("Interface {} configured bitrate: {} bps", idx, bps);
    }
    if let Some(cap_percent) = announce_cap_percent_from_config(config) {
        if core.set_interface_announce_cap(idx, cap_percent) {
            tracing::info!("Interface {} announce cap: {}%", idx, cap_percent);
        } else {
            tracing::warn!(
                "Interface {} announce_cap ignored: the key needs a \
                 configured bitrate to take a share of",
                idx
            );
        }
    }
}

/// Re-establish every detached `bootstrap_only` section (Codeberg #416,
/// Python `Discovery.py:559-563` re-synthesising from `bootstrap_configs`).
///
/// Each section is rebuilt through the same constructor start-up uses, under
/// its original config index, so it comes back with the same interface id and
/// the same name. The core-side configuration `handle_interface_down` removed
/// is re-applied where the handle is registered (see the `new_interface_rx`
/// arm), which is after the inherited `InterfaceInfo` values land — the
/// announce-cap entry is reset by `register_interface_bitrate`, so the config
/// has to have the last word.
#[allow(clippy::too_many_arguments)]
fn reattach_bootstrap_interfaces(
    bootstrap: &mut BootstrapWiring,
    next_id: &Arc<AtomicUsize>,
    new_iface_tx: &mpsc::Sender<InterfaceHandle>,
    reconnect_tx: &mpsc::Sender<InterfaceId>,
    corrupt_every: Option<u64>,
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    guard: &Arc<crate::interfaces::guard::Guard>,
    inventory: &crate::interfaces::inventory::SharedInventory,
    transport_enabled: bool,
    default_announce_rate: &leviculum_core::transport::AnnounceRateConfig,
) {
    let BootstrapWiring {
        ifaces,
        tunnel_notify_tx,
        peer_event_tx,
        storage_path,
        identity_hash,
        auto_peer_count,
        host_resolver,
        goodbyes,
    } = bootstrap;
    let ctx = interface_build::InterfaceBuildCtx {
        next_id,
        new_iface_tx,
        reconnect_tx,
        tunnel_notify_tx,
        peer_event_tx,
        corrupt_every,
        storage_path: storage_path.clone(),
        outbound_socket_hook,
        host_resolver: host_resolver.clone(),
        inventory: Arc::clone(inventory),
        transport_enabled,
        default_announce_rate: default_announce_rate.clone(),
        identity_hash: *identity_hash,
        goodbyes: goodbyes.clone(),
        guard: Arc::clone(guard),
    };
    for b in ifaces.iter_mut() {
        if !b.ids.is_empty() {
            continue;
        }
        match interface_build::build_interface(b.idx, &b.config, &ctx, auto_peer_count) {
            Ok(interface_build::Built::Handles(mut handles)) => {
                apply_runtime_ifac(&b.config, &mut handles);
                for handle in handles {
                    let id = handle.info.id;
                    if new_iface_tx.try_send(handle).is_err() {
                        tracing::warn!(
                            "could not re-attach bootstrap-only interface '{}': the event \
                             loop is not accepting interfaces",
                            b.config.name,
                        );
                        break;
                    }
                    b.ids.push(id);
                }
                if !b.ids.is_empty() {
                    tracing::info!(
                        "discovery: no auto-discovered interface is connected, \
                         re-establishing bootstrap-only interface '{}'",
                        b.config.name,
                    );
                }
            }
            // Filtered out when the wiring was built: a type that registers no
            // interface of its own was never detachable in the first place.
            Ok(interface_build::Built::SelfManaged) => {}
            Err(e) => {
                tracing::warn!(
                    "could not re-attach bootstrap-only interface '{}': {}",
                    b.config.name,
                    e,
                );
            }
        }
    }
}

/// Channels consumed by the event loop.
struct EventLoopChannels {
    /// Split control/data application event sink. `None` when the node was
    /// built with `without_events()`; in that case `dispatch_output` skips
    /// event-forwarding and `output.events` falls out of scope, exactly
    /// like the `leviculum-nrf` daemon binaries.
    event_sink: Option<EventSink>,
    action_dispatch_rx: mpsc::Receiver<TickOutput>,
    new_interface_rx: mpsc::Receiver<InterfaceHandle>,
    reconnect_rx: mpsc::Receiver<InterfaceId>,
    /// Loss of the shared instance this node is a client of. The local client
    /// fires its id here on every disconnect; the loop drops the routing state
    /// cached against the interface, which stays registered across the outage.
    shared_instance_down_rx: mpsc::Receiver<InterfaceId>,
    /// Tunnel-synthesize initiation signal (Codeberg #64). A tunnel-capable TCP
    /// client fires its id here on every connect; the loop initiates the
    /// synthesize handshake toward the peer.
    tunnel_notify_rx: mpsc::Receiver<InterfaceId>,
    /// Runtime interface-removal requests. An id fired here is torn down through
    /// the same path as a channel-close disconnect (see [`recv_any`]).
    remove_iface_rx: mpsc::Receiver<InterfaceId>,
    /// Per-peer transition reports from multi-peer interfaces (Codeberg
    /// #365): `Lost` when a peer's last link on that broadcast domain died
    /// (the loop culls the paths via that peer — the per-peer analog of
    /// the `Disconnected` cleanup), `Up` when a peer's first link came up
    /// (the loop counts it into the core's peer mirror and runs the
    /// opt-in peer-up pull). Currently fed by the BLE
    /// interface only; see [`crate::interfaces::PeerEvent`] for why both
    /// share one ordered channel.
    peer_event_rx: mpsc::Receiver<(InterfaceId, crate::interfaces::PeerEvent)>,
    shutdown: watch::Receiver<lifecycle::StopSignal>,
    /// The gate every [`dispatch_committed`] holds across its commit and
    /// enqueue (order 1656). Branch 5 holds it from its drain of
    /// `action_dispatch_rx` through the new interface's interface-up, so no
    /// commit lands between the two. See [`ActionTx`].
    commit_gate: Arc<Mutex<()>>,
}

/// Runtime auto-connect wiring handed to the event loop (Codeberg #32).
///
/// Bundles the interface-id allocator and registration channels the loop's
/// auto-connect poll uses to spawn discovered TCP endpoints at runtime, so a
/// discovered [`AutoConnectManager`](crate::autoconnect::AutoConnectManager)
/// registers interfaces through the exact same path as the static and
/// hot-plug interfaces.
struct AutoConnectWiring {
    /// Auto-connect cap; `0` leaves the feature disabled.
    max: usize,
    new_iface_tx: mpsc::Sender<InterfaceHandle>,
    reconnect_tx: mpsc::Sender<InterfaceId>,
    next_id: Arc<AtomicUsize>,
    corrupt_every: Option<u64>,
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    liveness: TcpLiveness,
    /// `bootstrap_only` sections, if any (Codeberg #416). `None` when the
    /// config has none, which is the usual case.
    bootstrap: Option<BootstrapWiring>,
    /// The node's, for a re-attached server, a direct path and the facilitator
    /// (+ciris, leviculum#48).
    guard: Arc<crate::interfaces::guard::Guard>,
}

/// Runtime lifecycle of the `bootstrap_only` interfaces (Codeberg #416).
///
/// A bootstrap-only interface exists to join the network, not to carry it:
/// Python detaches every one of them once the online auto-discovered count
/// reaches `autoconnect_discovered_interfaces`, and re-creates them from the
/// saved configs when that count falls back to zero
/// (`Reticulum.py:824-825`, `Discovery.py:553-563`).
///
/// Re-attaching goes through the same constructor start-up uses, under the
/// section's ORIGINAL interface index. That index is not cosmetic: the core
/// keys mode, kind, IFAC, announce-rate and the tunnel hash by it, the TCP
/// client derives its name from it, and `handle_interface_down` deregisters
/// all of that on detach. Reusing the index — and re-running
/// [`register_interface_config`] — is what makes the returning interface the
/// same interface rather than a stripped-down namesake.
struct BootstrapWiring {
    ifaces: Vec<BootstrapIface>,
    tunnel_notify_tx: mpsc::Sender<InterfaceId>,
    peer_event_tx: mpsc::Sender<(InterfaceId, crate::interfaces::PeerEvent)>,
    storage_path: Option<PathBuf>,
    identity_hash: [u8; 16],
    auto_peer_count: AutoPeerCount,
    /// The node's TCP target resolver, so a re-attached client resolves the
    /// way it did at start.
    host_resolver: Option<crate::resolver::HostResolver>,
    /// The node's goodbye count, for a re-attached radio (1567).
    goodbyes: crate::interfaces::RadioGoodbyes,
}

/// One `bootstrap_only` section under management.
struct BootstrapIface {
    /// Config index, which is also the interface id its leaf handle takes.
    idx: usize,
    config: InterfaceConfig,
    /// Live interface ids; empty while the section is detached.
    ids: Vec<InterfaceId>,
}

/// One periodic self-advertise job (Codeberg #107): a discoverable interface's
/// pre-stamped discovery announce `app_data` and its cadence. The `app_data` is
/// built once at start (PoW stamp + optional network-identity encryption via
/// [`build_announce_app_data`](leviculum_core::discovery::build_announce_app_data))
/// so the announcer arm never runs a proof-of-work stamp on the event loop.
struct DiscoveryAnnounceJob {
    /// The `flags + msgpack(info) + stamp` payload, or the slot it arrives in.
    payload: JobPayload,
    /// Minimum spacing between this interface's announces.
    interval: Duration,
    /// When this interface last self-advertised; `None` until the first emit.
    last_announce: Option<tokio::time::Instant>,
    /// Interface name, for the announce log line.
    label: String,
}

/// A self-advertise job's payload.
///
/// A connectable I2P interface publishes its b32 as `reachable_on`
/// (Discovery.py:143), and a node without a stored key learns that address
/// only from its first `SESSION CREATE`, seconds to minutes after start, or
/// never while no router answers. Its job therefore waits: it is not due
/// until a task that watches the endpoint has stamped the payload with the
/// address, off the event loop. It does not announce without the address,
/// because an I2P announce without `reachable_on` is one the reference's
/// receivers refuse (`unpacked[REACHABLE_ON]`, Discovery.py:297, raises), and
/// the next chance would be one announce interval (6 h by default) later.
enum JobPayload {
    /// Stamped and ready to announce.
    Ready(Vec<u8>),
    /// Filled once the interface knows the value it publishes.
    Awaiting(Arc<std::sync::OnceLock<Vec<u8>>>),
}

impl DiscoveryAnnounceJob {
    /// The payload, once there is one.
    fn ready_app_data(&mut self) -> Option<&[u8]> {
        if let JobPayload::Awaiting(slot) = &self.payload {
            if let Some(data) = slot.get() {
                self.payload = JobPayload::Ready(data.clone());
            }
        }
        match &self.payload {
            JobPayload::Ready(data) => Some(data),
            JobPayload::Awaiting(_) => None,
        }
    }
}

/// Stamp one discovery announce payload, encrypted for the network identity
/// when the interface asks for it. `None` when the descriptor lacks a field
/// its type needs, or encryption was asked for without a network identity.
fn stamp_discovery_app_data(
    desc: &leviculum_core::discovery::InterfaceDescriptor,
    transport_id: &[u8; TRUNCATED_HASHBYTES],
    transport_enabled: bool,
    encrypt: bool,
    network_identity: Option<&leviculum_core::Identity>,
) -> Option<Vec<u8>> {
    let mut rng = rand_core::OsRng;
    if encrypt {
        match network_identity {
            Some(id) => leviculum_core::discovery::build_announce_app_data_encrypted(
                desc,
                transport_id,
                transport_enabled,
                id,
                &mut rng,
            ),
            None => {
                tracing::error!(
                    "discovery: interface {:?} requests discovery_encrypt but no \
                     network_identity is configured, skipping",
                    desc.name
                );
                None
            }
        }
    } else {
        leviculum_core::discovery::build_announce_app_data(
            desc,
            transport_id,
            transport_enabled,
            &mut rng,
        )
    }
}

/// Stamp a connectable I2P interface's discovery payload once its endpoint
/// knows its b32, off the event loop, into the slot the job reads (see
/// `JobPayload`). The b32 goes out bare, without `.b32.i2p`, as the reference
/// sends `interface.b32` (Discovery.py:143-144).
fn spawn_i2p_discovery_stamp(
    endpoint: Arc<crate::interfaces::inventory::I2pEndpoint>,
    mut desc: leviculum_core::discovery::InterfaceDescriptor,
    transport_id: [u8; TRUNCATED_HASHBYTES],
    transport_enabled: bool,
    encrypt: bool,
    network_identity: Option<Arc<leviculum_core::Identity>>,
    label: String,
) -> Arc<std::sync::OnceLock<Vec<u8>>> {
    let slot = Arc::new(std::sync::OnceLock::new());
    let fill = Arc::clone(&slot);
    let mut b32_rx = endpoint.watch_b32();
    tokio::spawn(async move {
        let b32 = match b32_rx.wait_for(Option::is_some).await {
            Ok(b32) => b32.clone(),
            Err(_) => return,
        };
        let Some(b32) = b32 else { return };
        tracing::info!(
            "discovery: I2P interface \"{}\" reachable on {}.b32.i2p, its discovery announce carries it",
            label,
            b32
        );
        desc.reachable_on = Some(b32);
        let stamped = tokio::task::spawn_blocking(move || {
            stamp_discovery_app_data(
                &desc,
                &transport_id,
                transport_enabled,
                encrypt,
                network_identity.as_deref(),
            )
        })
        .await;
        match stamped {
            Ok(Some(app_data)) => {
                let _ = fill.set(app_data);
            }
            Ok(None) => tracing::warn!(
                "discovery: could not build announce data for I2P interface \"{}\", skipping",
                label
            ),
            Err(e) => tracing::warn!(
                "discovery: stamping the announce for I2P interface \"{}\" failed: {}",
                label,
                e
            ),
        }
    });
    slot
}

/// Producer-side discovery wiring (Codeberg #107): the registered discovery
/// destination and one announce job per discoverable interface, driven on the
/// `job_interval` cadence. `None` when no interface is `discoverable`.
struct DiscoveryAnnounceWiring {
    /// The `rnstransport.discovery.interface` destination, keyed by the network
    /// identity (encrypted network) or the node identity (plaintext).
    dest_hash: leviculum_core::DestinationHash,
    /// Announcer job interval (Python `InterfaceAnnouncer.JOB_INTERVAL`).
    job_interval: Duration,
    /// One job per discoverable interface, most-overdue picked each tick.
    jobs: Vec<DiscoveryAnnounceJob>,
}

/// Event received from any interface
enum RecvEvent {
    /// A complete packet from an interface
    Packet(InterfaceId, IncomingPacket),
    /// An interface disconnected: its incoming channel closed, or the
    /// operator removed it.
    Disconnected(InterfaceId, TeardownCause),
}

/// Why the event loop tears an interface down (931, Codeberg #468).
///
/// Every site that calls into the core's interface teardown names one of
/// these, and [`TeardownCause::class`] is the one place that maps it to the
/// core's [`Teardown`]. A `Final` teardown closes the node's own links on the
/// interface at once; a `Transient` one keeps them for an interface that may
/// return under the same index. When a site cannot be sure, it is
/// `Transient`: a wrong `Transient` costs a link that lingers to its stale
/// timeout (the behaviour before 931), a wrong `Final` closes a link that
/// would have carried on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum TeardownCause {
    /// The interface's incoming channel closed (`recv_any`). Interfaces that
    /// re-dial keep their channel across the gap (the reconnecting TCP
    /// client, `interfaces/tcp.rs::tcp_client_reconnect_task`), so a close
    /// is an interface task that ended: an accepted TCP connection whose
    /// socket closed, a client out of reconnect tries, a serial, BLE or
    /// RNode task that gave up. The handle does not say which, and a serial
    /// or RNode section can come back under its section index, so this one
    /// stays `Transient` out of doubt.
    ChannelClosed,
    /// [`ReticulumNode::remove_interface`]: the operator detached it.
    OperatorRemoved,
    /// The auto-connect manager retired a discovered peer (its record
    /// expired, or it stayed offline past the detach threshold). A
    /// re-discovered endpoint is spawned under a fresh id from `next_id`.
    AutoconnectRetired,
    /// A `bootstrap_only` interface detached once enough discovered
    /// interfaces are online (Codeberg #416). `reattach_bootstrap_interfaces`
    /// brings it back under its ORIGINAL index when they are gone.
    BootstrapDetached,
}

impl TeardownCause {
    /// The teardown class of this cause, the table 931 asks for:
    ///
    /// | cause                | class       | why                                     |
    /// |----------------------|-------------|-----------------------------------------|
    /// | `ChannelClosed`      | `Transient` | cannot tell a final close from one that returns |
    /// | `OperatorRemoved`    | `Final`     | the operator took it away               |
    /// | `AutoconnectRetired` | `Final`     | a return draws a fresh index            |
    /// | `BootstrapDetached`  | `Transient` | re-attached under the same index        |
    fn class(self) -> Teardown {
        match self {
            TeardownCause::ChannelClosed => Teardown::Transient,
            TeardownCause::OperatorRemoved => Teardown::Final,
            TeardownCause::AutoconnectRetired => Teardown::Final,
            TeardownCause::BootstrapDetached => Teardown::Transient,
        }
    }

    /// The word the driver's teardown log lines carry.
    fn label(self) -> &'static str {
        match self {
            TeardownCause::ChannelClosed => "channel-closed",
            TeardownCause::OperatorRemoved => "removed",
            TeardownCause::AutoconnectRetired => "auto-connected",
            TeardownCause::BootstrapDetached => "bootstrap-only",
        }
    }
}

/// Reason a `wait_for_interface_ready` call did not return `Ok(())`.
///
/// Returned by [`ReticulumNode::wait_for_interface_ready`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum InterfaceReadyError {
    /// The interface index did not match any registered interface.
    Unknown { idx: usize },
    /// The readiness deadline elapsed before the interface signalled
    /// ready.
    TimedOut { idx: usize },
    /// `start()` has not been called yet, so no interfaces are
    /// registered.
    NotStarted,
}

impl std::fmt::Display for InterfaceReadyError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            InterfaceReadyError::Unknown { idx } => write!(f, "unknown interface index {idx}"),
            InterfaceReadyError::TimedOut { idx } => {
                write!(f, "interface {idx} did not become ready in time")
            }
            InterfaceReadyError::NotStarted => write!(f, "node not started"),
        }
    }
}

impl std::error::Error for InterfaceReadyError {}

/// Per-interface readiness state reported by
/// [`ReticulumNode::wait_for_interfaces_ready`].
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReadyState {
    /// The interface did not signal ready before the shared deadline.
    TimedOut,
    /// `start()` had not been called when the wait began.
    NotStarted,
}

/// Read-only snapshot of one interface, for diagnostics. Joins the core's name
/// and online status with the byte counters from the I/O tasks.
#[derive(Debug, Clone)]
pub struct InterfaceStatusSnapshot {
    /// The interface id assigned by the node — the same id a runtime handle
    /// reports (see
    /// [`RNodeChannelHandle::id`](crate::interfaces::rnode::RNodeChannelHandle::id)),
    /// so a caller can pair its own handle up with the snapshot instead of
    /// matching on the name.
    pub interface_id: leviculum_core::transport::InterfaceId,
    /// Human-readable interface name.
    pub name: String,
    /// Whether this is a local IPC client interface (shared-instance client).
    pub is_local_client: bool,
    /// Whether the interface is currently online.
    pub online: bool,
    /// Bytes received on this interface.
    pub rx_bytes: u64,
    /// Bytes transmitted on this interface.
    pub tx_bytes: u64,
    /// Ingress-limited announces currently held for later release on this
    /// interface (Codeberg #87; Python len(Interface.held_announces)).
    pub held_announces: usize,
    /// Whether the announce ingress burst limiter is currently active (Codeberg
    /// #87; Python ic_burst_active).
    pub burst_active: bool,
    /// Whether this peer's outbound circuit is open — new directed traffic is
    /// being shed before masking (leviculum#66). Proofs still go out.
    pub circuit_open: bool,
    /// Packets shed by that circuit since the node started. Per-interface on
    /// purpose: a saturated peer is a property of one peer, and a node-wide
    /// total cannot say which one.
    pub shed_packets: u64,
    /// Effective configured bitrate in bits per second (Codeberg #93), or `None`
    /// when the interface has no configured bitrate and reporting falls back to
    /// the medium default guess.
    pub configured_bitrate: Option<u32>,
    /// Transport medium the interface runs over (TCP, UDP, I2P, LoRa, …), so a
    /// status consumer can group by transport rather than by the peer-label name.
    pub kind: leviculum_core::traits::InterfaceKind,
    /// Packets that whoever connected here sent and this node did not take: more
    /// than [`PeerLimits`](crate::PeerLimits) allow, or none at all (+ciris,
    /// leviculum#48).
    pub refused_packets: u64,
}

/// Aggregated AutoInterface peer count across every configured section.
///
/// Each `[[AutoInterface]]` section spawns its own orchestrator (its own
/// `group_id`, multicast address and ports), and each publishes its live peer
/// count over a `watch` channel. This holds one receiver per section and sums
/// them on demand, so `peers` in `rnstatus` reflects all discovery domains
/// rather than only the last section to be initialised. The receiver list is
/// shared behind an `Arc<Mutex>` so a clone handed to the RPC server also sees
/// sections added at runtime.
#[derive(Clone, Default)]
pub(crate) struct AutoPeerCount {
    receivers: Arc<Mutex<Vec<watch::Receiver<usize>>>>,
}

impl AutoPeerCount {
    /// Register another section's peer-count receiver.
    fn push(&self, rx: watch::Receiver<usize>) {
        self.receivers.lock_recover().push(rx);
    }

    /// Sum the current peer count across all AutoInterface sections.
    pub(crate) fn total(&self) -> usize {
        self.receivers
            .lock_recover()
            .iter()
            .map(|rx| *rx.borrow())
            .sum()
    }
}

/// Reject configs where two `[[AutoInterface]]` sections share a unicast
/// discovery port or a data port (Codeberg #7).
///
/// Distinct `group_id`s already isolate multicast discovery (distinct multicast
/// addresses), so N sections can coexist as separate discovery domains. But the
/// unicast discovery socket (`discovery_port + 1`) and the data socket bind the
/// NIC's link-local address, not the multicast address; two sections reusing
/// either port bind the same `(link-local, port)` with `SO_REUSEPORT`, and the
/// kernel then load-balances incoming unicast/data datagrams between the two
/// orchestrators, silently splitting traffic. Fail fast with a clear message
/// instead. Disabled sections are ignored.
fn validate_auto_interface_ports(interfaces: &[InterfaceConfig]) -> Result<(), Error> {
    use crate::interfaces::auto_interface::{
        unicast_discovery_port, DEFAULT_DATA_PORT, DEFAULT_DISCOVERY_PORT,
    };

    let mut seen_discovery: std::collections::HashSet<u16> = std::collections::HashSet::new();
    let mut seen_data: std::collections::HashSet<u16> = std::collections::HashSet::new();

    for config in interfaces
        .iter()
        .filter(|c| c.enabled && c.interface_type == "AutoInterface")
    {
        let discovery_port = config.discovery_port.unwrap_or(DEFAULT_DISCOVERY_PORT);
        let data_port = config.data_port.unwrap_or(DEFAULT_DATA_PORT);

        if !seen_discovery.insert(discovery_port) {
            return Err(Error::Config(format!(
                "AutoInterface: discovery_port {} is used by more than one AutoInterface \
                 section; each section needs a distinct discovery_port (its unicast port {} \
                 would otherwise be split between sections by SO_REUSEPORT)",
                discovery_port,
                unicast_discovery_port(discovery_port),
            )));
        }
        if !seen_data.insert(data_port) {
            return Err(Error::Config(format!(
                "AutoInterface: data_port {} is used by more than one AutoInterface section; \
                 each section needs a distinct data_port (it would otherwise be split between \
                 sections by SO_REUSEPORT)",
                data_port,
            )));
        }
    }

    Ok(())
}

/// High-level async Reticulum node
///
/// `ReticulumNode` provides an async API for interacting with the Reticulum
/// network. It manages the internal event loop and provides methods for sending
/// data, establishing links, and handling incoming messages.
pub struct ReticulumNode {
    /// Handle to the core node
    inner: Arc<Mutex<StdNodeCore>>,
    /// Interface configurations
    interfaces: Vec<InterfaceConfig>,
    #[cfg(feature = "serial")]
    /// Channel-backed RNode interfaces (host-supplied byte channels), spawned
    /// alongside the file-config interfaces in `initialize_interfaces`.
    rnode_channels: Vec<crate::interfaces::rnode::RNodeChannelConfig>,
    /// Control-plane event sender, cloned into the runner's `EventSink`.
    /// `None` when built with `without_events()` (daemon-mode); the loop
    /// then never forwards `NodeEvent`s. Kept here so the channel stays open.
    control_tx: Option<mpsc::Sender<NodeEvent>>,
    /// Data-plane event sender, cloned into the runner's `EventSink`.
    data_tx: Option<mpsc::Sender<NodeEvent>>,
    /// Capacity of the control channel, needed to build the runner's
    /// `EventSink` (used for the overflow warn log).
    control_channel_capacity: usize,
    /// Counter of dropped control events, shared between the runner's
    /// `EventSink` (which counts) and the `EventReceiver` (which reports).
    /// Kept here so `start()` can hand the runner a clone (Codeberg #419).
    control_dropped: Arc<Counter64>,
    /// Cumulative plane drop counters, shared with the runner's `EventSink`
    /// so [`plane_stats`](Self::plane_stats) can report them (leviculum#60).
    plane_counters: Arc<PlaneCounters>,
    /// Who may connect to a server, and what they may send (+ciris,
    /// leviculum#48).
    guard: Arc<crate::interfaces::guard::Guard>,
    /// The node's egress scheduler (+ciris, `crate::egress`), shared by every
    /// interface handle the run registers.
    pub(crate) egress: Arc<crate::egress::EgressScheduler>,
    /// Per-transfer ceiling for multi-segment resource assembly
    /// (leviculum#62).
    pub(crate) max_assembled_resource_size: usize,
    pub(crate) metrics_baseline: Mutex<crate::telemetry::CounterBaseline>, // leviculum#77
    /// Direct-link upgrade settings (+ciris, leviculum#70).
    pub(crate) direct_link: crate::direct_link::DirectLinkSettings,
    /// +ciris (leviculum#99, #100): the host's direct-link keepalive, and the
    /// servers probed beside the facilitator for the NAT type.
    pub(crate) direct_link_extras: crate::direct_link::DirectLinkExtras,
    /// +ciris (gap 1): punch port mapping's counters, shared with each
    /// run's direct-link runtime; kept across runs.
    pub(crate) punch_port_map: Arc<crate::port_mapping::session::Counters>,
    /// +ciris: whether punch port mapping is on, the settings' word at build
    /// and the host's since
    /// ([`set_punch_port_mapping`](ReticulumNode::set_punch_port_mapping)).
    pub(crate) punch_switch: Arc<crate::port_mapping::session::Switch>,
    /// +ciris: the facilitators in force.
    pub(crate) facilitators: Arc<crate::direct_link::Facilitators>,
    /// Merged event receiver for consuming events. `None` either because the
    /// node was built with `without_events()`, or because
    /// `take_event_receiver()` already handed it out.
    event_rx: Option<EventReceiver>,
    /// What a run owns (shutdown signal, event-loop task, runtime, commit
    /// channel, per-run senders, traffic counter), behind one lock so start
    /// and stop work through `&self` (leviculum#90). See `lifecycle.rs`.
    run: Mutex<lifecycle::RunState>,
    /// The owner's path self-repair beat on a shared-instance client
    /// ([`run_path_self_repair`]), in milliseconds. The reviewer decision's
    /// default is 30 s; tests shorten it.
    path_self_repair_beat_ms: u64,
    /// Fault injection: corrupt ~1 byte per N bytes on TCP write
    corrupt_every: Option<u64>,
    /// Outbound-socket hook applied to each TCP client's connect socket.
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    /// +ciris: the options of each TCP connection that no config names.
    tcp_liveness: TcpLiveness,
    /// Resolver for TCP client target names; `None` is the system resolver.
    host_resolver: Option<crate::resolver::HostResolver>,
    /// Interval between periodic storage flushes (seconds).
    /// Crash protection only, normal shutdown calls flush() via signal handler.
    /// Lost data from a crash is recovered via fresh announces.
    flush_interval_secs: u64,
    /// leviculum#52 — IFAC membership-key rotation state shared with the
    /// event loop.
    ifac_rotation: IfacRotation,
    /// Aggregated peer count across all AutoInterface sections (if any
    /// configured). Empty when no AutoInterface is present.
    auto_peer_count: AutoPeerCount,
    /// Shared instance name (if enabled). When Some, the daemon listens on
    /// abstract Unix socket `\0rns/{name}` for local IPC clients.
    share_instance_name: Option<String>,
    /// Shared instance to connect to as client. When Some, the node connects
    /// to abstract Unix socket `\0rns/{name}` instead of starting its own
    /// interfaces from config.
    connect_instance_name: Option<String>,
    /// The config's shared-instance `rpc_key`, keying this node's RPC
    /// listener when it shares an instance and its queries when it is a
    /// client of one; `None` keys both with the identity-derived default.
    rpc_key: Option<Vec<u8>>,
    /// Where both shared-instance channels live, served or dialled: the
    /// abstract socket by default, TCP loopback under
    /// `shared_instance_type = tcp`.
    shared_instance_transport: crate::interfaces::SharedInstanceTransport,
    /// Time when the node was created (for RPC uptime reporting).
    start_time: std::time::Instant,
    /// Shared interface I/O counters, populated by the event loop.
    iface_stats_map: InterfaceStatsMap,
    /// +ciris (leviculum#111).
    wire_totals: Arc<wire_totals::WireTotals>,
    /// Per-packet radio readings by packet hash, filled by the event loop
    /// and read by the RPC server's `packet_rssi` family.
    radio_cache: crate::rpc::radio_cache::SharedPacketRadioCache,
    /// Reporting-side interface inventory (Codeberg #177): the listeners this
    /// daemon runs, plus the reference display identity of the connections
    /// they spawn. Transport holds only interfaces it can route packets on,
    /// so listeners live here and nowhere else; `interface_stats` reports the
    /// union of the two, which is the collection a Python `rnsd` reports.
    inventory: crate::interfaces::inventory::SharedInventory,
    /// The radio interfaces that still owe their board a goodbye; `stop()`
    /// waits for them, bounded (1567).
    goodbyes: crate::interfaces::RadioGoodbyes,
    /// Live shared-instance client count, shared with the local accept loop.
    /// The reference labels an accepted IPC client with this count at accept
    /// time (LocalInterface.py:441/355).
    local_client_count: Arc<AtomicUsize>,
    /// Per-interface readiness signals, keyed by interface index.
    /// Populated by `start()` once interfaces are spawned.  Read by
    /// [`wait_for_interface_ready`](Self::wait_for_interface_ready)
    /// and [`wait_for_interfaces_ready`](Self::wait_for_interfaces_ready).
    iface_ready_map: crate::interfaces::InterfaceReadyMap,
    /// Storage directory, needed by interface types that persist per-interface
    /// state (currently only `I2PInterface`, which stores its SAM destination
    /// private key so its `.b32.i2p` address survives restarts). Set by the
    /// builder; `None` falls back to the default config dir.
    storage_path: Option<PathBuf>,
    /// Runtime auto-connect cap (Codeberg #32, sub-task b). `0` disables
    /// auto-connect of discovered interfaces; `N > 0` enables it capped at `N`.
    /// Set by the builder.
    autoconnect_max: usize,
    /// Network identity for a private (encrypted) discovery network (Codeberg
    /// #32, sub-task d). `Some` when `network_identity` is configured; the
    /// event loop uses it to decrypt encrypted discovery announces before
    /// stamp validation. `None` keeps the plaintext discovery path.
    discovery_network_identity: Option<Arc<leviculum_core::Identity>>,
    /// Discovery announcer job interval in seconds (Codeberg #107, Python
    /// `InterfaceAnnouncer.JOB_INTERVAL`). Each tick self-advertises the most-
    /// overdue discoverable interface. Set by the builder from config; lowered
    /// by fast tests. Default 60.
    discovery_job_interval_secs: u64,
    /// Whether to collect the interface information other transport instances
    /// announce (Python `discover_interfaces`). `false` leaves the
    /// discovered-interface registry unwritten, which also leaves auto-connect
    /// with nothing to act on — the coupling Python has, where the autoconnect
    /// job lives inside the discovery handler this key creates.
    discover_interfaces: bool,
    /// Registered in-driver core processor (Codeberg #196). Installed by the
    /// builder — i.e. before `start()` creates the real `action_dispatch_tx` —
    /// and moved into the event loop by `start()`.
    ///
    /// Behind a `Mutex` only to keep `ReticulumNode: Sync`, which consumers
    /// (lnomad shares one across tasks) depend on: a bare
    /// `Box<dyn CoreProcessor>` is `Send` but not `Sync`. Both accessors hold
    /// `&mut self`, so this never locks — requiring `Sync` of the processor
    /// itself would instead tax every single-threaded state machine that will
    /// ever be plugged in here, for nothing.
    core_processor: Mutex<Option<Box<dyn CoreProcessor>>>,
    /// Completion futures resolved at the dispatch layer (leviculum#42).
    /// Arc-shared with the event loop like `iface_stats_map`; a LEAF lock,
    /// never taken while the node lock is held (upstream #199: no new
    /// lock-taking wait paths).
    completions: Arc<CompletionRegistry>,
    pub(crate) port_mapping: port_mapping::NodePortMapping, // +ciris leviculum#101
    pub(crate) bulk: Arc<crate::bulk::Hub>,                 // +ciris
}

impl Drop for ReticulumNode {
    fn drop(&mut self) {
        // Codeberg #77: give work queued right before drop (e.g. a responder
        // `close_link`) a bounded chance to flush before the runtime is torn
        // down. Signal the event loop to shut down — it drains
        // action_dispatch_rx, dispatches the queued outputs to the interfaces,
        // and waits for the interface tasks to flush them to the socket (see
        // `run_event_loop` Branch 4) before returning. We then wait a bounded
        // wall-clock window for the runner to finish on the node's own worker
        // thread. The wait POLLS the join handle rather than awaiting it: Drop
        // may run inside another runtime's async context (a PyO3 host dropping
        // the node from one of its tasks), where a blocking await would panic.
        // The node owns a separate worker thread, so the polling sleep here does
        // not stall its event loop / interface tasks.
        let mut run = std::mem::replace(
            &mut *self.run.lock_recover(),
            lifecycle::RunState::new(ActionTx::detached(mpsc::channel(1).0)),
        );
        self.bulk.shut(); // +ciris
        if let Some(counter) = run.traffic_counter.take() {
            counter.end();
        }
        if let Some(tx) = run.shutdown_tx.take() {
            let _ = tx.send(lifecycle::StopSignal::Stop);
        }
        if let Some(handle) = run.runner_handle.take() {
            let deadline = std::time::Instant::now() + DROP_FLUSH_BOUND;
            while !handle.is_finished() && std::time::Instant::now() < deadline {
                std::thread::sleep(SHUTDOWN_FLUSH_POLL);
            }
        }
        // Tear the node's runtime down without blocking. Dropping a tokio
        // `Runtime` directly performs a blocking shutdown, which panics if the
        // drop happens inside another runtime's async context (e.g. the PyO3
        // host dropping the node from one of its own tasks).
        // `shutdown_background` aborts the event loop + interface tasks and
        // returns immediately.
        if let Some(runtime) = run.runtime.take() {
            runtime.shutdown_background();
        }
    }
}

impl ReticulumNode {
    /// Create a new ReticulumNode (internal use - use ReticulumNodeBuilder)
    pub(crate) fn new(
        core: StdNodeCore,
        interfaces: Vec<InterfaceConfig>,
        corrupt_every: Option<u64>,
        events_enabled: bool,
        flush_interval_secs: u64,
        control_channel_capacity: usize,
        data_channel_capacity: usize,
    ) -> Self {
        // When events are disabled (daemon-mode), no channels are constructed
        // at all — neither senders nor receiver. The event loop's
        // `dispatch_output` then skips its event-forwarding branch and
        // `output.events` falls out of scope unread, mirroring the NRF
        // daemon binaries.
        //
        // Codeberg #71: the single bounded channel is split into a priority
        // control plane and a droppable data plane, merged back for the
        // application by `EventReceiver`.
        let control_dropped = Arc::new(Counter64::new(0));
        let (control_tx, data_tx, event_rx) = if events_enabled {
            let (control_tx, control_rx) =
                mpsc::channel(planes::control_room(control_channel_capacity));
            let (data_tx, data_rx) = mpsc::channel(data_channel_capacity);
            (
                Some(control_tx),
                Some(data_tx),
                Some(EventReceiver {
                    control: control_rx,
                    data: data_rx,
                    control_dropped: Arc::clone(&control_dropped),
                    last_overflow_marker: None,
                    overflow_marker_interval: OVERFLOW_MARKER_MIN_INTERVAL,
                }),
            )
        } else {
            (None, None, None)
        };
        // Create dummy channel; real one is created in start()
        let (action_dispatch_tx, _) = mpsc::channel(1);
        let action_dispatch_tx = ActionTx::detached(action_dispatch_tx);
        let inner = Arc::new(Mutex::new(core));
        let egress = crate::egress::EgressScheduler::new();
        let plane_counters = Arc::new(PlaneCounters::default());
        let guard = crate::interfaces::guard::Guard::new(
            Default::default(),
            peer_limits::teller(
                control_tx.as_ref(),
                control_channel_capacity,
                Arc::clone(&control_dropped),
                Arc::clone(&plane_counters),
            ),
        );

        Self {
            bulk: crate::bulk::Hub::new(Arc::clone(&inner), Arc::clone(&egress)),
            inner,
            interfaces,
            #[cfg(feature = "serial")]
            rnode_channels: Vec::new(),
            control_tx,
            data_tx,
            control_channel_capacity,
            control_dropped,
            plane_counters,
            guard,
            egress,
            max_assembled_resource_size: segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE,
            metrics_baseline: Mutex::default(),
            direct_link: crate::direct_link::DirectLinkSettings::default(),
            direct_link_extras: Default::default(),
            punch_port_map: Arc::default(),
            punch_switch: Arc::default(),
            facilitators: crate::direct_link::Facilitators::new(
                &crate::direct_link::DirectLinkSettings::default(),
            ),
            event_rx,
            run: Mutex::new(lifecycle::RunState::new(action_dispatch_tx)),
            path_self_repair_beat_ms: crate::path_self_repair::PATH_SELF_REPAIR_BEAT_MS,
            corrupt_every,
            outbound_socket_hook: None,
            tcp_liveness: TcpLiveness::default(),
            host_resolver: None,
            flush_interval_secs,
            ifac_rotation: IfacRotation::default(),
            auto_peer_count: AutoPeerCount::default(),
            share_instance_name: None,
            connect_instance_name: None,
            rpc_key: None,
            shared_instance_transport: Default::default(),
            start_time: std::time::Instant::now(),
            iface_stats_map: Arc::new(Mutex::new(std::collections::BTreeMap::new())),
            wire_totals: Default::default(),
            radio_cache: crate::rpc::radio_cache::shared(),
            inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
            goodbyes: crate::interfaces::RadioGoodbyes::new(),
            local_client_count: Arc::new(AtomicUsize::new(0)),
            iface_ready_map: Arc::new(std::sync::Mutex::new(std::collections::BTreeMap::new())),
            storage_path: None,
            autoconnect_max: 0,
            discovery_network_identity: None,
            discovery_job_interval_secs: crate::config::DEFAULT_DISCOVERY_JOB_INTERVAL_SECS,
            discover_interfaces: true,
            core_processor: Mutex::new(None),
            completions: CompletionRegistry::new(),
            port_mapping: Default::default(),
        }
    }

    /// Set the storage directory (called by the builder). Used by interface
    /// types that persist per-interface state under `<storage>/i2p/`.
    pub(crate) fn set_storage_path(&mut self, path: PathBuf) {
        self.storage_path = Some(path);
    }

    /// Install the in-driver core processor (called by the builder, Codeberg
    /// #196). Deliberately not public and deliberately not callable after
    /// `start()`: registering before the event loop exists is what guarantees
    /// no live `action_dispatch_tx` can be captured into the processor.
    pub(crate) fn set_core_processor(&mut self, processor: Box<dyn CoreProcessor>) {
        *self
            .core_processor
            .get_mut()
            .unwrap_or_else(|e| e.into_inner()) = Some(processor);
    }

    /// Set the runtime auto-connect cap (called by the builder, Codeberg #32).
    pub(crate) fn set_autoconnect_max(&mut self, max: usize) {
        self.autoconnect_max = max;
    }

    /// Set the discovery network identity (called by the builder, Codeberg #32
    /// sub-task d). `Some` enables decrypt-on-receive for a private discovery
    /// network; `None` keeps the plaintext path.
    pub(crate) fn set_discovery_network_identity(
        &mut self,
        identity: Option<Arc<leviculum_core::Identity>>,
    ) {
        self.discovery_network_identity = identity;
    }

    /// Set the discovery announcer job interval in seconds (called by the
    /// builder, Codeberg #107). Python `InterfaceAnnouncer.JOB_INTERVAL`.
    pub(crate) fn set_discovery_job_interval_secs(&mut self, secs: u64) {
        self.discovery_job_interval_secs = secs;
    }

    /// Set whether discovered interface information is collected (called by
    /// the builder from `[reticulum] discover_interfaces`).
    pub(crate) fn set_discover_interfaces(&mut self, enabled: bool) {
        self.discover_interfaces = enabled;
    }

    /// The storage root under which the discovered-interface registry lives
    /// (`<storage>/discovery/interfaces`). Falls back to the default config
    /// dir's `storage` when no explicit path was configured, matching the
    /// resolution used elsewhere in the run loop.
    pub(crate) fn discovery_storage_root(&self) -> PathBuf {
        self.storage_path
            .clone()
            .unwrap_or_else(|| crate::config::Config::default_config_dir().join("storage"))
    }

    /// Build the producer-side discovery wiring (Codeberg #107): register the
    /// `rnstransport.discovery.interface` destination and pre-stamp one announce
    /// job per `discoverable` interface.
    ///
    /// Returns `None` when no enabled interface is `discoverable`. The discovery
    /// destination is owned by the network identity on an encrypted network,
    /// else by the node identity (Python `Discovery.py` `InterfaceAnnouncer`).
    /// Each job's `app_data` is stamped (and optionally network-identity
    /// encrypted) once here, reusing
    /// [`build_announce_app_data`](leviculum_core::discovery::build_announce_app_data),
    /// so the announcer arm never runs proof-of-work on the event loop.
    fn build_discovery_announce_wiring(&self) -> Option<DiscoveryAnnounceWiring> {
        let discoverable: Vec<(
            &InterfaceConfig,
            leviculum_core::discovery::InterfaceDescriptor,
        )> = self
            .interfaces
            .iter()
            .filter(|c| c.enabled && c.discoverable)
            .filter_map(|c| crate::discovery::descriptor_from_config(c).map(|d| (c, d)))
            .collect();
        if discoverable.is_empty() {
            return None;
        }

        let network_identity = self.discovery_network_identity.clone();

        // Register the discovery destination, keyed by the network identity
        // (encrypted network) or the node identity (plaintext). Snapshot the
        // node's transport identity hash + transport-enabled flag for the
        // descriptors while the lock is held.
        let (dest_hash, transport_id, transport_enabled) = {
            let mut core = self.inner.lock_recover();
            let transport_enabled = core.transport_config().enable_transport;
            let transport_id: [u8; TRUNCATED_HASHBYTES] = *core.identity().hash();
            let dest_identity: leviculum_core::Identity = match &network_identity {
                Some(id) => (**id).clone(),
                None => core.identity().clone(),
            };
            let dest = match Destination::new(
                Some(dest_identity),
                leviculum_core::Direction::In,
                leviculum_core::DestinationType::Single,
                leviculum_core::discovery::APP_NAME,
                &leviculum_core::discovery::DISCOVERY_ASPECTS,
            ) {
                Ok(d) => d,
                Err(e) => {
                    tracing::error!("discovery: failed to build discovery destination: {e:?}");
                    return None;
                }
            };
            let dest_hash = *dest.hash();
            core.register_destination(dest);
            (dest_hash, transport_id, transport_enabled)
        };

        let mut jobs = Vec::new();
        for (cfg, desc) in discoverable {
            let interval =
                Duration::from_secs(crate::discovery::resolve_announce_interval_secs(cfg));
            let label = desc
                .name
                .clone()
                .unwrap_or_else(|| desc.interface_type.clone());
            let payload = if crate::discovery::publishes_runtime_address(cfg) {
                let Some(endpoint) = self
                    .inventory
                    .lock_recover()
                    .i2p_endpoint_of_section(&cfg.name)
                else {
                    tracing::warn!(
                        "discovery: I2P interface {} has no endpoint to read its address from, skipping",
                        cfg.name
                    );
                    continue;
                };
                JobPayload::Awaiting(spawn_i2p_discovery_stamp(
                    endpoint,
                    desc,
                    transport_id,
                    transport_enabled,
                    cfg.discovery_encrypt,
                    network_identity.clone(),
                    label.clone(),
                ))
            } else {
                let Some(app_data) = stamp_discovery_app_data(
                    &desc,
                    &transport_id,
                    transport_enabled,
                    cfg.discovery_encrypt,
                    network_identity.as_deref(),
                ) else {
                    tracing::warn!(
                        "discovery: could not build announce data for {} interface, skipping",
                        desc.interface_type
                    );
                    continue;
                };
                JobPayload::Ready(app_data)
            };
            jobs.push(DiscoveryAnnounceJob {
                payload,
                interval,
                last_announce: None,
                label,
            });
        }
        if jobs.is_empty() {
            return None;
        }

        tracing::info!(
            "discovery: self-advertising {} interface(s) on {} every {}s",
            jobs.len(),
            leviculum_core::discovery::DISCOVERY_ASPECT_FILTER,
            self.discovery_job_interval_secs.max(1),
        );
        Some(DiscoveryAnnounceWiring {
            dest_hash,
            job_interval: Duration::from_secs(self.discovery_job_interval_secs.max(1)),
            jobs,
        })
    }

    /// Start the node
    ///
    /// This spawns the internal event loop and initializes interfaces.
    /// The node will process incoming packets and emit events until `stop()` is called.
    pub async fn start(&mut self) -> Result<(), Error> {
        self.start_shared().await
    }

    /// [`start`](Self::start) through a shared handle (+ciris, leviculum#90),
    /// for a host that holds the node as an `Arc` and restarts it, e.g. a
    /// phone app suspending the node while backgrounded. A stopped node
    /// starts again with its identity, destinations, configured interfaces
    /// and event channel; it re-announces as on a first start.
    ///
    /// A stop still at work, given up on or not, is waited for first: its
    /// run has the ports bound until it ends (leviculum#132).
    pub async fn start_shared(&self) -> Result<(), Error> {
        // One run at a time: the lock is held for the whole (synchronous)
        // start, so a concurrent start or stop waits for it (leviculum#90).
        let mut run = self.run_at_rest().await;
        if run.runner_handle.is_some() {
            return Err(Error::Config("node already running".to_string()));
        }

        // Build a dedicated, time-enabled runtime to host the event loop and
        // all interface tasks. Entering it here routes every `tokio::spawn`
        // performed by the rest of `start()` — and transitively the child tasks
        // those spawn — onto this runtime, so the timer-driven event loop and
        // interface timers work even when the *embedding* runtime was built
        // without `enable_time()` (the PyO3/edge case that panicked at
        // `sleep_until`). `start()`'s body is synchronous up to the spawns, so
        // holding the enter guard across it (no await) is sound.
        //
        // Single worker thread: the node's work is async-I/O bound (network +
        // light per-packet crypto), so one cooperatively-scheduled worker is
        // sufficient, and it keeps the node from adding `num_cpus` threads on
        // top of an embedding host's own runtime — that oversubscription, plus
        // the genuine parallelism a multi-worker pool introduced between the
        // event loop and the public API, is the kind of thing that surfaces
        // latent ordering races in a cohabiting host.
        let runtime = tokio::runtime::Builder::new_multi_thread()
            .worker_threads(1)
            .enable_all()
            .thread_name("reticulum-node")
            .build()
            .map_err(|e| Error::Config(format!("failed to build node runtime: {e}")))?;
        let enter_guard = runtime.enter();

        // Shared monotonic counter for interface IDs.
        // Initialized at interfaces.len() so static and dynamic IDs never collide.
        let next_id = Arc::new(AtomicUsize::new(self.interfaces.len()));

        // Channel for dynamically registering interfaces (e.g. from TCP server accept loop)
        let (new_iface_tx, new_iface_rx) = mpsc::channel::<InterfaceHandle>(32);

        // Channel for TCP client reconnection notifications (Block D).
        // When a reconnecting TCP client re-establishes its connection, it sends
        // its InterfaceId here so the event loop can call handle_interface_up()
        // to re-announce destinations on the recovered link.
        let (reconnect_tx, reconnect_rx) = mpsc::channel::<InterfaceId>(16);

        // Channel for the loss of the shared instance this node is a CLIENT of.
        // The reconnecting local client fires its InterfaceId here the moment
        // the daemon's socket closes, so the event loop can drop the routing
        // state cached against an interface that stays registered across the
        // outage (Python `Transport.shared_connection_disappeared`).
        let (shared_instance_down_tx, shared_instance_down_rx) = mpsc::channel::<InterfaceId>(16);

        // Channel for tunnel-synthesize initiation (Codeberg #64 initiator side).
        // A tunnel-capable TCP client fires its InterfaceId here on every
        // successful connect (initial AND reconnect); the event loop then calls
        // core.send_tunnel_synthesize() to initiate the handshake toward the peer.
        let (tunnel_notify_tx, tunnel_notify_rx) = mpsc::channel::<InterfaceId>(16);

        // Runtime interface removal: `remove_interface` fires an id here and the
        // event loop tears it down through the shared disconnect path.
        let (remove_iface_tx, remove_iface_rx) = mpsc::channel::<InterfaceId>(16);

        // Per-peer transition reports from multi-peer interfaces (Codeberg
        // #365). The BLE interface fires (id, Lost/Up) here when a peer's
        // last link died or its first link came up; the event loop culls
        // the paths via a lost peer, mirrors the live peer count into the
        // core and reports a fresh peer's arrival.
        let (peer_event_tx, peer_event_rx) =
            mpsc::channel::<(InterfaceId, crate::interfaces::PeerEvent)>(16);

        // Retain clones so the node can attach and detach interfaces at runtime
        // (hot-plug), not just at construction. Used by `spawn_interface` /
        // `remove_interface` and `spawn_rnode_channel_interface`.
        let running = lifecycle::Running {
            runtime: runtime.handle().clone(),
            new_iface_tx: new_iface_tx.clone(),
            iface_id_counter: Arc::clone(&next_id),
            reconnect_tx: reconnect_tx.clone(),
            tunnel_notify_tx: tunnel_notify_tx.clone(),
            peer_event_tx: peer_event_tx.clone(),
            remove_iface_tx,
        };

        // Initialize interfaces, the driver owns them, NOT NodeCore.
        // Interface init is the one fallible step after the runtime exists
        // (e.g. a TCPServerInterface bind failure). On error, tear the runtime
        // down with shutdown_background() before propagating — a bare `?` would
        // drop the live Runtime here, and a blocking Runtime drop inside the
        // caller's async context panics, masking the real interface error.
        let registry = match self.initialize_interfaces(
            &next_id,
            &new_iface_tx,
            &reconnect_tx,
            &shared_instance_down_tx,
            &tunnel_notify_tx,
            &peer_event_tx,
        ) {
            Ok(registry) => registry,
            Err(e) => {
                drop(enter_guard);
                runtime.shutdown_background();
                return Err(e);
            }
        };

        {
            let mut core = self.inner.lock_recover();

            // Register human-readable interface names, HW_MTU, and counters with core
            {
                let mut stats = self.iface_stats_map.lock_recover();
                let mut ready = self.iface_ready_map.lock_recover();
                for handle in registry.handles() {
                    core.set_interface_name(handle.info.id.0, handle.info.name.clone());
                    if let Some(hw_mtu) = handle.info.hw_mtu {
                        core.set_interface_hw_mtu(handle.info.id.0, hw_mtu);
                    }
                    if let Some(bitrate) = handle.info.bitrate {
                        tracing::info!("Interface {} bitrate: {} bps", handle.info.name, bitrate);
                        // Read-only backchannel (no scheduling reads it): what
                        // this interface says about its own medium, so a caller
                        // sizing a delivery window can ask instead of assuming.
                        core.register_interface_link_profile(
                            handle.info.id.0,
                            leviculum_core::transport::LinkProfile {
                                bitrate_bps: bitrate,
                                tx_jitter_max_ms: handle.info.tx_jitter_max_ms,
                                tx_hold_spread_max_ms: handle.info.tx_hold_spread_max_ms,
                                acquisition: handle.info.acquisition,
                            },
                        );
                    }
                    // Codeberg #404: the interface's own announce-cap bitrate,
                    // registered here and not in the config loop below, because
                    // it is keyed by the handle's id — and a multi-vport RNode
                    // draws ids past its config index for every vport but the
                    // first. Ordering is deliberate: an explicit `bitrate` key
                    // reaches `apply_bitrate_and_announce_cap` afterwards and
                    // REPLACES this entry, so the config still overrides the
                    // medium.
                    if let Some(bps) = handle.info.announce_cap_bitrate {
                        tracing::info!(
                            "Interface {} announce-cap bitrate: {} bps (from radio settings)",
                            handle.info.name,
                            bps
                        );
                        core.register_interface_bitrate(handle.info.id.0, bps);
                    }
                    // An ingress-control value the interface itself declared
                    // (today only the shared-instance client uplink, which is
                    // never limited — LocalInterface.py:137-138). The runtime
                    // accept path honours this field (see the #8/#189 comment
                    // in the new-connection handler); until #427 this
                    // construction-time path silently ignored it and the
                    // uplink fell back to the transport default (ON). `None`
                    // keeps that default; a config interface's own
                    // `register_interface_config` runs after this loop and
                    // still wins.
                    // Route rule (Codeberg #230, order 1380): the medium
                    // declares it, the core applies `[reticulum]
                    // path_choice` over it when the operator set one.
                    core.set_interface_path_choice(handle.info.id.0, handle.info.path_choice);
                    // +ciris (leviculum#48): so does whether it carries a tunnel.
                    let carries_tunnel = handle.info.carries_tunnel();
                    core.set_interface_carries_tunnel(handle.info.id.0, carries_tunnel);
                    if let Some(ingress_on) = handle.info.ingress_control {
                        core.set_interface_ingress_control(handle.info.id.0, ingress_on);
                        if !ingress_on {
                            tracing::info!(
                                "Interface {} ingress control: off (declared by medium)",
                                handle.info.name
                            );
                        }
                    }
                    stats.insert(handle.info.id.0, Arc::clone(&handle.counters));
                    let kind = handle.info.kind; // +ciris (leviculum#111)
                    self.wire_totals.add(kind, false, &handle.counters);
                    ready.insert(handle.info.id.0, Arc::clone(&handle.ready));
                }
            }

            // Register IFAC configurations for static interfaces (TCP client, UDP, RNode).
            // TCPServerInterface IFAC is handled via spawn_tcp_server → InterfaceInfo.ifac,
            // because the server listener itself doesn't register as an interface, only
            // accepted connections do, and they get dynamic interface IDs.
            for (idx, iface_config) in self.interfaces.iter().enumerate() {
                if !iface_config.enabled {
                    continue;
                }
                register_interface_config(&mut core, idx, iface_config);
            }

            let transport_enabled = core.transport_config().enable_transport;
            let iface_count = self.interfaces.iter().filter(|c| c.enabled).count();
            tracing::info!(
                "Node started with {} interface(s), transport {}",
                iface_count,
                if transport_enabled {
                    "enabled"
                } else {
                    "disabled"
                }
            );
        }

        let (shutdown_tx, shutdown_rx) = watch::channel(lifecycle::StopSignal::Run);
        run.shutdown_tx = Some(shutdown_tx);

        // Channel for dispatching TickOutput from outside the event loop.
        // connect(), send_on_link(), close_link(), and
        // announce_destination() produce actions that must reach the event loop
        // for interface dispatch.  Capacity 256 is generous, each call
        // produces exactly one TickOutput, and the event loop drains them on
        // every iteration, so the queue only backs up if the event loop is
        // blocked (which also stalls all other I/O).
        let (action_dispatch_tx, action_dispatch_rx) = mpsc::channel(ACTION_DISPATCH_CAPACITY);
        let commit_gate = Arc::new(Mutex::new(()));
        run.action_dispatch_tx = ActionTx::new(action_dispatch_tx, Arc::clone(&commit_gate));

        // Clone handles for the runner. The event loop owns a single
        // `EventSink` built from clones of both plane senders; it is the only
        // writer, so the dropped-counter needs no synchronisation.
        let inner = Arc::clone(&self.inner);
        let event_sink = match (self.control_tx.clone(), self.data_tx.clone()) {
            (Some(control_tx), Some(data_tx)) => Some(EventSink {
                control_tx,
                data_tx,
                control_capacity: self.control_channel_capacity,
                control_dropped: Arc::clone(&self.control_dropped),
                reliable_pending: VecDeque::new(),
                control_warn_at: 1,
                counters: Arc::clone(&self.plane_counters),
                control_watermarked: false,
            }),
            // `without_events()` leaves both senders None.
            _ => None,
        };
        let iface_stats_map = Arc::clone(&self.iface_stats_map);
        let wire_totals = Arc::clone(&self.wire_totals);
        let radio_cache = Arc::clone(&self.radio_cache);
        let inventory = Arc::clone(&self.inventory);
        let local_client_count = Arc::clone(&self.local_client_count);
        let flush_interval_secs = self.flush_interval_secs;

        // Remote-management `/status` responder (Codeberg #86). Enabled when the
        // core created the `rnstransport.remote.management` destination at build
        // time. The event loop drives it even in daemon mode (no app event
        // sink), because it consumes `RequestReceived` from the raw
        // `TickOutput`, not the forwarded event stream.
        let remote_mgmt = self
            .inner
            .lock_recover()
            .remote_mgmt_dest_hash()
            .is_some()
            .then(|| {
                RemoteMgmtResponder::new(
                    Arc::clone(&self.iface_stats_map),
                    Arc::clone(&self.inventory),
                    self.start_time,
                    self.auto_peer_count.clone(),
                )
            });

        // Storage root for the discovered-interface registry: the event loop
        // persists validated discovery announces under
        // `<storage>/discovery/interfaces` (Codeberg #32). `None` when
        // `discover_interfaces` is off, which also disables auto-connect
        // below — the same coupling Python has.
        let discovery_storage = if self.discover_interfaces {
            Some(self.discovery_storage_root())
        } else {
            tracing::info!(
                "discovery: discover_interfaces = no, not collecting interface information \
                 announced by other transport instances"
            );
            None
        };

        // Network identity for decrypting encrypted discovery announces on a
        // private discovery network (Codeberg #32, sub-task d). `None` keeps the
        // plaintext path.
        let discovery_network_identity = self.discovery_network_identity.clone();

        // Producer-side discovery (Codeberg #107): register the discovery
        // destination and pre-stamp one self-advertise job per discoverable
        // interface. `None` leaves the announcer arm dormant.
        let discovery_announce = self.build_discovery_announce_wiring();

        // In-driver core processor (Codeberg #196). Moved out of the node here:
        // it belongs to the event loop from now on, and a restart therefore
        // runs without it rather than with a half-owned one.
        let core_processor = self.core_processor.lock_recover().take();

        // Auto-connect wiring (Codeberg #32, sub-task b): the event loop spawns
        // discovered TCP endpoints at runtime through the same interface-id
        // allocator and registration channel the static/hot-plug paths use.
        let autoconnect_max = self.autoconnect_max;
        let autoconnect_new_iface_tx = new_iface_tx.clone();
        let autoconnect_reconnect_tx = reconnect_tx.clone();
        let autoconnect_next_id = Arc::clone(&next_id);
        let autoconnect_corrupt_every = self.corrupt_every;
        let autoconnect_socket_hook = self.outbound_socket_hook.clone();
        let autoconnect_liveness = self.tcp_liveness;

        // Bootstrap-only sections (Codeberg #416). Only a section that
        // registered a leaf interface under its own config index can be
        // detached and brought back under that index; a listener-shaped type
        // (TCP server, AutoInterface, I2P) registers its children under
        // dynamic ids and has no seed-connection semantics to begin with.
        let bootstrap_ifaces: Vec<BootstrapIface> = self
            .interfaces
            .iter()
            .enumerate()
            .filter(|(_, c)| c.enabled && c.bootstrap_only)
            .filter_map(|(idx, c)| {
                let id = InterfaceId(idx);
                if registry.handles().iter().any(|h| h.info.id == id) {
                    Some(BootstrapIface {
                        idx,
                        config: c.clone(),
                        ids: vec![id],
                    })
                } else {
                    tracing::warn!(
                        "interface '{}': bootstrap_only is not acted on for a {} -- the type \
                         registers no interface of its own to detach",
                        c.name,
                        c.interface_type,
                    );
                    None
                }
            })
            .collect();
        let bootstrap = (!bootstrap_ifaces.is_empty()).then(|| BootstrapWiring {
            ifaces: bootstrap_ifaces,
            tunnel_notify_tx: tunnel_notify_tx.clone(),
            peer_event_tx: peer_event_tx.clone(),
            storage_path: self.storage_path.clone(),
            identity_hash: self.identity_hash(),
            auto_peer_count: self.auto_peer_count.clone(),
            host_resolver: self.host_resolver.clone(),
            goodbyes: self.goodbyes.clone(),
        });
        let guard = Arc::clone(&self.guard);

        // A previous stop() closed the completion registry when its event loop
        // exited; this loop is about to observe events again, so registrations
        // must park rather than resolve NodeStopped.
        self.completions.reopen();
        let completions = Arc::clone(&self.completions);
        let ifac_rotation = self.ifac_rotation.clone();
        let max_assembled_resource_size = self.max_assembled_resource_size;
        let plane_counters = Arc::clone(&self.plane_counters);
        let direct_link = self.direct_link.clone();
        let direct_link_extras = self.direct_link_extras.clone();
        let punch_port_map = Arc::clone(&self.punch_port_map);
        let punch_switch = Arc::clone(&self.punch_switch);
        // +ciris (gap 1): the gauge reads true from start(), not from when
        // the spawned loop gets to it (the loop builds the mapper).
        punch_port_map.enabled.store(
            self.facilitators.in_use() && punch_switch.on() && cfg!(feature = "port-mapping"),
            std::sync::atomic::Ordering::Relaxed,
        );
        let facilitators = Arc::clone(&self.facilitators);

        // Spawn the runner
        let runner_handle = tokio::spawn(async move {
            run_event_loop(
                inner,
                registry,
                EventLoopChannels {
                    event_sink,
                    action_dispatch_rx,
                    new_interface_rx: new_iface_rx,
                    reconnect_rx,
                    shared_instance_down_rx,
                    tunnel_notify_rx,
                    remove_iface_rx,
                    peer_event_rx,
                    shutdown: shutdown_rx,
                    commit_gate,
                },
                iface_stats_map,
                wire_totals,
                radio_cache,
                inventory,
                local_client_count,
                flush_interval_secs,
                remote_mgmt,
                discovery_storage,
                discovery_network_identity,
                AutoConnectWiring {
                    max: autoconnect_max,
                    new_iface_tx: autoconnect_new_iface_tx,
                    reconnect_tx: autoconnect_reconnect_tx,
                    next_id: autoconnect_next_id,
                    corrupt_every: autoconnect_corrupt_every,
                    outbound_socket_hook: autoconnect_socket_hook,
                    liveness: autoconnect_liveness,
                    bootstrap,
                    guard,
                },
                discovery_announce,
                core_processor,
                completions,
                ifac_rotation,
                max_assembled_resource_size,
                plane_counters,
                direct_link,
                direct_link_extras,
                punch_port_map,
                punch_switch,
                facilitators,
            )
            .await;
        });

        self.egress.run_on(runtime.handle().clone()); // +ciris
        self.bulk.start(run.action_dispatch_tx.clone()); // +ciris
        run.runner_handle = Some(runner_handle);
        run.running = Some(running);
        // Background traffic counter (Python Transport.count_traffic_loop),
        // one per run and ended by stop (leviculum#90).
        run.traffic_counter =
            crate::interfaces::spawn_traffic_counter(Arc::clone(&self.iface_stats_map));

        // The owner repairs its own path (reviewer decision 2026-11-16):
        // a shared-instance client watches where the daemon routes the
        // destinations it announced, and announces afresh when the path is
        // not its own attachment. Only on clients: a daemon or plain node
        // holds its own path table and has no daemon to ask.
        if let (Some(client), Some(shutdown)) =
            (self.shared_instance_client(), run.shutdown_tx.as_ref())
        {
            tokio::spawn(run_path_self_repair(
                client,
                Arc::clone(&self.inner),
                run.action_dispatch_tx.clone(),
                self.path_self_repair_beat_ms,
                shutdown.subscribe(),
            ));
        }

        // Release the runtime context now that all tasks are spawned, then keep
        // the runtime alive in the node so its worker thread keeps driving them.
        run.port_mapping = port_mapping::start(self); // +ciris leviculum#101
        drop(enter_guard);
        run.runtime = Some(runtime);

        Ok(())
    }

    /// Initialize interfaces from configuration
    ///
    /// Static interfaces (TCP clients) are connected and registered directly.
    /// Server listeners spawn accept loops that send new handles via `new_iface_tx`.
    fn initialize_interfaces(
        &self,
        next_id: &Arc<AtomicUsize>,
        new_iface_tx: &mpsc::Sender<InterfaceHandle>,
        reconnect_tx: &mpsc::Sender<InterfaceId>,
        shared_instance_down_tx: &mpsc::Sender<InterfaceId>,
        tunnel_notify_tx: &mpsc::Sender<InterfaceId>,
        peer_event_tx: &mpsc::Sender<(InterfaceId, crate::interfaces::PeerEvent)>,
    ) -> Result<InterfaceRegistry, Error> {
        if self.share_instance_name.is_some() && self.connect_instance_name.is_some() {
            return Err(Error::Config(
                "cannot both share_instance and connect_to_shared_instance".to_string(),
            ));
        }

        let mut registry = InterfaceRegistry::with_egress(Arc::clone(&self.egress))
            .with_bulk(Arc::clone(&self.bulk));
        let is_client_mode = self.connect_instance_name.is_some();

        // Only load config interfaces if NOT in shared-instance client mode.
        // Client mode routes everything through the daemon's Unix socket.
        if is_client_mode {
            tracing::info!("Shared instance client mode — skipping config interfaces");
        }

        if !is_client_mode {
            // Reject overlapping AutoInterface ports before spawning any
            // orchestrator (Codeberg #7). Different `group_id`s keep multicast
            // discovery isolated, but two sections sharing a unicast discovery
            // port or data port bind the same (link-local, port) with
            // SO_REUSEPORT and the kernel splits incoming datagrams between the
            // orchestrators, mis-delivering traffic.
            validate_auto_interface_ports(&self.interfaces)?;

            let build_ctx = interface_build::InterfaceBuildCtx {
                next_id,
                new_iface_tx,
                reconnect_tx,
                tunnel_notify_tx,
                peer_event_tx,
                corrupt_every: self.corrupt_every,
                storage_path: self.storage_path.clone(),
                outbound_socket_hook: self.outbound_socket_hook.clone(),
                host_resolver: self.host_resolver.clone(),
                inventory: Arc::clone(&self.inventory),
                transport_enabled: self.is_transport_enabled(),
                default_announce_rate: self.default_announce_rate(),
                identity_hash: self.identity_hash(),
                goodbyes: self.goodbyes.clone(),
                guard: Arc::clone(&self.guard),
            };
            {
                // Every section once, enabled or not, before anything is
                // built: which interfaces the daemon was asked for and where
                // each request came from, a file or the default lnsd holds
                // when there is none (#471).
                let mut inv = self.inventory.lock_recover();
                for config in &self.interfaces {
                    tracing::info!(
                        event = "IFACE_CONFIG",
                        name = %crate::event_log::Scalar(&config.name),
                        r#type = %crate::event_log::Scalar(&config.interface_type),
                        enabled = config.enabled,
                        origin = %config.origin.as_str(),
                    );
                    inv.set_section_origin(&config.name, config.origin);
                }
            }
            for (idx, config) in self.interfaces.iter().enumerate() {
                if !config.enabled {
                    continue;
                }
                match interface_build::build_interface(
                    idx,
                    config,
                    &build_ctx,
                    &self.auto_peer_count,
                )? {
                    interface_build::Built::Handles(handles) => {
                        for handle in handles {
                            registry.register(handle);
                        }
                    }
                    interface_build::Built::SelfManaged => {}
                }
            }

            // Channel-backed RNode interfaces (host-supplied byte channels:
            // phone USB/BLE). Same lifecycle as the serial RNode path; the
            // factory replaces the serial-port open. Ids continue past the
            // file-config interfaces via the shared `next_id` allocator.
            #[cfg(feature = "serial")]
            // Cloned, not taken: a restarted node brings them up again
            // (leviculum#90).
            for spec in self.rnode_channels.iter().cloned() {
                let id = InterfaceId(next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
                let iface_name = format!("rnode_channel_{}", id.0);
                // TEMPORARY (#347): the same selector the serial path reads,
                // refused the same way. A phone-attached modem is not where
                // the A/B runs, but an interface that silently ran another
                // arm than the operator set is the failure the knob exists
                // to prevent, whatever carries its bytes.
                let jitter_arm =
                    crate::interfaces::rnode::JitterArm::from_env().map_err(Error::Config)?;
                let subslot_arm =
                    crate::interfaces::rnode::SubslotArm::from_env().map_err(Error::Config)?;
                tracing::info!(
                    "{}: channel-backed RNode (freq={} Hz, sf={}, bw={} Hz, cr={}, txp={} dBm, \
                     jitter_arm={}, subslot_arm={})",
                    iface_name,
                    spec.frequency,
                    spec.sf,
                    spec.bandwidth,
                    spec.cr,
                    spec.tx_power as i8,
                    jitter_arm.digit(),
                    subslot_arm.digit(),
                );
                let handle = crate::interfaces::rnode::spawn_rnode_channel_interface(
                    crate::interfaces::rnode::RNodeChannelInterfaceConfig {
                        id,
                        name: iface_name,
                        channel_factory: spec.factory,
                        frequency: spec.frequency,
                        bandwidth: spec.bandwidth,
                        tx_power: spec.tx_power,
                        sf: spec.sf,
                        cr: spec.cr,
                        st_alock: spec.st_alock,
                        lt_alock: spec.lt_alock,
                        flow_control: spec.flow_control,
                        buffer_size: spec.buffer_size,
                        reconnect_notify: Some(reconnect_tx.clone()),
                        jitter_arm,
                        subslot_arm,
                        identity_hash: self.identity_hash(),
                        goodbye: Some(self.goodbyes.token()),
                    },
                    // Construction-time interface: lives for the node's
                    // lifetime, no caller-driven shutdown handle.
                    None,
                );
                registry.register(handle);
            }
        } // end if !is_client_mode

        // Connect to shared instance daemon as client
        if let Some(ref instance_name) = self.connect_instance_name {
            let id = InterfaceId(next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed));
            let handle = crate::interfaces::local::spawn_local_client(
                crate::interfaces::local::LocalClientConfig {
                    reconnect_notify: Some(reconnect_tx.clone()),
                    disconnect_notify: Some(shared_instance_down_tx.clone()),
                    transport: self.shared_instance_transport,
                    ..crate::interfaces::local::LocalClientConfig::new(
                        id,
                        instance_name,
                        crate::interfaces::local::LOCAL_DEFAULT_BUFFER_SIZE,
                    )
                },
            )?;
            tracing::info!("Connected to shared instance '{}'", instance_name);
            // Mark this as the uplink to the shared instance so packets arriving
            // from the instance do not count the local IPC hop (Python's
            // interface_to_shared_instance branch, Transport.py:1484). Without
            // this the client's whole path table would read one hop too many.
            {
                let mut core = self.inner.lock_recover();
                core.set_interface_shared_instance(Some(id.0));
            }
            registry.register(handle);
        }

        // Start local (shared instance) server if enabled
        if let Some(ref instance_name) = self.share_instance_name {
            // The shared-instance server carries no packets either, so it
            // takes an id from the same allocator and lives in the reporting
            // inventory only (Codeberg #177). Allocated here, before any
            // client can connect, so it precedes every spawned interface.
            let server_id = next_id.fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            crate::interfaces::local::spawn_local_server(
                instance_name,
                &self.shared_instance_transport,
                next_id.clone(),
                new_iface_tx.clone(),
                crate::interfaces::local::LOCAL_DEFAULT_BUFFER_SIZE,
                server_id,
                Arc::clone(&self.inventory),
                Arc::clone(&self.local_client_count),
            )
            .map_err(|e| match e.kind() {
                // A name collision is the one bind failure with a remedy
                // the operator can act on, and the only one a packaged
                // daemon hits routinely: installing on a host that
                // already runs a daemon under the same name. Left as a
                // bare io::Error it surfaces from lnsd's main as
                // `Io(Os { code: 98, kind: AddrInUse, .. })`, which names
                // neither the instance nor what to do about it.
                std::io::ErrorKind::AddrInUse => Error::SharedInstanceNameInUse {
                    name: instance_name.clone(),
                },
                _ => self
                    .shared_instance_transport
                    .bind_error(&format!("rns/{instance_name}"), e),
            })?;

            // Start RPC server for Python CLI tool compatibility (rnstatus, rnpath, rnprobe)
            let authkey = {
                let core = self.inner.lock_recover();
                match crate::rpc::resolve_rpc_authkey(self.rpc_key.as_deref(), core.identity()) {
                    Ok(key) => key,
                    Err(e) => {
                        tracing::warn!(
                            "Cannot derive RPC authkey (no private key: {}), RPC server disabled",
                            e
                        );
                        return Ok(registry);
                    }
                }
            };
            // Fatal, as in the reference (`Reticulum.py:359`): a daemon without
            // its RPC server looks healthy, and every client of it guesses or
            // fails (leviculum#117).
            crate::rpc::spawn_rpc_server(
                instance_name,
                &self.shared_instance_transport,
                Arc::clone(&self.inner),
                authkey,
                self.start_time,
                Arc::clone(&self.iface_stats_map),
                Arc::clone(&self.inventory),
                self.auto_peer_count.clone(),
                Some(self.discovery_storage_root()),
                Arc::clone(&self.radio_cache),
            )
            .map_err(|e| {
                self.shared_instance_transport
                    .bind_error(&format!("rns/{instance_name}/rpc"), e)
            })?;
        }

        Ok(registry)
    }

    /// Stop the node
    ///
    /// This signals the event loop to stop, waits for completion, and persists
    /// known destinations to disk. It may be given up on, as
    /// [`stop_shared`](Self::stop_shared) says.
    pub async fn stop(&mut self) -> Result<(), Error> {
        self.stop_run(lifecycle::StopSignal::Stop).await
    }

    /// [`stop`](Self::stop) through a shared handle (+ciris, leviculum#90).
    /// Unlike `stop`, it closes every link as the event loop exits, close
    /// frames and `LinkClosed` events included, so a link that landed after
    /// the host's last look is not left frozen on a stopped node
    /// (leviculum#97).
    /// Returns once the event loop has exited, every interface socket and
    /// listener is closed, and the traffic-counter thread has ended. Calls
    /// that need a running node then fail as not running until the next
    /// [`start_shared`](Self::start_shared). Stopping a stopped node is a
    /// no-op.
    ///
    /// # Giving up on it
    ///
    /// The future may be dropped at any point, by a timeout for example
    /// (+ciris, leviculum#132). The stop runs on a thread of its own and is
    /// not undone: it has 0.7 seconds left, as a dropped node has, and then
    /// closes every socket whatever it was still waiting for. What the node
    /// learnt is written to disk all the same, while the process lives.
    ///
    /// Where that was not enough, a router that has not confirmed a deletion
    /// holds the mapping until its lease runs out
    /// ([`port_mappings`](Self::port_mappings) then says `RemoveFailed`), a
    /// radio may miss its goodbye, and links the event loop did not get to
    /// stay in the table, as after `stop`.
    ///
    /// The node counts as stopped from the first poll. To know when nothing
    /// is left of the run, call `stop_shared` again, which waits for that
    /// and no longer; `start_shared` does so by itself. Dropping the node
    /// does not wait.
    pub async fn stop_shared(&self) -> Result<(), Error> {
        self.stop_run(lifecycle::StopSignal::StopClosingLinks).await
    }

    /// The stop itself, on the thread `stop_run` gives it. `patience` is the
    /// host's: once that is gone, waiting for others ends (leviculum#132).
    async fn wind_down(
        mut run: lifecycle::RunState,
        signal: lifecycle::StopSignal,
        inner: &Arc<Mutex<StdNodeCore>>,
        goodbyes: &crate::interfaces::RadioGoodbyes,
        mut patience: lifecycle::Patience,
    ) -> Result<(), Error> {
        // Signal shutdown
        if let Some(tx) = run.shutdown_tx.take() {
            let _ = tx.send(signal);
        }

        // Wait for runner to finish
        let mut result = Ok(());
        // On its way out the loop joins the storage flush it has in flight.
        // Cut off, it leaves that one writing, and a second must not start
        // beside it.
        let mut flush_joined = true;
        if let Some(handle) = run.runner_handle.take() {
            let joined = patience.wait_for(handle).await;
            flush_joined = matches!(joined, Some(Ok(())));
            if let Some(Err(e)) = joined {
                result = Err(Error::Config(format!("runner panicked: {}", e)));
            }
        }

        // Persist state to disk, beside the waits below: they may take
        // seconds, and a host that gives up on them may be about to exit.
        let flush = if flush_joined {
            begin_flush(inner)
        } else {
            None
        };
        port_mapping::stop(
            run.port_mapping.take(),
            run.runtime.as_ref(),
            patience.run_out(),
        )
        .await; // +ciris leviculum#101

        // The event loop is gone, so every radio interface is writing its
        // board the goodbye (radio off, leave) on its own task. Let those
        // writes land before the runtime below is torn down: on the rig
        // (1567) a stop without this wait reached two RNodes of four, and the
        // other two kept their radios on.
        let said = goodbyes.wait(crate::interfaces::GOODBYE_BOUND);
        if patience.wait_for(said).await != Some(Ok(())) {
            tracing::warn!(
                "{} radio interface(s) did not say goodbye in time; stopping anyway",
                goodbyes.outstanding()
            );
        }

        // Close every socket and listener before returning (leviculum#90): a
        // suspended phone must hold none. The runtime is shut down on a
        // blocking thread, where its bounded shutdown may wait for its tasks
        // to drop their sockets; dropping it inline here would block (or
        // panic) inside the caller's async context.
        let all_ended = tokio::task::spawn_blocking(move || run.end())
            .await
            .unwrap_or(false);

        // Again for what a host or an RPC client changed since the flush
        // above began. With nothing changed it writes nothing.
        if let Some(flush) = flush {
            settle_flush(inner, flush.await);
        }
        if flush_joined || all_ended {
            shutdown_flush(inner).await;
        } else {
            tracing::warn!(
                "a storage flush may still be writing; what was learnt since is written by the \
                 next stop"
            );
        }

        tracing::info!("ReticulumNode stopped");
        result
    }

    /// Enable shared instance with the given instance name.
    ///
    /// Called by the builder when `share_instance = true`.
    pub(crate) fn set_share_instance(&mut self, name: String) {
        self.share_instance_name = Some(name);
    }

    /// Connect to a shared instance daemon as a client.
    ///
    /// Called by the builder when `connect_to_shared_instance` is set.
    pub(crate) fn set_connect_instance(&mut self, name: String) {
        self.connect_instance_name = Some(name);
    }

    /// Key the shared-instance RPC with the config's `rpc_key`, both ends.
    ///
    /// Called by the builder from `[reticulum] rpc_key`.
    pub(crate) fn set_rpc_key(&mut self, key: Option<Vec<u8>>) {
        self.rpc_key = key;
    }

    /// Called by the builder; see
    /// [`ReticulumNodeBuilder::path_self_repair_beat_ms`](crate::driver::ReticulumNodeBuilder::path_self_repair_beat_ms).
    pub(crate) fn set_path_self_repair_beat_ms(&mut self, beat_ms: u64) {
        self.path_self_repair_beat_ms = beat_ms;
    }

    /// Serve or dial the shared instance over `transport`.
    ///
    /// Called by the builder from `[reticulum] shared_instance_type` and the
    /// two port keys.
    pub(crate) fn set_shared_instance_transport(
        &mut self,
        transport: crate::interfaces::SharedInstanceTransport,
    ) {
        self.shared_instance_transport = transport;
    }

    /// The shared instance this node is a client of, with the key to ask it
    /// with, or `None` when it is no client.
    fn shared_instance_client(&self) -> Option<crate::rpc::SharedInstanceClient> {
        self.connect_instance_name
            .as_ref()
            .map(|name| crate::rpc::SharedInstanceClient {
                instance_name: name.clone(),
                rpc_key: self.rpc_key.clone(),
                transport: self.shared_instance_transport,
            })
    }

    #[cfg(feature = "serial")]
    /// Called by the builder to carry channel-backed RNode interfaces
    /// (host-supplied byte channels) into `initialize_interfaces`.
    pub(crate) fn set_rnode_channels(
        &mut self,
        specs: Vec<crate::interfaces::rnode::RNodeChannelConfig>,
    ) {
        self.rnode_channels = specs;
    }

    /// Check if the node is running
    pub fn is_running(&self) -> bool {
        self.run
            .lock_recover()
            .runner_handle
            .as_ref()
            .map(|h| !h.is_finished())
            .unwrap_or(false)
    }

    /// How many known destinations the identity cap has evicted since the
    /// node started (leviculum#49). Cumulative, for a transport-stats
    /// counter: a rising value means the node runs at its cap, and the
    /// unretained, oldest destinations are the ones going. The same pressure
    /// is logged per flush as `KNOWN_DESTINATIONS_PRUNED`.
    pub fn known_destination_evictions(&self) -> u64 {
        self.inner.lock_recover().storage().identity_evictions()
    }

    /// Every link in the table with its role, state, age and idle time
    /// (leviculum#77). Ids are the ones the application was given.
    /// Takes the core lock briefly; walks the link table once.
    pub fn link_list(&self) -> Vec<leviculum_core::node::LinkInfo> {
        self.inner.lock_recover().link_list()
    }

    /// Cumulative link lifecycle counters: established by role, closed by
    /// reason, handshake failures by reason (leviculum#77).
    pub fn link_lifecycle(&self) -> leviculum_core::node::LinkLifecycle {
        self.inner.lock_recover().link_lifecycle()
    }

    /// The node core's heap census: accounted bytes by component, the link
    /// table among them (leviculum#77). An estimate from container sizes,
    /// not an allocator reading. Takes the core lock and walks every table.
    pub fn heap_census(&self) -> leviculum_core::heap_census::NodeHeapCensus {
        self.inner.lock_recover().heap_census()
    }

    /// The completion mirror's established-link count beside the core's,
    /// and how many sustained divergences the event loop has alarmed on
    /// (leviculum#77). The two can differ for an instant while events are
    /// in flight; the loop alarms only when they stay apart.
    pub fn link_count_check(&self) -> crate::telemetry::LinkCountCheck {
        crate::telemetry::LinkCountCheck {
            mirror: self.completions.established_len(),
            core: self.inner.lock_recover().established_link_count(),
            alarms: self
                .plane_counters
                .mirror_alarms
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Record the node's metrics onto the installed `metrics` recorder
    /// (leviculum#77). Call it on the host's cadence, typically right before
    /// each scrape; with no recorder installed it costs the snapshots and
    /// nothing else. The names are `crate::telemetry::METRIC_CATALOG`.
    /// Counters are process totals that each node adds its growth to, so
    /// several nodes in one process sum and a replacement node carries on.
    /// Takes the core lock once for all core snapshots.
    pub fn publish_metrics(&self) {
        use leviculum_core::traits::Storage as _;
        let mirror = self.completions.established_len();
        let mirror_alarms = &self.plane_counters.mirror_alarms;
        let mirror_alarms = mirror_alarms.load(std::sync::atomic::Ordering::Relaxed);
        let plane = self.plane_stats();
        let snapshot = {
            let core = self.inner.lock_recover();
            crate::telemetry::Snapshot {
                lifecycle: core.link_lifecycle(),
                census: core.link_census(),
                mirror,
                mirror_alarms,
                transport: core.transport_stats(),
                known_evictions: core.storage().identity_evictions(),
                tables: core.storage().collection_counts(),
                refused_as_destination: core.link_refusals(),
                refused_as_relay: core.forward_refusals(),
                plane,
                heap: core.heap_census(),
            }
        };
        crate::telemetry::record(&snapshot, &mut self.metrics_baseline.lock_recover());
    }

    /// Live links by role, overall and per destination (CIRISEdge#819,
    /// leviculum#57). A field gauge for link accumulation: see
    /// [`leviculum_core::node::NodeCore::link_census`] for how to read it.
    /// Takes the core lock briefly; walks the link table once.
    pub fn link_census(&self) -> leviculum_core::node::LinkCensus {
        self.inner.lock_recover().link_census()
    }

    /// Current saturation of every bounded structure the driver owns —
    /// depths, capacities, cumulative drops (leviculum#60). See
    /// [`PlaneStats`] for what each limit does when it saturates.
    ///
    /// Cheap enough to poll on a dashboard interval: two atomic loads, two
    /// channel-permit reads, and one brief registry lock for the two
    /// completion-side counts.
    pub fn plane_stats(&self) -> PlaneStats {
        let (control_capacity, control_queued) = match &self.control_tx {
            Some(tx) => {
                let all = tx.max_capacity();
                (
                    self.control_channel_capacity,
                    all.saturating_sub(tx.capacity()),
                )
            }
            None => (0, 0),
        };
        let (data_capacity, data_queued) = match &self.data_tx {
            Some(tx) => {
                let cap = tx.max_capacity();
                (cap, cap.saturating_sub(tx.capacity()))
            }
            None => (0, 0),
        };
        PlaneStats {
            control_capacity,
            control_queued,
            control_dropped_total: self
                .plane_counters
                .control_dropped
                .load(std::sync::atomic::Ordering::Relaxed),
            data_capacity,
            data_queued,
            data_dropped_total: self
                .plane_counters
                .data_dropped
                .load(std::sync::atomic::Ordering::Relaxed),
            live_links: self.completions.established_len(),
            live_link_envelope: completions::ESTABLISHED_MIRROR_CAP,
            recent_outcomes: self.completions.recent_len(),
            recent_outcomes_capacity: completions::RECENT_OUTCOMES_CAP,
            retry_queued: self
                .plane_counters
                .retry_queued
                .load(std::sync::atomic::Ordering::Relaxed),
            retry_queue_cap: RETRY_QUEUE_CAP,
            retry_dropped_total: self
                .plane_counters
                .retry_dropped
                .load(std::sync::atomic::Ordering::Relaxed),
            shed_packets_total: self
                .plane_counters
                .shed_packets
                .load(std::sync::atomic::Ordering::Relaxed),
            key_work_shed_total: self
                .plane_counters
                .key_work_shed
                .load(std::sync::atomic::Ordering::Relaxed),
        }
    }

    /// Register a destination for incoming links
    pub fn register_destination(&self, destination: Destination) {
        let mut inner = self.inner.lock_recover();
        inner.register_destination(destination);
    }

    /// Retire a destination. Inverse of
    /// [`register_destination`](Self::register_destination) (leviculum#54).
    ///
    /// After this returns, the hash is no longer one of ours: packets
    /// addressed to it are not accepted as local, so a peer that still holds
    /// a path and dials it finds nobody home. That is what makes a rotated
    /// address retirable — without it a superseded address keeps answering
    /// forever, which re-confirms the node to anyone still probing it.
    ///
    /// Two contract points, both pinned by
    /// `leviculum-std/tests/destination_lifecycle.rs`:
    ///
    /// - **Idempotent.** Retiring a hash that is already gone — or one that
    ///   was never registered here — is a no-op, not a panic or an error. A
    ///   caller whose retirement is timing-driven may fire it twice.
    /// - **Established links are left running.** A link is keyed by its
    ///   `LinkId`, not by the destination it was dialled through, so traffic
    ///   already flowing keeps flowing; only *new* link requests are refused.
    ///   Retiring an address is therefore non-disruptive by design — close
    ///   the links explicitly with [`close_link`](Self::close_link) if the
    ///   intent is to cut them.
    pub fn unregister_destination(&self, hash: &DestinationHash) {
        let mut inner = self.inner.lock_recover();
        inner.unregister_destination(hash);
    }

    /// Install (or clear, with `None`) the per-destination announce-suppression
    /// policy. Suppressed destinations stay routable but are never gossiped.
    /// See [`AnnounceControl`]. A panic in it suppresses the announce it was
    /// asked about and is logged as `HOST_RULE_PANICKED`.
    pub fn set_announce_control(&self, policy: Option<Box<dyn AnnounceControl>>) {
        let policy = policy.map(|rule| Box::new(host_rule::AnnounceRule(rule)) as _);
        let mut inner = self.inner.lock_recover();
        inner.set_announce_control(policy);
    }

    #[cfg(feature = "serial")]
    /// Attach a channel-backed RNode interface to the **running** node at
    /// runtime, returning a lifecycle handle.
    ///
    /// This is the hot-plug counterpart to
    /// [`ReticulumNodeBuilder::add_rnode_channel_interface`](crate::driver::ReticulumNodeBuilder::add_rnode_channel_interface):
    /// the builder wires a radio at construction; this plugs one in at any point
    /// during the node's lifetime — a USB/BLE radio that appears after startup,
    /// or a detach-and-replace. The radio lifecycle (detect → configure →
    /// online → reconnect) runs on the node's own runtime.
    ///
    /// **Hold the returned [`RNodeChannelHandle`](crate::interfaces::rnode::RNodeChannelHandle) to keep the radio attached;
    /// drop it (or call [`RNodeChannelHandle::detach`](crate::interfaces::rnode::RNodeChannelHandle::detach)) to detach** — the
    /// interface task stops, its channel closes, and the event loop removes the
    /// interface from routing, cleanly, without rebuilding the node.
    ///
    /// The node assigns the [`InterfaceId`]. Returns [`Error::NotRunning`] if
    /// called before [`start`](Self::start).
    pub fn spawn_rnode_channel_interface(
        &self,
        config: crate::interfaces::rnode::RNodeChannelConfig,
    ) -> Result<crate::interfaces::rnode::RNodeChannelHandle, Error> {
        use std::sync::atomic::Ordering;

        let runtime = self.running()?.runtime;
        let new_iface_tx = self.running()?.new_iface_tx;
        let next_id = self.running()?.iface_id_counter;
        let reconnect_tx = self.running().ok().map(|r| r.reconnect_tx);

        let id = InterfaceId(next_id.fetch_add(1, Ordering::Relaxed));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        // TEMPORARY (#347): see the channel-backed build in
        // `initialize_interfaces` — one selector, read once per interface
        // build, refused rather than defaulted.
        let jitter_arm = crate::interfaces::rnode::JitterArm::from_env().map_err(Error::Config)?;
        let subslot_arm =
            crate::interfaces::rnode::SubslotArm::from_env().map_err(Error::Config)?;

        // Spawn the interface task on the node's own runtime — an external
        // caller (e.g. a PyO3 host thread) has no tokio context of its own.
        let handle = {
            let _enter = runtime.enter();
            crate::interfaces::rnode::spawn_rnode_channel_interface(
                crate::interfaces::rnode::RNodeChannelInterfaceConfig {
                    id,
                    name: format!("rnode_channel_{}", id.0),
                    channel_factory: config.factory,
                    frequency: config.frequency,
                    bandwidth: config.bandwidth,
                    tx_power: config.tx_power,
                    sf: config.sf,
                    cr: config.cr,
                    st_alock: config.st_alock,
                    lt_alock: config.lt_alock,
                    flow_control: config.flow_control,
                    buffer_size: config.buffer_size,
                    reconnect_notify: reconnect_tx,
                    jitter_arm,
                    subslot_arm,
                    identity_hash: self.identity_hash(),
                    goodbye: Some(self.goodbyes.token()),
                },
                Some(shutdown_rx),
            )
        };

        // Register with the running event loop (non-blocking; the loop drains
        // this channel every iteration).
        new_iface_tx
            .try_send(handle)
            .map_err(|_| Error::NotRunning)?;

        Ok(crate::interfaces::rnode::RNodeChannelHandle::new(
            id,
            shutdown_tx,
        ))
    }

    /// Attach a TCP client interface to the running node, optionally egressing
    /// through a SOCKS5 proxy.
    ///
    /// The node dials `host:port`; when `socks_proxy` is `Some((proxy_host,
    /// proxy_port))` it instead dials the proxy and issues a SOCKS5 CONNECT to
    /// `host:port`. The target host is sent to the proxy as a domain name, so a
    /// name only the proxy can resolve works without local DNS. The interface
    /// reconnects with backoff exactly like a file-configured client.
    ///
    /// **Hold the returned [`TcpClientHandle`] to keep the interface attached;
    /// drop it (or call [`detach`](TcpClientHandle::detach)) to detach** — the
    /// interface stops, its channel closes, and the event loop removes it from
    /// routing, cleanly, without rebuilding the node.
    ///
    /// The node assigns the [`InterfaceId`]. Returns [`Error::NotRunning`] if
    /// called before [`start`](Self::start). The dialed name (the proxy's when
    /// `socks_proxy` is set) is looked up on every connect attempt, so one
    /// that does not resolve yet leaves the interface down and retrying.
    pub fn spawn_tcp_client(
        &self,
        name: &str,
        host: &str,
        port: u16,
        socks_proxy: Option<(String, u16)>,
    ) -> Result<TcpClientHandle, Error> {
        use std::sync::atomic::Ordering;

        let runtime = self.running()?.runtime;
        let new_iface_tx = self.running()?.new_iface_tx;
        let next_id = self.running()?.iface_id_counter;

        // With a proxy, the dialed endpoint is the proxy (its CONNECT reaches the
        // peer) and only it is resolved locally; the target host travels to the
        // proxy verbatim. Without one, the peer is dialed directly.
        let (dial_host, dial_port, socks_target) = match socks_proxy {
            Some((proxy_host, proxy_port)) => {
                (proxy_host, proxy_port, Some((host.to_string(), port)))
            }
            None => (host.to_string(), port, None),
        };
        // Resolved by the interface on every attempt, like a config-file
        // client (Codeberg #461): a name that does not resolve yet is an
        // interface that is down and retrying, not a refused call.
        let target = TcpTarget::new(dial_host, dial_port);

        let id = InterfaceId(next_id.fetch_add(1, Ordering::Relaxed));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let handle = {
            let _enter = runtime.enter();
            spawn_tcp_client_with_reconnect(TcpClientConfig {
                id,
                name: name.to_string(),
                target,
                resolver: self.host_resolver.clone(),
                buffer_size: TCP_DEFAULT_BUFFER_SIZE,
                corrupt_every: self.corrupt_every,
                reconnect_interval: Duration::from_secs(5),
                max_reconnect_tries: None,
                reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
                connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
                reconnect_notify: self.running().ok().map(|r| r.reconnect_tx),
                tunnel_notify: None,
                socks_target,
                shutdown: Some(shutdown_rx),
                outbound_socket_hook: self.outbound_socket_hook.clone(),
                liveness: self.tcp_liveness,
                failover: None,
            })
        };

        new_iface_tx
            .try_send(handle)
            .map_err(|_| Error::NotRunning)?;

        Ok(TcpClientHandle::new(id, shutdown_tx))
    }

    #[cfg(feature = "serial")]
    /// Attach a PipeInterface subprocess to the running node.
    ///
    /// The node spawns `command` as a child process, HDLC-frames outgoing
    /// packets into its stdin, and HDLC-deframes incoming packets from its
    /// stdout — the same wire contract as a file-configured PipeInterface. On
    /// child exit the supervisor respawns it after `respawn_delay` (or the
    /// default when `None`), matching the file-config lifecycle.
    ///
    /// **Hold the returned [`PipeClientHandle`](crate::interfaces::PipeClientHandle)
    /// to keep the interface attached;
    /// drop it (or call [`detach`](crate::interfaces::PipeClientHandle::detach))
    /// to detach** — the supervisor stops, any live child is killed, the
    /// channel closes, and the event loop removes the interface from routing.
    /// Detach preempts the respawn backoff so a stuck child cannot delay it.
    ///
    /// The node assigns the [`InterfaceId`]. Returns [`Error::NotRunning`] if
    /// called before [`start`](Self::start).
    pub fn spawn_pipe_client(
        &self,
        name: &str,
        command: &str,
        respawn_delay: Option<Duration>,
    ) -> Result<crate::interfaces::PipeClientHandle, Error> {
        use std::sync::atomic::Ordering;

        let runtime = self.running()?.runtime;
        let new_iface_tx = self.running()?.new_iface_tx;
        let next_id = self.running()?.iface_id_counter;

        let id = InterfaceId(next_id.fetch_add(1, Ordering::Relaxed));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let handle = {
            let _enter = runtime.enter();
            crate::interfaces::pipe::spawn_pipe_interface(
                crate::interfaces::pipe::PipeInterfaceConfig {
                    id,
                    name: name.to_string(),
                    command: command.to_string(),
                    respawn_delay: respawn_delay
                        .unwrap_or(crate::interfaces::pipe::PIPE_DEFAULT_RESPAWN_DELAY),
                    buffer_size: crate::interfaces::pipe::PIPE_DEFAULT_BUFFER_SIZE,
                    reconnect_notify: self.running().ok().map(|r| r.reconnect_tx),
                    shutdown: Some(shutdown_rx),
                },
            )
        };

        new_iface_tx
            .try_send(handle)
            .map_err(|_| Error::NotRunning)?;

        Ok(crate::interfaces::PipeClientHandle::new(id, shutdown_tx))
    }

    /// Attach any configured interface type to the running node, through the
    /// same constructor the startup path uses.
    ///
    /// Returns the assigned [`InterfaceId`]s to pass to
    /// [`remove_interface`](Self::remove_interface): one for a leaf interface,
    /// several for a fan-out type (RNodeMulti, I2P peers), and empty for a
    /// self-registering listener (TCP server, AutoInterface) whose children
    /// surface as [`NodeEvent`]s. [`Error::NotRunning`] before
    /// [`start`](Self::start); [`Error::Config`] on an invalid config.
    #[must_use = "the returned ids are the only handle for removing the interface"]
    pub fn spawn_interface(&self, config: InterfaceConfig) -> Result<Vec<InterfaceId>, Error> {
        use std::sync::atomic::Ordering;

        let runtime = self.running()?.runtime;
        let next_id = self.running()?.iface_id_counter;
        let new_iface_tx = self.running()?.new_iface_tx;
        let reconnect_tx = self.running()?.reconnect_tx;
        let tunnel_notify_tx = self.running()?.tunnel_notify_tx;
        let peer_event_tx = self.running()?.peer_event_tx;

        // A runtime interface draws a fresh base id so it never collides with a
        // config-index id; fan-out children draw more.
        let base = next_id.fetch_add(1, Ordering::Relaxed);

        let ctx = interface_build::InterfaceBuildCtx {
            next_id: &next_id,
            new_iface_tx: &new_iface_tx,
            reconnect_tx: &reconnect_tx,
            tunnel_notify_tx: &tunnel_notify_tx,
            peer_event_tx: &peer_event_tx,
            corrupt_every: self.corrupt_every,
            storage_path: self.storage_path.clone(),
            outbound_socket_hook: self.outbound_socket_hook.clone(),
            host_resolver: self.host_resolver.clone(),
            inventory: Arc::clone(&self.inventory),
            transport_enabled: self.is_transport_enabled(),
            default_announce_rate: self.default_announce_rate(),
            identity_hash: self.identity_hash(),
            goodbyes: self.goodbyes.clone(),
            guard: Arc::clone(&self.guard),
        };

        let built = {
            let _enter = runtime.enter();
            interface_build::build_interface(base, &config, &ctx, &self.auto_peer_count)?
        };

        match built {
            interface_build::Built::Handles(mut handles) => {
                apply_runtime_ifac(&config, &mut handles);
                let ids: Vec<InterfaceId> = handles.iter().map(|h| h.info.id).collect();
                for handle in handles {
                    new_iface_tx
                        .try_send(handle)
                        .map_err(|_| Error::NotRunning)?;
                }
                Ok(ids)
            }
            interface_build::Built::SelfManaged => Ok(Vec::new()),
        }
    }

    /// Detach an interface by id, config-loaded or runtime-attached.
    ///
    /// Fires the id to the event loop, which removes it from routing and drops
    /// its task through the same path as a channel-close disconnect. Idempotent:
    /// removing an unknown id is a no-op. Returns [`Error::NotRunning`] if called
    /// before [`start`](Self::start).
    pub fn remove_interface(&self, id: InterfaceId) -> Result<(), Error> {
        self.running()?
            .remove_iface_tx
            .try_send(id)
            .map_err(|_| Error::NotRunning)?;
        Ok(())
    }

    /// Connect to a remote destination
    ///
    /// Sends a link request to the destination and returns a `LinkHandle`
    /// for async read/write operations. The returned handle is usable
    /// immediately, but the link is not yet established, watch for
    /// `NodeEvent::LinkEstablished` on the event channel before sending data.
    ///
    /// Without a path the request goes out on every interface. For a destination
    /// that must not be shown to everybody attached, use
    /// [`connect_toward`](Self::connect_toward) (+ciris, leviculum#72).
    ///
    /// Returns `Err` only if the event loop is down (the request could not
    /// be dispatched). Link-level failures arrive as `NodeEvent::LinkClosed`.
    ///
    /// # Arguments
    /// * `dest_hash` - The destination hash to connect to
    /// * `dest_signing_key` - The destination's signing key (from announce)
    pub async fn connect(
        &self,
        dest_hash: &DestinationHash,
        dest_signing_key: &[u8; 32],
    ) -> Result<LinkHandle, Error> {
        let first_hop_timeout_ms = self.shared_instance_first_hop_timeout_ms(dest_hash).await;
        // Request link from NodeCore. A refusal by the configured link cap
        // (`max_links`, #388) surfaces as `Error::Link(TableFull)`.
        let link_id = dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            let (link_id, _was_routed, output) = inner.connect_with_first_hop_timeout(
                *dest_hash,
                dest_signing_key,
                first_hop_timeout_ms,
            )?;
            Ok((link_id, output))
        })
        .await?;

        Ok(
            LinkHandle::new(link_id, Arc::clone(&self.inner), self.action_dispatch_tx())
                .with_egress(Arc::clone(&self.egress)),
        )
    }

    /// The first hop's timeout toward `dest_hash` as this node's shared
    /// instance prices it, in milliseconds, or `None` when this node is not a
    /// shared instance client or its daemon did not answer. See
    /// [`shared_instance_first_hop_timeout_ms`].
    async fn shared_instance_first_hop_timeout_ms(
        &self,
        dest_hash: &DestinationHash,
    ) -> Option<u64> {
        shared_instance_first_hop_timeout_ms(
            self.shared_instance_client().as_ref(),
            &self.inner,
            dest_hash,
        )
        .await
    }

    /// Attach a byte-channel interface over a caller-supplied duplex to the
    /// **running** node, returning a lifecycle handle.
    ///
    /// The stream carries HDLC-framed packets — the PipeInterface wire contract,
    /// but in-process over any duplex the caller provides. Ready immediately; on
    /// stream EOF/error or handle drop it detaches.
    ///
    /// **Hold the returned [`ByteChannelHandle`](crate::interfaces::ByteChannelHandle)
    /// to keep the interface attached; drop it (or call
    /// [`detach`](crate::interfaces::ByteChannelHandle::detach)) to detach.**
    ///
    /// The node assigns the [`InterfaceId`]. Returns [`Error::NotRunning`] if
    /// called before [`start`](Self::start).
    pub fn spawn_byte_channel<S>(
        &self,
        name: &str,
        stream: S,
    ) -> Result<crate::interfaces::ByteChannelHandle, Error>
    where
        S: tokio::io::AsyncRead + tokio::io::AsyncWrite + Send + Unpin + 'static,
    {
        use std::sync::atomic::Ordering;

        let runtime = self.running()?.runtime;
        let new_iface_tx = self.running()?.new_iface_tx;
        let next_id = self.running()?.iface_id_counter;

        let id = InterfaceId(next_id.fetch_add(1, Ordering::Relaxed));
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();

        let handle = {
            let _enter = runtime.enter();
            crate::interfaces::byte_channel::spawn_byte_channel_interface(
                crate::interfaces::byte_channel::ByteChannelConfig {
                    id,
                    name: name.to_string(),
                    buffer_size: crate::interfaces::byte_channel::BYTE_CHANNEL_DEFAULT_BUFFER_SIZE,
                    shutdown: Some(shutdown_rx),
                },
                stream,
            )
        };

        new_iface_tx
            .try_send(handle)
            .map_err(|_| Error::NotRunning)?;

        Ok(crate::interfaces::ByteChannelHandle::new(id, shutdown_tx))
    }

    /// Obtain a writable handle for an already-established inbound link.
    ///
    /// Incoming links are accepted and proved automatically by the core (Python
    /// parity): once a `LinkEstablished` event fires for a link this node did not
    /// initiate, the link is live. Call this to mint a [`LinkHandle`] for that
    /// link so the application can send on it. Purely a handle constructor; it has
    /// no wire side effect (the establishment proof was already sent).
    ///
    /// # Arguments
    /// * `link_id` - The link ID from the responder-side `LinkEstablished` event
    pub fn link_handle(&self, link_id: &LinkId) -> LinkHandle {
        LinkHandle::new(*link_id, Arc::clone(&self.inner), self.action_dispatch_tx())
            .with_egress(Arc::clone(&self.egress))
    }

    /// Take the event receiver
    ///
    /// This allows consuming node events directly. Can only be called once.
    ///
    /// The returned [`EventReceiver`] merges the split control/data planes
    /// (Codeberg #71), draining control events with strict priority over data
    /// events. Use [`EventReceiver::recv`] exactly like a
    /// `tokio::sync::mpsc::Receiver`.
    pub fn take_event_receiver(&mut self) -> Option<EventReceiver> {
        self.event_rx.take()
    }

    /// Wait until the interface at index `idx` has reached its readiness
    /// condition, or return `Err(InterfaceReadyError)` after `timeout`.
    ///
    /// # Readiness contract (per interface type)
    ///
    /// - **TCP client (`add_tcp_client`):** ready once the kernel-level
    ///   TCP three-way handshake has succeeded
    ///   (`TcpStream::connect` returned Ok).  This is Option α
    ///   semantics from the Codeberg #49 audit: it does **not**
    ///   guarantee that the remote peer has completed any
    ///   post-accept registration steps it may run.  Tests that
    ///   need the daemon-side peer-registration acknowledgement
    ///   should pair this call with a daemon-side check (e.g. the
    ///   test harness's `TestDaemon::wait_for_peer_count`).
    /// - **TCP server (`add_tcp_server`):** the listener is bound
    ///   before the handle is registered; the API returns
    ///   immediately as ready.
    /// - **RNode (serial or byte-channel):** ready once the reconnect
    ///   task has opened the channel, the firmware answered the detect
    ///   probe, and the radio configuration was confirmed (L-0024). Like
    ///   the TCP client's signal it is one-way: reconnect cycles after
    ///   the first successful configure keep it set.
    /// - **UDP, AutoInterface, Local IPC:** ready once the
    ///   underlying socket / port is bound or the IPC stream is
    ///   connected — currently signalled at handle construction
    ///   time, so the API returns immediately as ready.
    ///
    /// Returns `Err(InterfaceReadyError::Unknown)` if `idx` does not
    /// match any registered interface; `Err(InterfaceReadyError::TimedOut)`
    /// if the readiness deadline elapsed before the signal fired;
    /// `Err(InterfaceReadyError::NotStarted)` if `start()` has not
    /// yet been called.
    pub async fn wait_for_interface_ready(
        &self,
        idx: usize,
        timeout: std::time::Duration,
    ) -> Result<(), InterfaceReadyError> {
        if self.run.lock_recover().runner_handle.is_none() {
            return Err(InterfaceReadyError::NotStarted);
        }
        let signal = {
            let map = self.iface_ready_map.lock_recover();
            map.get(&idx).cloned()
        };
        match signal {
            Some(s) => s
                .wait(timeout)
                .await
                .map_err(|_| InterfaceReadyError::TimedOut { idx }),
            None => Err(InterfaceReadyError::Unknown { idx }),
        }
    }

    /// Wait until **all** registered interfaces are ready, or return
    /// `Err` listing the ones that timed out.
    ///
    /// The deadline is shared across all interfaces; each
    /// individual wait gets the remaining budget rather than the
    /// full `timeout`.  See [`wait_for_interface_ready`](Self::wait_for_interface_ready)
    /// for the per-interface readiness contract.
    pub async fn wait_for_interfaces_ready(
        &self,
        timeout: std::time::Duration,
    ) -> Result<(), Vec<(usize, ReadyState)>> {
        if self.run.lock_recover().runner_handle.is_none() {
            return Err(vec![(0, ReadyState::NotStarted)]);
        }
        let signals: Vec<(usize, std::sync::Arc<crate::interfaces::ReadySignal>)> = {
            let map = self.iface_ready_map.lock_recover();
            map.iter()
                .map(|(k, v)| (*k, std::sync::Arc::clone(v)))
                .collect()
        };
        if signals.is_empty() {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + timeout;
        let mut failures = Vec::new();
        for (idx, sig) in signals {
            let now = tokio::time::Instant::now();
            let remaining = if deadline > now {
                deadline - now
            } else {
                std::time::Duration::ZERO
            };
            if sig.wait(remaining).await.is_err() {
                failures.push((idx, ReadyState::TimedOut));
            }
        }
        if failures.is_empty() {
            Ok(())
        } else {
            Err(failures)
        }
    }

    /// Get the number of active (established) links
    pub fn active_link_count(&self) -> usize {
        self.inner.lock_recover().active_link_count()
    }

    /// Get the number of pending (not yet established) links
    pub fn pending_link_count(&self) -> usize {
        self.inner.lock_recover().pending_link_count()
    }

    /// Whether the link `link_id` is ESTABLISHED (handshake complete → `Active`).
    ///
    /// Resolves the `link_id` through the `#66` re-key alias table
    /// (`link()` → `resolve_link_id`), so a caller holding the ORIGINAL id from
    /// `connect` still gets a correct answer after an establishment-retry re-key
    /// (Codeberg #66) that re-keyed the link under a fresh wire id. Returns
    /// `false` for an unknown link OR a link still `Pending` (i.e. inserted by
    /// `connect` but not yet handshake-complete) — unlike a raw `links.contains`
    /// or `link_negotiated_mtu(..).is_some()`, both of which are true for a
    /// pending link too.
    ///
    /// This is the establishment gate a sender must poll before `send_resource`:
    /// a consumer tracking establishment by its own event-populated set keyed on
    /// the original id misses the re-keyed id the `LinkEstablished` event
    /// carries, waits forever, and never sends (CIRISEdge#342).
    pub fn link_is_established(&self, link_id: &LinkId) -> bool {
        self.inner
            .lock_recover()
            .link(link_id)
            .is_some_and(leviculum_core::link::Link::is_active)
    }

    /// +ciris (gap 1): punch port mapping's counters (see
    /// [`crate::port_mapping::PunchPortMapStats`]). `enabled` says whether
    /// the running run maps; the rest count since the node was built.
    pub fn punch_port_mapping_stats(&self) -> crate::port_mapping::PunchPortMapStats {
        self.punch_port_map.snapshot()
    }

    /// +ciris: turn punch port mapping on or off on a live node, as
    /// [`set_port_mapping`](Self::set_port_mapping) does for the listeners.
    /// Off deletes every mapping a direct link holds, in the background; a
    /// link that came in through one falls back to its relay. On holds from
    /// the next attempt. The setting holds across a later stop and start, and
    /// calling it with the current one does nothing. The host asks the user
    /// first. On in a build without the `port-mapping` feature is an error.
    pub fn set_punch_port_mapping(&self, enabled: bool) -> Result<(), Error> {
        if enabled && !cfg!(feature = "port-mapping") {
            return Err(Error::Config(
                "punch port mapping needs leviculum-std's `port-mapping` feature, which this \
                 build leaves out"
                    .to_string(),
            ));
        }
        self.punch_switch.set(enabled);
        Ok(())
    }

    /// Get the node's identity hash (16 bytes)
    pub fn identity_hash(&self) -> [u8; 16] {
        *self.inner.lock_recover().identity().hash()
    }

    /// Every tunnel id this node has advertised as a tunnel initiator (Codeberg
    /// #64). A peer that validated our synthesize keys its tunnel table by one
    /// of these ids. Observability / interop-test hook.
    pub fn tunnel_ids(&self) -> Vec<[u8; 32]> {
        self.inner.lock_recover().own_tunnel_ids()
    }

    /// Get the negotiated MTU for a link
    ///
    /// Returns `None` if the link does not exist.
    pub fn link_negotiated_mtu(&self, link_id: &LinkId) -> Option<u32> {
        self.inner
            .lock_recover()
            .link(link_id)
            .map(|l| l.negotiated_mtu())
    }

    /// The DESTINATION a link points at — the dest hash the initiator dialed
    /// (`Link::destination_hash()`). Resolves `link_id` through the `#66`
    /// re-key alias table (`link()` → `resolve_link_id`), so a caller holding
    /// either the original id from `connect` or the re-keyed id an event
    /// carried gets the same answer.
    ///
    /// Returns `None` if the link does not exist.
    ///
    /// Rationale (CIRISEdge#353): a link INITIATOR receiving data back over
    /// its own dialed link needs to attribute the sender. It cannot rely on a
    /// `LinkIdentified` event (only the initiator may identify a link, so the
    /// responder's reply direction never produces one) and it cannot key state
    /// on the original link id (a `#66` establishment-retry re-keys the link
    /// under a fresh wire id, and later events carry the re-keyed id). The
    /// stateless, re-key-proof basis is the link's destination: the initiator
    /// knows which dest it dialed and can map that dest back to a peer.
    pub fn link_destination(&self, link_id: &LinkId) -> Option<DestinationHash> {
        self.inner
            .lock_recover()
            .link(link_id)
            .map(|l| *l.destination_hash())
    }

    /// Give one link its own keepalive interval in seconds, in place of the
    /// RTT-derived one or the node-wide override (1346); the stale timeout
    /// follows it at twice the interval. `false` when the link does not
    /// exist. Local timing only, as the node-wide override: nothing on the
    /// wire changes, but the peer has to tolerate the silence, since a
    /// responder goes stale at twice *its own* interval (Link.py:797). So
    /// both ends of a link set it, as Loquax does on a device's link to its
    /// mailbox; a link to a reference peer keeps the default. Takes the
    /// core lock: never from a `CoreProcessor` hook.
    ///
    /// A shorter interval pulls the link's keepalive and stale deadlines
    /// earlier, so the call hands the event loop the core's deadline it
    /// left (`ActionTx::wake`, LV-1482, LV-1480); without the wake the loop
    /// learned it at the timer's next tick, up to a second late.
    pub fn set_link_keepalive(&self, link_id: &LinkId, secs: u64) -> bool {
        let woken = {
            let mut core = self.inner.lock_recover();
            match core.link_mut(link_id) {
                Some(link) => {
                    link.set_keepalive_override(Some(secs));
                    Some(core.next_deadline())
                }
                None => None,
            }
        };
        if let Some(next_deadline_ms) = woken {
            self.action_dispatch_tx().wake(next_deadline_ms);
        }
        woken.is_some()
    }

    /// The keepalive interval of a link in milliseconds and the keepalive
    /// round trips it has made (on an initiator the answers it heard, on a
    /// responder the keepalives it answered), or `None` when the link does
    /// not exist (1346: the wake counters of a device link). Takes the
    /// core lock: never from a `CoreProcessor` hook.
    pub fn link_keepalive(&self, link_id: &LinkId) -> Option<(u64, u64)> {
        self.inner
            .lock_recover()
            .link(link_id)
            .map(|l| (l.keepalive_ms(), l.keepalives_acked()))
    }

    /// How far the resource a link sends has gone, 0.0 to 1.0: the share
    /// of its parts the peer asked for; `None` when the link does not
    /// exist or sends none. A request too large for a packet goes as one,
    /// so a requester shows its upload by it (Loquax's bubble, 1662).
    /// Takes the core lock: never from a `CoreProcessor` hook.
    pub fn link_outgoing_resource_progress(&self, link_id: &LinkId) -> Option<f32> {
        self.inner
            .lock_recover()
            .link(link_id)
            .and_then(|l| l.outgoing_resource_progress())
    }

    /// Get the encrypted link MDU (maximum data unit) for a link
    ///
    /// Returns `None` if the link does not exist.
    pub fn link_mdu(&self, link_id: &LinkId) -> Option<usize> {
        self.inner.lock_recover().link(link_id).map(|l| l.mdu())
    }

    /// Register a known identity for a destination
    ///
    /// Identities learned from received announces are cached automatically.    /// call this only for out-of-band identity registration or testing.
    pub fn remember_identity(
        &self,
        dest_hash: DestinationHash,
        identity: leviculum_core::Identity,
    ) {
        self.inner
            .lock_recover()
            .remember_identity(dest_hash, identity);
    }

    /// Get a handle to the inner NodeCore
    ///
    /// Use this for direct access to the core API.
    #[cfg(test)]
    pub(crate) fn inner(&self) -> Arc<Mutex<StdNodeCore>> {
        Arc::clone(&self.inner)
    }

    /// # Sealing needs a dwell after activating
    ///
    /// `install` and `activate` are make-before-break: both keys are accepted
    /// while the window is open, so neither can lose a packet. **`seal` is the
    /// breaking phase** — it retires the old key for inbound as well, so any
    /// packet still masked with it is rejected on arrival: bytes sitting in a
    /// socket, in this driver's retry queue, or in the peer's receive buffer.
    ///
    /// A caller must therefore leave a dwell between `activate` and `seal`,
    /// long enough for traffic masked with the retired key to drain. Sealing
    /// immediately after activating strands that in-flight traffic — measured
    /// on `scoped_transit::s6_live_links_survive_rotation`, which lost the
    /// packet it sent across a zero-dwell rotation in ~50% of runs, with the
    /// peer's `drops_ifac` incrementing exactly once each time. Every phase is
    /// an explicit operator call precisely so that dwell is the operator's to
    /// choose; nothing here imposes one.
    ///
    /// leviculum#52 — IFAC membership-key rotation, phase 1 of 3: derive a
    /// new access-code config from `(netname, passphrase, ifac_size)` and
    /// install it as the ACCEPT-ONLY alternate on every IFAC'd interface.
    /// Outbound keeps masking with the current key, so stragglers keep
    /// full bidirectional service; distribute the new key over the still-
    /// working fabric, then [`ifac_activate_next`](Self::ifac_activate_next).
    /// Returns how many interfaces were updated. Takes the core lock.
    pub fn ifac_install_next(
        &self,
        netname: Option<&str>,
        passphrase: &str,
        ifac_size: usize,
    ) -> Result<usize, Error> {
        let next = leviculum_core::ifac::IfacConfig::new(netname, Some(passphrase), ifac_size)
            .map_err(|e| Error::Config(format!("ifac: {e:?}")))?;
        let (n, snapshot) = {
            let mut core = self.inner.lock_recover();
            let n = core.ifac_install_next(&next);
            (n, core.clone_ifac_configs().into_values().next())
        };
        self.ifac_rotation.publish(snapshot);
        Ok(n)
    }

    /// Rotation phase 2: swap the alternate into primary — outbound now
    /// masks with the NEW key; the old key stays accept-only, so a
    /// straggler's outbound still lands while its inbound degrades until
    /// it upgrades. Call once the new key is distributed. Takes the core lock.
    pub fn ifac_activate_next(&self) -> usize {
        let (n, snapshot) = {
            let mut core = self.inner.lock_recover();
            let n = core.ifac_activate_next();
            (n, core.clone_ifac_configs().into_values().next())
        };
        self.ifac_rotation.publish(snapshot);
        n
    }

    /// Rotation phase 3: seal the window — only the new key is accepted
    /// from here on. Members still on the old key are out until they
    /// re-key. The child override is kept (new connections get the
    /// sealed single-key state). Takes the core lock.
    pub fn ifac_seal_rotation(&self) -> usize {
        let (n, snapshot) = {
            let mut core = self.inner.lock_recover();
            let n = core.ifac_seal_rotation();
            (n, core.clone_ifac_configs().into_values().next())
        };
        self.ifac_rotation.publish(snapshot);
        n
    }

    /// Check if a path to a destination is known
    pub fn has_path(&self, dest_hash: &leviculum_core::DestinationHash) -> bool {
        self.inner.lock_recover().has_path(dest_hash)
    }

    /// Look up a known identity for a destination hash.
    ///
    /// Returns the identity if it was previously learned from an announce.
    /// The Ed25519 verifying key (bytes 32..64 of `public_key_bytes()`)
    /// is the `dest_signing_key` required by `connect()`.
    pub fn get_identity(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Option<leviculum_core::Identity> {
        self.inner
            .lock_recover()
            .storage()
            .get_identity(dest_hash.as_bytes())
            .cloned()
    }

    /// Request a path to a destination.
    ///
    /// Sends a PATH_REQUEST. The result will arrive as a `PathFound` event
    /// and `has_path()` will return true.
    ///
    /// Always transmits, like the reference's application API
    /// (`Transport.request_path`, Transport.py:2771): this is the call a
    /// client tool or an application makes, so a second `lnprobe` or a retry
    /// inside the transport's 20 s minimum interval still puts a request on
    /// the wire (711). The interval paces only what the stack raises on its
    /// own.
    pub async fn request_path(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.request_path_unthrottled(dest_hash)))
        })
        .await
    }

    /// [`request_path`](Self::request_path) under the transport's
    /// per-destination minimum interval, for the repeats this driver adds on
    /// its own.
    async fn request_path_paced(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.request_path(dest_hash)))
        })
        .await
    }

    /// Wait until a path to `dest_hash` is known, actively re-issuing a
    /// PATH_REQUEST if it has not arrived passively within `retry_interval`.
    ///
    /// Returns `Ok(true)` as soon as `has_path` is satisfied, or `Ok(false)`
    /// if `timeout` elapses first. A path we already know costs nothing: the
    /// `has_path` check comes first and returns before any packet is sent.
    /// If we do not know one, the first PATH_REQUEST goes out immediately,
    /// as the reference does (`reference/Reticulum/RNS/Transport.py` via
    /// `reference/LXMF/LXMF/Utilities/lxmd.py:663-667`, which calls
    /// `request_path` before its first sleep); `retry_interval` governs only
    /// the *repeats*.
    ///
    /// Waiting one whole `retry_interval` before asking, as this used to,
    /// is wrong at every budget and fatal when budget equals interval: the
    /// deadline check fires on the same iteration the first request would
    /// have, so nothing is ever asked. That is what made `lnpnd --status`
    /// time out at its shipped 5 s default against a healthy node
    /// (2026-09-20).
    ///
    /// When the passive announce is delayed the explicit PATH_REQUEST forces
    /// the upstream to answer over its path-response code path, which a Python
    /// `rnsd` does not subject to the `inbound()` announce-forward ingress hold
    /// (Codeberg #44): a young daemon-to-daemon peer interface under the
    /// stricter burst rate can hold a forwarded peer announce for
    /// `IC_BURST_HOLD` seconds, well past a client path-wait budget. A
    /// PATH_REQUEST is answered directly from the upstream's path table, so it
    /// bypasses that hold, and the request also records this node's own
    /// outstanding path request, which exempts the answering announce from OUR
    /// ingress burst limiter for `PATH_REQUEST_TIMEOUT_MS` after it was sent
    /// (`Transport::own_path_request_pending`, read at the announce ingress
    /// gate in `leviculum-core/src/transport.rs::handle_announce`). Until
    /// Codeberg #428 that second half was not true off the Local uplink: this
    /// comment described an exemption the code only had for requests raised on
    /// another node's behalf, so a loaded node could hold its own answer
    /// indefinitely. Pinned by
    /// `transport::tests::ingress_burst_tests::own_path_request_exempts_its_answer_from_the_burst_hold`
    /// in `leviculum-core/src/transport.rs`, with the still-held and
    /// past-the-window controls beside it.
    ///
    /// This is purely client-side: it issues the same PATH_REQUEST the stack
    /// already sends on demand and carries no medium awareness, so it stays
    /// within the interface-isolation rule. `retry_interval` may exceed
    /// `timeout` without harm now — that only means no repeat is attempted —
    /// but callers wanting a repeat should keep it well under the budget.
    ///
    /// The first request always leaves ([`request_path`](Self::request_path));
    /// the repeats go through the transport's per-destination minimum
    /// interval, so they leave at most once per
    /// `PATH_REQUEST_MIN_INTERVAL_MS` whatever `retry_interval` says.
    pub async fn wait_for_path(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
        timeout: Duration,
        retry_interval: Duration,
    ) -> Result<bool, Error> {
        const POLL_INTERVAL: Duration = Duration::from_millis(100);
        let deadline = tokio::time::Instant::now() + timeout;
        // Due now, not one interval from now: the caller is asking because it
        // wants the path, and a request withheld until the first repeat is due
        // is a request the smallest budgets never send at all.
        let mut next_request = tokio::time::Instant::now();
        let mut first = true;
        loop {
            if self.has_path(dest_hash) {
                return Ok(true);
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(false);
            }
            if now >= next_request {
                // The first request is the caller's and always leaves. The
                // repeats are ours (the reference asks once, lxmd.py:663-667)
                // and stay under the transport's minimum interval: at the 2 s
                // cadence some callers pass, unthrottled repeats would be a
                // broadcast every 2 s that a shared instance forwards onto
                // every interface, LoRa included.
                if first {
                    self.request_path(dest_hash).await?;
                    first = false;
                } else {
                    self.request_path_paced(dest_hash).await?;
                }
                next_request = now + retry_interval;
            }
            tokio::time::sleep(POLL_INTERVAL).await;
        }
    }

    /// Get hop count to a destination
    pub fn hops_to(&self, dest_hash: &leviculum_core::DestinationHash) -> Option<u8> {
        self.inner.lock_recover().hops_to(dest_hash)
    }

    /// Returns the current ratchet public key for a registered destination.
    pub fn destination_ratchet_public(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Option<[u8; 32]> {
        self.inner
            .lock_recover()
            .destination_ratchet_public(dest_hash)
    }

    /// Returns the KNOWN REMOTE ratchet public key for a destination, learned
    /// from a ratcheted announce (read-only view over the transport store).
    pub fn known_remote_ratchet(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Option<[u8; 32]> {
        self.inner.lock_recover().known_remote_ratchet(dest_hash)
    }

    /// What the next-hop interface toward `dest_hash` reports about its own
    /// medium — on-air bitrate and pre-TX jitter ceiling.
    ///
    /// `None` when no path is known or that interface reports no bitrate
    /// (TCP, UDP, Local: media with no airtime cost to account for). See
    /// [`leviculum_core::transport::LinkProfile`].
    pub fn next_hop_link_profile(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Option<leviculum_core::transport::LinkProfile> {
        self.inner
            .lock_recover()
            .next_hop_link_profile(dest_hash.as_bytes())
    }

    /// Get the number of known paths
    pub fn path_count(&self) -> usize {
        self.inner.lock_recover().path_count()
    }

    /// Read the current monotonic-clock value (milliseconds since
    /// NodeCore construction).
    ///
    /// Exposed to let observability surfaces convert
    /// `PathTableExport.expires_ms` / `RateTableExport.blocked_until_ms`
    /// (both monotonic) into wall-clock projections by anchoring
    /// against `std::time::SystemTime::now()` at call time.
    pub fn now_ms(&self) -> u64 {
        self.inner.lock_recover().now_ms()
    }

    /// Snapshot every known path-table entry.
    ///
    /// Returns owned `PathTableExport` clones — the inner storage map
    /// is unlocked before the result returns to the caller, so no
    /// mutex-borrowed references escape. Intended for downstream
    /// observability surfaces (routing-table inspectors, federation
    /// diagnostics). Snapshot reflects the table at call time; entries
    /// may be evicted by subsequent expiry sweeps.
    pub fn path_table_entries(&self) -> Vec<leviculum_core::transport::PathTableExport> {
        self.inner.lock_recover().path_table_entries()
    }

    /// Snapshot every announce-rate-table entry.
    ///
    /// Returns owned `RateTableExport` clones; same deep-clone /
    /// mutex-release contract as [`Self::path_table_entries`]. Used by
    /// operator tools that need to inspect per-source announce
    /// frequency / ban state.
    pub fn rate_table_entries(&self) -> Vec<leviculum_core::transport::RateTableExport> {
        self.inner.lock_recover().rate_table_entries()
    }

    /// Look up a single path entry by destination hash.
    ///
    /// Returns a cloned `PathEntry` (no mutex-borrowed reference
    /// escapes) or `None` when the destination is unknown.
    pub fn get_path_clone(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
    ) -> Option<leviculum_core::storage_types::PathEntry> {
        self.inner
            .lock_recover()
            .get_path_clone(dest_hash.as_bytes())
    }

    /// Drop a specific path entry by destination hash.
    ///
    /// Returns `true` if the entry existed and was removed, `false`
    /// when it was not present. The local path cache only — does
    /// not emit any wire-level invalidation packet.
    pub fn remove_path(&self, dest_hash: &leviculum_core::DestinationHash) -> bool {
        self.inner.lock_recover().remove_path(dest_hash.as_bytes())
    }

    /// Drop every path whose `next_hop` matches the supplied transport
    /// identity hash.
    ///
    /// Local cache surgery only, mirroring the rnsd RPC drop-all-via
    /// semantics: no wire-level invalidation is emitted.
    ///
    /// Returns the count of paths removed. Useful when a transport
    /// peer is known to be down: the caller bulk-evicts every path
    /// routed via that peer in a single call rather than iterating
    /// the table and calling [`Self::remove_path`] per entry.
    pub fn drop_all_paths_via(&self, via_hash: &leviculum_core::DestinationHash) -> usize {
        self.inner
            .lock_recover()
            .drop_all_paths_via(via_hash.as_bytes())
    }

    /// Get transport statistics (packets sent, received, forwarded, dropped)
    pub fn transport_stats(&self) -> leviculum_core::transport::TransportStats {
        self.inner.lock_recover().transport_stats()
    }

    /// The route rule interface `id` runs under (Codeberg #230): the
    /// `path_choice` override when one is set, otherwise what the
    /// interface's medium declared. Crate-only, for the registration tests.
    /// Takes the core lock: never from a `CoreProcessor` hook.
    #[cfg(all(test, feature = "serial"))]
    pub(crate) fn interface_path_choice(
        &self,
        id: InterfaceId,
    ) -> leviculum_core::transport::PathChoice {
        self.inner.lock_recover().interface_path_choice(id.0)
    }

    /// A read-only snapshot of every interface: its name and online status
    /// from the core, joined with the byte counters tracked by the I/O tasks.
    /// Additive; built for diagnostics (an `rnstatus`-style interface view).
    pub fn interface_stats(&self) -> Vec<InterfaceStatusSnapshot> {
        use std::sync::atomic::Ordering;
        // Take the core's name/status list first, then release that lock before
        // touching the counters map, so the two locks never nest.
        let entries = { self.inner.lock_recover().interface_stats() };
        let bytes = self.iface_stats_map.lock_recover();
        entries
            .into_iter()
            .map(|e| {
                // Online state lives on the shared counters, flipped by the
                // owning interface task at its connect boundaries (L-0020).
                // A missing entry falls back to `true`, preserving the
                // pre-#56 behavior for any caller-side mismatch.
                let (rx_bytes, tx_bytes, online) = bytes
                    .get(&e.id)
                    .map(|c| {
                        (
                            c.rx_bytes.load(Ordering::Relaxed),
                            c.tx_bytes.load(Ordering::Relaxed),
                            c.is_online(),
                        )
                    })
                    .unwrap_or((0, 0, true));
                InterfaceStatusSnapshot {
                    interface_id: leviculum_core::transport::InterfaceId(e.id),
                    name: e.name,
                    is_local_client: e.is_local_client,
                    online,
                    rx_bytes,
                    tx_bytes,
                    held_announces: e.held_announces,
                    burst_active: e.burst_active,
                    circuit_open: bytes
                        .get(&e.id)
                        .map(|c| c.circuit_open.load(Ordering::Relaxed))
                        .unwrap_or(false),
                    shed_packets: bytes
                        .get(&e.id)
                        .map(|c| c.shed_packets.load(Ordering::Relaxed))
                        .unwrap_or(0),
                    configured_bitrate: e.configured_bitrate,
                    kind: e.kind,
                    refused_packets: bytes.get(&e.id).map_or(0, |c| c.refused_packets()),
                }
            })
            .collect()
    }

    /// **Reconnect one TCP client interface now** (leviculum#84): the host
    /// knows the network changed (Android ConnectivityManager, iOS
    /// NWPathMonitor, netlink) before TCP can notice a dead socket.
    ///
    /// The interface drops its current socket, re-resolves its configured
    /// host and dials again at once, bypassing any reconnect backoff. The
    /// connect that follows runs the ordinary reconnect path: the driver's
    /// interface-up handling re-announces local destinations on it, and a
    /// tunnel-capable client re-runs the tunnel synthesize. A kick that lands
    /// while a connect is already in flight takes effect right after it.
    ///
    /// Returns `false`, and changes nothing, when `id` is not a reconnecting
    /// TCP client (a server-accepted connection, UDP, an RNode, an unknown
    /// id). Takes no core lock.
    pub fn reconnect_interface(&self, id: InterfaceId) -> bool {
        self.iface_stats_map
            .lock_recover()
            .get(&id.0)
            .is_some_and(|c| c.kick_reconnect())
    }

    /// **Reconnect every TCP client interface now** (leviculum#84): what
    /// [`reconnect_interface`](Self::reconnect_interface) does, for each
    /// reconnecting TCP client. Returns how many were asked. Takes no core
    /// lock.
    pub fn reconnect_all_clients(&self) -> usize {
        self.iface_stats_map
            .lock_recover()
            .values()
            .filter(|c| c.kick_reconnect())
            .count()
    }

    /// The bound socket addresses of this node's TCP server listeners, in
    /// daemon start order. Each listener binds synchronously during
    /// `start()`, so after a successful start the list is complete. A server
    /// configured with port 0 reports the kernel-assigned port here — the
    /// caller binds `:0` and reads the chosen port back instead of probing a
    /// free port up front and racing every co-tenant for the re-bind
    /// (Codeberg #221).
    ///
    /// The shared instance's own loopback listener under
    /// `shared_instance_type = tcp` is not a TCP server interface and is not
    /// listed.
    pub fn tcp_listen_addrs(&self) -> Vec<std::net::SocketAddr> {
        let inv = self.inventory.lock_recover();
        inv.listeners()
            .filter(|(_, row)| row.identity.type_name != "LocalServerInterface")
            .filter(|(_, row)| row.identity.type_name != "WebSocketServerInterface")
            .filter_map(|(_, row)| row.bound_addr)
            .collect()
    }

    /// Change the announce bandwidth cap on a registered interface at runtime.
    ///
    /// `cap_percent` is the share (1..=100) of the interface's bandwidth the
    /// throttler is allowed to spend on announces. Returns `false` if the
    /// interface has no cap entry (unlimited bitrate, or unknown id) or the
    /// percentage is out of range; the existing queue and next-allowed-at
    /// timestamp carry over so the change takes effect on the next scheduling.
    pub fn set_interface_announce_cap(
        &self,
        iface_id: leviculum_core::transport::InterfaceId,
        cap_percent: u32,
    ) -> bool {
        self.inner
            .lock_recover()
            .set_interface_announce_cap(iface_id.0, cap_percent)
    }

    /// Get link statistics for a link
    pub fn link_stats(
        &self,
        link_id: &leviculum_core::link::LinkId,
    ) -> Option<leviculum_core::node::LinkStats> {
        self.inner.lock_recover().link_stats(link_id)
    }

    /// Announce a registered destination on all interfaces
    ///
    /// Builds the announce packet and queues it as a Broadcast action.
    /// The event loop dispatches the action on the next iteration.
    ///
    /// # Arguments
    /// * `dest_hash` - Hash of the registered destination to announce
    /// * `app_data` - Optional application data to include in the announce
    pub async fn announce_destination(
        &self,
        dest_hash: &leviculum_core::DestinationHash,
        app_data: Option<&[u8]>,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let output = self
                .inner
                .lock_recover()
                .announce_destination(dest_hash, app_data)?;
            Ok(((), output))
        })
        .await
    }

    /// +ciris (CIRISEdge#1243): put the last announce of every own destination
    /// on this node's other lines as well, the same packet
    /// ([`NodeCore::repeat_own_announces`](leviculum_core::node::NodeCore::repeat_own_announces)).
    /// The node does it by itself for a connection it dialled that is back; a
    /// host calls it once an interface it spawned ([`Self::spawn_tcp_client`])
    /// is up. Returns how many were repeated. Takes the core lock: never from a
    /// `CoreProcessor` hook.
    pub async fn repeat_own_announces(&self) -> Result<usize, Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok(self.inner.lock_recover().repeat_own_announces())
        })
        .await
    }

    /// Close a link gracefully
    ///
    /// Sends a LINKCLOSE packet to the peer and removes the link.
    ///
    /// # Arguments
    /// * `link_id` - The link ID of the link to close
    pub async fn close_link(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.close_link(link_id)))
        })
        .await
    }

    /// Send one plain data packet on an established link, without Channel
    /// framing: Python's `RNS.Packet(link, data).send()`, what a protocol
    /// that frames its own messages per packet reads on the far side (an
    /// RRC hub's `packet_callback`, #232). `data` must fit the link's MDU.
    ///
    /// See [`NodeCore::send_packet_on_link()`]. Returns the packet hash.
    /// Takes the core lock while it builds the packet: a task beside the
    /// node calls it, never a `CoreProcessor` hook.
    pub async fn send_link_packet(&self, link_id: &LinkId, data: &[u8]) -> Result<[u8; 32], Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(inner.send_packet_on_link(link_id, data)?)
        })
        .await
    }

    /// Identify our identity to the link peer.
    ///
    /// See [`NodeCore::identify_link()`] for protocol details.
    pub async fn identify_link(
        &self,
        link_id: &LinkId,
        identity: &leviculum_core::Identity,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.identify_link(link_id, identity)?))
        })
        .await
    }

    /// +ciris (leviculum#70): try to move a link onto a direct UDP path.
    ///
    /// Resolves the configured facilitator (`probe_addr`), learns this
    /// node's public address from it, and asks the peer to do the same and
    /// punch. The result arrives as `NodeEvent::DirectLinkEstablished` or
    /// `NodeEvent::DirectLinkFailed`; until then, and on failure, the link
    /// keeps its current path.
    ///
    /// Only call this for a peer known to speak the upgrade (leviculum or
    /// rns-rs). A Python RNS peer cannot skip the request, and every later
    /// channel message on the link stalls behind it.
    pub async fn propose_direct_link(&self, link_id: &LinkId) -> Result<(), Error> {
        self.propose_direct_link_with(link_id, None).await
    }

    /// [`propose_direct_link`](Self::propose_direct_link) carrying opaque
    /// bytes for the peer's host (+ciris, leviculum#88; CIRIS: the
    /// requester's signed contact grant). A peer whose policy is `AskHost`
    /// sees them in `NodeEvent::DirectLinkRequested::host_payload`; leviculum
    /// never reads them.
    pub async fn propose_direct_link_with(
        &self,
        link_id: &LinkId,
        host_payload: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let none = || Error::DirectLink(leviculum_core::node::DirectLinkError::NoFacilitator);
        if !self.facilitators.configured() {
            return Err(none());
        }
        // Kept resolved by the event loop; looked up here only before its
        // first pass ended.
        if self.facilitators.resolved().is_empty() {
            self.facilitators.resolve().await;
        }
        let (facilitator, protocol) = *self.facilitators.resolved().first().ok_or_else(none)?;
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut core = self.inner.lock_recover();
            let mut config = core.direct_link_config();
            config.facilitator = Some(facilitator);
            config.protocol = protocol;
            core.set_direct_link_config(config);
            Ok(((), core.propose_direct_link_with(link_id, host_payload)?))
        })
        .await
    }

    /// [`propose_direct_link_with`](Self::propose_direct_link_with), asking
    /// `facilitator` (`host:port`, RNSP) for this proposal, before the
    /// configured ones and also where none is configured (+ciris,
    /// leviculum#87; CIRIS: a server this node holds a link to right now). A
    /// name is looked up once, here: the retries of this proposal ask the same
    /// address. Only name one this node knows itself (CC 5.4.6), never one a
    /// peer named.
    ///
    /// Fails with [`Error::DirectLink`] (`NoFacilitator`) when the name does
    /// not resolve. Takes the core lock.
    pub async fn propose_direct_link_via(
        &self,
        link_id: &LinkId,
        facilitator: &str,
        host_payload: Option<Vec<u8>>,
    ) -> Result<(), Error> {
        let addr = crate::direct_link::resolve_facilitator(facilitator)
            .await
            .map_err(|e| {
                tracing::warn!("direct link: the facilitator named for a proposal: {e}");
                Error::DirectLink(leviculum_core::node::DirectLinkError::NoFacilitator)
            })?;
        let named = Some((addr, leviculum_core::direct_link::ProbeProtocol::Rnsp));
        self.facilitators.put_to_use();
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut core = self.inner.lock_recover();
            Ok((
                (),
                core.propose_direct_link_via(link_id, named, host_payload)?,
            ))
        })
        .await
    }

    /// +ciris: replace this node's own facilitators (`host:port`, RNSP), in the
    /// order they are asked, on a running node: at most
    /// [`crate::direct_link::MAX_FACILITATORS`], the rest are left out. An empty
    /// list brings back the `facilitator` and `facilitator2` of the settings.
    /// Only ones this node knows itself (CC 5.4.6), never one a peer named.
    /// Running sessions keep the one they asked.
    pub fn set_direct_link_facilitators(&self, facilitators: &[String]) {
        self.facilitators.replace(facilitators);
    }

    /// +ciris (leviculum#70): the direct interface a link travels over, if
    /// an upgrade moved it onto one.
    pub fn direct_link_interface(&self, link_id: &LinkId) -> Option<usize> {
        self.inner.lock_recover().direct_link_interface(link_id)
    }

    /// +ciris (leviculum#82): accept the peer's held upgrade request on
    /// `link_id` (`direct_connect_policy = ask_host`, after a
    /// `NodeEvent::DirectLinkRequested`). The establishment flow starts; its
    /// outcome arrives as `DirectLinkEstablished` or `DirectLinkFailed`.
    pub async fn accept_direct_link(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok(((), self.inner.lock_recover().accept_direct_link(link_id)?))
        })
        .await
    }

    /// +ciris (leviculum#82): refuse the peer's held upgrade request on
    /// `link_id`. The peer's proposal ends `Rejected`; this node probed and
    /// sent nothing about its address.
    pub async fn reject_direct_link(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok(((), self.inner.lock_recover().reject_direct_link(link_id)?))
        })
        .await
    }

    /// +ciris: [`Self::reject_direct_link`] with the reason the peer is told.
    /// Takes the core lock.
    pub async fn reject_direct_link_as(
        &self,
        link_id: &LinkId,
        refusal: leviculum_core::node::DirectLinkRefusal,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok((
                (),
                self.inner
                    .lock_recover()
                    .reject_direct_link_as(link_id, refusal)?,
            ))
        })
        .await
    }

    /// +ciris: the host's yes to a `NodeEvent::DirectLinkAddressDue`
    /// (`NodeCore::show_direct_link_address`). Takes the core lock.
    pub async fn show_direct_link_address(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok((
                (),
                self.inner
                    .lock_recover()
                    .show_direct_link_address(link_id)?,
            ))
        })
        .await
    }

    /// +ciris: end the attempt running on `link_id` now, the probe and an
    /// address not yet sent included (`NodeCore::end_direct_link_attempt`).
    /// Takes the core lock.
    pub async fn end_direct_link_attempt(
        &self,
        link_id: &LinkId,
        refusal: leviculum_core::node::DirectLinkRefusal,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok((
                (),
                self.inner
                    .lock_recover()
                    .end_direct_link_attempt(link_id, refusal)?,
            ))
        })
        .await
    }

    /// +ciris (leviculum#83): move `link_id` off its direct interface and back
    /// onto its relayed one now, as core does when the link goes stale on the
    /// direct path, for a host whose liveness signal sees a dead path sooner.
    /// The peer is nudged over the relay; `DirectLinkLost` fires once; the
    /// re-proposal cooldown applies. A link that is not direct is an error and
    /// nothing changes.
    pub async fn retire_direct_link(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            Ok(((), self.inner.lock_recover().retire_direct_link(link_id)?))
        })
        .await
    }

    /// +ciris (third review, the gate): the host's trust decision for one
    /// link: may a punch on it escalate (knocks, spray, birthday sockets)?
    /// `None` returns the link to the default rule (see
    /// `NodeCore::direct_link_escalation_allowed`). Takes the core lock.
    pub fn set_direct_link_escalation(&self, link_id: &LinkId, allowed: Option<bool>) {
        self.inner
            .lock_recover()
            .set_direct_link_escalation(link_id, allowed);
    }

    /// Turn the background retry of this node's failed direct-link
    /// proposals off or back on (+ciris; on by default). A proposal that
    /// failed on the punch, a timeout, the probe, a busy peer or a crossing,
    /// or a direct path lost, is proposed again after `RETRY_BACKOFF_MS` (1,
    /// 2, 5, 10, 15, 15 min, up to a quarter longer), with the same payload;
    /// a refusal or [`retire_direct_link`](Self::retire_direct_link) ends it. Off, a
    /// failed upgrade stays failed until the host proposes again. Takes the
    /// core lock.
    pub fn set_direct_link_retry(&self, enabled: bool) {
        self.inner.lock_recover().set_direct_link_retry(enabled);
    }

    /// +ciris (leviculum#113): the host vouches that the party at the far
    /// end of `link_id` is alive now, on cryptographic evidence it verified
    /// itself (a frame signed by that party's key that arrived on another
    /// link). Feeds the channel's hold for late acks exactly as an
    /// authenticated packet on the link would; never past the link's stale
    /// bound, never for a closed link (`false`). The contract and the
    /// transition are on `NodeCore::note_peer_evidence`. Takes the core
    /// lock, once per call, as a received packet does; calls within 100 ms
    /// of the last recorded one return at once.
    pub fn note_peer_evidence(&self, link_id: &LinkId) -> bool {
        let mut inner = self.inner.lock_recover();
        let now_ms = inner.now_ms();
        inner.note_peer_evidence(link_id, now_ms)
    }

    /// Get the remote identity for a link, if the peer has identified.
    pub fn get_remote_identity(&self, link_id: &LinkId) -> Option<leviculum_core::Identity> {
        let inner = self.inner.lock_recover();
        inner.get_remote_identity(link_id).cloned()
    }

    // Request/Response API
    /// Register a request handler for a given path on a destination.
    pub fn register_request_handler(
        &self,
        destination_hash: leviculum_core::DestinationHash,
        path: &str,
        policy: leviculum_core::RequestPolicy,
    ) {
        let mut inner = self.inner.lock_recover();
        inner.register_request_handler(destination_hash, path, policy);
    }

    /// Remove the request handler for `path`, returning whether one was
    /// registered.
    ///
    /// Requests to a path with no handler are dropped silently, which is what
    /// a served page disappearing has to look like: the protocol has no 404,
    /// so the client sees a clean timeout.
    pub fn deregister_request_handler(
        &self,
        destination_hash: leviculum_core::DestinationHash,
        path: &str,
    ) -> bool {
        let mut inner = self.inner.lock_recover();
        inner.deregister_request_handler(&destination_hash, path)
    }

    /// Send a request on an established link.
    ///
    /// Returns the request_id identifying this request.
    pub async fn send_request(
        &self,
        link_id: &LinkId,
        path: &str,
        data: Option<&[u8]>,
        timeout_ms: Option<u64>,
    ) -> Result<[u8; 16], Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            inner
                .send_request(link_id, path, data, timeout_ms)
                .map_err(Error::Request)
        })
        .await
    }

    /// Answer a [`NodeEvent::RequestReceived`] — the reply half of
    /// [`register_request_handler`](Self::register_request_handler). Pass the
    /// `link_id` and `request_id` the event carried.
    ///
    /// `response_data` must be exactly one valid msgpack-encoded value. If it
    /// does not fit the link MDU this returns
    /// [`RequestError::PayloadTooLarge`](leviculum_core::RequestError); answer
    /// oversized bodies with
    /// [`send_response_resource`](Self::send_response_resource).
    ///
    /// # What the outcome means (leviculum#55, pinned by
    /// `tests/request_response_contract.rs`)
    ///
    /// - **`Ok(())` means handed to the link, NOT delivered.** If the peer
    ///   has vanished but this node has not yet processed the link's death,
    ///   the reply is accepted here and goes nowhere. A responder must not
    ///   read `Ok` as proof the requester got the bytes — nothing at this
    ///   layer can promise that.
    /// - **Once the link is known dead** (closed here, or a `LinkClosed`
    ///   processed) a reply is refused with
    ///   [`RequestError::LinkNotFound`](leviculum_core::RequestError) rather
    ///   than silently accepted — so a serve loop that outlives its peers
    ///   gets a typed signal as soon as one is available.
    /// - **Replying twice for one `request_id` is accepted**, not an error:
    ///   a retrying responder needs no bookkeeping to stay safe, though the
    ///   requester may then see the response more than once.
    pub async fn send_response(
        &self,
        link_id: &LinkId,
        request_id: &[u8; 16],
        response_data: &[u8],
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            let output = inner
                .send_response(link_id, request_id, response_data)
                .map_err(Error::Request)?;
            Ok(((), output))
        })
        .await
    }

    /// Answer a received request with a response Resource, for responses
    /// larger than the link MDU. Use after [`send_response`](Self::send_response)
    /// returns [`RequestError`](leviculum_core::RequestError)`::PayloadTooLarge`.
    /// The `[request_id, response]` msgpack wrapper is added internally; pass
    /// the raw response value bytes as `response_data`.
    ///
    /// `response_data` must be exactly one valid msgpack-encoded value.
    pub async fn send_response_resource(
        &self,
        link_id: &LinkId,
        request_id: &[u8; 16],
        response_data: &[u8],
    ) -> Result<(), Error> {
        self.send_response_resource_with(link_id, request_id, response_data, true)
            .await
    }

    /// [`send_response_resource`](Self::send_response_resource), saying
    /// whether the resource may be compressed: `false` for a responder whose
    /// requesters include boards, which link no decompressor and refuse a
    /// compressed resource (`NodeCore::send_response_resource_with`, 1459).
    pub async fn send_response_resource_with(
        &self,
        link_id: &LinkId,
        request_id: &[u8; 16],
        response_data: &[u8],
        compress: bool,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let (_resource_hash, output) = {
                let mut inner = self.inner.lock_recover();
                inner
                    .send_response_resource_with(link_id, request_id, response_data, compress)
                    .map_err(Error::Resource)?
            };
            self.completions.note_send_began(*link_id);
            Ok(((), output))
        })
        .await
    }

    /// Send a file-style response to a received request: a response Resource
    /// carrying the RAW bytes plus msgpack-encoded `metadata`, with no
    /// `[request_id, response]` wrapper — the wire form NomadNet's
    /// `serve_file` uses for `/file/` downloads.
    pub async fn send_file_response(
        &self,
        link_id: &LinkId,
        request_id: &[u8; 16],
        data: &[u8],
        metadata: &[u8],
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let (_resource_hash, output) = {
                let mut inner = self.inner.lock_recover();
                inner
                    .send_file_response(link_id, request_id, data, metadata)
                    .map_err(Error::Resource)?
            };
            self.completions.note_send_began(*link_id);
            Ok(((), output))
        })
        .await
    }

    // Resource Transfer API
    /// Initiate a resource transfer on an established link.
    ///
    /// Returns the resource hash identifying this transfer. The ADV packet is
    /// queued and dispatched by the event loop immediately.
    ///
    /// # Arguments
    /// * `link_id` - The link to send over (must be Active)
    /// * `data` - The application data to transfer
    /// * `metadata` - Optional metadata bytes, must be msgpack-encoded by the
    ///   caller (Python's Resource constructor calls `umsgpack.packb(metadata)`)
    pub async fn send_resource(
        &self,
        link_id: &LinkId,
        data: &[u8],
        metadata: Option<&[u8]>,
        auto_compress: bool,
    ) -> Result<[u8; 32], Error> {
        // Phased so the CPU-heavy resource build — bz2 compress, bulk token
        // encrypt, full/map hashing — runs OUTSIDE the node mutex
        // (leviculum#29). Before this split, a round-sized send_resource held
        // the one lock for the whole build, blocking every inbound
        // decrypt/route and every other outbound call for milliseconds at a
        // time. Now the lock is held only to snapshot params and to install
        // the finished transfer.
        //
        // If the link re-keys mid-build (#66), commit refuses the stale
        // ciphertext with LinkStateChanged; rebuild once against fresh params.
        let mut attempts = 0;
        loop {
            let params = {
                let inner = self.inner.lock_recover();
                inner
                    .resource_send_params(link_id)
                    .map_err(Error::Resource)?
            };
            let prepared = leviculum_core::resource::prepare_resource_send(
                &params,
                data,
                metadata,
                auto_compress,
                &mut rand_core::OsRng,
            )
            .map_err(Error::Resource)?;
            let committed = dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
                let (resource_hash, output) = {
                    let mut inner = self.inner.lock_recover();
                    inner
                        .commit_resource_send(prepared)
                        .map_err(Error::Resource)?
                };
                self.completions.note_send_began(*link_id);
                Ok((resource_hash, output))
            })
            .await;
            match committed {
                Err(Error::Resource(leviculum_core::resource::ResourceError::LinkStateChanged))
                    if attempts == 0 =>
                {
                    attempts += 1;
                    continue;
                }
                result => return result,
            }
        }
    }

    /// Set the resource acceptance strategy for a link.
    ///
    /// # Arguments
    /// * `link_id` - The link to configure
    /// * `strategy` - The acceptance strategy (AcceptNone, AcceptAll, AcceptApp)
    pub fn set_resource_strategy(
        &self,
        link_id: &LinkId,
        strategy: leviculum_core::resource::ResourceStrategy,
    ) -> Result<(), Error> {
        self.inner
            .lock_recover()
            .set_resource_strategy(link_id, strategy)
            .map_err(Error::Resource)
    }

    /// Accept a pending resource advertisement on a link.
    ///
    /// Call this after receiving a `NodeEvent::ResourceAdvertised` event.
    pub async fn accept_resource(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.accept_resource(link_id).map_err(Error::Resource)?))
        })
        .await
    }

    /// Reject a pending resource advertisement on a link.
    ///
    /// Call this after receiving a `NodeEvent::ResourceAdvertised` event.
    pub async fn reject_resource(&self, link_id: &LinkId) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            Ok(((), inner.reject_resource(link_id).map_err(Error::Resource)?))
        })
        .await
    }

    /// Send a single (fire-and-forget) packet to a destination
    ///
    /// Builds an unreliable data packet addressed to `dest_hash` and queues it
    /// for dispatch. A path to the destination must already be known.
    ///
    /// # Arguments
    /// * `dest_hash` - The destination hash to send to
    /// * `data` - The data to send (must fit in a single packet)
    ///
    /// # Returns
    /// The truncated packet hash, usable for tracking delivery proofs.
    pub async fn send_single_packet(
        &self,
        dest_hash: &DestinationHash,
        data: &[u8],
    ) -> Result<[u8; TRUNCATED_HASHBYTES], Error> {
        let first_hop_timeout_ms = self.shared_instance_first_hop_timeout_ms(dest_hash).await;
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            // Python prices the receipt with the daemon's answer
            // (Packet.py:433-434); the core takes it before the send.
            if let Some(ms) = first_hop_timeout_ms {
                inner.record_shared_instance_first_hop_timeout(dest_hash, ms);
            }
            Ok(inner.send_single_packet(dest_hash, data)?)
        })
        .await
    }

    /// Send a delivery proof for a previously received packet, after a
    /// `PacketProofRequested` event under `ProofStrategy::App`. Additive: built
    /// on the core `send_proof`, dispatched like the other send paths.
    pub async fn send_proof(
        &self,
        packet_hash: &[u8; 32],
        dest_hash: &DestinationHash,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut inner = self.inner.lock_recover();
            let output = inner
                .send_proof(packet_hash, dest_hash)
                .map_err(|e| match e {
                    leviculum_core::transport::TransportError::NoPath => {
                        Error::Send(leviculum_core::SendError::NoPath)
                    }
                    other => Error::Config(format!("proof send failed: {other:?}")),
                })?;
            Ok(((), output))
        })
        .await
    }

    /// Create a PacketSender for a destination
    ///
    /// Returns a self-contained handle for sending single packets.
    /// No path or destination validation, errors are reported on send().
    pub fn packet_sender(&self, dest_hash: &DestinationHash) -> PacketSender {
        PacketSender::new(
            *dest_hash,
            Arc::clone(&self.inner),
            self.action_dispatch_tx(),
            self.shared_instance_client(),
        )
    }

    /// Return a diagnostic dump of all protocol state memory usage: the core
    /// census, then every interface that publishes a census of its own tables
    /// (597) as a `--- <kind>/<iface> ---` section, counted into the
    /// `=== Total estimated ===` line.
    pub fn diagnostic_dump(&self) -> String {
        // The counters map first, released before the node lock, so the two
        // locks never nest (the order `interface_stats` keeps too).
        let published: Vec<(usize, crate::interfaces::census::InterfaceCensus)> = self
            .iface_stats_map
            .lock_recover()
            .iter()
            .filter_map(|(id, counters)| counters.census().map(|c| (*id, c)))
            .collect();
        let inner = self.inner.lock_recover();
        let sections: Vec<crate::interfaces::census::CensusSection> = published
            .into_iter()
            .map(|(id, census)| crate::interfaces::census::CensusSection {
                kind: inner.interface_kind(id).as_str(),
                iface: inner
                    .interface_name(id)
                    .map_or_else(|| id.to_string(), str::to_string),
                census,
            })
            .collect();
        let core_dump = inner.diagnostic_dump();
        drop(inner);
        crate::interfaces::census::splice_into_dump(core_dump, &sections)
    }

    /// Check if transport mode (relay/routing) is enabled
    pub fn is_transport_enabled(&self) -> bool {
        self.inner
            .lock_recover()
            .transport_config()
            .enable_transport
    }

    /// The node-wide announce-rate fill (`default_ar_*`), which the reporting
    /// side of a listener resolves its row from as the core does.
    fn default_announce_rate(&self) -> leviculum_core::transport::AnnounceRateConfig {
        self.inner
            .lock_recover()
            .transport_config()
            .default_announce_rate
            .clone()
    }

    /// Get the number of discovered AutoInterface peers
    ///
    /// Returns 0 if no AutoInterface is configured.
    pub fn auto_interface_peer_count(&self) -> usize {
        self.auto_peer_count.total()
    }

    // Completion futures (leviculum#42). The awaited send variants register
    // interest AFTER the core commit releases the node lock and BEFORE the
    // TickOutput is handed to the event loop: only the event loop can produce
    // the outcome, and it cannot act on a dispatch it has not received, so
    // the outcome can never precede the registration (register-before-
    // dispatch). The after-the-fact await_* variants are mirror/ring-backed.

    /// [`connect`](Self::connect) plus a future for the establishment proof.
    ///
    /// Race-free by construction: the waiter is registered before the link
    /// request is dispatched, so `LinkEstablished` cannot be missed. The
    /// future resolves `Err(CompletionError::LinkClosed)` if the link dies
    /// first (timeout, refusal) and `Err(NodeStopped)` on node stop — it
    /// never hangs on a dead link. It is `tokio::select!`/cancel-safe
    /// (dropping it unregisters the waiter). The caller owns any wall-clock
    /// bound: wrap it in `tokio::time::timeout`.
    pub async fn connect_awaited(
        &self,
        dest_hash: &DestinationHash,
        dest_signing_key: &[u8; 32],
    ) -> Result<(LinkHandle, LinkEstablishedFuture), Error> {
        let first_hop_timeout_ms = self.shared_instance_first_hop_timeout_ms(dest_hash).await;
        let (link_id, established) =
            dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
                let (link_id, _was_routed, output) = {
                    let mut inner = self.inner.lock_recover();
                    inner.connect_with_first_hop_timeout(
                        *dest_hash,
                        dest_signing_key,
                        first_hop_timeout_ms,
                    )?
                };
                let established = self.completions.register_link_established(link_id);
                Ok(((link_id, established), output))
            })
            .await?;
        Ok((
            LinkHandle::new(link_id, Arc::clone(&self.inner), self.action_dispatch_tx())
                .with_egress(Arc::clone(&self.egress)),
            established,
        ))
    }

    /// [`send_resource`](Self::send_resource) plus a future for the
    /// sender-side transfer outcome (the peer's completion proof).
    ///
    /// The waiter is registered between the core commit and the dispatch; a
    /// concurrent tick killing the link inside that microgap is caught by
    /// the register-time check against the recently-closed ring, under the
    /// same mutex observation takes. Resolves `Err(Resource)` on transfer
    /// failure and `Err(LinkClosed)` if the link dies with the transfer in
    /// flight and core reports only the link's death — typed either way,
    /// never a hang. Cancel-safe; the caller owns timeouts.
    pub async fn send_resource_awaited(
        &self,
        link_id: &LinkId,
        data: &[u8],
        metadata: Option<&[u8]>,
        auto_compress: bool,
    ) -> Result<([u8; 32], ResourceSentFuture), Error> {
        // Same phased build as send_resource (leviculum#29): CPU work
        // off-lock, one rebuild on a mid-build re-key (#66).
        let mut attempts = 0;
        loop {
            let params = {
                let inner = self.inner.lock_recover();
                inner
                    .resource_send_params(link_id)
                    .map_err(Error::Resource)?
            };
            let prepared = leviculum_core::resource::prepare_resource_send(
                &params,
                data,
                metadata,
                auto_compress,
                &mut rand_core::OsRng,
            )
            .map_err(Error::Resource)?;
            let committed = dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
                let (resource_hash, output) = {
                    let mut inner = self.inner.lock_recover();
                    inner
                        .commit_resource_send(prepared)
                        .map_err(Error::Resource)?
                };
                self.completions.note_send_began(*link_id);
                let sent = self
                    .completions
                    .register_resource_sent(resource_hash, *link_id);
                Ok(((resource_hash, sent), output))
            })
            .await;
            match committed {
                Err(Error::Resource(leviculum_core::resource::ResourceError::LinkStateChanged))
                    if attempts == 0 =>
                {
                    attempts += 1;
                    continue;
                }
                result => return result,
            }
        }
    }

    /// [`send_request`](Self::send_request) plus a future for the response.
    ///
    /// The waiter is registered between the core commit and the dispatch
    /// (same microgap closure as
    /// [`send_resource_awaited`](Self::send_resource_awaited)). Resolves
    /// `Err(RequestTimedOut)` on the in-protocol timeout and
    /// `Err(LinkClosed)` if the link dies first — never a hang. Cancel-safe;
    /// the caller owns any additional wall-clock bound.
    ///
    /// A request past the link MDU travels as a request Resource, as the
    /// reference's `Link.request()` sends it
    /// (`reference/Reticulum/RNS/Link.py:514-517`): a photo handed to a
    /// home node's `/send`, say. Its id is then the hash of the packed
    /// request, and the response resolves the future the same way.
    pub async fn send_request_awaited(
        &self,
        link_id: &LinkId,
        path: &str,
        data: Option<&[u8]>,
        timeout_ms: Option<u64>,
    ) -> Result<([u8; 16], RequestResponseFuture), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let (request_id, output) = {
                let mut inner = self.inner.lock_recover();
                match inner.send_request(link_id, path, data, timeout_ms) {
                    Ok(sent) => sent,
                    Err(leviculum_core::RequestError::PayloadTooLarge) => {
                        let (request_id, _resource_hash, output) = inner
                            .send_request_resource(link_id, path, data, timeout_ms)
                            .map_err(Error::Resource)?;
                        (request_id, output)
                    }
                    Err(error) => return Err(Error::Request(error)),
                }
            };
            let response = self
                .completions
                .register_request_response(request_id, *link_id);
            Ok(((request_id, response), output))
        })
        .await
    }

    /// Await establishment of a link by id, after the fact.
    ///
    /// Takes NO node lock — neither here nor when polled (upstream
    /// Lew_Palm/leviculum#199: wait paths must not add lock-taking pub fns);
    /// only the leaf completion registry is consulted. A link that is
    /// already established (per the bounded mirror) or recently closed (per
    /// the recent-outcomes ring) resolves immediately.
    ///
    /// An id the node has NEVER issued matches nothing in the waiters map,
    /// the established mirror, or the recent-outcomes ring, so nothing but a
    /// later `LinkClosed` for the passed id, node stop, or the caller's own
    /// timeout resolves it — for a mistyped or foreign id the caller-owned
    /// timeout is the only bound. (The never-hang guarantee covers dead
    /// objects the node knows about, not objects it never knew.)
    pub fn await_link_established(&self, link_id: &LinkId) -> LinkEstablishedFuture {
        self.completions.register_link_established(*link_id)
    }

    /// Await the sender-side outcome of a resource transfer, after the fact.
    ///
    /// Takes NO node lock, here or when polled (upstream #199). `link_id` is
    /// what lets a `LinkClosed` sweep resolve this waiter, so it never hangs
    /// on a dead link. For split (multi-segment) transfers still in flight
    /// the completion is matched by link — each segment carries its own hash
    /// on the wire — so awaiting the hash `send_resource` returned resolves.
    ///
    /// Two honest gaps, both bounded by the caller's own timeout: (1) a hash
    /// the node never sent (or whose outcome already left the bounded
    /// recent-outcomes ring) matches nothing — only a later `LinkClosed` for
    /// `link_id` or node stop resolves it; (2) a split transfer that already
    /// COMPLETED leaves its ring marker under the final segment's hash, not
    /// the one `send_resource` returned, so a late awaiter parks the same
    /// way. For split transfers prefer [`Self::send_resource_awaited`],
    /// which registers before dispatch and has neither gap.
    pub fn await_resource_sent(
        &self,
        resource_hash: &[u8; 32],
        link_id: &LinkId,
    ) -> ResourceSentFuture {
        self.completions
            .register_resource_sent(*resource_hash, *link_id)
    }

    /// Await the response to a previously sent request, after the fact.
    ///
    /// Takes NO node lock, here or when polled (upstream #199). A response
    /// that was already delivered on the event stream resolves
    /// `Err(CompletionError::AlreadyCompleted)`: response payloads are
    /// deliberately not mirrored (the ring stores markers, never bytes), so
    /// the payload must come from the event stream that already carried it.
    ///
    /// A request id the node never issued matches nothing in the waiters
    /// map or the recent-outcomes ring, so only a later `LinkClosed` for
    /// `link_id`, node stop, or the caller's own timeout resolves it — for
    /// a mistyped/foreign id that timeout is the only bound.
    pub fn await_request_response(
        &self,
        request_id: &[u8; 16],
        link_id: &LinkId,
    ) -> RequestResponseFuture {
        self.completions
            .register_request_response(*request_id, *link_id)
    }

    /// Subscribe a secondary bounded event observer (leviculum#42).
    ///
    /// The tap is fed clones at the dispatch layer, BEFORE the two-plane
    /// sink: it never consumes from or races the primary event receiver, it
    /// sees events the data plane is entitled to drop, and it works on a
    /// daemon-mode node built `without_events()`. A slow tap loses oldest
    /// events (reported via [`TapEvent::Lagged`]); the node never blocks on
    /// it. With no live subscriber the per-event cost is one atomic load.
    pub fn subscribe_events(&self) -> EventTap {
        self.completions.subscribe()
    }
}

// Sans-I/O Event Loop
/// Poll all interface channels with round-robin fairness
///
/// Returns `RecvEvent::Packet` when a complete packet is available, or
/// `RecvEvent::Disconnected` when an interface's incoming channel closes.
/// Returns `Poll::Pending` when no interface has data ready.
///
/// A removal request on `remove_rx` is surfaced as `RecvEvent::Disconnected` so
/// detach and channel-close share one teardown path; it is polled even with an
/// empty registry so removal never wedges behind the pend-forever.
///
/// +ciris: packets of bulk sessions go to those on the way, and what costs a
/// key operation waits behind the rest
/// ([`KeyWork`](crate::interfaces::key_work::KeyWork)), up to
/// [`SORTED_PER_POLL`] of them before the loop's other branches get their
/// turn.
async fn recv_any(
    registry: &mut InterfaceRegistry,
    remove_rx: &mut mpsc::Receiver<InterfaceId>,
) -> RecvEvent {
    let bulk = registry.bulk().cloned();
    std::future::poll_fn(|cx| {
        if let Poll::Ready(Some(id)) = remove_rx.poll_recv(cx) {
            return Poll::Ready(RecvEvent::Disconnected(id, TeardownCause::OperatorRemoved));
        }

        let empty = registry.is_empty();
        let (handles, poll_start, key_work) = registry.handles_mut();
        if let Some((id, pkt)) = key_work.first() {
            return Poll::Ready(RecvEvent::Packet(id, pkt));
        }
        let mut sorter = bulk.as_deref().map(crate::bulk::Hub::sorter);
        let mut sorted = 0;
        if !empty {
            let len = handles.len();
            let mut offset = 0;

            while offset < len {
                let idx = (*poll_start + offset) % len;
                let handle = &mut handles[idx];
                let id = handle.info.id;
                // Closed, and this knows it: to hear it again would cost some of what
                // this task may take in one go.
                let is_over = handle.incoming.is_closed() && handle.incoming.is_empty();
                if is_over && key_work.has_some_of(id) {
                    offset += 1;
                    continue;
                }

                match handle.incoming.poll_recv(cx) {
                    Poll::Ready(Some(pkt)) => {
                        // What the node has to unmask first says nothing here,
                        // and a program on this host is no stranger: what it
                        // sends in a burst waits for the node.
                        let pkt = if handle.egress.masked || handle.info.is_local_client {
                            Some(pkt)
                        } else {
                            let pkt = match sorter.as_mut() {
                                Some(sorter) => sorter.sort(id, pkt),
                                None => Some(pkt),
                            };
                            pkt.and_then(|pkt| key_work.put_aside(id, pkt))
                        };
                        if let Some(pkt) = pkt {
                            *poll_start = (idx + 1) % len;
                            return Poll::Ready(RecvEvent::Packet(id, pkt));
                        }
                        sorted += 1;
                        if sorted == SORTED_PER_POLL {
                            *poll_start = (idx + 1) % len;
                            cx.waker().wake_by_ref();
                            return Poll::Pending;
                        }
                    }
                    // What came in on it before it closed still has its turns, and
                    // no more than those: a thousand link requests in one go would
                    // keep everybody else waiting for 100 ms.
                    Poll::Ready(None) if key_work.has_some_of(id) => offset += 1,
                    Poll::Ready(None) => {
                        *poll_start = (idx + 1) % len;
                        return Poll::Ready(RecvEvent::Disconnected(
                            id,
                            TeardownCause::ChannelClosed,
                        ));
                    }
                    Poll::Pending => offset += 1,
                }
            }
            // This task has had all it may take in one go. From then on each channel
            // says that it is empty, so it asks them again when it is called again.
            if !tokio::task::coop::has_budget_remaining() {
                cx.waker().wake_by_ref();
                return Poll::Pending;
            }
        }
        match key_work.next() {
            Some((id, pkt)) => Poll::Ready(RecvEvent::Packet(id, pkt)),
            None => Poll::Pending,
        }
    })
    .await
}

/// +ciris (leviculum#48): how long the event loop keeps its thread to itself.
///
/// Whatever it wakes waits for that thread: the task that writes to an
/// interface, a host that wants its event, the one that reads what came in and
/// had to stop. Tokio takes the thread from a task after 128 packets, which is
/// 13 ms when each costs a key operation, and never from one that has its
/// packets already.
const LOOP_TURN: Duration = Duration::from_micros(200);

/// Bulk packets [`recv_any`] sorts in one poll: half of what tokio lets a
/// task take before it has to yield, so the loop's other branches are not
/// starved.
const SORTED_PER_POLL: usize = 64;

/// Retire a spawned interface from the reporting inventory (Codeberg #177).
///
/// Called on every disconnect path, BEFORE the counters are dropped from
/// `iface_stats_map`, so the bytes the connection carried stay banked on its
/// listener. The reference gets this for free: a spawned interface increments
/// its parent's `rxb`/`txb` alongside its own (TCPInterface.py:306-308,
/// 327-329) and the parent outlives it, so a listener's totals never fall when
/// a client goes away. Ours has to move them explicitly.
///
/// A departing shared-instance client also frees its slot in the live client
/// count, which is what the reference labels the NEXT client with
/// (LocalInterface.py:355/441).
fn retire_from_inventory(
    inventory: &crate::interfaces::inventory::SharedInventory,
    iface_stats_map: &InterfaceStatsMap,
    local_client_count: &Arc<AtomicUsize>,
    iface_id: usize,
) {
    let (rxb, txb) = {
        let stats = iface_stats_map.lock_recover();
        stats
            .get(&iface_id)
            .map(|c| {
                (
                    c.rx_bytes.load(std::sync::atomic::Ordering::Relaxed),
                    c.tx_bytes.load(std::sync::atomic::Ordering::Relaxed),
                )
            })
            .unwrap_or((0, 0))
    };
    let mut inv = inventory.lock_recover();
    let was_local_client = inv
        .identity(iface_id)
        .is_some_and(|i| i.type_name == "LocalClientInterface");
    inv.remove_spawned(iface_id, rxb, txb);
    drop(inv);
    if was_local_client {
        // `fetch_update` rather than `fetch_sub`: an unmatched retire (a
        // client removed twice through two disconnect paths) must not wrap the
        // counter to usize::MAX and label every later client from there.
        let _ = local_client_count.fetch_update(
            std::sync::atomic::Ordering::Relaxed,
            std::sync::atomic::Ordering::Relaxed,
            |n| Some(n.saturating_sub(1)),
        );
    }
}

// ── leviculum#29 stages 2-3: off-lock inbound precompute ───────────────────

/// One inbound packet plus everything precomputed OFF the node lock for it.
struct PreparedRx {
    iface: InterfaceId,
    /// The peer link the packet arrived through (Codeberg #573), copied
    /// from [`IncomingPacket::peer`]; `None` on single-peer carriers.
    peer: Option<[u8; 16]>,
    data: Vec<u8>,
    pre: leviculum_core::node::PrecomputedRx,
    /// The off-lock decrypt failed against the cached key snapshot — evict it
    /// (most likely a ratchet rotated) and let the in-lock path decrypt.
    evict_decryptor_for: Option<[u8; 16]>,
    /// +ciris: it announces a destination, which did not sign for it.
    forged: bool,
}

/// Inbound crypto class, decided from a header peek (no lock, no decrypt).
enum RxClass {
    /// Ed25519 signature verify — pure function of the bytes.
    Announce,
    /// Single-destination datagram — X25519 ECDH decrypt against a key
    /// snapshot. Carries the destination hash from the header.
    SingleDest([u8; 16]),
    /// Everything else: cheap crypto or state-entangled; stays inline.
    Cheap,
    /// +ciris: numbered by its sender, so nobody asks for its hash.
    Numbered,
}

fn classify_rx(data: &[u8]) -> RxClass {
    use leviculum_core::packet::{HeaderType, PacketContext, PacketHeader};
    // +ciris (leviculum#48): the kinds are told apart in one place.
    use leviculum_core::traffic::Traffic;
    // The header alone, not `Packet::unpack`: it refuses the same frames
    // and does not copy the payload, one allocation per received packet
    // saved (513).
    match PacketHeader::parse(data) {
        Ok(p) => match Traffic::of(&p) {
            Traffic::Announce => RxClass::Announce,
            Traffic::Sealed
                if p.flags.header_type == HeaderType::Type1 && p.context == PacketContext::None =>
            {
                RxClass::SingleDest(p.destination_hash)
            }
            Traffic::Datagram | Traffic::Stream => RxClass::Numbered,
            _ => RxClass::Cheap,
        },
        Err(_) => RxClass::Cheap,
    }
}

/// The no-precompute preparation: just the dedup hash (already off-lock).
fn prepare_cheap(iface: InterfaceId, data: Vec<u8>) -> PreparedRx {
    let pre = leviculum_core::node::PrecomputedRx {
        packet_hash: Some(leviculum_core::packet::packet_hash(&data)),
        ..Default::default()
    };
    prepare_with(iface, data, pre)
}

fn prepare_with(
    iface: InterfaceId,
    data: Vec<u8>,
    pre: leviculum_core::node::PrecomputedRx,
) -> PreparedRx {
    PreparedRx {
        iface,
        peer: None,
        data,
        pre,
        evict_decryptor_for: None,
        forged: false,
    }
}

/// Announce job: hash + full parse + Ed25519 verify, all off-lock. A failed
/// verify passes `announce_verified: false`, so core re-checks and drops the
/// packet exactly as it would have — the memo can only skip REDUNDANT work.
fn precompute_announce(iface: InterfaceId, data: Vec<u8>) -> PreparedRx {
    let packet_hash = leviculum_core::packet::packet_hash(&data);
    let announce_verified = leviculum_core::packet::Packet::unpack(&data)
        .map(|p| leviculum_core::verify_announce_packet(&p))
        .unwrap_or(false);
    PreparedRx {
        iface,
        peer: None,
        data,
        pre: leviculum_core::node::PrecomputedRx {
            packet_hash: Some(packet_hash),
            announce_verified,
            ..Default::default()
        },
        evict_decryptor_for: None,
        forged: !announce_verified,
    }
}

/// Single-destination job: hash + ECDH decrypt against the snapshot, off-lock.
/// The decrypt is self-authenticating (token HMAC), so a success is exactly
/// what the in-lock decrypt would produce; a failure falls back in-lock and
/// evicts the snapshot.
fn precompute_single_dest(
    iface: InterfaceId,
    data: Vec<u8>,
    dest: [u8; 16],
    decryptor: std::sync::Arc<leviculum_core::SingleDestDecryptor>,
) -> PreparedRx {
    let packet_hash = leviculum_core::packet::packet_hash(&data);
    let decrypted = leviculum_core::packet::Packet::unpack(&data)
        .ok()
        .and_then(|p| decryptor.decrypt(p.data.as_slice()));
    let failed = decrypted.is_none();
    let keys_tried = failed.then(|| decryptor.keys().clone()); // +ciris
    PreparedRx {
        iface,
        peer: None,
        data,
        pre: leviculum_core::node::PrecomputedRx {
            packet_hash: Some(packet_hash),
            single_dest_plaintext: decrypted.map(|(plaintext, ratchet_used)| {
                leviculum_core::node::SingleDestPlaintext {
                    dest_hash: dest,
                    plaintext,
                    ratchet_used,
                }
            }),
            keys_tried,
            ..Default::default()
        },
        evict_decryptor_for: failed.then_some(dest),
        forged: false,
    }
}

/// leviculum#52 — shared state for the three-phase IFAC membership-key
/// rotation. `generation` bumps on every rotation phase so the event loop
/// re-clones its local IFAC map (one relaxed load per wake otherwise);
/// `child_override` carries the rotated dual-key state to connections
/// accepted DURING a window, whose listeners captured the pre-rotation key
/// at spawn.
#[derive(Clone, Default)]
pub(crate) struct IfacRotation {
    generation: Arc<std::sync::atomic::AtomicU64>,
    child_override: Arc<Mutex<Option<leviculum_core::ifac::IfacConfig>>>,
}

impl IfacRotation {
    /// A rotation phase ran: carry its key state to new connections and tell
    /// the event loop to re-clone its IFAC map.
    fn publish(&self, snapshot: Option<leviculum_core::ifac::IfacConfig>) {
        *self.child_override.lock_recover() = snapshot;
        self.generation
            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
    }
}

/// Run the internal event loop (sans-I/O architecture)
///
/// The driver owns the interfaces and acts as the I/O bridge between the
/// How often the core-stall watchdog asks for the core lock.
const CORE_STALL_PROBE_INTERVAL: Duration = Duration::from_millis(50);

/// A wait for the core lock longer than this is reported as `CORE_STALL`
/// (Codeberg #418).
///
/// 250 ms is above anything the lock budget permits inside the lock — the
/// worst hold that document ever measured was 141 ms for a 1 MiB resource
/// build, and that one was moved off the lock — and far below one 10 s
/// `PATH_TABLE` heartbeat, so this sees the stalls that are too short to
/// miss a beat as well as the ones that are not. At one probe per 50 ms a
/// healthy node emits this never.
const CORE_STALL_REPORT_MS: u128 = 250;

/// Stops the watchdog thread when the event loop returns.
struct CoreStallWatchdog(Arc<AtomicBool>);

impl Drop for CoreStallWatchdog {
    fn drop(&mut self) {
        self.0.store(true, Ordering::Relaxed);
    }
}

/// Measure how long the daemon is deaf, without touching a single
/// `select!` arm.
///
/// The event loop holds the core mutex across everything it does with an
/// inbound packet (`apply_inbound`), so the time a neutral observer waits
/// for that mutex IS the time the loop spends not polling. Instrumenting
/// the arms instead would mean an `Instant` in each of a dozen bodies and
/// would still miss the time spent inside `dispatch_output`; one thread
/// outside the loop measures the whole of it and cannot drift as arms are
/// added.
///
/// The thread holds only a `Weak`, so it cannot keep a node alive, and it
/// releases the lock immediately — it measures the wait, never the hold.
fn spawn_core_stall_watchdog(inner: &Arc<Mutex<StdNodeCore>>) -> CoreStallWatchdog {
    let stop = Arc::new(AtomicBool::new(false));
    let weak = Arc::downgrade(inner);
    let thread_stop = Arc::clone(&stop);
    if let Err(e) = std::thread::Builder::new()
        .name("leviculum-corewd".to_string())
        .spawn(move || {
            while !thread_stop.load(Ordering::Relaxed) {
                std::thread::sleep(CORE_STALL_PROBE_INTERVAL);
                let Some(core) = weak.upgrade() else {
                    return;
                };
                let asked = std::time::Instant::now();
                drop(core.lock_recover());
                let waited = asked.elapsed().as_millis();
                if waited >= CORE_STALL_REPORT_MS {
                    tracing::debug!(event = "CORE_STALL", ms = waited as u64);
                }
            }
        })
    {
        tracing::warn!("core-stall watchdog thread could not start: {e}");
    }
    CoreStallWatchdog(stop)
}

/// File a received packet's radio readings under the hash the core computes
/// for it, so the `packet_rssi` family of RPC verbs can answer (D6 of
/// `docs/src/audits/2026-10-11-shared-instance-rpc.md`). On an IFAC
/// interface the hash is over the bytes the access code unwraps to, as
/// Python hashes the packet after IFAC removal
/// (`reference/Reticulum/RNS/Transport.py:1452-1458`); a frame that fails
/// the code is dropped by the core and leaves no reading.
fn record_packet_radio_stats(
    cache: &crate::rpc::radio_cache::SharedPacketRadioCache,
    ifac: Option<&leviculum_core::ifac::IfacConfig>,
    raw: &[u8],
    stats: crate::rpc::radio_cache::PacketRadioStats,
) {
    let hash = match ifac {
        Some(ifac) => match ifac.verify_ifac(raw) {
            Ok(unwrapped) => leviculum_core::packet::packet_hash(&unwrapped),
            Err(_) => return,
        },
        None => leviculum_core::packet::packet_hash(raw),
    };
    cache.lock_recover().record(hash, stats);
}

/// The most interfaces on which a node repeats its own announces
/// ([`may_repeat_announces`]).
const REPEAT_ANNOUNCE_LINES: usize = 16;

/// +ciris (CIRISEdge#1243): whether a node with `lines` interfaces puts an
/// announce it just made on one of them on the others too. With one there is no
/// other; with many it is a server, whose clients all have a line of their own
/// to it, and none of them needs to hear it again.
fn may_repeat_announces(lines: usize) -> bool {
    (2..=REPEAT_ANNOUNCE_LINES).contains(&lines)
}

/// pure state machine (`NodeCore`) and the actual network. Uses `select!`
/// to wake immediately on socket readability, outgoing data, or timer expiry.
#[allow(clippy::too_many_arguments)]
async fn run_event_loop(
    inner: Arc<Mutex<StdNodeCore>>,
    mut registry: InterfaceRegistry,
    channels: EventLoopChannels,
    iface_stats_map: InterfaceStatsMap,
    wire_totals: Arc<wire_totals::WireTotals>,
    radio_cache: crate::rpc::radio_cache::SharedPacketRadioCache,
    inventory: crate::interfaces::inventory::SharedInventory,
    local_client_count: Arc<AtomicUsize>,
    flush_interval_secs: u64,
    remote_mgmt: Option<RemoteMgmtResponder>,
    discovery_storage: Option<PathBuf>,
    discovery_network_identity: Option<Arc<leviculum_core::Identity>>,
    mut autoconnect_wiring: AutoConnectWiring,
    discovery_announce: Option<DiscoveryAnnounceWiring>,
    core_processor: Option<Box<dyn CoreProcessor>>,
    completions: Arc<CompletionRegistry>,
    ifac_rotation: IfacRotation,
    max_assembled_resource_size: usize,
    plane_counters: Arc<PlaneCounters>,
    direct_link: crate::direct_link::DirectLinkSettings,
    direct_link_extras: crate::direct_link::DirectLinkExtras,
    punch_port_map: Arc<crate::port_mapping::session::Counters>,
    punch_switch: Arc<crate::port_mapping::session::Switch>,
    facilitators: Arc<crate::direct_link::Facilitators>,
) {
    // A slot rather than the bare box: a panicking hook is detached from
    // inside its own call frame, several `dispatch_output` frames down from
    // here (Codeberg #196).
    let mut core_processor = core_processor.map(processor::ProcessorSlot::new);
    #[cfg(feature = "lock-probe")]
    let _live_loop = lock_probe::LiveLoop::enter();

    /// Close the completion registry on ANY exit from the loop task —
    /// orderly return or panic unwind. Without this, a panic in the loop
    /// leaves the registry open: parked waiters hang forever and new
    /// registrations park against a node that will never answer (C5).
    struct CloseOnExit(Arc<CompletionRegistry>);
    impl Drop for CloseOnExit {
        fn drop(&mut self) {
            self.0.close();
        }
    }
    let _close_on_exit = CloseOnExit(Arc::clone(&completions));
    // Codeberg #418: measure, from outside, the wall time this loop spends
    // not polling. See `spawn_core_stall_watchdog` for why the core mutex is
    // the right proxy for it.
    let _core_stall_watchdog = spawn_core_stall_watchdog(&inner);
    let mut event_sink = channels.event_sink;
    let mut action_dispatch_rx = channels.action_dispatch_rx;
    let mut new_interface_rx = channels.new_interface_rx;
    let mut reconnect_rx = channels.reconnect_rx;
    let mut shared_instance_down_rx = channels.shared_instance_down_rx;
    let mut tunnel_notify_rx = channels.tunnel_notify_rx;
    let mut remove_iface_rx = channels.remove_iface_rx;
    let mut peer_event_rx = channels.peer_event_rx;
    let commit_gate = channels.commit_gate;
    // A removal can arrive before the event loop has registered its interface
    // (a detach racing a just-accepted add); held here, applied on arrival.
    let mut pending_removals: std::collections::HashSet<InterfaceId> =
        std::collections::HashSet::new();
    // leviculum#77: the completion mirror and the core must agree on how many
    // links are established. They differ for an instant while events are in
    // flight between the core and this loop, so only a disagreement that
    // outlasts crate::telemetry::MIRROR_DIVERGENCE_GRACE is alarmed, once per episode.
    let mut mirror_check_at = tokio::time::Instant::now() + crate::telemetry::MIRROR_CHECK_INTERVAL;
    let mut mirror_watch =
        crate::telemetry::MirrorWatch::new(crate::telemetry::MIRROR_DIVERGENCE_GRACE);
    // Direct-link upgrades (+ciris, leviculum#70): the sockets and tasks
    // behind the node's sessions, and this node's facilitator if it runs one.
    // Inert until the node can propose or accept, by its settings or because
    // its host named a facilitator since (Facilitators::in_use).
    let mut direct_link_active = facilitators.in_use();
    let (direct_outcome_tx, mut direct_outcome_rx) =
        mpsc::channel::<crate::direct_link::Outcome>(64);
    let guard = Arc::clone(&autoconnect_wiring.guard);
    let mut direct_links = crate::direct_link::DirectLinkRuntime::new(
        direct_outcome_tx,
        Arc::clone(&facilitators),
        Arc::clone(&guard),
    );
    // +ciris (leviculum#99, #100): the host's keepalive, and the servers each
    // session probes beside its facilitator for the NAT type.
    direct_links.configure(&direct_link, direct_link_extras);
    // +ciris (gap 1): punch port mapping, when the host turned it on.
    direct_links.set_port_map_counters(punch_port_map);
    direct_links.set_named_gateway(punch_switch.named_gateway());
    if direct_link_active {
        let identity_hash = *inner.lock_recover().identity().hash();
        direct_links.set_port_mapping(punch_switch.on(), &identity_hash);
    }
    // +ciris (gap 5): the host's observers at other IPs.
    direct_links.set_observers(
        direct_link.observers.clone(),
        direct_link.observers_protocol,
    );
    let _facilitator = match direct_link.facilitator_port {
        Some(port) => {
            let alt_ip = direct_link.facilitator_alt_ip;
            match crate::direct_link::spawn_facilitator_with(port, alt_ip, &guard).await {
                Ok(task) => Some(crate::direct_link::AbortOnDrop(task)),
                Err(e) => {
                    // No port number in the line (the no-addresses rule).
                    tracing::warn!("direct link: cannot run a facilitator: {e}");
                    None
                }
            }
        }
        None => None,
    };
    // +ciris: the facilitator's second probe port (udp), the second
    // observer of a prober's NAT (review item 6, Eric's ruling: dial + 1).
    // UDP only, RNSP/STUN probes only: on the canonical the same TCP number
    // is another service.
    let _facilitator2 = match direct_link.facilitator_port.and_then(|p| p.checked_add(1)) {
        Some(port2) if direct_link.facilitator_second_port => {
            let alt_ip = direct_link.facilitator_alt_ip;
            match crate::direct_link::spawn_facilitator_with(port2, alt_ip, &guard).await {
                Ok(task) => Some(crate::direct_link::AbortOnDrop(task)),
                Err(e) => {
                    tracing::warn!(
                        "direct link: cannot run the facilitator second probe port (udp): {e}"
                    );
                    None
                }
            }
        }
        _ => None,
    };
    // +ciris (CC 5.4.6, re-review A): this node's own facilitators, kept
    // resolved in the background (bounded), so a node that only ever answers
    // has one to probe. A node without any has the task as well: its host can
    // name some while it runs.
    let _facilitator_resolver = {
        let inner = Arc::clone(&inner);
        let facilitators = Arc::clone(&facilitators);
        crate::direct_link::AbortOnDrop(
            tokio::spawn(async move {
                facilitators
                    .keep_resolved(|f| {
                        let mut core = inner.lock_recover();
                        // Read under the lock, which a proposal takes once it
                        // has resolved them: what it told the core stays.
                        let first = f.resolved().first().copied();
                        let mut config = core.direct_link_config();
                        config.facilitator = first.map(|(addr, _)| addr);
                        config.protocol = first.map_or(config.protocol, |(_, p)| p);
                        config.facilitator_configured = f.configured();
                        core.set_direct_link_config(config);
                        drop(core);
                        if first.is_none() && f.configured() {
                            tracing::info!("direct link: no facilitator resolved; trying again");
                        }
                    })
                    .await;
            })
            .abort_handle(),
        )
    };
    let mut shutdown = channels.shutdown;
    let mut next_poll = tokio::time::Instant::now();
    let mut next_flush = tokio::time::Instant::now() + Duration::from_secs(flush_interval_secs);
    // In-flight off-lock flush write (leviculum#44). Doubles as the overlap
    // guard: a flush timer fire while a write is in flight re-arms and does
    // nothing. Settled on every exit path, including shutdown.
    let mut flush_in_flight: Option<
        tokio::task::JoinHandle<(crate::storage::FlushOutcome, FlushHolds)>,
    > = None;
    let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
    // Live peer count per multi-peer interface (Codeberg #365), counted
    // from the same ordered Up/Lost channel the path cull and the
    // peer-up decision ride — the interface's LinkTable reports each
    // identity's first link as Up and its last link's death as Lost, so
    // the transitions balance per identity. Mirrored into the core
    // (`set_interface_peer_count`, the sibling of the firmware's
    // per-pass online mirror) before each event is handled, so the
    // peer-link path-request re-origination sees the interface as a
    // live-peer carrier exactly while it has one.
    let mut live_peer_counts: BTreeMap<usize, usize> = BTreeMap::new();
    // The peer-up announce gate (Codeberg #376), keyed on peer IDENTITY
    // for the reason the constant states: a BLE peer rotates its address
    // and a rotation must not buy it another announce. Loop-local like
    // `live_peer_counts` — it is per-run state about who has been spoken
    // to, and a restart legitimately starts over.
    let mut peer_announce_gate: PeerAnnounceLimiter<PEER_ANNOUNCE_SLOTS> =
        PeerAnnounceLimiter::new();
    // Track which per-interface queues have already emitted the
    // depth-high warning so we don't spam once the queue is deep.
    // Cleared when the queue drops back below RETRY_QUEUE_DEPTH_WARN.
    let mut retry_queue_warned: std::collections::BTreeSet<usize> =
        std::collections::BTreeSet::new();
    // Monotonic high-watermark of each retry_queue's depth since
    // process start. Logged at info! when it increases so hardware
    // benchmarks can read it out of the capture without extra
    // instrumentation.
    let mut retry_queue_max_depth: BTreeMap<usize, usize> = BTreeMap::new();
    // leviculum#66: per-peer outbound circuit breakers, one per interface.
    let mut breakers: BTreeMap<usize, breaker::PeerBreaker> = BTreeMap::new();

    // Clone IFAC configs from core so dispatch_output can apply IFAC outside the lock.
    // This is the canonical source of truth for "what IFAC config does interface N have
    // according to the INI config". On reconnect, we re-apply from this map.
    // leviculum#62: reassembles multi-segment receiver transfers so a
    // consumer gets one completion per transfer, not one per segment.
    let mut assembler = SegmentAssembler::new(max_assembled_resource_size);

    let mut last_ifac_generation: u64 = ifac_rotation
        .generation
        .load(std::sync::atomic::Ordering::Relaxed);
    let mut ifac_configs: BTreeMap<usize, leviculum_core::ifac::IfacConfig> = {
        let core = inner.lock_recover();
        core.clone_ifac_configs()
    };
    registry.mark_masked(&ifac_configs); // +ciris

    // #151: per discovered endpoint, the IFAC of the interface its discovery
    // announce was last heard on under IFAC protection. Feeds the inherit rule
    // of `resolve_autoconnect_ifac`. In-memory only: after a restart the
    // hearing interface is unknown again, so an IFAC-requiring endpoint fails
    // closed until its next announce is heard (safe by design).
    let mut discovery_heard_ifac: HeardIfacMap = BTreeMap::new();
    // Interface ids ever spawned by the auto-connect spawner. Used to exclude
    // discovery-sourced IFAC registrations from the "does the operator run
    // IFAC on this node" check (a peer's advertised key must not close an
    // otherwise open node), and never pruned (ids are monotonic and tiny).
    let mut autoconnect_spawned_ids: std::collections::BTreeSet<usize> =
        std::collections::BTreeSet::new();
    // Endpoints already warned about as refused (fail closed), so the 1 s
    // auto-connect poll does not spam the log. Keyed by discovery_hash.
    let mut autoconnect_refused_warned: std::collections::BTreeSet<
        [u8; leviculum_core::discovery::STAMP_SIZE],
    > = std::collections::BTreeSet::new();

    // Runtime auto-connect (Codeberg #32, sub-task b). The manager owns the
    // spawn/register/teardown lifecycle; `poll` runs periodically off the live
    // discovered-interface registry. `None` when disabled (cap 0) or when there
    // is no storage root to read discovered records from.
    let mut autoconnect = (autoconnect_wiring.max > 0 && discovery_storage.is_some())
        .then(|| crate::autoconnect::AutoConnectManager::new(autoconnect_wiring.max));
    let mut next_autoconnect = tokio::time::Instant::now() + AUTOCONNECT_POLL_INTERVAL;

    // Periodic interface-discovery announcer (Codeberg #107, Python
    // `InterfaceAnnouncer`). `None` when no interface is discoverable. Each tick
    // self-advertises the most-overdue discoverable interface on
    // `rnstransport.discovery.interface`. The first tick fires one job interval
    // in (Python sleeps first).
    let mut discovery_announce = discovery_announce;
    let mut next_discovery_announce = discovery_announce
        .as_ref()
        .map(|d| tokio::time::Instant::now() + d.job_interval);

    // ── Off-lock inbound precompute (leviculum#29 stages 2-3) ──
    //
    // The expensive inbound crypto classes — announce Ed25519 verification and
    // Single-destination ECDH decryption — are computed BEFORE the node lock
    // is taken; the in-lock apply consumes the memo (`PrecomputedRx`) instead
    // of recomputing. Every memo is advisory (core falls back to computing
    // under the lock), so a stale key snapshot or failed off-lock decrypt
    // costs duplicate work, never correctness.
    // Single-destination decrypt-key snapshots, owned by this task (no lock).
    // Lazily filled from the core; an entry that fails to decrypt is evicted
    // (ratchet rotation) and refreshed on the next packet for that dest.
    let mut sd_decryptors: std::collections::HashMap<
        [u8; 16],
        std::sync::Arc<leviculum_core::SingleDestDecryptor>,
    > = std::collections::HashMap::new();

    // leviculum#52: a rotation phase bumped the generation — re-clone the
    // loop-local IFAC map so outbound masking and the precompute skip see the
    // rotated keys. One relaxed load per check otherwise.
    //
    // This MUST run immediately before dispatch, not only at the top of the
    // loop. A phase call bumps the generation while this loop is parked in
    // `select!`; the send that wakes it is then dispatched inside an iteration
    // whose top-of-loop refresh already ran, i.e. against the pre-rotation
    // map. That masks the packet with the key the peer has just sealed away,
    // and the peer drops it on IFAC — delivery survives only if something
    // retransmits later. Measured on `s6_live_links_survive_rotation`: the
    // relay's `drops_ifac` incremented on the sent packet and the test failed
    // ~60% of runs; checking here holds it at 0/10.
    macro_rules! refresh_ifac {
        () => {{
            let gen = ifac_rotation
                .generation
                .load(std::sync::atomic::Ordering::Relaxed);
            if gen != last_ifac_generation {
                last_ifac_generation = gen;
                ifac_configs = inner.lock_recover().clone_ifac_configs();
                registry.mark_masked(&ifac_configs); // +ciris
            }
        }};
    }

    // ── Off-lock incoming resource assembly (leviculum#71) ──
    //
    // The receive-side mirror of #29's send phases. When the last part of an
    // incoming resource arrives, the core takes the parts under the lock and
    // hands out an `AssemblyJob`; decrypt + decompress + hash verification run
    // on a blocking thread, and the result comes back through this channel to
    // be concluded under a brief lock. Concurrent transfers on different links
    // then finish in about max(t) instead of sum(t), and nothing else waits on
    // the node lock while a ~1 MB transfer is decompressed.
    //
    // Bounded (Codex review on #73). The core keeps a ready resource in its
    // link until a job is taken for it, and this loop takes jobs only while
    // fewer than `assembly_concurrency` are out. So at most that many
    // transfers' ciphertext and working buffers are outside the node at once,
    // no detached task ever waits holding a job, and a transfer cancelled or
    // closed while it waits is simply never taken. The result channel can
    // then hold no more than the bound either.
    let assembly_concurrency = std::thread::available_parallelism()
        .map(|n| n.get())
        .unwrap_or(2)
        .clamp(1, 4);
    let mut assembly_in_flight: usize = 0;
    let (assembly_tx, mut assembly_rx) = tokio::sync::mpsc::channel::<
        leviculum_core::resource::AssemblyResult,
    >(assembly_concurrency);

    // Run one job on a blocking thread and hand its result back. A worker
    // that panics still concludes its resource, or it would wait forever.
    let spawn_assembly = {
        let assembly_tx = assembly_tx.clone();
        move |job: leviculum_core::resource::AssemblyJob| {
            let tx = assembly_tx.clone();
            let (link_id, resource_hash) = (job.link_id(), job.resource_hash());
            tokio::spawn(async move {
                let result = match tokio::task::spawn_blocking(move || job.run()).await {
                    Ok(result) => result,
                    Err(e) => {
                        tracing::error!("resource assembly worker failed on link {}: {e}", link_id);
                        leviculum_core::resource::AssemblyResult::failed(
                            link_id,
                            resource_hash,
                            leviculum_core::resource::ResourceError::DecompressionFailed,
                        )
                    }
                };
                // A closed receiver means the loop is gone: nothing is left
                // to conclude the resource for.
                let _ = tx.send(result).await;
            });
        }
    };
    // A previous run of this loop (stop, then start) can have left results
    // it will never deliver: fail those resources rather than leave them
    // holding their links, and take whatever is already queued
    // (Codex review on #73).
    let orphaned = inner.lock_recover().abandon_resource_assemblies();
    if !orphaned.events.is_empty() || !orphaned.actions.is_empty() {
        dispatch_output(
            orphaned,
            &mut registry,
            event_sink.as_mut(),
            &inner,
            &mut retry_queues,
            &mut retry_queue_warned,
            &mut retry_queue_max_depth,
            &ifac_configs,
            remote_mgmt.as_ref(),
            discovery_storage.as_deref(),
            discovery_network_identity.as_deref(),
            &mut discovery_heard_ifac,
            &completions,
            &mut assembler,
            &plane_counters,
            &mut breakers,
            core_processor.as_mut(),
            &mut next_poll,
        );
    }
    // leviculum#70: sockets from a previous run are gone; whatever the core
    // still believes about direct links is reconciled before any new work.
    if direct_link_active {
        let output = inner.lock_recover().abandon_direct_links();
        if !output.events.is_empty() || !output.actions.is_empty() {
            dispatch_output(
                output,
                &mut registry,
                event_sink.as_mut(),
                &inner,
                &mut retry_queues,
                &mut retry_queue_warned,
                &mut retry_queue_max_depth,
                &ifac_configs,
                remote_mgmt.as_ref(),
                discovery_storage.as_deref(),
                discovery_network_identity.as_deref(),
                &mut discovery_heard_ifac,
                &completions,
                &mut assembler,
                &plane_counters,
                &mut breakers,
                core_processor.as_mut(),
                &mut next_poll,
            );
        }
    }
    {
        let mut core = inner.lock_recover();
        for job in core.take_resource_assembly_jobs(assembly_concurrency) {
            assembly_in_flight += 1;
            spawn_assembly(job);
        }
    }

    // Deferral itself is set at build time (`assemble_resources_off_lock`,
    // default on); with it off the core hands out no jobs and this is idle.

    macro_rules! apply_inbound {
        ($prepared:expr) => {{
            let prepared: PreparedRx = $prepared;
            if let Some(dest) = prepared.evict_decryptor_for {
                // The snapshot failed against these bytes — most likely a
                // ratchet rotated. Drop it; the next packet re-exports fresh
                // keys. The current packet falls back to the in-lock decrypt.
                sd_decryptors.remove(&dest);
            }
            #[cfg(feature = "lock-probe")]
            let probe_span: std::time::Duration;
            let (output, offence) = {
                let mut core = inner.lock_recover();
                #[cfg(feature = "lock-probe")]
                let probe_start = std::time::Instant::now();
                // Codeberg #280: the core proofs a reliable channel message to
                // the sender at the moment it delivers it, so it must not
                // deliver more than this sink can actually hand on. Tell it how
                // much room the data plane has left; at zero it keeps the
                // message in the channel's rx ring and hands it over once
                // there is room (748). Daemon-mode nodes (`without_events()`)
                // have no sink and no limit.
                core.set_channel_delivery_budget(event_sink.as_ref().map(EventSink::data_capacity));
                // +ciris (leviculum#48)
                let inquiry = peer_limits::Inquiry::open(
                    &core,
                    prepared.iface,
                    &prepared.data,
                    prepared.forged,
                );
                let output = core.handle_packet_precomputed_from_peer(
                    prepared.iface,
                    prepared.peer,
                    &prepared.data,
                    prepared.pre,
                );
                let offence = inquiry.close(&core);
                if let Some(bulk) = registry.bulk() {
                    bulk.receive(&mut core); // +ciris
                }
                // leviculum#71: any assembly this packet completed leaves the
                // lock with the jobs; it runs below, off it.
                let room = assembly_concurrency.saturating_sub(assembly_in_flight);
                for job in core.take_resource_assembly_jobs(room) {
                    assembly_in_flight += 1;
                    spawn_assembly(job);
                }
                #[cfg(feature = "lock-probe")]
                {
                    probe_span = probe_start.elapsed();
                }
                (output, offence)
            };
            #[cfg(feature = "lock-probe")]
            lock_probe::push(&lock_probe::PACKET_NS, probe_span);
            if let Some(offence) = offence {
                peer_limits::blame(&iface_stats_map, offence);
            }
            refresh_ifac!();
            dispatch_output(
                output,
                &mut registry,
                event_sink.as_mut(),
                &inner,
                &mut retry_queues,
                &mut retry_queue_warned,
                &mut retry_queue_max_depth,
                &ifac_configs,
                remote_mgmt.as_ref(),
                discovery_storage.as_deref(),
                discovery_network_identity.as_deref(),
                &mut discovery_heard_ifac,
                &completions,
                &mut assembler,
                &plane_counters,
                &mut breakers,
                core_processor.as_mut(),
                &mut next_poll,
            );
        }};
    }

    // Dispatch a TickOutput produced inside the loop, the way every branch
    // does it.
    macro_rules! dispatch_here {
        ($output:expr) => {{
            refresh_ifac!();
            dispatch_output(
                $output,
                &mut registry,
                event_sink.as_mut(),
                &inner,
                &mut retry_queues,
                &mut retry_queue_warned,
                &mut retry_queue_max_depth,
                &ifac_configs,
                remote_mgmt.as_ref(),
                discovery_storage.as_deref(),
                discovery_network_identity.as_deref(),
                &mut discovery_heard_ifac,
                &completions,
                &mut assembler,
                &plane_counters,
                &mut breakers,
                core_processor.as_mut(),
                &mut next_poll,
            );
        }};
    }

    let (_, _, key_work) = registry.handles_mut(); // +ciris
    key_work.count_shed_in(&plane_counters.key_work_shed);
    // +ciris: when this task last gave its thread away.
    let mut turn = std::time::Instant::now();
    loop {
        if turn.elapsed() >= LOOP_TURN {
            tokio::task::yield_now().await;
            turn = std::time::Instant::now();
        }
        refresh_ifac!();

        // leviculum#70: whatever the last pass asked of the sockets (a probe,
        // a punch, a release, an interface to close) starts now. Every core
        // call that can produce such work runs inside a branch below, or
        // arrives through branch 2, so the top of the loop sees it all.
        if !direct_link_active && facilitators.in_use() {
            // +ciris: the host named the first facilitator just now.
            direct_link_active = true;
            let identity_hash = *inner.lock_recover().identity().hash();
            direct_links.switch_port_mapping(punch_switch.on(), &identity_hash);
        }
        if direct_link_active {
            let jobs = crate::direct_link::take_jobs(&mut inner.lock_recover());
            for (job, link) in jobs {
                direct_links.run_on(job, link);
            }
        }

        // Auto-connect poll wake — only armed while the feature is enabled.
        let autoconnect_wake = autoconnect.as_ref().map(|_| next_autoconnect);

        // Discovery announcer wake — only armed while at least one interface is
        // discoverable.
        let discovery_announce_wake = next_discovery_announce;

        // Event-driven retry-queue drain. Any non-empty queue whose
        // front packet is currently ineligible for a slot contributes a
        // wake deadline; the earliest of those becomes the
        // tokio::time::sleep_until arm below. When all queues are empty
        // or the head is already ready, no sleep arm is activated.
        //
        // The head reads only the clock. The core's own deadline reaches
        // the timer arm's `next_poll` with every output, inside
        // `dispatch_output` (LV-1480): each core call computes it for its
        // output anyway, so the head walks no `next_deadline()` of its own
        // (9672ded61 did, at +27 % / +76 % lock time per packet).
        // `tests/driver_loop_deadline_fold.rs` holds every dispatch to it.
        let retry_wake_instant: Option<tokio::time::Instant> = {
            let core = inner.lock_recover();
            #[cfg(feature = "lock-probe")]
            let probe_start = std::time::Instant::now();
            #[cfg(feature = "lock-probe")]
            lock_probe::spin_in_head();
            let now_ms = core.now_ms();
            #[cfg(feature = "lock-probe")]
            let probe_span = probe_start.elapsed();
            drop(core);
            #[cfg(feature = "lock-probe")]
            lock_probe::push(&lock_probe::HEAD_NS, probe_span);
            compute_retry_wake_deadline_ms(&retry_queues, &registry, now_ms)
                .and_then(|slot_ms| slot_ms.checked_sub(now_ms))
                .map(|delta_ms| tokio::time::Instant::now() + Duration::from_millis(delta_ms))
        };

        tokio::select! {
            // +ciris: the host turned punch port mapping on or off.
            () = punch_switch.changed(), if direct_link_active => {
                let identity_hash = *inner.lock_recover().identity().hash();
                direct_links.switch_port_mapping(punch_switch.on(), &identity_hash);
            }
            // leviculum#70: a direct-link probe or punch finished. A punch
            // that got through becomes an interface, registered through
            // branch 5 like any spawned one; the node hears about it there,
            // once the index is live.
            Some(outcome) = direct_outcome_rx.recv() => {
                use crate::direct_link::Outcome;
                let output = match outcome {
                    Outcome::Probed {
                        session,
                        public,
                        local,
                        predicted,
                        birthday,
                        evidence,
                        class,
                        second_answered,
                        nat,
                        distinct_ip,
                        pooled,
                        filtering,
                        reachable,
                    } => {
                        direct_links.note_birthday(session, evidence);
                        // +ciris (gap 1): before the REQUEST or READY goes.
                        inner.lock_recover().note_direct_link_reachable(&session, reachable);
                        let findings = leviculum_core::direct_link::ProbeFindings {
                            mapping: class,
                            evidence,
                            second_observer_answered: second_answered,
                            distinct_ip_observer: distinct_ip,
                            pooled,
                            filtering,
                        };
                        // +ciris (leviculum#100): the NAT type found beside the
                        // probe is recorded first, then the findings; one
                        // output carries both, the type's event first.
                        let mut core = inner.lock_recover();
                        let first = nat.map(|report| core.record_nat_report(Some(&session), *report));
                        let mut output = core.direct_link_probed_found(
                            &session, public, local, predicted, birthday, findings,
                        );
                        if let Some(mut first) = first {
                            first.actions.append(&mut output.actions);
                            first.events.append(&mut output.events);
                            first.next_deadline_ms = output.next_deadline_ms;
                            output = first;
                        }
                        Some(output)
                    }
                    // +ciris (leviculum#100): a NAT re-probe outside any session.
                    Outcome::NatProbed { report } => {
                        Some(crate::direct_link::nat_probed(&mut inner.lock_recover(), *report))
                    }
                    // A punch that got through, or one that did not.
                    Outcome::Punched { session, peer: Some(peer), early, mtu, socket, counts } => {
                        let id = InterfaceId(
                            autoconnect_wiring
                                .next_id
                                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
                        );
                        // try_send: this loop is the channel's only reader,
                        // so waiting on a full channel would never end.
                        match direct_links.interface_for(session, peer, early, mtu, id, socket) {
                            Some(handle) => match autoconnect_wiring.new_iface_tx.try_send(handle) {
                                Ok(()) => {
                                    // +ciris: the attempt's closing event
                                    // carries what the punch sent.
                                    inner.lock_recover().note_direct_link_punch(&session, counts);
                                    None
                                }
                                Err(_) => {
                                    direct_links.run(leviculum_core::node::DirectLinkJob::CloseInterface {
                                        interface_index: id.0,
                                    });
                                    direct_links.registered(id);
                                    Some(inner.lock_recover().direct_link_punched_counted(&session, None, counts))
                                }
                            },
                            None => Some(inner.lock_recover().direct_link_punched_counted(&session, None, counts)),
                        }
                    }
                    Outcome::Punched { session, peer: None, counts, .. } => {
                        Some(inner.lock_recover().direct_link_punched_counted(&session, None, counts))
                    }
                    // +ciris (leviculum#133): a direct path shows it carries more.
                    Outcome::PathMtu { interface_index, mtu } => {
                        Some(inner.lock_recover().direct_link_path_carries(interface_index, mtu))
                    }
                };
                if let Some(output) = output {
                    dispatch_here!(output);
                }
            }

            // leviculum#71: an incoming resource's off-lock assembly finished.
            // Conclude it under a brief lock: proof, completion or failure,
            // exactly as an inline assembly would have.
            Some(result) = assembly_rx.recv() => {
                assembly_in_flight = assembly_in_flight.saturating_sub(1);
                let output = {
                    let mut core = inner.lock_recover();
                    let output = core.complete_resource_assembly(result);
                    // A slot just freed: take the next ready resource, if any.
                    let room = assembly_concurrency.saturating_sub(assembly_in_flight);
                    for job in core.take_resource_assembly_jobs(room) {
                        assembly_in_flight += 1;
                        spawn_assembly(job);
                    }
                    output
                };
                refresh_ifac!();
                dispatch_output(
                    output,
                    &mut registry,
                    event_sink.as_mut(),
                    &inner,
                    &mut retry_queues,
                    &mut retry_queue_warned,
                    &mut retry_queue_max_depth,
                    &ifac_configs,
                    remote_mgmt.as_ref(),
                    discovery_storage.as_deref(),
                    discovery_network_identity.as_deref(),
                    &mut discovery_heard_ifac,
                    &completions,
                    &mut assembler,
                    &plane_counters,
                    &mut breakers,
                    core_processor.as_mut(),
                    &mut next_poll,
                );
            }
            // Fires exactly when the earliest retry-queue head becomes
            // eligible. The arm only exists when retry_wake_instant is
            // Some; otherwise the select skips it. Inside, we call
            // drain + push_interface_state to get the packets out and
            // refresh Transport's caches.
            _ = async {
                match retry_wake_instant {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => core::future::pending::<()>().await,
                }
            } => {
                let now_ms = inner.lock_recover().now_ms();
                drain_retry_queues(&mut retry_queues, &mut registry, now_ms);
                push_interface_state(&mut registry, &inner);
            }

            // Branch 1: Packet from any interface
            event = recv_any(&mut registry, &mut remove_iface_rx) => {
                match event {
                    RecvEvent::Packet(iface_id, pkt) => {
                        tracing::debug!(
                            "driver: received {} bytes from iface {} ({})",
                            pkt.data.len(),
                            iface_id,
                            registry.name_of(iface_id),
                        );
                        if let Some(stats) = pkt.radio {
                            record_packet_radio_stats(
                                &radio_cache,
                                ifac_configs.get(&iface_id.0),
                                &pkt.data,
                                stats,
                            );
                        }
                        // leviculum#29 stages 2-3: precompute the expensive
                        // inbound crypto OFF the node lock. The Ed25519
                        // announce verify and the Single-destination ECDH
                        // decrypt run right here on the loop thread — with NO
                        // lock held — and the in-lock apply consumes the memo
                        // instead of recomputing. Outbound callers (connect,
                        // sends, resource commits) therefore never wait behind
                        // inbound crypto anymore: the lock is free while it
                        // runs. (A parallel worker-pool variant was measured
                        // and rejected: on release builds the per-job task
                        // overhead equals or exceeds the crypto being moved,
                        // and it regressed announce throughput 2x. The memo
                        // seam is host-independent; the placement is not.)
                        //
                        // IFAC-protected interfaces skip precompute — core
                        // rewrites their bytes, invalidating anything computed
                        // here.
                        let mut prepared = if ifac_configs.contains_key(&iface_id.0) {
                            prepare_cheap(iface_id, pkt.data)
                        } else {
                            match classify_rx(&pkt.data) {
                                RxClass::Announce => precompute_announce(iface_id, pkt.data),
                                RxClass::SingleDest(dest) => {
                                    let decryptor = match sd_decryptors.get(&dest) {
                                        Some(d) => Some(std::sync::Arc::clone(d)),
                                        None => {
                                            let exported = inner
                                                .lock_recover()
                                                .export_single_dest_decryptor(
                                                    &leviculum_core::DestinationHash::new(dest),
                                                )
                                                .map(std::sync::Arc::new);
                                            if let Some(d) = &exported {
                                                sd_decryptors
                                                    .insert(dest, std::sync::Arc::clone(d));
                                            }
                                            exported
                                        }
                                    };
                                    match decryptor {
                                        Some(d) => {
                                            precompute_single_dest(iface_id, pkt.data, dest, d)
                                        }
                                        None => prepare_cheap(iface_id, pkt.data),
                                    }
                                }
                                RxClass::Cheap => prepare_cheap(iface_id, pkt.data),
                                RxClass::Numbered => {
                                    prepare_with(iface_id, pkt.data, Default::default())
                                }
                            }
                        };
                        prepared.peer = pkt.peer;
                        apply_inbound!(prepared);
                    }
                    RecvEvent::Disconnected(iface_id, cause) => {
                        tracing::warn!("Interface {} ({}) disconnected ({})", iface_id, registry.name_of(iface_id), cause.label());
                        direct_links.interface_gone(iface_id);
                        // The core forgets its peer-count mirror in
                        // handle_interface_down; forget the driver's
                        // half too so a re-registered index starts at
                        // zero (Codeberg #365).
                        live_peer_counts.remove(&iface_id.0);
                        let output = {
                            let mut core = inner.lock_recover();
                            core.handle_interface_teardown(iface_id, cause.class())
                        };
                        refresh_ifac!();
                        dispatch_output(
                            output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                            remote_mgmt.as_ref(),
                            discovery_storage.as_deref(),
                            discovery_network_identity.as_deref(),
                            &mut discovery_heard_ifac,
                            &completions,
            &mut assembler,
            &plane_counters,
                            &mut breakers,
                            core_processor.as_mut(),
                            &mut next_poll,
                        );
                        // Clear retry queue for disconnected interface. The legacy
                        // is_interface_congested flag was removed in Phase F;
                        // Transport's interface_next_slot_ms falls back to
                        // now_ms once the interface is removed from the
                        // backchannel, which happens naturally.
                        //
                        // #25 — the frames in that queue are DESTROYED here. The
                        // driver cannot re-home them (they are bound to this
                        // interface, and link traffic's link died with it), but
                        // destroying them SILENTLY is what made the loss
                        // invisible above the driver. Count them, say so, and
                        // emit it so the sender can re-send on a fresh link.
                        // For an accept-only node serving a NAT'd initiator this
                        // is the steady state (rebind ≈60 s), not an edge case.
                        //
                        // #196: dispatched rather than emitted straight to the
                        // sink, so the registered processor's tap sees it. A
                        // processor is a sender like any other, and this is the
                        // one loss signal it cannot learn any other way.
                        if let Some(purged) = forget_interface_retry_state(
                            iface_id.0,
                            &mut retry_queues,
                            &mut retry_queue_warned,
                            &mut retry_queue_max_depth,
                        ) {
                            if !purged.is_empty() {
                                tracing::warn!(
                                    "Interface {} destroyed {} queued frame(s) on disconnect — \
                                     the sender MUST re-send on a fresh link (#25)",
                                    iface_id,
                                    purged.len()
                                );
                                let mut purge_output = TickOutput::empty();
                                purge_output.events.push(NodeEvent::FramesDropped {
                                    iface_id: iface_id.0,
                                    count: purged.len(),
                                    reason: FrameDropReason::RetryQueuePurged,
                                });
                                refresh_ifac!();
                                dispatch_output(
                                    purge_output,
                                    &mut registry,
                                    event_sink.as_mut(),
                                    &inner,
                                    &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                                    // A purge notice is neither a request nor
                                    // an announce; the responder and the
                                    // discovery registry have no business here.
                                    None,
                                    None,
                                    None,
                                    &mut discovery_heard_ifac,
                                    &completions,
            &mut assembler,
            &plane_counters,
                                    &mut breakers,
                                    core_processor.as_mut(),
                                    &mut next_poll,
                                );
                            }
                        }
                        if !registry.remove(iface_id) {
                            pending_removals.insert(iface_id);
                        }
                        retire_from_inventory(
                            &inventory,
                            &iface_stats_map,
                            &local_client_count,
                            iface_id.0,
                        );
                        {
                            let mut stats = iface_stats_map.lock_recover();
                            stats.remove(&iface_id.0);
                        }
                        // Drop auto-connect tracking so a later rediscovery may
                        // re-establish this endpoint (Codeberg #32).
                        if let Some(manager) = autoconnect.as_mut() {
                            manager.on_interface_removed(iface_id);
                        }
                    }
                }
            }

            // Branch 2: Dispatch TickOutput from outside the event loop
            // (connect, send_on_link, close_link, announce send here)
            Some(output) = action_dispatch_rx.recv() => {
                refresh_ifac!();
                dispatch_output(
                    output,
                    &mut registry,
                    event_sink.as_mut(),
                    &inner,
                    &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                    remote_mgmt.as_ref(),
                    discovery_storage.as_deref(),
                    discovery_network_identity.as_deref(),
                    &mut discovery_heard_ifac,
                    &completions,
            &mut assembler,
            &plane_counters,
                    &mut breakers,
                    core_processor.as_mut(),
                    &mut next_poll,
                );
            }

            // Branch 3: Timer, persistent deadline, not recomputed per iteration
            _ = tokio::time::sleep_until(next_poll) => {
                let (output, tick_output, now_ms) = {
                    let mut core = inner.lock_recover();
                    // The timer also hands over channel messages a full sink
                    // left buffered (Codeberg #666), so it needs the room the
                    // sink has now, not what it had at the last packet.
                    core.set_channel_delivery_budget(event_sink.as_ref().map(EventSink::data_capacity));
                    let output = core.handle_timeout();
                    // Blackhole `until` timestamps are unix wall-clock values
                    // from the Python RPC, so the expiry sweep needs wall time
                    // injected here; the sweep self-throttles to one pass per
                    // 60 s (Python Transport.py:973-994).
                    let unix_now = std::time::SystemTime::now()
                        .duration_since(std::time::UNIX_EPOCH)
                        .map(|d| d.as_secs_f64())
                        .unwrap_or(0.0);
                    core.expire_blackholed_identities(unix_now);
                    // Cull expired tunnels/tunnel paths (Codeberg #64); the
                    // call self-throttles to one pass per minute.
                    core.cull_tunnels();
                    let now_ms = core.now_ms();
                    // Codeberg #196: the processor's periodic slot. An event tap
                    // alone can only react — it fires when the core has something
                    // to say — so a processor that wants to *initiate* (drain its
                    // own outbound queue, run its own timers) needs a slot that
                    // fires on the driver's clock.
                    //
                    // Kept SEPARATE from the core's own output rather than
                    // merged into it. Merging routed the processor's synthetic
                    // events into three consumers the detached dispatch below
                    // deliberately excludes: back into the tap (so a processor
                    // re-handled its own `on_tick` output, exactly the
                    // unbounded self-cycle `run_event_tap` documents as a node
                    // hang), into the `/status` responder — whose "any request
                    // that reaches here is authorised" rests on the core having
                    // checked it, which is false for an event the core never
                    // produced — and into the discovery registry, which would
                    // persist a synthetic announce. `on_event` output was
                    // isolated from all three; `on_tick` output from none.
                    let tick_output = core_processor
                        .as_mut()
                        .map(|slot| processor::run_tick(slot, &mut core, now_ms));
                    (output, tick_output, now_ms)
                };
                // Scheduling is preserved across the split by taking the same
                // `min()` `TickOutput::merge` used to take. Nothing else about
                // the deadline changes.
                let next = merged_next_deadline(
                    output.next_deadline_ms,
                    tick_output.as_ref().and_then(|o| o.next_deadline_ms),
                );
                // Re-arm the timer from this tick's deadlines first: the
                // dispatches below only ever bring it forward (LV-1480).
                let interval = match next {
                    Some(deadline_ms) => {
                        let delta = deadline_ms.saturating_sub(now_ms);
                        Duration::from_millis(delta.clamp(1, 1000))
                    }
                    None => Duration::from_secs(1),
                };
                next_poll = tokio::time::Instant::now() + interval;
                refresh_ifac!();
                dispatch_output(
                    output,
                    &mut registry,
                    event_sink.as_mut(),
                    &inner,
                    &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                    remote_mgmt.as_ref(),
                    discovery_storage.as_deref(),
                    discovery_network_identity.as_deref(),
                    &mut discovery_heard_ifac,
                    &completions,
            &mut assembler,
            &plane_counters,
                    &mut breakers,
                    core_processor.as_mut(),
                    &mut next_poll,
                );
                // The processor's periodic output goes out on the driver's own
                // send path, detached exactly like the tap's: no responder, no
                // discovery persistence, no re-entry into the tap. The event
                // sink stays attached — these events belong on the
                // application's stream like any other.
                //
                // Its deadline is in `next` above; an output that is only a
                // deadline has nothing to dispatch.
                if let Some(tick_output) = tick_output {
                    if !tick_output.actions.is_empty() || !tick_output.events.is_empty() {
                        refresh_ifac!();
                        dispatch_output(
                            tick_output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                            None,
                            None,
                            None,
                            &mut discovery_heard_ifac,
                            &completions,
            &mut assembler,
            &plane_counters,
                            &mut breakers,
                            None,
                            &mut next_poll,
                        );
                    }
                }

                if tokio::time::Instant::now() >= mirror_check_at {
                    mirror_check_at = tokio::time::Instant::now() + crate::telemetry::MIRROR_CHECK_INTERVAL;
                    let mirror = completions.established_len();
                    let core = inner.lock_recover().established_link_count();
                    if let Some(alarm) =
                        mirror_watch.observe(mirror, core, std::time::Instant::now())
                    {
                        plane_counters
                            .mirror_alarms
                            .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                        tracing::warn!(
                            event = "LINK_MIRROR_DIVERGED",
                            mirror = alarm.mirror,
                            core = alarm.core,
                            for_secs = alarm.for_secs,
                        );
                    }
                }

                // leviculum#70: repeat a new direct interface's announces
                // once the peer is surely past its punch loop.
                for index in direct_links.take_due_reannounces(std::time::Instant::now()) {
                    let output = inner.lock_recover().handle_interface_up(index);
                    dispatch_here!(output);
                }
            }

            // Branch 4: Shutdown — bounded graceful drain (Codeberg #77).
            _ = shutdown.changed() => {
                let stop_signal = *shutdown.borrow();
                if stop_signal != lifecycle::StopSignal::Run {
                    tracing::info!("Node shutdown requested");
                    // Close the intake first (L-0058). The flush below awaits,
                    // and an open channel would accept outputs during it that
                    // the break then discards, with Ok already returned to the
                    // caller. Closed, every later send fails with NotRunning
                    // before its commit, and a slot reserved before the close
                    // is still honoured.
                    action_dispatch_rx.close();
                    // Drain any TickOutputs still queued in action_dispatch_rx
                    // (e.g. a responder close_link enqueued just before stop()/
                    // drop) and dispatch them to the interfaces. Breaking here
                    // without draining would discard those outputs undispatched
                    // — including the SendPacket close bytes AND the LinkClosed
                    // event riding in the same output — which is the #77 loss.
                    // leviculum#71 (Codex review on #73): apply the assemblies
                    // still in flight, bounded, so a transfer that finished
                    // just before stop() still completes and proves; whatever
                    // misses the bound fails as Cancelled instead of holding
                    // its link across a restart. Their outputs join the drain
                    // below, so proofs and events are dispatched and flushed.
                    let assembly_deadline = tokio::time::Instant::now() + SHUTDOWN_ASSEMBLY_BOUND;
                    let mut assembly_outputs = Vec::new();
                    while assembly_in_flight > 0 {
                        match tokio::time::timeout_at(assembly_deadline, assembly_rx.recv()).await {
                            Ok(Some(result)) => {
                                assembly_in_flight -= 1;
                                assembly_outputs
                                    .push(inner.lock_recover().complete_resource_assembly(result));
                            }
                            _ => break,
                        }
                    }
                    assembly_outputs.push(inner.lock_recover().abandon_resource_assemblies());
                    for output in assembly_outputs {
                        refresh_ifac!();
                        dispatch_output(
                            output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues,
                            &mut retry_queue_warned,
                            &mut retry_queue_max_depth,
                            &ifac_configs,
                            remote_mgmt.as_ref(),
                            discovery_storage.as_deref(),
                            discovery_network_identity.as_deref(),
                            &mut discovery_heard_ifac,
                            &completions,
                            &mut assembler,
                            &plane_counters,
                            &mut breakers,
                            core_processor.as_mut(),
                            &mut next_poll,
                        );
                    }
                    // `recv` rather than `try_recv`: after the close it returns
                    // None only once every reserved slot has been sent or
                    // released, where `try_recv` reports Empty while a caller
                    // still holds one and would miss its output. A slot is
                    // held only across a synchronous commit
                    // (`dispatch_committed`), so this wait is that long.
                    while let Some(output) = action_dispatch_rx.recv().await {
                        // Shutting down: the loop breaks below, so what this
                        // folds into next_poll is never slept on.
                        refresh_ifac!();
                        dispatch_output(
                            output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                            remote_mgmt.as_ref(),
                            discovery_storage.as_deref(),
                            discovery_network_identity.as_deref(),
                            &mut discovery_heard_ifac,
                            &completions,
            &mut assembler,
            &plane_counters,
                            &mut breakers,
                            core_processor.as_mut(),
                            &mut next_poll,
                        );
                    }
                    // leviculum#97: a link that landed after the host's last
                    // look is closed here, close frame and LinkClosed included;
                    // nothing is read from an interface after this point.
                    if stop_signal == lifecycle::StopSignal::StopClosingLinks {
                        let output = inner.lock_recover().close_all_links();
                        dispatch_output(
                            output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues,
                            &mut retry_queue_warned,
                            &mut retry_queue_max_depth,
                            &ifac_configs,
                            remote_mgmt.as_ref(),
                            discovery_storage.as_deref(),
                            discovery_network_identity.as_deref(),
                            &mut discovery_heard_ifac,
                            &completions,
                            &mut assembler,
                            &plane_counters,
                            &mut breakers,
                            core_processor.as_mut(),
                            &mut next_poll,
                        );
                    }
                    // Bounded graceful flush: dispatch only pushes onto the
                    // interface outgoing channels; wait for the interface tasks
                    // to pop and write_all them to the socket before the runtime
                    // aborts the tasks.
                    flush_outgoing_on_shutdown(&registry).await;
                    // Carrier teardown, after the flush so the closing
                    // interfaces have nothing left to send: an interface whose
                    // carrier holds peer-visible connection state (BLE links)
                    // closes it now, while the runtime still polls its task.
                    teardown_carriers_on_shutdown(&mut registry).await;
                    // +ciris (gap 1): delete every router mapping this run
                    // holds, bounded, while the runtime still runs.
                    direct_links.release_port_mappings().await;
                    // Join any in-flight storage flush before breaking: stop()
                    // begins the shutdown flush the moment the runner joins,
                    // and an unjoined background write could rename an older
                    // merge over it. Unbounded await on local disk IO —
                    // the same exposure the old under-lock flush had here.
                    if let Some(handle) = flush_in_flight.take() {
                        let joined = handle.await;
                        settle_flush(&inner, joined);
                    }
                    break;
                }
            }

            // Branch 5: Dynamic interface registration (TCP server, local server accept loops)
            Some(handle) = new_interface_rx.recv() => {
                if pending_removals.remove(&handle.info.id) {
                    continue;
                }
                // What the core committed before this interface existed goes
                // out first, to the interfaces that existed then (order 1320).
                // `select!` picks among ready branches at random, so a
                // committed announce could wait in Branch 2 while this one
                // registered the interface: the interface-up re-announce
                // below sent the destination on it, and the queued broadcast
                // reached it a second time, the burst a Python peer holds
                // the third announce of. Draining here keeps the dispatch in
                // commit order, whichever branch the loop takes first.
                //
                // The commit gate is held from the drain through the
                // interface-up below (order 1656): a commit landing after
                // the drain and before the registration put its destination
                // in the cache the interface-up reads AND a broadcast in the
                // channel that reached the new interface after it, two
                // copies on one fresh connection. With the gate a commit is
                // either drained here or made after the interface-up, when
                // the core paces it onto the new interface itself.
                let _commit_gate = commit_gate.lock_recover();
                while let Ok(output) = action_dispatch_rx.try_recv() {
                    dispatch_output(
                        output,
                        &mut registry,
                        event_sink.as_mut(),
                        &inner,
                        &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                        remote_mgmt.as_ref(),
                        discovery_storage.as_deref(),
                        discovery_network_identity.as_deref(),
                        &mut discovery_heard_ifac,
                        &completions,
                        &mut assembler,
                        &plane_counters,
                        &mut breakers,
                        core_processor.as_mut(),
                        &mut next_poll,
                    );
                }
                tracing::info!("New connection: {} ({})", handle.info.name, handle.info.id);
                let is_local = handle.info.is_local_client;
                let iface_idx = handle.info.id.0;
                let inherited_ifac = {
                    let inherited = handle.info.ifac.clone();
                    // leviculum#52: a connection accepted during a rotation
                    // window inherits the listener's PRE-rotation key (the
                    // accept loop captured it at spawn). If a rotation has
                    // published an override, an IFAC'd child takes the
                    // rotated dual-key state instead.
                    match (&inherited, &*ifac_rotation.child_override.lock_recover()) {
                        (Some(_), Some(rotated)) => Some(rotated.clone()),
                        _ => inherited,
                    }
                };
                let inherited_mode = handle.info.mode;
                let inherited_kind = handle.info.kind;
                let inherited_ingress = handle.info.ingress_control;
                let declared_path_choice = handle.info.path_choice;
                let announce_cap_bps = handle.info.announce_cap_bitrate;
                {
                    let mut core = inner.lock_recover();
                    core.set_interface_name(iface_idx, handle.info.name.clone());
                    if let Some(hw_mtu) = handle.info.hw_mtu {
                        core.set_interface_hw_mtu(iface_idx, hw_mtu);
                    }
                    if is_local {
                        core.set_interface_local_client(iface_idx, true);
                    }
                    // Codeberg #104: apply the mode inherited from the parent
                    // listener (e.g. a TCP server in AP/roaming mode) so the
                    // spawned-per-connection interface carries the server's mode
                    // and the inbound-side propagation rules apply to this peer.
                    core.set_interface_mode(iface_idx, inherited_mode);
                    core.set_interface_kind(iface_idx, inherited_kind);
                    // Codeberg #230: a runtime-attached radio (a multi-RNode
                    // vport, a hot-plugged RNode, a BLE peer) prices its
                    // direct link like a configured one.
                    core.set_interface_path_choice(iface_idx, declared_path_choice);
                    core.set_interface_carries_tunnel(iface_idx, handle.info.carries_tunnel());
                    // Codeberg #404: a runtime-attached radio is capped like a
                    // configured one. `None` for every medium that declares no
                    // announce-cap bitrate, which is every dynamically spawned
                    // interface today except an RNode attached through
                    // `spawn_rnode_channel_interface`.
                    if let Some(bps) = announce_cap_bps {
                        core.register_interface_bitrate(iface_idx, bps);
                    }
                    // leviculum#51: declared transit policy, inherited from
                    // the listener exactly like mode — the only place a TCP
                    // server's `transit` can take effect, since the listener
                    // never registers as a routable interface.
                    core.set_interface_transit(iface_idx, handle.info.transit);
                    // Ingress control (Codeberg #8, reshaped in #189): a
                    // dynamically-spawned interface inherits its listener's
                    // configured value, mirroring `spawned_interface
                    // .ingress_control = self.ingress_control`
                    // (TCPInterface.py:582, I2PInterface.py:951,
                    // BackboneInterface.py:409). #8 forced `false` here instead,
                    // which threw away the operator's `ingress_control` on every
                    // accepted connection — a larger claim than "this medium
                    // does not need it", and the reason a TCP server never
                    // limited an ingress burst at all.
                    //
                    // `None` means no listener declared a value. Every spawner
                    // in the tree declares one today (TCP accept, I2P accept and
                    // peer, local IPC accept), so this is the fallback for a
                    // future one; off is the safe reading, and it is what the
                    // local IPC path asks for explicitly anyway.
                    let ingress_on = inherited_ingress.unwrap_or(false);
                    core.set_interface_ingress_control(iface_idx, ingress_on);
                    // Inherit IFAC config from parent interface (e.g., TCP server listener).
                    // Removal path: handle_interface_down removes ifac_config when connection drops.
                    if let Some(ifac) = &inherited_ifac {
                        core.set_ifac_config(iface_idx, ifac.clone());
                    }
                    // A re-attached `bootstrap_only` section (Codeberg #416)
                    // returns under its original config index, so everything
                    // `handle_interface_down` deregistered has to go back —
                    // announce-rate config, the tunnel hash, bitrate and
                    // announce cap, egress control. Applied here, last, because
                    // `register_interface_bitrate` above resets the announce-cap
                    // entry and the operator's config must win.
                    if let Some(cfg) = autoconnect_wiring.bootstrap.as_ref().and_then(|b| {
                        b.ifaces
                            .iter()
                            .find(|i| i.ids.contains(&handle.info.id))
                            .map(|i| &i.config)
                    }) {
                        register_interface_config(&mut core, iface_idx, cfg);
                    }
                }
                // Mirror inherited IFAC in driver-local ifac_configs for dispatch_actions.
                if let Some(ifac) = inherited_ifac {
                    ifac_configs.insert(iface_idx, ifac);
                }
                {
                    let mut stats = iface_stats_map.lock_recover();
                    stats.insert(iface_idx, Arc::clone(&handle.counters));
                }
                let direct = direct_links.has_built(handle.info.id);
                wire_totals.add(handle.info.kind, direct, &handle.counters); // +ciris (leviculum#111)
                registry.register(handle);
                registry.mark_masked(&ifac_configs); // +ciris

                // Send cached local-destination announces on the new interface
                // so the new peer learns about our destinations even if the
                // original announce was sent before the connection was established.
                if !is_local {
                    let output = {
                        let mut core = inner.lock_recover();
                        core.handle_interface_up(iface_idx)
                    };
                    refresh_ifac!();
                    dispatch_output(output, &mut registry, event_sink.as_mut(), &inner, &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs, remote_mgmt.as_ref(), discovery_storage.as_deref(), discovery_network_identity.as_deref(), &mut discovery_heard_ifac, &completions, &mut assembler, &plane_counters, &mut breakers, core_processor.as_mut(), &mut next_poll);
                }

                // leviculum#70: a punched socket's interface is live; move
                // its link onto it.
                if let Some(session) = direct_links.registered(InterfaceId(iface_idx)) {
                    let output = inner
                        .lock_recover()
                        .direct_link_punched(&session, Some(iface_idx));
                    dispatch_here!(output);
                }
            }

            // Branch 6: TCP client reconnection (Block D)
            //
            // When a reconnecting TCP client re-establishes its connection, it
            // sends a notification here. We call handle_interface_reconnected() to
            // re-announce all local destinations (daemon-owned get fresh announces,
            // client-cached get rebroadcast) so the remote peer re-learns paths.
            Some(iface_id) = reconnect_rx.recv() => {
                if retired_interface_event(&inner, iface_id, "reconnect") {
                    continue;
                }
                tracing::info!("Interface {} reconnected, re-announcing destinations", iface_id);
                // Re-apply IFAC config to core (E29: handle_interface_down removed it)
                if let Some(cfg) = ifac_configs.get(&iface_id.0) {
                    let mut core = inner.lock_recover();
                    core.set_ifac_config(iface_id.0, cfg.clone());
                }
                let output = {
                    let mut core = inner.lock_recover();
                    let mut out = core.handle_interface_reconnected(iface_id.0);
                    if may_repeat_announces(registry.count()) {
                        out.merge(core.repeat_own_announces().1);
                    }
                    out
                };
                refresh_ifac!();
                dispatch_output(output, &mut registry, event_sink.as_mut(), &inner, &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs, remote_mgmt.as_ref(), discovery_storage.as_deref(), discovery_network_identity.as_deref(), &mut discovery_heard_ifac, &completions, &mut assembler, &plane_counters, &mut breakers, core_processor.as_mut(), &mut next_poll);
            }

            // Branch 6b: the shared instance this node is a client of went
            // away. The interface stays registered (one handle and one
            // interface index for the life of the process, see
            // `spawn_local_client`), so there is no Disconnected to key off;
            // what has to go is the routing state cached against it, because
            // the daemon that comes back starts with an empty path table.
            // Python does the same on the same occasion
            // (`Transport.shared_connection_disappeared`).
            Some(iface_id) = shared_instance_down_rx.recv() => {
                tracing::warn!(
                    "Shared instance on interface {} ({}) disappeared, dropping its paths",
                    iface_id,
                    registry.name_of(iface_id)
                );
                let output = {
                    let mut core = inner.lock_recover();
                    core.handle_shared_instance_disconnected(iface_id)
                };
                dispatch_output(output, &mut registry, event_sink.as_mut(), &inner, &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs, remote_mgmt.as_ref(), discovery_storage.as_deref(), discovery_network_identity.as_deref(), &mut discovery_heard_ifac, &completions, &mut assembler, &plane_counters, &mut breakers, core_processor.as_mut(), &mut next_poll);
            }

            // Branch 6c: Per-peer transitions on a multi-peer interface
            // (Codeberg #365). The BLE interface reports the identity hash
            // of a peer whose last link on its broadcast domain died (core
            // culls the path entries whose next hop is that peer on that
            // interface — the per-peer analog of the Disconnected cleanup
            // above, Transport.py:784-785 semantics) or whose first link
            // came up (the driver mirrors the live peer count into core and
            // reports the arrival, see `handle_interface_peer_up`; the
            // delivery-path pull there is opt-in). One ordered channel for
            // both, so a flap's cull always lands before its reconnect's
            // pull decision. The interface itself stays up — other peers
            // keep their links and paths.
            Some((iface_id, event)) = peer_event_rx.recv() => {
                if retired_interface_event(&inner, iface_id, "peer") {
                    continue;
                }
                // Keep the driver's live-peer count and its core mirror
                // in step with the transition before handling it
                // (Codeberg #365; see `live_peer_counts`).
                let count = live_peer_counts.entry(iface_id.0).or_insert(0);
                match event {
                    crate::interfaces::PeerEvent::Lost(_) => *count = count.saturating_sub(1),
                    crate::interfaces::PeerEvent::Up(_) => *count += 1,
                }
                let count = *count;
                let output = {
                    let mut core = inner.lock_recover();
                    core.set_interface_peer_count(iface_id.0, count);
                    match event {
                        crate::interfaces::PeerEvent::Lost(peer) => {
                            core.handle_interface_peer_lost(iface_id, peer)
                        }
                        crate::interfaces::PeerEvent::Up(peer) => {
                            let mut output = core.handle_interface_peer_up(iface_id, peer);
                            // Codeberg #376: and announce OURSELVES to the
                            // new peer, on its link alone. The pull above
                            // asks what the peer is; this tells it what we
                            // are, which it cannot learn any other way
                            // until our next announce happens to fall in
                            // its lifetime. The clock plausibility and the
                            // per-peer rate limit are read here, so the
                            // core keeps deciding only what an announce is.
                            let clock_ok = core.has_plausible_wall_clock();
                            let now_ms = core.now_ms();
                            let announce = peer_up_announce(
                                &mut core,
                                &mut peer_announce_gate,
                                iface_id,
                                peer,
                                now_ms,
                                clock_ok,
                            );
                            output.actions.extend(announce.actions);
                            // The announce's deadline was computed after
                            // it, and a paced release to the new peer is
                            // in it (LV-1440, LV-1480).
                            output.next_deadline_ms = merged_next_deadline(
                                output.next_deadline_ms,
                                announce.next_deadline_ms,
                            );
                            output
                        }
                    }
                };
                // LV-1440: a peer-up that leaves re-offers owed asks for the
                // next chunk at once, and a paced announce to the new peer
                // for a release a spacing on; the dispatch folds both.
                refresh_ifac!();
                dispatch_output(output, &mut registry, event_sink.as_mut(), &inner, &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs, remote_mgmt.as_ref(), discovery_storage.as_deref(), discovery_network_identity.as_deref(), &mut discovery_heard_ifac, &completions, &mut assembler, &plane_counters, &mut breakers, core_processor.as_mut(), &mut next_poll);
            }

            // Branch 6b: Tunnel synthesize initiation (Codeberg #64).
            //
            // A tunnel-capable TCP client fires here on every successful connect
            // (initial AND reconnect). We initiate the synthesize handshake
            // toward the peer so it (re)establishes the tunnel and restores the
            // paths it learned from us. A no-op for non-tunnel interfaces.
            Some(iface_id) = tunnel_notify_rx.recv() => {
                let output = {
                    let mut core = inner.lock_recover();
                    core.send_tunnel_synthesize(iface_id.0)
                };
                refresh_ifac!();
                dispatch_output(output, &mut registry, event_sink.as_mut(), &inner, &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs, remote_mgmt.as_ref(), discovery_storage.as_deref(), discovery_network_identity.as_deref(), &mut discovery_heard_ifac, &completions, &mut assembler, &plane_counters, &mut breakers, core_processor.as_mut(), &mut next_poll);
            }

            // Branch 7: Periodic storage flush (persist identities + packet
            // hashes). The node lock is held only to snapshot the dirty
            // state; the file read+merge+write runs on the blocking pool and
            // Branch 7b settles it (leviculum#44).
            _ = tokio::time::sleep_until(next_flush) => {
                if flush_in_flight.is_none() {
                    flush_in_flight = begin_flush(&inner);
                }
                next_flush = tokio::time::Instant::now() + Duration::from_secs(flush_interval_secs);
            }

            // Branch 7b: the off-lock flush write finished; brief re-lock to
            // clear the dirty flags the write covered.
            joined = async {
                match flush_in_flight.as_mut() {
                    Some(handle) => handle.await,
                    None => core::future::pending().await,
                }
            }, if flush_in_flight.is_some() => {
                flush_in_flight = None;
                settle_flush(&inner, joined);
            }

            // Branch 8: Runtime auto-connect of discovered interfaces (#32b).
            //
            // Reconcile the auto-connected interface set against the live
            // discovered-interface registry: spawn new auto-connectable
            // (Backbone/TCP) endpoints, and tear down interfaces whose backing
            // record is gone or that have stayed offline past the detach
            // threshold. Armed only while auto-connect is enabled.
            _ = async {
                match autoconnect_wake {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => core::future::pending::<()>().await,
                }
            } => {
                if let (Some(manager), Some(storage_root)) =
                    (autoconnect.as_mut(), discovery_storage.as_deref())
                {
                    let now_unix = crate::discovery::now_unix_secs();
                    let live = crate::discovery::list_discovered_interfaces(storage_root, now_unix);

                    // #151: operator-configured IFAC = any registered IFAC
                    // that did not arrive via this spawner (whose IFAC can be
                    // discovery-sourced and must not close an open node).
                    let operator_ifac_present = ifac_configs
                        .keys()
                        .any(|k| !autoconnect_spawned_ids.contains(k));
                    // Read live, exactly as Python reads
                    // `RNS.Reticulum.transport_enabled()` at auto-connect time
                    // (Discovery.py:671).
                    let (transport_enabled, default_announce_rate) = {
                        let core = inner.lock_recover();
                        let config = core.transport_config();
                        (config.enable_transport, config.default_announce_rate.clone())
                    };
                    let mut spawner = AutoConnectLiveSpawner {
                        next_id: &autoconnect_wiring.next_id,
                        new_iface_tx: &autoconnect_wiring.new_iface_tx,
                        reconnect_tx: &autoconnect_wiring.reconnect_tx,
                        corrupt_every: autoconnect_wiring.corrupt_every,
                        outbound_socket_hook: autoconnect_wiring.outbound_socket_hook.clone(),
                        liveness: autoconnect_wiring.liveness,
                        stats: &iface_stats_map,
                        teardown_ids: Vec::new(),
                        heard_ifac: &discovery_heard_ifac,
                        operator_ifac_present,
                        spawned_ids: &mut autoconnect_spawned_ids,
                        refused_warned: &mut autoconnect_refused_warned,
                        transport_enabled,
                    };
                    manager.poll(&live, now_unix, &mut spawner);
                    let mut teardown_ids: Vec<(InterfaceId, TeardownCause)> = spawner
                        .teardown_ids
                        .into_iter()
                        .map(|id| (id, TeardownCause::AutoconnectRetired))
                        .collect();

                    // Bootstrap-only lifecycle (Codeberg #416). A seed
                    // connection is detached once enough auto-discovered
                    // interfaces are online, and re-established when none are
                    // left — otherwise a node that loses its auto-connects has
                    // no way back into the network.
                    if let Some(bootstrap) = autoconnect_wiring.bootstrap.as_mut() {
                        let attached =
                            bootstrap.ifaces.iter().filter(|b| !b.ids.is_empty()).count();
                        match manager.bootstrap_action(attached) {
                            crate::autoconnect::BootstrapAction::Keep => {}
                            crate::autoconnect::BootstrapAction::Detach => {
                                for b in bootstrap.ifaces.iter_mut() {
                                    teardown_ids.extend(
                                        b.ids
                                            .drain(..)
                                            .map(|id| (id, TeardownCause::BootstrapDetached)),
                                    );
                                }
                            }
                            crate::autoconnect::BootstrapAction::ReAttach => {
                                reattach_bootstrap_interfaces(
                                    bootstrap,
                                    &autoconnect_wiring.next_id,
                                    &autoconnect_wiring.new_iface_tx,
                                    &autoconnect_wiring.reconnect_tx,
                                    autoconnect_wiring.corrupt_every,
                                    autoconnect_wiring.outbound_socket_hook.clone(),
                                    &autoconnect_wiring.guard,
                                    &inventory,
                                    transport_enabled,
                                    &default_announce_rate,
                                );
                            }
                        }
                    }

                    // Complete each requested teardown through the same cleanup
                    // path a hard `Disconnected` uses, so path/link state and
                    // the per-interface maps are consistently torn down.
                    for (iface_id, cause) in teardown_ids {
                        tracing::info!(
                            "discovery: tearing down {} interface {} ({})",
                            cause.label(),
                            iface_id,
                            registry.name_of(iface_id),
                        );
                        live_peer_counts.remove(&iface_id.0);
                        let output = {
                            let mut core = inner.lock_recover();
                            core.handle_interface_teardown(iface_id, cause.class())
                        };
                        refresh_ifac!();
                        dispatch_output(
                            output,
                            &mut registry,
                            event_sink.as_mut(),
                            &inner,
                            &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                            remote_mgmt.as_ref(),
                            discovery_storage.as_deref(),
                            discovery_network_identity.as_deref(),
                            &mut discovery_heard_ifac,
                            &completions,
            &mut assembler,
            &plane_counters,
                            &mut breakers,
                            core_processor.as_mut(),
                            &mut next_poll,
                        );
                        let _ = forget_interface_retry_state(
                            iface_id.0,
                            &mut retry_queues,
                            &mut retry_queue_warned,
                            &mut retry_queue_max_depth,
                        );
                        registry.remove(iface_id);
                        retire_from_inventory(
                            &inventory,
                            &iface_stats_map,
                            &local_client_count,
                            iface_id.0,
                        );
                        {
                            let mut stats = iface_stats_map.lock_recover();
                            stats.remove(&iface_id.0);
                        }
                    }
                }
                next_autoconnect = tokio::time::Instant::now() + AUTOCONNECT_POLL_INTERVAL;
            }

            // Branch 9: Periodic interface-discovery announcer (Codeberg #107).
            //
            // Self-advertise discoverable interfaces on
            // `rnstransport.discovery.interface` so a Python `rnsd` (or another
            // lnsd) discovers this node autonomously. Every job interval, pick
            // the most-overdue due interface and announce its pre-stamped
            // payload -- one interface per tick, matching Python
            // `InterfaceAnnouncer.job`. Armed only while discovery is enabled.
            _ = async {
                match discovery_announce_wake {
                    Some(t) => tokio::time::sleep_until(t).await,
                    None => core::future::pending::<()>().await,
                }
            } => {
                if let Some(wiring) = discovery_announce.as_mut() {
                    let now = tokio::time::Instant::now();
                    // Due = has a payload, and never announced or spacing
                    // elapsed. Pick the most overdue (largest time since last
                    // announce), like Python's `sort(key=now-last,
                    // reverse=True)[0]`. A job still waiting for its payload
                    // is not due (see `JobPayload`).
                    let selected = wiring
                        .jobs
                        .iter_mut()
                        .filter_map(|j| j.ready_app_data().is_some().then_some(j))
                        .filter(|j| match j.last_announce {
                            None => true,
                            Some(last) => now.duration_since(last) >= j.interval,
                        })
                        .max_by_key(|j| match j.last_announce {
                            None => Duration::MAX,
                            Some(last) => now.duration_since(last),
                        });

                    if let Some(job) = selected {
                        job.last_announce = Some(now);
                        let app_data = job.ready_app_data().map(<[u8]>::to_vec).unwrap_or_default();
                        let label = job.label.clone();
                        let output = {
                            let mut core = inner.lock_recover();
                            core.announce_destination(&wiring.dest_hash, Some(&app_data))
                        };
                        match output {
                            Ok(output) => {
                                tracing::debug!(
                                    "discovery: self-advertised interface \"{}\" ({}B)",
                                    label,
                                    app_data.len(),
                                );
                                refresh_ifac!();
                                dispatch_output(
                                    output,
                                    &mut registry,
                                    event_sink.as_mut(),
                                    &inner,
                                    &mut retry_queues, &mut retry_queue_warned, &mut retry_queue_max_depth, &ifac_configs,
                                    remote_mgmt.as_ref(),
                                    discovery_storage.as_deref(),
                                    discovery_network_identity.as_deref(),
                                    &mut discovery_heard_ifac,
                                    &completions,
            &mut assembler,
            &plane_counters,
                                    &mut breakers,
                                    core_processor.as_mut(),
                                    &mut next_poll,
                                );
                            }
                            Err(e) => {
                                tracing::warn!(
                                    "discovery: self-advertise announce for \"{}\" failed: {e:?}",
                                    label,
                                );
                            }
                        }
                    }

                    next_discovery_announce = Some(tokio::time::Instant::now() + wiring.job_interval);
                }
            }
        }
    }

    // No event can be observed past this point: resolve every pending
    // completion waiter with NodeStopped rather than letting it park on a
    // node that will never answer (C5), after the shutdown drain above has
    // dispatched — and observed — everything still queued. The close itself
    // rides `_close_on_exit`'s Drop (armed at loop entry), so a panic
    // unwinding out of the loop resolves waiters the same way an orderly
    // exit does — a parked future must not outlive the loop task either way.
}

/// Production [`AutoConnectSpawner`](crate::autoconnect::AutoConnectSpawner):
/// spawns discovered TCP endpoints as reconnecting TCP-client interfaces and
/// registers them with the running event loop via `new_iface_tx`, exactly like
/// the static and hot-plug interface paths. Teardown is deferred: the manager
/// records the ids and the event loop completes removal through the shared
/// `Disconnected` cleanup so path/link state stays consistent.
struct AutoConnectLiveSpawner<'a> {
    next_id: &'a Arc<AtomicUsize>,
    new_iface_tx: &'a mpsc::Sender<InterfaceHandle>,
    reconnect_tx: &'a mpsc::Sender<InterfaceId>,
    corrupt_every: Option<u64>,
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    liveness: TcpLiveness,
    /// Shared counters per registered interface; carries the live online
    /// state the spawned client tasks maintain (L-0020).
    stats: &'a InterfaceStatsMap,
    teardown_ids: Vec<InterfaceId>,
    /// #151: hearing-interface IFAC per discovered endpoint (inherit rule).
    heard_ifac: &'a HeardIfacMap,
    /// #151: whether any operator-configured IFAC exists on this node
    /// (discovery-sourced IFAC on auto-connected clients excluded).
    operator_ifac_present: bool,
    /// #151: ids of every interface this spawner path ever spawned.
    spawned_ids: &'a mut std::collections::BTreeSet<usize>,
    /// #151: endpoints already warned about as refused (fail closed).
    refused_warned: &'a mut std::collections::BTreeSet<[u8; leviculum_core::discovery::STAMP_SIZE]>,
    /// Whether this node routes for others. An auto-connected interface comes
    /// up as a gateway on a transport node and stays `Full` otherwise, which
    /// is Python `mode = MODE_GATEWAY if transport_enabled() else None`
    /// (`Discovery.py:671`; `_add_interface` turns that `None` into
    /// `MODE_FULL`, Reticulum.py:1069). Read live at poll time, as Python
    /// reads it.
    transport_enabled: bool,
}

impl crate::autoconnect::AutoConnectSpawner for AutoConnectLiveSpawner<'_> {
    fn spawn_tcp_client(
        &mut self,
        name: &str,
        host: &str,
        port: u16,
        rec: &leviculum_core::discovery::DiscoveredInterfaceRecord,
    ) -> Option<InterfaceId> {
        // #151: resolve the IFAC this client must carry BEFORE any socket
        // work; a refusal (fail closed) must not open a connection at all.
        let ifac = match resolve_autoconnect_ifac(
            rec.ifac_netname.as_deref(),
            rec.ifac_netkey.as_deref(),
            self.heard_ifac.get(&rec.discovery_hash),
            self.operator_ifac_present,
        ) {
            AutoConnectIfac::Open => None,
            AutoConnectIfac::Protected(cfg) => Some(*cfg),
            AutoConnectIfac::Refused { reason } => {
                if self.refused_warned.insert(rec.discovery_hash) {
                    tracing::warn!(
                        "discovery: NOT auto-connecting {} \"{}\" at {}:{}: {} (fail closed)",
                        rec.interface_type,
                        rec.name,
                        host,
                        port,
                        reason,
                    );
                }
                return None;
            }
        };
        // Fast path: a literal IP endpoint (the common discovery case) parses
        // without touching the resolver. Fall back to a name lookup otherwise.
        let addr: SocketAddr = match format!("{host}:{port}").parse() {
            Ok(a) => a,
            Err(_) => (host, port).to_socket_addrs().ok()?.next()?,
        };
        let id = InterfaceId(
            self.next_id
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed),
        );
        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id,
            name: name.to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: TCP_DEFAULT_BUFFER_SIZE,
            corrupt_every: self.corrupt_every,
            reconnect_interval: Duration::from_secs(5),
            max_reconnect_tries: None,
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: Some(self.reconnect_tx.clone()),
            // Auto-connected (discovered) TCP clients do not yet initiate the
            // tunnel synthesize handshake: their core-side interface hash is not
            // registered on this dynamic path (Codeberg #64 covers static TCP
            // clients). They still respond to peer-initiated tunnels.
            tunnel_notify: None,
            socks_target: None,
            shutdown: None,
            outbound_socket_hook: self.outbound_socket_hook.clone(),
            liveness: self.liveness,
            failover: None,
        });
        // A discovered peer we dialled ourselves comes up as a gateway while
        // this node routes for others, and stays `Full` otherwise: Python
        // `mode = MODE_GATEWAY if RNS.Reticulum.transport_enabled() else None`
        // (Discovery.py:671), where `_add_interface` substitutes MODE_FULL for
        // that `None` (Reticulum.py:1069). The dynamic-registration branch
        // hands `info.mode` to `set_interface_mode`, so a path request for a
        // destination we have never seen is re-originated over this link
        // (`InterfaceMode::discovers_paths`, Codeberg #104).
        if self.transport_enabled {
            handle.info.mode = leviculum_core::traits::InterfaceMode::Gateway;
        }
        // #151: carry the resolved IFAC on the handle; the dynamic-
        // registration branch applies `info.ifac` to core + ifac_configs
        // exactly like a server-accepted child (the fc1bae4 mechanism).
        if let Some(cfg) = ifac {
            tracing::info!(
                "discovery: auto-connect \"{}\" carries IFAC ({})",
                rec.name,
                if rec.ifac_netname.is_some() || rec.ifac_netkey.is_some() {
                    "advertised by the discovered peer"
                } else {
                    "inherited from the hearing interface"
                },
            );
            handle.info.ifac = Some(cfg);
        }
        self.spawned_ids.insert(id.0);
        // Register with the running loop; the `new_interface_rx` branch does
        // the map/announce bookkeeping on the next iteration.
        self.new_iface_tx.try_send(handle).ok()?;
        Some(id)
    }

    fn teardown(&mut self, id: InterfaceId) {
        self.teardown_ids.push(id);
    }

    fn is_online(&self, id: InterfaceId) -> bool {
        self.stats
            .lock_recover()
            .get(&id.0)
            .map(|c| c.is_online())
            .unwrap_or(false)
    }
}

/// Bounded graceful flush of the interface outgoing queues during shutdown
/// (Codeberg #77). After the shutdown drain has dispatched queued outputs to
/// the interfaces, their tasks still need to pop each packet and `write_all`
/// it to the socket. This waits for every interface's outgoing channel to
/// drain, then a short [`SHUTDOWN_FLUSH_MARGIN`] for the final in-flight write,
/// before returning and letting the runtime abort the tasks. Bounded by
/// [`SHUTDOWN_FLUSH_BOUND`] so a wedged or back-pressured interface cannot hang
/// teardown. Returns immediately when nothing is queued (clean teardown).
async fn flush_outgoing_on_shutdown(registry: &InterfaceRegistry) {
    fn pending(registry: &InterfaceRegistry) -> usize {
        registry
            .handles()
            .iter()
            .map(|h| h.outgoing.max_capacity() - h.outgoing.capacity())
            .sum()
    }

    if pending(registry) == 0 {
        return;
    }
    let deadline = tokio::time::Instant::now() + SHUTDOWN_FLUSH_BOUND;
    loop {
        let remaining = pending(registry);
        if remaining == 0 {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            tracing::warn!(
                "shutdown flush bound ({} ms) reached with {} packet(s) still queued",
                SHUTDOWN_FLUSH_BOUND.as_millis(),
                remaining,
            );
            return;
        }
        // Yields to the co-scheduled interface tasks so they pop and write.
        tokio::time::sleep(SHUTDOWN_FLUSH_POLL).await;
    }
    // The outgoing channels are empty: the interface tasks have popped every
    // packet, but the last write_all may still be in flight. Yield a short
    // margin so it completes before the runtime aborts the task.
    tokio::time::sleep(SHUTDOWN_FLUSH_MARGIN).await;
}

/// Fire every interface's carrier-teardown hook and wait — bounded by one
/// shared [`CARRIER_TEARDOWN_BOUND`] deadline — for the acks (leviculum#443
/// follow-on; see [`crate::interfaces::InterfaceHandle::teardown`]). A BLE
/// link left open at process death is only released by the peer's BlueZ
/// deferred disconnect, 2.3-2.5 s later on btvirt; closed here it is gone
/// before the runtime aborts the task. Returns immediately when no interface
/// registered a hook, which is every configuration without one.
async fn teardown_carriers_on_shutdown(registry: &mut InterfaceRegistry) {
    let mut acks = Vec::new();
    for handle in registry.handles_mut_slice().iter_mut() {
        if let Some(hook) = handle.teardown.take() {
            let (ack_tx, ack_rx) = tokio::sync::oneshot::channel();
            if hook.send(ack_tx).is_ok() {
                acks.push((handle.info.name.clone(), ack_rx));
            }
        }
    }
    if acks.is_empty() {
        return;
    }
    let deadline = tokio::time::Instant::now() + CARRIER_TEARDOWN_BOUND;
    for (name, ack) in acks {
        if tokio::time::timeout_at(deadline, ack).await.is_err() {
            tracing::warn!(
                "carrier teardown bound ({} ms) reached waiting on {name}",
                CARRIER_TEARDOWN_BOUND.as_millis(),
            );
            return;
        }
    }
}

/// The deadline the driver schedules against when the core's own output and
/// the processor's `on_tick` output are dispatched separately.
///
/// Codeberg #196: the two used to be folded together with `TickOutput::merge`
/// before the deadline was read, so the driver saw one `next_deadline_ms`. The
/// merge had to go — it also routed the processor's synthetic events into the
/// tap, the `/status` responder and the discovery registry — but the
/// *scheduling* half of it was correct and has to survive the split verbatim.
/// This is that half, lifted out so it can be pinned against
/// `TickOutput::merge` directly rather than argued
/// (`merged_next_deadline_matches_what_tickoutput_merge_computed`).
fn merged_next_deadline(core_ms: Option<u64>, processor_ms: Option<u64>) -> Option<u64> {
    match (core_ms, processor_ms) {
        (Some(a), Some(b)) => Some(a.min(b)),
        (a, b) => a.or(b),
    }
}

/// Whether an interface event names an index the core already tore down
/// (989), and if so, say so once.
///
/// A reconnect notification (`interfaces/tcp.rs`, `notify.try_send`) or a
/// peer transition (`peer_event_rx`) is sent by the interface task and can
/// sit in its channel while the loop retires the interface — an
/// auto-connect client detached past `DETACH_THRESHOLD_SECS` in the same
/// second it reconnected. Acting on it would hand the core configuration
/// and peer state for an index nothing will ever clean up again: Branch 6
/// re-applies the IFAC config (one `IfacConfig` leaked per occurrence) and
/// Branch 6c sets a peer count and pulls paths toward a peer on it. The
/// core's own refusal (`IFACE_UP_STALE`, 981) covers only the re-announce.
///
/// The core's tombstone is the discriminator rather than the registry:
/// an index not yet registered is absent from the registry too, and its
/// events can lead its registration across the loop's unbiased `select!`
/// (`pending_removals` exists for the same crossing), while a tombstoned
/// index is one that was registered and has since gone.
fn retired_interface_event(
    inner: &Arc<Mutex<StdNodeCore>>,
    iface_id: InterfaceId,
    kind: &'static str,
) -> bool {
    let retired = inner.lock_recover().interface_torn_down(iface_id.0);
    if retired {
        tracing::debug!(event = "IFACE_EVENT_STALE", idx = iface_id.0, kind = kind);
    }
    retired
}

/// Core-lock hold times of the event loop, for measurement only (LV-1454).
///
/// Compiled in only with the `lock-probe` feature, which no package and no
/// default build turns on; without it every probe line in `run_event_loop`
/// is compiled out and costs nothing. `HEAD_NS` takes one sample per loop
/// turn (the lock the loop head holds), `PACKET_NS` one per inbound packet
/// (the lock `apply_inbound!` holds around the core call). `HEAD_SPIN_NS`
/// is the positive control: a busy-wait of that many nanoseconds inside the
/// head's lock, zero unless a measurement sets it.
#[cfg(feature = "lock-probe")]
pub(crate) mod lock_probe {
    use std::sync::atomic::{AtomicUsize, Ordering};
    use std::sync::Mutex;
    use std::time::{Duration, Instant};

    pub(crate) static HEAD_NS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    pub(crate) static PACKET_NS: Mutex<Vec<u64>> = Mutex::new(Vec::new());
    pub(crate) static HEAD_SPIN_NS: AtomicUsize = AtomicUsize::new(0);
    /// Event loops running in this process, and event loops ever started:
    /// every loop pushes into the same sample vectors, so a measurement is
    /// valid only while its own loop is the one alive and no other started.
    pub(crate) static LOOPS_LIVE: AtomicUsize = AtomicUsize::new(0);
    pub(crate) static LOOPS_STARTED: AtomicUsize = AtomicUsize::new(0);

    /// Counts one running event loop for as long as it lives.
    pub(crate) struct LiveLoop;

    impl LiveLoop {
        pub(crate) fn enter() -> Self {
            LOOPS_STARTED.fetch_add(1, Ordering::SeqCst);
            LOOPS_LIVE.fetch_add(1, Ordering::SeqCst);
            LiveLoop
        }
    }

    impl Drop for LiveLoop {
        fn drop(&mut self) {
            LOOPS_LIVE.fetch_sub(1, Ordering::SeqCst);
        }
    }

    /// The positive control's busy-wait, inside the head's lock.
    pub(crate) fn spin_in_head() {
        let ns = HEAD_SPIN_NS.load(Ordering::Relaxed);
        if ns > 0 {
            let start = Instant::now();
            let span = Duration::from_nanos(ns as u64);
            while start.elapsed() < span {
                std::hint::spin_loop();
            }
        }
    }

    /// File one span, taken before the lock was released.
    pub(crate) fn push(samples: &Mutex<Vec<u64>>, span: Duration) {
        if let Ok(mut samples) = samples.lock() {
            samples.push(u64::try_from(span.as_nanos()).unwrap_or(u64::MAX));
        }
    }
}

/// Bring `next_poll` forward to a deadline on the core clock, `deadline_ms`,
/// with the core clock read as `now_ms`. Called from `dispatch_output` with
/// the deadline every output carries (LV-1480): work the core asked for
/// outside the timer otherwise waited for the timer's next tick, up to a
/// second (LV-1440, LV-1448).
fn fold_core_deadline(next_poll: &mut tokio::time::Instant, deadline_ms: Option<u64>, now_ms: u64) {
    if let Some(deadline_ms) = deadline_ms {
        let delta = deadline_ms.saturating_sub(now_ms);
        let wake_at = tokio::time::Instant::now() + Duration::from_millis(delta);
        if wake_at < *next_poll {
            *next_poll = wake_at;
        }
    }
}

/// The core deadline `dispatch_output` folds: `deadline_ms`, but never before
/// `now_ms + 1`. The timer arm clamps its own interval to at least 1 ms
/// for the same reason: a deadline `handle_timeout` leaves in the past
/// (one it cannot act on yet) must not turn the loop into a spin that
/// never yields the lock.
fn core_wake_deadline(deadline_ms: Option<u64>, now_ms: u64) -> Option<u64> {
    deadline_ms.map(|d| d.max(now_ms.saturating_add(1)))
}

/// Bring `next_poll` forward to `delay` from now. `dispatch_output` uses it
/// for the early look a held reliable delivery needs (#280); a deadline on
/// the core clock, the core's or a processor's, goes through
/// [`fold_core_deadline`] instead.
fn tighten_next_poll(next_poll: &mut tokio::time::Instant, delay: Option<Duration>) {
    if let Some(delay) = delay {
        let wake_at = tokio::time::Instant::now() + delay;
        if wake_at < *next_poll {
            *next_poll = wake_at;
        }
    }
}

/// Dispatch a TickOutput: drain retry queues, route Actions to interfaces, forward Events.
///
/// `event_sink` is `None` when the node was built with `without_events()`;
/// in that case, `output.events` is dropped at the end of this function
/// without being forwarded — identical to the NRF daemon path, where
/// the events vector simply falls out of scope.
///
/// Brings `next_poll`, the instant the loop's timer arm sleeps until,
/// forward to every deadline this dispatch learns of (LV-1480): the core's
/// own (`output.next_deadline_ms`, computed by the core call that made the
/// output), the one a `/status` response or the processor's answer carries
/// (through the recursive dispatch), the processor tap's, and the early
/// look a held reliable delivery needs. It returns nothing, so no caller
/// can drop a deadline; `tests/driver_loop_deadline_fold.rs` holds every
/// call to handing it the loop's own `next_poll`.
#[allow(clippy::too_many_arguments)]
fn dispatch_output(
    mut output: TickOutput,
    registry: &mut InterfaceRegistry,
    mut event_sink: Option<&mut EventSink>,
    inner: &Arc<Mutex<StdNodeCore>>,
    retry_queues: &mut BTreeMap<usize, RetryQueue>,
    retry_queue_warned: &mut std::collections::BTreeSet<usize>,
    retry_queue_max_depth: &mut BTreeMap<usize, usize>,
    ifac_configs: &BTreeMap<usize, leviculum_core::ifac::IfacConfig>,
    remote_mgmt: Option<&RemoteMgmtResponder>,
    discovery_storage: Option<&Path>,
    discovery_network_identity: Option<&leviculum_core::Identity>,
    discovery_heard_ifac: &mut HeardIfacMap,
    completions: &CompletionRegistry,
    assembler: &mut SegmentAssembler,
    plane_counters: &PlaneCounters,
    breakers: &mut BTreeMap<usize, breaker::PeerBreaker>,
    core_processor: Option<&mut processor::ProcessorSlot>,
    next_poll: &mut tokio::time::Instant,
) {
    // Drain retry queues before dispatching new actions
    let drain_now_ms = inner.lock_recover().now_ms();
    drain_retry_queues(retry_queues, registry, drain_now_ms);

    // leviculum#66: ask each peer's breaker BEFORE handing the actions to
    // `dispatch_actions`, because that is where masking happens. A packet
    // shed here costs a state check; the same packet shed one layer down has
    // already paid an Ed25519 signature and an HKDF mask stream for a frame
    // the interface was never going to take.
    let mut shed_by_iface: BTreeMap<usize, u64> = BTreeMap::new();
    let mut attempted_by_iface: BTreeMap<usize, u64> = BTreeMap::new();
    output.actions.retain(|action| {
        let leviculum_core::transport::Action::SendPacket { iface, data, .. } = action else {
            // Only directed traffic is breakable. A broadcast is not aimed at
            // the congested peer in particular, and `dispatch_actions` never
            // re-queues one anyway.
            return true;
        };
        let b = breakers.entry(iface.0).or_default();
        match b.admits(drain_now_ms, data) {
            breaker::Admit::Send => {
                *attempted_by_iface.entry(iface.0).or_default() += 1;
                true
            }
            breaker::Admit::Shed => {
                *shed_by_iface.entry(iface.0).or_default() += 1;
                false
            }
        }
    });
    for (iface_idx, n) in &shed_by_iface {
        plane_counters
            .shed_packets
            .fetch_add(*n, std::sync::atomic::Ordering::Relaxed);
        tracing::debug!(
            iface = iface_idx,
            peer = registry.name_of(InterfaceId(*iface_idx)),
            shed = *n,
            "outbound circuit open — shedding before mask"
        );
    }

    // The core's deadline as the call that made this output left it
    // (LV-1480). Read on the clock now, a little after the core computed
    // it, so the wake can only come early, never late; floored at 1 ms
    // ahead so a deadline `handle_timeout` cannot act on yet does not spin
    // the loop.
    fold_core_deadline(
        next_poll,
        core_wake_deadline(output.next_deadline_ms, drain_now_ms),
        drain_now_ms,
    );

    // Dispatch new actions to interfaces (protocol logic in core). The
    // registry's own slice, not a collected one: this runs on every tick
    // (513).
    let result = leviculum_core::transport::dispatch_actions(
        registry.handles_mut_slice(),
        output.actions,
        ifac_configs,
    );
    // +ciris (leviculum#102): a datagram a full interface refused is shed,
    // not queued for retry; count it where the node's drops are counted.
    if result
        .drops
        .iter()
        .any(|(_, r)| *r == leviculum_core::transport::DropReason::DatagramShed)
    {
        let shed = leviculum_core::transport::DispatchResult {
            retries: Vec::new(),
            errors: Vec::new(),
            drops: result
                .drops
                .iter()
                .filter(|(_, r)| *r == leviculum_core::transport::DropReason::DatagramShed)
                .copied()
                .collect(),
        };
        inner.lock_recover().record_dispatch_drops(&shed);
    }

    // Log dispatch errors.
    //
    // #25 — a `Disconnected` error here means the frame was DESTROYED: the
    // interface died with it in flight and the driver cannot re-home it (its
    // link died too). Logging alone made that loss invisible above the driver,
    // so a consumer's (correct) retry/backoff path was never told the dispatch
    // failed and could never engage. Count the losses per interface and EMIT
    // them, so the sender can re-send on a fresh link.
    // leviculum#66: feed the breakers. A tick counts as one failure if the
    // interface refused anything on it, and as a success only if it refused
    // nothing — tick granularity, not packet granularity, so "three tries"
    // means three rounds of being refused rather than three frames inside a
    // single congested burst.
    let mut refused_by_iface: BTreeMap<usize, u64> = BTreeMap::new();
    for (iface_id, error) in &result.errors {
        if matches!(error, InterfaceError::BufferFull) {
            *refused_by_iface.entry(iface_id.0).or_default() += 1;
        }
    }
    let mut breaker_events: Vec<NodeEvent> = Vec::new();
    for (iface_idx, attempted) in &attempted_by_iface {
        let refused = refused_by_iface.get(iface_idx).copied().unwrap_or(0);
        let b = breakers.entry(*iface_idx).or_default();
        let was_open = b.state(drain_now_ms) != breaker::BreakerState::Closed;
        if refused > 0 {
            b.on_send_failed(drain_now_ms);
        } else if *attempted > 0 {
            b.on_send_ok();
        }
        let is_open = b.state(drain_now_ms) != breaker::BreakerState::Closed;
        if was_open != is_open {
            let shed_packets = b.shed_packets();
            let state = b.state(drain_now_ms);
            if is_open {
                tracing::warn!(
                    iface = iface_idx,
                    peer = registry.name_of(InterfaceId(*iface_idx)),
                    state = state.label(),
                    cooldown_ms = b.cooldown_ms(),
                    trips = b.trips(),
                    shed_bytes = b.shed_bytes(),
                    "outbound circuit OPEN — this peer is not draining, so new \
                     directed traffic to it is shed before masking. Proofs still \
                     go out; a probe follows after the cooldown"
                );
            } else {
                tracing::info!(
                    iface = iface_idx,
                    peer = registry.name_of(InterfaceId(*iface_idx)),
                    state = state.label(),
                    shed_packets,
                    shed_bytes = b.shed_bytes(),
                    "outbound circuit closed — peer is draining again"
                );
            }
            breaker_events.push(NodeEvent::PeerCongested {
                interface_id: *iface_idx,
                congested: is_open,
                shed_packets,
            });
        }
    }
    if let Some(sink) = event_sink.as_mut() {
        for ev in breaker_events {
            sink.emit(ev);
        }
    }

    // Publish the per-interface breaker gauges. Per interface on purpose: a
    // peer that will not drain is a property of that one peer, and #66's
    // canonical had 129 healthy peers beside the one that dropped 34k/day —
    // a node-wide total cannot name which.
    if !attempted_by_iface.is_empty() || !shed_by_iface.is_empty() {
        for h in registry.handles_mut_slice() {
            if let Some(b) = breakers.get_mut(&h.info.id.0) {
                let open = b.state(drain_now_ms) != breaker::BreakerState::Closed;
                h.counters
                    .circuit_open
                    .store(open, std::sync::atomic::Ordering::Relaxed);
                h.counters
                    .shed_packets
                    .store(b.shed_packets(), std::sync::atomic::Ordering::Relaxed);
            }
        }
    }

    let mut disconnected_drops: BTreeMap<usize, usize> = BTreeMap::new();
    for (iface_id, error) in &result.errors {
        match error {
            InterfaceError::BufferFull => {
                tracing::trace!("Interface {} buffer full", iface_id);
            }
            InterfaceError::Disconnected => {
                tracing::warn!("Interface {} disconnected during dispatch", iface_id);
                *disconnected_drops.entry(iface_id.0).or_default() += 1;
            }
        }
    }
    let drop_events: Vec<NodeEvent> = disconnected_drops
        .into_iter()
        .map(|(iface_id, count)| {
            tracing::warn!(
                "Interface {} destroyed {} in-flight frame(s) on dispatch — the sender MUST \
                 re-send on a fresh link (#25)",
                iface_id,
                count
            );
            NodeEvent::FramesDropped {
                iface_id,
                count,
                reason: FrameDropReason::DispatchDisconnected,
            }
        })
        .collect();

    // Completion futures (leviculum#42): observed here — the one place every
    // event flows, ahead of `EventSink::emit` — so waiters resolve in daemon
    // mode (`event_sink` None) too. The node lock is NOT held at this point;
    // the registry is a leaf and must stay one (see completions.rs).
    // Multi-segment assembly (leviculum#62) runs BEFORE observation and
    // emission, so the registry, the tap and the consumer all see the same
    // whole-transfer event rather than slices.
    output.events = assembler.process(std::mem::take(&mut output.events));
    if let Some(egress) = registry.egress() {
        // +ciris: a closed link's egress hint goes with it, and streams make
        // room for a call.
        for ev in &output.events {
            match (ev, registry.bulk()) {
                (NodeEvent::LinkClosed { link_id, .. }, bulk) => {
                    egress.forget_link(link_id.as_bytes());
                    if let Some(bulk) = bulk {
                        bulk.link_closed(link_id);
                    }
                }
                (NodeEvent::LinkDatagramReceived { data, .. }, Some(bulk)) => {
                    bulk.heard_call(data.len())
                }
                (
                    NodeEvent::LinkKeyed {
                        link_id,
                        key,
                        state,
                    },
                    Some(bulk),
                ) => bulk.link_keyed(link_id, *key, *state),
                _ => {}
            }
        }
    }

    for ev in drop_events.iter().chain(output.events.iter()) {
        completions.observe(ev);
    }

    queue_send_retries(
        result.retries,
        retry_queues,
        retry_queue_warned,
        retry_queue_max_depth,
        plane_counters,
        registry,
    );

    // Remove empty queues to avoid accumulating stale entries.
    // Transport reads per-interface readiness from the
    // interface_next_slot_ms backchannel.
    retry_queues.retain(|_, queue| !queue.is_empty());

    // Publish the live retry depth (leviculum#63) so an operator can watch it
    // climb through `plane_stats()` instead of learning about it from the
    // first dropped packet.
    plane_counters.retry_queued.store(
        retry_queues.values().map(VecDeque::len).sum(),
        std::sync::atomic::Ordering::Relaxed,
    );

    // Clear the per-queue warned flag when the queue drops back
    // below RETRY_QUEUE_DEPTH_WARN so a future re-crossing re-emits
    // the warning. Also drop entries for queues that no longer exist.
    retry_queue_warned.retain(|idx| {
        retry_queues
            .get(idx)
            .map(|q| q.len() >= RETRY_QUEUE_DEPTH_WARN)
            .unwrap_or(false)
    });

    // Push per-interface next_slot_ms + max_airtime_ms into the
    // Transport backchannels. Transport can't hold handles
    // sans-I/O), so the driver mirrors both quantities here.
    // next_slot_ms is read by the announce-retry / direct-send
    // path; max_airtime_ms feeds the jitter-window helper that
    // scales announce retry randomness with the slowest link's
    // airtime.
    push_interface_state(registry, inner);

    // Remote-management `/status` responder (Codeberg #86). Runs even in
    // daemon mode: it consumes `RequestReceived` straight from the raw
    // `TickOutput` rather than the forwarded event stream, so it works with
    // `without_events()`. The core has already applied the destination and
    // allow-list checks before emitting the event, so any request that
    // reaches here is authorised. The response `TickOutput` is dispatched
    // after event forwarding to keep the borrow of `output.events` short.
    let mut mgmt_responses: Vec<TickOutput> = Vec::new();
    if let Some(responder) = remote_mgmt {
        for event in &output.events {
            if let NodeEvent::RequestReceived {
                link_id,
                request_id,
                path,
                data,
                ..
            } = event
            {
                if let Some(resp) =
                    responder.handle_request(inner, link_id, request_id, path, data, completions)
                {
                    mgmt_responses.push(resp);
                }
            }
        }
    }

    // Discovered-interface registry (Codeberg #32): a validated announce on the
    // `rnstransport.discovery.interface` destination is persisted as a
    // discovered-interface record. Detection is by the destination's name hash,
    // so it stays independent of the announcing node's identity (like Python's
    // aspect-filtered announce handler). Reads the same raw `output.events` as
    // the mgmt responder, so it works in daemon mode (no app event sink).
    if let Some(storage_root) = discovery_storage {
        for event in &output.events {
            if let NodeEvent::AnnounceReceived {
                announce,
                interface_index,
            } = event
            {
                record_discovery_announce(
                    inner,
                    storage_root,
                    announce,
                    discovery_network_identity,
                    *interface_index,
                    ifac_configs,
                    discovery_heard_ifac,
                );
            }
        }
    }

    // Registered core processor (Codeberg #196). Reads the SAME raw
    // `output.events` as the mgmt responder and the discovery registry, and
    // for the same reason plus a sharper one: seven of the event types LXMF
    // needs — `PacketReceived` and `LinkDataReceived` among them, i.e. how a
    // message arrives — are `EventClass::Data`, so the sink below is entitled
    // to drop them. A processor fed from the forwarded stream would lose
    // inbound messages with nothing underneath to retransmit them. The tap
    // therefore has to be here, ahead of `EventSink::emit`.
    //
    // The driver's own `FramesDropped` notices are tapped ALONGSIDE the core's
    // events, in the order the sink will see them. They are built above, in
    // this same call, and never pass through `handle_packet` — so the tap's
    // "everything your actions cause comes back on a later tick" only holds if
    // they are fed in here. #25's whole point is that the sender must re-send
    // on a fresh link, and a processor that issued the `SendPacket` is the
    // sender.
    //
    // Its output is dispatched after event forwarding, with the processor
    // detached — see `processor::run_event_tap` for the recursion bound.
    //
    // The event list is built only when a processor is registered: without
    // one it was an allocation per tick that nothing read (513).
    //
    // The tap's deadline and the core's as the hook left it are folded
    // here; see `processor::run_event_tap` for why the second is apart.
    let (processor_output, tap_core_deadline) = match core_processor {
        Some(slot) => {
            let tap_events: Vec<&NodeEvent> =
                drop_events.iter().chain(output.events.iter()).collect();
            processor::run_event_tap(slot, inner, &tap_events)
        }
        None => (None, None),
    };
    fold_core_deadline(
        next_poll,
        core_wake_deadline(
            merged_next_deadline(
                processor_output
                    .as_ref()
                    .and_then(|out| out.next_deadline_ms),
                tap_core_deadline,
            ),
            drain_now_ms,
        ),
        drain_now_ms,
    );

    // Forward events to the application via the split-plane EventSink:
    // control events with priority (anything the full channel cannot take is
    // counted and reported to the consumer as ControlPlaneOverflow), data
    // events droppable under load (Codeberg #71).
    // When event_sink is None (daemon-mode, built via `without_events()`),
    // events are dropped here without forwarding — the events vector
    // simply falls out of scope at the end of this function.
    let mut reliable_retry = None;
    if let Some(event_sink) = event_sink.as_deref_mut() {
        // #280 — anything the data plane had no room for last time goes out
        // first, before this dispatch's own events, so a channel's messages
        // reach the application in the order the sender sent them. Done on
        // every dispatch (not only when events are present) so a held message
        // leaves on the next poll even if the link then goes quiet.
        event_sink.flush_reliable();
        // #25 — the frames-destroyed signal rides the SAME sink as core's own
        // events, so a consumer learns of the loss on the stream it already
        // reads. Emitted first: the loss happened before anything core queued
        // here, and a sender reacting to it should not have to wait behind them.
        for event in drop_events {
            event_sink.emit(event);
        }
        for event in output.events {
            if let NodeEvent::LinkEstablished { link_id, .. } = &event {
                tracing::debug!("Link established: {:?}", link_id);
            }
            event_sink.emit(event);
        }
        if !event_sink.reliable_pending.is_empty() {
            // Still holding a proofed message the application has no room for.
            // Ask for an early wake-up so it leaves as soon as it drains,
            // rather than waiting for whatever else happens to run the loop.
            reliable_retry = Some(RELIABLE_HOLD_RETRY);
        }
    }

    // Dispatch the `/status` responses produced above. `remote_mgmt` is None
    // on the recursive call: a response carries no `RequestReceived`, so this
    // never recurses further.
    for resp in mgmt_responses {
        dispatch_output(
            resp,
            registry,
            None,
            inner,
            retry_queues,
            retry_queue_warned,
            retry_queue_max_depth,
            ifac_configs,
            None,
            // Management responses carry no announces; no discovery persistence.
            None,
            None,
            discovery_heard_ifac,
            completions,
            assembler,
            plane_counters,
            breakers,
            // The `/status` response is the driver's own; it is not the
            // processor's business and must not re-enter the tap.
            None,
            // A response sent as a Resource carries the resource's deadline.
            next_poll,
        );
    }

    // Dispatch the processor's answer on the driver's own send path — the same
    // `dispatch_actions` call its own outputs take, in this same tick. That is
    // what lets `PacketProofRequested`/`LinkProofRequested`/`ResourceAdvertised`
    // be answered synchronously rather than deferred to a later tick.
    //
    // `core_processor: None` on the recursive call is the recursion bound:
    // depth is exactly one, so a processor never sees the events it emitted.
    if let Some(resp) = processor_output {
        dispatch_output(
            resp,
            registry,
            // The processor's answer produces ordinary core events (a
            // `ResourceTransferStarted` behind an `accept_resource`, say).
            // They belong on the application's stream like any other.
            event_sink,
            inner,
            retry_queues,
            retry_queue_warned,
            retry_queue_max_depth,
            ifac_configs,
            None,
            None,
            None,
            discovery_heard_ifac,
            completions,
            assembler,
            plane_counters,
            breakers,
            None,
            next_poll,
        );
    }

    // #280: a held reliable delivery needs the loop back soon.
    tighten_next_poll(next_poll, reliable_retry);
}

/// Persist a discovery announce into the discovered-interface registry, if it
/// is one. Filters by the `rnstransport.discovery.interface` destination name
/// hash, validates+decodes the announce `app_data` (PoW stamp check), and
/// writes the record under `<storage>/discovery/interfaces` (Codeberg #32).
///
/// Non-discovery announces (the overwhelming majority) are rejected by the
/// name-hash compare before any parsing, so this stays cheap on the hot path.
#[allow(clippy::too_many_arguments)]
fn record_discovery_announce(
    inner: &Arc<Mutex<StdNodeCore>>,
    storage_root: &Path,
    announce: &leviculum_core::ReceivedAnnounce,
    network_identity: Option<&leviculum_core::Identity>,
    interface_index: usize,
    ifac_configs: &BTreeMap<usize, leviculum_core::ifac::IfacConfig>,
    heard_ifac: &mut HeardIfacMap,
) {
    use leviculum_core::discovery::{APP_NAME, DISCOVERY_ASPECTS, MIN_REQUIRED_STAMP_VALUE};

    let discovery_name_hash =
        leviculum_core::Destination::compute_name_hash(APP_NAME, &DISCOVERY_ASPECTS);
    if announce.name_hash() != &discovery_name_hash {
        return;
    }

    let network_id = announce.computed_identity_hash();
    // On a private discovery network, decrypt encrypted announces with the
    // configured network identity before validation (Codeberg #32, sub-task d);
    // without one, only plaintext announces decode.
    //
    // The gate is `MIN_REQUIRED_STAMP_VALUE` (14), not the value we mint at
    // (16): 1.3.5 peers on the air still mint at 14, and requiring what we mint
    // would drop every one of them (Codeberg #328).
    let parsed = match network_identity {
        Some(identity) => leviculum_core::discovery::parse_announce_app_data_decrypt(
            announce.app_data(),
            &network_id,
            MIN_REQUIRED_STAMP_VALUE,
            identity,
        ),
        None => leviculum_core::discovery::parse_announce_app_data(
            announce.app_data(),
            &network_id,
            MIN_REQUIRED_STAMP_VALUE,
        ),
    };
    let Some(di) = parsed else {
        tracing::debug!(
            "discovery: announce on discovery destination failed validation \
             dest={} app_data_len={} iface={}",
            announce.destination_hash(),
            announce.app_data().len(),
            interface_index,
        );
        return;
    };

    // #151: remember the hearing interface's IFAC so an auto-connect to this
    // endpoint can inherit it (AutoInterface.py:559-561 parent-child rule).
    // Insert-only: once an endpoint was found through a protected interface,
    // a later sighting on an open interface must not downgrade it to an open
    // auto-connect (fail closed on ambiguity).
    if let Some(cfg) = ifac_configs.get(&interface_index) {
        heard_ifac.insert(di.discovery_hash, cfg.clone());
    }

    let hops = inner
        .lock_recover()
        .hops_to(announce.destination_hash())
        .map(|h| h as u32)
        .unwrap_or(1);
    let now = crate::discovery::now_unix_secs();

    if let Err(e) = crate::discovery::persist_discovered(storage_root, &di, hops, now) {
        tracing::warn!("discovery: failed to persist discovered interface: {e}");
    } else {
        tracing::debug!(
            "discovery: stored {} \"{}\" ({} hop(s), stamp value {})",
            di.interface_type,
            di.name,
            hops,
            di.value
        );
    }
}

/// Forget every per-interface retry-queue bookkeeping entry for a
/// departing interface, returning the frames that were still queued so
/// the caller can report the loss.
///
/// Interface ids are monotonic and every accepted client gets a fresh
/// one, so a map keyed by id that is only ever inserted into is a map
/// that only grows. `retry_queues` and `retry_queue_warned` were
/// already being cleared; the max-depth watermark was not, and it is
/// the one entry that survives the queue going empty (which is the
/// normal state and how the other two get pruned), so it had no
/// removal path at all.
///
/// Dropping the watermark is also the right statement, not just the
/// cheap one: it is a per-interface high-water mark, and the next
/// interface to be handed this id is a different interface whose depth
/// starts at zero — the same reasoning the driver already applies to
/// its peer-count mirror on the way down.
fn forget_interface_retry_state(
    iface_idx: usize,
    retry_queues: &mut BTreeMap<usize, RetryQueue>,
    retry_queue_warned: &mut std::collections::BTreeSet<usize>,
    retry_queue_max_depth: &mut BTreeMap<usize, usize>,
) -> Option<RetryQueue> {
    retry_queue_warned.remove(&iface_idx);
    retry_queue_max_depth.remove(&iface_idx);
    retry_queues.remove(&iface_idx)
}

/// Queue the SendPacket retries a dispatch handed back, each on its
/// interface's retry queue with the tag its refused attempt carried, and
/// enforce [`RETRY_QUEUE_CAP`] by dropping the oldest.
pub(crate) fn queue_send_retries(
    retries: Vec<leviculum_core::transport::SendRetry>,
    retry_queues: &mut BTreeMap<usize, RetryQueue>,
    retry_queue_warned: &mut std::collections::BTreeSet<usize>,
    retry_queue_max_depth: &mut BTreeMap<usize, usize>,
    plane_counters: &PlaneCounters,
    registry: &InterfaceRegistry,
) {
    for retry in retries {
        let iface_idx = retry.iface_idx;
        let queue = retry_queues.entry(iface_idx).or_default();
        if queue.len() >= RETRY_QUEUE_CAP {
            queue.pop_front();
            plane_counters
                .retry_dropped
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            tracing::warn!(
                iface = iface_idx,
                peer = registry.name_of(InterfaceId(iface_idx)),
                cap = RETRY_QUEUE_CAP,
                "retry queue full — dropping the oldest queued packet for this \
                 peer. The queue reached its cap, so any max-depth line below \
                 the cap understates the peak"
            );
        }
        push_retry_with_warn(
            queue,
            iface_idx,
            registry.name_of(InterfaceId(iface_idx)),
            RetryFrame {
                data: retry.data,
                ph: retry.ph,
                peer: retry.peer,
            },
            retry_queue_warned,
            retry_queue_max_depth,
        );
    }
}

/// Append `frame` to the per-interface retry queue, warning once when the
/// depth first crosses `RETRY_QUEUE_DEPTH_WARN` and tracking the monotonic
/// high-watermark.
///
/// `peer` names the interface the way the accept line did (leviculum#63):
/// every later line used to reference an interface by index alone, so
/// diagnosing a drop meant finding the `Accepted connection` line that
/// mapped index → peer — and in the field a downstream log-dedup layer had
/// suppressed exactly those lines. Carrying the name here means the warning
/// identifies its own peer and no mapping is needed.
fn push_retry_with_warn(
    queue: &mut RetryQueue,
    iface_idx: usize,
    peer: &str,
    frame: RetryFrame,
    warned: &mut std::collections::BTreeSet<usize>,
    max_depth: &mut BTreeMap<usize, usize>,
) {
    let len_before = queue.len();
    queue.push_back(frame);
    if len_before < RETRY_QUEUE_DEPTH_WARN
        && queue.len() == RETRY_QUEUE_DEPTH_WARN
        && !warned.contains(&iface_idx)
    {
        tracing::warn!(
            iface = iface_idx,
            peer,
            depth = queue.len(),
            cap = RETRY_QUEUE_CAP,
            "retry queue depth high: this interface cannot drain as fast as it \
             is being handed packets; drops begin at the cap"
        );
        warned.insert(iface_idx);
    }
    // Monotonic max-depth watermark. Logged on a DOUBLING LADDER rather than
    // on every increment (leviculum#63): the old form emitted one line per
    // unit of growth — depth 1, 2, 3 … 1024 — which is hundreds of lines per
    // interface per episode for what is a curve, not an event, and it was a
    // large share of the volume a dedup layer then hid. The ladder keeps the
    // shape of the growth visible while a single episode costs ~10 lines.
    let prev = max_depth.get(&iface_idx).copied().unwrap_or(0);
    let depth = queue.len();
    if depth > prev {
        max_depth.insert(iface_idx, depth);
        // Report at 1 and then each power of two, plus the cap itself, so the
        // last line before drops begin is always emitted.
        if depth.is_power_of_two() || depth == RETRY_QUEUE_CAP {
            tracing::info!(
                iface = iface_idx,
                peer,
                max_depth = depth,
                cap = RETRY_QUEUE_CAP,
                "retry_queue max depth increased"
            );
        }
    }
}

/// Compute the next wall-clock deadline at which any packet in the
/// retry queues becomes eligible to drain. Returns the MINIMUM over
/// all non-empty queues of `handle.next_slot_ms(front.len(), now)`.
/// `None` iff every retry queue is empty.
///
/// Used by run_event_loop to schedule a sleep_until arm so idle nodes
/// with retry-queued packets still drain at the right moment, no
/// polling, no fixed 500 ms fallback.
fn compute_retry_wake_deadline_ms(
    retry_queues: &BTreeMap<usize, RetryQueue>,
    registry: &InterfaceRegistry,
    now_ms: u64,
) -> Option<u64> {
    use leviculum_core::traits::Interface;
    let mut min_slot: Option<u64> = None;
    for (&iface_idx, queue) in retry_queues.iter() {
        let Some(front) = queue.front() else { continue };
        if let Some(handle) = registry.handles().iter().find(|h| h.id().0 == iface_idx) {
            let slot = handle.next_slot_ms(front.data.len(), now_ms);
            // Only count slots strictly in the future; ready slots don't
            // need waking, they'd drain at the next normal dispatch tick.
            if slot > now_ms {
                match min_slot {
                    Some(current) if slot < current => min_slot = Some(slot),
                    None => min_slot = Some(slot),
                    _ => {}
                }
            } else {
                // A ready queue head means we can drain NOW, return
                // None so the caller doesn't sleep at all.
                return None;
            }
        }
    }
    min_slot
}

/// Drain per-interface retry queues in-place, honouring per-packet
/// airtime gating. Before calling try_send, ask the handle's
/// `next_slot_ms` for the actual packet size. Transport's MTU-sized
/// backchannel cache is conservative for smaller packets, and the
/// drain's finer granularity recovers that headroom. Extracted so it
/// is unit-testable without spinning up the full driver.
pub(crate) fn drain_retry_queues(
    retry_queues: &mut BTreeMap<usize, RetryQueue>,
    registry: &mut InterfaceRegistry,
    now_ms: u64,
) {
    use leviculum_core::traits::Interface;
    for (iface_idx, queue) in retry_queues.iter_mut() {
        let iface_id = InterfaceId(*iface_idx);
        while let Some(frame) = queue.front() {
            if let Some(handle) = registry
                .handles_mut_slice()
                .iter_mut()
                .find(|h| h.id() == iface_id)
            {
                if handle.next_slot_ms(frame.data.len(), now_ms) > now_ms {
                    // Interface not yet ready for THIS packet size, leave
                    // it at the front, try next dispatch tick (driver-local
                    // wake in E3 will fire at the computed slot).
                    break;
                }
                // Retry queue only holds SendPacket data (directed traffic),
                // which is always high priority. Tagged again as the first
                // attempt was, so the retried frame is named by its `ph`.
                handle.tag_next_frame(frame.ph);
                match handle.try_send_to_peer(&frame.data, frame.peer.as_ref(), true) {
                    Ok(()) => {
                        queue.pop_front();
                    }
                    Err(InterfaceError::BufferFull) => break,
                    Err(InterfaceError::Disconnected) => {
                        queue.clear();
                        break;
                    }
                }
            } else {
                // Interface removed, clear queue
                queue.clear();
                break;
            }
        }
    }
}

/// Mirror each interface's per-tick state into Transport's
/// backchannels. Pushes `next_slot_ms(MTU, now_ms)` for the
/// readiness cache and, for LoRa-Serial interfaces with an airtime
/// credit bucket, the worst-case airtime that drives the jitter
/// window for announce retries. Non-LoRa interfaces have
/// `credit == None` and are simply skipped for the airtime push;
/// Transport's getter falls back to the legacy floor when no
/// interface contributes.
///
/// Extracted so it is unit-testable without spinning up the full
/// driver; called from `dispatch_output`.
fn push_interface_state(registry: &mut InterfaceRegistry, inner: &Arc<Mutex<StdNodeCore>>) {
    use leviculum_core::traits::Interface;
    let now_ms = inner.lock_recover().now_ms();
    let mut core = inner.lock_recover();
    for handle in registry.handles_mut_slice().iter_mut() {
        let mtu = handle.mtu();
        let iface_idx = handle.id().0;
        let slot = handle.next_slot_ms(mtu, now_ms);
        core.set_interface_next_slot_ms(iface_idx, slot);
        // The other carrier fact core cannot compute for itself: what one
        // frame costs the frame behind it. Pushed beside the slot because it
        // is the same kind of answer from the same handle, and because an
        // interface that reprograms its PHY changes it (Codeberg #36/#374).
        core.set_interface_frame_turnaround_ms(iface_idx, handle.frame_turnaround_ms());
        // And what the first frame of a burst pays to take the carrier at
        // all, which is paid once per burst where the turnaround above is
        // paid per frame.
        core.set_interface_acquisition_ms(iface_idx, handle.acquisition_max_ms());
        if let Some(credit) = handle.credit.as_ref() {
            let max_airtime = credit.lock_recover().max_airtime_ms();
            core.set_interface_max_airtime_ms(iface_idx, max_airtime);
        }
        // The duty-hold flag the RNode TX task flips at its gate's edges
        // (leviculum#493). Mirrored like the slot above — the interface
        // decides, the driver carries — so the transport stops relaying
        // announces on a held interface and resumes when the hold lifts.
        core.set_interface_duty_hold(iface_idx, handle.counters.duty_hold());
        core.set_interface_connected(iface_idx, handle.counters.is_online());
    }
}

/// How long the flush's collector stays off the core lock between two
/// identity slices (leviculum#563).
///
/// `std::sync::Mutex` does not hand the lock to a waiter on unlock: a thread
/// that re-locks at once wins it again before the woken waiter runs, so
/// slices taken back to back would starve the event loop for the whole
/// collection, the very hold the slicing exists to break. The pause lets
/// every waiter in. 50 000 identities are 49 slices, so it adds about 50 ms
/// of wall time to a flush that runs once an hour, all of it off the lock.
const FLUSH_SLICE_PAUSE: Duration = Duration::from_millis(1);

/// Phases 1+2 of the periodic storage flush (leviculum#44, #563): a brief
/// node-lock hold to open the snapshot, then a task on the blocking pool
/// that reads the runtime identities a slice per short hold and does the
/// fold and the file IO with no lock. `None` when nothing is dirty. The
/// returned handle is the overlap guard; the caller must settle it —
/// including on the shutdown path — before the shutdown flush
/// ([`shutdown_flush`]) may begin.
///
/// This is the core lock budget's three-phase shape
/// (`docs/src/concepts/core-lock-budget.md`, the `send_resource` split),
/// with the capture itself sliced: on the soak node the capture alone, one
/// announce parse per identity and a deep copy of the known-destinations
/// table, held the lock 1.9 to 2.6 s.
fn begin_flush(
    inner: &Arc<Mutex<StdNodeCore>>,
) -> Option<tokio::task::JoinHandle<(crate::storage::FlushOutcome, FlushHolds)>> {
    let mut holds = FlushHolds::default();
    let mut snapshot = {
        let mut core = inner.lock_recover();
        let start = thread_cpu_time();
        let snapshot = core.storage_mut().take_flush_snapshot();
        holds.record(start);
        snapshot?
    };
    // Weak, like the stall watchdog: a flush must not keep a dropped node
    // alive. A node gone mid-collection has nobody left to write for.
    let core = Arc::downgrade(inner);
    Some(tokio::task::spawn_blocking(move || {
        loop {
            let Some(core) = core.upgrade() else {
                return (crate::storage::FlushOutcome::abandoned(), holds);
            };
            let collected = {
                let guard = core.lock_recover();
                let start = thread_cpu_time();
                let collected = guard.storage().collect_flush_slice(&mut snapshot);
                holds.record(start);
                collected
            };
            drop(core);
            if collected {
                break;
            }
            std::thread::sleep(FLUSH_SLICE_PAUSE);
        }
        let outcome = snapshot.write();
        // The snapshot and the write's encode buffers are freed by now, the
        // size of the whole store; mimalloc would keep them 10 to 20 s.
        // Back at once instead (1805, docs/src/architecture.md "Memory
        // allocator"; tests/flush_release_memory.rs).
        leviculum_alloc::release();
        (outcome, holds)
    }))
}

/// Phase 3: brief re-lock to clear the dirty flags the write covered and
/// install the folded table. A JoinError leaves the flags set, so the next
/// interval retries. The table the fold replaced is freed on the blocking
/// pool, since freeing it is as much work as the copy that was moved there.
fn settle_flush(
    inner: &Arc<Mutex<StdNodeCore>>,
    joined: std::result::Result<(crate::storage::FlushOutcome, FlushHolds), tokio::task::JoinError>,
) {
    match joined {
        Ok((outcome, mut holds)) => {
            let replaced = {
                let mut core = inner.lock_recover();
                let start = thread_cpu_time();
                let replaced = core.storage_mut().finish_flush(outcome);
                holds.record(start);
                replaced
            };
            if let Some(replaced) = replaced {
                tokio::task::spawn_blocking(move || {
                    drop(replaced);
                    // The old table, as large as the store: back at once on
                    // the thread that freed it (1805).
                    leviculum_alloc::release();
                });
            }
            tracing::debug!(
                event = "FLUSH_LOCK_HOLD",
                holds = holds.count,
                longest_cpu_us = holds.longest.as_micros() as u64,
                total_cpu_us = holds.total.as_micros() as u64
            );
        }
        Err(e) => tracing::error!("Storage flush write task failed: {e}"),
    }
}

/// The last storage flush, run by `stop()` once the event loop has joined:
/// the same three phases as the hourly flush, awaited rather than
/// interleaved with the loop (698). It used to be `Storage::flush` under
/// one lock hold, which on 87 000 known destinations under a quarter of a
/// CPU held the lock 2.1 s (`CORE_STALL ms=2065`): the disk merge 1.1 s,
/// the encode 0.5 s and the fold 0.3 s, with the file write itself 7 ms.
/// Nothing that runs on after the loop, the RPC listener for one, then
/// waits on that.
async fn shutdown_flush(inner: &Arc<Mutex<StdNodeCore>>) {
    if let Some(handle) = begin_flush(inner) {
        let joined = handle.await;
        settle_flush(inner, joined);
    }
}

/// The core-lock holds of one storage flush, in CPU time of the holding
/// thread (leviculum#607).
///
/// CPU time rather than wall time because a wall-clock hold on a busy host
/// includes every slice the scheduler gave to someone else while the lock
/// was held, so it reads the host's load as much as the flush's cost. The
/// CPU time of the holder is the work the flush did under the lock, and that
/// is the part that grows with the tables. A hold that sleeps or blocks on
/// IO under the lock does not show here; the stall watchdog
/// (`CORE_STALL`) sees that one as a wait.
#[derive(Debug, Default, Clone, Copy)]
struct FlushHolds {
    count: u32,
    longest: Duration,
    total: Duration,
}

impl FlushHolds {
    /// Count the hold that began at `start`, a [`thread_cpu_time`] reading
    /// taken on this thread after the lock was acquired.
    fn record(&mut self, start: Duration) {
        let held = thread_cpu_time().saturating_sub(start);
        self.count += 1;
        self.longest = self.longest.max(held);
        self.total += held;
    }
}

/// The CPU time the calling thread has run. Zero if the clock cannot be
/// read, which makes every hold read as zero rather than fail a flush, and
/// on Windows, which has no `clock_gettime` (the measure is diagnostic).
#[cfg(unix)]
fn thread_cpu_time() -> Duration {
    let mut ts = libc::timespec {
        tv_sec: 0,
        tv_nsec: 0,
    };
    // SAFETY: `ts` is a valid, writable timespec for the call's duration.
    let rc = unsafe { libc::clock_gettime(libc::CLOCK_THREAD_CPUTIME_ID, &mut ts) };
    if rc != 0 {
        return Duration::ZERO;
    }
    Duration::new(ts.tv_sec as u64, ts.tv_nsec as u32)
}
#[cfg(not(unix))]
fn thread_cpu_time() -> Duration {
    Duration::ZERO
}

/// Map a configured interface type (Python-style class name) to its transport
/// medium, for status reporting.
fn kind_from_interface_type(interface_type: &str) -> leviculum_core::traits::InterfaceKind {
    use leviculum_core::traits::InterfaceKind;
    match interface_type {
        "TCPClientInterface" | "TCPServerInterface" => InterfaceKind::Tcp,
        "UDPInterface" => InterfaceKind::Udp,
        "I2PInterface" => InterfaceKind::I2p,
        "SerialInterface" => InterfaceKind::Serial,
        "RNodeInterface" | "RNodeMultiInterface" => InterfaceKind::Rnode,
        "KISSInterface" | "AX25KISSInterface" => InterfaceKind::Kiss,
        "PipeInterface" => InterfaceKind::Pipe,
        "AutoInterface" => InterfaceKind::Auto,
        "BLEInterface" => InterfaceKind::Ble,
        "LocalInterface" | "LocalServerInterface" | "LocalClientInterface" => InterfaceKind::Local,
        "WebSocketClientInterface" | "WebSocketServerInterface" => InterfaceKind::WebSocket,
        _ => InterfaceKind::Unknown,
    }
}

/// Commit a core change and hand its [`TickOutput`] to the event loop as one
/// step a cancelled caller cannot split (L-0059).
///
/// Every public async entry that mutates the core goes through here. The
/// order is reserve, commit, enqueue: `reserve().await` is the only
/// cancellation point and it comes before `commit` runs, and
/// [`mpsc::Permit::send`] is synchronous and infallible. A caller aborted or
/// timed out while it waits for room therefore leaves the core untouched,
/// and one that got past the reservation has its output in the channel.
/// Committing first and then awaiting `send(output)` lost the output on such
/// a cancel while the core kept the change: a receipt armed for a packet
/// that never left, a link removed whose LINKCLOSE was never sent.
///
/// `commit` takes the core lock itself and releases it before returning, so
/// the lock is never held across an await and each entry's own acquisition
/// stays visible to the core-lock census. Work that must follow the commit
/// but precede the dispatch (registering a completion waiter) goes inside
/// `commit`, after the lock is dropped.
///
/// A refused commit (`Err`) may still have changed the core before its
/// error (a channel that queued an envelope and then failed to build the
/// packet leaves a retransmit deadline). Nothing else reads the core
/// between the loop's timer ticks (LV-1480), so the reservation carries an
/// output with only the core's deadline, read from `core` under the gate,
/// and the loop folds it like any other (LV-1440). Without it such a
/// deadline waited for the next tick, up to a second late.
///
/// Fails with [`Error::NotRunning`] before `commit` runs when the event loop
/// is gone or has closed the channel for shutdown.
///
/// The commit and the enqueue happen under [`ActionTx`]'s gate, so the event
/// loop's interface registration sees every commit either with its output
/// already queued or not at all (order 1656).
pub(crate) async fn dispatch_committed<T>(
    action_dispatch_tx: &ActionTx,
    core: &Mutex<StdNodeCore>,
    commit: impl FnOnce() -> Result<(T, TickOutput), Error>,
) -> Result<T, Error> {
    let permit = action_dispatch_tx
        .tx
        .reserve()
        .await
        .map_err(|_| Error::NotRunning)?;
    let _gate = action_dispatch_tx.gate.lock_recover();
    match commit() {
        Ok((value, output)) => {
            permit.send(output);
            Ok(value)
        }
        Err(error) => {
            let mut output = TickOutput::empty();
            output.next_deadline_ms = core.lock_recover().next_deadline();
            permit.send(output);
            Err(error)
        }
    }
}

/// The sending half of the event loop's action channel, with the gate that
/// makes a commit and its enqueue one step for the loop's Branch 5 (order
/// 1656, Refs #232).
///
/// Branch 5 registers a new interface and calls `handle_interface_up`, which
/// re-announces every destination with a cached announce on it. Before it
/// does, it drains the action channel (order 1320) so a broadcast committed
/// earlier goes out to the interfaces that existed then. Without the gate an
/// announce could commit after that drain and before the registration: its
/// cache entry made the interface-up re-announce it, and its queued
/// broadcast, dispatched after the registration, reached the new interface
/// too. Two announces of one destination inside a millisecond, and with the
/// next destination's the three a Python peer holds the third of: the phone
/// mailbox's delivery destination went unheard for the six minutes to its
/// next announce (`leviculum-std/tests/mvr/a_new_interface_hears_an_announce_made_before_it.rs`).
///
/// The gate is a std mutex held only across synchronous code, never across
/// an await. Lock order: the gate first, then the core lock, in
/// [`dispatch_committed`] and in Branch 5 alike.
#[derive(Clone)]
pub(crate) struct ActionTx {
    tx: mpsc::Sender<TickOutput>,
    gate: Arc<Mutex<()>>,
    held: Arc<HeldWake>,
}

/// The store of a wake made outside a runtime while the action channel was
/// full (LV-1440): one slot and at most one carrier thread, shared by every
/// clone of an [`ActionTx`].
///
/// Bound: `earliest` holds one deadline, the earliest any such wake
/// brought; a later wake can only move it earlier. `carrying` lets at most
/// one thread wait for room in the channel; once it has room, it takes the
/// slot and sends one output with that deadline. Wakes that arrive while it waits add nothing
/// but, at most, an earlier deadline in the slot.
#[derive(Default)]
struct HeldWake {
    earliest: Mutex<Option<u64>>,
    carrying: AtomicBool,
}

impl ActionTx {
    /// The sender the event loop drains, sharing `gate` with it.
    pub(crate) fn new(tx: mpsc::Sender<TickOutput>, gate: Arc<Mutex<()>>) -> Self {
        Self {
            tx,
            gate,
            held: Arc::new(HeldWake::default()),
        }
    }

    /// Hold the gate for a commit and its enqueue, as
    /// [`dispatch_committed`] does, for a caller that reserved a slot itself
    /// (`LinkHandle::try_send_unordered`, which must not wait).
    pub(crate) fn lock_gate(&self) -> crate::sync_ext::TrackedGuard<'_, ()> {
        self.gate.lock_recover()
    }

    /// A sender with a gate of its own: the placeholder before `start()`,
    /// and tests that drive the channel without an event loop.
    pub(crate) fn detached(tx: mpsc::Sender<TickOutput>) -> Self {
        Self::new(tx, Arc::new(Mutex::new(())))
    }

    /// Hand the event loop the core's next deadline, `next_deadline_ms`
    /// as `NodeCore::next_deadline` read it, after a change to the core
    /// made outside the loop and without an output of its own (LV-1482).
    /// Read the deadline under the lock the change was made in and call
    /// this after releasing it.
    ///
    /// The wake is an output on the action channel that carries only that
    /// deadline; the loop's dispatch folds it like any other (LV-1480). It
    /// never waits. On a full channel (the outputs in it carry deadlines
    /// read before this change, so the change is not in them) it is sent
    /// from a task of the calling runtime once there is room; called
    /// outside a runtime with the channel full, the deadline is held in one
    /// slot and a single carrier thread sends it once there is room
    /// ([`HeldWake`], LV-1440), so the loop still serves it at the deadline.
    /// It carries no action, so its place behind outputs committed later
    /// does not matter. A closed channel means there is no loop to wake
    /// (before `start()`, or after shutdown).
    pub(crate) fn wake(&self, next_deadline_ms: Option<u64>) {
        let mut output = TickOutput::empty();
        output.next_deadline_ms = next_deadline_ms;
        if let Err(mpsc::error::TrySendError::Full(output)) = self.tx.try_send(output) {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let tx = self.tx.clone();
                runtime.spawn(async move {
                    let _ = tx.send(output).await;
                });
            } else if let Some(deadline_ms) = next_deadline_ms {
                self.hold(deadline_ms);
            }
        }
    }

    /// Keep `deadline_ms` for the loop after a wake outside a runtime found
    /// the channel full: into the one slot, earliest wins, and a carrier
    /// thread started unless one is already waiting (see [`HeldWake`]).
    fn hold(&self, deadline_ms: u64) {
        {
            let mut earliest = self.held.earliest.lock_recover();
            *earliest = merged_next_deadline(*earliest, Some(deadline_ms));
        }
        if self.held.carrying.swap(true, Ordering::AcqRel) {
            // The waiting carrier reads the slot after it got room.
            return;
        }
        let tx = self.tx.clone();
        let held = Arc::clone(&self.held);
        let spawned = std::thread::Builder::new()
            .name("lev-held-wake".into())
            .spawn(move || carry_held_wake(&tx, &held));
        if let Err(error) = spawned {
            self.held.carrying.store(false, Ordering::Release);
            tracing::warn!(
                "wake: no carrier thread for a held deadline ({error}); \
                 the loop serves it at its next timer tick"
            );
        }
    }
}

/// The carrier of [`HeldWake`]: wait for room in the channel, then take the
/// slot and send its deadline as an output of its own, and end once the
/// slot stays empty. The slot is taken only once there is room, so every
/// wake made while the channel stayed full lands in that one output. It
/// runs on a thread with no runtime; tokio's channel needs none to reserve.
/// A closed channel (shutdown) ends it at once.
fn carry_held_wake(tx: &mpsc::Sender<TickOutput>, held: &HeldWake) {
    loop {
        let Ok(permit) = futures::executor::block_on(tx.reserve()) else {
            held.carrying.store(false, Ordering::Release);
            return;
        };
        let taken = held.earliest.lock_recover().take();
        if let Some(deadline_ms) = taken {
            let mut output = TickOutput::empty();
            output.next_deadline_ms = Some(deadline_ms);
            permit.send(output);
        }
        held.carrying.store(false, Ordering::Release);
        // A wake that filled the slot after the take above but saw this
        // carrier still running left it to us: carry it, unless a new
        // carrier has started meanwhile.
        if held.earliest.lock_recover().is_none() || held.carrying.swap(true, Ordering::AcqRel) {
            return;
        }
    }
}

/// The first hop's timeout toward `dest_hash` as the shared instance
/// `instance` prices it, in milliseconds, or `None` when there is no
/// instance (not a client) or the daemon did not answer.
///
/// A client cannot see the daemon's interfaces, so it asks, exactly as a
/// Python client does before every link (Link.py:283-284) and for every
/// packet receipt (Packet.py:433-434), both through `get_first_hop_timeout`
/// (Reticulum.py:1607-1625). Without the answer the core prices a relayed
/// path at its conservative bitrate guess (`UNKNOWN_BITRATE_ASSUMPTION_BPS`),
/// which on run 475/1 made our client retry 1.7 times later than a Python
/// client beside it (leviculum#480, receipts leviculum#485).
pub(crate) async fn shared_instance_first_hop_timeout_ms(
    client: Option<&crate::rpc::SharedInstanceClient>,
    inner: &Mutex<StdNodeCore>,
    dest_hash: &DestinationHash,
) -> Option<u64> {
    let client = client?;
    let instance = client.instance_name.as_str();
    let authkey = {
        let core = inner.lock_recover();
        crate::rpc::resolve_rpc_authkey(client.rpc_key.as_deref(), core.identity())
    };
    let answer = match authkey {
        Ok(authkey) => crate::rpc::rpc_query_hash_param_at(
            &client.transport,
            instance,
            &authkey,
            "first_hop_timeout",
            "destination_hash",
            dest_hash.as_bytes(),
        )
        .await
        .map_err(|e| e.to_string()),
        Err(e) => Err(format!("no RPC authkey: {e}")),
    };
    let ms = answer.and_then(|answer| {
        crate::rpc::first_hop_timeout_ms_from_answer(&answer)
            .ok_or_else(|| format!("answer {answer} is not a duration"))
    });
    match ms {
        Ok(ms) => {
            tracing::debug!(
                "FIRST_HOP_TIMEOUT dest={} source=shared_instance first_hop_ms={}",
                dest_hash,
                ms
            );
            Some(ms)
        }
        Err(e) => {
            tracing::warn!(
                "FIRST_HOP_TIMEOUT dest={} source=fallback reason=\"first_hop_timeout RPC to \
                 shared instance '{}' failed: {}\" (the first hop is priced locally, \
                 a relayed path at {} bit/s)",
                dest_hash,
                instance,
                e,
                leviculum_core::constants::UNKNOWN_BITRATE_ASSUMPTION_BPS
            );
            None
        }
    }
}

/// The owner's path self-repair beat (reviewer decision 2026-11-16, the
/// client half of ending the transport exemptions of orders 1881 to 1931).
///
/// Every `beat_ms` a shared-instance client asks its daemon — ours or a
/// Python `rnsd`, over the two RPC calls `rnpath` uses — where the path to
/// each destination it has announced points
/// (`crate::path_self_repair::sight_from_answers`). A path that is not the
/// client's own local attachment is repaired by announcing afresh with the
/// app data of the last announce: a newer emission wins by the ordinary
/// rule on every stack, and only the holder of the destination's key can
/// make one. At most one repair announce per destination per rate window,
/// backing off while the path keeps flipping
/// (`crate::path_self_repair::SelfRepair`); each repair logs
/// `PATH_SELF_REPAIR dest=… was=…`.
///
/// A beat whose RPC fails (the daemon restarting, a wrong key) repairs
/// nothing: announcing blind on every RPC hiccup would turn a daemon
/// restart into an announce burst. It is visible at the default log level
/// all the same, per destination: `PATH_SELF_REPAIR_SKIP` at warn on a
/// destination's first failure and again when its cause changes,
/// `PATH_SELF_REPAIR_RESUMED` at info once when the daemon answers about
/// it again (`crate::path_self_repair::BeatHealth`). Both carry a fixed
/// cause code (`crate::path_self_repair::SkipCause`); the error's text
/// follows on a plain warn line of its own.
///
/// The repair announce re-checks, under the core lock, that the
/// destination is still one the node would announce on its own: a policy
/// installed between the beat's snapshot and the announce wins.
pub(crate) async fn run_path_self_repair(
    client: crate::rpc::SharedInstanceClient,
    inner: Arc<Mutex<StdNodeCore>>,
    action_tx: ActionTx,
    beat_ms: u64,
    mut shutdown_rx: watch::Receiver<lifecycle::StopSignal>, // +ciris
) {
    use crate::path_self_repair::{sight_from_answers, BeatHealth, SelfRepair, SkipCause, Verdict};
    let started = std::time::Instant::now();
    let mut health = BeatHealth::default();
    let mut states: std::collections::HashMap<leviculum_core::DestinationHash, SelfRepair> =
        std::collections::HashMap::new();
    loop {
        tokio::select! {
            changed = shutdown_rx.changed() => {
                if changed.is_err() || *shutdown_rx.borrow() != lifecycle::StopSignal::Run {
                    return;
                }
                continue;
            }
            _ = tokio::time::sleep(std::time::Duration::from_millis(beat_ms)) => {}
        }
        let dests = { inner.lock_recover().announced_destination_hashes() };
        states.retain(|h, _| dests.contains(h));
        health.retain(&dests);
        for dest in dests {
            let authkey = {
                let core = inner.lock_recover();
                crate::rpc::resolve_rpc_authkey(client.rpc_key.as_deref(), core.identity())
            };
            let authkey = match authkey {
                Ok(k) => k,
                Err(e) => {
                    let notice = health.failed(dest, SkipCause::NoAuthkey);
                    report_beat_health(&dest, notice, &e.to_string());
                    continue;
                }
            };
            let ask = |get: &'static str| {
                crate::rpc::rpc_query_hash_param_typed(
                    &client.transport,
                    &client.instance_name,
                    &authkey,
                    get,
                    "destination_hash",
                    dest.as_bytes(),
                )
            };
            let (next_hop, if_name) = match (ask("next_hop").await, ask("next_hop_if_name").await) {
                (Ok(nh), Ok(ifn)) => (nh, ifn),
                (Err(e), _) | (_, Err(e)) => {
                    let notice = health.failed(dest, SkipCause::of_rpc(&e));
                    report_beat_health(&dest, notice, &e.to_string());
                    continue;
                }
            };
            report_beat_health(&dest, health.answered(&dest), "");
            let dest_hex = crate::storage::hex_encode(dest.as_bytes());
            let sight = sight_from_answers(&dest_hex, &next_hop, &if_name);
            let now_ms = started.elapsed().as_millis() as u64;
            let verdict = states
                .entry(dest)
                .or_insert_with(SelfRepair::new)
                .assess(now_ms, &sight);
            if let Verdict::Repair { was } = verdict {
                let app_data = { inner.lock_recover().recall_app_data(&dest) };
                let announced = dispatch_committed(&action_tx, &inner, || {
                    let mut core = inner.lock_recover();
                    // The snapshot above is a beat old: a policy installed
                    // since, or a destination deregistered since, wins.
                    if !core.announced_destination_hashes().contains(&dest) {
                        return Ok((false, TickOutput::default()));
                    }
                    let out = core.announce_destination(&dest, app_data.as_deref())?;
                    Ok((true, out))
                })
                .await;
                match announced {
                    Ok(true) => tracing::info!(
                        event = "PATH_SELF_REPAIR",
                        dest = %dest,
                        was = %crate::event_log::Scalar(&was),
                    ),
                    Ok(false) => {}
                    Err(e) => {
                        tracing::warn!("PATH_SELF_REPAIR dest={} announce failed: {e}", dest);
                    }
                }
            }
        }
    }
}

/// Log what [`crate::path_self_repair::BeatHealth`] decided for one query of
/// the self-repair beat: a warning for a new failure cause with the error's
/// text on a plain line beside it, an info line when answers resume,
/// nothing otherwise.
fn report_beat_health(
    dest: &leviculum_core::DestinationHash,
    notice: Option<crate::path_self_repair::HealthNotice>,
    detail: &str,
) {
    use crate::path_self_repair::HealthNotice;
    match notice {
        Some(HealthNotice::Failing { cause }) => {
            tracing::warn!(
                event = "PATH_SELF_REPAIR_SKIP",
                dest = %dest,
                reason = cause.code(),
            );
            tracing::warn!(
                "path self-repair for {} skipped ({}): {}",
                dest,
                cause.code(),
                detail
            );
        }
        Some(HealthNotice::Resumed { after }) => tracing::info!(
            event = "PATH_SELF_REPAIR_RESUMED",
            dest = %dest,
            after = after.code(),
        ),
        None => {}
    }
}

/// A pending link's figures for a caller beside the node (order 1669), kept
/// apart from the main block so the lines the docs cite there stay where
/// they are.
impl ReticulumNode {
    /// The establishment timeout of a pending link, in milliseconds, as the
    /// core times its request out and retries it with fresh keys: the hop
    /// term, the first hop's term and the link's jitter included.
    ///
    /// A caller waiting for the link sizes its patience by it (lnomad's
    /// fetch, order 1669): a wait shorter than this gives up before the
    /// core's own retry is due. `None` once the link is gone. Takes the
    /// core lock: never from a `CoreProcessor` hook.
    pub fn link_establishment_timeout_ms(&self, link_id: &LinkId) -> Option<u64> {
        self.inner
            .lock_recover()
            .link(link_id)
            .map(|l| l.establishment_timeout_ms())
    }
}

mod bulk; // +ciris
mod connect_toward; // +ciris leviculum#72, own file so no cited line moves
mod egress; // +ciris egress scheduler API, own file so no cited line moves
mod host_rule; // +ciris leviculum#79 #93, own file so no cited line moves
mod lifecycle;
mod link_admission; // +ciris leviculum#79, own file so no cited line moves
mod relay_route; // +ciris leviculum#91, own file so no cited line moves
mod wire_totals; // +ciris leviculum#111, own file so no cited line moves
pub use wire_totals::WireTotal;
mod wire_id; // CIRISVerify#309, kept in its own file so no cited line moves // leviculum#90: what a run owns, restartable through &self
pub(crate) use lifecycle::TrafficCounter as TrafficCounterHandle;
/// How long `stop` waits for the node's runtime to drop its tasks, and with
/// them every socket and listener (leviculum#90).
const RUNTIME_SHUTDOWN_BOUND: Duration = Duration::from_secs(5);
#[cfg(test)]
mod tests {
    use super::*;

    /// The core-lock measurement of the loop head (LV-1454); compiled only
    /// with the `lock-probe` feature, so a normal `cargo test` never runs it.
    /// The gate is the file's own `#![cfg]`, which the source census of
    /// ignored tests reads (scripts/check-ignored-counts-source.py).
    mod lock_probe_bench;

    /// The descriptor of a connectable I2P section, at the lowest stamp cost
    /// so the test stamps in milliseconds.
    fn i2p_discovery_desc() -> leviculum_core::discovery::InterfaceDescriptor {
        leviculum_core::discovery::InterfaceDescriptor {
            interface_type: "I2PInterface".into(),
            name: Some("I2P".into()),
            stamp_value: Some(1),
            ..Default::default()
        }
    }

    /// Wait (bounded) for a job to hold a payload, and decode it.
    async fn i2p_job_reachable_on(job: &mut DiscoveryAnnounceJob) -> Option<String> {
        let start = tokio::time::Instant::now();
        while job.ready_app_data().is_none() && start.elapsed() < Duration::from_secs(10) {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let app_data = job.ready_app_data()?.to_vec();
        let di = leviculum_core::discovery::parse_announce_app_data(&app_data, &[7u8; 16], 1)
            .expect("the payload decodes");
        assert_eq!(di.interface_type, "I2PInterface");
        di.reachable_on
    }

    fn i2p_job(endpoint: &Arc<crate::interfaces::inventory::I2pEndpoint>) -> DiscoveryAnnounceJob {
        DiscoveryAnnounceJob {
            payload: JobPayload::Awaiting(spawn_i2p_discovery_stamp(
                Arc::clone(endpoint),
                i2p_discovery_desc(),
                [7u8; 16],
                true,
                false,
                None,
                "I2P".into(),
            )),
            interval: Duration::from_secs(3600),
            last_announce: None,
            label: "I2P".into(),
        }
    }

    /// Order one: the endpoint knows its b32 before the announcer looks (a
    /// stored key). The first payload carries it as `reachable_on`, bare, as
    /// the reference sends `interface.b32` (Discovery.py:143-144).
    #[tokio::test]
    async fn an_i2p_announce_carries_a_b32_known_at_start() {
        let endpoint = Arc::new(crate::interfaces::inventory::I2pEndpoint::new(true));
        endpoint.set_b32("p377jcvi6whf5keegjjbtv6mrpruhlyp56lebraya4hv7dvbbkqq");
        let mut job = i2p_job(&endpoint);
        assert_eq!(
            i2p_job_reachable_on(&mut job).await.as_deref(),
            Some("p377jcvi6whf5keegjjbtv6mrpruhlyp56lebraya4hv7dvbbkqq")
        );
    }

    /// Order two: the announcer looks before the endpoint knows its b32 (a
    /// fresh key, which comes with the first SESSION CREATE). The job has no
    /// payload and is not due, so no announce without the address goes out;
    /// once the b32 arrives the payload carries it.
    #[tokio::test]
    async fn an_i2p_announce_waits_for_a_b32_learned_later() {
        let endpoint = Arc::new(crate::interfaces::inventory::I2pEndpoint::new(true));
        let mut job = i2p_job(&endpoint);
        tokio::time::sleep(Duration::from_millis(300)).await;
        assert!(
            job.ready_app_data().is_none(),
            "no payload, so no announce, while the address is unknown"
        );
        endpoint.set_b32("iryr3x4k4sgz6tnhraseru5edf5a4byikgajg44sow4w5xlaj34q");
        assert_eq!(
            i2p_job_reachable_on(&mut job).await.as_deref(),
            Some("iryr3x4k4sgz6tnhraseru5edf5a4byikgajg44sow4w5xlaj34q")
        );
    }

    /// Only a connectable I2P section waits for a runtime address; one that
    /// is not connectable publishes none, as in the reference, and every
    /// other type is stamped at start.
    #[test]
    fn only_a_connectable_i2p_section_publishes_a_runtime_address() {
        let mut cfg = crate::config::InterfaceConfig {
            name: "I2P".into(),
            interface_type: "I2PInterface".into(),
            discoverable: true,
            connectable: Some(true),
            ..Default::default()
        };
        assert!(crate::discovery::publishes_runtime_address(&cfg));
        let desc = crate::discovery::descriptor_from_config(&cfg).expect("I2P is discoverable");
        assert_eq!(
            desc.reachable_on, None,
            "filled at runtime, not from config"
        );
        cfg.connectable = Some(false);
        assert!(!crate::discovery::publishes_runtime_address(&cfg));
        assert!(crate::discovery::descriptor_from_config(&cfg).is_some());
        cfg.interface_type = "TCPServerInterface".into();
        assert!(!crate::discovery::publishes_runtime_address(&cfg));
    }

    /// A configured TCP client now carries the reference display name, but
    /// its tunnel hash still derives from the internal `tcp_client_<idx>`:
    /// the values below are the hashes the driver registered before the
    /// display name changed, so a peer's tunnel table survives the upgrade.
    #[test]
    fn a_tcp_client_tunnel_hash_is_the_internal_names_hash() {
        assert_eq!(
            crate::storage::hex_encode(&tcp_client_tunnel_hash(0)),
            "b3d9a19eb933c76d24b1979795e67950386ad4c0a80c4247c6f2d0213b8bfbbd"
        );
        assert_eq!(
            crate::storage::hex_encode(&tcp_client_tunnel_hash(3)),
            "fe987f1066cdbb7b2f90c5845561ef9596e0c20e08d540763eabd722b078a6e1"
        );
    }

    /// 931 (Codeberg #468): every teardown cause maps to the class its
    /// documentation claims, and only the two causes whose interface cannot
    /// return under the same index close the node's own links.
    #[test]
    fn each_teardown_cause_has_the_class_it_claims() {
        let table = [
            (
                TeardownCause::ChannelClosed,
                Teardown::Transient,
                "channel-closed",
            ),
            (TeardownCause::OperatorRemoved, Teardown::Final, "removed"),
            (
                TeardownCause::AutoconnectRetired,
                Teardown::Final,
                "auto-connected",
            ),
            (
                TeardownCause::BootstrapDetached,
                Teardown::Transient,
                "bootstrap-only",
            ),
        ];
        for (cause, class, label) in table {
            // Exhaustive on purpose: a new cause fails to compile here until
            // it has a row above.
            match cause {
                TeardownCause::ChannelClosed
                | TeardownCause::OperatorRemoved
                | TeardownCause::AutoconnectRetired
                | TeardownCause::BootstrapDetached => {}
            }
            assert_eq!(cause.class(), class, "{cause:?}");
            assert_eq!(cause.label(), label, "{cause:?}");
        }
    }

    /// 931: the two sources `recv_any` folds into `Disconnected` carry their
    /// own cause, so an operator removal is `Final` and a channel close is
    /// not.
    #[tokio::test]
    async fn recv_any_names_the_cause_of_a_disconnect() {
        use crate::interfaces::{InterfaceCounters, InterfaceInfo};
        let mut registry = InterfaceRegistry::new();
        let (inc_tx, inc_rx) = mpsc::channel(4);
        let (out_tx, _out_rx) = mpsc::channel(4);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(7),
                name: "closing".into(),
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
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });
        let (remove_tx, mut remove_rx) = mpsc::channel(1);

        remove_tx.send(InterfaceId(9)).await.expect("remove");
        match recv_any(&mut registry, &mut remove_rx).await {
            RecvEvent::Disconnected(id, cause) => {
                assert_eq!(id, InterfaceId(9));
                assert_eq!(cause, TeardownCause::OperatorRemoved);
            }
            RecvEvent::Packet(..) => panic!("expected the removal"),
        }

        drop(inc_tx);
        match recv_any(&mut registry, &mut remove_rx).await {
            RecvEvent::Disconnected(id, cause) => {
                assert_eq!(id, InterfaceId(7));
                assert_eq!(cause, TeardownCause::ChannelClosed);
            }
            RecvEvent::Packet(..) => panic!("expected the channel close"),
        }
    }

    /// A radio reading is filed under the hash of the packet the core will
    /// see: on an IFAC interface that is the unwrapped packet, as Python
    /// hashes after IFAC removal; a frame that fails the access code leaves
    /// no reading.
    #[test]
    fn packet_radio_stats_are_filed_under_the_unwrapped_hash() {
        use crate::rpc::radio_cache::{lookup, shared, PacketRadioStats};
        let stats = PacketRadioStats {
            rssi: Some(-80),
            snr: Some(-2.25),
            q: Some(45.0),
        };
        // A plain HEADER_1 data packet: flags, hops, destination, context, data.
        let mut plain = vec![0x00u8, 0x00];
        plain.extend_from_slice(&[0x11; 16]);
        plain.push(0x00);
        plain.extend_from_slice(b"payload");
        let hash = leviculum_core::packet::packet_hash(&plain);

        let cache = shared();
        record_packet_radio_stats(&cache, None, &plain, stats);
        assert_eq!(lookup(&cache, &hash), Some(stats));

        let ifac = leviculum_core::ifac::IfacConfig::new(Some("radionet"), None, 8).expect("ifac");
        let wrapped = ifac.apply_ifac(&plain).expect("wrap");
        let cache = shared();
        record_packet_radio_stats(&cache, Some(&ifac), &wrapped, stats);
        assert_eq!(lookup(&cache, &hash), Some(stats));
        assert_eq!(
            lookup(&cache, &leviculum_core::packet::packet_hash(&wrapped)),
            None
        );

        let other = leviculum_core::ifac::IfacConfig::new(Some("othernet"), None, 8).expect("ifac");
        let cache = shared();
        record_packet_radio_stats(&cache, Some(&other), &wrapped, stats);
        assert_eq!(lookup(&cache, &hash), None);
    }

    /// Codeberg #293: pin `DEFAULT_IFAC_SIZE` for **every** interface type we
    /// build, so a newly supported type has to be classified deliberately
    /// instead of inheriting 16 from the fall-through arm.
    ///
    /// Why a whole-table pin and not two added names: an IFAC size mismatch is
    /// not a degradation, it is total rejection of the peer's frames in both
    /// directions, with no error naming the cause. The failure is
    /// indistinguishable from "the link never came up". Every entry below is
    /// quoted from `reference/Reticulum` (RNS 1.3.5) at the cited line.
    #[test]
    fn test_default_ifac_size_matches_python_reference() {
        // Every interface type `interface_build::build` dispatches on, plus the
        // Backbone aliases and the unrecognised case, with the reference line
        // each expectation is quoted from.
        //
        // Backbone never actually reaches `default_ifac_size` — `ini_config::
        // normalize_backbone_interface` rewrites it to the TCP types first —
        // but upstream all four classes are 16, so the rewrite is lossless for
        // IFAC purposes and asserting it keeps that true.
        //
        // WeaveInterface we do not build; it is here because upstream's value
        // is 16, so if it is ever added the fall-through happens to be right —
        // a fact worth recording rather than rediscovering.
        let table: &[(&str, usize, &str)] = &[
            ("AX25KISSInterface", 8, "AX25KISSInterface.py:70"),
            ("KISSInterface", 8, "KISSInterface.py:63"),
            ("PipeInterface", 8, "PipeInterface.py:57"),
            ("RNodeInterface", 8, "RNodeInterface.py:110"),
            ("RNodeMultiInterface", 8, "RNodeMultiInterface.py:137"),
            ("SerialInterface", 8, "SerialInterface.py:53"),
            ("AutoInterface", 16, "AutoInterface.py:50"),
            (
                "BLEInterface",
                16,
                "ble-reticulum@07d94130 BLEInterface.py DEFAULT_IFAC_SIZE",
            ),
            ("I2PInterface", 16, "I2PInterface.py:839"),
            ("TCPClientInterface", 16, "TCPInterface.py:77"),
            ("TCPServerInterface", 16, "TCPInterface.py:454"),
            ("UDPInterface", 16, "UDPInterface.py:42"),
            ("BackboneInterface", 16, "BackboneInterface.py:54"),
            ("BackboneClientInterface", 16, "BackboneInterface.py:508"),
            ("WeaveInterface", 16, "WeaveInterface.py:838"),
            (
                "SomeInterfaceInventedTomorrow",
                16,
                "deliberate `_` default",
            ),
        ];

        // Collected rather than asserted per row: a whole-table pin is only
        // useful if one wrong entry does not hide the rest.
        let wrong: Vec<String> = table
            .iter()
            .filter(|(iface, expected, _)| default_ifac_size(iface) != *expected)
            .map(|(iface, expected, cited)| {
                format!(
                    "{iface}: got {}, want {expected} per {cited}",
                    default_ifac_size(iface)
                )
            })
            .collect();
        assert!(
            wrong.is_empty(),
            "IFAC default size diverges from the Python reference:\n  {}",
            wrong.join("\n  ")
        );

        // Guard the constants themselves, so the table above cannot be
        // satisfied by both families collapsing onto one value.
        assert_eq!(leviculum_core::constants::IFAC_DEFAULT_SIZE_SERIAL, 8);
        assert_eq!(leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK, 16);
    }

    /// Codeberg #55: the EU lawful-by-default derives `lt_alock` from the TX
    /// frequency only when `airtime_limit_long` is absent; an explicit value
    /// (including the harness's `0`) always wins, and non-EU frequencies stay
    /// off.
    #[cfg(feature = "serial")]
    #[test]
    fn test_resolve_lt_alock_lawful_default() {
        // 869.525 MHz (P) with no explicit limit -> ETSI 10% = lt_alock 1000.
        assert_eq!(resolve_lt_alock(None, 869_525_000), Some(1000));
        // 868.1 MHz (M) with no explicit limit -> 1% = lt_alock 100.
        assert_eq!(resolve_lt_alock(None, 868_100_000), Some(100));

        // Explicit value wins over the auto-default (any value, incl. the
        // rig harness's explicit 0 = off in runner.rs).
        assert_eq!(resolve_lt_alock(Some(5.0), 869_525_000), Some(500));
        assert_eq!(resolve_lt_alock(Some(0.0), 869_525_000), Some(0));
        // Explicit value is honoured even on a non-EU frequency.
        assert_eq!(resolve_lt_alock(Some(2.0), 915_000_000), Some(200));

        // US / out-of-band frequency with no explicit limit -> stays off.
        assert_eq!(resolve_lt_alock(None, 915_000_000), None);
        // Guard gap with no explicit limit -> stays off.
        assert_eq!(resolve_lt_alock(None, 869_300_000), None);
    }

    fn auto_iface(
        discovery_port: Option<u16>,
        data_port: Option<u16>,
        enabled: bool,
    ) -> InterfaceConfig {
        InterfaceConfig {
            interface_type: "AutoInterface".to_string(),
            enabled,
            discovery_port,
            data_port,
            ..Default::default()
        }
    }

    /// Codeberg #7: distinct AutoInterface sections with distinct ports pass;
    /// a single section (default ports) passes; non-AutoInterface sections are
    /// ignored.
    #[test]
    fn validate_auto_ports_accepts_distinct_sections() {
        // Single default section.
        assert!(validate_auto_interface_ports(&[auto_iface(None, None, true)]).is_ok());

        // Two sections with distinct ports.
        let ok = vec![
            auto_iface(Some(29716), Some(42671), true),
            auto_iface(Some(30000), Some(43000), true),
        ];
        assert!(validate_auto_interface_ports(&ok).is_ok());

        // A default section plus an explicitly-distinct one.
        let ok2 = vec![
            auto_iface(None, None, true),
            auto_iface(Some(30000), Some(43000), true),
        ];
        assert!(validate_auto_interface_ports(&ok2).is_ok());
    }

    /// Codeberg #7: two sections sharing a discovery port (unicast split) are
    /// rejected with a clear message naming the port.
    #[test]
    fn validate_auto_ports_rejects_shared_discovery_port() {
        let bad = vec![
            auto_iface(Some(29716), Some(42671), true),
            auto_iface(Some(29716), Some(43000), true),
        ];
        let err = validate_auto_interface_ports(&bad).expect_err("shared discovery_port rejected");
        let msg = format!("{err}");
        assert!(msg.contains("discovery_port 29716"), "message: {msg}");
        assert!(msg.contains("SO_REUSEPORT"), "message: {msg}");
    }

    /// Codeberg #7: two sections sharing a data port (data split) are rejected.
    /// This also covers the default-vs-default collision (both omit ports).
    #[test]
    fn validate_auto_ports_rejects_shared_data_port() {
        let bad = vec![
            auto_iface(Some(29716), Some(42671), true),
            auto_iface(Some(30000), Some(42671), true),
        ];
        let err = validate_auto_interface_ports(&bad).expect_err("shared data_port rejected");
        assert!(format!("{err}").contains("data_port 42671"));

        // Two default sections collide on both ports (discovery reported first).
        let both_default = vec![auto_iface(None, None, true), auto_iface(None, None, true)];
        assert!(validate_auto_interface_ports(&both_default).is_err());
    }

    /// Codeberg #7: a disabled colliding section is ignored.
    #[test]
    fn validate_auto_ports_ignores_disabled_sections() {
        let cfgs = vec![
            auto_iface(Some(29716), Some(42671), true),
            auto_iface(Some(29716), Some(42671), false),
        ];
        assert!(validate_auto_interface_ports(&cfgs).is_ok());
    }

    /// Codeberg #90: build_ifac_config derives an IFAC only when a
    /// network_name and/or passphrase is present, picks the Python per-type
    /// DEFAULT_IFAC_SIZE when ifac_size is unset (16 bytes for network
    /// interfaces, 8 for serial/RNode), and honours an explicit size.
    #[test]
    fn build_ifac_config_semantics() {
        // Neither network_name nor passphrase → no IFAC (a lone ifac_size is a
        // no-op, matching Python which needs a netname or netkey).
        let cfg = InterfaceConfig {
            interface_type: "TCPClientInterface".to_string(),
            ifac_size: Some(16),
            ..Default::default()
        };
        assert!(build_ifac_config(&cfg).is_none());

        // network_name only, no explicit size → TCP default of 16 bytes, and
        // the derived identity matches a direct construction at that size.
        let cfg = InterfaceConfig {
            interface_type: "TCPClientInterface".to_string(),
            networkname: Some("mynet".to_string()),
            ..Default::default()
        };
        let built = build_ifac_config(&cfg).expect("IFAC built");
        assert_eq!(built.ifac_size(), 16);
        let expected =
            leviculum_core::ifac::IfacConfig::new(Some("mynet"), None, 16).expect("valid");
        assert_eq!(built.identity().hash(), expected.identity().hash());

        // RNode default size is 8 bytes.
        let cfg = InterfaceConfig {
            interface_type: "RNodeInterface".to_string(),
            passphrase: Some("s3cret".to_string()),
            ..Default::default()
        };
        assert_eq!(build_ifac_config(&cfg).expect("IFAC built").ifac_size(), 8);

        // Explicit ifac_size (bytes) overrides the default.
        let cfg = InterfaceConfig {
            interface_type: "TCPClientInterface".to_string(),
            networkname: Some("mynet".to_string()),
            passphrase: Some("s3cret".to_string()),
            ifac_size: Some(8),
            ..Default::default()
        };
        let built = build_ifac_config(&cfg).expect("IFAC built");
        assert_eq!(built.ifac_size(), 8);
        let expected =
            leviculum_core::ifac::IfacConfig::new(Some("mynet"), Some("s3cret"), 8).expect("valid");
        assert_eq!(built.identity().hash(), expected.identity().hash());
    }

    /// A runtime attach must carry the config's IFAC on the handle (the
    /// startup config loop that registers IFAC by index never runs for it),
    /// and must not clobber an IFAC the builder already set.
    #[test]
    fn runtime_attach_carries_ifac_on_the_handle() {
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};

        fn dummy_handle(ifac: Option<leviculum_core::ifac::IfacConfig>) -> InterfaceHandle {
            let (_inc_tx, inc_rx) = mpsc::channel(1);
            let (out_tx, _out_rx) = mpsc::channel(1);
            InterfaceHandle {
                next_tag: None,
                egress: Default::default(),
                info: InterfaceInfo {
                    transit: true,
                    id: InterfaceId(7),
                    name: "udp_7".into(),
                    hw_mtu: None,
                    is_local_client: false,
                    bitrate: None,
                    announce_cap_bitrate: None,
                    tx_jitter_max_ms: None,
                    tx_hold_spread_max_ms: None,
                    acquisition: None,
                    frame_turnaround_ms: None,
                    ifac,
                    mode: leviculum_core::traits::InterfaceMode::default(),
                    kind: leviculum_core::traits::InterfaceKind::Udp,
                    ingress_control: None,
                    path_choice: leviculum_core::transport::PathChoice::Hops,
                },
                incoming: inc_rx,
                outgoing: out_tx,
                counters: Arc::new(InterfaceCounters::new()),
                credit: None,
                ready: crate::interfaces::ReadySignal::ready_immediate(),
                teardown: None,
            }
        }

        let cfg = InterfaceConfig {
            interface_type: "UDPInterface".to_string(),
            networkname: Some("mynet".to_string()),
            passphrase: Some("s3cret".to_string()),
            ..Default::default()
        };

        let mut handles = vec![dummy_handle(None)];
        apply_runtime_ifac(&cfg, &mut handles);
        let applied = handles[0].info.ifac.as_ref().expect("IFAC applied");
        let expected = build_ifac_config(&cfg).expect("valid");
        assert_eq!(applied.identity().hash(), expected.identity().hash());

        // A pre-set IFAC (I2P children) survives untouched.
        let own = leviculum_core::ifac::IfacConfig::new(Some("othernet"), None, 16).expect("valid");
        let mut handles = vec![dummy_handle(Some(own.clone()))];
        apply_runtime_ifac(&cfg, &mut handles);
        assert_eq!(
            handles[0].info.ifac.as_ref().unwrap().identity().hash(),
            own.identity().hash()
        );

        // No IFAC keys → nothing applied.
        let plain = InterfaceConfig {
            interface_type: "UDPInterface".to_string(),
            ..Default::default()
        };
        let mut handles = vec![dummy_handle(None)];
        apply_runtime_ifac(&plain, &mut handles);
        assert!(handles[0].info.ifac.is_none());
    }

    /// Codeberg #151: the decided IFAC semantics for auto-connected discovered
    /// endpoints, in precedence order: advertised material wins, then the
    /// hearing interface's IFAC is inherited, then a node running IFAC refuses
    /// (fail closed), and a fully open node keeps connecting openly.
    #[test]
    fn autoconnect_ifac_resolution_follows_decided_semantics() {
        use leviculum_core::ifac::IfacConfig;

        let advertised = IfacConfig::new(
            Some("closednet"),
            Some("closedkey"),
            leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK,
        )
        .expect("valid");
        let parent = IfacConfig::new(Some("parentnet"), Some("parentkey"), 24).expect("valid");

        // 1. Record-advertised IFAC protects the client, derived at the
        //    Backbone/TCP default size like Python `_add_interface`.
        match resolve_autoconnect_ifac(Some("closednet"), Some("closedkey"), None, false) {
            AutoConnectIfac::Protected(c) => {
                assert_eq!(c.identity().hash(), advertised.identity().hash())
            }
            _ => panic!("advertised IFAC must protect the spawned client"),
        }
        // ... and takes precedence over the hearing interface's IFAC.
        match resolve_autoconnect_ifac(Some("closednet"), Some("closedkey"), Some(&parent), true) {
            AutoConnectIfac::Protected(c) => {
                assert_eq!(c.identity().hash(), advertised.identity().hash())
            }
            _ => panic!("advertised IFAC must win over inheritance"),
        }

        // 2. No advertised IFAC -> inherit the hearing interface's config
        //    verbatim (including its non-default size).
        match resolve_autoconnect_ifac(None, None, Some(&parent), true) {
            AutoConnectIfac::Protected(c) => {
                assert_eq!(c.identity().hash(), parent.identity().hash())
            }
            _ => panic!("hearing-interface IFAC must be inherited"),
        }

        // 3. Nothing resolves but the operator runs IFAC -> refuse, named.
        match resolve_autoconnect_ifac(None, None, None, true) {
            AutoConnectIfac::Refused { reason } => assert!(!reason.is_empty()),
            _ => panic!("IFAC-running node must fail closed"),
        }

        // 4. Open network -> unchanged open behaviour.
        assert!(matches!(
            resolve_autoconnect_ifac(None, None, None, false),
            AutoConnectIfac::Open
        ));
    }

    /// Codeberg #151 spawner-level fixture: a live spawner wired to test
    /// channels, driven with a synthetic discovery record.
    struct SpawnerFixture {
        next_id: Arc<AtomicUsize>,
        new_iface_tx: mpsc::Sender<InterfaceHandle>,
        new_iface_rx: mpsc::Receiver<InterfaceHandle>,
        reconnect_tx: mpsc::Sender<InterfaceId>,
        _reconnect_rx: mpsc::Receiver<InterfaceId>,
        stats: crate::interfaces::InterfaceStatsMap,
        heard_ifac: HeardIfacMap,
        spawned_ids: std::collections::BTreeSet<usize>,
        refused_warned: std::collections::BTreeSet<[u8; 32]>,
        /// The transport node case (a public hub) by default; the
        /// transport-off case sets this false.
        transport_enabled: bool,
    }

    impl SpawnerFixture {
        fn new() -> Self {
            let (new_iface_tx, new_iface_rx) = mpsc::channel(4);
            let (reconnect_tx, _reconnect_rx) = mpsc::channel(4);
            Self {
                next_id: Arc::new(AtomicUsize::new(100)),
                new_iface_tx,
                new_iface_rx,
                reconnect_tx,
                _reconnect_rx,
                stats: Arc::new(Mutex::new(BTreeMap::new())),
                heard_ifac: BTreeMap::new(),
                spawned_ids: std::collections::BTreeSet::new(),
                refused_warned: std::collections::BTreeSet::new(),
                transport_enabled: true,
            }
        }

        fn spawn(
            &mut self,
            rec: &leviculum_core::discovery::DiscoveredInterfaceRecord,
            operator_ifac_present: bool,
        ) -> Option<InterfaceId> {
            use crate::autoconnect::AutoConnectSpawner as _;
            let mut spawner = AutoConnectLiveSpawner {
                next_id: &self.next_id,
                new_iface_tx: &self.new_iface_tx,
                reconnect_tx: &self.reconnect_tx,
                corrupt_every: None,
                outbound_socket_hook: None,
                liveness: TcpLiveness::default(),
                stats: &self.stats,
                teardown_ids: Vec::new(),
                heard_ifac: &self.heard_ifac,
                operator_ifac_present,
                spawned_ids: &mut self.spawned_ids,
                refused_warned: &mut self.refused_warned,
                transport_enabled: self.transport_enabled,
            };
            spawner.spawn_tcp_client(
                &format!("autoconnect/{}", rec.name),
                rec.reachable_on.as_deref().unwrap(),
                rec.port.unwrap() as u16,
                rec,
            )
        }
    }

    fn discovered_tcp_record(
        ifac_netname: Option<&str>,
        ifac_netkey: Option<&str>,
        seed: u8,
    ) -> leviculum_core::discovery::DiscoveredInterfaceRecord {
        use leviculum_core::discovery::{DiscoveredInterface, DiscoveredInterfaceRecord};
        let di = DiscoveredInterface {
            interface_type: "TCPServerInterface".to_string(),
            transport: true,
            name: format!("peer-{seed}"),
            transport_id: [seed; 16],
            network_id: [seed; 16],
            value: 20,
            stamp: [seed; 32],
            latitude: None,
            longitude: None,
            height: None,
            reachable_on: Some("127.0.0.1".to_string()),
            port: Some(4965),
            frequency: None,
            bandwidth: None,
            spreadingfactor: None,
            codingrate: None,
            ifac_netname: ifac_netname.map(str::to_string),
            ifac_netkey: ifac_netkey.map(str::to_string),
            discovery_hash: [seed; 32],
        };
        DiscoveredInterfaceRecord::from_discovered(&di, 1, 1000.0, 1000.0, 1000.0, 0)
    }

    /// #151 case 1: a record advertising netname/netkey -> the spawned client
    /// handle carries the derived IFAC (red before the fix: no IFAC at all on
    /// the auto-connect spawn path).
    #[tokio::test]
    async fn autoconnect_spawn_carries_record_ifac() {
        let mut fx = SpawnerFixture::new();
        let rec = discovered_tcp_record(Some("closednet"), Some("closedkey"), 1);

        let id = fx.spawn(&rec, false).expect("spawn succeeds");
        let handle = fx.new_iface_rx.try_recv().expect("handle registered");
        assert_eq!(handle.info.id, id);
        let expected = leviculum_core::ifac::IfacConfig::new(
            Some("closednet"),
            Some("closedkey"),
            leviculum_core::constants::IFAC_DEFAULT_SIZE_NETWORK,
        )
        .expect("valid");
        let got = handle
            .info
            .ifac
            .as_ref()
            .expect("spawned client must carry the advertised IFAC");
        assert_eq!(got.identity().hash(), expected.identity().hash());
    }

    /// #151 case 2: no IFAC in the record -> the client inherits the IFAC of
    /// the interface the announce was heard on.
    #[tokio::test]
    async fn autoconnect_spawn_inherits_hearing_interface_ifac() {
        let mut fx = SpawnerFixture::new();
        let rec = discovered_tcp_record(None, None, 2);
        let parent =
            leviculum_core::ifac::IfacConfig::new(Some("parentnet"), None, 16).expect("valid");
        fx.heard_ifac.insert(rec.discovery_hash, parent.clone());

        fx.spawn(&rec, true).expect("spawn succeeds");
        let handle = fx.new_iface_rx.try_recv().expect("handle registered");
        let got = handle
            .info
            .ifac
            .as_ref()
            .expect("spawned client must inherit the hearing interface's IFAC");
        assert_eq!(got.identity().hash(), parent.identity().hash());
    }

    /// #151 case 3: IFAC configured on this node, but the record offers none
    /// and the hearing interface had none -> NO interface is spawned (fail
    /// closed), and the refusal is observable (warn-once bookkeeping).
    #[tokio::test]
    async fn autoconnect_spawn_fails_closed_without_resolvable_ifac() {
        let mut fx = SpawnerFixture::new();
        let rec = discovered_tcp_record(None, None, 3);

        assert!(
            fx.spawn(&rec, true).is_none(),
            "IFAC-running node must not auto-connect an unresolvable endpoint"
        );
        assert!(
            fx.new_iface_rx.try_recv().is_err(),
            "no interface handle may be registered on refusal"
        );
        assert!(
            fx.refused_warned.contains(&rec.discovery_hash),
            "the refusal must be recorded (named-reason warn emitted once)"
        );
        assert!(fx.spawned_ids.is_empty());
    }

    /// #151 case 4: open network (no IFAC anywhere) -> unchanged behaviour,
    /// the client spawns without IFAC. Guards against fixing fail-closed by
    /// breaking discovery for open meshes.
    #[tokio::test]
    async fn autoconnect_spawn_stays_open_on_open_node() {
        let mut fx = SpawnerFixture::new();
        let rec = discovered_tcp_record(None, None, 4);

        fx.spawn(&rec, false)
            .expect("open node keeps auto-connecting");
        let handle = fx.new_iface_rx.try_recv().expect("handle registered");
        assert!(
            handle.info.ifac.is_none(),
            "open-network auto-connect must stay unauthenticated"
        );
    }

    /// An auto-connected discovered interface comes up as a gateway on a
    /// transport node, mirroring Python `mode = MODE_GATEWAY if
    /// RNS.Reticulum.transport_enabled()` (`Discovery.py:671`). Without it the
    /// link a hub discovered and dialled itself is `Full`, and a path request
    /// for a destination this node has never seen is not re-originated over it
    /// (`InterfaceMode::discovers_paths`, Codeberg #104).
    #[tokio::test]
    async fn autoconnect_spawn_is_gateway_on_transport_node() {
        use leviculum_core::traits::InterfaceMode;
        let mut fx = SpawnerFixture::new();
        let rec = discovered_tcp_record(None, None, 5);

        fx.spawn(&rec, false).expect("spawn succeeds");
        let handle = fx.new_iface_rx.try_recv().expect("handle registered");
        assert_eq!(
            handle.info.mode,
            InterfaceMode::Gateway,
            "an auto-connected interface on a transport node must be a gateway"
        );
    }

    /// The other half of the same reference line: with transport off, Python
    /// passes `mode = None` to `_add_interface`, which substitutes
    /// `MODE_FULL` (Reticulum.py:1069). A leaf node does not advertise itself
    /// as a gateway on a link it dialled.
    #[tokio::test]
    async fn autoconnect_spawn_is_full_without_transport() {
        use leviculum_core::traits::InterfaceMode;
        let mut fx = SpawnerFixture::new();
        fx.transport_enabled = false;
        let rec = discovered_tcp_record(None, None, 6);

        fx.spawn(&rec, false).expect("spawn succeeds");
        let handle = fx.new_iface_rx.try_recv().expect("handle registered");
        assert_eq!(
            handle.info.mode,
            InterfaceMode::Full,
            "without transport the auto-connected interface keeps the Full default"
        );
    }

    /// Codeberg #67 Stage 2a: build_announce_rate_config mirrors Python's
    /// validation (Reticulum.py:798-821): target kept only when > 0, a set
    /// target defaults an unset penalty/grace to 0, and no keys → None.
    #[test]
    fn build_announce_rate_config_semantics() {
        let mut cfg = InterfaceConfig {
            interface_type: "TCPClientInterface".to_string(),
            ..Default::default()
        };

        // No keys set → None (resolves like an all-None config).
        assert!(build_announce_rate_config(&cfg).is_none());

        // Full config passes through verbatim.
        cfg.announce_rate_target = Some(7200);
        cfg.announce_rate_penalty = Some(30);
        cfg.announce_rate_grace = Some(2);
        let ar = build_announce_rate_config(&cfg).expect("some");
        assert_eq!(ar.target, Some(7200));
        assert_eq!(ar.penalty, Some(30));
        assert_eq!(ar.grace, Some(2));

        // target == 0 is invalid (Python `> 0`) → dropped to None.
        cfg.announce_rate_target = Some(0);
        cfg.announce_rate_penalty = None;
        cfg.announce_rate_grace = None;
        let ar = build_announce_rate_config(&cfg)
            .expect("some (penalty/grace absent but present-check)");
        assert_eq!(ar.target, None);
        // No target → no coupling, penalty/grace stay None.
        assert_eq!(ar.penalty, None);
        assert_eq!(ar.grace, None);

        // Valid target but unset penalty/grace → coupling defaults them to 0.
        cfg.announce_rate_target = Some(1800);
        cfg.announce_rate_penalty = None;
        cfg.announce_rate_grace = None;
        let ar = build_announce_rate_config(&cfg).expect("some");
        assert_eq!(ar.target, Some(1800));
        assert_eq!(ar.penalty, Some(0));
        assert_eq!(ar.grace, Some(0));
    }

    /// Codeberg #92: the `announce_cap` key was parsed into `InterfaceConfig`
    /// but never applied, so every interface ran at the registration default of
    /// 2% no matter what the config said. It is applied now; this pins the
    /// float-to-per-cent bridge, including the sub-1% case Python can express
    /// and the core cannot.
    #[test]
    fn announce_cap_percent_from_config_semantics() {
        let mut cfg = InterfaceConfig {
            interface_type: "RNodeInterface".to_string(),
            ..Default::default()
        };

        // Key absent → nothing to apply, the registration default stands.
        assert_eq!(announce_cap_percent_from_config(&cfg), None);

        // Whole per cent passes through.
        cfg.announce_cap = Some(5.0);
        assert_eq!(announce_cap_percent_from_config(&cfg), Some(5));

        // Fractional rounds to nearest.
        cfg.announce_cap = Some(2.5);
        assert_eq!(announce_cap_percent_from_config(&cfg), Some(3));
        cfg.announce_cap = Some(2.4);
        assert_eq!(announce_cap_percent_from_config(&cfg), Some(2));

        // A share below half a per cent still means "cap announces", not
        // "silence them": it resolves to the smallest expressible share.
        cfg.announce_cap = Some(0.4);
        assert_eq!(announce_cap_percent_from_config(&cfg), Some(1));

        // The ini layer keeps 100 (Python's `<= 100`); it stays in range.
        cfg.announce_cap = Some(100.0);
        assert_eq!(announce_cap_percent_from_config(&cfg), Some(100));
    }

    /// A fresh core to apply interface config against, with the storage
    /// directory it lives in; hold the second for as long as the first.
    fn test_core(tag: &str) -> (StdNodeCore, tempfile::TempDir) {
        use leviculum_core::node::NodeCoreBuilder;
        let tmp = tempfile::Builder::new()
            .prefix(&format!("drv-{tag}-"))
            .tempdir()
            .unwrap();
        let core = NodeCoreBuilder::new().enable_transport(true).build(
            rand_core::OsRng,
            crate::clock::SystemClock::new(),
            crate::storage::Storage::new(&tmp).unwrap(),
        );
        (core, tmp)
    }

    // --- Codeberg #376: the peer-up announce, on lnsd ---

    const PHONE: [u8; 16] = [0xb9; 16];
    const NEIGHBOUR: [u8; 16] = [0x5d; 16];
    const T0: u64 = 1_700_000_000_000;

    /// A daemon-owned destination that has already announced once, which
    /// is the state the re-announce paths require: announcing the first
    /// time is the application's decision, not the peer-up path's.
    fn announced_destination(core: &mut StdNodeCore) -> DestinationHash {
        use leviculum_core::Identity;
        use leviculum_core::{DestinationType, Direction};
        let dest = Destination::new(
            Some(Identity::generate(&mut rand_core::OsRng)),
            Direction::In,
            DestinationType::Single,
            "lxmf",
            &["delivery"],
        )
        .unwrap();
        let hash = *dest.hash();
        core.register_destination(dest);
        // The first announce is the application's decision, and the
        // re-announce paths only repeat destinations that have made it.
        // Its own actions go nowhere: this test has no interfaces.
        let _seed = core.announce_destination(&hash, Some(b"seed")).unwrap();
        hash
    }

    /// Every announce in an output, as (interface, delivery hint); a
    /// `Broadcast` has no interface, which is what makes "it went to every
    /// link" visible rather than silent.
    fn announced(out: &TickOutput) -> Vec<(Option<usize>, Option<[u8; 16]>)> {
        use leviculum_core::packet::{Packet, PacketType};
        out.actions
            .iter()
            .filter_map(|action| match action {
                leviculum_core::transport::Action::SendPacket { iface, data, peer } => {
                    Packet::unpack(data)
                        .ok()
                        .filter(|p| p.flags.packet_type == PacketType::Announce)
                        .map(|_| (Some(iface.0), *peer))
                }
                leviculum_core::transport::Action::Broadcast { data, .. } => Packet::unpack(data)
                    .ok()
                    .filter(|p| p.flags.packet_type == PacketType::Announce)
                    .map(|_| (None, None)),
            })
            .collect()
    }

    /// One announce per peer-up edge, on that peer's link alone. The
    /// daemon's mirror of the firmware test of the same name: an announce
    /// broadcast here would reach a neighbour on the same adapter, which
    /// forwards it, and the relayed copy racing the direct one is the
    /// two-hop reading #376 opened with.
    #[test]
    fn a_peer_up_announces_to_that_peer_alone() {
        let (mut core, _tmp) = test_core("peerup-one");
        let mut gate = PeerAnnounceLimiter::new();
        announced_destination(&mut core);

        let out = peer_up_announce(&mut core, &mut gate, InterfaceId(0), PHONE, T0, true);

        assert_eq!(
            announced(&out),
            vec![(Some(0), Some(PHONE))],
            "one announce, on the new peer's link, addressed at it"
        );
    }

    /// The rate limit, in the shape the field produces it: the same
    /// identity relinking inside the window announces once. A phone
    /// rotates its BLE address on every reconnect, so the gate is keyed on
    /// the identity and a rotation cannot reset it.
    #[test]
    fn the_same_identity_relinking_inside_the_window_announces_once() {
        let (mut core, _tmp) = test_core("peerup-limit");
        let mut gate = PeerAnnounceLimiter::new();
        announced_destination(&mut core);

        let first = peer_up_announce(&mut core, &mut gate, InterfaceId(0), PHONE, T0, true);
        assert_eq!(announced(&first).len(), 1);

        for minute in 1..15u64 {
            let again = peer_up_announce(
                &mut core,
                &mut gate,
                InterfaceId(0),
                PHONE,
                T0 + minute * 60_000,
                true,
            );
            assert!(
                announced(&again).is_empty(),
                "relink at +{minute} min is inside the 15 minute window"
            );
        }

        let after = peer_up_announce(
            &mut core,
            &mut gate,
            InterfaceId(0),
            PHONE,
            T0 + leviculum_announce_policy::PEER_UP_ANNOUNCE_MIN_INTERVAL_MS,
            true,
        );
        assert_eq!(announced(&after).len(), 1, "the window is over");
    }

    /// A second peer is a second budget: the phone and a neighbour daemon
    /// on the same adapter each get their own announce.
    #[test]
    fn the_limit_is_per_peer() {
        let (mut core, _tmp) = test_core("peerup-perpeer");
        let mut gate = PeerAnnounceLimiter::new();
        announced_destination(&mut core);

        assert_eq!(
            announced(&peer_up_announce(
                &mut core,
                &mut gate,
                InterfaceId(0),
                PHONE,
                T0,
                true
            )),
            vec![(Some(0), Some(PHONE))]
        );
        assert_eq!(
            announced(&peer_up_announce(
                &mut core,
                &mut gate,
                InterfaceId(0),
                NEIGHBOUR,
                T0,
                true
            )),
            vec![(Some(0), Some(NEIGHBOUR))]
        );
    }

    /// No plausible wall clock, no announce. On a PC the clock is always
    /// there, so this is the gate as policy rather than as a condition
    /// lnsd reaches — but the same code runs on a board that boots
    /// without one, where an announce stamped from uptime would poison
    /// the receiver's path table for the life of the entry.
    #[test]
    fn no_announce_without_a_clock() {
        let (mut core, _tmp) = test_core("peerup-noclock");
        let mut gate = PeerAnnounceLimiter::new();
        announced_destination(&mut core);

        let out = peer_up_announce(&mut core, &mut gate, InterfaceId(0), PHONE, T0, false);
        assert!(announced(&out).is_empty());

        // And nothing was spent: the announce follows the clock.
        let after = peer_up_announce(&mut core, &mut gate, InterfaceId(0), PHONE, T0 + 1, true);
        assert_eq!(announced(&after).len(), 1);
    }

    /// The other half of Codeberg #92: `announce_cap_percent_from_config`
    /// resolving the key is worth nothing if the resolved share never reaches
    /// the core. This pins the call, and with it the ordering the fix depends
    /// on — `register_interface_bitrate` recreates the cap entry at the 2%
    /// registration default, so a cap applied before the bitrate is discarded
    /// and the interface silently runs at the default the config overrode.
    #[test]
    fn configured_announce_cap_reaches_the_core() {
        let (mut core, _tmp) = test_core("cap");
        let cfg = InterfaceConfig {
            interface_type: "RNodeInterface".to_string(),
            bitrate: Some(9_600),
            announce_cap: Some(5.0),
            ..Default::default()
        };

        apply_bitrate_and_announce_cap(&mut core, 0, &cfg);

        assert_eq!(
            core.interface_announce_cap(0),
            Some(5),
            "the configured announce_cap must be the share the throttler holds, \
             not the registration default"
        );
    }

    /// `announce_cap` without a `bitrate` has nothing to take a share of: the
    /// setter reports the miss and the interface keeps no cap entry. Pins the
    /// branch that logs the warning rather than pretending the key applied.
    #[test]
    fn announce_cap_without_a_bitrate_registers_no_cap() {
        let (mut core, _tmp) = test_core("nocap");
        let cfg = InterfaceConfig {
            interface_type: "RNodeInterface".to_string(),
            bitrate: None,
            announce_cap: Some(5.0),
            ..Default::default()
        };

        apply_bitrate_and_announce_cap(&mut core, 0, &cfg);

        assert_eq!(
            core.interface_announce_cap(0),
            None,
            "with no bitrate there is no cap entry to hold a share"
        );
    }

    /// 597: a census an interface publishes on its counters reaches the
    /// node's dump as its own section, and the dump's one estimated total
    /// (the gap line's `tracked`) grows by exactly that census's total.
    #[test]
    fn a_published_interface_census_joins_the_dump_and_its_total() {
        use crate::interfaces::census::{CensusRow, InterfaceCensus};
        fn total(dump: &str) -> u64 {
            dump.split("=== Total estimated: ")
                .nth(1)
                .and_then(|r| r.split_whitespace().next())
                .and_then(|v| v.parse().ok())
                .expect("total line")
        }
        let td = tempfile::tempdir().expect("tempdir");
        let node = ReticulumNodeBuilder::new()
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync failed");
        let before = node.diagnostic_dump();
        assert!(!before.contains("Interfaces estimated"), "{before}");

        let counters = Arc::new(crate::interfaces::InterfaceCounters::new());
        counters.publish_census(Some(InterfaceCensus {
            rows: vec![CensusRow {
                name: "links_central",
                entries: 1,
                raw: 300,
                estimated: 300,
                model: "size_of Link",
            }],
            detail: Vec::new(),
        }));
        node.iface_stats_map
            .lock_recover()
            .insert(7, Arc::clone(&counters));
        let after = node.diagnostic_dump();
        assert!(after.contains("--- unknown/7 ---\nlinks_central: 1 entries, raw 300 bytes, estimated 300 bytes (size_of Link)\n"), "{after}");
        assert!(
            after.contains("=== Interfaces estimated: 300 bytes ===\n"),
            "{after}"
        );
        assert_eq!(total(&after), total(&before) + 300, "{after}");

        // A withdrawn census (the session ended) leaves no section.
        counters.publish_census(None);
        assert!(!node.diagnostic_dump().contains("unknown/7"));
    }

    /// Default builder leaves the event channel enabled. The first
    /// `take_event_receiver()` returns the receiver; second call returns
    /// `None` (already taken).
    #[test]
    fn builder_default_events_enabled() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync failed");

        assert!(
            node.control_tx.is_some() && node.data_tx.is_some(),
            "default build must keep both event planes on"
        );
        assert!(
            node.take_event_receiver().is_some(),
            "default build must hand out a receiver"
        );
        assert!(
            node.take_event_receiver().is_none(),
            "second take must return None"
        );
    }

    /// `without_events()` skips construction of the event channel; the
    /// node has neither sender nor receiver, so daemon-mode build never
    /// queues `NodeEvent`s.
    #[test]
    fn builder_without_events_disables_event_channel() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .storage_path(td.path().to_path_buf())
            .without_events()
            .build_sync()
            .expect("build_sync failed");

        assert!(
            node.control_tx.is_none() && node.data_tx.is_none(),
            "daemon-mode build must not have event senders"
        );
        assert!(
            node.take_event_receiver().is_none(),
            "daemon-mode build must not hand out a receiver"
        );
    }

    /// `dispatch_output` with `event_tx = None` accepts a TickOutput
    /// containing events and consumes them silently (no panic, no try_send,
    /// no warn). Mirrors the NRF daemon path where `output.events` simply
    /// falls out of scope.
    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_output_skips_event_forwarding_when_disabled() {
        use leviculum_core::node::{NodeCoreBuilder, NodeEvent};
        use leviculum_core::transport::TickOutput;
        use leviculum_core::DestinationHash;

        let tmp = tempfile::Builder::new()
            .prefix("without-events-dispatch-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = NodeCoreBuilder::new().enable_transport(true).build(
                rand_core::OsRng,
                SystemClock::new(),
                crate::storage::Storage::new(&tmp).unwrap(),
            );
            Arc::new(Mutex::new(node))
        };

        let mut registry = InterfaceRegistry::new();
        let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        let mut retry_queue_warned: std::collections::BTreeSet<usize> =
            std::collections::BTreeSet::new();
        let mut retry_queue_max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        let ifac_configs: BTreeMap<usize, leviculum_core::ifac::IfacConfig> = BTreeMap::new();

        let mut output = TickOutput::empty();
        output.events.push(NodeEvent::PathLost {
            destination_hash: DestinationHash::new([0xAA; 16]),
        });
        output.events.push(NodeEvent::InterfaceDown(7));

        // event_tx = None, the function must accept this and simply drop
        // the events. No panic, no channel send.
        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut retry_queues,
            &mut retry_queue_warned,
            &mut retry_queue_max_depth,
            &ifac_configs,
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );
    }

    /// #25 — a dispatch that fails `Disconnected` must EMIT the loss, not just
    /// log it. Before this, `dispatch_output` returned `()` and dropped
    /// `result.errors` on the floor, so a consumer's retry/backoff path was
    /// never told the dispatch failed and could never engage — the field trace
    /// lost 8 frames invisibly. Guards the emission, which is the whole
    /// recoverability contract.
    #[tokio::test]
    async fn dispatch_disconnected_emits_frames_dropped() {
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::node::NodeCoreBuilder;
        use leviculum_core::transport::{Action, InterfaceId};

        let tmp = tempfile::Builder::new()
            .prefix("frames-dropped-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = NodeCoreBuilder::new().enable_transport(true).build(
                rand_core::OsRng,
                SystemClock::new(),
                crate::storage::Storage::new(&tmp).unwrap(),
            );
            Arc::new(Mutex::new(node))
        };

        let mut registry = InterfaceRegistry::new();
        let (_inc_tx, inc_rx) = mpsc::channel(4);
        let (out_tx, out_rx) = mpsc::channel(4);
        // DROP the outgoing receiver: the interface is now dead, so any send to
        // it fails `InterfaceError::Disconnected` — exactly the field case (the
        // socket died with frames in flight).
        drop(out_rx);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(12),
                name: "tcp_server/dead".into(),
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
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });

        let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        let mut retry_queue_warned: std::collections::BTreeSet<usize> =
            std::collections::BTreeSet::new();
        let mut retry_queue_max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        let ifac_configs: BTreeMap<usize, leviculum_core::ifac::IfacConfig> = BTreeMap::new();

        // Two frames in flight to the dead interface.
        let mut output = TickOutput::empty();
        output.actions.push(Action::SendPacket {
            peer: None,
            iface: InterfaceId(12),
            data: vec![0xAA; 32],
        });
        output.actions.push(Action::SendPacket {
            peer: None,
            iface: InterfaceId(12),
            data: vec![0xBB; 32],
        });

        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut retry_queues,
            &mut retry_queue_warned,
            &mut retry_queue_max_depth,
            &ifac_configs,
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );

        let ev = rx
            .recv()
            .await
            .expect("a FramesDropped event must be emitted (#25)");
        match ev {
            NodeEvent::FramesDropped {
                iface_id,
                count,
                reason,
            } => {
                assert_eq!(iface_id, 12);
                assert_eq!(count, 2, "both in-flight frames must be reported destroyed");
                assert_eq!(reason, FrameDropReason::DispatchDisconnected);
            }
            other => panic!("expected FramesDropped, got {other:?}"),
        }
    }

    /// Build a connected control/data sink + merged receiver for the
    /// split-channel tests (Codeberg #71).
    fn sink_and_receiver(control_cap: usize, data_cap: usize) -> (EventSink, EventReceiver) {
        let (control_tx, control_rx) = mpsc::channel(control_cap);
        let (data_tx, data_rx) = mpsc::channel(data_cap);
        let control_dropped = Arc::new(Counter64::new(0));
        (
            EventSink {
                control_tx,
                data_tx,
                control_capacity: control_cap,
                control_dropped: Arc::clone(&control_dropped),
                reliable_pending: VecDeque::new(),
                control_warn_at: 1,
                counters: Arc::new(PlaneCounters::default()),
                control_watermarked: false,
            },
            EventReceiver {
                control: control_rx,
                data: data_rx,
                control_dropped,
                last_overflow_marker: None,
                overflow_marker_interval: OVERFLOW_MARKER_MIN_INTERVAL,
            },
        )
    }

    fn path_found(i: usize) -> NodeEvent {
        NodeEvent::PathFound {
            destination_hash: leviculum_core::DestinationHash::new([0xAB; 16]),
            hops: (i % 256) as u8,
            interface_index: i,
        }
    }

    /// Adapted from emoore's PR #71 repro
    /// (`control_plane_burst_lossless_to_draining_consumer`). Their unbounded
    /// channel accepted a burst of `EVENT_CHANNEL_CAPACITY * 4`; our bounded
    /// control plane is lossless *up to its configured capacity*. So we burst
    /// exactly capacity control events into an empty channel and require all
    /// of them, in order, at a draining consumer — the property the old single
    /// bounded `try_send` channel violated by silently dropping once full.
    #[tokio::test]
    async fn control_plane_burst_lossless_to_draining_consumer() {
        let cap = crate::config::DEFAULT_CONTROL_CHANNEL_CAPACITY;
        // Tiny data plane to prove the control plane is independent of it.
        let (mut sink, mut rx) = sink_and_receiver(cap, 16);

        for i in 0..cap {
            sink.emit(path_found(i));
        }

        for i in 0..cap {
            match rx.recv().await {
                Some(NodeEvent::PathFound {
                    hops,
                    interface_index,
                    ..
                }) => {
                    assert_eq!(
                        interface_index, i,
                        "control events must arrive in order with none dropped"
                    );
                    assert_eq!(hops, (i % 256) as u8, "event payload must be intact");
                }
                other => panic!("expected PathFound #{i}, got {other:?}"),
            }
        }
    }

    /// Codeberg #280: a reliable channel delivery must never be dropped at the
    /// data plane's cap.
    ///
    /// By the time a `MessageReceived` reaches this sink the wire layer has
    /// proofed it to the sender, so the sender's channel has already retired
    /// it. Dropping it here would destroy a message the protocol confirmed end
    /// to end. The sink holds it instead and hands it over once there is room,
    /// in the sender's order, while ordinary data events keep being droppable.
    #[tokio::test]
    async fn reliable_delivery_is_held_not_dropped_when_data_plane_is_full() {
        let data_cap = 2;
        let (mut sink, mut rx) = sink_and_receiver(16, data_cap);

        // Fill the data plane with droppable traffic.
        for i in 0..data_cap {
            sink.emit(NodeEvent::PacketReceived {
                destination: leviculum_core::DestinationHash::new([0x11; 16]),
                data: vec![i as u8],
                interface_index: i,
            });
        }
        assert_eq!(sink.data_capacity(), 0, "data plane must be full");

        // Three reliable messages arrive with no room at all.
        for seq in 0..3u16 {
            sink.emit(NodeEvent::MessageReceived {
                link_id: LinkId::new([0x22; 16]),
                msgtype: 7,
                sequence: seq,
                data: vec![seq as u8],
            });
        }
        assert_eq!(
            sink.reliable_pending.len(),
            3,
            "reliable deliveries must be held, not dropped"
        );
        assert_eq!(
            sink.data_capacity(),
            0,
            "capacity reported to the core must account for what is held"
        );

        // The application drains; every held message comes out, in order.
        let mut delivered = Vec::new();
        for _ in 0..data_cap {
            rx.try_recv().expect("buffered data event");
        }
        for _ in 0..3 {
            sink.flush_reliable();
            match rx.try_recv() {
                Ok(NodeEvent::MessageReceived { sequence, .. }) => delivered.push(sequence),
                other => panic!("expected a held MessageReceived, got {other:?}"),
            }
        }
        assert_eq!(
            delivered,
            vec![0, 1, 2],
            "held messages must keep the sender's sequence order"
        );
        assert!(sink.reliable_pending.is_empty(), "nothing left held");
    }

    /// #280: a reliable delivery that arrives while earlier ones are still held
    /// queues behind them even if the data plane has room again, so the
    /// application never sees a channel's messages out of order.
    #[tokio::test]
    async fn held_reliable_deliveries_keep_their_order_ahead_of_new_ones() {
        let (mut sink, mut rx) = sink_and_receiver(16, 1);

        let msg = |seq: u16| NodeEvent::MessageReceived {
            link_id: LinkId::new([0x22; 16]),
            msgtype: 7,
            sequence: seq,
            data: vec![seq as u8],
        };

        sink.emit(msg(0)); // takes the single slot
        sink.emit(msg(1)); // held
        rx.try_recv().expect("seq 0");
        // Room exists again, but seq 1 is still held: seq 2 must not overtake.
        sink.emit(msg(2));

        let mut seen = Vec::new();
        while seen.len() < 2 {
            sink.flush_reliable();
            match rx.try_recv() {
                Ok(NodeEvent::MessageReceived { sequence, .. }) => seen.push(sequence),
                other => panic!("expected MessageReceived, got {other:?}"),
            }
        }
        assert_eq!(seen, vec![1, 2], "held message must precede the newer one");
    }

    /// The property emoore's unbounded channel broke: the DATA plane must stay
    /// bounded and drop under load rather than grow without limit. Emitting
    /// far more data events than the data capacity, with no concurrent drain,
    /// must leave at most `data_cap` buffered.
    #[tokio::test]
    async fn data_plane_stays_bounded_and_drops_under_load() {
        let data_cap = 8;
        let (mut sink, mut rx) = sink_and_receiver(16, data_cap);

        let burst = data_cap * 8;
        for i in 0..burst {
            sink.emit(NodeEvent::PacketReceived {
                destination: leviculum_core::DestinationHash::new([0x11; 16]),
                data: vec![i as u8],
                interface_index: i,
            });
        }

        let mut count = 0;
        while let Ok(ev) = rx.try_recv() {
            assert!(
                matches!(ev, NodeEvent::PacketReceived { .. }),
                "only data events expected"
            );
            count += 1;
        }
        assert_eq!(
            count, data_cap,
            "data plane must be bounded at its capacity (backpressure preserved)"
        );
    }

    /// Overflowing the bounded control channel must be VISIBLE: the dropped
    /// events are counted and surfaced as a single
    /// `ControlPlaneOverflow {{ dropped_count }}`, ahead of the events still
    /// queued, and the counter resets after delivery.
    #[tokio::test]
    async fn control_overflow_delivers_visible_marker() {
        let cap = 4;
        let (mut sink, mut rx) = sink_and_receiver(cap, 4);

        // Fill the control channel to capacity (all delivered)...
        for i in 0..cap {
            sink.emit(path_found(i));
        }
        // ...then emit three more that cannot fit: dropped and counted.
        let dropped = 3usize;
        for i in 0..dropped {
            sink.emit(path_found(100 + i));
        }

        // The loss is reported before the backlog: the dropped events are
        // newer than everything queued, and an alarm behind a full queue is
        // one a saturated node never reaches.
        match rx.try_recv() {
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count }) => {
                assert_eq!(
                    dropped_count, dropped as u64,
                    "marker must report exactly the number of dropped control events"
                );
            }
            other => panic!("expected ControlPlaneOverflow {{{dropped}}}, got {other:?}"),
        }

        // The queued events are still all there, in order, behind the marker.
        for i in 0..cap {
            match rx.try_recv() {
                Ok(NodeEvent::PathFound {
                    interface_index, ..
                }) => assert_eq!(interface_index, i, "queued events keep their order"),
                other => panic!("expected the queued PathFound {i}, got {other:?}"),
            }
        }

        // Counter reset: no spurious second marker.
        sink.emit(path_found(201));
        assert!(matches!(
            rx.try_recv(),
            Ok(NodeEvent::PathFound {
                interface_index: 201,
                ..
            })
        ));
        assert!(
            rx.try_recv().is_err(),
            "no second overflow marker after the count was reset"
        );
    }

    /// Codeberg #419, the field shape: a consumer that never drains at all.
    ///
    /// lnpnd built its node with events enabled, never took the receiver and
    /// read its events off the core-processor tap instead. The control plane
    /// filled to capacity and stayed there, so every further announce was
    /// dropped — 466 of them in 26 minutes — and the old marker, which was
    /// enqueued only behind an event that had just proved the channel had
    /// room, could never be sent. The report must not depend on the channel
    /// having room, because the report exists precisely when it has none.
    #[tokio::test]
    async fn a_never_draining_consumer_is_still_told_what_it_lost() {
        let cap = 4;
        let (mut sink, mut rx) = sink_and_receiver(cap, 4);

        // Fill it, then keep pushing into a channel nobody has touched.
        for i in 0..cap + 10 {
            sink.emit(path_found(i));
        }

        match rx.try_recv() {
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count }) => assert_eq!(
                dropped_count, 10,
                "every event the full channel refused must be reported"
            ),
            other => panic!("expected ControlPlaneOverflow, got {other:?}"),
        }
    }

    /// Codeberg #419, the other half of the same hole: a consumer that is
    /// alive but slow, freeing one slot at a time.
    ///
    /// The old marker needed TWO free slots in a row — one for the event
    /// that proved there was room, one for the marker behind it — so a
    /// consumer draining at the rate events arrive kept losing them in
    /// silence. One freed slot must be enough to learn of the loss.
    #[tokio::test]
    async fn a_consumer_that_frees_one_slot_at_a_time_learns_of_the_loss() {
        let cap = 4;
        let (mut sink, mut rx) = sink_and_receiver(cap, 4);
        // Spacing is a separate rule, tested separately; this test is about
        // whether one freed slot is enough for the report to exist at all.
        rx.overflow_marker_interval = Duration::ZERO;

        for i in 0..cap {
            sink.emit(path_found(i));
        }
        for i in 0..3 {
            sink.emit(path_found(100 + i));
        }

        // One slot freed, immediately taken by the next arrival: the channel
        // is full again and has never had room for a marker.
        assert!(matches!(
            rx.try_recv(),
            Ok(NodeEvent::ControlPlaneOverflow { .. })
        ));
        assert!(matches!(rx.try_recv(), Ok(NodeEvent::PathFound { .. })));
        sink.emit(path_found(200));
        for i in 0..2 {
            sink.emit(path_found(300 + i));
        }

        match rx.try_recv() {
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count }) => assert_eq!(
                dropped_count, 2,
                "the second report covers exactly the drops since the first"
            ),
            other => panic!("expected a second ControlPlaneOverflow, got {other:?}"),
        }
    }

    /// The report is spaced, not repeated per `recv`: a plane that stays full
    /// must not bury its consumer in markers, or the alarm becomes the flood
    /// and the events underneath never come out. Drops during the quiet
    /// window are kept and reported by the next marker, so the count stays
    /// exact.
    #[tokio::test]
    async fn the_overflow_report_is_spaced_and_loses_no_count() {
        let cap = 2;
        let (mut sink, mut rx) = sink_and_receiver(cap, 2);
        // Production spacing for the first half of the test.
        rx.overflow_marker_interval = Duration::from_secs(3600);

        for i in 0..cap + 5 {
            sink.emit(path_found(i));
        }
        assert!(matches!(
            rx.try_recv(),
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count: 5 })
        ));

        // More drops inside the window: no second marker, the queued events
        // come out instead.
        for i in 0..4 {
            sink.emit(path_found(400 + i));
        }
        assert!(
            matches!(rx.try_recv(), Ok(NodeEvent::PathFound { .. })),
            "inside the spacing window the consumer gets events, not markers"
        );

        // Window over: the marker returns, carrying every drop since.
        rx.overflow_marker_interval = Duration::ZERO;
        match rx.try_recv() {
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count }) => assert_eq!(
                dropped_count, 4,
                "drops suppressed by the spacing window are reported, not lost"
            ),
            other => panic!("expected the deferred ControlPlaneOverflow, got {other:?}"),
        }
    }

    /// A loss counted just before the planes close is still reported: the
    /// spacing window has nothing left to protect once the stream is ending,
    /// so the terminal path hands out the marker regardless.
    #[tokio::test]
    async fn a_last_loss_is_reported_before_the_stream_ends() {
        let cap = 2;
        let (mut sink, mut rx) = sink_and_receiver(cap, 2);
        rx.overflow_marker_interval = Duration::from_secs(3600);

        for i in 0..cap + 3 {
            sink.emit(path_found(i));
        }
        // First marker consumes the spacing window...
        assert!(matches!(
            rx.try_recv(),
            Ok(NodeEvent::ControlPlaneOverflow { dropped_count: 3 })
        ));
        for _ in 0..cap {
            assert!(matches!(rx.try_recv(), Ok(NodeEvent::PathFound { .. })));
        }
        // ...and these drops fall inside it.
        for i in 0..2 {
            sink.emit(path_found(500 + i));
        }
        for i in 0..2 {
            sink.emit(path_found(600 + i));
        }
        drop(sink);

        // Drain whatever landed, then the stream ends — but not before the
        // outstanding count is reported.
        let mut last = None;
        while let Some(ev) = rx.recv().await {
            last = Some(ev);
        }
        match last {
            Some(NodeEvent::ControlPlaneOverflow { dropped_count }) => assert_eq!(
                dropped_count, 2,
                "the closing marker reports the drops the window had held back"
            ),
            other => panic!("expected a closing ControlPlaneOverflow, got {other:?}"),
        }
    }

    /// Strict priority: a backlog of data events must never delay a control
    /// event. With both planes non-empty, `recv` returns control first.
    #[tokio::test]
    async fn control_plane_drained_before_data_plane() {
        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        // Queue data first, then a single control event.
        for i in 0..4 {
            sink.emit(NodeEvent::PacketReceived {
                destination: leviculum_core::DestinationHash::new([0x22; 16]),
                data: vec![i as u8],
                interface_index: i,
            });
        }
        sink.emit(path_found(7));

        // Despite arriving last, the control event is delivered first.
        match rx.recv().await {
            Some(NodeEvent::PathFound {
                interface_index: 7, ..
            }) => {}
            other => panic!("control event must come first, got {other:?}"),
        }
        // Then the data backlog follows.
        for i in 0..4 {
            match rx.recv().await {
                Some(NodeEvent::PacketReceived {
                    interface_index, ..
                }) => assert_eq!(interface_index, i),
                other => panic!("expected data #{i}, got {other:?}"),
            }
        }
    }

    /// Regression: the node's timer-driven event loop (`sleep_until`) and
    /// interface timers must work even when the *embedding* runtime was built
    /// without `enable_time()` — the PyO3/edge case that previously panicked
    /// the event-loop task on its first poll. The node owns its own
    /// time-enabled, single-worker runtime, so `start()` is independent of how
    /// the host configured its runtime.
    #[test]
    fn event_loop_survives_host_runtime_without_time_driver() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .enable_transport(true)
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync");

        // Host runtime deliberately WITHOUT enable_time() (IO only) — mirrors an
        // embedder that built its runtime without timers.
        let host = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("host runtime");
        host.block_on(async {
            node.start().await.expect("start");
            // Let the event loop tick on the node's own runtime. OS sleep — the
            // host runtime has no timer to drive a tokio sleep.
            std::thread::sleep(std::time::Duration::from_millis(250));
            // Pre-fix the event loop panicked on its first `sleep_until` poll,
            // so its JoinHandle resolved to a JoinError and stop() returned Err.
            node.stop()
                .await
                .expect("stop — event loop must not have panicked");
        });
    }

    /// Regression for the runtime-cleanup-on-error path: when interface init
    /// fails *after* the node runtime is built, start() must return the error —
    /// not panic by blocking-dropping the Runtime inside the host's async
    /// context.
    #[test]
    fn start_surfaces_interface_init_error_without_panicking() {
        // Occupy a port so the node's TCP server bind fails during init.
        let occupied = std::net::TcpListener::bind("127.0.0.1:0").expect("bind probe");
        let busy: std::net::SocketAddr = occupied.local_addr().expect("local_addr");

        let td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .enable_transport(true)
            .add_tcp_server(busy)
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync");

        let host = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("host runtime");
        host.block_on(async {
            // Pre-fix this panicked (blocking Runtime drop in async context);
            // post-fix it returns the bind error cleanly.
            let result = node.start().await;
            assert!(
                result.is_err(),
                "start() should surface the TCP bind failure, got {result:?}"
            );
        });
    }

    /// Regression for the `Drop` teardown path: dropping a started node from
    /// *inside* another runtime's async context must not panic. emoore's
    /// other tests exercise the `stop()` teardown; this one drops the node
    /// without calling `stop()`, so the node's owned `Runtime` is torn down by
    /// the `Drop` impl. A blocking `Runtime` drop inside an async context
    /// panics; the `Drop` impl uses `shutdown_background()` to avoid it.
    #[test]
    fn node_drops_cleanly_within_host_runtime_async_context() {
        let host = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("host runtime");
        host.block_on(async {
            let td = tempfile::tempdir().expect("tempdir");
            let mut node = ReticulumNodeBuilder::new()
                .enable_transport(true)
                .storage_path(td.path().to_path_buf())
                .build_sync()
                .expect("build_sync");
            node.start().await.expect("start");
            // Drop the live node (and its owned runtime) here, inside the host
            // runtime's async context. Pre-fix the blocking Runtime drop panicked;
            // post-fix `Drop`'s shutdown_background() returns without blocking.
            drop(node);
        });
    }

    /// Runtime attach/detach through the shared builder: `spawn_interface`
    /// brings up a UDP interface on a running node and `remove_interface` tears
    /// it back down, both reflected in `interface_stats`. Guards the universal
    /// build path and the remove-by-id teardown.
    #[test]
    fn spawn_and_remove_interface_round_trip() {
        let td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .enable_transport(true)
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync");

        let host = tokio::runtime::Builder::new_current_thread()
            .enable_io()
            .build()
            .expect("host runtime");
        host.block_on(async {
            node.start().await.expect("start");

            let cfg = crate::config::InterfaceConfig {
                interface_type: "UDPInterface".to_string(),
                enabled: true,
                listen_ip: Some("127.0.0.1".to_string()),
                listen_port: Some(0),
                forward_ip: Some("127.0.0.1".to_string()),
                forward_port: Some(37000),
                ..Default::default()
            };
            let ids = node.spawn_interface(cfg).expect("spawn_interface");
            assert_eq!(ids.len(), 1, "UDP is a single-handle interface");
            let name = format!("udp_{}", ids[0].0);

            // The node's own runtime drives registration; block the host thread.
            std::thread::sleep(std::time::Duration::from_millis(150));
            assert!(
                node.interface_stats().iter().any(|s| s.name == name),
                "attached interface must appear in interface_stats"
            );

            node.remove_interface(ids[0]).expect("remove_interface");
            std::thread::sleep(std::time::Duration::from_millis(150));
            assert!(
                node.interface_stats().iter().all(|s| s.name != name),
                "removed interface must be gone from interface_stats"
            );

            node.stop().await.expect("stop");
        });
    }

    #[test]
    fn test_reticulum_node_builder_creates_node() {
        let td = tempfile::tempdir().expect("tempdir");
        let node = ReticulumNodeBuilder::new()
            .enable_transport(true)
            .storage_path(td.path().to_path_buf())
            .build_sync()
            .expect("build_sync failed");

        assert!(node.is_transport_enabled());
        assert!(!node.is_running());
        assert_eq!(node.path_count(), 0);

        let fake_hash = leviculum_core::DestinationHash::new([0xFF; 16]);
        assert!(!node.has_path(&fake_hash));
        assert!(node.hops_to(&fake_hash).is_none());
    }

    /// push_retry_with_warn inserts an entry into the `warned` set
    /// the first time queue depth reaches RETRY_QUEUE_DEPTH_WARN.
    /// Subsequent pushes beyond the threshold do NOT re-insert.
    #[test]
    fn push_retry_warns_once_when_crossing_warn_depth() {
        let mut q: RetryQueue = VecDeque::new();
        let mut warned: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        let mut max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        // Fill up to one below the warn threshold → never warns.
        for _ in 0..(RETRY_QUEUE_DEPTH_WARN - 1) {
            push_retry_with_warn(
                &mut q,
                1,
                "test-peer",
                RetryFrame::untagged(vec![0u8; 8]),
                &mut warned,
                &mut max_depth,
            );
        }
        assert!(
            !warned.contains(&1),
            "below-threshold depth must not trigger warn"
        );
        // Push one more → crosses threshold.
        push_retry_with_warn(
            &mut q,
            1,
            "test-peer",
            RetryFrame::untagged(vec![0u8; 8]),
            &mut warned,
            &mut max_depth,
        );
        assert!(
            warned.contains(&1),
            "reaching RETRY_QUEUE_DEPTH_WARN must trigger warn"
        );
        // Push past threshold → already warned, set membership unchanged (idempotent).
        push_retry_with_warn(
            &mut q,
            1,
            "test-peer",
            RetryFrame::untagged(vec![0u8; 8]),
            &mut warned,
            &mut max_depth,
        );
        assert!(warned.contains(&1));
        assert_eq!(warned.len(), 1, "no duplicate entries");
    }

    /// Clearing the warned flag (as dispatch_output does after the
    /// retain loop) allows a future re-crossing of the warn depth
    /// to re-emit.
    #[test]
    fn push_retry_rewarns_after_queue_drains_below_warn_depth() {
        let mut q: RetryQueue = VecDeque::new();
        let mut warned: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        let mut max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        for _ in 0..RETRY_QUEUE_DEPTH_WARN {
            push_retry_with_warn(
                &mut q,
                2,
                "test-peer",
                RetryFrame::untagged(vec![0u8; 8]),
                &mut warned,
                &mut max_depth,
            );
        }
        assert!(warned.contains(&2));
        // Drain below the warn threshold (simulate: clear queue,
        // clear warned per the retain-clause in dispatch_output).
        q.clear();
        warned.retain(|idx| {
            let _ = idx;
            // Mirror dispatch_output's clause:
            // keep only if queue.len() >= RETRY_QUEUE_DEPTH_WARN
            false // queue is empty now
        });
        assert!(!warned.contains(&2));
        // Rebuild to threshold → warn re-emitted.
        for _ in 0..RETRY_QUEUE_DEPTH_WARN {
            push_retry_with_warn(
                &mut q,
                2,
                "test-peer",
                RetryFrame::untagged(vec![0u8; 8]),
                &mut warned,
                &mut max_depth,
            );
        }
        assert!(warned.contains(&2));
    }

    /// max_depth is monotonic and tracks the high-watermark per
    /// interface index.
    #[test]
    fn push_retry_tracks_monotonic_max_depth() {
        let mut q: RetryQueue = VecDeque::new();
        let mut warned: std::collections::BTreeSet<usize> = std::collections::BTreeSet::new();
        let mut max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        for _ in 0..5 {
            push_retry_with_warn(
                &mut q,
                3,
                "test-peer",
                RetryFrame::untagged(vec![0u8; 4]),
                &mut warned,
                &mut max_depth,
            );
        }
        assert_eq!(max_depth.get(&3), Some(&5));
        // Drain the queue manually; max_depth must NOT regress.
        q.clear();
        // A single push after drain puts len=1, watermark stays at 5.
        push_retry_with_warn(
            &mut q,
            3,
            "test-peer",
            RetryFrame::untagged(vec![0u8; 4]),
            &mut warned,
            &mut max_depth,
        );
        assert_eq!(max_depth.get(&3), Some(&5), "watermark must be monotonic");
        // Re-fill past the old watermark → grows.
        for _ in 0..10 {
            push_retry_with_warn(
                &mut q,
                3,
                "test-peer",
                RetryFrame::untagged(vec![0u8; 4]),
                &mut warned,
                &mut max_depth,
            );
        }
        assert_eq!(max_depth.get(&3), Some(&11));
    }

    /// compute_retry_wake_deadline_ms returns `None` when every retry
    /// queue is empty, no wake needed.
    #[tokio::test(flavor = "current_thread")]
    async fn compute_retry_wake_none_when_queues_empty() {
        let registry = InterfaceRegistry::new();
        let retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        assert_eq!(
            compute_retry_wake_deadline_ms(&retry_queues, &registry, 1_000),
            None
        );
    }

    /// Queues with a ready head → return None so the caller doesn't
    /// sleep (drain would already happen on the next normal tick).
    #[tokio::test(flavor = "current_thread")]
    async fn compute_retry_wake_none_when_any_head_ready() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let mut registry = InterfaceRegistry::new();
        let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(0),
                name: "ready".into(),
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
            credit: None, // always-ready
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });
        let mut retry_queues = BTreeMap::new();
        retry_queues
            .entry(0usize)
            .or_insert_with(VecDeque::new)
            .push_back(RetryFrame::untagged(vec![1, 2, 3]));
        assert_eq!(
            compute_retry_wake_deadline_ms(&retry_queues, &registry, 1_000),
            None,
            "ready interface should short-circuit to None"
        );
        // Silence unused-import warning on non-LoRa path.
        let _ = AirtimeCredit::new(125_000, 10, 8, 18, 500);
    }

    /// When a queue head is NOT ready, return the MINIMUM over all
    /// not-ready heads' slot times.
    #[tokio::test(flavor = "current_thread")]
    async fn compute_retry_wake_returns_min_future_slot() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let mut registry = InterfaceRegistry::new();
        let now_ms = 1_000;

        // Two LoRa handles with different saturation, both have
        // not-ready heads; the earlier slot should win.
        for (idx, payload_charge) in [(0usize, 500u32), (1usize, 100u32)] {
            let mut credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
            credit.try_charge(payload_charge, now_ms).unwrap();
            let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(4);
            let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
            registry.register(InterfaceHandle {
                next_tag: None,
                egress: Default::default(),
                info: InterfaceInfo {
                    transit: true,
                    id: InterfaceId(idx),
                    name: format!("lora-{idx}"),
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
                credit: Some(Arc::new(Mutex::new(credit))),
                ready: crate::interfaces::ReadySignal::ready_immediate(),
                teardown: None,
            });
        }
        // Both queues carry a full-MTU packet, both heads are
        // definitely not-ready because the buckets were charged at
        // different magnitudes.
        let mut retry_queues = BTreeMap::new();
        retry_queues
            .entry(0usize)
            .or_insert_with(VecDeque::new)
            .push_back(RetryFrame::untagged(vec![0u8; 500]));
        retry_queues
            .entry(1usize)
            .or_insert_with(VecDeque::new)
            .push_back(RetryFrame::untagged(vec![0u8; 500]));

        let iface0_slot = {
            let handles = registry.handles();
            use leviculum_core::traits::Interface;
            handles[0].next_slot_ms(500, now_ms)
        };
        let iface1_slot = {
            let handles = registry.handles();
            use leviculum_core::traits::Interface;
            handles[1].next_slot_ms(500, now_ms)
        };
        let expected_min = iface0_slot.min(iface1_slot);
        assert!(expected_min > now_ms);

        assert_eq!(
            compute_retry_wake_deadline_ms(&retry_queues, &registry, now_ms),
            Some(expected_min)
        );
    }

    /// drain_retry_queues honors next_slot_ms. A ready interface
    /// drains its packet; a saturated interface leaves the packet at
    /// the queue front.
    #[tokio::test(flavor = "current_thread")]
    async fn drain_retry_queues_skips_saturated_and_drains_ready() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let mut registry = InterfaceRegistry::new();

        // LoRa handle (iface_idx=1), saturated bucket.
        let mut saturated = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        saturated.try_charge(500, 0).unwrap();
        let (_li, l_inc_rx) = tokio::sync::mpsc::channel(4);
        let (l_out_tx, mut l_out_rx) = tokio::sync::mpsc::channel(4);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(1),
                name: "lora".into(),
                hw_mtu: Some(500),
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
            incoming: l_inc_rx,
            outgoing: l_out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: Some(Arc::new(Mutex::new(saturated))),
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });

        // Plain handle (iface_idx=2), credit = None (always ready).
        let (_pi, p_inc_rx) = tokio::sync::mpsc::channel(4);
        let (p_out_tx, mut p_out_rx) = tokio::sync::mpsc::channel(4);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(2),
                name: "plain".into(),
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
            incoming: p_inc_rx,
            outgoing: p_out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });

        // Queue one packet on each interface.
        let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        retry_queues
            .entry(1)
            .or_default()
            .push_back(RetryFrame::untagged(vec![0xAA; 100]));
        retry_queues
            .entry(2)
            .or_default()
            .push_back(RetryFrame::untagged(vec![0xBB; 100]));

        drain_retry_queues(&mut retry_queues, &mut registry, 0);

        // Saturated LoRa: packet still at front.
        assert_eq!(retry_queues.get(&1).map(|q| q.len()), Some(1));
        // Plain: packet drained.
        assert_eq!(retry_queues.get(&2).map(|q| q.len()), Some(0));
        // And the plain interface's outgoing channel received the packet.
        assert!(p_out_rx.try_recv().is_ok());
        // Saturated: nothing went to outgoing.
        assert!(l_out_rx.try_recv().is_err());
    }

    /// A ready interface (no credit) drains repeatedly across retries.
    #[tokio::test(flavor = "current_thread")]
    async fn drain_retry_queues_drains_all_ready_packets() {
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let mut registry = InterfaceRegistry::new();
        let (_pi, p_inc_rx) = tokio::sync::mpsc::channel(4);
        let (p_out_tx, mut p_out_rx) = tokio::sync::mpsc::channel(4);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(0),
                name: "tcp".into(),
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
            incoming: p_inc_rx,
            outgoing: p_out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });
        let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        let queue = retry_queues.entry(0).or_default();
        queue.push_back(RetryFrame::untagged(vec![1, 2, 3]));
        queue.push_back(RetryFrame::untagged(vec![4, 5, 6]));
        queue.push_back(RetryFrame::untagged(vec![7, 8, 9]));

        drain_retry_queues(&mut retry_queues, &mut registry, 0);

        assert_eq!(retry_queues.get(&0).map(|q| q.len()), Some(0));
        let mut received = 0;
        while p_out_rx.try_recv().is_ok() {
            received += 1;
        }
        assert_eq!(received, 3);
    }

    /// push_interface_state copies per-interface next_slot_ms into
    /// Transport's backchannel. Build a synthetic registry with one
    /// LoRa (saturated bucket → future slot) and one non-LoRa (default
    /// → now_ms), run the push, assert Transport reflects both.
    #[tokio::test(flavor = "current_thread")]
    async fn push_interface_state_mirrors_per_handle_values() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;
        use std::sync::atomic::Ordering;
        let _ = Ordering::Relaxed; // silences unused-import on minor builds

        // Minimal StdNodeCore in Arc<Mutex>.
        let tmp = tempfile::Builder::new()
            .prefix("bug3-phase2a-c3-test-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = leviculum_core::node::NodeCoreBuilder::new()
                .enable_transport(true)
                .build(
                    rand_core::OsRng,
                    SystemClock::new(),
                    crate::storage::Storage::new(&tmp).unwrap(),
                );
            Arc::new(Mutex::new(node))
        };

        // Construct two synthetic handles directly. Channel receivers
        // are dropped at end of test, that's fine since we don't call
        // try_send here, only next_slot_ms (which is &self).
        let mut registry = InterfaceRegistry::new();

        let (_lora_inc_tx, lora_inc_rx) = tokio::sync::mpsc::channel(4);
        let (lora_out_tx, _lora_out_rx) = tokio::sync::mpsc::channel(4);
        let mut lora_credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        // Exhaust to guarantee earliest_fit_time > 0.
        lora_credit.try_charge(500, 0).unwrap();
        let lora_handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(1),
                name: "lora-test".into(),
                hw_mtu: Some(500),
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
            incoming: lora_inc_rx,
            outgoing: lora_out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: Some(Arc::new(Mutex::new(lora_credit))),
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        };

        let (_plain_inc_tx, plain_inc_rx) = tokio::sync::mpsc::channel(4);
        let (plain_out_tx, _plain_out_rx) = tokio::sync::mpsc::channel(4);
        let plain_handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(2),
                name: "plain-test".into(),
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
            incoming: plain_inc_rx,
            outgoing: plain_out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        };
        registry.register(lora_handle);
        registry.register(plain_handle);

        // Run the push.
        push_interface_state(&mut registry, &core);

        // LoRa (idx=1, saturated): slot must be in the future relative to now_ms.
        let now_ms = core.lock().unwrap().now_ms();
        let lora_slot = core.lock().unwrap().next_slot_ms_for_interface(1, now_ms);
        assert!(
            lora_slot > now_ms,
            "saturated LoRa should map to future slot, got {lora_slot} vs now {now_ms}"
        );
        // Plain (idx=2, no credit): not deferred — its slot is "now or already
        // past", never a future slot like the saturated LoRa above. We assert
        // `<= now_ms` rather than `== now_ms`: `push_interface_state` records the
        // slot against the `now_ms()` it read internally, which can be an
        // earlier millisecond than the one this line reads on a fast runner, so
        // exact equality raced. The invariant that matters is no future deferral.
        let plain_slot = core.lock().unwrap().next_slot_ms_for_interface(2, now_ms);
        assert!(
            plain_slot <= now_ms,
            "non-LoRa must not be deferred to a future slot, got {plain_slot} vs now {now_ms}"
        );
    }

    /// One LoRa-Serial handle at SF7 → Transport's
    /// announce_jitter_max_ms() reflects the SF7 airtime (which at
    /// 500 B is well below 167 ms, so the legacy 500 ms floor wins).
    /// Verifies the airtime push runs and the helper composes
    /// correctly. Use SF10 for a value the helper actually amplifies.
    #[tokio::test(flavor = "current_thread")]
    async fn push_interface_state_pushes_max_airtime_for_lora() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let tmp = tempfile::Builder::new()
            .prefix("bug19-a2-test-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = leviculum_core::node::NodeCoreBuilder::new()
                .enable_transport(true)
                .build(
                    rand_core::OsRng,
                    SystemClock::new(),
                    crate::storage::Storage::new(&tmp).unwrap(),
                );
            Arc::new(Mutex::new(node))
        };

        let mut registry = InterfaceRegistry::new();
        let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        let credit = AirtimeCredit::new(125_000, 10, 8, 18, 500);
        let expected_airtime = credit.max_airtime_ms();
        let handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(1),
                name: "lora-sf10".into(),
                hw_mtu: Some(500),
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
            credit: Some(Arc::new(Mutex::new(credit))),
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        };
        registry.register(handle);

        push_interface_state(&mut registry, &core);

        let jitter = core.lock().unwrap().announce_jitter_max_ms();
        assert_eq!(
            jitter,
            (3 * expected_airtime).max(500),
            "jitter window should track SF10 airtime"
        );
    }

    /// A non-LoRa registry leaves the airtime map empty; the helper
    /// returns the legacy floor.
    #[tokio::test(flavor = "current_thread")]
    async fn push_interface_state_skips_airtime_for_non_lora() {
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let tmp = tempfile::Builder::new()
            .prefix("bug19-a2-non-lora-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = leviculum_core::node::NodeCoreBuilder::new()
                .enable_transport(true)
                .build(
                    rand_core::OsRng,
                    SystemClock::new(),
                    crate::storage::Storage::new(&tmp).unwrap(),
                );
            Arc::new(Mutex::new(node))
        };

        let mut registry = InterfaceRegistry::new();
        let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        let handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(2),
                name: "tcp-test".into(),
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
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        };
        registry.register(handle);

        push_interface_state(&mut registry, &core);

        let jitter = core.lock().unwrap().announce_jitter_max_ms();
        assert_eq!(jitter, 500, "no LoRa interface ⇒ legacy floor");
    }

    /// Reconfiguring the bucket's radio params (SF7 → SF10) is picked
    /// up on the next push. Mirrors the live `send_radio_config` flow:
    /// the bucket's `update_radio_params` swaps params atomically; the
    /// next dispatch tick mirrors the new airtime into Transport.
    #[tokio::test(flavor = "current_thread")]
    async fn push_interface_state_picks_up_runtime_radio_reconfig() {
        use crate::interfaces::airtime::AirtimeCredit;
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        use leviculum_core::transport::InterfaceId;

        let tmp = tempfile::Builder::new()
            .prefix("bug19-a2-reconfig-")
            .tempdir()
            .unwrap();
        let core: Arc<Mutex<StdNodeCore>> = {
            let node = leviculum_core::node::NodeCoreBuilder::new()
                .enable_transport(true)
                .build(
                    rand_core::OsRng,
                    SystemClock::new(),
                    crate::storage::Storage::new(&tmp).unwrap(),
                );
            Arc::new(Mutex::new(node))
        };

        let mut registry = InterfaceRegistry::new();
        let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(4);
        let (out_tx, _out_rx) = tokio::sync::mpsc::channel(4);
        let credit = Arc::new(Mutex::new(AirtimeCredit::new(125_000, 7, 5, 24, 500)));
        let handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(1),
                name: "lora-reconfig".into(),
                hw_mtu: Some(500),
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
            credit: Some(credit.clone()),
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        };
        registry.register(handle);

        push_interface_state(&mut registry, &core);
        let sf7_jitter = core.lock().unwrap().announce_jitter_max_ms();

        credit
            .lock()
            .unwrap()
            .update_radio_params(125_000, 10, 8, 18);
        push_interface_state(&mut registry, &core);
        let sf10_jitter = core.lock().unwrap().announce_jitter_max_ms();

        assert!(
            sf10_jitter > sf7_jitter,
            "SF10 jitter ({sf10_jitter}) must exceed SF7 ({sf7_jitter}) after reconfig"
        );
    }

    /// #126: `link_is_established` / `link_destination` across the link
    /// lifecycle, sans-I/O (never started, packets shuttled by hand):
    /// unknown id → false / None; PENDING link → false (while the raw
    /// presence probe `link_negotiated_mtu(..).is_some()` is already true —
    /// the distinction the accessor exists for) but destination already
    /// known; ACTIVE link → true / Some(dialed dest). The re-key alias leg
    /// (original id after a #66 establishment retry) is pinned by
    /// `rekey_alias_resolved_for_establishment_and_destination_reads` in
    /// leviculum-core, whose rig owns a warpable clock; the driver's
    /// `StdNodeCore` runs on the real-time `SystemClock`, which cannot reach
    /// the ≥12 s establishment timeout in a unit test.
    #[test]
    fn link_accessors_gate_on_established_and_expose_destination() {
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};
        use leviculum_core::{
            Destination, DestinationType, Direction, Identity, LinkId, NoStorage, NodeCoreBuilder,
            ProofStrategy,
        };

        /// Single outbound packet of a tick; panics if not exactly one.
        fn one_packet(output: &TickOutput) -> Vec<u8> {
            let data: Vec<Vec<u8>> = output
                .actions
                .iter()
                .map(|a| match a {
                    Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => {
                        data.clone()
                    }
                })
                .collect();
            assert_eq!(
                data.len(),
                1,
                "expected exactly one outbound packet, got {}",
                data.len()
            );
            data.into_iter().next().unwrap()
        }

        // Responder: bare sans-I/O core owning a link-accepting destination.
        let identity = Identity::generate(&mut rand_core::OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut responder =
            NodeCoreBuilder::new().build(rand_core::OsRng, SystemClock::new(), NoStorage);
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "driverapp",
            &["accessors"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        dest.set_proof_strategy(ProofStrategy::All);
        let dest_hash = *dest.hash();
        responder.register_destination(dest);

        // The driver under test: daemon-mode ReticulumNode, never started.
        let tmp = tempfile::Builder::new()
            .prefix("link-accessors-126-")
            .tempdir()
            .unwrap();
        let core = NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            crate::storage::Storage::new(&tmp).unwrap(),
        );
        let node = ReticulumNode::new(core, Vec::new(), None, false, 60, 4, 4);

        // 1. Unknown id: gate closed, no destination.
        let unknown = LinkId::new([0xEE; 16]);
        assert!(
            !node.link_is_established(&unknown),
            "unknown id must not read as established"
        );
        assert!(
            node.link_destination(&unknown).is_none(),
            "unknown id must have no destination"
        );

        // 2. PENDING link (request not yet answered): the presence probe is
        //    already true and the destination is already known, but the
        //    establishment gate must stay closed.
        let (link_id, _routed, out) = node
            .inner()
            .lock()
            .unwrap()
            .connect(dest_hash, &signing_key)
            .expect("connect");
        assert!(
            node.link_negotiated_mtu(&link_id).is_some(),
            "presence probe must already be true for a pending link"
        );
        assert_eq!(
            node.link_destination(&link_id),
            Some(dest_hash),
            "pending link must already expose the dialed destination"
        );
        assert!(
            !node.link_is_established(&link_id),
            "pending link must not read as established"
        );

        // 3. Establish: request over, proof back.
        let request = one_packet(&out);
        let out = responder.handle_packet(InterfaceId(0), &request);
        let proof = one_packet(&out);
        let out = node
            .inner()
            .lock()
            .unwrap()
            .handle_packet(InterfaceId(0), &proof);
        assert!(
            out.events
                .iter()
                .any(|e| matches!(e, leviculum_core::NodeEvent::LinkEstablished { .. })),
            "proof must establish the link"
        );
        assert!(
            node.link_is_established(&link_id),
            "active link must read as established"
        );
        assert_eq!(
            node.link_destination(&link_id),
            Some(dest_hash),
            "active link must expose the dialed destination"
        );

        // 4. 1346: one link takes its own keepalive, the RTT measured at
        //    establishment notwithstanding; an unknown id takes nothing.
        assert!(!node.set_link_keepalive(&unknown, 230));
        assert!(node.link_keepalive(&unknown).is_none());
        let (rtt_derived, _) = node.link_keepalive(&link_id).expect("live link");
        assert!(
            rtt_derived < 230_000,
            "a local pair's RTT gives {rtt_derived} ms"
        );
        assert!(node.set_link_keepalive(&link_id, 230));
        assert_eq!(node.link_keepalive(&link_id), Some((230_000, 0)));
    }

    // ---- Codeberg #196: the in-driver core processor seam --------------

    /// Test processor: records every event it is handed, and optionally
    /// answers with a canned `TickOutput`.
    #[derive(Default)]
    struct RecordingProcessor {
        seen: Arc<Mutex<Vec<String>>>,
        /// Emitted once, on the first event, as this processor's answer.
        answer: Option<TickOutput>,
        /// Wall-clock burn per event, to exercise the budget report.
        burn: Option<Duration>,
        tick_calls: Arc<AtomicUsize>,
        /// Panic on the first `on_event`, to exercise the unwind guard.
        panic_on_event: bool,
        /// Panic on the first `on_tick`, same.
        panic_on_tick: bool,
    }

    impl CoreProcessor for RecordingProcessor {
        fn on_event(&mut self, _core: &mut StdNodeCore, event: &NodeEvent) -> TickOutput {
            self.seen
                .lock_recover()
                .push(event.variant_name().to_string());
            if self.panic_on_event {
                panic!("consumer bug in on_event");
            }
            if let Some(burn) = self.burn {
                std::thread::sleep(burn);
            }
            self.answer.take().unwrap_or_else(TickOutput::empty)
        }

        fn on_tick(&mut self, _core: &mut StdNodeCore, _now_ms: u64) -> TickOutput {
            self.tick_calls
                .fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            if self.panic_on_tick {
                panic!("consumer bug in on_tick");
            }
            self.answer.take().unwrap_or_else(TickOutput::empty)
        }
    }

    /// Collects `CORE_PROCESSOR_*` structured events off the tracing bus.
    ///
    /// Installed with `set_default`, so it is thread-local: a test that runs
    /// `run_event_tap` on another thread has to install it *there*.
    fn processor_event_probe() -> (
        Arc<Mutex<Vec<String>>>,
        impl tracing::Subscriber + Send + Sync,
    ) {
        use tracing::field::{Field, Visit};
        use tracing_subscriber::layer::SubscriberExt;

        struct Sink(Arc<Mutex<Vec<String>>>);
        impl Visit for Sink {
            fn record_debug(&mut self, _f: &Field, _v: &dyn std::fmt::Debug) {}
            fn record_str(&mut self, f: &Field, v: &str) {
                if f.name() == "event" {
                    self.0.lock_recover().push(v.to_string());
                }
            }
        }

        struct Layer(Arc<Mutex<Vec<String>>>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                event.record(&mut Sink(Arc::clone(&self.0)));
            }
        }

        let seen = Arc::new(Mutex::new(Vec::new()));
        let subscriber = tracing_subscriber::registry().with(Layer(Arc::clone(&seen)));
        (seen, subscriber)
    }

    fn shared_test_core() -> (Arc<Mutex<StdNodeCore>>, tempfile::TempDir) {
        use leviculum_core::node::NodeCoreBuilder;
        let td = tempfile::tempdir().expect("tempdir");
        let core = NodeCoreBuilder::new().enable_transport(true).build(
            rand_core::OsRng,
            SystemClock::new(),
            crate::storage::Storage::new(td.path()).unwrap(),
        );
        (Arc::new(Mutex::new(core)), td)
    }

    fn packet_received(i: usize) -> NodeEvent {
        NodeEvent::PacketReceived {
            destination: leviculum_core::DestinationHash::new([0xCD; 16]),
            data: vec![i as u8],
            interface_index: i,
        }
    }

    /// Register an interface whose outgoing frames the test can read back.
    fn registry_with_readable_iface(
        registry: &mut InterfaceRegistry,
        id: usize,
    ) -> mpsc::Receiver<crate::interfaces::OutgoingPacket> {
        use crate::interfaces::{InterfaceCounters, InterfaceHandle, InterfaceInfo};
        let (_inc_tx, inc_rx) = mpsc::channel(4);
        let (out_tx, out_rx) = mpsc::channel(8);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(id),
                name: "test/readable".into(),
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
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });
        out_rx
    }

    /// The peer's datagrams have streams make room for a call; nothing else that
    /// comes over a link does (+ciris).
    #[tokio::test(flavor = "current_thread")]
    async fn a_datagram_from_a_peer_is_heard_as_a_call() {
        let (core, _td) = shared_test_core();
        let egress = crate::egress::EgressScheduler::new();
        let hub = crate::bulk::Hub::new(Arc::clone(&core), Arc::clone(&egress));
        let mut registry = InterfaceRegistry::with_egress(egress).with_bulk(Arc::clone(&hub));
        let link_id = leviculum_core::LinkId::new([3; 16]);
        let packet = NodeEvent::LinkDataReceived {
            link_id,
            data: vec![1],
        };
        let datagram = NodeEvent::LinkDatagramReceived {
            link_id,
            sequence: 0,
            data: vec![1],
        };
        for (event, is_call) in [(packet, false), (datagram, true)] {
            let mut output = TickOutput::empty();
            output.events.push(event);
            dispatch_output(
                output,
                &mut registry,
                None,
                &core,
                &mut BTreeMap::new(),
                &mut std::collections::BTreeSet::new(),
                &mut BTreeMap::new(),
                &BTreeMap::new(),
                None,
                None,
                None,
                &mut BTreeMap::new(),
                &CompletionRegistry::new(),
                &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
                &PlaneCounters::default(),
                &mut BTreeMap::new(),
                None,
                &mut tokio::time::Instant::now(),
            );
            assert_eq!(hub.has_heard_call(), is_call);
        }
    }

    /// Constraint 2 of Codeberg #196, demonstrated rather than asserted from
    /// the code: the processor must observe an event that the lossy sink DROPS
    /// in the same run.
    ///
    /// `PacketReceived` is `EventClass::Data`, so a full data plane discards it
    /// silently — that is the designed backpressure (#71). For LXMF it is also
    /// how a message *arrives*, with nothing underneath to retransmit it. Three
    /// of them go into a data plane with room for one: the sink delivers one,
    /// and the tap sees all three.
    #[tokio::test(flavor = "current_thread")]
    async fn processor_tap_sees_the_data_event_the_lossy_sink_drops() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let processor = RecordingProcessor {
            seen: Arc::clone(&seen),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        for i in 0..3 {
            output.events.push(packet_received(i));
        }

        // Data plane of capacity 1, never drained during dispatch.
        let (mut sink, mut rx) = sink_and_receiver(8, 1);
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        let mut delivered = 0;
        while rx.try_recv().is_ok() {
            delivered += 1;
        }

        assert_eq!(
            delivered, 1,
            "the data plane has room for one; the sink must drop the other two"
        );
        assert_eq!(
            seen.lock_recover().len(),
            3,
            "the tap sits ahead of classification, so it must see all three — \
             including the two the sink dropped in this same run"
        );
    }

    /// The processor's `TickOutput` is transmitted on the driver's own send
    /// path, in the same `dispatch_output` that fed it the event. This is the
    /// mechanism behind constraint 3 (`PacketProofRequested`,
    /// `LinkProofRequested`, `ResourceAdvertised` cannot be deferred to a later
    /// tick); the end-to-end proof over a real interface is the
    /// `core_processor_seam` mvr.
    #[tokio::test(flavor = "current_thread")]
    async fn processor_answer_reaches_the_interface_in_the_same_tick() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let mut out_rx = registry_with_readable_iface(&mut registry, 3);

        let mut answer = TickOutput::empty();
        answer
            .actions
            .push(leviculum_core::transport::Action::SendPacket {
                peer: None,
                iface: InterfaceId(3),
                data: vec![0xEE; 24],
            });
        let processor = RecordingProcessor {
            answer: Some(answer),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output.events.push(NodeEvent::PacketProofRequested {
            packet_hash: [0x11; 32],
            destination_hash: leviculum_core::DestinationHash::new([0xCD; 16]),
            interface_index: 3,
            peer: None,
        });

        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        let frame = out_rx
            .try_recv()
            .expect("the answer must be on the interface before dispatch_output returns");
        assert_eq!(frame.data, vec![0xEE; 24].into());
    }

    /// The recursion bound is one: a processor never sees the events of its own
    /// `TickOutput`. Unbounded here is a node hang, not a bug report.
    #[tokio::test(flavor = "current_thread")]
    async fn processor_does_not_observe_its_own_emitted_events() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();

        // The answer carries an event. If the seam re-entered the tap, the
        // processor would see it — and `LxmfNode::handle_event` emitting on
        // events would then never terminate.
        let mut answer = TickOutput::empty();
        answer.events.push(NodeEvent::InterfaceDown(9));

        let seen = Arc::new(Mutex::new(Vec::new()));
        let processor = RecordingProcessor {
            seen: Arc::clone(&seen),
            answer: Some(answer),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output.events.push(packet_received(0));

        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(
            *seen.lock_recover(),
            vec!["PacketReceived".to_string()],
            "the processor must see the core's event and NOT its own answer's"
        );

        // The answer's event still reaches the application: detaching the tap
        // on the recursive dispatch must not also silence the event sink.
        let mut forwarded = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            forwarded.push(ev.variant_name().to_string());
        }
        assert!(
            forwarded.contains(&"InterfaceDown".to_string()),
            "processor-produced events belong on the application stream: {forwarded:?}"
        );
    }

    /// An empty event list must not take the core lock at all — the tap runs on
    /// every dispatch, including the many that carry only actions.
    #[tokio::test(flavor = "current_thread")]
    async fn processor_is_not_consulted_when_the_tick_carried_no_events() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();

        let seen = Arc::new(Mutex::new(Vec::new()));
        let processor = RecordingProcessor {
            seen: Arc::clone(&seen),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        dispatch_output(
            TickOutput::empty(),
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        assert!(seen.lock_recover().is_empty());
    }

    /// A processor that runs past `PROCESSOR_TICK_BUDGET` is reported. The
    /// bound is observational by necessity: a synchronous `fn` cannot be
    /// preempted, and moving it off-thread would take away the `&mut
    /// StdNodeCore` that is the whole seam.
    #[tokio::test(flavor = "current_thread")]
    async fn processor_over_the_tick_budget_is_reported() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use tracing::field::{Field, Visit};

        #[derive(Default)]
        struct Seen(Arc<AtomicBool>);
        impl Visit for Seen {
            fn record_debug(&mut self, _f: &Field, _v: &dyn std::fmt::Debug) {}
            fn record_str(&mut self, f: &Field, v: &str) {
                if f.name() == "event" && v == "CORE_PROCESSOR_OVER_BUDGET" {
                    self.0.store(true, Ordering::Relaxed);
                }
            }
        }

        struct Layer(Arc<AtomicBool>);
        impl<S: tracing::Subscriber> tracing_subscriber::Layer<S> for Layer {
            fn on_event(
                &self,
                event: &tracing::Event<'_>,
                _ctx: tracing_subscriber::layer::Context<'_, S>,
            ) {
                event.record(&mut Seen(Arc::clone(&self.0)));
            }
        }

        let tripped = Arc::new(AtomicBool::new(false));
        let subscriber = {
            use tracing_subscriber::layer::SubscriberExt;
            tracing_subscriber::registry().with(Layer(Arc::clone(&tripped)))
        };
        let _guard = tracing::subscriber::set_default(subscriber);

        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let processor = RecordingProcessor {
            burn: Some(PROCESSOR_TICK_BUDGET + Duration::from_millis(5)),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output.events.push(packet_received(0));

        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        assert!(
            tripped.load(Ordering::Relaxed),
            "a processor over the {PROCESSOR_TICK_BUDGET:?} budget must emit \
             CORE_PROCESSOR_OVER_BUDGET"
        );
    }

    /// The scheduling half of the merge the split removed, pinned against the
    /// thing it replaced rather than argued.
    ///
    /// Before #196's A fix the timer branch called `TickOutput::merge` and read
    /// `next_deadline_ms` off the result. The merge had to go — it also fed the
    /// processor's events back into the tap, the `/status` responder and the
    /// discovery registry — but the deadline arithmetic was correct and had to
    /// survive verbatim. This drives both the old path and the new one over the
    /// same matrix and asserts they agree, including the boundary cases where
    /// `min()` and `or()` differ.
    #[test]
    fn merged_next_deadline_matches_what_tickoutput_merge_computed() {
        let cases = [None, Some(0_u64), Some(1), Some(500), Some(u64::MAX)];
        for core_ms in cases {
            for processor_ms in cases {
                // The old path, reconstructed exactly: merge, then read.
                let mut merged = TickOutput::empty();
                merged.next_deadline_ms = core_ms;
                let mut tick = TickOutput::empty();
                tick.next_deadline_ms = processor_ms;
                merged.merge(tick);

                assert_eq!(
                    merged_next_deadline(core_ms, processor_ms),
                    merged.next_deadline_ms,
                    "split scheduling diverges from the merge it replaced at \
                     core={core_ms:?} processor={processor_ms:?}"
                );
            }
        }
    }

    /// Finding H: `on_tick`'s `next_deadline_ms` was honoured by the timer
    /// branch while `on_event`'s was read by nobody, so the same field meant
    /// two different things depending on which hook filled it in.
    ///
    /// `dispatch_output` now folds the tap's deadline into the `next_poll`
    /// it is handed (LV-1480; before, it handed it back as a delay).
    #[tokio::test(flavor = "current_thread")]
    async fn a_deadline_from_on_event_reaches_the_driver() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();

        let now_ms = core.lock_recover().now_ms();
        let mut answer = TickOutput::empty();
        answer.next_deadline_ms = Some(now_ms + 40);
        let processor = RecordingProcessor {
            answer: Some(answer),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output.events.push(packet_received(0));

        let far = tokio::time::Instant::now() + Duration::from_secs(3600);
        let mut next_poll = far;
        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut next_poll,
        );
        assert_ne!(
            next_poll, far,
            "the tap asked for a deadline; the driver must be told"
        );
        let delay = next_poll.saturating_duration_since(tokio::time::Instant::now());

        // The clock the delay is measured against is read at the top of
        // dispatch_output, so the answer is 40 ms minus however long the call
        // itself took. Anything at or under 40 ms is the right side of the
        // boundary; a driver that ignored the request would have got `None`.
        assert!(
            delay <= Duration::from_millis(40),
            "delay {delay:?} must be the requested 40 ms, less time already spent"
        );
    }

    /// Finding G: `FramesDropped` is built inside `dispatch_output` and never
    /// passes through `handle_packet`, so the tap's "everything your actions
    /// cause comes back on a later tick" was false for exactly the #25 loss
    /// signal — the one a sender must see to re-send on a fresh link.
    ///
    /// A dead interface (receiver dropped) turns the processor's own
    /// `SendPacket` into a `Disconnected` dispatch error, and the notice must
    /// reach the tap in this same call.
    #[tokio::test(flavor = "current_thread")]
    async fn the_tap_sees_the_frames_dropped_a_send_on_a_dead_interface_caused() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        // Dropping the receiver is what an interface task dying looks like to
        // `try_send`: `Closed` → `InterfaceError::Disconnected`.
        let out_rx = registry_with_readable_iface(&mut registry, 5);
        drop(out_rx);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let processor = RecordingProcessor {
            seen: Arc::clone(&seen),
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output
            .actions
            .push(leviculum_core::transport::Action::SendPacket {
                peer: None,
                iface: InterfaceId(5),
                data: vec![0x77; 16],
            });

        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(
            *seen.lock_recover(),
            vec!["FramesDropped".to_string()],
            "the loss signal #25 exists for must reach the processor that sent \
             the frame"
        );
    }

    /// Finding B: nothing wrapped the hooks, so a panic in third-party consumer
    /// code unwound through the tap's live guard, poisoned the core mutex, and
    /// killed the event loop — while the node kept its event-channel senders,
    /// so a consumer awaiting the stream never saw closure and waited forever.
    ///
    /// The unwind is now caught: the processor is detached for good, the
    /// consumer is told on the control plane, and the node carries on.
    #[tokio::test(flavor = "current_thread")]
    async fn a_panicking_on_event_detaches_the_processor_and_tells_the_consumer() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();

        let (logged, subscriber) = processor_event_probe();
        let _guard = tracing::subscriber::set_default(subscriber);

        let seen = Arc::new(Mutex::new(Vec::new()));
        let processor = RecordingProcessor {
            seen: Arc::clone(&seen),
            panic_on_event: true,
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let mut output = TickOutput::empty();
        output.events.push(packet_received(0));

        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        // The default panic hook would print the backtrace of a panic the test
        // is provoking on purpose; silence it for the duration.
        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );
        std::panic::set_hook(previous_hook);

        assert!(
            !core.is_poisoned(),
            "the unwind must be caught inside the guard's scope, so the core \
             mutex is never poisoned"
        );
        assert!(
            logged
                .lock_recover()
                .contains(&"CORE_PROCESSOR_PANICKED".to_string()),
            "the panic must be reported on the structured event log: {:?}",
            logged.lock_recover()
        );

        let mut forwarded = Vec::new();
        while let Ok(ev) = rx.try_recv() {
            forwarded.push(ev.variant_name().to_string());
        }
        assert!(
            forwarded.contains(&"CoreProcessorPanicked".to_string()),
            "the consumer learns on the stream it already reads: {forwarded:?}"
        );

        // Detached for good: a second dispatch must not call it again.
        seen.lock_recover().clear();
        let mut later = TickOutput::empty();
        later.events.push(packet_received(1));
        dispatch_output(
            later,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &CompletionRegistry::new(),
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            Some(&mut slot),
            &mut tokio::time::Instant::now(),
        );
        assert!(
            seen.lock_recover().is_empty(),
            "a processor that panicked once must never be called again"
        );
    }

    /// The same defence on the other hook. `on_tick` is called with a guard the
    /// timer branch holds, so an escaping unwind there poisons the core just as
    /// `on_event` did.
    #[test]
    fn a_panicking_on_tick_detaches_the_processor() {
        let (core, _td) = shared_test_core();

        let (logged, subscriber) = processor_event_probe();
        let _guard = tracing::subscriber::set_default(subscriber);

        let calls = Arc::new(AtomicUsize::new(0));
        let processor = RecordingProcessor {
            tick_calls: Arc::clone(&calls),
            panic_on_tick: true,
            ..Default::default()
        };
        let mut slot = processor::ProcessorSlot::new(Box::new(processor));

        let previous_hook = std::panic::take_hook();
        std::panic::set_hook(Box::new(|_| {}));
        let output = {
            let mut guard = core.lock_recover();
            let now_ms = guard.now_ms();
            processor::run_tick(&mut slot, &mut guard, now_ms)
        };
        std::panic::set_hook(previous_hook);

        assert!(
            !core.is_poisoned(),
            "the unwind must not escape the timer branch's guard"
        );
        assert!(
            output
                .events
                .iter()
                .any(|e| matches!(e, NodeEvent::CoreProcessorPanicked { hook: "on_tick" })),
            "the detach notice rides out on the tick's own output"
        );
        assert!(logged
            .lock_recover()
            .contains(&"CORE_PROCESSOR_PANICKED".to_string()));

        let before = calls.load(std::sync::atomic::Ordering::Relaxed);
        let _ = {
            let mut guard = core.lock_recover();
            let now_ms = guard.now_ms();
            processor::run_tick(&mut slot, &mut guard, now_ms)
        };
        assert_eq!(
            calls.load(std::sync::atomic::Ordering::Relaxed),
            before,
            "a processor that panicked once must never be ticked again"
        );
    }

    /// Finding F: the budget clock started before `inner.lock_recover()`, so a
    /// 141 ms `send_resource` on another thread was charged to a processor that
    /// had not run yet — `CORE_PROCESSOR_OVER_BUDGET` against a hook that did
    /// nothing.
    ///
    /// Deterministic by construction: the lock is taken here *before* the tap
    /// thread is spawned, so the tap is guaranteed to wait for it.
    #[test]
    fn lock_wait_is_not_charged_to_the_processor() {
        let (core, _td) = shared_test_core();
        let hold = Duration::from_millis(20 * 5).max(PROCESSOR_TICK_BUDGET * 8);

        let guard = core.lock_recover();

        let tap_core = Arc::clone(&core);
        let tap = std::thread::spawn(move || {
            let (logged, subscriber) = processor_event_probe();
            // Thread-local: the tap runs here, so the probe has to live here.
            let _sub = tracing::subscriber::set_default(subscriber);
            let processor = RecordingProcessor::default();
            let mut slot = processor::ProcessorSlot::new(Box::new(processor));
            let event = packet_received(0);
            let _ = processor::run_event_tap(&mut slot, &tap_core, &[&event]);
            let out = logged.lock_recover().clone();
            out
        });

        std::thread::sleep(hold);
        drop(guard);

        let logged = tap.join().expect("tap thread");
        assert!(
            !logged.contains(&"CORE_PROCESSOR_OVER_BUDGET".to_string()),
            "a processor that did nothing must not be blamed for {hold:?} of \
             lock contention: {logged:?}"
        );
    }

    // ── Off-lock periodic storage flush (leviculum#44) ──

    /// Gate for the blocking flush write: the hook reports each entry on an
    /// async channel, then std-blocks the blocking-pool thread until the test
    /// releases it (only the first `block_first_n` calls block). The test body
    /// itself never std-blocks, so the current_thread flavor works. Dropping
    /// the gate unblocks the hook (a closed release channel returns Err).
    struct FlushGate {
        entered_rx: mpsc::UnboundedReceiver<usize>,
        release_tx: std::sync::mpsc::Sender<()>,
    }

    fn gated_flush_hook(block_first_n: usize) -> (crate::storage::FlushIoHook, FlushGate) {
        let (entered_tx, entered_rx) = mpsc::unbounded_channel();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let release_rx = std::sync::Mutex::new(release_rx);
        let calls = std::sync::atomic::AtomicUsize::new(0);
        let hook: crate::storage::FlushIoHook = Arc::new(move || {
            let n = calls.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
            let _ = entered_tx.send(n);
            if n <= block_first_n {
                let _ = release_rx.lock().unwrap().recv();
            }
        });
        (
            hook,
            FlushGate {
                entered_rx,
                release_tx,
            },
        )
    }

    fn dirty_identity(core: &Arc<Mutex<StdNodeCore>>, tag: u8) {
        let id = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let mut guard = core.lock_recover();
        StorageTrait::set_identity(guard.storage_mut(), [tag; TRUNCATED_HASHBYTES], id);
    }

    /// A full `run_event_loop` with one readable interface, everything
    /// optional disabled, and the senders held open for the test's duration.
    struct FlushLoopHarness {
        action_tx: mpsc::Sender<TickOutput>,
        shutdown_tx: watch::Sender<lifecycle::StopSignal>,
        loop_handle: tokio::task::JoinHandle<()>,
        out_rx: mpsc::Receiver<crate::interfaces::OutgoingPacket>,
        _in_tx: mpsc::Sender<IncomingPacket>,
        _new_iface_tx: mpsc::Sender<InterfaceHandle>,
        reconnect_tx: mpsc::Sender<InterfaceId>,
        peer_event_tx: mpsc::Sender<(InterfaceId, crate::interfaces::PeerEvent)>,
        _tunnel_tx: mpsc::Sender<InterfaceId>,
        _remove_tx: mpsc::Sender<InterfaceId>,
    }

    fn spawn_flush_loop(
        core: Arc<Mutex<StdNodeCore>>,
        flush_interval_secs: u64,
    ) -> FlushLoopHarness {
        spawn_flush_loop_with_processor(core, flush_interval_secs, None)
    }

    /// [`spawn_flush_loop`] with a registered `CoreProcessor`.
    fn spawn_flush_loop_with_processor(
        core: Arc<Mutex<StdNodeCore>>,
        flush_interval_secs: u64,
        processor: Option<Box<dyn CoreProcessor>>,
    ) -> FlushLoopHarness {
        use crate::interfaces::{InterfaceCounters, InterfaceInfo};
        let mut registry = InterfaceRegistry::new();
        let (in_tx, in_rx) = mpsc::channel(4);
        let (out_tx, out_rx) = mpsc::channel(8);
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(0),
                name: "test/flush-loop".into(),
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
            incoming: in_rx,
            outgoing: out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });

        let (action_tx, action_rx) = mpsc::channel(8);
        let (new_iface_tx, new_iface_rx) = mpsc::channel(1);
        let (reconnect_tx, reconnect_rx) = mpsc::channel(1);
        let (_shared_down_tx, shared_instance_down_rx) = mpsc::channel(1);
        let (tunnel_tx, tunnel_rx) = mpsc::channel(1);
        let (remove_tx, remove_rx) = mpsc::channel(1);
        let (peer_event_tx, peer_event_rx) = mpsc::channel(1);
        let (shutdown_tx, shutdown_rx) = watch::channel(lifecycle::StopSignal::Run);

        let loop_handle = tokio::spawn(run_event_loop(
            core,
            registry,
            EventLoopChannels {
                event_sink: None,
                action_dispatch_rx: action_rx,
                new_interface_rx: new_iface_rx,
                reconnect_rx,
                shared_instance_down_rx,
                tunnel_notify_rx: tunnel_rx,
                remove_iface_rx: remove_rx,
                peer_event_rx,
                shutdown: shutdown_rx,
                commit_gate: Arc::new(Mutex::new(())),
            },
            Arc::new(Mutex::new(BTreeMap::new())),
            Default::default(),
            crate::rpc::radio_cache::shared(),
            crate::interfaces::inventory::InterfaceInventory::shared(),
            Arc::new(AtomicUsize::new(0)),
            flush_interval_secs,
            None,
            None,
            None,
            AutoConnectWiring {
                max: 0,
                new_iface_tx: new_iface_tx.clone(),
                reconnect_tx: reconnect_tx.clone(),
                next_id: Arc::new(AtomicUsize::new(1)),
                corrupt_every: None,
                outbound_socket_hook: None,
                liveness: TcpLiveness::default(),
                bootstrap: None,
                guard: crate::interfaces::guard::Guard::quiet(),
            },
            None,
            processor,
            CompletionRegistry::new(),
            IfacRotation::default(),
            segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE,
            Arc::new(PlaneCounters::default()),
            crate::direct_link::DirectLinkSettings::default(),
            Default::default(),
            Arc::default(),
            Arc::default(),
            crate::direct_link::Facilitators::new(
                &crate::direct_link::DirectLinkSettings::default(),
            ),
        ));

        FlushLoopHarness {
            action_tx,
            shutdown_tx,
            loop_handle,
            out_rx,
            _in_tx: in_tx,
            _new_iface_tx: new_iface_tx,
            reconnect_tx,
            peer_event_tx,
            _tunnel_tx: tunnel_tx,
            _remove_tx: remove_tx,
        }
    }

    /// C1's core claim for this lane: while the flush write is on the
    /// blocking pool, the node lock is free — free enough to dirty the
    /// storage mid-write, which the generation guard then keeps dirty.
    #[tokio::test(flavor = "current_thread")]
    async fn flush_write_runs_off_the_node_lock() {
        use crate::known_destinations::{decode_known_destinations, KNOWN_DESTINATIONS_FILE};

        let (core, td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x0A);

        let handle = begin_flush(&core).expect("dirty storage must begin a flush");
        gate.entered_rx.recv().await.expect("hook must be entered");

        {
            let mut guard = core
                .try_lock()
                .expect("the node lock must be free while the flush write runs");
            let id = leviculum_core::Identity::generate(&mut rand_core::OsRng);
            StorageTrait::set_identity(guard.storage_mut(), [0x0B; TRUNCATED_HASHBYTES], id);
        }

        gate.release_tx.send(()).expect("blocked hook receives");
        let joined = handle.await;
        settle_flush(&core, joined);

        assert!(
            core.lock_recover()
                .storage_mut()
                .take_flush_snapshot()
                .is_some(),
            "the identity added mid-write must stay dirty for the next interval"
        );

        let bytes = std::fs::read(td.path().join(KNOWN_DESTINATIONS_FILE)).unwrap();
        let entries = decode_known_destinations(&bytes).unwrap();
        assert!(
            entries.contains_key(&[0x0A; TRUNCATED_HASHBYTES]),
            "the pre-gate identity must be on disk"
        );
    }

    /// The shutdown flush leaves the node lock free while it writes (698).
    /// It used to run all three phases under one hold: at 87 000 known
    /// destinations under a quarter of a CPU that hold was 2.1 s, nearly
    /// all of it the disk merge, the fold and the encode, the work the
    /// hourly flush already does with no lock.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn the_shutdown_flush_writes_off_the_node_lock() {
        use crate::known_destinations::{decode_known_destinations, KNOWN_DESTINATIONS_FILE};

        let (core, td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x0A);

        let flushing = tokio::spawn({
            let core = Arc::clone(&core);
            async move { shutdown_flush(&core).await }
        });
        gate.entered_rx.recv().await.expect("hook must be entered");
        // Read before the release, assert after it: a lock held across the
        // write would otherwise keep the gate shut and the flush unjoinable.
        let free_while_writing = core.try_lock().is_ok();
        gate.release_tx.send(()).expect("blocked hook receives");
        flushing.await.expect("the shutdown flush ran");
        assert!(
            free_while_writing,
            "the node lock must be free while the shutdown flush writes"
        );

        assert!(
            core.lock_recover()
                .storage_mut()
                .take_flush_snapshot()
                .is_none(),
            "a settled shutdown flush leaves nothing dirty"
        );
        let bytes = std::fs::read(td.path().join(KNOWN_DESTINATIONS_FILE)).unwrap();
        let entries = decode_known_destinations(&bytes).unwrap();
        assert!(
            entries.contains_key(&[0x0A; TRUNCATED_HASHBYTES]),
            "the shutdown flush must put the identity on disk"
        );
    }

    /// L-0058: an output the dispatch channel accepts during the shutdown
    /// flush must be dispatched, or the send must fail. The flush waits on
    /// an interface queue nobody reads, which holds the window open for the
    /// whole flush bound; a send landing in it used to return Ok and be
    /// discarded when the loop broke, while the core kept what the caller
    /// committed.
    #[tokio::test(flavor = "current_thread")]
    async fn send_during_shutdown_flush_is_dispatched_or_refused() {
        fn send_packet(byte: u8) -> TickOutput {
            let mut output = TickOutput::empty();
            output
                .actions
                .push(leviculum_core::transport::Action::SendPacket {
                    peer: None,
                    iface: InterfaceId(0),
                    data: vec![byte; 32],
                });
            output
        }

        let (core, _td) = shared_test_core();
        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);

        // A frame the interface never reads keeps the flush waiting.
        harness
            .action_tx
            .send(send_packet(0xA1))
            .await
            .expect("loop is live");
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert_eq!(harness.out_rx.len(), 1, "the first frame is queued");

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        // Let the loop take the shutdown branch and park in the flush.
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(!harness.loop_handle.is_finished(), "the flush is waiting");

        let late = harness.action_tx.send(send_packet(0xB2)).await;
        harness.loop_handle.await.expect("loop exits cleanly");

        let mut frames = Vec::new();
        while let Ok(frame) = harness.out_rx.try_recv() {
            frames.push(frame.data[0]);
        }
        match late {
            Ok(()) => assert!(
                frames.contains(&0xB2),
                "the send during the flush returned Ok but its frame was discarded; frames: {frames:x?}"
            ),
            Err(_) => assert_eq!(frames, vec![0xA1], "only the first frame went out"),
        }
    }

    /// L-0058, the other half: a caller that reserved its dispatch slot
    /// before the shutdown closed the channel is mid-commit, and its output
    /// must still go out. A drain that stops at the first empty `try_recv`
    /// breaks before the slot is used and discards the output.
    #[tokio::test(flavor = "current_thread")]
    async fn slot_reserved_before_shutdown_is_dispatched() {
        let (core, _td) = shared_test_core();
        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);

        let permit = harness.action_tx.reserve().await.expect("loop is live");
        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        for _ in 0..10 {
            tokio::task::yield_now().await;
        }
        assert!(
            !harness.loop_handle.is_finished(),
            "shutdown waits for the reserved slot"
        );
        assert!(
            harness.action_tx.try_send(TickOutput::empty()).is_err(),
            "the channel is closed to new sends"
        );

        let mut output = TickOutput::empty();
        output
            .actions
            .push(leviculum_core::transport::Action::SendPacket {
                peer: None,
                iface: InterfaceId(0),
                data: vec![0xC3; 32],
            });
        permit.send(output);
        harness.loop_handle.await.expect("loop exits cleanly");

        let frame = harness
            .out_rx
            .try_recv()
            .expect("the reserved output went out");
        assert_eq!(frame.data, vec![0xC3; 32].into());
    }

    /// Yield until the loop has taken every message off `tx`. The branch a
    /// message lands in has no await point, so on the current-thread runtime
    /// a returned permit means its handler has run to the end.
    async fn drained<T>(tx: &mpsc::Sender<T>) {
        tokio::time::timeout(Duration::from_secs(5), async {
            while tx.capacity() < tx.max_capacity() {
                tokio::task::yield_now().await;
            }
        })
        .await
        .expect("the loop takes the message");
    }

    /// 989: a reconnect notification and a peer transition that crossed
    /// the teardown of their interface in a driver channel touch nothing in
    /// the core. Without the driver's check the reconnect re-applies the
    /// IFAC config the teardown removed (left behind for good, since nothing
    /// tears that index down again) and the peer-up sets a peer count on
    /// it; the core's own `IFACE_UP_STALE` refusal (981) covers neither.
    #[tokio::test(flavor = "current_thread")]
    async fn events_for_a_retired_index_reach_no_core_state() {
        const GONE: usize = 7;
        let (seen, subscriber) = processor_event_probe();
        let _guard = tracing::subscriber::set_default(subscriber);
        let (core, _td) = shared_test_core();
        let ifac =
            leviculum_core::ifac::IfacConfig::new(Some("989-net"), None, 16).expect("ifac config");
        core.lock_recover().set_ifac_config(GONE, ifac);
        let harness = spawn_flush_loop(Arc::clone(&core), 3600);

        // The loop snapshots the IFAC configs on entry, as it holds the
        // configured ones in production; one round trip proves it entered.
        harness
            .action_tx
            .send(TickOutput::empty())
            .await
            .expect("loop is live");
        drained(&harness.action_tx).await;

        // The detach poll retires the index (Branch 8).
        let _ = core
            .lock_recover()
            .handle_interface_teardown(InterfaceId(GONE), Teardown::Final);
        assert!(!core.lock_recover().clone_ifac_configs().contains_key(&GONE));

        harness
            .reconnect_tx
            .send(InterfaceId(GONE))
            .await
            .expect("loop is live");
        drained(&harness.reconnect_tx).await;
        assert!(
            !core.lock_recover().clone_ifac_configs().contains_key(&GONE),
            "the stale reconnect re-applied IFAC config for a retired index"
        );

        harness
            .peer_event_tx
            .send((
                InterfaceId(GONE),
                crate::interfaces::PeerEvent::Up([0x42; 16]),
            ))
            .await
            .expect("loop is live");
        drained(&harness.peer_event_tx).await;
        assert_eq!(
            core.lock_recover().interface_peer_count(GONE),
            0,
            "the stale peer-up set a peer count on a retired index"
        );

        let stale = seen
            .lock_recover()
            .iter()
            .filter(|e| *e == "IFACE_EVENT_STALE")
            .count();
        assert_eq!(stale, 2, "one stale line per dropped event");

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// A relayed announce of a fresh destination: Header 2, wire hops 1,
    /// the shape a Python transport instance forwards it in.
    fn relayed_announce_frame() -> Vec<u8> {
        use leviculum_core::constants::MTU;
        use leviculum_core::packet::{HeaderType, Packet, TransportType};
        let mut dest = leviculum_core::Destination::new(
            Some(leviculum_core::Identity::generate(&mut rand_core::OsRng)),
            leviculum_core::Direction::In,
            leviculum_core::DestinationType::Single,
            "lxmf",
            &["delivery"],
        )
        .expect("destination");
        let now_ms = leviculum_core::traits::Clock::now_ms(&SystemClock::new());
        let ann = dest
            .announce(None, &mut rand_core::OsRng, now_ms, now_ms / 1000)
            .expect("announce");
        let mut buf = [0u8; MTU];
        let len = ann.pack(&mut buf).expect("pack");
        let mut p = Packet::unpack(&buf[..len]).expect("unpack");
        p.flags.header_type = HeaderType::Type2;
        p.flags.transport_type = TransportType::Transport;
        p.transport_id = Some([0x5a; TRUNCATED_HASHBYTES]);
        p.hops = 1;
        let len = p.pack(&mut buf).expect("repack");
        buf[..len].to_vec()
    }

    /// LV-1440: a peer-up that leaves re-offers owed (more cached
    /// announces than one `REOFFER_CHUNK`) sets the core's deadline to
    /// now. The driver must fold that deadline into its poll (the
    /// peer-up's dispatch does, LV-1480), so the next chunk leaves at once
    /// and not on the timer's next tick, up to a second later.
    #[tokio::test(flavor = "current_thread")]
    async fn peer_up_reoffer_chunks_leave_at_the_core_deadline() {
        use leviculum_core::packet::{Packet, PacketType};
        use leviculum_core::transport::REOFFER_CHUNK;
        const LEARN_IFACE: usize = 1;
        const PEER: [u8; TRUNCATED_HASHBYTES] = [0x42; TRUNCATED_HASHBYTES];
        let cached = 3 * REOFFER_CHUNK;

        let (core, _td) = shared_test_core();
        {
            let mut guard = core.lock_recover();
            // Real clock: the 3 Hz burst hold of a new interface would
            // hold most of the announces this test feeds back to back.
            guard.set_interface_ingress_control(LEARN_IFACE, false);
            for _ in 0..cached {
                let _ = guard.handle_packet(InterfaceId(LEARN_IFACE), &relayed_announce_frame());
            }
        }
        // Let the first rung of every rebroadcast ladder fire, so no ladder
        // deadline falls inside the window measured below (the retry rung
        // comes PATHFINDER_G_MS = 5 s after receipt).
        let settle_until = std::time::Instant::now() + Duration::from_millis(800);
        while std::time::Instant::now() < settle_until {
            let _ = core.lock_recover().handle_timeout();
            tokio::time::sleep(Duration::from_millis(20)).await;
        }

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        // The loop's first timer tick is due on entry. Let it run (the
        // sleep yields this current-thread runtime to the loop); the next
        // tick is then a second away, since no core deadline is nearer.
        tokio::time::sleep(Duration::from_millis(20)).await;
        while harness.out_rx.try_recv().is_ok() {}
        let tick_in_ms = {
            let guard = core.lock_recover();
            guard
                .next_deadline()
                .map(|due| due.saturating_sub(guard.now_ms()))
        };
        assert!(
            tick_in_ms.is_some_and(|ms| ms > 1_500),
            "premise: no core deadline inside the measured window ({tick_in_ms:?} ms)"
        );

        harness
            .peer_event_tx
            .send((InterfaceId(0), crate::interfaces::PeerEvent::Up(PEER)))
            .await
            .expect("loop is live");

        let mut arrivals = Vec::new();
        while arrivals.len() < cached {
            let frame = tokio::time::timeout(Duration::from_secs(3), harness.out_rx.recv())
                .await
                .expect("every owed re-offer leaves within the timer's reach")
                .expect("interface channel open");
            let is_reoffer = frame.peer == Some(PEER)
                && Packet::unpack(&frame.data)
                    .is_ok_and(|p| p.flags.packet_type == PacketType::Announce);
            if is_reoffer {
                arrivals.push(std::time::Instant::now());
            }
        }
        let gaps: Vec<u128> = arrivals
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect();
        println!("REOFFER_CHUNK_GAPS_MS {gaps:?}");
        let spread_ms = arrivals[cached - 1].duration_since(arrivals[0]).as_millis();
        // The timer's next tick is about 980 ms after the peer-up; the
        // bound leaves room for a CPU quota's throttled periods (100 ms
        // each) on both chunk boundaries and still lies far below it.
        assert!(
            spread_ms < 300,
            "{cached} re-offers took {spread_ms} ms from first to last \
             (gaps {gaps:?}); the second chunk waited for the timer"
        );

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// The spacing the core's fresh-interface pacer keeps between two own
    /// announces (`FRESH_ANNOUNCE_SPACING_MS`, crate-private in core).
    const PACER_SPACING_MS: u128 = 600;

    /// Register `n` local destinations and announce each once, before the
    /// core knows any interface, so the announce cache holds them (the
    /// re-announce set) and no copy has gone anywhere yet.
    fn announced_local_destinations(
        core: &Arc<Mutex<StdNodeCore>>,
        n: usize,
    ) -> std::collections::BTreeSet<[u8; TRUNCATED_HASHBYTES]> {
        let mut guard = core.lock_recover();
        let mut hashes = std::collections::BTreeSet::new();
        for i in 0..n {
            let aspect = format!("paced{i}");
            let dest = Destination::new(
                Some(leviculum_core::Identity::generate(&mut rand_core::OsRng)),
                leviculum_core::Direction::In,
                leviculum_core::DestinationType::Single,
                "test",
                &[aspect.as_str()],
            )
            .expect("destination");
            let hash = *dest.hash();
            guard.register_destination(dest);
            let _ = guard.announce_destination(&hash, None).expect("announce");
            hashes.insert(hash.into_bytes());
        }
        hashes
    }

    /// Let the loop's entry tick run and assert that no core deadline lies
    /// inside the window a paced re-announce is measured in: the timer's
    /// next tick is then a second away, and a release the driver did not
    /// fold waits for it.
    async fn settle_entry_tick(
        core: &Arc<Mutex<StdNodeCore>>,
        out_rx: &mut mpsc::Receiver<crate::interfaces::OutgoingPacket>,
    ) {
        tokio::time::sleep(Duration::from_millis(20)).await;
        while out_rx.try_recv().is_ok() {}
        let tick_in_ms = {
            let guard = core.lock_recover();
            guard
                .next_deadline()
                .map(|due| due.saturating_sub(guard.now_ms()))
        };
        assert!(
            tick_in_ms.is_none_or(|ms| ms > 1_500),
            "premise: no core deadline inside the measured window ({tick_in_ms:?} ms)"
        );
    }

    /// The gaps between the own announces of `dests` as they leave on
    /// `out_rx`, one per destination.
    async fn own_announce_gaps_ms(
        out_rx: &mut mpsc::Receiver<crate::interfaces::OutgoingPacket>,
        dests: &std::collections::BTreeSet<[u8; TRUNCATED_HASHBYTES]>,
    ) -> Vec<u128> {
        use leviculum_core::packet::{Packet, PacketType};
        let mut arrivals = Vec::new();
        while arrivals.len() < dests.len() {
            let frame = tokio::time::timeout(Duration::from_secs(4), out_rx.recv())
                .await
                .expect("every paced re-announce leaves within the timer's reach")
                .expect("interface channel open");
            let ours = Packet::unpack(&frame.data).is_ok_and(|p| {
                p.flags.packet_type == PacketType::Announce && dests.contains(&p.destination_hash)
            });
            if ours {
                arrivals.push(std::time::Instant::now());
            }
        }
        arrivals
            .windows(2)
            .map(|w| w[1].duration_since(w[0]).as_millis())
            .collect()
    }

    /// Each paced re-announce leaves one pacer spacing after the one before
    /// it, at the core's deadline, and not on the timer's next tick (about
    /// 980 ms after the trigger in these tests). The bound leaves room for a
    /// CPU quota's throttled periods (100 ms each) and stays below the tick.
    fn assert_paced_at_the_core_deadline(what: &str, gaps: &[u128]) {
        println!("PACED_GAPS_MS {what} {gaps:?}");
        assert!(!gaps.is_empty(), "{what}: more than one announce measured");
        for gap in gaps {
            assert!(
                *gap + 50 >= PACER_SPACING_MS && *gap < PACER_SPACING_MS + 250,
                "{what}: paced re-announce gaps {gaps:?} ms; one spacing is \
                 {PACER_SPACING_MS} ms, so a gap near 1000 ms waited for the timer"
            );
        }
    }

    /// LV-1448 (a): a peer-up whose own announce to the new peer is paced
    /// sets the core's deadline AFTER `handle_interface_peer_up` returned;
    /// the driver must wake at it, not at the timer's next tick. No
    /// re-offer is owed here, so only the peer-up announce holds a deadline.
    #[tokio::test(flavor = "current_thread")]
    async fn peer_up_paced_announce_leaves_at_the_core_deadline() {
        const PEER: [u8; TRUNCATED_HASHBYTES] = [0x43; TRUNCATED_HASHBYTES];
        let (core, _td) = shared_test_core();
        let dests = announced_local_destinations(&core, 3);
        // Name interface 0 in the core: a registered interface is a fresh
        // one, so the peer-up announces go out paced.
        core.lock_recover()
            .set_interface_name(0, "test/flush-loop".into());

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        settle_entry_tick(&core, &mut harness.out_rx).await;

        harness
            .peer_event_tx
            .send((InterfaceId(0), crate::interfaces::PeerEvent::Up(PEER)))
            .await
            .expect("loop is live");
        let gaps = own_announce_gaps_ms(&mut harness.out_rx, &dests).await;
        assert_paced_at_the_core_deadline("peer-up", &gaps);

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// LV-1448 (b): an interface that comes up at runtime re-announces the
    /// local destinations paced (`handle_interface_up` marks it fresh); the
    /// driver must wake at each release, not at the timer's next tick.
    #[tokio::test(flavor = "current_thread")]
    async fn interface_up_paced_reannounce_leaves_at_the_core_deadline() {
        use crate::interfaces::{InterfaceCounters, InterfaceInfo};
        const NEW_IFACE: usize = 1;
        let (core, _td) = shared_test_core();
        let dests = announced_local_destinations(&core, 3);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        settle_entry_tick(&core, &mut harness.out_rx).await;

        let (_in_tx, in_rx) = mpsc::channel(4);
        let (out_tx, mut out_rx) = mpsc::channel(8);
        harness
            ._new_iface_tx
            .send(InterfaceHandle {
                next_tag: None,
                info: InterfaceInfo {
                    id: InterfaceId(NEW_IFACE),
                    name: "test/new-iface".into(),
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
                    transit: true,
                },
                egress: Default::default(),
                incoming: in_rx,
                outgoing: out_tx,
                counters: Arc::new(InterfaceCounters::new()),
                credit: None,
                ready: crate::interfaces::ReadySignal::ready_immediate(),
                teardown: None,
            })
            .await
            .expect("loop is live");
        let gaps = own_announce_gaps_ms(&mut out_rx, &dests).await;
        assert_paced_at_the_core_deadline("interface-up", &gaps);

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// LV-1448 (c): a reconnecting interface goes through the same paced
    /// re-announce as one that is new, from the reconnect branch.
    #[tokio::test(flavor = "current_thread")]
    async fn reconnect_paced_reannounce_leaves_at_the_core_deadline() {
        let (core, _td) = shared_test_core();
        let dests = announced_local_destinations(&core, 3);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        settle_entry_tick(&core, &mut harness.out_rx).await;

        harness
            .reconnect_tx
            .send(InterfaceId(0))
            .await
            .expect("loop is live");
        let gaps = own_announce_gaps_ms(&mut harness.out_rx, &dests).await;
        assert_paced_at_the_core_deadline("reconnect", &gaps);

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// The arithmetic of [`super::fold_core_deadline`]: a deadline ahead on
    /// the core clock wakes the loop that far ahead on tokio's, an earlier
    /// poll stays, no deadline changes nothing, and a deadline already past
    /// is due now.
    #[tokio::test(flavor = "current_thread", start_paused = true)]
    async fn fold_core_deadline_wakes_at_the_core_delta() {
        let now = tokio::time::Instant::now();
        let far = now + Duration::from_secs(10);

        let mut next_poll = far;
        super::fold_core_deadline(&mut next_poll, Some(1_500), 1_000);
        assert_eq!(next_poll, now + Duration::from_millis(500));

        let mut next_poll = now + Duration::from_millis(100);
        super::fold_core_deadline(&mut next_poll, Some(1_500), 1_000);
        assert_eq!(next_poll, now + Duration::from_millis(100));

        let mut next_poll = far;
        super::fold_core_deadline(&mut next_poll, None, 1_000);
        assert_eq!(next_poll, far);

        let mut next_poll = far;
        super::fold_core_deadline(&mut next_poll, Some(900), 1_000);
        assert_eq!(next_poll, now);
    }

    /// The loop head never folds a deadline earlier than 1 ms ahead, as the
    /// timer arm's own clamp: a deadline left in the past must not spin the
    /// loop. A later deadline and no deadline pass through.
    #[test]
    fn core_wake_deadline_floors_a_past_deadline_at_one_ms() {
        assert_eq!(super::core_wake_deadline(Some(900), 1_000), Some(1_001));
        assert_eq!(super::core_wake_deadline(Some(1_000), 1_000), Some(1_001));
        assert_eq!(super::core_wake_deadline(Some(1_500), 1_000), Some(1_500));
        assert_eq!(super::core_wake_deadline(None, 1_000), None);
    }

    /// The one packet an output of the handshake carries.
    fn handshake_packet(output: &TickOutput) -> Vec<u8> {
        let mut all: Vec<Vec<u8>> = output
            .actions
            .iter()
            .map(|action| match action {
                leviculum_core::transport::Action::SendPacket { data, .. }
                | leviculum_core::transport::Action::Broadcast { data, .. } => data.clone(),
            })
            .collect();
        assert_eq!(all.len(), 1, "one handshake packet per step");
        all.remove(0)
    }

    /// Wait for the next keepalive our initiator sends on interface 0 and
    /// return when it left.
    async fn next_keepalive_frame(
        out_rx: &mut mpsc::Receiver<crate::interfaces::OutgoingPacket>,
        within: Duration,
    ) -> std::time::Instant {
        use leviculum_core::packet::{Packet, PacketContext};
        let give_up = tokio::time::Instant::now() + within;
        loop {
            let frame = tokio::time::timeout_at(give_up, out_rx.recv())
                .await
                .expect("a keepalive leaves in time")
                .expect("interface channel open");
            if Packet::unpack(&frame.data).is_ok_and(|p| p.context == PacketContext::Keepalive) {
                return std::time::Instant::now();
            }
        }
    }

    /// LV-1482: `set_link_keepalive` that pulls a live link's keepalive
    /// deadline earlier is served at that deadline, not at the timer's next
    /// tick. The call changes the core outside the event loop, so nothing
    /// but the wake, which carries the core's deadline, tells the loop
    /// (LV-1480).
    ///
    /// The phase is set, the wall time of nothing else counts: the node is
    /// built first, then the test syncs on a timer tick (the first
    /// keepalive, sent by the timer arm at its deadline), so the timer's
    /// next tick is a second away. It then pins the keepalive deadline
    /// `AHEAD_MS` ahead and calls `set_link_keepalive` at once, with nothing
    /// between the two that can take time under load. The keepalive is
    /// measured against that pinned deadline, not against the call: a loop
    /// that is woken sends it at the deadline (or at the call, should the
    /// call come after it), one that is not sends it at the timer's next
    /// tick, about 800 ms after the deadline.
    #[tokio::test(flavor = "current_thread")]
    async fn set_link_keepalive_pulling_a_deadline_earlier_is_served_at_it() {
        const AHEAD_MS: u64 = 200;
        const MIN_SECS: u64 = leviculum_core::constants::LINK_KEEPALIVE_MIN_SECS;
        let (core, _td) = shared_test_core();

        // A responder with a destination that accepts links.
        let peer_identity = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let signing_key = peer_identity.ed25519_verifying().to_bytes();
        let mut peer = leviculum_core::node::NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            leviculum_core::MemoryStorage::with_defaults(),
        );
        let mut destination = Destination::new(
            Some(peer_identity),
            leviculum_core::Direction::In,
            leviculum_core::DestinationType::Single,
            "test",
            &["keepalive"],
        )
        .expect("destination");
        destination.set_accepts_links(true);
        let dest_hash = *destination.hash();
        peer.register_destination(destination);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        tokio::time::sleep(Duration::from_millis(20)).await;
        while harness.out_rx.try_recv().is_ok() {}

        // Establish the link on interface 0 of the loop's core, by hand:
        // the handshake's own packets are not the subject.
        let link_id = {
            let mut guard = core.lock_recover();
            let (link_id, _, request) = guard.connect(dest_hash, &signing_key).expect("connect");
            let proof = peer.handle_packet(InterfaceId(0), &handshake_packet(&request));
            let established = guard.handle_packet(InterfaceId(0), &handshake_packet(&proof));
            assert!(
                established
                    .events
                    .iter()
                    .any(|e| matches!(e, NodeEvent::LinkEstablished { .. })),
                "the initiator's link comes up"
            );
            guard
                .link_mut(&link_id)
                .expect("link")
                .set_keepalive_override(Some(MIN_SECS));
            link_id
        };

        // The node API, in front of the loop's core and channel. Built
        // before the timer sync: building takes time under load, and none of
        // it may fall between pinning the deadline and the call.
        let node_td = tempfile::tempdir().expect("tempdir");
        let mut node = ReticulumNodeBuilder::new()
            .storage_path(node_td.path().to_path_buf())
            .build_sync()
            .expect("build_sync");
        node.inner = Arc::clone(&core);
        node.run.lock_recover().action_dispatch_tx = ActionTx::detached(harness.action_tx.clone());

        // Sync on the timer: the first keepalive is sent by the timer arm
        // at its deadline, which re-arms the timer a full second ahead.
        let ticked =
            next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(MIN_SECS + 2)).await;

        // Pin the deadline and call at once. The link as a long interval
        // left it: its last keepalive went out `MIN_SECS` seconds minus
        // `AHEAD_MS` ago, so the call's `MIN_SECS` makes the next one due
        // `AHEAD_MS` after `pinned`; under the long interval it is minutes
        // away.
        let (pinned_ms, pinned, due_before) = {
            let mut guard = core.lock_recover();
            let now_ms = guard.now_ms();
            let pinned = std::time::Instant::now();
            let link = guard.link_mut(&link_id).expect("link");
            link.set_keepalive_override(Some(360));
            link.record_keepalive_sent(now_ms - (MIN_SECS * 1000 - AHEAD_MS));
            (now_ms, pinned, guard.next_deadline())
        };
        assert!(node.set_link_keepalive(&link_id, MIN_SECS));
        let called = std::time::Instant::now();
        let due_after = core.lock_recover().next_deadline();

        // Premises. Before the call nothing in the core is due within the
        // timer's second; the call pulled the core's deadline to the pinned
        // keepalive deadline; and that deadline lies far enough before the
        // timer's next tick that a loop left asleep sends outside the bound
        // below.
        assert!(
            due_before.is_some_and(|due| due > pinned_ms + 1000),
            "premise: before the call no core deadline falls before the timer's \
             next tick ({due_before:?}, pinned at {pinned_ms})"
        );
        assert_eq!(
            due_after,
            Some(pinned_ms + AHEAD_MS),
            "premise: the call pulled the core's deadline to the pinned keepalive"
        );
        let pinned_after_tick_ms = pinned.duration_since(ticked).as_millis();
        assert!(
            pinned_after_tick_ms < 300,
            "premise: the deadline was pinned {pinned_after_tick_ms} ms after the \
             tick; it has to lie well before the timer's next one"
        );

        let deadline = pinned + Duration::from_millis(AHEAD_MS);
        let sent = next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(2)).await;
        let after_call_ms = sent.duration_since(called).as_millis();
        let early_ms = deadline.saturating_duration_since(sent).as_millis();
        let late_ms = sent.saturating_duration_since(deadline).as_millis();
        println!(
            "KEEPALIVE_AFTER_CALL_MS {after_call_ms} KEEPALIVE_AFTER_DEADLINE_MS {late_ms} \
             KEEPALIVE_BEFORE_DEADLINE_MS {early_ms}"
        );
        // The core's clock counts whole milliseconds, so the keepalive may
        // leave a few of them before the instant `pinned` stands for. The
        // late bound leaves room for a CPU quota's throttled periods (100 ms
        // each) and stays far below the timer's next tick, about 800 ms after
        // the deadline.
        assert!(
            early_ms < 20 && late_ms < 250,
            "the keepalive left {late_ms} ms after its deadline ({early_ms} ms \
             before it); near 800 ms after it, it waited for the timer's tick"
        );

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// The keepalive deadline a `CoreProcessor` hook pulls to
    /// `HOOK_AHEAD_MS` ahead and reports in no output.
    const HOOK_AHEAD_MS: u64 = 200;

    /// Run a node whose processor, once armed, pulls a live link's
    /// keepalive to [`HOOK_AHEAD_MS`] ahead and returns an empty output, so
    /// the deadline is in the core and in no output the hook made; from
    /// `on_event` when `in_event` (the arming is followed by an output
    /// with one event, whose dispatch runs the tap), else from `on_tick`.
    /// Returns
    /// how long after the pull the keepalive left.
    async fn keepalive_after_hook_pull_ms(in_event: bool) -> u128 {
        use std::sync::atomic::{AtomicBool, Ordering};
        const AHEAD_MS: u64 = HOOK_AHEAD_MS;
        const LONG_SECS: u64 = 360;
        const MIN_SECS: u64 = leviculum_core::constants::LINK_KEEPALIVE_MIN_SECS;

        /// When the hook pulled the keepalive: the instant, the core clock,
        /// and the core's deadline after it.
        type Pinned = Option<(std::time::Instant, u64, Option<u64>)>;

        /// Pulls the keepalive once, when armed, and reports nothing.
        struct PullKeepalive {
            link_id: LinkId,
            in_event: bool,
            armed: Arc<AtomicBool>,
            pinned: Arc<Mutex<Pinned>>,
        }
        impl PullKeepalive {
            fn pull(&mut self, core: &mut StdNodeCore, now_ms: u64) {
                if self.armed.swap(false, Ordering::SeqCst) {
                    if let Some(link) = core.link_mut(&self.link_id) {
                        // The shortest interval, and the last keepalive went
                        // out one interval minus `AHEAD_MS` ago: the next is
                        // due `AHEAD_MS` after `now_ms`.
                        link.set_keepalive_override(Some(MIN_SECS));
                        link.record_keepalive_sent(now_ms - (MIN_SECS * 1000 - AHEAD_MS));
                    }
                    *self.pinned.lock_recover() =
                        Some((std::time::Instant::now(), now_ms, core.next_deadline()));
                }
            }
        }
        impl CoreProcessor for PullKeepalive {
            fn on_event(&mut self, core: &mut StdNodeCore, _event: &NodeEvent) -> TickOutput {
                if self.in_event {
                    let now_ms = core.now_ms();
                    self.pull(core, now_ms);
                }
                TickOutput::empty()
            }
            fn on_tick(&mut self, core: &mut StdNodeCore, now_ms: u64) -> TickOutput {
                if !self.in_event {
                    self.pull(core, now_ms);
                }
                TickOutput::empty()
            }
        }

        let (core, _td) = shared_test_core();

        // A responder with a destination that accepts links.
        let peer_identity = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let signing_key = peer_identity.ed25519_verifying().to_bytes();
        let mut peer = leviculum_core::node::NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            leviculum_core::MemoryStorage::with_defaults(),
        );
        let mut destination = Destination::new(
            Some(peer_identity),
            leviculum_core::Direction::In,
            leviculum_core::DestinationType::Single,
            "test",
            &["ontick"],
        )
        .expect("destination");
        destination.set_accepts_links(true);
        let dest_hash = *destination.hash();
        peer.register_destination(destination);

        // The link on interface 0 of the loop's core, established by hand,
        // with a keepalive interval that puts nothing inside the window.
        let link_id = {
            let mut guard = core.lock_recover();
            let (link_id, _, request) = guard.connect(dest_hash, &signing_key).expect("connect");
            let proof = peer.handle_packet(InterfaceId(0), &handshake_packet(&request));
            let established = guard.handle_packet(InterfaceId(0), &handshake_packet(&proof));
            assert!(
                established
                    .events
                    .iter()
                    .any(|e| matches!(e, NodeEvent::LinkEstablished { .. })),
                "the initiator's link comes up"
            );
            guard
                .link_mut(&link_id)
                .expect("link")
                .set_keepalive_override(Some(LONG_SECS));
            link_id
        };

        let armed = Arc::new(AtomicBool::new(false));
        let pinned = Arc::new(Mutex::new(None));
        let mut harness = spawn_flush_loop_with_processor(
            Arc::clone(&core),
            3600,
            Some(Box::new(PullKeepalive {
                link_id,
                in_event,
                armed: Arc::clone(&armed),
                pinned: Arc::clone(&pinned),
            })),
        );
        // The entry tick runs; the next is a second away.
        settle_entry_tick(&core, &mut harness.out_rx).await;
        // The core's clock starts at zero with the core; the hook dates the
        // last keepalive one short interval back, which needs that much
        // clock behind it.
        while core.lock_recover().now_ms() < MIN_SECS * 1000 {
            tokio::time::sleep(Duration::from_millis(50)).await;
        }
        while harness.out_rx.try_recv().is_ok() {}

        armed.store(true, Ordering::SeqCst);
        if in_event {
            // An event that changes nothing in the core, through the
            // action channel: its dispatch runs the tap.
            let mut output = TickOutput::empty();
            output.events.push(NodeEvent::PathLost {
                destination_hash: leviculum_core::DestinationHash::new([0x77; 16]),
            });
            harness.action_tx.send(output).await.expect("loop is live");
        }
        let give_up = tokio::time::Instant::now() + Duration::from_secs(3);
        let (pinned_at, pinned_ms, due) = loop {
            if let Some(p) = *pinned.lock_recover() {
                break p;
            }
            assert!(
                tokio::time::Instant::now() < give_up,
                "the hook ran within the timer's second"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        };
        assert_eq!(
            due,
            Some(pinned_ms + AHEAD_MS),
            "premise: the hook pulled the core's deadline to the keepalive"
        );

        let sent = next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(3)).await;
        let after_ms = sent.saturating_duration_since(pinned_at).as_millis();

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
        after_ms
    }

    /// The keepalive a hook pulled left at its deadline: the timer's next
    /// tick is up to a second after the hook ran, and the bound leaves room
    /// for a CPU quota's throttled periods (100 ms each).
    fn assert_served_at_the_hook_deadline(hook: &str, after_ms: u128) {
        println!("HOOK_KEEPALIVE_AFTER_PIN_MS {hook} {after_ms}");
        let ahead = u128::from(HOOK_AHEAD_MS);
        assert!(
            after_ms + 50 >= ahead && after_ms < ahead + 300,
            "{hook}: the keepalive the hook pulled to {ahead} ms ahead left \
             {after_ms} ms after it; near a second it waited for the timer's \
             next tick"
        );
    }

    /// LV-1480 (B2): a deadline a `CoreProcessor`'s `on_tick` leaves in the
    /// core, at the timer arm's dispatch of the hook's output, is served at
    /// it, not at the timer's next tick. Before LV-1480 that dispatch threw
    /// its return away (`let _ =`) and the loop head's second walk was what
    /// caught it.
    #[tokio::test(flavor = "current_thread")]
    async fn an_on_tick_deadline_the_hook_does_not_report_is_served_at_it() {
        let after_ms = keepalive_after_hook_pull_ms(false).await;
        assert_served_at_the_hook_deadline("on_tick", after_ms);
    }

    /// LV-1480: the same for a deadline `on_event` leaves in the core while
    /// the tap runs inside a packet's dispatch.
    #[tokio::test(flavor = "current_thread")]
    async fn an_on_event_deadline_the_hook_does_not_report_is_served_at_it() {
        let after_ms = keepalive_after_hook_pull_ms(true).await;
        assert_served_at_the_hook_deadline("on_event", after_ms);
    }

    /// LV-1440 (audit 2456 finding 4): a commit through
    /// [`dispatch_committed`] that changes the core so that a deadline
    /// arises and then returns `Err` still hands the loop the core's
    /// deadline. Since the loop head's second `next_deadline()` walk went
    /// (LV-1480), nothing else reads the core between the timer's ticks, so
    /// a refused commit that enqueued nothing left the deadline to the next
    /// tick, up to a second late.
    ///
    /// Two rounds on one live link, each started right after a timer tick
    /// (a keepalive the timer arm sent, which re-arms the timer about a
    /// second ahead), each pulling the link's keepalive to `AHEAD_MS` ahead:
    ///
    /// 1. under the lock alone, with no output and no wake: the deadline is
    ///    in no output, and the bound measured is the timer's, at the
    ///    latest one tick (1000 ms) after the deadline plus the loop's
    ///    latency;
    /// 2. inside a `dispatch_committed` commit that returns `Err`: the
    ///    keepalive leaves at its deadline.
    #[tokio::test(flavor = "current_thread")]
    async fn a_deadline_an_err_commit_leaves_in_the_core_is_served_at_it() {
        const AHEAD_MS: u64 = 200;
        const MIN_SECS: u64 = leviculum_core::constants::LINK_KEEPALIVE_MIN_SECS;
        /// The timer's longest sleep (`delta.clamp(1, 1000)` in the timer
        /// arm).
        const TICK_MS: u128 = 1000;
        /// Room for the loop's latency and a CPU quota's throttled periods
        /// (100 ms each).
        const SLACK_MS: u128 = 250;
        let (core, _td) = shared_test_core();

        let peer_identity = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let signing_key = peer_identity.ed25519_verifying().to_bytes();
        let mut peer = leviculum_core::node::NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            leviculum_core::MemoryStorage::with_defaults(),
        );
        let mut destination = Destination::new(
            Some(peer_identity),
            leviculum_core::Direction::In,
            leviculum_core::DestinationType::Single,
            "test",
            &["errcommit"],
        )
        .expect("destination");
        destination.set_accepts_links(true);
        let dest_hash = *destination.hash();
        peer.register_destination(destination);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        tokio::time::sleep(Duration::from_millis(20)).await;
        while harness.out_rx.try_recv().is_ok() {}

        let link_id = {
            let mut guard = core.lock_recover();
            let (link_id, _, request) = guard.connect(dest_hash, &signing_key).expect("connect");
            let proof = peer.handle_packet(InterfaceId(0), &handshake_packet(&request));
            let established = guard.handle_packet(InterfaceId(0), &handshake_packet(&proof));
            assert!(
                established
                    .events
                    .iter()
                    .any(|e| matches!(e, NodeEvent::LinkEstablished { .. })),
                "the initiator's link comes up"
            );
            guard
                .link_mut(&link_id)
                .expect("link")
                .set_keepalive_override(Some(MIN_SECS));
            link_id
        };
        let action_tx = ActionTx::detached(harness.action_tx.clone());

        // Pull the keepalive to `AHEAD_MS` ahead of the core's clock under
        // the lock already held; returns the instant that stands for the
        // core's `now_ms` and the core's deadline after the pull.
        let pull = |guard: &mut StdNodeCore| {
            let now_ms = guard.now_ms();
            let pinned = std::time::Instant::now();
            guard
                .link_mut(&link_id)
                .expect("link")
                .record_keepalive_sent(now_ms - (MIN_SECS * 1000 - AHEAD_MS));
            assert_eq!(
                guard.next_deadline(),
                Some(now_ms + AHEAD_MS),
                "premise: the pull made the keepalive the core's next deadline"
            );
            pinned
        };
        let premise_after_tick = |ticked: std::time::Instant, pinned: std::time::Instant| {
            let ms = pinned.duration_since(ticked).as_millis();
            assert!(
                ms < 300,
                "premise: the deadline was pinned {ms} ms after the tick; it \
                 has to lie well before the timer's next one"
            );
        };

        // Round 1: a deadline in no output, served by the timer alone.
        let ticked =
            next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(MIN_SECS + 2)).await;
        let pinned = pull(&mut core.lock_recover());
        premise_after_tick(ticked, pinned);
        let deadline = pinned + Duration::from_millis(AHEAD_MS);
        let sent = next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(3)).await;
        let unfolded_late_ms = sent.saturating_duration_since(deadline).as_millis();
        println!("UNFOLDED_KEEPALIVE_AFTER_DEADLINE_MS {unfolded_late_ms}");
        assert!(
            unfolded_late_ms <= TICK_MS + SLACK_MS,
            "a deadline in no output left {unfolded_late_ms} ms after it, \
             more than one timer tick ({TICK_MS} ms) plus {SLACK_MS} ms"
        );

        // Round 2: the same pull inside a commit that is refused. Round 1's
        // keepalive went out on a timer tick, which re-armed the timer.
        let ticked = sent;
        let mut pinned = None;
        let refused = dispatch_committed(&action_tx, &core, || {
            pinned = Some(pull(&mut core.lock_recover()));
            Err::<((), TickOutput), _>(Error::NotRunning)
        })
        .await;
        assert!(
            matches!(refused, Err(Error::NotRunning)),
            "the commit's own error comes back: {refused:?}"
        );
        let pinned = pinned.expect("the commit ran");
        premise_after_tick(ticked, pinned);
        let deadline = pinned + Duration::from_millis(AHEAD_MS);
        let sent = next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(3)).await;
        let early_ms = deadline.saturating_duration_since(sent).as_millis();
        let late_ms = sent.saturating_duration_since(deadline).as_millis();
        println!(
            "ERR_COMMIT_KEEPALIVE_AFTER_DEADLINE_MS {late_ms} \
             ERR_COMMIT_KEEPALIVE_BEFORE_DEADLINE_MS {early_ms}"
        );
        assert!(
            early_ms < 20 && late_ms < SLACK_MS,
            "the keepalive an Err commit pulled left {late_ms} ms after its \
             deadline ({early_ms} ms before it); near 800 ms after it, the \
             loop slept to the timer's next tick"
        );

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// LV-1440 (audit 2456 finding 5): [`ActionTx::wake`] called outside a
    /// runtime while the action channel is full keeps its deadline, and the
    /// loop serves it at that deadline, not at the timer's next tick.
    ///
    /// Right after a timer tick (which re-arms the timer about a second
    /// ahead) the link's keepalive is pulled to `AHEAD_MS` ahead under the
    /// lock alone, the action channel is filled with outputs that carry no
    /// deadline, and a thread with no runtime calls `wake` with the core's
    /// deadline. Before the fix that wake was dropped, and the filler
    /// outputs told the loop nothing: the keepalive waited for the tick.
    #[tokio::test(flavor = "current_thread")]
    async fn a_wake_on_a_full_channel_outside_a_runtime_is_served_at_its_deadline() {
        let _serial = HELD_WAKE_CARRIERS.lock().await;
        const AHEAD_MS: u64 = 200;
        const MIN_SECS: u64 = leviculum_core::constants::LINK_KEEPALIVE_MIN_SECS;
        /// Room for the loop's latency and a CPU quota's throttled periods
        /// (100 ms each); the timer's next tick lies about 800 ms after the
        /// deadline.
        const SLACK_MS: u128 = 250;
        let (core, _td) = shared_test_core();

        let peer_identity = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let signing_key = peer_identity.ed25519_verifying().to_bytes();
        let mut peer = leviculum_core::node::NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            leviculum_core::MemoryStorage::with_defaults(),
        );
        let mut destination = Destination::new(
            Some(peer_identity),
            leviculum_core::Direction::In,
            leviculum_core::DestinationType::Single,
            "test",
            &["fullwake"],
        )
        .expect("destination");
        destination.set_accepts_links(true);
        let dest_hash = *destination.hash();
        peer.register_destination(destination);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 3600);
        tokio::time::sleep(Duration::from_millis(20)).await;
        while harness.out_rx.try_recv().is_ok() {}

        let link_id = {
            let mut guard = core.lock_recover();
            let (link_id, _, request) = guard.connect(dest_hash, &signing_key).expect("connect");
            let proof = peer.handle_packet(InterfaceId(0), &handshake_packet(&request));
            let established = guard.handle_packet(InterfaceId(0), &handshake_packet(&proof));
            assert!(
                established
                    .events
                    .iter()
                    .any(|e| matches!(e, NodeEvent::LinkEstablished { .. })),
                "the initiator's link comes up"
            );
            guard
                .link_mut(&link_id)
                .expect("link")
                .set_keepalive_override(Some(MIN_SECS));
            link_id
        };
        let action_tx = ActionTx::detached(harness.action_tx.clone());

        // Sync on the timer: the keepalive the timer arm sends re-arms it a
        // full second ahead.
        let ticked =
            next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(MIN_SECS + 2)).await;

        // Pull the keepalive to `AHEAD_MS` ahead, with no output and no wake.
        let (pinned, deadline_ms) = {
            let mut guard = core.lock_recover();
            let now_ms = guard.now_ms();
            let pinned = std::time::Instant::now();
            guard
                .link_mut(&link_id)
                .expect("link")
                .record_keepalive_sent(now_ms - (MIN_SECS * 1000 - AHEAD_MS));
            let deadline_ms = guard.next_deadline();
            assert_eq!(
                deadline_ms,
                Some(now_ms + AHEAD_MS),
                "premise: the pull made the keepalive the core's next deadline"
            );
            (pinned, deadline_ms)
        };
        let pinned_after_tick_ms = pinned.duration_since(ticked).as_millis();
        assert!(
            pinned_after_tick_ms < 300,
            "premise: the deadline was pinned {pinned_after_tick_ms} ms after the \
             tick; it has to lie well before the timer's next one"
        );

        // Fill the channel. The loop runs only when this task awaits, so it
        // stays full until the wake below has been made.
        let mut filled = 0;
        while harness.action_tx.try_send(TickOutput::empty()).is_ok() {
            filled += 1;
        }
        assert!(
            filled > 0,
            "premise: the channel took outputs before it was full"
        );
        assert!(
            matches!(
                harness.action_tx.try_send(TickOutput::empty()),
                Err(mpsc::error::TrySendError::Full(_))
            ),
            "premise: the channel is full"
        );

        // The wake, from a thread with no runtime.
        let waker = action_tx.clone();
        std::thread::spawn(move || {
            assert!(
                tokio::runtime::Handle::try_current().is_err(),
                "premise: the wake is made outside a runtime"
            );
            waker.wake(deadline_ms);
        })
        .join()
        .expect("the wake thread ends");

        let deadline = pinned + Duration::from_millis(AHEAD_MS);
        let sent = next_keepalive_frame(&mut harness.out_rx, Duration::from_secs(3)).await;
        let early_ms = deadline.saturating_duration_since(sent).as_millis();
        let late_ms = sent.saturating_duration_since(deadline).as_millis();
        println!(
            "FULL_WAKE_KEEPALIVE_AFTER_DEADLINE_MS {late_ms} \
             FULL_WAKE_KEEPALIVE_BEFORE_DEADLINE_MS {early_ms}"
        );
        assert!(
            early_ms < 20 && late_ms < SLACK_MS,
            "the keepalive a full-channel wake carried left {late_ms} ms after \
             its deadline ({early_ms} ms before it); near 800 ms after it, the \
             wake was dropped and the loop slept to the timer's next tick"
        );

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// LV-1440: the store a full-channel wake outside a runtime uses is
    /// bounded. Wakes made while the channel stays full leave exactly one
    /// output behind them once there is room, carrying the earliest of
    /// their deadlines; a later wake only moves it earlier.
    #[test]
    fn full_channel_wakes_outside_a_runtime_hold_one_earliest_deadline() {
        let _serial = HELD_WAKE_CARRIERS.blocking_lock();
        let (tx, mut rx) = mpsc::channel::<TickOutput>(1);
        let action_tx = ActionTx::detached(tx);
        let mut filler = TickOutput::empty();
        filler.next_deadline_ms = Some(9_999);
        action_tx.tx.try_send(filler).expect("room for the filler");
        assert!(tokio::runtime::Handle::try_current().is_err());

        for deadline_ms in [500, 300, 400] {
            action_tx.wake(Some(deadline_ms));
        }

        let first = rx.blocking_recv().expect("the filler");
        assert_eq!(
            first.next_deadline_ms,
            Some(9_999),
            "the filler comes first"
        );

        let give_up = std::time::Instant::now() + Duration::from_secs(2);
        let woken = loop {
            match rx.try_recv() {
                Ok(output) => break Some(output),
                Err(_) if std::time::Instant::now() < give_up => {
                    std::thread::sleep(Duration::from_millis(5));
                }
                Err(_) => break None,
            }
        };
        let woken = woken.expect("the held deadline reaches the channel once there is room");
        assert_eq!(
            woken.next_deadline_ms,
            Some(300),
            "the held deadline is the earliest of the wakes"
        );
        assert!(woken.actions.is_empty() && woken.events.is_empty());

        std::thread::sleep(Duration::from_millis(100));
        assert!(
            rx.try_recv().is_err(),
            "three wakes on a full channel leave one output, not three"
        );
    }

    /// Serialises the tests that start a `lev-held-wake` carrier: the
    /// tests below count those threads process-wide, so a carrier of a
    /// test running beside them would be counted as theirs.
    static HELD_WAKE_CARRIERS: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// The `lev-held-wake` carrier threads alive in this process, by the
    /// name [`ActionTx::hold`] gives them, read from `/proc/self/task`.
    /// +ciris: only Linux has that, so the tests that count them run there.
    #[cfg(target_os = "linux")]
    fn held_wake_carriers() -> usize {
        std::fs::read_dir("/proc/self/task")
            .expect("procfs")
            .filter_map(Result::ok)
            .filter(|task| {
                std::fs::read_to_string(task.path().join("comm"))
                    .map(|comm| comm.trim() == "lev-held-wake")
                    .unwrap_or(false)
            })
            .count()
    }

    /// Wait up to `within` for `idle` to hold; returns whether it did.
    #[cfg(target_os = "linux")]
    fn held_wake_settles(within: Duration, mut idle: impl FnMut() -> bool) -> bool {
        let give_up = std::time::Instant::now() + within;
        while !idle() {
            if std::time::Instant::now() >= give_up {
                return false;
            }
            std::thread::sleep(Duration::from_millis(10));
        }
        true
    }

    /// LV-1440 (audit 2472 condition 1): the carrier of a held wake ends
    /// once it has delivered and the slot stays empty. With the re-carry
    /// check in `carry_held_wake` turned from `||` into `&&`, the carrier
    /// would go round forever and this test sees its thread left running.
    #[cfg(target_os = "linux")]
    #[test]
    fn held_wake_carrier_ends_after_delivery() {
        let _serial = HELD_WAKE_CARRIERS.blocking_lock();
        let (tx, mut rx) = mpsc::channel::<TickOutput>(1);
        let action_tx = ActionTx::detached(tx);
        action_tx
            .tx
            .try_send(TickOutput::empty())
            .expect("room for the filler");
        assert!(tokio::runtime::Handle::try_current().is_err());
        action_tx.wake(Some(300));
        assert!(
            action_tx.held.carrying.load(Ordering::Acquire),
            "premise: a carrier waits for room"
        );
        let filler = rx.blocking_recv().expect("the filler");
        assert_eq!(filler.next_deadline_ms, None, "the filler comes first");
        let mut woken = None;
        held_wake_settles(Duration::from_secs(3), || {
            woken = rx.try_recv().ok();
            woken.is_some()
        });
        let woken = woken.expect("the held deadline reaches the channel within 3 s");
        assert_eq!(woken.next_deadline_ms, Some(300));

        assert!(
            held_wake_settles(Duration::from_secs(3), || held_wake_carriers() == 0),
            "the carrier thread ends once the slot stays empty"
        );
        for _ in 0..200 {
            assert!(
                !action_tx.held.carrying.load(Ordering::Acquire),
                "no carrier keeps running after delivery"
            );
            std::thread::sleep(Duration::from_millis(1));
        }
        assert!(action_tx.held.earliest.lock_recover().is_none());
        assert!(rx.try_recv().is_err(), "one output, not more");
    }

    /// LV-1440 (audit 2472 condition 2): a closed channel ends the carrier
    /// that waits for room (the `reserve` error exit of `carry_held_wake`),
    /// clears `carrying`, and a wake on the closed channel starts none.
    #[cfg(target_os = "linux")]
    #[test]
    fn held_wake_carrier_ends_on_a_closed_channel() {
        let _serial = HELD_WAKE_CARRIERS.blocking_lock();
        let (tx, rx) = mpsc::channel::<TickOutput>(1);
        let action_tx = ActionTx::detached(tx);
        action_tx
            .tx
            .try_send(TickOutput::empty())
            .expect("room for the filler");
        assert!(tokio::runtime::Handle::try_current().is_err());
        action_tx.wake(Some(300));
        assert!(
            action_tx.held.carrying.load(Ordering::Acquire),
            "premise: a carrier waits for room"
        );
        assert!(
            held_wake_settles(Duration::from_secs(3), || held_wake_carriers() == 1),
            "premise: the carrier thread runs"
        );
        drop(rx);

        assert!(
            held_wake_settles(Duration::from_secs(3), || {
                held_wake_carriers() == 0 && !action_tx.held.carrying.load(Ordering::Acquire)
            }),
            "a closed channel ends the carrier and clears `carrying` \
             (carriers {}, carrying {})",
            held_wake_carriers(),
            action_tx.held.carrying.load(Ordering::Acquire)
        );
        action_tx.wake(Some(100));
        std::thread::sleep(Duration::from_millis(50));
        assert_eq!(
            held_wake_carriers(),
            0,
            "a wake on a closed channel starts no carrier"
        );
        assert!(!action_tx.held.carrying.load(Ordering::Acquire));
    }

    /// LV-1440 (audit 2472 condition 3): the hand-off between the carrier
    /// and a wake that arrives while it sends. Four threads with no runtime
    /// wake with distinct deadlines on a channel of capacity 1 while this
    /// thread drains it; once they have joined and the carrier has ended,
    /// the slot is empty and the earliest deadline reached the channel. A
    /// wake that fills the slot after the carrier's take but sees it still
    /// running is left to the carrier's re-carry; without it, that deadline
    /// stays in the slot with no carrier.
    #[cfg(target_os = "linux")]
    #[test]
    fn held_wake_concurrent_wakes_lose_no_deadline() {
        const WAKERS: u64 = 4;
        const WAKES: u64 = 50;
        const TOP_MS: u64 = 10_000;
        let _serial = HELD_WAKE_CARRIERS.blocking_lock();
        let drain = |rx: &mut mpsc::Receiver<TickOutput>, min_seen: &mut u64| {
            let mut any = false;
            while let Ok(output) = rx.try_recv() {
                any = true;
                if let Some(deadline_ms) = output.next_deadline_ms {
                    *min_seen = (*min_seen).min(deadline_ms);
                }
            }
            any
        };
        for round in 0..200u64 {
            let (tx, mut rx) = mpsc::channel::<TickOutput>(1);
            let action_tx = ActionTx::detached(tx);
            action_tx
                .tx
                .try_send(TickOutput::empty())
                .expect("room for the filler");
            let wakers: Vec<_> = (0..WAKERS)
                .map(|w| {
                    let waker = action_tx.clone();
                    std::thread::spawn(move || {
                        assert!(tokio::runtime::Handle::try_current().is_err());
                        for i in 0..WAKES {
                            waker.wake(Some(TOP_MS - (w * WAKES + i)));
                            std::thread::yield_now();
                        }
                    })
                })
                .collect();
            let mut min_seen = u64::MAX;
            while !wakers.iter().all(|h| h.is_finished()) {
                if !drain(&mut rx, &mut min_seen) {
                    std::thread::yield_now();
                }
            }
            for h in wakers {
                h.join().expect("waker ends");
            }
            // Keep draining: a carrier still waiting for room ends only once
            // it has some.
            let settled = held_wake_settles(Duration::from_secs(3), || {
                drain(&mut rx, &mut min_seen);
                held_wake_carriers() == 0 && !action_tx.held.carrying.load(Ordering::Acquire)
            });
            drain(&mut rx, &mut min_seen);
            assert!(settled, "round {round}: the carrier ends");
            assert!(
                action_tx.held.earliest.lock_recover().is_none(),
                "round {round}: a deadline was left in the slot with no carrier"
            );
            assert_eq!(
                min_seen,
                TOP_MS - (WAKERS * WAKES - 1),
                "round {round}: the earliest wake's deadline reached the channel"
            );
        }
    }

    /// The hourly deaf window this lane removes: a SendPacket pushed while
    /// the flush write is stalled must still reach the interface.
    #[tokio::test(flavor = "current_thread")]
    async fn loop_stays_responsive_during_slow_flush() {
        let (core, _td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x1A);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 1);
        gate.entered_rx.recv().await.expect("first flush begins");

        let mut output = TickOutput::empty();
        output
            .actions
            .push(leviculum_core::transport::Action::SendPacket {
                peer: None,
                iface: InterfaceId(0),
                data: vec![0xAB; 32],
            });
        harness.action_tx.send(output).await.expect("loop is live");

        let frame = tokio::time::timeout(Duration::from_secs(2), harness.out_rx.recv())
            .await
            .expect("the loop must dispatch while the flush write is in flight")
            .expect("interface channel open");
        assert_eq!(frame.data, vec![0xAB; 32].into());

        gate.release_tx.send(()).expect("blocked hook receives");
        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// The inbound half of the deaf window: a live announce arriving from an
    /// interface while the flush write is stalled must still be processed
    /// under the (free) node lock — observed as the announced identity
    /// landing in storage before the write is released.
    #[tokio::test(flavor = "current_thread")]
    async fn inbound_processing_proceeds_during_slow_flush() {
        use leviculum_core::{DestinationType, Direction};

        let (core, _td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x4A);

        let harness = spawn_flush_loop(Arc::clone(&core), 1);
        gate.entered_rx.recv().await.expect("flush begins");

        // A real announce from a throwaway peer, fed through the registered
        // interface's incoming channel while the write is gated.
        let peer = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let mut dest = Destination::new(
            Some(peer),
            Direction::In,
            DestinationType::Single,
            "test",
            &["flushgate"],
        )
        .unwrap();
        let dest_hash = dest.hash().into_bytes();
        let announce = dest
            .announce(None, &mut rand_core::OsRng, 12_000, 1_700_000_000)
            .unwrap();
        let mut buf = [0u8; 500];
        let len = announce.pack(&mut buf).unwrap();
        harness
            ._in_tx
            .send(crate::interfaces::IncomingPacket {
                data: buf[..len].to_vec(),
                peer: None,
                radio: None,
            })
            .await
            .expect("loop is live");

        // The identity must land while the flush write is still in flight.
        tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if core
                    .lock_recover()
                    .storage()
                    .get_identity(&dest_hash)
                    .is_some()
                {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the announce must be processed while the flush write is in flight");

        gate.release_tx.send(()).expect("blocked hook receives");
        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// Codeberg #573: the driver's ingest hands the core the peer link an
    /// interface named on the packet. Before it, the loop called
    /// `handle_packet_precomputed` with the bytes alone, so on lnsd no path
    /// entry learned a `via_peer` and no relayed link a peer per side, and
    /// the BLE interface flooded every routed packet (periculum 570: zero
    /// `BLE_TX_ROUTE` lines on the relay, even for its path-table
    /// LinkRequest forward).
    #[tokio::test(flavor = "current_thread")]
    async fn an_inbound_packets_peer_reaches_the_core() {
        use leviculum_core::{DestinationType, Direction};

        let (core, _td) = shared_test_core();
        let harness = spawn_flush_loop(Arc::clone(&core), 3600);

        let identity = leviculum_core::Identity::generate(&mut rand_core::OsRng);
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "test",
            &["peerstamp"],
        )
        .unwrap();
        let dest_hash = dest.hash().into_bytes();
        let announce = dest
            .announce(None, &mut rand_core::OsRng, 12_000, 1_700_000_000)
            .unwrap();
        let mut buf = [0u8; 500];
        let len = announce.pack(&mut buf).unwrap();
        let link = [0x5Bu8; TRUNCATED_HASHBYTES];
        harness
            ._in_tx
            .send(crate::interfaces::IncomingPacket {
                data: buf[..len].to_vec(),
                peer: Some(link),
                radio: None,
            })
            .await
            .expect("loop is live");

        let via_peer = tokio::time::timeout(Duration::from_secs(2), async {
            loop {
                if let Some(path) = core.lock_recover().storage().get_path(&dest_hash) {
                    break path.via_peer;
                }
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("the announce must install a path");
        assert_eq!(
            via_peer,
            Some(link),
            "the path must carry the peer link the announce arrived through"
        );

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// The JoinHandle is the overlap guard: timer fires during an in-flight
    /// write re-arm and do nothing, and the interval after the write settles
    /// retries whatever was dirtied mid-write.
    #[tokio::test(flavor = "current_thread")]
    async fn flush_intervals_never_overlap_and_retry_next_interval() {
        let (core, _td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x2A);

        let harness = spawn_flush_loop(Arc::clone(&core), 1);
        let first = gate.entered_rx.recv().await.expect("first flush begins");
        assert_eq!(first, 1);

        // More than two timer fires pass while the write is gated; each must
        // re-arm without starting a second write.
        tokio::time::sleep(Duration::from_secs(3)).await;
        assert!(
            gate.entered_rx.try_recv().is_err(),
            "a timer fire during an in-flight write must not begin another"
        );

        // Dirtied mid-gate: the settle keeps the flag set, so the next
        // interval retries.
        dirty_identity(&core, 0x2B);
        gate.release_tx.send(()).expect("blocked hook receives");

        let second = tokio::time::timeout(Duration::from_secs(5), gate.entered_rx.recv())
            .await
            .expect("the mid-gate dirtying must be retried on the next interval")
            .expect("hook channel open");
        assert_eq!(second, 2);

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        harness.loop_handle.await.expect("loop exits cleanly");
    }

    /// Shutdown joins the in-flight write before the loop exits, so stop()'s
    /// synchronous flush can never be clobbered by a stale background rename.
    #[tokio::test(flavor = "current_thread")]
    async fn shutdown_joins_the_in_flight_flush_write() {
        use crate::known_destinations::{decode_known_destinations, KNOWN_DESTINATIONS_FILE};

        let (core, td) = shared_test_core();
        let (hook, mut gate) = gated_flush_hook(1);
        core.lock_recover().storage_mut().set_flush_io_hook(hook);
        dirty_identity(&core, 0x3A);

        let mut harness = spawn_flush_loop(Arc::clone(&core), 1);
        gate.entered_rx.recv().await.expect("flush begins");

        harness
            .shutdown_tx
            .send(lifecycle::StopSignal::Stop)
            .expect("loop is live");
        assert!(
            tokio::time::timeout(Duration::from_millis(300), &mut harness.loop_handle)
                .await
                .is_err(),
            "the loop must wait for the in-flight write before exiting"
        );

        gate.release_tx.send(()).expect("blocked hook receives");
        harness.loop_handle.await.expect("loop exits cleanly");

        let bytes = std::fs::read(td.path().join(KNOWN_DESTINATIONS_FILE)).unwrap();
        let entries = decode_known_destinations(&bytes).unwrap();
        assert!(
            entries.contains_key(&[0x3A; TRUNCATED_HASHBYTES]),
            "the joined write must have landed the snapshot on disk"
        );
    }

    // ---- leviculum#42: completion futures at the dispatch layer ---------

    /// Poll a completion exactly once with a no-op waker.
    fn poll_completion<T>(
        fut: &mut completions::Completion<T>,
    ) -> Poll<std::result::Result<T, CompletionError>> {
        let waker = std::task::Waker::noop();
        let mut cx = std::task::Context::from_waker(waker);
        std::future::Future::poll(std::pin::Pin::new(fut), &mut cx)
    }

    /// leviculum#66 — an open circuit sheds directed data BEFORE the packet
    /// reaches `dispatch_actions`, which is where IFAC masking happens. This
    /// is the CPU claim in the issue: a pinned queue was paying an Ed25519
    /// signature per packet it then discarded.
    #[tokio::test(flavor = "current_thread")]
    async fn an_open_circuit_sheds_data_before_it_is_masked() {
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};

        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();

        // Trip the breaker for interface 7 the way three refused ticks would.
        let mut breakers: BTreeMap<usize, breaker::PeerBreaker> = BTreeMap::new();
        let b = breakers.entry(7).or_default();
        for _ in 0..breaker::BREAKER_TRIP_THRESHOLD {
            b.on_send_failed(0);
        }
        assert_eq!(b.state(0), breaker::BreakerState::Open);

        let mut output = TickOutput::empty();
        // A data packet (type bits 0b00) and a proof (0b11) to the same peer.
        output.actions.push(Action::SendPacket {
            iface: InterfaceId(7),
            data: vec![0x00, 0x00, 1, 2, 3],
            peer: None,
        });
        output.actions.push(Action::SendPacket {
            iface: InterfaceId(7),
            data: vec![0x03, 0x00, 9, 9],
            peer: None,
        });

        let counters = PlaneCounters::default();
        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &counters,
            &mut breakers,
            None,
            &mut tokio::time::Instant::now(),
        );

        let b = breakers.get_mut(&7).expect("breaker for the peer");
        assert_eq!(
            b.shed_packets(),
            1,
            "the data packet must be shed before masking"
        );
        assert_eq!(
            counters
                .shed_packets
                .load(std::sync::atomic::Ordering::Relaxed),
            1,
            "the node-wide shed gauge must see it"
        );
    }

    /// leviculum#102 review: a datagram a full interface refuses is shed and
    /// counted, and is NOT a send failure. Fed to the per-peer breaker it
    /// would open the circuit after three ticks, and an open circuit sheds
    /// the link's Channel frames, keepalives and requests too. Here a flood
    /// of datagrams meets a full interface for many ticks; the breaker stays
    /// closed, and once the interface drains a Channel frame goes out.
    #[tokio::test(flavor = "current_thread")]
    async fn a_datagram_flood_at_a_full_interface_never_opens_the_breaker() {
        use crate::interfaces::{
            InterfaceCounters, InterfaceHandle, InterfaceInfo, OutgoingPacket,
        };
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};

        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();
        let (_inc_tx, inc_rx) = tokio::sync::mpsc::channel(1);
        let (out_tx, mut out_rx) = tokio::sync::mpsc::channel(1);
        // Full from the start: every send is refused with BufferFull.
        out_tx
            .try_send(OutgoingPacket {
                data: Arc::from(&[0u8; 4][..]),
                high_priority: false,
                peer: None,
                ph: None,
            })
            .expect("one slot");
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: false,
                path_choice: leviculum_core::transport::PathChoice::Hops,
                id: InterfaceId(9),
                name: "punched".into(),
                hw_mtu: Some(1400),
                is_local_client: false,
                bitrate: None,
                announce_cap_bitrate: None,
                tx_jitter_max_ms: None,
                tx_hold_spread_max_ms: None,
                acquisition: None,
                frame_turnaround_ms: None,
                ifac: None,
                mode: leviculum_core::traits::InterfaceMode::default(),
                kind: leviculum_core::traits::InterfaceKind::Udp,
                ingress_control: Some(false),
            },
            incoming: inc_rx,
            outgoing: out_tx,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: crate::interfaces::ReadySignal::ready_immediate(),
            teardown: None,
        });
        // A link DATA packet, header type 1: flags, hops, link id, context.
        let frame = |context: u8| {
            let mut f = vec![0x00, 0x00];
            f.extend_from_slice(&[0x5A; 16]);
            f.push(context);
            f.extend_from_slice(&[0xAB; 64]);
            f
        };
        let counters = PlaneCounters::default();
        let mut breakers: BTreeMap<usize, breaker::PeerBreaker> = BTreeMap::new();
        let mut retry_queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        let tick = |actions: Vec<Action>,
                    breakers: &mut BTreeMap<usize, breaker::PeerBreaker>,
                    retry_queues: &mut BTreeMap<usize, RetryQueue>,
                    registry: &mut InterfaceRegistry| {
            let mut output = TickOutput::empty();
            output.actions = actions;
            dispatch_output(
                output,
                registry,
                None,
                &core,
                retry_queues,
                &mut std::collections::BTreeSet::new(),
                &mut BTreeMap::new(),
                &BTreeMap::new(),
                None,
                None,
                None,
                &mut BTreeMap::new(),
                &completions,
                &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
                &counters,
                breakers,
                None,
                &mut tokio::time::Instant::now(),
            );
        };
        let ticks = 3 * breaker::BREAKER_TRIP_THRESHOLD as usize;
        for _ in 0..ticks {
            let flood = (0..8)
                .map(|_| Action::SendPacket {
                    iface: InterfaceId(9),
                    data: frame(0xF0),
                    peer: None,
                })
                .collect();
            tick(flood, &mut breakers, &mut retry_queues, &mut registry);
        }
        let now = core.lock_recover().now_ms();
        let state = breakers.get_mut(&9).map(|b| b.state(now));
        assert!(
            matches!(state, None | Some(breaker::BreakerState::Closed)),
            "a datagram flood must not open the circuit: {state:?}"
        );
        assert!(
            retry_queues.values().all(|q| q.is_empty()),
            "shed datagrams never reach the retry queue"
        );
        assert_eq!(
            core.lock_recover().transport_stats().drops_datagram_shed(),
            (ticks * 8) as u64,
            "every shed datagram is counted"
        );

        // The interface drains; the link's Channel frame goes out.
        let _ = out_rx.try_recv();
        tick(
            vec![Action::SendPacket {
                iface: InterfaceId(9),
                data: frame(0x0E),
                peer: None,
            }],
            &mut breakers,
            &mut retry_queues,
            &mut registry,
        );
        let sent = out_rx
            .try_recv()
            .expect("the Channel frame reached the interface");
        assert_eq!(sent.data[18], 0x0E);
    }

    /// leviculum#66 — a proof is never shed, in any breaker state. Dropping the
    /// confirmation the producer is waiting on makes it retransmit, which
    /// raises the offered load exactly when it is already too high.
    #[tokio::test(flavor = "current_thread")]
    async fn an_open_circuit_never_sheds_a_proof() {
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};

        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();

        let mut breakers: BTreeMap<usize, breaker::PeerBreaker> = BTreeMap::new();
        let b = breakers.entry(7).or_default();
        for _ in 0..breaker::BREAKER_TRIP_THRESHOLD {
            b.on_send_failed(0);
        }

        let mut output = TickOutput::empty();
        for _ in 0..5 {
            output.actions.push(Action::SendPacket {
                iface: InterfaceId(7),
                data: vec![0x03, 0x00, 9, 9],
                peer: None,
            });
        }

        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut breakers,
            None,
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(
            breakers.get(&7).expect("breaker").shed_packets(),
            0,
            "proofs outrank the circuit"
        );
    }

    /// leviculum#66 — recovery is announced on the event stream, so a producer
    /// learns it may resume without polling. `PeerCongested` is Control class
    /// precisely so this notice cannot be dropped under load.
    #[tokio::test(flavor = "current_thread")]
    async fn closing_the_circuit_emits_a_congestion_event() {
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};

        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();
        let (mut sink, mut rx) = sink_and_receiver(8, 8);

        let mut breakers: BTreeMap<usize, breaker::PeerBreaker> = BTreeMap::new();
        let b = breakers.entry(7).or_default();
        for _ in 0..breaker::BREAKER_TRIP_THRESHOLD {
            b.on_send_failed(0);
        }
        // Let the cooldown lapse so the next send is the half-open probe.
        assert_eq!(
            b.state(breaker::BREAKER_COOLDOWN_BASE_MS),
            breaker::BreakerState::HalfOpen
        );

        let mut output = TickOutput::empty();
        output.actions.push(Action::SendPacket {
            iface: InterfaceId(7),
            data: vec![0x00, 0x00, 1, 2, 3],
            peer: None,
        });

        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut breakers,
            None,
            &mut tokio::time::Instant::now(),
        );

        // No interface answered, so nothing was refused: the probe counts as a
        // success and the circuit closes.
        let mut saw = false;
        while let Ok(ev) = rx.try_recv() {
            if let NodeEvent::PeerCongested {
                interface_id,
                congested,
                ..
            } = ev
            {
                assert_eq!(interface_id, 7);
                assert!(!congested, "the circuit closed, so this is recovery");
                saw = true;
            }
        }
        assert!(saw, "recovery must be announced on the event stream");
        assert_eq!(
            breakers.get_mut(&7).expect("breaker").state(0),
            breaker::BreakerState::Closed
        );
    }

    /// C2 pin: the completion hook OBSERVES at the dispatch layer — the
    /// registered waiter resolves AND the primary `EventReceiver` still gets
    /// the same event. An observer that consumed would starve the stream the
    /// application already reads.
    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_output_resolves_registered_link_waiter_and_still_forwards_event() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();

        let link_id = LinkId::new([0x42; 16]);
        let mut fut = completions.register_link_established(link_id);
        assert!(poll_completion(&mut fut).is_pending());

        let mut output = TickOutput::empty();
        output.events.push(NodeEvent::LinkEstablished {
            link_id,
            is_initiator: true,
            destination_hash: leviculum_core::DestinationHash::new([0xAA; 16]),
        });

        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(fut.await, Ok(()));
        let ev = rx
            .recv()
            .await
            .expect("the primary receiver must still get the event");
        assert!(
            matches!(ev, NodeEvent::LinkEstablished { .. }),
            "expected LinkEstablished, got {ev:?}"
        );
    }

    /// Daemon mode (`without_events()`, sink None) must still resolve
    /// waiters: the hook sits ahead of event forwarding, on the raw
    /// `TickOutput` the NRF daemon path simply drops.
    #[tokio::test(flavor = "current_thread")]
    async fn dispatch_output_resolves_waiters_in_daemon_mode() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();

        let link_id = LinkId::new([0x43; 16]);
        let fut = completions.register_link_established(link_id);

        let mut output = TickOutput::empty();
        output.events.push(NodeEvent::LinkEstablished {
            link_id,
            is_initiator: true,
            destination_hash: leviculum_core::DestinationHash::new([0xAB; 16]),
        });

        dispatch_output(
            output,
            &mut registry,
            None,
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(fut.await, Ok(()));
    }

    /// leviculum#42 end-to-end, sans-I/O (the #126 two-core harness): an
    /// `await_link_established` registered while the link is Pending resolves
    /// once the proof-bearing `TickOutput` passes through `dispatch_output`
    /// with the node's own registry; a second await after establishment
    /// resolves immediately via the mirror.
    #[tokio::test(flavor = "current_thread")]
    async fn await_link_established_resolves_through_dispatch_on_never_started_node() {
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};
        use leviculum_core::{
            Destination, DestinationType, Direction, Identity, NoStorage, NodeCoreBuilder,
            ProofStrategy,
        };

        fn one_packet(output: &TickOutput) -> Vec<u8> {
            let data: Vec<Vec<u8>> = output
                .actions
                .iter()
                .map(|a| match a {
                    Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => {
                        data.clone()
                    }
                })
                .collect();
            assert_eq!(data.len(), 1, "expected exactly one outbound packet");
            data.into_iter().next().unwrap()
        }

        // Responder: bare sans-I/O core owning a link-accepting destination.
        let identity = Identity::generate(&mut rand_core::OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut responder =
            NodeCoreBuilder::new().build(rand_core::OsRng, SystemClock::new(), NoStorage);
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "driverapp",
            &["completions"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        dest.set_proof_strategy(ProofStrategy::All);
        let dest_hash = *dest.hash();
        responder.register_destination(dest);

        // The driver under test: daemon-mode ReticulumNode, never started.
        let td = tempfile::tempdir().expect("tempdir");
        let core = NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            crate::storage::Storage::new(td.path()).unwrap(),
        );
        let node = ReticulumNode::new(core, Vec::new(), None, false, 60, 4, 4);

        let (link_id, _routed, out) = node
            .inner()
            .lock()
            .unwrap()
            .connect(dest_hash, &signing_key)
            .expect("connect");

        // Registered while Pending: nothing to resolve yet.
        let mut fut = node.await_link_established(&link_id);
        assert!(poll_completion(&mut fut).is_pending());

        // Shuttle by hand: request over, proof back; the proof's TickOutput
        // goes through the dispatch layer exactly as the live loop would.
        let request = one_packet(&out);
        let out = responder.handle_packet(InterfaceId(0), &request);
        let proof = one_packet(&out);
        let out = node
            .inner()
            .lock()
            .unwrap()
            .handle_packet(InterfaceId(0), &proof);

        let inner = node.inner();
        let mut registry = InterfaceRegistry::new();
        dispatch_output(
            out,
            &mut registry,
            None,
            &inner,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &node.completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );

        assert_eq!(fut.await, Ok(()));

        // Immediate-resolve path: the mirror answers a second await without
        // any event in flight.
        assert_eq!(node.await_link_established(&link_id).await, Ok(()));
    }

    /// Surface (b), C2 pin: a tap subscriber receives the event AND the
    /// primary `EventReceiver` still gets it — the tap is fed clones at the
    /// dispatch layer, it never consumes from the two-plane channels.
    #[tokio::test(flavor = "current_thread")]
    async fn tap_receives_events_without_consuming_primary() {
        let (core, _td) = shared_test_core();
        let mut registry = InterfaceRegistry::new();
        let completions = CompletionRegistry::new();
        let mut tap = completions.subscribe();

        let mut output = TickOutput::empty();
        output.events.push(NodeEvent::LinkEstablished {
            link_id: LinkId::new([0x44; 16]),
            is_initiator: false,
            destination_hash: leviculum_core::DestinationHash::new([0xAC; 16]),
        });

        let (mut sink, mut rx) = sink_and_receiver(8, 8);
        dispatch_output(
            output,
            &mut registry,
            Some(&mut sink),
            &core,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );

        match tap.try_recv() {
            Some(TapEvent::Event(NodeEvent::LinkEstablished { link_id, .. })) => {
                assert_eq!(link_id, LinkId::new([0x44; 16]));
            }
            other => panic!("the tap must see the event, got {other:?}"),
        }
        let ev = rx
            .recv()
            .await
            .expect("the primary receiver must be unaffected by the tap");
        assert!(
            matches!(ev, NodeEvent::LinkEstablished { .. }),
            "expected LinkEstablished, got {ev:?}"
        );
    }

    /// merge/pr253 review finding: the remote-management `/status` responder
    /// commits its response Resource through `core.send_response_resource`
    /// directly, so it must note the send like every driver send path does —
    /// an un-noted transfer's terminal event under-counts `pending_sends` and
    /// its link-scoped sweep resolves a waiter belonging to the NEXT send on
    /// the link: the stale-sweep class 3d3d74f closed for app sends, reopened
    /// through the mgmt side door.
    #[tokio::test(flavor = "current_thread")]
    async fn mgmt_response_resource_is_noted_and_does_not_sweep_the_next_sends_waiter() {
        use leviculum_core::traits::InterfaceMode;
        use leviculum_core::transport::{Action, InterfaceId, TickOutput};
        use leviculum_core::{
            Destination, DestinationType, Direction, Identity, NoStorage, NodeCoreBuilder,
            ProofStrategy, RequestPolicy,
        };

        fn packets(out: &TickOutput) -> Vec<Vec<u8>> {
            out.actions
                .iter()
                .map(|a| match a {
                    Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => {
                        data.clone()
                    }
                })
                .collect()
        }

        // The driver under test, owning the destination the mgmt client calls.
        let td = tempfile::tempdir().expect("tempdir");
        let core = NodeCoreBuilder::new().build(
            rand_core::OsRng,
            SystemClock::new(),
            crate::storage::Storage::new(td.path()).unwrap(),
        );
        let node = ReticulumNode::new(core, Vec::new(), None, false, 60, 4, 4);

        let identity = Identity::generate(&mut rand_core::OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "driverapp",
            &["mgmtnote"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        dest.set_proof_strategy(ProofStrategy::All);
        let dest_hash = *dest.hash();
        {
            let inner = node.inner();
            let mut core = inner.lock().unwrap();
            core.register_destination(dest);
            core.register_request_handler(dest_hash, "/status", RequestPolicy::AllowAll);
        }

        // The mgmt-client role: a bare sans-I/O core initiating the link.
        let mut peer =
            NodeCoreBuilder::new().build(rand_core::OsRng, SystemClock::new(), NoStorage);
        let (peer_link_id, _routed, out) = peer.connect(dest_hash, &signing_key).expect("connect");

        // Hand-shuttle until both sides go quiet. Observation stays manual:
        // nothing reaches the completion registry until the test dispatches
        // it, which is what lets the stale window be constructed exactly.
        let mut node_outputs: Vec<TickOutput> = Vec::new();
        let mut to_node: Vec<Vec<u8>> = packets(&out);
        type PeerCore = leviculum_core::node::NodeCore<rand_core::OsRng, SystemClock, NoStorage>;
        let pump = |peer: &mut PeerCore,
                    to_node: &mut Vec<Vec<u8>>,
                    node_outputs: &mut Vec<TickOutput>| {
            for _ in 0..16 {
                let mut to_peer: Vec<Vec<u8>> = Vec::new();
                for pkt in to_node.drain(..) {
                    let out = node
                        .inner()
                        .lock()
                        .unwrap()
                        .handle_packet(InterfaceId(0), &pkt);
                    to_peer.extend(packets(&out));
                    node_outputs.push(out);
                }
                if to_peer.is_empty() {
                    break;
                }
                for pkt in to_peer.drain(..) {
                    let out = peer.handle_packet(InterfaceId(0), &pkt);
                    to_node.extend(packets(&out));
                }
                if to_node.is_empty() {
                    break;
                }
            }
        };
        pump(&mut peer, &mut to_node, &mut node_outputs);

        // The peer requests /status over the established link.
        let (_req_id, out) = peer
            .send_request(&peer_link_id, "/status", None, None)
            .expect("request over the established link");
        let mut to_node = packets(&out);
        pump(&mut peer, &mut to_node, &mut node_outputs);

        let (link_id, request_id) = node_outputs
            .iter()
            .find_map(|o| {
                o.events.iter().find_map(|e| match e {
                    NodeEvent::RequestReceived {
                        link_id,
                        request_id,
                        ..
                    } => Some((*link_id, *request_id)),
                    _ => None,
                })
            })
            .expect("the /status request must reach the node");

        // A responder whose inventory inflates the response past the link
        // MDU, forcing the response-Resource branch (the branch under test).
        let stats_map: crate::interfaces::InterfaceStatsMap =
            Arc::new(std::sync::Mutex::new(BTreeMap::new()));
        let inventory = crate::interfaces::inventory::InterfaceInventory::shared();
        {
            let mut inv = inventory.lock_recover();
            for i in 0..16usize {
                inv.add_listener(
                    1000 + i,
                    crate::interfaces::inventory::ListenerRow {
                        identity: crate::interfaces::inventory::InterfaceIdentity {
                            name: format!(
                                "TCPServerInterface[padding-{}/198.51.100.{}:4242]",
                                "x".repeat(64),
                                i
                            ),
                            short_name: format!("listener-{i}"),
                            type_name: "TCPServerInterface",
                            parent: None,
                        },
                        bitrate: 10_000_000,
                        hw_mtu: 262_144,
                        mode: InterfaceMode::Full,
                        announce_rate: (None, None, None),
                        ifac_size_bits: None,
                        departed_rxb: 0,
                        departed_txb: 0,
                        bound_addr: None,
                        admission: None,
                    },
                );
            }
        }
        let responder = RemoteMgmtResponder::new(
            stats_map,
            inventory,
            std::time::Instant::now(),
            AutoPeerCount::default(),
        );
        let resp = responder
            .handle_request(
                &node.inner(),
                &link_id,
                &request_id,
                "/status",
                &[],
                &node.completions,
            )
            .expect("a /status request gets a response");

        // Shuttle the response Resource to completion; the proof-bearing
        // terminal TickOutput is HELD, not dispatched — the stale window
        // (transfer complete in core, terminal event not yet observed).
        let mut to_node: Vec<Vec<u8>> = Vec::new();
        for pkt in packets(&resp) {
            let out = peer.handle_packet(InterfaceId(0), &pkt);
            to_node.extend(packets(&out));
        }
        pump(&mut peer, &mut to_node, &mut node_outputs);
        let term_idx = node_outputs
            .iter()
            .position(|o| {
                o.events.iter().any(|e| {
                    matches!(
                        e,
                        NodeEvent::ResourceCompleted {
                            is_sender: true,
                            ..
                        }
                    )
                })
            })
            .expect("the response resource must complete sender-side");
        let term = node_outputs.swap_remove(term_idx);

        // The NEXT send on the same link: note + register, exactly the pair
        // `send_resource_awaited` performs before dispatching.
        node.completions.note_send_began(link_id);
        let mut fut = node.completions.register_resource_sent([0xB1; 32], link_id);
        assert!(poll_completion(&mut fut).is_pending());

        // Only now does the mgmt transfer's terminal event dispatch.
        let inner = node.inner();
        let mut registry = InterfaceRegistry::new();
        dispatch_output(
            term,
            &mut registry,
            None,
            &inner,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &node.completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );
        assert!(
            poll_completion(&mut fut).is_pending(),
            "the mgmt response's terminal event must not sweep the next send's waiter"
        );

        // The newer send's own terminal event is what resolves it.
        let mut own = TickOutput::empty();
        own.events.push(NodeEvent::ResourceCompleted {
            link_id,
            resource_hash: [0xB1; 32],
            data: Vec::new(),
            metadata: None,
            is_sender: true,
            segment_index: 1,
            total_segments: 1,
        });
        dispatch_output(
            own,
            &mut registry,
            None,
            &inner,
            &mut BTreeMap::new(),
            &mut std::collections::BTreeSet::new(),
            &mut BTreeMap::new(),
            &BTreeMap::new(),
            None,
            None,
            None,
            &mut BTreeMap::new(),
            &node.completions,
            &mut SegmentAssembler::new(segments::DEFAULT_MAX_ASSEMBLED_RESOURCE_SIZE),
            &PlaneCounters::default(),
            &mut BTreeMap::new(),
            None,
            &mut tokio::time::Instant::now(),
        );
        assert!(matches!(poll_completion(&mut fut), Poll::Ready(Ok(_))));
    }

    /// mvr (orders 1317, 1320): an announce committed before a new
    /// connection registers reaches that connection once.
    ///
    /// The field record is the phone's mailbox in the facade test
    /// `a_file_travels_both_ways_with_python_lxmf`: its home announce waited
    /// in the action channel while the loop took the new-interface branch,
    /// whose interface-up re-announce sent the destination on the new
    /// connection, and the queued broadcast reached it a second time. With
    /// the delivery announce that made three inside a millisecond, and the
    /// Python peer held the third (`leviculum-std/tests/mvr/a_third_announce_on_a_fresh_interface_waits_at_python.rs`).
    ///
    /// Both channels hold their message before the loop runs, and `select!`
    /// picks between the two ready branches at random, so each round is
    /// either order. Without the drain in Branch 5, a round that took the
    /// interface first counted two; sixteen rounds miss that order with
    /// probability 2^-16. With it every round counts one, whatever the order.
    #[tokio::test(flavor = "current_thread")]
    async fn an_announce_committed_before_a_new_interface_reaches_it_once() {
        use crate::interfaces::{InterfaceCounters, InterfaceInfo};
        use leviculum_core::packet::{Packet, PacketType};
        use leviculum_core::{Destination, DestinationType, Direction, Identity};

        for round in 0..16 {
            let (core, _td) = shared_test_core();
            let dest = Destination::new(
                Some(Identity::generate(&mut rand_core::OsRng)),
                Direction::In,
                DestinationType::Single,
                "mvr1320",
                &["home"],
            )
            .expect("destination");
            let hash = *dest.hash();
            let committed = {
                let mut core = core.lock_recover();
                core.register_destination(dest);
                core.announce_destination(&hash, None).expect("announce")
            };
            let harness = spawn_flush_loop(Arc::clone(&core), 3600);

            let (_in_tx, in_rx) = mpsc::channel(4);
            let (out_tx, mut out_rx) = mpsc::channel(8);
            let new_iface = InterfaceHandle {
                next_tag: None,
                egress: Default::default(),
                info: InterfaceInfo {
                    transit: true,
                    id: InterfaceId(1),
                    name: "tcp_client_1".into(),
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
                    kind: leviculum_core::traits::InterfaceKind::Tcp,
                    ingress_control: None,
                    path_choice: leviculum_core::transport::PathChoice::Hops,
                },
                incoming: in_rx,
                outgoing: out_tx,
                counters: Arc::new(InterfaceCounters::new()),
                credit: None,
                ready: crate::interfaces::ReadySignal::ready_immediate(),
                teardown: None,
            };

            // Committed first, the connection after: the core's order.
            harness
                .action_tx
                .send(committed)
                .await
                .expect("loop is live");
            harness
                ._new_iface_tx
                .send(new_iface)
                .await
                .expect("loop is live");
            for _ in 0..50 {
                tokio::task::yield_now().await;
            }

            let mut count = 0;
            while let Ok(frame) = out_rx.try_recv() {
                if let Ok(packet) = Packet::unpack(&frame.data) {
                    if packet.flags.packet_type == PacketType::Announce
                        && &packet.destination_hash == hash.as_bytes()
                    {
                        count += 1;
                    }
                }
            }
            harness
                .shutdown_tx
                .send(lifecycle::StopSignal::Stop)
                .expect("loop is live");
            harness.loop_handle.await.expect("loop exits cleanly");
            assert_eq!(
                count, 1,
                "round {round}: the new interface carried the destination's announce {count} times"
            );
        }
    }

    /// +ciris (leviculum#111): a host that looks now and then misses nothing
    /// that a connection moved before it closed.
    #[tokio::test]
    async fn a_closed_connection_stays_in_the_totals() {
        let storage = tempfile::tempdir().expect("tempdir");
        let node = |name| ReticulumNodeBuilder::new().storage_path(storage.path().join(name));
        let server = node("server").add_tcp_server("127.0.0.1:0".parse().expect("address"));
        let mut server = server.build().await.expect("build");
        server.start().await.expect("start");
        let mut moved = 0;
        for round in 0..2 {
            let client = node("client").add_tcp_client(server.tcp_listen_addrs()[0]);
            let mut client = client.build().await.expect("build");
            client.start().await.expect("start");
            // It says something on connecting.
            let received = || {
                let totals = server.wire_totals();
                let tcp = totals.iter().filter(|total| total.kind.as_str() == "tcp");
                tcp.map(|total| total.rx_bytes).sum::<u64>()
            };
            let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
            while received() <= moved {
                let now = tokio::time::Instant::now();
                assert!(now < deadline, "round {round}: nothing counted");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            client.stop().await.expect("stop");
            while !server.interface_stats().is_empty() {
                let now = tokio::time::Instant::now();
                assert!(now < deadline, "round {round}: still listed");
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
            assert!(received() > moved, "round {round}: forgotten");
            moved = received();
        }
        server.stop().await.expect("stop");
    }

    /// +ciris (leviculum#131): the driver holds a closed connection a little
    /// longer than the core does, and says once more how it stands. That is not
    /// kept: a server that ran for long would have it of every connection.
    #[tokio::test]
    async fn closed_connections_leave_nothing_in_the_core() {
        const CONNECTIONS: usize = 128;
        let storage = tempfile::tempdir().expect("tempdir");
        let server = ReticulumNodeBuilder::new().storage_path(storage.path().join("server"));
        let server = server.add_tcp_server("127.0.0.1:0".parse().expect("address"));
        let mut server = server.build().await.expect("build");
        server.start().await.expect("start");
        let deadline = tokio::time::Instant::now() + Duration::from_secs(60);
        let before = server.heap_census().transport;
        for connection in 0..CONNECTIONS {
            let at = server.tcp_listen_addrs()[0];
            let mut stream = Some(tokio::net::TcpStream::connect(at).await.expect("connect"));
            for listed in [1, 0] {
                while server.interface_stats().len() != listed {
                    let now = tokio::time::Instant::now();
                    assert!(now < deadline, "connection {connection}: not {listed}");
                    tokio::time::sleep(Duration::from_millis(1)).await;
                }
                stream = None;
            }
            drop(stream);
        }
        // Of each its index stays, in a queue that doubles.
        let kept = server.heap_census().transport.saturating_sub(before);
        assert!(kept <= 16 * CONNECTIONS + 256, "{kept} bytes are left");
        server.stop().await.expect("stop");
    }

    /// The core takes a tunnel only on a connection to one peer, and only the
    /// driver can tell it that an accepted connection is one.
    #[tokio::test]
    async fn an_accepted_connection_carries_a_tunnel() {
        let storage = tempfile::tempdir().expect("tempdir");
        let node = |name| ReticulumNodeBuilder::new().storage_path(storage.path().join(name));
        let server = node("server").enable_transport(true);
        let server = server.add_tcp_server("127.0.0.1:0".parse().expect("address"));
        #[cfg(feature = "websocket")]
        let (server, websocket) = {
            let listener = std::net::TcpListener::bind("127.0.0.1:0").expect("bind");
            let at = listener.local_addr().expect("address");
            (server.add_websocket_server_listener(listener), at)
        };
        let mut server = server.build().await.expect("build");
        server.start().await.expect("start");
        let client = node("client").add_tcp_client(server.tcp_listen_addrs()[0]);
        #[cfg(feature = "websocket")]
        let client = client.add_websocket_interface(format!("ws://{websocket}"));
        let mut client = client.build().await.expect("build");
        client.start().await.expect("start");

        let connections = 1 + usize::from(cfg!(feature = "websocket"));
        let deadline = tokio::time::Instant::now() + Duration::from_secs(15);
        while server.inner.lock_recover().tunnel_count() < connections {
            let now = tokio::time::Instant::now();
            assert!(now < deadline, "the server lacks a tunnel to its client");
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
        client.stop().await.expect("stop");
        server.stop().await.expect("stop");
    }
}

/// Item 4 of the 2026-09-21 hygiene batch: the per-interface retry
/// bookkeeping a departing interface leaves behind.
///
/// Interface ids are monotonic (`register_interface` hands out a fresh
/// one per accepted client), so a map keyed by id and never removed
/// from grows for the life of the process. `retry_queues` and
/// `retry_queue_warned` were already cleared on the way down;
/// `retry_queue_max_depth` was not, and unlike the other two it
/// survives the queue going empty, which is how the other two are
/// pruned in the steady state.
#[cfg(test)]
mod interface_retry_state_teardown_tests {
    use std::collections::{BTreeMap, BTreeSet, VecDeque};

    use super::{forget_interface_retry_state, RetryFrame, RetryQueue};

    /// THE pin: after teardown, nothing keyed by the departed id is
    /// left in any of the three maps, and the surviving interface is
    /// untouched.
    #[test]
    fn a_departing_interface_leaves_no_retry_bookkeeping_behind() {
        let departing = 7usize;
        let staying = 8usize;

        let mut queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        queues.insert(
            departing,
            VecDeque::from(vec![RetryFrame::untagged(vec![0xAAu8; 4])]),
        );
        queues.insert(
            staying,
            VecDeque::from(vec![RetryFrame::untagged(vec![0xBBu8; 4])]),
        );

        let mut warned: BTreeSet<usize> = BTreeSet::new();
        warned.insert(departing);
        warned.insert(staying);

        let mut max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        max_depth.insert(departing, 42);
        max_depth.insert(staying, 3);

        let purged =
            forget_interface_retry_state(departing, &mut queues, &mut warned, &mut max_depth);

        assert_eq!(
            purged.map(|q| q.len()),
            Some(1),
            "the frames still queued come back so the caller can report the loss"
        );
        assert!(!queues.contains_key(&departing), "queue forgotten");
        assert!(!warned.contains(&departing), "warn flag forgotten");
        assert!(
            !max_depth.contains_key(&departing),
            "the high-water mark belongs to an interface that is gone; the next \
             interface handed this id starts at zero"
        );

        assert!(
            queues.contains_key(&staying),
            "the live interface keeps its queue"
        );
        assert!(warned.contains(&staying), "and its warn flag");
        assert_eq!(
            max_depth.get(&staying).copied(),
            Some(3),
            "and its watermark"
        );
    }

    /// An interface that never queued a frame still has a watermark if
    /// it ever warned; teardown must not depend on the queue existing.
    #[test]
    fn teardown_is_total_even_with_no_queue_left() {
        let mut queues: BTreeMap<usize, RetryQueue> = BTreeMap::new();
        let mut warned: BTreeSet<usize> = BTreeSet::new();
        let mut max_depth: BTreeMap<usize, usize> = BTreeMap::new();
        max_depth.insert(5, 11);

        let purged = forget_interface_retry_state(5, &mut queues, &mut warned, &mut max_depth);

        assert!(purged.is_none(), "no queue, nothing to report as lost");
        assert!(
            max_depth.is_empty(),
            "an empty queue is the steady state, so it cannot be what prunes the watermark"
        );
    }
}

/// A shared instance client prices its first hop with the daemon's
/// `first_hop_timeout` answer (leviculum#480), end to end: an in-process
/// daemon on a real RPC socket, a client attached to it, and the link the
/// client opens or the receipt of a packet it sends (leviculum#485). The core half (`connect_with_first_hop_timeout`) is
/// pinned in `leviculum-std/tests/link_establishment_timeout_parity.rs`.
#[cfg(test)]
mod first_hop_timeout_tests {
    use super::*;
    use leviculum_core::constants::{MTU, TRUNCATED_HASHBYTES};
    use leviculum_core::packet::{HeaderType, Packet, PacketType, TransportType};
    use leviculum_core::traits::Clock;
    use leviculum_core::transport::Action;
    use leviculum_core::{Destination, DestinationType, Direction, Identity, MemoryStorage};
    use rand_core::OsRng;

    /// The daemon's next hop toward the destination: an SF9-class LoRa
    /// modem, the run-475 radio.
    const NEXT_HOP_BPS: u32 = 1757;

    /// The interface both nodes learn the path on. Not one the drivers
    /// spawned, so nothing ever transmits on it; the cores only need a path
    /// that names it.
    const PATH_IFACE: usize = 77;

    struct FixedClock;

    impl Clock for FixedClock {
        fn now_ms(&self) -> u64 {
            1_000_000
        }
    }

    /// A destination's announce as a relay re-emits it one hop out (header
    /// Type 2, wire hops 1), so a receiver records the path at hops 2.
    fn relayed_announce() -> (DestinationHash, Vec<u8>) {
        let mut origin = leviculum_core::node::NodeCoreBuilder::new().build(
            OsRng,
            FixedClock,
            MemoryStorage::with_defaults(),
        );
        let dest = Destination::new(
            Some(Identity::generate(&mut OsRng)),
            Direction::In,
            DestinationType::Single,
            "test",
            &["first", "hop"],
        )
        .expect("destination");
        let hash = *dest.hash();
        origin.register_destination(dest);
        let out = origin.announce_destination(&hash, None).expect("announce");
        let raw = out
            .actions
            .iter()
            .map(|a| match a {
                Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => data.clone(),
            })
            .next()
            .expect("announce must produce an outbound packet");
        let mut packet = Packet::unpack(&raw).expect("unpack");
        assert_eq!(packet.flags.packet_type, PacketType::Announce);
        packet.flags.header_type = HeaderType::Type2;
        packet.flags.transport_type = TransportType::Transport;
        packet.transport_id = Some([0xAA; TRUNCATED_HASHBYTES]);
        packet.hops = 1;
        let mut buf = [0u8; MTU];
        let len = packet.pack(&mut buf).expect("pack");
        (hash, buf[..len].to_vec())
    }

    /// Hand `frame` to a node's core on [`PATH_IFACE`] and return the hops
    /// the path was recorded at.
    fn learn_path(node: &ReticulumNode, dest: &DestinationHash, frame: &[u8]) -> u8 {
        let inner = node.inner();
        let mut core = inner.lock_recover();
        let _ = core.handle_packet(InterfaceId(PATH_IFACE), frame);
        core.get_path_clone(dest.as_bytes())
            .expect("the announce must install a path")
            .hops
    }

    /// The pending link's establishment timeout and the jitter it drew.
    fn timeout_and_jitter(node: &ReticulumNode, link_id: &LinkId) -> (u64, u16) {
        let inner = node.inner();
        let core = inner.lock_recover();
        let link = core.link(link_id).expect("pending link");
        (
            link.establishment_timeout_ms(),
            link.establishment_jitter_permille(),
        )
    }

    /// `base` with a link's jitter on top, as `establishment_timeout_ms`
    /// adds it (Codeberg #129).
    fn jittered(base: u64, jitter_permille: u16) -> u64 {
        base + base * u64::from(jitter_permille) / 1000
    }

    /// The establishment timeout a client gets for a 2-hop destination,
    /// whose daemon prices the next hop at [`NEXT_HOP_BPS`]. The client
    /// uses `client_identity`; it holds the daemon's RPC key only when that
    /// is the daemon's own transport identity, as a client sharing the
    /// daemon's storage does.
    async fn client_timeout(tag: &str, same_identity_as_daemon: bool) -> (u64, u16) {
        client_measure(tag, same_identity_as_daemon, Measure::Link).await
    }

    /// What [`client_measure`] reads off the client once the path stands.
    enum Measure {
        /// The establishment timeout and jitter of a link the client opens.
        Link,
        /// The timeout of the receipt for a single packet the client sends
        /// (leviculum#485); the jitter slot is 0, receipts carry none.
        Receipt,
    }

    /// [`client_timeout`], generalised over what the client is asked to
    /// price: a link or a single packet's receipt.
    async fn client_measure(
        tag: &str,
        same_identity_as_daemon: bool,
        measure: Measure,
    ) -> (u64, u16) {
        client_measure_in(tag, same_identity_as_daemon, measure, None).await
    }

    /// [`client_measure`] with the daemon's storage at `config_dir/storage`
    /// and the client told that directory, as a client is told the config
    /// directory of the daemon it joins. `None` keeps both apart.
    async fn client_measure_in(
        tag: &str,
        same_identity_as_daemon: bool,
        measure: Measure,
        config_dir: Option<std::path::PathBuf>,
    ) -> (u64, u16) {
        let identity = Identity::generate(&mut OsRng);
        let instance = format!("firsthop_{tag}_{}", std::process::id());
        let ports = free_port_pair(); // +ciris: see free_port_pair
        let daemon_storage = tempfile::tempdir().expect("daemon storage");
        let daemon_storage_path = match &config_dir {
            Some(dir) => dir.join("storage"),
            None => daemon_storage.path().to_path_buf(),
        };
        let mut daemon = on_ports(ReticulumNodeBuilder::new(), ports)
            .identity(identity.clone())
            .enable_transport(true)
            .share_instance(true)
            .instance_name(instance.clone())
            .storage_path(daemon_storage_path)
            .build()
            .await
            .expect("build daemon");
        daemon.start().await.expect("start daemon");

        let client_identity = if same_identity_as_daemon {
            identity
        } else {
            Identity::generate(&mut OsRng)
        };
        let client_storage = tempfile::tempdir().expect("client storage");
        // Without a directory of its own the client is pointed at an empty
        // one, never the host's default, whose key is no test's business.
        let client_config_dir = config_dir.unwrap_or_else(|| client_storage.path().join("rns"));
        let mut client = on_ports(ReticulumNodeBuilder::new(), ports)
            .identity(client_identity)
            .enable_transport(false)
            .connect_to_shared_instance(&instance)
            .shared_instance_config_dir(client_config_dir)
            .storage_path(client_storage.path().to_path_buf())
            .build()
            .await
            .expect("build client");
        client.start().await.expect("start client");

        let (dest, frame) = relayed_announce();
        {
            let inner = daemon.inner();
            inner
                .lock_recover()
                .register_interface_bitrate(PATH_IFACE, NEXT_HOP_BPS);
        }
        assert_eq!(learn_path(&daemon, &dest, &frame), 2);
        assert_eq!(
            daemon
                .inner()
                .lock_recover()
                .next_hop_interface_bitrate(dest.as_bytes()),
            Some(NEXT_HOP_BPS),
            "the daemon must price the next hop at the bitrate it was given"
        );
        assert_eq!(learn_path(&client, &dest, &frame), 2);
        assert_eq!(
            client
                .inner()
                .lock_recover()
                .next_hop_interface_bitrate(dest.as_bytes()),
            None,
            "the client must have no bitrate of its own for the next hop"
        );

        let measured = match measure {
            Measure::Link => {
                let handle = client.connect(&dest, &[0x33; 32]).await.expect("connect");
                timeout_and_jitter(&client, handle.link_id())
            }
            Measure::Receipt => {
                let packet_hash = client
                    .send_single_packet(&dest, b"receipt probe")
                    .await
                    .expect("send single packet");
                let inner = client.inner();
                let core = inner.lock_recover();
                let receipt = core
                    .storage()
                    .get_receipt(&packet_hash)
                    .expect("the send must create a receipt");
                (receipt.timeout_ms, 0)
            }
        };

        client.stop().await.expect("stop client");
        daemon.stop().await.expect("stop daemon");
        measured
    }

    /// The daemon answers 8.2766 s for its SF9-class next hop, and the
    /// client's link carries Python's initiator timeout for that answer on a
    /// 2-hop path: 2276 + 6000 * 3 = 20 276 ms before jitter. Before #480
    /// the client never asked and priced the hop at 300 bit/s, 31 333 ms.
    // Unix paths and sockets (CIRIS fork: the Windows lane).
    #[cfg(unix)]
    #[tokio::test]
    async fn shared_instance_client_takes_the_daemons_first_hop_timeout() {
        let (timeout, jitter) = client_timeout("answer", true).await;
        assert_eq!(
            timeout,
            jittered(20_276, jitter),
            "jitter {jitter} permille on a 20 276 ms base; 31 333 ms is the unanswered fallback"
        );
    }

    /// leviculum#485: the same answer prices a single packet's receipt as
    /// Python's client prices it (Packet.py:433-434): the daemon's 8 276 ms
    /// plus 6000 ms per hop on the 2-hop path, 20 276 ms. Before #485 the
    /// client priced it at 300 bit/s, 31 333 ms.
    #[tokio::test]
    async fn shared_instance_client_prices_a_receipt_with_the_daemons_answer() {
        let (timeout, _) = client_measure("receipt", true, Measure::Receipt).await;
        assert_eq!(timeout, 20_276, "31 333 ms is the unanswered fallback");
    }

    /// A receipt the daemon does not answer for keeps the fallback: 13 333
    /// ms for the hop at 300 bit/s, plus 6000 ms, plus 6000 ms per hop.
    #[tokio::test]
    async fn shared_instance_client_receipt_without_an_answer_keeps_the_fallback() {
        let (timeout, _) = client_measure("receiptnoanswer", false, Measure::Receipt).await;
        assert_eq!(timeout, 31_333);
    }

    /// A client the daemon does not answer (here: one without the daemon's
    /// RPC key) keeps the conservative fallback, 31 333 ms before jitter.
    /// 1119: a client with an identity of its own (loquax's device identity,
    /// lnpnd's, any client keeping its own storage) asks with the key of the
    /// daemon's config directory, as a Python client does: its rpc_key is the
    /// hash of `Transport.identity`, which it loads from
    /// `<configdir>/storage/transport_identity` (Reticulum.py:355-356,
    /// Transport.py:218-220), never the application's identity. Keyed with
    /// its own, every first-hop question failed authentication.
    #[tokio::test]
    async fn a_client_with_its_own_identity_asks_with_the_daemons_key() {
        let config_dir = tempfile::tempdir().expect("daemon config dir");
        let (timeout, jitter) = client_measure_in(
            "ownidentity",
            false,
            Measure::Link,
            Some(config_dir.path().to_path_buf()),
        )
        .await;
        assert_eq!(
            timeout,
            jittered(20_276, jitter),
            "jitter {jitter} permille on a 20 276 ms base; 31 333 ms is the unanswered fallback"
        );
    }

    #[tokio::test]
    async fn shared_instance_client_without_an_answer_keeps_the_fallback() {
        let (timeout, jitter) = client_timeout("noanswer", false).await;
        assert_eq!(
            timeout,
            jittered(31_333, jitter),
            "jitter {jitter} permille"
        );
    }

    // +ciris: on Windows a named shared instance listens on a port hashed
    // from its name, which can fall in one of the host's excluded port
    // ranges, and the daemon's bind then fails with 10013 (WSAEACCES). There
    // both ends take TCP on two ports the OS has just handed out, so neither
    // is excluded. Elsewhere the builders are left as they were.
    #[cfg(unix)]
    fn free_port_pair() -> Option<(u16, u16)> {
        None
    }

    #[cfg(not(unix))]
    fn free_port_pair() -> Option<(u16, u16)> {
        let bind = || std::net::TcpListener::bind("127.0.0.1:0").expect("bind 127.0.0.1:0");
        let (data, control) = (bind(), bind());
        let port = |l: &std::net::TcpListener| l.local_addr().expect("local addr").port();
        Some((port(&data), port(&control)))
    }

    fn on_ports(builder: ReticulumNodeBuilder, ports: Option<(u16, u16)>) -> ReticulumNodeBuilder {
        match ports {
            Some((data, control)) => {
                builder.shared_instance_transport(crate::interfaces::SharedInstanceTransport {
                    tcp: true,
                    data_port: Some(data),
                    control_port: Some(control),
                })
            }
            None => builder,
        }
    }
}

// +ciris: a link's Channel sequence watermarks, in its own file so no cited
// line moves.
mod seq_stats;
// +ciris (leviculum#100): the NAT type and direct-link outcomes, in its own
// file so no cited line moves.
mod nat_report;

// +ciris (leviculum#101): router port mapping, the node side; its own file so
// no cited line moves.
mod port_mapping;

#[cfg(test)]
mod intake_tests; // +ciris leviculum#48
mod peer_limits; // +ciris leviculum#48, own file so no cited line moves
mod planes; // +ciris leviculum#48, own file so no cited line moves

#[cfg(test)]
mod what_is_on; // +ciris

mod host_key; // +ciris, own file so no cited line moves
pub use host_key::HostKey;
