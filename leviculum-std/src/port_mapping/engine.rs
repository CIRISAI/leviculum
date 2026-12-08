//! +ciris (leviculum#101, ported to the 0.34 line for gap 1): the seam
//! between the mapping schedule and the protocols. The protocols sit behind
//! [`MappingClient`], and gateway discovery behind [`Discover`], so the
//! schedule ([`super::session`]) is tested against mocks on tokio's paused
//! clock.
//!
//! On 0.35 this file also holds #101's listener engine. Gap 1 maps only the
//! direct-link session socket, one short-lived entry per session, so only
//! the types and the timing rules are carried over here.

use std::future::Future;
use std::net::SocketAddr;
use std::pin::Pin;
use std::sync::Arc;
use std::time::Duration;

use super::{FailReason, MappingMethod, MappingProtocol};

pub(crate) type BoxFut<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Renew no sooner than this after a grant, whatever the lease.
pub(crate) const MIN_RENEW: Duration = Duration::from_secs(30);
/// How often a permanent (lease 0) UPnP mapping is re-added, so a router
/// that rebooted and forgot it gets it back.
pub(crate) const PERMANENT_RECHECK: Duration = Duration::from_secs(1200);
/// The bound on one request to a gateway. The clients have their own
/// retries; this catches an HTTP exchange that hangs.
pub(crate) const OP_TIMEOUT: Duration = Duration::from_secs(8);

/// One requested mapping's identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub(crate) struct PortKey {
    pub protocol: MappingProtocol,
    pub internal_port: u16,
}

/// What a client is asked for.
#[derive(Debug, Clone)]
pub(crate) struct MapRequest {
    pub key: PortKey,
    pub lease_secs: u32,
    /// The external port to ask for: the one held, on a renewal, else the
    /// internal port. The router may assign another.
    pub external_port: u16,
}

/// What a router granted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct Lease {
    pub external: SocketAddr,
    /// Seconds; `0` is permanent.
    pub lifetime_secs: u32,
}

/// Why a client produced no mapping. Both carry the structured cause and a
/// debug detail with no external address in it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum MapError {
    /// The gateway does not speak this method (no answer, wrong version, no
    /// such service): the next method is tried.
    Unsupported(FailReason, String),
    /// It speaks it and said no.
    Refused(FailReason, String),
}

impl MapError {
    pub(crate) fn cause(&self) -> FailReason {
        match self {
            MapError::Unsupported(c, _) | MapError::Refused(c, _) => *c,
        }
    }
    pub(crate) fn detail(&self) -> &str {
        match self {
            MapError::Unsupported(_, d) | MapError::Refused(_, d) => d,
        }
    }
}

/// One protocol toward one gateway.
pub(crate) trait MappingClient: Send + Sync {
    fn method(&self) -> MappingMethod;
    /// Make the mapping, or renew it when the client already holds it.
    fn map<'a>(&'a self, req: &'a MapRequest) -> BoxFut<'a, Result<Lease, MapError>>;
    /// Delete a mapping this client made.
    fn unmap<'a>(&'a self, key: PortKey, lease: &'a Lease) -> BoxFut<'a, Result<(), MapError>>;
}

/// The clients to try, built from what the host's network looks like now,
/// and the gateway they were built for (so a change of network is seen).
#[derive(Clone)]
pub(crate) struct Discovered {
    pub clients: Vec<Arc<dyn MappingClient>>,
    /// An opaque name of the network the clients serve: a held mapping
    /// whose network changed is gone.
    pub network: u64,
}

/// Finds the gateways. Asked at every acquire and renewal, so a laptop
/// that changed networks is looked at afresh.
pub(crate) trait Discover: Send + Sync {
    fn discover(&self) -> BoxFut<'_, Discovered>;
}

/// When to renew a lease of `secs`: at half-life, as RFC 6886 asks.
pub(crate) fn renew_after(secs: u32) -> Duration {
    if secs == 0 {
        PERMANENT_RECHECK
    } else {
        (Duration::from_secs(u64::from(secs)) / 2).max(MIN_RENEW)
    }
}

/// Bound one client call by `bound`.
pub(crate) async fn timed<T>(
    bound: Duration,
    fut: BoxFut<'_, Result<T, MapError>>,
) -> Result<T, MapError> {
    match tokio::time::timeout(bound, fut).await {
        Ok(r) => r,
        Err(_) => Err(MapError::Unsupported(
            FailReason::Timeout,
            format!("no answer within {} ms", bound.as_millis()),
        )),
    }
}
