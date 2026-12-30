//! The egress scheduler's public face on [`ReticulumNode`] (+ciris; see
//! [`crate::egress`] and `docs/egress-scheduler.md`).

use std::time::Duration;

use leviculum_core::LinkId;

use super::{ReticulumNode, ReticulumNodeBuilder};
use crate::egress::{EgressClass, EgressDepth, EgressFloor, EgressStats, MediaKind};
use crate::sync_ext::MutexRecover;

impl ReticulumNodeBuilder {
    /// How TCP finds out how fast it may send, on every TCP and WebSocket
    /// connection of the node that was not told otherwise
    /// ([`InterfaceConfig::tcp_congestion_control`]), by the kernel's name for
    /// it. Unless said, it is what the system does.
    ///
    /// For calls `cubic` is better than `bbr`, which is the system's on some
    /// servers. With `bbr` a connection is nearly still for 0.2 s about every
    /// ten seconds, and beside somebody else's upload it gets little. A file
    /// over a long line that loses packets is far faster with `bbr`.
    ///
    /// On Linux only. One that the kernel does not have, or not for this user,
    /// is left out, and the log has a warning.
    ///
    /// [`InterfaceConfig::tcp_congestion_control`]: crate::config::InterfaceConfig::tcp_congestion_control
    pub fn tcp_congestion_control(mut self, name: impl Into<String>) -> Self {
        self.tcp_congestion_control = Some(name.into());
        self
    }
}

impl ReticulumNode {
    /// Pace everything this node sends on its network interfaces at
    /// `rate_bps` bits per second. `None`, as in the beginning: packets leave
    /// as fast as the interfaces take them, unless the node finds out what its
    /// uplink takes ([`Self::find_egress_rate`]).
    ///
    /// The rate counts the frames as handed to the interfaces (IFAC
    /// included; HDLC, IP, UDP and TCP overhead not), so nine tenths of what
    /// the uplink takes is right: a rate that is too high does nothing. One
    /// below [`crate::egress::MIN_RATE_BPS`] is raised to it. Takes effect at
    /// once, for what is already queued too, and can be taken back at any time.
    pub fn set_egress_rate(&self, rate_bps: Option<u64>) {
        self.egress.set_rate(rate_bps);
    }

    /// Whether the node finds out what its uplink takes while nobody says it
    /// ([`Self::set_egress_rate`]). It does not unless this is called with `true`
    /// (leviculum#138).
    ///
    /// Bulk streams show how long their packets stood in a queue on the way.
    /// Where those to several peers did at once, that was the uplink, and what
    /// it let through is how much it takes. From then on the node sends a
    /// little less, so that what waits does so where its importance counts, and
    /// tries now and then whether it takes more. Peers in the same network are
    /// left out: what goes to them does not go through the uplink.
    ///
    /// If somebody else sends through the same line, the node sees that by a
    /// burst of packets, and gives way to them no more than without a rate.
    pub fn find_egress_rate(&self, find: bool) {
        self.egress.may_find_rate(find);
    }

    /// The pacing rate, bits per second, said or found out; `None` = unpaced.
    /// One that was found out is the usual one: for moments the node sends more
    /// than that, to try whether the uplink takes it, or less, until a queue is
    /// gone.
    pub fn egress_rate(&self) -> Option<u64> {
        self.egress.rate()
    }

    /// What the egress queue holds now: per class, the queued bytes and
    /// packets and the age of the oldest packet. Allocates nothing.
    pub fn egress_depth(&self) -> EgressDepth {
        self.egress.depth()
    }

    /// Cumulative egress counters per class (sent, dropped by age,
    /// refused). Allocates nothing.
    pub fn egress_stats(&self) -> EgressStats {
        self.egress.stats()
    }

    /// Schedule a link's Control frames (Channel messages, requests,
    /// responses) as `class`, or with `None` as Control again. With
    /// [`EgressClass::Audio`] or [`EgressClass::Video`] the link's
    /// datagrams default to that kind too. Proofs, link setup and resource
    /// frames keep their own class, and a frame moved this way is never
    /// dropped by age: only a datagram is. Nothing changes on the wire.
    ///
    /// The hint is forgotten when the link closes. Takes the core lock, to
    /// resolve the link's wire id.
    pub fn set_link_egress_class(&self, link_id: &LinkId, class: Option<EgressClass>) {
        let wire = self
            .inner
            .lock_recover()
            .wire_link_id(link_id)
            .unwrap_or(*link_id);
        self.egress.set_link_class(*wire.as_bytes(), class);
    }

    /// The age past which a queued datagram of `kind` is dropped at the head
    /// of the queue instead of sent. Default
    /// [`crate::egress::DEFAULT_MEDIA_AGE_BOUND`] (800 ms) for both.
    pub fn set_egress_media_age_bound(&self, kind: MediaKind, bound: Duration) {
        self.egress.set_media_age_bound(kind, bound);
    }

    /// The share Announce and Bulk are guaranteed together; see
    /// [`EgressFloor`].
    pub fn set_egress_floor(&self, floor: EgressFloor) {
        self.egress.set_floor(floor);
    }
}
