//! mvr: a node is not told its own packets as its peer's (+ciris).
//!
//! Both ends of a link seal with one key, so a packet handed back to the end
//! that sent it opens there. A relay can do that, and so can anyone on a
//! shared medium. Nothing in a datagram or a Channel message says which end
//! made it: the counters of the two ends start alike, so the copy fits where
//! the peer's next one is expected.
//!
//! What kind of packet it is stands outside what is sealed. So can either
//! end's be shown as another kind: a Channel message as a datagram, say.
//!
//! Sans-I/O: two `NodeCore`s over `MockInterface`.

extern crate std;

use std::vec::Vec;

use rand_core::OsRng;

use super::mvr_link_datagram::{linked_pair, packets, Node};
use crate::crypto::{token_len, Unsealed};
use crate::link::LinkId;
use crate::node::{NodeEvent, BULK_HEADER_LEN};
use crate::packet::PacketContext;
use crate::resource::{ResourceError, ResourceStrategy, RESOURCE_MAX_EFFICIENT_SIZE};
use crate::transport::{InterfaceId, TickOutput};

/// What `out` tells the application that came over `link`: datagrams and
/// Channel messages, by their bytes.
fn told(out: &TickOutput, link: &LinkId) -> Vec<Vec<u8>> {
    out.events
        .iter()
        .filter_map(|e| match e {
            NodeEvent::LinkDatagramReceived { link_id, data, .. }
            | NodeEvent::MessageReceived { link_id, data, .. }
                if link_id == link =>
            {
                Some(data.clone())
            }
            _ => None,
        })
        .collect()
}

/// The two ends, each with its interface; the link's first, then the other.
fn ends(initiator_first: bool) -> (Node, usize, Node, usize, LinkId) {
    let pair = linked_pair();
    if initiator_first {
        (
            pair.sender,
            pair.s_iface,
            pair.receiver,
            pair.r_iface,
            pair.link_id,
        )
    } else {
        (
            pair.receiver,
            pair.r_iface,
            pair.sender,
            pair.s_iface,
            pair.link_id,
        )
    }
}

/// A datagram handed back to its sender, from either end, tells it nothing
/// and counts as nothing received; the peer's own datagram of the same
/// number still arrives after it.
#[test]
fn a_datagram_handed_back_is_not_the_peers() {
    for initiator in [true, false] {
        let (mut own, own_iface, mut peer, _, link) = ends(initiator);
        let (number, out) = own.send_unordered(&link, b"mine").unwrap();
        let raw = packets(&out).pop().unwrap();

        let back = own.handle_packet(InterfaceId(own_iface), &raw);
        assert_eq!(told(&back, &link), Vec::<Vec<u8>>::new(), "{initiator}");
        assert_eq!(packets(&back).len(), 0);
        assert_eq!(own.link_datagram_stats(&link).unwrap().received, 0);

        let (theirs, out) = peer.send_unordered(&link, b"theirs").unwrap();
        assert_eq!(theirs, number, "the two ends count alike");
        let raw = packets(&out).pop().unwrap();
        let came = own.handle_packet(InterfaceId(own_iface), &raw);
        assert_eq!(told(&came, &link), [b"theirs".to_vec()]);
    }
}

/// The same for a Channel message: no message, no proof for it, and the
/// peer's own message of that number is still the next one.
#[test]
fn a_channel_message_handed_back_is_not_the_peers() {
    for initiator in [true, false] {
        let (mut own, own_iface, mut peer, _, link) = ends(initiator);
        let out = own.send_on_link(&link, b"mine").unwrap();
        let raw = packets(&out).pop().unwrap();

        let back = own.handle_packet(InterfaceId(own_iface), &raw);
        assert_eq!(told(&back, &link), Vec::<Vec<u8>>::new(), "{initiator}");
        assert_eq!(packets(&back).len(), 0, "a proof for its own message");

        let out = peer.send_on_link(&link, b"theirs").unwrap();
        let raw = packets(&out).pop().unwrap();
        let came = own.handle_packet(InterfaceId(own_iface), &raw);
        assert_eq!(told(&came, &link), [b"theirs".to_vec()]);
    }
}

/// A packet of each kind an application's words travel in.
fn say(node: &mut Node, link: &LinkId, context: PacketContext, said: &[u8]) -> Vec<u8> {
    let out = match context {
        PacketContext::Channel => node.send_on_link(link, said).unwrap(),
        PacketContext::Datagram => node.send_unordered(link, said).unwrap().1,
        PacketContext::Bulk => return bulk_packet(node, link, said),
        _ => node.send_packet_on_link(link, said).unwrap().1,
    };
    packets(&out).pop().unwrap()
}

fn bulk_packet(node: &Node, link: &LinkId, said: &[u8]) -> Vec<u8> {
    let lane = node.bulk_lane(link).unwrap();
    let mut raw = lane.header().to_vec();
    let at = raw.len();
    raw.resize(at + token_len(said.len()), 0);
    raw[at + 16..][..said.len()].copy_from_slice(said);
    let token = Unsealed::new(&mut raw[at..], said.len()).unwrap();
    lane.cipher.seal(&mut [token], &mut OsRng);
    raw
}

/// What the application hears of, besides that a packet was dropped.
fn heard(out: &TickOutput) -> usize {
    let events = out.events.iter();
    events
        .filter(|event| !matches!(event, NodeEvent::PacketDropped { .. }))
        .count()
}

/// What a packet can be shown as: every kind whose payload is sealed.
const SHOWN: [PacketContext; 14] = {
    use PacketContext::*;
    [
        None,
        Channel,
        Datagram,
        Bulk,
        Request,
        Response,
        LinkIdentify,
        LinkClose,
        ResourceAdv,
        ResourceReq,
        ResourceHmu,
        ResourceIcl,
        ResourceRcl,
        LinkKey,
    ]
};

/// Every kind of packet, of this end or the peer's, shown as every other
/// kind: nobody hears of it, nothing answers it, and the link goes on.
#[test]
fn a_packet_shown_as_another_kind_is_nobodys_word() {
    use PacketContext::{Bulk, Channel, Datagram, None};
    const SAID: [PacketContext; 4] = [None, Channel, Datagram, Bulk];
    for initiator in [true, false] {
        for of_the_peer in [true, false] {
            for (said, shown) in SAID.iter().flat_map(|s| SHOWN.map(|t| (*s, t))) {
                let (mut node, iface, mut peer, _, link) = ends(initiator);
                node.set_bulk_intake(true);
                let from = if of_the_peer { &mut peer } else { &mut node };
                let raw = say(from, &link, said, b"not what it seems");
                if said == shown && of_the_peer {
                    continue;
                }
                let mut other = raw.clone();
                other[BULK_HEADER_LEN - 1] = shown.to_byte();
                let case = std::format!("{said:?} as {shown:?}, {initiator}, {of_the_peer}");
                let out = node.handle_packet(InterfaceId(iface), &other);
                assert_eq!(heard(&out), 0, "{case}: {:?}", out.events);
                assert_eq!(packets(&out).len(), 0, "{case}: answered");
                assert!(node.take_bulk_packets().is_empty(), "{case}: put aside");

                // What the peer did send comes in, this packet as itself too.
                let mut theirs = Vec::new();
                theirs.extend(of_the_peer.then_some((said, raw)));
                theirs.extend(SAID.map(|said| (said, say(&mut peer, &link, said, b"theirs"))));
                for (said, raw) in theirs {
                    let out = node.handle_packet(InterfaceId(iface), &raw);
                    let heard = heard(&out) + node.take_bulk_packets().len();
                    assert_eq!(heard, 1, "{case}: then {said:?}: {:?}", out.events);
                }
            }
        }
    }
}

/// The one part in which the first end sends a small resource to the second.
fn only_part(from: (&mut Node, usize), to: (&mut Node, usize), link: &LinkId) -> Vec<u8> {
    let (sender, receiver) = (from.0, to.0);
    receiver
        .set_resource_strategy(link, ResourceStrategy::AcceptAll)
        .unwrap();
    let out = sender.send_resource(link, b"a small file", None, false);
    let advertisement = packets(&out.unwrap().1).pop().unwrap();
    let out = receiver.handle_packet(InterfaceId(to.1), &advertisement);
    let request = packets(&out).pop().unwrap();
    let mut parts = packets(&sender.handle_packet(InterfaceId(from.1), &request));
    assert_eq!(parts.len(), 1);
    parts.pop().unwrap()
}

/// A resource is one token cut into parts. One of a single part is therefore a
/// packet that opens, and nobody's word as another kind either.
#[test]
fn the_only_part_of_a_resource_is_nothing_else() {
    for initiator in [true, false] {
        for of_the_peer in [true, false] {
            for shown in SHOWN {
                let (mut node, iface, mut peer, peer_iface, link) = ends(initiator);
                node.set_bulk_intake(true);
                let raw = if of_the_peer {
                    only_part((&mut peer, peer_iface), (&mut node, iface), &link)
                } else {
                    only_part((&mut node, iface), (&mut peer, peer_iface), &link)
                };
                let mut other = raw.clone();
                other[BULK_HEADER_LEN - 1] = shown.to_byte();
                let case = std::format!("{shown:?}, {initiator}, {of_the_peer}");
                let out = node.handle_packet(InterfaceId(iface), &other);
                assert_eq!(heard(&out), 0, "{case}: {:?}", out.events);
                assert_eq!(packets(&out).len(), 0, "{case}: answered");
                assert!(node.take_bulk_packets().is_empty(), "{case}: put aside");

                let out = if of_the_peer {
                    node.handle_packet(InterfaceId(iface), &raw)
                } else {
                    peer.handle_packet(InterfaceId(peer_iface), &raw)
                };
                let whole = |event: &NodeEvent| matches!(event, NodeEvent::ResourceCompleted { data, .. } if data == b"a small file");
                assert!(out.events.iter().any(whole), "{case}: {:?}", out.events);
            }
        }
    }
}

/// A transfer ends on the receiver's word, which opens with the link's key and
/// names it, and on nobody else's.
#[test]
fn only_the_receiver_can_reject_a_transfer() {
    for initiator in [true, false] {
        let (mut node, iface, peer, _, link) = ends(initiator);
        let (hash, _) = node
            .send_resource(&link, b"a small file", None, false)
            .unwrap();
        let rejection = |said: &[u8]| {
            let context = PacketContext::ResourceRcl;
            let peer = peer.link(&link).unwrap();
            peer.build_data_packet_with_context(said, context, &mut OsRng)
                .unwrap()
        };
        let genuine = rejection(&hash);
        let mut unsealed = genuine[..BULK_HEADER_LEN].to_vec();
        unsealed.extend_from_slice(&hash);
        let mut bent = genuine.clone();
        *bent.last_mut().unwrap() ^= 1;
        for (what, raw) in [
            ("nothing in it", genuine[..BULK_HEADER_LEN].to_vec()),
            ("not sealed", unsealed),
            ("bent", bent),
            ("cut short", rejection(&hash[..31])),
            ("another transfer's", rejection(&[7; 32])),
        ] {
            let out = node.handle_packet(InterfaceId(iface), &raw);
            assert_eq!(heard(&out), 0, "{what}: {:?}", out.events);
        }
        let out = node.handle_packet(InterfaceId(iface), &genuine);
        let ended = |event: &NodeEvent| {
            let NodeEvent::ResourceFailed {
                resource_hash,
                error,
                is_sender,
                ..
            } = event
            else {
                return false;
            };
            *resource_hash == hash && *is_sender && *error == ResourceError::RejectedByRemote
        };
        assert!(out.events.iter().any(ended), "{:?}", out.events);
    }
}

/// A proof is not sealed, and it can come twice. Of a transfer in segments the
/// second one is then about a segment that is over. Neither ends the transfer
/// (`reference/Reticulum/RNS/Resource.py:782-825`).
#[test]
fn a_proof_that_does_not_fit_ends_no_transfer() {
    let (mut node, iface, mut peer, peer_iface, link) = ends(true);
    peer.set_resource_strategy(&link, ResourceStrategy::AcceptAll)
        .unwrap();
    // One byte more than a segment holds.
    let data: Vec<u8> = (0..=RESOURCE_MAX_EFFICIENT_SIZE).map(|i| i as u8).collect();
    let (_, out) = node.send_resource(&link, &data, None, false).unwrap();
    let mut to_peer = packets(&out);
    let mut ended = Vec::new();
    while !to_peer.is_empty() {
        let back = to_peer
            .drain(..)
            .flat_map(|raw| packets(&peer.handle_packet(InterfaceId(peer_iface), &raw)));
        let mut to_node = Vec::new();
        for raw in back {
            if raw[BULK_HEADER_LEN - 1] == PacketContext::ResourcePrf.to_byte() {
                let (header, proof) = raw.split_at(BULK_HEADER_LEN);
                let hash = &proof[..32];
                to_node.push(header.to_vec());
                to_node.push([header, &[7; 64]].concat());
                to_node.push([header, hash, &[7; 32]].concat());
                to_node.push([header, &proof[..63]].concat());
                to_node.push(raw.clone());
            }
            to_node.push(raw);
        }
        for raw in to_node {
            let out = node.handle_packet(InterfaceId(iface), &raw);
            to_peer.extend(packets(&out));
            for event in out.events {
                match event {
                    NodeEvent::ResourceCompleted { total_segments, .. } => {
                        ended.push(Ok(total_segments));
                    }
                    NodeEvent::ResourceFailed { error, .. } => ended.push(Err(error)),
                    _ => {}
                }
            }
        }
    }
    assert_eq!(ended, [Ok(2)]);
}
