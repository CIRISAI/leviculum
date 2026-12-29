//! The kinds of packets there are, and how this node treats each of them (+ciris,
//! leviculum#48).
//!
//! A packet's header says of what kind it is, and [`Traffic::rule`] what follows
//! from that: who can send one, whether it takes a key operation, and what goes
//! before it on the way out. The driver's intake and the egress scheduler ask
//! here. The limits that come with each kind are in
//! `docs/src/concepts/traffic-rules.md`, in a table that a test below holds to
//! this one.
//!
//! A new kind of packet needs a kind here, and a new kind here a rule: both are
//! matches without a wildcard.

use crate::constants::TRUNCATED_HASHBYTES;
use crate::destination::DestinationType;
use crate::egress::{FrameClass, PATH_REQUEST_DEST};
use crate::packet::{PacketContext, PacketHeader, PacketType};

/// The truncated hash of the `rnstransport.tunnel.synthesize` PLAIN
/// destination. A test holds it to the one the transport computes.
const TUNNEL_DEST: [u8; TRUNCATED_HASHBYTES] = [
    0x91, 0xbf, 0x09, 0x10, 0x26, 0x7b, 0x59, 0xb0, 0xe8, 0x64, 0xe0, 0xd4, 0xc9, 0x16, 0x02, 0xca,
];

/// A kind of packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash)]
pub enum Traffic {
    /// Says where a destination is. The answer to a path request is one too.
    Announce,
    /// Asks for the path to a destination.
    PathRequest,
    /// Says that a connection carries on where an earlier one ended.
    Tunnel,
    /// Data for whoever hears it: a PLAIN or a GROUP destination.
    Broadcast,
    /// Asks a destination for a link.
    LinkRequest,
    /// The destination's answer to that.
    LinkProof,
    /// Data sealed for a destination, without a link.
    Sealed,
    /// Says that a packet has arrived.
    Proof,
    /// What a link needs to be one: its round trip, who is at the other end,
    /// that somebody still is, and its end.
    LinkUpkeep,
    /// What the two ends of a link say to each other: channel messages, requests
    /// and responses, and whatever has no kind of its own.
    Message,
    /// A resource, and what its two ends say about it.
    Resource,
    /// A datagram of a link: live audio and video.
    Datagram,
    /// A packet of a link's bulk streams.
    Stream,
}

/// Who can make a node send one, or send it one.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Sender {
    /// Whoever reaches this node. Nobody has to have agreed.
    Anybody,
    /// Whoever got something that it answers.
    Asked,
    /// The two ends of a link, who agreed on it.
    LinkEnds,
}

/// How this node treats a kind of packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Rule {
    /// Who can send it.
    pub from: Sender,
    /// Whether it takes a key operation to deal with one, 40 to 150 µs. A
    /// packet that takes none costs a few. Such a one waits until nothing else
    /// is there to do.
    pub costs_a_key: bool,
    /// What it is to the egress scheduler.
    pub class: FrameClass,
    /// Whether it goes last when this node only passes it on, and is dropped
    /// where anything else would be tried again.
    pub last_in_passing: bool,
}

impl Traffic {
    /// Every kind.
    pub const ALL: [Traffic; 13] = [
        Traffic::Announce,
        Traffic::PathRequest,
        Traffic::Tunnel,
        Traffic::Broadcast,
        Traffic::LinkRequest,
        Traffic::LinkProof,
        Traffic::Sealed,
        Traffic::Proof,
        Traffic::LinkUpkeep,
        Traffic::Message,
        Traffic::Resource,
        Traffic::Datagram,
        Traffic::Stream,
    ];

    /// The kind of the packet with this header, told as `Transport` tells it:
    /// two destinations by their hash, whatever type the packet gives them.
    pub fn of(header: &PacketHeader) -> Self {
        use PacketContext as Context;
        match header.flags.packet_type {
            PacketType::Announce => Traffic::Announce,
            PacketType::LinkRequest => Traffic::LinkRequest,
            PacketType::Proof if header.context == Context::Lrproof => Traffic::LinkProof,
            PacketType::Proof => Traffic::Proof,
            PacketType::Data if header.destination_hash == PATH_REQUEST_DEST => {
                Traffic::PathRequest
            }
            PacketType::Data if header.destination_hash == TUNNEL_DEST => Traffic::Tunnel,
            PacketType::Data => match header.flags.dest_type {
                DestinationType::Single => Traffic::Sealed,
                DestinationType::Plain | DestinationType::Group => Traffic::Broadcast,
                DestinationType::Link => match header.context {
                    Context::Resource
                    | Context::ResourceAdv
                    | Context::ResourceReq
                    | Context::ResourceHmu
                    | Context::ResourceIcl
                    | Context::ResourceRcl => Traffic::Resource,
                    Context::Keepalive
                    | Context::LinkIdentify
                    | Context::LinkClose
                    | Context::LinkKey
                    | Context::Lrrtt => Traffic::LinkUpkeep,
                    Context::Datagram => Traffic::Datagram,
                    Context::Bulk => Traffic::Stream,
                    // Says that a resource is here, as a proof does in the clear.
                    Context::ResourcePrf => Traffic::Message,
                    Context::None
                    | Context::CacheRequest
                    | Context::Request
                    | Context::Response
                    | Context::PathResponse
                    | Context::Command
                    | Context::CommandStatus
                    | Context::Channel
                    | Context::LinkProof
                    | Context::Lrproof
                    | Context::Unknown(_) => Traffic::Message,
                },
            },
        }
    }

    /// How this node treats this kind.
    pub const fn rule(self) -> Rule {
        use FrameClass as Class;
        use Sender::{Anybody, Asked, LinkEnds};
        let (from, costs_a_key, class) = match self {
            Traffic::Announce => (Anybody, true, Class::Announce),
            Traffic::PathRequest => (Anybody, false, Class::Announce),
            Traffic::Tunnel => (Anybody, true, Class::Control),
            Traffic::Broadcast => (Anybody, false, Class::Control),
            Traffic::LinkRequest => (Anybody, true, Class::LinkSetup),
            Traffic::LinkProof => (Asked, true, Class::Proof),
            Traffic::Sealed => (Anybody, true, Class::Control),
            Traffic::Proof => (Asked, false, Class::Proof),
            Traffic::LinkUpkeep => (LinkEnds, false, Class::LinkSetup),
            Traffic::Message => (LinkEnds, false, Class::Control),
            Traffic::Resource => (LinkEnds, false, Class::Bulk),
            Traffic::Datagram => (LinkEnds, false, Class::Media),
            Traffic::Stream => (LinkEnds, false, Class::Bulk),
        };
        Rule {
            from,
            costs_a_key,
            class,
            last_in_passing: matches!(self, Traffic::LinkRequest | Traffic::Sealed),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use alloc::string::{String, ToString};
    use alloc::vec::Vec;
    use alloc::{format, vec};

    const SOMEBODY: [u8; TRUNCATED_HASHBYTES] = [0x11; TRUNCATED_HASHBYTES];

    fn header(
        kind: PacketType,
        to: DestinationType,
        dst: [u8; TRUNCATED_HASHBYTES],
        context: u8,
    ) -> PacketHeader {
        let mut raw = vec![(to as u8) << 2 | kind as u8, 0];
        raw.extend(dst);
        raw.push(context);
        PacketHeader::parse(&raw).expect("a header")
    }

    #[test]
    fn the_tunnels_destination_is_the_computed_one() {
        let name = crate::destination::Destination::compute_name_hash(
            "rnstransport",
            &["tunnel", "synthesize"],
        );
        assert_eq!(crate::crypto::truncated_hash(&name), TUNNEL_DEST);
    }

    /// Type, destination and context, as `Transport` tells packets apart.
    #[test]
    fn the_header_says_of_what_kind_a_packet_is() {
        use DestinationType as To;
        use PacketType as Is;
        const EVERY: core::ops::RangeInclusive<u8> = 0..=0xff;
        for context in EVERY {
            for to in [To::Single, To::Group, To::Plain, To::Link] {
                for (kind, dst, expected) in [
                    (Is::Announce, SOMEBODY, Traffic::Announce),
                    (Is::LinkRequest, SOMEBODY, Traffic::LinkRequest),
                    (Is::Data, PATH_REQUEST_DEST, Traffic::PathRequest),
                    (Is::Data, TUNNEL_DEST, Traffic::Tunnel),
                ] {
                    let kind = Traffic::of(&header(kind, to, dst, context));
                    assert_eq!(kind, expected, "for {to:?} with {context:#04x}");
                }
                let proof = Traffic::of(&header(Is::Proof, to, SOMEBODY, context));
                let expected = [Traffic::Proof, Traffic::LinkProof][usize::from(context == 0xff)];
                assert_eq!(proof, expected, "for {to:?} with {context:#04x}");
            }
            let data = |to| Traffic::of(&header(Is::Data, to, SOMEBODY, context));
            assert_eq!(data(To::Single), Traffic::Sealed, "{context:#04x}");
            assert_eq!(data(To::Plain), Traffic::Broadcast, "{context:#04x}");
            assert_eq!(data(To::Group), Traffic::Broadcast, "{context:#04x}");
            let expected = match context {
                0x01..=0x04 | 0x06..=0x07 => Traffic::Resource,
                0xf0 => Traffic::Datagram,
                0xf1 => Traffic::Stream,
                0xf2 | 0xfa..=0xfc | 0xfe => Traffic::LinkUpkeep,
                _ => Traffic::Message,
            };
            assert_eq!(data(To::Link), expected, "{context:#04x}");
        }
    }

    /// What anybody can send never goes before what two ends agreed on.
    #[test]
    fn strangers_come_last() {
        for kind in Traffic::ALL {
            let rule = kind.rule();
            if rule.last_in_passing {
                assert_eq!(rule.from, Sender::Anybody, "{kind:?}");
            }
            if rule.from == Sender::LinkEnds {
                assert!(!rule.costs_a_key, "{kind:?}");
            }
        }
    }

    /// The rows of the table in the docs, without the row of headings.
    fn rows() -> Vec<Vec<String>> {
        let page = include_str!("../../docs/src/concepts/traffic-rules.md");
        let table = page
            .split("<!-- the kinds -->")
            .nth(1)
            .expect("a table between two marks");
        let rows = table.lines().filter(|line| line.starts_with('|')).skip(2);
        let cells = |line: &str| {
            let line = line.trim_matches('|');
            line.split('|')
                .map(|cell| cell.trim().to_string())
                .collect()
        };
        rows.map(cells).collect()
    }

    #[test]
    fn the_docs_have_the_same_table() {
        let expected: Vec<Vec<String>> = Traffic::ALL
            .iter()
            .map(|kind| {
                let rule = kind.rule();
                let from = match rule.from {
                    Sender::Anybody => "anybody",
                    Sender::Asked => "whoever was asked",
                    Sender::LinkEnds => "the ends of a link",
                };
                let turn = match rule.costs_a_key {
                    true => "a key, so it waits",
                    false => "little",
                };
                let class = match rule.class {
                    FrameClass::Control | FrameClass::Proof => "1",
                    FrameClass::LinkSetup => "2",
                    FrameClass::Media => "3",
                    FrameClass::Announce => "4",
                    FrameClass::Bulk => "5",
                };
                let out = match rule.last_in_passing {
                    true => format!("{class}, 4 passing by"),
                    false => class.to_string(),
                };
                [&format!("`{kind:?}`"), from, turn, &out]
                    .map(|cell| cell.to_string())
                    .to_vec()
            })
            .collect();
        let documented: Vec<Vec<String>> = rows()
            .into_iter()
            .map(|row| {
                let (kind, rest) = row.split_first().expect("a kind");
                let kind = kind.split(' ').next().unwrap_or_default().to_string();
                [&[kind], &rest[1..]].concat()
            })
            .collect();
        assert_eq!(documented, expected);
    }
}
