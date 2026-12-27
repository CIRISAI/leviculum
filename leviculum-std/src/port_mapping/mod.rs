//! +ciris (leviculum#101): router port mapping, so a home node behind an
//! ordinary router can be reached directly.
//!
//! A node with port mapping on asks its router to forward each of its
//! listening ports to it: the TCP server and WebSocket server listeners, and
//! the direct-link facilitator's UDP port when it runs one. It tries PCP
//! (RFC 6887) first, then NAT-PMP (RFC 6886), then UPnP-IGD (v2 or v1,
//! whichever the router offers), renews each mapping before its lease runs
//! out, and deletes them on a clean stop.
//!
//! It is on by default (the ruling on #101), and runs in the background:
//! `start` never waits for a gateway. Opening a port on someone's router is
//! still a decision the operator can see and undo: `[reticulum]
//! port_mapping = no` or [`ReticulumNodeBuilder::enable_port_mapping`]
//! `(false)` turns it off, and every mapping asked for, made or removed is
//! logged at info level. The external address is logged at debug only; the
//! accessors and the event carry it, and the host decides what to export.
//! On a network with no gateway the node stays quiet: one round of requests,
//! then backoff to an hour, logged once.
//!
//! A mapping is not proof that the node is reachable: the router can be
//! behind a carrier-grade NAT (reported as [`MappingState::CgnatDetected`]
//! when its external address says so, and undetectable when it does not),
//! an ISP can filter inbound connections, and some routers accept a mapping
//! they never honour. [`ReachabilityReport::is_directly_reachable`] says
//! what the node knows, and [`ReticulumNode::record_reachability_check`]
//! lets a host that dialled the node from outside say it worked.
//!
//! The protocol clients are behind the `port-mapping` cargo feature (on by
//! default); these types are always compiled, so a build without the
//! feature still reads the config key and refuses `port_mapping = yes`.
//!
//! +ciris (gap 1): the punch's session sockets are mapped on the same
//! clients and timing rules ([`session`]), one short-lived mapping per
//! direct-link session, opt-in and off by default (`[reticulum]
//! punch_port_mapping = yes`, or
//! [`crate::direct_link::DirectLinkSettings::punch_port_mapping`]). A
//! mapping that lands in time is told to the peer as the session's
//! reachable address (`"e"` in REQUEST and READY), and the two ends use
//! connection reversal (RFC 5128 section 3.2,
//! [`leviculum_core::direct_link::Reversal`]): STRATEGY.md rows R5 and R3b.
//! The external address goes only to the peer the punch is for, inside the
//! encrypted link (CC 5.4.6); [`PunchPortMapStats`] carries classes and
//! counts only. Its UPnP entries are tagged `dl:` apart from the listener
//! mappings, so neither reclaim touches the other's.
//!
//! [`ReticulumNodeBuilder::enable_port_mapping`]: crate::driver::ReticulumNodeBuilder::enable_port_mapping
//! [`ReticulumNode::record_reachability_check`]: crate::driver::ReticulumNode::record_reachability_check

#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
mod apple_routes;
#[cfg(feature = "port-mapping")]
pub(crate) mod clients;
// Without the feature only the types the node shares are used.
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub(crate) mod engine;
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub mod netinfo;
#[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
pub(crate) mod session;
#[cfg(test)]
pub(crate) mod tests;
#[cfg(feature = "port-mapping")]
pub(crate) mod upnp;

use std::net::{IpAddr, Ipv6Addr, SocketAddr};
use std::time::{Duration, Instant};

use serde::{Deserialize, Serialize};

use crate::error::Error;

/// The transport protocol of a mapped port.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum MappingProtocol {
    /// TCP (the TCP and WebSocket server listeners).
    Tcp,
    /// UDP (the direct-link facilitator).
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
    /// Port Control Protocol (RFC 6887), UDP 5351 on the gateway. Over IPv6
    /// it opens a firewall pinhole instead of a NAT mapping.
    Pcp,
    /// NAT Port Mapping Protocol (RFC 6886), PCP's IPv4-only predecessor.
    NatPmp,
    /// UPnP Internet Gateway Device (WANIPConnection v2 or v1, or
    /// WANPPPConnection), found by SSDP and driven over SOAP.
    UpnpIgd,
}

impl MappingMethod {
    /// `"pcp"`, `"nat-pmp"` or `"upnp-igd"`, as `NodeEvent::PortMappingChanged`
    /// carries it.
    pub fn as_str(self) -> &'static str {
        match self {
            MappingMethod::Pcp => "pcp",
            MappingMethod::NatPmp => "nat-pmp",
            MappingMethod::UpnpIgd => "upnp-igd",
        }
    }
}

/// Why a mapping failed, for a host to act on without parsing text.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
#[non_exhaustive]
pub enum FailReason {
    /// The gateway declined: not authorized, mapping disabled on the
    /// router, out of resources.
    Refused,
    /// The external port is taken (UPnP 718), and asking the router to
    /// choose one did not help (or the router could not provide one).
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

/// Where one requested mapping stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum MappingState {
    /// Not tried yet.
    Pending,
    /// The router holds a mapping; `external` says from where. Still not
    /// proof of reachability (see the module docs).
    Mapped,
    /// The router holds a mapping and its lease is still valid, but the
    /// renewal is failing. The node keeps retrying; at the lease's expiry
    /// it becomes `Failed`. Counts as held ([`MappingState::is_held`]).
    Renewing {
        /// Why the last renewal failed.
        cause: FailReason,
        /// Debug text; never the external address.
        detail: String,
    },
    /// A gateway answered and refused, or a held mapping could not be
    /// renewed before its lease ran out. Retried with backoff.
    Failed {
        /// Why.
        cause: FailReason,
        /// Debug text for the operator; never the external address.
        detail: String,
    },
    /// The router mapped the port but its own external address is private
    /// or in the carrier-grade shared range: another NAT sits upstream and
    /// the mapping opens nothing the internet can reach. The mapping was
    /// deleted again; it is re-checked every six hours.
    CgnatDetected {
        /// The external address the router reported.
        external_ip: IpAddr,
        /// Which range it fell in.
        reason: &'static str,
    },
    /// No PCP, NAT-PMP or UPnP-IGD gateway answered (for an IPv6 entry: no
    /// IPv6 gateway, or it does not speak PCP).
    NoGateway,
    /// Deleted from the router (a clean stop, or port mapping turned off).
    Removed,
    /// The delete failed: refused, timed out, or the gateway was gone. The
    /// status keeps the external address so the host can tell the user
    /// which port to remove. A later start (or turning port mapping on
    /// again) reclaims it when it is a UPnP entry of this node's.
    RemoveFailed {
        /// Why the delete failed.
        cause: FailReason,
        /// The lease was permanent (0): the mapping stays open on the
        /// router until someone removes it. Otherwise it lapses with its
        /// lease.
        permanent: bool,
    },
}

impl MappingState {
    /// `Mapped` or `Renewing`: the router holds a mapping with a live lease.
    pub fn is_held(&self) -> bool {
        matches!(self, MappingState::Mapped | MappingState::Renewing { .. })
    }
}

/// One requested mapping, as [`ReticulumNode::port_mappings`] reports it.
///
/// [`ReticulumNode::port_mappings`]: crate::driver::ReticulumNode::port_mappings
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMappingStatus {
    /// TCP or UDP.
    pub protocol: MappingProtocol,
    /// The node's own listening port.
    pub internal_port: u16,
    /// Whether this is an IPv6 firewall pinhole (PCP only) rather than an
    /// IPv4 NAT mapping.
    pub ipv6: bool,
    /// How the mapping was made, once it was.
    pub method: Option<MappingMethod>,
    /// The router-side address peers dial. Its port is the router's choice
    /// and may differ from `internal_port`; advertise this one.
    pub external: Option<SocketAddr>,
    /// The lease the router granted, in seconds; `0` is a permanent UPnP
    /// mapping (some IGDv1 routers grant no other kind).
    pub lease_secs: u32,
    /// When the lease runs out, if it does; renewed at half-life.
    pub lease_expires: Option<Instant>,
    /// Where the mapping stands.
    pub state: MappingState,
}

impl PortMappingStatus {
    /// Whether the router assigned a different external port than the
    /// internal one.
    pub fn port_differs(&self) -> bool {
        self.external
            .is_some_and(|ext| ext.port() != self.internal_port)
    }

    #[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
    fn new(protocol: MappingProtocol, internal_port: u16, ipv6: bool) -> Self {
        PortMappingStatus {
            protocol,
            internal_port,
            ipv6,
            method: None,
            external: None,
            lease_secs: 0,
            lease_expires: None,
            state: MappingState::Pending,
        }
    }
}

/// What the node knows about whether the internet can reach it, as
/// [`ReticulumNode::reachability`] reports it.
///
/// [`ReticulumNode::reachability`]: crate::driver::ReticulumNode::reachability
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct ReachabilityReport {
    /// Whether port mapping is on for this node.
    pub enabled: bool,
    /// Every requested mapping.
    pub mappings: Vec<PortMappingStatus>,
    /// The router's public IPv4 address, from the first live mapping.
    pub external_ipv4: Option<IpAddr>,
    /// Global IPv6 addresses on this host. Such an address needs no mapping
    /// to be addressed; whether the router's firewall admits a connection
    /// is unknown unless a PCP pinhole was made (an IPv6 entry in
    /// `mappings`) or a host check says so.
    pub global_ipv6: Vec<Ipv6Addr>,
    /// A carrier-grade or double NAT was seen: the external address a
    /// router reported was not public.
    pub cgnat_detected: bool,
    /// The last result a host recorded through
    /// [`ReticulumNode::record_reachability_check`]: the address dialled,
    /// whether it answered, and when.
    ///
    /// [`ReticulumNode::record_reachability_check`]: crate::driver::ReticulumNode::record_reachability_check
    pub last_check: Option<(SocketAddr, bool, Instant)>,
}

/// The honest summary of a [`ReachabilityReport`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Reachability {
    /// A host dialled the node from outside and it answered.
    Verified,
    /// A router holds a mapping with a public external address. Likely
    /// reachable, but nothing has dialled in to prove it.
    Mapped,
    /// The host has a global IPv6 address and nothing contradicts it, but
    /// the router's IPv6 firewall may still refuse inbound connections.
    GlobalIpv6,
    /// Nothing suggests the node can be reached: no mapping, a
    /// carrier-grade NAT, or a failed check.
    Unlikely,
}

impl ReachabilityReport {
    /// The summary: [`Reachability::Verified`] only when a host check
    /// succeeded, and [`Reachability::Unlikely`] when the last check failed,
    /// whatever the mappings say.
    pub fn is_directly_reachable(&self) -> Reachability {
        match self.last_check {
            Some((_, true, _)) => return Reachability::Verified,
            Some((_, false, _)) => return Reachability::Unlikely,
            None => {}
        }
        let mapped = self.mappings.iter().any(|m| {
            m.state.is_held()
                && m.external
                    .is_some_and(|e| netinfo::non_public_reason(e.ip()).is_none())
        });
        if mapped {
            Reachability::Mapped
        } else if !self.global_ipv6.is_empty() {
            Reachability::GlobalIpv6
        } else {
            Reachability::Unlikely
        }
    }
}

/// Port-mapping settings, from `[reticulum]` or
/// [`ReticulumNodeBuilder::port_mapping`].
///
/// [`ReticulumNodeBuilder::port_mapping`]: crate::driver::ReticulumNodeBuilder::port_mapping
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PortMappingConfig {
    /// Map anything at all. Default on (see [`default_on`]).
    pub enabled: bool,
    /// Map the node's listeners: every TCP and WebSocket server interface
    /// not bound to loopback, and the direct-link facilitator's UDP port.
    /// Default on (when `enabled`).
    pub map_listeners: bool,
    /// Further ports to map, beyond the listeners.
    pub extra_ports: Vec<(MappingProtocol, u16)>,
    /// The gateway to ask over PCP and NAT-PMP, instead of the OS's default
    /// route. UPnP finds its gateway by SSDP either way. Asked for the
    /// sockets of direct links too (leviculum#125), where these are mapped. A
    /// running node is told another with
    /// [`ReticulumNode::set_port_mapping_gateway`].
    ///
    /// [`ReticulumNode::set_port_mapping_gateway`]: crate::driver::ReticulumNode::set_port_mapping_gateway
    pub gateway: Option<IpAddr>,
    /// The methods to try, in order. Default PCP, NAT-PMP, UPnP-IGD.
    pub methods: Vec<MappingMethod>,
    /// The lease to ask for. Default two hours, the NAT-PMP recommendation.
    pub lease: Duration,
    /// Also ask the IPv6 gateway for a PCP firewall pinhole for each
    /// listener bound to an IPv6 address. Default on.
    pub ipv6_pinholes: bool,
}

impl Default for PortMappingConfig {
    fn default() -> Self {
        PortMappingConfig {
            enabled: true,
            map_listeners: true,
            extra_ports: Vec::new(),
            gateway: None,
            methods: vec![
                MappingMethod::Pcp,
                MappingMethod::NatPmp,
                MappingMethod::UpnpIgd,
            ],
            lease: Duration::from_secs(7200),
            ipv6_pinholes: true,
        }
    }
}

impl PortMappingConfig {
    /// Port mapping on, with every other setting at its default.
    pub fn enabled() -> Self {
        PortMappingConfig {
            enabled: true,
            ..Default::default()
        }
    }

    /// Read the `[reticulum]` keys. A word other than yes/no, or a gateway
    /// that is not an IP address, is a config error: either typo would
    /// silently change whether this node opens ports on the router.
    pub fn from_config(config: &crate::config::ReticulumConfig) -> Result<Self, Error> {
        let keys = &config.direct_link;
        let enabled = match &keys.port_mapping {
            None => default_on(),
            Some(ConfigSwitch::Bool(b)) => *b,
            Some(ConfigSwitch::Word(w)) => match w.trim().to_ascii_lowercase().as_str() {
                "" => default_on(),
                "no" | "false" | "off" | "0" => false,
                "yes" | "true" | "on" | "1" => true,
                other => {
                    return Err(Error::Config(format!(
                        "port_mapping must be yes or no, not {other:?}"
                    )))
                }
            },
        };
        let gateway = match keys.port_mapping_gateway.as_deref().map(str::trim) {
            None | Some("") => None,
            Some(s) => Some(s.parse().map_err(|_| {
                Error::Config(format!(
                    "port_mapping_gateway must be an IP address, not {s:?}"
                ))
            })?),
        };
        Ok(PortMappingConfig {
            enabled,
            gateway,
            ..Default::default()
        })
    }

    /// Refuse a config this build cannot honour, or one that cannot work.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if !self.enabled {
            return Ok(());
        }
        if !cfg!(feature = "port-mapping") {
            return Err(Error::Config(
                "port_mapping = yes needs leviculum-std's `port-mapping` feature, \
                 which this build leaves out"
                    .to_string(),
            ));
        }
        if self.methods.is_empty() {
            return Err(Error::Config(
                "port_mapping: no mapping method to try".to_string(),
            ));
        }
        if self.lease < Duration::from_secs(60) || self.lease > Duration::from_secs(86_400) {
            return Err(Error::Config(format!(
                "port_mapping: lease {:?} must be between one minute and one day",
                self.lease
            )));
        }
        if let Some((_, 0)) = self.extra_ports.iter().find(|(_, p)| *p == 0) {
            return Err(Error::Config(
                "port_mapping: port 0 cannot be mapped".to_string(),
            ));
        }
        Ok(())
    }
}

/// Whether a node whose config and builder say nothing maps its ports: on,
/// when this build has the `port-mapping` feature, unless the environment
/// sets `LEVICULUM_PORT_MAPPING_DEFAULT=off` (or `no`, `0`, `false`). The
/// variable only moves the default; an explicit `port_mapping = yes` or
/// builder setting still wins. The workspace's `.cargo/config.toml` sets it
/// for `cargo test` and `cargo run`, so no test reaches the real router of
/// the machine (or CI runner) it runs on.
pub fn default_on() -> bool {
    default_on_given(
        std::env::var("LEVICULUM_PORT_MAPPING_DEFAULT")
            .ok()
            .as_deref(),
    )
}

fn default_on_given(var: Option<&str>) -> bool {
    cfg!(feature = "port-mapping")
        && !matches!(
            var.map(|v| v.trim().to_ascii_lowercase()).as_deref(),
            Some("off" | "no" | "0" | "false")
        )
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
    /// (`"e"`): a mapping, or no NAT.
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
/// LAN-readable table must not show.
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

/// A `[reticulum]` switch as written: a TOML boolean, or a word (INI and
/// TOML strings), checked by [`PortMappingConfig::from_config`].
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(untagged)]
pub enum ConfigSwitch {
    /// `port_mapping = true` in TOML.
    Bool(bool),
    /// `port_mapping = yes` in INI, or a TOML string.
    Word(String),
}

/// Read a `[reticulum]` INI key of port mapping; `false` when the key is
/// not one of them. Reached from `direct_link::apply_ini_key`.
pub(crate) fn apply_ini_key(
    config: &mut crate::config::ReticulumConfig,
    key: &str,
    value: &str,
) -> bool {
    match key {
        "port_mapping" => {
            config.direct_link.port_mapping = Some(ConfigSwitch::Word(value.trim().to_string()))
        }
        "port_mapping_gateway" => {
            config.direct_link.port_mapping_gateway = Some(value.trim().to_string())
        }
        _ => return false,
    }
    true
}
