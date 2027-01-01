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
    /// Both hosts give their nodes the same 32 bytes for the link, whoever has
    /// them first. They come from a handshake of theirs over it, or are known to
    /// both from before. A host that has given one can give another.
    ///
    /// `number` is the key's place among those of the link, and both hosts give
    /// it the same: a higher one is newer, and the newest that both have is what
    /// counts. It is part of the key: with different numbers the two ends have
    /// different keys. Where the first one gets which number does not matter.
    ///
    /// Nothing has to stop on the way: the nodes tell each other that they have it
    /// ([`HostKeyState`], [`NodeEvent::LinkKeyed`]). Until the peer has said so, all
    /// goes on as before. Nothing is lost either, unless this node does without the
    /// link's own key ([`NodeCoreBuilder::links_need_host_key`]).
    ///
    /// Given again, a key that the peer has not shown yet is asked for anew at
    /// once. One that is older than what the link is under by now has no effect.
    ///
    /// Bulk streams have a cipher of their own ([`Self::bulk_lane_under`]), and
    /// the host's driver has to see to it that they go over as well. For that this
    /// says whether the key is new to the link and can come into use.
    ///
    /// # Errors
    /// [`LinkError::NotFound`] and [`LinkError::InvalidState`] for a link that
    /// is not up, [`LinkError::HostKeyNumberTaken`] if it has another key of that
    /// number, and [`LinkError::TooManyHostKeys`] if there is no room: a link has
    /// three of them, and an old one goes a while after the peer has gone past it.
    ///
    /// [`NodeCoreBuilder::links_need_host_key`]: crate::node::NodeCoreBuilder::links_need_host_key
    pub fn set_host_key(
        &mut self,
        link_id: &LinkId,
        number: u32,
        host_key: &[u8; HOST_KEY_LEN],
    ) -> Result<(bool, TickOutput), LinkError> {
        let is_new = self.give_host_key(link_id, number, host_key)?;
        Ok((is_new, self.process_events_and_actions()))
    }

    /// [`Self::set_host_key`] for a driver that has no place for an output just then.
    /// What there is to send and to tell comes with the next one, whatever that is
    /// for, and ahead of it. The driver should ask for one soon
    /// ([`Self::handle_timeout`]).
    ///
    /// # Errors
    /// As there.
    pub fn give_host_key(
        &mut self,
        link_id: &LinkId,
        number: u32,
        host_key: &[u8; HOST_KEY_LEN],
    ) -> Result<bool, LinkError> {
        let (link_id, now_ms) = (self.resolve_link_id(link_id), self.now_ms());
        let alone = self.links_need_host_key;
        let link = self.links.get_mut(&link_id).ok_or(LinkError::NotFound)?;
        let news = link.give_host_key(number, host_key, now_ms, alone, &mut self.rng)?;
        let news = news.unwrap_or_default();
        let is_new = news.is_new;
        self.pass_on_key_news(link_id, news);
        Ok(is_new)
    }

    /// Which key of the hosts' a link is under, by its number, and how far it has
    /// got with that; or if it is under none yet, the newest. `None`: its host
    /// gave it none, or there is no such link.
    pub fn host_key_state(&self, link_id: &LinkId) -> Option<(u32, HostKeyState)> {
        let link = self.links.get(&self.resolve_link_id(link_id))?;
        link.host_key_state()
    }

    /// Whether the addresses for a direct path are not to go over that link yet.
    pub(super) fn waits_for_a_host_key(&self, link_id: &LinkId) -> bool {
        let link = self.links.get(link_id);
        self.links_need_host_key && link.is_none_or(|link| link.takes_its_own_key())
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
        for sign in news.signs {
            self.route_link_packet(&link_id, &sign);
        }
    }
}
