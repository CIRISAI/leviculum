//! Link telemetry (+ciris, leviculum#77): the live link list and the
//! cumulative lifecycle counters a host reads to see what its links are
//! doing in the field.
//!
//! Both are plain snapshots. The counters only grow (for a monotonic
//! metrics counter), and nothing here allocates on the hot path: a close
//! or an establishment bumps a fixed-size counter.

use alloc::vec::Vec;

use rand_core::CryptoRngCore;

use crate::constants::MS_PER_SECOND;
use crate::destination::DestinationHash;
use crate::link::{LinkCloseReason, LinkId, LinkState};
use crate::traits::{Clock, Storage};

use super::NodeCore;

/// Which end of a link this node is.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkRole {
    /// This node dialled the link; its keepalives keep it alive.
    Initiator,
    /// A peer opened the link to one of this node's destinations.
    Responder,
}

/// One live link, as a host lists it.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LinkInfo {
    /// The id the application was given (a re-keyed link reports its
    /// original id, the same one its events carry).
    pub link_id: LinkId,
    /// The id on the wire, which both ends share. Equal to `link_id` unless
    /// an establishment retry re-keyed this initiator's link (Codeberg #66):
    /// the responder only ever sees this one, so anything both ends must
    /// agree on (a KDF salt, a nonce) takes it, not `link_id`.
    pub wire_link_id: LinkId,
    /// For an initiator link the destination dialled; for a responder link
    /// this node's own destination.
    pub destination_hash: DestinationHash,
    pub role: LinkRole,
    pub state: LinkState,
    /// Seconds since establishment, or `None` while still establishing.
    pub age_secs: Option<u64>,
    /// Seconds since anything arrived on the link (one-second resolution),
    /// or `None` if nothing has yet.
    pub idle_secs: Option<u64>,
    /// Measured round-trip time in milliseconds, or `None` before a
    /// sample exists (the link's working fallback is not a measurement).
    pub rtt_ms: Option<u64>,
    /// The interface the link is sent on, if attached.
    pub interface_index: Option<usize>,
    /// +ciris (leviculum#91): the relay the link goes through, when known:
    /// exact for a link opened with `connect_via`, otherwise the one relay
    /// heard on its interface if exactly one was (see
    /// [`NodeCore::link_via_relay`]).
    pub via_relay: Option<[u8; 16]>,
}

/// Why a link ended, as a counter index. One slot per [`LinkCloseReason`].
const REASONS: usize = 8;

fn reason_slot(reason: LinkCloseReason) -> usize {
    match reason {
        LinkCloseReason::Normal => 0,
        LinkCloseReason::Timeout => 1,
        LinkCloseReason::InvalidProof => 2,
        LinkCloseReason::PeerClosed => 3,
        LinkCloseReason::Stale => 4,
        LinkCloseReason::ChannelExhausted => 5,
        LinkCloseReason::Blackholed => 6,
        LinkCloseReason::InterfaceRemoved => 7,
    }
}

/// Every [`LinkCloseReason`], in counter order.
pub const LINK_CLOSE_REASONS: [LinkCloseReason; REASONS] = [
    LinkCloseReason::Normal,
    LinkCloseReason::Timeout,
    LinkCloseReason::InvalidProof,
    LinkCloseReason::PeerClosed,
    LinkCloseReason::Stale,
    LinkCloseReason::ChannelExhausted,
    LinkCloseReason::Blackholed,
    LinkCloseReason::InterfaceRemoved,
];

/// A stable lowercase name for a close reason, for a metric label.
pub fn link_close_reason_name(reason: LinkCloseReason) -> &'static str {
    match reason {
        LinkCloseReason::Normal => "normal",
        LinkCloseReason::Timeout => "timeout",
        LinkCloseReason::InvalidProof => "invalid_proof",
        LinkCloseReason::PeerClosed => "peer_closed",
        LinkCloseReason::Stale => "stale",
        LinkCloseReason::ChannelExhausted => "channel_exhausted",
        LinkCloseReason::Blackholed => "blackholed",
        LinkCloseReason::InterfaceRemoved => "interface_removed",
    }
}

/// Cumulative link lifecycle counters since the node started.
///
/// Every link that ends is counted once: in `closed` if it had been
/// established, in `handshake_failed` if it never was, or in `rejected` if
/// the application refused its request. So
/// `established - closed_total()` is the established links alive now, and
/// a census that disagrees with it is a bookkeeping fault.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct LinkLifecycle {
    /// Links established with this node as initiator.
    pub established_initiator: u64,
    /// Links established with this node as responder.
    pub established_responder: u64,
    /// Incoming link requests the application refused (`reject_link`, or its
    /// rule: `set_link_admission`).
    pub rejected: u64,
    closed: [u64; REASONS],
    handshake_failed: [u64; REASONS],
}

impl LinkLifecycle {
    /// Links established, either role.
    pub fn established(&self) -> u64 {
        self.established_initiator + self.established_responder
    }

    /// Established links that ended with `reason`.
    pub fn closed(&self, reason: LinkCloseReason) -> u64 {
        self.closed[reason_slot(reason)]
    }

    /// Links that ended with `reason` before they were established.
    pub fn handshake_failed(&self, reason: LinkCloseReason) -> u64 {
        self.handshake_failed[reason_slot(reason)]
    }

    /// Established links that ended, any reason.
    pub fn closed_total(&self) -> u64 {
        self.closed.iter().sum()
    }

    /// Links that never established, any reason.
    pub fn handshake_failed_total(&self) -> u64 {
        self.handshake_failed.iter().sum()
    }
}

/// The node's telemetry state: the counters, and what the report of a close
/// needs to know of the link being torn down right now (noted when it leaves
/// the table, read when its close is reported).
#[derive(Debug, Default)]
pub(crate) struct LinkTelemetry {
    pub(super) lifecycle: LinkLifecycle,
    pub(super) removing: Option<Removing>,
}

#[derive(Debug, Clone, Copy)]
pub(super) struct Removing {
    pub(super) established: bool,
    /// Dialled on a way the host chose (leviculum#91, #72).
    pub(super) way_chosen: bool,
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Close every link in the table, established or still establishing
    /// (leviculum#97), as [`close_link`](Self::close_link) closes one.
    pub fn close_all_links(&mut self) -> crate::transport::TickOutput {
        let ids: Vec<LinkId> = self.links.keys().copied().collect();
        let mut output = crate::transport::TickOutput::empty();
        for id in ids {
            output.merge(self.close_link(&id));
        }
        output
    }

    /// Every link in the table, live or establishing, with its role, state,
    /// age and idle time (leviculum#77).
    pub fn link_list(&self) -> Vec<LinkInfo> {
        let now_ms = self.transport.clock().now_ms();
        self.links
            .iter()
            .filter(|(_, link)| link.state() != LinkState::Closed)
            .map(|(wire_id, link)| {
                let established = link.established_at_ms();
                LinkInfo {
                    link_id: self
                        .link_origin_ids
                        .get(wire_id)
                        .copied()
                        .unwrap_or(*wire_id),
                    wire_link_id: *wire_id,
                    destination_hash: *link.destination_hash(),
                    role: if link.is_initiator() {
                        LinkRole::Initiator
                    } else {
                        LinkRole::Responder
                    },
                    state: link.state(),
                    age_secs: established.map(|at| now_ms.saturating_sub(at) / MS_PER_SECOND),
                    idle_secs: established
                        .map(|_| now_ms.saturating_sub(link.last_inbound_ms()) / MS_PER_SECOND),
                    rtt_ms: link.measured_rtt_ms(),
                    interface_index: link.attached_interface(),
                    via_relay: self.link_via_relay(wire_id),
                }
            })
            .collect()
    }

    /// The id a link carries on the wire, for the id an application holds
    /// (CIRISVerify#309). After an establishment retry (Codeberg #66) the
    /// initiator keeps reporting the id it was first given, in every event,
    /// so its handles stay valid; the responder only ever sees the new wire
    /// id. Both ends agree on the wire id, so material both ends derive
    /// from the link id takes this. `None` if no such link exists.
    pub fn wire_link_id(&self, link_id: &LinkId) -> Option<LinkId> {
        let wire = self.resolve_link_id(link_id);
        self.links.contains_key(&wire).then_some(wire)
    }

    /// +ciris (leviculum#48): the interface that has the other end of a link on
    /// its far side and nobody in between: the link's direct path, or one on which
    /// its packets come from the peer itself. `None` if a relay passes them on, or
    /// there is no such link. How often it was passed on is what the peer says.
    pub fn link_neighbour(&self, link_id: &LinkId) -> Option<usize> {
        let direct = self.direct_link_interface(link_id);
        direct.or_else(|| {
            let link = self.links.get(&self.resolve_link_id(link_id))?;
            let straight = link.hops() <= 1;
            straight.then(|| link.attached_interface()).flatten()
        })
    }

    /// Cumulative link lifecycle counters (leviculum#77).
    pub fn link_lifecycle(&self) -> LinkLifecycle {
        self.link_telemetry.lifecycle
    }

    /// Called by `reject_link`: a request refused before it established,
    /// which reports no close (Codex review on #76).
    pub(super) fn note_link_rejected(&mut self) {
        self.link_telemetry.removing = None;
        self.link_telemetry.lifecycle.rejected += 1;
    }

    /// Called by `remove_link` as a link leaves the table.
    pub(super) fn note_link_removing(&mut self, established: bool, way_chosen: bool) {
        self.link_telemetry.removing = Some(Removing {
            established,
            way_chosen,
        });
    }

    /// Called by `emit_link_closed`, right after the matching removal. Returns
    /// what was noted of the link then.
    pub(super) fn note_link_closed(&mut self, reason: LinkCloseReason) -> Removing {
        // Every close follows its removal; an unmatched one is counted as an
        // established link closing, the conservative reading, and taken for one
        // whose way was chosen, for which nobody is asked.
        let removing = self.link_telemetry.removing.take().unwrap_or(Removing {
            established: true,
            way_chosen: true,
        });
        let lc = &mut self.link_telemetry.lifecycle;
        let slot = reason_slot(reason);
        if removing.established {
            lc.closed[slot] += 1;
        } else {
            lc.handshake_failed[slot] += 1;
        }
        removing
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Established links (Active or Stale), either role: the count the
    /// driver's completion mirror must agree with (leviculum#77). One pass
    /// over the table, no allocation.
    pub fn established_link_count(&self) -> usize {
        self.links
            .values()
            .filter(|l| matches!(l.state(), LinkState::Active | LinkState::Stale))
            .count()
    }
}

impl crate::transport::TransportStats {
    /// The drop counter for one reason (leviculum#77), so a metrics bridge
    /// can walk [`crate::transport::DropReason::ALL`] instead of naming
    /// twenty-one accessors. Defined here so the fork moves no line of
    /// `transport.rs`.
    pub fn drops_for(&self, reason: crate::transport::DropReason) -> u64 {
        use crate::transport::DropReason as D;
        match reason {
            D::OverheardTransportId => self.drops_overheard_transport_id,
            D::InvalidAnnounce => self.drops_invalid_announce,
            D::PlainGroupMultihop => self.drops_plain_group_multihop,
            D::NoPath => self.drops_no_path,
            D::Ifac => self.drops_ifac,
            D::Duplicate => self.drops_duplicate,
            D::AnnounceOverMaxHops => self.drops_announce_over_max_hops,
            D::AnnounceReplay => self.drops_announce_replay,
            D::AnnounceRateLimited => self.drops_announce_rate_limited,
            D::IngressBurstAnnounce => self.drops_ingress_burst_announce,
            D::LrproofInvalid => self.drops_lrproof_invalid,
            D::LrproofNoLink => self.drops_lrproof_no_link,
            D::LinkDataNoLink => self.drops_link_data_no_link,
            D::LinkRepeatEcho => self.drops_link_repeat_echo,
            D::ForwardMaxHops => self.drops_forward_max_hops,
            D::BlackholedAnnounce => self.drops_blackholed_announce,
            D::SingleDecryptFail => self.drops_single_decrypt_fail,
            D::GroupDecryptFail => self.drops_group_decrypt_fail,
            D::UnknownContext => self.drops_unknown_context,
            D::NoSuchInterface => self.drops_no_such_interface,
            D::NextHopIsRequestor => self.drops_next_hop_is_requestor,
            D::LinkIfaceMismatch => self.drops_link_iface_mismatch,
            D::LinkNotActive => self.drops_link_not_active as u64,
            D::LinkDecryptFail => self.drops_link_decrypt_fail as u64,
            D::RttInvalid => self.drops_rtt_invalid as u64,
            D::RequestNoHandler => self.drops_request_no_handler as u64,
            D::ChannelDecryptFail => self.drops_channel_decrypt_fail as u64,
            D::ResourceFull => self.drops_resource_full as u64,
            D::ResourceCompressed => self.drops_resource_compressed as u64,
            D::DatagramShed => self.drops_datagram_shed,
        }
    }
}

#[cfg(test)]
mod tests {
    use crate::transport::{DropReason, TransportStats};

    #[test]
    fn drops_for_covers_every_reason_and_sums_to_the_total() {
        let mut stats = TransportStats::default();
        for (i, reason) in DropReason::ALL.iter().enumerate() {
            for _ in 0..=i {
                stats.record_drop(*reason);
            }
        }
        for (i, reason) in DropReason::ALL.iter().enumerate() {
            assert_eq!(stats.drops_for(*reason), i as u64 + 1, "{reason:?}");
        }
        let sum: u64 = DropReason::ALL.iter().map(|r| stats.drops_for(*r)).sum();
        assert_eq!(sum, stats.packets_dropped());
    }
}
