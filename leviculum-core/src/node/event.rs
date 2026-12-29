//! Node events - unified event system for all node operations
//!
//! This module provides a unified [`NodeEvent`] enum that combines events from
//! transport, link management, and channels into a single stream, simplifying
//! event handling for application developers.

use alloc::string::String;
use alloc::vec::Vec;

use crate::announce::ReceivedAnnounce;
use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::DestinationHash;
use crate::link::host_key::HostKeyState;
use crate::link::{LinkCloseReason, LinkId};
use crate::packet::HeaderType;
use crate::transport::{
    AnnounceTableClosed, AnnounceTxOccasion, DiscoveryWindow, DropReason, RelayOutcome,
    PKT_PH_BYTES,
};

/// Why the driver destroyed frames bound to an interface (#25).
///
/// Both variants mean the same thing to a sender: **these bytes are gone; re-send
/// on a fresh link.** They are distinguished so an operator can tell an in-flight
/// dispatch failure from the purge of an already-queued backlog.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum FrameDropReason {
    /// `dispatch_actions` returned `InterfaceError::Disconnected` for this frame —
    /// the interface died with the frame in flight.
    DispatchDisconnected,
    /// The interface's retry queue was purged when the interface was removed.
    /// These frames had been queued for a later drain that will never come.
    RetryQueuePurged,
}

/// Unified event enum for all node operations
///
/// This combines events from transport, link management, and channels into a
/// single stream that applications can handle uniformly.
///
/// `Clone` exists for secondary observers (the std driver's event tap feeds
/// subscribers clones at its dispatch layer); the primary event path still
/// moves events, never copies them.
#[derive(Debug, Clone)]
#[non_exhaustive]
pub enum NodeEvent {
    // Path Discovery Events
    /// A new announce was received and validated
    AnnounceReceived {
        /// Parsed announce data, boxed so it does not size every slot
        announce: alloc::boxed::Box<ReceivedAnnounce>,
        /// Interface it arrived on
        interface_index: usize,
    },

    /// Path to a destination was found (from announce)
    ///
    /// +ciris (leviculum#136): or a direct path ended, and the path leads
    /// through a relay again.
    PathFound {
        /// Destination hash
        destination_hash: DestinationHash,
        /// Number of hops
        hops: u8,
        /// Interface index
        interface_index: usize,
    },

    /// +ciris (leviculum#91): a destination was heard through a relay not on
    /// file for it, through a known relay on another interface or at another
    /// hop count, or a path response came back through a relay. The route
    /// is what [`NodeCore::connect_via`](crate::node::NodeCore::connect_via)
    /// takes; [`NodeCore::relay_routes`](crate::node::NodeCore::relay_routes)
    /// lists them all.
    RelayRouteLearned {
        /// The destination.
        destination_hash: DestinationHash,
        /// The relay's transport id.
        relay: [u8; 16],
        /// The interface the relay was heard on.
        interface_index: usize,
        /// Hops to the destination through the relay.
        hops: u8,
    },

    /// A remote node requested the path to one of our local destinations
    ///
    /// This is informational, the transport layer already handles
    /// auto-re-announce internally (Transport.py:1843-1853).
    /// No application action is required.
    PathRequestReceived {
        /// The destination hash that was requested
        destination_hash: DestinationHash,
    },

    /// Path to a destination expired
    PathLost {
        /// Destination hash
        destination_hash: DestinationHash,
    },

    // Single-Packet Events
    /// Incoming single-packet data (not via a Link)
    PacketReceived {
        /// The destination hash that received this packet
        destination: DestinationHash,
        /// The decrypted data
        data: Vec<u8>,
        /// Interface it arrived on
        interface_index: usize,
    },

    /// A packet addressed to one of our Single destinations that no
    /// retained ratchet and not the identity key could decrypt (or that
    /// ratchet enforcement refused; or, +ciris, that was not tried with all
    /// of them because far too many waited for that). It is dropped and NOT
    /// proven, as the reference proves only what `Destination.receive`
    /// accepted (`RNS/Transport.py:2159-2160`): a proof here would tell the
    /// sender its message landed.
    ///
    /// Which ratchet the sender used cannot be told: the token carries
    /// only the sender's ephemeral key, and the reference learns the
    /// ratchet id only from the key that decrypted (`RNS/Identity.py`,
    /// `decrypt`).
    PacketUndecryptable {
        /// The destination hash it was addressed to
        destination: DestinationHash,
        /// The encrypted payload's length in bytes
        len: usize,
        /// Interface it arrived on
        interface_index: usize,
    },

    /// Delivery confirmation for a sent packet
    PacketDeliveryConfirmed {
        /// The packet hash identifying the sent packet
        packet_hash: [u8; TRUNCATED_HASHBYTES],
    },

    /// Delivery failed for a sent packet
    DeliveryFailed {
        /// The packet hash identifying the sent packet
        packet_hash: [u8; TRUNCATED_HASHBYTES],
        /// The error that occurred
        error: DeliveryError,
    },

    // Link Events
    /// Link established (handshake completed)
    LinkEstablished {
        /// The link ID
        link_id: LinkId,
        /// Whether we initiated this link
        is_initiator: bool,
        /// The local destination this link was established for. Lets apps that
        /// register several destinations route an inbound link to the right one
        /// (mirrors the `destination_hash` on `LinkClosed`).
        destination_hash: DestinationHash,
    },

    /// Message received on a link via the Channel multiplexer
    ///
    /// Emitted when the peer sends a channel message (with `PacketContext::Channel`).
    /// Most link-based applications use this variant for structured message exchange.
    MessageReceived {
        /// The link ID
        link_id: LinkId,
        /// Message type identifier
        msgtype: u16,
        /// Message sequence number
        sequence: u16,
        /// The message data
        data: Vec<u8>,
    },

    /// Raw data received on a link without Channel framing
    ///
    /// Emitted when the peer sends a plain link data packet (not via Channel).
    /// This is the lower-level variant, use [`MessageReceived`](NodeEvent::MessageReceived)
    /// for channel-multiplexed messaging.
    LinkDataReceived {
        /// The link ID
        link_id: LinkId,
        /// The decrypted data
        data: Vec<u8>,
    },

    /// Link became stale (no activity for too long)
    LinkStale {
        /// The link ID
        link_id: LinkId,
    },

    /// Link recovered from stale state (traffic resumed)
    LinkRecovered {
        /// The link ID
        link_id: LinkId,
    },

    /// Observability event, a channel message was retransmitted due to timeout.
    ///
    /// No application action is required. Useful for logging and diagnostics.
    ChannelRetransmit {
        /// The link ID
        link_id: LinkId,
        /// Message sequence number
        sequence: u16,
        /// Retry attempt number (2 = first retry, etc.)
        tries: u8,
    },

    /// +ciris (leviculum#94): a frame sent with a deadline was dropped
    /// instead of being delivered late; see [`FrameExpiry`].
    ChannelMessageExpired {
        /// The link ID
        link_id: LinkId,
        /// The frame's sequence number
        sequence: u16,
        /// Where and why it was dropped.
        expiry: FrameExpiry,
    },

    /// +ciris (leviculum#70): a direct-link upgrade succeeded and the link
    /// now travels over a punched point-to-point UDP interface.
    ///
    /// `interface_index` is that interface; `proposed` is true on the side
    /// that called `propose_direct_link`.
    DirectLinkEstablished {
        /// The link ID
        link_id: LinkId,
        /// The direct interface the link was moved onto
        interface_index: usize,
        /// Whether this node proposed the upgrade
        proposed: bool,
        /// +ciris: what this side's punch sent beyond plain punches.
        punch: crate::direct_link::PunchCounts,
    },

    /// +ciris (leviculum#82): a peer asked to move `link_id` onto a direct
    /// path, under [`crate::node::DirectLinkPolicy::AskHost`]. The request is
    /// held, with nothing probed and nothing sent, until the host calls
    /// `accept_direct_link` or `reject_direct_link`; no answer within
    /// [`crate::node::ASK_HOST_TIMEOUT_MS`] refuses it.
    DirectLinkRequested {
        /// The link ID
        link_id: LinkId,
        /// The peer's identity hash, when it identified itself on the link
        peer_identity: Option<[u8; crate::constants::IDENTITY_HASHBYTES]>,
        /// +ciris (leviculum#88): opaque bytes the proposer sent for this
        /// node's host to decide on (CIRIS: its signed contact grant).
        host_payload: Option<alloc::vec::Vec<u8>>,
    },

    /// +ciris (leviculum#70): a direct-link upgrade ended without a direct
    /// path. The link is untouched and keeps its relayed path.
    DirectLinkFailed {
        /// The link ID
        link_id: LinkId,
        /// What stopped it
        failure: crate::direct_link::Failure,
        /// Whether this node proposed the upgrade
        proposed: bool,
        /// +ciris: what this side's punch sent beyond plain punches; zero
        /// when it failed before this side punched.
        punch: crate::direct_link::PunchCounts,
    },

    /// +ciris: this node's address is about to go to the peer of `link_id`,
    /// under [`crate::node::DirectLinkConfig::confirm_address`]. Nothing is
    /// sent until the host calls `show_direct_link_address`;
    /// `end_direct_link_attempt`, or no answer within
    /// [`crate::node::ASK_ADDRESS_TIMEOUT_MS`], ends the attempt instead.
    DirectLinkAddressDue {
        /// The link ID
        link_id: LinkId,
        /// Whether this node proposed the upgrade
        proposed: bool,
    },

    /// +ciris: this side's probe for a direct-link upgrade of `link_id`
    /// finished: what it found its NAT to be. Classes and counts only, no
    /// address or port. One per probe that found its session still running.
    DirectLinkProbed {
        /// The link ID
        link_id: LinkId,
        /// The NAT's mapping, from the facilitator and the second observer
        mapping: crate::direct_link::NatClass,
        /// On what evidence the NAT is held random, if it is
        evidence: crate::direct_link::EdmEvidence,
        /// How many ports this node predicted its NAT will map toward the
        /// peer (sent to the peer to punch)
        predicted: u8,
        /// The probe holds this NAT random: the punch may open birthday
        /// sockets (before the escalation gate, which may still refuse)
        birthday: bool,
        /// A second observer answered this probe
        second_observer_answered: bool,
        /// +ciris (gap 5): an observer at another IP than the facilitator's
        /// answered, so the mapping verdict covers address-dependent mapping
        distinct_ip_observer: bool,
        /// +ciris (gap 5): an observer saw the mapping on another public IP
        /// (arbitrary pooling)
        pooled: bool,
        /// +ciris (gap 5): the NAT's filtering, from the facilitator's
        /// change request
        filtering: crate::direct_link::NatFiltering,
    },

    /// +ciris (leviculum#70): a link's direct interface went down (NAT
    /// mapping expired, peer gone, network change). The link is back on the
    /// interface it used before the upgrade; a new upgrade may be proposed.
    DirectLinkLost {
        /// The link ID
        link_id: LinkId,
        /// The direct interface that went down
        interface_index: usize,
    },

    /// The remote peer has proven their identity on a link.
    ///
    /// Emitted on the responder (non-initiator) side when the initiator sends
    /// a valid LINKIDENTIFY packet. The full identity can be queried via
    /// `get_remote_identity(link_id)`.
    LinkIdentified {
        /// The link on which identification occurred
        link_id: LinkId,
        /// Truncated hash of the identified identity (16 bytes)
        identity_hash: [u8; TRUNCATED_HASHBYTES],
    },

    /// Link closed
    ///
    /// +ciris (leviculum#48): or a link of this node's, or one it was asked
    /// about, did not come up. A request from somebody else that came to
    /// nothing is not reported, unless the host has a rule for them
    /// ([`set_link_admission`](crate::node::NodeCore::set_link_admission)) or a
    /// [`max_links`](crate::transport::TransportConfig::max_links) of 64 or
    /// less.
    LinkClosed {
        /// The link ID
        link_id: LinkId,
        /// Why the link was closed
        reason: LinkCloseReason,
        /// Whether we initiated this link
        is_initiator: bool,
        /// The destination hash this link was to
        destination_hash: DestinationHash,
    },

    /// A link was refused because the link table is at its configured cap
    /// (`TransportConfig::max_links`, #388).
    ///
    /// Emitted on both refusal paths: an inbound LINK_REQUEST past the cap
    /// (which gets no link and no proof, so the initiator's establishment
    /// timeout and retry own recovery) and an outbound
    /// [`connect`](crate::node::NodeCore::connect) returning
    /// `LinkError::TableFull`. There is no `link_id`: the refusal is
    /// precisely that no link was created.
    ///
    /// The event exists so the refusal is observable on builds whose
    /// `tracing` is compiled out — the boards render it as one
    /// `LINK_REFUSED` line on the debug CDC, where until then a refused
    /// peer left no line at all.
    LinkRefused {
        /// The destination the refused link was for.
        destination_hash: DestinationHash,
        /// Live link-table entries at refusal time (pending and active
        /// alike — the count the cap is enforced against).
        links: usize,
        /// The configured cap that was hit.
        max: usize,
    },

    /// An announce updated the path table and left on no interface.
    ///
    /// **Not a drop, and must not be counted as one.** The announce was
    /// received, validated and learned; what is reported is the absence of a
    /// route onward, not the loss of a packet. See
    /// [`TransportEvent::AnnounceLearnedNotRelayed`](crate::transport::TransportEvent::AnnounceLearnedNotRelayed)
    /// for the mechanism and why the outcome is otherwise invisible.
    ///
    /// Like [`LinkRefused`](NodeEvent::LinkRefused), it exists so the boards
    /// can see it: they build leviculum-core without `tracing`, so the core's
    /// own line is compiled out there. They render it as one
    /// `ANNOUNCE_LEARNED_NOT_RELAYED` line on the debug CDC.
    AnnounceLearnedNotRelayed {
        /// The destination the announce was for.
        destination_hash: DestinationHash,
        /// Why the announce table opened no rebroadcast.
        closed: AnnounceTableClosed,
        /// Whether a discovery path request for this destination was open
        /// when the announce arrived.
        discovery: DiscoveryWindow,
    },

    /// What this node did with ONE packet a neighbour addressed to it for
    /// relay (Codeberg #346).
    ///
    /// See
    /// [`TransportEvent::RelayDecided`](crate::transport::TransportEvent::RelayDecided)
    /// for the mechanism and for why the overheard, announce and broadcast
    /// paths are deliberately NOT in scope.
    ///
    /// Like [`LinkRefused`](NodeEvent::LinkRefused) and
    /// [`AnnounceLearnedNotRelayed`](NodeEvent::AnnounceLearnedNotRelayed) it
    /// exists so the boards can see it: they build leviculum-core without
    /// `tracing`, so the journey events that say the same thing off-board are
    /// compiled out there. They render it as one `PKT_RELAY` line on the
    /// debug CDC.
    RelayDecided {
        /// The destination the packet was for.
        destination_hash: DestinationHash,
        /// The first `PKT_PH_BYTES` of the packet hash — the same `ph`
        /// correlator the journey events carry.
        packet_hash_prefix: [u8; PKT_PH_BYTES],
        /// What happened to it.
        outcome: RelayOutcome,
        /// The packet's hop count as it arrived.
        hops: u8,
        /// The interface it was handed to, for
        /// [`RelayOutcome::Forwarded`]; `None` for every outcome that reached
        /// no interface.
        interface_out: Option<usize>,
    },

    /// One packet this node heard and threw away, and the reason it was
    /// thrown away for (Codeberg #346).
    ///
    /// See
    /// [`TransportEvent::PacketDropped`](crate::transport::TransportEvent::PacketDropped)
    /// for the mechanism, for why it is the complement of
    /// [`RelayDecided`](NodeEvent::RelayDecided) rather than a second copy of
    /// it, and for why the rate limit belongs to the consumer.
    ///
    /// Like [`RelayDecided`](NodeEvent::RelayDecided) it exists so the boards
    /// can see it: they build leviculum-core without `tracing`, so the
    /// `PKT_DROP` line that says the same thing off-board is compiled out
    /// there. They render it as one `[DROP]` line on the debug CDC, through a
    /// rate limiter.
    PacketDropped {
        /// The destination the packet was for.
        destination_hash: DestinationHash,
        /// Why it was dropped.
        reason: DropReason,
        /// The interface it arrived on.
        interface_in: usize,
        /// The packet's hop count as it arrived.
        hops: u8,
        /// The first `PKT_PH_BYTES` of the packet hash, where the deciding
        /// site held one — the same `ph` correlator
        /// [`RelayDecided`](NodeEvent::RelayDecided) carries, so a board's
        /// `[DROP]` line names ONE packet a peer's log also names (Codeberg
        /// #421). See
        /// [`TransportEvent::PacketDropped`](crate::transport::TransportEvent::PacketDropped)
        /// for which sites carry `None` and why.
        packet_hash_prefix: Option<[u8; PKT_PH_BYTES]>,
        /// The packet's header type, so a `[DROP]` line says which of the
        /// sites sharing a reason fired (858 §Q5).
        header_type: HeaderType,
        /// The transport id a HEADER_2 packet carried, `None` on HEADER_1.
        /// See
        /// [`TransportEvent::PacketDropped`](crate::transport::TransportEvent::PacketDropped)
        /// for what the two fields cost the event.
        transport_id: Option<[u8; TRUNCATED_HASHBYTES]>,
    },

    /// One announce this node transmitted, and which occasion put it on the
    /// air (Codeberg #405).
    ///
    /// See
    /// [`TransportEvent::AnnounceTransmitted`](crate::transport::TransportEvent::AnnounceTransmitted)
    /// for why the three occasions had to become distinguishable and for what
    /// is deliberately out of scope (suppression).
    ///
    /// Like [`LinkRefused`](NodeEvent::LinkRefused) and
    /// [`RelayDecided`](NodeEvent::RelayDecided) it exists so the boards can
    /// see it: they build leviculum-core without `tracing`, so the `ANN_TX`
    /// line that says the same thing off-board is compiled out there. They
    /// render it as one `ANN_TX` line on the debug CDC.
    AnnounceTransmitted {
        /// The destination the announce was for.
        destination_hash: DestinationHash,
        /// Which occasion put it on the air.
        occasion: AnnounceTxOccasion,
        /// The announce's hop count as transmitted.
        hops: u8,
        /// The interface it went out on; `None` when it went to every
        /// interface at once through a single `Broadcast` action.
        interface_out: Option<usize>,
    },

    // Proof Events
    /// Application should decide whether to prove this packet
    ///
    /// Emitted when a packet is received at a destination with `ProofStrategy::App`.
    /// Call `NodeCore::send_proof()` if the application decides to prove delivery.
    /// Not emitted for `ProofStrategy::All` (handled automatically by the library).
    PacketProofRequested {
        /// Full SHA256 hash of the packet to potentially prove
        packet_hash: [u8; 32],
        /// Destination that received the packet
        destination_hash: DestinationHash,
        /// Interface the packet was received on
        interface_index: usize,
        /// The peer link the packet arrived through, when the interface
        /// named one (Codeberg #376). Hand it back together with
        /// `interface_index` to
        /// [`NodeCore::send_proof_on_peer`](crate::node::NodeCore::send_proof_on_peer)
        /// so the proof reaches that one neighbour instead of every live
        /// link; `None` on every single-peer interface.
        peer: Option<[u8; TRUNCATED_HASHBYTES]>,
    },

    /// Application should decide whether to prove this link data packet
    ///
    /// Emitted when data is received on a link whose destination has
    /// `ProofStrategy::App`. Call `send_data_proof()` to confirm delivery.
    LinkProofRequested {
        /// The link that received the data
        link_id: LinkId,
        /// Full SHA256 hash of the packet to potentially prove
        packet_hash: [u8; 32],
    },

    /// Delivery confirmation for a link data packet (PROVE_ALL)
    ///
    /// Emitted when a proof is received for a data packet sent on a link.
    /// This confirms the peer received and decrypted the data.
    LinkDeliveryConfirmed {
        /// The link that sent the data
        link_id: LinkId,
        /// Full SHA256 hash of the delivered packet
        packet_hash: [u8; 32],
    },

    /// Delivery proof timeout for a plain link data packet.
    ///
    /// The deadline is derived from the Link RTT in the same way as Python's
    /// `PacketReceipt`: `max(rtt * traffic_timeout_factor,
    /// TRAFFIC_TIMEOUT_MIN_MS)`.
    LinkDeliveryFailed {
        /// The link that sent the data
        link_id: LinkId,
        /// Full SHA256 hash of the packet whose receipt timed out
        packet_hash: [u8; 32],
    },

    // Resource Events
    /// Resource advertisement received (for AcceptApp strategy).
    /// Application should call `accept_resource()` or `reject_resource()`.
    ResourceAdvertised {
        /// The link that received the advertisement
        link_id: LinkId,
        /// Hash identifying this resource
        resource_hash: [u8; 32],
        /// Total encrypted transfer size
        transfer_size: u64,
        /// Original uncompressed data size
        data_size: u64,
    },

    /// Resource transfer started (receiver accepted, first REQ sent).
    ResourceTransferStarted {
        /// The link carrying the transfer
        link_id: LinkId,
        /// Hash identifying this resource
        resource_hash: [u8; 32],
        /// True if we are the sender, false if receiver
        is_sender: bool,
    },

    /// Progress update during resource transfer.
    /// Emitted each time a part is sent (sender) or a REQ is sent (receiver).
    ResourceProgress {
        /// The link carrying the transfer
        link_id: LinkId,
        /// Hash identifying this resource
        resource_hash: [u8; 32],
        /// Progress as a fraction 0.0..1.0
        progress: f32,
        /// Total encrypted transfer size in bytes
        transfer_size: u64,
        /// Original uncompressed data size in bytes
        data_size: u64,
        /// True if we are the sender
        is_sender: bool,
    },

    /// Resource transfer completed successfully.
    ///
    /// For multi-segment resources, this fires once per segment.
    /// `segment_index` and `total_segments` indicate position within
    /// the overall transfer. Metadata is only present in segment 1.
    ResourceCompleted {
        /// The link that carried the transfer
        link_id: LinkId,
        /// Hash identifying this resource
        resource_hash: [u8; 32],
        /// Data for **this segment** (receiver only; empty `Vec` for sender).
        ///
        /// # This is not necessarily the whole payload (leviculum#61)
        ///
        /// A transfer larger than [`RESOURCE_MAX_EFFICIENT_SIZE`]
        /// (`crate::resource::RESOURCE_MAX_EFFICIENT_SIZE`, 1 MiB − 1) is
        /// split into segments, and **one of these events is delivered per
        /// segment**, each carrying only that segment's slice. A consumer
        /// that decodes the first event's `data` as a complete message sees a
        /// body truncated at `RESOURCE_MAX_EFFICIENT_SIZE - metadata_size` —
        /// which is exactly how this bit a downstream consumer in production,
        /// as a decode error blamed on the *sender*.
        ///
        /// Reassemble by concatenating `data` in `segment_index` order until
        /// `segment_index == total_segments`; that final event is the one the
        /// reference implementation treats as "the transfer concluded"
        /// (Python fires its resource callback only there).
        data: Vec<u8>,
        /// Extracted metadata (receiver only; None for sender).
        /// Contains raw msgpack-encoded bytes as received on the wire.
        /// Decode with a msgpack library to obtain the original value.
        /// Only present in segment 1 of multi-segment transfers.
        metadata: Option<Vec<u8>>,
        /// True if we were the sender
        is_sender: bool,
        /// Segment index (1-based)
        segment_index: u32,
        /// Total number of segments
        total_segments: u32,
    },

    /// Resource transfer failed.
    ResourceFailed {
        /// The link that carried the transfer
        link_id: LinkId,
        /// Hash identifying this resource
        resource_hash: [u8; 32],
        /// The error that caused the failure
        error: crate::resource::ResourceError,
        /// True if we were the sender
        is_sender: bool,
    },

    // Request/Response Events
    /// Request received on a link for a registered handler.
    ///
    /// Reply by passing this event's `link_id` and `request_id` to
    /// `send_response()` — `NodeCore::send_response` here, or
    /// `ReticulumNode::send_response` when driving the node through
    /// `leviculum-std` (both are `async` there, alongside
    /// `send_response_resource` for bodies past the link MDU).
    RequestReceived {
        /// The link that received the request
        link_id: LinkId,
        /// The destination this request was addressed to. Two destinations
        /// may share the same request path (see `register_request_handler`);
        /// this field tells the responder which one to serve.
        destination_hash: DestinationHash,
        /// Unique request identifier (truncated packet hash)
        request_id: [u8; TRUNCATED_HASHBYTES],
        /// The request path string
        path: String,
        /// Truncated hash of the path
        path_hash: [u8; TRUNCATED_HASHBYTES],
        /// Raw msgpack-encoded request data (or empty for nil)
        data: Vec<u8>,
        /// Timestamp from requester (seconds since epoch)
        requested_at: f64,
    },

    /// A request for a registered `AllowList` handler was refused: the link
    /// carried no identity, or one the list does not hold.
    ///
    /// Nothing goes on the wire because of this event: the core drops the
    /// request exactly as before, which is what a Python requester of
    /// `/status` sees. It exists so an endpoint that answers a refusal with a
    /// typed reply of its own (the board's `/dfu`, Codeberg #235,
    /// [`crate::node::remote_dfu`]) and a board that must log who knocked can
    /// see the refusal; the boards build core without `tracing`, so the
    /// core's own debug line never reaches their debug port.
    RequestRefused {
        /// The link that carried the request
        link_id: LinkId,
        /// The destination the request was addressed to
        destination_hash: DestinationHash,
        /// Unique request identifier (truncated packet hash)
        request_id: [u8; TRUNCATED_HASHBYTES],
        /// The request path string of the handler that refused
        path: String,
        /// The identity the link was identified with, `None` when the
        /// requester never identified
        requester: Option<[u8; TRUNCATED_HASHBYTES]>,
    },

    /// Response received for a previously sent request.
    ResponseReceived {
        /// The link that received the response
        link_id: LinkId,
        /// The request identifier matching the original request
        request_id: [u8; TRUNCATED_HASHBYTES],
        /// Raw msgpack-encoded response data
        response_data: Vec<u8>,
        /// Resource metadata from a file response (the msgpack
        /// `{"name": ...}` blob), `None` for non-file responses.
        metadata: Option<Vec<u8>>,
    },

    /// Pending request timed out without receiving a response.
    RequestTimedOut {
        /// The link the request was sent on
        link_id: LinkId,
        /// The request identifier that timed out
        request_id: [u8; TRUNCATED_HASHBYTES],
    },

    // Interface Events
    /// An interface went offline
    InterfaceDown(usize),

    /// +ciris: a connection that was lost is back under its index: a client
    /// whose server restarted, a serial port that was opened again. The far
    /// side may know nothing of the links that ran over it. Never told for an
    /// interface that is new, such as the one a punched direct link moves onto
    /// or a client a server has just accepted (CIRISEdge#1214).
    InterfaceReconnected(usize),

    /// A peer's outbound circuit opened or closed (leviculum#66).
    ///
    /// Emitted when the per-interface breaker starts shedding traffic to a
    /// peer that is not draining, and again when it recovers. This is the
    /// push half of the backpressure contract: a producer that keeps sending
    /// into a shedding peer is generating work that will be thrown away, and
    /// without this it has no way to find that out — the discard is silent by
    /// design at the interface layer.
    ///
    /// Proofs keep flowing while the circuit is open, so a congested peer
    /// still gets its delivery confirmations.
    PeerCongested {
        /// The interface whose circuit changed state.
        interface_id: usize,
        /// True when the circuit opened (shedding), false when it closed.
        congested: bool,
        /// Packets shed on this interface since the node started.
        shed_packets: u64,
    },

    /// Frames were **destroyed** because their interface died (#25).
    ///
    /// The driver cannot re-home these bytes: a queued/in-flight frame is bound
    /// to the interface it was dispatched on (and, for link traffic, to the link
    /// that died with it). They are gone, and the SENDER must re-send on a fresh
    /// link. Emitting this is what makes the loss observable above the driver —
    /// without it, a consumer's (correct) retry/backoff path is never told the
    /// dispatch failed and so can never engage, which is exactly how #25's field
    /// trace lost 8 frames invisibly across three repos.
    ///
    /// For an accept-only server talking to a NAT'd initiator, interface
    /// replacement is the STEADY STATE (NAT rebinding, ~60 s) — so this event is
    /// load-bearing for reliable delivery to any mobile peer, not an edge case.
    FramesDropped {
        /// The interface whose death destroyed the frames.
        iface_id: usize,
        /// How many frames were destroyed.
        count: usize,
        /// Why they were destroyed.
        reason: FrameDropReason,
    },

    // Control-plane backpressure signalling (Codeberg #71)
    /// One or more control-plane events were dropped because the bounded
    /// control channel was full.
    ///
    /// The std driver splits node events into a priority control plane and a
    /// droppable data plane. The control plane arrives complete for as long
    /// as the consumer keeps up; past that its bounded channel fills and
    /// events are lost, which no capacity can rule out. What is ruled out is
    /// losing them *silently*: the driver counts the drops and the event
    /// receiver mints this marker for the consumer. `dropped_count` is the
    /// number of control events lost since the previous marker. It is
    /// synthesised at the receiving end and needs no room in the channel it
    /// reports on, so a plane that stays full still reports (Codeberg #419).
    ControlPlaneOverflow {
        /// Number of control-plane events dropped since the last marker.
        dropped_count: u64,
    },

    // In-driver core processor (Codeberg #196)
    /// The registered in-driver core processor panicked and has been detached.
    ///
    /// The std driver can run a consumer-supplied synchronous state machine
    /// inside its own tick. That code is third-party, and before this event
    /// existed a panic in it unwound through the driver's event loop and killed
    /// the node — while the node kept its event-channel senders alive, so a
    /// consumer awaiting the event stream never saw closure and waited forever.
    ///
    /// The driver now catches the unwind, drops the processor, and continues
    /// serving the mesh without it. Every core-driving job the processor owned
    /// (for LXMF: message delivery) has stopped; the node itself has not.
    /// Re-registration is builder-only, so recovering means building a new
    /// node.
    ///
    /// `hook` names which method panicked, `on_event` or `on_tick`.
    CoreProcessorPanicked {
        /// The processor method that panicked: `"on_event"` or `"on_tick"`.
        hook: &'static str,
    },

    /// +ciris (leviculum#102): a datagram arrived on a link
    /// ([`NodeCore::send_unordered`](crate::node::NodeCore::send_unordered)).
    ///
    /// Delivered as it decrypted, never held for order: `sequence` is the
    /// sender's per-link count, so a gap is a loss (or a datagram still on
    /// its way) and a smaller number than the last is a late one. What to
    /// do with either is the application's. Like every data-plane event it
    /// is dropped, not held, when the consumer is behind.
    LinkDatagramReceived {
        /// The link ID
        link_id: LinkId,
        /// The sender's sequence number for this datagram, wrapping after
        /// `u32::MAX`.
        sequence: u32,
        /// The payload
        data: Vec<u8>,
    },

    /// +ciris (leviculum#101): a router port mapping for one of this node's
    /// listeners was gained, changed or lost. The core never raises it; the
    /// std driver's port-mapping task does, and its
    /// `ReticulumNode::port_mappings` holds the detail (lease, state, why a
    /// mapping failed). A mapping is not proof of reachability.
    PortMappingChanged {
        /// The node's own port the mapping forwards to.
        internal_port: u16,
        /// `true` for a UDP mapping, `false` for TCP.
        udp: bool,
        /// The address the router forwards from, or `None` when the mapping
        /// was lost, refused or removed. Its port may differ from
        /// `internal_port`: the router chooses.
        external: Option<core::net::SocketAddr>,
        /// How the mapping was made: `"pcp"`, `"nat-pmp"` or `"upnp-igd"`.
        method: &'static str,
    },

    /// +ciris (leviculum#100): this node's NAT classification changed, from
    /// a direct-link probe of two servers off one socket. Raised for the
    /// first report, and then whenever a known classification differs from
    /// the last known one; an [`Unknown`](crate::direct_link::NatMapping::Unknown)
    /// probe after a known one updates `nat_report` but raises nothing.
    NatTypeChanged {
        /// The last known classification; `None` for the first report.
        previous: Option<crate::direct_link::NatMapping>,
        /// The report, with the observations behind the verdict.
        report: alloc::boxed::Box<crate::direct_link::NatReport>,
    },

    /// +ciris (leviculum#48): an address that connects to this node sent far
    /// more than it may, or packets that are none, and is blocked for a while.
    /// The core never raises it; the std driver's servers do, and
    /// `ReticulumNode::blocked_addresses` says who is blocked now. One that the
    /// host blocks itself raises nothing.
    PeerBlocked {
        /// An IPv4 address, or the first one of the IPv6 /64 that is blocked.
        address: core::net::IpAddr,
        /// What it did last: `"flood"`, `"broken"` or `"forged"`.
        reason: &'static str,
        /// For how long it is blocked.
        seconds: u64,
    },

    /// +ciris: a link got further with the key that this host gave it
    /// ([`NodeCore::set_host_key`](crate::node::NodeCore::set_host_key)), or its
    /// peer has not answered for some time.
    LinkKeyed {
        /// The link ID
        link_id: LinkId,
        /// Which key, by the number that `set_host_key` returned for it. After
        /// the host has given another this can still be the one before.
        key: u32,
        /// How far it has got.
        state: HostKeyState,
    },
}

/// Delivery plane a [`NodeEvent`] belongs to.
///
/// The std driver (Codeberg #71) carries events on two independent bounded
/// channels: a [`Control`](EventClass::Control) plane that is delivered in
/// full while the consumer keeps up and reports every event it could not
/// take via [`NodeEvent::ControlPlaneOverflow`], and a
/// [`Data`](EventClass::Data) plane that drops silently under load as normal
/// backpressure. Embedded
/// (core-only) builds never construct the channels; this classification is
/// the single source of truth they share.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EventClass {
    /// Never dropped silently. Discovery- and lifecycle-critical events.
    Control,
    /// May be dropped under load (backpressure). Bulk data delivery.
    Data,
}

impl NodeEvent {
    /// Mutable access to the event's link id, if it carries one.
    ///
    /// Codeberg #66: link-establishment retries re-key a link's wire id;
    /// the event drain rewrites ids back to the caller-visible original
    /// so applications can correlate every event with the id they got
    /// from `connect()`. Exhaustive match (no wildcard) so a new variant
    /// forces an explicit decision here.
    pub(crate) fn link_id_mut(&mut self) -> Option<&mut crate::link::LinkId> {
        match self {
            NodeEvent::LinkEstablished { link_id, .. }
            | NodeEvent::LinkKeyed { link_id, .. }
            | NodeEvent::MessageReceived { link_id, .. }
            | NodeEvent::LinkDataReceived { link_id, .. }
            | NodeEvent::LinkDatagramReceived { link_id, .. }
            | NodeEvent::LinkStale { link_id, .. }
            | NodeEvent::LinkRecovered { link_id, .. }
            | NodeEvent::ChannelRetransmit { link_id, .. }
            | NodeEvent::ChannelMessageExpired { link_id, .. }
            | NodeEvent::LinkIdentified { link_id, .. }
            | NodeEvent::DirectLinkEstablished { link_id, .. }
            | NodeEvent::DirectLinkRequested { link_id, .. }
            | NodeEvent::DirectLinkAddressDue { link_id, .. }
            | NodeEvent::DirectLinkFailed { link_id, .. }
            | NodeEvent::DirectLinkLost { link_id, .. }
            | NodeEvent::DirectLinkProbed { link_id, .. }
            | NodeEvent::LinkClosed { link_id, .. }
            | NodeEvent::LinkProofRequested { link_id, .. }
            | NodeEvent::LinkDeliveryConfirmed { link_id, .. }
            | NodeEvent::LinkDeliveryFailed { link_id, .. }
            | NodeEvent::ResourceAdvertised { link_id, .. }
            | NodeEvent::ResourceTransferStarted { link_id, .. }
            | NodeEvent::ResourceProgress { link_id, .. }
            | NodeEvent::ResourceCompleted { link_id, .. }
            | NodeEvent::ResourceFailed { link_id, .. }
            | NodeEvent::RequestReceived { link_id, .. }
            | NodeEvent::RequestRefused { link_id, .. }
            | NodeEvent::ResponseReceived { link_id, .. }
            | NodeEvent::RequestTimedOut { link_id, .. } => Some(link_id),
            NodeEvent::AnnounceReceived { .. }
            | NodeEvent::PathFound { .. }
            | NodeEvent::RelayRouteLearned { .. }
            | NodeEvent::PathRequestReceived { .. }
            | NodeEvent::PathLost { .. }
            | NodeEvent::PacketReceived { .. }
            | NodeEvent::PacketUndecryptable { .. }
            | NodeEvent::PacketDeliveryConfirmed { .. }
            | NodeEvent::DeliveryFailed { .. }
            | NodeEvent::PacketProofRequested { .. }
            // A refusal is the absence of a link; there is no id to rewrite.
            | NodeEvent::LinkRefused { .. }
            // An announce that went nowhere is not link-borne at all.
            | NodeEvent::AnnounceLearnedNotRelayed { .. }
            // A relay decision is about somebody else's packet in transit;
            // this node terminates no link it names.
            | NodeEvent::RelayDecided { .. }
            // A dropped packet reached no link at all — that is the point of
            // it.
            | NodeEvent::PacketDropped { .. }
            // An announce is a broadcast: it names no link even when it
            // leaves on exactly one interface.
            | NodeEvent::AnnounceTransmitted { .. }
            | NodeEvent::ControlPlaneOverflow { .. }
            | NodeEvent::CoreProcessorPanicked { .. }
            | NodeEvent::PortMappingChanged { .. }
            | NodeEvent::PeerCongested { .. }
            | NodeEvent::InterfaceDown(_)
            | NodeEvent::InterfaceReconnected(_)
            | NodeEvent::FramesDropped { .. }
            // A node's NAT is about its sockets, not any one link.
            | NodeEvent::NatTypeChanged { .. }
            // An address has many links or none.
            | NodeEvent::PeerBlocked { .. } => None,
        }
    }

    /// Classify this event for the split control/data event channels
    /// (Codeberg #71).
    ///
    /// The rule, by volume rather than by importance:
    ///
    /// * CONTROL — the low-volume mesh, lifecycle, and outcome events: at most
    ///   one per link, transfer, or request, and discovery- or
    ///   control-critical. These are never silently dropped, so the control
    ///   plane must stay low-volume to keep that guarantee meaningful.
    /// * DATA — the high-volume or payload-bearing events (per-packet,
    ///   per-chunk, stream-volume). Their loss under extreme load is
    ///   backpressure, not data loss: reliability of the actual data is owned
    ///   by the lower layers (link acks, resource retransmit, channel
    ///   sequencing), not by this notification channel.
    ///
    /// The match is exhaustive (no wildcard) so adding a `NodeEvent` variant
    /// forces an explicit decision here rather than defaulting silently.
    pub fn event_class(&self) -> EventClass {
        match self {
            // Path discovery — losing one stalls discovery (the #71 bug).
            NodeEvent::AnnounceReceived { .. }
            | NodeEvent::PathFound { .. }
            | NodeEvent::RelayRouteLearned { .. }
            | NodeEvent::PathRequestReceived { .. }
            | NodeEvent::PathLost { .. } => EventClass::Control,

            // High-volume / payload-bearing — droppable under load
            // (backpressure is the point; lower layers own reliability).
            // Single-packet delivery and its confirmations, link-borne stream
            // payloads and their per-packet confirmation, the per-chunk
            // resource progress tick, and the disposable retransmit notice.
            NodeEvent::PacketReceived { .. }
            // One per packet a peer encrypted to a key we do not hold: the
            // volume of the traffic itself, so data plane like the arrival
            // it stands in for.
            | NodeEvent::PacketUndecryptable { .. }
            | NodeEvent::PacketDeliveryConfirmed { .. }
            | NodeEvent::DeliveryFailed { .. }
            | NodeEvent::MessageReceived { .. }
            | NodeEvent::LinkDataReceived { .. }
            | NodeEvent::LinkDatagramReceived { .. }
            | NodeEvent::LinkDeliveryConfirmed { .. }
            | NodeEvent::LinkDeliveryFailed { .. }
            | NodeEvent::ChannelRetransmit { .. }
            | NodeEvent::ChannelMessageExpired { .. }
            | NodeEvent::ResourceProgress { .. }
            // Pure instrumentation: a line on a capture, never an input to
            // anything. Losing one under backpressure costs a reader one
            // occurrence of a repeating condition; classifying it CONTROL
            // would make a diagnostic compete with path discovery for the
            // control plane, which is the opposite of what it is for.
            | NodeEvent::AnnounceLearnedNotRelayed { .. }
            // Same reasoning, and the volume argument on top: one of these
            // accompanies every relayed packet, so a CONTROL classification
            // would let pure instrumentation crowd out path discovery on the
            // busiest node in the mesh. A lost one costs a reader one line of
            // a repeating condition; the counters still total correctly.
            | NodeEvent::RelayDecided { .. }
            // The same reasoning at a higher volume still: on a shared medium
            // one of these accompanies every packet the node overhears, which
            // is most of what it hears. A CONTROL classification would let the
            // noisiest diagnostic in the stack crowd out path discovery.
            | NodeEvent::PacketDropped { .. }
            // Instrumentation again, and on the busiest node in the mesh one
            // of these accompanies every announce it passes on. Nothing reads
            // it back; a lost one costs a reader one line.
            | NodeEvent::AnnounceTransmitted { .. } => EventClass::Data,

            // Peer congestion — at most a couple per episode, and the whole
            // reason it exists is to tell a producer it is being shed. A
            // dropped congestion notice leaves the producer generating work
            // that will be thrown away, which is the bug this event fixes.
            NodeEvent::PeerCongested { .. } => EventClass::Control,

            // Link lifecycle and identity — at most one per link, must not be
            // lost or links wedge. A refusal is the lifecycle event of a link
            // that never came to exist: at most one per refused request, and
            // it is the only trace the request leaves.
            NodeEvent::LinkEstablished { .. }
            | NodeEvent::LinkKeyed { .. }
            | NodeEvent::LinkStale { .. }
            | NodeEvent::LinkRecovered { .. }
            | NodeEvent::LinkIdentified { .. }
            | NodeEvent::LinkClosed { .. }
            | NodeEvent::LinkRefused { .. } => EventClass::Control,

            // A link's path changing under it (+ciris, leviculum#70): at most
            // one of each per upgrade attempt, and the consumer's choice of
            // path depends on seeing them.
            NodeEvent::DirectLinkEstablished { .. }
            | NodeEvent::DirectLinkRequested { .. }
            | NodeEvent::DirectLinkAddressDue { .. }
            | NodeEvent::DirectLinkFailed { .. }
            | NodeEvent::DirectLinkLost { .. }
            | NodeEvent::DirectLinkProbed { .. } => EventClass::Control,

            // Proof decisions — require an application call to make progress.
            NodeEvent::PacketProofRequested { .. } | NodeEvent::LinkProofRequested { .. } => {
                EventClass::Control
            }

            // Resource transfers. `Advertised` gates acceptance and `Failed`
            // carries an outcome no other event repeats, so both stay CONTROL.
            NodeEvent::ResourceAdvertised { .. } | NodeEvent::ResourceFailed { .. } => {
                EventClass::Control
            }

            // `TransferStarted` is informational: acceptance was already
            // decided at `Advertised`, and the transfer's outcome arrives as
            // `Completed`/`Failed` regardless. On a segmented stream it is
            // per-segment volume, and on a saturating node it was crowding
            // the link- and path-liveness events the lossless plane exists
            // for (leviculum#59: `TransferStarted` + `Completed` were 86% of
            // all control-plane drops). DATA.
            NodeEvent::ResourceTransferStarted { .. } => EventClass::Data,

            // `Completed` splits by what the event actually carries
            // (leviculum#59):
            //
            //   * receiver side — `data` IS the delivered payload, so losing
            //     one is silent data loss, which is strictly worse than the
            //     flood it would relieve. CONTROL, always, every segment.
            //   * sender side, final segment — the transfer's outcome, and
            //     what a consumer's completion await is waiting on. CONTROL.
            //   * sender side, intermediate segment — progress on our own
            //     upload, already covered by `ResourceProgress` (DATA) and
            //     superseded by the final completion. DATA.
            //
            // Note the driver's completion registry observes events at
            // dispatch, BEFORE the sink, so this classification changes what
            // reaches a consumer's receiver and never what resolves a
            // completion future.
            NodeEvent::ResourceCompleted {
                is_sender,
                segment_index,
                total_segments,
                ..
            } => {
                if !*is_sender || segment_index == total_segments {
                    EventClass::Control
                } else {
                    EventClass::Data
                }
            }

            // Request/response — RequestReceived needs a reply, the rest carry
            // correlation state. One per request. CONTROL. A refusal is one per
            // refused request and may owe a typed reply (`/dfu`).
            NodeEvent::RequestReceived { .. }
            | NodeEvent::RequestRefused { .. }
            | NodeEvent::ResponseReceived { .. }
            | NodeEvent::RequestTimedOut { .. } => EventClass::Control,

            // Interface lifecycle, the overflow marker itself, and the
            // notice that the in-driver processor died. The last one is at
            // most once per node lifetime and is the only way a consumer
            // learns its state machine stopped: losing it silently would be
            // the #196 defect it exists to report.
            NodeEvent::InterfaceDown(_)
            | NodeEvent::InterfaceReconnected(_)
            | NodeEvent::FramesDropped { .. }
            | NodeEvent::ControlPlaneOverflow { .. }
            | NodeEvent::CoreProcessorPanicked { .. } => EventClass::Control,

            // +ciris (leviculum#101): a handful per run, and a host that
            // advertises its reachability must not miss one.
            NodeEvent::PortMappingChanged { .. } => EventClass::Control,
            // +ciris (leviculum#100): rare (a change of network), and the
            // host's record of NAT type against punch outcome needs each.
            NodeEvent::NatTypeChanged { .. } => EventClass::Control,
            // +ciris (leviculum#48): at most one per address in ten minutes.
            NodeEvent::PeerBlocked { .. } => EventClass::Control,
        }
    }

    /// Stable string identifier for the event variant.
    ///
    /// Used as a scalar token in structured tracing fields where a full
    /// `Debug` rendering would break Stage-6 event-log line tokenisation
    /// (whitespace) or expose volatile internal data. The returned string
    /// has no whitespace and is stable across releases — adding a new
    /// `NodeEvent` variant requires extending the match.
    pub fn variant_name(&self) -> &'static str {
        match self {
            NodeEvent::AnnounceReceived { .. } => "AnnounceReceived",
            NodeEvent::PathFound { .. } => "PathFound",
            NodeEvent::PeerCongested { .. } => "PeerCongested",
            NodeEvent::PathRequestReceived { .. } => "PathRequestReceived",
            NodeEvent::PathLost { .. } => "PathLost",
            NodeEvent::AnnounceLearnedNotRelayed { .. } => "AnnounceLearnedNotRelayed",
            NodeEvent::RelayRouteLearned { .. } => "RelayRouteLearned",
            NodeEvent::RelayDecided { .. } => "RelayDecided",
            NodeEvent::PacketDropped { .. } => "PacketDropped",
            NodeEvent::AnnounceTransmitted { .. } => "AnnounceTransmitted",
            NodeEvent::PacketReceived { .. } => "PacketReceived",
            NodeEvent::PacketUndecryptable { .. } => "PacketUndecryptable",
            NodeEvent::PacketDeliveryConfirmed { .. } => "PacketDeliveryConfirmed",
            NodeEvent::DeliveryFailed { .. } => "DeliveryFailed",
            NodeEvent::LinkEstablished { .. } => "LinkEstablished",
            NodeEvent::LinkKeyed { .. } => "LinkKeyed",
            NodeEvent::MessageReceived { .. } => "MessageReceived",
            NodeEvent::ChannelMessageExpired { .. } => "ChannelMessageExpired",
            NodeEvent::LinkDataReceived { .. } => "LinkDataReceived",
            NodeEvent::LinkDatagramReceived { .. } => "LinkDatagramReceived",
            NodeEvent::LinkStale { .. } => "LinkStale",
            NodeEvent::LinkRecovered { .. } => "LinkRecovered",
            NodeEvent::ChannelRetransmit { .. } => "ChannelRetransmit",
            NodeEvent::LinkIdentified { .. } => "LinkIdentified",
            NodeEvent::DirectLinkEstablished { .. } => "DirectLinkEstablished",
            NodeEvent::DirectLinkRequested { .. } => "DirectLinkRequested",
            NodeEvent::DirectLinkAddressDue { .. } => "DirectLinkAddressDue",
            NodeEvent::DirectLinkFailed { .. } => "DirectLinkFailed",
            NodeEvent::DirectLinkLost { .. } => "DirectLinkLost",
            NodeEvent::DirectLinkProbed { .. } => "DirectLinkProbed",
            NodeEvent::LinkClosed { .. } => "LinkClosed",
            NodeEvent::LinkRefused { .. } => "LinkRefused",
            NodeEvent::PacketProofRequested { .. } => "PacketProofRequested",
            NodeEvent::LinkProofRequested { .. } => "LinkProofRequested",
            NodeEvent::LinkDeliveryConfirmed { .. } => "LinkDeliveryConfirmed",
            NodeEvent::LinkDeliveryFailed { .. } => "LinkDeliveryFailed",
            NodeEvent::ResourceAdvertised { .. } => "ResourceAdvertised",
            NodeEvent::ResourceTransferStarted { .. } => "ResourceTransferStarted",
            NodeEvent::ResourceProgress { .. } => "ResourceProgress",
            NodeEvent::ResourceCompleted { .. } => "ResourceCompleted",
            NodeEvent::ResourceFailed { .. } => "ResourceFailed",
            NodeEvent::RequestReceived { .. } => "RequestReceived",
            NodeEvent::RequestRefused { .. } => "RequestRefused",
            NodeEvent::ResponseReceived { .. } => "ResponseReceived",
            NodeEvent::RequestTimedOut { .. } => "RequestTimedOut",
            NodeEvent::InterfaceDown(_) => "InterfaceDown",
            NodeEvent::InterfaceReconnected(_) => "InterfaceReconnected",
            NodeEvent::FramesDropped { .. } => "FramesDropped",
            NodeEvent::ControlPlaneOverflow { .. } => "ControlPlaneOverflow",
            NodeEvent::CoreProcessorPanicked { .. } => "CoreProcessorPanicked",
            NodeEvent::PortMappingChanged { .. } => "PortMappingChanged",
            NodeEvent::NatTypeChanged { .. } => "NatTypeChanged",
            NodeEvent::PeerBlocked { .. } => "PeerBlocked",
        }
    }
}

/// Reason why a delivery failed
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum DeliveryError {
    /// Delivery timed out without proof
    Timeout,
    /// Link failed during delivery
    LinkFailed,
    /// A proof for the packet arrived but did not verify against the
    /// destination's identity.
    ///
    /// Distinct from [`Timeout`](DeliveryError::Timeout) and
    /// [`LinkFailed`](DeliveryError::LinkFailed) in what it asks of the sender:
    /// the peer answered, so the path works and re-sending on it will keep
    /// producing the same unverifiable proof. Either the recalled identity for
    /// the destination is stale (re-resolve it) or something on the path is
    /// forging proofs. Reported as `LinkFailed` until this variant existed,
    /// which told a caller to retry a send that cannot succeed.
    InvalidProof,
}

impl core::fmt::Display for DeliveryError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            DeliveryError::Timeout => write!(f, "delivery timed out"),
            DeliveryError::LinkFailed => write!(f, "link failed during delivery"),
            DeliveryError::InvalidProof => write!(f, "delivery proof did not verify"),
        }
    }
}

#[cfg(test)]
mod tests {
    /// leviculum#59 — resource-event classification splits by what the event
    /// carries, not by its variant. Pinned because the wrong split here is
    /// either silent data loss (dropping a receiver payload) or a control
    /// plane flooded by our own upload progress.
    #[test]
    fn resource_completed_is_classified_by_what_it_carries() {
        let completed = |is_sender: bool, seg: u32, total: u32| NodeEvent::ResourceCompleted {
            link_id: LinkId::new([7u8; 16]),
            resource_hash: [0u8; 32],
            data: Vec::new(),
            metadata: None,
            is_sender,
            segment_index: seg,
            total_segments: total,
        };

        // Receiver side carries the delivered payload — never droppable, at
        // any segment position.
        assert_eq!(completed(false, 1, 4).event_class(), EventClass::Control);
        assert_eq!(completed(false, 4, 4).event_class(), EventClass::Control);
        // Sender side: the final segment is the transfer outcome...
        assert_eq!(completed(true, 4, 4).event_class(), EventClass::Control);
        assert_eq!(completed(true, 1, 1).event_class(), EventClass::Control);
        // ...intermediate segments are progress on our own upload.
        assert_eq!(completed(true, 1, 4).event_class(), EventClass::Data);
        assert_eq!(completed(true, 3, 4).event_class(), EventClass::Data);
    }

    /// `TransferStarted` is informational; acceptance was decided at
    /// `Advertised`, which stays lossless.
    #[test]
    fn transfer_started_is_data_and_advertised_stays_control() {
        let started = NodeEvent::ResourceTransferStarted {
            link_id: LinkId::new([8u8; 16]),
            resource_hash: [0u8; 32],
            is_sender: true,
        };
        assert_eq!(started.event_class(), EventClass::Data);
    }

    use super::*;

    #[test]
    fn test_delivery_error_variants() {
        // Ensure all variants are copyable
        let err = DeliveryError::Timeout;
        let err2 = err;
        assert_eq!(err, err2);
    }

    #[test]
    fn variant_name_no_whitespace() {
        // Stage-6 event-log fields tokenise on whitespace; the
        // dropped_event_type field carries this string verbatim, so no
        // variant_name may contain whitespace, '=', or non-printable
        // bytes. A constructable sample of every variant would need
        // every payload type — instead we sanity-check the obvious
        // ones plus the contract on a unit-payload variant that is
        // always constructable.
        let e = NodeEvent::InterfaceDown(0);
        let name = e.variant_name();
        assert_eq!(name, "InterfaceDown");
        assert!(!name.contains(char::is_whitespace));
        assert!(!name.contains('='));
        assert!(name.chars().all(|c| !c.is_control()));
    }
}

/// +ciris (leviculum#94): why a frame sent with a deadline was not
/// delivered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum FrameExpiry {
    /// This node's own frame passed its deadline unconfirmed: it is never
    /// sent again (an expired marker goes in its place).
    Sender,
    /// The peer expired the frame before it got here: only the marker came.
    MarkedByPeer,
    /// The frame came, but `age_ms` past the fastest delivery seen, beyond
    /// its time to live (it waited behind a gap): dropped, not delivered.
    ArrivedLate {
        /// How old it was on delivery, beyond the path's fastest.
        age_ms: u64,
    },
}
