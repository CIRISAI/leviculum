//! The node's side of [`crate::interfaces::guard`]: who hears of a blocked
//! address, which packets are held against the neighbour that brought them, and
//! what a host can say and ask (+ciris, leviculum#48).

use std::net::IpAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use leviculum_core::node::NodeEvent;
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;
use tokio::sync::mpsc::{Sender, WeakSender};

use super::{planes, Counter64, PlaneCounters, ReticulumNode, ReticulumNodeBuilder, StdNodeCore};
use crate::interfaces::guard::{
    has_access_code, BlockedAddress, Neighbour, Offence, PeerLimits, Tell,
};
use crate::interfaces::InterfaceStatsMap;
use crate::sync_ext::MutexRecover;

/// Says of each address this node blocks that it is, in the log and to the host.
pub(super) fn teller(
    control: Option<&Sender<NodeEvent>>,
    capacity: usize,
    dropped: Arc<Counter64>,
    counters: Arc<PlaneCounters>,
) -> Tell {
    // Every connection has a hand on this. None of them keeps the plane open.
    let control = control.map(Sender::downgrade);
    Box::new(move |address, reason, time| {
        let seconds = time.as_secs_f64().ceil() as u64;
        tracing::warn!(
            event = "PEER_BLOCKED",
            source = %crate::peer_tag::show_ip(address),
            reason = reason,
            for_s = seconds,
        );
        let Some(control) = control.as_ref().and_then(WeakSender::upgrade) else {
            return;
        };
        let event = NodeEvent::PeerBlocked {
            address,
            reason,
            seconds,
        };
        if planes::try_send(&control, capacity, event).is_err() {
            // Like any event of this plane that found no room.
            counters.control_dropped.fetch_add(1, Ordering::Relaxed);
            dropped.fetch_add(1, Ordering::Relaxed);
        }
    })
}

/// What the event loop finds out about a packet that is the neighbour's own
/// doing.
pub(super) struct Inquiry {
    iface: InterfaceId,
    forged: bool,
    /// With an access code: how many packets had a wrong one before it.
    wrong_codes: Option<u64>,
}

impl Inquiry {
    /// Before the core has the packet. `forged` is whether it announces a
    /// destination that did not sign for it.
    pub(super) fn open(core: &StdNodeCore, iface: InterfaceId, data: &[u8], forged: bool) -> Self {
        Self {
            iface,
            // Who passes one on may be the only one that did not look.
            forged: forged && data.get(1) == Some(&0),
            wrong_codes: has_access_code(data).then(|| core.transport_stats().drops_ifac()),
        }
    }

    /// After the core had it.
    pub(super) fn close(self, core: &StdNodeCore) -> Option<(InterfaceId, Offence)> {
        let wrong_code = self
            .wrong_codes
            .is_some_and(|before| core.transport_stats().drops_ifac() > before);
        let what = match (self.forged, wrong_code) {
            (true, _) => Offence::Forged,
            (false, true) => Offence::AccessCode,
            (false, false) => return None,
        };
        Some((self.iface, what))
    }
}

/// Hold it against whoever is at the other end of that interface.
pub(super) fn blame(interfaces: &InterfaceStatsMap, (iface, what): (InterfaceId, Offence)) {
    let counters = interfaces.lock_recover().get(&iface.0).cloned();
    if let Some(neighbour) = counters.as_ref().and_then(|c| c.neighbour()) {
        neighbour.blame(what, Instant::now());
    }
}

impl ReticulumNode {
    /// What this node takes from its neighbours.
    pub fn peer_limits(&self) -> PeerLimits {
        self.guard.limits()
    }

    /// Set what this node takes from its neighbours. It holds at once, for those
    /// that are there too. Who is blocked stays so.
    pub fn set_peer_limits(&self, limits: PeerLimits) {
        self.guard.set_limits(limits);
    }

    /// Take nothing from an address, for so long or until
    /// [`unblock_address`](Self::unblock_address): no connection at a TCP or a
    /// WebSocket server of this node, no packet over UDP, no direct path. What is
    /// there ends. A link on a direct path goes back to the way it came. An IPv6
    /// address stands for its /64, and a link-local one for itself. What was said
    /// about the address before no longer holds.
    ///
    /// This node forgets it when it ends. It says nothing about connections that
    /// this node makes itself.
    ///
    /// An address is often a whole household, or a mobile carrier's customers in
    /// one town. A person is better blocked by
    /// [`block_identity`](Self::block_identity).
    pub fn block_address(&self, address: IpAddr, time: Option<Duration>) {
        self.guard.block(address, time, Instant::now());
    }

    /// Take what comes from an address again, whether the host blocked it or this
    /// node did. `false` if nobody had.
    pub fn unblock_address(&self, address: IpAddr) -> bool {
        self.guard.unblock(address, Instant::now())
    }

    /// Every address that is blocked now. The ones this node blocks by itself
    /// also arrive as [`NodeEvent::PeerBlocked`].
    pub fn blocked_addresses(&self) -> Vec<BlockedAddress> {
        self.guard.blocked(Instant::now())
    }

    /// Say that the host knows who is at an address, for so long or until
    /// [`unvouch_for_address`](Self::unvouch_for_address). At the TCP and WebSocket
    /// servers of this node
    ///
    /// - this node does not block the address by itself, and has forgotten what
    ///   there was against it,
    /// - it holds four times as many connections as anybody else may, and connects
    ///   four times as often, and
    /// - when a server is full it takes the place of a stranger: of a connection that
    ///   never said anything, or the youngest one from where the most come.
    ///
    /// What it may send stays limited ([`PeerLimits`]), and a flood from there is
    /// paused: somebody else may have the same address. What the host said about the
    /// address before no longer holds, [`block_address`](Self::block_address)
    /// included. An IPv6 address stands for its /64, and a link-local one for itself.
    /// This node forgets it when it ends. At a server with `block_peers = no` an
    /// address is nobody in particular, and this changes nothing.
    pub fn vouch_for_address(&self, address: IpAddr, time: Option<Duration>) {
        self.guard.vouch(address, time, Instant::now());
    }

    /// [`vouch_for_address`](Self::vouch_for_address), for the address at the other
    /// end of a link: a host knows somebody by their identity and seldom by where
    /// they are. Takes the core lock.
    ///
    /// `false`, and nothing is different, if there is no such link, a relay is in
    /// between, or its medium has no addresses. The same if the address may be that
    /// of many, for this would let them all in: a private one, unless
    /// [`PeerLimits::private_addresses`] says that each is one neighbour, or that of
    /// a proxy, at a server with `block_peers = no`.
    ///
    /// Whether a relay is in between is known from the packets, and a relay that
    /// says that it is none gets this for itself.
    pub fn vouch_for_link(&self, link_id: &LinkId, time: Option<Duration>) -> bool {
        let neighbour = self.inner.lock_recover().link_neighbour(link_id);
        let address = neighbour.and_then(|interface| {
            let interfaces = self.iface_stats_map.lock_recover();
            let interface = interfaces.get(&interface)?;
            let neighbour = interface.neighbour();
            let of_many = neighbour.is_some_and(Neighbour::has_everybodys_address);
            let address = interface.remote.get()?.ip();
            let is_one = !of_many && self.guard.limits().is_one_neighbour(address);
            is_one.then_some(address)
        });
        if let Some(address) = address {
            self.vouch_for_address(address, time);
        }
        address.is_some()
    }

    /// Whether the host had vouched for the address. It does not any more, and the
    /// address is anybody's again.
    pub fn unvouch_for_address(&self, address: IpAddr) -> bool {
        self.guard.unvouch(address, Instant::now())
    }

    /// Every address that the host vouches for, and for how long it still does:
    /// `None` is until it says otherwise.
    pub fn vouched_addresses(&self) -> Vec<(IpAddr, Option<Duration>)> {
        self.guard.vouched(Instant::now())
    }

    /// Take no announce from an identity, forget the paths to its destinations,
    /// and close each link on which it says who it is: for so long, or until
    /// [`unblock_identity`](Self::unblock_identity). What was said about the
    /// identity before no longer holds.
    ///
    /// This is what the reference calls a blackholed identity. A link on which it
    /// already said so stays; [`close_link`](Self::close_link) ends that. This
    /// node forgets it when it ends. Takes the core lock.
    pub fn block_identity(&self, identity_hash: [u8; 16], time: Option<Duration>) {
        let until = time.map(|time| {
            let now = SystemTime::now().duration_since(UNIX_EPOCH);
            now.unwrap_or_default().saturating_add(time).as_secs_f64()
        });
        let mut core = self.inner.lock_recover();
        core.unblackhole_identity(&identity_hash);
        core.blackhole_identity(identity_hash, until, None);
    }

    /// Whether the identity was blocked. It is not any more. Takes the core lock.
    pub fn unblock_identity(&self, identity_hash: &[u8; 16]) -> bool {
        self.inner
            .lock_recover()
            .unblackhole_identity(identity_hash)
    }

    /// The identities that are blocked now. Takes the core lock.
    pub fn blocked_identities(&self) -> Vec<[u8; 16]> {
        let core = self.inner.lock_recover();
        core.blackholed_identities().keys().copied().collect()
    }
}

impl ReticulumNodeBuilder {
    /// What the node takes from its neighbours, instead of what the config says or
    /// the default ([`PeerLimits`]).
    pub fn peer_limits(mut self, limits: PeerLimits) -> Self {
        self.peer_limits_explicit = Some(limits);
        self
    }

    /// How many connections one address may have at once at each TCP and
    /// WebSocket server of this node that was not told a number of its own
    /// ([`InterfaceConfig::max_connections_per_source`]). It is 16 unless said
    /// otherwise, too few for an office behind one address. With 0 there is no
    /// limit, and no address is blocked for what comes from there.
    ///
    /// [`InterfaceConfig::max_connections_per_source`]: crate::config::InterfaceConfig::max_connections_per_source
    pub fn max_connections_per_source(mut self, most: usize) -> Self {
        self.connections_per_source = Some(most);
        self
    }
}

#[cfg(test)]
mod tests {
    use tokio::sync::mpsc;

    use super::*;

    /// The host hears of an address that was blocked. One that is behind misses
    /// some, and that is counted as for every other event. The rest of the plane is
    /// for what a stranger cannot raise.
    #[test]
    fn a_host_that_is_behind_misses_blocks_and_can_see_that() {
        const CAPACITY: usize = 4;
        let (control, mut hears) = mpsc::channel(planes::control_room(CAPACITY));
        let dropped = Arc::new(Counter64::new(0));
        let counters = Arc::new(PlaneCounters::default());
        let tells = |control: Option<Sender<NodeEvent>>| {
            let (dropped, counters) = (Arc::clone(&dropped), Arc::clone(&counters));
            teller(control.as_ref(), CAPACITY, dropped, counters)
        };
        let tell = tells(Some(control.clone()));
        for n in 0..7 {
            tell(
                [192, 0, 2, n].into(),
                "flood",
                Duration::from_millis(600_100),
            );
        }
        let lost = || {
            let of_the_plane = counters.control_dropped.load(Ordering::Relaxed);
            (dropped.load(Ordering::Relaxed), of_the_plane)
        };
        assert_eq!(lost(), (3, 3));
        let heard = std::iter::from_fn(|| hears.try_recv().ok()).map(|event| match event {
            NodeEvent::PeerBlocked {
                address,
                reason: "flood",
                seconds: 601,
            } => address,
            other => panic!("{other:?}"),
        });
        let first = (0..4).map(|n| IpAddr::from([192, 0, 2, n]));
        assert_eq!(Vec::from_iter(heard), Vec::from_iter(first));

        // It keeps no plane open, and needs none.
        drop(control);
        tell([192, 0, 2, 8].into(), "flood", Duration::ZERO);
        let closed = mpsc::error::TryRecvError::Disconnected;
        assert_eq!(hears.try_recv().unwrap_err(), closed);
        tells(None)([192, 0, 2, 9].into(), "flood", Duration::ZERO);
        assert_eq!(lost(), (3, 3));
    }
}
