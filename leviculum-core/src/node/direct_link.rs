//! Node-level bookkeeping for direct-link upgrades (+ciris, leviculum#70).
//!
//! The protocol and one attempt's state machine live in
//! [`crate::direct_link`]; this file is where a session meets the node: the
//! policy that answers a peer's REQUEST, the signals intercepted off the
//! link's channel, the jobs handed to the driver (which owns every socket),
//! and the move of the link onto the punched interface and back off it.
//!
//! The driver's half of the contract:
//!
//! 1. After any call into the node, drain [`NodeCore::take_direct_link_jobs`].
//! 2. `Probe`: bind a UDP socket, keep it under the session id, learn its
//!    reflexive address, and report through [`NodeCore::direct_link_probed`].
//! 3. `Punch`: punch from that same socket. On success bring the socket up as
//!    an interface, register it with the node like any spawned interface,
//!    then report its index through [`NodeCore::direct_link_punched`]; on
//!    failure report `None`.
//! 4. `Release`: drop whatever the driver holds for the session.
//!    `CloseInterface`: tear the direct interface down (no link has it), and
//!    report it down like any interface.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::net::SocketAddr;

use rand_core::CryptoRngCore;

use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::DestinationHash;
use crate::direct_link::session::Phase;
use crate::direct_link::wire::{
    self, REJECT_BUSY, REJECT_COOLING_DOWN, REJECT_GLARE, REJECT_HOLDING, REJECT_NOT_YET,
    REJECT_NO_ANSWER, REJECT_NO_FACILITATOR_YET, REJECT_POLICY, REJECT_TOO_MANY,
};
use crate::direct_link::{Failure, ProbeProtocol, Role, Session, SessionId, Signal, Step};
use crate::hex_fmt::HexShort;
use crate::link::channel::ChannelError;
use crate::link::{LinkId, LinkPhase, LinkState};
use crate::packet::PacketContext;
use crate::traits::{Clock, Storage};

use super::event::NodeEvent;
use super::NodeCore;

/// Minimum spacing between two proposals on the same link, so a caller
/// retrying in a loop cannot keep a peer probing its facilitator.
pub const PROPOSAL_COOLDOWN_MS: u64 = 60_000;

/// +ciris: how often, in one [`PROPOSAL_COOLDOWN_MS`], a refusal
/// [`wire::REJECT_NOT_YET`] lifts the cooldown on a link. Past it the cooldown
/// holds, so two hosts whose answers alternate between yes and not yet propose
/// at most this often and once more.
pub const MAX_NOT_YET_LIFTS: u8 = 3;

/// +ciris: when a node's own proposal fails for a reason worth trying
/// again (the punch, a timeout, the probe, a peer that was busy or won a
/// crossing), or its direct path is lost, it proposes again after these
/// waits, one per attempt, then stops. Any other rejection, a host's retire
/// or the host proposing itself ends or resets the schedule. The first wait
/// is the proposal cooldown. Each wait is a floor:
/// up to a quarter of it is added at random ([`jittered`]), so two nodes that
/// failed together do not try again together (leviculum#96).
pub const RETRY_BACKOFF_MS: [u64; 6] = [60_000, 120_000, 300_000, 600_000, 900_000, 900_000];

/// +ciris (fourth review item 1): how long before proposing again to a peer
/// that refused UNSUPPORTED (no facilitator of its own): it may gain one.
pub const UNSUPPORTED_RETRY_MS: u64 = 600_000;

/// +ciris: the tracing target of the direct-link diagnostic lines, in
/// counts, classes and milliseconds only (leviculum-std's `DIAG_TARGET`).
pub const DIRECT_LINK_DIAG_TARGET: &str = "direct_link_diag";

/// +ciris (fourth review): punches escalating at once on the DEFAULT rule
/// alone (a link this node initiated, an ask_host request the host
/// accepted), without a host decision for the link. Two, to match the
/// driver's process-wide birthday sockets (two sessions' full sets of 256,
/// leviculum-std `PROCESS_BIRTHDAY_SOCKETS`). A third such punch runs
/// plain (no knocks, spray or birthday sockets), logged on
/// `direct_link_diag` as `event=escalation_capped`; a host's yes is not
/// counted against it.
pub const MAX_DEFAULT_ESCALATIONS: usize = 2;

/// +ciris: attempts that run at once because a peer asked and nobody was asked
/// about it here ([`DirectLinkPolicy::AcceptAll`],
/// [`DirectLinkPolicy::IdentifiedOnly`]). Each costs a socket, and some hundred
/// packets to addresses the peer names, and a stranger has as many links as it
/// likes. One more is refused [`wire::REJECT_TOO_MANY`], a "not now".
pub const MAX_ATTEMPTS_FOR_PEERS: usize = 64;

/// +ciris: the responder starts punching this long after it sends READY, at
/// most: half the link's round trip, so both ends start together instead of
/// the initiator a one-way relay delay behind (the READY's trip).
pub const RESPONDER_START_DELAY_MAX_MS: u64 = 1_500;

/// After a link moves onto its direct interface, link packets still in
/// flight on the relayed path keep arriving for a while. Only past this grace
/// does such an arrival mean anything, and since leviculum#131 only from a
/// peer without the two-sided commit that has not been heard on the direct
/// path: it may never have moved. Every other peer says when it goes back.
pub const FALLBACK_GRACE_MS: u64 = 10_000;

/// +ciris (leviculum#122): how often a link on its direct path still sends a
/// keepalive over the relay it came from. A relay forgets a link it carried
/// nothing for in [`LINK_TIMEOUT_MS`](crate::constants::LINK_TIMEOUT_MS)
/// (Python's `Transport.LINK_TIMEOUT`, the same 15 minutes) and then drops
/// whatever comes for it, so the link would have nowhere to go back to. It
/// goes with a keepalive of the direct path, at most 6 minutes apart, so one
/// may get lost.
const RELAY_REFRESH_MS: u64 = 120_000;

/// +ciris (leviculum#98): how long a punched link waits on a transfer before
/// it gives the move up, closes the punched interface and brings a peer that
/// already moved back to the relay. The transfer itself carries on.
pub const DEFERRED_MOVE_TIMEOUT_MS: u64 = 120_000;

/// +ciris (leviculum#136): how long a direct path is kept when the link that
/// had it is closed and no other is up on it. One may be coming up there: its
/// request or the answer was on its way at that moment, and the two ends do
/// not see the same. Two trips over a slow path fit in here. Nothing new is
/// dialled over the path meanwhile, so nothing is on its way at the end.
pub(super) const HELD_PATH_MS: u64 = 2_000;

/// How long an [`DirectLinkPolicy::AskHost`] request waits for the host's
/// answer before it is refused (+ciris, leviculum#82). Shorter than the
/// proposer's own wait for an answer (`PROPOSE_TIMEOUT_MS`), so a host that
/// never answers is heard as a REJECT, not as a timeout.
pub const ASK_HOST_TIMEOUT_MS: u64 = 5_000;

/// +ciris: how long an address waits for the host's last word
/// ([`DirectLinkConfig::confirm_address`]) before the attempt ends without it.
/// Short: the peer waits 10 s for READY, and the probe may have taken 6 of them.
pub const ASK_ADDRESS_TIMEOUT_MS: u64 = 2_000;

/// Signals waiting on a link's channel window, at most. An upgrade needs two
/// or three; anything beyond that is a peer misbehaving.
const OUTBOX_MAX: usize = 8;

/// Which upgrade REQUESTs this node answers with ACCEPT.
///
/// Accepting reveals this node's public address to the peer, so the default
/// is to refuse: a node opts in by configuration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectLinkPolicy {
    /// Refuse every request (REJECT with reason POLICY).
    #[default]
    Reject,
    /// Accept from any link peer.
    AcceptAll,
    /// Accept only when the peer's identity is known: it identified itself on
    /// the link (LINKIDENTIFY), or this node initiated the link and so knows
    /// whose destination answered.
    IdentifiedOnly,
    /// Ask the host, per request (+ciris, leviculum#82). A peer's REQUEST
    /// raises [`NodeEvent::DirectLinkRequested`] and is held: nothing is
    /// probed and no address leaves this node until the host calls
    /// [`NodeCore::accept_direct_link`]. [`NodeCore::reject_direct_link`], or
    /// no answer within [`ASK_HOST_TIMEOUT_MS`], refuses it, each with its own
    /// REJECT reason. For a host whose rule is narrower than "any identified peer"
    /// (only peers it shares a room with, say).
    AskHost,
}

/// Direct-link settings. The default refuses requests and cannot propose.
///
/// `#[non_exhaustive]` (fourth review item 9): build it with
/// [`DirectLinkConfig::new`] and the `with_*` setters, so a later field is
/// not a break.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DirectLinkConfig {
    /// How to answer a peer's REQUEST.
    pub policy: DirectLinkPolicy,
    /// This node's own facilitator, once resolved. `None` means it cannot
    /// propose, and (CC 5.4.6) refuses to answer: it probes only its own.
    pub facilitator: Option<SocketAddr>,
    /// How to probe `facilitator`.
    pub protocol: ProbeProtocol,
    /// +ciris (fourth review item 1): a facilitator is CONFIGURED, whether
    /// or not it has resolved yet. Configured but unresolved (startup, a DNS
    /// outage), a peer's proposal is refused NO_FACILITATOR_YET, which the
    /// peer retries;
    /// only a node with none configured refuses UNSUPPORTED.
    pub facilitator_configured: bool,
    /// +ciris: ask the host once more right before this node's address goes to
    /// the peer, whichever end proposed. The probe takes seconds, and the
    /// host's yes may have ended meanwhile. Off by default.
    pub confirm_address: bool,
}

impl DirectLinkConfig {
    /// Settings with `policy`, `facilitator` and `protocol`; the facilitator
    /// counts as configured when one is given.
    pub fn new(
        policy: DirectLinkPolicy,
        facilitator: Option<SocketAddr>,
        protocol: ProbeProtocol,
    ) -> Self {
        DirectLinkConfig {
            policy,
            facilitator,
            protocol,
            facilitator_configured: facilitator.is_some(),
            confirm_address: false,
        }
    }

    /// +ciris: whether the host is asked before an address goes out
    /// ([`Self::confirm_address`]).
    pub fn with_confirm_address(mut self, confirm: bool) -> Self {
        self.confirm_address = confirm;
        self
    }

    /// Whether a facilitator is configured (it may resolve later).
    pub fn with_facilitator_configured(mut self, configured: bool) -> Self {
        self.facilitator_configured = configured;
        self
    }
}

/// +ciris: why a host refuses a peer's held request. Each has its own REJECT
/// reason on the wire.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum DirectLinkRefusal {
    /// A no.
    #[default]
    Policy,
    /// Whoever decides has not decided about this peer yet.
    NotYet,
    /// The host holds as many undecided requests as it takes.
    TooMany,
}

impl DirectLinkRefusal {
    const fn reason(self) -> u8 {
        match self {
            DirectLinkRefusal::Policy => REJECT_POLICY,
            DirectLinkRefusal::NotYet => REJECT_NOT_YET,
            DirectLinkRefusal::TooMany => REJECT_TOO_MANY,
        }
    }
}

/// Why [`NodeCore::propose_direct_link`] did not start an upgrade.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum DirectLinkError {
    /// No such link, or it is not active.
    NoActiveLink,
    /// No facilitator is configured, or the one a proposal names does not
    /// resolve.
    NoFacilitator,
    /// An upgrade is already running on this link, or it is already direct.
    AlreadyUpgrading,
    /// The last proposal on this link was under [`PROPOSAL_COOLDOWN_MS`] ago.
    CoolingDown,
    /// The signal could not be queued on the link's channel (window full).
    ChannelBusy,
    /// No peer request is waiting for the host's answer on this link
    /// (+ciris, leviculum#82): never asked, already answered, or timed out.
    NoPendingRequest,
    /// The link is not on a direct interface (+ciris, leviculum#83).
    NotDirect,
    /// The host payload is over [`wire::MAX_HOST_PAYLOAD`], or the REQUEST
    /// carrying it would not fit the link's channel MDU (+ciris,
    /// leviculum#88).
    PayloadTooLarge,
    /// +ciris: no attempt runs on the link, or none whose address waits for
    /// the host's word.
    NoAttempt,
    /// +ciris: the node does without the links' own keys
    /// ([`NodeCoreBuilder::links_need_host_key`]), and this link has none of the
    /// hosts' yet that both ends seal under.
    ///
    /// [`NodeCoreBuilder::links_need_host_key`]: super::NodeCoreBuilder::links_need_host_key
    NoHostKey,
}

impl core::fmt::Display for DirectLinkError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str(match self {
            DirectLinkError::NoActiveLink => "no such active link",
            DirectLinkError::NoFacilitator => "no facilitator configured",
            DirectLinkError::AlreadyUpgrading => "the link is already upgrading or direct",
            DirectLinkError::CoolingDown => "the last proposal on this link was too recent",
            DirectLinkError::ChannelBusy => "the link's channel is busy",
            DirectLinkError::NoPendingRequest => "no direct-link request awaits an answer",
            DirectLinkError::NotDirect => "the link is not on a direct interface",
            DirectLinkError::PayloadTooLarge => "the host payload does not fit the proposal",
            DirectLinkError::NoAttempt => "no direct-link attempt is running on the link",
            DirectLinkError::NoHostKey => "the link is not under a key of the hosts' yet",
        })
    }
}

/// Work the driver does for a session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum DirectLinkJob {
    /// Bind a UDP socket for `session` and learn its reflexive address.
    Probe {
        session: SessionId,
        server: SocketAddr,
        protocol: ProbeProtocol,
    },
    /// Punch from the session's socket toward `peer`, and toward each of
    /// `alternates` at once (+ciris: the peer's host candidates when both
    /// ends share a NAT).
    ///
    /// +ciris: wait `start_delay_ms` first (the responder, so both ends start
    /// together). `fast_liveness` is set when both ends run the two-sided
    /// commit, so the peer is a CIRIS node that acks the interface's
    /// sequenced keepalives: the interface may then probe often and give the
    /// path up within seconds instead of minutes.
    ///
    /// `#[non_exhaustive]` (+ciris): the fork keeps adding fields; match it
    /// with `..`.
    #[non_exhaustive]
    Punch {
        session: SessionId,
        peer: SocketAddr,
        alternates: Vec<SocketAddr>,
        /// +ciris: the peer's predicted ports, knocked only (see
        /// [`crate::direct_link::Step::Punch`]).
        predicted: Vec<SocketAddr>,
        /// +ciris (review item 2): whether this punch may escalate at all
        /// (knock predicted ports, spray, open birthday sockets): only a node
        /// answering identified peers (identified_only, ask_host), never
        /// accept_all. False clears `predicted` and `spray`.
        escalate: bool,
        /// +ciris (review item 2): the link, as the escalation budget's pair
        /// key (one peer per link).
        link: [u8; 16],
        /// +ciris (fourth review B): the peer's identity, when it identified
        /// itself: the budget's pair allowance is kept per identity as well
        /// as per link, so one identity cannot buy fresh allowances by
        /// opening fresh links.
        peer_identity: Option<[u8; crate::constants::IDENTITY_HASHBYTES]>,
        token: [u8; 32],
        start_delay_ms: u64,
        fast_liveness: bool,
        /// +ciris: spray the peer's public IP (its NAT is random); see
        /// [`crate::direct_link::Step::Punch`].
        spray: bool,
        /// +ciris: punch for [`crate::direct_link::session::ESCALATED_PUNCH_WINDOW_MS`]
        /// rather than the plain window: both ends derived it from what they
        /// advertised.
        escalated_window: bool,
        /// +ciris (pair agreement): nomination is in force; `Initiator`
        /// nominates the pair it settles on, `Responder` settles only on the
        /// pair nominated to it. `None`: each end settles on its own.
        nomination: Option<Role>,
        /// +ciris (pair agreement): the secret a nomination proves, with
        /// `nomination`.
        nomination_secret: Option<wire::NominationSecret>,
        /// +ciris (gap 1): the peer's reachable address (`"e"`), also the
        /// first of `alternates`; see [`crate::direct_link::Step::Punch`].
        peer_reachable: Option<SocketAddr>,
        /// +ciris (gap 1): connection reversal, as both ends derived it.
        reversal: crate::direct_link::Reversal,
        /// +ciris (gap 1): with [`crate::direct_link::Reversal::Listen`],
        /// how long this side punches only the sources it heard from before
        /// it punches as usual: `Strategy.tla`'s `Stop` for `rev`,
        /// `max(600 ms, 2 x relay RTT)`, capped at
        /// [`crate::direct_link::session::REVERSAL_HOLD_MAX_MS`]. Zero
        /// otherwise.
        reversal_hold_ms: u64,
        /// +ciris (strategy order): how long each better kind of address is
        /// punched alone before the next joins: the same network first (R1),
        /// then IPv6 (R2), then the public address (R3 to R7). `Strategy.tla`'s
        /// `Stop`, capped at
        /// [`crate::direct_link::session::HEAD_START_MAX_MS`]. The driver skips a kind
        /// this pair does not have, so a pair with neither starts on the
        /// public address at once, as before.
        head_start_ms: u64,
    },
    /// The session is over: drop its socket and any task still running.
    Release { session: SessionId },
    /// The link a direct interface served is gone: tear the interface down.
    CloseInterface { interface_index: usize },
}

/// +ciris (gap 1): a reversal listener's hold, `Strategy.tla`'s `Stop` for
/// `rev`: `max(600 ms, 2 x relay RTT)`, capped so the plain punch that
/// follows keeps most of its window. No RTT measured yet: the floor.
#[must_use]
pub(crate) fn reversal_hold_ms(rtt_us: Option<u64>) -> u64 {
    use crate::direct_link::session::{REVERSAL_HOLD_MAX_MS, REVERSAL_HOLD_MIN_MS};
    rtt_us
        .map_or(0, |us| us.saturating_mul(2) / 1_000)
        .clamp(REVERSAL_HOLD_MIN_MS, REVERSAL_HOLD_MAX_MS)
}

/// +ciris (strategy order): `Strategy.tla`'s `Stop` for a plain technique,
/// `max(600 ms, 2 x relay RTT)`, at most
/// [`crate::direct_link::session::HEAD_START_MAX_MS`].
#[must_use]
pub(crate) fn head_start_ms(rtt_us: Option<u64>) -> u64 {
    reversal_hold_ms(rtt_us).min(crate::direct_link::session::HEAD_START_MAX_MS)
}

/// +ciris (leviculum#96): `wait_ms` plus up to a quarter of it, taken from
/// `random`. Only ever longer: the first wait is the proposal cooldown, and a
/// shorter one would be refused by it.
fn jittered(wait_ms: u64, random: u32) -> u64 {
    wait_ms.saturating_add(u64::from(random) % (wait_ms / 4 + 1))
}

/// What became of one attempt to put a signal on a channel.
enum SignalSend {
    Sent,
    /// Backpressure: the window is full or the channel is pacing.
    NotYet,
    /// It will never go.
    Never,
}

/// A peer's REQUEST held for the host's answer ([`DirectLinkPolicy::AskHost`]).
#[derive(Debug, Clone)]
///
/// +ciris (CC 5.4.6): the facilitator and probe protocol the REQUEST names
/// are not kept: the responder probes its own (see `accept_direct_request`).
struct PendingRequest {
    session: SessionId,
    initiator_public: SocketAddr,
    initiator_local: Vec<SocketAddr>,
    asked_at_ms: u64,
    /// +ciris (leviculum#89): the REQUEST offered the two-sided commit.
    commit: bool,
    /// +ciris: the initiator's predicted ports.
    predicted: Vec<u16>,
    /// +ciris: the initiator asked to be sprayed.
    birthday: bool,
    /// +ciris (pair agreement): the REQUEST offered nomination.
    nominate: bool,
    /// +ciris (pair agreement): and its secret.
    nomination_secret: Option<wire::NominationSecret>,
    /// +ciris (gap 1): the initiator's reachable address (`"e"`).
    reachable: Option<SocketAddr>,
    /// +ciris (gap 1): the initiator understands reversal (`"w"`).
    reverses: bool,
}

/// +ciris: what the probe of `session` found, waiting for the host's last word
/// before it is sent to the peer. No `Debug`: it holds this node's addresses.
#[derive(Clone)]
struct HeldAddress {
    session: SessionId,
    public: SocketAddr,
    local: Vec<SocketAddr>,
    predicted: Vec<u16>,
    birthday: bool,
    asked_at_ms: u64,
}

impl core::fmt::Debug for HeldAddress {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("HeldAddress")
            .field("session", &self.session)
            .field("asked_at_ms", &self.asked_at_ms)
            .finish_non_exhaustive()
    }
}

/// +ciris: a link this node proposed on, for proposing again.
#[derive(Debug, Clone)]
pub(super) struct Retry {
    /// Attempts scheduled so far, an index into [`RETRY_BACKOFF_MS`].
    pub(super) attempt: usize,
    /// When to propose again; `None` while nothing is due.
    pub(super) due_ms: Option<u64>,
    /// The host payload of the proposal, sent again with each retry.
    payload: Option<Vec<u8>>,
    /// +ciris (leviculum#87): the facilitator the proposal named, asked again
    /// with each retry; `None`: the configured one, as it is by then.
    facilitator: Option<(SocketAddr, ProbeProtocol)>,
}

/// A link moved onto a direct interface, and where it was before.
#[derive(Debug, Clone, Copy)]
struct Attachment {
    link_id: LinkId,
    /// The upgrade session that put the link here; named in the fallback
    /// nudge.
    session: SessionId,
    previous: Option<usize>,
    /// When the link moved onto the direct interface.
    attached_at_ms: u64,
    /// +ciris (leviculum#100): this node proposed the upgrade.
    proposed: bool,
    /// +ciris (leviculum#131): the peer is known to have moved too, or to
    /// hold its move and to say so: by the two-sided commit, or because it
    /// was heard on the direct path.
    peer_moved: bool,
    /// +ciris (leviculum#122): when this end last gave the relay something of
    /// this link to carry ([`NodeCore::direct_link_refresh_relay`]).
    relay_used_ms: u64,
}

/// +ciris (leviculum#136): a direct path that no link has.
#[derive(Debug, Clone, Copy)]
enum Unowned {
    /// Kept until then ([`HELD_PATH_MS`]) for a link that comes up on it.
    /// `left` is how the link that is closed had it.
    Held { left: Attachment, until_ms: u64 },
    /// Given up. The driver was asked to close the interface and has not
    /// reported it down, so packets still arrive over it.
    Closing,
}

/// +ciris (leviculum#136): the direct path an unanswered dial of this node
/// depends on, kept with its retry state.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum DialledOver {
    /// The one on this interface: the request went there.
    Path(usize),
    /// One that has been given up. The request goes out again, once, as soon as
    /// there is a route.
    GivenUp,
}

/// A punched link waiting on the relay for a transfer to finish before it
/// moves.
#[derive(Debug, Clone, Copy)]
struct HeldMove {
    session: SessionId,
    /// The direct interface it would move onto.
    index: usize,
    proposed: bool,
    /// Both ends ran the two-sided commit, so the peer nudges when it goes
    /// back to the relay and lowers its MTU when it moves.
    commit: bool,
    /// When it started waiting, for [`DEFERRED_MOVE_TIMEOUT_MS`].
    since_ms: u64,
    /// +ciris (leviculum#107): the MTU the link moves at.
    mtu: u32,
}

/// +ciris (leviculum#133): what the two ends of a link told each other last of
/// the path each has to the other, where each takes a larger MTU later.
#[derive(Debug, Clone, Copy)]
struct PathMtus {
    /// The upgrade the path is from.
    session: SessionId,
    own: u32,
    peer: u32,
}

/// The node's direct-link state.
#[derive(Debug, Default)]
pub(crate) struct DirectLinks {
    config: DirectLinkConfig,
    /// Running sessions, by wire link id. At most one per link.
    pub(super) sessions: BTreeMap<LinkId, Session>,
    /// When each link last proposed, for the cooldown.
    last_proposal_ms: BTreeMap<LinkId, u64>,
    /// +ciris: the cooldowns a "not yet" lifted on each link: since when, and
    /// how many ([`MAX_NOT_YET_LIFTS`]).
    not_yet_lifts: BTreeMap<LinkId, (u64, u8)>,
    /// Established direct interfaces, by interface index.
    attached: BTreeMap<usize, Attachment>,
    /// +ciris (leviculum#136): the direct interfaces no link has, by index.
    unowned: BTreeMap<usize, Unowned>,
    /// Signals the channel could not take yet (window full or pacing), per
    /// link, in order. Flushed on every tick.
    outbox: BTreeMap<LinkId, VecDeque<Signal>>,
    /// The interface the link packet being processed arrived on.
    rx_iface: Option<usize>,
    /// Punched links waiting on the relay for a resource transfer to finish
    /// before they move.
    deferred: BTreeMap<LinkId, HeldMove>,
    /// +ciris (leviculum#98): what a lowered link's MTU was before.
    mtu_before_move: BTreeMap<LinkId, u32>,
    /// +ciris (leviculum#133): links whose MTU may still be raised, or that
    /// went back to their relay since. Kept there: what the peer said last may
    /// still be on its way.
    path_mtus: BTreeMap<LinkId, PathMtus>,
    /// Peer requests waiting for the host's answer (`AskHost`), by link.
    pending: BTreeMap<LinkId, PendingRequest>,
    /// +ciris: addresses waiting for the host's last word
    /// ([`DirectLinkConfig::confirm_address`]), by link.
    showing: BTreeMap<LinkId, HeldAddress>,
    /// +ciris (leviculum#89): punched links whose own punch succeeded,
    /// waiting for the peer's COMPLETE before they move: (session, direct
    /// interface, proposed). Nothing is sent on the interface meanwhile.
    committing: BTreeMap<LinkId, (SessionId, usize, bool)>,
    /// +ciris: links this node proposed on, and their retry schedule.
    pub(super) retries: BTreeMap<LinkId, Retry>,
    /// +ciris (third review, the gate): the host's decision, per link,
    /// whether this node may escalate a punch toward that peer (knocks,
    /// spray, birthday sockets). Absent: the default rule
    /// ([`NodeCore::direct_link_escalation_allowed`]).
    pub(super) escalation_trust: BTreeMap<LinkId, bool>,
    /// +ciris (review pass 5, item 1): the session whose commit wait ran out
    /// on this link after this side sent its COMPLETE. The peer may have
    /// moved on that COMPLETE (and lowered its MTU); its own COMPLETE, if it
    /// comes, says so, and then this side lowers too. A side lowers exactly
    /// when it holds both COMPLETEs. +ciris (leviculum#107): with the path
    /// MTU this side's COMPLETE carried, which the peer's late one is
    /// agreed with.
    pub(super) committing_aborted: BTreeMap<LinkId, (SessionId, Option<u32>)>,
    /// +ciris (fourth review): links whose running punch escalates on the
    /// DEFAULT rule (no host decision), at most [`MAX_DEFAULT_ESCALATIONS`].
    default_escalating: BTreeSet<LinkId>,
    /// +ciris: proposals are not retried ([`NodeCore::set_direct_link_retry`]).
    retry_off: bool,
    pub(super) jobs: VecDeque<DirectLinkJob>,
    /// +ciris (leviculum#100): NAT reports and how sessions ended.
    pub(super) nat: super::nat_report::NatState,
    /// +ciris (leviculum#107), tests only: send COMPLETE without the path
    /// MTU, as a peer from before the field does.
    #[cfg(test)]
    pub(super) legacy_complete: bool,
    /// +ciris (leviculum#133), tests only: behave as a leviculum that knows no
    /// later path MTU, but the one in the COMPLETE.
    #[cfg(test)]
    pub(super) legacy_path_mtu: bool,
    /// +ciris (leviculum#131), tests only: read any authenticated relayed
    /// packet past the grace as the peer's return, as before.
    #[cfg(test)]
    pub(super) legacy_return: bool,
    /// +ciris (leviculum#136), tests only: a direct path goes with the link
    /// that had it, unless another one is attached to it, as before.
    #[cfg(test)]
    pub(super) legacy_close: bool,
    /// +ciris: what each link's last punch on this side sent, until the
    /// event that ends the attempt carries it.
    punch_counts: BTreeMap<LinkId, crate::direct_link::PunchCounts>,
}

/// The tag of a path request for `destination` made at `now_ms`.
fn path_tag(destination: &DestinationHash, now_ms: u64) -> [u8; TRUNCATED_HASHBYTES] {
    let mut tag = [0u8; TRUNCATED_HASHBYTES];
    tag[..8].copy_from_slice(&now_ms.to_be_bytes());
    tag[8..].copy_from_slice(&destination.as_bytes()[..8]);
    tag
}

impl DirectLinks {
    /// +ciris: the peer's host has not decided yet. The next proposal on the
    /// link, from either end, does not wait out the cooldown of this one, at
    /// most [`MAX_NOT_YET_LIFTS`] times per cooldown.
    fn lift_cooldown_for_not_yet(&mut self, link_id: LinkId, now_ms: u64) {
        let lifts = self.not_yet_lifts.entry(link_id).or_insert((now_ms, 0));
        if now_ms.saturating_sub(lifts.0) >= PROPOSAL_COOLDOWN_MS {
            *lifts = (now_ms, 0);
        }
        if lifts.1 < MAX_NOT_YET_LIFTS {
            lifts.1 += 1;
            self.last_proposal_ms.remove(&link_id);
        }
    }

    #[cfg(test)]
    pub(super) fn note_proposal_for_test(&mut self, link_id: LinkId, now_ms: u64) {
        self.last_proposal_ms.insert(link_id, now_ms);
    }

    pub(super) fn link_of_session(&self, session: &SessionId) -> Option<LinkId> {
        self.sessions
            .iter()
            .find(|(_, s)| s.id() == session)
            .map(|(link_id, _)| *link_id)
    }

    fn interface_of_link(&self, link_id: &LinkId) -> Option<usize> {
        self.attached
            .iter()
            .find(|(_, a)| &a.link_id == link_id)
            .map(|(idx, _)| *idx)
    }

    /// An upgrade is under way on the link, so its peer may be on the far
    /// side of the move already (leviculum#98).
    pub(super) fn is_moving(&self, link_id: &LinkId) -> bool {
        self.sessions.contains_key(link_id)
            || self.committing.contains_key(link_id)
            || self.deferred.contains_key(link_id)
    }

    /// The part size to receive `adv` at, for a link that may be crossing a
    /// move.
    pub(super) fn part_sizes(
        &self,
        link_id: &LinkId,
        link: &crate::link::Link,
        adv: &crate::resource::ResourceAdvertisement,
    ) -> (usize, Option<usize>) {
        use crate::resource::incoming::{part_size_range, resolve_part_size};
        use crate::resource::resource_sdu;
        let mtu = link.negotiated_mtu();
        let relayed = self.mtu_before_move.get(link_id).copied();
        #[cfg(test)]
        if self.legacy_path_mtu {
            let other = relayed.or_else(|| {
                self.is_moving(link_id)
                    .then_some(self.move_mtu(link_id).min(mtu))
            });
            let other = other.filter(|o| *o != mtu).map(resource_sdu);
            return resolve_part_size(adv, resource_sdu(mtu), other);
        }
        // The two ends cross a move at different moments, so the peer may
        // have cut for the MTU this link left, or the one it is moving to.
        // +ciris (leviculum#133): or for any between them: whoever hears first
        // what the path carries is ahead of the other for as long as its word
        // takes.
        let crossing = relayed.is_some() || self.is_moving(link_id);
        let most = relayed.unwrap_or(mtu);
        let least = most.min(crate::constants::MTU as u32);
        let others = crossing
            .then(|| part_size_range(adv, resource_sdu(least), resource_sdu(most)))
            .flatten();
        resolve_part_size(adv, resource_sdu(mtu), others.into_iter().flatten())
    }

    /// Lower the link for a direct interface, keeping what it had: a peer
    /// may have cut a resource for it (leviculum#98).
    ///
    /// +ciris (leviculum#133): or raise it, where both ends do: to what an
    /// upgrade agreed after an earlier one on a narrower path, or to what the
    /// path turned out to carry. Never past what the link had on its relay, so
    /// what is on its way when the link goes back fits there too.
    fn lower_for_move(&mut self, link_id: LinkId, link: &mut crate::link::Link, mtu: u32) {
        let before = link.negotiated_mtu();
        link.lower_mtu(mtu);
        if link.negotiated_mtu() < before {
            self.mtu_before_move.entry(link_id).or_insert(before);
        }
        if let (Some(relayed), true) = (
            self.mtu_before_move.get(&link_id),
            self.path_mtus.contains_key(&link_id),
        ) {
            link.raise_mtu(mtu.min(*relayed));
        }
    }

    /// +ciris (leviculum#133): note the path MTUs that two COMPLETEs carried,
    /// this end's and the peer's. `None`: one of them takes no other later.
    fn note_path_mtus(&mut self, link_id: LinkId, session: SessionId, mtus: Option<(u32, u32)>) {
        #[cfg(test)]
        let mtus = mtus.filter(|_| !self.legacy_path_mtu);
        match mtus {
            Some((own, peer)) => self
                .path_mtus
                .insert(link_id, PathMtus { session, own, peer }),
            None => self.path_mtus.remove(&link_id),
        };
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Replace the direct-link settings. Running sessions keep going.
    pub fn set_direct_link_config(&mut self, config: DirectLinkConfig) {
        self.direct_links.config = config;
    }

    /// The direct-link settings.
    pub fn direct_link_config(&self) -> DirectLinkConfig {
        self.direct_links.config
    }

    /// The direct interface a link has been moved onto, if any.
    pub fn direct_link_interface(&self, link_id: &LinkId) -> Option<usize> {
        let link_id = self.resolve_link_id(link_id);
        self.direct_links.interface_of_link(&link_id)
    }

    /// Start upgrading `link_id` to a direct path.
    ///
    /// Only call this for a peer known to implement the upgrade (another
    /// leviculum node or an rns-rs node): a Python RNS peer cannot skip the
    /// REQUEST, and its channel stalls behind it (see [`crate::direct_link`]).
    ///
    /// The outcome arrives later as [`NodeEvent::DirectLinkEstablished`] or
    /// [`NodeEvent::DirectLinkFailed`].
    pub fn propose_direct_link(
        &mut self,
        link_id: &LinkId,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        self.propose_direct_link_with(link_id, None)
    }

    /// [`propose_direct_link`](Self::propose_direct_link), with opaque bytes
    /// for the responder's host (+ciris, leviculum#88; CIRIS: the
    /// requester's signed contact grant). Under `AskHost` the responder's
    /// [`NodeEvent::DirectLinkRequested`] carries them; leviculum never reads
    /// them. At most [`wire::MAX_HOST_PAYLOAD`] bytes, and the REQUEST that
    /// carries them must fit the link's channel MDU.
    pub fn propose_direct_link_with(
        &mut self,
        link_id: &LinkId,
        host_payload: Option<Vec<u8>>,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        self.propose_direct_link_via(link_id, None, host_payload)
    }

    /// [`propose_direct_link_with`](Self::propose_direct_link_with), asking
    /// `facilitator` in place of the configured one, which need not be set
    /// (+ciris, leviculum#87). The retries of this proposal ask it too; other
    /// proposals, and answers to the peer's, do not.
    pub fn propose_direct_link_via(
        &mut self,
        link_id: &LinkId,
        facilitator: Option<(SocketAddr, ProbeProtocol)>,
        host_payload: Option<Vec<u8>>,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let now_ms = self.transport.clock().now_ms();
        // The host proposing starts a fresh retry schedule; one refused up
        // front leaves the schedule it found.
        let before = self.direct_links.retries.insert(
            link_id,
            Retry {
                attempt: 0,
                due_ms: None,
                payload: host_payload.clone(),
                facilitator,
            },
        );
        if let Err(e) = self.start_direct_link_proposal(link_id, facilitator, host_payload, now_ms)
        {
            match before {
                Some(before) => self.direct_links.retries.insert(link_id, before),
                None => self.direct_links.retries.remove(&link_id),
            };
            return Err(e);
        }
        Ok(self.process_events_and_actions())
    }

    /// The refusal of a send on a link already sending, naming the link: the
    /// error alone cannot say which (leviculum#98).
    pub(super) fn transfer_in_progress(&self, link_id: &LinkId) -> crate::resource::ResourceError {
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            "send_resource: transfer in progress"
        );
        crate::resource::ResourceError::TransferInProgress
    }

    /// +ciris (third review, the gate): the host's trust decision for one
    /// link: may a punch on it escalate (knock the peer's predicted ports,
    /// spray its IP, hold birthday sockets open toward it)? `None` returns
    /// the link to the default rule. CIRIS answers it from consent (own
    /// nodes, mutual contacts, serve seats: the only peers that may hold a
    /// link at all, CC 5.4.6).
    ///
    /// Only for a link this node holds (fourth review item 5): a decision
    /// for an unknown or closed link is dropped, not kept.
    pub fn set_direct_link_escalation(&mut self, link_id: &LinkId, allowed: Option<bool>) {
        let link_id = self.resolve_link_id(link_id);
        match allowed {
            Some(a) => {
                if self.links.contains_key(&link_id) {
                    self.direct_links.escalation_trust.insert(link_id, a);
                }
            }
            None => {
                self.direct_links.escalation_trust.remove(&link_id);
            }
        }
    }

    /// +ciris (third review, the gate): whether a punch on `link_id`, in
    /// `role`, may escalate. Decided by trust in the PEER, not by the answer
    /// policy: the host's decision when it gave one; otherwise never under
    /// accept_all; yes when this node initiated the link to a peer it chose;
    /// under ask_host, yes for a request the host accepted (the session
    /// exists only then). Under identified_only, NO by default (fourth
    /// review item 2): an identity costs nothing to make, so being
    /// identified is not trust; the host decides.
    pub fn direct_link_escalation_allowed(&self, link_id: &LinkId, role: Role) -> bool {
        self.direct_link_escalation(link_id, role).0
    }

    /// +ciris: take (or keep) one of the MAX_DEFAULT_ESCALATIONS places for
    /// `link_id`; false when they are all taken by other links.
    fn reserve_default_escalation(&mut self, link_id: LinkId) -> bool {
        let d = &mut self.direct_links.default_escalating;
        if d.contains(&link_id) || d.len() < MAX_DEFAULT_ESCALATIONS {
            d.insert(link_id);
            true
        } else {
            false
        }
    }

    /// The gate's answer, and whether the host gave it (true) or the
    /// default rule did (false).
    fn direct_link_escalation(&self, link_id: &LinkId, role: Role) -> (bool, bool) {
        let link_id = self.resolve_link_id(link_id);
        if let Some(a) = self.direct_links.escalation_trust.get(&link_id) {
            return (*a, true);
        }
        let Some(link) = self.links.get(&link_id) else {
            return (false, false);
        };
        let allowed = match self.direct_links.config.policy {
            DirectLinkPolicy::AcceptAll => false,
            _ if link.is_initiator() => true,
            DirectLinkPolicy::IdentifiedOnly => false,
            DirectLinkPolicy::AskHost => role == Role::Responder,
            DirectLinkPolicy::Reject => false,
        };
        (allowed, false)
    }

    /// +ciris (fourth review item 4): the link's establishment retried
    /// under a fresh id (#66): the host's decision moves with it.
    pub(super) fn direct_link_rekeyed(&mut self, old: &LinkId, new: &LinkId) {
        if let Some(a) = self.direct_links.escalation_trust.remove(old) {
            self.direct_links.escalation_trust.insert(*new, a);
        }
    }

    /// +ciris: stop or resume retrying failed proposals (on by default).
    /// Off, a failed upgrade stays failed until the host proposes again.
    pub fn set_direct_link_retry(&mut self, enabled: bool) {
        self.direct_links.retry_off = !enabled;
        if !enabled {
            for retry in self.direct_links.retries.values_mut() {
                retry.due_ms = None;
            }
        }
    }

    /// The body of a proposal, for the host's call and for a retry.
    fn start_direct_link_proposal(
        &mut self,
        link_id: LinkId,
        named: Option<(SocketAddr, ProbeProtocol)>,
        host_payload: Option<Vec<u8>>,
        now_ms: u64,
    ) -> Result<(), DirectLinkError> {
        let config = &self.direct_links.config;
        let (facilitator, protocol) = named
            .or_else(|| config.facilitator.map(|f| (f, config.protocol)))
            .ok_or(DirectLinkError::NoFacilitator)?;
        let (link_key, link_mdu) = match self.links.get(&link_id) {
            Some(link) if link.state() == LinkState::Active => (
                *link.link_key().ok_or(DirectLinkError::NoActiveLink)?,
                link.mdu(),
            ),
            _ => return Err(DirectLinkError::NoActiveLink),
        };
        if self.waits_for_a_host_key(&link_id) {
            return Err(DirectLinkError::NoHostKey);
        }
        // The REQUEST's fixed fields take well under 256 bytes; the payload
        // has to fit beside them in one channel message.
        if let Some(payload) = &host_payload {
            if payload.len() > wire::MAX_HOST_PAYLOAD || payload.len() + 256 > link_mdu {
                return Err(DirectLinkError::PayloadTooLarge);
            }
        }
        if self.direct_links.sessions.contains_key(&link_id)
            || self.direct_links.deferred.contains_key(&link_id)
            || self.direct_links.pending.contains_key(&link_id)
            || self.direct_links.interface_of_link(&link_id).is_some()
        {
            return Err(DirectLinkError::AlreadyUpgrading);
        }
        if let Some(last) = self.direct_links.last_proposal_ms.get(&link_id) {
            if now_ms.saturating_sub(*last) < PROPOSAL_COOLDOWN_MS {
                return Err(DirectLinkError::CoolingDown);
            }
        }

        let mut session_id = [0u8; 16];
        self.rng.fill_bytes(&mut session_id);
        let token = wire::punch_token(&link_key, &session_id);
        let (mut session, steps) =
            Session::initiate(session_id, token, facilitator, protocol, now_ms);
        session.set_host_payload(host_payload);
        // +ciris (pair agreement): the nomination secret, carried only in
        // the REQUEST on the encrypted link.
        let mut secret = [0u8; wire::NOMINATION_SECRET_LEN];
        self.rng.fill_bytes(&mut secret);
        session.set_nomination_secret(Some(wire::NominationSecret(secret)));
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            session = %HexShort(&session_id),
            facilitator = "own",
            "direct link: proposing"
        );
        // +ciris (leviculum#100): addresses at debug only.
        crate::tracing::debug!(session = %HexShort(&session_id), %facilitator, "direct link: proposing via");
        self.direct_links.last_proposal_ms.insert(link_id, now_ms);
        self.direct_links.sessions.insert(link_id, session);
        self.apply_direct_link_steps(link_id, steps, now_ms);
        Ok(())
    }

    /// +ciris: schedule this node's next proposal on `link_id`, if it
    /// proposed there and has attempts left.
    fn schedule_direct_link_retry(&mut self, link_id: LinkId, now_ms: u64) {
        if self.direct_links.retry_off {
            return;
        }
        let random = self.rng.next_u32();
        let Some(retry) = self.direct_links.retries.get_mut(&link_id) else {
            return;
        };
        let Some(wait) = RETRY_BACKOFF_MS.get(retry.attempt) else {
            self.direct_links.retries.remove(&link_id);
            return;
        };
        let wait = jittered(*wait, random);
        retry.attempt += 1;
        retry.due_ms = Some(now_ms.saturating_add(wait));
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            attempt = retry.attempt,
            wait_ms = wait,
            "direct link: proposing again later"
        );
    }

    /// +ciris (fourth review item 1): propose again after `wait_ms`
    /// (jittered), without spending a step of [`RETRY_BACKOFF_MS`]: a peer
    /// that refused UNSUPPORTED is asked this rarely for as long as the
    /// link lives.
    fn schedule_direct_link_retry_after(&mut self, link_id: LinkId, now_ms: u64, wait_ms: u64) {
        if self.direct_links.retry_off {
            return;
        }
        let random = self.rng.next_u32();
        let Some(retry) = self.direct_links.retries.get_mut(&link_id) else {
            return;
        };
        let wait = jittered(wait_ms, random);
        retry.due_ms = Some(now_ms.saturating_add(wait));
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            wait_ms = wait,
            "direct link: the peer has no facilitator; proposing again much later"
        );
    }

    /// +ciris: propose again where a retry is due.
    fn run_due_direct_link_retries(&mut self, now_ms: u64) {
        let due: Vec<_> = self
            .direct_links
            .retries
            .iter_mut()
            .filter(|(_, r)| r.due_ms.is_some_and(|d| d <= now_ms))
            .map(|(link_id, r)| {
                r.due_ms = None;
                (*link_id, r.facilitator, r.payload.clone())
            })
            .collect();
        for (link_id, facilitator, payload) in due {
            match self.start_direct_link_proposal(link_id, facilitator, payload, now_ms) {
                Ok(()) => {}
                // The peer proposed meanwhile, or the link is already direct:
                // nothing to retry.
                Err(DirectLinkError::AlreadyUpgrading) => {}
                Err(DirectLinkError::CoolingDown | DirectLinkError::ChannelBusy) => {
                    let wait = jittered(PROPOSAL_COOLDOWN_MS, self.rng.next_u32());
                    if let Some(retry) = self.direct_links.retries.get_mut(&link_id) {
                        retry.due_ms = Some(now_ms.saturating_add(wait));
                    }
                }
                Err(_) => {
                    self.direct_links.retries.remove(&link_id);
                }
            }
        }
    }

    #[cfg(test)]
    pub(crate) fn direct_link_outbox_len(&self) -> usize {
        self.direct_links.outbox.values().map(VecDeque::len).sum()
    }

    /// Take the driver's pending work, oldest first.
    pub fn take_direct_link_jobs(&mut self) -> Vec<DirectLinkJob> {
        self.direct_links.jobs.drain(..).collect()
    }

    /// The driver's probe for `session` finished: the reflexive address, or
    /// `None` if the facilitator never answered.
    pub fn direct_link_probed(
        &mut self,
        session: &SessionId,
        public: Option<SocketAddr>,
    ) -> crate::transport::TickOutput {
        self.direct_link_probed_with_local(session, public, Vec::new())
    }

    /// +ciris — [`Self::direct_link_probed`], with this node's host
    /// candidates (the probe socket's LAN address), sent to the peer so it can
    /// punch them when both ends share a NAT.
    pub fn direct_link_probed_with_local(
        &mut self,
        session: &SessionId,
        public: Option<SocketAddr>,
        local: Vec<SocketAddr>,
    ) -> crate::transport::TickOutput {
        self.direct_link_probed_with_candidates(session, public, local, Vec::new(), false)
    }

    /// +ciris — [`Self::direct_link_probed_with_local`], with the ports this
    /// node predicts its NAT will map toward the peer, sent to the peer to
    /// punch (see [`wire::MAX_PREDICTED_PORTS`]), and whether its NAT is
    /// random (`birthday`: the peer is asked to spray, see
    /// [`wire::MAX_SPRAY_PORTS`]).
    pub fn direct_link_probed_with_candidates(
        &mut self,
        session: &SessionId,
        public: Option<SocketAddr>,
        local: Vec<SocketAddr>,
        predicted: Vec<u16>,
        birthday: bool,
    ) -> crate::transport::TickOutput {
        let waiting = self.direct_links.link_of_session(session).and_then(|l| {
            let s = self.direct_links.sessions.get(&l)?;
            (s.phase() == Phase::Discovering).then_some((l, s.role()))
        });
        if let (true, Some((link_id, role)), Some(public)) =
            (self.direct_links.config.confirm_address, waiting, public)
        {
            let asked_at_ms = self.transport.clock().now_ms();
            self.direct_links.showing.insert(
                link_id,
                HeldAddress {
                    session: *session,
                    public,
                    local,
                    predicted,
                    birthday,
                    asked_at_ms,
                },
            );
            self.events.push(NodeEvent::DirectLinkAddressDue {
                link_id,
                proposed: role == Role::Initiator,
            });
            return self.process_events_and_actions();
        }
        self.direct_link_probe_done(session, public, local, predicted, birthday)
    }

    /// +ciris: the host's yes to a [`NodeEvent::DirectLinkAddressDue`]: the
    /// address goes to the peer and the attempt goes on.
    ///
    /// # Errors
    /// [`DirectLinkError::NoAttempt`] when no address waits on the link (the
    /// attempt ended, or the answer came too late); nothing is sent.
    pub fn show_direct_link_address(
        &mut self,
        link_id: &LinkId,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let h = self
            .direct_links
            .showing
            .remove(&link_id)
            .ok_or(DirectLinkError::NoAttempt)?;
        Ok(self.direct_link_probe_done(
            &h.session,
            Some(h.public),
            h.local,
            h.predicted,
            h.birthday,
        ))
    }

    /// +ciris: end whatever attempt runs on `link_id` now, at any point before
    /// the link is on its direct path: a held request, the probe, an address
    /// waiting to go out or queued on the channel, the punch, a move held for a
    /// transfer. The peer hears `refusal` as a REJECT where it knows of the
    /// attempt, and [`NodeEvent::DirectLinkFailed`] says [`Failure::Ended`].
    /// For a link already on its direct path see [`Self::retire_direct_link`].
    ///
    /// # Errors
    /// [`DirectLinkError::NoAttempt`] when nothing runs on the link.
    pub fn end_direct_link_attempt(
        &mut self,
        link_id: &LinkId,
        refusal: DirectLinkRefusal,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let now_ms = self.transport.clock().now_ms();
        if let Some(request) = self.direct_links.pending.remove(&link_id) {
            let reason = refusal.reason();
            self.refuse_held_request(link_id, request, reason, "the host ended it", now_ms);
        } else if self.direct_links.sessions.contains_key(&link_id) {
            self.end_attempt(link_id, refusal.reason(), now_ms);
        } else if let Some(held) = self.direct_links.deferred.remove(&link_id) {
            let reason = refusal.reason();
            self.give_up_held_move(link_id, held, Failure::Ended(reason), true, now_ms);
            if !wire::reject_is_not_now(reason) {
                self.direct_links.retries.remove(&link_id);
            }
        } else {
            return Err(DirectLinkError::NoAttempt);
        }
        Ok(self.process_events_and_actions())
    }

    /// End the running session of `link_id` for this node's host, telling the
    /// peer if it knows of the session: a proposer still probing has sent
    /// nothing yet.
    fn end_attempt(&mut self, link_id: LinkId, reason: u8, now_ms: u64) {
        let Some(s) = self.direct_links.sessions.get(&link_id) else {
            return;
        };
        let session = *s.id();
        if s.role() == Role::Responder || s.phase() != Phase::Discovering {
            self.send_direct_link_signal(&link_id, &Signal::Reject { session, reason }, now_ms);
        }
        self.end_direct_link_session(link_id, Some(Failure::Ended(reason)));
    }

    fn direct_link_probe_done(
        &mut self,
        session: &SessionId,
        public: Option<SocketAddr>,
        local: Vec<SocketAddr>,
        predicted: Vec<u16>,
        birthday: bool,
    ) -> crate::transport::TickOutput {
        let now_ms = self.transport.clock().now_ms();
        if let Some(link_id) = self.direct_links.link_of_session(session) {
            // +ciris (fourth review item 6): "b" asks the PEER to spray
            // toward us, which helps only if this end may hold its birthday
            // sockets open: our own gate decides whether we say it.
            // +ciris (review pass 5, item 5): and the cap on concurrent
            // default-rule escalations: a slot is reserved here, the moment
            // "b" is promised, and released with the session.
            let role = self.direct_links.sessions.get(&link_id).map(|s| s.role());
            let own_gate = match role {
                Some(role) if birthday => {
                    let (allowed, by_host) = self.direct_link_escalation(&link_id, role);
                    allowed && (by_host || self.reserve_default_escalation(link_id))
                }
                _ => false,
            };
            let birthday = birthday && own_gate;
            let steps = match self.direct_links.sessions.get_mut(&link_id) {
                Some(s) => match public {
                    Some(addr) => {
                        s.set_own_birthday(birthday);
                        s.probed_with_candidates(addr, local, predicted, now_ms)
                    }
                    None => s.probe_failed(),
                },
                None => Vec::new(),
            };
            self.apply_direct_link_steps(link_id, steps, now_ms);
        } else {
            // The session ended while the probe ran; its socket is orphaned.
            self.direct_links
                .jobs
                .push_back(DirectLinkJob::Release { session: *session });
        }
        self.process_events_and_actions()
    }

    /// +ciris (gap 1): where `session`'s socket is reachable from anywhere
    /// (its router's mapping, or its own address on no NAT), as the driver
    /// found it while probing. Call it before
    /// [`Self::direct_link_probed_found`] (or its siblings): the REQUEST or
    /// READY they send carries it as `"e"`. A session that ended meanwhile
    /// is ignored.
    pub fn note_direct_link_reachable(
        &mut self,
        session: &SessionId,
        reachable: Option<SocketAddr>,
    ) {
        if let Some(link_id) = self.direct_links.link_of_session(session) {
            if let Some(s) = self.direct_links.sessions.get_mut(&link_id) {
                if s.id() == session {
                    s.set_own_reachable(reachable);
                }
            }
        }
    }

    /// +ciris — [`Self::direct_link_probed_with_candidates`], with what the
    /// probe found: emits [`NodeEvent::DirectLinkProbed`] (classes and
    /// counts, no address) for a session still running, then proceeds as
    /// that method does.
    #[allow(clippy::too_many_arguments)]
    pub fn direct_link_probed_found(
        &mut self,
        session: &SessionId,
        public: Option<SocketAddr>,
        local: Vec<SocketAddr>,
        predicted: Vec<u16>,
        birthday: bool,
        findings: crate::direct_link::ProbeFindings,
    ) -> crate::transport::TickOutput {
        if let Some(link_id) = self.direct_links.link_of_session(session) {
            self.events.push(NodeEvent::DirectLinkProbed {
                link_id,
                mapping: findings.mapping,
                evidence: findings.evidence,
                predicted: u8::try_from(predicted.len()).unwrap_or(u8::MAX),
                birthday,
                second_observer_answered: findings.second_observer_answered,
                distinct_ip_observer: findings.distinct_ip_observer,
                pooled: findings.pooled,
                filtering: findings.filtering,
            });
        }
        self.direct_link_probed_with_candidates(session, public, local, predicted, birthday)
    }

    /// +ciris — [`Self::direct_link_punched`], with what this side's punch
    /// sent, which the attempt's `DirectLinkEstablished` or
    /// `DirectLinkFailed` then carries.
    pub fn direct_link_punched_counted(
        &mut self,
        session: &SessionId,
        interface_index: Option<usize>,
        counts: crate::direct_link::PunchCounts,
    ) -> crate::transport::TickOutput {
        self.note_direct_link_punch(session, counts);
        self.direct_link_punched(session, interface_index)
    }

    /// +ciris: record what this side's punch for `session` sent, for a punch
    /// whose interface is still being brought up (the driver calls
    /// [`Self::direct_link_punched`] once it is live).
    pub fn note_direct_link_punch(
        &mut self,
        session: &SessionId,
        counts: crate::direct_link::PunchCounts,
    ) {
        if let Some(link_id) = self.direct_links.link_of_session(session) {
            self.direct_links.punch_counts.insert(link_id, counts);
        }
    }

    /// The counts the attempt's closing event carries; zero when this side
    /// did not punch.
    fn take_punch_counts(&mut self, link_id: &LinkId) -> crate::direct_link::PunchCounts {
        self.direct_links
            .punch_counts
            .remove(link_id)
            .unwrap_or_default()
    }

    /// The driver's punch for `session` finished. `Some(index)` is the direct
    /// interface the driver brought up and registered; `None` means the punch
    /// failed.
    ///
    /// If the session ended in the meantime (its link closed), an interface
    /// brought up for it is handed straight back as a `CloseInterface` job.
    pub fn direct_link_punched(
        &mut self,
        session: &SessionId,
        interface_index: Option<usize>,
    ) -> crate::transport::TickOutput {
        let now_ms = self.transport.clock().now_ms();
        match self.direct_links.link_of_session(session) {
            Some(link_id) => {
                let path_mtu = interface_index.and_then(|i| self.direct_path_mtu(i));
                let steps = match self.direct_links.sessions.get_mut(&link_id) {
                    Some(s) => s.punched_with_mtu(interface_index.is_some(), path_mtu, now_ms),
                    None => Vec::new(),
                };
                if steps.contains(&Step::Established) {
                    if let Some(index) = interface_index {
                        let (proposed, commit) = self
                            .direct_links
                            .sessions
                            .get(&link_id)
                            .map_or((false, false), |s| {
                                (s.role() == Role::Initiator, s.commit())
                            });
                        self.move_or_hold(link_id, *session, index, proposed, commit, now_ms);
                    }
                } else if let (Some(index), true) = (
                    interface_index,
                    self.direct_links
                        .sessions
                        .get(&link_id)
                        .is_some_and(|s| s.phase() == Phase::Committing),
                ) {
                    // +ciris (leviculum#89): this side's punch succeeded; the
                    // link moves when the peer's COMPLETE says its side did.
                    let proposed = self
                        .direct_links
                        .sessions
                        .get(&link_id)
                        .is_some_and(|s| s.role() == Role::Initiator);
                    self.direct_links
                        .committing
                        .insert(link_id, (*session, index, proposed));
                } else if let Some(index) = interface_index {
                    // The session was no longer punching, so nothing can use
                    // the interface.
                    self.give_up_direct_path(index, true);
                }
                self.apply_direct_link_steps(link_id, steps, now_ms);
            }
            None => {
                if let Some(index) = interface_index {
                    self.give_up_direct_path(index, true);
                }
                self.direct_links
                    .jobs
                    .push_back(DirectLinkJob::Release { session: *session });
            }
        }
        self.process_events_and_actions()
    }

    /// Move the punched link, or hold it on the relay while a transfer runs:
    /// one cut for the link's present MTU may carry parts no UDP datagram can
    /// (Codex review on #74).
    fn move_or_hold(
        &mut self,
        link_id: LinkId,
        session: SessionId,
        index: usize,
        proposed: bool,
        commit: bool,
        now_ms: u64,
    ) {
        let mtus = self
            .direct_links
            .sessions
            .get(&link_id)
            .and_then(Session::path_mtus);
        self.direct_links.note_path_mtus(link_id, session, mtus);
        let held = HeldMove {
            session,
            index,
            proposed,
            commit,
            since_ms: now_ms,
            // +ciris (leviculum#107): settled by the session's COMPLETEs.
            mtu: self.direct_links.move_mtu(&link_id),
        };
        if self.resources_in_flight(&link_id, held.mtu) {
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(&session),
                interface = index,
                timeout_ms = DEFERRED_MOVE_TIMEOUT_MS,
                "direct link: punched, the move waits for a transfer to finish"
            );
            self.direct_links.deferred.insert(link_id, held);
        } else {
            self.attach_direct_link(link_id, held, now_ms);
        }
        // The path may have shown more since this end's COMPLETE.
        self.tell_path_mtu(link_id, index, now_ms);
    }

    /// A held move will not happen: say why, and leave nobody on the other
    /// side of it (leviculum#98). A peer that already moved is nudged back,
    /// unless it is the one that left; with the two-sided commit it lowered
    /// its MTU, so this end follows, or the ends disagree on the link MDU for
    /// the rest of the link's life. A transfer under way keeps its own part
    /// size and finishes on the relay.
    fn give_up_held_move(
        &mut self,
        link_id: LinkId,
        held: HeldMove,
        failure: Failure,
        interface_still_up: bool,
        now_ms: u64,
    ) {
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            session = %HexShort(&held.session),
            interface = held.index,
            ?failure,
            "direct link: held move given up, link stays on its current path"
        );
        self.give_up_direct_path(held.index, interface_still_up);
        if held.commit {
            if let Some(link) = self.links.get_mut(&link_id) {
                self.direct_links.lower_for_move(link_id, link, held.mtu);
            }
        }
        if failure != Failure::PeerFellBack {
            self.send_direct_link_nudge(&link_id, held.session, now_ms);
        }
        self.record_direct_link_outcome(
            link_id,
            held.session,
            held.proposed,
            crate::direct_link::DirectLinkOutcome::of_failure(failure),
        );
        let punch = self.take_punch_counts(&link_id);
        self.events.push(NodeEvent::DirectLinkFailed {
            link_id,
            failure,
            proposed: held.proposed,
            punch,
        });
        self.schedule_direct_link_retry(link_id, now_ms);
    }

    /// Move the link onto its new interface and say so.
    fn attach_direct_link(&mut self, link_id: LinkId, moved: HeldMove, now_ms: u64) {
        let HeldMove {
            session,
            index,
            proposed,
            commit,
            mtu,
            ..
        } = moved;
        // +ciris (leviculum#136): the link may have a direct path already, as
        // the one that kept it when the link punched for it was closed. It
        // leaves that one, which is no fallback then.
        let had = self.direct_links.interface_of_link(&link_id);
        let left = had.and_then(|had| Some((had, self.direct_links.attached.remove(&had)?)));
        let Some(link) = self.links.get_mut(&link_id) else {
            self.give_up_direct_path(index, true);
            return;
        };
        // The fallback is the interface the link used until now, if it still
        // exists: one that went down meanwhile (while the punch ran, or while
        // the link waited out a transfer) is no fallback (Codex review on
        // #78); handle_interface_down does not repoint links.
        let previous = link
            .attached_interface()
            .filter(|prev| Some(*prev) != had)
            .filter(|prev| self.transport.interface_name(*prev).is_some());
        link.set_attached_interface(index);
        // A link that came up over TCP may have negotiated far more than a
        // UDP datagram on the open internet carries. Both ends lower it to
        // the same ceiling here, as rns-rs does, so they keep agreeing on the
        // link MDU (leviculum#70 review). Never raised. +ciris
        // (leviculum#107): the ceiling is the probed path MTU when both ends
        // sent theirs, `DIRECT_LINK_MTU` otherwise.
        self.direct_links.lower_for_move(link_id, link, mtu);
        // The direct path just proved itself both ways; do not let a stale
        // timer that was running on the relayed path fire against it.
        link.record_inbound(now_ms);
        // A punch both ways is the peer answering: a link that went stale on
        // the relay while the punch ran is live again, as any authenticated
        // inbound traffic would make it (Codex review on #74).
        let recovered = link.state() == LinkState::Stale;
        if recovered {
            link.set_state(LinkState::Active);
        }
        let is_initiator = link.is_initiator();
        let confined = link.toward().is_some();
        let destination = *link.destination_hash();
        self.direct_links.attached.insert(
            index,
            Attachment {
                link_id,
                session,
                previous,
                attached_at_ms: now_ms,
                proposed,
                peer_moved: commit,
                relay_used_ms: now_ms,
            },
        );
        if let Some((had, left)) = left {
            self.direct_path_left(had, left);
        }
        // A path that came up starts the retry schedule over, for when it
        // is lost.
        if let Some(retry) = self.direct_links.retries.get_mut(&link_id) {
            retry.attempt = 0;
            retry.due_ms = None;
        }
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            interface = index,
            previous = ?previous,
            "direct link: established, link moved onto the direct interface"
        );
        self.record_direct_link_outcome(
            link_id,
            session,
            proposed,
            crate::direct_link::DirectLinkOutcome::Established,
        );
        if recovered {
            self.events.push(NodeEvent::LinkRecovered { link_id });
        }
        let punch = self.take_punch_counts(&link_id);
        self.events.push(NodeEvent::DirectLinkEstablished {
            link_id,
            interface_index: index,
            proposed,
            punch,
        });
        // The initiator linked to a destination it can name: ask for it over
        // the new interface, so the owner's announce answer installs a
        // one-hop path and fresh traffic to it (not just this link) goes
        // direct. Best effort; the responder side learns the initiator's
        // destinations from whatever the initiator announces. +ciris
        // (leviculum#72): not for a link that was dialled toward one neighbour,
        // whose address is for the interface the host named and not for this
        // one.
        if is_initiator && !confined {
            let tag = path_tag(&destination, now_ms);
            if let Err(e) = self
                .transport
                .request_path(destination.as_bytes(), Some(index), &tag)
            {
                crate::tracing::debug!(%e, "direct link: path request failed (best-effort)");
            }
        }
    }

    /// A channel message in the upgrade's MSGTYPE range arrived on `link_id`.
    pub(super) fn on_direct_link_signal(
        &mut self,
        link_id: LinkId,
        msgtype: u16,
        data: &[u8],
        now_ms: u64,
    ) {
        let signal = match Signal::decode(msgtype, data) {
            Ok(signal) => signal,
            Err(e) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    msgtype,
                    ?e,
                    "direct link: undecodable signal dropped"
                );
                return;
            }
        };

        let Signal::Request {
            session,
            // Named by the peer; never probed here (CC 5.4.6).
            facilitator: _,
            initiator_public,
            protocol: _,
            initiator_local,
            commit,
            host_payload,
            initiator_predicted,
            initiator_birthday,
            initiator_nominates,
            nomination_secret,
            initiator_reachable,
            initiator_reverses,
        } = signal
        else {
            if self
                .direct_links
                .sessions
                .get(&link_id)
                .is_some_and(|s| s.id() == signal.session())
            {
                self.log_direct_link_signal(&link_id, &signal, false);
            }
            if let Signal::Complete {
                session,
                mtu,
                takes_path_mtu,
            } = &signal
            {
                self.direct_link_late_complete(link_id, session, *mtu, *takes_path_mtu);
                self.direct_link_nudged(&link_id, session);
            }
            if let Signal::PathMtu { session, mtu } = &signal {
                self.direct_link_told_path_mtu(link_id, session, *mtu);
                return;
            }
            // The peer holds its move: no refusal. Nothing to remember
            // either (leviculum#131): its relayed traffic is no return. Still
            // sent and named for a peer from before, which reads it as one.
            if matches!(
                signal,
                Signal::Reject {
                    reason: REJECT_HOLDING,
                    ..
                }
            ) {
                return;
            }
            // +ciris (strategy review, the commit race): a REJECT for the
            // session that already put this link on a direct interface (or
            // holds its move) means the peer gave the upgrade up after our
            // COMPLETE reached it, its own wait having run out first. A
            // direct side honours it: back to the relay, as on a fallback.
            if let Signal::Reject { session, .. } = &signal {
                let running = self
                    .direct_links
                    .sessions
                    .get(&link_id)
                    .is_some_and(|s| s.id() == session);
                if !running && self.direct_link_peer_aborted(link_id, session, now_ms) {
                    return;
                }
            }
            // +ciris (diagnostics for the planner): a REJECT's reason and when
            // it arrived, in ms since the session began; no address.
            if let (Signal::Reject { reason, .. }, Some(s)) =
                (&signal, self.direct_links.sessions.get(&link_id))
            {
                if signal.session() == s.id() {
                    crate::tracing::info!(
                        target: DIRECT_LINK_DIAG_TARGET,
                        event = "reject",
                        session = %HexShort(&s.id()[..4]),
                        reason = *reason,
                        role = ?s.role(),
                        phase = ?s.phase(),
                        since_start_ms = now_ms.saturating_sub(s.started_ms()),
                        // A REJECT received; no free-text message.
                    );
                }
            }
            // +ciris: the peer took back a request the host has not answered.
            if let Signal::Reject { session, .. } = &signal {
                let held = self.direct_links.pending.get(&link_id);
                if held.is_some_and(|p| &p.session == session) {
                    self.direct_links.pending.remove(&link_id);
                    return;
                }
            }
            let steps = match self.direct_links.sessions.get_mut(&link_id) {
                Some(s) => s.signal(&signal, now_ms),
                None => Vec::new(),
            };
            self.apply_direct_link_steps(link_id, steps, now_ms);
            return;
        };

        let Some(link) = self.links.get(&link_id) else {
            return;
        };
        let identified = link.is_initiator() || link.remote_identity().is_some();
        let link_key = link.link_key().copied();
        let peer_identity = link.remote_identity().map(|id| *id.hash());
        let ask_host = self.direct_links.config.policy == DirectLinkPolicy::AskHost;
        let allowed = match self.direct_links.config.policy {
            DirectLinkPolicy::Reject => false,
            DirectLinkPolicy::AcceptAll | DirectLinkPolicy::AskHost => true,
            DirectLinkPolicy::IdentifiedOnly => identified,
        };
        // A session id is the driver's key for its socket and tasks, so one
        // already in use anywhere on the node is refused, not just on this
        // link: a peer must not be able to reuse another link's id and take
        // over its probe (Codex review on #74).
        let taken = self.direct_links.deferred.contains_key(&link_id)
            || self.direct_links.pending.contains_key(&link_id)
            || self.direct_links.interface_of_link(&link_id).is_some()
            || self
                .direct_links
                .sessions
                .values()
                .any(|s| s.id() == &session)
            || self
                .direct_links
                .pending
                .values()
                .any(|p| p.session == session);
        // +ciris (leviculum#96): the REQUEST crossed this node's own proposal
        // on the link. Both ends know which of them initiated the link, so
        // that one's proposal stands and the other's gives way. The cooldown
        // does not apply: it runs from the proposal that is giving way, and a
        // node gives way once per proposal of its own.
        let crossing = !taken
            && self
                .direct_links
                .sessions
                .get(&link_id)
                .is_some_and(Session::is_crossable);
        let keep_ours = crossing && link.is_initiator();
        let give_way = crossing && !keep_ours;
        let busy = taken || self.direct_links.sessions.contains_key(&link_id);
        // The cooldown binds the peer's proposals too, or one that keeps
        // asking keeps this node binding sockets and probing (Codex
        // review on #78).
        let cooling = self
            .direct_links
            .last_proposal_ms
            .get(&link_id)
            .is_some_and(|last| now_ms.saturating_sub(*last) < PROPOSAL_COOLDOWN_MS);
        let full = || {
            let sessions = self.direct_links.sessions.values();
            let for_peers = sessions.filter(|s| s.role() == Role::Responder);
            for_peers.count() >= MAX_ATTEMPTS_FOR_PEERS
        };
        let reject = if !allowed {
            Some(REJECT_POLICY)
        } else if self.waits_for_a_host_key(&link_id) {
            Some(REJECT_NOT_YET)
        } else if keep_ours {
            Some(REJECT_GLARE)
        } else if busy && !give_way {
            Some(REJECT_BUSY)
        } else if cooling && !give_way {
            Some(REJECT_COOLING_DOWN)
        } else if !ask_host && !give_way && full() {
            Some(wire::REJECT_TOO_MANY)
        } else {
            None
        };
        let (Some(link_key), None) = (link_key, reject) else {
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                reason = reject.unwrap_or(REJECT_POLICY),
                "direct link: refusing a peer's proposal"
            );
            self.send_direct_link_signal(
                &link_id,
                &Signal::Reject {
                    session,
                    reason: reject.unwrap_or(REJECT_POLICY),
                },
                now_ms,
            );
            return;
        };

        if give_way {
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(&session),
                "direct link: a peer's proposal crossed ours, ours gives way"
            );
            self.end_direct_link_session(link_id, Some(Failure::Glare));
        }

        let request = PendingRequest {
            session,
            initiator_public,
            initiator_local,
            asked_at_ms: now_ms,
            commit,
            predicted: initiator_predicted,
            birthday: initiator_birthday,
            nominate: initiator_nominates,
            nomination_secret,
            reachable: initiator_reachable,
            reverses: initiator_reverses,
        };
        if ask_host {
            // Held: nothing probed, nothing sent, until the host answers.
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(&session),
                "direct link: a peer's proposal awaits the host's answer"
            );
            self.direct_links.pending.insert(link_id, request);
            self.events.push(NodeEvent::DirectLinkRequested {
                link_id,
                peer_identity,
                host_payload,
            });
            return;
        }
        self.accept_direct_request(link_id, link_key, request, now_ms);
    }

    /// Answer a peer's REQUEST with the establishment flow: probe this
    /// node's OWN facilitator, then punch.
    ///
    /// +ciris (CC 5.4.6): never the facilitator the REQUEST names (`"f"`,
    /// still written and read for rns-rs): probing a party only the peer
    /// chose would tell that party this node is reaching the peer. With no
    /// facilitator of its own the node refuses (REJECT UNSUPPORTED) and the
    /// link stays relayed.
    fn accept_direct_request(
        &mut self,
        link_id: LinkId,
        link_key: [u8; 64],
        request: PendingRequest,
        now_ms: u64,
    ) {
        let Some(own) = self.direct_links.config.facilitator else {
            // +ciris (fourth review item 1): configured but not resolved yet
            // (startup, a DNS outage) is "not now", which the peer retries;
            // only none configured is "never".
            let configured = self.direct_links.config.facilitator_configured;
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(&request.session),
                facilitator = if configured { "unresolved" } else { "none" },
                "direct link: refusing a peer's proposal: no facilitator of our own"
            );
            self.send_direct_link_signal(
                &link_id,
                &Signal::Reject {
                    session: request.session,
                    reason: if configured {
                        REJECT_NO_FACILITATOR_YET
                    } else {
                        wire::REJECT_UNSUPPORTED
                    },
                },
                now_ms,
            );
            return;
        };
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            session = %HexShort(&request.session),
            facilitator = "own",
            "direct link: accepting a peer's proposal"
        );
        // +ciris (leviculum#100): addresses at debug only.
        crate::tracing::debug!(
            session = %HexShort(&request.session),
            peer = %request.initiator_public,
            "direct link: the proposal's address"
        );
        self.direct_links.last_proposal_ms.insert(link_id, now_ms);
        let token = wire::punch_token(&link_key, &request.session);
        let (mut session, steps) = Session::respond(
            request.session,
            token,
            own,
            request.initiator_public,
            request.initiator_local,
            self.direct_links.config.protocol,
            now_ms,
        );
        session.set_commit(request.commit);
        session.set_nominate(request.nominate);
        session.set_nomination_secret(request.nomination_secret);
        session.set_peer_predicted(request.predicted);
        session.set_peer_birthday(request.birthday);
        session.set_peer_reachable(request.reachable, request.reverses);
        self.direct_links.sessions.insert(link_id, session);
        self.apply_direct_link_steps(link_id, steps, now_ms);
    }

    /// Accept the peer's held upgrade request on `link_id`
    /// ([`DirectLinkPolicy::AskHost`], +ciris leviculum#82): the existing
    /// establishment flow starts, and the outcome arrives as
    /// [`NodeEvent::DirectLinkEstablished`] or [`NodeEvent::DirectLinkFailed`].
    ///
    /// # Errors
    /// [`DirectLinkError::NoPendingRequest`] when no request awaits an answer
    /// on the link (never asked, already answered, timed out);
    /// [`DirectLinkError::NoActiveLink`] when the link is no longer active
    /// (the request is dropped).
    pub fn accept_direct_link(
        &mut self,
        link_id: &LinkId,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let request = self
            .direct_links
            .pending
            .remove(&link_id)
            .ok_or(DirectLinkError::NoPendingRequest)?;
        let link_key = match self.links.get(&link_id) {
            Some(link) if link.state() == LinkState::Active => {
                *link.link_key().ok_or(DirectLinkError::NoActiveLink)?
            }
            _ => return Err(DirectLinkError::NoActiveLink),
        };
        let now_ms = self.transport.clock().now_ms();
        self.accept_direct_request(link_id, link_key, request, now_ms);
        Ok(self.process_events_and_actions())
    }

    /// [`Self::reject_direct_link_as`] with [`DirectLinkRefusal::Policy`].
    ///
    /// # Errors
    /// As [`Self::reject_direct_link_as`].
    pub fn reject_direct_link(
        &mut self,
        link_id: &LinkId,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        self.reject_direct_link_as(link_id, DirectLinkRefusal::Policy)
    }

    /// Refuse the peer's held upgrade request on `link_id`
    /// ([`DirectLinkPolicy::AskHost`], +ciris leviculum#82): the peer gets a
    /// REJECT naming `refusal` and its proposal ends `Rejected` with that
    /// reason. Nothing about this node's address was probed or sent.
    ///
    /// # Errors
    /// [`DirectLinkError::NoPendingRequest`] when no request awaits an answer
    /// on the link.
    pub fn reject_direct_link_as(
        &mut self,
        link_id: &LinkId,
        refusal: DirectLinkRefusal,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let request = self
            .direct_links
            .pending
            .remove(&link_id)
            .ok_or(DirectLinkError::NoPendingRequest)?;
        let now_ms = self.transport.clock().now_ms();
        self.refuse_held_request(
            link_id,
            request,
            refusal.reason(),
            "the host refused",
            now_ms,
        );
        Ok(self.process_events_and_actions())
    }

    fn refuse_held_request(
        &mut self,
        link_id: LinkId,
        request: PendingRequest,
        reason: u8,
        why: &str,
        now_ms: u64,
    ) {
        crate::tracing::info!(
            link = %HexShort(link_id.as_bytes()),
            session = %HexShort(&request.session),
            reason,
            "direct link: refusing a peer's proposal ({why})"
        );
        self.send_direct_link_signal(
            &link_id,
            &Signal::Reject {
                session: request.session,
                reason,
            },
            now_ms,
        );
    }

    /// Move a link off its direct interface and back onto the interface it
    /// used before, now (+ciris, leviculum#83): exactly the fallback core
    /// takes when the link goes stale on the direct path, for a host whose own
    /// liveness signal sees a dead path sooner. The peer is nudged over the
    /// relay and converges; [`NodeEvent::DirectLinkLost`] fires once; the
    /// usual re-proposal cooldown applies. With no fallback interface left the
    /// link closes, as it would on its own.
    ///
    /// # Errors
    /// [`DirectLinkError::NotDirect`] when the link is not on a direct
    /// interface (nothing changes).
    pub fn retire_direct_link(
        &mut self,
        link_id: &LinkId,
    ) -> Result<crate::transport::TickOutput, DirectLinkError> {
        let link_id = self.resolve_link_id(link_id);
        let index = self
            .direct_links
            .interface_of_link(&link_id)
            .ok_or(DirectLinkError::NotDirect)?;
        let attachment = self
            .direct_links
            .attached
            .remove(&index)
            .ok_or(DirectLinkError::NotDirect)?;
        let now_ms = self.transport.clock().now_ms();
        self.release_direct_attachment(index, attachment, "retired by the host", true);
        self.direct_links.last_proposal_ms.insert(link_id, now_ms);
        // The host chose the relay: no retry brings the direct path back.
        self.direct_links.retries.remove(&link_id);
        Ok(self.process_events_and_actions())
    }

    /// Carry out what a session asked for.
    fn apply_direct_link_steps(&mut self, link_id: LinkId, steps: Vec<Step>, now_ms: u64) {
        for step in steps {
            let Some(session) = self.direct_links.sessions.get(&link_id) else {
                return;
            };
            let session_id = *session.id();
            let committing = session.phase() == Phase::Committing;
            match step {
                // +ciris (leviculum#136): this end gives up after its COMPLETE.
                // A peer that moved on that is alone on the path until it hears.
                Step::Send(signal @ Signal::Reject { .. }) if committing => {
                    self.log_direct_link_signal(&link_id, &signal, true);
                    self.send_direct_link_at_once(&link_id, signal, now_ms);
                }
                Step::Send(signal) => {
                    self.log_direct_link_signal(&link_id, &signal, true);
                    if !self.send_direct_link_signal(&link_id, &signal, now_ms) {
                        self.end_direct_link_session(link_id, Some(Failure::Timeout));
                        return;
                    }
                }
                Step::Probe { server, protocol } => {
                    self.direct_links.jobs.push_back(DirectLinkJob::Probe {
                        session: session_id,
                        server,
                        protocol,
                    });
                }
                Step::Punch {
                    peer,
                    alternates,
                    predicted,
                    spray,
                    escalated_window,
                    nomination,
                    peer_reachable,
                    reversal,
                } => {
                    // +ciris (third review, the gate): every escalated send
                    // (knocks to predicted ports, the spray, birthday sockets)
                    // goes to an IP the peer reported, so it is decided by
                    // trust in the peer, not by how this node answers.
                    let (allowed, by_host) = self.direct_link_escalation(&link_id, session.role());
                    // +ciris (fourth review): escalations on the default rule
                    // alone are capped at once; a host's yes is not. A
                    // capped punch runs plain.
                    let escalate = if allowed && !by_host {
                        if self.reserve_default_escalation(link_id) {
                            true
                        } else {
                            let d = &self.direct_links.default_escalating;
                            crate::tracing::info!(
                                target: DIRECT_LINK_DIAG_TARGET,
                                event = "escalation_capped",
                                session = %HexShort(&session_id[..4]),
                                running = d.len(),
                                // The punch runs plain; no free-text message.
                            );
                            false
                        }
                    } else {
                        allowed
                    };
                    let Some(session) = self.direct_links.sessions.get(&link_id) else {
                        return;
                    };
                    let spray = spray && escalate;
                    let predicted = if escalate { predicted } else { Vec::new() };
                    let token = *session.token();
                    let fast_liveness = session.commit();
                    let nomination_secret = session.nomination_secret();
                    let peer_identity = self
                        .links
                        .get(&link_id)
                        .and_then(|l| l.remote_identity())
                        .map(|id| *id.hash());
                    // READY reaches the initiator one relay trip after the
                    // responder sent it; the responder waits that long.
                    let rtt_us = self.links.get(&link_id).and_then(|l| l.rtt_us());
                    // +ciris (gap 1): a listener answers at once, so it never
                    // waits out the READY's trip; it holds its own punches.
                    let start_delay_ms = if session.role() == Role::Responder
                        && reversal != crate::direct_link::Reversal::Listen
                    {
                        rtt_us.map_or(0, |us| (us / 2_000).min(RESPONDER_START_DELAY_MAX_MS))
                    } else {
                        0
                    };
                    let reversal_hold_ms = if reversal == crate::direct_link::Reversal::Listen {
                        reversal_hold_ms(rtt_us)
                    } else {
                        0
                    };
                    self.direct_links.jobs.push_back(DirectLinkJob::Punch {
                        session: session_id,
                        peer,
                        alternates,
                        predicted,
                        escalate,
                        link: *link_id.as_bytes(),
                        peer_identity,
                        token,
                        start_delay_ms,
                        fast_liveness,
                        spray,
                        escalated_window,
                        nomination,
                        nomination_secret,
                        peer_reachable,
                        reversal,
                        reversal_hold_ms,
                        head_start_ms: head_start_ms(rtt_us),
                    });
                }
                // The attach already happened in `direct_link_punched`,
                // unless the two-sided commit waited for the peer: then the
                // link moves now (leviculum#89). Either way the session has
                // done its job.
                Step::Established => {
                    if let Some((session, index, proposed)) =
                        self.direct_links.committing.remove(&link_id)
                    {
                        self.move_or_hold(link_id, session, index, proposed, true, now_ms);
                    }
                    // After this side's COMPLETE, which the steps sent first:
                    // the peer is past needing a verdict from here.
                    if self
                        .direct_links
                        .deferred
                        .get(&link_id)
                        .is_some_and(|h| h.commit)
                    {
                        self.send_direct_link_signal(
                            &link_id,
                            &Signal::Reject {
                                session: session_id,
                                reason: REJECT_HOLDING,
                            },
                            now_ms,
                        );
                    }
                    self.end_direct_link_session(link_id, None)
                }
                Step::Failed(failure) => {
                    self.end_direct_link_session(link_id, Some(failure));
                    return;
                }
            }
        }
    }

    /// Drop a session; report it if it failed.
    fn end_direct_link_session(&mut self, link_id: LinkId, failure: Option<Failure>) {
        let Some(session) = self.direct_links.sessions.remove(&link_id) else {
            return;
        };
        self.direct_links.default_escalating.remove(&link_id);
        self.direct_links.showing.remove(&link_id);
        // +ciris (review pass 5, item 1): a commit wait that ran out after
        // this side's COMPLETE: the peer's may still come (see
        // direct_link_late_complete).
        // +ciris (leviculum#133): nor is it lost with the punched interface.
        if matches!(
            failure,
            Some(Failure::Timeout | Failure::Ended(_) | Failure::InterfaceLost)
        ) && session.phase() == Phase::Committing
        {
            self.direct_links
                .committing_aborted
                .insert(link_id, (*session.id(), session.own_complete_mtu()));
        } else {
            self.direct_links.committing_aborted.remove(&link_id);
        }
        // Its signals still waiting on the channel would outlive it: a
        // REQUEST sent after the initiator gave up starts the peer on a
        // session nobody holds (Codex review on #74).
        if let Some(queue) = self.direct_links.outbox.get_mut(&link_id) {
            // A REJECT or a COMPLETE is the session's last word, not stale
            // initiation: it stays, so the peer hears the verdict (and, for
            // the two-sided commit, can move too) instead of timing out.
            // +ciris (leviculum#133): and a path MTU is about the link.
            queue.retain(|signal| {
                signal.session() != session.id()
                    || matches!(
                        signal,
                        Signal::Reject { .. } | Signal::Complete { .. } | Signal::PathMtu { .. }
                    )
            });
            if queue.is_empty() {
                self.direct_links.outbox.remove(&link_id);
            }
        }
        // A link still waiting on the peer's verdict never moved; its punched
        // interface goes (leviculum#89).
        if failure.is_some() {
            if let Some((_, index, _)) = self.direct_links.committing.remove(&link_id) {
                self.give_up_direct_path(index, true);
            }
        }
        // After success the driver's socket now belongs to the interface,
        // so only a failed session has anything to release.
        if let Some(failure) = failure {
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(session.id()),
                role = ?session.role(),
                ?failure,
                "direct link: upgrade failed, link stays on its current path"
            );
            self.direct_links.jobs.push_back(DirectLinkJob::Release {
                session: *session.id(),
            });
            self.record_direct_link_outcome(
                link_id,
                *session.id(),
                session.role() == Role::Initiator,
                crate::direct_link::DirectLinkOutcome::of_failure(failure),
            );
            let punch = self.take_punch_counts(&link_id);
            self.events.push(NodeEvent::DirectLinkFailed {
                link_id,
                failure,
                proposed: session.role() == Role::Initiator,
                punch,
            });
            // Beaten in a crossing, the REQUEST that won is on its way or
            // here, and the cooldown of the proposal that lost must not
            // refuse it (leviculum#96).
            if failure == Failure::Glare {
                self.direct_links.last_proposal_ms.remove(&link_id);
            }
            if matches!(
                failure,
                Failure::Rejected(REJECT_NOT_YET) | Failure::Ended(REJECT_NOT_YET)
            ) {
                let now_ms = self.transport.clock().now_ms();
                self.direct_links.lift_cooldown_for_not_yet(link_id, now_ms);
            }
            if session.role() == Role::Initiator {
                if failure == Failure::Rejected(wire::REJECT_UNSUPPORTED) {
                    // +ciris (fourth review item 1): the peer has no
                    // facilitator today; it may gain one, so ask again
                    // rarely rather than never.
                    let now_ms = self.transport.clock().now_ms();
                    self.schedule_direct_link_retry_after(link_id, now_ms, UNSUPPORTED_RETRY_MS);
                } else if matches!(
                    failure,
                    Failure::Rejected(r) | Failure::Ended(r) if !wire::reject_is_not_now(r)
                ) {
                    // The peer said no; asking again changes nothing. A
                    // "not now" is not a no. +ciris (strategy model):
                    // nor is PUNCH_FAILED, the peer's verdict on a miss: it
                    // and this side's own PunchFailed are one miss, whichever
                    // lands first, and a miss is retried.
                    self.direct_links.retries.remove(&link_id);
                } else {
                    let now_ms = self.transport.clock().now_ms();
                    self.schedule_direct_link_retry(link_id, now_ms);
                }
            }
        }
    }

    /// Send `signal` on the link's channel, or hold it until the channel can
    /// take it. False only when it can never go (no active link, a full
    /// outbox, or a hard channel error).
    ///
    /// A full send window or channel pacing is ordinary backpressure on a
    /// busy link, not a reason to give the upgrade up: the signal waits in
    /// the link's outbox behind any already waiting there, and the session's
    /// own phase timer bounds how long that may take.
    pub(super) fn send_direct_link_signal(
        &mut self,
        link_id: &LinkId,
        signal: &Signal,
        now_ms: u64,
    ) -> bool {
        if self
            .direct_links
            .outbox
            .get(link_id)
            .is_some_and(|q| !q.is_empty())
        {
            return self.hold_direct_link_signal(link_id, signal.clone());
        }
        match self.try_send_direct_link_signal(link_id, signal, false, now_ms) {
            SignalSend::Sent => true,
            SignalSend::NotYet => self.hold_direct_link_signal(link_id, signal.clone()),
            SignalSend::Never => false,
        }
    }

    /// +ciris (leviculum#131): tell the peer this end is not, or no longer, on
    /// the direct path `session` made.
    fn send_direct_link_nudge(&mut self, link_id: &LinkId, session: SessionId, now_ms: u64) {
        let word = Signal::Complete {
            session,
            mtu: None,
            takes_path_mtu: false,
        };
        self.send_direct_link_at_once(link_id, word, now_ms);
    }

    /// +ciris (leviculum#131): send `word`, on which alone the peer comes back
    /// from the direct path. It waits for no window and no pacing, and what
    /// waited on them before it goes ahead of it: the window may be full of
    /// what was sent into the dead path, and stays full until the peer answers.
    fn send_direct_link_at_once(&mut self, link_id: &LinkId, word: Signal, now_ms: u64) {
        let mut queue = self.direct_links.outbox.remove(link_id).unwrap_or_default();
        queue.push_back(word);
        for signal in &queue {
            self.try_send_direct_link_signal(link_id, signal, true, now_ms);
        }
    }

    fn hold_direct_link_signal(&mut self, link_id: &LinkId, signal: Signal) -> bool {
        let queue = self.direct_links.outbox.entry(*link_id).or_default();
        if queue.len() >= OUTBOX_MAX {
            return false;
        }
        queue.push_back(signal);
        true
    }

    /// Send what each link's outbox holds, in order, until a channel pushes
    /// back again.
    fn flush_direct_link_outbox(&mut self, now_ms: u64) {
        let links: Vec<LinkId> = self.direct_links.outbox.keys().copied().collect();
        for link_id in links {
            while let Some(signal) = self
                .direct_links
                .outbox
                .get(&link_id)
                .and_then(|q| q.front().cloned())
            {
                match self.try_send_direct_link_signal(&link_id, &signal, false, now_ms) {
                    SignalSend::Sent => {
                        if let Some(q) = self.direct_links.outbox.get_mut(&link_id) {
                            q.pop_front();
                        }
                    }
                    SignalSend::NotYet => break,
                    SignalSend::Never => {
                        self.direct_links.outbox.remove(&link_id);
                        self.end_direct_link_session(link_id, Some(Failure::Timeout));
                        break;
                    }
                }
            }
            if self
                .direct_links
                .outbox
                .get(&link_id)
                .is_some_and(VecDeque::is_empty)
            {
                self.direct_links.outbox.remove(&link_id);
            }
        }
    }

    /// `at_once`: past a full window and the pacing.
    fn try_send_direct_link_signal(
        &mut self,
        link_id: &LinkId,
        signal: &Signal,
        at_once: bool,
        now_ms: u64,
    ) -> SignalSend {
        let Some(link) = self.links.get_mut(link_id) else {
            return SignalSend::Never;
        };
        // Stale too: the fallback nudge goes out on a link that went stale
        // on its direct path.
        if !matches!(link.state(), LinkState::Active | LinkState::Stale) {
            return SignalSend::Never;
        }
        let link_mdu = link.mdu();
        let rtt_ms = link.rtt_ms();
        let channel = link.ensure_channel(rtt_ms);
        #[cfg(test)]
        let signal = &match signal.clone() {
            Signal::Complete { session, mtu, .. } if self.direct_links.legacy_path_mtu => {
                Signal::Complete {
                    session,
                    mtu,
                    takes_path_mtu: false,
                }
            }
            signal => signal,
        };
        let send = if at_once {
            crate::link::channel::Channel::send_system_raw_now
        } else {
            crate::link::channel::Channel::send_system_raw
        };
        let envelope = match send(
            channel,
            signal.msgtype(),
            &signal.encode(),
            link_mdu,
            now_ms,
            rtt_ms,
        ) {
            Ok(envelope) => envelope,
            Err(ChannelError::Busy | ChannelError::PacingDelay { .. }) => {
                return SignalSend::NotYet;
            }
            Err(e) => {
                crate::tracing::debug!(?e, "direct link: channel refused the signal");
                return SignalSend::Never;
            }
        };
        // Active or Stale, as checked above: the stale-tolerant builder, or a
        // signal on a stale link would take a channel sequence and then not
        // be sent at all (the fallback nudge, a commit verdict after a punch
        // on a link that went quiet meanwhile).
        let packet = match link.build_retransmit_packet_with_context(
            &envelope,
            PacketContext::Channel,
            &mut self.rng,
        ) {
            Ok(packet) => packet,
            Err(_) => return SignalSend::Never,
        };
        // Same receipt as an application channel message, so the channel's
        // own retransmission covers a lost signal.
        if let Some(seq) = link.channel().map(|ch| ch.last_sent_sequence()) {
            self.receipt_tracker
                .register(&packet, *link_id, seq, now_ms);
        }
        self.route_link_packet(link_id, &packet);
        SignalSend::Sent
    }

    /// Time out sessions whose peer or facilitator went quiet.
    pub(super) fn check_direct_link_timeouts(&mut self, now_ms: u64) {
        self.flush_direct_link_outbox(now_ms);
        self.run_due_direct_link_retries(now_ms);
        // A host that never answered refuses (leviculum#82).
        let expired: Vec<LinkId> = self
            .direct_links
            .pending
            .iter()
            .filter(|(_, p)| now_ms.saturating_sub(p.asked_at_ms) >= ASK_HOST_TIMEOUT_MS)
            .map(|(link_id, _)| *link_id)
            .collect();
        for link_id in expired {
            if let Some(request) = self.direct_links.pending.remove(&link_id) {
                self.refuse_held_request(
                    link_id,
                    request,
                    REJECT_NO_ANSWER,
                    "the host did not answer",
                    now_ms,
                );
            }
        }
        let unsaid: Vec<LinkId> = self
            .direct_links
            .showing
            .iter()
            .filter(|(_, h)| now_ms.saturating_sub(h.asked_at_ms) >= ASK_ADDRESS_TIMEOUT_MS)
            .map(|(link_id, _)| *link_id)
            .collect();
        for link_id in unsaid {
            self.end_attempt(link_id, REJECT_NO_ANSWER, now_ms);
        }
        let ready: Vec<LinkId> = self
            .direct_links
            .deferred
            .iter()
            .filter(|(link_id, h)| !self.resources_in_flight(link_id, h.mtu))
            .map(|(link_id, _)| *link_id)
            .collect();
        for link_id in ready {
            if let Some(held) = self.direct_links.deferred.remove(&link_id) {
                self.attach_direct_link(link_id, held, now_ms);
            }
        }
        // Whatever holds a move, it does not hold it forever (leviculum#98).
        let overdue: Vec<(LinkId, HeldMove)> = self
            .direct_links
            .deferred
            .iter()
            .filter(|(_, h)| now_ms.saturating_sub(h.since_ms) >= DEFERRED_MOVE_TIMEOUT_MS)
            .map(|(link_id, h)| (*link_id, *h))
            .collect();
        for (link_id, held) in overdue {
            self.direct_links.deferred.remove(&link_id);
            self.give_up_held_move(link_id, held, Failure::HeldTooLong, true, now_ms);
        }
        let due: Vec<(LinkId, Vec<Step>)> = self
            .direct_links
            .sessions
            .iter_mut()
            .map(|(link_id, s)| (*link_id, s.poll(now_ms)))
            .filter(|(_, steps)| !steps.is_empty())
            .collect();
        for (link_id, steps) in due {
            self.apply_direct_link_steps(link_id, steps, now_ms);
        }
        self.end_held_direct_paths(now_ms);
    }

    /// The earliest session deadline.
    pub(super) fn direct_link_next_deadline(&self) -> Option<u64> {
        let held = self
            .direct_links
            .pending
            .values()
            .map(|p| p.asked_at_ms.saturating_add(ASK_HOST_TIMEOUT_MS));
        let unsaid = self
            .direct_links
            .showing
            .values()
            .map(|h| h.asked_at_ms.saturating_add(ASK_ADDRESS_TIMEOUT_MS));
        let retries = self.direct_links.retries.values().filter_map(|r| r.due_ms);
        let moves = self
            .direct_links
            .deferred
            .values()
            .map(|h| h.since_ms.saturating_add(DEFERRED_MOVE_TIMEOUT_MS));
        let paths = self.direct_links.unowned.values().filter_map(|u| match u {
            Unowned::Held { until_ms, .. } => Some(*until_ms),
            Unowned::Closing => None,
        });
        self.direct_links
            .sessions
            .values()
            .filter_map(Session::deadline_ms)
            .chain(held)
            .chain(unsaid)
            .chain(retries)
            .chain(moves)
            .chain(paths)
            .min()
    }

    /// Whether the link carries anything sized for its present MTU that the
    /// direct path could not: a resource transfer under way either way, or a
    /// channel message still awaiting its proof that is larger than the
    /// channel can send at `mtu`, the MTU it moves at.
    fn resources_in_flight(&self, link_id: &LinkId, mtu: u32) -> bool {
        self.links.get(link_id).is_some_and(|link| {
            link.outgoing_resource().is_some()
                || link.has_incoming_resource()
                // An advertisement awaiting the application: accepting it
                // later sizes its parts from the link's MTU (Codex review
                // on #78).
                || link.has_pending_resource()
                || link.channel().is_some_and(|ch| {
                    ch.outstanding_exceeds_mtu(mtu)
                })
        }) || self
            .assembling_resources
            .range(super::link_resource_range(link_id))
            .next()
            .is_some()
    }

    /// Heap held by the direct-link bookkeeping (leviculum#77's census).
    pub(super) fn direct_link_heap_bytes(&self) -> usize {
        use crate::heap_census as hc;
        // Field by field, so that a new one cannot be forgotten here.
        let DirectLinks {
            config: _,
            sessions,
            last_proposal_ms,
            not_yet_lifts,
            attached,
            unowned,
            outbox,
            rx_iface: _,
            deferred,
            mtu_before_move,
            path_mtus,
            pending,
            showing,
            committing,
            retries,
            escalation_trust,
            committing_aborted,
            default_escalating,
            retry_off: _,
            jobs,
            nat,
            #[cfg(test)]
                legacy_complete: _,
            #[cfg(test)]
                legacy_path_mtu: _,
            #[cfg(test)]
                legacy_return: _,
            #[cfg(test)]
                legacy_close: _,
            punch_counts,
        } = &self.direct_links;
        // A signal is fixed-size: its queue's buffer is all it costs.
        let signals: usize = outbox.values().map(hc::vec_deque_bytes).sum();
        let payloads = retries.values().filter_map(|r| r.payload.as_ref());
        hc::btree_map_bytes(sessions)
            + hc::btree_map_bytes(last_proposal_ms)
            + hc::btree_map_bytes(not_yet_lifts)
            + hc::btree_map_bytes(attached)
            + hc::btree_map_bytes(unowned)
            + hc::btree_map_bytes(deferred)
            + hc::btree_map_bytes(mtu_before_move)
            + hc::btree_map_bytes(path_mtus)
            + hc::btree_map_bytes(committing)
            + hc::btree_map_bytes(retries)
            + payloads.map(alloc::vec::Vec::capacity).sum::<usize>()
            + hc::btree_map_bytes(pending)
            + hc::btree_map_bytes(showing)
            + hc::btree_map_bytes(escalation_trust)
            + hc::btree_set_bytes(default_escalating)
            + hc::btree_map_bytes(committing_aborted)
            + hc::btree_map_bytes(punch_counts)
            + hc::btree_map_bytes(outbox)
            + signals
            + hc::vec_deque_bytes(jobs)
            + nat.heap_bytes()
    }

    /// The relayed interface a link on its direct path came from. `None` for a
    /// link that is not direct, or was born there.
    pub(super) fn direct_link_fallback(&self, link_id: &LinkId) -> Option<usize> {
        let index = self.direct_links.interface_of_link(link_id)?;
        self.direct_links.attached.get(&index)?.previous
    }

    /// +ciris (leviculum#136): the way `link_id` has beside the one it is on:
    /// from its direct path the relay it came from, and before it has moved the
    /// path it was punched toward.
    pub(super) fn direct_link_other_way(&self, link_id: &LinkId) -> Option<usize> {
        let relay = self.direct_link_fallback(link_id);
        relay.or_else(|| self.direct_links.moves_to(link_id))
    }

    /// The link is being removed: end its session and leave its interface.
    pub(super) fn direct_link_link_removed(&mut self, link_id: &LinkId) {
        let waiting = self.direct_links.deferred.remove(link_id);
        let waiting = waiting.map(|h| (h.session, h.index, h.proposed));
        let committing = self.direct_links.committing.remove(link_id);
        if let Some(session) = self.direct_links.sessions.remove(link_id) {
            self.direct_links.jobs.push_back(DirectLinkJob::Release {
                session: *session.id(),
            });
        }
        self.direct_links.last_proposal_ms.remove(link_id);
        self.direct_links.not_yet_lifts.remove(link_id);
        self.direct_links.escalation_trust.remove(link_id);
        self.direct_links.default_escalating.remove(link_id);
        self.direct_links.punch_counts.remove(link_id);
        self.direct_links.committing_aborted.remove(link_id);
        self.direct_links.mtu_before_move.remove(link_id);
        self.direct_links.path_mtus.remove(link_id);
        self.direct_links.retries.remove(link_id);
        self.direct_links.outbox.remove(link_id);
        self.direct_links.pending.remove(link_id);
        self.direct_links.showing.remove(link_id);
        // A path it was punched toward and had not moved to is left as one it
        // had: another link may have been dialled over that one too.
        let now_ms = self.transport.clock().now_ms();
        for (session, index, proposed) in waiting.into_iter().chain(committing) {
            let left = Attachment {
                link_id: *link_id,
                session,
                previous: None,
                attached_at_ms: now_ms,
                proposed,
                peer_moved: true,
                relay_used_ms: now_ms,
            };
            self.direct_path_left(index, left);
        }
        if let Some(index) = self.direct_links.interface_of_link(link_id) {
            if let Some(left) = self.direct_links.attached.remove(&index) {
                self.direct_path_left(index, left);
            }
        }
    }

    /// The link that had the direct path `index` leaves it: it is being removed,
    /// or has a path of its own now.
    ///
    /// +ciris (CIRISEdge#1214): another link to the peer may run over it, one
    /// that was dialled after the punch. It has the path from now on. Closed
    /// with the link that had been punched, the path took the other with it,
    /// and neither end was told: where both had dialled at once and the punched
    /// link was the one too many, the link that was kept was dead.
    ///
    /// +ciris (leviculum#136): if none is up there the path is held for a while,
    /// because one may be about to be. The end that dialled it knows that and
    /// the other may not, or the other way round. Closed by one end and kept by
    /// the other, the path left them with a link that carried nothing. Whatever
    /// comes up has the path ([`Self::direct_link_came_up`]), and if nothing
    /// does both ends give it up ([`Self::end_held_direct_paths`]). No route
    /// goes over it meanwhile, so a new dial is not tied to it.
    fn direct_path_left(&mut self, index: usize, left: Attachment) {
        #[cfg(test)]
        if self.direct_links.legacy_close {
            let dialling =
                |l: &crate::link::Link| matches!(l.phase(), LinkPhase::PendingOutgoing { .. });
            let mut on = self.links_on(index).into_iter();
            let heir = on.find(|id| *id != left.link_id && !dialling(&self.links[id]));
            match heir {
                Some(heir) => self.pass_direct_path_on(index, left, heir),
                None => self.give_up_direct_path(index, true),
            }
            return;
        }
        match self.link_up_on(index, &left.link_id) {
            Some(heir) => self.pass_direct_path_on(index, left, heir),
            None => {
                let until_ms = self.transport.clock().now_ms().saturating_add(HELD_PATH_MS);
                let held = Unowned::Held { left, until_ms };
                self.direct_links.unowned.insert(index, held);
                self.leave_direct_routes(index);
            }
        }
    }

    /// A link that is up on interface `index`, other than `but`. Not one that is
    /// still being dialled (leviculum#72): it takes a new id with every repeat,
    /// and the path would lose track of it. Nor one this end has only answered:
    /// the peer may have given it up.
    fn link_up_on(&self, index: usize, but: &LinkId) -> Option<LinkId> {
        let up = |id: &LinkId| {
            let link = self.links.get(id);
            link.is_some_and(|l| matches!(l.phase(), LinkPhase::Established))
        };
        let mut on = self.links_on(index).into_iter();
        on.find(|id| id != but && up(id))
    }

    /// `heir` has the direct path `index` from now on.
    fn pass_direct_path_on(&mut self, index: usize, left: Attachment, heir: LinkId) {
        crate::tracing::info!(
            link = %HexShort(heir.as_bytes()),
            interface = index,
            "direct link: the link that was punched is closed; another keeps the path"
        );
        self.direct_links.attached.insert(
            index,
            Attachment {
                link_id: heir,
                previous: None,
                ..left
            },
        );
    }

    /// +ciris (leviculum#136): `link_id` came up. If its path is held for a
    /// link that does, it has the path from now on, and the route over it is
    /// asked for again, as after the punch.
    pub(super) fn direct_link_came_up(&mut self, link_id: LinkId) {
        let Some(link) = self.links.get(&link_id) else {
            return;
        };
        // A link that was confined to its hop does not show its destination.
        let asks = link.is_initiator() && link.toward().is_none();
        let destination = *link.destination_hash();
        let Some(index) = link.attached_interface() else {
            return;
        };
        let Some(Unowned::Held { left, .. }) = self.direct_links.unowned.get(&index).copied()
        else {
            return;
        };
        self.direct_links.unowned.remove(&index);
        self.pass_direct_path_on(index, left, link_id);
        if asks {
            let tag = path_tag(&destination, self.transport.clock().now_ms());
            if let Err(e) =
                self.transport
                    .request_path_unthrottled(destination.as_bytes(), Some(index), &tag)
            {
                crate::tracing::debug!(%e, "direct link: path request failed (best-effort)");
            }
        }
    }

    /// +ciris (leviculum#136): the held paths whose time is over are given up.
    /// Not yet one with a link this end has answered: if the peer has it up,
    /// what it says next brings it up here. If not, the link ends by its own
    /// timeout, or the interface by its silence.
    fn end_held_direct_paths(&mut self, now_ms: u64) {
        let unowned = self.direct_links.unowned.iter();
        let over: Vec<usize> = unowned
            .filter(|(_, u)| matches!(u, Unowned::Held { until_ms, .. } if *until_ms <= now_ms))
            .map(|(index, _)| *index)
            .collect();
        for index in over {
            let answered = self.links_on(index).iter().any(|id| {
                let link = self.links.get(id);
                link.is_some_and(|l| matches!(l.phase(), LinkPhase::PendingIncoming { .. }))
            });
            match self.direct_links.unowned.get_mut(&index) {
                Some(Unowned::Held { until_ms, .. }) if answered => {
                    *until_ms = now_ms.saturating_add(HELD_PATH_MS);
                }
                _ => self.give_up_direct_path(index, true),
            }
        }
    }

    /// +ciris (leviculum#136): the direct path `index` ends here, and nothing
    /// stays on it: no route, no link, no dial. `open`: its interface is still
    /// up. The driver closes it, and until then the links that go are told, and
    /// what comes for a new one is not taken ([`DirectLinks::is_closing`]).
    fn give_up_direct_path(&mut self, index: usize, open: bool) {
        #[cfg(test)]
        if self.direct_links.legacy_close {
            if open {
                self.direct_links
                    .jobs
                    .push_back(DirectLinkJob::CloseInterface {
                        interface_index: index,
                    });
            }
            return;
        }
        if open {
            self.direct_links.unowned.insert(index, Unowned::Closing);
            self.direct_links
                .jobs
                .push_back(DirectLinkJob::CloseInterface {
                    interface_index: index,
                });
        }
        for attachment in self.direct_links.attached.values_mut() {
            if attachment.previous == Some(index) {
                attachment.previous = None;
            }
        }
        self.leave_direct_routes(index);
        self.close_links_dialled_over(index, open);
        self.dials_leave(index);
    }

    /// +ciris (leviculum#136): what was routed over the direct path `index`
    /// goes through a relay again, where one is known.
    pub(super) fn leave_direct_routes(&mut self, index: usize) {
        #[cfg(test)]
        if self.direct_links.legacy_close {
            return;
        }
        for (dest, route) in self.transport.leave_routes_over(index) {
            let destination_hash = DestinationHash::new(dest);
            self.events.push(match route {
                Some(route) => NodeEvent::PathFound {
                    destination_hash,
                    hops: route.hops,
                    interface_index: route.interface_index,
                },
                None => NodeEvent::PathLost { destination_hash },
            });
        }
    }

    /// +ciris (leviculum#136): the unanswered dials that went over the direct
    /// path `index` go another way, with the next tick
    /// ([`Self::direct_link_dials_again`]). It costs them no try. Where no other
    /// way is known they wait for one, and it is asked for.
    fn dials_leave(&mut self, index: usize) {
        let mut left = Vec::new();
        for (link_id, retry) in self.link_retry_state.iter_mut() {
            if retry.over == Some(DialledOver::Path(index)) {
                retry.over = Some(DialledOver::GivenUp);
                retry.remaining = retry.remaining.saturating_add(1);
                left.push(*link_id);
            }
        }
        let now_ms = self.transport.clock().now_ms();
        for link_id in left {
            let Some(link) = self.links.get(&link_id) else {
                continue;
            };
            let destination = *link.destination_hash();
            if self.transport.has_path(destination.as_bytes()) {
                continue;
            }
            let tag = path_tag(&destination, now_ms);
            if let Err(e) =
                self.transport
                    .request_path_unthrottled(destination.as_bytes(), None, &tag)
            {
                crate::tracing::debug!(%e, "direct link: path request failed (best-effort)");
            }
        }
    }

    /// +ciris (leviculum#136): whether the unanswered dial `link` is to go out
    /// again now: its direct path is given up, and there is another way.
    pub(super) fn direct_link_dials_again(&self, link: &crate::link::Link) -> bool {
        let retry = self.link_retry_state.get(link.id());
        retry.is_some_and(|r| r.over == Some(DialledOver::GivenUp) && r.remaining > 0)
            && self.transport.has_path(link.destination_hash().as_bytes())
    }

    /// +ciris (leviculum#136): the dials that are to go out again now.
    pub(super) fn direct_link_dials(&self) -> impl Iterator<Item = LinkId> + '_ {
        let dials = self.link_retry_state.iter();
        let left = dials.filter(|(_, retry)| retry.over == Some(DialledOver::GivenUp));
        left.map(|(id, _)| *id).filter(|id| {
            let link = self.links.get(id);
            link.is_some_and(|link| self.direct_link_dials_again(link))
        })
    }

    /// +ciris (leviculum#136): the request of `link_id` is out. It went where the
    /// path table sends what is for `dest`, or everywhere, and either way it now
    /// waits for its answer.
    pub(super) fn direct_link_dialled(
        &mut self,
        link_id: &LinkId,
        dest: Option<&[u8; TRUNCATED_HASHBYTES]>,
    ) {
        let path = dest.and_then(|dest| self.transport.path(dest));
        let over = path.map(|path| path.interface_index);
        let over = over.filter(|index| self.direct_links.has_interface(*index));
        if let Some(retry) = self.link_retry_state.get_mut(link_id) {
            retry.over = over.map(DialledOver::Path);
        }
    }

    /// +ciris (leviculum#136): a route to `dest` was learned over `index`. If
    /// that is a direct path no link has, the route is not kept; returned is the
    /// one there is then, by its hops and its interface.
    pub(super) fn direct_link_route(
        &mut self,
        dest: &[u8; TRUNCATED_HASHBYTES],
        hops: u8,
        index: usize,
    ) -> Option<(u8, usize)> {
        if !self.direct_links.unowned.contains_key(&index) {
            return Some((hops, index));
        }
        let route = self.transport.leave_route(dest, index)?;
        Some((route.hops, route.interface_index))
    }

    /// The own links attached to interface `index`, lowest id first.
    fn links_on(&self, index: usize) -> Vec<LinkId> {
        let mut on: Vec<LinkId> = self
            .links
            .iter()
            .filter(|(_, link)| link.attached_interface() == Some(index))
            .map(|(id, _)| *id)
            .collect();
        on.sort_unstable();
        on
    }

    /// +ciris (CIRISEdge#1214): the direct path `index` is given up. Links that
    /// were dialled over it have no other way: each is closed, and the peer is
    /// told while the path still carries (`open`).
    fn close_links_dialled_over(&mut self, index: usize, open: bool) {
        for link_id in self.links_on(index) {
            let notice = self.links.get_mut(&link_id).and_then(|link| {
                let notice = link.build_close_packet(&mut self.rng).ok();
                link.close();
                notice.filter(|_| open)
            });
            if let Some(notice) = notice {
                self.route_link_packet(&link_id, &notice);
            }
            let Some(link) = self.links.get(&link_id) else {
                continue;
            };
            let (is_initiator, destination) = (link.is_initiator(), *link.destination_hash());
            self.remove_link(&link_id);
            self.emit_link_closed(
                link_id,
                crate::link::LinkCloseReason::InterfaceRemoved,
                is_initiator,
                destination,
            );
        }
    }

    /// An interface went down.
    ///
    /// If it was some link's fallback (the relayed interface the link left),
    /// that fallback is gone: forget it, so a later loss of the direct path
    /// cannot send the link back to an index that no longer exists.
    ///
    /// If it was a direct one, put its link back on the interface it used
    /// before. With no fallback left the link has no route at all, so it is
    /// closed (as `Stale`) rather than pinned to a dead interface.
    pub(super) fn direct_link_interface_down(&mut self, index: usize) {
        let known = self.direct_links.knows(index);
        self.direct_links.unowned.remove(&index);
        // A link waiting on the peer's verdict (leviculum#89) loses the path
        // it would have moved to: its session ends, and the link stays.
        let committing = self
            .direct_links
            .committing
            .iter()
            .find(|(_, (_, i, _))| *i == index)
            .map(|(link_id, (session, _, _))| (*link_id, *session));
        if let Some((link_id, session)) = committing {
            self.direct_links.committing.remove(&link_id);
            // +ciris (leviculum#133): the peer may have moved on this end's
            // COMPLETE already, onto a path with nobody at this end; say so,
            // as a commit wait that runs out does.
            let now_ms = self.transport.clock().now_ms();
            let reason = wire::REJECT_PUNCH_FAILED;
            self.send_direct_link_at_once(&link_id, Signal::Reject { session, reason }, now_ms);
            self.end_direct_link_session(link_id, Some(Failure::InterfaceLost));
        }
        // A punched link still waiting to move never got its direct path.
        let waiting = self
            .direct_links
            .deferred
            .iter()
            .find(|(_, h)| h.index == index)
            .map(|(link_id, h)| (*link_id, *h));
        if let Some((link_id, held)) = waiting {
            self.direct_links.deferred.remove(&link_id);
            let now_ms = self.transport.clock().now_ms();
            self.give_up_held_move(link_id, held, Failure::InterfaceLost, false, now_ms);
        }
        for attachment in self.direct_links.attached.values_mut() {
            if attachment.previous == Some(index) {
                attachment.previous = None;
            }
        }
        match self.direct_links.attached.remove(&index) {
            Some(attachment) => {
                self.release_direct_attachment(index, attachment, "direct interface lost", false);
            }
            // +ciris (leviculum#136): no link had it, and none stays on it.
            None if known => self.give_up_direct_path(index, false),
            None => {}
        }
    }

    /// Return a link from its direct interface to its fallback, or close it
    /// when there is none, and report the loss.
    ///
    /// Every fallback to the relay nudges the peer over it, so a peer still
    /// on the direct path comes back too (see [`Self::direct_link_nudged`]);
    /// without it a one-way failure strands the two ends on different paths.
    /// `retire` is for a fallback this node decides on while the direct
    /// interface still exists (the link went stale on it, or the peer went
    /// back to the relay): that interface is closed as well.
    fn release_direct_attachment(
        &mut self,
        index: usize,
        attachment: Attachment,
        why: &str,
        retire: bool,
    ) {
        if !self.links.contains_key(&attachment.link_id) {
            self.give_up_direct_path(index, retire);
            return;
        }
        self.record_direct_link_outcome(
            attachment.link_id,
            attachment.session,
            attachment.proposed,
            crate::direct_link::DirectLinkOutcome::Lost,
        );
        let Some(link) = self.links.get_mut(&attachment.link_id) else {
            return;
        };
        crate::tracing::info!(
            link = %HexShort(attachment.link_id.as_bytes()),
            interface = index,
            fallback = ?attachment.previous,
            "direct link: {why}; link returns to its fallback, or closes without one"
        );
        // Reported under the id the application holds. If the link closes
        // below, emit_link_closed consumes the re-key mapping before the
        // event drain could translate this event (Codex review on #78).
        let visible = self
            .link_origin_ids
            .get(&attachment.link_id)
            .copied()
            .unwrap_or(attachment.link_id);
        self.events.push(NodeEvent::DirectLinkLost {
            link_id: visible,
            interface_index: index,
        });
        match attachment.previous {
            Some(previous) => {
                link.set_attached_interface(previous);
                let nudge = link.build_keepalive_packet().ok();
                // Tell the peer, whichever way this end found out: a peer
                // still on its working direction otherwise stays there while
                // this end waits on the relay (Codex review on #74). The
                // keepalive helps a stale link recover but is not encrypted,
                // so the peer does not act on it (see `direct_link_inbound`).
                // The COMPLETE below is, and brings it back
                // (`direct_link_nudged`).
                if let Some(nudge) = nudge {
                    self.route_link_packet(&attachment.link_id, &nudge);
                }
                let now_ms = self.transport.clock().now_ms();
                self.send_direct_link_nudge(&attachment.link_id, attachment.session, now_ms);
                // +ciris: the side that proposed tries for a path again.
                self.schedule_direct_link_retry(attachment.link_id, now_ms);
                self.give_up_direct_path(index, retire);
            }
            None => {
                let is_initiator = link.is_initiator();
                let destination = *link.destination_hash();
                // +ciris (leviculum#136): the peer is told while the path is
                // open. It would stay there until it noticed the silence.
                let notice = link.build_close_packet(&mut self.rng).ok();
                link.close();
                if let Some(notice) = notice.filter(|_| retire) {
                    self.route_link_packet(&attachment.link_id, &notice);
                }
                self.remove_link(&attachment.link_id);
                self.emit_link_closed(
                    attachment.link_id,
                    crate::link::LinkCloseReason::Stale,
                    is_initiator,
                    destination,
                );
                // The link goes, so its direct interface must too: the
                // attachment is already gone, so `remove_link` cannot find it
                // (Codex review on #74).
                self.give_up_direct_path(index, retire);
            }
        }
    }

    /// Whether `iface` is bound to `link_id` by a direct-link upgrade, beside
    /// the interface it is attached to: the direct interface of a link that
    /// is on it, waiting to move onto it, or has just been punched toward
    /// it, and the relayed interface a direct link came from. Upstream pins
    /// a link to its attached interface (Codeberg #658); the upgrade moves a
    /// link between exactly these two, and during the move, and for a
    /// fallback, packets legitimately arrive on the other one.
    pub(super) fn direct_link_binds(&self, link_id: &LinkId, iface: usize) -> bool {
        let d = &self.direct_links;
        if d.attached.is_empty() && d.deferred.is_empty() && d.committing.is_empty() {
            return false;
        }
        if let Some(attachment) = d.attached.get(&iface) {
            if &attachment.link_id == link_id {
                return true;
            }
        }
        if let Some(index) = d.interface_of_link(link_id) {
            if d.attached
                .get(&index)
                .is_some_and(|a| a.previous == Some(iface))
            {
                return true;
            }
        }
        d.moves_to(link_id) == Some(iface)
    }

    /// The direct interfaces a DirectLink upgrade has attached a link to
    /// (+ciris, leviculum#104): point to point, each to one peer that runs
    /// the upgrade.
    pub(super) fn direct_link_interfaces(&self) -> Vec<usize> {
        self.direct_links.attached.keys().copied().collect()
    }

    /// A link packet from interface `iface` is about to be processed.
    pub(super) fn direct_link_rx_begin(&mut self, iface: usize) {
        self.direct_links.rx_iface = Some(iface);
    }

    /// The link packet has been processed.
    pub(super) fn direct_link_rx_end(&mut self) {
        self.direct_links.rx_iface = None;
    }

    /// The packet being processed decrypted under `link_id`'s key: it came
    /// from the peer. Called from the channel path only after a successful
    /// decrypt; most handlers record liveness before decrypting, so liveness
    /// is no evidence here.
    pub(super) fn direct_link_authenticated(&mut self, link_id: &LinkId, now_ms: u64) {
        if let Some(iface) = self.direct_links.rx_iface {
            self.direct_link_inbound(link_id, iface, now_ms);
        }
    }

    /// An authenticated link packet for `link_id` arrived on interface
    /// `iface`: one that decrypted under the link key (a channel message, a
    /// fresh datagram; a keepalive is not encrypted and never counts). So
    /// nobody able to inject packets onto the relay can make this node drop a
    /// working direct path (Codex review on #74).
    ///
    /// +ciris (leviculum#131): that a packet came over the relay does not say
    /// its sender is there now. On a slow line one sent before the move is
    /// longer on its way than any grace, and its number does not tell: below
    /// what already came over the direct path it may be a message a returned
    /// peer repeats, above it one from before the move that waited behind a
    /// repeated one. A peer that goes back says so
    /// ([`Self::direct_link_nudged`]), so its word decides and its traffic
    /// does not:
    ///
    /// - channel messages, new or repeated, and datagrams: nothing. They are
    ///   delivered, and answered where they came from
    ///   ([`Self::answer_link_packet`]), so a peer that went back gets its
    ///   proofs before its word has arrived.
    /// - proofs, requests and their responses, resource parts and controls,
    ///   keepalives: nothing, as before. A link close closes the link.
    /// - the word is a channel message: lost, it is repeated until proven. A
    ///   peer whose channel gives up closes its link, and one that restarted
    ///   has no link; both have closed their direct interface with it, and so
    ///   has every peer that went back. What this end sends there is then no
    ///   longer acked, and its own interface is down within its silence
    ///   bound: the bound there was before, for a peer with nothing to say.
    ///
    /// One peer cannot say it: without the two-sided commit each side moves
    /// on its own verdict, and one whose punch failed never moved and never
    /// tells (rns-rs, and leviculum before leviculum#89). Until something
    /// came from it over the direct path, its relayed traffic past
    /// [`FALLBACK_GRACE_MS`] still brings this end back.
    pub(super) fn direct_link_inbound(&mut self, link_id: &LinkId, iface: usize, now_ms: u64) {
        if self.direct_links.attached.is_empty() {
            return;
        }
        let Some(index) = self.direct_links.interface_of_link(link_id) else {
            return;
        };
        let Some(attachment) = self.direct_links.attached.get_mut(&index) else {
            return;
        };
        if iface == index {
            attachment.peer_moved = true;
            return;
        }
        let attachment = *attachment;
        let says_so = attachment.peer_moved;
        #[cfg(test)]
        let says_so = says_so && !self.direct_links.legacy_return;
        if says_so
            || attachment.previous != Some(iface)
            || now_ms < attachment.attached_at_ms.saturating_add(FALLBACK_GRACE_MS)
        {
            return;
        }
        self.direct_links.attached.remove(&index);
        self.release_direct_attachment(index, attachment, "the peer is still on the relay", true);
    }

    /// The peer's fallback nudge: a COMPLETE, in a message of its own, for the
    /// session that made the link direct. It is unambiguous, so it counts at
    /// any time (Codex review on #78): this end moved only once the peer's
    /// commit COMPLETE had been read, or without one, and no other session
    /// carries that id. +ciris (leviculum#131): and wherever it comes from;
    /// repeated it may arrive over either path.
    ///
    /// A link still holding its move for that session has nothing left to
    /// move onto (leviculum#98): moving alone would strand it on a path the
    /// peer has left.
    fn direct_link_nudged(&mut self, link_id: &LinkId, session: &SessionId) {
        if let Some(held) = self.direct_links.deferred.get(link_id).copied() {
            if held.commit && &held.session == session {
                self.direct_links.deferred.remove(link_id);
                let now_ms = self.transport.clock().now_ms();
                self.give_up_held_move(*link_id, held, Failure::PeerFellBack, true, now_ms);
            }
            return;
        }
        let Some(index) = self.direct_links.interface_of_link(link_id) else {
            return;
        };
        let Some(attachment) = self.direct_links.attached.get(&index).copied() else {
            return;
        };
        if &attachment.session != session {
            return;
        }
        self.direct_links.attached.remove(&index);
        self.release_direct_attachment(index, attachment, "peer nudged over the relay", true);
    }

    /// +ciris (leviculum#131): the channel took `envelope` ahead of a message
    /// still missing, or of what the host has no room for, and it waits. If it
    /// is the peer's nudge it counts now: what is missing the peer sent into
    /// the path it has left, and its timeouts repeat that much later.
    pub(super) fn direct_link_message_waits(&mut self, link_id: &LinkId, envelope: &[u8]) {
        if self.direct_links.attached.is_empty() && self.direct_links.deferred.is_empty() {
            return;
        }
        let Ok(envelope) = crate::link::channel::Envelope::unpack(envelope) else {
            return;
        };
        if envelope.msgtype != wire::MSG_UPGRADE_COMPLETE {
            return;
        }
        if let Ok(Signal::Complete { session, .. }) =
            Signal::decode(envelope.msgtype, &envelope.data)
        {
            self.direct_link_nudged(link_id, &session);
        }
    }

    /// Send the answer to the link packet being processed: a proof, a
    /// keepalive's echo. +ciris (leviculum#131): what came over the relay to a
    /// link on its direct path is answered over the relay. If the packet was
    /// late, its sender takes the answer from either path; if its sender went
    /// back, it hears nothing else, and what it repeats unproven fills its
    /// window until its channel gives the link up.
    pub(super) fn answer_link_packet(&mut self, link_id: &LinkId, data: &[u8]) {
        let from = self.direct_links.rx_iface;
        match self.direct_link_fallback(link_id) {
            Some(relay) if from == Some(relay) => {
                if let Err(e) = self.transport.send_on_interface(relay, data) {
                    crate::tracing::debug!(%e, "answer over the relay failed");
                }
            }
            _ => self.route_link_packet(link_id, data),
        }
    }

    /// +ciris (leviculum#122): this end just sent `keepalive`, asked or
    /// answered, for `link_id`. If the link is on its direct path, its relay
    /// gets one too, every [`RELAY_REFRESH_MS`], and keeps the link.
    pub(super) fn direct_link_refresh_relay(
        &mut self,
        link_id: &LinkId,
        keepalive: &[u8],
        now_ms: u64,
    ) {
        let Some(index) = self.direct_links.interface_of_link(link_id) else {
            return;
        };
        let answered = self.direct_links.rx_iface;
        let Some(attachment) = self.direct_links.attached.get_mut(&index) else {
            return;
        };
        let Some(relay) = attachment.previous else {
            return;
        };
        if answered != Some(relay) {
            if now_ms < attachment.relay_used_ms.saturating_add(RELAY_REFRESH_MS) {
                return;
            }
            if let Err(e) = self.transport.send_on_interface(relay, keepalive) {
                crate::tracing::debug!(%e, "keepalive not sent over the relay");
            }
        }
        attachment.relay_used_ms = now_ms;
    }

    /// +ciris (review pass 5, item 1): the peer's COMPLETE for a session whose
    /// commit wait already ran out here. This side sent its own COMPLETE
    /// before giving up, so now both are held: the peer moved (or holds its
    /// move) and lowered its MTU, and this side lowers to match, keeping what
    /// it had for resources the peer cut before (`mtu_before_move`). The
    /// signals ride the link's ordered, reliable channel, so the COMPLETE
    /// arrives while the link lives; if the link dies first there is nothing
    /// to reconcile.
    fn direct_link_late_complete(
        &mut self,
        link_id: LinkId,
        session: &SessionId,
        peer_mtu: Option<u32>,
        takes_path_mtu: bool,
    ) {
        let Some(&(aborted, own_mtu)) = self.direct_links.committing_aborted.get(&link_id) else {
            return;
        };
        if &aborted != session {
            return;
        }
        self.direct_links.committing_aborted.remove(&link_id);
        // +ciris (leviculum#107): the MTU both COMPLETEs agree, as the
        // session would have moved at.
        let mtu = crate::direct_link::session::agreed_move_mtu(own_mtu, peer_mtu);
        // +ciris (leviculum#133): and what the peer may say later of the path
        // this end has given up.
        let mtus = own_mtu.zip(peer_mtu.filter(|_| takes_path_mtu));
        self.direct_links.note_path_mtus(link_id, *session, mtus);
        if let Some(link) = self.links.get_mut(&link_id) {
            self.direct_links.lower_for_move(link_id, link, mtu);
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                session = %HexShort(session),
                "direct link: the peer's late COMPLETE; the MTU follows its move"
            );
        }
    }

    /// +ciris (strategy review): the peer's REJECT for `session`, which this
    /// side already completed: leave its direct interface, or give its held
    /// move up. Whether anything was left.
    fn direct_link_peer_aborted(
        &mut self,
        link_id: LinkId,
        session: &SessionId,
        now_ms: u64,
    ) -> bool {
        if let Some(held) = self.direct_links.deferred.get(&link_id).copied() {
            if &held.session == session {
                self.direct_links.deferred.remove(&link_id);
                self.give_up_held_move(link_id, held, Failure::PeerFellBack, true, now_ms);
                return true;
            }
        }
        let Some(index) = self.direct_links.interface_of_link(&link_id) else {
            return false;
        };
        match self.direct_links.attached.get(&index) {
            Some(a) if &a.session == session => {}
            _ => return false,
        }
        let Some(attachment) = self.direct_links.attached.remove(&index) else {
            return false;
        };
        self.release_direct_attachment(index, attachment, "the peer gave the upgrade up", true);
        true
    }

    /// The link went stale while on a direct interface: the direct path has
    /// stopped carrying the peer's traffic, at least toward this node. Fall
    /// back now rather than when the interface's own silence timer expires;
    /// on a fast link the link would be closed long before that.
    pub(super) fn direct_link_link_stale(&mut self, link_id: &LinkId) {
        let Some(index) = self.direct_links.interface_of_link(link_id) else {
            return;
        };
        let Some(attachment) = self.direct_links.attached.remove(&index) else {
            return;
        };
        self.release_direct_attachment(
            index,
            attachment,
            "link went stale on the direct path",
            true,
        );
    }

    /// +ciris (leviculum#122): a channel message on the link's direct path is
    /// out of tries. That ends the path and not the link: a path that died
    /// takes the fast direct RTT's 1.3 s to use the tries up, long before the
    /// interface's silence or the stale check would say so, and the relay is
    /// as good as before. The link goes back there, and what is unproven with
    /// it, with tries of its own. False for a link with no such path, or no
    /// relay to go back to: it closes, as it always did.
    pub(super) fn direct_link_exhausted(&mut self, link_id: &LinkId) -> bool {
        if self.direct_link_fallback(link_id).is_none() {
            return false;
        }
        let Some(index) = self.direct_links.interface_of_link(link_id) else {
            return false;
        };
        let Some(attachment) = self.direct_links.attached.remove(&index) else {
            return false;
        };
        self.release_direct_attachment(
            index,
            attachment,
            "nothing is proven on the direct path",
            true,
        );
        if let Some(channel) = self.links.get_mut(link_id).and_then(|l| l.channel_mut()) {
            channel.retry_failed();
        }
        true
    }

    /// Forget every session and direct interface: the driver's sockets are
    /// gone (a stopped node being started again). Links on a direct interface
    /// go back to their fallback, sessions in flight fail, and no job from
    /// before survives. Call before the driver starts taking jobs.
    pub fn abandon_direct_links(&mut self) -> crate::transport::TickOutput {
        self.direct_links.jobs.clear();
        self.direct_links.outbox.clear();
        self.direct_links.pending.clear();
        self.direct_links.showing.clear();
        let sessions = core::mem::take(&mut self.direct_links.sessions);
        for (link_id, session) in sessions {
            let punch = self.take_punch_counts(&link_id);
            self.events.push(NodeEvent::DirectLinkFailed {
                link_id,
                failure: Failure::Timeout,
                proposed: session.role() == Role::Initiator,
                punch,
            });
        }
        // Each direct interface of the previous run is gone: take it down the
        // way any lost interface goes, so its paths and the rest of its
        // transport state go too, not only the link's attachment (Codex
        // review on #78). That also moves attached links back to their
        // fallback and fails links still deferred.
        let mut gone: Vec<usize> = self.direct_links.attached.keys().copied().collect();
        gone.extend(self.direct_links.deferred.values().map(|h| h.index));
        gone.extend(self.direct_links.committing.values().map(|d| d.1));
        gone.extend(self.direct_links.unowned.keys().copied());
        let mut output = crate::transport::TickOutput::empty();
        for index in gone {
            output.merge(self.handle_interface_down(crate::transport::InterfaceId(index)));
        }
        output.merge(self.process_events_and_actions());
        output
    }
}

impl DirectLinks {
    /// +ciris (leviculum#107): the MTU a link moving now moves at: what its
    /// held move settled, or what its session's COMPLETEs agree, or
    /// `DIRECT_LINK_MTU`, the ceiling both ends used before the path MTU rode
    /// the COMPLETE.
    fn move_mtu(&self, link_id: &LinkId) -> u32 {
        if let Some(held) = self.deferred.get(link_id) {
            return held.mtu;
        }
        self.sessions
            .get(link_id)
            .map_or(crate::direct_link::DIRECT_LINK_MTU, Session::move_mtu)
    }

    /// +ciris (leviculum#79): whether interface `index` is a direct path: one a
    /// link is on, or has been punched toward and is about to move to, or that
    /// is held for one (leviculum#136).
    pub(super) fn has_interface(&self, index: usize) -> bool {
        self.knows(index) && !self.is_closing(index)
    }

    /// The direct interface `link_id` has been punched toward and has not moved
    /// to yet.
    fn moves_to(&self, link_id: &LinkId) -> Option<usize> {
        let held = self.deferred.get(link_id).map(|held| held.index);
        held.or_else(|| self.committing.get(link_id).map(|(_, to, _)| *to))
    }

    /// +ciris (leviculum#136): whether interface `index` is a direct path, or
    /// was one until just now.
    pub(super) fn knows(&self, index: usize) -> bool {
        self.attached.contains_key(&index)
            || self.unowned.contains_key(&index)
            || self.deferred.values().any(|held| held.index == index)
            || self.committing.values().any(|(_, to, _)| *to == index)
    }

    /// +ciris (leviculum#136): whether the direct path `index` is given up and
    /// packets still arrive over it. A link that came up there now would be on
    /// a path that is gone in a moment.
    pub(super) fn is_closing(&self, index: usize) -> bool {
        matches!(self.unowned.get(&index), Some(Unowned::Closing))
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// +ciris (leviculum#107): the path MTU this node's COMPLETE carries for
    /// the punched interface `index`: what the driver's probe found, which it
    /// registered as the interface's MTU, capped at `DIRECT_LINK_MTU`. An
    /// interface registered with none had no probe step acked, so the path
    /// is held to the base MTU.
    fn direct_path_mtu(&self, index: usize) -> Option<u32> {
        #[cfg(test)]
        if self.direct_links.legacy_complete {
            return None;
        }
        let base = crate::constants::MTU as u32;
        Some(
            self.transport
                .interface_hw_mtu(index)
                .map_or(base, |m| m.min(crate::direct_link::DIRECT_LINK_MTU)),
        )
    }

    /// +ciris (leviculum#133): the peer answered a datagram of `mtu` bytes that
    /// this end sent over the direct interface `interface_index`, so the path
    /// there carries that much. For the driver, whenever that is more than it
    /// registered the interface with: the path was slow when it was probed, or
    /// lost what it was probed with.
    ///
    /// Links that are dialled over the interface from now on signal it. The
    /// link that moved there gets it too, if the peer's COMPLETE said that it
    /// takes a path MTU later: the peer is told
    /// ([`Signal::PathMtu`](wire::Signal::PathMtu)), and each end raises its
    /// link to the smaller of the two paths, as far as the link's MTU on the
    /// relay went.
    ///
    /// Raising a link that carries traffic is safe, though the two ends do it
    /// at different moments, because a receiver takes from its own MTU nothing
    /// but the part size of a resource: a channel message, a datagram and a
    /// resource part are as long as their sender made them. And the part size
    /// is in the advertisement and the parts themselves (`part_sizes`), which
    /// a peer that takes a path MTU later reads there. What was cut before
    /// stays as it is. An older leviculum reads the size from its own MTU, so
    /// its links stay at what the COMPLETEs agreed; so do the links with rns-rs,
    /// at [`DIRECT_LINK_MTU`](crate::direct_link::DIRECT_LINK_MTU). A Python
    /// node has no direct path.
    pub fn direct_link_path_carries(
        &mut self,
        interface_index: usize,
        mtu: u32,
    ) -> crate::transport::TickOutput {
        let now_ms = self.transport.clock().now_ms();
        let mtu = mtu.min(crate::direct_link::DIRECT_LINK_MTU);
        if self.transport.interface_name(interface_index).is_some()
            && self
                .direct_path_mtu(interface_index)
                .is_some_and(|known| known < mtu)
        {
            self.transport.set_interface_hw_mtu(interface_index, mtu);
            let moved = self.direct_links.attached.get(&interface_index);
            let held = &self.direct_links.deferred;
            let link_id = moved.map(|a| a.link_id).or_else(|| {
                held.iter()
                    .find(|(_, h)| h.index == interface_index)
                    .map(|(link_id, _)| *link_id)
            });
            if let Some(link_id) = link_id {
                self.tell_path_mtu(link_id, interface_index, now_ms);
            }
        }
        self.process_events_and_actions()
    }

    /// +ciris (leviculum#133): tell the peer what the path from here carries, if
    /// that is more than it was told and it takes it, and raise the link.
    fn tell_path_mtu(&mut self, link_id: LinkId, index: usize, now_ms: u64) {
        let (Some(carries), Some(told)) = (
            self.direct_path_mtu(index),
            self.direct_links.path_mtus.get(&link_id).copied(),
        ) else {
            return;
        };
        let signal = Signal::PathMtu {
            session: told.session,
            mtu: carries,
        };
        if carries <= told.own || !self.send_direct_link_signal(&link_id, &signal, now_ms) {
            return;
        }
        if let Some(mtus) = self.direct_links.path_mtus.get_mut(&link_id) {
            mtus.own = carries;
        }
        self.raise_to_path_mtus(link_id);
    }

    /// +ciris (leviculum#133): the peer's [`Signal::PathMtu`]. It may arrive
    /// after this end left the path: the peer has raised its link already, so
    /// this end does too.
    fn direct_link_told_path_mtu(&mut self, link_id: LinkId, session: &SessionId, mtu: u32) {
        #[cfg(test)]
        assert!(!self.direct_links.legacy_path_mtu, "told an older peer");
        match self.direct_links.path_mtus.get_mut(&link_id) {
            Some(mtus) if &mtus.session == session => mtus.peer = mtus.peer.max(mtu),
            _ => return,
        }
        self.raise_to_path_mtus(link_id);
    }

    fn raise_to_path_mtus(&mut self, link_id: LinkId) {
        let Some(mtus) = self.direct_links.path_mtus.get(&link_id) else {
            return;
        };
        let agreed = crate::direct_link::session::agreed_move_mtu(Some(mtus.own), Some(mtus.peer));
        if let Some(held) = self.direct_links.deferred.get_mut(&link_id) {
            held.mtu = agreed;
            return;
        }
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        let before = link.negotiated_mtu();
        self.direct_links.lower_for_move(link_id, link, agreed);
        if link.negotiated_mtu() > before {
            crate::tracing::info!(
                link = %HexShort(link_id.as_bytes()),
                mtu = link.negotiated_mtu(),
                "direct link: the path carries more than it did at first, MTU raised"
            );
        }
    }
}
