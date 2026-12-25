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

mod hub;
mod lane;
mod stream;
mod task;

pub(crate) use hub::Hub;
pub use leviculum_core::bulk::{Chunk, SessionStats as BulkStats};
pub use stream::{BulkIncoming, BulkReader, BulkWriter};

/// The most bytes of `meta` a stream can begin with.
pub const BULK_META_MAX: usize = u16::MAX as usize;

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
            BulkError::NoLink | BulkError::NotRunning => ErrorKind::NotConnected,
            BulkError::Unsupported => ErrorKind::Unsupported,
            BulkError::MetaTooLong => ErrorKind::InvalidInput,
            BulkError::Refused => ErrorKind::ConnectionRefused,
            BulkError::Stopped(_) => ErrorKind::BrokenPipe,
            BulkError::Reset(_) => ErrorKind::ConnectionReset,
            BulkError::LinkClosed => ErrorKind::ConnectionAborted,
            BulkError::Failed(_) => ErrorKind::InvalidData,
        };
        std::io::Error::new(kind, e)
    }
}
