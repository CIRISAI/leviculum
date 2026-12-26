//! A destination that is never announced stays that way (+ciris, leviculum#47).
//!
//! What it means for the wire is in `transport/never_announce.rs`.

use rand_core::CryptoRngCore;

use super::NodeCore;
use crate::destination::{Destination, DestinationType, Direction};
use crate::traits::{Clock, Storage};

impl<R: CryptoRngCore, C: Clock, S: Storage> NodeCore<R, C, S> {
    /// `dest` as this node registers it. One marked
    /// [`never_announced`](Destination::never_announced) is noted by its hash,
    /// and one that comes back without the mark gets it again: a host that sets
    /// its destinations up anew must not publish one by forgetting a call.
    ///
    /// Any other than a SINGLE destination of this node has no announce to
    /// begin with, and its traffic names it: the way to somebody else's (OUT) is
    /// asked for by its hash, and a GROUP packet carries it.
    pub(super) fn keep_never_announced(&mut self, dest: Destination) -> Destination {
        if dest.direction() != Direction::In || dest.dest_type() != DestinationType::Single {
            return dest;
        }
        let hash = dest.hash().into_bytes();
        if dest.is_never_announced() {
            self.transport.never_announce(hash);
        } else if self.transport.is_never_announced(&hash) {
            crate::tracing::warn!(
                "<{}> was registered as never announced before and stays so",
                dest.hash()
            );
            return dest.never_announced();
        }
        dest
    }
}
