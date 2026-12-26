//! Many sealed packets for one interface at once (+ciris).
//!
//! A bulk session seals its packets away from the node ([`crate::bulk`]) and
//! hands them over here: past the event loop and `dispatch_actions`, which
//! take one packet at a time, but not past the scheduler. With a rate set, or
//! with anything of its class or above waiting, a bulk packet queues like any
//! other. Otherwise a batch goes to the interface's channel under one lock.
//!
//! Such a session always has more to send. Left alone it would keep the
//! channel full, and a full channel refuses the node's own packets and in the
//! end opens the interface's circuit (leviculum#66). So bulk fills a channel
//! up to its half and no further.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use leviculum_core::egress::{FrameClass, FrameHint};
use leviculum_core::traits::{InterfaceError, InterfaceKind};
use leviculum_core::transport::InterfaceId;
use tokio::sync::futures::Notified;
use tokio::sync::mpsc::{self, error::TrySendError};

use super::{class_bound_bytes, exempt, EgressClass, EgressScheduler};
use crate::interfaces::{InterfaceCounters, InterfaceHandle, OutgoingPacket};
use crate::sync_ext::MutexRecover;

/// The registered interfaces, for who has no hold of their handles.
pub(super) type Ports = Mutex<HashMap<InterfaceId, Port>>;

/// One interface's channel. It keeps the channel open, so it is not kept
/// longer than the packets in hand take.
#[derive(Clone)]
pub(crate) struct Port {
    id: InterfaceId,
    kind: InterfaceKind,
    tx: mpsc::Sender<OutgoingPacket>,
    counters: Arc<InterfaceCounters>,
}

/// What became of packets offered to an interface.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Offered {
    /// It took them all.
    All,
    /// Its channel took some or none; the rest waits for [`Port::room`].
    Some,
    /// Its queue took some or none. That empties at the node's rate, and says
    /// nothing when it has.
    Later,
    /// It is gone.
    Gone,
}

impl Port {
    pub(crate) fn kind(&self) -> InterfaceKind {
        self.kind
    }

    /// Whether bulk could go into the channel now.
    pub(crate) fn has_room(&self) -> bool {
        self.tx.capacity() > self.tx.max_capacity() / 2
    }

    /// Resolves when the interface has next taken packets off its channel.
    /// Not every kind says so: a caller waits a millisecond at most and looks
    /// again.
    pub(crate) fn room(&self) -> Notified<'_> {
        self.counters.room()
    }

    /// Send what `class` may have of the channel now, with how many packets
    /// went and their bytes.
    fn fill(&self, class: EgressClass, packets: &mut VecDeque<Arc<[u8]>>) -> (Offered, u64, usize) {
        let keep = match class {
            EgressClass::Bulk => self.tx.max_capacity() / 2,
            _ => 0,
        };
        let (mut sent, mut bytes) = (0, 0);
        while let Some(data) = packets.pop_front() {
            if self.tx.capacity() <= keep {
                packets.push_front(data);
                return (Offered::Some, sent, bytes);
            }
            let len = data.len();
            match self.tx.try_send(outgoing(data)) {
                Ok(()) => {
                    sent += 1;
                    bytes += len;
                }
                Err(TrySendError::Full(back)) => {
                    packets.push_front(back.data);
                    return (Offered::Some, sent, bytes);
                }
                Err(TrySendError::Closed(_)) => return (Offered::Gone, sent, bytes),
            }
        }
        (Offered::All, sent, bytes)
    }
}

fn outgoing(data: Arc<[u8]>) -> OutgoingPacket {
    OutgoingPacket {
        data,
        high_priority: false,
        peer: None,
        ph: None,
    }
}

impl EgressScheduler {
    /// An interface was registered.
    pub(crate) fn adopt(&self, handle: &InterfaceHandle) {
        let port = Port {
            id: handle.info.id,
            kind: handle.info.kind,
            tx: handle.outgoing.clone(),
            counters: Arc::clone(&handle.counters),
        };
        self.ports.lock_recover().insert(port.id, port);
    }

    pub(super) fn abandon(&self, id: InterfaceId) {
        self.ports.lock_recover().remove(&id);
    }

    /// The channel of a registered interface.
    pub(crate) fn port(&self, id: InterfaceId) -> Option<Port> {
        self.ports.lock_recover().get(&id).cloned()
    }

    /// Hand `packets` to an interface in their order, as `class`: `Bulk`, or
    /// `Proof` for what only acknowledges. What it does not take stays in
    /// `packets`.
    pub(crate) fn offer(
        &self,
        port: &Port,
        class: EgressClass,
        packets: &mut VecDeque<Arc<[u8]>>,
    ) -> Offered {
        if exempt(port.kind) {
            return port.fill(class, packets).0;
        }
        {
            let mut st = self.state.lock_recover();
            st.refill(Instant::now());
            let ahead = st
                .ifaces
                .iter()
                .any(|q| q.id == port.id && q.queued_at_or_above(class.tier()));
            if st.rate_bps.is_none() && !ahead {
                let (offered, sent, bytes) = port.fill(class, packets);
                if sent > 0 {
                    st.on_sent(class, bytes);
                    st.stats.classes[class.index()].sent_packets += sent - 1;
                    st.stats.direct_packets += sent;
                }
                return offered;
            }
        }
        let hint = FrameHint {
            class: match class {
                EgressClass::Bulk => FrameClass::Bulk,
                _ => FrameClass::Proof,
            },
            dst: [0; 16],
            fingerprint: 0,
        };
        while let Some(data) = packets.front() {
            // Asked first, so that waiting does not count as being refused.
            if !self.has_room(port.id, class, data.len()) {
                return Offered::Later;
            }
            match self.submit(port.id, &port.tx, Some(hint), outgoing(Arc::clone(data))) {
                Ok(()) => packets.pop_front(),
                Err(InterfaceError::BufferFull) => return Offered::Later,
                Err(InterfaceError::Disconnected) => return Offered::Gone,
            };
        }
        Offered::All
    }

    /// Whether a queue takes `len` bytes more of `class`.
    fn has_room(&self, id: InterfaceId, class: EgressClass, len: usize) -> bool {
        let st = self.state.lock_recover();
        let queued = st.ifaces.iter().find(|q| q.id == id);
        queued.is_none_or(|q| q.bytes[class.index()] + len <= class_bound_bytes(class))
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::interfaces::{InterfaceRegistry, ReadySignal};

    fn handle(
        id: usize,
        kind: InterfaceKind,
        depth: usize,
    ) -> (InterfaceHandle, mpsc::Receiver<OutgoingPacket>) {
        let (_, incoming) = mpsc::channel(1);
        let (outgoing, rx) = mpsc::channel(depth);
        let handle = InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: crate::interfaces::InterfaceInfo {
                transit: true,
                id: InterfaceId(id),
                name: format!("test-{id}"),
                hw_mtu: None,
                is_local_client: false,
                bitrate: None,
                announce_cap_bitrate: None,
                tx_jitter_max_ms: None,
                tx_hold_spread_max_ms: None,
                acquisition: None,
                frame_turnaround_ms: None,
                ifac: None,
                mode: Default::default(),
                kind,
                ingress_control: None,
                path_choice: leviculum_core::transport::PathChoice::Hops,
            },
            incoming,
            outgoing,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: ReadySignal::ready_immediate(),
            teardown: None,
        };
        (handle, rx)
    }

    fn packets(n: u8) -> VecDeque<Arc<[u8]>> {
        (0..n).map(|i| Arc::from([i; 100])).collect()
    }

    fn drain(rx: &mut mpsc::Receiver<OutgoingPacket>) -> Vec<u8> {
        std::iter::from_fn(|| rx.try_recv().ok())
            .map(|p| p.data[0])
            .collect()
    }

    /// Bulk leaves half a channel to everybody else; an acknowledgement may
    /// have all of it. Nothing is lost or reordered at the limit.
    #[test]
    fn bulk_stops_at_half_the_channel() {
        for kind in [InterfaceKind::Tcp, InterfaceKind::Local] {
            let egress = EgressScheduler::new();
            let mut registry = InterfaceRegistry::with_egress(Arc::clone(&egress));
            let (h, mut rx) = handle(3, kind, 8);
            registry.register(h);
            let port = egress.port(InterfaceId(3)).expect("a registered interface");
            assert_eq!((port.id, port.kind()), (InterfaceId(3), kind));

            let mut left = packets(6);
            let offered = egress.offer(&port, EgressClass::Bulk, &mut left);
            assert_eq!((offered, left.len()), (Offered::Some, 2));
            let mut quick = packets(5);
            let offered = egress.offer(&port, EgressClass::Proof, &mut quick);
            assert_eq!((offered, quick.len()), (Offered::Some, 1));
            assert_eq!(drain(&mut rx), [0, 1, 2, 3, 0, 1, 2, 3]);
            let offered = egress.offer(&port, EgressClass::Bulk, &mut left);
            assert_eq!((offered, left.len()), (Offered::All, 0));
            assert_eq!(drain(&mut rx), [4, 5]);
            if kind == InterfaceKind::Tcp {
                let stats = egress.stats();
                let bulk = stats.class(EgressClass::Bulk);
                assert_eq!((bulk.sent_packets, bulk.sent_bytes), (6, 600));
                assert_eq!(stats.class(EgressClass::Proof).sent_packets, 4);
                assert_eq!(bulk.refused_packets, 0);
            }
        }
    }

    /// With a rate, bulk goes through the queue: it waits its turn there, is
    /// told when the queue has had enough, and is not counted as refused.
    #[tokio::test]
    async fn bulk_is_paced_when_a_rate_is_set() {
        let egress = EgressScheduler::new();
        egress.set_rate(Some(1_000));
        let mut registry = InterfaceRegistry::with_egress(Arc::clone(&egress));
        let (h, mut rx) = handle(3, InterfaceKind::Udp, 4096);
        registry.register(h);
        let port = egress.port(InterfaceId(3)).unwrap();
        let mut left: VecDeque<Arc<[u8]>> = (0..300).map(|_| Arc::from(vec![1u8; 1000])).collect();
        assert_eq!(
            egress.offer(&port, EgressClass::Bulk, &mut left),
            Offered::Later
        );
        let queued = egress.depth().class(EgressClass::Bulk).queued_bytes;
        assert!((200_000..=256 * 1024).contains(&queued), "{queued}");
        assert!(drain(&mut rx).len() <= 3, "the rate holds");
        assert_eq!(egress.stats().class(EgressClass::Bulk).refused_packets, 0);
    }

    /// A removed interface is gone from here too, its channel with it.
    #[test]
    fn a_removed_interface_leaves_nothing_behind() {
        let egress = EgressScheduler::new();
        let mut registry = InterfaceRegistry::with_egress(Arc::clone(&egress));
        let (h, mut rx) = handle(3, InterfaceKind::Udp, 8);
        registry.register(h);
        let port = egress.port(InterfaceId(3)).unwrap();
        assert!(registry.remove(InterfaceId(3)));
        assert!(egress.port(InterfaceId(3)).is_none());
        drop(port);
        assert!(matches!(
            rx.try_recv(),
            Err(mpsc::error::TryRecvError::Disconnected)
        ));

        let (h, rx) = handle(4, InterfaceKind::Udp, 8);
        registry.register(h);
        let port = egress.port(InterfaceId(4)).unwrap();
        drop(rx);
        assert_eq!(
            egress.offer(&port, EgressClass::Bulk, &mut packets(1)),
            Offered::Gone
        );
    }
}
