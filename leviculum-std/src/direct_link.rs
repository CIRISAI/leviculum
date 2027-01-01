//! The driver's half of the direct-link upgrade (+ciris, leviculum#70).
//!
//! The node decides (see `leviculum_core::node` and
//! [`leviculum_core::direct_link`]); this module owns the sockets: it probes
//! the facilitator, punches, hands a punched socket to the event loop as a
//! `crate::interfaces::direct_udp` interface, and runs this node's own
//! facilitator when one is configured.
//!
//! Config, in the `[reticulum]` section (key names shared with rns-rs):
//!
//! ```text
//! probe_port = 4343                   # run a facilitator on this UDP port
//! probe_addr = rns.example.org:4343   # the facilitator this node proposes with
//! probe_protocol = rnsp               # or `stun`, to use a public STUN server
//! direct_connect_policy = reject      # | accept_all | identified_only | ask_host
//! nat_probe_addrs = rns2.example.org:4343, stun:stun.example.net:3478
//! answer_probes = yes                 # answer direct-link peers' NAT probes
//! punch_port_mapping = no             # +ciris (gap 1): yes maps the session socket
//! ```
//!
//! +ciris (leviculum#100): a node tells its NAT type
//! ([`leviculum_core::direct_link::NatMapping`]) by probing two servers at
//! distinct addresses from one socket; see `nat`. The servers are its
//! facilitators, its live direct-link peers (every node answers their
//! probes unless `answer_probes = no`), and the optional `nat_probe_addrs`
//! (comma-separated `host:port`, `stun:` for a STUN server).

use std::collections::HashMap;
use std::io;
use std::net::{IpAddr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use leviculum_core::bounded_map::LruMap;
use leviculum_core::direct_link::wire::{self, PunchKind, SessionId};
use leviculum_core::direct_link::{ProbeProtocol, Reversal, Role};
use leviculum_core::node::{DirectLinkJob, DirectLinkPolicy};
use leviculum_core::transport::InterfaceId;
use rand_core::RngCore;
use serde::{Deserialize, Serialize};
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch};
use tokio::task::AbortHandle;

use crate::error::Error;
use crate::interfaces::direct_udp::{spawn_direct_udp_interface, DirectUdpTiming};
use crate::interfaces::guard::Guard;
use crate::interfaces::udp_batch;
use crate::interfaces::InterfaceHandle;
use crate::sync_ext::MutexRecover;

// +ciris (leviculum#100): the NAT-type probe.
pub(crate) mod nat;
pub use nat::{parse_nat_probe_servers, NatProbeServer};
pub(crate) use nat::{DirectLinkExtras, DirectLinkExtrasConfig};

/// Direct-link settings, from config or the builder.
///
/// `#[non_exhaustive]` (+ciris): the fork keeps adding settings. Outside
/// this crate start from [`Default`] and set the fields.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
#[non_exhaustive]
pub struct DirectLinkSettings {
    /// How this node answers a peer's upgrade request.
    pub policy: DirectLinkPolicy,
    /// The facilitator this node probes when it proposes, as `host:port`.
    /// Kept resolved in the background, so a DNS change is picked up.
    pub facilitator: Option<String>,
    /// How to probe `facilitator`.
    pub protocol: ProbeProtocol,
    /// Run a facilitator on this UDP port (all IPv4 addresses).
    pub facilitator_port: Option<u16>,
    /// +ciris (review item 6): a second observer (`host:port`), probed from
    /// the same session socket to classify this node's NAT. Where no observer
    /// answers, this one or another, the node never advertises predicted ports
    /// ("q"), and advertises "b" only on its own evidence (its allocation probes
    /// look random). No default: the node never asks a party it was not told
    /// to.
    pub facilitator2: Option<String>,
    /// How to probe `facilitator2`.
    pub protocol2: ProbeProtocol,
    /// +ciris: this node's own facilitators (`host:port`, RNSP), in the order
    /// they are asked: the next is asked only when the ones before it stay
    /// silent, and the one after the first that answers is the second
    /// observer. At most [`MAX_FACILITATORS`]. Empty: `facilitator` and
    /// `facilitator2`. Replaceable on a running node
    /// ([`crate::ReticulumNode::set_direct_link_facilitators`]).
    pub facilitators: Vec<String>,
    /// +ciris: ask the host once more right before this node's address goes to
    /// a peer (`DirectLinkConfig::confirm_address`). Off unless the host sets
    /// it: one that does not answer gets no direct link.
    pub confirm_address: bool,
    /// +ciris (review item 6): a node running a facilitator also answers
    /// probes on the next UDP port (`facilitator_port + 1`): the second
    /// observer probers derive from its dial. UDP and probes only. Off by
    /// default; a facilitator meant to be both observers (the canonical)
    /// turns it on (`probe_second_port = yes`).
    pub facilitator_second_port: bool,
    /// +ciris (gap 5): observers (`host:port`) at IPs other than the
    /// facilitator's, probed from the session socket after it. Only one at
    /// another IP can tell an address-dependent mapping, or arbitrary IP
    /// pooling, from an endpoint-independent one (RFC 5780 4.3); the
    /// facilitator's second port cannot. Supplied by the host, which answers
    /// for each being a party allowed to see this node's address (CC 5.4.6:
    /// its own facilitator, the relay, or an observer the signed bundle
    /// names). Empty by default: the node never asks a party it was not told
    /// to. At most [`MAX_OBSERVERS`] are probed.
    pub observers: Vec<String>,
    /// How to probe `observers`.
    pub observers_protocol: ProbeProtocol,
    /// +ciris (gap 5): a second local IP of this facilitator's host, from
    /// which it answers a prober's change request "from another IP" (the
    /// filtering test). Unset, it answers "from another port" only.
    pub facilitator_alt_ip: Option<std::net::IpAddr>,
    /// +ciris (gap 1): ask the home router to forward a port to each
    /// direct-link session socket (PCP, then NAT-PMP, then UPnP-IGD), tell
    /// the peer the mapped address, and use connection reversal (see
    /// [`crate::port_mapping`]). **Off by default**: it opens a port on the
    /// user's router, so the host asks the user first. Needs the
    /// `port-mapping` cargo feature (on by default); without it, on is a
    /// config error. Off, a peer that maps is still dialled (its address is
    /// punched beside its reflexive one); this node maps nothing.
    pub punch_port_mapping: bool,
}

impl DirectLinkSettings {
    /// Read the `[reticulum]` keys. Unknown policy or protocol words are a
    /// config error rather than a silent default: getting either wrong
    /// changes who learns this node's public address.
    pub fn from_config(config: &crate::config::ReticulumConfig) -> Result<Self, Error> {
        if let Some(bad) = &config.direct_link.invalid_probe_port {
            return Err(Error::Config(format!(
                "probe_port must be a UDP port number, not {bad:?}"
            )));
        }
        let policy = match config
            .direct_link
            .direct_connect_policy
            .as_deref()
            .map(str::trim)
        {
            None | Some("") | Some("reject") => DirectLinkPolicy::Reject,
            Some("accept_all") => DirectLinkPolicy::AcceptAll,
            Some("identified_only") => DirectLinkPolicy::IdentifiedOnly,
            Some("ask_host") => DirectLinkPolicy::AskHost,
            Some(other) => {
                return Err(Error::Config(format!(
                    "direct_connect_policy must be reject, accept_all, identified_only or \
                     ask_host, not {other:?}"
                )))
            }
        };
        let protocol = match config.direct_link.probe_protocol.as_deref().map(str::trim) {
            None | Some("") | Some("rnsp") => ProbeProtocol::Rnsp,
            Some("stun") => ProbeProtocol::Stun,
            Some(other) => {
                return Err(Error::Config(format!(
                    "probe_protocol must be rnsp or stun, not {other:?}"
                )))
            }
        };
        Ok(DirectLinkSettings {
            policy,
            facilitator: config
                .direct_link
                .probe_addr
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            protocol,
            facilitator_port: config.direct_link.probe_port,
            facilitators: Vec::new(),
            confirm_address: false,
            facilitator2: config
                .direct_link
                .probe_addr2
                .as_ref()
                .map(|s| s.trim().to_string())
                .filter(|s| !s.is_empty()),
            facilitator_second_port: matches!(
                config
                    .direct_link
                    .probe_second_port
                    .as_deref()
                    .map(str::trim),
                Some("yes" | "true" | "on" | "1")
            ),
            punch_port_mapping: match config
                .direct_link
                .punch_port_mapping
                .as_deref()
                .map(str::trim)
            {
                None | Some("") | Some("no" | "false" | "off" | "0") => false,
                Some("yes" | "true" | "on" | "1") => true,
                // A typo here would silently decide whether this node opens
                // a port on the user's router.
                Some(other) => {
                    return Err(Error::Config(format!(
                        "punch_port_mapping must be yes or no, not {other:?}"
                    )))
                }
            },
            protocol2: match config.direct_link.probe_protocol2.as_deref().map(str::trim) {
                None | Some("") | Some("rnsp") => ProbeProtocol::Rnsp,
                Some("stun") => ProbeProtocol::Stun,
                Some(other) => {
                    return Err(Error::Config(format!(
                        "probe_protocol2 must be rnsp or stun, not {other:?}"
                    )))
                }
            },
            observers: config
                .direct_link
                .probe_observers
                .as_deref()
                .map(|list| {
                    list.split(',')
                        .map(str::trim)
                        .filter(|s| !s.is_empty())
                        .map(str::to_string)
                        .collect()
                })
                .unwrap_or_default(),
            observers_protocol: match config
                .direct_link
                .probe_observers_protocol
                .as_deref()
                .map(str::trim)
            {
                None | Some("") | Some("rnsp") => ProbeProtocol::Rnsp,
                Some("stun") => ProbeProtocol::Stun,
                Some(other) => {
                    return Err(Error::Config(format!(
                        "probe_observers_protocol must be rnsp or stun, not {other:?}"
                    )))
                }
            },
            facilitator_alt_ip: match config.direct_link.probe_alt_ip.as_deref().map(str::trim) {
                None | Some("") => None,
                Some(ip) => Some(ip.parse().map_err(|_| {
                    // No address in the error: it can reach the INFO log.
                    Error::Config("probe_alt_ip must be an IP address".to_string())
                })?),
            },
        })
    }

    /// Whether the node can ever hold a session: it proposes (has a
    /// facilitator) or accepts (policy other than reject). When false the
    /// event loop looks for no direct-link work until a host names one.
    pub fn active(&self) -> bool {
        self.facilitator.is_some()
            || !self.facilitators.is_empty()
            || self.policy != DirectLinkPolicy::Reject
    }

    /// +ciris (gap 1): refuse settings this build cannot honour.
    pub(crate) fn validate(&self) -> Result<(), Error> {
        if self.punch_port_mapping && !cfg!(feature = "port-mapping") {
            return Err(Error::Config(
                "punch_port_mapping = yes needs leviculum-std's `port-mapping` feature, \
                 which this build leaves out"
                    .to_string(),
            ));
        }
        Ok(())
    }
}

/// The `[reticulum]` keys of the direct-link upgrade, as read. Flattened into
/// [`crate::config::ReticulumConfig`], so in TOML they sit beside the other
/// `[reticulum]` keys; defined here so the fork adds as few lines as it can to
/// upstream's config file. Validated by [`DirectLinkSettings::from_config`].
#[derive(Debug, Clone, Default, Serialize, Deserialize)]
pub struct DirectLinkKeys {
    /// Run a direct-link facilitator on this UDP port, answering RNSP and
    /// STUN probes. `None` runs none.
    #[serde(default)]
    pub probe_port: Option<u16>,
    /// The facilitator (`host:port`) this node probes for its own direct
    /// links. Without one the host has to name it, for a proposal or for all.
    #[serde(default)]
    pub probe_addr: Option<String>,
    /// How to probe: `rnsp` (default) or `stun`.
    #[serde(default)]
    pub probe_protocol: Option<String>,
    /// Which peers' direct-link requests to accept: `reject` (default),
    /// `accept_all`, `identified_only` or `ask_host`.
    #[serde(default)]
    pub direct_connect_policy: Option<String>,
    /// +ciris: a second observer, probed from the same session socket to
    /// classify this node's NAT (see `DirectLinkSettings::facilitator2`).
    #[serde(default)]
    pub probe_addr2: Option<String>,
    /// How to probe `probe_addr2`: `rnsp` (default) or `stun`.
    #[serde(default)]
    pub probe_protocol2: Option<String>,
    /// +ciris: `yes` runs the facilitator's second probe port (udp) too
    /// (see `DirectLinkSettings::facilitator_second_port`).
    #[serde(default)]
    pub probe_second_port: Option<String>,
    /// +ciris (leviculum#100): more probe servers, comma-separated
    /// `host:port`, each optionally `stun:`-prefixed; see
    /// [`parse_nat_probe_servers`].
    #[serde(default)]
    pub nat_probe_addrs: Option<String>,
    /// +ciris (leviculum#100): answer direct-link peers' NAT probes
    /// (default yes).
    #[serde(default)]
    pub answer_probes: Option<bool>,
    /// An INI `answer_probes` that is no boolean, kept for the builder to
    /// refuse.
    #[serde(skip)]
    pub invalid_answer_probes: Option<String>,
    /// +ciris (gap 5): observers at other IPs, comma-separated `host:port`
    /// (see `DirectLinkSettings::observers`).
    #[serde(default)]
    pub probe_observers: Option<String>,
    /// How to probe `probe_observers`: `rnsp` (default) or `stun`.
    #[serde(default)]
    pub probe_observers_protocol: Option<String>,
    /// +ciris (gap 5): the facilitator's second local IP for the filtering
    /// test (see `DirectLinkSettings::facilitator_alt_ip`).
    #[serde(default)]
    pub probe_alt_ip: Option<String>,
    /// +ciris (gap 1): `yes` maps each session socket on the home router
    /// (see `DirectLinkSettings::punch_port_mapping`). Default `no`.
    #[serde(default)]
    pub punch_port_mapping: Option<String>,
    /// An INI `probe_port` that did not parse, kept so validation refuses it
    /// (TOML rejects a bad value while parsing).
    #[serde(skip)]
    pub invalid_probe_port: Option<String>,
    /// +ciris (leviculum#101): `port_mapping = yes|no`, whether this node
    /// asks its router to open its listening ports. Default yes. Read by
    /// [`crate::port_mapping::PortMappingConfig::from_config`].
    #[serde(default)]
    pub port_mapping: Option<crate::port_mapping::ConfigSwitch>,
    /// +ciris (leviculum#101): the gateway to ask over PCP and NAT-PMP,
    /// instead of the default route's.
    #[serde(default)]
    pub port_mapping_gateway: Option<String>,
}

/// Read a `[reticulum]` INI key of the direct-link upgrade. Reached from the
/// catch-all arm of `ini_config::apply_reticulum_key`, so the fork adds no
/// line inside that match.
/// Leviculum-only keys, named as rns-rs names them; a stock rnsd config has
/// none of them and runs with the feature off. Values are validated when the
/// builder reads them, so a typo stops the node instead of silently changing
/// who learns its public address. Anything else stays tolerated and ignored.
pub(crate) fn apply_ini_key(config: &mut crate::config::ReticulumConfig, key: &str, value: &str) {
    match key {
        "probe_port" => match value.trim().parse() {
            Ok(port) => config.direct_link.probe_port = Some(port),
            // Kept for from_config to refuse: a typo here would otherwise be
            // a node that starts fine and never answers a probe.
            Err(_) => config.direct_link.invalid_probe_port = Some(value.trim().to_string()),
        },
        "probe_addr" => config.direct_link.probe_addr = Some(value.trim().to_string()),
        "probe_protocol" => {
            config.direct_link.probe_protocol = Some(value.trim().to_ascii_lowercase())
        }
        "direct_connect_policy" => {
            config.direct_link.direct_connect_policy = Some(value.trim().to_ascii_lowercase())
        }
        "probe_addr2" => config.direct_link.probe_addr2 = Some(value.trim().to_string()),
        "probe_protocol2" => {
            config.direct_link.probe_protocol2 = Some(value.trim().to_ascii_lowercase())
        }
        "probe_second_port" => {
            config.direct_link.probe_second_port = Some(value.trim().to_ascii_lowercase())
        }
        "nat_probe_addrs" => config.direct_link.nat_probe_addrs = Some(value.trim().to_string()),
        "answer_probes" => match nat::parse_bool(value) {
            Some(on) => config.direct_link.answer_probes = Some(on),
            None => config.direct_link.invalid_answer_probes = Some(value.trim().to_string()),
        },
        "probe_observers" => config.direct_link.probe_observers = Some(value.trim().to_string()),
        "probe_observers_protocol" => {
            config.direct_link.probe_observers_protocol = Some(value.trim().to_ascii_lowercase())
        }
        "probe_alt_ip" => config.direct_link.probe_alt_ip = Some(value.trim().to_string()),
        "punch_port_mapping" => {
            config.direct_link.punch_port_mapping = Some(value.trim().to_ascii_lowercase())
        }
        _ => {
            crate::port_mapping::apply_ini_key(config, key, value);
        }
    }
}

/// Resolve a `host:port` facilitator to the address put in the REQUEST.
/// The peer probes that address too, so it has to be an IP, not a name.
pub(crate) async fn resolve_facilitator(addr: &str) -> io::Result<SocketAddr> {
    // IPv4 first: it is what NATs punch most reliably and what most
    // facilitators serve. An IPv6-only facilitator is used as such. Bounded
    // (re-review items 8, A): a resolver that hangs must not hold a session.
    let lookup = tokio::net::lookup_host(addr);
    let resolved: Vec<SocketAddr> = tokio::time::timeout(RESOLVE_TIMEOUT, lookup)
        .await
        .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "the facilitator did not resolve"))??
        .collect();
    // No address or name in the error: it can reach the INFO log (review 9).
    resolved
        .iter()
        .find(|a| a.is_ipv4())
        .or_else(|| resolved.first())
        .copied()
        .ok_or_else(|| io::Error::new(io::ErrorKind::NotFound, "the facilitator has no address"))
}

/// +ciris: the most facilitators a node asks.
pub const MAX_FACILITATORS: usize = 4;

/// +ciris: the facilitators this node asks, shared between the node, which
/// replaces them, the resolver task and the probes.
#[derive(Debug)]
pub(crate) struct Facilitators {
    /// `facilitator` and `facilitator2`, in force while the list is empty.
    fixed: Vec<(String, ProbeProtocol)>,
    wanted: tokio::sync::watch::Sender<Vec<(String, ProbeProtocol)>>,
    /// What the names resolved to last, in the same order.
    resolved: std::sync::Mutex<Vec<(SocketAddr, ProbeProtocol)>>,
    /// See [`in_use`](Self::in_use).
    in_use: std::sync::atomic::AtomicBool,
}

impl Facilitators {
    pub(crate) fn new(settings: &DirectLinkSettings) -> Arc<Self> {
        let fixed: Vec<_> = settings
            .facilitator
            .iter()
            .map(|a| (a.clone(), settings.protocol))
            .chain(
                settings
                    .facilitator2
                    .iter()
                    .map(|a| (a.clone(), settings.protocol2)),
            )
            .collect();
        let this = Facilitators {
            wanted: tokio::sync::watch::Sender::new(fixed.clone()),
            fixed,
            resolved: std::sync::Mutex::new(Vec::new()),
            in_use: std::sync::atomic::AtomicBool::new(settings.active()),
        };
        this.replace(&settings.facilitators);
        Arc::new(this)
    }

    /// Ask these from now on; none: the two of the settings. Names the list
    /// already holds keep what they resolved to until they resolve again.
    pub(crate) fn replace(&self, list: &[String]) {
        let mut next: Vec<(String, ProbeProtocol)> = Vec::new();
        for addr in list.iter().map(|a| a.trim()).filter(|a| !a.is_empty()) {
            if next.len() < MAX_FACILITATORS && !next.iter().any(|(a, _)| a == addr) {
                next.push((addr.to_string(), ProbeProtocol::Rnsp));
            }
        }
        if next.is_empty() {
            next.clone_from(&self.fixed);
        } else {
            self.put_to_use();
        }
        self.wanted.send_if_modified(|now| {
            let changed = *now != next;
            if changed {
                *now = next;
            }
            changed
        });
    }

    /// Whether the node can hold a session: by its settings
    /// ([`DirectLinkSettings::active`]), or since its host named a facilitator
    /// while it ran. Until then the event loop looks for no direct-link work.
    /// It stays so, for a session may outlast the list.
    pub(crate) fn in_use(&self) -> bool {
        self.in_use.load(std::sync::atomic::Ordering::Acquire)
    }

    /// The host named a facilitator, for all proposals or for one.
    pub(crate) fn put_to_use(&self) {
        self.in_use
            .store(true, std::sync::atomic::Ordering::Release);
    }

    pub(crate) fn configured(&self) -> bool {
        !self.wanted.borrow().is_empty()
    }

    pub(crate) fn resolved(&self) -> Vec<(SocketAddr, ProbeProtocol)> {
        self.resolved
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone()
    }

    fn set_resolved(&self, list: Vec<(SocketAddr, ProbeProtocol)>) {
        *self.resolved.lock().unwrap_or_else(|e| e.into_inner()) = list;
    }

    /// Resolve the names now, each lookup bounded, all at once. Returns whether
    /// every one resolved.
    pub(crate) async fn resolve(&self) -> bool {
        let names = self.wanted.borrow().clone();
        let mut tasks = Vec::new();
        for (addr, protocol) in names.iter().cloned() {
            tasks.push((
                protocol,
                tokio::spawn(async move { resolve_facilitator(&addr).await }),
            ));
        }
        let mut out: Vec<(SocketAddr, ProbeProtocol)> = Vec::new();
        let mut all = true;
        for (protocol, task) in tasks {
            match task.await {
                Ok(Ok(addr)) if !out.iter().any(|(a, _)| *a == addr) => out.push((addr, protocol)),
                Ok(Ok(_)) => {}
                _ => all = false,
            }
        }
        // Replaced meanwhile: these are not what is asked any more.
        if *self.wanted.borrow() == names {
            self.set_resolved(out);
        }
        all
    }

    /// Keep the list resolved: at once, whenever it is replaced, every
    /// [`RESOLVE_REFRESH`], and every [`RESOLVE_RETRY`] while a name does not
    /// resolve. `told` hears of each pass.
    pub(crate) async fn keep_resolved(&self, told: impl Fn(&Self)) {
        let mut wanted = self.wanted.subscribe();
        loop {
            wanted.mark_unchanged();
            let all = self.resolve().await;
            told(self);
            let wait = if all { RESOLVE_REFRESH } else { RESOLVE_RETRY };
            tokio::select! {
                _ = tokio::time::sleep(wait) => {}
                _ = wanted.changed() => {}
            }
        }
    }
}

/// +ciris (re-review items 8, A): how long one facilitator lookup may take.
pub(crate) const RESOLVE_TIMEOUT: Duration = Duration::from_secs(3);
/// +ciris (re-review items 8, A): how often a resolved facilitator (and the
/// second observer) is looked up again, in the background.
pub(crate) const RESOLVE_REFRESH: Duration = Duration::from_secs(300);
/// +ciris (re-review A): how soon an unresolved one is tried again.
pub(crate) const RESOLVE_RETRY: Duration = Duration::from_secs(30);

// Probe

/// Probe attempts and the wait for each answer.
/// +ciris (gap 1): how long from a probe's start the session waits for its
/// router mapping before it sends REQUEST or READY without one. PCP and
/// NAT-PMP answer within a round trip to the router; a network's first
/// session may have to find out that a method is silent, which the mapper
/// then remembers. Inside DISCOVERY_EXTRAS_UNTIL's budget, so a responder's
/// READY still beats the initiator's READY_TIMEOUT.
const MAP_WAIT: Duration = Duration::from_millis(2_000);

const PROBE_ATTEMPTS: u32 = 3;
const PROBE_WAIT: Duration = Duration::from_secs(2);
/// +ciris (fourth review F): past this into discovery the second observer
/// and the allocation probes are skipped, so the whole discovery (at most
/// about 3 s + 0.5 s + 1 s) stays well inside the peer's 10 s wait.
pub(crate) const DISCOVERY_EXTRAS_UNTIL: Duration = Duration::from_secs(3);
/// +ciris (gap 5): no extra (the filtering wait, the observers, the
/// allocation probes) runs past this into discovery: the main probe's own
/// worst case (every attempt waited out), so the extras never make a
/// discovery longer than an unanswered main probe already could.
pub(crate) const DISCOVERY_DEADLINE: Duration =
    Duration::from_millis(PROBE_WAIT.as_millis() as u64 * PROBE_ATTEMPTS as u64);
/// +ciris (gap 5): an extra with less than this left before
/// [`DISCOVERY_DEADLINE`] is skipped.
const MIN_EXTRA_BUDGET: Duration = Duration::from_millis(300);
/// +ciris (gap 5): how long the filtering test waits for the changed answers
/// once the main probe is answered (the facilitator sends them with its
/// confirmation), per round.
const FILTER_GRACE: Duration = Duration::from_millis(250);
/// +ciris (gap 5): change requests per discovery: one lost changed answer
/// would otherwise read as strict filtering.
const FILTER_ROUNDS: usize = 2;
/// +ciris (gap 5): observers probed per discovery, the second observer
/// included.
pub const MAX_OBSERVERS: usize = 4;

/// +ciris: how long the facilitators asked so far may stay silent before the
/// next is asked too.
pub(crate) const NEXT_FACILITATOR_AFTER: Duration = Duration::from_secs(1);

/// One probe request and what identifies its answer.
enum ProbeAttempt {
    Rnsp([u8; 16]),
    Stun([u8; 12]),
}

impl ProbeAttempt {
    fn new(protocol: ProbeProtocol, rng: &mut impl RngCore) -> Self {
        match protocol {
            ProbeProtocol::Rnsp => {
                let mut nonce = [0u8; 16];
                rng.fill_bytes(&mut nonce);
                ProbeAttempt::Rnsp(nonce)
            }
            ProbeProtocol::Stun => {
                let mut txn = [0u8; 12];
                rng.fill_bytes(&mut txn);
                ProbeAttempt::Stun(txn)
            }
        }
    }

    fn request(&self) -> Vec<u8> {
        match self {
            ProbeAttempt::Rnsp(nonce) => wire::rnsp_request(nonce).to_vec(),
            ProbeAttempt::Stun(txn) => wire::stun_binding_request(txn).to_vec(),
        }
    }

    fn answer(&self, data: &[u8]) -> Option<SocketAddr> {
        match self {
            ProbeAttempt::Rnsp(nonce) => wire::parse_rnsp_response(data, nonce),
            ProbeAttempt::Stun(txn) => wire::parse_stun_binding_response(data, txn),
        }
    }
}

/// Learn `socket`'s reflexive address from `server`.
#[cfg(test)]
pub(crate) async fn probe(
    socket: &UdpSocket,
    server: SocketAddr,
    protocol: ProbeProtocol,
) -> io::Result<SocketAddr> {
    probe_with(socket, server, protocol, PROBE_ATTEMPTS, PROBE_WAIT).await
}

/// [`probe`], with the attempts and the wait for each given.
pub(crate) async fn probe_with(
    socket: &UdpSocket,
    server: SocketAddr,
    protocol: ProbeProtocol,
    attempts: u32,
    wait: Duration,
) -> io::Result<SocketAddr> {
    probe_with_stats(socket, server, protocol, attempts, wait)
        .await
        .map(|(public, _)| public)
}

/// +ciris (diagnostics): how a probe that got its answer went: the attempt
/// that was answered (1-based) and the round trip of that attempt.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ProbeStats {
    pub(crate) attempts: u32,
    pub(crate) rtt_ms: u64,
}

/// [`probe_with`], with [`ProbeStats`].
pub(crate) async fn probe_with_stats(
    socket: &UdpSocket,
    server: SocketAddr,
    protocol: ProbeProtocol,
    attempts: u32,
    wait: Duration,
) -> io::Result<(SocketAddr, ProbeStats)> {
    let mut rng = rand_core::OsRng;
    let mut buf = [0u8; 512];
    for attempt_no in 1..=attempts {
        // A fresh nonce per attempt, so a late answer to an earlier attempt
        // is not mistaken for this one (either is equally true, but matching
        // exactly keeps the rule simple).
        let attempt = ProbeAttempt::new(protocol, &mut rng);
        let request = attempt.request();
        socket.send_to(&request, on_socket(socket, server)).await?;
        let sent_at = tokio::time::Instant::now();
        let deadline = sent_at + wait;
        loop {
            match tokio::time::timeout_at(deadline, socket.recv_from(&mut buf)).await {
                Err(_) => break,
                Ok(Err(e)) => {
                    tracing::debug!("direct link: probe recv error: {e}");
                    break;
                }
                Ok(Ok((len, src))) => {
                    if canonical(src) != canonical(server) {
                        continue;
                    }
                    if let Some(public) = attempt.answer(&buf[..len]) {
                        let stats = ProbeStats {
                            attempts: attempt_no,
                            rtt_ms: sent_at.elapsed().as_millis() as u64,
                        };
                        return Ok((public, stats));
                    }
                }
            }
        }
    }
    // No address in the error: it reaches the node's INFO log (review 9).
    Err(io::Error::new(
        io::ErrorKind::TimedOut,
        "the facilitator did not answer",
    ))
}

// Classification (+ciris, gap 5)

/// What the facilitator's change request showed the session socket, which
/// had sent to nothing but the facilitator's own address and port.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct FilterSeen {
    /// The facilitator's confirmation: which changed answers it sent.
    pub(crate) sent: Option<u8>,
    /// A changed answer from the facilitator's IP on another port got in.
    pub(crate) other_port: bool,
    /// A changed answer from another IP got in.
    pub(crate) other_ip: bool,
    /// The test ran to its end: every changed answer sent got in, or the
    /// wait for them was not cut short.
    pub(crate) complete: bool,
}

impl FilterSeen {
    /// Note one answer to a change request, by where it actually came from
    /// (the kind byte is the facilitator's word; the source is what the NAT
    /// let in).
    fn note(&mut self, src: SocketAddr, server: SocketAddr, kind: u8) {
        let (src, server) = (canonical(src), canonical(server));
        if kind & wire::RNSP_CHANGE_CONFIRM != 0 {
            if src == server {
                self.sent = Some(kind & wire::RNSP_CHANGE_ALL);
            }
        } else if src.ip() != server.ip() {
            self.other_ip = true;
        } else if src.port() != server.port() {
            self.other_port = true;
        }
    }

    /// Every changed answer the facilitator says it sent got in.
    fn all_in(&self) -> bool {
        self.sent.is_some_and(|sent| {
            (sent & wire::RNSP_CHANGE_PORT == 0 || self.other_port || self.other_ip)
                && (sent & wire::RNSP_CHANGE_IP == 0 || self.other_ip)
        })
    }
}

/// +ciris (gap 5): the filtering class from what the change request showed
/// (RFC 5780 4.4). Only a test that ran to its end says a changed answer was
/// refused; an answer that got in says so whenever it arrived.
pub(crate) fn classify_filtering(seen: FilterSeen) -> NatFiltering {
    let Some(sent) = seen.sent else {
        return NatFiltering::Unknown;
    };
    if seen.other_ip {
        return NatFiltering::EndpointIndependent;
    }
    if seen.other_port {
        return if sent & wire::RNSP_CHANGE_IP != 0 && seen.complete {
            NatFiltering::AddressDependent
        } else {
            NatFiltering::AtMostAddressDependent
        };
    }
    if sent & wire::RNSP_CHANGE_PORT != 0 && seen.complete {
        NatFiltering::AddressAndPortDependent
    } else {
        NatFiltering::Unknown
    }
}

/// +ciris (gap 5, and 0.34.7's stand-ins): the session socket's main probe,
/// asked of `servers` in order, with the filtering test beside it.
///
/// * **Stand-ins.** The first server is asked at once, each next only after
///   [`NEXT_FACILITATOR_AFTER`] more of silence (or at once when the one
///   before cannot be sent to). The first answer wins, whoever it is from,
///   also one to an earlier attempt: it names the same socket. Each is asked
///   up to [`PROBE_ATTEMPTS`] times, [`PROBE_WAIT`] apart, and the whole takes
///   no longer than one server's attempts do.
/// * **The filtering test.** With each of the first server's first
///   [`FILTER_ROUNDS`] attempts (RNSP only) a change request goes to the same
///   address. It holds only while the socket has sent to nothing else, so
///   once a stand-in was asked it says nothing ([`NatFiltering::Unknown`]).
///   Once the first server answered, the test waits [`FILTER_GRACE`] for the
///   changed answers (a round trip more for a request re-sent after a
///   confirmation whose changed answers did not all come), unless the answer
///   came past `extras_until` (a late probe keeps only what already
///   arrived). Never past `deadline`.
///
/// Returns the answer with which server gave it, the test, and whether it
/// was late.
pub(crate) async fn probe_session(
    socket: &UdpSocket,
    servers: &[(SocketAddr, ProbeProtocol)],
    extras_until: tokio::time::Instant,
    deadline: tokio::time::Instant,
) -> (Option<(SocketAddr, usize, ProbeStats)>, FilterSeen, bool) {
    struct Asked {
        due: Option<tokio::time::Instant>,
        sent: Vec<(ProbeAttempt, tokio::time::Instant)>,
    }
    let mut seen = FilterSeen::default();
    let Some(&(first, first_protocol)) = servers.first() else {
        return (None, seen, false);
    };
    let filter = first_protocol == ProbeProtocol::Rnsp;
    let target = on_socket(socket, first);
    let mut rng = rand_core::OsRng;
    let mut buf = [0u8; 576];
    let mut nonces: Vec<[u8; 16]> = Vec::new();
    // Whether the socket has sent to anything but the first server.
    let mut stood_in = false;
    let start = tokio::time::Instant::now();
    let end = start + PROBE_WAIT * PROBE_ATTEMPTS;
    let mut asked: Vec<Asked> = (0u32..)
        .zip(servers)
        .map(|(i, _)| Asked {
            due: Some(start + NEXT_FACILITATOR_AFTER * i),
            sent: Vec::new(),
        })
        .collect();
    let mut found = None;
    'probe: loop {
        let now = tokio::time::Instant::now();
        if now >= end {
            break;
        }
        let mut refused = false;
        for (i, (a, (server, protocol))) in asked.iter_mut().zip(servers).enumerate() {
            if !a.due.is_some_and(|d| d <= now || refused) {
                continue;
            }
            refused = false;
            let attempt = ProbeAttempt::new(*protocol, &mut rng);
            let sent = socket
                .send_to(&attempt.request(), on_socket(socket, *server))
                .await;
            if let Err(e) = sent {
                tracing::debug!("direct link: probe send error: {e}");
                a.due = None;
                refused = a.sent.is_empty();
                continue;
            }
            stood_in |= i > 0;
            a.sent.push((attempt, now));
            a.due = (a.sent.len() < PROBE_ATTEMPTS as usize).then_some(now + PROBE_WAIT);
            if i == 0 && filter && !stood_in && nonces.len() < FILTER_ROUNDS {
                let mut nonce = [0u8; 16];
                rng.fill_bytes(&mut nonce);
                let request = wire::rnsp_change_request(&nonce, wire::RNSP_CHANGE_ALL);
                if socket.send_to(&request, target).await.is_ok() {
                    nonces.push(nonce);
                }
            }
        }
        if asked.iter().all(|a| a.due.is_none() && a.sent.is_empty()) {
            break;
        }
        let until = asked
            .iter()
            .filter_map(|a| a.due)
            .fold(end, |t, d| t.min(d));
        match tokio::time::timeout_at(until, socket.recv_from(&mut buf)).await {
            Err(_) => {}
            Ok(Err(e)) => tracing::debug!("direct link: probe recv error: {e}"),
            Ok(Ok((len, src))) => {
                let data = &buf[..len];
                if let Some((_, kind)) = nonces
                    .iter()
                    .find_map(|n| wire::parse_rnsp_change_response(data, n))
                {
                    seen.note(src, first, kind);
                    continue;
                }
                for (i, (a, (server, _))) in asked.iter().zip(servers).enumerate() {
                    if canonical(src) != canonical(*server) {
                        continue;
                    }
                    for (n, (attempt, sent_at)) in (1u32..).zip(&a.sent) {
                        if let Some(public) = attempt.answer(data) {
                            let stats = ProbeStats {
                                attempts: n,
                                rtt_ms: sent_at.elapsed().as_millis() as u64,
                            };
                            found = Some((public, i, stats));
                            break 'probe;
                        }
                    }
                }
            }
        }
    }
    let now = tokio::time::Instant::now();
    let late = now > extras_until;
    if stood_in {
        // The socket sent elsewhere: a changed answer that came, or did not,
        // no longer says what this NAT lets in unasked.
        return (found, FilterSeen::default(), late);
    }
    let Some((_, _, stats)) = found else {
        return (None, seen, late);
    };
    if nonces.is_empty() || late {
        seen.complete = seen.all_in();
        return (found, seen, late);
    }
    let rtt = Duration::from_millis(stats.rtt_ms);
    let mut round_end = (now + FILTER_GRACE).min(deadline);
    loop {
        if seen.all_in() {
            seen.complete = true;
            break;
        }
        match tokio::time::timeout_at(round_end, socket.recv_from(&mut buf)).await {
            Ok(Ok((len, src))) => {
                let data = &buf[..len];
                if let Some((_, kind)) = nonces
                    .iter()
                    .find_map(|n| wire::parse_rnsp_change_response(data, n))
                {
                    seen.note(src, first, kind);
                }
            }
            Ok(Err(_)) => break,
            Err(_) => {
                let now = tokio::time::Instant::now();
                // Re-sent only for a facilitator that confirmed: one that
                // never does (an older one) costs a single grace.
                if seen.sent.is_some()
                    && nonces.len() < FILTER_ROUNDS
                    && now + rtt + FILTER_GRACE <= deadline
                {
                    let mut nonce = [0u8; 16];
                    rng.fill_bytes(&mut nonce);
                    let request = wire::rnsp_change_request(&nonce, wire::RNSP_CHANGE_ALL);
                    if socket.send_to(&request, target).await.is_ok() {
                        nonces.push(nonce);
                        round_end = now + rtt + FILTER_GRACE;
                        continue;
                    }
                }
                // Waited out: a changed answer the confirmation names and
                // that never came was refused (or lost twice).
                seen.complete = round_end < deadline || seen.all_in();
                break;
            }
        }
    }
    (found, seen, late)
}

/// +ciris (gap 5): probe each observer once per attempt from the session
/// socket, all at once: the mapping each saw, `None` for one that never
/// answered. Each answer must come from its observer.
pub(crate) async fn probe_observers(
    socket: &UdpSocket,
    observers: &[(SocketAddr, ProbeProtocol)],
    attempts: u32,
    wait: Duration,
) -> Vec<(SocketAddr, Option<SocketAddr>)> {
    let mut rng = rand_core::OsRng;
    let mut buf = [0u8; 576];
    let mut seen: Vec<(SocketAddr, Option<SocketAddr>)> =
        observers.iter().map(|(o, _)| (*o, None)).collect();
    for _ in 0..attempts {
        let mut pending = Vec::new();
        for (i, (observer, protocol)) in observers.iter().enumerate() {
            if seen[i].1.is_some() {
                continue;
            }
            let attempt = ProbeAttempt::new(*protocol, &mut rng);
            if socket
                .send_to(&attempt.request(), on_socket(socket, *observer))
                .await
                .is_ok()
            {
                pending.push((i, attempt));
            }
        }
        if pending.is_empty() {
            break;
        }
        let until = tokio::time::Instant::now() + wait;
        while !pending.is_empty() {
            match tokio::time::timeout_at(until, socket.recv_from(&mut buf)).await {
                Err(_) | Ok(Err(_)) => break,
                Ok(Ok((len, src))) => {
                    let hit = pending.iter().position(|(i, attempt)| {
                        canonical(src) == canonical(observers[*i].0)
                            && attempt.answer(&buf[..len]).is_some()
                    });
                    if let Some(k) = hit {
                        let (i, attempt) = pending.swap_remove(k);
                        seen[i].1 = attempt.answer(&buf[..len]);
                    }
                }
            }
        }
    }
    seen
}

/// +ciris (gap 5): this NAT's mapping as the facilitator (`first`) and the
/// observers (`answers`: observer, mapping seen) saw it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Classification {
    pub(crate) class: NatClass,
    /// An observer at another IP than the facilitator's answered in the
    /// facilitator's family.
    pub(crate) distinct_ip: bool,
    /// An observer saw the mapping on another public IP.
    pub(crate) pooled: bool,
    /// Any observer answered.
    pub(crate) answered: bool,
}

/// +ciris (gap 5): classify from the facilitator's answer and the observers'
/// (RFC 5780 4.3, main's leviculum#100 rule). A moved mapping is
/// endpoint-dependent whoever saw it (a same-IP observer sees a
/// port-dependent one); an equal one says endpoint-independent, and only an
/// observer at another IP makes that cover address-dependent mapping too
/// (`distinct_ip`). Answers in another family than the facilitator's are
/// another socket's worth of NAT and are left out.
pub(crate) fn classify_observed(
    server: SocketAddr,
    first: Option<SocketAddr>,
    answers: &[(SocketAddr, Option<SocketAddr>)],
    local: &[SocketAddr],
) -> Classification {
    let server = canonical(server);
    let same_family: Vec<(SocketAddr, SocketAddr)> = answers
        .iter()
        .filter_map(|(o, m)| m.map(|m| (canonical(*o), canonical(m))))
        .filter(|(o, _)| o.is_ipv4() == server.is_ipv4())
        .collect();
    let answered = !same_family.is_empty();
    let mut out = Classification {
        class: classify_nat(first, same_family.first().map(|(_, m)| *m), local),
        distinct_ip: false,
        pooled: false,
        answered,
    };
    let Some(first) = first.map(canonical) else {
        return out;
    };
    if out.class == NatClass::NoNat || !answered {
        return out;
    }
    out.distinct_ip = same_family.iter().any(|(o, _)| o.ip() != server.ip());
    out.pooled = same_family.iter().any(|(_, m)| m.ip() != first.ip());
    out.class = if same_family.iter().any(|(_, m)| *m != first) {
        NatClass::EndpointDependent
    } else {
        NatClass::EndpointIndependent
    };
    out
}

/// +ciris (strategy P1): `c`, completed by the NAT-type probe's verdict
/// (leviculum#100), which only ever comes from servers at two or more IPs. A
/// moved mapping seen there is an endpoint-dependent NAT whatever two ports of
/// one facilitator saw; an unmoved one makes an equal mapping hold for every
/// address. What the observers here saw for themselves is never overruled.
pub(crate) fn with_nat_type(
    mut c: Classification,
    seen: Option<leviculum_core::direct_link::NatMapping>,
) -> Classification {
    use leviculum_core::direct_link::NatMapping as M;
    let settled = c.distinct_ip || matches!(c.class, NatClass::NoNat | NatClass::EndpointDependent);
    if settled {
        return c;
    }
    match seen {
        Some(M::EndpointDependent) => {
            c.class = NatClass::EndpointDependent;
            c.distinct_ip = true;
        }
        Some(M::EndpointIndependent) => {
            c.class = NatClass::EndpointIndependent;
            c.distinct_ip = true;
        }
        Some(M::NoNat | M::Unknown(_)) | None => {}
    }
    c
}

/// +ciris (strategy R3b): whether anyone can reach this session's public
/// address: no NAT, and no firewall seen to refuse a stranger; or one mapping
/// for every destination, let through from an IP never sent to. An unproven
/// one says no: the peer would wait for a dial that cannot arrive.
pub(crate) fn open_to_all(c: Classification, filtering: NatFiltering) -> bool {
    match c.class {
        NatClass::NoNat => !matches!(
            filtering,
            NatFiltering::AddressDependent | NatFiltering::AddressAndPortDependent
        ),
        NatClass::EndpointIndependent => {
            c.distinct_ip && filtering == NatFiltering::EndpointIndependent
        }
        NatClass::EndpointDependent | NatClass::Unknown => false,
    }
}

/// +ciris (gap 5): [`decide`] on a [`Classification`]. An equal mapping seen
/// only from the facilitator's own IP does not rule out an address-dependent
/// one, so it leaves the node on its own evidence (the fallback) as no
/// observer would: in Strategy.tla only `Classify` (observers at distinct
/// IPs) replaces the own steps in `TodayB`.
pub(crate) fn decide_classified(
    c: Classification,
    steps: Option<AllocationSteps>,
) -> (Vec<u16>, bool, EdmEvidence) {
    if c.class == NatClass::EndpointIndependent && !c.distinct_ip {
        decide(NatClass::Unknown, steps)
    } else {
        decide(c.class, steps)
    }
}

/// +ciris (gap 5): the wait per attempt of an extra probe: twice the main
/// probe's round trip, at least the old fixed half-second, at most a main
/// probe's own wait. A slow uplink no longer loses its extras to a wait
/// shorter than its round trip.
pub(crate) fn extra_wait(rtt: Option<Duration>) -> Duration {
    let floor = ALLOCATION_DEADLINE / 2;
    rtt.map_or(floor, |r| (r * 2).clamp(floor, PROBE_WAIT))
}

/// +ciris: [`probe_session`] for its answer alone, as the stand-in tests ask.
#[cfg(test)]
async fn probe_first(
    socket: &UdpSocket,
    servers: &[(SocketAddr, ProbeProtocol)],
) -> io::Result<(SocketAddr, usize, ProbeStats)> {
    let far = tokio::time::Instant::now() + PROBE_WAIT * PROBE_ATTEMPTS;
    probe_session(socket, servers, far, far)
        .await
        .0
        .ok_or_else(|| io::Error::new(io::ErrorKind::TimedOut, "no facilitator answered"))
}

// Punch

/// When a new direct interface's announces are repeated, after the one on
/// registration. The peer finishes punching within about a round trip of
/// this node, and this interface acks any late punch, so the first repeat
/// normally lands; the second covers a slow peer.
const REANNOUNCE_AFTER: [Duration; 2] = [Duration::from_secs(1), Duration::from_secs(4)];

/// +ciris (CIRISEdge#1030): how long the interface of a closed direct link goes
/// on sending what is queued on it.
const CLOSE_FLUSH: Duration = Duration::from_millis(500);

/// Interval between punch frames, and the whole window. Same as rns-rs, so
/// the two ends of a mixed pair give up at about the same time.
const PUNCH_INTERVAL: Duration = Duration::from_millis(100);
const PUNCH_WINDOW: Duration =
    Duration::from_millis(leviculum_core::direct_link::session::PUNCH_WINDOW_MS);
/// +ciris: the window of an ESCALATED punch (either side advertised "b" or
/// "q", under the two-sided commit): long enough for the whole spray. Both
/// ends derive it from the same exchanged keys. Plain punches keep
/// [`PUNCH_WINDOW`], so rns-rs timing is unchanged.
pub(crate) const ESCALATED_PUNCH_WINDOW: Duration =
    Duration::from_millis(leviculum_core::direct_link::session::ESCALATED_PUNCH_WINDOW_MS);

/// What a successful punch hands on.
#[derive(Debug, PartialEq, Eq)]
pub(crate) struct Punched {
    /// Where the peer was actually seen, which a port-preserving NAT makes
    /// the address punched toward.
    pub peer: SocketAddr,
    /// Ordinary datagrams the peer sent while this end was still punching.
    /// The peer can finish first, move its link onto the new path and send
    /// at once; dropping those here would lose one-shot packets (a close,
    /// an identify) that nothing repeats (Codex review on #78). The
    /// interface delivers them before anything it reads itself.
    pub early: Vec<Vec<u8>>,
}

/// How many early datagrams a punch keeps, and how many bytes in all; a
/// peer that sends more before this end finishes is not waiting for
/// anything. Bounded by bytes, not only count, so a peer cannot pin
/// megabytes per session (Codex review on #78).
const EARLY_MAX: usize = 64;
const EARLY_MAX_BYTES: usize = 64 * 1024;
/// The largest early datagram kept. Once the peer's link is on the direct
/// path its packets are sized for `DIRECT_LINK_MTU`; anything far larger
/// is not one of them.
const EARLY_DATAGRAM_MAX: usize = 2_048;

/// Peer-reflexive addresses one punch adds to its targets, at most: where
/// the peer's punches were seen coming from, when that is none of the
/// addresses it advertised.
const PEER_REFLEXIVE_MAX: usize = 4;

/// Punch toward every address in `targets` at once until one of them is
/// proven both ways: an ack arrives FROM an address this end punched, so
/// its punch reached the peer there and the peer's answer came back over
/// the same pair (+ciris; ICE's symmetric check, RFC 8445 7.2.5.2.1), and a
/// punch from the peer has arrived from that same address and been acked,
/// so the peer can complete too. That address is the path. An ack from
/// anywhere else proves nothing about the pair this end would send on, and
/// accepting it let the two ends settle on different paths.
///
/// +ciris (pair agreement): each punch's sequence number names the target
/// it went to ([`wire::punch_seq`]). Under nomination the ack must echo the
/// index of the address it came from, so the check is really symmetric; the
/// initiator then nominates the pair it settled on, and the responder takes
/// exactly that pair instead of its own first one (RFC 8445 8.1.1, the
/// controlling agent's USE-CANDIDATE). Without nomination (rns-rs, an older
/// peer) each end settles on its own first proven address, as before.
///
/// Every punch heard is acked to where it came from, and that address is
/// punched too from then on (a peer-reflexive candidate): behind a NAT that
/// did not keep the advertised port, it is the address the peer is really
/// reachable at. `targets` is the peer's public address, then (+ciris) its
/// host candidates; the socket may be dual-stack, so addresses are compared
/// in canonical form.
///
/// The runtime calls [`punch_with`]; this is its plain form, for the tests.
#[cfg(test)]
pub(crate) async fn punch(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
) -> Option<Punched> {
    punch_with(socket, targets, &[], session, token, PunchPlan::plain())
        .await
        .map(|(p, _)| p)
}

/// +ciris — [`punch`], with the two halves of the birthday approach for a
/// peer pair where one NAT maps per destination at random. Both start only
/// after [`ESCALATE_AFTER`] (or [`BIRTHDAY_AFTER`]) with nothing heard, so a
/// pair that reaches each other at once never sprays or opens a socket more:
/// - `birthday` (this node's NAT is the random one): up to
///   [`wire::MAX_BIRTHDAY_SOCKETS`] more sockets, opened in tranches of
///   [`BIRTHDAY_TRANCHE`] every [`BIRTHDAY_TRANCHE_EVERY`] while nothing is
///   heard, each sending one punch a [`BIRTHDAY_REFRESH`] toward the peer's
///   advertised address so its own mapping stays open. The first one the
///   peer reaches becomes the punch socket for the rest of the window and is
///   returned, so the interface runs on it; every other one is closed.
/// - `spray` (the peer's NAT is the random one): also knock random ports on
///   the peer's public IP, [`SPRAY_PER_TICK`] a tick, until anything is
///   heard from it or [`wire::MAX_SPRAY_PORTS`] are used.
#[cfg(test)]
pub(crate) async fn punch_with(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    plan: PunchPlan,
) -> Option<(Punched, Option<Arc<UdpSocket>>)> {
    punch_with_counted(socket, targets, predicted, session, token, plan)
        .await
        .0
}

/// +ciris — [`punch_with`], and what the punch sent beyond plain punches
/// (for `DirectLinkEstablished` / `DirectLinkFailed`).
pub(crate) async fn punch_with_counted(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    plan: PunchPlan,
) -> (
    Option<(Punched, Option<Arc<UdpSocket>>)>,
    leviculum_core::direct_link::PunchCounts,
) {
    let mut esc = Escalation::new(
        knock_budget(),
        plan.pair,
        plan.identity,
        plan.escalate,
        plan.birthday_after,
    );
    esc.nomination_secret = plan.nomination_secret;
    let spray: Option<SprayPorts> = (plan.spray && plan.escalate).then(|| {
        let mut rng = rand_core::OsRng;
        Box::new(move || spray_port(&mut rng)) as SprayPorts
    });
    let predicted: &[SocketAddr] = if plan.escalate { predicted } else { &[] };
    let extras = (plan.birthday && plan.escalate).then_some(Extras::Open);
    punch_with_ports_counted(
        socket,
        extras,
        targets,
        predicted,
        session,
        token,
        spray,
        &esc,
        PunchShape {
            window: plan.window,
            nomination: plan.nomination,
            listen_hold: plan.listen_hold,
            head_start: plan.head_start,
        },
    )
    .await
}

/// +ciris: what a punch may do beyond punching its targets.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PunchPlan {
    /// This node's NAT is random (two-observer or own-evidence): hold
    /// birthday sockets open once silent past `birthday_after`.
    pub(crate) birthday: bool,
    /// The peer hinted its NAT is random ("b"): knock random ports on its
    /// IP once silent past ESCALATE_AFTER.
    pub(crate) spray: bool,
    /// The policy gate: only a node answering identified peers escalates.
    pub(crate) escalate: bool,
    /// The budget's pair key (the link).
    pub(crate) pair: [u8; 16],
    /// The peer's identity, when known: the pair allowance is kept for it
    /// too (fourth review B).
    pub(crate) identity: Option<[u8; 16]>,
    /// When the birthday phase may open: BIRTHDAY_AFTER on two-observer
    /// evidence, ESCALATE_AFTER on own evidence alone (Eric's fallback).
    pub(crate) birthday_after: Duration,
    /// [`PUNCH_WINDOW`], or [`ESCALATED_PUNCH_WINDOW`] when both ends
    /// agreed the punch is escalated.
    pub(crate) window: Duration,
    /// Pair agreement (see [`punch`]): `Initiator` nominates, `Responder`
    /// settles on the nomination, `None` settles on its own.
    pub(crate) nomination: Option<Role>,
    /// The secret a nomination proves (it came over the encrypted link).
    pub(crate) nomination_secret: Option<wire::NominationSecret>,
    /// +ciris (gap 1): connection reversal, this side listening: for this
    /// long it punches only sources it heard from (and escalates no
    /// sooner). Zero: punch every target from the start.
    pub(crate) listen_hold: Duration,
    /// +ciris (strategy order): see [`HeadStart`].
    pub(crate) head_start: HeadStart,
}

impl PunchPlan {
    /// Punch the targets, nothing more.
    #[cfg(test)]
    pub(crate) fn plain() -> Self {
        PunchPlan {
            birthday: false,
            spray: false,
            escalate: false,
            pair: [0u8; 16],
            identity: None,
            birthday_after: BIRTHDAY_AFTER,
            window: PUNCH_WINDOW,
            nomination: None,
            nomination_secret: None,
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        }
    }
}

/// +ciris: how long a punch runs and how it settles.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PunchShape {
    pub(crate) window: Duration,
    pub(crate) nomination: Option<Role>,
    /// +ciris (gap 1): see [`PunchPlan::listen_hold`].
    pub(crate) listen_hold: Duration,
    /// +ciris (strategy order): see [`HeadStart`].
    pub(crate) head_start: HeadStart,
}

/// +ciris (strategy order): the better kinds of address go first.
/// `Strategy.tla`'s `Row` tries the same network (R1), then IPv6 (R2), then the
/// public address (R3 to R7), because a path inside the home, or one with no
/// translator on it, is shorter, needs no keepalive to hold a mapping open and
/// survives the router's restart. Punched all at once, whichever answered
/// first became the path, often the way out through the router and back.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct HeadStart {
    /// How long each kind is punched alone; zero: no order.
    pub(crate) each: Duration,
    /// This end has a global IPv6 address too: without one the peer's is no
    /// path, and waiting on it would cost the head start for nothing.
    pub(crate) own_v6: bool,
}

impl HeadStart {
    /// Every target from the start.
    #[cfg(test)]
    pub(crate) const NONE: HeadStart = HeadStart {
        each: Duration::ZERO,
        own_v6: false,
    };
}

/// +ciris (strategy order): what kind of path a target is.
#[derive(Debug, Clone, Copy, PartialEq, Eq, PartialOrd, Ord)]
enum Kind {
    /// The peer's address on the network both ends are on.
    SameNetwork,
    /// The peer's global IPv6 address.
    Ipv6,
    /// Its public or router-mapped address, and every source learned on the
    /// way.
    Public,
}

/// +ciris (strategy order): when each kind of target is first punched.
#[derive(Debug, Clone)]
pub(crate) struct Order {
    /// The peer's advertised addresses, as [`alloc_targets`] lists them.
    kinds: Vec<(SocketAddr, Kind)>,
    ipv6_from: tokio::time::Instant,
    public_from: tokio::time::Instant,
    /// Both ends have an IPv6 address.
    ipv6: bool,
}

/// +ciris (leviculum#121): how long a proven pair on the public address waits
/// for one over IPv6 before it is nominated: RFC 8305's connection attempt
/// delay.
const HAPPY_EYEBALLS: Duration = Duration::from_millis(250);

impl Order {
    fn new(targets: &[SocketAddr], head: HeadStart, now: tokio::time::Instant) -> Order {
        let kinds: Vec<(SocketAddr, Kind)> = targets
            .iter()
            .enumerate()
            .map(|(i, t)| {
                let a = canonical(*t);
                let kind = match a.ip() {
                    IpAddr::V6(ip) if leviculum_core::direct_link::session::is_global_v6(&ip) => {
                        Kind::Ipv6
                    }
                    // The first target is the address the peer's facilitator
                    // saw, a private one only where no NAT stands between.
                    IpAddr::V4(ip) if i > 0 && is_inside_v4(ip) => Kind::SameNetwork,
                    _ => Kind::Public,
                };
                (a, kind)
            })
            .collect();
        let has = |k: Kind| kinds.iter().any(|(_, x)| *x == k);
        let mut from = now;
        if has(Kind::SameNetwork) {
            from += head.each;
        }
        let ipv6_from = from;
        let ipv6 = has(Kind::Ipv6) && head.own_v6;
        if ipv6 {
            from += head.each;
        }
        Order {
            kinds,
            ipv6_from,
            public_from: from,
            ipv6,
        }
    }

    /// `targets` with their indices, in the order one round sends to them.
    fn round<'a>(&self, targets: &'a [SocketAddr]) -> Vec<(usize, &'a SocketAddr)> {
        let mut round: Vec<_> = targets.iter().enumerate().collect();
        round.sort_by_key(|(_, target)| self.kind(**target));
        round
    }

    /// +ciris (leviculum#121): which of the `proven` pairs the initiator
    /// nominates `now`, the first of them proven at `since`. The best kind
    /// wins; the public address only once a possible IPv6 pair had its turn and
    /// [`HAPPY_EYEBALLS`] more than it: the peer may have started earlier, and
    /// an IPv6 firewall drops what comes before this end's own first punch.
    fn choose(
        &self,
        proven: impl Iterator<Item = SocketAddr>,
        since: tokio::time::Instant,
        now: tokio::time::Instant,
    ) -> Option<SocketAddr> {
        let best = proven.min_by_key(|path| self.kind(*path))?;
        let waits = self.ipv6 && self.kind(best) == Kind::Public;
        let until = self.public_from.max(since + HAPPY_EYEBALLS);
        (!waits || now >= until).then_some(best)
    }

    fn kind(&self, target: SocketAddr) -> Kind {
        self.kinds
            .iter()
            .find(|(a, _)| *a == target)
            .map_or(Kind::Public, |(_, k)| *k)
    }

    /// Whether `target`'s turn has come.
    fn due(&self, target: SocketAddr, now: tokio::time::Instant) -> bool {
        match self.kind(target) {
            Kind::SameNetwork => true,
            Kind::Ipv6 => now >= self.ipv6_from,
            Kind::Public => now >= self.public_from,
        }
    }
}

/// +ciris: an IPv4 address used inside a network: private, link-local, a
/// carrier's shared space, or this machine's own.
fn is_inside_v4(ip: std::net::Ipv4Addr) -> bool {
    let o = ip.octets();
    ip.is_loopback()
        || ip.is_private()
        || ip.is_link_local()
        || (o[0] == 100 && (64..128).contains(&o[1]))
}

impl PunchShape {
    /// The plain window, each end settling on its own.
    #[cfg(test)]
    pub(crate) fn plain() -> Self {
        PunchShape {
            window: PUNCH_WINDOW,
            nomination: None,
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        }
    }
}

/// +ciris (review item 2): every escalated send (a knock to a predicted or
/// random port, a birthday socket's punch) passes here: the policy gate, the
/// pair's allowance (decided once per punch, at its first escalated send),
/// then the target's volume and the global ceiling, per datagram.
#[derive(Clone)]
pub(crate) struct Escalation {
    budget: &'static KnockBudget,
    pair: [u8; 16],
    identity: Option<[u8; 16]>,
    allowed: bool,
    pub(crate) birthday_after: Duration,
    /// `None` until the first escalated send; then whether the pair's
    /// allowance granted this punch.
    granted: Arc<std::sync::Mutex<Option<bool>>>,
    /// Birthday sockets this punch holds open right now: its rate need is
    /// budgeted by these, not by the cap (Eric's condition on the ramp).
    pub(crate) open: Arc<std::sync::atomic::AtomicUsize>,
    /// +ciris (pair agreement): the nomination secret, from the encrypted
    /// link, carried with the punch's other context: the initiator proves it
    /// in each nomination, the responder takes only a nomination that does.
    pub(crate) nomination_secret: Option<wire::NominationSecret>,
}

impl Escalation {
    pub(crate) fn new(
        budget: &'static KnockBudget,
        pair: [u8; 16],
        identity: Option<[u8; 16]>,
        allowed: bool,
        birthday_after: Duration,
    ) -> Self {
        Escalation {
            budget,
            pair,
            identity,
            allowed,
            birthday_after,
            granted: Arc::new(std::sync::Mutex::new(None)),
            open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            nomination_secret: None,
        }
    }

    /// Is this punch granted its pair's allowance? Decided once, at the
    /// first ask (a send, or the birthday phase before it binds anything:
    /// third review N1b).
    pub(crate) fn grant(&self) -> bool {
        if !self.allowed {
            return false;
        }
        let mut g = self.granted.lock().unwrap_or_else(|e| e.into_inner());
        match *g {
            Some(ok) => ok,
            None => {
                let ok = self
                    .budget
                    .escalate(self.pair, self.identity, std::time::Instant::now());
                *g = Some(ok);
                ok
            }
        }
    }

    /// The datagrams a second this punch needs now: a spray's rate, and
    /// one refresh per open birthday socket per [`BIRTHDAY_REFRESH`].
    fn need_pps(&self) -> u32 {
        let open = self.open.load(std::sync::atomic::Ordering::Relaxed) as u32;
        SPRAY_PPS + open * BIRTHDAY_REFRESHES_PER_SEC
    }

    /// May one escalated datagram go to `ip` now?
    pub(crate) fn send(&self, ip: std::net::IpAddr) -> bool {
        self.grant()
            && self
                .budget
                .take(self.pair, ip, std::time::Instant::now(), self.need_pps())
    }

    /// Whether the pair's allowance refused this punch.
    #[cfg(test)]
    pub(crate) fn refused(&self) -> bool {
        *self.granted.lock().unwrap_or_else(|e| e.into_inner()) == Some(false)
    }

    pub(crate) fn allowed(&self) -> bool {
        self.allowed
    }
}

/// +ciris (review item 2): escalations one link, and one peer identity, may
/// start per [`BUDGET_WINDOW`], whatever target they spray: a retry after a
/// birthday miss escalates again within these.
pub(crate) const PAIR_ESCALATIONS: usize = 3;
/// +ciris (review item 2): the budget's window.
pub(crate) const BUDGET_WINDOW: Duration = Duration::from_secs(300);
/// Random ports knocked a second (the spray's pacing).
pub(crate) const SPRAY_PPS: u32 = SPRAY_PER_TICK as u32 * 10;
/// One birthday socket's punches a second.
pub(crate) const BIRTHDAY_REFRESHES_PER_SEC: u32 = 2;
/// Birthday punches one session sends at most: every socket, every
/// BIRTHDAY_REFRESH, for a whole escalated window.
pub(crate) const BIRTHDAY_SENDS_MAX: u32 = wire::MAX_BIRTHDAY_SOCKETS as u32
    * BIRTHDAY_REFRESHES_PER_SEC
    * (leviculum_core::direct_link::session::ESCALATED_PUNCH_WINDOW_MS / 1_000) as u32;
/// Knocks to predicted ports one session sends at most: each, every tick,
/// for a whole escalated window.
pub(crate) const PREDICTED_SENDS_MAX: u32 = wire::MAX_PREDICTED_PORTS as u32
    * (leviculum_core::direct_link::session::ESCALATED_PUNCH_WINDOW_MS / 100) as u32;
/// Escalated datagrams one escalation sends at most: the spray, the
/// predicted knocks and the birthday punches.
pub(crate) const ESCALATION_SENDS: u32 =
    wire::MAX_SPRAY_PORTS as u32 + PREDICTED_SENDS_MAX + BIRTHDAY_SENDS_MAX;
/// +ciris (third review, B): escalated datagrams one PAIR may send one target
/// per window: its own three escalations.
pub(crate) const PAIR_TARGET_VOLUME: u32 = PAIR_ESCALATIONS as u32 * ESCALATION_SENDS;
/// +ciris (review item 2, third review B): escalated datagrams one target (an
/// IPv4 address, an IPv6 /64) may receive per window from this process, all
/// pairs together: a ceiling over the pairs' shares, so no one pair can
/// exhaust a shared (CGNAT) address for the others.
pub(crate) const TARGET_VOLUME: u32 = 2 * PAIR_TARGET_VOLUME;
/// One escalation at its peak: the spray and every birthday socket open
/// (both ends random), 320 + 512 a second.
pub(crate) const PAIR_FULL_PPS: u32 =
    SPRAY_PPS + wire::MAX_BIRTHDAY_SOCKETS as u32 * BIRTHDAY_REFRESHES_PER_SEC;
/// +ciris (review item 2): escalated datagrams per second the whole process
/// may send: two concurrent escalations at their peak (2 x 832).
pub(crate) const ESCALATED_GLOBAL_PPS: u32 = 2 * PAIR_FULL_PPS;
/// How recently a pair must have sent to count as active for the fair share.
const ACTIVE_PAIR: Duration = Duration::from_secs(2);

/// A budget key: an IPv4 address, or an IPv6 /64 (one subscriber's prefix).
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) enum Target {
    V4([u8; 4]),
    V6([u8; 8]),
}

impl Target {
    pub(crate) fn of(ip: std::net::IpAddr) -> Self {
        match ip {
            std::net::IpAddr::V4(v4) => Target::V4(v4.octets()),
            std::net::IpAddr::V6(v6) => match v6.to_ipv4_mapped() {
                Some(v4) => Target::V4(v4.octets()),
                None => {
                    let mut p = [0u8; 8];
                    p.copy_from_slice(&v6.octets()[..8]);
                    Target::V6(p)
                }
            },
        }
    }
}

/// +ciris (fourth review B): whose allowance an escalation spends: the
/// link's, and the peer identity's when it identified itself.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
enum AllowanceKey {
    Link([u8; 16]),
    Identity([u8; 16]),
}

/// +ciris (third review, item 2): a count over a sliding [`BUDGET_WINDOW`],
/// two buckets: the previous window's count weighted by how much of it is
/// still inside, plus the current one's (no 2x burst at a boundary).
#[derive(Debug, Clone, Copy)]
struct Sliding {
    start: std::time::Instant,
    cur: u32,
    prev: u32,
}

impl Sliding {
    fn new(now: std::time::Instant) -> Self {
        Sliding {
            start: now,
            cur: 0,
            prev: 0,
        }
    }

    fn roll(&mut self, now: std::time::Instant) {
        let gone = now.saturating_duration_since(self.start);
        if gone >= 2 * BUDGET_WINDOW {
            *self = Sliding::new(now);
        } else if gone >= BUDGET_WINDOW {
            self.prev = self.cur;
            self.cur = 0;
            self.start += BUDGET_WINDOW;
        }
    }

    fn estimate(&mut self, now: std::time::Instant) -> f64 {
        self.roll(now);
        let into = now.saturating_duration_since(self.start).as_secs_f64();
        let left = (1.0 - into / BUDGET_WINDOW.as_secs_f64()).max(0.0);
        f64::from(self.prev) * left + f64::from(self.cur)
    }

    fn idle(&self, now: std::time::Instant) -> bool {
        now.saturating_duration_since(self.start) >= 2 * BUDGET_WINDOW
    }
}

/// A token bucket: `rate` a second, `rate` deep.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    tokens: f64,
    at: std::time::Instant,
}

impl Bucket {
    fn take(&mut self, rate: f64, now: std::time::Instant) -> bool {
        let gained = now.saturating_duration_since(self.at).as_secs_f64() * rate;
        self.tokens = (self.tokens + gained).min(rate);
        self.at = now;
        if self.tokens >= 1.0 {
            self.tokens -= 1.0;
            true
        } else {
            false
        }
    }
}

/// +ciris: the process-wide budget for escalated sends (review item 2,
/// third review B, N3).
pub(crate) struct KnockBudget {
    inner: std::sync::Mutex<KnockBudgetInner>,
}

struct KnockBudgetInner {
    /// Escalations started per link and per peer identity, with when.
    allowances: HashMap<AllowanceKey, Vec<std::time::Instant>>,
    /// Datagrams per target, all pairs (the ceiling).
    volume: HashMap<Target, Sliding>,
    /// Datagrams per (pair, target): each pair's share of a target.
    pair_volume: HashMap<([u8; 16], Target), Sliding>,
    /// Each pair's rate bucket: a fair share of the global ceiling.
    pair_rate: HashMap<[u8; 16], Bucket>,
    global: Bucket,
}

impl KnockBudget {
    pub(crate) fn new() -> Self {
        KnockBudget {
            inner: std::sync::Mutex::new(KnockBudgetInner {
                allowances: HashMap::new(),
                volume: HashMap::new(),
                pair_volume: HashMap::new(),
                pair_rate: HashMap::new(),
                global: Bucket {
                    tokens: f64::from(ESCALATED_GLOBAL_PPS),
                    at: std::time::Instant::now(),
                },
            }),
        }
    }

    /// May the pair (the link `pair`, and the peer `identity` when known)
    /// start an escalation now? Both allowances must have room; both are
    /// spent if so.
    pub(crate) fn escalate(
        &self,
        pair: [u8; 16],
        identity: Option<[u8; 16]>,
        now: std::time::Instant,
    ) -> bool {
        let mut b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        b.allowances.retain(|_, starts| {
            starts.retain(|at| now.saturating_duration_since(*at) < BUDGET_WINDOW);
            !starts.is_empty()
        });
        let keys: Vec<AllowanceKey> = core::iter::once(AllowanceKey::Link(pair))
            .chain(identity.map(AllowanceKey::Identity))
            .collect();
        let full = keys.iter().any(|k| {
            b.allowances
                .get(k)
                .is_some_and(|starts| starts.len() >= PAIR_ESCALATIONS)
        });
        if full {
            return false;
        }
        for k in keys {
            b.allowances.entry(k).or_default().push(now);
        }
        true
    }

    /// One escalated datagram from `pair` toward `ip`: the pair's share of
    /// the target, the target's ceiling, the pair's fair share of the global
    /// rate (never below `need_pps`, what the pair has open, up to the whole
    /// ceiling), then the global ceiling.
    pub(crate) fn take(
        &self,
        pair: [u8; 16],
        ip: std::net::IpAddr,
        now: std::time::Instant,
        need_pps: u32,
    ) -> bool {
        let mut b = self.inner.lock().unwrap_or_else(|e| e.into_inner());
        // Prune what nothing refers to any more (third review, item 2).
        b.volume.retain(|_, w| !w.idle(now));
        b.pair_volume.retain(|_, w| !w.idle(now));
        b.pair_rate
            .retain(|_, k| now.saturating_duration_since(k.at) < BUDGET_WINDOW);
        let key = Target::of(ip);
        let pk = (pair, key);
        if b.pair_volume
            .entry(pk)
            .or_insert_with(|| Sliding::new(now))
            .estimate(now)
            >= f64::from(PAIR_TARGET_VOLUME)
        {
            return false;
        }
        if b.volume
            .entry(key)
            .or_insert_with(|| Sliding::new(now))
            .estimate(now)
            >= f64::from(TARGET_VOLUME)
        {
            return false;
        }
        let active = b
            .pair_rate
            .iter()
            .filter(|(p, k)| **p != pair && now.saturating_duration_since(k.at) < ACTIVE_PAIR)
            .count()
            + 1;
        let share = (f64::from(ESCALATED_GLOBAL_PPS) / active as f64)
            .max(f64::from(need_pps))
            .min(f64::from(ESCALATED_GLOBAL_PPS));
        // A new pair's bucket starts full at its share.
        let mine = b.pair_rate.entry(pair).or_insert(Bucket {
            tokens: share,
            at: now,
        });
        if !mine.take(share, now) {
            return false;
        }
        if !b.global.take(f64::from(ESCALATED_GLOBAL_PPS), now) {
            return false;
        }
        if let Some(w) = b.pair_volume.get_mut(&pk) {
            w.cur += 1;
        }
        if let Some(w) = b.volume.get_mut(&key) {
            w.cur += 1;
        }
        true
    }
}

/// The process's budget for escalated sends.
pub(crate) fn knock_budget() -> &'static KnockBudget {
    static BUDGET: std::sync::OnceLock<KnockBudget> = std::sync::OnceLock::new();
    BUDGET.get_or_init(KnockBudget::new)
}

/// +ciris: birthday sockets the whole process may hold at once, all
/// sessions together: two sessions' full sets. A third concurrent session
/// gets what is left, and punches on its session socket whatever it gets.
pub(crate) const PROCESS_BIRTHDAY_SOCKETS: usize = 2 * wire::MAX_BIRTHDAY_SOCKETS;

/// +ciris (review item 3): the process-wide count of birthday sockets.
pub(crate) fn birthday_permits() -> &'static Arc<tokio::sync::Semaphore> {
    static PERMITS: std::sync::OnceLock<Arc<tokio::sync::Semaphore>> = std::sync::OnceLock::new();
    PERMITS.get_or_init(|| Arc::new(tokio::sync::Semaphore::new(PROCESS_BIRTHDAY_SOCKETS)))
}

/// Where a spray draws its ports: random in production, fixed in tests.
pub(crate) type SprayPorts = Box<dyn FnMut() -> u16 + Send>;

/// Where a punch from behind a random NAT gets its birthday sockets.
pub(crate) enum Extras {
    /// Bind them, tranche by tranche, when they are needed.
    Open,
    /// The same, against a semaphore of the test's own.
    #[cfg(test)]
    OpenFrom(Arc<tokio::sync::Semaphore>),
    /// These, already bound, all in the first tranche (tests).
    #[cfg(test)]
    Given(Vec<Arc<UdpSocket>>),
}

/// [`punch_with`], with the spray's port source and the birthday sockets
/// given.
#[cfg(test)]
#[allow(clippy::too_many_arguments)]
pub(crate) async fn punch_with_ports(
    socket: &UdpSocket,
    extras: Option<Extras>,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    spray: Option<SprayPorts>,
    esc: &Escalation,
    shape: PunchShape,
) -> Option<(Punched, Option<Arc<UdpSocket>>)> {
    punch_with_ports_counted(
        socket, extras, targets, predicted, session, token, spray, esc, shape,
    )
    .await
    .0
}

/// +ciris — [`punch_with_ports`], and the punch's [`PunchDiag::counts`].
#[allow(clippy::too_many_arguments)]
pub(crate) async fn punch_with_ports_counted(
    socket: &UdpSocket,
    extras: Option<Extras>,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    spray: Option<SprayPorts>,
    esc: &Escalation,
    shape: PunchShape,
) -> (
    Option<(Punched, Option<Arc<UdpSocket>>)>,
    leviculum_core::direct_link::PunchCounts,
) {
    let mut diag = PunchDiag::new(targets, predicted, *session);
    diag.escalation = Some(Arc::clone(&esc.granted));
    diag.escalation_allowed = esc.allowed();
    diag.window_ms = shape.window.as_millis() as u64;
    diag.nomination = shape.nomination;
    let now = tokio::time::Instant::now();
    // +ciris (pair agreement): a responder waiting on a nomination waits
    // NOMINATION_GRACE past its window, so an initiator that proves a pair
    // in its last moments still gets its nomination through (it nominates
    // for as long, see punch_inner).
    let grace = if shape.nomination == Some(Role::Responder) {
        NOMINATION_GRACE
    } else {
        Duration::ZERO
    };
    let deadline = now + punch_span(shape.window) + grace;
    // +ciris (strategy order): the clocks of the public address (the hold and
    // the escalation's silence) start when it is first punched: before that
    // its silence says nothing.
    let order = Order::new(targets, shape.head_start, now);
    let public_from = order.public_from;
    diag.order = Some(order);
    let mut esc = esc.clone();
    esc.birthday_after += public_from.saturating_duration_since(now);
    let esc = &esc;
    // +ciris (gap 1): a reversal listener escalates no sooner than its hold
    // ends: until then the peer is dialling an address that should work.
    let escalate_at = public_from + ESCALATE_AFTER.max(shape.listen_hold);
    if !shape.listen_hold.is_zero() {
        diag.listen_until = Some(public_from + shape.listen_hold);
    }
    let result = match extras {
        None => punch_inner(
            socket,
            targets,
            predicted,
            session,
            token,
            &mut diag,
            deadline,
            escalate_at,
            spray,
            None,
            esc,
            shape.nomination,
        )
        .await
        .map(|p| (p, None)),
        Some(extras) => {
            punch_birthday(
                socket,
                extras,
                targets,
                predicted,
                session,
                token,
                &mut diag,
                deadline,
                escalate_at,
                spray,
                esc,
                shape.nomination,
            )
            .await
        }
    };
    diag.finish(if result.is_some() {
        "punched"
    } else {
        "window_expired"
    });
    (result, diag.counts())
}

/// Random ports knocked on the peer's IP per punch tick (see [`punch_with`]):
/// 320 a second, so [`wire::MAX_SPRAY_PORTS`] (1,750) take about 5.5 s and,
/// started at [`ESCALATE_AFTER`], end by about 7 s, inside
/// [`ESCALATED_PUNCH_WINDOW`] with room for a start skew of up to
/// RESPONDER_START_DELAY_MAX and the birthday side's next refresh.
pub(crate) const SPRAY_PER_TICK: usize = 32;

/// +ciris (review pass 5, item 2): sources one socket remembers having
/// acked, for nominations; a punch has at most PUNCH_TARGETS_MAX targets.
const ACKED_SOURCES_MAX: usize = wire::PUNCH_TARGETS_MAX;

/// +ciris (review 6 finding 7): remember `src` as a source this socket
/// acked, at most [`ACKED_SOURCES_MAX`]. The list is what a nomination is
/// taken from, and an observer holding the cleartext token could fill it
/// from distinct ports before the genuine peer's first punch arrived, so
/// that every proven nomination was refused. When full, a source from one
/// of the `preferred` IPs (the peer's own: its advertised candidates, or
/// the peer's IP for a birthday socket) takes the place of the oldest that
/// is not from one; an unpreferred source never displaces anything. An
/// observer elsewhere can then delay nothing; one behind the peer's own
/// IP (its NAT) is the limit, stated in nomination.md.
fn remember_acked(list: &mut Vec<SocketAddr>, src: SocketAddr, preferred: &[IpAddr]) {
    if list.contains(&src) {
        return;
    }
    if list.len() < ACKED_SOURCES_MAX {
        list.push(src);
        return;
    }
    if preferred.contains(&src.ip()) {
        if let Some(pos) = list.iter().position(|a| !preferred.contains(&a.ip())) {
            list.remove(pos);
            list.push(src);
        }
    }
}

/// +ciris (review pass 5, item 3): how long the punch itself may run in a
/// `window`: the path-MTU probe that follows a success runs inside the same
/// window, so the verdict is in by its end and no wait an older peer shares
/// grows.
pub(crate) fn punch_span(window: Duration) -> Duration {
    window.saturating_sub(MTU_PROBE_WINDOW)
}

/// +ciris (pair agreement): how long past its window a responder waits for a
/// nomination, and an initiator that settled keeps nominating. Inside both
/// sessions' punch waits (core `Session`), which add it where nomination is
/// in force.
pub(crate) const NOMINATION_GRACE: Duration =
    Duration::from_millis(leviculum_core::direct_link::session::NOMINATION_GRACE_MS);

/// How long a punch hears nothing before it punches the peer's predicted
/// ports and sprays: a pair that reaches each other does so well inside it
/// (7 to 567 ms in every clean live sample), so it never does either.
pub(crate) const ESCALATE_AFTER: Duration = Duration::from_millis(1_500);

/// How long a punch from behind a random NAT hears nothing before it opens
/// its birthday sockets: before the peer starts spraying, so each mapping is
/// open when the spray arrives.
pub(crate) const BIRTHDAY_AFTER: Duration = Duration::from_millis(1_000);

/// +ciris: birthday sockets opened at a time. The first tranche opens at
/// the birthday gate, the next every [`BIRTHDAY_TRANCHE_EVERY`] while
/// nothing is heard, up to [`wire::MAX_BIRTHDAY_SOCKETS`] (four tranches):
/// a pair that meets early never holds the full set.
pub(crate) const BIRTHDAY_TRANCHE: usize = 64;
pub(crate) const BIRTHDAY_TRANCHE_EVERY: Duration = Duration::from_millis(500);

/// How often each birthday socket repeats its punch toward the peer. With
/// the knock fix the peer's knock only opens its filter, and the next of
/// these punches is what gets through, so this is the added latency.
const BIRTHDAY_REFRESH: Duration = Duration::from_millis(500);

/// How a birthday punch ended, before the diag is free to be written.
enum BirthdayEnd {
    Primary(Option<Punched>),
    Hit {
        index: usize,
        src: SocketAddr,
        seq: Option<u32>,
    },
}

/// +ciris: the birthday sockets of one punch, as they are opened.
struct BirthdaySet {
    opened: Vec<Arc<UdpSocket>>,
    permits: Vec<Option<tokio::sync::OwnedSemaphorePermit>>,
    tasks: Vec<AbortOnDrop>,
    /// Tranches opened so far.
    tranches: usize,
    /// A bind or send failed: the host (or a carrier NAT's per-subscriber
    /// port quota) has no more; nothing more is opened.
    quota: Arc<std::sync::atomic::AtomicBool>,
    /// The set is all there will be (tests hand one in whole).
    #[cfg(test)]
    closed: bool,
}

impl BirthdaySet {
    fn new() -> Self {
        BirthdaySet {
            opened: Vec::new(),
            permits: Vec::new(),
            tasks: Vec::new(),
            tranches: 0,
            quota: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            #[cfg(test)]
            closed: false,
        }
    }

    fn full(&self) -> bool {
        #[cfg(test)]
        if self.closed {
            return true;
        }
        self.opened.len() >= wire::MAX_BIRTHDAY_SOCKETS
            || self.quota.load(std::sync::atomic::Ordering::Relaxed)
    }

    /// Start a task for each socket from `from` on.
    #[allow(clippy::too_many_arguments)]
    fn spawn_from(
        &mut self,
        from: usize,
        peer: SocketAddr,
        hit_tx: &mpsc::Sender<(usize, SocketAddr, Option<u32>)>,
        session: &SessionId,
        token: &[u8; 32],
        esc: &Escalation,
        ack_all: bool,
    ) {
        for index in from..self.opened.len() {
            self.tasks.push(birthday_task(
                index,
                Arc::clone(&self.opened[index]),
                peer,
                hit_tx.clone(),
                *session,
                *token,
                esc.clone(),
                Arc::clone(&self.quota),
                ack_all,
            ));
        }
        esc.open
            .store(self.opened.len(), std::sync::atomic::Ordering::Relaxed);
    }
}

/// Punch from `socket`; past [`BIRTHDAY_AFTER`] with nothing heard, hold
/// birthday sockets open too, tranche by tranche, and switch to the first
/// one the peer reaches.
#[allow(clippy::too_many_arguments)]
async fn punch_birthday(
    socket: &UdpSocket,
    extras: Extras,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    diag: &mut PunchDiag,
    deadline: tokio::time::Instant,
    escalate_at: tokio::time::Instant,
    spray: Option<SprayPorts>,
    esc: &Escalation,
    nomination: Option<Role>,
) -> Option<(Punched, Option<Arc<UdpSocket>>)> {
    let peer = canonical(*targets.first()?);
    let mut set = BirthdaySet::new();
    // Written as the sockets are bound, while `diag` is lent to the primary
    // punch, so a punch the peer's REJECT aborts still logs them.
    let open_count = Arc::clone(&diag.birthday_open);
    let tranche_count = Arc::clone(&diag.birthday_tranches);
    // The set's quota flag IS the diag's, so a punch the session aborts
    // still logs that the ramp hit it.
    set.quota = Arc::clone(&diag.birthday_quota);
    // Set by the session socket's punch the moment it hears the peer, before
    // its ack leaves; read here on every birthday hit.
    let primary_heard = Arc::clone(&diag.primary_heard);
    // Set once one of the session socket's punches is acked: its packets
    // reach the peer. Until then this NAT's mapping is what is in the way,
    // heard or not, and the birthday sockets are what helps (strategy
    // model: "heard, never acked" used to suppress them).
    let primary_acked = Arc::clone(&diag.primary_acked);
    let acked =
        |a: &Arc<std::sync::atomic::AtomicBool>| a.load(std::sync::atomic::Ordering::SeqCst);
    let mut ignored = 0usize;
    let end = {
        let primary = punch_inner(
            socket,
            targets,
            predicted,
            session,
            token,
            diag,
            deadline,
            escalate_at,
            spray,
            None,
            esc,
            nomination,
        );
        tokio::pin!(primary);
        // BIRTHDAY_AFTER on two-observer evidence; ESCALATE_AFTER when the
        // only evidence is our own (silence and random steps).
        let early = tokio::select! {
            r = &mut primary => Some(r),
            _ = tokio::time::sleep(esc.birthday_after) => None,
        };
        match early {
            Some(r) => BirthdayEnd::Primary(r),
            // Acked already at the gate (the session socket's mapping
            // works), not allowed to escalate (the trust gate), or the
            // pair's allowance refused before anything is bound (third
            // review N1b): nothing to open.
            None if acked(&primary_acked) || !esc.grant() => {
                BirthdayEnd::Primary((&mut primary).await)
            }
            None => {
                let permits = match &extras {
                    #[cfg(test)]
                    Extras::OpenFrom(sem) => Arc::clone(sem),
                    _ => Arc::clone(birthday_permits()),
                };
                let mut given: Option<Vec<Arc<UdpSocket>>> = match extras {
                    Extras::Open => None,
                    #[cfg(test)]
                    Extras::OpenFrom(_) => None,
                    #[cfg(test)]
                    Extras::Given(given) => Some(given),
                };
                let (hit_tx, mut hit_rx) = mpsc::channel::<(usize, SocketAddr, Option<u32>)>(1);
                let mut next_tranche = tokio::time::interval(BIRTHDAY_TRANCHE_EVERY);
                next_tranche.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
                let end = loop {
                    tokio::select! {
                        r = &mut primary => break BirthdayEnd::Primary(r),
                        // The first tick fires at once: the first tranche.
                        _ = next_tranche.tick(), if !set.full() && !acked(&primary_acked) =>
                        {
                            // The guard was read when this select began; a
                            // send may have failed (or the peer been heard)
                            // while it waited for the tick: read it again.
                            if set.full() || acked(&primary_acked) {
                                continue;
                            }
                            let from = set.opened.len();
                            match given.take() {
                                Some(g) => {
                                    let n = g.len().min(wire::MAX_BIRTHDAY_SOCKETS);
                                    set.opened.extend(g.into_iter().take(n));
                                    set.permits.extend((0..n).map(|_| None));
                                    // Given sockets are the whole set.
                                    #[cfg(test)]
                                    {
                                        set.closed = true;
                                    }
                                }
                                None => open_tranche(&mut set, peer, &permits).await,
                            }
                            if set.opened.len() > from {
                                set.tranches += 1;
                            }
                            set.spawn_from(
                                from,
                                peer,
                                &hit_tx,
                                session,
                                token,
                                esc,
                                nomination == Some(Role::Responder),
                            );
                            open_count.store(set.opened.len(), std::sync::atomic::Ordering::Relaxed);
                            tranche_count.store(set.tranches, std::sync::atomic::Ordering::Relaxed);
                            if set.opened.is_empty() {
                                // Nothing could be opened: the session
                                // socket punches on alone.
                                break BirthdayEnd::Primary((&mut primary).await);
                            }
                        }
                        hit = hit_rx.recv() => match hit {
                            // Whether this hit may take the punch off the
                            // session socket (docs/direct_link/nomination.md):
                            // - no nomination: only while the session socket
                            //   has heard nothing, or the peer may settle on
                            //   it and the ends split (the TLA+ model);
                            // - the initiator: while nothing it sent from the
                            //   session socket is acked; it nominates, so the
                            //   peer follows wherever it goes;
                            // - the responder: only a nomination, which its
                            //   birthday tasks alone report (they ack every
                            //   other punch and keep listening).
                            Some((_, _, seq)) if !may_switch(
                                nomination,
                                acked(&primary_heard),
                                acked(&primary_acked),
                                seq.is_some(),
                            ) => {
                                ignored += 1;
                            }
                            Some((index, src, seq)) => break BirthdayEnd::Hit { index, src, seq },
                            // Unreachable while `hit_tx` lives here.
                            None => break BirthdayEnd::Primary((&mut primary).await),
                        },
                    }
                };
                // Every birthday task stops here, whichever way it went.
                set.tasks.clear();
                drop(hit_tx);
                end
            }
        }
    };
    diag.birthday_ignored = ignored;
    let (index, src, seq) = match end {
        BirthdayEnd::Primary(r) => {
            esc.open.store(0, std::sync::atomic::Ordering::Relaxed);
            return r.map(|p| (p, None));
        }
        BirthdayEnd::Hit { index, src, seq } => (index, src, seq),
    };
    // The peer reached the mapping of birthday socket `index`: close every
    // other one at once, ack the punch that got through, and punch on from
    // there.
    let winner = Arc::clone(&set.opened[index]);
    drop(set);
    esc.open.store(0, std::sync::atomic::Ordering::Relaxed);
    diag.birthday_switched = true;
    diag.birthday_winner = Some(index);
    if let Some(seq) = seq {
        let ack = wire::punch_frame(PunchKind::Ack, session, token, seq);
        let _ = winner.send_to(&ack, on_socket(&winner, src)).await;
    }
    // A punch that got through is already heard: the peer may finish on our
    // ack and then only ack, never punch again, so it must not be needed
    // twice.
    let seed = seq.map(|seq| (src, wire::punch_seq_nominates(seq)));
    let now = tokio::time::Instant::now();
    punch_inner(
        &winner,
        targets,
        &[],
        session,
        token,
        diag,
        deadline,
        now,
        None,
        seed,
        esc,
        nomination,
    )
    .await
    .map(|p| (p, Some(winner)))
}

/// +ciris (docs/direct_link/nomination.md): may a birthday hit take the
/// punch off the session socket? Without nomination only while that socket
/// has heard nothing; the initiator while nothing it sent from it is acked;
/// the responder on a nomination only (its tasks report nothing else).
pub(crate) fn may_switch(
    nomination: Option<Role>,
    heard: bool,
    acked: bool,
    hit_is_punch: bool,
) -> bool {
    match nomination {
        None => !heard,
        // Review pass 5, item 6: an ACK-only hit says the peer heard this
        // birthday socket, not that it punches it (it punches its first
        // advertised and four reflexive sources at most). Leaving a session
        // socket that has heard the peer for it could strand the path; a
        // PUNCH hit means the peer does punch this socket.
        Some(Role::Initiator) => !acked && (hit_is_punch || !heard),
        Some(Role::Responder) => true,
    }
}

/// One birthday socket: a punch toward `peer` every [`BIRTHDAY_REFRESH`],
/// and the first valid frame back reported on `hit`. A send that fails sets
/// `quota`: no more sockets are opened. With `ack_all` (the responder under
/// nomination) every valid punch is acked where it came from and only a
/// nomination is reported: the initiator proves this socket's pair itself
/// and names it, and the responder settles wherever the name arrives.
#[allow(clippy::too_many_arguments)]
fn birthday_task(
    index: usize,
    extra: Arc<UdpSocket>,
    peer: SocketAddr,
    hit: mpsc::Sender<(usize, SocketAddr, Option<u32>)>,
    session: SessionId,
    token: [u8; 32],
    esc: Escalation,
    quota: Arc<std::sync::atomic::AtomicBool>,
    ack_all: bool,
) -> AbortOnDrop {
    AbortOnDrop(
        tokio::spawn(async move {
            // Target 0, the peer's advertised address, which is where it
            // punches from too.
            let frame = wire::punch_frame(
                PunchKind::Punch,
                &session,
                &token,
                wire::punch_seq(0, 0, false),
            );
            let mut refresh = tokio::time::interval(BIRTHDAY_REFRESH);
            let mut buf = [0u8; 512];
            let mut acked_here: Vec<SocketAddr> = Vec::new();
            loop {
                tokio::select! {
                    _ = refresh.tick() => {
                        // Each birthday punch is an escalated send toward the
                        // peer's IP: spent from the same budget (re-review 2).
                        if esc.send(peer.ip())
                            && extra.send_to(&frame, on_socket(&extra, peer)).await.is_err()
                        {
                            quota.store(true, std::sync::atomic::Ordering::Relaxed);
                        }
                    }
                    r = extra.recv_from(&mut buf) => {
                        let Ok((len, src)) = r else { continue };
                        let seq = match wire::parse_punch_frame(&buf[..len], &session, &token) {
                            Some((PunchKind::Punch, seq)) => Some(seq),
                            Some((PunchKind::Ack, _)) if !ack_all => None,
                            _ => continue,
                        };
                        if ack_all {
                            let Some(seq) = seq else { continue };
                            let src = canonical(src);
                            let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                            let _ = extra.send_to(&ack, on_socket(&extra, src)).await;
                            // A nomination counts only from a source this
                            // socket had already acked (review pass 5,
                            // item 2).
                            let known = acked_here.contains(&src);
                            remember_acked(&mut acked_here, src, &[canonical(peer).ip()]);
                            let proven = esc
                                .nomination_secret
                                .is_some_and(|k| wire::nomination_proven(&buf[..len], &k));
                            if !(wire::punch_seq_nominates(seq) && proven && known) {
                                continue;
                            }
                        }
                        let _ = hit.send((index, canonical(src), seq)).await;
                        return;
                    }
                }
            }
        })
        .abort_handle(),
    )
}

/// +ciris (pair agreement): the initiator's nomination of target `index`:
/// a nominate-flagged punch with the proof of the nomination secret (a plain
/// flagged punch if, against the negotiation, there is none: never taken).
fn nomination_frame(
    session: &SessionId,
    token: &[u8; 32],
    counter: u32,
    index: usize,
    esc: &Escalation,
) -> Vec<u8> {
    let seq = wire::punch_seq(counter, index, true);
    match &esc.nomination_secret {
        Some(secret) => wire::nomination_frame(session, token, seq, secret).to_vec(),
        None => wire::punch_frame(PunchKind::Punch, session, token, seq).to_vec(),
    }
}

#[allow(clippy::too_many_arguments)]
async fn punch_inner(
    socket: &UdpSocket,
    targets: &[SocketAddr],
    predicted: &[SocketAddr],
    session: &SessionId,
    token: &[u8; 32],
    diag: &mut PunchDiag,
    deadline: tokio::time::Instant,
    escalate_at: tokio::time::Instant,
    spray: Option<SprayPorts>,
    seed_heard: Option<(SocketAddr, bool)>,
    esc: &Escalation,
    nomination: Option<Role>,
) -> Option<Punched> {
    let mut targets: Vec<SocketAddr> = alloc_targets(
        canonical(*targets.first()?),
        &targets[1..]
            .iter()
            .map(|a| canonical(*a))
            .collect::<Vec<_>>(),
    );
    // +ciris (pair agreement): every target's index travels in its punches'
    // sequence numbers, so no more than the field can name.
    targets.truncate(wire::PUNCH_TARGETS_MAX);
    // +ciris: the peer's predicted ports (on its public IP), held back until
    // nothing has been heard for ESCALATE_AFTER; then KNOCKED, with the
    // spray (review item 1): a knock opens this node's filter toward a port
    // that may be anyone's on the peer's NAT, and carries no token. Only the
    // advertised address, host candidates and sources that proved the token
    // get tokened punches.
    let mut held: Vec<SocketAddr> = predicted
        .iter()
        .map(|a| canonical(*a))
        .filter(|a| !targets.contains(a))
        .collect();
    let mut pending_spray = spray;
    let mut spray: Option<SprayPorts> = None;
    let mut escalated = false;
    let mut knocking: Vec<SocketAddr> = Vec::new();
    let mut rng = rand_core::OsRng;
    let advertised = targets.len() + held.len();
    let reflexive_max = (advertised + PEER_REFLEXIVE_MAX).min(wire::PUNCH_TARGETS_MAX);
    // Addresses a punch actually left for; only an ack from one counts.
    let mut punched: Vec<SocketAddr> = Vec::new();
    // Addresses a valid punch came from (each acked at once), and those an
    // ack came from; the path is the first address in both, and punched.
    let mut heard: Vec<SocketAddr> = Vec::new();
    let mut acked: Vec<SocketAddr> = Vec::new();
    // +ciris (pair agreement): the initiator's settled pair, being
    // nominated until the responder acks a nomination on it.
    let mut nominating: Option<SocketAddr> = None;
    // +ciris (leviculum#121): since when a pair is proven (see Order::choose).
    let mut proven_at: Option<tokio::time::Instant> = None;
    // +ciris (review pass 5, item 2): sources whose punch this socket has
    // acked, the only ones a nomination is taken from.
    let mut acked_sources: Vec<SocketAddr> = Vec::new();
    // +ciris (review 6 finding 7): the peer's own IPs (its advertised
    // candidates, before any peer-reflexive one is added): a source from
    // one of them may take the place of another in a full list.
    let candidate_ips: Vec<IpAddr> = targets.iter().map(|a| a.ip()).collect();
    // The initiator nominates up to NOMINATION_GRACE past its window: the
    // responder waits as long.
    let mut deadline = deadline;
    // +ciris: a punch heard (and acked) before this loop began, on this
    // socket: a birthday socket the peer reached. Punched too, as any
    // peer-reflexive source is.
    if let Some((src, nominated)) = seed_heard.map(|(a, n)| (canonical(a), n)) {
        if nominated && nomination == Some(Role::Responder) {
            diag.heard(src);
            diag.nominated_ms = Some(diag.elapsed_ms());
            diag.path = Some(src);
            return Some(Punched {
                peer: src,
                early: Vec::new(),
            });
        }
        if !targets.contains(&src) && targets.len() < reflexive_max {
            targets.push(src);
            diag.peer_reflexive += 1;
        }
        heard.push(src);
        diag.heard(src);
    }
    let mut early: Vec<Vec<u8>> = Vec::new();
    let mut early_bytes = 0usize;
    let mut counter: u32 = 0;
    let mut tick = tokio::time::interval(PUNCH_INTERVAL);
    let mut buf = vec![0u8; 65_535];
    // +ciris: ports knocked on the peer's IP (its NAT is random). Never
    // "ours" for an ack: a knock proves nothing (review item 1).
    let mut sprayed: std::collections::HashSet<SocketAddr> = std::collections::HashSet::new();
    loop {
        tokio::select! {
            _ = tokio::time::sleep_until(deadline) => {
                // A proven pair that still waited for a better one.
                let waited = acked.iter().find(|a| heard.contains(a));
                match waited.filter(|_| proven_at.is_some() && nominating.is_none()) {
                    Some(path) => {
                        diag.path = Some(*path);
                        nominating = Some(*path);
                        deadline = tokio::time::Instant::now() + NOMINATION_GRACE;
                    }
                    None => return None,
                }
            }
            _ = tick.tick() => {
                if let (Some(since), Some(order), None) = (proven_at, &diag.order, nominating) {
                    let now = tokio::time::Instant::now();
                    let proven = acked.iter().filter(|a| heard.contains(a)).copied();
                    if let Some(path) = order.choose(proven, since, now) {
                        diag.path = Some(path);
                        nominating = Some(path);
                        deadline = deadline.max(now + NOMINATION_GRACE);
                    }
                }
                if !escalated && tokio::time::Instant::now() >= escalate_at {
                    escalated = true;
                    if heard.is_empty() {
                        diag.escalated = true;
                        knocking.append(&mut held);
                        // Every knock is spent from the budget as it goes
                        // (review B: per datagram, not per escalation).
                        spray = pending_spray.take();
                    } else {
                        // Heard already: the peer's mapping did not move.
                        diag.predicted_dropped += held.len();
                        held.clear();
                        pending_spray = None;
                    }
                }
                counter = counter.wrapping_add(1);
                if let Some(path) = nominating {
                    // +ciris (pair agreement): only the settled pair, each
                    // punch on it a nomination, until one is acked.
                    let index = targets.iter().position(|t| *t == path).unwrap_or(0);
                    let frame = nomination_frame(session, token, counter, index, esc);
                    if socket.send_to(&frame, on_socket(socket, path)).await.is_err() {
                        diag.send_errors += 1;
                    }
                    diag.nominations += 1;
                    continue;
                }
                // +ciris (gap 1): a reversal listener punches only what it
                // heard from until its hold ends (RFC 5128 section 3.2): the
                // peer dials this side's reachable address.
                // Its same-network and IPv6 addresses are no part of that:
                // an IPv6 firewall opens only to a send from inside.
                let now = tokio::time::Instant::now();
                let holding = diag.listen_until.is_some_and(|until| now < until);
                let round = diag.order.as_ref().map_or_else(
                    || targets.iter().enumerate().collect(),
                    |order| order.round(&targets),
                );
                for (index, target) in round {
                    let waits = diag.order.as_ref().is_some_and(|o| {
                        !o.due(*target, now) || (holding && o.kind(*target) == Kind::Public)
                    });
                    if waits && !heard.contains(target) {
                        continue;
                    }
                    let frame = wire::punch_frame(
                        PunchKind::Punch,
                        session,
                        token,
                        wire::punch_seq(counter, index, false),
                    );
                    let sent = socket.send_to(&frame, on_socket(socket, *target)).await.is_ok();
                    if !sent {
                        diag.send_errors += 1;
                    }
                    if sent && !punched.contains(target) {
                        punched.push(*target);
                    }
                }
                diag.punched = punched.len();
                // Knocks stop once anything is heard: the peer is reached.
                if !heard.is_empty() {
                    diag.predicted_dropped += knocking.len();
                    knocking.clear();
                }
                for addr in &knocking {
                    if !esc.send(addr.ip()) {
                        diag.knocks_refused += 1;
                        break;
                    }
                    let mut pad = [0u8; wire::KNOCK_LEN];
                    rng.fill_bytes(&mut pad);
                    if socket.send_to(&wire::knock_frame(&pad), on_socket(socket, *addr)).await.is_err() {
                        diag.send_errors += 1;
                    }
                    diag.knocks += 1;
                }
                if spray.is_some() && (!heard.is_empty() || sprayed.len() >= wire::MAX_SPRAY_PORTS) {
                    spray = None;
                }
                if let Some(next_port) = spray.as_mut() {
                    let peer_ip = targets[0].ip();
                    let mut sent_now = 0;
                    // Bounded draws too: a source that repeats cannot spin.
                    let mut draws = 0;
                    while sent_now < SPRAY_PER_TICK
                        && sprayed.len() < wire::MAX_SPRAY_PORTS
                        && draws < 4 * SPRAY_PER_TICK
                    {
                        draws += 1;
                        let port = next_port();
                        let addr = SocketAddr::new(peer_ip, port);
                        if targets.contains(&addr) || knocking.contains(&addr) || sprayed.contains(&addr) {
                            continue;
                        }
                        // The budget first: a refused port is not "sprayed"
                        // (re-review item 7).
                        if !esc.send(addr.ip()) {
                            diag.knocks_refused += 1;
                            break;
                        }
                        sprayed.insert(addr);
                        sent_now += 1;
                        let mut pad = [0u8; wire::KNOCK_LEN];
                        rng.fill_bytes(&mut pad);
                        if socket.send_to(&wire::knock_frame(&pad), on_socket(socket, addr)).await.is_err() {
                            diag.send_errors += 1;
                        }
                        diag.knocks += 1;
                    }
                    diag.sprayed = sprayed.len();
                }
            }
            result = socket.recv_from(&mut buf) => {
                let Ok((len, src)) = result else {
                    diag.recv_errors += 1;
                    continue
                };
                let src = canonical(src);
                let frame = &buf[..len];
                diag.rx_frames += 1;
                // +ciris (leviculum#104): the peer may already be probing the
                // path's MTU; answer, and never keep a probe as data.
                if wire::is_mtu_probe(frame) {
                    answer_mtu_probe(socket, frame, src, session, token).await;
                    continue;
                }
                // +ciris: a peer's knock only opened its own filter; it is no
                // punch and never data.
                if wire::is_knock(frame) {
                    diag.rx_knocks += 1;
                    continue;
                }
                match wire::parse_punch_frame(frame, session, token) {
                    Some((PunchKind::Punch, their_seq)) => {
                        // Before the ack leaves: from here the peer can
                        // settle on this socket (see punch_birthday).
                        diag.primary_heard.store(true, std::sync::atomic::Ordering::SeqCst);
                        if diag
                            .listen_until
                            .is_some_and(|until| tokio::time::Instant::now() < until)
                        {
                            diag.heard_in_hold = true;
                        }
                        let ack = wire::punch_frame(PunchKind::Ack, session, token, their_seq);
                        let _ = socket.send_to(&ack, on_socket(socket, src)).await;
                        diag.heard(src);
                        // +ciris (pair agreement): the initiator named this
                        // pair; it proved it both ways from its side, so the
                        // responder takes it as it arrived.
                        // Only from a source this socket had already heard
                        // and acked (review pass 5, item 2): one forged
                        // datagram from a new address must not pin the path.
                        if nomination == Some(Role::Responder)
                            && wire::punch_seq_nominates(their_seq)
                            && esc
                                .nomination_secret
                                .is_some_and(|k| wire::nomination_proven(frame, &k))
                            && acked_sources.contains(&src)
                        {
                            diag.nominated_ms = Some(diag.elapsed_ms());
                            diag.path = Some(src);
                            return Some(Punched { peer: src, early });
                        }
                        remember_acked(&mut acked_sources, src, &candidate_ips);
                        // A source that sent a valid punch proved the token:
                        // it is punched (tokened) from now on.
                        if !targets.contains(&src) && targets.len() < reflexive_max {
                            tracing::debug!("direct link: peer-reflexive candidate");
                            targets.push(src);
                            diag.peer_reflexive += 1;
                        }
                        if !heard.contains(&src) && heard.len() < targets.len() {
                            heard.push(src);
                        }
                    }
                    Some((PunchKind::Ack, seq)) => {
                        // Only an address this end sent a TOKENED punch to:
                        // a knocked or sprayed one proves nothing. Under
                        // nomination, only an ack for a punch sent to that
                        // very address (the symmetric check).
                        let ours = punched.contains(&src)
                            && (nomination.is_none()
                                || targets.get(wire::punch_seq_target(seq)) == Some(&src));
                        if ours {
                            diag.primary_heard.store(true, std::sync::atomic::Ordering::SeqCst);
                            diag.primary_acked.store(true, std::sync::atomic::Ordering::SeqCst);
                        }
                        if nominating == Some(src) && wire::punch_seq_nominates(seq) {
                            diag.nominated_ms = Some(diag.elapsed_ms());
                            return Some(Punched { peer: src, early });
                        }
                        if ours && !acked.contains(&src) {
                            acked.push(src);
                        }
                        diag.acked(src, ours);
                    }
                    None => {
                        diag.unparsed(wire::punch_frame_kind(frame).is_some());
                        if targets.contains(&src)
                            && wire::punch_frame_kind(frame).is_none()
                            && !frame.is_empty()
                            && frame.len() <= EARLY_DATAGRAM_MAX
                            && early.len() < EARLY_MAX
                            && early_bytes + frame.len() <= EARLY_MAX_BYTES
                        {
                            early_bytes += frame.len();
                            early.push(frame.to_vec());
                        }
                    }
                }
                if nominating.is_some() || nomination == Some(Role::Responder) {
                    continue;
                }
                if let Some(mut path) = acked.iter().find(|a| heard.contains(a)).copied() {
                    if let (Some(Role::Initiator), Some(order)) = (nomination, &diag.order) {
                        let now = tokio::time::Instant::now();
                        let since = *proven_at.get_or_insert(now);
                        let proven = acked.iter().filter(|a| heard.contains(a)).copied();
                        let Some(best) = order.choose(proven, since, now) else {
                            continue;
                        };
                        path = best;
                    }
                    diag.path = Some(path);
                    if nomination == Some(Role::Initiator) {
                        // Nominate at once, then every tick until acked.
                        nominating = Some(path);
                        deadline = deadline.max(tokio::time::Instant::now() + NOMINATION_GRACE);
                        let index = targets.iter().position(|t| *t == path).unwrap_or(0);
                        let frame = nomination_frame(session, token, counter, index, esc);
                        let _ = socket.send_to(&frame, on_socket(socket, path)).await;
                        diag.nominations += 1;
                        continue;
                    }
                    return Some(Punched { peer: path, early });
                }
            }
        }
    }
}

/// +ciris: open the next tranche of birthday sockets toward `peer`: up to
/// [`BIRTHDAY_TRANCHE`] more, never past [`wire::MAX_BIRTHDAY_SOCKETS`],
/// each holding one of `permits` (review item 3: the process-wide count).
/// Fewer when the permits run out; a bind that fails sets the set's quota
/// flag (the host, or its carrier NAT's per-subscriber cap, has no more).
async fn open_tranche(
    set: &mut BirthdaySet,
    peer: SocketAddr,
    permits: &Arc<tokio::sync::Semaphore>,
) {
    let bind = if canonical(peer).is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0u16; 8], 0))
    };
    let room = wire::MAX_BIRTHDAY_SOCKETS.saturating_sub(set.opened.len());
    for _ in 0..BIRTHDAY_TRANCHE.min(room) {
        let Ok(permit) = Arc::clone(permits).try_acquire_owned() else {
            break;
        };
        match UdpSocket::bind(bind).await {
            Ok(s) => {
                set.opened.push(Arc::new(s));
                set.permits.push(Some(permit));
            }
            Err(_) => {
                set.quota.store(true, std::sync::atomic::Ordering::Relaxed);
                break;
            }
        }
    }
}

/// A random port to spray, above the well-known range.
fn spray_port(rng: &mut impl RngCore) -> u16 {
    1024 + (rng.next_u32() % (65_536 - 1024)) as u16
}

// Port prediction (+ciris)

/// The largest per-allocation step taken as a steady one. Past it the NAT
/// allocates randomly, or the measurement saw too many other hosts'
/// allocations in between, and a prediction would only spray.
const MAX_PREDICT_STEP: i32 = 64;

/// +ciris (leviculum#128): steps up to this agree whatever they are: a NAT that
/// counts up while other hosts allocate too. Past it, one may be at most twice
/// the other.
const SMALL_STEP: i32 = 8;

/// How far apart the NAT put three consecutive mappings: the session
/// socket's (`base`), then two fresh sockets', each toward the facilitator.
/// Differences only, never a port.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct AllocationSteps {
    base: u16,
    last: u16,
    pub(crate) step1: i32,
    pub(crate) step2: i32,
    /// +ciris (strategy review): every mapping sat at its socket's own local
    /// port plus one fixed offset (zero: port-preserving, or no NAT). Then
    /// the "steps" are the OS's random ephemeral ports, not the NAT's, and
    /// the NAT is never random.
    pub(crate) tracks_local: bool,
}

/// Probe `server` from two fresh sockets after the session socket's probe
/// mapped to `base_port`: the steps between the three mappings. `None` when
/// either probe went unanswered.
#[cfg(test)]
async fn allocation_steps(
    server: SocketAddr,
    protocol: ProbeProtocol,
    base_port: u16,
    base_local: Option<u16>,
) -> Option<AllocationSteps> {
    allocation_steps_within(
        server,
        protocol,
        base_port,
        base_local,
        ALLOCATION_DEADLINE / 2,
        ALLOCATION_DEADLINE,
    )
    .await
}

/// +ciris (gap 5): [`allocation_steps`] with each probe's wait and the whole
/// measurement's budget given (a slow uplink's round trip, what is left
/// before [`DISCOVERY_DEADLINE`]).
async fn allocation_steps_within(
    server: SocketAddr,
    protocol: ProbeProtocol,
    base_port: u16,
    base_local: Option<u16>,
    wait: Duration,
    budget: Duration,
) -> Option<AllocationSteps> {
    let bind = if server.is_ipv4() {
        SocketAddr::from(([0, 0, 0, 0], 0))
    } else {
        SocketAddr::from(([0u16; 8], 0))
    };
    let (s1, s2) = (
        UdpSocket::bind(bind).await.ok()?,
        UdpSocket::bind(bind).await.ok()?,
    );
    // +ciris (review item 8): both at once, inside ALLOCATION_DEADLINE, so
    // the measurement cannot eat DISCOVER_TIMEOUT; no answer, no prediction.
    let both = async {
        tokio::join!(
            probe_with(&s1, server, protocol, 2, wait),
            probe_with(&s2, server, protocol, 2, wait),
        )
    };
    let (a, b) = tokio::time::timeout(budget, both).await.ok()?;
    let (a, b) = (a.ok()?.port(), b.ok()?.port());
    let mut steps = steps_from(base_port, a, b);
    let locals = (
        base_local,
        s1.local_addr().ok().map(|l| l.port()),
        s2.local_addr().ok().map(|l| l.port()),
    );
    if let (Some(l0), Some(l1), Some(l2)) = locals {
        steps.tracks_local = tracks_local([(base_port, l0), (a, l1), (b, l2)]);
    }
    Some(steps)
}

/// +ciris (strategy review): whether each mapped port is its socket's local
/// port plus one shared offset (a port-preserving NAT, a port-shifting one,
/// or none): the NAT then allocates nothing of its own.
pub(crate) fn tracks_local(pairs: [(u16, u16); 3]) -> bool {
    let offset = |(mapped, local): (u16, u16)| i32::from(mapped) - i32::from(local);
    let first = offset(pairs[0]);
    pairs.iter().all(|p| offset(*p) == first)
}

/// The two probes run at once, so which mapping came first is not known:
/// order them by distance from `base` (a steady allocator gives base+s and
/// base+2s in either order).
pub(crate) fn steps_from(base: u16, a: u16, b: u16) -> AllocationSteps {
    let d = |p: u16| i32::from(p) - i32::from(base);
    let (near, far) = if d(a).abs() <= d(b).abs() {
        (a, b)
    } else {
        (b, a)
    };
    AllocationSteps {
        base,
        last: far,
        step1: d(near),
        step2: i32::from(far) - i32::from(near),
        tracks_local: false,
    }
}

/// +ciris (review item 8): the whole allocation measurement's budget.
const ALLOCATION_DEADLINE: Duration = Duration::from_millis(1_000);

/// +ciris (review item 6): this NAT's mapping, and on what evidence it is
/// held random; defined in core so `NodeEvent::DirectLinkProbed` carries
/// them.
pub use leviculum_core::direct_link::{EdmEvidence, NatClass, NatFiltering};

/// Classify from what the two observers saw (`first`, `second`) and this
/// socket's host candidates.
pub(crate) fn classify_nat(
    first: Option<SocketAddr>,
    second: Option<SocketAddr>,
    local: &[SocketAddr],
) -> NatClass {
    let Some(first) = first.map(canonical) else {
        return NatClass::Unknown;
    };
    if local.iter().any(|l| canonical(*l) == first) {
        return NatClass::NoNat;
    }
    match second.map(canonical) {
        None => NatClass::Unknown,
        Some(second) if second == first => NatClass::EndpointIndependent,
        Some(_) => NatClass::EndpointDependent,
    }
}

/// +ciris (re-review 6): a second observer is compared only within the
/// facilitator's address family, and only if it is another endpoint.
pub(crate) fn second_observer_usable(first: SocketAddr, second: SocketAddr) -> bool {
    let (a, b) = (canonical(first), canonical(second));
    a.is_ipv4() == b.is_ipv4() && a != b
}

/// What this node advertises and on what evidence: two-observer EDM as
/// [`advertise`]; with no observer able to tell, "b" alone when our own
/// steps look random (the fallback), never "q".
pub(crate) fn decide(
    class: NatClass,
    steps: Option<AllocationSteps>,
) -> (Vec<u16>, bool, EdmEvidence) {
    match class {
        NatClass::EndpointDependent => {
            let (q, b) = advertise(class, steps);
            let evidence = if b {
                EdmEvidence::TwoObserver
            } else {
                EdmEvidence::None
            };
            (q, b, evidence)
        }
        NatClass::Unknown => match steps {
            Some(s)
                if predict_ports(s).is_empty()
                    && s.step1 != 0
                    && s.step2 != 0
                    && !s.tracks_local =>
            {
                (Vec::new(), true, EdmEvidence::FallbackSilenceRandom)
            }
            _ => (Vec::new(), false, EdmEvidence::None),
        },
        _ => (Vec::new(), false, EdmEvidence::None),
    }
}

/// What to advertise: predicted ports ("q") only for an endpoint-dependent
/// NAT that allocates in steady steps, "b" for every endpoint-dependent one
/// that allocates at all; neither otherwise (review items 6 and the f46a9da
/// nit).
///
/// +ciris (leviculum#128): "b" goes with "q" too. Three samples can look steady
/// by chance, and an attempt that only knocked on wrong predictions is lost;
/// and the sockets of a NAT that really counts up stand on as many ports as a
/// random one's. Both are inside one escalation (`ESCALATION_SENDS`), and both
/// wait for silence (`Strategy.tla`: Misread, TodayB).
pub(crate) fn advertise(class: NatClass, steps: Option<AllocationSteps>) -> (Vec<u16>, bool) {
    if class != NatClass::EndpointDependent {
        return (Vec::new(), false);
    }
    match steps {
        None => (Vec::new(), false),
        Some(s) => {
            // A NAT that keeps each socket's port (or shifts it by one
            // offset) allocates nothing to predict and is never random.
            if s.tracks_local {
                return (Vec::new(), false);
            }
            let allocates = s.step1 != 0 && s.step2 != 0;
            (predict_ports(s), allocates)
        }
    }
}

/// The ports a NAT that allocates in `steps` will likely give the session
/// socket's next mapping (toward the peer): the next
/// [`wire::MAX_PREDICTED_PORTS`] allocations past the last one seen, at the
/// smaller of the two steps. None when the steps disagree in sign or in size
/// (two numbers are no progression: a real NAT gave -23 and -64), either is
/// zero (one mapping: nothing to predict) or past [`MAX_PREDICT_STEP`].
pub(crate) fn predict_ports(steps: AllocationSteps) -> Vec<u16> {
    let (a, b) = (steps.step1, steps.step2);
    if a == 0 || b == 0 || a.signum() != b.signum() {
        return Vec::new();
    }
    if a.abs() > MAX_PREDICT_STEP || b.abs() > MAX_PREDICT_STEP {
        return Vec::new();
    }
    let (small, large) = (a.abs().min(b.abs()), a.abs().max(b.abs()));
    if large > SMALL_STEP && large > 2 * small {
        return Vec::new();
    }
    let step = a.signum() * small;
    let mut out = Vec::new();
    for k in 1..=wire::MAX_PREDICTED_PORTS as i32 {
        let port = i32::from(steps.last) + step * k;
        match u16::try_from(port) {
            Ok(p) if p >= 1024 && p != steps.base && !out.contains(&p) => out.push(p),
            _ => {}
        }
    }
    out
}

// Punch diagnostics (+ciris)

/// The tracing target of the one-line punch and probe summaries, so a tool
/// can collect them without the address-bearing lines beside them.
pub const DIAG_TARGET: &str = leviculum_core::node::DIRECT_LINK_DIAG_TARGET;

/// +ciris — where a punch was heard from, relative to what the peer
/// advertised. Addresses never leave this function: only the class does,
/// which says what the peer's NAT did without saying where anyone is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HeardRelation {
    /// Exactly the public address the peer advertised (its facilitator
    /// mapping): the peer's NAT used one mapping for both destinations.
    Same,
    /// The advertised public IP on another port: the peer's NAT made a new
    /// mapping for this destination (endpoint-dependent mapping, "symmetric",
    /// on the PEER's side).
    SameIpOtherPort,
    /// One of the peer's host candidates, exactly.
    HostCandidate,
    /// One of the ports the peer predicted its NAT would map toward this
    /// node, on its public IP: the prediction closed an endpoint-dependent
    /// mapping on the peer's side.
    Predicted,
    /// A host candidate's IP on another port.
    HostIpOtherPort,
    /// None of the addresses the peer advertised (another public IP: a
    /// multi-homed NAT or a CGNAT pool).
    OtherIp,
}

impl HeardRelation {
    /// The word logged.
    pub fn as_str(self) -> &'static str {
        match self {
            HeardRelation::Same => "same",
            HeardRelation::SameIpOtherPort => "same_ip_other_port",
            HeardRelation::HostCandidate => "host_candidate",
            HeardRelation::Predicted => "predicted",
            HeardRelation::HostIpOtherPort => "host_ip_other_port",
            HeardRelation::OtherIp => "other_ip",
        }
    }
}

/// +ciris — classify `src` against the peer's advertised `public` address
/// and its other targets (`host`): its host candidates and, on its public IP,
/// the ports it predicted. All in canonical form.
pub fn heard_relation(src: SocketAddr, public: SocketAddr, host: &[SocketAddr]) -> HeardRelation {
    let (src, public) = (canonical(src), canonical(public));
    if src == public {
        HeardRelation::Same
    } else if host.iter().any(|h| canonical(*h) == src) {
        if src.ip() == public.ip() {
            HeardRelation::Predicted
        } else {
            HeardRelation::HostCandidate
        }
    } else if src.ip() == public.ip() {
        HeardRelation::SameIpOtherPort
    } else if host.iter().any(|h| canonical(*h).ip() == src.ip()) {
        HeardRelation::HostIpOtherPort
    } else {
        HeardRelation::OtherIp
    }
}

/// +ciris — what one punch saw, in counts and classes only; logged once
/// when it ends.
#[derive(Debug)]
pub(crate) struct PunchDiag {
    session: SessionId,
    /// Set once the line is out, so the drop does not log it twice.
    logged: bool,
    start: tokio::time::Instant,
    started_unix_ms: u64,
    public: Option<SocketAddr>,
    host: Vec<SocketAddr>,
    host_v4: usize,
    host_v6: usize,
    predicted: usize,
    /// The peer's predicted ports, for the `predicted` class.
    pred: Vec<SocketAddr>,
    /// Predicted targets dropped because the peer was heard at its
    /// advertised address (its mapping did not move).
    pub(crate) predicted_dropped: usize,
    /// Random ports sprayed on the peer's IP.
    pub(crate) sprayed: usize,
    /// Extra sockets held open toward the peer (this NAT is random).
    /// Shared with the birthday block, which writes it while the diag is
    /// lent to the primary punch.
    pub(crate) birthday_open: Arc<std::sync::atomic::AtomicUsize>,
    /// The punching socket has heard the peer; shared with the birthday
    /// block, which must not switch away from it after that.
    pub(crate) primary_heard: Arc<std::sync::atomic::AtomicBool>,
    /// The punching socket's own punch was acked (strategy model): what
    /// gates the birthday sockets.
    pub(crate) primary_acked: Arc<std::sync::atomic::AtomicBool>,
    /// Birthday hits passed over because the session socket had heard.
    pub(crate) birthday_ignored: usize,
    /// Knocks sent (predicted ports and spray), knocks the budget refused,
    /// knocks received, and whether the per-IP spray budget refused.
    pub(crate) knocks: u32,
    pub(crate) knocks_refused: u32,
    pub(crate) rx_knocks: u32,
    /// The punch's escalation decision, shared with its Escalation: `None`
    /// until the first escalated send, then whether the pair's allowance
    /// granted it.
    pub(crate) escalation: Option<Arc<std::sync::Mutex<Option<bool>>>>,
    /// The policy gate let this punch escalate.
    pub(crate) escalation_allowed: bool,
    /// The peer reached one of them, which became the punch socket.
    pub(crate) birthday_switched: bool,
    /// Which one (its index among them, not a port).
    pub(crate) birthday_winner: Option<usize>,
    /// Nothing was heard for ESCALATE_AFTER: predicted ports and the spray
    /// started.
    pub(crate) escalated: bool,
    pub(crate) peer_reflexive: usize,
    pub(crate) punched: usize,
    pub(crate) send_errors: u32,
    pub(crate) recv_errors: u32,
    pub(crate) rx_frames: u32,
    rx_foreign_punch: u32,
    rx_other: u32,
    punches_heard: u32,
    acks_heard: u32,
    acks_unpunched: u32,
    heard: Vec<(SocketAddr, HeardRelation)>,
    acked: Vec<(SocketAddr, HeardRelation)>,
    first_heard_ms: Option<u64>,
    first_acked_ms: Option<u64>,
    /// +ciris: knocks sent when the peer was first heard or first acked:
    /// what the spray cost before it answered.
    knocks_at_first_answer: Option<u32>,
    /// +ciris: the punch window, in ms (plain or escalated).
    pub(crate) window_ms: u64,
    /// +ciris (pair agreement): nomination in force, and this side's part.
    pub(crate) nomination: Option<Role>,
    /// +ciris (pair agreement): nominations sent (initiator).
    pub(crate) nominations: u32,
    /// +ciris (pair agreement): when the nomination was acked (initiator)
    /// or arrived (responder).
    pub(crate) nominated_ms: Option<u64>,
    /// +ciris: the address settled on; only its class is logged.
    pub(crate) path: Option<SocketAddr>,
    /// +ciris: birthday tranches opened, shared with the birthday block.
    pub(crate) birthday_tranches: Arc<std::sync::atomic::AtomicUsize>,
    /// +ciris: a bind or send failed while opening birthday sockets.
    pub(crate) birthday_quota: Arc<std::sync::atomic::AtomicBool>,
    /// +ciris (gap 1): a reversal listener's hold ends here.
    pub(crate) listen_until: Option<tokio::time::Instant>,
    /// +ciris (strategy order): when each target's turn comes.
    pub(crate) order: Option<Order>,
    /// +ciris (gap 1): a punch was heard inside the hold.
    pub(crate) heard_in_hold: bool,
}

impl PunchDiag {
    pub(crate) fn new(
        targets: &[SocketAddr],
        predicted: &[SocketAddr],
        session: SessionId,
    ) -> Self {
        let public = targets.first().map(|a| canonical(*a));
        let pred: Vec<SocketAddr> = predicted.iter().map(|a| canonical(*a)).collect();
        let host: Vec<SocketAddr> = targets.iter().skip(1).map(|a| canonical(*a)).collect();
        PunchDiag {
            session,
            logged: false,
            start: tokio::time::Instant::now(),
            started_unix_ms: std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .map(|d| d.as_millis() as u64)
                .unwrap_or(0),
            public,
            host_v4: host.iter().filter(|a| a.is_ipv4()).count(),
            host_v6: host.iter().filter(|a| a.is_ipv6()).count(),
            predicted: pred.len(),
            pred,
            predicted_dropped: 0,
            sprayed: 0,
            birthday_open: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            primary_heard: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            primary_acked: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            birthday_ignored: 0,
            knocks: 0,
            knocks_refused: 0,
            rx_knocks: 0,
            escalation: None,
            escalation_allowed: false,
            birthday_switched: false,
            birthday_winner: None,
            escalated: false,
            host,
            peer_reflexive: 0,
            punched: 0,
            send_errors: 0,
            recv_errors: 0,
            rx_frames: 0,
            rx_foreign_punch: 0,
            rx_other: 0,
            punches_heard: 0,
            acks_heard: 0,
            acks_unpunched: 0,
            heard: Vec::new(),
            acked: Vec::new(),
            first_heard_ms: None,
            first_acked_ms: None,
            knocks_at_first_answer: None,
            window_ms: PUNCH_WINDOW.as_millis() as u64,
            nomination: None,
            nominations: 0,
            nominated_ms: None,
            path: None,
            birthday_tranches: Arc::new(std::sync::atomic::AtomicUsize::new(0)),
            birthday_quota: Arc::new(std::sync::atomic::AtomicBool::new(false)),
            listen_until: None,
            order: None,
            heard_in_hold: false,
        }
    }

    fn relation(&self, src: SocketAddr) -> HeardRelation {
        // One of the ports the peer predicted (an explicit list, never
        // guessed from the IP).
        if self.pred.contains(&canonical(src)) {
            return HeardRelation::Predicted;
        }
        match self.public {
            Some(public) => heard_relation(src, public, &self.host),
            None => HeardRelation::OtherIp,
        }
    }

    fn elapsed_ms(&self) -> u64 {
        self.start.elapsed().as_millis() as u64
    }

    pub(crate) fn heard(&mut self, src: SocketAddr) {
        self.punches_heard += 1;
        self.first_heard_ms
            .get_or_insert_with(|| self.start.elapsed().as_millis() as u64);
        self.knocks_at_first_answer.get_or_insert(self.knocks);
        if !self.heard.iter().any(|(a, _)| *a == src) && self.heard.len() < 16 {
            let r = self.relation(src);
            self.heard.push((src, r));
        }
    }

    pub(crate) fn acked(&mut self, src: SocketAddr, was_punched: bool) {
        self.acks_heard += 1;
        if !was_punched {
            self.acks_unpunched += 1;
            return;
        }
        self.first_acked_ms
            .get_or_insert_with(|| self.start.elapsed().as_millis() as u64);
        self.knocks_at_first_answer.get_or_insert(self.knocks);
        if !self.acked.iter().any(|(a, _)| *a == src) && self.acked.len() < 16 {
            let r = self.relation(src);
            self.acked.push((src, r));
        }
    }

    pub(crate) fn unparsed(&mut self, punch_shaped: bool) {
        if punch_shaped {
            self.rx_foreign_punch += 1;
        } else {
            self.rx_other += 1;
        }
    }

    fn classes(list: &[(SocketAddr, HeardRelation)]) -> String {
        let words: Vec<&str> = list.iter().map(|(_, r)| r.as_str()).collect();
        format!("[{}]", words.join(","))
    }

    /// +ciris: what the punch sent beyond plain punches, for the host.
    pub(crate) fn counts(&self) -> leviculum_core::direct_link::PunchCounts {
        leviculum_core::direct_link::PunchCounts {
            knocks: self.knocks,
            sprayed_ports: u32::try_from(self.sprayed).unwrap_or(u32::MAX),
            birthday_sockets: u32::try_from(self.birthday_sockets()).unwrap_or(u32::MAX),
            reversal_heard_in_hold: self.heard_in_hold,
            path_on_reachable: false,
        }
    }

    /// Birthday sockets held open toward the peer (this NAT is random).
    pub(crate) fn birthday_sockets(&self) -> usize {
        self.birthday_open
            .load(std::sync::atomic::Ordering::Relaxed)
    }

    /// The datagrams a second those sockets send together toward the peer.
    pub(crate) fn birthday_pps(&self) -> u32 {
        (self.birthday_sockets() as u128 * 1000 / BIRTHDAY_REFRESH.as_millis().max(1)) as u32
    }

    /// Log the line with `outcome`, once.
    pub(crate) fn finish(&mut self, outcome: &'static str) {
        if !self.logged {
            self.logged = true;
            self.log(outcome);
        }
    }

    /// The one INFO line, with no address or port in it.
    fn log(&self, outcome: &'static str) {
        let heard_and_acked = self
            .heard
            .iter()
            .any(|(h, _)| self.acked.iter().any(|(a, _)| a == h));
        let heard_not_acked = self
            .heard
            .iter()
            .filter(|(h, _)| !self.acked.iter().any(|(a, _)| a == h))
            .count();
        let acked_not_heard = self
            .acked
            .iter()
            .filter(|(a, _)| !self.heard.iter().any(|(h, _)| h == a))
            .count();
        let path_class = self.path.map_or("none", |p| self.relation(p).as_str());
        tracing::info!(
            target: DIAG_TARGET,
            event = "punch",
            session = %session_short(&self.session),
            outcome,
            elapsed_ms = self.elapsed_ms(),
            started_unix_ms = self.started_unix_ms,
            targets_facilitator_public = usize::from(self.public.is_some()),
            targets_host_v4 = self.host_v4,
            targets_host_v6 = self.host_v6,
            targets_predicted = self.predicted,
            predicted_dropped = self.predicted_dropped,
            sprayed = self.sprayed,
            birthday_sockets = self.birthday_sockets(),
            birthday_switched = self.birthday_switched,
            birthday_ignored = self.birthday_ignored,
            knocks = self.knocks,
            knocks_refused = self.knocks_refused,
            rx_knocks = self.rx_knocks,
            escalation_allowed = self.escalation_allowed,
            escalation_refused = self.escalation.as_ref().is_some_and(|g| {
                *g.lock().unwrap_or_else(|e| e.into_inner()) == Some(false)
            }),
            birthday_winner = self.birthday_winner.map_or(-1, |i| i as i64),
            birthday_pps = self.birthday_pps(),
            escalated = self.escalated,
            targets_peer_reflexive = self.peer_reflexive,
            public_family = match self.public { Some(a) if a.is_ipv6() => "v6", Some(_) => "v4", None => "none" },
            punched = self.punched,
            heard = self.heard.len(),
            acked = self.acked.len(),
            heard_classes = %Self::classes(&self.heard),
            acked_classes = %Self::classes(&self.acked),
            heard_and_acked,
            punches_heard = self.punches_heard,
            acks_heard = self.acks_heard,
            acks_from_unpunched = self.acks_unpunched,
            rx_frames = self.rx_frames,
            rx_foreign_punch = self.rx_foreign_punch,
            rx_other = self.rx_other,
            send_errors = self.send_errors,
            recv_errors = self.recv_errors,
            first_heard_ms = self.first_heard_ms.map(|v| v as i64).unwrap_or(-1),
            first_acked_ms = self.first_acked_ms.map(|v| v as i64).unwrap_or(-1),
            heard_not_acked,
            acked_not_heard,
            path_class,
            knocks_at_first_answer = self.knocks_at_first_answer.map_or(-1, i64::from),
            window_ms = self.window_ms,
            nomination = match self.nomination {
                Some(Role::Initiator) => "nominates",
                Some(Role::Responder) => "nominated",
                None => "off",
            },
            nominations = self.nominations,
            nominated_ms = self.nominated_ms.map_or(-1, |v| v as i64),
            birthday_tranches = self.birthday_tranches.load(std::sync::atomic::Ordering::Relaxed),
            birthday_quota = self.birthday_quota.load(std::sync::atomic::Ordering::Relaxed),
            spray_pps = SPRAY_PPS,
            reversal_listen = self.listen_until.is_some(),
            heard_in_hold = self.heard_in_hold,
            // The punch summary: no free-text message (the event catalog).
        );
    }
}

impl Drop for PunchDiag {
    /// A punch the session aborted (the peer's REJECT, a release) logs what
    /// it saw up to then.
    fn drop(&mut self) {
        self.finish("aborted");
    }
}

/// The first four bytes of a session id, in hex: enough to pair two ends'
/// lines, nothing more.
fn session_short(session: &SessionId) -> String {
    session[..4].iter().map(|b| format!("{b:02x}")).collect()
}

/// +ciris — the one INFO line after a facilitator probe: whether this NAT
/// preserved the port, and whether there is a NAT at all. No address.
#[allow(clippy::too_many_arguments)]
fn log_probe_diag(
    session: &SessionId,
    socket: &UdpSocket,
    public: Option<SocketAddr>,
    local: &[SocketAddr],
    c: Classification,
    filtering: NatFiltering,
    evidence: EdmEvidence,
    steps: Option<AllocationSteps>,
    predicted: usize,
    birthday: bool,
    elapsed_ms: u64,
    stats: Option<ProbeStats>,
    extras_skipped: bool,
) {
    let local_port = socket.local_addr().map(|a| a.port()).ok();
    let (port_preserved, no_nat) = match public {
        Some(p) => {
            let p = canonical(p);
            (
                Some(local_port == Some(p.port())),
                Some(local.iter().any(|l| canonical(*l).ip() == p.ip())),
            )
        }
        None => (None, None),
    };
    let word = |b: Option<bool>| match b {
        Some(true) => "yes",
        Some(false) => "no",
        None => "unknown",
    };
    tracing::info!(
        target: DIAG_TARGET,
        event = "probe",
        session = %session_short(session),
        answered = public.is_some(),
        elapsed_ms,
        public_family = match public { Some(a) if canonical(a).is_ipv6() => "v6", Some(_) => "v4", None => "none" },
        port_preserved = word(port_preserved),
        no_nat = word(no_nat),
        host_v4 = local.iter().filter(|a| a.is_ipv4()).count(),
        host_v6 = local.iter().filter(|a| a.is_ipv6()).count(),
        mapping = c.class.as_str(),
        distinct_ip_observer = c.distinct_ip,
        pooled = c.pooled,
        filtering = filtering.as_str(),
        edm_evidence = evidence.as_str(),
        alloc_measured = steps.is_some(),
        alloc_step1 = steps.map_or(0, |s| s.step1),
        alloc_step2 = steps.map_or(0, |s| s.step2),
        predicted,
        birthday,
        probe_attempts = stats.map_or(0, |s| s.attempts),
        probe_rtt_ms = stats.map_or(-1, |s| s.rtt_ms as i64),
        extras_skipped,
        // The probe summary: no free-text message (the event catalog).
    );
}

/// +ciris (leviculum#104): the least time a path-MTU probe takes, for it
/// answers the peer's own probes meanwhile. The peer starts probing within a
/// punch interval or two of this end (both finish punching on each other's
/// acks).
const MTU_PROBE_WINDOW: Duration =
    Duration::from_millis(leviculum_core::direct_link::session::MTU_PROBE_WINDOW_MS);
/// +ciris (leviculum#133): when a round of probes goes out, from the start: the
/// largest size alone, then with the next one, then all three. On a line of
/// 200 kbit/s all three every 100 ms held up their own answers.
const MTU_PROBE_AT: [Duration; 5] = [
    Duration::ZERO,
    Duration::from_millis(100),
    Duration::from_millis(300),
    Duration::from_millis(700),
    Duration::from_millis(1_500),
];
/// How long the probe waits where nothing comes back at all, if the punch left
/// as much of its window: a slow line under load answers after a second and
/// more, and a path that drops every size never.
const MTU_PROBE_LONGEST: Duration = Duration::from_secs(3);
/// How long the probe goes on answering the peer once its own is done.
const MTU_PROBE_LINGER: Duration = Duration::from_millis(200);

/// When a probe begun at `start` is over: once the largest size was acked, or
/// as long again after the first ack as that took, for every larger size went
/// out before the one it is of; and where nothing was, late.
fn mtu_probe_end(
    start: tokio::time::Instant,
    first_ack: Option<tokio::time::Instant>,
    largest_acked: bool,
    until: tokio::time::Instant,
) -> tokio::time::Instant {
    let least = start + MTU_PROBE_WINDOW;
    let end = match first_ack {
        None => start + MTU_PROBE_LONGEST,
        Some(at) if largest_acked => at + MTU_PROBE_LINGER,
        Some(at) => at + (at - start),
    };
    end.min(until).max(least)
}

/// +ciris (leviculum#104): find the largest of [`wire::MTU_PROBE_STEPS`] the
/// punched path to `peer` carries, by sending padded probes of each size
/// (acked through the punch frames' sequence numbers) at [`MTU_PROBE_AT`], and
/// waiting for as long as the path's own answers take, up to `until`, the end of
/// the punch's window. `None` when none was acked: a path that drops
/// datagrams near 1400 (WireGuard, IPsec, some APNs, 464XLAT) while the
/// small punch frames pass, or a peer that predates probes. The interface
/// then signals no MTU and links born on it hold the base 500, unless
/// [`ask_path_mtu`] hears more of the path later.
///
/// Answers the peer's probes and punches throughout, and keeps ordinary
/// datagrams the peer sends meanwhile in `early`, as [`punch`] does.
pub(crate) async fn probe_path_mtu(
    socket: &UdpSocket,
    peer: SocketAddr,
    session: &SessionId,
    token: &[u8; 32],
    early: &mut Vec<Vec<u8>>,
    until: tokio::time::Instant,
) -> Option<u32> {
    let start = tokio::time::Instant::now();
    let largest = wire::MTU_PROBE_STEPS[0];
    let mut acked: Option<u32> = None;
    let mut first_ack: Option<tokio::time::Instant> = None;
    let mut round = 0usize;
    let mut buf = vec![0u8; 65_535];
    let send_to = on_socket(socket, peer);
    let mut early_bytes: usize = early.iter().map(Vec::len).sum();
    let fragmenting = pmtu::dont_fragment(socket);
    loop {
        let end = mtu_probe_end(start, first_ack, acked == Some(largest), until);
        let send = MTU_PROBE_AT
            .get(round)
            .filter(|_| acked != Some(largest))
            .map(|at| start + *at);
        tokio::select! {
            _ = tokio::time::sleep_until(end) => {
                pmtu::restore(socket, fragmenting);
                return acked;
            }
            _ = tokio::time::sleep_until(send.unwrap_or(end)), if send.is_some() => {
                round += 1;
                for size in wire::MTU_PROBE_STEPS.into_iter().take(round) {
                    if acked.is_some_and(|a| a >= size) {
                        continue;
                    }
                    let probe = wire::mtu_probe_frame(session, token, size);
                    let _ = socket.send_to(&probe, send_to).await;
                }
            }
            result = socket.recv_from(&mut buf) => {
                let Ok((len, src)) = result else { continue };
                let src = canonical(src);
                if src != peer {
                    continue;
                }
                let frame = &buf[..len];
                if wire::is_mtu_probe(frame) {
                    answer_mtu_probe(socket, frame, src, session, token).await;
                    continue;
                }
                // +ciris (re-review D/E): a knock is never data.
                if wire::is_knock(frame) {
                    continue;
                }
                match wire::parse_punch_frame(frame, session, token) {
                    Some((PunchKind::Ack, seq)) => {
                        if let Some(size) = wire::mtu_probe_acked_size(seq) {
                            if wire::MTU_PROBE_STEPS.contains(&size) {
                                acked = acked.max(Some(size));
                                first_ack.get_or_insert_with(tokio::time::Instant::now);
                            }
                        }
                    }
                    Some((PunchKind::Punch, seq)) => {
                        let ack = wire::punch_frame(PunchKind::Ack, session, token, seq);
                        let _ = socket.send_to(&ack, on_socket(socket, src)).await;
                    }
                    None => {
                        if wire::punch_frame_kind(frame).is_none()
                            && !frame.is_empty()
                            && frame.len() <= EARLY_DATAGRAM_MAX
                            && early.len() < EARLY_MAX
                            && early_bytes + frame.len() <= EARLY_MAX_BYTES
                        {
                            early_bytes += frame.len();
                            early.push(frame.to_vec());
                        }
                    }
                }
            }
        }
    }
}

/// +ciris (leviculum#133): when a direct interface asks its path for the sizes
/// it is not known to carry, from when it came up. The probe before it had what
/// the punch left of its window, and on a line that was slow or busy right then,
/// or lost what it was sent, that is too little. A few times and ever further
/// apart: a path that drops a size goes on dropping it.
const PATH_ASKED_AT: [Duration; 5] = [
    Duration::from_secs(5),
    Duration::from_secs(30),
    Duration::from_secs(120),
    Duration::from_secs(600),
    Duration::from_secs(1_800),
];
/// And how long a size has to be answered before the next smaller one is asked
/// for.
const PATH_ANSWER: Duration = Duration::from_secs(3);

/// What it takes to ask the path of a direct interface.
struct PathAsk {
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    session: SessionId,
    token: [u8; 32],
    /// What the path is known to carry.
    known: u32,
    /// The largest size acked, as the interface's task hears it; closed when
    /// that ends.
    acked: watch::Receiver<u32>,
    rounds: &'static [Duration],
    answer: Duration,
}

/// +ciris (leviculum#133): ask the path of the direct interface
/// `interface_index` until it is known to carry the largest size, or the
/// interface is gone, and report each larger one it is found to carry. The link
/// is in use by now and nothing waits for the answer, so one datagram goes out
/// at a time, the largest first. An answer to [`probe_path_mtu`] that comes
/// after that gave up counts too.
async fn ask_path_mtu(ask: PathAsk, interface_index: usize, outcomes: mpsc::Sender<Outcome>) {
    let PathAsk {
        socket,
        peer,
        session,
        token,
        mut known,
        mut acked,
        rounds,
        answer,
    } = ask;
    let up = tokio::time::Instant::now();
    let to = on_socket(&socket, peer);
    let mut asks = std::collections::VecDeque::new();
    for round in rounds {
        for (size, nth) in wire::MTU_PROBE_STEPS.into_iter().zip(0..) {
            asks.push_back((up + *round + answer * nth, size));
        }
    }
    while known < wire::MTU_PROBE_STEPS[0] {
        let next = asks.front().copied();
        tokio::select! {
            more = async { acked.wait_for(|size| *size > known).await.map(|size| *size) } => {
                let Ok(size) = more else {
                    return;
                };
                known = size;
                let found = Outcome::PathMtu { interface_index, mtu: size };
                if outcomes.send(found).await.is_err() {
                    return;
                }
            }
            () = tokio::time::sleep_until(next.map_or(up, |(at, _)| at)), if next.is_some() => {
                asks.pop_front();
                let size = next.map_or(0, |(_, size)| size);
                if size > known && socket.writable().await.is_ok() {
                    // Not to be fragmented, this datagram alone: the link goes
                    // on sending beside it.
                    let fragmenting = pmtu::dont_fragment(&socket);
                    let _ = socket.try_send_to(&wire::mtu_probe_frame(&session, &token, size), to);
                    pmtu::restore(&socket, fragmenting);
                }
            }
        }
    }
}

/// +ciris (leviculum#104): ack the peer's path-MTU probe if it is this
/// session's and arrived whole.
pub(crate) async fn answer_mtu_probe(
    socket: &UdpSocket,
    frame: &[u8],
    src: SocketAddr,
    session: &SessionId,
    token: &[u8; 32],
) {
    if let Some(seq) = wire::parse_mtu_probe(frame, session, token) {
        let ack = wire::punch_frame(PunchKind::Ack, session, token, seq);
        let _ = socket.send_to(&ack, on_socket(socket, src)).await;
    }
}

/// +ciris: `addr` with an IPv4-mapped IPv6 address turned back into IPv4,
/// which is how a dual-stack socket reports an IPv4 peer.
pub(crate) fn canonical(addr: SocketAddr) -> SocketAddr {
    match addr {
        SocketAddr::V6(v6) => match v6.ip().to_ipv4_mapped() {
            Some(v4) => SocketAddr::new(v4.into(), v6.port()),
            None => addr,
        },
        SocketAddr::V4(_) => addr,
    }
}

/// +ciris: `addr` in the form `socket` can send to: an IPv4 address goes
/// IPv4-mapped on an IPv6 (dual-stack) socket.
pub(crate) fn on_socket(socket: &UdpSocket, addr: SocketAddr) -> SocketAddr {
    let socket_v6 = socket.local_addr().is_ok_and(|a| a.is_ipv6());
    match addr {
        SocketAddr::V4(v4) if socket_v6 => {
            SocketAddr::new(v4.ip().to_ipv6_mapped().into(), v4.port())
        }
        _ => addr,
    }
}

/// +ciris: the session socket. Dual-stack where the host allows it, so one
/// socket (one NAT mapping, one interface) can punch the peer's IPv4 public
/// address and its global IPv6 address at once; plain IPv4 otherwise.
fn bind_session_socket(server: SocketAddr) -> io::Result<std::net::UdpSocket> {
    use socket2::{Domain, Protocol, Socket, Type};
    let dual = Socket::new(Domain::IPV6, Type::DGRAM, Some(Protocol::UDP)).and_then(|s| {
        s.set_only_v6(false)?;
        s.bind(&SocketAddr::from(([0u16; 8], 0)).into())?;
        Ok(s)
    });
    let socket: std::net::UdpSocket = match dual {
        Ok(s) => s.into(),
        Err(e) => {
            tracing::debug!("direct link: no dual-stack socket ({e}), IPv4 only");
            let bind = if server.is_ipv4() {
                SocketAddr::from(([0, 0, 0, 0], 0))
            } else {
                SocketAddr::from(([0u16; 8], 0))
            };
            std::net::UdpSocket::bind(bind)?
        }
    };
    socket.set_nonblocking(true)?;
    Ok(socket)
}

/// The punch targets: `peer` first, then each alternate not already there.
fn alloc_targets(peer: SocketAddr, alternates: &[SocketAddr]) -> Vec<SocketAddr> {
    let mut targets = vec![peer];
    for a in alternates {
        if !targets.contains(a) {
            targets.push(*a);
        }
    }
    targets
}

/// +ciris — this socket's host candidates, on its port ([`pick_candidates`]):
/// the global IPv6 and the IPv4 address the OS would send from by default, then
/// (leviculum#121) those of the other interfaces. The default ones are learned
/// by connecting a throwaway UDP socket, which sends nothing.
///
/// With a facilitator on this machine the ends share it, and no address of
/// another interface brings them closer.
fn host_candidates(socket: &UdpSocket, server: SocketAddr) -> Vec<SocketAddr> {
    let Ok(local) = socket.local_addr() else {
        return Vec::new();
    };
    // Public resolvers' addresses; only the route to them is looked up.
    let v6_internet: SocketAddr = "[2001:4860:4860::8888]:53".parse().expect("literal");
    let v4_internet: SocketAddr = "8.8.8.8:53".parse().expect("literal");
    let route = |bind: SocketAddr, toward: SocketAddr| -> Option<IpAddr> {
        let probe = std::net::UdpSocket::bind(bind).ok()?;
        probe.connect(toward).ok()?;
        Some(probe.local_addr().ok()?.ip())
    };
    let server = canonical(server);
    let v4 = route(
        SocketAddr::from(([0, 0, 0, 0], 0)),
        if server.is_ipv4() {
            server
        } else {
            v4_internet
        },
    );
    let dual = local.is_ipv6();
    let v6 = dual.then(|| route(SocketAddr::from(([0u16; 8], 0)), v6_internet));
    let interfaces: Vec<(String, IpAddr)> = if server.ip().is_loopback() {
        Vec::new()
    } else {
        if_addrs::get_if_addrs()
            .unwrap_or_default()
            .into_iter()
            .filter(|i| i.oper_status != if_addrs::IfOperStatus::Down)
            .map(|i| (i.name.clone(), i.ip()))
            .collect()
    };
    pick_candidates([v6.flatten(), v4], &interfaces)
        .into_iter()
        .filter(|ip| dual || ip.is_ipv4())
        .map(|ip| SocketAddr::new(ip, local.port()))
        .collect()
}

/// +ciris (leviculum#121): which of this host's addresses the peer is told, at
/// most [`wire::MAX_LOCAL_CANDIDATES`]: the `default` ones, then of every other
/// interface its first private IPv4 address, which helps where the peer is on
/// that network too. A public one of another interface is not told: with a VPN
/// as the default route it is what the VPN hides. Left out is also what no
/// other host reaches: unspecified, loopback and link-local addresses, IPv6
/// that is not global, and the bridges of containers.
fn pick_candidates(default: [Option<IpAddr>; 2], interfaces: &[(String, IpAddr)]) -> Vec<IpAddr> {
    let usable = |ip: &IpAddr| match ip {
        IpAddr::V4(ip) => !ip.is_unspecified() && !ip.is_loopback() && !ip.is_link_local(),
        IpAddr::V6(ip) => leviculum_core::direct_link::session::is_global_v6(ip),
    };
    let private = |ip: &IpAddr| {
        ip.is_ipv4() && crate::port_mapping::netinfo::non_public_reason(*ip).is_some()
    };
    let mut out: Vec<IpAddr> = default.into_iter().flatten().filter(usable).collect();
    let mut done: Vec<&str> = interfaces
        .iter()
        .filter(|(_, ip)| out.contains(ip))
        .map(|(name, _)| name.as_str())
        .collect();
    let bridge = |name: &str| {
        ["docker", "veth", "br-"]
            .iter()
            .any(|p| name.starts_with(p))
    };
    for (name, ip) in interfaces {
        let name = name.as_str();
        if usable(ip) && private(ip) && !bridge(name) && !done.contains(&name) && !out.contains(ip)
        {
            done.push(name);
            out.push(*ip);
        }
    }
    out.truncate(wire::MAX_LOCAL_CANDIDATES);
    out
}

/// +ciris (leviculum#100): an id in hex, as the node's log lines print link
/// and session ids.
fn hex_short(id: &[u8]) -> String {
    id.iter().map(|b| format!("{b:02x}")).collect()
}

/// +ciris (leviculum#100): the driver's jobs, each with the link its
/// session upgrades, under one hold of the core lock.
pub(crate) fn take_jobs(
    core: &mut crate::driver::StdNodeCore,
) -> Vec<(DirectLinkJob, Option<Label>)> {
    core.take_direct_link_jobs()
        .into_iter()
        .map(|job| {
            let label = match &job {
                DirectLinkJob::Probe { session, .. } | DirectLinkJob::Punch { session, .. } => {
                    core.direct_link_session_link(session).map(|link| Label {
                        link: hex_short(link.as_bytes()),
                        peer: core
                            .direct_link_peer_hash(&link)
                            .map_or_else(|| "-".to_string(), |h| hex_short(&h)),
                    })
                }
                _ => None,
            };
            (job, label)
        })
        .collect()
}

/// +ciris (leviculum#100): what the driver's log lines name a session by:
/// its link and its peer's hash, in hex, never an address.
#[derive(Debug, Clone)]
pub(crate) struct Label {
    link: String,
    peer: String,
}

impl Default for Label {
    fn default() -> Self {
        Label {
            link: "-".into(),
            peer: "-".into(),
        }
    }
}

/// +ciris (leviculum#100): a NAT probe outside any session
/// ([`Outcome::NatProbed`]): record its NAT type. A session's own report
/// rides its [`Outcome::Probed`] and the driver records it before the
/// probe's findings.
pub(crate) fn nat_probed(
    core: &mut crate::driver::StdNodeCore,
    report: leviculum_core::direct_link::NatReport,
) -> leviculum_core::transport::TickOutput {
    core.record_nat_report(None, report)
}

/// +ciris (consolidation of leviculum#100 with the punch line): how long a
/// session's discovery waits, once its own probes are done, for the NAT-type
/// probe that ran beside them from a fresh socket. Past it the session's
/// report is left out (its outcome then records no NAT type), so the type
/// never delays a READY by more than this.
const NAT_REPORT_WAIT: Duration = Duration::from_millis(500);

/// +ciris: this socket's global IPv6 address among its own candidates: the one
/// address a peer elsewhere can reach that no facilitator has to name. Never a
/// local-network address, which says nothing to a peer elsewhere.
fn global_v6_of(local: &[SocketAddr]) -> Option<SocketAddr> {
    local
        .iter()
        .find(|a| match canonical(**a).ip() {
            std::net::IpAddr::V6(ip) => leviculum_core::direct_link::session::is_global_v6(&ip),
            std::net::IpAddr::V4(_) => false,
        })
        .copied()
}

// Facilitator

/// Answer RNSP and STUN Binding requests on `port`, telling each prober the
/// address its datagram arrived from. Runs until aborted. Rate limited by
/// [`ReplyLimit`].
///
/// +ciris (leviculum#100): a padded request (as a peer probe sends) gets an
/// answer no larger than itself; the bare 21-byte request every prober has
/// always sent is answered as before, with its 28 or 40 bytes.
///
/// +ciris (gap 5): it answers change requests (the filtering test) from
/// another port always, and from `alt_ip` (a second local IP of this host)
/// when given.
///
/// +ciris: on a host with several addresses it answers from the one that was
/// asked, where the kernel says which (Linux and Android). Nobody takes an answer
/// from another one, and few routers let it through.
///
/// +ciris (leviculum#48): an address that the host blocked gets no answer.
pub(crate) async fn spawn_facilitator_with(
    port: u16,
    alt_ip: Option<std::net::IpAddr>,
    guard: &Arc<Guard>,
) -> io::Result<AbortHandle> {
    let socket = UdpSocket::bind(SocketAddr::from(([0, 0, 0, 0], port))).await?;
    let other_ip = match alt_ip {
        Some(ip) => match UdpSocket::bind(SocketAddr::new(ip, 0)).await {
            Ok(s) => Some(s),
            Err(e) => {
                // No address in the line (the no-addresses rule).
                tracing::warn!(
                    "direct link: the facilitator cannot answer from its second IP: {e}"
                );
                None
            }
        },
        None => None,
    };
    Ok(serve_facilitator_with(socket, other_ip, Arc::clone(guard)))
}

/// [`spawn_facilitator_with`] on a socket the caller holds: a test that picks a
/// free port, lets it go and binds it again can lose it to another test.
#[cfg(test)]
pub(crate) fn serve_facilitator(socket: UdpSocket) -> AbortHandle {
    serve_facilitator_with(socket, None, Guard::quiet())
}

/// +ciris (gap 5): a socket on the facilitator's own IP and another port,
/// for the changed answers "from another port".
fn other_port_socket(primary: &UdpSocket) -> Option<UdpSocket> {
    let ip = primary.local_addr().ok()?.ip();
    let socket = std::net::UdpSocket::bind(SocketAddr::new(ip, 0)).ok()?;
    socket.set_nonblocking(true).ok()?;
    UdpSocket::from_std(socket).ok()
}

/// +ciris (gap 5): answer a change request: each changed answer asked for
/// that this facilitator can send, then the confirmation naming them, from
/// the address probed. Every answer is an RNSP answer plus one byte, so the
/// three together are never larger than the request
/// ([`wire::RNSP_CHANGE_REQUEST_LEN`]).
async fn answer_change_request(
    socket: &UdpSocket,
    other_port: Option<&UdpSocket>,
    other_ip: Option<&UdpSocket>,
    nonce: &[u8; 16],
    changes: u8,
    src: SocketAddr,
    asked: Option<std::net::Ipv4Addr>,
) {
    let is_asked = |s: &UdpSocket| asked.is_some_and(|a| s.local_addr().is_ok_and(|l| l.ip() == a));
    let other_ip = other_ip.filter(|s| !is_asked(s));
    let mut sent = 0u8;
    for (bit, from, as_ip) in [
        (wire::RNSP_CHANGE_PORT, other_port, asked),
        (wire::RNSP_CHANGE_IP, other_ip, None),
    ] {
        let Some(from) = from.filter(|_| changes & bit != 0) else {
            continue;
        };
        let answer = wire::rnsp_change_response(nonce, &src, bit);
        let to = on_socket(from, src);
        if udp_batch::send_as(from, as_ip, &answer, to).await.is_ok() {
            sent |= bit;
        }
    }
    let confirm = wire::rnsp_change_response(nonce, &src, wire::RNSP_CHANGE_CONFIRM | sent);
    let _ = udp_batch::send_as(socket, asked, &confirm, src).await;
}

/// [`serve_facilitator`], with a socket on a second IP for change requests.
fn serve_facilitator_with(
    socket: UdpSocket,
    other_ip: Option<UdpSocket>,
    guard: Arc<Guard>,
) -> AbortHandle {
    // By role, never by number (the no-addresses rule covers ports).
    tracing::info!("direct link: facilitator listening (udp)");
    let other_port = other_port_socket(&socket);
    udp_batch::say_who_was_asked(&socket);
    let task = tokio::spawn(async move {
        let mut buf = [0u8; 576];
        let mut limit = ReplyLimit::new();
        loop {
            let (len, src, asked) = match udp_batch::recv_asked(&socket, &mut buf).await {
                Ok(r) => r,
                Err(e) => {
                    tracing::debug!("direct link: facilitator recv error: {e}");
                    continue;
                }
            };
            // A stateless responder must not be a reflector (third review
            // N4): at most FACILITATOR_REPLIES_PER_SEC replies per source.
            let now = std::time::Instant::now();
            if !limit.allow(src, now) || !guard.lets_in(src.ip(), false, now) {
                continue;
            }
            let request = &buf[..len];
            let answer = if let Some(answer) =
                leviculum_core::direct_link::nat::answer_peer_probe(request, &src)
            {
                answer
            } else if let Some(nonce) = wire::parse_rnsp_request(request) {
                wire::rnsp_response(&nonce, &src)
            } else if let Some((nonce, changes)) = wire::parse_rnsp_change_request(request) {
                answer_change_request(
                    &socket,
                    other_port.as_ref(),
                    other_ip.as_ref(),
                    &nonce,
                    changes,
                    src,
                    asked,
                )
                .await;
                continue;
            } else if let Some(txn) = wire::parse_stun_binding_request(request) {
                wire::stun_binding_response(&txn, &src)
            } else {
                continue;
            };
            let _ = udp_batch::send_as(&socket, asked, &answer, src).await;
        }
    });
    task.abort_handle()
}

/// +ciris (third review N4, fourth review C): what a facilitator port
/// answers. One source (IP and port: one prober's socket) gets
/// [`FACILITATOR_REPLIES_PER_SEC`] a second; one IP, all its ports together,
/// [`FACILITATOR_IP_REPLIES_PER_SEC`], so a carrier-NAT address shared by
/// many subscribers is not held to one prober's rate; the whole port
/// [`FACILITATOR_GLOBAL_REPLIES_PER_SEC`]. A full table forgets its least
/// recently used entries instead of refusing newcomers. Honest probers send
/// a handful per proposal.
pub(crate) const FACILITATOR_REPLIES_PER_SEC: f64 = 10.0;
pub(crate) const FACILITATOR_IP_REPLIES_PER_SEC: f64 = 200.0;
pub(crate) const FACILITATOR_GLOBAL_REPLIES_PER_SEC: f64 = 5_000.0;
pub(crate) const FACILITATOR_SOURCES: usize = 4_096;

/// Reply buckets for a facilitator port.
pub(crate) struct ReplyLimit {
    sources: LruMap<SocketAddr, Bucket>,
    ips: LruMap<std::net::IpAddr, Bucket>,
    global: Bucket,
}

/// Take a token from the bucket of `key`, a full one if there is none yet.
fn take_from<K: std::hash::Hash + Eq>(
    buckets: &mut LruMap<K, Bucket>,
    key: K,
    rate: f64,
    now: std::time::Instant,
) -> bool {
    if let Some(bucket) = buckets.get_mut(&key) {
        return bucket.take(rate, now);
    }
    let mut bucket = Bucket {
        tokens: rate,
        at: now,
    };
    let granted = bucket.take(rate, now);
    buckets.insert(key, bucket);
    granted
}

impl ReplyLimit {
    pub(crate) fn new() -> Self {
        ReplyLimit {
            sources: LruMap::new(FACILITATOR_SOURCES),
            ips: LruMap::new(FACILITATOR_SOURCES),
            global: Bucket {
                tokens: FACILITATOR_GLOBAL_REPLIES_PER_SEC,
                at: std::time::Instant::now(),
            },
        }
    }

    /// May this source get a reply now? The source's bucket, its IP's,
    /// then the port's; a refusal at one spends nothing further on.
    pub(crate) fn allow(&mut self, src: SocketAddr, now: std::time::Instant) -> bool {
        let src = canonical(src);
        take_from(&mut self.sources, src, FACILITATOR_REPLIES_PER_SEC, now)
            && take_from(&mut self.ips, src.ip(), FACILITATOR_IP_REPLIES_PER_SEC, now)
            && self.global.take(FACILITATOR_GLOBAL_REPLIES_PER_SEC, now)
    }

    #[cfg(test)]
    fn tracked(&self) -> usize {
        self.sources.len()
    }
}

/// Aborts a task when dropped: ties the facilitator's lifetime to the event
/// loop's.
pub(crate) struct AbortOnDrop(pub(crate) AbortHandle);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

// Runtime

/// What a probe or punch task reports back to the event loop.
#[derive(Debug)]
pub(crate) enum Outcome {
    Probed {
        session: SessionId,
        public: Option<SocketAddr>,
        /// +ciris: the probe socket's host candidates.
        local: Vec<SocketAddr>,
        /// +ciris: the ports this node predicts its NAT will map toward the
        /// peer (empty: one mapping, or no steady step).
        predicted: Vec<u16>,
        /// +ciris: this node's NAT allocates at random (birthday approach).
        birthday: bool,
        /// +ciris: on what evidence (two observers, or own evidence alone).
        evidence: EdmEvidence,
        /// +ciris: the NAT's mapping, for `NodeEvent::DirectLinkProbed`.
        class: NatClass,
        /// +ciris: a second observer answered this probe.
        second_answered: bool,
        /// +ciris (gap 5): an observer at another IP answered.
        distinct_ip: bool,
        /// +ciris (gap 5): an observer saw another public IP (pooling).
        pooled: bool,
        /// +ciris (gap 5): the NAT's filtering.
        filtering: NatFiltering,
        /// +ciris (gap 1): where the session socket is reachable from
        /// anywhere: its router mapping, or its own address on no NAT.
        /// Always `None` while punch port mapping is off.
        reachable: Option<SocketAddr>,
        /// +ciris (leviculum#100): the NAT type the probe found beside the
        /// session's own probes, when it ran in time (not when the socket
        /// failed to bind).
        nat: Option<Box<leviculum_core::direct_link::NatReport>>,
    },
    /// +ciris (leviculum#100): a NAT re-probe outside any session.
    NatProbed {
        report: Box<leviculum_core::direct_link::NatReport>,
    },
    Punched {
        session: SessionId,
        peer: Option<SocketAddr>,
        /// Datagrams the peer sent before this end finished punching.
        early: Vec<Vec<u8>>,
        /// +ciris (leviculum#104): the largest probe step the path carried,
        /// which the interface signals; `None` signals no MTU (base 500).
        mtu: Option<u32>,
        /// +ciris: the birthday socket the peer reached, when the path runs
        /// on it rather than on the session's probe socket.
        socket: Option<Arc<UdpSocket>>,
        /// +ciris: what this side's punch sent beyond plain punches.
        counts: leviculum_core::direct_link::PunchCounts,
    },
    /// +ciris (leviculum#133): the path of a direct interface carries more
    /// than it was registered with.
    PathMtu { interface_index: usize, mtu: u32 },
}

/// +ciris: what a punch job says about escalation and settling, as the
/// runtime passes it on.
#[derive(Debug, Clone, Copy)]
pub(crate) struct PunchJobPlan {
    spray: bool,
    escalate: bool,
    link: [u8; 16],
    identity: Option<[u8; 16]>,
    escalated_window: bool,
    nomination: Option<Role>,
    nomination_secret: Option<wire::NominationSecret>,
    /// +ciris (gap 1): the peer's reachable address, and the reversal.
    peer_reachable: Option<SocketAddr>,
    reversal: Reversal,
    reversal_hold: Duration,
    /// +ciris (strategy order): see [`HeadStart::each`].
    head_start: Duration,
}

/// +ciris (gap 5): the host's observers, one slot each, filled as each
/// resolves.
type ObserverSlots = Arc<std::sync::Mutex<Vec<Option<(SocketAddr, ProbeProtocol)>>>>;

/// The sockets and tasks behind the node's direct-link sessions. Owned by
/// the event loop.
pub(crate) struct DirectLinkRuntime {
    outcomes: mpsc::Sender<Outcome>,
    /// +ciris (leviculum#48): the addresses that the host blocked, and what a
    /// peer may send.
    guard: Arc<Guard>,
    /// Each session's socket: bound by the probe, reused by the punch, and
    /// finally owned by the interface.
    sockets: HashMap<SessionId, Arc<UdpSocket>>,
    tokens: HashMap<SessionId, [u8; 32]>,
    tasks: HashMap<SessionId, AbortHandle>,
    /// Direct interfaces sent for registration, not yet registered.
    registering: HashMap<InterfaceId, SessionId>,
    /// +ciris (leviculum#133): those of them whose path is to be asked again
    /// what it carries.
    asking: HashMap<InterfaceId, PathAsk>,
    /// Live direct interfaces' I/O tasks, by interface index.
    interfaces: HashMap<usize, AbortHandle>,
    /// Repeats of a new direct interface's announces, due at the instant
    /// given. The first announce goes out on registration, possibly while
    /// the peer is still punching, and its punch loop discards anything
    /// that is not a punch frame (Codex review on #74).
    reannounce: Vec<(std::time::Instant, usize)>,
    timing: DirectUdpTiming,
    /// +ciris (leviculum#99): the timing of an interface whose peer acks
    /// sequenced keepalives.
    fast_timing: DirectUdpTiming,
    /// +ciris: sessions whose peer acks sequenced keepalives (both ends run
    /// the two-sided commit), so their interface uses the fast liveness.
    fast_liveness: HashMap<SessionId, bool>,
    /// +ciris (leviculum#100): servers probed beside the facilitator, for
    /// the NAT type: this node's own facilitator first, then
    /// `nat_probe_addrs`.
    nat_servers: Vec<NatProbeServer>,
    /// +ciris (leviculum#100): the link and peer each session upgrades, for
    /// the log lines.
    labels: HashMap<SessionId, Label>,
    /// +ciris (leviculum#100): each live direct interface's peer address,
    /// probed for the NAT type; mirrored in `extras.peers` for
    /// `ReticulumNode::probe_nat`.
    peers: HashMap<usize, SocketAddr>,
    /// +ciris (leviculum#100): the host's extras, and this node's settings,
    /// for re-probes.
    extras: DirectLinkExtras,
    settings: DirectLinkSettings,
    /// +ciris (leviculum#100): when the NAT is probed again.
    reprobe: nat::Reprobe,
    /// +ciris: sessions whose own NAT allocates at random, from the probe:
    /// their punch holds birthday sockets open.
    birthday: HashMap<SessionId, EdmEvidence>,
    /// +ciris (review item 6, re-review 8): this node's facilitators,
    /// resolved in the background: the stand-ins for the one a job names, and
    /// observers the session socket also probes.
    facilitators: Arc<Facilitators>,
    /// +ciris (gap 5): the host's observers at other IPs, each resolved in
    /// the background; a slot stays `None` until
    /// its observer resolves.
    observers: ObserverSlots,
    observer_resolvers: Vec<AbortOnDrop>,
    /// +ciris (gap 1): the router mapper, while punch port mapping is on.
    port_map: Option<Arc<crate::port_mapping::session::SessionPortMapper>>,
    /// +ciris (leviculum#125): the gateway the host names.
    #[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
    gateway: crate::port_mapping::engine::NamedGateway,
    /// +ciris (gap 1): the counters, kept with the switch off too (they
    /// count the peer side: a reachable peer dialled).
    port_map_counters: Arc<crate::port_mapping::session::Counters>,
    /// +ciris (gap 1): each session socket's mapping, until the session
    /// ends or its interface takes it over.
    mappings: HashMap<SessionId, crate::port_mapping::session::SessionMapping>,
    /// +ciris (gap 1): mappings the live direct interfaces run on, by
    /// interface index; deleted when the interface closes.
    iface_mappings: HashMap<usize, crate::port_mapping::session::SessionMapping>,
}

impl DirectLinkRuntime {
    pub(crate) fn new(
        outcomes: mpsc::Sender<Outcome>,
        facilitators: Arc<Facilitators>,
        guard: Arc<Guard>,
    ) -> Self {
        DirectLinkRuntime {
            outcomes,
            guard,
            sockets: HashMap::new(),
            tokens: HashMap::new(),
            tasks: HashMap::new(),
            registering: HashMap::new(),
            asking: HashMap::new(),
            interfaces: HashMap::new(),
            reannounce: Vec::new(),
            timing: DirectUdpTiming::default(),
            fast_timing: DirectUdpTiming::fast(),
            fast_liveness: HashMap::new(),
            nat_servers: Vec::new(),
            labels: HashMap::new(),
            peers: HashMap::new(),
            extras: DirectLinkExtras::default(),
            settings: DirectLinkSettings::default(),
            reprobe: nat::Reprobe::new(std::time::Instant::now()),
            birthday: HashMap::new(),
            facilitators,
            observers: Arc::new(std::sync::Mutex::new(Vec::new())),
            observer_resolvers: Vec::new(),
            port_map: None,
            gateway: Default::default(),
            port_map_counters: Arc::default(),
            mappings: HashMap::new(),
            iface_mappings: HashMap::new(),
        }
    }

    /// +ciris (leviculum#99, #100): take the host's keepalive, and the
    /// servers probed beside each session's facilitator for the NAT type.
    pub(crate) fn configure(&mut self, settings: &DirectLinkSettings, extras: DirectLinkExtras) {
        if let Some((keepalive, inactivity)) = extras.keepalive {
            self.set_fast_timing(keepalive, inactivity);
        }
        self.timing.answer_probes = extras.answer_probes;
        self.fast_timing.answer_probes = extras.answer_probes;
        self.nat_servers = nat::nat_servers(settings, extras.nat_probe_servers.clone());
        self.settings = settings.clone();
        self.extras = extras;
    }

    /// +ciris (leviculum#100): the live direct-link peers' addresses.
    fn peer_addrs(&self) -> Vec<SocketAddr> {
        let mut peers: Vec<SocketAddr> = self.peers.values().copied().collect();
        peers.sort();
        peers
    }

    /// +ciris (leviculum#100): the peer set changed; share it, and see
    /// whether a new address makes a re-probe due.
    fn peers_changed(&mut self, added: Option<SocketAddr>) {
        let peers = self.peer_addrs();
        *self.extras.peers.lock_recover() = peers;
        if let Some(peer) = added {
            self.reprobe
                .peer_seen(canonical(peer).ip(), std::time::Instant::now());
        }
    }

    /// +ciris (leviculum#100): start a NAT re-probe if one is due: this
    /// node's facilitator, the host's servers and the live peers, from a
    /// fresh socket, recorded as a probe outside any session.
    fn start_due_reprobe(&mut self, now: std::time::Instant) {
        if !self.reprobe.take_due(now) {
            return;
        }
        let peers = self.peer_addrs();
        self.reprobe
            .probed(peers.iter().map(|p| canonical(*p).ip()));
        let (settings, extras) = (self.settings.clone(), self.extras.clone());
        let outcomes = self.outcomes.clone();
        tokio::spawn(async move {
            match nat::probe_nat_now(&settings, &extras).await {
                Ok(report) => {
                    let _ = outcomes
                        .send(Outcome::NatProbed {
                            report: Box::new(report),
                        })
                        .await;
                }
                Err(e) => tracing::debug!("direct link: NAT re-probe not run: {e}"),
            }
        });
    }

    /// +ciris (leviculum#100): [`Self::run`], for a job of the session that
    /// upgrades `link` (named in the log lines).
    pub(crate) fn run_on(&mut self, job: DirectLinkJob, label: Option<Label>) {
        if let (
            DirectLinkJob::Probe { session, .. } | DirectLinkJob::Punch { session, .. },
            Some(label),
        ) = (&job, label)
        {
            self.labels.insert(*session, label);
        }
        self.run(job);
    }

    /// The link and peer a session upgrades, in hex, or `-`.
    fn label(&self, session: &SessionId) -> Label {
        self.labels.get(session).cloned().unwrap_or_default()
    }

    /// +ciris (leviculum#99): the keepalive interval and silence bound of a
    /// direct interface whose peer acks sequenced keepalives.
    pub(crate) fn set_fast_timing(&mut self, keepalive: Duration, inactivity: Duration) {
        self.fast_timing = DirectUdpTiming::fast_with(keepalive, inactivity);
    }

    /// +ciris (gap 5): the host's observers at other IPs (at most
    /// [`MAX_OBSERVERS`]), each resolved now and every RESOLVE_REFRESH
    /// (RESOLVE_RETRY while it does not resolve), each lookup bounded.
    pub(crate) fn set_observers(&mut self, observers: Vec<String>, protocol: ProbeProtocol) {
        self.observer_resolvers.clear();
        let observers: Vec<String> = observers.into_iter().take(MAX_OBSERVERS).collect();
        *self.observers.lock().unwrap_or_else(|e| e.into_inner()) = vec![None; observers.len()];
        for (slot, addr) in observers.into_iter().enumerate() {
            let cache = Arc::clone(&self.observers);
            self.observer_resolvers.push(AbortOnDrop(
                tokio::spawn(async move {
                    loop {
                        let wait = match resolve_facilitator(&addr).await {
                            Ok(resolved) => {
                                if let Some(s) = cache
                                    .lock()
                                    .unwrap_or_else(|e| e.into_inner())
                                    .get_mut(slot)
                                {
                                    *s = Some((resolved, protocol));
                                }
                                RESOLVE_REFRESH
                            }
                            Err(_) => RESOLVE_RETRY,
                        };
                        tokio::time::sleep(wait).await;
                    }
                })
                .abort_handle(),
            ));
        }
    }

    /// +ciris (gap 5): every observer resolved so far: this node's
    /// facilitators first (the one that answers is left out where they are
    /// used), then the host's observers, each once, at most
    /// [`MAX_OBSERVERS`] beside the one that answers.
    fn observers_cached(&self) -> Vec<(SocketAddr, ProbeProtocol)> {
        let mut out: Vec<(SocketAddr, ProbeProtocol)> = Vec::new();
        let rest = self
            .observers
            .lock()
            .unwrap_or_else(|e| e.into_inner())
            .clone();
        for o in self
            .facilitators
            .resolved()
            .into_iter()
            .chain(rest.into_iter().flatten())
        {
            if out.len() <= MAX_OBSERVERS
                && !out.iter().any(|(a, _)| canonical(*a) == canonical(o.0))
            {
                out.push(o);
            }
        }
        out
    }

    /// +ciris (gap 1): the counters a node shares with its host. Set before
    /// the run starts; the runtime counts into them.
    pub(crate) fn set_port_map_counters(
        &mut self,
        counters: Arc<crate::port_mapping::session::Counters>,
    ) {
        self.port_map_counters = counters;
    }

    /// +ciris (leviculum#125): the gateway the host names, for the sessions'
    /// mappings. Set before [`set_port_mapping`](Self::set_port_mapping).
    pub(crate) fn set_named_gateway(&mut self, gateway: crate::port_mapping::engine::NamedGateway) {
        self.gateway = gateway;
    }

    /// +ciris (gap 1): turn punch port mapping on (or off) for this run.
    /// `identity_hash` names this node's UPnP entries (hashed, see
    /// [`crate::port_mapping`]). Without the `port-mapping` feature it stays
    /// off (the settings refuse on at build).
    pub(crate) fn set_port_mapping(&mut self, enabled: bool, identity_hash: &[u8]) {
        self.port_map = None;
        if !enabled {
            self.port_map_counters
                .enabled
                .store(false, std::sync::atomic::Ordering::Relaxed);
            return;
        }
        #[cfg(feature = "port-mapping")]
        {
            use crate::port_mapping::{clients, session, upnp_tag};
            let reclaim = Arc::new(clients::ReclaimOnce::new(Arc::clone(
                &self.port_map_counters.reclaim,
            )));
            let discover = Arc::new(clients::SystemDiscover::for_sessions(
                self.gateway.new_reader(),
                crate::port_mapping::PortMappingConfig::default().methods,
                upnp_tag(identity_hash),
                reclaim,
            ));
            self.port_map = Some(Arc::new(session::SessionPortMapper::new(
                discover,
                Arc::clone(&self.port_map_counters),
            )));
            self.port_map_counters
                .enabled
                .store(true, std::sync::atomic::Ordering::Relaxed);
            tracing::info!("direct link: punch port mapping is on");
        }
        #[cfg(not(feature = "port-mapping"))]
        let _ = identity_hash;
    }

    /// +ciris: the host's switch moved while this run goes on. Off deletes
    /// every mapping it holds without holding up the event loop for the
    /// router's answers.
    pub(crate) fn switch_port_mapping(&mut self, enabled: bool, identity_hash: &[u8]) {
        if enabled == self.port_map.is_some() {
            return;
        }
        if let Some(old) = self.port_map.take() {
            tokio::spawn(async move {
                old.shutdown(crate::port_mapping::session::STOP_BOUND).await;
            });
            self.mappings.clear();
            self.iface_mappings.clear();
            tracing::info!("direct link: punch port mapping is off");
        }
        self.set_port_mapping(enabled, identity_hash);
    }

    /// +ciris (gap 1): the clean stop: delete every mapping this run holds,
    /// bounded.
    pub(crate) async fn release_port_mappings(&mut self) {
        if let Some(mapper) = &self.port_map {
            mapper
                .shutdown(crate::port_mapping::session::STOP_BOUND)
                .await;
        }
        self.mappings.clear();
        self.iface_mappings.clear();
    }

    /// Start (or stop) whatever a node job asks for.
    pub(crate) fn run(&mut self, job: DirectLinkJob) {
        match job {
            DirectLinkJob::Probe {
                session,
                server,
                protocol,
            } => self.start_probe(session, server, protocol),
            DirectLinkJob::Punch {
                session,
                peer,
                alternates,
                predicted,
                escalate,
                link,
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
                head_start_ms,
                ..
            } => {
                self.fast_liveness.insert(session, fast_liveness);
                self.start_punch(
                    session,
                    peer,
                    alternates,
                    predicted,
                    token,
                    Duration::from_millis(start_delay_ms),
                    PunchJobPlan {
                        spray,
                        escalate,
                        link,
                        identity: peer_identity,
                        escalated_window,
                        nomination,
                        nomination_secret,
                        peer_reachable,
                        reversal,
                        reversal_hold: Duration::from_millis(reversal_hold_ms),
                        head_start: Duration::from_millis(head_start_ms),
                    },
                )
            }
            DirectLinkJob::Release { session } => self.release(&session),
            DirectLinkJob::CloseInterface { interface_index } => {
                if let Some(task) = self.interfaces.remove(&interface_index) {
                    tracing::info!("direct link: closing direct interface {interface_index}");
                    // +ciris (CIRISEdge#1030): what the link said last is in
                    // the interface's queue, or on its way there. Aborted at
                    // once it never left, and the peer kept a link that was
                    // closed.
                    tokio::spawn(async move {
                        tokio::time::sleep(CLOSE_FLUSH).await;
                        task.abort();
                    });
                }
                if self.peers.remove(&interface_index).is_some() {
                    self.peers_changed(None);
                }
                self.asking.remove(&InterfaceId(interface_index));
                // +ciris (gap 1): its router mapping goes with it.
                self.iface_mappings.remove(&interface_index);
            }
        }
    }

    fn start_probe(&mut self, session: SessionId, server: SocketAddr, protocol: ProbeProtocol) {
        let outcomes = self.outcomes.clone();
        let socket = match bind_session_socket(server).and_then(UdpSocket::from_std) {
            Ok(s) => Arc::new(s),
            Err(e) => {
                tracing::warn!("direct link: cannot bind a probe socket: {e}");
                let _ = outcomes.try_send(Outcome::Probed {
                    session,
                    public: None,
                    local: Vec::new(),
                    predicted: Vec::new(),
                    birthday: false,
                    evidence: EdmEvidence::None,
                    class: NatClass::Unknown,
                    second_answered: false,
                    nat: None,
                    distinct_ip: false,
                    pooled: false,
                    filtering: NatFiltering::Unknown,
                    reachable: None,
                });
                return;
            }
        };
        self.sockets.insert(session, Arc::clone(&socket));
        // +ciris (leviculum#100): the facilitator, the NAT probe servers and
        // the live direct-link peers, probed at once for the NAT type. From a
        // fresh socket beside the session's (consolidation): the session
        // socket asks only its facilitator and its observers (review item 6,
        // gap 5), and the two never read each other's answers. The peers
        // count as probed now, so no re-probe repeats them.
        let nat_servers = self.nat_servers.clone();
        let peers = self.peer_addrs();
        self.reprobe
            .probed(peers.iter().map(|p| canonical(*p).ip()));
        let label = self.label(&session);
        let nat_task = tokio::spawn(async move {
            let socket = UdpSocket::from_std(bind_session_socket(server).ok()?).ok()?;
            Some(nat::probe_nat_type(&socket, Some((server, protocol)), &nat_servers, &peers).await)
        });
        let nat_abort = AbortOnDrop(nat_task.abort_handle());
        // Resolved in the background and cached (re-review item 8): never
        // a lookup per session.
        let observers = self.observers_cached();
        // +ciris (gap 1): the router is asked while the facilitator is
        // probed, from the same socket's port.
        let mapping = match (&self.port_map, socket.local_addr()) {
            // A facilitator on this machine: no router stands between the ends.
            (Some(mapper), Ok(local)) if !canonical(server).ip().is_loopback() => {
                let m = mapper.map(local.port());
                let watch = m.watch();
                self.mappings.insert(session, m);
                Some(watch)
            }
            _ => None,
        };
        let counters = Arc::clone(&self.port_map_counters);
        // The facilitators in the order they are asked: the one the job
        // names first, the others as its stand-ins.
        let mut servers = vec![(server, protocol)];
        for (addr, p) in self.facilitators.resolved() {
            if !servers
                .iter()
                .any(|(a, _)| canonical(*a) == canonical(addr))
            {
                servers.push((addr, p));
            }
        }
        let task = tokio::spawn(async move {
            let probe_start = tokio::time::Instant::now();
            let deadline = probe_start + DISCOVERY_DEADLINE;
            // +ciris (gap 5): the main probe and, beside it, the filtering
            // test, before the socket sends to anything else; a silent
            // facilitator is stood in for by the next.
            let (found, filter_seen, late) = probe_session(
                &socket,
                &servers,
                probe_start + DISCOVERY_EXTRAS_UNTIL,
                deadline,
            )
            .await;
            let (answered, which, stats) = match found {
                Some((public, which, stats)) => {
                    tracing::info!(
                        stand_in = which > 0,
                        "direct link: the facilitator answered the probe"
                    );
                    (Some(public), which, Some(stats))
                }
                None => {
                    tracing::info!("direct link: probe failed: no facilitator answered");
                    (None, 0, None)
                }
            };
            // Whoever answered is the first observer.
            let (server, protocol) = servers[which];
            let filtering = classify_filtering(filter_seen);
            let wait = extra_wait(stats.map(|s| Duration::from_millis(s.rtt_ms)));
            let local = host_candidates(&socket, server);
            // +ciris: no facilitator answers, but a global IPv6 address needs
            // none to be known: it is where the peer can reach this socket. It
            // goes where the answer would have gone, to a peer the host let
            // this session start with.
            // What the session does with it is `Session::punch` (leviculum#121).
            let public = answered.or_else(|| {
                let v6 = global_v6_of(&local);
                if v6.is_some() {
                    tracing::info!("direct link: no facilitator answered, going on with IPv6");
                }
                v6
            });
            // +ciris (review item 6, gap 5): the same session socket toward
            // the observers (this node's other facilitators or the second
            // probe port, and those the host supplied at other IPs); never a third party chosen
            // here. Only the facilitator's address family, and other
            // endpoints (re-review 6). +ciris (fourth review F): a responder's
            // READY must beat the initiator's READY_TIMEOUT (10 s), so a main
            // probe that took past DISCOVERY_EXTRAS_UNTIL skips them.
            let usable: Vec<(SocketAddr, ProbeProtocol)> = observers
                .into_iter()
                .filter(|(o, _)| second_observer_usable(server, *o))
                .take(MAX_OBSERVERS)
                .collect();
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let answers = match answered {
                Some(_) if !late && !usable.is_empty() && left >= MIN_EXTRA_BUDGET => {
                    tokio::time::timeout(left, probe_observers(&socket, &usable, 2, wait))
                        .await
                        .unwrap_or_default()
                }
                _ => Vec::new(),
            };
            // +ciris (strategy P1): the NAT-type probe that ran beside this one
            // asked the host's servers and every live direct peer, at their own
            // IPs. Its verdict was only logged; it now says what the observers
            // here could not.
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let nat = tokio::time::timeout(NAT_REPORT_WAIT.min(left), nat_task)
                .await
                .ok()
                .and_then(Result::ok)
                .flatten()
                .map(Box::new);
            drop(nat_abort);
            // +ciris (leviculum#121): an address nobody saw says nothing about
            // a NAT, and no more that anyone can reach it: an IPv6 firewall
            // stands before it. So only an answer counts from here on.
            let c = with_nat_type(
                classify_observed(server, answered, &answers, &local),
                nat.as_ref().map(|r| r.mapping),
            );
            // Our own allocation steps: on EDM, and as the fallback's
            // evidence when no observer at another IP could tell (a NAT that
            // did not keep the port and is not "no NAT"). +ciris (gap 5): a
            // late probe measures them too, inside what is left of
            // DISCOVERY_DEADLINE: before, it measured none and so had no
            // fallback spray at all (the ciris.5 known limit).
            let local_port = socket.local_addr().map(|a| a.port()).ok();
            let unclassified = c.class == NatClass::Unknown
                || (c.class == NatClass::EndpointIndependent && !c.distinct_ip);
            let measure = match (c.class, answered) {
                (NatClass::EndpointDependent, Some(_)) => true,
                (_, Some(p)) if unclassified => Some(p.port()) != local_port,
                _ => false,
            };
            let left = deadline.saturating_duration_since(tokio::time::Instant::now());
            let steps = match answered {
                Some(p) if measure && left >= MIN_EXTRA_BUDGET => {
                    allocation_steps_within(
                        server,
                        protocol,
                        p.port(),
                        local_port,
                        wait,
                        left.min(wait * 2),
                    )
                    .await
                }
                _ => None,
            };
            // +ciris: only an ANSWER ends the own-evidence fallback, and
            // (gap 5) only one from another IP when it saw the mapping
            // unchanged. A second observer that answered from the
            // facilitator's IP rules out a port-dependent mapping, not an
            // address-dependent one; one configured but silent, or skipped
            // on a late probe, leaves this node where a node with none is.
            let (predicted, birthday, evidence) = decide_classified(c, steps);
            // +ciris (gap 1): wait for the router no longer than MAP_WAIT
            // from the probe's start.
            let mapped = match mapping {
                Some(mut watch) => {
                    let mapped = watch.external_by(probe_start + MAP_WAIT).await;
                    if mapped.is_none()
                        && watch.phase() == crate::port_mapping::session::MapPhase::Asking
                    {
                        crate::port_mapping::session::Counters::bump(&counters.late);
                    }
                    mapped
                }
                None => None,
            };
            // +ciris (strategy R3b): a side anyone can reach says so, whether
            // its router forwards a port, it has no NAT, or its NAT was seen to
            // let anyone in. The tests were run and this was not told.
            let reachable = mapped.or(answered.filter(|_| open_to_all(c, filtering)));
            if reachable.is_some() && public.is_some() {
                crate::port_mapping::session::Counters::bump(&counters.advertised);
            }
            log_probe_diag(
                &session,
                &socket,
                public,
                &local,
                c,
                filtering,
                evidence,
                steps,
                predicted.len(),
                birthday,
                probe_start.elapsed().as_millis() as u64,
                stats,
                late,
            );
            tracing::info!(
                link = %label.link,
                session = %hex_short(&session),
                peer = %label.peer,
                answered = public.is_some(),
                "direct link: facilitator probed"
            );
            let _ = outcomes
                .send(Outcome::Probed {
                    session,
                    public,
                    local,
                    predicted,
                    birthday,
                    evidence,
                    class: c.class,
                    second_answered: c.answered,
                    distinct_ip: c.distinct_ip,
                    pooled: c.pooled,
                    filtering,
                    nat,
                    reachable,
                })
                .await;
        });
        self.replace_task(session, task.abort_handle());
    }

    #[allow(clippy::too_many_arguments)]
    fn start_punch(
        &mut self,
        session: SessionId,
        peer: SocketAddr,
        alternates: Vec<SocketAddr>,
        predicted: Vec<SocketAddr>,
        token: [u8; 32],
        start_delay: Duration,
        job: PunchJobPlan,
    ) {
        let outcomes = self.outcomes.clone();
        let evidence = self.birthday.remove(&session).unwrap_or(EdmEvidence::None);
        // +ciris (leviculum#121): toward an IPv6 address no NAT is in the way.
        let birthday = evidence != EdmEvidence::None && canonical(peer).is_ipv4();
        let spray = job.spray;
        let mut plan = PunchPlan {
            birthday,
            spray,
            escalate: job.escalate,
            pair: job.link,
            identity: job.identity,
            // Own evidence alone waits out the full silence gate (the same
            // socket caps on both evidence kinds: Eric's caps).
            birthday_after: if evidence == EdmEvidence::TwoObserver {
                BIRTHDAY_AFTER
            } else {
                ESCALATE_AFTER
            },
            window: if job.escalated_window {
                ESCALATED_PUNCH_WINDOW
            } else {
                PUNCH_WINDOW
            },
            nomination: job.nomination,
            nomination_secret: job.nomination_secret,
            listen_hold: if job.reversal == Reversal::Listen {
                job.reversal_hold
            } else {
                Duration::ZERO
            },
            head_start: HeadStart {
                each: job.head_start,
                own_v6: false,
            },
        };
        // +ciris (gap 1): the peer side is counted with the switch off too.
        {
            use crate::port_mapping::session::Counters;
            let c = &self.port_map_counters;
            if job.peer_reachable.is_some() {
                Counters::bump(&c.peer_reachable);
            }
            match job.reversal {
                Reversal::Dial => Counters::bump(&c.reversal_dial),
                Reversal::Listen => Counters::bump(&c.reversal_listen),
                Reversal::None => {}
            }
        }
        let counters = Arc::clone(&self.port_map_counters);
        let peer_reachable = job.peer_reachable.map(canonical);
        let reversal = job.reversal;
        let Some(socket) = self.sockets.get(&session).cloned() else {
            // No probe socket (it failed to bind, or was released): there is
            // no NAT mapping to punch from.
            let _ = outcomes.try_send(Outcome::Punched {
                session,
                peer: None,
                early: Vec::new(),
                mtu: None,
                socket: None,
                counts: Default::default(),
            });
            return;
        };
        self.tokens.insert(session, token);
        let label = self.label(&session);
        let task = tokio::spawn(async move {
            // The responder waits out the READY's trip to the initiator, so
            // both ends start together.
            if !start_delay.is_zero() {
                tokio::time::sleep(start_delay).await;
            }
            let targets = alloc_targets(peer, &alternates);
            // An IPv6 path needs an address at both ends.
            plan.head_start.own_v6 = global_v6_of(&host_candidates(&socket, peer)).is_some();
            // Counts only: no address in a log line (review item 9). +ciris
            // (leviculum#100): the link and the peer's hash name the session.
            let tag = hex_short(&session);
            tracing::info!(
                link = %label.link,
                session = %tag,
                peer = %label.peer,
                targets = targets.len(),
                spray,
                birthday,
                peer_reachable = peer_reachable.is_some(),
                reversal = reversal.as_str(),
                "direct link: punching"
            );
            let window = plan.window;
            let began = tokio::time::Instant::now();
            let (seen, mut counts) =
                punch_with_counted(&socket, &targets, &predicted, &session, &token, plan).await;
            // +ciris (gap 1): did the path settle on the peer's reachable
            // address? Counted, never logged as an address.
            if let (Some((p, _)), Some(reach)) = (&seen, peer_reachable) {
                if canonical(p.peer) == reach {
                    counts.path_on_reachable = true;
                    crate::port_mapping::session::Counters::bump(&counters.path_on_reachable);
                }
            }
            if counts.reversal_heard_in_hold {
                crate::port_mapping::session::Counters::bump(&counters.reversal_heard_in_hold);
            }
            match &seen {
                Some((_, winner)) => tracing::info!(
                    link = %label.link,
                    session = %tag,
                    peer = %label.peer,
                    on_birthday_socket = winner.is_some(),
                    "direct link: punched through"
                ),
                None => tracing::info!(
                    link = %label.link,
                    session = %tag,
                    peer = %label.peer,
                    "direct link: punch failed"
                ),
            }
            let (peer, early, mtu, winner) = match seen {
                Some((mut p, winner)) => {
                    let on = winner.as_deref().unwrap_or(&socket);
                    // What the punch left of its window: the verdict is in by
                    // its end, as before.
                    let until = began + window;
                    let mtu =
                        probe_path_mtu(on, p.peer, &session, &token, &mut p.early, until).await;
                    tracing::info!(
                        link = %label.link,
                        session = %tag,
                        peer = %label.peer,
                        "direct link: the path carries {mtu:?}"
                    );
                    (Some(p.peer), p.early, mtu, winner)
                }
                None => (None, Vec::new(), None, None),
            };
            let _ = outcomes
                .send(Outcome::Punched {
                    session,
                    peer,
                    early,
                    mtu,
                    socket: winner,
                    counts,
                })
                .await;
        });
        self.replace_task(session, task.abort_handle());
    }

    /// +ciris: the probe found this session's NAT to be a random allocator
    /// (`birthday`); its punch holds birthday sockets open.
    pub(crate) fn note_birthday(&mut self, session: SessionId, evidence: EdmEvidence) {
        // Only for a session still holding its socket: one released while
        // its probe ran would never be removed again (review item 9).
        if evidence != EdmEvidence::None && self.sockets.contains_key(&session) {
            self.birthday.insert(session, evidence);
        }
    }

    fn replace_task(&mut self, session: SessionId, task: AbortHandle) {
        if let Some(old) = self.tasks.insert(session, task) {
            old.abort();
        }
    }

    fn release(&mut self, session: &SessionId) {
        if let Some(task) = self.tasks.remove(session) {
            task.abort();
        }
        self.sockets.remove(session);
        self.tokens.remove(session);
        self.fast_liveness.remove(session);
        self.birthday.remove(session);
        self.labels.remove(session);
        // +ciris (gap 1): the session's router mapping is deleted with it.
        self.mappings.remove(session);
    }

    /// The punch for `session` succeeded toward `peer`: build its interface
    /// under `id`. The caller sends the handle for registration and, once it
    /// is registered, reports the index to the node via
    /// [`Self::registered`].
    pub(crate) fn interface_for(
        &mut self,
        session: SessionId,
        peer: SocketAddr,
        early: Vec<Vec<u8>>,
        hw_mtu: Option<u32>,
        id: InterfaceId,
        winner: Option<Arc<UdpSocket>>,
    ) -> Option<InterfaceHandle> {
        self.tasks.remove(&session);
        self.labels.remove(&session);
        let probe_socket = self.sockets.remove(&session)?;
        // +ciris (gap 1): the mapping lives as long as the interface on the
        // session socket; a path on a birthday socket leaves it unused (and
        // dropping it deletes it).
        let mapping = self.mappings.remove(&session);
        let on_session_socket = winner.is_none();
        // +ciris: a birthday socket the peer reached carries the path.
        let socket = winner.unwrap_or(probe_socket);
        let token = self.tokens.remove(&session)?;
        // +ciris (leviculum#48): the punch may have found an address that the
        // host blocked.
        if !self
            .guard
            .lets_in(peer.ip(), false, std::time::Instant::now())
        {
            tracing::info!("direct link: the host blocked the peer's address, no direct path");
            return None;
        }
        if let (true, Some(m)) = (on_session_socket, mapping) {
            self.iface_mappings.insert(id.0, m);
        }
        let timing = if self.fast_liveness.remove(&session).unwrap_or(false) {
            self.fast_timing
        } else {
            self.timing
        };
        let known = hw_mtu.unwrap_or(leviculum_core::constants::MTU as u32);
        let (acked_tx, acked) = watch::channel(known);
        // A peer without sequenced keepalives does not answer these either.
        if timing.sequenced && known < wire::MTU_PROBE_STEPS[0] {
            let ask = PathAsk {
                socket: Arc::clone(&socket),
                peer: canonical(peer),
                session,
                token,
                known,
                acked,
                rounds: &PATH_ASKED_AT,
                answer: PATH_ANSWER,
            };
            self.asking.insert(id, ask);
        }
        let guard = &self.guard;
        let (handle, task) = spawn_direct_udp_interface(
            id, socket, peer, session, token, early, timing, hw_mtu, acked_tx, guard,
        );
        self.registering.insert(id, session);
        self.interfaces.insert(id.0, task);
        // +ciris (leviculum#100): a new peer for the NAT probe.
        self.peers.insert(id.0, canonical(peer));
        self.peers_changed(Some(peer));
        Some(handle)
    }

    /// Whether the interface is one [`Self::interface_for`] built, asked before
    /// it is [`registered`](Self::registered).
    pub(crate) fn has_built(&self, id: InterfaceId) -> bool {
        self.registering.contains_key(&id)
    }

    /// A handle just got registered; if it was a direct interface, the
    /// session it belongs to.
    pub(crate) fn registered(&mut self, id: InterfaceId) -> Option<SessionId> {
        let session = self.registering.remove(&id)?;
        let now = std::time::Instant::now();
        for delay in REANNOUNCE_AFTER {
            self.reannounce.push((now + delay, id.0));
        }
        // From here on: what the node hears of the path must follow the
        // interface's registration.
        if let Some(ask) = self.asking.remove(&id) {
            tokio::spawn(ask_path_mtu(ask, id.0, self.outcomes.clone()));
        }
        Some(session)
    }

    /// Direct interfaces whose announces are due again: still live, and
    /// past their repeat time.
    ///
    /// +ciris (leviculum#100): the event loop's periodic pass also starts a
    /// NAT re-probe that has come due here.
    pub(crate) fn take_due_reannounces(&mut self, now: std::time::Instant) -> Vec<usize> {
        self.start_due_reprobe(now);
        let mut due = Vec::new();
        self.reannounce.retain(|(at, index)| {
            if *at <= now {
                due.push(*index);
                false
            } else {
                true
            }
        });
        due.retain(|index| self.interfaces.contains_key(index));
        due
    }

    /// An interface disconnected; forget its task if it was a direct one.
    pub(crate) fn interface_gone(&mut self, id: InterfaceId) {
        self.interfaces.remove(&id.0);
        self.iface_mappings.remove(&id.0);
        self.registering.remove(&id);
        self.asking.remove(&id);
        self.reannounce.retain(|(_, index)| *index != id.0);
        if self.peers.remove(&id.0).is_some() {
            self.peers_changed(None);
        }
    }
}

impl Drop for DirectLinkRuntime {
    fn drop(&mut self) {
        for task in self.tasks.values().chain(self.interfaces.values()) {
            task.abort();
        }
    }
}

/// +ciris (leviculum#107): the Don't Fragment bit for the path-MTU probe.
/// Without it a path that fragments carries a 1400-byte probe in pieces, and
/// Linux, once an ICMP "fragmentation needed" has lowered its cached path
/// MTU, fragments the next probe itself: either way the probe measures 1400
/// on a path that does not carry it. `IP_PMTUDISC_PROBE` sets DF and sends at
/// the requested size whatever the cache says, so an oversized probe is
/// dropped on the way and never acked. The socket's own setting comes back
/// afterwards, so the interface's datagrams (no larger than what the probe
/// found) may still fragment if the path shrinks later. Linux and Android
/// only; elsewhere the probe runs as before.
#[cfg(any(target_os = "linux", target_os = "android"))]
mod pmtu {
    use std::os::fd::AsRawFd;

    /// The socket's settings before the probe, for each family it carries.
    #[derive(Debug, Clone, Copy, PartialEq, Eq)]
    pub(super) struct Previous {
        v4: Option<libc::c_int>,
        v6: Option<libc::c_int>,
    }

    fn get(fd: libc::c_int, level: libc::c_int, name: libc::c_int) -> Option<libc::c_int> {
        let mut value: libc::c_int = 0;
        let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `value` and `len` are valid for writes of the sizes given.
        let rc =
            unsafe { libc::getsockopt(fd, level, name, (&raw mut value).cast(), &raw mut len) };
        (rc == 0).then_some(value)
    }

    fn set(fd: libc::c_int, level: libc::c_int, name: libc::c_int, value: libc::c_int) -> bool {
        let len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
        // SAFETY: `value` is valid for reads of `len` bytes.
        let rc = unsafe { libc::setsockopt(fd, level, name, (&raw const value).cast(), len) };
        rc == 0
    }

    /// Set DF on `socket` (IPv4, and IPv6 on a dual-stack socket, whose
    /// IPv4-mapped traffic takes the IPv4 setting). A failure leaves that
    /// family as it was.
    pub(super) fn dont_fragment(socket: &tokio::net::UdpSocket) -> Previous {
        let fd = socket.as_raw_fd();
        let swap =
            |level, name, probe| get(fd, level, name).filter(|_| set(fd, level, name, probe));
        let v4 = swap(
            libc::IPPROTO_IP,
            libc::IP_MTU_DISCOVER,
            libc::IP_PMTUDISC_PROBE,
        );
        let v6 = if socket.local_addr().is_ok_and(|a| a.is_ipv6()) {
            swap(
                libc::IPPROTO_IPV6,
                libc::IPV6_MTU_DISCOVER,
                libc::IPV6_PMTUDISC_PROBE,
            )
        } else {
            None
        };
        Previous { v4, v6 }
    }

    /// Put back what [`dont_fragment`] changed.
    pub(super) fn restore(socket: &tokio::net::UdpSocket, previous: Previous) {
        let fd = socket.as_raw_fd();
        if let Some(v4) = previous.v4 {
            set(fd, libc::IPPROTO_IP, libc::IP_MTU_DISCOVER, v4);
        }
        if let Some(v6) = previous.v6 {
            set(fd, libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER, v6);
        }
    }

    /// The socket's current IPv4 and IPv6 settings, for tests.
    #[cfg(test)]
    pub(super) fn current(socket: &tokio::net::UdpSocket) -> (Option<i32>, Option<i32>) {
        let fd = socket.as_raw_fd();
        (
            get(fd, libc::IPPROTO_IP, libc::IP_MTU_DISCOVER),
            get(fd, libc::IPPROTO_IPV6, libc::IPV6_MTU_DISCOVER),
        )
    }
}

/// No DF control here: the probe runs as it did before leviculum#107.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod pmtu {
    pub(super) struct Previous;

    pub(super) fn dont_fragment(_: &tokio::net::UdpSocket) -> Previous {
        Previous
    }

    pub(super) fn restore(_: &tokio::net::UdpSocket, _: Previous) {}
}

#[cfg(test)]
mod tests {
    use super::*;

    /// +ciris (review 6 finding 7): an observer holding the cleartext token
    /// fills the acked-source list from distinct ports before the genuine
    /// peer's first punch arrives. The peer's own IP still gets in (taking
    /// the place of the oldest observer source), so its nomination is not
    /// refused; an observer's source never displaces one from the peer's
    /// IP; and with no room and nothing to displace, the list is unchanged.
    #[test]
    fn an_observer_cannot_fill_the_acked_sources_ahead_of_the_peer() {
        let observer = |port: u16| SocketAddr::from(([203, 0, 113, 9], port));
        let peer = SocketAddr::from(([198, 51, 100, 7], 40_000));
        let preferred = [peer.ip()];
        let mut list = Vec::new();
        for port in 0..(ACKED_SOURCES_MAX as u16 + 4) {
            remember_acked(&mut list, observer(1_000 + port), &preferred);
        }
        assert_eq!(list.len(), ACKED_SOURCES_MAX, "the observer filled it");
        remember_acked(&mut list, peer, &preferred);
        assert!(list.contains(&peer), "the peer's own IP still gets in");
        assert_eq!(list.len(), ACKED_SOURCES_MAX);
        // More observer ports do not push the peer out.
        for port in 0..(2 * ACKED_SOURCES_MAX as u16) {
            remember_acked(&mut list, observer(5_000 + port), &preferred);
        }
        assert!(list.contains(&peer));
        // A list full of the peer's own sources stays as it is.
        let mut own: Vec<SocketAddr> = (0..ACKED_SOURCES_MAX as u16)
            .map(|p| SocketAddr::from(([198, 51, 100, 7], 41_000 + p)))
            .collect();
        let before = own.clone();
        remember_acked(&mut own, peer, &preferred);
        remember_acked(&mut own, observer(9), &preferred);
        assert_eq!(own, before);
    }

    /// A knock budget of a test's own: the process one is shared by every
    /// test running at once, and its per-IP cooldown would refuse each
    /// loopback spray after the first.
    fn test_budget() -> &'static Escalation {
        let budget: &'static KnockBudget = Box::leak(Box::new(KnockBudget::new()));
        Box::leak(Box::new(Escalation::new(
            budget,
            [9u8; 16],
            None,
            true,
            BIRTHDAY_AFTER,
        )))
    }

    /// [`test_budget`], carrying a nomination secret.
    fn nominating_budget(secret: [u8; wire::NOMINATION_SECRET_LEN]) -> &'static Escalation {
        let budget: &'static KnockBudget = Box::leak(Box::new(KnockBudget::new()));
        let mut esc = Escalation::new(budget, [9u8; 16], None, true, BIRTHDAY_AFTER);
        esc.nomination_secret = Some(wire::NominationSecret(secret));
        Box::leak(Box::new(esc))
    }

    async fn loopback() -> UdpSocket {
        UdpSocket::bind("127.0.0.1:0").await.unwrap()
    }

    /// Nothing `from` there arrives at `ear` in this time. Other tests of this
    /// program spray ports of this machine meanwhile: theirs do not count.
    async fn hears_nothing_from(from: SocketAddr, ear: &UdpSocket, time: Duration) -> bool {
        let until = tokio::time::Instant::now() + time;
        let mut buf = [0; 256];
        while let Ok(heard) = tokio::time::timeout_at(until, ear.recv_from(&mut buf)).await {
            if heard.is_ok_and(|(_, src)| src == from) {
                return false;
            }
        }
        true
    }

    #[tokio::test]
    async fn only_what_the_sender_in_question_sent_is_heard() {
        let (ear, sender, other) = (loopback().await, loopback().await, loopback().await);
        let (to, from) = (ear.local_addr().unwrap(), sender.local_addr().unwrap());
        other.send_to(b"stray", to).await.unwrap();
        assert!(hears_nothing_from(from, &ear, Duration::from_millis(50)).await);
        other.send_to(b"stray", to).await.unwrap();
        sender.send_to(b"meant", to).await.unwrap();
        assert!(!hears_nothing_from(from, &ear, Duration::from_secs(5)).await);
    }

    /// leviculum#99: a host-set keepalive is the timing a fast-liveness
    /// interface gets; the default stays 5 s and 15 s.
    #[test]
    fn a_host_set_keepalive_is_the_fast_timing() {
        let (tx, _rx) = mpsc::channel(1);
        let mut runtime = DirectLinkRuntime::new(
            tx,
            Facilitators::new(&DirectLinkSettings::default()),
            Guard::quiet(),
        );
        assert_eq!(runtime.fast_timing.keepalive, Duration::from_secs(5));
        assert_eq!(runtime.fast_timing.inactivity, Duration::from_secs(15));
        runtime.set_fast_timing(Duration::from_secs(25), Duration::from_secs(80));
        assert_eq!(runtime.fast_timing.keepalive, Duration::from_secs(25));
        assert_eq!(runtime.fast_timing.inactivity, Duration::from_secs(80));
        assert!(runtime.fast_timing.sequenced);
    }

    /// +ciris (leviculum#100): a direct interface answers its peer's NAT
    /// probe, from the peer's IP on any port, with no more bytes than the
    /// request; it answers nobody else, never a bare request, at most its
    /// burst at once, and nothing when probe answering is off. Needs a
    /// second loopback address for the stranger (Linux has 127/8).
    /// Send a (padded or bare) RNSP request from `socket` to `to`; what the
    /// answer says, if one comes.
    async fn ask_nat(
        socket: &UdpSocket,
        to: SocketAddr,
        padded: bool,
        n: u8,
    ) -> Option<SocketAddr> {
        use leviculum_core::direct_link::nat::{rnsp_peer_request, RNSP_PEER_REQUEST_LEN};
        let request = if padded {
            rnsp_peer_request(&[n; 16]).to_vec()
        } else {
            wire::rnsp_request(&[n; 16]).to_vec()
        };
        socket.send_to(&request, to).await.unwrap();
        let mut buf = [0u8; 128];
        match tokio::time::timeout(Duration::from_millis(200), socket.recv_from(&mut buf)).await {
            Ok(Ok((len, _))) => {
                assert!(len <= RNSP_PEER_REQUEST_LEN, "never amplifies");
                wire::parse_rnsp_response(&buf[..len], &[n; 16])
            }
            _ => None,
        }
    }

    #[tokio::test]
    async fn a_direct_interface_answers_only_its_peers_padded_probes() {
        use crate::interfaces::direct_udp::{DirectUdpTiming, PROBE_ANSWER_BURST};
        let Ok(stranger) = UdpSocket::bind("127.0.0.2:0").await else {
            return;
        };
        for answer_probes in [true, false] {
            let iface = Arc::new(loopback().await);
            let iface_addr = iface.local_addr().unwrap();
            let punched = loopback().await; // the peer's punched socket
            let fresh = loopback().await; // the peer probing from a new one
            let timing = DirectUdpTiming {
                answer_probes,
                ..DirectUdpTiming::default()
            };
            let (_handle, task) = spawn_direct_udp_interface(
                InterfaceId(9),
                iface,
                punched.local_addr().unwrap(),
                [1; 16],
                [2; 32],
                Vec::new(),
                timing,
                None,
                watch::channel(0).0,
                &Guard::quiet(),
            );
            let seen = ask_nat(&fresh, iface_addr, true, 1).await;
            if answer_probes {
                assert_eq!(
                    seen,
                    Some(fresh.local_addr().unwrap()),
                    "the peer's IP, a new port"
                );
            } else {
                assert_eq!(seen, None, "answering is off");
            }
            assert_eq!(
                ask_nat(&fresh, iface_addr, false, 2).await,
                None,
                "a bare request gets nothing"
            );
            assert_eq!(
                ask_nat(&stranger, iface_addr, true, 3).await,
                None,
                "another address gets nothing"
            );
            if answer_probes {
                let mut answered = 1;
                for n in 10..30 {
                    answered += u32::from(ask_nat(&fresh, iface_addr, true, n).await.is_some());
                }
                // About 3 s of asking: the burst, and a refill or two.
                assert!(
                    (PROBE_ANSWER_BURST..=PROBE_ANSWER_BURST + 2).contains(&answered),
                    "the burst, then the rate limit: {answered}"
                );
            }
            task.abort();
        }
    }

    /// +ciris (leviculum#100): with no facilitator and no server, two live
    /// direct-link peers at distinct addresses classify the NAT, each
    /// answering from its direct socket; one peer alone leaves it unknown.
    #[tokio::test]
    async fn two_direct_link_peers_classify_without_a_server() {
        use crate::interfaces::direct_udp::DirectUdpTiming;
        use leviculum_core::direct_link::{NatMapping, NatUnknown};
        let prober_ip = "127.0.0.1";
        let mut peers = Vec::new();
        let mut tasks = Vec::new();
        for ip in ["127.0.0.2", "127.0.0.3"] {
            let Ok(socket) = UdpSocket::bind(format!("{ip}:0")).await else {
                return; // no extra loopback addresses here
            };
            let socket = Arc::new(socket);
            peers.push(socket.local_addr().unwrap());
            // Each peer's punched path ends at some socket of the prober's IP.
            let punched: SocketAddr = format!("{prober_ip}:9").parse().unwrap();
            let (_h, task) = spawn_direct_udp_interface(
                InterfaceId(peers.len()),
                socket,
                punched,
                [1; 16],
                [2; 32],
                Vec::new(),
                DirectUdpTiming::default(),
                None,
                watch::channel(0).0,
                &Guard::quiet(),
            );
            tasks.push((_h, task));
        }
        let socket = UdpSocket::bind(format!("{prober_ip}:0")).await.unwrap();
        let both = nat::probe_nat_type(&socket, None, &[], &peers).await;
        assert_eq!(
            both.mapping,
            NatMapping::EndpointIndependent,
            "{:?}",
            both.probes
        );
        let one = nat::probe_nat_type(&socket, None, &[], &peers[..1]).await;
        assert_eq!(one.mapping, NatMapping::Unknown(NatUnknown::OneServer));
        for (_, t) in tasks {
            t.abort();
        }
    }

    /// +ciris (leviculum#100): the facilitator answers a padded request
    /// with no more bytes than it. Its rate limit is `ReplyLimit`'s (see
    /// `a_facilitator_limits_replies_per_source`).
    #[tokio::test]
    async fn the_facilitator_never_amplifies_a_padded_probe() {
        use leviculum_core::direct_link::nat::rnsp_peer_request;
        let facilitator = loopback().await;
        let server = facilitator.local_addr().unwrap();
        let task = serve_facilitator(facilitator);
        let socket = loopback().await;
        let mut buf = [0u8; 128];
        let request = rnsp_peer_request(&[4; 16]);
        socket.send_to(&request, server).await.unwrap();
        let (len, _) = socket.recv_from(&mut buf).await.unwrap();
        assert!(len <= request.len());
        task.abort();
    }

    /// +ciris (leviculum#48): an address that the host blocked gets no answer,
    /// and no direct path.
    #[tokio::test]
    async fn a_blocked_address_is_told_nothing_and_gets_no_path() {
        let guard = Guard::quiet();
        let now = std::time::Instant::now();
        guard.block([127, 0, 0, 1].into(), None, now);
        let facilitator = loopback().await;
        let server = facilitator.local_addr().unwrap();
        let _task = AbortOnDrop(serve_facilitator_with(
            facilitator,
            None,
            Arc::clone(&guard),
        ));
        let blocked = loopback().await;
        assert_eq!(ask_nat(&blocked, server, false, 1).await, None);

        let (tx, _rx) = mpsc::channel(8);
        let facilitators = Facilitators::new(&DirectLinkSettings::default());
        let mut rt = DirectLinkRuntime::new(tx, facilitators, Arc::clone(&guard));
        let path_to = |rt: &mut DirectLinkRuntime, n: u8, socket| {
            rt.sockets.insert([n; 16], Arc::new(socket));
            rt.tokens.insert([n; 16], [2; 32]);
            let (id, peer) = (InterfaceId(n.into()), blocked.local_addr().unwrap());
            rt.interface_for([n; 16], peer, Vec::new(), None, id, None)
        };
        assert!(path_to(&mut rt, 1, loopback().await).is_none());
        assert!(rt.interfaces.is_empty() && rt.registering.is_empty());

        assert!(guard.unblock([127, 0, 0, 1].into(), now));
        let own = blocked.local_addr().unwrap();
        assert_eq!(ask_nat(&blocked, server, false, 2).await, Some(own));
        assert!(path_to(&mut rt, 2, loopback().await).is_some());
    }

    #[test]
    fn answer_probes_is_read_and_a_bad_value_refused() {
        let off = reticulum(&[("answer_probes", "no")]);
        assert_eq!(off.direct_link.answer_probes, Some(false));
        let extras = DirectLinkExtrasConfig::default().resolve(&off).unwrap();
        assert!(!extras.answer_probes);
        let default = DirectLinkExtrasConfig::default()
            .resolve(&reticulum(&[]))
            .unwrap();
        assert!(default.answer_probes, "on by default");
        let host = DirectLinkExtrasConfig {
            answer_probes: Some(true),
            ..Default::default()
        };
        assert!(
            host.resolve(&off).unwrap().answer_probes,
            "the builder wins"
        );
        assert!(DirectLinkExtrasConfig::default()
            .resolve(&reticulum(&[("answer_probes", "perhaps")]))
            .is_err());
    }

    #[tokio::test]
    async fn a_probe_learns_its_address_from_our_facilitator_both_protocols() {
        let facilitator = loopback().await;
        let server = facilitator.local_addr().unwrap();
        let task = serve_facilitator(facilitator);
        for protocol in [ProbeProtocol::Rnsp, ProbeProtocol::Stun] {
            let socket = loopback().await;
            let public = probe(&socket, server, protocol).await.unwrap();
            assert_eq!(public, socket.local_addr().unwrap(), "{protocol:?}");
        }
        task.abort();
    }

    /// A silent facilitator costs a second, not the attempt: the next is asked
    /// from the same socket, so the address it names is the one that is punched
    /// from. Would catch one dead facilitator keeping every pair relayed.
    #[tokio::test]
    async fn a_silent_facilitator_is_stood_in_for_by_the_next() {
        let silent = loopback().await;
        let facilitator = loopback().await;
        let servers = [
            (silent.local_addr().unwrap(), ProbeProtocol::Rnsp),
            (facilitator.local_addr().unwrap(), ProbeProtocol::Rnsp),
        ];
        let task = AbortOnDrop(serve_facilitator(facilitator));
        let socket = loopback().await;
        let t0 = tokio::time::Instant::now();
        let (public, which, _) = probe_first(&socket, &servers).await.unwrap();
        let took = t0.elapsed();
        assert_eq!((public, which), (socket.local_addr().unwrap(), 1));
        assert!(
            (NEXT_FACILITATOR_AFTER..NEXT_FACILITATOR_AFTER * 2).contains(&took),
            "{took:?}"
        );
        drop(task);
    }

    /// The first facilitator is silent on IPv4 and the next has only IPv6: one
    /// dual-stack socket asks both, and learns the IPv6 address it is seen
    /// from. Would catch a stand-in asked only in the first one's family.
    #[tokio::test]
    async fn a_silent_ipv4_facilitator_is_stood_in_for_by_an_ipv6_one() {
        let Ok(facilitator) = UdpSocket::bind("[::1]:0").await else {
            eprintln!("no IPv6 loopback here: not tested");
            return;
        };
        let silent = loopback().await;
        let servers = [
            (silent.local_addr().unwrap(), ProbeProtocol::Rnsp),
            (facilitator.local_addr().unwrap(), ProbeProtocol::Rnsp),
        ];
        let _task = AbortOnDrop(serve_facilitator(facilitator));
        let socket = UdpSocket::from_std(bind_session_socket(servers[0].0).unwrap()).unwrap();
        let (public, which, stats) = probe_first(&socket, &servers).await.unwrap();
        let port = socket.local_addr().unwrap().port();
        assert_eq!(public, format!("[::1]:{port}").parse().unwrap());
        assert_eq!((which, stats.attempts), (1, 1));
        let mut buf = [0u8; 64];
        let asked = tokio::time::timeout(Duration::from_secs(1), silent.recv_from(&mut buf)).await;
        assert!(asked.is_ok(), "the first was asked too");
    }

    /// The next is not told of an attempt the first answers.
    #[tokio::test]
    async fn the_next_facilitator_hears_nothing_while_the_first_answers() {
        let first = loopback().await;
        let next = loopback().await;
        let servers = [
            (first.local_addr().unwrap(), ProbeProtocol::Rnsp),
            (next.local_addr().unwrap(), ProbeProtocol::Rnsp),
        ];
        let _task = AbortOnDrop(serve_facilitator(first));
        let socket = loopback().await;
        let (_, which, stats) = probe_first(&socket, &servers).await.unwrap();
        assert_eq!((which, stats.attempts), (0, 1));
        let from = socket.local_addr().unwrap();
        assert!(
            hears_nothing_from(from, &next, NEXT_FACILITATOR_AFTER * 2).await,
            "the stand-in was asked for nothing"
        );
    }

    /// All silent: the attempt ends when one facilitator's attempts would,
    /// inside the peer's wait.
    #[tokio::test(start_paused = true)]
    async fn all_silent_facilitators_take_no_longer_than_one() {
        let mut silent = Vec::new();
        for _ in 0..MAX_FACILITATORS {
            silent.push(loopback().await);
        }
        let servers: Vec<_> = silent
            .iter()
            .map(|s| (s.local_addr().unwrap(), ProbeProtocol::Rnsp))
            .collect();
        let socket = loopback().await;
        let t0 = tokio::time::Instant::now();
        assert!(probe_first(&socket, &servers).await.is_err());
        assert_eq!(t0.elapsed(), PROBE_WAIT * PROBE_ATTEMPTS);
    }

    /// With no facilitator only a global IPv6 address may stand for the public
    /// one. Would catch a local-network address, or an IPv4 one written as
    /// IPv6, sent to a peer as the address to reach.
    #[test]
    fn only_a_global_ipv6_address_stands_in_for_the_facilitators_answer() {
        let a = |s: &str| s.parse::<SocketAddr>().unwrap();
        let v6 = a("[2001:4860:4860::8888]:7");
        assert_eq!(global_v6_of(&[a("192.168.1.2:7"), v6]), Some(v6));
        for other in [
            "192.168.1.2:7",
            "[::ffff:192.168.1.2]:7",
            "[fe80::1]:7",
            "[fd00::1]:7",
            "[::1]:7",
        ] {
            assert_eq!(global_v6_of(&[a(other)]), None, "{other}");
        }
        assert_eq!(global_v6_of(&[]), None);
    }

    /// The list is replaced while the node runs: bounded, without repeats, and
    /// an empty one brings the two of the settings back.
    #[tokio::test]
    async fn the_facilitators_are_replaced_at_run_time() {
        let settings = DirectLinkSettings {
            facilitator: Some("127.0.0.1:1001".into()),
            facilitator2: Some("127.0.0.1:1002".into()),
            ..Default::default()
        };
        let f = Facilitators::new(&settings);
        let ports =
            |f: &Facilitators| -> Vec<u16> { f.resolved().iter().map(|(a, _)| a.port()).collect() };
        assert!(f.configured());
        assert!(f.resolve().await);
        assert_eq!(ports(&f), [1001, 1002]);
        let list: Vec<String> = [1, 2, 1, 3, 4, 5]
            .iter()
            .map(|p| format!("127.0.0.1:{p}"))
            .collect();
        f.replace(&list);
        assert!(f.resolve().await);
        assert_eq!(ports(&f), [1, 2, 3, 4]);
        f.replace(&[]);
        assert!(f.resolve().await);
        assert_eq!(ports(&f), [1001, 1002]);
        assert!(!Facilitators::new(&DirectLinkSettings::default()).configured());
    }

    #[test]
    fn heard_relation_classifies_each_case() {
        let public: SocketAddr = "203.0.113.7:40000".parse().unwrap();
        let host_v4: SocketAddr = "192.168.1.20:40000".parse().unwrap();
        let host_v6: SocketAddr = "[2001:db8::20]:40000".parse().unwrap();
        let host = [host_v4, host_v6];
        let rel = |s: &str| heard_relation(s.parse().unwrap(), public, &host);
        assert_eq!(rel("203.0.113.7:40000"), HeardRelation::Same);
        assert_eq!(rel("203.0.113.7:51234"), HeardRelation::SameIpOtherPort);
        assert_eq!(rel("192.168.1.20:40000"), HeardRelation::HostCandidate);
        assert_eq!(rel("[2001:db8::20]:40000"), HeardRelation::HostCandidate);
        assert_eq!(rel("[2001:db8::20]:40001"), HeardRelation::HostIpOtherPort);
        assert_eq!(rel("198.51.100.9:40000"), HeardRelation::OtherIp);
        // A dual-stack socket reports an IPv4 peer IPv4-mapped.
        assert_eq!(rel("[::ffff:203.0.113.7]:40000"), HeardRelation::Same);
        assert_eq!(
            rel("[::ffff:203.0.113.7]:40002"),
            HeardRelation::SameIpOtherPort
        );
        assert_eq!(
            heard_relation("[::ffff:203.0.113.7]:40000".parse().unwrap(), public, &[]),
            HeardRelation::Same
        );
        assert_eq!(
            HeardRelation::SameIpOtherPort.as_str(),
            "same_ip_other_port"
        );
    }

    #[tokio::test]
    async fn the_punch_diag_counts_heard_and_acked_by_class() {
        let public: SocketAddr = "203.0.113.7:40000".parse().unwrap();
        let host: SocketAddr = "[2001:db8::20]:40000".parse().unwrap();
        let predicted: SocketAddr = "203.0.113.7:40017".parse().unwrap();
        let mut diag = PunchDiag::new(&[public, host], &[predicted], [0u8; 16]);
        assert_eq!((diag.host_v4, diag.host_v6, diag.predicted), (0, 1, 1));
        diag.heard(predicted);
        assert_eq!(diag.heard[0].1, HeardRelation::Predicted);
        diag.heard.clear();
        diag.punches_heard = 0;
        let remapped: SocketAddr = "203.0.113.7:50000".parse().unwrap();
        diag.heard(remapped);
        diag.heard(remapped);
        diag.acked(public, true);
        diag.acked(remapped, false);
        assert_eq!(diag.punches_heard, 2);
        assert_eq!(diag.heard, vec![(remapped, HeardRelation::SameIpOtherPort)]);
        assert_eq!(diag.acked, vec![(public, HeardRelation::Same)]);
        assert_eq!(diag.acks_unpunched, 1);
        assert_eq!(PunchDiag::classes(&diag.heard), "[same_ip_other_port]");
        assert!(diag.first_heard_ms.is_some() && diag.first_acked_ms.is_some());
        diag.finish("punched");
        assert!(diag.logged, "dropping it now logs nothing more");
    }

    fn steps(base: u16, p1: u16, p2: u16) -> AllocationSteps {
        AllocationSteps {
            base,
            last: p2,
            step1: i32::from(p1) - i32::from(base),
            step2: i32::from(p2) - i32::from(p1),
            tracks_local: false,
        }
    }

    #[test]
    fn a_steady_step_predicts_the_next_allocations() {
        let ports = predict_ports(steps(40000, 40001, 40002));
        assert_eq!(ports.len(), wire::MAX_PREDICTED_PORTS);
        assert_eq!(ports[0], 40003);
        assert_eq!(
            *ports.last().unwrap(),
            40002 + wire::MAX_PREDICTED_PORTS as u16
        );
        // Other hosts allocating between the probes: the smaller step, so
        // the range still covers the next allocations.
        assert_eq!(
            predict_ports(steps(40000, 40002, 40005))[..2],
            [40007, 40009]
        );
        // Downward allocation.
        assert_eq!(predict_ports(steps(40010, 40008, 40006))[0], 40004);
    }

    #[test]
    fn no_prediction_without_a_steady_step() {
        // One mapping for every socket's port (or a measurement that saw
        // the same port twice): nothing to predict.
        assert!(predict_ports(steps(40000, 40000, 40001)).is_empty());
        // Random allocation.
        assert!(predict_ports(steps(40000, 51234, 33310)).is_empty());
        assert!(predict_ports(steps(40000, 40100, 40200)).is_empty());
        // Steps of opposite sign.
        assert!(predict_ports(steps(40000, 40003, 40001)).is_empty());
        // Steps that do not agree: what a real NAT gave (leviculum#128).
        assert!(predict_ports(steps(40100, 40077, 40013)).is_empty());
        assert!(predict_ports(steps(40000, 40012, 40040)).is_empty());
        // And that do: another host allocated between the probes.
        assert!(!predict_ports(steps(40000, 40001, 40008)).is_empty());
        assert!(!predict_ports(steps(40000, 40020, 40060)).is_empty());
        // Never below 1024, never past 65535.
        assert!(predict_ports(steps(65530, 65532, 65534))
            .iter()
            .all(|p| *p > 65534));
        assert!(predict_ports(steps(1030, 1028, 1026))
            .iter()
            .all(|p| *p >= 1024));
    }

    /// The hard side of a pair, seen through the easy side's filter: its
    /// tokened punches from its real mapping only get through once the easy
    /// side has sent there (a knock or a punch opened the easy side's
    /// address-and-port filter). Until then it is silent; after, it punches
    /// back every tick and acks, as the hard side's session socket does.
    async fn filtered_peer(socket: UdpSocket, session: SessionId, token: [u8; 32]) {
        let mut buf = [0u8; 256];
        let until = tokio::time::Instant::now() + PUNCH_WINDOW + Duration::from_secs(1);
        let mut toward: Option<SocketAddr> = None;
        let mut tick = tokio::time::interval(PUNCH_INTERVAL);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(until) => return,
                _ = tick.tick() => if let Some(to) = toward {
                    let frame = wire::punch_frame(PunchKind::Punch, &session, &token, 1);
                    let _ = socket.send_to(&frame, to).await;
                },
                r = socket.recv_from(&mut buf) => {
                    let Ok((len, src)) = r else { continue };
                    let frame = &buf[..len];
                    if wire::is_knock(frame) {
                        toward.get_or_insert(src);
                    } else if let Some((PunchKind::Punch, seq)) =
                        wire::parse_punch_frame(frame, &session, &token)
                    {
                        toward.get_or_insert(src);
                        let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                        let _ = socket.send_to(&ack, src).await;
                    }
                }
            }
        }
    }

    /// +ciris: the peer's advertised address is not where its NAT maps
    /// toward this end (endpoint-dependent mapping), and its filter drops
    /// everything until this end has sent to the real one. Only a predicted
    /// port gets there.
    #[tokio::test]
    async fn a_predicted_port_punches_a_peer_its_advertised_address_cannot() {
        let a = loopback().await;
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        // The peer's facilitator mapping: same IP, another port.
        let advertised = loopback().await.local_addr().unwrap();
        let (session, token) = ([7u8; 16], [8u8; 32]);
        let peer = tokio::spawn(filtered_peer(b, session, token));
        let result = punch_with_ports(
            &a,
            None,
            std::slice::from_ref(&advertised),
            std::slice::from_ref(&b_addr),
            &session,
            &token,
            None,
            test_budget(),
            PunchShape::plain(),
        )
        .await
        .map(|(p, _)| p);
        peer.abort();
        assert_eq!(result.map(|p| p.peer), Some(b_addr));
        assert_eq!(
            heard_relation(b_addr, advertised, &[b_addr]),
            HeardRelation::Predicted
        );
    }

    /// Without the prediction the same peer is never reached: the deadlock
    /// the runners showed (heard 0, rx 0).
    #[tokio::test]
    async fn without_the_prediction_the_filtered_peer_is_never_heard() {
        let a = loopback().await;
        let b = loopback().await;
        let advertised = loopback().await.local_addr().unwrap();
        let (session, token) = ([9u8; 16], [10u8; 32]);
        let peer = tokio::spawn(filtered_peer(b, session, token));
        let result = punch(&a, std::slice::from_ref(&advertised), &session, &token).await;
        peer.abort();
        assert_eq!(result, None);
    }

    /// A spray source that yields `ports` in turn, forever.
    fn cycle(ports: Vec<u16>) -> Option<SprayPorts> {
        let mut i = 0usize;
        Some(Box::new(move || {
            let p = ports[i % ports.len()];
            i += 1;
            p
        }))
    }

    /// +ciris: the peer's NAT is random, so its real mapping is no address
    /// it advertised or predicted, and its filter drops everything until it
    /// is punched there. The spray finds it.
    #[tokio::test]
    async fn the_spray_reaches_a_filtered_peer_on_an_unadvertised_port() {
        let a = loopback().await;
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let advertised = loopback().await.local_addr().unwrap();
        let (session, token) = ([13u8; 16], [14u8; 32]);
        let peer = tokio::spawn(filtered_peer(b, session, token));
        // Misses first, then the real mapping.
        let mut ports: Vec<u16> = (0..40u16).map(|i| 50_000 + i).collect();
        ports.retain(|p| *p != b_addr.port());
        ports.push(b_addr.port());
        let result = punch_with_ports(
            &a,
            None,
            std::slice::from_ref(&advertised),
            &[],
            &session,
            &token,
            cycle(ports),
            test_budget(),
            PunchShape::plain(),
        )
        .await;
        peer.abort();
        assert_eq!(
            result.map(|(p, w)| (p.peer, w.is_none())),
            Some((b_addr, true))
        );
    }

    /// Would catch an attempt spent on a wrong prediction: the peer's steps
    /// looked steady by chance, so none of its predicted ports is its mapping,
    /// and the spray finds it in the same attempt (leviculum#128).
    #[tokio::test]
    async fn a_wrong_prediction_does_not_cost_the_attempt() {
        for spray in [true, false] {
            let a = loopback().await;
            let b = loopback().await;
            let b_addr = b.local_addr().unwrap();
            let advertised = loopback().await.local_addr().unwrap();
            let (session, token) = ([15u8; 16], [16u8; 32]);
            let mut wrong = Vec::new();
            for _ in 0..wire::MAX_PREDICTED_PORTS {
                wrong.push(loopback().await.local_addr().unwrap());
            }
            let peer = tokio::spawn(filtered_peer(b, session, token));
            let mut ports: Vec<u16> = (0..40u16).map(|i| 50_000 + i).collect();
            ports.retain(|p| *p != b_addr.port());
            ports.push(b_addr.port());
            let result = punch_with_ports(
                &a,
                None,
                std::slice::from_ref(&advertised),
                &wrong,
                &session,
                &token,
                if spray { cycle(ports) } else { None },
                test_budget(),
                PunchShape::plain(),
            )
            .await;
            peer.abort();
            // Without it the attempt ends empty-handed, as it did.
            assert_eq!(result.map(|(p, _)| p.peer), spray.then_some(b_addr));
        }
    }

    /// +ciris: a pair that reaches each other at once never escalates: a
    /// bystander that both the spray and a predicted port point at hears
    /// nothing, though both were armed.
    #[tokio::test]
    async fn an_easy_pair_never_sprays_or_punches_predicted_ports() {
        let a = loopback().await;
        let b = loopback().await;
        let bystander = loopback().await;
        let (a_addr, b_addr, by) = (
            a.local_addr().unwrap(),
            b.local_addr().unwrap(),
            bystander.local_addr().unwrap(),
        );
        let (session, token) = ([17u8; 16], [18u8; 32]);
        let (ra, rb) = tokio::join!(
            punch_with_ports(
                &a,
                None,
                std::slice::from_ref(&b_addr),
                std::slice::from_ref(&by),
                &session,
                &token,
                cycle(vec![by.port()]),
                test_budget(),
                PunchShape::plain()
            ),
            punch(&b, std::slice::from_ref(&a_addr), &session, &token)
        );
        assert_eq!(
            (ra.map(|(p, _)| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_addr))
        );
        // Past the escalation point, in case anything was still due.
        let past = ESCALATE_AFTER + Duration::from_millis(300);
        assert!(
            hears_nothing_from(a_addr, &bystander, past).await,
            "the bystander was punched"
        );
    }

    /// +ciris: a hard side whose punch the peer's REJECT aborts (the session
    /// drops it mid-window) still knows how many birthday sockets it held,
    /// which is what its "aborted" line logs: the count is written the moment
    /// they are bound, not after the birthday block ends.
    #[tokio::test]
    async fn an_aborted_birthday_punch_still_logs_its_sockets() {
        let b = loopback().await;
        let nobody = loopback().await.local_addr().unwrap();
        let mut extras = Vec::new();
        for _ in 0..5 {
            extras.push(Arc::new(loopback().await));
        }
        let (session, token) = ([19u8; 16], [20u8; 32]);
        let mut diag = PunchDiag::new(std::slice::from_ref(&nobody), &[], session);
        let now = tokio::time::Instant::now();
        let punching = punch_birthday(
            &b,
            Extras::Given(extras),
            std::slice::from_ref(&nobody),
            &[],
            &session,
            &token,
            &mut diag,
            now + PUNCH_WINDOW,
            now + ESCALATE_AFTER,
            None,
            test_budget(),
            None,
        );
        // Past BIRTHDAY_AFTER, then dropped as the session does on REJECT.
        let r = tokio::time::timeout(BIRTHDAY_AFTER + Duration::from_millis(500), punching).await;
        assert!(r.is_err(), "still punching when dropped");
        assert_eq!(diag.birthday_sockets(), 5);
        // Five sockets, one punch each every BIRTHDAY_REFRESH (500 ms).
        assert_eq!(diag.birthday_pps(), 10);
        assert!(!diag.logged, "the drop is what logs it, as \"aborted\"");
    }

    /// +ciris (found by docs/direct_link/DirectLinkPunch.tla): once the
    /// session socket has heard the peer, a later birthday hit must not move
    /// the punch, or the two ends settle on different socket pairs. Here the
    /// peer reaches the session socket and, 20 ms later, a birthday socket.
    #[tokio::test]
    async fn a_birthday_hit_after_the_session_socket_heard_does_not_switch() {
        let a = Arc::new(loopback().await);
        let a_addr = a.local_addr().unwrap();
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let extra = Arc::new(loopback().await);
        let extra_addr = extra.local_addr().unwrap();
        let (session, token) = ([21u8; 16], [22u8; 32]);
        let peer = {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                // Silent past BIRTHDAY_AFTER, so B opens its birthday socket.
                tokio::time::sleep(BIRTHDAY_AFTER + Duration::from_millis(150)).await;
                let punch = wire::punch_frame(PunchKind::Punch, &session, &token, 1);
                let _ = a.send_to(&punch, b_addr).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
                let _ = a.send_to(&punch, extra_addr).await;
                // Nothing acked yet: the hit lands while the session socket
                // has heard but not been acked. Answer only from here on, as
                // a peer a round trip away would.
                tokio::time::sleep(Duration::from_millis(100)).await;
                let mut buf = [0u8; 256];
                loop {
                    let Ok((len, src)) = a.recv_from(&mut buf).await else {
                        continue;
                    };
                    if let Some((PunchKind::Punch, seq)) =
                        wire::parse_punch_frame(&buf[..len], &session, &token)
                    {
                        let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                        let _ = a.send_to(&ack, src).await;
                        let _ = a.send_to(&punch, src).await;
                    }
                }
            })
        };
        let r = punch_with_ports(
            &b,
            Some(Extras::Given(vec![extra])),
            std::slice::from_ref(&a_addr),
            &[],
            &session,
            &token,
            None,
            test_budget(),
            PunchShape::plain(),
        )
        .await;
        peer.abort();
        let (p, winner) = r.expect("B punches through");
        assert_eq!(p.peer, a_addr);
        assert!(
            winner.is_none(),
            "B moved off the socket the peer reached first"
        );
    }

    /// +ciris (review item 1): the spray reaches ports that may be anyone's.
    /// A neighbour on a sprayed port gets only knocks (no token, no session),
    /// and even one that somehow had the token cannot make this end commit
    /// to it with an ack: a sprayed port is never "ours".
    #[tokio::test]
    async fn a_neighbour_on_a_sprayed_port_learns_nothing_and_cannot_hijack() {
        let a = loopback().await;
        let neighbour = Arc::new(loopback().await);
        let n_addr = neighbour.local_addr().unwrap();
        let advertised = loopback().await.local_addr().unwrap();
        let (session, token) = ([23u8; 16], [24u8; 32]);
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        let task = {
            let (neighbour, seen) = (Arc::clone(&neighbour), Arc::clone(&seen));
            tokio::spawn(async move {
                let mut buf = [0u8; 256];
                loop {
                    let Ok((len, src)) = neighbour.recv_from(&mut buf).await else {
                        continue;
                    };
                    seen.lock().unwrap().push(buf[..len].to_vec());
                    // A hostile neighbour, given the token anyway, acks.
                    let ack = wire::punch_frame(PunchKind::Ack, &session, &token, 0);
                    let _ = neighbour.send_to(&ack, src).await;
                }
            })
        };
        let result = punch_with_ports(
            &a,
            None,
            std::slice::from_ref(&advertised),
            &[],
            &session,
            &token,
            cycle(vec![n_addr.port()]),
            test_budget(),
            PunchShape::plain(),
        )
        .await;
        task.abort();
        assert!(result.is_none(), "committed to a neighbour");
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "the spray reached the neighbour");
        assert!(seen.iter().all(|f| wire::is_knock(f)), "only knocks");
        assert!(seen
            .iter()
            .all(|f| !f.windows(4).any(|w| w == &token[..4] || w == &session[..4])));
    }

    /// +ciris (re-review 2, B; fourth review B, G): the escalation
    /// allowance is per link and per peer identity, 3 per window, whatever
    /// target; the volume per target (v4 address, v6 /64) is shared by every
    /// pair; the global ceiling covers every escalated send.
    #[test]
    fn the_budget_allows_three_escalations_per_pair_and_caps_each_target() {
        let budget = KnockBudget::new();
        let t0 = std::time::Instant::now();
        let ip: std::net::IpAddr = "198.51.100.7".parse().unwrap();
        let (pair, other_pair) = ([1u8; 16], [2u8; 16]);
        for _ in 0..PAIR_ESCALATIONS {
            assert!(budget.escalate(pair, None, t0));
        }
        assert!(
            !budget.escalate(pair, None, t0 + Duration::from_secs(60)),
            "3 per window, whatever the target"
        );
        assert!(
            budget.escalate(other_pair, None, t0),
            "another pair keeps its own"
        );
        assert!(
            budget.escalate(pair, None, t0 + BUDGET_WINDOW),
            "after the window"
        );
        // One pair gets its share of the target, never the whole of it; a
        // second pair the rest, up to the target's ceiling (third review B).
        // Spread over time so no rate binds.
        let send = |pair: [u8; 16], n: u32, from: u64| {
            (0..n)
                .filter(|i| {
                    budget.take(
                        pair,
                        ip,
                        t0 + Duration::from_millis(from + u64::from(*i)),
                        0,
                    )
                })
                .count() as u32
        };
        assert_eq!(
            send(pair, PAIR_TARGET_VOLUME + 10, 0),
            PAIR_TARGET_VOLUME,
            "one pair's share"
        );
        let off = 2 * u64::from(PAIR_TARGET_VOLUME + 10);
        assert_eq!(
            send(other_pair, PAIR_TARGET_VOLUME + 10, off),
            TARGET_VOLUME - PAIR_TARGET_VOLUME,
            "the target's ceiling over both"
        );
        assert_eq!(
            send([7u8; 16], 10, 2 * off),
            0,
            "a third pair finds the target full"
        );
        // IPv6 is one target per /64.
        let a: std::net::IpAddr = "2001:db8:1:2::1".parse().unwrap();
        let b: std::net::IpAddr = "2001:db8:1:2::ffff".parse().unwrap();
        let c: std::net::IpAddr = "2001:db8:1:3::1".parse().unwrap();
        assert_eq!(Target::of(a), Target::of(b));
        assert_ne!(Target::of(a), Target::of(c));
        let mapped: std::net::IpAddr = "::ffff:198.51.100.7".parse().unwrap();
        assert_eq!(Target::of(mapped), Target::of(ip));
    }

    /// +ciris (fourth review B): one identity cannot buy fresh allowances
    /// by opening fresh links; a link keeps its own when the peer shows a
    /// fresh identity each time.
    #[test]
    fn the_pair_allowance_is_kept_per_identity_as_well_as_per_link() {
        let budget = KnockBudget::new();
        let t0 = std::time::Instant::now();
        let who = Some([0xAAu8; 16]);
        for link in 0..PAIR_ESCALATIONS as u8 {
            assert!(budget.escalate([link; 16], who, t0), "link {link}");
        }
        assert!(
            !budget.escalate([0x77u8; 16], who, t0),
            "a fresh link, the same identity: spent"
        );
        let link = [0x55u8; 16];
        for i in 0..PAIR_ESCALATIONS as u8 {
            assert!(budget.escalate(link, Some([i; 16]), t0));
        }
        assert!(
            !budget.escalate(link, Some([0x99u8; 16]), t0),
            "the same link, a fresh identity: spent"
        );
        // A refusal spends nothing: the identity behind it still has room.
        assert!(budget.escalate([0x66u8; 16], Some([0x99u8; 16]), t0));
    }

    /// +ciris (third review N3): concurrent pairs share the global ceiling
    /// fairly: one busy pair cannot take another's floor.
    #[test]
    fn concurrent_pairs_each_keep_their_fair_share() {
        let budget = KnockBudget::new();
        let t0 = std::time::Instant::now();
        let ip = |i: u8| std::net::IpAddr::from([198, 51, 100, i]);
        let (greedy, honest) = ([10u8; 16], [11u8; 16]);
        // Both active at t0; the greedy one tries to send a whole ceiling.
        assert!(budget.take(honest, ip(2), t0, 0));
        let greedy_got = (0..ESCALATED_GLOBAL_PPS)
            .filter(|_| budget.take(greedy, ip(1), t0, 0))
            .count() as u32;
        assert!(
            greedy_got < ESCALATED_GLOBAL_PPS,
            "the greedy pair is held to its share"
        );
        let honest_got = (0..PAIR_FULL_PPS / 2)
            .filter(|_| budget.take(honest, ip(2), t0 + Duration::from_millis(300), 0))
            .count() as u32;
        assert!(honest_got > 0, "the honest pair still sends");
    }

    /// +ciris (third review, item 2): the window slides: a burst at the end
    /// of one window still counts at the start of the next.
    #[test]
    fn the_volume_window_slides() {
        let t0 = std::time::Instant::now();
        let mut w = Sliding::new(t0);
        w.cur = 1_000;
        let just_after = t0 + BUDGET_WINDOW + Duration::from_secs(1);
        let est = w.estimate(just_after);
        assert!(est > 990.0, "the previous window still counts: {est}");
        let est = w.estimate(t0 + 2 * BUDGET_WINDOW - Duration::from_secs(1));
        assert!(est < 10.0, "and fades as it slides out: {est}");
    }

    /// +ciris (fourth review G): the caps as Eric chose them, and the
    /// budget sized to fit them: three escalations per pair per window, and
    /// two concurrent escalations at their peak (320 knocks and 256 sockets'
    /// refreshes a second each), refilling with time.
    #[allow(clippy::assertions_on_constants)]
    #[test]
    fn the_budget_fits_three_escalations_and_two_concurrent_at_their_peak() {
        assert_eq!(wire::MAX_BIRTHDAY_SOCKETS, 256);
        assert_eq!(wire::MAX_SPRAY_PORTS, 1_750);
        assert_eq!(SPRAY_PPS, 320);
        assert_eq!(PAIR_FULL_PPS, 832);
        assert_eq!(ESCALATED_GLOBAL_PPS, 1_664);
        // The spray, started at ESCALATE_AFTER, ends inside the escalated
        // window with room to spare.
        let spray_ends = ESCALATE_AFTER
            + Duration::from_millis(wire::MAX_SPRAY_PORTS as u64 * 1_000 / u64::from(SPRAY_PPS));
        assert!(spray_ends <= Duration::from_millis(7_100), "{spray_ends:?}");
        assert!(spray_ends + Duration::from_secs(5) <= ESCALATED_PUNCH_WINDOW);
        assert!(PAIR_TARGET_VOLUME >= PAIR_ESCALATIONS as u32 * ESCALATION_SENDS);
        assert!(TARGET_VOLUME >= 2 * PAIR_TARGET_VOLUME);
        let budget = KnockBudget::new();
        let t0 = std::time::Instant::now();
        let ip = |i: u8| std::net::IpAddr::from([198, 51, 100, i]);
        // Two pairs, each at its peak need, over one second in 1 ms steps.
        let (p1, p2) = ([12u8; 16], [13u8; 16]);
        let mut got = (0u32, 0u32);
        for ms in 0..1_000u64 {
            let at = t0 + Duration::from_millis(ms);
            for _ in 0..PAIR_FULL_PPS.div_ceil(1_000) {
                got.0 += u32::from(budget.take(p1, ip(1), at, PAIR_FULL_PPS));
                got.1 += u32::from(budget.take(p2, ip(2), at, PAIR_FULL_PPS));
            }
        }
        assert!(
            got.0 >= PAIR_FULL_PPS * 95 / 100 && got.1 >= PAIR_FULL_PPS * 95 / 100,
            "both peaks fit: {got:?}"
        );
        // And the ceiling holds: one second's worth at once, then refills.
        let budget = KnockBudget::new();
        let ips: Vec<std::net::IpAddr> = (1..=200u8).map(ip).collect();
        let taken = (0..2 * ESCALATED_GLOBAL_PPS as usize)
            .filter(|i| budget.take([8u8; 16], ips[i % ips.len()], t0, ESCALATED_GLOBAL_PPS))
            .count();
        assert_eq!(
            taken as u32, ESCALATED_GLOBAL_PPS,
            "one second's worth at once"
        );
        assert!(
            budget.take([8u8; 16], ips[0], t0 + Duration::from_millis(10), 0),
            "refills"
        );
    }

    /// +ciris (Eric's condition 2): a pair's rate share is budgeted by the
    /// sockets it actually holds open, not by the 256 cap.
    #[test]
    fn the_rate_need_follows_the_sockets_actually_open() {
        let budget: &'static KnockBudget = Box::leak(Box::new(KnockBudget::new()));
        let esc = Escalation::new(budget, [14u8; 16], None, true, BIRTHDAY_AFTER);
        assert_eq!(esc.need_pps(), SPRAY_PPS);
        esc.open.store(64, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(esc.need_pps(), SPRAY_PPS + 128);
        esc.open.store(
            wire::MAX_BIRTHDAY_SOCKETS,
            std::sync::atomic::Ordering::Relaxed,
        );
        assert_eq!(esc.need_pps(), PAIR_FULL_PPS);
    }

    /// +ciris (re-review 2): no escalated send at all under a policy that
    /// may not escalate, and a pair whose allowance is spent sends nothing
    /// more; the decision is taken once per punch, at its first send.
    #[test]
    fn an_escalation_is_gated_by_policy_and_by_the_pair_allowance() {
        let ip: std::net::IpAddr = "198.51.100.9".parse().unwrap();
        let budget: &'static KnockBudget = Box::leak(Box::new(KnockBudget::new()));
        let gated = Escalation::new(budget, [3u8; 16], None, false, BIRTHDAY_AFTER);
        assert!(!gated.send(ip), "accept_all never escalates");
        for _ in 0..PAIR_ESCALATIONS {
            let esc = Escalation::new(budget, [4u8; 16], None, true, BIRTHDAY_AFTER);
            assert!(
                esc.send(ip) && esc.send(ip),
                "a granted punch keeps sending"
            );
            assert!(!esc.refused());
        }
        let spent = Escalation::new(budget, [4u8; 16], None, true, BIRTHDAY_AFTER);
        assert!(!spent.send(ip));
        assert!(spent.refused());
    }

    /// +ciris (review item 3, fourth review G): birthday sockets are
    /// counted process-wide (two sessions' full sets); a session takes at
    /// most a tranche at a time and the per-session cap in all; a third
    /// session gets what is left, and with no permit left opens nothing.
    #[allow(clippy::assertions_on_constants)]
    #[tokio::test]
    async fn birthday_sockets_open_by_tranche_within_the_permits() {
        assert_eq!(PROCESS_BIRTHDAY_SOCKETS, 512);
        let sem = Arc::new(tokio::sync::Semaphore::new(PROCESS_BIRTHDAY_SOCKETS));
        let peer: SocketAddr = "127.0.0.1:9".parse().unwrap();
        let mut one = BirthdaySet::new();
        let mut two = BirthdaySet::new();
        for (round, want) in [(1, 64), (2, 128), (3, 192), (4, 256), (5, 256)] {
            open_tranche(&mut one, peer, &sem).await;
            open_tranche(&mut two, peer, &sem).await;
            assert_eq!(one.opened.len(), want, "tranche {round}");
            assert_eq!(two.opened.len(), want, "tranche {round}");
        }
        assert!(one.full() && two.full(), "the per-session cap");
        let mut third = BirthdaySet::new();
        open_tranche(&mut third, peer, &sem).await;
        assert!(third.opened.is_empty(), "nothing left for a third");
        assert!(!third.quota.load(std::sync::atomic::Ordering::Relaxed));
        drop(one);
        open_tranche(&mut third, peer, &sem).await;
        assert_eq!(third.opened.len(), BIRTHDAY_TRANCHE, "what was freed");
        drop((two, third));
        assert_eq!(
            sem.available_permits(),
            PROCESS_BIRTHDAY_SOCKETS,
            "released with the sockets"
        );
    }

    /// +ciris (review item 4): no birthday socket at all (none bound, no
    /// permit) leaves the session socket punching, not a dead punch.
    #[tokio::test]
    async fn a_birthday_phase_with_no_socket_still_punches_on() {
        let a = Arc::new(loopback().await);
        let a_addr = a.local_addr().unwrap();
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let (session, token) = ([25u8; 16], [26u8; 32]);
        let peer = {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                // Silent past BIRTHDAY_AFTER, then an ordinary peer.
                tokio::time::sleep(BIRTHDAY_AFTER + Duration::from_millis(300)).await;
                let punch = wire::punch_frame(PunchKind::Punch, &session, &token, 1);
                let _ = a.send_to(&punch, b_addr).await;
                let mut buf = [0u8; 256];
                loop {
                    let Ok((len, src)) = a.recv_from(&mut buf).await else {
                        continue;
                    };
                    if let Some((PunchKind::Punch, seq)) =
                        wire::parse_punch_frame(&buf[..len], &session, &token)
                    {
                        let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                        let _ = a.send_to(&ack, src).await;
                    }
                }
            })
        };
        let r = punch_with_ports(
            &b,
            Some(Extras::Given(Vec::new())),
            std::slice::from_ref(&a_addr),
            &[],
            &session,
            &token,
            None,
            test_budget(),
            PunchShape::plain(),
        )
        .await;
        peer.abort();
        assert_eq!(r.map(|(p, w)| (p.peer, w.is_none())), Some((a_addr, true)));
    }

    /// +ciris (strategy model): the birthday sockets are gated on ACKS, not
    /// on hearing. A random side that hears the peer but whose own punches
    /// are never acked (its mapping toward the peer is not what the peer
    /// punches) opens them; one whose punch is acked at the gate does not.
    #[tokio::test]
    async fn birthday_sockets_open_unless_the_session_socket_is_acked() {
        for acks in [false, true] {
            let a = Arc::new(loopback().await);
            let a_addr = a.local_addr().unwrap();
            let b = loopback().await;
            let b_addr = b.local_addr().unwrap();
            let mut extras = Vec::new();
            for _ in 0..3 {
                extras.push(Arc::new(loopback().await));
            }
            let (session, token) = ([27u8; 16], [28u8; 32]);
            // The peer punches at once; it acks B's punches only when `acks`.
            let peer = {
                let a = Arc::clone(&a);
                tokio::spawn(async move {
                    let punch = wire::punch_frame(PunchKind::Punch, &session, &token, 1);
                    let _ = a.send_to(&punch, b_addr).await;
                    let mut buf = [0u8; 256];
                    loop {
                        let Ok((len, src)) = a.recv_from(&mut buf).await else {
                            continue;
                        };
                        if let Some((PunchKind::Punch, seq)) =
                            wire::parse_punch_frame(&buf[..len], &session, &token)
                        {
                            if acks && src == b_addr {
                                let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                                let _ = a.send_to(&ack, src).await;
                            }
                        }
                    }
                })
            };
            let mut diag = PunchDiag::new(std::slice::from_ref(&a_addr), &[], session);
            let open = Arc::clone(&diag.birthday_open);
            let now = tokio::time::Instant::now();
            let punching = punch_birthday(
                &b,
                Extras::Given(extras),
                std::slice::from_ref(&a_addr),
                &[],
                &session,
                &token,
                &mut diag,
                now + PUNCH_WINDOW,
                now + ESCALATE_AFTER,
                None,
                test_budget(),
                None,
            );
            let _ =
                tokio::time::timeout(BIRTHDAY_AFTER + Duration::from_millis(400), punching).await;
            peer.abort();
            let opened = open.load(std::sync::atomic::Ordering::Relaxed);
            assert_eq!(opened, if acks { 0 } else { 3 }, "acks={acks}");
        }
    }

    /// +ciris (docs/direct_link/nomination.md): who may leave the session
    /// socket for a birthday socket the peer reached.
    #[test]
    fn the_birthday_switch_follows_the_nomination_rule() {
        // Without nomination: only while the session socket heard nothing.
        assert!(may_switch(None, false, false, true));
        assert!(!may_switch(None, true, false, true));
        // The initiator: while nothing it sent is acked; an ack-only hit
        // only while the session socket has heard nothing either (pass 5).
        assert!(may_switch(Some(Role::Initiator), true, false, true));
        assert!(!may_switch(Some(Role::Initiator), true, false, false));
        assert!(may_switch(Some(Role::Initiator), false, false, false));
        assert!(!may_switch(Some(Role::Initiator), true, true, true));
        // The responder: on a nomination, whatever its session socket saw.
        assert!(may_switch(Some(Role::Responder), true, true, true));
    }

    /// +ciris (review item 6): only the SAME socket toward two observers
    /// says whether a NAT maps per destination, and only that decides "q"
    /// or "b".
    #[test]
    fn the_nat_class_needs_two_observers_and_decides_what_is_advertised() {
        let m = |p: u16| SocketAddr::new("203.0.113.9".parse().unwrap(), p);
        let host: SocketAddr = "192.168.1.4:40000".parse().unwrap();
        assert_eq!(
            classify_nat(Some(m(40000)), None, &[host]),
            NatClass::Unknown
        );
        assert_eq!(classify_nat(None, Some(m(1)), &[host]), NatClass::Unknown);
        assert_eq!(
            classify_nat(Some(m(40000)), Some(m(40000)), &[host]),
            NatClass::EndpointIndependent
        );
        assert_eq!(
            classify_nat(Some(m(40000)), Some(m(40001)), &[host]),
            NatClass::EndpointDependent
        );
        let public: SocketAddr = "203.0.113.9:5000".parse().unwrap();
        assert_eq!(classify_nat(Some(public), None, &[public]), NatClass::NoNat);
        let steady = steps_from(40000, 40001, 40002);
        let random = steps_from(40000, 51234, 33310);
        // An EIM NAT that randomises per socket: random steps, but no "b".
        assert_eq!(
            advertise(NatClass::EndpointIndependent, Some(random)),
            (vec![], false)
        );
        assert_eq!(advertise(NatClass::Unknown, Some(random)), (vec![], false));
        assert!(advertise(NatClass::EndpointDependent, Some(random)).1);
        // Steady steps may be chance: the sockets go with the prediction
        // (leviculum#128), except where nothing was allocated.
        let (q, b) = advertise(NatClass::EndpointDependent, Some(steady));
        assert!(!q.is_empty() && b);
        let kept = AllocationSteps {
            tracks_local: true,
            ..steady
        };
        assert_eq!(
            advertise(NatClass::EndpointDependent, Some(kept)),
            (vec![], false)
        );
        assert_eq!(
            advertise(NatClass::EndpointDependent, None),
            (vec![], false)
        );
    }

    /// +ciris (Eric's ruling, item 6): with no observer able to tell, our
    /// own random allocation steps are the evidence: "b", and the birthday
    /// phase gated on the full silence gate; steady steps advertise nothing
    /// (never "q" without two observers).
    #[test]
    fn the_own_evidence_fallback_needs_random_steps() {
        let random = steps_from(40000, 51234, 33310);
        let steady = steps_from(40000, 40001, 40002);
        assert_eq!(
            decide(NatClass::Unknown, Some(random)),
            (vec![], true, EdmEvidence::FallbackSilenceRandom)
        );
        assert_eq!(
            decide(NatClass::Unknown, Some(steady)),
            (vec![], false, EdmEvidence::None)
        );
        assert_eq!(
            decide(NatClass::Unknown, None),
            (vec![], false, EdmEvidence::None)
        );
        assert_eq!(
            decide(NatClass::EndpointDependent, Some(random)),
            (vec![], true, EdmEvidence::TwoObserver)
        );
        let (q, b, e) = decide(NatClass::EndpointDependent, Some(steady));
        assert!(!q.is_empty() && b && e == EdmEvidence::TwoObserver);
        // A real pair's first attempt was lost to these (leviculum#128).
        assert_eq!(
            decide(
                NatClass::EndpointDependent,
                Some(steps_from(40100, 40077, 40013))
            ),
            (vec![], true, EdmEvidence::TwoObserver)
        );
        assert_eq!(
            decide(NatClass::EndpointIndependent, Some(random)),
            (vec![], false, EdmEvidence::None)
        );
    }

    /// +ciris (re-review 6): a second observer of the other address family,
    /// or the facilitator itself, is never compared.
    #[test]
    fn a_second_observer_counts_only_in_the_same_family() {
        let v4: SocketAddr = "203.0.113.7:4242".parse().unwrap();
        let v4b: SocketAddr = "203.0.113.7:4243".parse().unwrap();
        let v6: SocketAddr = "[2001:db8::7]:4243".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:203.0.113.7]:4243".parse().unwrap();
        assert!(second_observer_usable(v4, v4b));
        assert!(second_observer_usable(v4, mapped));
        assert!(!second_observer_usable(v4, v6));
        assert!(!second_observer_usable(v4, v4));
    }

    /// +ciris (the server's condition on dial + 1): the prober sends the
    /// facilitator's second probe port (udp) probes and nothing else.
    #[tokio::test]
    async fn the_second_probe_port_gets_probes_only() {
        let first = loopback().await;
        let first_addr = first.local_addr().unwrap();
        let second = Arc::new(loopback().await);
        let second_addr = second.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(Vec::<Vec<u8>>::new()));
        // The facilitator answers on the first port; the second records.
        let answer = tokio::spawn(async move {
            let mut buf = [0u8; 576];
            loop {
                let Ok((len, src)) = first.recv_from(&mut buf).await else {
                    continue;
                };
                if let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) {
                    let _ = first.send_to(&wire::rnsp_response(&nonce, &src), src).await;
                }
            }
        });
        let record = {
            let (second, seen) = (Arc::clone(&second), Arc::clone(&seen));
            tokio::spawn(async move {
                let mut buf = [0u8; 576];
                loop {
                    let Ok((len, src)) = second.recv_from(&mut buf).await else {
                        continue;
                    };
                    seen.lock().unwrap().push(buf[..len].to_vec());
                    if let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) {
                        let _ = second
                            .send_to(&wire::rnsp_response(&nonce, &src), src)
                            .await;
                    }
                }
            })
        };
        let (tx, mut rx) = mpsc::channel(4);
        let facilitators = Facilitators::new(&DirectLinkSettings::default());
        facilitators.set_resolved(vec![(second_addr, ProbeProtocol::Rnsp)]);
        let mut rt = DirectLinkRuntime::new(tx, facilitators, Guard::quiet());
        rt.run(DirectLinkJob::Probe {
            session: [31u8; 16],
            server: first_addr,
            protocol: ProbeProtocol::Rnsp,
        });
        let outcome = tokio::time::timeout(Duration::from_secs(5), rx.recv()).await;
        answer.abort();
        record.abort();
        assert!(matches!(
            outcome,
            Ok(Some(Outcome::Probed {
                public: Some(_),
                second_answered: true,
                ..
            }))
        ));
        let seen = seen.lock().unwrap();
        assert!(!seen.is_empty(), "the second port was probed");
        assert!(
            seen.iter().all(|f| wire::parse_rnsp_request(f).is_some()),
            "only RNSP probes"
        );
    }

    /// +ciris (re-review 7): a knock the budget refuses is not counted as
    /// sprayed (it never left).
    #[tokio::test]
    async fn a_refused_knock_is_not_counted_as_sprayed() {
        let a = loopback().await;
        let advertised = loopback().await.local_addr().unwrap();
        let (session, token) = ([33u8; 16], [34u8; 32]);
        let budget: &'static KnockBudget = Box::leak(Box::new(KnockBudget::new()));
        for _ in 0..PAIR_ESCALATIONS {
            assert!(budget.escalate([5u8; 16], None, std::time::Instant::now()));
        }
        let esc = Escalation::new(budget, [5u8; 16], None, true, BIRTHDAY_AFTER);
        let mut diag = PunchDiag::new(std::slice::from_ref(&advertised), &[], session);
        let now = tokio::time::Instant::now();
        let r = punch_inner(
            &a,
            std::slice::from_ref(&advertised),
            &[],
            &session,
            &token,
            &mut diag,
            now + Duration::from_millis(600),
            now,
            cycle(vec![50_001, 50_002, 50_003]),
            None,
            &esc,
            None,
        )
        .await;
        assert!(r.is_none());
        assert!(esc.refused());
        assert_eq!(diag.sprayed, 0);
        assert!(diag.knocks_refused > 0);
        assert_eq!(diag.knocks, 0);
    }

    /// +ciris (third review N4): a facilitator answers one source at most
    /// FACILITATOR_REPLIES_PER_SEC a second; others are not held back by it.
    #[test]
    fn a_facilitator_limits_replies_per_source() {
        let mut limit = ReplyLimit::new();
        let t0 = std::time::Instant::now();
        let a: SocketAddr = "198.51.100.1:40000".parse().unwrap();
        let b: SocketAddr = "198.51.100.2:40000".parse().unwrap();
        let got = (0..100).filter(|_| limit.allow(a, t0)).count();
        assert_eq!(got as f64, FACILITATOR_REPLIES_PER_SEC);
        assert!(limit.allow(b, t0), "another source is unaffected");
        assert!(limit.allow(a, t0 + Duration::from_secs(1)), "it refills");
    }

    /// +ciris (fourth review C): a carrier-NAT address is many subscribers:
    /// each of its ports (one prober's socket) gets its own rate, under a
    /// larger cap for the IP; a full table forgets its least recently used
    /// sources instead of refusing a newcomer; a global cap bounds the port.
    #[test]
    fn a_facilitator_serves_a_shared_address_and_never_locks_out_a_newcomer() {
        let mut limit = ReplyLimit::new();
        let t0 = std::time::Instant::now();
        let cgnat = |port: u16| SocketAddr::new("198.51.100.3".parse().unwrap(), port);
        // Twenty subscribers behind one address, each probing a handful.
        let served = (0..20u16)
            .flat_map(|i| (0..5).map(move |_| cgnat(20_000 + i)))
            .filter(|src| limit.allow(*src, t0))
            .count();
        assert_eq!(served, 100, "one address, many probers");
        // But not without bound: the address's own cap.
        let flood = (0..1_000u16)
            .filter(|i| limit.allow(cgnat(30_000 + i), t0))
            .count();
        assert!(flood < 1_000 && flood as f64 <= FACILITATOR_IP_REPLIES_PER_SEC);
        // A full table (sources spread so no rate binds) takes a newcomer.
        let mut limit = ReplyLimit::new();
        for i in 0..FACILITATOR_SOURCES as u32 {
            let src = SocketAddr::new(std::net::IpAddr::from(i.to_be_bytes()), 1);
            assert!(limit.allow(src, t0 + Duration::from_millis(u64::from(i))));
        }
        let late = t0 + Duration::from_secs(10);
        assert!(
            limit.allow("203.0.113.200:9".parse().unwrap(), late),
            "a newcomer"
        );
        assert!(limit.tracked() <= FACILITATOR_SOURCES);
        // The global cap.
        let mut limit = ReplyLimit::new();
        let total = (0..(2.0 * FACILITATOR_GLOBAL_REPLIES_PER_SEC) as u32)
            .filter(|i| {
                let src = SocketAddr::new(std::net::IpAddr::from(i.to_be_bytes()), 2);
                limit.allow(src, t0)
            })
            .count();
        assert_eq!(total as f64, FACILITATOR_GLOBAL_REPLIES_PER_SEC);
    }

    /// +ciris (leviculum#124): a newcomer costs a full table one source, the
    /// one unused for longest, and not an eighth of them.
    #[test]
    fn a_facilitator_forgets_one_source_for_a_newcomer() {
        let mut limit = ReplyLimit::new();
        let t0 = std::time::Instant::now();
        let source = |i: u32| SocketAddr::new(IpAddr::from(i.to_be_bytes()), 1);
        for i in 0..FACILITATOR_SOURCES as u32 {
            limit.allow(source(i), t0 + Duration::from_millis(u64::from(i)));
        }
        let late = t0 + Duration::from_secs(10);
        limit.allow(source(0), late);
        limit.allow("203.0.113.200:9".parse().unwrap(), late);
        assert_eq!(limit.tracked(), FACILITATOR_SOURCES);
        assert!(limit.sources.contains_key(&source(0)), "used again");
        assert!(!limit.sources.contains_key(&source(1)), "the oldest use");
    }

    /// +ciris (strategy review): the measuring sockets get OS-random local
    /// ports, so behind a port-preserving NAT (or none) their mappings look
    /// like random allocation. Mappings that track the local ports are never
    /// "random" and predict nothing, on either evidence kind.
    #[test]
    fn steps_that_track_the_local_ports_are_never_random() {
        // Port-preserving, OS-random locals.
        assert!(tracks_local([
            (40_000, 40_000),
            (51_234, 51_234),
            (33_017, 33_017)
        ]));
        // A port-shifting NAT: one offset.
        assert!(tracks_local([
            (40_100, 40_000),
            (51_334, 51_234),
            (33_117, 33_017)
        ]));
        // A NAT of its own allocation.
        assert!(!tracks_local([
            (61_002, 40_000),
            (17_455, 51_234),
            (29_871, 33_017)
        ]));
        // A genuinely random NAT (mappings that do not track the locals)
        // still reads random, on both evidence kinds.
        let mut s = steps_from(40_000, 51_234, 33_017);
        assert!(!s.tracks_local);
        assert!(
            decide(NatClass::Unknown, Some(s)).1,
            "random-looking steps alone"
        );
        assert!(
            advertise(NatClass::EndpointDependent, Some(s)).1,
            "two-observer random"
        );
        s.tracks_local = true;
        assert_eq!(
            decide(NatClass::Unknown, Some(s)),
            (Vec::new(), false, EdmEvidence::None)
        );
        assert_eq!(
            advertise(NatClass::EndpointDependent, Some(s)),
            (Vec::new(), false)
        );
    }

    /// +ciris (strategy review): on loopback (no NAT, OS-random ports) the
    /// live measurement says the mappings track the local ports.
    #[tokio::test]
    async fn the_allocation_measurement_sees_no_nat_on_loopback() {
        let facilitator = loopback().await;
        let server = facilitator.local_addr().unwrap();
        let task = serve_facilitator(facilitator);
        let socket = loopback().await;
        let local = socket.local_addr().unwrap().port();
        let public = probe(&socket, server, ProbeProtocol::Rnsp).await.unwrap();
        let steps = allocation_steps(server, ProbeProtocol::Rnsp, public.port(), Some(local))
            .await
            .expect("measured");
        task.abort();
        assert!(steps.tracks_local, "{steps:?}");
        assert!(!decide(NatClass::Unknown, Some(steps)).1);
    }

    /// The two allocation probes run at once: order them by distance from
    /// the base, so a steady allocator reads steady either way round.
    #[test]
    fn parallel_allocation_steps_read_the_same_either_way_round() {
        assert_eq!(
            steps_from(40000, 40002, 40001),
            steps_from(40000, 40001, 40002)
        );
        let s = steps_from(40000, 40002, 40001);
        assert_eq!((s.step1, s.step2, s.last), (1, 1, 40002));
    }

    /// +ciris (review item 8): a silent facilitator ends the allocation
    /// measurement within its deadline, with no prediction.
    #[tokio::test]
    async fn the_allocation_measurement_keeps_its_deadline() {
        let silent = loopback().await;
        let started = tokio::time::Instant::now();
        let steps = allocation_steps(
            silent.local_addr().unwrap(),
            ProbeProtocol::Rnsp,
            40000,
            None,
        )
        .await;
        assert!(steps.is_none());
        assert!(started.elapsed() < ALLOCATION_DEADLINE + Duration::from_millis(300));
    }

    /// +ciris: behind a random NAT, the punch runs on whichever birthday
    /// socket the peer reaches; both ends settle on that one pair, and the
    /// socket comes back for the interface.
    #[tokio::test]
    async fn a_birthday_socket_the_peer_reaches_carries_the_path() {
        let a = loopback().await;
        let a_addr = a.local_addr().unwrap();
        // B's probe socket cannot reach A at all (IPv6-only, A is IPv4): only
        // a birthday socket can.
        let Ok(b) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let mut extras = Vec::new();
        for _ in 0..8 {
            extras.push(Arc::new(loopback().await));
        }
        let extra_addrs: Vec<SocketAddr> = extras.iter().map(|e| e.local_addr().unwrap()).collect();
        let b_advertised = b.local_addr().unwrap();
        let (session, token) = ([15u8; 16], [16u8; 32]);
        let spray_ports: Vec<u16> = extra_addrs.iter().map(|a| a.port()).collect();
        // A knows B only by its advertised port, on the IPv4 side.
        let to_b = [SocketAddr::new(a_addr.ip(), b_advertised.port())];
        // A acks late punches once it is through, as its direct interface
        // does.
        let a_side = async {
            let r = punch_with_ports(
                &a,
                None,
                &to_b,
                &[],
                &session,
                &token,
                cycle(spray_ports),
                test_budget(),
                PunchShape::plain(),
            )
            .await;
            let mut buf = [0u8; 256];
            let until = tokio::time::Instant::now() + Duration::from_secs(3);
            while let Ok(Ok((len, src))) =
                tokio::time::timeout_at(until, a.recv_from(&mut buf)).await
            {
                if let Some((PunchKind::Punch, seq)) =
                    wire::parse_punch_frame(&buf[..len], &session, &token)
                {
                    let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                    let _ = a.send_to(&ack, src).await;
                }
            }
            r
        };
        let (ra, rb) = tokio::join!(
            a_side,
            punch_with_ports(
                &b,
                Some(Extras::Given(extras)),
                std::slice::from_ref(&a_addr),
                &[],
                &session,
                &token,
                None,
                test_budget(),
                PunchShape::plain()
            )
        );
        let (pa, _) = ra.expect("A punches through");
        let (pb, winner) = rb.expect("B punches through");
        let winner = winner.expect("on a birthday socket");
        assert_eq!(pb.peer, a_addr);
        assert_eq!(pa.peer, winner.local_addr().unwrap());
        assert!(extra_addrs.contains(&pa.peer));
    }

    /// +ciris (fourth review G): toward a silent peer the birthday sockets
    /// open in tranches of 64, one every 500 ms from the birthday gate, up
    /// to 256, and the diag line knows how far they got.
    #[tokio::test]
    async fn birthday_sockets_ramp_by_tranche_while_nothing_is_heard() {
        let b = loopback().await;
        // It stays open, or one of the 256 may get its port and hear the others.
        let silent = loopback().await;
        let nobody = silent.local_addr().unwrap();
        let sem = Arc::new(tokio::sync::Semaphore::new(PROCESS_BIRTHDAY_SOCKETS));
        let (session, token) = ([41u8; 16], [42u8; 32]);
        let mut diag = PunchDiag::new(std::slice::from_ref(&nobody), &[], session);
        let open = Arc::clone(&diag.birthday_open);
        let tranches = Arc::clone(&diag.birthday_tranches);
        let now = tokio::time::Instant::now();
        let punching = punch_birthday(
            &b,
            Extras::OpenFrom(Arc::clone(&sem)),
            std::slice::from_ref(&nobody),
            &[],
            &session,
            &token,
            &mut diag,
            now + ESCALATED_PUNCH_WINDOW,
            now + ESCALATE_AFTER,
            None,
            test_budget(),
            None,
        );
        let sample = async {
            let mut seen = Vec::new();
            for at in [250u64, 750, 1_250, 1_750, 2_750] {
                tokio::time::sleep_until(now + BIRTHDAY_AFTER + Duration::from_millis(at)).await;
                seen.push(open.load(std::sync::atomic::Ordering::Relaxed));
            }
            seen
        };
        let (_, seen) = tokio::join!(
            tokio::time::timeout(BIRTHDAY_AFTER + Duration::from_millis(3_000), punching),
            sample
        );
        assert_eq!(seen, [64, 128, 192, 256, 256]);
        assert_eq!(tranches.load(std::sync::atomic::Ordering::Relaxed), 4);
        assert_eq!(
            sem.available_permits(),
            PROCESS_BIRTHDAY_SOCKETS,
            "every socket closed with the punch"
        );
    }

    /// +ciris (fourth review G): a send that fails (a carrier NAT's port
    /// quota, a host out of sockets) stops the ramp where it is.
    #[tokio::test]
    async fn a_failing_send_stops_the_ramp() {
        let b = loopback().await;
        // A broadcast without SO_BROADCAST is refused on every platform
        // (EACCES, WSAEACCES); port 0, the first choice, sends fine on
        // Windows.
        let nowhere: SocketAddr = "255.255.255.255:9".parse().unwrap();
        let sem = Arc::new(tokio::sync::Semaphore::new(PROCESS_BIRTHDAY_SOCKETS));
        let (session, token) = ([43u8; 16], [44u8; 32]);
        let mut diag = PunchDiag::new(std::slice::from_ref(&nowhere), &[], session);
        let open = Arc::clone(&diag.birthday_open);
        let quota = Arc::clone(&diag.birthday_quota);
        let now = tokio::time::Instant::now();
        let punching = punch_birthday(
            &b,
            Extras::OpenFrom(Arc::clone(&sem)),
            std::slice::from_ref(&nowhere),
            &[],
            &session,
            &token,
            &mut diag,
            now + ESCALATED_PUNCH_WINDOW,
            now + ESCALATE_AFTER,
            None,
            test_budget(),
            None,
        );
        let _ = tokio::time::timeout(BIRTHDAY_AFTER + Duration::from_millis(1_800), punching).await;
        assert_eq!(
            open.load(std::sync::atomic::Ordering::Relaxed),
            BIRTHDAY_TRANCHE
        );
        assert!(quota.load(std::sync::atomic::Ordering::Relaxed));
    }

    /// +ciris: a relay standing in for one path between A and B: A reaches
    /// B at `to_b` and is seen there from `to_a`, and the reverse. It drops
    /// the punch frames of one kind in one direction, so a test decides
    /// which pairs each side can prove.
    struct PathRelay {
        to_b: SocketAddr,
        to_a: SocketAddr,
        task: tokio::task::JoinHandle<()>,
    }

    impl PathRelay {
        async fn new(
            bind: &str,
            a: SocketAddr,
            b: SocketAddr,
            drop_a_to_b: Option<PunchKind>,
            drop_b_to_a: Option<PunchKind>,
        ) -> Option<Self> {
            let p = UdpSocket::bind(bind).await.ok()?;
            let q = UdpSocket::bind(bind).await.ok()?;
            let (to_b, to_a) = (p.local_addr().ok()?, q.local_addr().ok()?);
            let task = tokio::spawn(async move {
                let (mut bp, mut bq) = ([0u8; 2048], [0u8; 2048]);
                loop {
                    tokio::select! {
                        Ok((len, _)) = p.recv_from(&mut bp) => {
                            let f = &bp[..len];
                            if drop_a_to_b.is_none() || wire::punch_frame_kind(f) != drop_a_to_b {
                                let _ = q.send_to(f, b).await;
                            }
                        }
                        Ok((len, _)) = q.recv_from(&mut bq) => {
                            let f = &bq[..len];
                            if drop_b_to_a.is_none() || wire::punch_frame_kind(f) != drop_b_to_a {
                                let _ = p.send_to(f, a).await;
                            }
                        }
                    }
                }
            });
            Some(PathRelay { to_b, to_a, task })
        }
    }

    impl Drop for PathRelay {
        fn drop(&mut self) {
            self.task.abort();
        }
    }

    /// Punch A (the initiator) and B (the responder) toward each other over
    /// two relays, `first` and `second`, each side naming its targets in
    /// its own order; `nominate` puts nomination in force.
    async fn punch_over(
        a: &UdpSocket,
        b: &UdpSocket,
        a_targets: &[SocketAddr],
        b_targets: &[SocketAddr],
        nominate: bool,
        session: SessionId,
    ) -> (Option<SocketAddr>, Option<SocketAddr>) {
        let token = [0x3Cu8; 32];
        let shape = |role| PunchShape {
            window: Duration::from_secs(4),
            nomination: nominate.then_some(role),
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        };
        let (ra, rb) = tokio::join!(
            punch_with_ports(
                a,
                None,
                a_targets,
                &[],
                &session,
                &token,
                None,
                nominating_budget([0x4E; 16]),
                shape(Role::Initiator)
            ),
            async {
                let r = punch_with_ports(
                    b,
                    None,
                    b_targets,
                    &[],
                    &session,
                    &token,
                    None,
                    nominating_budget([0x4E; 16]),
                    shape(Role::Responder),
                )
                .await;
                // B's direct interface (here: its MTU probe phase) acks the
                // initiator's late punches, nominations among them.
                if let Some((p, _)) = &r {
                    let mut early = Vec::new();
                    let _ = probe_path_mtu(b, p.peer, &session, &token, &mut early, soon()).await;
                }
                r
            }
        );
        (ra.map(|(p, _)| p.peer), rb.map(|(p, _)| p.peer))
    }

    /// +ciris (pair agreement; the TLA+ model's `samenat-hairpin` trace,
    /// property SamePath): two nodes behind one hairpinning NAT. A proves
    /// B's host candidate first (the LAN path: its acks to B are lost),
    /// B proves A's hairpinned public mapping first (that path's acks to A
    /// are lost). Each settling on its own first proven pair, they commit to
    /// different pairs and each drops the other's frames. With nomination B
    /// takes A's pair: both ends use one 5-tuple.
    #[tokio::test]
    async fn samenat_hairpin_both_ends_settle_on_the_nominated_pair() {
        let (a, b) = (loopback().await, loopback().await);
        let (a_real, b_real) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        for nominate in [false, true] {
            let lan = PathRelay::new("127.0.0.1:0", a_real, b_real, Some(PunchKind::Ack), None)
                .await
                .unwrap();
            let hairpin = PathRelay::new("127.0.0.1:0", a_real, b_real, None, Some(PunchKind::Ack))
                .await
                .unwrap();
            // Each side's public candidate first, then the host candidate.
            let a_targets = [hairpin.to_b, lan.to_b];
            let b_targets = [hairpin.to_a, lan.to_a];
            let session = [0x50 + u8::from(nominate); 16];
            let (pa, pb) = punch_over(&a, &b, &a_targets, &b_targets, nominate, session).await;
            if nominate {
                assert_eq!(pa, Some(lan.to_b), "A on the LAN pair");
                assert_eq!(pb, Some(lan.to_a), "and B on the same pair");
            } else {
                // The bug, without nomination: never one pair. B settles on
                // the hairpin at once; A proves the LAN pair only if its
                // punch reached B before that (after it, B listens to the
                // hairpin peer alone), else A ends with none. Which of the
                // two is a race (a slow runner gave None).
                assert_eq!(pb, Some(hairpin.to_a), "B on the hairpin pair");
                assert!(
                    pa == Some(lan.to_b) || pa.is_none(),
                    "A on another pair or none: {pa:?}"
                );
            }
        }
    }

    /// +ciris (pair agreement): a dual-stack pair where each side hears a
    /// different family first (A proves IPv4 only, B IPv6 only). With
    /// nomination both use A's IPv4 pair.
    #[tokio::test]
    async fn a_dual_stack_pair_hearing_different_families_first_agrees() {
        let dual = || async {
            let s = bind_session_socket("127.0.0.1:1".parse().unwrap()).ok()?;
            let s = UdpSocket::from_std(s).ok()?;
            s.local_addr().ok()?.is_ipv6().then_some(s)
        };
        let (Some(a), Some(b)) = (dual().await, dual().await) else {
            return; // no dual-stack sockets on this host
        };
        let (pa, pb) = (
            a.local_addr().unwrap().port(),
            b.local_addr().unwrap().port(),
        );
        let v4 = |p: u16| SocketAddr::from(([127, 0, 0, 1], p));
        let v6 = |p: u16| SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], p));
        let Some(r6) = PathRelay::new("[::1]:0", v6(pa), v6(pb), None, Some(PunchKind::Ack)).await
        else {
            return; // no IPv6 loopback
        };
        let r4 = PathRelay::new("127.0.0.1:0", v4(pa), v4(pb), Some(PunchKind::Ack), None)
            .await
            .unwrap();
        // A lists IPv4 first, B IPv6 first.
        let a_targets = [r4.to_b, r6.to_b];
        let b_targets = [r6.to_a, r4.to_a];
        let (ga, gb) = punch_over(&a, &b, &a_targets, &b_targets, false, [0x60; 16]).await;
        // The bug: never one pair. B settles on IPv6 at once; A proves IPv4
        // only if its punch reached B before that, else A ends with none (a
        // race, as in samenat_hairpin_both_ends_settle_on_the_nominated_pair).
        assert_eq!(gb, Some(r6.to_a), "the bug: B on IPv6");
        assert!(
            ga == Some(r4.to_b) || ga.is_none(),
            "A on IPv4 or none: {ga:?}"
        );
        let (ga, gb) = punch_over(&a, &b, &a_targets, &b_targets, true, [0x61; 16]).await;
        assert_eq!((ga, gb), (Some(r4.to_b), Some(r4.to_a)), "one pair, A's");
    }

    /// +ciris (docs/direct_link/nomination.md, one rule): the hard side as
    /// the responder under nomination. Its birthday sockets ack every punch
    /// and keep listening; the initiator proves one of their pairs, names
    /// it, and the responder settles on exactly the birthday socket the
    /// nomination arrived on, which carries the path.
    #[tokio::test]
    async fn a_nominated_birthday_socket_carries_the_path() {
        let a = loopback().await;
        let a_addr = a.local_addr().unwrap();
        // B's probe socket cannot reach A at all (IPv6-only, A is IPv4): only
        // a birthday socket can.
        let Ok(b) = UdpSocket::bind("[::1]:0").await else {
            return;
        };
        let mut extras = Vec::new();
        for _ in 0..8 {
            extras.push(Arc::new(loopback().await));
        }
        let extra_addrs: Vec<SocketAddr> = extras.iter().map(|e| e.local_addr().unwrap()).collect();
        let (session, token) = ([45u8; 16], [46u8; 32]);
        let spray_ports: Vec<u16> = extra_addrs.iter().map(|a| a.port()).collect();
        let to_b = [SocketAddr::new(a_addr.ip(), b.local_addr().unwrap().port())];
        let shape = |role| PunchShape {
            window: PUNCH_WINDOW,
            nomination: Some(role),
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        };
        let (ra, rb) = tokio::join!(
            punch_with_ports(
                &a,
                None,
                &to_b,
                &[],
                &session,
                &token,
                cycle(spray_ports),
                nominating_budget([0x5E; 16]),
                shape(Role::Initiator)
            ),
            punch_with_ports(
                &b,
                Some(Extras::Given(extras)),
                std::slice::from_ref(&a_addr),
                &[],
                &session,
                &token,
                None,
                nominating_budget([0x5E; 16]),
                shape(Role::Responder)
            )
        );
        let (pa, _) = ra.expect("A punches through");
        let (pb, winner) = rb.expect("B punches through");
        let winner = winner.expect("on a birthday socket");
        assert_eq!(pb.peer, a_addr);
        assert_eq!(
            pa.peer,
            winner.local_addr().unwrap(),
            "A nominated B's winner"
        );
    }

    /// +ciris (review pass 5, item 2): a nomination is taken only from a
    /// source the responder had already heard and acked. One forged
    /// nominate-flagged punch from a new address (the token travels in clear,
    /// so an on-path observer has it) does not pin the path there.
    #[tokio::test]
    async fn one_forged_nomination_from_a_new_address_pins_nothing() {
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let nobody = loopback().await.local_addr().unwrap();
        let forger = loopback().await;
        let (session, token) = ([47u8; 16], [48u8; 32]);
        let forged = wire::punch_frame(
            PunchKind::Punch,
            &session,
            &token,
            wire::punch_seq(1, 0, true),
        );
        let send = async {
            tokio::time::sleep(Duration::from_millis(200)).await;
            let _ = forger.send_to(&forged, b_addr).await;
        };
        let shape = PunchShape {
            window: Duration::from_millis(1_500),
            nomination: Some(Role::Responder),
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        };
        let (r, _) = tokio::join!(
            punch_with_ports(
                &b,
                None,
                std::slice::from_ref(&nobody),
                &[],
                &session,
                &token,
                None,
                nominating_budget([0x6E; 16]),
                shape
            ),
            send
        );
        assert!(
            r.is_none(),
            "settled on a forged nomination: {:?}",
            r.map(|(p, _)| p.peer)
        );
    }

    /// +ciris (pair agreement, the nomination secret): an observer ON the
    /// path has the token (it is in clear in every punch) but never the
    /// secret (only the encrypted link carried it). Its two-datagram attack,
    /// a punch to become an acked source and then a flagged punch, pins
    /// nothing: the nomination does not prove the secret.
    #[tokio::test]
    async fn an_observer_with_the_token_cannot_nominate_without_the_secret() {
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let nobody = loopback().await.local_addr().unwrap();
        let observer = loopback().await;
        let (session, token) = ([49u8; 16], [50u8; 32]);
        let punch = wire::punch_frame(
            PunchKind::Punch,
            &session,
            &token,
            wire::punch_seq(1, 0, false),
        );
        let flagged = wire::punch_frame(
            PunchKind::Punch,
            &session,
            &token,
            wire::punch_seq(2, 0, true),
        );
        // A guess at the proof, with a secret of its own.
        let guessed = wire::nomination_frame(
            &session,
            &token,
            wire::punch_seq(3, 0, true),
            &wire::NominationSecret([0u8; 16]),
        );
        let send = async {
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = observer.send_to(&punch, b_addr).await;
            tokio::time::sleep(Duration::from_millis(150)).await;
            let _ = observer.send_to(&flagged, b_addr).await;
            let _ = observer.send_to(&guessed, b_addr).await;
        };
        let shape = PunchShape {
            window: Duration::from_millis(1_500),
            nomination: Some(Role::Responder),
            listen_hold: Duration::ZERO,
            head_start: HeadStart::NONE,
        };
        let (r, _) = tokio::join!(
            punch_with_ports(
                &b,
                None,
                std::slice::from_ref(&nobody),
                &[],
                &session,
                &token,
                None,
                nominating_budget([0x7E; 16]),
                shape
            ),
            send
        );
        assert!(
            r.is_none(),
            "settled without the secret: {:?}",
            r.map(|(p, _)| p.peer)
        );
    }

    /// +ciris (review pass 5, item 3): the punch ends a probe's length before
    /// its window, so the verdict, the path-MTU probe included, is in by the
    /// window's end.
    #[test]
    fn the_verdict_with_its_mtu_probe_fits_the_window() {
        for window in [PUNCH_WINDOW, ESCALATED_PUNCH_WINDOW] {
            assert!(
                punch_span(window) + MTU_PROBE_WINDOW <= window,
                "{window:?}"
            );
        }
    }

    /// +ciris (review pass 5, item 4): with an unsequenced peer (rns-rs, a
    /// keepalive every 30 s) the path survives one lost keepalive: four of
    /// its intervals before it is called dead.
    #[test]
    fn an_unsequenced_peer_survives_a_lost_keepalive() {
        let plain = DirectUdpTiming::default();
        assert!(!plain.sequenced);
        assert!(
            plain.inactivity >= 4 * Duration::from_secs(30),
            "{:?}",
            plain.inactivity
        );
    }

    /// Heard at its advertised address, the peer's mapping did not move: its
    /// predicted ports stop being punched, and the punch still completes.
    #[tokio::test]
    async fn predicted_targets_are_dropped_once_the_peer_is_heard_where_it_said() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        // B predicts two ports on its own IP that nobody holds.
        let spare1 = loopback().await.local_addr().unwrap();
        let spare2 = loopback().await.local_addr().unwrap();
        let (session, token) = ([11u8; 16], [12u8; 32]);
        let spares = [spare1, spare2];
        let (ra, rb) = tokio::join!(
            async {
                punch_with_ports(
                    &a,
                    None,
                    std::slice::from_ref(&b_addr),
                    &spares,
                    &session,
                    &token,
                    None,
                    test_budget(),
                    PunchShape::plain(),
                )
                .await
                .map(|(p, _)| p)
            },
            punch(&b, std::slice::from_ref(&a_addr), &session, &token)
        );
        assert_eq!(
            (ra.map(|p| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_addr))
        );
    }

    #[tokio::test]
    async fn a_probe_with_no_answer_fails() {
        let silent = loopback().await;
        let socket = loopback().await;
        let started = tokio::time::Instant::now();
        let err = probe(&socket, silent.local_addr().unwrap(), ProbeProtocol::Rnsp)
            .await
            .unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::TimedOut);
        assert!(started.elapsed() >= PROBE_WAIT * PROBE_ATTEMPTS);
    }

    #[tokio::test]
    async fn two_sockets_punch_through_to_each_other() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let session = [3u8; 16];
        let token = [4u8; 32];
        let (ra, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&b_addr), &session, &token),
            punch(&b, std::slice::from_ref(&a_addr), &session, &token)
        );
        assert_eq!(
            (ra.map(|p| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_addr))
        );
    }

    /// A probe's latest end, well past any wait of its own.
    fn soon() -> tokio::time::Instant {
        tokio::time::Instant::now() + Duration::from_secs(10)
    }

    /// A line between two sockets, each way at `rate` bytes a second and
    /// `delay` long: what each sends to the address returned reaches the other
    /// from there.
    async fn slow_line(
        a: SocketAddr,
        b: SocketAddr,
        rate: u64,
        delay: Duration,
    ) -> (SocketAddr, AbortOnDrop) {
        let line = std::sync::Arc::new(loopback().await);
        let addr = line.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let now = tokio::time::Instant::now();
            let mut free = [now; 2];
            let mut buf = vec![0u8; 65_535];
            loop {
                let Ok((len, src)) = line.recv_from(&mut buf).await else {
                    return;
                };
                let (way, to) = if src == a { (0, b) } else { (1, a) };
                let takes = Duration::from_micros(len as u64 * 1_000_000 / rate);
                free[way] = free[way].max(tokio::time::Instant::now()) + takes;
                let (at, frame) = (free[way] + delay, buf[..len].to_vec());
                let line = std::sync::Arc::clone(&line);
                tokio::spawn(async move {
                    tokio::time::sleep_until(at).await;
                    let _ = line.send_to(&frame, to).await;
                });
            }
        });
        (addr, AbortOnDrop(task.abort_handle()))
    }

    /// +ciris (leviculum#133): both ends of a slow line probe at once, as they do
    /// after a punch, and both find what it carries. Would catch: a probe that
    /// gives up before an answer can be there, or holds the answers up by its own
    /// frames; the link then moved at 500 and carried a fraction of the line.
    #[tokio::test]
    async fn a_slow_line_is_found_to_carry_full_datagrams() {
        for (rate, delay_ms) in [(25_000, 300), (25_000, 600), (12_500, 300)] {
            let (a, b) = (loopback().await, loopback().await);
            let (line, _task) = slow_line(
                a.local_addr().unwrap(),
                b.local_addr().unwrap(),
                rate,
                Duration::from_millis(delay_ms),
            )
            .await;
            let (mut ea, mut eb) = (Vec::new(), Vec::new());
            let (session, token) = ([5u8; 16], [6u8; 32]);
            let found = tokio::join!(
                probe_path_mtu(&a, line, &session, &token, &mut ea, soon()),
                probe_path_mtu(&b, line, &session, &token, &mut eb, soon())
            );
            assert_eq!(
                found,
                (Some(1400), Some(1400)),
                "{rate} bytes a second, {delay_ms} ms each way"
            );
        }
    }

    /// Two direct interfaces over a path that carries datagrams of at most
    /// `carries` bytes each way, and one of them asking it in quick rounds.
    struct Asked {
        carries: Arc<std::sync::atomic::AtomicUsize>,
        /// How many datagrams over 1,000 bytes came to the path.
        large: Arc<std::sync::atomic::AtomicUsize>,
        found: mpsc::Receiver<Outcome>,
        asking: tokio::task::JoinHandle<()>,
        interfaces: [(InterfaceHandle, AbortOnDrop); 2],
        _path: AbortOnDrop,
    }

    async fn asked(carries: usize, rounds: &'static [Duration]) -> Asked {
        use std::sync::atomic::Ordering::Relaxed;
        let (a, b) = (loopback().await, loopback().await);
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let middle = loopback().await;
        let path = middle.local_addr().unwrap();
        let [limit, large] = [carries, 0].map(|n| Arc::new(std::sync::atomic::AtomicUsize::new(n)));
        let (most, seen) = (Arc::clone(&limit), Arc::clone(&large));
        let carrying = tokio::spawn(async move {
            let mut buf = vec![0u8; 65_535];
            while let Ok((len, src)) = middle.recv_from(&mut buf).await {
                seen.fetch_add(usize::from(len > 1_000), Relaxed);
                if len > most.load(Relaxed) {
                    continue;
                }
                let to = if src == a_addr { b_addr } else { a_addr };
                let _ = middle.send_to(&buf[..len], to).await;
            }
        });
        let (session, token) = ([5u8; 16], [6u8; 32]);
        let (acked_tx, acked) = watch::channel(500);
        let interface = |id, socket: &Arc<UdpSocket>, acked| {
            let (handle, task) = spawn_direct_udp_interface(
                InterfaceId(id),
                Arc::clone(socket),
                path,
                session,
                token,
                Vec::new(),
                DirectUdpTiming::fast(),
                None,
                acked,
                &Guard::quiet(),
            );
            (handle, AbortOnDrop(task))
        };
        let (a, b) = (Arc::new(a), Arc::new(b));
        let interfaces = [
            interface(1, &a, acked_tx),
            interface(2, &b, watch::channel(500).0),
        ];
        let ask = PathAsk {
            socket: a,
            peer: path,
            session,
            token,
            known: 500,
            acked,
            rounds,
            answer: Duration::from_millis(40),
        };
        let (outcomes, found) = mpsc::channel(8);
        Asked {
            carries: limit,
            large,
            found,
            asking: tokio::spawn(ask_path_mtu(ask, 1, outcomes)),
            interfaces,
            _path: AbortOnDrop(carrying.abort_handle()),
        }
    }

    impl Asked {
        /// The next size reported, or `None` once nothing is any more.
        async fn next(&mut self) -> Option<u32> {
            let found = tokio::time::timeout(Duration::from_secs(5), self.found.recv());
            match found.await.expect("in time") {
                Some(Outcome::PathMtu {
                    interface_index: 1,
                    mtu,
                }) => Some(mtu),
                None => None,
                other => panic!("{other:?}"),
            }
        }
    }

    /// +ciris (leviculum#133): a path that lost what the probe sent, or was not
    /// quick enough, is asked again, up to the largest size, and no further.
    #[tokio::test]
    async fn a_direct_interface_asks_its_path_again() {
        const ROUNDS: [Duration; 3] = [
            Duration::from_millis(50),
            Duration::from_millis(300),
            Duration::from_millis(600),
        ];
        let mut path = asked(1_300, &ROUNDS).await;
        assert_eq!(path.next().await, Some(1_280), "the first round");
        path.carries
            .store(1_500, std::sync::atomic::Ordering::Relaxed);
        assert_eq!(path.next().await, Some(1_400), "the second");
        assert_eq!(path.next().await, None, "and that is all");
        let large = path.large.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(large, 3, "one at a time, and none it carries already");
        path.asking.await.unwrap();
    }

    /// An answer that comes when nobody asks any more is as good.
    #[tokio::test]
    async fn an_answer_to_the_probe_that_comes_late_counts() {
        let mut path = asked(1_500, &[]).await;
        let probe = wire::mtu_probe_frame(&[5; 16], &[6; 32], 1_400);
        let probe = crate::interfaces::OutgoingPacket {
            data: probe.into(),
            high_priority: false,
            peer: None,
            ph: None,
        };
        path.interfaces[0].0.outgoing.send(probe).await.unwrap();
        assert_eq!(path.next().await, Some(1_400));
    }

    /// Would catch: an MTU raised on a path that drops the size, or a path
    /// asked for as long as it lasts.
    #[tokio::test]
    async fn a_path_that_drops_large_datagrams_is_left_alone_in_the_end() {
        const ROUNDS: [Duration; 2] = [Duration::from_millis(50), Duration::from_millis(250)];
        let mut path = asked(1_000, &ROUNDS).await;
        tokio::time::sleep(Duration::from_millis(900)).await;
        let large = path.large.load(std::sync::atomic::Ordering::Relaxed);
        assert_eq!(large, 6, "three sizes, twice");
        assert!(path.found.try_recv().is_err());
        assert!(!path.asking.is_finished(), "an answer may be on its way");
        // The interface goes, and what asked its path with it.
        let [a, _b] = path.interfaces;
        drop(a);
        tokio::time::timeout(Duration::from_secs(5), path.asking)
            .await
            .expect("ends with the interface")
            .unwrap();
    }

    /// Would catch: a probe that runs past the punch's window, on which every
    /// wait of the peer rests.
    #[test]
    fn a_probe_never_outlasts_the_window_it_was_left() {
        let start = tokio::time::Instant::now();
        let ms = |n| start + Duration::from_millis(n);
        let end = |ack, largest, until| mtu_probe_end(start, ack, largest, ms(until));
        assert_eq!(end(None, false, 60_000), start + MTU_PROBE_LONGEST);
        assert_eq!(end(None, false, 2_000), ms(2_000), "nothing came back");
        assert_eq!(end(None, false, 0), ms(600), "what the punch always leaves");
        assert_eq!(end(Some(ms(5)), true, 60_000), ms(600), "a fast path");
        assert_eq!(end(Some(ms(900)), true, 60_000), ms(1_100));
        assert_eq!(end(Some(ms(900)), false, 60_000), ms(1_800));
        assert_eq!(end(Some(ms(900)), false, 1_000), ms(1_000));
    }

    /// +ciris (leviculum#104): a peer that answers probes as a direct
    /// interface does, behind a path that drops every datagram over
    /// `path_mtu` bytes on the way to it.
    async fn probe_through(path_mtu: usize) -> Option<u32> {
        let a = loopback().await;
        let b = std::sync::Arc::new(loopback().await);
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let session = [5u8; 16];
        let token = [6u8; 32];
        let peer = std::sync::Arc::clone(&b);
        let answering = tokio::spawn(async move {
            let mut buf = vec![0u8; 65_535];
            loop {
                let Ok((len, src)) = peer.recv_from(&mut buf).await else {
                    return;
                };
                if len > path_mtu {
                    continue; // the path drops it
                }
                answer_mtu_probe(&peer, &buf[..len], src, &session, &token).await;
            }
        });
        let mut early = Vec::new();
        let found = probe_path_mtu(&a, b_addr, &session, &token, &mut early, soon()).await;
        answering.abort();
        let _ = a_addr;
        found
    }

    /// +ciris (leviculum#104): the interface signals the largest probe step
    /// the path carries, never more: a path that drops datagrams over N
    /// bytes gets the largest step at or under N, and one that carries
    /// neither step gets no MTU (base 500).
    #[tokio::test]
    async fn the_path_mtu_is_the_largest_step_acked() {
        assert_eq!(probe_through(65_535).await, Some(1400));
        assert_eq!(probe_through(1400).await, Some(1400));
        assert_eq!(probe_through(1399).await, Some(1280));
        assert_eq!(probe_through(1300).await, Some(1280));
        // +ciris (leviculum#107): an IPv6 path of exactly 1280 carries 1232.
        assert_eq!(probe_through(1279).await, Some(1232));
        assert_eq!(probe_through(1232).await, Some(1232));
        assert_eq!(probe_through(1231).await, None);
        assert_eq!(probe_through(100).await, None);
    }

    /// +ciris: two peers behind one NAT that does not hairpin. Each side's
    /// punch to the other's PUBLIC address goes nowhere (here: a closed
    /// port), and the path comes up over the host candidate punched beside
    /// it.
    #[tokio::test]
    async fn behind_one_nat_the_punch_goes_through_the_host_candidate() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        // Addresses nothing answers on: the shared public IP the router will
        // not route back inside.
        let dead = |s: UdpSocket| s.local_addr().unwrap();
        let (a_public, b_public) = (dead(loopback().await), dead(loopback().await));
        let session = [3u8; 16];
        let token = [4u8; 32];
        let (to_b, to_a) = ([b_public, b_addr], [a_public, a_addr]);
        let (ra, rb) = tokio::join!(
            punch(&a, &to_b, &session, &token),
            punch(&b, &to_a, &session, &token)
        );
        assert_eq!(
            (ra.map(|p| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_addr)),
            "each side's path is the other's host candidate"
        );
    }

    #[tokio::test]
    async fn datagrams_the_peer_sends_during_the_punch_are_kept() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let session = [3u8; 16];
        let token = [4u8; 32];
        // A has finished and moved its link already: an ordinary datagram
        // reaches B before B's punch completes.
        a.send_to(b"a reticulum packet", b_addr).await.unwrap();
        let (ra, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&b_addr), &session, &token),
            punch(&b, std::slice::from_ref(&a_addr), &session, &token)
        );
        assert!(ra.is_some());
        let rb = rb.expect("B punches through");
        assert_eq!(rb.early, vec![b"a reticulum packet".to_vec()]);
    }

    #[tokio::test]
    async fn early_datagrams_are_bounded_by_size() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let session = [3u8; 16];
        let token = [4u8; 32];
        // An oversized datagram is not kept; a normal one after it is.
        a.send_to(&vec![1u8; EARLY_DATAGRAM_MAX + 1], b_addr)
            .await
            .unwrap();
        a.send_to(b"small", b_addr).await.unwrap();
        let (_, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&b_addr), &session, &token),
            punch(&b, std::slice::from_ref(&a_addr), &session, &token)
        );
        assert_eq!(rb.expect("punched").early, vec![b"small".to_vec()]);
    }

    #[tokio::test(start_paused = true)]
    async fn a_punch_with_the_wrong_token_never_completes() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let session = [3u8; 16];
        let (ra, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&b_addr), &session, &[4u8; 32]),
            punch(&b, std::slice::from_ref(&a_addr), &session, &[5u8; 32])
        );
        assert!(ra.is_none() && rb.is_none());
    }

    /// +ciris: an ack only counts from an address this end punched. A
    /// valid ack from anywhere else (here a third socket that knows the
    /// token, standing in for an ack that came back over another route)
    /// never completes the punch: it proves nothing about the pair this end
    /// would send on.
    #[tokio::test]
    async fn an_ack_from_an_address_never_punched_does_not_complete() {
        let a = loopback().await;
        let elsewhere = loopback().await;
        let dead = loopback().await.local_addr().unwrap();
        let a_addr = a.local_addr().unwrap();
        let (session, token) = ([3u8; 16], [4u8; 32]);
        let spam = async {
            for seq in 0..40 {
                let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                let _ = elsewhere.send_to(&ack, a_addr).await;
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        };
        let (result, ()) = tokio::join!(
            tokio::time::timeout(
                Duration::from_millis(1_000),
                punch(&a, std::slice::from_ref(&dead), &session, &token)
            ),
            spam
        );
        assert!(result.is_err(), "still punching: {result:?}");
    }

    /// +ciris: a peer seen at an address it never advertised (a NAT that
    /// did not keep the port) is punched there too, and the path comes up
    /// on that address for both ends.
    #[tokio::test]
    async fn a_peer_heard_from_an_unadvertised_address_is_punched_there() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        // A was told a wrong address for B; B knows A's.
        let wrong = loopback().await.local_addr().unwrap();
        let (session, token) = ([3u8; 16], [4u8; 32]);
        // B finishes first (A acks its punches at once) and then acks late
        // punches, as its direct interface does.
        let b_side = async {
            let result = punch(&b, std::slice::from_ref(&a_addr), &session, &token).await;
            let mut buf = [0u8; 256];
            let until = tokio::time::Instant::now() + Duration::from_secs(3);
            while let Ok(Ok((len, src))) =
                tokio::time::timeout_at(until, b.recv_from(&mut buf)).await
            {
                if let Some((PunchKind::Punch, seq)) =
                    wire::parse_punch_frame(&buf[..len], &session, &token)
                {
                    let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                    let _ = b.send_to(&ack, src).await;
                }
            }
            result
        };
        let (ra, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&wrong), &session, &token),
            b_side
        );
        assert_eq!(
            (ra.map(|p| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_addr))
        );
    }

    /// +ciris: a dual-stack session socket punches an IPv4-only peer, and
    /// reports the path as plain IPv4.
    #[tokio::test]
    async fn a_dual_stack_socket_punches_an_ipv4_peer() {
        let Ok(std_socket) = bind_session_socket("127.0.0.1:1".parse().unwrap()) else {
            return;
        };
        let a = UdpSocket::from_std(std_socket).unwrap();
        let a_port = a.local_addr().unwrap().port();
        let a_v4: SocketAddr = format!("127.0.0.1:{a_port}").parse().unwrap();
        let b = loopback().await;
        let b_addr = b.local_addr().unwrap();
        let (session, token) = ([3u8; 16], [4u8; 32]);
        let (ra, rb) = tokio::join!(
            punch(&a, std::slice::from_ref(&b_addr), &session, &token),
            punch(&b, std::slice::from_ref(&a_v4), &session, &token)
        );
        assert_eq!(
            (ra.map(|p| p.peer), rb.map(|p| p.peer)),
            (Some(b_addr), Some(a_v4))
        );
    }

    #[tokio::test]
    async fn a_new_direct_interface_announces_again_while_it_lives() {
        let (tx, _rx) = mpsc::channel(4);
        let facilitators = Facilitators::new(&DirectLinkSettings::default());
        let mut rt = DirectLinkRuntime::new(tx, facilitators, Guard::quiet());
        let live = InterfaceId(41);
        let gone = InterfaceId(42);
        for id in [live, gone] {
            rt.registering.insert(id, [id.0 as u8; 16]);
            rt.interfaces
                .insert(id.0, tokio::spawn(async {}).abort_handle());
            assert!(rt.registered(id).is_some());
        }
        rt.interface_gone(gone);
        let now = std::time::Instant::now();
        assert!(rt.take_due_reannounces(now).is_empty(), "not yet due");
        assert_eq!(
            rt.take_due_reannounces(now + Duration::from_millis(1_500)),
            vec![live.0],
            "the first repeat, for the live interface only"
        );
        assert_eq!(
            rt.take_due_reannounces(now + Duration::from_secs(5)),
            vec![live.0]
        );
        assert!(rt
            .take_due_reannounces(now + Duration::from_secs(60))
            .is_empty());
    }

    fn reticulum(keys: &[(&str, &str)]) -> crate::config::ReticulumConfig {
        let mut ini = String::from("[reticulum]\n");
        for (k, v) in keys {
            ini.push_str(&format!("  {k} = {v}\n"));
        }
        crate::ini_config::parse_ini(&ini).unwrap().reticulum
    }

    #[test]
    fn settings_default_to_off_and_parse_every_key() {
        let off = DirectLinkSettings::from_config(&reticulum(&[])).unwrap();
        assert_eq!(off, DirectLinkSettings::default());
        assert!(!off.active());

        let on = DirectLinkSettings::from_config(&reticulum(&[
            ("probe_port", "4343"),
            ("probe_addr", "rns.example.org:4343"),
            ("probe_protocol", "stun"),
            ("direct_connect_policy", "identified_only"),
            ("probe_addr2", "rns2.example.org:4343"),
            ("probe_protocol2", "rnsp"),
            (
                "probe_observers",
                "obs1.example.org:4343, obs2.example.org:4343",
            ),
            ("probe_observers_protocol", "stun"),
            ("probe_alt_ip", "192.0.2.10"),
        ]))
        .unwrap();
        assert_eq!(
            on,
            DirectLinkSettings {
                policy: DirectLinkPolicy::IdentifiedOnly,
                facilitator: Some("rns.example.org:4343".into()),
                protocol: ProbeProtocol::Stun,
                facilitator_port: Some(4343),
                facilitator2: Some("rns2.example.org:4343".into()),
                protocol2: ProbeProtocol::Rnsp,
                facilitators: Vec::new(),
                confirm_address: false,
                facilitator_second_port: false,
                observers: vec![
                    "obs1.example.org:4343".into(),
                    "obs2.example.org:4343".into()
                ],
                observers_protocol: ProbeProtocol::Stun,
                facilitator_alt_ip: Some("192.0.2.10".parse().unwrap()),
                punch_port_mapping: false,
            }
        );
        assert!(on.active());
        for (key, bad) in [
            ("probe_alt_ip", "rns.example.org"),
            ("probe_observers_protocol", "ice"),
        ] {
            assert!(
                DirectLinkSettings::from_config(&reticulum(&[(key, bad)])).is_err(),
                "{key}"
            );
        }
    }

    #[test]
    fn a_malformed_probe_port_is_a_config_error() {
        for bad in ["434x", "70000"] {
            let err =
                DirectLinkSettings::from_config(&reticulum(&[("probe_port", bad)])).unwrap_err();
            assert!(matches!(err, Error::Config(_)), "{bad}: {err:?}");
        }
    }

    #[test]
    fn a_misspelt_policy_is_a_config_error() {
        let err =
            DirectLinkSettings::from_config(&reticulum(&[("direct_connect_policy", "accept-all")]))
                .unwrap_err();
        assert!(matches!(err, Error::Config(_)));
        assert!(DirectLinkSettings::from_config(&reticulum(&[("probe_protocol", "ice")])).is_err());
    }

    /// +ciris (leviculum#107): the probe sends with DF set whatever the
    /// cached path MTU says, and gives the socket its own setting back.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn the_probe_sets_dont_fragment_and_puts_it_back() {
        let dual = bind_session_socket("127.0.0.1:9".parse().unwrap())
            .and_then(UdpSocket::from_std)
            .unwrap();
        let before = pmtu::current(&dual);
        let previous = pmtu::dont_fragment(&dual);
        assert_eq!(pmtu::current(&dual).0, Some(libc::IP_PMTUDISC_PROBE));
        if dual.local_addr().unwrap().is_ipv6() {
            assert_eq!(pmtu::current(&dual).1, Some(libc::IPV6_PMTUDISC_PROBE));
        }
        pmtu::restore(&dual, previous);
        assert_eq!(pmtu::current(&dual), before);
        // And around a whole probe, answered or not.
        assert_eq!(probe_through(1300).await, Some(1280));
        let mut early = Vec::new();
        let nobody = loopback().await.local_addr().unwrap();
        assert_eq!(
            probe_path_mtu(&dual, nobody, &[7; 16], &[8; 32], &mut early, soon()).await,
            None
        );
        assert_eq!(pmtu::current(&dual), before);
    }

    /// A facilitator that reports every probe as coming from one public IP
    /// at a scripted series of ports (a random-allocating NAT), and answers
    /// nothing until `answer_after` has passed.
    async fn random_nat_facilitator(answer_after: Duration) -> (SocketAddr, AbortOnDrop) {
        let fac = loopback().await;
        let addr = fac.local_addr().unwrap();
        let start = tokio::time::Instant::now();
        let task = tokio::spawn(async move {
            let ports = [20_000u16, 41_000, 9_000, 52_000, 13_000];
            let mut n = 0usize;
            let mut buf = [0u8; 576];
            loop {
                let Ok((len, src)) = fac.recv_from(&mut buf).await else {
                    continue;
                };
                let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) else {
                    continue;
                };
                if start.elapsed() < answer_after {
                    continue;
                }
                let seen = SocketAddr::from(([198, 51, 100, 9], ports[n % ports.len()]));
                n += 1;
                let _ = fac.send_to(&wire::rnsp_response(&nonce, &seen), src).await;
            }
        });
        (addr, AbortOnDrop(task.abort_handle()))
    }

    /// Run one probe through the runtime: `(birthday, evidence)` it reports.
    async fn probe_outcome(
        server: SocketAddr,
        observer2: Option<SocketAddr>,
        session: SessionId,
    ) -> (bool, EdmEvidence, NatClass, bool) {
        let (tx, mut rx) = mpsc::channel(4);
        let facilitators = Facilitators::new(&DirectLinkSettings::default());
        facilitators.set_resolved(
            observer2
                .iter()
                .map(|o| (*o, ProbeProtocol::Rnsp))
                .collect(),
        );
        let mut rt = DirectLinkRuntime::new(tx, facilitators, Guard::quiet());
        rt.run(DirectLinkJob::Probe {
            session,
            server,
            protocol: ProbeProtocol::Rnsp,
        });
        match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
            Ok(Some(Outcome::Probed {
                public: Some(_),
                birthday,
                evidence,
                class,
                second_answered,
                ..
            })) => (birthday, evidence, class, second_answered),
            other => panic!("no probe outcome: {other:?}"),
        }
    }

    /// +ciris: a stand-in answers for a silent facilitator, and gap 5's
    /// filtering test then says nothing: the session socket had sent to the
    /// stand-in too. Would catch a class read from a socket that asked
    /// elsewhere, and a probe that gives up on the first one's silence.
    #[tokio::test]
    async fn a_stand_in_answers_and_voids_the_filtering_test() {
        let silent = loopback().await;
        let (stand_in, _f) = random_nat_facilitator(Duration::ZERO).await;
        let socket = loopback().await;
        let now = tokio::time::Instant::now();
        let servers = [
            (silent.local_addr().unwrap(), ProbeProtocol::Rnsp),
            (stand_in, ProbeProtocol::Rnsp),
        ];
        let (found, seen, late) = probe_session(
            &socket,
            &servers,
            now + DISCOVERY_EXTRAS_UNTIL,
            now + DISCOVERY_DEADLINE,
        )
        .await;
        let (_, which, _) = found.expect("the stand-in answered");
        assert_eq!(which, 1);
        assert!(!late, "a second of silence, not three attempts");
        assert_eq!(seen, FilterSeen::default());
        assert_eq!(classify_filtering(seen), NatFiltering::Unknown);
        drop(silent);
    }

    /// +ciris (GAP 2): a second observer that is configured but never
    /// answers leaves the node on its own evidence, exactly as with none
    /// configured: its random allocation steps still give the fallback
    /// birthday ("b"). Until this fix a resolved-but-silent observer ended
    /// the fallback (2cf992a8a, N1d) and the node got no spray at all.
    #[tokio::test]
    async fn a_silent_second_observer_keeps_the_fallback_spray() {
        // One facilitator each, so the two probes' mappings never interleave.
        let (server_a, _fa) = random_nat_facilitator(Duration::ZERO).await;
        let (server_b, _fb) = random_nat_facilitator(Duration::ZERO).await;
        let silent = loopback().await;
        let silent_addr = silent.local_addr().unwrap();
        let (with_silent, without) = tokio::join!(
            probe_outcome(server_a, Some(silent_addr), [61u8; 16]),
            probe_outcome(server_b, None, [62u8; 16]),
        );
        assert_eq!(
            without,
            (
                true,
                EdmEvidence::FallbackSilenceRandom,
                NatClass::Unknown,
                false
            )
        );
        assert_eq!(with_silent, without, "a silent observer changes nothing");
        drop(silent);
    }

    /// +ciris (GAP 2, gap 5): a late probe (the main probe took past
    /// DISCOVERY_EXTRAS_UNTIL) skips the second observer, so with an
    /// observer configured it ends exactly where it ends with none. Since
    /// gap 5 it still measures its allocation steps inside
    /// DISCOVERY_DEADLINE, so a random NAT keeps its fallback spray: before,
    /// a slow probe (a lost attempt on a cellular uplink) had none at all.
    #[tokio::test]
    async fn a_late_probe_ends_as_if_no_observer_were_configured() {
        let late = DISCOVERY_EXTRAS_UNTIL + Duration::from_millis(300);
        let (server_a, _fa) = random_nat_facilitator(late).await;
        let (server_b, _fb) = random_nat_facilitator(late).await;
        let silent = loopback().await;
        let silent_addr = silent.local_addr().unwrap();
        let (with_observer, without) = tokio::join!(
            probe_outcome(server_a, Some(silent_addr), [63u8; 16]),
            probe_outcome(server_b, None, [64u8; 16]),
        );
        assert_eq!(with_observer, without);
        assert_eq!(
            without,
            (
                true,
                EdmEvidence::FallbackSilenceRandom,
                NatClass::Unknown,
                false
            ),
            "late: the steps are measured, and they look random"
        );
        drop(silent);
    }

    /// +ciris (gap 5): a discovery never runs past DISCOVERY_DEADLINE, the
    /// main probe's own worst case, however late its answer came.
    #[tokio::test]
    async fn a_late_probe_keeps_the_discovery_deadline() {
        // Attempts go out at 0, 2 and 4 s; only the third is answered.
        let (server, _f) = random_nat_facilitator(Duration::from_millis(3_500)).await;
        let started = tokio::time::Instant::now();
        let (birthday, evidence, _, _) = probe_outcome(server, None, [65u8; 16]).await;
        assert!(started.elapsed() <= DISCOVERY_DEADLINE + Duration::from_millis(200));
        // Answered past 4 s: what is left before the deadline still covers
        // the allocation probes.
        assert!(birthday);
        assert_eq!(evidence, EdmEvidence::FallbackSilenceRandom);
    }

    /// A second loopback address, standing in for a facilitator's or an
    /// observer's other IP; `None` where the host has none (not Linux).
    async fn second_loopback() -> Option<UdpSocket> {
        UdpSocket::bind((std::net::Ipv4Addr::new(127, 0, 0, 2), 0))
            .await
            .ok()
    }

    /// An observer that reports every probe as coming from `seen`: the
    /// mapping a NAT gave the session socket toward this observer.
    async fn scripted_observer(socket: UdpSocket, seen: SocketAddr) -> AbortOnDrop {
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 576];
            loop {
                let Ok((len, src)) = socket.recv_from(&mut buf).await else {
                    continue;
                };
                if let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) {
                    let _ = socket
                        .send_to(&wire::rnsp_response(&nonce, &seen), src)
                        .await;
                }
            }
        });
        AbortOnDrop(task.abort_handle())
    }

    /// +ciris (gap 5): pure classification. An equal mapping from the
    /// facilitator's own IP rules out only a port-dependent mapping, so it
    /// keeps the own-evidence fallback; from another IP it is a verdict; a
    /// moved mapping is endpoint-dependent from either, and one on another
    /// IP is pooling.
    #[test]
    fn only_an_observer_at_another_ip_ends_the_fallback_on_an_equal_mapping() {
        let server: SocketAddr = "203.0.113.1:4343".parse().unwrap();
        let dial1: SocketAddr = "203.0.113.1:4344".parse().unwrap();
        let other: SocketAddr = "203.0.113.77:4343".parse().unwrap();
        let other_v6: SocketAddr = "[2001:db8::77]:4343".parse().unwrap();
        let host: SocketAddr = "192.0.2.200:50000".parse().unwrap();
        let m = |p: u16| SocketAddr::from(([198, 51, 100, 9], p));
        let pooled = SocketAddr::from(([198, 51, 100, 10], 40000));
        let c = |answers: &[(SocketAddr, Option<SocketAddr>)]| {
            classify_observed(server, Some(m(40000)), answers, &[host])
        };
        let same_ip = c(&[(dial1, Some(m(40000)))]);
        assert_eq!(
            (same_ip.class, same_ip.distinct_ip, same_ip.answered),
            (NatClass::EndpointIndependent, false, true)
        );
        let distinct = c(&[(dial1, Some(m(40000))), (other, Some(m(40000)))]);
        assert_eq!(
            (distinct.class, distinct.distinct_ip),
            (NatClass::EndpointIndependent, true)
        );
        let adm = c(&[(dial1, Some(m(40000))), (other, Some(m(40007)))]);
        assert_eq!(
            (adm.class, adm.distinct_ip, adm.pooled),
            (NatClass::EndpointDependent, true, false)
        );
        let pdm = c(&[(dial1, Some(m(40001)))]);
        assert_eq!(pdm.class, NatClass::EndpointDependent);
        let pool = c(&[(other, Some(pooled))]);
        assert_eq!(
            (pool.class, pool.pooled),
            (NatClass::EndpointDependent, true)
        );
        // Another family, or no answer, is no observer at all.
        let none = c(&[(other_v6, Some(m(40000))), (other, None)]);
        assert_eq!(
            (none.class, none.answered, none.distinct_ip),
            (NatClass::Unknown, false, false)
        );
        let no_nat = classify_observed(server, Some(host), &[(other, Some(host))], &[host]);
        assert_eq!(no_nat.class, NatClass::NoNat);

        // What each verdict lets the node do with random steps of its own.
        let random = steps(40000, 41000, 9000);
        assert_eq!(
            decide_classified(same_ip, Some(random)),
            (Vec::new(), true, EdmEvidence::FallbackSilenceRandom),
            "dial + 1 saw no move: an address-dependent NAT keeps its fallback"
        );
        assert_eq!(
            decide_classified(distinct, Some(random)),
            (Vec::new(), false, EdmEvidence::None)
        );
        assert_eq!(
            decide_classified(adm, Some(random)),
            (Vec::new(), true, EdmEvidence::TwoObserver)
        );
    }

    /// +ciris (gap 5): the filtering class from what got in. Refusal counts
    /// only for a test that ran to its end, after a confirmation.
    #[test]
    fn the_filtering_class_follows_what_got_in() {
        let all = Some(wire::RNSP_CHANGE_ALL);
        let port_only = Some(wire::RNSP_CHANGE_PORT);
        let f = |sent, other_port, other_ip, complete| {
            classify_filtering(FilterSeen {
                sent,
                other_port,
                other_ip,
                complete,
            })
        };
        assert_eq!(f(all, true, true, true), NatFiltering::EndpointIndependent);
        assert_eq!(f(all, true, false, true), NatFiltering::AddressDependent);
        assert_eq!(
            f(all, true, false, false),
            NatFiltering::AtMostAddressDependent,
            "cut short: the other IP's answer may still have been on its way"
        );
        assert_eq!(
            f(port_only, true, false, true),
            NatFiltering::AtMostAddressDependent
        );
        assert_eq!(
            f(all, false, false, true),
            NatFiltering::AddressAndPortDependent
        );
        assert_eq!(f(all, false, false, false), NatFiltering::Unknown);
        assert_eq!(
            f(None, true, true, true),
            NatFiltering::Unknown,
            "no confirmation"
        );
        assert_eq!(
            f(Some(wire::RNSP_CHANGE_IP), false, false, true),
            NatFiltering::Unknown
        );
    }

    /// +ciris (gap 5): the real facilitator against a socket with no NAT in
    /// front: every changed answer gets in. With a second IP that is
    /// endpoint-independent filtering; with none, the most the test can say
    /// is "at most address-dependent".
    #[tokio::test]
    async fn the_facilitator_answers_a_change_request_from_another_port_and_ip() {
        let Some(other_ip) = second_loopback().await else {
            return;
        };
        for alt in [true, false] {
            let facilitator = loopback().await;
            let server = facilitator.local_addr().unwrap();
            let task = serve_facilitator_with(
                facilitator,
                alt.then(|| {
                    let s = std::net::UdpSocket::bind((std::net::Ipv4Addr::new(127, 0, 0, 2), 0))
                        .unwrap();
                    s.set_nonblocking(true).unwrap();
                    UdpSocket::from_std(s).unwrap()
                }),
                Guard::quiet(),
            );
            let socket = loopback().await;
            let now = tokio::time::Instant::now();
            let (found, seen, late) = probe_session(
                &socket,
                &[(server, ProbeProtocol::Rnsp)],
                now + DISCOVERY_EXTRAS_UNTIL,
                now + DISCOVERY_DEADLINE,
            )
            .await;
            task.abort();
            assert!(found.is_some() && !late);
            let expected = if alt {
                NatFiltering::EndpointIndependent
            } else {
                NatFiltering::AtMostAddressDependent
            };
            assert_eq!(classify_filtering(seen), expected, "alt ip {alt}: {seen:?}");
            // STUN probes run no filtering test.
            let (found, seen, _) = probe_session(
                &socket,
                &[("127.0.0.1:9".parse().unwrap(), ProbeProtocol::Stun)],
                now,
                now + Duration::from_millis(10),
            )
            .await;
            assert!(found.is_none());
            assert_eq!(seen, FilterSeen::default());
        }
        drop(other_ip);
    }

    /// +ciris: a host may have several addresses. Who asks one waits for the answer
    /// from there, and so does the router in between.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn a_facilitator_answers_from_the_address_that_was_asked() {
        let second = std::net::Ipv4Addr::new(127, 0, 0, 2);
        for alt in [None, Some(second)] {
            let facilitator = UdpSocket::bind("0.0.0.0:0").await.unwrap();
            let server = SocketAddr::from((second, facilitator.local_addr().unwrap().port()));
            let other_ip = match alt {
                Some(ip) => Some(UdpSocket::bind((ip, 0)).await.unwrap()),
                None => None,
            };
            let _task = AbortOnDrop(serve_facilitator_with(
                facilitator,
                other_ip,
                Guard::quiet(),
            ));
            let socket = loopback().await;
            let own = socket.local_addr().unwrap();
            for protocol in [ProbeProtocol::Rnsp, ProbeProtocol::Stun] {
                let answer = probe(&socket, server, protocol).await;
                assert_eq!(answer.unwrap(), own, "{protocol:?}");
            }
            // The answer from another port comes from there too. One from the address
            // that was asked is none from another address.
            let now = tokio::time::Instant::now();
            let (found, seen, late) = probe_session(
                &socket,
                &[(server, ProbeProtocol::Rnsp)],
                now + DISCOVERY_EXTRAS_UNTIL,
                now + DISCOVERY_DEADLINE,
            )
            .await;
            assert!(found.is_some() && !late);
            let expected = FilterSeen {
                sent: Some(wire::RNSP_CHANGE_PORT),
                other_port: true,
                other_ip: false,
                complete: true,
            };
            assert_eq!(seen, expected, "{alt:?}");
        }
    }

    /// A facilitator standing in for the facilitator plus the prober's NAT
    /// filter: it answers plain probes and change requests, confirms both
    /// changed answers, and sends only those `filter` would let in.
    async fn filtered_facilitator(filter: NatFiltering) -> Option<(SocketAddr, AbortOnDrop)> {
        let other_ip = second_loopback().await?;
        let fac = loopback().await;
        let other_port = loopback().await;
        let addr = fac.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut buf = [0u8; 576];
            loop {
                let Ok((len, src)) = fac.recv_from(&mut buf).await else {
                    continue;
                };
                if let Some(nonce) = wire::parse_rnsp_request(&buf[..len]) {
                    let _ = fac.send_to(&wire::rnsp_response(&nonce, &src), src).await;
                } else if let Some((nonce, _)) = wire::parse_rnsp_change_request(&buf[..len]) {
                    let (port_in, ip_in) = match filter {
                        NatFiltering::EndpointIndependent => (true, true),
                        NatFiltering::AddressDependent => (true, false),
                        _ => (false, false),
                    };
                    let port = wire::rnsp_change_response(&nonce, &src, wire::RNSP_CHANGE_PORT);
                    let ip = wire::rnsp_change_response(&nonce, &src, wire::RNSP_CHANGE_IP);
                    if port_in {
                        let _ = other_port.send_to(&port, src).await;
                    }
                    if ip_in {
                        let _ = other_ip.send_to(&ip, src).await;
                    }
                    let confirm = wire::rnsp_change_response(
                        &nonce,
                        &src,
                        wire::RNSP_CHANGE_CONFIRM | wire::RNSP_CHANGE_ALL,
                    );
                    let _ = fac.send_to(&confirm, src).await;
                }
            }
        });
        Some((addr, AbortOnDrop(task.abort_handle())))
    }

    /// +ciris (gap 5): each filtering class reads as itself, and a strict
    /// filter costs the discovery only its bounded wait.
    #[tokio::test]
    async fn the_filtering_test_tells_the_three_classes_apart() {
        for filter in [
            NatFiltering::EndpointIndependent,
            NatFiltering::AddressDependent,
            NatFiltering::AddressAndPortDependent,
        ] {
            let Some((server, _f)) = filtered_facilitator(filter).await else {
                return;
            };
            let socket = loopback().await;
            let now = tokio::time::Instant::now();
            let (found, seen, _) = probe_session(
                &socket,
                &[(server, ProbeProtocol::Rnsp)],
                now + DISCOVERY_EXTRAS_UNTIL,
                now + DISCOVERY_DEADLINE,
            )
            .await;
            assert!(found.is_some());
            assert_eq!(classify_filtering(seen), filter, "{seen:?}");
            assert!(now.elapsed() < Duration::from_millis(1_500));
        }
    }

    /// +ciris (gap 5): a late probe keeps what already arrived but never
    /// reads a missing changed answer as a refusal.
    #[tokio::test]
    async fn a_late_probe_never_reads_strict_filtering() {
        let Some((server, _f)) = filtered_facilitator(NatFiltering::AddressAndPortDependent).await
        else {
            return;
        };
        let socket = loopback().await;
        let now = tokio::time::Instant::now();
        let (found, seen, late) = probe_session(
            &socket,
            &[(server, ProbeProtocol::Rnsp)],
            now, // every answer is past it: late
            now + DISCOVERY_DEADLINE,
        )
        .await;
        assert!(found.is_some() && late);
        assert_eq!(classify_filtering(seen), NatFiltering::Unknown);
    }

    /// +ciris (gap 5): the address-dependent NAT the dial + 1 observer
    /// cannot see. The facilitator and its second port see one mapping;
    /// an observer at another IP sees the next. With dial + 1 alone the node
    /// now keeps its own-evidence fallback (it was classified EIM and got no
    /// spray); with the other IP's observer it is endpoint-dependent on two
    /// observers' evidence, and reports so.
    #[tokio::test]
    async fn an_observer_at_another_ip_sees_the_address_dependent_mapping() {
        let Some(other) = second_loopback().await else {
            return;
        };
        let other_addr = other.local_addr().unwrap();
        let seen_first = SocketAddr::from(([198, 51, 100, 9], 20_000));
        let dial1 = loopback().await;
        let dial1_addr = dial1.local_addr().unwrap();
        let _dial1 = scripted_observer(dial1, seen_first).await;
        let _other = scripted_observer(other, SocketAddr::from(([198, 51, 100, 9], 20_001))).await;

        let run = |extra: Option<SocketAddr>, session: SessionId| async move {
            let (server, _f) = random_nat_facilitator(Duration::ZERO).await;
            let (tx, mut rx) = mpsc::channel(4);
            let mut rt = DirectLinkRuntime::new(
                tx,
                Facilitators::new(&DirectLinkSettings::default()),
                Guard::quiet(),
            );
            rt.facilitators
                .set_resolved(vec![(dial1_addr, ProbeProtocol::Rnsp)]);
            if let Some(o) = extra {
                *rt.observers.lock().unwrap() = vec![Some((o, ProbeProtocol::Rnsp))];
            }
            rt.run(DirectLinkJob::Probe {
                session,
                server,
                protocol: ProbeProtocol::Rnsp,
            });
            match tokio::time::timeout(Duration::from_secs(15), rx.recv()).await {
                Ok(Some(Outcome::Probed {
                    public: Some(_),
                    birthday,
                    evidence,
                    class,
                    distinct_ip,
                    pooled,
                    ..
                })) => (birthday, evidence, class, distinct_ip, pooled),
                other => panic!("no probe outcome: {other:?}"),
            }
        };
        let (dial1_only, with_other) =
            tokio::join!(run(None, [66u8; 16]), run(Some(other_addr), [67u8; 16]));
        assert_eq!(
            dial1_only,
            (
                true,
                EdmEvidence::FallbackSilenceRandom,
                NatClass::EndpointIndependent,
                false,
                false
            )
        );
        assert_eq!(
            with_other,
            (
                true,
                EdmEvidence::TwoObserver,
                NatClass::EndpointDependent,
                true,
                false
            )
        );
    }

    /// +ciris (gap 5): at most MAX_OBSERVERS are probed beside the facilitator
    /// that answered, each once, this node's own facilitators first.
    #[tokio::test]
    async fn the_observers_are_capped_and_deduplicated() {
        let (tx, _rx) = mpsc::channel(4);
        let rt = DirectLinkRuntime::new(
            tx,
            Facilitators::new(&DirectLinkSettings::default()),
            Guard::quiet(),
        );
        let a: SocketAddr = "192.0.2.1:4343".parse().unwrap();
        rt.facilitators.set_resolved(vec![(a, ProbeProtocol::Rnsp)]);
        *rt.observers.lock().unwrap() = (0..6u8)
            .map(|i| {
                Some((
                    SocketAddr::from(([192, 0, 2, i], 4343)),
                    ProbeProtocol::Rnsp,
                ))
            })
            .chain([None])
            .collect();
        let got = rt.observers_cached();
        assert_eq!(got.len(), MAX_OBSERVERS + 1, "one of them is the answerer");
        assert_eq!(got[0].0, a);
        assert_eq!(got.iter().filter(|(o, _)| *o == a).count(), 1);
        // As a session takes them, whichever facilitator answered.
        let beside = got
            .iter()
            .filter(|(o, _)| second_observer_usable(a, *o))
            .take(MAX_OBSERVERS)
            .count();
        assert_eq!(beside, MAX_OBSERVERS);
    }

    // +ciris (gap 1): connection reversal on loopback.

    fn listening(hold_ms: u64) -> PunchShape {
        PunchShape {
            window: PUNCH_WINDOW,
            nomination: None,
            listen_hold: Duration::from_millis(hold_ms),
            head_start: HeadStart::NONE,
        }
    }

    /// The switch on a running node: off drops the mapper and every mapping it
    /// held, on brings one back, and the gauge follows. No router is asked: no
    /// session runs.
    #[cfg(feature = "port-mapping")]
    #[tokio::test]
    async fn the_punch_mapping_switch_holds_at_once_both_ways() {
        let (tx, _rx) = mpsc::channel(4);
        let mut rt = DirectLinkRuntime::new(
            tx,
            Facilitators::new(&DirectLinkSettings::default()),
            Guard::quiet(),
        );
        let gauge = |rt: &DirectLinkRuntime| rt.port_map_counters.snapshot().enabled;
        rt.set_port_mapping(false, &[7; 16]);
        assert!(rt.port_map.is_none() && !gauge(&rt));
        rt.switch_port_mapping(true, &[7; 16]);
        assert!(rt.port_map.is_some() && gauge(&rt));
        rt.switch_port_mapping(true, &[7; 16]);
        assert!(rt.port_map.is_some(), "the same word again changes nothing");
        rt.switch_port_mapping(false, &[7; 16]);
        assert!(rt.port_map.is_none() && !gauge(&rt));

        // A change made before the loop looks is not lost, and setting what
        // is set wakes nobody.
        let s = crate::port_mapping::session::Switch::new(false);
        s.set(true);
        tokio::time::timeout(Duration::from_secs(1), s.changed())
            .await
            .expect("the change is seen");
        s.set(true);
        assert!(tokio::time::timeout(Duration::from_millis(50), s.changed())
            .await
            .is_err());
        assert!(s.on());
    }

    // +ciris (strategy order): the better kinds of address go first.

    fn ordered(each_ms: u64, own_v6: bool, nomination: Option<Role>) -> PunchShape {
        PunchShape {
            window: PUNCH_WINDOW,
            nomination,
            listen_hold: Duration::ZERO,
            head_start: HeadStart {
                each: Duration::from_millis(each_ms),
                own_v6,
            },
        }
    }

    /// `Strategy.tla` R1, R2, then R3 to R7. A kind the pair does not have
    /// costs no wait, and neither does the peer's IPv6 address when this end
    /// has none.
    #[tokio::test]
    async fn the_order_is_same_network_then_ipv6_then_public() {
        let public: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        let mapped: SocketAddr = "203.0.113.5:9000".parse().unwrap();
        let lan: SocketAddr = "192.168.1.7:4000".parse().unwrap();
        let v6: SocketAddr = "[2001:4860::7]:4000".parse().unwrap();
        let now = tokio::time::Instant::now();
        let ms = Duration::from_millis;
        let head = |own_v6| HeadStart {
            each: ms(600),
            own_v6,
        };
        let turn = |targets: &[SocketAddr], own_v6, t: SocketAddr| {
            let o = Order::new(targets, head(own_v6), now);
            (0..=20)
                .map(|i| i * 100)
                .find(|at| o.due(t, now + ms(*at)))
                .unwrap()
        };
        let all = [public, mapped, v6, lan];
        assert_eq!(turn(&all, true, lan), 0);
        assert_eq!(turn(&all, true, v6), 600);
        assert_eq!(turn(&all, true, public), 1_200);
        assert_eq!(turn(&all, true, mapped), 1_200, "a mapped port is public");
        assert_eq!(
            turn(&all, false, public),
            600,
            "no IPv6 here: no wait on it"
        );
        assert_eq!(turn(&[public, v6], true, v6), 0);
        assert_eq!(turn(&[public, v6], true, public), 600);
        assert_eq!(turn(&[public, v6], false, public), 0);
        assert_eq!(turn(&[public, mapped], true, public), 0, "as before");
        // The facilitator was silent: the IPv6 address stands first and alone.
        assert_eq!(turn(&[v6], true, v6), 0);
        // A first target inside a network is the pair's only path to try.
        assert_eq!(turn(&[lan], true, lan), 0);
        assert!(
            Order::new(&[lan], head(true), now).public_from == now,
            "and nothing waits on it"
        );
    }

    /// leviculum#121: IPv6 is worth a short wait to a pair that is proven on
    /// the public address, and nothing else is.
    #[tokio::test]
    async fn a_proven_public_pair_waits_a_moment_for_ipv6() {
        let public: SocketAddr = "203.0.113.5:4000".parse().unwrap();
        let learned: SocketAddr = "203.0.113.5:4001".parse().unwrap();
        let lan: SocketAddr = "192.168.1.7:4000".parse().unwrap();
        let v6: SocketAddr = "[2001:4860::7]:4000".parse().unwrap();
        let start = tokio::time::Instant::now();
        let ms = Duration::from_millis;
        // When, and which, of what is proven from `since` on.
        let chosen = |targets: &[SocketAddr], own_v6, proven: &[SocketAddr], since: u64| {
            let each = ms(600);
            let order = Order::new(targets, HeadStart { each, own_v6 }, start);
            (since..=3_000).step_by(50).find_map(|at| {
                let path = order.choose(proven.iter().copied(), start + ms(since), start + ms(at));
                path.map(|path| (at, path))
            })
        };
        let both = [public, v6];
        assert_eq!(chosen(&both, true, &[public], 800), Some((1_050, public)));
        assert_eq!(chosen(&both, true, &[learned], 800), Some((1_050, learned)));
        assert_eq!(
            chosen(&both, true, &[public], 100),
            Some((600, public)),
            "the peer began earlier: IPv6 still has its whole turn"
        );
        assert_eq!(chosen(&both, true, &[public, v6], 800), Some((800, v6)));
        assert_eq!(chosen(&both, true, &[v6], 100), Some((100, v6)));
        assert_eq!(chosen(&both, false, &[public], 100), Some((100, public)));
        assert_eq!(chosen(&[public], true, &[public], 5), Some((5, public)));
        let all = [public, lan, v6];
        assert_eq!(chosen(&all, true, &[lan], 100), Some((100, lan)));
        assert_eq!(chosen(&all, true, &[v6, lan], 700), Some((700, lan)));
        assert_eq!(chosen(&all, true, &[], 100), None);
        // And one round goes out in the same order, under the same indices.
        let order = Order::new(&all, HeadStart::NONE, start);
        assert_eq!(order.round(&all), [(1, &lan), (2, &v6), (0, &public)]);
    }

    /// The same in the punch itself, where the IPv6 address is a dead end: the
    /// pair on the public address is taken after the wait, also when the window
    /// ends inside it.
    #[tokio::test]
    async fn a_dead_ipv6_address_costs_the_pair_only_the_wait() {
        let dead: SocketAddr = "[2001:db8:dead::7]:4000".parse().unwrap();
        for (ipv6, window, least) in [
            (false, PUNCH_WINDOW, Duration::ZERO),
            (true, PUNCH_WINDOW, HAPPY_EYEBALLS),
            (true, MTU_PROBE_WINDOW + ms_of(150), ms_of(100)),
        ] {
            let (a, b) = (loopback().await, loopback().await);
            let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
            let (mut a_targets, b_targets) = (vec![b_addr], [a_addr]);
            a_targets.extend(ipv6.then_some(dead));
            let (session, token) = ([0x77; 16], [0x78; 32]);
            let mut shape = ordered(0, true, Some(Role::Initiator));
            shape.window = window;
            let began = tokio::time::Instant::now();
            let (settled, other) = tokio::join!(
                async {
                    let esc = nominating_budget([0x4F; 16]);
                    let punch = punch_with_ports(
                        &a,
                        None,
                        &a_targets,
                        &[],
                        &session,
                        &token,
                        None,
                        esc,
                        shape,
                    );
                    punch.await.map(|(p, _)| (p.peer, began.elapsed()))
                },
                async {
                    let esc = nominating_budget([0x4F; 16]);
                    let shape = ordered(0, true, Some(Role::Responder));
                    let punch = punch_with_ports(
                        &b,
                        None,
                        &b_targets,
                        &[],
                        &session,
                        &token,
                        None,
                        esc,
                        shape,
                    );
                    let found = punch.await.map(|(p, _)| p.peer);
                    // The initiator hears of it from an ack.
                    let mut buf = [0u8; 256];
                    let _ = tokio::time::timeout(ms_of(200), async {
                        while let Ok((n, src)) = b.recv_from(&mut buf).await {
                            if let Some((PunchKind::Punch, seq)) =
                                wire::parse_punch_frame(&buf[..n], &session, &token)
                            {
                                let ack = wire::punch_frame(PunchKind::Ack, &session, &token, seq);
                                let _ = b.send_to(&ack, src).await;
                            }
                        }
                    })
                    .await;
                    found
                }
            );
            let (path, took) = settled.expect("settled");
            assert_eq!((path, other), (b_addr, Some(a_addr)));
            assert!(
                took >= least && took < least + ms_of(900),
                "{ipv6} {took:?}"
            );
        }
    }

    fn ms_of(ms: u64) -> Duration {
        Duration::from_millis(ms)
    }

    /// leviculum#121: the default route's addresses first, then a private one
    /// from every other interface, as many as the wire carries. What a VPN hides
    /// is not among them.
    #[test]
    fn host_candidates_come_from_every_interface() {
        let ip = |s: &str| s.parse::<IpAddr>().unwrap();
        let interfaces = |list: &[(&str, &str)]| -> Vec<(String, IpAddr)> {
            list.iter().map(|(n, a)| (n.to_string(), ip(a))).collect()
        };
        let picked = |default: [Option<&str>; 2], list: &[(&str, &str)]| {
            pick_candidates(default.map(|d| d.map(ip)), &interfaces(list))
                .iter()
                .map(IpAddr::to_string)
                .collect::<Vec<_>>()
        };
        let home = [Some("2001:4860::5"), Some("192.168.1.5")];
        let eth0 = [("eth0", "192.168.1.5"), ("eth0", "2001:4860::5")];
        assert_eq!(picked(home, &eth0), ["2001:4860::5", "192.168.1.5"]);
        let mut list = eth0.to_vec();
        list.extend([
            ("lo", "127.0.0.1"),
            ("eth0", "192.168.1.6"),
            ("docker0", "172.17.0.1"),
            ("eth1", "169.254.7.7"),
            ("eth1", "fe80::1"),
            ("eth1", "fd00::1"),
            ("eth1", "2001:4860:1::5"),
            ("eth1", "203.0.113.5"),
            ("eth1", "10.0.0.5"),
            ("eth1", "10.0.0.6"),
        ]);
        assert_eq!(
            picked(home, &list),
            ["2001:4860::5", "192.168.1.5", "10.0.0.5"]
        );
        list.extend([("tun0", "100.101.102.103"), ("eth2", "10.1.0.5")]);
        assert_eq!(
            picked(home, &list),
            ["2001:4860::5", "192.168.1.5", "10.0.0.5", "100.101.102.103"],
            "no more than the peer reads"
        );
        let behind_vpn = [None, Some("10.2.0.2")];
        let list = [
            ("wg0", "10.2.0.2"),
            ("eth0", "192.168.1.5"),
            ("eth0", "2001:4860::5"),
            ("eth1", "203.0.113.5"),
        ];
        assert_eq!(picked(behind_vpn, &list), ["10.2.0.2", "192.168.1.5"]);
        assert_eq!(picked([None, None], &list[1..3]), ["192.168.1.5"]);
        assert_eq!(picked([None, Some("127.0.0.1")], &[]), [""; 0]);
    }

    /// The public address is left alone while a better one has its turn, then
    /// punched as before.
    #[tokio::test]
    async fn the_public_address_waits_for_the_same_network() {
        let a = Arc::new(loopback().await);
        let (public, lan) = (loopback().await, loopback().await);
        let targets = [public.local_addr().unwrap(), lan.local_addr().unwrap()];
        let punch = {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                punch_with_ports_counted(
                    &a,
                    None,
                    &targets,
                    &[],
                    &[0x71; 16],
                    &[0x72; 32],
                    None,
                    test_budget(),
                    ordered(800, false, None),
                )
                .await
            })
        };
        let mut buf = [0u8; 256];
        let ms = Duration::from_millis;
        assert!(
            tokio::time::timeout(ms(500), lan.recv_from(&mut buf))
                .await
                .is_ok(),
            "the same network at once"
        );
        assert!(
            hears_nothing_from(a.local_addr().unwrap(), &public, ms(200)).await,
            "the public address not yet"
        );
        assert!(
            tokio::time::timeout(ms(1_500), public.recv_from(&mut buf))
                .await
                .is_ok(),
            "then the public address too"
        );
        punch.abort();
    }

    /// Two nodes in one home, both paths open: they settle inside it, never on
    /// the way out through the router and back, whichever is listed first.
    /// With the inside path dead they settle on the way out.
    #[tokio::test]
    async fn a_pair_on_one_network_settles_there_and_falls_back_when_it_is_dead() {
        let (a, b) = (loopback().await, loopback().await);
        let (a_real, b_real) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let hairpin = PathRelay::new("127.0.0.1:0", a_real, b_real, None, None)
            .await
            .unwrap();
        let lan = PathRelay::new("127.0.0.1:0", a_real, b_real, None, None)
            .await
            .unwrap();
        let dead = (loopback().await, loopback().await);
        let dead = (dead.0.local_addr().unwrap(), dead.1.local_addr().unwrap());
        for (lan_b, lan_a, want) in [
            (lan.to_b, lan.to_a, (lan.to_b, lan.to_a)),
            (dead.0, dead.1, (hairpin.to_b, hairpin.to_a)),
        ] {
            let session = [0x73; 16];
            let token = [0x74u8; 32];
            let a_targets = [hairpin.to_b, lan_b];
            let b_targets = [hairpin.to_a, lan_a];
            let (ra, rb) = tokio::join!(
                punch_with_ports(
                    &a,
                    None,
                    &a_targets,
                    &[],
                    &session,
                    &token,
                    None,
                    nominating_budget([0x4E; 16]),
                    ordered(600, false, Some(Role::Initiator)),
                ),
                async {
                    let r = punch_with_ports(
                        &b,
                        None,
                        &b_targets,
                        &[],
                        &session,
                        &token,
                        None,
                        nominating_budget([0x4E; 16]),
                        ordered(600, false, Some(Role::Responder)),
                    )
                    .await;
                    if let Some((p, _)) = &r {
                        let mut early = Vec::new();
                        let _ =
                            probe_path_mtu(&b, p.peer, &session, &token, &mut early, soon()).await;
                    }
                    r
                }
            );
            assert_eq!(
                (ra.map(|(p, _)| p.peer), rb.map(|(p, _)| p.peer)),
                (Some(want.0), Some(want.1))
            );
        }
    }

    /// The knocks wait for the public address's own silence: its clock starts
    /// when it is first punched, not while a better one had its turn.
    #[tokio::test]
    async fn the_escalation_counts_silence_from_the_public_addresses_turn() {
        let a = Arc::new(loopback().await);
        let (public, lan, predicted) = (loopback().await, loopback().await, loopback().await);
        let targets = [public.local_addr().unwrap(), lan.local_addr().unwrap()];
        let knock = [predicted.local_addr().unwrap()];
        let started = tokio::time::Instant::now();
        let punch = {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                punch_with_ports_counted(
                    &a,
                    None,
                    &targets,
                    &knock,
                    &[0x75; 16],
                    &[0x76; 32],
                    None,
                    test_budget(),
                    ordered(700, false, None),
                )
                .await
            })
        };
        let mut buf = [0u8; 256];
        tokio::time::timeout(Duration::from_secs(6), predicted.recv_from(&mut buf))
            .await
            .expect("a knock in the end")
            .unwrap();
        assert!(
            started.elapsed() >= Duration::from_millis(700) + ESCALATE_AFTER,
            "{:?}",
            started.elapsed()
        );
        punch.abort();
    }

    fn seen_as(class: NatClass, distinct_ip: bool) -> Classification {
        Classification {
            class,
            distinct_ip,
            pooled: false,
            answered: class != NatClass::Unknown,
        }
    }

    /// What servers and peers at other IPs saw completes what two ports of one
    /// facilitator cannot tell, and overrules nothing the session saw itself.
    #[test]
    fn the_nat_type_seen_from_other_ips_drives_the_punch() {
        use leviculum_core::direct_link::{NatMapping as M, NatUnknown};
        use NatClass::{EndpointDependent, EndpointIndependent, NoNat, Unknown};
        for (class, distinct, seen, want) in [
            (
                Unknown,
                false,
                Some(M::EndpointDependent),
                (EndpointDependent, true),
            ),
            (
                EndpointIndependent,
                false,
                Some(M::EndpointDependent),
                (EndpointDependent, true),
            ),
            (
                EndpointIndependent,
                false,
                Some(M::EndpointIndependent),
                (EndpointIndependent, true),
            ),
            (
                Unknown,
                false,
                Some(M::EndpointIndependent),
                (EndpointIndependent, true),
            ),
            // Settled here already.
            (
                EndpointIndependent,
                true,
                Some(M::EndpointDependent),
                (EndpointIndependent, true),
            ),
            (
                EndpointDependent,
                false,
                Some(M::EndpointIndependent),
                (EndpointDependent, false),
            ),
            (NoNat, false, Some(M::EndpointDependent), (NoNat, false)),
            // No verdict adds nothing.
            (Unknown, false, None, (Unknown, false)),
            (
                EndpointIndependent,
                false,
                Some(M::Unknown(NatUnknown::OneServer)),
                (EndpointIndependent, false),
            ),
        ] {
            let got = with_nat_type(seen_as(class, distinct), seen);
            assert_eq!(
                (got.class, got.distinct_ip),
                want,
                "{class:?} {distinct} {seen:?}"
            );
        }
        // The case it is for: an address-dependent NAT that two ports of one
        // facilitator read as easy now predicts its ports.
        let c = with_nat_type(
            seen_as(EndpointIndependent, false),
            Some(M::EndpointDependent),
        );
        let (predicted, birthday, _) = decide_classified(c, Some(steps(40_000, 40_002, 40_004)));
        assert!(!predicted.is_empty() && birthday);
    }

    /// A side says it can be dialled only where that was seen, or nothing
    /// stands in the way: a wrong yes costs the pair the listener's hold.
    #[test]
    fn a_side_is_open_to_all_only_on_evidence() {
        use NatClass::{EndpointDependent, EndpointIndependent, NoNat, Unknown};
        use NatFiltering as F;
        let open = |class, distinct, f| open_to_all(seen_as(class, distinct), f);
        assert!(open(NoNat, false, F::Unknown));
        assert!(open(NoNat, false, F::AtMostAddressDependent));
        assert!(
            !open(NoNat, false, F::AddressAndPortDependent),
            "a firewall"
        );
        assert!(!open(NoNat, false, F::AddressDependent));
        assert!(open(EndpointIndependent, true, F::EndpointIndependent));
        assert!(!open(EndpointIndependent, false, F::EndpointIndependent));
        assert!(!open(EndpointIndependent, true, F::Unknown));
        assert!(!open(EndpointIndependent, true, F::AtMostAddressDependent));
        for f in [F::EndpointIndependent, F::Unknown] {
            assert!(!open(EndpointDependent, true, f));
            assert!(!open(Unknown, false, f));
        }
    }

    /// A reversal listener sends nothing toward a target it has not heard
    /// from while its hold runs, then punches as before.
    #[tokio::test]
    async fn a_reversal_listener_punches_no_unheard_target_inside_its_hold() {
        let a = Arc::new(loopback().await);
        let quiet = loopback().await;
        let target = quiet.local_addr().unwrap();
        let (session, token) = ([0x31u8; 16], [0x32u8; 32]);
        let punch = {
            let a = Arc::clone(&a);
            tokio::spawn(async move {
                punch_with_ports_counted(
                    &a,
                    None,
                    &[target],
                    &[],
                    &session,
                    &token,
                    None,
                    test_budget(),
                    listening(800),
                )
                .await
            })
        };
        let mut buf = [0u8; 256];
        let inside = Duration::from_millis(600);
        assert!(
            hears_nothing_from(a.local_addr().unwrap(), &quiet, inside).await,
            "nothing reaches an unheard target inside the hold"
        );
        let late =
            tokio::time::timeout(Duration::from_millis(1_000), quiet.recv_from(&mut buf)).await;
        assert!(
            late.is_ok(),
            "after the hold the listener punches as before"
        );
        punch.abort();
    }

    /// The dialler punches the listener's (reachable) address; the listener
    /// answers what it hears at once, well inside its hold, and says so.
    #[tokio::test]
    async fn a_dialler_reaches_a_listener_inside_the_hold() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let (session, token) = ([0x41u8; 16], [0x42u8; 32]);
        let (to_b, to_a) = ([b_addr], [a_addr]);
        let started = tokio::time::Instant::now();
        let listener = punch_with_ports_counted(
            &a,
            None,
            &to_b,
            &[],
            &session,
            &token,
            None,
            test_budget(),
            listening(3_000),
        );
        let dialler = punch_with_ports_counted(
            &b,
            None,
            &to_a,
            &[],
            &session,
            &token,
            None,
            test_budget(),
            PunchShape::plain(),
        );
        let ((la, ca), (lb, _)) = tokio::join!(listener, dialler);
        assert_eq!(la.map(|(p, _)| p.peer), Some(b_addr));
        assert_eq!(lb.map(|(p, _)| p.peer), Some(a_addr));
        assert!(
            ca.reversal_heard_in_hold,
            "the listener heard the dial in its hold"
        );
        assert!(
            started.elapsed() < Duration::from_millis(2_000),
            "settled inside the hold, not after it"
        );
    }

    /// Two listeners (each thought itself reachable, neither dials): both
    /// punch once their holds end, so a mapping the router never honoured
    /// costs at most the hold.
    #[tokio::test]
    async fn two_listeners_fall_back_to_the_plain_punch_after_the_hold() {
        let a = loopback().await;
        let b = loopback().await;
        let (a_addr, b_addr) = (a.local_addr().unwrap(), b.local_addr().unwrap());
        let (session, token) = ([0x51u8; 16], [0x52u8; 32]);
        let (to_b, to_a) = ([b_addr], [a_addr]);
        let started = tokio::time::Instant::now();
        let ((la, ca), (lb, cb)) = tokio::join!(
            punch_with_ports_counted(
                &a,
                None,
                &to_b,
                &[],
                &session,
                &token,
                None,
                test_budget(),
                listening(600)
            ),
            punch_with_ports_counted(
                &b,
                None,
                &to_a,
                &[],
                &session,
                &token,
                None,
                test_budget(),
                listening(600)
            ),
        );
        assert_eq!(la.map(|(p, _)| p.peer), Some(b_addr));
        assert_eq!(lb.map(|(p, _)| p.peer), Some(a_addr));
        assert!(started.elapsed() >= Duration::from_millis(600));
        assert!(!ca.reversal_heard_in_hold && !cb.reversal_heard_in_hold);
    }

    /// The switch: off by default, read as yes/no, a typo refused.
    #[test]
    fn the_punch_port_mapping_key_is_off_by_default_and_strict() {
        let read = |v: Option<&str>| {
            let mut c = crate::config::ReticulumConfig::default();
            if let Some(v) = v {
                apply_ini_key(&mut c, "punch_port_mapping", v);
            }
            DirectLinkSettings::from_config(&c).map(|s| s.punch_port_mapping)
        };
        assert!(!DirectLinkSettings::default().punch_port_mapping);
        assert_eq!(read(None).ok(), Some(false));
        assert_eq!(read(Some("yes")).ok(), Some(true));
        assert_eq!(read(Some("No")).ok(), Some(false));
        assert!(read(Some("maybe")).is_err());
    }
}
