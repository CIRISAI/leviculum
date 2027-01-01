//! What the system has not sent yet of what a TCP connection was given (+ciris).
//!
//! A connection sends no more at a time than its window lets it, and its socket
//! keeps the rest. Whoever finds out what the uplink takes ([`crate::egress`])
//! goes by when a packet left, and not by when it was written.

use std::time::Duration;

use tokio::net::TcpStream;

use super::InterfaceCounters;

/// What is held back is looked at again after this, if nothing happens before.
const AGAIN: Duration = Duration::from_millis(1);

/// Looks after what an interface has written to one connection.
pub(super) struct Unsent<'a> {
    counters: &'a InterfaceCounters,
    holds: bool,
}

impl<'a> Unsent<'a> {
    pub(super) fn new(counters: &'a InterfaceCounters) -> Self {
        counters.given.connects();
        Unsent {
            counters,
            holds: false,
        }
    }

    /// See what has left through `socket` by now. `unwritten`: how many bytes of
    /// what the interface took it has not been given yet.
    pub(super) fn look(&mut self, socket: &impl OnTcp, unwritten: impl FnOnce() -> usize) {
        let unsent = || unwritten() + socket.tcp().map_or(0, unsent);
        self.holds = self.counters.given.has_sent(unsent);
    }

    /// Resolves when it is time to look again. Never, if nothing is held back.
    pub(super) async fn again(&self) {
        match self.holds {
            true => tokio::time::sleep(AGAIN).await,
            false => std::future::pending().await,
        }
    }
}

/// Something that runs on a TCP connection.
pub(super) trait OnTcp {
    fn tcp(&self) -> Option<&TcpStream>;
}

impl OnTcp for TcpStream {
    fn tcp(&self) -> Option<&TcpStream> {
        Some(self)
    }
}

/// How many bytes `socket` was given and has not sent once.
#[cfg(any(target_os = "linux", target_os = "android"))]
fn unsent(socket: &TcpStream) -> usize {
    use std::os::fd::AsRawFd;

    /// Of `linux/sockios.h`.
    const SIOCOUTQNSD: u32 = 0x894B;
    let mut bytes: libc::c_int = 0;
    // SAFETY: the descriptor is open while the socket is borrowed, and the call
    // writes one int.
    let done = unsafe { libc::ioctl(socket.as_raw_fd(), SIOCOUTQNSD as _, &mut bytes) };
    match done {
        0 => bytes.max(0) as usize,
        _ => 0,
    }
}

/// Nobody says it here, so what is written counts as sent.
#[cfg(not(any(target_os = "linux", target_os = "android")))]
fn unsent(_: &TcpStream) -> usize {
    0
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(super) mod tests {
    use std::os::fd::AsRawFd;

    use tokio::io::AsyncReadExt;
    use tokio::net::TcpListener;
    use tokio::sync::mpsc;

    use super::super::tcp::{spawn_tcp_interface_from_stream, TCP_HW_MTU};
    use super::super::{InterfaceHandle, OutgoingPacket};
    use super::*;
    use crate::egress::{Desk, Given, Told};
    use leviculum_core::transport::InterfaceId;

    /// More than the system takes at both ends for a peer that reads nothing.
    const PACKETS: usize = 300;
    /// An interface takes more of them at a time than it writes at once.
    pub(crate) const LEN: usize = 8_000;

    /// The two ends of a new connection. Of what the first one is given the system
    /// keeps less than that has to send, so that some waits before it as well.
    pub(crate) async fn connected() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let (ours, theirs) = tokio::join!(TcpStream::connect(addr), listener.accept());
        let (ours, theirs) = (ours.unwrap(), theirs.unwrap().0);
        ours.set_nodelay(true).unwrap();
        let system = |of| socket2::SockRef::from(of);
        system(&ours).set_send_buffer_size(32 * 1024).unwrap();
        system(&theirs).set_recv_buffer_size(200 * 1024).unwrap();
        (ours, theirs)
    }

    fn packet() -> OutgoingPacket {
        OutgoingPacket {
            data: vec![2; LEN].into(),
            ..Default::default()
        }
    }

    /// How many bytes have come that nobody has read.
    fn has_come(peer: &TcpStream) -> u64 {
        let mut bytes: libc::c_int = 0;
        // SAFETY: the descriptor is open, and the call writes one int.
        let done = unsafe { libc::ioctl(peer.as_raw_fd(), libc::FIONREAD, &mut bytes) };
        assert_eq!(done, 0);
        bytes as u64
    }

    /// An interface has much to send to `peer`, who reads nothing for now and then
    /// all. No more has left at any time than has come there, and in the end all has.
    /// `short_by`: of so much it may not be known.
    pub(crate) async fn what_has_left_has_come(
        counters: &InterfaceCounters,
        outgoing: &mpsc::Sender<OutgoingPacket>,
        peer: TcpStream,
        short_by: usize,
    ) {
        let given = &counters.given;
        for _ in 0..PACKETS {
            given.is_given(outgoing, packet(), None);
        }
        let (mut last, mut since) = ((0, 0), std::time::Instant::now());
        while since.elapsed() < Duration::from_millis(100) {
            let counted = given.counted();
            let come = has_come(&peer);
            assert!(counted.0 <= come, "{counted:?} of {come}");
            if counted != last {
                (last, since) = (counted, std::time::Instant::now());
            }
            tokio::task::yield_now().await;
        }
        // It stands. What the peer has is what has left.
        let (left, held) = last;
        let come = has_come(&peer);
        assert!(
            left + (short_by as u64) > come * 99 / 100,
            "{left} of {come}"
        );
        assert!(left > 0 && held > 0, "{last:?}");

        all_leaves(given, (PACKETS * LEN) as u64, peer).await;
    }

    /// `peer` reads on until all of these bytes have left.
    async fn all_leaves(given: &Given, all: u64, mut peer: TcpStream) {
        let mut some = vec![0; 64 * 1024];
        let reads = async {
            while given.counted() != (all, 0) {
                tokio::select! {
                    read = peer.read(&mut some) => assert!(read.unwrap() > 0),
                    _ = tokio::time::sleep(Duration::from_millis(1)) => {}
                }
            }
        };
        let done = tokio::time::timeout(Duration::from_secs(5), reads).await;
        assert!(done.is_ok(), "{:?} of {all}", given.counted());
    }

    /// The window of `peer` is full, and the system has all that the interface was given.
    /// When the window opens nothing happens at the interface, which sees what leaves
    /// then all the same.
    pub(crate) async fn what_leaves_later_is_seen(
        counters: &InterfaceCounters,
        outgoing: &mpsc::Sender<OutgoingPacket>,
        peer: TcpStream,
    ) {
        let (given, mut all) = (&counters.given, 0);
        loop {
            given.is_given(outgoing, packet(), None);
            all += LEN as u64;
            let leaves = async {
                while given.counted() != (all, 0) {
                    tokio::task::yield_now().await;
                }
            };
            // The system may have no room for it until the peer's has acknowledged what
            // came before, and that takes 40 ms at the most.
            if tokio::time::timeout(Duration::from_millis(100), leaves)
                .await
                .is_err()
            {
                break;
            }
        }
        all_leaves(given, all, peer).await;
    }

    /// `peer` reads at once whatever comes. So nothing that an interface is given
    /// has to wait, and whoever asked hears of the place of each packet.
    pub(crate) async fn what_need_not_wait_has_a_place(
        counters: &InterfaceCounters,
        outgoing: &mpsc::Sender<OutgoingPacket>,
        mut peer: TcpStream,
    ) {
        let desk = Desk::new(Default::default());
        let mut told = Told::default();
        let mut some = vec![0; 2 * LEN];
        for number in 0..100 {
            let asks = Some((&desk, number));
            counters.given.is_given(outgoing, packet(), asks);
            let mut come = 0;
            while come < LEN {
                come += peer.read(&mut some).await.unwrap();
            }
            while counters.given.counted() != ((number + 1) * LEN as u64, 0) {
                tokio::task::yield_now().await;
            }
            desk.take(&mut told);
            let place = (number, number * LEN as u64);
            assert_eq!(told.placed.last(), Some(&place));
        }
        assert_eq!(told.placed.len(), 100);
    }

    fn end(stream: TcpStream) -> InterfaceHandle {
        let (id, name) = (InterfaceId(0), "unsent".to_string());
        spawn_tcp_interface_from_stream(id, name, stream, PACKETS, None, None, TCP_HW_MTU)
    }

    /// The window of a connection is full before long if the peer reads nothing, and
    /// what the system keeps has not left.
    #[tokio::test]
    async fn what_the_system_keeps_has_not_left() {
        let (ours, theirs) = connected().await;
        let end = end(ours);
        what_has_left_has_come(&end.counters, &end.outgoing, theirs, LEN).await;
    }

    #[tokio::test]
    async fn what_the_system_sends_later_is_seen() {
        let (ours, theirs) = connected().await;
        let end = end(ours);
        what_leaves_later_is_seen(&end.counters, &end.outgoing, theirs).await;
    }

    #[tokio::test]
    async fn what_the_system_sends_at_once_has_a_place() {
        let (ours, theirs) = connected().await;
        let end = end(ours);
        what_need_not_wait_has_a_place(&end.counters, &end.outgoing, theirs).await;
    }
}
