//! A host's side door for a link's bulk packets (+ciris).
//!
//! A [`Session`](crate::bulk::Session) moves gigabits a second over a link,
//! and nothing of that needs the node: a bulk packet is opened and sealed
//! with the link key alone, and the session finds repeats and losses itself.
//! So the host takes what it needs once ([`NodeCore::bulk_lane`]) and does
//! that work wherever it likes, without the node and its lock. What it owes
//! the node is little: ask now and then where the link's packets go
//! ([`NodeCore::bulk_route`]), say that the peer was heard
//! ([`NodeCore::note_bulk_traffic`]), and stop when the link closes.
//!
//! A bulk packet that does come through the node (an interface with an
//! access code has to be unmasked first) is put aside for the host, still
//! sealed ([`NodeCore::take_bulk_packets`]). A node whose host takes none
//! drops them as it does any packet it has no use for.

use alloc::vec::Vec;

use rand_core::CryptoRngCore;

use super::link_management::LinkRx;
use super::NodeCore;
use crate::constants::TRUNCATED_HASHBYTES;
use crate::crypto::TokenCipher;
use crate::destination::DestinationType;
use crate::link::{LinkId, LinkState};
use crate::packet::{HeaderType, Packet, PacketContext, PacketFlags, PacketType, TransportType};
use crate::traits::{Clock, Storage};
use crate::transport::{DropReason, InterfaceId, TickOutput};

/// Bytes before the token in a bulk packet: flags, hops, link id, context.
pub const BULK_HEADER_LEN: usize = 2 + TRUNCATED_HASHBYTES + 1;

/// Packets put aside for a host at most, between two times it takes them.
const INTAKE_MAX: usize = 1024;

/// What a host keeps of a link to seal and open its bulk packets.
#[derive(Debug, Clone)]
pub struct BulkLane {
    /// The link, as its events name it.
    pub link_id: LinkId,
    /// The link's id in its packets. Another one than `link_id` for a link
    /// whose request had to be made again.
    pub wire_id: LinkId,
    /// Whether this end asked for the link: which of the two ends of a
    /// session it is.
    pub is_initiator: bool,
    /// The round trip the link's handshake showed, microseconds.
    pub rtt_us: Option<u64>,
    /// Seals and opens under the link key.
    pub cipher: TokenCipher,
}

impl BulkLane {
    /// What every bulk packet of this link begins with.
    pub fn header(&self) -> [u8; BULK_HEADER_LEN] {
        let flags = PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: true,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Link,
            packet_type: PacketType::Data,
        };
        let mut header = [0; BULK_HEADER_LEN];
        header[0] = flags.to_byte();
        header[2..2 + TRUNCATED_HASHBYTES].copy_from_slice(self.wire_id.as_bytes());
        header[BULK_HEADER_LEN - 1] = PacketContext::Bulk.to_byte();
        header
    }
}

/// Whether a raw packet is a link's data with this context, under an open
/// header: no access code, and not on its way through a transport node by path.
fn is_link_data(raw: &[u8], context: PacketContext) -> bool {
    let Some(header) = raw.first_chunk::<BULK_HEADER_LEN>() else {
        return false;
    };
    header[BULK_HEADER_LEN - 1] == context.to_byte()
        && PacketFlags::from_byte(header[0]).is_ok_and(|flags| {
            !flags.ifac_flag
                && flags.header_type == HeaderType::Type1
                && flags.dest_type == DestinationType::Link
                && flags.packet_type == PacketType::Data
        })
}

/// The link a raw packet belongs to if it is a bulk packet whose token begins
/// at [`BULK_HEADER_LEN`]; others come through the node.
pub fn bulk_link_of(raw: &[u8]) -> Option<LinkId> {
    let id = raw.get(2..)?.first_chunk::<TRUNCATED_HASHBYTES>()?;
    is_link_data(raw, PacketContext::Bulk).then(|| LinkId::new(*id))
}

/// Whether a raw packet is an unordered datagram of some link
/// ([`crate::link::datagram`]): what a call is made of.
pub fn is_link_datagram(raw: &[u8]) -> bool {
    is_link_data(raw, PacketContext::Datagram)
}

/// Where a link's packets go at the moment.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct BulkRoute {
    /// The interface they leave on. `None` before the link has one.
    pub interface: Option<InterfaceId>,
    /// The most plaintext one packet holds.
    pub mdu: usize,
    /// The interface has an access code, which only the node puts on:
    /// packets go out through [`NodeCore::send_bulk_packets`].
    pub masked: bool,
}

/// A bulk packet put aside for the host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct BulkPacket {
    /// The link's id in its packets ([`BulkLane::wire_id`]).
    pub wire_id: LinkId,
    /// The interface it arrived on.
    pub interface: InterfaceId,
    /// What the link key opens.
    pub token: Vec<u8>,
}

/// The node's half of the side door.
#[derive(Debug, Default)]
pub(super) struct BulkIntake {
    wanted: bool,
    packets: Vec<BulkPacket>,
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// What a host needs to run bulk streams on a link: `None` unless the
    /// link is established.
    pub fn bulk_lane(&self, link_id: &LinkId) -> Option<BulkLane> {
        let wire_id = self.resolve_link_id(link_id);
        let link = self.links.get(&wire_id)?;
        if !matches!(link.state(), LinkState::Active | LinkState::Stale) {
            return None;
        }
        Some(BulkLane {
            link_id: self
                .link_origin_ids
                .get(&wire_id)
                .copied()
                .unwrap_or(wire_id),
            wire_id,
            is_initiator: link.is_initiator(),
            rtt_us: link.rtt_us(),
            cipher: link.token_cipher()?,
        })
    }

    /// Where a link's packets go now, and how much one holds. Both change
    /// when the link moves to a direct path and back. `None` once the link
    /// is gone.
    pub fn bulk_route(&self, link_id: &LinkId) -> Option<BulkRoute> {
        let link = self.links.get(&self.resolve_link_id(link_id))?;
        let interface = link.attached_interface();
        matches!(link.state(), LinkState::Active | LinkState::Stale).then(|| BulkRoute {
            interface: interface.map(InterfaceId),
            mdu: link.mdu(),
            masked: interface.is_some_and(|i| self.transport.ifac_config(i).is_some()),
        })
    }

    /// Whether to put arriving bulk packets aside for the host. Off, they are
    /// dropped as unknown ones.
    pub fn set_bulk_intake(&mut self, wanted: bool) {
        self.bulk_intake.wanted = wanted;
        if !wanted {
            self.bulk_intake.packets = Vec::new();
        }
    }

    /// The bulk packets put aside since the last call.
    pub fn take_bulk_packets(&mut self) -> Vec<BulkPacket> {
        core::mem::take(&mut self.bulk_intake.packets)
    }

    /// The host has sent bulk packets on a link, or opened new ones that came
    /// over `heard_on`. Both keep the link alive as any other packet of it
    /// would, and the second is proof of the peer, which decides whether a
    /// link that has moved to a direct path stays there. Once a second is
    /// enough while there is traffic.
    pub fn note_bulk_traffic(
        &mut self,
        link_id: &LinkId,
        sent: bool,
        heard_on: &[InterfaceId],
    ) -> TickOutput {
        let link_id = self.resolve_link_id(link_id);
        let now_ms = self.transport.clock().now_ms();
        if let Some(link) = self.links.get_mut(&link_id).filter(|_| sent) {
            link.record_outbound(now_ms);
        }
        for iface in heard_on {
            let attached = self
                .links
                .get(&link_id)
                .and_then(|l| l.attached_interface());
            if attached != Some(iface.0) && !self.direct_link_binds(&link_id, iface.0) {
                continue;
            }
            self.try_recover_stale(&link_id, now_ms);
            if let Some(link) = self.links.get_mut(&link_id) {
                link.record_inbound(now_ms);
                link.record_authenticated_inbound(now_ms);
            }
            self.direct_link_inbound(&link_id, iface.0, now_ms);
        }
        self.process_events_and_actions()
    }

    /// Send sealed bulk packets of a link the way its other packets go, for
    /// an interface the host cannot hand them to itself.
    pub fn send_bulk_packets(&mut self, link_id: &LinkId, packets: &[Vec<u8>]) -> TickOutput {
        let link_id = self.resolve_link_id(link_id);
        for packet in packets {
            self.route_link_packet(&link_id, packet);
        }
        self.process_events_and_actions()
    }

    /// A bulk packet arrived on an established link.
    pub(super) fn handle_bulk_packet(&mut self, wire_id: LinkId, packet: &Packet, rx: LinkRx<'_>) {
        if !self.bulk_intake.wanted {
            self.drop_link_packet(packet, rx, DropReason::UnknownContext);
        } else if self.bulk_intake.packets.len() < INTAKE_MAX {
            self.bulk_intake.packets.push(BulkPacket {
                wire_id,
                interface: InterfaceId(rx.interface_index),
                token: packet.data.as_slice().to_vec(),
            });
        }
    }
}
