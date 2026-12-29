//! Steering a link through a chosen relay (+ciris, leviculum#91, #92); see
//! [`leviculum_core::node::NodeCore::connect_via`].

use std::time::Duration;

use leviculum_core::forward_meter::{AdmissionHook, ForwardDecision, ForwardedLink};
use leviculum_core::relay_routes::RelayRoute;
use leviculum_core::{DestinationHash, LinkId};

use super::connect_toward::as_budget;
use super::host_rule::ask_host;
use super::{dispatch_committed, LinkHandle, ReticulumNode};
use crate::error::Error;
use crate::sync_ext::MutexRecover;

impl ReticulumNode {
    /// The relays `dest` has been heard through, freshest first: the
    /// candidates [`connect_via`](Self::connect_via) can route by. Rows a
    /// live `connect_via` link uses are kept; otherwise distinct interfaces
    /// are kept before fresh rows. Takes the core lock.
    pub fn relay_routes(&self, dest: &DestinationHash) -> Vec<RelayRoute> {
        self.inner.lock_recover().relay_routes(dest)
    }

    /// Size the relay table: relays kept per destination (default 4) and
    /// destinations kept (default 1024). Either 0 turns it off. Takes the
    /// core lock.
    pub fn set_relay_route_bounds(&self, per_destination: usize, destinations: usize) {
        self.inner
            .lock_recover()
            .set_relay_route_bounds(per_destination, destinations);
    }

    /// Ask for a path to `dest` on one interface only (leviculum#92), so a
    /// single relay behind it can answer and no other interface hears the
    /// request. An answer through a relay arrives as
    /// [`NodeEvent::RelayRouteLearned`](crate::NodeEvent::RelayRouteLearned);
    /// there is no explicit "no". Not throttled: pace repeats yourself.
    /// Takes the core lock.
    pub async fn request_path_on(
        &self,
        dest: &DestinationHash,
        interface_index: usize,
    ) -> Result<(), Error> {
        dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let output = self
                .inner
                .lock_recover()
                .request_path_on(dest, interface_index);
            Ok(((), output))
        })
        .await
    }

    /// Open a link to `dest` through `relay` (leviculum#91), on the
    /// interface the relay was heard on, for every request attempt. Two
    /// links to one destination through different relays can be up at once.
    ///
    /// `establish_timeout` is the budget for this relay: one attempt that
    /// long and no retry, so a relay that silently drops the request fails
    /// in time for the caller to try the next. `None`: the hop-scaled
    /// timeout and retries, all through `relay`.
    ///
    /// # Errors
    /// [`Error::NoRouteViaRelay`] when `dest` has no live row for `relay`
    /// (see [`relay_routes`](Self::relay_routes),
    /// [`request_path_on`](Self::request_path_on)) or its line is down;
    /// otherwise as
    /// [`connect`](Self::connect). Takes the core lock.
    pub async fn connect_via(
        &self,
        dest: &DestinationHash,
        dest_signing_key: &[u8; 32],
        relay: [u8; 16],
        establish_timeout: Option<Duration>,
    ) -> Result<LinkHandle, Error> {
        self.dial_by_a_chosen_way(|core| {
            let budget = establish_timeout.map(as_budget);
            Ok(core.connect_via(*dest, dest_signing_key, relay, budget)?)
        })
        .await
    }
}

/// +ciris (leviculum#93): what this transport node forwards for others.
impl ReticulumNode {
    /// Set (or clear) the rule that admits or refuses each link request this
    /// node would forward for others, with optional per-link byte and packet
    /// rate caps. It runs inside packet processing with the core lock held:
    /// decide from the request and your own state, never call the node.
    /// A panic in it refuses the request and is logged as `HOST_RULE_PANICKED`;
    /// more than [`PROCESSOR_TICK_BUDGET`](super::PROCESSOR_TICK_BUDGET) is
    /// logged as `HOST_RULE_OVER_BUDGET`. Takes the core lock.
    pub fn set_forward_admission(&self, hook: Option<AdmissionHook>) {
        let hook = hook.map(|mut hook| -> AdmissionHook {
            Box::new(move |request| {
                let link = LinkId::new(request.link_id);
                let no = ForwardDecision::Refuse;
                ask_host("forward_admission", &link, no, || hook(request))
            })
        });
        self.inner.lock_recover().set_forward_admission(hook);
    }

    /// Decide anew about a link this node forwards: `Refuse` ends it, `Admit`
    /// gives it other caps or lets it go on. False if it forwards no such link,
    /// and links of programs that share this instance are not among them.
    ///
    /// Its two ends are not told, for a relay has no key of the link. They find
    /// out when nothing comes any more, after 10 s to 12 minutes; a host that
    /// can reach them tells them itself. The request that began the link is
    /// refused if it comes again, and a new one goes to the admission rule.
    /// Takes the core lock.
    pub fn set_forwarded_link(&self, link: &LinkId, decision: ForwardDecision) -> bool {
        self.inner.lock_recover().set_forwarded_link(link, decision)
    }

    /// Every link this node forwards: bytes and packets each way, drops over
    /// a cap, when admitted and last used. An ended one is listed until nothing
    /// has come through for 15 minutes. Takes the core lock.
    pub fn forwarded_links(&self) -> Vec<ForwardedLink> {
        self.inner.lock_recover().forwarded_links()
    }

    /// Link requests the admission rule refused so far. Takes the core lock.
    pub fn forward_refusals(&self) -> u64 {
        self.inner.lock_recover().forward_refusals()
    }
}
