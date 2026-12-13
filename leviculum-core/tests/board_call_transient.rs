//! What ONE core call costs a board's heap while it runs (LV-1006, the
//! byte oracle O2 and the allocator oracle O3 of its design record).
//!
//! # Why this file exists
//!
//! RAK4631, T114 and Pocket boards panicked with "memory allocation of N
//! bytes failed" where most N are multiples of one event: 1728, 3456 and
//! 6912 B match an event list doubling to 8, 16 and 32 slots, and 4752 to
//! 6696 B match an exact-size copy of 22 to 31 events. The panics name an
//! allocation inside one core call, so this file measures one core call:
//! the bytes it has live at its worst instant over what was live when it
//! was entered, and the bytes it leaves behind once its output is dropped.
//!
//! Rows, each at full tables (32 paths, 16 cached announces, the board's
//! `EmbeddedStorage` caps):
//!
//!  * `peer_up`: a BLE peer comes up and the cached announces are
//!    re-offered to it (`reoffer_stored_announces_to_peer`), since LV-1006
//!    `REOFFER_CHUNK` of them in this call and the rest in the calls after
//!    it (`peer_up_reoffer_completes_over_later_calls`,
//!    `peer_lost_between_partial_reoffer_calls`);
//!  * `peer_lost`: the peer every one of the 32 paths runs through is lost;
//!  * `stall_tick`: the first `handle_timeout` after thread mode stood
//!    still for 12 s (the field's `THREAD_STALL beat_age_ms=11835`);
//!  * `one_announce`: the control, one relayed announce through
//!    `handle_packet`.
//!
//! LV-1006 order A adds the instrument for one `handle_timeout` with
//! several sources due at once (`heap_of_one_tick_per_mixture_of_due_sources`,
//! `every_source_drains_and_progresses_when_everything_is_due`), judged
//! against the register `board_call_transient_register.txt`.
//!
//! The ceiling a call may cost is `CALL_TRANSIENT_BYTES`
//! (`leviculum-heap-budget`, provisional until the bench run at full
//! tables). It is asserted on the peer-up call and on every call of its
//! spread re-offer, on the `peer_lost` call and on every call of its
//! spread `PathLost` reports, and on every call that pays both debts at
//! once, beside due relay rebroadcasts too (audit 2423,
//! `owed_reoffer_and_owed_losses_share_one_call_bound`,
//! `owed_work_beside_due_rebroadcasts_adds_nothing_to_the_tick`). Besides
//! that the file asserts what holds by
//! construction, so it is a pin and a positive control, and it PRINTS the
//! numbers:
//!
//!  * the instrument saw the call (a call that emitted N events has at
//!    least N `NodeEvent`s live in its output);
//!  * the replay of the peer-up call into a board pool at the field's
//!    worst free heap is printed with whether an allocation returned null;
//!    `replay_positive_control` shows that the replay and its bisection
//!    do report a null where the free tail is too small;
//!  * the stall tick, which allocates nothing, is pinned at zero.
//!
//! Host sizes are larger than the board's (8-byte pointers, a larger
//! `NodeEvent`), so a host figure is expected to be an upper bound of the
//! board's. That is reasoned, not measured on a board. The replay leaves
//! its free bytes as ONE contiguous tail, the best case a fragmented field
//! heap can offer, so `null=no` at the field's free heap does not clear a
//! call of the field panics.
//!
//! Run: `cargo test -p leviculum-core --test board_call_transient -- --nocapture`

mod common;

use std::cell::Cell;
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use rand_core::OsRng;

use common::alloc_instrument::{
    armed, live, peak, replay, take_instrument, take_trace, tracker_reset, AttributingAlloc, Op,
    Replay, PEAK,
};

use leviculum_core::constants::{
    LINK_REQUEST_MAX_RETRIES, MTU, PATHFINDER_RW_MS, RECEIPT_TIMEOUT_DEFAULT_MS,
    TRUNCATED_HASHBYTES,
};
use leviculum_core::embedded_storage::EmbeddedStorage;
use leviculum_core::link::LinkState;
use leviculum_core::packet::{HeaderType, Packet, TransportType};
use leviculum_core::traits::Clock;
use leviculum_core::transport::{
    AnnounceTxOccasion, TransportEvent, OWED_CALL_EVENTS, PATH_LOST_CHUNK, REOFFER_CHUNK,
};
use leviculum_core::{
    Action, DeliveryError, Destination, DestinationHash, DestinationType, Direction, Identity,
    InterfaceId, LinkId, NodeCore, NodeCoreBuilder, NodeEvent, TickOutput,
};
use leviculum_heap_budget::CALL_TRANSIENT_BYTES;

// The instrument is `common::alloc_instrument`: the attributing allocator
// with its per-thread window, and the trace of the ops it attributes for the
// replay into a board pool.

#[global_allocator]
static ALLOC: AttributingAlloc = AttributingAlloc;

/// What one call cost, as the oracle reports it.
struct CallCost {
    /// Peak live bytes during the call minus live at entry.
    peak: usize,
    /// Live bytes once the call's output is dropped, minus live at entry.
    after_drop: usize,
    /// Events in the call's output.
    events: usize,
    /// Actions in the call's output.
    actions: usize,
    /// The ops the call made, in order.
    trace: Vec<Op>,
}

/// Measure one call: the window opens right before it and closes right
/// after its output is dropped.
fn measure(call: impl FnOnce() -> TickOutput) -> CallCost {
    tracker_reset();
    let (events, actions) = armed(|| {
        let out = call();
        (out.events.len(), out.actions.len())
    });
    let trace = take_trace();
    CallCost {
        peak: peak(),
        after_drop: live(),
        events,
        actions,
        trace,
    }
}

// ---------------------------------------------------------------------------
// The fixture: a board-shaped node at full tables
// ---------------------------------------------------------------------------

const START_MS: u64 = 1_000_000;
const SERIAL: usize = 0;
const LORA: usize = 1;
const BLE: usize = 2;
/// The board's path table (`EmbeddedStorage`, `path_table` cap 32).
const PATH_CAP: usize = 32;
const P1: [u8; TRUNCATED_HASHBYTES] = [0x11; TRUNCATED_HASHBYTES];
const P2: [u8; TRUNCATED_HASHBYTES] = [0x22; TRUNCATED_HASHBYTES];
const P3: [u8; TRUNCATED_HASHBYTES] = [0x33; TRUNCATED_HASHBYTES];

#[derive(Clone)]
struct StepClock(Rc<Cell<u64>>);

impl StepClock {
    fn advance(&self, ms: u64) {
        self.0.set(self.0.get() + ms);
    }
}

impl Clock for StepClock {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
}

type Board = NodeCore<OsRng, StepClock, EmbeddedStorage>;

/// The boards' shape: transport on, `EmbeddedStorage`, serial, LoRa and
/// BLE named as the firmware names them.
fn make_board() -> (Box<Board>, StepClock) {
    let clock = StepClock(Rc::new(Cell::new(START_MS)));
    let mut node = NodeCoreBuilder::new().enable_transport(true).build_boxed(
        OsRng,
        clock.clone(),
        EmbeddedStorage::new(),
    );
    node.set_interface_name(SERIAL, "serial".into());
    node.set_interface_name(LORA, "lora_sx1262".into());
    node.set_interface_name(BLE, "ble_nrf".into());
    (node, clock)
}

/// A relayed announce of a fresh destination: Header 2, wire hops 1, the
/// shape a Python transport instance forwards it in.
fn relayed_announce(now_ms: u64) -> Vec<u8> {
    relayed_announce_of(&mut fresh_destination(), now_ms)
}

fn fresh_destination() -> Destination {
    Destination::new(
        Some(Identity::generate(&mut OsRng)),
        Direction::In,
        DestinationType::Single,
        "lxmf",
        &["delivery"],
    )
    .expect("destination")
}

/// A relayed announce of `dest`, a new emission of it at `now_ms`.
fn relayed_announce_of(dest: &mut Destination, now_ms: u64) -> Vec<u8> {
    let ann = dest
        .announce(None, &mut OsRng, now_ms, now_ms / 1000)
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

/// Run the clock forward until every relay ladder has fired and retired.
fn drain_ladders(node: &mut Board, clock: &StepClock) {
    for _ in 0..120 {
        clock.advance(500);
        drop(node.handle_timeout());
    }
}

/// A board with its path table full: `PATH_CAP` relayed paths, either
/// through the serial port (`via = None`) or all through one BLE peer.
fn full_board(via: Option<[u8; TRUNCATED_HASHBYTES]>) -> (Box<Board>, StepClock) {
    let (mut node, clock) = make_board();
    for _ in 0..PATH_CAP {
        let raw = relayed_announce(clock.now_ms());
        let out = match via {
            None => node.handle_packet(InterfaceId(SERIAL), &raw),
            Some(peer) => node.handle_packet_from_peer(InterfaceId(BLE), peer, &raw),
        };
        drop(out);
        // 2 Hz, under the 3 Hz ingress burst threshold of a new
        // interface: every announce is installed, none is held.
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    (node, clock)
}

fn print_row(row: &str, c: &CallCost) {
    let mut sizes: HashMap<usize, usize> = HashMap::new();
    for op in &c.trace {
        if let Op::Alloc { size, .. } = *op {
            *sizes.entry(size).or_insert(0) += 1;
        }
    }
    let mut largest: Vec<(usize, usize)> = sizes.into_iter().collect();
    largest.sort_by_key(|entry| std::cmp::Reverse(entry.0));
    let top: Vec<String> = largest
        .iter()
        .take(6)
        .map(|(size, n)| format!("{size}x{n}"))
        .collect();
    println!(
        "CALL_TRANSIENT row={row} peak_minus_entry={} after_drop_minus_entry={} \
         events={} actions={} ops={} largest_requests={}",
        c.peak,
        c.after_drop,
        c.events,
        c.actions,
        c.trace.len(),
        top.join(","),
    );
}

/// The instrument saw the call: an output of `events` events holds at
/// least that many `NodeEvent`s, all allocated inside the window.
fn assert_saw_the_call(row: &str, c: &CallCost) {
    assert!(
        c.peak >= c.events * std::mem::size_of::<NodeEvent>(),
        "{row}: peak {} B is below the {} events the output alone holds; the \
         window did not see the call",
        c.peak,
        c.events,
    );
}

// ---------------------------------------------------------------------------
// O3: the replay into a board pool at the field's worst free heap
// ---------------------------------------------------------------------------

/// The board's heap (`leviculum-nrf/heap-budget`, `HEAP_SIZE`).
const BOARD_HEAP_SIZE: usize = 96 * 1024;
/// The recorded worst free heap: the field T114 44 s before its 6912 B
/// panic (`[HEAP] used=71268 free=27036`, LV-1006).
const FIELD_WORST_FREE: usize = 27_036;

/// Replay `trace` into a board pool (`BOARD_HEAP_SIZE`) pre-filled so that
/// `leave_free` bytes remain as one contiguous tail at its end: the best
/// case a fragmented field heap can offer.
fn board_replay(trace: &[Op], leave_free: usize) -> Replay {
    replay(trace, BOARD_HEAP_SIZE, Some(leave_free))
}

/// The least contiguous free heap the trace replays through without a
/// null, by bisection over the pre-fill.
fn least_free_that_fits(trace: &[Op]) -> usize {
    let (mut lo, mut hi) = (64usize, BOARD_HEAP_SIZE - 64);
    while lo < hi {
        let mid = (lo + hi) / 2;
        if board_replay(trace, mid).null_at.is_none() {
            hi = mid;
        } else {
            lo = mid + 1;
        }
    }
    lo
}

fn report_replay(row: &str, c: &CallCost) {
    let r = board_replay(&c.trace, FIELD_WORST_FREE);
    let least = least_free_that_fits(&c.trace);
    match r.null_at {
        Some(null) => println!(
            "CALL_REPLAY row={row} pool={BOARD_HEAP_SIZE} free_at_entry={} null=yes \
             null_request={} free_at_null={} least_free_that_fits={least}",
            r.free_at_entry, null.size, null.free,
        ),
        None => println!(
            "CALL_REPLAY row={row} pool={BOARD_HEAP_SIZE} free_at_entry={} null=no \
             peak_in_pool={} least_free_that_fits={least}",
            r.free_at_entry, r.peak_in_pool,
        ),
    }
}

// ---------------------------------------------------------------------------
// The rows
// ---------------------------------------------------------------------------

/// A measurement, not a check: it prints the event sizes of the target
/// the suite runs on, so a host figure above can be set against the
/// board's (32-bit pointers, a smaller `NodeEvent`). It asserts nothing
/// and cannot fail on a product change; no oracle in this file relies on
/// a relation between the two sizes.
#[test]
fn measure_event_sizes_on_this_target() {
    println!(
        "EVENT_SIZE target_pointer_width={} node_event={} transport_event={}",
        usize::BITS,
        std::mem::size_of::<NodeEvent>(),
        std::mem::size_of::<TransportEvent>(),
    );
}

/// O2 + O3, row `peer_up`: a BLE peer comes up at full tables.
#[test]
fn peer_up_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    print_row("peer_up", &cost);
    report_replay("peer_up", &cost);
    // Pin: the call re-offers the first REOFFER_CHUNK of the 16 cached
    // announces, one event each (LV-1006); the other 12 go out on the
    // following calls (`peer_up_reoffer_completes_over_later_calls`).
    // Before LV-1006 all 16 went out here.
    assert_eq!(
        cost.events, REOFFER_CHUNK,
        "one event per re-offer of this call"
    );
    assert_saw_the_call("peer_up", &cost);
    assert!(
        cost.peak <= CALL_TRANSIENT_BYTES,
        "peer_up raised the live heap by {} B, over CALL_TRANSIENT_BYTES {} B",
        cost.peak,
        CALL_TRANSIENT_BYTES,
    );
}

/// What one call of a sequence did, measured without forgetting what the
/// earlier calls of the sequence left live.
#[derive(Clone)]
struct SeqCall {
    /// Peak live bytes during the call minus live at its entry.
    peak: usize,
    /// Re-offered destinations, in emission order.
    reoffered: Vec<[u8; TRUNCATED_HASHBYTES]>,
    /// Packets the call addressed to the BLE peer `P2`.
    sends_to_p2: usize,
    /// Destinations the call reported as `PathLost`, in emission order.
    lost: Vec<[u8; TRUNCATED_HASHBYTES]>,
    /// Announce emissions of the call that are not re-offers (relay
    /// ladders, path responses, own announces).
    other_announces: usize,
    /// The destinations of those emissions, in emission order (LV-1006
    /// order A: which relay rebroadcasts a call paid).
    others: Vec<[u8; TRUNCATED_HASHBYTES]>,
    /// `LinkClosed` events of the call (a node-side source).
    links_closed: usize,
    /// `DeliveryFailed` events with a timeout: receipts that timed out in
    /// the call (`check_receipt_timeouts`).
    delivery_timeouts: usize,
    /// Every event of the call's output.
    events: usize,
}

/// Run one call of a sequence inside the window: its peak is taken from
/// the live bytes at its entry, while blocks of earlier calls stay counted,
/// so `live()` after the sequence is what the whole sequence retained.
fn seq_call(call: impl FnOnce() -> TickOutput) -> SeqCall {
    let entry = live();
    PEAK.store(entry, Ordering::Relaxed);
    let out = armed(call);
    let peak_minus_entry = peak().saturating_sub(entry);
    // Read outside the window, so the test's own lists are not counted as
    // the core's.
    let reoffered: Vec<[u8; TRUNCATED_HASHBYTES]> = out
        .events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::AnnounceTransmitted {
                destination_hash,
                occasion: AnnounceTxOccasion::Reoffer,
                ..
            } => Some(*destination_hash.as_bytes()),
            _ => None,
        })
        .collect();
    let sends_to_p2 = out
        .actions
        .iter()
        .filter(|a| {
            matches!(a, Action::SendPacket { iface, peer: Some(p), .. }
                if *iface == InterfaceId(BLE) && *p == P2)
        })
        .count();
    let lost: Vec<[u8; TRUNCATED_HASHBYTES]> = out
        .events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::PathLost { destination_hash } => Some(*destination_hash.as_bytes()),
            _ => None,
        })
        .collect();
    let others: Vec<[u8; TRUNCATED_HASHBYTES]> = out
        .events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::AnnounceTransmitted {
                destination_hash,
                occasion,
                ..
            } if *occasion != AnnounceTxOccasion::Reoffer => Some(*destination_hash.as_bytes()),
            _ => None,
        })
        .collect();
    let links_closed = out
        .events
        .iter()
        .filter(|e| matches!(e, NodeEvent::LinkClosed { .. }))
        .count();
    let delivery_timeouts = out
        .events
        .iter()
        .filter(|e| {
            matches!(
                e,
                NodeEvent::DeliveryFailed {
                    error: DeliveryError::Timeout,
                    ..
                }
            )
        })
        .count();
    let events = out.events.len();
    drop(out);
    SeqCall {
        peak: peak_minus_entry,
        reoffered,
        sends_to_p2,
        lost,
        other_announces: others.len(),
        others,
        links_closed,
        delivery_timeouts,
        events,
    }
}

/// The calls the driver makes while the core asks for one at once (the
/// deadline is due): the following `handle_timeout`s of a spread re-offer.
fn due_ticks(node: &mut Board, clock: &StepClock, calls: &mut Vec<SeqCall>) {
    for _ in 0..64 {
        match node.next_deadline() {
            Some(due) if due <= clock.now_ms() => calls.push(seq_call(|| node.handle_timeout())),
            _ => return,
        }
    }
    panic!("the core kept asking for a call 64 times in a row");
}

/// A first peer `P3` comes up, takes its whole re-offer and is lost again,
/// so the BLE interface's own bounded bookkeeping (its outgoing-announce
/// frequency samples, `record_outgoing_announce`) exists before a measured
/// sequence: what such a sequence leaves live is then the re-offer's alone.
fn warm_ble(node: &mut Board, clock: &StepClock) {
    drop(node.handle_interface_peer_up(InterfaceId(BLE), P3));
    let mut warm = Vec::new();
    due_ticks(node, clock, &mut warm);
    drop(node.handle_interface_peer_lost(InterfaceId(BLE), P3));
    clock.advance(1_000);
}

/// O2, the peer-up's re-offer spread over the calls after it (LV-1006,
/// design edge cases 2 and 5): every call of the sequence stays under the
/// bound, all 16 cached announces reach the peer, each once, in path-table
/// order, one packet each, and nothing of the re-offer stays live once the
/// sequence is done.
#[test]
fn peer_up_reoffer_completes_over_later_calls() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    warm_ble(&mut node, &clock);
    let order: Vec<[u8; TRUNCATED_HASHBYTES]> =
        node.path_table_entries().iter().map(|e| e.hash).collect();
    tracker_reset();
    let mut calls = vec![seq_call(|| {
        node.handle_interface_peer_up(InterfaceId(BLE), P2)
    })];
    due_ticks(&mut node, &clock, &mut calls);
    let retained = live();

    let reoffered: Vec<_> = calls.iter().flat_map(|c| c.reoffered.clone()).collect();
    let sends: usize = calls.iter().map(|c| c.sends_to_p2).sum();
    println!(
        "REOFFER_SEQ calls={} reoffered={} sends_to_p2={sends} retained_after_drop={retained}",
        calls.len(),
        reoffered.len()
    );
    assert_eq!(reoffered.len(), 16, "every cached announce is re-offered");
    assert_eq!(sends, 16, "one packet to the peer per re-offer");
    let mut unique = reoffered.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), 16, "no announce is re-offered twice");
    let positions: Vec<usize> = reoffered
        .iter()
        .map(|d| {
            order
                .iter()
                .position(|o| o == d)
                .expect("a path of the table")
        })
        .collect();
    assert!(
        positions.windows(2).all(|w| w[0] < w[1]),
        "re-offers go out in path-table order: {positions:?}"
    );
    assert!(
        calls.len() > 1,
        "the re-offer was spread: {} call(s)",
        calls.len()
    );
    for (i, c) in calls.iter().enumerate() {
        println!(
            "REOFFER_SEQ call={i} peak_minus_entry={} reoffered={} sends_to_p2={}",
            c.peak,
            c.reoffered.len(),
            c.sends_to_p2
        );
        assert!(
            c.peak <= CALL_TRANSIENT_BYTES,
            "call {i} of the re-offer raised the live heap by {} B, over \
             CALL_TRANSIENT_BYTES {} B",
            c.peak,
            CALL_TRANSIENT_BYTES,
        );
        assert!(
            c.reoffered.len() <= REOFFER_CHUNK,
            "call {i}: over the chunk"
        );
    }
    assert_eq!(
        retained, 0,
        "the sequence left {retained} B live once its outputs were dropped"
    );
}

/// O2, the peer is lost between two partial calls of its re-offer (LV-1006,
/// design edge case 4): nothing is addressed to it afterwards, and what the
/// owed re-offer held is freed, so the sequence leaves nothing live.
#[test]
fn peer_lost_between_partial_reoffer_calls() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    warm_ble(&mut node, &clock);
    tracker_reset();
    let first = seq_call(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    assert_eq!(
        first.reoffered.len(),
        REOFFER_CHUNK,
        "premise: the first call is partial"
    );
    assert!(
        live() > 0,
        "premise: the owed re-offer holds heap between the calls"
    );
    let lost = seq_call(|| node.handle_interface_peer_lost(InterfaceId(BLE), P2));
    let mut after = Vec::new();
    due_ticks(&mut node, &clock, &mut after);
    clock.advance(1_000);
    after.push(seq_call(|| node.handle_timeout()));
    let retained = live();
    let late_reoffers: usize = after.iter().map(|c| c.reoffered.len()).sum();
    let late_sends: usize = after.iter().map(|c| c.sends_to_p2).sum::<usize>() + lost.sends_to_p2;
    println!(
        "REOFFER_LOST first={} lost_peak={} later_calls={} late_reoffers={late_reoffers} \
         late_sends_to_p2={late_sends} retained_after_drop={retained}",
        first.reoffered.len(),
        lost.peak,
        after.len(),
    );
    assert_eq!(late_reoffers, 0, "nothing is re-offered to a lost peer");
    assert_eq!(late_sends, 0, "nothing is addressed to a lost peer");
    assert_eq!(
        retained, 0,
        "the sequence left {retained} B live once its outputs were dropped"
    );
}

/// O2 + O3, row `peer_lost`: the peer all 32 paths run through is lost.
#[test]
fn peer_lost_with_every_path() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(Some(P1));
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_lost(InterfaceId(BLE), P1));
    print_row("peer_lost", &cost);
    report_replay("peer_lost", &cost);
    // Pin: the call reports the first PATH_LOST_CHUNK of the 32 losses
    // (LV-1006); the rest go out on the following calls
    // (`peer_lost_reports_every_path_over_later_calls`). Before LV-1006
    // all 32 went out here.
    assert_eq!(
        cost.events, PATH_LOST_CHUNK,
        "one PathLost per path of this call"
    );
    assert_eq!(node.path_count(), 0, "premise: every path ran via P1");
    assert_saw_the_call("peer_lost", &cost);
    assert!(
        cost.peak <= CALL_TRANSIENT_BYTES,
        "peer_lost raised the live heap by {} B, over CALL_TRANSIENT_BYTES {} B",
        cost.peak,
        CALL_TRANSIENT_BYTES,
    );
}

/// O2 + O3, row `stall_tick`: the first tick after a 12 s stall.
///
/// Pin: at full tables with every relay ladder drained, nothing falls due
/// 12 s later (paths expire after days, the announce cache after its own
/// lifetime, and no ladder is left), so the stall tick emits no event and
/// allocates nothing; an empty output `Vec` does not allocate. The tick is
/// therefore not one of the calls the field panics name. A change that
/// makes this tick emit events or allocate (a catch-up burst after a
/// stall, say) turns this red and has to be looked at as a new transient.
#[test]
fn tick_after_a_stall_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(12_000);
    let cost = measure(|| node.handle_timeout());
    print_row("stall_tick", &cost);
    report_replay("stall_tick", &cost);
    assert_eq!(cost.events, 0, "the stall tick emits no event");
    assert_eq!(cost.actions, 0, "the stall tick emits no action");
    assert_eq!(
        cost.peak, 0,
        "the stall tick allocates nothing at drained full tables"
    );
    assert_saw_the_call("stall_tick", &cost);
}

/// O2 control, row `one_announce`: one relayed announce at full tables.
#[test]
fn one_announce_at_full_tables() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let raw = relayed_announce(clock.now_ms());
    let cost = measure(|| node.handle_packet(InterfaceId(SERIAL), &raw));
    print_row("one_announce", &cost);
    report_replay("one_announce", &cost);
    assert!(cost.events >= 1, "the announce was seen");
    assert_saw_the_call("one_announce", &cost);
}

/// Positive control of O3: the replay and its bisection can report a null.
///
/// Without it every `CALL_REPLAY` line could read `null=no` because the
/// pre-fill took no space, and every row would stay green. A synthetic
/// 8192 B request must fail with 4096 B left free and fit with 16384 B;
/// on the recorded peer-up trace the bisection's answer must be a true
/// edge, clean at `least` and null one byte below it.
#[test]
fn replay_positive_control() {
    let _instrument = take_instrument();
    let big = [Op::Alloc {
        ptr: 0x1000,
        size: 8192,
        align: 8,
    }];
    assert!(
        board_replay(&big, 4096).null_at.is_some(),
        "replay must report a null when the request exceeds the free tail"
    );
    assert!(
        board_replay(&big, 16_384).null_at.is_none(),
        "replay must not report a null when the request fits"
    );

    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let cost = measure(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    let least = least_free_that_fits(&cost.trace);
    println!(
        "REPLAY_CONTROL row=peer_up least_free_that_fits={least} ops={}",
        cost.trace.len()
    );
    assert!(least > 64, "the trace needs more than the floor: {least}");
    assert!(
        board_replay(&cost.trace, least).null_at.is_none(),
        "the least fit must replay without a null"
    );
    assert!(
        board_replay(&cost.trace, least - 1).null_at.is_some(),
        "one byte less than the least fit must give a null"
    );
}

/// Announce `SendPacket`s on BLE addressed to `who` in one call's output.
fn announces_to(out: &TickOutput, who: [u8; TRUNCATED_HASHBYTES]) -> usize {
    out.actions
        .iter()
        .filter(|a| match a {
            Action::SendPacket {
                iface,
                peer: Some(p),
                data,
                ..
            } => {
                *iface == InterfaceId(BLE)
                    && *p == who
                    && Packet::unpack(data).is_ok_and(|pk| {
                        pk.flags.packet_type == leviculum_core::packet::PacketType::Announce
                    })
            }
            _ => false,
        })
        .count()
}

/// Runs `handle_timeout` while the core asks for a call at once, counting
/// the announces each of `who` receives.
fn announces_while_due<const N: usize>(
    node: &mut Board,
    clock: &StepClock,
    who: [[u8; TRUNCATED_HASHBYTES]; N],
) -> [usize; N] {
    let mut n = [0; N];
    for _ in 0..64 {
        match node.next_deadline() {
            Some(due) if due <= clock.now_ms() => {
                let out = node.handle_timeout();
                for (count, peer) in n.iter_mut().zip(who) {
                    *count += announces_to(&out, peer);
                }
            }
            _ => return n,
        }
    }
    panic!("the core kept asking for a call 64 times in a row");
}

/// Attack (audit 2422): the loss of peer P1 must not cancel the re-offer
/// still owed to peer P2 on the same interface, and nothing is addressed to
/// P1 after its loss.
#[test]
fn audit_losing_one_peer_keeps_another_peers_owed_reoffer() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let up1 = node.handle_interface_peer_up(InterfaceId(BLE), P1);
    assert_eq!(
        announces_to(&up1, P1),
        REOFFER_CHUNK,
        "premise: P1's re-offer is partial after its peer-up"
    );
    drop(up1);
    let up2 = node.handle_interface_peer_up(InterfaceId(BLE), P2);
    let mut to_p2 = announces_to(&up2, P2);
    drop(up2);
    assert!(to_p2 < 16, "premise: P2's re-offer is still owed");
    let lost = node.handle_interface_peer_lost(InterfaceId(BLE), P1);
    to_p2 += announces_to(&lost, P2);
    let mut to_p1 = announces_to(&lost, P1);
    drop(lost);
    let [later_p2, later_p1] = announces_while_due(&mut node, &clock, [P2, P1]);
    to_p2 += later_p2;
    to_p1 += later_p1;
    assert_eq!(
        to_p2, 16,
        "P1's loss cancelled re-offers owed to P2: only {to_p2} of 16 reached P2"
    );
    assert_eq!(to_p1, 0, "{to_p1} announces addressed to P1 after its loss");
}

/// Attack (audit 2422): a peer-lost report for the same peer bytes on
/// another interface must not cancel the re-offer owed on BLE.
#[test]
fn audit_same_peer_lost_on_another_interface_keeps_the_ble_reoffer() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(None);
    clock.advance(1_000);
    let up = node.handle_interface_peer_up(InterfaceId(BLE), P2);
    let mut to_p2 = announces_to(&up, P2);
    drop(up);
    assert!(to_p2 < 16, "premise: P2's re-offer is still owed");
    let lost = node.handle_interface_peer_lost(InterfaceId(LORA), P2);
    to_p2 += announces_to(&lost, P2);
    drop(lost);
    let [later] = announces_while_due(&mut node, &clock, [P2]);
    to_p2 += later;
    assert_eq!(
        to_p2, 16,
        "a loss on LoRa cancelled the BLE re-offer: {to_p2} of 16 reached P2"
    );
}

/// O2, the peer-lost's reports spread over the calls after it (LV-1006):
/// every call of the sequence stays under the bound, each of the 32 lost
/// paths is reported once, in the order the paths were removed, and
/// nothing of the owed reports stays live once the sequence is done
/// (design edge case 4).
#[test]
fn peer_lost_reports_every_path_over_later_calls() {
    let _instrument = take_instrument();
    let (mut node, clock) = full_board(Some(P1));
    clock.advance(1_000);
    let order: Vec<[u8; TRUNCATED_HASHBYTES]> =
        node.path_table_entries().iter().map(|e| e.hash).collect();
    tracker_reset();
    let mut calls = vec![seq_call(|| {
        node.handle_interface_peer_lost(InterfaceId(BLE), P1)
    })];
    due_ticks(&mut node, &clock, &mut calls);
    let retained = live();
    let lost: Vec<_> = calls.iter().flat_map(|c| c.lost.clone()).collect();
    println!(
        "PATH_LOST_SEQ calls={} lost={} retained_after_drop={retained}",
        calls.len(),
        lost.len()
    );
    assert_eq!(lost, order, "every lost path is reported once, in order");
    assert_eq!(node.path_count(), 0, "every path ran via P1");
    assert!(
        calls.len() > 1,
        "the reports were spread: {} call(s)",
        calls.len()
    );
    for (i, c) in calls.iter().enumerate() {
        println!(
            "PATH_LOST_SEQ call={i} peak_minus_entry={} lost={}",
            c.peak,
            c.lost.len()
        );
        assert!(
            c.peak <= CALL_TRANSIENT_BYTES,
            "call {i} of the peer-lost raised the live heap by {} B, over \
             CALL_TRANSIENT_BYTES {} B",
            c.peak,
            CALL_TRANSIENT_BYTES,
        );
        assert!(c.lost.len() <= PATH_LOST_CHUNK, "call {i}: over the chunk");
    }
    assert!(
        node.next_deadline().is_none_or(|d| d > clock.now_ms()),
        "nothing is owed once every loss is reported"
    );
    assert_eq!(
        retained, 0,
        "the sequence left {retained} B live once its outputs were dropped"
    );
}

/// The lost peer comes back up between two partial calls of its reports
/// and one destination whose report is still owed is learned through it
/// again (LV-1006): the owed report of that destination is not emitted,
/// since its path stands and the loss is no news; every other loss is
/// reported once. Covers the re-learned skip of the owed `PathLost` drive.
#[test]
fn peer_back_up_between_partial_peer_lost_calls() {
    let _instrument = take_instrument();
    let (mut node, clock) = make_board();
    let mut dests = Vec::new();
    for _ in 0..PATH_CAP {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
        dests.push(dest);
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    clock.advance(1_000);
    let order: Vec<[u8; TRUNCATED_HASHBYTES]> =
        node.path_table_entries().iter().map(|e| e.hash).collect();

    let first = seq_call(|| node.handle_interface_peer_lost(InterfaceId(BLE), P1));
    assert_eq!(
        first.lost.len(),
        PATH_LOST_CHUNK,
        "premise: the first call is partial"
    );
    let relearned = *order.last().expect("a path");
    assert!(
        !first.lost.contains(&relearned),
        "premise: its report is owed"
    );
    drop(node.handle_interface_peer_up(InterfaceId(BLE), P1));
    let dest = dests
        .iter_mut()
        .find(|d| *d.hash().as_bytes() == relearned)
        .expect("the destination of the path");
    let raw = relayed_announce_of(dest, clock.now_ms());
    drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
    assert!(
        node.path_table_entries()
            .iter()
            .any(|e| e.hash == relearned),
        "premise: the path was learned again"
    );

    let mut calls = vec![first];
    due_ticks(&mut node, &clock, &mut calls);
    let lost: Vec<_> = calls.iter().flat_map(|c| c.lost.clone()).collect();
    let expected: Vec<_> = order.iter().copied().filter(|h| *h != relearned).collect();
    println!(
        "PATH_LOST_RELEARN calls={} lost={} relearned_reported={}",
        calls.len(),
        lost.len(),
        lost.contains(&relearned)
    );
    assert!(
        !lost.contains(&relearned),
        "a PathLost was reported for a path learned again"
    );
    assert_eq!(
        lost, expected,
        "every other loss is reported once, in order"
    );
    assert_eq!(node.path_count(), 1, "only the re-learned path stands");
}

/// How a destination whose loss is still owed, learned again, loses its
/// path a second time and is reported directly (LV-1006, 2518).
#[derive(Clone, Copy)]
enum DirectLoss {
    /// Learned again through `P1`, which is lost again.
    PeerLost,
    /// Learned again on the serial port, which goes down.
    InterfaceDown,
    /// Learned again on the serial port, whose shared instance goes away.
    SharedInstanceGone,
}

/// The reports of `relearned` over a peer loss whose `PathLost` is partly
/// owed, a relearning of one owed destination, its direct loss by `how`
/// before the debt drains, and the drain. The direct report is the one
/// report of `relearned` (its owed one is dropped with it), so each loss
/// is reported once. Returns (reports of `relearned`, every report, the
/// first loss's order).
fn owed_then_relearned_then_lost_directly(how: DirectLoss) -> (usize, Vec<Hash>, Vec<Hash>) {
    let (mut node, clock) = make_board();
    let mut dests = Vec::new();
    for _ in 0..PATH_CAP {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
        dests.push(dest);
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(node.path_count(), PATH_CAP, "premise: the table is full");
    clock.advance(1_000);
    let order: Vec<Hash> = node.path_table_entries().iter().map(|e| e.hash).collect();

    let first = seq_call(|| node.handle_interface_peer_lost(InterfaceId(BLE), P1));
    assert_eq!(
        first.lost.len(),
        PATH_LOST_CHUNK,
        "premise: the first call is partial"
    );
    let relearned = *order.last().expect("a path");
    assert!(
        !first.lost.contains(&relearned),
        "premise: its report is owed"
    );
    let dest = dests
        .iter_mut()
        .find(|d| *d.hash().as_bytes() == relearned)
        .expect("the destination of the path");
    let raw = relayed_announce_of(dest, clock.now_ms());
    match how {
        DirectLoss::PeerLost => {
            drop(node.handle_interface_peer_up(InterfaceId(BLE), P1));
            drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
        }
        DirectLoss::InterfaceDown | DirectLoss::SharedInstanceGone => {
            drop(node.handle_packet(InterfaceId(SERIAL), &raw));
        }
    }
    assert!(
        node.path_table_entries()
            .iter()
            .any(|e| e.hash == relearned),
        "premise: the path was learned again"
    );

    let second = seq_call(|| match how {
        DirectLoss::PeerLost => node.handle_interface_peer_lost(InterfaceId(BLE), P1),
        DirectLoss::InterfaceDown => node.handle_interface_down(InterfaceId(SERIAL)),
        DirectLoss::SharedInstanceGone => {
            node.handle_shared_instance_disconnected(InterfaceId(SERIAL))
        }
    });
    assert_eq!(
        second.lost,
        vec![relearned],
        "premise: the second loss is reported directly, in its own call"
    );
    let mut calls = vec![first, second];
    due_ticks(&mut node, &clock, &mut calls);
    let lost: Vec<Hash> = calls.iter().flat_map(|c| c.lost.clone()).collect();
    let reports = lost.iter().filter(|h| **h == relearned).count();
    (reports, lost, order)
}

fn assert_each_loss_once(how: DirectLoss, what: &str) {
    let _instrument = take_instrument();
    let (reports, lost, order) = owed_then_relearned_then_lost_directly(how);
    println!(
        "DIRECT_LOSS via={what} relearned_reports={reports} reported={}",
        lost.len()
    );
    assert_eq!(
        reports, 1,
        "{what}: the destination lost twice is reported once, by the direct report; \
         the owed report of its first loss must not follow it"
    );
    for h in &order {
        assert_eq!(
            lost.iter().filter(|l| *l == h).count(),
            1,
            "{what}: every other loss is reported once"
        );
    }
}

/// LV-1006 (2518): an owed loss, learned again through the same peer, and
/// that peer lost again before the debt drains. The peer-lost call reports
/// the second loss directly and drops the owed report in the same step
/// (`owe_path_lost`'s `now` list): one report.
#[test]
fn peer_lost_again_after_relearning_an_owed_loss_reports_it_once() {
    assert_each_loss_once(DirectLoss::PeerLost, "peer_lost");
}

/// LV-1006 (2518): as above, the destination learned again on the serial
/// port, which then goes down: the interface-down report is the one report.
#[test]
fn interface_down_after_relearning_an_owed_loss_reports_it_once() {
    assert_each_loss_once(DirectLoss::InterfaceDown, "interface_down");
}

/// LV-1006 (2518): as above, the serial port's shared instance goes away:
/// its report is the one report.
#[test]
fn shared_instance_gone_after_relearning_an_owed_loss_reports_it_once() {
    assert_each_loss_once(DirectLoss::SharedInstanceGone, "shared_instance_gone");
}

/// Reviewer note on LV-1006 (E121): peer `P2` owes a re-offer of several
/// chunks, and peer `P1`, through which some of the owed destinations run,
/// is lost between two of them. Its paths are gone, so the re-offer skips
/// those destinations (`drive_pending_reoffers`, the `get_path` `continue`);
/// every other cached announce still reaches `P2` exactly once, and
/// afterwards nothing is owed.
#[test]
fn peer_lost_between_two_chunks_of_another_peers_reoffer() {
    let _instrument = take_instrument();
    let (mut node, clock) = make_board();
    for i in 0..PATH_CAP {
        let raw = relayed_announce(clock.now_ms());
        let out = if i % 2 == 0 {
            node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw)
        } else {
            node.handle_packet(InterfaceId(SERIAL), &raw)
        };
        drop(out);
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    clock.advance(1_000);
    let via_p1: Vec<[u8; TRUNCATED_HASHBYTES]> = node
        .path_table_entries()
        .iter()
        .filter(|e| e.interface_index == BLE)
        .map(|e| e.hash)
        .collect();
    let cached: Vec<[u8; TRUNCATED_HASHBYTES]> = node
        .announce_cache_entries()
        .iter()
        .map(|e| e.hash)
        .filter(|h| node.path_table_entries().iter().any(|p| p.hash == *h))
        .collect();

    let up = node.handle_interface_peer_up(InterfaceId(BLE), P2);
    let mut to_p2 = reoffers_to_p2(&up);
    drop(up);
    assert_eq!(
        to_p2.len(),
        REOFFER_CHUNK,
        "premise: P2's re-offer is partial"
    );
    let owed_via_p1 = cached
        .iter()
        .filter(|h| via_p1.contains(h) && !to_p2.contains(h))
        .count();
    assert!(
        owed_via_p1 > 0,
        "premise: P2 still owes a destination via P1"
    );
    let lost = node.handle_interface_peer_lost(InterfaceId(BLE), P1);
    let after_loss_from = to_p2.len();
    to_p2.extend(reoffers_to_p2(&lost));
    drop(lost);
    for _ in 0..64 {
        match node.next_deadline() {
            Some(due) if due <= clock.now_ms() => {
                let out = node.handle_timeout();
                to_p2.extend(reoffers_to_p2(&out));
            }
            _ => break,
        }
    }
    let late_via_p1: Vec<_> = to_p2[after_loss_from..]
        .iter()
        .filter(|h| via_p1.contains(h))
        .collect();
    let mut expected: Vec<_> = cached
        .iter()
        .copied()
        .filter(|h| !via_p1.contains(h) || to_p2[..after_loss_from].contains(h))
        .collect();
    let mut got = to_p2.clone();
    println!(
        "REOFFER_PEER_LOST cached={} via_p1_owed={owed_via_p1} to_p2={}",
        cached.len(),
        to_p2.len()
    );
    assert!(
        late_via_p1.is_empty(),
        "re-offered a path lost with P1: {late_via_p1:?}"
    );
    got.sort();
    got.dedup();
    assert_eq!(got.len(), to_p2.len(), "a destination reached P2 twice");
    expected.sort();
    assert_eq!(got, expected, "every remaining cached announce reaches P2");
    assert!(
        node.next_deadline().is_none_or(|d| d > clock.now_ms()),
        "a re-offer is still owed"
    );
}

/// The destinations one call's output re-offered to the BLE peer `P2`.
fn reoffers_to_p2(out: &TickOutput) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
    let n = announces_to(out, P2);
    let dests: Vec<_> = out
        .events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::AnnounceTransmitted {
                destination_hash,
                occasion: AnnounceTxOccasion::Reoffer,
                ..
            } => Some(*destination_hash.as_bytes()),
            _ => None,
        })
        .collect();
    assert_eq!(n, dests.len(), "one announce packet to P2 per re-offer");
    dests
}

/// A destination hash.
type Hash = [u8; TRUNCATED_HASHBYTES];

/// A board with a full, mixed path table (audit 2423): every even path
/// runs through the BLE peer `P1`, every odd one through the serial port,
/// so 16 each. Returns the paths via `P1` and the destinations whose
/// announce is cached and whose path stands, in path-table order.
fn mixed_board() -> (Box<Board>, StepClock, Vec<Hash>, Vec<Hash>) {
    let (mut node, clock) = make_board();
    for i in 0..PATH_CAP {
        let raw = relayed_announce(clock.now_ms());
        let out = if i % 2 == 0 {
            node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw)
        } else {
            node.handle_packet(InterfaceId(SERIAL), &raw)
        };
        drop(out);
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    clock.advance(1_000);
    let via_p1: Vec<[u8; TRUNCATED_HASHBYTES]> = node
        .path_table_entries()
        .iter()
        .filter(|e| e.interface_index == BLE)
        .map(|e| e.hash)
        .collect();
    let cached: Vec<[u8; TRUNCATED_HASHBYTES]> = node
        .announce_cache_entries()
        .iter()
        .map(|e| e.hash)
        .filter(|h| node.path_table_entries().iter().any(|p| p.hash == *h))
        .collect();
    (node, clock, via_p1, cached)
}

/// Every destination of `seen` once, and together exactly `expected`.
fn assert_each_once(
    what: &str,
    seen: &[[u8; TRUNCATED_HASHBYTES]],
    expected: &[[u8; TRUNCATED_HASHBYTES]],
) {
    let mut got = seen.to_vec();
    got.sort();
    got.dedup();
    assert_eq!(got.len(), seen.len(), "{what}: a destination came twice");
    let mut want = expected.to_vec();
    want.sort();
    assert_eq!(got, want, "{what}: not every one exactly once");
}

/// Audit 2423, condition 1: P2's re-offer and P1's `PathLost` reports are
/// owed at the same time, so the following `handle_timeout`s pay both
/// debts. Every call stays under `CALL_TRANSIENT_BYTES` (at 562724ac4 the
/// call after the loss paid 4 re-offers and 8 reports at once and raised
/// the live heap by 10364 B), all 16 losses are reported exactly once, and
/// every remaining re-offer reaches P2 exactly once.
#[test]
fn owed_reoffer_and_owed_losses_share_one_call_bound() {
    let _instrument = take_instrument();
    let (mut node, clock, via_p1, cached) = mixed_board();
    assert_eq!(via_p1.len(), PATH_CAP / 2, "premise: 16 paths via P1");
    tracker_reset();
    let mut calls = vec![seq_call(|| {
        node.handle_interface_peer_up(InterfaceId(BLE), P2)
    })];
    assert_eq!(
        calls[0].reoffered.len(),
        REOFFER_CHUNK,
        "premise: P2's re-offer is partial"
    );
    calls.push(seq_call(|| {
        node.handle_interface_peer_lost(InterfaceId(BLE), P1)
    }));
    assert!(
        calls[1].lost.len() < via_p1.len(),
        "premise: reports of the loss are owed"
    );
    due_ticks(&mut node, &clock, &mut calls);
    assert!(
        !calls[2].lost.is_empty() && !calls[2].reoffered.is_empty(),
        "neither debt starves the other: the first tick paid {} re-offers and {} \
         losses",
        calls[2].reoffered.len(),
        calls[2].lost.len()
    );
    let lost: Vec<_> = calls.iter().flat_map(|c| c.lost.clone()).collect();
    let reoffered: Vec<_> = calls.iter().flat_map(|c| c.reoffered.clone()).collect();
    let first = calls[0].reoffered.clone();
    let expected_reoffers: Vec<_> = cached
        .iter()
        .copied()
        .filter(|h| !via_p1.contains(h) || first.contains(h))
        .collect();
    for (i, c) in calls.iter().enumerate() {
        println!(
            "OWED_BOTH call={i} peak_minus_entry={} reoffered={} lost={}",
            c.peak,
            c.reoffered.len(),
            c.lost.len()
        );
    }
    assert_each_once("PathLost of the paths via P1", &lost, &via_p1);
    assert_each_once("re-offers to P2", &reoffered, &expected_reoffers);
    for (i, c) in calls.iter().enumerate() {
        assert!(
            c.peak <= CALL_TRANSIENT_BYTES,
            "call {i} raised the live heap by {} B ({} re-offers, {} losses), \
             over CALL_TRANSIENT_BYTES {} B",
            c.peak,
            c.reoffered.len(),
            c.lost.len(),
            CALL_TRANSIENT_BYTES,
        );
    }
    assert!(
        node.next_deadline().is_none_or(|d| d > clock.now_ms()),
        "nothing is owed once both debts are paid"
    );
}

/// What a `handle_timeout` owes besides its own work, in
/// [`a_tick_of_rebroadcasts_with_owed_work`].
#[derive(Clone, Copy, Debug, PartialEq)]
enum Owed {
    Nothing,
    Losses,
    LossesAndReoffer,
}

/// The tick of audit 2423's rows two: P2 is up and P1 is lost, then six
/// new relayed announces arrive on the serial port, and one
/// `handle_timeout` runs once their relay ladders are due. With
/// `Owed::Nothing` every owed call was made before the announces came;
/// otherwise the losses (and, with `LossesAndReoffer`, P2's re-offer) are
/// still owed in that tick. Returns the tick, every `PathLost` of the
/// sequence and every re-offer to P2 after the peer-up, and the paths via
/// P1.
fn a_tick_of_rebroadcasts_with_owed_work(owed: Owed) -> (SeqCall, Vec<Hash>, Vec<Hash>, Vec<Hash>) {
    const NEW_ANNOUNCES: usize = 6;
    let (mut node, clock, via_p1, _cached) = mixed_board();
    let mut before = vec![seq_call(|| {
        node.handle_interface_peer_up(InterfaceId(BLE), P2)
    })];
    if owed == Owed::Losses {
        due_ticks(&mut node, &clock, &mut before);
    }
    before.push(seq_call(|| {
        node.handle_interface_peer_lost(InterfaceId(BLE), P1)
    }));
    if owed == Owed::Nothing {
        due_ticks(&mut node, &clock, &mut before);
    }
    let mut fed = Vec::with_capacity(NEW_ANNOUNCES);
    for _ in 0..NEW_ANNOUNCES {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        drop(node.handle_packet(InterfaceId(SERIAL), &raw));
        fed.push(*dest.hash().as_bytes());
        clock.advance(500);
    }
    clock.advance(2_000);
    assert_rebroadcasts_due("rebroadcast tick", &node, &clock, &fed);
    tracker_reset();
    let tick = seq_call(|| node.handle_timeout());
    let mut after = Vec::new();
    due_ticks(&mut node, &clock, &mut after);
    // Since LV-1006 order B the rebroadcasts share the call's budget with
    // the owed work, so the tick may leave some of them to the calls after
    // it: every one goes out before nothing is due.
    let sequence: Vec<SeqCall> = std::iter::once(tick.clone())
        .chain(after.iter().cloned())
        .collect();
    assert_all_rebroadcast(&format!("rebroadcast tick {owed:?}"), &sequence, &fed);
    let lost: Vec<_> = before
        .iter()
        .chain(std::iter::once(&tick))
        .chain(after.iter())
        .flat_map(|c| c.lost.clone())
        .collect();
    let reoffered: Vec<_> = before
        .iter()
        .chain(std::iter::once(&tick))
        .chain(after.iter())
        .flat_map(|c| c.reoffered.clone())
        .collect();
    let owed_lost_at_tick = via_p1.len() - before.iter().map(|c| c.lost.len()).sum::<usize>();
    println!(
        "REBROADCAST_TICK owed={owed:?} owed_losses_at_entry={owed_lost_at_tick} \
         peak_minus_entry={} other_announces={} reoffered={} lost={} later_calls={} \
         later_peaks={:?}",
        tick.peak,
        tick.other_announces,
        tick.reoffered.len(),
        tick.lost.len(),
        after.len(),
        after.iter().map(|c| c.peak).collect::<Vec<_>>(),
    );
    if owed != Owed::Nothing {
        assert!(
            owed_lost_at_tick > 0,
            "premise: losses were still owed when the tick began"
        );
    }
    // All six fell due in the tick (asserted above); with nothing owed the
    // tick pays them all, with owed work at least one of them.
    let least = if owed == Owed::Nothing {
        NEW_ANNOUNCES
    } else {
        1
    };
    assert!(
        rebroadcast_of(&tick, &fed) >= least,
        "premise {owed:?}: the tick paid {} of the {NEW_ANNOUNCES} due relay rebroadcasts, \
         not at least {least}",
        rebroadcast_of(&tick, &fed)
    );
    for (i, c) in after.iter().enumerate() {
        assert!(
            c.peak <= CALL_TRANSIENT_BYTES,
            "later call {i} raised the live heap by {} B, over \
             CALL_TRANSIENT_BYTES {} B",
            c.peak,
            CALL_TRANSIENT_BYTES,
        );
    }
    (tick, lost, reoffered, via_p1)
}

/// Audit 2423, condition 2 (both auditors): owed `PathLost` reports, and
/// beside them an owed re-offer, fall into a `handle_timeout` in which six
/// relay rebroadcasts are due. The owed work adds nothing to that tick's
/// peak beyond `CALL_TRANSIENT_BYTES` or beyond what the same tick costs
/// with nothing owed, whichever is larger, and every owed report and
/// re-offer still goes out exactly once on the later calls. Since LV-1006
/// order B the rebroadcasts draw from the same budget as the owed work, so
/// the tick with owed work pays fewer of them and the calls after it the
/// rest (asserted in [`a_tick_of_rebroadcasts_with_owed_work`]).
#[test]
fn owed_work_beside_due_rebroadcasts_adds_nothing_to_the_tick() {
    let _instrument = take_instrument();
    let (control, control_lost, _, via_p1) = a_tick_of_rebroadcasts_with_owed_work(Owed::Nothing);
    assert_each_once("control: PathLost", &control_lost, &via_p1);
    let allowed = control.peak.max(CALL_TRANSIENT_BYTES);
    // Both variants run before any assertion, so a red run prints the
    // peak of each.
    let runs: Vec<_> = [Owed::Losses, Owed::LossesAndReoffer]
        .into_iter()
        .map(|owed| (owed, a_tick_of_rebroadcasts_with_owed_work(owed)))
        .collect();
    for (owed, (tick, lost, reoffered, via_p1)) in runs {
        assert_each_once(&format!("{owed:?}: PathLost"), &lost, &via_p1);
        let mut once = reoffered.clone();
        once.sort();
        once.dedup();
        assert_eq!(
            once.len(),
            reoffered.len(),
            "{owed:?}: a re-offer reached P2 twice"
        );
        assert!(
            tick.peak <= allowed,
            "{owed:?}: the tick with owed work raised the live heap by {} B, over \
             max(CALL_TRANSIENT_BYTES {} B, the same tick with nothing owed {} B)",
            tick.peak,
            CALL_TRANSIENT_BYTES,
            control.peak,
        );
    }
}

// ---------------------------------------------------------------------------
// LV-1006 order A: every source of a poll against the per-call bound
// ---------------------------------------------------------------------------
//
// The sources one `handle_timeout` can pay (`NodeCore::handle_timeout` ->
// `Transport::poll`, then the node-side checks), and the rows below that
// set each of them due, alone and beside the others:
//
//  * owed re-offers and owed `PathLost` reports (`drive_deferrable`, one
//    per-call budget since order B): `owed_4_8`, and beside every row
//    marked "owed";
//  * relay rebroadcasts (`collect_due_rebroadcasts`, the same budget since
//    order B): `rebroadcast_k6`, `rebroadcast_k16`, `owed_beside_k6`;
//  * a held announce released (`process_held_announces`, counts against
//    the budget): `held_release_owed`, audit 2509's own test;
//  * a node-side event (a link's last establishment timeout,
//    `check_timeouts`, counts against the budget): `node_event_owed_4_4`;
//  * path expiry (`expire_paths`, its reports draw from the budget since
//    order B): `expiry_32`, `expiry_beside_owed`, `expiry_4_beside_owed`;
//  * four sources at once, path expiries, relay rebroadcasts, owed
//    `PathLost` reports and owed re-offers: `everything` (the tick of the
//    progress test); the held release and the link timeout are not in it.
//
// Every row is judged by the largest call from the measured one until
// nothing is due, so work a call defers to the next still counts.
//
// Rows without a helper, owed to order C of the cut
// (`drafts/lv1006-heap-per-call-cut-2026-12-12.md`), not built here:
//
//  * `receipt_timeouts`:
//    `leviculum-core/src/transport.rs#Transport::check_receipt_timeouts`, up to the board's 8 receipts
//    (`EmbeddedStorage`, receipts cap) in one tick;
//  * `link_table_clean`:
//    `leviculum-core/src/transport.rs#Transport::clean_link_table`, up to 8 entries of the link
//    table, each of which may request a path;
//  * `discovery_retries`:
//    `leviculum-core/src/transport.rs#Transport::retry_pending_discoveries`;
//  * `node_link_checks`: the node-side link checks other than the
//    establishment timeout, `check_keepalives`, `check_stale_links`,
//    `check_channel_timeouts`, `check_resource_timeouts` and
//    `check_request_timeouts`, and `check_mgmt_announces`, each called from
//    `leviculum-core/src/node/mod.rs#NodeCore::handle_timeout`.
//
// Both tests judge their rows against one register,
// `board_call_transient_register.txt`: a row fails, the register lists it,
// or the test is red; a listed row that passes is red as well. Order B
// empties the register; it is not a standing state.

/// The rows that fail today (`board_call_transient_register.txt`), one per
/// line: the row's id, then the figures it was registered with.
const REGISTER: &str = include_str!("board_call_transient_register.txt");

/// The ids of the register's lines that `mine` claims.
fn registered(mine: fn(&str) -> bool) -> Vec<String> {
    let mut ids: Vec<String> = REGISTER
        .lines()
        .map(str::trim)
        .filter(|l| !l.is_empty() && !l.starts_with('#'))
        .filter_map(|l| l.split_whitespace().next())
        .filter(|id| mine(id))
        .map(str::to_owned)
        .collect();
    ids.sort();
    ids
}

/// Green exactly when the measured failing rows (`failing`, each a register
/// line) are the register's rows that `mine` claims.
fn assert_matches_register(what: &str, mine: fn(&str) -> bool, failing: &[String]) {
    let mut measured: Vec<String> = failing
        .iter()
        .filter_map(|l| l.split_whitespace().next())
        .map(str::to_owned)
        .collect();
    measured.sort();
    let listed = registered(mine);
    let new: Vec<&String> = failing
        .iter()
        .filter(|l| {
            l.split_whitespace()
                .next()
                .is_some_and(|id| !listed.iter().any(|r| r == id))
        })
        .collect();
    let healed: Vec<&String> = listed.iter().filter(|r| !measured.contains(r)).collect();
    assert!(
        new.is_empty() && healed.is_empty(),
        "{what}: the failing rows differ from the register.\n failing now, not \
         listed: {new:#?}\n listed, passing now: {healed:#?}\n every failing row \
         measured:\n{}",
        failing.join("\n")
    );
}

/// One row of the heap table.
struct TableRow {
    id: &'static str,
    /// The measured tick and the calls after it until nothing was due.
    load: Load,
    /// For a mixed row: the same sequence without the owed work.
    control: Option<Load>,
}

impl TableRow {
    /// A pure row is judged against the bound alone; a mixed row, as audit
    /// 2509 condition 1 demands, against the same sequence without the owed
    /// work: `owed.peak <= max(control.peak, CALL_TRANSIENT_BYTES)`, each
    /// peak the largest call until nothing was due.
    fn fails(&self) -> bool {
        self.load.peak > self.control.map_or(0, |c| c.peak).max(CALL_TRANSIENT_BYTES)
    }

    fn line(&self) -> String {
        let Load { peak, calls } = self.load;
        match self.control {
            Some(c) => format!(
                "{} peak={peak} calls={calls} control={} control_calls={}",
                self.id, c.peak, c.calls
            ),
            None => format!("{} peak={peak} calls={calls}", self.id),
        }
    }
}

/// P2 comes up and P1 is lost: P2's re-offer and P1's `PathLost` reports
/// are owed (the fill of `owed_reoffer_and_owed_losses_share_one_call_bound`).
fn owe_reoffer_and_losses(node: &mut Board) -> Vec<SeqCall> {
    let up = seq_call(|| node.handle_interface_peer_up(InterfaceId(BLE), P2));
    assert_eq!(
        up.reoffered.len(),
        REOFFER_CHUNK,
        "premise: P2's re-offer is partial"
    );
    let lost = seq_call(|| node.handle_interface_peer_lost(InterfaceId(BLE), P1));
    assert_eq!(
        lost.lost.len(),
        PATH_LOST_CHUNK,
        "premise: P1's reports are partial"
    );
    vec![up, lost]
}

/// Relayed announces of `k` fresh destinations on the serial port at one
/// instant, its ingress control off so none is held; their relay ladders
/// all fall due within `PATHFINDER_RW_MS`. Returns the destinations.
fn feed_at_one_instant(node: &mut Board, clock: &StepClock, k: usize) -> Vec<Hash> {
    node.set_interface_ingress_control(SERIAL, false);
    let mut fed = Vec::with_capacity(k);
    for _ in 0..k {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        drop(node.handle_packet(InterfaceId(SERIAL), &raw));
        fed.push(*dest.hash().as_bytes());
    }
    fed
}

/// Premise of a rebroadcast row: every relay ladder of `fed` is due when
/// the measured call begins (its retransmit instant has come).
fn assert_rebroadcasts_due(row: &str, node: &Board, clock: &StepClock, fed: &[Hash]) {
    let now = clock.now_ms();
    let table = node.announce_table_entries();
    let not_due = fed
        .iter()
        .filter(|h| {
            !table
                .iter()
                .any(|e| e.hash == **h && e.retransmit_at_ms.is_some_and(|at| at <= now))
        })
        .count();
    assert_eq!(
        not_due,
        0,
        "premise {row}: {not_due} of {} relay rebroadcasts are not due when the call begins",
        fed.len()
    );
}

/// Premise of an expiry row: every path of `expiring` stands and is past
/// its expiry when the measured call begins.
fn assert_paths_expire(row: &str, node: &Board, clock: &StepClock, expiring: &[Hash]) {
    let now = clock.now_ms();
    let table = node.path_table_entries();
    let not_due = expiring
        .iter()
        .filter(|h| !table.iter().any(|e| e.hash == **h && e.expires_ms < now))
        .count();
    assert_eq!(
        not_due,
        0,
        "premise {row}: {not_due} of {} paths are not due to expire when the call begins",
        expiring.len()
    );
}

/// How many of `fed` the call `c` rebroadcast.
fn rebroadcast_of(c: &SeqCall, fed: &[Hash]) -> usize {
    c.others.iter().filter(|h| fed.contains(h)).count()
}

/// Every one of `fed` was rebroadcast somewhere in `calls`.
fn assert_all_rebroadcast(row: &str, calls: &[SeqCall], fed: &[Hash]) {
    let missing = fed
        .iter()
        .filter(|h| !calls.iter().any(|c| c.others.contains(h)))
        .count();
    assert_eq!(
        missing,
        0,
        "{row}: {missing} of {} fed relay rebroadcasts never went out before nothing was due",
        fed.len()
    );
}

/// No destination twice in `seen`.
fn assert_none_twice(what: &str, seen: &[Hash]) {
    let mut once = seen.to_vec();
    once.sort();
    once.dedup();
    assert_eq!(once.len(), seen.len(), "{what}: a destination came twice");
}

/// Set the clock to `at`, which must not be in the past.
fn clock_to(clock: &StepClock, at: u64) {
    let now = clock.now_ms();
    assert!(at >= now, "the clock does not run backwards: {at} < {now}");
    clock.advance(at - now);
}

/// What a row measures (the oversight's binding 1 on 2513): the measured
/// call and every call after it while the core asks for one at once, so
/// work a call defers to the next is judged too.
#[derive(Clone, Copy)]
struct Load {
    /// The largest peak of those calls.
    peak: usize,
    /// How many calls it took until nothing was due.
    calls: usize,
}

/// The measured call first, then the calls the core asked for at once.
struct Drained {
    calls: Vec<SeqCall>,
}

impl Drained {
    /// The measured call.
    fn tick(&self) -> &SeqCall {
        &self.calls[0]
    }

    fn load(&self) -> Load {
        Load {
            peak: self.calls.iter().map(|c| c.peak).max().unwrap_or(0),
            calls: self.calls.len(),
        }
    }

    fn lost(&self) -> Vec<Hash> {
        self.calls.iter().flat_map(|c| c.lost.clone()).collect()
    }

    fn reoffered(&self) -> Vec<Hash> {
        self.calls
            .iter()
            .flat_map(|c| c.reoffered.clone())
            .collect()
    }
}

/// The measured `handle_timeout`, then the node driven until nothing is
/// due.
fn tick_until_idle(node: &mut Board, clock: &StepClock) -> Drained {
    let mut calls = vec![seq_call(|| node.handle_timeout())];
    due_ticks(node, clock, &mut calls);
    Drained { calls }
}

/// Row `owed_4_8`: the first due tick after P2 came up and P1 was lost.
/// Named for its figures at 562724ac4 (4 re-offers and 8 losses in one
/// tick); since d44be8036 the tick pays what `OWED_CALL_EVENTS` leaves.
fn row_owed_4_8() -> TableRow {
    let (mut node, clock, via_p1, _) = mixed_board();
    tracker_reset();
    let before = owe_reoffer_and_losses(&mut node);
    assert!(
        node.next_deadline().is_some_and(|d| d <= clock.now_ms()),
        "premise: the owed work asks for a call at once"
    );
    let run = tick_until_idle(&mut node, &clock);
    let tick = run.tick();
    assert!(
        !tick.reoffered.is_empty() && !tick.lost.is_empty(),
        "premise owed_4_8: both owed sources fired, {} re-offers and {} losses",
        tick.reoffered.len(),
        tick.lost.len()
    );
    assert!(
        run.calls.iter().all(|c| c.other_announces == 0),
        "premise owed_4_8: no other source"
    );
    let mut lost: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    lost.extend(run.lost());
    assert_each_once("owed_4_8: PathLost", &lost, &via_p1);
    let mut reoffered: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
    reoffered.extend(run.reoffered());
    assert_none_twice("owed_4_8: re-offer", &reoffered);
    let load = run.load();
    println!(
        "CALL_TRANSIENT row=owed_4_8 peak={} calls={} tick_peak={} reoffered={} lost={}",
        load.peak,
        load.calls,
        tick.peak,
        tick.reoffered.len(),
        tick.lost.len()
    );
    TableRow {
        id: "owed_4_8",
        load,
        control: None,
    }
}

/// Rows `rebroadcast_k6` and `rebroadcast_k16`: `k` relay rebroadcasts due
/// together, and nothing else.
fn row_rebroadcast(id: &'static str, k: usize) -> TableRow {
    let (mut node, clock) = make_board();
    let fed = feed_at_one_instant(&mut node, &clock, k);
    clock.advance(PATHFINDER_RW_MS);
    assert_rebroadcasts_due(id, &node, &clock, &fed);
    tracker_reset();
    let run = tick_until_idle(&mut node, &clock);
    let paid = rebroadcast_of(run.tick(), &fed);
    assert!(paid > 0, "premise {id}: the call paid no relay rebroadcast");
    assert_all_rebroadcast(id, &run.calls, &fed);
    assert!(
        run.lost().is_empty() && run.reoffered().is_empty(),
        "premise {id}: no owed source fired"
    );
    let load = run.load();
    println!(
        "CALL_TRANSIENT row={id} peak={} calls={} tick_peak={} rebroadcasts={} events={}",
        load.peak,
        load.calls,
        run.tick().peak,
        paid,
        run.tick().events
    );
    TableRow {
        id,
        load,
        control: None,
    }
}

/// Row `owed_beside_k6`: the owed re-offer and losses of `owed_4_8` due in
/// the same tick as six relay rebroadcasts; the control paid every owed
/// call before the announces came. In the owed run both a re-offer to P2
/// and a `PathLost` are owed when the tick begins, and the tick pays at
/// least one of each; the control's tick pays neither.
fn row_owed_beside_k6() -> TableRow {
    let run = |owed: bool| -> Drained {
        let (mut node, clock, via_p1, cached) = mixed_board();
        tracker_reset();
        let mut before = owe_reoffer_and_losses(&mut node);
        if !owed {
            due_ticks(&mut node, &clock, &mut before);
        }
        let fed = feed_at_one_instant(&mut node, &clock, 6);
        clock.advance(PATHFINDER_RW_MS);
        assert_rebroadcasts_due("owed_beside_k6", &node, &clock, &fed);
        let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
        let reoffered_before: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
        // P1's paths are gone, so the re-offers still owed to P2 are the
        // serial ones the peer-up call did not pay whose announce is still
        // cached when the tick begins (the six fed announces can evict one
        // from the cache, and the owed drive skips what is not cached).
        let cached_now: Vec<Hash> = node
            .announce_cache_entries()
            .iter()
            .map(|e| e.hash)
            .collect();
        let reoffers_owed: Vec<Hash> = cached
            .iter()
            .copied()
            .filter(|h| {
                !via_p1.contains(h) && !reoffered_before.contains(h) && cached_now.contains(h)
            })
            .collect();
        let owed_losses = via_p1.len() - lost_before.len();
        assert_eq!(
            (owed_losses > 0, !reoffers_owed.is_empty()),
            (owed, owed),
            "premise owed_beside_k6 owed={owed}: owed at the tick's entry: {owed_losses} \
             losses, {} re-offers",
            reoffers_owed.len()
        );
        tracker_reset();
        let r = tick_until_idle(&mut node, &clock);
        let tick = r.tick();
        assert!(
            rebroadcast_of(tick, &fed) > 0,
            "premise owed_beside_k6 owed={owed}: the tick paid no relay rebroadcast"
        );
        assert_all_rebroadcast("owed_beside_k6", &r.calls, &fed);
        if owed {
            assert!(
                !tick.reoffered.is_empty() && !tick.lost.is_empty(),
                "premise owed_beside_k6: the tick paid {} owed re-offers and {} owed losses, \
                 not at least one of each",
                tick.reoffered.len(),
                tick.lost.len()
            );
        } else {
            assert!(
                tick.reoffered.is_empty() && tick.lost.is_empty(),
                "premise owed_beside_k6: the control's tick paid owed work"
            );
        }
        let mut lost = lost_before.clone();
        lost.extend(r.lost());
        assert_each_once(
            &format!("owed_beside_k6 owed={owed}: PathLost"),
            &lost,
            &via_p1,
        );
        let mut reoffered = reoffered_before.clone();
        reoffered.extend(r.reoffered());
        assert_none_twice(&format!("owed_beside_k6 owed={owed}: re-offer"), &reoffered);
        let missing = reoffers_owed
            .iter()
            .filter(|h| !reoffered.contains(h))
            .count();
        assert_eq!(
            missing, 0,
            "owed_beside_k6 owed={owed}: owed re-offers never reached P2"
        );
        let load = r.load();
        println!(
            "CALL_TRANSIENT row=owed_beside_k6 owed={owed} peak={} calls={} tick_peak={} \
             rebroadcasts={} reoffered={} lost={} reoffers_owed_at_entry={} \
             losses_owed_at_entry={owed_losses}",
            load.peak,
            load.calls,
            tick.peak,
            rebroadcast_of(tick, &fed),
            tick.reoffered.len(),
            tick.lost.len(),
            reoffers_owed.len()
        );
        r
    };
    let control = run(false);
    let owed = run(true);
    TableRow {
        id: "owed_beside_k6",
        load: owed.load(),
        control: Some(control.load()),
    }
}

/// Row `held_release_owed`: audit 2509's own test
/// (`audit_owed_losses_beside_a_held_release_stay_under_the_bound`, its
/// "Tests to run"), setup and premises word for word; its final assert is
/// the row's criterion, over the tick and the calls after it until nothing
/// is due.
fn row_held_release_owed() -> TableRow {
    fn run(losses_owed: bool) -> (Load, usize) {
        let (mut node, clock) = full_board(Some(P1));
        clock.advance(1_000);
        // A burst on LoRa: from the third announce on they are held.
        for _ in 0..5 {
            let raw = relayed_announce(clock.now_ms());
            drop(node.handle_packet(InterfaceId(LORA), &raw));
            clock.advance(50);
        }
        // The ladders of the announces that were not held retire here; the
        // release penalty (15 s from the burst) has not elapsed yet.
        for _ in 0..28 {
            clock.advance(500);
            drop(node.handle_timeout());
        }
        let via_p1: Vec<[u8; TRUNCATED_HASHBYTES]> = node
            .path_table_entries()
            .iter()
            .filter(|e| e.interface_index == BLE)
            .map(|e| e.hash)
            .collect();
        assert!(
            via_p1.len() >= 2 * PATH_LOST_CHUNK,
            "premise: a full chunk stays owed, {} paths via P1",
            via_p1.len()
        );
        tracker_reset();
        let mut calls = vec![seq_call(|| {
            node.handle_interface_peer_lost(InterfaceId(BLE), P1)
        })];
        if !losses_owed {
            due_ticks(&mut node, &clock, &mut calls);
        }
        clock.advance(2_000);
        let paths_before = node.path_count();
        let tick = seq_call(|| node.handle_timeout());
        assert_eq!(
            node.path_count(),
            paths_before + 1,
            "premise: the tick released one held announce"
        );
        println!(
            "AUDIT_HELD losses_owed={losses_owed} peak_minus_entry={} lost={} other={}",
            tick.peak,
            tick.lost.len(),
            tick.other_announces
        );
        let mut after = Vec::new();
        due_ticks(&mut node, &clock, &mut after);
        let mut lost: Vec<[u8; TRUNCATED_HASHBYTES]> = calls
            .iter()
            .chain(std::iter::once(&tick))
            .chain(after.iter())
            .flat_map(|c| c.lost.clone())
            .collect();
        lost.sort();
        let mut want = via_p1.clone();
        want.sort();
        assert_eq!(lost, want, "every loss is reported exactly once");
        let load = Load {
            peak: after.iter().map(|c| c.peak).fold(tick.peak, usize::max),
            calls: 1 + after.len(),
        };
        println!(
            "CALL_TRANSIENT row=held_release_owed losses_owed={losses_owed} peak={} calls={} \
             tick_peak={} lost={} other={}",
            load.peak,
            load.calls,
            tick.peak,
            tick.lost.len(),
            tick.other_announces
        );
        (load, tick.lost.len())
    }
    let (control, control_lost) = run(false);
    let (owed, _) = run(true);
    assert_eq!(control_lost, 0, "premise: the control owes nothing");
    TableRow {
        id: "held_release_owed",
        load: owed,
        control: Some(control),
    }
}

/// The smallest link helper of this file: an outgoing link to a
/// destination nobody answers for, driven through its link-request retries
/// (`LINK_REQUEST_MAX_RETRIES`, `check_timeouts`) until only its last
/// attempt is pending. Returns the link and the instant at which that
/// attempt times out, so a `handle_timeout` there closes the link
/// (`LinkClosed`, a node-side event after `Transport::poll`).
fn pend_a_link_to_its_last_timeout(node: &mut Board, clock: &StepClock) -> (LinkId, u64) {
    let (id, _, out) = node
        .connect(DestinationHash::new([0x6c; 16]), &[0x42; 32])
        .expect("connect");
    drop(out);
    for retry in 0..LINK_REQUEST_MAX_RETRIES {
        let timeout = node
            .link_mut(&id)
            .expect("premise: the link is pending")
            .establishment_timeout_ms_with(None);
        clock.advance(timeout + 1);
        let out = node.handle_timeout();
        assert!(
            !out.events
                .iter()
                .any(|e| matches!(e, NodeEvent::LinkClosed { .. })),
            "premise: timeout {retry} retried the request, it did not close the link"
        );
        drop(out);
    }
    let timeout = node
        .link_mut(&id)
        .expect("premise: the last attempt is pending")
        .establishment_timeout_ms_with(None);
    (id, clock.now_ms() + timeout + 1)
}

/// Row `node_event_owed_4_4`: a link's last establishment timeout in the
/// same tick as owed re-offers and owed losses (audit 2509 condition 1
/// computed 8508 B for it; this row measures it). The control paid the
/// owed work before the tick. Named for its figures at bb96d8db7, 4 owed
/// re-offers and 4 owed losses beside the link event. Before the tick the
/// row asserts what is owed (audit 2513 condition T): in the owed run at
/// least `OWED_CALL_EVENTS - REOFFER_CHUNK` losses and `REOFFER_CHUNK`
/// re-offers, in the control none, and the pending link's last timeout
/// has come. The tick pays at least one of each; after the drive every
/// owed loss and every owed re-offer has arrived.
fn row_node_event_owed_4_4() -> TableRow {
    let run = |owed: bool| -> Drained {
        let (mut node, clock, via_p1, cached) = mixed_board();
        let (link, closes_at) = pend_a_link_to_its_last_timeout(&mut node, &clock);
        tracker_reset();
        let mut before = owe_reoffer_and_losses(&mut node);
        if !owed {
            due_ticks(&mut node, &clock, &mut before);
        }
        clock_to(&clock, closes_at);
        // What is owed when the tick begins (audit 2513 condition T): the
        // losses are P1's paths not yet reported, the re-offers the cached
        // serial destinations P2 was not yet offered whose announce is
        // still cached.
        let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
        let reoffered_before: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
        let cached_now: Vec<Hash> = node
            .announce_cache_entries()
            .iter()
            .map(|e| e.hash)
            .collect();
        let reoffers_owed: Vec<Hash> = cached
            .iter()
            .copied()
            .filter(|h| {
                !via_p1.contains(h) && !reoffered_before.contains(h) && cached_now.contains(h)
            })
            .collect();
        let losses_owed = via_p1.len() - lost_before.len();
        if owed {
            assert!(
                losses_owed >= OWED_CALL_EVENTS - REOFFER_CHUNK
                    && reoffers_owed.len() >= REOFFER_CHUNK,
                "premise node_event_owed_4_4: owed at the tick's entry {losses_owed} losses \
                 and {} re-offers, not at least {} and {REOFFER_CHUNK}",
                reoffers_owed.len(),
                OWED_CALL_EVENTS - REOFFER_CHUNK
            );
        } else {
            assert_eq!(
                (losses_owed, reoffers_owed.len()),
                (0, 0),
                "premise node_event_owed_4_4: the control owes nothing at the tick's entry"
            );
        }
        assert!(
            closes_at <= clock.now_ms()
                && node
                    .link_mut(&link)
                    .is_some_and(|l| l.state() == LinkState::Pending),
            "premise node_event_owed_4_4 owed={owed}: the pending link's last timeout has come"
        );
        tracker_reset();
        let r = tick_until_idle(&mut node, &clock);
        let tick = r.tick();
        assert_eq!(
            tick.links_closed, 1,
            "premise node_event_owed_4_4 owed={owed}: the link timed out in the tick"
        );
        if owed {
            assert!(
                !tick.reoffered.is_empty() && !tick.lost.is_empty(),
                "premise node_event_owed_4_4: the tick paid {} owed re-offers and {} owed \
                 losses, not at least one of each",
                tick.reoffered.len(),
                tick.lost.len()
            );
        } else {
            assert!(
                tick.reoffered.is_empty() && tick.lost.is_empty(),
                "premise: the control owes nothing"
            );
        }
        let mut lost: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
        lost.extend(r.lost());
        assert_each_once(
            &format!("node_event_owed_4_4 owed={owed}: PathLost"),
            &lost,
            &via_p1,
        );
        let mut reoffered: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
        reoffered.extend(r.reoffered());
        assert_none_twice(
            &format!("node_event_owed_4_4 owed={owed}: re-offer"),
            &reoffered,
        );
        let missing = reoffers_owed
            .iter()
            .filter(|h| !reoffered.contains(h))
            .count();
        assert_eq!(
            missing, 0,
            "node_event_owed_4_4 owed={owed}: owed re-offers never reached P2"
        );
        let load = r.load();
        println!(
            "CALL_TRANSIENT row=node_event_owed_4_4 owed={owed} peak={} calls={} tick_peak={} \
             links_closed={} reoffered={} lost={} events={} reoffers_owed_at_entry={} \
             losses_owed_at_entry={losses_owed}",
            load.peak,
            load.calls,
            tick.peak,
            tick.links_closed,
            tick.reoffered.len(),
            tick.lost.len(),
            tick.events,
            reoffers_owed.len()
        );
        r
    };
    let control = run(false);
    let owed = run(true);
    TableRow {
        id: "node_event_owed_4_4",
        load: owed.load(),
        control: Some(control.load()),
    }
}

/// Row `expiry_32`: all 32 paths of a full board due to expire in one
/// tick.
fn row_expiry_32() -> TableRow {
    let (mut node, clock) = full_board(None);
    let entries = node.path_table_entries();
    let all: Vec<Hash> = entries.iter().map(|e| e.hash).collect();
    let last = entries.iter().map(|e| e.expires_ms).max().expect("a path");
    clock_to(&clock, last + 1);
    assert_paths_expire("expiry_32", &node, &clock, &all);
    tracker_reset();
    let run = tick_until_idle(&mut node, &clock);
    let tick = run.tick();
    assert!(
        !tick.lost.is_empty(),
        "premise expiry_32: the tick expired no path"
    );
    assert_each_once("expiry_32: PathLost", &run.lost(), &all);
    let load = run.load();
    println!(
        "CALL_TRANSIENT row=expiry_32 peak={} calls={} tick_peak={} lost={} events={}",
        load.peak,
        load.calls,
        tick.peak,
        tick.lost.len(),
        tick.events
    );
    TableRow {
        id: "expiry_32",
        load,
        control: None,
    }
}

/// Rows `expiry_beside_owed` (`n` = 16) and `expiry_4_beside_owed`
/// (`n` = 4): P1 is lost just before the first path would expire, and the
/// tick in which the `n` earliest serial paths expire still owes its
/// reports. The control paid them before the paths expired.
///
/// The tick shares `OWED_CALL_EVENTS` between the expiries and the owed
/// `PathLost` reports round robin (LV-1006 order B); the row asserts both
/// counts. Beside 16 expiries the tick pays four of each, the rest goes out
/// on the calls after it; `expiry_4_beside_owed` pays its four expiries and
/// four owed reports.
fn row_expiry_beside_owed(id: &'static str, n: usize) -> TableRow {
    let run = |owed: bool| -> Drained {
        let (mut node, clock, via_p1, _) = mixed_board();
        let entries = node.path_table_entries();
        let first = entries.iter().map(|e| e.expires_ms).min().expect("a path");
        let mut serial: Vec<(u64, Hash)> = entries
            .iter()
            .filter(|e| e.interface_index == SERIAL)
            .map(|e| (e.expires_ms, e.hash))
            .collect();
        serial.sort();
        assert!(serial.len() >= n, "premise {id}: {n} serial paths");
        let expiring: Vec<Hash> = serial[..n].iter().map(|(_, h)| *h).collect();
        let tick_at = serial[n - 1].0 + 1;
        clock_to(&clock, first - 1_000);
        tracker_reset();
        let mut before = vec![seq_call(|| {
            node.handle_interface_peer_lost(InterfaceId(BLE), P1)
        })];
        if !owed {
            due_ticks(&mut node, &clock, &mut before);
        }
        let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
        let owed_losses = via_p1.len() - lost_before.len();
        assert_eq!(
            owed_losses > 0,
            owed,
            "premise {id} owed={owed}: losses owed: {owed_losses}"
        );
        clock_to(&clock, tick_at);
        assert_paths_expire(id, &node, &clock, &expiring);
        assert!(
            serial.get(n).is_none_or(|(at, _)| *at >= clock.now_ms()),
            "premise {id}: only the {n} earliest serial paths are due to expire"
        );
        tracker_reset();
        let r = tick_until_idle(&mut node, &clock);
        let tick = r.tick();
        let expired = tick.lost.iter().filter(|h| expiring.contains(h)).count();
        let owed_paid = tick.lost.iter().filter(|h| via_p1.contains(h)).count();
        assert!(
            expired > 0,
            "premise {id} owed={owed}: the tick expired no path"
        );
        // LV-1006 order B: expiries and owed losses draw from one budget
        // round robin, one unit each per turn, so while both owe each gets
        // half of it and the other takes what one leaves (the budget is
        // even, so the turn that starts does not matter). Until order B the
        // owed reports took only what the expiries left,
        // `min(owed, OWED_CALL_EVENTS - expired)`: 0 beside 16 expiries.
        let half = OWED_CALL_EVENTS / 2;
        assert_eq!(
            (expired, owed_paid),
            (
                n.min(half.max(OWED_CALL_EVENTS.saturating_sub(owed_losses))),
                owed_losses.min(half.max(OWED_CALL_EVENTS.saturating_sub(n)))
            ),
            "{id} owed={owed}: the tick shares its budget between {n} due expiries and \
             {owed_losses} owed reports round robin"
        );
        if owed && n < OWED_CALL_EVENTS {
            assert!(
                owed_paid > 0,
                "premise {id}: expiries and owed losses fire in the same tick"
            );
        }
        let mut lost = lost_before.clone();
        lost.extend(r.lost());
        let mut want = via_p1.clone();
        want.extend(expiring.iter().copied());
        assert_each_once(&format!("{id} owed={owed}: PathLost"), &lost, &want);
        let load = r.load();
        println!(
            "CALL_TRANSIENT row={id} owed={owed} owed_losses_at_entry={owed_losses} peak={} \
             calls={} tick_peak={} expired={expired} owed_paid={owed_paid} events={}",
            load.peak, load.calls, tick.peak, tick.events
        );
        r
    };
    let control = run(false);
    let owed = run(true);
    TableRow {
        id,
        load: owed.load(),
        control: Some(control.load()),
    }
}

/// Row `everything` (the oversight's binding 2 on 2513): the tick of
/// [`everything_due_at_once`] and the calls after it, judged against
/// `CALL_TRANSIENT_BYTES`.
fn row_everything() -> TableRow {
    let e = everything_due_at_once();
    let load = Load {
        peak: e.calls.iter().map(|c| c.peak).max().unwrap_or(0),
        calls: e.calls.len(),
    };
    println!(
        "CALL_TRANSIENT row=everything peak={} calls={} tick_peak={} events={}",
        load.peak, load.calls, e.calls[0].peak, e.calls[0].events
    );
    TableRow {
        id: "everything",
        load,
        control: None,
    }
}

/// LV-1006 order A, the heap table: for each mixture of due sources, the
/// heap rise of the measured `handle_timeout` and of every call after it
/// until nothing is due, judged by the largest of them. Each row asserts as
/// premises that the whole burst is due when the measured call begins and
/// that each source meant to fire pays in it, and after the drive that
/// every fed rebroadcast and every expected `PathLost` went out. Pure rows
/// are judged against `CALL_TRANSIENT_BYTES`, mixed rows against the same
/// sequence without the owed work; the failing rows must be exactly the
/// register's.
#[test]
fn heap_of_one_tick_per_mixture_of_due_sources() {
    let _instrument = take_instrument();
    let rows = [
        row_owed_4_8(),
        row_rebroadcast("rebroadcast_k6", 6),
        row_rebroadcast("rebroadcast_k16", 16),
        row_owed_beside_k6(),
        row_held_release_owed(),
        row_node_event_owed_4_4(),
        row_expiry_32(),
        row_expiry_beside_owed("expiry_beside_owed", 16),
        row_expiry_beside_owed("expiry_4_beside_owed", 4),
        row_everything(),
    ];
    let mut failing = Vec::new();
    for row in &rows {
        println!(
            "CALL_TRANSIENT_TABLE {} bound={CALL_TRANSIENT_BYTES} fails={}",
            row.line(),
            row.fails()
        );
        if row.fails() {
            failing.push(row.line());
        }
    }
    let ids: Vec<&str> = rows.iter().map(|r| r.id).collect();
    let mut unique = ids.clone();
    unique.sort();
    unique.dedup();
    assert_eq!(unique.len(), ids.len(), "row ids are unique");
    for id in registered(is_table_row) {
        assert!(
            ids.contains(&id.as_str()),
            "the register names {id}, a row this table does not measure"
        );
    }
    assert_matches_register("the heap table", is_table_row, &failing);
}

/// A register id of the heap table (every id the progress test does not
/// claim).
fn is_table_row(id: &str) -> bool {
    !is_progress_row(id)
}

/// A register id of the progress test.
fn is_progress_row(id: &str) -> bool {
    id.starts_with("progress_")
}

/// The sources of the progress test, in the order `Transport::poll` pays
/// them.
const SOURCES: [&str; 4] = ["expiry", "rebroadcast", "owed_losses", "owed_reoffers"];

/// Calls a source may go without paying anything while it still owes work
/// (the progress window W of the oversight's binding 1): a source may be
/// passed over in one call, never in two in a row. With four sources and a
/// shared budget of `OWED_CALL_EVENTS` = 8 events, a round robin pays each
/// in every call, and a scheme that serves two sources a call still pays
/// each in every second one.
const PROGRESS_WINDOW: usize = 2;

/// What "everything due at once" set due, and the calls that paid it.
struct Everything {
    /// The measured tick first, then the calls the core asked for at once.
    calls: Vec<SeqCall>,
    /// Paths that expire in the tick: the old serial paths and `relearned`.
    expiring: Vec<Hash>,
    /// The fresh destinations whose relay ladders fall due in the tick.
    rebroadcast: Vec<Hash>,
    /// P1's paths whose `PathLost` report was still owed at the tick.
    owed_losses: Vec<Hash>,
    /// Every path that was lost in the whole sequence: P1's and the
    /// expired ones.
    every_loss: Vec<Hash>,
    /// `PathLost` reports before the tick.
    lost_before: Vec<Hash>,
    /// The re-offers to P2 the whole sequence must emit.
    expected_reoffers: Vec<Hash>,
    /// Re-offers to P2 before the tick (the peer-up call).
    reoffered_before: Vec<Hash>,
    /// The owed P1 destination that was learned again on the serial port
    /// and expires in the tick (audit 2423 finding 4).
    relearned: Hash,
}

/// "Everything due at once" (the oversight's binding 1 on LV-1006), the
/// largest mixture one tick can be given: P1's owed `PathLost` reports,
/// P2's owed re-offer, k = 16 relay rebroadcasts, and 16 path expiries, one
/// of them a destination whose report was owed, learned again and then
/// expired before the owed report drained (audit 2423 finding 4).
///
/// Not 32 expiries: the board's path table holds 32 paths, and the tick's
/// 16 rebroadcasts need 16 of them learned after P1 was lost, while P1's
/// paths must stand until it is lost. So 16 paths via P1 (lost, owed), 15
/// via serial plus the relearned one (expiring), 16 fresh (rebroadcast).
/// The mixture with 32 expiries, `everything_expiry_32`, is a row without a
/// helper: it would need more than 32 paths at once.
fn everything_due_at_once() -> Everything {
    let (mut node, clock) = make_board();
    let mut p1_dests = Vec::new();
    for i in 0..PATH_CAP - 1 {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        if i % 2 == 0 {
            drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
            p1_dests.push(dest);
        } else {
            drop(node.handle_packet(InterfaceId(SERIAL), &raw));
        }
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    assert_eq!(node.path_count(), PATH_CAP - 1, "premise: 16 + 15 paths");
    clock.advance(1_000);
    let entries = node.path_table_entries();
    let via_p1: Vec<Hash> = entries
        .iter()
        .filter(|e| e.interface_index == BLE)
        .map(|e| e.hash)
        .collect();
    let serial: Vec<Hash> = entries
        .iter()
        .filter(|e| e.interface_index == SERIAL)
        .map(|e| e.hash)
        .collect();
    assert_eq!((via_p1.len(), serial.len()), (16, 15), "premise: the fill");

    tracker_reset();
    let mut before = vec![seq_call(|| {
        node.handle_interface_peer_lost(InterfaceId(BLE), P1)
    })];
    assert_eq!(
        before[0].lost.len(),
        PATH_LOST_CHUNK,
        "premise: P1's reports are partial"
    );
    let owed_losses: Vec<Hash> = via_p1
        .iter()
        .copied()
        .filter(|h| !before[0].lost.contains(h))
        .collect();
    let relearned = *owed_losses.last().expect("an owed report");
    let dest = p1_dests
        .iter_mut()
        .find(|d| *d.hash().as_bytes() == relearned)
        .expect("the destination of the owed report");
    let raw = relayed_announce_of(dest, clock.now_ms());
    before.push(seq_call(|| node.handle_packet(InterfaceId(SERIAL), &raw)));
    assert!(
        node.path_table_entries()
            .iter()
            .any(|e| e.hash == relearned && e.interface_index == SERIAL),
        "premise: the owed destination was learned again"
    );

    // The fresh announces come 30 s later, so their paths outlive the
    // relearned one by 30 s, then P2 comes up and is offered what is cached.
    clock.advance(30_000);
    let rebroadcast = feed_at_one_instant(&mut node, &clock, 16);
    assert_eq!(
        node.path_count(),
        PATH_CAP,
        "premise: the path table is full"
    );
    let standing: Vec<Hash> = node.path_table_entries().iter().map(|e| e.hash).collect();
    let cached: Vec<Hash> = node
        .announce_cache_entries()
        .iter()
        .map(|e| e.hash)
        .filter(|h| standing.contains(h))
        .collect();
    before.push(seq_call(|| {
        node.handle_interface_peer_up(InterfaceId(BLE), P2)
    }));
    let reoffered_before: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
    assert_eq!(
        reoffered_before.len(),
        REOFFER_CHUNK,
        "premise: P2's re-offer is partial"
    );

    let mut expiring = serial.clone();
    expiring.push(relearned);
    let entries = node.path_table_entries();
    let expiry_of = |h: &Hash| {
        entries
            .iter()
            .find(|e| e.hash == *h)
            .map(|e| e.expires_ms)
            .expect("a standing path")
    };
    let tick_at = expiring.iter().map(expiry_of).max().expect("a path") + 1;
    let fresh_expiry = rebroadcast.iter().map(expiry_of).min().expect("a path");
    assert!(
        fresh_expiry >= tick_at,
        "premise: the fresh paths outlive the tick"
    );
    // Re-offers: what the peer-up paid, and every other cached announce
    // whose path survives the tick (the expiring ones are skipped by the
    // owed drive, P1's are gone).
    let expected_reoffers: Vec<Hash> = cached
        .iter()
        .copied()
        .filter(|h| reoffered_before.contains(h) || !expiring.contains(h))
        .collect();
    clock_to(&clock, tick_at);

    let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    let mut every_loss = via_p1.clone();
    every_loss.extend(serial.iter().copied());
    tracker_reset();
    let mut calls = vec![seq_call(|| node.handle_timeout())];
    due_ticks(&mut node, &clock, &mut calls);
    Everything {
        calls,
        expiring,
        rebroadcast,
        owed_losses,
        every_loss,
        lost_before,
        expected_reoffers,
        reoffered_before,
        relearned,
    }
}

/// What of `source` is still owed after `calls` (and what came before).
fn pending(e: &Everything, source: &str, calls: &[SeqCall]) -> Vec<Hash> {
    let lost: Vec<Hash> = calls.iter().flat_map(|c| c.lost.clone()).collect();
    let reoffered: Vec<Hash> = calls.iter().flat_map(|c| c.reoffered.clone()).collect();
    let others: Vec<Hash> = calls.iter().flat_map(|c| c.others.clone()).collect();
    match source {
        "expiry" => e
            .expiring
            .iter()
            .copied()
            .filter(|h| !lost.contains(h))
            .collect(),
        "rebroadcast" => e
            .rebroadcast
            .iter()
            .copied()
            .filter(|h| !others.contains(h))
            .collect(),
        // The relearned destination stands in `expiring` as well; its one
        // report is the expiry's, so it is not counted as progress of the
        // owed losses (audit 2511 finding 3: otherwise its expiry passed
        // for a paid owed report).
        "owed_losses" => e
            .owed_losses
            .iter()
            .copied()
            .filter(|h| *h != e.relearned && !lost.contains(h))
            .collect(),
        _ => e
            .expected_reoffers
            .iter()
            .copied()
            .filter(|h| !e.reoffered_before.contains(h) && !reoffered.contains(h))
            .collect(),
    }
}

/// LV-1006 order A, the progress test (the oversight's binding 1): with
/// everything due at once, every source drains within N calls, every
/// `PathLost` arrives exactly once, the re-offers are exactly the expected
/// set, and every source makes progress in every window of
/// `PROGRESS_WINDOW` calls. Each of (a) to (d) that fails is a register
/// line of its own; (e), that every source owes work when the tick begins,
/// is a hard premise and panics instead.
#[test]
fn every_source_drains_and_progresses_when_everything_is_due() {
    let _instrument = take_instrument();
    let e = everything_due_at_once();
    let mut failing = Vec::new();

    // (e), a premise: a re-offer to P2 is still owed when the tick begins
    // (audit 2509 condition 3), and so is every other source.
    let at_entry: Vec<usize> = SOURCES.iter().map(|s| pending(&e, s, &[]).len()).collect();
    println!(
        "PROGRESS entry expiry={} rebroadcast={} owed_losses={} owed_reoffers={} \
         lost_before={} relearned_owed={}",
        at_entry[0],
        at_entry[1],
        at_entry[2],
        at_entry[3],
        e.lost_before.len(),
        e.owed_losses.contains(&e.relearned),
    );
    assert!(
        at_entry.iter().all(|n| *n > 0),
        "premise: every source owes work when the tick begins: {at_entry:?}"
    );

    // (a) N: the deferrable events of the tick fill at most OWED_CALL_EVENTS
    // a call, and the re-offers move at most REOFFER_CHUNK a call:
    // N = ceil((expiry + rebroadcast + owed losses) / OWED_CALL_EVENTS)
    //   + ceil(owed re-offers / REOFFER_CHUNK).
    let n_bound = (at_entry[0] + at_entry[1] + at_entry[2]).div_ceil(OWED_CALL_EVENTS)
        + at_entry[3].div_ceil(REOFFER_CHUNK);
    let drained_after = (0..=e.calls.len()).find(|&i| {
        SOURCES
            .iter()
            .all(|s| pending(&e, s, &e.calls[..i]).is_empty())
    });
    for (i, c) in e.calls.iter().enumerate() {
        println!(
            "PROGRESS call={i} peak={} lost={} rebroadcast={} reoffered={} events={}",
            c.peak,
            c.lost.len(),
            c.others
                .iter()
                .filter(|h| e.rebroadcast.contains(h))
                .count(),
            c.reoffered.len(),
            c.events
        );
    }
    println!(
        "PROGRESS n_bound={n_bound} = ({} + {} + {}).div_ceil({OWED_CALL_EVENTS}) + \
         {}.div_ceil({REOFFER_CHUNK}) calls={} drained_after={drained_after:?}",
        at_entry[0],
        at_entry[1],
        at_entry[2],
        at_entry[3],
        e.calls.len()
    );
    match drained_after {
        Some(n) if n <= n_bound => {}
        Some(n) => failing.push(format!("progress_a calls={n} n={n_bound}")),
        None => failing.push(format!(
            "progress_a calls=never n={n_bound} made={}",
            e.calls.len()
        )),
    }

    // (b) every PathLost expected arrives exactly once: none missing, none
    // doubled, the relearned-then-expired destination included.
    let mut lost: Vec<Hash> = e.lost_before.clone();
    lost.extend(e.calls.iter().flat_map(|c| c.lost.clone()));
    let missing = e.every_loss.iter().filter(|h| !lost.contains(h)).count();
    let doubled = e
        .every_loss
        .iter()
        .filter(|h| lost.iter().filter(|l| l == h).count() > 1)
        .count();
    let relearned_reports = lost.iter().filter(|l| **l == e.relearned).count();
    let unexpected = lost.iter().filter(|h| !e.every_loss.contains(h)).count();
    println!(
        "PROGRESS losses expected={} reported={} missing={missing} doubled={doubled} \
         unexpected={unexpected} relearned_reports={relearned_reports}",
        e.every_loss.len(),
        lost.len()
    );
    if missing > 0 {
        failing.push(format!("progress_b:missing path_lost={missing}"));
    }
    if doubled > 0 {
        failing.push(format!(
            "progress_b:doubled path_lost={doubled} relearned_reports={relearned_reports}"
        ));
    }
    if unexpected > 0 {
        failing.push(format!("progress_b:unexpected path_lost={unexpected}"));
    }

    // (c) the re-offers of the whole sequence are exactly the expected set.
    let mut reoffered = e.reoffered_before.clone();
    reoffered.extend(e.calls.iter().flat_map(|c| c.reoffered.clone()));
    let mut got = reoffered.clone();
    got.sort();
    let mut want = e.expected_reoffers.clone();
    want.sort();
    println!(
        "PROGRESS reoffers expected={} got={}",
        want.len(),
        got.len()
    );
    if got != want {
        let missing = want.iter().filter(|h| !got.contains(h)).count();
        let extra = got.len() + missing - want.len();
        failing.push(format!(
            "progress_c reoffers_missing={missing} reoffers_extra={extra}"
        ));
    }

    // (d) every source makes progress in every window of PROGRESS_WINDOW
    // calls while it still owes work at the window's start.
    for source in SOURCES {
        let starved = (0..e.calls.len()).find(|&i| {
            let owed = pending(&e, source, &e.calls[..i]);
            let end = (i + PROGRESS_WINDOW).min(e.calls.len());
            !owed.is_empty() && pending(&e, source, &e.calls[..end]).len() == owed.len()
        });
        if let Some(i) = starved {
            failing.push(format!(
                "progress_d:{source} window={PROGRESS_WINDOW} from_call={i}"
            ));
        }
    }
    failing.extend(stream_beside_owed_work());
    failing.extend(narrow_budget_beside_receipt_timeouts());
    assert_matches_register("the progress test", is_progress_row, &failing);
}

/// Rounds of the steady relay stream in [`stream_beside_owed_work`].
const STREAM_ROUNDS: usize = 4;
/// Relay rebroadcasts due in every call of the stream: half the shared
/// budget, so the owed work has a room of four in each call.
const STREAM_PER_CALL: usize = OWED_CALL_EVENTS / 2;

/// The second row of the progress test, `stream`: the owed debts beside a
/// steady relay stream, `STREAM_PER_CALL` rebroadcasts falling due in every
/// call of a driver that ticks every `PATHFINDER_RW_MS`. Until LV-1006
/// order B every call left the owed work a room of four, the case in which
/// one debt could take all of it (audit 2509 finding 2); since order B the
/// rebroadcasts draw from the same budget round robin, three sources in
/// every call. The 16
/// paths via P1 are learned first, so the 16 cached announces P2 is offered
/// are the serial ones. Returns its failing register lines.
fn stream_beside_owed_work() -> Vec<String> {
    let (mut node, clock) = make_board();
    for i in 0..PATH_CAP {
        let raw = relayed_announce(clock.now_ms());
        let out = if i < PATH_CAP / 2 {
            node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw)
        } else {
            node.handle_packet(InterfaceId(SERIAL), &raw)
        };
        drop(out);
        clock.advance(500);
    }
    drain_ladders(&mut node, &clock);
    clock.advance(1_000);
    let via_p1: Vec<Hash> = node
        .path_table_entries()
        .iter()
        .filter(|e| e.interface_index == BLE)
        .map(|e| e.hash)
        .collect();
    assert_eq!(via_p1.len(), PATH_CAP / 2, "premise: 16 paths via P1");
    tracker_reset();
    let before = owe_reoffer_and_losses(&mut node);
    let mut calls: Vec<SeqCall> = Vec::new();
    let mut fed_all = Vec::new();
    for round in 0..STREAM_ROUNDS {
        let fed = feed_at_one_instant(&mut node, &clock, STREAM_PER_CALL);
        clock.advance(PATHFINDER_RW_MS);
        let row = format!("stream round {round}");
        assert_rebroadcasts_due(&row, &node, &clock, &fed);
        fed_all.extend(fed);
        let tick = seq_call(|| node.handle_timeout());
        // Since LV-1006 order B the stream's rebroadcasts draw from the
        // budget too, so a call may pay one an earlier round left due.
        assert!(
            rebroadcast_of(&tick, &fed_all) > 0,
            "premise {row}: the call paid no relay rebroadcast"
        );
        calls.push(tick);
    }
    // After the stream, the node driven until nothing is due: every fed
    // rebroadcast and every owed loss went out, each loss once.
    let mut tail = Vec::new();
    due_ticks(&mut node, &clock, &mut tail);
    let all: Vec<SeqCall> = calls.iter().cloned().chain(tail).collect();
    assert_all_rebroadcast("stream", &all, &fed_all);
    let mut lost: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    lost.extend(all.iter().flat_map(|c| c.lost.clone()));
    assert_each_once("stream: PathLost", &lost, &via_p1);
    let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    let losses_owed_after = |n: usize| {
        let lost: Vec<Hash> = calls[..n].iter().flat_map(|c| c.lost.clone()).collect();
        via_p1
            .iter()
            .filter(|h| !lost_before.contains(h) && !lost.contains(h))
            .count()
    };
    for (i, c) in calls.iter().enumerate() {
        println!(
            "PROGRESS_STREAM call={i} peak={} rebroadcast={} reoffered={} lost={} \
             losses_owed_at_entry={}",
            c.peak,
            c.other_announces,
            c.reoffered.len(),
            c.lost.len(),
            losses_owed_after(i)
        );
    }
    assert!(
        calls[..PROGRESS_WINDOW]
            .iter()
            .all(|c| !c.reoffered.is_empty()),
        "premise: P2's re-offer was still owed in each call of the first window"
    );
    assert!(
        losses_owed_after(0) > 0,
        "premise: P1's reports were owed when the stream began"
    );
    let mut failing = Vec::new();
    let starved = (0..calls.len()).find(|&i| {
        let owed = losses_owed_after(i);
        let end = (i + PROGRESS_WINDOW).min(calls.len());
        owed > 0 && losses_owed_after(end) == owed
    });
    if let Some(i) = starved {
        failing.push(format!(
            "progress_d_stream:owed_losses window={PROGRESS_WINDOW} from_call={i}"
        ));
    }
    failing
}

/// The heap rise of one `handle_timeout` that pays `n` units of one
/// drawing source and nothing else (LV-1006 order B, item 3: the unit cost
/// of each source, measured at two sizes). Returns the tick's peak and how
/// many units it paid.
fn one_source_tick(source: &str, n: usize) -> (usize, usize) {
    let (mut node, clock) = make_board();
    match source {
        "rebroadcast" => {
            let fed = feed_at_one_instant(&mut node, &clock, n);
            clock.advance(PATHFINDER_RW_MS);
            assert_rebroadcasts_due("unit rebroadcast", &node, &clock, &fed);
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            (tick.peak, rebroadcast_of(&tick, &fed))
        }
        "expiry" => {
            let fed = feed_at_one_instant(&mut node, &clock, n);
            drain_ladders(&mut node, &clock);
            let entries = node.path_table_entries();
            let last = entries.iter().map(|e| e.expires_ms).max().expect("a path");
            clock_to(&clock, last + 1);
            assert_paths_expire("unit expiry", &node, &clock, &fed);
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            (tick.peak, tick.lost.len())
        }
        "owed_losses" => {
            for _ in 0..PATH_LOST_CHUNK + n {
                let raw = relayed_announce(clock.now_ms());
                drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
                clock.advance(500);
            }
            drain_ladders(&mut node, &clock);
            let lost = node.handle_interface_peer_lost(InterfaceId(BLE), P1);
            drop(lost);
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            (tick.peak, tick.lost.len())
        }
        _ => {
            for _ in 0..REOFFER_CHUNK + n {
                let raw = relayed_announce(clock.now_ms());
                drop(node.handle_packet(InterfaceId(SERIAL), &raw));
                clock.advance(500);
            }
            drain_ladders(&mut node, &clock);
            warm_ble(&mut node, &clock);
            let up = node.handle_interface_peer_up(InterfaceId(BLE), P2);
            drop(up);
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            (tick.peak, tick.reoffered.len())
        }
    }
}

/// LV-1006 order B, item 3: the cost per unit of each source that draws
/// from the per-call budget, measured as the slope between two sizes of a
/// tick that pays that source alone. Printed for the record and the doc of
/// the budget.
#[test]
fn unit_cost_of_each_drawing_source() {
    let _instrument = take_instrument();
    for (source, a, b) in [
        ("rebroadcast", 4, 8),
        ("expiry", 4, 8),
        ("owed_losses", 4, 8),
        ("owed_reoffers", 2, 4),
    ] {
        let (peak_a, paid_a) = one_source_tick(source, a);
        let (peak_b, paid_b) = one_source_tick(source, b);
        assert_eq!(
            (paid_a, paid_b),
            (a, b),
            "premise {source}: the tick paid {a} and {b} units"
        );
        let slope = (peak_b as f64 - peak_a as f64) / (b - a) as f64;
        println!(
            "UNIT_COST source={source} n={a} peak={peak_a} n={b} peak={peak_b} \
             slope={slope:.0} per unit"
        );
    }
}

/// Receipts that time out in each of the two calls of
/// [`narrow_budget_beside_receipt_timeouts`]: their events fill six of the
/// call's `OWED_CALL_EVENTS` = 8, so the deferrable work has a room of two,
/// fewer than its three sources.
const NARROW_TIMEOUTS_PER_CALL: usize = 6;

/// Send `n` packets to the local GROUP destination `group`, each with a
/// receipt that times out `RECEIPT_TIMEOUT_DEFAULT_MS` from now (no path,
/// so the default). The output of each send is dropped.
fn send_with_receipts(node: &mut Board, group: &DestinationHash, n: usize) {
    for i in 0..n {
        let (_, out) = node
            .send_single_packet(group, &[i as u8; 8])
            .expect("send to the group");
        drop(out);
    }
}

/// The third row of the progress test, `narrow` (LV-1006 order B, its
/// item 4): the deferrable work owes three sources (relay rebroadcasts,
/// owed `PathLost` reports, owed re-offers) while in two calls in a row
/// [`NARROW_TIMEOUTS_PER_CALL`] receipts time out (a source that only
/// counts against the budget), so each of those calls leaves the budget a
/// room of two. A round robin that starts every call at the same source
/// pays the same two sources in both and the third in neither; one whose
/// turn goes on from call to call pays every source within
/// `PROGRESS_WINDOW` calls. Returns its failing register lines.
fn narrow_budget_beside_receipt_timeouts() -> Vec<String> {
    const FED: usize = 8;
    let (mut node, clock, via_p1, cached) = mixed_board();
    let mut group = Destination::new(
        Some(Identity::generate(&mut OsRng)),
        Direction::In,
        DestinationType::Group,
        "lxmf",
        &["narrow"],
    )
    .expect("group destination");
    group.create_group_key(&mut OsRng).expect("group key");
    let group_hash = *group.hash();
    node.register_destination(group);
    // The debts: P2's re-offer and P1's reports owed, fresh relay ladders
    // and the first batch of receipts, with no call between them and the
    // tick.
    tracker_reset();
    let before = owe_reoffer_and_losses(&mut node);
    let fed = feed_at_one_instant(&mut node, &clock, FED);
    send_with_receipts(&mut node, &group_hash, NARROW_TIMEOUTS_PER_CALL);
    clock.advance(RECEIPT_TIMEOUT_DEFAULT_MS + 1);
    assert_rebroadcasts_due("narrow", &node, &clock, &fed);
    let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    let reoffered_before: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
    let cached_now: Vec<Hash> = node
        .announce_cache_entries()
        .iter()
        .map(|e| e.hash)
        .collect();
    let reoffers_owed: Vec<Hash> = cached
        .iter()
        .copied()
        .filter(|h| !via_p1.contains(h) && !reoffered_before.contains(h) && cached_now.contains(h))
        .collect();
    let losses_owed: Vec<Hash> = via_p1
        .iter()
        .copied()
        .filter(|h| !lost_before.contains(h))
        .collect();
    assert!(
        reoffers_owed.len() >= 2 && losses_owed.len() >= 2,
        "premise narrow: owed at the tick's entry {} re-offers and {} losses",
        reoffers_owed.len(),
        losses_owed.len()
    );
    let mut calls = vec![seq_call(|| node.handle_timeout())];
    // The second batch, sent right after the first call and timed out at
    // the second.
    send_with_receipts(&mut node, &group_hash, NARROW_TIMEOUTS_PER_CALL);
    clock.advance(RECEIPT_TIMEOUT_DEFAULT_MS + 1);
    calls.push(seq_call(|| node.handle_timeout()));
    for (i, c) in calls.iter().enumerate() {
        assert_eq!(
            c.delivery_timeouts, NARROW_TIMEOUTS_PER_CALL,
            "premise narrow: call {i} timed out a batch of receipts"
        );
    }
    due_ticks(&mut node, &clock, &mut calls);
    // Everything arrives: every fed rebroadcast, every loss once, every
    // owed re-offer.
    assert_all_rebroadcast("narrow", &calls, &fed);
    let mut lost = lost_before.clone();
    lost.extend(calls.iter().flat_map(|c| c.lost.clone()));
    assert_each_once("narrow: PathLost", &lost, &via_p1);
    let reoffered: Vec<Hash> = calls.iter().flat_map(|c| c.reoffered.clone()).collect();
    let missing = reoffers_owed
        .iter()
        .filter(|h| !reoffered.contains(h))
        .count();
    assert_eq!(missing, 0, "narrow: owed re-offers never reached P2");
    let pending = |source: &str, n: usize| -> usize {
        let done = &calls[..n];
        match source {
            "rebroadcast" => fed
                .iter()
                .filter(|h| !done.iter().any(|c| c.others.contains(h)))
                .count(),
            "owed_losses" => losses_owed
                .iter()
                .filter(|h| !done.iter().any(|c| c.lost.contains(h)))
                .count(),
            _ => reoffers_owed
                .iter()
                .filter(|h| !done.iter().any(|c| c.reoffered.contains(h)))
                .count(),
        }
    };
    for (i, c) in calls.iter().enumerate() {
        println!(
            "PROGRESS_NARROW call={i} peak={} receipt_timeouts={} rebroadcast={} lost={} \
             reoffered={} events={} owed_at_entry=(rebroadcast {}, owed_losses {}, \
             owed_reoffers {})",
            c.peak,
            c.delivery_timeouts,
            rebroadcast_of(c, &fed),
            c.lost.len(),
            c.reoffered.len(),
            c.events,
            pending("rebroadcast", i),
            pending("owed_losses", i),
            pending("owed_reoffers", i)
        );
    }
    let mut failing = Vec::new();
    for source in ["rebroadcast", "owed_losses", "owed_reoffers"] {
        let starved = (0..calls.len()).find(|&i| {
            let owed = pending(source, i);
            let end = (i + PROGRESS_WINDOW).min(calls.len());
            owed > 0 && pending(source, end) == owed
        });
        if let Some(i) = starved {
            failing.push(format!(
                "progress_d_narrow:{source} window={PROGRESS_WINDOW} from_call={i}"
            ));
        }
    }
    failing
}
