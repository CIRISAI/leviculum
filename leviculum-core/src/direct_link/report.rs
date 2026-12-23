//! What a direct-link probe found and what a punch cost (+ciris), for the
//! host: carried by `NodeEvent::DirectLinkProbed`,
//! `NodeEvent::DirectLinkEstablished` and `NodeEvent::DirectLinkFailed`.
//! Classes and counts only: no address and no port is ever in them.

/// This NAT's mapping, from the session socket's own mappings toward two
/// observers. A NAT that gives each socket a random port but keeps one
/// mapping per socket (an endpoint-independent CGNAT) differs only between
/// sockets, so only the same socket toward two destinations can tell it
/// from one that maps per destination.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NatClass {
    /// The first observer saw the socket's own address.
    NoNat,
    /// Both observers saw the same mapping.
    EndpointIndependent,
    /// The two observers saw different mappings.
    EndpointDependent,
    /// Not decidable: no second observer answered (or none is
    /// configured), or the facilitator itself did not answer.
    Unknown,
}

impl NatClass {
    /// Stable lowercase name, as the diagnostic line logs it.
    pub const fn as_str(self) -> &'static str {
        match self {
            NatClass::NoNat => "no_nat",
            NatClass::EndpointIndependent => "endpoint_independent",
            NatClass::EndpointDependent => "endpoint_dependent",
            NatClass::Unknown => "unknown",
        }
    }
}

/// +ciris (gap 5): this NAT's filtering, from the facilitator's change
/// request (RFC 5780 4.4, RFC 4787 5): whether an answer sent from another
/// port, and from another IP, of the facilitator reached the session socket,
/// which had sent only to the facilitator's own address and port. Evidence
/// for the strategy planner; the shipped punch acts on it where it shows this
/// side can be dialled by anyone (connection reversal, R3b).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum NatFiltering {
    /// An answer from another IP got in: endpoint-independent filtering.
    EndpointIndependent,
    /// An answer from another port of the same IP got in, one from another
    /// IP did not: address-dependent filtering.
    AddressDependent,
    /// An answer from another port got in; the facilitator has no second IP
    /// to test the address with: endpoint-independent or address-dependent.
    AtMostAddressDependent,
    /// No answer from another port got in: address-and-port-dependent.
    AddressAndPortDependent,
    /// Not tested: the facilitator does not answer change requests (or is
    /// probed by STUN), the confirmation was lost, or the probe was late.
    Unknown,
}

impl NatFiltering {
    /// The word logged.
    pub const fn as_str(self) -> &'static str {
        match self {
            NatFiltering::EndpointIndependent => "endpoint_independent",
            NatFiltering::AddressDependent => "address_dependent",
            NatFiltering::AtMostAddressDependent => "at_most_address_dependent",
            NatFiltering::AddressAndPortDependent => "address_and_port_dependent",
            NatFiltering::Unknown => "unknown",
        }
    }
}

/// On what evidence this node holds its NAT to be a random
/// endpoint-dependent one (Eric's ruling on review item 6).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum EdmEvidence {
    /// The session socket's mapping moved between two observers. (Two ports
    /// on one IP detect a port-dependent mapping, not an address-only one.)
    TwoObserver,
    /// No observer could tell; our own allocation probes look random. The
    /// birthday phase then opens only once the punch has been silent past
    /// ESCALATE_AFTER, the rest of the evidence.
    FallbackSilenceRandom,
    /// Nothing says the NAT is random.
    None,
}

impl EdmEvidence {
    /// The word logged.
    pub const fn as_str(self) -> &'static str {
        match self {
            EdmEvidence::TwoObserver => "two_observer",
            EdmEvidence::FallbackSilenceRandom => "fallback_silence_random",
            EdmEvidence::None => "none",
        }
    }
}

/// What this side's punch sent beyond its plain punches: all zero when no
/// punch ran on this side (an upgrade that failed before punching).
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Hash)]
pub struct PunchCounts {
    /// Knocks sent: to the peer's predicted ports and the spray's random
    /// ports.
    pub knocks: u32,
    /// Random ports sprayed on the peer's IP (each one knock).
    pub sprayed_ports: u32,
    /// Birthday sockets this side opened toward the peer (its own NAT is the
    /// random one).
    pub birthday_sockets: u32,
    /// +ciris (punch port mapping): this side was the reversal listener and
    /// heard the peer's dial inside its hold: the reversal itself worked.
    pub reversal_heard_in_hold: bool,
    /// +ciris (punch port mapping): the path settled on the peer's
    /// reachable address (its router mapping, or no NAT).
    pub path_on_reachable: bool,
}

/// What a probe found, as the driver hands it to
/// `NodeCore::direct_link_probed_found`.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ProbeFindings {
    /// The NAT's mapping.
    pub mapping: NatClass,
    /// On what evidence the NAT is held random.
    pub evidence: EdmEvidence,
    /// A second observer answered the probe.
    pub second_observer_answered: bool,
    /// +ciris (gap 5): an observer at another IP than the facilitator's
    /// answered. Without one an equal mapping (`EndpointIndependent`) rules
    /// out only a port-dependent mapping, not an address-dependent one, and
    /// the node keeps its own-evidence fallback.
    pub distinct_ip_observer: bool,
    /// +ciris (gap 5): the observers saw the mapping on another public IP
    /// than the facilitator did (arbitrary pooling, RFC 4787 4.1).
    pub pooled: bool,
    /// +ciris (gap 5): the NAT's filtering.
    pub filtering: NatFiltering,
}
