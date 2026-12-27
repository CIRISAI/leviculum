#![no_main]
//! Fuzz a whole node (`NodeCore`) by the packets it gets, among them those of
//! peers that have a link and keep to no rule: what they send is sealed as it
//! should be, and so gets to whatever takes it, be that a request, a resource,
//! a channel, the agreement on a direct path or our own datagrams. One link
//! ends at the node, another goes through it. Beside them come announces and
//! tunnels of others, packets that were seen before, and bytes of any kind, on
//! each interface; time passes, interfaces go and come back, sockets of direct
//! paths open or don't, and the application does its part and answers what it
//! is asked. The node must never panic, answer one packet with a flood, or want
//! to be woken without end.
use core::cell::Cell;
use std::collections::VecDeque;
use std::rc::Rc;

use leviculum_core::constants::MODE_AES256_CBC;
use leviculum_core::direct_link::wire::{ProbeProtocol, SessionId};
use leviculum_core::link::Link;
use leviculum_core::node::request::RequestPolicy;
use leviculum_core::node::{DirectLinkConfig, DirectLinkJob, DirectLinkPolicy, DirectLinkRefusal};
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::resource::ResourceStrategy;
use leviculum_core::traits::{Clock, InterfaceKind};
use leviculum_core::tunnel::build_synthesize_payload;
use leviculum_core::{
    Action, Destination, DestinationHash, DestinationType, Direction, Identity, InterfaceId,
    MemoryStorage, NodeCore, NodeCoreBuilder, NodeEvent, TickOutput,
};
use libfuzzer_sys::fuzz_target;
use rand_core::RngCore;

mod parts;
mod script;
use parts::{at, destination, value, verifying_key, Dice, Kept, Time};
use script::Script;

const MTU: usize = 1_400;
/// The interfaces there are from the start; the first is one connection to one
/// peer. Then come those of direct paths, up to so many.
const INTERFACES: [InterfaceKind; 3] =
    [InterfaceKind::Tcp, InterfaceKind::Udp, InterfaceKind::Rnode];
const INTERFACES_MAX: usize = 8;

/// The end of a link that is not the node's.
struct End {
    link: Link,
    /// The interface it is behind.
    interface: usize,
}

struct World {
    node: NodeCore<Dice, Time, MemoryStorage>,
    clock: Time,
    dice: Dice,
    here: DestinationHash,
    /// First that of the link to the node, then both of the link through it,
    /// once somebody asked for them.
    ends: Vec<End>,
    /// Others that announce themselves, made when they are first asked for:
    /// keys take longer than most scripts.
    others: Vec<Destination>,
    /// Packets that came by, whichever way, and what those of the links said.
    seen: Kept<Vec<u8>>,
    said: Kept<Vec<u8>>,
    /// What the node sent on account of the last thing that happened.
    sent: Vec<Vec<u8>>,
    /// How the host answers, a bit for each kind of question.
    host: u8,
    /// Sockets of direct paths that the node waits for.
    sockets: Vec<SessionId>,
    interfaces: usize,
}

impl World {
    /// A node with a link, a round trip of which takes `rtt` seconds.
    fn new(strategy: ResourceStrategy, host: u8, rtt: f64) -> Self {
        let mut dice = Dice(1);
        let clock = Time(Rc::new(Cell::new(1_000_000)));
        let mine = destination(&mut dice, "node");
        let (here, key) = (*mine.hash(), verifying_key(&mine));
        let mut node = NodeCoreBuilder::new().enable_transport(true).build(
            Dice(2),
            clock.clone(),
            MemoryStorage::with_defaults(),
        );
        node.register_destination(mine);
        node.register_request_handler(here, "/fuzz", RequestPolicy::AllowAll);
        let policy = match host >> 5 & 3 {
            0 => DirectLinkPolicy::AskHost,
            1 => DirectLinkPolicy::AcceptAll,
            2 => DirectLinkPolicy::IdentifiedOnly,
            _ => DirectLinkPolicy::Reject,
        };
        let config = DirectLinkConfig::new(policy, Some(at(1, 4242)), ProbeProtocol::Rnsp);
        node.set_direct_link_config(config.with_confirm_address(host >> 7 != 0));
        let mut world = World {
            node,
            clock,
            ends: Vec::new(),
            dice,
            here,
            others: Vec::new(),
            seen: Kept(Vec::new(), 0),
            said: Kept(Vec::new(), 0),
            sent: Vec::new(),
            host,
            sockets: Vec::new(),
            interfaces: INTERFACES.len(),
        };
        for n in 0..INTERFACES.len() {
            let _ = world.interface_up(n, MTU as u32);
        }

        let mut link = Link::new_outgoing(here, &mut world.dice);
        link.set_destination_keys(&key).unwrap();
        let request = link.build_link_request_packet(Some(MTU as u32));
        world.arrives(0, &request);
        let proof = world.sent_with(PacketType::Proof).expect("a proof");
        link.process_proof(proof.data.as_slice()).unwrap();
        let rtt = link.build_rtt_packet(rtt, &mut world.dice).unwrap();
        world.arrives(0, &rtt);
        let id = *link.id();
        assert!(world.node.link(&id).unwrap().is_active());
        world.node.set_resource_strategy(&id, strategy).unwrap();
        world.ends.push(End { link, interface: 0 });
        world
    }

    /// What the driver does for an interface that is there now.
    fn interface_up(&mut self, n: usize, mtu: u32) -> TickOutput {
        let kind = INTERFACES.get(n).copied().unwrap_or(InterfaceKind::Udp);
        self.node.set_interface_name(n, format!("fuzz{n}"));
        self.node.set_interface_kind(n, kind);
        self.node.set_interface_hw_mtu(n, mtu);
        if n == 0 {
            self.node.register_tunnel_interface(n, [7; 32]);
            self.node.set_interface_carries_tunnel(n, true);
        }
        self.node.handle_interface_up(n)
    }

    /// A link between two others that goes through the node, if it lets one
    /// through now.
    fn link_through(&mut self) -> Option<()> {
        let far = self.other(0);
        let now = self.clock.now_ms();
        let announce = self.others[far].announce(None, &mut self.dice, now, now / 1000);
        let mut raw = vec![0; MTU];
        let len = announce.ok()?.pack(&mut raw).ok()?;
        self.arrives(1, &raw[..len]);

        let (to, key) = (*self.others[far].hash(), verifying_key(&self.others[far]));
        let mut near = Link::new_outgoing(to, &mut self.dice);
        near.set_destination_keys(&key).ok()?;
        let hop = *self.node.identity().hash();
        let mtu = Some(MTU as u32);
        let request = near.build_link_request_packet_with_transport(Some(hop), 2, mtu);
        self.arrives(0, &request);
        let forwarded = self.sent_with(PacketType::LinkRequest)?;
        let (id, asked) = (*near.id(), forwarded.data.as_slice());
        let mut beyond = Link::new_incoming(asked, id, to, &mut self.dice, mtu).ok()?;
        let identity = self.others[far].identity()?;
        let proof = beyond.build_proof_packet(identity, MTU as u32, MODE_AES256_CBC);
        self.arrives(1, &proof.ok()?);
        let proof = self.sent_with(PacketType::Proof)?;
        near.process_proof(proof.data.as_slice()).ok()?;
        let rtt = near.build_rtt_packet(0.01, &mut self.dice).ok()?;
        self.arrives(0, &rtt);
        let rtt = self.sent_with(PacketType::Data)?;
        beyond.process_rtt(rtt.data.as_slice(), now).ok()?;
        for (link, interface) in [(near, 0), (beyond, 1)] {
            self.ends.push(End { link, interface });
        }
        Some(())
    }

    /// Which end `n` means: most of the time the one that the node talks to.
    fn end(&mut self, n: u8) -> usize {
        let which = usize::from(n % 4).saturating_sub(1);
        if which > 0 && self.ends.len() == 1 {
            let _ = self.link_through();
        }
        which.min(self.ends.len() - 1)
    }

    /// Which of three others `n` means.
    fn other(&mut self, n: u8) -> usize {
        let which = usize::from(n) % 3;
        while self.others.len() <= which {
            self.others.push(destination(&mut self.dice, "other"));
        }
        which
    }

    /// The last packet of this kind that the node sent just now.
    fn sent_with(&self, kind: PacketType) -> Option<Packet> {
        let packets = self
            .sent
            .iter()
            .rev()
            .filter_map(|raw| Packet::unpack(raw).ok());
        packets.into_iter().find(|p| p.flags.packet_type == kind)
    }

    fn arrives(&mut self, interface: usize, packet: &[u8]) {
        self.seen.keep(packet.to_vec());
        let output = self.node.handle_packet(InterfaceId(interface), packet);
        self.settle(output);
    }

    /// Take what the node wants sent, answer what it asks, then let it do what
    /// is due.
    fn settle(&mut self, output: TickOutput) {
        self.sent.clear();
        let mut outputs = VecDeque::from([output]);
        let (mut answers, mut woken) = (0, 0);
        loop {
            while let Some(output) = outputs.pop_front() {
                assert!(output.actions.len() < 500, "a flood");
                for action in output.actions {
                    let (Action::SendPacket { data, .. } | Action::Broadcast { data, .. }) = action;
                    self.hear(&data);
                    self.seen.keep(data.clone());
                    self.sent.push(data);
                }
                for event in output.events {
                    if let Some(answer) = self.answer(event) {
                        answers += 1;
                        assert!(answers < 200, "it asks without end");
                        outputs.push_back(answer);
                    }
                }
                self.take_jobs(&mut outputs);
            }
            let now = self.clock.now_ms();
            if self.node.next_deadline().is_none_or(|at| at > now) {
                return;
            }
            woken += 1;
            assert!(woken < 200, "it wants to be woken without end");
            // No driver comes back sooner.
            self.clock.0.set(now + 1);
            outputs.push_back(self.node.handle_timeout());
        }
    }

    /// What the node says on a link, for the peer to use.
    fn hear(&mut self, raw: &[u8]) {
        let Ok(packet) = Packet::unpack(raw) else {
            panic!("the node sent what is no packet");
        };
        let data = packet.data.as_slice();
        let of = |end: &&End| end.link.id().as_bytes() == &packet.destination_hash;
        if let Some(end) = self.ends.iter().find(of) {
            let mut open = vec![0; data.len()];
            self.said.keep(match end.link.decrypt(data, &mut open) {
                Ok(len) => open[..len].to_vec(),
                Err(_) => data.to_vec(),
            });
        }
    }

    /// The host's answer, if it is one that gives any.
    fn answer(&mut self, event: NodeEvent) -> Option<TickOutput> {
        let yes = |bit: u8| self.host >> bit & 1 != 0;
        let node = &mut self.node;
        match event {
            NodeEvent::ResourceAdvertised { link_id, .. } => match yes(0) {
                true => node.accept_resource(&link_id).ok(),
                false => node.reject_resource(&link_id).ok(),
            },
            NodeEvent::RequestReceived {
                link_id,
                request_id,
                data,
                ..
            } if yes(1) => {
                // Longer than a packet, or not.
                let mut answer = if yes(2) { data.repeat(40) } else { data };
                answer.truncate(8_000);
                let answer = value(&answer);
                match answer.len() {
                    0..1000 => node.send_response(&link_id, &request_id, &answer).ok(),
                    _ => {
                        let sent = node.send_response_resource(&link_id, &request_id, &answer);
                        sent.ok().map(|sent| sent.1)
                    }
                }
            }
            NodeEvent::DirectLinkRequested { link_id, .. } => match yes(3) {
                true => node.accept_direct_link(&link_id).ok(),
                false => node
                    .reject_direct_link_as(&link_id, DirectLinkRefusal::NotYet)
                    .ok(),
            },
            NodeEvent::DirectLinkAddressDue { link_id, .. } => match yes(4) {
                true => node.show_direct_link_address(&link_id).ok(),
                false => node
                    .end_direct_link_attempt(&link_id, DirectLinkRefusal::Policy)
                    .ok(),
            },
            NodeEvent::PacketProofRequested {
                packet_hash,
                destination_hash,
                ..
            } => node.send_proof(&packet_hash, &destination_hash).ok(),
            NodeEvent::LinkProofRequested {
                link_id,
                packet_hash,
            } => node.send_data_proof(&link_id, &packet_hash).ok(),
            _ => None,
        }
    }

    /// What the node wants of its driver for direct paths.
    fn take_jobs(&mut self, outputs: &mut VecDeque<TickOutput>) {
        for job in self.node.take_direct_link_jobs() {
            match job {
                DirectLinkJob::Probe { session, .. } | DirectLinkJob::Punch { session, .. } => {
                    self.sockets.push(session);
                }
                DirectLinkJob::Release { session } => self.sockets.retain(|s| *s != session),
                DirectLinkJob::CloseInterface { interface_index } => {
                    assert!((INTERFACES.len()..self.interfaces).contains(&interface_index));
                    let gone = InterfaceId(interface_index);
                    outputs.push_back(self.node.handle_interface_down(gone));
                }
            }
        }
    }

    /// A socket has done what the node waits for, or has not.
    fn socket_done(&mut self, session: &SessionId, how: u8) -> TickOutput {
        match how & 3 {
            0 => {
                let ports = vec![5_001; usize::from(how >> 2 & 3)];
                let local = vec![at(3, 5_000); usize::from(how >> 4 & 3)];
                let (public, random) = (Some(at(2, 5_000)), how >> 7 != 0);
                self.node
                    .direct_link_probed_with_candidates(session, public, local, ports, random)
            }
            1 => self.node.direct_link_probed(session, None),
            2 if self.interfaces < INTERFACES_MAX => {
                let direct = self.interfaces;
                self.interfaces += 1;
                let _ = self.interface_up(direct, 1_000 + u32::from(how >> 2) * 100);
                self.node.direct_link_punched(session, Some(direct))
            }
            _ => self.node.direct_link_punched(session, None),
        }
    }

    /// Something to say on a link: what the script has, or what the node
    /// said, changed in one place, with another end; and with it the name of
    /// an attempt at a direct path.
    fn content(&mut self, script: &mut Script) -> Vec<u8> {
        let how = script.byte();
        let mut content = Vec::new();
        if how & 1 != 0 {
            if let Some(said) = script.pick(&self.said.0) {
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
        if how & 8 != 0 {
            if let Some(session) = script.pick(&self.sockets) {
                content.extend_from_slice(session);
                content.extend_from_slice(script.bytes());
            }
        }
        content.truncate(MTU - 100);
        content
    }

    /// Somebody names a tunnel that runs over the interface.
    fn tunnel(&mut self, interface: usize, which: u8) {
        let owner = self.other(which);
        let (kind, names) = (DestinationType::Plain, ["tunnel", "synthesize"]);
        let to = Destination::new(None, Direction::In, kind, "rnstransport", &names).unwrap();
        let mut random = [0; 16];
        self.dice.fill_bytes(&mut random);
        let identity = self.others[owner].identity().unwrap();
        let named = [which >> 4; 32];
        let packet = Packet {
            flags: PacketFlags {
                ifac_flag: false,
                header_type: HeaderType::Type1,
                context_flag: false,
                transport_type: TransportType::Broadcast,
                dest_type: kind,
                packet_type: PacketType::Data,
            },
            hops: 0,
            transport_id: None,
            destination_hash: *to.hash().as_bytes(),
            context: PacketContext::None,
            data: PacketData::Owned(build_synthesize_payload(identity, &named, &random).unwrap()),
        };
        let mut raw = vec![0; packet.packed_size()];
        packet.pack(&mut raw).unwrap();
        self.arrives(interface, &raw);
    }

    /// The application does something.
    fn application(&mut self, script: &mut Script, interface: usize) {
        let what = script.byte();
        let bytes = script.bytes();
        let id = *self.ends[0].link.id();
        // Its own destination, or one of the others.
        let to = if matches!(what % 16, 5 | 6 | 8) {
            self.other(what >> 4)
        } else {
            0
        };
        let other = self.others.get(to).map(|o| (*o.hash(), verifying_key(o)));
        let (to, key) = other.unwrap_or((self.here, [0; 32]));
        let node = &mut self.node;
        let output = match what % 16 {
            0 => node.send_on_link(&id, bytes).ok(),
            1 => node.send_packet_on_link(&id, bytes).ok().map(|sent| sent.1),
            2 => node
                .send_resource(&id, bytes, None, what >> 4 & 1 != 0)
                .ok()
                .map(|s| s.1),
            3 => {
                let data = (!bytes.is_empty()).then(|| value(bytes));
                node.send_request(&id, "/fuzz", data.as_deref(), None)
                    .ok()
                    .map(|sent| sent.1)
            }
            4 => node.announce_destination(&self.here, Some(bytes)).ok(),
            5 => Some(node.request_path(&to)),
            6 => node.send_single_packet(&to, bytes).ok().map(|sent| sent.1),
            7 => Some(node.close_link(&id)),
            8 => node.connect(to, &key).ok().map(|made| made.2),
            9 => node
                .identify_link(&id, &Identity::generate(&mut self.dice))
                .ok(),
            10 => {
                node.cull_tunnels();
                let _ = (node.diagnostic_dump(), node.link_list());
                None
            }
            11 => {
                let payload = (!bytes.is_empty()).then(|| bytes.to_vec());
                node.propose_direct_link_with(&id, payload).ok()
            }
            12 => node.retire_direct_link(&id).ok(),
            13 => node.send_unordered(&id, bytes).ok().map(|sent| sent.1),
            14 => Some(node.send_tunnel_synthesize(interface)),
            _ => Some(node.abandon_direct_links()),
        };
        if let Some(output) = output {
            self.settle(output);
        }
    }
}

fuzz_target!(|data: &[u8]| {
    let mut script = Script(data);
    let strategies = [
        ResourceStrategy::AcceptAll,
        ResourceStrategy::AcceptApp,
        ResourceStrategy::AcceptNone,
    ];
    let kind = script.byte();
    let strategy = strategies[usize::from(kind & 3) % 3];
    let mut w = World::new(strategy, script.byte(), 0.01 + f64::from(kind >> 2) / 20.0);

    for _ in 0..200 {
        let Some(step) = script.step() else { break };
        let interface = usize::from(step >> 5) % w.interfaces;
        match step % 16 {
            // A peer says something, where it is or elsewhere.
            0..=4 => {
                let (whose, context) = (script.byte(), PacketContext::from_byte(script.byte()));
                let which = w.end(whose);
                let content = w.content(&mut script);
                let (
                    End {
                        link,
                        interface: at,
                    },
                    dice,
                ) = (&mut w.ends[which], &mut w.dice);
                let packet = match step % 16 {
                    0..=2 => link.build_data_packet_with_context(&content, context, dice),
                    3 => link.build_raw_data_packet(&content, context),
                    _ => link.build_proof_packet_with_context(&content, context),
                };
                let at = if interface == 0 { *at } else { interface };
                if let Ok(packet) = packet {
                    w.arrives(at, &packet);
                }
            }
            // Something comes again, whole or changed.
            5 | 6 => {
                if let Some(mut packet) = script.pick(&w.seen.0).cloned() {
                    if step % 16 == 6 {
                        let at = script.number() % packet.len().max(1);
                        if let Some(byte) = packet.get_mut(at) {
                            *byte ^= script.byte();
                        }
                    }
                    w.arrives(interface, &packet);
                }
            }
            7 => {
                let packet = script.bytes();
                w.arrives(interface, packet);
            }
            // Somebody announces something, or answers for a path to it.
            8 => {
                let app_data = script.bytes();
                let hops = script.byte();
                let now = w.clock.now_ms();
                let which = w.other(hops);
                let (other, dice) = (&mut w.others[which], &mut w.dice);
                if let Ok(mut announce) = other.announce(Some(app_data), dice, now, now / 1000) {
                    announce.hops = hops >> 4;
                    if hops & 8 != 0 {
                        announce.context = PacketContext::PathResponse;
                    }
                    let mut raw = vec![0; announce.packed_size()];
                    if announce.pack(&mut raw).is_ok() {
                        w.arrives(interface, &raw);
                    }
                }
            }
            9 | 10 => {
                w.clock
                    .0
                    .set(w.clock.now_ms() + (script.number() as u64) * 10);
                let output = w.node.handle_timeout();
                w.settle(output);
            }
            11 => {
                let how = script.byte();
                let output = match how % 4 {
                    0 => w.node.handle_interface_down(InterfaceId(interface)),
                    1 => w.interface_up(interface, MTU as u32),
                    2 => w.node.handle_interface_reconnected(interface),
                    _ => {
                        w.tunnel(interface, how);
                        continue;
                    }
                };
                w.settle(output);
            }
            12 | 13 => w.application(&mut script, interface),
            _ => {
                let how = script.byte();
                if let Some(session) = script.pick(&w.sockets).copied() {
                    let output = w.socket_done(&session, how);
                    w.settle(output);
                }
            }
        }
    }
});
