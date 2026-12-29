//! What the node's uplink takes, found out while the host does not say it
//! (+ciris): what the bulk sessions see of their packets on the way goes to
//! [`leviculum_core::bulk::Uplink`], and its limit is the rate in force.

use std::time::Instant;

use leviculum_core::bulk::Through;

use super::{exempt, EgressScheduler, Port, State};
use crate::sync_ext::MutexRecover;

impl EgressScheduler {
    /// Whether the node finds out what its uplink takes while the host does not
    /// say it.
    pub(crate) fn may_find_rate(&self, may: bool) {
        let set = {
            let mut st = self.state.lock_recover();
            let set = st.rate_bps.filter(|_| st.finds.is_none());
            st.may_find = may;
            st.finds = st.finds.take().filter(|_| may);
            set
        };
        self.set_rate(set);
    }

    /// A packet of `session`, which goes through `port`, came through. The
    /// session says when it left ([`super::Left::at`]), and the rest but for
    /// [`Through::left_us`].
    pub(crate) fn came_through(&self, port: &Port, session: u64, left: Instant, packet: Through) {
        self.came_through_at(Instant::now(), port, session, left, packet);
    }

    fn came_through_at(
        &self,
        now: Instant,
        port: &Port,
        session: u64,
        left: Instant,
        packet: Through,
    ) {
        if exempt(port.kind()) || port.is_near() {
            return;
        }
        let mut st = self.state.lock_recover();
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
    use super::super::{Desk, Left};
    use super::*;
    use std::collections::BTreeMap;
    use std::sync::Arc;
    use std::time::Duration;

    const PACKET: usize = 1_000;
    /// There and back without a queue takes twice this.
    const WAY_US: u64 = 15_000;
    /// The sessions see to it that no longer queue than this is at the line.
    const CARE_US: u64 = 30_000;

    /// A node that sends through one line of [`RATE`] to all but the last of
    /// its peers. That one is in the same network.
    struct World {
        w: Rig,
        desks: Vec<Arc<Desk>>,
        ms: u64,
        /// When the line has nothing any more, microseconds.
        free: u64,
        /// What the peers tell, by when it is here.
        told: BTreeMap<(u64, usize, u64), (Instant, Through)>,
    }

    impl World {
        fn new(peers: usize) -> Self {
            let w = rig(peers + 1, RATE);
            w.egress.set_rate(None);
            assert!(w.egress.state.lock_recover().finds.is_none(), "unasked");
            w.egress.may_find_rate(true);
            w.ports[peers].answers_in(Duration::from_micros(300));
            World {
                desks: (0..=peers).map(|_| w.desk()).collect(),
                w,
                ms: 0,
                free: 0,
                told: BTreeMap::new(),
            }
        }

        fn at(&self, us: u64) -> Instant {
            self.w.t0 + Duration::from_micros(us)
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
                let full = self.free > now + CARE_US;
                for n in 0..offers {
                    let peer = (self.ms as usize * offers + n) % far;
                    if !full && self.w.egress.depth().total_bytes() < 5 * PACKET as u64 {
                        let one = vec![packet(peer as u8, PACKET, 1)];
                        self.w.offer(self.ms, peer, &self.desks[peer], one);
                    }
                }
                self.w
                    .offer(self.ms, far, &self.desks[far], vec![packet(9, PACKET, 1)]);
                self.w.egress.run(self.w.at(self.ms));
                assert_eq!(drain(&mut self.w.rx[far]).len(), 1, "it need not wait");
                for peer in 0..far {
                    drain(&mut self.w.rx[peer]);
                    let mut left = vec![];
                    self.desks[peer].take(&mut left);
                    for Left { at, before, .. } in left {
                        let left = at.duration_since(self.w.t0).as_micros() as u64;
                        self.free = self.free.max(left) + 8_000_000 * PACKET as u64 / RATE;
                        let there = self.free - left + WAY_US;
                        longest = longest.max(self.free - left);
                        sent += 1;
                        // The node counts only while it finds out the rate.
                        let Some(before) = before else {
                            continue;
                        };
                        let packet = Through {
                            left_us: 0,
                            before,
                            there_us: there as i64,
                            least_us: WAY_US as i64 + 1_000,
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
        let (sent, longest) = w.run(1_000, 2);
        let rate = w.w.egress.rate().unwrap() as f64 / RATE as f64;
        assert!(rate > 0.9 && rate < 1.0, "{rate}");
        assert!(sent > 930 && longest < 9, "{sent}, {longest} ms");
    }

    /// One peer alone may have the queue on its own line. Who is reached by
    /// several ways is one all the same.
    #[tokio::test]
    async fn one_peer_shows_nothing() {
        let mut w = World::new(1);
        w.run(1_000, 2);
        assert_eq!(w.w.egress.rate(), None);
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
