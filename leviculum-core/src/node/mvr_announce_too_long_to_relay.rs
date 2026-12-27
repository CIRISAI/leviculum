//! An announce that a relay cannot send on (+ciris).
//!
//! A relay puts its own id into the header of an announce that it sends on,
//! 16 bytes more than the announce came with. One of 485 to 500 bytes is valid,
//! and is longer than the MTU after that. The relay sent it all the same, as
//! often as any other and to whoever asked for the path, though each receiver
//! refuses it (`Packet::unpack`, #470). The reference does not send it: `pack`
//! raises (`Packet.py:235-236`). Found by the fuzz target `node_from_peer`.

extern crate std;

use std::vec::Vec;

use rand_core::OsRng;

use crate::announce::announce_app_data_budget;
use crate::constants::MTU;
use crate::destination::{Destination, DestinationType, Direction};
use crate::identity::Identity;
use crate::memory_storage::MemoryStorage;
use crate::node::{NodeCore, NodeCoreBuilder, NodeEvent};
use crate::packet::{Packet, PacketType};
use crate::test_utils::{MockClock, MockInterface, TEST_TIME_MS};
use crate::transport::{Action, AnnounceTableClosed, InterfaceId, TickOutput};

type Node = NodeCore<OsRng, MockClock, MemoryStorage>;

fn node() -> Node {
    let clock = MockClock::new(TEST_TIME_MS);
    let mut node = NodeCoreBuilder::new().enable_transport(true).build(
        OsRng,
        clock,
        MemoryStorage::with_defaults(),
    );
    for name in ["announcer", "neighbour"] {
        let interface = std::boxed::Box::new(MockInterface::new(name, 0));
        let n = node.transport.register_interface(interface);
        node.set_interface_name(n, name.into());
    }
    node
}

/// The announces that a relay sends within a minute of getting one with so
/// many bytes of `app_data`, asked for the path halfway; and why it does not
/// send it on, if it says so.
fn sent_on(app_data: usize) -> (Vec<Vec<u8>>, Vec<AnnounceTableClosed>) {
    let (identity, way) = (Identity::generate(&mut OsRng), Direction::In);
    let kind = DestinationType::Single;
    let mut dest = Destination::new(Some(identity), way, kind, "mvrapp", &["long"]).unwrap();
    let app_data = std::vec![7; app_data];
    let announce = dest.announce(
        Some(&app_data),
        &mut OsRng,
        TEST_TIME_MS,
        TEST_TIME_MS / 1000,
    );
    let mut raw = [0; MTU];
    let len = announce.unwrap().pack(&mut raw).unwrap();

    let mut relay = node();
    let (mut sent, mut closed) = (Vec::new(), Vec::new());
    let mut look = |out: TickOutput| {
        for action in out.actions {
            let (Action::SendPacket { data, .. } | Action::Broadcast { data, .. }) = action;
            if data[0] & 3 == PacketType::Announce as u8 {
                sent.push(data);
            }
        }
        for event in out.events {
            if let NodeEvent::AnnounceLearnedNotRelayed { closed: why, .. } = event {
                closed.push(why);
            }
        }
    };
    look(relay.handle_packet(InterfaceId(0), &raw[..len]));
    assert!(relay.has_path(dest.hash()), "learned, however long it is");
    for second in 0..60 {
        if second == 30 {
            let asked = node().request_path(dest.hash()).actions;
            let (Action::SendPacket { data, .. } | Action::Broadcast { data, .. }) = &asked[0];
            look(relay.handle_packet(InterfaceId(1), data));
        }
        relay.transport().clock().advance(1_000);
        look(relay.handle_timeout());
    }
    (sent, closed)
}

#[test]
fn a_relay_sends_no_announce_on_that_its_header_makes_too_long() {
    // One of these bytes is kept free for an access code.
    let longest = announce_app_data_budget(false) + 1 - 16;
    let (sent, closed) = sent_on(longest);
    assert!(sent.len() > 1, "to all, and to who asked: {}", sent.len());
    for raw in sent {
        assert_eq!(raw.len(), MTU);
        Packet::unpack(&raw).expect("a neighbour can read it");
    }
    assert_eq!(closed, []);

    let (sent, closed) = sent_on(longest + 1);
    let lengths: Vec<_> = sent.iter().map(Vec::len).collect();
    assert_eq!(lengths, [], "nobody takes these");
    assert_eq!(closed, [AnnounceTableClosed::TooLong]);
}
