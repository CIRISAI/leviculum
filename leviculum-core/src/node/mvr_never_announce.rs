//! mvr (leviculum#47): nothing about a never-announced destination leaves the
//! node.
//!
//! [`ROWS`] is the list of ways a node has to put one of its destinations on
//! the wire, or to answer for it out of something it cached or queued. Every
//! row runs twice, with a tap on every interface:
//!
//! - with an ordinary destination, where the row must put the frame it names
//!   on the interface it names. That is what makes the second run mean
//!   something: the path is really taken.
//! - with the same destination marked [`Destination::never_announced`], where
//!   no frame may carry its hash or either half of its public key.
//!
//! Two layers stop them. The code that would send an announce, or answer a
//! path request, knows the mark and does not (`Stopped::AtTheSource`); and
//! whatever is still sent passes a gate on its way to the driver
//! (`transport/never_announce.rs`). The gate is the only stop for a host that
//! dials its own private address and for the path requests a relay raises by
//! itself (`Stopped::AtTheGate`). No row may need it for an announce.
//!
//! The rows are the paths somebody thought of. [`no_sequence_of_events_leaks_it`]
//! runs the same events in random orders over the real node, with the mark set
//! in the middle of a life the destination had as an ordinary one.

extern crate std;

use std::collections::BTreeSet;
use std::format;
use std::string::{String, ToString};
use std::vec::Vec;

use rand_core::OsRng;

use crate::announce::AnnounceError;
use crate::constants::{MTU, TRUNCATED_HASHBYTES};
use crate::destination::{Destination, DestinationType, Direction, ProofStrategy};
use crate::identity::Identity;
use crate::link::{Link, LinkState};
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder, NodeEvent};
use crate::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::traits::{Clock, InterfaceMode, Storage};
use crate::transport::{Action, InterfaceId, TickOutput};
use crate::DestinationHash;

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;
type Hash = [u8; TRUNCATED_HASHBYTES];

/// Two network interfaces, a client of this node's shared instance, and an
/// index a returning connection comes back under.
const A: usize = 0;
const B: usize = 1;
const CLIENT: usize = 2;
const BACK: usize = 3;

const PEER: Hash = [0x5e; TRUNCATED_HASHBYTES];
const TUNNEL: [u8; 32] = [0x7a; 32];

/// RNS.Destination.hash(None, "rnstransport", "path", "request").
const PATH_REQUEST_DEST: Hash = [
    0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27, 0x61,
];

/// The destination under test, on an identity nothing else uses.
struct Subject {
    identity: Identity,
    hash: DestinationHash,
}

impl Subject {
    fn new() -> Self {
        let identity = Identity::generate(&mut OsRng);
        let hash = *ordinary(&identity).hash();
        Self { identity, hash }
    }

    /// Whether `frame` tells anybody about it: the hash, or either half of the
    /// public key, anywhere in the bytes.
    fn is_named_in(&self, frame: &[u8]) -> bool {
        let key = self.identity.public_key_bytes();
        let holds = |part: &[u8]| frame.windows(part.len()).any(|w| w == part);
        holds(self.hash.as_bytes()) || holds(&key[..32]) || holds(&key[32..])
    }
}

fn ordinary(identity: &Identity) -> Destination {
    let mut dest = Destination::new(
        Some(identity.clone()),
        Direction::In,
        DestinationType::Single,
        "mvr47",
        &["derived"],
    )
    .unwrap();
    dest.set_proof_strategy(ProofStrategy::All);
    dest
}

fn packed(packet: Packet) -> Vec<u8> {
    let mut buf = [0u8; MTU];
    let len = packet.pack(&mut buf).unwrap();
    buf[..len].to_vec()
}

fn packet(
    packet_type: PacketType,
    dest_type: DestinationType,
    via: Option<Hash>,
    destination_hash: Hash,
    data: Vec<u8>,
) -> Vec<u8> {
    packed(Packet {
        flags: PacketFlags {
            ifac_flag: false,
            header_type: via.map_or(HeaderType::Type1, |_| HeaderType::Type2),
            context_flag: false,
            transport_type: via.map_or(TransportType::Broadcast, |_| TransportType::Transport),
            dest_type,
            packet_type,
        },
        hops: 0,
        transport_id: via,
        destination_hash,
        context: PacketContext::None,
        data: PacketData::Owned(data),
    })
}

/// One run of one row.
struct Run {
    node: Node,
    subject: Subject,
    marked: bool,
    ifaces: BTreeSet<usize>,
    /// What each interface was handed since the destination was registered as
    /// the row wants it: `(interface, frame)`, a broadcast once for each.
    wire: Vec<(usize, Vec<u8>)>,
    /// Makes every path request, link request and data payload a new one.
    serial: u8,
}

impl Run {
    fn on(node: Node, marked: bool) -> Self {
        let mut run = Self {
            node,
            subject: Subject::new(),
            marked,
            ifaces: BTreeSet::new(),
            wire: Vec::new(),
            serial: 0,
        };
        run.add_interface(A);
        run.add_interface(B);
        run
    }

    /// A transport node that serves local programs too, so every row is also a
    /// row about what they are told.
    fn relay(marked: bool) -> Self {
        let mut run = Self::on(node(true), marked);
        run.add_interface(CLIENT);
        run.node.transport.set_local_client(CLIENT, true);
        run
    }

    /// An end node.
    fn leaf(marked: bool) -> Self {
        Self::on(node(false), marked)
    }

    fn add_interface(&mut self, iface: usize) {
        self.node.set_interface_name(iface, format!("if{iface}"));
        self.ifaces.insert(iface);
    }

    fn now(&self) -> u64 {
        self.node.transport().clock().now_ms()
    }

    fn tap(&mut self, out: TickOutput) {
        for action in out.actions {
            match action {
                Action::SendPacket { iface, data, .. } => self.wire.push((iface.0, data)),
                Action::Broadcast {
                    data,
                    exclude_iface,
                    exclude_peer,
                    exclude_ifaces,
                } => {
                    for &iface in &self.ifaces {
                        // An excluded peer narrows the exclusion to its link.
                        let left_out = exclude_ifaces.contains(&InterfaceId(iface))
                            || (exclude_iface == Some(InterfaceId(iface))
                                && exclude_peer.is_none());
                        if !left_out {
                            self.wire.push((iface, data.clone()));
                        }
                    }
                }
            }
        }
    }

    /// Time passes, with the timers a driver would run.
    fn pass(&mut self, ms: u64) {
        let end = self.now() + ms;
        while self.now() < end {
            let step = 250.min(end - self.now());
            self.node.transport().clock().advance(step);
            let out = self.node.handle_timeout();
            self.tap(out);
        }
    }

    fn arrives(&mut self, iface: usize, frame: &[u8]) {
        let out = self.node.handle_packet(InterfaceId(iface), frame);
        self.tap(out);
    }

    fn next_serial(&mut self) -> u8 {
        self.serial = self.serial.wrapping_add(1);
        self.serial
    }

    /// The destination, marked or not as this run has it. Whatever went out
    /// before is history: the row's own frames count from here.
    fn register(&mut self) {
        let dest = ordinary(&self.subject.identity);
        self.node.register_destination(if self.marked {
            dest.never_announced()
        } else {
            dest
        });
        self.wire.clear();
    }

    /// The same destination without the mark, whichever run this is.
    fn register_without_the_mark(&mut self) {
        self.node
            .register_destination(ordinary(&self.subject.identity));
    }

    fn unregister(&mut self) {
        self.node.unregister_destination(&self.subject.hash);
    }

    fn announce(&mut self) {
        if let Ok(out) = self.node.announce_destination(&self.subject.hash, None) {
            self.tap(out);
        }
    }

    /// An announce of the destination in somebody's hands: sent when it was
    /// still an ordinary one, here or on another node with its key.
    fn an_announce(&mut self) -> Vec<u8> {
        // A later emission than any before, or it would not be taken.
        self.node.transport().clock().advance(1_000);
        let now = self.now();
        let packet = ordinary(&self.subject.identity)
            .announce(None, &mut OsRng, now, now / 1_000)
            .unwrap();
        packed(packet)
    }

    fn its_announce_is_heard_on(&mut self, iface: usize) {
        let frame = self.an_announce();
        self.arrives(iface, &frame);
    }

    /// An announce of it left in the cache by code that does not know the mark.
    fn left_in_the_cache(&mut self) {
        let frame = self.an_announce();
        self.node
            .storage_mut()
            .set_announce_cache(self.subject.hash.into_bytes(), frame);
    }

    /// Somebody else's destination announces itself on `iface`.
    fn another_announce_on(&mut self, iface: usize) {
        let now = self.now();
        let packet = ordinary(&Identity::generate(&mut OsRng))
            .announce(None, &mut OsRng, now, now / 1_000)
            .unwrap();
        self.arrives(iface, &packed(packet));
    }

    /// Somebody on `iface` asks for the way to it, as an end node does or, with
    /// `asker`, as a transport node.
    fn is_asked_for_on(&mut self, iface: usize, asker: Option<Hash>) {
        let mut data = self.subject.hash.as_bytes().to_vec();
        data.extend(asker.into_iter().flatten());
        data.extend([self.next_serial(); TRUNCATED_HASHBYTES]);
        let frame = packet(
            PacketType::Data,
            DestinationType::Plain,
            None,
            PATH_REQUEST_DEST,
            data,
        );
        self.arrives(iface, &frame);
    }

    /// A packet for it that names this node as the relay.
    fn relayed_to_it(&mut self, packet_type: PacketType) {
        let via = *self.node.transport().identity().hash();
        let frame = packet(
            packet_type,
            DestinationType::Single,
            Some(via),
            self.subject.hash.into_bytes(),
            std::vec![self.next_serial(); 64],
        );
        self.arrives(A, &frame);
    }

    /// The frames since [`register`](Self::register) that tell about it.
    fn told(&self) -> Vec<(Kind, usize)> {
        self.wire
            .iter()
            .filter(|(_, frame)| self.subject.is_named_in(frame))
            .map(|(iface, frame)| (Kind::of(frame), *iface))
            .collect()
    }
}

fn node(transport: bool) -> Node {
    NodeCoreBuilder::new().enable_transport(transport).build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_defaults(),
    )
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Announce,
    PathRequest,
    LinkRequest,
    Other,
}

impl Kind {
    fn of(frame: &[u8]) -> Self {
        match Packet::unpack(frame) {
            Ok(p) if p.flags.packet_type == PacketType::Announce => Kind::Announce,
            Ok(p) if p.destination_hash == PATH_REQUEST_DEST => Kind::PathRequest,
            Ok(p) if p.flags.packet_type == PacketType::LinkRequest => Kind::LinkRequest,
            _ => Kind::Other,
        }
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Stopped {
    AtTheSource,
    AtTheGate,
}
use Stopped::{AtTheGate, AtTheSource};

struct Row {
    what: &'static str,
    /// What an ordinary destination gets sent on this path, and where.
    sends: (Kind, usize),
    /// What stops it for a marked one.
    stopped: Stopped,
    run: fn(bool) -> Run,
}

const fn row(what: &'static str, sends: (Kind, usize), run: fn(bool) -> Run) -> Row {
    Row {
        what,
        sends,
        stopped: AtTheSource,
        run,
    }
}

const fn gated(what: &'static str, sends: (Kind, usize), run: fn(bool) -> Run) -> Row {
    Row {
        what,
        sends,
        stopped: AtTheGate,
        run,
    }
}

/// Every path. A path that is added to the node belongs here.
const ROWS: &[Row] = &[
    // The host says so.
    row("announce", (Kind::Announce, B), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        run.announce();
        run
    }),
    row(
        "announce, to the programs on this machine",
        (Kind::Announce, CLIENT),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.announce();
            run
        },
    ),
    row(
        "announce, from an end node",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::leaf(marked);
            run.register();
            run.announce();
            run
        },
    ),
    row(
        "announce, from a client of a shared instance",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::leaf(marked);
            run.node.transport.set_shared_instance_interface(Some(A));
            run.register();
            run.announce();
            run
        },
    ),
    row("announce on one interface", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        let hash = run.subject.hash;
        if let Ok(out) = run.node.announce_destination_on_interface(&hash, None, A) {
            run.tap(out);
        }
        run
    }),
    row("announce to one peer", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        let hash = run.subject.hash;
        if let Ok(out) = run.node.announce_destination_to_peer(&hash, None, A, PEER) {
            run.tap(out);
        }
        run
    }),
    // A timer says so.
    row(
        "the management schedule and its second emission",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.node.mgmt_destinations.push(run.subject.hash);
            run.node.next_mgmt_announce_ms = Some(run.now());
            run.pass(60_000);
            run
        },
    ),
    // An interface or a peer comes up. Only what announced before is announced
    // again, and the cache is how the node knows.
    row("an interface comes up", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        run.left_in_the_cache();
        let out = run.node.handle_interface_up(A);
        run.tap(out);
        run.pass(5_000);
        run
    }),
    row("a connection is back", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        run.left_in_the_cache();
        let out = run.node.handle_interface_reconnected(A);
        run.tap(out);
        run.pass(5_000);
        run
    }),
    row(
        "the shared instance this node is a client of is back",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::leaf(marked);
            run.node.transport.set_shared_instance_interface(Some(A));
            run.register();
            run.left_in_the_cache();
            let out = run.node.handle_interface_reconnected(A);
            run.tap(out);
            run.pass(5_000);
            run
        },
    ),
    row("a peer comes up", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        run.left_in_the_cache();
        let (_, out) = run
            .node
            .announce_local_destinations_to_peer(InterfaceId(A), PEER);
        run.tap(out);
        run.pass(5_000);
        run
    }),
    row(
        "repeated on the node's other lines",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.left_in_the_cache();
            let (_, out) = run.node.repeat_own_announces();
            run.tap(out);
            run.pass(5_000);
            run
        },
    ),
    row(
        "an interface comes up, and a program here had announced it",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(CLIENT);
            run.pass(10_000);
            run.register();
            run.unregister();
            run.left_in_the_cache();
            let out = run.node.handle_interface_up(A);
            run.tap(out);
            run.pass(5_000);
            run
        },
    ),
    // Somebody asks.
    row("a path request", (Kind::Announce, A), |marked| {
        let mut run = Run::relay(marked);
        run.register();
        run.is_asked_for_on(A, None);
        run.pass(5_000);
        run
    }),
    row(
        "a path request at an end node",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::leaf(marked);
            run.register();
            run.is_asked_for_on(A, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "a path request from a transport node",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.is_asked_for_on(A, Some(PEER));
            run.pass(5_000);
            run
        },
    ),
    row(
        "a path request from a program on this machine",
        (Kind::Announce, CLIENT),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.is_asked_for_on(CLIENT, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "a path request, answered from the cache once it is off this node",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(A);
            run.pass(30_000);
            run.register();
            run.unregister();
            run.is_asked_for_on(B, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "a path request passed on once it is off this node",
        (Kind::PathRequest, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.set_interface_mode(A, InterfaceMode::Gateway);
            run.register();
            run.unregister();
            run.is_asked_for_on(A, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "a path request passed on to the programs on this machine",
        (Kind::PathRequest, CLIENT),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.is_asked_for_on(A, None);
            run
        },
    ),
    row(
        "a path request for what a program here had announced",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(CLIENT);
            run.pass(10_000);
            run.register();
            run.unregister();
            run.is_asked_for_on(B, None);
            run.pass(5_000);
            run
        },
    ),
    // It had a life before the mark, and something of it still waits.
    row(
        "an announce waiting to be passed on",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(A);
            run.register();
            run.pass(30_000);
            run
        },
    ),
    row(
        "the answer to an earlier path request, still in its grace",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::relay(marked);
            run.register_without_the_mark();
            run.is_asked_for_on(A, None);
            run.register();
            run.pass(5_000);
            run
        },
    ),
    row(
        "an announce put aside behind a path answer",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(A);
            run.is_asked_for_on(B, None);
            run.register();
            run.pass(30_000);
            run
        },
    ),
    row(
        "an own announce in the queue of a fresh interface",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            let other = ordinary(&Identity::generate(&mut OsRng));
            let other_hash = *other.hash();
            run.node.register_destination(other);
            let out = run.node.announce_destination(&other_hash, None).unwrap();
            run.tap(out);
            run.register_without_the_mark();
            run.announce();
            run.register();
            run.pass(5_000);
            run
        },
    ),
    row(
        "a heard announce in the queue of a slow interface",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.transport.register_interface_bitrate(B, 5_000);
            run.another_announce_on(A);
            run.its_announce_is_heard_on(A);
            run.pass(3_000);
            run.register();
            run.pass(120_000);
            run
        },
    ),
    row(
        "a heard announce held back by the burst limit",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.transport.set_interface_ingress_control(A, true);
            for _ in 0..12 {
                run.another_announce_on(A);
                run.node.transport().clock().advance(50);
            }
            let frame = {
                let now = run.now();
                packed(
                    ordinary(&run.subject.identity)
                        .announce(None, &mut OsRng, now, now / 1_000)
                        .unwrap(),
                )
            };
            run.arrives(A, &frame);
            run.register();
            run.unregister();
            run.pass(900_000);
            run
        },
    ),
    row(
        "a stored announce offered to a new peer",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(A);
            run.pass(30_000);
            run.register();
            run.unregister();
            let out = run.node.handle_interface_peer_up(InterfaceId(B), PEER);
            run.tap(out);
            run
        },
    ),
    row(
        "the way to it comes back with a tunnel",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.transport.handle_tunnel(A, TUNNEL);
            run.its_announce_is_heard_on(A);
            run.pass(10_000);
            run.register();
            run.unregister();
            let out = run.node.handle_interface_down(InterfaceId(A));
            run.tap(out);
            run.ifaces.remove(&A);
            run.add_interface(BACK);
            run.node.transport.handle_tunnel(BACK, TUNNEL);
            run.is_asked_for_on(B, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "a search for it that was already running",
        (Kind::PathRequest, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.set_interface_mode(A, InterfaceMode::Gateway);
            run.is_asked_for_on(A, None);
            run.register();
            run.pass(12_000);
            run
        },
    ),
    // Its announce is heard after the mark: an old one replayed, or another
    // node with its key.
    row(
        "its announce is heard and passed on",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.its_announce_is_heard_on(A);
            run.pass(30_000);
            run
        },
    ),
    row(
        "its announce is heard and handed to the programs on this machine",
        (Kind::Announce, CLIENT),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.its_announce_is_heard_on(A);
            run
        },
    ),
    row(
        "its announce answers a search that was already running",
        (Kind::Announce, A),
        |marked| {
            let mut run = Run::relay(marked);
            run.node.set_interface_mode(A, InterfaceMode::Gateway);
            run.is_asked_for_on(A, None);
            run.register();
            run.unregister();
            run.its_announce_is_heard_on(B);
            run
        },
    ),
    row(
        "a program here announces it after the mark",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.its_announce_is_heard_on(CLIENT);
            run.pass(10_000);
            run
        },
    ),
    // The host slips.
    row(
        "registered again without the mark",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.register_without_the_mark();
            run.announce();
            run.is_asked_for_on(A, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "taken off and registered again without the mark",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.register_without_the_mark();
            run.announce();
            run.is_asked_for_on(A, None);
            run.pass(5_000);
            run
        },
    ),
    row(
        "the registered value swapped for an unmarked one",
        (Kind::Announce, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            let hash = run.subject.hash;
            *run.node.destination_mut(&hash).unwrap() = ordinary(&run.subject.identity);
            run.announce();
            run.node.mgmt_destinations.push(hash);
            run.node.next_mgmt_announce_ms = Some(run.now());
            run.is_asked_for_on(A, None);
            run.left_in_the_cache();
            let out = run.node.handle_interface_up(A);
            run.tap(out);
            let (_, out) = run.node.repeat_own_announces();
            run.tap(out);
            run.pass(60_000);
            run
        },
    ),
    // Frames that are not announces and name it all the same.
    gated(
        "the host dials its own destination",
        (Kind::LinkRequest, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            let key = run.subject.identity.ed25519_verifying().to_bytes();
            let (_, _, out) = run.node.connect(run.subject.hash, &key).unwrap();
            run.tap(out);
            run.pass(60_000);
            run
        },
    ),
    gated(
        "the host asks for the way to it",
        (Kind::PathRequest, B),
        |marked| {
            let mut run = Run::leaf(marked);
            run.register();
            let hash = run.subject.hash;
            let out = run.node.request_path(&hash);
            run.tap(out);
            run
        },
    ),
    gated(
        "the host asks for the way to it on one interface",
        (Kind::PathRequest, A),
        |marked| {
            let mut run = Run::leaf(marked);
            run.register();
            let hash = run.subject.hash;
            let out = run.node.request_path_on(&hash, A);
            run.tap(out);
            run
        },
    ),
    gated(
        "a link request to relay, and no way to it",
        (Kind::PathRequest, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.relayed_to_it(PacketType::LinkRequest);
            run
        },
    ),
    gated(
        "a packet to relay, and no way to it",
        (Kind::PathRequest, B),
        |marked| {
            let mut run = Run::relay(marked);
            run.register();
            run.unregister();
            run.relayed_to_it(PacketType::Data);
            run
        },
    ),
    gated(
        "a relayed link request that was never proven",
        (Kind::PathRequest, A),
        |marked| {
            let mut run = Run::relay(marked);
            run.its_announce_is_heard_on(B);
            run.pass(30_000);
            run.relayed_to_it(PacketType::LinkRequest);
            run.register();
            run.pass(60_000);
            run
        },
    ),
];

/// The control: for an ordinary destination every row sends what it says, or
/// the second run of it proves nothing.
#[test]
fn every_row_is_a_path_an_ordinary_destination_is_told_on() {
    let missed: Vec<String> = ROWS
        .iter()
        .filter_map(|row| {
            let told = (row.run)(false).told();
            (!told.contains(&row.sends))
                .then(|| format!("{}: wanted {:?}, saw {told:?}", row.what, row.sends))
        })
        .collect();
    assert!(
        missed.is_empty(),
        "these rows do not take the path they name:\n{}",
        missed.join("\n")
    );
}

#[test]
fn no_row_tells_anybody_about_a_never_announced_destination() {
    let leaks: Vec<String> = ROWS
        .iter()
        .filter_map(|row| {
            let told = (row.run)(true).told();
            (!told.is_empty()).then(|| format!("{}: {told:?}", row.what))
        })
        .collect();
    assert!(
        leaks.is_empty(),
        "{} of {} paths tell about it:\n{}",
        leaks.len(),
        ROWS.len(),
        leaks.join("\n")
    );
}

/// The gate is a second stop and not the first: it never has to hold back an
/// announce, and it acts exactly in the rows that say so.
#[test]
fn an_announce_is_stopped_before_the_gate() {
    let wrong: Vec<String> = ROWS
        .iter()
        .filter_map(|row| {
            let withheld = (row.run)(true).node.transport.never_announce_withheld();
            let fits =
                withheld.announces == 0 && (withheld.other > 0) == (row.stopped == AtTheGate);
            (!fits).then(|| format!("{}: {:?}, {withheld:?}", row.what, row.stopped))
        })
        .collect();
    assert!(wrong.is_empty(), "{}", wrong.join("\n"));
}

/// The same events in random orders. Each run gives the destination an
/// ordinary life first and then marks it. The mark leaves nothing about it in
/// any table or queue, and from there on nothing may tell about it, and no
/// announce may get as far as the gate.
#[test]
fn no_sequence_of_events_leaks_it() {
    const RUNS: u64 = 200;
    const BEFORE: usize = 12;
    const AFTER: usize = 30;
    let mut control_told = 0usize;
    let mut had_kept: BTreeSet<&str> = BTreeSet::new();
    for seed in 0..RUNS {
        for marked in [false, true] {
            let mut run = if seed % 4 == 0 {
                Run::leaf(marked)
            } else {
                Run::relay(marked)
            };
            if seed % 3 == 0 {
                run.node.set_interface_mode(A, InterfaceMode::Gateway);
            }
            if seed % 5 == 0 {
                run.node.transport.register_interface_bitrate(B, 5_000);
            }
            let mut dice = Dice(seed.wrapping_mul(0x9e37_79b9_7f4a_7c15) | 1);
            let mut events: Vec<String> = Vec::new();
            for _ in 0..BEFORE {
                events.push(random_event(&mut run, &mut dice, false));
            }
            let kept = |run: &Run| {
                let hash = run.subject.hash.into_bytes();
                let places = run.node.transport.what_is_kept_about(&hash);
                places.into_iter().filter(|(_, held)| *held)
            };
            had_kept.extend(kept(&run).map(|(place, _)| place));
            run.register();
            events.push("REGISTERED".to_string());
            if marked {
                let left: Vec<_> = kept(&run).collect();
                assert!(
                    left.is_empty(),
                    "seed {seed}: {left:?} after\n{}",
                    events.join("\n")
                );
            }
            for _ in 0..AFTER {
                events.push(random_event(&mut run, &mut dice, true));
                if marked {
                    let told = run.told();
                    assert!(
                        told.is_empty(),
                        "seed {seed}: {told:?} after\n{}",
                        events.join("\n")
                    );
                }
            }
            if marked {
                let withheld = run.node.transport.never_announce_withheld();
                assert_eq!(
                    withheld.announces,
                    0,
                    "seed {seed}: an announce got as far as the gate after\n{}",
                    events.join("\n")
                );
            } else {
                control_told += usize::from(!run.told().is_empty());
            }
        }
    }
    assert_eq!(
        had_kept.len(),
        9,
        "the ordinary life must leave something in every place: {had_kept:?}"
    );
    assert!(
        control_told as u64 > RUNS * 9 / 10,
        "the events must be ones that tell about an ordinary destination: \
         {control_told} of {RUNS} runs did"
    );
}

/// xorshift64: the orders of events are the same every time.
struct Dice(u64);

impl Dice {
    fn below(&mut self, n: u64) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0 % n
    }

    fn one_of<T: Copy>(&mut self, of: &[T]) -> T {
        of[self.below(of.len() as u64) as usize]
    }
}

/// One event of the kinds the rows are made of. `registered` says whether the
/// destination has been registered as the run wants it.
fn random_event(run: &mut Run, dice: &mut Dice, registered: bool) -> String {
    let hash = run.subject.hash;
    let ifaces: Vec<usize> = run.ifaces.iter().copied().collect();
    let iface = dice.one_of(&ifaces);
    match dice.below(20) {
        0 => {
            run.announce();
            "announce".to_string()
        }
        1 => {
            if let Ok(out) = run
                .node
                .announce_destination_on_interface(&hash, None, iface)
            {
                run.tap(out);
            }
            format!("announce on {iface}")
        }
        2 => {
            let out = run.node.handle_interface_up(iface);
            run.tap(out);
            format!("interface {iface} up")
        }
        3 => {
            let out = run.node.handle_interface_peer_up(InterfaceId(iface), PEER);
            run.tap(out);
            let (_, out) = run
                .node
                .announce_local_destinations_to_peer(InterfaceId(iface), PEER);
            run.tap(out);
            format!("peer up on {iface}")
        }
        4 => {
            let (_, out) = run.node.repeat_own_announces();
            run.tap(out);
            "own announces repeated".to_string()
        }
        5 | 6 => {
            let asker = dice.one_of(&[None, Some(PEER)]);
            run.is_asked_for_on(iface, asker);
            format!("asked for on {iface}")
        }
        7 | 8 => {
            run.its_announce_is_heard_on(iface);
            format!("its announce heard on {iface}")
        }
        9 => {
            let burst = dice.one_of(&[1, 12]);
            for _ in 0..burst {
                run.another_announce_on(iface);
                run.node.transport().clock().advance(50);
            }
            format!("{burst} other announces heard on {iface}")
        }
        10 => {
            run.unregister();
            "taken off".to_string()
        }
        11 => {
            run.register_without_the_mark();
            "registered without the mark".to_string()
        }
        12 if registered => {
            let dest = ordinary(&run.subject.identity);
            run.node.register_destination(if run.marked {
                dest.never_announced()
            } else {
                dest
            });
            "registered with the mark".to_string()
        }
        13 => {
            run.left_in_the_cache();
            let now = run.now();
            run.node
                .storage_mut()
                .set_local_client_known_dest(hash.into_bytes(), now);
            "left in the cache".to_string()
        }
        14 => {
            run.node.mgmt_destinations = std::vec![hash];
            run.node.next_mgmt_announce_ms = Some(run.now());
            "management announces due".to_string()
        }
        15 => {
            run.relayed_to_it(PacketType::LinkRequest);
            "a link request to relay".to_string()
        }
        16 => {
            let key = run.subject.identity.ed25519_verifying().to_bytes();
            if let Ok((_, _, out)) = run.node.connect(hash, &key) {
                run.tap(out);
            }
            "dialled by the host".to_string()
        }
        17 => {
            let out = run.node.handle_interface_down(InterfaceId(iface));
            run.tap(out);
            run.node.set_interface_name(iface, format!("if{iface}"));
            run.node.transport.set_local_client(iface, iface == CLIENT);
            run.node.transport.handle_tunnel(iface, TUNNEL);
            format!("interface {iface} down and back with a tunnel")
        }
        _ => {
            let ms = dice.one_of(&[100, 700, 5_000, 40_000]);
            run.pass(ms);
            format!("{ms} ms")
        }
    }
}

/// Every way to ask for an announce says why there is none, and none is
/// cached.
#[test]
fn announcing_it_is_a_typed_error() {
    let mut run = Run::relay(true);
    run.register();
    let hash = run.subject.hash;
    for (what, result) in [
        ("all", run.node.announce_destination(&hash, Some(b"app"))),
        (
            "one interface",
            run.node.announce_destination_on_interface(&hash, None, A),
        ),
        (
            "one peer",
            run.node.announce_destination_to_peer(&hash, None, A, PEER),
        ),
    ] {
        assert!(
            matches!(result, Err(AnnounceError::NeverAnnounced)),
            "{what}: {result:?}"
        );
    }
    assert!(run
        .node
        .transport()
        .storage()
        .get_announce_cache(hash.as_bytes())
        .is_none());
}

/// The mark is on the value, so it holds before a registration too, and on the
/// registered destination whatever was registered over it.
#[test]
fn the_mark_stays() {
    let identity = Identity::generate(&mut OsRng);
    let mut dest = ordinary(&identity).never_announced();
    assert!(dest.is_never_announced());
    assert!(matches!(
        dest.announce(None, &mut OsRng, TEST_TIME_MS, TEST_TIME_MS / 1_000),
        Err(AnnounceError::NeverAnnounced)
    ));

    let mut run = Run::relay(true);
    run.register();
    let hash = run.subject.hash;
    let marked = |run: &Run| run.node.destination(&hash).unwrap().is_never_announced();
    assert!(marked(&run));
    run.register_without_the_mark();
    assert!(marked(&run), "registered over");
    run.unregister();
    run.register_without_the_mark();
    assert!(marked(&run), "taken off in between");
}

/// The host hears that somebody asked, as for an explicit-hash destination:
/// somebody out there knows the hash.
#[test]
fn the_host_is_told_who_asked_and_the_asker_is_not_told_anything() {
    let mut run = Run::relay(true);
    run.register();
    let hash = run.subject.hash;
    let mut data = hash.as_bytes().to_vec();
    data.extend([0x31; TRUNCATED_HASHBYTES]);
    let request = packet(
        PacketType::Data,
        DestinationType::Plain,
        None,
        PATH_REQUEST_DEST,
        data,
    );
    let out = run.node.handle_packet(InterfaceId(A), &request);
    assert!(out.events.iter().any(
        |e| matches!(e, NodeEvent::PathRequestReceived { destination_hash } if *destination_hash == hash)
    ));
    assert!(out.actions.is_empty(), "{:?}", out.actions);
}

/// The mark is about announces of this node's own SINGLE destinations. An OUT
/// destination is somebody else's, and a GROUP packet names its destination: to
/// hold those back would cut the host off from both without a word.
#[test]
fn the_mark_does_nothing_on_a_destination_that_has_no_announce() {
    let mut run = Run::relay(true);
    let theirs =
        Identity::from_public_key_bytes(&Identity::generate(&mut OsRng).public_key_bytes());
    let out = Destination::new(
        Some(theirs.unwrap()),
        Direction::Out,
        DestinationType::Single,
        "mvr47",
        &["theirs"],
    );
    let out = out.unwrap().never_announced();
    let theirs = *out.hash();
    run.node.register_destination(out);
    let asked = run.node.request_path(&theirs);
    run.tap(asked);
    assert_eq!(Kind::of(&run.wire[0].1), Kind::PathRequest);

    let mut group = Destination::new(
        Some(Identity::generate(&mut OsRng)),
        Direction::In,
        DestinationType::Group,
        "mvr47",
        &["group"],
    )
    .unwrap();
    group.create_group_key(&mut OsRng).unwrap();
    let group = group.never_announced();
    let hash = *group.hash();
    run.node.register_destination(group);
    run.wire.clear();
    let (_, sent) = run.node.send_single_packet(&hash, b"to all").unwrap();
    run.tap(sent);
    assert_eq!(run.wire.len(), run.ifaces.len(), "sent on every interface");
}

/// It is an ordinary destination for whoever knows it: a link comes up on a
/// request that names it, the proof verifies against its identity, a packet to
/// it is taken and proven, and none of what goes back names it.
#[test]
fn it_is_reached_by_who_knows_it() {
    let mut run = Run::relay(true);
    run.register();
    let hash = run.subject.hash;

    let mut link = Link::new_outgoing(hash, &mut OsRng);
    link.set_destination_keys(&run.subject.identity.ed25519_verifying().to_bytes())
        .unwrap();
    let request = packet(
        PacketType::LinkRequest,
        DestinationType::Single,
        None,
        hash.into_bytes(),
        link.create_link_request().to_vec(),
    );
    link.set_link_id(Link::calculate_link_id(&request));
    run.arrives(A, &request);
    let proof = run
        .wire
        .iter()
        .filter_map(|(_, f)| Packet::unpack(f).ok())
        .find(|p| {
            p.flags.packet_type == PacketType::Proof && p.destination_hash == *link.id().as_bytes()
        })
        .expect("the link request is proven");
    link.process_proof(proof.data.as_slice()).unwrap();
    assert_eq!(link.state(), LinkState::Active);

    let before = run.wire.len();
    let sealed = run
        .subject
        .identity
        .encrypt(b"for the group", &mut OsRng)
        .unwrap();
    let frame = packet(
        PacketType::Data,
        DestinationType::Single,
        None,
        hash.into_bytes(),
        sealed,
    );
    let out = run.node.handle_packet(InterfaceId(A), &frame);
    assert!(
        out.events.iter().any(
            |e| matches!(e, NodeEvent::PacketReceived { data, .. } if data == b"for the group")
        ),
        "{:?}",
        out.events
    );
    run.tap(out);
    assert!(run.wire.len() > before, "the packet is proven");
    assert_eq!(run.told(), Vec::new());
}

/// Upstream's path self-repair (`run_path_self_repair` in leviculum-std)
/// announces afresh whatever this list names, so a destination that never
/// announces stays off it, whatever the cache still holds.
#[test]
fn the_self_repair_list_never_names_one() {
    for marked in [false, true] {
        let mut run = Run::leaf(marked);
        run.register();
        run.left_in_the_cache();
        let named = !run.node.announced_destination_hashes().is_empty();
        assert_eq!(named, !marked, "marked never-announce: {marked}");
    }
}
