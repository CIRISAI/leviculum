//! Tunnel bookkeeping for path restoration across TCP reconnects (Codeberg #64).
//!
//! Mirrors Python-RNS `RNS.Transport` tunnel handling (Transport.py:119,
//! 2284-2393). A tunnel is a stable association between a transport peer and
//! the paths learned over the connection to it. The peer identity plus its
//! interface hash form a `tunnel_id` that survives socket drops, so when a
//! flapping TCP client reconnects and re-runs the `rnstransport.tunnel.synthesize`
//! handshake, the paths it previously carried are restored immediately without
//! waiting for a fresh announce.
//!
//! Interface isolation: the `tunnel_id` is synthesized by the TCP interface
//! (peer public key + interface hash, both media-specific). The table below and
//! the association/restore logic in `transport` are media-agnostic and keyed
//! only on the opaque `tunnel_id` the interface supplies.

use crate::bounded_map::BoundedMap;
use crate::constants::{RANDOM_HASHBYTES, TRUNCATED_HASHBYTES};
use crate::iface_map::{IfaceMap, IfaceSet};
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

/// Tunnel table entries live eight hours if unused (Python `TUNNEL_TIMEOUT`,
/// Transport.py:93).
pub const TUNNEL_TIMEOUT_MS: u64 = 8 * 60 * 60 * 1000;

/// Tunnel path entries live eight hours if unused (Python `TUNNEL_PATH_TIMEOUT`,
/// Transport.py:94).
pub const TUNNEL_PATH_TIMEOUT_MS: u64 = 8 * 60 * 60 * 1000;

/// Most tunnels that are kept while their peer is away (+ciris leviculum#48).
pub const DORMANT_TUNNELS_MAX: usize = 1_024;

/// A `tunnel_id` is a full (untruncated) SHA-256 hash (Python
/// `Identity.full_hash`, Transport.py:2291).
pub const TUNNEL_ID_LEN: usize = 32;

// Wire layout of the `rnstransport.tunnel.synthesize` PLAIN broadcast payload
// (Python Transport.py:2296, 2310-2318). All lengths are byte counts.

/// Peer transport identity public key (`Identity.KEYSIZE//8`).
pub const SYNTH_PUBKEY_LEN: usize = 64;
/// Peer interface hash (`Identity.HASHLENGTH//8`).
pub const SYNTH_IFHASH_LEN: usize = 32;
/// Anti-replay random hash (`Reticulum.TRUNCATED_HASHLENGTH//8`).
pub const SYNTH_RANDHASH_LEN: usize = 16;
/// Ed25519 signature over `pubkey || ifhash || randhash` (`Identity.SIGLENGTH//8`).
pub const SYNTH_SIG_LEN: usize = 64;
/// Total synthesize payload length.
pub const SYNTH_TOTAL_LEN: usize =
    SYNTH_PUBKEY_LEN + SYNTH_IFHASH_LEN + SYNTH_RANDHASH_LEN + SYNTH_SIG_LEN;

/// A path snapshot held against a tunnel so it can be restored on reconnect.
///
/// Mirrors the Python tunnel-path list `[timestamp, received_from, hops,
/// expires, random_blobs, receiving_interface, packet_hash]` (Transport.py:2029),
/// keeping only the fields required to rebuild a path-table entry. The receiving
/// interface is deliberately not stored: on restore the path is re-homed onto
/// whichever interface completed the reconnect handshake.
#[derive(Clone, Debug)]
pub struct TunnelPathEntry {
    /// Hop count to the destination.
    pub hops: u8,
    /// Absolute expiry (ms, clock epoch) inherited from the original path.
    pub expires_ms: u64,
    /// Random blobs seen for this destination (announce emission timebase).
    pub random_blobs: Vec<[u8; RANDOM_HASHBYTES]>,
    /// Next relay hop (announce transport id), if any.
    pub next_hop: Option<[u8; TRUNCATED_HASHBYTES]>,
    /// When this snapshot was last refreshed (ms, clock epoch); drives the
    /// per-path eight-hour timeout.
    pub timestamp_ms: u64,
}

/// A tunnel: a set of paths associated with a reconnectable peer.
///
/// Mirrors the Python tunnel entry `[tunnel_id, interface, paths, expires]`
/// (Transport.py:2345). The interface index is `None` while the tunnel is
/// dormant (peer disconnected); the paths persist so they can be restored when
/// the peer returns.
pub struct TunnelEntry {
    /// Interface index currently carrying this tunnel, or `None` when dormant.
    pub interface_index: Option<usize>,
    /// Paths learned over this tunnel, keyed by destination hash. The one
    /// heard longest ago is the oldest.
    pub paths: BoundedMap<[u8; TRUNCATED_HASHBYTES], TunnelPathEntry>,
    /// Absolute tunnel expiry (ms, clock epoch); refreshed on each association.
    pub expires_ms: u64,
}

impl TunnelEntry {
    /// Create an empty tunnel bound to `interface_index`, expiring at `expires_ms`.
    pub fn new(interface_index: Option<usize>, expires_ms: u64) -> Self {
        Self {
            interface_index,
            // [`Tunnels`] limits what all of them hold together.
            paths: BoundedMap::new(usize::MAX),
            expires_ms,
        }
    }

    /// Nobody uses it, and there is nothing to come back for.
    fn is_worthless(&self) -> bool {
        self.interface_index.is_none() && self.paths.is_empty()
    }
}

/// A path as a tunnel keeps it.
type Kept = ([u8; TRUNCATED_HASHBYTES], TunnelPathEntry);

/// All tunnels of a node (+ciris leviculum#48).
///
/// Whoever connects can make one, and all it costs is a signature. So an
/// interface carries one at a time. Of those whose peer is away only the ones
/// that know paths are kept, at most [`DORMANT_TUNNELS_MAX`], and the least
/// recently used goes first. Together they hold no more paths than the path
/// table: the tunnel with the most gives up what it heard longest ago.
pub(crate) struct Tunnels {
    entries: BTreeMap<[u8; TUNNEL_ID_LEN], TunnelEntry>,
    /// Interface index to the tunnel it carries (Python `interface.tunnel_id`,
    /// Transport.py:2346).
    carried: IfaceMap<[u8; TUNNEL_ID_LEN]>,
    /// Interfaces that can carry one, see [`Self::allow_over`].
    allowed: IfaceSet,
    /// Paths in all of them, and how many there may be.
    paths: usize,
    paths_max: usize,
}

impl Tunnels {
    pub(crate) fn new(paths_max: usize) -> Self {
        Tunnels {
            entries: BTreeMap::new(),
            carried: IfaceMap::new(),
            allowed: IfaceSet::new(),
            paths: 0,
            paths_max,
        }
    }

    /// Say whether an interface is one connection to one peer, which can come
    /// back as another interface. Only that can carry a tunnel (the reference's
    /// `tunnels_allowed`, RNS 1.6.1).
    pub(crate) fn allow_over(&mut self, interface_index: usize, allowed: bool) {
        if allowed {
            self.allowed.insert(interface_index);
        } else {
            self.allowed.remove(&interface_index);
        }
    }

    pub(crate) fn can_run_over(&self, interface_index: usize) -> bool {
        self.allowed.contains(&interface_index)
    }

    pub(crate) fn len(&self) -> usize {
        self.entries.len()
    }

    /// Paths in all of them.
    pub(crate) fn paths(&self) -> usize {
        self.paths
    }

    pub(crate) fn get(&self, id: &[u8; TUNNEL_ID_LEN]) -> Option<&TunnelEntry> {
        self.entries.get(id)
    }

    pub(crate) fn is_carried_by(&self, interface_index: usize) -> bool {
        self.carried.contains_key(&interface_index)
    }

    pub(crate) fn iter(&self) -> impl Iterator<Item = (&[u8; TUNNEL_ID_LEN], &TunnelEntry)> {
        self.entries.iter()
    }

    pub(crate) fn heap_bytes(&self) -> usize {
        let paths = self.entries.values().map(|tunnel| {
            let blobs = tunnel.paths.values().map(|path| &path.random_blobs);
            let blobs = blobs.map(|blobs| blobs.capacity() * RANDOM_HASHBYTES);
            tunnel.paths.heap_bytes() + blobs.sum::<usize>()
        });
        crate::heap_census::btree_map_bytes(&self.entries)
            + self.carried.heap_bytes()
            + self.allowed.heap_bytes()
            + paths.sum::<usize>()
    }

    /// The peer on `interface_index` has shown that tunnel `id` is its own.
    /// Returns the paths kept for it, or `None` if it is new.
    pub(crate) fn attach(
        &mut self,
        interface_index: usize,
        id: [u8; TUNNEL_ID_LEN],
        now: u64,
    ) -> Option<Vec<Kept>> {
        let before = self.carried.insert(interface_index, id);
        if let Some(before) = before.filter(|before| *before != id) {
            // Nobody comes back for that: whoever had it is still connected,
            // and calls itself something else.
            if self.is_on(&before, interface_index) {
                self.remove(&before);
            }
        }
        let expires_ms = now.saturating_add(TUNNEL_TIMEOUT_MS);
        if let Some(tunnel) = self.entries.get_mut(&id) {
            tunnel.interface_index = Some(interface_index);
            tunnel.expires_ms = expires_ms;
            let paths = tunnel.paths.iter();
            return Some(paths.map(|(dest, path)| (*dest, path.clone())).collect());
        }
        let tunnel = TunnelEntry::new(Some(interface_index), expires_ms);
        self.entries.insert(id, tunnel);
        None
    }

    /// The connection is gone. Returns the tunnel it carried, unless that has
    /// come back on another one already.
    pub(crate) fn detach(&mut self, interface_index: usize) -> Option<[u8; TUNNEL_ID_LEN]> {
        self.allowed.remove(&interface_index);
        let id = self.carried.remove(&interface_index)?;
        if !self.is_on(&id, interface_index) {
            return None;
        }
        self.entries.get_mut(&id)?.interface_index = None;
        self.limit_dormant(&id);
        Some(id)
    }

    /// Keep a path learned on `interface_index` for the tunnel there. Returns
    /// that, if there is one.
    pub(crate) fn keep(
        &mut self,
        interface_index: usize,
        dest: [u8; TRUNCATED_HASHBYTES],
        path: TunnelPathEntry,
    ) -> Option<[u8; TUNNEL_ID_LEN]> {
        let id = *self.carried.get(&interface_index)?;
        let tunnel = self.entries.get_mut(&id)?;
        tunnel.expires_ms = path.timestamp_ms.saturating_add(TUNNEL_TIMEOUT_MS);
        self.paths -= tunnel.paths.len();
        tunnel.paths.insert(dest, path);
        self.paths += tunnel.paths.len();
        if self.paths > self.paths_max {
            self.drop_a_path();
        }
        Some(id)
    }

    /// A path of tunnel `id` is worth nothing any more.
    pub(crate) fn forget(&mut self, id: &[u8; TUNNEL_ID_LEN], dest: &[u8; TRUNCATED_HASHBYTES]) {
        let Some(tunnel) = self.entries.get_mut(id) else {
            return;
        };
        self.paths -= usize::from(tunnel.paths.remove(dest).is_some());
        if tunnel.is_worthless() {
            self.entries.remove(id);
        }
    }

    /// `dest` is not to come back with any tunnel.
    pub(crate) fn forget_everywhere(&mut self, dest: &[u8; TRUNCATED_HASHBYTES]) {
        self.entries.retain(|_, tunnel| {
            self.paths -= usize::from(tunnel.paths.remove(dest).is_some());
            !tunnel.is_worthless()
        });
    }

    /// Drop the tunnels and paths nobody used for [`TUNNEL_TIMEOUT_MS`] and
    /// [`TUNNEL_PATH_TIMEOUT_MS`].
    pub(crate) fn expire(&mut self, now: u64) {
        self.entries.retain(|_, tunnel| {
            let paths = &mut tunnel.paths;
            paths.retain(|_, path| now <= path.timestamp_ms.saturating_add(TUNNEL_PATH_TIMEOUT_MS));
            now <= tunnel.expires_ms && !tunnel.is_worthless()
        });
        self.paths = self.entries.values().map(|t| t.paths.len()).sum();
        let entries = &self.entries;
        self.carried.retain(|_, id| entries.contains_key(id));
    }

    fn is_on(&self, id: &[u8; TUNNEL_ID_LEN], interface_index: usize) -> bool {
        let tunnel = self.entries.get(id);
        tunnel.is_some_and(|tunnel| tunnel.interface_index == Some(interface_index))
    }

    fn remove(&mut self, id: &[u8; TUNNEL_ID_LEN]) {
        if let Some(tunnel) = self.entries.remove(id) {
            self.paths -= tunnel.paths.len();
        }
    }

    /// Tunnel `id` has lost its connection.
    fn limit_dormant(&mut self, id: &[u8; TUNNEL_ID_LEN]) {
        if self.entries.get(id).is_some_and(TunnelEntry::is_worthless) {
            return self.remove(id);
        }
        let entries = self.entries.iter();
        let dormant = entries.filter(|(_, tunnel)| tunnel.interface_index.is_none());
        if dormant.clone().count() > DORMANT_TUNNELS_MAX {
            let unused = dormant.min_by_key(|(_, tunnel)| tunnel.expires_ms);
            if let Some(id) = unused.map(|(id, _)| *id) {
                self.remove(&id);
            }
        }
    }

    fn drop_a_path(&mut self) {
        let entries = self.entries.iter_mut();
        let Some((id, tunnel)) = entries.max_by_key(|(_, tunnel)| tunnel.paths.len()) else {
            return;
        };
        let id = *id;
        tunnel.paths.pop_oldest();
        let worthless = tunnel.is_worthless();
        self.paths -= 1;
        if worthless {
            self.remove(&id);
        }
    }
}

/// Borrowed view over a parsed synthesize payload, prior to signature validation.
pub struct SynthesizePayload<'a> {
    /// Peer transport identity public key (64 bytes).
    pub public_key: &'a [u8],
    /// Peer interface hash (32 bytes).
    pub interface_hash: &'a [u8],
    /// Anti-replay random hash (16 bytes).
    pub random_hash: &'a [u8],
    /// Signature over `public_key || interface_hash || random_hash` (64 bytes).
    pub signature: &'a [u8],
}

impl<'a> SynthesizePayload<'a> {
    /// Split a raw synthesize payload into its fields.
    ///
    /// Returns `None` if `data` is not exactly [`SYNTH_TOTAL_LEN`] bytes, matching
    /// the Python length gate (Transport.py:2311).
    pub fn parse(data: &'a [u8]) -> Option<Self> {
        if data.len() != SYNTH_TOTAL_LEN {
            return None;
        }
        let (public_key, rest) = data.split_at(SYNTH_PUBKEY_LEN);
        let (interface_hash, rest) = rest.split_at(SYNTH_IFHASH_LEN);
        let (random_hash, signature) = rest.split_at(SYNTH_RANDHASH_LEN);
        Some(Self {
            public_key,
            interface_hash,
            random_hash,
            signature,
        })
    }

    /// The bytes covered by the signature: `public_key || interface_hash ||
    /// random_hash` (Python `signed_data`, Transport.py:2319).
    pub fn signed_data(&self) -> Vec<u8> {
        let mut out = Vec::with_capacity(SYNTH_PUBKEY_LEN + SYNTH_IFHASH_LEN + SYNTH_RANDHASH_LEN);
        out.extend_from_slice(self.public_key);
        out.extend_from_slice(self.interface_hash);
        out.extend_from_slice(self.random_hash);
        out
    }
}

/// Derive the `tunnel_id` from a peer public key and interface hash.
///
/// `tunnel_id = full_hash(public_key || interface_hash)` (Python
/// Transport.py:2290-2291). Media-agnostic: the caller supplies the two byte
/// strings; the interface owns where they come from.
pub fn compute_tunnel_id(public_key: &[u8], interface_hash: &[u8]) -> [u8; TUNNEL_ID_LEN] {
    let mut buf = Vec::with_capacity(public_key.len() + interface_hash.len());
    buf.extend_from_slice(public_key);
    buf.extend_from_slice(interface_hash);
    crate::crypto::full_hash(&buf)
}

/// Build the payload of a `rnstransport.tunnel.synthesize` packet.
///
/// Layout matches Python `synthesize_tunnel` (Transport.py:2290-2296):
/// `public_key || interface_hash || random_hash || signature`, where the
/// signature covers `public_key || interface_hash || random_hash`. The caller
/// supplies the local transport identity (for `public_key` and the signature),
/// the media-specific `interface_hash`, and a fresh 16-byte `random_hash`.
pub fn build_synthesize_payload(
    identity: &crate::identity::Identity,
    interface_hash: &[u8; SYNTH_IFHASH_LEN],
    random_hash: &[u8; SYNTH_RANDHASH_LEN],
) -> Result<Vec<u8>, crate::identity::IdentityError> {
    let public_key = identity.public_key_bytes();
    let mut signed = Vec::with_capacity(SYNTH_PUBKEY_LEN + SYNTH_IFHASH_LEN + SYNTH_RANDHASH_LEN);
    signed.extend_from_slice(&public_key);
    signed.extend_from_slice(interface_hash);
    signed.extend_from_slice(random_hash);

    let signature = identity.sign(&signed)?;

    let mut out = Vec::with_capacity(SYNTH_TOTAL_LEN);
    out.extend_from_slice(&signed);
    out.extend_from_slice(&signature);
    Ok(out)
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    fn id(n: usize) -> [u8; TUNNEL_ID_LEN] {
        let mut id = [0; TUNNEL_ID_LEN];
        id[..8].copy_from_slice(&(n as u64).to_be_bytes());
        id
    }

    fn dest(n: usize) -> [u8; TRUNCATED_HASHBYTES] {
        let mut dest = [0; TRUNCATED_HASHBYTES];
        dest[..8].copy_from_slice(&(n as u64).to_be_bytes());
        dest
    }

    fn path(now: u64) -> TunnelPathEntry {
        TunnelPathEntry {
            hops: 1,
            expires_ms: u64::MAX,
            random_blobs: Vec::new(),
            next_hop: None,
            timestamp_ms: now,
        }
    }

    #[test]
    fn a_connection_carries_one_tunnel() {
        let mut tunnels = Tunnels::new(100);
        for n in 0..10_000 {
            assert!(tunnels.attach(1, id(n), 0).is_none());
            assert_eq!(tunnels.keep(1, dest(n), path(0)), Some(id(n)));
            assert_eq!((tunnels.len(), tunnels.paths()), (1, 1));
        }
        assert_eq!(tunnels.detach(1), Some(id(9_999)));
        assert_eq!(tunnels.len(), 1);
    }

    #[test]
    fn who_knows_nothing_is_not_waited_for() {
        let mut tunnels = Tunnels::new(100);
        tunnels.attach(1, id(1), 0);
        assert_eq!(tunnels.detach(1), Some(id(1)));
        assert_eq!(tunnels.len(), 0);
    }

    #[test]
    fn the_least_recently_used_goes_first() {
        let mut tunnels = Tunnels::new(10 * DORMANT_TUNNELS_MAX);
        tunnels.attach(0, id(0), 0);
        tunnels.keep(0, dest(0), path(0));
        for n in 1..=DORMANT_TUNNELS_MAX + 2 {
            tunnels.attach(n, id(n), n as u64);
            tunnels.keep(n, dest(n), path(n as u64));
            tunnels.detach(n);
        }
        // The first is the oldest, but it is connected.
        assert_eq!(tunnels.len(), 1 + DORMANT_TUNNELS_MAX);
        let known = |tunnels: &Tunnels, n| tunnels.get(&id(n)).is_some();
        assert!(known(&tunnels, 0) && !known(&tunnels, 1) && !known(&tunnels, 2));
        assert!(known(&tunnels, 3));
        assert_eq!(tunnels.paths(), 1 + DORMANT_TUNNELS_MAX);
    }

    #[test]
    fn the_one_with_the_most_paths_gives_them_up() {
        let mut tunnels = Tunnels::new(100);
        tunnels.attach(1, id(1), 0);
        tunnels.attach(2, id(2), 0);
        for n in 0..3 {
            tunnels.keep(1, dest(n), path(0));
        }
        for n in 10..1_000 {
            tunnels.keep(2, dest(n), path(0));
        }
        assert_eq!(tunnels.paths(), 100);
        assert_eq!(tunnels.get(&id(1)).unwrap().paths.len(), 3);
        let greedy = &tunnels.get(&id(2)).unwrap().paths;
        assert!(greedy.contains_key(&dest(999)) && !greedy.contains_key(&dest(10)));
    }

    #[test]
    fn a_tunnel_that_came_back_outlives_its_old_connection() {
        let mut tunnels = Tunnels::new(100);
        tunnels.attach(1, id(1), 0);
        tunnels.keep(1, dest(1), path(0));
        // The peer is back before the old connection is seen to be dead.
        let restored = tunnels.attach(2, id(1), 5).unwrap();
        assert_eq!(restored.len(), 1);
        assert_eq!(tunnels.detach(1), None);
        assert_eq!(tunnels.get(&id(1)).unwrap().interface_index, Some(2));
        // And another peer on the old one does not take it along.
        tunnels.attach(1, id(1), 6);
        tunnels.attach(2, id(2), 7);
        assert_eq!(tunnels.get(&id(1)).unwrap().paths.len(), 1);
    }

    proptest! {
        #[test]
        fn the_limits_hold_and_the_count_is_right(
            steps in proptest::collection::vec((0..6u8, 0..6usize, 0..8usize, 0..12usize), 1..300),
        ) {
            const PATHS_MAX: usize = 9;
            let mut tunnels = Tunnels::new(PATHS_MAX);
            let mut now = 0;
            for (what, iface, tunnel, to) in steps {
                match what {
                    0 => drop(tunnels.attach(iface, id(tunnel), now)),
                    1 => drop(tunnels.detach(iface)),
                    2 => drop(tunnels.keep(iface, dest(to), path(now))),
                    3 => tunnels.forget(&id(tunnel), &dest(to)),
                    4 => tunnels.forget_everywhere(&dest(to)),
                    _ => {
                        now += TUNNEL_TIMEOUT_MS / 4;
                        tunnels.expire(now);
                    }
                }
                let held: usize = tunnels.iter().map(|(_, tunnel)| tunnel.paths.len()).sum();
                prop_assert_eq!(tunnels.paths(), held);
                prop_assert!(held <= PATHS_MAX);
                // A tunnel is on the connection that carries it, or it waits
                // with something to come back for.
                for (id, tunnel) in tunnels.iter() {
                    match tunnel.interface_index {
                        Some(iface) => prop_assert_eq!(tunnels.carried.get(&iface), Some(id)),
                        None => prop_assert!(!tunnel.paths.is_empty()),
                    }
                }
            }
        }
    }
}
