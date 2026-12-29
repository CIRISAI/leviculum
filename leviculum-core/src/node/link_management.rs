//! Link management methods for NodeCore
//!
//! This module contains all link-related methods on [`NodeCore`]:
//! connection establishment, acceptance, data transfer, packet routing,
//! and internal link packet processing (handshake, data, timeouts).

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::constants::{
    CHANNEL_DEFAULT_RTT_MS, CHANNEL_HELD_DRAIN_POLL_MS, DATA_RECEIPT_TIMEOUT_MS,
    KEEPALIVE_INITIATOR_BYTE, LINK_REQUEST_MAX_RETRIES, MODE_AES256_CBC, MS_PER_SECOND,
    PROOF_DATA_SIZE, TRAFFIC_TIMEOUT_FACTOR, TRAFFIC_TIMEOUT_MIN_MS, TRUNCATED_HASHBYTES,
};
use crate::destination::{DestinationHash, ProofStrategy};
use crate::due::pause_after_ms;
use crate::event_scalar::MsOrNone;
use crate::hex_fmt::{HexFmt, HexShort};
use crate::link::channel::{ChannelAction, ChannelError, Message, ReceiveOutcome};
use crate::link::host_key::{KeyNews, Under, SEALED_PROOF_LEN};
use crate::link::{Link, LinkCloseReason, LinkError, LinkId, LinkPhase, LinkState};
use crate::packet::{packet_hash, packet_hash_from_packet, Packet, PacketContext, PacketType};
use crate::traits::{Clock, Storage};
use crate::transport::DropReason;
use rand_core::CryptoRngCore;

use super::event::NodeEvent;
use super::send;
use super::{LinkStats, NodeCore, ResourceConclusion};

/// State for link establishment retry.
///
/// Stored per link_id in `NodeCore::link_retry_state`. When a link request
/// times out, the retry state determines whether to re-attempt (with fresh
/// ephemeral keys and a new link_id) or emit `LinkClosed::Timeout`.
#[derive(Debug, Clone)]
pub(super) struct LinkRetryState {
    pub remaining: u8,
    /// How many link requests this establishment has put on the air so far,
    /// counting the one `connect()` sent as attempt 1. Carried across the
    /// re-key so the death line can state how much of the budget was spent
    /// (Codeberg #327: a field log that showed one request and a death, with
    /// no way to tell that two more requests had gone out unlogged).
    pub attempt: u8,
    /// +ciris (leviculum#136): the direct path the request depends on, if any.
    pub over: Option<super::direct_link::DialledOver>,
}

/// The state of split request and response bodies (Codeberg #666), boxed
/// on `NodeCore::split_internal` and allocated only while one is in flight:
/// a board never splits (its per-segment bound refuses a segment 1), and
/// the node box is pinned to the byte by its heap budget.
#[derive(Default)]
pub(super) struct SplitInternal {
    /// Bodies being received, by link and the transfer's original hash.
    pub reassembly: BTreeMap<(LinkId, [u8; 32]), SplitReassembly>,
    /// Bodies being sent, by link: the tag each next segment is built
    /// with, valid only for the plan whose original hash it names.
    pub sends: BTreeMap<LinkId, SplitSend>,
}

impl SplitInternal {
    pub(super) fn is_empty(&self) -> bool {
        self.reassembly.is_empty() && self.sends.is_empty()
    }

    /// Estimated heap bytes (#388 census): both maps and the bodies held.
    pub(super) fn heap_bytes(&self) -> usize {
        use crate::heap_census as hc;
        core::mem::size_of::<Self>()
            + hc::btree_map_bytes(&self.reassembly)
            + hc::btree_map_bytes(&self.sends)
            + self
                .reassembly
                .values()
                .map(|r| r.data.capacity() + r.metadata.as_ref().map_or(0, |m| m.capacity()))
                .sum::<usize>()
    }
}

/// A split request or response being sent on a link.
pub(super) struct SplitSend {
    /// Segment 1's resource hash, which the link's segment plan carries; a
    /// tag naming another hash is stale and ignored.
    pub original_hash: [u8; 32],
    pub tag: crate::resource::outgoing::InternalRequestTag,
}

/// A request or response body arriving as a split resource, held until its
/// last segment (Codeberg #666).
///
/// Keyed in `SplitInternal::reassembly` by link and the
/// transfer's original hash, which every segment advertises as `o`. The
/// reference appends each assembled segment to a file named by that hash and
/// calls the request or response handler only after the last one
/// (`reference/Reticulum/RNS/Resource.py:708-738`); this is that file, in
/// memory.
pub(super) struct SplitReassembly {
    /// The segment index the next advertisement must carry; segments are
    /// advertised in order, each after the previous one's proof.
    pub next_index: u32,
    /// The transfer's segment count, the same on every advertisement.
    pub total_segments: u32,
    /// Hash of the segment currently transferring, so its failure ends the
    /// reassembly instead of leaving it to the link's close.
    pub current_hash: [u8; 32],
    /// The bodies of the segments assembled so far, in order.
    pub data: Vec<u8>,
    /// Segment 1's metadata, the only segment that carries any
    /// (Resource.py:696).
    pub metadata: Option<Vec<u8>>,
}

/// Outcome of trying to advance a split outgoing resource transfer after a
/// segment's proof arrives.
enum SegmentAdvance {
    /// The next segment was built and advertised; the transfer continues.
    Sent,
    /// No more segments; the transfer is complete. Carries the transfer's total
    /// segment count for the sender's ResourceCompleted event (1 when the
    /// transfer was never split).
    Done { total_segments: u32 },
    /// Building or advertising the next segment failed, or the link went away
    /// mid-transfer. The transfer did NOT complete: the caller emits
    /// ResourceFailed rather than ResourceCompleted, so an unsent LXMF message
    /// is not marked Delivered (Codeberg #270). The caller supplies the
    /// resource hash from the just-completed segment it still holds; LXMF keys
    /// the failure on the link, not the hash.
    Failed {
        error: crate::resource::ResourceError,
    },
}

/// Simple message type for sending raw bytes over a channel
struct RawBytesMessage<'a>(&'a [u8]);

impl Message for RawBytesMessage<'_> {
    const MSGTYPE: u16 = 0x0000;

    fn pack(&self) -> Vec<u8> {
        self.0.to_vec()
    }

    fn unpack(data: &[u8]) -> Result<Self, ChannelError> {
        let _ = data;
        Err(ChannelError::EnvelopeTruncated)
    }
}

/// +ciris (leviculum#113): the most receipts one channel message keeps, one
/// per attempt: CHANNEL_MAX_TRIES and some held retries past it.
pub(super) const RECEIPT_ATTEMPTS_MAX: usize = 8;

/// Tracks channel message receipts awaiting delivery proofs.
///
/// Each entry records a sent link packet: its packet hashes, link, optional
/// channel sequence number, and absolute proof deadline.
///
/// +ciris (review 6 finding 5): keyed, not scanned. With per-attempt
/// receipts a message keeps up to [`RECEIPT_ATTEMPTS_MAX`] (plus spent
/// ones), so the one Vec scanned on every send, retransmit and proof under
/// the core lock grew about 8x in a retransmit storm. The entries live in
/// one map by truncated hash (the lookup a proof makes); three indexes,
/// each holding only keys, serve the other operations: the attempts of one
/// message (register, confirm), the entries of one link (link teardown) and
/// the deadlines (expiry, the next wakeup). Every datum exists once, in
/// `by_hash`; the indexes are updated with it in `insert` and `remove`.
pub(super) struct ReceiptTracker {
    by_hash: BTreeMap<[u8; TRUNCATED_HASHBYTES], ReceiptEntry>,
    by_message: BTreeMap<(LinkId, u16), Vec<[u8; TRUNCATED_HASHBYTES]>>,
    by_link: alloc::collections::BTreeSet<(LinkId, [u8; TRUNCATED_HASHBYTES])>,
    by_deadline: alloc::collections::BTreeSet<(u64, [u8; TRUNCATED_HASHBYTES])>,
    /// Entries that are not spent (what `len` reports).
    outstanding: usize,
}

pub(super) struct ReceiptEntry {
    pub(super) truncated_hash: [u8; TRUNCATED_HASHBYTES],
    pub(super) full_hash: [u8; 32],
    pub(super) link_id: LinkId,
    /// Channel sequence, or `None` for a raw link packet such as LXMF.
    pub(super) sequence: Option<u16>,
    pub(super) deadline_ms: u64,
    /// +ciris (leviculum#113): which attempt of the channel message this
    /// packet was (1 = the first send; 0 for a raw link packet), and when it
    /// went out: a proof for it is an unambiguous RTT sample of that attempt
    /// (`Channel::mark_delivered_attempt`).
    pub(super) attempt: u8,
    pub(super) sent_ms: u64,
    /// +ciris (leviculum#113): another attempt of this message was already
    /// proved. Kept until its own proof or its deadline: that proof is
    /// fresh evidence the peer is alive (the retransmission was a probe the
    /// peer answered), and confirms nothing.
    ///
    /// Why a replay cannot use it: the entry is bound to the exact packet
    /// hash of one attempt THIS node sent on THIS link (a proof must name
    /// that hash, match this link id and verify under the peer's link key,
    /// `handle_data_proof`), and the first such proof removes it
    /// (`confirm_delivery_attempt` swap_removes the matched entry, spent or
    /// not). A second copy of the same proof, replayed, finds no receipt
    /// and is dropped before it can count. It also expires at its own
    /// deadline (DATA_RECEIPT_TIMEOUT_MS from that attempt's send, and
    /// again while the message was still out then, or one sent soon after it
    /// over a path the link has left since: `Channel::may_show_the_queue`).
    pub(super) spent: bool,
    /// +ciris (leviculum#48): how many proofs of it were wrong.
    pub(super) wrong_proofs: u8,
}

/// +ciris (leviculum#113): what a verified proof confirmed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) struct ConfirmedReceipt {
    /// Channel sequence, or `None` for a raw link packet.
    pub(super) sequence: Option<u16>,
    /// The attempt the proof answers (1 = the first send).
    pub(super) attempt: u8,
    /// When that attempt was sent.
    pub(super) sent_ms: u64,
    /// The message was already confirmed by another attempt's proof: this
    /// one is evidence only (no delivery, no event).
    pub(super) spent: bool,
}

impl ReceiptTracker {
    pub(super) fn new() -> Self {
        Self {
            by_hash: BTreeMap::new(),
            by_message: BTreeMap::new(),
            by_link: alloc::collections::BTreeSet::new(),
            by_deadline: alloc::collections::BTreeSet::new(),
            outstanding: 0,
        }
    }

    /// Estimated heap bytes of the tracker's map and indexes (#388 census).
    pub(super) fn heap_bytes(&self) -> usize {
        use crate::heap_census::{btree_map_bytes, btree_set_bytes};
        btree_map_bytes(&self.by_hash)
            + btree_map_bytes(&self.by_message)
            + self
                .by_message
                .values()
                .map(crate::heap_census::vec_bytes)
                .sum::<usize>()
            + btree_set_bytes(&self.by_link)
            + btree_set_bytes(&self.by_deadline)
    }

    /// Add `entry` with its indexes (replacing one of the same hash).
    fn insert(&mut self, entry: ReceiptEntry) {
        let key = entry.truncated_hash;
        let _ = self.remove(&key);
        if let Some(sequence) = entry.sequence {
            self.by_message
                .entry((entry.link_id, sequence))
                .or_default()
                .push(key);
        }
        self.by_link.insert((entry.link_id, key));
        self.by_deadline.insert((entry.deadline_ms, key));
        if !entry.spent {
            self.outstanding += 1;
        }
        self.by_hash.insert(key, entry);
    }

    /// Remove the entry of `key` and its index keys.
    fn remove(&mut self, key: &[u8; TRUNCATED_HASHBYTES]) -> Option<ReceiptEntry> {
        let entry = self.by_hash.remove(key)?;
        if let Some(sequence) = entry.sequence {
            let slot = (entry.link_id, sequence);
            if let Some(attempts) = self.by_message.get_mut(&slot) {
                attempts.retain(|k| k != key);
                if attempts.is_empty() {
                    self.by_message.remove(&slot);
                }
            }
        }
        self.by_link.remove(&(entry.link_id, *key));
        self.by_deadline.remove(&(entry.deadline_ms, *key));
        if !entry.spent {
            self.outstanding -= 1;
        }
        Some(entry)
    }

    /// Register a receipt for one attempt of a channel message.
    pub(super) fn register(
        &mut self,
        packet_data: &[u8],
        link_id: LinkId,
        sequence: u16,
        now_ms: u64,
    ) {
        self.register_attempt(packet_data, link_id, sequence, 1, now_ms);
    }

    /// [`Self::register`] for attempt `attempt` (1 = the first send) of a
    /// channel message.
    ///
    /// +ciris (leviculum#113): every attempt's receipt is KEPT, not replaced.
    /// A retransmit is re-encrypted, so each attempt has its own packet hash,
    /// and on a queueing uplink it is the ORIGINAL send that gets through
    /// late: replacing its receipt dropped that attempt's proof as unknown,
    /// so a delivered message counted as undelivered, was resent, and its
    /// link died ChannelExhausted. A valid proof for any attempt confirms the
    /// sequence ([`Self::confirm_delivery_attempt`]). At most
    /// [`RECEIPT_ATTEMPTS_MAX`] unspent per `(link_id, sequence)`: past it
    /// the second-oldest goes, never the original (the likeliest to arrive).
    /// Freed on its proof, on expiry unless the message is still out
    /// ([`Self::renew`]), and with the link.
    pub(super) fn register_attempt(
        &mut self,
        packet_data: &[u8],
        link_id: LinkId,
        sequence: u16,
        attempt: u8,
        now_ms: u64,
    ) {
        let mut mine: Vec<(u64, [u8; TRUNCATED_HASHBYTES])> = self
            .by_message
            .get(&(link_id, sequence))
            .map(|keys| {
                keys.iter()
                    .filter_map(|k| self.by_hash.get(k).map(|e| (e, *k)))
                    .filter(|(e, _)| !e.spent)
                    .map(|(e, k)| (e.sent_ms, k))
                    .collect()
            })
            .unwrap_or_default();
        if mine.len() >= RECEIPT_ATTEMPTS_MAX {
            // Keep the first, drop the next.
            mine.sort_unstable();
            if let Some(&(_, second)) = mine.get(1) {
                let _ = self.remove(&second);
            }
        }

        let full_hash = packet_hash(packet_data);
        let mut truncated_hash = [0u8; TRUNCATED_HASHBYTES];
        truncated_hash.copy_from_slice(&full_hash[..TRUNCATED_HASHBYTES]);

        crate::tracing::debug!(
            hash = %HexFmt(&full_hash),
            truncated = %HexFmt(&truncated_hash),
            link = %HexFmt(link_id.as_bytes()),
            "link_mgr: registered channel receipt"
        );

        self.insert(ReceiptEntry {
            truncated_hash,
            full_hash,
            link_id,
            sequence: Some(sequence),
            deadline_ms: now_ms.saturating_add(DATA_RECEIPT_TIMEOUT_MS),
            attempt,
            sent_ms: now_ms,
            spent: false,
            wrong_proofs: 0,
        });
    }

    /// Register a proof receipt for a plain (non-Channel) link packet.
    pub(super) fn register_raw(
        &mut self,
        packet_data: &[u8],
        link_id: LinkId,
        deadline_ms: u64,
    ) -> [u8; 32] {
        let full_hash = packet_hash(packet_data);
        let mut truncated_hash = [0u8; TRUNCATED_HASHBYTES];
        truncated_hash.copy_from_slice(&full_hash[..TRUNCATED_HASHBYTES]);
        self.insert(ReceiptEntry {
            truncated_hash,
            full_hash,
            link_id,
            sequence: None,
            deadline_ms,
            attempt: 0,
            sent_ms: 0,
            spent: false,
            wrong_proofs: 0,
        });
        full_hash
    }

    /// Look up a receipt by truncated hash. Returns `(link_id, full_hash)`.
    pub(super) fn lookup_receipt(
        &self,
        truncated: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<(LinkId, [u8; 32])> {
        self.by_hash
            .get(truncated)
            .map(|e| (e.link_id, e.full_hash))
    }

    /// +ciris (leviculum#48): how many proofs of a packet were wrong.
    fn wrong_proofs(&mut self, truncated: &[u8; TRUNCATED_HASHBYTES]) -> Option<&mut u8> {
        let entry = self.by_hash.get_mut(truncated)?;
        Some(&mut entry.wrong_proofs)
    }

    /// Remove the entry matching `truncated_hash` and return its sequence
    /// number; for a channel message, every other attempt's receipt of the
    /// same `(link_id, sequence)` goes too (+ciris, leviculum#113).
    #[cfg(test)]
    pub(super) fn confirm_delivery(
        &mut self,
        truncated: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<Option<u16>> {
        self.confirm_delivery_attempt(truncated)
            .map(|confirmed| confirmed.sequence)
    }

    /// [`Self::confirm_delivery`], also naming the attempt the proof answers
    /// and when it was sent (+ciris, leviculum#113).
    pub(super) fn confirm_delivery_attempt(
        &mut self,
        truncated: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<ConfirmedReceipt> {
        let entry = self.remove(truncated)?;
        if let (Some(sequence), false) = (entry.sequence, entry.spent) {
            // The other attempts' receipts stay, spent: their late proofs
            // are evidence the peer is alive, each counted once.
            if let Some(keys) = self.by_message.get(&(entry.link_id, sequence)) {
                for key in keys {
                    if let Some(e) = self.by_hash.get_mut(key) {
                        if !e.spent {
                            e.spent = true;
                            self.outstanding -= 1;
                        }
                    }
                }
            }
        }
        Some(ConfirmedReceipt {
            sequence: entry.sequence,
            attempt: entry.attempt,
            sent_ms: entry.sent_ms,
            spent: entry.spent,
        })
    }

    /// Remove all entries for a given link.
    pub(super) fn remove_for_link(&mut self, link_id: &LinkId) {
        let keys: Vec<[u8; TRUNCATED_HASHBYTES]> = self
            .by_link
            .range((*link_id, [0u8; TRUNCATED_HASHBYTES])..=(*link_id, [0xFF; TRUNCATED_HASHBYTES]))
            .map(|(_, k)| *k)
            .collect();
        for key in keys {
            let _ = self.remove(&key);
        }
    }

    /// Remove and return entries whose proof deadline has elapsed.
    pub(super) fn expire(&mut self, now_ms: u64) -> Vec<ReceiptEntry> {
        let keys: Vec<[u8; TRUNCATED_HASHBYTES]> = self
            .by_deadline
            .range(..=(now_ms, [0xFF; TRUNCATED_HASHBYTES]))
            .map(|(_, k)| *k)
            .collect();
        keys.iter().filter_map(|k| self.remove(k)).collect()
    }

    /// +ciris (leviculum#113): keep `expired`, whose message is still out,
    /// for as long again: behind a queue deeper than a receipt's life the
    /// proof is still to come, and it matches nothing else.
    pub(super) fn renew(&mut self, mut expired: ReceiptEntry, now_ms: u64) {
        expired.deadline_ms = now_ms.saturating_add(DATA_RECEIPT_TIMEOUT_MS);
        self.insert(expired);
    }

    /// Number of receipts awaiting a delivery proof (spent ones, kept only
    /// as evidence, are not counted).
    pub(super) fn len(&self) -> usize {
        self.outstanding
    }

    /// Earliest expiry deadline across all entries, if any.
    pub(super) fn earliest_expiry(&self) -> Option<u64> {
        self.by_deadline.first().map(|(deadline, _)| *deadline)
    }

    #[cfg(test)]
    pub(crate) fn count_for_link(&self, link_id: &LinkId) -> usize {
        self.by_link
            .range((*link_id, [0u8; TRUNCATED_HASHBYTES])..=(*link_id, [0xFF; TRUNCATED_HASHBYTES]))
            .filter(|(_, k)| self.by_hash.get(k).is_some_and(|e| !e.spent))
            .count()
    }

    #[cfg(test)]
    pub(crate) fn contains_truncated(&self, truncated: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        self.by_hash.contains_key(truncated)
    }

    /// The tracker's indexes agree with its entries (test invariant).
    #[cfg(test)]
    pub(crate) fn check_indexes(&self) {
        assert_eq!(self.by_link.len(), self.by_hash.len());
        assert_eq!(self.by_deadline.len(), self.by_hash.len());
        let indexed: usize = self.by_message.values().map(Vec::len).sum();
        let sequenced = self
            .by_hash
            .values()
            .filter(|e| e.sequence.is_some())
            .count();
        assert_eq!(indexed, sequenced);
        let outstanding = self.by_hash.values().filter(|e| !e.spent).count();
        assert_eq!(self.outstanding, outstanding);
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    // Link Management (Public API)
    /// Initiate a link to a destination
    ///
    /// # Arguments
    /// * `dest_hash` - The destination to connect to
    /// * `dest_signing_key` - The destination's signing key (from announce)
    ///
    /// # Returns
    /// A tuple of `(LinkId, was_routed, TickOutput)`:
    /// - `was_routed`: `true` if the link request was sent via a known path,
    ///   `false` if it was broadcast (no path existed). For a destination that
    ///   must not be shown to everybody attached, use
    ///   [`connect_toward`](Self::connect_toward) (+ciris, leviculum#72).
    ///
    /// # Errors
    /// [`LinkError::TableFull`] when the configured link cap
    /// ([`crate::transport::TransportConfig::max_links`]) is reached; no
    /// link was created and nothing was sent. Retry after a link closes.
    pub fn connect(
        &mut self,
        dest_hash: DestinationHash,
        dest_signing_key: &[u8; 32],
    ) -> Result<(LinkId, bool, crate::transport::TickOutput), LinkError> {
        self.connect_with_first_hop_timeout(dest_hash, dest_signing_key, None)
    }

    /// [`Self::connect`] that leaves `keep_free` slots of the configured
    /// link cap ([`crate::transport::TransportConfig::max_links`]) free.
    ///
    /// For a node whose own dials compete with the links it exists to
    /// accept: the board's propagation role keeps one slot for a client's
    /// link request, so its peering never takes the last one (order 1666,
    /// LV-1006). The dial goes ahead only while
    /// `links + 1 + keep_free <= max`; an uncapped node always dials.
    ///
    /// # Errors
    /// [`LinkError::ReserveHeld`] when the dial would eat into the reserve:
    /// no link was created, nothing was sent, and no `LinkRefused` event is
    /// emitted, because nothing was refused. Otherwise as [`Self::connect`].
    pub fn connect_keeping_free(
        &mut self,
        dest_hash: DestinationHash,
        dest_signing_key: &[u8; 32],
        keep_free: usize,
    ) -> Result<(LinkId, bool, crate::transport::TickOutput), LinkError> {
        if let Some(max) = self.transport_config().max_links {
            let links = self.links.len();
            if links < max && links + 1 + keep_free > max {
                return Err(LinkError::ReserveHeld {
                    links,
                    max,
                    keep_free,
                });
            }
        }
        self.connect(dest_hash, dest_signing_key)
    }

    /// Inbound links to `dest_hash` whose request was proved but which are
    /// not active yet: a client this node has answered and is waiting on.
    /// Each holds its slot until it activates or its establishment timeout
    /// (`ESTABLISHMENT_TIMEOUT_PER_HOP` per hop plus the responder bonus,
    /// see [`crate::link::Link::establishment_timeout_ms`]) tears it down.
    pub fn pending_inbound_links(&self, dest_hash: &DestinationHash) -> usize {
        self.links
            .values()
            .filter(|link| {
                !link.is_initiator()
                    && link.destination_hash() == dest_hash
                    && link.pending_since_ms().is_some()
            })
            .count()
    }

    /// [`Self::connect`] with the first hop's timeout supplied by the caller.
    ///
    /// `first_hop_timeout_ms` is Python's whole `first_hop_timeout` for the
    /// destination (Link.py:283-284), per-hop default included: what a
    /// shared instance client gets back from its daemon's
    /// `first_hop_timeout` RPC (Reticulum.py:1607-1625). The client cannot
    /// see the daemon's interfaces, so the daemon is the one that can price
    /// the first hop; asking it is the caller's business, and this core only
    /// takes the answer. `None` prices the first hop from this node's own
    /// next-hop interface, exactly as [`Self::connect`] does.
    ///
    /// # Errors
    /// As [`Self::connect`].
    pub fn connect_with_first_hop_timeout(
        &mut self,
        dest_hash: DestinationHash,
        dest_signing_key: &[u8; 32],
        first_hop_timeout_ms: Option<u64>,
    ) -> Result<(LinkId, bool, crate::transport::TickOutput), LinkError> {
        self.connect_routed(dest_hash, dest_signing_key, first_hop_timeout_ms, None)
    }

    /// Send a link request with no path on every interface (+ciris,
    /// leviculum#104): one broadcast, plus a copy at its own MTU on each
    /// direct interface a DirectLink upgrade attached
    /// (`Transport::send_link_request_on_all_interfaces`).
    pub(super) fn send_link_request_broadcast(&mut self, packet: &[u8]) {
        let direct: Vec<(usize, u32)> = self
            .direct_link_interfaces()
            .into_iter()
            .filter_map(|i| self.transport.interface_hw_mtu(i).map(|m| (i, m)))
            .collect();
        self.transport
            .send_link_request_on_all_interfaces(packet, &direct);
    }

    /// The HW_MTU a link request to `dest_hash` signals: the interface `route`
    /// names, else the learned path's next-hop interface. A request with no
    /// path also goes out at its own MTU on each direct interface (+ciris,
    /// leviculum#104, [`Self::send_link_request_broadcast`]).
    fn link_request_hw_mtu(
        &self,
        dest_hash: &[u8; crate::constants::TRUNCATED_HASHBYTES],
        route: Option<&crate::link_route::LinkRoute>,
    ) -> Option<u32> {
        match route {
            Some(r) => self.transport.interface_hw_mtu(r.interface_index()),
            None => self.transport.next_hop_interface_hw_mtu(dest_hash),
        }
    }

    /// [`Self::connect_with_first_hop_timeout`], by `route` when it is set
    /// (+ciris): through a relay (leviculum#91), which the request names as
    /// its next hop, or toward a neighbour (leviculum#72). Either way it goes
    /// out on the route's interface only, on every attempt.
    pub(super) fn connect_routed(
        &mut self,
        dest_hash: DestinationHash,
        dest_signing_key: &[u8; 32],
        first_hop_timeout_ms: Option<u64>,
        route: Option<crate::link_route::LinkRoute>,
    ) -> Result<(LinkId, bool, crate::transport::TickOutput), LinkError> {
        if let Some(max) = self.transport_config().max_links {
            // +ciris (leviculum#48): a stranger's request may have to make room.
            if !self.make_place_for_link() {
                self.log_link_refused(&dest_hash, max);
                return Err(LinkError::TableFull { max });
            }
        }
        // Check if we have path info for this destination
        let (next_hop, hops) = self.link_request_hop(route.as_ref(), dest_hash.as_bytes());

        let now_ms = self.transport.clock().now_ms();

        // Look up HW_MTU for next-hop interface (for link MTU negotiation)
        let hw_mtu = self.link_request_hw_mtu(dest_hash.as_bytes(), route.as_ref());

        // Create new outgoing link
        let mut link = Link::new_outgoing(dest_hash, &mut self.rng);
        link.set_keepalive_override(self.transport_config().link_keepalive_secs);
        let packet = link.build_link_request_packet_with_transport(next_hop, hops, hw_mtu);
        link.set_hops(hops);

        // Scale establishment timeout for slow first-hop interfaces (LoRa, etc.)
        //
        // A caller that asked a daemon (a shared instance client, Python's
        // `get_first_hop_timeout()` RPC) hands its answer in and that is the
        // term. Otherwise: when the next-hop bitrate is known (e.g., directly
        // on LoRa), use it. When unknown and hops > 1 (path traverses relay
        // nodes whose interfaces we can't see), use a conservative estimate,
        // which is what a client whose daemon did not answer is left with.
        // (+ciris: on the way the host chose, if it did, and not on that of the
        // learned path.)
        let chosen = route.as_ref().map(|route| route.interface_index());
        if let Some(first_hop_ms) = first_hop_timeout_ms {
            link.set_first_hop_timeout_ms(first_hop_ms);
        } else if let Some(bitrate) = match chosen {
            Some(interface) => self.transport.interface_bitrate(interface),
            None => self
                .transport
                .next_hop_interface_bitrate(dest_hash.as_bytes()),
        } {
            link.set_first_hop_timeout_from_bitrate(bitrate);
        } else if hops > 1 {
            crate::tracing::debug!(
                hops,
                assumed_bps = crate::constants::UNKNOWN_BITRATE_ASSUMPTION_BPS,
                "next hop bitrate unknown on a relayed path, first hop term falls back to the assumed bitrate"
            );
            link.set_first_hop_timeout_from_bitrate(
                crate::constants::UNKNOWN_BITRATE_ASSUMPTION_BPS,
            );
        }
        // What the first hop's carrier charges one frame for the next. The
        // proof will name the interface it actually arrived on and the link
        // takes the slower of the two; this is the figure it has before then.
        if let Some(turnaround) = match chosen {
            Some(interface) => Some(self.transport.interface_frame_turnaround_ms(interface)),
            None => self
                .transport
                .next_hop_interface_turnaround_ms(dest_hash.as_bytes()),
        } {
            link.note_frame_turnaround_ms(turnaround);
        }
        // And what taking that carrier costs the frame that takes it, which
        // the same timeout needs once per window where it needs the figure
        // above once per part.
        if let Some(acquisition) = match chosen {
            Some(interface) => Some(self.transport.interface_acquisition_ms(interface)),
            None => self
                .transport
                .next_hop_interface_acquisition_ms(dest_hash.as_bytes()),
        } {
            link.note_acquisition_ms(acquisition);
        }
        // +ciris (leviculum#72): on its interface from the start. Whatever goes
        // by a link's interface then keeps to it, an answer that arrives on
        // another one is refused, and the dial ends with the interface.
        if let Some(toward) = route.as_ref().and_then(|route| route.toward()) {
            link.set_attached_interface(toward.interface_index);
        }
        link.set_route(route);
        let link_id = *link.id();
        if let Err(e) = link.set_destination_keys(dest_signing_key) {
            crate::tracing::debug!(%e, "set_destination_keys failed");
        }
        link.set_phase(LinkPhase::PendingOutgoing {
            created_at_ms: now_ms,
        });
        self.links.insert(link_id, Box::new(link));

        // Register retry state so check_timeouts() can re-attempt on failure.
        // Retry count is hop-aware: multi-hop paths need more attempts because
        // each hop is an independent loss opportunity. A 3-hop path has 3×
        // the chance of losing the request or proof compared to 1-hop.
        // +ciris (leviculum#91): a host-set budget is one attempt; failover
        // to another relay is the host's.
        let retries = if route.is_some_and(|r| r.establish_timeout_ms().is_some()) {
            0
        } else {
            core::cmp::max(LINK_REQUEST_MAX_RETRIES, hops)
        };
        self.link_retry_state.insert(
            link_id,
            LinkRetryState {
                remaining: retries,
                attempt: 1,
                over: None,
            },
        );

        // Register link_id as a local destination so that the returning
        // LRPROOF (and subsequent data packets) are delivered to us.
        // Without this, handle_proof() silently drops the proof on
        // non-transport nodes that connect via TCP.
        // Removed when the link is cleaned up (close, timeout, reject).
        self.transport.register_destination(*link_id.as_bytes());

        // Route through transport: path lookup first, broadcast if no path
        if let Some(via) = route.as_ref().and_then(|r| r.relay()) {
            self.transport
                .relay_routes_mut()
                .pin(*dest_hash.as_bytes(), via.relay);
        }
        let was_routed =
            self.send_link_request(&link_id, route.as_ref(), dest_hash.as_bytes(), &packet);

        // Establishment packet-level instrumentation (initiator TX). Pairs with
        // LINK_REQUEST_RX / LINK_PROOF_TX / LINK_PROOF_RX so a hardware run can
        // pinpoint which handshake packet is lost on a cold lossy path.
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_REQUEST_TX link={} dest={} t_ms={} hops={} routed={} attempt=1 retries_left={}",
            HexShort(link_id.as_bytes()),
            HexShort(dest_hash.as_bytes()),
            now_ms,
            hops,
            was_routed,
            retries,
        );

        let output = self.process_events_and_actions();
        Ok((link_id, was_routed, output))
    }

    /// One structured refusal line for the link-table cap (#388), shared by
    /// the inbound ([`Self::handle_link_request`]) and outbound
    /// ([`Self::connect`]) paths so both sides of a capped node grep alike.
    ///
    /// Also emits [`NodeEvent::LinkRefused`] with the same numbers: the
    /// tracing line is compiled out on the boards, and the event is what
    /// their firmware renders on the debug CDC. One line per refusal on
    /// each side — lnsd logs the tracing line, the boards render the event.
    fn log_link_refused(&mut self, dest_hash: &DestinationHash, max: usize) {
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_REFUSED reason=budget links={} max={} dest={}",
            self.links.len(),
            max,
            HexShort(dest_hash.as_bytes()),
        );
        self.events.push(NodeEvent::LinkRefused {
            destination_hash: *dest_hash,
            links: self.links.len(),
            max,
        });
    }

    /// Build and route the link establishment proof for an incoming link.
    ///
    /// Reads the destination identity + proof strategy, builds the proof packet
    /// (`MODE_AES256_CBC`, unchanged wire bytes), caches it, moves the link to
    /// `PendingIncoming`, and routes the proof on the link's attached interface.
    /// Called by the auto-accept path in [`Self::handle_link_request`] when the
    /// destination accepts links.
    fn send_establishment_proof(&mut self, link_id: &LinkId) -> Result<(), LinkError> {
        let dest_hash = self
            .links
            .get(link_id)
            .map(|l| *l.destination_hash())
            .ok_or(LinkError::NotFound)?;

        let dest = self
            .destinations
            .get(&dest_hash)
            .ok_or(LinkError::DestinationNotRegistered)?;
        let identity = dest.identity().ok_or(LinkError::DestinationNotRegistered)?;
        let proof_strategy = dest.proof_strategy();
        let resource_strategy = dest.resource_strategy();

        let now_ms = self.transport.clock().now_ms();

        let link = self.links.get_mut(link_id).ok_or(LinkError::NotFound)?;
        link.set_proof_strategy(proof_strategy);
        // Armed here, not from the application's `LinkEstablished` handler: a
        // peer's identify and advertisement leave back to back, and an
        // application that answers the event still loses that race on a fast
        // link (`Destination::set_resource_strategy`).
        link.set_resource_strategy(resource_strategy);
        if let Some(sk) = identity.ed25519_signing_key() {
            link.set_dest_signing_key(sk.clone());
        }
        let proof_mtu = link.negotiated_mtu();
        let proof = link.build_proof_packet(identity, proof_mtu, MODE_AES256_CBC)?;
        link.set_cached_proof(proof.clone());
        link.set_phase(LinkPhase::PendingIncoming {
            proof_sent_at_ms: now_ms,
        });

        // OBS-3 (Codeberg #114): endpoint proof generation. The link
        // establishment proof is the endpoint's proof path; it never reaches
        // Transport::send_proof (that is only the single-packet delivery proof),
        // so without this the responder proved links invisibly. `for_pkt` is the
        // link id (= truncated hash of the link request being proved), matching
        // the single-packet PROOF_GEN semantics; `to_dst` is the destination the
        // link is for.
        crate::tracing::debug!(
            event = "PROOF_GEN",
            for_pkt = %HexShort(link_id.as_bytes()),
            to_dst = %HexShort(dest_hash.as_bytes()),
        );

        // Establishment packet-level instrumentation (responder proof TX).
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_PROOF_TX link={} dest={} t_ms={} proof_len={}",
            HexShort(link_id.as_bytes()),
            HexShort(dest_hash.as_bytes()),
            now_ms,
            proof.len(),
        );

        // Route proof on attached interface (matching Python Link.prove())
        let attached = self.links.get(link_id).and_then(|l| l.attached_interface());
        debug_assert!(
            attached.is_some(),
            "send_establishment_proof: link {:?} has no attached_interface",
            link_id
        );
        if let Some(iface_idx) = attached {
            // OBS-3 (Codeberg #114): endpoint proof send. `pkt` is the link id
            // (the proof packet's target), matching PROOF_SEND semantics.
            crate::tracing::debug!(
                event = "PROOF_SEND",
                pkt = %HexShort(link_id.as_bytes()),
                iface = %self.transport.iface_name(iface_idx),
            );
            if let Err(e) = self.transport.send_on_interface(iface_idx, &proof) {
                crate::tracing::debug!(%e, "send_on_interface failed");
            }
        } else {
            self.transport.send_on_all_interfaces(&proof);
        }

        Ok(())
    }

    /// Remove a link and unregister its ID from local destinations.
    ///
    /// Every `self.links.insert(link_id, ..)` is paired with a
    /// `self.transport.register_destination(link_id)`. This helper
    /// ensures the reverse cleanup always happens together.
    pub(super) fn remove_link(&mut self, link_id: &LinkId) {
        // leviculum#77: the close reported next counts as a handshake failure
        // if this link never established.
        if let Some(link) = self.links.get(link_id) {
            let established = link.established_at_ms().is_some();
            let way_chosen = link.route().is_some();
            self.note_link_removing(established, way_chosen);
        }
        // Fail any in-flight resource transfers before dropping the link, so
        // the app waiting on the transfer is notified instead of hanging
        // (mirrors RNS Link.link_closed() cancelling both incoming and
        // outgoing resources). Every genuine teardown removes its link through
        // here; the establishment re-key/alias path (Codeberg #66) uses
        // self.links.remove directly and never reaches this helper, so it
        // emits no spurious ResourceFailed. Pre-activation teardowns (reject,
        // invalid proof, handshake timeout) hold no resource, so this is a
        // no-op there.
        let (outgoing_hash, incoming_hashes) = match self.links.get(link_id) {
            Some(link) => (
                link.outgoing_resource().map(|r| *r.resource_hash()),
                link.incoming_resources()
                    .iter()
                    .map(|r| *r.resource_hash())
                    .collect::<Vec<_>>(),
            ),
            None => (None, Vec::new()),
        };
        // Resources whose assembly is running outside the node (leviculum#71)
        // are still this link's incoming transfers: fail them the same way,
        // and let their late results find nothing waiting.
        let mut incoming_hashes = incoming_hashes;
        let parked: Vec<super::ResourceKey> = self
            .assembling_resources
            .range(super::link_resource_range(link_id))
            .map(|(key, _)| *key)
            .collect();
        for key in parked {
            self.assembling_resources.remove(&key);
            incoming_hashes.push(key.1);
        }
        self.pending_assembly.remove_link(link_id);
        self.direct_link_link_removed(link_id);
        if outgoing_hash.is_some() || !incoming_hashes.is_empty() {
            // Report the caller-visible id, consistent with emit_link_closed
            // (which translates re-keyed wire ids back to the original).
            let event_id = self
                .link_origin_ids
                .get(link_id)
                .copied()
                .unwrap_or(*link_id);
            if let Some(resource_hash) = outgoing_hash {
                self.events.push(NodeEvent::ResourceFailed {
                    link_id: event_id,
                    resource_hash,
                    error: crate::resource::ResourceError::LinkClosed,
                    is_sender: true,
                });
            }
            for resource_hash in incoming_hashes {
                self.events.push(NodeEvent::ResourceFailed {
                    link_id: event_id,
                    resource_hash,
                    error: crate::resource::ResourceError::LinkClosed,
                    is_sender: false,
                });
            }
        }
        if let Some(link) = self.links.remove(link_id) {
            if let Some(v) = link.via() {
                self.transport
                    .relay_routes_mut()
                    .unpin(link.destination_hash().as_bytes(), &v.relay);
            }
        }
        self.link_retry_state.remove(link_id);
        if let Some(split) = self.split_internal.as_mut() {
            split.reassembly.retain(|(link, _), _| link != link_id);
            split.sends.remove(link_id);
            if split.is_empty() {
                self.split_internal = None;
            }
        }
        self.transport.unregister_destination(link_id.as_bytes());
        // Drop caller-visible aliases that pointed at this link
        // (Codeberg #66 retry rekeying). The origin-id entry is NOT
        // dropped here: emit_link_closed consumes it after removal
        // (every close path emits per its invariant).
        self.link_id_aliases.retain(|_, target| target != link_id);
    }

    /// Resolve a possibly-stale caller-visible link id to the current
    /// wire id. Establishment retries regenerate the ephemeral keys and
    /// re-key the link (Codeberg #66); ids handed out before a retry
    /// resolve through `link_id_aliases`.
    pub(crate) fn resolve_link_id(&self, link_id: &LinkId) -> LinkId {
        self.link_id_aliases
            .get(link_id)
            .copied()
            .unwrap_or(*link_id)
    }

    /// Reject an incoming link request
    ///
    /// Deliberately does NOT `resolve_link_id`: the #66 establishment retry
    /// only re-keys INITIATOR links (`handle_timeout`, guarded by
    /// `if is_initiator`), so an incoming link never acquires an alias and
    /// there is nothing to resolve. If responder-side re-keying is ever
    /// added, this becomes the next stale-id bug.
    ///
    /// Only a pending inbound request can be refused. Any other link (one
    /// already established, or one this node dialled) is closed instead, as
    /// [`Self::close_link`] would: close packet, `LinkClosed`, counted as a
    /// close. Silently dropping a live link would leave the completion
    /// mirror and the lifecycle counters believing it alive (leviculum#77,
    /// Codex review on #76). Its events go out with the node's next output.
    pub fn reject_link(&mut self, link_id: &LinkId) {
        // A dialled link re-keyed by an establishment retry (Codeberg #66)
        // lives under its new wire id; callers hold the original.
        let link_id = &self.resolve_link_id(link_id);
        let Some(link) = self.links.get_mut(link_id) else {
            return;
        };
        if !link.is_initiator() && link.established_at_ms().is_none() {
            self.remove_link(link_id);
            self.note_link_rejected();
            return;
        }
        let is_initiator = link.is_initiator();
        let destination_hash = *link.destination_hash();
        if let Ok(close_packet) = link.build_close_packet(&mut self.rng) {
            link.close();
            self.route_link_packet(link_id, &close_packet);
        } else {
            link.close();
        }
        self.remove_link(link_id);
        self.emit_link_closed(
            *link_id,
            LinkCloseReason::Normal,
            is_initiator,
            destination_hash,
        );
    }

    /// Close a link gracefully
    pub fn close_link(&mut self, link_id: &LinkId) -> crate::transport::TickOutput {
        let link_id = &self.resolve_link_id(link_id);
        if let Some(link) = self.links.get_mut(link_id) {
            let is_initiator = link.is_initiator();
            let destination_hash = *link.destination_hash();
            // Build and route close packet BEFORE removing the link
            if let Ok(close_packet) = link.build_close_packet(&mut self.rng) {
                link.close();
                // Route via attached interface while link is still in map
                self.route_link_packet(link_id, &close_packet);
                // +ciris (CIRISEdge#1030): a link on its direct path is closed
                // with that path, over UDP, and nothing says whether the notice
                // got through. A peer that missed it kept the link for ten
                // seconds and more. A copy goes over the relay the link came
                // from, or (leviculum#136) over the path it was about to move
                // to; the peer takes it on either way, once.
                if let Some(other) = self.direct_link_other_way(link_id) {
                    if let Err(e) = self.transport.send_on_interface(other, &close_packet) {
                        crate::tracing::debug!(%e, "close notice not sent the other way");
                    }
                }
            } else {
                link.close();
            }
            self.remove_link(link_id);
            self.emit_link_closed(
                *link_id,
                LinkCloseReason::Normal,
                is_initiator,
                destination_hash,
            );
        }
        self.process_events_and_actions()
    }

    /// Close every own link attached to `iface_idx`, which was removed for
    /// good (931, Codeberg #468). Unlike [`close_link`](Self::close_link) no
    /// close frame is built: the interface it would go out on is gone, and
    /// addressing it would only produce a `no-such-interface` drop. Returns
    /// how many links were closed.
    pub(super) fn close_links_on_removed_interface(&mut self, iface_idx: usize) -> usize {
        let gone: Vec<LinkId> = self
            .links
            .iter()
            .filter(|(_, link)| link.attached_interface() == Some(iface_idx))
            .map(|(id, _)| *id)
            .collect();
        for link_id in &gone {
            let Some(link) = self.links.get_mut(link_id) else {
                continue;
            };
            let is_initiator = link.is_initiator();
            let destination_hash = *link.destination_hash();
            link.close();
            self.remove_link(link_id);
            self.emit_link_closed(
                *link_id,
                LinkCloseReason::InterfaceRemoved,
                is_initiator,
                destination_hash,
            );
        }
        gone.len()
    }

    /// Get a link by ID
    pub fn link(&self, link_id: &LinkId) -> Option<&crate::link::Link> {
        self.links
            .get(&self.resolve_link_id(link_id))
            .map(Box::as_ref)
    }

    /// Get a mutable reference to a link by ID
    pub fn link_mut(&mut self, link_id: &LinkId) -> Option<&mut crate::link::Link> {
        let resolved = self.resolve_link_id(link_id);
        self.links.get_mut(&resolved).map(Box::as_mut)
    }

    /// Every entry of the link table with the id it is keyed by, pending
    /// and active alike. For an application sweep over its own links (the
    /// board's propagation role lets idle inbound links go, and counts the
    /// incoming resources every link carries); an inbound link is keyed by
    /// the id its events reported, because only initiator links are ever
    /// re-keyed (Codeberg #66).
    pub fn links(&self) -> impl Iterator<Item = (&LinkId, &crate::link::Link)> {
        self.links.iter().map(|(id, link)| (id, link.as_ref()))
    }

    /// Total live entries in the link table, pending and active alike —
    /// the count the `max_links` cap (#388) is enforced against.
    pub fn link_count(&self) -> usize {
        self.links.len()
    }

    /// Get the number of active links
    pub fn active_link_count(&self) -> usize {
        self.links
            .values()
            .filter(|l| l.state() == LinkState::Active)
            .count()
    }

    /// Get the number of pending links
    pub fn pending_link_count(&self) -> usize {
        self.links
            .values()
            .filter(|l| !matches!(l.phase(), LinkPhase::Established))
            .count()
    }

    /// Live links, counted by role and by destination (CIRISEdge#819,
    /// leviculum#57).
    ///
    /// "Live" is established and not closed: `Active` or `Stale`. Pending
    /// links (request out, no proof yet) are counted apart. Per destination,
    /// the initiator count is links this node dialled to that destination,
    /// and the responder count is links peers opened to this node's own
    /// destination. A count that only grows names its owner: the initiator
    /// side keeps a link alive with its keepalives, so a rising initiator
    /// count toward one destination is this node not closing what it
    /// dialled.
    pub fn link_census(&self) -> crate::node::LinkCensus {
        let mut census = crate::node::LinkCensus::default();
        let mut by_dest: alloc::collections::BTreeMap<DestinationHash, (usize, usize)> =
            alloc::collections::BTreeMap::new();
        for link in self.links.values() {
            match link.state() {
                LinkState::Active | LinkState::Stale => {}
                LinkState::Closed => continue,
                _ => {
                    census.pending += 1;
                    continue;
                }
            }
            let entry = by_dest.entry(*link.destination_hash()).or_default();
            if link.is_initiator() {
                census.initiator += 1;
                entry.0 += 1;
            } else {
                census.responder += 1;
                entry.1 += 1;
            }
        }
        census.by_destination = by_dest
            .into_iter()
            .map(
                |(destination_hash, (initiator, responder))| crate::node::DestinationLinks {
                    destination_hash,
                    initiator,
                    responder,
                },
            )
            .collect();
        census
            .by_destination
            .sort_by_key(|d| core::cmp::Reverse(d.initiator + d.responder));
        census
    }

    /// Return all local links as RPC-exportable rows.
    ///
    /// One entry per [`crate::link::Link`] currently in the `links` map,
    /// regardless of state — the `state` field on the returned struct
    /// disambiguates `pending` / `handshake` / `active` / `stale` / `closed`.
    /// Backs the `link_table` shared-instance RPC (`lnstest diag` v2).
    pub fn link_table_entries(&self) -> alloc::vec::Vec<crate::transport::LinkTableExport> {
        let now_ms = self.transport.clock().now_ms();
        self.links
            .values()
            .map(|link| {
                let state = match link.state() {
                    LinkState::Pending => "pending",
                    LinkState::Handshake => "handshake",
                    LinkState::Active => "active",
                    LinkState::Stale => "stale",
                    LinkState::Closed => "closed",
                };
                let age_secs = link
                    .established_at_ms()
                    .map(|est| now_ms.saturating_sub(est) / MS_PER_SECOND);
                crate::transport::LinkTableExport {
                    link_id: *link.id().as_bytes(),
                    state,
                    destination_hash: *link.destination_hash().as_bytes(),
                    age_secs,
                    interface_index: link.attached_interface(),
                }
            })
            .collect()
    }

    // Link Data Transfer
    /// Send data on an existing link via Channel (reliable, ordered)
    pub fn send_on_link(
        &mut self,
        link_id: &LinkId,
        data: &[u8],
    ) -> Result<crate::transport::TickOutput, send::SendError> {
        self.send_on_link_ttl(link_id, data, None)
    }

    /// [`Self::send_on_link`], as a timed frame when `ttl_ms` is set (+ciris,
    /// leviculum#94; see [`crate::link::channel::timed`]).
    pub(super) fn send_on_link_ttl_seq(
        &mut self,
        link_id: &LinkId,
        data: &[u8],
        ttl_ms: Option<u32>,
    ) -> Result<(u16, crate::transport::TickOutput), send::SendError> {
        let link_id = &self.resolve_link_id(link_id);
        let link = self.links.get(link_id).ok_or(send::SendError::NoLink)?;

        let attached_iface = link.attached_interface();
        let dest_hash = *link.destination_hash();

        // Check interface readiness before building/encrypting the packet.
        // Only applies to app-originated sends; event-loop-internal sends
        // (retransmits, proofs, keepalives) go through route_link_packet()
        // and use the driver retry queue instead.
        //
        // Use the next-slot backchannel: a future slot becomes
        // SendError::PacingDelay { ready_at_ms } so stream.rs can
        // sleep_until rather than polling.
        let now_ms = self.transport.clock().now_ms();
        if let Some(iface_idx) = attached_iface {
            let next_slot = self.transport.next_slot_ms_for_interface(iface_idx, now_ms);
            if next_slot > now_ms {
                // Telemetry (leviculum#35): the interface gate is backpressure
                // a capacity estimator must distinguish from app-limited idle.
                if let Some(link) = self.links.get_mut(link_id) {
                    link.note_iface_pacing_rejection();
                }
                return Err(send::SendError::PacingDelay {
                    ready_at_ms: next_slot,
                });
            }
        }

        let link = self.links.get_mut(link_id).ok_or(send::SendError::NoLink)?;
        if link.state() != LinkState::Active {
            return Err(send::SendError::LinkFailed);
        }
        let link_mdu = link.mdu();
        let rtt_ms = link.rtt_ms();
        let envelope_data = {
            let channel = link.ensure_channel(rtt_ms);
            let sent = match ttl_ms {
                None => channel.send(&RawBytesMessage(data), link_mdu, now_ms, rtt_ms),
                Some(ttl) => {
                    use crate::link::channel::timed;
                    let frame = timed::wrap(RawBytesMessage::MSGTYPE, data, now_ms, ttl);
                    let deadline = now_ms.saturating_add(u64::from(ttl));
                    channel.send_raw_with_deadline(
                        timed::MSG_TIMED,
                        &frame,
                        link_mdu,
                        now_ms,
                        rtt_ms,
                        deadline,
                    )
                }
            };
            sent.map_err(|e| match e {
                // A link that moved onto a direct path has a smaller MDU;
                // that is a size to fix, not a dead link.
                ChannelError::TooLarge => send::SendError::TooLarge,
                ChannelError::Busy => send::SendError::Busy,
                ChannelError::PacingDelay { ready_at_ms } => {
                    send::SendError::PacingDelay { ready_at_ms }
                }
                _ => send::SendError::LinkFailed,
            })?
        };
        let packet_bytes = link
            .build_data_packet_with_context(&envelope_data, PacketContext::Channel, &mut self.rng)
            .map_err(|_| send::SendError::LinkFailed)?;

        // Register receipt for channel delivery tracking (Python Channel.py:631)
        let seq = self
            .links
            .get(link_id)
            .and_then(|l| l.channel())
            .map(|ch| ch.last_sent_sequence());
        if let Some(seq) = seq {
            self.receipt_tracker
                .register(&packet_bytes, *link_id, seq, now_ms);
        }

        // Route via attached interface
        if let Some(iface_idx) = attached_iface {
            if let Err(e) = self.transport.send_on_interface(iface_idx, &packet_bytes) {
                crate::tracing::debug!(%e, "send_on_interface failed");
            }
        } else if let Err(e) = self
            .transport
            .send_to_destination(dest_hash.as_bytes(), &packet_bytes)
        {
            crate::tracing::warn!(%e, "send_to_destination failed — packet lost");
        }

        Ok((seq.unwrap_or_default(), self.process_events_and_actions()))
    }

    /// Send a plain data packet on an existing link.
    ///
    /// This mirrors Python `RNS.Packet(link, data)`: the payload is encrypted
    /// for the link and sent with `PacketContext::None`, without Channel
    /// framing. A raw receipt is retained so a PROVE_ALL response emits
    /// `LinkDeliveryConfirmed`, matching Python's packet receipt callback.
    pub fn send_packet_on_link(
        &mut self,
        link_id: &LinkId,
        data: &[u8],
    ) -> Result<([u8; 32], crate::transport::TickOutput), send::SendError> {
        let link_id = &self.resolve_link_id(link_id);
        let link = self.links.get(link_id).ok_or(send::SendError::NoLink)?;

        if link.state() != LinkState::Active {
            return Err(send::SendError::LinkFailed);
        }
        if data.len() > link.mdu() {
            return Err(send::SendError::TooLarge);
        }

        let packet_bytes = link
            .build_data_packet(data, &mut self.rng)
            .map_err(|e| match e {
                LinkError::InvalidState => send::SendError::LinkFailed,
                _ => send::SendError::LinkFailed,
            })?;

        let now_ms = self.transport.clock().now_ms();
        // Python PacketReceipt derives Link packet timeouts from the measured
        // RTT (Packet.py:430-431). Raw packets have no Channel retransmission
        // state, so this is their actual proof-acceptance deadline — floored
        // at the reference's own enforcement granularity, because Python only
        // checks receipts once per second and a literal 6 ms deadline on a
        // fast link fails proofs that are already on the way (see
        // [`crate::constants::RAW_RECEIPT_TIMEOUT_FLOOR_MS`]).
        let receipt_timeout_ms = link
            .rtt_ms()
            .saturating_mul(TRAFFIC_TIMEOUT_FACTOR)
            .max(TRAFFIC_TIMEOUT_MIN_MS)
            .max(crate::constants::RAW_RECEIPT_TIMEOUT_FLOOR_MS);
        let deadline_ms = now_ms.saturating_add(receipt_timeout_ms);
        let packet_hash = self
            .receipt_tracker
            .register_raw(&packet_bytes, *link_id, deadline_ms);
        self.route_link_packet(link_id, &packet_bytes);

        Ok((packet_hash, self.process_events_and_actions()))
    }

    /// Send a proof for an application-accepted plain link data packet.
    pub fn send_data_proof(
        &mut self,
        link_id: &LinkId,
        packet_hash: &[u8; 32],
    ) -> Result<crate::transport::TickOutput, LinkError> {
        let link_id = self.resolve_link_id(link_id);
        let link = self.links.get(&link_id).ok_or(LinkError::NotFound)?;
        let proof_packet = link.build_data_proof_packet(packet_hash)?;

        self.route_link_packet(&link_id, &proof_packet);

        Ok(self.process_events_and_actions())
    }

    /// Find an existing active link to a destination
    #[cfg(test)]
    pub(crate) fn find_link_to(&self, dest_hash: &DestinationHash) -> Option<LinkId> {
        self.links
            .iter()
            .find(|(_, link)| {
                link.state() == LinkState::Active && link.destination_hash() == dest_hash
            })
            .map(|(id, _)| *id)
    }

    /// Get link statistics
    pub fn link_stats(&self, link_id: &LinkId) -> Option<LinkStats> {
        let link_id = &self.resolve_link_id(link_id);
        let link = self.links.get(link_id)?;
        let ch = link.channel();
        Some(LinkStats {
            tx_ring_size: ch.map(|c| c.outstanding()).unwrap_or(0),
            window: ch.map(|c| c.window()).unwrap_or(0),
            window_max: ch.map(|c| c.window_max()).unwrap_or(0),
            pacing_interval_ms: ch.map(|c| c.pacing_interval_ms()).unwrap_or(0),
            // — leviculum#35 delivery telemetry —
            bytes_delivered: ch
                .map(|c| c.delivered_bytes())
                .unwrap_or(0)
                .saturating_add(link.resource_bytes_delivered()),
            srtt_ms: ch.map(|c| c.srtt_ms()).filter(|s| *s > 0.0),
            rttvar_ms: ch.filter(|c| c.srtt_ms() > 0.0).map(|c| c.rttvar_ms()),
            min_rtt_ms: ch.and_then(|c| c.min_rtt_ms()),
            learned_srtt_ms: ch.map(|c| c.learned_srtt_ms()).filter(|s| *s > 0.0),
            retransmits: ch.map(|c| c.retransmits()).unwrap_or(0),
            retransmitted_bytes: ch.map(|c| c.retransmitted_bytes()).unwrap_or(0),
            rtt_ms: link.measured_rtt_ms(),
            busy_rejections: ch.map(|c| c.busy_rejections()).unwrap_or(0),
            pacing_rejections: ch.map(|c| c.pacing_rejections()).unwrap_or(0),
            iface_pacing_rejections: link.iface_pacing_rejections(),
        })
    }

    // Internal: Link Packet Processing
    /// Process an incoming link-related packet
    pub(super) fn process_link_packet(
        &mut self,
        packet: &Packet,
        raw_hash: Option<&[u8; 32]>,
        now_ms: u64,
        interface_index: usize,
    ) {
        // leviculum#70: remember which interface this packet came in on, so a
        // channel packet that then decrypts can tell the direct-link code it
        // was authenticated traffic over the relay (see
        // `direct_link_authenticated`).
        self.direct_link_rx_begin(interface_index);
        match packet.flags.packet_type {
            PacketType::LinkRequest => {
                self.handle_link_request(packet, interface_index);
            }
            PacketType::Proof => {
                self.handle_link_proof(packet, raw_hash, now_ms, interface_index);
            }
            PacketType::Data => {
                self.handle_link_data(packet, raw_hash, now_ms, interface_index);
            }
            PacketType::Announce => {
                // Announces are not link packets, ignore
            }
        }
        self.direct_link_rx_end();
    }

    /// Handle an incoming LINK_REQUEST packet
    fn handle_link_request(&mut self, packet: &Packet, interface_index: usize) {
        let dest_hash = DestinationHash::new(packet.destination_hash);

        // Check if we accept links for this destination (consolidated with self.destinations)
        let accepts = self
            .destinations
            .get(&dest_hash)
            .map(|d| d.accepts_links())
            .unwrap_or(false);
        if !accepts {
            crate::tracing::trace!(
                dest = %HexShort(dest_hash.as_bytes()),
                "Link request ignored, destination does not accept links"
            );
            return;
        }

        // +ciris (leviculum#136): this end has given the direct path up, and a
        // link on it would be gone in a moment.
        if self.direct_links.is_closing(interface_index) {
            crate::tracing::debug!(
                iface = %self.transport.iface_name(interface_index),
                "Link request ignored, its direct path is given up"
            );
            return;
        }

        // Link IDs omit MTU signalling, unlike the full packet hash.
        let link_id = Link::calculate_link_id_from_packet(packet);

        // Check if we already have this link
        if let Some(link) = self.links.get(&link_id) {
            // Link-request retry scenario: if the link is still in PendingIncoming,
            // the original proof was likely lost. Re-send the cached proof.
            // +ciris (leviculum#104): only for a repeat on the interface the
            // link is attached to. A copy on another interface is a sibling
            // of a no-path request sent once per interface
            // (`Transport::send_link_request_on_all_interfaces`): the first
            // copy made the link and was proved, and this one is not a
            // retry, so it gets no second proof.
            if matches!(link.phase(), LinkPhase::PendingIncoming { .. })
                && link.attached_interface() == Some(interface_index)
            {
                if let Some(proof) = link.cached_proof() {
                    let proof = proof.to_vec();
                    if let Some(iface_idx) = link.attached_interface() {
                        crate::tracing::debug!(
                            link = %HexShort(link_id.as_bytes()),
                            "Re-sending proof for duplicate link request"
                        );
                        if let Err(e) = self.transport.send_on_interface(iface_idx, &proof) {
                            crate::tracing::debug!(%e, "proof re-send failed");
                        }
                    } else {
                        crate::tracing::warn!(
                            link = %HexShort(link_id.as_bytes()),
                            "Cannot re-send proof: no attached interface"
                        );
                    }
                }
            } else {
                crate::tracing::trace!(
                    link = %HexShort(link_id.as_bytes()),
                    "Link request ignored, link already exists"
                );
            }
            return;
        }

        // Link-table cap (#388): past the cap the request gets no link and
        // no proof. Wire and semantics are unchanged — a request without a
        // proof is what every initiator's establishment timeout and retry
        // already handle. Checked after the duplicate branch above, which
        // re-serves an existing entry and adds none.
        if let Some(max) = self.transport_config().max_links {
            // +ciris (leviculum#48): one that waits gives up its place below.
            if self.links.len() >= max && !self.has_half_open() {
                self.log_link_refused(&dest_hash, max);
                return;
            }
        }

        // +ciris (leviculum#79): the last question before the keys are made.
        if !self.admits_link_request(packet, &link_id, interface_index) {
            return;
        }

        // Extract request data from packet payload
        let request_data = packet.data.as_slice();

        // Create the incoming link
        let iface_hw_mtu = self.transport.interface_hw_mtu(interface_index);
        let mut link = match Link::new_incoming(
            request_data,
            link_id,
            dest_hash,
            &mut self.rng,
            iface_hw_mtu,
        ) {
            Ok(link) => link,
            // The reason matters: a malformed request and a request this
            // interface is too narrow to serve (Codeberg #392) are dropped
            // the same way, and only the log tells them apart.
            Err(e) => {
                crate::tracing::warn!(
                    link = %HexShort(link_id.as_bytes()),
                    iface = %self.transport.iface_name(interface_index),
                    %e,
                    "Dropped link request"
                );
                return;
            }
        };

        // Set attached interface from the receiving interface, and with it
        // what that carrier charges one frame for the next.
        link.set_attached_interface(interface_index);
        link.note_frame_turnaround_ms(
            self.transport
                .interface_frame_turnaround_ms(interface_index),
        );
        link.note_acquisition_ms(self.transport.interface_acquisition_ms(interface_index));
        link.set_keepalive_override(self.transport_config().link_keepalive_secs);

        // Copy the packet's hop count so establishment_timeout_ms() scales correctly
        link.set_hops(packet.hops);

        // +ciris (leviculum#48): it found one above if none was free.
        if !self.make_place_for_link() {
            return;
        }

        // Store the link
        self.links.insert(link_id, Box::new(link));

        // Register link_id as a local destination so that data packets
        // addressed to this link are delivered to us.
        // Removed when the link is cleaned up (close, timeout, reject).
        self.transport.register_destination(*link_id.as_bytes());
        self.note_half_open(link_id, interface_index); // +ciris (leviculum#48)
        crate::tracing::debug!(
            "Incoming link request <{}> for <{}> accepted on {}",
            HexShort(link_id.as_bytes()),
            HexShort(dest_hash.as_bytes()),
            self.transport.iface_name(interface_index)
        );

        // OBS-3 (Codeberg #114): endpoint link acceptance. Distinct from the
        // relay-side LINK_ENTRY_SET (transport.rs), which fires only when we
        // forward a link request for someone else. This marks that WE are the
        // endpoint terminating the link, so an endpoint node is observable.
        crate::tracing::debug!(
            event = "LINK_LOCAL",
            link = %HexShort(link_id.as_bytes()),
            dst = %HexShort(dest_hash.as_bytes()),
            iface = %self.transport.iface_name(interface_index),
        );

        // Establishment packet-level instrumentation (responder request RX).
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_REQUEST_RX link={} dest={} t_ms={} hops={} iface={}",
            HexShort(link_id.as_bytes()),
            HexShort(dest_hash.as_bytes()),
            self.transport.clock().now_ms(),
            packet.hops,
            self.transport.iface_name(interface_index),
        );

        // Auto-accept (Python parity): a fresh Destination accepts links
        // (`accepts` was checked above), so prove the link immediately. The
        // proof bytes are identical (MODE_AES256_CBC via send_establishment_proof).
        // The link surfaces to consumers via NodeEvent::LinkEstablished once the
        // handshake completes; there is no separate request event or accept step.
        if let Err(e) = self.send_establishment_proof(&link_id) {
            crate::tracing::debug!(
                %e,
                link = %HexShort(link_id.as_bytes()),
                "auto-accept: establishment proof send failed"
            );
        }
    }

    /// Handle an incoming PROOF packet (link establishment or data proof)
    fn handle_link_proof(
        &mut self,
        packet: &Packet,
        raw_hash: Option<&[u8; 32]>,
        now_ms: u64,
        interface_index: usize,
    ) {
        let link_id = LinkId::new(packet.destination_hash);
        let proof_data = packet.data.as_slice();

        crate::tracing::debug!(
            "handle_link_proof: link=<{}> context={:?} proof_len={} iface={}",
            HexShort(link_id.as_bytes()),
            packet.context,
            proof_data.len(),
            interface_index,
        );

        // A packet proof (hash + signature) is matched against the receipts
        // whatever its context, except a link request proof or a resource
        // proof, as the reference does (Transport.py:2171, :2238, :2244-2281).
        // Python marks its packet proofs NONE (Link.py:392); Ratspeak marks
        // them LINKPROOF (0xFD), and before #232 that one fell through to the
        // link request proof path below and was refused on an established
        // link. A LINKPROOF proof on a link still pending is offered to the
        // receipts too, matches none and goes no further, which is what the
        // reference does with it: only LRPROOF reaches `pending_links`.
        //
        // +ciris: one under a key of the hosts' has a length of its own.
        if matches!(proof_data.len(), PROOF_DATA_SIZE | SEALED_PROOF_LEN)
            && !matches!(
                packet.context,
                PacketContext::Lrproof | PacketContext::ResourcePrf
            )
        {
            self.handle_data_proof(&link_id, proof_data, packet.context);
            return;
        }

        if packet.context == PacketContext::ResourcePrf {
            // A resource proof goes through `Link.receive` in the reference
            // (Transport.py:2237-2242), so it is pinned like link DATA.
            if self.refuse_off_link_interface(&link_id, packet, raw_hash, interface_index) {
                return;
            }
            // +ciris: under a key of the hosts' it comes as data.
            if self.links.get_mut(&link_id).is_some_and(|link| {
                link.let_old_keys_go(now_ms);
                link.takes_its_own_key()
            }) {
                self.handle_resource_proof(link_id, proof_data, now_ms);
            }
            return;
        }

        // +ciris (leviculum#136): nor does a link come up on a direct path this
        // end has given up. Its dial goes another way.
        if self.direct_links.is_closing(interface_index) {
            return;
        }

        // +ciris (leviculum#72): a link that was confined to one interface
        // comes up on that one or not at all.
        if self
            .links
            .get(&link_id)
            .is_some_and(|l| l.toward().is_some())
            && self.refuse_off_link_interface(&link_id, packet, raw_hash, interface_index)
        {
            return;
        }

        // Read before the mutable link borrow: the carrier figure belongs to
        // transport, the link only stores what it is told.
        let turnaround_ms = self
            .transport
            .interface_frame_turnaround_ms(interface_index);
        let acquisition_ms = self.transport.interface_acquisition_ms(interface_index);

        let Some(link) = self.links.get_mut(&link_id) else {
            // The end of the line for an establishment proof: transport found
            // no link-table entry (a relay's entry dies at its proof
            // deadline), the reverse table cannot match a link id by
            // construction, and no local link is waiting. Count it — this
            // exact silence hid the duty-hold failure of #358, where every
            // late proof of a field day vanished without moving a counter.
            self.transport.record_node_layer_drop(
                raw_hash,
                packet,
                interface_index,
                crate::transport::DropReason::LrproofNoLink,
            );
            crate::tracing::debug!(
                "handle_link_proof: link <{}> not found in self.links ({} links tracked)",
                HexShort(link_id.as_bytes()),
                self.links.len(),
            );
            return;
        };

        // Establishment packet-level instrumentation (initiator proof RX).
        // Behind the lookup: on a shared medium every node hears every
        // pair's proof, and one emitted before it named a link the node does
        // not hold as if it did (#407).
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_PROOF_RX link={} t_ms={} proof_len={} iface={}",
            HexShort(link_id.as_bytes()),
            now_ms,
            proof_data.len(),
            interface_index,
        );

        // Must be a pending outgoing link
        if !matches!(link.phase(), LinkPhase::PendingOutgoing { .. }) {
            crate::tracing::debug!(
                "handle_link_proof: link <{}> phase={:?}, expected PendingOutgoing",
                HexShort(link_id.as_bytes()),
                link.phase(),
            );
            return;
        }
        if link.state() != LinkState::Pending || !link.is_initiator() {
            crate::tracing::debug!(
                "handle_link_proof: link <{}> state={:?} initiator={}, expected Pending+initiator",
                HexShort(link_id.as_bytes()),
                link.state(),
                link.is_initiator(),
            );
            return;
        }

        // Set attached interface from the interface the proof arrived on,
        // and with it what that carrier charges one frame for the next.
        link.set_attached_interface(interface_index);
        link.note_frame_turnaround_ms(turnaround_ms);
        link.note_acquisition_ms(acquisition_ms);

        // Process the proof
        if link.process_proof(proof_data).is_err() {
            crate::tracing::debug!(
                "handle_link_proof: link <{}> proof verification failed, closing",
                HexShort(link_id.as_bytes())
            );
            let is_initiator = link.is_initiator();
            let destination_hash = *link.destination_hash();
            self.remove_link(&link_id);
            self.emit_link_closed(
                link_id,
                LinkCloseReason::InvalidProof,
                is_initiator,
                destination_hash,
            );
            return;
        }

        // #330: path re-balancing at the link terminus (Python 1.5.0
        // `Transport.py:2608-2637`, `ALLOW_LINK_PATH_REBALANCE`). The proof came
        // back over a route of a different length than the path table promised
        // when `connect` froze `link.hops` from it. `process_proof` above already
        // validated the responder's signature — the same precondition Python
        // checks inline before it touches `link.expected_hops` — so the count the
        // proof arrived with is authentic and is the live length of the route.
        // Adopt it into the link and into the path entry for the destination.
        //
        // Once per link, like Python's `link.rebalanced` guard: a link leaves
        // `PendingOutgoing` a few lines below and the phase gate at the top of
        // this function refuses every later proof for it, so no second adoption
        // can reach here.
        if packet.hops != link.hops() {
            let hops_before = link.hops();
            let dest_hash = *link.destination_hash();
            link.set_hops(packet.hops);
            // The link always adopts; the PATH entry may decline when adopting
            // would strand the relay it still names (#332), and
            // `path_rebalance` says which it did.
            let path_rebalance = self
                .transport
                .rebalance_path_hops(dest_hash.as_bytes(), packet.hops);
            // The line says what happened, per outcome (order 2022, audit of
            // 2002 finding 5): only `Adopted` rebalanced the path, so only
            // it may say "rebalanced", and only it warns of an asymmetry the
            // network sprang on us. The expected corrections — a pathless
            // guess, a path learned or evicted between connect and proof —
            // stay visible at debug; the #332 refusal keeps WARN because the
            // route disagreement it reports remains.
            match path_rebalance {
                crate::transport::PathRebalance::Adopted { .. } => {
                    crate::tracing::warn!(
                        link = %HexShort(link_id.as_bytes()),
                        dest = %HexShort(dest_hash.as_bytes()),
                        packet_hops = packet.hops,
                        link_hops_before = hops_before,
                        path_rebalance = ?path_rebalance,
                        "LRPROOF hop asymmetry at link terminus: rebalanced link and path to the validated proof's hop count (#330)"
                    );
                }
                crate::transport::PathRebalance::HeldForNextHop { .. } => {
                    crate::tracing::warn!(
                        link = %HexShort(link_id.as_bytes()),
                        dest = %HexShort(dest_hash.as_bytes()),
                        packet_hops = packet.hops,
                        link_hops_before = hops_before,
                        path_rebalance = ?path_rebalance,
                        "LRPROOF hop asymmetry at link terminus: link adopted the validated proof's hop count, the path entry refused it to keep its relay routable (#332)"
                    );
                }
                crate::transport::PathRebalance::Unchanged { .. } => {
                    // The entry already carries the proof's count: the path
                    // was learned between connect and proof, and only the
                    // link's stale figure moved. Nothing was rebalanced.
                    crate::tracing::debug!(
                        link = %HexShort(link_id.as_bytes()),
                        dest = %HexShort(dest_hash.as_bytes()),
                        packet_hops = packet.hops,
                        link_hops_before = hops_before,
                        "LRPROOF link adopted the validated proof's hop count (the path entry already carried it)"
                    );
                }
                crate::transport::PathRebalance::NoEntry => {
                    // No path entry at the terminus: the link's frozen count
                    // was a pathless one-hop guess, or came from a path
                    // evicted after connect froze it. The validated proof
                    // correcting that figure is the expected case, 2634 of
                    // 2645 terminus occurrences on miauhaus (order 2002).
                    // Nothing was rebalanced — only the link adopted the
                    // proof's count; there is no entry to rebalance.
                    crate::tracing::debug!(
                        link = %HexShort(link_id.as_bytes()),
                        dest = %HexShort(dest_hash.as_bytes()),
                        packet_hops = packet.hops,
                        link_hops_before = hops_before,
                        "LRPROOF link adopted the validated proof's hop count (no path entry to rebalance)"
                    );
                }
            }
        }

        // Proof verified! Calculate RTT and transition to established
        let measured_rtt_ms = match link.phase() {
            LinkPhase::PendingOutgoing { created_at_ms } => now_ms.saturating_sub(created_at_ms),
            _ => 0,
        };

        // Store the measured RTT on the initiator so `rtt_secs()` reports it
        // instead of `None`.
        if measured_rtt_ms > 0 {
            link.set_rtt_ms(measured_rtt_ms);
        }

        link.set_phase(LinkPhase::Established);

        // Link established, no more retries needed.
        self.link_retry_state.remove(&link_id);

        // Keepalive timing uses the actual measurement (even 0 for localhost).
        let rtt_seconds_actual = measured_rtt_ms as f64 / MS_PER_SECOND as f64;
        link.update_keepalive_from_rtt(rtt_seconds_actual);
        link.mark_established(now_ms);

        crate::tracing::debug!(
            "Link <{}> established with RTT {}ms",
            HexShort(link_id.as_bytes()),
            measured_rtt_ms
        );
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_ESTAB link={} rtt_ms={} keepalive_ms={} stale_ms={} inactivity_timeout_ms={} hops={} initiator=true",
            HexShort(link_id.as_bytes()),
            link.rtt_ms(),
            link.keepalive_ms(),
            link.stale_time_ms(),
            link.stale_close_timeout_ms(),
            link.hops(),
        );

        // For the RTT packet, use at least the default to avoid sending
        // 0.0 which would corrupt the responder's channel window tier and
        // timeout math (FAST tier + 100ms timeout on LoRa = retransmit storm).
        let rtt_for_wire_ms = measured_rtt_ms.max(CHANNEL_DEFAULT_RTT_MS);
        let rtt_seconds_wire = rtt_for_wire_ms as f64 / MS_PER_SECOND as f64;

        // Build RTT packet and route via attached interface
        match link.build_rtt_packet(rtt_seconds_wire, &mut self.rng) {
            Ok(rtt_packet) => {
                self.link_telemetry.lifecycle.established_initiator += 1;
                self.events.push(NodeEvent::LinkEstablished {
                    link_id,
                    is_initiator: true,
                    destination_hash: *link.destination_hash(),
                });
                self.route_link_packet(&link_id, &rtt_packet);
            }
            Err(e) => {
                crate::tracing::warn!(
                    "handle_link_proof: link <{}> established but build_rtt_packet failed: {:?}",
                    HexShort(link_id.as_bytes()),
                    e,
                );
                // Emit the event anyway, the link IS established even if the
                // RTT packet could not be sent.
                self.link_telemetry.lifecycle.established_initiator += 1;
                self.events.push(NodeEvent::LinkEstablished {
                    link_id,
                    is_initiator: true,
                    destination_hash: *link.destination_hash(),
                });
            }
        }
        self.direct_link_came_up(link_id); // +ciris (leviculum#136)
    }

    /// Handle a data proof packet (PROVE_ALL response)
    ///
    /// Both kinds, a signed one and one under a key of the hosts', begin with
    /// the hash of the packet, or as much of it as a receipt is found by.
    fn handle_data_proof(&mut self, link_id: &LinkId, proof_data: &[u8], context: PacketContext) {
        let Some(&truncated) = proof_data.first_chunk::<TRUNCATED_HASHBYTES>() else {
            return;
        };
        crate::tracing::debug!(
            truncated = %HexFmt(&truncated),
            link = %HexFmt(link_id.as_bytes()),
            receipts = self.receipt_tracker.len(),
            "link_mgr: data proof received"
        );

        // Look up receipt
        let Some((receipt_link_id, receipt_full_hash)) =
            self.receipt_tracker.lookup_receipt(&truncated)
        else {
            crate::tracing::debug!(
                receipts = self.receipt_tracker.len(),
                "link_mgr: data proof — no matching receipt"
            );
            return;
        };

        if receipt_link_id != *link_id {
            crate::tracing::debug!("link_mgr: data proof — link_id mismatch");
            return;
        }

        // +ciris (leviculum#48): only so many wrong ones are looked at, of
        // those that take a signature check.
        let now_ms = self.transport.clock().now_ms();
        let signed = proof_data.len() == PROOF_DATA_SIZE;
        let wrong = self.receipt_tracker.wrong_proofs(&truncated).map(|n| *n);
        if signed && !self.takes_proof(wrong.unwrap_or(0), now_ms) {
            crate::tracing::trace!("link_mgr: data proof — too many wrong ones came before it");
            return;
        }

        // Validate the proof using the link
        let mut news = KeyNews::default();
        let link = self.links.get_mut(link_id);
        let is_valid = link.is_some_and(|link| {
            link.let_old_keys_go(now_ms);
            if signed {
                return link.takes_its_own_key()
                    && link.validate_data_proof(proof_data, &receipt_full_hash);
            }
            let under = link.key_of_proof(proof_data, &receipt_full_hash);
            news.state = link.heard_under(under, now_ms);
            under != Under::Nothing
        });
        self.pass_on_key_news(*link_id, news);

        if is_valid {
            // A validated inbound proof is link activity: refresh the activity
            // clock and recover a Stale link so a flow whose only inbound is
            // proofs (e.g. this node streaming to a peer that proves every
            // packet) is not marked Stale and closed mid-transfer (#124).
            // Python parity: Packet.py:463 sets last_proof; Link.py:789's stale
            // check uses max(last_inbound, last_proof, activated_at).
            let now_ms = self.transport.clock().now_ms();
            self.try_recover_stale(link_id, now_ms);
            if let Some(link) = self.links.get_mut(link_id) {
                link.record_inbound(now_ms);
                // +ciris (leviculum#113): the proof verified.
                link.record_authenticated_inbound(now_ms);
            }

            // confirm_delivery removes the entry entirely (fixes orphan path #1).
            // Event only fires when the receipt still exists, a valid proof for
            // an already-expired/removed receipt is silently dropped.
            let confirmed = self.receipt_tracker.confirm_delivery_attempt(&truncated);
            // A spent receipt (the message was already proved by another
            // attempt) was evidence only, recorded above: nothing to confirm.
            // It still tells RACK how far the peer has caught up.
            if let Some(spent) = confirmed.filter(|c| c.spent) {
                let now_ms = self.transport.clock().now_ms();
                if let Some(ch) = self.links.get_mut(link_id).and_then(|l| l.channel_mut()) {
                    if let Some(sequence) = spent.sequence {
                        ch.note_proved_transmission(sequence, spent.sent_ms, now_ms);
                    }
                }
            }
            if let Some(confirmed) = confirmed.filter(|c| !c.spent) {
                crate::tracing::debug!(
                    receipts = self.receipt_tracker.len(),
                    ctx = ?context,
                    "link_mgr: data proof validated — delivered"
                );

                let now_ms = self.transport.clock().now_ms();
                let rtt_ms = self.links.get(link_id).map(|l| l.rtt_ms()).unwrap_or(500);
                if let Some(sequence) = confirmed.sequence {
                    if let Some(link) = self.links.get_mut(link_id) {
                        if let Some(ch) = link.channel_mut() {
                            // +ciris (leviculum#113): the proof names its
                            // attempt, so it is an RTT sample even for a
                            // retransmitted message, and shows which
                            // retransmissions were spurious.
                            ch.mark_delivered_attempt(
                                sequence,
                                confirmed.attempt,
                                confirmed.sent_ms,
                                now_ms,
                                rtt_ms,
                            );
                        }
                    }
                }

                self.events.push(NodeEvent::LinkDeliveryConfirmed {
                    link_id: *link_id,
                    packet_hash: receipt_full_hash,
                });
            }
        } else {
            let wrong = self.receipt_tracker.wrong_proofs(&truncated);
            if let Some(wrong) = wrong.filter(|_| signed) {
                *wrong = wrong.saturating_add(1);
            }
            crate::tracing::debug!("link_mgr: data proof — signature validation failed");
        }
    }

    /// Refuse a packet for one of our links that arrived on another interface
    /// than the one the link was formed on (#658, audit D7). Returns true when
    /// the packet was dropped.
    ///
    /// The reference hands link DATA to its link only on the attached
    /// interface (Transport.py:2129) and `Link.receive` refuses everything
    /// else (Link.py:975-976), stale recovery included, so the check runs
    /// before anything touches the link. A link with no attached interface
    /// yet (an initiator before its proof) refuses too, as `None !=
    /// receiving_interface` does there. A link a local client holds is not
    /// ours to check: the daemon relays it through its link table and the
    /// client's own stack sees every packet on its one shared-instance
    /// interface, the one the link was formed on.
    ///
    /// The reference also takes the packet hash back out of its filter so a
    /// copy arriving later on the right interface is not a duplicate
    /// (Transport.py:2149-2150). Ours needs no such step for the contexts
    /// that matter here: keepalives, resource parts, resource proofs and
    /// channel packets are exempt from dedup in the first place.
    ///
    /// Re-pinning a stale link to the interface its packets moved to would
    /// keep it alive where the reference lets it die; that is a deviation to
    /// decide on its own, measured, and is not done here.
    fn refuse_off_link_interface(
        &mut self,
        link_id: &LinkId,
        packet: &Packet,
        raw_hash: Option<&[u8; 32]>,
        interface_index: usize,
    ) -> bool {
        let Some(link) = self.links.get(link_id) else {
            return false;
        };
        let attached = link.attached_interface();
        if attached == Some(interface_index) {
            return false;
        }
        // A link moving between its relayed interface and a punched direct
        // one (leviculum#70) is bound to both: the punch proved the direct
        // path with a token derived from the link key, and the relayed one
        // is where the link was formed.
        if self.direct_link_binds(link_id, interface_index) {
            return false;
        }
        crate::tracing::debug!(
            event = "LINK_IFACE_MISMATCH",
            link = %HexShort(link_id.as_bytes()),
            iface = %self.transport.iface_name(interface_index),
            attached = %self.transport.iface_name_opt(attached),
            ctx = packet.context.to_byte(),
        );
        self.transport.record_node_layer_drop(
            raw_hash,
            packet,
            interface_index,
            crate::transport::DropReason::LinkIfaceMismatch,
        );
        true
    }

    /// Record a link packet one of the per-context handlers refused, through
    /// the same node-layer drop path as the interface check above: one
    /// counter, one `PKT_DROP` journey line off-board, one `[DROP]` line on
    /// a board (860). Until then these exits logged at trace or debug level
    /// only, which a board compiles out, so a phone's packets on a link the
    /// board terminated could vanish with no line at all (858 §Q6).
    pub(super) fn drop_link_packet(&mut self, packet: &Packet, rx: LinkRx<'_>, reason: DropReason) {
        self.transport
            .record_node_layer_drop(rx.raw_hash, packet, rx.interface_index, reason);
    }

    /// Handle an incoming DATA packet on a link.
    ///
    /// Dispatches to per-context handlers after the interface check and
    /// stale-link recovery.
    fn handle_link_data(
        &mut self,
        packet: &Packet,
        raw_hash: Option<&[u8; 32]>,
        now_ms: u64,
        interface_index: usize,
    ) {
        let link_id = LinkId::new(packet.destination_hash);

        // An initiator's own keepalive coming back (a medium that reflects
        // frames) is not inbound at all: the reference drops it before the
        // interface check and before any clock or state moves (`Link.py:974`).
        if packet.context == PacketContext::Keepalive
            && packet.data.as_slice() == [KEEPALIVE_INITIATOR_BYTE]
            && self.links.get(&link_id).is_some_and(|l| l.is_initiator())
        {
            return;
        }

        if self.refuse_off_link_interface(&link_id, packet, raw_hash, interface_index) {
            return;
        }
        let mut rx = LinkRx {
            raw_hash,
            interface_index,
            under: Under::Nothing,
        };

        // +ciris (leviculum#48): it says itself that this end sealed it, or
        // the peer as another kind of packet or a lap ago (`link/label.rs`).
        // No word from the peer, and no sign that it is there.
        let (context, payload) = (packet.context, packet.data.as_slice());
        let mut news = KeyNews::default();
        if self.links.get_mut(&link_id).is_some_and(|link| {
            link.let_old_keys_go(now_ms);
            rx.under = link.key_of(context, payload);
            let out_of_place = link.is_out_of_place_under(rx.under, context, payload);
            // A sign is under the key that it speaks of.
            if !out_of_place && context != PacketContext::LinkKey {
                news.state = link.heard_under(rx.under, now_ms);
            }
            out_of_place
        }) {
            self.drop_link_packet(packet, rx, DropReason::Duplicate);
            return;
        }
        self.pass_on_key_news(link_id, news);

        // Recover stale links on any inbound traffic (Python Link.py:983-984).
        // A keepalive recovers only once its byte validates, in its handler.
        if packet.context != PacketContext::Keepalive {
            self.try_recover_stale(&link_id, now_ms);
        }

        if !self.links.contains_key(&link_id) {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Link data packet for unknown link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkDataNoLink);
            return;
        }

        // Any non-keepalive inbound link packet resets the inactivity watchdog
        // (the per-context handlers below call record_inbound). Keepalive echoes
        // are logged separately as kind=keepalive_resp; handshake RTT and close
        // packets are not link activity.
        if !matches!(
            packet.context,
            PacketContext::Keepalive | PacketContext::Lrrtt | PacketContext::LinkClose
        ) {
            crate::tracing::debug!(
                target: "leviculum_core::link",
                "LINK_ACTIVITY link={} kind=data t_ms={} ctx={:?}",
                HexShort(link_id.as_bytes()),
                now_ms,
                packet.context,
            );
        }

        // A link that is not Active takes only the packets that move its
        // state: the RTT, a keepalive, a close. Anything else on a responder
        // link still in its handshake is the initiator using a link it already
        // holds Active, so the RTT was lost: a packet that decrypts under the
        // link keys establishes the link here, as the RTT would have (1624).
        // Python takes these packets in HANDSHAKE too (`Link.py:974`, no
        // status gate) but never leaves HANDSHAKE on them, so its watchdog
        // still closes the link at the establishment timeout (`Link.py:773-777`).
        // A packet that does not decrypt, or one on a link not in that state,
        // is a named drop, never a silent one.
        if !matches!(
            packet.context,
            PacketContext::Lrrtt
                | PacketContext::Keepalive
                | PacketContext::LinkClose
                | PacketContext::Unknown(_)
        ) && self
            .links
            .get(&link_id)
            .is_some_and(|l| l.state() != LinkState::Active)
        {
            let established = self.links.get_mut(&link_id).and_then(|l| {
                l.establish_on_initiator_packet(packet.data.as_slice(), now_ms)
                    .ok()
            });
            if let Some(rtt_secs) = established {
                self.finish_responder_establish(link_id, rtt_secs, now_ms, packet.context);
            } else {
                crate::tracing::debug!(
                    target: "leviculum_core::link",
                    "LINK_PKT_DROPPED link={} state={:?} ctx={:?}",
                    HexShort(link_id.as_bytes()),
                    self.links.get(&link_id).map(|l| l.state()),
                    packet.context,
                );
                self.drop_link_packet(packet, rx, DropReason::LinkNotActive);
                return;
            }
        }

        match packet.context {
            PacketContext::Lrrtt => self.handle_rtt_packet(link_id, packet, rx, now_ms),
            PacketContext::Keepalive => self.handle_keepalive_packet(link_id, packet, now_ms),
            PacketContext::LinkClose => self.handle_close_packet(link_id, packet),
            PacketContext::Channel => self.handle_channel_packet(link_id, packet, rx, now_ms),
            PacketContext::Datagram => self.handle_datagram_packet(link_id, packet, rx, now_ms),
            PacketContext::Bulk => self.handle_bulk_packet(link_id, packet, rx),
            PacketContext::ResourceAdv => {
                self.handle_resource_adv(link_id, packet, rx, now_ms);
            }
            PacketContext::ResourceReq => {
                self.handle_resource_req(link_id, packet, now_ms);
            }
            PacketContext::Resource => {
                self.handle_resource_data(link_id, packet, now_ms);
            }
            PacketContext::ResourceHmu => {
                self.handle_resource_hmu(link_id, packet, now_ms);
            }
            PacketContext::ResourceIcl => {
                self.handle_resource_cancel(link_id, packet, true);
            }
            PacketContext::ResourceRcl => {
                self.handle_resource_cancel(link_id, packet, false);
            }
            PacketContext::LinkIdentify => {
                self.handle_link_identify(link_id, packet, now_ms);
            }
            PacketContext::LinkKey => self.handle_key_sign(link_id, packet, now_ms),
            PacketContext::Request => {
                self.handle_request_packet(link_id, packet, rx, now_ms);
            }
            PacketContext::Response => {
                self.handle_response_packet(link_id, packet, now_ms);
            }
            PacketContext::CacheRequest => {
                self.handle_cache_request(link_id, packet, now_ms);
            }
            PacketContext::ResourcePrf => {
                self.handle_sealed_resource_proof(link_id, packet, rx, now_ms);
            }
            // A context byte we assign no meaning to must NOT fall into the
            // plain-data arm below: that arm means "this is link payload for
            // the application", which is a guess we have no basis for (#332).
            // NodeCore's delivery gate normally catches this before the packet
            // reaches here; the arm is explicit so a future caller of this
            // handler cannot silently reintroduce the guess. Python ends up in
            // the same place by falling off the `elif packet.context == ...`
            // chain in Link.receive (Link.py:972-1100).
            PacketContext::Unknown(byte) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    ctx = byte,
                    "Link packet with unrecognised context byte, not interpreted"
                );
            }
            PacketContext::None
            | PacketContext::PathResponse
            | PacketContext::Command
            | PacketContext::CommandStatus
            | PacketContext::LinkProof
            | PacketContext::Lrproof => self.handle_plain_data_packet(link_id, packet, rx, now_ms),
        }
    }

    /// RTT packet (context = Lrrtt), responder side
    fn handle_rtt_packet(&mut self, link_id: LinkId, packet: &Packet, rx: LinkRx<'_>, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            self.drop_link_packet(packet, rx, DropReason::LinkDataNoLink);
            return;
        };
        if link.state() != LinkState::Handshake || link.is_initiator() {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                state = ?link.state(),
                initiator = link.is_initiator(),
                "RTT packet for a link not awaiting one, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::RttInvalid);
            return;
        }
        let encrypted_data = packet.data.as_slice();
        let Ok(rtt_secs) = link.process_rtt(encrypted_data, now_ms) else {
            // The responder link stays in its handshake until a packet of
            // the initiator decrypts on it (1624); every one before that is
            // a `link-not-active` drop, and this line names where that
            // chain starts (858 §Q6).
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "RTT packet did not decrypt or parse, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::RttInvalid);
            return;
        };
        self.finish_responder_establish(link_id, rtt_secs, now_ms, packet.context);
    }

    /// The responder side of an establishment, once its link has gone
    /// Active: on the RTT packet, or on the first other packet of the
    /// initiator that decrypted when the RTT was lost (1624). `via` is the
    /// context of the packet that did it.
    fn finish_responder_establish(
        &mut self,
        link_id: LinkId,
        rtt_secs: f64,
        now_ms: u64,
        via: PacketContext,
    ) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        link.update_keepalive_from_rtt(rtt_secs);
        link.mark_established(now_ms);
        link.set_phase(LinkPhase::Established);
        crate::tracing::debug!(
            target: "leviculum_core::link",
            "LINK_ESTAB link={} rtt_ms={} keepalive_ms={} stale_ms={} inactivity_timeout_ms={} hops={} initiator=false via={:?}",
            HexShort(link_id.as_bytes()),
            link.rtt_ms(),
            link.keepalive_ms(),
            link.stale_time_ms(),
            link.stale_close_timeout_ms(),
            link.hops(),
            via,
        );
        self.link_telemetry.lifecycle.established_responder += 1;
        self.events.push(NodeEvent::LinkEstablished {
            link_id,
            is_initiator: false,
            destination_hash: *link.destination_hash(),
        });
        self.direct_link_came_up(link_id); // +ciris (leviculum#136)
    }

    /// Keepalive packet, record activity and echo if requested
    fn handle_keepalive_packet(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        let data = packet.data.as_slice();
        // Validate before the keepalive feeds the watchdog: a wrong-direction
        // or malformed byte is not a live peer, so it neither refreshes the
        // inbound clock nor recovers a Stale link (audit D8).
        let Ok(should_echo) = link.process_keepalive(data) else {
            return;
        };
        self.try_recover_stale(&link_id, now_ms);
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        link.record_keepalive_inbound(now_ms);
        if should_echo {
            if let Ok(echo_packet) = link.build_keepalive_packet() {
                self.answer_link_packet(&link_id, &echo_packet);
                self.direct_link_refresh_relay(&link_id, &echo_packet, now_ms);
            }
        } else {
            // Initiator side: a valid responder echo reset the watchdog.
            // process_keepalive() already bumped keepalives_acked.
            crate::tracing::debug!(
                target: "leviculum_core::link",
                "LINK_ACTIVITY link={} kind=keepalive_resp t_ms={} keepalives_sent={} keepalives_acked={}",
                HexShort(link_id.as_bytes()),
                now_ms,
                link.keepalives_sent(),
                link.keepalives_acked(),
            );
        }
    }

    /// Link close packet, verify and tear down the link
    fn handle_close_packet(&mut self, link_id: LinkId, packet: &Packet) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        let encrypted_data = packet.data.as_slice();
        if link.process_close(encrypted_data).is_ok() {
            crate::tracing::debug!("Link <{}> closed by peer", HexShort(link_id.as_bytes()));
            let is_initiator = link.is_initiator();
            let destination_hash = *link.destination_hash();
            self.remove_link(&link_id);
            self.emit_link_closed(
                link_id,
                LinkCloseReason::PeerClosed,
                is_initiator,
                destination_hash,
            );
        }
    }

    /// Channel packet, decrypt, process through channel, build proof
    fn handle_channel_packet(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        rx: LinkRx<'_>,
        now_ms: u64,
    ) {
        let Some(link) = self.links.get_mut(&link_id) else {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Channel packet for unknown link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkDataNoLink);
            return;
        };
        if link.state() != LinkState::Active {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Channel packet for non-active link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkNotActive);
            return;
        }

        link.record_inbound(now_ms);

        // Codeberg #280: a reliable channel message is proofed to the sender
        // the moment it is delivered or buffered below, so it must not reach a
        // host sink that will discard it. With no room left, the channel keeps
        // even the next expected message in its bounded rx ring, proven, and
        // hands it over by `drain_ready_channel_messages` once the host has
        // room. It used to refuse the packet instead, which spent the sender's
        // retry budget on the host's pace: every retransmit met the same full
        // sink and the sender tore the link down (748). The reference receiver
        // never refuses for a busy application either. A host that never
        // drains still ends loudly, at the rx-ring-full refusal below.
        let hold = self.channel_delivery_budget == Some(0);

        // 1. Decrypt the envelope data
        let encrypted_data = packet.data.as_slice();
        let max_plaintext_len = encrypted_data.len();
        let mut plaintext = alloc::vec![0u8; max_plaintext_len];
        let decrypted_len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "Channel packet decryption failed"
                );
                self.drop_link_packet(packet, rx, DropReason::ChannelDecryptFail);
                return;
            }
        };
        plaintext.truncate(decrypted_len);

        // +ciris: a node that does without the link's own key may have to keep
        // for later what came under that, but does not say so (`Link::may_prove`).
        let is_exposed = self.links_need_host_key && link.is_its_own(rx.under);

        // 2. Channel receive + proof, link borrow scoped in this block so that
        // route_link_packet (which needs &mut self) can run afterward.
        //
        // Every packet the channel keeps is proven on arrival, delivered or
        // buffered out of order, the way the reference proves each CHANNEL
        // packet before its channel parses it (`packet.prove()`,
        // `reference/Reticulum/RNS/Link.py:1172`; audit 654 D20, Codeberg
        // #666). A buffered packet sits in the bounded rx ring until the gap
        // before it fills, so the proof promises nothing the core cannot
        // keep, and the sender stops retransmitting what already arrived.
        // What the channel refuses (ring full, malformed) is not kept and so
        // not proven: the sender's retransmit is its only copy.
        let mut rx_ring_full = false;
        // +ciris (leviculum#113): whether the channel took a NEW sequence.
        let mut advanced = false;
        // +ciris (leviculum#131): and whether that one waits in the ring.
        let mut waits = false;
        // Direct-link signals (leviculum#70) are delivered and proofed like
        // any message, then handled by the node instead of the application.
        let mut direct_link_signals: Vec<(u16, Vec<u8>)> = Vec::new();
        let mut timed_frames = Vec::new();
        let proof_packets: Vec<Vec<u8>> = {
            let rtt_ms = link.rtt_ms();
            let channel = link.ensure_channel(rtt_ms);
            let full_packet_hash = rx
                .raw_hash
                .copied()
                .unwrap_or_else(|| packet_hash_from_packet(packet));

            let mut proofs = Vec::new();

            let received = if hold {
                channel.receive_held(&plaintext, full_packet_hash)
            } else {
                channel.receive(&plaintext, full_packet_hash)
            };
            // +ciris
            let is_exposed = is_exposed && matches!(received, Ok(ReceiveOutcome::Buffered));
            let may_prove = link.may_prove(&plaintext, is_exposed);
            match received {
                Ok(ReceiveOutcome::Delivered(envelope)) => {
                    advanced = true;
                    crate::tracing::debug!(
                        seq = envelope.sequence,
                        msgtype = envelope.msgtype,
                        len = envelope.data.len(),
                        "link_mgr: channel message received (in-order)"
                    );
                    if crate::direct_link::wire::is_signal_msgtype(envelope.msgtype) {
                        // Handled by the node: costs the host sink nothing.
                        direct_link_signals.push((envelope.msgtype, envelope.data));
                    } else if crate::link::channel::timed::is_timed_msgtype(envelope.msgtype) {
                        // +ciris (leviculum#94): aged below, then delivered or dropped.
                        timed_frames.push(envelope);
                    } else {
                        self.events.push(NodeEvent::MessageReceived {
                            link_id,
                            msgtype: envelope.msgtype,
                            sequence: envelope.sequence,
                            data: envelope.data,
                        });
                        if let Some(budget) = &mut self.channel_delivery_budget {
                            *budget = budget.saturating_sub(1);
                        }
                    }
                    if let Some(p) =
                        Self::build_channel_proof_from_hash(link, &link_id, &full_packet_hash)
                    {
                        proofs.push(p);
                    }
                }
                Ok(ReceiveOutcome::AlreadyDelivered) => {
                    // Duplicate of delivered msg: re-prove so sender clears retransmit
                    if let Some(p) =
                        Self::build_channel_proof_from_hash(link, &link_id, &full_packet_hash)
                    {
                        proofs.push(p);
                    }
                }
                Ok(ReceiveOutcome::Buffered) => {
                    advanced = true;
                    waits = true;
                    crate::tracing::debug!(
                        held = hold,
                        "link_mgr: channel message buffered (out-of-order or held for the host)"
                    );
                    if let Some(p) =
                        Self::build_channel_proof_from_hash(link, &link_id, &full_packet_hash)
                    {
                        proofs.push(p);
                    }
                }
                Ok(ReceiveOutcome::DuplicateBuffered) => {
                    // The first proof may have been lost: prove again.
                    if let Some(p) =
                        Self::build_channel_proof_from_hash(link, &link_id, &full_packet_hash)
                    {
                        proofs.push(p);
                    }
                }
                Err(ChannelError::RxRingFull) => {
                    rx_ring_full = true;
                }
                Err(e) => {
                    crate::tracing::debug!(?e, "link_mgr: channel receive failed");
                }
            };

            // +ciris
            if !may_prove {
                proofs.clear();
            }
            for hash in link.proves_now() {
                proofs.extend(Self::build_channel_proof_from_hash(link, &link_id, &hash));
            }
            proofs
        };

        // 3. Post-processing (link borrow released)
        // +ciris (leviculum#113): evidence for the hold only when the channel
        // took a NEW sequence. Channel packets are exempt from the packet-
        // hash dedup and link tokens carry no replay protection, so a
        // replayed frame decrypts: a duplicate (AlreadyDelivered,
        // DuplicateBuffered) or a refused one counts for nothing.
        if advanced {
            if let Some(link) = self.links.get_mut(&link_id) {
                link.record_authenticated_inbound(now_ms);
            }
        }
        // The packet decrypted under the link key: authenticated traffic
        // (leviculum#70).
        self.direct_link_authenticated(&link_id, now_ms);
        if waits {
            self.direct_link_message_waits(&link_id, &plaintext);
        }
        if hold {
            self.update_channel_backpressure(now_ms);
        }
        for proof in proof_packets {
            self.answer_link_packet(&link_id, &proof);
        }
        // +ciris (leviculum#94): in order, ahead of what the drain adds.
        for envelope in timed_frames {
            self.deliver_timed_frame(link_id, envelope);
        }
        // +ciris (leviculum#131): and so is this packet's own signal. The
        // COMPLETE that moves the link names the MTU it moves at; behind it in
        // the ring may wait the peer's word that it went back again, a
        // COMPLETE too, without one.
        for (msgtype, data) in direct_link_signals {
            self.on_direct_link_signal(link_id, msgtype, &data, now_ms);
        }
        self.drain_ready_channel_messages(link_id);
        if rx_ring_full {
            self.update_rx_ring_full(now_ms);
        }
    }

    /// Hand the host the buffered channel messages that are now in order,
    /// as many as it can still take (#280).
    ///
    /// They were proven when they arrived, so no proof goes out here. What
    /// stays buffered for want of room is drained by the next channel
    /// packet on the link or by the next `handle_timeout`: the sender has no
    /// retransmit left to wake it, because it was told the packet arrived.
    pub(super) fn drain_ready_channel_messages(&mut self, link_id: LinkId) {
        let limit = self.channel_delivery_budget.unwrap_or(usize::MAX);
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        // Direct-link signals (leviculum#70) never reach the host sink, so
        // they drain past a spent limit; order still holds, since draining
        // stops at the first application message once the limit is spent.
        let drained = link
            .channel_mut()
            .map(|ch| {
                ch.drain_received_budgeted(limit, crate::direct_link::wire::is_signal_msgtype)
            })
            .unwrap_or_default();
        if let Some(budget) = &mut self.channel_delivery_budget {
            let to_host = drained
                .iter()
                .filter(|(e, _)| !crate::direct_link::wire::is_signal_msgtype(e.msgtype))
                .count();
            *budget = budget.saturating_sub(to_host);
        }
        let mut direct_link_signals = Vec::new();
        for (envelope, _proven_on_arrival) in drained {
            // Direct-link signals (leviculum#70) are the node's, not the
            // host's.
            if crate::direct_link::wire::is_signal_msgtype(envelope.msgtype) {
                direct_link_signals.push((envelope.msgtype, envelope.data));
                continue;
            }
            if crate::link::channel::timed::is_timed_msgtype(envelope.msgtype) {
                self.deliver_timed_frame(link_id, envelope);
                continue;
            }
            self.events.push(NodeEvent::MessageReceived {
                link_id,
                msgtype: envelope.msgtype,
                sequence: envelope.sequence,
                data: envelope.data,
            });
        }
        if !direct_link_signals.is_empty() {
            let now_ms = self.transport.clock().now_ms();
            for (msgtype, data) in direct_link_signals {
                self.on_direct_link_signal(link_id, msgtype, &data, now_ms);
            }
        }
    }

    /// [`drain_ready_channel_messages`](Self::drain_ready_channel_messages)
    /// for every link whose channel holds a message, from the timer: a
    /// message left buffered by a full host is delivered once the host has
    /// room even if its link stays quiet.
    pub(super) fn drain_all_ready_channel_messages(&mut self, links: &[LinkId]) {
        if self.channel_delivery_budget == Some(0) {
            return;
        }
        let holds = |link: &Link| link.channel().is_some_and(|ch| !ch.rx_ring_is_empty());
        for link_id in self.those_of(links, holds) {
            self.drain_ready_channel_messages(link_id);
        }
    }

    /// Build a data proof from a pre-computed packet hash.
    ///
    /// Used for deferred proofs on buffered out-of-order messages where we
    /// stored only the 32-byte hash, not the full encrypted packet.
    fn build_channel_proof_from_hash(
        link: &Link,
        link_id: &LinkId,
        full_packet_hash: &[u8; 32],
    ) -> Option<Vec<u8>> {
        match link.build_data_proof_packet(full_packet_hash) {
            Ok(proof) => {
                crate::tracing::debug!(
                    hash = %HexFmt(full_packet_hash),
                    link = %HexFmt(link_id.as_bytes()),
                    proof_len = proof.len(),
                    "link_mgr: channel proof generated"
                );
                Some(proof)
            }
            Err(e) => {
                crate::tracing::warn!(
                    hash = %HexFmt(full_packet_hash),
                    link = %HexFmt(link_id.as_bytes()),
                    error = %e,
                    "link_mgr: channel proof build failed"
                );
                None
            }
        }
    }

    /// Update the host-backpressure counter with a rate-limited warning
    /// (Codeberg #280). Unlike a drop counter this reports a *hold*: the
    /// message was kept and proven, and waits in the channel's rx ring until
    /// the host has room (748).
    fn update_channel_backpressure(&mut self, now_ms: u64) {
        self.channel_backpressure_count += 1;
        let elapsed = now_ms.saturating_sub(self.channel_backpressure_last_log_ms);
        if self.channel_backpressure_last_log_ms == 0 || elapsed >= 5000 {
            crate::tracing::warn!(
                "link_mgr: channel packet held — host sink full, {} held in last {}s (delivered when the host drains)",
                self.channel_backpressure_count,
                elapsed / 1000
            );
            self.channel_backpressure_count = 0;
            self.channel_backpressure_last_log_ms = now_ms;
        }
    }

    /// Update rx_ring overflow counter with rate-limited warning.
    fn update_rx_ring_full(&mut self, now_ms: u64) {
        self.rx_ring_full_count += 1;
        let elapsed = now_ms.saturating_sub(self.rx_ring_full_last_log_ms);
        if self.rx_ring_full_last_log_ms == 0 || elapsed >= 5000 {
            crate::tracing::warn!(
                "link_mgr: channel rx_ring full — {} messages dropped in last {}s (cap={})",
                self.rx_ring_full_count,
                elapsed / 1000,
                crate::constants::CHANNEL_RX_RING_MAX
            );
            self.rx_ring_full_count = 0;
            self.rx_ring_full_last_log_ms = now_ms;
        }
    }

    /// Regular data packet, decrypt, handle proof strategy, emit data event
    fn handle_plain_data_packet(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        rx: LinkRx<'_>,
        now_ms: u64,
    ) {
        let Some(link) = self.links.get_mut(&link_id) else {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Data packet for unknown link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkDataNoLink);
            return;
        };
        if link.state() != LinkState::Active {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Data packet for non-active link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkNotActive);
            return;
        }

        link.record_inbound(now_ms);

        let encrypted_data = packet.data.as_slice();
        let max_plaintext_len = encrypted_data.len();
        let mut plaintext = alloc::vec![0u8; max_plaintext_len];

        match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => {
                plaintext.truncate(len);

                match link.proof_strategy() {
                    ProofStrategy::All => {
                        let full_packet_hash = rx
                            .raw_hash
                            .copied()
                            .unwrap_or_else(|| packet_hash_from_packet(packet));
                        if let Ok(proof_packet) = link.build_data_proof_packet(&full_packet_hash) {
                            self.answer_link_packet(&link_id, &proof_packet);
                        }
                    }
                    ProofStrategy::App => {
                        let full_packet_hash = rx
                            .raw_hash
                            .copied()
                            .unwrap_or_else(|| packet_hash_from_packet(packet));
                        self.events.push(NodeEvent::LinkProofRequested {
                            link_id,
                            packet_hash: full_packet_hash,
                        });
                    }
                    ProofStrategy::None => {}
                }

                self.events.push(NodeEvent::LinkDataReceived {
                    link_id,
                    data: plaintext,
                });
            }
            Err(_) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "Plain data packet decryption failed"
                );
                self.drop_link_packet(packet, rx, DropReason::LinkDecryptFail);
            }
        }
    }

    /// Handle a LINKIDENTIFY packet, peer is proving their identity.
    ///
    /// Protocol: plaintext = public_key(64) + signature(64) = 128 bytes.
    /// signed_data = link_id(16) + public_key(64) = 80 bytes.
    /// Only accepted on responder side (non-initiator). Matches Python Link.py:1010-1031.
    fn handle_link_identify(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };

        // Only responders accept identify (Python: `if not self.initiator`)
        if link.is_initiator() {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "LinkIdentify rejected: we are initiator"
            );
            return;
        }

        if link.state() != LinkState::Active {
            return;
        }

        link.record_inbound(now_ms);

        // Decrypt
        let encrypted_data = packet.data.as_slice();
        let max_plaintext_len = encrypted_data.len();
        let mut plaintext = alloc::vec![0u8; max_plaintext_len];

        let plaintext_len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "LinkIdentify decryption failed"
                );
                return;
            }
        };

        // Validate length: exactly 128 bytes (64 public_key + 64 signature)
        if plaintext_len != 128 {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                len = plaintext_len,
                "LinkIdentify rejected: wrong plaintext length"
            );
            return;
        }

        // Extract public_key and signature
        let public_key = &plaintext[..64];
        let signature = &plaintext[64..128];

        // Reconstruct signed_data = link_id(16) + public_key(64)
        let mut signed_data = [0u8; 80];
        signed_data[..16].copy_from_slice(link_id.as_bytes());
        signed_data[16..80].copy_from_slice(public_key);

        // Create identity from public key bytes
        let identity = match crate::identity::Identity::from_public_key_bytes(public_key) {
            Ok(id) => id,
            Err(e) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    %e,
                    "LinkIdentify rejected: invalid public key"
                );
                return;
            }
        };

        // Validate signature
        match identity.verify(&signed_data, signature) {
            Ok(true) => {}
            Ok(false) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "LinkIdentify rejected: invalid signature"
                );
                return;
            }
            Err(e) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    %e,
                    "LinkIdentify rejected: verification error"
                );
                return;
            }
        }

        let identity_hash = *identity.hash();

        // Codeberg #88: terminate incoming links from blackholed identities.
        // Python runs this check right after the identify signature validates
        // (Link.py:1021-1023) and calls teardown(), which sends a LINKCLOSE
        // to the peer (Link.py:704). The identity is NOT stored and no
        // identified event is emitted.
        if self.transport.is_blackholed(&identity_hash) {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                identity = %HexShort(&identity_hash),
                "Terminating incoming link from blackholed identity"
            );
            if let Some(link) = self.links.get_mut(&link_id) {
                let is_initiator = link.is_initiator();
                let destination_hash = *link.destination_hash();
                if let Ok(close_packet) = link.build_close_packet(&mut self.rng) {
                    link.close();
                    self.route_link_packet(&link_id, &close_packet);
                } else {
                    link.close();
                }
                self.remove_link(&link_id);
                self.emit_link_closed(
                    link_id,
                    LinkCloseReason::Blackholed,
                    is_initiator,
                    destination_hash,
                );
            }
            return;
        }

        // Store identity on link and emit event
        crate::tracing::debug!(
            link = %HexShort(link_id.as_bytes()),
            identity = %HexShort(&identity_hash),
            "Link peer identified"
        );

        if let Some(link) = self.links.get_mut(&link_id) {
            link.set_remote_identity(identity);
        }

        self.events.push(NodeEvent::LinkIdentified {
            link_id,
            identity_hash,
        });
    }

    // Internal: Request/Response Handlers
    /// Handle an incoming request packet (responder side).
    ///
    /// Protocol: plaintext = msgpack fixarray(3) [timestamp, path_hash, data].
    /// Matches Python Link.py:1035 request_handler().
    fn handle_request_packet(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        rx: LinkRx<'_>,
        now_ms: u64,
    ) {
        let Some(link) = self.links.get_mut(&link_id) else {
            self.drop_link_packet(packet, rx, DropReason::LinkDataNoLink);
            return;
        };

        if link.state() != LinkState::Active {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                "Request packet for non-active link, ignoring"
            );
            self.drop_link_packet(packet, rx, DropReason::LinkNotActive);
            return;
        }
        link.record_inbound(now_ms);

        // Decrypt
        let encrypted_data = packet.data.as_slice();
        let max_plaintext_len = encrypted_data.len();
        let mut plaintext = alloc::vec![0u8; max_plaintext_len];
        let plaintext_len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "Request packet decryption failed"
                );
                self.drop_link_packet(packet, rx, DropReason::LinkDecryptFail);
                return;
            }
        };
        let plaintext = &plaintext[..plaintext_len];

        // Packet requests use the original full packet hash, truncated to 16 bytes.
        let full_packet_hash = rx
            .raw_hash
            .copied()
            .unwrap_or_else(|| packet_hash_from_packet(packet));
        let mut request_id = [0u8; TRUNCATED_HASHBYTES];
        request_id.copy_from_slice(&full_packet_hash[..TRUNCATED_HASHBYTES]);

        if self.handle_request_payload(link_id, request_id, plaintext) == RequestDispatch::NoHandler
        {
            self.drop_link_packet(packet, rx, DropReason::RequestNoHandler);
        }
    }

    /// Parse, authorize, and dispatch a decrypted request payload.
    ///
    /// Both ordinary Request packets and request Resources use this path. The
    /// caller supplies the request ID because packet requests derive it from
    /// the packet hash while Resource requests derive it from the packed
    /// plaintext hash (matching Python `Link.request()`).
    fn handle_request_payload(
        &mut self,
        link_id: LinkId,
        request_id: [u8; crate::constants::TRUNCATED_HASHBYTES],
        plaintext: &[u8],
    ) -> RequestDispatch {
        use crate::msgpack::{
            read_fixarray_len, read_float64, read_msgpack_bin, read_msgpack_raw_value,
        };

        // Parse msgpack
        let mut pos = 0;
        let Some(3) = read_fixarray_len(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Request: invalid array header"
            );
            return RequestDispatch::Ignored;
        };
        let Some(requested_at) = read_float64(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Request: invalid timestamp"
            );
            return RequestDispatch::Ignored;
        };
        let Some(path_hash_bytes) = read_msgpack_bin(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Request: invalid path_hash"
            );
            return RequestDispatch::Ignored;
        };
        if path_hash_bytes.len() != crate::constants::TRUNCATED_HASHBYTES {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                len = path_hash_bytes.len(),
                "Request: path_hash wrong length"
            );
            return RequestDispatch::Ignored;
        }
        let mut path_hash = [0u8; crate::constants::TRUNCATED_HASHBYTES];
        path_hash.copy_from_slice(path_hash_bytes);

        let Some(data_raw) = read_msgpack_raw_value(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Request: invalid data value"
            );
            return RequestDispatch::Ignored;
        };

        // Convert nil to empty, otherwise preserve raw bytes
        let data = if data_raw == [0xc0] {
            alloc::vec::Vec::new()
        } else {
            data_raw.to_vec()
        };

        // Look up handler keyed by (destination, path).
        let link = self.links.get(&link_id).expect("link checked above");
        let destination_hash = *link.destination_hash();
        let Some(handler) = self.request_handlers.get(&(destination_hash, path_hash)) else {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                path_hash = %HexShort(&path_hash),
                "Request: no handler for (destination, path_hash), dropping"
            );
            return RequestDispatch::NoHandler;
        };

        // Authorization check
        let path = handler.path.clone();
        match &handler.policy {
            super::request::RequestPolicy::AllowNone => {
                crate::tracing::trace!(
                    link = %HexShort(link_id.as_bytes()),
                    "Request: AllowNone policy, dropping"
                );
                return RequestDispatch::Ignored;
            }
            super::request::RequestPolicy::AllowAll => {
                // Allowed
            }
            super::request::RequestPolicy::AllowList(list) => {
                let requester = link.remote_identity().map(|id| *id.hash());
                let allowed = requester.is_some_and(|hash| list.contains(&hash));
                if !allowed {
                    crate::tracing::debug!(
                        link = %HexShort(link_id.as_bytes()),
                        "Request: identity not in allow list, dropping"
                    );
                    // Still dropped: no reply leaves because of this. The
                    // event is for an endpoint whose verb owes a typed
                    // refusal and a board that logs who knocked (#235).
                    self.events.push(NodeEvent::RequestRefused {
                        link_id,
                        destination_hash,
                        request_id,
                        path,
                        requester,
                    });
                    return RequestDispatch::Ignored;
                }
            }
        }

        // OBS-3 (Codeberg #114): endpoint request dispatch (e.g. the
        // remote-management `/status` responder). Fires only after the auth
        // policy passes, so it marks a request the endpoint actually answers.
        // `path` is deliberately omitted (it is a name-type string, #113); the
        // stable `path_hash` identifies the handler.
        crate::tracing::debug!(
            event = "REQUEST_RX",
            link = %HexShort(link_id.as_bytes()),
            path_hash = %HexShort(&path_hash),
            request_id = %HexShort(&request_id),
        );

        self.events.push(NodeEvent::RequestReceived {
            link_id,
            destination_hash,
            request_id,
            path,
            path_hash,
            data,
            requested_at,
        });
        RequestDispatch::Dispatched
    }

    /// Handle an incoming response packet (initiator side).
    ///
    /// Protocol: plaintext = msgpack fixarray(2) [request_id, response_data].
    fn handle_response_packet(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };

        if link.state() != LinkState::Active {
            return;
        }
        link.record_inbound(now_ms);

        // Decrypt
        let encrypted_data = packet.data.as_slice();
        let max_plaintext_len = encrypted_data.len();
        let mut plaintext = alloc::vec![0u8; max_plaintext_len];
        let plaintext_len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!(
                    link = %HexShort(link_id.as_bytes()),
                    "Response packet decryption failed"
                );
                return;
            }
        };
        let plaintext = &plaintext[..plaintext_len];

        self.handle_response_payload(link_id, plaintext);
    }

    /// Parse and correlate a decrypted response payload.
    ///
    /// Shared by ordinary Response packets and response Resources. Responses
    /// are accepted only on the link where the request is pending.
    pub(super) fn handle_response_payload(&mut self, link_id: LinkId, plaintext: &[u8]) {
        use crate::msgpack::{read_fixarray_len, read_msgpack_bin, read_msgpack_raw_value};

        // Parse msgpack
        let mut pos = 0;
        let Some(2) = read_fixarray_len(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Response: invalid array header"
            );
            return;
        };
        let Some(request_id_bytes) = read_msgpack_bin(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Response: invalid request_id"
            );
            return;
        };
        if request_id_bytes.len() != crate::constants::TRUNCATED_HASHBYTES {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                len = request_id_bytes.len(),
                "Response: request_id wrong length"
            );
            return;
        }
        let mut request_id = [0u8; crate::constants::TRUNCATED_HASHBYTES];
        request_id.copy_from_slice(request_id_bytes);

        let Some(response_data) = read_msgpack_raw_value(plaintext, &mut pos) else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                "Response: invalid response data"
            );
            return;
        };

        // Correlate the response before removing the pending request. A valid
        // ID arriving on another link must not consume the real request.
        if self
            .pending_requests
            .get(&request_id)
            .is_none_or(|request| request.link_id != link_id)
        {
            crate::tracing::trace!(
                link = %HexShort(link_id.as_bytes()),
                request_id = %HexShort(&request_id),
                "Response: no pending request found, ignoring"
            );
            return;
        }
        self.remove_pending_request(&request_id);

        self.events.push(NodeEvent::ResponseReceived {
            link_id,
            request_id,
            response_data: response_data.to_vec(),
            metadata: None,
        });
    }

    /// Parse a wrapped request response payload `[request_id, response_data]`
    /// (msgpack fixarray(2)): the framing both `send_response` (single packet)
    /// and `send_response_resource` (`> MDU` resource) produce. Returns the
    /// 16-byte `request_id` and the raw response value. Used by the response-
    /// resource completion path to mirror Python `response_resource_concluded`
    /// unpacking `unpacked_response[0]` / `unpacked_response[1]`.
    fn parse_wrapped_response(
        plaintext: &[u8],
    ) -> Option<([u8; crate::constants::TRUNCATED_HASHBYTES], Vec<u8>)> {
        use crate::msgpack::{read_fixarray_len, read_msgpack_bin, read_msgpack_raw_value};
        let mut pos = 0;
        if read_fixarray_len(plaintext, &mut pos)? != 2 {
            return None;
        }
        let request_id_bytes = read_msgpack_bin(plaintext, &mut pos)?;
        let request_id: [u8; crate::constants::TRUNCATED_HASHBYTES] =
            request_id_bytes.try_into().ok()?;
        let response_data = read_msgpack_raw_value(plaintext, &mut pos)?;
        Some((request_id, response_data.to_vec()))
    }

    /// Handle a CacheRequest packet: re-send a cached resource proof if we have it.
    fn handle_cache_request(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        link.record_inbound(now_ms);

        let proof = link
            .resource_proof_asked_for(packet.data.as_slice())
            .and_then(|proof| link.build_resource_proof_packet(proof, &mut self.rng).ok());
        let Some(proof_bytes) = proof else {
            crate::tracing::debug!(
                link = %HexShort(link_id.as_bytes()),
                len = packet.data.as_slice().len(),
                "CacheRequest for unknown hash"
            );
            return;
        };

        link.record_outbound(now_ms);
        crate::tracing::debug!(
            link = %HexShort(link_id.as_bytes()),
            "Re-sending cached resource proof"
        );
        self.route_link_packet(&link_id, &proof_bytes);
    }

    /// Reset the pending-request deadline for every pending request
    /// on `link_id` to `now_ms`. Bug #26 fix: the rtt-derived timeout
    /// set at `send_request` (mod.rs) would otherwise fire while a
    /// resource transfer is still actively delivering chunks, because
    /// the Response packet queues behind the resource data on slow
    /// links (LoRa airtime). Any observed inbound traffic on the same
    /// link counts as peer progress — reset the timer so it reflects
    /// "is the peer still answering?" rather than "how long will the
    /// transfer take?".
    pub(super) fn reset_pending_requests_on_link(&mut self, link_id: &LinkId, now_ms: u64) {
        for pr in self.pending_requests.values_mut() {
            if pr.link_id == *link_id {
                if let Some(response_started_at_ms) = &mut pr.response_started_at_ms {
                    *response_started_at_ms = now_ms;
                }
            }
        }
    }

    /// Check for request timeouts and emit RequestTimedOut events.
    pub(super) fn check_request_timeouts(&mut self, now_ms: u64) {
        let expired: Vec<[u8; crate::constants::TRUNCATED_HASHBYTES]> = self
            .pending_requests
            .iter()
            .filter(|(_, pr)| {
                pr.response_started_at_ms
                    .is_some_and(|started| started.saturating_add(pr.timeout_ms) < now_ms)
            })
            .map(|(id, _)| *id)
            .collect();

        for request_id in expired {
            if let Some(pr) = self.remove_pending_request(&request_id) {
                self.events.push(NodeEvent::RequestTimedOut {
                    link_id: pr.link_id,
                    request_id: pr.request_id,
                });
            }
        }
    }

    /// Apply Resource outcomes to correlated outgoing requests.
    ///
    /// Request-body uploads and response-Resource downloads are phases where
    /// the Resource engine owns liveness. A transfer failure therefore fails
    /// the semantic request immediately instead of waiting for its ordinary
    /// response timeout.
    pub(super) fn reconcile_request_resource_outcomes(&mut self) {
        // Only inspect events that existed on entry. A failed transfer appends
        // a RequestTimedOut below, which is deliberately not another Resource
        // outcome. Indexing avoids a temporary allocation on constrained nodes.
        let outcome_count = self.events.len();
        let now_ms = self.transport.clock().now_ms();
        for index in 0..outcome_count {
            let outcome = match self.events.get(index) {
                Some(NodeEvent::ResourceCompleted {
                    link_id,
                    resource_hash,
                    is_sender,
                    ..
                }) => Some((*link_id, *resource_hash, *is_sender, true)),
                Some(NodeEvent::ResourceFailed {
                    link_id,
                    resource_hash,
                    is_sender,
                    ..
                }) => Some((*link_id, *resource_hash, *is_sender, false)),
                _ => None,
            };
            let Some((link_id, resource_hash, is_sender, completed)) = outcome else {
                continue;
            };
            if !is_sender && !completed {
                if let Some(split) = self.split_internal.as_mut() {
                    split.reassembly.retain(|(link, _), entry| {
                        *link != link_id || entry.current_hash != resource_hash
                    });
                    if split.is_empty() {
                        self.split_internal = None;
                    }
                }
            }
            let request_id = if is_sender {
                self.request_resource_uploads.get(&resource_hash).copied()
            } else {
                self.response_resource_downloads
                    .get(&resource_hash)
                    .copied()
            };
            let Some(request_id) = request_id else {
                continue;
            };
            let matches_link = self
                .pending_requests
                .get(&request_id)
                .is_some_and(|pending| pending.link_id == link_id);
            if !matches_link {
                continue;
            }

            if is_sender {
                self.request_resource_uploads.remove(&resource_hash);
            } else {
                self.response_resource_downloads.remove(&resource_hash);
            }
            if completed {
                // A normal response-Resource completion is decoded by
                // handle_response_payload before this reconciliation pass and
                // has already removed the pending request. If decoding did not
                // produce a response, re-arm the bounded semantic timeout.
                // A peer may advertise its response before the sender-side
                // proof for a request Resource is processed. In that race the
                // accepted response download remains the active phase, so its
                // Resource watchdog must continue to own liveness.
                let response_in_progress = self
                    .response_resource_downloads
                    .values()
                    .any(|mapped_request| *mapped_request == request_id);
                if !is_sender || !response_in_progress {
                    if let Some(pending) = self.pending_requests.get_mut(&request_id) {
                        pending.response_started_at_ms = Some(now_ms);
                    }
                }
            } else if let Some(pending) = self.remove_pending_request(&request_id) {
                // RequestTimedOut is the existing request-failure notification
                // used by sans-I/O clients. The preceding ResourceFailed event
                // retains the precise transport failure reason.
                self.events.push(NodeEvent::RequestTimedOut {
                    link_id: pending.link_id,
                    request_id: pending.request_id,
                });
            }
        }
    }

    fn remove_pending_request(
        &mut self,
        request_id: &[u8; crate::constants::TRUNCATED_HASHBYTES],
    ) -> Option<super::request::PendingRequest> {
        let pending = self.pending_requests.remove(request_id);
        if pending.is_some() {
            self.request_resource_uploads
                .retain(|_, mapped_request| mapped_request != request_id);
            self.response_resource_downloads
                .retain(|_, mapped_request| mapped_request != request_id);
        }
        pending
    }

    fn remove_pending_requests_for_link(&mut self, wire_id: LinkId, visible_id: LinkId) {
        self.pending_requests
            .retain(|_, pending| pending.link_id != wire_id && pending.link_id != visible_id);
        let pending_requests = &self.pending_requests;
        self.request_resource_uploads
            .retain(|_, request_id| pending_requests.contains_key(request_id));
        self.response_resource_downloads
            .retain(|_, request_id| pending_requests.contains_key(request_id));
    }

    /// If the link is Stale and we receive any valid packet, recover to Active.
    /// Matches Python Link.py:983-984.
    pub(super) fn try_recover_stale(&mut self, link_id: &LinkId, now_ms: u64) -> bool {
        let Some(link) = self.links.get_mut(link_id) else {
            return false;
        };
        if link.state() == LinkState::Stale {
            link.set_state(LinkState::Active);
            link.record_inbound(now_ms);
            self.events
                .push(NodeEvent::LinkRecovered { link_id: *link_id });
            crate::tracing::debug!(link = %HexFmt(link_id.as_bytes()), "link_mgr: recovered from stale");
            true
        } else {
            false
        }
    }

    // Internal: Resource Handlers
    /// Handle a ResourceAdv packet (incoming advertisement).
    fn handle_resource_adv(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        rx: LinkRx<'_>,
        now_ms: u64,
    ) {
        use crate::resource::{
            incoming::IncomingResource, ResourceAdvertisement, ResourceStrategy,
        };

        // Resources whose assembly runs outside the node (leviculum#71) are
        // still this link's incoming transfers, though its list no longer
        // holds them: they count against its bound, and a repeat of their
        // advertisement is a transfer under way.
        let assembling: alloc::vec::Vec<[u8; 32]> = self
            .assembling_resources
            .range(super::link_resource_range(&link_id))
            .map(|((_, hash), _)| *hash)
            .collect();
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        if link.state() != LinkState::Active {
            return;
        }
        link.record_inbound(now_ms);

        // An ADV parked for the application is decided there, ignore
        if link.has_pending_resource() {
            crate::tracing::debug!("Resource ADV on link with active resource, ignoring");
            return;
        }

        // Decrypt the advertisement
        let encrypted_data = packet.data.as_slice();
        let mut plaintext = alloc::vec![0u8; encrypted_data.len()];
        let len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!("Resource ADV decryption failed");
                return;
            }
        };
        plaintext.truncate(len);

        // Parse advertisement
        let adv = match ResourceAdvertisement::unpack(&plaintext) {
            Ok(adv) => adv,
            Err(_) => {
                crate::tracing::debug!("Resource ADV parse failed");
                return;
            }
        };

        // +ciris: a repeat that the rest of its transfer overtook: the
        // sender's timer fired while our request was on its way. Taken for a
        // new resource, as in the reference, it brought the host the same file
        // again, had a request carried out twice, or began what was refused.
        // A sender that missed that hears it again.
        match link.resource_concluded(&adv.resource_hash) {
            Some(true) => {
                crate::tracing::debug!("Resource ADV repeats a transfer that arrived, ignoring");
                return;
            }
            Some(false) => {
                self.refuse_incoming_resource(&link_id, &adv.resource_hash, now_ms, "unwanted");
                return;
            }
            None => {}
        }

        // A repeated advertisement of a resource this link already
        // carries, before any part of it arrived, means the sender never
        // heard our request: it leaves `Advertised` on the first REQ and
        // re-advertises only until then. Send the request again instead of
        // letting both sides wait out their timers (Codeberg #404: the lost
        // REQ stranded a 10 KB transfer for the sender's whole 48 s
        // advertisement budget). Python ignores the repeat
        // (`Resource.py:223-236`); a REQ is what its sender waits for, so the
        // answer is plain wire. A repeat after parts arrived is ignored. An
        // advertisement for a DIFFERENT resource is a new transfer and goes
        // on below (Codeberg #657).
        if assembling.contains(&adv.resource_hash) {
            crate::tracing::debug!("Resource ADV repeats a transfer being assembled, ignoring");
            return;
        }
        if let Some(res) = link.incoming_resource_mut(&adv.resource_hash) {
            let Some(req_payload) =
                res.request_again_for_readvertisement(&adv.resource_hash, now_ms)
            else {
                crate::tracing::debug!("Resource ADV repeats a transfer under way, ignoring");
                return;
            };
            match link.build_data_packet_with_context(
                &req_payload,
                PacketContext::ResourceReq,
                &mut self.rng,
            ) {
                Ok(pkt) => {
                    crate::tracing::debug!(
                        event = "RESOURCE_REQ_AGAIN",
                        rh = %HexFmt(&adv.resource_hash[..4]),
                        link = %HexShort(link_id.as_bytes()),
                    );
                    link.record_outbound(now_ms);
                    self.route_link_packet(&link_id, &pkt);
                }
                Err(e) => {
                    crate::tracing::debug!("Failed to build REQ packet: {e}");
                }
            }
            return;
        }

        // The reference sends a request or response past one segment as a
        // split resource, every segment flagged and carrying the request id
        // (`reference/Reticulum/RNS/Resource.py:770-778`), and accepts each
        // segment's advertisement through the same request or response arm
        // (`reference/Reticulum/RNS/Link.py:1073-1088`). Segment 1 opens a
        // reassembly, a later segment must be the next one of an open
        // reassembly on this link; anything else cannot be put together and
        // is ignored (Codeberg #666).
        let split_internal = (adv.flags.is_request || adv.flags.is_response)
            && adv.request_id.is_some()
            && adv.total_segments > 1;
        if split_internal {
            let key = (link_id, adv.original_hash);
            let fits = if adv.segment_index == 1 {
                adv.data_size <= crate::resource::RESOURCE_MAX_REASSEMBLED_SIZE as u64
            } else {
                self.split_internal
                    .as_ref()
                    .and_then(|split| split.reassembly.get(&key))
                    .is_some_and(|r| {
                        r.next_index == adv.segment_index && r.total_segments == adv.total_segments
                    })
            };
            if !fits {
                crate::tracing::debug!(
                    event = "RESOURCE_SPLIT_INTERNAL_REFUSED",
                    link = %HexShort(link_id.as_bytes()),
                    segment = adv.segment_index,
                    total = adv.total_segments,
                    size = adv.data_size,
                );
                return;
            }
        } else if (adv.flags.is_request || adv.flags.is_response)
            && (adv.flags.split || adv.segment_index != 1)
        {
            crate::tracing::debug!(
                segment = adv.segment_index,
                total = adv.total_segments,
                "Request/response Resource with an inconsistent segment shape, ignoring"
            );
            return;
        }
        let split_key = (link_id, adv.original_hash);
        let split_segment = (adv.segment_index, adv.total_segments);

        // Request and response Resources are Link protocol internals, not
        // application Resources. Python accepts request Resources regardless
        // of `resource_strategy`, and accepts response Resources only when
        // their advertised request ID belongs to a pending request on this
        // exact link.
        let is_request = adv.request_id.is_some() && adv.flags.is_request;
        let is_response = adv.request_id.is_some() && !is_request && adv.flags.is_response;
        let response_request_id = if is_response {
            adv.request_id.as_deref().and_then(|bytes| {
                <[u8; crate::constants::TRUNCATED_HASHBYTES]>::try_from(bytes).ok()
            })
        } else {
            None
        };
        let strategy = if is_request {
            ResourceStrategy::AcceptAll
        } else if is_response {
            let matching_pending_request = response_request_id
                .and_then(|request_id| self.pending_requests.get(&request_id))
                .is_some_and(|request| request.link_id == link_id);

            if !matching_pending_request {
                crate::tracing::trace!(
                    link = %HexShort(link_id.as_bytes()),
                    "Response Resource has no matching pending request, ignoring"
                );
                return;
            }
            ResourceStrategy::AcceptAll
        } else {
            link.resource_strategy()
        };

        // A link carries a bounded number of incoming resources; one it
        // would take but has no room for is refused now.
        if strategy != ResourceStrategy::AcceptNone
            && link.incoming_resource_count() + assembling.len()
                >= usize::from(self.max_incoming_resources_per_link)
        {
            self.refuse_incoming_resource(&link_id, &adv.resource_hash, now_ms, "incoming_full");
            self.drop_link_packet(packet, rx, DropReason::ResourceFull);
            return;
        }
        // Without the `compression` feature (every board build: bz2 needs
        // megabytes against a 96 KiB heap) a compressed resource could only
        // fail at assembly, after every part had crossed the air. Refuse it
        // here instead, before the first request, so the sender fails it at
        // once (review finding L-0028). Python senders compress whenever it
        // shrinks the data (`reference/Reticulum/RNS/Resource.py:248`).
        // A node built with the decompressor can still say it has none
        // (`NodeCoreBuilder::decompresses`), so a host test meets the
        // refusal a board's home answer met (1459).
        if strategy != ResourceStrategy::AcceptNone && adv.flags.compressed && !self.decompresses {
            self.refuse_incoming_resource(&link_id, &adv.resource_hash, now_ms, "compressed");
            self.drop_link_packet(packet, rx, DropReason::ResourceCompressed);
            return;
        }
        let resource_hash = adv.resource_hash;
        let transfer_size = adv.transfer_size;
        let data_size = adv.data_size;
        let link_mdu = link.mdu();
        let part_sizes = self.direct_links.part_sizes(&link_id, link, &adv);
        let window_policy = self.resource_window_policy.for_path(
            link.attached_interface()
                .map(|i| self.transport.interface_kind(i)),
            link.rtt_ms(),
        );
        let mut accepted_response_request = None;

        match strategy {
            ResourceStrategy::AcceptAll => {
                // Request Resources and responses matching a pending request
                // bypass the application Resource strategy, matching Python.
                match IncomingResource::from_advertisement_sized(
                    &adv,
                    link_mdu,
                    part_sizes,
                    now_ms,
                    self.max_incoming_resource_size,
                    window_policy,
                ) {
                    Ok((incoming, req_payload)) => {
                        let req_packet = link.build_data_packet_with_context(
                            &req_payload,
                            PacketContext::ResourceReq,
                            &mut self.rng,
                        );
                        match req_packet {
                            Ok(pkt) => {
                                link.push_incoming_resource(incoming);
                                link.record_outbound(now_ms);
                                self.route_link_packet(&link_id, &pkt);
                                self.events.push(NodeEvent::ResourceTransferStarted {
                                    link_id,
                                    resource_hash,
                                    is_sender: false,
                                });
                                accepted_response_request = response_request_id;
                            }
                            Err(e) => {
                                crate::tracing::debug!("Failed to build REQ packet: {e}");
                            }
                        }
                    }
                    Err(e) => {
                        crate::tracing::debug!("Failed to create IncomingResource: {e}");
                    }
                }
            }
            ResourceStrategy::AcceptApp => {
                // Store for application to accept/reject.
                link.set_pending_resource_adv(adv);
                self.events.push(NodeEvent::ResourceAdvertised {
                    link_id,
                    resource_hash,
                    transfer_size,
                    data_size,
                });
            }
            ResourceStrategy::AcceptNone => {
                crate::tracing::trace!("Resource ADV rejected (strategy=AcceptNone)");
            }
        }

        // An accepted segment of a split request or response opens (segment
        // 1) or advances the reassembly the next segment is checked against.
        if split_internal
            && self.links.get(&link_id).is_some_and(|l| {
                l.incoming_resources()
                    .iter()
                    .any(|r| r.resource_hash() == &resource_hash)
            })
        {
            let (segment_index, total_segments) = split_segment;
            if segment_index == 1 {
                self.split_internal
                    .get_or_insert_with(Default::default)
                    .reassembly
                    .insert(
                        split_key,
                        SplitReassembly {
                            next_index: 1,
                            total_segments,
                            current_hash: resource_hash,
                            data: Vec::new(),
                            metadata: None,
                        },
                    );
            } else if let Some(entry) = self
                .split_internal
                .as_mut()
                .and_then(|split| split.reassembly.get_mut(&split_key))
            {
                entry.current_hash = resource_hash;
            }
        }

        if let Some(request_id) = accepted_response_request {
            self.response_resource_downloads
                .insert(resource_hash, request_id);
            if let Some(pending) = self.pending_requests.get_mut(&request_id) {
                // The Resource transfer watchdog now owns liveness. Leaving
                // the ordinary response timer armed could fail a healthy
                // transfer on slow/single-threaded transports.
                pending.response_started_at_ms = None;
            }
        }

        // Bug #26: ADV arrival is peer progress — reset the
        // pending-request deadline for any in-flight request on this
        // link. The Response packet for a fetch_file request is
        // queued behind the resource data on slow links; resetting
        // here prevents the timer from firing mid-transfer.
        self.reset_pending_requests_on_link(&link_id, now_ms);
    }

    /// Refuse an advertised resource this node would take but cannot: a
    /// receiver cancel (RCL) naming it, the reply `Resource.reject` sends
    /// (`reference/Reticulum/RNS/Resource.py:157-161`), so the sender fails
    /// it at once. `reason` is the event's `reason` key: `incoming_full`
    /// when the link already carries `max_incoming_resources_per_link`
    /// incoming ones, `compressed` when this build cannot decompress it,
    /// `unwanted` when one of the two hosts has ended it before (+ciris).
    /// Ignoring it left the sender re-advertising into silence until its
    /// whole advertisement budget ran out (Codeberg #657, audit D12).
    ///
    /// The event below is debug-only, compiled out on a board. Where the
    /// advertisement packet is still in hand (`handle_resource_adv`) the
    /// caller also records it as a `resource-full` or `resource-compressed`
    /// drop, which a board prints as `[DROP]` (867). `accept_resource`'s
    /// late refusal has no packet left to name; its caller learns of it from
    /// the `TransferInProgress` it returns.
    pub(super) fn refuse_incoming_resource(
        &mut self,
        link_id: &LinkId,
        resource_hash: &[u8; 32],
        now_ms: u64,
        reason: &'static str,
    ) {
        let Some(link) = self.links.get_mut(link_id) else {
            return;
        };
        crate::tracing::debug!(
            event = "RESOURCE_ADV_REFUSED",
            rh = %HexFmt(&resource_hash[..4]),
            link = %HexShort(link_id.as_bytes()),
            reason = reason,
            held = link.incoming_resource_count(),
        );
        self.tell_resource_ended(link_id, resource_hash, now_ms);
    }

    /// Tell the sender of a resource that this end does not take it (RCL).
    fn tell_resource_ended(&mut self, link_id: &LinkId, resource_hash: &[u8; 32], now_ms: u64) {
        let Some(link) = self.links.get_mut(link_id) else {
            return;
        };
        match link.build_data_packet_with_context(
            resource_hash,
            PacketContext::ResourceRcl,
            &mut self.rng,
        ) {
            Ok(pkt) => {
                link.record_outbound(now_ms);
                self.route_link_packet(link_id, &pkt);
            }
            Err(e) => {
                crate::tracing::debug!("Failed to build RCL packet: {e}");
            }
        }
    }

    /// Handle a ResourceReq packet (sender receives receiver's request).
    fn handle_resource_req(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        if link.state() != LinkState::Active {
            // A retry REQ arriving on a not-yet/no-longer Active link is
            // silently dropped here; make that visible (#85).
            crate::tracing::debug!(
                event = "RESOURCE_REQ_DROP",
                reason = "link_not_active",
                link = %HexFmt(&link_id.as_bytes()[..4]),
                state = ?link.state(),
            );
            return;
        }
        link.record_inbound(now_ms);

        // Decrypt REQ
        let encrypted_data = packet.data.as_slice();
        let mut plaintext = alloc::vec![0u8; encrypted_data.len()];
        let len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!("Resource REQ decryption failed");
                return;
            }
        };
        plaintext.truncate(len);

        // Forward to outgoing resource
        if link.outgoing_resource().is_none() {
            crate::tracing::debug!("Resource REQ but no outgoing resource");
            return;
        }

        // Need immutable link ref for handle_request, extract what we need first
        // Then call handle_request with a fresh borrow
        let packets = {
            let link_mut = self.links.get_mut(&link_id).unwrap();
            let mut res = link_mut.take_outgoing_resource().unwrap();
            let link_ref = &*link_mut; // immutable reborrow

            let result = res.handle_request(&plaintext, link_ref, &mut self.rng, now_ms);

            // Check status to decide what events to emit
            let status = res.status();

            // Capture progress before storing resource back
            let progress = res.progress();
            let transfer_size = res.transfer_size();
            let data_size = res.uncompressed_size();
            let res_hash = *res.resource_hash();

            // Put back
            self.links
                .get_mut(&link_id)
                .unwrap()
                .set_outgoing_resource(res);

            match result {
                Ok(pkts) => {
                    if status == crate::resource::ResourceStatus::Transferring
                        || status == crate::resource::ResourceStatus::AwaitingProof
                    {
                        // Emit progress (skip at 1.0, completion is a separate event)
                        if progress < 1.0 {
                            self.events.push(NodeEvent::ResourceProgress {
                                link_id,
                                resource_hash: res_hash,
                                progress,
                                transfer_size,
                                data_size,
                                is_sender: true,
                            });
                        }
                    }
                    pkts
                }
                Err(e) => {
                    crate::tracing::debug!("Resource handle_request failed: {e}");
                    return;
                }
            }
        };

        // Route all generated packets
        for pkt in &packets {
            self.route_link_packet(&link_id, pkt);
        }

        // Update outbound timestamp
        if let Some(link) = self.links.get_mut(&link_id) {
            link.record_outbound(now_ms);
        }
    }

    /// Handle a Resource data part (receiver gets raw data).
    fn handle_resource_data(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        use crate::resource::incoming::ResourcePartResult;

        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        if link.state() != LinkState::Active {
            // A resource part arriving on a not-Active link is silently
            // dropped here; make that visible (#85).
            crate::tracing::debug!(
                event = "RESOURCE_PART_DROP",
                reason = "link_not_active",
                link = %HexFmt(&link_id.as_bytes()[..4]),
                state = ?link.state(),
            );
            return;
        }
        link.record_inbound(now_ms);

        // Resource data parts are NOT encrypted per-packet (context=RESOURCE skips encryption)
        // The data is raw (pre-encrypted in bulk by the sender)
        let part_data = packet.data.as_slice();
        let rtt_ms = link.rtt_ms();

        // Take the incoming resource this part belongs to out for processing
        let (slot, mut incoming) = match link.take_incoming_resource_for_part(part_data) {
            Some(taken) => taken,
            None => {
                crate::tracing::debug!("Resource data but no incoming resource");
                return;
            }
        };

        let result = incoming.receive_part(part_data, now_ms, rtt_ms);
        let resource_hash = *incoming.resource_hash();
        let resource_flags = incoming.flags();
        let mut completed_internal_payload: Option<alloc::vec::Vec<u8>> = None;

        match result {
            ResourcePartResult::Continue => {
                link.restore_incoming_resource(slot, incoming);
            }
            ResourcePartResult::SendRequest(req_payload) => {
                // Capture progress before storing resource back
                let progress = incoming.progress();
                let transfer_size = incoming.transfer_size();
                let data_size = incoming.data_size();

                // Encrypt and send REQ
                let req_pkt = link.build_data_packet_with_context(
                    &req_payload,
                    PacketContext::ResourceReq,
                    &mut self.rng,
                );
                link.restore_incoming_resource(slot, incoming);

                // Emit progress event
                self.events.push(NodeEvent::ResourceProgress {
                    link_id,
                    resource_hash,
                    progress,
                    transfer_size,
                    data_size,
                    is_sender: false,
                });

                match req_pkt {
                    Ok(pkt) => {
                        link.record_outbound(now_ms);
                        self.route_link_packet(&link_id, &pkt);
                    }
                    Err(e) => {
                        crate::tracing::debug!(
                            "Resource REQ packet build failed on link {}: {:?}",
                            link_id,
                            e
                        );
                    }
                }
            }
            ResourcePartResult::Assembling => {
                // All parts received. Deferred (leviculum#71): leave the
                // resource in its link, ready, until the caller takes a job
                // for it (`take_resource_assembly_jobs`); it then waits in
                // `assembling_resources` and concludes in
                // `complete_resource_assembly`. Inline otherwise.
                if self.defer_resource_assembly {
                    link.restore_incoming_resource(slot, incoming);
                    self.pending_assembly.push((link_id, resource_hash));
                } else {
                    let outcome = incoming.assemble(&*link);
                    match self.conclude_incoming_resource(link_id, incoming, outcome, now_ms) {
                        ResourceConclusion::Deliver(payload) => {
                            completed_internal_payload = payload;
                        }
                        // A split request/response segment is held for the
                        // next; nothing more happens for this part.
                        ResourceConclusion::Held => return,
                    }
                }
            }
            ResourcePartResult::InvalidPart => {
                link.restore_incoming_resource(slot, incoming);
                // Raised from trace to debug (#85): pairs with the detailed
                // RESOURCE_PART_REJECT event emitted inside receive_part.
                crate::tracing::debug!(
                    "Received resource part with no matching hash (rh={}, len={})",
                    HexFmt(&resource_hash[..4]),
                    part_data.len(),
                );
            }
        }

        // Bug #26: any resource-part arrival on this link means the
        // peer is answering. Reset the pending-request deadline so
        // the rtt-derived timer (`check_request_timeouts`) does not
        // fire mid-transfer.
        self.reset_pending_requests_on_link(&link_id, now_ms);

        // Link-level request/response Resources complete through the same
        // parser, authorization and pending-request machinery as their packet
        // counterparts. A request Resource produces ONLY the semantic
        // RequestReceived event; an uncorrelated response Resource keeps its
        // ResourceCompleted so `reconcile_request_resource_outcomes` can
        // re-arm the pending request's semantic timeout.
        self.dispatch_completed_internal_payload(
            link_id,
            resource_flags,
            completed_internal_payload,
        );
    }

    /// Hand a concluded request or response Resource's payload to the
    /// request/response machinery (shared by inline and deferred assembly).
    pub(crate) fn dispatch_completed_internal_payload(
        &mut self,
        link_id: LinkId,
        resource_flags: crate::resource::ResourceFlags,
        completed_internal_payload: Option<alloc::vec::Vec<u8>>,
    ) {
        if let Some(payload) = completed_internal_payload {
            if resource_flags.is_request {
                let request_id = crate::crypto::truncated_hash(&payload);
                self.handle_request_payload(link_id, request_id, &payload);
            } else if resource_flags.is_response {
                self.handle_response_payload(link_id, &payload);
            }
        }
    }

    /// Conclude an incoming resource whose assembly has run (leviculum#71
    /// shares this between the inline and deferred paths): send the
    /// completion proof, then emit the completion, response delivery or
    /// failure, or hold a split request/response segment for the next.
    pub(crate) fn conclude_incoming_resource(
        &mut self,
        link_id: LinkId,
        incoming: crate::resource::incoming::IncomingResource,
        outcome: Result<
            (alloc::vec::Vec<u8>, Option<alloc::vec::Vec<u8>>),
            crate::resource::ResourceError,
        >,
        now_ms: u64,
    ) -> ResourceConclusion {
        let resource_hash = *incoming.resource_hash();
        let resource_flags = incoming.flags();
        let has_request_id = incoming.request_id().is_some();
        let mut completed_internal_payload: Option<alloc::vec::Vec<u8>> = None;
        match outcome {
            Ok((data, metadata)) => {
                // Build and send proof, caching for CacheRequest re-send.
                // Active or Stale: an off-lock assembly can finish after the
                // link went Stale (leviculum#71).
                let proof_pkt = match incoming.build_proof() {
                    Ok(pd) => self.links.get_mut(&link_id).and_then(|link| {
                        let pkt = link.build_resource_proof_packet(&pd, &mut self.rng).ok()?;
                        link.conclude_resource(resource_hash, Some(pd));
                        link.record_outbound(now_ms);
                        Some(pkt)
                    }),
                    Err(e) => {
                        crate::tracing::debug!("Failed to build resource proof: {e}");
                        None
                    }
                };
                if let Some(pkt) = proof_pkt {
                    self.route_link_packet(&link_id, &pkt);
                }

                // Clear incoming resource (segment complete)
                // (incoming is consumed, not put back)
                let seg_idx = incoming.segment_index();
                let total_segs = incoming.total_segments();

                // A split request or response body is delivered once,
                // whole, after its last segment; the segments before
                // it are appended and proven, and their sender then
                // advertises the next (Resource.py:708-749).
                let split_internal = total_segs > 1
                    && has_request_id
                    && (resource_flags.is_request || resource_flags.is_response);
                let (data, metadata) = if split_internal {
                    let key = (link_id, *incoming.original_hash());
                    let Some(entry) = self
                        .split_internal
                        .as_mut()
                        .and_then(|split| split.reassembly.get_mut(&key))
                    else {
                        crate::tracing::debug!(
                            "Split request/response segment without a reassembly"
                        );
                        return ResourceConclusion::Held;
                    };
                    if entry.next_index != seg_idx {
                        if let Some(split) = self.split_internal.as_mut() {
                            split.reassembly.remove(&key);
                        }
                        crate::tracing::debug!(
                            "Split request/response segment out of order, dropped"
                        );
                        return ResourceConclusion::Held;
                    }
                    if entry.data.is_empty() {
                        entry.data = data;
                    } else {
                        entry.data.extend_from_slice(&data);
                    }
                    if seg_idx == 1 {
                        entry.metadata = metadata;
                    }
                    entry.next_index = seg_idx.saturating_add(1);
                    if seg_idx < total_segs {
                        crate::tracing::debug!(
                            event = "RESOURCE_SPLIT_INTERNAL_SEGMENT",
                            link = %HexShort(link_id.as_bytes()),
                            segment = seg_idx,
                            total = total_segs,
                            held = entry.data.len(),
                        );
                        // Between two segments of a response nothing
                        // is transferring, so the request's own
                        // timer watches for the next advertisement.
                        if let Some(request_id) =
                            self.response_resource_downloads.remove(&resource_hash)
                        {
                            if let Some(pending) = self.pending_requests.get_mut(&request_id) {
                                pending.response_started_at_ms = Some(now_ms);
                            }
                        }
                        return ResourceConclusion::Held;
                    }
                    let joined = self
                        .split_internal
                        .as_mut()
                        .and_then(|split| split.reassembly.remove(&key));
                    if self
                        .split_internal
                        .as_ref()
                        .is_some_and(|split| split.is_empty())
                    {
                        self.split_internal = None;
                    }
                    match joined {
                        Some(entry) => (entry.data, entry.metadata),
                        None => return ResourceConclusion::Held,
                    }
                } else {
                    (data, metadata)
                };

                // Python `response_resource_concluded` (Link.py): a
                // completed resource whose ADV flagged `is_response` and
                // that matches an outstanding request is delivered to the
                // request path as `ResponseReceived` — the SAME shape as
                // the single-packet response — not the generic
                // `ResourceCompleted`. A response resource WITH metadata
                // is a file response (Python's `has_metadata` branch,
                // NomadNet `serve_file`): its data is the RAW response,
                // correlated by the request_id carried in the ADV. One
                // WITHOUT metadata carries the wrapped
                // `[request_id, response]` and is unpacked here.
                // A split response arrives here once, after its last
                // segment, with the segments' bodies joined above.
                let response_delivery = if incoming.is_response() {
                    if metadata.is_some() {
                        incoming
                            .request_id()
                            .and_then(|rid| {
                                <[u8; crate::constants::TRUNCATED_HASHBYTES]>::try_from(rid).ok()
                            })
                            .filter(|rid| self.pending_requests.contains_key(rid))
                            .map(|rid| (rid, None))
                    } else {
                        Self::parse_wrapped_response(&data)
                            .filter(|(rid, _)| self.pending_requests.contains_key(rid))
                            .map(|(rid, unwrapped)| (rid, Some(unwrapped)))
                    }
                } else {
                    None
                };

                if let Some((request_id, unwrapped)) = response_delivery {
                    self.remove_pending_request(&request_id);
                    // A file response's raw data IS the response value
                    // and its resource metadata (the `{"name": ...}`
                    // blob) rides along; a wrapped one delivers the
                    // unpacked value and has no metadata.
                    let (response_data, metadata) = match unwrapped {
                        Some(unwrapped) => (unwrapped, None),
                        None => (data, metadata),
                    };
                    self.events.push(NodeEvent::ResponseReceived {
                        link_id,
                        request_id,
                        response_data,
                        metadata,
                    });
                } else if has_request_id && resource_flags.is_request {
                    // A request Resource is Link-protocol internal:
                    // Python accepts its advertisement with
                    // `request_resource_concluded` as the resource's
                    // callback (Link.py:1073-1074), so the
                    // application's resource callbacks never see it.
                    // It concludes below as RequestReceived only — a
                    // completion event here reads as an application
                    // transfer to any consumer that serves uploads on
                    // the same link (the propagation-node engines fed
                    // it to `handle_upload` and refused the client's
                    // own oversized `/get`).
                    completed_internal_payload = Some(data);
                } else {
                    if has_request_id && resource_flags.is_response {
                        completed_internal_payload = Some(data.clone());
                    }

                    self.events.push(NodeEvent::ResourceCompleted {
                        link_id,
                        resource_hash,
                        data,
                        metadata,
                        is_sender: false,
                        segment_index: seg_idx,
                        total_segments: total_segs,
                    });
                }
            }
            Err(e) => {
                crate::tracing::debug!("Resource assembly failed: {e}");
                // +ciris: its sender would wait for the proof until it gives up.
                self.tell_resource_ended(&link_id, &resource_hash, now_ms);
                self.events.push(NodeEvent::ResourceFailed {
                    link_id,
                    resource_hash,
                    error: e,
                    is_sender: false,
                });
            }
        }
        ResourceConclusion::Deliver(completed_internal_payload)
    }

    /// Handle a ResourceHmu packet (hashmap update).
    fn handle_resource_hmu(&mut self, link_id: LinkId, packet: &Packet, now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };
        if link.state() != LinkState::Active {
            return;
        }
        link.record_inbound(now_ms);

        // Decrypt HMU
        let encrypted_data = packet.data.as_slice();
        let mut plaintext = alloc::vec![0u8; encrypted_data.len()];
        let len = match link.decrypt(encrypted_data, &mut plaintext) {
            Ok(len) => len,
            Err(_) => {
                crate::tracing::debug!("Resource HMU decryption failed");
                return;
            }
        };
        plaintext.truncate(len);

        // Forward to the incoming resource the update names
        // (`reference/Reticulum/RNS/Link.py:1125-1132`)
        let Some(hmu_hash) = plaintext
            .get(..32)
            .and_then(|h| <[u8; 32]>::try_from(h).ok())
        else {
            crate::tracing::debug!("Resource HMU too short");
            return;
        };
        let Some(incoming) = link.incoming_resource_mut(&hmu_hash) else {
            crate::tracing::debug!("Resource HMU but no incoming resource with its hash");
            return;
        };

        match incoming.handle_hashmap_update(now_ms, &plaintext) {
            Ok(Some(req_payload)) => {
                // Send the new REQ
                let req_pkt = link.build_data_packet_with_context(
                    &req_payload,
                    PacketContext::ResourceReq,
                    &mut self.rng,
                );
                if let Ok(pkt) = req_pkt {
                    link.record_outbound(now_ms);
                    self.route_link_packet(&link_id, &pkt);
                }
            }
            Ok(None) => {}
            Err(e) => {
                crate::tracing::debug!("Resource HMU processing failed: {e}");
            }
        }
    }

    /// Handle resource cancellation (ICL or RCL).
    fn handle_resource_cancel(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        is_incoming_cancel: bool,
    ) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };

        // Either names the resource it ends, and only that one ends
        // (`reference/Reticulum/RNS/Link.py:1134-1150`). +ciris: an RCL is
        // opened and held against that hash as well.
        let mut plaintext = alloc::vec![0u8; packet.data.len()];
        let Ok(len) = link.decrypt(packet.data.as_slice(), &mut plaintext) else {
            crate::tracing::debug!("Resource cancel decryption failed");
            return;
        };
        let Some(resource_hash) = plaintext
            .get(..len.min(32))
            .and_then(|h| <[u8; 32]>::try_from(h).ok())
        else {
            crate::tracing::debug!("Resource cancel too short");
            return;
        };

        if is_incoming_cancel {
            // ICL received = initiator (sender) cancelled = we are the
            // receiver.
            //
            // A resource queued for assembly retires its queue entry, and
            // one whose assembly is running outside the node fails now; its
            // late result then finds nothing waiting (leviculum#71).
            // +ciris: it does not begin again with a repeat of its
            // advertisement, nor with the first one if this overtook it.
            if link.resource_concluded(&resource_hash).is_none() {
                link.conclude_resource(resource_hash, None);
            }
            let key = (link_id, resource_hash);
            self.pending_assembly.remove(&key);
            if link.take_incoming_resource(&resource_hash).is_some()
                || self.assembling_resources.remove(&key).is_some()
            {
                self.events.push(NodeEvent::ResourceFailed {
                    link_id,
                    resource_hash,
                    error: crate::resource::ResourceError::Cancelled,
                    is_sender: false,
                });
            }
        } else {
            // RCL received = the receiver rejected or abandoned what we were
            // sending. Reported as its own error, not as Cancelled: the two
            // used to be the same value, so an application could not tell a
            // peer's rejection from its own cancel, and lncp printed
            // "Cancelled" for a transfer nobody local had cancelled.
            let sending = link.outgoing_resource();
            if sending.is_some_and(|sending| *sending.resource_hash() == resource_hash) {
                link.clear_outgoing_resource();
                self.events.push(NodeEvent::ResourceFailed {
                    link_id,
                    resource_hash,
                    error: crate::resource::ResourceError::RejectedByRemote,
                    is_sender: true,
                });
            }
        }
    }

    /// +ciris: one under a key of the hosts'.
    fn handle_sealed_resource_proof(
        &mut self,
        link_id: LinkId,
        packet: &Packet,
        rx: LinkRx<'_>,
        now_ms: u64,
    ) {
        let sealed = packet.data.as_slice();
        let mut proof = alloc::vec![0u8; sealed.len()];
        let link = self.links.get(&link_id);
        match link.and_then(|link| link.decrypt(sealed, &mut proof).ok()) {
            Some(len) => self.handle_resource_proof(link_id, &proof[..len], now_ms),
            None => self.drop_link_packet(packet, rx, DropReason::LinkDecryptFail),
        }
    }

    /// Handle a resource proof (sender receives completion proof).
    fn handle_resource_proof(&mut self, link_id: LinkId, proof_data: &[u8], now_ms: u64) {
        let Some(link) = self.links.get_mut(&link_id) else {
            return;
        };

        let mut res = match link.take_outgoing_resource() {
            Some(r) => r,
            None => {
                crate::tracing::debug!("Resource proof but no outgoing resource");
                return;
            }
        };

        let outcome = res.handle_proof(proof_data);

        // A validated resource proof is link activity (#124, L-0019):
        // refresh the activity clock and recover a Stale link BEFORE
        // branching on the status. The refresh used to sit on the
        // non-Complete `Ok(_)` arm below — but `handle_proof` returns only
        // `Ok(Complete)` or `Err`, so the live success path (the completion
        // proof, and each segment proof of a split transfer) never recorded
        // activity. Python: Link.py:972-984 `receive()` sets `last_inbound`
        // for every link packet, RESOURCE_PRF included, and flips
        // STALE back to ACTIVE.
        if outcome.is_ok() {
            self.try_recover_stale(&link_id, now_ms);
            if let Some(link) = self.links.get_mut(&link_id) {
                link.record_inbound(now_ms);
            }
        }

        match outcome {
            Ok(crate::resource::ResourceStatus::Complete) => {
                let resource_hash = *res.resource_hash();
                // Telemetry (leviculum#35): the completion proof confirms the
                // peer reassembled this whole (segment's) transfer — credit its
                // bytes as delivered on the link. Per-segment for split
                // transfers, so the counter advances as the transfer does.
                let delivered = res.transfer_size();
                if let Some(l) = self.links.get_mut(&link_id) {
                    l.add_resource_bytes_delivered(delivered);
                }
                // Segment complete. If this is a split transfer with more
                // segments to send, advertise the next one instead of signalling
                // completion (mirrors Python's next_segment.advertise()). Only
                // the final segment emits the sender's ResourceCompleted.
                let total_segments = match self.advance_outgoing_segments(&link_id, now_ms) {
                    SegmentAdvance::Sent => {
                        // A split request upload is correlated by the hash of
                        // the segment in flight, so its completion or failure
                        // is the next segment's to report (Codeberg #666).
                        if let Some(request_id) =
                            self.request_resource_uploads.remove(&resource_hash)
                        {
                            if let Some(next) = self
                                .links
                                .get(&link_id)
                                .and_then(|l| l.outgoing_resource())
                                .map(|r| *r.resource_hash())
                            {
                                self.request_resource_uploads.insert(next, request_id);
                            }
                        }
                        return;
                    }
                    SegmentAdvance::Done { total_segments } => {
                        self.end_split_send(&link_id);
                        total_segments
                    }
                    SegmentAdvance::Failed { error } => {
                        self.end_split_send(&link_id);
                        // A mid-transfer segment build or link-away: the
                        // transfer stopped short, so report failure instead of
                        // completion. The resource is not put back (Codeberg
                        // #270).
                        crate::tracing::debug!(
                            "Resource segment advance failed: {error}; reporting failure"
                        );
                        self.events.push(NodeEvent::ResourceFailed {
                            link_id,
                            resource_hash,
                            error,
                            is_sender: true,
                        });
                        return;
                    }
                };

                // Don't put the resource back, transfer is complete.
                self.events.push(NodeEvent::ResourceCompleted {
                    link_id,
                    resource_hash,
                    data: Vec::new(), // sender doesn't return data
                    metadata: None,
                    is_sender: true,
                    segment_index: total_segments,
                    total_segments,
                });
            }
            Ok(_) => {
                // Defensive arm for a future non-Complete success status:
                // keep the transfer in flight. (Activity was already
                // refreshed above.)
                if let Some(link) = self.links.get_mut(&link_id) {
                    link.set_outgoing_resource(res);
                }
            }
            Err(e) => {
                // +ciris: the transfer goes on, as in the reference
                // (`reference/Reticulum/RNS/Resource.py:782-825`).
                // A proof is not sealed, so anybody on the link's path can make
                // one, and that of a segment can come twice. One that stays out
                // still ends the transfer.
                crate::tracing::debug!("Resource proof validation failed: {e}");
                if let Some(link) = self.links.get_mut(&link_id) {
                    link.set_outgoing_resource(res);
                }
            }
        }
    }

    /// Forget the request tag of a split send on `link_id` once its plan is
    /// done or gone.
    pub(super) fn end_split_send(&mut self, link_id: &LinkId) {
        if let Some(split) = self.split_internal.as_mut() {
            split.sends.remove(link_id);
            if split.is_empty() {
                self.split_internal = None;
            }
        }
    }

    /// After a segment's proof, build and advertise the next segment of a split
    /// transfer, if any.
    ///
    /// The completed segment's OutgoingResource has already been taken by the
    /// caller and is not put back; when a next segment exists it replaces the
    /// resource on the link. Returns [`SegmentAdvance::Sent`] when the next
    /// segment was advertised (the caller must not emit ResourceCompleted yet),
    /// [`SegmentAdvance::Done`] with the transfer's total segment count when
    /// there are no more segments (single-segment transfers report 1), or
    /// [`SegmentAdvance::Failed`] when the next segment could not be built or
    /// the link went away mid-transfer (Codeberg #270).
    fn advance_outgoing_segments(&mut self, link_id: &LinkId, now_ms: u64) -> SegmentAdvance {
        use crate::packet::PacketContext;

        let mut plan = match self
            .links
            .get_mut(link_id)
            .and_then(|l| l.take_outgoing_segments())
        {
            Some(p) => p,
            None => return SegmentAdvance::Done { total_segments: 1 },
        };

        if !plan.has_next() {
            // Last segment just completed; drop the plan and signal completion.
            return SegmentAdvance::Done {
                total_segments: plan.total_segments(),
            };
        }

        let index = plan.next_index();

        // Build the next segment. Needs an immutable link borrow plus rng.
        let build = {
            let Some(link) = self.links.get(link_id) else {
                // Link gone before the next segment could be built: the
                // transfer failed, it did not complete (Codeberg #270).
                return SegmentAdvance::Failed {
                    error: crate::resource::ResourceError::LinkClosed,
                };
            };
            let request = self
                .split_internal
                .as_ref()
                .and_then(|split| split.sends.get(link_id))
                .filter(|send| &send.original_hash == plan.original_hash())
                .map(|send| &send.tag);
            plan.build_segment(
                index,
                &link.resource_crypt_params(),
                &mut self.rng,
                now_ms,
                request,
            )
        };

        let outgoing = match build {
            Ok(o) => o,
            Err(e) => {
                crate::tracing::debug!("Failed to build resource segment {index}: {e}");
                if let Some(link) = self.links.get_mut(link_id) {
                    link.clear_outgoing_resource();
                }
                return SegmentAdvance::Failed { error: e };
            }
        };

        let adv_bytes = outgoing.adv_packet().to_vec();
        plan.advance();

        let Some(link) = self.links.get_mut(link_id) else {
            // Link gone after the segment was built: still a failed transfer.
            return SegmentAdvance::Failed {
                error: crate::resource::ResourceError::LinkClosed,
            };
        };
        link.set_outgoing_resource(outgoing);
        link.set_outgoing_segments(plan);

        let adv_pkt = self.links.get_mut(link_id).and_then(|l| {
            l.build_data_packet_with_context(&adv_bytes, PacketContext::ResourceAdv, &mut self.rng)
                .ok()
        });
        if let Some(pkt) = adv_pkt {
            self.route_link_packet(link_id, &pkt);
        }
        SegmentAdvance::Sent
    }

    // Internal: Timeout / Polling
    /// Check for handshake timeouts on pending links
    pub(super) fn check_timeouts(&mut self, now_ms: u64, links: &[LinkId]) {
        let timeout_override = self.transport_config().link_establishment_timeout_ms;
        let timed_out = |link: &Link| {
            link.pending_since_ms().is_some_and(|started_at| {
                now_ms.saturating_sub(started_at)
                    > link.establishment_timeout_ms_with(timeout_override)
                    || self.direct_link_dials_again(link) // +ciris (leviculum#136)
            })
        };
        for link_id in self.those_of(links, timed_out) {
            let (is_initiator, destination_hash) = self
                .links
                .get(&link_id)
                .map(|l| (l.is_initiator(), *l.destination_hash()))
                .unwrap_or((false, DestinationHash::new([0; 16])));

            // Link request retry: if this is an initiator link and
            // retries remain, resend the link request and reset the timeout.
            //
            // Codeberg #66: the retry regenerates the ephemeral keys
            // before resending. An identical re-send dies in the FIRST
            // transport node's duplicate-hash dedup (DEDUP_DROP), making
            // a request lost on any later hop unrecoverable. Fresh keys
            // give the retry new bytes and a new link id — on the wire
            // indistinguishable from a Python application retrying with
            // a new RNS.Link (Python itself never retries internally).
            // The link is re-keyed in `links` under the new id; ids
            // already handed to callers resolve via `link_id_aliases`.
            if is_initiator {
                let retries_left = self
                    .link_retry_state
                    .get(&link_id)
                    .map(|r| r.remaining)
                    .unwrap_or(0);
                if retries_left > 0 {
                    let now_ms = self.transport.clock().now_ms();
                    if let Some(mut link) = self.links.remove(&link_id) {
                        let dest_hash_bytes = *destination_hash.as_bytes();
                        let route = link.route().copied();
                        let (next_hop, hops) =
                            self.link_request_hop(route.as_ref(), &dest_hash_bytes);
                        let hw_mtu = self.link_request_hw_mtu(&dest_hash_bytes, route.as_ref());
                        // +ciris (leviculum#136): the other way may be longer.
                        if self.direct_link_dials_again(&link) {
                            link.set_hops(hops);
                        }
                        link.regenerate_ephemeral_keys(&mut self.rng);
                        // Codeberg #129: fresh timeout jitter per retry so
                        // concurrent initiators keep de-syncing instead of
                        // retransmitting in lockstep.
                        link.reroll_establishment_jitter(&mut self.rng);
                        let packet =
                            link.build_link_request_packet_with_transport(next_hop, hops, hw_mtu);
                        let new_link_id = *link.id();
                        link.set_phase(LinkPhase::PendingOutgoing {
                            created_at_ms: now_ms,
                        });
                        crate::tracing::debug!(
                            "Link <{}> establishment timed out, retrying with fresh keys as <{}> ({} retries left)",
                            HexShort(link_id.as_bytes()),
                            HexShort(new_link_id.as_bytes()),
                            retries_left - 1
                        );
                        self.links.insert(new_link_id, link);

                        // Keep the insert↔register pairing (see remove_link)
                        // across the re-key.
                        self.transport.unregister_destination(link_id.as_bytes());
                        self.transport.register_destination(*new_link_id.as_bytes());

                        // Rebind retry bookkeeping and caller-visible ids.
                        // `attempt` is produced by the arm that owns the
                        // state rather than pre-seeded and overwritten: the
                        // `0` of a `let mut attempt = 0` is unreachable here
                        // (we are inside `retries_left > 0`, which read the
                        // very entry this removes), so it was a value no run
                        // could observe and, in the no-`tracing` firmware
                        // config where the RETX log below compiles away, an
                        // `unused_assignments` warning on every build.
                        let attempt = match self.link_retry_state.remove(&link_id) {
                            Some(mut retry) => {
                                retry.remaining -= 1;
                                retry.attempt = retry.attempt.saturating_add(1);
                                let attempt = retry.attempt;
                                self.link_retry_state.insert(new_link_id, retry);
                                attempt
                            }
                            None => 0,
                        };
                        for target in self.link_id_aliases.values_mut() {
                            if *target == link_id {
                                *target = new_link_id;
                            }
                        }
                        self.link_id_aliases.insert(link_id, new_link_id);
                        // +ciris (fourth review item 4): the host's
                        // escalation decision moves with the link, so a
                        // "no" given before establishment stays a "no".
                        self.direct_link_rekeyed(&link_id, &new_link_id);
                        // Event boundary: outbound events for this link
                        // report the ORIGINAL caller-visible id.
                        let origin = self.link_origin_ids.remove(&link_id).unwrap_or(link_id);
                        self.link_origin_ids.insert(new_link_id, origin);

                        // Route the retried request (+ciris: the way the
                        // first one went, if the host chose it).
                        let was_routed = self.send_link_request(
                            &new_link_id,
                            route.as_ref(),
                            &dest_hash_bytes,
                            &packet,
                        );

                        // Same target as LINK_REQUEST_TX, because a hardware
                        // run enables `leviculum_core::link` and nothing
                        // deeper: the "retrying with fresh keys" line above
                        // sits on this module's target, which every field
                        // RUST_LOG drops to `info`. Without this line the only
                        // trace a retransmit leaves in a field log is that the
                        // id on LINK_DIED is not the id on LINK_REQUEST_TX —
                        // the re-key — and #327 shows what that costs: a cell
                        // whose three spent attempts were read as one request
                        // that never got an answer. `prev` chains the attempt
                        // back to the request it replaces.
                        crate::tracing::debug!(
                            target: "leviculum_core::link",
                            "LINK_REQUEST_RETX link={} prev={} dest={} t_ms={} hops={} routed={} attempt={} retries_left={}",
                            HexShort(new_link_id.as_bytes()),
                            HexShort(link_id.as_bytes()),
                            HexShort(&dest_hash_bytes),
                            now_ms,
                            hops,
                            was_routed,
                            attempt,
                            retries_left - 1,
                        );
                        continue;
                    }
                }
            }

            // No retries left (or not initiator): original behavior
            crate::tracing::debug!(
                "Link <{}> establishment timed out (no retries left)",
                HexShort(link_id.as_bytes())
            );
            // `attempts` is how many link requests this establishment spent,
            // `threshold_ms` the timeout of the LAST one only (each retry
            // re-rolls its jitter). Reading elapsed against threshold without
            // it invites the #327 mistake: 40021 ms against a 13476 ms
            // threshold is not one attempt that waited three times too long,
            // it is three attempts that each timed out.
            let attempts = self
                .link_retry_state
                .get(&link_id)
                .map(|r| r.attempt)
                .unwrap_or(1);
            if let Some(l) = self.links.get(&link_id) {
                // The age beside `threshold_ms` has to be measured on the clock
                // the threshold is measured on, and for a handshake that never
                // completed that clock starts at the request, not at the last
                // inbound packet: such a link HAS no inbound packet, so
                // `now - last_inbound` is the process clock (Codeberg #354).
                // The field log of 2026-09-27 reported 91 responder culls as
                // `elapsed_since_activity_ms=9581430 threshold_ms=85824`; each
                // of them was 72-90 s old, i.e. on time, and the reviewer spent
                // a quarter of an hour on "the cull ran 2.6 h late".
                let since_request_ms = l
                    .pending_since_ms()
                    .map(|started_at| now_ms.saturating_sub(started_at));
                crate::tracing::debug!(
                    target: "leviculum_core::link",
                    "LINK_DIED link={} reason=other detail=handshake_timeout since_request_ms={} elapsed_since_activity_ms={} threshold_ms={} attempts={} rtt_ms={} keepalives_sent={} keepalives_acked={}",
                    HexShort(link_id.as_bytes()),
                    MsOrNone(since_request_ms),
                    MsOrNone(l.inbound_age_ms(now_ms)),
                    l.establishment_timeout_ms_with(timeout_override),
                    attempts,
                    l.rtt_ms(),
                    l.keepalives_sent(),
                    l.keepalives_acked(),
                );
            }
            self.remove_link(&link_id);
            self.emit_link_closed(
                link_id,
                LinkCloseReason::Timeout,
                is_initiator,
                destination_hash,
            );
        }

        // Raw Link packets mirror Python PacketReceipt timeout callbacks.
        // Channel receipt expiry remains silent because Channel owns retries
        // and terminal failure independently.
        for expired in self.receipt_tracker.expire(now_ms) {
            if expired.sequence.is_none() {
                self.events.push(NodeEvent::LinkDeliveryFailed {
                    link_id: expired.link_id,
                    packet_hash: expired.full_hash,
                });
            }
            let link = self.links.get(&expired.link_id);
            let channel = link.and_then(|l| l.channel());
            let sent_ms = expired.sent_ms;
            let out = |sequence| {
                channel.is_some_and(|ch| ch.is_out(sequence) || ch.may_show_the_queue(sent_ms))
            };
            if expired.sequence.is_some_and(out) {
                self.receipt_tracker.renew(expired, now_ms);
            }
        }
    }

    /// Check if any active links need to send keepalives (initiator only)
    pub(super) fn check_keepalives(&mut self, now_ms: u64, links: &[LinkId]) {
        let need_keepalive =
            |link: &Link| link.is_initiator() && link.should_send_keepalive(now_ms);
        for link_id in self.those_of(links, need_keepalive) {
            if let Some(link) = self.links.get_mut(&link_id) {
                if let Ok(packet) = link.build_keepalive_packet() {
                    crate::tracing::trace!(
                        "Sent keepalive on link <{}>",
                        HexShort(link_id.as_bytes())
                    );
                    link.record_keepalive_sent(now_ms);
                    crate::tracing::debug!(
                        target: "leviculum_core::link",
                        "LINK_KEEPALIVE_TX link={} t_ms={} keepalives_sent={}",
                        HexShort(link_id.as_bytes()),
                        now_ms,
                        link.keepalives_sent(),
                    );
                    self.route_link_packet(&link_id, &packet);
                    self.direct_link_refresh_relay(&link_id, &packet, now_ms);
                }
            }
        }
    }

    /// Check for stale links and close them if timeout expired
    pub(super) fn check_stale_links(&mut self, now_ms: u64, links: &[LinkId]) {
        // First pass: Find links that are active but should become stale
        let newly_stale = |link: &Link| link.state() == LinkState::Active && link.is_stale(now_ms);
        for link_id in self.those_of(links, newly_stale) {
            if let Some(link) = self.links.get_mut(&link_id) {
                crate::tracing::debug!(
                    "Link <{}> marked stale, no activity",
                    HexShort(link_id.as_bytes())
                );
                link.set_state(LinkState::Stale);
                self.events.push(NodeEvent::LinkStale { link_id });
            }
            // leviculum#70: a direct path gone quiet falls back now.
            self.direct_link_link_stale(&link_id);
        }

        // Second pass: Find stale links that should be closed
        let should_close =
            |link: &Link| link.state() == LinkState::Stale && link.should_close(now_ms);
        for link_id in self.those_of(links, should_close) {
            // Extract all data from link, build close packet, then drop borrow
            let close_info = if let Some(link) = self.links.get_mut(&link_id) {
                let is_initiator = link.is_initiator();
                let destination_hash = *link.destination_hash();

                // Classify the death before tearing the link down. The single
                // inactivity watchdog (last_inbound) drives both cases; the
                // keepalive counters distinguish them:
                //   keepalive_timeout = initiator sent keepalives that went
                //     unanswered (probed, silence) -> lossy-path margin (case b)
                //   stale = pure inactivity, no unanswered keepalive probe
                let sent = link.keepalives_sent();
                let acked = link.keepalives_acked();
                let reason = if is_initiator && sent > acked {
                    "keepalive_timeout"
                } else {
                    "stale"
                };
                // Same field, same rule as the handshake line above
                // (Codeberg #354), and here it is a real age: both `is_stale()`
                // and `should_close()` return false while `had_inbound` is
                // false, so a link only reaches this line after it has
                // recorded inbound traffic. `none` is therefore not expected
                // here — it is printed rather than faked if that gate is ever
                // dropped.
                let elapsed_ms = link.inbound_age_ms(now_ms);
                crate::tracing::debug!(
                    target: "leviculum_core::link",
                    "LINK_DIED link={} reason={} elapsed_since_activity_ms={} threshold_ms={} rtt_ms={} keepalives_sent={} keepalives_acked={}",
                    HexShort(link_id.as_bytes()),
                    reason,
                    MsOrNone(elapsed_ms),
                    link.stale_close_timeout_ms(),
                    link.rtt_ms(),
                    sent,
                    acked,
                );

                let close_packet = link.build_close_packet(&mut self.rng).ok();
                link.close();
                Some((is_initiator, destination_hash, close_packet))
            } else {
                None
            };
            // link borrow dropped here

            if let Some((is_initiator, destination_hash, close_packet)) = close_info {
                crate::tracing::debug!("Closing stale link <{}>", HexShort(link_id.as_bytes()));
                // Route close packet BEFORE removing link from map
                if let Some(ref pkt) = close_packet {
                    self.route_link_packet(&link_id, pkt);
                }
                self.remove_link(&link_id);
                self.emit_link_closed(
                    link_id,
                    LinkCloseReason::Stale,
                    is_initiator,
                    destination_hash,
                );
            }
        }
    }

    /// Check for channel envelope timeouts and queue retransmissions
    pub(super) fn check_channel_timeouts(&mut self, now_ms: u64, links: &[LinkId]) {
        // Collect link IDs that have channels
        let channel_link_ids = self.those_of(links, Link::has_channel);

        // +ciris (leviculum#113, form 1): the newest authenticated inbound
        // per PROVEN peer identity, over every link. Transition: a link
        // whose far end proved the same identity key as another's
        // (Link::proven_peer_key) takes that other link's authenticated
        // inbound as its own evidence of life for the #113 hold. It applies
        // only to links with a proven key, never to an unproven one; what
        // ends a hold (poll_with_inbound) ends it with this evidence too;
        // a peer silent on every link gives no evidence and is torn down as
        // before.
        //
        // Built only when it can matter (review 6 finding 6): some channel
        // message on a link with a proven peer key is due now. Not on every
        // tick under the core lock. The due a link reports uses the evidence
        // of its last poll, which only grows, so a message due by it is due
        // at least as early as by the fresh evidence: nothing is missed.
        let mut peer_latest: BTreeMap<[u8; 32], u64> = BTreeMap::new();
        let needed = channel_link_ids.iter().any(|id| {
            self.links.get(id).is_some_and(|link| {
                link.proven_peer_key().is_some()
                    && link
                        .channel()
                        .and_then(|ch| ch.next_retransmit_due_ms(link.rtt_ms()))
                        .is_some_and(|due| due <= now_ms)
            })
        });
        if needed {
            #[cfg(test)]
            {
                self.peer_evidence_scans += 1;
            }
            for link in self.links.values() {
                if let (Some(key), Some(t)) =
                    (link.proven_peer_key(), link.last_authenticated_inbound_ms())
                {
                    let slot = peer_latest.entry(key).or_insert(t);
                    *slot = (*slot).max(t);
                }
            }
        }

        for link_id in channel_link_ids {
            // Get link, extract RTT, poll channel, actions is owned Vec, releasing borrow
            let actions = match self.links.get_mut(&link_id) {
                Some(link) => {
                    let rtt_ms = link.rtt_ms();
                    // +ciris (leviculum#113): a link visibly alive (an
                    // authenticated packet since the message was sent, on
                    // this link or on another to the same proven peer, or
                    // vouched by the host: NodeCore::note_peer_evidence) is
                    // not torn down for late acks before its stale bound, nor
                    // while a deeper queue explains them.
                    let own = link.last_authenticated_inbound_ms();
                    let peer = link
                        .proven_peer_key()
                        .and_then(|key| peer_latest.get(&key).copied());
                    let authenticated = match (own, peer) {
                        (Some(a), Some(b)) => Some(a.max(b)),
                        (a, b) => a.or(b),
                    };
                    let hold_bound_ms = link.stale_time_ms();
                    match link.channel_mut() {
                        Some(ch) => {
                            ch.poll_with_inbound(now_ms, rtt_ms, authenticated, hold_bound_ms)
                        }
                        None => continue,
                    }
                }
                None => continue,
            };

            // +ciris (leviculum#122): out of tries on a direct path is the end
            // of that path. The rest of these actions go out over the relay.
            let fell_back = actions.contains(&ChannelAction::TearDownLink)
                && self.direct_link_exhausted(&link_id);

            // Process actions (re-borrow link for each)
            for action in actions {
                match action {
                    ChannelAction::TearDownLink if fell_back => {}
                    ChannelAction::Retransmit {
                        sequence,
                        data,
                        tries,
                    } => {
                        crate::tracing::debug!(
                            seq = sequence,
                            "link_mgr: queuing channel retransmit"
                        );
                        // Build retransmission packet. Stale is allowed here
                        // (leviculum#272): the retry has already been charged
                        // by `Channel::poll`, and only a transmission can
                        // provoke the inbound that recovers the link.
                        let packet = match self.links.get(&link_id) {
                            Some(link) => match link.build_retransmit_packet_with_context(
                                &data,
                                PacketContext::Channel,
                                &mut self.rng,
                            ) {
                                Ok(pkt) => Some(pkt),
                                Err(e) => {
                                    crate::tracing::warn!(
                                        "link_mgr: channel retransmit seq={} on link <{}> built nothing ({:?}, state {:?}); try {} is spent unsent",
                                        sequence,
                                        HexShort(link_id.as_bytes()),
                                        e,
                                        link.state(),
                                        tries,
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        // link borrow released here

                        if let Some(packet) = packet {
                            // Register receipt for the re-encrypted packet
                            self.receipt_tracker
                                .register_attempt(&packet, link_id, sequence, tries, now_ms);

                            self.events.push(NodeEvent::ChannelRetransmit {
                                link_id,
                                sequence,
                                tries,
                            });

                            // Route directly via transport
                            self.route_link_packet(&link_id, &packet);
                        }
                    }
                    ChannelAction::Expired { sequence } => {
                        self.events.push(NodeEvent::ChannelMessageExpired {
                            link_id,
                            sequence,
                            expiry: super::FrameExpiry::Sender,
                        });
                    }
                    ChannelAction::TearDownLink => {
                        crate::tracing::debug!("link_mgr: channel teardown — closing link");
                        let (is_initiator, destination_hash) = self
                            .links
                            .get(&link_id)
                            .map(|l| (l.is_initiator(), *l.destination_hash()))
                            .unwrap_or((false, DestinationHash::new([0; 16])));

                        // Build and route close packet BEFORE removing link
                        let close_packet = if let Some(link) = self.links.get_mut(&link_id) {
                            let pkt = link.build_close_packet(&mut self.rng).ok();
                            link.close();
                            pkt
                        } else {
                            None
                        };
                        if let Some(ref pkt) = close_packet {
                            self.route_link_packet(&link_id, pkt);
                        }

                        self.remove_link(&link_id);
                        self.emit_link_closed(
                            link_id,
                            LinkCloseReason::ChannelExhausted,
                            is_initiator,
                            destination_hash,
                        );
                    }
                }
            }
        }
    }

    /// Check for resource transfer timeouts.
    #[cfg(test)]
    pub(super) fn check_all_resources(&mut self, now_ms: u64) {
        let links: Vec<LinkId> = self.links.keys().copied().collect();
        self.check_resource_timeouts(now_ms, &links);
    }

    pub(super) fn check_resource_timeouts(&mut self, now_ms: u64, links: &[LinkId]) {
        use crate::resource::outgoing::ResourcePollResult;

        let has_resource = |l: &Link| l.has_outgoing_resource() || l.has_incoming_resource();
        for link_id in self.those_of(links, has_resource) {
            let rtt_ms = self.links.get(&link_id).map(|l| l.rtt_ms()).unwrap_or(5000);

            // Poll outgoing resource, collect result into owned enum, release borrow
            let out_result = match self.links.get_mut(&link_id) {
                Some(link) => link
                    .outgoing_resource_mut()
                    .map(|res| res.poll(now_ms, rtt_ms)),
                None => continue,
            };

            if let Some(result) = out_result {
                match result {
                    ResourcePollResult::RetransmitAdv(adv_bytes) => {
                        // Re-send advertisement. Stale is allowed (leviculum#272):
                        // the resource's retry has already been charged, and a
                        // silent no-op would spend the budget on nothing.
                        let pkt = match self.links.get(&link_id) {
                            Some(link) => match link.build_retransmit_packet_with_context(
                                &adv_bytes,
                                PacketContext::ResourceAdv,
                                &mut self.rng,
                            ) {
                                Ok(pkt) => Some(pkt),
                                Err(e) => {
                                    crate::tracing::warn!(
                                        "link_mgr: resource ADV retransmit on link <{}> built nothing ({:?}, state {:?}); the retry is spent unsent",
                                        HexShort(link_id.as_bytes()),
                                        e,
                                        link.state(),
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        if let Some(pkt) = pkt {
                            if let Some(link) = self.links.get_mut(&link_id) {
                                link.record_outbound(now_ms);
                            }
                            self.route_link_packet(&link_id, &pkt);
                        }
                    }
                    ResourcePollResult::TimedOut(error) => {
                        let resource_hash = self
                            .links
                            .get(&link_id)
                            .and_then(|l| l.outgoing_resource())
                            .map(|r| *r.resource_hash());
                        if let Some(link) = self.links.get_mut(&link_id) {
                            link.clear_outgoing_resource();
                        }
                        if let Some(resource_hash) = resource_hash {
                            // Tell the peer we gave up (L-0062), or it keeps
                            // REQing into a transfer that no longer exists.
                            // Python: Resource.cancel() (Resource.py:1086-1095)
                            // sends RESOURCE_ICL carrying the resource hash
                            // when it is the initiator; the receiver-side
                            // timeout below stays silent, as in Python.
                            let icl = if let Some(link) = self.links.get(&link_id) {
                                link.build_data_packet_with_context(
                                    &resource_hash,
                                    PacketContext::ResourceIcl,
                                    &mut self.rng,
                                )
                                .ok()
                            } else {
                                None
                            };
                            if let Some(pkt) = icl {
                                if let Some(link) = self.links.get_mut(&link_id) {
                                    link.record_outbound(now_ms);
                                }
                                self.route_link_packet(&link_id, &pkt);
                            }
                            self.events.push(NodeEvent::ResourceFailed {
                                link_id,
                                resource_hash,
                                error,
                                is_sender: true,
                            });
                        }
                    }
                    ResourcePollResult::RequestProof { proof_data } => {
                        // CacheRequest is NOT encrypted (Python Packet.py:210-212),
                        // but for one under a key of the hosts' (+ciris).
                        let cache_req = self.links.get_mut(&link_id).and_then(|link| {
                            let pkt = link.build_proof_request(&proof_data, &mut self.rng).ok()?;
                            link.record_outbound(now_ms);
                            Some(pkt)
                        });
                        if let Some(pkt) = cache_req {
                            self.route_link_packet(&link_id, &pkt);
                        }
                    }
                    ResourcePollResult::Nothing => {}
                }
            }

            // Poll every incoming resource, same pattern. The receiver's
            // timeout also needs what one frame costs the next on this
            // link's carrier: it must never expect the window it requested
            // sooner than the sender can put it on the air (Codeberg
            // #36/#374).
            let in_results: Vec<([u8; 32], ResourcePollResult)> = match self.links.get_mut(&link_id)
            {
                Some(link) => {
                    let turnaround_ms = link.frame_turnaround_ms();
                    let acquisition_ms = link.acquisition_ms();
                    link.incoming_resources_mut()
                        .iter_mut()
                        .map(|res| {
                            (
                                *res.resource_hash(),
                                res.poll(now_ms, rtt_ms, turnaround_ms, acquisition_ms),
                            )
                        })
                        .collect()
                }
                None => continue,
            };

            for (resource_hash, result) in in_results {
                match result {
                    ResourcePollResult::RetransmitAdv(req_bytes) => {
                        // Re-send last REQ. Stale is allowed (leviculum#272):
                        // same reasoning as the ADV arm above.
                        let pkt = match self.links.get(&link_id) {
                            Some(link) => match link.build_retransmit_packet_with_context(
                                &req_bytes,
                                PacketContext::ResourceReq,
                                &mut self.rng,
                            ) {
                                Ok(pkt) => Some(pkt),
                                Err(e) => {
                                    crate::tracing::warn!(
                                        "link_mgr: resource REQ retransmit on link <{}> built nothing ({:?}, state {:?}); the retry is spent unsent",
                                        HexShort(link_id.as_bytes()),
                                        e,
                                        link.state(),
                                    );
                                    None
                                }
                            },
                            None => None,
                        };
                        if let Some(pkt) = pkt {
                            if let Some(link) = self.links.get_mut(&link_id) {
                                link.record_outbound(now_ms);
                            }
                            self.route_link_packet(&link_id, &pkt);
                        }
                    }
                    ResourcePollResult::TimedOut(error) => {
                        let removed = self
                            .links
                            .get_mut(&link_id)
                            .and_then(|link| link.take_incoming_resource(&resource_hash));
                        if removed.is_some() {
                            self.events.push(NodeEvent::ResourceFailed {
                                link_id,
                                resource_hash,
                                error,
                                is_sender: false,
                            });
                        }
                    }
                    ResourcePollResult::RequestProof { .. } => {
                        // Incoming resources never produce RequestProof
                    }
                    ResourcePollResult::Nothing => {}
                }
            }
        }
    }

    /// Compute the earliest deadline across all link-layer timers
    pub(super) fn link_next_deadline(&self, now_ms: u64) -> Option<u64> {
        let links = self
            .links
            .next_due(now_ms, |link| self.link_due_ms(link, now_ms));
        // +ciris (leviculum#136)
        let again = self.direct_link_dials().next().map(|_| now_ms);
        // Data receipt timeouts
        let receipts = self.receipt_tracker.earliest_expiry();
        // Pending request timeout deadlines
        let requests = self.pending_requests.values().filter_map(|pr| {
            let started = pr.response_started_at_ms?;
            Some(started.saturating_add(pr.timeout_ms))
        });
        requests.chain(links).chain(again).chain(receipts).min()
    }

    /// The links a timer looks after (+ciris leviculum#48): those whose time
    /// has come, and every one when the last look at them all is long enough
    /// ago.
    pub(super) fn links_to_check(&mut self, now_ms: u64) -> Vec<LinkId> {
        if now_ms >= self.next_link_round_ms {
            self.next_link_round_ms = now_ms + pause_after_ms(self.links.len());
            #[cfg(test)]
            self.links
                .asked
                .set(self.links.asked.get() + self.links.len());
            return self.links.keys().copied().collect();
        }
        let mut due = self
            .links
            .due(now_ms, |link| self.link_due_ms(link, now_ms));
        // +ciris (leviculum#136): no time of theirs says so.
        for id in self.direct_link_dials() {
            if !due.contains(&id) {
                due.push(id);
            }
        }
        due
    }

    /// Those of `links` that are still there and `wanted`.
    pub(super) fn those_of(&self, links: &[LinkId], wanted: impl Fn(&Link) -> bool) -> Vec<LinkId> {
        let wanted = |id: &&LinkId| self.links.get(id).is_some_and(|link| wanted(link));
        links.iter().filter(wanted).copied().collect()
    }

    /// When `link` needs looking after next.
    fn link_due_ms(&self, link: &Link, now_ms: u64) -> Option<u64> {
        let mut earliest: Option<u64> = None;

        let mut update = |deadline_ms: u64| {
            earliest = Some(match earliest {
                Some(e) => core::cmp::min(e, deadline_ms),
                None => deadline_ms,
            });
        };

        // Pending handshake timeouts
        if let Some(started_at) = link.pending_since_ms() {
            let timeout_override = self.transport_config().link_establishment_timeout_ms;
            update(started_at.saturating_add(link.establishment_timeout_ms_with(timeout_override)));
        }

        // Active link keepalive and stale deadlines
        match link.state() {
            LinkState::Active => {
                if link.is_initiator() {
                    let base = if link.last_keepalive_ms() > 0 {
                        link.last_keepalive_ms()
                    } else {
                        link.established_at_ms().unwrap_or(now_ms)
                    };
                    update(base.saturating_add(link.keepalive_ms()));
                }
                if link.last_inbound_ms() > 0 {
                    // `is_stale` flips once the silence EXCEEDS the window.
                    update(
                        link.last_inbound_ms()
                            .saturating_add(link.stale_time_ms())
                            .saturating_add(1),
                    );
                }
            }
            LinkState::Stale => {
                // Likewise `should_close`.
                update(
                    link.last_inbound_ms()
                        .saturating_add(link.stale_close_timeout_ms())
                        .saturating_add(1),
                );
            }
            _ => {}
        }

        // Channel deadlines (749): each envelope's computed retransmit time,
        // and a short look again while a message is held for a full host,
        // which the core cannot see drain. They used to be rounded up to the
        // next whole second, so a retry due after 150 ms left after 1000 ms.
        if let Some(ch) = link.channel() {
            if let Some(due) = ch.next_retransmit_due_ms(link.rtt_ms()) {
                update(due);
            }
            if self.channel_delivery_budget.is_some() && ch.has_in_order_received() {
                update(now_ms.saturating_add(CHANNEL_HELD_DRAIN_POLL_MS));
            }
        }

        // Resource transfer deadlines
        let rtt_ms = link.rtt_ms();
        if let Some(res) = link.outgoing_resource() {
            if let Some(deadline) = res.next_deadline(rtt_ms) {
                update(deadline);
            }
        }
        for res in link.incoming_resources() {
            if let Some(deadline) =
                res.next_deadline(rtt_ms, link.frame_turnaround_ms(), link.acquisition_ms())
            {
                update(deadline);
            }
        }
        if let Some(due) = link.sign_due_ms() {
            update(due);
        }

        earliest
    }

    // Internal: Helpers
    /// Route a link packet via attached interface, with path lookup fallback.
    pub(super) fn route_link_packet(&mut self, link_id: &LinkId, data: &[u8]) {
        if let Some(link) = self.links.get(link_id) {
            if let Some(iface_idx) = link.attached_interface() {
                if let Err(e) = self.transport.send_on_interface(iface_idx, data) {
                    crate::tracing::debug!(%e, "send_on_interface failed");
                }
            } else {
                let dest_hash = *link.destination_hash();
                if let Err(e) = self
                    .transport
                    .send_to_destination(dest_hash.as_bytes(), data)
                {
                    crate::tracing::warn!(%e, "send_to_destination failed — packet lost");
                }
            }
        }
    }

    /// Emit LinkClosed event and run path recovery.
    ///
    /// INVARIANT: The link has already been removed from self.links
    /// at all call sites. This method must not access the link.
    pub(super) fn emit_link_closed(
        &mut self,
        link_id: LinkId,
        reason: LinkCloseReason,
        is_initiator: bool,
        destination_hash: DestinationHash,
    ) {
        let removed = self.note_link_closed(reason);
        // Translate a re-keyed wire id back to the caller-visible
        // original and consume the mapping — the close is the last
        // event for this link (Codeberg #66). Registries may hold
        // either id (receipts register with the resolved wire id,
        // requests with whatever the caller passed), so clean up both.
        let wire_id = link_id;
        let link_id = self.link_origin_ids.remove(&wire_id).unwrap_or(wire_id);

        // Clean up all receipt entries for this link
        self.receipt_tracker.remove_for_link(&wire_id);
        if wire_id != link_id {
            self.receipt_tracker.remove_for_link(&link_id);
        }

        // Clean up pending requests for this link (no timeout events. LinkClosed suffices)
        self.remove_pending_requests_for_link(wire_id, link_id);

        // Path recovery for locally-initiated links that never activated
        // (Python Transport.py:521-544). +ciris (leviculum#72): not for a dial
        // on a way the host chose. The path was not what failed, and the
        // request would name on every interface what one neighbour was to hear.
        if reason == LinkCloseReason::Timeout
            && is_initiator
            && !removed.way_chosen
            && !self.transport.config().enable_transport
        {
            let dest_hash = destination_hash.into_bytes();
            self.transport.expire_path(&dest_hash);
            let now = self.transport.clock().now_ms();
            let mut tag = [0u8; TRUNCATED_HASHBYTES];
            tag[..8].copy_from_slice(&now.to_be_bytes());
            tag[8..16].copy_from_slice(&dest_hash[..8]);
            if let Err(e) = self.transport.request_path(&dest_hash, None, &tag) {
                crate::tracing::debug!(%e, "path request failed (best-effort)");
            }
        }

        // +ciris (leviculum#48): the host has not heard of a request that became
        // no link, and anybody can send as many as they like.
        let own = is_initiator || reason == LinkCloseReason::Normal;
        if removed.established || own || self.tells_of_link_requests() {
            self.events.push(NodeEvent::LinkClosed {
                link_id,
                reason,
                is_initiator,
                destination_hash,
            });
        }
    }
}

#[cfg(test)]
mod receipt_tracker_tests {
    use super::*;

    fn make_link_id(b: u8) -> LinkId {
        LinkId::new([b; 16])
    }

    /// +ciris (review 6 finding 5): the keyed tracker behaves as the Vec
    /// did, and its indexes stay consistent, under a storm: 200 links × 16
    /// messages × up to 10 attempts (the cap of 8 applies), raw receipts,
    /// confirms of the original or a later attempt (the rest spent),
    /// spent proofs consumed once, expiry and link teardown.
    #[test]
    fn the_keyed_receipt_tracker_survives_a_storm_with_consistent_indexes() {
        let mut tracker = ReceiptTracker::new();
        // Real packets differ past their two header bytes (what packet_hash
        // hashes); so do these.
        let packet =
            |l: u8, seq: u16, a: u8| alloc::vec![0, 0, l, (seq >> 8) as u8, seq as u8, a, 0x55];
        let trunc = |p: &[u8]| {
            let full = packet_hash(p);
            let mut t = [0u8; TRUNCATED_HASHBYTES];
            t.copy_from_slice(&full[..TRUNCATED_HASHBYTES]);
            t
        };
        let links: Vec<LinkId> = (0..200u8).map(|i| LinkId::new([i; 16])).collect();
        for (li, link) in links.iter().enumerate() {
            for seq in 0..16u16 {
                for a in 1..=10u8 {
                    tracker.register_attempt(
                        &packet(li as u8, seq, a),
                        *link,
                        seq,
                        a,
                        1_000 + u64::from(a),
                    );
                }
            }
            let _ = tracker.register_raw(&packet(li as u8, 999, 0), *link, 50_000);
        }
        tracker.check_indexes();
        assert_eq!(tracker.len(), 200 * 16 * RECEIPT_ATTEMPTS_MAX + 200);
        // Confirm each message by its ORIGINAL (attempt 1, kept by the cap).
        for (li, _) in links.iter().enumerate() {
            for seq in 0..16u16 {
                let c = tracker
                    .confirm_delivery_attempt(&trunc(&packet(li as u8, seq, 1)))
                    .expect("the original is kept");
                assert_eq!((c.sequence, c.attempt, c.spent), (Some(seq), 1, false));
            }
        }
        tracker.check_indexes();
        assert_eq!(tracker.len(), 200, "only the raw receipts are outstanding");
        // A spent attempt's proof counts once, confirming nothing.
        let spent = trunc(&packet(0, 0, 10));
        assert!(tracker.confirm_delivery_attempt(&spent).unwrap().spent);
        assert!(
            tracker.confirm_delivery_attempt(&spent).is_none(),
            "consumed"
        );
        // Teardown of one link frees all of its entries, and only those.
        tracker.remove_for_link(&links[7]);
        assert_eq!(tracker.count_for_link(&links[7]), 0);
        // (attempts 2 and 3 went to the cap of 8; 10 is kept, spent.)
        assert!(!tracker.contains_truncated(&trunc(&packet(7, 3, 10))));
        assert!(tracker.contains_truncated(&trunc(&packet(8, 3, 10))));
        tracker.check_indexes();
        // Expiry: the channel receipts first, the raw ones at their deadline.
        assert_eq!(
            tracker.earliest_expiry(),
            Some(1_004 + DATA_RECEIPT_TIMEOUT_MS)
        );
        let gone = tracker.expire(1_010 + DATA_RECEIPT_TIMEOUT_MS);
        assert!(gone.iter().all(|e| e.sequence.is_some()));
        tracker.check_indexes();
        assert_eq!(tracker.len(), 199);
        let gone = tracker.expire(50_000);
        assert_eq!(gone.len(), 199);
        assert_eq!(tracker.len(), 0);
        assert_eq!(tracker.earliest_expiry(), None);
        tracker.check_indexes();
    }

    #[test]
    fn test_register_retransmit_keeps_every_attempt() {
        // +ciris (leviculum#113): a retransmit no longer replaces the
        // original's receipt; a proof for either attempt confirms the
        // sequence, and the confirm clears both.
        let mut tracker = ReceiptTracker::new();
        let link = make_link_id(0xAA);

        // Use data with distinct hashable parts (packet_hash strips first 2 bytes)
        let data_v1 = [0x00u8; 64];
        let data_v2 = [0xFFu8; 64];

        tracker.register(&data_v1, link, 1, 1000);
        assert_eq!(tracker.len(), 1);

        // Re-register same (link, seq) with different data
        tracker.register(&data_v2, link, 1, 2000);
        assert_eq!(tracker.len(), 2);

        let truncated = |d: &[u8]| {
            let h = packet_hash(d);
            let mut t = [0u8; TRUNCATED_HASHBYTES];
            t.copy_from_slice(&h[..TRUNCATED_HASHBYTES]);
            t
        };
        assert!(tracker.contains_truncated(&truncated(&data_v2)));
        assert!(
            tracker.contains_truncated(&truncated(&data_v1)),
            "the original stays"
        );

        // The ORIGINAL's proof confirms the sequence and clears both.
        assert_eq!(
            tracker.confirm_delivery(&truncated(&data_v1)),
            Some(Some(1))
        );
        assert_eq!(tracker.len(), 0);
    }

    #[test]
    fn test_confirm_delivery_unknown_hash_returns_none() {
        let mut tracker = ReceiptTracker::new();
        let link = make_link_id(0xBB);

        tracker.register(b"some_packet", link, 5, 1000);
        assert_eq!(tracker.len(), 1);

        let unknown = [0xFFu8; TRUNCATED_HASHBYTES];
        assert!(tracker.confirm_delivery(&unknown).is_none());
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn test_remove_for_link_only_affects_target() {
        let mut tracker = ReceiptTracker::new();
        let link_a = make_link_id(0xAA);
        let link_b = make_link_id(0xBB);

        tracker.register(b"\0\0pkt-a1", link_a, 1, 1000);
        tracker.register(b"\0\0pkt-a2", link_a, 2, 1000);
        tracker.register(b"\0\0pkt-b1", link_b, 1, 1000);
        assert_eq!(tracker.count_for_link(&link_a), 2);
        assert_eq!(tracker.count_for_link(&link_b), 1);

        tracker.remove_for_link(&link_a);
        assert_eq!(tracker.count_for_link(&link_a), 0);
        assert_eq!(tracker.count_for_link(&link_b), 1);
        assert_eq!(tracker.len(), 1);
    }

    #[test]
    fn test_expire_partial() {
        let mut tracker = ReceiptTracker::new();
        let link = make_link_id(0xCC);

        tracker.register(b"old_packet", link, 1, 1000);
        tracker.register(b"new_packet", link, 2, 1000 + DATA_RECEIPT_TIMEOUT_MS);

        // Advance time so only the first has expired
        let now = 1000 + DATA_RECEIPT_TIMEOUT_MS + 1;
        tracker.expire(now);

        assert_eq!(tracker.len(), 1);
        // The surviving entry should be the newer one (seq=2)
        let new_hash = packet_hash(b"new_packet");
        let mut new_truncated = [0u8; TRUNCATED_HASHBYTES];
        new_truncated.copy_from_slice(&new_hash[..TRUNCATED_HASHBYTES]);
        assert!(tracker.contains_truncated(&new_truncated));
    }

    #[test]
    fn test_register_then_confirm_then_register_same_seq() {
        let mut tracker = ReceiptTracker::new();
        let link = make_link_id(0xDD);

        // Register, confirm delivery, register again with same sequence
        tracker.register(b"msg_v1", link, 1, 1000);
        let hash1 = packet_hash(b"msg_v1");
        let mut trunc1 = [0u8; TRUNCATED_HASHBYTES];
        trunc1.copy_from_slice(&hash1[..TRUNCATED_HASHBYTES]);

        let seq = tracker.confirm_delivery(&trunc1);
        assert_eq!(seq, Some(Some(1)));
        assert_eq!(tracker.len(), 0);

        // Re-register same sequence (after wraparound or new message)
        tracker.register(b"msg_v2", link, 1, 2000);
        assert_eq!(tracker.len(), 1);

        let hash2 = packet_hash(b"msg_v2");
        let mut trunc2 = [0u8; TRUNCATED_HASHBYTES];
        trunc2.copy_from_slice(&hash2[..TRUNCATED_HASHBYTES]);
        assert!(tracker.contains_truncated(&trunc2));
    }
}

/// Where a link packet came in, for the drop line a refusing handler records
/// (860): the wire hash the delivering path held, which names the packet as
/// `ph=`, and the interface it arrived on.
#[derive(Clone, Copy)]
pub(super) struct LinkRx<'a> {
    raw_hash: Option<&'a [u8; 32]>,
    pub(super) interface_index: usize,
    /// +ciris: which of the link's keys it is under.
    pub(super) under: Under,
}

/// What [`NodeCore::handle_request_payload`] did with a decrypted request,
/// so the packet path can name the one outcome that is a drop of the packet
/// (860). A request Resource has no packet to name and ignores it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum RequestDispatch {
    /// Handed to the application as [`NodeEvent::RequestReceived`].
    Dispatched,
    /// No handler is registered for the path on the link's destination.
    NoHandler,
    /// Malformed, or refused by the handler's policy.
    Ignored,
}

#[cfg(test)]
mod inbound_hash_tests {
    use super::*;
    use crate::destination::{Destination, DestinationType, Direction};
    use crate::identity::Identity;
    use crate::memory_storage::MemoryStorage;
    use crate::node::NodeCoreBuilder;
    use crate::packet::{HeaderType, TransportType};
    use crate::test_utils::{MockClock, TEST_TIME_MS};
    use crate::transport::{Action, InterfaceId, TickOutput};
    use rand_core::OsRng;

    type Node = NodeCore<OsRng, MockClock, MemoryStorage>;
    const IFACE: InterfaceId = InterfaceId(0);

    fn packets(output: TickOutput) -> Vec<Vec<u8>> {
        output
            .actions
            .into_iter()
            .map(|action| match action {
                Action::SendPacket { data, .. } | Action::Broadcast { data, .. } => data,
            })
            .collect()
    }

    fn linked_pair() -> (Node, Node, LinkId) {
        let identity = Identity::generate(&mut OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut destination = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "hashes",
            &["link"],
        )
        .unwrap();
        destination.set_accepts_links(true);
        destination.set_proof_strategy(ProofStrategy::All);
        let destination_hash = *destination.hash();
        let announce = destination
            .announce(None, &mut OsRng, TEST_TIME_MS, TEST_TIME_MS / 1000)
            .unwrap();
        let mut announce_bytes = alloc::vec![0u8; announce.packed_size()];
        announce.pack(&mut announce_bytes).unwrap();

        let mut sender = NodeCoreBuilder::new().build(
            OsRng,
            MockClock::new(TEST_TIME_MS),
            MemoryStorage::with_defaults(),
        );
        let mut receiver = NodeCoreBuilder::new().build(
            OsRng,
            MockClock::new(TEST_TIME_MS),
            MemoryStorage::with_defaults(),
        );
        sender.set_interface_hw_mtu(IFACE.0, 16_384);
        receiver.set_interface_hw_mtu(IFACE.0, 16_384);
        receiver.register_destination(destination);
        receiver.register_request_handler(
            destination_hash,
            "/hash",
            super::super::request::RequestPolicy::AllowAll,
        );
        let _ = sender.handle_packet(IFACE, &announce_bytes);
        let (link_id, _, output) = sender.connect(destination_hash, &signing_key).unwrap();
        let mut to_receiver = packets(output);
        for _ in 0..8 {
            if to_receiver.is_empty() {
                break;
            }
            let mut back = Vec::new();
            for raw in to_receiver {
                back.extend(packets(receiver.handle_packet(IFACE, &raw)));
            }
            to_receiver = Vec::new();
            for raw in back {
                to_receiver.extend(packets(sender.handle_packet(IFACE, &raw)));
            }
        }
        assert!(to_receiver.is_empty());
        assert!(sender.link(&link_id).unwrap().is_active());
        assert!(receiver.link(&link_id).unwrap().is_active());
        assert_eq!(sender.link(&link_id).unwrap().negotiated_mtu(), 16_384);
        assert_eq!(receiver.link(&link_id).unwrap().negotiated_mtu(), 16_384);
        (sender, receiver, link_id)
    }

    fn as_header(raw: &[u8], header_type: HeaderType) -> Packet {
        let mut packet = Packet::unpack(raw).unwrap();
        packet.flags.header_type = header_type;
        packet.flags.transport_type = TransportType::Transport;
        packet.hops = 9;
        packet.transport_id = (header_type == HeaderType::Type2).then_some([0xA7; 16]);
        packet
    }

    fn assert_proof(sender: &Node, link_id: &LinkId, output: &TickOutput, hash: &[u8; 32]) {
        assert!(
            output.actions.iter().any(|action| {
                let (Action::SendPacket { data, .. } | Action::Broadcast { data, .. }) = action;
                let proof = Packet::unpack(data).unwrap();
                proof.flags.packet_type == PacketType::Proof
                    && sender
                        .link(link_id)
                        .unwrap()
                        .validate_data_proof(proof.data.as_slice(), hash)
            }),
            "receiver did not produce a valid proof for the selected hash"
        );
    }

    #[test]
    fn original_hash_or_canonical_parts_feed_plain_and_buffered_channel_proofs() {
        for supplied in [false, true] {
            for header_type in [HeaderType::Type1, HeaderType::Type2] {
                let (sender, mut receiver, link_id) = linked_pair();
                let raw = sender
                    .link(&link_id)
                    .unwrap()
                    .build_data_packet(b"plain payload", &mut OsRng)
                    .unwrap();
                let packet = as_header(&raw, header_type);
                // A distinct supplied value makes ignoring the original hash observable.
                let hash = if supplied {
                    [0xB2; 32]
                } else {
                    packet_hash(&raw)
                };
                receiver.process_link_packet(
                    &packet,
                    supplied.then_some(&hash),
                    TEST_TIME_MS,
                    IFACE.0,
                );
                let output = receiver.process_events_and_actions();
                assert!(output.events.iter().any(|event| matches!(event,
                    NodeEvent::LinkDataReceived { data, .. } if data == b"plain payload"
                )));
                assert_proof(&sender, &link_id, &output, &hash);

                receiver
                    .link_mut(&link_id)
                    .unwrap()
                    .set_proof_strategy(ProofStrategy::App);
                receiver.process_link_packet(
                    &packet,
                    supplied.then_some(&hash),
                    TEST_TIME_MS,
                    IFACE.0,
                );
                let output = receiver.process_events_and_actions();
                assert!(output.events.iter().any(|event| matches!(event,
                    NodeEvent::LinkProofRequested { packet_hash, .. } if *packet_hash == hash
                )));
                let output = receiver.send_data_proof(&link_id, &hash).unwrap();
                assert_proof(&sender, &link_id, &output, &hash);

                receiver.channel_delivery_budget = Some(1);
                let later = crate::link::channel::Envelope::new(1, 1, b"buffered payload".to_vec());
                let raw = sender
                    .link(&link_id)
                    .unwrap()
                    .build_data_packet_with_context(
                        &later.pack(),
                        PacketContext::Channel,
                        &mut OsRng,
                    )
                    .unwrap();
                let packet = as_header(&raw, header_type);
                let hash = if supplied {
                    [0xC3; 32]
                } else {
                    packet_hash(&raw)
                };
                receiver.process_link_packet(
                    &packet,
                    supplied.then_some(&hash),
                    TEST_TIME_MS,
                    IFACE.0,
                );
                let output = receiver.process_events_and_actions();
                assert!(!output
                    .events
                    .iter()
                    .any(|event| matches!(event, NodeEvent::MessageReceived { .. })));
                assert_proof(&sender, &link_id, &output, &hash);

                let first = crate::link::channel::Envelope::new(1, 0, b"gap payload".to_vec());
                let raw = sender
                    .link(&link_id)
                    .unwrap()
                    .build_data_packet_with_context(
                        &first.pack(),
                        PacketContext::Channel,
                        &mut OsRng,
                    )
                    .unwrap();
                let packet = as_header(&raw, header_type);
                receiver.process_link_packet(&packet, None, TEST_TIME_MS, IFACE.0);
                let output = receiver.process_events_and_actions();
                assert!(output.events.iter().any(|event| matches!(event,
                    NodeEvent::MessageReceived { data, sequence: 0, .. } if data == b"gap payload"
                )));
                let buffered = receiver
                    .link_mut(&link_id)
                    .unwrap()
                    .channel_mut()
                    .unwrap()
                    .drain_received();
                assert_eq!(buffered, alloc::vec![(later, hash)],
                    "Channel::receive must retain the selected original hash with its buffered message");
            }
        }
    }
    #[test]
    fn original_hash_or_canonical_parts_feed_packet_request_ids() {
        for supplied in [false, true] {
            for header_type in [HeaderType::Type1, HeaderType::Type2] {
                let (mut sender, mut receiver, link_id) = linked_pair();
                let mut data = Vec::new();
                crate::msgpack::write_bin(&mut data, b"request payload");
                let (sent_id, output) = sender
                    .send_request(&link_id, "/hash", Some(&data), None)
                    .unwrap();
                let raw = packets(output).pop().expect("request packet");
                let packet = as_header(&raw, header_type);
                let hash = if supplied {
                    [0xD4; 32]
                } else {
                    packet_hash(&raw)
                };
                let expected_id: [u8; 16] = hash[..16].try_into().unwrap();
                if supplied {
                    assert_ne!(expected_id, sent_id);
                } else {
                    assert_eq!(expected_id, sent_id);
                }
                receiver.process_link_packet(
                    &packet,
                    supplied.then_some(&hash),
                    TEST_TIME_MS,
                    IFACE.0,
                );
                let output = receiver.process_events_and_actions();
                assert!(output.events.iter().any(|event| matches!(event,
                    NodeEvent::RequestReceived { request_id, data: received, .. }
                        if *request_id == expected_id && *received == data
                )));
            }
        }
    }
}
