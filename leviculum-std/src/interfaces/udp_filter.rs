//! What a UDP socket lets in, decided by the kernel (+ciris, leviculum#48).
//!
//! A task reads some hundred thousand packets a second. When more than that come,
//! the socket's buffer is full, and the kernel drops whatever comes next, a call's
//! packets as well as a stranger's. Linux and Android run a small program on each
//! datagram before it gets into that buffer, if the socket has one
//! (`SO_ATTACH_FILTER`). Ours goes by the address: it lets in all from those that
//! are named, and of the others' so much as it is told.
//!
//! Elsewhere, and where the kernel takes none, the task reads everything as before.

use std::io;
use std::time::{Duration, Instant};

use tokio::net::UdpSocket;

use super::tcp_admission::SourceKey;

/// Let in what comes from one of these addresses, and this share of everything
/// else, picked at random. All of it, if that is 1, and also if the kernel does
/// not take what this asks for, which is an error then.
pub(super) fn let_in(
    socket: &UdpSocket,
    from: impl IntoIterator<Item = SourceKey>,
    others: f64,
) -> io::Result<()> {
    // The last one goes first, if there is one. The kernel has little room for
    // both, and what it does not replace it would go by for good.
    let gone = sys::detach(socket);
    if others < 1.0 {
        sys::attach(socket, from, others)
    } else {
        gone
    }
}

/// Finds out how much of what comes from everybody else the kernel is to let in.
///
/// Without a flood that is all of it. While more comes than this node would look
/// at anyway, it is so much that a little more than that still gets in: which of
/// them are taken is for the node to say.
#[derive(Debug)]
pub(super) struct Sieve {
    /// So many of them in a second are enough.
    enough: f64,
    /// What share is let in now.
    share: f64,
    /// What it was before `since`, if that was more, until the socket has been empty
    /// once: many may wait there that got in by that one.
    before: Option<f64>,
    since: Instant,
    /// How many got in since then.
    came: u32,
    /// How many were dropped, as far as that has been worked out already.
    dropped: f64,
}

/// Of so many the kernel let in this share. How many it dropped.
fn dropped(came: u32, share: f64) -> f64 {
    f64::from(came) / share - f64::from(came)
}

impl Sieve {
    /// How long it counts before it says something.
    pub(super) const PERIOD: Duration = Duration::from_millis(50);

    pub(super) fn new(enough: f64, now: Instant) -> Self {
        Self {
            enough,
            share: 1.0,
            before: None,
            since: now,
            came: 0,
            dropped: 0.0,
        }
    }

    pub(super) fn is_enough(&mut self, enough: f64) {
        self.enough = enough;
    }

    /// One of them got in.
    pub(super) fn came(&mut self) {
        self.came = self.came.saturating_add(1);
    }

    pub(super) fn share(&self) -> f64 {
        self.share
    }

    /// When it has something to say again.
    pub(super) fn next_turn(&self) -> Instant {
        self.since + Self::PERIOD
    }

    /// All that got in has been read.
    pub(super) fn is_read(&mut self, now: Instant) {
        let before = self.before.take();
        // Who reads later than that may have been away, and more has come by then.
        if let Some(share) = before.filter(|_| now < self.since + Self::PERIOD / 10) {
            self.dropped += dropped(std::mem::take(&mut self.came), share);
        }
    }

    /// Whether the share is another one from now on, and how many the kernel has
    /// dropped since the last time, about.
    pub(super) fn turns(&mut self, now: Instant) -> Option<(bool, u64)> {
        let time = now.saturating_duration_since(self.since);
        if time < Self::PERIOD {
            return None;
        }
        let dropped = self.dropped + dropped(self.came, self.share);
        let a_second = f64::from(self.came) / self.share / time.as_secs_f64();
        (self.since, self.came, self.dropped) = (now, 0, 0.0);
        let sieves = self.share < 1.0;
        let share = if self.enough == 0.0 || a_second <= self.enough {
            1.0
        } else if sieves || a_second > 2.0 * self.enough {
            self.enough / a_second
        } else {
            1.0
        };
        // What it counted is not exact, and a new program is some work.
        let other = share == 1.0 || !(0.75..=1.5).contains(&(share / self.share));
        let turns = share != self.share && other;
        self.before = None;
        if turns {
            let before = std::mem::replace(&mut self.share, share);
            self.before = (before > share).then_some(before);
        }
        Some((turns, dropped.round() as u64))
    }

    /// The kernel takes no program: all is let in for good.
    pub(super) fn gives_up(&mut self) {
        (self.enough, self.share) = (0.0, 1.0);
    }
}

#[cfg(any(target_os = "linux", target_os = "android"))]
mod sys {
    use std::io;

    use socket2::{SockFilter, SockRef};
    use tokio::net::UdpSocket;

    use super::SourceKey;

    /// What it does: load four bytes, compare, jump, and say how much of the
    /// datagram to let in (`linux/filter.h`).
    const LOAD: u16 = 0x20;
    const AND: u16 = 0x54;
    const EQUAL: u16 = 0x15;
    const AT_LEAST: u16 = 0x35;
    const SKIP: u16 = 0x05;
    const RETURN: u16 = 0x06;

    /// Where there is something to load that is not in the datagram: its IP
    /// header, the protocol that is, and a random number.
    const IP_HEADER: u32 = -0x10_0000i32 as u32;
    const PROTOCOL: u32 = -0x1000i32 as u32;
    const RANDOM: u32 = PROTOCOL + 56;

    const IPV4: u32 = 0x0800;
    const IPV4_SOURCE: u32 = IP_HEADER + 12;
    const IPV6_SOURCE: u32 = IP_HEADER + 8;

    /// One step: what it does, how many to skip if a comparison holds and if it
    /// does not, and a number.
    type Step = (u16, u8, u8, u32);

    fn load(from: u32) -> Step {
        (LOAD, 0, 0, from)
    }

    /// Go on with the next one if what was loaded is `value`, else skip so many.
    fn is(value: u32, else_skip: u8) -> Step {
        (EQUAL, 0, else_skip, value)
    }

    fn skip(steps: usize) -> Step {
        (SKIP, 0, 0, steps as u32)
    }

    const ALL_OF_IT: Step = (RETURN, 0, 0, u32::MAX);
    const NOTHING: Step = (RETURN, 0, 0, 0);

    fn program(from: impl IntoIterator<Item = SourceKey>, others: f64) -> Vec<Step> {
        let mut v4 = vec![load(IPV4_SOURCE)];
        let mut v6 = Vec::new();
        for from in from {
            match from {
                SourceKey::V4(ip) => v4.extend([is(ip.into(), 1), ALL_OF_IT]),
                SourceKey::V6Prefix(prefix) => v6.extend([
                    load(IPV6_SOURCE),
                    is((prefix >> 32) as u32, 3),
                    load(IPV6_SOURCE + 4),
                    is(prefix as u32, 1),
                    ALL_OF_IT,
                ]),
                SourceKey::V6Neighbour(host) => v6.extend([
                    load(IPV6_SOURCE),
                    (AND, 0, 0, 0xffc0_0000),
                    is(0xfe80_0000, 5),
                    load(IPV6_SOURCE + 8),
                    is((host >> 32) as u32, 3),
                    load(IPV6_SOURCE + 12),
                    is(host as u32, 1),
                    ALL_OF_IT,
                ]),
            }
        }
        v4.push(skip(v6.len()));
        let mut program = vec![load(PROTOCOL), is(IPV4, 1), skip(1), skip(v4.len())];
        program.append(&mut v4);
        program.append(&mut v6);
        // A number below this has as many chances as that share says.
        let below = (others * f64::from(u32::MAX)) as u32;
        program.push(load(RANDOM));
        program.push((AT_LEAST, 0, 1, below));
        program.extend([NOTHING, ALL_OF_IT]);
        program
    }

    pub(super) fn attach(
        socket: &UdpSocket,
        from: impl IntoIterator<Item = SourceKey>,
        others: f64,
    ) -> io::Result<()> {
        let steps = program(from, others).into_iter();
        let steps = steps.map(|(what, so, not, k)| SockFilter::new(what, so, not, k));
        SockRef::from(socket).attach_filter(&steps.collect::<Vec<_>>())
    }

    pub(super) fn detach(socket: &UdpSocket) -> io::Result<()> {
        SockRef::from(socket).detach_filter()
    }

    #[cfg(test)]
    mod tests {
        use std::net::IpAddr;

        use proptest::prelude::*;

        use super::*;

        /// What the kernel does with a program: whether a datagram from there
        /// gets in, when it draws that number.
        fn lets_in(program: &[Step], from: IpAddr, random: u32) -> bool {
            let (protocol, header) = match from {
                IpAddr::V4(ip) => (IPV4, [&[0; 12][..], &ip.octets(), &[1; 4]].concat()),
                IpAddr::V6(ip) => (0x86dd, [&[0; 8][..], &ip.octets(), &[1; 16]].concat()),
            };
            let (mut next, mut loaded) = (0, 0);
            loop {
                let (what, if_so, if_not, k) = program[next];
                next += 1;
                match what {
                    LOAD if k == PROTOCOL => loaded = protocol,
                    LOAD if k == RANDOM => loaded = random,
                    LOAD => {
                        let at = (k - IP_HEADER) as usize;
                        let word = header[at..at + 4].try_into().unwrap();
                        loaded = u32::from_be_bytes(word);
                    }
                    AND => loaded &= k,
                    EQUAL if loaded == k => next += usize::from(if_so),
                    AT_LEAST if loaded >= k => next += usize::from(if_so),
                    EQUAL | AT_LEAST => next += usize::from(if_not),
                    SKIP => next += k as usize,
                    RETURN => return k > 0,
                    _ => panic!("the kernel knows no {what:#x}"),
                }
            }
        }

        /// Of each kind, few enough that they meet.
        fn address() -> impl Strategy<Value = IpAddr> {
            let last = 0..3u8;
            prop_oneof![
                (0..3u8, last.clone()).prop_map(|(a, b)| IpAddr::from([10, a, 0, b])),
                (0..3u16, last.clone()).prop_map(|(a, b)| IpAddr::from([
                    0x2001,
                    0xdb8,
                    0,
                    a,
                    0,
                    0,
                    0,
                    b.into()
                ])),
                (0..3u16, last.clone()).prop_map(|(a, b)| IpAddr::from([
                    0xfe80,
                    0,
                    0,
                    0,
                    a,
                    0,
                    0,
                    b.into()
                ])),
                // The IPv4 ones, where a header of IPv6 has the same bytes.
                (0..3u16, last).prop_map(|(a, b)| IpAddr::from([
                    0,
                    0,
                    0x0a00 + a,
                    b.into(),
                    0,
                    0,
                    0,
                    1
                ])),
            ]
        }

        proptest! {
            #![proptest_config(ProptestConfig { failure_persistence: None, ..ProptestConfig::default() })]

            #[test]
            fn who_is_named_gets_in_and_the_others_by_chance(
                named in prop::collection::vec(address(), 0..12),
                from in address(),
                others in prop_oneof![Just(0.0), 0.0..1.0],
                random in any::<u32>(),
            ) {
                let named: Vec<SourceKey> = named.into_iter().map(SourceKey::from).collect();
                let is_named = named.contains(&from.into());
                let lucky = f64::from(random) < others * f64::from(u32::MAX) - 1.0;
                let unlucky = f64::from(random) >= others * f64::from(u32::MAX);
                let got_in = lets_in(&program(named, others), from, random);
                if is_named || lucky {
                    prop_assert!(got_in);
                } else if unlucky {
                    prop_assert!(!got_in);
                }
            }
        }
    }
}

#[cfg(not(any(target_os = "linux", target_os = "android")))]
mod sys {
    use std::io;

    use tokio::net::UdpSocket;

    use super::SourceKey;

    pub(super) fn attach(
        _: &UdpSocket,
        _: impl IntoIterator<Item = SourceKey>,
        _: f64,
    ) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }

    pub(super) fn detach(_: &UdpSocket) -> io::Result<()> {
        Err(io::ErrorKind::Unsupported.into())
    }
}

#[cfg(test)]
mod sieve_tests {
    use super::*;

    const ENOUGH: f64 = 20_000.0;

    /// So many come in each of these periods, a second. What the sieve has let in
    /// of them, its share after each, and how many it says were dropped.
    fn comes(sieve: &mut Sieve, now: &mut Instant, rates: &[f64]) -> Vec<(u32, f64, u64)> {
        let mut told = Vec::new();
        for rate in rates {
            let come = rate * Sieve::PERIOD.as_secs_f64();
            let gets_in = (come * sieve.share()).round() as u32;
            (0..gets_in).for_each(|_| sieve.came());
            assert_eq!(sieve.turns(*now + Sieve::PERIOD / 2), None, "not yet");
            *now += Sieve::PERIOD;
            let before = sieve.share();
            let (turns, dropped) = sieve.turns(*now).expect("time for it");
            assert_eq!(turns, sieve.share() != before);
            told.push((gets_in, sieve.share(), dropped));
        }
        told
    }

    #[test]
    fn a_flood_is_thinned_out_and_nothing_else_is() {
        let mut now = Instant::now();
        let mut sieve = Sieve::new(ENOUGH, now);
        let told = comes(&mut sieve, &mut now, &[0.0, 19_000.0, 39_000.0, 0.0]);
        assert!(told.iter().all(|t| t.1 == 1.0 && t.2 == 0), "{told:?}");

        // One period is let in as it comes, and then what is enough.
        let told = comes(&mut sieve, &mut now, &[400_000.0; 3]);
        assert_eq!(told[0], (20_000, 0.05, 0));
        assert_eq!(told[1], (1_000, 0.05, 19_000));
        assert_eq!(told[2], (1_000, 0.05, 19_000));

        // It goes with the flood, but not with every little change.
        let told = comes(&mut sieve, &mut now, &[500_000.0, 350_000.0, 1e6]);
        assert_eq!([told[0].1, told[1].1, told[2].1], [0.05, 0.05, 0.02]);
        let told = comes(&mut sieve, &mut now, &[100_000.0, 30_000.0]);
        assert_eq!(told[0].1, 0.2);
        assert!((0.6..0.7).contains(&told[1].1), "{told:?}");
        // And it ends with it.
        let told = comes(&mut sieve, &mut now, &[19_000.0]);
        assert_eq!(told[0].1, 1.0);
    }

    /// The task may have been away, or nothing may have come for long.
    #[test]
    fn it_counts_by_the_time_that_went_by() {
        let mut now = Instant::now();
        let mut sieve = Sieve::new(ENOUGH, now);
        comes(&mut sieve, &mut now, &[400_000.0]);
        (0..2_000).for_each(|_| sieve.came());
        now += Sieve::PERIOD * 2;
        assert_eq!(sieve.turns(now), Some((false, 38_000)));
        sieve.came();
        now += Duration::from_secs(60);
        assert_eq!(sieve.turns(now), Some((true, 19)));
        assert_eq!(sieve.share(), 1.0);
    }

    /// Each of those that waited while the share went down was one of a few, and not
    /// one of many. How many come is worked out without them: they are from before.
    #[test]
    fn what_waited_is_counted_by_the_share_it_got_in_by() {
        let mut now = Instant::now();
        let mut sieve = Sieve::new(ENOUGH, now);
        // So many are read by then, thousandths of a second into a period, and none is
        // left. 0: some are.
        let mut period = |reads: &[(u64, u32)]| {
            for &(at_ms, came) in reads {
                (0..came).for_each(|_| sieve.came());
                if at_ms > 0 {
                    sieve.is_read(now + Duration::from_millis(at_ms));
                }
            }
            now += Sieve::PERIOD;
            let (_, dropped) = sieve.turns(now).expect("time for it");
            (sieve.share(), dropped)
        };
        assert_eq!(period(&[(49, 20_000)]), (0.05, 0));
        assert_eq!(period(&[(1, 300), (4, 600), (49, 400)]), (0.05, 19_000));
        assert_eq!(period(&[(1, 0), (49, 2_000)]), (0.025, 38_000));
        // These got in by one of twenty, and then one of forty did.
        assert_eq!(period(&[(4, 10), (49, 1_000)]), (0.025, 39_190));
        // When it goes up again, nothing that comes is one of many.
        assert_eq!(period(&[(49, 0)]), (1.0, 0));
        assert_eq!(period(&[(1, 500), (49, 400)]), (1.0, 0));

        // Read later, or never all of it, they can't be told from those that came
        // since. Then rather too many than too few: the flood goes on.
        for reads in [[(5, 300), (49, 1_000)], [(0, 300), (0, 1_000)]] {
            assert_eq!(period(&[(49, 20_000)]), (0.05, 0));
            assert_eq!(period(&reads), (0.05, 24_700));
            assert_eq!(period(&[(1, 1_000)]), (0.05, 19_000));
            assert_eq!(period(&[(49, 0)]), (1.0, 0));
        }
    }

    #[test]
    fn without_a_limit_or_a_kernel_that_does_it_all_is_let_in() {
        for enough in [0.0, ENOUGH] {
            let mut now = Instant::now();
            let mut sieve = Sieve::new(enough, now);
            if enough > 0.0 {
                comes(&mut sieve, &mut now, &[1e6]);
                assert_eq!(sieve.share(), 0.02);
                sieve.gives_up();
            }
            let told = comes(&mut sieve, &mut now, &[1e6; 3]);
            assert!(told.iter().all(|t| t.1 == 1.0 && t.2 == 0), "{told:?}");
        }
    }
}

#[cfg(all(test, any(target_os = "linux", target_os = "android")))]
pub(super) mod tests {
    use std::net::{IpAddr, SocketAddr};
    use std::time::Duration;

    use super::super::udp_batch;
    use super::*;

    /// How many of `count` datagrams from there get in.
    pub(in crate::interfaces) async fn get_in(
        socket: &UdpSocket,
        from: &str,
        count: usize,
    ) -> usize {
        let sender = UdpSocket::bind((from, 0)).await.expect("an address here");
        let to = socket.local_addr().unwrap();
        let mut got = 0;
        for _ in 0..count.div_ceil(50) {
            for _ in 0..50 {
                sender.send_to(&[7; 60], to).await.unwrap();
            }
            while let Ok(Ok(())) =
                tokio::time::timeout(Duration::from_millis(5), socket.readable()).await
            {
                let ip = sender.local_addr().unwrap().ip();
                let read = udp_batch::try_recv(socket, |_, from| {
                    assert_eq!(from.ip().to_canonical(), ip);
                    got += 1;
                });
                if read.is_err() {
                    break;
                }
            }
        }
        got
    }

    async fn socket(at: &str) -> UdpSocket {
        let at: SocketAddr = at.parse().unwrap();
        UdpSocket::bind(at).await.expect("a socket")
    }

    fn keys(ips: &[&str]) -> Vec<SourceKey> {
        let ip = |ip: &&str| SourceKey::from(ip.parse::<IpAddr>().unwrap());
        ips.iter().map(ip).collect()
    }

    /// The named ones have all, wherever they are in the list, and the others
    /// their share, which may be none.
    #[tokio::test]
    async fn the_kernel_goes_by_the_address() {
        let socket = socket("0.0.0.0:0").await;
        let to = SocketAddr::new([127, 0, 0, 1].into(), socket.local_addr().unwrap().port());
        // It is written to by an address of its own.
        drop(socket);
        let socket = self::socket(&to.to_string()).await;
        let named = keys(&["10.0.0.1", "2001:db8::1", "127.0.0.2", "127.0.0.3"]);

        let_in(&socket, named.clone(), 0.0).expect("a filter");
        assert_eq!(get_in(&socket, "127.0.0.2", 100).await, 100);
        assert_eq!(get_in(&socket, "127.0.0.3", 100).await, 100);
        assert_eq!(get_in(&socket, "127.0.0.4", 100).await, 0);

        let_in(&socket, named, 0.25).expect("another filter");
        assert_eq!(get_in(&socket, "127.0.0.2", 100).await, 100);
        let share = get_in(&socket, "127.0.0.4", 2_000).await;
        assert!((400..=600).contains(&share), "{share} of 2,000");

        let_in(&socket, [], 0.0).expect("a filter that lets in nobody");
        assert_eq!(get_in(&socket, "127.0.0.2", 100).await, 0);
        let_in(&socket, [], 1.0).expect("no filter");
        assert_eq!(get_in(&socket, "127.0.0.4", 100).await, 100);
    }

    /// As many addresses as an interface can name.
    #[tokio::test]
    async fn a_long_list_is_taken_too() {
        let socket = socket("127.0.0.1:0").await;
        let v4 = (0..64u8).map(|n| SourceKey::from(IpAddr::from([10, 0, 0, n])));
        let v6 = (0..64u16).map(|n| SourceKey::from(IpAddr::from([0x2001, n, 0, 0, 0, 0, 0, 1])));
        let last = SourceKey::from(IpAddr::from([127, 0, 0, 2]));
        let all = v4.chain(v6).chain([last]);
        for _ in 0..2 {
            let_in(&socket, all.clone(), 0.0).expect("a long filter");
            assert_eq!(get_in(&socket, "127.0.0.2", 50).await, 50);
            assert_eq!(get_in(&socket, "127.0.0.4", 50).await, 0);
        }
    }

    /// The one before does not stay when the kernel takes no other one.
    #[tokio::test]
    async fn a_list_that_is_too_long_shuts_nobody_out() {
        let socket = socket("127.0.0.1:0").await;
        let_in(&socket, [], 0.0).expect("a filter that lets in nobody");
        assert_eq!(get_in(&socket, "127.0.0.4", 50).await, 0);
        let too_many = (0..2_500u16).map(|n| {
            let [high, low] = n.to_be_bytes();
            SourceKey::from(IpAddr::from([10, 0, high, low]))
        });
        assert!(let_in(&socket, too_many, 0.0).is_err());
        assert_eq!(get_in(&socket, "127.0.0.4", 50).await, 50);
    }

    /// An IPv6 address is known by its /64, and an IPv4 one at a socket for both
    /// by itself.
    #[tokio::test]
    async fn ipv6_goes_by_the_first_half() {
        let socket = socket("[::1]:0").await;
        let_in(&socket, keys(&["2001:db8::1", "::2"]), 0.0).expect("a filter");
        assert_eq!(get_in(&socket, "::1", 50).await, 50);
        let_in(&socket, keys(&["2001:db8::1", "0:0:0:1::1"]), 0.0).expect("a filter");
        assert_eq!(get_in(&socket, "::1", 50).await, 0);
    }
}
