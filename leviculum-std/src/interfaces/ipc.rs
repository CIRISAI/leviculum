//! Where the shared instance's two channels live, and the sockets on them.
//!
//! A shared instance serves a data channel (`rns/<instance>`, HDLC-framed
//! packets, see `local.rs`) and an RPC channel (`rns/<instance>/rpc`, the
//! `multiprocessing.connection` protocol, see `rpc/mod.rs`). Python puts both
//! on the abstract AF_UNIX socket by default and moves BOTH to TCP loopback,
//! on any platform, when the config says `shared_instance_type = tcp`, or on a
//! platform without AF_UNIX (`reference/Reticulum/RNS/Reticulum.py:683-694`,
//! the RPC address at `:348-353`). The ports are `shared_instance_port` and
//! `instance_control_port`, 37428 and 37429 by default, and on the TCP path the
//! instance name plays no part.
//!
//! This module is the one place that turns a channel name and a
//! [`SharedInstanceTransport`] into an endpoint, binds it and dials it, so the
//! listener, the clients and the socket a diagnostic names cannot disagree.
//!
//! Platform support: Linux (abstract Unix sockets) and TCP loopback on Linux
//! are the tested paths. The macOS/BSD filesystem-socket fallback and the
//! Windows TCP-loopback fallback are community-supported and are not
//! exercised by our CI.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::pin::Pin;
use std::sync::Mutex;
use std::task::{Context, Poll};

use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};

use crate::config::ReticulumConfig;
use crate::error::Error;
use crate::sync_ext::MutexRecover;

/// Python's `local_interface_port`, the data channel's default TCP port
/// (`reference/Reticulum/RNS/Reticulum.py:284`).
pub(crate) const DEFAULT_DATA_PORT: u16 = 37428;

/// Python's `local_control_port`, the RPC channel's default TCP port
/// (`reference/Reticulum/RNS/Reticulum.py:285`).
pub(crate) const DEFAULT_CONTROL_PORT: u16 = 37429;

/// How long a client waits on the first of two ports before it asks the
/// second. A listener answers a loopback connect at once, and Windows takes
/// two seconds to say that there is none.
const FIRST_PORT_BOUND: std::time::Duration = std::time::Duration::from_millis(250);

/// How a process serves or reaches a shared instance.
///
/// The default is the abstract AF_UNIX socket keyed by the instance name
/// (TCP loopback on Windows, where there is no AF_UNIX). Built from a config
/// with [`SharedInstanceTransport::from_config`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct SharedInstanceTransport {
    /// Both channels on TCP loopback (`shared_instance_type = tcp`).
    pub tcp: bool,
    /// `shared_instance_port`; `None` is 37428.
    pub data_port: Option<u16>,
    /// `instance_control_port`; `None` is 37429.
    pub control_port: Option<u16>,
}

impl SharedInstanceTransport {
    /// The transport a `[reticulum]` section names, as rnsd reads it.
    pub fn from_config(reticulum: &ReticulumConfig) -> Self {
        Self {
            tcp: reticulum.shared_instance_type.as_deref() == Some("tcp"),
            data_port: reticulum.shared_instance_port,
            control_port: reticulum.instance_control_port,
        }
    }

    /// Whether a shared instance named `instance_name` listens on its data
    /// channel under this transport: a connect that succeeds, closed again
    /// at once, as a client that attached and left. For a program that runs
    /// beside a daemon when there is one and on a node of its own when not
    /// (loquax's mailbox, 1354). Needs no runtime: on a loopback transport
    /// the connect succeeds or fails at once.
    pub fn answers(&self, instance_name: &str) -> bool {
        self.endpoint(&format!("rns/{instance_name}"))
            .probe()
            .is_ok()
    }

    /// What a failed bind of the channel `abstract_name` means to whoever
    /// runs the daemon: where it was to listen, and the key that moves it.
    pub(crate) fn bind_error(&self, abstract_name: &str, source: io::Error) -> Error {
        let endpoint = self.endpoint(abstract_name);
        if !self.tcp && !cfg!(windows) {
            let message = format!("cannot listen on {endpoint}: {source}");
            return Error::Io(io::Error::new(source.kind(), message));
        }
        let key = if abstract_name.ends_with("/rpc") {
            "instance_control_port"
        } else {
            "shared_instance_port"
        };
        if source.kind() == io::ErrorKind::PermissionDenied {
            let endpoint = endpoint.to_string();
            return Error::SharedInstancePortReserved { endpoint, key };
        }
        let message = format!("cannot listen on {endpoint} ({key}): {source}");
        Error::Io(io::Error::new(source.kind(), message))
    }

    /// The address of the channel `abstract_name` (`rns/<instance>` or
    /// `rns/<instance>/rpc`) as an operator reads it: `@rns/<name>` for the
    /// Linux abstract socket, the file on another Unix, `127.0.0.1:<port>`
    /// on the TCP path, two of them where the second port is a fallback. For
    /// a client tool's failure message.
    pub fn describe(&self, abstract_name: &str) -> String {
        self.endpoint(abstract_name).to_string()
    }

    /// The endpoint of the channel `abstract_name` (`rns/<instance>` or
    /// `rns/<instance>/rpc`) under this transport.
    pub(crate) fn endpoint(&self, abstract_name: &str) -> IpcEndpoint {
        let is_rpc = abstract_name.ends_with("/rpc");
        if self.tcp {
            // Python's rule exactly: the configured port or its default, the
            // instance name unused.
            let port = if is_rpc {
                self.control_port.unwrap_or(DEFAULT_CONTROL_PORT)
            } else {
                self.data_port.unwrap_or(DEFAULT_DATA_PORT)
            };
            return IpcEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, port)));
        }
        #[cfg(windows)]
        {
            self.endpoint_without_af_unix(abstract_name)
        }
        #[cfg(unix)]
        {
            IpcEndpoint::Unix(abstract_name.to_string())
        }
    }

    /// The endpoint where there is no AF_UNIX (Windows) and the config does
    /// not say `tcp`.
    #[cfg_attr(not(any(test, windows)), allow(dead_code))]
    fn endpoint_without_af_unix(&self, abstract_name: &str) -> IpcEndpoint {
        use super::local::{resolve_loopback_port, second_loopback_port};
        let data = self.data_port.unwrap_or(0);
        let control = self.control_port.unwrap_or(0);
        let at = |port| SocketAddr::from((Ipv4Addr::LOCALHOST, port));
        let first = at(resolve_loopback_port(abstract_name, data, control));
        match second_loopback_port(abstract_name, data, control) {
            Some(second) => IpcEndpoint::TcpByName(first, at(second)),
            None => IpcEndpoint::Tcp(first),
        }
    }
}

/// The transport this process's client tools dial when nobody says
/// otherwise. A client tool sets it once from the config it read
/// ([`set_shared_instance_transport`]); a daemon never reads it, it takes its
/// transport from its own config through the node builder.
static PROCESS_TRANSPORT: Mutex<SharedInstanceTransport> = Mutex::new(SharedInstanceTransport {
    tcp: false,
    data_port: None,
    control_port: None,
});

/// Point this process's shared-instance clients (the RPC queries and a node
/// built without a config) at `transport`. A client tool calls it with the
/// transport of the config it read, so it dials where an rnsd or lnsd built
/// from that config listens.
pub fn set_shared_instance_transport(transport: SharedInstanceTransport) {
    *PROCESS_TRANSPORT.lock_recover() = transport;
}

/// The transport set by [`set_shared_instance_transport`], else the default.
pub fn shared_instance_transport() -> SharedInstanceTransport {
    *PROCESS_TRANSPORT.lock_recover()
}

/// One shared-instance channel's address.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) enum IpcEndpoint {
    /// The abstract socket name without the NUL (`rns/<instance>`), or on a
    /// non-Linux Unix the same name mapped to a file under the temp dir.
    #[cfg(unix)]
    Unix(String),
    /// TCP loopback.
    Tcp(SocketAddr),
    /// TCP loopback at a port hashed from the instance name, and where to go
    /// instead when the system has that port reserved (leviculum#110).
    #[cfg_attr(not(any(test, windows)), allow(dead_code))]
    TcpByName(SocketAddr, SocketAddr),
}

#[cfg(all(unix, not(target_os = "linux")))]
fn filesystem_socket_path(abstract_name: &str) -> std::path::PathBuf {
    std::env::temp_dir().join(format!("leviculum-{}", abstract_name.replace('/', "-")))
}

impl std::fmt::Display for IpcEndpoint {
    /// Spelled for an operator's eyes: `@rns/<name>` for the Linux abstract
    /// socket (the form `ss -xlp` prints), the file on other Unixes, the
    /// `127.0.0.1:<port>` of the TCP path.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        match self {
            #[cfg(target_os = "linux")]
            IpcEndpoint::Unix(name) => write!(f, "@{name}"),
            #[cfg(all(unix, not(target_os = "linux")))]
            IpcEndpoint::Unix(name) => write!(f, "{}", filesystem_socket_path(name).display()),
            IpcEndpoint::Tcp(addr) => write!(f, "{addr}"),
            IpcEndpoint::TcpByName(addr, instead) => write!(f, "{addr} or {instead}"),
        }
    }
}

impl IpcEndpoint {
    /// Bind a listener here. Must run inside a tokio runtime.
    pub(crate) fn bind(&self) -> io::Result<IpcListener> {
        match self {
            #[cfg(unix)]
            IpcEndpoint::Unix(name) => {
                let std_listener = bind_unix(name)?;
                std_listener.set_nonblocking(true)?;
                Ok(IpcListener::Unix(tokio::net::UnixListener::from_std(
                    std_listener,
                )?))
            }
            IpcEndpoint::Tcp(addr) => tcp_listener(std::net::TcpListener::bind(addr)?),
            IpcEndpoint::TcpByName(addr, instead) => tcp_listener(bind_unless_reserved(
                *addr,
                *instead,
                std::net::TcpListener::bind,
                |addr| connect_first(addr).is_ok(),
            )?),
        }
    }

    /// Dial here and hang up at once: is anything accepting on this
    /// endpoint right now? The same synchronous connect as
    /// [`connect`](Self::connect), minus the tokio registration, so it has
    /// no runtime requirement and the stream never carries a byte. The
    /// kernel answers from the listener's backlog, so the daemon side sees
    /// at most an accepted connection that closes before it says anything —
    /// the shape of any client that dies right after connecting, which
    /// every server here already tolerates.
    pub(crate) fn probe(&self) -> io::Result<()> {
        match self {
            #[cfg(unix)]
            IpcEndpoint::Unix(name) => connect_unix(name).map(drop),
            IpcEndpoint::Tcp(addr) => std::net::TcpStream::connect(addr).map(drop),
            IpcEndpoint::TcpByName(addr, instead) => connect_either(*addr, *instead).map(drop),
        }
    }

    /// Dial here. The connect itself is synchronous: on a loopback transport
    /// it succeeds or fails at once. Must run inside a tokio runtime.
    pub(crate) fn connect(&self) -> io::Result<IpcStream> {
        match self {
            #[cfg(unix)]
            IpcEndpoint::Unix(name) => {
                let std_stream = connect_unix(name)?;
                std_stream.set_nonblocking(true)?;
                Ok(IpcStream::Unix(tokio::net::UnixStream::from_std(
                    std_stream,
                )?))
            }
            IpcEndpoint::Tcp(addr) => tcp_stream(std::net::TcpStream::connect(addr)?),
            IpcEndpoint::TcpByName(addr, instead) => tcp_stream(connect_either(*addr, *instead)?),
        }
    }
}

fn tcp_listener(std_listener: std::net::TcpListener) -> io::Result<IpcListener> {
    std_listener.set_nonblocking(true)?;
    Ok(IpcListener::Tcp(tokio::net::TcpListener::from_std(
        std_listener,
    )?))
}

fn tcp_stream(std_stream: std::net::TcpStream) -> io::Result<IpcStream> {
    // Python sets TCP_NODELAY on the IPC socket
    // (`reference/Reticulum/RNS/Interfaces/LocalInterface.py:99`).
    std_stream.set_nodelay(true)?;
    std_stream.set_nonblocking(true)?;
    Ok(IpcStream::Tcp(tokio::net::TcpStream::from_std(std_stream)?))
}

/// Listen at `addr`, or at `instead` when the system lets nobody listen at
/// `addr`: on Windows a bind in a reserved range fails with WSAEACCES (10013,
/// `PermissionDenied`), whoever asks (leviculum#110). Nothing else moves the
/// daemon. A port that is taken means the instance is running already.
///
/// Windows gives the same answer when somebody holds the port at another address,
/// 0.0.0.0 for one. That may be another user, waiting for the clients that try
/// `addr` first. A reserved port is refused at every address, and nobody answers
/// there.
fn bind_unless_reserved<T>(
    addr: SocketAddr,
    instead: SocketAddr,
    bind: impl Fn(SocketAddr) -> io::Result<T>,
    answers: impl Fn(SocketAddr) -> bool,
) -> io::Result<T> {
    match bind(addr) {
        Err(e) if e.kind() == io::ErrorKind::PermissionDenied => {
            let everywhere = SocketAddr::from((std::net::Ipv4Addr::UNSPECIFIED, addr.port()));
            let refused = |e: io::Error| e.kind() == io::ErrorKind::PermissionDenied;
            if !bind(everywhere).is_err_and(refused) || answers(addr) {
                return Err(io::Error::new(
                    io::ErrorKind::AddrInUse,
                    format!("another program holds port {}", addr.port()),
                ));
            }
            tracing::warn!(
                "This system does not allow {addr}, using {instead} for the shared instance; \
                 a client that does not know of a second port will not find it"
            );
            bind(instead)
        }
        bound => bound,
    }
}

/// Dial the daemon wherever [`bind_unless_reserved`] let it listen.
fn connect_either(addr: SocketAddr, instead: SocketAddr) -> io::Result<std::net::TcpStream> {
    connect_first(addr).or_else(|_| std::net::TcpStream::connect(instead))
}

fn connect_first(addr: SocketAddr) -> io::Result<std::net::TcpStream> {
    std::net::TcpStream::connect_timeout(&addr, FIRST_PORT_BOUND)
}

#[cfg(unix)]
fn bind_unix(abstract_name: &str) -> io::Result<std::os::unix::net::UnixListener> {
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        std::os::unix::net::UnixListener::bind_addr(&addr)
    }
    #[cfg(not(target_os = "linux"))]
    {
        let path = filesystem_socket_path(abstract_name);
        // Remove a stale socket file if it exists.
        let _ = std::fs::remove_file(&path);
        std::os::unix::net::UnixListener::bind(&path)
    }
}

#[cfg(unix)]
fn connect_unix(abstract_name: &str) -> io::Result<std::os::unix::net::UnixStream> {
    #[cfg(target_os = "linux")]
    {
        use std::os::linux::net::SocketAddrExt;
        let addr = std::os::unix::net::SocketAddr::from_abstract_name(abstract_name.as_bytes())
            .map_err(|e| io::Error::new(io::ErrorKind::InvalidInput, e))?;
        std::os::unix::net::UnixStream::connect_addr(&addr)
    }
    #[cfg(not(target_os = "linux"))]
    {
        std::os::unix::net::UnixStream::connect(filesystem_socket_path(abstract_name))
    }
}

/// A bound shared-instance listener.
pub(crate) enum IpcListener {
    #[cfg(unix)]
    Unix(tokio::net::UnixListener),
    Tcp(tokio::net::TcpListener),
}

impl IpcListener {
    /// Accept one connection, with the peer's TCP port on the TCP path:
    /// Python names an accepted TCP client by it
    /// (`reference/Reticulum/RNS/Interfaces/LocalInterface.py:433`).
    pub(crate) async fn accept(&self) -> io::Result<(IpcStream, Option<u16>)> {
        match self {
            #[cfg(unix)]
            IpcListener::Unix(l) => {
                let (s, _) = l.accept().await?;
                Ok((IpcStream::Unix(s), None))
            }
            IpcListener::Tcp(l) => {
                let (s, peer) = l.accept().await?;
                s.set_nodelay(true)?;
                Ok((IpcStream::Tcp(s), Some(peer.port())))
            }
        }
    }

    /// The bound TCP address, `None` on the Unix path.
    pub(crate) fn tcp_addr(&self) -> Option<SocketAddr> {
        match self {
            #[cfg(unix)]
            IpcListener::Unix(_) => None,
            IpcListener::Tcp(l) => l.local_addr().ok(),
        }
    }
}

/// A connected shared-instance stream, either transport.
pub(crate) enum IpcStream {
    #[cfg(unix)]
    Unix(tokio::net::UnixStream),
    Tcp(tokio::net::TcpStream),
}

impl AsyncRead for IpcStream {
    fn poll_read(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_read(cx, buf),
            IpcStream::Tcp(s) => Pin::new(s).poll_read(cx, buf),
        }
    }
}

impl AsyncWrite for IpcStream {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_write(cx, buf),
            IpcStream::Tcp(s) => Pin::new(s).poll_write(cx, buf),
        }
    }

    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_flush(cx),
            IpcStream::Tcp(s) => Pin::new(s).poll_flush(cx),
        }
    }

    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        match self.get_mut() {
            #[cfg(unix)]
            IpcStream::Unix(s) => Pin::new(s).poll_shutdown(cx),
            IpcStream::Tcp(s) => Pin::new(s).poll_shutdown(cx),
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn tcp(data: Option<u16>, control: Option<u16>) -> SharedInstanceTransport {
        SharedInstanceTransport {
            tcp: true,
            data_port: data,
            control_port: control,
        }
    }

    /// `shared_instance_type = tcp` puts the data channel on 37428 and the
    /// RPC channel on 37429 whatever the instance is called, as Python does
    /// (`reference/Reticulum/RNS/Reticulum.py:348-353`, `:690-691`).
    #[test]
    fn tcp_mode_uses_python_ports_and_ignores_the_instance_name() {
        let t = tcp(None, None);
        for name in ["default", "other"] {
            assert_eq!(
                t.endpoint(&format!("rns/{name}")),
                IpcEndpoint::Tcp("127.0.0.1:37428".parse().unwrap())
            );
            assert_eq!(
                t.endpoint(&format!("rns/{name}/rpc")),
                IpcEndpoint::Tcp("127.0.0.1:37429".parse().unwrap())
            );
        }
    }

    #[test]
    fn tcp_mode_honours_the_configured_ports() {
        let t = tcp(Some(40001), Some(40002));
        assert_eq!(
            t.endpoint("rns/default").to_string(),
            "127.0.0.1:40001".to_string()
        );
        assert_eq!(
            t.endpoint("rns/default/rpc").to_string(),
            "127.0.0.1:40002".to_string()
        );
    }

    /// The default stays the abstract socket, ports or not.
    #[cfg(target_os = "linux")]
    #[test]
    fn default_mode_is_the_abstract_socket() {
        let t = SharedInstanceTransport {
            tcp: false,
            data_port: Some(40001),
            control_port: Some(40002),
        };
        assert_eq!(
            t.endpoint("rns/x/rpc"),
            IpcEndpoint::Unix("rns/x/rpc".to_string())
        );
        assert_eq!(t.endpoint("rns/x").to_string(), "@rns/x");
    }

    #[test]
    fn from_config_reads_the_three_keys() {
        let config = crate::ini_config::parse_ini(
            "[reticulum]\n  shared_instance_type = tcp\n  shared_instance_port = 40011\n  instance_control_port = 40012\n",
        )
        .unwrap();
        assert_eq!(
            SharedInstanceTransport::from_config(&config.reticulum),
            tcp(Some(40011), Some(40012))
        );
        let config =
            crate::ini_config::parse_ini("[reticulum]\n  shared_instance_port = 40011\n").unwrap();
        assert!(!SharedInstanceTransport::from_config(&config.reticulum).tcp);
    }

    /// A listener on the data channel answers; the same port with nothing
    /// on it does not.
    #[test]
    fn a_listening_instance_answers_and_a_closed_one_does_not() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let port = listener.local_addr().unwrap().port();
        let t = tcp(Some(port), None);
        assert!(t.answers("default"));
        drop(listener);
        assert!(!t.answers("default"));
    }

    /// The abstract socket the same way, by the instance's name.
    #[cfg(target_os = "linux")]
    #[test]
    fn an_abstract_socket_instance_answers_by_its_name() {
        let name = format!("answers-test-{}", std::process::id());
        let t = SharedInstanceTransport::default();
        assert!(!t.answers(&name));
        let listener = bind_unix(&format!("rns/{name}")).unwrap();
        assert!(t.answers(&name));
        drop(listener);
        assert!(!t.answers(&name));
    }

    /// The probe's TCP arm: a live listener answers, the same port closed
    /// is refused with the kind `daemon_absent` keys on.
    #[test]
    fn audit_probe_tcp_arm_finds_a_listener_and_refuses_without_one() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let endpoint = IpcEndpoint::Tcp(addr);
        endpoint.probe().expect("a live listener answers the probe");
        drop(listener);
        let err = endpoint
            .probe()
            .expect_err("a closed port must fail the probe");
        assert_eq!(err.kind(), io::ErrorKind::ConnectionRefused);
    }

    /// A TCP endpoint binds and dials, and bytes cross it both ways.
    #[tokio::test]
    async fn a_tcp_endpoint_binds_dials_and_carries_bytes() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = IpcEndpoint::Tcp("127.0.0.1:0".parse().unwrap())
            .bind()
            .unwrap();
        let addr = listener.tcp_addr().unwrap();
        let mut client = IpcEndpoint::Tcp(addr).connect().unwrap();
        let (mut server, peer_port) = listener.accept().await.unwrap();
        assert!(peer_port.is_some());
        client.write_all(b"ping").await.unwrap();
        let mut buf = [0u8; 4];
        server.read_exact(&mut buf).await.unwrap();
        assert_eq!(&buf, b"ping");
    }

    /// What Windows does to a bind in a range it has reserved, on any system:
    /// `bind_unless_reserved` over ports, with `reserved` and `taken` ones.
    fn port_bound(
        endpoint: &IpcEndpoint,
        reserved: impl Fn(u16) -> bool,
        taken: impl Fn(u16) -> bool,
    ) -> io::Result<u16> {
        let bind = |addr: SocketAddr| match addr.port() {
            p if reserved(p) => Err(io::ErrorKind::PermissionDenied.into()),
            p if taken(p) => Err(io::ErrorKind::AddrInUse.into()),
            p => Ok(p),
        };
        match endpoint {
            IpcEndpoint::TcpByName(addr, instead) => {
                bind_unless_reserved(*addr, *instead, bind, |_| false)
            }
            IpcEndpoint::Tcp(addr) => bind(*addr),
            #[cfg(unix)]
            IpcEndpoint::Unix(_) => unreachable!("no AF_UNIX here"),
        }
    }

    /// Leviculum#117, from the log of the run that failed: this channel's
    /// port is 49954, and Windows had it reserved. The daemon goes to a port
    /// below the dynamic range, the second place a client looks.
    #[test]
    fn a_reserved_port_moves_a_named_instance_below_the_dynamic_range() {
        let t = SharedInstanceTransport::default();
        let endpoint = t.endpoint_without_af_unix("rns/firsthop_receipt_5448/rpc");
        let IpcEndpoint::TcpByName(first, second) = &endpoint else {
            panic!("{endpoint:?}");
        };
        assert_eq!(first.port(), 49954, "older daemons and clients are there");
        let free = |_| false;
        assert_eq!(port_bound(&endpoint, free, free).unwrap(), first.port());
        let dynamic = |p| p >= 49152;
        assert_eq!(port_bound(&endpoint, dynamic, free).unwrap(), second.port());
        assert_eq!(endpoint.to_string(), format!("{first} or {second}"));
    }

    /// No name is left without a port by Windows reserving all it may, and
    /// none has moved where nothing is reserved.
    #[test]
    fn every_name_has_a_port_windows_does_not_reserve() {
        let t = SharedInstanceTransport::default();
        for i in 0..5000 {
            for name in [format!("rns/instance{i}"), format!("rns/instance{i}/rpc")] {
                let endpoint = t.endpoint_without_af_unix(&name);
                let port = port_bound(&endpoint, |p| p >= 49152, |_| false).unwrap();
                assert!((37430..49152).contains(&port), "{name}: {port}");
                let hash = super::super::local::name_to_port(&name);
                assert_eq!(port_bound(&endpoint, |_| false, |_| false).unwrap(), hash);
            }
        }
    }

    /// A port that is taken is not a reason to move: that is the instance
    /// itself, already running, and a second daemon of its name must fail.
    #[test]
    fn a_taken_port_moves_nobody() {
        let t = SharedInstanceTransport::default();
        let endpoint = t.endpoint_without_af_unix("rns/alpha");
        let first = super::super::local::name_to_port("rns/alpha");
        let err = port_bound(&endpoint, |_| false, |p| p == first).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
        // The same with the first port reserved for both of them.
        let err = port_bound(&endpoint, |p| p == first, |_| true).unwrap_err();
        assert_eq!(err.kind(), io::ErrorKind::AddrInUse);
    }

    /// +ciris: another user of the machine holds the first port at 0.0.0.0, which
    /// Windows answers like a reserved one. Moving on would leave the clients to
    /// that user, who may pass everything on and read along.
    #[test]
    fn a_port_somebody_holds_everywhere_moves_nobody() {
        let [first, second] = [49954, 40000].map(|p| SocketAddr::from((Ipv4Addr::LOCALHOST, p)));
        let refused = || Err(io::ErrorKind::PermissionDenied.into());
        let bound = |everywhere: fn() -> io::Result<SocketAddr>, answers: bool| {
            let bind = |addr: SocketAddr| match addr {
                a if a == second => Ok(a),
                a if a == first => refused(),
                _ => everywhere(),
            };
            bind_unless_reserved(first, second, bind, |_| answers)
        };
        let taken = || Err(io::ErrorKind::AddrInUse.into());
        let free = || Ok(SocketAddr::from(([0, 0, 0, 0], 49954)));
        for held in [
            bound(taken, false),
            bound(free, false),
            bound(refused, true),
        ] {
            assert_eq!(held.unwrap_err().kind(), io::ErrorKind::AddrInUse);
        }
        assert_eq!(bound(refused, false).unwrap(), second);
    }

    /// A port the config names, and Python's own two, are where they are.
    #[test]
    fn a_port_that_is_no_hash_has_no_second() {
        let plain = SharedInstanceTransport::default();
        let ports = SharedInstanceTransport {
            tcp: false,
            data_port: Some(50001),
            control_port: Some(50002),
        };
        for (transport, name, port) in [
            (&plain, "rns/default", 37428),
            (&plain, "rns/default/rpc", 37429),
            (&ports, "rns/alpha", 50001),
            (&ports, "rns/alpha/rpc", 50002),
        ] {
            let endpoint = transport.endpoint_without_af_unix(name);
            assert_eq!(
                endpoint,
                IpcEndpoint::Tcp(SocketAddr::from((Ipv4Addr::LOCALHOST, port)))
            );
            let err = port_bound(&endpoint, |p| p == port, |_| false).unwrap_err();
            assert_eq!(err.kind(), io::ErrorKind::PermissionDenied);
        }
    }

    /// A client finds the daemon at either port, and the first one first.
    #[tokio::test]
    async fn a_client_finds_the_daemon_at_either_port() {
        let listen = || std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let (one, other) = (listen(), listen());
        let (first, second) = (one.local_addr().unwrap(), other.local_addr().unwrap());
        let endpoint = IpcEndpoint::TcpByName(first, second);
        let reached = || match endpoint.connect() {
            Ok(IpcStream::Tcp(s)) => s.peer_addr().ok(),
            _ => None,
        };
        assert_eq!(reached(), Some(first));
        drop(one);
        assert_eq!(reached(), Some(second));
        drop(other);
        assert_eq!(reached(), None);
    }

    /// Whoever runs the daemon reads where it was to listen and which key
    /// moves it.
    #[test]
    fn a_failed_bind_says_where_and_which_key_moves_it() {
        let t = tcp(None, Some(40002));
        let reserved = t.bind_error("rns/x/rpc", io::ErrorKind::PermissionDenied.into());
        assert!(matches!(
            &reserved,
            Error::SharedInstancePortReserved { endpoint, key }
                if endpoint == "127.0.0.1:40002" && *key == "instance_control_port"
        ));
        let text = reserved.to_string();
        assert!(text.contains("excludedportrange"), "{text}");
        assert!(text.contains("Set instance_control_port"), "{text}");

        let taken = t.bind_error("rns/x", io::ErrorKind::AddrInUse.into());
        assert!(matches!(&taken, Error::Io(e) if e.kind() == io::ErrorKind::AddrInUse));
        let text = taken.to_string();
        assert!(
            text.contains("127.0.0.1:37428 (shared_instance_port)"),
            "{text}"
        );
    }
}
