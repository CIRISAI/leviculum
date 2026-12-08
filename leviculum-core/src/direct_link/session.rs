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
    ProbeProtocol, SessionId, Signal, REJECT_GLARE, REJECT_PUNCH_FAILED, REJECT_UNSUPPORTED,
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
    /// The facilitator did not answer this node's probe.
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

/// +ciris (leviculum#121, S14) — `addr` is a global IPv6 candidate with a
/// port: one a peer elsewhere can punch with no reflexive address at all.
fn is_global_v6_candidate(addr: &SocketAddr) -> bool {
    match addr.ip() {
        core::net::IpAddr::V6(ip) => is_global_v6(&ip) && addr.port() != 0,
        core::net::IpAddr::V4(_) => false,
    }
}

/// +ciris (leviculum#121, R2) — the punch targets of a session that has no
/// reflexive address: the peer's global IPv6 candidates only, its
/// advertised address first when that is one. `None` when the peer has
/// none, so there is nothing to punch without the facilitator.
fn v6_only_targets(
    peer_public: SocketAddr,
    peer_local: &[SocketAddr],
) -> Option<(SocketAddr, Vec<SocketAddr>)> {
    let mut all: Vec<SocketAddr> = Vec::new();
    for a in core::iter::once(&peer_public).chain(peer_local) {
        if is_global_v6_candidate(a) && !all.contains(a) {
            all.push(*a);
        }
    }
    if all.is_empty() {
        return None;
    }
    let peer = all.remove(0);
    Some((peer, all))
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
    /// +ciris (leviculum#121, S14): the facilitator did not answer this
    /// node, which goes on with its global IPv6 host candidate as its
    /// address. Only the peer's global IPv6 candidates are punched (R2):
    /// every row that needs a reflexive address drops out.
    v6_only: bool,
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
            commit: true,
            peer_committed: false,
            host_payload: None,
            peer_predicted: Vec::new(),
            peer_birthday: false,
            own_birthday: false,
            own_predicted: false,
            nominate: true,
            nomination_secret: None,
            v6_only: false,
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
            // Agreed only if the REQUEST offered it: see `set_commit`.
            commit: false,
            peer_committed: false,
            host_payload: None,
            peer_predicted: Vec::new(),
            peer_birthday: false,
            own_birthday: false,
            own_predicted: false,
            // Agreed only if the REQUEST offered it: see `set_nominate`.
            nominate: false,
            nomination_secret: None,
            v6_only: false,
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
        match self.role {
            Role::Initiator => {
                self.enter(Phase::Proposing, now_ms);
                self.own_public = Some(public);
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
                })]
            }
            Role::Responder => {
                // Constructed with the initiator's address, so it is there.
                let Some(peer) = self.peer_public else {
                    return alloc::vec![Step::Failed(Failure::Timeout)];
                };
                let (peer, alternates, knock) = if self.v6_only {
                    // `probe_silent` checked the peer has one.
                    let Some((peer, alternates)) = v6_only_targets(peer, &self.peer_local) else {
                        return self.probe_failed();
                    };
                    (peer, alternates, Vec::new())
                } else {
                    let alternates = same_nat_alternates(public, peer, &self.peer_local);
                    let knock = predicted_targets(&alternates, peer, &self.peer_predicted);
                    (peer, alternates, knock)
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
                    }),
                    Step::Punch {
                        peer,
                        alternates,
                        predicted: knock,
                        spray: self.peer_birthday && !self.v6_only,
                        escalated_window: self.escalated_window(),
                        nomination: self.nomination(),
                    },
                ]
            }
        }
    }

    /// +ciris (leviculum#121, S14) — the probe got no answer, and this
    /// node's host candidates are `local`. A silent facilitator removes
    /// only the rows that need a reflexive address. With a global IPv6 host
    /// candidate the session goes on, using that address as this node's
    /// own, and punches the peer's global IPv6 candidates only (R2). A
    /// responder whose peer offered none fails, as does a node with none.
    /// Either way it ends as [`Self::probe_failed`] does.
    ///
    /// Only global IPv6 candidates are sent on. With no reflexive address
    /// this node cannot tell whether it shares the peer's NAT, so its IPv4
    /// host addresses would serve no row. The flags that set the punch
    /// window are kept as exchanged, so both ends still get the same window.
    pub fn probe_silent(&mut self, local: Vec<SocketAddr>, now_ms: u64) -> Vec<Step> {
        if self.phase != Phase::Discovering {
            return Vec::new();
        }
        let mut own: Vec<SocketAddr> = Vec::new();
        for a in local.iter().filter(|a| is_global_v6_candidate(a)) {
            if !own.contains(a) {
                own.push(*a);
            }
        }
        let peer_has_v6 = match (self.role, self.peer_public) {
            (Role::Initiator, _) => true,
            (Role::Responder, Some(peer)) => v6_only_targets(peer, &self.peer_local).is_some(),
            (Role::Responder, None) => false,
        };
        if own.is_empty() || !peer_has_v6 {
            return self.probe_failed();
        }
        let public = own.remove(0);
        self.v6_only = true;
        // No reflexive mapping, so nothing to spray toward or predict.
        self.own_birthday = false;
        self.probed_with_candidates(public, own, Vec::new(), now_ms)
    }

    /// +ciris (leviculum#121): the session went on over IPv6 alone after a
    /// silent facilitator.
    pub fn v6_only(&self) -> bool {
        self.v6_only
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
                reason: REJECT_UNSUPPORTED,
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
                // Kept as exchanged even when v6-only: the punch window is
                // derived from them on both ends.
                self.peer_predicted = responder_predicted.clone();
                self.peer_predicted
                    .truncate(super::wire::MAX_PREDICTED_PORTS);
                self.peer_birthday = *responder_birthday;
                let (peer, alternates, predicted) = if self.v6_only {
                    // +ciris (leviculum#121, R2): no reflexive address here,
                    // so only the responder's global IPv6 candidates.
                    let Some((peer, alternates)) =
                        v6_only_targets(*responder_public, responder_local)
                    else {
                        return alloc::vec![
                            Step::Send(Signal::Reject {
                                session: self.id,
                                reason: REJECT_UNSUPPORTED,
                            }),
                            Step::Failed(Failure::ProbeFailed),
                        ];
                    };
                    (peer, alternates, Vec::new())
                } else {
                    let alternates = match self.own_public {
                        Some(own) => same_nat_alternates(own, *responder_public, responder_local),
                        None => Vec::new(),
                    };
                    let predicted =
                        predicted_targets(&alternates, *responder_public, &self.peer_predicted);
                    (*responder_public, alternates, predicted)
                };
                self.enter(Phase::Punching, now_ms);
                alloc::vec![Step::Punch {
                    peer,
                    alternates,
                    predicted,
                    spray: self.peer_birthday && !self.v6_only,
                    escalated_window: self.escalated_window(),
                    nomination: self.nomination(),
                }]
            }
            // +ciris (leviculum#89): the peer's half of the two-sided commit.
            (_, Phase::Punching, Signal::Complete { .. }) if self.commit => {
                self.peer_committed = true;
                Vec::new()
            }
            (_, Phase::Committing, Signal::Complete { .. }) => {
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

    /// The driver's verdict on the punch.
    pub fn punched(&mut self, succeeded: bool, now_ms: u64) -> Vec<Step> {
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
            let complete = Step::Send(Signal::Complete { session: self.id });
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
                    reason: REJECT_UNSUPPORTED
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
        };
        assert!(a.signal(&ready, 2).is_empty());
        assert_eq!(a.phase(), Phase::Proposing);
        // A responder takes no signal at all after the REQUEST.
        let (mut b, _) =
            Session::respond(ID, TOKEN, t(), a_pub(), Vec::new(), ProbeProtocol::Rnsp, 0);
        let busy = Signal::Reject {
            session: ID,
            reason: REJECT_BUSY,
        };
        assert!(b.signal(&busy, 1).is_empty());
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

    // +ciris (leviculum#121, S14 and R2): a silent facilitator ends only
    // the rows that need a reflexive address.

    fn a_v6() -> SocketAddr {
        "[2001:db8:a::1]:5000".parse().unwrap()
    }
    fn b_v6() -> SocketAddr {
        "[2001:db8:b::1]:6000".parse().unwrap()
    }
    fn b_v6_other() -> SocketAddr {
        "[2001:db8:b:1::1]:6000".parse().unwrap()
    }
    fn a_lan() -> SocketAddr {
        "192.0.2.50:5000".parse().unwrap()
    }

    fn the_punch(steps: &[Step]) -> (SocketAddr, Vec<SocketAddr>, Vec<SocketAddr>, bool, bool) {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Punch {
                    peer,
                    alternates,
                    predicted,
                    spray,
                    escalated_window,
                    ..
                } => Some((
                    *peer,
                    alternates.clone(),
                    predicted.clone(),
                    *spray,
                    *escalated_window,
                )),
                _ => None,
            })
            .expect("a punch")
    }

    fn request_of(steps: &[Step]) -> Signal {
        steps
            .iter()
            .find_map(|s| match s {
                Step::Send(sig @ Signal::Request { .. }) => Some(sig.clone()),
                _ => None,
            })
            .expect("a REQUEST")
    }

    /// The model's `fac-silent-a-v6` row, from both sides at once: neither
    /// facilitator answers and both ends have global IPv6. The session goes
    /// on, each end offering its v6 host address, and both punch v6 only.
    #[test]
    fn both_facilitators_silent_with_global_v6_punch_over_v6() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let a_steps = a.probe_silent(alloc::vec![a_lan(), a_v6()], 1);
        assert!(a.v6_only());
        assert_eq!(a.phase(), Phase::Proposing);
        let Signal::Request {
            initiator_public,
            initiator_local,
            initiator_predicted,
            initiator_birthday,
            ..
        } = request_of(&a_steps)
        else {
            unreachable!()
        };
        assert_eq!(
            initiator_public,
            a_v6(),
            "the v6 host address, not a reflexive one"
        );
        assert!(
            initiator_local.is_empty(),
            "no v4 host address without a reflexive one"
        );
        assert!(initiator_predicted.is_empty() && !initiator_birthday);

        let (mut b, _) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            initiator_local,
            ProbeProtocol::Rnsp,
            2,
        );
        let b_steps = b.probe_silent(alloc::vec![b_v6(), b_v6_other()], 3);
        assert!(b.v6_only());
        assert_eq!(b.phase(), Phase::Punching);
        assert_eq!(
            the_punch(&b_steps),
            (a_v6(), Vec::new(), Vec::new(), false, false)
        );

        deliver(&[Step::Send(Signal::Accept { session: ID })], &mut a, 4);
        let a_punch = deliver(&b_steps, &mut a, 5);
        assert_eq!(a.phase(), Phase::Punching);
        assert_eq!(
            the_punch(&a_punch),
            (b_v6(), alloc::vec![b_v6_other()], Vec::new(), false, false)
        );

        // And it completes as any punch does.
        let a_done = a.punched(true, 6);
        let b_done = b.punched(true, 6);
        deliver(&a_done, &mut b, 7);
        deliver(&b_done, &mut a, 7);
        assert_eq!((a.phase(), b.phase()), (Phase::Connected, Phase::Connected));
    }

    /// Without a global IPv6 address of its own, a silent facilitator still
    /// ends the session exactly as before.
    #[test]
    fn a_silent_facilitator_without_own_v6_fails_as_before() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        let link_local: SocketAddr = "[fe80::1]:5000".parse().unwrap();
        assert_eq!(
            a.probe_silent(alloc::vec![a_lan(), link_local], 1),
            [Step::Failed(Failure::ProbeFailed)]
        );
        assert!(!a.v6_only());

        let (mut b, _) = Session::respond(
            ID,
            TOKEN,
            t(),
            a_pub(),
            alloc::vec![a_v6()],
            ProbeProtocol::Rnsp,
            0,
        );
        assert_eq!(
            b.probe_silent(Vec::new(), 1),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_UNSUPPORTED
                }),
                Step::Failed(Failure::ProbeFailed)
            ]
        );
    }

    /// A responder whose facilitator is silent goes on only when the
    /// initiator offered global IPv6 too; else it rejects as before.
    #[test]
    fn a_silent_responder_needs_the_initiators_v6() {
        let (mut b, _) = Session::respond(
            ID,
            TOKEN,
            t(),
            a_pub(),
            alloc::vec![a_lan()],
            ProbeProtocol::Rnsp,
            0,
        );
        assert_eq!(
            b.probe_silent(alloc::vec![b_v6()], 1),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_UNSUPPORTED
                }),
                Step::Failed(Failure::ProbeFailed)
            ]
        );

        // The initiator's probe answered (a v4 reflexive address) and it
        // sent its v6 host address: the silent responder punches that only.
        let (mut b, _) = Session::respond(
            ID,
            TOKEN,
            t(),
            a_pub(),
            alloc::vec![a_lan(), a_v6()],
            ProbeProtocol::Rnsp,
            0,
        );
        b.set_peer_birthday(true);
        b.set_peer_predicted(alloc::vec![5001, 5002]);
        let steps = b.probe_silent(alloc::vec![b_v6()], 1);
        let (peer, alternates, predicted, spray, _) = the_punch(&steps);
        assert_eq!(
            (peer, alternates, predicted, spray),
            (a_v6(), Vec::new(), Vec::new(), false)
        );
        let ready = steps
            .iter()
            .find_map(|s| match s {
                Step::Send(Signal::Ready {
                    responder_public, ..
                }) => Some(*responder_public),
                _ => None,
            })
            .unwrap();
        assert_eq!(ready, b_v6());
    }

    /// The initiator went on over v6; a responder that answers with no
    /// global IPv6 leaves nothing to punch: the initiator rejects rather
    /// than punch a reflexive v4 address it never paired with one of its own.
    #[test]
    fn a_v6_only_initiator_rejects_a_responder_without_v6() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.probe_silent(alloc::vec![a_v6()], 1);
        a.signal(&Signal::Accept { session: ID }, 2);
        let ready = Signal::Ready {
            session: ID,
            responder_public: b_pub(),
            responder_local: alloc::vec!["192.0.2.60:6000".parse().unwrap()],
            commit: true,
            responder_predicted: alloc::vec![6001],
            responder_birthday: true,
            responder_nominated: false,
            responder_holds_secret: false,
        };
        assert_eq!(
            a.signal(&ready, 3),
            [
                Step::Send(Signal::Reject {
                    session: ID,
                    reason: REJECT_UNSUPPORTED
                }),
                Step::Failed(Failure::ProbeFailed)
            ]
        );
    }

    /// The v6-only initiator against a responder whose probe answered and
    /// which asked for spray and predicted ports: only the responder's v6
    /// candidate is punched, nothing is sprayed or knocked, and the punch
    /// window still matches the responder's (both derive it from the same
    /// exchanged flags).
    #[test]
    fn a_v6_only_initiator_drops_the_reflexive_rows_and_keeps_the_window() {
        let (mut a, _) = Session::initiate(ID, TOKEN, t(), ProbeProtocol::Rnsp, 0);
        a.set_nomination_secret(Some(super::super::wire::NominationSecret(
            [7; super::super::wire::NOMINATION_SECRET_LEN],
        )));
        let request = request_of(&a.probe_silent(alloc::vec![a_v6()], 1));
        let Signal::Request {
            initiator_public,
            initiator_local,
            nomination_secret,
            ..
        } = request
        else {
            unreachable!()
        };
        let (mut b, _) = Session::respond(
            ID,
            TOKEN,
            t(),
            initiator_public,
            initiator_local,
            ProbeProtocol::Rnsp,
            2,
        );
        b.set_commit(true);
        b.set_nominate(true);
        b.set_nomination_secret(nomination_secret);
        b.set_own_birthday(true);
        let b_steps =
            b.probed_with_candidates(b_pub(), alloc::vec![b_v6()], alloc::vec![6001, 6002], 3);
        let (b_peer, _, b_knock, b_spray, b_window) = the_punch(&b_steps);
        assert_eq!((b_peer, b_knock, b_spray), (a_v6(), Vec::new(), false));

        deliver(&[Step::Send(Signal::Accept { session: ID })], &mut a, 4);
        let a_steps = deliver(&b_steps, &mut a, 5);
        let (a_peer, a_alt, a_knock, a_spray, a_window) = the_punch(&a_steps);
        assert_eq!(
            a_peer,
            b_v6(),
            "the responder's v6 host address, not its v4 reflexive one"
        );
        assert!(a_alt.is_empty() && a_knock.is_empty() && !a_spray);
        assert!(b_window, "the responder advertised predicted ports");
        assert_eq!(a_window, b_window, "both ends get the same punch window");
    }
}
