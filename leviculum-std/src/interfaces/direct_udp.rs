//! Direct UDP interface: one punched socket, one peer (+ciris, leviculum#70).
//!
//! What a successful direct-link punch leaves behind. The socket is the one
//! that probed the facilitator and punched, so it owns the NAT mapping the
//! peer is sending to; the interface keeps that mapping alive and carries
//! Reticulum packets over it, one datagram per packet, like `UDPInterface`.
//!
//! Beyond a plain UDP interface it:
//! - accepts datagrams only from the punched peer address;
//! - keeps the pinhole open with a keepalive punch frame every
//!   [`KEEPALIVE_INTERVAL`], and goes down after [`INACTIVITY_TIMEOUT`] with
//!   nothing heard (the peer sends keepalives too, so silence means the path
//!   or the peer is gone);
//! - (+ciris) with a peer that runs the two-sided commit, probes every
//!   [`FAST_KEEPALIVE_INTERVAL`] with a sequenced punch frame the peer
//!   acks, and goes down after [`FAST_INACTIVITY_TIMEOUT`] of silence: a
//!   dead path is left in seconds, as ICE consent checks (RFC 7675) do,
//!   instead of minutes. With any other peer (rns-rs) the plain keepalive
//!   and timeout above stay, since its interface does not ack keepalives;
//! - (+ciris, leviculum#100) answers a NAT probe (a padded RNSP request)
//!   from the peer's IP address, on any port, so the peer can classify
//!   its NAT against this node from a fresh socket: never with more bytes
//!   than the request, at most [`PROBE_ANSWER_BURST`] at once and one per
//!   [`PROBE_ANSWER_REFILL`] after, and not at all when the host turned
//!   probe answering off;
//! - answers a late punch frame with its ack. The peer finishes punching
//!   only once it has seen an ack; if this side finished first and the one
//!   ack it sent was lost, the peer would otherwise punch into silence and
//!   fail while this side believed the path was up;
//! - (+ciris, leviculum#48) takes no more of the packets that anybody can send
//!   than from a neighbour on a connection ([`super::guard`]). Nothing is held
//!   against the peer's address, since whoever knows it can write it on theirs.
//!   Where the kernel can, it keeps everybody else's packets out of the socket.
//!
//! It is leaf-only (`transit: false`): it exists for one peer pair, and this
//! node relays nobody else's traffic across it.

use std::net::SocketAddr;
use std::sync::atomic::Ordering;
use std::sync::Arc;
use std::time::Duration;

use leviculum_core::direct_link::wire::{self, PunchKind, SessionId};
use leviculum_core::direct_link::DIRECT_LINK_MTU;
use leviculum_core::transport::InterfaceId;
use tokio::net::UdpSocket;
use tokio::sync::{mpsc, watch, Notify};
use tokio::time::Instant;

use super::guard::{Guard, Neighbour, Watch};
use super::udp_batch::{self, RunSender};
use super::udp_filter;
use super::{IncomingPacket, InterfaceCounters, InterfaceHandle, InterfaceInfo, OutgoingPacket};

/// How often the pinhole is refreshed, with a peer that does not run the
/// two-sided commit (rns-rs). +ciris (fourth review J): 15 s, not rns-rs's
/// 30: common NAT UDP mapping lifetimes run 30 to 120 s, and many carrier
/// NATs sit at the bottom of that range, so a 30 s refresh can arrive just
/// after the mapping went.
pub(crate) const KEEPALIVE_INTERVAL: Duration = Duration::from_secs(15);
/// Silence after which the direct path is declared dead, with a peer whose
/// keepalives are unsequenced (rns-rs): four of ITS 30 s keepalives, so one
/// lost does not drop the path (review pass 5, item 4: 60 s took one). Fast
/// liveness (FAST_*) is for a peer that acks sequenced probes.
pub(crate) const INACTIVITY_TIMEOUT: Duration = Duration::from_secs(120);
/// +ciris: the acked probe interval, and the silence after which the path
/// is dead (three missed probes, each answered by an ack and matched by the
/// peer's own), with a peer that acks them.
pub(crate) const FAST_KEEPALIVE_INTERVAL: Duration = Duration::from_secs(5);
pub(crate) const FAST_INACTIVITY_TIMEOUT: Duration = Duration::from_secs(15);

const CHANNEL_DEPTH: usize = 256;

/// The most packets one turn of the task takes from the event loop, and
/// about the most datagrams one turn takes from the socket, before the other
/// direction and the keepalive get theirs.
const BATCH: usize = 64;

/// +ciris (leviculum#100): NAT probes answered at once, and the wait that
/// earns one more. A probing peer sends at most three per server per probe.
pub(crate) const PROBE_ANSWER_BURST: u32 = 6;
pub(crate) const PROBE_ANSWER_REFILL: Duration = Duration::from_secs(2);

/// Timing knobs, overridable in tests.
#[derive(Clone, Copy)]
pub(crate) struct DirectUdpTiming {
    pub keepalive: Duration,
    pub inactivity: Duration,
    /// +ciris: keepalives carry a sequence number, so the peer acks them.
    pub sequenced: bool,
    /// +ciris (leviculum#100): answer the peer's NAT probes.
    pub answer_probes: bool,
}

impl DirectUdpTiming {
    /// +ciris: acked probes, for a peer that runs the two-sided commit.
    pub(crate) fn fast() -> Self {
        Self::fast_with(FAST_KEEPALIVE_INTERVAL, FAST_INACTIVITY_TIMEOUT)
    }

    /// +ciris (leviculum#99): the acked probes at a host-chosen interval and
    /// silence bound (`ReticulumNodeBuilder::direct_link_keepalive`).
    pub(crate) fn fast_with(keepalive: Duration, inactivity: Duration) -> Self {
        DirectUdpTiming {
            keepalive,
            inactivity,
            sequenced: true,
            answer_probes: true,
        }
    }
}

impl Default for DirectUdpTiming {
    fn default() -> Self {
        DirectUdpTiming {
            keepalive: KEEPALIVE_INTERVAL,
            inactivity: INACTIVITY_TIMEOUT,
            sequenced: false,
            answer_probes: true,
        }
    }
}

/// Bring a punched socket up as an interface.
///
/// Returns the handle for the event loop and an abort handle for the I/O
/// task; aborting it drops the incoming channel, which the loop reads as the
/// interface disconnecting. The task puts the largest path MTU probe it hears
/// acked into `acked` (+ciris, leviculum#133), and drops it when it ends. The
/// `guard` says how much the peer may send, and ends the path when the host
/// blocks its address (+ciris, leviculum#48).
#[allow(clippy::too_many_arguments)]
pub(crate) fn spawn_direct_udp_interface(
    id: InterfaceId,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    session: SessionId,
    token: [u8; 32],
    early: Vec<Vec<u8>>,
    timing: DirectUdpTiming,
    hw_mtu: Option<u32>,
    acked: watch::Sender<u32>,
    guard: &Arc<Guard>,
) -> (InterfaceHandle, tokio::task::AbortHandle) {
    let name = format!(
        "DirectPeer/{}",
        session[..4]
            .iter()
            .map(|b| format!("{b:02x}"))
            .collect::<String>()
    );
    let (incoming_tx, incoming_rx) = mpsc::channel(CHANNEL_DEPTH);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(CHANNEL_DEPTH);
    let counters = Arc::new(InterfaceCounters::new());
    counters.remote.set(peer);
    udp_batch::enlarge_receive_buffer(&socket);
    let now = std::time::Instant::now();
    let neighbour = Neighbour::by_udp(guard, now);
    counters.connects_from(Arc::clone(&neighbour));

    let task = tokio::spawn(direct_io_task(
        name.clone(),
        socket,
        peer,
        session,
        token,
        early,
        timing,
        incoming_tx,
        outgoing_rx,
        Arc::clone(&counters),
        acked,
        Watch::new(neighbour, now),
        guard.leads_to(peer.ip(), now),
    ));

    let handle = InterfaceHandle {
        info: InterfaceInfo {
            id,
            name,
            // Signals what the path-MTU probe found (+ciris, leviculum#104):
            // `DIRECT_LINK_MTU` or a smaller step, or nothing (base 500)
            // when no padded probe was acked. Unlike a UDPInterface
            // (Codeberg #357, which signals none because the reference's
            // does not) this one only exists between two nodes that ran the
            // DirectLink upgrade, so its far end is never a Python node.
            // Signalling none held a link BORN here (a derived one-hop
            // address, never announced) at 500 on a path that carries 1400.
            // A link that moves here is lowered by both ends to the smaller
            // of their probes' finds, carried in their COMPLETEs
            // (leviculum#107); with a peer that does not send one, to
            // `DIRECT_LINK_MTU` as before. Raised in the node when the path
            // shows more later (leviculum#133).
            hw_mtu: hw_mtu.map(|m| m.min(DIRECT_LINK_MTU)),
            is_local_client: false,
            bitrate: None,
            announce_cap_bitrate: None,
            tx_jitter_max_ms: None,
            tx_hold_spread_max_ms: None,
            acquisition: None,
            frame_turnaround_ms: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            kind: leviculum_core::traits::InterfaceKind::Udp,
            ingress_control: Some(false),
            transit: false,
            path_choice: leviculum_core::transport::PathChoice::Hops,
        },
        incoming: incoming_rx,
        outgoing: outgoing_tx,
        counters,
        credit: None,
        ready: super::ReadySignal::ready_immediate(),
        teardown: None,
        next_tag: None,
        egress: Default::default(),
    };
    (handle, task.abort_handle())
}

#[allow(clippy::too_many_arguments)]
async fn direct_io_task(
    name: String,
    socket: Arc<UdpSocket>,
    peer: SocketAddr,
    session: SessionId,
    token: [u8; 32],
    early: Vec<Vec<u8>>,
    timing: DirectUdpTiming,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    mut outgoing_rx: mpsc::Receiver<OutgoingPacket>,
    counters: Arc<InterfaceCounters>,
    acked: watch::Sender<u32>,
    mut watch: Watch,
    blocked: Arc<Notify>,
) {
    // What the peer sent while this end was still punching comes first.
    let now = std::time::Instant::now();
    for data in early.into_iter().filter(|data| watch.takes(data, now)) {
        counters
            .rx_bytes
            .fetch_add(data.len() as u64, Ordering::Relaxed);
        if incoming_tx
            .send(IncomingPacket {
                data,
                peer: None,
                radio: None,
            })
            .await
            .is_err()
        {
            return;
        }
    }
    let peer = crate::direct_link::canonical(peer);
    let send_to = crate::direct_link::on_socket(&socket, peer);
    if let Err(e) = udp_filter::let_in(&socket, [peer.ip().into()], 0.0) {
        tracing::debug!("{name}: the kernel drops nothing for this path: {e}");
    }
    let mut probe_seq: u32 = 0;
    let mut ear = Ear {
        peer,
        session,
        token,
        answers: timing
            .answer_probes
            .then(|| crate::direct_link::nat::Bucket::new(PROBE_ANSWER_BURST, PROBE_ANSWER_REFILL)),
        last_heard: Instant::now(),
        acked,
    };
    let mut keepalive_tick = tokio::time::interval(timing.keepalive);
    keepalive_tick.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // Apart from the keepalives, which a host may send much more rarely than
    // it wants to know that the path is dead (leviculum#99). Set when it is due
    // and not for each packet.
    let silence = tokio::time::sleep_until(ear.last_heard + timing.inactivity);
    tokio::pin!(silence);
    udp_batch::receive_runs(&socket);
    let mut sender = RunSender::default();
    let mut leaving: Vec<OutgoingPacket> = Vec::with_capacity(BATCH);
    let mut arrived: Vec<Vec<u8>> = Vec::with_capacity(BATCH);
    let mut replies: Vec<(Vec<u8>, SocketAddr)> = Vec::new();

    loop {
        tokio::select! {
            ready = socket.readable() => {
                if let Err(e) = ready {
                    tracing::debug!("{name}: recv error: {e}");
                    return;
                }
                let now = Instant::now();
                let mut more = true;
                // Counted by what is read, not by what is the peer's: anyone
                // can send here without a pause.
                for _ in 0..BATCH {
                    if arrived.len() >= BATCH {
                        break;
                    }
                    let read = udp_batch::try_recv(&socket, |frame, src| {
                        match ear.hear(frame, src, now) {
                            Heard::Packet if watch.takes(frame, now.into_std()) => {
                                arrived.push(frame.to_vec());
                            }
                            Heard::Reply(frame, to) => replies.push((frame, to)),
                            Heard::Packet | Heard::Nothing => {}
                        }
                    });
                    match read {
                        Ok(()) => {}
                        Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                            more = false;
                            break;
                        }
                        Err(e) => {
                            // ICMP unreachable surfaces here on some platforms
                            // as a one-off error; the inactivity timer decides
                            // death.
                            tracing::debug!("{name}: recv error: {e}");
                            break;
                        }
                    }
                }
                for (frame, to) in replies.drain(..) {
                    let to = crate::direct_link::on_socket(&socket, to);
                    let _ = socket.send_to(&frame, to).await;
                }
                for data in arrived.drain(..) {
                    counters
                        .rx_bytes
                        .fetch_add(data.len() as u64, Ordering::Relaxed);
                    let packet = IncomingPacket {
                        data,
                        peer: None,
                        radio: None,
                    };
                    if incoming_tx.send(packet).await.is_err() {
                        return;
                    }
                }
                if more {
                    // The rest of the node has its turn before the next batch.
                    tokio::task::yield_now().await;
                }
            }
            taken = outgoing_rx.recv_many(&mut leaving, BATCH) => {
                if taken == 0 {
                    // The loop dropped the handle: the interface was removed.
                    return;
                }
                counters.made_room(&leaving);
                let refused = sender
                    .send_all(&socket, send_to, &leaving, |n| {
                        counters.tx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                    })
                    .await;
                if let Some(e) = refused {
                    tracing::debug!("{name}: send error: {e}");
                }
                leaving.clear();
            }
            () = blocked.notified() => {
                tracing::info!("{name}: the host blocked the peer's address, direct path down");
                return;
            }
            () = &mut silence => {
                let dead_at = ear.last_heard + timing.inactivity;
                if Instant::now() < dead_at {
                    silence.as_mut().reset(dead_at);
                    continue;
                }
                // No address in the line (review item 9).
                tracing::info!(
                    "{name}: nothing from the peer for {:?}, direct path down",
                    timing.inactivity
                );
                return;
            }
            _ = keepalive_tick.tick() => {
                // Sequenced, the peer acks it, so silence means the path is
                // gone even while the link has nothing to say.
                let seq = if timing.sequenced {
                    probe_seq = probe_seq.wrapping_add(1) % wire::KEEPALIVE_SEQ;
                    probe_seq
                } else {
                    wire::KEEPALIVE_SEQ
                };
                let keepalive = wire::punch_frame(PunchKind::Punch, &session, &token, seq);
                let _ = socket.send_to(&keepalive, send_to).await;
            }
        }
    }
}

/// What one datagram on the punched socket turned out to be.
enum Heard {
    /// A Reticulum packet of the peer's, for the node.
    Packet,
    /// Something to answer, with the answer and where it goes.
    Reply(Vec<u8>, SocketAddr),
    /// Nothing to pass on: a frame of the path itself, or not the peer's.
    Nothing,
}

/// Tells the datagrams on the punched socket apart, and remembers when the
/// peer was last heard.
struct Ear {
    /// The punched peer, in canonical form.
    peer: SocketAddr,
    session: SessionId,
    token: [u8; 32],
    /// +ciris (leviculum#100): the budget for answering the peer's NAT
    /// probes; `None` when the host turned answering off.
    answers: Option<crate::direct_link::nat::Bucket>,
    last_heard: Instant,
    /// +ciris (leviculum#133): the largest path MTU probe heard acked.
    acked: watch::Sender<u32>,
}

impl Ear {
    fn hear(&mut self, frame: &[u8], src: SocketAddr, now: Instant) -> Heard {
        let src = crate::direct_link::canonical(src);
        if src != self.peer {
            // +ciris (leviculum#100): the peer probing its NAT from
            // a fresh socket; nobody else is answered.
            if let Some(budget) = self.answers.as_mut().filter(|_| src.ip() == self.peer.ip()) {
                if let Some(answer) =
                    leviculum_core::direct_link::nat::answer_peer_probe(frame, &src)
                {
                    if budget.take(now.into_std()) {
                        return Heard::Reply(answer, src);
                    }
                }
            }
            return Heard::Nothing;
        }
        // +ciris (re-review D/E): a knock is never data; drop it.
        if wire::is_knock(frame) {
            return Heard::Nothing;
        }
        let ack = |seq| {
            let frame = wire::punch_frame(PunchKind::Ack, &self.session, &self.token, seq);
            Heard::Reply(frame.to_vec(), self.peer)
        };
        // +ciris (leviculum#104): the peer probing the path's MTU.
        if wire::is_mtu_probe(frame) {
            let Some(seq) = wire::parse_mtu_probe(frame, &self.session, &self.token) else {
                return Heard::Nothing;
            };
            self.last_heard = now;
            return ack(seq);
        }
        if wire::punch_frame_kind(frame).is_some() {
            // Only a frame carrying this session's token is the peer
            // speaking; a stale or forged one must not keep a dead
            // path looking alive.
            let Some((kind, seq)) = wire::parse_punch_frame(frame, &self.session, &self.token)
            else {
                return Heard::Nothing;
            };
            self.last_heard = now;
            // +ciris (leviculum#133): one of this end's own probes of the
            // path's MTU, now or from before.
            if let (PunchKind::Ack, Some(size)) = (kind, wire::mtu_probe_acked_size(seq)) {
                self.acked
                    .send_if_modified(|most| size > core::mem::replace(most, size.max(*most)));
            }
            return if kind == PunchKind::Punch && seq != wire::KEEPALIVE_SEQ {
                ack(seq)
            } else {
                Heard::Nothing
            };
        }
        self.last_heard = now;
        if frame.is_empty() {
            Heard::Nothing
        } else {
            Heard::Packet
        }
    }
}

#[cfg(test)]
mod tests {
    use super::super::guard::packets::{announce, datagram, sealed};
    use super::*;
    use leviculum_core::direct_link::nat::rnsp_peer_request;

    const SESSION: SessionId = [1; 16];
    const TOKEN: [u8; 32] = [2; 32];
    const OTHER: [u8; 32] = [3; 32];

    fn punch(kind: PunchKind, token: &[u8; 32], seq: u32) -> Vec<u8> {
        wire::punch_frame(kind, &SESSION, token, seq).to_vec()
    }

    /// Every kind of datagram: what it is taken for, and whether it shows the
    /// path alive. A forged or stale frame must do neither.
    #[test]
    fn every_kind_of_datagram_is_taken_for_what_it_is() {
        let peer: SocketAddr = "192.0.2.1:4000".parse().unwrap();
        let mapped: SocketAddr = "[::ffff:192.0.2.1]:4000".parse().unwrap();
        let fresh: SocketAddr = "192.0.2.1:4001".parse().unwrap();
        let stranger: SocketAddr = "192.0.2.2:4000".parse().unwrap();
        let probe = wire::mtu_probe_frame(&SESSION, &TOKEN, 1400);
        let probe_seq = wire::parse_mtu_probe(&probe, &SESSION, &TOKEN).unwrap();
        let mut cut = probe.clone();
        cut.truncate(1300);
        let ack = |seq| Some((punch(PunchKind::Ack, &TOKEN, seq), peer));
        let nat = rnsp_peer_request(&[9; 16]).to_vec();
        let nat_answer = leviculum_core::direct_link::nat::answer_peer_probe(&nat, &fresh).unwrap();
        // What arrives, from where: is it a packet, what is answered, and
        // does it show the peer alive.
        type Case = (
            Vec<u8>,
            SocketAddr,
            bool,
            Option<(Vec<u8>, SocketAddr)>,
            bool,
        );
        let cases: Vec<Case> = vec![
            (vec![7; 200], peer, true, None, true),
            (vec![7; 200], mapped, true, None, true),
            (vec![7; 200], fresh, false, None, false),
            (vec![7; 200], stranger, false, None, false),
            (Vec::new(), peer, false, None, true),
            (vec![7; wire::KNOCK_LEN], peer, false, None, false),
            (
                punch(PunchKind::Punch, &TOKEN, 5),
                peer,
                false,
                ack(5),
                true,
            ),
            (
                punch(PunchKind::Punch, &TOKEN, wire::KEEPALIVE_SEQ),
                peer,
                false,
                None,
                true,
            ),
            (punch(PunchKind::Ack, &TOKEN, 5), peer, false, None, true),
            (punch(PunchKind::Punch, &OTHER, 5), peer, false, None, false),
            (probe, peer, false, ack(probe_seq), true),
            (cut, peer, false, None, false),
            (
                wire::mtu_probe_frame(&SESSION, &OTHER, 1400),
                peer,
                false,
                None,
                false,
            ),
            (nat.clone(), fresh, false, Some((nat_answer, fresh)), false),
            (nat, stranger, false, None, false),
        ];
        let start = Instant::now();
        for (n, (frame, src, packet, answer, alive)) in cases.into_iter().enumerate() {
            let mut ear = Ear {
                peer,
                session: SESSION,
                token: TOKEN,
                answers: Some(crate::direct_link::nat::Bucket::new(1, PROBE_ANSWER_REFILL)),
                last_heard: start,
                acked: watch::channel(0).0,
            };
            let now = start + Duration::from_secs(1);
            let heard = ear.hear(&frame, src, now);
            assert_eq!(matches!(heard, Heard::Packet), packet, "case {n}");
            let replied = match heard {
                Heard::Reply(frame, to) => Some((frame, to)),
                _ => None,
            };
            assert_eq!(replied, answer, "case {n}");
            assert_eq!(ear.last_heard == now, alive, "case {n}");
        }
    }

    /// Frames of the path itself inside a burst of the peer's packets, one
    /// as long as they are, so the kernel hands it over in the same run:
    /// the packets arrive alone and in order, and the frames get their acks.
    #[tokio::test]
    async fn a_burst_is_sorted_datagram_by_datagram() {
        let iface = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let to = iface.local_addr().unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut handle, task) = spawn_direct_udp_interface(
            InterfaceId(9),
            iface,
            peer.local_addr().unwrap(),
            SESSION,
            TOKEN,
            vec![vec![0xEE; 1400]],
            DirectUdpTiming::default(),
            None,
            watch::channel(0).0,
            &Guard::quiet(),
        );
        let packet = |n: u8| {
            let mut packet = datagram();
            packet.resize(1400, n);
            packet
        };
        let probe = wire::mtu_probe_frame(&SESSION, &TOKEN, 1400);
        let probe_seq = wire::parse_mtu_probe(&probe, &SESSION, &TOKEN).unwrap();
        let mut burst: Vec<Vec<u8>> = (1..40).map(packet).collect();
        burst.insert(20, probe);
        burst.insert(30, punch(PunchKind::Punch, &TOKEN, 5));
        burst.insert(31, Vec::new());
        burst.insert(32, vec![7; wire::KNOCK_LEN]);
        let mut sender = RunSender::default();
        assert!(sender.send_all(&peer, to, &burst, |_| {}).await.is_none());
        // The one held from before the interface existed comes first.
        let early = std::iter::once(vec![0xEE; 1400]);
        for (n, packet) in early.chain((1..40).map(packet)).enumerate() {
            let got = tokio::time::timeout(Duration::from_secs(5), handle.incoming.recv())
                .await
                .expect("every packet arrives")
                .unwrap();
            assert!(got.data == packet, "packet {n}");
        }
        assert_eq!(
            handle.counters.rx_bytes.load(Ordering::Relaxed),
            40 * 1400,
            "packets are counted, frames of the path are not"
        );
        let mut acked = Vec::new();
        let mut buf = [0u8; 2048];
        while acked.len() < 2 {
            let len = tokio::time::timeout(Duration::from_secs(5), peer.recv(&mut buf))
                .await
                .expect("both are acked")
                .unwrap();
            if let Some((PunchKind::Ack, seq)) =
                wire::parse_punch_frame(&buf[..len], &SESSION, &TOKEN)
            {
                acked.push(seq);
            }
        }
        assert_eq!(acked, [probe_seq, 5]);
        assert!(handle.incoming.try_recv().is_err(), "nothing else arrived");
        task.abort();
    }

    /// Strangers who send to the port without a pause do not keep the rest of
    /// the node from running: between two of the peer's packets with many
    /// datagrams of others in between, other tasks have their turn.
    #[tokio::test]
    async fn what_strangers_send_does_not_hold_the_node_up() {
        let bound = || UdpSocket::bind("127.0.0.1:0");
        let iface = Arc::new(bound().await.unwrap());
        let to = iface.local_addr().unwrap();
        let peer = bound().await.unwrap();
        // Two, so that the kernel makes no runs of what they send.
        let strangers = [bound().await.unwrap(), bound().await.unwrap()];
        peer.send_to(&[1; 100], to).await.unwrap();
        for n in 0..BATCH * 5 / 2 {
            strangers[n % 2].send_to(&[7; 20], to).await.unwrap();
        }
        peer.send_to(&[2; 100], to).await.unwrap();
        let (mut handle, task) = spawn_direct_udp_interface(
            InterfaceId(9),
            iface,
            peer.local_addr().unwrap(),
            SESSION,
            TOKEN,
            Vec::new(),
            DirectUdpTiming::default(),
            None,
            watch::channel(0).0,
            &Guard::quiet(),
        );
        let mut turns = Vec::new();
        for n in [1, 2] {
            let mut waited = 0;
            let packet = loop {
                match handle.incoming.try_recv() {
                    Ok(packet) => break packet,
                    Err(_) => tokio::task::yield_now().await,
                }
                waited += 1;
                assert!(waited < 1_000_000, "packet {n} is lost");
            };
            assert_eq!(packet.data[0], n);
            turns.push(waited);
        }
        assert!(turns[1] > 1, "{turns:?}");
        task.abort();
    }

    /// A path to `peer`, with what the test hears from it, and its other end.
    async fn path_to(
        peer: &UdpSocket,
        early: Vec<Vec<u8>>,
        guard: &Arc<Guard>,
    ) -> (InterfaceHandle, SocketAddr) {
        let iface = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let to = iface.local_addr().unwrap();
        let (handle, _) = spawn_direct_udp_interface(
            InterfaceId(9),
            iface,
            peer.local_addr().unwrap(),
            SESSION,
            TOKEN,
            early,
            DirectUdpTiming::default(),
            None,
            watch::channel(0).0,
            guard,
        );
        (handle, to)
    }

    /// Would catch: a peer that makes this node do as much key work as it can
    /// send, and one that loses a call's packets over it.
    #[tokio::test]
    async fn a_peer_brings_no_more_key_work_than_a_neighbour_may() {
        const EARLY: usize = 10;
        const SENDS: usize = 5_000;
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let began = Instant::now();
        let early = vec![sealed(0); EARLY];
        let (mut handle, to) = path_to(&peer, early, &Guard::quiet()).await;
        let mut takes = [0; 2];
        for _ in 0..SENDS / 50 {
            for _ in 0..50 {
                peer.send_to(&announce(0), to).await.unwrap();
            }
            peer.send_to(&datagram(), to).await.unwrap();
            loop {
                let next = tokio::time::timeout(Duration::from_secs(5), handle.incoming.recv());
                let packet = next.await.expect("the datagram comes").unwrap().data;
                let is_the_datagram = packet == datagram();
                takes[usize::from(is_the_datagram)] += 1;
                if is_the_datagram {
                    break;
                }
            }
        }
        let [key_work, datagrams] = takes;
        assert_eq!(datagrams, SENDS / 50);
        let since = (began.elapsed().as_secs_f64() * 1_000.0).ceil() as usize;
        assert!(
            (1_000..=1_001 + since).contains(&key_work),
            "{key_work} in {since} ms"
        );
        let counts = &handle.counters.neighbour().expect("the peer").counts;
        let refused = counts.refused.load(Ordering::Relaxed) as usize;
        assert_eq!(refused, EARLY + SENDS - key_work);
        assert_eq!(counts.wrong.load(Ordering::Relaxed), 0);
    }

    /// A stranger sends more than the socket holds before anybody reads. The
    /// peer's packet behind it arrives all the same. It is as long as theirs: a
    /// shorter one finds room where a longer one does not.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn strangers_do_not_fill_a_paths_socket() {
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let stranger = UdpSocket::bind("127.0.0.2:0").await.unwrap();
        let (mut handle, to) = path_to(&peer, Vec::new(), &Guard::quiet()).await;
        peer.send_to(&datagram(), to).await.unwrap();
        handle.incoming.recv().await.expect("the path is up");
        let packet = sealed(0);
        for _ in 0..udp_batch::SOCKET_BUFFER / 256 {
            // No turn for the path's task in here.
            stranger.try_send_to(&packet, to).unwrap();
        }
        assert_eq!(peer.try_send_to(&packet, to).unwrap(), packet.len());
        let next = tokio::time::timeout(Duration::from_secs(5), handle.incoming.recv());
        assert_eq!(next.await.expect("it is there").unwrap().data, sealed(0));
    }

    #[tokio::test]
    async fn a_path_ends_when_the_host_blocks_its_address() {
        let guard = Guard::quiet();
        let block = |ip: [u8; 4]| guard.block(ip.into(), None, std::time::Instant::now());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (mut handle, to) = path_to(&peer, Vec::new(), &guard).await;
        block([127, 0, 0, 2]);
        peer.send_to(&datagram(), to).await.unwrap();
        assert!(handle.incoming.recv().await.is_some(), "somebody else's");

        block([127, 0, 0, 1]);
        let end = tokio::time::timeout(Duration::from_secs(5), handle.incoming.recv());
        assert!(end.await.expect("it ends").is_none());
        // One that comes up when the block is there already ends as well.
        let (mut handle, _) = path_to(&peer, Vec::new(), &guard).await;
        let end = tokio::time::timeout(Duration::from_secs(5), handle.incoming.recv());
        assert!(end.await.expect("it ends").is_none());
    }

    /// The other direction: what the event loop queued leaves in order and is
    /// counted, a packet over the path's size among them.
    #[tokio::test]
    async fn queued_packets_leave_in_order_and_are_counted() {
        let iface = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let (handle, task) = spawn_direct_udp_interface(
            InterfaceId(9),
            iface,
            peer.local_addr().unwrap(),
            SESSION,
            TOKEN,
            Vec::new(),
            DirectUdpTiming::default(),
            None,
            watch::channel(0).0,
            &Guard::quiet(),
        );
        let lens: Vec<usize> = (0..200usize)
            .map(|n| match n % 10 {
                9 => 300,
                5 => 3000,
                _ => 1400,
            })
            .collect();
        let mut buf = [0u8; 4096];
        for (n, want) in lens.iter().enumerate() {
            // Fifty at a time, which any receive buffer holds.
            if n % 50 == 0 {
                for (n, len) in lens.iter().enumerate().skip(n).take(50) {
                    let packet = OutgoingPacket {
                        ph: None,
                        data: vec![n as u8; *len].into(),
                        high_priority: false,
                        peer: None,
                    };
                    handle.outgoing.send(packet).await.unwrap();
                }
            }
            // Keepalive frames of the path come in between.
            let len = loop {
                let len = tokio::time::timeout(Duration::from_secs(5), peer.recv(&mut buf))
                    .await
                    .expect("every packet arrives")
                    .unwrap();
                if wire::punch_frame_kind(&buf[..len]).is_none() {
                    break len;
                }
            };
            assert_eq!((len, buf[0]), (*want, n as u8), "packet {n}");
        }
        assert_eq!(
            handle.counters.tx_bytes.load(Ordering::Relaxed),
            lens.iter().sum::<usize>() as u64
        );
        task.abort();
    }

    /// leviculum#99: with a long interval nothing is sent inside it, and a dead
    /// path is still found in time. The limit used to be looked at only when a
    /// keepalive was due.
    #[tokio::test]
    async fn a_dead_path_is_found_between_two_keepalives() {
        let iface = Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap());
        let to = iface.local_addr().unwrap();
        let peer = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        const LIMIT: Duration = Duration::from_millis(600);
        let (mut handle, _task) = spawn_direct_udp_interface(
            InterfaceId(9),
            iface,
            peer.local_addr().unwrap(),
            SESSION,
            TOKEN,
            Vec::new(),
            DirectUdpTiming::fast_with(Duration::from_secs(60), LIMIT),
            None,
            watch::channel(0).0,
            &Guard::quiet(),
        );
        // What the peer sends puts the end off.
        for _ in 0..4 {
            tokio::time::sleep(LIMIT / 3).await;
            peer.send_to(&[7; 100], to).await.unwrap();
            assert!(handle.incoming.recv().await.is_some());
        }
        let last = Instant::now();
        let end = tokio::time::timeout(Duration::from_secs(10), handle.incoming.recv());
        assert!(end.await.expect("a dead path ends").is_none());
        let took = last.elapsed();
        assert!(took > LIMIT * 9 / 10 && took < LIMIT * 5, "{took:?}");
        let mut buf = [0; 2048];
        let mut sent = 0;
        while peer.try_recv(&mut buf).is_ok() {
            sent += 1;
        }
        assert_eq!(sent, 1, "one keepalive when it began, and none since");
    }

    /// Would catch: a direct path that holds no more than the system gives a
    /// socket by itself. How much it gives when asked differs, so another socket
    /// that asks says it.
    #[tokio::test]
    async fn a_direct_paths_socket_holds_a_large_picture() {
        let bound = || async { Arc::new(UdpSocket::bind("127.0.0.1:0").await.unwrap()) };
        let (socket, other) = (bound().await, bound().await);
        let other = socket2::SockRef::from(&*other);
        let plain = other.recv_buffer_size().unwrap();
        let _ = other.set_recv_buffer_size(udp_batch::SOCKET_BUFFER);
        let peer = socket.local_addr().unwrap();
        let (_handle, task) = spawn_direct_udp_interface(
            InterfaceId(7),
            Arc::clone(&socket),
            peer,
            [1; 16],
            [2; 32],
            Vec::new(),
            DirectUdpTiming::default(),
            None,
            watch::channel(0).0,
            &Guard::quiet(),
        );
        let has = socket2::SockRef::from(&*socket).recv_buffer_size().unwrap();
        assert_eq!(has, other.recv_buffer_size().unwrap());
        assert!(has >= plain);
        let sends = |s: &socket2::SockRef<'_>| s.send_buffer_size().unwrap();
        assert_eq!(sends(&socket2::SockRef::from(&*socket)), sends(&other));
        task.abort();
    }
}
