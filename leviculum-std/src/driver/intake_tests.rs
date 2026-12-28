//! What comes in is taken in the order it came but for what costs a key
//! operation, which waits behind the rest (+ciris, leviculum#48).

use std::io::Write;
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::framing::hdlc::append_frame;
use leviculum_core::packet::PacketType;
use leviculum_core::traits::{InterfaceKind, InterfaceMode};
use leviculum_core::transport::PathChoice;
use leviculum_core::{Destination, DestinationType, Direction, Identity, InterfaceId};
use rand_core::{OsRng, RngCore};
use tokio::sync::mpsc;

use super::{recv_any, RecvEvent, ReticulumNodeBuilder};
use crate::interfaces::guard::PeerLimits;
use crate::interfaces::IncomingPacket;
use crate::interfaces::{
    InterfaceCounters, InterfaceHandle, InterfaceInfo, InterfaceRegistry, OutgoingPacket,
    ReadySignal,
};
use crate::sync_ext::MutexRecover;

/// An announce of nobody's, and a packet of a link. The second byte says which.
fn announce(n: u8) -> IncomingPacket {
    packet(PacketType::Announce as u8, n)
}

fn of_a_link(n: u8) -> IncomingPacket {
    packet((DestinationType::Link as u8) << 2, n)
}

fn packet(flags: u8, n: u8) -> IncomingPacket {
    let mut data = vec![0; 60];
    data[..2].copy_from_slice(&[flags, n]);
    IncomingPacket {
        data,
        peer: None,
        radio: None,
    }
}

/// The driver's end of some interfaces, and the other ends of their channels.
struct Lines {
    registry: InterfaceRegistry,
    ends: Vec<Option<mpsc::Sender<IncomingPacket>>>,
    _out: Vec<mpsc::Receiver<OutgoingPacket>>,
    remove: mpsc::Receiver<InterfaceId>,
    _remover: mpsc::Sender<InterfaceId>,
}

impl Lines {
    /// One for each, as `like` makes it of a plain one.
    fn new(count: usize, like: impl Fn(&mut InterfaceHandle)) -> Self {
        let (remover, remove) = mpsc::channel(1);
        let mut lines = Self {
            registry: InterfaceRegistry::new(),
            ends: Vec::new(),
            _out: Vec::new(),
            remove,
            _remover: remover,
        };
        for id in 0..count {
            let (inc_tx, inc_rx) = mpsc::channel(256);
            let (out_tx, out_rx) = mpsc::channel(4);
            let mut handle = InterfaceHandle {
                next_tag: None,
                egress: Default::default(),
                info: InterfaceInfo {
                    transit: true,
                    id: InterfaceId(id),
                    name: format!("line {id}"),
                    hw_mtu: None,
                    is_local_client: false,
                    bitrate: None,
                    announce_cap_bitrate: None,
                    tx_jitter_max_ms: None,
                    tx_hold_spread_max_ms: None,
                    acquisition: None,
                    frame_turnaround_ms: None,
                    ifac: None,
                    mode: InterfaceMode::default(),
                    kind: InterfaceKind::Unknown,
                    ingress_control: None,
                    path_choice: PathChoice::Hops,
                },
                incoming: inc_rx,
                outgoing: out_tx,
                counters: Arc::new(InterfaceCounters::new()),
                credit: None,
                ready: ReadySignal::ready_immediate(),
                teardown: None,
            };
            like(&mut handle);
            lines.registry.register(handle);
            lines.ends.push(Some(inc_tx));
            lines._out.push(out_rx);
        }
        lines
    }

    fn comes(&self, on: usize, packet: IncomingPacket) {
        let end = self.ends[on].as_ref().expect("this line is closed");
        assert!(end.try_send(packet).is_ok());
    }

    /// What the loop gets next: on which line, whether it is of a link, and
    /// which one. A line that closed has no packet.
    async fn next(&mut self) -> (usize, Option<(bool, u8)>) {
        match recv_any(&mut self.registry, &mut self.remove).await {
            RecvEvent::Packet(id, packet) => {
                let of_a_link = packet.data[0] == of_a_link(0).data[0];
                (id.0, Some((of_a_link, packet.data[1])))
            }
            RecvEvent::Disconnected(id, _) => {
                self.registry.remove(id);
                (id.0, None)
            }
        }
    }

    /// Everything there is now.
    async fn all(&mut self) -> Vec<(usize, Option<(bool, u8)>)> {
        let mut all = Vec::new();
        while let Ok(next) = tokio::time::timeout(Duration::from_millis(50), self.next()).await {
            all.push(next);
        }
        all
    }
}

/// A call's packets that come behind a flood on the same line are not kept
/// waiting for it, though it is the last they bring.
#[tokio::test]
async fn packets_of_a_link_go_ahead_of_announces_that_came_before_them() {
    for closes in [false, true] {
        let mut lines = Lines::new(1, |_| {});
        for n in 0..200 {
            lines.comes(0, announce(n));
        }
        for n in 0..5 {
            lines.comes(0, of_a_link(n));
        }
        if closes {
            lines.ends[0] = None;
        }
        let all = lines.all().await;
        let place = |packet| all.iter().position(|(_, got)| *got == Some(packet));
        for n in 0..5 {
            let at = place((true, n)).expect("a link's packet is lost");
            assert!(at < 20, "number {n} came as number {at}");
        }
        let announces: Vec<u8> = all
            .iter()
            .filter_map(|(_, got)| got.filter(|(of_a_link, _)| !of_a_link))
            .map(|(_, n)| n)
            .collect();
        assert_eq!(announces, Vec::from_iter(0..200), "all, in their order");
    }
}

/// However much else there is, what waits has its turn.
#[tokio::test]
async fn announces_have_their_turn_beside_a_call() {
    let mut lines = Lines::new(2, |_| {});
    for n in 0..5 {
        lines.comes(0, announce(n));
    }
    let mut announces = Vec::new();
    for _ in 0..2_000 {
        // There is always one of these.
        lines.comes(1, of_a_link(0));
        if let (_, Some((false, n))) = lines.next().await {
            announces.push(n);
        }
    }
    assert_eq!(announces, [0, 1, 2, 3, 4]);
}

/// Tokio lets a task take 128 packets, and then every channel says that it is
/// empty. That does not make it the turn of what waits.
#[tokio::test]
async fn a_task_that_had_its_share_does_not_take_the_lines_for_empty() {
    let mut lines = Lines::new(2, |_| {});
    lines.comes(0, announce(0));
    lines.comes(0, announce(1));
    assert_eq!(lines.next().await, (0, Some((false, 0))));
    // The node is busy with it, so the call has the next 30 ms.
    std::thread::sleep(Duration::from_millis(10));
    let since = Instant::now();
    for n in 0..200 {
        lines.comes(1, of_a_link(n));
    }
    for n in 0..200 {
        let next = lines.next().await;
        if since.elapsed() >= Duration::from_millis(30) {
            return;
        }
        assert_eq!(next, (1, Some((true, n))));
    }
    assert_eq!(lines.next().await, (0, Some((false, 1))));
}

/// What waits goes with the interface it came in on.
#[tokio::test]
async fn an_interface_that_is_taken_away_leaves_nothing_to_do() {
    let mut lines = Lines::new(2, |_| {});
    for n in 0..3 {
        lines.comes(0, announce(n));
    }
    lines.comes(1, announce(3));
    assert_eq!(lines.next().await, (0, Some((false, 0))));
    lines.registry.remove(InterfaceId(0));
    assert_eq!(lines.all().await, [(1, Some((false, 3)))]);
}

/// A node that somebody asks for more links than it can make: whatever else runs
/// on its thread has its turn meanwhile, and what found no room is counted.
#[tokio::test]
async fn a_flood_leaves_the_thread_to_others_and_is_counted() {
    // One connection may ask for all of them: this is about what comes after.
    let mut node = ReticulumNodeBuilder::new()
        .add_tcp_server(([127, 0, 0, 1], 0).into())
        .peer_limits(PeerLimits::new().key_work(0))
        .build()
        .await
        .unwrap();
    node.start().await.unwrap();
    let identity = Some(Identity::generate(&mut OsRng));
    let (way, kind) = (Direction::In, DestinationType::Single);
    let mut dest = Destination::new(identity, way, kind, "intake", &[]).unwrap();
    dest.set_accepts_links(true);
    let to = *dest.hash();
    node.register_destination(dest);
    // Each has a key of its own to agree on. The one to sign with has to be one:
    // every second 32 bytes are none, and their request makes no link.
    let mut keys = Identity::generate(&mut OsRng).public_key_bytes();
    let mut requests = Vec::new();
    for _ in 0..6_000 {
        OsRng.fill_bytes(&mut keys[..32]);
        let mut request = vec![PacketType::LinkRequest as u8, 0];
        request.extend_from_slice(to.as_bytes());
        request.push(0);
        request.extend_from_slice(&keys);
        append_frame(&request, &mut requests);
    }
    let at = node.tcp_listen_addrs()[0];
    let stranger = std::thread::spawn(move || {
        let mut line = std::net::TcpStream::connect(at).unwrap();
        // The node may be gone before it has read them all.
        let _ = line.write_all(&requests);
        line
    });

    let core = Arc::clone(&node.inner);
    let others = tokio::spawn(async move {
        let mut turns = 0;
        while core.lock_recover().link_count() < 1_000 {
            turns += 1;
            tokio::task::yield_now().await;
        }
        turns
    });
    let turns = tokio::time::timeout(Duration::from_secs(60), others).await;
    let stats = node.plane_stats();
    let Ok(turns) = turns.map(Result::unwrap) else {
        let links = node.inner.lock_recover().link_count();
        panic!("{links} links, and no more to come: {stats:?}");
    };
    assert!(turns > 100, "{turns} turns for 1,000 links");
    assert!(stats.key_work_shed_total > 0);
    assert_eq!(stats.control_capacity, 256, "as it was asked for");
    node.stop().await.unwrap();
    drop(stranger.join());
}

/// What a line brought before it closed is taken before the loop hears that it
/// did, and what another brought is not held back by it.
#[tokio::test]
async fn a_line_that_closes_is_heard_of_after_what_it_brought() {
    let mut lines = Lines::new(2, |_| {});
    lines.comes(0, announce(0));
    lines.comes(0, of_a_link(1));
    lines.comes(0, announce(2));
    lines.comes(1, announce(3));
    lines.ends[0] = None;
    let all = lines.all().await;
    let of_the_first: Vec<_> = all.iter().filter(|(on, _)| *on == 0).collect();
    assert_eq!(of_the_first.len(), 4, "{all:?}");
    assert_eq!(*of_the_first[3], (0, None));
    assert!(all.contains(&(1, Some((false, 3)))));
}

/// What it left has its turns, as if the line were still there. In one go it would
/// keep everybody else waiting.
#[tokio::test]
async fn what_a_closed_line_left_keeps_nobody_waiting() {
    let mut lines = Lines::new(2, |_| {});
    for n in 0..60 {
        lines.comes(0, announce(n));
    }
    lines.ends[0] = None;
    for n in 0..5 {
        lines.comes(1, of_a_link(n));
    }
    let all = lines.all().await;
    for n in 0..5 {
        let at = all.iter().position(|got| *got == (1, Some((true, n))));
        assert!(at.is_some_and(|at| at < 20), "{n} is lost or late: {all:?}");
    }
    assert_eq!((all.len(), all.last()), (66, Some(&(0, None))));
}

/// Many lines that close with something left keep nobody waiting either: whoever
/// is behind them has three quarters of the time. Nor do they keep the node from
/// what they left, when nobody else is there. (Tokio counts each time that one says
/// it is closed, and lets a task hear 128 of them in one go.)
#[tokio::test]
async fn many_closed_lines_keep_nobody_waiting() {
    const CLOSED: usize = 300;
    let mut lines = Lines::new(CLOSED + 1, |_| {});
    for on in 0..CLOSED {
        for n in 0..5 {
            lines.comes(on, announce(n));
        }
        lines.ends[on] = None;
    }
    for n in 0..100 {
        lines.comes(CLOSED, of_a_link(n));
    }
    let mut came = Vec::new();
    let mut asked = 0;
    loop {
        let mut next = std::pin::pin!(lines.next());
        let next = std::future::poll_fn(|cx| {
            asked += 1;
            std::future::Future::poll(next.as_mut(), cx)
        });
        let Ok((on, got)) = tokio::time::timeout(Duration::from_millis(50), next).await else {
            break;
        };
        came.push((on == CLOSED, got));
        if matches!(got, Some((false, _))) {
            // The node looks at an announce.
            let began = Instant::now();
            while began.elapsed() < Duration::from_micros(100) {
                std::hint::spin_loop();
            }
        }
    }
    for n in 0..100 {
        let at = came.iter().position(|got| *got == (true, Some((true, n))));
        assert!(at.is_some_and(|at| at < 250), "{n} is lost or late: {at:?}");
    }
    // The node has all that they brought, and then hears of each that it closed.
    let closed = came.iter().filter(|(_, got)| got.is_none()).count();
    assert_eq!((came.len(), closed), (100 + 6 * CLOSED, CLOSED));
    // It did not ask them over and over in between.
    assert!(asked < 2 * came.len(), "asked {asked} times");
}

/// A task that has taken all it may in one go is called again, also when the last
/// thing it did was to hear of the last line that it has closed.
#[tokio::test]
async fn what_waits_is_taken_when_the_last_line_has_closed() {
    for count in 126..=130 {
        let mut lines = Lines::new(count, |_| {});
        for on in 0..count {
            lines.comes(on, announce(0));
            lines.ends[on] = None;
        }
        assert_eq!(lines.all().await.len(), 2 * count, "{count}");
    }
}

/// What the node has to unmask first says nothing here, and what a program on
/// this host sends waits for the node as it did.
#[tokio::test]
async fn masked_lines_and_programs_of_this_host_keep_their_order() {
    let masked = |handle: &mut InterfaceHandle| handle.egress.masked = true;
    let of_this_host = |handle: &mut InterfaceHandle| handle.info.is_local_client = true;
    for like in [masked, of_this_host] as [fn(&mut InterfaceHandle); 2] {
        let mut lines = Lines::new(1, like);
        lines.comes(0, announce(0));
        lines.comes(0, of_a_link(1));
        lines.comes(0, announce(2));
        let order: Vec<_> = lines.all().await;
        let expected = [(false, 0), (true, 1), (false, 2)].map(|packet| (0, Some(packet)));
        assert_eq!(order, expected);
    }
}
