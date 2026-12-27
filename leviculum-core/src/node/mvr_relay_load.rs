//! mvr: what strangers can do to a relay (+ciris leviculum#48).
//!
//! A link request costs its sender 99 bytes and nothing else, and a relay has
//! to remember it until its proof comes. Such requests must not break the
//! links that are in use, nor take the relay's time. And a packet must cost
//! the same however many paths and links a node knows.

extern crate std;

use std::boxed::Box;
use std::string::String;
use std::vec::Vec;

use rand_core::{OsRng, RngCore};

use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::{Destination, DestinationType, Direction, ProofStrategy};
use crate::identity::Identity;
use crate::link::LinkId;
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder, NodeEvent};
use crate::packet::{HeaderType, Packet, PacketContext, PacketData, PacketFlags};
use crate::packet::{PacketType, TransportType};
use crate::storage_types::{AnnounceEntry, LinkEntry, PathEntry, PathState};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::{Clock, Storage};
use crate::transport::{Action, InterfaceId, TickOutput};

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;
type Hash = [u8; TRUNCATED_HASHBYTES];

fn node(relay: bool) -> Node {
    NodeCoreBuilder::new().enable_transport(relay).build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_defaults(),
    )
}

fn add_iface(node: &mut Node, name: &str) -> InterfaceId {
    let mock = MockInterface::new("mock", 0);
    let index = node.transport.register_interface(Box::new(mock));
    node.set_interface_name(index, String::from(name));
    InterfaceId(index)
}

fn hash() -> Hash {
    let mut hash = [0; TRUNCATED_HASHBYTES];
    OsRng.fill_bytes(&mut hash);
    hash
}

fn packets(output: &TickOutput) -> Vec<Vec<u8>> {
    let sent = output.actions.iter().map(|a| match a {
        Action::Broadcast { data, .. } | Action::SendPacket { data, .. } => data.clone(),
    });
    sent.collect()
}

/// A packet of link `id` with `len` bytes nobody can read.
fn link_packet(id: Hash, hops: u8, len: usize) -> Vec<u8> {
    let mut data = std::vec![0; len];
    OsRng.fill_bytes(&mut data);
    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type1,
            context_flag: false,
            transport_type: TransportType::Broadcast,
            dest_type: DestinationType::Link,
            packet_type: PacketType::Data,
        },
        hops,
        transport_id: None,
        destination_hash: id,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    };
    let mut raw = [0; crate::constants::MTU];
    let len = packet.pack(&mut raw).unwrap();
    raw[..len].to_vec()
}

fn relay_with(paths: usize, links: usize, now: u64) -> (Node, Vec<Hash>, [InterfaceId; 2]) {
    let mut relay = node(true);
    let sides = [add_iface(&mut relay, "in"), add_iface(&mut relay, "out")];
    let storage = relay.transport.storage_mut();
    for n in 0..paths {
        let path = PathEntry {
            hops: 2,
            expires_ms: now + 7 * 86_400_000 + n as u64,
            interface_index: sides[1].0,
            random_blobs: Vec::new(),
            next_hop: Some(hash()),
            via_peer: None,
        };
        let dest = hash();
        storage.set_path(dest, path);
        storage.set_path_state(dest, PathState::Unresponsive);
    }
    let ids: Vec<Hash> = (0..links).map(|_| hash()).collect();
    for id in &ids {
        let entry = LinkEntry {
            timestamp_ms: now,
            next_hop_interface_index: sides[1].0,
            remaining_hops: 2,
            received_interface_index: sides[0].0,
            hops: 1,
            validated: true,
            proof_timeout_ms: now,
            destination_hash: hash(),
            peer_signing_key: None,
            received_peer: None,
            next_hop_peer: None,
        };
        storage.set_link_entry(*id, entry);
    }
    (relay, ids, sides)
}

/// A link request for `dest` through `relay`, of a link nobody knows.
fn link_request(relay: &Node, dest: Hash, hops: u8) -> Vec<u8> {
    let mut keys = std::vec![0; 64];
    OsRng.fill_bytes(&mut keys);
    let packet = Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: HeaderType::Type2,
            context_flag: false,
            transport_type: TransportType::Transport,
            dest_type: DestinationType::Single,
            packet_type: PacketType::LinkRequest,
        },
        hops,
        transport_id: Some(*relay.identity().hash()),
        destination_hash: dest,
        context: PacketContext::None,
        data: PacketData::Owned(keys),
    };
    let mut raw = [0; crate::constants::MTU];
    let len = packet.pack(&mut raw).unwrap();
    raw[..len].to_vec()
}

/// Requests nobody answers leave the links in use alone.
#[test]
fn requests_nobody_answers_break_no_link() {
    let (mut relay, ids, sides) = relay_with(1, 100, TEST_TIME_MS);
    let dest = relay.transport().storage().path_entries()[0].0;
    for _ in 0..8_192 + 200 {
        let request = link_request(&relay, dest, 0);
        assert_eq!(packets(&relay.handle_packet(sides[0], &request)).len(), 1);
    }
    for id in &ids {
        for side in sides {
            let hops = if side == sides[0] { 0 } else { 1 };
            let raw = link_packet(*id, hops, 50);
            let sent = packets(&relay.handle_packet(side, &raw));
            assert_eq!(sent.len(), 1, "a link in use is gone");
        }
    }
}

/// How long the relay remembers a request goes by the hops it says it has
/// made. One that goes no further leaves nothing.
#[test]
fn a_request_that_goes_no_further_leaves_nothing() {
    let (mut relay, _, sides) = relay_with(1, 0, TEST_TIME_MS);
    let dest = relay.transport().storage().path_entries()[0].0;
    let request = link_request(&relay, dest, 254);
    assert!(packets(&relay.handle_packet(sides[0], &request)).is_empty());
    assert_eq!(relay.transport().storage().link_entry_count(), 0);
    let request = link_request(&relay, dest, 3);
    assert_eq!(packets(&relay.handle_packet(sides[0], &request)).len(), 1);
    assert_eq!(relay.transport().storage().link_entry_count(), 1);
}

/// Whoever heard a request can say it again with other signalling bytes: to
/// the duplicate filter it is new, and it names the same link.
#[test]
fn a_request_said_again_does_not_end_the_link() {
    let (mut relay, _, sides) = relay_with(1, 0, TEST_TIME_MS);
    let dest = relay.transport().storage().path_entries()[0].0;
    let mut request = link_request(&relay, dest, 0);
    request.extend([0, 1, 244]);
    let _ = relay.handle_packet(sides[0], &request);
    let (id, mut entry) = relay.transport().storage().link_entries().remove(0);
    entry.validated = true;
    relay.transport.storage_mut().set_link_entry(id, entry);

    *request.last_mut().unwrap() = 243;
    let _ = relay.handle_packet(sides[0], &request);
    for _ in 0..10 {
        relay.transport().clock().advance(60_000);
        let _ = relay.handle_timeout();
        let sent = relay.handle_packet(sides[0], &link_packet(id, 0, 50));
        assert_eq!(packets(&sent).len(), 1, "a link in use is gone");
    }
}

/// Packets and timers look at none of the ten thousand paths, and requests
/// that run out one by one at few of them.
#[test]
fn a_relay_that_knows_much_is_as_fast_as_one_that_knows_little() {
    let (mut relay, ids, sides) = relay_with(10_000, 500, TEST_TIME_MS);
    let _ = relay.handle_timeout();
    let looked_at = |relay: &Node| relay.transport().storage().looked_at.take();
    looked_at(&relay);
    for n in 0..1_000 {
        let raw = link_packet(ids[n % 500], 0, 50);
        assert_eq!(packets(&relay.handle_packet(sides[0], &raw)).len(), 1);
    }
    assert_eq!(looked_at(&relay), 0);

    let dest = relay.transport().storage().path_entries()[0].0;
    for _ in 0..250 {
        let request = link_request(&relay, dest, 0);
        let _ = relay.handle_packet(sides[0], &request);
        relay.transport().clock().advance(1);
    }
    let waiting = relay.transport().storage().link_entry_count();
    assert_eq!(waiting, 750);
    let mut turns = 0;
    while relay.transport().storage().link_entry_count() > 500 {
        let now = relay.transport().clock().now_ms();
        let next = relay.next_deadline().unwrap();
        relay.transport().clock().set(next.max(now + 1));
        let _ = relay.handle_timeout();
        turns += 1;
    }
    let looked_at = looked_at(&relay);
    assert!(turns >= 250, "they were to run out one by one: {turns}");
    assert!(looked_at < 100_000, "{looked_at} in {turns} turns");
}

/// Nor does a packet cost more while the relay searches paths for others, and
/// every search is still said again in time.
#[test]
fn a_relay_that_searches_much_is_as_fast_as_one_that_searches_little() {
    const SEARCHES: usize = 5_000;
    const OPENED_FOR_MS: u64 = crate::constants::DISCOVERY_TIMEOUT_MS;
    let (mut relay, ids, sides) = relay_with(0, 100, TEST_TIME_MS);
    let gateway = crate::traits::InterfaceMode::Gateway;
    relay.set_interface_mode(sides[0].0, gateway);
    let sought: Vec<Hash> = (0..SEARCHES).map(|_| hash()).collect();
    for dest in &sought {
        let expiry = TEST_TIME_MS + OPENED_FOR_MS;
        let storage = relay.transport.storage_mut();
        storage.set_discovery_path_request(*dest, sides[0].0, expiry);
    }
    let _ = relay.handle_timeout();
    let looked_at = |relay: &Node| relay.transport().storage().looked_at.take();
    looked_at(&relay);
    for n in 0..1_000 {
        let raw = link_packet(ids[n % 100], 0, 50);
        assert_eq!(packets(&relay.handle_packet(sides[0], &raw)).len(), 1);
    }
    assert_eq!(looked_at(&relay), 0);

    // Woken when it wants to be, it says each search again five times, less
    // than a second late each time, and looks at them a few times a second.
    let mut said = std::collections::BTreeMap::<Hash, Vec<u64>>::new();
    loop {
        let now = relay.transport().clock().now_ms();
        let next = relay.next_deadline().unwrap().max(now + 1);
        if next >= TEST_TIME_MS + OPENED_FOR_MS {
            break;
        }
        relay.transport().clock().set(next);
        for raw in packets(&relay.handle_timeout()) {
            let packet = Packet::unpack(&raw).unwrap();
            let dest: Hash = packet.data.as_slice()[..16].try_into().unwrap();
            said.entry(dest).or_default().push(next - TEST_TIME_MS);
        }
    }
    for dest in &sought {
        let times = said.get(dest).expect("a search that was not said again");
        assert_eq!(times.len(), 5, "{times:?}");
        let gaps = times.windows(2).map(|pair| pair[1] - pair[0]);
        assert!(
            gaps.chain([times[0]])
                .all(|gap| (5_000..6_000).contains(&gap)),
            "{times:?}"
        );
    }
    let looked_at = looked_at(&relay) / SEARCHES;
    assert!(looked_at < 4 * 30, "looked through {looked_at} times");
}

/// Nor while announces wait to be said again. What is due is looked for in
/// rounds, and once the last one has gone out none comes for their sake.
#[test]
fn a_relay_that_repeats_much_is_as_fast_as_one_that_repeats_little() {
    const ANNOUNCES: usize = 5_000;
    let (mut relay, ids, sides) = relay_with(ANNOUNCES, 100, TEST_TIME_MS);
    let storage = relay.transport.storage_mut();
    for (n, (dest, _)) in storage.path_entries().into_iter().enumerate() {
        let mut announce = Packet::unpack(&link_packet(dest, 1, 200)).unwrap();
        announce.flags.dest_type = DestinationType::Single;
        announce.flags.packet_type = PacketType::Announce;
        let mut raw = [0; crate::constants::MTU];
        let len = announce.pack(&mut raw).unwrap();
        let entry = AnnounceEntry {
            timestamp_ms: TEST_TIME_MS,
            hops: 1,
            retries: 0,
            retransmit_at_ms: Some(TEST_TIME_MS + 1 + n as u64 / 10),
            raw_packet: raw[..len].to_vec(),
            receiving_interface_index: sides[0].0,
            target_interface: None,
            local_rebroadcasts: 0,
            block_rebroadcasts: false,
        };
        storage.set_announce(dest, entry);
    }
    let _ = relay.handle_timeout();
    let looked_at = |relay: &Node| relay.transport().storage().looked_at.take();
    looked_at(&relay);
    let mut said = std::collections::BTreeMap::<Hash, usize>::new();
    let mut say = |output: &TickOutput| {
        for raw in packets(output) {
            let packet = Packet::unpack(&raw).unwrap();
            if packet.flags.packet_type == PacketType::Announce {
                *said.entry(packet.destination_hash).or_default() += 1;
            }
        }
    };
    for n in 0..1_000 {
        relay.transport().clock().advance(1);
        let raw = link_packet(ids[n % 100], 0, 50);
        let output = relay.handle_packet(sides[0], &raw);
        assert_eq!(packets(&output).len(), 1);
        if output.next_deadline_ms <= Some(relay.transport().clock().now_ms()) {
            say(&relay.handle_timeout());
        }
    }
    let looks = looked_at(&relay) / ANNOUNCES;
    assert!(looks < 10, "looked through {looks} times");

    let end = TEST_TIME_MS + 60_000;
    let mut rounds = 0;
    loop {
        let now = relay.transport().clock().now_ms();
        let next = relay.next_deadline().unwrap().max(now + 1);
        if next >= end {
            break;
        }
        relay.transport().clock().set(next);
        say(&relay.handle_timeout());
        rounds += 1;
    }
    assert_eq!(said.len(), ANNOUNCES);
    assert!(said.values().all(|times| *times == 2));
    assert!(rounds < 30, "woken up {rounds} times");
}

/// Two relays between the same two shared channels hear each other's repeats
/// on both. The answer of either is not said again and again; and what a link
/// may say twice, which no filter ends, the hop limit does.
#[test]
fn what_two_relays_say_does_not_go_round() {
    const A: usize = 0;
    const B: usize = 1;
    let id = hash();
    let relay = |near, far, hops, remaining_hops| {
        let (mut relay, _, _) = relay_with(0, 0, TEST_TIME_MS);
        let entry = LinkEntry {
            timestamp_ms: TEST_TIME_MS,
            next_hop_interface_index: far,
            remaining_hops,
            received_interface_index: near,
            hops,
            validated: true,
            proof_timeout_ms: TEST_TIME_MS,
            destination_hash: hash(),
            peer_signing_key: None,
            received_peer: None,
            next_hop_peer: None,
        };
        relay.transport.storage_mut().set_link_entry(id, entry);
        relay
    };
    // The caller and the called are both on A, and the way between them leads
    // over the first relay to B and over the second one back.
    let mut relays = [relay(A, B, 1, 2), relay(B, A, 2, 1)];
    // Each relay repeats what it hears, and what comes of that goes on until
    // it has made as many hops as there may be.
    let hop_limit = 2 * usize::from(crate::constants::PATHFINDER_MAX_HOPS);
    for (context, kind, most) in [
        (PacketContext::Datagram, PacketType::Data, 8),
        (PacketContext::Bulk, PacketType::Data, 8),
        (PacketContext::None, PacketType::Data, 8),
        (PacketContext::None, PacketType::Proof, 8),
        (PacketContext::Channel, PacketType::Data, hop_limit),
        (PacketContext::ResourcePrf, PacketType::Proof, hop_limit),
        (PacketContext::Lrproof, PacketType::Proof, hop_limit),
    ] {
        let mut raw = link_packet(id, 0, crate::link::LINK_PROOF_SIZE);
        raw[0] = raw[0] & !3 | kind as u8;
        raw[18] = context.to_byte();
        let mut on_air = std::vec![(None, A, raw)];
        let mut said = 0;
        while let Some((speaker, channel, raw)) = on_air.pop() {
            assert!(said <= most, "{kind:?} {context:?} goes round");
            for (listener, relay) in relays.iter_mut().enumerate() {
                if speaker == Some(listener) {
                    continue;
                }
                for action in relay.handle_packet(InterfaceId(channel), &raw).actions {
                    let Action::SendPacket { iface, data, .. } = action else {
                        panic!("a link's packet goes to one interface");
                    };
                    said += 1;
                    on_air.push((Some(listener), iface.0, data));
                }
            }
        }
        assert!(said >= 2, "{kind:?} {context:?} was said {said} times");
    }
}

/// A server asks the link a packet is for, and no other, when it wants to be
/// woken up next, and a timer looks at them all only now and then.
#[test]
fn a_server_with_many_links_is_as_fast_as_one_with_few() {
    let (mut server, side, sent) = server_with(200, 1_000);
    let _ = server.handle_timeout();
    server.links.asked.take();
    for raw in &sent {
        assert_eq!(server.handle_packet(side, raw).events.len(), 1);
    }
    let asked = server.links.asked.take();
    assert!(asked <= 2 * sent.len(), "{asked}");
    for _ in 0..1_000 {
        server.transport().clock().advance(1);
        let _ = server.handle_timeout();
    }
    let asked = server.links.asked.take();
    assert!(asked <= 20_000, "{asked}");
}

/// Between two looks at them all each link still gets its turn when its time
/// comes, as if it were the only one.
#[test]
fn a_link_among_many_is_looked_after_on_time() {
    let lives = [1, 200].map(|links| {
        let (mut server, side, sent) = server_with(links, links);
        let last = sent.last().unwrap();
        let id = LinkId::new(*last[2..].first_chunk().unwrap());
        // The others have been silent for longer, so that a look at them all
        // comes just before this one's time.
        server.transport().clock().advance(5);
        let _ = server.handle_packet(side, last);
        let mut life = Vec::new();
        while server.link(&id).is_some() {
            let now = server.transport().clock().now_ms();
            let next = server.next_deadline().unwrap().max(now + 1);
            server.transport().clock().set(next);
            for event in server.handle_timeout().events {
                match event {
                    NodeEvent::LinkStale { link_id } if link_id == id => life.push(("stale", next)),
                    NodeEvent::LinkClosed { link_id, .. } if link_id == id => {
                        life.push(("closed", next));
                    }
                    _ => {}
                }
            }
        }
        life
    });
    assert_eq!(lives[0].len(), 2, "{lives:?}");
    assert_eq!(lives[0], lives[1]);
}

/// A packet to a destination, recorded and said again as one of a link: its
/// hash is another, and one with a number does not meet the filter at all. The
/// same goes for its context, which says nothing but on a link.
#[test]
fn a_packet_said_again_under_another_label_is_not_delivered() {
    let mut server = node(false);
    let side = add_iface(&mut server, "S");
    let identity = Identity::generate(&mut OsRng);
    let (dest, dest_hash) = destination(&identity);
    server.register_destination(dest);
    let mut client = node(false);
    add_iface(&mut client, "C");
    client.remember_identity(
        dest_hash,
        Identity::from_public_key_bytes(&identity.public_key_bytes()).unwrap(),
    );
    let path = PathEntry {
        hops: 1,
        expires_ms: TEST_TIME_MS + 86_400_000,
        interface_index: 0,
        random_blobs: Vec::new(),
        next_hop: None,
        via_peer: None,
    };
    client
        .transport
        .storage_mut()
        .set_path(*dest_hash.as_bytes(), path);
    let (_, out) = client.send_single_packet(&dest_hash, b"pay once").unwrap();
    let raw = packets(&out).pop().unwrap();

    // What it hands to its host, and what it answers.
    let received = |output: TickOutput| {
        let is_packet = |e: &&NodeEvent| matches!(e, NodeEvent::PacketReceived { .. });
        let events = output.events.iter().filter(is_packet).count();
        (events, packets(&output).len())
    };
    assert_eq!(received(server.handle_packet(side, &raw)), (1, 1));
    assert_eq!(received(server.handle_packet(side, &raw)), (0, 0));
    for kind in [
        DestinationType::Single,
        DestinationType::Link,
        DestinationType::Group,
        DestinationType::Plain,
    ] {
        for context in (0..=255).map(PacketContext::from_byte) {
            if (kind, context) == (DestinationType::Single, PacketContext::None) {
                continue;
            }
            let mut packet = Packet::unpack(&raw).unwrap();
            packet.flags.dest_type = kind;
            packet.context = context;
            let mut again = [0; crate::constants::MTU];
            let len = packet.pack(&mut again).unwrap();
            for _ in 0..3 {
                let got = received(server.handle_packet(side, &again[..len]));
                assert_eq!(got, (0, 0), "{kind:?} {context:?}");
            }
        }
    }
}

/// The same for a packet of a link, from a peer that does not say what it
/// seals: any other type, and each context that says nothing on a link. Under
/// one that does, it says itself that it is not of that kind
/// (`mvr_link_reflection.rs`), if the peer knows how.
#[test]
fn a_link_packet_said_again_under_another_label_is_not_delivered() {
    let (mut server, side, sent) = server_with(1, 1);
    let raw = sent.last().unwrap();
    let link = LinkId::new(*raw[2..].first_chunk().unwrap());
    let key = *server.link(&link).unwrap().link_key().unwrap();
    let mut packet = Packet::unpack(raw).unwrap();
    let mut token = std::vec![0; crate::crypto::token_len(4)];
    crate::crypto::encrypt_token(&key, &[0xA5; 16], b"once", &mut token).unwrap();
    packet.context = PacketContext::None;
    packet.data = PacketData::Owned(token);
    let mut deliver = |packet: &Packet| {
        let mut raw = [0; crate::constants::MTU];
        let len = packet.pack(&mut raw).unwrap();
        let out = server.handle_packet(side, &raw[..len]);
        let is_data = |e: &&NodeEvent| matches!(e, NodeEvent::LinkDataReceived { .. });
        let events = out.events.iter().filter(is_data).count();
        (events, packets(&out).len())
    };
    assert_eq!(deliver(&packet), (1, 1));
    assert_eq!(deliver(&packet), (0, 0));
    for kind in [
        DestinationType::Single,
        DestinationType::Link,
        DestinationType::Group,
        DestinationType::Plain,
    ] {
        for context in (0..=255).map(PacketContext::from_byte) {
            packet.flags.dest_type = kind;
            packet.context = context;
            if kind == DestinationType::Link && context.is_link_data() {
                continue;
            }
            for _ in 0..3 {
                assert_eq!(deliver(&packet), (0, 0), "{kind:?} {context:?}");
            }
        }
    }
}

fn destination(identity: &Identity) -> (Destination, crate::DestinationHash) {
    let own = Identity::from_private_key_bytes(&identity.private_key_bytes().unwrap()).unwrap();
    let (aspects, kind) = (["lane"], DestinationType::Single);
    let mut dest = Destination::new(Some(own), Direction::In, kind, "load", &aspects).unwrap();
    dest.set_accepts_links(true);
    dest.set_proof_strategy(ProofStrategy::All);
    let hash = *dest.hash();
    (dest, hash)
}

/// A node with `links` links on one interface, and `count` datagrams for them
/// in turn.
fn server_with(links: usize, count: usize) -> (Node, InterfaceId, Vec<Vec<u8>>) {
    let mut server = node(false);
    let side = add_iface(&mut server, "S");
    let identity = Identity::generate(&mut OsRng);
    let key = identity.ed25519_verifying().to_bytes();
    let (dest, dest_hash) = destination(&identity);
    server.register_destination(dest);
    let mut client = node(false);
    add_iface(&mut client, "C");
    let mut open: Vec<LinkId> = Vec::new();
    for _ in 0..links {
        let (link, _, out) = client.connect(dest_hash, &key).unwrap();
        let mut waiting = packets(&out);
        let mut at_server = true;
        while !waiting.is_empty() {
            let mut answers = Vec::new();
            for raw in waiting {
                let node = if at_server { &mut server } else { &mut client };
                let side = if at_server { side } else { InterfaceId(0) };
                answers.extend(packets(&node.handle_packet(side, &raw)));
            }
            waiting = answers;
            at_server = !at_server;
        }
        open.push(link);
    }
    let sent = (0..count).map(|n| {
        let sent = client.send_unordered(&open[n % links], &[7; 300]);
        packets(&sent.unwrap().1).pop().unwrap()
    });
    let sent = sent.collect();
    (server, side, sent)
}

#[test]
#[ignore = "a measurement"]
fn how_dear_a_packet_is() {
    for (paths, links) in [
        (10, 10),
        (1_000, 10),
        (10_000, 10),
        (30_000, 10),
        (10, 1_000),
        (10, 8_000),
    ] {
        let (mut relay, ids, sides) = relay_with(paths, links, TEST_TIME_MS);
        let raw: Vec<_> = (0..2_000)
            .map(|n| link_packet(ids[n % links], 0, 400))
            .collect();
        let start = std::time::Instant::now();
        for raw in &raw {
            assert_eq!(packets(&relay.handle_packet(sides[0], raw)).len(), 1);
        }
        let packet = start.elapsed() / raw.len() as u32;
        let start = std::time::Instant::now();
        for _ in 0..200 {
            relay.transport().clock().advance(1);
            let _ = relay.handle_timeout();
        }
        let timer = start.elapsed() / 200;
        std::println!("RELAY {paths} paths {links} links: a packet {packet:?}, a timer {timer:?}");
    }
    for links in [1, 100, 1_000, 4_000] {
        let (mut server, side, raw) = server_with(links, 2_000);
        let start = std::time::Instant::now();
        for raw in &raw {
            assert_eq!(server.handle_packet(side, raw).events.len(), 1);
        }
        let packet = start.elapsed() / raw.len() as u32;
        let start = std::time::Instant::now();
        for _ in 0..200 {
            server.transport().clock().advance(1);
            let _ = server.handle_timeout();
        }
        let timer = start.elapsed() / 200;
        std::println!("SERVER {links} links: a datagram {packet:?}, a timer {timer:?}");
    }
}
