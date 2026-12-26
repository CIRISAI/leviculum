//! One direct-link upgrade attempt, as a sans-I/O state machine.
//!
//! The session never touches a socket or the channel. Each input (a probe
//! result, a signal, a punch result, the clock) returns the [`Step`]s the
//! caller must carry out: send a signal on the link, probe the facilitator
//! from a fresh UDP socket, or punch from that same socket. The socket has to
//! be the same one for probe and punch, because the reflexive address the
//! probe learns is the NAT mapping of that socket and no other.
//!
//! ```text
//!  initiator                                responder
//!  Discovering --probe ok--> Proposing
//!            REQUEST ------------------------> (policy) Discovering
//!            <------------------------- ACCEPT
//!  AwaitingReady                                   --probe ok-->
//!            <-------------------------- READY      Punching
//!  Punching  <====== punch frames, both ways ======> Punching
//!  Connected                                        Connected
//! ```
//!
//! Every waiting phase has a deadline; missing it fails the session, and the
//! link carries on over the path it already had.

use alloc::vec::Vec;
use core::net::SocketAddr;

use super::wire::{
    ProbeProtocol, SessionId, Signal, REJECT_GLARE, REJECT_PROBE_FAILED, REJECT_PUNCH_FAILED,
};

/// How long each waiting phase may last before the session gives up.
///
/// Punching gets the driver's own punch window plus slack, so the driver's
/// verdict normally arrives before this timer fires: 10 s for a plain punch,
/// +ciris [`ESCALATED_PUNCH_WINDOW_MS`] for an escalated one.
pub const DISCOVER_TIMEOUT_MS: u64 = 10_000;
pub const PROPOSE_TIMEOUT_MS: u64 = 10_000;
pub const READY_TIMEOUT_MS: u64 = 10_000;
pub const PUNCH_TIMEOUT_MS: u64 = 12_000;
/// +ciris (leviculum#89): how long a side whose punch succeeded waits for the
/// peer's verdict. The peer's punch window (an escalated one too) ends
/// within this, and its COMPLETE or REJECT travels the relay.
pub const COMMIT_TIMEOUT_MS: u64 = 12_000;

/// +ciris (pair agreement): how long past its window a responder waits for a
/// nomination, and a settled initiator keeps nominating.
pub const NOMINATION_GRACE_MS: u64 = 2_000;

/// +ciris (review pass 5, item 3): how long the driver's path-MTU probe runs
/// after a punch succeeds. The driver ends its punch this much before its
/// window, so the verdict (probe included) is in by the window's end and
/// every wait an older peer shares keeps its length.
pub const MTU_PROBE_WINDOW_MS: u64 = 600;

/// +ciris: the punch and commit waits of an ESCALATED punch: its window
/// (13 s), the responder's start delay (up to 1.5 s), the nomination grace
/// (2 s) and slack. A plain punch keeps [`PUNCH_TIMEOUT_MS`] (plus the
/// grace when nomination is in force), so a peer without `"n"` sees exactly
/// the timing it always did.
pub const ESCALATED_PUNCH_TIMEOUT_MS: u64 = 18_000;

/// +ciris: the driver's punch window for a plain punch, as rns-rs's.
pub const PUNCH_WINDOW_MS: u64 = 10_000;
/// +ciris: the driver's punch window when the punch is ESCALATED: either
/// side advertised "b" or "q" and both run the two-sided commit. The spray
/// (1,750 knocks at 320 a second from 1.5 s) ends by about 7 s; the window
/// covers it, the birthday side's next refresh, a start skew of up to
/// 1.5 s and two round trips. Both ends derive it from the same exchanged
/// keys, so neither gives up while the other still sprays.
pub const ESCALATED_PUNCH_WINDOW_MS: u64 = 13_000;

/// +ciris (gap 1): the longest a reversal listener holds its own punch
/// back. `Strategy.tla`'s `Stop` for `rev` is `max(600 ms, 2 x relay RTT)`;
/// the node computes it from the link's RTT and caps it here, so a slow
/// relay never eats the plain punch's window (10 s) that follows.
pub const REVERSAL_HOLD_MAX_MS: u64 = 3_000;

/// +ciris (strategy order): the longest one kind of address (the same network,
/// then IPv6) is punched alone before the next joins. Two of them, the
/// escalation's silence and the whole spray still end inside
/// [`ESCALATED_PUNCH_WINDOW_MS`].
pub const HEAD_START_MAX_MS: u64 = 1_000;
/// +ciris (gap 1): `Stop`'s floor (`Strategy.tla`, STRATEGY.md section 5).
pub const REVERSAL_HOLD_MIN_MS: u64 = 600;

/// +ciris (gap 1): connection reversal (RFC 5128 section 3.2; STRATEGY.md
/// row R3b). When one end is reachable (its router mapped the session
/// socket, or it sits on no NAT) the other dials it, and the reachable end
/// answers rather than punching blind. Both ends derive the same answer from
/// REQUEST and READY.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Reversal {
    /// Both punch, as before: neither end is reachable, or one end does
    /// not understand reversal (`"w"`).
    #[default]
    None,
    /// The peer is reachable: punch it (its reachable address first) as
    /// usual. This side's own NAT opens on the way out.
    Dial,
    /// This side is reachable: answer every punch heard, and punch only the
    /// sources heard from, until the hold runs out. Then punch as usual
    /// (row R4, plain), so a mapping the router accepted but never honoured
    /// costs at most the hold.
    Listen,
}

impl Reversal {
    /// The rule both ends apply. Reachable on one side only: that side
    /// listens. Reachable on both: the initiator dials (RFC 8445's
    /// controlling agent), the responder listens. Either end without `"w"`,
    /// or neither reachable: no reversal.
    #[must_use]
    pub fn decide(
        role: Role,
        own_reachable: bool,
        peer_reachable: bool,
        both_reverse: bool,
    ) -> Self {
        if !both_reverse {
            return Reversal::None;
        }
        match (own_reachable, peer_reachable) {
            (true, false) => Reversal::Listen,
            (false, true) => Reversal::Dial,
            (true, true) if role == Role::Initiator => Reversal::Dial,
            (true, true) => Reversal::Listen,
            (false, false) => Reversal::None,
        }
    }

    /// Stable lowercase name, for counters and log fields.
    #[must_use]
    pub const fn as_str(self) -> &'static str {
        match self {
            Reversal::None => "none",
            Reversal::Dial => "dial",
            Reversal::Listen => "listen",
        }
    }
}

/// Which end of the upgrade this node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Role {
    Initiator,
    Responder,
}

/// Where the session is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Phase {
    /// Waiting for this node's reflexive address from the facilitator.
    Discovering,
    /// Initiator: REQUEST sent, waiting for ACCEPT or REJECT.
    Proposing,
    /// Initiator: accepted, waiting for the responder's READY.
    AwaitingReady,
    /// Both addresses known; the driver is punching.
    Punching,
    /// +ciris (leviculum#89): this side's punch succeeded and COMPLETE is
    /// sent; waiting for the peer's COMPLETE before either side moves.
    Committing,
    /// The punch succeeded.
    Connected,
}

/// Why a session ended without a direct path.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The peer sent REJECT with this reason byte.
    Rejected(u8),
    /// The facilitator did not answer this node's probe. +ciris
    /// (leviculum#121): or one end's did not, and there is no pair of IPv6
    /// addresses or port a router opened to go on with.
    ProbeFailed,
    /// The peer stopped answering partway through.
    Timeout,
    /// No punch frame got through in the punch window (symmetric NAT,
    /// a firewall dropping inbound UDP, or no route between the two).
    PunchFailed,
    /// +ciris (leviculum#96): the peer proposed on this link at the same
    /// moment and its proposal won the tie-break. Nothing is wrong: this
    /// node takes the peer's proposal instead of its own.
    Glare,
    /// +ciris (leviculum#98): the punched interface went down before the
    /// link moved onto it.
    InterfaceLost,
    /// +ciris (leviculum#98): the link waited on a transfer past
    /// [`crate::node::DEFERRED_MOVE_TIMEOUT_MS`] without moving.
    HeldTooLong,
    /// +ciris (leviculum#98): the peer left the direct path while this node
    /// waited on a transfer, so there is nothing to move onto.
    PeerFellBack,
    /// +ciris: this node's own host ended the attempt, for the reason the
    /// REJECT byte names: it said no, not yet, or nothing at all.
    Ended(u8),
}

/// +ciris — the peer's host candidates worth punching:
/// - its global IPv6 addresses, always: most mobile and many home networks
///   give hosts one, with no NAT in the way, only a stateful firewall that a
///   simultaneous send opens like any punch;
/// - its IPv4 host addresses only when both ends report the SAME public IP
///   (one NAT; a punch to that IP needs the router to hairpin, which many
///   home routers do not). A private address behind another NAT is
///   unreachable, and punching it only leaks datagrams onto this node's own
///   network.
#[must_use]
pub fn same_nat_alternates(
    own_public: SocketAddr,
    peer_public: SocketAddr,
    peer_local: &[SocketAddr],
) -> Vec<SocketAddr> {
    let same_nat = own_public.ip() == peer_public.ip();
    peer_local
        .iter()
        .copied()
        .filter(|a| *a != peer_public && a.port() != 0)
        .filter(|a| match a.ip() {
            core::net::IpAddr::V6(ip) => is_global_v6(&ip),
            core::net::IpAddr::V4(_) => same_nat,
        })
        .collect()
}

/// +ciris — the peer's predicted ports, on its public IP: each one not an
/// alternate already, and never its advertised address itself. Bounded by
/// [`super::wire::MAX_PREDICTED_PORTS`]. Kept apart from the alternates
/// (review item 1): those get tokened punches, these only knocks.
fn predicted_targets(
    alternates: &[SocketAddr],
    peer_public: SocketAddr,
    ports: &[u16],
) -> Vec<SocketAddr> {
    let mut out = Vec::new();
    for port in ports.iter().take(super::wire::MAX_PREDICTED_PORTS) {
        let addr = SocketAddr::new(peer_public.ip(), *port);
        if *port != 0 && addr != peer_public && !alternates.contains(&addr) && !out.contains(&addr)
        {
            out.push(addr);
        }
    }
    out
}

/// +ciris — a global unicast IPv6 address (2000::/3), the only kind a peer
/// elsewhere can reach.
#[must_use]
pub fn is_global_v6(ip: &core::net::Ipv6Addr) -> bool {
    ip.segments()[0] & 0xe000 == 0x2000
}

fn has_global_v6(addr: &SocketAddr) -> bool {
    matches!(addr.ip(), core::net::IpAddr::V6(ip) if is_global_v6(&ip))
}

/// Something the caller must do for the session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Step {
    /// Send this signal on the link's channel.
    Send(Signal),
    /// Bind a UDP socket and learn its reflexive address from `server`.
    Probe {
        server: SocketAddr,
        protocol: ProbeProtocol,
    },
    /// Punch from the probe's socket toward `peer`, and toward each of
    /// `alternates` at once: the peer's host candidates, when both ends sit
    /// behind the same NAT (+ciris). The first that proves both directions
    /// is the path.
    ///
    /// `#[non_exhaustive]` (+ciris): the fork keeps adding fields.
    #[non_exhaustive]
    Punch {
        peer: SocketAddr,
        alternates: Vec<SocketAddr>,
        /// +ciris: the peer's predicted ports on its public IP, knocked (no
        /// token) once the punch has been silent for a while.
        predicted: Vec<SocketAddr>,
        /// +ciris: the peer's NAT is random and it asked to be sprayed: also
        /// punch up to [`super::wire::MAX_SPRAY_PORTS`] random ports on its
        /// public IP, until anything is heard from it.
        spray: bool,
        /// +ciris: the punch is escalated (see [`ESCALATED_PUNCH_WINDOW_MS`]),
        /// decided from what both sides advertised, so both ends agree.
        escalated_window: bool,
        /// +ciris (pair agreement): nomination is in force, and this side
        /// is the one that nominates (the initiator) or the one that settles
        /// on the nomination (the responder). `None`: each side settles on
        /// its own first proven pair, as rns-rs does.
        nomination: Option<Role>,
        /// +ciris (gap 1): the peer's reachable address (`"e"`), when it
        /// sent one; also in `alternates` (first), and named here so the
        /// driver can tell a path that settled on it.
        peer_reachable: Option<SocketAddr>,
        /// +ciris (gap 1): connection reversal, as both ends derived it.
        reversal: Reversal,
    },
    /// The direct path is up.
    Established,
    /// The session is over without one.
    Failed(Failure),
}

/// One upgrade attempt on one link.
#[derive(Debug, Clone)]
pub struct Session {
    id: SessionId,
    role: Role,
    phase: Phase,
    phase_since_ms: u64,
    /// +ciris (diagnostics): when the session began.
    started_ms: u64,
    /// The punch token, bound to the link key and `id`.
    token: [u8; 32],
    facilitator: SocketAddr,
    protocol: ProbeProtocol,
    /// The other side's reflexive address, once known.
    peer_public: Option<SocketAddr>,
    /// +ciris: the other side's host candidates, as it sent them.
    peer_local: Vec<SocketAddr>,
    /// +ciris: this node's reflexive address, once probed (the initiator
    /// needs it when READY arrives).
    own_public: Option<SocketAddr>,
    /// +ciris (leviculum#121): this node has a global IPv6 address.
    own_v6: bool,
    /// +ciris (leviculum#89): both ends agreed to the two-sided commit: a
    /// side moves the link only once its own punch and the peer's both
    /// succeeded. Offered by every leviculum REQUEST; an rns-rs peer never
    /// sends `"c"`, so with one the session keeps the one-sided rule.
    commit: bool,
    /// The peer's COMPLETE arrived (while this side was still punching).
    peer_committed: bool,
    /// +ciris (leviculum#88): opaque bytes the REQUEST carries for the
    /// responder's host.
    host_payload: Option<Vec<u8>>,
    /// +ciris (leviculum#107): the path MTU this side's COMPLETE carried.
    own_mtu: Option<u32>,
    /// +ciris (leviculum#107): the path MTU the peer's COMPLETE carried;
    /// `None` from a peer that predates the field.
    peer_mtu: Option<u32>,
    /// +ciris (leviculum#133): the peer's COMPLETE takes a path MTU later.
    peer_takes_path_mtu: bool,
    /// +ciris: the ports the peer predicts its NAT maps toward this node,
    /// on its public IP; punched beside its advertised address.
    peer_predicted: Vec<u16>,
    /// +ciris: the peer's NAT is random and it asked to be sprayed.
    peer_birthday: bool,
    /// +ciris: this node's NAT is random; told to the peer.
    own_birthday: bool,
    /// +ciris: this node advertised predicted ports ("q").
    own_predicted: bool,
    /// +ciris (pair agreement): nomination offered (initiator) or agreed
    /// (responder, when the REQUEST offered it); in force once both did.
    nominate: bool,
    /// +ciris (pair agreement): the nomination secret, the initiator's own
    /// or the one its REQUEST carried; nomination needs it.
    nomination_secret: Option<super::wire::NominationSecret>,
    /// +ciris (gap 1): where this node's session socket is reachable (a
    /// router mapping, or no NAT), told to the peer as `"e"`.
    own_reachable: Option<SocketAddr>,
    /// +ciris (gap 1): the peer's `"e"`.
    peer_reachable: Option<SocketAddr>,
    /// +ciris (gap 1): the peer sent `"w"`.
    peer_reverses: bool,
}

impl Session {
    /// Start an upgrade as the initiator: probe first, then propose.
    pub fn initiate(
        id: SessionId,
        token: [u8; 32],
        facilitator: SocketAddr,
        protocol: ProbeProtocol,
        now_ms: u64,
    ) -> (Self, Vec<Step>) {
        let session = Session {
            id,
            role: Role::Initiator,
            phase: Phase::Discovering,
            phase_since_ms: now_ms,
            started_ms: now_ms,
            token,
            facilitator,
            protocol,
            peer_public: None,
            peer_local: Vec::new(),
            own_public: None,
            own_v6: false,
            commit: true,
            peer_committed: false,
            host_payload: None,
            own_mtu: None,
            peer_mtu: None,
            peer_takes_path_mtu: false,
            peer_predicted: Vec::new(),
            peer_birthday: false,
            own_birthday: false,
            own_predicted: false,
            nominate: true,
            nomination_secret: None,
            own_reachable: None,
            peer_reachable: None,
            peer_reverses: false,
        };
        let steps = alloc::vec![Step::Probe {
            server: facilitator,
            protocol,
        }];
        (session, steps)
    }

    /// Take a peer's REQUEST as the responder: accept, then probe the
    /// facilitator the request names, with the protocol it names.
    ///
    /// The caller has already applied its policy; a session only exists for
    /// a request that policy let through.
    pub fn respond(
        id: SessionId,
        token: [u8; 32],
        facilitator: SocketAddr,
        initiator_public: SocketAddr,
        initiator_local: Vec<SocketAddr>,
        protocol: ProbeProtocol,
        now_ms: u64,
    ) -> (Self, Vec<Step>) {
        let session = Session {
            id,
            role: Role::Responder,
            phase: Phase::Discovering,
            phase_since_ms: now_ms,
            started_ms: now_ms,
            token,
            facilitator,
            protocol,
            peer_public: Some(initiator_public),
            peer_local: initiator_local,
            own_public: None,
            own_v6: false,
            // Agreed only if the REQUEST offered it: see `set_commit`.
            commit: false,
            peer_committed: false,
            host_payload: None,
            own_mtu: None,
            peer_mtu: None,
            peer_takes_path_mtu: false,
            peer_predicted: Vec::new(),
            peer_birthday: false,
            own_birthday: false,
            own_predicted: false,
            // Agreed only if the REQUEST offered it: see `set_nominate`.
            nominate: false,
            nomination_secret: None,
            own_reachable: None,
            peer_reachable: None,
            peer_reverses: false,
        };
        let steps = alloc::vec![
            Step::Send(Signal::Accept { session: id }),
            Step::Probe {
                server: facilitator,
                protocol,
            },
        ];
        (session, steps)
    }

    pub fn id(&self) -> &SessionId {
        &self.id
    }

    pub fn role(&self) -> Role {
        self.role
    }

    pub fn phase(&self) -> Phase {
        self.phase
    }

    /// +ciris (diagnostics): when the session began.
    pub fn started_ms(&self) -> u64 {
        self.started_ms
    }

    pub fn token(&self) -> &[u8; 32] {
        &self.token
    }

    /// +ciris (leviculum#89): whether the two-sided commit is in force (as
    /// far as this side knows so far).
    pub fn commit(&self) -> bool {
        self.commit
    }

    /// +ciris (leviculum#89): a responder agrees to the two-sided commit
    /// when the REQUEST offered it. An initiator offers it by default; it
    /// turns it off here only to talk to a peer as rns-rs does.
    pub fn set_commit(&mut self, commit: bool) {
        self.commit = commit;
    }

    /// +ciris (pair agreement): a responder agrees to nomination when the
    /// REQUEST offered it; an initiator offers it by default.
    pub fn set_nominate(&mut self, nominate: bool) {
        self.nominate = nominate;
    }

    /// +ciris (pair agreement): nomination is in force (as far as this side
    /// knows so far): both ends offered it, under the two-sided commit, with
    /// a secret to prove it by.
    pub fn nominate(&self) -> bool {
        self.nominate && self.commit && self.nomination_secret.is_some()
    }

    /// +ciris (pair agreement): set the nomination secret: the initiator's
    /// own (random, from the node), or the one the REQUEST carried.
    pub fn set_nomination_secret(&mut self, secret: Option<super::wire::NominationSecret>) {
        self.nomination_secret = secret;
    }

    /// +ciris (pair agreement): the nomination secret, while nomination is
    /// in force.
    pub fn nomination_secret(&self) -> Option<super::wire::NominationSecret> {
        self.nominate().then_some(self.nomination_secret).flatten()
    }

    /// +ciris: the punch is escalated: either side advertised "b" or "q",
    /// with nomination in force (so the peer is a CIRIS node of this
    /// version, which derives the same answer from the same keys; an older
    /// peer keeps today's window).
    pub fn escalated_window(&self) -> bool {
        self.nominate()
            && (self.own_birthday
                || self.peer_birthday
                || self.own_predicted
                || !self.peer_predicted.is_empty())
    }

    /// +ciris: the punch's role in nomination, when it is in force.
    fn nomination(&self) -> Option<Role> {
        self.nominate().then_some(self.role)
    }

    /// +ciris (leviculum#88): bytes the initiator's REQUEST carries for the
    /// responder's host. Set before the probe answers.
    pub fn set_host_payload(&mut self, payload: Option<Vec<u8>>) {
        self.host_payload = payload;
    }

    /// +ciris: the initiator's REQUEST asked to be sprayed (a responder
    /// only; READY carries the responder's flag to the initiator).
    pub fn set_peer_birthday(&mut self, birthday: bool) {
        self.peer_birthday = birthday;
    }

    /// +ciris: this node's NAT allocates at random (no port to predict), so
    /// its REQUEST or READY asks the peer to spray. Set before the probe
    /// answers.
    pub fn set_own_birthday(&mut self, birthday: bool) {
        self.own_birthday = birthday;
    }

    /// +ciris: the ports the initiator's REQUEST predicted (a responder
    /// only; READY carries the responder's to the initiator).
    pub fn set_peer_predicted(&mut self, ports: Vec<u16>) {
        self.peer_predicted = ports;
        self.peer_predicted
            .truncate(super::wire::MAX_PREDICTED_PORTS);
    }

    /// +ciris (gap 1): where this node's session socket is reachable from
    /// anywhere (its router's mapping of it, or its own address on no NAT),
    /// as the driver found it while probing. Sent as `"e"` in REQUEST or
    /// READY. Set before the probe answers; `None` (the default) sends
    /// nothing. +ciris (strategy R3b): also a NAT the filtering test saw let
    /// anyone in, and whatever the host's port-mapping switch says.
    pub fn set_own_reachable(&mut self, reachable: Option<SocketAddr>) {
        self.own_reachable = reachable;
    }

    /// +ciris (gap 1): the initiator's `"e"` and `"w"`, from its REQUEST (a
    /// responder only; READY carries the responder's to the initiator).
    pub fn set_peer_reachable(&mut self, reachable: Option<SocketAddr>, reverses: bool) {
        self.peer_reachable = reachable;
        self.peer_reverses = reverses;
    }

    /// +ciris (gap 1): this session's reversal, as both ends derive it
    /// (meaningful once both REQUEST and READY are known).
    pub fn reversal(&self) -> Reversal {
        Reversal::decide(
            self.role,
            self.own_reachable.is_some(),
            self.peer_reachable.is_some(),
            self.peer_reverses,
        )
    }

    /// +ciris (gap 1): the alternates, with the peer's reachable address in
    /// front (deduplicated against the public address and the rest).
    fn with_reachable(&self, peer: SocketAddr, mut alternates: Vec<SocketAddr>) -> Vec<SocketAddr> {
        if let Some(m) = self.peer_reachable {
            alternates.retain(|a| *a != m);
            if m != peer {
                alternates.insert(0, m);
            }
        }
        alternates
    }

    /// +ciris (leviculum#96): this node's own proposal has not reached the
    /// punch, so a REQUEST arriving now crossed it.
    pub fn is_crossable(&self) -> bool {
        self.role == Role::Initiator
            && matches!(
                self.phase,
                Phase::Discovering | Phase::Proposing | Phase::AwaitingReady
            )
    }

    /// The peer's reflexive address, once the session has learned it.
    pub fn peer_public(&self) -> Option<SocketAddr> {
        self.peer_public
    }

    /// When the current phase times out, or `None` once connected.
    pub fn deadline_ms(&self) -> Option<u64> {
        let budget = match self.phase {
            Phase::Discovering => DISCOVER_TIMEOUT_MS,
            Phase::Proposing => PROPOSE_TIMEOUT_MS,
            Phase::AwaitingReady => READY_TIMEOUT_MS,
            Phase::Punching => self.wait_ms(PUNCH_TIMEOUT_MS),
            Phase::Committing => self.wait_ms(COMMIT_TIMEOUT_MS),
            Phase::Connected => return None,
        };
        Some(self.phase_since_ms.saturating_add(budget))
    }

    /// +ciris: a punch or commit wait for this session: the escalated one,
    /// or the plain one plus the nomination grace where nomination is in
    /// force; exactly `plain` otherwise.
    fn wait_ms(&self, plain: u64) -> u64 {
        if self.escalated_window() {
            ESCALATED_PUNCH_TIMEOUT_MS
        } else if self.nominate() {
            plain + NOMINATION_GRACE_MS
        } else {
            plain
        }
    }

    fn enter(&mut self, phase: Phase, now_ms: u64) {
        self.phase = phase;
        self.phase_since_ms = now_ms;
    }

    /// The probe learned this node's reflexive address.
    pub fn probed(&mut self, public: SocketAddr, now_ms: u64) -> Vec<Step> {
        self.probed_with_local(public, Vec::new(), now_ms)
    }

    /// +ciris — [`Self::probed`], with this node's host candidates: sent to
    /// the peer, which punches them if it turns out to share this node's NAT.
    pub fn probed_with_local(
        &mut self,
        public: SocketAddr,
        local: Vec<SocketAddr>,
        now_ms: u64,
    ) -> Vec<Step> {
        self.probed_with_candidates(public, local, Vec::new(), now_ms)
    }

    /// +ciris — [`Self::probed_with_local`], with the ports this node
    /// predicts its NAT will map toward the peer (see
    /// [`super::wire::MAX_PREDICTED_PORTS`]): sent to the peer, which
    /// punches them on this node's public IP.
    pub fn probed_with_candidates(
        &mut self,
        public: SocketAddr,
        local: Vec<SocketAddr>,
        predicted: Vec<u16>,
        now_ms: u64,
    ) -> Vec<Step> {
        if self.phase != Phase::Discovering {
            return Vec::new();
        }
        self.own_predicted = !predicted.is_empty();
        self.own_public = Some(public);
        self.own_v6 = core::iter::once(&public).chain(&local).any(has_global_v6);
        match self.role {
            Role::Initiator => {
                self.enter(Phase::Proposing, now_ms);
                alloc::vec![Step::Send(Signal::Request {
                    session: self.id,
                    facilitator: self.facilitator,
                    initiator_public: public,
                    protocol: self.protocol,
                    initiator_local: local,
                    commit: self.commit,
                    host_payload: self.host_payload.take(),
                    initiator_predicted: predicted,
                    initiator_birthday: self.own_birthday,
                    initiator_nominates: self.nominate(),
                    nomination_secret: self.nomination_secret(),
                    initiator_reachable: self.own_reachable,
                    initiator_reverses: true,
                })]
            }
            Role::Responder => {
                let Some(punch) = self.punch() else {
                    return self.probe_failed();
                };
                self.enter(Phase::Punching, now_ms);
                alloc::vec![
                    Step::Send(Signal::Ready {
                        session: self.id,
                        responder_public: public,
                        responder_local: local,
                        commit: self.commit,
                        responder_predicted: predicted,
                        responder_birthday: self.own_birthday,
                        responder_nominated: self.nominate(),
                        responder_holds_secret: self.nominate(),
                        responder_reachable: self.own_reachable,
                        responder_reverses: true,
                    }),
                    punch,
                ]
            }
        }
    }

    /// The punch, once this side knows both ends' addresses; `None` when no
    /// pair of them can meet.
    ///
    /// +ciris (leviculum#121, `Strategy.tla` with a silent facilitator): a path
    /// between two IPv4 addresses needs each end to know the other's. An end
    /// whose facilitator was silent names its global IPv6 address instead, and
    /// what is left is the pair of IPv6 addresses (R2) and a port one end's
    /// router opened (R5). The rest is not tried, and neither are ports
    /// predicted or sprayed. What decides the window stays as both ends said
    /// it, so it is the same at both.
    fn punch(&self) -> Option<Step> {
        let (own, peer) = (self.own_public?, self.peer_public?);
        let named = |public: SocketAddr, reachable: Option<SocketAddr>| {
            public.is_ipv4() || reachable.is_some_and(|a| a.is_ipv4())
        };
        let stood_in = (has_global_v6(&own) || has_global_v6(&peer))
            && !(named(own, self.own_reachable) && named(peer, self.peer_reachable));
        let (peer, alternates, predicted, spray) = if stood_in {
            let mut targets: Vec<SocketAddr> = Vec::new();
            for addr in core::iter::once(&peer).chain(&self.peer_local) {
                if self.own_v6 && has_global_v6(addr) && addr.port() != 0 && !targets.contains(addr)
                {
                    targets.push(*addr);
                }
            }
            targets.extend(self.peer_reachable.filter(|m| !targets.contains(m)));
            if targets.is_empty() {
                // The peer can still dial a port opened here.
                self.own_reachable?;
                targets.push(peer);
            }
            (targets.remove(0), targets, Vec::new(), false)
        } else {
            let alternates = same_nat_alternates(own, peer, &self.peer_local);
            let predicted = predicted_targets(&alternates, peer, &self.peer_predicted);
            let alternates = self.with_reachable(peer, alternates);
            (peer, alternates, predicted, self.peer_birthday)
        };
        Some(Step::Punch {
            peer,
            alternates,
            predicted,
            spray,
            escalated_window: self.escalated_window(),
            nomination: self.nomination(),
            peer_reachable: self.peer_reachable,
            reversal: self.reversal(),
        })
    }

    /// The probe got no answer.
    ///
    /// A responder tells the initiator rather than leaving it to time out.
    pub fn probe_failed(&mut self) -> Vec<Step> {
        if self.phase != Phase::Discovering {
            return Vec::new();
        }
        let mut steps = Vec::new();
        if self.role == Role::Responder {
            steps.push(Step::Send(Signal::Reject {
                session: self.id,
                reason: REJECT_PROBE_FAILED,
            }));
        }
        steps.push(Step::Failed(Failure::ProbeFailed));
        steps
    }

    /// A signal for this session arrived on the link.
    ///
    /// Signals that do not fit the current phase are ignored: the channel is
    /// reliable and ordered, so one can only be a peer bug or a stale
    /// session's leftover, and neither should end a live session.
    pub fn signal(&mut self, signal: &Signal, now_ms: u64) -> Vec<Step> {
        if signal.session() != &self.id {
            return Vec::new();
        }
        match (self.role, self.phase, signal) {
            (Role::Initiator, Phase::Proposing, Signal::Accept { .. }) => {
                self.enter(Phase::AwaitingReady, now_ms);
                Vec::new()
            }
            // A responder whose probe failed rejects after it accepted, so a
            // REJECT is valid while waiting for READY as well.
            (
                Role::Initiator,
                Phase::Proposing | Phase::AwaitingReady,
                Signal::Reject { reason, .. },
            ) => alloc::vec![Step::Failed(if *reason == REJECT_GLARE {
                Failure::Glare
            } else {
                Failure::Rejected(*reason)
            })],
            (
                Role::Initiator,
                Phase::AwaitingReady,
                Signal::Ready {
                    responder_public,
                    responder_local,
                    commit,
                    responder_predicted,
                    responder_birthday,
                    responder_nominated,
                    responder_holds_secret,
                    responder_reachable,
                    responder_reverses,
                    ..
                },
            ) => {
                // In force only when the responder agreed too.
                self.commit = self.commit && *commit;
                // Review 6 finding 8: nominate only when the responder says it
                // holds the secret ("v"); a build that knew "n" but not "k"
                // would drop every 72-byte frame.
                self.nominate = self.nominate && *responder_nominated && *responder_holds_secret;
                self.peer_public = Some(*responder_public);
                self.peer_local.clone_from(responder_local);
                self.peer_predicted = responder_predicted.clone();
                self.peer_predicted
                    .truncate(super::wire::MAX_PREDICTED_PORTS);
                self.peer_birthday = *responder_birthday;
                self.peer_reachable = *responder_reachable;
                self.peer_reverses = *responder_reverses;
                let Some(punch) = self.punch() else {
                    // The peer is punching already: say it is for nothing.
                    return alloc::vec![
                        Step::Send(Signal::Reject {
                            session: self.id,
                            reason: REJECT_PROBE_FAILED,
                        }),
                        Step::Failed(Failure::ProbeFailed),
                    ];
                };
                self.enter(Phase::Punching, now_ms);
                alloc::vec![punch]
            }
            // +ciris: the peer's host ended the attempt while this node was
            // still probing: nothing to answer, so no address is sent either.
            (Role::Responder, Phase::Discovering, Signal::Reject { reason, .. }) => {
                alloc::vec![Step::Failed(Failure::Rejected(*reason))]
            }
            // +ciris (leviculum#89): the peer's half of the two-sided commit.
            (
                _,
                Phase::Punching,
                Signal::Complete {
                    mtu,
                    takes_path_mtu,
                    ..
                },
            ) if self.commit => {
                self.peer_committed = true;
                self.peer_mtu = *mtu;
                self.peer_takes_path_mtu = *takes_path_mtu;
                Vec::new()
            }
            (
                _,
                Phase::Committing,
                Signal::Complete {
                    mtu,
                    takes_path_mtu,
                    ..
                },
            ) => {
                self.peer_mtu = *mtu;
                self.peer_takes_path_mtu = *takes_path_mtu;
                self.enter(Phase::Connected, now_ms);
                alloc::vec![Step::Established]
            }
            (_, Phase::Punching | Phase::Committing, Signal::Reject { reason, .. })
                if self.commit =>
            {
                alloc::vec![Step::Failed(Failure::Rejected(*reason))]
            }
            _ => Vec::new(),
        }
    }

    /// The driver's verdict on the punch, and (+ciris, leviculum#107) the
    /// path MTU its probe found, which this side's COMPLETE carries.
    pub fn punched_with_mtu(
        &mut self,
        succeeded: bool,
        path_mtu: Option<u32>,
        now_ms: u64,
    ) -> Vec<Step> {
        if self.phase != Phase::Punching {
            return Vec::new();
        }
        if !self.commit {
            // One-sided, as rns-rs decides: this side's verdict alone.
            return if succeeded {
                self.enter(Phase::Connected, now_ms);
                alloc::vec![Step::Established]
            } else {
                alloc::vec![Step::Failed(Failure::PunchFailed)]
            };
        }
        // +ciris (leviculum#89): two-sided. A punch can succeed on one side
        // only, and a side that moved alone sent its replies into a socket
        // the other had already released. So each side tells the other its
        // verdict, and moves only when both succeeded.
        if succeeded {
            self.own_mtu = path_mtu;
            let complete = Step::Send(Signal::Complete {
                session: self.id,
                mtu: path_mtu,
                takes_path_mtu: path_mtu.is_some(),
            });
            if self.peer_committed {
                self.enter(Phase::Connected, now_ms);
                alloc::vec![complete, Step::Established]
            } else {
                self.enter(Phase::Committing, now_ms);
                alloc::vec![complete]
            }
        } else {
            alloc::vec![
                Step::Send(Signal::Reject {
                    session: self.id,
                    reason: REJECT_PUNCH_FAILED,
                }),
                Step::Failed(Failure::PunchFailed),
            ]
        }
    }

    /// Fail the session if its phase deadline has passed.
    pub fn poll(&mut self, now_ms: u64) -> Vec<Step> {
        match self.deadline_ms() {
            Some(deadline) if now_ms >= deadline => {
                let failure = if self.phase == Phase::Discovering {
                    Failure::ProbeFailed
                } else if self.phase == Phase::Punching && self.commit {
                    // +ciris (review pass 5, item 3): the driver's verdict
                    // never came; say so, as a failed punch does, so the
                    // peer does not sit out its whole commit wait.
                    return alloc::vec![
                        Step::Send(Signal::Reject {
                            session: self.id,
                            reason: REJECT_PUNCH_FAILED,
                        }),
                        Step::Failed(Failure::PunchFailed),
                    ];
                } else if self.phase == Phase::Punching {
                    Failure::PunchFailed
                } else if self.phase == Phase::Committing {
                    // The peer never said how its punch went. +ciris
                    // (strategy review): its COMPLETE may only be late, and
                    // ours may reach it after this; say we gave up, so a peer
                    // that moved on our COMPLETE comes back (it honours an
                    // abort for its own session even once direct).
                    return alloc::vec![
                        Step::Send(Signal::Reject {
                            session: self.id,
                            reason: REJECT_PUNCH_FAILED,
                        }),
                        Step::Failed(Failure::Timeout),
                    ];
                } else {
                    Failure::Timeout
                };
                alloc::vec![Step::Failed(failure)]
            }
            _ => Vec::new(),
        }
    }

    /// The driver's verdict on the punch, with no path MTU: the COMPLETE
    /// goes without `"m"`, as every peer before leviculum#107 sends it.
    pub fn punched(&mut self, succeeded: bool, now_ms: u64) -> Vec<Step> {
        self.punched_with_mtu(succeeded, None, now_ms)
    }

    /// +ciris (leviculum#107): the MTU the link moves at. Both ends' COMPLETEs
    /// carried a probed path MTU: the smaller, so it fits both directions and
    /// both ends compute the same number. Otherwise (the one-sided rule with
    /// rns-rs, or a peer that predates the field)
    /// [`super::DIRECT_LINK_MTU`], which is what such a peer lowers to.
    pub fn move_mtu(&self) -> u32 {
        agreed_move_mtu(self.commit.then_some(self.own_mtu).flatten(), self.peer_mtu)
    }

    /// +ciris (leviculum#133): the path MTUs of both COMPLETEs, this side's
    /// and the peer's, when each side takes a larger one later.
    pub(crate) fn path_mtus(&self) -> Option<(u32, u32)> {
        let own = self.own_complete_mtu()?;
        let peer = self.peer_mtu.filter(|_| self.peer_takes_path_mtu)?;
        Some((own, peer))
    }

    /// +ciris (leviculum#107 with review pass 5 item 1): the path MTU this
    /// side's COMPLETE carried, under the two-sided commit; `None` without
    /// it. Kept past the session for a COMPLETE that comes late.
    #[must_use]
    pub fn own_complete_mtu(&self) -> Option<u32> {
        self.commit.then_some(self.own_mtu).flatten()
    }
}

/// +ciris (leviculum#107): the MTU two COMPLETEs agree, `own` (under the
/// two-sided commit) and `peer`: the smaller, capped at `DIRECT_LINK_MTU`;
/// `DIRECT_LINK_MTU` when either did not carry one.
#[must_use]
pub fn agreed_move_mtu(own: Option<u32>, peer: Option<u32>) -> u32 {
    match (own, peer) {
        (Some(own), Some(peer)) => own.min(peer).min(super::DIRECT_LINK_MTU),
        _ => super::DIRECT_LINK_MTU,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::direct_link::wire::{REJECT_BUSY, REJECT_POLICY};

    const ID: SessionId = [0x42; 16];
    const TOKEN: [u8; 32] = [0x24; 32];

    fn t() -> SocketAddr {
        "203.0.113.7:4343".parse().unwrap()
    }
    fn a_pub() -> SocketAddr {
        "198.51.100.1:5000".parse().unwrap()
    }
    fn b_pub() -> SocketAddr {
        "192.0.2.9:6000".parse().unwrap()
    }

    /// Feed every `Send` from one side into the other, as the link would.
    fn deliver(steps: &[Step], to: &mut Session, now: u64) -> Vec<Step> {
        steps
            .iter()
            .filter_map(|s| match s {
                Step::Send(sig) => Some(to.signal(sig, now)),
                _ => None,
            })
            .flatten()
            .collect()
    }

    fn request_from(steps: &[Step]) -> &Signal {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Send(sig @ Signal::Request { .. }) => Some(sig),
                _ => None,
            })
            .expect("a REQUEST")
    }

    #[test]
    fn full_upgrade_both_sides() {
        let (mut a, steps) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        assert_eq!(
            steps,
            [Step::Probe {
                server: t(),
                protocol: ProbeProtocol::Rnsp
            }]
        );

        let steps = a.probed(a_pub(), 100);
        assert_eq!(a.phase(), Phase::Proposing);
        let Signal::Request {
            session,
            facilitator,
            initiator_public,
            protocol,
            initiator_local,
            commit: true,
            initiator_predicted: _,
            host_payload: None,
            initiator_birthday: _,
            initiator_nominates: _,
            nomination_secret: _,
            initiator_reachable: _,
            initiator_reverses: _,
        } = request_from(&steps).clone()
        else {
            unreachable!()
        };
        assert_eq!(initiator_public, a_pub());

        let (mut b, b_steps) = Session::respond(
            session,
            TOKEN,
            facilitator,
            initiator_public,
            initiator_local,
            protocol,
            150,
        );
        assert_eq!(
            b_steps[1],
            Step::Probe {
                server: t(),
                protocol: ProbeProtocol::Rnsp
            }
        );
        assert!(deliver(&b_steps, &mut a, 160).is_empty());
        assert_eq!(a.phase(), Phase::AwaitingReady);

        let b_steps = b.probed(b_pub(), 200);
        assert_eq!(b.phase(), Phase::Punching);
        assert_eq!(
            b_steps[1],
            Step::Punch {
                peer: a_pub(),
                alternates: Vec::new(),
                spray: false,
                predicted: Vec::new(),
                escalated_window: false,
                nomination: None,
                peer_reachable: None,
                reversal: Reversal::None,
            }
        );

        let a_steps = deliver(&b_steps, &mut a, 210);
        assert_eq!(
            a_steps,
            [Step::Punch {
                peer: b_pub(),
                alternates: Vec::new(),
                spray: false,
                predicted: Vec::new(),
                escalated_window: false,
                nomination: None,
                peer_reachable: None,
                reversal: Reversal::None,
            }]
        );
        assert_eq!(a.peer_public(), Some(b_pub()));

        assert_eq!(a.punched(true, 300), [Step::Established]);
        assert_eq!(b.punched(true, 300), [Step::Established]);
        assert_eq!(a.deadline_ms(), None);
        assert!(
            a.poll(u64::MAX).is_empty(),
            "a connected session never times out"
        );
    }

    /// +ciris: two nodes behind one NAT (the same public IP) punch each
    /// other's host candidates too; a router that does not hairpin never
    /// delivers a punch sent to its own public address. Behind different NATs
    /// a host candidate is never punched.
    /// +ciris: each side's predicted ports reach the other in REQUEST and
    /// READY, and are punched on the predicting side's public IP.
    #[test]
    fn predicted_ports_are_punched_on_the_predicting_sides_ip() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let steps = a.probed_with_candidates(a_pub(), Vec::new(), alloc::vec![5001, 5002], 1);
        let Signal::Request {
            initiator_predicted,
            ..
        } = request_from(&steps)
        else {
            unreachable!()
        };
        assert_eq!(initiator_predicted, &[5001, 5002]);
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 2);
        b.set_peer_predicted(initiator_predicted.clone());
        let b_steps = b.probed_with_candidates(b_pub(), Vec::new(), alloc::vec![6003], 3);
        let ip = |p: u16| SocketAddr::new(a_pub().ip(), p);
        assert!(b_steps.iter().any(|s| matches!(
            s,
            Step::Punch { peer, predicted, .. } if *peer == a_pub() && *predicted == [ip(5001), ip(5002)]
        )));
        let _ = deliver(&[Step::Send(Signal::Accept { session: ID })], &mut a, 4);
        let a_steps = deliver(&b_steps, &mut a, 5);
        assert!(a_steps.iter().any(|s| matches!(
            s,
            Step::Punch { peer, alternates, predicted, .. }
                if *peer == b_pub() && alternates.is_empty()
                    && *predicted == [SocketAddr::new(b_pub().ip(), 6003)]
        )));
    }

    /// +ciris: a node behind a random NAT asks to be sprayed, and only the
    /// peer it asked sprays: REQUEST's flag makes the responder's punch
    /// spray, READY's makes the initiator's.
    #[test]
    fn a_random_nat_asks_its_peer_to_spray() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.set_own_birthday(true);
        let steps = a.probed_with_candidates(a_pub(), Vec::new(), Vec::new(), 1);
        let Signal::Request {
            initiator_birthday, ..
        } = request_from(&steps)
        else {
            unreachable!()
        };
        assert!(*initiator_birthday);
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 2);
        b.set_peer_birthday(*initiator_birthday);
        let b_steps = b.probed_with_candidates(b_pub(), Vec::new(), Vec::new(), 3);
        assert!(b_steps
            .iter()
            .any(|s| matches!(s, Step::Punch { spray: true, .. })));
        let _ = deliver(&[Step::Send(Signal::Accept { session: ID })], &mut a, 4);
        let a_steps = deliver(&b_steps, &mut a, 5);
        assert!(
            a_steps
                .iter()
                .any(|s| matches!(s, Step::Punch { spray: false, .. })),
            "B's NAT is not random: A does not spray"
        );
    }

    #[test]
    fn behind_one_nat_each_side_punches_the_others_host_candidate() {
        use core::net::{IpAddr, Ipv4Addr};
        let shared = IpAddr::V4(Ipv4Addr::new(73, 45, 127, 73));
        let (a_pub, b_pub) = (
            SocketAddr::new(shared, 48098),
            SocketAddr::new(shared, 55418),
        );
        let a_lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 10)), 40001);
        let b_lan = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(192, 168, 1, 11)), 40002);

        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let steps = a.probed_with_local(a_pub, alloc::vec![a_lan], 1);
        let Signal::Request {
            session,
            facilitator,
            initiator_public,
            protocol,
            initiator_local,
            commit: true,
            initiator_predicted: _,
            host_payload: None,
            initiator_birthday: _,
            initiator_nominates: _,
            nomination_secret: _,
            initiator_reachable: _,
            initiator_reverses: _,
        } = request_from(&steps).clone()
        else {
            unreachable!()
        };
        assert_eq!(
            initiator_local,
            [a_lan],
            "the request carries A's host candidate"
        );
        let (mut b, b_steps) = Session::respond(
            session,
            TOKEN,
            facilitator,
            initiator_public,
            initiator_local,
            protocol,
            2,
        );
        deliver(&b_steps, &mut a, 3);
        let b_steps = b.probed_with_local(b_pub, alloc::vec![b_lan], 4);
        assert_eq!(
            b_steps[1],
            Step::Punch {
                peer: a_pub,
                alternates: alloc::vec![a_lan],
                spray: false,
                predicted: Vec::new(),
                escalated_window: false,
                nomination: None,
                peer_reachable: None,
                reversal: Reversal::None,
            },
            "B punches A's public address and A's host candidate"
        );
        let a_steps = deliver(&b_steps, &mut a, 5);
        assert_eq!(
            a_steps,
            [Step::Punch {
                peer: b_pub,
                alternates: alloc::vec![b_lan],
                spray: false,
                predicted: Vec::new(),
                escalated_window: false,
                nomination: None,
                peer_reachable: None,
                reversal: Reversal::None,
            }],
            "A punches B's public address and B's host candidate"
        );

        // Different public IPs: a host candidate is never punched.
        let other: SocketAddr = "192.0.2.9:6000".parse().unwrap();
        assert!(same_nat_alternates(a_pub, other, &[b_lan]).is_empty());
    }

    /// +ciris: a peer's global IPv6 address is punched across NATs too; its
    /// link-local or unique-local ones never are.
    #[test]
    fn a_global_ipv6_candidate_is_punched_whatever_the_public_ipv4() {
        let a_pub: SocketAddr = "198.51.100.1:5000".parse().unwrap();
        let b_pub: SocketAddr = "203.0.113.7:6000".parse().unwrap();
        let global: SocketAddr = "[2001:db8:1::5]:6000".parse().unwrap();
        let link_local: SocketAddr = "[fe80::1]:6000".parse().unwrap();
        let ula: SocketAddr = "[fd00::5]:6000".parse().unwrap();
        let lan: SocketAddr = "192.168.1.5:6000".parse().unwrap();
        assert_eq!(
            same_nat_alternates(a_pub, b_pub, &[lan, global, link_local, ula]),
            alloc::vec![global]
        );
    }

    /// The punch step one side ends up with: (escalated window, nomination).
    fn punch_shape(steps: &[Step]) -> (bool, Option<Role>) {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Punch {
                    escalated_window,
                    nomination,
                    ..
                } => Some((*escalated_window, *nomination)),
                _ => None,
            })
            .expect("a punch")
    }

    /// Run one upgrade to the punch with what each side advertises, and
    /// whether the responder takes the commit and nomination it is offered.
    fn shapes(
        a_b: bool,
        a_q: bool,
        b_b: bool,
        b_q: bool,
        b_agrees: bool,
    ) -> ((bool, Option<Role>), (bool, Option<Role>)) {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.set_nomination_secret(Some(crate::direct_link::wire::NominationSecret([0x6B; 16])));
        a.set_own_birthday(a_b);
        let ports = |on: bool, p: u16| if on { alloc::vec![p] } else { Vec::new() };
        let steps = a.probed_with_candidates(a_pub(), Vec::new(), ports(a_q, 5001), 1);
        let Signal::Request {
            initiator_public,
            commit,
            initiator_predicted,
            initiator_birthday,
            initiator_nominates,
            nomination_secret,
            ..
        } = request_from(&steps).clone()
        else {
            unreachable!()
        };
        let (mut b, b_steps) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            Vec::new(),
            ProbeProtocol::Rnsp,
            2,
        );
        b.set_commit(commit && b_agrees);
        b.set_nominate(initiator_nominates && b_agrees);
        b.set_nomination_secret(nomination_secret);
        b.set_peer_predicted(initiator_predicted);
        b.set_peer_birthday(initiator_birthday);
        deliver(&b_steps, &mut a, 3);
        b.set_own_birthday(b_b);
        let b_steps = b.probed_with_candidates(b_pub(), Vec::new(), ports(b_q, 6001), 4);
        let a_steps = deliver(&b_steps, &mut a, 5);
        (punch_shape(&a_steps), punch_shape(&b_steps))
    }

    /// +ciris (fourth review G, Eric's condition 1): both ends agree whether
    /// the punch is escalated, from the "b" and "q" they exchanged, whoever
    /// advertised them: the side that only answers an escalation (the easy
    /// side, which sprays) runs the long window too, so neither can give up
    /// and abort the other mid-spray. Plain punches keep the plain window.
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn both_ends_agree_on_the_escalated_window_from_what_they_exchanged() {
        for bits in 0..16u8 {
            let (a_b, a_q, b_b, b_q) = (bits & 1 != 0, bits & 2 != 0, bits & 4 != 0, bits & 8 != 0);
            let ((a_win, _), (b_win, _)) = shapes(a_b, a_q, b_b, b_q, true);
            let escalated = a_b || a_q || b_b || b_q;
            assert_eq!((a_win, b_win), (escalated, escalated), "{bits:04b}");
            // Without the commit (an rns-rs-like peer) nothing changes.
            let ((a_win, _), (b_win, _)) = shapes(a_b, a_q, b_b, b_q, false);
            assert_eq!((a_win, b_win), (false, false), "{bits:04b} plain");
        }
        assert!(ESCALATED_PUNCH_WINDOW_MS > PUNCH_WINDOW_MS);
        // The window, the responder's start delay (1.5 s at most) and the
        // nomination grace all fit; a plain punch keeps today's waits.
        assert!(
            ESCALATED_PUNCH_TIMEOUT_MS >= ESCALATED_PUNCH_WINDOW_MS + 1_500 + NOMINATION_GRACE_MS
        );
        assert_eq!((PUNCH_TIMEOUT_MS, COMMIT_TIMEOUT_MS), (12_000, 12_000));
        assert!(
            PUNCH_TIMEOUT_MS + NOMINATION_GRACE_MS >= PUNCH_WINDOW_MS + 1_500 + NOMINATION_GRACE_MS
        );
    }

    /// +ciris (pair agreement): nomination is in force only when both ends
    /// run the commit and the responder agreed; the initiator nominates.
    #[test]
    fn nomination_is_agreed_in_request_and_ready() {
        let ((_, a_nom), (_, b_nom)) = shapes(false, false, false, false, true);
        assert_eq!(
            (a_nom, b_nom),
            (Some(Role::Initiator), Some(Role::Responder))
        );
        let ((_, a_nom), (_, b_nom)) = shapes(false, false, false, false, false);
        assert_eq!((a_nom, b_nom), (None, None));
    }

    /// +ciris (review 6 finding 8): a responder that answers "n" but does
    /// not say it holds the secret ("v"), as a build that knew "n" but not
    /// "k" does, gets a plain punch: the initiator does not send 72-byte
    /// nominated frames it would drop. The same READY with "v" nominates.
    #[test]
    fn an_initiator_nominates_only_when_the_responder_holds_the_secret() {
        for holds in [true, false] {
            let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
            a.set_nomination_secret(Some(crate::direct_link::wire::NominationSecret([0x6B; 16])));
            let steps = a.probed_with_candidates(a_pub(), Vec::new(), Vec::new(), 1);
            let Signal::Request {
                initiator_public,
                commit,
                initiator_nominates,
                nomination_secret,
                ..
            } = request_from(&steps).clone()
            else {
                unreachable!()
            };
            let (mut b, b_steps) = Session::respond(
                ID,
                TOKEN,
                t(),
                initiator_public,
                Vec::new(),
                ProbeProtocol::Rnsp,
                2,
            );
            b.set_commit(commit);
            b.set_nominate(initiator_nominates);
            b.set_nomination_secret(nomination_secret);
            deliver(&b_steps, &mut a, 3);
            let mut b_steps = b.probed_with_candidates(b_pub(), Vec::new(), Vec::new(), 4);
            for step in b_steps.iter_mut() {
                if let Step::Send(Signal::Ready {
                    responder_nominated,
                    responder_holds_secret,
                    ..
                }) = step
                {
                    assert!(*responder_nominated && *responder_holds_secret);
                    // The older build: "n" without "v".
                    *responder_holds_secret = holds;
                }
            }
            let a_steps = deliver(&b_steps, &mut a, 5);
            let (_, a_nom) = punch_shape(&a_steps);
            assert_eq!(a_nom.is_some(), holds, "holds={holds}");
        }
    }

    /// +ciris (review pass 5, item 3): every wait covers the slowest verdict:
    /// the responder's start delay, its punch window (the path-MTU probe now
    /// runs inside it) and, with nomination, the grace. A Punching timeout
    /// says so.
    #[test]
    #[allow(clippy::assertions_on_constants)]
    fn every_wait_covers_the_slowest_verdict_and_a_punch_timeout_says_so() {
        let start = 1_500; // RESPONDER_START_DELAY_MAX_MS
        for (escalated, nominate, wait) in [
            (false, false, PUNCH_TIMEOUT_MS),
            (false, true, PUNCH_TIMEOUT_MS + NOMINATION_GRACE_MS),
            (true, true, ESCALATED_PUNCH_TIMEOUT_MS),
        ] {
            let window = if escalated {
                ESCALATED_PUNCH_WINDOW_MS
            } else {
                PUNCH_WINDOW_MS
            };
            let grace = if nominate { NOMINATION_GRACE_MS } else { 0 };
            assert!(
                start + window + grace <= wait,
                "escalated={escalated} nominate={nominate}: {} > {wait}",
                start + window + grace
            );
        }
        assert!(MTU_PROBE_WINDOW_MS < PUNCH_WINDOW_MS);
        // The timeout itself: under the commit, REJECT, then fail.
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let steps = a.probed(a_pub(), 1);
        let Signal::Request {
            initiator_public, ..
        } = request_from(&steps).clone()
        else {
            unreachable!()
        };
        let (mut b, b_steps) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            Vec::new(),
            ProbeProtocol::Rnsp,
            2,
        );
        b.set_commit(true);
        deliver(&b_steps, &mut a, 3);
        let b_steps = b.probed(b_pub(), 4);
        assert_eq!(b.phase(), Phase::Punching);
        let deadline = b.deadline_ms().unwrap();
        assert_eq!(
            b.poll(deadline),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_PUNCH_FAILED
                }),
                Step::Failed(Failure::PunchFailed)
            ]
        );
        let _ = b_steps;
    }

    /// +ciris (strategy review): a side whose commit wait runs out tells the
    /// peer, which may yet move on this side's late COMPLETE and must come
    /// back.
    #[test]
    fn a_commit_timeout_says_so() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let steps = a.probed(a_pub(), 1);
        let Signal::Request {
            initiator_public, ..
        } = request_from(&steps).clone()
        else {
            unreachable!()
        };
        let (mut b, b_steps) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            Vec::new(),
            ProbeProtocol::Rnsp,
            2,
        );
        b.set_commit(true);
        deliver(&b_steps, &mut a, 3);
        let b_steps = b.probed(b_pub(), 4);
        deliver(&b_steps, &mut a, 5);
        assert_eq!(a.punched(true, 6).len(), 1, "COMPLETE, then Committing");
        let deadline = a.deadline_ms().expect("committing");
        assert_eq!(
            a.poll(deadline),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_PUNCH_FAILED
                }),
                Step::Failed(Failure::Timeout)
            ]
        );
    }

    #[test]
    fn reject_ends_the_initiator_in_either_waiting_phase() {
        for accept_first in [false, true] {
            let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Stun, 0);
            a.probed(a_pub(), 1);
            if accept_first {
                a.signal(&Signal::Accept { session: ID }, 2);
            }
            let steps = a.signal(
                &Signal::Reject {
                    session: ID,
                    reason: REJECT_POLICY,
                },
                3,
            );
            assert_eq!(steps, [Step::Failed(Failure::Rejected(REJECT_POLICY))]);
        }
    }

    /// +ciris (leviculum#96): the winner's refusal is no refusal of the link.
    #[test]
    fn a_glare_reject_is_not_a_rejection() {
        for accept_first in [false, true] {
            let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
            a.probed(a_pub(), 1);
            if accept_first {
                a.signal(&Signal::Accept { session: ID }, 2);
            }
            let steps = a.signal(
                &Signal::Reject {
                    session: ID,
                    reason: REJECT_GLARE,
                },
                3,
            );
            assert_eq!(steps, [Step::Failed(Failure::Glare)]);
        }
    }

    /// +ciris (leviculum#96): only a proposal that has not reached the punch
    /// can be crossed; an accepted peer's session never can.
    #[test]
    fn a_session_is_crossable_only_as_an_initiator_before_the_punch() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        assert!(a.is_crossable(), "discovering");
        a.probed(a_pub(), 1);
        assert!(a.is_crossable(), "proposing");
        a.signal(&Signal::Accept { session: ID }, 2);
        assert!(a.is_crossable(), "awaiting ready");
        let ready = Signal::Ready {
            session: ID,
            responder_public: b_pub(),
            responder_local: Vec::new(),
            commit: true,
            responder_predicted: alloc::vec::Vec::new(),
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        a.signal(&ready, 3);
        assert_eq!(a.phase(), Phase::Punching);
        assert!(!a.is_crossable(), "punching");
        let (b, _) = Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        assert!(!b.is_crossable(), "a responder");
    }

    #[test]
    fn a_responder_whose_probe_fails_rejects() {
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        assert_eq!(
            b.probe_failed(),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_PROBE_FAILED
                }),
                Step::Failed(Failure::ProbeFailed)
            ]
        );
    }

    #[test]
    fn signals_for_another_session_or_phase_are_ignored() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.probed(a_pub(), 1);
        let other = [0x43; 16];
        assert!(a.signal(&Signal::Accept { session: other }, 2).is_empty());
        assert_eq!(a.phase(), Phase::Proposing);
        // READY before ACCEPT does not jump the phase.
        let ready = Signal::Ready {
            session: ID,
            responder_public: b_pub(),
            responder_local: Vec::new(),
            commit: false,
            responder_predicted: alloc::vec::Vec::new(),
            responder_birthday: false,
            responder_nominated: false,
            responder_holds_secret: false,
            responder_reachable: None,
            responder_reverses: false,
        };
        assert!(a.signal(&ready, 2).is_empty());
        assert_eq!(a.phase(), Phase::Proposing);
        // A responder that is still probing takes a REJECT alone: the peer's
        // host ended the attempt, so nothing is answered and no address sent.
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        assert!(b.signal(&Signal::Accept { session: ID }, 1).is_empty());
        let busy = |session| Signal::Reject {
            session,
            reason: REJECT_BUSY,
        };
        assert!(b.signal(&busy(other), 1).is_empty());
        assert_eq!(
            b.signal(&busy(ID), 1),
            [Step::Failed(Failure::Rejected(REJECT_BUSY))]
        );
    }

    #[test]
    fn each_waiting_phase_times_out_with_its_own_cause() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 1_000);
        assert!(a.poll(1_000 + DISCOVER_TIMEOUT_MS - 1).is_empty());
        assert_eq!(
            a.poll(1_000 + DISCOVER_TIMEOUT_MS),
            [Step::Failed(Failure::ProbeFailed)]
        );

        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.probed(a_pub(), 5);
        assert_eq!(a.deadline_ms(), Some(5 + PROPOSE_TIMEOUT_MS));
        assert_eq!(
            a.poll(5 + PROPOSE_TIMEOUT_MS),
            [Step::Failed(Failure::Timeout)]
        );

        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        b.probed(b_pub(), 7);
        assert_eq!(
            b.poll(7 + PUNCH_TIMEOUT_MS),
            [Step::Failed(Failure::PunchFailed)]
        );
    }

    #[test]
    fn a_failed_punch_fails_the_session() {
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        b.probed(b_pub(), 1);
        assert_eq!(b.punched(false, 2), [Step::Failed(Failure::PunchFailed)]);
    }

    /// What one end has, as its driver would report it.
    #[derive(Debug, Clone, Copy)]
    struct Has {
        /// Its facilitator answered.
        answered: bool,
        v6: bool,
        /// Its router maps the session's port.
        mapped: bool,
        /// Its NAT is random ("b") and predicted ("q").
        hard: bool,
    }

    impl Has {
        /// Every combination.
        fn all() -> impl Iterator<Item = Has> {
            (0..16u8).map(|bits| Has {
                answered: bits & 1 != 0,
                v6: bits & 2 != 0,
                mapped: bits & 4 != 0,
                hard: bits & 8 != 0,
            })
        }

        /// The end's IPv4 address, IPv6 address and mapped port, on host `n`.
        fn addrs(n: u8) -> (SocketAddr, SocketAddr, SocketAddr) {
            let v4 = core::net::Ipv4Addr::new(198, 51, 100, n);
            let v6 = core::net::Ipv6Addr::new(0x2001, 0x4860, 0, 0, 0, 0, 0, n.into());
            ((v4, 5_000).into(), (v6, 5_000).into(), (v4, 41_000).into())
        }

        /// The driver's word on the probe. A silent facilitator measures no
        /// NAT, and the IPv6 address stands in for its answer.
        fn probed(self, n: u8, session: &mut Session, now: u64) -> Vec<Step> {
            let (v4, v6, mapped) = Self::addrs(n);
            let lan = SocketAddr::from(([192, 168, 1, n], 5_000));
            let mut local = alloc::vec![lan];
            local.extend(self.v6.then_some(v6));
            let hard = self.hard && self.answered;
            session.set_own_reachable(self.mapped.then_some(mapped));
            session.set_own_birthday(hard);
            let ports = if hard { alloc::vec![7_000] } else { Vec::new() };
            match self.answered.then_some(v4).or(self.v6.then_some(v6)) {
                Some(public) => session.probed_with_candidates(public, local, ports, now),
                None => session.probe_failed(),
            }
        }
    }

    /// The steps each end is left with after the signals crossed.
    fn between(a: Has, b: Has) -> [Vec<Step>; 2] {
        let (mut sa, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let secret = crate::direct_link::wire::NominationSecret([0x6B; 16]);
        sa.set_nomination_secret(Some(secret));
        let first = a.probed(1, &mut sa, 1);
        let Some(Step::Send(Signal::Request {
            initiator_public,
            initiator_local,
            commit,
            initiator_predicted,
            initiator_birthday,
            initiator_nominates,
            nomination_secret,
            initiator_reachable,
            initiator_reverses,
            ..
        })) = first.first().cloned()
        else {
            return [first, Vec::new()];
        };
        let (mut sb, accept) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            initiator_local,
            ProbeProtocol::Rnsp,
            2,
        );
        sb.set_commit(commit);
        sb.set_nominate(initiator_nominates);
        sb.set_nomination_secret(nomination_secret);
        sb.set_peer_predicted(initiator_predicted);
        sb.set_peer_birthday(initiator_birthday);
        sb.set_peer_reachable(initiator_reachable, initiator_reverses);
        deliver(&accept, &mut sa, 3);
        let mut at_b = b.probed(2, &mut sb, 4);
        let at_a = deliver(&at_b, &mut sa, 5);
        at_b.extend(deliver(&at_a, &mut sb, 6));
        [at_a, at_b]
    }

    /// Strategy S14 (leviculum#121): a silent facilitator takes away only what
    /// needs a reflexive address. Both ends punch, or neither does and both
    /// know at once; and without an IPv4 address each can name, they punch
    /// nothing but IPv6 and a port a router opened. Every pair of ends.
    #[test]
    fn a_silent_facilitator_leaves_ipv6_and_opened_ports() {
        for (a, b) in Has::all().flat_map(|a| Has::all().map(move |b| (a, b))) {
            let steps = between(a, b);
            let punches = steps.each_ref().map(|all| {
                all.iter().find_map(|s| match s {
                    Step::Punch {
                        peer,
                        alternates,
                        predicted,
                        spray,
                        escalated_window,
                        ..
                    } => {
                        let mut targets = alloc::vec![*peer];
                        targets.extend(alternates);
                        Some((targets, predicted.len(), *spray, *escalated_window))
                    }
                    _ => None,
                })
            });
            let failed = steps
                .each_ref()
                .map(|all| all.iter().any(|s| matches!(s, Step::Failed(_))));
            let what = alloc::format!("{a:?} {b:?}: {steps:?}");
            // An end with neither an answer nor IPv6 has nothing to offer.
            let offers = [a, b].map(|h| h.answered || h.v6);
            let named = [a, b].map(|h| h.answered || h.mapped);
            let ends = offers[0] && offers[1];
            let mapped = a.mapped || b.mapped;
            let path = ends && ((a.v6 && b.v6) || mapped || (a.answered && b.answered));
            assert!(failed[0] == !path, "{what}");
            assert!(failed[1] == (!path && offers[0]), "{what}");
            if !path {
                assert_eq!(punches, [None, None], "{what}");
                continue;
            }
            let [Some(pa), Some(pb)] = punches else {
                panic!("{what}");
            };
            assert_eq!(pa.3, pb.3, "one window: {what}");
            let hard = (a.hard && a.answered) || (b.hard && b.answered);
            assert_eq!(pa.3, hard, "as the flags went over: {what}");
            if named == [true; 2] {
                continue;
            }
            for ((targets, predicted, spray, _), own, peer, n) in [(pa, a, b, 2), (pb, b, a, 1)] {
                let (v4, v6, port) = Has::addrs(n);
                let mut expect = Vec::new();
                expect.extend((own.v6 && peer.v6).then_some(v6));
                expect.extend(peer.mapped.then_some(port));
                if expect.is_empty() {
                    // Nothing to punch, but the peer dials the opened port.
                    assert!(own.mapped, "{what}");
                    expect.push(if peer.answered { v4 } else { v6 });
                }
                assert_eq!(targets, expect, "{what}");
                assert_eq!((predicted, spray), (0, false), "{what}");
            }
        }
    }

    /// A responder from before leviculum#121 punches toward an address of a
    /// family this end does not have, and tells it so. This end says at once
    /// that it is for nothing, in place of leaving it to its window.
    #[test]
    fn an_older_responder_hears_that_no_pair_can_meet() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.probed(a_pub(), 1);
        assert!(a.signal(&Signal::Accept { session: ID }, 2).is_empty());
        let ready = Signal::Ready {
            session: ID,
            responder_public: "[2001:4860::2]:5000".parse().unwrap(),
            responder_local: Vec::new(),
            commit: true,
            responder_predicted: Vec::new(),
            responder_birthday: false,
            responder_nominated: true,
            responder_holds_secret: true,
            responder_reachable: None,
            responder_reverses: false,
        };
        let reject = Signal::Reject {
            session: ID,
            reason: REJECT_PROBE_FAILED,
        };
        assert_eq!(
            a.signal(&ready, 3),
            [Step::Send(reject), Step::Failed(Failure::ProbeFailed)]
        );
    }

    // +ciris (gap 1): punch port mapping and connection reversal.

    fn mapped_a() -> SocketAddr {
        "198.51.100.1:41000".parse().unwrap()
    }

    fn punch_of(steps: &[Step]) -> (Vec<SocketAddr>, Option<SocketAddr>, Reversal) {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Punch {
                    alternates,
                    peer_reachable,
                    reversal,
                    ..
                } => Some((alternates.clone(), *peer_reachable, *reversal)),
                _ => None,
            })
            .expect("a Punch")
    }

    /// One end's punch: alternates, the peer's reachable address, reversal.
    type PunchOf = (Vec<SocketAddr>, Option<SocketAddr>, Reversal);

    /// Both ends run a full exchange; `a_reach` / `b_reach` are what each
    /// one's driver found. Returns (A's punch, B's punch).
    fn exchange(a_reach: Option<SocketAddr>, b_reach: Option<SocketAddr>) -> (PunchOf, PunchOf) {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.set_own_reachable(a_reach);
        let req = a.probed(a_pub(), 10);
        let Signal::Request {
            initiator_reachable,
            initiator_reverses,
            initiator_public,
            initiator_local,
            ..
        } = request_from(&req).clone()
        else {
            unreachable!()
        };
        assert_eq!(initiator_reachable, a_reach);
        assert!(
            initiator_reverses,
            "this build always says it understands reversal"
        );
        let (mut b, accept) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            initiator_local,
            ProbeProtocol::Rnsp,
            20,
        );
        b.set_peer_reachable(initiator_reachable, initiator_reverses);
        b.set_own_reachable(b_reach);
        deliver(&accept, &mut a, 30);
        let b_steps = b.probed(b_pub(), 40);
        let a_steps = deliver(&b_steps, &mut a, 50);
        (punch_of(&a_steps), punch_of(&b_steps))
    }

    #[test]
    fn reversal_follows_who_is_reachable() {
        use Reversal::*;
        // (own reachable, peer reachable) -> (initiator, responder)
        assert_eq!(Reversal::decide(Role::Initiator, true, false, true), Listen);
        assert_eq!(Reversal::decide(Role::Responder, false, true, true), Dial);
        assert_eq!(Reversal::decide(Role::Initiator, false, true, true), Dial);
        assert_eq!(Reversal::decide(Role::Responder, true, false, true), Listen);
        // Both reachable: the initiator (controlling) dials.
        assert_eq!(Reversal::decide(Role::Initiator, true, true, true), Dial);
        assert_eq!(Reversal::decide(Role::Responder, true, true, true), Listen);
        // Neither, or a peer without "w": plain.
        assert_eq!(Reversal::decide(Role::Initiator, false, false, true), None);
        assert_eq!(Reversal::decide(Role::Initiator, true, false, false), None);
        assert_eq!(Reversal::decide(Role::Responder, false, true, false), None);
    }

    #[test]
    fn a_mapped_initiator_listens_and_the_responder_dials_its_mapping_first() {
        let ((_, a_peer_reach, a_rev), (b_alts, b_peer_reach, b_rev)) =
            exchange(Some(mapped_a()), None);
        assert_eq!((a_rev, b_rev), (Reversal::Listen, Reversal::Dial));
        assert_eq!(a_peer_reach, None);
        assert_eq!(b_peer_reach, Some(mapped_a()));
        assert_eq!(
            b_alts.first(),
            Some(&mapped_a()),
            "the mapping is punched first"
        );
    }

    #[test]
    fn a_mapped_responder_listens_and_the_initiator_dials() {
        let mapped_b: SocketAddr = "192.0.2.9:42000".parse().unwrap();
        let ((a_alts, a_peer_reach, a_rev), (_, _, b_rev)) = exchange(None, Some(mapped_b));
        assert_eq!((a_rev, b_rev), (Reversal::Dial, Reversal::Listen));
        assert_eq!(a_peer_reach, Some(mapped_b));
        assert_eq!(a_alts.first(), Some(&mapped_b));
    }

    #[test]
    fn both_mapped_the_initiator_dials_and_both_punch_the_mappings() {
        let mapped_b: SocketAddr = "192.0.2.9:42000".parse().unwrap();
        let ((a_alts, _, a_rev), (b_alts, _, b_rev)) = exchange(Some(mapped_a()), Some(mapped_b));
        assert_eq!((a_rev, b_rev), (Reversal::Dial, Reversal::Listen));
        assert_eq!(a_alts.first(), Some(&mapped_b));
        assert_eq!(b_alts.first(), Some(&mapped_a()));
    }

    #[test]
    fn nobody_mapped_is_the_old_punch() {
        let ((a_alts, a_reach, a_rev), (b_alts, b_reach, b_rev)) = exchange(None, None);
        assert_eq!((a_rev, b_rev), (Reversal::None, Reversal::None));
        assert_eq!((a_reach, b_reach), (None, None));
        assert!(a_alts.is_empty() && b_alts.is_empty());
    }

    #[test]
    fn a_reachable_address_equal_to_the_public_one_is_not_punched_twice() {
        // No NAT, or an EIM router that kept the port: "e" is the public
        // address itself.
        let ((_, _, _), (b_alts, b_reach, b_rev)) = exchange(Some(a_pub()), None);
        assert_eq!(b_reach, Some(a_pub()));
        assert_eq!(b_rev, Reversal::Dial);
        assert!(!b_alts.contains(&a_pub()));
    }

    #[test]
    fn a_peer_without_w_gets_no_reversal_but_its_mapping_is_still_punched() {
        // An initiator from an older build: no "e", no "w". The responder,
        // mapped, must not hold back: the old peer punches only its public
        // address.
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        b.set_peer_reachable(None, false);
        b.set_own_reachable(Some("192.0.2.9:42000".parse().unwrap()));
        let steps = b.probed(b_pub(), 5);
        let (_, _, rev) = punch_of(&steps);
        assert_eq!(rev, Reversal::None);
        // Its READY still carries "m" (an old peer skips it).
        let ready = steps
            .iter()
            .find_map(|s| match s {
                Step::Send(Signal::Ready {
                    responder_reachable,
                    ..
                }) => Some(*responder_reachable),
                _ => None,
            })
            .unwrap();
        assert!(ready.is_some());
    }
}
