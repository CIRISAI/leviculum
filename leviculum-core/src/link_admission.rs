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
use core::net::SocketAddr;

use crate::constants::TRUNCATED_HASHBYTES;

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

/// The rule, and how often it said no.
#[derive(Default)]
pub(crate) struct LinkAdmission {
    pub hook: Option<LinkAdmissionHook>,
    pub refused: u64,
}
