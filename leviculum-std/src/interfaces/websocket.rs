//! +ciris (#109): WebSocket interfaces, server and client.
//!
//! A browser cannot open raw TCP or UDP, so a browser node reaches the mesh
//! over WebSocket; every node can therefore accept and dial WebSocket links.
//! Python RNS has no WebSocket interface, so these links are leviculum to
//! leviculum, and a node bridges them onto the rest of the mesh like any
//! other interface.
//!
//! # Wire framing
//!
//! Two framings, chosen per connection by WebSocket subprotocol
//! (`Sec-WebSocket-Protocol`); the server offers both, and a client that
//! asks for none gets `rns.raw`:
//!
//! - [`SUBPROTOCOL_RAW`] (`rns.raw`): one Reticulum packet (as the transport
//!   hands it to an interface, IFAC included when configured) is one
//!   **binary** message, unchanged, with no HDLC or KISS inside. A message
//!   longer than the MTU and an access code ends the connection (close code 1009).
//! - [`SUBPROTOCOL_HDLC`] (`rns.hdlc`): the binary messages are a byte
//!   stream carrying the TCP interface's HDLC framing. Message boundaries
//!   mean nothing: a frame may span messages and a message may hold several
//!   frames. A longer frame is discarded, as on TCP.
//!
//! In both, a **text** message ends the connection with close code 1003
//! (unsupported data): the close says that such a peer is not speaking this
//! protocol. One over the limit of `ws_config` (64 KiB or more) just ends it.
//! Ping and pong are answered and count as liveness, never as traffic.
//!
//! # Structure
//!
//! Modelled on [`super::tcp`]: the server's accept loop sits under the same
//! admission tracker ([`super::tcp_admission`]: per-source and total caps, the
//! silent-client timeout) and registers every accepted connection as its own
//! interface; the client keeps one channel pair across reconnects and redials
//! with the TCP client's jittered backoff ([`super::tcp::backoff_delay`],
//! capped at 20 s). Both report the TCP interface's hardware MTU and bitrate.
//!
//! The server speaks plain `ws://`. For `wss://` it sits behind a reverse
//! proxy that terminates TLS; the client speaks both.

use std::io;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll};
use std::time::{Duration, Instant};

use futures::{FutureExt, SinkExt, StreamExt};
use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;
use tokio::sync::{mpsc, oneshot};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::{CloseFrame, WebSocketConfig};
use tokio_tungstenite::tungstenite::{Bytes, Error as WsError, Message};
use tokio_tungstenite::{MaybeTlsStream, WebSocketStream};

use super::guard::{Guard, Neighbour, Next};
use super::inventory::{InterfaceIdentity, ListenerRow, SharedInventory};
use super::tcp::{
    apply_liveness_options, pause, reconnect_delay, refuse, report_silent_close,
    should_log_failure, ConnLease, Outbox, TcpLiveness, TCP_BITRATE_GUESS, TCP_HW_MTU, WRITE_BATCH,
    WRITE_BUFFER_LEN,
};
use super::tcp_admission::{
    effective_total_cap, fd_usage, open_fds, raise_nofile_limit, AcceptBackoff, Admission,
    AdmissionConfig, ConnTracker, MIN_SERVER_FDS,
};
use super::udp_batch::TURN;
use super::unsent::{OnTcp, Unsent};
use super::{
    deframer, max_frame, IncomingPacket, InterfaceCounters, InterfaceHandle, InterfaceInfo,
    OutgoingPacket, ReadySignal,
};
use crate::sync_ext::MutexRecover;
use leviculum_core::constants::HEADER_MINSIZE;
use leviculum_core::framing::hdlc::{append_frame, DeframeResult};
use leviculum_core::transport::InterfaceId;

/// Interval between the pings each side sends. A reverse proxy closes a
/// WebSocket that carries nothing for its read timeout (nginx: 60 s), and a
/// keepalive probe on the socket under it does not count there; a ping does.
pub(crate) const WS_PING_INTERVAL: Duration = Duration::from_secs(30);

/// A connection that delivered nothing at all (no message, no pong) for this
/// long is dead: three missed pings.
pub(crate) const WS_IDLE_TIMEOUT: Duration = Duration::from_secs(90);

/// Bound on the opening handshake (the HTTP upgrade, and TLS for `wss://`).
pub(crate) const WS_HANDSHAKE_TIMEOUT: Duration = Duration::from_secs(10);

/// How long a peer that did something wrong is told so.
const WS_CLOSE_TIMEOUT: Duration = Duration::from_secs(2);

/// The subprotocol of one packet per binary message.
pub const SUBPROTOCOL_RAW: &str = "rns.raw";
/// The subprotocol of an HDLC byte stream over binary messages.
pub const SUBPROTOCOL_HDLC: &str = "rns.hdlc";

/// How packets sit in the binary messages of one connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq, Default)]
pub enum WsFraming {
    /// `rns.raw`: one packet per message.
    #[default]
    Raw,
    /// `rns.hdlc`: an HDLC byte stream, boundaries not significant.
    Hdlc,
}

impl WsFraming {
    /// The subprotocol name.
    pub fn subprotocol(self) -> &'static str {
        match self {
            WsFraming::Raw => SUBPROTOCOL_RAW,
            WsFraming::Hdlc => SUBPROTOCOL_HDLC,
        }
    }

    /// The framing a subprotocol name selects, `None` for any other name.
    pub fn from_subprotocol(name: &str) -> Option<Self> {
        match name.trim() {
            SUBPROTOCOL_RAW => Some(WsFraming::Raw),
            SUBPROTOCOL_HDLC => Some(WsFraming::Hdlc),
            _ => None,
        }
    }

    /// The config value (`framing = raw | hdlc`).
    pub(crate) fn from_config(value: &str) -> Option<Self> {
        match value.trim().to_ascii_lowercase().as_str() {
            "raw" => Some(WsFraming::Raw),
            "hdlc" => Some(WsFraming::Hdlc),
            _ => None,
        }
    }
}

/// The server's pick from the client's `Sec-WebSocket-Protocol` offer: the
/// first name it knows, in the client's order; `None` when the client asked
/// for none or for none it knows, which is served as raw with no protocol
/// header in the answer.
fn pick_framing(offer: Option<&str>) -> Option<WsFraming> {
    offer?.split(',').find_map(WsFraming::from_subprotocol)
}

/// The longest message an `rns.hdlc` peer is sent. A version before
/// 0.35.0+ciris.8 closes the connection on a longer one.
const HDLC_MESSAGE: usize = 4 * TCP_HW_MTU as usize;

/// The WebSocket layer's limits. Raw framing checks its own bound (the MTU)
/// on top; an HDLC message is stream bytes and may carry several escaped
/// frames, so the layer's bound is wider.
fn ws_config(hw_mtu: u32) -> WebSocketConfig {
    let largest = (4 * hw_mtu as usize).max(HDLC_MESSAGE);
    let config = WebSocketConfig::default()
        .read_buffer_size(READ_BUFFER)
        .max_message_size(Some(largest))
        .max_frame_size(Some(largest));
    let written_at_once = config.write_buffer_size;
    config.max_write_buffer_size(written_at_once + most_waiting(hw_mtu))
}

/// The most that waits to be written: what [`Conn::send_packets`] hands over at
/// once, every byte of it escaped, and as much again for headers and pongs.
///
/// The layer answers each ping, and it goes on reading while its writes wait
/// for the peer. Without an end to its buffer (the default), a peer that sends
/// pings and reads nothing fills the memory. With the buffer full, only the
/// newest pong is kept.
fn most_waiting(hw_mtu: u32) -> usize {
    4 * (WRITE_BUFFER_LEN + max_frame(hw_mtu))
}

fn interface_info(id: InterfaceId, name: String, hw_mtu: u32) -> InterfaceInfo {
    InterfaceInfo {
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
        kind: leviculum_core::traits::InterfaceKind::WebSocket,
        ingress_control: None,
        path_choice: leviculum_core::transport::PathChoice::Hops,
    }
}

/// Where a WebSocket client dials: `ws[s]://<host>:<port><path>`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct WsTarget {
    pub host: String,
    pub port: u16,
    /// Starts with `/`.
    pub path: String,
    pub tls: bool,
}

impl WsTarget {
    pub(crate) fn new(host: impl Into<String>, port: u16, path: &str, tls: bool) -> Self {
        let path = if path.starts_with('/') {
            path.to_string()
        } else {
            format!("/{path}")
        };
        Self {
            host: host.into(),
            port,
            path,
            tls,
        }
    }

    /// Parse `ws://host[:port][/path]` or `wss://...`. The port defaults to
    /// 80 or 443, the path to `/`; an IPv6 host is written in brackets.
    pub(crate) fn parse_url(url: &str) -> Result<Self, String> {
        let url = url.trim();
        let (tls, rest) = if let Some(rest) = url.strip_prefix("wss://") {
            (true, rest)
        } else if let Some(rest) = url.strip_prefix("ws://") {
            (false, rest)
        } else {
            return Err(format!("{url:?} is not a ws:// or wss:// URL"));
        };
        let (authority, path) = match rest.find(['/', '?']) {
            Some(i) if rest.as_bytes()[i] == b'/' => (&rest[..i], &rest[i..]),
            Some(i) => (&rest[..i], &rest[i..]),
            None => (rest, "/"),
        };
        let path = if path.starts_with('?') {
            format!("/{path}")
        } else {
            path.to_string()
        };
        let default_port = if tls { 443 } else { 80 };
        let (host, port) = if let Some(v6) = authority.strip_prefix('[') {
            let (host, tail) = v6
                .split_once(']')
                .ok_or_else(|| format!("{url:?}: unclosed '[' in the host"))?;
            let port = match tail.strip_prefix(':') {
                Some(p) => p.parse().map_err(|_| format!("{url:?}: bad port {p:?}"))?,
                None if tail.is_empty() => default_port,
                None => return Err(format!("{url:?}: junk after the host")),
            };
            (host.to_string(), port)
        } else {
            match authority.rsplit_once(':') {
                Some((h, p)) => (
                    h.to_string(),
                    p.parse().map_err(|_| format!("{url:?}: bad port {p:?}"))?,
                ),
                None => (authority.to_string(), default_port),
            }
        };
        if host.is_empty() || host.contains('@') {
            return Err(format!("{url:?}: no host (or credentials in it)"));
        }
        Ok(Self::new(host, port, &path, tls))
    }

    /// The URL the opening handshake requests.
    pub(crate) fn url(&self) -> String {
        let scheme = if self.tls { "wss" } else { "ws" };
        let host = self.host.trim_start_matches('[').trim_end_matches(']');
        if host.contains(':') {
            format!("{scheme}://[{host}]:{}{}", self.port, self.path)
        } else {
            format!("{scheme}://{host}:{}{}", self.port, self.path)
        }
    }
}

impl std::fmt::Display for WsTarget {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str(&self.url())
    }
}

/// The rustls client configuration a `wss://` client dials with: ring, the
/// webpki roots, TLS 1.2 and 1.3. Built here rather than left to the
/// process-wide default provider, which panics when a build links both of
/// rustls's providers.
fn tls_connector() -> io::Result<tokio_tungstenite::Connector> {
    let mut roots = rustls::RootCertStore::empty();
    roots.extend(webpki_roots::TLS_SERVER_ROOTS.iter().cloned());
    let config = rustls::ClientConfig::builder_with_provider(Arc::new(
        rustls::crypto::ring::default_provider(),
    ))
    .with_safe_default_protocol_versions()
    .map_err(io::Error::other)?
    .with_root_certificates(roots)
    .with_no_client_auth();
    Ok(tokio_tungstenite::Connector::Rustls(Arc::new(config)))
}

/// Resolves when the listener's tracker tells a connection to end.
async fn closed(close: &mut Option<oneshot::Receiver<()>>) {
    match close {
        Some(told) => {
            let _ = told.await;
        }
        None => std::future::pending().await,
    }
}

/// Why a served connection ended.
enum ServeEnd {
    /// Closed, an error, silence past [`WS_IDLE_TIMEOUT`], or a closed
    /// channel: the ordinary loss.
    Lost,
    /// The host asked for a reconnect (leviculum#84).
    Kicked,
}

impl OnTcp for MaybeTlsStream<TcpStream> {
    fn tcp(&self) -> Option<&TcpStream> {
        match self {
            MaybeTlsStream::Plain(tcp) => Some(tcp),
            MaybeTlsStream::Rustls(tls) => Some(tls.get_ref().0),
            _ => None,
        }
    }
}

/// How far writing may get ahead of reading. An end whose writes never wait
/// would else never read. It does not look after every write either: with
/// nothing there, a look costs as much as a full read ([`READ_BUFFER`]).
const WRITE_AHEAD: usize = 256 * 1024;

/// What the WebSocket layer reads at once. It clears the whole buffer for each
/// read, so its default of 128 KiB costs more than the reads it saves.
const READ_BUFFER: usize = 64 * 1024;

/// What happened on the socket.
enum Io {
    /// Everything handed over is written.
    Written(Result<(), WsError>),
    /// A message came in, or the stream ended.
    Read(Option<Result<Message, WsError>>),
}

/// An open connection and where its two directions stand.
struct Conn<S> {
    ws: WebSocketStream<S>,
    /// It holds something that is not written yet.
    writing: bool,
    /// By how many bytes writing is ahead of reading.
    ahead: usize,
    /// How much of what it was handed may not be written yet.
    unwritten: usize,
}

impl<S: AsyncRead + AsyncWrite + Unpin> Conn<S> {
    fn new(ws: WebSocketStream<S>) -> Self {
        Self {
            ws,
            writing: false,
            ahead: 0,
            unwritten: 0,
        }
    }

    /// Go on with both directions until one has something to report: write
    /// what is handed over, and read when that has to wait. From
    /// [`WRITE_AHEAD`] on reading goes first, until it has caught up or there
    /// is nothing to read. Without `reads` it only writes.
    async fn go_on(&mut self, reads: bool) -> Io {
        std::future::poll_fn(|cx| {
            let read_first = reads && self.ahead >= WRITE_AHEAD;
            if read_first {
                if let Poll::Ready(read) = self.poll_read(cx) {
                    return Poll::Ready(read);
                }
            }
            if self.writing {
                if let Poll::Ready(done) = self.poll_write(cx) {
                    return Poll::Ready(Io::Written(done));
                }
            }
            if read_first || !reads {
                return Poll::Pending;
            }
            self.poll_read(cx)
        })
        .await
    }

    /// Write as much of what it holds as the connection takes at once.
    async fn write(&mut self) -> Result<(), WsError> {
        match std::future::poll_fn(|cx| Poll::Ready(self.poll_write(cx))).await {
            Poll::Ready(done) => done,
            Poll::Pending => Ok(()),
        }
    }

    fn poll_write(&mut self, cx: &mut Context<'_>) -> Poll<Result<(), WsError>> {
        let written = self.ws.poll_flush_unpin(cx);
        if written.is_ready() {
            (self.writing, self.unwritten) = (false, 0);
        }
        written
    }

    fn poll_read(&mut self, cx: &mut Context<'_>) -> Poll<Io> {
        let read = self.ws.poll_next_unpin(cx);
        self.ahead = match &read {
            Poll::Ready(Some(Ok(message))) => self.ahead.saturating_sub(message.len()),
            _ => 0,
        };
        read.map(Io::Read)
    }

    /// Hand over a message. It goes into the connection's own buffer, which
    /// has no bound but ours, so there is no readiness to ask for first.
    fn send(&mut self, message: Message) -> Result<(), WsError> {
        self.writing = true;
        self.ahead += message.len();
        self.unwritten += message.len();
        self.ws.start_send_unpin(message)
    }

    /// Hand over the packets `outbox` has taken, about one write's worth. The
    /// rest stays for the next turn, or for the next connection.
    fn send_packets(
        &mut self,
        outbox: &mut Outbox,
        framing: WsFraming,
        counters: &InterfaceCounters,
    ) -> Result<(), WsError> {
        let mut send = |bytes: Bytes| {
            // Counted before the write, as on TCP (Codeberg #389).
            counters
                .tx_bytes
                .fetch_add(bytes.len() as u64, Ordering::Relaxed);
            self.send(Message::Binary(bytes))
        };
        let mut handed = 0;
        let mut frames = Vec::new();
        while handed < WRITE_BUFFER_LEN {
            let Some(packet) = outbox.taken.pop_front() else {
                break;
            };
            handed += packet.data.len();
            match framing {
                WsFraming::Raw => send(Bytes::from_owner(packet.data))?,
                WsFraming::Hdlc => append_frame(&packet.data, &mut frames),
            }
        }
        // Message boundaries mean nothing in `rns.hdlc`; their size does.
        let mut frames = Bytes::from(frames);
        while !frames.is_empty() {
            send(frames.split_to(frames.len().min(HDLC_MESSAGE)))?;
        }
        Ok(())
    }

    /// Close without waiting for the peer: it may be gone, and what comes next
    /// (a new connection, or a newcomer's) should not wait for it.
    fn close_now(&mut self) {
        let _ = self.ws.close(None).now_or_never();
    }

    /// Tell the peer what it did wrong, and read on until it has closed, for
    /// as long as [`WS_CLOSE_TIMEOUT`]: a connection closed with data unread
    /// is reset, and the peer may never see why.
    async fn close_saying(&mut self, code: CloseCode, reason: &'static str) {
        let why = CloseFrame {
            code,
            reason: reason.into(),
        };
        let _ = tokio::time::timeout(WS_CLOSE_TIMEOUT, async {
            if self.ws.close(Some(why)).await.is_ok() {
                while let Some(Ok(_)) = self.ws.next().await {}
            }
        })
        .await;
    }
}

/// Serve one open WebSocket: packets in both directions until it ends.
///
/// It never waits for a write (+ciris), as the TCP interface does not: two
/// ends sending hard would each wait for the other to read. Whatever the
/// event loop has queued goes out in one write.
///
/// `outbox` outlives the connection: what it had not begun with is there for
/// the client's next one.
#[allow(clippy::too_many_arguments)]
async fn ws_interface_task<S>(
    name: String,
    ws: WebSocketStream<S>,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    outbox: &mut Outbox,
    counters: Arc<InterfaceCounters>,
    honour_kick: bool,
    mut lease: Option<ConnLease>,
    mut close: Option<oneshot::Receiver<()>>,
    framing: WsFraming,
    hw_mtu: u32,
) -> ServeEnd
where
    S: AsyncRead + AsyncWrite + Unpin + OnTcp,
{
    let mut conn = Conn::new(ws);
    // What of that which is written has left, as on TCP.
    let mut unsent = Unsent::new(&counters);
    // What the other end may send, and until when nothing it sends is read.
    let mut watch = lease.as_mut().and_then(ConnLease::take_watch);
    let mut paused: Option<tokio::time::Instant> = None;
    let mut spoken = false;
    let max_packet = max_frame(hw_mtu);
    // `rns.hdlc` only: the TCP interface's deframer, bounded the same way.
    let mut deframer = (framing == WsFraming::Hdlc).then(|| deframer(hw_mtu));
    let mut batch: Vec<OutgoingPacket> = Vec::new();
    let mut last_rx = Instant::now();
    let mut ping = tokio::time::interval_at(
        tokio::time::Instant::now() + WS_PING_INTERVAL,
        WS_PING_INTERVAL,
    );
    ping.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Delay);
    // When this task last gave its thread away, as on TCP.
    let mut turn = Instant::now();

    loop {
        // At first this is what an earlier connection left behind.
        while !conn.writing && !outbox.taken.is_empty() {
            let handed = conn.send_packets(outbox, framing, &counters);
            let written = match handed {
                Ok(()) => conn.write().await,
                Err(e) => Err(e),
            };
            if let Err(e) = written {
                tracing::debug!("WebSocket interface {} write error: {}", name, e);
                return ServeEnd::Lost;
            }
        }
        unsent.look(conn.ws.get_ref(), || {
            conn.unwritten + outbox.not_handed_over()
        });
        if turn.elapsed() >= TURN {
            tokio::task::yield_now().await;
            turn = Instant::now();
        }
        tokio::select! {
            _ = counters.reconnect_kicked(), if honour_kick => {
                tracing::debug!("WebSocket interface {} dropped on host request", name);
                conn.close_now();
                return ServeEnd::Kicked;
            }
            // The listener's admission tracker closed this connection as
            // silent, or to make room for a newcomer.
            _ = closed(&mut close) => {
                tracing::debug!("WebSocket interface {} closed by admission control", name);
                conn.close_now();
                return ServeEnd::Lost;
            }
            _ = ping.tick() => {
                if last_rx.elapsed() >= WS_IDLE_TIMEOUT {
                    tracing::debug!(
                        "WebSocket interface {} silent for {:?}, dropped", name, last_rx.elapsed());
                    return ServeEnd::Lost;
                }
                if conn.send(Message::Ping(Bytes::new())).is_err() {
                    return ServeEnd::Lost;
                }
            }
            _ = pause(paused), if paused.is_some() => paused = None,
            _ = unsent.again() => {}
            io = conn.go_on(paused.is_none()) => {
                let message = match io {
                    Io::Written(Ok(())) => continue,
                    Io::Read(Some(Ok(message))) => message,
                    Io::Written(Err(e)) | Io::Read(Some(Err(e))) => {
                        tracing::debug!("WebSocket interface {} error: {}", name, e);
                        return ServeEnd::Lost;
                    }
                    Io::Read(None) => {
                        tracing::debug!("WebSocket interface {} disconnected", name);
                        return ServeEnd::Lost;
                    }
                };
                last_rx = Instant::now();
                let data = match message {
                    Message::Binary(data) => data,
                    Message::Text(_) => {
                        tracing::debug!(
                            "WebSocket interface {}: text message, closing (1003)", name);
                        conn.close_saying(CloseCode::Unsupported, "binary messages only").await;
                        return ServeEnd::Lost;
                    }
                    Message::Close(_) => {
                        tracing::debug!("WebSocket interface {} closed by peer", name);
                        // The answer is ready; it only has to get out.
                        let _ = conn.ws.flush().now_or_never();
                        return ServeEnd::Lost;
                    }
                    // The WebSocket layer has the answer ready. It goes out
                    // before new packets, which need the room it takes.
                    Message::Ping(_) => {
                        conn.writing = true;
                        continue;
                    }
                    // It only proves the peer alive, as a ping does.
                    Message::Pong(_) | Message::Frame(_) => continue,
                };
                counters.rx_bytes.fetch_add(data.len() as u64, Ordering::Relaxed);
                let packets: Vec<Vec<u8>> = match deframer.as_mut() {
                    None if data.len() > max_packet => {
                        tracing::debug!(
                            "WebSocket interface {}: {} byte message exceeds HW_MTU, closing",
                            name, data.len());
                        conn.close_saying(CloseCode::Size, "message exceeds HW_MTU").await;
                        return ServeEnd::Lost;
                    }
                    // No packet, so it says no more than a ping does.
                    None if data.len() < HEADER_MINSIZE => continue,
                    None => vec![data.into()],
                    Some(d) => d
                        .process(&data)
                        .into_iter()
                        .filter_map(|r| match r {
                            DeframeResult::Frame(f) => Some(f),
                            _ => None,
                        })
                        .collect(),
                };
                if !packets.is_empty() {
                    if let Some(l) = lease.as_ref().filter(|_| !spoken) {
                        // Spoken once is spoken for good, as on TCP.
                        l.has_spoken();
                        spoken = true;
                    }
                }
                for data in packets {
                    if watch.as_mut().is_some_and(|w| !w.takes(&data, last_rx)) {
                        continue;
                    }
                    let packet = IncomingPacket { data, peer: None, radio: None };
                    if incoming_tx.send(packet).await.is_err() {
                        return ServeEnd::Lost;
                    }
                }
                match watch.as_mut().map_or(Next::Read, |w| w.next(last_rx)) {
                    Next::Read => {}
                    Next::ReadAt(at) => paused = Some(at.into()),
                    Next::End => {
                        tracing::debug!("WebSocket interface {} blocked for what it sent", name);
                        conn.close_now();
                        return ServeEnd::Lost;
                    }
                }
            }
            taken = outbox.queued.recv_many(&mut batch, WRITE_BATCH), if !conn.writing => {
                if taken == 0 {
                    tracing::debug!("WebSocket interface {} outgoing channel closed", name);
                    conn.close_now();
                    return ServeEnd::Lost;
                }
                counters.made_room(&batch);
                outbox.taken.extend(batch.drain(..));
            }
        }
    }
}

/// Configuration for a WebSocket server (`WebSocketServerInterface`).
pub(crate) struct WsServerConfig {
    pub bind_addr: SocketAddr,
    /// A listener the caller already bound; `bind_addr` is then only the
    /// fallback name (as [`super::tcp::TcpServerConfig::prebound`]).
    pub prebound: Option<std::net::TcpListener>,
    pub section: String,
    pub next_id: Arc<AtomicUsize>,
    pub new_interface_tx: mpsc::Sender<InterfaceHandle>,
    pub buffer_size: usize,
    pub ifac: Option<leviculum_core::ifac::IfacConfig>,
    pub mode: leviculum_core::traits::InterfaceMode,
    pub transit: bool,
    pub ingress_control: bool,
    pub listener_id: usize,
    pub inventory: SharedInventory,
    pub announce_rate: (Option<u32>, Option<u32>, Option<u32>),
    pub admission: AdmissionConfig,
    pub liveness: TcpLiveness,
    /// The MTU links over it are offered, as a TCP server's (leviculum#81).
    pub hw_mtu: u32,
    /// Who may connect (leviculum#48).
    pub guard: Arc<Guard>,
}

/// How often the accept loop looks for connections past the silent timeout.
const SILENT_CHECK_INTERVAL: Duration = Duration::from_secs(1);

/// `WebSocketServerInterface[<section>/<ip>:<port>]`.
pub(crate) fn ws_listener_name(section: &str, bind: SocketAddr) -> String {
    format!("WebSocketServerInterface[{section}/{bind}]")
}

/// Start a WebSocket server. Binds synchronously, so a bind error reaches the
/// caller, then accepts in the background, as [`super::tcp::spawn_tcp_server`]
/// does. Each connection the tracker admits does its opening handshake in its
/// own task and becomes its own interface once that succeeds.
pub(crate) fn spawn_ws_server(config: WsServerConfig) -> Result<SocketAddr, io::Error> {
    let WsServerConfig {
        bind_addr,
        prebound,
        section,
        next_id,
        new_interface_tx,
        buffer_size,
        ifac,
        mode,
        transit,
        ingress_control,
        listener_id,
        inventory,
        announce_rate,
        admission,
        liveness,
        hw_mtu,
        guard,
    } = config;

    let nofile = raise_nofile_limit();
    let total_cap = match effective_total_cap(
        admission.max_connections,
        nofile.map(|l| l.soft),
        open_fds(),
    ) {
        Ok(cap) => cap,
        Err(free) => {
            return Err(io::Error::other(format!(
                "WebSocket server {section}: only {free} file descriptors are free, a server \
                 needs at least {MIN_SERVER_FDS}; raise LimitNOFILE / ulimit -n"
            )))
        }
    };
    let tracker = Arc::new(Mutex::new(ConnTracker::new(AdmissionConfig {
        max_connections: total_cap,
        ..admission
    })));

    let std_listener = match prebound {
        Some(listener) => listener,
        None => std::net::TcpListener::bind(bind_addr)?,
    };
    std_listener.set_nonblocking(true)?;
    let listener = tokio::net::TcpListener::from_std(std_listener)?;
    let bound = listener.local_addr().unwrap_or(bind_addr);
    guard.serves(&tracker);
    tracing::info!("WebSocket server listening on {}", bound);

    inventory.lock_recover().add_listener(
        listener_id,
        ListenerRow {
            identity: InterfaceIdentity {
                name: ws_listener_name(&section, bound),
                short_name: section.clone(),
                type_name: "WebSocketServerInterface",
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

    let child = Arc::new(ChildTemplate {
        section: section.clone(),
        next_id,
        new_interface_tx: new_interface_tx.clone(),
        buffer_size,
        ifac,
        mode,
        transit,
        ingress_control,
        listener_id,
        inventory,
        hw_mtu,
    });

    tokio::spawn(async move {
        let mut backoff = AcceptBackoff::default();
        let mut janitor = tokio::time::interval(SILENT_CHECK_INTERVAL);
        janitor.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                result = listener.accept() => match result {
                    Ok((stream, peer)) => {
                        backoff.on_success();
                        let now = Instant::now();
                        let ip = peer.ip();
                        let decision = tracker.lock_recover().admit_by(&guard, ip, now);
                        match decision {
                            Admission::Accept { id, close, evicted } => {
                                if let Some(victim) = evicted {
                                    report_silent_close(&tracker, &section, &victim, now);
                                    victim.close();
                                }
                                let (lease, neighbour) =
                                    ConnLease::new(&guard, &tracker, id, close, ip, now);
                                stream.set_nodelay(true).ok();
                                apply_liveness_options(&stream, &liveness).ok();
                                tokio::spawn(serve_accepted(
                                    Arc::clone(&child), stream, peer, lease, neighbour,
                                ));
                            }
                            Admission::Refuse { reason, source, held, report } => {
                                refuse(stream, reason, source, held, report, &section, peer);
                            }
                        }
                    }
                    Err(e) => {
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
                },
                _ = janitor.tick() => {
                    let now = Instant::now();
                    let closed = tracker.lock_recover().expire(now);
                    for victim in closed {
                        report_silent_close(&tracker, &section, &victim, now);
                        victim.close();
                    }
                }
                _ = new_interface_tx.closed() => {
                    tracing::debug!("WebSocket server shutting down (event loop exited)");
                    break;
                }
            }
        }
    });

    Ok(bound)
}

/// What every accepted connection inherits from its listener.
struct ChildTemplate {
    section: String,
    next_id: Arc<AtomicUsize>,
    new_interface_tx: mpsc::Sender<InterfaceHandle>,
    buffer_size: usize,
    ifac: Option<leviculum_core::ifac::IfacConfig>,
    mode: leviculum_core::traits::InterfaceMode,
    transit: bool,
    ingress_control: bool,
    listener_id: usize,
    inventory: SharedInventory,
    hw_mtu: u32,
}

/// One admitted connection: the opening handshake, then its interface. The
/// lease is held from accept on, so a client that never finishes the
/// handshake counts against its source and is closed as silent like any
/// other.
async fn serve_accepted(
    child: Arc<ChildTemplate>,
    stream: tokio::net::TcpStream,
    peer: SocketAddr,
    mut lease: ConnLease,
    neighbour: Arc<Neighbour>,
) {
    let mut close = lease.take_close();
    // The subprotocol the client asked for decides the framing; the answer
    // names the one picked, and no protocol when the client named none it
    // knows (served raw).
    let picked = Arc::new(Mutex::new(WsFraming::Raw));
    let pick = Arc::clone(&picked);
    // The error type is tungstenite's `Callback` contract, not ours.
    #[allow(clippy::result_large_err)]
    let callback =
        move |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
              mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
            let offer = req
                .headers()
                .get("Sec-WebSocket-Protocol")
                .and_then(|v| v.to_str().ok());
            if let Some(framing) = pick_framing(offer) {
                *pick.lock_recover() = framing;
                if let Ok(value) = framing.subprotocol().parse() {
                    resp.headers_mut().insert("Sec-WebSocket-Protocol", value);
                }
            }
            Ok(resp)
        };
    let handshake = tokio::time::timeout(
        WS_HANDSHAKE_TIMEOUT,
        tokio_tungstenite::accept_hdr_async_with_config(
            stream,
            callback,
            Some(ws_config(child.hw_mtu)),
        ),
    );
    let ws = tokio::select! {
        result = handshake => match result {
            Ok(Ok(ws)) => ws,
            Ok(Err(e)) => {
                tracing::debug!("WebSocket server {}: handshake failed: {}", child.section, e);
                return;
            }
            Err(_) => {
                tracing::debug!("WebSocket server {}: handshake timed out", child.section);
                return;
            }
        },
        _ = closed(&mut close) => return,
    };
    let framing = *picked.lock_recover();

    let id = InterfaceId(child.next_id.fetch_add(1, Ordering::Relaxed));
    // The driver's name carries the source's daily pseudonym, not its
    // address (order 1678), as a TCP server's does.
    let src_tag = crate::peer_tag::tag(peer.ip());
    let shown = crate::peer_tag::show_addr(peer);
    let name = format!("ws_server/{shown}");
    {
        let mut inv = child.inventory.lock_recover();
        inv.add_spawned(
            id.0,
            InterfaceIdentity {
                name: format!("WebSocketInterface[Client on {}/{}]", child.section, peer),
                short_name: format!("Client on {}", child.section),
                type_name: "WebSocketClientInterface",
                parent: Some(child.listener_id),
            },
        );
        inv.set_src_tag(id.0, src_tag.to_string());
    }

    let (incoming_tx, incoming_rx) = mpsc::channel(child.buffer_size);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(child.buffer_size);
    let counters = Arc::new(InterfaceCounters::new());
    counters.remote.set(peer);
    counters.connects_from(neighbour);
    let mut info = interface_info(id, name.clone(), child.hw_mtu);
    info.ifac = child.ifac.clone();
    info.mode = child.mode;
    info.transit = child.transit;
    info.ingress_control = Some(child.ingress_control);
    let handle = InterfaceHandle {
        next_tag: None,
        egress: Default::default(),
        info,
        incoming: incoming_rx,
        outgoing: outgoing_tx,
        counters: Arc::clone(&counters),
        credit: None,
        ready: ReadySignal::ready_immediate(),
        teardown: None,
    };
    tracing::info!(
        "Accepted WebSocket connection: {} ({}) src={} framing={}",
        name,
        id,
        shown,
        framing.subprotocol()
    );
    if child.new_interface_tx.send(handle).await.is_err() {
        return;
    }
    ws_interface_task(
        name,
        ws,
        incoming_tx,
        &mut Outbox::new(outgoing_rx),
        counters,
        false,
        Some(lease),
        close,
        framing,
        child.hw_mtu,
    )
    .await;
}

/// Configuration for a reconnecting WebSocket client
/// (`WebSocketClientInterface`).
pub(crate) struct WsClientConfig {
    pub id: InterfaceId,
    pub name: String,
    pub target: WsTarget,
    pub resolver: Option<crate::resolver::HostResolver>,
    pub buffer_size: usize,
    pub reconnect_interval: Duration,
    pub max_reconnect_tries: Option<u64>,
    pub reconnect_max_interval: Duration,
    pub connect_timeout: Duration,
    pub reconnect_notify: Option<mpsc::Sender<InterfaceId>>,
    /// Told of every connect, the first one too: the node then tells the peer
    /// which client this is, and the peer keeps the paths behind it (a
    /// tunnel), as for [`super::tcp::TcpClientConfig::tunnel_notify`].
    pub tunnel_notify: Option<mpsc::Sender<InterfaceId>>,
    pub outbound_socket_hook: Option<crate::socket_hook::OutboundSocketHook>,
    pub liveness: TcpLiveness,
    /// The framing this client asks for; it names it in the handshake.
    pub framing: WsFraming,
    /// The MTU links over it are offered, as a TCP client's (leviculum#81).
    pub hw_mtu: u32,
}

/// Spawn a WebSocket client that dials in the background and redials when
/// the connection ends, as [`super::tcp::spawn_tcp_client_with_reconnect`]
/// does: the handle is returned at once, and its channels live across
/// reconnects.
pub(crate) fn spawn_ws_client_with_reconnect(config: WsClientConfig) -> InterfaceHandle {
    let (incoming_tx, incoming_rx) = mpsc::channel(config.buffer_size);
    let (outgoing_tx, outgoing_rx) = mpsc::channel(config.buffer_size);
    let counters = Arc::new(InterfaceCounters::new());
    counters.set_online(false);
    let ready = ReadySignal::new();
    let info = interface_info(config.id, config.name.clone(), config.hw_mtu);
    let task_counters = Arc::clone(&counters);
    let task_ready = Arc::clone(&ready);
    tokio::spawn(ws_client_reconnect_loop(
        config,
        incoming_tx,
        outgoing_rx,
        task_counters,
        task_ready,
    ));
    InterfaceHandle {
        next_tag: None,
        egress: Default::default(),
        info,
        incoming: incoming_rx,
        outgoing: outgoing_tx,
        counters,
        credit: None,
        ready,
        teardown: None,
    }
}

/// One dial: resolve afresh, TCP to the first address that answers, then the
/// opening handshake (with TLS for `wss://`).
async fn ws_dial(
    config: &WsClientConfig,
    connector: &tokio_tungstenite::Connector,
) -> io::Result<(WebSocketStream<MaybeTlsStream<TcpStream>>, SocketAddr)> {
    let target = &config.target;
    let host = target.host.trim_start_matches('[').trim_end_matches(']');
    let addrs = tokio::time::timeout(
        config.connect_timeout,
        crate::resolver::resolve(config.resolver.as_ref(), host, target.port),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "lookup timed out"))??;
    let mut last = None;
    let mut connected = None;
    for addr in addrs {
        match tokio::time::timeout(
            config.connect_timeout,
            crate::socket_hook::connect_hooked(addr, config.outbound_socket_hook.as_ref()),
        )
        .await
        {
            Ok(Ok(stream)) => {
                connected = Some((stream, addr));
                break;
            }
            Ok(Err(e)) => last = Some(e),
            Err(_) => {
                last = Some(io::Error::new(
                    io::ErrorKind::TimedOut,
                    "connect attempt timed out",
                ))
            }
        }
    }
    let Some((stream, addr)) = connected else {
        return Err(last.unwrap_or_else(|| io::Error::other(format!("no addresses for {target}"))));
    };
    stream.set_nodelay(true).ok();
    apply_liveness_options(&stream, &config.liveness).ok();
    let mut request =
        tokio_tungstenite::tungstenite::client::IntoClientRequest::into_client_request(
            target.url(),
        )
        .map_err(io::Error::other)?;
    if let Ok(value) = config.framing.subprotocol().parse() {
        request
            .headers_mut()
            .insert("Sec-WebSocket-Protocol", value);
    }
    let (ws, _response) = tokio::time::timeout(
        WS_HANDSHAKE_TIMEOUT,
        tokio_tungstenite::client_async_tls_with_config(
            request,
            stream,
            Some(ws_config(config.hw_mtu)),
            Some(connector.clone()),
        ),
    )
    .await
    .map_err(|_| io::Error::new(io::ErrorKind::TimedOut, "handshake timed out"))?
    .map_err(io::Error::other)?;
    Ok((ws, addr))
}

async fn ws_client_reconnect_loop(
    config: WsClientConfig,
    incoming_tx: mpsc::Sender<IncomingPacket>,
    outgoing_rx: mpsc::Receiver<OutgoingPacket>,
    counters: Arc<InterfaceCounters>,
    ready: Arc<ReadySignal>,
) {
    let name = config.name.clone();
    let connector = if config.target.tls {
        match tls_connector() {
            Ok(c) => c,
            Err(e) => {
                tracing::error!("{}: TLS setup failed: {}", name, e);
                return;
            }
        }
    } else {
        tokio_tungstenite::Connector::Plain
    };
    let mut attempt = 0u64;
    let mut stood: Option<Duration> = None;
    let mut has_connected_before = false;
    let mut outbox = Outbox::new(outgoing_rx);
    counters.enable_reconnect();
    loop {
        counters.set_online(false);
        match ws_dial(&config, &connector).await {
            Ok((ws, addr)) => {
                let is_reconnect = has_connected_before;
                has_connected_before = true;
                attempt = 0;
                ready.signal_ready();
                counters.set_online(true);
                counters.remote.set(addr);
                tracing::info!("{}: connected to {} ({})", name, config.target, addr);
                if is_reconnect {
                    if let Some(ref notify) = config.reconnect_notify {
                        let _ = notify.try_send(config.id);
                    }
                }
                if let Some(ref notify) = config.tunnel_notify {
                    let _ = notify.try_send(config.id);
                }
                let served = std::time::Instant::now();
                let end = ws_interface_task(
                    name.clone(),
                    ws,
                    incoming_tx.clone(),
                    &mut outbox,
                    Arc::clone(&counters),
                    true,
                    None,
                    None,
                    config.framing,
                    config.hw_mtu,
                )
                .await;
                stood = Some(served.elapsed());
                match end {
                    ServeEnd::Lost => tracing::warn!("{}: connection lost, will reconnect", name),
                    ServeEnd::Kicked => {
                        tracing::info!("{}: reconnecting now (host request)", name);
                        if incoming_tx.is_closed() {
                            return;
                        }
                        continue;
                    }
                }
            }
            Err(e) => {
                if should_log_failure(attempt + 1) {
                    tracing::warn!(
                        "{}: connect to {} failed: {} (attempt {})",
                        name,
                        config.target,
                        e,
                        attempt + 1
                    );
                }
            }
        }
        attempt += 1;
        if let Some(max) = config.max_reconnect_tries {
            if attempt >= max {
                tracing::error!("{}: max reconnect attempts ({}) reached", name, max);
                return;
            }
        }
        if incoming_tx.is_closed() {
            return;
        }
        let delay = reconnect_delay(
            &name,
            attempt,
            stood,
            config.reconnect_interval,
            config.reconnect_max_interval,
        );
        tokio::select! {
            _ = tokio::time::sleep(delay) => {}
            _ = counters.reconnect_kicked() => attempt = 0,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn a_target_renders_its_url() {
        assert_eq!(
            WsTarget::new("example.org", 443, "/rns", true).url(),
            "wss://example.org:443/rns"
        );
        assert_eq!(
            WsTarget::new("::1", 8080, "mesh", false).url(),
            "ws://[::1]:8080/mesh"
        );
        assert_eq!(
            WsTarget::new("[::1]", 80, "/", false).url(),
            "ws://[::1]:80/"
        );
    }

    #[test]
    fn a_url_parses_into_a_target() {
        let t = |u| WsTarget::parse_url(u).expect(u);
        assert_eq!(
            t("wss://mesh.example.org/rns"),
            WsTarget::new("mesh.example.org", 443, "/rns", true)
        );
        assert_eq!(
            t("ws://127.0.0.1:8765"),
            WsTarget::new("127.0.0.1", 8765, "/", false)
        );
        assert_eq!(
            t("ws://[::1]:9/a/b?x=1"),
            WsTarget::new("::1", 9, "/a/b?x=1", false)
        );
        assert_eq!(
            t("wss://[2001:db8::1]"),
            WsTarget::new("2001:db8::1", 443, "/", true)
        );
        assert_eq!(t("ws://h?q"), WsTarget::new("h", 80, "/?q", false));
        for bad in [
            "http://h/",
            "ws://",
            "ws://h:port/",
            "ws://[::1/",
            "ws://u@h/",
        ] {
            assert!(WsTarget::parse_url(bad).is_err(), "{bad}");
        }
    }

    #[test]
    fn the_server_picks_the_first_subprotocol_it_knows() {
        assert_eq!(pick_framing(None), None);
        assert_eq!(pick_framing(Some("chat, other")), None);
        assert_eq!(pick_framing(Some("rns.hdlc")), Some(WsFraming::Hdlc));
        assert_eq!(
            pick_framing(Some("x, rns.raw, rns.hdlc")),
            Some(WsFraming::Raw)
        );
        assert_eq!(WsFraming::from_config("HDLC"), Some(WsFraming::Hdlc));
        assert_eq!(WsFraming::from_config("kiss"), None);
    }

    impl OnTcp for tokio::io::DuplexStream {
        fn tcp(&self) -> Option<&TcpStream> {
            None
        }
    }

    /// One end of a connection over `io`: its task, what goes in, and what
    /// comes out.
    async fn end(
        io: tokio::io::DuplexStream,
        role: tokio_tungstenite::tungstenite::protocol::Role,
        framing: WsFraming,
        hw_mtu: u32,
    ) -> (mpsc::Sender<OutgoingPacket>, mpsc::Receiver<IncomingPacket>) {
        let counters = Arc::new(InterfaceCounters::new());
        end_that_counts(io, role, framing, hw_mtu, &counters).await
    }

    async fn end_that_counts(
        io: impl AsyncRead + AsyncWrite + Unpin + Send + OnTcp + 'static,
        role: tokio_tungstenite::tungstenite::protocol::Role,
        framing: WsFraming,
        hw_mtu: u32,
        counters: &Arc<InterfaceCounters>,
    ) -> (mpsc::Sender<OutgoingPacket>, mpsc::Receiver<IncomingPacket>) {
        let ws = WebSocketStream::from_raw_socket(io, role, Some(ws_config(hw_mtu))).await;
        let (in_tx, in_rx) = mpsc::channel(1_000);
        let (out_tx, out_rx) = mpsc::channel(1_000);
        let counters = Arc::clone(counters);
        tokio::spawn(async move {
            let mut outbox = Outbox::new(out_rx);
            ws_interface_task(
                "test".into(),
                ws,
                in_tx,
                &mut outbox,
                counters,
                false,
                None,
                None,
                framing,
                hw_mtu,
            )
            .await;
        });
        (out_tx, in_rx)
    }

    /// What waits in the WebSocket or its connection's socket has not left. What need
    /// not wait there has.
    #[cfg(any(target_os = "linux", target_os = "android"))]
    #[tokio::test]
    async fn what_waits_for_the_window_has_not_left() {
        use super::super::unsent::tests::{
            connected, what_has_left_has_come, what_leaves_later_is_seen,
            what_need_not_wait_has_a_place, LEN,
        };
        use tokio_tungstenite::tungstenite::protocol::Role;
        for framing in [WsFraming::Raw, WsFraming::Hdlc] {
            for what in ["waits", "waits in the system", "need not wait"] {
                let (ours, theirs) = connected().await;
                let counters = Arc::new(InterfaceCounters::new());
                let end = end_that_counts(ours, Role::Client, framing, 16_384, &counters).await;
                match what {
                    // One write's worth may be missing, for the WebSocket says only
                    // when all of it is written.
                    "waits" => {
                        let short_by = WRITE_BUFFER_LEN + LEN;
                        what_has_left_has_come(&counters, &end.0, theirs, short_by).await;
                    }
                    "waits in the system" => {
                        what_leaves_later_is_seen(&counters, &end.0, theirs).await;
                    }
                    _ => what_need_not_wait_has_a_place(&counters, &end.0, theirs).await,
                }
            }
        }
    }

    /// Both ends have much more to send than the connection holds, before
    /// either has read a byte. An end that waits for its write to get
    /// through waits for the other to read, which waits for its own.
    #[tokio::test]
    async fn two_ends_that_send_hard_do_not_wait_for_each_other() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const PACKETS: usize = 300;
        for framing in [WsFraming::Raw, WsFraming::Hdlc] {
            let (a, b) = tokio::io::duplex(16 * 1024);
            let mut ends = [
                end(a, Role::Client, framing, 16_384).await,
                end(b, Role::Server, framing, 16_384).await,
            ];
            let packet = |n: usize| -> Arc<[u8]> { vec![(n % 251) as u8; 8_000 + n].into() };
            for n in 0..PACKETS {
                for (out, _) in &ends {
                    out.try_send(OutgoingPacket {
                        data: packet(n),
                        ..Default::default()
                    })
                    .expect("room in the queue");
                }
            }
            for (_, received) in &mut ends {
                for n in 0..PACKETS {
                    let got = tokio::time::timeout(Duration::from_secs(10), received.recv()).await;
                    let got = got.unwrap_or_else(|_| panic!("{framing:?}: stuck at packet {n}"));
                    assert_eq!(got.expect("the connection lives").data, *packet(n));
                }
            }
        }
    }

    /// A connection that ends with packets waiting: the next one sends what it
    /// had not begun with, in order, to the last.
    #[tokio::test]
    async fn what_a_lost_connection_did_not_send_goes_over_the_next() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const PACKETS: u16 = 200;
        let (out_tx, out_rx) = mpsc::channel(1_000);
        for n in 0..PACKETS {
            let mut data = vec![0; 8_000];
            data[..2].copy_from_slice(&n.to_be_bytes());
            out_tx
                .try_send(OutgoingPacket {
                    data: data.into(),
                    ..Default::default()
                })
                .expect("room in the queue");
        }
        let mut outbox = Outbox::new(out_rx);
        let (in_tx, _in_rx) = mpsc::channel(1);
        let limits = Some(ws_config(16_384));

        // The first peer takes nothing, and goes.
        let (ours, theirs) = tokio::io::duplex(4 * 1024);
        let ws = WebSocketStream::from_raw_socket(ours, Role::Client, limits).await;
        let (_, end) = tokio::join!(
            async {
                tokio::time::sleep(Duration::from_millis(100)).await;
                drop(theirs);
            },
            ws_interface_task(
                "first".into(),
                ws,
                in_tx.clone(),
                &mut outbox,
                Arc::new(InterfaceCounters::new()),
                true,
                None,
                None,
                WsFraming::Raw,
                16_384,
            )
        );
        assert!(matches!(end, ServeEnd::Lost));

        let (ours, theirs) = tokio::io::duplex(1024 * 1024);
        let ws = WebSocketStream::from_raw_socket(ours, Role::Client, limits).await;
        let mut peer = WebSocketStream::from_raw_socket(theirs, Role::Server, limits).await;
        drop(out_tx);
        let mut got = Vec::new();
        let (_, _) = tokio::join!(
            async {
                while let Some(Ok(message)) = peer.next().await {
                    if let Message::Binary(data) = message {
                        got.push(u16::from_be_bytes([data[0], data[1]]));
                    }
                }
            },
            ws_interface_task(
                "second".into(),
                ws,
                in_tx,
                &mut outbox,
                Arc::new(InterfaceCounters::new()),
                true,
                None,
                None,
                WsFraming::Raw,
                16_384,
            )
        );
        // What the first had handed over is lost with it: one write's worth.
        let first = PACKETS - got.len() as u16;
        assert!(first <= 9, "the first connection took {first} with it");
        assert_eq!(got, (first..PACKETS).collect::<Vec<_>>());
    }

    /// An `rns.hdlc` peer before 0.35.0+ciris.8 takes no message over 64 KiB,
    /// however much this end has to send.
    #[tokio::test]
    async fn an_hdlc_message_is_no_longer_than_an_older_peer_takes() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const PACKETS: usize = 40;
        let (a, b) = tokio::io::duplex(1024 * 1024);
        let (out, _in) = end(a, Role::Client, WsFraming::Hdlc, 16_384).await;
        // Every byte is escaped: a frame is twice its packet.
        for _ in 0..PACKETS {
            out.try_send(OutgoingPacket {
                data: vec![0x7E; 16_384].into(),
                ..Default::default()
            })
            .expect("room in the queue");
        }
        drop(out);
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
        let mut deframer = deframer(16_384);
        let (mut longest, mut packets) = (0, 0);
        while let Some(Ok(message)) = peer.next().await {
            if let Message::Binary(data) = message {
                longest = longest.max(data.len());
                packets += deframer
                    .process(&data)
                    .iter()
                    .filter(|r| matches!(r, DeframeResult::Frame(f) if f.len() == 16_384))
                    .count();
            }
        }
        assert_eq!(packets, PACKETS);
        assert!(longest <= 65_536, "{longest} bytes in one message");
    }

    /// An end whose writes never have to wait still reads at the pace it is
    /// sent to.
    #[tokio::test]
    async fn an_end_that_sends_hard_reads_as_much_as_it_writes() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const TOTAL: usize = 4_000_000;
        const PACKET: usize = 1_000;
        let (a, b) = tokio::io::duplex(2 * TOTAL);
        let limits = Some(ws_config(16_384));
        let mut ours = Conn::new(WebSocketStream::from_raw_socket(a, Role::Client, limits).await);
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, limits).await;
        for _ in 0..TOTAL / PACKET {
            let packet = Message::Binary(vec![1; PACKET].into());
            peer.send(packet).await.expect("room in the connection");
        }
        let (_out, out_rx) = mpsc::channel(1);
        let mut outbox = Outbox::new(out_rx);
        let counters = InterfaceCounters::new();
        let mut read = 0;
        while (counters.tx_bytes.load(Ordering::Relaxed) as usize) < TOTAL {
            outbox.taken.extend((0..64).map(|_| OutgoingPacket {
                data: vec![2; PACKET].into(),
                ..Default::default()
            }));
            ours.send_packets(&mut outbox, WsFraming::Raw, &counters)
                .expect("handed over");
            loop {
                match ours.go_on(true).await {
                    Io::Written(done) => break done.expect("room in the connection"),
                    Io::Read(Some(Ok(message))) => read += message.len(),
                    Io::Read(other) => panic!("{other:?}"),
                }
            }
            // Now and then the runtime makes it yield, and what it was behind
            // by is forgotten: twice as far behind is the most.
            let wrote = counters.tx_bytes.load(Ordering::Relaxed) as usize;
            assert!(
                read + 2 * WRITE_AHEAD + 64 * PACKET >= wrote,
                "read {read} of {wrote}"
            );
        }
    }

    /// +ciris: what is too short for a packet goes no further, and a peer that
    /// sends nothing else has not spoken.
    #[tokio::test]
    async fn a_message_too_short_for_a_packet_says_nothing() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let (tx, mut rx) = mpsc::channel::<InterfaceHandle>(4);
        spawn_ws_server(WsServerConfig {
            bind_addr: addr,
            prebound: Some(listener),
            section: "Server".to_string(),
            next_id: Arc::new(AtomicUsize::new(0)),
            new_interface_tx: tx,
            buffer_size: 4,
            ifac: None,
            mode: leviculum_core::traits::InterfaceMode::default(),
            transit: true,
            ingress_control: false,
            listener_id: 99,
            inventory: crate::interfaces::inventory::InterfaceInventory::shared(),
            announce_rate: (None, None, None),
            admission: AdmissionConfig {
                silent_timeout: Duration::from_secs(1),
                ..Default::default()
            },
            liveness: TcpLiveness::default(),
            hw_mtu: TCP_HW_MTU,
            guard: Guard::quiet(),
        })
        .unwrap();
        let url = format!("ws://{addr}/");
        let (mut peer, _) = tokio_tungstenite::connect_async(url).await.unwrap();
        let mut accepted = rx.recv().await.expect("the server takes the connection");
        for len in 0..HEADER_MINSIZE {
            let message = Message::Binary(vec![0x42; len].into());
            peer.send(message).await.unwrap();
        }
        // The end of the interface, with nothing before it.
        let first = tokio::time::timeout(Duration::from_secs(10), accepted.incoming.recv());
        let first = first
            .await
            .expect("a connection that says nothing is closed");
        assert!(first.is_none(), "{} bytes", first.unwrap().data.len());
    }

    /// +ciris: a peer that sends pings and reads none of the answers fills a
    /// buffer, not the memory, and the connection serves on once it reads.
    #[tokio::test]
    async fn answers_nobody_reads_do_not_pile_up() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const PINGS: usize = 40_000;
        const PING: usize = 125;
        const PIPE: usize = 16 * 1024;
        let (a, b) = tokio::io::duplex(PIPE);
        let (out, _in) = end(a, Role::Server, WsFraming::Raw, 500).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        for sent in 0..PINGS {
            if sent == PINGS / 2 {
                // As large as they come, so it needs the room the answers
                // take, and it has to wait for it.
                out.try_send(OutgoingPacket {
                    data: vec![9; 500].into(),
                    ..Default::default()
                })
                .expect("room in the queue");
            }
            let ping = Message::Ping(vec![7; PING].into());
            peer.send(ping).await.expect("the other end reads on");
        }
        let mut answers = 0;
        loop {
            let next = tokio::time::timeout(Duration::from_secs(10), peer.next()).await;
            match next.expect("the packet comes behind the answers") {
                Some(Ok(Message::Pong(_))) => answers += 1,
                Some(Ok(Message::Binary(_))) => break,
                other => panic!("{other:?}"),
            }
        }
        // And what was on its way in both directions, or read and not looked at
        // yet when the other end gave its thread away.
        let limit = ws_config(500).max_write_buffer_size + 3 * PIPE;
        assert!(answers > 0 && answers * PING <= limit, "{answers} answers");
    }

    /// +ciris (leviculum#48): a flood that is read and thrown away takes turns with
    /// whatever else runs on the thread, as on TCP.
    #[tokio::test]
    async fn a_flood_leaves_the_thread_to_others() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        const ALL: usize = 32 << 20;
        let mut frames = Vec::new();
        while frames.len() < 8 << 10 {
            append_frame(&[0x42; HEADER_MINSIZE - 1], &mut frames);
        }
        let (a, b) = tokio::io::duplex(ALL + (ALL >> 4));
        let mut stranger = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        let message = Message::Binary(frames.into());
        let mut sent = 0;
        while sent < ALL {
            sent += message.len();
            stranger.send(message.clone()).await.unwrap();
        }
        let counters = Arc::new(InterfaceCounters::new());
        let (hdlc, mtu) = (WsFraming::Hdlc, TCP_HW_MTU);
        let _end = end_that_counts(a, Role::Server, hdlc, mtu, &counters).await;
        let (mut read, mut most) = (0, 0);
        while read < sent as u64 {
            tokio::task::yield_now().await;
            let now = counters.rx_bytes.load(Ordering::Relaxed);
            most = most.max(now - read);
            read = now;
        }
        assert!(most < 2 << 20, "{most} bytes in one go");
    }

    /// The peer that closes gets its answer: without one it sees the
    /// connection as lost, and not as closed. The WebSocket layer sends the
    /// answer with the next read, and there is none.
    #[tokio::test]
    async fn a_close_is_answered() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        for before in [0, 20] {
            let (a, b) = tokio::io::duplex(64 * 1024);
            let mut peer = WebSocketStream::from_raw_socket(b, Role::Server, None).await;
            for _ in 0..before {
                let packet = Message::Binary(vec![1; 100].into());
                peer.feed(packet).await.expect("room in the connection");
            }
            peer.close(None).await.expect("the close goes out");
            let (_out, _in) = end(a, Role::Client, WsFraming::Raw, 16_384).await;
            let answer = tokio::time::timeout(Duration::from_secs(5), peer.next()).await;
            assert!(
                matches!(answer, Ok(Some(Ok(Message::Close(_))))),
                "{answer:?} after {before} packets"
            );
        }
    }

    /// What a peer did wrong reaches it although it goes on sending: a
    /// connection closed with data unread is reset, on some systems before the
    /// peer has read the reason.
    #[tokio::test]
    async fn a_peer_that_sends_text_is_told_why_and_not_cut_off() {
        use tokio_tungstenite::tungstenite::protocol::Role;
        let (a, b) = tokio::io::duplex(64 * 1024);
        let (_out, _in) = end(a, Role::Server, WsFraming::Raw, 16_384).await;
        let mut peer = WebSocketStream::from_raw_socket(b, Role::Client, None).await;
        peer.send(Message::Text("hello".into())).await.unwrap();
        for _ in 0..200 {
            let packet = Message::Binary(vec![1; 10_000].into());
            peer.send(packet).await.expect("the other end reads on");
        }
        let answer = tokio::time::timeout(Duration::from_secs(5), peer.next()).await;
        match answer {
            Ok(Some(Ok(Message::Close(Some(frame))))) => {
                assert_eq!(frame.code, CloseCode::Unsupported)
            }
            other => panic!("{other:?}"),
        }
    }

    #[test]
    fn the_tls_connector_builds_on_ring_with_the_webpki_roots() {
        assert!(matches!(
            tls_connector().expect("connector"),
            tokio_tungstenite::Connector::Rustls(_)
        ));
    }
}
