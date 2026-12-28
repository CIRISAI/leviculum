//! How much of what anybody can ask for costs a signature (+ciris,
//! leviculum#48).
//!
//! A proof of delivery is a signature, and to check one takes 50 µs and more.
//! Whoever was sent a packet, or saw it go by, can send any number of proofs
//! for it that are none. So the first few of a packet are looked at, whatever
//! else comes, and beyond that only so many for the whole node. One every other
//! millisecond, not all of a second's in one go: the right one comes only once,
//! and a few hundred wrong ones just before it would keep it out. To do that
//! somebody has to send thousands all the time.
//!
//! A question for the path to a destination of ours is answered with an
//! announce that is signed for it. Everybody who asks within 400 ms shares one,
//! which is no limit for a node with thousands of destinations. So there are only
//! so many a second, and an interface gets no more of them than it leaves for the
//! others.
//!
//! What a packet costs that was sealed for an older ratchet, or for none, is in
//! [`older_keys`](super::older_keys).

use alloc::vec::Vec;

use rand_core::CryptoRngCore;

use super::older_keys::OlderKeys;
use super::NodeCore;
use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::TriedKeys;
use crate::storage_types::ReceiptStatus;
use crate::traits::{Clock, Storage};

/// How many wrong proofs of one packet are looked at in any case.
const PROOFS_PER_PACKET: u8 = 8;

/// How many are, a second, of all those beyond.
const PROOFS_PER_SECOND: u32 = 500;

/// How many announces a second are signed because somebody asked for a path.
const ANSWERS_PER_SECOND: u32 = 1_000;

/// So many a second, one after the other. What nobody takes is there for as long.
#[derive(Default)]
struct PerSecond {
    /// What is gone, in thousandths: as many as there are in a second come back in
    /// a millisecond.
    gone: u64,
    at_ms: u64,
}

impl PerSecond {
    fn take(&mut self, limit: u32, now_ms: u64) -> bool {
        let limit = u64::from(limit);
        let back = now_ms.saturating_sub(self.at_ms).saturating_mul(limit);
        self.gone = self.gone.saturating_sub(back);
        self.at_ms = now_ms;
        let is_left = self.gone + 1_000 <= limit * 1_000;
        self.gone += if is_left { 1_000 } else { 0 };
        is_left
    }
}

/// How many announces were signed for whom in the second that is running.
#[derive(Default)]
struct Answers {
    second: u64,
    to: Vec<(usize, u32)>,
}

impl Answers {
    fn take(&mut self, interface: usize, now_ms: u64) -> bool {
        let second = now_ms / 1_000;
        if self.second != second {
            self.second = second;
            self.to.clear();
        }
        let left = ANSWERS_PER_SECOND.saturating_sub(self.to.iter().map(|(_, n)| n).sum());
        match self.to.iter_mut().find(|(to, _)| *to == interface) {
            Some((_, its)) if *its < left => *its += 1,
            None if left > 0 => self.to.push((interface, 1)),
            _ => return false,
        }
        true
    }
}

/// What the node has spent on others lately, and what waits for its turn. There is
/// none of it before the first who needs it.
#[derive(Default)]
pub(super) struct SpareChecks {
    proofs: PerSecond,
    answers: Answers,
    pub(super) older_keys: OlderKeys,
    /// The keys that the packet at hand was tried with before it came here.
    pub(super) keys_tried: Option<TriedKeys>,
}

impl SpareChecks {
    /// Whether to sign one more announce for who asks for a path on `interface`.
    pub(super) fn takes_question(&mut self, interface: usize, now_ms: u64) -> bool {
        self.answers.take(interface, now_ms)
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// Whether to look at one more proof of a packet that had `wrong` wrong
    /// ones.
    pub(super) fn takes_proof(&mut self, wrong: u8, now_ms: u64) -> bool {
        wrong < PROOFS_PER_PACKET || {
            let spare = self.spare_checks.get_or_insert_default();
            spare.proofs.take(PROOFS_PER_SECOND, now_ms)
        }
    }

    /// Whether to look at a proof of a single packet of ours. One that is
    /// proven needs no other.
    pub(super) fn takes_packet_proof(&mut self, packet: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        let now_ms = self.now_ms();
        let Some(receipt) = self.transport.get_receipt(packet) else {
            return true;
        };
        let wrong = receipt.wrong_proofs;
        receipt.status != ReceiptStatus::Delivered && self.takes_proof(wrong, now_ms)
    }

    /// What the packet at hand was tried with, or nothing any more.
    pub(super) fn set_keys_tried(&mut self, tried: Option<TriedKeys>) {
        match (tried, self.spare_checks.as_deref_mut()) {
            (None, None) => {}
            (None, Some(spare)) => spare.keys_tried = None,
            (tried, _) => self.spare_checks.get_or_insert_default().keys_tried = tried,
        }
    }

    /// Count a wrong proof of a single packet of ours. Whether it is the first,
    /// which is the one that the host hears of.
    pub(super) fn is_first_wrong_proof(&mut self, packet: &[u8; TRUNCATED_HASHBYTES]) -> bool {
        let Some(mut receipt) = self.transport.get_receipt(packet).cloned() else {
            return true;
        };
        let is_first = receipt.wrong_proofs == 0;
        receipt.wrong_proofs = receipt.wrong_proofs.saturating_add(1);
        self.storage_mut().set_receipt(*packet, receipt);
        is_first
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::boxed::Box;
    use std::vec::Vec;

    use rand_core::{OsRng, RngCore};

    use super::*;
    use crate::announce::ReceivedAnnounce;
    use crate::constants::{MTU, PATH_REQUEST_GRACE_MS};
    use crate::destination::{Destination, DestinationType, Direction, ProofStrategy};
    use crate::identity::Identity;
    use crate::link::LinkId;
    use crate::memory_storage::MemoryStorage;
    use crate::node::{DeliveryError, NodeCoreBuilder, NodeEvent};
    use crate::packet::{build_proof_packet, packet_hash, Packet, PacketContext, PacketType};
    use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
    use crate::transport::{Action, InterfaceId, PathEntry, TickOutput};
    use crate::DestinationHash;

    type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

    fn node() -> Node {
        let clock = MockClock::new(TEST_TIME_MS);
        let mut node = NodeCoreBuilder::new().build(OsRng, clock, MemoryStorage::with_defaults());
        node.transport
            .register_interface(Box::new(MockInterface::new("if0", 1)));
        node
    }

    fn frames(output: &TickOutput) -> Vec<Vec<u8>> {
        let data = |action: &Action| match action {
            Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => data.clone(),
        };
        output.actions.iter().map(data).collect()
    }

    fn packed(packet: &Packet) -> Vec<u8> {
        let mut buf = [0u8; MTU];
        let len = packet.pack(&mut buf).unwrap();
        buf[..len].to_vec()
    }

    /// A destination that proves what it gets, on a node of its own.
    fn prover(app: &str) -> (Node, DestinationHash, Identity) {
        let identity = Identity::generate(&mut OsRng);
        let mut dest = Destination::new(
            Some(identity.clone()),
            Direction::In,
            DestinationType::Single,
            app,
            &["proof"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        dest.set_proof_strategy(ProofStrategy::All);
        let hash = *dest.hash();
        let mut node = node();
        node.register_destination(dest);
        (node, hash, identity)
    }

    /// A node that waits for the proof of a packet, and who can prove it.
    struct Waiting {
        node: Node,
        /// Whom the packet went to: a destination, or a link.
        to: [u8; TRUNCATED_HASHBYTES],
        hash: [u8; 32],
        signs: Identity,
        on_link: bool,
    }

    impl Waiting {
        fn for_a_packet() -> Self {
            let (_, to, signs) = prover("single");
            let mut node = node();
            let public = Identity::from_public_key_bytes(&signs.public_key_bytes()).unwrap();
            node.remember_identity(to, public);
            node.transport.insert_path(
                to.into_bytes(),
                PathEntry {
                    hops: 1,
                    expires_ms: u64::MAX,
                    interface_index: 0,
                    random_blobs: Vec::new(),
                    next_hop: None,
                    via_peer: None,
                },
            );
            let (id, _) = node.send_single_packet(&to, b"is it there?").unwrap();
            let hash = node.transport.get_receipt(&id).unwrap().packet_hash;
            Self {
                node,
                to: to.into_bytes(),
                hash,
                signs,
                on_link: false,
            }
        }

        fn for_a_links_packet() -> Self {
            let (mut far, to, signs) = prover("link");
            let mut node = node();
            let key = signs.ed25519_verifying().to_bytes();
            let (link, _, output) = node.connect(to, &key).unwrap();
            let mut on_their_way = frames(&output);
            for _ in 0..4 {
                let back: Vec<_> = on_their_way
                    .iter()
                    .flat_map(|raw| frames(&far.handle_packet(InterfaceId(0), raw)))
                    .collect();
                on_their_way = back
                    .iter()
                    .flat_map(|raw| frames(&node.handle_packet(InterfaceId(0), raw)))
                    .collect();
            }
            assert_eq!(node.active_link_count(), 1);
            let (hash, output) = node.send_packet_on_link(&link, b"is it there?").unwrap();
            let sent = frames(&output);
            assert_eq!(packet_hash(&sent[0]), hash);
            Self {
                node,
                to: LinkId::into_bytes(link),
                hash,
                signs,
                on_link: true,
            }
        }

        fn proof(&self, signature: &[u8; 64], context: PacketContext) -> Vec<u8> {
            let mut data = self.hash.to_vec();
            data.extend_from_slice(signature);
            let mut packet = build_proof_packet(&self.to, &data);
            packet.context = context;
            if self.on_link {
                packet.flags.dest_type = DestinationType::Link;
            }
            packed(&packet)
        }

        fn right_proof(&self) -> Vec<u8> {
            let signature = self.signs.sign(&self.hash).unwrap();
            self.proof(&signature, PacketContext::None)
        }

        /// So many wrong ones, no two alike. How many of them the host heard of.
        fn gets_wrong_proofs(&mut self, count: u32) -> usize {
            let wrong = |event: &NodeEvent| {
                matches!(
                    event,
                    NodeEvent::DeliveryFailed {
                        error: DeliveryError::InvalidProof,
                        ..
                    }
                )
            };
            let mut heard = 0;
            for _ in 0..count {
                let mut signature = [0u8; 64];
                OsRng.fill_bytes(&mut signature);
                let raw = self.proof(&signature, PacketContext::None);
                let output = self.node.handle_packet(InterfaceId(0), &raw);
                heard += output.events.iter().filter(|e| wrong(e)).count();
            }
            heard
        }

        /// Whether a proof tells the host that the packet has arrived.
        fn is_proven_by(&mut self, raw: &[u8]) -> bool {
            let output = self.node.handle_packet(InterfaceId(0), raw);
            output.events.iter().any(|event| {
                matches!(
                    event,
                    NodeEvent::PacketDeliveryConfirmed { .. }
                        | NodeEvent::LinkDeliveryConfirmed { .. }
                )
            })
        }
    }

    const FIRST: u32 = PROOFS_PER_PACKET as u32;

    /// Whoever knows a packet can't have us check any number of signatures for
    /// it, and has to send them all the time to keep the right one out.
    #[test]
    fn only_so_many_wrong_proofs_are_looked_at() {
        for new in [Waiting::for_a_packet, Waiting::for_a_links_packet] {
            for (wrong, later_ms, is_proven) in [
                (FIRST + PROOFS_PER_SECOND - 1, 0, true),
                (FIRST + PROOFS_PER_SECOND, 0, false),
                (FIRST + PROOFS_PER_SECOND, 1, false),
                (FIRST + PROOFS_PER_SECOND, 2, true),
                (FIRST + 5 * PROOFS_PER_SECOND, 2, true),
            ] {
                let mut waiting = new();
                let _ = waiting.gets_wrong_proofs(wrong);
                waiting.node.transport.clock().advance(later_ms);
                let right = waiting.right_proof();
                let proven = waiting.is_proven_by(&right);
                assert_eq!(proven, is_proven, "{wrong}, {later_ms} ms later");
            }
        }
    }

    /// The first few of a packet are looked at whatever comes for another.
    #[test]
    fn each_packet_has_a_few_of_its_own() {
        let mut waiting = Waiting::for_a_packet();
        let _ = waiting.gets_wrong_proofs(FIRST + 5 * PROOFS_PER_SECOND);
        let first = (waiting.hash, waiting.right_proof());
        let to = DestinationHash::new(waiting.to);
        let (id, _) = waiting.node.send_single_packet(&to, b"and this?").unwrap();
        waiting.hash = waiting.node.transport.get_receipt(&id).unwrap().packet_hash;
        let _ = waiting.gets_wrong_proofs(FIRST - 1);
        let right = waiting.right_proof();
        assert!(waiting.is_proven_by(&right));
        waiting.hash = first.0;
        assert!(!waiting.is_proven_by(&first.1));
    }

    /// A host hears once that a proof was wrong, and once that one was right.
    #[test]
    fn a_host_hears_of_it_once() {
        let mut waiting = Waiting::for_a_packet();
        assert_eq!(waiting.gets_wrong_proofs(3), 1);
        let right = waiting.right_proof();
        assert!(waiting.is_proven_by(&right));
        assert_eq!(waiting.gets_wrong_proofs(3), 0);
        let signature = waiting.signs.sign(&waiting.hash).unwrap();
        let again = waiting.proof(&signature, PacketContext::Request);
        assert!(!waiting.is_proven_by(&again));
    }

    /// RNS.Destination.hash(None, "rnstransport", "path", "request").
    const QUESTIONS: [u8; TRUNCATED_HASHBYTES] = [
        0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27,
        0x61,
    ];

    fn question(about: &DestinationHash, number: u128) -> Vec<u8> {
        let mut data = about.as_bytes().to_vec();
        data.extend_from_slice(&number.to_be_bytes());
        let mut packet = build_proof_packet(&QUESTIONS, &data);
        packet.flags.packet_type = PacketType::Data;
        packet.flags.dest_type = DestinationType::Plain;
        packed(&packet)
    }

    /// The answers that a node gives after the time it waits for others.
    fn answers(node: &mut Node) -> Vec<Packet> {
        node.transport.clock().advance(PATH_REQUEST_GRACE_MS);
        let sent = frames(&node.handle_timeout());
        let sent = sent.iter().filter_map(|raw| Packet::unpack(raw).ok());
        sent.filter(|p| p.context == PacketContext::PathResponse)
            .collect()
    }

    /// Questions for more destinations than that are answered in the next
    /// second, and nobody uses up the answers for all the others.
    #[test]
    fn only_so_many_questions_are_answered() {
        let mut node = node();
        node.transport
            .register_interface(Box::new(MockInterface::new("if1", 2)));
        let ours: Vec<DestinationHash> = (0..=ANSWERS_PER_SECOND)
            .map(|_| {
                let dest = Destination::new(
                    Some(Identity::generate(&mut OsRng)),
                    Direction::In,
                    DestinationType::Single,
                    "one",
                    &["of", "many"],
                )
                .unwrap();
                let hash = *dest.hash();
                node.register_destination(dest);
                hash
            })
            .collect();
        let mut asked = 0u128;
        let mut ask = |node: &mut Node, interface: usize, about: &[DestinationHash]| {
            for hash in about {
                asked += 1;
                let _ = node.handle_packet(InterfaceId(interface), &question(hash, asked));
            }
        };
        let half = ANSWERS_PER_SECOND as usize / 2;
        ask(&mut node, 0, &ours);
        // Those that have no answer yet, for one that is due does for all.
        ask(&mut node, 1, &ours[half..]);
        assert_eq!(answers(&mut node).len(), half + half / 2);
        ask(&mut node, 0, &ours[..1]);
        assert_eq!(answers(&mut node).len(), 0);
        ask(&mut node, 1, &ours[..1]);
        assert_eq!(answers(&mut node).len(), 0);
        node.transport.clock().advance(1_000);
        ask(&mut node, 0, &ours[..1]);
        assert_eq!(answers(&mut node).len(), 1);
    }

    /// However many interfaces ask, and however much each of them. The first ones
    /// leave something for whoever comes later.
    #[test]
    fn all_the_answers_are_so_many() {
        let most = ANSWERS_PER_SECOND as usize;
        for each in [1, 3, most] {
            let mut answers = Answers::default();
            let mut take = |to| (0..each).filter(|_| answers.take(to, 0)).count();
            let had: Vec<usize> = (0..2 * most).map(&mut take).collect();
            assert_eq!(had.iter().sum::<usize>(), most, "{each}");
            assert!(
                had[..5].iter().all(|n| *n >= each.min(30)),
                "{:?}",
                &had[..5]
            );
        }
    }

    /// An answer can bring a new ratchet as any announce does. Who has heard it
    /// uses it also after this node has started again.
    #[test]
    fn a_ratchet_that_an_answer_brings_is_stored() {
        const HALF_AN_HOUR_MS: u64 = 1_800_000;
        let mut node = node();
        let identity = Identity::generate(&mut OsRng);
        let dest = |identity: &Identity| {
            let identity = Some(identity.clone());
            let (direction, kind) = (Direction::In, DestinationType::Single);
            Destination::new(identity, direction, kind, "a", &["ratchet"]).unwrap()
        };
        let mut ours = dest(&identity);
        ours.enable_ratchets(&mut OsRng, TEST_TIME_MS).unwrap();
        let hash = *ours.hash();
        node.register_destination(ours);
        let mut told = Vec::new();
        for n in 0..3 {
            let _ = node.handle_packet(InterfaceId(0), &question(&hash, n));
            let answer = answers(&mut node).pop().expect("an answer");
            let announce = ReceivedAnnounce::from_packet(&answer).unwrap();
            told.insert(0, *announce.ratchet().expect("with a ratchet"));

            let storage = node.transport.storage();
            let stored = storage.load_dest_ratchet_keys(hash.as_bytes());
            let mut again = dest(&identity);
            let count = again.load_ratchets_signed(&stored.expect("it is stored"));
            assert_eq!(count.unwrap(), told.len());
            assert_eq!(again.current_ratchet_public(), Some(told[0]));
            // It seals for itself with that one too.
            assert_eq!(storage.get_known_ratchet(hash.as_bytes()), Some(told[0]));

            // To store them takes a signature, and there is no need while it is the
            // same one.
            let storage = node.transport.storage_mut();
            storage.store_dest_ratchet_keys(hash.into_bytes(), Vec::from([1]));
            let _ = node.handle_packet(InterfaceId(0), &question(&hash, 10 + n));
            assert_eq!(answers(&mut node).len(), 1);
            let stored = node
                .transport
                .storage()
                .load_dest_ratchet_keys(hash.as_bytes());
            assert_eq!(stored, Some(Vec::from([1])));
            node.transport.clock().advance(HALF_AN_HOUR_MS);
        }
    }

    #[test]
    fn so_many_in_a_second() {
        let mut per_second = PerSecond::default();
        let mut taken = |now| (0..10).filter(|_| per_second.take(4, now)).count();
        assert_eq!(taken(TEST_TIME_MS), 4);
        assert_eq!(taken(TEST_TIME_MS + 249), 0);
        assert_eq!(taken(TEST_TIME_MS + 250), 1);
        assert_eq!(taken(TEST_TIME_MS + 1_000), 3);
        assert_eq!(taken(TEST_TIME_MS + 100_000), 4, "no more than a second's");
        // A clock that is set back does not end it.
        assert_eq!(taken(TEST_TIME_MS), 0);
        assert_eq!(taken(TEST_TIME_MS + 500), 2);
    }
}
