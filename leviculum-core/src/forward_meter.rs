//! What a transport node forwards for other nodes' links, metered and capped
//! (+ciris, leviculum#93).
//!
//! A relay deciding whether it can take another forwarded link (CIRIS: usable
//! = min(advertised, measured) - committed - reserve) needs what it is
//! actually forwarding, per link, and a way to say no or to cap. This keeps,
//! for every link this node relays, bytes and packets each way and when, and
//! applies the host's admission decision to each forwarded link request:
//! refuse it (the request is not forwarded, so the link never establishes),
//! or admit it with optional byte and packet rate caps (link packets over a
//! cap are dropped, and counted). It can decide anew about a link that is up
//! ([`ForwardMeters::decide`]).
//!
//! No admission hook means every request is admitted uncapped, as before.
//! The hook runs inside packet processing with the node's lock held: it must
//! decide from what it is given and its own state, and never call back into
//! the node.

use alloc::boxed::Box;
use alloc::collections::BTreeMap;
use alloc::vec::Vec;

use crate::constants::TRUNCATED_HASHBYTES;

type Hash = [u8; TRUNCATED_HASHBYTES];

/// A link request this node is about to forward.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardRequest {
    /// The link the request opens.
    pub link_id: Hash,
    /// The destination it is for.
    pub destination_hash: Hash,
    /// The interface it came in on (the initiator's side).
    pub from_interface: usize,
    /// The interface it would go out on (the destination's side).
    pub to_interface: usize,
    /// Hops the request has taken so far.
    pub hops: u8,
    /// Hops from here to the destination.
    pub remaining_hops: u8,
}

/// The host's answer to a [`ForwardRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum ForwardDecision {
    /// Do not forward: the link never establishes through this node, and one
    /// that is up gets nothing more through.
    Refuse,
    /// Forward, capping the link's traffic through this node in each
    /// direction (`None`: no cap on that measure). A packet of more than a
    /// second of a cap passes when nothing has for a second, and what comes
    /// after it waits until that is made up for.
    Admit {
        /// Payload bytes per second, each direction.
        max_bytes_per_s: Option<u32>,
        /// Packets per second, each direction.
        max_packets_per_s: Option<u32>,
    },
}

impl ForwardDecision {
    /// Forward, uncapped.
    pub const ADMIT: ForwardDecision = ForwardDecision::Admit {
        max_bytes_per_s: None,
        max_packets_per_s: None,
    };

    /// Bytes and packets a second, each direction.
    fn caps(self) -> [Option<u32>; 2] {
        match self {
            ForwardDecision::Refuse => [None; 2],
            ForwardDecision::Admit {
                max_bytes_per_s,
                max_packets_per_s,
            } => [max_bytes_per_s, max_packets_per_s],
        }
    }
}

/// The host's admission rule.
pub type AdmissionHook = Box<dyn FnMut(&ForwardRequest) -> ForwardDecision + Send>;

/// One direction of a forwarded link.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct DirectionCount {
    /// Payload bytes forwarded.
    pub bytes: u64,
    /// Packets forwarded.
    pub packets: u64,
    /// Packets dropped over a cap, or since the host ended the link.
    pub dropped_over_cap: u64,
}

/// A link this node forwards, as the host reads it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct ForwardedLink {
    /// The link.
    pub link_id: Hash,
    /// The destination it is for.
    pub destination_hash: Hash,
    /// The initiator's side.
    pub initiator_interface: usize,
    /// The destination's side.
    pub destination_interface: usize,
    /// Initiator to destination.
    pub toward_destination: DirectionCount,
    /// Destination to initiator.
    pub toward_initiator: DirectionCount,
    /// When the request was admitted.
    pub admitted_at_ms: u64,
    /// When the last packet was forwarded, either way.
    pub last_forwarded_ms: u64,
    /// What the host decided last.
    pub decision: ForwardDecision,
}

/// A token bucket holding up to one second of its rate, in thousandths, which
/// is what comes in in a millisecond. A full one pays for a packet of any size,
/// and what it owes then comes in before the next one goes.
#[derive(Debug, Clone, Copy)]
struct Bucket {
    rate: u32,
    thousandths: i64,
    at_ms: u64,
}

impl Bucket {
    fn new(rate: u32, now_ms: u64) -> Self {
        Bucket {
            rate,
            thousandths: Self::thousandths(rate.into()),
            at_ms: now_ms,
        }
    }

    fn thousandths(n: u64) -> i64 {
        i64::try_from(n.saturating_mul(1_000)).unwrap_or(i64::MAX)
    }

    fn holds(&mut self, n: u64, now_ms: u64) -> bool {
        let full = Self::thousandths(self.rate.into());
        let passed = now_ms.saturating_sub(self.at_ms);
        let refill = i64::try_from(passed.saturating_mul(self.rate.into())).unwrap_or(i64::MAX);
        self.thousandths = self.thousandths.saturating_add(refill).min(full);
        self.at_ms = self.at_ms.max(now_ms);
        // One that is never more than empty pays for nothing.
        self.thousandths >= Self::thousandths(n).min(full.max(1))
    }

    fn take(&mut self, n: u64) {
        self.thousandths = self.thousandths.saturating_sub(Self::thousandths(n));
    }

    /// The bucket for another rate, with what this one still holds or owes. More
    /// than fits is gone when it is next asked.
    fn at(mut self, rate: u32, now_ms: u64) -> Self {
        self.holds(0, now_ms);
        self.rate = rate;
        self
    }
}

#[derive(Debug, Clone, Copy)]
struct Meter {
    link: ForwardedLink,
    /// Byte and packet buckets, per direction (0: toward destination).
    bytes: [Option<Bucket>; 2],
    packets: [Option<Bucket>; 2],
}

/// Every link this node forwards, and the admission rule.
#[derive(Default)]
pub struct ForwardMeters {
    hook: Option<AdmissionHook>,
    links: BTreeMap<Hash, Meter>,
    refused: u64,
}

impl core::fmt::Debug for ForwardMeters {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.debug_struct("ForwardMeters")
            .field("hook", &self.hook.is_some())
            .field("links", &self.links.len())
            .field("refused", &self.refused)
            .finish()
    }
}

impl ForwardMeters {
    /// Set (or clear) the host's admission rule.
    pub fn set_hook(&mut self, hook: Option<AdmissionHook>) {
        self.hook = hook;
    }

    /// Decide on a request about to be forwarded; true to forward it. The same
    /// request again opens no other link, and anybody who heard the first can make
    /// one: what was decided about that link stands, and what it has used up of a
    /// cap is used up.
    pub fn admit(&mut self, request: &ForwardRequest, now_ms: u64) -> bool {
        if let Some(meter) = self.links.get_mut(&request.link_id) {
            let goes_on = meter.link.decision != ForwardDecision::Refuse;
            if goes_on {
                meter.link.destination_interface = request.to_interface;
            } else {
                self.refused = self.refused.saturating_add(1);
            }
            return goes_on;
        }
        let decision = match &mut self.hook {
            Some(hook) => hook(request),
            None => ForwardDecision::ADMIT,
        };
        if decision == ForwardDecision::Refuse {
            self.refused = self.refused.saturating_add(1);
            return false;
        }
        let [bytes, packets] = decision
            .caps()
            .map(|cap| [cap.map(|rate| Bucket::new(rate, now_ms)); 2]);
        self.links.insert(
            request.link_id,
            Meter {
                link: ForwardedLink {
                    link_id: request.link_id,
                    destination_hash: request.destination_hash,
                    initiator_interface: request.from_interface,
                    destination_interface: request.to_interface,
                    toward_destination: DirectionCount::default(),
                    toward_initiator: DirectionCount::default(),
                    admitted_at_ms: now_ms,
                    last_forwarded_ms: now_ms,
                    decision,
                },
                bytes,
                packets,
            },
        );
        true
    }

    /// Decide anew about a link on file: other caps, none, or nothing more of
    /// it either way. What a cap had left goes over to the next one, so a host
    /// that changes it often does not let more through. False if this node
    /// forwards no such link.
    pub fn decide(&mut self, link_id: &Hash, decision: ForwardDecision, now_ms: u64) -> bool {
        let Some(meter) = self.links.get_mut(link_id) else {
            return false;
        };
        meter.link.decision = decision;
        let [bytes, packets] = decision.caps();
        for (buckets, cap) in [(&mut meter.bytes, bytes), (&mut meter.packets, packets)] {
            *buckets = buckets.map(|had| {
                cap.map(|rate| match had {
                    Some(had) => had.at(rate, now_ms),
                    None => Bucket::new(rate, now_ms),
                })
            });
        }
        true
    }

    /// Whether the host ended this link.
    pub(crate) fn has_ended(&self, link_id: &Hash) -> bool {
        self.links
            .get(link_id)
            .is_some_and(|meter| meter.link.decision == ForwardDecision::Refuse)
    }

    /// A packet of `bytes` payload on `link_id` is about to be forwarded,
    /// toward the destination or back: count it, or drop it over a cap or
    /// because the host ended the link (false). A link not on file (admitted
    /// before the meter existed) is forwarded uncounted.
    pub fn forward(
        &mut self,
        link_id: &Hash,
        toward_destination: bool,
        bytes: usize,
        now_ms: u64,
    ) -> bool {
        let Some(meter) = self.links.get_mut(link_id) else {
            return true;
        };
        let dir = usize::from(!toward_destination);
        let count = if toward_destination {
            &mut meter.link.toward_destination
        } else {
            &mut meter.link.toward_initiator
        };
        let bytes = bytes as u64;
        let mut caps = [(&mut meter.bytes[dir], bytes), (&mut meter.packets[dir], 1)];
        let within = meter.link.decision != ForwardDecision::Refuse
            && caps
                .iter_mut()
                .all(|(cap, n)| cap.as_mut().is_none_or(|cap| cap.holds(*n, now_ms)));
        if !within {
            count.dropped_over_cap = count.dropped_over_cap.saturating_add(1);
            return false;
        }
        for (cap, n) in caps {
            if let Some(cap) = cap {
                cap.take(n);
            }
        }
        count.bytes = count.bytes.saturating_add(bytes);
        count.packets = count.packets.saturating_add(1);
        meter.link.last_forwarded_ms = now_ms;
        true
    }

    /// Every forwarded link on file.
    #[must_use]
    pub fn links(&self) -> Vec<ForwardedLink> {
        self.links.values().map(|m| m.link).collect()
    }

    /// Requests refused so far.
    #[must_use]
    pub fn refused(&self) -> u64 {
        self.refused
    }

    /// Keep only the links `live` says are still in the link table.
    pub fn retain(&mut self, mut live: impl FnMut(&Hash) -> bool) {
        self.links.retain(|id, _| live(id));
    }

    /// Heap held, for the census.
    #[must_use]
    pub fn heap_bytes(&self) -> usize {
        crate::heap_census::btree_map_bytes(&self.links)
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn request(id: u8) -> ForwardRequest {
        ForwardRequest {
            link_id: [id; 16],
            destination_hash: [9; 16],
            from_interface: 0,
            to_interface: 1,
            hops: 1,
            remaining_hops: 1,
        }
    }

    #[test]
    fn without_a_hook_everything_is_admitted_and_counted_each_way() {
        let mut m = ForwardMeters::default();
        assert!(m.admit(&request(1), 0));
        assert!(m.forward(&[1; 16], true, 100, 10));
        assert!(m.forward(&[1; 16], false, 40, 20));
        let l = m.links()[0];
        assert_eq!(
            (l.toward_destination.bytes, l.toward_initiator.bytes),
            (100, 40)
        );
        assert_eq!(l.last_forwarded_ms, 20);
    }

    #[test]
    fn a_refused_request_is_not_on_file_and_counted() {
        let mut m = ForwardMeters::default();
        m.set_hook(Some(Box::new(|r: &ForwardRequest| {
            if r.link_id[0] == 2 {
                ForwardDecision::Refuse
            } else {
                ForwardDecision::ADMIT
            }
        })));
        assert!(!m.admit(&request(2), 0));
        assert!(m.admit(&request(3), 0));
        assert_eq!(m.refused(), 1);
        assert_eq!(m.links().len(), 1);
    }

    #[test]
    fn a_byte_cap_drops_above_one_second_of_its_rate_and_refills() {
        let mut m = ForwardMeters::default();
        m.set_hook(Some(Box::new(|_: &ForwardRequest| {
            ForwardDecision::Admit {
                max_bytes_per_s: Some(1_000),
                max_packets_per_s: None,
            }
        })));
        m.admit(&request(1), 0);
        let sent = (0..20)
            .filter(|_| m.forward(&[1; 16], true, 100, 0))
            .count();
        assert_eq!(sent, 10, "one second's worth");
        assert!(
            m.forward(&[1; 16], true, 100, 100),
            "100 ms refills 100 bytes"
        );
        assert_eq!(m.links()[0].toward_destination.dropped_over_cap, 10);
        // The other direction has its own bucket.
        assert!(m.forward(&[1; 16], false, 900, 100));
    }

    fn at_most(bytes: u32) -> ForwardDecision {
        ForwardDecision::Admit {
            max_bytes_per_s: Some(bytes),
            max_packets_per_s: None,
        }
    }

    /// The time until a cap changes counts as it was: half a second at ten a
    /// second is five, though it is a thousand from then on. And a lower one
    /// takes away what is more than a second of it.
    #[test]
    fn a_new_cap_holds_from_now_on() {
        let packets = |a_second| ForwardDecision::Admit {
            max_bytes_per_s: None,
            max_packets_per_s: Some(a_second),
        };
        let of_100_bytes = |a_second| at_most(100 * a_second);
        for cap in [&packets as &dyn Fn(u32) -> ForwardDecision, &of_100_bytes] {
            let mut m = ForwardMeters::default();
            m.admit(&request(1), 0);
            let mut pass = |a_second, now_ms| {
                assert!(m.decide(&[1; 16], cap(a_second), now_ms));
                (0..5_000)
                    .take_while(|_| m.forward(&[1; 16], true, 100, now_ms))
                    .count()
            };
            assert_eq!(pass(10, 0), 10);
            assert_eq!(pass(1_000, 500), 5);
            assert_eq!(pass(1_000, 1_500), 1_000);
            assert_eq!(pass(10, 3_000), 10);
        }
    }

    /// Whoever heard a request can say it again with other signalling bytes, and
    /// the link id is the same. What was decided about the link stands, and what
    /// it has used up is used up.
    #[test]
    fn a_request_that_comes_again_begins_nothing_anew() {
        let mut m = ForwardMeters::default();
        m.set_hook(Some(Box::new(|_: &ForwardRequest| at_most(1_000))));
        assert!(m.admit(&request(1), 0));
        assert!(m.forward(&[1; 16], true, 900, 0));
        let before = m.links()[0];
        assert!(m.admit(&request(1), 10));
        assert_eq!(m.links(), [before]);
        assert!(
            !m.forward(&[1; 16], true, 900, 10),
            "its second is not over"
        );

        assert!(m.decide(&[1; 16], ForwardDecision::Refuse, 20));
        assert!(!m.admit(&request(1), 30));
        assert!(!m.forward(&[1; 16], true, 1, 5_000), "it had ended");
        assert_eq!(m.refused(), 1);
    }

    /// A packet of more than a second of a cap is as good as any: a full bucket
    /// pays for it, and what comes after it waits for that. Nothing at all is no
    /// cap to go by.
    #[test]
    fn a_small_cap_slows_large_packets_down_and_does_not_end_them() {
        let mut m = ForwardMeters::default();
        m.admit(&request(1), 0);
        assert!(m.decide(&[1; 16], at_most(1_000), 0));
        let mut pass = |bytes, from: u64| {
            let each_second = (0..64).map(|n| from + n * 1_000);
            each_second
                .filter(|at| m.forward(&[1; 16], true, bytes, *at))
                .count()
        };
        assert_eq!(pass(8_000, 0), 8);
        assert_eq!(pass(1_001, 64_000), 32);
        assert_eq!(pass(1_000, 128_000), 64);
        assert!(m.decide(&[1; 16], at_most(0), 200_000));
        assert!(!m.forward(&[1; 16], true, 1, 300_000));
    }

    #[test]
    fn the_host_ends_a_link_and_lets_it_go_on() {
        let mut m = ForwardMeters::default();
        m.admit(&request(1), 0);
        m.admit(&request(2), 0);
        assert!(!m.decide(&[3; 16], ForwardDecision::Refuse, 5), "no such");
        assert!(m.decide(&[1; 16], ForwardDecision::Refuse, 5));
        for toward_destination in [true, false] {
            assert!(!m.forward(&[1; 16], toward_destination, 100, 10));
            assert!(m.forward(&[2; 16], toward_destination, 100, 10), "another");
        }
        assert!(m.has_ended(&[1; 16]) && !m.has_ended(&[2; 16]));
        assert_eq!(m.refused(), 0, "that counts requests");
        let ended = m.links()[0];
        assert_eq!(ended.decision, ForwardDecision::Refuse);
        assert_eq!(ended.toward_destination.dropped_over_cap, 1);
        assert_eq!(ended.last_forwarded_ms, 0);

        assert!(m.decide(&[1; 16], at_most(1_000), 20));
        let both = [true, false];
        assert!(both.map(|to| m.forward(&[1; 16], to, 1_000, 20)) == [true; 2]);
        assert!(both.map(|to| m.forward(&[1; 16], to, 1, 20)) == [false; 2]);
        assert!(m.decide(&[1; 16], ForwardDecision::ADMIT, 20));
        assert!(both.map(|to| m.forward(&[1; 16], to, 9_999, 20)) == [true; 2]);
    }

    /// A host that shares its line anew every 100 ms does not let more through
    /// than it says.
    #[test]
    fn a_cap_that_changes_all_the_time_holds() {
        let mut m = ForwardMeters::default();
        m.admit(&request(1), 0);
        let mut passed = 0;
        for ms in 0..10_000 {
            if ms % 100 == 0 {
                let cap = if ms % 200 == 0 { 120_000 } else { 80_000 };
                assert!(m.decide(&[1; 16], at_most(cap), ms));
            }
            for _ in 0..5 {
                passed += 100 * u64::from(m.forward(&[1; 16], true, 100, ms));
            }
        }
        // Ten seconds at 100,000 on average, and what the first may send at once.
        assert!((1_080_000..=1_120_000).contains(&passed), "{passed}");
    }

    /// What a cap allows gets through, whatever the pace of the packets, and
    /// what is dropped takes nothing away from it.
    #[test]
    fn a_cap_lets_through_all_that_it_allows() {
        let caps = [
            (Some(99_900), None),
            (None, Some(999)),
            (Some(99_900), Some(999)),
        ];
        for (max_bytes_per_s, max_packets_per_s) in caps {
            let mut m = ForwardMeters::default();
            m.set_hook(Some(Box::new(move |_: &ForwardRequest| {
                ForwardDecision::Admit {
                    max_bytes_per_s,
                    max_packets_per_s,
                }
            })));
            m.admit(&request(1), 0);
            for ms in 1..=10_000 {
                for _ in 0..3 {
                    m.forward(&[1; 16], true, 100, ms);
                }
            }
            let passed = m.links()[0].toward_destination.packets;
            // Ten seconds of it, and the one that may come at once.
            assert!((10_980..=10_989).contains(&passed), "{passed} of 10,989");
        }
    }
}
