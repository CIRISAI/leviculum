//! +ciris (leviculum#132): a stop its caller gives up on. A host puts a
//! timeout round `stop_shared()`, and the future is dropped wherever the stop
//! had got to. Each thing a stop can be held up by is tried here, and any
//! moment between, with each thing a host may do next.

use std::future::Future;
use std::net::{SocketAddr, TcpListener};
use std::sync::atomic::AtomicBool;
use std::sync::Arc;
use std::time::{Duration, Instant};

use leviculum_core::link::LinkId;
use leviculum_core::node::NodeEvent;
use leviculum_core::traits::Storage as _;
use leviculum_core::{Destination, DestinationHash, DestinationType, Direction, Identity};

use crate::driver::{ReticulumNode, ReticulumNodeBuilder};
use crate::error::Error;
#[cfg(feature = "port-mapping")]
use crate::port_mapping::tests::against_fakes::{FakePmp, PmpBehaviour, PMP_PORT};
use crate::port_mapping::PortMappingConfig;
use crate::sync_ext::MutexRecover;

/// From giving up to closed sockets: the 0.7 s a stop has left, and a margin
/// for a busy machine that stays below the shortest bound a stop has when
/// nobody gives up on it, the radios' two seconds.
const SOON: Duration = Duration::from_millis(1900);

/// What holds a stop up when its caller gives up on it.
#[derive(Debug, Clone, Copy, PartialEq)]
enum HeldUpBy {
    /// Nothing: given up this long after its first poll.
    Nothing(Duration),
    /// An event loop that does not come to its end.
    EventLoop,
    /// The event loop's thread, which waits for the core lock a host's call
    /// holds: nothing on the node's runtime moves, its timers included.
    CoreLock,
    /// A router that has gone quiet, so a deletion is never confirmed.
    #[cfg(feature = "port-mapping")]
    Router,
    /// A radio that does not say goodbye.
    Radio,
    /// A blocking call on the node's runtime, such as a DNS lookup.
    Runtime,
    /// The disk.
    Disk,
}

/// What the host does once it has given up.
#[derive(Debug, Clone, Copy, PartialEq)]
enum Then {
    /// Nothing: the run ends by itself.
    Waits,
    /// Stops again, which waits for that.
    StopsAgain,
    /// Starts at once, on the same port.
    StartsAgain,
    /// Drops the node.
    DropsIt,
}

const THEN: [Then; 4] = [
    Then::Waits,
    Then::StopsAgain,
    Then::StartsAgain,
    Then::DropsIt,
];

fn unmapped() -> PortMappingConfig {
    PortMappingConfig {
        enabled: false,
        ..Default::default()
    }
}

/// The listener and four ports more: they are deleted one after the other,
/// and a quiet router takes a second for each.
#[cfg(feature = "port-mapping")]
fn at_the_fake_router() -> PortMappingConfig {
    use crate::port_mapping::{MappingMethod, MappingProtocol};
    PortMappingConfig {
        gateway: Some("127.0.0.1".parse().unwrap()),
        methods: vec![MappingMethod::Pcp, MappingMethod::NatPmp],
        extra_ports: (1..5).map(|p| (MappingProtocol::Udp, p)).collect(),
        ..PortMappingConfig::enabled()
    }
}

/// Needs [`PMP_PORT`].
#[cfg(feature = "port-mapping")]
async fn fake_router() -> FakePmp {
    FakePmp::start(PmpBehaviour {
        speaks_pcp: false,
        external: "203.0.113.7".parse().unwrap(),
        assign: None,
        lifetime: 7200,
    })
    .await
    .expect("UDP 127.0.0.1:5351 is free")
}

/// A listener on every address, above the range the OS hands out by itself:
/// the node comes back on this port, and nothing must take it meanwhile.
fn listener_above_the_ephemeral_range() -> TcpListener {
    use std::sync::atomic::{AtomicU16, Ordering};
    static NEXT: AtomicU16 = AtomicU16::new(0);
    let start = std::process::id() as u16;
    for _ in 0..4000 {
        let n = start.wrapping_add(NEXT.fetch_add(1, Ordering::Relaxed));
        if let Ok(l) = TcpListener::bind(("0.0.0.0", 61_000 + n % 4_000)) {
            return l;
        }
    }
    panic!("no free port in 61000..65000");
}

/// Sockets this machine still has open on the local TCP port: the listener
/// and every accepted connection. One the kernel only keeps for the protocol
/// (TIME_WAIT and the like) has no inode any more.
#[cfg(target_os = "linux")]
fn open_sockets(port: u16) -> usize {
    std::fs::read_to_string("/proc/net/tcp")
        .expect("/proc/net/tcp")
        .lines()
        .skip(1)
        .filter(|line| {
            let f: Vec<&str> = line.split_whitespace().collect();
            f[1].ends_with(&format!(":{port:04X}")) && f[9] != "0"
        })
        .count()
}

/// Elsewhere: whether the port can be bound again.
#[cfg(not(target_os = "linux"))]
fn open_sockets(port: u16) -> usize {
    usize::from(TcpListener::bind(("0.0.0.0", port)).is_err())
}

async fn until(what: &str, within: Duration, mut done: impl FnMut() -> bool) {
    let deadline = Instant::now() + within;
    while !done() {
        assert!(Instant::now() < deadline, "not within {within:?}: {what}");
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
}

/// A server a client has a link to, which has learnt an identity it has not
/// written to disk and, where asked, holds a port mapping at a fake router.
struct Rig {
    server: Arc<ReticulumNode>,
    _client: ReticulumNode,
    port: u16,
    /// The traffic-counter thread's flag; the thread holds the only other
    /// handle to it.
    counter: Arc<AtomicBool>,
    learnt: DestinationHash,
    storage: tempfile::TempDir,
    _client_storage: tempfile::TempDir,
}

impl Rig {
    async fn new(port_mapping: PortMappingConfig) -> Rig {
        let mapped = port_mapping.enabled;
        let listener = listener_above_the_ephemeral_range();
        let port = listener.local_addr().unwrap().port();
        let storage = tempfile::tempdir().unwrap();
        let server = ReticulumNodeBuilder::new()
            .enable_transport(false)
            .add_tcp_server_listener(listener)
            .port_mapping(port_mapping)
            .storage_path(storage.path().to_path_buf())
            .build()
            .await
            .expect("server");
        let identity = Identity::generate(&mut rand_core::OsRng);
        let signing_key: [u8; 32] = identity.public_key_bytes()[32..64].try_into().unwrap();
        let mut dest = Destination::new(
            Some(identity),
            Direction::In,
            DestinationType::Single,
            "given_up",
            &["stop"],
        )
        .unwrap();
        dest.set_accepts_links(true);
        let hash = *dest.hash();
        server.register_destination(dest);
        let server = Arc::new(server);
        server.start_shared().await.expect("start");
        if mapped {
            until("the ports are mapped", Duration::from_secs(20), || {
                let mappings = server.port_mappings();
                !mappings.is_empty() && mappings.iter().all(|m| m.state.is_held())
            })
            .await;
        }

        let (client, client_storage) = link_to(port, &server, hash, signing_key).await;
        let learnt = DestinationHash::new([0xA5; 16]);
        server.remember_identity(learnt, Identity::generate(&mut rand_core::OsRng));
        let counter = {
            let run = server.run.lock_recover();
            Arc::clone(&run.traffic_counter.as_ref().expect("counter").stop)
        };
        Rig {
            server,
            _client: client,
            port,
            counter,
            learnt,
            storage,
            _client_storage: client_storage,
        }
    }

    /// The identity the server learnt is in the file its next start reads.
    fn on_disk(&self) -> bool {
        crate::storage::Storage::new(self.storage.path())
            .ok()
            .is_some_and(|s| s.get_identity(self.learnt.as_bytes()).is_some())
    }

    fn closed(&self) -> bool {
        open_sockets(self.port) == 0
    }

    fn assert_nothing_left(&self, when: &str) {
        assert!(self.closed(), "{when}: sockets left open");
        assert_eq!(
            Arc::strong_count(&self.counter),
            1,
            "{when}: the traffic counter's thread is still there"
        );
        assert!(self.on_disk(), "{when}: what was learnt is not on disk");
        let mappings = self.server.port_mappings();
        assert!(
            mappings.iter().all(|m| !m.state.is_held()),
            "{when}: a mapping nobody renews is still reported held: {mappings:?}"
        );
    }
}

/// A client with an established link to `hash` on the server at `port`.
async fn link_to(
    port: u16,
    server: &ReticulumNode,
    hash: DestinationHash,
    signing_key: [u8; 32],
) -> (ReticulumNode, tempfile::TempDir) {
    let storage = tempfile::tempdir().unwrap();
    let mut client = ReticulumNodeBuilder::new()
        .enable_transport(false)
        .enable_port_mapping(false)
        .add_tcp_client(SocketAddr::from(([127, 0, 0, 1], port)))
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .expect("client");
    let mut events = client.take_event_receiver().unwrap();
    client.start().await.expect("client start");
    client
        .wait_for_interfaces_ready(Duration::from_secs(10))
        .await
        .expect("client connected");
    // Asked for again until heard: the server may not have registered the
    // connection yet.
    let mut heard = false;
    for _ in 0..80 {
        let _ = server.announce_destination(&hash, None).await;
        let announce = async {
            while let Some(ev) = events.recv().await {
                if matches!(ev, NodeEvent::AnnounceReceived { .. }) {
                    return;
                }
            }
        };
        if tokio::time::timeout(Duration::from_millis(250), announce)
            .await
            .is_ok()
        {
            heard = true;
            break;
        }
    }
    assert!(heard, "the client hears the server");
    let link = client.connect(&hash, &signing_key).await.expect("connect");
    let established = client.await_link_established(link.link_id());
    tokio::time::timeout(Duration::from_secs(20), established)
        .await
        .expect("in time")
        .expect("established");
    (client, storage)
}

/// Run `stop` until it is `there`, and drop it. `false` when it was done
/// before that. The drop is inside the caller's async context, which is where
/// a host's timeout drops it.
async fn give_up(
    stop: impl Future<Output = Result<(), Error>>,
    there: impl FnMut() -> bool,
) -> bool {
    let there = until("the stop gets there", Duration::from_secs(20), there);
    tokio::select! {
        biased;
        done = stop => {
            done.expect("the stop");
            false
        }
        () = there => true,
    }
}

/// One stop held up, given up on, and what follows.
async fn given_up_on(held_up_by: HeldUpBy, then: Then) {
    let what = format!("held up by {held_up_by:?}, then {then:?}");
    let rig = match held_up_by {
        #[cfg(feature = "port-mapping")]
        HeldUpBy::Router => {
            let router = fake_router().await;
            let rig = Rig::new(at_the_fake_router()).await;
            drop(router);
            rig
        }
        _ => Rig::new(unmapped()).await,
    };
    let node = &rig.server;
    // Lets go of whatever holds the stop up, once that has to end.
    let (release, held) = std::sync::mpsc::channel::<()>();
    let mut radio = None;
    let mut quiet = None;
    let stop = node.stop_shared();
    let given_up = match held_up_by {
        HeldUpBy::Nothing(after) => {
            let given_up_at = Instant::now() + after;
            give_up(stop, || Instant::now() >= given_up_at).await
        }
        HeldUpBy::EventLoop => {
            let runtime = node.running().expect("running").runtime;
            let endless = runtime.spawn(std::future::pending());
            node.run.lock_recover().runner_handle = Some(endless);
            give_up(stop, || true).await
        }
        HeldUpBy::CoreLock => {
            let core = Arc::clone(&node.inner);
            let (locked, is_locked) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let _core = core.lock_recover();
                locked.send(()).unwrap();
                // Past what the stop has left once it is given up on.
                std::thread::sleep(Duration::from_millis(900));
            });
            is_locked.recv().unwrap();
            give_up(stop, || true).await
        }
        #[cfg(feature = "port-mapping")]
        HeldUpBy::Router => {
            until("the router is gone", Duration::from_secs(5), || {
                quiet = std::net::UdpSocket::bind("127.0.0.1:5351").ok();
                quiet.is_some()
            })
            .await;
            let quiet = quiet.as_ref().unwrap();
            quiet.set_nonblocking(true).unwrap();
            give_up(stop, || quiet.recv_from(&mut [0; 64]).is_ok()).await
        }
        HeldUpBy::Radio => {
            radio = Some(node.goodbyes.token());
            // Written once the event loop is out, which leaves the radio.
            give_up(stop, || rig.on_disk()).await
        }
        HeldUpBy::Runtime => {
            let runtime = node.running().expect("running").runtime;
            runtime.spawn_blocking(move || held.recv());
            give_up(stop, || rig.closed()).await
        }
        HeldUpBy::Disk => {
            let held = std::sync::Mutex::new(held);
            let hook = Arc::new(move || {
                let _ = held.lock().unwrap().recv();
            });
            node.inner
                .lock_recover()
                .storage_mut()
                .set_flush_io_hook(hook);
            let ended = || rig.closed() && Arc::strong_count(&rig.counter) == 1;
            give_up(stop, ended).await
        }
    };
    if !given_up {
        // Done before it could be given up on: a stop as it should be.
        assert!(matches!(held_up_by, HeldUpBy::Nothing(_)), "{what}");
        rig.assert_nothing_left("an orderly stop");
        return;
    }

    assert!(!node.is_running(), "{what}");
    let let_go = std::thread::spawn(move || {
        std::thread::sleep(Duration::from_millis(200));
        drop(release);
    });
    if then != Then::StartsAgain {
        // Whatever comes next, and without it.
        until(&format!("{what}: closed"), SOON, || rig.closed()).await;
    }
    match then {
        Then::Waits => {
            until(&format!("{what}: ended"), SOON, || {
                rig.on_disk() && Arc::strong_count(&rig.counter) == 1
            })
            .await;
            rig.assert_nothing_left(&what);
        }
        Then::StopsAgain => {
            node.stop_shared().await.expect("second stop");
            rig.assert_nothing_left(&what);
        }
        Then::StartsAgain => {
            node.start_shared()
                .await
                .unwrap_or_else(|e| panic!("{what}: {e:?}"));
            assert!(node.is_running(), "{what}");
            // What the first run left would take the second one's waits with
            // it on its way out.
            tokio::time::sleep(Duration::from_millis(100)).await;
            let never = node.await_link_established(&LinkId::new([7; 16]));
            assert!(
                tokio::time::timeout(Duration::from_millis(20), never)
                    .await
                    .is_err(),
                "{what}: the first run closed the second run's waits"
            );
            assert_eq!(Arc::strong_count(&rig.counter), 1, "{what}");
            drop((radio.take(), quiet.take()));
            node.stop_shared().await.expect("stop");
            rig.assert_nothing_left(&what);
        }
        Then::DropsIt => {
            let Rig { server, port, .. } = rig;
            drop(server);
            assert_eq!(open_sockets(port), 0, "{what}");
        }
    }
    let_go.join().unwrap();
}

/// All of `cases`, a few at a time: each takes most of a second.
async fn all_of(cases: impl IntoIterator<Item = (HeldUpBy, Then)>) {
    let places = Arc::new(tokio::sync::Semaphore::new(8));
    let mut running = tokio::task::JoinSet::new();
    for (held_up_by, then) in cases {
        let places = Arc::clone(&places);
        running.spawn(async move {
            let _place = places.acquire().await;
            given_up_on(held_up_by, then).await
        });
    }
    while let Some(done) = running.join_next().await {
        if let Err(e) = done {
            std::panic::resume_unwind(e.into_panic());
        }
    }
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_given_up_on_wherever_it_is_held_up_ends_the_run_all_the_same() {
    let held_up_by = [
        HeldUpBy::EventLoop,
        HeldUpBy::CoreLock,
        HeldUpBy::Radio,
        HeldUpBy::Runtime,
        HeldUpBy::Disk,
    ];
    all_of(held_up_by.into_iter().flat_map(|h| THEN.map(|t| (h, t)))).await;
}

/// The moments between, on a stop nothing holds up: it takes some 30 ms.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_given_up_on_at_any_moment_ends_the_run_all_the_same() {
    let after = [0, 1, 3, 10, 25, 30, 40].map(Duration::from_millis);
    all_of(
        after
            .into_iter()
            .flat_map(|a| THEN.map(|t| (HeldUpBy::Nothing(a), t))),
    )
    .await;
}

/// The slowest thing a stop waits for, twelve seconds at worst, and the one a
/// host's timeout most often meets.
#[cfg(feature = "port-mapping")]
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stop_given_up_on_while_the_router_is_quiet_ends_the_run_all_the_same() {
    let _port = PMP_PORT.lock().await;
    for then in THEN {
        given_up_on(HeldUpBy::Router, then).await;
    }
}

/// The event loop's end is awaited too, and its panic was a second way out
/// of the stop with the runtime still in hand.
#[tokio::test]
async fn a_panicked_event_loop_is_reported_once_everything_has_ended() {
    let rig = Rig::new(unmapped()).await;
    {
        let mut run = rig.server.run.lock_recover();
        let runtime = run.runtime.as_ref().unwrap().handle().clone();
        run.runner_handle = Some(runtime.spawn(async { panic!("made to, by a test") }));
    }
    let said = rig.server.stop_shared().await;
    assert!(
        matches!(&said, Err(Error::Config(e)) if e.contains("runner panicked")),
        "{said:?}"
    );
    rig.assert_nothing_left("after the panic");
}

/// Whatever drops a run while the runtime is still in it, a panic say.
#[tokio::test]
async fn a_run_dropped_in_an_async_context_closes_its_sockets() {
    let runtime = tokio::runtime::Builder::new_multi_thread()
        .worker_threads(1)
        .enable_all()
        .build()
        .unwrap();
    let listener = listener_above_the_ephemeral_range();
    let port = listener.local_addr().unwrap().port();
    listener.set_nonblocking(true).unwrap();
    runtime.spawn(async move {
        let listener = tokio::net::TcpListener::from_std(listener).unwrap();
        let _ = listener.accept().await;
    });
    let (dispatch, _) = tokio::sync::mpsc::channel(1);
    let mut run = super::RunState::new(crate::driver::ActionTx::detached(dispatch));
    run.runtime = Some(runtime);
    assert_eq!(open_sockets(port), 1);
    drop(run);
    until("closed", SOON, || open_sockets(port) == 0).await;
}
