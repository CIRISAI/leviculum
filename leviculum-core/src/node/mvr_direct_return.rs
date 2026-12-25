//! mvr: a link's way back from its direct path, explored (+ciris,
//! leviculum#131, leviculum#122).
//!
//! Which of two packets arrives first decides what an end does here, so
//! examples are not enough. [`World`] runs the two real nodes over two paths
//! with a delay of their own each, plays the driver (its probe, its punch,
//! its direct interface with the silence bound, its timer), and lets chosen
//! relay packets arrive very late or never. [`explore`] then runs every
//! choice of up to two such packets and checks each run against what must
//! hold.

extern crate std;

use std::collections::BTreeSet;
use std::format;
use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use super::mvr_direct_link::{a_public, add_direct_iface, add_iface, b_public, facilitator, Node};
use crate::destination::{Destination, DestinationType, Direction};
use crate::direct_link::wire::SessionId;
use crate::direct_link::ProbeProtocol;
use crate::identity::Identity;
use crate::link::LinkId;
use crate::node::{DirectLinkConfig, DirectLinkJob, DirectLinkPolicy, NodeCoreBuilder, NodeEvent};
use crate::test_utils::{MockClock, TEST_TIME_MS};
use crate::transport::{Action, InterfaceId, TickOutput};

/// The driver's direct interface with a peer that runs the two-sided commit
/// (`leviculum-std/src/interfaces/direct_udp.rs`, which this crate cannot
/// see): a probe the peer acks every 5 s, and down when nothing was heard for
/// 15 s, which it looks at once per probe.
const PROBE_EVERY_MS: u64 = 5_000;
const SILENT_MS: u64 = 15_000;
/// The longest a direct path that carries nothing goes unnoticed.
const DETECT_MS: u64 = SILENT_MS + PROBE_EVERY_MS;
/// An interface the node asked to close still carries this long.
const CLOSE_FLUSH_MS: u64 = 500;
/// The driver's facilitator probe, its punch window, how often it knocks,
/// and its path MTU probe on a path that answers.
const FACILITATOR_MS: u64 = 150;
const PUNCH_WINDOW_MS: u64 = 10_000;
const PUNCH_EVERY_MS: u64 = 100;
const MTU_PROBE_MS: u64 = 600;
/// How much later than usual a late packet arrives: past the old grace.
const LATE_MS: u64 = 11_000;

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Who {
    A = 0,
    B = 1,
}

impl Who {
    fn other(self) -> Who {
        match self {
            Who::A => Who::B,
            Who::B => Who::A,
        }
    }
}

const BOTH: [Who; 2] = [Who::A, Who::B];

/// What crosses a path.
#[derive(Clone)]
enum Wire {
    /// A Reticulum packet.
    Packet(Vec<u8>),
    /// A sequenced punch frame: the punch itself, or an interface's probe.
    Punch,
    /// The answer to one.
    Ack,
}

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Via {
    Relay,
    Direct(SessionId),
}

struct InFlight {
    at: u64,
    order: u64,
    to: Who,
    via: Via,
    wire: Wire,
}

/// What happens to one relay packet.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Fate {
    Late,
    Lost,
}

/// A direct interface as the driver runs it.
struct DirectIface {
    index: usize,
    session: SessionId,
    last_heard: u64,
    next_probe: u64,
    closes_at: Option<u64>,
}

/// A punch as the driver runs it.
struct Punching {
    session: SessionId,
    next_knock: u64,
    until: u64,
    heard: bool,
    acked: bool,
    /// The path is found and its MTU probed until then.
    up_at: Option<u64>,
    early: Vec<Vec<u8>>,
}

struct End {
    node: Node,
    mesh: usize,
    next_poll: u64,
    direct: Vec<DirectIface>,
    punching: Option<Punching>,
    /// A facilitator probe's answer, due then.
    probed: Option<(u64, SessionId)>,
    events: Vec<(u64, NodeEvent)>,
    /// Application messages said and heard.
    said: u32,
    heard: Vec<u32>,
    next_say: u64,
}

struct World {
    now: u64,
    ends: [End; 2],
    link: LinkId,
    flight: Vec<InFlight>,
    order: u64,
    /// One-way delays.
    relay_ms: u64,
    direct_ms: u64,
    /// The direct path carries nothing FROM this end from then on.
    direct_dead: [Option<u64>; 2],
    /// Relay packets are counted while this is set, and what happens to the
    /// n-th.
    counted: Option<usize>,
    fates: Vec<(usize, Fate)>,
    /// How often each end says something, or not at all: a message and a
    /// datagram.
    say_every: Option<u64>,
    /// What the relay carried, and to whom, while it is recorded.
    record: Option<Vec<(Who, Vec<u8>)>>,
}

impl World {
    fn new(relay_ms: u64, direct_ms: u64) -> Self {
        let identity = Identity::generate(&mut OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "mvrapp",
            &["directreturn"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        let dest_hash = *dest.hash();
        let end = |name| {
            let mut node = NodeCoreBuilder::new().build(
                OsRng,
                MockClock::new(TEST_TIME_MS),
                crate::traits::NoStorage,
            );
            let mesh = add_iface(&mut node, name);
            node.set_direct_link_config(DirectLinkConfig::new(
                DirectLinkPolicy::AcceptAll,
                Some(facilitator()),
                ProbeProtocol::Rnsp,
            ));
            node.set_direct_link_retry(false);
            End {
                node,
                mesh,
                next_poll: TEST_TIME_MS,
                direct: Vec::new(),
                punching: None,
                probed: None,
                events: Vec::new(),
                said: 0,
                heard: Vec::new(),
                next_say: 0,
            }
        };
        let (mut a, mut b) = (end("A_mesh"), end("B_mesh"));
        b.node.register_destination(dest);
        let (link, _, out) = a.node.connect(dest_hash, &signing_key).expect("connect");
        let mut world = World {
            now: TEST_TIME_MS,
            ends: [a, b],
            link,
            flight: Vec::new(),
            order: 0,
            relay_ms,
            direct_ms,
            direct_dead: [None; 2],
            counted: None,
            fates: Vec::new(),
            say_every: None,
            record: None,
        };
        world.absorb(Who::A, out);
        world.run(8 * relay_ms + 2_000);
        for who in BOTH {
            assert_eq!(world.end(who).node.active_link_count(), 1, "{who:?}");
        }
        world
    }

    fn end(&self, who: Who) -> &End {
        &self.ends[who as usize]
    }

    fn end_mut(&mut self, who: Who) -> &mut End {
        &mut self.ends[who as usize]
    }

    fn is_direct(&self, who: Who) -> bool {
        self.end(who)
            .node
            .direct_link_interface(&self.link)
            .is_some()
    }

    // ─── the two paths ───────────────────────────────────────────────────

    fn put(&mut self, at: u64, to: Who, via: Via, wire: Wire) {
        self.order += 1;
        let order = self.order;
        self.flight.push(InFlight {
            at,
            order,
            to,
            via,
            wire,
        });
    }

    fn over_the_relay(&mut self, from: Who, data: Vec<u8>) {
        if let Some(record) = &mut self.record {
            record.push((from.other(), data.clone()));
        }
        let mut at = self.now + self.relay_ms;
        if let Some(n) = self.counted {
            self.counted = Some(n + 1);
            match self.fates.iter().find(|(i, _)| *i == n).map(|(_, f)| *f) {
                Some(Fate::Late) => at += LATE_MS,
                Some(Fate::Lost) => return,
                None => {}
            }
        }
        self.put(at, from.other(), Via::Relay, Wire::Packet(data));
    }

    fn over_the_direct_path(&mut self, from: Who, session: SessionId, wire: Wire) {
        if self.direct_dead[from as usize].is_some_and(|since| self.now >= since) {
            return;
        }
        self.put(
            self.now + self.direct_ms,
            from.other(),
            Via::Direct(session),
            wire,
        );
    }

    fn send(&mut self, from: Who, iface: usize, data: Vec<u8>) {
        if iface == self.end(from).mesh {
            self.over_the_relay(from, data);
        } else if let Some(d) = self.end(from).direct.iter().find(|d| d.index == iface) {
            let session = d.session;
            self.over_the_direct_path(from, session, Wire::Packet(data));
        }
    }

    fn arrive(&mut self, packet: InFlight) {
        let (now, to) = (self.now, packet.to);
        let session = match (packet.via, packet.wire.clone()) {
            (Via::Relay, Wire::Packet(data)) => {
                let end = self.end_mut(to);
                let out = end.node.handle_packet(InterfaceId(end.mesh), &data);
                self.absorb(to, out);
                return;
            }
            (Via::Relay, _) => return,
            (Via::Direct(session), _) => session,
        };
        let end = self.end_mut(to);
        if let Some(d) = end.direct.iter_mut().find(|d| d.session == session) {
            d.last_heard = now;
            let index = d.index;
            match packet.wire {
                Wire::Packet(data) => {
                    let out = end.node.handle_packet(InterfaceId(index), &data);
                    self.absorb(to, out);
                }
                Wire::Punch => self.over_the_direct_path(to, session, Wire::Ack),
                Wire::Ack => {}
            }
        } else if let Some(p) = end.punching.as_mut().filter(|p| p.session == session) {
            match packet.wire {
                Wire::Packet(data) => p.early.push(data),
                Wire::Punch => {
                    p.heard = true;
                    self.over_the_direct_path(to, session, Wire::Ack);
                }
                Wire::Ack => p.acked = true,
            }
            let p = self.end_mut(to).punching.as_mut();
            if let Some(p) = p.filter(|p| p.heard && p.acked && p.up_at.is_none()) {
                p.up_at = Some(now + MTU_PROBE_MS);
            }
        }
    }

    // ─── the driver ──────────────────────────────────────────────────────

    fn absorb(&mut self, who: Who, out: TickOutput) {
        for action in out.actions {
            match action {
                Action::SendPacket { iface, data, .. } => self.send(who, iface.0, data),
                Action::Broadcast {
                    data,
                    exclude_iface,
                    ..
                } => {
                    let end = self.end(who);
                    let all: Vec<usize> = end
                        .direct
                        .iter()
                        .map(|d| d.index)
                        .chain([end.mesh])
                        .filter(|i| exclude_iface != Some(InterfaceId(*i)))
                        .collect();
                    for iface in all {
                        self.send(who, iface, data.clone());
                    }
                }
            }
        }
        let now = self.now;
        let end = self.end_mut(who);
        for event in out.events {
            if let NodeEvent::MessageReceived { data, .. } = &event {
                end.heard
                    .push(u32::from_be_bytes(data[..4].try_into().unwrap()));
            }
            end.events.push((now, event));
        }
        for job in end.node.take_direct_link_jobs() {
            match job {
                DirectLinkJob::Probe { session, .. } => {
                    end.probed = Some((now + FACILITATOR_MS, session));
                }
                DirectLinkJob::Punch {
                    session,
                    start_delay_ms,
                    ..
                } => {
                    end.punching = Some(Punching {
                        session,
                        next_knock: now + start_delay_ms,
                        until: now + start_delay_ms + PUNCH_WINDOW_MS,
                        heard: false,
                        acked: false,
                        up_at: None,
                        early: Vec::new(),
                    });
                }
                DirectLinkJob::Release { session } => {
                    end.punching = end.punching.take().filter(|p| p.session != session);
                    end.probed = end.probed.take().filter(|(_, s)| *s != session);
                }
                DirectLinkJob::CloseInterface { interface_index } => {
                    for d in &mut end.direct {
                        if d.index == interface_index {
                            d.closes_at.get_or_insert(now + CLOSE_FLUSH_MS);
                        }
                    }
                }
            }
        }
    }

    /// The direct interface at `at` of this end's list is gone.
    fn interface_gone(&mut self, who: Who, at: usize) {
        let end = self.end_mut(who);
        let gone = end.direct.remove(at);
        let out = end.node.handle_interface_down(InterfaceId(gone.index));
        self.absorb(who, out);
    }

    fn drive(&mut self, who: Who) {
        let now = self.now;
        if let Some((_, session)) = self.end_mut(who).probed.take_if(|(at, _)| *at <= now) {
            let public = if who == Who::A {
                a_public()
            } else {
                b_public()
            };
            let out = self
                .end_mut(who)
                .node
                .direct_link_probed(&session, Some(public));
            self.absorb(who, out);
        }
        self.drive_punch(who);
        while let Some(at) = self
            .end(who)
            .direct
            .iter()
            .position(|d| d.closes_at.is_some_and(|at| at <= now))
        {
            self.interface_gone(who, at);
        }
        for at in (0..self.end(who).direct.len()).rev() {
            let d = &mut self.end_mut(who).direct[at];
            if d.next_probe > now {
                continue;
            }
            if now - d.last_heard >= SILENT_MS {
                self.interface_gone(who, at);
                continue;
            }
            d.next_probe = now + PROBE_EVERY_MS;
            let session = d.session;
            self.over_the_direct_path(who, session, Wire::Punch);
        }
        if self.end(who).next_poll <= now {
            let out = self.end_mut(who).node.handle_timeout();
            // The driver's timer: the core's next deadline, at most a second
            // away, and set only here.
            let wait = out
                .next_deadline_ms
                .map_or(1_000, |at| at.saturating_sub(now).clamp(1, 1_000));
            self.end_mut(who).next_poll = now + wait;
            self.absorb(who, out);
        }
        if let Some(every) = self.say_every.filter(|_| self.end(who).next_say <= now) {
            let link = self.link;
            let end = self.end_mut(who);
            end.next_say = now + every;
            let mut data = [0x5A; 64];
            data[..4].copy_from_slice(&end.said.to_be_bytes());
            if let Ok(out) = end.node.send_on_link(&link, &data) {
                end.said += 1;
                self.absorb(who, out);
            }
            if let Ok((_, out)) = self.end_mut(who).node.send_unordered(&link, &data) {
                self.absorb(who, out);
            }
        }
    }

    fn drive_punch(&mut self, who: Who) {
        let now = self.now;
        let end = self.end_mut(who);
        let Some(p) = end.punching.as_mut() else {
            return;
        };
        let session = p.session;
        if p.up_at.is_some_and(|at| at <= now) {
            let early = core::mem::take(&mut p.early);
            end.punching = None;
            let name = if who == Who::A {
                "A_direct"
            } else {
                "B_direct"
            };
            let index = add_direct_iface(&mut end.node, name);
            end.direct.push(DirectIface {
                index,
                session,
                last_heard: now,
                next_probe: now,
                closes_at: None,
            });
            let out = end.node.direct_link_punched(&session, Some(index));
            self.absorb(who, out);
            for data in early {
                let out = self
                    .end_mut(who)
                    .node
                    .handle_packet(InterfaceId(index), &data);
                self.absorb(who, out);
            }
        } else if p.up_at.is_none() && p.until <= now {
            end.punching = None;
            let out = end.node.direct_link_punched(&session, None);
            self.absorb(who, out);
        } else if p.next_knock <= now {
            p.next_knock = now + PUNCH_EVERY_MS;
            self.over_the_direct_path(who, session, Wire::Punch);
        }
    }

    fn next_event(&self) -> u64 {
        let ends = self.ends.iter().flat_map(|end| {
            let punch = end
                .punching
                .iter()
                .flat_map(|p| [Some(p.next_knock), Some(p.until), p.up_at]);
            let direct = end
                .direct
                .iter()
                .flat_map(|d| [Some(d.next_probe), d.closes_at]);
            [
                Some(end.next_poll),
                end.probed.map(|(at, _)| at),
                self.say_every.map(|_| end.next_say),
            ]
            .into_iter()
            .chain(punch)
            .chain(direct)
            .flatten()
        });
        self.flight
            .iter()
            .map(|p| p.at)
            .chain(ends)
            .min()
            .unwrap()
            .max(self.now)
    }

    fn set_now(&mut self, now: u64) {
        self.now = now;
        for end in &self.ends {
            end.node.transport.clock().set(now);
        }
    }

    fn run_until(&mut self, until: u64) {
        loop {
            let next = self.next_event();
            if next > until {
                self.set_now(until);
                return;
            }
            self.set_now(next);
            while let Some(i) = (0..self.flight.len())
                .filter(|i| self.flight[*i].at <= next)
                .min_by_key(|i| (self.flight[*i].at, self.flight[*i].order))
            {
                let packet = self.flight.remove(i);
                self.arrive(packet);
            }
            for who in BOTH {
                self.drive(who);
            }
        }
    }

    fn run(&mut self, ms: u64) {
        self.run_until(self.now + ms);
    }

    /// The host of `who` calls into its node.
    fn act(&mut self, who: Who, call: impl FnOnce(&mut Node, &LinkId) -> TickOutput) {
        let link = self.link;
        let out = call(&mut self.end_mut(who).node, &link);
        self.absorb(who, out);
    }

    /// `data` reaches `to` over the relay now.
    fn hand_over(&mut self, to: Who, data: Vec<u8>) {
        self.put(self.now, to, Via::Relay, Wire::Packet(data));
        self.run(0);
    }

    // ─── what a run is made of ───────────────────────────────────────────

    /// A proposes, and both ends come onto the direct path. When the later
    /// one did.
    fn upgrade(&mut self) -> Option<u64> {
        let link = self.link;
        let out = self.end_mut(Who::A).node.propose_direct_link(&link).ok()?;
        self.absorb(Who::A, out);
        let give_up = self.now + 40_000;
        while self.now < give_up {
            self.run(50);
            if self.is_direct(Who::A) && self.is_direct(Who::B) {
                return Some(self.now);
            }
        }
        None
    }

    fn lost(&self, who: Who) -> Vec<u64> {
        self.end(who)
            .events
            .iter()
            .filter(|(_, e)| matches!(e, NodeEvent::DirectLinkLost { .. }))
            .map(|(at, _)| *at)
            .collect()
    }

    fn closed(&self) -> Option<String> {
        BOTH.iter().find_map(|who| {
            self.end(*who).events.iter().find_map(|(at, e)| match e {
                NodeEvent::LinkClosed { reason, .. } => {
                    Some(format!("{who:?} closed the link: {reason:?} at {at}"))
                }
                _ => None,
            })
        })
    }
}

/// leviculum#131, as it was seen: a relay packet from before the move that
/// arrives after the grace, on a link whose direct path is fine.
#[test]
fn a_late_relay_packet_does_not_end_a_good_direct_path() {
    let mut world = World::new(75, 20);
    // B's last message before the move is held up on the relay.
    world.record = Some(Vec::new());
    let link = world.link;
    let out = world.end_mut(Who::B).node.send_on_link(&link, &[0; 64]);
    let late = match out.unwrap().actions.as_slice() {
        [Action::SendPacket { data, .. }] => data.clone(),
        other => panic!("one packet, got {other:?}"),
    };
    let moved = world.upgrade().expect("both ends on the direct path");
    world.run_until(moved + 10_100);
    assert!(world.is_direct(Who::A) && world.is_direct(Who::B));

    world.hand_over(Who::A, late);
    world.run(5_000);
    assert!(
        world.is_direct(Who::A) && world.is_direct(Who::B),
        "a late packet is no return: A lost at {:?}, B at {:?}",
        world.lost(Who::A),
        world.lost(Who::B),
    );
    assert_eq!(world.closed(), None);
}

/// The kind of a link packet: what it carries, or what it proves.
fn kind(data: &[u8]) -> String {
    let packet = crate::packet::Packet::unpack(data).unwrap();
    format!("{:?}/{:?}", packet.flags.packet_type, packet.context)
}

/// leviculum#131: every kind of packet a link sends, from both ends, none of
/// which says that its sender went back when it arrives long after the move.
#[test]
fn no_kind_of_packet_from_before_the_move_ends_a_good_path() {
    use crate::node::request::RequestPolicy;
    use crate::resource::ResourceStrategy;

    let mut world = World::new(75, 20);
    let served = world
        .end(Who::B)
        .node
        .link(&world.link)
        .map(|l| *l.destination_hash())
        .unwrap();
    let me = Identity::generate(&mut OsRng);
    world
        .end_mut(Who::B)
        .node
        .register_request_handler(served, "/time", RequestPolicy::AllowAll);
    world.record = Some(Vec::new());
    world.act(Who::A, |a, link| a.identify_link(link, &me).unwrap());
    for who in BOTH {
        world.act(who, |node, link| {
            node.set_resource_strategy(link, ResourceStrategy::AcceptAll)
                .unwrap();
            node.send_on_link(link, &[0; 64]).unwrap()
        });
        world.act(who, |node, link| {
            node.send_unordered(link, b"a datagram").unwrap().1
        });
        world.act(who, |node, link| {
            node.send_packet_on_link(link, b"plain data").unwrap().1
        });
        world.act(who, |node, link| {
            node.send_resource(link, &[7; 3_000], None, false)
                .unwrap()
                .1
        });
    }
    world.act(Who::A, |a, link| {
        a.send_request(link, "/time", None, None).unwrap().1
    });
    world.run(500);
    let asked = world.end(Who::B).events.iter().find_map(|(_, e)| match e {
        NodeEvent::RequestReceived { request_id, .. } => Some(*request_id),
        _ => None,
    });
    let asked = asked.expect("the request arrived");
    world.act(Who::B, |b, link| {
        b.send_response(link, &asked, &[0xC0]).unwrap()
    });
    world.run(1_000);
    let moved = world.upgrade().expect("both ends on the direct path");
    let mut sent = world.record.take().unwrap();
    for who in BOTH {
        let link = &world.end(who).node.links[&world.link];
        sent.push((who.other(), link.build_keepalive_packet().unwrap()));
    }
    let kinds = |to: Who| -> BTreeSet<String> {
        let to = sent.iter().filter(|(t, _)| *t == to);
        to.map(|(_, data)| kind(data)).collect()
    };
    let both = [
        "Data/Channel",
        "Data/Datagram",
        "Data/Keepalive",
        "Data/None",
        "Data/Resource",
        "Data/ResourceAdv",
        "Data/ResourceReq",
        "Proof/None",
        "Proof/ResourcePrf",
    ];
    for (to, more) in [
        (Who::A, &["Data/Response"][..]),
        (Who::B, &["Data/Request", "Data/LinkIdentify"][..]),
    ] {
        let kinds = kinds(to);
        for kind in both.iter().chain(more) {
            assert!(kinds.contains(*kind), "{kind} to {to:?} among {kinds:?}");
        }
    }

    world.run_until(moved + 10_100);
    for (to, data) in sent {
        let kind = kind(&data);
        world.hand_over(to, data);
        assert!(world.is_direct(to), "a {kind} brought {to:?} back");
    }
    world.run(5_000);
    assert!(world.is_direct(Who::A) && world.is_direct(Who::B));
    assert_eq!(world.closed(), None);
}

// ─── the exploration ─────────────────────────────────────────────────────

/// What happens to a link on its direct path.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
enum Scene {
    /// Nothing: the path is good.
    Stays,
    /// This end's host takes the link back to the relay.
    Retires(Who),
    /// What this end sends no longer arrives over the direct path.
    Mute(Who),
    /// Nor what the other sends.
    Dead,
}

#[derive(Clone, Copy, Debug)]
struct Case {
    scene: Scene,
    /// How long after the move it happens.
    after_ms: u64,
    /// One-way delays.
    relay_ms: u64,
    direct_ms: u64,
    /// How often each end says something, from the proposal on.
    every_ms: u64,
    /// And until how long after the scene.
    talk_ms: u64,
    /// These ends still go by the rule from before leviculum#131.
    old_rule: [bool; 2],
}

/// What a run did wrong, how long after the scene each end left its direct
/// path, and the relay packets there were to choose a fate for: the first one
/// after the scene, and how many in all.
struct Ran {
    wrong: Vec<String>,
    left: [Option<u64>; 2],
    scene_at: usize,
    packets: usize,
}

/// One run of `case`, the relay packets (counted from the proposal) meeting
/// `fates`.
fn run(case: Case, fates: &[(usize, Fate)]) -> Ran {
    let mut world = World::new(case.relay_ms, case.direct_ms);
    for who in BOTH {
        world.end_mut(who).node.direct_links.legacy_return = case.old_rule[who as usize];
    }
    world.fates = fates.to_vec();
    world.counted = Some(0);
    world.say_every = Some(case.every_ms);
    let mut ran = Ran {
        wrong: Vec::new(),
        left: [None; 2],
        scene_at: usize::MAX,
        packets: 0,
    };
    let Some(moved) = world.upgrade() else {
        // A signal held up too long ended the attempt: nothing to go back
        // from.
        ran.packets = world.counted.unwrap();
        return ran;
    };
    world.run_until(moved + case.after_ms);
    ran.scene_at = world.counted.unwrap();
    let scene = world.now;
    match case.scene {
        Scene::Stays => {}
        // Refused where the other end went back a moment ago.
        Scene::Retires(who) => world.act(who, |node, link| {
            node.retire_direct_link(link)
                .unwrap_or_else(|_| TickOutput::empty())
        }),
        Scene::Mute(who) => world.direct_dead[who as usize] = Some(scene),
        Scene::Dead => world.direct_dead = [Some(scene); 2],
    }
    world.run(case.talk_ms);
    world.say_every = None;
    // Until every late packet has arrived and every silent path is noticed.
    let settled = 2 * DETECT_MS + LATE_MS + 2 * case.relay_ms;
    world.run(settled - case.talk_ms);
    ran.packets = world.counted.unwrap();

    ran.left = BOTH.map(|who| {
        let first = world.lost(who).first().copied();
        first.map(|at| at.saturating_sub(scene))
    });
    // One end sees it at once or by the silence, and the other by the word of
    // that one, or by the silence since then where the word is lost.
    let bound = 2 * DETECT_MS + CLOSE_FLUSH_MS + case.direct_ms;
    for (who, left) in BOTH.into_iter().zip(ran.left) {
        match left {
            Some(ms) if case.scene == Scene::Stays => ran
                .wrong
                .push(format!("{who:?} gave a good path up after {ms} ms")),
            None if case.scene == Scene::Stays => {}
            Some(ms) if ms <= bound => {}
            Some(ms) => ran.wrong.push(format!("{who:?} noticed after {ms} ms")),
            None if world.closed().is_some() => {}
            None => ran.wrong.push(format!("{who:?} never noticed")),
        }
    }
    if let [Some(a), Some(b)] = ran.left {
        // The word is on its way within a second (the driver's next call) and
        // then takes the relay's delay, unless something befell it.
        let undisturbed = fates.iter().all(|(n, _)| *n < ran.scene_at);
        let bound = if undisturbed {
            1_000 + case.relay_ms
        } else {
            DETECT_MS + CLOSE_FLUSH_MS + case.direct_ms
        };
        if a.abs_diff(b) > bound {
            ran.wrong
                .push(format!("{} ms on different paths", a.abs_diff(b)));
        }
    }
    ran
}

/// Every choice of a fate for up to `most` of the relay packets `among`.
fn choices(among: core::ops::Range<usize>, most: usize) -> Vec<Vec<(usize, Fate)>> {
    let mut all = std::vec![Vec::new()];
    let mut from = 0;
    for _ in 0..most {
        let shorter = all.len();
        for i in from..shorter {
            let after = all[i].last().map_or(among.start, |(n, _)| n + 1);
            for n in after..among.end {
                for fate in [Fate::Late, Fate::Lost] {
                    let mut more = all[i].clone();
                    more.push((n, fate));
                    all.push(more);
                }
            }
        }
        from = shorter;
    }
    all
}

/// Run `case` with every one of `choices`: what went wrong in which run, and
/// how many ran.
fn explore(case: Case, choices: Vec<Vec<(usize, Fate)>>) -> (Vec<String>, usize) {
    let runs = choices.len();
    let wrong = choices
        .iter()
        .map(|fates| (fates, run(case, fates).wrong))
        .filter(|(_, wrong)| !wrong.is_empty())
        .map(|(fates, wrong)| format!("{case:?} {fates:?}: {wrong:?}"))
        .collect();
    (wrong, runs)
}

/// [`explore`], and nothing may go wrong.
fn holds(case: Case, choices: Vec<Vec<(usize, Fate)>>) {
    let (wrong, runs) = explore(case, choices);
    assert!(
        wrong.is_empty(),
        "{} of {runs} runs: {wrong:#?}",
        wrong.len()
    );
}

const STAYS: Case = Case {
    scene: Scene::Stays,
    after_ms: 0,
    relay_ms: 75,
    direct_ms: 20,
    every_ms: 600,
    talk_ms: 1_000,
    old_rule: [false; 2],
};

/// A fast direct path beside a fast relay, beside a slow one, and one slower
/// than the relay.
const DELAYS: [(u64, u64); 3] = [(75, 20), (600, 20), (75, 600)];

/// The rule before leviculum#131 breaks what the next test holds the new one
/// to: one relay packet that is late is enough. So the exploration sees it.
#[test]
fn the_old_rule_gives_a_good_path_up() {
    let case = Case {
        old_rule: [true; 2],
        ..STAYS
    };
    let packets = run(case, &[]).packets;
    let (wrong, runs) = explore(case, choices(0..packets, 1));
    assert!(wrong.len() >= 3, "{} of {runs} runs", wrong.len());
    assert!(wrong.iter().all(|w| w.contains("gave a good path up")));
}

/// leviculum#131: whatever one relay packet does, and whatever any two of
/// those around the move do, neither end leaves a good path.
#[test]
fn a_good_path_is_kept_whatever_is_late_or_lost() {
    for (relay_ms, direct_ms) in DELAYS {
        let case = Case {
            relay_ms,
            direct_ms,
            ..STAYS
        };
        let packets = run(case, &[]).packets;
        assert!(packets > 20, "there is traffic to be late: {packets}");
        holds(case, choices(0..packets, 1));
        if (relay_ms, direct_ms) == DELAYS[0] {
            holds(case, choices(packets - 14..packets, 2));
        }
    }
}

/// leviculum#131: an end that goes back is followed, whatever its word and
/// what it sends beside it meet on the relay: at once when the word gets
/// through, within the silence bound when it does not.
#[test]
fn a_return_is_noticed_whatever_is_late_or_lost() {
    for scene in [
        Scene::Retires(Who::A),
        Scene::Retires(Who::B),
        Scene::Mute(Who::A),
        Scene::Mute(Who::B),
        Scene::Dead,
    ] {
        let retires = matches!(scene, Scene::Retires(_));
        for (relay_ms, direct_ms) in DELAYS {
            let case = Case {
                scene,
                after_ms: if retires { 0 } else { 12_500 },
                relay_ms,
                direct_ms,
                // A link with nothing under way: the silence alone.
                talk_ms: if retires { 3_000 } else { 0 },
                ..STAYS
            };
            let ran = run(case, &[]);
            assert!(ran.wrong.is_empty(), "{case:?}: {:?}", ran.wrong);
            assert!(ran.left.iter().all(Option::is_some), "{case:?}");
            let after = ran.scene_at..ran.scene_at + 10;
            let two = retires && (relay_ms, direct_ms) == DELAYS[0];
            holds(case, choices(after, if two { 2 } else { 1 }));
        }
    }
}

/// An end that still goes by the old rule takes the new one along when it
/// gives a good path up, and is taken along when the new one goes back.
#[test]
fn an_end_from_before_and_a_new_one_stay_together() {
    for old_rule in [[true, false], [false, true]] {
        let case = Case { old_rule, ..STAYS };
        let packets = run(case, &[]).packets;
        let mut gave_up = 0;
        for fates in choices(0..packets, 1) {
            let left = run(case, &fates).left;
            match left {
                [Some(a), Some(b)] => {
                    gave_up += 1;
                    assert!(
                        a.abs_diff(b) <= 1_000 + case.relay_ms,
                        "{fates:?}: {left:?}"
                    );
                    let old_first = if old_rule[0] { a < b } else { b < a };
                    assert!(old_first, "{fates:?}: {left:?}");
                }
                left => assert_eq!(left, [None; 2], "{fates:?}"),
            }
        }
        assert!(gave_up > 0, "the old end was tried");
        for who in BOTH {
            let case = Case {
                scene: Scene::Retires(who),
                after_ms: 1_000,
                ..case
            };
            let after = run(case, &[]).scene_at;
            holds(case, choices(after..after + 10, 1));
        }
    }
}

/// leviculum#131: an end whose window is full of what it sent into the dead
/// path still says at once that it went back, and the peer, which misses all
/// of that and so cannot take the word in its turn, heeds it at once.
#[test]
fn a_full_window_and_what_it_lost_do_not_hold_the_word_up() {
    use crate::node::send::SendError;

    let mut world = World::new(75, 20);
    world.upgrade().expect("both ends on the direct path");
    world.run(1_000);
    world.direct_dead = [Some(world.now); 2];
    let mut out = 0;
    loop {
        let link = world.link;
        match world.end_mut(Who::A).node.send_on_link(&link, &[0; 64]) {
            Ok(tick) => {
                out += 1;
                world.absorb(Who::A, tick);
            }
            Err(SendError::PacingDelay { .. }) => world.run(2),
            Err(e) => {
                assert!(matches!(e, SendError::Busy), "{e:?}");
                break;
            }
        }
    }
    assert!(out >= 2, "{out} messages on their way into the dead path");
    world.act(Who::A, |a, link| a.retire_direct_link(link).unwrap());
    assert!(!world.is_direct(Who::A) && world.is_direct(Who::B));
    world.run(world.relay_ms);
    assert!(!world.is_direct(Who::B), "one relay trip later");
}
