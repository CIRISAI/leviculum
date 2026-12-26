//! Many sealed packets for one interface at once (+ciris).
//!
//! A bulk session seals its packets away from the node ([`crate::bulk`]) and
//! hands them over here: past the event loop and `dispatch_actions`, which
//! take one packet at a time, but not past the scheduler. With a rate set, or
//! with anything waiting for the interface, they queue by the priority of
//! their streams ([`super::lanes`]). Otherwise a batch goes to the
//! interface's channel under one lock.
//!
//! Such a session always has more to send. Left alone it would keep the
//! channel full, and a full channel refuses the node's own packets and in the
//! end opens the interface's circuit (leviculum#66). So bulk fills a channel
//! up to its half and no further.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::time::Instant;

use leviculum_core::egress::{FrameClass, FrameHint};
use leviculum_core::traits::InterfaceKind;
use leviculum_core::transport::InterfaceId;
use tokio::sync::futures::Notified;
use tokio::sync::mpsc::{self, error::TrySendError};

use super::{exempt, Desk, EgressClass, EgressScheduler, Left, State, StreamPacket};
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
    /// It, or its queue, took them all.
    All,
    /// Its channel took some or none; the rest waits for [`Port::room`].
    Some,
    /// It is gone.
    Gone,
}

impl Port {
    pub(crate) fn kind(&self) -> InterfaceKind {
        self.kind
    }

    #[cfg(test)]
    pub(super) fn channel(&self) -> mpsc::Sender<OutgoingPacket> {
        self.tx.clone()
    }

    /// What bulk leaves of the channel to others.
    fn half(&self) -> usize {
        self.tx.max_capacity() / 2
    }

    /// Whether bulk could go into the channel now.
    pub(crate) fn has_room(&self) -> bool {
        self.tx.capacity() > self.half()
    }

    /// Resolves when the interface has next taken packets off its channel.
    /// Not every kind says so: a caller waits a millisecond at most and looks
    /// again.
    pub(crate) fn room(&self) -> Notified<'_> {
        self.counters.room()
    }

    /// Send of `packets`, in their order, what the channel takes until it has
    /// room for `keep` only. Says how many went, and leaves them there.
    fn fill(&self, keep: usize, packets: &VecDeque<StreamPacket>) -> (Offered, usize) {
        for (sent, packet) in packets.iter().enumerate() {
            if self.tx.capacity() <= keep {
                return (Offered::Some, sent);
            }
            match self.tx.try_send(outgoing(Arc::clone(&packet.data))) {
                Ok(()) => {}
                Err(TrySendError::Full(_)) => return (Offered::Some, sent),
                Err(TrySendError::Closed(_)) => return (Offered::Gone, sent),
            }
        }
        (Offered::All, packets.len())
    }
}

pub(super) fn outgoing(data: Arc<[u8]>) -> OutgoingPacket {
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

    /// For the session at `desk`, once it has what arrived and before it
    /// looks at that: hand it what of its packets left, and say how many
    /// bytes of streams the queue takes from it. `None`: nothing waits, what
    /// is offered goes on to the interface.
    pub(crate) fn look(
        &self,
        port: Option<&Port>,
        desk: &Desk,
        left: &mut Vec<Left>,
    ) -> Option<usize> {
        let st = self.state.lock_recover();
        let room = desk.look(st.rate_bps.map(|r| r as f64 / 8.0), left);
        room.filter(|_| port.is_some_and(|port| !exempt(port.kind)))
    }

    /// Hand the packets of the session at `desk` to an interface, in their
    /// order. What its channel does not take stays in `packets`; if anything
    /// has to wait here, all of them do.
    pub(crate) fn offer(
        &self,
        port: &Port,
        desk: &Arc<Desk>,
        packets: &mut VecDeque<StreamPacket>,
    ) -> Offered {
        self.offer_at(Instant::now(), port, desk, packets)
    }

    pub(super) fn offer_at(
        &self,
        now: Instant,
        port: &Port,
        desk: &Arc<Desk>,
        packets: &mut VecDeque<StreamPacket>,
    ) -> Offered {
        if packets.is_empty() {
            return Offered::All;
        }
        if exempt(port.kind) {
            let (offered, sent) = port.fill(port.half(), packets);
            desk.pass(packets.range(..sent));
            packets.drain(..sent);
            return offered;
        }
        let mut st = self.state.lock_recover();
        st.refill(now);
        if st.goes_straight(port) {
            let (offered, sent) = port.fill(port.half(), packets);
            st.passed(EgressClass::Bulk, packets.range(..sent));
            desk.pass(packets.range(..sent));
            packets.drain(..sent);
            return offered;
        }
        if port.tx.is_closed() {
            return Offered::Gone;
        }
        let i = st.queue_for(port.id, &port.tx);
        for packet in packets.drain(..) {
            st.push_stream(i, desk, packet, now);
        }
        // What may go does so here, and the pump sees to the rest.
        if st.run(now).next.is_some() {
            self.ensure_pump();
            drop(st);
            self.notify.notify_one();
        }
        Offered::All
    }

    /// Hand over packets that only acknowledge, ahead of all that is not as
    /// urgent as they are. What is not taken is dropped, for the next one says
    /// the same and more.
    pub(crate) fn answer(&self, port: &Port, packets: &mut VecDeque<StreamPacket>) -> Offered {
        let answers = std::mem::take(packets);
        if exempt(port.kind) {
            return port.fill(0, &answers).0;
        }
        {
            let mut st = self.state.lock_recover();
            if st.goes_straight(port) {
                let (offered, sent) = port.fill(0, &answers);
                st.passed(EgressClass::Proof, answers.range(..sent));
                return offered;
            }
        }
        let hint = FrameHint {
            class: FrameClass::Proof,
            dst: [0; 16],
            fingerprint: 0,
        };
        for packet in answers {
            let packet = outgoing(packet.data);
            if self.submit(port.id, &port.tx, Some(hint), packet).is_err() {
                break;
            }
        }
        match port.tx.is_closed() {
            true => Offered::Gone,
            false => Offered::All,
        }
    }
}

impl State {
    /// Whether what is for `port` need not wait here for anything.
    fn goes_straight(&self, port: &Port) -> bool {
        self.rate_bps.is_none() && !self.ifaces.iter().any(|q| q.id == port.id)
    }

    /// `packets` went straight to their interface.
    fn passed<'a>(
        &mut self,
        class: EgressClass,
        packets: impl IntoIterator<Item = &'a StreamPacket>,
    ) {
        for packet in packets {
            self.on_sent(class, class.tier(), packet.data.len());
            self.stats.direct_packets += 1;
        }
    }
}

#[cfg(test)]
pub(super) mod tests {
    use super::*;
    use crate::interfaces::{InterfaceRegistry, ReadySignal};

    pub(crate) fn handle(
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

    /// A packet of `len` bytes, all of them `mark`.
    pub(crate) fn packet(mark: u8, len: usize, priority: u8) -> StreamPacket {
        StreamPacket {
            data: Arc::from(vec![mark; len]),
            number: Some(u64::from(mark)),
            priority,
            since: None,
        }
    }

    fn packets(n: u8) -> VecDeque<StreamPacket> {
        (0..n).map(|i| packet(i, 100, 2)).collect()
    }

    pub(crate) fn drain(rx: &mut mpsc::Receiver<OutgoingPacket>) -> Vec<u8> {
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
            let desk = Desk::new(Arc::default());

            let mut left = packets(6);
            let offered = egress.offer(&port, &desk, &mut left);
            assert_eq!((offered, left.len()), (Offered::Some, 2));
            let mut quick = packets(5);
            let offered = egress.answer(&port, &mut quick);
            assert_eq!((offered, quick.len()), (Offered::Some, 0));
            assert_eq!(drain(&mut rx), [0, 1, 2, 3, 0, 1, 2, 3]);
            let offered = egress.offer(&port, &desk, &mut left);
            assert_eq!((offered, left.len()), (Offered::All, 0));
            assert_eq!(drain(&mut rx), [4, 5]);
            // Without a rate nothing waits, and all have left.
            let mut left = Vec::new();
            assert_eq!(egress.look(Some(&port), &desk, &mut left), None);
            let left: Vec<u64> = left.iter().map(|left| left.number).collect();
            assert_eq!(left, [0, 1, 2, 3, 4, 5]);
            // With one they do, unless they never go through the uplink.
            egress.set_rate(Some(8_000_000));
            let room = egress.look(Some(&port), &desk, &mut Vec::new());
            assert_eq!(room.is_some(), kind == InterfaceKind::Tcp);
            if kind == InterfaceKind::Tcp {
                let stats = egress.stats();
                let bulk = stats.class(EgressClass::Bulk);
                assert_eq!((bulk.sent_packets, bulk.sent_bytes), (6, 600));
                assert_eq!(stats.class(EgressClass::Proof).sent_packets, 4);
                assert_eq!(bulk.refused_packets, 0);
            }
        }
    }

    /// With a rate, bulk goes through the queue and waits its turn there.
    #[tokio::test]
    async fn bulk_is_paced_when_a_rate_is_set() {
        let egress = EgressScheduler::new();
        egress.set_rate(Some(1_000));
        let mut registry = InterfaceRegistry::with_egress(Arc::clone(&egress));
        let (h, mut rx) = handle(3, InterfaceKind::Udp, 4096);
        registry.register(h);
        let port = egress.port(InterfaceId(3)).unwrap();
        let desk = Desk::new(Arc::default());
        let mut left: VecDeque<StreamPacket> = (0..100).map(|n| packet(n, 1000, 2)).collect();
        assert_eq!(egress.offer(&port, &desk, &mut left), Offered::All);
        assert!(left.is_empty());
        let sent = drain(&mut rx).len() as u64;
        assert!((1..=3).contains(&sent), "the rate holds: {sent}");
        let depth = egress.depth().class(EgressClass::Bulk);
        assert_eq!(depth.queued_bytes, (100 - sent) * 1000);
        assert_eq!(depth.queued_packets, 100 - sent);
        assert_eq!(egress.stats().class(EgressClass::Bulk).refused_packets, 0);
        // More would only wait.
        let mut left = Vec::new();
        assert_eq!(egress.look(Some(&port), &desk, &mut left), Some(0));
        assert_eq!(left.len() as u64, sent);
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
        let desk = Desk::new(Arc::default());
        for rate in [None, Some(1_000_000)] {
            egress.set_rate(rate);
            let offered = egress.offer(&port, &desk, &mut packets(1));
            assert_eq!(offered, Offered::Gone);
            assert_eq!(egress.answer(&port, &mut packets(1)), Offered::Gone);
        }
    }
}
