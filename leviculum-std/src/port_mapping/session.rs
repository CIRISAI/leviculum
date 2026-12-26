//! +ciris (gap 1): one router mapping per direct-link session socket.
//!
//! [`SessionPortMapper::map`] starts a task that asks the gateway for the
//! socket's port (PCP, then NAT-PMP, then UPnP-IGD, minus the methods this
//! network is known not to answer), renews the lease at half-life while the
//! [`SessionMapping`] handle lives, and deletes the mapping when the handle
//! is dropped. The driver waits for the first answer only as long as its
//! probe allows ([`SessionMapping::external_by`]); a mapping that comes later
//! is held and deleted with the rest of the session.
//!
//! What a network answered is remembered ([`MethodMemory`]): the method that
//! worked goes first next time, and one that stayed silent is skipped for a
//! while, so after the first session a mapping costs one round trip to the
//! router, and a network with no gateway costs nothing.

use std::collections::HashMap;
use std::net::{IpAddr, SocketAddr};
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use tokio::sync::watch;
use tokio::time::Instant;

use super::engine::{
    renew_after, timed_within, Discover, Lease, MapError, MapRequest, MappingClient, NamedGateway,
    PortKey, OP_TIMEOUT,
};
use super::{netinfo, FailReason, MappingMethod, MappingProtocol, PunchPortMapStats};
use crate::sync_ext::MutexRecover;

/// The lease asked for. A session's mapping is renewed at half-life for as
/// long as the direct interface lives, so a short lease bounds what a crash
/// leaves open without costing more than one request every ten minutes.
pub(crate) const SESSION_LEASE_SECS: u32 = 1_200;
/// How long a method that went unanswered on a network is skipped.
const SILENT_TTL: Duration = Duration::from_secs(600);
/// How long a network whose router sits behind another NAT is not asked
/// again: its mappings open nothing.
const CGNAT_TTL: Duration = Duration::from_secs(6 * 3600);
/// The bound on deleting every live mapping at a clean stop.
pub(crate) const STOP_BOUND: Duration = Duration::from_secs(5);
/// The bound on one delete when a session ends.
const UNMAP_BOUND: Duration = Duration::from_secs(4);

/// Where one session's mapping stands.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapPhase {
    /// Asking the gateway.
    Asking,
    /// The router forwards `external` to the socket.
    Mapped {
        external: SocketAddr,
        method: MappingMethod,
    },
    /// No gateway answered any method.
    NoGateway,
    /// A gateway answered and refused.
    Refused(FailReason),
    /// The router's external address is not public: deleted again.
    Cgnat,
    /// A held mapping was lost (renewal failed past the lease, or the
    /// network changed).
    Lost,
    /// The mapping was deleted (or never made) because the session ended.
    Ended,
}

impl MapPhase {
    /// No further answer comes: the wait for one can stop.
    fn settled(&self) -> bool {
        !matches!(self, MapPhase::Asking)
    }
}

/// +ciris: the host's switch for punch port mapping, shared by the node and
/// each run's event loop: a user's yes or no holds at once, not at the next
/// start.
#[derive(Debug, Default)]
pub(crate) struct Switch {
    on: AtomicBool,
    changed: tokio::sync::Notify,
    /// +ciris (leviculum#125): the gateway the host names, in the config or
    /// since. The listeners' mapping goes by it too.
    gateway: watch::Sender<Option<IpAddr>>,
}

impl Switch {
    pub(crate) fn new(on: bool) -> Self {
        Switch {
            on: AtomicBool::new(on),
            ..Default::default()
        }
    }

    pub(crate) fn on(&self) -> bool {
        self.on.load(Ordering::Acquire)
    }

    /// Set it, and wake the event loop when that changed anything.
    pub(crate) fn set(&self, on: bool) {
        if self.on.swap(on, Ordering::AcqRel) != on {
            self.changed.notify_one();
        }
    }

    /// Resolves once per change; one made before the wait is not lost.
    pub(crate) async fn changed(&self) {
        self.changed.notified().await;
    }

    /// Name the gateway, and wake whoever holds a mapping when that is
    /// another than before. Says whether it is.
    pub(crate) fn name_gateway(&self, gateway: Option<IpAddr>) -> bool {
        self.gateway.send_if_modified(|named| {
            let changed = *named != gateway;
            *named = gateway;
            changed
        })
    }

    pub(crate) fn named_gateway(&self) -> NamedGateway {
        NamedGateway::of(&self.gateway)
    }
}

/// The counters, shared by the mapper, its tasks and the direct-link
/// runtime.
#[derive(Debug, Default)]
pub(crate) struct Counters {
    pub(crate) enabled: AtomicBool,
    pub(crate) attempts: AtomicU64,
    pub(crate) mapped_pcp: AtomicU64,
    pub(crate) mapped_nat_pmp: AtomicU64,
    pub(crate) mapped_upnp: AtomicU64,
    pub(crate) no_gateway: AtomicU64,
    pub(crate) refused: AtomicU64,
    pub(crate) cgnat: AtomicU64,
    pub(crate) late: AtomicU64,
    pub(crate) renewed: AtomicU64,
    pub(crate) lost: AtomicU64,
    pub(crate) removed: AtomicU64,
    pub(crate) remove_failed: AtomicU64,
    pub(crate) held: AtomicU64,
    pub(crate) advertised: AtomicU64,
    pub(crate) peer_reachable: AtomicU64,
    pub(crate) reversal_dial: AtomicU64,
    pub(crate) reversal_listen: AtomicU64,
    pub(crate) path_on_reachable: AtomicU64,
    pub(crate) reversal_heard_in_hold: AtomicU64,
    /// Read from the clients' reclaim when a snapshot is taken.
    #[cfg_attr(not(feature = "port-mapping"), allow(dead_code))]
    pub(crate) reclaim: Arc<ReclaimCount>,
}

/// The stale mappings the reclaim deleted (the clients' own counter, seen
/// here without the feature's types).
#[derive(Debug, Default)]
pub(crate) struct ReclaimCount(pub(crate) AtomicU64);

impl Counters {
    pub(crate) fn bump(c: &AtomicU64) {
        c.fetch_add(1, Ordering::Relaxed);
    }

    pub(crate) fn snapshot(&self) -> PunchPortMapStats {
        let r = |c: &AtomicU64| c.load(Ordering::Relaxed);
        PunchPortMapStats {
            enabled: self.enabled.load(Ordering::Relaxed),
            attempts: r(&self.attempts),
            mapped_pcp: r(&self.mapped_pcp),
            mapped_nat_pmp: r(&self.mapped_nat_pmp),
            mapped_upnp: r(&self.mapped_upnp),
            no_gateway: r(&self.no_gateway),
            refused: r(&self.refused),
            cgnat: r(&self.cgnat),
            late: r(&self.late),
            renewed: r(&self.renewed),
            lost: r(&self.lost),
            removed: r(&self.removed),
            remove_failed: r(&self.remove_failed),
            reclaimed_stale: r(&self.reclaim.0),
            held: r(&self.held),
            advertised: r(&self.advertised),
            peer_reachable: r(&self.peer_reachable),
            reversal_dial: r(&self.reversal_dial),
            reversal_listen: r(&self.reversal_listen),
            path_on_reachable: r(&self.path_on_reachable),
            reversal_heard_in_hold: r(&self.reversal_heard_in_hold),
        }
    }

    fn mapped(&self, method: MappingMethod) {
        Counters::bump(match method {
            MappingMethod::Pcp => &self.mapped_pcp,
            MappingMethod::NatPmp => &self.mapped_nat_pmp,
            MappingMethod::UpnpIgd => &self.mapped_upnp,
        });
    }
}

/// What each network answered, by method: the one that granted goes first,
/// a silent one is skipped for [`SILENT_TTL`], and a network behind another
/// NAT is not asked for [`CGNAT_TTL`].
#[derive(Debug, Default)]
pub(crate) struct MethodMemory {
    worked: HashMap<u64, MappingMethod>,
    silent: HashMap<(u64, MappingMethod), Instant>,
    cgnat: HashMap<u64, Instant>,
}

impl MethodMemory {
    /// The clients to ask on `network`, in order.
    fn order(
        &mut self,
        network: u64,
        clients: &[Arc<dyn MappingClient>],
        now: Instant,
    ) -> Vec<Arc<dyn MappingClient>> {
        self.silent.retain(|_, until| *until > now);
        self.cgnat.retain(|_, until| *until > now);
        if self.cgnat.contains_key(&network) {
            return Vec::new();
        }
        let mut out: Vec<Arc<dyn MappingClient>> = clients
            .iter()
            .filter(|c| !self.silent.contains_key(&(network, c.method())))
            .cloned()
            .collect();
        if let Some(best) = self.worked.get(&network) {
            if let Some(i) = out.iter().position(|c| c.method() == *best) {
                let c = out.remove(i);
                out.insert(0, c);
            }
        }
        out
    }

    fn silent(&mut self, network: u64, method: MappingMethod, now: Instant) {
        if self.worked.get(&network) == Some(&method) {
            self.worked.remove(&network);
        }
        self.silent.insert((network, method), now + SILENT_TTL);
    }

    fn worked(&mut self, network: u64, method: MappingMethod) {
        self.silent.remove(&(network, method));
        self.worked.insert(network, method);
    }

    fn cgnat(&mut self, network: u64, now: Instant) {
        self.cgnat.insert(network, now + CGNAT_TTL);
    }
}

struct Live {
    stop: watch::Sender<bool>,
    task: tokio::task::JoinHandle<()>,
}

/// The runtime's mapper: one per node run, shared by its sessions.
pub(crate) struct SessionPortMapper {
    discover: Arc<dyn Discover>,
    lease_secs: u32,
    memory: Arc<Mutex<MethodMemory>>,
    counters: Arc<Counters>,
    live: Arc<Mutex<HashMap<u64, Live>>>,
    next: AtomicU64,
}

/// One session's mapping. Dropping it deletes the mapping (in the
/// background, bounded).
pub(crate) struct SessionMapping {
    watch: MapWatch,
    stop: watch::Sender<bool>,
}

/// A view of one session's mapping, for the probe task to wait on.
#[derive(Clone)]
pub(crate) struct MapWatch {
    rx: watch::Receiver<MapPhase>,
}

impl SessionPortMapper {
    pub(crate) fn new(discover: Arc<dyn Discover>, counters: Arc<Counters>) -> Self {
        SessionPortMapper {
            discover,
            lease_secs: SESSION_LEASE_SECS,
            memory: Arc::default(),
            counters,
            live: Arc::default(),
            next: AtomicU64::new(1),
        }
    }

    #[cfg(test)]
    pub(crate) fn with_lease(mut self, secs: u32) -> Self {
        self.lease_secs = secs;
        self
    }

    /// Ask the router to forward UDP `internal_port` to this host.
    pub(crate) fn map(&self, internal_port: u16) -> SessionMapping {
        Counters::bump(&self.counters.attempts);
        let id = self.next.fetch_add(1, Ordering::Relaxed);
        let (tx, rx) = watch::channel(MapPhase::Asking);
        let (stop, stop_rx) = watch::channel(false);
        let job = Job {
            key: PortKey {
                protocol: MappingProtocol::Udp,
                internal_port,
                v6: false,
            },
            lease_secs: self.lease_secs,
            discover: Arc::clone(&self.discover),
            gateway: self.discover.named_gateway(),
            memory: Arc::clone(&self.memory),
            counters: Arc::clone(&self.counters),
            tx,
            stop: stop_rx,
        };
        let live = Arc::clone(&self.live);
        let task = tokio::spawn(async move {
            job.run().await;
            live.lock_recover().remove(&id);
        });
        self.live.lock_recover().insert(
            id,
            Live {
                stop: stop.clone(),
                task,
            },
        );
        SessionMapping {
            watch: MapWatch { rx },
            stop,
        }
    }

    /// The clean stop: delete every live mapping, waiting at most `bound`.
    pub(crate) async fn shutdown(&self, bound: Duration) {
        let tasks: Vec<tokio::task::JoinHandle<()>> = {
            let mut live = self.live.lock_recover();
            live.drain()
                .map(|(_, l)| {
                    let _ = l.stop.send(true);
                    l.task
                })
                .collect()
        };
        if tasks.is_empty() {
            return;
        }
        let all = async {
            for t in tasks {
                let _ = t.await;
            }
        };
        if tokio::time::timeout(bound, all).await.is_err() {
            tracing::debug!("port mapping: the stop's deletes ran past their bound");
        }
    }

    #[cfg(test)]
    pub(crate) fn counters(&self) -> &Arc<Counters> {
        &self.counters
    }
}

impl SessionMapping {
    /// See [`MapWatch::external_by`].
    #[cfg(test)]
    pub(crate) async fn external_by(&mut self, deadline: Instant) -> Option<SocketAddr> {
        self.watch.external_by(deadline).await
    }

    /// The phase now.
    #[cfg(test)]
    pub(crate) fn phase(&self) -> MapPhase {
        self.watch.phase()
    }

    /// A view to wait on elsewhere.
    pub(crate) fn watch(&self) -> MapWatch {
        self.watch.clone()
    }
}

impl MapWatch {
    /// The external address, once the router mapped the socket, waiting no
    /// later than `deadline`. `None`: no mapping (yet, or at all). A
    /// mapping that comes after is still held, and deleted with the
    /// session.
    pub(crate) async fn external_by(&mut self, deadline: Instant) -> Option<SocketAddr> {
        let settled = tokio::time::timeout_at(deadline, self.rx.wait_for(MapPhase::settled)).await;
        match settled {
            Ok(Ok(phase)) => match &*phase {
                MapPhase::Mapped { external, .. } => Some(*external),
                _ => None,
            },
            Ok(Err(_)) => None,
            Err(_) => None,
        }
    }

    /// The phase now.
    pub(crate) fn phase(&self) -> MapPhase {
        self.rx.borrow().clone()
    }
}

impl Drop for SessionMapping {
    fn drop(&mut self) {
        // The task deletes the mapping and leaves `live` itself; a stop
        // that already drained `live` waits for it there.
        let _ = self.stop.send(true);
    }
}

struct Job {
    key: PortKey,
    lease_secs: u32,
    discover: Arc<dyn Discover>,
    gateway: NamedGateway,
    memory: Arc<Mutex<MethodMemory>>,
    counters: Arc<Counters>,
    tx: watch::Sender<MapPhase>,
    stop: watch::Receiver<bool>,
}

impl Job {
    /// The handle was dropped, or the stop asked for.
    fn stopping(&self) -> bool {
        *self.stop.borrow() || self.stop.has_changed().is_err()
    }

    async fn run(mut self) {
        let Some((client, lease, network)) = self.acquire().await else {
            return;
        };
        self.hold(client, lease, network).await;
    }

    /// Ask each method in turn. A grant made after the handle was dropped
    /// is deleted at once: a request in flight is never abandoned, so the
    /// router is never left with a mapping this node does not know of.
    async fn acquire(&mut self) -> Option<(Arc<dyn MappingClient>, Lease, u64)> {
        let found = self.discover.discover().await;
        let network = found.network;
        let clients = self
            .memory
            .lock_recover()
            .order(network, &found.clients, Instant::now());
        let req = MapRequest {
            key: self.key,
            lease_secs: self.lease_secs,
            external_port: self.key.internal_port,
        };
        let mut refused: Option<FailReason> = None;
        for client in clients {
            if self.stopping() {
                break;
            }
            let method = client.method();
            match timed_within(OP_TIMEOUT, client.map(&req)).await {
                Ok(lease) => {
                    if netinfo::non_public_reason(lease.external.ip()).is_some() {
                        tracing::debug!(
                            method = method.as_str(),
                            "port mapping: the router is behind another NAT; deleting the mapping"
                        );
                        let _ = timed_within(UNMAP_BOUND, client.unmap(self.key, &lease)).await;
                        self.memory.lock_recover().cgnat(network, Instant::now());
                        Counters::bump(&self.counters.cgnat);
                        let _ = self.tx.send(MapPhase::Cgnat);
                        return None;
                    }
                    self.memory.lock_recover().worked(network, method);
                    self.counters.mapped(method);
                    if self.stopping() {
                        self.release(&client, &lease).await;
                        return None;
                    }
                    if lease.lifetime_secs == 0 {
                        tracing::debug!(
                            "port mapping: the router grants only permanent UPnP mappings; \
                             a crash leaves this one until the next start reclaims it"
                        );
                    }
                    self.counters.held.fetch_add(1, Ordering::Relaxed);
                    tracing::debug!(
                        method = method.as_str(),
                        port_differs = lease.external.port() != self.key.internal_port,
                        "port mapping: the session socket is mapped"
                    );
                    let _ = self.tx.send(MapPhase::Mapped {
                        external: lease.external,
                        method,
                    });
                    return Some((client, lease, network));
                }
                Err(MapError::Unsupported(_, why)) => {
                    tracing::debug!(method = method.as_str(), "port mapping: unavailable: {why}");
                    self.memory
                        .lock_recover()
                        .silent(network, method, Instant::now());
                }
                Err(err @ MapError::Refused(..)) => {
                    tracing::debug!(
                        method = method.as_str(),
                        "port mapping: refused: {}",
                        err.detail()
                    );
                    refused.get_or_insert(err.cause());
                }
            }
        }
        let phase = match refused {
            Some(cause) => {
                Counters::bump(&self.counters.refused);
                MapPhase::Refused(cause)
            }
            None if self.stopping() => MapPhase::Ended,
            None => {
                Counters::bump(&self.counters.no_gateway);
                MapPhase::NoGateway
            }
        };
        let _ = self.tx.send(phase);
        None
    }

    /// Renew at half-life until the handle goes, then delete.
    async fn hold(&mut self, client: Arc<dyn MappingClient>, mut lease: Lease, network: u64) {
        let mut expires = (lease.lifetime_secs > 0)
            .then(|| Instant::now() + Duration::from_secs(u64::from(lease.lifetime_secs)));
        let mut next = Instant::now() + renew_after(lease.lifetime_secs);
        loop {
            tokio::select! {
                _ = tokio::time::sleep_until(next) => {}
                // +ciris (leviculum#125): the host named another gateway. The
                // look at the network below says whether that moved it.
                () = self.gateway.changed() => {}
                _ = self.stop.changed() => {}
            }
            if self.stopping() {
                self.counters.held.fetch_sub(1, Ordering::Relaxed);
                self.release(&client, &lease).await;
                return;
            }
            // A changed network: the mapping belongs to a router this
            // host no longer sits behind.
            if self.discover.discover().await.network != network {
                self.lost("the network changed");
                return;
            }
            if Instant::now() < next {
                continue;
            }
            let req = MapRequest {
                key: self.key,
                lease_secs: self.lease_secs,
                external_port: lease.external.port(),
            };
            match timed_within(OP_TIMEOUT, client.map(&req)).await {
                Ok(new) if netinfo::non_public_reason(new.external.ip()).is_none() => {
                    Counters::bump(&self.counters.renewed);
                    if new.external != lease.external {
                        // The peer punched the old address; the path, once
                        // up, runs on whatever the router forwards now.
                        tracing::debug!("port mapping: the router moved the session's mapping");
                    }
                    lease = new;
                    expires = (lease.lifetime_secs > 0).then(|| {
                        Instant::now() + Duration::from_secs(u64::from(lease.lifetime_secs))
                    });
                    next = Instant::now() + renew_after(lease.lifetime_secs);
                    let _ = self.tx.send(MapPhase::Mapped {
                        external: lease.external,
                        method: client.method(),
                    });
                }
                Ok(new) => {
                    let _ = timed_within(UNMAP_BOUND, client.unmap(self.key, &new)).await;
                    self.lost("the router's external address is no longer public");
                    return;
                }
                Err(err) => {
                    let now = Instant::now();
                    match expires {
                        Some(exp) if now < exp => {
                            let left = exp - now;
                            tracing::debug!(
                                "port mapping: renewing failed ({}); retrying",
                                err.detail()
                            );
                            next = now
                                + (left / 2).clamp(Duration::from_secs(5), Duration::from_secs(60));
                        }
                        _ => {
                            self.lost("a renewal failed past the lease");
                            return;
                        }
                    }
                }
            }
        }
    }

    fn lost(&self, why: &str) {
        tracing::debug!("port mapping: lost the session's mapping: {why}");
        self.counters.held.fetch_sub(1, Ordering::Relaxed);
        Counters::bump(&self.counters.lost);
        let _ = self.tx.send(MapPhase::Lost);
    }

    async fn release(&self, client: &Arc<dyn MappingClient>, lease: &Lease) {
        match timed_within(UNMAP_BOUND, client.unmap(self.key, lease)).await {
            Ok(()) => Counters::bump(&self.counters.removed),
            Err(err) => {
                Counters::bump(&self.counters.remove_failed);
                tracing::debug!(
                    "port mapping: could not delete the session's mapping ({:?}); it lapses \
                     with its lease",
                    err.cause()
                );
            }
        }
        let _ = self.tx.send(MapPhase::Ended);
    }
}

#[cfg(test)]
mod tests {
    use super::super::engine::{BoxFut, Discovered};
    use super::*;

    /// A scripted client: each `map` pops the next answer (the last one
    /// repeats); `unmap` is counted.
    struct Mock {
        method: MappingMethod,
        answers: Mutex<Vec<Result<Lease, MapError>>>,
        delay: Duration,
        maps: AtomicU64,
        unmaps: AtomicU64,
    }

    impl Mock {
        fn new(method: MappingMethod, answers: Vec<Result<Lease, MapError>>) -> Arc<Self> {
            Arc::new(Mock {
                method,
                answers: Mutex::new(answers),
                delay: Duration::from_millis(5),
                maps: AtomicU64::new(0),
                unmaps: AtomicU64::new(0),
            })
        }
        fn slow(
            method: MappingMethod,
            delay: Duration,
            answer: Result<Lease, MapError>,
        ) -> Arc<Self> {
            Arc::new(Mock {
                method,
                answers: Mutex::new(vec![answer]),
                delay,
                maps: AtomicU64::new(0),
                unmaps: AtomicU64::new(0),
            })
        }
    }

    impl MappingClient for Mock {
        fn v6(&self) -> bool {
            false
        }
        fn method(&self) -> MappingMethod {
            self.method
        }
        fn map<'a>(&'a self, _req: &'a MapRequest) -> BoxFut<'a, Result<Lease, MapError>> {
            Box::pin(async move {
                self.maps.fetch_add(1, Ordering::SeqCst);
                tokio::time::sleep(self.delay).await;
                let mut a = self.answers.lock_recover();
                if a.len() > 1 {
                    a.remove(0)
                } else {
                    a[0].clone()
                }
            })
        }
        fn unmap<'a>(
            &'a self,
            _key: PortKey,
            _lease: &'a Lease,
        ) -> BoxFut<'a, Result<(), MapError>> {
            Box::pin(async move {
                self.unmaps.fetch_add(1, Ordering::SeqCst);
                Ok(())
            })
        }
    }

    struct Fixed {
        clients: Mutex<Vec<Arc<dyn MappingClient>>>,
        network: AtomicU64,
    }

    impl Fixed {
        fn new(clients: Vec<Arc<dyn MappingClient>>) -> Arc<Self> {
            Arc::new(Fixed {
                clients: Mutex::new(clients),
                network: AtomicU64::new(7),
            })
        }
    }

    impl Discover for Fixed {
        fn discover(&self) -> BoxFut<'_, Discovered> {
            Box::pin(async move {
                Discovered {
                    clients: self.clients.lock_recover().clone(),
                    global_v6: Vec::new(),
                    network: self.network.load(Ordering::SeqCst),
                }
            })
        }
    }

    fn lease(port: u16, secs: u32) -> Result<Lease, MapError> {
        Ok(Lease {
            external: SocketAddr::from(([203, 0, 113, 50], port)),
            lifetime_secs: secs,
        })
    }

    fn silent() -> Result<Lease, MapError> {
        Err(MapError::Unsupported(FailReason::Timeout, "silent".into()))
    }

    fn refused() -> Result<Lease, MapError> {
        Err(MapError::Refused(FailReason::Refused, "no".into()))
    }

    fn mapper(clients: Vec<Arc<dyn MappingClient>>) -> (SessionPortMapper, Arc<Fixed>) {
        let d = Fixed::new(clients);
        let counters = Arc::new(Counters::default());
        (
            SessionPortMapper::new(Arc::clone(&d) as Arc<dyn Discover>, counters),
            d,
        )
    }

    async fn settle() {
        for _ in 0..20 {
            tokio::task::yield_now().await;
        }
    }

    #[tokio::test(start_paused = true)]
    async fn pcp_first_then_nat_pmp_then_upnp_and_the_first_grant_wins() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![silent()]);
        let pmp = Mock::new(MappingMethod::NatPmp, vec![refused()]);
        let upnp = Mock::new(MappingMethod::UpnpIgd, vec![lease(40_000, 1200)]);
        let (m, _) = mapper(vec![pcp.clone(), pmp.clone(), upnp.clone()]);
        let mut s = m.map(40_000);
        let ext = s.external_by(Instant::now() + Duration::from_secs(2)).await;
        assert_eq!(ext, Some(SocketAddr::from(([203, 0, 113, 50], 40_000))));
        assert_eq!(pcp.maps.load(Ordering::SeqCst), 1);
        assert_eq!(pmp.maps.load(Ordering::SeqCst), 1);
        let st = m.counters().snapshot();
        assert_eq!((st.attempts, st.mapped_upnp, st.held), (1, 1, 1));
    }

    #[tokio::test(start_paused = true)]
    async fn the_next_session_skips_the_silent_method_and_asks_the_one_that_worked_first() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![silent()]);
        let pmp = Mock::new(MappingMethod::NatPmp, vec![lease(41_000, 1200)]);
        let (m, _) = mapper(vec![pcp.clone(), pmp.clone()]);
        let mut a = m.map(41_000);
        assert!(a
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        let mut b = m.map(41_001);
        assert!(b
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        assert_eq!(
            pcp.maps.load(Ordering::SeqCst),
            1,
            "PCP asked once, then skipped"
        );
        assert_eq!(pmp.maps.load(Ordering::SeqCst), 2);
    }

    #[tokio::test(start_paused = true)]
    async fn no_gateway_settles_at_once_and_is_counted() {
        let (m, _) = mapper(Vec::new());
        let mut s = m.map(42_000);
        let t0 = Instant::now();
        assert_eq!(s.external_by(t0 + Duration::from_secs(2)).await, None);
        assert!(Instant::now() - t0 < Duration::from_millis(100));
        assert_eq!(s.phase(), MapPhase::NoGateway);
        assert_eq!(m.counters().snapshot().no_gateway, 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_carrier_grade_external_address_is_deleted_and_the_network_not_asked_again() {
        let cg = Mock::new(
            MappingMethod::Pcp,
            vec![Ok(Lease {
                external: SocketAddr::from(([100, 64, 1, 2], 43_000)),
                lifetime_secs: 1200,
            })],
        );
        let (m, _) = mapper(vec![cg.clone()]);
        let mut s = m.map(43_000);
        assert_eq!(
            s.external_by(Instant::now() + Duration::from_secs(2)).await,
            None
        );
        assert_eq!(s.phase(), MapPhase::Cgnat);
        assert_eq!(cg.unmaps.load(Ordering::SeqCst), 1);
        let mut t = m.map(43_001);
        assert_eq!(
            t.external_by(Instant::now() + Duration::from_secs(2)).await,
            None
        );
        assert_eq!(
            cg.maps.load(Ordering::SeqCst),
            1,
            "the CGNAT network is not asked again"
        );
        let st = m.counters().snapshot();
        assert_eq!((st.cgnat, st.held), (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_late_grant_is_held_and_deleted_with_the_session() {
        let slow = Mock::slow(
            MappingMethod::Pcp,
            Duration::from_secs(3),
            lease(44_000, 1200),
        );
        let (m, _) = mapper(vec![slow.clone()]);
        let mut s = m.map(44_000);
        assert_eq!(
            s.external_by(Instant::now() + Duration::from_millis(500))
                .await,
            None
        );
        tokio::time::sleep(Duration::from_secs(4)).await;
        assert!(matches!(s.phase(), MapPhase::Mapped { .. }));
        drop(s);
        settle().await;
        assert_eq!(slow.unmaps.load(Ordering::SeqCst), 1);
        let st = m.counters().snapshot();
        assert_eq!((st.removed, st.held), (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_session_dropped_while_asking_deletes_what_the_router_then_grants() {
        let slow = Mock::slow(
            MappingMethod::Pcp,
            Duration::from_secs(1),
            lease(45_000, 1200),
        );
        let (m, _) = mapper(vec![slow.clone()]);
        let s = m.map(45_000);
        settle().await;
        drop(s);
        tokio::time::sleep(Duration::from_secs(2)).await;
        settle().await;
        assert_eq!(slow.unmaps.load(Ordering::SeqCst), 1);
        assert_eq!(m.counters().snapshot().held, 0);
    }

    #[tokio::test(start_paused = true)]
    async fn the_lease_is_renewed_at_half_life_and_deleted_on_drop() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![lease(46_000, 120)]);
        let (m, _) = mapper(vec![pcp.clone()]);
        let m = m.with_lease(120);
        let mut s = m.map(46_000);
        assert!(s
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        tokio::time::sleep(Duration::from_secs(61)).await;
        settle().await;
        assert_eq!(
            pcp.maps.load(Ordering::SeqCst),
            2,
            "renewed at half of 120 s"
        );
        assert_eq!(m.counters().snapshot().renewed, 1);
        drop(s);
        settle().await;
        assert_eq!(pcp.unmaps.load(Ordering::SeqCst), 1);
    }

    #[tokio::test(start_paused = true)]
    async fn a_renewal_that_fails_past_the_lease_loses_the_mapping() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![lease(47_000, 60), refused()]);
        let (m, _) = mapper(vec![pcp.clone()]);
        let mut s = m.map(47_000);
        assert!(s
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        tokio::time::sleep(Duration::from_secs(70)).await;
        settle().await;
        assert_eq!(s.phase(), MapPhase::Lost);
        let st = m.counters().snapshot();
        assert_eq!((st.lost, st.held), (1, 0));
    }

    #[tokio::test(start_paused = true)]
    async fn a_changed_network_drops_the_held_mapping() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![lease(48_000, 60)]);
        let (m, d) = mapper(vec![pcp.clone()]);
        let mut s = m.map(48_000);
        assert!(s
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        d.network.store(8, Ordering::SeqCst);
        tokio::time::sleep(Duration::from_secs(31)).await;
        settle().await;
        assert_eq!(s.phase(), MapPhase::Lost);
    }

    #[tokio::test(start_paused = true)]
    async fn the_stop_deletes_every_live_mapping() {
        let pcp = Mock::new(MappingMethod::Pcp, vec![lease(49_000, 1200)]);
        let (m, _) = mapper(vec![pcp.clone()]);
        let mut a = m.map(49_000);
        let mut b = m.map(49_001);
        assert!(a
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        assert!(b
            .external_by(Instant::now() + Duration::from_secs(2))
            .await
            .is_some());
        m.shutdown(STOP_BOUND).await;
        assert_eq!(pcp.unmaps.load(Ordering::SeqCst), 2);
        let st = m.counters().snapshot();
        assert_eq!((st.removed, st.held), (2, 0));
        // The handles going later changes nothing.
        drop((a, b));
        settle().await;
        assert_eq!(pcp.unmaps.load(Ordering::SeqCst), 2);
    }

    #[test]
    fn the_memory_orders_the_worked_method_first_and_forgets_silence() {
        let now = Instant::now();
        let clients: Vec<Arc<dyn MappingClient>> = vec![
            Mock::new(MappingMethod::Pcp, vec![silent()]),
            Mock::new(MappingMethod::NatPmp, vec![silent()]),
            Mock::new(MappingMethod::UpnpIgd, vec![silent()]),
        ];
        let mut mem = MethodMemory::default();
        mem.silent(1, MappingMethod::Pcp, now);
        mem.worked(1, MappingMethod::UpnpIgd);
        let order: Vec<_> = mem
            .order(1, &clients, now)
            .iter()
            .map(|c| c.method())
            .collect();
        assert_eq!(order, [MappingMethod::UpnpIgd, MappingMethod::NatPmp]);
        // Another network is unaffected.
        assert_eq!(mem.order(2, &clients, now).len(), 3);
        // Past the TTL PCP is asked again.
        let later = now + SILENT_TTL + Duration::from_secs(1);
        assert_eq!(mem.order(1, &clients, later).len(), 3);
    }
}
