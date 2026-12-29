//! The key that the hosts at both ends give a link (+ciris); what it does is
//! in [`crate::link::host_key`].

use rand_core::CryptoRngCore;

use super::{NodeCore, NodeEvent};
use crate::hex_fmt::HexShort;
use crate::link::host_key::{HostKeyState, KeyNews, HOST_KEY_LEN};
use crate::link::{Link, LinkError, LinkId};
use crate::packet::Packet;
use crate::traits::{Clock, Storage};
use crate::transport::TickOutput;

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Seal what goes over a link under a key that this host has agreed on with
    /// the one at the other end, and not only under what the link's X25519
    /// exchange gave: Channel messages, datagrams, resources, requests, and what
    /// the nodes say to each other, the addresses for a direct path among them.
    ///
    /// Both hosts give their nodes the same 32 bytes for the link, in any order.
    /// They come from a handshake of theirs over it, or are known to both from
    /// before. A host that has given one can give another: the newest that both
    /// have is what counts.
    ///
    /// Nothing is lost on the way, and nothing has to stop: the nodes tell each
    /// other that they have it ([`HostKeyState`], [`NodeEvent::LinkKeyed`]).
    /// Until the peer has said so, all goes on as before.
    ///
    /// Bulk streams have a cipher of their own ([`Self::bulk_lane_under`]), and
    /// the host's driver has to see to it that they go over as well.
    ///
    /// Returns the key's number: the first that a host gives a link is 1, and one
    /// given again keeps the number it has. The events name it.
    ///
    /// # Errors
    /// [`LinkError::NotFound`] and [`LinkError::InvalidState`] for a link that
    /// is not up.
    pub fn set_host_key(
        &mut self,
        link_id: &LinkId,
        host_key: &[u8; HOST_KEY_LEN],
    ) -> Result<(u32, TickOutput), LinkError> {
        let (link_id, now_ms) = (self.resolve_link_id(link_id), self.now_ms());
        let alone = self.links_need_host_key;
        let link = self.links.get_mut(&link_id).ok_or(LinkError::NotFound)?;
        let (number, news) = link.give_host_key(host_key, now_ms, alone, &mut self.rng)?;
        self.pass_on_key_news(link_id, news);
        Ok((number, self.process_events_and_actions()))
    }

    /// How far a link has got with the newest key its host gave it. `None`: no
    /// such link.
    pub fn host_key_state(&self, link_id: &LinkId) -> Option<HostKeyState> {
        let link = self.links.get(&self.resolve_link_id(link_id))?;
        Some(link.host_key_state())
    }

    /// Whether a link does without a key of its hosts' (`false`, the default) or
    /// not.
    ///
    /// If not, no address goes to a peer for a direct path and none of a peer's
    /// is taken before the link's own key is out of use, and that is so as soon
    /// as the peer seals under a key of the hosts', without the second in which
    /// a late packet is taken otherwise. What the host itself sends before it has
    /// given the key is its own business: its handshake goes there.
    pub fn set_links_need_host_key(&mut self, needed: bool) {
        self.links_need_host_key = needed;
    }

    /// Whether the addresses for a direct path are not to go over that link yet.
    pub(super) fn waits_for_a_host_key(&self, link_id: &LinkId) -> bool {
        let link = self.links.get(link_id);
        self.links_need_host_key && link.is_none_or(|link| !link.is_under_host_keys())
    }

    /// The peer says that it has a key.
    pub(super) fn handle_key_sign(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        link.record_inbound(now_ms);
        let news = link.take_sign(packet.data.as_slice(), now_ms, &mut self.rng);
        self.pass_on_key_news(link_id, news);
    }

    /// Say again on `links` that this end has a key, where nothing came back.
    pub(super) fn repeat_key_signs(&mut self, now_ms: u64, links: &[LinkId]) {
        let is_due = |link: &Link| link.sign_due_ms().is_some_and(|due| due <= now_ms);
        for link_id in self.those_of(links, is_due) {
            if let Some(link) = self.links.get_mut(&link_id) {
                let news = link.sign_again(now_ms, &mut self.rng);
                self.pass_on_key_news(link_id, news);
            }
        }
    }

    pub(super) fn pass_on_key_news(&mut self, link_id: LinkId, news: KeyNews) {
        if let Some((key, state)) = news.state {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                key,
                ?state,
                "link: the hosts' key"
            );
            self.events.push(NodeEvent::LinkKeyed {
                link_id,
                key,
                state,
            });
        }
        if let Some(sign) = news.sign {
            self.route_link_packet(&link_id, &sign);
        }
    }
}
