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

use super::mvr_direct_link::{
    a_public, add_direct_iface_at, add_iface, b_public, facilitator, Node,
};
use crate::destination::{Destination, DestinationHash, DestinationType, Direction};
use crate::direct_link::wire::SessionId;
use crate::direct_link::ProbeProtocol;
use crate::identity::Identity;
use crate::link::LinkId;
use crate::memory_storage::MemoryStorage;
use crate::node::{
    DirectLinkConfig, DirectLinkJob, DirectLinkPolicy, NodeCore, NodeCoreBuilder, NodeEvent,
};
use crate::storage_types::LinkEntry;
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::{NoStorage, Storage};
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
/// A late one on the direct path: what was sent next has long overtaken it.
const OVERTAKEN_MS: u64 = 100;
/// The driver announces over a new direct interface, and again so long after.
const REANNOUNCE_AFTER_MS: [u64; 2] = [1_000, 4_000];

#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub(super) enum Who {
    A = 0,
    B = 1,
}

impl Who {
    pub(super) fn other(self) -> Who {
        match self {
            Who::A => Who::B,
            Who::B => Who::A,
        }
    }
}

pub(super) const BOTH: [Who; 2] = [Who::A, Who::B];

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
pub(super) enum Fate {
    Late,
    Lost,
}

/// A direct interface as the driver runs it.
pub(super) struct DirectIface {
    pub(super) index: usize,
    pub(super) session: SessionId,
    last_heard: u64,
    next_probe: u64,
    /// Announced over again then.
    announces: Vec<u64>,
    /// The node asked to close it.
    pub(super) closes_at: Option<u64>,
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

pub(super) struct End<S: Storage = NoStorage> {
    pub(super) node: Node<S>,
    pub(super) mesh: usize,
    next_poll: u64,
    pub(super) direct: Vec<DirectIface>,
    punching: Option<Punching>,
    /// What the path from here carries, and what the MTU probe finds of it.
    pub(super) carries: usize,
    pub(super) finds: Option<u32>,
    /// How long after the interface is up the path shows that it carries more,
    /// and how much; and for which interface and until when that is due.
    pub(super) shows: Option<(u64, u32)>,
    showing: Option<(u64, usize, u32)>,
    /// A facilitator probe's answer, due then.
    probed: Option<(u64, SessionId)>,
    pub(super) events: Vec<(u64, NodeEvent)>,
    /// The host's next call is a proposal; and what became of its last.
    proposes: bool,
    refused: Option<String>,
    /// Application messages said and heard.
    said: u32,
    heard: Vec<u32>,
    next_say: u64,
}

/// The transport node the relayed link runs over, where a test needs what it
/// does itself: it forwards by its link table, and forgets an idle link.
struct Relay {
    node: NodeCore<OsRng, MockClock, MemoryStorage>,
    /// Its interface to each end.
    to: [usize; 2],
    next_poll: u64,
}

pub(super) struct World<S: Storage = NoStorage> {
    pub(super) now: u64,
    ends: [End<S>; 2],
    relay: Option<Relay>,
    pub(super) link: LinkId,
    flight: Vec<InFlight>,
    order: u64,
    /// One-way delays.
    relay_ms: u64,
    direct_ms: u64,
    /// The relay's line carries this much each way, and until when it is busy.
    relay_bits_per_s: Option<u64>,
    relay_busy: [u64; 2],
    /// The direct path of this session carries nothing from this end.
    direct_dead: [Option<SessionId>; 2],
    /// Relay packets are counted while this is set, and what happens to the
    /// n-th.
    pub(super) counted: Option<usize>,
    pub(super) fates: Vec<(usize, Fate)>,
    /// The same for the packets on the direct path.
    pub(super) counted_direct: Option<usize>,
    pub(super) direct_fates: Vec<(usize, Fate)>,
    /// How often each end says something, or not at all: a message and a
    /// datagram.
    pub(super) say_every: Option<u64>,
    /// Packets a direct path was given that it does not carry.
    pub(super) oversize: Vec<(Who, usize)>,
    /// What the relay carried, and to whom, while it is recorded.
    record: Option<Vec<(Who, Vec<u8>)>>,
    /// This end is from before leviculum#122: on the direct path it gives the
    /// relay nothing.
    no_refresh: Option<Who>,
    /// This end proposes again the moment it is back on the relay.
    again: Option<Who>,
}

/// When the driver calls again: at the core's next deadline, at most a second
/// away, and set only when it calls.
fn poll_after(out: &TickOutput, now: u64) -> u64 {
    out.next_deadline_ms
        .map_or(1_000, |at| at.saturating_sub(now).clamp(1, 1_000))
}

/// What `action` puts on `iface`.
fn bytes_for(action: &Action, iface: usize) -> Option<&Vec<u8>> {
    match action {
        Action::SendPacket {
            iface: to, data, ..
        } => (to.0 == iface).then_some(data),
        Action::Broadcast {
            data,
            exclude_iface,
            exclude_ifaces,
            ..
        } => {
            let kept_out = exclude_ifaces.iter().chain(exclude_iface);
            let mut kept_out = kept_out.map(|i| i.0);
            (!kept_out.any(|i| i == iface)).then_some(data)
        }
    }
}

/// A destination at an end that takes links, and the key to dial it with.
fn takes_links<S: Storage>(node: &mut Node<S>) -> (DestinationHash, [u8; 32]) {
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
    let hash = *dest.hash();
    node.register_destination(dest);
    (hash, signing_key)
}

impl World {
    pub(super) fn new(relay_ms: u64, direct_ms: u64) -> Self {
        let mut world = Self::of(relay_ms, direct_ms, || NoStorage);
        let (dest_hash, signing_key) = takes_links(&mut world.end_mut(Who::B).node);
        let a = &mut world.end_mut(Who::A).node;
        let (link, _, out) = a.connect(dest_hash, &signing_key).expect("connect");
        world.link = link;
        world.absorb(Who::A, out);
        world.run(8 * relay_ms + 2_000);
        for who in BOTH {
            assert_eq!(world.end(who).node.active_link_count(), 1, "{who:?}");
        }
        world
    }

    /// [`Self::new`], with a real transport node between the two ends that
    /// has the link in its table.
    fn with_relay(relay_ms: u64, direct_ms: u64) -> Self {
        let mut world = Self::new(relay_ms, direct_ms);
        let mut relay = Relay::new(world.now);
        relay.node.transport.storage_mut().set_link_entry(
            *world.link.as_bytes(),
            LinkEntry {
                timestamp_ms: world.now,
                next_hop_interface_index: relay.to[Who::B as usize],
                remaining_hops: 1,
                received_interface_index: relay.to[Who::A as usize],
                hops: 1,
                validated: true,
                proof_timeout_ms: world.now,
                destination_hash: [0; 16],
                peer_signing_key: None,
                received_peer: None,
                next_hop_peer: None,
            },
        );
        world.relay = Some(relay);
        world
    }
}

impl World<MemoryStorage> {
    /// Two ends that dial each other: each has a destination, and has heard
    /// the other's announce through a real transport node. No link yet. Also
    /// what to dial each end with.
    pub(super) fn of_two_that_dial(
        relay_ms: u64,
        direct_ms: u64,
    ) -> (Self, [(DestinationHash, [u8; 32]); 2]) {
        let mut world = Self::of(relay_ms, direct_ms, MemoryStorage::with_defaults);
        for end in &mut world.ends {
            // As the driver sets it.
            end.node.set_relay_route_bounds(4, 1_024);
        }
        world.relay = Some(Relay::new(world.now));
        let dests = BOTH.map(|who| takes_links(&mut world.end_mut(who).node));
        for who in BOTH {
            world.act(who, |node, _| {
                node.announce_destination(&dests[who as usize].0, None)
                    .unwrap()
            });
        }
        // The relay passes an announce on after a pause of its own.
        world.run(relay_ms + 5_000);
        for who in BOTH {
            let peer = dests[who.other() as usize].0;
            assert!(world.end(who).node.has_path(&peer), "{who:?}");
        }
        (world, dests)
    }
}

impl Relay {
    fn new(now: u64) -> Self {
        let mut node = NodeCoreBuilder::new().enable_transport(true).build(
            OsRng,
            MockClock::new(now),
            MemoryStorage::with_defaults(),
        );
        let to = ["R_to_A", "R_to_B"].map(|name| {
            let iface = MockInterface::new(name, 0);
            node.transport
                .register_interface(std::boxed::Box::new(iface))
        });
        Relay {
            node,
            to,
            next_poll: now,
        }
    }
}

impl<S: Storage> World<S> {
    /// Two ends that know nothing of each other yet, on a relay that is a line.
    fn of(relay_ms: u64, direct_ms: u64, storage: impl Fn() -> S) -> Self {
        let ends = ["A_mesh", "B_mesh"].map(|name| {
            let mut node =
                NodeCoreBuilder::new().build(OsRng, MockClock::new(TEST_TIME_MS), storage());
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
                carries: usize::MAX,
                finds: Some(crate::direct_link::DIRECT_LINK_MTU),
                shows: None,
                showing: None,
                probed: None,
                events: Vec::new(),
                proposes: false,
                refused: None,
                said: 0,
                heard: Vec::new(),
                next_say: 0,
            }
        });
        World {
            now: TEST_TIME_MS,
            ends,
            relay: None,
            link: LinkId::new([0; 16]),
            flight: Vec::new(),
            order: 0,
            relay_ms,
            direct_ms,
            relay_bits_per_s: None,
            relay_busy: [0; 2],
            direct_dead: [None; 2],
            counted: None,
            fates: Vec::new(),
            counted_direct: None,
            direct_fates: Vec::new(),
            say_every: None,
            oversize: Vec::new(),
            record: None,
            no_refresh: None,
            again: None,
        }
    }

    pub(super) fn end(&self, who: Who) -> &End<S> {
        &self.ends[who as usize]
    }

    pub(super) fn end_mut(&mut self, who: Who) -> &mut End<S> {
        &mut self.ends[who as usize]
    }

    pub(super) fn is_direct(&self, who: Who) -> bool {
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

    /// The direct path the link is on carries nothing from `from` any more.
    fn kill_direct(&mut self, from: &[Who]) {
        for who in from {
            let session = self.end(*who).direct.first().map(|d| d.session);
            self.direct_dead[*who as usize] = session;
        }
    }

    fn over_the_relay(&mut self, from: Who, data: Vec<u8>) {
        if self.no_refresh == Some(from) && self.is_direct(from) {
            return;
        }
        let Some(relay) = &mut self.relay else {
            self.relay_to(from.other(), data);
            return;
        };
        let iface = InterfaceId(relay.to[from as usize]);
        let out = relay.node.handle_packet(iface, &data);
        self.relay_sends(out);
    }

    /// What the relay's node sends goes to each end it is for.
    fn relay_sends(&mut self, out: TickOutput) {
        let Some(to) = self.relay.as_ref().map(|r| r.to) else {
            return;
        };
        for action in &out.actions {
            for who in BOTH {
                if let Some(data) = bytes_for(action, to[who as usize]) {
                    self.relay_to(who, data.clone());
                }
            }
        }
    }

    fn relay_to(&mut self, to: Who, data: Vec<u8>) {
        if let Some(record) = &mut self.record {
            record.push((to, data.clone()));
        }
        let mut at = self.now + self.relay_ms;
        if let Some(rate) = self.relay_bits_per_s {
            let busy = &mut self.relay_busy[to.other() as usize];
            *busy = self.now.max(*busy) + data.len() as u64 * 8 * 1_000 / rate;
            at = *busy + self.relay_ms;
        }
        if let Some(n) = self.counted {
            self.counted = Some(n + 1);
            match self.fates.iter().find(|(i, _)| *i == n).map(|(_, f)| *f) {
                Some(Fate::Late) => at += LATE_MS,
                Some(Fate::Lost) => return,
                None => {}
            }
        }
        self.put(at, to, Via::Relay, Wire::Packet(data));
    }

    fn over_the_direct_path(&mut self, from: Who, session: SessionId, wire: Wire) {
        if self.direct_dead[from as usize] == Some(session) {
            return;
        }
        if let Wire::Packet(data) = &wire {
            if data.len() > self.end(from).carries {
                self.oversize.push((from, data.len()));
                return;
            }
        }
        let mut at = self.now + self.direct_ms;
        if let (Wire::Packet(_), Some(n)) = (&wire, self.counted_direct) {
            self.counted_direct = Some(n + 1);
            let fate = self.direct_fates.iter().find(|(i, _)| *i == n);
            match fate.map(|(_, f)| *f) {
                Some(Fate::Late) => at += OVERTAKEN_MS + 2 * self.direct_ms,
                Some(Fate::Lost) => return,
                None => {}
            }
        }
        self.put(at, from.other(), Via::Direct(session), wire);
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
        for action in &out.actions {
            let end = self.end(who);
            let direct = end.direct.iter().map(|d| d.index);
            for iface in direct.chain([end.mesh]).collect::<Vec<usize>>() {
                if let Some(data) = bytes_for(action, iface) {
                    self.send(who, iface, data.clone());
                }
            }
        }
        let now = self.now;
        let end = &mut self.ends[who as usize];
        for event in out.events {
            match &event {
                NodeEvent::MessageReceived { data, .. } => end
                    .heard
                    .push(u32::from_be_bytes(data[..4].try_into().unwrap())),
                NodeEvent::DirectLinkLost { .. } if self.again == Some(who) => {
                    end.proposes = true;
                }
                _ => {}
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

    /// This end's direct interface goes down, whatever it is there for.
    pub(super) fn lose_direct(&mut self, who: Who) {
        if !self.end(who).direct.is_empty() {
            self.interface_gone(who, 0);
        }
    }

    /// The direct interface at `at` of this end's list is gone.
    fn interface_gone(&mut self, who: Who, at: usize) {
        let now = self.now;
        let end = self.end_mut(who);
        let gone = end.direct.remove(at);
        let out = end.node.handle_interface_down(InterfaceId(gone.index));
        end.next_poll = now;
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
        if let Some((_, index, mtu)) = self.end_mut(who).showing.take_if(|(at, ..)| *at <= now) {
            let out = self.end_mut(who).node.direct_link_path_carries(index, mtu);
            self.absorb(who, out);
        }
        while let Some(at) = self
            .end(who)
            .direct
            .iter()
            .position(|d| d.closes_at.is_some_and(|at| at <= now))
        {
            self.interface_gone(who, at);
        }
        for at in (0..self.end(who).direct.len()).rev() {
            let end = self.end_mut(who);
            let d = &mut end.direct[at];
            let due = d.announces.iter().any(|at| *at <= now);
            d.announces.retain(|at| *at > now);
            if due && d.closes_at.is_none() {
                let out = end.node.handle_interface_up(d.index);
                self.absorb(who, out);
            }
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
        if core::mem::take(&mut self.end_mut(who).proposes) {
            self.propose(who);
        }
        if self.end(who).next_poll <= now {
            let out = self.end_mut(who).node.handle_timeout();
            self.end_mut(who).next_poll = now + poll_after(&out, now);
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
            let index = add_direct_iface_at(&mut end.node, name, end.finds);
            end.showing = end.shows.map(|(after, mtu)| (now + after, index, mtu));
            end.direct.push(DirectIface {
                index,
                session,
                last_heard: now,
                next_probe: now,
                announces: REANNOUNCE_AFTER_MS.map(|after| now + after).to_vec(),
                closes_at: None,
            });
            let out = end.node.handle_interface_up(index);
            self.absorb(who, out);
            let out = self
                .end_mut(who)
                .node
                .direct_link_punched(&session, Some(index));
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
            let direct = end.direct.iter().flat_map(|d| {
                [
                    Some(d.next_probe),
                    d.closes_at,
                    d.announces.first().copied(),
                ]
            });
            [
                Some(end.next_poll),
                end.probed.map(|(at, _)| at),
                end.showing.map(|(at, ..)| at),
                self.say_every.map(|_| end.next_say),
            ]
            .into_iter()
            .chain(punch)
            .chain(direct)
            .flatten()
        });
        let relay = self.relay.iter().map(|r| r.next_poll);
        self.flight
            .iter()
            .map(|p| p.at)
            .chain(ends)
            .chain(relay)
            .min()
            .unwrap()
            .max(self.now)
    }

    fn set_now(&mut self, now: u64) {
        self.now = now;
        for end in &self.ends {
            end.node.transport.clock().set(now);
        }
        if let Some(relay) = &mut self.relay {
            relay.node.transport.clock().set(now);
        }
    }

    fn drive_relay(&mut self) {
        let now = self.now;
        let Some(relay) = self.relay.as_mut().filter(|r| r.next_poll <= now) else {
            return;
        };
        let out = relay.node.handle_timeout();
        relay.next_poll = now + poll_after(&out, now);
        self.relay_sends(out);
    }

    pub(super) fn run_until(&mut self, until: u64) {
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
            self.drive_relay();
        }
    }

    pub(super) fn run(&mut self, ms: u64) {
        self.run_until(self.now + ms);
    }

    /// The host of `who` calls into its node.
    pub(super) fn act(&mut self, who: Who, call: impl FnOnce(&mut Node<S>, &LinkId) -> TickOutput) {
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

    /// The host of `who` proposes a direct path.
    pub(super) fn propose(&mut self, who: Who) {
        let link = self.link;
        match self.end_mut(who).node.propose_direct_link(&link) {
            Ok(out) => {
                self.end_mut(who).refused = None;
                self.absorb(who, out);
            }
            Err(e) => self.end_mut(who).refused = Some(format!("{e:?}")),
        }
    }

    /// `who` proposes, and both ends come onto the direct path. When the
    /// later one did.
    fn upgrade_by(&mut self, who: Who) -> Option<u64> {
        self.propose(who);
        let give_up = self.now + 40_000;
        while self.now < give_up {
            self.run(50);
            if self.is_direct(Who::A) && self.is_direct(Who::B) {
                return Some(self.now);
            }
        }
        None
    }

    pub(super) fn upgrade(&mut self) -> Option<u64> {
        self.upgrade_by(Who::A)
    }

    /// What is wrong with the link as a carrier of messages: closed, or not
    /// everything said was heard, once and in order.
    pub(super) fn not_carried(&self) -> Vec<String> {
        let mut wrong: Vec<String> = self.closed().into_iter().collect();
        for who in BOTH {
            let (heard, said) = (&self.end(who).heard, self.end(who.other()).said);
            if !heard.iter().copied().eq(0..said) {
                wrong.push(format!("{who:?} heard {} of {said} messages", heard.len()));
            }
        }
        wrong
    }

    fn lost(&self, who: Who) -> Vec<u64> {
        self.end(who)
            .events
            .iter()
            .filter(|(_, e)| matches!(e, NodeEvent::DirectLinkLost { .. }))
            .map(|(at, _)| *at)
            .collect()
    }

    pub(super) fn closed(&self) -> Option<String> {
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
    /// This end proposes again the moment it is back on the relay.
    again: Option<Who>,
    /// These ends still go by the rule from before leviculum#131.
    old_rule: [bool; 2],
}

/// What a run did wrong, how long after the scene each end left its direct
/// path, whether the proposal made at once then came through, and the relay
/// packets there were to choose a fate for: the first one after the scene,
/// and how many in all.
struct Ran {
    wrong: Vec<String>,
    left: [Option<u64>; 2],
    again: bool,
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
        again: false,
        scene_at: usize::MAX,
        packets: 0,
    };
    let Some(moved) = world.upgrade() else {
        // A signal held up too long ended the attempt: nothing to go back
        // from.
        ran.packets = world.counted.unwrap();
        return ran;
    };
    world.again = case.again;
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
        Scene::Mute(who) => world.kill_direct(&[who]),
        Scene::Dead => world.kill_direct(&BOTH),
    }
    world.run(case.talk_ms);
    world.say_every = None;
    // Until every late packet has arrived and every silent path is noticed.
    let settled = 2 * DETECT_MS + LATE_MS + 2 * case.relay_ms;
    world.run_until(world.now.max(scene + settled));
    ran.packets = world.counted.unwrap();
    ran.wrong = world.not_carried();
    ran.again = world.is_direct(Who::A) && world.is_direct(Who::B);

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
    if case.scene != Scene::Stays {
        ran.wrong.extend(next_upgrade(&mut world));
    }
    ran
}

/// A link back on the relay, however it got there, takes the next upgrade and
/// carries messages through it.
fn next_upgrade(world: &mut World) -> Vec<String> {
    // The one made at once came through: then it is given back first.
    if world.is_direct(Who::A) && world.is_direct(Who::B) {
        world.again = None;
        world.act(Who::A, |a, link| a.retire_direct_link(link).unwrap());
        world.run(5_000);
    }
    world.run(crate::node::PROPOSAL_COOLDOWN_MS);
    world.say_every = Some(600);
    let mut wrong = Vec::new();
    if world.upgrade().is_none() {
        let refused = world.end(Who::A).refused.clone();
        wrong.push(format!("the next upgrade failed: {refused:?}"));
    }
    world.run(2_000);
    world.say_every = None;
    world.run(5_000);
    wrong.extend(world.not_carried());
    wrong
}

/// Every choice of a fate for up to `most` of the relay packets `among`.
pub(super) fn choices(among: core::ops::Range<usize>, most: usize) -> Vec<Vec<(usize, Fate)>> {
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
    again: None,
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
            holds(case, choices(packets - 10..packets, 2));
        }
    }
}

/// leviculum#131, leviculum#122: an end that goes back is followed, whatever
/// its word and what it sends beside it meet on the relay: at once when the
/// word gets through, within the silence bound when it does not. And the link
/// carries on there: [`run`] checks what was said meanwhile, and the next
/// upgrade.
fn a_return_is_noticed(scene: Scene) {
    let retires = matches!(scene, Scene::Retires(_));
    for (relay_ms, direct_ms) in DELAYS {
        // A link with nothing under way has the silence alone to go by.
        for talk_ms in if retires { [3_000, 0] } else { [6_000, 0] } {
            let case = Case {
                scene,
                after_ms: if retires { 0 } else { 12_500 },
                relay_ms,
                direct_ms,
                talk_ms,
                ..STAYS
            };
            let ran = run(case, &[]);
            assert!(ran.wrong.is_empty(), "{case:?}: {:?}", ran.wrong);
            assert!(ran.left.iter().all(Option::is_some), "{case:?}");
            let two = scene == Scene::Retires(Who::A) && (relay_ms, direct_ms) == DELAYS[0];
            let after = ran.scene_at..ran.scene_at + if talk_ms > 0 { 10 } else { 4 };
            let most = if two && talk_ms > 0 { 2 } else { 1 };
            holds(case, choices(after, most));
        }
    }
}

#[test]
fn a_return_of_the_proposer_is_noticed_whatever_is_late_or_lost() {
    a_return_is_noticed(Scene::Retires(Who::A));
}

#[test]
fn a_return_of_the_accepter_is_noticed_whatever_is_late_or_lost() {
    a_return_is_noticed(Scene::Retires(Who::B));
}

#[test]
fn a_path_dead_one_way_is_noticed_whatever_is_late_or_lost() {
    a_return_is_noticed(Scene::Mute(Who::A));
    a_return_is_noticed(Scene::Mute(Who::B));
}

#[test]
fn a_path_dead_both_ways_is_noticed_whatever_is_late_or_lost() {
    a_return_is_noticed(Scene::Dead);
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
    world.kill_direct(&BOTH);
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

/// leviculum#136: nor do they hold up the word that this end's direct
/// interface is lost, when the peer has only just moved on its COMPLETE.
#[test]
fn a_full_window_does_not_hold_up_that_the_path_is_lost_before_the_move() {
    for lost_after_ms in [0, 10, 300, 550] {
        let mut world = World::new(600, 20);
        world.propose(Who::A);
        while BOTH.iter().any(|who| world.end(*who).direct.is_empty()) {
            world.run(5);
        }
        // More than a window takes in a round trip.
        world.say_every = Some(300);
        world.run(lost_after_ms);
        assert!(!world.is_direct(Who::A) && !world.is_direct(Who::B));
        world.lose_direct(Who::A);
        let lost = world.now;
        let mut alone = 0;
        while world.now < lost + 10_000 {
            world.run(50);
            alone += u64::from(world.is_direct(Who::B)) * 50;
        }
        assert!(alone <= 600 + 50, "{lost_after_ms}: B alone for {alone} ms");
    }
}

/// Every way a link loses its direct path.
const LOSSES: [Scene; 5] = [
    Scene::Retires(Who::A),
    Scene::Retires(Who::B),
    Scene::Mute(Who::A),
    Scene::Mute(Who::B),
    Scene::Dead,
];

/// leviculum#122: a link outlives its direct path, however that goes and
/// whatever the ends are saying meanwhile. What was said into the dead path
/// is heard over the relay, once and in order, a proposal made the moment an
/// end is back there comes through, and so does the next one.
#[test]
fn a_link_outlives_its_direct_path_and_takes_the_next_one() {
    // The last pair's link goes stale before its interface is silent enough.
    for scene in LOSSES {
        for (relay_ms, direct_ms) in DELAYS.into_iter().chain([(10, 5)]) {
            for (after_ms, again) in [
                (0, None),
                (1_000, None),
                // Past the cooldown both ends keep since the first upgrade.
                (61_000, Some(Who::A)),
                (61_000, Some(Who::B)),
            ] {
                let case = Case {
                    scene,
                    after_ms,
                    relay_ms,
                    direct_ms,
                    talk_ms: 25_000,
                    again,
                    ..STAYS
                };
                let ran = run(case, &[]);
                assert!(ran.wrong.is_empty(), "{case:?}: {:?}", ran.wrong);
                // Neither end takes up a link its host just gave back.
                let taken = again.is_some() && !matches!(scene, Scene::Retires(_));
                assert_eq!(ran.again, taken, "{case:?}");
            }
        }
    }
}

/// leviculum#122: a relay forgets a link it has carried nothing for in fifteen
/// minutes, and a link on its direct path gives it nothing to carry. The link
/// must find its relay as it left it, however long it was away, also when
/// only one end sees to it.
#[test]
fn a_link_long_on_its_direct_path_still_has_its_relay() {
    for no_refresh in [None, Some(Who::A), Some(Who::B)] {
        let mut world = World::with_relay(75, 20);
        world.upgrade().expect("both ends on the direct path");
        world.no_refresh = no_refresh;
        world.run(40 * 60_000);
        assert!(world.is_direct(Who::A) && world.is_direct(Who::B));
        world.kill_direct(&BOTH);
        world.say_every = Some(600);
        world.run(30_000);
        world.say_every = None;
        world.run(30_000);
        assert_eq!(
            world.not_carried(),
            Vec::<String>::new(),
            "{no_refresh:?} is from before"
        );
        assert!(!world.is_direct(Who::A) && !world.is_direct(Who::B));
    }
}

/// leviculum#122: a message that ran out of tries on the direct path does not
/// wait out a slow relay's round trip before it is sent there.
#[test]
fn what_the_direct_path_did_not_carry_leaves_over_the_relay_at_once() {
    let mut world = World::new(600, 20);
    world.upgrade().expect("both ends on the direct path");
    world.say_every = Some(100);
    world.run(10_000);
    world.say_every = None;
    world.run(1_000);
    let said = world.now;
    world.kill_direct(&BOTH);
    world.act(Who::A, |a, link| a.send_on_link(link, &[0; 64]).unwrap());
    while world.is_direct(Who::A) {
        world.run(10);
        assert!(world.now < said + 3_000, "five tries at the direct RTT");
    }
    let back = world.now;
    let before = world.end(Who::B).heard.len();
    while world.end(Who::B).heard.len() == before {
        world.run(10);
        assert!(world.now <= back + world.relay_ms + 50, "one relay trip");
    }
}

/// leviculum#122: what a busy link had out when its path died one way takes a
/// slow relay longer to carry than five tries at the relay's own round trip.
/// The peer is alive and shows it, but these messages were first sent longer
/// ago than any hold lasts: they are held from the move on.
#[test]
fn a_busy_link_falls_back_to_a_slow_relay() {
    let mut world = World::new(10, 5);
    world.upgrade().expect("both ends on the direct path");
    // B has nothing out that would tell it first: datagrams only.
    let talk = |world: &mut World, ms: u64| {
        let until = world.now + ms;
        while world.now < until {
            let link = world.link;
            let a = world.end_mut(Who::A);
            let mut data = [0x5A; 400];
            data[..4].copy_from_slice(&a.said.to_be_bytes());
            if let Ok(out) = a.node.send_on_link(&link, &data) {
                a.said += 1;
                world.absorb(Who::A, out);
            }
            world.act(Who::B, |b, link| {
                b.send_unordered(link, b"alive").unwrap().1
            });
            world.run(20);
        }
    };
    talk(&mut world, 5_000);
    world.relay_bits_per_s = Some(24_000);
    world.kill_direct(&[Who::A]);
    talk(&mut world, 14_000);
    world.run(60_000);
    assert_eq!(world.not_carried(), Vec::<String>::new());
    assert!(!world.is_direct(Who::A) && !world.is_direct(Who::B));
}
