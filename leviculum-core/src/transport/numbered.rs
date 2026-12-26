//! Link packets that carry a number of their own (+ciris).
//!
//! An unordered datagram (`0xF0`) and a bulk packet (`0xF1`) hold a sequence
//! number under the link key ([`PacketContext::is_numbered`]). Their receiver
//! tells a repeat from a new packet by it, and nobody ever proves one. So a
//! node need not remember them: no hash of the whole packet, no entry in the
//! duplicate filter, none in the reverse table.
//!
//! For a fast link this is not only time. At 200,000 packets a second a
//! relay's duplicate filter (1,000,000 hashes) would turn over every few
//! seconds and its reverse table lose the way back of everybody else's
//! proofs. Stock nodes exempt resource parts and Channel packets from the
//! filter for a like reason (`Transport.py:1347-1352`).
//!
//! What ends a loop is that a packet comes from either side with the number of
//! hops the link was made with. Two relays between the same two shared
//! channels hear each other's repeats on both, and a repeat has made more
//! hops. A packet with another number goes the usual way, which remembers it,
//! and so does every one at a relay that repeats on the interface it hears on.

use alloc::boxed::Box;

use super::{ph8, Transport, TransportError, TransportEvent, PKT_PH_BYTES};
use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::DestinationType;
use crate::packet::{Packet, PacketType};
use crate::traits::{Clock, Storage};

/// Where a numbered packet goes that needs no memory.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum NumberedWay {
    /// Its link ends at this node.
    Here,
    /// This node relays the link: on to the interface at its other side.
    On {
        target: usize,
        /// Whether that is the side the link was asked for on.
        forward: bool,
        peer: Option<[u8; TRUNCATED_HASHBYTES]>,
    },
}

impl<C: Clock, S: Storage> Transport<C, S> {
    /// Where `packet` goes if it is a numbered one that needs no memory.
    /// `None` sends it the usual way.
    pub(super) fn numbered_way(
        &self,
        packet: &Packet,
        interface_index: usize,
    ) -> Option<NumberedWay> {
        if !packet.context.is_numbered()
            || packet.flags.packet_type != PacketType::Data
            || packet.flags.dest_type != DestinationType::Link
        {
            return None;
        }
        let link_id = &packet.destination_hash;
        if self.local_destinations.contains(link_id) {
            return Some(NumberedWay::Here);
        }
        let entry = self.storage.get_link_entry(link_id)?;
        let (near, far) = (
            entry.received_interface_index,
            entry.next_hop_interface_index,
        );
        let target = match interface_index {
            _ if near == far => return None,
            i if i == far && packet.hops == entry.remaining_hops => near,
            i if i == near && packet.hops == entry.hops => far,
            _ => return None,
        };
        let relays = self.config.enable_transport
            || self.is_local_client(interface_index)
            || self.is_for_local_client(link_id)
            || self.is_for_local_client_link(link_id);
        relays.then(|| NumberedWay::On {
            target,
            forward: target == far,
            peer: entry.forward_peer(target, self.ingress_peer.as_ref()),
        })
    }

    /// Deliver or relay a numbered packet. `hash` is the packet's hash if
    /// somebody watches packets, and only for them.
    pub(super) fn take_numbered(
        &mut self,
        mut packet: Packet,
        interface_index: usize,
        way: NumberedWay,
        hash: Option<&[u8; 32]>,
    ) -> Result<(), TransportError> {
        let link_id = packet.destination_hash;
        let NumberedWay::On {
            target,
            forward,
            peer,
        } = way
        else {
            self.events.push(TransportEvent::PacketReceived {
                destination_hash: link_id,
                packet: Box::new(packet),
                interface_index,
                raw_hash: hash.copied(),
            });
            return Ok(());
        };
        let now = self.clock.now_ms();
        if !self
            .forward_meters
            .forward(&link_id, forward, packet.data.len(), now)
        {
            return Ok(());
        }
        // As for every link packet passed on: the entry lives while it is
        // used.
        if let Some(entry) = self.storage.get_link_entry_mut(&link_id) {
            entry.timestamp_ms = now;
        }
        let ph = hash.map_or([0; PKT_PH_BYTES], |h| ph8(h));
        self.forward_on_interface_from(target, Some(interface_index), &mut packet, ph, peer)
    }
}
