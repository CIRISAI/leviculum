//! LV-1412 order 0: an oracle over (error site x client state) on the LXMF
//! propagation path. Tests only; nothing here changes product behaviour.
//!
//! Each row forces one error at one site, from the client state the design's
//! table names (`lv1412-fix-design-2026-12-10.md`, "State x error site"),
//! through the public `LxmfRouter::handle_event`, and checks six properties
//! after the call and over the window that follows it:
//!
//! - (i) the output collected before the error is there: no call of the
//!   probe returned `Err` (an `Err` carries no output), AND the output the
//!   row's product writes before its `?` reached the caller ([`BeforeError`]:
//!   the identify row's `LinkEstablished` status, the acknowledge row's
//!   `MessageReceived` with nothing booked as delivered that the caller did
//!   not get, and core packets where a row merges them). For
//!   connect-after-announce, (i) is only "no `Err`": the transport records
//!   the announced node (`remember_announce`, PC:991, written at PC:505)
//!   before the `?` at PC:1000, and that record survives the `Err`, so it is
//!   no output that has to reach the caller;
//! - (ii) exactly one error report with the row's stage, decided only by
//!   [`is_error_report_for_stage`];
//! - (iii) a connect failure leaves the client in `PathRequested` with a
//!   deadline, and at the end of the window, after the path deadline passed,
//!   in an end state (`NoPath` or a round end): a client stuck in
//!   `LinkEstablishing` with no link held fails (audit 2613, finding 1); an
//!   error behind the link setup ENDS the round: an end state
//!   and exactly one event decided by [`is_round_end_with_link_up`]. A state
//!   that only a `LinkClosed` would move on fails;
//! - (iv) after an error behind the link setup the app has been told the
//!   link came up (`PropagationSyncState` with `LinkEstablished`);
//! - (v) a lasting error produces no unbounded stream of reports (the
//!   design's binding condition 1). The fault stays and the client runs
//!   [`LASTING_FAULT_WINDOW_MS`] of core clock (28 s, twice the path wait)
//!   in ticks that follow the router's own deadline as the host driver does
//!   (see [`tick_lasting_fault`]). (v) holds when
//!   the error reports for the row's stage, from the probed call and the
//!   ticks, are at most the attempts at the row's site, and no attempt falls
//!   in the second half of the window, which starts after every retry
//!   horizon of the stages (the path deadline, PR:1778-1779; out of
//!   `PathRequested`, `tick_client` does nothing, PR:987-989). An attempt is
//!   what [`is_attempt`] counts per row: a core `LinkRefused` for the connect
//!   rows, a fed row event for the link rows. No counter in the router is
//!   read or added. The reports are the product's `PropagationError` events
//!   ([`is_error_report_for_stage`], since order 1b); since order 2631 the
//!   connect rows send them too, at most one per path-request wait of a
//!   refused dial;
//! - (vi) the router does not keep the host's timer at its floor: the
//!   window takes at most [`FLOOR_WAKE_LIMIT`] (8) floor wakes, and it ends
//!   within [`MAX_WINDOW_TICKS`]; reaching the cap fails (vi) on its own
//!   (`tick_cap`). A floor wake is a step of the window whose wake, the
//!   merged deadline of the core and the router, is at or before the clock,
//!   so the driver clamps it to its 1 ms floor ([`WindowClock`]). Measured
//!   at this head: the link rows take one floor wake per input, the
//!   router's designed "tick me at once" (`next_job_ms` is 0 until the
//!   first `tick` and is pulled to now by `enqueue`,
//!   `leviculum-lxmf/src/router.rs`, "A host driven by the returned
//!   `next_deadline_ms` comes back at once"); the connect rows take none,
//!   because since order 2631 a tick whose dial the link cap refuses
//!   returns `Ok`, so no `tick` returns `Err` before `next_job_ms`
//!   advances. Measured on 2026-12-21 with this window: 1 floor
//!   wake in every row at d58dd75e5; 2 in the connect rows at c03955b35
//!   (the Err-then-event double, audit 2618 finding 2), which (vi) holds;
//!   7001 in the connect rows at 669fa23b0, where a past deadline under a
//!   lasting link cap re-armed the std driver every 1 ms and the capped
//!   mailbox wait dialled 7009 times (audit 2615, finding 1), which (vi)
//!   fails.
//!
//! The set of rows today's code fails is checked in beside this file
//! (`propagation_error_oracle_register.txt`). The test is green exactly when
//! the measured set equals the register: a new failing row is red, and so is
//! a listed row that passes (then its line goes).
//!
//! The "double" is the real `NodeCore` with a fault the test can set from
//! outside: `NodeCore` is a concrete type and the propagation transport has
//! no trait seam, so the faults are a link cap (`max_links`) and a link the
//! node closes before the router sees the held core output (the mechanism
//! of the row-5 patch `lv1412-row5-test-92421161.patch`).
//!
//! Rows that are not tested, with the line that shows why:
//! - list request encode/send (PR:724, PR:731): not forceable apart from
//!   identify. `MessageGetRequest::encode` always returns `Ok`
//!   (`leviculum-lxmf/src/propagation.rs`, inventory "do NOT drop"), and
//!   `submit_mailbox_request` refuses only on the conditions `identify`
//!   refuses on first: `link_destinations` (PC:701 vs PC:866) and an active
//!   initiator link (core `identify_link` vs `send_request`, both
//!   `leviculum-core/src/node/mod.rs`). Nothing runs between PR:706 and
//!   PR:724. Forcing it needs a product seam; not worked around.
//! - get request encode (PR:791) and acknowledge encode (PR:858): not
//!   forceable. Both are
//!   `leviculum-lxmf/src/propagation.rs#MessageGetRequest::encode`, whose
//!   only return is its final `Ok(output)`, for every value of `wants`,
//!   `haves` and the transfer limit. The rows
//!   at PR:802 and PR:865 cover the send half of these two sites.
//! - identify from `PathRequested` (PR:415, `NodeAnnounced` arm): not
//!   reachable. It needs `transport.active_link` (PR:414) to name a link
//!   while the state is `PathRequested`. That state is entered only at
//!   PR:1785, in `request_messages_from_propagation_node`, whose branch is
//!   taken only when the node holds no active listed link (PR:1764-1770,
//!   else `begin_list_request` runs first), and which then calls
//!   `ensure_link` (PR:1786-1788); `ensure_link` drops a listed link the
//!   node no longer holds active (PC:555-561). The only insert into the
//!   listed links is the transport's `LinkEstablished` arm (PC:1023), and
//!   the runtime answers its event in any active state, `PathRequested`
//!   included (`sync_is_active`, PR:1814-1822), with `begin_list_request` (PR:424-425),
//!   which sets `LinkEstablished` (PR:705) before its own `?`. So no
//!   `NodeAnnounced` finds the state `PathRequested` with a listed link; the
//!   identify `?` on a fresh link is the `identify` row (PR:425 -> PR:706).
//! - PR:1394 (`tick_outbound`) and PR:1417 (`commit_upload`): not reachable.
//!   The only transport event those outputs carry is `UploadSubmitted`
//!   (PC:841-845), and its arm (PR:546-564) has no `?`.

use super::*;
use alloc::{collections::BTreeMap, format, string::String};

const REGISTER: &str = include_str!("propagation_error_oracle_register.txt");

/// The site of an error, the oracle's own name for the product's
/// [`PropagationStage`], which [`is_error_report_for_stage`] maps it to. The
/// rows keep this copy so the register's text does not move with the
/// product type.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stage {
    Connect,
    Identify,
    GetRequest,
    Acknowledge,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
/// The properties (i) to (vi), in the order of the module doc.
enum Property {
    One,
    Two,
    Three,
    Four,
    Five,
    Six,
}

/// A mutant of the oracle: one property's check replaced by one that
/// checks nothing, or "swallow", a fix that turns the `Err` into `Ok` with
/// an empty output (the probe's errors and events emptied), or
/// [`Mutant::ReportsEveryTick`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Mutant {
    Property(Property),
    Swallow,
    /// `LV1412_ORACLE_MUTANT=v`: a fix that reports the error once per tick
    /// of the lasting fault, whatever the attempts (see [`reports_every_tick`]).
    /// (v) is the property it must fail; unlike `i` to `iv`, this mutant does
    /// not remove (v)'s check, it feeds the check the stream (v) forbids.
    ReportsEveryTick,
}

impl Property {
    const ALL: [Property; 6] = [
        Property::One,
        Property::Two,
        Property::Three,
        Property::Four,
        Property::Five,
        Property::Six,
    ];

    fn name(self) -> &'static str {
        match self {
            Property::One => "i",
            Property::Two => "ii",
            Property::Three => "iii",
            Property::Four => "iv",
            Property::Five => "v",
            Property::Six => "vi",
        }
    }
}

/// (ii) is checked here and nowhere else: the report is the product's
/// `RouterEvent::PropagationError` with the row's stage (order 1b, the first
/// sender of that event).
fn is_error_report_for_stage(output: &RouterEvent, stage: Stage) -> bool {
    let wanted = product_stage(stage);
    matches!(output, RouterEvent::PropagationError { stage: s, .. } if *s == wanted)
}

fn product_stage(stage: Stage) -> PropagationStage {
    match stage {
        Stage::Connect => PropagationStage::Connect,
        Stage::Identify => PropagationStage::Identify,
        Stage::GetRequest => PropagationStage::GetRequest,
        Stage::Acknowledge => PropagationStage::Acknowledge,
    }
}

/// The event that names the end of a round and says the link was up. Today
/// that is the status `TransferFailed`, which the runtime emits for a round
/// that ends after the link came up (PR:679-683, `LinkClosed` in
/// LinkEstablished, RequestSent, Receiving or ResponseReceived). If order 1
/// picks a new event for it, it changes this body, and nothing else.
fn is_round_end_with_link_up(output: &RouterEvent) -> bool {
    matches!(
        output,
        RouterEvent::PropagationSyncState(status)
            if status.state == PropagationClientState::TransferFailed
    )
}

/// States from which a new round can start at once.
fn is_end_state(state: PropagationClientState) -> bool {
    matches!(
        state,
        PropagationClientState::Idle
            | PropagationClientState::Complete
            | PropagationClientState::NoPath
            | PropagationClientState::LinkFailed
            | PropagationClientState::TransferFailed
            | PropagationClientState::NoIdentity
            | PropagationClientState::NoAccess
            | PropagationClientState::Failed
    )
}

/// How a row reaches its client core output.
#[derive(Clone, Copy)]
enum Drive {
    /// The client asked for a path to the node it has no path to; the row
    /// holds the core output of the node's propagation announce. Fault: the
    /// client node holds no link slot (`max_links = Some(0)`), so
    /// `NodeCore::connect` refuses (`TableFull`) and PC:679-681 returns
    /// `LinkUnavailable`.
    AnnounceAtLinkCap,
    /// A full drain against a reference node; the row holds the client core
    /// output carrying the `nth` event `pick` matches. Fault: the node closes
    /// the link and the client core processes its LINKCLOSE before the
    /// router sees the held output (the row-5 patch's mechanism), so
    /// `identify` and `submit_mailbox_request` refuse with
    /// `LinkUnavailable`. The `LinkClosed` that follows is not fed: a state
    /// that only it would move on fails (iii).
    DrainWithLinkClosedAtNode { nth: usize },
}

struct Row {
    id: &'static str,
    site: &'static str,
    /// The client state when the probed call starts.
    entry: PropagationClientState,
    stage: Stage,
    drive: Drive,
    /// The core event the row is about; its link id is the one closed.
    pick: fn(&NodeEvent) -> bool,
    /// Feed only the picked events of the held output (one site per row),
    /// instead of the whole output.
    feed_only_picked: bool,
    /// What the product writes before the row's `?`; (i) checks it.
    before_error: BeforeError,
}

/// The output a row's product code writes before its error site, which (i)
/// requires the caller to have. Read off the product, per row:
///
/// - connect-after-announce: nothing. The transport records the node
///   (`remember_announce`, PC:991, written at PC:505) and pushes
///   `NodeAnnounced` (PC:992-994) before PC:1000. The record is transport
///   state: it is written before the `?` and survives the `Err`, so it is
///   not output that reaches the caller, and (i) is only "no `Err`" for this
///   row. The runtime's only use of `NodeAnnounced` is the move to
///   `LinkEstablishing` (PR:408-413), which the design forbids when no link
///   was started ("same, if step 2 carried the output on naively":
///   LinkEstablishing with no deadline is moved on by nothing); the state is
///   (iii)'s.
/// - connect-after-path-found: nothing; `connect_or_ask` (PC:1008) is the
///   first write of the transport arm, and the runtime's arm (PR:320-335)
///   runs only after the transport returned.
/// - identify: `PropagationSyncState(LinkEstablished)` (PR:705, before
///   PR:706).
/// - get-request: nothing router-visible; between the list answer and
///   PR:802 the runtime writes no output (PR:736-795), and the transport's
///   `ResponseReceived` arm writes only its own event (PC:1043-1055).
/// - acknowledge: `MessageReceived` for the download (`deliver_unstamped`,
///   PR:841, before PR:859-865), booked only with it.
///
/// No row merges core packets before its `?`: identify's first core write
/// is the failing call (PR:706), get-request's and acknowledge's are the
/// failing `submit_mailbox_request` (PR:796, PR:859), `deliver_unstamped`
/// holds the node only by shared reference (PR:841) and writes no packet,
/// and the connect arms' first core write is `connect_or_ask` (PC:1000,
/// PC:1008). `packets` is therefore false in every row today; the probe keeps
/// the core actions so a row that gains such a write can require them.
#[derive(Clone, Copy)]
struct BeforeError {
    sync_states: &'static [PropagationClientState],
    message_received: bool,
    packets: bool,
}

const NOTHING_BEFORE_ERROR: BeforeError = BeforeError {
    sync_states: &[],
    message_received: false,
    packets: false,
};

fn is_announce(event: &NodeEvent) -> bool {
    matches!(event, NodeEvent::AnnounceReceived { .. })
}

fn is_path_found(event: &NodeEvent) -> bool {
    matches!(event, NodeEvent::PathFound { .. })
}

fn is_link_up(event: &NodeEvent) -> bool {
    matches!(
        event,
        NodeEvent::LinkEstablished {
            is_initiator: true,
            ..
        }
    )
}

fn is_response(event: &NodeEvent) -> bool {
    matches!(event, NodeEvent::ResponseReceived { .. })
}

fn rows() -> Vec<Row> {
    vec![
        Row {
            id: "connect-after-announce",
            site: "PC:1005",
            entry: PropagationClientState::PathRequested,
            stage: Stage::Connect,
            drive: Drive::AnnounceAtLinkCap,
            pick: is_announce,
            feed_only_picked: true,
            before_error: NOTHING_BEFORE_ERROR,
        },
        Row {
            id: "connect-after-path-found",
            site: "PC:1013",
            entry: PropagationClientState::PathRequested,
            stage: Stage::Connect,
            drive: Drive::AnnounceAtLinkCap,
            pick: is_path_found,
            feed_only_picked: true,
            before_error: NOTHING_BEFORE_ERROR,
        },
        Row {
            id: "identify",
            site: "PR:706",
            entry: PropagationClientState::LinkEstablishing,
            stage: Stage::Identify,
            drive: Drive::DrainWithLinkClosedAtNode { nth: 1 },
            pick: is_link_up,
            feed_only_picked: false,
            before_error: BeforeError {
                sync_states: &[PropagationClientState::LinkEstablished],
                ..NOTHING_BEFORE_ERROR
            },
        },
        Row {
            id: "get-request",
            site: "PR:802",
            entry: PropagationClientState::RequestSent,
            stage: Stage::GetRequest,
            drive: Drive::DrainWithLinkClosedAtNode { nth: 1 },
            pick: is_response,
            feed_only_picked: false,
            before_error: NOTHING_BEFORE_ERROR,
        },
        // Row 5 of the inventory (the row-5 patch): the download answer is
        // handled on a link the node no longer holds. Its expectation, from
        // the patch: "Nothing may be booked as delivered whose
        // `MessageReceived` the caller does not get", and the caller gets
        // `MessageReceived` for the message (checked in (i), through
        // `before_error.message_received`).
        Row {
            id: "acknowledge",
            site: "PR:865",
            entry: PropagationClientState::Receiving,
            stage: Stage::Acknowledge,
            drive: Drive::DrainWithLinkClosedAtNode { nth: 2 },
            pick: is_response,
            feed_only_picked: false,
            before_error: BeforeError {
                message_received: true,
                ..NOTHING_BEFORE_ERROR
            },
        },
    ]
}

/// What one probed call left behind.
struct Probe {
    entry: Option<PropagationClientState>,
    errors: Vec<RouterError>,
    /// Router events of the probed call.
    events: Vec<RouterEvent>,
    /// Core actions (packets) of the probed call.
    actions: Vec<Action>,
    /// Everything the app got in this round before the call, plus `events`.
    round: Vec<RouterEvent>,
    state: Option<PropagationClientState>,
    deadline: Option<u64>,
    booked: bool,
    /// Ticks of the lasting fault after the probed call (see
    /// [`tick_lasting_fault`]); 0 when the row ran without its fault.
    ticks: usize,
    /// Error reports for the row's stage ([`is_error_report_for_stage`]) in
    /// the router output of those ticks. The probed call's own reports are
    /// counted from `events`.
    tick_reports: usize,
    /// Attempts at the row's site from the probed call on, counted as
    /// [`is_attempt`] defines them.
    attempts: usize,
    /// Of `attempts`, those seen in the second half of the window.
    late_attempts: usize,
    /// The client state at the end of the window (right after the probed
    /// call when no window ran); the end-of-window clause of (iii).
    end_state: Option<PropagationClientState>,
    /// The earliest `next_deadline_ms` the last call's core and router
    /// outputs asked for, the deadline the next tick of the window steps to.
    wake: Option<u64>,
    /// (vi): the window's steps clamped to the driver's floor
    /// ([`WindowClock`]).
    floor_wakes: usize,
    /// (vi): the window reached [`MAX_WINDOW_TICKS`] before it covered
    /// [`LASTING_FAULT_WINDOW_MS`].
    tick_cap: bool,
}

/// The host driver's floor and ceiling on one re-arm of its timer, in ms:
/// `delta.clamp(1, 1000)`, and 1000 ms when no deadline was asked for
/// (`leviculum-std/src/driver/mod.rs`, the re-arm after `merged_next_deadline`).
const DRIVER_MIN_STEP_MS: u64 = 1;
const DRIVER_MAX_STEP_MS: u64 = 1000;

/// The core clock (v)'s window covers after the probed call: twice the
/// default path wait (`PROPAGATION_PATH_TIMEOUT_MS`, 14 s), 28 s. The path
/// wait is the longest horizon any row's attempts have: the connect rows'
/// client sits in `PathRequested` whose deadline (`path_deadline_ms`, set by
/// `request_messages_from_propagation_node`, PR:1778-1779) ends the wait at
/// most 14 s after the probed call, and the link rows' client is out of
/// `PathRequested`, where `tick_client` does nothing (PR:987-989). So the
/// second half of the window starts after every horizon, and an attempt in
/// it is one no retry or backoff of the stage bounds. A tick books the dials
/// it made at its own clock value; a dial at exactly window start + 14 s is
/// in the first half, one later is late.
const LASTING_FAULT_WINDOW_MS: u64 = 2 * PROPAGATION_PATH_TIMEOUT_MS;

/// Hard cap on the ticks of one window. At the driver's ceiling the window
/// takes 28 ticks; a router that keeps asking for a deadline at or before
/// now drives the host at its 1 ms floor and would need 28 000. Reaching the
/// cap ends the window and fails (vi), instead of hanging the test.
const MAX_WINDOW_TICKS: usize = 20_000;

/// The step a host takes from `now` to the router's `wake`, with the
/// driver's floor and ceiling.
fn driver_step(now: u64, wake: Option<u64>) -> u64 {
    wake.map_or(DRIVER_MAX_STEP_MS, |deadline| {
        deadline
            .saturating_sub(now)
            .clamp(DRIVER_MIN_STEP_MS, DRIVER_MAX_STEP_MS)
    })
}

/// Merge one router output's deadline into the call's wake: the earliest
/// deadline the call's outputs asked for, as `TickOutput::merge` and the
/// driver's `merged_next_deadline` take it. In the oracle's rows the core
/// never asks earlier than the router (measured 2026-12-21: the counts are
/// equal with and without the core merges in [`tick_lasting_fault`]), so
/// `lv1412_oracle_merge_deadline_takes_the_earlier_of_router_and_core`
/// guards this body, and
/// `lv1412_oracle_a_core_deadline_before_the_routers_is_woken_for` the
/// calls on core outputs in [`tick_lasting_fault`] — all three together.
/// Measured by deletion (pass logs of orders 2628 and 2629, 2026-12-22):
/// each single call, and each pair of them, can be dropped with the test
/// green; only dropping all three turns it red.
fn merge_deadline(wake: &mut Option<u64>, deadline: Option<u64>) {
    if let Some(deadline) = deadline {
        *wake = Some(wake.map_or(deadline, |earlier| earlier.min(deadline)));
    }
}

/// (vi)'s bound on the floor wakes of one window. The router's designed
/// "tick me at once" costs one floor wake per input; the Err-then-event
/// double of audit 2618 (finding 2) costs two. The capped-dial spin of the
/// 2615 head cost 7001 (measured counts in the module doc, (vi)).
const FLOOR_WAKE_LIMIT: usize = 8;

/// The clock of (v)'s and (vi)'s window, as the host driver runs it: each
/// step goes from `now` to the merged deadline of the last tick with the
/// driver's floor and ceiling ([`driver_step`]). A step whose deadline is at
/// or before `now` is clamped to the 1 ms floor and counted as a floor wake.
/// The window ends once it covers [`LASTING_FAULT_WINDOW_MS`] from its start,
/// or at `cap` ticks, which sets `capped`.
struct WindowClock {
    now: u64,
    end: u64,
    cap: usize,
    ticks: usize,
    floor_wakes: usize,
    capped: bool,
}

impl WindowClock {
    fn new(start: u64, cap: usize) -> Self {
        Self {
            now: start,
            end: start + LASTING_FAULT_WINDOW_MS,
            cap,
            ticks: 0,
            floor_wakes: 0,
            capped: false,
        }
    }

    /// Advance to the next tick, woken by `merged_deadline`. Returns whether
    /// a tick runs at the new `now`; `false` once the window is covered or
    /// the cap is reached.
    fn step(&mut self, merged_deadline: Option<u64>) -> bool {
        if self.now >= self.end {
            return false;
        }
        if self.ticks == self.cap {
            self.capped = true;
            return false;
        }
        if merged_deadline.is_some_and(|deadline| deadline <= self.now) {
            self.floor_wakes += 1;
        }
        self.now += driver_step(self.now, merged_deadline);
        self.ticks += 1;
        true
    }
}

/// Whether `event`, seen by the oracle from the probed call on, is one
/// attempt at the row's site:
///
/// - connect rows: a `NodeEvent::LinkRefused` for the propagation node. The
///   core emits one for every `NodeCore::connect` its link cap refuses
///   (`log_link_refused`, `leviculum-core/src/node/link_management.rs`),
///   and the transport's `connect` (PC:679-681) is the only dial to that node.
///   The event surfaces with the core's next drain. A dial inside the window
///   is counted in the tick that made it, because [`tick_lasting_fault`]
///   drains the core again at the same clock value; the probed call's own
///   dial, made before the window, is counted at the first tick.
/// - link rows: a fed node event `pick` matches. Each one reaches the row's
///   site once: the initiator's `LinkEstablished` reaches `identify` (PR:425
///   -> PR:706), the List answer the get request (PR:447 -> PR:802), the Get
///   answer the acknowledgement (PR:450 -> PR:865). With the link closed at
///   the node, nothing else reaches those sites.
fn is_attempt(row: &Row, event: &NodeEvent, node: &DestinationHash) -> bool {
    match row.drive {
        Drive::AnnounceAtLinkCap => matches!(
            event,
            NodeEvent::LinkRefused { destination_hash, .. } if destination_hash == node
        ),
        Drive::DrainWithLinkClosedAtNode { .. } => (row.pick)(event),
    }
}

fn select_and_request(pair: &mut MailboxPair) -> Vec<Vec<u8>> {
    let selected = pair
        .client
        .router
        .set_outbound_propagation_node(
            &mut pair.client.node,
            Some(pair.server.propagation_destination),
        )
        .expect("select propagation node");
    let mut to_server = pair.client.absorb_router(selected);
    let requested = pair
        .client
        .router
        .request_messages_from_propagation_node(&mut pair.client.node, None)
        .expect("request mailbox");
    to_server.extend(pair.client.absorb_router(requested));
    to_server
}

fn announce_packets(server: &mut MailboxServer) -> Vec<Vec<u8>> {
    let announce = server
        .node
        .announce_destination(
            &server.propagation_destination,
            Some(&propagation_announce()),
        )
        .expect("announce propagation node");
    take_packets(announce.actions)
}

/// The client asks for a path, then hears the node's announce; returns the
/// core output of that announce, unhandled by the router.
fn hold_announce(pair: &mut MailboxPair, faulted: bool) -> TickOutput {
    let builder = if faulted {
        NodeCoreBuilder::new().max_links(Some(0))
    } else {
        NodeCoreBuilder::new()
    };
    let (client, clock) = mailbox_client_on(PropagationClientConfig::default(), builder);
    pair.client = client;
    pair.client_clock = clock;
    let _ = select_and_request(pair);
    let mut held = TickOutput::default();
    for packet in announce_packets(&mut pair.server) {
        held.merge(pair.client.node.handle_packet(InterfaceId(0), &packet));
    }
    held
}

/// Drain against a reference node and hold back the client core output
/// that carries the `nth` event `pick` matches (the row-5 patch's loop).
fn hold_in_drain(pair: &mut MailboxPair, pick: fn(&NodeEvent) -> bool, nth: usize) -> TickOutput {
    pair.server.reference_node = true;
    let announce = announce_packets(&mut pair.server);
    pump(&mut pair.client, &mut pair.server, Vec::new(), announce);
    let mut to_server = select_and_request(pair);
    let mut to_client: Vec<Vec<u8>> = Vec::new();
    let mut seen = 0;
    for _ in 0..512 {
        if !to_server.is_empty() {
            to_client.extend(pair.server.receive(core::mem::take(&mut to_server)));
        }
        for packet in core::mem::take(&mut to_client) {
            let core = pair.client.node.handle_packet(InterfaceId(0), &packet);
            seen += core.events.iter().filter(|event| pick(event)).count();
            if seen >= nth {
                return core;
            }
            to_server.extend(pair.client.absorb_core(core));
        }
        if to_server.is_empty() && to_client.is_empty() {
            break;
        }
    }
    panic!("the drain never produced event {nth} of the row");
}

/// The node closes `link_id`; the client core processes the LINKCLOSE. The
/// client core's output (its `LinkClosed`) is returned unfed.
fn close_link_at_node(pair: &mut MailboxPair, held: &mut TickOutput, link_id: LinkId) {
    // What the client core already sent goes out first (the RTT packet
    // that activates the node's side of a fresh link); the node's replies
    // are lost with the link.
    let _ = pair
        .server
        .receive(take_packets(core::mem::take(&mut held.actions)));
    let close = pair.server.node.close_link(&link_id);
    for packet in take_packets(close.actions) {
        let _unfed = pair.client.node.handle_packet(InterfaceId(0), &packet);
    }
    assert!(
        !pair
            .client
            .node
            .link(&link_id)
            .is_some_and(|link| link.is_active()),
        "the fault took: the client node no longer holds the link as active"
    );
}

fn picked_link(held: &TickOutput, pick: fn(&NodeEvent) -> bool) -> LinkId {
    held.events
        .iter()
        .find_map(|event| match event {
            NodeEvent::LinkEstablished { link_id, .. }
            | NodeEvent::ResponseReceived { link_id, .. }
                if pick(event) =>
            {
                Some(*link_id)
            }
            _ => None,
        })
        .expect("the held output carries the row's link event")
}

fn run_row(row: &Row, faulted: bool) -> (MailboxPair, Probe) {
    run_row_with_cap(row, faulted, MAX_WINDOW_TICKS)
}

/// [`run_row`] with the window's tick cap as a parameter, so a test can cut
/// the window short and see `tick_cap` set by the run itself.
fn run_row_with_cap(row: &Row, faulted: bool, tick_cap: usize) -> (MailboxPair, Probe) {
    let mut pair = mailbox_pair();
    let mut held = match row.drive {
        Drive::AnnounceAtLinkCap => hold_announce(&mut pair, faulted),
        Drive::DrainWithLinkClosedAtNode { nth } => {
            let mut held = hold_in_drain(&mut pair, row.pick, nth);
            if faulted {
                let link_id = picked_link(&held, row.pick);
                close_link_at_node(&mut pair, &mut held, link_id);
            }
            held
        }
    };
    assert!(
        held.events.iter().any(|event| (row.pick)(event)),
        "row {}: the held output carries the row's event",
        row.id
    );
    let held_deadline = held.next_deadline_ms;
    let entry = pair.client.router.propagation_client_state();
    let mut events: VecDeque<NodeEvent> = core::mem::take(&mut held.events)
        .into_iter()
        .filter(|event| !row.feed_only_picked || (row.pick)(event))
        .collect();
    let node = pair.server.propagation_destination;
    let mut attempts = 0;
    let mut errors = Vec::new();
    let mut out_events = Vec::new();
    let mut actions = Vec::new();
    let mut deadlines = Vec::new();
    while let Some(event) = events.pop_front() {
        attempts += usize::from(is_attempt(row, &event, &node));
        match pair
            .client
            .router
            .handle_event(&mut pair.client.node, &event)
        {
            Ok(output) => {
                deadlines.push(output.core.next_deadline_ms);
                out_events.extend(output.events);
                actions.extend(output.core.actions);
                events.extend(output.core.events);
            }
            Err(error) => errors.push(error),
        }
    }
    let mut round = pair.client.events.clone();
    round.extend(out_events.iter().cloned());
    let state = pair.client.router.propagation_client_state();
    let mut probe = Probe {
        entry,
        errors,
        events: out_events,
        actions,
        round,
        state,
        deadline: pair
            .client
            .router
            .propagation
            .as_ref()
            .and_then(|runtime| runtime.next_deadline()),
        booked: pair.client.router.has_message(&pair.server.fresh)
            && pair
                .client
                .router
                .delivered_ids
                .contains_key(&pair.message_id),
        ticks: 0,
        tick_reports: 0,
        attempts,
        late_attempts: 0,
        end_state: state,
        wake: None,
        floor_wakes: 0,
        tick_cap: false,
    };
    // The held core output's own deadline is part of the probed call's
    // wake, as the window merges every core output's deadline.
    merge_deadline(&mut probe.wake, held_deadline);
    for deadline in deadlines {
        merge_deadline(&mut probe.wake, deadline);
    }
    if faulted {
        tick_lasting_fault(&mut pair, row, &mut probe, tick_cap);
    }
    (pair, probe)
}

/// Bound on the core drains at one clock value in one tick of
/// [`tick_lasting_fault`]: an event that feeds an event forever is a defect
/// the oracle names instead of hanging on it.
const MAX_SAME_CLOCK_DRAINS: usize = 16;

/// (v)'s and (vi)'s window: the fault stays (the link cap, or the link the
/// node closed), and the client runs as a host's driver runs it: each tick
/// advances the core clock to the deadline the router's last call asked for
/// (`output.core.next_deadline_ms`, the earliest over the call's outputs),
/// with the driver's floor and ceiling ([`driver_step`]), until the window
/// covers [`LASTING_FAULT_WINDOW_MS`] of core clock or reaches `tick_cap`
/// ticks ([`MAX_WINDOW_TICKS`] for every row). A tick is the core's
/// `handle_timeout`, then the router's public `tick` (which runs
/// `tick_client`), every node event of
/// either fed back to the router. After the router's `tick` and after each
/// round of fed events the core is drained again at the same clock value
/// until it holds no event, so a refused dial is counted in the tick that
/// made it. Every core and router output of the tick merges its deadline
/// into the tick's wake; the [`WindowClock`] steps to it and counts the
/// floor wakes (vi) checks.
/// Packets the client sends are lost. The fields (i) to (iv) read right after
/// the probed call were taken before; the window adds the counts of (v) and
/// (vi) and the end state of (iii).
fn tick_lasting_fault(pair: &mut MailboxPair, row: &Row, probe: &mut Probe, tick_cap: usize) {
    let node = pair.server.propagation_destination;
    let start = pair.client_clock.get();
    let mut clock = WindowClock::new(start, tick_cap);
    let mut wake = probe.wake;
    while clock.step(wake) {
        let now = clock.now;
        pair.client_clock.set(now);
        wake = None;
        // The host's wake is `merged_next_deadline` of the core's own
        // deadline and the router's (`leviculum-std/src/driver/mod.rs`,
        // `merged_next_deadline`, and its call before the re-arm
        // `delta.clamp(1, 1000)`); that function is private to the std
        // crate, so [`merge_deadline`] takes the same minimum here, over the
        // core's `handle_timeout` outputs and every router output.
        let mut core = pair.client.node.handle_timeout();
        merge_deadline(&mut wake, core.next_deadline_ms);
        let mut events: Vec<RouterEvent> = Vec::new();
        if let Ok(ticked) = pair.client.router.tick(&mut pair.client.node) {
            merge_deadline(&mut wake, ticked.core.next_deadline_ms);
            events.extend(ticked.events);
            core.merge(ticked.core);
        }
        // A dial the core refuses leaves its `LinkRefused` in the core, not
        // in the output of the call that dialled (PC:679-681 maps the refusal
        // to an `Err`; since order 2631 `router.tick` books it as a `Connect`
        // report and returns `Ok`). The core is
        // drained again at the same clock value, after `router.tick` and
        // after each round of fed events, until it holds no event, so every
        // refused dial is booked in the tick that made it.
        let drained = pair.client.node.handle_timeout();
        merge_deadline(&mut wake, drained.next_deadline_ms);
        core.merge(drained);
        let mut pending: VecDeque<NodeEvent> = core.events.into();
        let mut attempts = 0;
        let mut drains = 0;
        loop {
            while let Some(event) = pending.pop_front() {
                attempts += usize::from(is_attempt(row, &event, &node));
                if let Ok(output) = pair
                    .client
                    .router
                    .handle_event(&mut pair.client.node, &event)
                {
                    merge_deadline(&mut wake, output.core.next_deadline_ms);
                    events.extend(output.events);
                    pending.extend(output.core.events);
                }
            }
            let drained = pair.client.node.handle_timeout();
            merge_deadline(&mut wake, drained.next_deadline_ms);
            if drained.events.is_empty() {
                break;
            }
            drains += 1;
            assert!(
                drains < MAX_SAME_CLOCK_DRAINS,
                "row {}: the core still holds events after {drains} drains at one clock value",
                row.id
            );
            pending.extend(drained.events);
        }
        probe.attempts += attempts;
        if now > start + PROPAGATION_PATH_TIMEOUT_MS {
            probe.late_attempts += attempts;
        }
        probe.tick_reports += events
            .iter()
            .filter(|event| is_error_report_for_stage(event, row.stage))
            .count();
    }
    probe.ticks = clock.ticks;
    probe.floor_wakes = clock.floor_wakes;
    probe.tick_cap = clock.capped;
    probe.wake = wake;
    probe.end_state = pair.client.router.propagation_client_state();
}

/// The properties `row` fails. A `mutant` names one property whose check is
/// replaced by one that checks nothing.
fn failing(
    row: &Row,
    probe: &Probe,
    message_id: &[u8; 32],
    mutant: Option<Property>,
) -> BTreeSet<Property> {
    let received = probe.events.iter().any(
        |event| matches!(event, RouterEvent::MessageReceived(message) if message.message_id == *message_id),
    );
    let link_setup = row.stage != Stage::Connect;
    let holds = |property: Property| -> bool {
        if mutant == Some(property) {
            return true;
        }
        match property {
            Property::One => {
                let before = row.before_error;
                probe.errors.is_empty()
                    && before.sync_states.iter().all(|state| {
                        probe.events.iter().any(|event| {
                            matches!(
                                event,
                                RouterEvent::PropagationSyncState(status)
                                    if status.state == *state
                            )
                        })
                    })
                    && (!before.message_received || (received && probe.booked))
                    && (!before.packets || !probe.actions.is_empty())
            }
            Property::Two => {
                probe
                    .events
                    .iter()
                    .filter(|event| is_error_report_for_stage(event, row.stage))
                    .count()
                    == 1
            }
            Property::Three if link_setup => {
                probe.state.is_some_and(is_end_state)
                    && probe
                        .events
                        .iter()
                        .filter(|event| is_round_end_with_link_up(event))
                        .count()
                        == 1
            }
            // Right after the probed call: `PathRequested` with a deadline.
            // At the end of the window, after the path deadline passed: an
            // end state (`NoPath`, or a round end); a client still in
            // `LinkEstablishing` (with no link, under the cap) or in
            // `PathRequested` fails.
            Property::Three => {
                probe.state == Some(PropagationClientState::PathRequested)
                    && probe.deadline.is_some()
                    && probe.end_state.is_some_and(is_end_state)
            }
            Property::Four => {
                !link_setup
                    || probe.round.iter().any(|event| {
                        matches!(
                            event,
                            RouterEvent::PropagationSyncState(status)
                                if status.state == PropagationClientState::LinkEstablished
                        )
                    })
            }
            Property::Five => {
                let reports = probe
                    .events
                    .iter()
                    .filter(|event| is_error_report_for_stage(event, row.stage))
                    .count()
                    + probe.tick_reports;
                reports <= probe.attempts && probe.late_attempts == 0
            }
            Property::Six => probe.floor_wakes <= FLOOR_WAKE_LIMIT && !probe.tick_cap,
        }
    };
    Property::ALL
        .into_iter()
        .filter(|property| !holds(*property))
        .collect()
}

fn register_line(row: &Row, failing: &BTreeSet<Property>) -> String {
    let names: Vec<&str> = failing.iter().map(|property| property.name()).collect();
    format!(
        "{} site={} state={:?} fails={} LV-1412",
        row.id,
        row.site,
        row.entry,
        names.join(",")
    )
}

fn register_lines(text: &str) -> BTreeSet<String> {
    text.lines()
        .map(str::trim)
        .filter(|line| !line.is_empty() && !line.starts_with('#'))
        .map(String::from)
        .collect()
}

/// Every row probed with its fault: (row, probe, message id).
fn probe_all() -> Vec<(Row, Probe, [u8; 32])> {
    rows()
        .into_iter()
        .map(|row| {
            let (pair, probe) = run_row(&row, true);
            assert_eq!(
                probe.entry,
                Some(row.entry),
                "row {}: driven from the state it names",
                row.id
            );
            // (v)'s counter works: the probed call's own attempt is seen,
            // so "reports <= attempts" is no comparison against a counter
            // that never counts.
            assert!(
                probe.attempts >= 1 && probe.ticks >= 1,
                "row {}: (v) counts the probed call's attempt over its ticks: \
                 attempts={} ticks={}",
                row.id,
                probe.attempts,
                probe.ticks
            );
            (row, probe, pair.message_id)
        })
        .collect()
}

fn measured_lines(probes: &[(Row, Probe, [u8; 32])], mutant: Option<Mutant>) -> BTreeSet<String> {
    probes
        .iter()
        .filter_map(|(row, probe, message_id)| {
            let failing = match mutant {
                None => failing(row, probe, message_id, None),
                Some(Mutant::Property(property)) => failing(row, probe, message_id, Some(property)),
                Some(Mutant::Swallow) => failing(row, &swallow(probe), message_id, None),
                Some(Mutant::ReportsEveryTick) => {
                    failing(row, &reports_every_tick(probe), message_id, None)
                }
            };
            (!failing.is_empty()).then(|| register_line(row, &failing))
        })
        .collect()
}

fn mutant_from_env() -> Option<Mutant> {
    mutant_named(std::env::var("LV1412_ORACLE_MUTANT").ok().as_deref())
}

/// The mutant a name selects; no name, no mutant. A name that selects
/// nothing panics, so a mistyped mutant run is red, not a green run of the
/// unmutated oracle.
fn mutant_named(wanted: Option<&str>) -> Option<Mutant> {
    let wanted = wanted?;
    let found = if wanted == "swallow" {
        Some(Mutant::Swallow)
    } else if wanted == Property::Five.name() {
        Some(Mutant::ReportsEveryTick)
    } else {
        Property::ALL
            .into_iter()
            .find(|property| property.name() == wanted)
            .map(Mutant::Property)
    };
    assert!(
        found.is_some(),
        "LV1412_ORACLE_MUTANT={wanted:?} names no mutant; known: i, ii, iii, iv, v, vi, swallow"
    );
    found
}

fn describe(probes: &[(Row, Probe, [u8; 32])]) -> String {
    let mut text = String::new();
    for (row, probe, _) in probes {
        text.push_str(&format!(
            "  {}: errors={:?} state={:?} deadline={:?} core_actions={} \
             ticks={} tick_reports={} attempts={} late_attempts={} end_state={:?} \
             floor_wakes={} tick_cap={} events={:?}\n",
            row.id,
            probe.errors,
            probe.state,
            probe.deadline,
            probe.actions.len(),
            probe.ticks,
            probe.tick_reports,
            probe.attempts,
            probe.late_attempts,
            probe.end_state,
            probe.floor_wakes,
            probe.tick_cap,
            probe
                .events
                .iter()
                .map(|event| format!("{event:?}"))
                .map(|text| text.chars().take(80).collect::<String>())
                .collect::<Vec<_>>()
        ));
    }
    text
}

/// LV-1412 oracle: the rows today's code fails are exactly the register.
/// `LV1412_ORACLE_MUTANT=<i|ii|iii|iv|vi>` replaces that property's check by
/// one that checks nothing; each turns this test red while the property
/// fails in at least one row. `LV1412_ORACLE_MUTANT=swallow` empties each
/// probe's errors and events instead (see [`swallow`]), and
/// `LV1412_ORACLE_MUTANT=v` reports once per tick of the lasting fault (see
/// [`reports_every_tick`]), which fails (v) in every row.
#[test]
fn lv1412_oracle_failing_rows_equal_the_register() {
    let probes = probe_all();
    let measured = measured_lines(&probes, mutant_from_env());
    let registered = register_lines(REGISTER);
    let missing: Vec<&String> = measured.difference(&registered).collect();
    let healed: Vec<&String> = registered.difference(&measured).collect();
    assert!(
        missing.is_empty() && healed.is_empty(),
        "LV-1412 oracle differs from its register\n\
         failing, not in the register:\n{}\n\
         in the register, not failing (remove the line):\n{}\n\
         probes:\n{}",
        missing
            .iter()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        healed
            .iter()
            .map(|line| format!("  {line}"))
            .collect::<Vec<_>>()
            .join("\n"),
        describe(&probes),
    );
}

/// The tick count of a hand-built probe: the window at the driver's ceiling,
/// one tick a second over [`LASTING_FAULT_WINDOW_MS`].
const HAND_BUILT_TICKS: usize = (LASTING_FAULT_WINDOW_MS / DRIVER_MAX_STEP_MS) as usize;

/// A probe that fails every property a row can fail: an `Err`, no output,
/// a state that is neither an end state nor `PathRequested` (right after the
/// call and at the end of the window), no deadline, nothing booked, no
/// `LinkEstablished` in the round, and a deadline in the past. (iv) applies to
/// the link-setup rows only, so a connect row cannot fail it.
fn probe_failing_everything() -> Probe {
    Probe {
        entry: None,
        errors: vec![RouterError::PropagationNodeUnavailable],
        events: Vec::new(),
        actions: Vec::new(),
        round: Vec::new(),
        state: Some(PropagationClientState::LinkEstablishing),
        deadline: None,
        booked: false,
        ticks: HAND_BUILT_TICKS,
        tick_reports: 1,
        attempts: 0,
        late_attempts: 0,
        end_state: Some(PropagationClientState::LinkEstablishing),
        wake: None,
        floor_wakes: FLOOR_WAKE_LIMIT + 1,
        tick_cap: false,
    }
}

/// The properties a row can fail at all.
fn applicable(row: &Row) -> BTreeSet<Property> {
    Property::ALL
        .into_iter()
        .filter(|property| *property != Property::Four || row.stage != Stage::Connect)
        .collect()
}

/// Each property's check bites: against a probe that fails every property
/// the row can fail, the mutant of a property removes exactly that property
/// from the row's failing set, and nothing else.
///
/// The probe is built by hand, not taken from the live register, so this
/// test does not depend on which rows today's code fails: it stays green
/// when a fix makes a property hold in every row, and with an empty
/// register. Its earlier form compared the mutants' measured set with the
/// register: that was meaningful only while
/// `lv1412_oracle_failing_rows_equal_the_register` was green, it had no red
/// state with an empty register, and it went red when a fix healed a
/// property in every row. The same limits still hold for the mutant runs
/// against the live probes (`LV1412_ORACLE_MUTANT`, on the register test):
/// they mean something only while the register test is green, and only for
/// a property that fails in at least one row.
#[test]
fn lv1412_oracle_each_property_mutant_flips_a_hand_built_probe() {
    let probe = probe_failing_everything();
    let message_id = [0u8; 32];
    let mut flipped: BTreeSet<Property> = BTreeSet::new();
    for row in rows() {
        let expected = applicable(&row);
        assert_eq!(
            failing(&row, &probe, &message_id, None),
            expected,
            "row {}: the hand-built probe fails every applicable property",
            row.id
        );
        for property in expected.iter().copied() {
            let mut without = expected.clone();
            without.remove(&property);
            assert_eq!(
                failing(&row, &probe, &message_id, Some(property)),
                without,
                "row {}: mutant ({}) flips exactly its own property",
                row.id,
                property.name()
            );
            flipped.insert(property);
        }
    }
    assert_eq!(
        flipped,
        Property::ALL.into_iter().collect::<BTreeSet<_>>(),
        "every property has a row whose mutant flips it"
    );
}

/// A hand-built probe with no `Err` and no output at all; the clause tests
/// below add exactly the output their twin needs.
fn probe_without_err_or_output() -> Probe {
    Probe {
        entry: None,
        errors: Vec::new(),
        events: Vec::new(),
        actions: Vec::new(),
        round: Vec::new(),
        state: Some(PropagationClientState::TransferFailed),
        deadline: None,
        booked: false,
        ticks: HAND_BUILT_TICKS,
        tick_reports: 0,
        attempts: 1,
        late_attempts: 0,
        end_state: Some(PropagationClientState::TransferFailed),
        wake: None,
        floor_wakes: 0,
        tick_cap: false,
    }
}

fn row_named(id: &str) -> Row {
    rows()
        .into_iter()
        .find(|row| row.id == id)
        .expect("the row exists")
}

/// The `sync_states` clause of (i) decides (i) on its own: the identify row
/// requires the `LinkEstablished` status written before its error. A probe
/// with no `Err` that lacks only that status fails (i); its twin with the
/// status does not.
#[test]
fn lv1412_oracle_missing_sync_state_alone_fails_property_one() {
    let row = row_named("identify");
    assert_eq!(
        row.before_error.sync_states,
        &[PropagationClientState::LinkEstablished]
    );
    let message_id = [0u8; 32];
    let without = probe_without_err_or_output();
    assert!(
        failing(&row, &without, &message_id, None).contains(&Property::One),
        "no Err and no LinkEstablished status must fail (i)"
    );
    let with = Probe {
        events: vec![sync_state(PropagationClientState::LinkEstablished)],
        ..probe_without_err_or_output()
    };
    assert!(
        !failing(&row, &with, &message_id, None).contains(&Property::One),
        "no Err and the LinkEstablished status passes (i)"
    );
}

/// The `message_received` clause of (i) decides (i) on its own: the
/// acknowledge row requires the download's `MessageReceived`, and nothing
/// booked as delivered that the caller did not get. A probe with no `Err`
/// that lacks only the event fails (i), and so does one that has the event
/// but did not book it; the twin with both does not.
#[test]
fn lv1412_oracle_missing_message_received_alone_fails_property_one() {
    let row = row_named("acknowledge");
    assert!(row.before_error.message_received);
    let (pair, control) = run_row(&row, false);
    let received = control
        .events
        .iter()
        .find(|event| {
            matches!(event, RouterEvent::MessageReceived(message)
                if message.message_id == pair.message_id)
        })
        .cloned()
        .expect("the control run receives the download");
    let not_received = Probe {
        booked: true,
        ..probe_without_err_or_output()
    };
    assert!(
        failing(&row, &not_received, &pair.message_id, None).contains(&Property::One),
        "no Err and no MessageReceived must fail (i)"
    );
    let not_booked = Probe {
        events: vec![received.clone()],
        ..probe_without_err_or_output()
    };
    assert!(
        failing(&row, &not_booked, &pair.message_id, None).contains(&Property::One),
        "no Err and an unbooked MessageReceived must fail (i)"
    );
    let with = Probe {
        events: vec![received],
        booked: true,
        ..probe_without_err_or_output()
    };
    assert!(
        !failing(&row, &with, &pair.message_id, None).contains(&Property::One),
        "no Err and the booked MessageReceived passes (i)"
    );
}

/// The `packets` clause of (i) decides (i) on its own. No row sets it today
/// (see [`BeforeError`]), so the test uses a test-local row that does. A
/// probe with no `Err`, no events and no core actions fails (i); its twin
/// with one core action does not.
#[test]
fn lv1412_oracle_missing_packets_alone_fails_property_one() {
    let row = Row {
        before_error: BeforeError {
            packets: true,
            ..NOTHING_BEFORE_ERROR
        },
        ..row_named("connect-after-path-found")
    };
    let message_id = [0u8; 32];
    let without = probe_without_err_or_output();
    assert!(
        failing(&row, &without, &message_id, None).contains(&Property::One),
        "no Err and no core packet must fail (i)"
    );
    let with = Probe {
        actions: vec![Action::SendPacket {
            iface: InterfaceId(0),
            data: vec![0u8; 1],
            peer: None,
        }],
        ..probe_without_err_or_output()
    };
    assert!(
        !failing(&row, &with, &message_id, None).contains(&Property::One),
        "no Err and one core packet passes (i)"
    );
}

/// The "swallow" mutant: a fix that turns the `Err` into `Ok` with an empty
/// output. It empties the probed call's errors and events.
fn swallow(probe: &Probe) -> Probe {
    Probe {
        entry: probe.entry,
        errors: Vec::new(),
        events: Vec::new(),
        actions: probe.actions.clone(),
        round: probe.round[..probe.round.len() - probe.events.len()].to_vec(),
        state: probe.state,
        deadline: probe.deadline,
        booked: probe.booked,
        ticks: probe.ticks,
        tick_reports: probe.tick_reports,
        attempts: probe.attempts,
        late_attempts: probe.late_attempts,
        end_state: probe.end_state,
        wake: probe.wake,
        floor_wakes: probe.floor_wakes,
        tick_cap: probe.tick_cap,
    }
}

/// The "v" mutant: a fix that reports the error once per tick of the lasting
/// fault, whatever the attempts. Everything else of the probe stays.
fn reports_every_tick(probe: &Probe) -> Probe {
    Probe {
        events: probe.events.clone(),
        round: probe.round.clone(),
        errors: probe.errors.clone(),
        actions: probe.actions.clone(),
        tick_reports: probe.ticks,
        ..*probe
    }
}

/// (i) checks the output the product writes before the error site, not only
/// the absence of an `Err`: under "swallow" every row whose product writes
/// router output before its `?` fails (i). Those are identify (the
/// `LinkEstablished` status, PR:705 before PR:706) and acknowledge (the
/// `MessageReceived` of the download, PR:841 before PR:859-865).
///
/// Under "swallow", connect-after-announce, connect-after-path-found and
/// get-request do NOT fail (i): nothing their product writes before the
/// error reaches the caller, so for them (i) is only "no `Err`", and
/// "swallow" removes the `Err`. For connect-after-announce the node record
/// is transport state written by `remember_announce` (PC:991) before the `?`
/// at PC:1000 and kept across the `Err`, so "swallow" cannot take it away
/// (see [`BeforeError`]). The test asserts both halves. Every row still
/// fails at least one property under "swallow".
#[test]
fn lv1412_oracle_swallowed_output_fails_property_one() {
    let writes_before_error = ["identify", "acknowledge"];
    let declared: Vec<&str> = rows()
        .iter()
        .filter(|row| !row.before_error.sync_states.is_empty() || row.before_error.message_received)
        .map(|row| row.id)
        .collect();
    assert_eq!(
        declared, writes_before_error,
        "the rows whose `before_error` names a router event"
    );
    for (row, probe, message_id) in probe_all() {
        let swallowed = swallow(&probe);
        let failing = failing(&row, &swallowed, &message_id, None);
        if writes_before_error.contains(&row.id) {
            assert!(
                failing.contains(&Property::One),
                "row {}: an empty output with no Err passes (i): {:?}",
                row.id,
                failing
            );
        } else {
            assert!(
                !failing.contains(&Property::One),
                "row {}: nothing before its error reaches the caller, so \"swallow\" \
                 passes (i): {:?}",
                row.id,
                failing
            );
        }
        assert!(
            !failing.is_empty(),
            "row {}: \"swallow\" passes the oracle",
            row.id
        );
    }
}

fn sync_state(state: PropagationClientState) -> RouterEvent {
    RouterEvent::PropagationSyncState(PropagationSyncStatus {
        state,
        progress: 0.0,
        transfer_size: None,
    })
}

/// The probe of a row in the shape of the design's fixed outcome. A connect
/// row stays in `PathRequested` with its deadline. A link-setup row ends the
/// round: state `TransferFailed`, exactly one `TransferFailed` status, the
/// output written before the error delivered (the `LinkEstablished` status,
/// the received and booked download), and `LinkEstablished` in the round.
/// No row has an `Err`. `received` is the download's `MessageReceived`.
fn fixed_outcome(row: &Row, received: &RouterEvent) -> Probe {
    if row.stage == Stage::Connect {
        return Probe {
            entry: Some(row.entry),
            errors: Vec::new(),
            events: Vec::new(),
            actions: Vec::new(),
            round: Vec::new(),
            state: Some(PropagationClientState::PathRequested),
            deadline: Some(1),
            booked: false,
            ticks: HAND_BUILT_TICKS,
            tick_reports: 0,
            attempts: 1,
            late_attempts: 0,
            end_state: Some(PropagationClientState::NoPath),
            wake: None,
            floor_wakes: 0,
            tick_cap: false,
        };
    }
    let mut events = Vec::new();
    for state in row.before_error.sync_states {
        events.push(sync_state(*state));
    }
    if row.before_error.message_received {
        events.push(received.clone());
    }
    events.push(sync_state(PropagationClientState::TransferFailed));
    let mut round = vec![sync_state(PropagationClientState::LinkEstablished)];
    round.extend(events.iter().cloned());
    Probe {
        entry: Some(row.entry),
        errors: Vec::new(),
        events,
        actions: Vec::new(),
        round,
        state: Some(PropagationClientState::TransferFailed),
        deadline: None,
        booked: row.before_error.message_received,
        ticks: HAND_BUILT_TICKS,
        tick_reports: 0,
        attempts: 1,
        late_attempts: 0,
        end_state: Some(PropagationClientState::TransferFailed),
        wake: None,
        floor_wakes: 0,
        tick_cap: false,
    }
}

/// A probe in the shape of the design's fixed outcome without its error
/// report fails only (ii): every other property is reachable, and (ii) is
/// decided by the report alone ([`is_error_report_for_stage`]).
#[test]
fn lv1412_oracle_a_fixed_outcome_fails_only_the_error_report() {
    let acknowledge = rows()
        .into_iter()
        .find(|row| row.stage == Stage::Acknowledge)
        .expect("the acknowledge row");
    let (pair, control) = run_row(&acknowledge, false);
    let received = control
        .events
        .iter()
        .find(|event| {
            matches!(event, RouterEvent::MessageReceived(message)
                if message.message_id == pair.message_id)
        })
        .cloned()
        .expect("the control run receives the download");
    for row in rows() {
        let probe = fixed_outcome(&row, &received);
        assert_eq!(
            failing(&row, &probe, &pair.message_id, None),
            BTreeSet::from([Property::Two]),
            "row {}: the fixed outcome fails only (ii)",
            row.id
        );
    }
}

/// The download's `MessageReceived` from a clean run of the acknowledge
/// row, and its message id: the event [`fixed_outcome`] needs.
fn control_download() -> (RouterEvent, [u8; 32]) {
    let acknowledge = row_named("acknowledge");
    let (pair, control) = run_row(&acknowledge, false);
    let received = control
        .events
        .iter()
        .find(|event| {
            matches!(event, RouterEvent::MessageReceived(message)
                if message.message_id == pair.message_id)
        })
        .cloned()
        .expect("the control run receives the download");
    (received, pair.message_id)
}

/// A probe that holds every property of `row`: the fixed outcome with the
/// one error report (ii) asks for.
fn passing_outcome(row: &Row, received: &RouterEvent) -> Probe {
    let mut probe = fixed_outcome(row, received);
    probe.events.push(RouterEvent::PropagationError {
        stage: product_stage(row.stage),
        error: RouterError::PropagationNodeUnavailable,
    });
    probe
}

/// (vi) is a count: a probe that holds every property still holds them all
/// with [`FLOOR_WAKE_LIMIT`] floor wakes, and fails only (vi) with one more.
#[test]
fn lv1412_oracle_one_floor_wake_over_the_limit_alone_fails_property_six() {
    let (received, message_id) = control_download();
    for row in rows() {
        let passing = passing_outcome(&row, &received);
        assert_eq!(
            failing(&row, &passing, &message_id, None),
            BTreeSet::new(),
            "row {}: the passing outcome holds every property",
            row.id
        );
        let at_limit = Probe {
            floor_wakes: FLOOR_WAKE_LIMIT,
            ..passing_outcome(&row, &received)
        };
        assert_eq!(
            failing(&row, &at_limit, &message_id, None),
            BTreeSet::new(),
            "row {}: {FLOOR_WAKE_LIMIT} floor wakes hold (vi)",
            row.id
        );
        let over = Probe {
            floor_wakes: FLOOR_WAKE_LIMIT + 1,
            ..passing_outcome(&row, &received)
        };
        assert_eq!(
            failing(&row, &over, &message_id, None),
            BTreeSet::from([Property::Six]),
            "row {}: one floor wake over the limit fails only (vi)",
            row.id
        );
    }
}

/// (vi) fails on the tick cap alone: a probe that holds every property, with
/// no floor wake, fails only (vi) once the window reached
/// [`MAX_WINDOW_TICKS`].
#[test]
fn lv1412_oracle_the_tick_cap_alone_fails_property_six() {
    let (received, message_id) = control_download();
    for row in rows() {
        let capped = Probe {
            ticks: MAX_WINDOW_TICKS,
            floor_wakes: 0,
            tick_cap: true,
            ..passing_outcome(&row, &received)
        };
        assert_eq!(
            failing(&row, &capped, &message_id, None),
            BTreeSet::from([Property::Six]),
            "row {}: a window that reached the tick cap fails only (vi)",
            row.id
        );
    }
}

/// The end-of-window clause of (iii) decides (iii) on its own for a connect
/// row: a probe that holds every property right after the call fails only
/// (iii) when the window ends with the client in `LinkEstablishing` (no link
/// under the cap; audit 2613, finding 1) or still in `PathRequested`, and
/// holds it when the window ends in `NoPath`.
#[test]
fn lv1412_oracle_a_client_stuck_at_window_end_alone_fails_property_three() {
    let (received, message_id) = control_download();
    let connect_rows: Vec<Row> = rows()
        .into_iter()
        .filter(|row| row.stage == Stage::Connect)
        .collect();
    assert_eq!(connect_rows.len(), 2, "both connect rows");
    for row in connect_rows {
        for (end, expected) in [
            (
                PropagationClientState::LinkEstablishing,
                BTreeSet::from([Property::Three]),
            ),
            (
                PropagationClientState::PathRequested,
                BTreeSet::from([Property::Three]),
            ),
            (PropagationClientState::NoPath, BTreeSet::new()),
        ] {
            let probe = Probe {
                end_state: Some(end),
                ..passing_outcome(&row, &received)
            };
            assert_eq!(
                probe.state,
                Some(PropagationClientState::PathRequested),
                "row {}: right after the call the client waits for the path",
                row.id
            );
            assert_eq!(
                failing(&row, &probe, &message_id, None),
                expected,
                "row {}: the window ends in {:?}",
                row.id,
                end
            );
        }
    }
}

/// (v) decides on the counts alone: a hand-built probe with more error
/// reports than attempts fails (v); its twin with as many reports as attempts
/// passes. A probe whose attempts go on into the second half of the window
/// fails (v) too: its attempts are not bounded by the stage's own retry.
#[test]
fn lv1412_oracle_more_reports_than_attempts_fails_property_five() {
    let message_id = [0u8; 32];
    for row in rows() {
        let more = Probe {
            attempts: 2,
            tick_reports: 3,
            ..probe_without_err_or_output()
        };
        assert!(
            failing(&row, &more, &message_id, None).contains(&Property::Five),
            "row {}: three reports for two attempts must fail (v)",
            row.id
        );
        let equal = Probe {
            attempts: 2,
            tick_reports: 2,
            ..probe_without_err_or_output()
        };
        assert!(
            !failing(&row, &equal, &message_id, None).contains(&Property::Five),
            "row {}: two reports for two attempts pass (v)",
            row.id
        );
        let unbounded = Probe {
            attempts: 2,
            late_attempts: 1,
            ..probe_without_err_or_output()
        };
        assert!(
            failing(&row, &unbounded, &message_id, None).contains(&Property::Five),
            "row {}: an attempt in the second half of the window must fail (v)",
            row.id
        );
    }
}

/// `LV1412_ORACLE_MUTANT=v` selects the per-tick reporter, and that mutant
/// fails (v) on a probe with fewer attempts than ticks.
#[test]
fn lv1412_oracle_mutant_v_reports_every_tick_and_fails_property_five() {
    assert_eq!(mutant_named(Some("v")), Some(Mutant::ReportsEveryTick));
    let row = row_named("identify");
    let probe = probe_without_err_or_output();
    let message_id = [0u8; 32];
    assert!(!failing(&row, &probe, &message_id, None).contains(&Property::Five));
    assert!(
        failing(&row, &reports_every_tick(&probe), &message_id, None).contains(&Property::Five),
        "one report per tick for one attempt must fail (v)"
    );
}

/// A mistyped mutant name (`LV1412_ORACLE_MUTANT=II`) must not run the
/// oracle without a mutant and report green.
#[test]
#[should_panic(expected = "LV1412_ORACLE_MUTANT")]
fn lv1412_oracle_an_unknown_mutant_name_is_refused() {
    let _ = mutant_named(Some("II"));
}

/// Positive control: without its fault every row runs clean through the
/// same drive, so what the oracle measures is the fault's doing.
#[test]
fn lv1412_oracle_rows_run_clean_without_their_fault() {
    let mut seen: BTreeMap<&str, Option<PropagationClientState>> = BTreeMap::new();
    for row in rows() {
        let (_, probe) = run_row(&row, false);
        assert!(
            probe.errors.is_empty(),
            "row {}: no error without the fault: {:?}",
            row.id,
            probe.errors
        );
        assert_eq!(probe.entry, Some(row.entry), "row {}", row.id);
        if row.stage == Stage::Connect {
            assert_eq!(
                probe.state,
                Some(PropagationClientState::LinkEstablishing),
                "row {}: the link was started",
                row.id
            );
        }
        seen.insert(row.id, probe.state);
    }
    assert_eq!(seen.len(), rows().len(), "row ids are unique");
}

/// A client at the link cap (`max_links = Some(0)`) that heard the node's
/// announce and selected it, with one propagated upload queued and stamped,
/// its `attempts` at 3 and its next dial `offset_ms` after the start of
/// (v)'s window. No mailbox round runs, so the upload's dial (`tick_outbound`
/// -> `ensure_link` -> PC:679-681) is the only one, and the link cap refuses
/// it. After that dial the upload holds 4 attempts and its next try, one
/// `PATH_REQUEST_WAIT_MS` later, fails the message without a dial. Returns
/// the pair, the connect row whose site counts a `LinkRefused`, and a probe
/// with nothing counted yet.
fn upload_dial_at_link_cap(offset_ms: u64) -> (MailboxPair, Row, Probe) {
    let mut pair = mailbox_pair();
    let (client, clock) = mailbox_client_on(
        PropagationClientConfig::default(),
        NodeCoreBuilder::new().max_links(Some(0)),
    );
    pair.client = client;
    pair.client_clock = clock;
    for packet in announce_packets(&mut pair.server) {
        let core = pair.client.node.handle_packet(InterfaceId(0), &packet);
        let _ = pair.client.absorb_core(core);
    }
    let node = pair.server.propagation_destination;
    let selected = pair
        .client
        .router
        .set_outbound_propagation_node(&mut pair.client.node, Some(node))
        .expect("select propagation node");
    let _ = pair.client.absorb_router(selected);

    let sender = identity(1);
    let source = *LxmfNode::delivery_destination(identity_copy(&sender))
        .expect("delivery")
        .hash();
    let (_, recipient) = mailbox_source();
    let message = Message::create(
        recipient.into_bytes(),
        source.into_bytes(),
        &sender,
        NOW_UNIX,
        b"upload".to_vec(),
        b"at the link cap".to_vec(),
        Vec::new(),
        DeliveryMethod::Propagated,
    )
    .expect("signed LXMF message");
    let message_id = message.message_id;
    let queued = pair
        .client
        .router
        .enqueue(&pair.client.node, message)
        .expect("queue propagated message");
    let _ = pair.client.absorb_router(queued);
    let prepared = pair
        .client
        .router
        .tick(&mut pair.client.node)
        .expect("prepare the upload");
    let _ = pair.client.absorb_router(prepared);
    let stamped = pair
        .client
        .router
        .set_outbound_propagation_stamp(&message_id, [0x5a; 32], pair.client.node.now_ms())
        .expect("attach propagation stamp");
    let _ = pair.client.absorb_router(stamped);

    let start = pair.client_clock.get();
    let entry = pair
        .client
        .router
        .outbound
        .get_mut(&message_id)
        .expect("queued upload");
    assert!(
        entry
            .propagation()
            .is_some_and(|prepared| prepared.stamp.is_some()),
        "the upload is prepared and stamped, so its next due tick dials"
    );
    entry.attempts = 3;
    entry.next_attempt_ms = start + offset_ms;

    let row = row_named("connect-after-announce");
    let probe = Probe {
        entry: pair.client.router.propagation_client_state(),
        errors: Vec::new(),
        events: Vec::new(),
        actions: Vec::new(),
        round: Vec::new(),
        state: pair.client.router.propagation_client_state(),
        deadline: None,
        booked: false,
        ticks: 0,
        tick_reports: 0,
        attempts: 0,
        late_attempts: 0,
        end_state: None,
        wake: None,
        floor_wakes: 0,
        tick_cap: false,
    };
    (pair, row, probe)
}

/// Audit 2493: a refused dial at exactly the path deadline (window start +
/// `PROPAGATION_PATH_TIMEOUT_MS`) is the last one a correct fix may make. It
/// is booked in the tick that made it, in the first half of the window, so
/// it is not late and (v) holds.
#[test]
fn audit2493_a_dial_at_the_path_deadline_is_not_late() {
    let (mut pair, row, mut probe) = upload_dial_at_link_cap(PROPAGATION_PATH_TIMEOUT_MS);
    tick_lasting_fault(&mut pair, &row, &mut probe, MAX_WINDOW_TICKS);
    assert_eq!(
        (probe.attempts, probe.late_attempts),
        (1, 0),
        "one refused dial, at the path deadline, not late"
    );
    assert!(
        !failing(&row, &probe, &[0u8; 32], None).contains(&Property::Five),
        "(v) holds for a dial at the path deadline"
    );
}

/// Audit 2493: a refused dial 250 ms after the path deadline falls in the
/// second half of the window; it is late and (v) fails.
#[test]
fn audit2493_a_dial_after_the_path_deadline_is_late() {
    let (mut pair, row, mut probe) = upload_dial_at_link_cap(PROPAGATION_PATH_TIMEOUT_MS + 250);
    tick_lasting_fault(&mut pair, &row, &mut probe, MAX_WINDOW_TICKS);
    assert_eq!(
        (probe.attempts, probe.late_attempts),
        (1, 1),
        "one refused dial, 250 ms after the path deadline, late"
    );
    assert!(
        failing(&row, &probe, &[0u8; 32], None).contains(&Property::Five),
        "(v) fails for a dial after the path deadline"
    );
}

/// The window clock follows a future deadline: the step is the distance to
/// it, below the driver's ceiling, and it is no floor wake.
#[test]
fn lv1412_oracle_window_clock_follows_a_future_deadline() {
    let mut clock = WindowClock::new(5_000, MAX_WINDOW_TICKS);
    assert!(clock.step(Some(5_007)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_007, 1, 0));
    assert!(clock.step(Some(5_500)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_500, 2, 0));
    // A far deadline: the driver's ceiling.
    assert!(clock.step(Some(60_000)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (6_500, 3, 0));
}

/// The window clock takes the driver's 1000 ms when no deadline was asked
/// for.
#[test]
fn lv1412_oracle_window_clock_takes_the_ceiling_without_a_deadline() {
    let mut clock = WindowClock::new(5_000, MAX_WINDOW_TICKS);
    assert!(clock.step(None));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (6_000, 1, 0));
}

/// The window clock clamps a deadline at or before its clock to the
/// driver's 1 ms floor and counts each such step as a floor wake.
#[test]
fn lv1412_oracle_window_clock_clamps_a_past_deadline_to_the_floor() {
    let mut clock = WindowClock::new(5_000, MAX_WINDOW_TICKS);
    assert!(clock.step(Some(0)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_001, 1, 1));
    // At now is a floor wake too.
    assert!(clock.step(Some(5_001)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_002, 2, 2));
    // One ms ahead is a 1 ms step but no floor wake: the deadline is later
    // than the clock.
    assert!(clock.step(Some(5_003)));
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_003, 3, 2));
}

/// With no deadline the window clock covers [`LASTING_FAULT_WINDOW_MS`],
/// twice the path wait, in the driver's 1000 ms steps and then ends.
#[test]
fn lv1412_oracle_window_clock_covers_twice_the_path_wait() {
    let mut clock = WindowClock::new(5_000, MAX_WINDOW_TICKS);
    while clock.step(None) {}
    assert_eq!(clock.now, 5_000 + 2 * PROPAGATION_PATH_TIMEOUT_MS);
    assert_eq!(clock.ticks, HAND_BUILT_TICKS);
    assert!(!clock.capped);
    assert!(!clock.step(None), "an ended window takes no further tick");
    assert_eq!(clock.ticks, HAND_BUILT_TICKS);
}

/// The window clock stops at its tick cap and says so: a router that keeps
/// asking for a past deadline would otherwise need 28 000 ticks.
#[test]
fn lv1412_oracle_window_clock_stops_at_the_cap() {
    let mut clock = WindowClock::new(5_000, 3);
    while clock.step(Some(0)) {}
    assert_eq!((clock.now, clock.ticks, clock.floor_wakes), (5_003, 3, 3));
    assert!(clock.capped);
    assert!(clock.now < 5_000 + LASTING_FAULT_WINDOW_MS);
}

/// The tick cap as it runs inside the window, not on a hand-built probe: a
/// faulted connect row whose window is cut by a cap below its tick count
/// ends with `tick_cap` set. The cap adds (vi); it adds (iii) exactly when
/// the full window does not fail (iii) and the cut window does not reach an
/// end state (a cut that stops before the path deadline leaves the wait in
/// `PathRequested`, which (iii) counts as stuck); it adds nothing else; and
/// the full window's failures are a subset of the cut's.
#[test]
fn lv1412_oracle_a_window_cut_by_a_small_cap_fails_property_six() {
    const SMALL_CAP: usize = 5;
    let row = row_named("connect-after-announce");
    let (pair, full) = run_row(&row, true);
    assert!(
        !full.tick_cap && full.ticks > SMALL_CAP,
        "the full window ends uncapped and takes more than {SMALL_CAP} ticks: ticks={}",
        full.ticks
    );
    let (cut_pair, cut) = run_row_with_cap(&row, true, SMALL_CAP);
    assert_eq!((cut.ticks, cut.tick_cap), (SMALL_CAP, true));
    let full_fails = failing(&row, &full, &pair.message_id, None);
    let cut_fails = failing(&row, &cut, &cut_pair.message_id, None);
    assert!(!full_fails.contains(&Property::Six));
    let mut added = BTreeSet::from([Property::Six]);
    if !full_fails.contains(&Property::Three) && !cut.end_state.is_some_and(is_end_state) {
        added.insert(Property::Three);
    }
    assert_eq!(
        cut_fails
            .difference(&full_fails)
            .copied()
            .collect::<BTreeSet<_>>(),
        added,
        "the cap adds (vi), and (iii) only for a cut that ends no wait: \
         full={full_fails:?} cut={cut_fails:?} cut end state={:?}",
        cut.end_state
    );
    assert!(full_fails.is_subset(&cut_fails));
}

/// The window's wiring, pinned by its measured counts per row at this head:
/// the two connect rows take [`PINNED_CONNECT_WINDOW`], 28 ticks with no
/// floor wake and no tick cap, because since order 2631 a tick whose dial
/// the link cap refuses returns `Ok`, so `next_job_ms` advances before the
/// output reaches the host; every other row takes [`PINNED_LINK_WINDOW`],
/// 29 ticks with the one floor wake per input that is the router's designed
/// "tick me at once". The counts move when a merge of a core deadline into
/// the wake is dropped, or when the probe stops taking the clock's floor
/// wakes; the register alone sees neither, since every row holds (vi)
/// either way.
const PINNED_CONNECT_WINDOW: (usize, usize, bool) = (28, 0, false);
const PINNED_LINK_WINDOW: (usize, usize, bool) = (29, 1, false);

#[test]
fn lv1412_oracle_rows_take_the_measured_window() {
    let probes = probe_all();
    for (row, probe, _) in &probes {
        let pinned = match row.id {
            "connect-after-announce" | "connect-after-path-found" => PINNED_CONNECT_WINDOW,
            _ => PINNED_LINK_WINDOW,
        };
        assert_eq!(
            (probe.ticks, probe.floor_wakes, probe.tick_cap),
            pinned,
            "row {}: (ticks, floor_wakes, tick_cap) of the window\nprobes:\n{}",
            row.id,
            describe(&probes),
        );
    }
}

/// [`merge_deadline`] takes the earliest deadline asked for: `None` stays
/// `None` when nothing asks, either deadline alone is taken, and of two the
/// earlier wins in either order. The rows cannot guard the merge (the core
/// never asks earlier than the router there), so this test does.
#[test]
fn lv1412_oracle_merge_deadline_takes_the_earlier_of_router_and_core() {
    let merged = |wake: Option<u64>, deadline: Option<u64>| {
        let mut wake = wake;
        merge_deadline(&mut wake, deadline);
        wake
    };
    assert_eq!(merged(None, None), None, "nothing asked");
    assert_eq!(merged(Some(7), None), Some(7), "router alone");
    assert_eq!(merged(None, Some(5)), Some(5), "core alone");
    assert_eq!(merged(Some(7), Some(5)), Some(5), "core earlier");
    assert_eq!(merged(Some(5), Some(7)), Some(5), "router earlier");
    assert_eq!(merged(Some(5), Some(5)), Some(5), "equal");
}

/// A core deadline before the router's is woken for: the tick's wake takes
/// the core's `next_deadline_ms`, not only the router's. The client holds
/// an active initiator link to the node, so its core holds the link
/// keepalive as a core-side timer: due at `established_at + keepalive_ms`
/// (`leviculum-core/src/node/link_management.rs#NodeCore::link_next_deadline`),
/// with `keepalive_ms` pinned to its 5_000 ms floor by the public
/// `set_keepalive_override` (`leviculum-core/src/link/mod.rs#Link::update_keepalive_from_rtt`), so the
/// keepalive is due at 6_000. The router never saw the establishment (the
/// held events are not fed) and waits out its own deadlines. The window
/// starts at 1_300, off the keepalive's grid: its first four ticks follow
/// the driver's 1_000 ms ceiling (2_300 to 5_300) and the fifth lands on
/// the core's 6_000. With the merge of a core deadline into the tick's
/// wake dropped (the three [`merge_deadline`] calls on `handle_timeout`
/// outputs in [`tick_lasting_fault`]), the fifth tick stays on the
/// ceiling's grid at 6_300, so no router output asked for anything
/// earlier. Measured by deletion, 2026-12-22: green without the first
/// call alone, without the second alone, and without those two (order
/// 2628); green without the drain-loop call alone, and without it plus
/// either the first or the second (order 2629); red at `(5, 6300)`
/// against `(5, 6000)` without all three (both orders). So any single
/// one of the three keeps the tick at 6_000.
#[test]
fn lv1412_oracle_a_core_deadline_before_the_routers_is_woken_for() {
    const ESTABLISHED_MS: u64 = 1_000;
    const KEEPALIVE_DEADLINE_MS: u64 = ESTABLISHED_MS + 5 * 1_000;
    let mut pair = mailbox_pair();
    // The identify row's unfaulted drive: a real handshake against the
    // reference node, the client's `LinkEstablished` held back unfed.
    let held = hold_in_drain(&mut pair, is_link_up, 1);
    let link_id = picked_link(&held, is_link_up);
    assert_eq!(pair.client_clock.get(), ESTABLISHED_MS, "the link's clock");
    let link = pair
        .client
        .node
        .link_mut(&link_id)
        .expect("the client holds the established link");
    assert!(link.is_active(), "the link is active");
    link.set_keepalive_override(Some(5));
    assert_eq!(
        pair.client.node.next_deadline(),
        Some(KEEPALIVE_DEADLINE_MS),
        "the core's earliest timer is the link keepalive"
    );
    // Off the keepalive's grid, so only the merged core deadline can put a
    // tick at it.
    pair.client_clock.set(1_300);
    let row = row_named("identify");
    let mut probe = Probe {
        entry: pair.client.router.propagation_client_state(),
        errors: Vec::new(),
        events: Vec::new(),
        actions: Vec::new(),
        round: Vec::new(),
        state: pair.client.router.propagation_client_state(),
        deadline: None,
        booked: false,
        ticks: 0,
        tick_reports: 0,
        attempts: 0,
        late_attempts: 0,
        end_state: None,
        wake: None,
        floor_wakes: 0,
        tick_cap: false,
    };
    // Five ticks: four at the driver's ceiling, the fifth at the core's
    // deadline.
    tick_lasting_fault(&mut pair, &row, &mut probe, 5);
    assert_eq!(
        (probe.ticks, pair.client_clock.get()),
        (5, KEEPALIVE_DEADLINE_MS),
        "the window's fifth tick is at the core's keepalive deadline"
    );
}
