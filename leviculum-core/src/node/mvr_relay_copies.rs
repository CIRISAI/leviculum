//! What a node sends for what it gets (+ciris, leviculum#48).
//!
//! A relay works for strangers, and none of them may use it to shout at the
//! others. Whatever a packet says of itself, it leaves on each interface once at
//! the most, an announce as often as a relay repeats one, and nothing when it
//! comes a second time. Nor are many different packets a way around that. A
//! thousand for destinations that a relay didn't know made it ask for a thousand
//! paths, on every interface it had.
//!
//! What everybody may have of it is an answer. When five nodes asked for the same
//! path within 400 ms, two of them got one.

extern crate std;

use std::string::ToString;
use std::vec;
use std::vec::Vec;

use rand_core::{OsRng, RngCore};

use crate::constants::{
    DISCOVERY_RETRY_INTERVAL_MS, DISCOVERY_TIMEOUT_MS, MTU, PATHFINDER_RETRIES,
    PATH_REQUEST_GRACE_MS, PATH_REQUEST_RG_MS, TRUNCATED_HASHBYTES,
};
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder};
use crate::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::traits::{Clock, InterfaceMode, Storage as _};
use crate::transport::{Action, InterfaceId, TickOutput};

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;
type Hash = [u8; TRUNCATED_HASHBYTES];
/// How many packets left on each interface.
type Copies = Vec<usize>;

/// The interfaces of a relay: one leads to the destination, one to who has a link
/// with it, and the others to neighbours that have no part in it.
const EAST: usize = 0;
const WEST: usize = 1;
const NORTH: usize = 2;
const ALL: usize = 5;

fn node(interfaces: usize) -> Node {
    let clock = MockClock::new(TEST_TIME_MS);
    let storage = MemoryStorage::with_defaults();
    let mut node = NodeCoreBuilder::new()
        .enable_transport(interfaces > 1)
        .build(OsRng, clock, storage);
    for n in 0..interfaces {
        node.set_interface_name(n, n.to_string());
        let _ = node.handle_interface_up(n);
    }
    node
}

fn pass(node: &mut Node, ms: u64) -> TickOutput {
    node.transport().clock().advance(ms);
    node.handle_timeout()
}

fn random() -> Hash {
    let mut hash = [0; TRUNCATED_HASHBYTES];
    OsRng.fill_bytes(&mut hash);
    hash
}

fn destination() -> Destination {
    let identity = Some(Identity::generate(&mut OsRng));
    let (way, kind) = (Direction::In, DestinationType::Single);
    let mut destination = Destination::new(identity, way, kind, "mvr", &["copies"]).unwrap();
    destination.set_accepts_links(true);
    destination
}

fn raw(packet: &Packet) -> Vec<u8> {
    let mut raw = [0; MTU];
    let len = packet.pack(&mut raw).unwrap();
    raw[..len].to_vec()
}

fn announce(destination: &mut Destination, now: u64) -> Vec<u8> {
    raw(&destination
        .announce(None, &mut OsRng, now, now / 1_000)
        .unwrap())
}

fn data_packet(relay: &Node, to: Hash, dest_type: DestinationType, data: Vec<u8>) -> Packet {
    let named = dest_type == DestinationType::Single;
    Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: [HeaderType::Type1, HeaderType::Type2][usize::from(named)],
            context_flag: false,
            transport_type: [TransportType::Broadcast, TransportType::Transport]
                [usize::from(named)],
            dest_type,
            packet_type: PacketType::Data,
        },
        hops: 0,
        transport_id: named.then(|| *relay.transport().identity().hash()),
        destination_hash: to,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    }
}

fn path_request(relay: &Node, to: Hash) -> Vec<u8> {
    let asked = *relay.transport().path_request_hash();
    let data = [to, random(), random()].concat();
    raw(&data_packet(relay, asked, DestinationType::Plain, data))
}

/// What leaves, and on which interface.
fn left(out: TickOutput) -> Vec<(usize, Vec<u8>)> {
    let mut left = Vec::new();
    for action in out.actions {
        match action {
            Action::SendPacket { iface, data, .. } => left.push((iface.0, data)),
            Action::Broadcast {
                data,
                exclude_iface,
                exclude_ifaces,
                ..
            } => {
                for n in (0..ALL).map(InterfaceId) {
                    if exclude_iface != Some(n) && !exclude_ifaces.contains(&n) {
                        left.push((n.0, data.clone()));
                    }
                }
            }
        }
    }
    left
}

fn count(out: TickOutput, copies: &mut Copies) {
    for (n, _) in left(out) {
        copies[n] += 1;
    }
}

/// What the relay sends for one packet, a minute later included.
#[derive(Debug)]
struct Sent {
    /// For the path to some destination.
    questions: Copies,
    others: Copies,
}

fn sent(relay: &mut Node, from: usize, raw: &[u8]) -> Sent {
    let asks = *relay.transport().path_request_hash();
    let (mut questions, mut others) = (vec![0; ALL], vec![0; ALL]);
    let mut out = left(relay.handle_packet(InterfaceId(from), raw));
    out.extend((0..12).flat_map(|_| left(pass(relay, 5_000))));
    for (on, raw) in out {
        let asked = Packet::unpack(&raw).unwrap().destination_hash == asks;
        [&mut others, &mut questions][usize::from(asked)][on] += 1;
    }
    Sent { questions, others }
}

fn copies(relay: &mut Node, from: usize, raw: &[u8]) -> Copies {
    let Sent { questions, others } = sent(relay, from, raw);
    questions.iter().zip(others).map(|(a, b)| a + b).collect()
}

/// A relay that knows a destination and has a link to it go through.
struct World {
    relay: Node,
    to: Hash,
    link: Hash,
    /// What made the link, and on which interface it came.
    came: Vec<(usize, Vec<u8>)>,
}

impl World {
    fn new() -> World {
        let mut relay = node(ALL);
        let mut to = destination();
        let (mut there, mut caller) = (node(1), node(1));
        let key = to.identity().unwrap().ed25519_verifying().to_bytes();
        let known = announce(&mut to, TEST_TIME_MS);
        let mut heard = left(relay.handle_packet(InterfaceId(EAST), &known));
        heard.extend((0..12).flat_map(|_| left(pass(&mut relay, 5_000))));
        for (_, raw) in heard.iter().filter(|(on, _)| *on == WEST) {
            let _ = caller.handle_packet(InterfaceId(0), raw);
        }
        let hash = *to.hash();
        let (link, _, out) = caller.connect(hash, &key).unwrap();
        there.register_destination(to);
        let mut came = Vec::new();
        let mut line: Vec<_> = left(out).into_iter().map(|(_, raw)| (WEST, raw)).collect();
        while !line.is_empty() {
            let (from, raw) = line.remove(0);
            for (to, raw) in left(relay.handle_packet(InterfaceId(from), &raw)) {
                let end = [&mut there, &mut caller][to].handle_packet(InterfaceId(0), &raw);
                line.extend(
                    left(end)
                        .into_iter()
                        .filter(|(n, _)| *n == 0)
                        .map(|(_, raw)| (to, raw)),
                );
            }
            came.push((from, raw));
        }
        assert!(there.link(&link).is_some_and(|link| link.is_active()));
        let (to, link) = (*hash.as_bytes(), *link.as_bytes());
        World {
            relay,
            to,
            link,
            came,
        }
    }
}

const HEADERS: [HeaderType; 2] = [HeaderType::Type1, HeaderType::Type2];
const WAYS: [TransportType; 2] = [TransportType::Broadcast, TransportType::Transport];
const KINDS: [DestinationType; 4] = [
    DestinationType::Single,
    DestinationType::Group,
    DestinationType::Plain,
    DestinationType::Link,
];
const TYPES: [PacketType; 4] = [
    PacketType::Data,
    PacketType::Announce,
    PacketType::LinkRequest,
    PacketType::Proof,
];
const CONTEXTS: [PacketContext; 17] = [
    PacketContext::None,
    PacketContext::Resource,
    PacketContext::ResourceReq,
    PacketContext::ResourcePrf,
    PacketContext::CacheRequest,
    PacketContext::Request,
    PacketContext::PathResponse,
    PacketContext::Channel,
    PacketContext::Keepalive,
    PacketContext::LinkClose,
    PacketContext::LinkProof,
    PacketContext::Lrrtt,
    PacketContext::Lrproof,
    PacketContext::Datagram,
    PacketContext::Bulk,
    PacketContext::LinkKey,
    PacketContext::Unknown(0x42),
];

/// These come again unchanged when nobody answered, or the ends of a link know a
/// second one by its number. So a relay passes on every copy it gets: whoever
/// sends one more has one more sent.
const REPEATED: [PacketContext; 8] = [
    PacketContext::Resource,
    PacketContext::ResourceReq,
    PacketContext::ResourcePrf,
    PacketContext::CacheRequest,
    PacketContext::Channel,
    PacketContext::Keepalive,
    PacketContext::Datagram,
    PacketContext::Bulk,
];

#[test]
fn whatever_a_packet_says_it_leaves_once() {
    let mut passed_on = 0;
    let headers = || HEADERS.iter().flat_map(|h| WAYS.map(|w| (*h, w)));
    for (packet_type, dest_type) in TYPES.iter().flat_map(|t| KINDS.map(|k| (*t, k))) {
        let world = World::new();
        let (mut relay, link) = (world.relay, world.link);
        let asks = *relay.transport().path_request_hash();
        for (context, (header_type, transport_type)) in
            CONTEXTS.iter().flat_map(|c| headers().map(|h| (*c, h)))
        {
            for destination_hash in [world.to, link, asks, random()] {
                // A relay forgets a link that nothing goes over.
                let keep = data_packet(&relay, link, DestinationType::Link, random().to_vec());
                let _ = relay.handle_packet(InterfaceId(WEST), &raw(&keep));
                let named = header_type == HeaderType::Type2;
                let packet = Packet {
                    flags: PacketFlags {
                        ifac_flag: false,
                        header_type,
                        context_flag: false,
                        transport_type,
                        dest_type,
                        packet_type,
                    },
                    hops: 0,
                    transport_id: named.then(|| *relay.transport().identity().hash()),
                    destination_hash,
                    context,
                    data: PacketData::Owned([random(); 4].concat()),
                };
                let what = std::format!("{:?} {context:?} {destination_hash:?}", packet.flags);
                for (n, from) in [WEST, WEST, NORTH].into_iter().enumerate() {
                    let sent = sent(&mut relay, from, &raw(&packet));
                    // A question on each interface, if the relay doesn't know
                    // where to, or nobody answers a link request.
                    assert!(sent.questions.iter().all(|n| *n <= 1), "{what} {sent:?}");
                    let copies: usize = sent.others.iter().sum();
                    let again = n > 0 && !REPEATED.contains(&context);
                    assert!(copies <= usize::from(!again), "{what} {n} {sent:?}");
                    passed_on += copies;
                }
            }
        }
    }
    assert!(passed_on > 500, "the packets reached what they are to test");
}

/// What made the link comes again, from everywhere.
#[test]
fn what_went_through_does_not_go_again() {
    let mut world = World::new();
    assert_eq!(
        world.came.len(),
        3,
        "a request, its proof, and the round trip"
    );
    for (_, raw) in &world.came {
        let context = Packet::unpack(raw).unwrap().context;
        // A link's proof is exempt from the filter, but only where it came from
        // it goes on.
        let most = usize::from(context == PacketContext::Lrproof);
        for from in 0..ALL {
            let copies = copies(&mut world.relay, from, raw);
            assert!(
                copies.iter().sum::<usize>() <= most,
                "{context:?} {copies:?}"
            );
        }
    }
}

#[test]
fn an_announce_leaves_as_often_as_a_relay_repeats_one() {
    let mut relay = node(ALL);
    let raw = announce(&mut destination(), TEST_TIME_MS);
    let first = copies(&mut relay, WEST, &raw);
    assert!(first
        .iter()
        .all(|n| *n <= 1 + usize::from(PATHFINDER_RETRIES)));
    assert!(first.iter().all(|n| *n > 0), "{first:?}");
    for from in 0..ALL {
        assert_eq!(copies(&mut relay, from, &raw), [0; ALL]);
    }
}

/// A gateway looks for what somebody asks for: once on every other interface, and
/// again until it gives up.
#[test]
fn a_gateway_asks_on_so_many_times() {
    let mut relay = node(ALL);
    relay.set_interface_mode(NORTH, InterfaceMode::Gateway);
    let ask = path_request(&relay, random());
    let first = copies(&mut relay, NORTH, &ask);
    let most = 1 + (DISCOVERY_TIMEOUT_MS / DISCOVERY_RETRY_INTERVAL_MS) as usize;
    assert_eq!(first[NORTH], 0);
    assert!(first.iter().all(|n| *n <= most), "{first:?}");
    assert_eq!(copies(&mut relay, NORTH, &ask), [0; ALL]);
}

/// A thousand different packets in ten seconds.
fn flood(relay: &mut Node, from: usize, mut packet: impl FnMut(&mut Node) -> Vec<u8>) -> Copies {
    let mut copies = vec![0; ALL];
    for _ in 0..1_000 {
        let raw = packet(relay);
        count(relay.handle_packet(InterfaceId(from), &raw), &mut copies);
        count(pass(relay, 10), &mut copies);
    }
    copies
}

fn for_a_stranger(relay: &Node, packet_type: PacketType) -> Vec<u8> {
    let data = [random(), random(), random(), random()].concat();
    let mut packet = data_packet(relay, random(), DestinationType::Single, data);
    packet.flags.packet_type = packet_type;
    raw(&packet)
}

/// What comes to a relay from the one it is given.
type Make = fn(&mut Node, Hash) -> Vec<u8>;

#[test]
fn many_packets_are_not_many_questions() {
    let kinds: [(&str, usize, Make); 6] = [
        ("data", 8, |relay, _| {
            for_a_stranger(relay, PacketType::Data)
        }),
        ("link requests", 8, |relay, _| {
            for_a_stranger(relay, PacketType::LinkRequest)
        }),
        ("proofs", 0, |relay, _| {
            for_a_stranger(relay, PacketType::Proof)
        }),
        ("questions", 8, |relay, _| path_request(relay, random())),
        // Who asks has an answer each time one is due.
        ("questions for one", 25, |relay, to| path_request(relay, to)),
        ("announces", 8, |relay, _| {
            announce(&mut destination(), relay.transport().clock().now_ms())
        }),
    ];
    for mode in [InterfaceMode::Full, InterfaceMode::Gateway] {
        for (what, most, packet) in kinds {
            let World { mut relay, to, .. } = World::new();
            // Two hours on, a relay's limits are no longer those for a new
            // interface.
            for _ in 0..3 {
                let _ = pass(&mut relay, 3_600_000);
            }
            relay.set_interface_mode(WEST, mode);
            for n in 0..ALL {
                relay.set_interface_peer_count(n, 1);
            }
            let copies = flood(&mut relay, WEST, |relay| packet(relay, to));
            assert!(
                copies.iter().all(|n| *n <= most),
                "{what} on a {mode:?} interface: {copies:?}"
            );
        }
    }
}

/// A relay knows many destinations, and some of them are silent. A link request
/// to each of these is no question about each.
#[test]
fn link_requests_that_nobody_answers_are_not_many_questions() {
    let mut relay = node(ALL);
    let silent: Vec<Hash> = (0..100)
        .map(|_| {
            let mut one = destination();
            let now = relay.transport().clock().now_ms();
            copies(&mut relay, EAST, &announce(&mut one, now));
            *one.hash().as_bytes()
        })
        .collect();
    let mut copies = vec![0; ALL];
    for to in &silent {
        assert!(relay.transport().path(to).is_some());
        let keys = [random(), random(), random(), random()].concat();
        let mut packet = data_packet(&relay, *to, DestinationType::Single, keys);
        packet.flags.packet_type = PacketType::LinkRequest;
        let passed_on = left(relay.handle_packet(InterfaceId(WEST), &raw(&packet)));
        assert_eq!(passed_on.len(), 1);
    }
    for _ in 0..60 {
        count(pass(&mut relay, 1_000), &mut copies);
    }
    assert_eq!(copies, [8; ALL]);
}

/// Who floods a relay does not use up what it does for the others.
#[test]
fn a_flood_leaves_the_others_their_question() {
    let mut relay = node(ALL);
    let of = |relay: &mut Node, from, packet: &[u8]| {
        let out = relay.handle_packet(InterfaceId(from), packet);
        left(out).len()
    };
    let asked: usize = (0..100)
        .map(|_| {
            let packet = for_a_stranger(&relay, PacketType::Data);
            of(&mut relay, WEST, &packet)
        })
        .sum();
    assert_eq!(asked, 8 * ALL);
    for _ in 0..8 {
        let packet = for_a_stranger(&relay, PacketType::Data);
        assert_eq!(of(&mut relay, NORTH, &packet), ALL);
    }
    // From everywhere together it is no more than that.
    let packet = for_a_stranger(&relay, PacketType::Data);
    assert_eq!(of(&mut relay, EAST, &packet), 0);
    let stats = relay.transport_stats();
    assert_eq!(stats.path_request_stranger_withholds(), 92 + 1);
    // And after a while it does it again.
    let _ = pass(&mut relay, 16_000);
    assert_eq!(of(&mut relay, WEST, &packet), 0, "seen before");
    let packet = for_a_stranger(&relay, PacketType::Data);
    assert_eq!(of(&mut relay, WEST, &packet), ALL);
}

/// A node that is asked for paths, and when it answered whom.
struct Asked {
    node: Node,
    /// Milliseconds since the first question.
    now: u64,
    answers: Vec<(usize, u64)>,
}

impl Asked {
    /// About a destination it knows a path to, or one of its own.
    fn new(own: bool, interfaces: usize) -> (Asked, Hash) {
        let mut node = node(interfaces);
        let mut about = destination();
        let hash = *about.hash().as_bytes();
        if own {
            node.register_destination(about);
        } else {
            let raw = announce(&mut about, TEST_TIME_MS);
            copies(&mut node, EAST, &raw);
        }
        let _ = pass(&mut node, 60_000);
        let (now, answers) = (0, Vec::new());
        (Asked { node, now, answers }, hash)
    }

    fn took(&mut self, out: TickOutput, about: Hash) {
        for (to, raw) in left(out) {
            let packet = Packet::unpack(&raw).unwrap();
            assert_eq!(packet.flags.packet_type, PacketType::Announce);
            assert_eq!(packet.context, PacketContext::PathResponse);
            assert_eq!(packet.destination_hash, about);
            self.answers.push((to, self.now));
        }
    }

    fn ask(&mut self, from: usize, about: Hash) {
        let raw = path_request(&self.node, about);
        let out = self.node.handle_packet(InterfaceId(from), &raw);
        self.took(out, about);
    }

    /// The host calls when the node says so, as a driver does.
    fn wait(&mut self, ms: u64, about: Hash) {
        let end = self.now + ms;
        while self.now < end {
            let clock = self.node.transport().clock();
            let due = self.node.next_deadline().unwrap_or(u64::MAX);
            let step = due.saturating_sub(clock.now_ms()).clamp(1, end - self.now);
            self.now += step;
            let out = pass(&mut self.node, step);
            self.took(out, about);
        }
    }
}

#[test]
fn everybody_who_asks_gets_one_answer_in_time() {
    for own in [false, true] {
        for gap in [0, 1, 50, 200, 399, 500] {
            let (mut asked, about) = Asked::new(own, 30);
            // Nobody asks where the destination is.
            let askers: Vec<usize> = (usize::from(!own)..30).collect();
            let mut due = Vec::new();
            for from in &askers {
                asked.ask(*from, about);
                due.push((*from, asked.now + PATH_REQUEST_GRACE_MS));
                asked.wait(gap, about);
            }
            asked.wait(60_000, about);
            asked.answers.sort_unstable();
            assert_eq!(asked.answers, due, "{gap} ms apart, its own: {own}");
        }
    }
}

/// Who asks again before it has the answer has it no later for that, and doesn't
/// keep the others from theirs.
#[test]
fn asking_again_puts_nothing_off() {
    for own in [false, true] {
        let (mut asked, about) = Asked::new(own, ALL);
        asked.ask(NORTH, about);
        for _ in 0..39 {
            asked.wait(10, about);
            asked.ask(WEST, about);
        }
        asked.wait(60_000, about);
        let due = [
            (NORTH, PATH_REQUEST_GRACE_MS),
            (WEST, 10 + PATH_REQUEST_GRACE_MS),
        ];
        assert_eq!(asked.answers, due, "its own: {own}");
    }
}

/// Who asks again after the answer, because that got lost, has another. A board
/// asks every five seconds, and about as long what was sent may stay in the table
/// if the host comes back late.
#[test]
fn who_asks_again_after_the_answer_has_another() {
    for case in 0..8 {
        let [own, late, other] = [1, 2, 4].map(|bit| case & bit != 0);
        let first = [WEST, NORTH][usize::from(other)];
        for after in (100..7_000).step_by(100) {
            let (mut asked, about) = Asked::new(own, ALL);
            asked.ask(first, about);
            asked.wait(PATH_REQUEST_GRACE_MS, about);
            if late {
                asked.now += after;
                asked.node.transport().clock().advance(after);
            } else {
                asked.wait(after, about);
            }
            let again = asked.now;
            asked.ask(WEST, about);
            asked.wait(60_000, about);
            let due = [(first, 0), (WEST, again)];
            let due = due.map(|(to, at)| (to, at + PATH_REQUEST_GRACE_MS));
            let case = std::format!("its own: {own}, a late host: {late}, from {first}");
            assert_eq!(asked.answers, due, "{after} ms later, {case}");
        }
    }
}

/// On a roaming interface an answer takes longer. Who asks on another one
/// meanwhile is answered first, and neither instead of the other.
#[test]
fn who_waits_longer_is_not_forgotten() {
    let (mut asked, about) = Asked::new(false, ALL);
    asked.node.set_interface_mode(NORTH, InterfaceMode::Roaming);
    asked.ask(NORTH, about);
    asked.wait(100, about);
    asked.ask(WEST, about);
    asked.wait(100, about);
    asked.ask(ALL - 1, about);
    asked.wait(60_000, about);
    let due = [
        (WEST, 100 + PATH_REQUEST_GRACE_MS),
        (ALL - 1, 200 + PATH_REQUEST_GRACE_MS),
        (NORTH, PATH_REQUEST_GRACE_MS + PATH_REQUEST_RG_MS),
    ];
    assert_eq!(asked.answers, due);
}

/// Nor does an interface that can't send yet hold the others up.
#[test]
fn an_answer_waits_for_its_interface() {
    let (mut asked, about) = Asked::new(false, ALL);
    let ready_ms = asked.node.transport().clock().now_ms() + 900;
    asked
        .node
        .transport
        .set_interface_next_slot_ms(NORTH, ready_ms);
    for from in [WEST, NORTH, ALL - 1] {
        asked.ask(from, about);
    }
    asked.wait(60_000, about);
    let due = [
        (WEST, PATH_REQUEST_GRACE_MS),
        (ALL - 1, PATH_REQUEST_GRACE_MS),
        (NORTH, 900),
    ];
    assert_eq!(asked.answers, due);
}

/// Who is gone gets no answer, and the others theirs.
#[test]
fn an_interface_that_goes_leaves_the_line() {
    let (mut asked, about) = Asked::new(false, ALL);
    for from in [WEST, NORTH, ALL - 1] {
        asked.ask(from, about);
    }
    let out = asked.node.handle_interface_down(InterfaceId(NORTH));
    asked.took(out, about);
    asked.wait(60_000, about);
    let who: Vec<_> = asked.answers.iter().map(|(who, _)| *who).collect();
    assert_eq!(who, [WEST, ALL - 1]);
}

/// The path goes while they wait: nothing to say.
#[test]
fn no_answer_without_a_path() {
    let (mut asked, about) = Asked::new(false, ALL);
    for from in [WEST, NORTH, ALL - 1] {
        asked.ask(from, about);
    }
    asked.node.transport.storage_mut().remove_path(&about);
    asked.wait(60_000, about);
    let who: Vec<_> = asked.answers.iter().map(|(who, _)| *who).collect();
    assert_eq!(
        who,
        [WEST],
        "what the announce table holds goes out as before"
    );
}

/// An announce that was to go round when the questions came goes round after
/// the first answer.
#[test]
fn an_answer_keeps_no_announce_from_the_others() {
    let mut relay = node(ALL);
    let mut about = destination();
    let known = announce(&mut about, TEST_TIME_MS);
    let mut heard = left(relay.handle_packet(InterfaceId(EAST), &known));
    // The first to ask is not the first to be answered.
    relay.set_interface_mode(NORTH, InterfaceMode::Roaming);
    for from in [NORTH, WEST, ALL - 1] {
        let ask = path_request(&relay, *about.hash().as_bytes());
        heard.extend(left(relay.handle_packet(InterfaceId(from), &ask)));
    }
    heard.extend((0..200).flat_map(|_| left(pass(&mut relay, 100))));
    let (mut answers, mut round) = (vec![0; ALL], vec![0; ALL]);
    for (on, raw) in heard {
        let answer = Packet::unpack(&raw).unwrap().context == PacketContext::PathResponse;
        [&mut round, &mut answers][usize::from(answer)][on] += 1;
    }
    assert_eq!(answers, [0, 1, 1, 0, 1]);
    assert!(round.iter().skip(1).all(|n| *n > 0), "{round:?}");
}
