//! mvr: a link whose hosts give it a key of theirs (+ciris).
//!
//! Two ends and a relay between them, sans-I/O. What is on its way can be lost,
//! overtaken or changed, and by somebody who has the link's own key: that is
//! who the hosts' key is there for.

extern crate std;

use std::collections::BTreeSet;
use std::vec::Vec;
use std::{format, vec};

use rand_core::{OsRng, RngCore};

use super::mvr_bulk_lane::{packets, Rig};
use crate::constants::TOKEN_KEY_SIZE;
use crate::crypto::{decrypt_token, derive_key, encrypt_token, token_len};
use crate::destination::ProofStrategy;
use crate::identity::Identity;
use crate::link::host_key::HostKeyState::{self, Holds, Sealing, Unanswered, Waiting};
use crate::link::LinkState;
use crate::node::{NodeEvent, RequestPolicy, SendError};
use crate::packet::{Packet, PacketContext, PacketType};
use crate::resource::{prepare_resource_send, ResourceError, ResourceStrategy};
use crate::traits::Clock;
use crate::transport::{InterfaceId, TickOutput};

/// Bytes of a packet before its payload.
const HEADER: usize = 19;
const PROOF: usize = 16 + 32;

struct Net {
    rig: Rig,
    /// Who sent it, and what.
    way: Vec<(usize, Vec<u8>)>,
    /// All that was ever sent.
    sent: Vec<(usize, Vec<u8>)>,
    events: [Vec<NodeEvent>; 2],
}

impl Net {
    fn new() -> Self {
        let mut rig = Rig::new(false);
        for node in &mut rig.ends {
            node.set_resource_strategy(&rig.link, ResourceStrategy::AcceptAll)
                .unwrap();
            let link = node.links.get_mut(&rig.link).unwrap();
            link.set_proof_strategy(ProofStrategy::All);
            link.set_rtt_ms(40);
        }
        Net {
            rig,
            way: Vec::new(),
            sent: Vec::new(),
            events: Default::default(),
        }
    }

    /// Two ends that hold a key.
    fn keyed(secret: u8) -> Self {
        let mut net = Self::new();
        net.give(0, secret);
        net.give(1, secret);
        net.settle();
        assert_eq!(net.states(), [Holds; 2]);
        net
    }

    /// An end has done something.
    fn did(&mut self, end: usize, out: TickOutput) {
        for raw in packets(&out) {
            self.sent.push((end, raw.clone()));
            self.way.push((end, raw));
        }
        self.events[end].extend(out.events);
    }

    /// Returns the key's number.
    fn give(&mut self, end: usize, secret: u8) -> u32 {
        let given = self.rig.ends[end].set_host_key(&self.rig.link, &[secret; 32]);
        let (number, out) = given.unwrap();
        self.did(end, out);
        number
    }

    /// Whether the Channel takes the message.
    fn say(&mut self, end: usize, data: &[u8]) -> bool {
        match self.rig.ends[end].send_on_link(&self.rig.link, data) {
            Ok(out) => {
                self.did(end, out);
                true
            }
            Err(SendError::Busy | SendError::PacingDelay { .. }) => false,
            Err(e) => panic!("{e}"),
        }
    }

    fn datagram(&mut self, end: usize, data: &[u8]) {
        let out = self.rig.ends[end].send_unordered(&self.rig.link, data);
        self.did(end, out.unwrap().1);
    }

    /// Hand an end a packet, whoever it is from.
    fn hand(&mut self, end: usize, raw: &[u8]) -> TickOutput {
        self.rig.ends[end].handle_packet(InterfaceId(0), raw)
    }

    /// The packet at that place on the way gets there.
    fn arrive(&mut self, at: usize) {
        let (from, raw) = self.way.remove(at);
        for raw in self.rig.pass(from, &raw) {
            let out = self.hand(from ^ 1, &raw);
            self.did(from ^ 1, out);
        }
    }

    /// Everything gets there, and what comes of it.
    fn settle(&mut self) {
        while !self.way.is_empty() {
            self.arrive(0);
        }
    }

    fn wait(&mut self, ms: u64) {
        for node in self.rig.ends.iter().chain([&self.rig.relay]) {
            node.transport().clock().advance(ms);
        }
        let _ = self.rig.relay.handle_timeout();
        for end in [0, 1] {
            let out = self.rig.ends[end].handle_timeout();
            self.did(end, out);
        }
    }

    /// Nothing gets lost any more, for that long.
    fn go_on(&mut self, ms: u64) {
        for _ in 0..ms / 50 {
            self.settle();
            self.wait(50);
        }
        self.settle();
    }

    fn states(&self) -> [HostKeyState; 2] {
        let state = |end: usize| self.rig.ends[end].host_key_state(&self.rig.link).unwrap();
        [state(0), state(1)]
    }

    /// What an end's host was told of which key.
    fn told_of(&self, end: usize) -> Vec<(u32, HostKeyState)> {
        let states = self.events[end].iter().filter_map(|event| match event {
            NodeEvent::LinkKeyed {
                link_id,
                key,
                state,
            } => {
                assert_eq!(*link_id, self.rig.link);
                Some((*key, *state))
            }
            _ => None,
        });
        states.collect()
    }

    fn told(&self, end: usize) -> Vec<HostKeyState> {
        self.told_of(end)
            .into_iter()
            .map(|(_, state)| state)
            .collect()
    }

    /// The Channel messages an end's host got.
    fn messages(&self, end: usize) -> Vec<Vec<u8>> {
        let messages = self.events[end].iter().filter_map(|event| match event {
            NodeEvent::MessageReceived { data, .. } => Some(data.clone()),
            _ => None,
        });
        messages.collect()
    }

    fn signs(&self) -> usize {
        let signs = self.sent.iter();
        signs
            .filter(|(_, raw)| context(raw) == PacketContext::LinkKey)
            .count()
    }

    /// What is sealed under the link's own key, or under that and the hosts'.
    fn key(&self, secret: Option<u8>) -> [u8; TOKEN_KEY_SIZE] {
        let own = *self.link(0).link_key().unwrap();
        let Some(secret) = secret else { return own };
        let mut key = [0; TOKEN_KEY_SIZE];
        derive_key(
            &[&[secret; 32][..], &own].concat(),
            Some(self.rig.link.as_bytes()),
            Some(b"leviculum link packets, link key and host key"),
            &mut key,
        );
        key
    }

    fn link(&self, end: usize) -> &crate::link::Link {
        self.rig.ends[end].link(&self.rig.link).unwrap()
    }
}

fn context(raw: &[u8]) -> PacketContext {
    PacketContext::from_byte(raw[HEADER - 1])
}

fn is_proof(raw: &[u8]) -> bool {
    Packet::unpack(raw).unwrap().flags.packet_type == PacketType::Proof
}

/// What a packet says, if it is under that key.
fn opened(raw: &[u8], key: &[u8; TOKEN_KEY_SIZE]) -> Option<Vec<u8>> {
    let mut said = vec![0; raw.len()];
    let len = decrypt_token(key, &raw[HEADER..], &mut said).ok()?;
    said.truncate(len);
    Some(said)
}

/// The same under another key, as somebody makes it who has that one.
fn recast(raw: &[u8], from: &[u8; TOKEN_KEY_SIZE], to: &[u8; TOKEN_KEY_SIZE]) -> Vec<u8> {
    let said = opened(raw, from).unwrap();
    let mut iv = [0; 16];
    OsRng.fill_bytes(&mut iv);
    let mut token = vec![0; token_len(said.len())];
    encrypt_token(to, &iv, &said, &mut token).unwrap();
    [&raw[..HEADER], &token].concat()
}

fn file(size: u32) -> Vec<u8> {
    (0..size).map(|n| (n.wrapping_mul(n) >> 7) as u8).collect()
}

/// Nobody hears of it, and nothing answers it.
fn is_nobodys_word(out: &TickOutput) -> bool {
    let dropped = |event: &NodeEvent| matches!(event, NodeEvent::PacketDropped { .. });
    out.events.iter().all(dropped) && packets(out).is_empty()
}

/// Whichever host is first, and whether or not the other has its key when the
/// first sign comes.
#[test]
fn both_ends_go_over_to_the_hosts_key() {
    for (first, crossing) in [(0, false), (1, false), (0, true), (1, true)] {
        let mut net = Net::new();
        assert_eq!(net.states(), [HostKeyState::None; 2]);
        net.give(first, 7);
        if !crossing {
            net.settle();
        }
        assert_eq!(net.states()[first], Waiting);
        net.give(first ^ 1, 7);
        net.settle();
        assert_eq!(net.states(), [Holds; 2], "{first} {crossing}");
        // The second finds the first one's sign there, seals at once and says
        // so. That one holds the key then, and says so too.
        assert_eq!(net.signs(), if crossing { 6 } else { 3 });
        let told: [&[_]; 2] = [&[Holds], &[Sealing, Holds]];
        assert_eq!(net.told(first ^ 1), told[1]);
        assert_eq!(net.told(first), told[usize::from(crossing)]);
        // And that was all.
        let sent = net.signs();
        net.go_on(60_000);
        assert_eq!(net.signs(), sent);
        assert!(net.told(0).len() + net.told(1).len() <= 4);
    }
}

/// Of everything that two ends say to each other, what was sealed under the
/// link's own key says nothing any more once both hold the hosts'. Somebody who
/// has that one shows each packet under it, before the true one comes.
#[test]
fn what_is_under_the_links_own_key_is_nobodys_word_then() {
    let mut net = Net::keyed(7);
    net.go_on(1_000);
    let (own, key) = (net.key(None), net.key(Some(7)));
    let link = net.rig.link;
    let destination = *net.link(1).destination_hash();
    net.rig.ends[1].register_request_handler(destination, "/what", RequestPolicy::AllowAll);
    net.sent.clear();
    let mut seen = BTreeSet::new();
    let mut proofs = 0;
    // Everything on the way arrives, and before each its forgery.
    let mut meet = |net: &mut Net| {
        while let Some((from, raw)) = net.way.first().cloned() {
            let kind = context(&raw);
            let is_proof = is_proof(&raw);
            seen.insert(kind.to_byte());
            let forged = if is_proof && kind == PacketContext::None {
                // One that proves the same, as the peer signs it.
                assert_eq!(raw.len(), HEADER + PROOF);
                let of = raw[HEADER..][..16].to_vec();
                let came = net
                    .sent
                    .iter()
                    .map(|(_, raw)| crate::packet::packet_hash(raw));
                let hash = came.into_iter().find(|hash| hash[..16] == of).unwrap();
                proofs += 1;
                let peer = net.link(from);
                let signs = peer.proof_signing_key().unwrap();
                peer.build_data_proof_packet_with_signing_key(&hash, signs)
                    .unwrap()
            } else if is_proof || matches!(kind, PacketContext::Resource | PacketContext::Keepalive)
            {
                // Of a file, whose hash an advertisement brought; and one byte.
                net.arrive(0);
                continue;
            } else {
                assert_eq!(opened(&raw, &own), None, "{kind:?}");
                recast(&raw, &key, &own)
            };
            let out = net.hand(from ^ 1, &forged);
            assert!(is_nobodys_word(&out), "{kind:?} {:?}", out.events);
            assert_eq!(net.link(from ^ 1).state(), LinkState::Active);
            net.arrive(0);
        }
    };
    let file = file(200_000);
    for end in [0, 1] {
        net.say(end, b"a message");
        net.datagram(end, b"a datagram");
        let node = &mut net.rig.ends[end];
        let (_, out) = node.send_packet_on_link(&link, b"plain").unwrap();
        net.did(end, out);
        meet(&mut net);
        let node = &mut net.rig.ends[end];
        let (_, out) = node.send_resource(&link, &file, None, false).unwrap();
        net.did(end, out);
        meet(&mut net);
        // One that its sender takes back, and one that the other does not want.
        for by in [end, end ^ 1] {
            let node = &mut net.rig.ends[end];
            let (_, out) = node.send_resource(&link, &file, None, false).unwrap();
            net.did(end, out);
            net.arrive(0);
            let hash = net
                .link(by)
                .incoming_resources()
                .first()
                .map(|r| *r.resource_hash());
            let node = &mut net.rig.ends[by];
            let out = match hash {
                Some(hash) => node.cancel_incoming_resource(&link, &hash),
                None => node.cancel_outgoing_resource(&link),
            };
            net.did(by, out.unwrap());
            meet(&mut net);
        }
    }
    let (id, out) = net.rig.ends[0]
        .send_request(&link, "/what", Some(b"?"), None)
        .unwrap();
    net.did(0, out);
    meet(&mut net);
    let out = net.rig.ends[1]
        .send_response(&link, &id, b"\xc4\x01!")
        .unwrap();
    net.did(1, out);
    meet(&mut net);
    let me = Identity::generate(&mut OsRng);
    let out = net.rig.ends[0].identify_link(&link, &me).unwrap();
    net.did(0, out);
    meet(&mut net);
    // A sign is under the key it speaks of, and there may be a new one.
    net.give(0, 7);
    let out = net.rig.ends[0].close_link(&link);
    net.did(0, out);
    meet(&mut net);
    let heard = |end: usize, name: &str| {
        let events = net.events[end].iter();
        events.filter(|event| event.variant_name() == name).count()
    };
    for end in [0, 1] {
        assert_eq!(net.messages(end), [b"a message".to_vec()]);
        for (name, times) in [
            ("LinkDatagramReceived", 1),
            ("LinkDataReceived", 1),
            ("LinkDeliveryConfirmed", 2),
            ("ResourceCompleted", 2),
            ("LinkClosed", 1),
        ] {
            assert_eq!(heard(end, name), times, "{name} at {end}");
        }
    }
    assert_eq!(heard(1, "LinkIdentified"), 1);
    assert_eq!(heard(1, "RequestReceived"), 1);
    assert_eq!(heard(0, "ResponseReceived"), 1);
    assert_eq!(proofs, 4);
    let kinds: Vec<_> = seen.iter().map(|kind| format!("{kind:02x}")).collect();
    let all = "00 01 02 03 04 05 06 07 09 0a 0e f0 fb fc";
    assert_eq!(
        kinds.join(" "),
        all,
        "every kind of packet but signs and keepalives"
    );
}

/// What the peer sent before it had the key may come after what it sent then.
/// It is taken for a second, or for a round trip if that is longer, and then no
/// more. A node that does without the link's own key takes nothing under that,
/// and what is under an older one of the hosts' as any other does.
#[test]
fn what_was_on_its_way_is_taken_for_a_second() {
    for (alone, first, rtt_ms, late_ms, taken) in [
        (false, None, 40, 950, true),
        (false, None, 40, 1_050, false),
        (false, None, 3_000, 2_950, true),
        (false, None, 3_000, 3_050, false),
        (true, None, 40, 0, false),
        (true, Some(6), 40, 950, true),
        (true, Some(6), 40, 1_050, false),
    ] {
        let mut net = first.map_or_else(Net::new, Net::keyed);
        for node in &mut net.rig.ends {
            let link = node.links.get_mut(&net.rig.link).unwrap();
            link.set_rtt_ms(rtt_ms);
        }
        net.rig.ends[1].set_links_need_host_key(alone);
        net.datagram(0, b"late");
        net.say(0, b"late too");
        let held: Vec<_> = net.way.drain(..).collect();
        net.give(0, 7);
        net.give(1, 7);
        net.settle();
        assert_eq!(net.states(), [Holds; 2]);
        if late_ms > 0 {
            net.wait(late_ms);
        }
        net.way.clear();
        net.way.extend(held);
        net.arrive(0);
        net.arrive(0);
        let datagrams = |net: &Net| {
            let events = net.events[1].iter();
            events
                .filter(|event| matches!(event, NodeEvent::LinkDatagramReceived { .. }))
                .count()
        };
        let what = format!("{alone} {first:?} {rtt_ms} {late_ms}");
        assert_eq!(datagrams(&net), usize::from(taken), "{what}");
        assert_eq!(net.messages(1).len(), usize::from(taken), "{what}");
        // A message is sealed anew when it is repeated.
        net.go_on(500 * rtt_ms);
        assert_eq!(net.messages(1), [b"late too".to_vec()]);
        assert_eq!(datagrams(&net), usize::from(taken));
    }
}

/// The same if the first that is seen under the new key is no sign of the peer's.
#[test]
fn a_slow_ways_late_ones_are_taken_whatever_shows_the_key() {
    let mut net = Net::new();
    for node in &mut net.rig.ends {
        let link = node.links.get_mut(&net.rig.link).unwrap();
        link.set_rtt_ms(3_000);
    }
    net.datagram(0, b"late");
    let late = net.way.pop().unwrap();
    net.give(0, 7);
    let sign = net.way.pop().unwrap();
    // The other end's sign lets this one seal under the key. Its answer is lost.
    net.give(1, 7);
    net.arrive(0);
    net.way.clear();
    net.datagram(0, b"under the new one");
    net.arrive(0);
    assert_eq!(net.states()[1], Holds);
    net.wait(2_900);
    net.way = vec![late, sign];
    net.arrive(0);
    let come = net.events[1].iter().filter_map(|event| match event {
        NodeEvent::LinkDatagramReceived { data, .. } => Some(data.clone()),
        _ => None,
    });
    let come: Vec<_> = come.collect();
    assert_eq!(come, [b"under the new one".to_vec(), b"late".to_vec()]);
}

/// The peer's host gives none, or its node is of a version that knows of none:
/// the link goes on, and the host can tell. It can still come.
#[test]
fn a_link_goes_on_without_the_other_ends_key() {
    let mut net = Net::new();
    net.give(0, 7);
    let own = net.key(None);
    let mut n = 0u32;
    let mut go_on = |net: &mut Net, ms: u64| {
        for _ in 0..ms / 1_000 {
            for end in [0, 1] {
                assert!(net.say(end, &n.to_be_bytes()));
            }
            n += 1;
            net.go_on(1_000);
        }
        let all: Vec<_> = (0..n).map(|n| n.to_be_bytes().to_vec()).collect();
        assert_eq!([net.messages(0), net.messages(1)], [all.clone(), all]);
    };
    go_on(&mut net, 7_000);
    assert_eq!(net.states(), [Waiting, HostKeyState::None]);
    assert_eq!(net.told(0), []);
    go_on(&mut net, 1_000);
    assert_eq!(net.states()[0], Unanswered);
    assert_eq!(net.told(0), [Unanswered]);
    go_on(&mut net, 100_000);
    assert_eq!(
        (net.signs(), net.told(0).len()),
        (8, 1),
        "and then it is quiet"
    );
    assert!(net.link(0).sign_due_ms().is_none());
    for (_, raw) in &net.sent {
        let sealed = !is_proof(raw)
            && !matches!(
                context(raw),
                PacketContext::LinkKey | PacketContext::Keepalive
            );
        assert_eq!(opened(raw, &own).is_some(), sealed, "{:?}", context(raw));
    }
    net.give(1, 7);
    net.settle();
    assert_eq!(net.states(), [Holds; 2]);
    assert_eq!(net.told(0), [Unanswered, Holds]);
    go_on(&mut net, 5_000);
}

/// An end asks again when an answer should have been there for a while, and its
/// node wants to be woken up for that and not only when something else is due.
#[test]
fn an_end_asks_again_after_four_round_trips() {
    for (rtt_ms, pause_ms) in [(40, 500), (137, 548), (3_000, 12_000)] {
        let mut net = Net::new();
        let node = &mut net.rig.ends[0];
        let link = node.links.get_mut(&net.rig.link).unwrap();
        link.set_rtt_ms(rtt_ms);
        let begins = node.transport().clock().now_ms();
        let _ = node.set_host_key(&net.rig.link, &[7; 32]).unwrap();
        let after_ms = loop {
            let now = node.transport().clock().now_ms();
            let next = node.next_deadline().unwrap().max(now + 1);
            node.transport().clock().set(next);
            let out = packets(&node.handle_timeout());
            let is_sign = |raw: &Vec<u8>| context(raw) == PacketContext::LinkKey;
            if out.iter().any(is_sign) {
                break next - begins;
            }
        };
        assert_eq!(after_ms, pause_ms, "{rtt_ms}");
    }
}

/// One host may give key after key while the other gives none. An end does not
/// keep them all, but always the one that it seals under and the one that the
/// peer does.
#[test]
fn many_keys_do_not_push_out_the_one_in_use() {
    for seals_under_the_first in [false, true] {
        let mut net = Net::new();
        if seals_under_the_first {
            net.give(1, 1);
            net.settle();
            net.give(0, 1);
            assert_eq!(net.states(), [Sealing, Waiting]);
            // The other one never hears of it.
            net.way.clear();
        }
        let mut bytes = Vec::new();
        for (n, secret) in (2..=9).enumerate() {
            net.give(0, secret);
            net.way.clear();
            bytes.push(net.link(0).content_heap_bytes());
            net.datagram(1, b"it goes on");
            net.arrive(0);
            if !seals_under_the_first {
                net.datagram(0, b"it goes on");
                net.arrive(0);
            }
            let came = [0, 1].map(|end| {
                let came = |event: &&NodeEvent| event.variant_name() == "LinkDatagramReceived";
                net.events[end].iter().filter(came).count()
            });
            let both = usize::from(!seals_under_the_first);
            assert_eq!(came, [n + 1, both * (n + 1)], "{secret}");
        }
        assert_eq!(bytes[3], bytes[7]);
        // And the last one is as good as the first would have been.
        net.give(1, 9);
        net.settle();
        assert_eq!(net.states(), [Holds; 2]);
    }
}

/// Any of the signs can get lost, and all of the first few.
#[test]
fn a_lost_sign_is_said_again() {
    for first in [0, 1] {
        for lost in 1..64u32 {
            let mut net = Net::new();
            net.give(first, 7);
            net.wait(20);
            net.give(first ^ 1, 7);
            let mut signs = 0;
            for _ in 0..400 {
                while let Some((_, raw)) = net.way.first() {
                    let is_sign = context(raw) == PacketContext::LinkKey;
                    if is_sign && signs < 6 && lost >> signs & 1 == 1 {
                        net.way.remove(0);
                    } else {
                        net.arrive(0);
                    }
                    signs += usize::from(is_sign);
                }
                net.wait(50);
            }
            assert_eq!(net.states(), [Holds; 2], "{first} {lost:06b}");
            assert!(
                net.signs() <= 6 + lost.count_ones() as usize * 2,
                "{lost:06b}"
            );
            for end in [0, 1] {
                assert_eq!(net.told(end).last(), Some(&Holds));
                assert!(net.link(end).sign_due_ms().is_none());
            }
        }
    }
}

/// Anything that is under the key shows that the peer has it, a proof too, and
/// that it seals under it. So a call that goes on needs no sign.
#[test]
fn whatever_the_peer_seals_says_as_much_as_a_sign() {
    for by in 0..3 {
        let mut net = Net::new();
        net.give(0, 7);
        net.settle();
        net.give(1, 7);
        // The second seals already, and its sign gets lost.
        assert_eq!(net.states(), [Waiting, Sealing]);
        net.way.clear();
        match by {
            0 => assert!(net.say(1, b"a message")),
            1 => net.datagram(1, b"a datagram"),
            _ => {
                net.say(0, b"what is to be proven");
                net.arrive(0);
                assert_eq!(net.way[0].1.len(), HEADER + PROOF);
            }
        }
        net.arrive(0);
        assert_eq!(net.states()[0], Holds, "{by}");
        assert_eq!(net.told(0), [Holds]);
        if by == 2 {
            let done = |event: &NodeEvent| matches!(event, NodeEvent::LinkDeliveryConfirmed { .. });
            assert_eq!(net.events[0].iter().filter(|event| done(event)).count(), 1);
        }
    }
}

/// The hosts' second key, as after a handshake that says more of who they are.
/// It may come before both ends have the first, or before the peer has given
/// its own; and no message is lost meanwhile.
#[test]
fn a_second_key_follows_the_first() {
    // Who does what, and what then arrives of what is on the way.
    let orders: [&[(usize, u8)]; 6] = [
        &[(0, 7), (1, 7), (0, 8), (1, 8)],
        &[(0, 7), (0, 8), (1, 7), (1, 8)],
        &[(0, 7), (0, 8), (1, 8)],
        &[(1, 7), (0, 7), (1, 8), (0, 8)],
        &[(0, 7), (1, 7), (0, 8), (0, 9), (1, 8), (1, 9)],
        &[
            (0, 1),
            (0, 2),
            (0, 3),
            (0, 4),
            (0, 5),
            (0, 9),
            (1, 1),
            (1, 9),
        ],
    ];
    for order in orders {
        for held in 0..4 {
            let mut net = Net::new();
            let mut said = [Vec::new(), Vec::new()];
            let mut given = [0; 2];
            for (n, (end, secret)) in order.iter().enumerate() {
                given[*end] += 1;
                assert_eq!(net.give(*end, *secret), given[*end]);
                for end in [0, 1] {
                    if net.say(end, &[n as u8]) {
                        said[end].push(vec![n as u8]);
                    }
                }
                while net.way.len() > held {
                    net.arrive(0);
                }
                net.wait(10);
            }
            net.go_on(20_000);
            assert_eq!(net.states(), [Holds; 2], "{order:?} {held}");
            for end in [0, 1] {
                // Which of them it was, never an older one again, and the last.
                let told = net.told_of(end);
                let far = |(key, state): &(u32, HostKeyState)| (*key, *state == Holds);
                assert!(told.is_sorted_by_key(far), "{order:?} {held}: {told:?}");
                assert_eq!(told.last(), Some(&(given[end], Holds)));
            }
            assert!(said[0].len() + said[1].len() > 5);
            assert_eq!([net.messages(1), net.messages(0)], said);
            // All is under the last one, and what is under another is refused.
            let last = net.key(Some(order[order.len() - 1].1));
            net.sent.clear();
            net.datagram(0, b"under the last");
            net.say(1, b"under the last");
            for (from, raw) in net.sent.clone() {
                for secret in [None, Some(7), Some(1)] {
                    let forged = recast(&raw, &last, &net.key(secret));
                    let out = net.hand(from ^ 1, &forged);
                    assert!(is_nobodys_word(&out), "{order:?} {secret:?}");
                }
            }
        }
    }
}

/// Hosts that gave different keys go on under the link's own, and once they
/// agree they go over.
#[test]
fn different_keys_at_the_two_ends_change_nothing() {
    let mut net = Net::new();
    net.give(0, 7);
    net.give(1, 8);
    net.go_on(10_000);
    assert_eq!(net.states(), [Unanswered; 2]);
    for end in [0, 1] {
        net.say(end, b"as before");
        net.settle();
        assert_eq!(net.messages(end ^ 1), [b"as before".to_vec()]);
    }
    net.give(0, 8);
    net.settle();
    assert_eq!(net.states(), [Holds; 2]);
}

/// The same key again is no new one, and one for a link that is not up is
/// refused.
#[test]
fn a_key_is_given_once_and_to_a_link_that_is_up() {
    let mut net = Net::keyed(7);
    let sent = net.sent.len();
    assert_eq!(net.give(0, 7), 1);
    assert_eq!((net.sent.len(), net.states()), (sent, [Holds; 2]));
    let out = net.rig.ends[0].close_link(&net.rig.link);
    net.did(0, out);
    assert!(net.rig.ends[0]
        .set_host_key(&net.rig.link, &[7; 32])
        .is_err());
    assert_eq!(net.rig.ends[0].host_key_state(&net.rig.link), None);
}

/// Who passes packets on can show a sign again, or its own to who sent it, and
/// make up what looks like one. Nothing comes of it but an answer to a true
/// question.
#[test]
fn signs_shown_again_and_made_up_ones_say_nothing_new() {
    let mut net = Net::new();
    net.give(0, 7);
    let first = net.way[0].1.clone();
    // Its own, handed back.
    let out = net.hand(0, &first);
    assert!(is_nobodys_word(&out));
    assert_eq!(net.states()[0], Waiting);
    // One that nobody made: there it stays, and does no harm to the true one.
    let mut junk = first.clone();
    OsRng.fill_bytes(&mut junk[HEADER..]);
    for size in [junk.len(), junk.len() - 1, HEADER + 1, HEADER] {
        let out = net.hand(1, &junk[..size]);
        assert!(is_nobodys_word(&out), "{size}");
    }
    net.give(1, 7);
    net.settle();
    assert_eq!(net.states(), [Holds; 2]);
    // Its own, that waits for a key as the peer's would.
    let mut net = Net::new();
    net.give(0, 7);
    net.settle();
    net.give(1, 7);
    let (_, own) = net.way.pop().unwrap();
    let mut other = Net::new();
    std::mem::swap(&mut other.rig, &mut net.rig);
    let _ = other.hand(1, &own);
    assert_eq!(other.states()[1], Sealing, "the first one's sign, not this");
    // Nor is anything else of its own a word of the peer's.
    other.way.clear();
    other.datagram(1, b"to the peer");
    let (_, own) = other.way.pop().unwrap();
    assert!(is_nobodys_word(&other.hand(1, &own)));
    assert_eq!(other.states()[1], Sealing);
    // Under a key that it has forgotten and is given again it is still its own.
    let mut net = Net::new();
    net.give(0, 1);
    let own = net.way[0].1.clone();
    for secret in 2..=5 {
        net.give(0, secret);
    }
    assert!(is_nobodys_word(&net.hand(0, &own)));
    assert_eq!(net.give(0, 1), 6);
    assert_eq!(net.states()[0], Waiting);
    // Who has only the link's own key can make none that is answered.
    let mut net = Net::new();
    net.give(0, 7);
    net.give(1, 8);
    let (_, sign) = net.way.pop().unwrap();
    let forged = recast(&sign, &net.key(Some(8)), &net.key(None));
    assert!(is_nobodys_word(&net.hand(0, &forged)));
    assert_eq!(net.states()[0], Waiting);
    // All of them again, to both, after the change.
    let mut net = Net::keyed(7);
    let signs: Vec<_> = net.sent.clone();
    net.go_on(2_000);
    let told = [net.told(0), net.told(1)];
    for (_, raw) in &signs {
        for end in [0, 1] {
            let _ = net.hand(end, raw);
        }
    }
    assert_eq!(net.states(), [Holds; 2]);
    assert_eq!([net.told(0), net.told(1)], told);
}

/// A file that is on its way arrives, however long it takes: it was sealed all
/// at once, and its hash came in an advertisement that was taken in time. One
/// that has not gone out yet is sealed anew.
#[test]
fn a_file_arrives_across_the_change() {
    let mut net = Net::new();
    let link = net.rig.link;
    let file = file(2_500_000);
    let (_, out) = net.rig.ends[0]
        .send_resource(&link, &file, None, false)
        .unwrap();
    net.did(0, out);
    for _ in 0..200 {
        net.arrive(0);
    }
    net.give(1, 7);
    net.give(0, 7);
    let mut late = false;
    while !net.way.is_empty() {
        net.arrive(0);
        if net.states() == [Holds; 2] && !late {
            // What was sent before the change now takes two seconds.
            late = true;
            net.wait(2_000);
        }
    }
    net.go_on(5_000);
    let came: Vec<u8> = net.events[1]
        .iter()
        .filter_map(|event| match event {
            NodeEvent::ResourceCompleted { data, .. } => Some(data.clone()),
            _ => None,
        })
        .flatten()
        .collect();
    assert_eq!(came.len(), file.len());
    assert!(came == file);
}

/// One that was built beside the node goes out if it is under a key of the
/// hosts', the newest or not. Under the link's own it does so only as long as
/// there is nothing better.
#[test]
fn a_file_built_before_the_change_is_built_anew() {
    let built = |net: &Net| {
        let params = net.rig.ends[0].resource_send_params(&net.rig.link).unwrap();
        prepare_resource_send(&params, b"a file", None, false, &mut OsRng).unwrap()
    };
    let mut net = Net::new();
    let before = built(&net);
    net.give(0, 7);
    let waiting = built(&net);
    net.give(1, 7);
    net.settle();
    for old in [before, waiting] {
        let refused = net.rig.ends[0].commit_resource_send(old).unwrap_err();
        assert_eq!(refused, ResourceError::LinkStateChanged);
    }
    // One under an older key of the hosts' is as good as one under the newest.
    let (first, first_key) = (built(&net), net.key(Some(7)));
    net.give(0, 8);
    net.give(1, 8);
    net.settle();
    net.go_on(2_000);
    net.sent.clear();
    let (_, out) = net.rig.ends[0].commit_resource_send(first).unwrap();
    net.did(0, out);
    net.settle();
    let parts = net
        .sent
        .iter()
        .filter(|(_, raw)| context(raw) == PacketContext::Resource);
    let parts: Vec<_> = parts.collect();
    assert_eq!(parts.len(), 1);
    assert!(opened(&parts[0].1, &first_key).is_some());
    let done = |event: &NodeEvent| matches!(event, NodeEvent::ResourceCompleted { .. });
    assert_eq!(net.events[1].iter().filter(|event| done(event)).count(), 1);
}

/// A proof is under the key of the hosts', and says which end makes it.
#[test]
fn a_proof_is_made_with_the_hosts_key_and_by_the_peer() {
    let mut net = Net::keyed(7);
    let link = net.rig.link;
    let confirmed = |out: &TickOutput| {
        let done = |event: &&NodeEvent| matches!(event, NodeEvent::LinkDeliveryConfirmed { .. });
        out.events.iter().filter(done).count()
    };
    for end in [0, 1] {
        let node = &mut net.rig.ends[end];
        let (hash, _) = node.send_packet_on_link(&link, b"to be proven").unwrap();
        let of = |net: &Net, end: usize| net.link(end).build_data_proof_packet(&hash).unwrap();
        // By the end that asked for it, for another packet, or changed on the way.
        let own = of(&net, end);
        let truth = of(&net, end ^ 1);
        let mut other = truth.clone();
        *other.last_mut().unwrap() ^= 1;
        for wrong in [&own, &other, &truth[..truth.len() - 1].to_vec()] {
            for _ in 0..20 {
                assert_eq!(confirmed(&net.hand(end, wrong)), 0);
            }
        }
        // However many wrong ones came before it.
        assert_eq!(confirmed(&net.hand(end, &truth)), 1);
    }
    // Nor do they stand in the way of a signed one. Of those only the first few
    // are looked at once there were many wrong ones, whichever packet they name.
    let mut net = Net::new();
    let link = net.rig.link;
    let [truth, other] = [b"to be proven", b"another one!"].map(|said| {
        let sent = net.rig.ends[0].send_packet_on_link(&link, said);
        let hash = sent.unwrap().0;
        net.link(1).build_data_proof_packet(&hash).unwrap()
    });
    let mut wrong = other.clone();
    *wrong.last_mut().unwrap() ^= 1;
    for _ in 0..600 {
        assert_eq!(confirmed(&net.hand(0, &truth[..HEADER + PROOF])), 0);
        assert_eq!(confirmed(&net.hand(0, &wrong)), 0);
    }
    assert_eq!(confirmed(&net.hand(0, &other)), 0);
    assert_eq!(confirmed(&net.hand(0, &truth)), 1);
}

/// What a packet of 400 bytes costs both ends together until its sender has the
/// proof that it came in: signed, and under a key of the hosts'.
#[test]
#[ignore = "a measurement"]
fn how_dear_a_proof_is() {
    let mut keyed = Net::keyed(7);
    keyed.go_on(1_000);
    for (what, mut net) in [("signed", Net::new()), ("sealed", keyed)] {
        let link = net.rig.link;
        let start = std::time::Instant::now();
        let rounds = 3_000;
        for _ in 0..rounds {
            let ends = &mut net.rig.ends;
            let out = ends[0].send_packet_on_link(&link, &[7; 400]).unwrap().1;
            let out = ends[1].handle_packet(InterfaceId(0), &packets(&out)[0]);
            let out = ends[0].handle_packet(InterfaceId(0), &packets(&out)[0]);
            let done = |event: &NodeEvent| event.variant_name() == "LinkDeliveryConfirmed";
            assert!(out.events.iter().any(done));
        }
        std::println!("PROOF {what}: {:?} a packet", start.elapsed() / rounds);
    }
}

/// Every order in which a few hundred things can happen, by chance: messages,
/// datagrams and files both ways, keys, time, losses and packets that overtake
/// others. What the Channel carries comes once and in order, and in the end both
/// hold the last key.
#[test]
fn whatever_happens_on_the_way_no_message_is_lost() {
    let mut most = 0;
    for seed in 0..150u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut dice = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        let mut net = Net::new();
        let lossy = dice(3);
        let mut said = [0u32; 2];
        // Both hosts give the same keys in the same order, each in its own time.
        let mut given = [0u8; 2];
        let keys = 1 + dice(3) as u8;
        for _ in 0..300 {
            let end = dice(2) as usize;
            match dice(20) {
                0..=2 if said[end] < 60 => {
                    let message = said[end].to_be_bytes();
                    said[end] += u32::from(net.say(end, &message));
                }
                3 => net.datagram(end, b"by the way"),
                4 if given[end] < keys => {
                    given[end] += 1;
                    net.give(end, given[end]);
                }
                5..=6 => net.wait(1 + dice(400)),
                _ if net.way.is_empty() => {}
                7 if lossy > 0 => {
                    let at = dice(net.way.len() as u64) as usize;
                    net.way.remove(at);
                }
                8..=9 => net.arrive(dice(net.way.len() as u64) as usize),
                _ => net.arrive(0),
            }
        }
        for end in [0, 1] {
            while given[end] < keys {
                given[end] += 1;
                net.give(end, given[end]);
            }
        }
        net.go_on(60_000);
        for end in [0, 1] {
            assert_eq!(net.link(end).state(), LinkState::Active, "seed {seed}");
            let all: Vec<_> = (0..said[end ^ 1])
                .map(|n| n.to_be_bytes().to_vec())
                .collect();
            assert_eq!(net.messages(end), all, "seed {seed}");
        }
        assert_eq!(net.states(), [Holds; 2], "seed {seed}");
        most = most.max(net.signs());
        // And under the last one.
        net.sent.clear();
        net.say(0, b"the last");
        let (own, last) = (net.key(None), net.key(Some(keys)));
        assert!(opened(&net.sent[0].1, &last).is_some());
        let out = net.hand(1, &recast(&net.sent[0].1.clone(), &last, &own));
        assert!(is_nobodys_word(&out), "seed {seed}");
    }
    assert!(most < 80, "{most} signs");
}
