//! What a host is asked before one of its node's destinations answers a link
//! request (+ciris, leviculum#79).
//!
//! A link request names a destination and brings two fresh keys, and nothing
//! that says who sent it. The initiator can say so over the link, once there
//! is one, and by then this node has made two key pairs, worked out a shared
//! secret and signed a proof. A host that knows without a name that it does not
//! want the link, because of the address it comes from or of how many came
//! before it, says so here, and none of that happens.
//!
//! Requests that this node passes on for others have a hook of their own,
//! [`crate::forward_meter`].

use alloc::boxed::Box;
use alloc::collections::{BTreeMap, VecDeque};
use core::net::SocketAddr;

use crate::constants::TRUNCATED_HASHBYTES;
use crate::link::LinkId;

type Hash = [u8; TRUNCATED_HASHBYTES];

/// A link request for one of this node's destinations, and all that is known of
/// it before it is answered.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct LinkRequest {
    /// The link it opens. Every event of the link names the same id.
    pub link_id: Hash,
    /// The destination it is for.
    pub destination_hash: Hash,
    /// The interface it came in on.
    pub interface: usize,
    /// Hops the request has taken, 1 when the node at the other end of the
    /// interface sent it. With more a relay passed it on, and the interface and
    /// its address are the relay's. A shared instance is not a hop. This is what
    /// the sender says: it can be too high.
    pub hops: u8,
    /// It came over a direct path, the line to one peer that a direct-link
    /// upgrade has made ([`crate::direct_link`]).
    pub direct: bool,
    /// The address at the other end of the interface, for one that is a
    /// connection to a single address. Filled in by the driver, which has the
    /// sockets. `None` if there is no such address or the driver does not say.
    pub remote_addr: Option<SocketAddr>,
}

/// The host's answer to a [`LinkRequest`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LinkDecision {
    /// Answer it, as a node without a hook does.
    Accept,
    /// Do not answer it. Nothing is sent, and nothing is kept.
    Refuse {
        /// Why, in one word for the log: `LINK_REFUSED reason=<reason>`.
        reason: &'static str,
    },
}

/// The host's rule. What it may do is in
/// [`NodeCore::set_link_admission`](crate::node::NodeCore::set_link_admission).
pub type LinkAdmissionHook = Box<dyn FnMut(&LinkRequest) -> LinkDecision + Send>;

/// The rule, how often it said no, and the links let in that are not up yet.
#[derive(Default)]
pub(crate) struct LinkAdmission {
    pub hook: Option<LinkAdmissionHook>,
    pub refused: u64,
    pub half_open: HalfOpen,
}

/// How many links that somebody asked for wait for them at once.
///
/// Each takes two kilobytes for a minute, and anybody can ask, with a hundred
/// bytes. This is what a node answers in half a second, so whoever comes back
/// within that time finds their link when others ask for as many as it can
/// make. A node with a lower limit for all its links keeps to that.
pub(crate) const HALF_OPEN_LINKS_MAX: usize = 4_096;

/// Links that this node has answered for and that nobody has come back to, by
/// the interface they were asked for on, in the order they were.
pub(crate) struct HalfOpen {
    sides: BTreeMap<usize, VecDeque<LinkId>>,
    /// All of them, with some that are up or gone since the last look.
    held: usize,
    /// How many came since that look.
    since: usize,
    pub limit: usize,
}

impl Default for HalfOpen {
    fn default() -> Self {
        Self {
            sides: BTreeMap::new(),
            held: 0,
            since: 0,
            limit: HALF_OPEN_LINKS_MAX,
        }
    }
}

impl HalfOpen {
    /// Take in `link`, asked for on `side`. If there are too many, returns the
    /// one to give up for it: the oldest of the side that asked for the most.
    /// `waits` tells whether a link is still one of these.
    pub(crate) fn note(
        &mut self,
        link: LinkId,
        side: usize,
        waits: impl Fn(&LinkId) -> bool,
    ) -> Option<LinkId> {
        if self.held >= self.limit && self.since * 4 >= self.limit {
            self.since = 0;
            self.sides.retain(|_, links| {
                links.retain(&waits);
                !links.is_empty()
            });
            self.held = self.sides.values().map(VecDeque::len).sum();
        }
        let mut gives_up = None;
        if self.held >= self.limit {
            let most = self.sides.iter_mut().max_by_key(|(_, links)| links.len());
            if let Some((&side, links)) = most {
                gives_up = links.pop_front().filter(waits);
                self.held -= 1;
                if links.is_empty() {
                    self.sides.remove(&side);
                }
            }
        }
        self.sides.entry(side).or_default().push_back(link);
        self.held += 1;
        self.since += 1;
        gives_up
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use std::collections::BTreeSet;
    use std::vec::Vec;

    use proptest::prelude::*;

    use super::*;

    fn link(n: usize) -> LinkId {
        let mut id = [0; 16];
        id[..8].copy_from_slice(&(n as u64).to_be_bytes());
        LinkId::new(id)
    }

    #[test]
    fn whoever_asked_for_the_most_gives_up_their_oldest() {
        let mut half_open = HalfOpen {
            limit: 4,
            ..HalfOpen::default()
        };
        let mut note = |n, side| half_open.note(link(n), side, |_| true);
        for (n, side) in [(0, 1), (1, 7), (2, 7), (3, 7)] {
            assert_eq!(note(n, side), None);
        }
        assert_eq!(note(4, 1), Some(link(1)));
        // Two each now. A third one is the most.
        assert_eq!(note(5, 7), Some(link(2)));
        assert_eq!(note(6, 7), Some(link(3)));
        assert_eq!(note(7, 9), Some(link(5)));
    }

    #[test]
    fn a_link_that_came_up_makes_room() {
        let mut half_open = HalfOpen {
            limit: 4,
            ..HalfOpen::default()
        };
        // The first one waits for ever, and all the others come up at once.
        for n in 0..50 {
            let gives_up = half_open.note(link(n), 1, |id| *id == link(0));
            assert_eq!(gives_up, None, "for link {n}");
        }
    }

    /// What this answers by: the links that wait, each with its side and in the
    /// order they came.
    #[derive(Default)]
    struct Waiting(Vec<(LinkId, usize)>);

    impl Waiting {
        fn on(&self, side: usize) -> usize {
            self.0.iter().filter(|(_, on)| *on == side).count()
        }
    }

    proptest! {
        /// Never more than the limit wait, only one that does is given up, it is
        /// the oldest of its side, and that side is one of those with the most,
        /// but for a quarter of the limit that may have come up unseen.
        #[test]
        fn no_more_than_the_limit_wait(
            limit in 1usize..40,
            steps in prop::collection::vec((0usize..4, any::<prop::sample::Index>(), any::<bool>()), 1..400),
        ) {
            let mut half_open = HalfOpen { limit, ..HalfOpen::default() };
            let mut waiting = Waiting::default();
            for (n, (side, which, comes_up)) in steps.into_iter().enumerate() {
                if comes_up && !waiting.0.is_empty() {
                    waiting.0.remove(which.index(waiting.0.len()));
                }
                let there: BTreeSet<LinkId> = waiting.0.iter().map(|(link, _)| *link).collect();
                let gives_up = half_open.note(link(n), side, |link| there.contains(link));
                if let Some(link) = gives_up {
                    let at = waiting.0.iter().position(|(id, _)| *id == link);
                    let (_, on) = waiting.0[at.expect("one that waits")];
                    let oldest = waiting.0.iter().find(|(_, side)| *side == on);
                    prop_assert_eq!(oldest, Some(&(link, on)));
                    let unseen = limit / 4 + 1;
                    prop_assert!((0..4).all(|side| waiting.on(side) <= waiting.on(on) + unseen));
                    waiting.0.remove(at.unwrap());
                }
                waiting.0.push((link(n), side));
                prop_assert!(waiting.0.len() <= limit);
                let listed: usize = half_open.sides.values().map(VecDeque::len).sum();
                prop_assert_eq!(listed, half_open.held);
                prop_assert!(half_open.held <= limit);
                prop_assert!(half_open.sides.values().all(|links| !links.is_empty()));
            }
        }
    }
}
