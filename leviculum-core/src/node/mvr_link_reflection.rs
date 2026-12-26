//! mvr: a node is not told its own packets as its peer's (+ciris).
//!
//! Both ends of a link seal with one key, so a packet handed back to the end
//! that sent it opens there. A relay can do that, and so can anyone on a
//! shared medium. Nothing in a datagram or a Channel message says which end
//! made it: the counters of the two ends start alike, so the copy fits where
//! the peer's next one is expected.
//!
//! Sans-I/O: two `NodeCore`s over `MockInterface`.

extern crate std;

use std::vec::Vec;

use super::mvr_link_datagram::{linked_pair, packets, Node};
use crate::link::LinkId;
use crate::node::NodeEvent;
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
