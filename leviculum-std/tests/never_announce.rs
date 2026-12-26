//! +ciris (leviculum#47): a never-announced destination stays off every line of
//! a node as an application runs it.
//!
//! The paths one by one are in `leviculum-core/src/node/mvr_never_announce.rs`.
//! Here raw sockets read all a running node says on the line it dials, on a
//! connection it accepted and to a program on its shared instance. Each of them
//! asks for an ordinary destination of the node and for the marked one, the
//! dialled line is cut and comes back, the marked one is registered again
//! without the mark, and the node is started once more from the same storage.

use std::path::Path;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leviculum_core::framing::hdlc::{frame, DeframeResult, Deframer};
use leviculum_core::{AnnounceError, Destination, DestinationType, Direction, Identity};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::Error;
use rand_core::{OsRng, RngCore};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream, UnixStream};
use tokio::sync::mpsc;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

/// RNS.Destination.hash(None, "rnstransport", "path", "request").
const PATH_REQUEST_DEST: [u8; 16] = [
    0x6b, 0x9f, 0x66, 0x01, 0x4d, 0x98, 0x53, 0xfa, 0xab, 0x22, 0x0f, 0xba, 0x47, 0xd0, 0x27, 0x61,
];

/// Every packet the node said, and on which line.
type Heard = Arc<Mutex<Vec<(&'static str, Vec<u8>)>>>;

/// The far end of one of the node's lines.
struct Tap {
    line: &'static str,
    heard: Heard,
    say: mpsc::UnboundedSender<Vec<u8>>,
}

impl Tap {
    /// Dropping it closes the line.
    fn on(
        line: &'static str,
        stream: impl AsyncRead + AsyncWrite + Send + 'static,
        heard: &Heard,
    ) -> Self {
        let (say, mut said) = mpsc::unbounded_channel::<Vec<u8>>();
        let (mut from, mut to) = tokio::io::split(stream);
        let log = Arc::clone(heard);
        tokio::spawn(async move {
            let mut deframer = Deframer::new();
            let mut buf = [0u8; 4096];
            loop {
                tokio::select! {
                    n = from.read(&mut buf) => match n {
                        Ok(n) if n > 0 => {
                            for result in deframer.process(&buf[..n]) {
                                if let DeframeResult::Frame(packet) = result {
                                    log.lock().unwrap().push((line, packet));
                                }
                            }
                        }
                        _ => return,
                    },
                    packet = said.recv() => {
                        let Some(packet) = packet else { return };
                        let mut framed = Vec::new();
                        frame(&packet, &mut framed);
                        if to.write_all(&framed).await.is_err() {
                            return;
                        }
                    }
                }
            }
        });
        Self {
            line,
            heard: Arc::clone(heard),
            say,
        }
    }

    /// Ask for the way to `hash`, as an end node does.
    fn ask_for(&self, hash: &[u8; 16]) {
        let mut tag = [0u8; 16];
        OsRng.fill_bytes(&mut tag);
        let mut packet = vec![0x08, 0];
        packet.extend(PATH_REQUEST_DEST);
        packet.push(0);
        packet.extend(hash);
        packet.extend(tag);
        self.say.send(packet).expect("the line is up");
    }

    fn times_told(&self, about: &Known) -> usize {
        let heard = self.heard.lock().unwrap();
        heard
            .iter()
            .filter(|(line, packet)| *line == self.line && about.is_named_in(packet))
            .count()
    }

    /// Ask for both, the marked one first, until the other one is answered. An
    /// answer to the first would have been due before it.
    async fn ask_for_both(&self, hidden: &Known, open: &Known) {
        let before = self.times_told(open);
        self.ask_for(&hidden.hash);
        self.ask_for(&open.hash);
        self.is_told_again(open, before).await;
    }

    async fn is_told_again(&self, about: &Known, before: usize) {
        let end = Instant::now() + Duration::from_secs(20);
        while self.times_told(about) == before {
            assert!(Instant::now() < end, "{}: no announce", self.line);
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    }
}

/// What a frame about a destination has in it.
struct Known {
    identity: Identity,
    hash: [u8; 16],
}

impl Known {
    fn new() -> Self {
        let identity = Identity::generate(&mut OsRng);
        let hash = destination(&identity).hash().into_bytes();
        Self { identity, hash }
    }

    fn is_named_in(&self, packet: &[u8]) -> bool {
        let key = self.identity.public_key_bytes();
        let holds = |part: &[u8]| packet.windows(part.len()).any(|w| w == part);
        holds(&self.hash) || holds(&key[..32]) || holds(&key[32..])
    }
}

fn destination(identity: &Identity) -> Destination {
    Destination::new(
        Some(identity.clone()),
        Direction::In,
        DestinationType::Single,
        "ciris",
        &["derived"],
    )
    .expect("destination")
}

fn program_on(instance: &str) -> UnixStream {
    use std::os::linux::net::SocketAddrExt;
    let addr =
        std::os::unix::net::SocketAddr::from_abstract_name(format!("rns/{instance}").as_bytes())
            .expect("abstract name");
    let stream = std::os::unix::net::UnixStream::connect_addr(&addr).expect("attach");
    stream.set_nonblocking(true).expect("nonblocking");
    UnixStream::from_std(stream).expect("tokio stream")
}

async fn announce(node: &ReticulumNode, of: &Known) -> Result<(), Error> {
    node.announce_destination(&leviculum_core::DestinationHash::new(of.hash), None)
        .await
}

/// A node with both destinations and a tap on each of its lines.
async fn run_up(
    storage: &Path,
    instance: &str,
    dialled: &TcpListener,
    hidden: &Known,
    open: &Known,
    heard: &Heard,
) -> (ReticulumNode, [Tap; 3]) {
    let mut node = ReticulumNodeBuilder::new()
        .enable_transport(true)
        .storage_path(storage.to_path_buf())
        .share_instance(true)
        .instance_name(instance.to_string())
        .add_tcp_server(ports::LOOPBACK_ANY_PORT)
        .add_tcp_client(dialled.local_addr().expect("address"))
        .build()
        .await
        .expect("build");
    node.register_destination(destination(&hidden.identity).never_announced());
    node.register_destination(destination(&open.identity));
    node.start().await.expect("start");
    let listens_on = ports::bound_tcp_addr(&node.tcp_listen_addrs());
    let taps = [
        Tap::on("dialled", dialled.accept().await.expect("dialled").0, heard),
        Tap::on(
            "accepted",
            TcpStream::connect(listens_on).await.expect("connect"),
            heard,
        ),
        Tap::on("program", program_on(instance), heard),
    ];
    // Until the node has taken the two connections in.
    tokio::time::sleep(Duration::from_millis(500)).await;
    (node, taps)
}

#[tokio::test(flavor = "multi_thread")]
async fn no_line_of_a_running_node_hears_of_it() {
    let storage = tempfile::tempdir().expect("tempdir");
    let instance = format!("never47-{}", std::process::id());
    let dialled = TcpListener::bind(("127.0.0.1", 0)).await.expect("bind");
    let (hidden, open) = (Known::new(), Known::new());
    let heard = Heard::default();

    let (mut node, [line, accepted, program]) =
        run_up(storage.path(), &instance, &dialled, &hidden, &open, &heard).await;
    let refused = announce(&node, &hidden).await;
    assert!(
        matches!(refused, Err(Error::Announce(AnnounceError::NeverAnnounced))),
        "{refused:?}"
    );
    announce(&node, &open).await.expect("announce");
    for tap in [&line, &accepted, &program] {
        tap.is_told_again(&open, 0).await;
        tap.ask_for_both(&hidden, &open).await;
    }

    // The line it dials is cut and comes back, and hears the announces again.
    drop(line);
    let line = Tap::on("back", dialled.accept().await.expect("back").0, &heard);
    line.is_told_again(&open, 0).await;
    line.ask_for_both(&hidden, &open).await;

    // Set up anew by a host that forgets the mark.
    node.unregister_destination(&leviculum_core::DestinationHash::new(hidden.hash));
    accepted.ask_for_both(&hidden, &open).await;
    node.register_destination(destination(&hidden.identity));
    let refused = announce(&node, &hidden).await;
    assert!(
        matches!(refused, Err(Error::Announce(AnnounceError::NeverAnnounced))),
        "{refused:?}"
    );
    accepted.ask_for_both(&hidden, &open).await;
    node.stop().await.expect("stop");
    drop((node, line, accepted, program));

    let (mut node, taps) =
        run_up(storage.path(), &instance, &dialled, &hidden, &open, &heard).await;
    for tap in &taps {
        tap.ask_for_both(&hidden, &open).await;
    }
    tokio::time::sleep(Duration::from_secs(1)).await;
    node.stop().await.expect("stop");

    let heard = heard.lock().unwrap();
    let told: Vec<_> = heard
        .iter()
        .filter(|(_, packet)| hidden.is_named_in(packet))
        .collect();
    assert!(
        told.is_empty(),
        "{} packets name it: {told:02x?}",
        told.len()
    );
}
