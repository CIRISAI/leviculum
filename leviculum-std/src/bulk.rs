//! Bulk streams: files and other big things at the speed of the path (+ciris).
//!
//! A resource moves a file 75 packets a round trip, because that is what a
//! Python peer understands: some 100 KB per round trip on a direct link,
//! however fast the path is. A bulk stream sends as fast as the path delivers
//! and holds the delay it causes to a few tens of milliseconds, so that a
//! call can share the path with it.
//!
//! One side opens a stream ([`ReticulumNode::open_bulk`]), writes and
//! finishes it; the other takes it from its [`BulkIncoming`]
//! ([`ReticulumNode::bulk_incoming`]) and reads. A stream runs one way and
//! begins with a few bytes of the application's own (`meta`: a name, the id
//! of the request it answers). Both sides may open streams, many at a time.
//! What a stream carries arrives whole and in order, or the reader gets an
//! error; there is no need to hash it again on account of the link.
//!
//! ```no_run
//! # async fn example(node: leviculum_std::ReticulumNode, link: leviculum_std::LinkId, file: Vec<u8>)
//! # -> Result<(), leviculum_std::bulk::BulkError> {
//! let mut stream = node.open_bulk(&link, b"holiday.mov").await?;
//! stream.write(file).await?;
//! stream.finish().await?; // the peer has all of it
//!
//! let mut incoming = node.bulk_incoming();
//! while let Some(mut stream) = incoming.next().await {
//!     println!("{} on {:?}", String::from_utf8_lossy(stream.meta()), stream.link_id());
//!     while let Some(bytes) = stream.chunk().await? {
//!         // `bytes` lie where the packet was opened; nothing was copied.
//!         let _: &[u8] = &bytes;
//!     }
//! }
//! # Ok(()) }
//! ```
//!
//! Both ends need this crate, and the receiving one has to have asked for its
//! [`BulkIncoming`]. Any other peer ignores the packets, and opening fails
//! with [`BulkError::Unsupported`] after a few seconds: send a resource then.
//! It fails at once on a link whose first hop is a radio or a serial line.
//!
//! The work is done on threads of its own, started with the first stream, not
//! on the node's one thread and never under its lock. What travels, how lost
//! packets are found and how fast a session sends is described in
//! [`leviculum_core::bulk`].
//!
//! [`ReticulumNode::open_bulk`]: crate::ReticulumNode::open_bulk
//! [`ReticulumNode::bulk_incoming`]: crate::ReticulumNode::bulk_incoming

use std::time::Duration;

use leviculum_core::node::BULK_HOST_KEY_LEN;

mod hub;
mod keys;
mod lane;
mod stream;
mod task;
#[cfg(test)]
mod tests;

pub(crate) use hub::Hub;
#[cfg(test)]
pub(crate) use hub::MEMORY;
pub use leviculum_core::bulk::{Chunk, SessionStats as BulkStats};
pub use stream::{BulkIncoming, BulkPriority, BulkReader, BulkWriter};

/// The most bytes of `meta` a stream can begin with.
pub const BULK_META_MAX: usize = u16::MAX as usize;

/// How a stream goes among others ([`ReticulumNode::open_bulk_with`]).
///
/// ```
/// # use std::time::Duration;
/// # use leviculum_std::bulk::BulkOptions;
/// # let camera = 7;
/// // One picture of a call.
/// let picture = BulkOptions::new()
///     .priority(1)
///     .group(camera)
///     .within(Duration::from_millis(250));
/// # let _ = picture;
/// ```
///
/// [`ReticulumNode::open_bulk_with`]: crate::ReticulumNode::open_bulk_with
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub struct BulkOptions {
    priority: u8,
    group: Option<u64>,
    within: Option<Duration>,
}

impl BulkOptions {
    /// Priority 2, no group, all the time in the world.
    pub fn new() -> Self {
        BulkOptions {
            priority: 2,
            group: None,
            within: None,
        }
    }

    /// 0 goes first, 3 last. Nothing of a stream is sent while the link has
    /// something of a more important one, and streams of one priority take
    /// turns. 0 is for what is small, such as sound: others do not make room
    /// for it before it needs some.
    ///
    /// Streams on the node's other links count too, and what reaches the peer
    /// from elsewhere: a less important one keeps out of the way of a more
    /// important one wherever the two may meet, and takes what that leaves.
    /// The datagrams of a call count as priority 0 (audio) and 1.
    ///
    /// It does so by sending less, which takes a round trip or two. Where the
    /// node knows what its uplink takes
    /// ([`ReticulumNode::set_egress_rate`], nine tenths of it) the more
    /// important packet simply goes first, whichever link it is for.
    ///
    /// [`ReticulumNode::set_egress_rate`]: crate::ReticulumNode::set_egress_rate
    pub fn priority(mut self, priority: u8) -> Self {
        self.priority = priority;
        self
    }

    /// The stream shares its turns with the link's others of this group and
    /// priority, and of those the one opened first goes first.
    ///
    /// For streams that are worth nothing half done, such as one for each
    /// picture of a camera: when the path is too slow for all of them, taking
    /// turns would make all of them late.
    ///
    /// With an egress rate set the older one goes first across links as well,
    /// whatever its group: the pictures of one moment for many peers leave one
    /// after the other, each of them whole.
    pub fn group(mut self, group: u64) -> Self {
        self.group = Some(group);
        self
    }

    /// Give the stream up if the peer's node does not have all of it this long
    /// after it was asked for. Both ends get [`BulkError::Late`], and the path
    /// is free for what comes next.
    ///
    /// The wait for the stream to open counts. If at the end of the time all
    /// of the stream is on its way it may still arrive. Once a stream was late
    /// and others wait, one that cannot get out in time either is given up
    /// sooner, before anything of it was sent: the others then can.
    pub fn within(mut self, time: Duration) -> Self {
        self.within = Some(time);
        self
    }
}

impl Default for BulkOptions {
    fn default() -> Self {
        Self::new()
    }
}

/// A secret that the hosts at both ends of a link have for it, and nobody else
/// ([`ReticulumNode::set_bulk_key`]).
///
/// [`ReticulumNode::set_bulk_key`]: crate::ReticulumNode::set_bulk_key
#[derive(Clone)]
pub struct BulkKey(pub(crate) [u8; BULK_HOST_KEY_LEN]);

impl BulkKey {
    /// Of 32 bytes that nobody can guess: what a key exchange gave, or was
    /// derived from that, and no password.
    pub const fn new(secret: [u8; 32]) -> Self {
        BulkKey(secret)
    }
}

impl std::fmt::Debug for BulkKey {
    /// Names the type and nothing of the key.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("BulkKey")
    }
}

/// Why a bulk stream cannot go on, or could not start.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
#[non_exhaustive]
pub enum BulkError {
    /// There is no established link of this id.
    #[error("no established link")]
    NoLink,
    /// The peer does not take bulk streams, or the link's first hop is too
    /// slow for them. A resource gets through.
    #[error("this link takes no bulk streams")]
    Unsupported,
    /// The host has not given this link the key that its streams need
    /// ([`ReticulumNodeBuilder::bulk_needs_key`]).
    ///
    /// [`ReticulumNodeBuilder::bulk_needs_key`]: crate::ReticulumNodeBuilder::bulk_needs_key
    #[error("the link has no key for its streams")]
    NoKey,
    /// The metadata is longer than [`BULK_META_MAX`].
    #[error("a stream's metadata may have {BULK_META_MAX} bytes")]
    MetaTooLong,
    /// The peer's application takes no streams (any more).
    #[error("the peer takes no streams")]
    Refused,
    /// The reader wants no more of the stream, with the code it gave.
    #[error("the reader stopped the stream ({0})")]
    Stopped(u32),
    /// The writer gave the stream up, with the code it gave.
    #[error("the writer gave the stream up ({0})")]
    Reset(u32),
    /// The stream had not arrived in the time its writer gave it
    /// ([`BulkOptions::within`]) and was given up.
    #[error("the stream did not arrive in time")]
    Late,
    /// The link closed.
    #[error("the link closed")]
    LinkClosed,
    /// One end broke the protocol; the link takes no more streams.
    #[error("the link's bulk session failed: {0}")]
    Failed(&'static str),
    /// The node does not run.
    #[error("the node is not running")]
    NotRunning,
}

impl From<BulkError> for std::io::Error {
    fn from(e: BulkError) -> Self {
        use std::io::ErrorKind;
        let kind = match e {
            BulkError::NoLink | BulkError::NoKey | BulkError::NotRunning => ErrorKind::NotConnected,
            BulkError::Unsupported => ErrorKind::Unsupported,
            BulkError::MetaTooLong => ErrorKind::InvalidInput,
            BulkError::Refused => ErrorKind::ConnectionRefused,
            BulkError::Stopped(_) => ErrorKind::BrokenPipe,
            BulkError::Reset(_) => ErrorKind::ConnectionReset,
            BulkError::Late => ErrorKind::TimedOut,
            BulkError::LinkClosed => ErrorKind::ConnectionAborted,
            BulkError::Failed(_) => ErrorKind::InvalidData,
        };
        std::io::Error::new(kind, e)
    }
}
