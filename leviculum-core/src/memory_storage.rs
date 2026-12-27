//! In-memory Storage implementation backed by bounded maps with configurable caps.
//!
//! `MemoryStorage` is the production Storage implementation for embedded targets
//! and the default test storage for core tests. It is NOT `#[cfg(test)]`, it is
//! always available.
//!
//! # Every table has a ceiling (Codeberg #421)
//!
//! Until #421 the caps this module advertised were three: the packet dedup
//! generations, the known identities and the path-request tag ring. Every
//! other table was bounded by expiry alone, which means its real ceiling was
//! arrival rate times expiry window — a number the neighbours choose, not the
//! operator. A field node held 73 901 reverse entries in one 8 minute window;
//! doubling its traffic doubled the table.
//!
//! Now every collection is held to a [`TableCaps`] entry, and a full table
//! evicts rather than refuses: the new entry always lands. A node that stops
//! learning because a table filled would be a worse failure than forgetting
//! something the protocol re-derives from a timeout or a path request.

extern crate alloc;

use alloc::collections::BTreeSet;
use alloc::collections::VecDeque;
use alloc::string::String;
use alloc::vec;
use alloc::vec::Vec;
use core::cell::Cell;

use crate::bounded_map::{BoundedMap, LruMap};
use crate::constants::{
    HASHLIST_MAXSIZE, KNOWN_DEST_USED_LINGER_MS, MAX_PATH_REQUEST_TAGS, MAX_RATE_TIMESTAMPS,
    RATCHET_SIZE, RECEIPT_RETENTION_MS, TRUNCATED_HASHBYTES,
};
use crate::due::{pause_after_ms, Due};
use crate::identity::Identity;
use crate::storage_census::CollectionCount;
use crate::storage_types::{
    AnnounceEntry, AnnounceRateEntry, LinkEntry, PacketReceipt, PathEntry, PathState,
    ReceiptStatus, ReverseEntry,
};
use crate::traits::Storage;

/// Default identity capacity for desktop/Linux.
/// 50k identities at about 550 bytes = 27 MB max.
const DEFAULT_IDENTITY_CAP: usize = 50_000;

/// Compact packet hash capacity for constrained devices.
const COMPACT_PACKET_HASH_CAP: usize = 10_000;

/// Compact identity capacity for constrained devices.
const COMPACT_IDENTITY_CAP: usize = 1_000;

/// Per-table ceilings (Codeberg #421).
///
/// Nine numbers cover twenty collections: tables keyed by the same population
/// share a knob, because two different ceilings on one population means the
/// tighter one silently truncates the other and no operator can see which.
///
/// # How the defaults were derived
///
/// Every figure below is `entries × measured bytes` (+ciris leviculum#124): what
/// the allocator handed a table at its desktop ceiling on a 64-bit host, once
/// it had been turned over a few times, divided by its entries. That is the
/// key, the value, any heap the value owns, and the 14 to 31 bytes a
/// [`BoundedMap`] takes for its order and its index.
/// `tests/storage_table_memory.rs` measures them again on every run. They are
/// checkable, not chosen for looking round.
///
/// | table | bytes/entry | desktop | compact |
/// |---|---|---|---|
/// | `path_table` | 154 (4-blob window) | 32 768 → 5.0 MB | 8 192 → 1.3 MB |
/// | `path_states` | 35 | 32 768 → 1.1 MB | 8 192 → 0.3 MB |
/// | `path_requests` | 42 | 32 768 → 1.4 MB | 8 192 → 0.3 MB |
/// | `path_request_tags` | 50 | 32 000 → 1.6 MB | 32 000 → 1.6 MB |
/// | `discovery_path_requests` | 50 | 32 768 → 1.6 MB | 8 192 → 0.4 MB |
/// | `reverse_table` | 77 | 200 000 → 15.4 MB | 16 384 → 1.3 MB |
/// | `link_table` | 154 | 8 192 → 1.3 MB | 1 024 → 0.2 MB |
/// | `half_open_links` | 154 | 1 024 → 0.2 MB | 128 → 0.0 MB |
/// | `announce_table` | 314 (200 B packet) | 16 384 → 5.1 MB | 2 048 → 0.6 MB |
/// | `announce_cache` | 261 (200 B packet) | 50 000 → 13.1 MB | 4 096 → 1.1 MB |
/// | `announce_rate_table` | 93 (no announce times) | 50 000 → 4.7 MB | 4 096 → 0.4 MB |
/// | `known_ratchets` | 77 | 50 000 → 3.9 MB | 4 096 → 0.3 MB |
/// | `known_dest_use` | 53 | 50 000 → 2.7 MB | 4 096 → 0.2 MB |
/// | `local_client_dest_map` | 42 | 4 096 → 0.2 MB | 1 024 → 0.1 MB |
/// | `local_client_known_dests` | 42 | 4 096 → 0.2 MB | 1 024 → 0.1 MB |
/// | `dest_ratchet_keys` | 122 (64 B of keys) | 4 096 → 0.5 MB | 1 024 → 0.1 MB |
/// | `receipts` | 122 | 1 024 → 0.1 MB | 1 024 → 0.1 MB |
/// | `known_identities` | 549 | 50 000 → 27.5 MB | 1 000 → 0.5 MB |
/// | packet dedup (both generations) | 96, modelled | 1 000 000 → 96 MB | 10 000 → 1.0 MB |
///
/// Desktop totals about 180 MB, of which 96 MB is the dedup cap that already
/// existed. Compact totals about 10 MB, which is what makes it fit a Raspberry
/// Pi Zero 2W: 512 MB shared with the GPU, no swap.
/// A path table whose blob windows are all full (64 blobs, the Python
/// `MAX_RANDOM_BLOBS`) adds 20 MB desktop / 5 MB compact on top; that is the
/// worst case, not the working set.
///
/// # Where the entry counts come from
///
/// * `reverse_table` 200 000 is 2.7× the 73 901 entries #421 measured on a
///   node forwarding ~154 packets per second through an 8 minute expiry
///   window. Reaching it takes sustained traffic at more than twice the
///   busiest node we have ever run.
/// * `path_table` 32 768 is 1.5× the 22 362 paths the largest public-mesh
///   node we run has held. Its expiry is seven days, so on any node up for
///   less than a week the size ceiling is the only one there is.
/// * `link_table` 8 192 is 9× the 892 links the same measurement saw.
///   `half_open_links` is an eighth of it: a request waits for its proof for a
///   minute or so, a link lives for as long as it is used.
/// * the destination-keyed tables take `known_identities`' existing 50 000,
///   because they are keyed by the same set of remote destinations.
/// * `receipts` 1 024 is Python's `Transport.MAX_RECEIPTS` (Transport.py:95),
///   the one cap the reference has and we did not.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct TableCaps {
    /// Packet dedup hashes across both generations; a generation rotates at
    /// half this.
    pub packet_hash_cap: usize,
    /// `known_identities`.
    pub identity_cap: usize,
    /// `path_table`, `path_states`, `path_requests`,
    /// `discovery_path_requests` — all keyed by a destination we have or want
    /// a route to.
    pub path_cap: usize,
    /// `reverse_table`.
    pub reverse_cap: usize,
    /// `link_table`, and `half_open_links` an eighth of it.
    pub link_cap: usize,
    /// `announce_table`, the pending-rebroadcast queue.
    pub announce_cap: usize,
    /// `announce_cache`, `announce_rate_table`, `known_ratchets`,
    /// `known_dest_use` — all keyed by a remote destination we have heard
    /// announce.
    pub destination_cap: usize,
    /// `local_client_dest_map`, `local_client_known_dests`,
    /// `dest_ratchet_keys` — all driven by locally attached clients.
    pub local_dest_cap: usize,
    /// `receipts`.
    pub receipt_cap: usize,
}

impl TableCaps {
    /// Desktop/server profile. See the type documentation for the arithmetic.
    pub const fn desktop() -> Self {
        Self {
            packet_hash_cap: HASHLIST_MAXSIZE,
            identity_cap: DEFAULT_IDENTITY_CAP,
            path_cap: 32_768,
            reverse_cap: 200_000,
            link_cap: 8_192,
            announce_cap: 16_384,
            destination_cap: DEFAULT_IDENTITY_CAP,
            local_dest_cap: 4_096,
            receipt_cap: MAX_RECEIPTS,
        }
    }

    /// Constrained profile, sized to leave a Raspberry Pi Zero 2W usable.
    pub const fn compact() -> Self {
        Self {
            packet_hash_cap: COMPACT_PACKET_HASH_CAP,
            identity_cap: COMPACT_IDENTITY_CAP,
            path_cap: 8_192,
            reverse_cap: 16_384,
            link_cap: 1_024,
            announce_cap: 2_048,
            destination_cap: 4_096,
            local_dest_cap: 1_024,
            receipt_cap: MAX_RECEIPTS,
        }
    }
}

impl TableCaps {
    /// A local client of a shared instance (order 1585): a node that
    /// forwards nothing and learns the network through the instance beside
    /// it, as loquax's mailbox, its hosted groups and lnpnd are on a host
    /// that runs lnsd.
    ///
    /// Such a node needs the identities of the peers it talks to and a
    /// path to each, not a copy of the instance's tables: on miauhaus three
    /// processes on one 2 GB host each held 50 000 identities and 80 000
    /// destinations, and a mailbox with three hosted groups holds four
    /// client nodes. A peer evicted here is asked for again, and the
    /// instance answers the path request from its own announce cache
    /// (`Transport.py:1910-1930` in the reference, the client forward in
    /// `transport.rs`), which brings the key back.
    ///
    /// | table | entries | bytes |
    /// |---|---|---|
    /// | `known_identities` | 2 048 | 1.1 MB |
    /// | destination-keyed (4 tables) | 2 048 | 1.0 MB |
    /// | path-keyed (4 tables) | 1 024 | 0.3 MB |
    /// | `announce_table` | 256 | 0.1 MB |
    /// | `reverse_table` | 1 024 | 0.1 MB |
    /// | `link_table` | 1 024 | 0.2 MB |
    /// | packet dedup | 10 000 | 1.0 MB |
    /// | path request tags | 32 000 | 1.6 MB |
    ///
    /// About 5 MB at the ceiling, where the desktop profile allows 180 MB.
    pub const fn local_client() -> Self {
        Self {
            packet_hash_cap: COMPACT_PACKET_HASH_CAP,
            identity_cap: 2_048,
            path_cap: 1_024,
            reverse_cap: 1_024,
            link_cap: 1_024,
            announce_cap: 256,
            destination_cap: 2_048,
            local_dest_cap: 256,
            receipt_cap: MAX_RECEIPTS,
        }
    }

    /// Each ceiling the smaller of the two: what a local client keeps when
    /// the config it read asks for less than [`Self::local_client`].
    pub const fn at_most(self, other: Self) -> Self {
        const fn min(a: usize, b: usize) -> usize {
            if a < b {
                a
            } else {
                b
            }
        }
        Self {
            packet_hash_cap: min(self.packet_hash_cap, other.packet_hash_cap),
            identity_cap: min(self.identity_cap, other.identity_cap),
            path_cap: min(self.path_cap, other.path_cap),
            reverse_cap: min(self.reverse_cap, other.reverse_cap),
            link_cap: min(self.link_cap, other.link_cap),
            announce_cap: min(self.announce_cap, other.announce_cap),
            destination_cap: min(self.destination_cap, other.destination_cap),
            local_dest_cap: min(self.local_dest_cap, other.local_dest_cap),
            receipt_cap: min(self.receipt_cap, other.receipt_cap),
        }
    }
}

impl Default for TableCaps {
    fn default() -> Self {
        Self::desktop()
    }
}

/// Receipts kept at once, Python's `Transport.MAX_RECEIPTS`
/// (`reference/Reticulum/RNS/Transport.py:95`).
///
/// Not profile-dependent: it is a reference number, it is the same on both
/// sides of the mesh, and 1 024 outstanding receipts is already far more than
/// any node we run has in flight. We had only the 30 second
/// [`RECEIPT_RETENTION_MS`] window, which under load is no bound at all.
pub const MAX_RECEIPTS: usize = 1_024;

/// Bytes a [`BoundedMap`] stores per live entry beside its key and value: the
/// slots of the entry's two neighbours in the order, and its own slot in the
/// index (+ciris leviculum#124).
///
/// The diagnostic dump adds this to the raw figure of every bounded row. A row
/// that priced only the entry would under-report, and this dump is read to
/// attribute a resident set — a row that under-reports is worse than no row,
/// because it is believed.
const HASH_ORDER_BYTES: usize = 3 * core::mem::size_of::<u32>();

/// What a table holds from the allocator: its own memory, spare room included,
/// and what its entries own beside it, which is the part of the row's `raw`
/// above their plain size.
fn held_bytes<K, V>(table: &BoundedMap<K, V>, raw: u64) -> u64 {
    let entry = HASH_ORDER_BYTES + core::mem::size_of::<K>() + core::mem::size_of::<V>();
    table.heap_bytes() as u64 + raw.saturating_sub((table.len() * entry) as u64)
}

/// One announce-rate row: the rate state the transport reads and writes,
/// plus the last [`MAX_RATE_TIMESTAMPS`] announce times (oldest first) that
/// only the `rate_table` RPC reads.
#[derive(Debug, Clone)]
struct RateSlot {
    entry: AnnounceRateEntry,
    timestamps: VecDeque<u64>,
}

/// The last moment a receipt stays: up to its timeout while it waits for a
/// proof, and [`RECEIPT_RETENTION_MS`] longer once its outcome is known.
fn receipt_stays_until(receipt: &PacketReceipt) -> u64 {
    let known = receipt.status != ReceiptStatus::Sent;
    let more = if known { RECEIPT_RETENTION_MS } else { 0 };
    let stays = receipt.timeout_ms.saturating_add(more);
    receipt.sent_at_ms.saturating_add(stays)
}

/// The rows of a listing by key, whatever order the table holds them in. The
/// order shows: in an RPC table, in the events a sweep raises, and in which of
/// several announces or path requests goes out first.
fn by_key<K: Ord + Copy, V>(rows: impl IntoIterator<Item = (K, V)>) -> Vec<(K, V)> {
    let mut rows: Vec<(K, V)> = rows.into_iter().collect();
    rows.sort_unstable_by_key(|(key, _)| *key);
    rows
}

/// [`by_key`] for a listing of keys alone.
fn sorted<'a, K: Ord + Copy + 'a>(keys: impl Iterator<Item = &'a K>) -> Vec<K> {
    let mut keys: Vec<K> = keys.copied().collect();
    keys.sort_unstable();
    keys
}

/// The places for links whose proof has not passed, beside `link_cap` for
/// those whose proof has. An eighth is more than the busiest node measured has
/// links in all; sixteen is for one with hardly any room.
fn half_open_cap(link_cap: usize) -> usize {
    (link_cap / 8).max(16)
}

/// Take in a link's entry. In a full table the interface that asked for the
/// most links makes the room.
fn admit_link(
    table: &mut LruMap<[u8; TRUNCATED_HASHBYTES], LinkEntry>,
    link_id: [u8; TRUNCATED_HASHBYTES],
    entry: LinkEntry,
) {
    if table.len() == table.capacity() && !table.contains_key(&link_id) {
        let asked_on = |e: &LinkEntry| e.received_interface_index;
        let mut sides: Vec<usize> = table.iter().map(|(_, e)| asked_on(e)).collect();
        sides.sort_unstable();
        let most = sides.chunk_by(|a, b| a == b).max_by_key(|side| side.len());
        if let Some(&[side, ..]) = most {
            table.evict_lru_where(|_, e| asked_on(e) == side);
        }
    }
    table.insert(link_id, entry);
}

/// Departed interfaces whose reverse entries may wait for the next cull
/// before one walk removes them all. A hub losing more clients than this
/// between two polls culls early, still one walk for this many departures
/// rather than one each (#715).
pub const DEPARTED_REVERSE_IFACES_CAP: usize = 256;

/// In-memory storage with configurable per-collection capacity limits.
///
/// Uses [`BoundedMap`]s, and sets for the packet dedup. Not persistent, all data is
/// lost when the process exits. For persistent storage, use `FileStorage`
/// in `leviculum-std`.
pub struct MemoryStorage {
    /// Ceilings every collection below is held to.
    caps: TableCaps,

    // Packet dedup
    /// Current generation of packet hashes
    packet_cache: BTreeSet<[u8; 32]>,
    /// Previous generation (rotated out when current exceeds half cap)
    packet_cache_prev: BTreeSet<[u8; 32]>,

    // Path table
    /// Routes to destinations.
    ///
    /// **Eviction: oldest first, refreshed on re-announce.** Dropping an
    /// entry costs one path request — recoverable, but not free, so the cap
    /// is set above the largest mesh we have measured. Plain FIFO would be
    /// wrong here on its own, because a stable path installed on day one
    /// would be evicted ahead of a churning one installed a minute ago;
    /// refresh-on-re-insert fixes that, since every announce for a live
    /// destination re-inserts its path and moves it to the back. The seven
    /// day expiry never fires on a node up for less than a week, so this
    /// ceiling is usually the only one acting.
    path_table: BoundedMap<[u8; TRUNCATED_HASHBYTES], PathEntry>,
    /// Up to when no path runs out.
    path_due: Due,
    /// Per-path quality state.
    ///
    /// **Eviction: oldest first.** Bounded by `path_cap` because
    /// `clean_stale_path_metadata` already holds it to the path table's key
    /// set; a dropped entry falls back to `PathState::Unknown`, which is the
    /// state a path starts in.
    path_states: BoundedMap<[u8; TRUNCATED_HASHBYTES], PathState>,

    // Reverse table
    /// Where a reply to a forwarded packet has to leave by.
    ///
    /// **Eviction: oldest first.** Dropping an entry loses one reply, so the
    /// cap has to be large enough that ordinary forwarding never reaches it
    /// — 200 000 against a measured 73 901 (#421). Oldest-first is right
    /// despite that cost: the 8 minute expiry already declares old entries
    /// worthless, so the oldest live entry is the one closest to being
    /// dropped anyway. Entries are keyed per packet hash and never
    /// re-inserted, so FIFO here is plain arrival order.
    reverse_table: BoundedMap<[u8; TRUNCATED_HASHBYTES], ReverseEntry>,
    /// Interfaces that went down since the last reverse table cull.
    ///
    /// Their entries are dead from the moment the index lands here (every
    /// read filters them) and leave the table in the next
    /// [`Storage::expire_reverses`], in one walk for all of them. A walk per
    /// departure was the cost on a hub: this table holds one entry per
    /// forwarded packet, about 195 000 after twenty seconds at 128
    /// connections, and each departure held the event loop and the core lock
    /// for up to 1.4 ms, so 128 clients closing together waited 128 walks
    /// for their sockets to be released (#715). The reference culls the same
    /// way, on its table-cull timer (Transport.py:672-679).
    ///
    /// Held to [`DEPARTED_REVERSE_IFACES_CAP`]: reaching it culls at once.
    departed_reverse_ifaces: BTreeSet<usize>,
    /// Full walks of `reverse_table`, counted so a test can pin how often an
    /// operation pays one (#715).
    #[cfg(test)]
    pub(crate) reverse_sweeps: usize,
    /// Entries looked at to see what has run out, counted so a test can pin
    /// what a packet and a timer cost (+ciris leviculum#48).
    #[cfg(test)]
    pub(crate) looked_at: Cell<usize>,

    // Link table
    /// Links routed through this node whose proof has passed.
    ///
    /// **Eviction: of the interface that asked for the most, the one unused
    /// for longest** (+ciris leviculum#48). Dropping an entry breaks its link,
    /// so whoever fills the table pays for it, with the link that is most
    /// likely over. The same order says which entry runs out first. Pinned by
    /// `whoever_asks_for_the_most_links_makes_the_room`.
    link_table: LruMap<[u8; TRUNCATED_HASHBYTES], LinkEntry>,
    /// Links asked for whose proof has not passed yet (+ciris leviculum#48).
    ///
    /// A request takes one small packet from anyone, and nobody has to answer
    /// it. In one table with the others, 8 192 of them left 63 live links of
    /// any number. Here they have an eighth of its places and cost no live
    /// link one.
    ///
    /// **Eviction: the oldest of the interface that asked for the most**, so
    /// that a flood pushes out its own.
    half_open_links: LruMap<[u8; TRUNCATED_HASHBYTES], LinkEntry>,
    /// Up to when none of those runs out.
    half_open_due: Due,

    // Announce table
    /// Announces queued for rebroadcast.
    ///
    /// **Eviction: oldest first.** A dropped entry is a rebroadcast that
    /// does not happen; the announcing destination re-announces on its own
    /// cadence, and the neighbours that would have received it hear the
    /// original from somewhere else or on the next announce. This is a work
    /// queue, so oldest-first also drops the entry most likely to have
    /// missed its retransmit window already.
    announce_table: BoundedMap<[u8; TRUNCATED_HASHBYTES], AnnounceEntry>,
    /// Up to when none of them has to go out.
    announce_due: Cell<Due>,
    /// Raw announce bytes, re-sent to answer a path request.
    ///
    /// **Eviction: oldest unretained first, then oldest.** Not plain FIFO: a
    /// retained entry (Codeberg #84, Python's `known_destinations[dest][4] ==
    /// -1`) is one an application pinned, and `clean_announce_cache` already
    /// refuses to reap it, so a size overflow must not do by the back door
    /// what the time sweep refuses to do. Refresh-on-re-insert makes the
    /// unretained order least-recently-announced rather than oldest-ever.
    /// Pinned by `announce_cache_evicts_unretained_entries_first`.
    announce_cache: BoundedMap<[u8; TRUNCATED_HASHBYTES], Vec<u8>>,
    /// Per-destination announce rate state.
    ///
    /// **Eviction: oldest first.** Dropping an entry forgets that a
    /// destination has been announcing too fast, which costs at most one
    /// extra rebroadcast before the state rebuilds; the entry is re-inserted
    /// on its next announce anyway. The announce times ride in the same slot,
    /// so they are evicted and swept with the entry they describe.
    announce_rate_table: BoundedMap<[u8; TRUNCATED_HASHBYTES], RateSlot>,

    // Receipts
    /// Sent packets awaiting proof.
    ///
    /// **Eviction: terminal receipts first, then oldest — and the dropped
    /// one still gets its timeout.** Not plain FIFO: a `Delivered`/`Failed`
    /// receipt is only being kept for the [`RECEIPT_RETENTION_MS`] grace
    /// window and its outcome already reached the application, so it is free
    /// to drop, while a `Sent` receipt still owes its sender an answer.
    /// When every candidate is still pending the oldest goes, and it is
    /// parked in `culled_receipts` so the next `expire_receipts` reports it
    /// as a timeout — which is exactly what Python does on the same overflow
    /// (`Transport.py:558-561` sets `timeout = -1` and calls
    /// `check_timeout()`). Pinned by
    /// `receipts_evict_terminal_first_and_cull_pending_with_a_timeout`.
    receipts: BoundedMap<[u8; TRUNCATED_HASHBYTES], PacketReceipt>,
    /// Up to when none of them runs out.
    receipt_due: Due,
    /// Pending receipts dropped by a size overflow, waiting to be reported as
    /// timeouts by the next `expire_receipts`. Bounded by `receipt_cap`: a
    /// caller that never sweeps must not grow this instead of the table.
    culled_receipts: VecDeque<PacketReceipt>,

    // Path requests
    /// When we last asked for a path to a destination.
    ///
    /// **Eviction: oldest first.** Dropping an entry lifts the rate limit on
    /// one destination's path requests — one extra request on the air, which
    /// is what the table exists to avoid but not a correctness problem.
    path_requests: BoundedMap<[u8; TRUNCATED_HASHBYTES], u64>,
    /// Tags of the path requests seen, to answer each once.
    ///
    /// **Eviction: oldest first**, and a tag seen again keeps its place.
    path_request_tags: BoundedMap<[u8; 32], ()>,

    // Known identities
    /// Public keys of destinations we have heard announce.
    ///
    /// **Eviction: oldest first, refreshed on re-announce.** This table was
    /// already capped, but it evicted "the first key", i.e. the numerically
    /// smallest destination hash — deterministic, unrelated to age, and it
    /// meant a destination whose hash starts with 0x00 could never stay
    /// known. FIFO with refresh drops the least recently re-announced
    /// instead. A dropped identity is re-learned from the next announce.
    known_identities: BoundedMap<[u8; TRUNCATED_HASHBYTES], Identity>,

    // Known ratchets (sender-side cache)
    /// **Eviction: oldest first, refreshed on re-announce.** A dropped
    /// ratchet means the next packet to that destination goes out under the
    /// long-term key, which is a privacy loss, not a delivery failure, and
    /// the next announce restores it.
    known_ratchets: BoundedMap<[u8; TRUNCATED_HASHBYTES], ([u8; RATCHET_SIZE], u64)>,

    // Local client destinations (per-interface tracking)
    /// Destinations each locally attached client has registered, keyed by
    /// `(interface index, destination hash)` so the pair carries one FIFO
    /// position — the previous map-of-sets had no order to evict by at all.
    ///
    /// **Eviction: oldest first.** Dropping an entry means a local client's
    /// destination stops being recognised as local until it re-registers.
    /// The cap exists so a looping local client cannot grow the daemon
    /// without bound; at 4 096 it is far above any real client's
    /// registration count.
    local_client_dest_map: BoundedMap<(usize, [u8; TRUNCATED_HASHBYTES]), ()>,

    // Local client known destinations (persist across disconnects)
    /// **Eviction: oldest first.** Same population and same argument as
    /// `local_client_dest_map`; an entry dropped early is re-added the next
    /// time the client is seen.
    local_client_known_dests: BoundedMap<[u8; TRUNCATED_HASHBYTES], u64>,

    // Discovery path requests
    /// Pending discovery path requests: dest_hash → (requesting_interface, timeout_ms)
    /// Removal: expire_discovery_path_requests() or remove_discovery_path_request()
    ///
    /// **Eviction: oldest first, and no refresh** — the table's own rule is
    /// that the first request wins (Python `Transport.py:2793-2794`), so a
    /// repeat request must not move the entry or change its interface.
    /// Remote peers drive this one, which is why it gets a ceiling at all.
    discovery_path_requests: BoundedMap<[u8; TRUNCATED_HASHBYTES], (usize, u64)>,

    // Sender-side ratchet keys (destination private keys)
    /// **Eviction: oldest first.** These are our own destinations' ratchet
    /// private keys, so the population is bounded by how many destinations
    /// this node creates; the cap is a backstop against a client that
    /// creates them in a loop.
    dest_ratchet_keys: BoundedMap<[u8; TRUNCATED_HASHBYTES], Vec<u8>>,

    // Known-destination cache lifecycle (Codeberg #84).
    // Mirrors Python's known_destinations[dest][4] use-state field: an entry is
    // either recency-touched (`Used`, Python >0) or pinned (`Retained`, Python
    // -1). Absence means "never used" (Python 0). Keyed by destination hash; the
    // authoritative "known" set is announce_cache. Retained entries survive
    // clean_announce_cache even without a path.
    //
    // **Eviction: oldest unretained first, then oldest** — the same argument
    // as `announce_cache`, whose lifecycle this table describes: evicting a
    // `Retained` marker would silently unpin a destination the application
    // asked to keep.
    known_dest_use: BoundedMap<[u8; TRUNCATED_HASHBYTES], KnownDestUse>,

    /// Identities the `known_identities` cap has pushed out since start
    /// (leviculum#49). A fleet that runs at its cap should be legible, not
    /// silently forgetting: this only ever grows, and a persistent store
    /// reports it beside the entries it prunes from disk.
    identity_evictions: u64,
}

/// Cache-lifecycle state for a known destination, mirroring the fifth field of
/// Python's `Identity.known_destinations` entry (Codeberg #84).
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum KnownDestUse {
    /// Recency touch: last-used monotonic timestamp in ms (Python `time.time()`, >0).
    Used(u64),
    /// Pinned against eviction (Python sentinel -1).
    Retained,
}

impl MemoryStorage {
    /// Create MemoryStorage with generous defaults (suitable for Linux/desktop)
    pub fn with_defaults() -> Self {
        Self::with_caps(TableCaps::desktop())
    }

    /// Create MemoryStorage with small caps (suitable for constrained devices)
    pub fn compact() -> Self {
        Self::with_caps(TableCaps::compact())
    }

    /// Create MemoryStorage with explicit per-table ceilings (Codeberg #421).
    ///
    /// The caps are fixed at construction: a `BoundedMap` is built around its
    /// ceiling, and a daemon that could change one at runtime would have to
    /// decide what to do with the entries already over it. The operator sets
    /// them in the config file, which is read before the node is built.
    pub fn with_caps(caps: TableCaps) -> Self {
        Self {
            caps,
            packet_cache: BTreeSet::new(),
            packet_cache_prev: BTreeSet::new(),
            path_table: BoundedMap::new(caps.path_cap),
            path_due: Due::NEVER,
            path_states: BoundedMap::new(caps.path_cap),
            reverse_table: BoundedMap::new(caps.reverse_cap),
            departed_reverse_ifaces: BTreeSet::new(),
            #[cfg(test)]
            reverse_sweeps: 0,
            #[cfg(test)]
            looked_at: Cell::new(0),
            link_table: LruMap::new(caps.link_cap),
            half_open_links: LruMap::new(half_open_cap(caps.link_cap)),
            half_open_due: Due::NEVER,
            announce_table: BoundedMap::new(caps.announce_cap),
            announce_due: Cell::new(Due::NEVER),
            announce_cache: BoundedMap::new(caps.destination_cap),
            announce_rate_table: BoundedMap::new(caps.destination_cap),
            receipts: BoundedMap::new(caps.receipt_cap),
            receipt_due: Due::NEVER,
            culled_receipts: VecDeque::new(),
            path_requests: BoundedMap::new(caps.path_cap),
            path_request_tags: BoundedMap::new(MAX_PATH_REQUEST_TAGS),
            known_identities: BoundedMap::new(caps.identity_cap),
            known_ratchets: BoundedMap::new(caps.destination_cap),
            local_client_dest_map: BoundedMap::new(caps.local_dest_cap),
            local_client_known_dests: BoundedMap::new(caps.local_dest_cap),
            discovery_path_requests: BoundedMap::new(caps.path_cap),
            dest_ratchet_keys: BoundedMap::new(caps.local_dest_cap),
            known_dest_use: BoundedMap::new(caps.destination_cap),
            identity_evictions: 0,
        }
    }

    /// The ceilings this storage was built with.
    pub fn caps(&self) -> TableCaps {
        self.caps
    }

    /// How many identities the `known_identities` cap has evicted since this
    /// storage was built (leviculum#49).
    pub fn identity_evictions(&self) -> u64 {
        self.identity_evictions
    }

    /// Restore a retain pin read back from persistent storage.
    ///
    /// `retain_known_dest` pins only a destination with a cached announce,
    /// which is Python's `_retain_destination_data` at runtime. A pin loaded
    /// from disk has no announce behind it yet, and Python still honours it:
    /// `known_destinations[dest][4] == -1` is retained on load, whatever the
    /// announce cache holds. This is that load path (leviculum#49), and it is
    /// what keeps a pinned destination out of the identity cap's reach after
    /// a restart.
    pub fn seed_retained_known_dest(&mut self, dest: [u8; TRUNCATED_HASHBYTES]) {
        self.set_known_dest_use(dest, KnownDestUse::Retained);
    }

    /// Write a known-destination use marker, evicting an unpinned marker
    /// before a `Retained` one.
    ///
    /// Same argument as `announce_cache`, whose lifecycle this table
    /// describes: a size overflow that dropped a `Retained` marker would
    /// silently unpin a destination the application asked to keep, and the
    /// next `clean_announce_cache` would then reap its cached announce.
    fn set_known_dest_use(&mut self, dest: [u8; TRUNCATED_HASHBYTES], use_state: KnownDestUse) {
        self.known_dest_use
            .insert_preferring(dest, use_state, |_, v| !matches!(v, KnownDestUse::Retained));
    }

    // Test convenience methods
    /// Number of packet hashes in both generations
    pub fn packet_hash_count(&self) -> usize {
        self.packet_cache.len() + self.packet_cache_prev.len()
    }

    /// Number of path request tags stored
    pub fn path_request_tag_count(&self) -> usize {
        self.path_request_tags.len()
    }

    /// Number of link table entries, half-open ones included
    pub fn link_entry_count(&self) -> usize {
        self.link_table.len() + self.half_open_links.len()
    }

    /// Number of links routed through this node whose proof has passed
    pub fn validated_link_entry_count(&self) -> usize {
        self.link_table.len()
    }

    /// See `looked_at`.
    fn look_at(&self, _entries: usize) {
        #[cfg(test)]
        self.looked_at.set(self.looked_at.get() + _entries);
    }

    /// Every link table entry, half-open ones included.
    fn all_link_entries(&self) -> impl Iterator<Item = (&[u8; TRUNCATED_HASHBYTES], &LinkEntry)> {
        self.link_table.iter().chain(self.half_open_links.iter())
    }

    /// Clear all packet hashes (test convenience)
    pub fn clear_packet_hashes(&mut self) {
        self.packet_cache.clear();
        self.packet_cache_prev.clear();
    }

    /// Whether `entry` routes through an interface that went down since the
    /// last cull, which makes it as good as removed.
    fn reverse_entry_departed(&self, entry: &ReverseEntry) -> bool {
        self.departed_reverse_ifaces
            .contains(&entry.receiving_interface_index)
            || self
                .departed_reverse_ifaces
                .contains(&entry.outbound_interface_index)
    }

    /// Remove the entries of every departed interface now, in one walk.
    fn cull_departed_reverses(&mut self) {
        #[cfg(test)]
        {
            self.reverse_sweeps += 1;
        }
        let departed = core::mem::take(&mut self.departed_reverse_ifaces);
        self.reverse_table.retain(|_, e| {
            !departed.contains(&e.receiving_interface_index)
                && !departed.contains(&e.outbound_interface_index)
        });
    }

    /// Clear all state (test convenience)
    pub fn clear_all(&mut self) {
        self.packet_cache.clear();
        self.packet_cache_prev.clear();
        self.path_table.clear();
        self.path_due = Due::NEVER;
        self.path_states.clear();
        self.reverse_table.clear();
        self.departed_reverse_ifaces.clear();
        self.link_table.clear();
        self.half_open_links.clear();
        self.half_open_due = Due::NEVER;
        self.announce_table.clear();
        self.announce_due.set(Due::NEVER);
        self.announce_cache.clear();
        self.announce_rate_table.clear();
        self.receipts.clear();
        self.receipt_due = Due::NEVER;
        self.culled_receipts.clear();
        self.path_requests.clear();
        self.path_request_tags.clear();
        self.known_identities.clear();
        self.known_ratchets.clear();
        self.local_client_dest_map.clear();
        self.local_client_known_dests.clear();
        self.discovery_path_requests.clear();
        self.dest_ratchet_keys.clear();
        self.known_dest_use.clear();
    }

    /// Number of entries in the announce rate table (test/stats convenience)
    pub fn announce_rate_count(&self) -> usize {
        self.announce_rate_table.len()
    }

    /// Iterate all packet hashes across both generations (for persistence on flush)
    pub fn packet_hash_iter(&self) -> impl Iterator<Item = &[u8; 32]> {
        self.packet_cache
            .iter()
            .chain(self.packet_cache_prev.iter())
    }

    /// Iterate all known ratchets, oldest first (for FileStorage disk
    /// persistence and expiry)
    pub fn known_ratchet_iter(
        &self,
    ) -> impl Iterator<Item = (&[u8; TRUNCATED_HASHBYTES], &([u8; RATCHET_SIZE], u64))> {
        self.known_ratchets.iter()
    }

    /// Iterate all known identities, oldest first (for persistence on flush)
    pub fn known_identity_iter(
        &self,
    ) -> impl Iterator<Item = (&[u8; TRUNCATED_HASHBYTES], &Identity)> {
        self.known_identities.iter()
    }

    /// The destination hash of every known identity, for the persistence walk
    /// that reads the identities in slices, one short core-lock hold per slice
    /// (leviculum#563). In the order they lie in memory, which is one plain
    /// copy: this runs under the lock as well.
    pub fn known_identity_hashes(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.known_identities.keys_as_stored().to_vec()
    }

    /// Rotate packet cache: current becomes prev, fresh empty set takes its place
    fn rotate_packet_cache(&mut self) {
        core::mem::swap(&mut self.packet_cache, &mut self.packet_cache_prev);
        self.packet_cache.clear();
    }

    /// Diagnostic dump for packet_cache and packet_cache_prev only.
    ///
    /// Returns (formatted_text, estimated_bytes). FileStorage overrides packet_cache
    /// with its own HashSet and calls only `diagnostic_dump_non_packet_cache()`.
    pub fn diagnostic_dump_packet_cache(&self) -> (String, u64) {
        use core::fmt::Write;
        let mut s = String::new();
        let mut total = 0u64;

        // packet_cache: BTreeSet<[u8; 32]>, 3x overhead
        let n = self.packet_cache.len();
        let raw = (n * 32) as u64;
        let est = raw * 3;
        total += est;
        let _ = writeln!(
            s,
            "packet_cache: {} entries, raw {} bytes, estimated {} bytes (BTreeSet 3x)",
            n, raw, est
        );

        // packet_cache_prev: BTreeSet<[u8; 32]>, 3x
        let n = self.packet_cache_prev.len();
        let raw = (n * 32) as u64;
        let est = raw * 3;
        total += est;
        let _ = writeln!(
            s,
            "packet_cache_prev: {} entries, raw {} bytes, estimated {} bytes (BTreeSet 3x)",
            n, raw, est
        );

        (s, total)
    }

    /// Diagnostic dump for all collections except packet_cache/packet_cache_prev.
    ///
    /// Used by FileStorage which manages its own packet_cache HashSets.
    pub fn diagnostic_dump_non_packet_cache(&self) -> (String, u64) {
        use core::fmt::Write;
        let mut s = String::new();
        let mut total = 0u64;

        // path_table: BoundedMap<[u8; 16], PathEntry>.
        // The blob window is priced by CAPACITY, not by length: capacity is
        // what was asked of the allocator and what the process holds, and
        // the two differ whenever a window has been appended to past its
        // cap.
        let n = self.path_table.len();
        let mut raw = 0u64;
        for entry in self.path_table.values() {
            raw += (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + core::mem::size_of::<PathEntry>()
                + entry.random_blobs.capacity() * crate::constants::RANDOM_HASHBYTES)
                as u64;
        }
        let est = held_bytes(&self.path_table, raw);
        total += est;
        let _ = writeln!(
            s,
            "path_table: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // path_states: BoundedMap<[u8; 16], PathState>
        let n = self.path_states.len();
        let raw = (n * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<PathState>()))
            as u64;
        let est = held_bytes(&self.path_states, raw);
        total += est;
        let _ = writeln!(
            s,
            "path_states: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // reverse_table: BoundedMap<[u8; 16], ReverseEntry>
        let n = self.reverse_table.len();
        let raw = (n
            * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<ReverseEntry>()))
            as u64;
        let est = held_bytes(&self.reverse_table, raw);
        total += est;
        let _ = writeln!(
            s,
            "reverse_table: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // departed_reverse_ifaces: BTreeSet<usize>, 3x. Interfaces whose
        // reverse entries wait for the next cull (#715).
        let n = self.departed_reverse_ifaces.len();
        let raw = (n * core::mem::size_of::<usize>()) as u64;
        let est = raw * 3;
        total += est;
        let _ = writeln!(
            s,
            "departed_reverse_ifaces: {} entries, raw {} bytes, estimated {} bytes (BTreeSet 3x)",
            n, raw, est
        );

        // link_table and half_open_links: LruMap<[u8; 16], LinkEntry>.
        // `peer_signing_key` is an Option<[u8; 32]> stored INLINE, so it
        // costs the same whether or not a proof ever arrived; the old model
        // added it conditionally and under-priced every unvalidated link.
        let tables = [
            ("link_table", &self.link_table),
            ("half_open_links", &self.half_open_links),
        ];
        for (name, table) in tables {
            let n = table.len();
            let entry = HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<LinkEntry>();
            let raw = (n * entry) as u64;
            let est = table.heap_bytes() as u64;
            total += est;
            let _ = writeln!(
                s,
                "{name}: {n} entries, raw {raw} bytes, estimated {est} bytes (allocated)",
            );
        }

        // announce_table: BoundedMap<[u8; 16], AnnounceEntry>. The
        // `raw_packet` heap is the second full copy of the announce beside
        // `announce_cache`, which is the whole reason this row is worth
        // reading.
        let n = self.announce_table.len();
        let mut raw = 0u64;
        for entry in self.announce_table.values() {
            raw += (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + core::mem::size_of::<AnnounceEntry>()
                + entry.raw_packet.capacity()) as u64;
        }
        let est = held_bytes(&self.announce_table, raw);
        total += est;
        let _ = writeln!(
            s,
            "announce_table: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // announce_cache: BoundedMap<[u8; 16], Vec<u8>>
        let n = self.announce_cache.len();
        let mut raw = 0u64;
        for v in self.announce_cache.values() {
            raw += (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + core::mem::size_of::<Vec<u8>>()
                + v.capacity()) as u64;
        }
        let est = held_bytes(&self.announce_cache, raw);
        total += est;
        let _ = writeln!(
            s,
            "announce_cache: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // announce_rate_table: BoundedMap<[u8; 16], RateSlot>, plus each
        // slot's timestamp deque
        let n = self.announce_rate_table.len();
        let mut raw = (n
            * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<RateSlot>()))
            as u64;
        for slot in self.announce_rate_table.values() {
            raw += (slot.timestamps.capacity() * core::mem::size_of::<u64>()) as u64;
        }
        let est = held_bytes(&self.announce_rate_table, raw);
        total += est;
        let _ = writeln!(
            s,
            "announce_rate_table: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // receipts: BoundedMap<[u8; 16], PacketReceipt>
        let n = self.receipts.len();
        let raw = (n
            * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<PacketReceipt>()))
            as u64;
        let est = held_bytes(&self.receipts, raw);
        total += est;
        let _ = writeln!(
            s,
            "receipts: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // culled_receipts: VecDeque<PacketReceipt>, 1x. Pending receipts a
        // size overflow dropped, held only until the next expiry sweep
        // reports them as timeouts.
        let n = self.culled_receipts.len();
        let raw = (n * core::mem::size_of::<PacketReceipt>()) as u64;
        let est = raw;
        total += est;
        let _ = writeln!(
            s,
            "culled_receipts: {} entries, raw {} bytes, estimated {} bytes (VecDeque 1x)",
            n, raw, est
        );

        // path_requests: BoundedMap<[u8; 16], u64>
        let n = self.path_requests.len();
        let raw =
            (n * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<u64>())) as u64;
        let est = held_bytes(&self.path_requests, raw);
        total += est;
        let _ = writeln!(
            s,
            "path_requests: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // path_request_tags: BoundedMap<[u8; 32], ()>
        let n = self.path_request_tags.len();
        let raw = (n * (HASH_ORDER_BYTES + 32)) as u64;
        let est = held_bytes(&self.path_request_tags, raw);
        total += est;
        let _ = writeln!(
            s,
            "path_request_tags: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // known_identities: BoundedMap<[u8; 16], Identity>.
        //
        // `Identity` is priced by `size_of`, not by a number written down
        // here. It used to be 128 and the type is four times that -- an
        // expanded ed25519 `VerifyingKey` alone is 192 bytes -- so on the
        // miauhaus soak node, sitting on the 50 000-entry identity cap,
        // the dump under-reported its single largest table by ~58 MB and
        // the resident-set gap it was being used to explain was
        // correspondingly overstated (2026-09-21). Every key is stored
        // inline, so `size_of` is the whole cost and cannot drift again.
        //
        // That is now the rule for every row above and below, not an
        // exception made for one type: a literal byte count is a claim
        // about a struct that nothing rechecks, and this dump is read to
        // attribute a resident-set gap -- a row that under-reports is
        // worse than no row, because it is believed.
        // `diagnostic_model_tests` holds each row to it.
        let n = self.known_identities.len();
        let raw = (n * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<Identity>()))
            as u64;
        let est = held_bytes(&self.known_identities, raw);
        total += est;
        let _ = writeln!(
            s,
            "known_identities: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // known_ratchets: BoundedMap<[u8; 16], ([u8; 32], u64)>
        let n = self.known_ratchets.len();
        let raw = (n
            * (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + core::mem::size_of::<([u8; RATCHET_SIZE], u64)>())) as u64;
        let est = held_bytes(&self.known_ratchets, raw);
        total += est;
        let _ = writeln!(
            s,
            "known_ratchets: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // local_client_dest_map: BoundedMap<(usize, [u8; 16]), ()>.
        // Keyed by the (interface, destination) pair since #421, so a
        // destination costs its key and its order-index slot and nothing
        // else; the map-of-sets this replaced also charged a BTreeSet header
        // per interface.
        let n = self.local_client_dest_map.len();
        let raw = (n
            * (core::mem::size_of::<(usize, [u8; TRUNCATED_HASHBYTES])>() + HASH_ORDER_BYTES))
            as u64;
        let est = held_bytes(&self.local_client_dest_map, raw);
        total += est;
        let _ = writeln!(
            s,
            "local_client_dest_map: {} dest entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // local_client_known_dests: BoundedMap<[u8; 16], u64>
        let n = self.local_client_known_dests.len();
        let raw =
            (n * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<u64>())) as u64;
        let est = held_bytes(&self.local_client_known_dests, raw);
        total += est;
        let _ = writeln!(
            s,
            "local_client_known_dests: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // discovery_path_requests: BoundedMap<[u8; 16], (usize, u64)>
        let n = self.discovery_path_requests.len();
        let raw = (n
            * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<(usize, u64)>()))
            as u64;
        let est = held_bytes(&self.discovery_path_requests, raw);
        total += est;
        let _ = writeln!(
            s,
            "discovery_path_requests: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // dest_ratchet_keys: BoundedMap<[u8; 16], Vec<u8>>
        let n = self.dest_ratchet_keys.len();
        let mut raw = 0u64;
        for v in self.dest_ratchet_keys.values() {
            raw += (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + core::mem::size_of::<Vec<u8>>()
                + v.capacity()) as u64;
        }
        let est = held_bytes(&self.dest_ratchet_keys, raw);
        total += est;
        let _ = writeln!(
            s,
            "dest_ratchet_keys: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        // known_dest_use: BoundedMap<[u8; 16], KnownDestUse>
        let n = self.known_dest_use.len();
        let raw = (n
            * (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<KnownDestUse>()))
            as u64;
        let est = held_bytes(&self.known_dest_use, raw);
        total += est;
        let _ = writeln!(
            s,
            "known_dest_use: {} entries, raw {} bytes, estimated {} bytes (allocated)",
            n, raw, est
        );

        (s, total)
    }
}

#[cfg(test)]
impl MemoryStorage {
    /// Test-only: count of known ratchets stored
    pub fn known_ratchet_count(&self) -> usize {
        self.known_ratchets.len()
    }

    /// Test-only: check if a destination hash is tracked for a local client interface
    pub fn has_local_client_dest(
        &self,
        iface_id: usize,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> bool {
        self.local_client_dest_map
            .contains_key(&(iface_id, *dest_hash))
    }

    /// Test-only: check if a destination hash is in the known-dest set
    pub fn has_local_client_known_dest(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        self.local_client_known_dests.contains_key(dest_hash)
    }
}

impl Storage for MemoryStorage {
    // Packet Dedup
    fn has_packet_hash(&self, hash: &[u8; 32]) -> bool {
        self.packet_cache.contains(hash) || self.packet_cache_prev.contains(hash)
    }

    fn add_packet_hash(&mut self, hash: [u8; 32]) {
        self.packet_cache.insert(hash);
        // Two-generation rotation: when current exceeds half cap, rotate
        if self.packet_cache.len() > self.caps.packet_hash_cap / 2 {
            self.rotate_packet_cache();
        }
    }

    // Path Table
    fn get_path(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&PathEntry> {
        self.path_table.get(dest_hash)
    }

    fn set_path(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], entry: PathEntry) {
        self.path_due.note(entry.expires_ms);
        self.path_table.insert(dest_hash, entry);
    }

    fn remove_path(&mut self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<PathEntry> {
        self.path_table.remove(dest_hash)
    }

    fn path_count(&self) -> usize {
        self.path_table.len()
    }

    fn expire_paths(&mut self, now_ms: u64) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        if !self.path_due.has_passed(now_ms) {
            return Vec::new();
        }
        self.look_at(self.path_table.len());
        // Whoever announces a thousand destinations a millisecond apart has
        // them run out that far apart.
        let next_look_ms = now_ms + pause_after_ms(self.path_table.len());
        let mut due = Due::NEVER;
        let mut expired = Vec::new();
        self.path_table.retain(|hash, entry| {
            if entry.expires_ms < now_ms {
                expired.push(*hash);
                false
            } else {
                due.note(entry.expires_ms.max(next_look_ms));
                true
            }
        });
        self.path_due = due;
        expired.sort_unstable();
        expired
    }

    fn earliest_path_expiry(&self) -> Option<u64> {
        self.path_due.time()
    }

    fn path_entries(&self) -> Vec<([u8; TRUNCATED_HASHBYTES], PathEntry)> {
        by_key(self.path_table.iter().map(|(k, v)| (*k, v.clone())))
    }

    fn for_each_path(&self, f: &mut dyn FnMut(&[u8; TRUNCATED_HASHBYTES], &PathEntry)) {
        self.look_at(self.path_table.len());
        self.path_table
            .iter()
            .for_each(|(dest, path)| f(dest, path));
    }

    fn announce_rate_entries(&self) -> Vec<([u8; TRUNCATED_HASHBYTES], AnnounceRateEntry)> {
        by_key(self.announce_rate_table.iter().map(|(k, v)| (*k, v.entry)))
    }

    // Path State
    fn get_path_state(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<PathState> {
        self.path_states.get(dest_hash).copied()
    }

    fn set_path_state(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], state: PathState) {
        self.path_states.insert(dest_hash, state);
    }

    // Reverse Table
    fn get_reverse(&self, hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&ReverseEntry> {
        self.reverse_table
            .get(hash)
            .filter(|e| !self.reverse_entry_departed(e))
    }

    fn set_reverse(&mut self, hash: [u8; TRUNCATED_HASHBYTES], entry: ReverseEntry) {
        // An entry naming an index still waiting for its cull means the index
        // is in use again: cull first, so the old connection's entries go and
        // this one is not mistaken for one of them.
        if self.reverse_entry_departed(&entry) {
            self.cull_departed_reverses();
        }
        self.reverse_table.insert(hash, entry);
    }

    fn remove_reverse(&mut self, hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<ReverseEntry> {
        self.reverse_table
            .remove(hash)
            .filter(|e| !self.reverse_entry_departed(e))
    }

    fn reverse_entries(&self) -> Vec<([u8; TRUNCATED_HASHBYTES], ReverseEntry)> {
        by_key(
            self.reverse_table
                .iter()
                .filter(|(_, v)| !self.reverse_entry_departed(v))
                .map(|(k, v)| (*k, *v)),
        )
    }

    // Link Table
    fn get_link_entry(&self, link_id: &[u8; TRUNCATED_HASHBYTES]) -> Option<&LinkEntry> {
        self.link_table
            .peek(link_id)
            .or_else(|| self.half_open_links.peek(link_id))
    }

    fn get_link_entry_mut(
        &mut self,
        link_id: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&mut LinkEntry> {
        let live = self.link_table.get_mut(link_id);
        live.or_else(|| self.half_open_links.get_mut(link_id))
    }

    fn set_link_entry(&mut self, link_id: [u8; TRUNCATED_HASHBYTES], entry: LinkEntry) {
        if entry.validated {
            self.half_open_links.remove(&link_id);
            admit_link(&mut self.link_table, link_id, entry);
        } else {
            self.link_table.remove(&link_id);
            self.half_open_due.note(entry.proof_timeout_ms);
            admit_link(&mut self.half_open_links, link_id, entry);
        }
    }

    fn link_entries(&self) -> Vec<([u8; TRUNCATED_HASHBYTES], LinkEntry)> {
        by_key(self.all_link_entries().map(|(k, v)| (*k, v.clone())))
    }

    fn for_each_link_entry(&self, f: &mut dyn FnMut(&[u8; TRUNCATED_HASHBYTES], &LinkEntry)) {
        self.all_link_entries().for_each(|(k, v)| f(k, v));
    }

    fn link_entry_count(&self) -> usize {
        self.link_table.len() + self.half_open_links.len()
    }

    // Announce Table
    fn get_announce(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&AnnounceEntry> {
        self.announce_table.get(dest_hash)
    }

    fn get_announce_mut(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&mut AnnounceEntry> {
        let entry = self.announce_table.get_mut(dest_hash)?;
        // It may be told to go out earlier.
        self.announce_due.set(Due::UNKNOWN);
        Some(entry)
    }

    fn set_announce(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], entry: AnnounceEntry) {
        if let Some(at_ms) = entry.retransmit_at_ms {
            self.announce_due.get_mut().note(at_ms);
        }
        self.announce_table.insert(dest_hash, entry);
    }

    fn remove_announce(&mut self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<AnnounceEntry> {
        self.announce_table.remove(dest_hash)
    }

    fn announce_keys(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        sorted(self.announce_table.keys())
    }

    fn for_each_announce(&self, f: &mut dyn FnMut(&[u8; TRUNCATED_HASHBYTES], &AnnounceEntry)) {
        self.look_at(self.announce_table.len());
        for (key, entry) in self.announce_table.iter() {
            f(key, entry);
        }
    }

    fn earliest_announce_deadline(&self, now_ms: u64) -> Option<u64> {
        if self.announce_due.get().has_come(now_ms) {
            let mut due = Due::NEVER;
            self.for_each_announce(&mut |_, entry| {
                if let Some(at_ms) = entry.retransmit_at_ms {
                    due.note(at_ms);
                }
            });
            self.announce_due.set(due);
        }
        self.announce_due.get().time()
    }

    // Announce Cache
    fn get_announce_cache(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&Vec<u8>> {
        self.announce_cache.get(dest_hash)
    }

    fn set_announce_cache(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], raw: Vec<u8>) {
        // A retained destination is pinned against the time sweep
        // (`clean_announce_cache`), so a size overflow must not unpin it by
        // the back door; see the field's eviction note.
        let Self {
            announce_cache,
            known_dest_use,
            ..
        } = self;
        announce_cache.insert_preferring(dest_hash, raw, |hash, _| {
            !matches!(known_dest_use.get(hash), Some(KnownDestUse::Retained))
        });
    }

    fn remove_announce_cache(&mut self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) {
        self.announce_cache.remove(dest_hash);
    }

    // Announce Rate
    fn get_announce_rate(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<&AnnounceRateEntry> {
        self.announce_rate_table
            .get(dest_hash)
            .map(|slot| &slot.entry)
    }

    fn set_announce_rate(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        entry: AnnounceRateEntry,
    ) {
        if let Some(slot) = self.announce_rate_table.get_mut(&dest_hash) {
            slot.entry = entry;
        } else {
            self.announce_rate_table.insert(
                dest_hash,
                RateSlot {
                    entry,
                    timestamps: VecDeque::new(),
                },
            );
        }
    }

    fn record_announce_rate_timestamp(
        &mut self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
        now_ms: u64,
    ) {
        if let Some(slot) = self.announce_rate_table.get_mut(dest_hash) {
            slot.timestamps.push_back(now_ms);
            while slot.timestamps.len() > MAX_RATE_TIMESTAMPS {
                slot.timestamps.pop_front();
            }
        }
    }

    fn announce_rate_timestamps(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Vec<u64> {
        self.announce_rate_table
            .get(dest_hash)
            .map(|slot| slot.timestamps.iter().copied().collect())
            .unwrap_or_default()
    }

    // Receipts
    fn get_receipt(&self, hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&PacketReceipt> {
        self.receipts.get(hash)
    }

    fn set_receipt(&mut self, hash: [u8; TRUNCATED_HASHBYTES], receipt: PacketReceipt) {
        self.receipt_due.note(receipt_stays_until(&receipt));
        // Terminal receipts are only serving out their retention grace, so
        // they go before a pending one; a pending one that has to go is
        // parked for the next sweep to report as a timeout, which is what
        // Python does at Transport.py:558-561. A sender whose packets nobody
        // proves has a table full of pending ones, so few are asked about.
        let culled = self
            .receipts
            .insert_preferring_among(64, hash, receipt, |_, r| r.status != ReceiptStatus::Sent);
        if let Some((_, dropped)) = culled {
            if dropped.status == ReceiptStatus::Sent {
                if self.culled_receipts.len() >= self.caps.receipt_cap {
                    self.culled_receipts.pop_front();
                }
                self.culled_receipts.push_back(dropped);
            }
        }
    }

    // Path Requests
    fn get_path_request_time(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<u64> {
        self.path_requests.get(dest_hash).copied()
    }

    fn set_path_request_time(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], time_ms: u64) {
        self.path_requests.insert(dest_hash, time_ms);
    }

    fn expire_path_requests(&mut self, now_ms: u64, max_age_ms: u64) {
        // Every write stamps the entry and makes it the newest, so the table
        // runs in the order of the stamps (+ciris leviculum#124).
        self.path_requests
            .pop_oldest_while(|_, last_ms| now_ms.saturating_sub(*last_ms) >= max_age_ms)
            .for_each(drop);
    }

    fn check_path_request_tag(&mut self, tag: &[u8; 32]) -> bool {
        !self.path_request_tags.insert_if_absent(*tag, ())
    }

    // Known Identities
    fn get_identity(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<&Identity> {
        self.known_identities.get(dest_hash)
    }

    fn set_identity(&mut self, dest_hash: [u8; TRUNCATED_HASHBYTES], identity: Identity) {
        // Drop-oldest with refresh-on-re-announce. Before #421 this evicted
        // the numerically smallest destination hash, which is deterministic
        // but unrelated to age: a destination whose hash starts low could
        // never stay known on a full node.
        //
        // leviculum#49: and never a retained one while an unretained one is
        // left. The retain pin is the application's word that a destination
        // is load-bearing (Python `_retain_destination_data`), so capacity
        // pressure falls on the unpinned population, oldest first.
        let use_state = &self.known_dest_use;
        let evicted = self
            .known_identities
            .insert_preferring(dest_hash, identity, |dest, _| {
                !matches!(use_state.get(dest), Some(KnownDestUse::Retained))
            });
        if evicted.is_some() {
            self.identity_evictions = self.identity_evictions.saturating_add(1);
        }
    }

    // Cleanup
    fn expire_reverses(&mut self, now_ms: u64, timeout_ms: u64) -> usize {
        let before = self.reverse_table.len();
        // The oldest entry has the oldest stamp, so the table is walked only
        // for the interfaces that went down (+ciris leviculum#124).
        if !self.departed_reverse_ifaces.is_empty() {
            self.cull_departed_reverses();
        }
        self.reverse_table
            .pop_oldest_while(|_, entry| now_ms.saturating_sub(entry.timestamp_ms) > timeout_ms)
            .for_each(drop);
        before - self.reverse_table.len()
    }

    fn remove_reverse_entries_for_interface(&mut self, iface_index: usize) {
        self.departed_reverse_ifaces.insert(iface_index);
        if self.departed_reverse_ifaces.len() >= DEPARTED_REVERSE_IFACES_CAP {
            self.cull_departed_reverses();
        }
    }

    fn expire_receipts(&mut self, now_ms: u64) -> Vec<PacketReceipt> {
        if self.culled_receipts.is_empty() && !self.receipt_due.has_passed(now_ms) {
            return Vec::new();
        }
        self.look_at(self.receipts.len());
        let mut due = Due::NEVER;
        let mut expired = Vec::new();
        self.receipts.retain(|hash, receipt| {
            if receipt.status == ReceiptStatus::Sent && receipt.is_expired(now_ms) {
                // A still-pending packet whose proof never came: timed out.
                // Returned so the caller can emit a ReceiptTimeout event.
                expired.push((*hash, receipt.clone()));
                false
            } else if receipt.status != ReceiptStatus::Sent
                && now_ms.saturating_sub(receipt.sent_at_ms)
                    > receipt.timeout_ms.saturating_add(RECEIPT_RETENTION_MS)
            {
                // A terminal (Delivered/Failed) receipt kept only for the
                // retention grace window is now reaped silently: the outcome
                // already reached the application, so it is not returned as a
                // timeout (Codeberg #275).
                false
            } else {
                due.note(receipt_stays_until(receipt));
                true
            }
        });
        self.receipt_due = due;
        // Pending receipts a size overflow had to cull owe their sender a
        // timeout, and this sweep is what delivers it.
        let culled = self.culled_receipts.drain(..);
        let expired = by_key(expired).into_iter().map(|(_, receipt)| receipt);
        culled.chain(expired).collect()
    }

    fn expire_link_entries(
        &mut self,
        now_ms: u64,
        link_timeout_ms: u64,
    ) -> Vec<([u8; TRUNCATED_HASHBYTES], LinkEntry)> {
        // The one unused for longest is the first to run out.
        let idle = |e: &LinkEntry| now_ms.saturating_sub(e.timestamp_ms);
        let live = self
            .link_table
            .pop_lru_while(|_, e| idle(e) > link_timeout_ms);
        let mut expired: Vec<_> = live.collect();
        if self.half_open_due.has_passed(now_ms) {
            self.look_at(self.half_open_links.len());
            let mut due = Due::NEVER;
            self.half_open_links.retain(|hash, entry| {
                let stays = now_ms <= entry.proof_timeout_ms;
                if stays {
                    due.note(entry.proof_timeout_ms);
                } else {
                    expired.push((*hash, entry.clone()));
                }
                stays
            });
            self.half_open_due = due;
        }
        by_key(expired)
    }

    fn clean_stale_path_metadata(&mut self) {
        self.look_at(self.path_states.len() + self.announce_rate_table.len());
        self.path_states
            .retain(|hash, _| self.path_table.contains_key(hash));
        self.announce_rate_table
            .retain(|hash, _| self.path_table.contains_key(hash));
    }

    /// The reference's `Identity.clean_known_destinations`
    /// (`reference/Reticulum/RNS/Identity.py:310-354`) spares a pathless entry
    /// on three grounds, and this is where ours does the same:
    ///
    /// - retained (the `-1` sentinel, Identity.py:344-346) — kept forever;
    /// - used within `DESTINATION_TIMEOUT * 1.25` (Identity.py:350-352) —
    ///   kept for [`KNOWN_DEST_USED_LINGER_MS`];
    /// - never used but announced within `UNUSED_DESTINATION_LINGER`
    ///   (6 min, Identity.py:349) — **not ours**: the announce cache stores
    ///   the raw announce, not when we heard it, so a pathless never-used
    ///   entry goes on the next sweep instead of lingering six minutes. That
    ///   arm only ever protects a destination nothing has asked about, so
    ///   dropping it early costs a path request, not a fact.
    ///
    /// The file applies the same rule to the entries only it holds, in
    /// `leviculum_std`'s `disk_only_entry_is_kept`
    /// (`leviculum-std/src/known_destinations.rs`), sharing
    /// [`KNOWN_DEST_USED_LINGER_MS`]. It is a second function because its
    /// inputs differ (order 1767): wall-clock seconds any process on the
    /// storage may have written instead of this node's monotonic
    /// milliseconds, no path table (every disk-only entry counts as
    /// pathless), and an announce time, so its never-used arm can linger
    /// where this one cannot. A change to the rule changes both.
    ///
    /// The middle arm is the one #389 was about. Without it a recency stamp
    /// bought an entry nothing at all: a peer this node had used minutes
    /// before lost its cached announce on the first sweep after its path
    /// expired, and with it everything the cache is the recall source for —
    /// `Transport::recall_identity_hash`, `NodeCore::recall_app_data`, and
    /// the `destination_data` / `identity_data` RPC ops, which all report
    /// "unknown" for a destination that is not in this map. A shared-instance
    /// client feels it first, because our sweep runs on every `poll()`
    /// (`Transport::clean_path_states`) rather than on the reference's 300 s
    /// jobs cadence (`Transport.py:1170-1176`), so "the path is momentarily
    /// gone" and "the sweep instant" are the same instant here.
    fn clean_announce_cache(
        &mut self,
        local_destinations: &BTreeSet<[u8; TRUNCATED_HASHBYTES]>,
        now_ms: u64,
    ) {
        let known_dest_use = &self.known_dest_use;
        self.announce_cache.retain(|hash, _| {
            self.path_table.contains_key(hash)
                || local_destinations.contains(hash)
                || match known_dest_use.get(hash) {
                    Some(KnownDestUse::Retained) => true,
                    Some(KnownDestUse::Used(last_used_ms)) => {
                        now_ms.saturating_sub(*last_used_ms) <= KNOWN_DEST_USED_LINGER_MS
                    }
                    None => false,
                }
        });
        // Drop lifecycle state for destinations whose cached announce was
        // evicted (retained ones survive above, so this only reaps stale
        // Used timestamps), mirroring Python popping the whole entry.
        let announce_cache = &self.announce_cache;
        self.known_dest_use
            .retain(|hash, _| announce_cache.contains_key(hash));
    }

    fn announce_cache_keys(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        sorted(self.announce_cache.keys())
    }

    fn retain_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        // Python Identity._retain_destination_data: pin iff the destination is
        // known (has a cached announce), setting use-state to the -1 sentinel.
        if self.announce_cache.contains_key(dest) {
            self.set_known_dest_use(*dest, KnownDestUse::Retained);
            true
        } else {
            false
        }
    }

    fn unretain_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES], now_ms: u64) -> bool {
        // Python Identity._unretain_destination_data: reset use-state to a
        // recency timestamp (lifting the pin) iff the destination is known.
        if self.announce_cache.contains_key(dest) {
            self.set_known_dest_use(*dest, KnownDestUse::Used(now_ms));
            true
        } else {
            false
        }
    }

    fn used_known_dest(&mut self, dest: &[u8; TRUNCATED_HASHBYTES], now_ms: u64) -> bool {
        // Python Identity._used_destination_data: touch recency only when the
        // destination is known AND not retained (use-state not < 0); a retained
        // entry is left pinned and the call reports False.
        if !self.announce_cache.contains_key(dest) {
            return false;
        }
        if matches!(self.known_dest_use.get(dest), Some(KnownDestUse::Retained)) {
            return false;
        }
        self.set_known_dest_use(*dest, KnownDestUse::Used(now_ms));
        true
    }

    fn is_known_dest_retained(&self, dest: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        matches!(self.known_dest_use.get(dest), Some(KnownDestUse::Retained))
    }

    fn known_dest_last_used(&self, dest: &[u8; TRUNCATED_HASHBYTES]) -> Option<u64> {
        match self.known_dest_use.get(dest) {
            Some(KnownDestUse::Used(ts)) => Some(*ts),
            _ => None,
        }
    }

    fn remove_link_entries_for_interface(
        &mut self,
        iface_index: usize,
    ) -> Vec<([u8; TRUNCATED_HASHBYTES], LinkEntry)> {
        let mut removed = Vec::new();
        for table in [&mut self.link_table, &mut self.half_open_links] {
            table.retain(|hash, entry| {
                if entry.received_interface_index == iface_index
                    || entry.next_hop_interface_index == iface_index
                {
                    removed.push((*hash, entry.clone()));
                    false
                } else {
                    true
                }
            });
        }
        by_key(removed)
    }

    fn remove_paths_for_interface(&mut self, iface_index: usize) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        let mut removed = Vec::new();
        self.path_table.retain(|hash, entry| {
            if entry.interface_index == iface_index {
                removed.push(*hash);
                false
            } else {
                true
            }
        });
        removed.sort_unstable();
        removed
    }

    // Deadlines
    fn earliest_receipt_deadline(&self) -> Option<u64> {
        self.receipt_due.time()
    }

    fn earliest_link_deadline(&self, link_timeout_ms: u64) -> Option<u64> {
        let live = self.link_table.peek_lru();
        let live = live.map(|(_, e)| e.timestamp_ms.saturating_add(link_timeout_ms));
        live.into_iter().chain(self.half_open_due.time()).min()
    }

    // Diagnostics
    /// Every collection above, in field order, with the ceilings the code
    /// above actually enforces (Codeberg #174).
    ///
    /// Since Codeberg #421 every row carries a ceiling: the two dedup
    /// generations rotate at half `packet_hash_cap`, and every
    /// other collection is a [`BoundedMap`] reporting its own capacity. A
    /// `None` here would mean a table whose size the neighbours choose, which
    /// is the shape #421 was opened to remove; `every_collection_declares_a_ceiling`
    /// holds the list to that.
    ///
    /// Cost: `len()` throughout, O(1), except `local_client_dest_map` whose
    /// entries live in the inner sets and are summed over the local
    /// interfaces (a single-digit count on every node we run). The number
    /// reported for it is the destination total, not the interface count,
    /// because what it costs is destinations.
    fn collection_counts(&self) -> Vec<CollectionCount> {
        // A generation is rotated out once it passes half the cap, so half
        // the cap — not the cap — is the ceiling either generation is held
        // to. Reporting the full cap here would make a rotating cache look
        // half empty at the moment it rotates.
        let generation_cap = self.caps.packet_hash_cap / 2;
        vec![
            CollectionCount::bounded("packet_cache", self.packet_cache.len(), generation_cap),
            CollectionCount::bounded(
                "packet_cache_prev",
                self.packet_cache_prev.len(),
                generation_cap,
            ),
            CollectionCount::of("path_table", &self.path_table),
            CollectionCount::of("path_states", &self.path_states),
            CollectionCount::of("reverse_table", &self.reverse_table),
            CollectionCount::bounded(
                "departed_reverse_ifaces",
                self.departed_reverse_ifaces.len(),
                DEPARTED_REVERSE_IFACES_CAP,
            ),
            CollectionCount::of_lru("link_table", &self.link_table),
            CollectionCount::of_lru("half_open_links", &self.half_open_links),
            CollectionCount::of("announce_table", &self.announce_table),
            CollectionCount::of("announce_cache", &self.announce_cache),
            CollectionCount::of("announce_rate_table", &self.announce_rate_table),
            CollectionCount::of("receipts", &self.receipts),
            CollectionCount::bounded(
                "culled_receipts",
                self.culled_receipts.len(),
                self.caps.receipt_cap,
            ),
            CollectionCount::of("path_requests", &self.path_requests),
            CollectionCount::of("path_request_tags", &self.path_request_tags),
            CollectionCount::of("known_identities", &self.known_identities),
            CollectionCount::of("known_ratchets", &self.known_ratchets),
            CollectionCount::of("local_client_dest_map", &self.local_client_dest_map),
            CollectionCount::of("local_client_known_dests", &self.local_client_known_dests),
            CollectionCount::of("discovery_path_requests", &self.discovery_path_requests),
            CollectionCount::of("dest_ratchet_keys", &self.dest_ratchet_keys),
            CollectionCount::of("known_dest_use", &self.known_dest_use),
        ]
    }

    fn diagnostic_dump(&self) -> (String, u64) {
        let (mut s, mut total) = self.diagnostic_dump_packet_cache();
        let (s2, total2) = self.diagnostic_dump_non_packet_cache();
        s.push_str(&s2);
        total += total2;
        (s, total)
    }

    // Known Ratchets
    fn get_known_ratchet(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<[u8; RATCHET_SIZE]> {
        self.known_ratchets.get(dest_hash).map(|(r, _)| *r)
    }

    fn remember_known_ratchet(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        ratchet: [u8; RATCHET_SIZE],
        received_at_ms: u64,
    ) {
        self.known_ratchets
            .insert(dest_hash, (ratchet, received_at_ms));
    }

    fn expire_known_ratchets(&mut self, now_ms: u64, expiry_ms: u64) -> usize {
        let before = self.known_ratchets.len();
        self.known_ratchets
            .retain(|_, (_, received_at)| now_ms.saturating_sub(*received_at) < expiry_ms);
        before - self.known_ratchets.len()
    }

    // Local Client Destinations
    fn add_local_client_dest(
        &mut self,
        iface_id: usize,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
    ) -> bool {
        self.local_client_dest_map
            .insert_if_absent((iface_id, dest_hash), ())
    }

    fn remove_local_client_dests(&mut self, iface_id: usize) {
        self.local_client_dest_map
            .retain(|(i, _), _| *i != iface_id);
    }

    // Local Client Known Destinations
    fn set_local_client_known_dest(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        last_seen_ms: u64,
    ) {
        self.local_client_known_dests
            .insert(dest_hash, last_seen_ms);
    }

    fn local_client_known_dest_hashes(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        sorted(self.local_client_known_dests.keys())
    }

    fn has_local_client_known_dest(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        self.local_client_known_dests.contains_key(dest_hash)
    }

    fn expire_local_client_known_dests(&mut self, now_ms: u64, expiry_ms: u64) -> usize {
        // As in `expire_path_requests`: the oldest entry has the oldest stamp.
        self.local_client_known_dests
            .pop_oldest_while(|_, last_seen| now_ms.saturating_sub(*last_seen) >= expiry_ms)
            .count()
    }

    // Discovery Path Requests
    fn set_discovery_path_request(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        requesting_interface: usize,
        timeout_ms: u64,
    ) {
        // Only store first request (`discovery_path_requests`, Transport.py:3016-3017)
        self.discovery_path_requests
            .insert_if_absent(dest_hash, (requesting_interface, timeout_ms));
    }

    fn get_discovery_path_request(
        &self,
        dest_hash: &[u8; TRUNCATED_HASHBYTES],
    ) -> Option<(usize, u64)> {
        self.discovery_path_requests.get(dest_hash).copied()
    }

    fn remove_discovery_path_request(&mut self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) {
        self.discovery_path_requests.remove(dest_hash);
    }

    fn expire_discovery_path_requests(&mut self, now_ms: u64) -> usize {
        let before = self.discovery_path_requests.len();
        self.discovery_path_requests
            .retain(|_, (_, timeout)| *timeout > now_ms);
        before - self.discovery_path_requests.len()
    }

    fn discovery_path_request_dest_hashes(&self) -> Vec<[u8; TRUNCATED_HASHBYTES]> {
        self.look_at(self.discovery_path_requests.len());
        sorted(self.discovery_path_requests.keys())
    }

    fn discovery_path_request_count(&self) -> usize {
        self.discovery_path_requests.len()
    }

    // Sender-Side Ratchet Keys
    fn store_dest_ratchet_keys(
        &mut self,
        dest_hash: [u8; TRUNCATED_HASHBYTES],
        serialized: Vec<u8>,
    ) {
        self.dest_ratchet_keys.insert(dest_hash, serialized);
    }

    fn load_dest_ratchet_keys(&self, dest_hash: &[u8; TRUNCATED_HASHBYTES]) -> Option<Vec<u8>> {
        self.dest_ratchet_keys.get(dest_hash).cloned()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::destination::DestinationHash;
    use alloc::vec;
    use proptest::prelude::*;

    /// Audit of 1939: `clear_all` empties what it clears. Six collections of
    /// different kinds get one entry each, the census sees them, and after
    /// `clear_all` every collection the census reports is empty.
    #[test]
    fn clear_all_empties_every_collection() {
        let mut s = MemoryStorage::with_defaults();
        let key = [0x11u8; TRUNCATED_HASHBYTES];
        s.add_packet_hash([0x22; 32]);
        s.set_announce_cache(key, vec![1, 2, 3]);
        s.set_identity(key, Identity::generate(&mut rand_core::OsRng));
        s.remember_known_ratchet(key, [0x33; RATCHET_SIZE], 1);
        s.store_dest_ratchet_keys(key, vec![4, 5]);
        s.retain_known_dest(&key);

        let filled = |s: &MemoryStorage| -> Vec<&'static str> {
            s.collection_counts()
                .into_iter()
                .filter(|c| c.entries > 0)
                .map(|c| c.name)
                .collect()
        };
        let before = filled(&s);
        assert!(
            before.len() >= 6,
            "positive control: six collections hold an entry, got {before:?}"
        );

        s.clear_all();
        assert_eq!(
            filled(&s),
            Vec::<&str>::new(),
            "clear_all left entries behind"
        );
    }

    /// Codeberg #174: the census and the struct agree, in both directions.
    ///
    /// Rust has no reflection, so the binding is the source text of this very
    /// file: a collection field added without a counter fails here rather
    /// than quietly going unreported. That failure mode is not hypothetical —
    /// `known_dest_use` (Codeberg #84) was added to this struct and to
    /// nothing that reports it, and stayed invisible until a soak node's
    /// memory had to be attributed.
    #[test]
    fn collection_counts_names_every_collection_field() {
        let fields = crate::storage_census::collection_fields(
            include_str!("memory_storage.rs"),
            "MemoryStorage",
        )
        .expect("MemoryStorage is declared in this file");
        assert!(
            fields.len() > 10,
            "the parse found only {fields:?}, which cannot be this struct"
        );

        let storage = MemoryStorage::with_defaults();
        let counted: Vec<&str> = storage.collection_counts().iter().map(|c| c.name).collect();

        for field in &fields {
            assert!(
                counted.contains(&field.as_str()),
                "MemoryStorage.{field} is a collection that collection_counts() does not report"
            );
        }
        for name in &counted {
            assert!(
                fields.iter().any(|f| f == name),
                "collection_counts() reports {name}, which is not a collection field"
            );
        }
        assert_eq!(
            counted.len(),
            fields.len(),
            "one row per collection, no duplicates: {counted:?} vs {fields:?}"
        );
    }

    /// The text dump is the other surface that enumerates these collections
    /// by hand, and it is the one that already drifted. Bind it to the same
    /// list so it cannot drift again separately.
    #[test]
    fn diagnostic_dump_names_every_collection_field() {
        let storage = MemoryStorage::with_defaults();
        let (dump, _) = storage.diagnostic_dump();
        for row in storage.collection_counts() {
            assert!(
                dump.contains(row.name),
                "diagnostic_dump() does not mention {}",
                row.name
            );
        }
    }

    /// A count without its ceiling does not say how close to full a table is.
    /// Every collection reports the ceiling it is actually held to, and the
    /// two dedup generations report half the hash cap, because half is what
    /// either generation is held to across a rotation.
    #[test]
    fn collection_counts_carry_the_configured_ceilings() {
        let storage = MemoryStorage::with_caps(TableCaps {
            packet_hash_cap: 10,
            identity_cap: 7,
            ..TableCaps::desktop()
        });
        let cap = |name: &str| {
            storage
                .collection_counts()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must be reported"))
                .capacity
        };
        // Half the cap: that is the size at which a generation rotates.
        assert_eq!(cap("packet_cache"), Some(5));
        assert_eq!(cap("packet_cache_prev"), Some(5));
        assert_eq!(cap("known_identities"), Some(7));
        assert_eq!(cap("path_request_tags"), Some(MAX_PATH_REQUEST_TAGS));
        assert_eq!(cap("path_table"), Some(TableCaps::desktop().path_cap));
        assert_eq!(
            cap("announce_cache"),
            Some(TableCaps::desktop().destination_cap)
        );
    }

    /// The rotation is the event worth seeing, and a sum of the two
    /// generations hides it: the total barely moves across a rotation while
    /// one generation is freed whole. Reported separately, the step is
    /// visible.
    #[test]
    fn the_two_dedup_generations_are_counted_separately() {
        let mut storage = MemoryStorage::with_caps(TableCaps {
            packet_hash_cap: 10,
            ..TableCaps::desktop()
        });
        let count = |s: &MemoryStorage, name: &str| {
            s.collection_counts()
                .into_iter()
                .find(|c| c.name == name)
                .unwrap_or_else(|| panic!("{name} must be reported"))
                .entries
        };
        let add = |storage: &mut MemoryStorage, i: u8| {
            let mut hash = [0u8; 32];
            hash[0] = i;
            storage.add_packet_hash(hash);
        };

        for i in 0..5u8 {
            add(&mut storage, i);
        }
        assert_eq!(count(&storage, "packet_cache"), 5);
        assert_eq!(count(&storage, "packet_cache_prev"), 0);

        // The sixth hash crosses the threshold: the generation is handed to
        // prev whole and a fresh empty one takes its place.
        add(&mut storage, 5);
        assert_eq!(count(&storage, "packet_cache"), 0);
        assert_eq!(count(&storage, "packet_cache_prev"), 6);

        // Fill the new generation to the threshold again. Now the rotation
        // FREES the six hashes in prev, and this is the shape a sawtooth in
        // the resident set has: the sum falls by a whole generation at once.
        for i in 6..11u8 {
            add(&mut storage, i);
        }
        let sum_before = count(&storage, "packet_cache") + count(&storage, "packet_cache_prev");
        assert_eq!(sum_before, 11);
        add(&mut storage, 11);
        assert_eq!(count(&storage, "packet_cache"), 0);
        assert_eq!(count(&storage, "packet_cache_prev"), 6);
    }

    /// A map of sets costs what its inner sets hold, not what its outer map
    /// holds, so that is what the count states.
    #[test]
    fn local_client_dest_map_counts_destinations_not_interfaces() {
        let mut storage = MemoryStorage::with_defaults();
        for (iface, dest) in [(0usize, 1u8), (0, 2), (1, 3)] {
            storage.add_local_client_dest(iface, [dest; TRUNCATED_HASHBYTES]);
        }
        let row = storage
            .collection_counts()
            .into_iter()
            .find(|c| c.name == "local_client_dest_map")
            .expect("local_client_dest_map must be reported");
        assert_eq!(row.entries, 3);
    }

    #[test]
    fn test_packet_hash_dedup() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0x42u8; 32];
        assert!(!s.has_packet_hash(&hash));
        s.add_packet_hash(hash);
        assert!(s.has_packet_hash(&hash));
    }

    #[test]
    fn test_packet_hash_rotation() {
        let mut s = MemoryStorage::with_caps(TableCaps {
            packet_hash_cap: 10,
            ..TableCaps::desktop()
        });
        // Add 6 hashes (exceeds half of 10 = 5), triggers rotation
        for i in 0..6u8 {
            let mut hash = [0u8; 32];
            hash[0] = i;
            s.add_packet_hash(hash);
        }
        // First 5 hashes should be in prev, hash[5] in current
        let mut hash0 = [0u8; 32];
        hash0[0] = 0;
        assert!(s.has_packet_hash(&hash0)); // in prev

        let mut hash5 = [0u8; 32];
        hash5[0] = 5;
        assert!(s.has_packet_hash(&hash5)); // in current
    }

    #[test]
    fn test_path_operations() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0x01u8; TRUNCATED_HASHBYTES];
        assert!(s.get_path(&hash).is_none());
        assert_eq!(s.path_count(), 0);

        s.set_path(
            hash,
            PathEntry {
                hops: 2,
                expires_ms: 5000,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        assert_eq!(s.path_count(), 1);
        assert_eq!(s.get_path(&hash).unwrap().hops, 2);
        assert!(s.has_path(&hash));

        let removed = s.remove_path(&hash);
        assert!(removed.is_some());
        assert_eq!(s.path_count(), 0);
    }

    #[test]
    fn test_path_expiry() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];

        s.set_path(
            h1,
            PathEntry {
                hops: 0,
                expires_ms: 1000,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        s.set_path(
            h2,
            PathEntry {
                hops: 0,
                expires_ms: 5000,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        assert_eq!(s.earliest_path_expiry(), Some(1000));

        let expired = s.expire_paths(2000);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0], h1);
        assert_eq!(s.path_count(), 1);
    }

    #[test]
    fn test_reverse_table() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0x01u8; TRUNCATED_HASHBYTES];

        s.set_reverse(
            hash,
            ReverseEntry {
                timestamp_ms: 1000,
                receiving_interface_index: 0,
                outbound_interface_index: 1,
                received_peer: ReverseEntry::NO_PEER,
            },
        );
        assert!(s.get_reverse(&hash).is_some());
        assert_eq!(s.get_reverse(&hash).unwrap().receiving_interface_index, 0);

        let count = s.expire_reverses(2000, 500);
        assert_eq!(count, 1);
        assert!(s.get_reverse(&hash).is_none());
    }

    /// #715: the pending departures are held to their ceiling; the one that
    /// reaches it culls them all in a single walk.
    #[test]
    fn departures_at_the_ceiling_cull_in_one_walk() {
        let mut s = MemoryStorage::with_defaults();
        for i in 0..DEPARTED_REVERSE_IFACES_CAP as u32 {
            s.set_reverse(
                [i as u8; TRUNCATED_HASHBYTES],
                ReverseEntry {
                    timestamp_ms: 1000,
                    receiving_interface_index: i as usize + 2,
                    outbound_interface_index: 1,
                    received_peer: ReverseEntry::NO_PEER,
                },
            );
        }
        let before = s.reverse_sweeps;
        for i in 0..DEPARTED_REVERSE_IFACES_CAP {
            s.remove_reverse_entries_for_interface(i + 2);
        }
        assert_eq!(s.reverse_sweeps - before, 1);
        assert!(s.departed_reverse_ifaces.is_empty());
        assert_eq!(s.reverse_table.len(), 0);
    }

    /// #715: an index that went down and is in use again before the cull
    /// keeps the entries recorded for its new connection; only the old
    /// connection's entries go.
    #[test]
    fn reused_interface_index_keeps_its_new_reverse_entries() {
        let mut s = MemoryStorage::with_defaults();
        let entry = |recv: usize| ReverseEntry {
            timestamp_ms: 1000,
            receiving_interface_index: recv,
            outbound_interface_index: 1,
            received_peer: ReverseEntry::NO_PEER,
        };
        let old = [0x01; TRUNCATED_HASHBYTES];
        let new = [0x02; TRUNCATED_HASHBYTES];
        s.set_reverse(old, entry(5));
        s.remove_reverse_entries_for_interface(5);
        assert!(
            s.get_reverse(&old).is_none(),
            "departed entry stops counting at once"
        );

        s.set_reverse(new, entry(5));
        s.expire_reverses(1000, 500);

        assert!(
            s.get_reverse(&old).is_none(),
            "the old connection's entry is culled"
        );
        assert!(
            s.get_reverse(&new).is_some(),
            "the new connection's entry survives the cull"
        );
        assert_eq!(s.reverse_entries().len(), 1);
        assert_eq!(
            s.reverse_table.len(),
            1,
            "the old entry left the table itself"
        );
    }

    #[test]
    fn test_receipt_operations() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0x01u8; TRUNCATED_HASHBYTES];
        let receipt = PacketReceipt::new([0x42u8; 32], DestinationHash::new(hash), 1000);

        s.set_receipt(hash, receipt);
        assert!(s.get_receipt(&hash).is_some());
        assert_eq!(s.earliest_receipt_deadline(), Some(1000 + 30_000));

        let expired = s.expire_receipts(50_000);
        assert_eq!(expired.len(), 1);
    }

    #[test]
    fn delivered_receipts_are_reaped_after_the_retention_window() {
        // Codeberg #275: a proved send used to leak its receipt forever. Store
        // several delivered receipts, advance the clock past the retention
        // window, and the table must be empty with no spurious timeout events.
        let mut s = MemoryStorage::with_defaults();
        let sent_at = 1_000u64;
        let mut hashes = Vec::new();
        for i in 0..8u8 {
            let hash = [i; TRUNCATED_HASHBYTES];
            let mut receipt = PacketReceipt::new([i; 32], DestinationHash::new(hash), sent_at);
            receipt.set_delivered();
            s.set_receipt(hash, receipt);
            hashes.push(hash);
        }

        // Still inside the window: nothing reaped yet.
        let inside = sent_at + crate::constants::DATA_RECEIPT_TIMEOUT_MS;
        assert!(s.expire_receipts(inside).is_empty());
        assert!(hashes.iter().all(|h| s.get_receipt(h).is_some()));

        // Past timeout + retention: all gone, and no timeout events emitted
        // (they were delivered, not timed out).
        let after = sent_at
            + crate::constants::DATA_RECEIPT_TIMEOUT_MS
            + crate::constants::RECEIPT_RETENTION_MS
            + 1;
        let timed_out = s.expire_receipts(after);
        assert!(
            timed_out.is_empty(),
            "delivered receipts must not surface as timeouts"
        );
        assert!(
            hashes.iter().all(|h| s.get_receipt(h).is_none()),
            "every delivered receipt must be reaped"
        );
    }

    #[test]
    fn test_path_request_tag_dedup() {
        let mut s = MemoryStorage::with_defaults();
        let tag = [0x42u8; 32];
        assert!(!s.check_path_request_tag(&tag)); // first time: not duplicate
        assert!(s.check_path_request_tag(&tag)); // second time: duplicate
    }

    /// The oldest tag makes room for a new one, however lately it was seen.
    #[test]
    fn a_path_request_tag_seen_again_keeps_its_place() {
        let mut s = MemoryStorage::with_defaults();
        let tag = |n: usize| {
            let mut tag = [0; 32];
            tag[..8].copy_from_slice(&(n as u64).to_le_bytes());
            tag
        };
        for n in 0..MAX_PATH_REQUEST_TAGS {
            assert!(!s.check_path_request_tag(&tag(n)));
        }
        assert!(s.check_path_request_tag(&tag(0)));
        assert!(!s.check_path_request_tag(&tag(MAX_PATH_REQUEST_TAGS)));
        assert_eq!(s.path_request_tag_count(), MAX_PATH_REQUEST_TAGS);
        assert!(s.check_path_request_tag(&tag(1)));
        assert!(!s.check_path_request_tag(&tag(0)), "the oldest one went");
    }

    #[test]
    fn test_known_identities_cap() {
        let mut s = MemoryStorage::with_caps(TableCaps {
            identity_cap: 2,
            ..TableCaps::desktop()
        });
        let id1 = Identity::generate(&mut rand_core::OsRng);
        let id2 = Identity::generate(&mut rand_core::OsRng);
        let id3 = Identity::generate(&mut rand_core::OsRng);

        s.set_identity([0x01; TRUNCATED_HASHBYTES], id1);
        s.set_identity([0x02; TRUNCATED_HASHBYTES], id2);
        assert_eq!(s.known_identities.len(), 2);

        // Third should evict first
        s.set_identity([0x03; TRUNCATED_HASHBYTES], id3);
        assert_eq!(s.known_identities.len(), 2);
        assert!(s.get_identity(&[0x01; TRUNCATED_HASHBYTES]).is_none());
    }

    #[test]
    fn test_known_ratchet_store_get() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0xaa; TRUNCATED_HASHBYTES];
        let ratchet = [0xbb; RATCHET_SIZE];

        assert!(s.get_known_ratchet(&hash).is_none());
        assert_eq!(s.known_ratchet_count(), 0);

        s.remember_known_ratchet(hash, ratchet, 1000);
        assert_eq!(s.get_known_ratchet(&hash), Some(ratchet));
        assert_eq!(s.known_ratchet_count(), 1);

        // Update replaces
        let ratchet2 = [0xcc; RATCHET_SIZE];
        s.remember_known_ratchet(hash, ratchet2, 2000);
        assert_eq!(s.get_known_ratchet(&hash), Some(ratchet2));
        assert_eq!(s.known_ratchet_count(), 1);
    }

    #[test]
    fn test_known_ratchet_expire() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01; TRUNCATED_HASHBYTES];
        let h2 = [0x02; TRUNCATED_HASHBYTES];
        let ratchet = [0xaa; RATCHET_SIZE];

        s.remember_known_ratchet(h1, ratchet, 1000);
        s.remember_known_ratchet(h2, ratchet, 5000);

        // Expire with threshold: h1 is 4000ms old, h2 is 0ms old
        let removed = s.expire_known_ratchets(5000, 3000);
        assert_eq!(removed, 1);
        assert!(s.get_known_ratchet(&h1).is_none());
        assert!(s.get_known_ratchet(&h2).is_some());
    }

    #[test]
    fn test_known_ratchet_iter() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01; TRUNCATED_HASHBYTES];
        let h2 = [0x02; TRUNCATED_HASHBYTES];
        let r1 = [0xaa; RATCHET_SIZE];
        let r2 = [0xbb; RATCHET_SIZE];

        s.remember_known_ratchet(h1, r1, 1000);
        s.remember_known_ratchet(h2, r2, 2000);

        let entries: alloc::vec::Vec<_> = s.known_ratchet_iter().collect();
        assert_eq!(entries.len(), 2);
        // Oldest first
        assert_eq!(entries[0].0, &h1);
        assert_eq!(entries[0].1, &(r1, 1000));
        assert_eq!(entries[1].0, &h2);
        assert_eq!(entries[1].1, &(r2, 2000));
    }

    /// +ciris (leviculum#124): the tables hold their entries by age, but what
    /// a caller is handed runs by key, whatever order the entries came in.
    #[test]
    fn every_listing_runs_in_key_order() {
        let mut s = MemoryStorage::with_defaults();
        let keys = [[5; 16], [1; 16], [4; 16], [2; 16], [3; 16]];
        let sorted = [[1; 16], [2; 16], [3; 16], [4; 16], [5; 16]];
        fn keys_of<V>(rows: Vec<([u8; 16], V)>) -> Vec<[u8; 16]> {
            rows.into_iter().map(|(key, _)| key).collect()
        }
        let path = |interface_index| PathEntry {
            hops: 1,
            expires_ms: 10,
            interface_index,
            random_blobs: Vec::new(),
            next_hop: None,
            via_peer: None,
        };
        let link = |key| LinkEntry {
            timestamp_ms: 0,
            next_hop_interface_index: 0,
            remaining_hops: 1,
            received_interface_index: 0,
            hops: 1,
            validated: false,
            proof_timeout_ms: 10,
            destination_hash: key,
            peer_signing_key: None,
            received_peer: None,
            next_hop_peer: None,
        };
        for key in keys {
            s.set_path(key, path(0));
            s.set_announce_rate(
                key,
                AnnounceRateEntry {
                    last_ms: 0,
                    rate_violations: 0,
                    blocked_until_ms: 0,
                },
            );
            s.set_reverse(
                key,
                ReverseEntry {
                    timestamp_ms: 0,
                    receiving_interface_index: 0,
                    outbound_interface_index: 0,
                    received_peer: ReverseEntry::NO_PEER,
                },
            );
            s.set_link_entry(key, link(key));
            s.set_announce(
                key,
                AnnounceEntry {
                    timestamp_ms: 0,
                    hops: 1,
                    retries: 0,
                    retransmit_at_ms: None,
                    raw_packet: Vec::new(),
                    receiving_interface_index: 0,
                    target_interface: None,
                    local_rebroadcasts: 0,
                    block_rebroadcasts: false,
                },
            );
            s.set_announce_cache(key, Vec::new());
            s.set_local_client_known_dest(key, 0);
            s.set_discovery_path_request(key, 0, 10);
            s.set_receipt(
                key,
                PacketReceipt::new([key[0]; 32], DestinationHash::new(key), 0),
            );
        }
        assert_eq!(keys_of(s.path_entries()), sorted);
        assert_eq!(keys_of(s.announce_rate_entries()), sorted);
        assert_eq!(keys_of(s.reverse_entries()), sorted);
        assert_eq!(keys_of(s.link_entries()), sorted);
        assert_eq!(s.announce_keys(), sorted);
        assert_eq!(s.announce_cache_keys(), sorted);
        assert_eq!(s.local_client_known_dest_hashes(), sorted);
        assert_eq!(s.discovery_path_request_dest_hashes(), sorted);

        // And so do the sweeps that report what they dropped.
        assert_eq!(keys_of(s.expire_link_entries(11, 0)), sorted);
        for key in keys {
            s.set_link_entry(key, link(key));
        }
        assert_eq!(keys_of(s.remove_link_entries_for_interface(0)), sorted);
        assert_eq!(s.expire_paths(11), sorted);
        for key in keys {
            s.set_path(key, path(7));
        }
        assert_eq!(s.remove_paths_for_interface(7), sorted);
        let timed_out = s.expire_receipts(u64::MAX);
        let timed_out: Vec<_> = timed_out.iter().map(|r| r.truncated_hash).collect();
        assert_eq!(timed_out, sorted);
    }

    #[test]
    fn test_local_client_dest_add_remove() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0xaa; TRUNCATED_HASHBYTES];

        assert!(!s.has_local_client_dest(0, &hash));
        assert!(s.add_local_client_dest(0, hash)); // first insert returns true
        assert!(!s.add_local_client_dest(0, hash)); // duplicate returns false
        assert!(s.has_local_client_dest(0, &hash));
        assert!(!s.has_local_client_dest(1, &hash)); // different iface

        s.remove_local_client_dests(0);
        assert!(!s.has_local_client_dest(0, &hash));
    }

    #[test]
    fn test_local_client_known_dest_expire() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01; TRUNCATED_HASHBYTES];
        let h2 = [0x02; TRUNCATED_HASHBYTES];

        s.set_local_client_known_dest(h1, 1000);
        s.set_local_client_known_dest(h2, 5000);
        assert!(s.has_local_client_known_dest(&h1));
        assert_eq!(s.local_client_known_dest_hashes().len(), 2);

        let removed = s.expire_local_client_known_dests(5000, 3000);
        assert_eq!(removed, 1);
        assert!(!s.has_local_client_known_dest(&h1));
        assert!(s.has_local_client_known_dest(&h2));
    }

    proptest! {
        #![proptest_config(ProptestConfig {
            cases: 256,
            failure_persistence: None,
            ..ProptestConfig::default()
        })]

        /// +ciris (leviculum#124): three sweeps look at the oldest entries
        /// and no further. They drop what a walk over the whole table would.
        #[test]
        fn a_sweep_of_the_oldest_entries_drops_all_that_expired(
            steps in prop::collection::vec((0u8..6, any::<bool>(), 0u64..5), 1..60),
        ) {
            const MAX_AGE: u64 = 10;
            let hash = |key: usize| [key as u8; TRUNCATED_HASHBYTES];
            let mut s = MemoryStorage::with_defaults();
            let mut written_at = [None; 6];
            let mut now = 100;
            for (key, sweep, later) in steps {
                now += later;
                if !sweep {
                    let key = usize::from(key);
                    s.set_path_request_time(hash(key), now);
                    s.set_local_client_known_dest(hash(key), now);
                    s.set_reverse(
                        hash(key),
                        ReverseEntry {
                            timestamp_ms: now,
                            receiving_interface_index: 0,
                            outbound_interface_index: 1,
                            received_peer: ReverseEntry::NO_PEER,
                        },
                    );
                    written_at[key] = Some(now);
                    continue;
                }
                let mut expired = 0;
                for at in &mut written_at {
                    if at.is_some_and(|at| now - at >= MAX_AGE) {
                        *at = None;
                        expired += 1;
                    }
                }
                s.expire_path_requests(now, MAX_AGE);
                prop_assert_eq!(s.expire_local_client_known_dests(now, MAX_AGE), expired);
                // This one keeps an entry that is exactly as old as its limit.
                prop_assert_eq!(s.expire_reverses(now, MAX_AGE - 1), expired);
                for (key, at) in written_at.iter().enumerate() {
                    prop_assert_eq!(s.get_path_request_time(&hash(key)), *at);
                    prop_assert_eq!(s.has_local_client_known_dest(&hash(key)), at.is_some());
                    prop_assert_eq!(s.get_reverse(&hash(key)).map(|e| e.timestamp_ms), *at);
                }
            }
        }
    }

    #[test]
    fn test_dest_ratchet_keys_store_load() {
        let mut s = MemoryStorage::with_defaults();
        let hash = [0xaa; TRUNCATED_HASHBYTES];

        assert!(s.load_dest_ratchet_keys(&hash).is_none());

        let data = vec![1, 2, 3, 4, 5];
        s.store_dest_ratchet_keys(hash, data.clone());
        assert_eq!(s.load_dest_ratchet_keys(&hash), Some(data));
    }

    #[test]
    fn test_link_entry_expire() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];

        s.set_link_entry(
            h1,
            LinkEntry {
                timestamp_ms: 1000,
                next_hop_interface_index: 0,
                remaining_hops: 1,
                received_interface_index: 1,
                hops: 1,
                validated: true,
                proof_timeout_ms: 0,
                destination_hash: [0u8; TRUNCATED_HASHBYTES],
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );

        // Not expired yet
        let expired = s.expire_link_entries(2000, 5000);
        assert!(expired.is_empty());

        // Expired
        let expired = s.expire_link_entries(10_000, 5000);
        assert_eq!(expired.len(), 1);
    }

    /// The announce times live in the rate entry's slot: a rate update
    /// keeps them, the list is capped at `MAX_RATE_TIMESTAMPS`, nothing is
    /// recorded for a destination without an entry, and the stale-metadata
    /// sweep takes them with the entry.
    #[test]
    fn announce_rate_timestamps_ride_with_their_entry() {
        let mut s = MemoryStorage::with_defaults();
        let h = [0x42u8; TRUNCATED_HASHBYTES];
        let entry = AnnounceRateEntry {
            last_ms: 1,
            rate_violations: 0,
            blocked_until_ms: 0,
        };

        s.record_announce_rate_timestamp(&h, 5);
        assert!(s.announce_rate_timestamps(&h).is_empty());

        s.set_announce_rate(h, entry);
        for t in 0..(MAX_RATE_TIMESTAMPS as u64 + 3) {
            s.record_announce_rate_timestamp(&h, t);
        }
        s.set_announce_rate(
            h,
            AnnounceRateEntry {
                rate_violations: 2,
                ..entry
            },
        );
        let expected: Vec<u64> = (3..MAX_RATE_TIMESTAMPS as u64 + 3).collect();
        assert_eq!(s.announce_rate_timestamps(&h), expected);
        assert_eq!(s.get_announce_rate(&h).unwrap().rate_violations, 2);

        // No path for `h`, so the sweep drops the entry and its times.
        s.clean_stale_path_metadata();
        assert!(s.get_announce_rate(&h).is_none());
        s.set_announce_rate(h, entry);
        assert!(s.announce_rate_timestamps(&h).is_empty());
    }

    #[test]
    fn test_clean_stale_path_metadata() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];

        // h1 has a path, h2 does not
        s.set_path(
            h1,
            PathEntry {
                hops: 0,
                expires_ms: u64::MAX,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );

        s.set_path_state(h1, PathState::Responsive);
        s.set_path_state(h2, PathState::Unresponsive); // stale
        s.set_announce_rate(
            h2,
            AnnounceRateEntry {
                last_ms: 0,
                rate_violations: 0,
                blocked_until_ms: 0,
            },
        ); // stale

        s.set_announce_cache(h1, vec![0xAA; 20]);
        s.set_announce_cache(h2, vec![0xBB; 20]);

        s.clean_stale_path_metadata();
        assert!(s.get_path_state(&h1).is_some());
        assert!(s.get_path_state(&h2).is_none());
        assert!(s.get_announce_rate(&h2).is_none());
        // clean_stale_path_metadata does NOT touch announce_cache
        assert!(s.get_announce_cache(&h1).is_some());
        assert!(s.get_announce_cache(&h2).is_some());

        // clean_announce_cache removes entries with no path AND not local
        let h3 = [0x03u8; TRUNCATED_HASHBYTES];
        s.set_announce_cache(h3, vec![0xCC; 20]);
        let mut local = BTreeSet::new();
        local.insert(h2); // h2 is "local" — no path but should survive
        s.clean_announce_cache(&local, 0);
        assert!(s.get_announce_cache(&h1).is_some(), "has path → kept");
        assert!(s.get_announce_cache(&h2).is_some(), "local dest → kept");
        assert!(
            s.get_announce_cache(&h3).is_none(),
            "no path, not local → removed"
        );
    }

    #[test]
    fn a_local_client_keeps_a_fraction_of_the_desktop_tables() {
        let client = TableCaps::local_client();
        let desktop = TableCaps::desktop();
        assert!(client.identity_cap * 10 < desktop.identity_cap);
        assert!(client.destination_cap * 10 < desktop.destination_cap);
        assert!(client.path_cap * 10 < desktop.path_cap);
        assert_eq!(desktop.at_most(client), client);
        // A config asking for less than the client profile keeps its own.
        let tiny = TableCaps {
            identity_cap: 7,
            ..TableCaps::compact()
        };
        assert_eq!(tiny.at_most(client).identity_cap, 7);
        assert_eq!(
            tiny.at_most(client).packet_hash_cap,
            client.packet_hash_cap.min(tiny.packet_hash_cap)
        );
    }

    #[test]
    fn test_default_identity_cap() {
        assert_eq!(DEFAULT_IDENTITY_CAP, 50_000);
    }

    // Known-destination cache lifecycle (Codeberg #84).
    #[test]
    fn test_retain_survives_clean_announce_cache() {
        let mut s = MemoryStorage::with_defaults();
        let pinned = [0x01u8; TRUNCATED_HASHBYTES];
        let plain = [0x02u8; TRUNCATED_HASHBYTES];
        s.set_announce_cache(pinned, vec![0xAA; 20]);
        s.set_announce_cache(plain, vec![0xBB; 20]);

        // Retain only takes effect for a known destination.
        assert!(s.retain_known_dest(&pinned), "known dest → retained");
        assert!(
            !s.retain_known_dest(&[0x09u8; TRUNCATED_HASHBYTES]),
            "unknown dest → not retained"
        );
        assert!(s.is_known_dest_retained(&pinned));

        // Neither has a path nor is local, and neither has ever been used:
        // only the pinned one survives.
        let empty = BTreeSet::new();
        s.clean_announce_cache(&empty, 0);
        assert!(
            s.get_announce_cache(&pinned).is_some(),
            "retained → survives cache pressure"
        );
        assert!(
            s.get_announce_cache(&plain).is_none(),
            "non-retained, never used, no path, not local → evicted (negative guard)"
        );
        // Use-state for the evicted entry is reaped; the pin persists.
        assert!(s.is_known_dest_retained(&pinned));

        // Unretain lifts the pin and leaves a recency stamp behind, exactly
        // as Python's `_unretain_destination_data` writes `time.time()`
        // (Identity.py:286-292). The entry is therefore not evicted next
        // sweep — it ages out against the used linger.
        assert!(s.unretain_known_dest(&pinned, 5_000));
        assert!(!s.is_known_dest_retained(&pinned));
        assert_eq!(s.known_dest_last_used(&pinned), Some(5_000));
        s.clean_announce_cache(&empty, 5_000);
        assert!(
            s.get_announce_cache(&pinned).is_some(),
            "unretain leaves a fresh use stamp → still kept"
        );
        s.clean_announce_cache(&empty, 5_000 + KNOWN_DEST_USED_LINGER_MS + 1);
        assert!(
            s.get_announce_cache(&pinned).is_none(),
            "past the used linger → evicted normally"
        );
    }

    #[test]
    fn test_used_touches_recency_and_skips_retained() {
        let mut s = MemoryStorage::with_defaults();
        let dest = [0x03u8; TRUNCATED_HASHBYTES];

        // Unknown destination: used reports false, no recency recorded.
        assert!(!s.used_known_dest(&dest, 1_000));
        assert_eq!(s.known_dest_last_used(&dest), None);

        // Known destination: used is a recency touch (Python >0).
        s.set_announce_cache(dest, vec![0xCC; 20]);
        assert!(s.used_known_dest(&dest, 1_000));
        assert_eq!(s.known_dest_last_used(&dest), Some(1_000));
        assert!(s.used_known_dest(&dest, 2_000));
        assert_eq!(s.known_dest_last_used(&dest), Some(2_000));

        // Once retained, used leaves the pin intact and reports false
        // (Python skips use-state < 0).
        assert!(s.retain_known_dest(&dest));
        assert!(!s.used_known_dest(&dest, 3_000));
        assert!(s.is_known_dest_retained(&dest));
        assert_eq!(
            s.known_dest_last_used(&dest),
            None,
            "retained entry exposes no recency timestamp"
        );
    }

    #[test]
    fn test_retained_survives_even_without_path_or_local() {
        // Explicit negative-vs-positive contrast in a single clean pass.
        let mut s = MemoryStorage::with_defaults();
        let a = [0x0Au8; TRUNCATED_HASHBYTES];
        let b = [0x0Bu8; TRUNCATED_HASHBYTES];
        let c = [0x0Cu8; TRUNCATED_HASHBYTES];
        s.set_announce_cache(a, vec![1; 8]);
        s.set_announce_cache(b, vec![2; 8]);
        s.set_announce_cache(c, vec![3; 8]);

        s.retain_known_dest(&b);
        s.used_known_dest(&c, 100); // touched but not pinned

        s.clean_announce_cache(&BTreeSet::new(), 100);
        assert!(s.get_announce_cache(&a).is_none(), "never used → evicted");
        assert!(s.get_announce_cache(&b).is_some(), "retained → kept");
        assert!(
            s.get_announce_cache(&c).is_some(),
            "recency-touched inside the linger → kept (Identity.py:350-352)"
        );

        // The touched entry is kept, not pinned: past the linger it goes, and
        // the pinned one still does not (Identity.py:344-346).
        s.clean_announce_cache(&BTreeSet::new(), 100 + KNOWN_DEST_USED_LINGER_MS + 1);
        assert!(
            s.get_announce_cache(&b).is_some(),
            "retained → kept forever"
        );
        assert!(
            s.get_announce_cache(&c).is_none(),
            "recency-touched past the linger → evicted"
        );
    }

    // Announce table operations
    #[test]
    fn test_announce_table_operations() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];

        // Initially empty
        assert!(s.get_announce(&h1).is_none());
        assert!(s.announce_keys().is_empty());

        // Set and get
        s.set_announce(
            h1,
            AnnounceEntry {
                timestamp_ms: 1000,
                hops: 2,
                retries: 0,
                retransmit_at_ms: Some(2000),
                raw_packet: [0xAA; 10].to_vec(),
                receiving_interface_index: 0,
                target_interface: None,
                local_rebroadcasts: 0,
                block_rebroadcasts: false,
            },
        );
        assert_eq!(s.get_announce(&h1).unwrap().hops, 2);

        // Mutable access
        s.get_announce_mut(&h1).unwrap().retries = 3;
        assert_eq!(s.get_announce(&h1).unwrap().retries, 3);

        // Second entry and keys
        s.set_announce(
            h2,
            AnnounceEntry {
                timestamp_ms: 2000,
                hops: 1,
                retries: 0,
                retransmit_at_ms: None,
                raw_packet: [0xBB; 5].to_vec(),
                receiving_interface_index: 1,
                target_interface: None,
                local_rebroadcasts: 0,
                block_rebroadcasts: true,
            },
        );
        let keys = s.announce_keys();
        assert_eq!(keys.len(), 2);
        assert!(keys.contains(&h1));
        assert!(keys.contains(&h2));

        // Remove
        let removed = s.remove_announce(&h1);
        assert!(removed.is_some());
        assert_eq!(removed.unwrap().hops, 2);
        assert!(s.get_announce(&h1).is_none());
        assert_eq!(s.announce_keys().len(), 1);

        // Announce cache
        assert!(s.get_announce_cache(&h2).is_none());
        s.set_announce_cache(h2, [0xCC; 20].to_vec());
        assert_eq!(s.get_announce_cache(&h2).unwrap().len(), 20);

        // Announce rate
        assert!(s.get_announce_rate(&h2).is_none());
        s.set_announce_rate(
            h2,
            AnnounceRateEntry {
                last_ms: 500,
                rate_violations: 2,
                blocked_until_ms: 3000,
            },
        );
        let rate = s.get_announce_rate(&h2).unwrap();
        assert_eq!(rate.rate_violations, 2);
        assert_eq!(rate.blocked_until_ms, 3000);
    }

    // earliest_link_deadline
    #[test]
    fn test_earliest_link_deadline() {
        let mut s = MemoryStorage::with_defaults();

        // Empty → None
        assert_eq!(s.earliest_link_deadline(5000), None);

        // Validated entry: deadline = timestamp_ms + link_timeout_ms
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        s.set_link_entry(
            h1,
            LinkEntry {
                timestamp_ms: 1000,
                next_hop_interface_index: 0,
                remaining_hops: 1,
                received_interface_index: 1,
                hops: 1,
                validated: true,
                proof_timeout_ms: 0,
                destination_hash: [0u8; TRUNCATED_HASHBYTES],
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );
        assert_eq!(s.earliest_link_deadline(5000), Some(6000));

        // Unvalidated entry with earlier deadline: uses proof_timeout_ms directly
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];
        s.set_link_entry(
            h2,
            LinkEntry {
                timestamp_ms: 2000,
                next_hop_interface_index: 0,
                remaining_hops: 1,
                received_interface_index: 1,
                hops: 1,
                validated: false,
                proof_timeout_ms: 3000,
                destination_hash: [0u8; TRUNCATED_HASHBYTES],
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );
        // min(6000, 3000) = 3000
        assert_eq!(s.earliest_link_deadline(5000), Some(3000));

        // +ciris (leviculum#48): gone at its deadline and not before, and then
        // the other one's counts.
        assert!(s.expire_link_entries(3000, 5000).is_empty());
        assert_eq!(s.expire_link_entries(3001, 5000).len(), 1);
        assert_eq!(s.earliest_link_deadline(5000), Some(6000));
        // Used again, the live link has its time from then on.
        s.get_link_entry_mut(&h1).unwrap().timestamp_ms = 4000;
        assert_eq!(s.earliest_link_deadline(5000), Some(9000));
        assert!(s.expire_link_entries(9000, 5000).is_empty());
        assert_eq!(s.expire_link_entries(9001, 5000)[0].0, h1);
        assert_eq!(s.earliest_link_deadline(5000), None);
    }

    /// +ciris (leviculum#48): the transport asks for these after every packet,
    /// so the answers are at hand, and a look at every entry comes only when
    /// one may have run out.
    #[test]
    fn deadlines_are_at_hand() {
        let hash = |n: u32| {
            let mut hash = [0; TRUNCATED_HASHBYTES];
            hash[..4].copy_from_slice(&n.to_be_bytes());
            hash
        };
        let path = |expires_ms| PathEntry {
            hops: 1,
            expires_ms,
            interface_index: 0,
            random_blobs: Vec::new(),
            next_hop: None,
            via_peer: None,
        };
        let mut s = MemoryStorage::with_defaults();
        for n in 0..2_000 {
            s.set_path(hash(n), path(10_000 + u64::from(n)));
        }
        assert_eq!(s.earliest_path_expiry(), Some(10_000));
        assert!(s.expire_paths(10_000).is_empty());
        assert_eq!(s.looked_at.take(), 0);

        // Two thousand that run out a millisecond apart: looked at eight times
        // a second, not a thousand times.
        let mut gone = 0;
        let mut now = 10_000;
        while let Some(at) = s.earliest_path_expiry() {
            now = now.max(at) + 1;
            gone += s.expire_paths(now).len();
        }
        assert_eq!(gone, 2_000);
        assert!(
            (12_000..12_200).contains(&now),
            "the last one went at {now}"
        );
        let looked_at = s.looked_at.take();
        assert!(looked_at < 40 * 2_000, "{looked_at}");

        // An announce that is told to go out earlier is found.
        let entry = |retransmit_at_ms| AnnounceEntry {
            timestamp_ms: 0,
            hops: 1,
            retries: 0,
            retransmit_at_ms,
            raw_packet: Vec::new(),
            receiving_interface_index: 0,
            target_interface: None,
            local_rebroadcasts: 0,
            block_rebroadcasts: false,
        };
        s.set_announce(hash(1), entry(Some(700)));
        s.set_announce(hash(2), entry(Some(900)));
        s.set_announce(hash(3), entry(None));
        for now in 0..600 {
            assert_eq!(s.earliest_announce_deadline(now), Some(700));
        }
        assert_eq!(s.looked_at.take(), 0);
        s.get_announce_mut(&hash(2)).unwrap().retransmit_at_ms = Some(650);
        assert_eq!(s.earliest_announce_deadline(600), Some(650));
        s.remove_announce(&hash(2));
        assert_eq!(s.earliest_announce_deadline(600), Some(650), "too early");
        assert_eq!(s.earliest_announce_deadline(650), Some(700), "not for long");
        s.get_announce_mut(&hash(1)).unwrap().retransmit_at_ms = None;
        assert_eq!(s.earliest_announce_deadline(700), None);
    }

    // Unvalidated link entry expiry
    #[test]
    fn test_link_entry_expire_unvalidated() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];

        s.set_link_entry(
            h1,
            LinkEntry {
                timestamp_ms: 1000,
                next_hop_interface_index: 0,
                remaining_hops: 1,
                received_interface_index: 1,
                hops: 1,
                validated: false,
                proof_timeout_ms: 5000,
                destination_hash: [0u8; TRUNCATED_HASHBYTES],
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );

        // now_ms=4000 < proof_timeout_ms=5000 → not expired
        let expired = s.expire_link_entries(4000, 999_999);
        assert!(expired.is_empty());

        // now_ms=6000 > proof_timeout_ms=5000 → expired
        let expired = s.expire_link_entries(6000, 999_999);
        assert_eq!(expired.len(), 1);
        assert_eq!(expired[0].0, h1);
    }

    // remove_link_entries_for_interface
    #[test]
    fn test_remove_link_entries_for_interface() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];
        let h3 = [0x03u8; TRUNCATED_HASHBYTES];

        let make_entry = |recv: usize, next: usize| LinkEntry {
            timestamp_ms: 1000,
            next_hop_interface_index: next,
            remaining_hops: 1,
            received_interface_index: recv,
            hops: 1,
            validated: true,
            proof_timeout_ms: 0,
            destination_hash: [0u8; TRUNCATED_HASHBYTES],
            peer_signing_key: None,
            received_peer: None,
            next_hop_peer: None,
        };

        // h1: received on iface 0, forwarded on iface 1
        s.set_link_entry(h1, make_entry(0, 1));
        // h2: received on iface 1, forwarded on iface 2
        s.set_link_entry(h2, make_entry(1, 2));
        // h3: received on iface 2, forwarded on iface 3
        s.set_link_entry(h3, make_entry(2, 3));

        // Remove all entries involving iface 1 (h1 forwards on 1, h2 received on 1)
        let removed = s.remove_link_entries_for_interface(1);
        assert_eq!(removed.len(), 2);
        assert!(s.get_link_entry(&h1).is_none());
        assert!(s.get_link_entry(&h2).is_none());
        assert!(s.get_link_entry(&h3).is_some());
    }

    // remove_paths_for_interface
    #[test]
    fn test_remove_paths_for_interface() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];
        let h2 = [0x02u8; TRUNCATED_HASHBYTES];
        let h3 = [0x03u8; TRUNCATED_HASHBYTES];

        let make_path = |iface: usize| PathEntry {
            hops: 1,
            expires_ms: u64::MAX,
            interface_index: iface,
            random_blobs: Vec::new(),
            next_hop: None,
            via_peer: None,
        };

        s.set_path(h1, make_path(0));
        s.set_path(h2, make_path(1));
        s.set_path(h3, make_path(1));

        let removed = s.remove_paths_for_interface(1);
        assert_eq!(removed.len(), 2);
        assert!(removed.contains(&h2));
        assert!(removed.contains(&h3));
        assert!(s.get_path(&h1).is_some());
        assert!(s.get_path(&h2).is_none());
        assert!(s.get_path(&h3).is_none());
    }

    // path_request_time get/set
    #[test]
    fn test_path_request_time() {
        let mut s = MemoryStorage::with_defaults();
        let h1 = [0x01u8; TRUNCATED_HASHBYTES];

        // Initially none
        assert_eq!(s.get_path_request_time(&h1), None);

        // Set and get
        s.set_path_request_time(h1, 42000);
        assert_eq!(s.get_path_request_time(&h1), Some(42000));

        // Overwrite
        s.set_path_request_time(h1, 99000);
        assert_eq!(s.get_path_request_time(&h1), Some(99000));
    }

    #[test]
    fn test_diagnostic_dump_empty() {
        let s = MemoryStorage::with_defaults();
        let (dump, total) = s.diagnostic_dump();
        assert!(dump.contains("packet_cache: 0 entries"));
        assert!(dump.contains("known_identities: 0 entries"));
        assert!(dump.contains("known_ratchets: 0 entries"));
        assert_eq!(total, 0);
    }

    /// The identity row is priced from the type, not from a number
    /// somebody typed.
    ///
    /// The literal this replaced said 128 where `Identity` is four times
    /// that, and the error was invisible until the table filled: at the
    /// 50 000-entry cap the dump was ~58 MB short on its own largest
    /// row, and that shortfall was being read as memory the allocator
    /// had lost. A wrong estimate is worse than no estimate, because it
    /// is believed.
    #[test]
    fn identity_rows_are_priced_from_size_of() {
        use rand_core::OsRng;

        let mut s = MemoryStorage::with_defaults();
        s.set_identity([0x11; TRUNCATED_HASHBYTES], Identity::generate(&mut OsRng));

        let expected = HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + core::mem::size_of::<Identity>();
        let (dump, _) = s.diagnostic_dump();
        assert!(
            dump.contains(&alloc::format!(
                "known_identities: 1 entries, raw {expected} bytes"
            )),
            "identity row not priced at size_of::<Identity>() = {}: {dump}",
            core::mem::size_of::<Identity>(),
        );
    }

    #[test]
    fn test_diagnostic_dump_with_data() {
        let mut s = MemoryStorage::with_defaults();
        // Add some packet hashes
        s.add_packet_hash([0x01; 32]);
        s.add_packet_hash([0x02; 32]);
        // Add a path
        s.set_path(
            [0xAA; TRUNCATED_HASHBYTES],
            PathEntry {
                hops: 1,
                expires_ms: u64::MAX,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        let (dump, total) = s.diagnostic_dump();
        assert!(dump.contains("packet_cache: 2 entries"));
        assert!(dump.contains("path_table: 1 entries"));
        assert!(total > 0);
    }
}

/// Item 5 of the 2026-09-21 hygiene batch: the diagnostic dump's model
/// of what an entry costs, pinned to the types it models.
///
/// The dump is read to attribute a resident-set gap, which means a row
/// that under-reports is worse than no row at all: it is believed, and
/// the gap it leaves gets attributed to something else. It had already
/// happened once — `Identity` was modelled at 128 bytes against a type
/// four times that, and on a node sitting at the 50 000-entry identity
/// cap the dump was short by tens of megabytes on its single largest
/// table.
///
/// Rust has no reflection, so the only way a row can track its type is
/// to be written in terms of `size_of`. These tests assert exactly
/// that, row by row: a literal byte count reintroduced here fails,
/// and a field added to any of the modelled structs moves the row with
/// it instead of silently widening the gap.
#[cfg(test)]
mod diagnostic_model_tests {
    use super::*;
    use crate::destination::DestinationHash;
    use alloc::vec;
    use core::mem::size_of;

    /// The `raw N bytes` figure the dump prints for one named row.
    fn raw_bytes_of(dump: &str, row: &str) -> u64 {
        let line = dump
            .lines()
            .find(|l| l.starts_with(&alloc::format!("{row}:")))
            .unwrap_or_else(|| panic!("the dump has no {row} row:\n{dump}"));
        let after = line
            .split("raw ")
            .nth(1)
            .unwrap_or_else(|| panic!("no `raw ` in {line}"));
        after
            .split(' ')
            .next()
            .and_then(|n| n.parse().ok())
            .unwrap_or_else(|| panic!("no number after `raw ` in {line}"))
    }

    fn hash(n: u8) -> [u8; TRUNCATED_HASHBYTES] {
        let mut h = [0u8; TRUNCATED_HASHBYTES];
        h[0] = n;
        h
    }

    /// Every fixed-size row is its key plus `size_of` of its value.
    #[test]
    fn each_row_prices_its_entry_by_size_of_the_type_it_stores() {
        let mut s = MemoryStorage::with_defaults();

        s.set_path(
            hash(1),
            PathEntry {
                hops: 1,
                expires_ms: 0,
                interface_index: 0,
                random_blobs: Vec::new(),
                next_hop: None,
                via_peer: None,
            },
        );
        s.set_path_state(hash(1), PathState::Unknown);
        s.set_reverse(
            hash(2),
            ReverseEntry {
                timestamp_ms: 0,
                receiving_interface_index: 0,
                outbound_interface_index: 0,
                received_peer: ReverseEntry::NO_PEER,
            },
        );
        s.set_link_entry(
            hash(3),
            LinkEntry {
                timestamp_ms: 0,
                next_hop_interface_index: 0,
                remaining_hops: 1,
                received_interface_index: 0,
                hops: 1,
                validated: false,
                proof_timeout_ms: 0,
                destination_hash: hash(3),
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );
        s.set_announce_rate(
            hash(4),
            AnnounceRateEntry {
                last_ms: 0,
                rate_violations: 0,
                blocked_until_ms: 0,
            },
        );
        s.set_receipt(
            hash(5),
            PacketReceipt::new([0u8; 32], DestinationHash::new(hash(5)), 0),
        );
        s.set_path_request_time(hash(6), 0);
        s.remember_known_ratchet(hash(7), [0u8; RATCHET_SIZE], 0);
        s.set_local_client_known_dest(hash(8), 0);
        s.set_discovery_path_request(hash(9), 0, 0);

        let (dump, _) = s.diagnostic_dump_non_packet_cache();

        // An empty blob window still costs the Vec header inside PathEntry,
        // which is what size_of carries and a literal never did.
        assert_eq!(
            raw_bytes_of(&dump, "path_table"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<PathEntry>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "path_states"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<PathState>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "reverse_table"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<ReverseEntry>()) as u64,
        );
        // Including the signing key, which is stored inline whether or
        // not it is present — the old model added it conditionally and
        // so priced a link without a proof below what it occupies.
        assert_eq!(
            raw_bytes_of(&dump, "half_open_links"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<LinkEntry>()) as u64,
        );
        assert_eq!(raw_bytes_of(&dump, "link_table"), 0);
        // The slot carries the entry and its announce times; a fresh one
        // holds no times, so its deque has no heap block yet.
        assert_eq!(
            raw_bytes_of(&dump, "announce_rate_table"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<RateSlot>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "receipts"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<PacketReceipt>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "path_requests"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<u64>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "known_ratchets"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<([u8; RATCHET_SIZE], u64)>())
                as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "local_client_known_dests"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<u64>()) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "discovery_path_requests"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<(usize, u64)>()) as u64,
        );
    }

    /// Heap-carrying rows add the allocation the entry actually holds,
    /// on top of the header `size_of` accounts for — and they measure
    /// `capacity`, because that is what was asked of the allocator.
    #[test]
    fn heap_carrying_rows_add_capacity_on_top_of_the_header() {
        let mut s = MemoryStorage::with_defaults();

        let mut blobs: Vec<[u8; crate::constants::RANDOM_HASHBYTES]> = Vec::with_capacity(8);
        blobs.push([0u8; crate::constants::RANDOM_HASHBYTES]);
        let blob_capacity = blobs.capacity();
        s.set_path(
            hash(1),
            PathEntry {
                hops: 1,
                expires_ms: 0,
                interface_index: 0,
                random_blobs: blobs,
                next_hop: None,
                via_peer: None,
            },
        );

        let mut raw_packet: Vec<u8> = Vec::with_capacity(200);
        raw_packet.extend_from_slice(&[7u8; 100]);
        let packet_capacity = raw_packet.capacity();
        s.set_announce(
            hash(2),
            AnnounceEntry {
                timestamp_ms: 0,
                hops: 1,
                retries: 0,
                retransmit_at_ms: None,
                raw_packet,
                receiving_interface_index: 0,
                target_interface: None,
                local_rebroadcasts: 0,
                block_rebroadcasts: false,
            },
        );

        s.set_announce_cache(hash(3), vec![9u8; 64]);
        s.store_dest_ratchet_keys(hash(4), vec![1u8; 32]);

        let (dump, _) = s.diagnostic_dump_non_packet_cache();

        assert_eq!(
            raw_bytes_of(&dump, "path_table"),
            (HASH_ORDER_BYTES
                + TRUNCATED_HASHBYTES
                + size_of::<PathEntry>()
                + blob_capacity * crate::constants::RANDOM_HASHBYTES) as u64,
            "the blob window costs what it reserved, not what it holds"
        );
        assert_eq!(
            raw_bytes_of(&dump, "announce_table"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<AnnounceEntry>() + packet_capacity)
                as u64,
            "the second copy of the announce is the point of this row"
        );
        assert_eq!(
            raw_bytes_of(&dump, "announce_cache"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<Vec<u8>>() + 64) as u64,
        );
        assert_eq!(
            raw_bytes_of(&dump, "dest_ratchet_keys"),
            (HASH_ORDER_BYTES + TRUNCATED_HASHBYTES + size_of::<Vec<u8>>() + 32) as u64,
        );
    }
}

/// Codeberg #421: every table has a ceiling, and reaching it evicts rather
/// than refuses.
///
/// The acceptance bar from the issue: under sustained insert pressure a table
/// stops growing, keeps accepting, keeps the newest entry and has dropped the
/// oldest. The three tables whose eviction order is not plain FIFO get a test
/// of their own for the order they do use.
#[cfg(test)]
mod cap_tests {
    extern crate std;

    use super::*;
    use crate::destination::DestinationHash;

    /// Small enough that filling past it is cheap, big enough that the
    /// 64-entry eviction scan is not the whole table.
    const TINY: usize = 100;

    fn tiny_caps() -> TableCaps {
        TableCaps {
            packet_hash_cap: TINY,
            identity_cap: TINY,
            path_cap: TINY,
            reverse_cap: TINY,
            link_cap: TINY,
            announce_cap: TINY,
            destination_cap: TINY,
            local_dest_cap: TINY,
            receipt_cap: TINY,
        }
    }

    /// leviculum#49: at the identity cap, capacity pressure falls on the
    /// unretained population. A destination pinned oldest of all survives,
    /// and every eviction is counted.
    #[test]
    fn identity_cap_evicts_unretained_before_retained_and_counts_it() {
        let mut caps = tiny_caps();
        caps.identity_cap = 2;
        let mut s = MemoryStorage::with_caps(caps);
        let id = || Identity::generate(&mut rand_core::OsRng);

        // Pinned with no cached announce, as a pin read back from disk is.
        s.seed_retained_known_dest(hash16(1));
        s.set_identity(hash16(1), id());
        s.set_identity(hash16(2), id());
        assert_eq!(s.identity_evictions(), 0, "nothing evicted below the cap");

        s.set_identity(hash16(3), id());
        assert!(
            s.get_identity(&hash16(1)).is_some(),
            "the retained, oldest entry stays"
        );
        assert!(
            s.get_identity(&hash16(2)).is_none(),
            "the oldest unretained entry goes"
        );
        assert!(s.get_identity(&hash16(3)).is_some());
        assert_eq!(s.identity_evictions(), 1);

        s.set_identity(hash16(4), id());
        assert!(s.get_identity(&hash16(1)).is_some());
        assert!(s.get_identity(&hash16(3)).is_none());
        assert_eq!(s.identity_evictions(), 2);
    }

    fn hash16(n: u32) -> [u8; TRUNCATED_HASHBYTES] {
        let mut h = [0u8; TRUNCATED_HASHBYTES];
        h[..4].copy_from_slice(&n.to_be_bytes());
        h
    }

    fn reverse(ts: u64) -> ReverseEntry {
        ReverseEntry {
            timestamp_ms: ts,
            receiving_interface_index: 0,
            outbound_interface_index: 1,
            received_peer: ReverseEntry::NO_PEER,
        }
    }

    fn path(expires_ms: u64) -> PathEntry {
        PathEntry {
            hops: 1,
            expires_ms,
            interface_index: 0,
            random_blobs: Vec::new(),
            next_hop: None,
            via_peer: None,
        }
    }

    fn link(validated: bool) -> LinkEntry {
        LinkEntry {
            timestamp_ms: 0,
            next_hop_interface_index: 0,
            remaining_hops: 1,
            received_interface_index: 0,
            hops: 1,
            validated,
            proof_timeout_ms: 0,
            destination_hash: hash16(0),
            peer_signing_key: None,
            received_peer: None,
            next_hop_peer: None,
        }
    }

    fn declared_cap(s: &MemoryStorage, name: &str) -> Option<usize> {
        s.collection_counts()
            .into_iter()
            .find(|c| c.name == name)
            .unwrap_or_else(|| panic!("no census row named {name}"))
            .capacity
    }

    /// Not one collection may answer "no ceiling". A `None` here is the
    /// bounded-only-by-the-neighbours'-traffic shape #421 was opened for.
    #[test]
    fn every_collection_declares_a_ceiling() {
        let s = MemoryStorage::with_defaults();
        let uncapped: Vec<&str> = s
            .collection_counts()
            .into_iter()
            .filter(|c| c.capacity.is_none())
            .map(|c| c.name)
            .collect();
        assert!(
            uncapped.is_empty(),
            "collections with no ceiling: {uncapped:?}"
        );
    }

    /// The reverse table under sustained forwarding pressure: it stops
    /// growing, and an insert past the ceiling still lands. This is the
    /// table #421 measured at 73 901 entries in one expiry window.
    #[test]
    fn reverse_table_stops_growing_and_keeps_accepting() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        let pressure = 10_000u32;
        for i in 0..pressure {
            s.set_reverse(hash16(i), reverse(i as u64));
        }
        let cap = declared_cap(&s, "reverse_table").unwrap_or_else(|| {
            panic!(
                "reverse_table declares no ceiling; it grew to {} entries under {pressure} inserts",
                s.reverse_entries().len()
            )
        });
        assert_eq!(cap, TINY);
        assert_eq!(s.reverse_entries().len(), cap, "size holds at the ceiling");
        assert!(
            s.get_reverse(&hash16(pressure - 1)).is_some(),
            "the newest entry is present"
        );
        assert!(s.get_reverse(&hash16(0)).is_none(), "the oldest is gone");

        s.set_reverse(hash16(pressure), reverse(pressure as u64));
        assert!(
            s.get_reverse(&hash16(pressure)).is_some(),
            "an insert after the ceiling still succeeds"
        );
        assert_eq!(
            s.reverse_entries().len(),
            cap,
            "and does not grow the table"
        );
    }

    /// +ciris (leviculum#48): a relay whose link table is full gives up live
    /// links, and nothing said so.
    #[test]
    fn a_full_table_says_how_much_it_gave_up() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        for i in 0..TINY as u32 + 3 {
            s.set_link_entry(hash16(i), link(true));
        }
        let counts = s.collection_counts();
        let evicted = |name| counts.iter().find(|c| c.name == name).unwrap().evicted;
        assert_eq!(evicted("link_table"), Some(3));
        assert_eq!(evicted("path_table"), Some(0));
        assert_eq!(evicted("packet_cache"), None, "it rotates");
    }

    /// The path table's seven-day expiry never fires on a young node, so the
    /// ceiling is the only bound; a re-announced destination has to survive
    /// it, which is what refresh-on-re-insert buys.
    #[test]
    fn path_table_holds_at_its_cap_and_keeps_the_re_announced_path() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        let kept = hash16(0);
        s.set_path(kept, path(1));
        for i in 1..TINY as u32 {
            s.set_path(hash16(i), path(1));
        }
        // Re-announce the oldest destination: it goes to the back of the
        // queue, so the next ceiling-worth of inserts evicts the paths that
        // were never re-announced and leaves it alone.
        s.set_path(kept, path(2));
        let newest = TINY as u32 * 2 - 2;
        for i in TINY as u32..=newest {
            s.set_path(hash16(i), path(1));
        }

        assert_eq!(s.path_count(), TINY, "the table stopped growing");
        assert!(
            s.get_path(&kept).is_some(),
            "the re-announced path survived entries inserted after it"
        );
        assert!(
            s.get_path(&hash16(1)).is_none(),
            "a path never re-announced was evicted"
        );
        assert!(
            s.get_path(&hash16(newest)).is_some(),
            "the newest path is present"
        );
    }

    fn is_link(s: &MemoryStorage, id: u32) -> bool {
        s.get_link_entry(&hash16(id)).is_some()
    }

    /// +ciris (leviculum#48): requests that wait for their proof have places
    /// of their own. When they shared the table, one of a stranger's took the
    /// place of a live link once no other waited among the 64 oldest.
    #[test]
    fn half_open_links_break_no_live_one() {
        let mut s = MemoryStorage::with_caps(TableCaps::default());
        for i in 0..100 {
            s.set_link_entry(hash16(i), link(true));
        }
        for i in 100..10_000 {
            s.set_link_entry(hash16(i), link(false));
        }
        assert!((0..100).all(|i| is_link(&s, i)));
        assert_eq!(
            s.link_entry_count(),
            100 + TableCaps::default().link_cap / 8
        );
        assert_eq!(s.validated_link_entry_count(), 100);

        // One whose proof has come is a live link from then on.
        s.set_link_entry(hash16(9_999), link(true));
        assert_eq!(s.validated_link_entry_count(), 101);
        assert_eq!(
            s.link_entry_count(),
            100 + TableCaps::default().link_cap / 8
        );
        assert_eq!(s.link_entries().len(), s.link_entry_count());
    }

    /// Whoever asks for the most links makes the room for the next one.
    #[test]
    fn whoever_asks_for_the_most_links_makes_the_room() {
        for validated in [true, false] {
            let from = |iface| LinkEntry {
                received_interface_index: iface,
                ..link(validated)
            };
            let mut s = MemoryStorage::with_caps(TableCaps {
                link_cap: if validated { 40 } else { 8 * 40 },
                ..TableCaps::default()
            });
            for i in 0..10 {
                s.set_link_entry(hash16(i), from(1));
            }
            for i in 100..300 {
                s.set_link_entry(hash16(i), from(2));
            }
            assert_eq!(s.link_entry_count(), 40);
            assert!((0..10).all(|i| is_link(&s, i)), "the quiet neighbour's");
            // Among its own it is the one unused for longest that goes.
            assert!((270..300).all(|i| is_link(&s, i)), "{validated}");
            assert!(!is_link(&s, 269));
            // The same link again needs no room.
            s.set_link_entry(hash16(299), from(2));
            assert!(is_link(&s, 270));
            // A third gets its place too.
            s.set_link_entry(hash16(400), from(3));
            assert!(is_link(&s, 400) && !is_link(&s, 270) && is_link(&s, 0));
        }
    }

    /// When every candidate is a live link there is nothing better to drop,
    /// and the insert must still succeed — a preference is not a refusal.
    #[test]
    fn link_table_still_accepts_when_every_entry_is_validated() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        for i in 0..TINY as u32 {
            s.set_link_entry(hash16(i), link(true));
        }
        s.set_link_entry(hash16(TINY as u32), link(true));
        assert_eq!(s.link_entry_count(), TINY);
        assert!(s.get_link_entry(&hash16(TINY as u32)).is_some());
        assert!(
            s.get_link_entry(&hash16(0)).is_none(),
            "it fell back to the plain oldest"
        );
    }

    /// Not plain FIFO: a destination an application pinned survives an
    /// overflow, the way it already survives `clean_announce_cache`.
    #[test]
    fn announce_cache_evicts_unretained_entries_first() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        let pinned = hash16(0);
        s.set_announce_cache(pinned, vec![1u8; 8]);
        assert!(s.retain_known_dest(&pinned), "pin the oldest entry");
        for i in 1..TINY as u32 {
            s.set_announce_cache(hash16(i), vec![1u8; 8]);
        }

        s.set_announce_cache(hash16(TINY as u32), vec![1u8; 8]);
        assert_eq!(s.announce_cache_keys().len(), TINY);
        assert!(
            s.get_announce_cache(&pinned).is_some(),
            "the retained destination survived although it was the oldest"
        );
        assert!(
            s.is_known_dest_retained(&pinned),
            "and its pin survived with it"
        );
        assert!(
            s.get_announce_cache(&hash16(1)).is_none(),
            "the oldest unretained entry went instead"
        );
    }

    /// Not plain FIFO: a terminal receipt is only serving out its retention
    /// grace, so it goes first; when only pending receipts are left, the one
    /// that is dropped is still reported as a timeout.
    #[test]
    fn receipts_evict_terminal_first_and_cull_pending_with_a_timeout() {
        let mut s = MemoryStorage::with_caps(tiny_caps());

        let pending_oldest = hash16(0);
        s.set_receipt(
            pending_oldest,
            PacketReceipt::new([0u8; 32], DestinationHash::new(pending_oldest), 0),
        );
        // One terminal receipt behind it, then fill to the ceiling.
        let terminal = hash16(1);
        let mut delivered = PacketReceipt::new([1u8; 32], DestinationHash::new(terminal), 0);
        delivered.status = ReceiptStatus::Delivered;
        s.set_receipt(terminal, delivered);
        for i in 2..TINY as u32 {
            s.set_receipt(
                hash16(i),
                PacketReceipt::new([2u8; 32], DestinationHash::new(hash16(i)), 0),
            );
        }

        let overflow = hash16(TINY as u32);
        s.set_receipt(
            overflow,
            PacketReceipt::new([3u8; 32], DestinationHash::new(overflow), 0),
        );
        assert!(
            s.get_receipt(&terminal).is_none(),
            "the terminal receipt went first"
        );
        assert!(
            s.get_receipt(&pending_oldest).is_some(),
            "the older pending receipt was kept"
        );
        assert!(
            s.expire_receipts(0).is_empty(),
            "a terminal receipt owes nobody a timeout"
        );

        // Now every entry is pending: the next overflow has to cull one, and
        // it must come back as a timeout (Python Transport.py:558-561).
        let next = hash16(TINY as u32 + 1);
        s.set_receipt(
            next,
            PacketReceipt::new([4u8; 32], DestinationHash::new(next), 0),
        );
        let timed_out = s.expire_receipts(0);
        assert_eq!(timed_out.len(), 1, "the culled pending receipt is reported");
        assert_eq!(timed_out[0].truncated_hash, pending_oldest);
        assert!(
            s.get_receipt(&next).is_some(),
            "the new receipt still landed"
        );
    }

    /// What a packet costs to send does not grow with how many of the last ones
    /// nobody has proven (+ciris leviculum#48).
    #[test]
    fn a_table_full_of_pending_receipts_is_no_slower() {
        let time = |cap: usize| {
            let mut s = MemoryStorage::with_caps(TableCaps {
                receipt_cap: cap,
                ..TableCaps::desktop()
            });
            let mut send = |from: u32, n: u32| {
                let start = std::time::Instant::now();
                for i in from..from + n {
                    let hash = hash16(i);
                    let receipt = PacketReceipt::new([0; 32], DestinationHash::new(hash), 0);
                    s.set_receipt(hash, receipt);
                }
                start.elapsed()
            };
            send(0, cap as u32);
            (1..6).map(|k| send(k << 16, 2_000)).min().unwrap()
        };
        let (few, many) = (time(64), time(MAX_RECEIPTS));
        assert!(
            many < 4 * few,
            "{few:?} with 64, {many:?} with {MAX_RECEIPTS}"
        );
    }

    /// A locally attached client that registers destinations in a loop must
    /// not be able to grow the daemon without bound.
    #[test]
    fn local_client_destinations_are_bounded_across_interfaces() {
        let mut s = MemoryStorage::with_caps(tiny_caps());
        for i in 0..(TINY as u32 * 3) {
            s.add_local_client_dest(1, hash16(i));
        }
        assert_eq!(declared_cap(&s, "local_client_dest_map"), Some(TINY));
        assert!(s.has_local_client_dest(1, &hash16(TINY as u32 * 3 - 1)));
        assert!(!s.has_local_client_dest(1, &hash16(0)));

        // A second interface shares the ceiling, and dropping one interface
        // must not touch the other's entries.
        s.add_local_client_dest(2, hash16(9_999));
        assert!(s.has_local_client_dest(2, &hash16(9_999)));
        s.remove_local_client_dests(1);
        assert!(s.has_local_client_dest(2, &hash16(9_999)));
        assert!(!s.has_local_client_dest(1, &hash16(TINY as u32 * 3 - 1)));
    }

    /// The compact profile is the one that has to fit a Raspberry Pi Zero
    /// 2W, so it may never be looser than the desktop one.
    #[test]
    fn the_compact_profile_is_never_larger_than_the_desktop_one() {
        let d = TableCaps::desktop();
        let c = TableCaps::compact();
        assert!(c.packet_hash_cap <= d.packet_hash_cap);
        assert!(c.identity_cap <= d.identity_cap);
        assert!(c.path_cap <= d.path_cap);
        assert!(c.reverse_cap <= d.reverse_cap);
        assert!(c.link_cap <= d.link_cap);
        assert!(c.announce_cap <= d.announce_cap);
        assert!(c.destination_cap <= d.destination_cap);
        assert!(c.local_dest_cap <= d.local_dest_cap);
        assert_eq!(
            c.receipt_cap, d.receipt_cap,
            "receipts take the reference's number on both profiles"
        );
    }

    /// The reverse-table default has to clear the busiest window #421
    /// measured, or the cap would drop replies in ordinary operation.
    #[test]
    fn the_reverse_default_clears_the_measured_field_load() {
        assert!(
            TableCaps::desktop().reverse_cap >= 73_901 * 2,
            "the desktop reverse cap must leave headroom over the 73 901 \
             entries measured in one 8 minute window"
        );
    }
}
