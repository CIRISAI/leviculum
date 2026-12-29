//! Asking the host before a link request is answered (+ciris, leviculum#79);
//! see [`crate::link_admission`].

use alloc::boxed::Box;

use rand_core::CryptoRngCore;

use crate::due::DueMap;
use crate::hex_fmt::HexShort;
use crate::link::{Link, LinkCloseReason, LinkId, LinkPhase};
use crate::link_admission::{LinkAdmissionHook, LinkDecision, LinkRequest, FEW_LINKS_MAX};
use crate::packet::Packet;
use crate::traits::{Clock, Storage};

use super::NodeCore;

/// Whether somebody asked for this link and has not come back to it.
fn waits(links: &DueMap<LinkId, Box<Link>>, id: &LinkId) -> bool {
    let link = links.get(id);
    link.is_some_and(|link| matches!(link.phase(), LinkPhase::PendingIncoming { .. }))
}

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
            dialled: false,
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

    fn holds_few_links(&self) -> bool {
        let max = self.transport.config().max_links;
        max.is_some_and(|max| max <= FEW_LINKS_MAX)
    }

    /// Note a link that a request on `interface_index` has just made, and give
    /// up an older one if too many wait for the other end (leviculum#48).
    pub(super) fn note_half_open(&mut self, link_id: LinkId, interface_index: usize) {
        if self.holds_few_links() {
            return;
        }
        let admission = self.link_admission.get_or_insert_with(Box::default);
        let half_open = &mut admission.half_open;
        let links = &self.links;
        let gives_up = half_open.note(link_id, interface_index, |id| waits(links, id));
        if let Some(link_id) = gives_up {
            self.give_up_half_open(link_id);
        }
    }

    /// Whether a link that waits for the other end could give up its place,
    /// because the node has all the links it may have (leviculum#48).
    pub(super) fn has_half_open(&mut self) -> bool {
        let links = &self.links;
        self.link_admission
            .as_mut()
            .is_some_and(|admission| admission.half_open.has_any(|id| waits(links, id)))
    }

    /// If the node has all the links it may have, make a place for one more.
    /// Without one that waits there is none, and this is false.
    pub(super) fn make_place_for_link(&mut self) -> bool {
        let max = self.transport.config().max_links;
        if max.is_none_or(|max| self.links.len() < max) {
            return true;
        }
        let links = &self.links;
        let gives_up = self
            .link_admission
            .as_mut()
            .and_then(|admission| admission.half_open.give_up(|id| waits(links, id)));
        let Some(link_id) = gives_up else {
            return false;
        };
        self.give_up_half_open(link_id);
        true
    }

    fn give_up_half_open(&mut self, link_id: LinkId) {
        let Some(link) = self.links.get(&link_id) else {
            return;
        };
        let destination = *link.destination_hash();
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_DIED link={} reason=other detail=half_open_limit",
            HexShort(link_id.as_bytes()),
        );
        self.remove_link(&link_id);
        self.emit_link_closed(link_id, LinkCloseReason::Timeout, false, destination);
    }
}
