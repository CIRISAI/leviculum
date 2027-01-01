//! What the node's uplink takes, found out while the host does not say it
//! (+ciris): what the bulk sessions see of their packets on the way goes to
//! [`leviculum_core::bulk::Uplink`], and its limit is the rate in force.

use std::time::{Duration, Instant};

use leviculum_core::bulk::{Through, Uplink};

use super::{EgressScheduler, Port, State};
use crate::sync_ext::MutexRecover;

/// An interface takes what it is given within this, or twice as long, if it takes
/// anything.
const TAKES_WITHIN: Duration = Duration::from_millis(10);
/// Streams go to several peers if the last one to another peer than the newest was
/// no longer ago than this.
const SEVERAL_WITHIN: Duration = Duration::from_secs(10);

impl EgressScheduler {
    /// Whether the node finds out what its uplink takes while the host does not
    /// say it.
    pub(crate) fn may_find_rate(&self, may: bool) {
        let mut st = self.state.lock_recover();
        st.may_find = may;
        if !may && st.finds.is_some() {
            self.goes_by(st, None);
        }
    }

    /// A session has something for `port`, and `st` is this one's. If streams go to
    /// several peers the node finds out what its uplink takes from now on.
    pub(super) fn sends_to(&self, st: &mut State, port: &Port, now: Instant) {
        if st.begins(port, now) {
            self.counts_from(st.sent);
        }
    }

    /// A packet of `session`, which goes through `port`, came through the uplink.
    /// The session says when it left ([`super::Left::at`]), and the rest but for
    /// [`Through::left_us`]. It does so of those that were told their place.
    pub(crate) fn came_through(&self, port: &Port, session: u64, left: Instant, packet: Through) {
        self.came_through_at(Instant::now(), port, session, left, packet);
    }

    pub(super) fn came_through_at(
        &self,
        now: Instant,
        port: &Port,
        session: u64,
        left: Instant,
        packet: Through,
    ) {
        let mut st = self.state.lock_recover();
        if st.finds.is_some() && now >= st.look_at {
            st.look_at = now + TAKES_WITHIN;
            self.looks_who_takes();
        }
        let (left_us, now_us) = (st.us(left), st.us(now));
        if let Some(uplink) = &mut st.finds {
            let packet = Through { left_us, ..packet };
            uplink.on_through(port.way(), session, packet, now_us);
        }
    }
}

impl State {
    /// The time as [`Uplink`] counts it.
    pub(super) fn us(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.born).as_micros() as u64
    }

    /// A stream's packets leave through `port`. Says whether the node begins to find
    /// out the rate with them. What one peer alone shows may be its own line, so
    /// until there is another one nothing is counted, and a relay or a single
    /// transfer has no work with that.
    fn begins(&mut self, port: &Port, now: Instant) -> bool {
        let is_said = self.rate_bps.is_some() && self.finds.is_none();
        if !self.may_find || is_said || port.is_near() {
            return false;
        }
        let way = port.way();
        match self.way.replace((way, now)) {
            Some((last, at)) if last != way => self.other = Some(at),
            _ => {}
        }
        let begins = self.finds.is_none() && self.are_several(now);
        if begins {
            self.finds = Some(Uplink::default());
        }
        begins
    }

    /// It ends when no more than one of them is left.
    pub(super) fn ends(&mut self, now: Instant) {
        if self.finds.is_some() && !self.are_several(now) {
            (self.finds, self.rate_bps) = (None, None);
        }
    }

    fn are_several(&self, now: Instant) -> bool {
        self.other.is_some_and(|at| now <= at + SEVERAL_WITHIN)
    }

    /// Whether what goes to somebody `near` is no part of what the uplink takes.
    /// The host may mean it to be, if it says how much that is.
    pub(super) fn is_apart(&self, near: bool) -> bool {
        near && self.finds.is_some()
    }
}

#[cfg(test)]
mod tests {
    use super::super::lanes::tests::{rig, Rig, RATE};
    use super::super::ports::tests::{drain, packet};
    use super::super::{Desk, Told};
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;

    const PACKET: usize = 1_000;
    /// There and back without a queue takes twice this.
    const WAY_US: u64 = 15_000;
    /// The sessions see to it that no longer queue than this is at the line.
    const CARE_US: u64 = 30_000;

    /// A node that sends through one line to all but the last of its peers. That one
    /// is in the same network.
    struct World {
        w: Rig,
        desks: Vec<Arc<Desk>>,
        ms: u64,
        /// What the line takes, bits a second, and when it has nothing any more,
        /// microseconds.
        takes: u64,
        free: u64,
        /// So many of the peers are behind another line, which takes so much, and
        /// when that has nothing any more.
        behind: Option<(usize, u64, u64)>,
        /// What the peers tell, by when it is here.
        told: BTreeMap<(u64, usize, u64), (Instant, Through)>,
        /// The connection to one of them stands still, and takes nothing.
        stands: Option<usize>,
        /// The one to another takes all it is given, and lets nothing through.
        keeps: Option<usize>,
        /// What there is for the line is for this one alone.
        only: Option<usize>,
        /// Else its peers take turns.
        turn: usize,
    }

    impl World {
        fn new(peers: usize) -> Self {
            let w = rig(peers + 1, RATE);
            w.egress.set_rate(None);
            w.egress.may_find_rate(true);
            w.ports[peers].answers_in(Duration::from_micros(300));
            World {
                desks: (0..=peers).map(|_| w.desk()).collect(),
                w,
                ms: 0,
                takes: RATE,
                free: 0,
                behind: None,
                told: BTreeMap::new(),
                stands: None,
                keeps: None,
                only: None,
                turn: 0,
            }
        }

        fn at(&self, us: u64) -> Instant {
            self.w.t0 + Duration::from_micros(us)
        }

        /// Whether the node counts what it sends, and looks for the rate.
        fn finds(&self) -> bool {
            self.w.egress.state.lock_recover().finds.is_some()
        }

        /// The node has `offers` packets for the line every millisecond, for
        /// `ms` of those, and one for the peer that is near. Says how many
        /// packets went through the line, and how long its queue was at the
        /// most, in milliseconds.
        fn run(&mut self, ms: u64, offers: usize) -> (usize, u64) {
            let far = self.desks.len() - 1;
            let (mut sent, mut longest) = (0, 0);
            for _ in 0..ms {
                self.ms += 1;
                let now = self.ms * 1_000;
                while let Some(told) = self.told.first_entry().filter(|t| t.key().0 <= now) {
                    let peer = told.key().1;
                    let (left, packet) = told.remove();
                    let (at, port) = (self.at(now), &self.w.ports[peer]);
                    let session = peer as u64;
                    self.w
                        .egress
                        .came_through_at(at, port, session, left, packet);
                }
                for _ in 0..offers {
                    let peer = self.only.unwrap_or(self.turn % far);
                    let behind = self.behind.filter(|(peers, ..)| peer < *peers);
                    let free = behind.map_or(self.free, |(.., free)| free.max(self.free));
                    let depth = self.w.egress.depth().total_bytes();
                    if free <= now + CARE_US && depth < 5 * PACKET as u64 {
                        let one = vec![packet(peer as u8, PACKET, 1)];
                        self.w.offer(self.ms, peer, &self.desks[peer], one);
                    }
                    self.turn += usize::from(depth < 5 * PACKET as u64);
                }
                self.w
                    .offer(self.ms, far, &self.desks[far], vec![packet(9, PACKET, 1)]);
                self.w.egress.run(self.w.at(self.ms));
                assert_eq!(drain(&mut self.w.rx[far]).len(), 1, "it need not wait");
                // Each peer's packets leave together.
                for peer in (0..far).filter(|peer| Some(*peer) != self.stands) {
                    self.w.ports[peer].takes(&mut self.w.rx[peer]);
                    if self.keeps == Some(peer) {
                        self.w.ports[peer].counters.given.has_sent(|| usize::MAX);
                        continue;
                    }
                    let mut told = Told::default();
                    self.desks[peer].take(&mut told);
                    let mut places = told.placed.into_iter();
                    for left in told.left {
                        let at = left.at;
                        let left = at.duration_since(self.w.t0).as_micros() as u64;
                        let takes_us = |takes: u64| 8_000_000 * PACKET as u64 / takes;
                        self.free = self.free.max(left) + takes_us(self.takes);
                        let mut through = self.free;
                        // The sessions know how long the way is with nobody on it.
                        let mut least = WAY_US + takes_us(self.takes);
                        if let Some((peers, takes, free)) = &mut self.behind {
                            if peer < *peers {
                                *free = through.max(*free) + takes_us(*takes);
                                through = *free;
                                least += takes_us(*takes);
                            }
                        }
                        let there = through - left + WAY_US;
                        longest = longest.max(self.free - left);
                        sent += 1;
                        // The node counts only while it finds out the rate.
                        let Some((_, before)) = places.next() else {
                            continue;
                        };
                        let packet = Through {
                            left_us: 0,
                            before,
                            there_us: there as i64,
                            least_us: least as i64,
                            full: true,
                        };
                        let here = left + there + WAY_US;
                        self.told.insert((here, peer, before), (at, packet));
                    }
                }
            }
            (sent, longest / 1_000)
        }
    }

    /// What several peers see of the line becomes the rate, and next to nothing
    /// waits there from then on. Who is near is none of them, and does not wait.
    #[tokio::test]
    async fn the_uplink_sets_the_rate() {
        let mut w = World::new(3);
        assert_eq!(w.w.egress.rate(), None);
        w.run(1_000, 2);
        let mut sent = 0;
        for _ in 0..1_000 {
            let (one, longest) = w.run(1, 2);
            sent += one;
            assert!(longest < 9, "{longest} ms");
            // Nor does the host hear of what the node tries now and then.
            let rate = w.w.egress.rate().unwrap() as f64 / RATE as f64;
            assert!(rate > 0.9 && rate < 1.0, "{rate}");
        }
        assert!(sent > 930, "{sent}");
        assert_eq!(w.w.egress.depth().rate_bps, w.w.egress.rate());
    }

    /// A pump that came late makes up for little of it, unlike where the host set the
    /// rate: what goes at once is a queue at the line, and the node looks at that.
    #[tokio::test]
    async fn little_goes_at_once() {
        let mut w = World::new(3);
        w.run(1_000, 2);
        let more = (0..30).map(|mark| packet(mark, PACKET, 1)).collect();
        w.w.offer(w.ms, 0, &w.desks[0], more);
        let went = |w: &mut World| w.w.rx.iter_mut().map(|rx| drain(rx).len()).sum::<usize>();
        went(&mut w);
        w.w.egress.run(w.w.at(w.ms + 15));
        assert_eq!(went(&mut w), 3);
    }

    /// The limit follows what the line takes, though all that shows this has waited in
    /// the node's own queue before.
    #[tokio::test]
    async fn the_rate_follows_the_line() {
        let mut w = World::new(3);
        w.run(1_000, 2);
        for takes in [RATE / 2, 3 * RATE / 4] {
            w.takes = takes;
            w.run(2_000, 2);
            let rate = w.w.egress.rate().unwrap() as f64 / takes as f64;
            assert!(rate > 0.9 && rate < 1.0, "{rate} of {takes}");
        }
    }

    /// Two sessions with one peer have a queue in common, and that may be on its own
    /// line. What there is of a third one's does not wait.
    #[tokio::test]
    async fn the_line_of_one_peer_sets_no_rate() {
        let mut w = World::new(3);
        w.takes = 8 * RATE;
        w.behind = Some((2, RATE / 2, 0));
        w.w.ports[..2]
            .iter()
            .for_each(|port| port.leads_to("198.51.100.1:1"));
        w.run(2_000, 2);
        assert_eq!((w.w.egress.rate(), w.finds()), (None, true));
    }

    /// What waits for a connection that stands still is none of the uplink's queue,
    /// and the others get no less for it.
    #[tokio::test]
    async fn one_that_stands_still_does_not_hold_up_the_others() {
        let mut w = World::new(4);
        w.run(1_000, 2);
        w.stands = Some(1);
        let mut sent = 0;
        for _ in 0..10 {
            sent += w.run(100, 2).0;
            let rate = w.w.egress.rate().unwrap() as f64 / RATE as f64;
            assert!(rate > 0.9 && rate < 1.0, "{rate}");
        }
        // It lets go as much, too, and a quarter of it is for that one.
        assert!(sent > 710, "{sent} in a second");
    }

    /// The same holds for one whose connection takes what it is given but sends
    /// nothing, for its window is full.
    #[tokio::test]
    async fn one_with_a_full_window_does_not_hold_up_the_others() {
        let mut w = World::new(4);
        w.run(1_000, 2);
        w.w.ports[1].counters.given.connects();
        w.keeps = Some(1);
        let mut sent = 0;
        for _ in 0..10 {
            sent += w.run(100, 2).0;
            let rate = w.w.egress.rate().unwrap() as f64 / RATE as f64;
            assert!(rate > 0.9 && rate < 1.0, "{rate}");
        }
        assert!(sent > 710, "{sent} in a second");
    }

    /// One peer alone may have the queue on its own line, and nothing is ever counted
    /// for it. Who is reached by several ways is one all the same.
    #[tokio::test]
    async fn one_peer_shows_nothing() {
        for peers in [1, 2] {
            let mut w = World::new(peers);
            w.w.ports[..peers]
                .iter()
                .for_each(|port| port.leads_to("198.51.100.1:1"));
            w.run(1_000, 2);
            let seen = (w.w.egress.rate(), w.finds(), w.w.sent());
            assert_eq!(seen, (None, false, 0));
        }
    }

    /// So nothing is counted until there is something for a second one, and nothing
    /// any more when that was too long ago. It is all the same whether streams go to
    /// the other one by then or nothing does at all.
    #[tokio::test]
    async fn it_takes_two_to_begin() {
        let mut w = World::new(3);
        for only in [Some(0), None] {
            w.only = Some(0);
            w.run(500, 2);
            assert!(!w.finds());
            w.only = None;
            w.run(1, 2);
            assert!(w.finds());
            w.run(1_000, 2);
            assert!(w.w.egress.rate().is_some());
            w.only = only;
            w.run(9_900, if only.is_some() { 1 } else { 0 });
            assert!(w.finds());
            w.run(200, if only.is_some() { 1 } else { 0 });
            assert_eq!((w.w.egress.rate(), w.finds()), (None, false));
        }
    }

    /// What the host says holds, and so does that it wants none.
    #[tokio::test]
    async fn the_host_has_the_last_word() {
        let mut w = World::new(3);
        w.w.egress.set_rate(Some(3 * RATE));
        w.run(1_000, 2);
        assert_eq!(w.w.egress.rate(), Some(3 * RATE));
        w.w.egress.may_find_rate(false);
        w.run(100, 2);
        assert_eq!(w.w.egress.rate(), Some(3 * RATE));
        w.w.egress.set_rate(None);
        w.run(1_000, 2);
        assert_eq!(w.w.egress.rate(), None);
        w.w.egress.may_find_rate(true);
        w.run(1_000, 2);
        assert!(w.w.egress.rate().is_some_and(|rate| rate < RATE));
        // Said again, that there is none to set does not make it begin anew.
        w.w.egress.set_rate(None);
        w.run(5, 2);
        assert!(w.w.egress.rate().is_some());
        w.w.egress.may_find_rate(false);
        w.run(1_000, 2);
        assert_eq!(w.w.egress.rate(), None);
    }
}
