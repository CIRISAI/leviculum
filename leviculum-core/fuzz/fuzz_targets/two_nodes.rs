#![no_main]
//! Fuzz two nodes with a link between them, both of which keep to the rules.
//! The script says what the line does: it loses, repeats, reorders and changes
//! packets, breaks and comes back. It says what the hosts do: they send
//! messages, packets, datagrams, files and requests, take them, refuse or
//! cancel them, answer or don't, close the link and open another, and agree on
//! direct paths whose sockets open at both ends, at one or at none. And it may
//! have one of them write packets of its own, sealed as they should be.
//!
//! Neither node may panic, answer with a flood or want to be woken without end.
//! As long as nobody writes packets of its own, what one host gets is what the
//! other gave: messages one after the other, everything else at most once, and
//! nobody hears of a delivery that wasn't. Once the line is good again, whatever
//! is open comes to an end: either the link is gone at both ends, or all
//! messages are there and no file or request is left.
use core::cell::Cell;
use std::collections::{BTreeMap, BTreeSet, VecDeque};
use std::rc::Rc;

use leviculum_core::direct_link::wire::{ProbeProtocol, SessionId};
use leviculum_core::node::request::RequestPolicy;
use leviculum_core::node::{DirectLinkConfig, DirectLinkJob, DirectLinkPolicy, DirectLinkRefusal};
use leviculum_core::packet::{Packet, PacketContext};
use leviculum_core::resource::{AssemblyJob, ResourceStrategy};
use leviculum_core::traits::{Clock, InterfaceKind};
use leviculum_core::{
    Action, DestinationHash, Identity, InterfaceId, LinkId, MemoryStorage, NodeCore,
    NodeCoreBuilder, NodeEvent, TickOutput,
};
use libfuzzer_sys::fuzz_target;

mod parts;
mod script;
use parts::{at, destination, value, verifying_key, Dice, Kept, Time};
use script::Script;

const MTU: u32 = 1_400;
/// One line from the start, the others are direct paths.
const INTERFACES_MAX: usize = 6;
/// By then both ends got what they waited for, or gave it up.
const QUIET_MS: u64 = 3_600_000;

/// What a host gave to the other on one link and what it got.
#[derive(Default)]
struct Ledger {
    messages: Vec<Vec<u8>>,
    packets: Vec<Vec<u8>>,
    datagrams: Vec<Vec<u8>>,
    files: BTreeMap<[u8; 32], (Vec<u8>, Option<Vec<u8>>)>,
    requests: BTreeMap<[u8; 16], Vec<u8>>,
    answers: BTreeMap<[u8; 16], Vec<u8>>,
    names: Vec<[u8; 16]>,
    /// How many of the other's messages came.
    heard: usize,
    /// The other's files that came whole, and the packets it wants proved.
    came: BTreeSet<[u8; 32]>,
    /// Its own packets that may be proved, by their hash.
    proofs: BTreeSet<[u8; 32]>,
    /// Files and requests of its own that it waits for.
    open_files: BTreeSet<[u8; 32]>,
    open_requests: BTreeSet<[u8; 16]>,
}

/// The link an event is about.
fn link_of(event: &NodeEvent) -> Option<LinkId> {
    match event {
        NodeEvent::LinkEstablished { link_id, .. }
        | NodeEvent::LinkClosed { link_id, .. }
        | NodeEvent::MessageReceived { link_id, .. }
        | NodeEvent::LinkDataReceived { link_id, .. }
        | NodeEvent::LinkDatagramReceived { link_id, .. }
        | NodeEvent::LinkIdentified { link_id, .. }
        | NodeEvent::ResourceCompleted { link_id, .. }
        | NodeEvent::ResourceFailed { link_id, .. }
        | NodeEvent::ResourceAdvertised { link_id, .. }
        | NodeEvent::LinkDeliveryConfirmed { link_id, .. }
        | NodeEvent::LinkProofRequested { link_id, .. }
        | NodeEvent::RequestReceived { link_id, .. }
        | NodeEvent::RequestTimedOut { link_id, .. }
        | NodeEvent::ResponseReceived { link_id, .. }
        | NodeEvent::DirectLinkRequested { link_id, .. }
        | NodeEvent::DirectLinkAddressDue { link_id, .. } => Some(*link_id),
        _ => None,
    }
}

struct Side {
    node: NodeCore<Dice, Time, MemoryStorage>,
    /// How the host answers, a bit for each kind of question.
    host: u8,
    link: Option<LinkId>,
    /// The name on the wire of each link it had. One that had to ask twice for
    /// its link knows it by another.
    names: BTreeMap<LinkId, LinkId>,
    /// By that name. Packets of a link can come long after it was closed.
    ledgers: BTreeMap<LinkId, Ledger>,
    /// For each interface whether it is there, and the one its line leads to.
    interfaces: Vec<(bool, Option<usize>)>,
    probes: Vec<SessionId>,
    punches: Vec<SessionId>,
    /// Files that are being put together.
    assembling: Vec<AssemblyJob>,
    /// What it said on the link.
    said: Kept<Vec<u8>>,
}

impl Side {
    fn name(&self, link: LinkId) -> LinkId {
        self.names.get(&link).copied().unwrap_or(link)
    }
}

struct World {
    sides: [Side; 2],
    clock: Time,
    dice: Dice,
    to: DestinationHash,
    key: [u8; 32],
    /// The link that the first end waits for.
    dialled: Option<LinkId>,
    /// Packets under way: to whom, on which interface.
    line: VecDeque<(usize, usize, Vec<u8>)>,
    /// The interfaces of a direct path, at each end.
    paths: BTreeMap<SessionId, [Option<usize>; 2]>,
    /// Nobody wrote packets of its own.
    honest: bool,
}

impl World {
    fn new(hosts: [u8; 2], rules: u8) -> Self {
        let mut dice = Dice(1);
        let clock = Time(Rc::new(Cell::new(1_000_000)));
        let there = destination(&mut dice, "node");
        let (to, key) = (*there.hash(), verifying_key(&there));
        let mut there = Some(there);
        let sides = [0, 1].map(|n| {
            let host = hosts[n];
            let mut node = NodeCoreBuilder::new()
                .enable_transport(host >> 7 != 0)
                .build(
                    Dice(2 + n as u64),
                    clock.clone(),
                    MemoryStorage::with_defaults(),
                );
            if let Some(there) = there.take_if(|_| n == 1) {
                node.register_destination(there);
                node.register_request_handler(to, "/fuzz", RequestPolicy::AllowAll);
            }
            let rules = rules >> (3 * n);
            let policy = match rules & 3 {
                0 | 1 => DirectLinkPolicy::AskHost,
                2 => DirectLinkPolicy::AcceptAll,
                _ => DirectLinkPolicy::IdentifiedOnly,
            };
            let probe = Some(at(1, 4242));
            let config = DirectLinkConfig::new(policy, probe, ProbeProtocol::Rnsp);
            node.set_direct_link_config(config.with_confirm_address(rules & 4 != 0));
            node.set_defer_resource_assembly(host >> 6 & 1 != 0);
            Side {
                node,
                host,
                link: None,
                names: BTreeMap::new(),
                ledgers: BTreeMap::new(),
                interfaces: Vec::new(),
                probes: Vec::new(),
                punches: Vec::new(),
                assembling: Vec::new(),
                said: Kept(Vec::new(), 0),
            }
        });
        let mut world = World {
            sides,
            clock,
            dice,
            to,
            key,
            dialled: None,
            line: VecDeque::new(),
            paths: BTreeMap::new(),
            honest: true,
        };
        for side in 0..2 {
            world.new_interface(side, InterfaceKind::Tcp, MTU);
            world.sides[side].interfaces[0].1 = Some(0);
        }
        world.dial();
        while !world.line.is_empty() {
            world.pass(20 + u64::from(rules >> 6) * 300);
            world.deliver(0);
        }
        assert!(world.sides.iter().all(|side| side.link.is_some()));
        world
    }

    fn now(&self) -> u64 {
        self.clock.now_ms()
    }

    /// Time passes, and each node does what is due by then.
    fn pass(&mut self, ms: u64) {
        self.clock.0.set(self.now() + ms);
        for side in 0..2 {
            let output = self.sides[side].node.handle_timeout();
            self.settle(side, output);
        }
    }

    /// The first end opens a link to the second, if there is none and none is
    /// on its way.
    fn dial(&mut self) {
        if self.sides[0].link.is_none() && self.dialled.is_none() {
            if let Ok((id, _, output)) = self.sides[0].node.connect(self.to, &self.key) {
                self.dialled = Some(id);
                self.settle(0, output);
            }
        }
    }

    /// What the driver does for an interface that is there now.
    fn interface_up(&mut self, side: usize, n: usize, kind: InterfaceKind, mtu: u32) {
        let node = &mut self.sides[side].node;
        node.set_interface_name(n, format!("fuzz{n}"));
        node.set_interface_kind(n, kind);
        node.set_interface_hw_mtu(n, mtu);
        let output = node.handle_interface_up(n);
        self.sides[side].interfaces[n].0 = true;
        self.settle(side, output);
    }

    fn new_interface(&mut self, side: usize, kind: InterfaceKind, mtu: u32) -> usize {
        self.sides[side].interfaces.push((false, None));
        let n = self.sides[side].interfaces.len() - 1;
        self.interface_up(side, n, kind, mtu);
        n
    }

    fn interface_down(&mut self, side: usize, n: usize) {
        if !core::mem::take(&mut self.sides[side].interfaces[n].0) {
            return;
        }
        // What was under way to it is lost.
        self.line.retain(|(to, at, _)| (*to, *at) != (side, n));
        let output = self.sides[side].node.handle_interface_down(InterfaceId(n));
        self.settle(side, output);
    }

    /// A direct path's sockets don't reach each other any more, and each driver
    /// notices.
    fn path_ends(&mut self, side: usize, n: usize) {
        let there = self.sides[side].interfaces[n].1.take();
        self.interface_down(side, n);
        if let Some(there) = there {
            self.sides[1 - side].interfaces[there].1 = None;
            self.interface_down(1 - side, there);
        }
    }

    /// A packet gets to where it goes, if there is something to take it.
    fn deliver(&mut self, n: usize) {
        if let Some((side, interface, packet)) = self.line.remove(n) {
            self.arrives(side, interface, &packet);
        }
    }

    fn arrives(&mut self, side: usize, interface: usize, packet: &[u8]) {
        if self.sides[side].interfaces[interface].0 {
            let at = InterfaceId(interface);
            let output = self.sides[side].node.handle_packet(at, packet);
            self.settle(side, output);
        }
    }

    /// Take what a node wants sent, answer what it asks, then let it do what is
    /// due.
    fn settle(&mut self, side: usize, output: TickOutput) {
        let mut outputs = VecDeque::from([output]);
        let (mut answers, mut woken) = (0, 0);
        loop {
            while let Some(output) = outputs.pop_front() {
                assert!(output.actions.len() < 500, "a flood");
                for action in output.actions {
                    self.send(side, action);
                }
                for event in output.events {
                    if let Some(answer) = self.told(side, event) {
                        answers += 1;
                        assert!(answers < 200, "it asks without end");
                        outputs.push_back(answer);
                    }
                }
                self.take_jobs(side);
            }
            assert!(self.line.len() < 5_000, "a flood");
            let now = self.now();
            let node = &mut self.sides[side].node;
            if node.next_deadline().is_none_or(|at| at > now) {
                return;
            }
            woken += 1;
            assert!(woken < 200, "it wants to be woken without end");
            // No driver comes back sooner.
            self.clock.0.set(now + 1);
            outputs.push_back(self.sides[side].node.handle_timeout());
        }
    }

    fn send(&mut self, side: usize, action: Action) {
        let (one, but, packet) = match action {
            Action::SendPacket { iface, data, .. } => (Some(iface.0), None, data),
            Action::Broadcast {
                data,
                exclude_iface,
                ..
            } => (None, exclude_iface.map(|i| i.0), data),
        };
        self.hear(side, &packet);
        for (n, (up, there)) in self.sides[side].interfaces.iter().enumerate() {
            if let (true, Some(there)) = (*up, there) {
                if one.map_or(but != Some(n), |one| one == n) {
                    self.line.push_back((1 - side, *there, packet.clone()));
                }
            }
        }
    }

    /// What a node says on the link, for it to say something like it again.
    fn hear(&mut self, side: usize, raw: &[u8]) {
        let Ok(packet) = Packet::unpack(raw) else {
            panic!("a node sent what is no packet");
        };
        let data = packet.data.as_slice();
        let other = &self.sides[1 - side];
        if let Some(link) = other.link.and_then(|id| other.node.link(&id)) {
            let mut open = vec![0; data.len()];
            let said = link
                .decrypt(data, &mut open)
                .map(|len| open[..len].to_vec());
            let said = said.unwrap_or_else(|_| data.to_vec());
            self.sides[side].said.keep(said);
        }
    }

    /// A host hears something of its node about a link. The answer, if it is one
    /// that gives any.
    fn told(&mut self, side: usize, event: NodeEvent) -> Option<TickOutput> {
        let (left, right) = self.sides.split_at_mut(1);
        let (me, other) = match side {
            0 => (&mut left[0], &mut right[0]),
            _ => (&mut right[0], &mut left[0]),
        };
        let id = link_of(&event)?;
        if let NodeEvent::LinkEstablished { .. } | NodeEvent::LinkClosed { .. } = &event {
            self.dialled.take_if(|dialled| *dialled == id);
        }
        if let Some(link) = me.node.link(&id) {
            me.names.insert(id, *link.id());
        }
        let name = me.name(id);
        let host = me.host;
        let yes = |bit: u8| host >> bit & 1 != 0;
        // What the other gave, unless somebody made it up.
        let honest = self.honest;
        let gave = other.ledgers.entry(name).or_default();
        let got = me.ledgers.entry(name).or_default();
        match event {
            NodeEvent::LinkEstablished { .. } => {
                me.link = Some(id);
                let strategy = if yes(5) {
                    ResourceStrategy::AcceptApp
                } else {
                    ResourceStrategy::AcceptAll
                };
                me.node.set_resource_strategy(&id, strategy).unwrap();
            }
            NodeEvent::LinkClosed { .. } => {
                me.link.take_if(|link| *link == id);
            }
            NodeEvent::MessageReceived { data, .. } if honest => {
                assert_eq!(Some(&data), gave.messages.get(got.heard), "another message");
                got.heard += 1;
            }
            NodeEvent::LinkDataReceived { data, .. } if honest => {
                let given = gave.packets.iter().position(|p| *p == data);
                gave.packets
                    .swap_remove(given.expect("a packet nobody gave, or twice"));
            }
            NodeEvent::LinkDatagramReceived { data, .. } if honest => {
                let given = gave.datagrams.iter().position(|p| *p == data);
                gave.datagrams
                    .swap_remove(given.expect("a datagram nobody gave, or twice"));
            }
            NodeEvent::LinkIdentified { identity_hash, .. } if honest => {
                assert!(gave.names.contains(&identity_hash), "nobody has this name");
            }
            NodeEvent::ResourceCompleted {
                resource_hash,
                data,
                metadata,
                is_sender: false,
                ..
            } if honest => {
                let given = gave.files.remove(&resource_hash);
                assert_eq!(given, Some((data, metadata)), "another file, or twice");
                got.came.insert(resource_hash);
            }
            NodeEvent::ResourceCompleted {
                resource_hash,
                is_sender: true,
                ..
            } if honest => {
                if got.open_files.remove(&resource_hash) {
                    assert!(gave.came.contains(&resource_hash), "it did not arrive");
                }
            }
            NodeEvent::ResourceFailed {
                resource_hash,
                is_sender: true,
                ..
            } => {
                got.open_files.remove(&resource_hash);
            }
            NodeEvent::LinkDeliveryConfirmed { packet_hash, .. }
                if honest && got.proofs.contains(&packet_hash) =>
            {
                assert!(gave.came.contains(&packet_hash), "it did not arrive");
            }
            NodeEvent::RequestTimedOut { request_id, .. } => {
                got.open_requests.remove(&request_id);
            }
            NodeEvent::ResponseReceived {
                request_id,
                response_data,
                ..
            } if honest => {
                assert!(got.open_requests.remove(&request_id), "nobody asked");
                let given = gave.answers.get(&request_id);
                assert_eq!(given, Some(&response_data), "another answer");
            }
            NodeEvent::RequestReceived {
                request_id, data, ..
            } => {
                if honest {
                    let given = gave.requests.remove(&request_id);
                    assert_eq!(given.as_ref(), Some(&data), "another request, or twice");
                }
                if !yes(1) {
                    return None;
                }
                let long = if yes(2) { data.repeat(40) } else { data };
                let answer = value(&long[..long.len().min(8_000)]);
                got.answers.insert(request_id, answer.clone());
                return match answer.len() {
                    0..1000 => me.node.send_response(&id, &request_id, &answer).ok(),
                    _ => {
                        let sent = me.node.send_response_resource(&id, &request_id, &answer);
                        sent.ok().map(|sent| sent.1)
                    }
                };
            }
            NodeEvent::ResourceAdvertised { .. } => {
                return match yes(0) {
                    true => me.node.accept_resource(&id).ok(),
                    false => me.node.reject_resource(&id).ok(),
                };
            }
            NodeEvent::DirectLinkRequested { .. } => {
                return match yes(3) {
                    true => me.node.accept_direct_link(&id).ok(),
                    false => me
                        .node
                        .reject_direct_link_as(&id, DirectLinkRefusal::NotYet)
                        .ok(),
                };
            }
            NodeEvent::DirectLinkAddressDue { .. } => {
                return match yes(4) {
                    true => me.node.show_direct_link_address(&id).ok(),
                    false => me
                        .node
                        .end_direct_link_attempt(&id, DirectLinkRefusal::Policy)
                        .ok(),
                };
            }
            NodeEvent::LinkProofRequested { packet_hash, .. } => {
                got.came.insert(packet_hash);
                return me.node.send_data_proof(&id, &packet_hash).ok();
            }
            _ => {}
        }
        None
    }

    /// What a node wants of its driver.
    fn take_jobs(&mut self, side: usize) {
        let me = &mut self.sides[side];
        me.assembling.extend(me.node.take_resource_assembly_jobs(4));
        let mut close = Vec::new();
        for job in me.node.take_direct_link_jobs() {
            match job {
                DirectLinkJob::Probe { session, .. } => me.probes.push(session),
                DirectLinkJob::Punch { session, .. } => me.punches.push(session),
                DirectLinkJob::Release { session } => {
                    me.probes.retain(|s| *s != session);
                    me.punches.retain(|s| *s != session);
                }
                DirectLinkJob::CloseInterface { interface_index } => close.push(interface_index),
            }
        }
        for n in close {
            assert!((1..self.sides[side].interfaces.len()).contains(&n));
            self.path_ends(side, n);
        }
    }

    /// A socket has done what the node waits for, or has not.
    fn socket_done(&mut self, side: usize, how: u8) {
        let me = &mut self.sides[side];
        let output = if let Some(session) = me.probes.pop() {
            let public = (how & 1 == 0).then(|| at(2 + side as u8, 5_000));
            let local = vec![at(4 + side as u8, 5_000); usize::from(how >> 1 & 3)];
            let ports = vec![5_001; usize::from(how >> 3 & 3)];
            let random = how >> 5 & 1 != 0;
            me.node
                .direct_link_probed_with_candidates(&session, public, local, ports, random)
        } else if let Some(session) = me.punches.pop() {
            if how & 1 != 0 || me.interfaces.len() >= INTERFACES_MAX {
                me.node.direct_link_punched(&session, None)
            } else {
                let mtu = 1_000 + u32::from(how >> 1) * 100;
                let n = self.new_interface(side, InterfaceKind::Udp, mtu);
                let path = self.paths.entry(session).or_default();
                path[side] = Some(n);
                if let [Some(a), Some(b)] = *path {
                    self.sides[0].interfaces[a].1 = Some(b);
                    self.sides[1].interfaces[b].1 = Some(a);
                }
                self.sides[side].node.direct_link_punched(&session, Some(n))
            }
        } else {
            return;
        };
        self.settle(side, output);
    }

    /// A worker is through with a file.
    fn assembled(&mut self, side: usize) {
        if let Some(job) = self.sides[side].assembling.pop() {
            let result = job.run();
            let output = self.sides[side].node.complete_resource_assembly(result);
            self.settle(side, output);
        }
    }

    /// A host does something.
    fn application(&mut self, side: usize, script: &mut Script) {
        let what = script.byte();
        let bytes = script.bytes();
        let me = &mut self.sides[side];
        let Some(id) = me.link else {
            return self.dial();
        };
        let name = me.name(id);
        let (node, given) = (&mut me.node, me.ledgers.entry(name).or_default());
        let output = match what % 12 {
            0 | 1 => {
                let sent = node.send_on_link(&id, bytes);
                sent.ok().inspect(|_| given.messages.push(bytes.to_vec()))
            }
            2 => node.send_packet_on_link(&id, bytes).ok().map(|sent| {
                given.packets.push(bytes.to_vec());
                given.proofs.insert(sent.0);
                sent.1
            }),
            3 => node.send_unordered(&id, bytes).ok().map(|sent| {
                given.datagrams.push(bytes.to_vec());
                sent.1
            }),
            4 | 5 => {
                let mut data = bytes.repeat(1 << (what >> 6));
                data.truncate(100_000);
                let metadata = (what >> 4 & 1 != 0).then(|| value(&bytes[..bytes.len().min(9)]));
                let sent = node.send_resource(&id, &data, metadata.as_deref(), what >> 5 & 1 != 0);
                sent.ok().map(|(hash, output)| {
                    given.files.insert(hash, (data, metadata));
                    given.open_files.insert(hash);
                    output
                })
            }
            6 | 7 => {
                let long = value(&bytes.repeat(1 << (what >> 6)));
                let sent = if what >> 4 & 1 != 0 {
                    let sent = node.send_request_resource(&id, "/fuzz", Some(&long), None);
                    sent.ok().map(|(id, _, output)| (id, output))
                } else {
                    node.send_request(&id, "/fuzz", Some(&long), None).ok()
                };
                sent.map(|(id, output)| {
                    given.requests.insert(id, long);
                    given.open_requests.insert(id);
                    output
                })
            }
            8 => {
                let name = Identity::generate(&mut self.dice);
                given.names.push(*name.hash());
                node.identify_link(&id, &name).ok()
            }
            9 => node
                .propose_direct_link_with(&id, Some(bytes.to_vec()))
                .ok(),
            10 => match what >> 4 {
                0..8 => node.retire_direct_link(&id).ok(),
                8..12 => node.cancel_outgoing_resource(&id).ok(),
                12..15 => {
                    let coming = self.sides[1 - side].ledgers.entry(name).or_default();
                    let coming: Vec<_> = coming.files.keys().copied().collect();
                    let hash = script.pick(&coming).copied();
                    let node = &mut self.sides[side].node;
                    hash.and_then(|hash| node.cancel_incoming_resource(&id, &hash).ok())
                }
                _ => Some(node.abandon_direct_links()),
            },
            _ if what >> 4 > 12 => Some(node.close_link(&id)),
            _ => None,
        };
        if let Some(output) = output {
            self.settle(side, output);
        }
    }

    /// A host writes a packet of its own.
    fn forge(&mut self, side: usize, script: &mut Script) {
        let (context, how) = (PacketContext::from_byte(script.byte()), script.byte());
        let mut content = Vec::new();
        if how & 1 != 0 {
            if let Some(said) = script.pick(&self.sides[side].said.0) {
                content.clone_from(said);
                if how & 2 != 0 && !content.is_empty() {
                    let at = script.number() % content.len();
                    content[at] ^= script.byte();
                }
                if how & 4 != 0 {
                    content.truncate(script.number());
                }
            }
        }
        content.extend_from_slice(script.bytes());
        content.truncate(MTU as usize - 100);
        let me = &self.sides[side];
        let Some(link) = me.link.and_then(|id| me.node.link(&id)) else {
            return;
        };
        let packet = match how >> 6 {
            0 | 1 => link.build_data_packet_with_context(&content, context, &mut self.dice),
            2 => link.build_raw_data_packet(&content, context),
            _ => link.build_proof_packet_with_context(&content, context),
        };
        if let Ok(packet) = packet {
            self.honest = false;
            let ways: Vec<_> = me.interfaces.iter().filter_map(|i| i.1).collect();
            if let Some(there) = script.pick(&ways) {
                self.line.push_back((1 - side, *there, packet));
            }
        }
    }

    /// The first thing that is still open, if any is.
    fn open(&self) -> Option<&'static str> {
        let [a, b] = &self.sides;
        let names = [a, b].map(|side| side.link.map(|id| side.name(id)));
        if names[0] != names[1] {
            return Some("only one end has the link");
        }
        if let Some(name) = names[0] {
            let [a, b] = [a, b].map(|side| &side.ledgers[&name]);
            if (a.heard, b.heard) != (b.messages.len(), a.messages.len()) {
                return Some("messages are missing");
            }
            if !(a.open_files.is_empty() && b.open_files.is_empty()) {
                return Some("a file is left");
            }
            if !(a.open_requests.is_empty() && b.open_requests.is_empty()) {
                return Some("a request is left");
            }
        }
        (!self.line.is_empty()).then_some("packets are under way")
    }

    /// The line is good again and nobody does anything more. Then everything
    /// comes to its end.
    fn end(&mut self) {
        for side in 0..2 {
            if !self.sides[side].interfaces[0].0 {
                self.interface_up(side, 0, InterfaceKind::Tcp, MTU);
            }
        }
        let until = self.now() + if self.honest { QUIET_MS } else { 30_000 };
        while !self.honest || self.open().is_some() {
            for side in 0..2 {
                self.assembled(side);
                self.socket_done(side, 1);
                // A direct path that only one end has: its driver hears nothing.
                for n in 1..self.sides[side].interfaces.len() {
                    if self.sides[side].interfaces[n] == (true, None) {
                        self.interface_down(side, n);
                    }
                }
            }
            if !self.line.is_empty() {
                self.pass(1);
                self.deliver(0);
                continue;
            }
            let next = self.sides.iter().filter_map(|s| s.node.next_deadline());
            let Some(next) = next.min().filter(|next| *next < until) else {
                break;
            };
            self.pass(next.saturating_sub(self.now()).max(1));
        }
        if let Some(open) = self.open().filter(|_| self.honest) {
            panic!("{open}");
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut script = Script(data);
    let hosts = [script.byte(), script.byte()];
    let mut w = World::new(hosts, script.byte());

    for _ in 0..400 {
        let Some(step) = script.step() else { break };
        let side = usize::from(step >> 4 & 1);
        let much = step >> 5;
        match step % 16 {
            // Packets arrive, a few or many, in the order they were sent.
            0..=3 => {
                for _ in 0..1 << much {
                    w.pass(1);
                    w.deliver(0);
                }
            }
            // One gets lost, comes early, comes twice or is changed.
            4..=7 if !w.line.is_empty() => {
                let which = script.number() % w.line.len();
                match step % 16 {
                    4 => drop(w.line.remove(which)),
                    5 => w.deliver(which),
                    6 => {
                        let (to, interface, packet) = w.line[which].clone();
                        w.arrives(to, interface, &packet);
                    }
                    _ => {
                        let packet = &mut w.line[which].2;
                        let at = script.number() % packet.len();
                        packet[at] ^= script.byte();
                    }
                }
            }
            4..=7 => {}
            // The line breaks, or comes back; or a direct path ends.
            8 => match much {
                0 | 1 => (0..2).for_each(|side| w.interface_down(side, 0)),
                2 => w.interface_down(side, 0),
                3 | 4 => {
                    for side in 0..2 {
                        if !w.sides[side].interfaces[0].0 {
                            w.interface_up(side, 0, InterfaceKind::Tcp, MTU);
                        }
                    }
                }
                5 => {
                    let output = w.sides[side].node.handle_interface_reconnected(0);
                    w.settle(side, output);
                }
                _ => {
                    let direct = 1 + usize::from(much & 1);
                    if direct < w.sides[side].interfaces.len() {
                        w.path_ends(side, direct);
                    }
                }
            },
            9 | 10 => w.pass(script.number() as u64 * 10),
            11..=13 => w.application(side, &mut script),
            14 => match much {
                0 => w.assembled(side),
                _ => {
                    let how = script.byte();
                    w.socket_done(side, how);
                }
            },
            _ => w.forge(side, &mut script),
        }
    }
    w.end();
});
