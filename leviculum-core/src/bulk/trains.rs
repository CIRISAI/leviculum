//! What a path carries, from packets that were sent without a pause between
//! them.
//!
//! An application that sends less than the path takes, pictures of a call most
//! of all, never fills it, so its delivery rate says how much there was to
//! send. But each picture is a train of packets, and the time from the sending
//! of its first to the arrival of its last is what the path needed for it.
//!
//! What is read from that is never more than the path carries, or little more:
//! a radio hands over in one moment what took it milliseconds, so how close
//! together packets come in says nothing.

use alloc::collections::VecDeque;

/// A pause this long, in which a packet could have gone, ends a train.
const PAUSE_US: u64 = 2_000;
/// So does this much time: what a longer train shows is about long ago.
const LONGEST_US: u64 = 50_000;
/// More are not kept in mind: one each [`PAUSE_US`], a second on their way.
const TRAINS_MAX: usize = 512;
/// What came in less is taken for one moment, and nothing for quicker than
/// twice that: the hosts' own scheduling is no finer.
const MOMENT_US: i64 = 500;
const LEAST_US: i64 = 1_000;
/// What differs by no more took equally long.
const SAME_US: i64 = 100;
/// The best of this long, and of as long before, counts.
const AGE_US: u64 = 500_000;

/// How far a train has come in with the newest of its packets that arrived.
#[derive(Debug, Default, Clone, Copy)]
pub(super) struct Came {
    /// The number of its first packet.
    train: u64,
    /// How much of it arrived.
    bytes: u64,
    /// How long after the first one that packet left.
    after_us: i64,
}

/// A train on its way.
#[derive(Debug)]
struct Train {
    from: u64,
    written_us: u64,
    left_us: u64,
    came: u64,
}

/// The trains on their way, the oldest first.
#[derive(Debug, Default)]
pub(super) struct Trains(VecDeque<Train>);

impl Trains {
    /// Packet `number` was written, and could have been from `could_us` on.
    pub(super) fn on_written(&mut self, number: u64, could_us: u64, now_us: u64) {
        let goes_on = self.0.back().is_some_and(|train| {
            now_us <= could_us.saturating_add(PAUSE_US) && now_us <= train.written_us + LONGEST_US
        });
        if goes_on {
            return;
        }
        if self.0.len() == TRAINS_MAX {
            self.0.pop_front();
        }
        self.0.push_back(Train {
            from: number,
            written_us: now_us,
            left_us: now_us,
            came: 0,
        });
    }

    /// Packet `number` left the host. `own_us`: by a clock that stands still
    /// while others have the node's uplink.
    pub(super) fn on_left(&mut self, number: u64, own_us: u64) {
        let of = self.0.iter_mut().rev().find(|t| t.from <= number);
        if let Some(train) = of.filter(|t| t.from == number) {
            train.left_us = own_us;
        }
    }

    /// Packet `number` arrived.
    pub(super) fn on_arrived(&mut self, number: u64, size: u64) {
        while self.0.get(1).is_some_and(|next| next.from <= number) {
            self.0.pop_front();
        }
        if let Some(train) = self.0.front_mut().filter(|t| t.from <= number) {
            train.came += size;
        }
    }

    /// How far its train has come in with packet `number`, the newest that
    /// arrived. `own_us`: as in [`Self::on_left`].
    pub(super) fn came(&self, number: u64, own_us: u64) -> Option<Came> {
        let train = self.0.front().filter(|t| t.from <= number)?;
        Some(Came {
            train: train.from,
            bytes: train.came,
            after_us: own_us as i64 - train.left_us as i64,
        })
    }

    /// What is under way took another path.
    pub(super) fn forget(&mut self) {
        self.0.clear();
    }
}

/// How much of a train had come in, and when: since its first packet left, by
/// two clocks.
#[derive(Debug, Default, Clone, Copy)]
struct Point {
    bytes: u64,
    at_us: i64,
}

impl Point {
    /// The rate at which it came to this from `before`, or a higher one if
    /// that was hardly any time ago.
    fn rate_since(self, before: Point) -> f64 {
        let bytes = self.bytes.saturating_sub(before.bytes);
        let took = (self.at_us - before.at_us).max(LEAST_US);
        bytes as f64 * 1e6 / took as f64
    }
}

/// The rate at which trains come in, bytes a second.
#[derive(Debug, Default, Clone)]
pub(super) struct Speed {
    /// The highest lately and before that, and since when it is lately.
    rates: [f64; 2],
    /// Whether that took long enough to be the rate itself, and is not only
    /// known to be no less.
    timed: [bool; 2],
    /// Whether a train met a queue then, so that the path held it up.
    held_up: [bool; 2],
    since: u64,
    /// The first packet of a train that took the shortest way there: what had
    /// come with it, and how long it took.
    quickest: Point,
    quickest_us: Option<i64>,
    /// The running train, and what came of it in its first moment.
    train: Option<u64>,
    began: Point,
}

impl Speed {
    /// What the path carries at the least. 0: nothing was measured lately.
    pub(super) fn rate(&self) -> f64 {
        self.rates[0].max(self.rates[1])
    }

    /// The same if it is known that it carries no more either: trains came in
    /// at this rate, however fast they were sent.
    pub(super) fn exact_rate(&self) -> Option<f64> {
        let best = usize::from(self.rates[1] > self.rates[0]);
        self.timed[best].then_some(self.rates[best])
    }

    /// Whether more has not got through lately because of the path.
    pub(super) fn is_the_paths(&self) -> bool {
        self.held_up != [false; 2]
    }

    /// A packet took `there_us`, and the quickest of late `least_us`, by two
    /// clocks. `packet`: the size of a full one.
    pub(super) fn on_came(
        &mut self,
        came: Came,
        there_us: i64,
        least_us: i64,
        packet: u64,
        now_us: u64,
    ) {
        let point = Point {
            bytes: came.bytes,
            at_us: came.after_us + there_us,
        };
        // The quickest packet found nothing in its way, or what of its own
        // train had not gone yet: the lower of the two rates counts. Where a
        // train waits in its own host all of it is as quick, and the first
        // one tells the most.
        let quick = |took: i64| took <= least_us + SAME_US;
        let known = (self.quickest_us).filter(|took| quick(*took) && least_us <= took + SAME_US);
        if quick(there_us) && (known.is_none() || point.at_us < self.quickest.at_us) {
            (self.quickest, self.quickest_us) = (point, Some(there_us));
        }
        let quickest = &mut self.quickest;
        if point.at_us < quickest.at_us + SAME_US && point.bytes > quickest.bytes {
            quickest.bytes = point.bytes;
            quickest.at_us = quickest.at_us.min(point.at_us);
        }
        let alone = Point {
            bytes: packet,
            at_us: least_us,
        };
        let since = |before: Point| {
            let timed = point.at_us - before.at_us > LEAST_US;
            (point.rate_since(before), timed)
        };
        let lower = |a: (f64, bool), b: (f64, bool)| if a.0 < b.0 { a } else { b };
        let mut rate = lower(since(alone), since(*quickest));
        // And since its own first moment, all of which may have stood in the
        // same queue.
        if self.train != Some(came.train) {
            (self.train, self.began) = (Some(came.train), point);
        } else if point.at_us - self.began.at_us < MOMENT_US {
            self.began.bytes = point.bytes;
        } else {
            let own = since(self.began);
            if own.0 > rate.0 {
                rate = own;
            }
        }
        if now_us.saturating_sub(self.since) > AGE_US {
            self.rates = [0.0, self.rates[0]];
            self.timed = [false, self.timed[0]];
            self.held_up = [false, self.held_up[0]];
            self.since = now_us;
        }
        if rate.0 > self.rates[0] {
            (self.rates[0], self.timed[0]) = rate;
        }
        self.held_up[0] |= there_us - least_us > LEAST_US;
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    const PACKET: u64 = 1_000;
    /// A packet every tenth of a millisecond.
    const CARRIES: f64 = 10_000_000.0;

    /// One way of a path, and what the trains on it show.
    struct Way {
        /// When its narrow place has sent on what it has.
        free_us: f64,
        /// What came in so long is handed over in one moment.
        clump_us: f64,
        /// The receiver takes up to this long to see what came.
        slow_us: u64,
        least_us: Option<i64>,
        sent: u64,
        trains: Trains,
        speed: Speed,
    }

    impl Way {
        fn new(clump_us: f64) -> Self {
            Way {
                free_us: 0.0,
                clump_us,
                slow_us: 0,
                least_us: None,
                sent: 0,
                trains: Trains::default(),
                speed: Speed::default(),
            }
        }

        /// Send `packets` from `at_us` on, one each `every_us`, and hear of
        /// each when it is there.
        fn send(&mut self, at_us: u64, packets: u64, every_us: u64) {
            let mut there = alloc::vec::Vec::new();
            for n in 0..packets {
                let left = at_us + n * every_us;
                // The first could have gone long ago, the others wait for
                // their turn.
                let could = if n == 0 { 0 } else { left };
                self.trains.on_written(self.sent, could, left);
                self.trains.on_left(self.sent, left);
                self.free_us = self.free_us.max(left as f64) + PACKET as f64 * 1e6 / CARRIES;
                let mut at = self.free_us;
                if self.clump_us > 0.0 {
                    at = (at / self.clump_us).ceil() * self.clump_us;
                }
                at += (self.sent * 37 % (self.slow_us + 1)) as f64;
                there.push((self.sent, left, at as i64));
                self.sent += 1;
            }
            for (number, left, at) in there {
                let took = at - left as i64;
                self.trains.on_arrived(number, PACKET);
                let came = self.trains.came(number, left);
                let least = self.least_us.map_or(took, |least| least.min(took));
                self.least_us = Some(least);
                self.speed
                    .on_came(came.unwrap(), took, least, PACKET, at as u64);
            }
        }

        /// What it is known to carry, over what it does.
        fn known(&self) -> f64 {
            self.speed.rate() / CARRIES
        }
    }

    #[test]
    fn one_train_shows_what_the_path_carries() {
        for packets in [15, 50, 300] {
            let mut way = Way::new(0.0);
            way.send(0, packets, 10);
            assert!((0.9..1.05).contains(&way.known()), "{}", way.known());
            assert!(way.speed.is_the_paths());
        }
    }

    /// The path was not what limited it.
    #[test]
    fn a_train_sent_slowly_shows_how_slowly() {
        let mut way = Way::new(0.0);
        way.send(0, 100, 250);
        assert!((0.35..0.45).contains(&way.known()), "{}", way.known());
        assert!(!way.speed.is_the_paths());
    }

    /// The narrow place is in the sender's own host, so on the way each packet
    /// is as quick as the others.
    #[test]
    fn a_train_that_waits_at_home_shows_what_the_path_carries() {
        for slow_us in [0, 80] {
            let mut way = Way::new(0.0);
            way.slow_us = slow_us;
            for n in 0..20 {
                way.send(n * 33_333, 15, 100);
            }
            assert!(
                (0.8..1.1).contains(&way.known()),
                "{slow_us}: {}",
                way.known()
            );
        }
    }

    #[test]
    fn single_packets_show_nothing() {
        let mut way = Way::new(0.0);
        for n in 0..100 {
            way.send(n * 10_000, 1, 0);
        }
        assert_eq!(way.known(), 0.0);
    }

    /// Somebody else's packets go first: the train as a whole comes late, and
    /// still at the speed of the path.
    #[test]
    fn a_train_behind_a_queue_shows_what_the_path_carries() {
        let mut way = Way::new(0.0);
        way.send(0, 1, 0);
        way.free_us = 50_000.0;
        way.send(20_000, 40, 10);
        assert!((0.8..1.05).contains(&way.known()), "{}", way.known());
    }

    /// A radio hands over in one moment what took it five milliseconds.
    #[test]
    fn packets_handed_over_together_do_not_show_a_quicker_path() {
        for packets in [5, 10, 30, 60, 120, 300] {
            for slowly in [1, 60, 200] {
                for shift in (0..5_000).step_by(500) {
                    let mut way = Way::new(5_000.0);
                    // The first ones are sent carefully, the rest as it comes.
                    way.send(shift, packets, slowly);
                    for n in 1..20 {
                        way.send(n * 33_333 + shift, packets, 1);
                    }
                    let known = way.known();
                    assert!(known < 1.3, "{packets} each {slowly} us, {shift}: {known}");
                    if packets >= 120 {
                        assert!(known > 0.9, "{packets} each {slowly} us, {shift}: {known}");
                    }
                }
            }
        }
    }

    /// What was sent slowly is no measure for what comes later, and what was
    /// quick once is not believed for ever.
    #[test]
    fn the_best_of_the_last_second_counts() {
        let mut way = Way::new(0.0);
        way.send(0, 50, 1_000);
        assert!(way.known() < 0.15, "{}", way.known());
        way.send(100_000, 50, 10);
        assert!(way.known() > 0.9, "{}", way.known());
        for n in 2..13 {
            way.send(n * 100_000, 50, 1_000);
        }
        assert!(way.known() < 0.15, "{}", way.known());
    }

    /// A train ends where a packet could have gone and none did, not where one
    /// had to wait for its turn; and it does not last for ever.
    #[test]
    fn a_pause_ends_a_train() {
        // When the second packet could go, and when it did.
        for (could, went, one) in [
            (100, 100, true),
            (100, 2_100, true),
            (100, 2_101, false),
            (30_000, 30_500, true),
            (50_001, 50_001, false),
        ] {
            let mut trains = Trains::default();
            trains.on_written(0, 0, 0);
            trains.on_written(1, could, went);
            assert_eq!(trains.0.len(), if one { 1 } else { 2 }, "{could} {went}");
        }
    }

    #[test]
    fn trains_that_never_arrive_take_no_more_room() {
        let mut trains = Trains::default();
        for n in 0..10_000 {
            trains.on_written(n, 0, n * 5_000);
        }
        assert_eq!(trains.0.len(), TRAINS_MAX);
        trains.on_arrived(9_999, PACKET);
        assert_eq!(trains.0.len(), 1);
        assert_eq!(trains.came(9_999, 0).unwrap().bytes, PACKET);
        trains.forget();
        assert!(trains.came(9_999, 0).is_none());
    }
}
