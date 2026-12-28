//! Packets that wait for their destination's older ratchets (+ciris,
//! leviculum#48).
//!
//! A destination with ratchets keeps up to 512 of them, and a packet does not
//! say which one it was sealed for. To try them all takes 25 ms, and one that
//! was sealed for none, which anybody can send, takes no less. So a packet is
//! tried with the newest keys when it comes in. One that they do not open waits
//! here for the others, a few at a time, while everything else goes on.
//!
//! Whoever sends packets that nothing opens is not to keep the others waiting.
//! So the interfaces take turns, and on each it is the turn of the packet that
//! was tried with the fewest keys. When there is no room, the one that was tried
//! with the most has to go, of the interface that has the most here. So a flood
//! costs the oldest keys first.

use alloc::boxed::Box;
use alloc::vec::Vec;

use rand_core::CryptoRngCore;

use super::{NodeCore, NodeEvent, SingleDestPlaintext};
use crate::constants::{
    AES_BLOCK_SIZE, HEADER_MINSIZE, MTU, TOKEN_OVERHEAD, TRUNCATED_HASHBYTES, X25519_KEY_SIZE,
};
use crate::destination::Destination;
use crate::packet::Packet;
use crate::traits::{Clock, Storage};
use crate::transport::{DropReason, TransportEvent};
use crate::DestinationHash;

/// How many keys are tried at a time.
const AT_ONCE: usize = 8;

/// The time from one try to the next. With [`AT_ONCE`]: 800 keys a second.
const STEP_MS: u64 = 10;

/// How many packets wait at most.
const ROOM: usize = 64;

struct Waiting {
    packet: Box<Packet>,
    raw_hash: Option<[u8; 32]>,
    interface_index: usize,
    /// How many of the older ratchets it was tried with. If there is a new one
    /// in the meantime, one is tried twice and none is left out.
    tried: usize,
    /// When it is the turn of its interface: the lowest one goes first.
    turn: u64,
    /// The peer it came from, if there is one, once a proof is wanted.
    proof_to: Option<Option<[u8; TRUNCATED_HASHBYTES]>>,
}

#[derive(Default)]
pub(super) struct OlderKeys {
    /// In the order they came in.
    waiting: Vec<Waiting>,
    /// When the next one is tried.
    due_ms: u64,
    /// The turn that nobody has yet.
    end: u64,
}

/// Whether to try a packet for `dest` with older ratchets, when the newest do not
/// open it. What has the wrong length was sealed for none, and one that is longer
/// than any that a node may send would take longer for each key.
pub(super) fn may_open(dest: &Destination, packet: &Packet) -> bool {
    let len = packet.data.len();
    let sealed = len.saturating_sub(X25519_KEY_SIZE + TOKEN_OVERHEAD);
    let is_whole = sealed > 0 && sealed.is_multiple_of(AES_BLOCK_SIZE);
    dest.has_older_ratchets() && is_whole && len <= MTU - HEADER_MINSIZE
}

impl OlderKeys {
    /// The one that has to make room, which may be the new one itself.
    fn put(&mut self, mut new: Waiting) -> Option<Waiting> {
        let its = |w: &&Waiting| w.interface_index == new.interface_index;
        new.turn = match self.waiting.iter().find(its) {
            Some(other) => other.turn,
            None => self.last_turn(),
        };
        self.waiting.push(new);
        if self.waiting.len() <= ROOM {
            return None;
        }
        let here = |interface: usize| {
            let its = |w: &&Waiting| w.interface_index == interface;
            self.waiting.iter().filter(its).count()
        };
        // Of several alike the last one, which has waited the shortest.
        let most = |(_, w): &(usize, &Waiting)| (here(w.interface_index), w.tried);
        let (at, _) = self.waiting.iter().enumerate().max_by_key(most)?;
        Some(self.waiting.remove(at))
    }

    /// After all the others.
    fn last_turn(&mut self) -> u64 {
        self.end += 1;
        self.end
    }

    /// Whose turn it is, of several alike the first one. Its interface has the
    /// next one after all the others.
    fn next(&mut self) -> Option<usize> {
        let waiting = self.waiting.iter().enumerate();
        let (at, next) = waiting.min_by_key(|(_, w)| (w.turn, w.tried))?;
        let interface = next.interface_index;
        let turn = self.last_turn();
        for its in &mut self.waiting {
            if its.interface_index == interface {
                its.turn = turn;
            }
        }
        Some(at)
    }

    /// The proof of the packet that came in last waits for its keys as well.
    pub(super) fn wants_proof(
        &mut self,
        packet_hash: &[u8; 32],
        peer: Option<[u8; TRUNCATED_HASHBYTES]>,
    ) {
        if let Some(last) = self.waiting.last_mut() {
            if last.raw_hash.as_ref() == Some(packet_hash) {
                last.proof_to = Some(peer);
            }
        }
    }

    fn due_ms(&self) -> Option<u64> {
        (!self.waiting.is_empty()).then_some(self.due_ms)
    }
}

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// `packet` waits for its turn, and is not proven until then.
    pub(super) fn wait_for_older_keys(
        &mut self,
        packet: Box<Packet>,
        raw_hash: Option<[u8; 32]>,
        interface_index: usize,
    ) {
        self.undecrypted_packet = raw_hash.map(Box::new);
        let spare = self.spare_checks.get_or_insert_default();
        let gone = spare.older_keys.put(Waiting {
            packet,
            raw_hash,
            interface_index,
            tried: 0,
            turn: 0,
            proof_to: None,
        });
        if let Some(gone) = gone {
            self.give_up(gone);
        }
    }

    /// The host hears of one that nothing has opened.
    fn give_up(&mut self, gone: Waiting) {
        self.transport.record_node_layer_drop(
            gone.raw_hash.as_ref(),
            &gone.packet,
            gone.interface_index,
            DropReason::SingleDecryptFail,
        );
        self.events.push(NodeEvent::PacketUndecryptable {
            destination: DestinationHash::new(gone.packet.destination_hash),
            len: gone.packet.data.len(),
            interface_index: gone.interface_index,
        });
    }

    /// When the next keys are tried.
    pub(super) fn older_keys_deadline(&self) -> Option<u64> {
        self.spare_checks.as_deref()?.older_keys.due_ms()
    }

    /// Try the packet whose turn it is with some more keys, if it is time.
    pub(super) fn try_older_keys(&mut self, now_ms: u64) {
        let Some(spare) = self.spare_checks.as_deref_mut() else {
            return;
        };
        let older = &mut spare.older_keys;
        if older.due_ms > now_ms {
            return;
        }
        // The host may have taken back a destination since.
        let destinations = &self.destinations;
        let to = |w: &Waiting| destinations.get(&DestinationHash::new(w.packet.destination_hash));
        older.waiting.retain(|w| to(w).is_some());
        let Some(at) = older.next() else {
            return;
        };
        let next = &mut older.waiting[at];
        let opened = match to(next) {
            Some(dest) => dest.decrypt_older(next.packet.data.as_slice(), next.tried, AT_ONCE),
            None => return,
        };
        // Counted from here: a key may take a slow machine more than a step.
        older.due_ms = self.transport.clock().now_ms().saturating_add(STEP_MS);
        if let Ok(None) = opened {
            next.tried += AT_ONCE;
            return;
        }
        let done = older.waiting.remove(at);
        let Ok(Some(plaintext)) = opened else {
            self.give_up(done);
            return;
        };
        // From here on it is as if it had just come in.
        let destination = done.packet.destination_hash;
        self.pending_single_dest_plaintext = Some(SingleDestPlaintext {
            dest_hash: destination,
            plaintext,
            ratchet_used: true,
        });
        self.handle_transport_event(TransportEvent::PacketReceived {
            destination_hash: destination,
            packet: done.packet,
            interface_index: done.interface_index,
            raw_hash: done.raw_hash,
        });
        if let (Some(packet_hash), Some(peer)) = (done.raw_hash, done.proof_to) {
            self.handle_transport_event(TransportEvent::ProofRequested {
                packet_hash,
                destination_hash: destination,
                interface_index: done.interface_index,
                peer,
            });
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::boxed::Box;
    use std::vec::Vec;

    use rand_core::{OsRng, RngCore};

    use super::*;
    use crate::constants::MTU;
    use crate::destination::{Destination, DestinationType, Direction, ProofStrategy, TriedKeys};
    use crate::identity::Identity;
    use crate::memory_storage::MemoryStorage;
    use crate::node::{NodeCoreBuilder, PrecomputedRx};
    use crate::packet::{build_proof_packet, PacketType};
    use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
    use crate::transport::{Action, InterfaceId, TickOutput};

    type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

    const INTERFACES: u8 = 200;

    /// A node with a destination, and all its keys as others see them: the
    /// newest first, the identity's own last.
    struct Keys {
        node: Node,
        to: DestinationHash,
        identity: Identity,
        ratchets: Vec<[u8; 32]>,
    }

    impl Keys {
        fn new(count: usize) -> Self {
            let identity = Identity::generate(&mut OsRng);
            let public = Identity::from_public_key_bytes(&identity.public_key_bytes()).unwrap();
            let mut dest = Destination::new(
                Some(identity),
                Direction::In,
                DestinationType::Single,
                "older",
                &["keys"],
            )
            .unwrap();
            dest.set_proof_strategy(ProofStrategy::All);
            dest.set_ratchet_interval(1_000);
            let mut ratchets = Vec::new();
            for n in 0..count as u64 {
                if n == 0 {
                    dest.enable_ratchets(&mut OsRng, 0).unwrap();
                } else {
                    assert!(dest.rotate_ratchet_if_needed(&mut OsRng, n * 1_000));
                }
                ratchets.insert(0, dest.current_ratchet_public().unwrap());
            }
            let clock = MockClock::new(TEST_TIME_MS);
            let mut node =
                NodeCoreBuilder::new().build(OsRng, clock, MemoryStorage::with_defaults());
            for n in 0..INTERFACES {
                node.transport
                    .register_interface(Box::new(MockInterface::new("if", n)));
            }
            let to = *dest.hash();
            node.register_destination(dest);
            Self {
                node,
                to,
                identity: public,
                ratchets,
            }
        }

        /// A packet for the ratchet at `key`, or for the identity's own key.
        fn sealed(&self, key: Option<&[u8; 32]>, payload: &[u8]) -> Vec<u8> {
            let sealed = self
                .identity
                .encrypt_for_destination(payload, key, &mut OsRng)
                .unwrap();
            let mut packet = build_proof_packet(&self.to.into_bytes(), &sealed);
            packet.flags.packet_type = PacketType::Data;
            let mut buf = [0u8; MTU];
            let len = packet.pack(&mut buf).unwrap();
            buf[..len].to_vec()
        }

        /// One for a key that this destination does not have.
        fn for_nobody(&self) -> Vec<u8> {
            let mut other = [0; 32];
            OsRng.fill_bytes(&mut other);
            self.sealed(Some(&Destination::ratchet_public_key(&other)), b"?")
        }

        fn waiting(&self) -> usize {
            let spare = self.node.spare_checks.as_deref();
            spare.map_or(0, |spare| spare.older_keys.waiting.len())
        }

        fn receive(&mut self, raw: &[u8]) -> Seen {
            self.receive_on(0, raw)
        }

        fn receive_on(&mut self, interface: usize, raw: &[u8]) -> Seen {
            Seen::of(&self.node.handle_packet(InterfaceId(interface), raw))
        }

        /// One that nothing opens comes in there.
        fn is_flooded_on(&mut self, interface: usize) -> Seen {
            let raw = self.for_nobody();
            self.receive_on(interface, &raw)
        }

        /// The next step is due, or nothing.
        fn step(&mut self) -> Seen {
            self.node.transport.clock().advance(STEP_MS);
            Seen::of(&self.node.handle_timeout())
        }

        /// Let the node do what is due until nothing is, and say how long that
        /// took.
        fn wait(&mut self) -> (u64, Seen) {
            let start = self.node.now_ms();
            let mut seen = Seen::default();
            while let Some(due) = self.node.older_keys_deadline() {
                // The driver goes by this.
                assert!(self.node.next_deadline().is_some_and(|next| next <= due));
                // It may come earlier for something else, and then it is too soon.
                for at in [due.saturating_sub(1), due] {
                    let now = self.node.now_ms();
                    self.node.transport.clock().set(at.max(now));
                    seen.add(Seen::of(&self.node.handle_timeout()));
                }
            }
            (self.node.now_ms() - start, seen)
        }
    }

    /// What a host and the wire get to see of packets.
    #[derive(Default, Debug, PartialEq, Eq)]
    struct Seen {
        opened: Vec<Vec<u8>>,
        not_opened: usize,
        proofs: usize,
    }

    impl Seen {
        fn of(output: &TickOutput) -> Self {
            let mut seen = Self::default();
            for event in &output.events {
                match event {
                    NodeEvent::PacketReceived { data, .. } => seen.opened.push(data.clone()),
                    NodeEvent::PacketUndecryptable { .. } => seen.not_opened += 1,
                    _ => {}
                }
            }
            for action in &output.actions {
                let (Action::Broadcast { data, .. } | Action::SendPacket { data, .. }) = action;
                let packet = Packet::unpack(data).unwrap();
                seen.proofs += usize::from(packet.flags.packet_type == PacketType::Proof);
            }
            seen
        }

        fn add(&mut self, more: Self) {
            self.opened.extend(more.opened);
            self.not_opened += more.not_opened;
            self.proofs += more.proofs;
        }

        /// One packet, opened and proven.
        fn one(payload: &[u8]) -> Self {
            Self {
                opened: Vec::from([payload.to_vec()]),
                not_opened: 0,
                proofs: 1,
            }
        }
    }

    #[test]
    fn a_packet_for_the_newest_keys_is_open_at_once() {
        let mut keys = Keys::new(100);
        for key in [Some(0), Some(1), None] {
            let ratchet = key.map(|n: usize| keys.ratchets[n]);
            let raw = keys.sealed(ratchet.as_ref(), b"now");
            assert_eq!(keys.receive(&raw), Seen::one(b"now"));
            assert_eq!(keys.node.older_keys_deadline(), None);
        }
    }

    /// The older the key, the longer it takes, and never many keys at a time.
    #[test]
    fn a_packet_for_an_older_key_has_to_wait() {
        let mut keys = Keys::new(100);
        for (key, steps) in [(2, 0), (9, 0), (10, 1), (59, 7), (99, 12)] {
            let ratchet = keys.ratchets[key];
            let raw = keys.sealed(Some(&ratchet), b"later");
            assert_eq!(keys.receive(&raw), Seen::default());
            // It is there only once, however often it comes in.
            assert_eq!(keys.receive(&raw), Seen::default());
            assert_eq!(keys.wait(), (steps * STEP_MS, Seen::one(b"later")), "{key}");
            // Nothing else was tried just before.
            keys.node.transport.clock().advance(STEP_MS);
        }
    }

    /// The host hears once of a packet that no key opens, after the last of
    /// them, and nobody gets a proof.
    #[test]
    fn a_packet_for_no_key_is_dropped_in_the_end() {
        let mut keys = Keys::new(100);
        let raw = keys.for_nobody();
        assert_eq!(keys.receive(&raw), Seen::default());
        let dropped = |keys: &Keys| keys.node.transport_stats().drops_single_decrypt_fail();
        assert_eq!(dropped(&keys), 0);
        let not_opened = Seen {
            not_opened: 1,
            ..Seen::default()
        };
        assert_eq!(keys.wait(), (12 * STEP_MS, not_opened));
        assert_eq!(dropped(&keys), 1);
    }

    /// With no older ratchets there is nothing to wait for.
    #[test]
    fn a_destination_with_few_keys_says_so_at_once() {
        for count in [0, 1, 2] {
            let mut keys = Keys::new(count);
            let raw = keys.for_nobody();
            assert_eq!(keys.receive(&raw).not_opened, 1);
            assert_eq!(keys.node.older_keys_deadline(), None);
        }
    }

    /// What waits is limited. Whoever floods a node makes room for the others,
    /// and gives way to them.
    #[test]
    fn a_flood_does_not_keep_out_what_comes_elsewhere() {
        for key in [2, 9, 10, 59, 99] {
            let mut keys = Keys::new(100);
            for n in 0..200 {
                let dropped = usize::from(n >= ROOM);
                assert_eq!(keys.is_flooded_on(0).not_opened, dropped, "{n}");
            }
            assert_eq!(keys.waiting(), ROOM);
            let ratchet = keys.ratchets[key];
            let raw = keys.sealed(Some(&ratchet), b"elsewhere");
            let gone = keys.receive_on(1, &raw);
            assert_eq!((gone.not_opened, gone.opened.len()), (1, 0));
            // It has every other turn, whatever goes on coming.
            let mut steps = 0;
            let mut seen = Seen::default();
            while seen.opened.is_empty() {
                assert!(steps < 100, "{key}");
                (0..5).for_each(|_| drop(keys.is_flooded_on(0)));
                seen = keys.step();
                steps += 1;
            }
            assert_eq!(seen.opened, [b"elsewhere"]);
            assert_eq!(seen.proofs, 1);
            assert!(steps <= 2 * (1 + (key - 2) / AT_ONCE), "{key}: {steps}");
        }
    }

    /// Those that come after the others on one line are tried with the next few
    /// keys first. In a flood of 50 a second, there is time for 16 of the older
    /// ones and no more.
    #[test]
    fn the_newer_keys_have_their_turn_beside_a_flood() {
        for (key, opens) in [(2, true), (9, true), (17, true), (99, false)] {
            let mut keys = Keys::new(100);
            let ratchet = keys.ratchets[key];
            let raw = keys.sealed(Some(&ratchet), b"beside it");
            let mut seen = Seen::default();
            for n in 0..500 {
                if n == 200 {
                    seen.add(keys.receive(&raw));
                }
                if n % 2 == 0 {
                    seen.add(keys.is_flooded_on(0));
                }
                seen.add(keys.step());
                assert!(keys.waiting() <= ROOM);
            }
            assert_eq!(seen.opened.len(), usize::from(opens), "{key}");
        }
    }

    /// Nothing more comes, and yet a packet does not wait until those before it
    /// were tried with all there is.
    #[test]
    fn who_was_tried_the_least_goes_first() {
        let mut keys = Keys::new(100);
        for _ in 0..40 {
            assert_eq!(keys.is_flooded_on(0), Seen::default());
        }
        (0..5).for_each(|_| assert_eq!(keys.step(), Seen::default()));
        let ratchet = keys.ratchets[9];
        let raw = keys.sealed(Some(&ratchet), b"at once");
        assert_eq!(keys.receive(&raw), Seen::default());
        // 35 others were not tried yet, and came before it.
        for _ in 0..35 {
            assert_eq!(keys.step(), Seen::default());
        }
        assert_eq!(keys.step(), Seen::one(b"at once"));
    }

    /// More comes on one line than there is room for, before the next few keys are
    /// tried. What was there before all that stays.
    #[test]
    fn who_was_there_first_stays() {
        let mut keys = Keys::new(100);
        let ratchet = keys.ratchets[9];
        let raw = keys.sealed(Some(&ratchet), b"first");
        assert_eq!(keys.receive(&raw), Seen::default());
        for _ in 0..3 * ROOM {
            keys.is_flooded_on(0);
        }
        assert_eq!(keys.step(), Seen::one(b"first"));
    }

    /// Whoever has the most here makes the room, with what was tried the most.
    #[test]
    fn who_has_the_most_makes_room() {
        let mut keys = Keys::new(100);
        let ratchet = keys.ratchets[99];
        // The first one of 40 is tried once, and those of the others not at all.
        let raw = keys.sealed(Some(&ratchet), b"the most tried");
        assert_eq!(keys.receive(&raw), Seen::default());
        assert_eq!(keys.step(), Seen::default());
        for n in 1..ROOM {
            assert_eq!(keys.is_flooded_on(usize::from(n >= 40)), Seen::default());
        }
        let gone = |keys: &Keys| {
            let spare = keys.node.spare_checks.as_deref().unwrap();
            let waiting = &spare.older_keys.waiting;
            let is_there = waiting.iter().any(|w| w.tried > 0);
            let here = waiting.iter().filter(|w| w.interface_index == 0).count();
            (!is_there, here)
        };
        assert_eq!(gone(&keys), (false, 40));
        assert_eq!(keys.is_flooded_on(1).not_opened, 1);
        assert_eq!(gone(&keys), (true, 39));
        // Nobody has more than the others now but the first: a new one of its own
        // is the last one in, and goes again.
        assert_eq!(keys.is_flooded_on(0).not_opened, 1);
        assert_eq!(gone(&keys), (true, 39));
    }

    /// However many new neighbours come, each with a packet: the others have their
    /// turns as well.
    #[test]
    fn new_interfaces_do_not_keep_the_others_waiting() {
        let mut keys = Keys::new(100);
        let ratchet = keys.ratchets[40];
        let raw = keys.sealed(Some(&ratchet), b"in between");
        assert_eq!(keys.receive(&raw), Seen::default());
        let mut opened = 0;
        for n in 1..INTERFACES {
            assert_eq!(keys.is_flooded_on(n.into()).opened.len(), 0);
            opened += keys.step().opened.len();
        }
        assert_eq!(opened, 1);
    }

    /// What no key can open for its length does not wait for any, nor what is too
    /// long for a packet of this kind.
    #[test]
    fn what_was_never_sealed_does_not_wait() {
        let mut keys = Keys::new(100);
        let longest = keys.sealed(Some(&keys.ratchets[99]), &[7; 383]);
        assert_eq!(longest.len(), 19 + 464);
        assert_eq!(keys.receive(&longest), Seen::default());
        assert_eq!(keys.wait().1.opened, [[7; 383]]);
        for (len, waits) in [
            (0, false),
            (80, false),
            (95, false),
            (96, true),
            (97, false),
            (111, false),
            (112, true),
            (480, true),
            (496, false),
            (4_096, false),
        ] {
            let mut raw = longest[..19].to_vec();
            raw.resize(19 + len, 9);
            let before = keys.waiting();
            assert_eq!(keys.receive(&raw).not_opened, usize::from(!waits), "{len}");
            assert_eq!(keys.waiting() - before, usize::from(waits), "{len}");
        }
    }

    /// A destination may want packets for its ratchets only. An older one is one.
    #[test]
    fn an_older_ratchet_is_one() {
        let mut keys = Keys::new(100);
        let dest = keys.node.destinations.get_mut(&keys.to).unwrap();
        dest.set_enforce_ratchets(true);
        let ratchet = keys.ratchets[50];
        let raw = keys.sealed(Some(&ratchet), b"for a ratchet");
        assert_eq!(keys.receive(&raw), Seen::default());
        assert_eq!(keys.wait().1, Seen::one(b"for a ratchet"));
    }

    /// The packet that a proof is asked for may not wait here, and then none of
    /// those that do has to do with it.
    #[test]
    fn a_proof_is_for_its_own_packet() {
        let mut keys = Keys::new(100);
        assert_eq!(keys.is_flooded_on(0), Seen::default());
        let older = &mut keys.node.spare_checks.as_deref_mut().unwrap().older_keys;
        assert_eq!(older.waiting[0].proof_to, Some(None));
        older.wants_proof(&[9; 32], Some([1; TRUNCATED_HASHBYTES]));
        assert_eq!(older.waiting[0].proof_to, Some(None));
    }

    /// The pause is one, however long the keys take.
    #[test]
    fn a_slow_machine_has_a_pause_too() {
        let mut keys = Keys::new(100);
        assert_eq!(keys.is_flooded_on(0), Seen::default());
        let before = keys.node.now_ms();
        keys.node.transport.clock().advance(25);
        keys.node.try_older_keys(before);
        let due = keys.node.older_keys_deadline();
        assert_eq!(due, Some(before + 25 + STEP_MS));
    }

    /// A host that has taken back its destination hears no more of it.
    #[test]
    fn a_destination_that_is_gone_has_no_packets() {
        let mut keys = Keys::new(100);
        for _ in 0..3 {
            assert_eq!(keys.is_flooded_on(0), Seen::default());
        }
        keys.node.unregister_destination(&keys.to);
        assert_eq!(keys.step(), Seen::default());
        assert_eq!((keys.waiting(), keys.node.older_keys_deadline()), (0, None));
    }

    /// An announce brings a new ratchet while a packet waits.
    #[test]
    fn a_new_ratchet_leaves_none_out() {
        for key in 2..30 {
            let mut keys = Keys::new(30);
            let ratchet = keys.ratchets[key];
            let raw = keys.sealed(Some(&ratchet), b"through all of it");
            assert_eq!(keys.receive(&raw), Seen::default());
            let mut seen = Seen::default();
            for n in 0..6 {
                seen.add(Seen::of(&keys.node.handle_timeout()));
                keys.node.transport.clock().advance(STEP_MS);
                let dest = keys.node.destinations.get_mut(&keys.to).unwrap();
                assert!(dest.rotate_ratchet_if_needed(&mut OsRng, (100 + n) * 1_000));
            }
            assert_eq!(seen, Seen::one(b"through all of it"), "{key}");
        }
    }

    /// The driver opens packets before it takes the lock. What it tried is not
    /// tried again, unless there is a newer key since.
    #[test]
    fn no_key_is_tried_twice() {
        let mut keys = Keys::new(1);
        let ratchet = keys.ratchets[0];
        let tried = |keys: &Keys| {
            let snapshot = keys.node.export_single_dest_decryptor(&keys.to).unwrap();
            snapshot.keys().clone()
        };
        let first = tried(&keys);
        let receive = |keys: &mut Keys, raw: &[u8], tried: &TriedKeys| {
            let pre = PrecomputedRx {
                keys_tried: Some(tried.clone()),
                ..PrecomputedRx::default()
            };
            let iface = InterfaceId(0);
            Seen::of(&keys.node.handle_packet_precomputed(iface, raw, pre))
        };
        let next = |keys: &Keys| keys.sealed(Some(&ratchet), b"open");
        let raw = next(&keys);
        assert_eq!(receive(&mut keys, &raw, &first).not_opened, 1);
        // It holds for that packet only, also if nobody asked for its keys: it is
        // a repeat.
        assert_eq!(receive(&mut keys, &raw, &first), Seen::default());
        let raw = next(&keys);
        assert_eq!(keys.receive(&raw), Seen::one(b"open"));
        let dest = keys.node.destinations.get_mut(&keys.to).unwrap();
        assert!(dest.rotate_ratchet_if_needed(&mut OsRng, 100_000));
        let raw = next(&keys);
        assert_eq!(receive(&mut keys, &raw, &first), Seen::one(b"open"));
        // And for that destination.
        let other = tried(&Keys::new(1));
        let raw = next(&keys);
        assert_eq!(receive(&mut keys, &raw, &other), Seen::one(b"open"));
    }

    /// The driver took the keys that there were, and the host brought an older one
    /// back before the node had the packet.
    #[test]
    fn a_key_that_comes_back_is_tried() {
        let mut keys = Keys::new(1);
        let snapshot = keys.node.export_single_dest_decryptor(&keys.to).unwrap();
        let mut private = [0; 32];
        OsRng.fill_bytes(&mut private);
        let dest = keys.node.destinations.get_mut(&keys.to).unwrap();
        assert_eq!(dest.retain_ratchet_keys(&[private]), 1);
        let ratchet = Destination::ratchet_public_key(&private);
        let raw = keys.sealed(Some(&ratchet), b"it is back");
        let pre = PrecomputedRx {
            keys_tried: Some(snapshot.keys().clone()),
            ..PrecomputedRx::default()
        };
        let output = keys
            .node
            .handle_packet_precomputed(InterfaceId(0), &raw, pre);
        assert_eq!(Seen::of(&output), Seen::one(b"it is back"));
    }
}
