//! One neighbour, by the interface it is on (+ciris, leviculum#72).
//!
//! The rest of the transport asks the path table where a destination is. What
//! is confined to one interface must not ask it, or a path that is learned in
//! the meantime would take it elsewhere: these work on the interface alone.

use super::{packet_hash, ph8, Transport, TRUNCATED_HASHBYTES};
use crate::traits::{Clock, Storage};

impl<C: Clock, S: Storage> Transport<C, S> {
    /// Whether an interface is there to send on: registered, which its name
    /// says until it is taken down, with a carrier, and connected.
    pub(crate) fn interface_usable(&self, id: usize) -> bool {
        self.interface_name(id).is_some()
            && self.interface_online(id)
            && !self.unconnected_interfaces.contains(&id)
    }

    /// See [`NodeCore::set_interface_connected`](crate::node::NodeCore::set_interface_connected).
    pub(crate) fn set_interface_connected(&mut self, id: usize, connected: bool) {
        if connected || self.interface_name(id).is_none() {
            self.unconnected_interfaces.remove(&id);
        } else {
            self.unconnected_interfaces.insert(id);
        }
    }

    /// The hop count of what a neighbour on this interface sends itself: one,
    /// or none between a shared instance and its clients, whose hop does not
    /// count. Anything above it came through another node.
    pub(crate) fn neighbour_hops(&self, id: usize) -> u8 {
        self.incoming_hop_count(id, 0)
    }

    /// The bitrate of an interface, resolved as
    /// [`next_hop_interface_bitrate`](Self::next_hop_interface_bitrate) does.
    pub(crate) fn interface_bitrate(&self, id: usize) -> Option<u32> {
        self.interface_announce_caps
            .get(&id)
            .map(|cap| cap.bitrate_bps)
            .or_else(|| {
                self.interface_link_profiles
                    .get(&id)
                    .map(|profile| profile.bitrate_bps)
            })
            .filter(|bps| *bps > 0)
    }

    /// Send a packet of this node's own on one interface, to `peer` behind it
    /// if that is known. The packet hash is kept, as
    /// [`send_to_destination`](Self::send_to_destination) does, so an echo off
    /// a shared medium is not taken for somebody else's packet.
    pub(crate) fn send_to_neighbour(
        &mut self,
        id: usize,
        peer: Option<[u8; TRUNCATED_HASHBYTES]>,
        data: &[u8],
    ) -> Result<(), super::TransportError> {
        let hash = packet_hash(data);
        self.storage.add_packet_hash(hash);
        self.send_on_interface_ph(id, data, Some(ph8(&hash)), peer)
    }
}
