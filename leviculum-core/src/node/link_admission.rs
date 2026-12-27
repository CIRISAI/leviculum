//! Asking the host before a link request is answered (+ciris, leviculum#79);
//! see [`crate::link_admission`].

use alloc::boxed::Box;

use rand_core::CryptoRngCore;

use crate::hex_fmt::HexShort;
use crate::link::{LinkCloseReason, LinkId, LinkPhase};
use crate::link_admission::{LinkAdmissionHook, LinkDecision, LinkRequest, HALF_OPEN_LINKS_MAX};
use crate::packet::Packet;
use crate::traits::{Clock, Storage};

use super::NodeCore;

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Set the rule that says which link requests for this node's destinations
    /// are answered (leviculum#79), or take it away with `None`. Without one
    /// all of them are.
    ///
    /// It is asked about a request that would open a new link: the destination
    /// takes links and the table has room. That is before any key is made for
    /// the link, so a refused request costs the call and nothing else. It is
    /// asked again for each repeat of a request it has refused.
    ///
    /// The peer is not told. It hears nothing and runs into its own time-out.
    ///
    /// **The rule runs in the middle of packet processing**, and the node does
    /// nothing else until it returns. It decides from what it is given and from
    /// its own state. A panic in it is a panic in the call that handed the
    /// packet to the node.
    pub fn set_link_admission(&mut self, hook: Option<LinkAdmissionHook>) {
        self.link_admission.get_or_insert_with(Box::default).hook = hook;
    }

    /// Link requests the rule has refused so far.
    pub fn link_refusals(&self) -> u64 {
        self.link_admission.as_ref().map_or(0, |a| a.refused)
    }

    /// Whether the host lets a link request in that would open a new link.
    pub(super) fn admits_link_request(
        &mut self,
        packet: &Packet,
        link_id: &LinkId,
        interface_index: usize,
    ) -> bool {
        let Some(admission) = self.link_admission.as_deref_mut() else {
            return true;
        };
        let Some(hook) = &mut admission.hook else {
            return true;
        };
        let decision = hook(&LinkRequest {
            link_id: *link_id.as_bytes(),
            destination_hash: packet.destination_hash,
            interface: interface_index,
            hops: packet.hops,
            direct: self.direct_links.has_interface(interface_index),
            remote_addr: None,
        });
        #[cfg_attr(not(feature = "tracing"), allow(unused_variables))]
        let LinkDecision::Refuse { reason } = decision
        else {
            return true;
        };
        admission.refused = admission.refused.saturating_add(1);
        self.note_link_rejected();
        // The same words as for a full table, so that one search finds both.
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_REFUSED reason={} iface={} link={} dest={}",
            reason,
            self.transport.iface_name(interface_index),
            HexShort(link_id.as_bytes()),
            HexShort(&packet.destination_hash),
        );
        false
    }

    /// Whether a request that became no link ends with an event as well: for a
    /// host whose rule let it in, and where the table is too small for many.
    pub(super) fn tells_of_link_requests(&self) -> bool {
        let admission = self.link_admission.as_deref();
        self.holds_few_links() || admission.is_some_and(|admission| admission.hook.is_some())
    }

    /// Whether the limit for all links is the lower one, as on a board.
    fn holds_few_links(&self) -> bool {
        let max = self.transport.config().max_links;
        max.is_some_and(|max| max <= HALF_OPEN_LINKS_MAX)
    }

    /// Note a link that a request on `interface_index` has just made, and give
    /// up an older one if too many wait for the other end (leviculum#48).
    pub(super) fn note_half_open(&mut self, link_id: LinkId, interface_index: usize) {
        if self.holds_few_links() {
            return;
        }
        let links = &self.links;
        let waits = |id: &LinkId| {
            let link = links.get(id);
            link.is_some_and(|link| matches!(link.phase(), LinkPhase::PendingIncoming { .. }))
        };
        let admission = self.link_admission.get_or_insert_with(Box::default);
        let gives_up = admission.half_open.note(link_id, interface_index, waits);
        let Some((link_id, destination)) =
            gives_up.and_then(|id| Some((id, *self.links.get(&id)?.destination_hash())))
        else {
            return;
        };
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_DIED link={} reason=other detail=half_open_limit",
            HexShort(link_id.as_bytes()),
        );
        self.remove_link(&link_id);
        self.emit_link_closed(link_id, LinkCloseReason::Timeout, false, destination);
    }
}
