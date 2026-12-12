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

use leviculum_core::constants::{MTU, TRUNCATED_HASHBYTES};
use leviculum_core::embedded_storage::EmbeddedStorage;
use leviculum_core::packet::{HeaderType, Packet, TransportType};
use leviculum_core::traits::Clock;
use leviculum_core::transport::{
    AnnounceTxOccasion, TransportEvent, PATH_LOST_CHUNK, REOFFER_CHUNK,
};
use leviculum_core::{
    Action, Destination, DestinationType, Direction, Identity, InterfaceId, NodeCore,
    NodeCoreBuilder, NodeEvent, TickOutput,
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
    let other_announces = out
        .events
        .iter()
        .filter(|e| {
            matches!(e, NodeEvent::AnnounceTransmitted { occasion, .. }
                if *occasion != AnnounceTxOccasion::Reoffer)
        })
        .count();
    drop(out);
    SeqCall {
        peak: peak_minus_entry,
        reoffered,
        sends_to_p2,
        lost,
        other_announces,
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
    for _ in 0..NEW_ANNOUNCES {
        let raw = relayed_announce(clock.now_ms());
        drop(node.handle_packet(InterfaceId(SERIAL), &raw));
        clock.advance(500);
    }
    clock.advance(2_000);
    tracker_reset();
    let tick = seq_call(|| node.handle_timeout());
    let mut after = Vec::new();
    due_ticks(&mut node, &clock, &mut after);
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
    assert!(
        tick.other_announces >= 5,
        "premise: at least five relay emissions fell due in the tick, got {}",
        tick.other_announces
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
/// beside them an owed re-offer, fall into a `handle_timeout` that also
/// emits six relay rebroadcasts. The owed work adds nothing to that tick's
/// peak beyond `CALL_TRANSIENT_BYTES` or beyond what the same tick costs
/// with nothing owed, whichever is larger, and every owed report and
/// re-offer still goes out exactly once on the later calls.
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
        assert_eq!(
            tick.other_announces, control.other_announces,
            "premise {owed:?}: the same rebroadcasts fell due as in the control"
        );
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
