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
//! against the register `board_call_transient_register.txt`. Order A2 runs
//! both on two boards: the board before its radio is configured
//! (`make_uncapped_board`) and the board as the firmware configures it, its
//! LoRa announce cap registered (`make_capped_board`); a capped row's
//! register id ends in `:capped`. Order A3 takes the peaks of the capped
//! rows apart by allocation (`peak_census_of_the_capped_rows`: the blocks
//! alive at the peak with size, count and origin), prints the element sizes
//! and capacities of the containers that grow in the call
//! (`element_sizes_and_capacities_of_the_action_and_cap_queues`) and runs
//! the census rows a second time in the same node
//! (`warm_state_of_the_capped_rows`, register ids ending in `:capped:warm`).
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

use std::backtrace::Backtrace;
use std::cell::{Cell, RefCell};
use std::collections::HashMap;
use std::rc::Rc;
use std::sync::atomic::Ordering;

use rand_core::OsRng;

use common::alloc_instrument::{
    armed, live, live_blocks, peak, replay, set_site_threshold, site_of, take_instrument,
    take_sites, take_trace, tracker_reset, AttributingAlloc, Op, Replay, PEAK,
};

use leviculum_core::constants::{
    LINK_REQUEST_MAX_RETRIES, MTU, PATHFINDER_RW_MS, PATH_REQUEST_GRACE_MS, TRUNCATED_HASHBYTES,
};
use leviculum_core::embedded_storage::EmbeddedStorage;
use leviculum_core::link::LinkState;
use leviculum_core::memory_storage::MemoryStorage;
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::rnode::{
    derive_preamble_symbols, AnnounceCapBitrate, RadioConfigWire, DEFAULT_TX_POWER_DBM,
};
use leviculum_core::traits::Clock;
use leviculum_core::transport::{
    AnnounceTxOccasion, TransportEvent, OWED_CALL_EVENTS, PATH_LOST_CHUNK, REOFFER_CHUNK,
};
use leviculum_core::{
    Action, Destination, DestinationHash, DestinationType, Direction, Identity, InterfaceId,
    InterfaceMode, LinkId, NodeCore, NodeCoreBuilder, NodeEvent, TickOutput,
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

/// Which board the helpers of this file build (LV-1006 order A2): the
/// board before its radio is configured, or the board as the firmware
/// configures it, with the LoRa announce cap registered.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum BoardKind {
    /// [`make_uncapped_board`].
    Uncapped,
    /// [`make_capped_board`].
    Capped,
}

impl BoardKind {
    /// The suffix of a register id measured on this board.
    fn suffix(self) -> &'static str {
        match self {
            BoardKind::Uncapped => "",
            BoardKind::Capped => ":capped",
        }
    }

    fn name(self) -> &'static str {
        match self {
            BoardKind::Uncapped => "uncapped",
            BoardKind::Capped => "capped",
        }
    }
}

/// Both boards, in the order every row runs on them.
const BOARDS: [BoardKind; 2] = [BoardKind::Uncapped, BoardKind::Capped];

thread_local! {
    /// The board [`make_board`] builds on this thread; each test runs on
    /// its own thread, so a row's choice never leaks into another test.
    static BOARD: Cell<BoardKind> = const { Cell::new(BoardKind::Uncapped) };
}

/// Run `f` with [`make_board`] building `kind`, and restore the board
/// before, even if `f` panics.
fn on_board<T>(kind: BoardKind, f: impl FnOnce() -> T) -> T {
    struct Restore(BoardKind);
    impl Drop for Restore {
        fn drop(&mut self) {
            BOARD.with(|b| b.set(self.0));
        }
    }
    let _restore = Restore(BOARD.with(|b| b.replace(kind)));
    f()
}

/// The board every helper of this file starts from: the uncapped board
/// unless a row runs under [`on_board`] with the capped one.
fn make_board() -> (Box<Board>, StepClock) {
    match BOARD.with(Cell::get) {
        BoardKind::Uncapped => make_uncapped_board(),
        BoardKind::Capped => make_capped_board(),
    }
}

/// The PHY a board boots on (`leviculum-nrf/src/lora.rs`,
/// `RadioConfig::eu_medium`, as `RadioConfig::to_wire` hands it to
/// `running_config`): 869463000 Hz, BW 125000, SF8, CR 4:5, the preamble
/// derived from them.
fn firmware_default_phy() -> RadioConfigWire {
    RadioConfigWire {
        frequency_hz: 869_463_000,
        bandwidth_hz: 125_000,
        sf: 8,
        cr: 5,
        tx_power_dbm: DEFAULT_TX_POWER_DBM,
        preamble_len: derive_preamble_symbols(8, 5, 125_000),
        csma_enabled: true,
        radio_silent: false,
        silence_lease_s: 0,
        st_alock: 0,
        lt_alock: 0,
        lt_alock_present: false,
    }
}

/// The announce-cap bitrate the firmware registers for its LoRa interface
/// at the default PHY, through the step it takes
/// (`leviculum-nrf/src/lora.rs`, `AnnounceCap::sync`:
/// `self.tracker.sync_phy(&phy)`, i.e. `AnnounceCapBitrate::sync_phy` and
/// `announce_cap_bitrate_bps` in `leviculum-core/src/rnode.rs`).
fn firmware_lora_bitrate() -> u32 {
    AnnounceCapBitrate::new()
        .sync_phy(&firmware_default_phy())
        .expect("premise: the default PHY registers a cap")
}

/// The board as the firmware configures it (`leviculum-nrf/src/node_loop.rs`,
/// the builder and the interface setup, the first pass of its loop's
/// mirrors, and `AnnounceCap::sync` in `leviculum-nrf/src/lora.rs` once the
/// chip is configured). Each call names the firmware line it mirrors. The
/// source-invariant test `board_instrument_mirrors_firmware`
/// (`leviculum-std/tests`) checks that every `node.register_*` and
/// `node.set_interface_*` call of each nRF board's firmware (`node_loop.rs`
/// for rak4631 and t114, `solarnode.rs`, `t1000e.rs`, each with `lora.rs`
/// and `iface_bytes.rs`) is made here equally often, unless it is excused
/// with its reason; a call made here more often than in the firmware is
/// reported as well. It does not compare the builder chain or arguments.
fn make_capped_board() -> (Box<Board>, StepClock) {
    let clock = StepClock(Rc::new(Cell::new(START_MS)));
    // node_loop.rs: the builder. `max_links` is left at the core's default:
    // the firmware derives it from the board's own `NodeCore` size
    // (`heap_census::max_endpoint_links`), which the host does not have,
    // and no row of this file opens more than one link.
    let mut node = NodeCoreBuilder::new()
        .enable_transport(true)
        .max_incoming_resource_size(leviculum_heap_budget::MAX_INCOMING_RESOURCE_BYTES)
        .max_incoming_resources_per_link(leviculum_heap_budget::BOARD_INCOMING_RESOURCES_PER_LINK)
        .max_queued_announces(8)
        .max_held_announces(leviculum_heap_budget::BOARD_MAX_HELD_ANNOUNCES)
        .max_random_blobs(8)
        .respond_to_probes(true)
        .build_boxed(OsRng, clock.clone(), EmbeddedStorage::new());
    // node_loop.rs: "Register all three interfaces".
    node.set_interface_name(SERIAL, "serial".into());
    node.set_interface_hw_mtu(SERIAL, 564);
    node.set_interface_mode(SERIAL, InterfaceMode::Gateway);
    node.set_interface_name(LORA, "lora_sx1262".into());
    node.set_interface_hw_mtu(LORA, 508);
    node.set_interface_mode(LORA, InterfaceMode::Gateway);
    node.set_interface_name(BLE, "ble_nrf".into());
    node.set_interface_hw_mtu(BLE, 564);
    node.set_interface_mode(BLE, InterfaceMode::Gateway);
    node.set_interface_link_sparing(BLE, true);
    // node_loop.rs: `iface_bytes::apply_board_ingress_control`.
    for (iface, enabled) in leviculum_heap_budget::BOARD_INGRESS_CONTROL
        .iter()
        .enumerate()
    {
        node.set_interface_ingress_control(iface, *enabled);
    }
    // node_loop.rs, the loop's mirrors: every interface online, BLE with a
    // peer (the board every row's BLE peers stand on).
    node.set_interface_online(SERIAL, true);
    node.set_interface_online(LORA, true);
    node.set_interface_online(BLE, true);
    node.set_interface_peer_count(BLE, 1);
    // lora.rs, `AnnounceCap::sync`: the duty hold is mirrored only on a
    // change and starts off, so the first pass sets nothing; then the cap.
    node.register_interface_bitrate(LORA, firmware_lora_bitrate());
    (node, clock)
}

/// The board before its radio is configured: transport on,
/// `EmbeddedStorage`, serial, LoRa and BLE named as the firmware names
/// them, and nothing else registered.
fn make_uncapped_board() -> (Box<Board>, StepClock) {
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
    /// Relayed announces the call put on the LoRa interface alone (the
    /// capped branch's send, LV-1006 order A2).
    lora_sends: usize,
    /// Every event of the call's output.
    events: usize,
    /// The variant name of each event of the call's output, in emission
    /// order (LV-1006 order A4: events per unit, by variant).
    variants: Vec<&'static str>,
}

/// Run one call of a sequence inside the window: its peak is taken from
/// the live bytes at its entry, while blocks of earlier calls stay counted,
/// so `live()` after the sequence is what the whole sequence retained.
fn seq_call(call: impl FnOnce() -> TickOutput) -> SeqCall {
    // Under a census (LV-1006 order A3) the call's own ops are kept: what
    // the trace and the origins hold so far is taken away first, and the
    // blocks live at entry are copied, all outside the window.
    whole_mark(Mark::CallStart);
    let recording = CENSUS.with(|c| c.borrow().is_some());
    let entry_blocks = if recording {
        drop(take_trace());
        drop(take_sites());
        live_blocks()
    } else {
        HashMap::new()
    };
    let entry = live();
    PEAK.store(entry, Ordering::Relaxed);
    let out = armed(call);
    whole_mark(Mark::CallEnd);
    let peak_minus_entry = peak().saturating_sub(entry);
    if recording {
        let record = CallRecord {
            entry_blocks,
            trace: take_trace(),
            sites: take_sites(),
            peak: peak_minus_entry,
            actions: (out.actions.as_ptr() as usize, out.actions.capacity()),
            events: (out.events.as_ptr() as usize, out.events.capacity()),
        };
        CENSUS.with(|c| {
            if let Some(calls) = c.borrow_mut().as_mut() {
                calls.push(record);
            }
        });
    }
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
    let lora_sends = out
        .events
        .iter()
        .filter(|e| {
            matches!(
                e,
                NodeEvent::AnnounceTransmitted {
                    interface_out: Some(LORA),
                    occasion: AnnounceTxOccasion::Transit,
                    ..
                }
            )
        })
        .count();
    let events = out.events.len();
    let variants: Vec<&'static str> = out.events.iter().map(NodeEvent::variant_name).collect();
    drop(out);
    SeqCall {
        peak: peak_minus_entry,
        reoffered,
        sends_to_p2,
        lost,
        other_announces: others.len(),
        others,
        links_closed,
        lora_sends,
        events,
        variants,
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

/// Audit 2423, condition 2 (both auditors): six relayed announces arrive,
/// and one `handle_timeout` runs once their relay ladders are due, with
/// P1's `PathLost` reports owed (`Owed::Losses`) or those and P2's re-offer
/// (`Owed::LossesAndReoffer`). Asserted: reports are still owed when the
/// tick begins (that a re-offer is still owed then is not checked); the
/// tick emits at least five relay announces, as many as the same tick with
/// nothing owed; it raises the live heap by no more than
/// `CALL_TRANSIENT_BYTES` or that control tick, whichever is larger, and
/// every later call by no more than `CALL_TRANSIENT_BYTES`; every
/// `PathLost` of the paths via P1 goes out exactly once; no re-offer
/// reaches P2 twice. That every re-offer reaches P2 is not asserted here
/// (`owed_reoffer_and_owed_losses_share_one_call_bound` asserts it).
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

// ---------------------------------------------------------------------------
// LV-1006 order A: every source of a poll against the per-call bound
// ---------------------------------------------------------------------------
//
// The sources one `handle_timeout` can pay (`NodeCore::handle_timeout` ->
// `Transport::poll`, then the node-side checks), and the rows below that
// set each of them due, alone and beside the others:
//
//  * owed re-offers and owed `PathLost` reports (`drive_owed_work`):
//    `owed_4_8`, and beside every row marked "owed";
//  * relay rebroadcasts (`check_announce_rebroadcasts`, no per-call bound):
//    `rebroadcast_k6`, `rebroadcast_k16`, `owed_beside_k6`;
//  * a held announce released (`process_held_announces`, after the owed
//    work): `held_release_owed`, audit 2509's own test;
//  * a node-side event (a link's last establishment timeout,
//    `check_timeouts`): `node_event_owed_4_4`;
//  * path expiry (`expire_paths`, no per-call bound): `expiry_32`,
//    `expiry_beside_owed`, `expiry_4_beside_owed`;
//  * four sources due at once, path expiries, relay rebroadcasts, owed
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
// Four tests judge their rows against one register,
// `board_call_transient_register.txt`, each on the ids it claims: the heap
// table (`heap_of_one_tick_per_mixture_of_due_sources`), the progress test
// (`every_source_drains_and_progresses_when_everything_is_due`),
// `a_capped_lora_board_keeps_the_rebroadcast_budget` and the warm-state
// test (`warm_state_of_the_capped_rows`). A row fails, the register lists it,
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
    /// The row's register id; on the capped board it ends in `:capped`.
    id: String,
    /// The measured tick and the calls after it until nothing was due.
    load: Load,
    /// For a mixed row: the same sequence without the owed work.
    control: Option<Load>,
    /// A row that also judges events: the most events one call of the
    /// sequence may emit (the auditors' row of audit 2516 alone).
    events_bound: Option<usize>,
}

impl TableRow {
    /// A pure row is judged against the bound alone; a mixed row, as audit
    /// 2509 condition 1 demands, against the same sequence without the owed
    /// work: `owed.peak <= max(control.peak, CALL_TRANSIENT_BYTES)`, each
    /// peak the largest call until nothing was due.
    fn fails(&self) -> bool {
        self.load.peak > self.control.map_or(0, |c| c.peak).max(CALL_TRANSIENT_BYTES)
            || self.events_bound.is_some_and(|b| self.load.events > b)
    }

    fn line(&self) -> String {
        let Load {
            peak,
            calls,
            events,
        } = self.load;
        match self.control {
            Some(c) => format!(
                "{} peak={peak} calls={calls} events={events} control={} control_calls={} \
                 control_events={}",
                self.id, c.peak, c.calls, c.events
            ),
            None => format!("{} peak={peak} calls={calls} events={events}", self.id),
        }
    }

    /// The row as measured on `kind`: its id carries the board's suffix.
    fn on(mut self, kind: BoardKind) -> Self {
        self.id.push_str(kind.suffix());
        self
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
    /// The most events one of those calls emitted.
    events: usize,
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
            events: self.calls.iter().map(|c| c.events).max().unwrap_or(0),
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
        id: "owed_4_8".into(),
        load,
        control: None,
        events_bound: None,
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
        id: id.into(),
        load,
        control: None,
        events_bound: None,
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
        // The room the rebroadcasts' events leave the owed work under
        // `OWED_CALL_EVENTS`: on the uncapped board the six rebroadcasts
        // take six events (one each) and leave a room of two; on the capped
        // one they take it all (one event per sending interface, LV-1006
        // order A2), and the row measures owed work deferred, not paid.
        let paid_owed = tick.reoffered.len() + tick.lost.len();
        let room = OWED_CALL_EVENTS.saturating_sub(tick.events - paid_owed);
        if !owed {
            assert!(
                paid_owed == 0,
                "premise owed_beside_k6: the control's tick paid owed work"
            );
        } else if BOARD.with(Cell::get) == BoardKind::Uncapped {
            // Selected by the board, not by the measured room (audit 2526
            // finding 6): should the uncapped rebroadcasts come to take
            // more events, this premise turns red instead of switching off.
            assert!(
                !tick.reoffered.is_empty() && !tick.lost.is_empty(),
                "premise owed_beside_k6: the tick paid {} owed re-offers and {} owed losses, \
                 not at least one of each",
                tick.reoffered.len(),
                tick.lost.len()
            );
        } else {
            assert!(
                paid_owed <= room,
                "premise owed_beside_k6: the tick paid {paid_owed} owed events in a room of {room}"
            );
        }
        println!("CALL_TRANSIENT row=owed_beside_k6 owed={owed} room_for_owed={room}");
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
        id: "owed_beside_k6".into(),
        load: owed.load(),
        control: Some(control.load()),
        events_bound: None,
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
            events: after.iter().map(|c| c.events).fold(tick.events, usize::max),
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
        id: "held_release_owed".into(),
        load: owed,
        control: Some(control),
        events_bound: None,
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
        id: "node_event_owed_4_4".into(),
        load: owed.load(),
        control: Some(control.load()),
        events_bound: None,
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
        id: "expiry_32".into(),
        load,
        control: None,
        events_bound: None,
    }
}

/// Rows `expiry_beside_owed` (`n` = 16) and `expiry_4_beside_owed`
/// (`n` = 4): P1 is lost just before the first path would expire, and the
/// tick in which the `n` earliest serial paths expire still owes its
/// reports. The control paid them before the paths expired.
///
/// The tick pays as many owed `PathLost` reports as the expiries leave
/// room for under `OWED_CALL_EVENTS`; the row asserts that count apart from
/// the expiries. For `expiry_beside_owed` it is 0 today: the 16 expiries
/// take all the room, so that row measures owed work deferred, not paid.
/// `expiry_4_beside_owed` leaves the room of four, so expiries and owed
/// losses both fire in its tick.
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
        assert_eq!(
            owed_paid,
            owed_losses.min(OWED_CALL_EVENTS.saturating_sub(expired)),
            "{id} owed={owed}: the tick pays the owed reports its {expired} expiries leave \
             room for"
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
        id: id.into(),
        load: owed.load(),
        control: Some(control.load()),
        events_bound: None,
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
        events: e.calls.iter().map(|c| c.events).max().unwrap_or(0),
    };
    println!(
        "CALL_TRANSIENT row=everything peak={} calls={} tick_peak={} events={}",
        load.peak, load.calls, e.calls[0].peak, e.calls[0].events
    );
    TableRow {
        id: "everything".into(),
        load,
        control: None,
        events_bound: None,
    }
}

/// Row `a_capped_lora_board_keeps_the_rebroadcast_budget`: audit 2516's own
/// test (its "Tests to run", the board of `make_board` with a LoRa cap of
/// 1000 bps registered by hand), setup and premises word for word; its
/// final assert, events and bytes of one call, is the row's criterion, over
/// the tick and the calls after it until nothing is due. Measured on the
/// uncapped board, as the audit wrote it: its own cap is the only one.
fn row_audit_capped_lora_board() -> TableRow {
    let (mut node, clock) = on_board(BoardKind::Uncapped, make_board);
    node.register_interface_bitrate(LORA, 1_000);
    let fed = feed_at_one_instant(&mut node, &clock, 16);
    clock.advance(PATHFINDER_RW_MS);
    assert_rebroadcasts_due("capped board", &node, &clock, &fed);
    tracker_reset();
    let tick = seq_call(|| node.handle_timeout());
    println!(
        "CAPPED_BOARD peak={} events={} rebroadcast_events={}",
        tick.peak,
        tick.events,
        rebroadcast_of(&tick, &fed)
    );
    assert!(
        rebroadcast_of(&tick, &fed) > 0,
        "premise: the tick paid no rebroadcast"
    );
    let mut calls = vec![tick];
    due_ticks(&mut node, &clock, &mut calls);
    let run = Drained { calls };
    let load = run.load();
    println!(
        "CALL_TRANSIENT row=a_capped_lora_board_keeps_the_rebroadcast_budget bitrate_bps=1000 \
         peak={} calls={} events={}",
        load.peak, load.calls, load.events
    );
    TableRow {
        id: AUDIT_2516_ID.into(),
        load,
        control: None,
        events_bound: Some(OWED_CALL_EVENTS),
    }
}

/// The rows of the heap table measured on the board [`make_board`] builds.
fn table_rows() -> Vec<TableRow> {
    vec![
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
    ]
}

/// LV-1006 order A, the heap table: for each mixture of due sources, the
/// heap rise of the measured `handle_timeout` and of every call after it
/// until nothing is due, judged by the largest of them. What each row
/// asserts besides its figures:
///
///  * `owed_4_8`: the owed work asks for a call at once, both owed sources
///    pay in the first due tick after the peer-up and the loss, and no call
///    emits a relay announce; every `PathLost` exactly once, no re-offer
///    twice.
///  * `rebroadcast_k6`, `rebroadcast_k16`: the fed rebroadcasts are due at
///    the tick, it pays at least one, no owed source fires, and every fed
///    rebroadcast goes out.
///  * `owed_beside_k6`: the debts are owed at the tick's entry (nothing in
///    the control), the tick pays at least one relay rebroadcast and, on
///    the uncapped board, at least one owed re-offer and one owed loss (on
///    the capped board no more owed events than the room left); every fed
///    rebroadcast goes out, every `PathLost` exactly once, every owed
///    re-offer reaches P2 and none twice.
///  * `held_release_owed`: the tick releases one held announce and every
///    loss is reported exactly once; that the tick pays owed work is not
///    asserted.
///  * `node_event_owed_4_4`: the debts are owed at the tick's entry, the
///    pending link times out in the tick and the tick pays at least one
///    owed re-offer and one owed loss (none in the control); every
///    `PathLost` exactly once, every owed re-offer reaches P2 and none
///    twice.
///  * `expiry_32`, `expiry_beside_owed`, `expiry_4_beside_owed`: the paths
///    are due to expire and the tick expires at least one; every expected
///    `PathLost` exactly once; the mixed rows also that the tick pays the
///    owed reports its expiries leave room for, and with fewer expiries
///    than `OWED_CALL_EVENTS` at least one.
///  * `everything`: only the premises of its setup
///    ([`everything_due_at_once`]); what the sources pay is judged by the
///    progress test.
///
/// Rows without a control (`owed_4_8`, the rebroadcast rows, `expiry_32`,
/// `everything`) are judged against `CALL_TRANSIENT_BYTES`, rows with one
/// against the larger of that and the same sequence without the owed work;
/// the failing rows must be exactly the register's. Every row runs on both boards (LV-1006 order A2), the
/// capped board's ids ending in `:capped`. The auditors' row of audit 2516
/// is a test of its own, [`a_capped_lora_board_keeps_the_rebroadcast_budget`].
#[test]
fn heap_of_one_tick_per_mixture_of_due_sources() {
    let _instrument = take_instrument();
    println!(
        "BOARD capped bitrate_bps={} (announce_cap_bitrate_bps at the default PHY)",
        firmware_lora_bitrate()
    );
    let mut rows = Vec::new();
    for kind in BOARDS {
        println!("ROWS_ON board={}", kind.name());
        rows.extend(on_board(kind, table_rows).into_iter().map(|r| r.on(kind)));
    }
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
    let ids: Vec<&str> = rows.iter().map(|r| r.id.as_str()).collect();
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

/// A register id of the heap table (every id neither the progress test,
/// audit 2516's test nor the warm-state test claims).
fn is_table_row(id: &str) -> bool {
    !is_progress_row(id) && !is_audit_2516_row(id) && !is_warm_row(id)
}

/// The register id of audit 2516's own test.
const AUDIT_2516_ID: &str = "a_capped_lora_board_keeps_the_rebroadcast_budget";

/// The register id of [`a_capped_lora_board_keeps_the_rebroadcast_budget`].
fn is_audit_2516_row(id: &str) -> bool {
    id == AUDIT_2516_ID
}

/// Audit 2516's own test ("Tests to run",
/// `a_capped_lora_board_keeps_the_rebroadcast_budget`), as a test of its
/// own: the row [`row_audit_capped_lora_board`] carries its setup and
/// premises word for word and judges its final assert (events at most
/// `OWED_CALL_EVENTS`, peak at most `CALL_TRANSIENT_BYTES`) over the tick
/// and the calls after it until nothing is due. It fails today, so it is
/// green exactly while the register lists it, and turns red when it heals
/// without its line being removed.
#[test]
fn a_capped_lora_board_keeps_the_rebroadcast_budget() {
    let _instrument = take_instrument();
    let row = row_audit_capped_lora_board();
    println!(
        "CALL_TRANSIENT_TABLE {} bound={CALL_TRANSIENT_BYTES} events_bound={OWED_CALL_EVENTS} \
         fails={}",
        row.line(),
        row.fails()
    );
    assert_eq!(row.id, AUDIT_2516_ID, "the row carries the test's id");
    let failing: Vec<String> = if row.fails() {
        vec![row.line()]
    } else {
        Vec::new()
    };
    assert_matches_register("audit 2516's test", is_audit_2516_row, &failing);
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
/// Not 32 expiries: the board's path table holds 32 paths, and P2's owed
/// re-offers offer only paths that stand, their announce cached. With all
/// 32 paths expiring in the tick, no path stands for P2's re-offers, so
/// the mixture could not owe them; 32 expiries beside the rebroadcasts and
/// the owed losses alone can be set up. This helper keeps the re-offers and
/// so splits the table: 16 paths via P1 (lost, owed), 15 via serial plus
/// the relearned one (expiring), 16 fresh (rebroadcast). The mixture with
/// 32 expiries, `everything_expiry_32`, is a row without a helper.
fn everything_due_at_once() -> Everything {
    let (mut node, clock) = make_board();
    everything_on(&mut node, &clock)
}

/// [`everything_due_at_once`] on a node of the caller's, its path table
/// empty and P1 and P2 down: the warm state of LV-1006 order A3 runs it a
/// second time in the same node.
fn everything_on(node: &mut Board, clock: &StepClock) -> Everything {
    let mut p1_dests = Vec::new();
    for i in 0..PATH_CAP - 1 {
        let mut dest = fresh_destination();
        let raw = relayed_announce_of(&mut dest, clock.now_ms());
        if i % 2 == 0 {
            whole_armed(|| drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw)));
            p1_dests.push(dest);
        } else {
            whole_armed(|| drop(node.handle_packet(InterfaceId(SERIAL), &raw)));
        }
        clock.advance(500);
    }
    whole_armed(|| drain_ladders(node, clock));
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

    sequence_reset();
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
    let rebroadcast = whole_armed(|| feed_at_one_instant(node, clock, 16));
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
    clock_to(clock, tick_at);

    let lost_before: Vec<Hash> = before.iter().flat_map(|c| c.lost.clone()).collect();
    let mut every_loss = via_p1.clone();
    every_loss.extend(serial.iter().copied());
    sequence_reset();
    let mut calls = vec![seq_call(|| node.handle_timeout())];
    due_ticks(node, clock, &mut calls);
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
/// is a hard premise and panics instead. Runs on both boards (LV-1006
/// order A2); a failing line of the capped board carries `:capped` on its
/// id.
#[test]
fn every_source_drains_and_progresses_when_everything_is_due() {
    let _instrument = take_instrument();
    let mut failing = Vec::new();
    for kind in BOARDS {
        println!("PROGRESS board={}", kind.name());
        failing.extend(
            on_board(kind, progress_failing)
                .into_iter()
                .map(|line| tagged(&line, kind)),
        );
    }
    assert_matches_register("the progress test", is_progress_row, &failing);
}

/// A failing register line with the board's suffix on its id.
fn tagged(line: &str, kind: BoardKind) -> String {
    match line.split_once(' ') {
        Some((id, rest)) => format!("{id}{} {rest}", kind.suffix()),
        None => format!("{line}{}", kind.suffix()),
    }
}

/// The progress test on the board [`make_board`] builds: its failing
/// register lines.
fn progress_failing() -> Vec<String> {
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
    failing
}

/// Rounds of the steady relay stream in [`stream_beside_owed_work`].
const STREAM_ROUNDS: usize = 4;
/// Relay rebroadcasts due in every call of the stream: half the shared
/// budget, so on the uncapped board the owed work has a room of four in each
/// call (the capped board's rebroadcasts take it all).
const STREAM_PER_CALL: usize = OWED_CALL_EVENTS / 2;

/// The second row of the progress test, `stream`: the owed debts beside a
/// steady relay stream, `STREAM_PER_CALL` rebroadcasts due in every call
/// of a driver that ticks every `PATHFINDER_RW_MS`. On the uncapped board
/// every call then leaves the owed work a room of four, the case in which
/// one debt can take all of it (audit 2509 finding 2: "everything due at
/// once" leaves the owed work a room of 0 and then of 8, where no split
/// decides anything); on the capped board the stream's rebroadcasts leave
/// it a room of zero. The 16 paths via P1 are learned first, so the 16
/// cached announces P2 is offered are the serial ones. The row checks (d),
/// the progress window, for P1's owed `PathLost` reports and, since order
/// 2531, for P2's owed re-offers on both boards, the capped one included;
/// on the uncapped board a premise also asserts that a re-offer is paid in
/// each call of the first window. A re-offer counts as owed only while its
/// announce is still cached: the fed announces evict cached ones, and the
/// owed drive skips an evicted destination uncounted, so part of P2's
/// re-offer is skipped rather than paid, and the row does not judge that
/// (LV-1554). Returns its failing register lines.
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
    let reoffered_before: Vec<Hash> = before.iter().flat_map(|c| c.reoffered.clone()).collect();
    let mut calls: Vec<SeqCall> = Vec::new();
    let mut fed_all = Vec::new();
    // P2's re-offers still owed at each call's entry: the serial announces
    // still cached that neither the peer-up call nor an earlier stream call
    // re-offered (P1's paths are gone, and the owed drive skips what the
    // fed announces evicted from the cache).
    let mut reoffers_owed_at_entry: Vec<usize> = Vec::new();
    for round in 0..STREAM_ROUNDS {
        let fed = feed_at_one_instant(&mut node, &clock, STREAM_PER_CALL);
        clock.advance(PATHFINDER_RW_MS);
        let row = format!("stream round {round}");
        assert_rebroadcasts_due(&row, &node, &clock, &fed);
        let reoffered: Vec<Hash> = calls.iter().flat_map(|c| c.reoffered.clone()).collect();
        let owed = node
            .announce_cache_entries()
            .iter()
            .filter(|e| {
                !via_p1.contains(&e.hash)
                    && !fed_all.contains(&e.hash)
                    && !fed.contains(&e.hash)
                    && !reoffered_before.contains(&e.hash)
                    && !reoffered.contains(&e.hash)
            })
            .count();
        reoffers_owed_at_entry.push(owed);
        let tick = seq_call(|| node.handle_timeout());
        assert!(
            rebroadcast_of(&tick, &fed) > 0,
            "premise {row}: the call paid no relay rebroadcast"
        );
        fed_all.extend(fed);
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
             losses_owed_at_entry={} reoffers_owed_at_entry={}",
            c.peak,
            c.other_announces,
            c.reoffered.len(),
            c.lost.len(),
            losses_owed_after(i),
            reoffers_owed_at_entry[i]
        );
    }
    // The room the stream's rebroadcasts leave the owed work, printed for
    // both boards: four on the uncapped board, none on the capped one (one
    // event per sending interface, LV-1006 order A2).
    let room_of =
        |c: &SeqCall| OWED_CALL_EVENTS.saturating_sub(c.events - c.reoffered.len() - c.lost.len());
    let first_window_rooms: Vec<usize> = calls[..PROGRESS_WINDOW].iter().map(room_of).collect();
    println!("PROGRESS_STREAM first_window_room_for_owed={first_window_rooms:?}");
    // The uncapped board's premise, selected by the board and not by the
    // measured room (audit 2526 finding 6): there P2's re-offer is paid in
    // each call of the first window. On the capped board the progress
    // window below judges it.
    if BOARD.with(Cell::get) == BoardKind::Uncapped {
        assert!(
            calls[..PROGRESS_WINDOW]
                .iter()
                .all(|c| !c.reoffered.is_empty()),
            "premise: P2's re-offer was still owed in each call of the first window"
        );
    }
    // On both boards both debts were owed when the stream began.
    assert!(
        losses_owed_after(0) > 0,
        "premise: P1's reports were owed when the stream began"
    );
    assert!(
        reoffers_owed_at_entry[0] > 0,
        "premise: P2's re-offer was owed when the stream began"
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
    // P2's re-offer, by the same window (audit 2526 finding 5): while a
    // re-offer is owed at a call's entry, that call or the next
    // `PROGRESS_WINDOW - 1` pay at least one.
    let starved = (0..calls.len()).find(|&i| {
        let end = (i + PROGRESS_WINDOW).min(calls.len());
        reoffers_owed_at_entry[i] > 0 && calls[i..end].iter().all(|c| c.reoffered.is_empty())
    });
    if let Some(i) = starved {
        failing.push(format!(
            "progress_d_stream:owed_reoffers window={PROGRESS_WINDOW} from_call={i}"
        ));
    }
    failing
}

// ---------------------------------------------------------------------------
// LV-1006 order A2: the cost of one unit of each drawing source
// ---------------------------------------------------------------------------

/// A drawing source of the per-call cut, and for a relay rebroadcast on the
/// capped board whether LoRa sends it in the call or holds it.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Unit {
    /// A relay rebroadcast that is due with nothing on LoRa's cap before
    /// it: on the capped board the first one of the call goes on LoRa.
    RebroadcastFresh,
    /// A relay rebroadcast due while LoRa's holdoff runs: the capped board
    /// holds it on LoRa and only serial and BLE send it.
    RebroadcastHeld,
    /// A path that expires in the call.
    Expiry,
    /// An owed `PathLost` report of a lost peer, paid in the call.
    OwedLoss,
    /// An owed re-offer to a peer that came up, paid in the call.
    OwedReoffer,
}

/// The measured call that pays `k` units of `unit` on the board
/// [`make_board`] builds, after the units' premise is asserted. Returns the
/// call and how many units it paid.
fn unit_tick(unit: Unit, k: usize) -> (SeqCall, usize) {
    let (mut node, clock) = match unit {
        Unit::Expiry => full_board(None),
        _ => make_board(),
    };
    match unit {
        Unit::RebroadcastFresh | Unit::RebroadcastHeld => {
            // What waits in LoRa's cap queue before the measured announces
            // come, read on an identically primed node (reading it on the
            // measured node would empty the queue it measures).
            let queued_before = if unit == Unit::RebroadcastHeld {
                prime_lora_holdoff(&mut node, &clock);
                let (mut twin, twin_clock) = make_board();
                prime_lora_holdoff(&mut twin, &twin_clock);
                Some(twin.drop_announce_queues())
            } else {
                None
            };
            let fed = feed_at_one_instant(&mut node, &clock, k);
            clock.advance(PATHFINDER_RW_MS);
            assert_rebroadcasts_due("unit cost", &node, &clock, &fed);
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            let paid = fed.iter().filter(|h| tick.others.contains(h)).count();
            if let Some(before) = queued_before {
                // Every unit held, none dropped: LoRa's queue of
                // `max_queued_announces(8)` grew by exactly k. An announce
                // that arrives at a full queue is dropped, which
                // `lora_sends == 0` alone does not tell apart (audit 2526
                // finding 1).
                let after = node.drop_announce_queues();
                println!("UNIT_HELD k={k} queued_before={before} queued_after={after}");
                assert_eq!(
                    after.saturating_sub(before),
                    k,
                    "premise k={k}: LoRa held {} of {k} units (queued {before} before, \
                     {after} after), the rest were dropped",
                    after.saturating_sub(before)
                );
            }
            (tick, paid)
        }
        Unit::Expiry => {
            let mut expiries: Vec<u64> = node
                .path_table_entries()
                .iter()
                .map(|e| e.expires_ms)
                .collect();
            expiries.sort();
            clock_to(&clock, expiries[k - 1] + 1);
            assert!(
                expiries[k] >= clock.now_ms(),
                "premise: only the {k} earliest paths expire"
            );
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            let paid = tick.lost.len();
            (tick, paid)
        }
        Unit::OwedLoss => {
            // PATH_LOST_CHUNK paths are reported by the peer-lost call, `k`
            // stay owed to the next.
            for _ in 0..PATH_LOST_CHUNK + k {
                let raw = relayed_announce(clock.now_ms());
                drop(node.handle_packet_from_peer(InterfaceId(BLE), P1, &raw));
                clock.advance(500);
            }
            drain_ladders(&mut node, &clock);
            drop(node.handle_interface_peer_lost(InterfaceId(BLE), P1));
            assert!(
                node.next_deadline().is_some_and(|d| d <= clock.now_ms()),
                "premise: the owed reports ask for a call at once"
            );
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            let paid = tick.lost.len();
            (tick, paid)
        }
        Unit::OwedReoffer => {
            // REOFFER_CHUNK cached announces go to P2 in the peer-up call,
            // `k` stay owed to the next.
            for _ in 0..REOFFER_CHUNK + k {
                let raw = relayed_announce(clock.now_ms());
                drop(node.handle_packet(InterfaceId(SERIAL), &raw));
                clock.advance(500);
            }
            drain_ladders(&mut node, &clock);
            drop(node.handle_interface_peer_up(InterfaceId(BLE), P2));
            assert!(
                node.next_deadline().is_some_and(|d| d <= clock.now_ms()),
                "premise: the owed re-offer asks for a call at once"
            );
            tracker_reset();
            let tick = seq_call(|| node.handle_timeout());
            let paid = tick.reoffered.len();
            (tick, paid)
        }
    }
}

/// The two sizes a relay rebroadcast is measured at on the capped board
/// (audit 2526 findings 1 and 2): at most seven units fit beside the
/// primer's retry in LoRa's queue of eight, and at 6 and 7 the four calls
/// (13 and 15 events free, 12 and 14 held) need the same event-list
/// capacity, so the slope is not a doubling of that list.
const CAPPED_REBROADCAST_SIZES: (usize, usize) = (6, 7);

/// The two sizes each unit is measured at on the board [`make_board`]
/// builds; the slope between them is the cost of one unit, the call's
/// fixed cost cancelled.
fn unit_sizes(unit: Unit) -> (usize, usize) {
    match unit {
        Unit::OwedReoffer => (REOFFER_CHUNK / 2, REOFFER_CHUNK),
        Unit::RebroadcastFresh | Unit::RebroadcastHeld
            if BOARD.with(Cell::get) == BoardKind::Capped =>
        {
            CAPPED_REBROADCAST_SIZES
        }
        _ => (OWED_CALL_EVENTS / 2, OWED_CALL_EVENTS),
    }
}

/// The capacity a `Vec` of `events` events grows to by pushing, from its
/// first allocation of four: the event list a call needs.
fn event_list_capacity(events: usize) -> usize {
    events.next_power_of_two().max(4)
}

/// Prime LoRa's holdoff on the capped board: a primer takes LoRa's cap,
/// its ladder retires before the measured announces come, well inside the
/// holdoff. Its retry, about one ladder step after the first firing, then
/// waits in LoRa's cap queue (audit 2526 finding 1), so one slot of the
/// queue's eight is taken when the measured announces come.
fn prime_lora_holdoff(node: &mut Board, clock: &StepClock) {
    let primer = feed_at_one_instant(node, clock, 1);
    clock.advance(PATHFINDER_RW_MS);
    drop(node.handle_timeout());
    for _ in 0..40 {
        if !node
            .announce_table_entries()
            .iter()
            .any(|e| e.hash == primer[0])
        {
            break;
        }
        clock.advance(PATHFINDER_RW_MS);
        drop(node.handle_timeout());
    }
    assert!(
        !node
            .announce_table_entries()
            .iter()
            .any(|e| e.hash == primer[0]),
        "premise: the primer's ladder retired"
    );
}

/// Bytes and events of one unit: the slope between the two sizes.
struct Slope {
    bytes: f64,
    events: f64,
}

/// Measure `unit` at its two sizes on the board [`make_board`] builds and
/// return the slope and both calls.
fn unit_slope(unit: Unit) -> (Slope, [(usize, SeqCall); 2]) {
    let (a, b) = unit_sizes(unit);
    let (call_a, paid_a) = unit_tick(unit, a);
    let (call_b, paid_b) = unit_tick(unit, b);
    assert_eq!(
        (paid_a, paid_b),
        (a, b),
        "premise {unit:?}: the call paid {a} and {b} units"
    );
    let n = (b - a) as f64;
    let slope = Slope {
        bytes: (call_b.peak as f64 - call_a.peak as f64) / n,
        events: (call_b.events as f64 - call_a.events as f64) / n,
    };
    for (k, c) in [(a, &call_a), (b, &call_b)] {
        println!(
            "UNIT_CALL board={} unit={unit:?} k={k} peak={} events={} lora_sends={}",
            BOARD.with(Cell::get).name(),
            c.peak,
            c.events,
            c.lora_sends
        );
    }
    (slope, [(a, call_a), (b, call_b)])
}

fn print_unit_cost(board: &str, source: &str, case: &str, bytes: f64, events: f64) {
    println!(
        "UNIT_COST board={board} source={source} case={case} bytes_per_unit={bytes:.0} \
         events_per_unit={events:.1}"
    );
}

/// LV-1006 order A2, a measurement: what one unit of each drawing source of
/// the per-call cut costs in bytes and events, on both boards, as the slope
/// between two sizes. On the capped board a relay rebroadcast has two
/// cases: LoRa sends it in the call (the first of a call with LoRa's cap
/// free), or LoRa holds it in its cap queue and only serial and BLE send.
///
/// - `holds` is the slope between 6 and 7 units, each call made while a
///   primer's holdoff runs on LoRa. The primer's retry already waits in
///   LoRa's cap queue of `max_queued_announces(8)`, so at most seven units
///   fit beside it; an announce that arrives at a full queue of 8 is
///   dropped, not held, and `lora_sends == 0` alone would not tell the two
///   apart. The premise is that the queue grew by exactly k, read on an
///   identically primed twin before and on the measured node after.
/// - `sends` is what a call with LoRa's cap free costs beyond the held call
///   of the same size, plus one held unit, at 6 and at 7 units; both
///   estimates are printed (`UNIT_SENDS`), the dearer is the `UNIT_COST`
///   line.
/// - At 6 and 7 the four calls emit 13 and 15 (free) and 12 and 14 (held)
///   events, all within one event-list capacity of 16, which is asserted:
///   no difference is the list's doubling (audit 2526 finding 2).
/// - Every other source, and the rebroadcast on the uncapped board, is the
///   slope between `OWED_CALL_EVENTS / 2` and `OWED_CALL_EVENTS` units (the
///   owed re-offer: between `REOFFER_CHUNK / 2` and `REOFFER_CHUNK`).
///
/// Green by design: it asserts the premises (each call paid its units, the
/// capped board's LoRa sent once in a free call and never in a held one and
/// held every unit of a held call, one event-list capacity), not a bound.
///
/// The M9 (`leviculum-esp/src/handheld.rs`) registers two interfaces,
/// serial and BLE, and no cap, fewer than the nRF board's three, so no
/// board of its own is measured: the dearest target is the nRF board.
#[test]
fn unit_cost_of_each_source_on_both_boards() {
    let _instrument = take_instrument();
    for kind in BOARDS {
        on_board(kind, || {
            let board = kind.name();
            let (fresh, fresh_calls) = unit_slope(Unit::RebroadcastFresh);
            if kind == BoardKind::Capped {
                let (held, held_calls) = unit_slope(Unit::RebroadcastHeld);
                for ((k, f), (_, h)) in fresh_calls.iter().zip(held_calls.iter()) {
                    assert_eq!(
                        (f.lora_sends, h.lora_sends),
                        (1, 0),
                        "premise k={k}: LoRa sends once in a free call and never in a held one"
                    );
                }
                // All four calls need the same event-list capacity, so no
                // difference below is the list's growth (audit 2526
                // finding 2).
                let capacities: Vec<(usize, usize, usize)> = fresh_calls
                    .iter()
                    .chain(held_calls.iter())
                    .map(|(k, c)| (*k, c.events, event_list_capacity(c.events)))
                    .collect();
                println!("UNIT_EVENT_LISTS board={board} (k, events, capacity)={capacities:?}");
                assert!(
                    capacities.iter().all(|c| c.2 == capacities[0].2),
                    "premise: the free and the held calls need the same event-list \
                     capacity: {capacities:?}"
                );
                // The sending unit at each size, both printed; the dearer
                // one is the UNIT_COST line.
                let sends: Vec<(f64, f64)> = fresh_calls
                    .iter()
                    .zip(held_calls.iter())
                    .map(|((k, f), (_, h))| {
                        let bytes = f.peak as f64 - h.peak as f64 + held.bytes;
                        let events = f.events as f64 - h.events as f64 + held.events;
                        println!(
                            "UNIT_SENDS board={board} k={k} bytes_per_unit={bytes:.0} \
                             events_per_unit={events:.1}"
                        );
                        (bytes, events)
                    })
                    .collect();
                let bytes = sends.iter().map(|s| s.0).fold(f64::MIN, f64::max);
                let events = sends.iter().map(|s| s.1).fold(f64::MIN, f64::max);
                print_unit_cost(board, "rebroadcast", "sends", bytes, events);
                print_unit_cost(board, "rebroadcast", "holds", held.bytes, held.events);
            } else {
                print_unit_cost(board, "rebroadcast", "-", fresh.bytes, fresh.events);
            }
            for (unit, source) in [
                (Unit::Expiry, "path_expiry"),
                (Unit::OwedLoss, "owed_path_lost"),
                (Unit::OwedReoffer, "owed_reoffer"),
            ] {
                let (slope, _) = unit_slope(unit);
                print_unit_cost(board, source, "-", slope.bytes, slope.events);
            }
        });
    }
}

// ---------------------------------------------------------------------------
// LV-1006 order A2: a path response behind a backlog of relay rebroadcasts
// ---------------------------------------------------------------------------

/// Relay rebroadcasts due beside the path response of
/// [`path_response_behind_a_backlog_leaves_in_one_call`].
const BACKLOG: usize = 1000;

/// A host-shaped node: the board's three interfaces on `MemoryStorage`,
/// since a board's announce table holds 16 entries (`EmbeddedStorage`) and
/// a backlog of `BACKLOG` exists only on a host.
type HostNode = NodeCore<OsRng, StepClock, MemoryStorage>;

/// A fresh destination whose hash's first byte is `0xff` or is not, as
/// `last` asks: a backlog of the second kind sorts before one of the first.
fn destination_sorting(last: bool) -> Destination {
    loop {
        let dest = fresh_destination();
        if (dest.hash().as_bytes()[0] == 0xff) == last {
            return dest;
        }
    }
}

/// A relayed announce of `dest` into `node` on the serial port.
fn host_learn(node: &mut HostNode, dest: &mut Destination, now_ms: u64) {
    let raw = relayed_announce_of(dest, now_ms);
    drop(node.handle_packet(InterfaceId(SERIAL), &raw));
}

/// A path request for `dest` as a neighbour sends it (Header 1, PLAIN, to
/// `rnstransport.path.request`, data = destination + requester + tag).
fn path_request_for(dest: &Hash) -> Vec<u8> {
    let path_request = Destination::new(
        None,
        Direction::Out,
        DestinationType::Plain,
        "rnstransport",
        &["path", "request"],
    )
    .expect("path request destination");
    let mut data = Vec::with_capacity(3 * TRUNCATED_HASHBYTES);
    data.extend_from_slice(dest);
    data.extend_from_slice(&[0xbb; TRUNCATED_HASHBYTES]);
    data.extend_from_slice(&[0xa1; TRUNCATED_HASHBYTES]);
    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Plain,
            packet_type: PacketType::Data,
        },
        hops: 0,
        transport_id: None,
        destination_hash: *path_request.hash().as_bytes(),
        context: PacketContext::None,
        data: PacketData::Owned(data),
    };
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).expect("pack path request");
    buf[..len].to_vec()
}

/// LV-1006 order A2, a measurement: `BACKLOG` relay rebroadcasts and one
/// path response are due at once, the response's destination hash sorting
/// after every one of the backlog's, and the calls until the response
/// leaves are counted. Green by design today: every due entry fires in one
/// call, so `calls == 1`. A per-call cut that defers part of the backlog
/// must keep this at a small fixed number; this test only fixes the
/// measurement.
#[test]
fn path_response_behind_a_backlog_leaves_in_one_call() {
    let clock = StepClock(Rc::new(Cell::new(START_MS)));
    let mut node: Box<HostNode> = NodeCoreBuilder::new().enable_transport(true).build_boxed(
        OsRng,
        clock.clone(),
        MemoryStorage::with_defaults(),
    );
    node.set_interface_name(SERIAL, "serial".into());
    node.set_interface_name(LORA, "lora_sx1262".into());
    node.set_interface_name(BLE, "ble_nrf".into());
    node.set_interface_ingress_control(SERIAL, false);
    // The answered destination, learned and its ladder retired.
    let mut target = destination_sorting(true);
    let target_hash = *target.hash().as_bytes();
    host_learn(&mut node, &mut target, clock.now_ms());
    for _ in 0..40 {
        clock.advance(500);
        drop(node.handle_timeout());
    }
    // The backlog, at one instant, then the path request on LoRa.
    let mut backlog = Vec::with_capacity(BACKLOG);
    for _ in 0..BACKLOG {
        let mut dest = destination_sorting(false);
        host_learn(&mut node, &mut dest, clock.now_ms());
        backlog.push(*dest.hash().as_bytes());
    }
    drop(node.handle_packet(InterfaceId(LORA), &path_request_for(&target_hash)));
    clock.advance(PATHFINDER_RW_MS.max(PATH_REQUEST_GRACE_MS) + 1);
    let now = clock.now_ms();
    let table = node.announce_table_entries();
    let due = table
        .iter()
        .filter(|e| backlog.contains(&e.hash) && e.retransmit_at_ms.is_some_and(|at| at <= now))
        .count();
    let response_due = table.iter().any(|e| {
        e.hash == target_hash
            && e.target_interface_index == Some(LORA)
            && e.retransmit_at_ms.is_some_and(|at| at <= now)
    });
    assert!(
        due >= BACKLOG && response_due,
        "premise: {due} of {BACKLOG} rebroadcasts and the path response ({response_due}) are due"
    );
    assert!(
        backlog.iter().all(|h| *h < target_hash),
        "premise: the response's destination sorts last"
    );
    let mut calls = 0;
    let mut left = false;
    while !left && calls < 64 {
        let out = node.handle_timeout();
        calls += 1;
        left = out.events.iter().any(|e| {
            matches!(e, NodeEvent::AnnounceTransmitted {
                destination_hash,
                occasion: AnnounceTxOccasion::PathResponse,
                ..
            } if *destination_hash.as_bytes() == target_hash)
        });
    }
    assert!(left, "the path response never left in {calls} calls");
    println!("PATH_RESPONSE_BEHIND_BACKLOG calls={calls} backlog={due}");
    assert_eq!(calls, 1, "the path response left after {calls} calls");
}

/// The held case of `unit_tick` at k = 7: LoRa's cap queue grows by every
/// one of the k units, so all of them are held and none is dropped. Same
/// setup as `unit_tick`. Seven is what fits: the primer's retry takes one
/// slot of LoRa's queue of `max_queued_announces(8)` (the firmware's
/// figure), which the test asserts as its premise, and an eighth unit
/// would be dropped (order 2531, condition 1: "at most 7 measured units fit
/// beside it"). The test checks that exactly k were held, so it cannot pass
/// with nothing held.
// Until order 2534 this test fed k = OWED_CALL_EVENTS = 8, audit 2526's
// text word for word, and stood as `should_panic` on the eighth unit's
// drop: a test whose name said the opposite of its outcome.
#[test]
fn audit_held_units_are_all_held_by_lora() {
    let _instrument = take_instrument();
    let primed = || {
        let (mut node, clock) = on_board(BoardKind::Capped, make_board);
        let primer = feed_at_one_instant(&mut node, &clock, 1);
        clock.advance(PATHFINDER_RW_MS);
        drop(node.handle_timeout());
        for _ in 0..40 {
            if !node
                .announce_table_entries()
                .iter()
                .any(|e| e.hash == primer[0])
            {
                break;
            }
            clock.advance(PATHFINDER_RW_MS);
            drop(node.handle_timeout());
        }
        (node, clock)
    };
    // What waits on LoRa before the measured announces come.
    let (mut before_node, _) = primed();
    let before = before_node.drop_announce_queues();

    assert_eq!(before, 1, "premise: the primer's retry takes one slot");

    let k = 7;
    let (mut node, clock) = primed();
    let fed = feed_at_one_instant(&mut node, &clock, k);
    clock.advance(PATHFINDER_RW_MS);
    assert_rebroadcasts_due("audit held", &node, &clock, &fed);
    let tick = seq_call(|| node.handle_timeout());
    assert_eq!(tick.lora_sends, 0, "premise: LoRa sends none of them");
    let after = node.drop_announce_queues();
    let held = after - before;
    println!("AUDIT_HELD k={k} queued_before={before} queued_after={after} held={held}");
    assert_eq!(
        held, k,
        "LoRa held {held} of {k} units, the rest were dropped"
    );
}

// ---------------------------------------------------------------------------
// LV-1006 order A3: what forms the peak of a capped row
// ---------------------------------------------------------------------------

/// One call of a sequence as a census keeps it (see [`seq_call`]).
struct CallRecord {
    /// The attributed blocks live when the call was entered: address to size.
    entry_blocks: HashMap<usize, usize>,
    /// The call's own ops, in order.
    trace: Vec<Op>,
    /// The captured origins, keyed by the index of the block's alloc in
    /// `trace`.
    sites: Vec<(usize, Backtrace)>,
    /// The call's peak over its entry, as [`seq_call`] measured it.
    peak: usize,
    /// Address and capacity of the output's action list: the transport's
    /// `pending_actions` buffer, taken whole (`Transport::drain_actions`).
    actions: (usize, usize),
    /// Address and capacity of the output's event list.
    events: (usize, usize),
}

thread_local! {
    /// The calls [`seq_call`] keeps while a census runs on this thread.
    static CENSUS: RefCell<Option<Vec<CallRecord>>> = const { RefCell::new(None) };
}

/// The origin threshold of the census (the order: blocks of 128 B or more
/// get a backtrace, smaller ones are named by size class).
const SITE_THRESHOLD_BYTES: usize = 128;

/// A `size-class` line above this share of a row's peak takes the
/// threshold away for that row: every block's origin is captured.
const SIZE_CLASS_SHARE_LIMIT_PERCENT: usize = 20;

/// The share of a row's peak the listed blocks must explain.
const EXPLAINED_PERCENT: usize = 90;

/// Run `f` with [`seq_call`] keeping every call, origins captured for
/// blocks of `threshold` bytes or more. Census and capture end even if `f`
/// panics.
fn recorded<T>(threshold: usize, f: impl FnOnce() -> T) -> (T, Vec<CallRecord>) {
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            set_site_threshold(None);
            CENSUS.with(|c| c.borrow_mut().take());
        }
    }
    let _off = Off;
    CENSUS.with(|c| *c.borrow_mut() = Some(Vec::new()));
    set_site_threshold(Some(threshold));
    let out = f();
    let calls = CENSUS.with(|c| c.borrow_mut().take()).unwrap_or_default();
    (out, calls)
}

/// The blocks the call allocated and that are alive at the instant of its
/// peak (address, size, index of the alloc), and the peak over entry
/// reconstructed from the trace.
fn alive_at_peak(rec: &CallRecord) -> (usize, Vec<(usize, usize, usize)>) {
    let entry_live: usize = rec.entry_blocks.values().sum();
    // Pass 1: the first op at which the live bytes reach their maximum.
    let mut entry = rec.entry_blocks.clone();
    let mut own: HashMap<usize, (usize, usize)> = HashMap::new();
    let mut running = entry_live;
    let mut max = entry_live;
    let mut max_at = None;
    for (i, op) in rec.trace.iter().enumerate() {
        match *op {
            Op::Alloc { ptr, size, .. } => {
                own.insert(ptr, (size, i));
                running += size;
                if running > max {
                    max = running;
                    max_at = Some(i);
                }
            }
            Op::Dealloc { ptr } => {
                if let Some((size, _)) = own.remove(&ptr) {
                    running -= size;
                } else if let Some(size) = entry.remove(&ptr) {
                    running -= size;
                }
            }
        }
    }
    let Some(max_at) = max_at else {
        return (0, Vec::new());
    };
    // Pass 2: the call's own blocks alive right after that op.
    let mut own: HashMap<usize, (usize, usize)> = HashMap::new();
    for (i, op) in rec.trace.iter().enumerate().take(max_at + 1) {
        match *op {
            Op::Alloc { ptr, size, .. } => {
                own.insert(ptr, (size, i));
            }
            Op::Dealloc { ptr } => {
                own.remove(&ptr);
            }
        }
    }
    let alive = own
        .into_iter()
        .map(|(ptr, (size, i))| (ptr, size, i))
        .collect();
    (max - entry_live, alive)
}

/// The origins of a record's captured blocks, resolved: alloc index to site.
fn resolved_sites(rec: &CallRecord) -> HashMap<usize, String> {
    rec.sites.iter().map(|(i, bt)| (*i, site_of(bt))).collect()
}

/// What the census of one row found.
struct PeakCensus {
    /// The row's peak (the peak of its dearest call).
    peak: usize,
    /// (size of one block, count, origin), largest total first, until the
    /// listed blocks explain `EXPLAINED_PERCENT` of the peak.
    lines: Vec<(usize, usize, String)>,
    /// What the listed blocks sum to.
    explained: usize,
    /// The largest share of the peak one `size-class` group carries, in
    /// percent of the peak.
    size_class_share: usize,
}

/// The census of the dearest call in `calls`.
fn peak_census(calls: &[CallRecord]) -> PeakCensus {
    let Some(rec) = calls.iter().max_by_key(|c| c.peak) else {
        return PeakCensus {
            peak: 0,
            lines: Vec::new(),
            explained: 0,
            size_class_share: 0,
        };
    };
    let (rise, alive) = alive_at_peak(rec);
    assert_eq!(
        rise, rec.peak,
        "the trace rebuilds the peak the instrument measured"
    );
    let sites = resolved_sites(rec);
    let mut groups: HashMap<(usize, String), usize> = HashMap::new();
    for (_, size, i) in &alive {
        let site = sites
            .get(i)
            .cloned()
            .unwrap_or_else(|| "size-class".to_owned());
        *groups.entry((*size, site)).or_default() += 1;
    }
    let mut groups: Vec<(usize, usize, String)> = groups
        .into_iter()
        .map(|((size, site), count)| (size, count, site))
        .collect();
    groups.sort_by(|a, b| {
        (b.0 * b.1)
            .cmp(&(a.0 * a.1))
            .then(b.0.cmp(&a.0))
            .then(a.2.cmp(&b.2))
    });
    let size_class_share = groups
        .iter()
        .filter(|g| g.2 == "size-class")
        .map(|g| g.0 * g.1 * 100 / rise.max(1))
        .max()
        .unwrap_or(0);
    let mut lines = Vec::new();
    let mut explained = 0;
    for g in groups {
        if explained * 100 >= rise * EXPLAINED_PERCENT {
            break;
        }
        explained += g.0 * g.1;
        lines.push(g);
    }
    PeakCensus {
        peak: rise,
        lines,
        explained,
        size_class_share,
    }
}

/// The rows of the census, by name, each measured on the capped board and
/// returning the row's peak as the row itself reports it and how many of
/// the last recorded calls are the row's own.
const CENSUS_ROWS: [&str; 4] = [
    "rebroadcast_k16:capped",
    "everything:capped",
    "unit_fresh_k7:capped",
    "unit_fresh_k8:capped",
];

/// Run the census row `row` on the capped board: the row's peak as the row
/// measures it, and the records of the calls that form it.
fn run_census_row(row: &str, threshold: usize) -> (usize, Vec<CallRecord>) {
    let ((peak, own), mut calls) = recorded(threshold, || {
        on_board(BoardKind::Capped, || match row {
            "rebroadcast_k16:capped" => {
                let r = row_rebroadcast("rebroadcast_k16", 16);
                (r.load.peak, r.load.calls)
            }
            "everything:capped" => {
                let e = everything_due_at_once();
                let peak = e.calls.iter().map(|c| c.peak).max().unwrap_or(0);
                (peak, e.calls.len())
            }
            "unit_fresh_k7:capped" | "unit_fresh_k8:capped" => {
                let k = if row == "unit_fresh_k7:capped" { 7 } else { 8 };
                let (tick, paid) = unit_tick(Unit::RebroadcastFresh, k);
                assert_eq!(paid, k, "premise {row}: the call paid {k} units");
                assert_eq!(tick.lora_sends, 1, "premise {row}: LoRa sent one unit");
                (tick.peak, 1)
            }
            _ => panic!("no census row {row}"),
        })
    });
    // Calls recorded before the row's own sequence (the set-up calls of
    // `everything`) are not the row's.
    let calls = calls.split_off(calls.len() - own);
    let measured = calls.iter().map(|c| c.peak).max().unwrap_or(0);
    assert_eq!(
        measured, peak,
        "{row}: the recorded calls are the row's own"
    );
    (peak, calls)
}

/// The census of `row`, with the threshold taken away when a size class
/// carries more than `SIZE_CLASS_SHARE_LIMIT_PERCENT` of the peak.
fn census_of(row: &str) -> (PeakCensus, Vec<CallRecord>, usize) {
    let (_, calls) = run_census_row(row, SITE_THRESHOLD_BYTES);
    let census = peak_census(&calls);
    if census.size_class_share <= SIZE_CLASS_SHARE_LIMIT_PERCENT {
        return (census, calls, SITE_THRESHOLD_BYTES);
    }
    let (_, calls) = run_census_row(row, 0);
    (peak_census(&calls), calls, 0)
}

/// LV-1006 order A3, point 1, a measurement: the blocks alive at the peak
/// of each census row, largest first, with size, count and origin, until
/// they explain `EXPLAINED_PERCENT` of the peak. Green by design: it
/// asserts that the trace rebuilds the peak the instrument measured and
/// that the listed blocks explain the share.
#[test]
fn peak_census_of_the_capped_rows() {
    let _instrument = take_instrument();
    let bits = usize::BITS;
    for row in CENSUS_ROWS {
        let (census, _, threshold) = census_of(row);
        println!("PEAK_THRESHOLD row={row} site_threshold_bytes={threshold}");
        for (size, count, site) in &census.lines {
            println!("PEAK_SITE row={row} bytes={size} count={count} site={site}");
        }
        let share = census.explained as f64 * 100.0 / census.peak.max(1) as f64;
        let bits_key = if bits == 32 { " bits=32" } else { "" };
        println!(
            "PEAK_SUM row={row}{bits_key} peak={} explained={} share={share:.1}",
            census.peak, census.explained
        );
        assert!(census.peak > 0, "{row}: the census saw the peak");
        assert!(
            census.explained * 100 >= census.peak * EXPLAINED_PERCENT,
            "{row}: the listed blocks explain {share:.1} % of the peak"
        );
    }
}

/// The source lines of `transport.rs` that contain `needle`, up to the
/// first `#[cfg(test)]` module (its lines are not in this binary).
fn transport_lines(needle: &str) -> Vec<usize> {
    include_str!("../src/transport.rs")
        .lines()
        .take_while(|l| *l != "#[cfg(test)]")
        .enumerate()
        .filter(|(_, l)| l.contains(needle))
        .map(|(i, _)| i + 1)
        .collect()
}

/// The lines that grow an announce cap queue.
fn cap_queue_push_lines() -> Vec<usize> {
    transport_lines("cap.queue.push_back(")
}

/// The lines that grow the transport's event list.
fn transport_event_push_lines() -> Vec<usize> {
    transport_lines("self.events.push(")
}

/// One buffer of a growing container: its size, and whether the buffer
/// it replaced was freed only after it was allocated (old and new alive at
/// once).
struct Buffer {
    size: usize,
    overlaps_old: bool,
}

/// The size of the block at `ptr` as the call knew it: allocated in the
/// call before op `before`, or live at the call's entry.
fn block_size(rec: &CallRecord, ptr: usize, before: usize) -> Option<(usize, Option<usize>)> {
    let in_call = rec.trace[..before]
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, op)| match *op {
            Op::Alloc { ptr: p, size, .. } if p == ptr => Some((size, Some(i))),
            _ => None,
        });
    in_call.or_else(|| rec.entry_blocks.get(&ptr).map(|s| (*s, None)))
}

/// The growth chain that ends in the block at `ptr`, oldest first. A
/// realloc shows as the new block's alloc followed at once by the free of
/// the old one, which must be a smaller block the call knew whose size
/// divides the new one's and, with `elem` given, holds whole elements of
/// that size; anything else ends the chain. Also returns the size of the buffer the chain grew from
/// when that buffer was live at the call's entry.
fn growth_chain(rec: &CallRecord, ptr: usize, elem: Option<usize>) -> (Vec<Buffer>, Option<usize>) {
    let mut chain = Vec::new();
    let Some((_, Some(mut at))) = block_size(rec, ptr, rec.trace.len()) else {
        return (chain, None);
    };
    loop {
        let Op::Alloc { size, .. } = rec.trace[at] else {
            unreachable!("an alloc index");
        };
        let old = match rec.trace.get(at + 1) {
            // The old buffer of a growth is smaller, its size divides the
            // new one's (a growth multiplies the capacity) and, where the
            // element size is known, holds whole elements; a free of any
            // other block right after the alloc is not this container's.
            Some(Op::Dealloc { ptr }) => block_size(rec, *ptr, at)
                .filter(|(s, _)| *s < size && size % *s == 0 && elem.is_none_or(|e| *s % e == 0)),
            _ => None,
        };
        chain.push(Buffer {
            size,
            overlaps_old: old.is_some(),
        });
        match old {
            Some((_, Some(prev))) => at = prev,
            Some((entry_size, None)) => {
                chain.reverse();
                return (chain, Some(entry_size));
            }
            None => {
                chain.reverse();
                return (chain, None);
            }
        }
    }
}

/// The capacity a chain started from: the entry buffer's, 0 when the first
/// buffer holds [`FIRST_CAPACITY`] elements (a container growing from
/// empty), else unknown.
fn capacity_before(chain: &[Buffer], entry_bytes: Option<usize>, elem: usize) -> String {
    match (chain.first(), entry_bytes) {
        (None, _) => "unchanged".to_owned(),
        (Some(_), Some(bytes)) => (bytes / elem).to_string(),
        (Some(first), None) if first.size == FIRST_CAPACITY * elem => "0".to_owned(),
        (Some(_), None) => "unknown".to_owned(),
    }
}

/// The last block of the call whose innermost origin is one of `lines` of
/// `transport.rs`: the newest buffer of the container those lines grow.
fn last_site_block(rec: &CallRecord, lines: &[usize]) -> Option<usize> {
    let sites = resolved_sites(rec);
    rec.trace
        .iter()
        .enumerate()
        .rev()
        .find_map(|(i, op)| match *op {
            Op::Alloc { ptr, .. } => {
                let innermost = sites.get(&i)?.split("<-").next()?;
                lines
                    .iter()
                    .any(|l| innermost.ends_with(&format!("@src/transport.rs:{l}")))
                    .then_some(ptr)
            }
            Op::Dealloc { .. } => None,
        })
}

/// `RawVec`'s first capacity for an element of more than one and at most
/// 1024 bytes (`alloc/src/raw_vec/mod.rs`, `MIN_NON_ZERO_CAP`): a container
/// that grows from empty allocates room for four.
const FIRST_CAPACITY: usize = 4;

fn print_growth(row: &str, container: &str, chain: &[Buffer]) {
    let sizes: Vec<String> = chain.iter().map(|b| b.size.to_string()).collect();
    let factors: Vec<String> = chain
        .windows(2)
        .map(|w| format!("{:.1}", w[1].size as f64 / w[0].size.max(1) as f64))
        .collect();
    let overlap: Vec<&str> = chain
        .iter()
        .skip(1)
        .map(|b| if b.overlaps_old { "yes" } else { "no" })
        .collect();
    println!(
        "GROWTH row={row} container={container} blocks={} factors={} old_and_new_alive={}",
        sizes.join(","),
        if factors.is_empty() {
            "-".to_owned()
        } else {
            factors.join(",")
        },
        if overlap.is_empty() {
            "-".to_owned()
        } else {
            overlap.join(",")
        },
    );
}

/// LV-1006 order A3, point 2, a measurement: the element sizes of
/// `pending_actions` (`Vec<Action>`, `leviculum-core/src/transport.rs`
/// field `pending_actions`) and of the LoRa cap queue
/// (`VecDeque<QueuedAnnounce>`, `InterfaceAnnounceCap::queue`), and the
/// capacity of both before and after the dearest call of each census row.
///
/// `QueuedAnnounce` is `pub(crate)`, so its size is read from the trace:
/// the first buffer the queue allocates from empty holds
/// [`FIRST_CAPACITY`] elements. `pending_actions` is taken whole into the
/// call's output (`Transport::drain_actions`, `mem::take`), so its buffer
/// is the output's `actions` and its capacity before a call is what the
/// last call left, which the growth chain shows (0 for a fresh first
/// buffer). The event list is printed beside them: it is the third
/// container that grows in the call.
#[test]
fn element_sizes_and_capacities_of_the_action_and_cap_queues() {
    let _instrument = take_instrument();
    let bits = usize::BITS;
    let action = std::mem::size_of::<Action>();
    let event = std::mem::size_of::<NodeEvent>();
    println!("ELEM_SIZE type=Action bits={bits} bytes={action}");
    let transport_event = std::mem::size_of::<TransportEvent>();
    println!("ELEM_SIZE type=NodeEvent bits={bits} bytes={event}");
    println!("ELEM_SIZE type=TransportEvent bits={bits} bytes={transport_event}");
    let push_lines: Vec<String> = cap_queue_push_lines()
        .iter()
        .map(|l| format!("transport.rs:{l}"))
        .collect();
    let mut queued_announce = None;
    for row in CENSUS_ROWS {
        let (_, calls) = run_census_row(row, SITE_THRESHOLD_BYTES);
        let Some(rec) = calls.iter().max_by_key(|c| c.peak) else {
            panic!("{row}: no call recorded");
        };
        for (container, (ptr, cap), elem) in [
            ("pending_actions", rec.actions, action),
            ("events", rec.events, event),
        ] {
            let (chain, entry_bytes) = growth_chain(rec, ptr, Some(elem));
            print_growth(row, container, &chain);
            if let Some(last) = chain.last() {
                assert_eq!(
                    last.size,
                    cap * elem,
                    "{row}: the chain of {container} ends in the output's buffer"
                );
            }
            let before = if chain.is_empty() {
                cap.to_string()
            } else {
                capacity_before(&chain, entry_bytes, elem)
            };
            println!("CAPACITY row={row} container={container} before={before} after={cap}");
        }
        // The transport's event list is taken whole and consumed inside
        // the call (`Transport::take_events`), so it has no pointer in the
        // output; its newest buffer is found by its origin.
        let (chain, entry_bytes) = last_site_block(rec, &transport_event_push_lines())
            .map_or((Vec::new(), None), |p| {
                growth_chain(rec, p, Some(transport_event))
            });
        print_growth(row, "transport_events", &chain);
        println!(
            "CAPACITY row={row} container=transport_events before={} after={} \
             (the largest buffer of the call; the list is dropped inside it)",
            capacity_before(&chain, entry_bytes, transport_event),
            chain.last().map_or(0, |b| b.size / transport_event)
        );
        let (queue, entry_bytes) = last_site_block(rec, &cap_queue_push_lines())
            .map_or((Vec::new(), None), |p| growth_chain(rec, p, None));
        print_growth(row, "cap_queue", &queue);
        if let Some(first) = queue.first().filter(|_| entry_bytes.is_none()) {
            let size = first.size / FIRST_CAPACITY;
            if let Some(seen) = queued_announce {
                assert_eq!(seen, size, "one element size of the cap queue");
            }
            queued_announce = Some(size);
        }
        match (queue.last(), queued_announce) {
            (Some(last), Some(elem)) => println!(
                "CAPACITY row={row} container=cap_queue before={} after={}",
                capacity_before(&queue, entry_bytes, elem),
                last.size / elem
            ),
            _ => println!(
                "CAPACITY row={row} container=cap_queue before=unchanged after=unchanged \
                 (no queue buffer allocated in the call)"
            ),
        }
    }
    let Some(queued_announce) = queued_announce else {
        panic!(
            "no census row grew a cap queue from empty at {}",
            push_lines.join(",")
        );
    };
    println!(
        "ELEM_SIZE type=QueuedAnnounce bits={bits} bytes={queued_announce} \
         (first cap-queue buffer / {FIRST_CAPACITY}, sites {})",
        push_lines.join(",")
    );
}

// ---------------------------------------------------------------------------
// LV-1006 order A3, point 3: the same rows a second time in the same node
// ---------------------------------------------------------------------------

/// A register id of the warm-state test.
fn is_warm_row(id: &str) -> bool {
    id.ends_with(":warm")
}

/// Run the clock on until every ladder has retired and every cap queue has
/// drained: the node is quiet again, its containers keep what they grew to.
fn drain_until_quiet(row: &str, node: &mut Board, clock: &StepClock) {
    for _ in 0..240 {
        clock.advance(5_000);
        drop(node.handle_timeout());
    }
    assert!(
        node.announce_table_entries().is_empty(),
        "premise {row}: every relay ladder retired before the second burst"
    );
    assert_eq!(
        node.drop_announce_queues(),
        0,
        "premise {row}: the cap queues drained before the second burst"
    );
}

/// `rebroadcast_k16` cold and then warm in the same node.
fn rebroadcast_cold_warm(k: usize) -> (Load, Load) {
    let row = "rebroadcast_k16:capped:warm";
    let (mut node, clock) = make_board();
    let burst = |node: &mut Board| {
        let fed = feed_at_one_instant(node, &clock, k);
        clock.advance(PATHFINDER_RW_MS);
        assert_rebroadcasts_due(row, node, &clock, &fed);
        tracker_reset();
        let run = tick_until_idle(node, &clock);
        assert!(
            rebroadcast_of(run.tick(), &fed) > 0,
            "premise {row}: the call paid a relay rebroadcast"
        );
        assert_all_rebroadcast(row, &run.calls, &fed);
        run.load()
    };
    let cold = burst(&mut node);
    drain_until_quiet(row, &mut node, &clock);
    let warm = burst(&mut node);
    (cold, warm)
}

/// The load of an `everything` sequence.
fn everything_load(e: &Everything) -> Load {
    Load {
        peak: e.calls.iter().map(|c| c.peak).max().unwrap_or(0),
        calls: e.calls.len(),
        events: e.calls.iter().map(|c| c.events).max().unwrap_or(0),
    }
}

/// `everything` cold and then warm in the same node: between the two, P2
/// is lost and every path expires, so the second run starts from the
/// tables the first started from, with the containers it left.
fn everything_cold_warm() -> (Load, Load) {
    let row = "everything:capped:warm";
    let (mut node, clock) = make_board();
    let cold = everything_load(&everything_on(&mut node, &clock));
    drop(node.handle_interface_peer_lost(InterfaceId(BLE), P2));
    if let Some(last) = node.path_table_entries().iter().map(|e| e.expires_ms).max() {
        clock_to(&clock, last + 1);
    }
    drain_until_quiet(row, &mut node, &clock);
    assert_eq!(
        node.path_count(),
        0,
        "premise {row}: every path expired before the second run"
    );
    let warm = everything_load(&everything_on(&mut node, &clock));
    (cold, warm)
}

/// The free sending call of `k` fresh relay rebroadcasts cold and then
/// warm in the same node (the set-up of `unit_tick(RebroadcastFresh, k)`).
fn unit_fresh_cold_warm(k: usize) -> (Load, Load) {
    let row = format!("unit_fresh_k{k}:capped:warm");
    let (mut node, clock) = make_board();
    let burst = |node: &mut Board| {
        let fed = feed_at_one_instant(node, &clock, k);
        clock.advance(PATHFINDER_RW_MS);
        assert_rebroadcasts_due(&row, node, &clock, &fed);
        tracker_reset();
        let tick = seq_call(|| node.handle_timeout());
        let paid = fed.iter().filter(|h| tick.others.contains(h)).count();
        assert_eq!(paid, k, "premise {row}: the call paid {k} units");
        assert_eq!(tick.lora_sends, 1, "premise {row}: LoRa's cap was free");
        Load {
            peak: tick.peak,
            calls: 1,
            events: tick.events,
        }
    };
    let cold = burst(&mut node);
    drain_until_quiet(&row, &mut node, &clock);
    let warm = burst(&mut node);
    (cold, warm)
}

/// LV-1006 order A3, point 3: each census row a second time in the same
/// node, after the first burst drained. A warm row is judged against
/// `CALL_TRANSIENT_BYTES` like the table's pure rows, and the failing warm
/// rows must be exactly the register's `:capped:warm` lines. A warm peak
/// below the cold one is growth the first burst paid once.
#[test]
fn warm_state_of_the_capped_rows() {
    let _instrument = take_instrument();
    let measured: Vec<(&str, (Load, Load))> = on_board(BoardKind::Capped, || {
        vec![
            ("rebroadcast_k16:capped", rebroadcast_cold_warm(16)),
            ("everything:capped", everything_cold_warm()),
            ("unit_fresh_k7:capped", unit_fresh_cold_warm(7)),
            ("unit_fresh_k8:capped", unit_fresh_cold_warm(8)),
        ]
    });
    let mut failing = Vec::new();
    for (row, (cold, warm)) in measured {
        let warm_row = TableRow {
            id: format!("{row}:warm"),
            load: warm,
            control: None,
            events_bound: None,
        };
        println!(
            "WARM row={row} cold_peak={} cold_events={} warm_peak={} warm_events={} \
             bound={CALL_TRANSIENT_BYTES} warm_fails={}",
            cold.peak,
            cold.events,
            warm.peak,
            warm.events,
            warm_row.fails()
        );
        if warm_row.fails() {
            failing.push(warm_row.line());
        }
    }
    assert_matches_register("the warm-state test", is_warm_row, &failing);
}

// ---------------------------------------------------------------------------
// LV-1006 order A4: the sizes and event counts B2 computes from
// ---------------------------------------------------------------------------

/// A variant payload kept inline in a mirror enum.
type Inline<T> = T;
/// A variant payload behind a pointer in a mirror enum.
type Boxed<T> = Box<T>;

/// The payload of every variant of an event enum, written once as its field
/// list, and two mirror enums built from it: `Plain`, every payload inline
/// as a tuple, and `OneBoxed`, the one variant marked `Boxed` behind a
/// pointer. `guard` matches the real enum, every field named and bound to
/// the listed type, so a new field or a changed field type fails this
/// file's build until the list moves with it.
///
/// A payload's size is `size_of` of the tuple of its fields: the struct the
/// compiler would lay those fields out as, without the enum's tag.
macro_rules! payload_table {
    (
        $enum:ty, $path:path;
        $( $wrap:ident $v:ident { $( $f:ident : $t:ty ),* $(,)? } ),* $(,)? ;
        $( $tv:ident ( $tt:ty ) ),* $(,)?
    ) => {
        use $path as E;

        // `NodeEvent` is `#[non_exhaustive]`, so the match needs a
        // wildcard and a new variant of it is not caught here; the
        // `Plain`-equals-real premise of the test catches one that changes
        // the enum's size. Fields and their types are caught for both.
        #[allow(dead_code, unreachable_patterns)]
        fn guard(e: $enum) {
            match e {
                $( E::$v { $( $f ),* } => {
                    let _: ( $( $t, )* ) = ( $( $f, )* );
                } )*
                $( E::$tv(x) => {
                    let _: $tt = x;
                } )*
                _ => {}
            }
        }

        /// Every variant inline: its size is set against the real enum's,
        /// which shows the mirror lays the enum out as the compiler does.
        #[allow(dead_code)]
        pub enum Plain {
            $( $v(( $( $t, )* )), )*
            $( $tv($tt), )*
        }

        /// The marked variant behind a pointer, every other inline.
        #[allow(dead_code)]
        pub enum OneBoxed {
            $( $v($wrap<( $( $t, )* )>), )*
            $( $tv($tt), )*
        }

        /// The variant marked `Boxed` in the list.
        pub fn boxed_variant() -> &'static str {
            let marked: Vec<&'static str> = [$( (stringify!($wrap), stringify!($v)) ),*]
                .into_iter()
                .filter(|(w, _)| *w == "Boxed")
                .map(|(_, v)| v)
                .collect();
            assert_eq!(marked.len(), 1, "one variant is marked Boxed: {marked:?}");
            marked[0]
        }

        /// (variant, payload bytes) of every variant, largest first.
        pub fn payloads() -> Vec<(&'static str, usize)> {
            let mut all = vec![
                $( (stringify!($v), std::mem::size_of::<( $( $t, )* )>()), )*
                $( (stringify!($tv), std::mem::size_of::<$tt>()), )*
            ];
            all.sort_by(|a, b| b.1.cmp(&a.1).then(a.0.cmp(b.0)));
            all
        }
    };
}

/// `transport::PKT_PH_BYTES` is crate-private; `guard` checks that the
/// arrays below are the fields' own type.
const PKT_PH_BYTES: usize = 8;

mod transport_event_payloads {
    use super::*;
    use leviculum_core::transport::{
        AnnounceTableClosed, DiscoveryWindow, DropReason, RelayOutcome,
    };
    use leviculum_core::ReceivedAnnounce;
    type H = [u8; TRUNCATED_HASHBYTES];

    payload_table! {
        TransportEvent, leviculum_core::transport::TransportEvent;
        Boxed AnnounceReceived { announce: ReceivedAnnounce, interface_index: usize },
        Inline PacketReceived {
            destination_hash: H,
            packet: Box<Packet>,
            interface_index: usize,
            raw_hash: Option<[u8; 32]>,
        },
        Inline PathFound { destination_hash: H, hops: u8, interface_index: usize },
        Inline PathLost { destination_hash: H },
        Inline PathRequestReceived { destination_hash: H, requesting_interface: usize },
        Inline ProofRequested {
            packet_hash: [u8; 32],
            destination_hash: H,
            interface_index: usize,
            peer: Option<H>,
        },
        Inline ProofReceived {
            packet_hash: H,
            destination_hash: H,
            expected_packet_hash: [u8; 32],
            proof_data: Vec<u8>,
        },
        Inline ReceiptTimeout { packet_hash: H },
        Inline AnnounceLearnedNotRelayed {
            destination_hash: H,
            closed: AnnounceTableClosed,
            discovery: DiscoveryWindow,
        },
        Inline RelayDecided {
            destination_hash: H,
            packet_hash_prefix: [u8; PKT_PH_BYTES],
            outcome: RelayOutcome,
            hops: u8,
            interface_out: Option<usize>,
        },
        Inline PacketDropped {
            destination_hash: H,
            reason: DropReason,
            interface_in: usize,
            hops: u8,
            packet_hash_prefix: Option<[u8; PKT_PH_BYTES]>,
            header_type: HeaderType,
            transport_id: Option<H>,
        },
        Inline AnnounceTransmitted {
            destination_hash: H,
            occasion: AnnounceTxOccasion,
            hops: u8,
            interface_out: Option<usize>,
        };
        InterfaceDown(usize),
    }
}

mod node_event_payloads {
    use super::*;
    use leviculum_core::node::FrameDropReason;
    use leviculum_core::transport::{
        AnnounceTableClosed, DiscoveryWindow, DropReason, RelayOutcome,
    };
    use leviculum_core::{DeliveryError, LinkCloseReason, ReceivedAnnounce, ResourceError};
    type H = [u8; TRUNCATED_HASHBYTES];
    type D = DestinationHash;

    payload_table! {
        NodeEvent, leviculum_core::NodeEvent;
        Boxed AnnounceReceived { announce: ReceivedAnnounce, interface_index: usize },
        Inline PathFound { destination_hash: D, hops: u8, interface_index: usize },
        Inline PathRequestReceived { destination_hash: D },
        Inline PathLost { destination_hash: D },
        Inline PacketReceived { destination: D, data: Vec<u8>, interface_index: usize },
        Inline PacketUndecryptable { destination: D, len: usize, interface_index: usize },
        Inline PacketDeliveryConfirmed { packet_hash: H },
        Inline DeliveryFailed { packet_hash: H, error: DeliveryError },
        Inline LinkEstablished { link_id: LinkId, is_initiator: bool, destination_hash: D },
        Inline MessageReceived { link_id: LinkId, msgtype: u16, sequence: u16, data: Vec<u8> },
        Inline LinkDataReceived { link_id: LinkId, data: Vec<u8> },
        Inline LinkStale { link_id: LinkId },
        Inline LinkRecovered { link_id: LinkId },
        Inline ChannelRetransmit { link_id: LinkId, sequence: u16, tries: u8 },
        Inline LinkIdentified { link_id: LinkId, identity_hash: H },
        Inline LinkClosed {
            link_id: LinkId,
            reason: LinkCloseReason,
            is_initiator: bool,
            destination_hash: D,
        },
        Inline LinkRefused { destination_hash: D, links: usize, max: usize },
        Inline AnnounceLearnedNotRelayed {
            destination_hash: D,
            closed: AnnounceTableClosed,
            discovery: DiscoveryWindow,
        },
        Inline RelayDecided {
            destination_hash: D,
            packet_hash_prefix: [u8; PKT_PH_BYTES],
            outcome: RelayOutcome,
            hops: u8,
            interface_out: Option<usize>,
        },
        Inline PacketDropped {
            destination_hash: D,
            reason: DropReason,
            interface_in: usize,
            hops: u8,
            packet_hash_prefix: Option<[u8; PKT_PH_BYTES]>,
            header_type: HeaderType,
            transport_id: Option<H>,
        },
        Inline AnnounceTransmitted {
            destination_hash: D,
            occasion: AnnounceTxOccasion,
            hops: u8,
            interface_out: Option<usize>,
        },
        Inline PacketProofRequested {
            packet_hash: [u8; 32],
            destination_hash: D,
            interface_index: usize,
            peer: Option<H>,
        },
        Inline LinkProofRequested { link_id: LinkId, packet_hash: [u8; 32] },
        Inline LinkDeliveryConfirmed { link_id: LinkId, packet_hash: [u8; 32] },
        Inline LinkDeliveryFailed { link_id: LinkId, packet_hash: [u8; 32] },
        Inline ResourceAdvertised {
            link_id: LinkId,
            resource_hash: [u8; 32],
            transfer_size: u64,
            data_size: u64,
        },
        Inline ResourceTransferStarted { link_id: LinkId, resource_hash: [u8; 32], is_sender: bool },
        Inline ResourceProgress {
            link_id: LinkId,
            resource_hash: [u8; 32],
            progress: f32,
            transfer_size: u64,
            data_size: u64,
            is_sender: bool,
        },
        Inline ResourceCompleted {
            link_id: LinkId,
            resource_hash: [u8; 32],
            data: Vec<u8>,
            metadata: Option<Vec<u8>>,
            is_sender: bool,
            segment_index: u32,
            total_segments: u32,
        },
        Inline ResourceFailed {
            link_id: LinkId,
            resource_hash: [u8; 32],
            error: ResourceError,
            is_sender: bool,
        },
        Inline RequestReceived {
            link_id: LinkId,
            destination_hash: D,
            request_id: H,
            path: String,
            path_hash: H,
            data: Vec<u8>,
            requested_at: f64,
        },
        Inline RequestRefused {
            link_id: LinkId,
            destination_hash: D,
            request_id: H,
            path: String,
            requester: Option<H>,
        },
        Inline ResponseReceived {
            link_id: LinkId,
            request_id: H,
            response_data: Vec<u8>,
            metadata: Option<Vec<u8>>,
        },
        Inline RequestTimedOut { link_id: LinkId, request_id: H },
        Inline FramesDropped { iface_id: usize, count: usize, reason: FrameDropReason },
        Inline ControlPlaneOverflow { dropped_count: u64 },
        Inline CoreProcessorPanicked { hook: &'static str };
        InterfaceDown(usize),
    }
}

/// How many variants per enum the report names, largest payload first.
const VARIANTS_REPORTED: usize = 5;

/// Print the largest payloads of one enum and what the enum would weigh
/// with its largest variant behind a pointer.
fn report_payloads(
    name: &str,
    real: usize,
    payloads: &[(&'static str, usize)],
    plain: usize,
    one_boxed: usize,
    boxed: &str,
) {
    let target = std::env::consts::ARCH;
    for (variant, bytes) in payloads.iter().take(VARIANTS_REPORTED) {
        println!("VARIANT_SIZE enum={name} variant={variant} bytes={bytes} target={target}");
    }
    println!(
        "ENUM_SIZE enum={name} target={target} real={real} mirror={plain} \
         second_largest_payload={}",
        payloads[1].1
    );
    // The figure is the rebuilt enum's `size_of`, not a computation.
    println!(
        "SLOT_IF_BOXED enum={name} variant={boxed} bytes={one_boxed} target={target} \
         (size_of of the mirror enum with that variant boxed)"
    );
}

/// LV-1006 order A4, point 2, a measurement: the payload of each variant of
/// `TransportEvent` and `NodeEvent` on the target the suite runs on, the
/// five largest named, and the size of each enum if only its largest
/// variant sat behind a pointer, taken as `size_of` of a mirror enum built
/// from the same field lists with that variant boxed.
///
/// Green by design: it asserts its premises only. The mirror with every
/// payload inline is as large as the real enum, so the boxed mirror is the
/// real enum with one change; and the variant the list boxes is the
/// largest on this target.
#[test]
fn variant_payload_sizes_of_the_event_enums() {
    for (name, real, payloads, plain, one_boxed, boxed) in [
        (
            "TransportEvent",
            std::mem::size_of::<TransportEvent>(),
            transport_event_payloads::payloads(),
            std::mem::size_of::<transport_event_payloads::Plain>(),
            std::mem::size_of::<transport_event_payloads::OneBoxed>(),
            transport_event_payloads::boxed_variant(),
        ),
        (
            "NodeEvent",
            std::mem::size_of::<NodeEvent>(),
            node_event_payloads::payloads(),
            std::mem::size_of::<node_event_payloads::Plain>(),
            std::mem::size_of::<node_event_payloads::OneBoxed>(),
            node_event_payloads::boxed_variant(),
        ),
    ] {
        report_payloads(name, real, &payloads, plain, one_boxed, boxed);
        assert_eq!(
            plain, real,
            "premise {name}: the inline mirror is laid out as the real enum"
        );
        assert_eq!(
            payloads[0].0, boxed,
            "premise {name}: the boxed variant is the largest payload: {payloads:?}"
        );
        assert!(
            payloads[0].1 > payloads[1].1,
            "premise {name}: one largest variant"
        );
    }
}

// --- point 3: events per unit, per list -----------------------------------

/// The node events that are the transport's own, passed on one to one by
/// `NodeCore::handle_transport_event` (`leviculum-core/src/node/mod.rs`):
/// each of these `TransportEvent` variants becomes exactly one `NodeEvent`
/// of the same name, and in a `handle_timeout` the node pushes none of them
/// itself (its own `PathLost` pushes sit in the interface-down, the
/// shared-instance and the peer-lost handlers).
const PASSED_ON: [&str; 7] = [
    "AnnounceReceived",
    "PathFound",
    "PathLost",
    "AnnounceLearnedNotRelayed",
    "RelayDecided",
    "PacketDropped",
    "AnnounceTransmitted",
];

/// Per-variant counts of `variants`, sorted by name.
fn variant_counts(variants: &[&'static str]) -> Vec<(&'static str, usize)> {
    let mut counts: Vec<(&'static str, usize)> = Vec::new();
    for v in variants {
        match counts.iter_mut().find(|(n, _)| n == v) {
            Some((_, c)) => *c += 1,
            None => counts.push((v, 1)),
        }
    }
    counts.sort();
    counts
}

/// One measured call of a unit: the node list's length, the transport
/// list's length, and the transport list's largest buffer as the
/// allocation trace shows it (capacity in elements; 0 when the call grew
/// no transport list).
struct UnitLists {
    k: usize,
    node: usize,
    transport: usize,
    transport_capacity: usize,
    variants: Vec<&'static str>,
}

/// The lines that grow the transport's event list, a push split over two
/// lines included (`self.events` above `.push(TransportEvent::PathLost`, in
/// `drive_owed_path_lost` and `report_path_lost`), whose frame may name
/// either line. [`transport_event_push_lines`] matches one-line pushes only.
fn transport_list_push_lines() -> Vec<usize> {
    let mut lines = transport_event_push_lines();
    for l in transport_lines(".push(TransportEvent::") {
        lines.extend([l - 1, l]);
    }
    lines.sort();
    lines.dedup();
    lines
}

/// Run `unit_tick(unit, k)` under the census and read both lists.
fn unit_lists(unit: Unit, k: usize) -> UnitLists {
    let ((tick, paid), calls) = recorded(SITE_THRESHOLD_BYTES, || unit_tick(unit, k));
    assert_eq!(paid, k, "premise {unit:?}: the call paid {k} units");
    let Some(rec) = calls.last() else {
        panic!("{unit:?}: the measured call was not recorded");
    };
    let foreign: Vec<&&str> = tick
        .variants
        .iter()
        .filter(|v| !PASSED_ON.contains(v))
        .collect();
    assert!(
        foreign.is_empty(),
        "premise {unit:?} k={k}: every node event of the call is one the transport \
         list carried and the node passed on: {foreign:?}"
    );
    let transport = tick.variants.len();
    let elem = std::mem::size_of::<TransportEvent>();
    let transport_capacity = last_site_block(rec, &transport_list_push_lines()).map_or(0, |p| {
        growth_chain(rec, p, Some(elem))
            .0
            .last()
            .map_or(0, |b| b.size / elem)
    });
    // The cross-check that the transport list held what the node passed
    // on: it grew from empty (`Transport::take_events` leaves a fresh list)
    // to the capacity of that many elements.
    let expected = if transport == 0 {
        0
    } else {
        event_list_capacity(transport)
    };
    assert_eq!(
        transport_capacity, expected,
        "premise {unit:?} k={k}: the transport list's buffer holds the {transport} \
         events the node passed on"
    );
    UnitLists {
        k,
        node: tick.events,
        transport,
        transport_capacity,
        variants: tick.variants,
    }
}

/// The two sizes a unit is measured at for its per-unit count: k and k+1
/// with both calls' lists inside one capacity (asserted by the test).
fn unit_pair(unit: Unit) -> (usize, usize) {
    match unit {
        Unit::RebroadcastFresh | Unit::RebroadcastHeld => CAPPED_REBROADCAST_SIZES,
        Unit::Expiry | Unit::OwedLoss | Unit::OwedReoffer => (2, 3),
    }
}

/// Events of a call or of a unit, per list and per variant.
#[derive(Clone, PartialEq, Debug)]
struct Counts {
    transport: isize,
    node: isize,
    /// (variant, count), sorted by name, zero counts left out.
    variants: Vec<(&'static str, isize)>,
}

impl Counts {
    fn of(l: &UnitLists) -> Counts {
        Counts {
            transport: l.transport as isize,
            node: l.node as isize,
            variants: variant_counts(&l.variants)
                .into_iter()
                .map(|(v, n)| (v, n as isize))
                .collect(),
        }
    }

    /// `self + sign * other`, per list and per variant.
    fn plus(&self, other: &Counts, sign: isize) -> Counts {
        let mut variants = self.variants.clone();
        for (v, n) in &other.variants {
            match variants.iter_mut().find(|(w, _)| w == v) {
                Some((_, c)) => *c += sign * n,
                None => variants.push((v, sign * n)),
            }
        }
        variants.retain(|(_, n)| *n != 0);
        variants.sort();
        Counts {
            transport: self.transport + sign * other.transport,
            node: self.node + sign * other.node,
            variants,
        }
    }

    fn line(&self, source: &str) -> String {
        let variants: Vec<String> = self
            .variants
            .iter()
            .map(|(v, n)| format!("{v}:{n}"))
            .collect();
        format!(
            "EVENTS_PER_UNIT source={source} transport={} node={} variants={}",
            self.transport,
            self.node,
            if variants.is_empty() {
                "-".to_owned()
            } else {
                variants.join(",")
            }
        )
    }
}

/// Measure `unit` at its pair of sizes, print both calls, assert the pair
/// sits inside one capacity, and return both calls' counts.
fn unit_pair_counts(unit: Unit, source: &str) -> [(usize, Counts); 2] {
    let (a, b) = unit_pair(unit);
    let lists = [unit_lists(unit, a), unit_lists(unit, b)];
    for l in &lists {
        println!(
            "UNIT_LISTS source={source} k={} transport={} node={} \
             transport_capacity={} node_capacity={} variants={:?}",
            l.k,
            l.transport,
            l.node,
            l.transport_capacity,
            event_list_capacity(l.node),
            variant_counts(&l.variants)
        );
    }
    for (list, lens) in [
        ("node", [lists[0].node, lists[1].node]),
        ("transport", [lists[0].transport, lists[1].transport]),
    ] {
        assert_eq!(
            event_list_capacity(lens[0]),
            event_list_capacity(lens[1]),
            "premise {source}: the {list} lists of k={a} and k={b} inside one capacity"
        );
    }
    [(a, Counts::of(&lists[0])), (b, Counts::of(&lists[1]))]
}

/// LV-1006 order A4, point 3, a measurement: on the capped board, how many
/// `TransportEvent`s and how many `NodeEvent`s one unit of each drawing
/// source creates, counted per list, with the variants.
///
/// - Path expiry, owed loss, owed re-offer, and the rebroadcast LoRa holds:
///   the difference between a call of k and one of k+1 units whose lists
///   sit inside one capacity (asserted).
/// - The rebroadcast LoRa sends: LoRa sends only the first unit of a call
///   with its cap free, so the slope between two free calls is a held
///   unit's. The sending unit is, as in order A2's `UNIT_SENDS`, the free
///   call minus the held call of the same size plus one held unit, taken
///   at both sizes and asserted equal. The free calls' own slope is printed
///   as `rebroadcast_free_call_slope`.
///
/// The node list is the call's output, counted. The transport list is
/// consumed inside the call; its count is the node events of the variants
/// the node passes on one to one ([`PASSED_ON`], a premise asserted per
/// call: no other variant appears), cross-checked against the transport
/// list's buffer in the allocation trace, which must be the capacity that
/// many events grow it to.
///
/// Green by design: it asserts premises (units paid, variants passed on,
/// the trace's buffer, one capacity per pair, one sending unit at both
/// sizes), not a bound.
#[test]
fn events_per_unit_per_list_on_the_capped_board() {
    let _instrument = take_instrument();
    on_board(BoardKind::Capped, || {
        let held = unit_pair_counts(Unit::RebroadcastHeld, "rebroadcast_lora_holds");
        let held_unit = held[1].1.plus(&held[0].1, -1);
        let free = unit_pair_counts(Unit::RebroadcastFresh, "rebroadcast_lora_sends");
        println!(
            "{}",
            free[1]
                .1
                .plus(&free[0].1, -1)
                .line("rebroadcast_free_call_slope")
        );
        let sends: Vec<Counts> = free
            .iter()
            .zip(held.iter())
            .map(|((k, f), (_, h))| {
                let unit = f.plus(h, -1).plus(&held_unit, 1);
                println!(
                    "UNIT_SENDS_AT k={k} {}",
                    unit.line("rebroadcast_lora_sends")
                );
                unit
            })
            .collect();
        assert_eq!(
            sends[0], sends[1],
            "premise: one sending unit at both sizes"
        );
        println!("{}", sends[0].line("rebroadcast_lora_sends"));
        println!("{}", held_unit.line("rebroadcast_lora_holds"));
        for (unit, source) in [
            (Unit::Expiry, "path_expiry"),
            (Unit::OwedLoss, "owed_loss"),
            (Unit::OwedReoffer, "owed_reoffer"),
        ] {
            let pair = unit_pair_counts(unit, source);
            println!("{}", pair[1].1.plus(&pair[0].1, -1).line(source));
        }
    });
}

// --- point 4: the cap queue's capacity around the dearest call ------------

/// One entry of the whole-sequence trace (LV-1006 order A4, point 4): the
/// allocator ops of every node call of a sequence, with whether a block
/// was allocated at a cap-queue push, and where each measured call began
/// and ended.
enum Mark {
    Alloc {
        ptr: usize,
        size: usize,
        cap_queue: bool,
    },
    Dealloc {
        ptr: usize,
    },
    CallStart,
    CallEnd,
}

thread_local! {
    /// The whole-sequence trace while one is kept on this thread; `None`
    /// otherwise, which leaves every helper as it was.
    static WHOLE: RefCell<Option<Vec<Mark>>> = const { RefCell::new(None) };
}

fn keeping_whole() -> bool {
    WHOLE.with(|w| w.borrow().is_some())
}

/// Move what the instrument traced since the last harvest into the
/// whole-sequence trace, each alloc tagged by its origin.
fn whole_harvest() {
    if !keeping_whole() {
        return;
    }
    let trace = take_trace();
    let sites: HashMap<usize, String> = take_sites()
        .iter()
        .map(|(i, bt)| (*i, site_of(bt)))
        .collect();
    let lines = cap_queue_push_lines();
    WHOLE.with(|w| {
        if let Some(whole) = w.borrow_mut().as_mut() {
            for (i, op) in trace.iter().enumerate() {
                whole.push(match *op {
                    Op::Alloc { ptr, size, .. } => {
                        let innermost = sites
                            .get(&i)
                            .and_then(|s| s.split("<-").next())
                            .unwrap_or("");
                        Mark::Alloc {
                            ptr,
                            size,
                            cap_queue: lines
                                .iter()
                                .any(|l| innermost.ends_with(&format!("@src/transport.rs:{l}"))),
                        }
                    }
                    Op::Dealloc { ptr } => Mark::Dealloc { ptr },
                });
            }
        }
    });
}

/// Harvest, then mark a call boundary, while a whole-sequence trace is kept.
fn whole_mark(mark: Mark) {
    if keeping_whole() {
        whole_harvest();
        WHOLE.with(|w| {
            if let Some(whole) = w.borrow_mut().as_mut() {
                whole.push(mark);
            }
        });
    }
}

/// A set-up call of a sequence: traced while a whole-sequence trace is
/// kept, as it was otherwise.
fn whole_armed<T>(f: impl FnOnce() -> T) -> T {
    if keeping_whole() {
        let out = armed(f);
        whole_harvest();
        out
    } else {
        f()
    }
}

/// `tracker_reset`, except while a whole-sequence trace is kept: then the
/// blocks stay known, so a buffer allocated in the set-up is still traced
/// when a later call frees or grows it.
fn sequence_reset() {
    if keeping_whole() {
        whole_harvest();
        PEAK.store(live(), Ordering::Relaxed);
    } else {
        tracker_reset();
    }
}

/// The cap-queue buffers live at each call boundary: (start, end) of every
/// measured call, each a list of buffer sizes in bytes.
fn cap_queue_buffers_per_call(whole: &[Mark]) -> Vec<(Vec<usize>, Vec<usize>)> {
    let mut live_queues: HashMap<usize, usize> = HashMap::new();
    let mut calls = Vec::new();
    let mut start = Vec::new();
    for mark in whole {
        match *mark {
            Mark::Alloc {
                ptr,
                size,
                cap_queue,
            } => {
                if cap_queue {
                    live_queues.insert(ptr, size);
                } else {
                    live_queues.remove(&ptr);
                }
            }
            Mark::Dealloc { ptr } => {
                live_queues.remove(&ptr);
            }
            Mark::CallStart => {
                start = live_queues.values().copied().collect();
                start.sort();
            }
            Mark::CallEnd => {
                let mut end: Vec<usize> = live_queues.values().copied().collect();
                end.sort();
                calls.push((std::mem::take(&mut start), end));
            }
        }
    }
    calls
}

/// LV-1006 order A4, point 4, a measurement (audit 2530, owed 2): the
/// capacity of the LoRa cap queue before and after the dearest call of
/// `everything:capped`. The queue's buffer is grown in the row's set-up
/// calls, before the measured tick, so the row's own census does not see
/// it; here every node call of the sequence is traced with origins, the
/// buffers allocated at a cap-queue push are followed through their
/// growth and frees, and the live ones are read at the dearest call's
/// entry and exit. The element size is the queue's first buffer over
/// [`FIRST_CAPACITY`], as in the A3 test.
///
/// Green by design: it asserts that the sequence grew a cap queue and that
/// one queue buffer is live at the dearest call (the capped board's one
/// capped interface).
#[test]
fn cap_queue_capacity_around_the_dearest_everything_call() {
    let _instrument = take_instrument();
    struct Off;
    impl Drop for Off {
        fn drop(&mut self) {
            set_site_threshold(None);
            WHOLE.with(|w| w.borrow_mut().take());
        }
    }
    let _off = Off;
    tracker_reset();
    WHOLE.with(|w| *w.borrow_mut() = Some(Vec::new()));
    set_site_threshold(Some(SITE_THRESHOLD_BYTES));
    let e = on_board(BoardKind::Capped, everything_due_at_once);
    whole_harvest();
    let whole = WHOLE.with(|w| w.borrow_mut().take()).unwrap_or_default();
    let per_call = cap_queue_buffers_per_call(&whole);
    let Some(first) = whole.iter().find_map(|m| match *m {
        Mark::Alloc {
            size,
            cap_queue: true,
            ..
        } => Some(size),
        _ => None,
    }) else {
        panic!("premise: the sequence grew a cap queue");
    };
    let elem = first / FIRST_CAPACITY;
    let Some((dearest, _)) = e.calls.iter().enumerate().max_by_key(|(_, c)| c.peak) else {
        panic!("premise: the row made calls");
    };
    // The row's calls are the last of the sequence's measured calls.
    let index = per_call.len() - e.calls.len() + dearest;
    let (before, after) = &per_call[index];
    println!(
        "CAP_QUEUE_BUFFERS row=everything:capped call={dearest} of {} elem={elem} \
         before_bytes={before:?} after_bytes={after:?}",
        e.calls.len()
    );
    assert_eq!(
        before.len(),
        1,
        "premise: one cap queue buffer is live at the dearest call: {before:?}"
    );
    let capacity = |b: &[usize]| {
        b.iter()
            .map(|s| (s / elem).to_string())
            .collect::<Vec<_>>()
            .join("+")
    };
    println!(
        "CAPACITY row=everything:capped container=cap_queue before={} after={}",
        capacity(before),
        capacity(after)
    );
}
