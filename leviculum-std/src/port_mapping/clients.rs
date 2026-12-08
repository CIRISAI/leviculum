//! +ciris (leviculum#101, ported to the 0.34 line for gap 1): the protocol
//! clients behind [`MappingClient`]: PCP and NAT-PMP through `crab_nat`,
//! UPnP-IGD through `igd-next`, and the [`Discover`] that builds them from
//! the host's routing table. IPv4 only here: the session socket's IPv6
//! candidates need no mapping (STRATEGY.md T3), and #101's PCP pinholes stay
//! on 0.35.

use std::collections::HashMap;
use std::net::{IpAddr, Ipv4Addr, SocketAddr};
use std::num::NonZeroU16;
use std::sync::{Arc, Mutex};
use std::time::Duration;

use crab_nat::{natpmp, pcp, GatewayAddress, InternetProtocol, PortMappingOptions, TimeoutConfig};
use igd_next::aio::tokio::{search_gateway, Tokio};
use igd_next::aio::Gateway;
use igd_next::{
    AddAnyPortError, AddPortError, GetGenericPortMappingEntryError as GenericError,
    PortMappingProtocol, RequestError, SearchOptions,
};

use super::engine::{
    BoxFut, Discover, Discovered, Lease, MapError, MapRequest, MappingClient, PortKey,
};
use super::{netinfo, FailReason, MappingMethod, MappingProtocol};
use crate::sync_ext::MutexRecover;

/// How many entries of the router's UPnP table the reclaim reads at most.
const RECLAIM_MAX_ENTRIES: u32 = 128;
/// The bound on reading the table, whatever its size.
const RECLAIM_BOUND: Duration = Duration::from_secs(5);

/// PCP and NAT-PMP retries: 250 ms, 500 ms, 1 s, so a gateway that does
/// not speak the protocol costs under two seconds rather than the RFC's
/// minute.
const PMP_TIMEOUTS: TimeoutConfig = TimeoutConfig {
    initial_timeout: Duration::from_millis(250),
    max_retries: 2,
    max_retry_timeout: Some(Duration::from_secs(1)),
};

fn proto(p: MappingProtocol) -> InternetProtocol {
    match p {
        MappingProtocol::Tcp => InternetProtocol::Tcp,
        MappingProtocol::Udp => InternetProtocol::Udp,
    }
}

fn nz(port: u16) -> Result<NonZeroU16, MapError> {
    NonZeroU16::new(port)
        .ok_or_else(|| MapError::Refused(FailReason::Other, "port 0 cannot be mapped".into()))
}

/// A PCP failure as the engine sees it: silence, an ICMP refusal (nothing
/// listens on 5351) or a NAT-PMP-only answer mean "try the next method".
pub(crate) fn pcp_err(e: pcp::Failure) -> MapError {
    use pcp::Failure as F;
    let detail = format!("PCP: {e}");
    match e {
        F::Timeout => MapError::Unsupported(FailReason::Timeout, detail),
        F::Socket(_) | F::UnsupportedVersion(_) => {
            MapError::Unsupported(FailReason::Unsupported, detail)
        }
        F::UnsupportedOpcode | F::UnsupportedOption | F::UnsupportedProtocol => {
            MapError::Unsupported(FailReason::Unsupported, detail)
        }
        F::NotAuthorized(_) | F::NoResources(_) | F::UserExceededQuota(_) => {
            MapError::Refused(FailReason::Refused, detail)
        }
        F::CannotProvideExternal(_) => MapError::Refused(FailReason::PortTaken, detail),
        F::Nonce | F::InvalidResponse(_) | F::MalformedRequest | F::MalformedOption => {
            MapError::Refused(FailReason::Protocol, detail)
        }
        _ => MapError::Refused(FailReason::Other, detail),
    }
}

/// A NAT-PMP failure as the engine sees it.
pub(crate) fn pmp_err(e: natpmp::Failure) -> MapError {
    use natpmp::Failure as F;
    let detail = format!("NAT-PMP: {e}");
    match e {
        F::Timeout => MapError::Unsupported(FailReason::Timeout, detail),
        F::Socket(_) | F::UnsupportedVersion(_) | F::UnsupportedOpcode => {
            MapError::Unsupported(FailReason::Unsupported, detail)
        }
        F::NotAuthorized | F::OutOfResources => MapError::Refused(FailReason::Refused, detail),
        F::InvalidResponse(_) => MapError::Refused(FailReason::Protocol, detail),
        _ => MapError::Refused(FailReason::Other, detail),
    }
}

fn crab_err(e: crab_nat::MappingFailure) -> MapError {
    match e {
        crab_nat::MappingFailure::Pcp(e) => pcp_err(e),
        crab_nat::MappingFailure::NatPmp(e) => pmp_err(e),
    }
}

/// An `AddAnyPortMapping` failure, which only follows a taken port: the
/// router could not choose another, so the port stays taken, unless it
/// refused outright or did not answer.
fn any_err(e: AddAnyPortError) -> MapError {
    let taken = |what: String| MapError::Refused(FailReason::PortTaken, what);
    match e {
        AddAnyPortError::ActionNotAuthorized => {
            MapError::Refused(FailReason::Refused, "UPnP-IGD: not authorized".into())
        }
        AddAnyPortError::RequestError(r) => match upnp_err(&r) {
            err if err.cause() == FailReason::Timeout => err,
            err => taken(err.detail().to_string()),
        },
        other => taken(format!("UPnP-IGD: {other}")),
    }
}

/// A UPnP control failure. The detail never carries a response body,
/// which can hold the external address.
pub(crate) fn upnp_err(e: &RequestError) -> MapError {
    let refused = |cause, what: &str| MapError::Refused(cause, format!("UPnP-IGD: {what}"));
    match e {
        RequestError::ErrorCode(718, _) => refused(FailReason::PortTaken, "error 718 (port taken)"),
        RequestError::ErrorCode(728, _) => refused(FailReason::PortTaken, "error 728 (no ports)"),
        RequestError::ErrorCode(code, d) => {
            refused(FailReason::Refused, &format!("error {code} ({d})"))
        }
        RequestError::UnsupportedAction(a) => {
            MapError::Unsupported(FailReason::Unsupported, format!("UPnP-IGD: no {a} action"))
        }
        RequestError::IoError(io) if io.kind() == std::io::ErrorKind::TimedOut => {
            MapError::Unsupported(FailReason::Timeout, "UPnP-IGD: no answer".into())
        }
        RequestError::IoError(_)
        | RequestError::HyperError(_)
        | RequestError::HyperClientError(_) => MapError::Unsupported(
            FailReason::Unsupported,
            "UPnP-IGD: the gateway could not be reached".into(),
        ),
        RequestError::InvalidResponse(_) | RequestError::Utf8Error(_) => {
            refused(FailReason::Protocol, "invalid response")
        }
        _ => refused(FailReason::Other, "request failed"),
    }
}

/// PCP toward one gateway, IPv4 (a NAT mapping) or IPv6 (a firewall
/// pinhole). Holds each mapping so a renewal reuses its nonce, as RFC 6887
/// requires.
pub(crate) struct PcpClient {
    gateway: GatewayAddress,
    client_ip: IpAddr,
    held: Mutex<HashMap<PortKey, crab_nat::PortMapping>>,
}

impl PcpClient {
    pub(crate) fn new(gateway: GatewayAddress, client_ip: IpAddr) -> Self {
        PcpClient {
            gateway,
            client_ip,
            held: Mutex::new(HashMap::new()),
        }
    }
}

impl MappingClient for PcpClient {
    fn method(&self) -> MappingMethod {
        MappingMethod::Pcp
    }

    fn map<'a>(&'a self, req: &'a MapRequest) -> BoxFut<'a, Result<Lease, MapError>> {
        Box::pin(async move {
            let held = self.held.lock_recover().get(&req.key).cloned();
            let mapping = match held {
                Some(mut m) => {
                    m.renew().await.map_err(crab_err)?;
                    m
                }
                None => pcp::port_mapping(
                    pcp::BaseMapRequest::new(
                        self.gateway,
                        self.client_ip,
                        proto(req.key.protocol),
                        nz(req.key.internal_port)?,
                    ),
                    None,
                    None,
                    PortMappingOptions {
                        external_port: NonZeroU16::new(req.external_port),
                        lifetime_seconds: Some(req.lease_secs.max(1)),
                        timeout_config: Some(PMP_TIMEOUTS),
                    },
                )
                .await
                .map_err(pcp_err)?,
            };
            let crab_nat::PortMappingType::Pcp { external_ip, .. } = mapping.mapping_type() else {
                return Err(MapError::Refused(
                    FailReason::Protocol,
                    "PCP answered as NAT-PMP".into(),
                ));
            };
            let lease = Lease {
                external: SocketAddr::new(external_ip, mapping.external_port().get()),
                lifetime_secs: mapping.lifetime().max(1),
            };
            self.held.lock_recover().insert(req.key, mapping);
            Ok(lease)
        })
    }

    fn unmap<'a>(&'a self, key: PortKey, _lease: &'a Lease) -> BoxFut<'a, Result<(), MapError>> {
        Box::pin(async move {
            let Some(m) = self.held.lock_recover().remove(&key) else {
                return Ok(());
            };
            m.try_drop().await.map_err(|(e, _)| crab_err(e))
        })
    }
}

/// NAT-PMP toward one IPv4 gateway.
pub(crate) struct NatPmpClient {
    gateway: GatewayAddress,
    held: Mutex<HashMap<PortKey, crab_nat::PortMapping>>,
}

impl NatPmpClient {
    pub(crate) fn new(gateway: Ipv4Addr) -> Self {
        NatPmpClient {
            gateway: GatewayAddress::IpV4(gateway),
            held: Mutex::new(HashMap::new()),
        }
    }
}

impl MappingClient for NatPmpClient {
    fn method(&self) -> MappingMethod {
        MappingMethod::NatPmp
    }

    fn map<'a>(&'a self, req: &'a MapRequest) -> BoxFut<'a, Result<Lease, MapError>> {
        Box::pin(async move {
            let held = self.held.lock_recover().get(&req.key).cloned();
            let mapping = match held {
                Some(mut m) => {
                    m.renew().await.map_err(crab_err)?;
                    m
                }
                None => natpmp::port_mapping(
                    self.gateway,
                    proto(req.key.protocol),
                    nz(req.key.internal_port)?,
                    PortMappingOptions {
                        external_port: NonZeroU16::new(req.external_port),
                        lifetime_seconds: Some(req.lease_secs.max(1)),
                        timeout_config: Some(PMP_TIMEOUTS),
                    },
                )
                .await
                .map_err(pmp_err)?,
            };
            // A NAT-PMP mapping does not carry the address; ask for it.
            let external_ip = natpmp::external_address(self.gateway, Some(PMP_TIMEOUTS))
                .await
                .map_err(pmp_err)?;
            let lease = Lease {
                external: SocketAddr::new(IpAddr::V4(external_ip), mapping.external_port().get()),
                lifetime_secs: mapping.lifetime().max(1),
            };
            self.held.lock_recover().insert(req.key, mapping);
            Ok(lease)
        })
    }

    fn unmap<'a>(&'a self, key: PortKey, _lease: &'a Lease) -> BoxFut<'a, Result<(), MapError>> {
        Box::pin(async move {
            let Some(m) = self.held.lock_recover().remove(&key) else {
                return Ok(());
            };
            m.try_drop().await.map_err(|(e, _)| crab_err(e))
        })
    }
}

/// UPnP-IGD, found by SSDP from this host's LAN address. igd-next takes the
/// WAN connection service the device offers (WANIPConnection v2 or v1, or
/// WANPPPConnection); `AddAnyPortMapping`, IGDv2's call for a router-chosen
/// port, is used when the internal port is taken.
pub(crate) struct UpnpClient {
    local_ip: Ipv4Addr,
    ssdp: SocketAddr,
    /// Addresses trusted as a device's location beyond the SSDP responder's
    /// own (igd-next refuses loopback ones otherwise; the tests need it).
    trusted: Vec<IpAddr>,
    gateway: tokio::sync::Mutex<Option<Gateway<Tokio>>>,
    /// This node's tag (`super::upnp_tag`): the description prefix that
    /// marks a mapping in the router's table as ours.
    tag: String,
    /// The reclaim runs once per process and gateway: every session mapping
    /// in the table then is a crash's leftover; later ones are live.
    reclaim: Arc<ReclaimOnce>,
}

/// Whether the stale-mapping reclaim already ran, shared by every client a
/// runtime builds, and what it removed.
#[derive(Debug, Default)]
pub(crate) struct ReclaimOnce {
    done: Mutex<Vec<IpAddr>>,
    removed: Arc<super::session::ReclaimCount>,
}

impl ReclaimOnce {
    /// Counting into `removed` (the runtime's counters).
    pub(crate) fn new(removed: Arc<super::session::ReclaimCount>) -> Self {
        ReclaimOnce {
            done: Mutex::default(),
            removed,
        }
    }
}

fn igd_proto(p: MappingProtocol) -> PortMappingProtocol {
    match p {
        MappingProtocol::Tcp => PortMappingProtocol::TCP,
        MappingProtocol::Udp => PortMappingProtocol::UDP,
    }
}

impl UpnpClient {
    /// Search from `local_ip` toward `ssdp` (the multicast group in
    /// production, a loopback responder in tests).
    pub(crate) fn new(
        local_ip: Ipv4Addr,
        ssdp: SocketAddr,
        tag: String,
        reclaim: Arc<ReclaimOnce>,
    ) -> Self {
        UpnpClient {
            local_ip,
            ssdp,
            trusted: Vec::new(),
            gateway: tokio::sync::Mutex::new(None),
            tag,
            reclaim,
        }
    }

    /// `leviculum:<tag>:dl:<proto>/<internal port>`: a direct-link session
    /// socket's mapping. Free of any RNS identity or destination hash (the
    /// table is readable from the whole LAN). The `dl:` part keeps it apart
    /// from #101's listener mappings (`leviculum:<tag>:<proto>/<port>`), so
    /// neither reclaim touches the other's.
    fn description(&self, protocol: MappingProtocol, internal_port: u16) -> String {
        format!(
            "leviculum:{}:dl:{}/{internal_port}",
            self.tag,
            protocol.as_str()
        )
    }

    /// Delete this node's session mappings left in the router's table by a
    /// run that did not stop cleanly (IGDv1 routers grant only permanent
    /// leases, so they never lapse). Runs once per process and gateway,
    /// before the first mapping is made, so everything it finds is stale:
    /// a session mapping never outlives its run. A mapping is ours only when
    /// its description carries our session prefix and its internal client
    /// is this host's LAN address; nothing else, another leviculum node's
    /// included, is touched.
    async fn reclaim(&self, gw: &Gateway<Tokio>) {
        {
            let mut done = self.reclaim.done.lock_recover();
            if done.contains(&gw.addr.ip()) {
                return;
            }
            done.push(gw.addr.ip());
        }
        let prefix = format!("leviculum:{}:dl:", self.tag);
        let mut found: Vec<(MappingProtocol, u16)> = Vec::new();
        let listing = async {
            for index in 0..RECLAIM_MAX_ENTRIES {
                let entry = match gw.get_generic_port_mapping_entry(index).await {
                    Ok(e) => e,
                    Err(e) => {
                        if index == 0 && !matches!(e, GenericError::SpecifiedArrayIndexInvalid) {
                            tracing::debug!(
                                "port mapping: the UPnP gateway does not list its table ({e})"
                            );
                        }
                        break;
                    }
                };
                let protocol = match entry.protocol {
                    PortMappingProtocol::TCP => MappingProtocol::Tcp,
                    PortMappingProtocol::UDP => MappingProtocol::Udp,
                };
                let client_is_us = entry
                    .internal_client
                    .trim()
                    .parse::<IpAddr>()
                    .is_ok_and(|ip| ip == IpAddr::V4(self.local_ip));
                if entry.port_mapping_description.starts_with(&prefix) && client_is_us {
                    found.push((protocol, entry.external_port));
                }
            }
        };
        if tokio::time::timeout(RECLAIM_BOUND, listing).await.is_err() {
            tracing::debug!("port mapping: reading the UPnP table took too long; stopped");
        }
        let mut removed = 0u64;
        for (protocol, external) in found {
            if gw.remove_port(igd_proto(protocol), external).await.is_ok() {
                removed += 1;
            }
        }
        if removed > 0 {
            self.reclaim
                .removed
                .0
                .fetch_add(removed, std::sync::atomic::Ordering::Relaxed);
            tracing::info!(
                removed,
                "port mapping: removed this node's stale direct-link mappings from an earlier run"
            );
        }
    }

    /// Also trust a device location at `ip` (tests: a loopback IGD).
    #[cfg(test)]
    pub(crate) fn trusting(mut self, ip: IpAddr) -> Self {
        self.trusted.push(ip);
        self
    }

    async fn gateway(&self) -> Result<Gateway<Tokio>, MapError> {
        let mut cached = self.gateway.lock().await;
        if let Some(gw) = cached.as_ref() {
            return Ok(gw.clone());
        }
        let mut search = SearchOptions::default();
        search.bind_addr = SocketAddr::new(IpAddr::V4(self.local_ip), 0);
        search.broadcast_address = self.ssdp;
        search.timeout = Some(Duration::from_secs(3));
        search.single_search_timeout = Some(Duration::from_secs(2));
        search.allowed_gateway_ips = self.trusted.clone();
        let gw = search_gateway(search).await.map_err(|e| match e {
            igd_next::SearchError::NoResponseWithinTimeout => {
                MapError::Unsupported(FailReason::Timeout, "UPnP-IGD: no gateway answered".into())
            }
            other => MapError::Unsupported(FailReason::Unsupported, format!("UPnP-IGD: {other}")),
        })?;
        tracing::debug!(
            "port mapping: UPnP gateway at {} offers {}",
            gw.addr,
            gw.service_type
        );
        self.reclaim(&gw).await;
        *cached = Some(gw.clone());
        Ok(gw)
    }

    async fn add(
        &self,
        gw: &Gateway<Tokio>,
        protocol: PortMappingProtocol,
        external_port: u16,
        local: SocketAddr,
        lease: u32,
        desc: &str,
    ) -> Result<(u16, u32), MapError> {
        let refused = |e: &dyn std::fmt::Display| {
            MapError::Refused(FailReason::Refused, format!("UPnP-IGD: {e}"))
        };
        match gw
            .add_port(protocol, external_port, local, lease, desc)
            .await
        {
            Ok(()) => return Ok((external_port, lease)),
            Err(AddPortError::OnlyPermanentLeasesSupported) if lease != 0 => {
                return match gw.add_port(protocol, external_port, local, 0, desc).await {
                    Ok(()) => Ok((external_port, 0)),
                    Err(e) => Err(refused(&e)),
                };
            }
            Err(AddPortError::PortInUse) => {}
            Err(AddPortError::RequestError(e)) => return Err(upnp_err(&e)),
            Err(AddPortError::DescriptionTooLong) => {
                return Err(MapError::Refused(
                    FailReason::Protocol,
                    "UPnP-IGD: description too long".into(),
                ))
            }
            Err(e) => return Err(refused(&e)),
        }
        // The external port is someone else's: let the router choose.
        match gw.add_any_port(protocol, local, lease, desc).await {
            Ok(port) => Ok((port, lease)),
            Err(AddAnyPortError::OnlyPermanentLeasesSupported) if lease != 0 => gw
                .add_any_port(protocol, local, 0, desc)
                .await
                .map(|port| (port, 0))
                .map_err(any_err),
            Err(e) => Err(any_err(e)),
        }
    }
}

impl MappingClient for UpnpClient {
    fn method(&self) -> MappingMethod {
        MappingMethod::UpnpIgd
    }

    fn map<'a>(&'a self, req: &'a MapRequest) -> BoxFut<'a, Result<Lease, MapError>> {
        Box::pin(async move {
            let gw = self.gateway().await?;
            let protocol = match req.key.protocol {
                MappingProtocol::Tcp => PortMappingProtocol::TCP,
                MappingProtocol::Udp => PortMappingProtocol::UDP,
            };
            let local = SocketAddr::new(IpAddr::V4(self.local_ip), req.key.internal_port);
            let desc = self.description(req.key.protocol, req.key.internal_port);
            let result = self
                .add(
                    &gw,
                    protocol,
                    req.external_port,
                    local,
                    req.lease_secs,
                    &desc,
                )
                .await;
            let (port, lease) = match result {
                Ok(v) => v,
                Err(e) => {
                    // The router may have gone or changed; search again next time.
                    if matches!(e, MapError::Unsupported(..)) {
                        *self.gateway.lock().await = None;
                    }
                    return Err(e);
                }
            };
            let ip = gw.get_external_ip().await.map_err(|e| match e {
                igd_next::GetExternalIpError::RequestError(r) => upnp_err(&r),
                _ => MapError::Refused(
                    FailReason::Refused,
                    "UPnP-IGD: external address not given".into(),
                ),
            })?;
            Ok(Lease {
                external: SocketAddr::new(ip, port),
                lifetime_secs: lease,
            })
        })
    }

    fn unmap<'a>(&'a self, key: PortKey, lease: &'a Lease) -> BoxFut<'a, Result<(), MapError>> {
        Box::pin(async move {
            let gw = self.gateway().await?;
            let protocol = match key.protocol {
                MappingProtocol::Tcp => PortMappingProtocol::TCP,
                MappingProtocol::Udp => PortMappingProtocol::UDP,
            };
            match gw.remove_port(protocol, lease.external.port()).await {
                // Already gone is what a delete wants.
                Ok(()) | Err(igd_next::RemovePortError::NoSuchPortMapping) => Ok(()),
                Err(igd_next::RemovePortError::RequestError(r)) => Err(upnp_err(&r)),
                Err(_) => Err(MapError::Refused(
                    FailReason::Refused,
                    "UPnP-IGD: delete not authorized".into(),
                )),
            }
        })
    }
}

/// The SSDP multicast group UPnP devices listen on.
const SSDP_V4: SocketAddr = SocketAddr::new(IpAddr::V4(Ipv4Addr::new(239, 255, 255, 250)), 1900);

/// The gateway and local address the cached clients were built for.
type CachedClients = (Option<Ipv4Addr>, Option<IpAddr>, Discovered);

/// Builds the clients from the OS's routes, PCP then NAT-PMP then UPnP-IGD
/// (or the order `methods` gives). The clients are cached while the gateway
/// and local address stay the same, so a held PCP nonce and the UPnP
/// gateway's description survive from one session to the next.
pub(crate) struct SystemDiscover {
    gateway: Option<Ipv4Addr>,
    methods: Vec<MappingMethod>,
    tag: String,
    reclaim: Arc<ReclaimOnce>,
    cache: Mutex<Option<CachedClients>>,
}

impl SystemDiscover {
    pub(crate) fn new(
        gateway: Option<Ipv4Addr>,
        methods: Vec<MappingMethod>,
        tag: String,
        reclaim: Arc<ReclaimOnce>,
    ) -> Self {
        SystemDiscover {
            gateway,
            methods,
            tag,
            reclaim,
            cache: Mutex::new(None),
        }
    }
}

/// A stable name for a (gateway, local address) pair.
pub(crate) fn network_id(gw: Option<Ipv4Addr>, local: Option<IpAddr>) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut h = std::collections::hash_map::DefaultHasher::new();
    gw.hash(&mut h);
    local.hash(&mut h);
    h.finish()
}

impl Discover for SystemDiscover {
    fn discover(&self) -> BoxFut<'_, Discovered> {
        Box::pin(async move {
            let configured = self.gateway;
            // Reading the routes may run a command (BSD, Windows): off the
            // async worker.
            let (gw4, local4) = tokio::task::spawn_blocking(move || {
                let gw4 = configured.or_else(netinfo::default_gateway_v4);
                // The route toward the gateway names our LAN address; with
                // no gateway known, the default route's (a documentation
                // address: nothing is sent, the socket only resolves).
                let local4 = netinfo::local_address_toward(SocketAddr::new(
                    IpAddr::V4(gw4.unwrap_or(Ipv4Addr::new(192, 0, 2, 1))),
                    5351,
                ))
                .filter(IpAddr::is_ipv4);
                (gw4, local4)
            })
            .await
            .unwrap_or((None, None));
            {
                let cache = self.cache.lock_recover();
                if let Some((g, l, d)) = cache.as_ref() {
                    if (*g, *l) == (gw4, local4) {
                        return d.clone();
                    }
                }
            }
            let mut clients: Vec<Arc<dyn MappingClient>> = Vec::new();
            for method in &self.methods {
                match method {
                    MappingMethod::Pcp => {
                        if let (Some(gw), Some(local)) = (gw4, local4) {
                            clients.push(Arc::new(PcpClient::new(GatewayAddress::IpV4(gw), local)));
                        }
                    }
                    MappingMethod::NatPmp => {
                        if let Some(gw) = gw4 {
                            clients.push(Arc::new(NatPmpClient::new(gw)));
                        }
                    }
                    MappingMethod::UpnpIgd => {
                        if let Some(IpAddr::V4(local)) = local4 {
                            clients.push(Arc::new(UpnpClient::new(
                                local,
                                SSDP_V4,
                                self.tag.clone(),
                                Arc::clone(&self.reclaim),
                            )));
                        }
                    }
                }
            }
            // Classes only: the gateway and local addresses stay out of logs.
            tracing::debug!(
                gateway_known = gw4.is_some(),
                local_known = local4.is_some(),
                clients = clients.len(),
                "port mapping: discovered"
            );
            let d = Discovered {
                clients,
                network: network_id(gw4, local4),
            };
            *self.cache.lock_recover() = Some((gw4, local4, d.clone()));
            d
        })
    }
}
