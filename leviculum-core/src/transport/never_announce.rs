//! Destinations that are never announced (+ciris, leviculum#47).
//!
//! [`Destination::never_announced`](crate::Destination::never_announced) marks
//! a destination whose existence is private. The transport keeps the marked
//! hashes: every frame that can name one is built or handed on here, and a
//! destination that is taken off leaves its hash behind in tables only the
//! transport knows.
//!
//! A child of `transport.rs`, so it reaches the tables and the action list
//! without either being opened up.
//!
//! ## Two stops
//!
//! **At the source.** The code that announces a destination, answers for it or
//! passes on what it heard about it asks [`Transport::is_never_announced`]
//! first: `NodeCore::announce_destination` and its variants, the management
//! schedule, the interface-up, peer-up and own-line announces, the path request
//! handler, and the reception of an announce, which is where a frame somebody
//! replays would otherwise enter the caches.
//!
//! **At the gate.** Whatever is still sent goes through
//! [`Transport::drain_actions`], the one place where frames leave the core, and
//! what names a marked hash is dropped there
//! ([`Transport::withhold_never_announced`]). So a path that is added later and
//! does not know the mark cannot leak it. The gate is also the only stop for
//! frames that are no announces: a host that dials or asks for its own private
//! address, and the path requests a relay raises by itself when it is handed a
//! packet for a destination it has no path to.
//!
//! A frame names a destination in its header, or, if it is a path request, in
//! the first bytes of what it asks for. A proof carries the hash of what it
//! proves and link traffic the link id, so neither is ever held back.
//!
//! ## What is forgotten
//!
//! A destination may have been an ordinary one before, here or on another node
//! with its key, and may have been heard as such. [`Transport::never_announce`]
//! drops what is cached and queued about it, or an announce that was waiting
//! for its turn would go out after the mark. Frames the driver took before that
//! are on their way and cannot be called back.

use alloc::boxed::Box;
use alloc::collections::BTreeSet;
use alloc::vec::Vec;

use super::{wire_type, Action, PacketType, Transport, TRUNCATED_HASHBYTES};
use crate::hex_fmt::HexShort;
use crate::packet::FLAG_HEADER_TYPE_MASK;
use crate::traits::{Clock, Storage};

type Hash = [u8; TRUNCATED_HASHBYTES];

/// The marked hashes, and how much the gate held back for them. Allocated with
/// the first one: a board marks none and pays one pointer.
#[derive(Debug, Default)]
pub(crate) struct NeverAnnounced {
    hashes: BTreeSet<Hash>,
    withheld: Withheld,
}

/// Frames the gate held back.
#[derive(Debug, Default, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Withheld {
    /// Announces. Any at all means a source that does not know the mark.
    pub announces: u64,
    /// Path requests, link requests and packets.
    pub other: u64,
}

impl NeverAnnounced {
    pub(super) fn heap_bytes(&self) -> usize {
        core::mem::size_of::<Self>() + crate::heap_census::btree_set_bytes(&self.hashes)
    }
}

/// The destination `frame` names in the clear: the one in its header, or the
/// one a path request asks for.
fn named_in<'a>(frame: &'a [u8], path_request_hash: &Hash) -> Option<&'a Hash> {
    let hash_at = |at: usize| -> Option<&'a Hash> {
        frame.get(at..at + TRUNCATED_HASHBYTES)?.try_into().ok()
    };
    let at = if frame.first()? & FLAG_HEADER_TYPE_MASK == 0 {
        2
    } else {
        2 + TRUNCATED_HASHBYTES
    };
    let destination = hash_at(at)?;
    if destination == path_request_hash {
        // Behind the destination and the context byte.
        hash_at(at + TRUNCATED_HASHBYTES + 1)
    } else {
        Some(destination)
    }
}

impl<C: Clock, S: Storage> Transport<C, S> {
    /// From here on nothing that names `hash` leaves this node. There is no
    /// way back: see the module.
    pub(crate) fn never_announce(&mut self, hash: Hash) {
        self.never_announced
            .get_or_insert_with(Box::default)
            .hashes
            .insert(hash);

        self.storage.remove_path(&hash);
        self.storage.remove_announce(&hash);
        self.storage.remove_announce_cache(&hash);
        self.held_announce_entries.remove(&hash);
        self.path_requests.forget_destination(&hash);
        self.forget_discovery_requesters(&hash);
        for held in self.interface_held_announces.values_mut() {
            held.remove(&hash);
        }
        for cap in self.interface_announce_caps.values_mut() {
            cap.queue.retain(|waiting| waiting.dst != hash);
        }
        for (_, pacer) in self
            .fresh_announce_pacers
            .iter_mut()
            .flat_map(|pacers| pacers.iter_mut())
        {
            pacer.queue.retain(|waiting| waiting.dst != hash);
        }
        self.tunnels.forget_everywhere(&hash);
    }

    /// Whether `hash` was ever registered as never announced.
    pub(crate) fn is_never_announced(&self, hash: &Hash) -> bool {
        self.never_announced
            .as_ref()
            .is_some_and(|never| never.hashes.contains(hash))
    }

    /// The gate: drop from `actions` every frame that names a marked hash.
    pub(super) fn withhold_never_announced(&mut self, actions: &mut Vec<Action>) {
        let Some(never) = self.never_announced.as_mut() else {
            return;
        };
        let path_request_hash = &self.path_request_hash;
        actions.retain(|action| {
            let (Action::SendPacket { data, .. } | Action::Broadcast { data, .. }) = action;
            let Some(hash) =
                named_in(data, path_request_hash).filter(|hash| never.hashes.contains(*hash))
            else {
                return true;
            };
            let packet_type = wire_type(data);
            if packet_type == PacketType::Announce {
                never.withheld.announces += 1;
            } else {
                never.withheld.other += 1;
            }
            crate::tracing::debug!(
                event = "NEVER_ANNOUNCE_WITHHELD",
                dst = %HexShort(hash),
                r#type = ?packet_type,
                len = data.len(),
            );
            false
        });
    }

    #[cfg(test)]
    pub(crate) fn never_announce_withheld(&self) -> Withheld {
        self.never_announced
            .as_ref()
            .map_or(Withheld::default(), |never| never.withheld)
    }

    /// Every place that can hold something about a destination, and whether it
    /// holds something about `hash`.
    #[cfg(test)]
    pub(crate) fn what_is_kept_about(&self, hash: &Hash) -> [(&'static str, bool); 10] {
        let queued = |mut hashes: alloc::boxed::Box<dyn Iterator<Item = Hash> + '_>| {
            hashes.any(|waiting| waiting == *hash)
        };
        [
            ("path", self.storage.has_path(hash)),
            ("announce table", self.storage.get_announce(hash).is_some()),
            (
                "announce cache",
                self.storage.get_announce_cache(hash).is_some(),
            ),
            (
                "put aside behind a path answer",
                self.held_announce_entries.contains_key(hash),
            ),
            (
                "in line for an answer",
                self.path_requests.somebody_waits_for(hash),
            ),
            (
                "search",
                self.storage.get_discovery_path_request(hash).is_some(),
            ),
            (
                "held back by the burst limit",
                self.interface_held_announces
                    .values()
                    .any(|held| held.contains_key(hash)),
            ),
            (
                "queue of a slow interface",
                queued(Box::new(
                    self.interface_announce_caps
                        .values()
                        .flat_map(|cap| cap.queue.iter().map(|waiting| waiting.dst)),
                )),
            ),
            (
                "queue of a fresh interface",
                queued(Box::new(
                    self.fresh_announce_pacers
                        .iter()
                        .flat_map(|pacers| pacers.iter())
                        .flat_map(|(_, pacer)| pacer.queue.iter().map(|waiting| waiting.dst)),
                )),
            ),
            (
                "tunnel",
                self.tunnels
                    .iter()
                    .any(|(_, tunnel)| tunnel.paths.contains_key(hash)),
            ),
        ]
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::identity::Identity;
    use crate::memory_storage::MemoryStorage;
    use crate::test_utils::{MockClock, TEST_TIME_MS};
    use crate::transport::{InterfaceId, TransportConfig};
    use rand_core::OsRng;

    const HIDDEN: Hash = [0x47; TRUNCATED_HASHBYTES];
    const OTHER: Hash = [0x11; TRUNCATED_HASHBYTES];
    const RELAY: Hash = [0x22; TRUNCATED_HASHBYTES];

    fn transport() -> Transport<MockClock, MemoryStorage> {
        Transport::new(
            TransportConfig::default(),
            MockClock::new(TEST_TIME_MS),
            MemoryStorage::with_defaults(),
            Identity::generate(&mut OsRng),
        )
    }

    /// Flags, hops, the relay it is handed to if any, destination, context,
    /// payload.
    fn frame(flags: u8, via: Option<Hash>, destination: Hash, payload: &[u8]) -> Vec<u8> {
        let mut raw = alloc::vec![flags | if via.is_some() { 0x50 } else { 0 }, 0];
        raw.extend(via.into_iter().flatten());
        raw.extend(destination);
        raw.push(0);
        raw.extend(payload);
        raw
    }

    /// What comes out of the core of `raw`, sent on one interface and on all.
    fn comes_out(t: &mut Transport<MockClock, MemoryStorage>, raw: &[u8]) -> usize {
        t.pending_actions.push(Action::SendPacket {
            iface: InterfaceId(0),
            data: raw.to_vec(),
            peer: None,
        });
        t.pending_actions.push(Action::Broadcast {
            data: raw.to_vec(),
            exclude_iface: None,
            exclude_peer: None,
            exclude_ifaces: Vec::new(),
        });
        t.drain_actions().len()
    }

    /// The gate by itself, on frames from a source that does not know the mark.
    #[test]
    fn a_frame_that_names_a_marked_destination_does_not_come_out() {
        let asked = |t: &Transport<MockClock, MemoryStorage>, via, hash: Hash, rest: usize| {
            let mut payload = hash.to_vec();
            payload.resize(TRUNCATED_HASHBYTES + rest, 0x99);
            frame(0x08, via, t.path_request_hash, &payload)
        };
        let mut t = transport();
        let naming = |t: &Transport<MockClock, MemoryStorage>, hash: Hash| {
            let mut all = Vec::new();
            for via in [None, Some(RELAY)] {
                // Data, announce, link request.
                for flags in [0x00, 0x01, 0x02] {
                    all.push(frame(flags, via, hash, &[0x33; 64]));
                }
                // As an end node asks, and as a transport node does.
                all.push(asked(t, via, hash, 16));
                all.push(asked(t, via, hash, 32));
            }
            all
        };
        for raw in naming(&t, HIDDEN) {
            assert_eq!(comes_out(&mut t, &raw), 2, "nothing is marked yet");
        }
        t.never_announce(HIDDEN);
        for raw in naming(&t, HIDDEN) {
            assert_eq!(comes_out(&mut t, &raw), 0, "{raw:02x?}");
        }
        assert_eq!(
            t.never_announce_withheld(),
            Withheld {
                announces: 4,
                other: 16
            }
        );
        for raw in naming(&t, OTHER) {
            assert_eq!(comes_out(&mut t, &raw), 2, "{raw:02x?}");
        }
        // A header cut short names nothing.
        let whole = frame(0x01, None, HIDDEN, &[]);
        for len in 0..2 + TRUNCATED_HASHBYTES {
            assert_eq!(comes_out(&mut t, &whole[..len]), 2, "{len} bytes");
        }
    }
}
