//! TCP interfaces (client and server)
//!
//! Client: connects to a Reticulum TCP server (e.g. rnsd TCPServerInterface).
//! Server: listens for incoming connections and spawns an interface per client.
//!
//! Both use HDLC framing to delimit packets on the TCP stream,
//! matching Python Reticulum's `TCPClientInterface` / `TCPServerInterface`.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::io;
use std::net::SocketAddr;
#[cfg(test)]
use std::net::ToSocketAddrs;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use super::guard::{Guard, Neighbour, Next, Watch};
use super::inventory::{self as inventory_names, InterfaceIdentity, ListenerRow, SharedInventory};
use super::tcp_admission::{
    effective_total_cap, fd_usage, open_fds, raise_nofile_limit, AcceptBackoff, Admission,
    AdmissionConfig, Closed, ConnTracker, Refusal, SourceKey, MIN_SERVER_FDS,
};
use super::{IncomingPacket, InterfaceCounters, InterfaceInfo, OutgoingPacket, ReadySignal};
use crate::sync_ext::MutexRecover;
use leviculum_core::constants::MTU;
use leviculum_core::framing::hdlc::{append_frame, DeframeResult, Deframer};
use leviculum_core::transport::InterfaceId;
use rand_core::RngCore;
use tokio::io::AsyncWriteExt;
use tokio::sync::{mpsc, oneshot};

use super::InterfaceHandle;

/// Python `TCPServerInterface.BITRATE_GUESS` (TCPInterface.py:453/564), the
/// bitrate a TCP interface reports when the config sets none.
pub(crate) const TCP_BITRATE_GUESS: i64 = 10_000_000;

/// The hardware MTU a TCP interface signals, and the ceiling handed to the
/// deframer so one peer cannot grow our buffer without limit (Codeberg #271).
///
/// Derived, not chosen: `TCPInterface.HW_MTU` (TCPInterface.py:42) is only what
/// a Python TCP interface carries into `interface_post_init`
/// (Reticulum.py:879), which immediately runs `optimise_mtu` (Interface.py:198)
/// over the interface bitrate — with `TCPServerInterface.BITRATE_GUESS`
/// (TCPInterface.py:453) that lands on 16384 from Reticulum 1.5.2 on and on
/// 8192 before it, and the class value never reaches the wire. We signalled the class value until Codeberg #355, which
/// made a Python client on our shared instance negotiate a 262144-byte link
/// MTU across a TCP hop where an all-Python mesh negotiates 16384 — a 32x
/// larger frame than a Reticulum 1.5.x peer accepts on that hop, whose receive
/// path rejects any frame longer than its own HW_MTU.
///
/// Bounding our own read path is still a deviation from the reference, which
/// bounds only its KISS branch (TCPInterface.py:362) — it is the same value we
/// signal, so no frame a Python peer legitimately sends is affected
/// ([`max_frame`](super::max_frame) leaves room for its access code).
pub(crate) const TCP_HW_MTU: u32 = match super::hw_mtu_for_bitrate(TCP_BITRATE_GUESS) {
    Some(mtu) => mtu,
    // Unreachable for the 10 Mbps guess; the base protocol MTU is the
    // "no link MTU upgrade" answer Python gives for HW_MTU = None.
    None => MTU as u32,
};

/// +ciris (leviculum#81): the most a TCP interface may be set to, what the
/// reference derives from 1 Gbps on.
pub(crate) const MAX_TCP_HW_MTU: u32 = match super::hw_mtu_for_bitrate(i64::MAX) {
    Some(mtu) => mtu,
    None => TCP_HW_MTU,
};

/// Default channel buffer size for TCP interfaces.
/// Used for both incoming and outgoing channels.
/// Must be large enough to absorb short bursts during reconnection.
pub(crate) const TCP_DEFAULT_BUFFER_SIZE: usize = 256;

/// TCP liveness, per interface (Codeberg #63, 1176).
///
/// The defaults mirror TCPInterface.py:84-87 / set_timeouts_linux():
/// TCP_USER_TIMEOUT 24 s, SO_KEEPALIVE with idle 5 s / interval 2 s /
/// 12 probes. A silently-dead link (e.g. an iptables-dropped path with
/// no FIN/RST) then surfaces as a read/write error within ~24 s, the
/// driver marks the interface offline, `handle_interface_down` culls
/// its path entries, and the reconnect loop takes over; without these
/// options the kernel defaults let such a connection linger for many
/// minutes.
///
/// Each value is configurable on a TCP client or server section
/// (`tcp_keepalive_idle_secs`, `tcp_keepalive_interval_secs`,
/// `tcp_keepalive_probes`, `tcp_user_timeout_secs`; Python has no such
/// keys and ignores them). The options are local socket state, never on
/// the wire. The reason to move them is a phone on cellular: a probe every
/// 5 s is shorter than the modem's high power tail (about 10 s), so an
/// idle connection keeps the modem awake for good, and a server's probes
/// reach a phone even while it sleeps (1176).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
// Off Linux, Android and Apple only `idle` reaches the socket, and on
// Windows `interval` too (see `apply_liveness_sockref`); the rest is still
// parsed and range-checked.
#[cfg_attr(
    not(any(target_os = "linux", target_os = "android", target_vendor = "apple")),
    allow(dead_code)
)]
pub(crate) struct TcpLiveness {
    /// Idle time before the first keepalive probe (`TCP_KEEPIDLE`).
    pub idle: Duration,
    /// Time between unanswered probes (`TCP_KEEPINTVL`).
    pub interval: Duration,
    /// Unanswered probes before the kernel drops the connection
    /// (`TCP_KEEPCNT`).
    pub probes: u32,
    /// Longest time sent data may stay unacknowledged (`TCP_USER_TIMEOUT`);
    /// `None` leaves the kernel default.
    pub user_timeout: Option<Duration>,
    /// +ciris: how it finds its rate, if not as the system does.
    pub congestion: Option<Congestion>,
}

impl Default for TcpLiveness {
    fn default() -> Self {
        Self {
            idle: Duration::from_secs(DEFAULT_TCP_KEEPALIVE_IDLE_SECS),
            interval: Duration::from_secs(DEFAULT_TCP_KEEPALIVE_INTERVAL_SECS),
            probes: DEFAULT_TCP_KEEPALIVE_PROBES,
            user_timeout: Some(Duration::from_secs(DEFAULT_TCP_USER_TIMEOUT_SECS)),
            congestion: None,
        }
    }
}

/// `TCP_PROBE_AFTER` (TCPInterface.py:85).
pub(crate) const DEFAULT_TCP_KEEPALIVE_IDLE_SECS: u64 = 5;
/// `TCP_PROBE_INTERVAL` (TCPInterface.py:86).
pub(crate) const DEFAULT_TCP_KEEPALIVE_INTERVAL_SECS: u64 = 2;
/// `TCP_PROBES` (TCPInterface.py:87).
pub(crate) const DEFAULT_TCP_KEEPALIVE_PROBES: u32 = 12;
/// `TCP_USER_TIMEOUT` (TCPInterface.py:84).
pub(crate) const DEFAULT_TCP_USER_TIMEOUT_SECS: u64 = 24;
/// Linux's ceiling for `TCP_KEEPIDLE` and `TCP_KEEPINTVL`
/// (`MAX_TCP_KEEPIDLE`, `MAX_TCP_KEEPINTVL`); a larger value makes the
/// setsockopt fail and the socket keep the kernel default.
pub(crate) const MAX_TCP_KEEPALIVE_SECS: u64 = 32_767;
/// Linux's ceiling for `TCP_KEEPCNT` (`MAX_TCP_KEEPCNT`).
pub(crate) const MAX_TCP_KEEPALIVE_PROBES: u32 = 127;

impl TcpLiveness {
    /// The liveness a section asks for, today's defaults for every key it
    /// leaves out. `Err` names the key whose value the kernel would refuse:
    /// a refused option fails silently at the socket (best-effort by
    /// contract), so it has to be caught here, at start.
    pub(crate) fn from_keys(
        idle_secs: Option<u64>,
        interval_secs: Option<u64>,
        probes: Option<u32>,
        user_timeout_secs: Option<u64>,
    ) -> Result<Self, String> {
        let defaults = Self::default();
        let secs = |key: &str, value: Option<u64>, default: Duration| match value {
            None => Ok(default),
            Some(v) if (1..=MAX_TCP_KEEPALIVE_SECS).contains(&v) => Ok(Duration::from_secs(v)),
            Some(v) => Err(format!(
                "{key} must be 1 to {MAX_TCP_KEEPALIVE_SECS} seconds, got {v}"
            )),
        };
        let probes = match probes {
            None => defaults.probes,
            Some(p) if (1..=MAX_TCP_KEEPALIVE_PROBES).contains(&p) => p,
            Some(p) => {
                return Err(format!(
                    "tcp_keepalive_probes must be 1 to {MAX_TCP_KEEPALIVE_PROBES}, got {p}"
                ))
            }
        };
        Ok(Self {
            idle: secs("tcp_keepalive_idle_secs", idle_secs, defaults.idle)?,
            interval: secs(
                "tcp_keepalive_interval_secs",
                interval_secs,
                defaults.interval,
            )?,
            probes,
            // Zero is the kernel's own word for "no user timeout".
            user_timeout: match user_timeout_secs {
                None => defaults.user_timeout,
                Some(0) => None,
                Some(v) => Some(Duration::from_secs(v)),
            },
            congestion: defaults.congestion,
        })
    }
}

impl TcpLiveness {
    /// The longest an idle connection to a peer that stopped answering
    /// stays up on Linux and Android (1346): the first probe goes out after
    /// `idle`, then one every `interval`; with a user timeout the kernel
    /// aborts at the first probe tick at which nothing came for
    /// `user_timeout` (`tcp_keepalive_timer`, net/ipv4/tcp_timer.c), else
    /// after `probes` unanswered probes. Today's defaults give 26 s.
    pub(crate) fn silent_peer_bound(&self) -> Duration {
        match self.user_timeout {
            Some(user_timeout) => self.idle.max(user_timeout) + self.interval,
            None => self.idle + self.interval * self.probes,
        }
    }
}

/// How a connection finds out how fast it may send, by the name that the kernel
/// has for it (`TCP_CONGESTION`), such as `cubic` (+ciris).
///
/// A machine whose kernel does it by `bbr` leaves a connection nearly still for
/// 0.2 s about every ten seconds, to see how short the way is, and gives it
/// little beside somebody else's upload. Neither is any good for a call.
#[derive(Clone, Copy, PartialEq, Eq)]
pub(crate) struct Congestion([u8; Congestion::LONGEST]);

impl Congestion {
    /// Linux's `TCP_CA_NAME_MAX`, without the zero at the end.
    const LONGEST: usize = 15;

    /// `None` for what no kernel can have as a name.
    pub(crate) fn named(name: &str) -> Option<Self> {
        let mut padded = [0; Self::LONGEST];
        let to = padded.get_mut(..name.len()).filter(|to| !to.is_empty())?;
        to.copy_from_slice(name.as_bytes());
        name.bytes()
            .all(|b| b.is_ascii_graphic())
            .then_some(Congestion(padded))
    }

    fn name(&self) -> &str {
        let name = std::str::from_utf8(&self.0).unwrap_or_default();
        name.trim_end_matches('\0')
    }

    /// The same if this process may use it here. If not, the log says so, and
    /// the connections of `whose` go on as the system would have them.
    pub(crate) fn if_there(self, whose: &str) -> Option<Self> {
        use socket2::{Domain, Socket, Type};
        let tried = Socket::new(Domain::IPV4, Type::STREAM, None)
            .and_then(|socket| self.apply(&socket2::SockRef::from(&socket)));
        match tried {
            Ok(()) => Some(self),
            Err(e) => {
                tracing::warn!(
                    "{whose}: tcp_congestion_control = {}: not to be had here ({e}), so its connections keep the system's",
                    self.name()
                );
                None
            }
        }
    }

    #[cfg(target_os = "linux")]
    fn apply(&self, socket: &socket2::SockRef<'_>) -> io::Result<()> {
        socket.set_tcp_congestion(self.name().as_bytes())
    }

    #[cfg(not(target_os = "linux"))]
    fn apply(&self, _: &socket2::SockRef<'_>) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

impl std::fmt::Debug for Congestion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "Congestion({})", self.name())
    }
}

/// XNU's `TCP_RXT_CONNDROPTIME` (`bsd/netinet/tcp.h`: `0x80`), in seconds:
/// the time after which retransmissions stop and the connection is dropped.
/// Not exported by the `libc` crate. `TCP_CONNECTIONTIMEOUT` (`0x20`) is not
/// used: it bounds only connection establishment, which every connect
/// attempt here already bounds with `connect_timeout`.
#[cfg(target_vendor = "apple")]
const TCP_RXT_CONNDROPTIME: libc::c_int = 0x80;

/// Set [`TCP_RXT_CONNDROPTIME`] on `sock` to `after`, whole seconds.
#[cfg(target_vendor = "apple")]
fn set_rxt_conndroptime(sock: &socket2::SockRef<'_>, after: Duration) -> io::Result<()> {
    use std::os::fd::AsRawFd;
    let secs = libc::c_int::try_from(after.as_secs()).unwrap_or(libc::c_int::MAX);
    // SAFETY: a valid fd for the call's duration (borrowed through `sock`),
    // and a pointer to a live `c_int` with its exact length.
    let rc = unsafe {
        libc::setsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_RXT_CONNDROPTIME,
            std::ptr::addr_of!(secs).cast(),
            std::mem::size_of::<libc::c_int>() as libc::socklen_t,
        )
    };
    if rc == 0 {
        Ok(())
    } else {
        Err(io::Error::last_os_error())
    }
}

/// Read [`TCP_RXT_CONNDROPTIME`] back, whole seconds (the Apple witness).
#[cfg(all(test, target_vendor = "apple"))]
fn rxt_conndroptime(sock: &socket2::SockRef<'_>) -> io::Result<Duration> {
    use std::os::fd::AsRawFd;
    let mut secs: libc::c_int = 0;
    let mut len = std::mem::size_of::<libc::c_int>() as libc::socklen_t;
    // SAFETY: a valid fd for the call's duration, and a pointer to a live
    // `c_int` whose length is passed in and out through `len`.
    let rc = unsafe {
        libc::getsockopt(
            sock.as_raw_fd(),
            libc::IPPROTO_TCP,
            TCP_RXT_CONNDROPTIME,
            std::ptr::addr_of_mut!(secs).cast(),
            &mut len,
        )
    };
    if rc == 0 {
        Ok(Duration::from_secs(secs.max(0) as u64))
    } else {
        Err(io::Error::last_os_error())
    }
}

/// How much the kernel may hold of what a connection was given and has not
/// sent, in bytes (+ciris, leviculum#48).
///
/// Left alone it takes megabytes, and all of it leaves in the order it came. On
/// a line of 20 Mbit/s a picture of a call was behind 0.4 s of what a relay
/// passed on for somebody else. With this it waits here, where there are ranks.
/// What is on its way does not count, so a long path is filled as before, and
/// the connection is given more once half of it has gone.
#[cfg(any(target_os = "linux", target_os = "android"))]
const UNSENT_MAX: u32 = 256 * 1024;

/// Apply `liveness` to a TCP socket (std or tokio), and [`UNSENT_MAX`].
/// Best-effort by contract at the call sites: a socket that cannot take
/// the options still works, it just falls back to kernel default
/// dead-peer detection.
#[cfg(unix)]
pub(crate) fn apply_liveness_options<S: std::os::fd::AsFd>(
    stream: &S,
    liveness: &TcpLiveness,
) -> io::Result<()> {
    apply_liveness_sockref(socket2::SockRef::from(stream), liveness)
}

#[cfg(windows)]
pub(crate) fn apply_liveness_options<S: std::os::windows::io::AsSocket>(
    stream: &S,
    liveness: &TcpLiveness,
) -> io::Result<()> {
    apply_liveness_sockref(socket2::SockRef::from(stream), liveness)
}

/// Shared body. The keepalive interval/retry tuning and the retransmission
/// drop time apply on Linux/Android (`TCP_USER_TIMEOUT`) and on Apple targets
/// (`TCP_RXT_CONNDROPTIME`, leviculum#85; Python's `set_timeouts_osx` sets only
/// the idle keepalive, which leaves a dead socket for minutes after a
/// Wi-Fi/cellular switch). Other platforms get the universal idle-keepalive
/// and fall back to kernel-default dead-peer detection (best-effort by
/// contract); Windows also gets the probe interval.
fn apply_liveness_sockref(sock: socket2::SockRef<'_>, liveness: &TcpLiveness) -> io::Result<()> {
    use socket2::TcpKeepalive;
    #[cfg(any(target_os = "linux", target_os = "android", target_vendor = "apple"))]
    {
        let keepalive = TcpKeepalive::new()
            .with_time(liveness.idle)
            .with_interval(liveness.interval)
            .with_retries(liveness.probes);
        sock.set_tcp_keepalive(&keepalive)?;
        #[cfg(any(target_os = "linux", target_os = "android"))]
        {
            sock.set_tcp_notsent_lowat(UNSENT_MAX)?;
            sock.set_tcp_user_timeout(liveness.user_timeout)?;
        }
        #[cfg(target_vendor = "apple")]
        if let Some(after) = liveness.user_timeout {
            set_rxt_conndroptime(&sock, after)?;
        }
    }
    // Windows takes the idle time and the probe interval in one call, and an
    // interval left unset goes to it as 0 ms, not as its default: name it. The
    // probe count stays the system's.
    #[cfg(windows)]
    sock.set_tcp_keepalive(
        &TcpKeepalive::new()
            .with_time(liveness.idle)
            .with_interval(liveness.interval),
    )?;
    #[cfg(not(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    )))]
    sock.set_tcp_keepalive(&TcpKeepalive::new().with_time(liveness.idle))?;
    // The last one: a kernel that has it no more takes the others.
    match liveness.congestion {
        Some(congestion) => congestion.apply(&sock),
        None => Ok(()),
    }
}

/// Process-global gate for fault injection (`--corrupt-every`).
/// Default `true` so existing invocations are unaffected.
static CORRUPT_ACTIVE: AtomicBool = AtomicBool::new(true);

/// Re-enable byte-flip fault injection on TCP writes.
/// Counterpart of [`disable_fault_injection`].
pub fn enable_fault_injection() {
    CORRUPT_ACTIVE.store(true, Ordering::Relaxed);
}

/// Disable byte-flip fault injection on TCP writes without
/// changing per-iface `corrupt_every` configuration. Used by
/// `lnstest selftest` during Phase-2 mutual discovery so announces
/// cross a clean stream (otherwise a corrupted announce yields
/// a deterministic 60 s Phase-2 timeout — Bug #31).
pub fn disable_fault_injection() {
    CORRUPT_ACTIVE.store(false, Ordering::Relaxed);
}

/// Where a reconnecting TCP client dials: a host name or IP literal, and a
/// port. Resolved on every connect attempt, never when the interface is
/// built, so a name that does not resolve yet is a failed attempt and not a
/// failed start (Codeberg #461).
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct TcpTarget {
    pub host: String,
    pub port: u16,
}

impl TcpTarget {
    pub(crate) fn new(host: impl Into<String>, port: u16) -> Self {
        Self {
            host: host.into(),
            port,
        }
    }
}

impl From<SocketAddr> for TcpTarget {
    fn from(addr: SocketAddr) -> Self {
        Self::new(addr.ip().to_string(), addr.port())
    }
}

impl std::fmt::Display for TcpTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        if self.host.contains(':') {
            write!(f, "[{}]:{}", self.host, self.port)
        } else {
            write!(f, "{}:{}", self.host, self.port)
        }
    }
}

/// Configuration for a reconnecting TCP client interface.
pub(crate) struct TcpClientConfig {
    pub id: InterfaceId,
    pub name: String,
    pub target: TcpTarget,
    /// Resolves `target` on each attempt; `None` is the system resolver.
    pub resolver: Option<crate::resolver::HostResolver>,
    pub buffer_size: usize,
    pub corrupt_every: Option<u64>,
    pub reconnect_interval: Duration,
    pub max_reconnect_tries: Option<u64>,
    /// Upper bound on the backoff delay between reconnect attempts. The base
    /// `reconnect_interval` is doubled on each attempt past the third and
    /// clamped here, so a permanently-dead peer is retried at most once per
    /// this interval instead of every `reconnect_interval`. Default 20 s
    /// ([`DEFAULT_RECONNECT_MAX_INTERVAL`]).
    pub reconnect_max_interval: Duration,
    /// Upper bound on a single connect attempt. A connect that does not
    /// complete within this window is abandoned and counted as a failed
    /// attempt, so reconnect accounting (and give-up) stays responsive even
    /// when the OS does not refuse promptly. Platforms differ here: a refused
    /// loopback connect returns instantly on Linux but stalls on SYN-retransmit
    /// for ~1s+ on Windows, and a black-holed peer never refuses at all. The
    /// interface owns this carrier-medium quirk so the driver need not.
    pub connect_timeout: Duration,
    pub reconnect_notify: Option<mpsc::Sender<InterfaceId>>,
    /// Tunnel-synthesize signal (Codeberg #64 initiator side). When present, the
    /// interface fires its `InterfaceId` here on every successful connect (the
    /// initial one AND every reconnect), so the driver initiates the tunnel
    /// synthesize handshake. `None` for KISS-framed or non-tunnel clients, which
    /// mirrors Python's `if not self.kiss_framing: wants_tunnel = True`. The
    /// presence of the channel is the `wants_tunnel` flag; interface isolation
    /// keeps the medium-specific "when to want a tunnel" decision here.
    pub tunnel_notify: Option<mpsc::Sender<InterfaceId>>,
    /// When set, the freshly-connected stream reaches a SOCKS5 proxy rather than
    /// the peer; the interface performs a SOCKS5 CONNECT to this `(host, port)`
    /// before framing starts. The host is sent as a domain name (ATYP=domain),
    /// so the proxy resolves it — an onion or any hostname works without local
    /// DNS. `None` is a direct connection.
    pub socks_target: Option<(String, u16)>,
    /// Detach signal. When it resolves (a value is sent, or the sender is
    /// dropped) the reconnect loop stops and the interface is removed. `None`
    /// for file-config interfaces, which live for the node's lifetime.
    pub shutdown: Option<oneshot::Receiver<()>>,
    /// Run against each freshly created connect socket before it dials. `None`
    /// skips the hook. See [`crate::socket_hook::OutboundSocketHook`].
    pub outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    /// Keepalive and user timeout of every connection this client makes
    /// (1176).
    pub liveness: TcpLiveness,
    /// The automatic layer's server slot (#471 step 3): after
    /// [`crate::auto_servers::FAILOVER_AFTER_FAILURES`] failed connects in a
    /// row the client moves to the slot's next entry, its backoff running
    /// on. `None` for a configured client, which dials its one target for
    /// ever.
    pub failover: Option<crate::auto_servers::ServerSlot>,
}

/// Default per-attempt connect timeout for reconnecting TCP clients.
pub(crate) const DEFAULT_TCP_CONNECT_TIMEOUT: Duration = Duration::from_secs(5);

/// Default cap on the exponential reconnect backoff. See [`backoff_delay`].
///
/// 20 s (CIRIS fork; 60 s upstream of the fork). With a host that kicks its
/// clients on a network change (leviculum#84) and ~24 s dead-socket detection
/// on every platform (leviculum#85), the backoff now matters mostly for a
/// peer that is DOWN: the cap is how long a returning peer can wait to be
/// redialed, and 60 s was a minute of unreachability per canonical restart.
/// It stays a jittered doubling, not Python's fixed 5 s: a mobile fleet
/// redialing a downed canonical every 5 s is a synchronized storm the moment
/// it returns (the CIRISEdge#855 class). At the cap a dead peer costs ~4,300
/// attempts a day, against ~1,440 at 60 s and ~17,280 at Python's 5 s.
pub(crate) const DEFAULT_RECONNECT_MAX_INTERVAL: Duration = Duration::from_secs(20);

/// Fast non-cryptographic PRNG (xorshift64). Seeded from OsRng once per task.
struct Xorshift64(u64);

impl Xorshift64 {
    fn from_entropy() -> Self {
        Self(rand_core::OsRng.next_u64() | 1) // ensure non-zero seed
    }

    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }
}

/// Corrupt bytes in `buf` with probability 1/N per byte.
///
/// Uses a fast inline PRNG (not OsRng) to avoid syscalls per byte.
/// XORs with a random non-zero value to guarantee the byte actually changes.
/// Returns the number of bytes corrupted.
fn maybe_corrupt(buf: &mut [u8], every_n: u64, rng: &mut Xorshift64) -> usize {
    if every_n == 0 {
        return 0;
    }
    let mut corrupted = 0;
    for byte in buf.iter_mut() {
        if rng.next().is_multiple_of(every_n) {
            let flip = loop {
                let v = (rng.next() & 0xFF) as u8;
                if v != 0 {
                    break v;
                }
            };
            *byte ^= flip;
            corrupted += 1;
        }
    }
    corrupted
}

/// What one read takes at most. The buffer is the thread's, not the
/// connection's: nothing stays in it between two reads.
const READ_BUFFER_LEN: usize = 64 * 1024;

/// About how much one write carries: whatever is queued, framed until this
/// is reached.
pub(super) const WRITE_BUFFER_LEN: usize = 64 * 1024;

/// The most packets taken from the event loop's queue at a time.
pub(super) const WRITE_BATCH: usize = 32;

thread_local! {
    static READ_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
    /// A frame buffer no connection is writing from.
    static WRITE_BUFFER: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Create channels, spawn the I/O task for an already-connected TCP stream,
/// and return the resulting `InterfaceHandle`.
///
/// Used by the TCP server accept loop for each incoming connection, which
/// hands over the connection's place in its admission tracker (1190).
pub(crate) fn spawn_tcp_interface_from_stream(
    id: InterfaceId,
    name: String,
    stream: tokio::net::TcpStream,
    buffer_size: usize,
    corrupt_every: Option<u64>,
    lease: Option<ConnLease>,
    hw_mtu: u32,
) -> InterfaceHandle {
    let (incoming_tx, incoming_rx) = mpsc::channel(buffer_size);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(buffer_size);
    let counters = Arc::new(InterfaceCounters::new());

    let task_name = name.clone();
    let task_counters = Arc::clone(&counters);

    tokio::spawn(async move {
        // A server-accepted connection is the peer's to re-dial, so it
        // ignores the host's reconnect kick (leviculum#84).
        let _ = tcp_interface_task(
            task_name,
            stream,
            incoming_tx,
            &mut Outbox::new(outgoing_rx),
            corrupt_every,
            task_counters,
            false,
            lease,
            hw_mtu,
        )
        .await;
    });

    InterfaceHandle {
        next_tag: None,
        egress: Default::default(),
        info: InterfaceInfo {
            transit: true,
            id,
            name,
            hw_mtu: Some(hw_mtu),
            is_local_client: false,
            bitrate: None,
            announce_cap_bitrate: None,
            tx_jitter_max_ms: None,
            tx_hold_spread_max_ms: None,
            acquisition: None,
            frame_turnaround_ms: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            kind: leviculum_core::traits::InterfaceKind::Tcp,
            ingress_control: None,
            path_choice: leviculum_core::transport::PathChoice::Hops,
        },
        incoming: incoming_rx,
        outgoing: outgoing_tx,
        counters,
        credit: None,
        // Server-spawned children are pre-signaled — by the time we
        // hand the handle to the registry, the underlying TCP stream
        // already exists and is bidirectionally usable.
        ready: ReadySignal::ready_immediate(),
        teardown: None,
    }
}

/// Spawn a TCP client interface task (synchronous connect, no reconnect).
///
/// Connects to the given address synchronously (with timeout), then spawns
/// a tokio task that handles all I/O through channels. Returns an
/// `InterfaceHandle` for the event loop to use.
///
/// Production code uses `spawn_tcp_client_with_reconnect` instead. This
/// function is retained for tests that need a one-shot, synchronous connect.
#[cfg(test)]
pub(crate) fn spawn_tcp_interface<A: ToSocketAddrs>(
    id: InterfaceId,
    name: String,
    addr: A,
    connect_timeout: Duration,
    buffer_size: usize,
    corrupt_every: Option<u64>,
) -> Result<InterfaceHandle, io::Error> {
    let addr = addr
        .to_socket_addrs()?
        .next()
        .ok_or_else(|| io::Error::new(io::ErrorKind::InvalidInput, "no addresses found"))?;

    let std_stream = std::net::TcpStream::connect_timeout(&addr, connect_timeout)?;
    std_stream.set_nonblocking(true)?;
    std_stream.set_nodelay(true)?;
    apply_liveness_options(&std_stream, &TcpLiveness::default()).ok();
    let stream = tokio::net::TcpStream::from_std(std_stream)?;

    Ok(spawn_tcp_interface_from_stream(
        id,
        name,
        stream,
        buffer_size,
        corrupt_every,
        None,
        TCP_HW_MTU,
    ))
}

/// Start a TCP server that listens for incoming connections.
///
/// Binds synchronously (so errors propagate to the caller), then spawns
/// an async accept loop. Each accepted connection becomes an
/// `InterfaceHandle` sent to the event loop via `new_interface_tx`.
///
/// The listener itself carries no packets, so it never becomes a routable
/// interface; it is announced to the reporting inventory instead (Codeberg
/// #177), which is what `interface_stats` reports it out of, and every
/// accepted connection registers its reference display identity there before
/// the handle is sent on.
///
/// The accept loop exits when the event loop drops `new_interface_rx`
/// (detected via `Sender::closed()`).
pub(crate) struct TcpServerConfig {
    pub bind_addr: SocketAddr,
    /// A listener the caller already bound; `bind_addr` is then only the
    /// fallback name. Carried so a caller that must pick its port number in
    /// advance can hold the port from its probe to this accept loop instead
    /// of handing over a bare number (894: the handoff window between a
    /// number's probe and its bind is open to any socket on the host).
    pub prebound: Option<std::net::TcpListener>,
    /// Config section name — Python `interface.name`, which appears in both
    /// the listener's and every spawned connection's reported name.
    pub section: String,
    pub next_id: Arc<AtomicUsize>,
    pub new_interface_tx: mpsc::Sender<InterfaceHandle>,
    pub buffer_size: usize,
    pub corrupt_every: Option<u64>,
    pub ifac: Option<leviculum_core::ifac::IfacConfig>,
    pub mode: leviculum_core::traits::InterfaceMode,
    /// Declared transit policy (leviculum#51), inherited by every accepted
    /// connection the same way `mode` is.
    pub transit: bool,
    /// Resolved `ingress_control` of the listener, inherited by every accepted
    /// connection (Codeberg #189).
    pub ingress_control: bool,
    /// Inventory id reserved for this listener (its config index) plus the
    /// shared inventory the accept loop registers spawned children in.
    pub listener_id: usize,
    pub inventory: SharedInventory,
    /// Resolved `announce_rate_target/penalty/grace` of the listener.
    pub announce_rate: (Option<u32>, Option<u32>, Option<u32>),
    /// Per-source and total caps and the silent timeouts (1190).
    pub admission: AdmissionConfig,
    /// Keepalive and user timeout of every accepted connection (1176).
    pub liveness: TcpLiveness,
}

/// A server connection's place in its listener's [`ConnTracker`] (1190).
///
/// The connection's task holds it: it reports the first valid frame, takes
/// the tracker's order to close, and gives the place back when it ends,
/// however it ends.
pub(crate) struct ConnLease {
    tracker: Arc<Mutex<ConnTracker>>,
    id: u64,
    close: Option<oneshot::Receiver<()>>,
    /// What it may send (+ciris, leviculum#48).
    watch: Option<Watch>,
}

impl ConnLease {
    /// The place `id` of a connection from `ip`, and whom the driver may blame
    /// for what comes over it.
    pub(super) fn new(
        guard: &Arc<Guard>,
        tracker: &Arc<Mutex<ConnTracker>>,
        id: u64,
        close: oneshot::Receiver<()>,
        ip: std::net::IpAddr,
        now: Instant,
    ) -> (Self, Arc<Neighbour>) {
        let at = Arc::clone(tracker);
        let dismiss = Box::new(move || at.lock_recover().dismiss(id));
        let (itself, counts) = {
            let tracker = tracker.lock_recover();
            (tracker.blocks_peers(), tracker.counts(id))
        };
        let neighbour = Neighbour::new(guard, ip, itself, dismiss, counts, now);
        let lease = Self {
            tracker: Arc::clone(tracker),
            id,
            close: Some(close),
            watch: Some(Watch::new(Arc::clone(&neighbour), now)),
        };
        (lease, neighbour)
    }

    /// What tells the connection's task to end.
    pub(super) fn take_close(&mut self) -> Option<oneshot::Receiver<()>> {
        self.close.take()
    }

    pub(super) fn take_watch(&mut self) -> Option<Watch> {
        self.watch.take()
    }

    /// The connection has delivered a frame.
    pub(super) fn has_spoken(&self) {
        self.tracker.lock_recover().mark_spoken(self.id);
    }
}

impl Drop for ConnLease {
    fn drop(&mut self) {
        self.tracker.lock_recover().remove(self.id);
    }
}

#[cfg(test)]
pub(crate) fn spawn_tcp_server(config: TcpServerConfig) -> Result<(), io::Error> {
    spawn_tcp_server_with_mtu(config, TCP_HW_MTU, &Guard::quiet())
}

/// Start the server `config` describes. +ciris (leviculum#81): every connection
/// it accepts has the MTU `hw_mtu`, and `guard` says who may connect
/// (leviculum#48).
pub(crate) fn spawn_tcp_server_with_mtu(
    config: TcpServerConfig,
    hw_mtu: u32,
    guard: &Arc<Guard>,
) -> Result<(), io::Error> {
    let TcpServerConfig {
        bind_addr,
        prebound,
        section,
        next_id,
        new_interface_tx,
        buffer_size,
        corrupt_every,
        ifac,
        mode,
        transit,
        ingress_control,
        listener_id,
        inventory,
        announce_rate,
        admission,
        liveness,
    } = config;

    // A server holds one descriptor per client: use the hard limit, and do
    // not start on fewer than a server needs (1190: 1 001 of 1 024 held).
    let nofile = raise_nofile_limit();
    let total_cap = match effective_total_cap(
        admission.max_connections,
        nofile.map(|l| l.soft),
        open_fds(),
    ) {
        Ok(cap) => cap,
        Err(free) => {
            return Err(io::Error::other(format!(
                "TCP server {section}: only {free} file descriptors are free, a server \
                 needs at least {MIN_SERVER_FDS}; raise LimitNOFILE / ulimit -n"
            )))
        }
    };
    if total_cap != admission.max_connections {
        tracing::info!(
            "TCP server {}: total connection cap {} lowered to {} by the descriptor limit",
            section,
            admission.max_connections,
            total_cap
        );
    }
    let tracker = Arc::new(Mutex::new(ConnTracker::new(AdmissionConfig {
        max_connections: total_cap,
        ..admission
    })));
    let guard = Arc::clone(guard);

    // Bind synchronously so errors propagate to the caller immediately. A
    // prebound listener is taken as it is: its port has been held since the
    // caller's own bind, which is the point of handing a listener over.
    let std_listener = match prebound {
        Some(listener) => listener,
        None => std::net::TcpListener::bind(bind_addr)?,
    };
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;

    // The bound address is what Python reports (`self.bind_ip`/`bind_port`),
    // which matters for a wildcard or port-0 bind.
    let bound = listener.local_addr().unwrap_or(bind_addr);
    guard.serves(&tracker);
    tracing::info!("TCP server listening on {}", bound);

    inventory.lock_recover().add_listener(
        listener_id,
        ListenerRow {
            identity: InterfaceIdentity {
                name: inventory_names::tcp_listener_name(&section, bound),
                short_name: section.clone(),
                type_name: "TCPServerInterface",
                parent: None,
            },
            bitrate: TCP_BITRATE_GUESS,
            hw_mtu: hw_mtu as i64,
            mode,
            announce_rate,
            ifac_size_bits: ifac.as_ref().map(|c| (c.ifac_size() * 8) as i64),
            departed_rxb: 0,
            departed_txb: 0,
            bound_addr: Some(bound),
            admission: Some(Arc::clone(&tracker)),
        },
    );

    tokio::spawn(async move {
        let mut backoff = AcceptBackoff::default();
        let mut janitor = tokio::time::interval(SILENT_CHECK_INTERVAL);
        janitor.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = listener.accept() => {
                    match result {
                        Ok((stream, peer_addr)) => {
                            backoff.on_success();
                            let now = Instant::now();
                            let ip = peer_addr.ip();
                            let decision = tracker.lock_recover().admit_by(&guard, ip, now);
                            let (conn_id, close) = match decision {
                                Admission::Accept { id, close, evicted } => {
                                    if let Some(victim) = evicted {
                                        report_silent_close(&tracker, &section, &victim, now);
                                        victim.close();
                                    }
                                    (id, close)
                                }
                                Admission::Refuse { reason, source, held, report } => {
                                    refuse(stream, reason, source, held, report, &section, peer_addr);
                                    continue;
                                }
                            };
                            let (lease, neighbour) =
                                ConnLease::new(&guard, &tracker, conn_id, close, ip, now);
                            let id = InterfaceId(next_id.fetch_add(1, Ordering::Relaxed));
                            // The driver's name goes into every log line about
                            // this connection, so it carries the source's
                            // daily pseudonym, not its address (order 1678).
                            // The live inventory row below keeps the address
                            // while the connection lives, with the same tag
                            // beside it.
                            let src_tag = crate::peer_tag::tag(peer_addr.ip());
                            let shown = crate::peer_tag::show_addr(peer_addr);
                            let name = format!("tcp_server/{shown}");
                            inventory.lock_recover().add_spawned(
                                id.0,
                                InterfaceIdentity {
                                    name: inventory_names::tcp_spawned_name(&section, peer_addr),
                                    short_name: inventory_names::tcp_spawned_short_name(&section),
                                    // Python spawns a TCPClientInterface for an
                                    // accepted connection (TCPInterface.py:578).
                                    type_name: "TCPClientInterface",
                                    parent: Some(listener_id),
                                },
                            );
                            inventory.lock_recover().set_src_tag(id.0, src_tag.to_string());
                            stream.set_nodelay(true).ok();
                            apply_liveness_options(&stream, &liveness).ok();
                            let mut handle = spawn_tcp_interface_from_stream(
                                id, name.clone(), stream, buffer_size, corrupt_every,
                                Some(lease), hw_mtu,
                            );
                            // Inherit IFAC config from parent TCP server listener.
                            handle.info.ifac = ifac.clone();
                            // Codeberg #104: the accepted (spawned) child inherits
                            // the listener's propagation mode so inbound-side mode
                            // rules (AP/roaming/etc.) apply to peers connecting to
                            // this server, mirroring Python
                            // `spawned_interface.mode = self.mode` (TCPInterface.py:625).
                            handle.info.mode = mode;
                            // leviculum#51: and its declared transit policy —
                            // a no-transit listener's children are leaf-only.
                            handle.info.transit = transit;
                            // Codeberg #189: and its ingress control, mirroring
                            // `spawned_interface.ingress_control =
                            // self.ingress_control` (TCPInterface.py:582). The
                            // operator configures the limiter on the listener,
                            // which is the only entry a config file has for an
                            // accepted connection.
                            handle.info.ingress_control = Some(ingress_control);
                            handle.counters.remote.set(peer_addr); // +ciris leviculum#79
                            handle.counters.connects_from(neighbour); // +ciris leviculum#48
                            tracing::info!("Accepted connection: {} ({}) src={}", name, id, shown);
                            if new_interface_tx.send(handle).await.is_err() {
                                break; // event loop shut down
                            }
                        }
                        Err(e) => {
                            // Pause before the next accept: on EMFILE the
                            // connection stays queued and an immediate retry
                            // fails the same way, a busy loop (1190).
                            let (pause, report) = backoff.on_error(Instant::now());
                            if let Some(errors) = report {
                                tracing::warn!(
                                    event = "TCP_ACCEPT_BACKOFF",
                                    iface = %section,
                                    errors = errors,
                                    fds = %fd_usage(),
                                    error = %e,
                                );
                            }
                            tokio::select! {
                                _ = tokio::time::sleep(pause) => {}
                                _ = new_interface_tx.closed() => break,
                            }
                        }
                    }
                }
                _ = janitor.tick() => {
                    let now = Instant::now();
                    let closed = tracker.lock_recover().expire(now);
                    for victim in closed {
                        report_silent_close(&tracker, &section, &victim, now);
                        victim.close();
                    }
                }
                _ = new_interface_tx.closed() => {
                    tracing::debug!("TCP server shutting down (event loop exited)");
                    break;
                }
            }
        }
    });

    Ok(())
}

/// How often the accept loop looks for connections past the silent timeout.
const SILENT_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// Close a connection the admission tracker refused, right after accept, and
/// say so when the tracker says a report is due. The close is a reset
/// (`SO_LINGER` 0): a refused flood would otherwise leave one `TIME_WAIT`
/// per attempt on our side.
pub(super) fn refuse(
    stream: tokio::net::TcpStream,
    reason: Refusal,
    source: SourceKey,
    held: usize,
    report: bool,
    section: &str,
    peer: SocketAddr,
) {
    socket2::SockRef::from(&stream)
        .set_linger(Some(Duration::ZERO))
        .ok();
    drop(stream);
    if !report {
        return;
    }
    match reason {
        Refusal::Source => tracing::warn!(
            event = "TCP_SOURCE_CAPPED",
            iface = %section,
            source = %crate::peer_tag::show_ip(source.ip()),
            held = held,
        ),
        Refusal::Total => tracing::warn!(
            event = "TCP_TOTAL_CAPPED",
            iface = %section,
            source = %crate::peer_tag::show_ip(peer.ip()),
            held = held,
        ),
        Refusal::Hurry => tracing::warn!(
            event = "TCP_SOURCE_HURRIES",
            iface = %section,
            source = %crate::peer_tag::show_ip(source.ip()),
            held = held,
        ),
        // `PEER_BLOCKED` said so when it was.
        Refusal::Blocked => {}
    }
}

/// Log a silent close, at most once per ten seconds (the tracker counts the
/// rest into `suppressed`), and one that made room for somebody the host knows.
pub(super) fn report_silent_close(
    tracker: &Mutex<ConnTracker>,
    section: &str,
    closed: &Closed,
    now: Instant,
) {
    if let Some(suppressed) = tracker.lock_recover().silent_report(now) {
        tracing::info!(
            event = "TCP_SILENT_CLOSED",
            iface = %section,
            source = %crate::peer_tag::show_ip(closed.peer),
            after_s = closed.after.as_secs(),
            reason = closed.reason,
            suppressed = suppressed,
        );
    }
}

/// Spawn a TCP client interface with automatic reconnection.
///
/// Creates the channel pair once and spawns a reconnect task that owns them.
/// The `InterfaceHandle` is returned immediately, the initial connect happens
/// asynchronously in the background, so `start()` returns without blocking.
///
/// During disconnect, the `incoming_tx` stays alive so the driver never sees
/// `Disconnected`. Outgoing packets buffer in the channel (up to `buffer_size`);
/// excess packets are dropped with `BufferFull`. On reconnect, buffered packets
/// are sent on the new stream.
pub(crate) fn spawn_tcp_client_with_reconnect(config: TcpClientConfig) -> InterfaceHandle {
    spawn_tcp_client_with_mtu(config, TCP_HW_MTU)
}

/// +ciris (leviculum#81): [`spawn_tcp_client_with_reconnect`] with another MTU
/// than [`TCP_HW_MTU`].
pub(crate) fn spawn_tcp_client_with_mtu(config: TcpClientConfig, hw_mtu: u32) -> InterfaceHandle {
    let (incoming_tx, incoming_rx) = mpsc::channel(config.buffer_size);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(config.buffer_size);
    let counters = Arc::new(InterfaceCounters::new());
    // Offline until the reconnect loop's first successful connect (L-0020);
    // covers the window between registration and the task's first attempt.
    counters.set_online(false);
    let ready = ReadySignal::new();

    let id = config.id;
    let task_name = config.name.clone();
    let task_counters = Arc::clone(&counters);
    let task_ready = Arc::clone(&ready);

    tokio::spawn(async move {
        tcp_client_reconnect_task(
            id,
            config.target,
            config.resolver,
            task_name,
            incoming_tx,
            outgoing_rx,
            config.corrupt_every,
            config.reconnect_interval,
            config.max_reconnect_tries,
            config.reconnect_max_interval,
            config.connect_timeout,
            task_counters,
            config.reconnect_notify,
            config.tunnel_notify,
            task_ready,
            config.socks_target,
            config.shutdown,
            config.outbound_socket_hook,
            config.liveness,
            config.failover,
            hw_mtu,
        )
        .await;
    });

    InterfaceHandle {
        next_tag: None,
        egress: Default::default(),
        info: InterfaceInfo {
            transit: true,
            id,
            name: config.name,
            hw_mtu: Some(hw_mtu),
            is_local_client: false,
            bitrate: None,
            announce_cap_bitrate: None,
            tx_jitter_max_ms: None,
            tx_hold_spread_max_ms: None,
            acquisition: None,
            frame_turnaround_ms: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            kind: leviculum_core::traits::InterfaceKind::Tcp,
            ingress_control: None,
            path_choice: leviculum_core::transport::PathChoice::Hops,
        },
        incoming: incoming_rx,
        outgoing: outgoing_tx,
        counters,
        credit: None,
        ready,
        teardown: None,
    }
}

/// Control handle for a TCP client interface added at runtime via
/// [`ReticulumNode::spawn_tcp_client`](crate::driver::ReticulumNode::spawn_tcp_client).
///
/// Hold it to keep the interface attached; drop it (or call [`detach`]) to
/// detach — the reconnect loop stops, its channel closes, and the event loop
/// removes the interface from routing, cleanly, without rebuilding the node.
///
/// [`detach`]: TcpClientHandle::detach
pub struct TcpClientHandle {
    id: InterfaceId,
    // Dropping this sender resolves the task's shutdown receiver, which stops
    // the reconnect loop -> closes the incoming channel -> event loop detaches.
    _shutdown: oneshot::Sender<()>,
}

impl TcpClientHandle {
    pub(crate) fn new(id: InterfaceId, shutdown: oneshot::Sender<()>) -> Self {
        Self {
            id,
            _shutdown: shutdown,
        }
    }

    /// The id the node assigned to this interface.
    pub fn id(&self) -> InterfaceId {
        self.id
    }

    /// Detach the interface now. Equivalent to dropping the handle; provided as
    /// an explicit, self-documenting call for host bindings.
    pub fn detach(self) {}
}

/// Bounded exponential backoff between reconnect attempts (no jitter).
///
/// Attempts `1..=3` wait exactly `base`, so a transient blip heals as fast as a
/// Python peer would (see the deviation note on [`tcp_client_reconnect_task`]).
/// From attempt 4 on the delay doubles each attempt, clamped at `max`. The
/// result is monotonically non-decreasing in `attempt` and never exceeds `max`.
pub(crate) fn backoff_delay(attempt: u64, base: Duration, max: Duration) -> Duration {
    if attempt <= 3 {
        return base.min(max);
    }
    // 1 doubling at attempt 4, 2 at attempt 5, ... All arithmetic saturates so
    // a large attempt count can never overflow; it simply pins to `max`.
    let doublings = attempt - 3;
    let base_nanos = base.as_nanos();
    let scaled = if doublings >= 128 {
        u128::MAX
    } else {
        base_nanos.saturating_mul(1u128 << doublings)
    };
    let capped = scaled.min(max.as_nanos());
    Duration::from_nanos(capped.min(u64::MAX as u128) as u64)
}

/// +ciris: the waits before the first dials after a connection that had stood
/// for [`QUICK_AFTER`] is lost. A server that restarts is back within a second
/// or two, and what a user wrote waits for this (CIRISEdge#1214). The usual
/// schedule follows.
const QUICK_DELAYS: [Duration; 3] = [
    Duration::from_millis(500),
    Duration::from_millis(1_000),
    Duration::from_millis(2_000),
];

/// +ciris: how long a connection must have stood for its loss to be followed by
/// quick dials: a server that drops every connection at once is not hammered.
const QUICK_AFTER: Duration = Duration::from_secs(10);

/// +ciris: the wait before dial `attempt` (from 1) of an outage, jitter
/// included. `stood`: how long the connection lost had stood, if one was.
pub(crate) fn reconnect_delay(
    name: &str,
    attempt: u64,
    stood: Option<Duration>,
    base: Duration,
    max: Duration,
) -> Duration {
    let quick = QUICK_DELAYS.len() as u64;
    if stood.is_none_or(|s| s < QUICK_AFTER) {
        return backoff_jitter(name, attempt, backoff_delay(attempt, base, max));
    }
    if attempt > quick {
        let later = attempt - quick;
        return backoff_jitter(name, attempt, backoff_delay(later, base, max));
    }
    // Anywhere from half to one and a half times the wait: everybody a server
    // had comes back to it now, and not in one instant.
    let i = usize::try_from(attempt.saturating_sub(1)).unwrap_or(0);
    let delay = QUICK_DELAYS[i.min(QUICK_DELAYS.len() - 1)].min(base);
    delay / 2 + spread(process_seed(), name, attempt, delay)
}

/// Uniform over `[0, range)`, by `seed`, name and attempt.
fn spread(seed: u64, name: &str, attempt: u64, range: Duration) -> Duration {
    let part = (jitter_hash(seed, name, attempt) % 100_000) as u32;
    range * part / 100_000
}

/// This process's own number. An interface name says nothing about the node:
/// every client of one server may call its interface the same.
fn process_seed() -> u64 {
    static SEED: std::sync::OnceLock<u64> = std::sync::OnceLock::new();
    *SEED.get_or_init(|| rand_core::RngCore::next_u64(&mut rand_core::OsRng))
}

/// +/-20 % jitter on a backoff delay, by process, interface name and attempt,
/// so a fleet of nodes does not reconnect in lockstep.
///
/// +ciris: the process is part of it. By name and attempt alone every client of
/// a server drew the same offset, for all of them name the interface alike, and
/// a server that came back had them all in the same instant (CIRISEdge#1214).
pub(crate) fn backoff_jitter(name: &str, attempt: u64, delay: Duration) -> Duration {
    seeded_jitter(process_seed(), name, attempt, delay)
}

fn jitter_hash(seed: u64, name: &str, attempt: u64) -> u64 {
    // FNV-1a over the seed, the name bytes and the attempt number.
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for b in seed.to_le_bytes() {
        hash ^= u64::from(b);
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for b in name.as_bytes() {
        hash ^= *b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    for b in attempt.to_le_bytes() {
        hash ^= b as u64;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    hash
}

fn seeded_jitter(seed: u64, name: &str, attempt: u64, delay: Duration) -> Duration {
    let hash = jitter_hash(seed, name, attempt);
    // Offset in parts-per-100_000, uniform over [-20_000, +20_000] => +/-20 %.
    let offset = (hash % 40_001) as i64 - 20_000;
    let nanos = delay.as_nanos() as i128;
    let adjusted = nanos + nanos * offset as i128 / 100_000;
    Duration::from_nanos(adjusted.max(0) as u64)
}

/// Whether a reconnect failure at this attempt should emit a `warn!` line.
///
/// Attempts `1..=3` always log (they mirror the base-rate retries). After that,
/// log only on attempt-count doublings (4, 8, 16, ...): each doubling of the
/// backoff delay gets at most one line, and once the delay caps the spacing
/// keeps widening, so a permanently-dead peer logs at most once per capped
/// interval instead of twice every `reconnect_interval`.
pub(crate) fn should_log_failure(attempt: u64) -> bool {
    attempt <= 3 || attempt.is_power_of_two()
}

/// The single info line emitted on a successful connect. A connect that
/// followed at least one failed attempt reports the recovery (attempt count and
/// how long the peer was gone); a clean first connect just states the endpoint.
/// Exactly one line per successful connect, by construction.
fn connect_log_line(
    name: &str,
    addr: SocketAddr,
    failed_attempts: u64,
    outage: Option<Duration>,
) -> String {
    if failed_attempts > 0 {
        let elapsed = outage.unwrap_or_default();
        format!("{name}: reconnected to {addr} after {failed_attempts} attempt(s), {elapsed:.1?}")
    } else {
        format!("{name}: connected to {addr}")
    }
}

/// Reconnect wrapper for TCP client connections.
///
/// Owns the channel endpoints and keeps them alive across reconnection cycles.
/// The driver never sees `RecvEvent::Disconnected`, only a gap in incoming
/// packets during downtime. On reconnection (not the first connect), sends a
/// notification on `reconnect_notify` so the driver can call
/// `handle_interface_up` to re-announce destinations (Block D).
#[allow(clippy::too_many_arguments)]
async fn tcp_client_reconnect_task(
    id: InterfaceId,
    target: TcpTarget,
    resolver: Option<crate::resolver::HostResolver>,
    name: String,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    outgoing_rx: mpsc::Receiver<OutgoingPacket>,
    corrupt_every: Option<u64>,
    reconnect_interval: Duration,
    max_reconnect_tries: Option<u64>,
    reconnect_max_interval: Duration,
    connect_timeout: Duration,
    counters: Arc<InterfaceCounters>,
    reconnect_notify: Option<mpsc::Sender<InterfaceId>>,
    tunnel_notify: Option<mpsc::Sender<InterfaceId>>,
    ready: Arc<ReadySignal>,
    socks_target: Option<(String, u16)>,
    shutdown: Option<oneshot::Receiver<()>>,
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    liveness: TcpLiveness,
    failover: Option<crate::auto_servers::ServerSlot>,
    hw_mtu: u32,
) {
    // A runtime-added interface carries a detach signal; racing the reconnect
    // loop against it stops the loop at whatever await it is parked on (connect,
    // serve, or backoff). Dropping the handle resolves the receiver, so detach
    // needs no explicit message. File-config interfaces pass `None` and just run
    // the loop directly.
    let loop_fut = tcp_client_reconnect_loop(
        id,
        target,
        resolver,
        name.clone(),
        incoming_tx,
        outgoing_rx,
        corrupt_every,
        reconnect_interval,
        max_reconnect_tries,
        reconnect_max_interval,
        connect_timeout,
        counters,
        reconnect_notify,
        tunnel_notify,
        ready,
        socks_target,
        outbound_socket_hook,
        liveness,
        failover,
        hw_mtu,
    );
    match shutdown {
        Some(sd) => {
            tokio::select! {
                _ = loop_fut => {}
                _ = sd => tracing::info!("{}: detached", name),
            }
        }
        None => loop_fut.await,
    }
}

/// Create an outbound TCP socket, run the hook against it, then dial — so the
/// hook sees the fd before connect.
async fn connect_hooked(
    addr: SocketAddr,
    hook: &Option<crate::socket_hook::OutboundSocketHook>,
) -> io::Result<tokio::net::TcpStream> {
    crate::socket_hook::connect_hooked(addr, hook.as_ref()).await
}

/// Which step of a connect attempt failed, for the `TCP_CONNECT_FAILED` line.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum DialStage {
    /// The target name gave no address (or the lookup timed out).
    Resolve,
    /// Every address the name gave refused or timed out.
    Connect,
    /// The SOCKS5 proxy was reached but its CONNECT failed.
    Socks,
}

impl DialStage {
    fn as_str(self) -> &'static str {
        match self {
            DialStage::Resolve => "resolve",
            DialStage::Connect => "connect",
            DialStage::Socks => "socks",
        }
    }
}

/// One connect attempt's dial: resolve `target` afresh, then try every
/// address it gave, in order, each bounded by `connect_timeout`.
///
/// The reference dials only the first `getaddrinfo` entry
/// (`TCPInterface.py`, `connect`); trying the rest is a local choice that
/// is invisible on the wire and lets a dual-stack name whose first family is
/// unreachable still connect on this attempt instead of never.
async fn dial(
    target: &TcpTarget,
    resolver: Option<&crate::resolver::HostResolver>,
    connect_timeout: Duration,
    hook: &Option<crate::socket_hook::OutboundSocketHook>,
) -> Result<(tokio::net::TcpStream, SocketAddr), (DialStage, io::Error)> {
    let addrs = match tokio::time::timeout(
        connect_timeout,
        crate::resolver::resolve(resolver, &target.host, target.port),
    )
    .await
    {
        Ok(Ok(addrs)) => addrs,
        Ok(Err(e)) => return Err((DialStage::Resolve, e)),
        Err(_elapsed) => {
            return Err((
                DialStage::Resolve,
                io::Error::new(io::ErrorKind::TimedOut, "lookup timed out"),
            ))
        }
    };
    let mut last = None;
    for addr in addrs {
        // Bound each address: a connect that does not resolve within
        // `connect_timeout` (Windows SYN-retransmit to a closed loopback port,
        // a black-holed peer that never sends RST) is abandoned, keeping
        // give-up deterministic across platforms.
        match tokio::time::timeout(connect_timeout, connect_hooked(addr, hook)).await {
            Ok(Ok(stream)) => return Ok((stream, addr)),
            Ok(Err(e)) => last = Some(e),
            Err(_elapsed) => {
                last = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connect attempt timed out",
                ))
            }
        }
    }
    Err((
        DialStage::Connect,
        last.unwrap_or_else(|| io::Error::other(format!("no addresses for {target}"))),
    ))
}

#[allow(clippy::too_many_arguments)]
async fn tcp_client_reconnect_loop(
    id: InterfaceId,
    mut target: TcpTarget,
    resolver: Option<crate::resolver::HostResolver>,
    name: String,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    outgoing_rx: mpsc::Receiver<OutgoingPacket>,
    corrupt_every: Option<u64>,
    reconnect_interval: Duration,
    max_reconnect_tries: Option<u64>,
    reconnect_max_interval: Duration,
    connect_timeout: Duration,
    counters: Arc<InterfaceCounters>,
    reconnect_notify: Option<mpsc::Sender<InterfaceId>>,
    tunnel_notify: Option<mpsc::Sender<InterfaceId>>,
    ready: Arc<ReadySignal>,
    socks_target: Option<(String, u16)>,
    outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    liveness: TcpLiveness,
    failover: Option<crate::auto_servers::ServerSlot>,
    hw_mtu: u32,
) {
    // Backoff DELIBERATELY DEVIATES from Python `RNS/Interfaces/TCPInterface.py`,
    // which uses `RECONNECT_WAIT = 5` and `RECONNECT_MAX_TRIES = None`: a fixed
    // 5 s retry, forever, logging each attempt. A dead peer there costs ~17,280
    // attempts and ~34,560 journal lines per day. This deviation is permitted by
    // the project deviation rule: a client's reconnect cadence and its local
    // logging are wire-invisible and semantics-invisible (no peer observes them),
    // and the change measurably improves Priority-1 operation on constrained
    // nodes (far less wasted work, a readable journal). The trade is that a
    // returning peer's reconnect latency rises from <=`reconnect_interval` to
    // <=`reconnect_max_interval`. We still NEVER give up by default
    // (`max_reconnect_tries = None`): backoff replaces abandonment, which would
    // cost delivery. Attempts 1..=3 stay at the base interval so a transient
    // blip heals exactly as fast as a Python peer would.
    // +ciris: and after a connection that had stood, three quick dials come
    // before all of it (see [`reconnect_delay`]).
    let mut stood: Option<Duration> = None;
    let mut outbox = Outbox::new(outgoing_rx);
    let mut attempt = 0u64;
    let mut has_connected_before = false;
    // Set on the first failed cycle of an outage, cleared on the next success,
    // so the success line can report how long the peer was gone.
    let mut outage_start: Option<Instant> = None;
    // This task honours the host's "reconnect now" (leviculum#84).
    counters.enable_reconnect();
    loop {
        // Between here and a successful connect the carrier is down; say so
        // (L-0020, Python `self.online = False` across teardown/reconnect).
        counters.set_online(false);
        // The name is looked up again on every attempt (Codeberg #461), so a
        // target that did not resolve at start, or whose address moved, is
        // reached once the resolver answers.
        let connect_result = dial(
            &target,
            resolver.as_ref(),
            connect_timeout,
            &outbound_socket_hook,
        )
        .await;
        // A SOCKS proxy target folds into the connect result: `target` reached
        // the proxy, and the CONNECT handshake must succeed before the stream
        // is usable. A handshake failure is just a failed attempt, so backoff
        // and give-up accounting stay identical to a direct dial.
        let connect_result = match connect_result {
            Ok((mut stream, addr)) => {
                stream.set_nodelay(true).ok();
                apply_liveness_options(&stream, &liveness).ok();
                match &socks_target {
                    Some((host, port)) => match tokio::time::timeout(
                        connect_timeout,
                        socks5_connect(&mut stream, host, *port),
                    )
                    .await
                    {
                        Ok(Ok(())) => Ok((stream, addr)),
                        Ok(Err(e)) => Err((DialStage::Socks, e)),
                        Err(_elapsed) => Err((
                            DialStage::Socks,
                            io::Error::new(io::ErrorKind::TimedOut, "SOCKS5 handshake timed out"),
                        )),
                    },
                    None => Ok((stream, addr)),
                }
            }
            Err(e) => Err(e),
        };
        match connect_result {
            Ok((stream, addr)) => {
                let is_reconnect = has_connected_before;
                let failed_attempts = attempt;
                let outage = outage_start.take();
                has_connected_before = true;
                // RESET the backoff after any successful connect.
                attempt = 0;
                // Per the wait_for_interface_ready contract (Option α):
                // ready fires when the kernel-level TCP three-way
                // handshake has succeeded.  This is idempotent, so
                // reconnects after a drop are safe — the signal stays
                // ready for the lifetime of the interface.
                ready.signal_ready();
                counters.set_online(true);
                // +ciris leviculum#79: behind a proxy it is the proxy's address.
                if socks_target.is_none() {
                    counters.remote.set(addr);
                }

                // Exactly ONE info line per successful connect.
                tracing::info!(
                    "{}",
                    connect_log_line(&name, addr, failed_attempts, outage.map(|t| t.elapsed()))
                );

                // Notify the driver about reconnection so it can re-announce
                // destinations on the recovered interface (Block D).
                if is_reconnect {
                    if let Some(ref notify) = reconnect_notify {
                        let _ = notify.try_send(id);
                    }
                }

                // Initiate the tunnel synthesize handshake on every successful
                // connect (initial AND reconnect), matching Python's
                // synthesize_tunnel on connect (:179) and reconnect (:297-298).
                // Codeberg #64 initiator side.
                if let Some(ref notify) = tunnel_notify {
                    let _ = notify.try_send(id);
                }

                // Packets queued in the outbox during disconnect will be sent on
                // the new stream. If the channel overflowed (capacity limited),
                // excess packets were dropped by the event loop (BufferFull).
                let served = std::time::Instant::now();
                let end = tcp_interface_task(
                    name.clone(),
                    stream,
                    incoming_tx.clone(),
                    &mut outbox,
                    corrupt_every,
                    Arc::clone(&counters),
                    true,
                    None,
                    hw_mtu,
                )
                .await;
                stood = Some(served.elapsed());
                match end {
                    ServeEnd::Lost(why) => {
                        tracing::warn!(
                            "{}: connection lost, will reconnect ({}; it had lasted {} s)",
                            name,
                            why,
                            served.elapsed().as_secs()
                        );
                    }
                    // The host said the network changed (leviculum#84): the
                    // socket is already dropped. Dial again now, with no
                    // backoff; the next success fires the interface-up path
                    // (`reconnect_notify`, re-announce) and the tunnel
                    // synthesize like any reconnect.
                    ServeEnd::Kicked => {
                        tracing::info!("{}: reconnecting now (host request)", name);
                        if incoming_tx.is_closed() {
                            return;
                        }
                        outage_start.get_or_insert_with(Instant::now);
                        attempt = 0;
                        continue;
                    }
                }
            }
            Err((stage, e)) => {
                // One structured line per failed attempt, unthrottled: the
                // event log is where an operator counts attempts, and the
                // backoff already bounds how many there are.
                let target_str = target.to_string();
                let error = e.to_string();
                tracing::debug!(
                    event = "TCP_CONNECT_FAILED",
                    iface = %crate::event_log::Scalar(&name),
                    target = %crate::event_log::Scalar(&target_str),
                    attempt = attempt + 1,
                    stage = stage.as_str(),
                    error = %crate::event_log::Scalar(&error),
                );
                // The failure warn! is throttled: attempts 1,2,3 and each
                // backoff doubling, then at most once per capped interval.
                // `attempt + 1` is the value the tail below increments to.
                if should_log_failure(attempt + 1) {
                    tracing::warn!(
                        "{}: connect to {} failed: {} (attempt {})",
                        name,
                        target,
                        e,
                        attempt + 1
                    );
                }
            }
        }
        if outage_start.is_none() {
            outage_start = Some(Instant::now());
        }
        attempt += 1;
        if let Some(max) = max_reconnect_tries {
            if attempt >= max {
                tracing::error!("{}: max reconnect attempts ({}) reached", name, max);
                return; // drops incoming_tx → driver sees Disconnected
            }
        }
        // Check if event loop shut down (incoming receiver dropped)
        if incoming_tx.is_closed() {
            tracing::debug!("{}: event loop shut down, stopping reconnect", name);
            return;
        }
        // An automatic server slot leaves an entry that failed
        // FAILOVER_AFTER_FAILURES times in a row (#471 step 3). `attempt`
        // runs on across the move, and with it the backoff: a list of dead
        // entries is not dialled faster than one.
        if let Some(slot) = &failover {
            if attempt.is_multiple_of(crate::auto_servers::FAILOVER_AFTER_FAILURES) {
                if let Some(next) = slot.fail_over() {
                    target = TcpTarget::new(next.host, next.port);
                }
            }
        }
        let delay = reconnect_delay(
            &name,
            attempt,
            stood,
            reconnect_interval,
            reconnect_max_interval,
        );
        tracing::debug!(
            "{}: reconnecting in {:.1?} (attempt {})",
            name,
            delay,
            attempt
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            // A host kick (leviculum#84) ends the backoff: dial again now,
            // and restart the schedule at the base interval.
            _ = counters.reconnect_kicked() => {
                tracing::info!("{}: reconnecting now (host request), backoff skipped", name);
                attempt = 0;
            }
        }
    }
}

/// Why a served connection ended.
enum ServeEnd {
    /// EOF, an I/O error, or a closed channel: the ordinary loss, with its
    /// reason for the log line. The reason never carries an address.
    Lost(String),
    /// The host asked for a reconnect (leviculum#84); the socket was dropped
    /// on purpose.
    Kicked,
}

/// The reason line for an I/O error: which side of the socket met it, its kind,
/// and the system's code, which tells a reset from a timeout on every platform
/// and in every system language.
fn lost_by(side: &str, e: &io::Error) -> String {
    match e.raw_os_error() {
        Some(code) => format!("{side}: {:?}, os error {code}", e.kind()),
        None => format!("{side}: {:?}", e.kind()),
    }
}

/// `why`, with how long the far end had sent nothing.
fn quiet(why: String, heard: std::time::Instant) -> String {
    format!(
        "{why}, nothing received for {} s",
        heard.elapsed().as_secs()
    )
}

/// Perform a SOCKS5 CONNECT handshake to `host:port` over an established stream.
///
/// No authentication, address type domain — the proxy resolves the host, so an
/// onion or any name works without local DNS. Returns once the proxy confirms
/// the tunnel; framing then proceeds on the same stream transparently.
async fn socks5_connect(
    stream: &mut tokio::net::TcpStream,
    host: &str,
    port: u16,
) -> io::Result<()> {
    use tokio::io::AsyncReadExt;

    let host_bytes = host.as_bytes();
    let host_len = u8::try_from(host_bytes.len())
        .map_err(|_| io::Error::new(io::ErrorKind::InvalidInput, "SOCKS5 host too long"))?;

    // Greeting: VER=5, one method offered, NO-AUTH (0x00).
    stream.write_all(&[0x05, 0x01, 0x00]).await?;
    let mut method = [0u8; 2];
    stream.read_exact(&mut method).await?;
    if method != [0x05, 0x00] {
        return Err(io::Error::new(
            io::ErrorKind::PermissionDenied,
            "SOCKS5 proxy rejected no-auth",
        ));
    }

    // Request: VER=5, CMD=CONNECT, RSV=0, ATYP=domain, len, host, port.
    let mut req = Vec::with_capacity(7 + host_bytes.len());
    req.extend_from_slice(&[0x05, 0x01, 0x00, 0x03, host_len]);
    req.extend_from_slice(host_bytes);
    req.extend_from_slice(&port.to_be_bytes());
    stream.write_all(&req).await?;

    // Reply: VER, REP, RSV, ATYP, then a bound address we discard.
    let mut head = [0u8; 4];
    stream.read_exact(&mut head).await?;
    if head[1] != 0x00 {
        return Err(io::Error::new(
            io::ErrorKind::ConnectionRefused,
            format!("SOCKS5 CONNECT failed (reply {:#04x})", head[1]),
        ));
    }
    let bnd_len = match head[3] {
        0x01 => 4,
        0x04 => 16,
        0x03 => {
            let mut len = [0u8; 1];
            stream.read_exact(&mut len).await?;
            len[0] as usize
        }
        other => {
            return Err(io::Error::new(
                io::ErrorKind::InvalidData,
                format!("SOCKS5 reply has unknown ATYP {other:#04x}"),
            ))
        }
    };
    let mut discard = vec![0u8; bnd_len + 2];
    stream.read_exact(&mut discard).await?;
    Ok(())
}

/// Packets on their way out of a stream interface, across its connections:
/// what the event loop queued, and in front of it what a connection took from
/// that queue. A lost connection costs the frame it was in the middle of; the
/// ones it had not begun are here for the next.
pub(super) struct Outbox {
    pub(super) queued: mpsc::Receiver<OutgoingPacket>,
    pub(super) taken: VecDeque<OutgoingPacket>,
}

impl Outbox {
    pub(super) fn new(queued: mpsc::Receiver<OutgoingPacket>) -> Self {
        Outbox {
            queued,
            taken: VecDeque::new(),
        }
    }

    /// How many bytes it took that wait here still.
    pub(super) fn not_handed_over(&self) -> usize {
        self.taken.iter().map(|packet| packet.data.len()).sum()
    }
}

/// The frames one connection is writing.
#[derive(Default)]
struct Writing {
    /// The frames, written up to `at`. Empty when nothing is being written.
    frames: Vec<u8>,
    at: usize,
    /// Where each frame that has not begun starts. They are the first ones
    /// of [`Outbox::taken`].
    starts: VecDeque<usize>,
}

impl Writing {
    /// Write what `outbox` has taken for as long as the socket takes it,
    /// never waiting for it. `true` once everything is written; until then
    /// call again when the socket is writable.
    fn go_on(
        &mut self,
        writer: &tokio::net::tcp::OwnedWriteHalf,
        outbox: &mut Outbox,
        mut framed: impl FnMut(&mut [u8]),
    ) -> io::Result<bool> {
        loop {
            if self.at == self.frames.len() {
                self.frames.clear();
                self.at = 0;
                if outbox.taken.is_empty() {
                    // The buffer goes back to the thread for the next
                    // connection that writes; a connection waiting for its
                    // peer had one to itself.
                    let buf = std::mem::take(&mut self.frames);
                    WRITE_BUFFER.with_borrow_mut(|kept| {
                        if kept.capacity() < buf.capacity() {
                            *kept = buf;
                        }
                    });
                    return Ok(true);
                }
                if self.frames.capacity() == 0 {
                    self.frames = WRITE_BUFFER.take();
                }
                for packet in &outbox.taken {
                    if self.frames.len() >= WRITE_BUFFER_LEN {
                        break;
                    }
                    self.starts.push_back(self.frames.len());
                    append_frame(&packet.data, &mut self.frames);
                }
                framed(&mut self.frames);
            }
            match writer.try_write(&self.frames[self.at..]) {
                Ok(n) => {
                    self.at += n;
                    while self.starts.front().is_some_and(|start| *start < self.at) {
                        self.starts.pop_front();
                        outbox.taken.pop_front();
                    }
                }
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
                Err(e) => return Err(e),
            }
        }
    }
}

impl Writing {
    /// How many bytes of what `outbox` has taken are not written yet.
    fn unwritten(&self, outbox: &Outbox) -> usize {
        let later = outbox.taken.iter().skip(self.starts.len());
        let later: usize = later.map(|packet| packet.data.len()).sum();
        self.frames.len() - self.at + later
    }
}

/// One read's worth of `reader`, deframed: the bytes read (0 is the end of
/// the stream) and what they completed. The deframer is made with the first
/// byte that needs one.
fn read_frames(
    reader: &tokio::net::tcp::OwnedReadHalf,
    deframer: &mut Option<Deframer>,
    hw_mtu: u32,
) -> io::Result<(usize, Vec<DeframeResult>)> {
    READ_BUFFER.with_borrow_mut(|buf| {
        buf.resize(READ_BUFFER_LEN, 0);
        let n = reader.try_read(buf)?;
        if n == 0 {
            return Ok((0, Vec::new()));
        }
        let results = deframer
            .get_or_insert_with(|| super::deframer(hw_mtu))
            .process(&buf[..n]);
        Ok((n, results))
    })
}

/// Resolves at the end of a pause.
pub(super) async fn pause(until: Option<tokio::time::Instant>) {
    match until {
        Some(until) => tokio::time::sleep_until(until).await,
        None => std::future::pending().await,
    }
}

/// Interface task owning the TCP stream
///
/// Handles bidirectional I/O:
/// - Read path: readable → try_read → HDLC deframe → incoming_tx.send()
/// - Write path: outbox → HDLC frames → try_write, again when writable
///
/// It never waits for a write (+ciris). One can carry more than the kernel's
/// buffers hold, and two ends sending hard would then each wait for the other
/// to read.
///
/// `outbox` outlives the connection, so the reconnect wrapper can hand it to
/// the next one. Packets queued during disconnect are sent on the new
/// connection.
#[allow(clippy::too_many_arguments)]
async fn tcp_interface_task(
    name: String,
    stream: tokio::net::TcpStream,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    outbox: &mut Outbox,
    corrupt_every: Option<u64>,
    counters: Arc<InterfaceCounters>,
    honour_kick: bool,
    mut lease: Option<ConnLease>,
    hw_mtu: u32,
) -> ServeEnd {
    let (reader, writer) = stream.into_split();

    // A connection holds no buffer until it needs one: no deframer until its
    // first byte, and the read and write buffers are the thread's (1190; the
    // incident's flood never sent a byte).
    let mut close = lease.as_mut().and_then(ConnLease::take_close);
    // +ciris (leviculum#48): what the other end may send, and until when
    // nothing it sends is read.
    let mut watch = lease.as_mut().and_then(ConnLease::take_watch);
    let mut paused: Option<tokio::time::Instant> = None;
    let mut spoken = false;
    let mut deframer: Option<Deframer> = None;
    let mut writing = Writing::default();
    let mut batch: Vec<OutgoingPacket> = Vec::new();
    let mut corrupt_rng = Xorshift64::from_entropy();
    // Every batch of frames before the first byte of it is written.
    let mut framed = |frames: &mut [u8]| {
        if let Some(n) = corrupt_every {
            if CORRUPT_ACTIVE.load(Ordering::Relaxed) {
                let count = maybe_corrupt(frames, n, &mut corrupt_rng);
                if count > 0 {
                    tracing::trace!(
                        "TCP {} corrupted {} byte(s) in {} bytes of frames",
                        name,
                        count,
                        frames.len()
                    );
                }
            }
        }
        // Counted before the write: the moment the peer can
        // observe any byte of these frames, the counter must
        // already cover it, or a stats snapshot synchronized
        // through peer-side state reads 0 for traffic that
        // provably moved (Codeberg #389). On a write error the
        // frames are charged although their tail never left — the
        // connection is torn down right here, so the
        // overcount is bounded by one buffer.
        counters
            .tx_bytes
            .fetch_add(frames.len() as u64, Ordering::Relaxed);
    };
    // When the far end last sent anything: a loss line says how long it had
    // been quiet.
    let mut heard = std::time::Instant::now();
    // The first turn writes what an earlier connection left behind.
    let mut idle = outbox.taken.is_empty();
    // +ciris (leviculum#48): when this task last gave its thread away. Whoever it
    // wakes waits for that thread, and a flood leaves it no other pause.
    let mut turn = std::time::Instant::now();
    // +ciris: what of that which is written has left.
    let mut unsent = super::unsent::Unsent::new(&counters);

    loop {
        unsent.look(writer.as_ref(), || writing.unwritten(outbox));
        if turn.elapsed() >= super::udp_batch::TURN {
            tokio::task::yield_now().await;
            turn = std::time::Instant::now();
        }
        tokio::select! {
            _ = unsent.again() => {}

            // The host's "reconnect now" (leviculum#84). Returning drops both
            // halves of the stream, which closes the socket.
            _ = counters.reconnect_kicked(), if honour_kick => {
                tracing::debug!("TCP interface {} dropped on host request", name);
                return ServeEnd::Kicked;
            }
            // The listener's admission tracker closed this connection as
            // silent, or to make room for a newcomer.
            _ = async {
                match close.as_mut() {
                    Some(rx) => {
                        let _ = rx.await;
                    }
                    None => std::future::pending::<()>().await,
                }
            } => {
                tracing::debug!("TCP interface {} closed by admission control", name);
                return ServeEnd::Lost("closed by admission control".into());
            }

            // +ciris (leviculum#48): a flood waits with whoever sends it.
            _ = pause(paused), if paused.is_some() => paused = None,

            // Read path: wait for socket readability, then one read, so a
            // fast sender cannot keep this task from its other branches
            result = reader.readable(), if paused.is_none() => {
                match result.and_then(|()| read_frames(&reader, &mut deframer, hw_mtu)) {
                    Ok((0, _)) => {
                        tracing::debug!("TCP interface {} disconnected (EOF)", name);
                        return ServeEnd::Lost(quiet("closed by the far end".into(), heard));
                    }
                    Ok((n, results)) => {
                        heard = std::time::Instant::now();
                        counters.rx_bytes.fetch_add(n as u64, Ordering::Relaxed);
                        if let Some(l) = lease.as_ref().filter(|_| !spoken) {
                            if results.iter().any(|r| matches!(r, DeframeResult::Frame(_))) {
                                // Spoken once is spoken for good; the lease
                                // stays until the task ends, so the connection
                                // keeps counting against its source's cap.
                                l.has_spoken();
                                spoken = true;
                            }
                        }
                        for r in results {
                            // HW_MTU enforcement lives in the deframer now.
                            if matches!(r, DeframeResult::Oversized) {
                                tracing::trace!("TCP {}: frame exceeds HW_MTU, discarded", name);
                                continue;
                            }
                            if let DeframeResult::Frame(data) = r {
                                if watch.as_mut().is_some_and(|w| !w.takes(&data, heard)) {
                                    continue;
                                }
                                if incoming_tx.send(IncomingPacket { data, peer: None, radio: None }).await.is_err() {
                                    // Event loop dropped its receiver
                                    return ServeEnd::Lost("node stopping".into());
                                }
                            }
                        }
                        match watch.as_mut().map_or(Next::Read, |w| w.next(heard)) {
                            Next::Read => {}
                            Next::ReadAt(at) => paused = Some(at.into()),
                            Next::End => return ServeEnd::Lost("blocked for what it sent".into()),
                        }
                    }
                    // Readable no more, go back to select!
                    Err(ref e) if e.kind() == io::ErrorKind::WouldBlock => {}
                    Err(e) => {
                        tracing::debug!("TCP interface {} read error: {}", name, e);
                        return ServeEnd::Lost(quiet(lost_by("read", &e), heard));
                    }
                }
            }

            // Write path: whatever the event loop has queued by now goes out
            // with as few calls as it fits in...
            taken = outbox.queued.recv_many(&mut batch, WRITE_BATCH), if idle => {
                if taken == 0 {
                    // Event loop dropped its sender, shut down
                    tracing::debug!("TCP interface {} outgoing channel closed", name);
                    return ServeEnd::Lost("node stopping".into());
                }
                counters.made_room(&batch);
                outbox.taken.extend(batch.drain(..));
                match writing.go_on(&writer, outbox, &mut framed) {
                    Ok(done) => idle = done,
                    Err(e) => {
                        tracing::debug!("TCP interface {} write error: {}", name, e);
                        return ServeEnd::Lost(quiet(lost_by("write", &e), heard));
                    }
                }
            }
            // ...and what the socket had no room for once it has.
            result = writer.writable(), if !idle => {
                match result.and_then(|()| writing.go_on(&writer, outbox, &mut framed)) {
                    Ok(done) => idle = done,
                    Err(e) => {
                        tracing::debug!("TCP interface {} write error: {}", name, e);
                        return ServeEnd::Lost(quiet(lost_by("write", &e), heard));
                    }
                }
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Absent keys keep the reference's values (TCPInterface.py:84-87), so a
    /// config without them behaves as before 1176.
    #[test]
    fn liveness_defaults_are_the_reference_values() {
        let liveness = TcpLiveness::from_keys(None, None, None, None).expect("defaults");
        assert_eq!(liveness, TcpLiveness::default());
        assert_eq!(liveness.idle, Duration::from_secs(5));
        assert_eq!(liveness.interval, Duration::from_secs(2));
        assert_eq!(liveness.probes, 12);
        assert_eq!(liveness.user_timeout, Some(Duration::from_secs(24)));
    }

    /// Every key moves its own value; zero turns the user timeout off; a
    /// value the kernel would refuse is an error naming its key.
    #[test]
    fn liveness_keys_set_and_range_check_each_value() {
        let liveness =
            TcpLiveness::from_keys(Some(600), Some(30), Some(4), Some(0)).expect("in range");
        assert_eq!(liveness.idle, Duration::from_secs(600));
        assert_eq!(liveness.interval, Duration::from_secs(30));
        assert_eq!(liveness.probes, 4);
        assert_eq!(liveness.user_timeout, None);
        for (keys, named) in [
            ((Some(0), None, None, None), "tcp_keepalive_idle_secs"),
            ((Some(32_768), None, None, None), "tcp_keepalive_idle_secs"),
            ((None, Some(0), None, None), "tcp_keepalive_interval_secs"),
            ((None, None, Some(0), None), "tcp_keepalive_probes"),
            ((None, None, Some(128), None), "tcp_keepalive_probes"),
        ] {
            let error =
                TcpLiveness::from_keys(keys.0, keys.1, keys.2, keys.3).expect_err("out of range");
            assert!(error.contains(named), "{error}");
        }
    }

    /// The values reach the socket: read back from the kernel.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn liveness_lands_on_the_socket() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let liveness = TcpLiveness {
            idle: Duration::from_secs(600),
            interval: Duration::from_secs(30),
            probes: 4,
            user_timeout: Some(Duration::from_secs(90)),
            congestion: None,
        };
        apply_liveness_options(&stream, &liveness).expect("apply");
        // One that the kernel has no more keeps the rest from nobody.
        let liveness = TcpLiveness {
            congestion: Congestion::named("nonesuch"),
            ..liveness
        };
        let other = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        assert!(apply_liveness_options(&other, &liveness).is_err());
        for stream in [stream, other] {
            has_the_values(&socket2::SockRef::from(&stream));
        }
    }

    /// Those of the test above.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    fn has_the_values(sock: &socket2::SockRef<'_>) {
        assert!(sock.keepalive().unwrap());
        assert_eq!(sock.tcp_keepalive_time().unwrap(), Duration::from_secs(600));
        assert_eq!(
            sock.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(30)
        );
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), 4);
        assert_eq!(
            sock.tcp_user_timeout().unwrap(),
            Some(Duration::from_secs(90))
        );
    }

    /// What nobody reads yet waits with whoever sends it, and not in the kernel,
    /// whose buffers would take megabytes.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn the_kernel_holds_little_that_is_not_sent() {
        use std::io::Write as _;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        // The connection takes over the size of what may be on its way.
        socket2::SockRef::from(&listener)
            .set_recv_buffer_size(16 * 1024)
            .unwrap();
        let mut stream = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let _unread = listener.accept().unwrap();
        stream.set_nonblocking(true).unwrap();
        apply_liveness_options(&stream, &TcpLiveness::default()).unwrap();
        let mut taken = 0;
        while let Ok(n) = stream.write(&[0; 16 * 1024]) {
            taken += n;
        }
        // And what was on its way, and one segment of what it makes of it.
        assert!(taken < UNSENT_MAX as usize + 256 * 1024, "{taken}");
    }

    /// A reconnecting client puts its configured liveness on the socket it
    /// dials, not the defaults: the socket is read back through the fd the
    /// outbound hook saw, which is the same socket once it connected.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn a_client_applies_its_configured_liveness() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let seen = Arc::new(std::sync::Mutex::new(None::<std::os::fd::RawFd>));
        let recorded = Arc::clone(&seen);
        let hook: crate::socket_hook::OutboundSocketHook =
            Arc::new(move |fd| *recorded.lock().unwrap() = Some(fd));
        let (_shutdown_tx, shutdown_rx) = oneshot::channel();
        let handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "liveness".to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: 16,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(100),
            max_reconnect_tries: None,
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: None,
            shutdown: Some(shutdown_rx),
            outbound_socket_hook: Some(hook),
            liveness: TcpLiveness {
                idle: Duration::from_secs(900),
                interval: Duration::from_secs(60),
                probes: 3,
                user_timeout: None,
                congestion: None,
            },
            failover: None,
        });
        let (_peer, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("dialled")
            .unwrap();
        // The options go on right after connect; wait for the interface to
        // say it is online, which it does after that.
        let deadline = Instant::now() + Duration::from_secs(5);
        while !handle.counters.is_online() {
            assert!(Instant::now() < deadline, "client never came online");
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        let fd = seen.lock().unwrap().expect("hook saw the socket");
        // SAFETY: the interface task owns this socket and holds it open
        // while `handle` and the shutdown sender live, which is to the end
        // of this test.
        let borrowed = unsafe { std::os::fd::BorrowedFd::borrow_raw(fd) };
        let sock = socket2::SockRef::from(&borrowed);
        assert_eq!(sock.tcp_keepalive_time().unwrap(), Duration::from_secs(900));
        assert_eq!(
            sock.tcp_keepalive_interval().unwrap(),
            Duration::from_secs(60)
        );
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), 3);
        assert_eq!(sock.tcp_user_timeout().unwrap(), None);
        drop(handle);
    }

    #[test]
    fn a_lost_connection_names_its_kind_and_code() {
        let reset = io::Error::from(io::ErrorKind::ConnectionReset);
        assert_eq!(lost_by("read", &reset), "read: ConnectionReset");
        let raw = io::Error::from_raw_os_error(1);
        let line = lost_by("write", &raw);
        assert!(
            line.starts_with("write: ") && line.ends_with("os error 1"),
            "{line}"
        );
    }

    /// The hook fires once, with a real fd, before the connect socket dials.
    #[cfg(unix)]
    #[tokio::test]
    async fn connect_hook_sees_the_socket_before_dial() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let seen = Arc::new(std::sync::Mutex::new(Vec::<std::os::fd::RawFd>::new()));
        let recorded = Arc::clone(&seen);
        let hook: crate::socket_hook::OutboundSocketHook =
            Arc::new(move |fd| recorded.lock().unwrap().push(fd));

        let stream = connect_hooked(addr, &Some(hook)).await.expect("connect");
        assert_eq!(stream.peer_addr().unwrap(), addr);

        let fds = seen.lock().unwrap();
        assert_eq!(fds.len(), 1, "hook invoked exactly once");
        assert!(fds[0] >= 0, "hook received a real fd");
    }

    /// Failure semantics: the hook has no error return, so an embedder whose
    /// socket policy fails (setsockopt EPERM, missing device) can only veto the
    /// dial by panicking. The panic must fail closed — abort the interface task
    /// before connect, so the peer never sees a connection and the interface
    /// detaches cleanly instead of dialing unconfined.
    #[tokio::test]
    async fn panicking_hook_fails_closed_without_dialing() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        let hook: crate::socket_hook::OutboundSocketHook = Arc::new(|_fd| {
            panic!("socket policy failed, veto the dial");
        });

        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "test_panic_hook".to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: 16,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(100),
            max_reconnect_tries: None,
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: None,
            shutdown: None,
            outbound_socket_hook: Some(hook),
            liveness: TcpLiveness::default(),
            failover: None,
        });

        let closed = tokio::time::timeout(Duration::from_secs(2), handle.incoming.recv()).await;
        assert!(
            matches!(closed, Ok(None)),
            "interface must detach cleanly after the hook panic"
        );
        let accepted = tokio::time::timeout(Duration::from_millis(200), listener.accept()).await;
        assert!(accepted.is_err(), "a vetoed dial must never reach the peer");
    }

    #[test]
    fn test_backoff_delay_schedule() {
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(60);
        // Attempts 1..=3 heal at base rate.
        assert_eq!(backoff_delay(1, base, max), base);
        assert_eq!(backoff_delay(2, base, max), base);
        assert_eq!(backoff_delay(3, base, max), base);
        // Then doubling.
        assert_eq!(backoff_delay(4, base, max), Duration::from_secs(10));
        assert_eq!(backoff_delay(5, base, max), Duration::from_secs(20));
        assert_eq!(backoff_delay(6, base, max), Duration::from_secs(40));
        // Clamped at max, never exceeding it.
        assert_eq!(backoff_delay(7, base, max), max); // 80s -> 60s
        assert_eq!(backoff_delay(8, base, max), max); // 160s -> 60s
    }

    /// The fork's default cap (see [`DEFAULT_RECONNECT_MAX_INTERVAL`]): the
    /// schedule from the 5 s config default reaches 20 s at attempt 5 and
    /// stays there.
    #[test]
    fn the_default_backoff_cap_is_20_s() {
        let base = Duration::from_secs(5);
        let max = DEFAULT_RECONNECT_MAX_INTERVAL;
        assert_eq!(max, Duration::from_secs(20));
        assert_eq!(backoff_delay(4, base, max), Duration::from_secs(10));
        assert_eq!(backoff_delay(5, base, max), max);
        assert_eq!(backoff_delay(50, base, max), max);
    }

    /// +ciris (CIRISEdge#1214). Would catch: a node that takes five seconds to
    /// come back to a server that was gone for one; one that hammers a server
    /// which drops it at once; and quick dials that never end.
    #[test]
    fn the_first_dials_after_a_standing_connection_are_quick() {
        let (base, max) = (Duration::from_secs(5), DEFAULT_RECONNECT_MAX_INTERVAL);
        let long = Some(Duration::from_secs(60));
        let d = |attempt, stood| reconnect_delay("tcp_client_1", attempt, stood, base, max);
        for (i, quick) in QUICK_DELAYS.iter().enumerate() {
            let got = d(i as u64 + 1, long);
            assert!(
                got >= *quick / 2 && got < *quick * 3 / 2,
                "attempt {}: {got:?}",
                i + 1
            );
        }
        // Then the schedule as it was, from its start.
        for (attempt, was) in [(4, 5), (5, 5), (6, 5), (7, 10), (8, 20), (50, 20)] {
            let was = Duration::from_secs(was);
            let got = d(attempt, long);
            assert!(
                got >= was * 4 / 5 && got <= was * 6 / 5,
                "{attempt}: {got:?}"
            );
        }
        // A connection that did not stand, and a server never reached.
        for stood in [None, Some(Duration::from_secs(2))] {
            assert!(d(1, stood) >= Duration::from_secs(4), "{stood:?}");
        }
        // A host that asked for a shorter interval keeps it.
        let short = Duration::from_millis(100);
        assert!(reconnect_delay("x", 1, long, short, max) < Duration::from_millis(150));
    }

    /// Would catch: every client of a server coming back in the same instant,
    /// because all of them call the interface the same.
    #[test]
    fn two_nodes_with_one_interface_name_do_not_dial_together() {
        let delay = Duration::from_secs(5);
        let mut at: Vec<u128> = (0..200u64)
            .map(|seed| seeded_jitter(seed, "tcp_client_1", 1, delay).as_millis())
            .collect();
        at.sort_unstable();
        assert!(at[0] < 4_200 && at[199] > 5_800, "over the whole range");
        let most = (0..200)
            .map(|i| at.iter().filter(|x| x.abs_diff(at[i]) < 50).count())
            .max()
            .unwrap();
        assert!(most < 25, "{most} of 200 within 50 ms");
        let quick = |seed| spread(seed, "tcp_client_1", 1, QUICK_DELAYS[0]);
        assert_ne!(quick(1), quick(2));
    }

    #[test]
    fn test_backoff_delay_bounds_and_monotonic() {
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(60);
        let mut prev = Duration::ZERO;
        for attempt in 1..=200u64 {
            let d = backoff_delay(attempt, base, max);
            assert!(d <= max, "attempt {attempt}: {d:?} exceeds max {max:?}");
            assert!(
                d >= prev,
                "attempt {attempt}: {d:?} < prev {prev:?} (not monotonic)"
            );
            prev = d;
        }
        // A large attempt count saturates rather than overflowing.
        assert_eq!(backoff_delay(u64::MAX, base, max), max);
    }

    #[test]
    fn test_backoff_delay_base_above_max_clamps() {
        let base = Duration::from_secs(90);
        let max = Duration::from_secs(60);
        // Even the base-rate attempts never exceed the cap.
        assert_eq!(backoff_delay(1, base, max), max);
        assert_eq!(backoff_delay(4, base, max), max);
    }

    #[test]
    fn test_backoff_jitter_within_twenty_percent() {
        let delay = Duration::from_secs(40);
        let lo = Duration::from_secs(32); // 0.8x
        let hi = Duration::from_secs(48); // 1.2x
        for attempt in 1..=64u64 {
            let j = backoff_jitter("tcp_client_0", attempt, delay);
            assert!(
                j >= lo && j <= hi,
                "attempt {attempt}: {j:?} outside +/-20% of {delay:?}"
            );
        }
    }

    #[test]
    fn test_backoff_jitter_deterministic() {
        let delay = Duration::from_secs(40);
        for attempt in 1..=16u64 {
            let a = backoff_jitter("autoconnect/peer_A", attempt, delay);
            let b = backoff_jitter("autoconnect/peer_A", attempt, delay);
            assert_eq!(
                a, b,
                "jitter must be deterministic for the same (name, attempt)"
            );
        }
    }

    #[test]
    fn test_backoff_jitter_differs_across_names() {
        // Anti-lockstep: different interface names draw different offsets, so a
        // fleet retrying the same dead peer does not knock in unison.
        let delay = Duration::from_secs(40);
        let mut differed = false;
        for attempt in 1..=16u64 {
            let a = backoff_jitter("tcp_client_0", attempt, delay);
            let b = backoff_jitter("tcp_client_1", attempt, delay);
            if a != b {
                differed = true;
                break;
            }
        }
        assert!(
            differed,
            "distinct names must produce distinct jitter for at least one attempt"
        );
    }

    #[test]
    fn test_should_log_failure_throttle() {
        // Always log the first three (base-rate) attempts.
        assert!(should_log_failure(1));
        assert!(should_log_failure(2));
        assert!(should_log_failure(3));
        // Log exactly on the doubling boundaries, silent in between.
        assert!(should_log_failure(4));
        assert!(!should_log_failure(5));
        assert!(!should_log_failure(6));
        assert!(!should_log_failure(7));
        assert!(should_log_failure(8));
        for a in 9..=15u64 {
            assert!(!should_log_failure(a), "attempt {a} should be silent");
        }
        assert!(should_log_failure(16));
        // Once capped, logging spacing keeps widening: at most one line per
        // capped interval. Count the logging attempts in a wide window.
        let logged = (17..=1024u64).filter(|&a| should_log_failure(a)).count();
        // Only 32, 64, 128, 256, 512, 1024 -> 6 lines across ~1000 attempts.
        assert_eq!(logged, 6);
    }

    #[test]
    fn test_connect_log_line_single_variant() {
        let addr: SocketAddr = "127.0.0.1:9050".parse().unwrap();
        // Clean first connect: just the endpoint.
        let clean = connect_log_line("tcp_client_0", addr, 0, None);
        assert_eq!(clean, "tcp_client_0: connected to 127.0.0.1:9050");
        // A connect that succeeded on attempt N (after N-1... here N failures)
        // reports recovery with the count and elapsed outage as ONE line.
        let recovered = connect_log_line("tcp_client_0", addr, 3, Some(Duration::from_secs(12)));
        assert!(recovered.contains("reconnected to 127.0.0.1:9050"));
        assert!(recovered.contains("after 3 attempt(s)"));
        assert!(recovered.contains("12.0s"));
        // Exactly one line either way — no embedded newline.
        assert!(!clean.contains('\n'));
        assert!(!recovered.contains('\n'));
    }

    #[test]
    fn test_backoff_resets_after_success() {
        // The reset is enforced in the task by `attempt = 0` on a successful
        // connect. Model it here: after a success the counter is 0, so the next
        // failure is attempt 1 and waits the base delay again.
        let base = Duration::from_secs(5);
        let max = Duration::from_secs(60);
        // Deep into backoff...
        assert_eq!(backoff_delay(7, base, max), max);
        // ...success resets the counter, so the next failure is attempt 1.
        let after_reset = 1u64;
        assert_eq!(backoff_delay(after_reset, base, max), base);
    }

    #[test]
    fn test_tcp_interface_connect_refused() {
        // Connecting to a port with nothing listening should fail
        let result = spawn_tcp_interface(
            InterfaceId(0),
            "test".to_string(),
            "127.0.0.1:19999",
            Duration::from_millis(500),
            16,
            None,
        );
        assert!(result.is_err());
    }

    #[tokio::test]
    async fn test_spawn_tcp_interface() {
        // Start a listener, connect via spawn_tcp_interface
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();

        let handle = spawn_tcp_interface(
            InterfaceId(0),
            "test_tcp".to_string(),
            addr,
            Duration::from_secs(2),
            16,
            None,
        )
        .unwrap();

        assert_eq!(handle.info.name, "test_tcp");
        assert_eq!(handle.info.id, InterfaceId(0));

        // Accept the connection on the listener side
        let (_server_stream, _peer) = listener.accept().unwrap();

        // The handle is valid and channels are open
        assert!(!handle.outgoing.is_closed());
    }

    #[test]
    fn test_maybe_corrupt_zero_means_no_corruption() {
        let mut buf = vec![0xAA; 100];
        let original = buf.clone();
        let mut rng = Xorshift64::from_entropy();
        let count = maybe_corrupt(&mut buf, 0, &mut rng);
        assert_eq!(count, 0);
        assert_eq!(buf, original);
    }

    #[test]
    fn test_maybe_corrupt_every_one_corrupts_all() {
        let mut buf = vec![0xAA; 500];
        let original = buf.clone();
        let mut rng = Xorshift64::from_entropy();
        let count = maybe_corrupt(&mut buf, 1, &mut rng);
        assert_eq!(count, 500);
        // XOR with non-zero guarantees every byte changed
        for (i, &b) in buf.iter().enumerate() {
            assert_ne!(b, original[i], "byte {i} should have changed");
        }
    }

    #[test]
    fn test_maybe_corrupt_rare_practically_none() {
        let mut buf = vec![0xAA; 500];
        let original = buf.clone();
        let mut rng = Xorshift64::from_entropy();
        let count = maybe_corrupt(&mut buf, 1_000_000, &mut rng);
        // With 500 bytes and 1/1M probability, expect ~0 corruptions
        assert!(count <= 2, "expected near-zero corruption, got {count}");
        // Most bytes should be unchanged
        let unchanged = buf
            .iter()
            .zip(original.iter())
            .filter(|(a, b)| a == b)
            .count();
        assert!(unchanged >= 498);
    }

    #[test]
    fn test_maybe_corrupt_empty_buffer() {
        let mut buf: Vec<u8> = Vec::new();
        let mut rng = Xorshift64::from_entropy();
        let count = maybe_corrupt(&mut buf, 1, &mut rng);
        assert_eq!(count, 0);
    }

    /// Order 1678: no line the TCP server writes on its connect, refusal and
    /// disconnect paths carries the client's address or port; each names the
    /// client by its daily tag, and the live inventory keeps the tag beside
    /// the address.
    #[tokio::test]
    async fn test_tcp_server_logs_name_a_client_by_tag_not_address() {
        use crate::test_support::log_capture::{capture_logs, captured};
        use tokio::io::AsyncReadExt;

        let (logs, guard) = capture_logs();
        let next_id = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);
        // The wildcard bind, so the listener's own startup line names no
        // address either and every address in the capture is the client's.
        let std_listener = std::net::TcpListener::bind("0.0.0.0:0").unwrap();
        let port = std_listener.local_addr().unwrap().port();
        let inventory = crate::interfaces::inventory::InterfaceInventory::shared();
        spawn_tcp_server(TcpServerConfig {
            transit: true,
            bind_addr: std_listener.local_addr().unwrap(),
            prebound: Some(std_listener),
            section: "Tag Server".to_string(),
            next_id,
            new_interface_tx: tx,
            buffer_size: 16,
            corrupt_every: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            ingress_control: false,
            listener_id: 99,
            inventory: Arc::clone(&inventory),
            announce_rate: (None, None, None),
            admission: AdmissionConfig {
                max_connections_per_source: 1,
                ..AdmissionConfig::default()
            },
            liveness: TcpLiveness::default(),
        })
        .unwrap();

        let client = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let client_port = client.local_addr().unwrap().port();
        let mut handle = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for handle")
            .expect("channel closed");

        // A second connection from the same source meets the cap of one and
        // is closed right after accept: the refusal line.
        let mut refused = tokio::net::TcpStream::connect(("127.0.0.1", port))
            .await
            .unwrap();
        let mut byte = [0u8; 1];
        let n = tokio::time::timeout(Duration::from_secs(2), refused.read(&mut byte))
            .await
            .expect("the refused connection is closed");
        assert!(matches!(n, Ok(0) | Err(_)), "refused, not served: {n:?}");

        // The client leaves: the disconnect path runs until the interface's
        // channel closes.
        drop(client);
        tokio::time::timeout(Duration::from_secs(2), async {
            while handle.incoming.recv().await.is_some() {}
        })
        .await
        .expect("the server side sees the disconnect");

        let tag = crate::peer_tag::tag("127.0.0.1".parse().unwrap()).to_string();
        let live = inventory
            .lock_recover()
            .src_tag(handle.info.id.0)
            .map(str::to_owned);
        drop(guard);
        let text = captured(&logs);

        assert_eq!(handle.info.name, format!("tcp_server/{tag}"));
        assert_eq!(
            live.as_deref(),
            Some(tag.as_str()),
            "the live row keeps the tag"
        );
        assert!(
            !text.contains("127.0.0.1"),
            "an address in the log:\n{text}"
        );
        assert!(
            !text.contains(&client_port.to_string()),
            "the client's port in the log:\n{text}"
        );
        assert!(
            text.contains(&format!("Accepted connection: tcp_server/{tag} ")),
            "the accept line names the tag:\n{text}"
        );
        assert!(text.contains(&format!("src={tag}")), "{text}");
        let capped = text
            .lines()
            .find(|l| l.contains("TCP_SOURCE_CAPPED"))
            .unwrap_or_else(|| panic!("no TCP_SOURCE_CAPPED line:\n{text}"));
        assert!(capped.contains(&format!("source={tag}")), "{capped}");
    }

    #[tokio::test]
    async fn test_tcp_server_accepts_connection() {
        let next_id = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);

        // Bind on ephemeral port and hand the listener over bound: the port
        // never exists unheld (and this also exercises the prebound path).
        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let std_listener = std::net::TcpListener::bind(addr).unwrap();
        let bound_addr = std_listener.local_addr().unwrap();

        spawn_tcp_server(TcpServerConfig {
            transit: true,
            bind_addr: bound_addr,
            prebound: Some(std_listener),
            section: "Test Server".to_string(),
            next_id: next_id.clone(),
            new_interface_tx: tx,
            buffer_size: 16,
            corrupt_every: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            ingress_control: false,
            listener_id: 99,
            inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
            announce_rate: (None, None, None),
            admission: AdmissionConfig::default(),
            liveness: TcpLiveness::default(),
        })
        .unwrap();

        // Connect a raw TCP client
        let _client = tokio::net::TcpStream::connect(bound_addr).await.unwrap();

        // Verify an InterfaceHandle arrives on the channel
        let handle = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for handle")
            .expect("channel closed");

        assert!(handle.info.name.starts_with("tcp_server/"));
        assert_eq!(handle.info.id, InterfaceId(0));
        assert!(!handle.outgoing.is_closed());
    }

    #[tokio::test]
    async fn test_tcp_server_spawned_child_inherits_mode() {
        // Codeberg #104: an accepted (spawned-per-connection) interface inherits
        // the listener's propagation mode, mirroring Python
        // `spawned_interface.mode = self.mode` (TCPInterface.py:625).
        use leviculum_core::traits::{Interface, InterfaceMode};

        let next_id = Arc::new(AtomicUsize::new(0));
        let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);

        let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
        let std_listener = std::net::TcpListener::bind(addr).unwrap();
        let bound_addr = std_listener.local_addr().unwrap();

        spawn_tcp_server(TcpServerConfig {
            transit: true,
            bind_addr: bound_addr,
            prebound: Some(std_listener),
            section: "Test Server".to_string(),
            next_id: next_id.clone(),
            new_interface_tx: tx,
            buffer_size: 16,
            corrupt_every: None,
            ifac: None,
            mode: InterfaceMode::AccessPoint,
            ingress_control: false,
            listener_id: 99,
            inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
            announce_rate: (None, None, None),
            admission: AdmissionConfig::default(),
            liveness: TcpLiveness::default(),
        })
        .unwrap();

        let _client = tokio::net::TcpStream::connect(bound_addr).await.unwrap();

        let handle = tokio::time::timeout(Duration::from_secs(2), rx.recv())
            .await
            .expect("timeout waiting for handle")
            .expect("channel closed");

        assert_eq!(
            handle.info.mode,
            InterfaceMode::AccessPoint,
            "spawned child must carry the listener's configured mode in its info"
        );
        assert_eq!(
            Interface::mode(&handle),
            InterfaceMode::AccessPoint,
            "the Interface::mode() trait accessor must report the inherited mode"
        );
    }

    /// Codeberg #189: an accepted connection carries the listener's
    /// `ingress_control` on its handle, mirroring Python
    /// `spawned_interface.ingress_control = self.ingress_control`
    /// (TCPInterface.py:582). Both directions are asserted: before #189 the
    /// driver forced every spawned interface off, so a listener configured ON
    /// could never limit an ingress burst.
    #[tokio::test]
    async fn test_tcp_server_spawned_child_inherits_ingress_control() {
        for listener_ingress in [true, false] {
            let next_id = Arc::new(AtomicUsize::new(0));
            let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);

            let addr: SocketAddr = "127.0.0.1:0".parse().unwrap();
            let std_listener = std::net::TcpListener::bind(addr).unwrap();
            let bound_addr = std_listener.local_addr().unwrap();

            spawn_tcp_server(TcpServerConfig {
                transit: true,
                bind_addr: bound_addr,
                prebound: Some(std_listener),
                section: "Test Server".to_string(),
                next_id: next_id.clone(),
                new_interface_tx: tx,
                buffer_size: 16,
                corrupt_every: None,
                ifac: None,
                mode: leviculum_core::traits::InterfaceMode::default(),
                ingress_control: listener_ingress,
                listener_id: 99,
                inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
                announce_rate: (None, None, None),
                admission: AdmissionConfig::default(),
                liveness: TcpLiveness::default(),
            })
            .unwrap();

            let _client = tokio::net::TcpStream::connect(bound_addr).await.unwrap();

            let handle = tokio::time::timeout(Duration::from_secs(2), rx.recv())
                .await
                .expect("timeout waiting for handle")
                .expect("channel closed");

            assert_eq!(
                handle.info.ingress_control,
                Some(listener_ingress),
                "spawned child must carry the listener's ingress_control \
                 (listener had {listener_ingress})"
            );
        }
    }

    #[tokio::test]
    async fn test_tcp_client_reconnects_after_disconnect() {
        use leviculum_core::framing::hdlc;

        // 1. Start TCP listener on ephemeral port
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // 2. Spawn reconnecting client with short interval
        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "test_reconnect".to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: 32,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(200),
            max_reconnect_tries: Some(10),
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: None,
            shutdown: None,
            outbound_socket_hook: None,
            liveness: TcpLiveness::default(),
            failover: None,
        });

        // 3. Accept first connection, send an HDLC-framed packet
        let (mut conn, _peer) = tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("timeout accepting first connection")
            .unwrap();

        let payload = b"hello-first, as long as a packet";
        let mut frame_buf = Vec::new();
        hdlc::frame(payload, &mut frame_buf);
        tokio::io::AsyncWriteExt::write_all(&mut conn, &frame_buf)
            .await
            .unwrap();

        // Verify packet arrives on incoming channel
        let pkt = tokio::time::timeout(Duration::from_secs(2), handle.incoming.recv())
            .await
            .expect("timeout waiting for first packet")
            .expect("channel closed");
        assert_eq!(pkt.data, payload);

        // 4. Drop the connection (simulate disconnect)
        drop(conn);

        // 5. Accept the reconnection
        let (mut conn2, _peer2) = tokio::time::timeout(Duration::from_secs(3), listener.accept())
            .await
            .expect("timeout accepting reconnection")
            .unwrap();

        // 6. Send another framed packet on the new connection
        let payload2 = b"hello-second, as long as a packet";
        let mut frame_buf2 = Vec::new();
        hdlc::frame(payload2, &mut frame_buf2);
        tokio::io::AsyncWriteExt::write_all(&mut conn2, &frame_buf2)
            .await
            .unwrap();

        // Verify second packet arrives
        let pkt2 = tokio::time::timeout(Duration::from_secs(2), handle.incoming.recv())
            .await
            .expect("timeout waiting for second packet")
            .expect("channel closed");
        assert_eq!(pkt2.data, payload2);

        // 7. Outgoing channel should still be open
        assert!(!handle.outgoing.is_closed());
    }

    #[tokio::test]
    async fn test_tcp_client_gives_up_after_max_retries() {
        // Use a port that nothing is listening on (bind and immediately drop)
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        drop(listener); // nobody listening

        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "test_giveup".to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: 16,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(100),
            max_reconnect_tries: Some(2),
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            // Short, explicit bound so give-up is deterministic regardless of
            // how long the OS takes to refuse a dead loopback port (instant on
            // Linux, ~1s+ SYN-retransmit on Windows). 2 tries × (≤300ms connect
            // + 100ms interval) stays well under the 3s test budget everywhere.
            connect_timeout: Duration::from_millis(300),
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: None,
            shutdown: None,
            outbound_socket_hook: None,
            liveness: TcpLiveness::default(),
            failover: None,
        });

        // Wait for the reconnect task to give up (2 attempts * 100ms + overhead)
        let result = tokio::time::timeout(Duration::from_secs(3), handle.incoming.recv()).await;

        // The incoming channel should close (recv returns None) because
        // the reconnect task dropped incoming_tx after max retries
        match result {
            Ok(None) => {} // expected: channel closed
            Ok(Some(_)) => panic!("should not receive a packet"),
            Err(_) => panic!("timeout — reconnect task did not give up in time"),
        }
    }

    #[tokio::test]
    async fn test_tcp_client_connects_through_socks5_proxy() {
        use leviculum_core::framing::hdlc;
        use tokio::io::{AsyncReadExt, AsyncWriteExt};

        // A minimal no-auth SOCKS5 proxy: it validates the handshake bytes, then
        // becomes the peer and frames one packet on the same stream.
        let proxy = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let proxy_addr = proxy.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut conn, _) = proxy.accept().await.unwrap();
            let mut greeting = [0u8; 3];
            conn.read_exact(&mut greeting).await.unwrap();
            assert_eq!(greeting, [0x05, 0x01, 0x00]);
            conn.write_all(&[0x05, 0x00]).await.unwrap();

            let mut head = [0u8; 5];
            conn.read_exact(&mut head).await.unwrap();
            assert_eq!(&head[..4], &[0x05, 0x01, 0x00, 0x03]); // CONNECT, domain
            let host_len = head[4] as usize;
            let mut rest = vec![0u8; host_len + 2];
            conn.read_exact(&mut rest).await.unwrap();
            assert_eq!(&rest[..host_len], b"peer.example");
            assert_eq!(&rest[host_len..], &4242u16.to_be_bytes());
            // Success, bound 0.0.0.0:0 (ATYP=IPv4).
            conn.write_all(&[0x05, 0x00, 0x00, 0x01, 0, 0, 0, 0, 0, 0])
                .await
                .unwrap();
            let mut framed = Vec::new();
            hdlc::frame(b"through-socks, as long as a packet", &mut framed);
            conn.write_all(&framed).await.unwrap();
            tokio::time::sleep(Duration::from_millis(200)).await;
        });

        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "test_socks".to_string(),
            target: proxy_addr.into(),
            resolver: None,
            buffer_size: 32,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(200),
            max_reconnect_tries: Some(1),
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: Some(("peer.example".to_string(), 4242)),
            shutdown: None,
            outbound_socket_hook: None,
            liveness: TcpLiveness::default(),
            failover: None,
        });

        let pkt = tokio::time::timeout(Duration::from_secs(2), handle.incoming.recv())
            .await
            .expect("timeout waiting for packet through proxy")
            .expect("channel closed");
        assert_eq!(pkt.data, b"through-socks, as long as a packet");
        // +ciris leviculum#79: the proxy's address is not the peer's.
        assert_eq!(handle.counters.remote.get(), None);
        server.await.unwrap();
    }

    /// A connected loopback socket with the liveness options applied, plus
    /// its peer (kept open for the duration of a witness).
    #[cfg(any(
        target_os = "linux",
        target_os = "android",
        target_vendor = "apple",
        windows
    ))]
    fn liveness_socket() -> (std::net::TcpStream, std::net::TcpStream) {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let client = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (peer, _) = listener.accept().unwrap();
        apply_liveness_options(&client, &TcpLiveness::default())
            .expect("the liveness options apply");
        (client, peer)
    }

    /// leviculum#85: on Apple targets a TCP socket carries the same liveness
    /// numbers as on Linux. Idle 5 s, interval 2 s and 12 probes go through
    /// `TCP_KEEPALIVE`/`TCP_KEEPINTVL`/`TCP_KEEPCNT`; the 24 s drop goes through
    /// `TCP_RXT_CONNDROPTIME`. Without them, a dead socket after a network
    /// switch lingers for minutes.
    #[cfg(target_vendor = "apple")]
    #[test]
    fn apple_sockets_carry_the_linux_liveness_numbers_85() {
        let (client, _peer) = liveness_socket();
        let sock = socket2::SockRef::from(&client);
        assert!(sock.keepalive().unwrap(), "SO_KEEPALIVE");
        let want = TcpLiveness::default();
        assert_eq!(sock.tcp_keepalive_time().unwrap(), want.idle);
        assert_eq!(sock.tcp_keepalive_interval().unwrap(), want.interval);
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), want.probes);
        assert_eq!(Some(rxt_conndroptime(&sock).unwrap()), want.user_timeout);
    }

    /// The Linux/Android half of the same table (Codeberg #63), pinned beside
    /// the Apple one so the two cannot drift apart unnoticed.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[test]
    fn linux_sockets_carry_the_liveness_numbers_63() {
        let (client, _peer) = liveness_socket();
        let sock = socket2::SockRef::from(&client);
        assert!(sock.keepalive().unwrap(), "SO_KEEPALIVE");
        let want = TcpLiveness::default();
        assert_eq!(sock.tcp_keepalive_time().unwrap(), want.idle);
        assert_eq!(sock.tcp_keepalive_interval().unwrap(), want.interval);
        assert_eq!(sock.tcp_keepalive_retries().unwrap(), want.probes);
        assert_eq!(sock.tcp_user_timeout().unwrap(), want.user_timeout);
    }

    /// The Windows part of the same table. The idle time and the probe interval
    /// go in one call there, so this witnesses that the system takes them.
    /// socket2 has no way to read either back on Windows.
    #[cfg(windows)]
    #[test]
    fn windows_sockets_take_the_liveness_options() {
        let (client, _peer) = liveness_socket();
        let sock = socket2::SockRef::from(&client);
        assert!(sock.keepalive().unwrap(), "SO_KEEPALIVE");
    }

    /// A reconnecting TCP client for the leviculum#84 tests: a long base
    /// interval, so any reconnect inside the test budget can only be the
    /// kick's doing.
    fn kickable_client(
        name: &str,
        addr: SocketAddr,
        reconnect_notify: Option<mpsc::Sender<InterfaceId>>,
    ) -> InterfaceHandle {
        spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(84),
            name: name.to_string(),
            target: TcpTarget::new(addr.ip().to_string(), addr.port()),
            resolver: None,
            buffer_size: 16,
            corrupt_every: None,
            reconnect_interval: Duration::from_secs(30),
            max_reconnect_tries: None,
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: Duration::from_secs(2),
            reconnect_notify,
            tunnel_notify: None,
            socks_target: None,
            shutdown: None,
            outbound_socket_hook: None,
            liveness: TcpLiveness::default(),
            failover: None,
        })
    }

    /// leviculum#84: a kick drops the live socket (the peer reads EOF), dials
    /// again at once, and the reconnect fires the interface-up notification
    /// that makes the driver re-announce.
    #[tokio::test]
    async fn a_kick_drops_the_socket_and_redials_at_once_84() {
        use tokio::io::AsyncReadExt;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (notify_tx, mut notify_rx) = mpsc::channel(4);
        let handle = kickable_client("kick_live", addr, Some(notify_tx));

        let (mut first, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("first connect")
            .unwrap();
        assert!(
            handle.counters.kick_reconnect(),
            "a reconnecting TCP client accepts the kick"
        );

        let mut buf = [0u8; 8];
        let n = tokio::time::timeout(Duration::from_secs(2), first.read(&mut buf))
            .await
            .expect("the kicked socket is closed promptly")
            .unwrap_or(0);
        assert_eq!(n, 0, "the old socket was dropped (EOF at the peer)");
        tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("the redial is immediate, not after the 30 s interval")
            .unwrap();
        assert_eq!(
            tokio::time::timeout(Duration::from_secs(2), notify_rx.recv())
                .await
                .expect("the reconnect fires the interface-up notification"),
            Some(InterfaceId(84))
        );
    }

    /// leviculum#84: a kick during the reconnect backoff ends it. The peer
    /// closes the first connection, so the client sleeps its 30 s base
    /// interval; the kick must bring the redial inside 2 s.
    #[tokio::test]
    async fn a_kick_skips_the_reconnect_backoff_84() {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let handle = kickable_client("kick_backoff", addr, None);

        let (first, _) = tokio::time::timeout(Duration::from_secs(5), listener.accept())
            .await
            .expect("first connect")
            .unwrap();
        drop(first);
        // Let the client see the EOF and enter its backoff sleep.
        tokio::time::sleep(Duration::from_millis(500)).await;
        assert!(handle.counters.kick_reconnect());
        tokio::time::timeout(Duration::from_secs(2), listener.accept())
            .await
            .expect("the kick skipped the 30 s backoff")
            .unwrap();
    }

    /// leviculum#84: only a reconnecting TCP client honours the kick. A
    /// server-accepted connection is the peer's to re-dial, and an interface
    /// with no reconnect loop refuses rather than ignoring it.
    #[tokio::test]
    async fn a_kick_is_refused_where_nothing_reconnects_84() {
        assert!(
            !InterfaceCounters::new().kick_reconnect(),
            "no task declared it reconnects"
        );
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let _client = tokio::net::TcpStream::connect(addr).await.unwrap();
        let (accepted, _) = listener.accept().await.unwrap();
        let child = spawn_tcp_interface_from_stream(
            InterfaceId(85),
            "accepted".to_string(),
            accepted,
            16,
            None,
            None,
            TCP_HW_MTU,
        );
        assert!(
            !child.counters.kick_reconnect(),
            "a server-accepted connection does not take the kick"
        );
    }

    /// leviculum#81: an interface reports the MTU it was given and takes frames
    /// by it, a connection it accepted as much as one it made: a packet of the
    /// MTU under the longest access code, and not a byte more.
    #[tokio::test]
    async fn the_mtu_given_is_the_mtu_reported_and_taken_81() {
        let localhost: SocketAddr = "127.0.0.1:0".parse().unwrap();
        for hw_mtu in [500, TCP_HW_MTU, MAX_TCP_HW_MTU] {
            let listener = std::net::TcpListener::bind(localhost).unwrap();
            let addr = listener.local_addr().unwrap();
            let inventory = crate::interfaces::inventory::InterfaceInventory::shared();
            let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);
            let config = TcpServerConfig {
                transit: true,
                bind_addr: addr,
                prebound: Some(listener),
                section: "Server".to_string(),
                next_id: Arc::new(AtomicUsize::new(0)),
                new_interface_tx: tx,
                buffer_size: 4,
                corrupt_every: None,
                ifac: None,
                mode: leviculum_core::traits::InterfaceMode::default(),
                ingress_control: false,
                listener_id: 99,
                inventory: Arc::clone(&inventory),
                announce_rate: (None, None, None),
                admission: AdmissionConfig::default(),
                liveness: TcpLiveness::default(),
            };
            spawn_tcp_server_with_mtu(config, hw_mtu, &Guard::quiet()).unwrap();
            let row = inventory
                .lock_recover()
                .listeners()
                .next()
                .map(|l| l.1.hw_mtu);
            assert_eq!(row, Some(hw_mtu as i64));
            let to_accepted = tokio::net::TcpStream::connect(addr).await.unwrap();
            let accepted = rx.recv().await.expect("the server takes the connection");

            let listener = tokio::net::TcpListener::bind(localhost).await.unwrap();
            let addr = listener.local_addr().unwrap();
            let config = TcpClientConfig {
                id: InterfaceId(2),
                name: "dialled".to_string(),
                target: TcpTarget::new(addr.ip().to_string(), addr.port()),
                resolver: None,
                buffer_size: 4,
                corrupt_every: None,
                reconnect_interval: Duration::from_secs(30),
                max_reconnect_tries: None,
                reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
                connect_timeout: Duration::from_secs(2),
                reconnect_notify: None,
                tunnel_notify: None,
                socks_target: None,
                shutdown: None,
                outbound_socket_hook: None,
                liveness: TcpLiveness::default(),
                failover: None,
            };
            let dialled = spawn_tcp_client_with_mtu(config, hw_mtu);
            let (to_dialled, _) = listener.accept().await.unwrap();

            let longest = hw_mtu as usize + 64;
            for (mut peer, mut iface) in [(to_accepted, accepted), (to_dialled, dialled)] {
                assert_eq!(iface.info.hw_mtu, Some(hw_mtu));
                let mut frames = Vec::new();
                for len in [longest, longest + 1, 20] {
                    let mut framed = Vec::new();
                    append_frame(&vec![0x02; len], &mut framed);
                    frames.extend(framed);
                }
                // On a task of its own: they are more than the socket buffers.
                tokio::spawn(async move {
                    peer.write_all(&frames).await.unwrap();
                    std::future::pending::<()>().await;
                });
                for len in [longest, 20] {
                    let got = tokio::time::timeout(Duration::from_secs(10), iface.incoming.recv())
                        .await
                        .expect("a frame arrives")
                        .expect("the interface is up");
                    assert_eq!(got.data.len(), len, "MTU {hw_mtu}");
                }
            }
        }
    }

    /// +ciris: a flood of frames too short for a packet costs nothing behind the
    /// read, and whoever sent nothing else has not spoken.
    #[tokio::test]
    async fn frames_too_short_for_a_packet_go_no_further() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);
        spawn_tcp_server(TcpServerConfig {
            transit: true,
            bind_addr: addr,
            prebound: Some(listener),
            section: "Server".to_string(),
            next_id: Arc::new(AtomicUsize::new(0)),
            new_interface_tx: tx,
            buffer_size: 4,
            corrupt_every: None,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            ingress_control: false,
            listener_id: 99,
            inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
            announce_rate: (None, None, None),
            admission: AdmissionConfig {
                silent_timeout: Duration::from_secs(1),
                ..Default::default()
            },
            liveness: TcpLiveness::default(),
        })
        .unwrap();
        let mut peer = tokio::net::TcpStream::connect(addr).await.unwrap();
        let mut accepted = rx.recv().await.expect("the server takes the connection");
        let mut frames = Vec::new();
        for len in (0..20_000).map(|n| 1 + n % (leviculum_core::constants::HEADER_MINSIZE - 1)) {
            append_frame(&vec![0x42; len], &mut frames);
        }
        peer.write_all(&frames).await.unwrap();
        // The end of the interface, with nothing before it.
        let first = tokio::time::timeout(Duration::from_secs(10), accepted.incoming.recv());
        let first = first
            .await
            .expect("a connection that says nothing is closed");
        assert!(first.is_none(), "{} bytes", first.unwrap().data.len());
    }

    /// +ciris (leviculum#48): a flood that is read and thrown away takes turns with
    /// whatever else runs on the thread.
    #[tokio::test]
    async fn a_flood_leaves_the_thread_to_others() {
        const TIMES: usize = 32;
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let mut stranger = std::net::TcpStream::connect(listener.local_addr().unwrap()).unwrap();
        let (accepted, _) = listener.accept().unwrap();
        accepted.set_nonblocking(true).unwrap();
        let end = spawn_tcp_interface_from_stream(
            InterfaceId(0),
            "end".into(),
            tokio::net::TcpStream::from_std(accepted).unwrap(),
            4,
            None,
            None,
            TCP_HW_MTU,
        );
        let mut flood = Vec::new();
        while flood.len() < 1 << 20 {
            append_frame(&[0x42; 18], &mut flood);
        }
        let all = (TIMES * flood.len()) as u64;
        let sends = std::thread::spawn(move || {
            for _ in 0..TIMES {
                std::io::Write::write_all(&mut stranger, &flood).unwrap();
            }
            stranger
        });
        let (mut read, mut most) = (0, 0);
        while read < all {
            tokio::task::yield_now().await;
            let now = end.counters.rx_bytes.load(Ordering::Relaxed);
            most = most.max(now - read);
            read = now;
        }
        assert!(most < 2 << 20, "{most} bytes in one go");
        sends.join().unwrap();
    }

    #[tokio::test]
    async fn test_tcp_client_detaches_on_shutdown() {
        // No give-up bound: only the detach signal can stop this loop, so a
        // closed incoming channel proves the shutdown path fired.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (shutdown_tx, shutdown_rx) = oneshot::channel();
        let mut handle = spawn_tcp_client_with_reconnect(TcpClientConfig {
            id: InterfaceId(0),
            name: "test_detach".to_string(),
            target: addr.into(),
            resolver: None,
            buffer_size: 16,
            corrupt_every: None,
            reconnect_interval: Duration::from_millis(100),
            max_reconnect_tries: None,
            reconnect_max_interval: DEFAULT_RECONNECT_MAX_INTERVAL,
            connect_timeout: DEFAULT_TCP_CONNECT_TIMEOUT,
            reconnect_notify: None,
            tunnel_notify: None,
            socks_target: None,
            shutdown: Some(shutdown_rx),
            outbound_socket_hook: None,
            liveness: TcpLiveness::default(),
            failover: None,
        });
        let _ = tokio::time::timeout(Duration::from_millis(500), listener.accept()).await;
        drop(shutdown_tx); // resolves the receiver -> loop stops -> incoming closes
        let closed = tokio::time::timeout(Duration::from_secs(2), handle.incoming.recv()).await;
        assert!(matches!(closed, Ok(None)), "incoming closes after detach");
    }

    /// Codeberg #389 mvr: once the peer can observe bytes of a frame, the
    /// interface's tx counter already covers that frame. A snapshot whose
    /// only synchronization is peer-side state (the ffi test waits on B's
    /// path table) otherwise reads 0 for traffic that provably moved.
    ///
    /// Tiny socket buffers force `write_all` to park mid-frame, holding the
    /// task exactly in the window between making bytes observable and the
    /// counter update; the peer then reads proof-of-observability bytes and
    /// the counter is inspected inside that window — deterministically, no
    /// load or timing needed.
    #[tokio::test(flavor = "multi_thread", worker_threads = 2)]
    async fn tx_counter_covers_bytes_the_peer_can_already_observe() {
        use std::io::Read as _;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();

        // Peer with a minimal receive window, set before connect so the
        // window is honored from the handshake on.
        let peer =
            socket2::Socket::new(socket2::Domain::IPV4, socket2::Type::STREAM, None).unwrap();
        peer.set_recv_buffer_size(4096).unwrap();
        peer.connect(&addr.into()).unwrap();
        let mut peer: std::net::TcpStream = peer.into();

        let (iface_stream, _) = listener.accept().await.unwrap();
        socket2::SockRef::from(&iface_stream)
            .set_send_buffer_size(4096)
            .unwrap();

        let (incoming_tx, _incoming_rx) = mpsc::channel(4);
        let (outgoing_tx, outgoing_rx) = mpsc::channel(4);
        let counters = Arc::new(InterfaceCounters::new());
        let task_counters = Arc::clone(&counters);
        tokio::spawn(async move {
            tcp_interface_task(
                "mvr_389".to_string(),
                iface_stream,
                incoming_tx,
                &mut Outbox::new(outgoing_rx),
                None,
                task_counters,
                false,
                None,
                TCP_HW_MTU,
            )
            .await
        });

        // One frame far larger than both socket buffers combined: the write
        // cannot complete until the peer drains, so the task stays parked in
        // write_all while the frame's head is already at the peer.
        let payload = vec![0x42u8; 1 << 20];
        outgoing_tx
            .send(OutgoingPacket {
                ph: None,
                data: payload.into(),
                high_priority: false,
                peer: None,
            })
            .await
            .unwrap();

        // Blocking read on a dedicated worker thread: returns as soon as the
        // peer has observable bytes of the frame.
        let mut head = [0u8; 1024];
        let n = peer.read(&mut head).unwrap();
        assert!(n > 0, "peer must observe bytes of the frame");

        let tx = counters.tx_bytes.load(Ordering::Relaxed);
        assert!(
            tx > 0,
            "peer observed {n} bytes but the tx counter reads {tx}"
        );
    }

    /// Two ends that both send hard: each fills the other's kernel buffers
    /// while its own reads wait. Every frame of both directions arrives, in
    /// order, and takes the time a transfer takes.
    async fn both_ends_send(buffer: usize, frames: usize) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (dialled, accepted) =
            tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
        let payload = |i: usize| -> Vec<u8> { (0..8000).map(|j| (i * 7 + j) as u8).collect() };
        let got = Arc::new([AtomicUsize::new(0), AtomicUsize::new(0)]);
        let mut senders = Vec::new();
        let mut receivers = Vec::new();
        for (side, stream) in [dialled.unwrap(), accepted.unwrap().0]
            .into_iter()
            .enumerate()
        {
            let sock = socket2::SockRef::from(&stream);
            sock.set_send_buffer_size(buffer).unwrap();
            sock.set_recv_buffer_size(buffer).unwrap();
            let mut end = spawn_tcp_interface_from_stream(
                InterfaceId(side),
                format!("end {side}"),
                stream,
                256,
                None,
                None,
                TCP_HW_MTU,
            );
            let outgoing = end.outgoing.clone();
            senders.push(tokio::spawn(async move {
                for i in 0..frames {
                    let packet = OutgoingPacket {
                        ph: None,
                        data: payload(i).into(),
                        high_priority: false,
                        peer: None,
                    };
                    outgoing.send(packet).await.unwrap();
                }
            }));
            let got = Arc::clone(&got);
            receivers.push(tokio::spawn(async move {
                for i in 0..frames {
                    let frame = end.incoming.recv().await.expect("the connection stands");
                    assert!(frame.data == payload(i), "frame {i}");
                    got[side].store(i + 1, Ordering::Relaxed);
                }
                end
            }));
        }
        let all = async {
            let mut ends = Vec::new();
            for task in receivers {
                ends.push(task.await.unwrap());
            }
            ends
        };
        let done = tokio::time::timeout(Duration::from_secs(20), all).await;
        assert!(
            done.is_ok(),
            "stuck after {got:?} of {frames} frames each way"
        );
        for task in senders {
            task.await.unwrap();
        }
    }

    #[tokio::test]
    async fn both_ends_sending_at_once_do_not_wait_for_each_other() {
        both_ends_send(128 << 10, 2000).await;
    }

    /// One frame is more than both kernel buffers hold, so an end that waits
    /// for its write before it reads again parks both for good.
    #[tokio::test]
    async fn both_ends_sending_more_than_the_buffers_hold_do_not_wait_for_each_other() {
        both_ends_send(2048, 10).await;
    }

    /// A connection that dies with packets waiting costs the frame it was in
    /// the middle of. The packets behind it go out on the next connection, in
    /// order, though the first one had already taken them from the queue.
    #[tokio::test]
    async fn packets_a_lost_connection_had_not_begun_go_out_on_the_next() {
        // Taken all at once, and more than two kernels hold.
        const PACKETS: usize = WRITE_BATCH;
        const LEN: usize = 24_000;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (queue, queued) = mpsc::channel(PACKETS);
        let mut outbox = Outbox::new(queued);
        for i in 0..PACKETS {
            let packet = OutgoingPacket {
                ph: None,
                data: vec![i as u8; LEN].into(),
                high_priority: false,
                peer: None,
            };
            queue.send(packet).await.unwrap();
        }
        let (incoming, _packets) = mpsc::channel(4);
        // What came over each connection: the whole frames, and the bytes.
        let mut seen: Vec<(Vec<usize>, usize)> = Vec::new();
        for round in 0..2 {
            let (dialled, accepted) =
                tokio::join!(tokio::net::TcpStream::connect(addr), listener.accept());
            let (dialled, mut peer) = (dialled.unwrap(), accepted.unwrap().0);
            if round == 0 {
                let sock = socket2::SockRef::from(&dialled);
                sock.set_send_buffer_size(64 * 1024).unwrap();
                let sock = socket2::SockRef::from(&peer);
                sock.set_recv_buffer_size(64 * 1024).unwrap();
            }
            let serve = tcp_interface_task(
                "retry".to_string(),
                dialled,
                incoming.clone(),
                &mut outbox,
                None,
                Arc::new(InterfaceCounters::new()),
                false,
                None,
                TCP_HW_MTU,
            );
            let both = async {
                use tokio::io::{AsyncReadExt, AsyncWriteExt};
                let mut deframer = Deframer::new();
                let (mut whole, mut bytes) = (Vec::new(), 0);
                let mut buf = [0u8; 4096];
                // The first peer says goodbye after three frames, the second
                // once it has the last.
                let enough = if round == 0 { 2 } else { PACKETS - 1 };
                let mut read = async |until: Option<usize>| {
                    while until.is_none_or(|last| whole.last() != Some(&last)) {
                        let n = peer.read(&mut buf).await.unwrap();
                        if n == 0 {
                            break;
                        }
                        bytes += n;
                        for result in deframer.process(&buf[..n]) {
                            if let DeframeResult::Frame(frame) = result {
                                assert_eq!(frame.len(), LEN);
                                whole.push(usize::from(frame[0]));
                            }
                        }
                    }
                    if until.is_some() {
                        peer.shutdown().await.unwrap();
                    }
                };
                let (end, ()) = tokio::join!(serve, read(Some(enough)));
                assert!(matches!(end, ServeEnd::Lost(_)));
                // How much of it the two kernels hold differs from system to
                // system. All of it is still on its way.
                read(None).await;
                (whole, bytes)
            };
            seen.push(
                tokio::time::timeout(Duration::from_secs(20), both)
                    .await
                    .expect("the connection ends"),
            );
        }
        // A frame is its packet between two flags.
        let begun = seen[0].1.div_ceil(LEN + 2);
        assert_eq!(seen[0].0, (0..seen[0].1 / (LEN + 2)).collect::<Vec<_>>());
        assert!((3..PACKETS).contains(&begun), "{begun} went at once");
        assert_eq!(seen[1].0, (begun..PACKETS).collect::<Vec<_>>());
    }
}
