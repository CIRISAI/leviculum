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
///
/// A machine that can't even read as much gets less. A socket that is never empty
/// is soon full, and then the kernel drops a call's packets with the others.
#[derive(Debug)]
pub(super) struct Sieve {
    /// So many of them in a second are enough. 0: as many as there are.
    enough: f64,
    /// So many the task can read, as far as it is known.
    can: f64,
    /// What share is let in now.
    share: f64,
    /// How many came since then.
    came: u32,
    since: Instant,
    /// The socket was empty then: all of them got in by this share.
    counts: bool,
    /// Since when it has not been empty, if it is not.
    busy: Option<Busy>,
    /// How many came in a second when that was known last.
    rate: f64,
    /// For so many seconds the kernel has dropped as many, and nobody counted them.
    uncounted: f64,
}

/// What the task has read since then: of those that always get in, and of
/// everybody else's.
#[derive(Debug)]
struct Busy {
    since: Instant,
    known: u32,
    others: u32,
}

impl Sieve {
    /// How long it counts before it says something.
    pub(super) const PERIOD: Duration = Duration::from_millis(50);

    /// Who does not get through with it in this time has too much to read.
    const BUSY: Duration = Duration::from_millis(10);
    /// Nobody knows how much too much. So many times less is let in each time,
    const CLOSES: f64 = 4.0;
    /// and when it is known again, so many times more at most. When nothing of a
    /// small share came, that may be chance, and the flood goes on.
    const OPENS: f64 = 10.0;
    /// This is little of any flood.
    const LEAST: f64 = 1e-4;
    /// In a period the task may come to read so many times what it could before.
    const MORE: f64 = 1.2;

    pub(super) fn new(enough: f64, now: Instant) -> Self {
        Self {
            enough,
            can: f64::INFINITY,
            share: 1.0,
            came: 0,
            since: now,
            counts: true,
            busy: None,
            rate: 0.0,
            uncounted: 0.0,
        }
    }

    pub(super) fn is_enough(&mut self, enough: f64) {
        self.enough = enough;
    }

    /// One got in: of those that always do, or of everybody else's.
    pub(super) fn came(&mut self, known: bool) {
        if !known {
            self.came = self.came.saturating_add(1);
        }
        if let Some(busy) = &mut self.busy {
            let count = if known {
                &mut busy.known
            } else {
                &mut busy.others
            };
            *count = count.saturating_add(1);
        }
    }

    pub(super) fn share(&self) -> f64 {
        self.share
    }

    /// When it has something to say again.
    pub(super) fn next_turn(&self) -> Instant {
        self.since + Self::PERIOD
    }

    /// The task had a go at the socket. `is_empty`: nothing is left there. Whether the
    /// share is another one from now on, and how many the kernel has dropped, about,
    /// since the last time.
    pub(super) fn turns(&mut self, is_empty: bool, now: Instant) -> Option<(bool, u64)> {
        let busy = self
            .busy
            .take_if(|busy| is_empty || now.saturating_duration_since(busy.since) >= Self::BUSY);
        if !is_empty {
            self.busy.get_or_insert(Busy {
                since: now,
                known: 0,
                others: 0,
            });
        }
        let too_much = busy.filter(|busy| !is_empty && busy.others > busy.known);
        // Some of these may have waited there since before the share was this one.
        let begins = is_empty && !self.counts;
        let time = now.saturating_duration_since(self.since);
        if time < Self::PERIOD && !begins && too_much.is_none() {
            return None;
        }

        let is_known = !begins && too_much.is_none() && (self.counts || self.share == 1.0);
        let came = f64::from(std::mem::take(&mut self.came));
        (self.since, self.counts) = (now, is_empty);
        let time = time.as_secs_f64();
        if !is_known {
            self.uncounted += time * (1.0 - self.share);
        }
        let (share, dropped) = if let Some(busy) = too_much {
            let reads = f64::from(busy.others) / (now - busy.since).as_secs_f64();
            self.can = reads / 2.0;
            self.rate = self.rate.max(reads);
            let share = self.enough.min(self.can) / reads;
            (share.min(self.share) / Self::CLOSES, 0.0)
        } else if is_known {
            self.can *= Self::MORE.powf(time / Self::PERIOD.as_secs_f64());
            let comes = came / self.share / time;
            let dropped = came / self.share - came + self.uncounted * self.rate.max(comes);
            (self.rate, self.uncounted) = (comes, 0.0);
            let enough = self.enough.min(self.can);
            // Twice as many are no flood yet.
            let is_little = self.share == 1.0 && comes <= 2.0 * enough;
            let share = if is_little || comes <= enough {
                1.0
            } else {
                enough / comes
            };
            (share.min(self.share * Self::OPENS), dropped)
        } else {
            return (!begins).then_some((false, 0));
        };

        let share = if self.enough == 0.0 {
            1.0
        } else {
            share.max(Self::LEAST)
        };
        // What it counted is not exact, and a new program is some work.
        let is_same = share < 1.0 && (0.75..=1.5).contains(&(share / self.share));
        let turns = !is_same && share != self.share;
        if turns {
            (self.share, self.counts) = (share, false);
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
    use std::collections::VecDeque;

    use proptest::prelude::*;
    use proptest::strategy::ValueTree;
    use proptest::test_runner::TestRunner;

    use super::*;

    const ENOUGH: f64 = 20_000.0;

    fn sieve() -> (Sieve, Instant) {
        let now = Instant::now();
        (Sieve::new(ENOUGH, now), now)
    }

    /// The task reads so many of everybody else's.
    fn reads(sieve: &mut Sieve, many: u32) {
        (0..many).for_each(|_| sieve.came(false));
    }

    /// So many come in each of these periods, a second, and all of them are read as
    /// they come. What the sieve has let in of them, its share after each, and how
    /// many it says were dropped.
    fn comes(sieve: &mut Sieve, now: &mut Instant, rates: &[f64]) -> Vec<(u32, f64, u64)> {
        let mut told = Vec::new();
        for rate in rates {
            assert_eq!(sieve.turns(true, *now), None, "not yet");
            let come = rate * Sieve::PERIOD.as_secs_f64();
            let gets_in = (come * sieve.share()).round() as u32;
            reads(sieve, gets_in);
            assert_eq!(sieve.turns(true, *now + Sieve::PERIOD / 2), None, "not yet");
            *now += Sieve::PERIOD;
            let before = sieve.share();
            let (turns, dropped) = sieve.turns(true, *now).expect("time for it");
            assert_eq!(turns, sieve.share() != before);
            told.push((gets_in, sieve.share(), dropped));
        }
        told
    }

    #[test]
    fn a_flood_is_thinned_out_and_nothing_else_is() {
        let (mut sieve, mut now) = sieve();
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

    /// Of one in thousands nothing may come for a while in the middle of a flood.
    #[test]
    fn it_opens_a_little_at_a_time() {
        let (mut sieve, mut now) = sieve();
        let told = comes(&mut sieve, &mut now, &[4e6, 0.0, 4e6, 0.0, 0.0, 0.0]);
        let shares = told.iter().map(|t| (t.1 * 1e4).round() / 1e4);
        assert!(shares.eq([0.005, 0.05, 0.005, 0.05, 0.5, 1.0]), "{told:?}");
    }

    /// The task may have been away, or nothing may have come for long.
    #[test]
    fn it_counts_by_the_time_that_went_by() {
        let (mut sieve, mut now) = sieve();
        comes(&mut sieve, &mut now, &[400_000.0; 2]);
        reads(&mut sieve, 2_000);
        now += Sieve::PERIOD * 2;
        assert_eq!(sieve.turns(true, now), Some((false, 38_000)));
        reads(&mut sieve, 1);
        now += Duration::from_secs(60);
        assert_eq!(sieve.turns(true, now), Some((true, 19)));
    }

    /// Each of those that waited while the share went down was one of a few, and not
    /// one of many, however long it takes to read them. How many the kernel dropped
    /// meanwhile is known when it is known how many come.
    #[test]
    fn it_counts_from_when_the_socket_was_empty() {
        for (waits_ms, waited, come) in [(1, 320, 4e5), (30, 5_600, 4e5), (30, 5_600, 0.0)] {
            let (mut sieve, mut now) = sieve();
            assert_eq!(comes(&mut sieve, &mut now, &[4e5])[0].1, 0.05);
            // This is not the time to say something, whatever is left there.
            assert_eq!(sieve.turns(false, now + Duration::from_micros(200)), None);
            reads(&mut sieve, waited);
            now += Duration::from_millis(waits_ms);
            assert_eq!(sieve.turns(true, now), None);

            reads(&mut sieve, (come * 0.05 * 0.05) as u32);
            now += Sieve::PERIOD;
            let (_, dropped) = sieve.turns(true, now).expect("time for it");
            let after = come * 0.05 * 0.95;
            let meanwhile = waits_ms as f64 / 1e3 * 4e5 * 0.95;
            assert_eq!(dropped as f64, after + meanwhile);
            assert_eq!(sieve.share(), if come > 0.0 { 0.05 } else { 0.5 });
        }
    }

    /// Who never gets through with it has too much to read, and nobody knows how
    /// much too much. Then it is less each time, until the socket is empty at last.
    #[test]
    fn a_socket_that_is_never_empty_is_closed_step_by_step() {
        for come in [1e6, 0.0] {
            let (mut sieve, mut now) = sieve();
            assert_eq!(sieve.turns(false, now), None);
            let mut shares = Vec::new();
            for n in 1..=70 {
                // It reads a hundred thousand a second.
                reads(&mut sieve, 100);
                now += Duration::from_millis(1);
                let told = sieve.turns(false, now);
                assert_eq!(told.is_some(), n % 10 == 0, "{n}: {told:?}");
                if let Some((turns, dropped)) = told {
                    assert_eq!((turns, dropped), (n < 70, 0));
                    shares.push(sieve.share());
                }
            }
            assert_eq!(shares[..3], [0.05, 0.0125, 0.003_125]);
            assert_eq!(shares[5..], [Sieve::LEAST; 2]);

            // There is an end of what waited. As many as come now came all the while,
            // but not less than it read.
            assert_eq!(sieve.turns(true, now), None);
            reads(&mut sieve, (come * 0.05 * Sieve::LEAST) as u32);
            now += Sieve::PERIOD;
            let (_, dropped) = sieve.turns(true, now).expect("time for it");
            assert_eq!(sieve.share(), 10.0 * Sieve::LEAST);
            let meanwhile = 0.01 * (6.0 - shares[..6].iter().sum::<f64>());
            let dropped_then = come.max(1e5) * meanwhile + come * 0.05 * (1.0 - Sieve::LEAST);
            let wrong = dropped as f64 - dropped_then;
            assert!(wrong.abs() <= 2.0, "{dropped} and not {dropped_then}");
            // It is soon as much again as is enough.
            let told = comes(&mut sieve, &mut now, &[1e6; 5]);
            assert_eq!(told[4].0, 1_000);
        }
    }

    /// The task comes to an end of it now and then, and in between it is busy for
    /// longer than it is ever at it in one go.
    #[test]
    fn who_gets_through_with_it_now_and_then_has_not_too_much() {
        let (mut sieve, mut now) = sieve();
        for n in 1..=100 {
            reads(&mut sieve, 30);
            now += Duration::from_millis(1);
            let told = sieve.turns(n % 9 == 0, now);
            assert!(told.is_none_or(|told| told == (false, 0)), "{n}: {told:?}");
        }
        // It was not busy with nothing.
        assert_eq!(sieve.turns(true, now), None);
        now += Duration::from_secs(1);
        reads(&mut sieve, 30);
        assert_eq!(sieve.turns(false, now), Some((false, 0)));
    }

    /// A machine that reads less than would be enough gets what it can read.
    #[test]
    fn a_slow_machine_has_less_let_in() {
        let (mut sieve, mut now) = sieve();
        assert_eq!(sieve.turns(false, now), None);
        reads(&mut sieve, 60);
        now += Duration::from_millis(10);
        // Six thousand a second would be no flood for another one.
        assert_eq!(sieve.turns(false, now), Some((true, 0)));
        assert_eq!(sieve.share(), 0.125);
        let told = comes(&mut sieve, &mut now, &[1e5; 2]);
        assert_eq!(told[0].1, 0.036);
        assert_eq!(told[1].0, 180, "a little more than half of what it read");
        // Who has not been busy for a while may be able to read anything.
        reads(&mut sieve, 1);
        now += Duration::from_secs(1);
        assert_eq!(sieve.turns(true, now), Some((true, 27)));
        assert_eq!(comes(&mut sieve, &mut now, &[19_000.0])[0].1, 1.0);
    }

    /// What keeps the task busy is somebody it knows. Everybody else's are counted all
    /// the same, and are a flood only if they are one.
    #[test]
    fn somebody_known_who_sends_much_is_no_flood() {
        let (mut sieve, mut now) = sieve();
        assert_eq!(sieve.turns(false, now), None);
        // The last time there are two kinds of them at the socket, and nobody knows
        // how many of each. But the kernel may have to hear new names.
        for (others, turns, share) in [(5, false, 1.0), (99, true, 0.202), (99, false, 0.202)] {
            let mut told = None;
            for _ in 0..50 {
                (0..100).for_each(|_| sieve.came(true));
                reads(&mut sieve, others);
                now += Duration::from_millis(1);
                assert_eq!(told, None);
                told = sieve.turns(false, now);
            }
            assert_eq!(told, Some((turns, 0)));
            assert!((sieve.share() - share).abs() < 1e-3, "{}", sieve.share());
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
            // Nor if the task never gets through with it.
            for _ in 0..3 {
                sieve.turns(false, now);
                reads(&mut sieve, 1_000);
                now += Sieve::PERIOD;
                assert_eq!(sieve.turns(false, now), Some((false, 0)));
            }
        }
    }

    /// A flood at one end of a socket, and a machine at the other.
    #[derive(Debug, Clone, Copy)]
    struct World {
        /// So many come in a second.
        flood: f64,
        /// When, in seconds.
        begins: f64,
        /// So many this task reads in a second while it has the thread, and for so
        /// many seconds somebody else has it in between.
        reads: f64,
        away: f64,
        /// So many wait at the socket.
        room: usize,
        enough: f64,
        dice: u64,
    }

    #[derive(Debug, Default)]
    struct Told {
        /// How many of a hundred of a call's packets are lost in the first half
        /// second, and after that.
        lost: [f64; 2],
        /// How many the sieve says were dropped, against how many were.
        counted: f64,
        /// How long after the flood all gets in.
        opens: f64,
    }

    impl World {
        /// A call goes on, a thousand packets a second, and the flood lasts for one
        /// and a half.
        fn runs(self) -> Told {
            const STEP: f64 = 1e-4;
            const LASTS: f64 = 1.5;
            const GO: f64 = 2e-4;
            let began = Instant::now();
            let mut dice = self.dice;
            let mut chance = move || {
                dice ^= dice << 13;
                dice ^= dice >> 7;
                dice ^= dice << 17;
                (dice >> 11) as f64 / (1u64 << 53) as f64
            };
            let mut sieve = Sieve::new(self.enough, began);
            let mut waits = VecDeque::new();
            let (mut flood, mut call, mut may_read) = (0.0, 0.0, 0.0);
            let (mut goes_until, mut away_until) = (None, 0.0);
            let (mut called, mut lost) = ([0.0; 2], [0.0; 2]);
            let (mut dropped, mut counted, mut opens) = (0.0, 0.0, None);
            let ends = self.begins + LASTS;
            let steps = ((ends + 1.0) / STEP) as u64;
            for step in 0..steps {
                let now = step as f64 * STEP;
                call += 1_000.0 * STEP;
                if (self.begins..ends).contains(&now) {
                    flood += self.flood * STEP;
                }
                let part = usize::from(now > self.begins + 0.5);
                // The call's packet is one of those that come in this step.
                let of_the_call = (call >= 1.0).then(|| (chance() * flood) as u32);
                call -= if of_the_call.is_some() { 1.0 } else { 0.0 };
                for n in 0..=flood as u32 {
                    if of_the_call == Some(n) {
                        called[part] += 1.0;
                        if waits.len() < self.room {
                            waits.push_back(true);
                        } else {
                            lost[part] += 1.0;
                        }
                    }
                    if n == flood as u32 {
                        break;
                    }
                    if chance() >= sieve.share() {
                        dropped += 1.0;
                    } else if waits.len() < self.room {
                        waits.push_back(false);
                    }
                }
                flood = flood.fract();

                let at = began + Duration::from_secs_f64(now);
                let is_time = sieve.share() < 1.0 && at >= sieve.next_turn();
                if goes_until.is_none() && now >= away_until && (is_time || !waits.is_empty()) {
                    goes_until = Some(now + GO);
                    may_read = 0.0;
                }
                if let Some(until) = goes_until {
                    may_read += self.reads * STEP;
                    while may_read >= 1.0 && !waits.is_empty() {
                        may_read -= 1.0;
                        sieve.came(waits.pop_front() == Some(true));
                    }
                    if waits.is_empty() || now >= until {
                        let told = sieve.turns(waits.is_empty(), at);
                        counted += told.map_or(0.0, |(_, dropped)| dropped as f64);
                        (goes_until, away_until) = (None, now + self.away);
                    }
                }
                if sieve.share() < 1.0 {
                    opens = None;
                } else if now > ends && opens.is_none() {
                    opens = Some(now - ends);
                }
            }
            Told {
                lost: [0, 1].map(|n| 100.0 * lost[n] / called[n]),
                counted: (counted + 1_000.0) / (dropped + 1_000.0),
                opens: opens.unwrap_or(f64::INFINITY),
            }
        }
    }

    fn worlds() -> impl Strategy<Value = World> {
        let power = |low: f64, high: f64| (low..high).prop_map(|p| 10f64.powf(p));
        let room = prop::sample::select(vec![277, 555, 2_000, 10_900]);
        let enough = prop::sample::select(vec![200.0, 2_000.0, ENOUGH]);
        let come = (power(4.7, 6.3), 0.0..0.05);
        let machine = (power(4.5, 6.0), power(-4.0, -3.0), room);
        (come, machine, enough, 1u64..).prop_map(
            |((flood, begins), (reads, away, room), enough, dice)| World {
                flood,
                begins,
                reads,
                away,
                room,
                enough,
                dice,
            },
        )
    }

    /// Whatever the machine and the flood are like, a call loses little until the
    /// kernel has been told, and nothing from then on.
    #[test]
    fn a_call_gets_through_a_flood_on_any_machine() {
        // The same ones each time.
        let mut runner = TestRunner::deterministic();
        for _ in 0..300 {
            let world = worlds().new_tree(&mut runner).unwrap().current();
            let told = world.runs();
            let [first, then] = told.lost;
            let is_so = first < 10.0
                && then < 1.0
                && (0.3..3.0).contains(&told.counted)
                && told.opens < 0.3;
            assert!(is_so, "{told:?} in {world:?}");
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
