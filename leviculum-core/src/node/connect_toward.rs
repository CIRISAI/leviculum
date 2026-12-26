//! A link request that one neighbour hears and nobody else (+ciris,
//! leviculum#72).
//!
//! [`NodeCore::connect`] sends the request for a destination it has no way to
//! on every interface. For a destination that is never announced that is the
//! usual case, so everybody attached to this node reads the address it dials,
//! once per dial. [`NodeCore::connect_toward`] sends it to the one hop the
//! caller names, or not at all.
//!
//! ## What a dial says besides its first request
//!
//! Every frame a node sends by itself that can name the destination of its own
//! link, and what keeps it to the hop:
//!
//! - **the request and its repeats.** Both go through
//!   [`NodeCore::send_link_request`], the only function that sends one. It asks
//!   the link where to, and only a link nobody chose a way for looks into the
//!   path table or is broadcast.
//! - **the path request when nobody answered.** An end node that gives up on a
//!   dial asks all its interfaces for the way
//!   ([`emit_link_closed`](NodeCore::emit_link_closed)). Not for this one.
//! - **the path request on a direct path.** An initiator whose link has moved
//!   onto a punched path asks there for the way to its destination. Not for
//!   this one: it is not the interface the caller named, and the peer would
//!   not answer.
//!
//! The rest of a link's traffic carries the link id.
//!
//! ## Why the hop has to be a neighbour
//!
//! A relay that is handed a request for a destination it has no way to drops
//! it, and one of ours then asks all of *its* interfaces for that way
//! (`Transport::solicit_path_after_relay_no_path`). To a destination nobody
//! announces no relay has a way, so a request through one cannot arrive and
//! shows the address to everybody attached to the relay. Sent to a neighbour,
//! the request names no next hop, and whoever hears it and does not have the
//! destination drops it.

use core::num::NonZeroU32;

use rand_core::CryptoRngCore;

use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::DestinationHash;
use crate::hex_fmt::HexShort;
use crate::link::{LinkError, LinkId};
use crate::link_route::{LinkRoute, Toward};
use crate::traits::{Clock, Storage};
use crate::transport::InterfaceId;

use super::NodeCore;

/// Where [`NodeCore::connect_toward`] sends its link request.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum NextHop {
    /// To the neighbour that has this destination: on the interface the path
    /// to it runs over, and to the one peer behind that interface if the path
    /// says which. The destination is one that does announce itself, such as
    /// the one a group member is known by.
    ///
    /// How far away it is, is what the nodes on the way say. One that lies can
    /// pass for the neighbour and read the request.
    Neighbour(DestinationHash),
    /// On this interface, to whoever is on it.
    Interface(InterfaceId),
}

/// Why [`NodeCore::connect_toward`] opened no link. Nothing was sent.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ConnectTowardError {
    /// There is no way to the named hop: no path to it, or the interface is
    /// down or does not exist.
    NoRouteToHop,
    /// The named destination is behind another node: a relay, or the shared
    /// instance this node is a client of. That node would have to pass the
    /// request on, and has no way to a destination that is not announced.
    HopNotDirect {
        /// The length of the path to the named destination.
        hops: u8,
    },
    /// The link itself could not be created.
    Link(LinkError),
}

impl core::fmt::Display for ConnectTowardError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            ConnectTowardError::NoRouteToHop => f.write_str("no way to the named next hop"),
            ConnectTowardError::HopNotDirect { hops } => {
                write!(f, "the named next hop is not a neighbour ({hops} hops)")
            }
            ConnectTowardError::Link(e) => write!(f, "{e}"),
        }
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Open a link to `dest` with a request that goes to `hop` and nowhere
    /// else (leviculum#72). For a destination that is never announced, whose
    /// address must not be shown to anybody but the neighbour that has it.
    ///
    /// Where the hop is, is settled here, once. Every repeat of the request
    /// goes to the same interface and peer, whatever the path table learns in
    /// the meantime, and only an answer that arrives there is taken. If the
    /// interface goes away the dial fails with it. No path request is ever
    /// sent for `dest`, and a path to `dest` itself is not used. Once
    /// established the link is like one from [`connect`](Self::connect).
    ///
    /// Everybody on the interface hears the request if it is a shared medium.
    ///
    /// `establish_timeout_ms` is the caller's budget: one request, this long,
    /// no repeat. `None` keeps the usual timeout and repeats.
    ///
    /// # Errors
    /// [`ConnectTowardError::NoRouteToHop`] and
    /// [`ConnectTowardError::HopNotDirect`] when `hop` cannot be reached
    /// without another node; [`ConnectTowardError::Link`] as
    /// [`connect`](Self::connect). Nothing has been sent then.
    pub fn connect_toward(
        &mut self,
        dest: DestinationHash,
        dest_signing_key: &[u8; 32],
        hop: NextHop,
        establish_timeout_ms: Option<u32>,
    ) -> Result<(LinkId, crate::transport::TickOutput), ConnectTowardError> {
        let (interface_index, peer) = self.where_is(hop)?;
        crate::tracing::debug!(
            dest = %HexShort(dest.as_bytes()),
            iface = %self.transport.iface_name(interface_index),
            "link toward one neighbour"
        );
        let route = LinkRoute::Toward(Toward {
            interface_index,
            peer,
            establish_timeout_ms: establish_timeout_ms.and_then(NonZeroU32::new),
        });
        let (link_id, _routed, out) = self
            .connect_routed(dest, dest_signing_key, None, Some(route))
            .map_err(ConnectTowardError::Link)?;
        Ok((link_id, out))
    }

    /// Say whether an interface has somebody at its other end. One that has
    /// lost its connection, such as a TCP client, is there all the same: it
    /// keeps what is sent on it for whoever answers next, and so do the paths
    /// over it. Only a dial by a way the host chose does not take it, nor does
    /// a route that a direct path gives back. What was never said is connected.
    ///
    /// [`set_interface_online`](Self::set_interface_online) is about the
    /// carrier, and without one no path is taken.
    pub fn set_interface_connected(&mut self, interface: usize, connected: bool) {
        self.transport.set_interface_connected(interface, connected);
    }

    /// The interface a dial toward `hop` would go out on now. For a host that
    /// wants to know before it dials.
    ///
    /// # Errors
    /// As [`connect_toward`](Self::connect_toward).
    pub fn interface_toward(&self, hop: NextHop) -> Result<InterfaceId, ConnectTowardError> {
        self.where_is(hop)
            .map(|(interface, _)| InterfaceId(interface))
    }

    /// The interface `hop` is on, and the peer behind it if that is known.
    fn where_is(
        &self,
        hop: NextHop,
    ) -> Result<(usize, Option<[u8; TRUNCATED_HASHBYTES]>), ConnectTowardError> {
        let (interface_index, peer) = match hop {
            NextHop::Interface(interface) => (interface.0, None),
            NextHop::Neighbour(known) => {
                let now_ms = self.transport.clock().now_ms();
                let path = self
                    .transport
                    .path(known.as_bytes())
                    .filter(|path| path.expires_ms > now_ms)
                    .ok_or(ConnectTowardError::NoRouteToHop)?;
                if path.hops > self.transport.neighbour_hops(path.interface_index) {
                    return Err(ConnectTowardError::HopNotDirect { hops: path.hops });
                }
                (path.interface_index, path.via_peer)
            }
        };
        if !self.transport.interface_usable(interface_index) {
            return Err(ConnectTowardError::NoRouteToHop);
        }
        Ok((interface_index, peer))
    }

    /// The relay a link request names as its next hop, if any, and how far away
    /// the destination is: by the way the host chose, else by the path table.
    pub(super) fn link_request_hop(
        &self,
        route: Option<&LinkRoute>,
        dest: &[u8; TRUNCATED_HASHBYTES],
    ) -> (Option<[u8; TRUNCATED_HASHBYTES]>, u8) {
        match route {
            Some(LinkRoute::Relay(via)) => (Some(via.relay), via.hops.max(1)),
            Some(LinkRoute::Toward(to)) => {
                (None, self.transport.neighbour_hops(to.interface_index))
            }
            None => match self.transport.path(dest) {
                Some(path) if path.needs_relay() => (path.next_hop, path.hops),
                Some(path) => (None, path.hops),
                None => (None, 1),
            },
        }
    }

    /// Send a link request of this node: the one place that does, so the first
    /// request and a repeat cannot differ in where they go. Returns whether it
    /// was routed; `false` is a broadcast on every interface.
    pub(super) fn send_link_request(
        &mut self,
        link_id: &LinkId,
        route: Option<&LinkRoute>,
        dest: &[u8; TRUNCATED_HASHBYTES],
        packet: &[u8],
    ) -> bool {
        match route {
            Some(LinkRoute::Relay(via)) => self
                .transport
                .send_on_interface(via.interface_index, packet)
                .is_ok(),
            Some(LinkRoute::Toward(to)) => self
                .transport
                .send_to_neighbour(to.interface_index, to.peer, packet)
                .is_ok(),
            None => {
                let routed = self.transport.send_to_destination(dest, packet).is_ok();
                if !routed {
                    self.send_link_request_broadcast(packet);
                }
                self.direct_link_dialled(link_id, routed.then_some(dest)); // (leviculum#136)
                routed
            }
        }
    }
}
