//! Which events make room for the others when the host is behind (+ciris,
//! leviculum#48).
//!
//! An event is raised by what the host does and by what its peers do, and there
//! are not many of those. Or it is raised by a packet that anybody can send, or
//! by any packet that comes by, and there can be a hundred thousand a second.
//! Both kinds share a plane. Without a difference a stranger who sends path
//! requests takes the room of the event that says that a link is up, and what a
//! relay passes on for others that of its own call.
//!
//! So the second kind has the configured room of the control plane, as before,
//! and half as much again is left for the first. Of the data plane it has half:
//! there it is one line for whoever watches the node, and nothing depends on it.

use leviculum_core::node::NodeEvent;
use tokio::sync::mpsc::{error::TrySendError, Sender};
use tokio::sync::Semaphore;

/// How many events the control plane holds for a host that asked for `capacity`.
pub(super) fn control_room(capacity: usize) -> usize {
    let all = capacity.saturating_add(capacity.div_ceil(2));
    // The most a channel takes.
    all.min(Semaphore::MAX_PERMITS).max(capacity)
}

/// Whether any packet can raise `event`, whoever sent it.
pub(super) fn gives_way(event: &NodeEvent) -> bool {
    match event {
        // On the control plane.
        NodeEvent::AnnounceReceived { .. }
        | NodeEvent::PathFound { .. }
        | NodeEvent::RelayRouteLearned { .. }
        | NodeEvent::PathRequestReceived { .. }
        | NodeEvent::PacketProofRequested { .. }
        | NodeEvent::LinkRefused { .. }
        | NodeEvent::PeerBlocked { .. } => true,
        // On the data plane, for whoever watches.
        NodeEvent::RelayDecided { .. }
        | NodeEvent::PacketDropped { .. }
        | NodeEvent::PacketUndecryptable { .. }
        | NodeEvent::AnnounceTransmitted { .. }
        | NodeEvent::AnnounceLearnedNotRelayed { .. } => true,
        _ => false,
    }
}

/// Hand an event to the control plane of a host that asked for `capacity`, if
/// there is room for one like it. Of one that is not taken, its name comes back.
pub(super) fn try_send(
    control: &Sender<NodeEvent>,
    capacity: usize,
    event: NodeEvent,
) -> Result<(), TrySendError<&'static str>> {
    let name = event.variant_name();
    // The room beyond is not for everything.
    let beyond = control.max_capacity().saturating_sub(capacity);
    if gives_way(&event) && control.capacity() <= beyond {
        return Err(TrySendError::Full(name));
    }
    control.try_send(event).map_err(|e| match e {
        TrySendError::Full(_) => TrySendError::Full(name),
        TrySendError::Closed(_) => TrySendError::Closed(name),
    })
}

#[cfg(test)]
mod tests {
    use std::collections::VecDeque;
    use std::sync::atomic::Ordering;
    use std::sync::Arc;

    use leviculum_core::packet::HeaderType;
    use leviculum_core::transport::DropReason;
    use leviculum_core::{DestinationHash, LinkId};
    use tokio::sync::mpsc;

    use super::super::{EventSink, PlaneCounters};
    use super::*;
    use crate::driver::Counter64;

    const CAPACITY: usize = 16;

    fn sink() -> (
        EventSink,
        mpsc::Receiver<NodeEvent>,
        mpsc::Receiver<NodeEvent>,
    ) {
        let (control_tx, control) = mpsc::channel(control_room(CAPACITY));
        let (data_tx, data) = mpsc::channel(CAPACITY);
        let sink = EventSink {
            control_tx,
            data_tx,
            control_capacity: CAPACITY,
            control_dropped: Arc::new(Counter64::new(0)),
            reliable_pending: VecDeque::new(),
            control_warn_at: 1,
            counters: Arc::new(PlaneCounters::default()),
            control_watermarked: false,
        };
        (sink, control, data)
    }

    fn question() -> NodeEvent {
        NodeEvent::PathRequestReceived {
            destination_hash: DestinationHash::new([1; 16]),
        }
    }

    /// A packet that wants a proof, from whoever has the destination's key.
    fn proof_wanted() -> NodeEvent {
        NodeEvent::PacketProofRequested {
            packet_hash: [2; 32],
            destination_hash: DestinationHash::new([1; 16]),
            interface_index: 0,
            peer: None,
        }
    }

    fn undecryptable() -> NodeEvent {
        NodeEvent::PacketUndecryptable {
            destination: DestinationHash::new([1; 16]),
            len: 100,
            interface_index: 0,
        }
    }

    fn passed_by() -> NodeEvent {
        NodeEvent::PacketDropped {
            destination_hash: DestinationHash::new([1; 16]),
            reason: DropReason::NoPath,
            interface_in: 0,
            hops: 1,
            packet_hash_prefix: None,
            header_type: HeaderType::Type1,
            transport_id: None,
        }
    }

    /// A stranger's questions and packets fill the room the host asked for, and
    /// a link that comes up then is still heard of.
    #[test]
    fn what_anybody_can_raise_leaves_room_on_the_control_plane() {
        let (mut sink, mut control, _data) = sink();
        for _ in 0..500 {
            sink.emit(question());
            sink.emit(proof_wanted());
        }
        let dropped = |sink: &EventSink| sink.counters.control_dropped.load(Ordering::Relaxed);
        assert_eq!(dropped(&sink), 1_000 - CAPACITY as u64);
        for n in 0..CAPACITY as u8 / 2 {
            sink.emit(NodeEvent::LinkStale {
                link_id: LinkId::new([n; 16]),
            });
        }
        assert_eq!(dropped(&sink), 1_000 - CAPACITY as u64);
        let mut links = Vec::new();
        while let Ok(event) = control.try_recv() {
            if let NodeEvent::LinkStale { link_id } = event {
                links.push(link_id.as_bytes()[0]);
            }
        }
        assert_eq!(links, Vec::from_iter(0..CAPACITY as u8 / 2));

        // With nothing of the kind there all of the room is for the links.
        for _ in 0..control_room(CAPACITY) + 1 {
            sink.emit(NodeEvent::LinkStale {
                link_id: LinkId::new([0; 16]),
            });
        }
        assert_eq!(dropped(&sink), 1_000 - CAPACITY as u64 + 1);
    }

    /// What a relay passes on or drops for others, and what nobody can open,
    /// leaves its own call half of the data plane.
    #[test]
    fn what_passes_by_leaves_half_of_the_data_plane() {
        let (mut sink, _control, mut data) = sink();
        for _ in 0..500 {
            sink.emit(passed_by());
            sink.emit(undecryptable());
        }
        for n in 0..CAPACITY as u8 / 2 {
            sink.emit(NodeEvent::LinkDatagramReceived {
                link_id: LinkId::new([0; 16]),
                sequence: n.into(),
                data: Vec::new(),
            });
        }
        let mut of_the_call = Vec::new();
        while let Ok(event) = data.try_recv() {
            if let NodeEvent::LinkDatagramReceived { sequence, .. } = event {
                of_the_call.push(sequence);
            }
        }
        assert_eq!(of_the_call, Vec::from_iter(0..CAPACITY as u32 / 2));
    }

    /// The warning that the host is behind goes by the room it asked for.
    #[test]
    fn the_host_is_warned_before_the_room_it_asked_for_is_full() {
        let (mut sink, _control, _data) = sink();
        for _ in 0..CAPACITY * 8 / 10 {
            assert!(!sink.control_watermarked);
            sink.emit(NodeEvent::LinkStale {
                link_id: LinkId::new([0; 16]),
            });
        }
        assert!(sink.control_watermarked);
    }

    #[test]
    fn the_control_plane_holds_half_as_much_again() {
        assert_eq!(control_room(1), 2);
        assert_eq!(control_room(256), 384);
        assert_eq!(control_room(Semaphore::MAX_PERMITS), Semaphore::MAX_PERMITS);
    }
}
