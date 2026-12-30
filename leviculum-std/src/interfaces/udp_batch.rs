//! Many datagrams per system call on one UDP socket (+ciris).
//!
//! A direct link at gigabit speed is 100 000 datagrams a second or more, and
//! one system call each is most of its cost. Linux takes a run of equal-sized
//! datagrams for one destination in one `sendmsg` (`UDP_SEGMENT`, 4.18) and
//! hands a run received from one source over in one `recvmsg` (`UDP_GRO`,
//! 5.0). What travels is the same datagrams, so the far end needs nothing of
//! this.
//!
//! Everywhere else, and wherever the kernel or the route refuses it, the same
//! calls send and receive one datagram at a time. No option is set on the
//! socket but the receive one: the don't-fragment setting belongs to the MTU
//! probe (`direct_link::pmtu`) and is not touched here.

use std::cell::RefCell;
use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

/// Anything UDP can carry.
const DATAGRAM_MAX: usize = 65_535;

/// The most datagrams one call sends: the kernel's own bound
/// (`UDP_MAX_SEGMENTS`).
const RUN_MAX: usize = 64;
/// And the most bytes: one IPv4 datagram's payload.
const RUN_BYTES: usize = 65_507;

thread_local! {
    /// The buffer every socket of this thread receives into. Nothing stays in
    /// it: a datagram is handed on before the next is read. One per thread
    /// instead of one per socket is 64 KB instead of 64 KB per peer.
    static SCRATCH: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// What a socket is asked to hold of what came and is not read yet. A picture of
/// a 4K call is a thousand packets in a few hundredths of a second. What systems
/// give by themselves is 64 KB (Windows) to 786 KB (macOS): on the first a reader
/// that is away for 4 ms loses some.
pub(super) const SOCKET_BUFFER: usize = 4 << 20;

/// Ask for [`SOCKET_BUFFER`] for what comes. A system may give less, and a path
/// works with less. What goes out keeps the system's own size: on a narrow line a
/// large buffer is seconds of a picture, and the sound stands behind it.
pub(super) fn enlarge_receive_buffer(socket: &UdpSocket) {
    let asked = socket2::SockRef::from(socket).set_recv_buffer_size(SOCKET_BUFFER);
    if let Err(e) = asked {
        tracing::debug!("a UDP socket keeps its buffer: {e}");
    }
}

/// Ask for runs of received datagrams, where the kernel has them. A refusal
/// leaves the socket receiving them one at a time.
pub(crate) fn receive_runs(socket: &UdpSocket) {
    sys::receive_runs(socket);
}

/// Read what one call returns, handing `each` every datagram in it with its
/// source, in arrival order. `WouldBlock` when there is nothing: await
/// `readable()` then.
pub(crate) fn try_recv(
    socket: &UdpSocket,
    mut each: impl FnMut(&[u8], SocketAddr),
) -> io::Result<()> {
    SCRATCH.with_borrow_mut(|buf| {
        buf.resize(DATAGRAM_MAX, 0);
        let (len, segment, from) = sys::try_recv(socket, buf)?;
        let run = &buf[..len];
        match segment {
            // An empty datagram is one too; `chunks` would yield none.
            Some(segment) if len > 0 => run.chunks(segment).for_each(|d| each(d, from)),
            _ => each(run, from),
        }
        Ok(())
    })
}

/// +ciris (leviculum#48): how long what came is read in one go, before what goes
/// out has its turn, and whoever else runs on this thread. As long as the event
/// loop works in one go: a flood is faster than a task that has less of a thread
/// than that.
pub(super) const TURN: Duration = Duration::from_micros(200);

/// [`try_recv`] for so long, or until there is nothing. Whether there may be more:
/// then somebody else should have the thread first (`yield_now`).
pub(crate) fn recv_for_a_turn(
    socket: &UdpSocket,
    mut each: impl FnMut(&[u8], SocketAddr),
) -> io::Result<bool> {
    let began = Instant::now();
    loop {
        match try_recv(socket, &mut each) {
            Ok(()) if began.elapsed() < TURN => {}
            Ok(()) => return Ok(true),
            Err(e) if e.kind() == io::ErrorKind::WouldBlock => return Ok(false),
            Err(e) => return Err(e),
        }
    }
}

/// +ciris: have the kernel say to which of the host's addresses each datagram came,
/// for [`recv_asked`]. Linux and Android do, for a socket on IPv4.
pub(crate) fn say_who_was_asked(socket: &UdpSocket) {
    sys::say_who_was_asked(socket);
}

/// +ciris: one datagram, where it came from, and to which of the host's addresses, if
/// the kernel says that ([`say_who_was_asked`]).
pub(crate) async fn recv_asked(
    socket: &UdpSocket,
    buf: &mut [u8],
) -> io::Result<(usize, SocketAddr, Option<Ipv4Addr>)> {
    sys::recv_asked(socket, buf).await
}

/// +ciris: send from this address of the host. Without one the kernel takes that which
/// it likes best for the way to `to`.
pub(crate) async fn send_as(
    socket: &UdpSocket,
    from: Option<Ipv4Addr>,
    data: &[u8],
    to: SocketAddr,
) -> io::Result<()> {
    match from {
        Some(from) => sys::send_as(socket, from, data, to).await,
        None => socket.send_to(data, to).await.map(drop),
    }
}

/// The sending half's state for one socket: whether runs still work on it.
pub(crate) struct RunSender {
    runs: bool,
}

impl Default for RunSender {
    fn default() -> Self {
        RunSender { runs: sys::RUNS }
    }
}

impl RunSender {
    /// Send `frames` to `to` in order, waiting for the socket as needed.
    /// `sent` hears of every datagram the socket took; one it refused is
    /// gone, as a single `send_to`'s would be, and the ones behind it still
    /// go. Returns the last refusal, for the caller's log.
    pub(crate) async fn send_all<F: AsRef<[u8]>>(
        &mut self,
        socket: &UdpSocket,
        to: SocketAddr,
        frames: &[F],
        mut sent: impl FnMut(usize),
    ) -> Option<io::Error> {
        let mut refused = None;
        let mut rest = frames;
        // How many of the rest go one at a time: a refused run.
        let mut singly = 0;
        while !rest.is_empty() {
            let run = if self.runs && singly == 0 {
                run_len(rest)
            } else {
                1
            };
            if run > 1 {
                match sys::send_run(socket, to, &rest[..run]).await {
                    Ok(()) => {
                        rest[..run].iter().for_each(|f| sent(f.as_ref().len()));
                        rest = &rest[run..];
                    }
                    Err(e) => {
                        // Nothing of the run was sent: these go one at a time.
                        // So does all that follows where it is runs that the
                        // kernel, the route or the device does not take (an
                        // MTU below the datagram's, no checksum offload, an
                        // old kernel). A route that is gone for a moment says
                        // nothing about them.
                        tracing::debug!("a run of datagrams was refused: {e}");
                        singly = run;
                        self.runs = !sys::takes_no_runs(&e);
                    }
                }
                continue;
            }
            match socket.send_to(rest[0].as_ref(), to).await {
                Ok(n) => sent(n),
                Err(e) => refused = Some(e),
            }
            rest = &rest[1..];
            singly = singly.saturating_sub(1);
        }
        refused
    }
}

/// How many of the first frames one call can carry: equal lengths, the last
/// one possibly shorter, within the kernel's bounds.
fn run_len<F: AsRef<[u8]>>(frames: &[F]) -> usize {
    let segment = frames[0].as_ref().len();
    if segment == 0 {
        return 1;
    }
    let most = RUN_MAX.min(RUN_BYTES / segment).max(1);
    let equal = frames
        .iter()
        .take(most)
        .take_while(|f| f.as_ref().len() == segment)
        .count();
    match frames.get(equal) {
        Some(next) if equal < most && (1..segment).contains(&next.as_ref().len()) => equal + 1,
        _ => equal,
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    use std::io;
    use std::mem;
    use std::net::{Ipv4Addr, SocketAddr};
    use std::os::fd::AsRawFd;

    use socket2::{SockAddr, SockAddrStorage};
    use tokio::io::Interest;
    use tokio::net::UdpSocket;

    pub(super) const RUNS: bool = true;

    // include/uapi/linux/udp.h; not in every libc's headers.
    const SOL_UDP: libc::c_int = 17;
    const UDP_SEGMENT: libc::c_int = 103;
    const UDP_GRO: libc::c_int = 104;

    /// Room for one control message, aligned as one has to be.
    #[repr(C)]
    union Control {
        _align: libc::cmsghdr,
        bytes: [u8; 64],
    }

    impl Control {
        const EMPTY: Control = Control { bytes: [0; 64] };
    }

    /// Turn an option on. A refusal (an older kernel) is the plain behaviour.
    fn turn_on(socket: &UdpSocket, level: libc::c_int, option: libc::c_int) {
        let on: libc::c_int = 1;
        // SAFETY: `on` is valid for reads of the length given.
        unsafe {
            libc::setsockopt(
                socket.as_raw_fd(),
                level,
                option,
                (&raw const on).cast(),
                mem::size_of::<libc::c_int>() as libc::socklen_t,
            );
        }
    }

    pub(super) fn receive_runs(socket: &UdpSocket) {
        turn_on(socket, SOL_UDP, UDP_GRO);
    }

    pub(super) fn say_who_was_asked(socket: &UdpSocket) {
        turn_on(socket, libc::IPPROTO_IP, libc::IP_PKTINFO);
    }

    /// One `recvmsg`: the bytes read, the source, and what `beside` finds of what the
    /// kernel put beside them.
    fn receive<T>(
        socket: &UdpSocket,
        buf: &mut [u8],
        beside: impl FnOnce(&libc::msghdr) -> T,
    ) -> io::Result<(usize, SocketAddr, T)> {
        let mut from = SockAddrStorage::zeroed();
        let mut control = Control::EMPTY;
        let mut iov = libc::iovec {
            iov_base: buf.as_mut_ptr().cast(),
            iov_len: buf.len(),
        };
        // SAFETY: all-zero is a valid `msghdr`, padding fields included.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_name = (&raw mut from).cast();
        msg.msg_namelen = from.size_of();
        msg.msg_iov = &raw mut iov;
        msg.msg_iovlen = 1;
        msg.msg_control = (&raw mut control).cast();
        msg.msg_controllen = mem::size_of::<Control>() as _;
        // SAFETY: every pointer in `msg` is to a local or to `buf`, valid
        // for writes of the length given beside it for the whole call.
        let n = unsafe { libc::recvmsg(socket.as_raw_fd(), &raw mut msg, libc::MSG_DONTWAIT) };
        let len = usize::try_from(n).map_err(|_| io::Error::last_os_error())?;
        // SAFETY: the kernel wrote `msg_namelen` bytes of an address.
        let from = unsafe { SockAddr::new(from, msg.msg_namelen) }
            .as_socket()
            .ok_or_else(|| io::Error::from(io::ErrorKind::AddrNotAvailable))?;
        Ok((len, from, beside(&msg)))
    }

    /// The control message of this kind that the kernel put beside a datagram, if it
    /// put one.
    ///
    /// # Safety
    /// The kernel puts a `T` into those of this kind.
    unsafe fn control<T: Copy>(
        msg: &libc::msghdr,
        level: libc::c_int,
        kind: libc::c_int,
    ) -> Option<T> {
        // SAFETY: the kernel set `msg_controllen` to what it wrote, and the
        // two macros stay inside it.
        unsafe {
            let mut at = libc::CMSG_FIRSTHDR(msg);
            while let Some(header) = at.as_ref() {
                if header.cmsg_level == level && header.cmsg_type == kind {
                    return Some(libc::CMSG_DATA(at).cast::<T>().read_unaligned());
                }
                at = libc::CMSG_NXTHDR(msg, at);
            }
        }
        None
    }

    /// One `recvmsg`: the bytes read, the length of each datagram in them
    /// when there are several, and the source.
    pub(super) fn try_recv(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, Option<usize>, SocketAddr)> {
        let segment = |msg: &libc::msghdr| {
            // SAFETY: that is what it holds.
            let segment = unsafe { control::<libc::c_int>(msg, SOL_UDP, UDP_GRO) };
            segment.and_then(|s| usize::try_from(s).ok().filter(|s| *s > 0))
        };
        let (len, from, segment) =
            socket.try_io(Interest::READABLE, || receive(socket, buf, segment))?;
        Ok((len, segment, from))
    }

    pub(super) async fn recv_asked(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<Ipv4Addr>)> {
        let asked = |msg: &libc::msghdr| {
            // SAFETY: that is what it holds.
            let info: Option<libc::in_pktinfo> =
                unsafe { control(msg, libc::IPPROTO_IP, libc::IP_PKTINFO) };
            info.map(|info| Ipv4Addr::from(info.ipi_spec_dst.s_addr.to_ne_bytes()))
        };
        let receive = || receive(socket, buf, asked);
        socket.async_io(Interest::READABLE, receive).await
    }

    pub(super) async fn send_as(
        socket: &UdpSocket,
        from: Ipv4Addr,
        data: &[u8],
        to: SocketAddr,
    ) -> io::Result<()> {
        let address = |s_addr| libc::in_addr { s_addr };
        let info = libc::in_pktinfo {
            ipi_ifindex: 0,
            ipi_spec_dst: address(u32::from_ne_bytes(from.octets())),
            ipi_addr: address(0),
        };
        let beside = (libc::IPPROTO_IP, libc::IP_PKTINFO, info);
        let send = || sendmsg(socket, to, &[data], beside);
        socket.async_io(Interest::WRITABLE, send).await
    }

    /// `frames` in one call: equal lengths, the last one possibly shorter.
    pub(super) async fn send_run<F: AsRef<[u8]>>(
        socket: &UdpSocket,
        to: SocketAddr,
        frames: &[F],
    ) -> io::Result<()> {
        let segment = (SOL_UDP, UDP_SEGMENT, frames[0].as_ref().len() as u16);
        loop {
            socket.writable().await?;
            match socket.try_io(Interest::WRITABLE, || sendmsg(socket, to, frames, segment)) {
                Err(e) if e.kind() == io::ErrorKind::WouldBlock => {}
                done => return done,
            }
        }
    }

    /// Whether it is the run that was refused, and not the address or the
    /// moment: the errors of `udp_send_skb` and of a kernel without them.
    pub(super) fn takes_no_runs(e: &io::Error) -> bool {
        let runs = [libc::EINVAL, libc::EIO, libc::EMSGSIZE, libc::EOPNOTSUPP];
        e.raw_os_error().is_some_and(|code| runs.contains(&code))
    }

    /// `frames` one after the other in one call, and this beside them for the kernel.
    fn sendmsg<F: AsRef<[u8]>, T: Copy>(
        socket: &UdpSocket,
        to: SocketAddr,
        frames: &[F],
        (level, kind, beside): (libc::c_int, libc::c_int, T),
    ) -> io::Result<()> {
        const { assert!(mem::size_of::<T>() <= 32) };
        let to = SockAddr::from(to);
        let mut iov: [libc::iovec; super::RUN_MAX] = [libc::iovec {
            iov_base: std::ptr::null_mut(),
            iov_len: 0,
        }; super::RUN_MAX];
        for (iov, frame) in iov.iter_mut().zip(frames) {
            let frame = frame.as_ref();
            iov.iov_base = frame.as_ptr().cast_mut().cast();
            iov.iov_len = frame.len();
        }
        let mut control = Control::EMPTY;
        // SAFETY: all-zero is a valid `msghdr`.
        let mut msg: libc::msghdr = unsafe { mem::zeroed() };
        msg.msg_name = to.as_ptr().cast_mut().cast();
        msg.msg_namelen = to.len();
        msg.msg_iov = iov.as_mut_ptr();
        msg.msg_iovlen = frames.len().min(super::RUN_MAX) as _;
        msg.msg_control = (&raw mut control).cast();
        // SAFETY: `control` is aligned for a header and has room for one
        // holding 32 bytes; the kernel only reads through the pointers.
        let sent = unsafe {
            let size = mem::size_of::<T>() as libc::c_uint;
            msg.msg_controllen = libc::CMSG_SPACE(size) as _;
            let header = libc::CMSG_FIRSTHDR(&raw const msg);
            (*header).cmsg_level = level;
            (*header).cmsg_type = kind;
            (*header).cmsg_len = libc::CMSG_LEN(size) as _;
            libc::CMSG_DATA(header).cast::<T>().write_unaligned(beside);
            libc::sendmsg(socket.as_raw_fd(), &raw const msg, libc::MSG_DONTWAIT)
        };
        if sent < 0 {
            return Err(io::Error::last_os_error());
        }
        Ok(())
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod sys {
    use std::io;
    use std::net::{Ipv4Addr, SocketAddr};

    use tokio::net::UdpSocket;

    pub(super) const RUNS: bool = false;

    pub(super) fn receive_runs(_: &UdpSocket) {}

    pub(super) fn say_who_was_asked(_: &UdpSocket) {}

    pub(super) async fn recv_asked(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, SocketAddr, Option<Ipv4Addr>)> {
        let (len, from) = socket.recv_from(buf).await?;
        Ok((len, from, None))
    }

    pub(super) async fn send_as(
        socket: &UdpSocket,
        _: Ipv4Addr,
        data: &[u8],
        to: SocketAddr,
    ) -> io::Result<()> {
        socket.send_to(data, to).await.map(drop)
    }

    pub(super) fn try_recv(
        socket: &UdpSocket,
        buf: &mut [u8],
    ) -> io::Result<(usize, Option<usize>, SocketAddr)> {
        let (len, from) = socket.try_recv_from(buf)?;
        Ok((len, None, from))
    }

    pub(super) async fn send_run<F: AsRef<[u8]>>(
        _: &UdpSocket,
        _: SocketAddr,
        _: &[F],
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn takes_no_runs(_: &io::Error) -> bool {
        true
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use proptest::prelude::*;

    async fn pair(runs: bool) -> (UdpSocket, UdpSocket, SocketAddr) {
        let a = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        let b = UdpSocket::bind("127.0.0.1:0").await.unwrap();
        socket2::SockRef::from(&b)
            .set_recv_buffer_size(4 << 20)
            .unwrap();
        if runs {
            receive_runs(&b);
        }
        let to = b.local_addr().unwrap();
        (a, b, to)
    }

    /// Everything that arrives until `want` datagrams did, and the calls it
    /// took.
    async fn collect(socket: &UdpSocket, want: usize) -> (Vec<Vec<u8>>, usize) {
        let mut got = Vec::new();
        let mut calls = 0;
        while got.len() < want {
            tokio::time::timeout(std::time::Duration::from_secs(5), socket.readable())
                .await
                .expect("every datagram arrives")
                .unwrap();
            while try_recv(socket, |d, _| got.push(d.to_vec())).is_ok() {
                calls += 1;
            }
        }
        (got, calls)
    }

    /// Would catch: a flood that has the thread for as long as it lasts.
    #[tokio::test]
    async fn a_turn_ends_whatever_there_is() {
        let (a, b, to) = pair(false).await;
        a.writable().await.unwrap();
        for _ in 0..100 {
            a.try_send_to(&[7; 100], to).unwrap();
        }
        b.readable().await.unwrap();
        let mut read = 0;
        let mut turn = |takes: Duration| {
            let began = Instant::now();
            let more = recv_for_a_turn(&b, |_, _| {
                read += 1;
                std::thread::sleep(takes);
            });
            (more.unwrap(), std::mem::take(&mut read), began.elapsed())
        };
        let (more, read, _) = turn(TURN);
        assert_eq!((more, read), (true, 1));
        // The rest, in as many turns as it takes.
        let mut rest = 0;
        loop {
            let (more, read, _) = turn(Duration::ZERO);
            rest += read;
            if !more {
                break;
            }
        }
        assert_eq!(rest, 99);
    }

    /// Datagrams of the lengths given, each told from the others.
    fn frames(lens: &[usize]) -> Vec<Vec<u8>> {
        lens.iter()
            .enumerate()
            .map(|(i, len)| (0..*len).map(|j| (i * 31 + j) as u8).collect())
            .collect()
    }

    /// Any mix of lengths arrives as the datagrams that were sent, in order,
    /// whether either end uses runs or not. Lengths repeat often, so runs of
    /// every shape form, a shorter last one and an empty datagram included.
    #[test]
    fn every_mix_arrives_as_it_was_sent() {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let length = prop_oneof![
            4 => Just(1400usize),
            2 => Just(700usize),
            1 => 0usize..1500,
        ];
        proptest!(ProptestConfig::with_cases(48), |(
            lens in proptest::collection::vec(length, 1..150),
            send_runs in any::<bool>(),
            recv_runs in any::<bool>(),
        )| {
            runtime.block_on(async {
                let (a, b, to) = pair(recv_runs).await;
                let sent = frames(&lens);
                let mut sender = RunSender { runs: send_runs && sys::RUNS };
                let mut bytes = 0;
                let refused = sender.send_all(&a, to, &sent, |n| bytes += n).await;
                assert!(refused.is_none(), "{refused:?}");
                assert_eq!(bytes, lens.iter().sum::<usize>());
                let (got, _) = collect(&b, sent.len()).await;
                assert!(got == sent, "{} datagrams, sent {}", got.len(), sent.len());
            });
        });
    }

    /// Runs are what they are for: 128 equal datagrams in far fewer calls,
    /// and the sender still using them afterwards.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn equal_datagrams_travel_in_runs() {
        let (a, b, to) = pair(true).await;
        let sent = frames(&[1400; 128]);
        let mut sender = RunSender::default();
        assert!(sender.send_all(&a, to, &sent, |_| {}).await.is_none());
        assert!(sender.runs, "the kernel took the runs");
        let (got, calls) = collect(&b, 128).await;
        assert_eq!(got, sent);
        assert!(calls <= 16, "{calls} receive calls for 128 datagrams");
    }

    /// A datagram the route refuses costs itself only. The one here is over
    /// what UDP can carry; a run in front of it and one behind it arrive.
    #[tokio::test]
    async fn a_refused_datagram_takes_no_other_with_it() {
        let (a, b, to) = pair(true).await;
        let mut sent = frames(&[1000, 1000, 1000, 65_508, 900, 900]);
        let mut sender = RunSender::default();
        let mut taken = 0;
        let refused = sender.send_all(&a, to, &sent, |_| taken += 1).await;
        assert!(refused.is_some());
        assert_eq!(taken, 5);
        sent.remove(3);
        assert_eq!(collect(&b, 5).await.0, sent);
    }

    /// Where runs are refused the same datagrams still arrive, singly, and
    /// the sender remembers. Linux takes none from a socket that sends without
    /// checksums, so the refusal here is a real one from the kernel.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_refused_run_falls_back_and_stays_there() {
        use std::os::fd::AsRawFd;
        let (a, b, to) = pair(false).await;
        let on: libc::c_int = 1;
        // SAFETY: `on` is valid for reads of the length given.
        let set = unsafe {
            let len = std::mem::size_of_val(&on) as libc::socklen_t;
            let on = (&raw const on).cast();
            libc::setsockopt(a.as_raw_fd(), libc::SOL_SOCKET, libc::SO_NO_CHECK, on, len)
        };
        assert_eq!(set, 0);
        let mut sender = RunSender::default();
        let sent = frames(&[500; 4]);
        assert!(sender.send_all(&a, to, &sent, |_| {}).await.is_none());
        assert!(!sender.runs, "no run is tried on this socket again");
        assert_eq!(collect(&b, 4).await.0, sent);
    }

    /// A network that is away for a moment refuses a run as it refuses one
    /// datagram. When it is back, runs are too. An IPv4 socket cannot reach an
    /// IPv6 address, so the refusal here is a real one from the kernel.
    #[cfg(target_os = "linux")]
    #[tokio::test]
    async fn a_route_that_is_gone_for_a_moment_does_not_end_the_runs() {
        let (a, b, to) = pair(true).await;
        let mut sender = RunSender::default();
        let sent = frames(&[1000; 64]);
        let nowhere: SocketAddr = "[::1]:9".parse().unwrap();
        let mut taken = 0;
        let refused = sender.send_all(&a, nowhere, &sent, |_| taken += 1).await;
        assert!(refused.is_some());
        assert_eq!(taken, 0);
        assert!(sender.send_all(&a, to, &sent, |_| {}).await.is_none());
        let (got, calls) = collect(&b, 64).await;
        assert_eq!(got, sent);
        assert!(calls <= 8, "{calls} receive calls for 64 datagrams");
    }

    /// The run a call may carry, at its edges.
    #[test]
    fn runs_stop_where_the_kernel_does() {
        let run = |lens: &[usize]| run_len(&frames(lens));
        assert_eq!(run(&[1400]), 1);
        assert_eq!(run(&[1400, 1400, 1400]), 3);
        // A shorter one ends it, a longer one does not join it.
        assert_eq!(run(&[1400, 1400, 900, 1400]), 3);
        assert_eq!(run(&[900, 1400, 1400]), 1);
        // An empty datagram is no segment.
        assert_eq!(run(&[1400, 0, 1400]), 1);
        assert_eq!(run(&[0, 0]), 1);
        // 46 of 1400 bytes are 64,400; 47 are over the 65,507 one call takes.
        assert_eq!(run(&[1400; 80]), 46);
        assert_eq!(run(&[100; 80]), RUN_MAX);
        assert_eq!(run(&[40_000, 40_000]), 1);
        assert_eq!(run(&[40_000, 20_000]), 1);
    }
}
