//! +ciris: how a node's TCP connections find out how fast they may send, as the
//! kernel has it for each of them.
#![cfg(all(target_os = "linux", feature = "websocket"))]

use std::net::SocketAddr;
use std::os::fd::BorrowedFd;
use std::time::{Duration, Instant};

use leviculum_std::config::InterfaceConfig;
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use socket2::{SockAddr, SockRef};

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

/// The end of a connection that a server accepted, or the one that dialled it.
#[derive(Clone, Copy, PartialEq)]
enum End {
    Accepted,
    Dialled,
}

/// What the kernel says of all connections of this process with the server at
/// `port`, at this end of them.
fn kernel_says(port: u16, end: End) -> Vec<String> {
    let at = |addr: std::io::Result<SockAddr>| Some(addr.ok()?.as_socket()?.port());
    let mut found = Vec::new();
    for entry in std::fs::read_dir("/proc/self/fd").unwrap().flatten() {
        let Some(fd) = entry.file_name().to_str().and_then(|n| n.parse().ok()) else {
            continue;
        };
        // SAFETY: it is only asked about, and one that was closed since, or is no
        // socket, answers with an error.
        let fd = unsafe { BorrowedFd::borrow_raw(fd) };
        let socket = SockRef::from(&fd);
        let (Some(own), Some(peer)) = (at(socket.local_addr()), at(socket.peer_addr())) else {
            continue;
        };
        let is_it = match end {
            End::Accepted => own == port,
            End::Dialled => peer == port,
        };
        if let (true, Ok(name)) = (is_it, socket.tcp_congestion()) {
            let name = name.split(|b| *b == 0).next().unwrap();
            found.push(String::from_utf8(name.to_vec()).unwrap());
        }
    }
    found
}

/// Until it says that of so many of them, one for each of `want`.
async fn becomes(server: SocketAddr, end: End, want: &[&str]) {
    let by = Instant::now() + Duration::from_secs(20);
    loop {
        let says = kernel_says(server.port(), end);
        if says == want {
            return;
        }
        assert!(Instant::now() < by, "{says:?} instead of {want:?}");
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
}

struct Node {
    node: ReticulumNode,
    _storage: tempfile::TempDir,
}

impl Node {
    /// Where the TCP servers are, in their order, and then the WebSocket server.
    fn servers(&self) -> [SocketAddr; 3] {
        let [first, second] = ports::bound_tcp_addrs(&self.node.tcp_listen_addrs());
        let ws = ports::bound_tcp_addr(&self.node.websocket_listen_addrs());
        [first, second, ws]
    }
}

async fn start(builder: ReticulumNodeBuilder) -> Node {
    let storage = tempfile::tempdir().unwrap();
    let mut node = builder
        .enable_transport(false)
        .storage_path(storage.path().to_path_buf())
        .build()
        .await
        .unwrap();
    node.start().await.unwrap();
    Node {
        node,
        _storage: storage,
    }
}

/// A node with a TCP and a WebSocket server, and one more that was told its own.
fn servers(own: &str) -> ReticulumNodeBuilder {
    let told = InterfaceConfig {
        name: "told".into(),
        interface_type: "TCPServerInterface".into(),
        listen_ip: Some("127.0.0.1".into()),
        listen_port: Some(0),
        tcp_congestion_control: Some(own.into()),
        ..InterfaceConfig::default()
    };
    ReticulumNodeBuilder::new()
        .add_tcp_server(ports::LOOPBACK_ANY_PORT)
        .add_websocket_server(ports::LOOPBACK_ANY_PORT)
        .add_interface_config(told)
}

/// The host says it once, for every connection that the node accepts or dials,
/// at the start and later. A server that was told its own keeps to that, and
/// another node of the same process to the system's.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_host_says_how_its_connections_find_their_rate() {
    let read = |of| std::fs::read_to_string(format!("/proc/sys/net/ipv4/{of}")).unwrap();
    let system = read("tcp_congestion_control");
    let system = system.trim();
    let allowed = read("tcp_allowed_congestion_control");
    let Some(other) = allowed.split_whitespace().find(|name| *name != system) else {
        eprintln!("only {allowed} here: nothing to see");
        return;
    };

    let served = start(servers(system).tcp_congestion_control(other)).await;
    let [tcp, told, ws] = served.servers();
    let peers = start(servers(other)).await;
    let [peer_tcp, peer_told, peer_ws] = peers.servers();

    let url = |at: SocketAddr| format!("ws://{at}/");
    let dials = ReticulumNodeBuilder::new()
        .add_tcp_client(peer_tcp)
        .add_websocket_interface(url(peer_ws))
        .tcp_congestion_control(other);
    let dials = start(dials).await;
    let later =
        dials
            .node
            .spawn_tcp_client("later", &peer_told.ip().to_string(), peer_told.port(), None);
    let _later = later.unwrap();
    let plain = ReticulumNodeBuilder::new()
        .add_tcp_client(tcp)
        .add_websocket_interface(url(ws))
        .add_tcp_client(told);
    let _plain = start(plain).await;

    for (server, accepted, dialled) in [
        (tcp, other, system),
        (ws, other, system),
        (told, system, system),
        (peer_tcp, system, other),
        (peer_ws, system, other),
        (peer_told, other, other),
    ] {
        becomes(server, End::Accepted, &[accepted]).await;
        becomes(server, End::Dialled, &[dialled]).await;
    }
}
