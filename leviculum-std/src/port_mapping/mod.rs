//! +ciris (gap 1, on leviculum#101's clients): router port mapping for the
//! direct-link punch.
//!
//! With punch port mapping on, each direct-link session asks the home router
//! to forward a port to its session socket (PCP, RFC 6887; then NAT-PMP, RFC
//! 6886; then UPnP-IGD), while the socket probes the facilitator. A mapping
//! that lands in time is told to the peer as the session's reachable address
//! (`"m"` in REQUEST and READY): the peer punches it beside the reflexive
//! address, and the two ends use connection reversal (RFC 5128 section 3.2,
//! [`leviculum_core::direct_link::Reversal`]). A router that maps turns an
//! endpoint-dependent (or strictly filtering) NAT into an open one for that
//! socket, which is STRATEGY.md rows R5 and R3b, and the largest class in
//! the 2026 field data (GAP_REVIEW G1).
//!
//! The mapping lives as long as the socket: renewed at half-life while the
//! punch, and then the direct interface, use it; deleted when the session
//! fails or the interface closes, and on a clean stop. A crash's leftovers
//! (UPnP mappings, which some routers grant only permanently) are deleted
//! the next time this node finds the gateway, by their description tag.
//!
//! Off by default (`[reticulum] punch_port_mapping = yes`, or
//! [`crate::direct_link::DirectLinkSettings::punch_port_mapping`]): it opens
//! a port on the user's router, which the host must ask for. Off, nothing
//! here runs, and no request reaches the router.
//!
//! Privacy (CC 5.4.6): the external address goes only to the peer the punch
//! is for, inside the encrypted link, as the reflexive address already does.
//! Nothing learned is persisted: the address lives in memory for the
//! session. No log line at info or above carries an address; the counters
//! ([`PunchPortMapStats`]) carry classes and counts only.
//!
//! On the 0.35 line #101 also maps the listeners and the facilitator port;
//! that half is not carried here.

#[cfg(feature = "port-mapping")]
pub(crate) mod clients;
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub(crate) mod engine;
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub mod netinfo;
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub(crate) mod session;
#[cfg(all(test, feature = "port-mapping"))]
mod tests;

/// The transport protocol of a mapped port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingProtocol {
    /// TCP.
    Tcp,
    /// UDP (the direct-link session socket).
    Udp,
}

impl MappingProtocol {
    /// `"tcp"` or `"udp"`.
    pub fn as_str(self) -> &'static str {
        match self {
            MappingProtocol::Tcp => "tcp",
            MappingProtocol::Udp => "udp",
        }
    }
}

/// How a mapping is requested from the router.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingMethod {
    /// Port Control Protocol (RFC 6887), UDP 5351 on the gateway.
    Pcp,
    /// NAT Port Mapping Protocol (RFC 6886), PCP's IPv4-only predecessor.
    NatPmp,
    /// UPnP Internet Gateway Device (WANIPConnection v2 or v1, or
    /// WANPPPConnection), found by SSDP and driven over SOAP.
    UpnpIgd,
}

impl MappingMethod {
    /// `"pcp"`, `"nat-pmp"` or `"upnp-igd"`.
    pub fn as_str(self) -> &'static str {
        match self {
            MappingMethod::Pcp => "pcp",
            MappingMethod::NatPmp => "nat-pmp",
            MappingMethod::UpnpIgd => "upnp-igd",
        }
    }

    /// Every method, in the order they are tried.
    pub const ALL: [MappingMethod; 3] = [
        MappingMethod::Pcp,
        MappingMethod::NatPmp,
        MappingMethod::UpnpIgd,
    ];
}

/// Why a mapping failed, for a host to act on without parsing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FailReason {
    /// The gateway declined: not authorized, mapping disabled on the
    /// router, out of resources.
    Refused,
    /// The external port is taken (UPnP 718), and asking the router to
    /// choose one did not help.
    PortTaken,
    /// The gateway did not answer.
    Timeout,
    /// The gateway does not speak PCP, NAT-PMP or UPnP-IGD, or not the
    /// operation asked for.
    Unsupported,
    /// A malformed or unexpected response.
    Protocol,
    /// Anything else (a changed gateway, a network failure at the router).
    Other,
}

/// The counters of punch port mapping, as
/// [`crate::driver::ReticulumNode::punch_port_mapping_stats`] reports them.
/// Monotonic since the node was built, except `enabled` and `held`. Counts
/// and classes only: no address.
///
/// `#[non_exhaustive]`: later counters are not a break.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
#[non_exhaustive]
pub struct PunchPortMapStats {
    /// The switch is on for this run.
    pub enabled: bool,
    /// Session sockets this node asked its router to map.
    pub attempts: u64,
    /// Mappings granted over PCP.
    pub mapped_pcp: u64,
    /// Mappings granted over NAT-PMP.
    pub mapped_nat_pmp: u64,
    /// Mappings granted over UPnP-IGD.
    pub mapped_upnp: u64,
    /// No gateway answered any method (none found, or every one silent).
    pub no_gateway: u64,
    /// A gateway answered and refused (every method that answered).
    pub refused: u64,
    /// The router's own external address is private or carrier-grade:
    /// another NAT upstream, so the mapping was deleted again unused.
    pub cgnat: u64,
    /// The answer came after the session had to send its REQUEST or READY;
    /// the session went on without it.
    pub late: u64,
    /// Leases renewed.
    pub renewed: u64,
    /// Held mappings lost: a renewal failed past the lease, or the network
    /// changed under it.
    pub lost: u64,
    /// Mappings deleted from the router (session end, interface close,
    /// stop).
    pub removed: u64,
    /// Deletes that failed (the lease lapses on its own; a permanent UPnP
    /// one is reclaimed at the next start).
    pub remove_failed: u64,
    /// A crash's leftover UPnP mappings deleted when the gateway was found.
    pub reclaimed_stale: u64,
    /// Mappings held right now (a gauge).
    pub held: u64,
    /// REQUESTs and READYs that carried this node's reachable address
    /// (`"m"`): a mapping, or no NAT.
    pub advertised: u64,
    /// Punches toward a peer that sent its reachable address.
    pub peer_reachable: u64,
    /// Punches that dialled a reachable peer (reversal, this side dials).
    pub reversal_dial: u64,
    /// Punches that listened first (reversal, this side is reachable).
    pub reversal_listen: u64,
    /// Punches whose path settled on the peer's reachable address.
    pub path_on_reachable: u64,
    /// Punches that listened first and were heard within the hold: the
    /// reversal itself worked.
    pub reversal_heard_in_hold: u64,
}

/// The tag that marks this node's UPnP mappings in the router's table: the
/// first 12 hex characters of SHA-256(`"leviculum-portmap/v1"` || the
/// transport identity hash). Stable across runs, so a restart finds what a
/// crash left; not the identity or a destination hash, which the router's
/// LAN-readable table must not show. The same tag #101 uses on 0.35.
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub(crate) fn upnp_tag(identity_hash: &[u8]) -> String {
    use sha2::{Digest, Sha256};
    let mut h = Sha256::new();
    h.update(b"leviculum-portmap/v1");
    h.update(identity_hash);
    h.finalize()[..6]
        .iter()
        .map(|b| format!("{b:02x}"))
        .collect()
}
