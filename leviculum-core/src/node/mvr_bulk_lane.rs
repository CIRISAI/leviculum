//! mvr: a host runs a link's bulk streams beside the node (+ciris).
//!
//! Two ends and a relay between them, sans-I/O. What a host seals with
//! [`NodeCore::bulk_lane`] crosses the relay as any link packet does, and the
//! relay keeps nothing of it: no hash, no way back. The same holds for
//! datagrams, the other packets that carry a number of their own.

extern crate std;

use std::boxed::Box;
use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::bulk::{Config, Packet, Read, Session, Taken};
use crate::constants::TOKEN_KEY_SIZE;
use crate::crypto::{encrypt_token, token_len, Unsealed};
use crate::destination::{Destination, DestinationType, Direction, ProofStrategy};
use crate::identity::Identity;
use crate::link::{LinkId, LinkState};
use crate::memory_storage::MemoryStorage;
use crate::node::{bulk_link_of, BULK_HEADER_LEN};
use crate::node::{BulkCipher, BulkLane, NodeCore, NodeCoreBuilder, NodeEvent};
use crate::packet::{packet_hash, PacketContext};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::Storage;
use crate::transport::{Action, InterfaceId, TickOutput};

pub(super) type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

const MTU: u32 = 1400;

fn node(relay: bool) -> Node {
    NodeCoreBuilder::new().enable_transport(relay).build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_defaults(),
    )
}

fn add_iface(node: &mut Node, name: &'static str) -> InterfaceId {
    let index = node
        .transport
        .register_interface(Box::new(MockInterface::new(name, 0)));
    node.set_interface_name(index, String::from(name));
    node.set_interface_hw_mtu(index, MTU);
    InterfaceId(index)
}

pub(super) fn packets(output: &TickOutput) -> Vec<Vec<u8>> {
    output
        .actions
        .iter()
        .map(|a| match a {
            Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => data.clone(),
        })
        .collect()
}

/// The initiator (0) and the responder (1) of a link, and the relay it runs
/// through.
pub(super) struct Rig {
    pub(super) ends: [Node; 2],
    pub(super) relay: Node,
    /// The relay's interface toward each end; the same one on a shared medium.
    pub(super) toward: [InterfaceId; 2],
    pub(super) link: LinkId,
}

impl Rig {
    pub(super) fn new(shared: bool) -> Self {
        let mut relay = node(true);
        let toward = if shared {
            [add_iface(&mut relay, "air"); 2]
        } else {
            [add_iface(&mut relay, "in"), add_iface(&mut relay, "out")]
        };
        Self::over(relay, toward)
    }

    fn over(mut relay: Node, toward: [InterfaceId; 2]) -> Self {
        let identity = Identity::generate(&mut OsRng);
        let key = identity.ed25519_verifying().to_bytes();
        let mut responder = node(false);
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "bulk",
            &["lane"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        dest.set_proof_strategy(ProofStrategy::All);
        let dest_hash = *dest.hash();
        let announce = dest
            .announce(None, &mut OsRng, TEST_TIME_MS, TEST_TIME_MS / 1000)
            .unwrap();
        let mut raw = [0; crate::constants::MTU];
        let len = announce.pack(&mut raw).unwrap();
        responder.register_destination(dest);

        let mut initiator = node(false);
        add_iface(&mut initiator, "I");
        add_iface(&mut responder, "R");
        let _ = relay.handle_packet(toward[1], &raw[..len]);
        relay.transport().clock().advance(100_000);
        for heard in packets(&relay.handle_timeout()) {
            let _ = initiator.handle_packet(InterfaceId(0), &heard);
        }

        let (link, _, out) = initiator.connect(dest_hash, &key).unwrap();
        let mut rig = Self {
            ends: [initiator, responder],
            relay,
            toward,
            link,
        };
        let mut from = 0;
        let mut waiting = packets(&out);
        while !waiting.is_empty() {
            let mut answers = Vec::new();
            for raw in waiting {
                for raw in rig.pass(from, &raw) {
                    answers.extend(packets(
                        &rig.ends[from ^ 1].handle_packet(InterfaceId(0), &raw),
                    ));
                }
            }
            waiting = answers;
            from ^= 1;
        }
        for end in &rig.ends {
            assert_eq!(end.link(&link).unwrap().state(), LinkState::Active);
        }
        rig
    }

    /// What the relay sends on of a packet from end `from`.
    pub(super) fn pass(&mut self, from: usize, raw: &[u8]) -> Vec<Vec<u8>> {
        packets(&self.relay.handle_packet(self.toward[from], raw))
    }

    fn datagram(&mut self, from: usize, data: &[u8]) -> Vec<u8> {
        let (_, out) = self.ends[from].send_unordered(&self.link, data).unwrap();
        packets(&out).pop().unwrap()
    }

    /// How many ways back and packet hashes the relay remembers, of `raw`.
    fn remembered(&self, raw: &[u8]) -> (usize, bool) {
        (
            self.relay.reverse_table_entries().len(),
            self.relay.storage().has_packet_hash(&packet_hash(raw)),
        )
    }

    fn lane(&self, end: usize) -> BulkLane {
        self.ends[end].bulk_lane(&self.link).unwrap()
    }
}

fn seal(lane: &BulkLane, plaintext: &[u8]) -> Vec<u8> {
    let mut raw = lane.header().to_vec();
    let at = raw.len();
    raw.resize(at + token_len(plaintext.len()), 0);
    raw[at + 16..at + 16 + plaintext.len()].copy_from_slice(plaintext);
    let token = Unsealed::new(&mut raw[at..], plaintext.len()).unwrap();
    lane.cipher.seal(&mut [token], &mut OsRng);
    raw
}

fn open(lane: &BulkLane, raw: &[u8]) -> Vec<u8> {
    assert_eq!(bulk_link_of(raw), Some(lane.wire_id));
    let mut token = raw[BULK_HEADER_LEN..].to_vec();
    lane.cipher.open(&mut token).unwrap().to_vec()
}

/// A host opens what never passes its node: only what the peer sealed as a
/// bulk packet, and what one seals that does not say what it is.
#[test]
fn a_lane_opens_only_the_peers_bulk_packets() {
    let mut rig = Rig::new(false);
    for end in [0, 1] {
        let (own, peer) = (rig.lane(end), rig.lane(end ^ 1));
        let opens = |raw: &[u8]| {
            let mut token = raw[BULK_HEADER_LEN..].to_vec();
            own.cipher
                .open(&mut token)
                .map(|plaintext| plaintext.to_vec())
        };
        assert_eq!(opens(&seal(&peer, b"theirs")).unwrap(), b"theirs");
        assert_eq!(opens(&seal(&own, b"ours")), None);
        for from in [end, end ^ 1] {
            let node = &mut rig.ends[from];
            let message = node.send_on_link(&rig.link, b"said").unwrap();
            let (_, datagram) = node.send_unordered(&rig.link, b"said").unwrap();
            let (_, plain) = node.send_packet_on_link(&rig.link, b"said").unwrap();
            for out in [message, datagram, plain] {
                assert_eq!(opens(&packets(&out)[0]), None);
            }
        }
        let mut raw = peer.header().to_vec();
        raw.resize(BULK_HEADER_LEN + token_len(5), 0);
        let key = rig.ends[end].link(&rig.link).unwrap().link_key().copied();
        let token = &mut raw[BULK_HEADER_LEN..];
        encrypt_token(&key.unwrap(), &[0xA5; 16], b"drawn", token).unwrap();
        assert_eq!(opens(&raw).unwrap(), b"drawn");
    }
}

/// With a secret of the hosts' own both ends make the same key, for this link
/// alone. Who has only one of the two halves opens nothing, and what is sealed
/// under the link's key does not pass for theirs.
#[test]
fn only_who_has_both_halves_opens_what_is_under_the_hosts_key() {
    let rig = Rig::new(false);
    let under = |rig: &Rig, end: usize, secret: u8| {
        let lane = rig.ends[end].bulk_lane_under(&rig.link, &[secret; 32]);
        lane.unwrap()
    };
    let opens = |lane: &BulkLane, raw: &[u8]| {
        let mut token = raw[BULK_HEADER_LEN..].to_vec();
        let plain = lane.cipher.open(&mut token);
        plain.map(|plain| plain.to_vec())
    };
    for end in [0, 1] {
        let sealed = seal(&under(&rig, end, 7), b"ours alone");
        let peer = end ^ 1;
        assert_eq!(
            opens(&under(&rig, peer, 7), &sealed).unwrap(),
            b"ours alone"
        );
        assert_eq!(opens(&under(&rig, end, 7), &sealed), None);
        assert_eq!(opens(&under(&rig, peer, 8), &sealed), None);
        assert_eq!(opens(&rig.lane(peer), &sealed), None);
        let without = seal(&rig.lane(end), b"by the link's");
        assert_eq!(opens(&under(&rig, peer, 7), &without), None);
    }
    // One who has the secret and knows the link's id, but not its key.
    let with = |link_key: u8, first| {
        let link_key = [link_key; TOKEN_KEY_SIZE];
        BulkCipher::under(&[7; 32], &link_key, &rig.link, first)
    };
    for (link_key, opens_it) in [(1, true), (2, false)] {
        let lane = |link_key, first| BulkLane {
            cipher: with(link_key, first),
            ..rig.lane(0)
        };
        let sealed = seal(&lane(1, true), b"ours alone");
        assert_eq!(opens(&lane(link_key, false), &sealed).is_some(), opens_it);
    }
    // The same secret given for another link.
    let other = Rig::new(false);
    let sealed = seal(&under(&rig, 0, 7), b"ours alone");
    assert_eq!(opens(&under(&other, 1, 7), &sealed), None);
}

/// Both ends have to make the same key of the two halves, whichever version of
/// this each of them has. The token is not from here: a key by RFC 5869 out of the
/// host's and the link's, with the link's id as the salt, then AES-256-CBC and
/// HMAC-SHA256 as for any packet, by Python's `hashlib` and `cryptography`.
#[test]
fn the_key_of_both_halves_is_the_one_that_others_make() {
    let mut token = [
        0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5, 0xd6,
        0xd7, 0x65, 0xbb, 0xa1, 0x78, 0x33, 0x8e, 0x92, 0xbb, 0xa3, 0x62, 0x82, 0x79, 0x45, 0xd5,
        0xd4, 0x1a, 0x5f, 0xf5, 0x14, 0x14, 0x76, 0x54, 0xf8, 0xb4, 0x18, 0xba, 0xf7, 0x3b, 0x50,
        0xf8, 0x94, 0x14, 0xc9, 0x52, 0xbe, 0xa8, 0xb1, 0x23, 0xc2, 0x57, 0xd3, 0x32, 0x22, 0x5f,
        0x19, 0x38, 0xec, 0x62,
    ];
    let link_key: [u8; TOKEN_KEY_SIZE] = core::array::from_fn(|n| n as u8);
    let wire_id = LinkId::new(core::array::from_fn(|n| 100 + n as u8));
    let cipher = BulkCipher::under(&[7; 32], &link_key, &wire_id, true);
    assert_eq!(cipher.open(&mut token).unwrap(), b"ours alone");
}

#[test]
fn a_relay_between_two_interfaces_keeps_nothing_of_a_numbered_packet() {
    let mut rig = Rig::new(false);
    let lane = rig.lane(0);
    for raw in [rig.datagram(0, &[7; 900]), seal(&lane, &[8; 900])] {
        let before = rig.remembered(&raw);
        assert!(!before.1);
        for _ in 0..2 {
            let passed = rig.pass(0, &raw);
            assert_eq!(passed.len(), 1);
            assert_eq!(passed[0][2..], raw[2..], "only the hops change");
            assert_eq!(passed[0][1], raw[1] + 1);
        }
        assert_eq!(rig.remembered(&raw), before);
    }
}

/// The receiver does without the relay's filter: its own window knows the
/// number.
#[test]
fn a_datagram_that_arrives_twice_is_delivered_once() {
    let mut rig = Rig::new(false);
    let raw = rig.datagram(0, b"once");
    let mut delivered = 0;
    for _ in 0..3 {
        for raw in rig.pass(0, &raw) {
            let out = rig.ends[1].handle_packet(InterfaceId(0), &raw);
            assert!(out.actions.is_empty(), "nothing is proven");
            delivered += out
                .events
                .iter()
                .filter(|e| matches!(e, NodeEvent::LinkDatagramReceived { .. }))
                .count();
        }
    }
    assert_eq!(delivered, 1);
    let stats = rig.ends[1].link_datagram_stats(&rig.link).unwrap();
    assert_eq!((stats.received, stats.replayed), (1, 2));
}

/// A relay that repeats on the interface it hears on hears its own repeat
/// too, and must not repeat that.
#[test]
fn on_a_shared_medium_the_relay_still_knows_its_own_repeat() {
    let mut rig = Rig::new(true);
    let lane = rig.lane(0);
    for raw in [rig.datagram(0, &[7; 300]), seal(&lane, &[8; 300])] {
        assert_eq!(rig.pass(0, &raw).len(), 1);
        assert!(rig.remembered(&raw).1);
        assert_eq!(rig.pass(0, &raw).len(), 0);
    }
}

/// A link runs between two interfaces of its relay. What names it on a third
/// one is somebody else's.
#[test]
fn a_numbered_packet_from_a_third_interface_goes_nowhere() {
    let mut rig = Rig::new(false);
    let lane = rig.lane(0);
    let third = add_iface(&mut rig.relay, "third");
    for raw in [rig.datagram(0, &[7; 300]), seal(&lane, &[8; 300])] {
        assert!(packets(&rig.relay.handle_packet(third, &raw)).is_empty());
        assert_eq!(rig.pass(0, &raw).len(), 1);
    }
}

/// A node that is no transport node relays the links of the programs that
/// share it, and no others.
#[test]
fn numbered_packets_pass_a_shared_instance_while_it_serves_the_link() {
    let mut relay = node(false);
    let toward = [add_iface(&mut relay, "local"), add_iface(&mut relay, "out")];
    relay.set_interface_local_client(toward[0].0, true);
    let mut rig = Rig::over(relay, toward);
    let lane = rig.lane(0);
    let raw = seal(&lane, &[8; 300]);
    assert_eq!(rig.pass(0, &raw).len(), 1);
    assert_eq!(rig.pass(1, &raw).len(), 1);
    rig.relay.set_interface_local_client(toward[0].0, false);
    assert_eq!(rig.pass(0, &raw).len(), 0);
    assert_eq!(rig.pass(1, &raw).len(), 0);
}

/// The relay's entry for a link lives while the link is used, whatever is
/// sent on it.
#[test]
fn numbered_packets_keep_the_relays_entry_alive() {
    for used in [true, false] {
        let mut rig = Rig::new(false);
        let lane = rig.lane(0);
        for _ in 0..4 {
            let step = crate::constants::LINK_TIMEOUT_MS / 2;
            rig.relay.transport().clock().advance(step);
            if used {
                assert_eq!(rig.pass(0, &seal(&lane, b"still here")).len(), 1);
            }
            let _ = rig.relay.handle_timeout();
        }
        let entries = rig.relay.transport_link_table_entries();
        assert_eq!(entries.len(), usize::from(used));
    }
}

/// What the relay carries of them counts against the link, as everything it
/// carries does.
#[test]
fn numbered_packets_are_metered() {
    let mut rig = Rig::new(false);
    let lane = rig.lane(1);
    let count = |rig: &Rig| rig.relay.transport().forward_meters().links()[0].toward_initiator;
    let before = count(&rig);
    let raw = seal(&lane, &[1; 1000]);
    assert_eq!(rig.pass(1, &raw).len(), 1);
    let after = count(&rig);
    let bytes = raw.len() - BULK_HEADER_LEN;
    assert_eq!(after.bytes - before.bytes, bytes as u64);
    assert_eq!(after.packets - before.packets, 1);
}

/// A whole transfer between two hosts' sessions, over the relay.
#[test]
fn two_hosts_run_a_session_over_a_link() {
    let mut rig = Rig::new(false);
    let lanes = [rig.lane(0), rig.lane(1)];
    assert!(lanes[0].is_initiator && !lanes[1].is_initiator);
    let route = rig.ends[0].bulk_route(&rig.link).unwrap();
    assert_eq!(route.interface, Some(InterfaceId(0)));
    assert_eq!(Some(route), rig.ends[1].bulk_route(&rig.link));
    let mut sessions = [0, 1].map(|end| {
        Session::new(
            lanes[end].is_initiator,
            Config::default(),
            route.mdu,
            end as u64 + 1,
        )
    });
    let sent: Vec<u8> = (0..300_000u32).map(|n| ((n * 31) >> 3) as u8).collect();
    let id = sessions[0].open(1, 0).unwrap();
    let mut left = &sent[..];
    let mut got = Vec::new();
    let mut buf = std::vec![0; route.mdu];
    let mut now = 0;
    'done: loop {
        now += 500;
        assert!(now < 60_000_000);
        let room = (sessions[0].room(id).unwrap_or(0) as usize).min(left.len());
        if room > 0 {
            assert!(sessions[0].write(id, left[..room].to_vec()));
            left = &left[room..];
            if left.is_empty() {
                sessions[0].finish(id);
            }
        }
        for from in [0, 1] {
            sessions[from].on_timeout(now);
            while let Some(Packet { len, .. }) = sessions[from].poll(now, &mut buf) {
                let raw = seal(&lanes[from], &buf[..len]);
                assert!(raw.len() <= MTU as usize);
                for raw in rig.pass(from, &raw) {
                    let packet = open(&lanes[from ^ 1], &raw);
                    assert_eq!(sessions[from ^ 1].handle(packet, now), Taken::Fresh);
                }
            }
        }
        loop {
            match sessions[1].read(id) {
                Read::Chunk(chunk) => got.extend_from_slice(&chunk),
                Read::End => break 'done,
                Read::Pending | Read::Gone => break,
                Read::Reset(code) => panic!("reset with {code}"),
            }
        }
    }
    assert!(got == sent);
}

/// What reaches the node itself is put aside, sealed; without a host for it
/// it counts as a packet of an unknown kind.
#[test]
fn a_bulk_packet_that_reaches_the_node_waits_for_its_host() {
    let mut rig = Rig::new(false);
    let lane = rig.lane(0);
    let raw = seal(&lane, b"through the node");
    let sent = packets(&rig.ends[0].send_bulk_packets(&rig.link, core::slice::from_ref(&raw)));
    assert_eq!(sent, core::slice::from_ref(&raw));
    let raw = rig.pass(0, &raw).pop().unwrap();

    let end = &mut rig.ends[1];
    let _ = end.handle_packet(InterfaceId(0), &raw);
    assert!(end.take_bulk_packets().is_empty());
    assert_eq!(end.transport_stats().drops_unknown_context(), 1);

    end.set_bulk_intake(true);
    let _ = end.handle_packet(InterfaceId(0), &raw);
    let taken = end.take_bulk_packets();
    assert_eq!(taken.len(), 1);
    assert_eq!(taken[0].wire_id, lane.wire_id);
    assert_eq!(taken[0].interface, InterfaceId(0));
    assert_eq!(taken[0].token, raw[BULK_HEADER_LEN..]);
    assert!(end.take_bulk_packets().is_empty());

    // A host that does not come for them costs the node a bounded amount.
    for _ in 0..1100 {
        let _ = end.handle_packet(InterfaceId(0), &raw);
    }
    assert_eq!(end.take_bulk_packets().len(), 1024);
}

/// Bulk traffic the node does not see keeps the link alive once the host
/// says so, and only if it came where the link is.
#[test]
fn a_link_lives_on_the_traffic_its_host_reports() {
    for (heard_on, lives) in [(Some(0), true), (Some(9), false), (None, false)] {
        let mut rig = Rig::new(false);
        let end = &mut rig.ends[0];
        let stale_ms = end.link(&rig.link).unwrap().stale_time_ms();
        let heard: Vec<InterfaceId> = heard_on.map(InterfaceId).into_iter().collect();
        for _ in 0..40 {
            end.transport().clock().advance(stale_ms / 10);
            let _ = end.note_bulk_traffic(&rig.link, true, &heard);
            let now = end.now_ms();
            if let Some(link) = end.link(&rig.link).filter(|_| lives) {
                // Payload crossed the link, and proved the peer.
                assert_eq!(link.no_data_for_ms(now), Some(0));
                assert_eq!(link.last_authenticated_inbound_ms(), Some(now));
            }
            let _ = end.handle_timeout();
        }
        let state = end.link(&rig.link).map(|l| l.state());
        assert_eq!(state == Some(LinkState::Active), lives, "{state:?}");
        assert_eq!(end.bulk_lane(&rig.link).is_some(), lives);
        assert_eq!(end.bulk_route(&rig.link).is_some(), lives);
    }
}

#[test]
fn only_a_bulk_packet_with_an_open_header_names_its_link() {
    let rig = Rig::new(false);
    let lane = rig.lane(0);
    let raw = seal(&lane, b"x");
    assert_eq!(bulk_link_of(&raw), Some(lane.wire_id));
    assert_eq!(bulk_link_of(&raw[..BULK_HEADER_LEN]), Some(lane.wire_id));
    assert_eq!(bulk_link_of(&raw[..BULK_HEADER_LEN - 1]), None);
    let with = |at: usize, byte: u8| {
        let mut raw = raw.clone();
        raw[at] = byte;
        bulk_link_of(&raw)
    };
    assert_eq!(with(1, 5), Some(lane.wire_id), "whatever the hops");
    assert_eq!(with(18, PacketContext::Datagram.to_byte()), None);
    assert_eq!(with(0, raw[0] | 0x80), None, "an access code");
    assert_eq!(with(0, raw[0] | 0x40), None, "a second address");
    assert_eq!(with(0, raw[0] & !0x0c), None, "not a link");
    assert_eq!(with(0, raw[0] | 0x01), None, "not data");
    // The node itself begins its packets the same way.
    let built = rig.ends[0]
        .link(&rig.link)
        .unwrap()
        .build_data_packet_with_context(b"x", PacketContext::Bulk, &mut OsRng)
        .unwrap();
    assert_eq!(built[..BULK_HEADER_LEN], lane.header());
}
