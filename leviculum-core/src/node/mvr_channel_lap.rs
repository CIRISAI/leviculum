//! mvr: a Channel frame from an earlier lap of the 16-bit sequence is not
//! delivered again (+ciris, leviculum#118).
//!
//! ## Mechanism
//!
//! Message 65,536 + n carries the sequence number of message n. A link token
//! says nothing about when it was made, and Channel frames are exempt from
//! the packet-hash dedup as in the reference, so a frame recorded one lap
//! ago decrypted again and was delivered as the new message n. Nobody has to
//! attack for that: at 4,000 messages a second a lap takes 16 s, and a relay
//! can hold a copy longer than that.
//!
//! Sans-I/O: two `NodeCore`s over `MockInterface`, no radio.

extern crate std;

use std::string::String;
use std::vec::Vec;

use rand_core::OsRng;

use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::link::LinkId;
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder, NodeEvent, SendError};
use crate::packet::{Packet, PacketContext};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::traits::Clock;
use crate::transport::{Action, DropReason, InterfaceId, TickOutput};

/// Real storage, so the transport's packet-hash dedup runs as in the field.
pub(super) type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

pub(super) struct Pair {
    pub(super) ends: [Node; 2],
    pub(super) link_id: LinkId,
}

/// The end that dialled the link, and the one it was dialled to.
pub(super) const DIALLED: usize = 0;
pub(super) const ANSWERED: usize = 1;

fn node() -> Node {
    let mut node = NodeCoreBuilder::new().build(
        OsRng,
        MockClock::new(TEST_TIME_MS),
        MemoryStorage::with_defaults(),
    );
    let idx = node
        .transport
        .register_interface(std::boxed::Box::new(MockInterface::new("wire", 0)));
    assert_eq!(idx, 0);
    node.set_interface_name(idx, String::from("wire"));
    node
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

pub(super) fn messages(output: &TickOutput) -> Vec<(u16, Vec<u8>)> {
    output
        .events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::MessageReceived { sequence, data, .. } => Some((*sequence, data.clone())),
            _ => None,
        })
        .collect()
}

impl Pair {
    pub(super) fn new() -> Self {
        let identity = Identity::generate(&mut OsRng);
        let signing_key = identity.ed25519_verifying().to_bytes();
        let mut answers = node();
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "mvrapp",
            &["lap"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        let dest_hash = *dest.hash();
        answers.register_destination(dest);
        let mut dials = node();
        let (link_id, _, out) = dials.connect(dest_hash, &signing_key).unwrap();
        let mut pair = Pair {
            ends: [dials, answers],
            link_id,
        };
        let (mut to, mut wire) = (ANSWERED, packets(&out));
        while !wire.is_empty() {
            wire = wire
                .iter()
                .flat_map(|raw| packets(&pair.hand(to, raw)))
                .collect();
            to = 1 - to;
        }
        assert!(pair
            .ends
            .iter()
            .all(|n| n.link(&link_id).unwrap().is_active()));
        pair
    }

    /// Hand `raw` to one end.
    pub(super) fn hand(&mut self, to: usize, raw: &[u8]) -> TickOutput {
        self.ends[to].handle_packet(InterfaceId(0), raw)
    }

    /// Send one message; its frame.
    fn send(&mut self, from: usize, data: &[u8]) -> Vec<u8> {
        let mut out = loop {
            match self.ends[from].send_on_link(&self.link_id, data) {
                Ok(out) => break packets(&out),
                Err(SendError::PacingDelay { ready_at_ms }) => {
                    for end in &self.ends {
                        let now = end.transport().clock().now_ms();
                        end.transport()
                            .clock()
                            .advance((ready_at_ms + 1).saturating_sub(now));
                    }
                }
                Err(e) => panic!("send: {e:?}"),
            }
        };
        assert_eq!(out.len(), 1, "one message, one frame");
        out.pop().unwrap()
    }

    /// Send one message and carry it and its proof across; its frame.
    fn exchange(&mut self, from: usize, data: &[u8]) -> Vec<u8> {
        let raw = self.send(from, data);
        let out = self.hand(1 - from, &raw);
        let got: Vec<Vec<u8>> = messages(&out).into_iter().map(|(_, data)| data).collect();
        assert_eq!(got, [data], "delivered, once");
        for proof in packets(&out) {
            let _ = self.hand(from, &proof);
        }
        raw
    }

    /// As if the end `from` had sent, and its peer received, everything up
    /// to the message numbered `next` in this lap.
    fn skip_to(&mut self, from: usize, next: u16) {
        let id = self.link_id;
        let link = self.ends[from].links.get_mut(&id).unwrap();
        let rtt = link.rtt_ms();
        link.ensure_channel(rtt)
            .force_next_tx_sequence_for_test(next);
        let link = self.ends[1 - from].links.get_mut(&id).unwrap();
        let rtt = link.rtt_ms();
        link.ensure_channel(rtt).set_next_rx_sequence_for_test(next);
    }

    /// When the end `at` last had evidence of its peer (leviculum#113).
    fn peer_seen(&self, at: usize) -> Option<u64> {
        let link = self.ends[at].link(&self.link_id).unwrap();
        link.last_authenticated_inbound_ms()
    }

    fn drops(&self, at: usize, reason: DropReason) -> u64 {
        self.ends[at].transport().stats().drops_for(reason)
    }
}

/// The whole of a recorded stretch, replayed in order just after the wrap.
/// Before: every one of them was delivered as a new message, proved, and
/// pushed the real ones out.
#[test]
fn a_recorded_lap_is_not_delivered_again() {
    for from in [DIALLED, ANSWERED] {
        let mut pair = Pair::new();
        let recorded: Vec<Vec<u8>> = (0..40u8).map(|n| pair.exchange(from, &[n; 8])).collect();
        pair.skip_to(from, 0xFFF0);
        for n in 0..16u8 {
            pair.exchange(from, &[n, 1]);
        }

        let peer_seen = pair.peer_seen(1 - from);
        for raw in &recorded {
            pair.ends[1 - from].transport().clock().advance(1);
            let out = pair.hand(1 - from, raw);
            assert_eq!(messages(&out), [], "a frame of the last lap was delivered");
            assert!(packets(&out).is_empty(), "nor is it proved");
        }
        assert_eq!(pair.drops(1 - from, DropReason::Duplicate), 40);
        assert_eq!(
            pair.peer_seen(1 - from),
            peer_seen,
            "nor is it a sign of life"
        );
        // The messages of this lap still arrive, under the same numbers.
        for n in 0..40u8 {
            pair.exchange(from, &[n, 2]);
        }
    }
}

/// Without any attacker: the first copy waits in a relay's queue, its resend
/// gets through, and the copy arrives when the numbers have come round.
/// Remembering what was delivered would not know this one.
#[test]
fn a_copy_its_resend_overtook_is_not_delivered_a_lap_later() {
    let mut pair = Pair::new();
    for n in 0..3u8 {
        pair.exchange(DIALLED, &[n]);
    }
    let held = pair.send(DIALLED, b"held up");
    let mut resent = Vec::new();
    while resent.is_empty() {
        for end in &pair.ends {
            end.transport().clock().advance(100);
        }
        let out = pair.ends[DIALLED].handle_timeout();
        resent = packets(&out);
        resent.retain(|raw| Packet::unpack(raw).unwrap().context == PacketContext::Channel);
    }
    assert_ne!(resent[0], held, "a resend is encrypted afresh");
    let out = pair.hand(ANSWERED, &resent[0]);
    assert_eq!(messages(&out), [(3, b"held up".to_vec())]);
    for proof in packets(&out) {
        let _ = pair.hand(DIALLED, &proof);
    }

    pair.skip_to(DIALLED, 0xFFFF);
    for n in 0..4u8 {
        pair.exchange(DIALLED, &[n]);
    }
    let out = pair.hand(ANSWERED, &held);
    assert_eq!(messages(&out), [], "a copy from the last lap was delivered");
    pair.exchange(DIALLED, b"the real one");
}

/// Both ends use the same key, so an end's own frame decrypts there as well:
/// echoed by a repeater on a shared medium, or sent back on purpose, it was
/// taken for the peer's next message.
#[test]
fn what_an_end_sent_itself_is_not_taken_for_its_peers() {
    for from in [DIALLED, ANSWERED] {
        let mut pair = Pair::new();
        let mut own: Vec<Vec<u8>> = (0..3u8).map(|n| pair.exchange(from, &[n])).collect();
        pair.skip_to(from, 0xFFFF);
        own.extend((0..3u8).map(|n| pair.exchange(from, &[n])));
        for raw in &own {
            let out = pair.hand(from, raw);
            assert_eq!(messages(&out), [], "an end's own frame was delivered to it");
            assert!(packets(&out).is_empty(), "nor is it proved");
        }
        pair.exchange(1 - from, b"from the peer");
    }
}

/// A peer that draws its IVs at random (Python, leviculum before this) is
/// heard as before, at any point of a lap.
#[test]
fn a_peer_whose_frames_do_not_say_their_lap_is_heard_as_before() {
    let mut pair = Pair::new();
    pair.exchange(ANSWERED, b"a channel at both ends");
    let mut sequence = 0u16;
    for next in [0, 0x7FF0, 0xFFF0] {
        pair.skip_to(DIALLED, next);
        sequence = sequence.max(next);
        for _ in 0..32 {
            let link = pair.ends[DIALLED].link(&pair.link_id).unwrap();
            let mut plain = std::vec![0, 0];
            plain.extend_from_slice(&sequence.to_be_bytes());
            plain.extend_from_slice(&[0, 2, 7, 7]);
            let mut token = std::vec![0; 80];
            let len = link.encrypt(&plain, &mut token, &mut OsRng).unwrap();
            let raw = link
                .build_raw_data_packet(&token[..len], PacketContext::Channel)
                .unwrap();
            let out = pair.hand(ANSWERED, &raw);
            assert_eq!(messages(&out), [(sequence, std::vec![7, 7])]);
            assert_eq!(packets(&out).len(), 1, "and proved");
            sequence = sequence.wrapping_add(1);
        }
    }
}
