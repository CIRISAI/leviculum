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
use crate::link::{LinkError, LinkState};
use crate::node::{NodeEvent, RequestPolicy, SendError};
use crate::packet::{Packet, PacketContext, PacketType};
use crate::resource::{prepare_resource_send, ResourceError, ResourceStrategy};
use crate::traits::Clock;
use crate::transport::{InterfaceId, TickOutput};

/// Bytes of a packet before its payload.
const HEADER: usize = 19;
const PROOF: usize = 16 + 32;

/// All that both ends say is under a key of the hosts'.
const HOLDS: [Option<HostKeyState>; 2] = [Some(Holds); 2];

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
        assert_eq!(net.states(), HOLDS);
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

    /// The host at that end has the hosts' key of that number. Whether the link
    /// had it not yet.
    fn give(&mut self, end: usize, number: u8) -> bool {
        self.try_give(end, u32::from(number), number).unwrap()
    }

    fn try_give(&mut self, end: usize, number: u32, secret: u8) -> Result<bool, LinkError> {
        let node = &mut self.rig.ends[end];
        let (is_new, out) = node.set_host_key(&self.rig.link, number, &[secret; 32])?;
        self.did(end, out);
        Ok(is_new)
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

    /// Which key an end is under, and how far it has got with that.
    fn under(&self, end: usize) -> Option<(u32, HostKeyState)> {
        self.rig.ends[end].host_key_state(&self.rig.link)
    }

    fn states(&self) -> [Option<HostKeyState>; 2] {
        [0, 1].map(|end| self.under(end).map(|(_, state)| state))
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

    fn datagrams(&self, end: usize) -> Vec<Vec<u8>> {
        let datagrams = self.events[end].iter().filter_map(|event| match event {
            NodeEvent::LinkDatagramReceived { data, .. } => Some(data.clone()),
            _ => None,
        });
        datagrams.collect()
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

    /// What is sealed under the link's own key, or under that and the hosts' of
    /// that number.
    fn key(&self, number: Option<u8>) -> [u8; TOKEN_KEY_SIZE] {
        let own = *self.link(0).link_key().unwrap();
        let Some(number) = number else { return own };
        let mut key = [0; TOKEN_KEY_SIZE];
        derive_key(
            &[&[number; 32][..], &own].concat(),
            Some(self.rig.link.as_bytes()),
            Some(
                b"leviculum link packets, link key and host key\0\0\0"
                    .iter()
                    .chain([&number])
                    .copied()
                    .collect::<Vec<_>>()
                    .as_slice(),
            ),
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

/// A packet of that kind that says this under that key, as somebody makes it who
/// has the key.
fn made(kind: &[u8], said: &[u8], key: &[u8; TOKEN_KEY_SIZE]) -> Vec<u8> {
    let mut iv = [0; 16];
    OsRng.fill_bytes(&mut iv);
    let mut token = vec![0; token_len(said.len())];
    encrypt_token(key, &iv, said, &mut token).unwrap();
    [&kind[..HEADER], &token].concat()
}

/// What a packet says under another key.
fn recast(raw: &[u8], from: &[u8; TOKEN_KEY_SIZE], to: &[u8; TOKEN_KEY_SIZE]) -> Vec<u8> {
    made(raw, &opened(raw, from).unwrap(), to)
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
        assert_eq!(net.states(), [None; 2]);
        net.give(first, 7);
        if !crossing {
            net.settle();
        }
        assert_eq!(net.under(first), Some((7, Waiting)));
        net.give(first ^ 1, 7);
        net.settle();
        assert_eq!(net.states(), HOLDS, "{first} {crossing}");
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
    // The proof for a file as the reference says it, and which one gets lost.
    let mut in_the_clear = Vec::new();
    let mut lost = [2, 5].into_iter().peekable();
    let mut files = 0;
    // Everything on the way arrives, and before each its forgery.
    let mut meet = |net: &mut Net| {
        while let Some((from, raw)) = net.way.first().cloned() {
            let kind = context(&raw);
            seen.insert(kind.to_byte());
            // What the reference says in the clear is nobody's word either.
            if matches!(
                kind,
                PacketContext::ResourcePrf | PacketContext::CacheRequest
            ) {
                let link = net.link(from);
                let said = opened(&raw, &key).unwrap();
                let clear = if kind == PacketContext::CacheRequest {
                    let of = crate::packet::packet_hash(&in_the_clear);
                    link.build_raw_data_packet(&of, kind)
                } else {
                    link.build_proof_packet_with_context(&said, kind)
                };
                let clear = clear.unwrap();
                assert!(is_nobodys_word(&net.hand(from ^ 1, &clear)), "{kind:?}");
                if kind == PacketContext::ResourcePrf {
                    assert_eq!(said.len(), 64);
                    in_the_clear = clear;
                    files += 1;
                    if lost.next_if_eq(&files).is_some() {
                        net.way.remove(0);
                        continue;
                    }
                }
            }
            let forged = if is_proof(&raw) {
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
            } else if matches!(kind, PacketContext::Resource | PacketContext::Keepalive) {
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
        // Two files, and of the second one the proof gets lost and is asked for.
        for _ in 0..2 {
            let node = &mut net.rig.ends[end];
            let (_, out) = node.send_resource(&link, &file, None, false).unwrap();
            net.did(end, out);
            meet(&mut net);
            for _ in 0..300 {
                net.wait(50);
                meet(&mut net);
            }
        }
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
            ("ResourceCompleted", 4),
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
    let all = "00 01 02 03 04 05 06 07 08 09 0a 0e f0 fa fb fc";
    assert_eq!(kinds.join(" "), all, "every kind of packet but signs");
}

/// What the peer sent before it had the key may come after what it sent then.
/// It is taken for a second, or for a round trip if that is longer, but no more
/// than ten seconds whatever the peer says of the round trip. And then no more. A
/// node that does without the link's own key takes nothing under that, and what is
/// under an older one of the hosts' as any other does.
#[test]
fn what_was_on_its_way_is_taken_for_a_second() {
    for (alone, first, rtt_ms, late_ms, taken) in [
        (false, None, 40, 950, true),
        (false, None, 40, 1_050, false),
        (false, None, 3_000, 2_950, true),
        (false, None, 3_000, 3_050, false),
        (false, None, 3_600_000, 9_950, true),
        (false, None, 3_600_000, 10_050, false),
        (true, None, 40, 0, false),
        (true, Some(6), 40, 950, true),
        (true, Some(6), 40, 1_050, false),
    ] {
        let mut net = first.map_or_else(Net::new, Net::keyed);
        for node in &mut net.rig.ends {
            let link = node.links.get_mut(&net.rig.link).unwrap();
            link.set_rtt_ms(rtt_ms);
        }
        net.rig.ends[1].links_need_host_key = alone;
        net.datagram(0, b"late");
        net.say(0, b"late too");
        let held: Vec<_> = net.way.drain(..).collect();
        net.give(0, 7);
        net.give(1, 7);
        net.settle();
        assert_eq!(net.states(), HOLDS);
        net.datagram(0, b"in time");
        net.settle();
        if late_ms > 0 {
            net.wait(late_ms);
        }
        net.way.clear();
        net.way.extend(held.iter().cloned());
        net.arrive(0);
        net.arrive(0);
        // Once, whatever IV it has the next time.
        let before = net.key(first);
        let again = recast(&held[0].1, &before, &before);
        assert!(is_nobodys_word(&net.hand(1, &again)));
        let what = format!("{alone} {first:?} {rtt_ms} {late_ms}");
        let came = &[&b"in time"[..], b"late"][..1 + usize::from(taken)];
        assert_eq!(net.datagrams(1), came, "{what}");
        assert_eq!(net.messages(1).len(), usize::from(taken), "{what}");
        if rtt_ms < 10_000 {
            // A message is sealed anew when it is repeated.
            net.go_on(500 * rtt_ms);
            assert_eq!(net.messages(1), [b"late too".to_vec()]);
            assert_eq!(net.datagrams(1), came);
        }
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
    assert_eq!(net.states()[1], Some(Holds));
    net.wait(2_900);
    net.way = vec![late, sign];
    net.arrive(0);
    assert_eq!(net.datagrams(1), [&b"under the new one"[..], b"late"]);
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
    assert_eq!(net.states(), [Some(Waiting), None]);
    assert_eq!(net.told(0), []);
    go_on(&mut net, 1_000);
    assert_eq!(net.states()[0], Some(Unanswered));
    assert_eq!(net.told(0), [Unanswered]);
    // Then it says so ever less often, but at least every six minutes.
    go_on(&mut net, 100_000);
    assert_eq!((net.signs(), net.told(0).len()), (8, 1));
    for (minutes, signs) in [(12, 11), (30, 16)] {
        for _ in 0..60 * minutes {
            net.settle();
            net.wait(1_000);
        }
        assert_eq!((net.signs(), net.told(0).len()), (signs, 1));
    }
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
    assert_eq!(net.states(), HOLDS);
    assert_eq!(net.told(0), [Unanswered, Holds]);
    go_on(&mut net, 5_000);
}

/// An end asks again when an answer should have been there for a while, and its
/// node wants to be woken up for that and not only when something else is due.
/// It is the peer who says how long a round trip is, so that does not count for
/// more than half a minute.
#[test]
fn an_end_asks_again_after_four_round_trips() {
    for (rtt_ms, pause_ms) in [(40, 500), (137, 548), (3_000, 12_000), (3_600_000, 30_000)] {
        let mut net = Net::new();
        let node = &mut net.rig.ends[0];
        let link = node.links.get_mut(&net.rig.link).unwrap();
        link.set_rtt_ms(rtt_ms);
        let begins = node.transport().clock().now_ms();
        let _ = node.set_host_key(&net.rig.link, 7, &[7; 32]).unwrap();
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

/// One host may give key after key while the other gives none. The peer may have
/// gone over to any of them, so an end gives none up for another: it takes three,
/// and says so when it takes no more. Once the peer shows one of them there is
/// room again.
#[test]
fn a_key_that_the_peer_may_have_is_not_given_up() {
    use LinkError::{HostKeyNumberTaken, TooManyHostKeys};
    for shown in 1..=3 {
        let mut net = Net::new();
        for number in 1..=3 {
            assert!(net.give(0, number));
        }
        for (number, secret, why) in [
            (4, 4, TooManyHostKeys),
            (0, 4, TooManyHostKeys),
            (2, 4, HostKeyNumberTaken),
        ] {
            assert_eq!(net.try_give(0, number, secret), Err(why));
        }
        net.way.clear();
        for end in [0, 1] {
            net.datagram(end, b"it goes on");
            net.settle();
            assert_eq!(net.datagrams(end ^ 1), [b"it goes on"]);
        }
        assert_eq!(net.under(0), Some((3, Waiting)));
        net.give(1, shown);
        net.settle();
        assert_eq!(
            [0, 1].map(|end| net.under(end)),
            [Some((shown.into(), Holds)); 2]
        );
        assert_eq!(net.told_of(0).last(), Some(&(shown.into(), Holds)));
        // What is older is still taken for a second.
        net.wait(990);
        assert_eq!(net.try_give(0, 4, 4), Err(TooManyHostKeys));
        net.wait(20);
        for number in 4..4 + shown {
            assert!(net.give(0, number), "{shown} {number}");
        }
        let another = 4 + shown;
        assert_eq!(
            net.try_give(0, another.into(), another),
            Err(TooManyHostKeys)
        );
        let last = another - 1;
        net.give(1, last);
        net.settle();
        assert_eq!(
            [0, 1].map(|end| net.under(end)),
            [Some((last.into(), Holds)); 2]
        );
    }
}

/// Each host has a newer key than the one that both have. An end asks for all
/// that it has heard nothing of, so they meet at that one even if none of the
/// first signs arrives.
#[test]
fn two_ends_meet_at_the_newest_key_that_both_have() {
    let mut net = Net::new();
    for (end, number) in [(0, 1), (1, 1), (0, 3), (1, 2)] {
        net.give(end, number);
    }
    net.way.clear();
    net.go_on(5_000);
    let common = net.key(Some(1));
    for end in [0, 1] {
        net.datagram(end, b"under which?");
        let (_, raw) = net.way.last().unwrap();
        assert!(opened(raw, &common).is_some(), "end {end}");
        net.settle();
    }
}

/// A link knows few keys at once, and what goes first is the oldest, the link's
/// own before any. A key that is older than all that are left has no effect
/// then, as when its place was still to be seen. The peer refuses what is under
/// it.
#[test]
fn a_key_older_than_all_that_are_left_does_not_come_back() {
    let mut net = Net::new();
    for number in 1..=6 {
        for end in [0, 1] {
            assert!(net.give(end, number));
        }
        net.go_on(1_500);
        for old in 1..number {
            for end in [0, 1] {
                assert!(!net.give(end, old), "{old} after {number}");
            }
        }
        net.go_on(1_500);
        for end in [0, 1] {
            assert_eq!(net.under(end), Some((number.into(), Holds)));
        }
    }
}

/// Of the keys that one end has asked for in vain the peer gets an older one
/// late, and both words about that get lost. The pause until the next is as short
/// as after any new key, not what it had grown to.
#[test]
fn a_late_common_key_is_asked_for_as_soon_as_a_new_one() {
    let mut net = Net::new();
    for (end, number) in [(0, 3), (1, 2)] {
        net.give(end, number);
    }
    net.go_on(600_000);
    assert_eq!(net.states(), [Some(Unanswered); 2]);
    for end in [0, 1] {
        net.give(end, 1);
    }
    net.way.clear();
    net.go_on(2_000);
    for end in [0, 1] {
        assert_eq!(net.under(end), Some((1, Holds)));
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
            assert_eq!(net.states(), HOLDS, "{first} {lost:06b}");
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
        assert_eq!(net.states(), [Some(Waiting), Some(Sealing)]);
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
        assert_eq!(net.states()[0], Some(Holds), "{by}");
        assert_eq!(net.told(0), [Holds]);
        if by == 2 {
            let done = |event: &NodeEvent| matches!(event, NodeEvent::LinkDeliveryConfirmed { .. });
            assert_eq!(net.events[0].iter().filter(|event| done(event)).count(), 1);
        }
    }
}

/// The hosts' second key, as after a handshake that says more of who they are.
/// It may come before both ends have the first, before the peer has given its
/// own, or before the first one: which is newer says the number. And no message
/// is lost meanwhile.
#[test]
fn a_second_key_follows_the_first() {
    // Who gives which, and what then arrives of what is on the way.
    let orders: [&[(usize, u8)]; 10] = [
        &[(0, 7), (1, 7), (0, 8), (1, 8)],
        &[(0, 7), (0, 8), (1, 7), (1, 8)],
        &[(0, 7), (0, 8), (1, 8)],
        &[(1, 7), (0, 7), (1, 8), (0, 8)],
        &[(0, 7), (1, 7), (0, 8), (0, 9), (1, 8), (1, 9)],
        &[(0, 1), (0, 2), (0, 9), (1, 1), (1, 9)],
        // The other way round at the other end.
        &[(0, 8), (1, 7), (0, 7), (1, 8)],
        &[(1, 8), (1, 7), (0, 7), (0, 8)],
        &[(0, 9), (1, 7), (0, 8), (1, 9), (0, 7), (1, 8)],
        &[(1, 9), (0, 1), (1, 2), (0, 2), (1, 1), (0, 9)],
    ];
    for order in orders {
        for held in 0..4 {
            let mut net = Net::new();
            let mut said = [Vec::new(), Vec::new()];
            for (n, (end, number)) in order.iter().enumerate() {
                net.give(*end, *number);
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
            assert_eq!(net.states(), HOLDS, "{order:?} {held}");
            let last = order.iter().map(|(_, number)| *number).max().unwrap();
            for end in [0, 1] {
                // Which of them it was, never an older one again, and the last.
                let told = net.told_of(end);
                let far = |(key, state): &(u32, HostKeyState)| (*key, *state == Holds);
                assert!(told.is_sorted_by_key(far), "{order:?} {held}: {told:?}");
                assert_eq!(told.last(), Some(&(last.into(), Holds)));
                assert_eq!(net.under(end), Some((last.into(), Holds)));
            }
            assert!(said[0].len() + said[1].len() > 5);
            assert_eq!([net.messages(1), net.messages(0)], said);
            // All is under the last one, and what is under another is refused.
            let key = net.key(Some(last));
            net.sent.clear();
            net.datagram(0, b"under the last");
            net.say(1, b"under the last");
            for (from, raw) in net.sent.clone() {
                for number in [None, Some(7), Some(1)] {
                    let forged = recast(&raw, &key, &net.key(number));
                    let out = net.hand(from ^ 1, &forged);
                    assert!(is_nobodys_word(&out), "{order:?} {number:?}");
                }
            }
        }
    }
}

/// Hosts that gave different keys, or the same one under different numbers, go on
/// under the link's own. Once they agree they go over.
#[test]
fn different_keys_at_the_two_ends_change_nothing() {
    for (number, secret) in [(8, 8), (7, 8), (8, 7)] {
        let mut net = Net::new();
        net.give(0, 7);
        net.try_give(1, number, secret).unwrap();
        net.go_on(10_000);
        assert_eq!(net.states(), [Some(Unanswered); 2]);
        for end in [0, 1] {
            net.say(end, b"as before");
            net.settle();
            assert_eq!(net.messages(end ^ 1), [b"as before".to_vec()]);
        }
        for end in [0, 1] {
            net.give(end, 9);
        }
        net.settle();
        assert_eq!(net.states(), HOLDS);
    }
}

/// The same key again is no new one. If the peer has not shown it, it is asked at
/// once and not only when the next sign is due. Else nothing comes of it, nor of
/// an older one than the link is under. Under a number there is one key, and a
/// link that is not up takes none.
#[test]
fn a_key_given_again_is_asked_for_again() {
    let mut net = Net::new();
    net.give(0, 7);
    net.go_on(100_000);
    let signs = net.signs();
    assert_eq!(net.under(0), Some((7, Unanswered)));
    assert!(!net.give(0, 7));
    assert_eq!((net.signs(), net.under(0)), (signs + 1, Some((7, Waiting))));
    net.go_on(8_000);
    assert_eq!((net.signs(), net.told(0)), (signs + 5, vec![Unanswered; 2]));
    net.give(1, 7);
    net.settle();
    assert_eq!(net.states(), HOLDS);
    let (sent, told) = (net.sent.len(), net.told(0));
    for number in [7, 6] {
        assert!(!net.give(0, number));
    }
    assert_eq!((net.sent.len(), net.under(0)), (sent, Some((7, Holds))));
    net.go_on(100_000);
    assert_eq!((net.signs(), net.told(0)), (signs + 7, told));
    let taken = net.try_give(0, 7, 6);
    assert_eq!(taken, Err(LinkError::HostKeyNumberTaken));
    let out = net.rig.ends[0].close_link(&net.rig.link);
    net.did(0, out);
    assert!(net.try_give(0, 8, 8).is_err());
    assert_eq!(net.under(0), None);
}

/// Whoever passes the packets on can hold back all that says that an end has the
/// key, and let the rest through. The link goes on, and the hosts hear that
/// something is wrong. And as soon as he stops, however long it was, the link goes
/// over by itself.
#[test]
fn who_holds_the_signs_back_only_puts_the_key_off() {
    fn pass(net: &mut Net, signs: bool, seconds: u64) {
        for _ in 0..seconds {
            while let Some((_, raw)) = net.way.first() {
                if signs || context(raw) != PacketContext::LinkKey {
                    net.arrive(0);
                } else {
                    net.way.remove(0);
                }
            }
            net.wait(1_000);
        }
    }
    for minutes in [1, 10, 90] {
        let mut net = Net::new();
        for end in [0, 1] {
            net.give(end, 7);
        }
        pass(&mut net, false, 60 * minutes);
        assert_eq!(net.states(), [Some(Unanswered); 2]);
        assert_eq!([net.told(0), net.told(1)], [[Unanswered]; 2]);
        net.say(0, b"it goes on");
        pass(&mut net, false, 1);
        assert_eq!(net.messages(1), [b"it goes on"]);
        pass(&mut net, true, 361);
        assert_eq!(net.states(), HOLDS, "{minutes}");
    }
}

/// Or he holds back whatever one of them says under the key. That one seals under
/// it, for it knows that the other has it, but never sees the other do so.
#[test]
fn an_end_hears_that_the_peer_does_not_go_over() {
    let mut net = Net::new();
    net.give(0, 7);
    net.settle();
    net.give(1, 7);
    assert_eq!(net.states(), [Some(Waiting), Some(Sealing)]);
    for _ in 0..200 {
        while let Some((from, _)) = net.way.first() {
            if *from == 0 {
                net.arrive(0);
            } else {
                net.way.remove(0);
            }
        }
        net.wait(50);
    }
    assert_eq!(net.states(), [Some(Unanswered); 2]);
    assert_eq!(net.told(1), [Sealing, Unanswered]);
    net.go_on(20_000);
    assert_eq!(net.states(), HOLDS);
    assert_eq!(net.told(1), [Sealing, Unanswered, Holds]);
}

/// Who has the link's own key can send messages in the peer's name, also some that
/// are not due yet. Those wait, and would be handed on when the hosts have given
/// their key, as if they were under that. A node that does without the link's own
/// key drops them then. It has not told the peer that they are here, also of the
/// true ones, and so the peer says those again.
#[test]
fn nothing_waits_under_the_links_own_key_for_the_hosts() {
    for alone in [false, true] {
        let mut net = Net::new();
        net.rig.ends[1].links_need_host_key = alone;
        let own = net.key(None);
        let true_ones = [b"one", b"two", b"six"];
        for message in true_ones {
            assert!(net.say(0, message));
        }
        // The first gets lost, and there are others in the place of the rest.
        let sent: Vec<_> = net.way.drain(..).collect();
        let mut proven = 0;
        for (_, raw) in &sent[1..] {
            let mut said = opened(raw, &own).unwrap();
            *said.last_mut().unwrap() ^= 1;
            proven += packets(&net.hand(1, &made(raw, &said, &own))).len();
        }
        assert_eq!(proven, if alone { 0 } else { 2 });
        for end in [0, 1] {
            net.give(end, 7);
        }
        net.go_on(5_000);
        assert_eq!(net.states(), HOLDS);
        let came = net.messages(1);
        assert_eq!((came.len(), came == true_ones), (3, alone));
    }
}

/// As long as the hosts have not given their key, all that comes late or out of
/// order at such a node is handed on once and in order. It is proven once nothing
/// is missing before it, whether its host has room for it or not.
#[test]
fn what_waits_under_the_links_own_key_is_proven_once_it_is_its_turn() {
    for full in [false, true] {
        let mut net = Net::new();
        net.rig.ends[1].links_need_host_key = true;
        let link = net.rig.link;
        let said = [b"one", b"two", b"six"];
        for message in said {
            assert!(net.say(0, message));
        }
        let sent: Vec<_> = net.way.drain(..).map(|(_, raw)| raw).collect();
        let proven = |net: &mut Net, out: TickOutput| {
            let proofs = packets(&out).len();
            net.did(1, out);
            proofs
        };
        if full {
            net.rig.ends[1].set_channel_delivery_budget(Some(0));
        }
        // Each comes twice, but for the last.
        for (at, proofs) in [(2, 0), (2, 0), (1, 0), (0, 3), (1, 1), (0, 1)] {
            let out = net.hand(1, &sent[at]);
            assert_eq!(proven(&mut net, out), proofs, "{at} {full}");
        }
        if full {
            assert!(net.messages(1).is_empty());
            net.rig.ends[1].set_channel_delivery_budget(None);
            let out = net.rig.ends[1].handle_timeout();
            assert_eq!(proven(&mut net, out), 0);
        }
        net.settle();
        assert_eq!(net.messages(1), said);
        let waits = |net: &Net| net.link(0).channel().unwrap().outstanding();
        assert_eq!(waits(&net), 0);
        // What was proven is not dropped at the change.
        for end in [0, 1] {
            net.give(end, 7);
        }
        net.settle();
        // And what waits under the hosts' key is proven when it comes.
        for message in [b"ten", b"non"] {
            net.wait(50);
            assert!(net.say(0, message));
        }
        for at in [1, 0] {
            let (_, raw) = net.way.remove(at);
            let out = net.hand(1, &raw);
            assert_eq!(proven(&mut net, out), 1);
        }
        net.settle();
        assert_eq!(net.messages(1).len(), 5);
        assert_eq!(
            net.rig.ends[1].link(&link).unwrap().state(),
            LinkState::Active
        );
    }
}

/// A host that is slow for a while does not cost it the link either (748). What
/// it has yet to take is proven as soon as nothing is missing before it, however
/// long the host takes: the peer gives up after a few tries.
#[test]
fn a_slow_host_does_not_cost_the_link_that_has_no_key_yet() {
    let mut net = Net::new();
    net.rig.ends[1].links_need_host_key = true;
    net.rig.ends[1].set_channel_delivery_budget(Some(0));
    let said = [b"one", b"two", b"six"];
    for message in said {
        assert!(net.say(0, message));
    }
    // The first gets lost at first.
    net.way.remove(0);
    net.go_on(60_000);
    assert_eq!(net.link(0).state(), LinkState::Active);
    assert_eq!(net.link(0).channel().unwrap().outstanding(), 0);
    assert!(net.messages(1).is_empty());
    for end in [0, 1] {
        net.give(end, 7);
    }
    net.go_on(2_000);
    net.rig.ends[1].set_channel_delivery_budget(None);
    net.go_on(2_000);
    assert_eq!(net.messages(1), said);
}

/// Or a datagram with a number so high that all of the peer's look late from then
/// on. Not those under a key of the hosts'.
#[test]
fn a_number_far_ahead_does_not_silence_the_peer_for_ever() {
    let mut net = Net::new();
    let own = net.key(None);
    net.datagram(0, b"one");
    let (_, raw) = net.way.pop().unwrap();
    let mut said = opened(&raw, &own).unwrap();
    said[..4].copy_from_slice(&(1u32 << 30).to_be_bytes());
    let out = net.hand(1, &made(&raw, &said, &own));
    net.did(1, out);
    net.datagram(0, b"two");
    net.settle();
    assert_eq!(net.datagrams(1), [b"one"], "in the peer's name");
    for (number, message) in [(7, b"six"), (8, b"ten")] {
        for end in [0, 1] {
            net.give(end, number);
        }
        net.settle();
        net.datagram(0, message);
        let (_, raw) = net.way[0].clone();
        net.settle();
        // Once, whatever IV it has the next time.
        let key = net.key(Some(number));
        assert!(is_nobodys_word(&net.hand(1, &recast(&raw, &key, &key))));
    }
    assert_eq!(net.datagrams(1), [b"one", b"six", b"ten"]);
}

/// The proof that a file came in can get lost. Its sender asks for it and hears it
/// again: in the clear on a link that is under its own key, as the reference does,
/// and sealed under one of the hosts'. The link may go over in between.
#[test]
fn a_lost_proof_of_a_file_is_asked_for() {
    use PacketContext::{CacheRequest, ResourcePrf};
    // The hosts have the key before the file, once its proof is lost, or not.
    for when in 0..3 {
        let mut net = if when == 0 { Net::keyed(7) } else { Net::new() };
        let link = net.rig.link;
        net.sent.clear();
        let node = &mut net.rig.ends[0];
        let (_, out) = node.send_resource(&link, b"a file", None, false).unwrap();
        net.did(0, out);
        while let Some((_, raw)) = net.way.first() {
            if context(raw) == ResourcePrf {
                net.way.remove(0);
            } else {
                net.arrive(0);
            }
        }
        let done = |net: &Net| {
            let done = |event: &&NodeEvent| event.variant_name() == "ResourceCompleted";
            [0, 1].map(|end| net.events[end].iter().filter(done).count())
        };
        assert_eq!(done(&net), [0, 1]);
        if when == 1 {
            net.give(0, 7);
            net.give(1, 7);
            net.settle();
        }
        net.go_on(30_000);
        assert_eq!(done(&net), [1, 1]);
        let key = net.key(Some(7));
        for (kind, clear) in [(CacheRequest, HEADER + 32), (ResourcePrf, HEADER + 64)] {
            let sent = net.sent.iter().filter(|(_, raw)| context(raw) == kind);
            let sealed: Vec<_> = sent.map(|(_, raw)| opened(raw, &key).is_some()).collect();
            let first = net
                .sent
                .iter()
                .find(|(_, raw)| context(raw) == kind)
                .unwrap();
            assert_eq!(first.1.len() == clear, !sealed[0]);
            let expected: &[bool] = match (when, kind) {
                (0, CacheRequest) | (1, CacheRequest) => &[true],
                (0, _) => &[true, true],
                (1, _) => &[false, true],
                (_, CacheRequest) => &[false],
                _ => &[false, false],
            };
            assert_eq!(sealed, expected, "{when} {kind:?}");
        }
    }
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
    assert_eq!(net.states()[0], Some(Waiting));
    // One that nobody made: there it stays, and does no harm to the true one.
    let mut junk = first.clone();
    OsRng.fill_bytes(&mut junk[HEADER..]);
    for size in [junk.len(), junk.len() - 1, HEADER + 1, HEADER] {
        let out = net.hand(1, &junk[..size]);
        assert!(is_nobodys_word(&out), "{size}");
    }
    net.give(1, 7);
    net.settle();
    assert_eq!(net.states(), HOLDS);
    // Its own, that waits for a key as the peer's would.
    let mut net = Net::new();
    net.give(0, 7);
    net.settle();
    net.give(1, 7);
    let (_, own) = net.way.pop().unwrap();
    let mut other = Net::new();
    std::mem::swap(&mut other.rig, &mut net.rig);
    let _ = other.hand(1, &own);
    let sealing = Some(Sealing);
    assert_eq!(other.states()[1], sealing, "the first one's sign, not this");
    // Nor is anything else of its own a word of the peer's.
    other.way.clear();
    other.datagram(1, b"to the peer");
    let (_, own) = other.way.pop().unwrap();
    assert!(is_nobodys_word(&other.hand(1, &own)));
    assert_eq!(other.states()[1], sealing);
    // Who has only the link's own key can make none that is answered.
    let mut net = Net::new();
    net.give(0, 7);
    net.give(1, 8);
    let (_, sign) = net.way.pop().unwrap();
    let forged = recast(&sign, &net.key(Some(8)), &net.key(None));
    assert!(is_nobodys_word(&net.hand(0, &forged)));
    assert_eq!(net.states()[0], Some(Waiting));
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
    assert_eq!(net.states(), HOLDS);
    assert_eq!([net.told(0), net.told(1)], told);
}

/// A file that is on its way arrives, however long it takes: it was sealed all
/// at once, and its hash came in an advertisement that was taken in time. Not so
/// at a node that does without the link's own key: whoever has that could have
/// begun it. Its sender hears that, and can send it again at once.
#[test]
fn a_file_arrives_across_the_change() {
    for alone in [false, true] {
        let mut net = Net::new();
        net.rig.ends[1].links_need_host_key = alone;
        let link = net.rig.link;
        let file = file(2_500_000);
        let send = |net: &mut Net| {
            let node = &mut net.rig.ends[0];
            let (_, out) = node.send_resource(&link, &file, None, false).unwrap();
            net.did(0, out);
        };
        send(&mut net);
        for _ in 0..200 {
            net.arrive(0);
        }
        net.give(1, 7);
        net.give(0, 7);
        let mut late = false;
        while !net.way.is_empty() {
            net.arrive(0);
            if net.states() == HOLDS && !late {
                // What was sent before the change now takes two seconds.
                late = true;
                net.wait(2_000);
            }
        }
        net.go_on(5_000);
        // In pieces of a megabyte.
        let came = |net: &Net| {
            let events = net.events[1].iter();
            let files = events.filter_map(|event| match event {
                NodeEvent::ResourceCompleted { data, .. } => Some(&data[..]),
                _ => None,
            });
            files.collect::<Vec<_>>().concat()
        };
        assert!(late);
        let before = if alone { Vec::new() } else { file.clone() };
        assert!(came(&net) == before);
        let refused = net.events[0].iter().any(|event| {
            let NodeEvent::ResourceFailed { error, .. } = event else {
                return false;
            };
            assert_eq!(*error, ResourceError::RejectedByRemote);
            true
        });
        assert_eq!(refused, alone);
        send(&mut net);
        net.go_on(5_000);
        assert!(came(&net) == [before, file.clone()].concat());
    }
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
        for wrong in [&own[..], &truth[..truth.len() - 1]] {
            assert_eq!(confirmed(&net.hand(end, wrong)), 0);
        }
        for n in 1..=600u32 {
            let mut wrong = truth.clone();
            let end_of = wrong.last_chunk_mut().unwrap();
            *end_of = (u32::from_be_bytes(*end_of) ^ n).to_be_bytes();
            assert_eq!(confirmed(&net.hand(end, &wrong)), 0);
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
    for n in 1..=600u32 {
        for (of, len) in [(&truth, HEADER + PROOF), (&other, other.len())] {
            let mut wrong = of[..len].to_vec();
            let end_of = wrong.last_chunk_mut().unwrap();
            *end_of = (u32::from_be_bytes(*end_of) ^ n).to_be_bytes();
            assert_eq!(confirmed(&net.hand(0, &wrong)), 0);
        }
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
/// datagrams both ways, up to six keys, some of them given again, time, a host that
/// is slow, losses, packets that overtake others and some that come again. What the
/// Channel carries comes once and in order, and in the end both hold the last key
/// that both have.
#[test]
fn whatever_happens_on_the_way_no_message_is_lost() {
    let mut most = 0;
    for seed in 0..300u64 {
        let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
        let mut dice = |below: u64| {
            state ^= state << 13;
            state ^= state >> 7;
            state ^= state << 17;
            state % below
        };
        let mut net = Net::new();
        let alone = dice(3) == 0;
        let lossy = dice(3);
        let mut said = [0u32; 2];
        // Both hosts give the same keys, each in its own time. Up to three come in
        // any order, and either end may have a newer one that the other never gets.
        // More than a link knows at once come nearly in order.
        let keys = 1 + dice(6) as u8;
        let has_more = dice(4) as u8;
        let mut left = [1, 2].map(|end| {
            let mut left: Vec<u8> = (1..=keys).rev().collect();
            if keys < 3 && has_more & end != 0 {
                left.push(keys + end);
            }
            for n in (1..left.len()).rev() {
                let far = if keys > 3 { 1 } else { n as u64 };
                left.swap(n, n - dice(far + 1) as usize);
            }
            left
        });
        let mut had = [vec![], vec![]];
        for node in &mut net.rig.ends {
            node.links_need_host_key = alone;
        }
        for _ in 0..300 {
            let end = dice(2) as usize;
            match dice(24) {
                0..=2 if said[end] < 60 => {
                    let message = said[end].to_be_bytes();
                    said[end] += u32::from(net.say(end, &message));
                }
                3 => net.datagram(end, b"by the way"),
                4 => {
                    if let Some(number) = left[end].pop() {
                        match net.try_give(end, number.into(), number) {
                            // The peer has to show one of the others first.
                            Err(LinkError::TooManyHostKeys) => left[end].push(number),
                            is_new => {
                                let is_old = net.under(end).unwrap().0 > number.into();
                                assert!(is_new.unwrap() || is_old, "seed {seed}");
                                had[end].push(number);
                            }
                        }
                    }
                }
                5..=6 => {
                    // Nothing is on the way for long, or the Channel gives up.
                    while net.way.len() > 3 {
                        net.arrive(0);
                    }
                    net.wait(1 + dice(400));
                }
                20 if !had[end].is_empty() => {
                    let number = had[end][dice(had[end].len() as u64) as usize];
                    assert!(!net.give(end, number), "seed {seed}");
                }
                21 if !net.sent.is_empty() => {
                    let (from, raw) = &net.sent[dice(net.sent.len() as u64) as usize];
                    net.way.push((*from, raw.clone()));
                }
                22..=23 => {
                    let room = (dice(2) == 0).then_some(0);
                    net.rig.ends[end].set_channel_delivery_budget(room);
                }
                _ if net.way.is_empty() => {}
                7 if lossy > 0 => {
                    let at = dice(net.way.len() as u64) as usize;
                    net.way.remove(at);
                }
                8..=9 => net.arrive(dice(net.way.len() as u64) as usize),
                _ => net.arrive(0),
            }
        }
        for node in &mut net.rig.ends {
            node.set_channel_delivery_budget(None);
        }
        while left != [vec![], vec![]] {
            for end in [0, 1] {
                if let Some(number) = left[end].pop() {
                    if net.try_give(end, number.into(), number).is_err() {
                        left[end].push(number);
                    }
                }
            }
            net.go_on(2_000);
        }
        net.go_on(120_000);
        for end in [0, 1] {
            assert_eq!(net.link(end).state(), LinkState::Active, "seed {seed}");
            let all: Vec<_> = (0..said[end ^ 1])
                .map(|n| n.to_be_bytes().to_vec())
                .collect();
            assert_eq!(net.messages(end), all, "seed {seed}");
            let last = Some((keys.into(), Holds));
            assert_eq!(net.under(end), last, "seed {seed}");
        }
        most = most.max(net.signs());
        // And under the last one.
        net.sent.clear();
        net.say(0, b"the last");
        let (own, last) = (net.key(None), net.key(Some(keys)));
        assert!(opened(&net.sent[0].1, &last).is_some());
        let out = net.hand(1, &recast(&net.sent[0].1.clone(), &last, &own));
        assert!(is_nobodys_word(&out), "seed {seed}");
    }
    assert!(most < 100, "{most} signs");
}
