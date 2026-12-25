//! Bulk streams on the node's links (+ciris). See [`crate::bulk`].

use leviculum_core::LinkId;

use super::ReticulumNode;
use crate::bulk::{BulkError, BulkIncoming, BulkStats, BulkWriter};

/// The priority [`ReticulumNode::open_bulk`] gives a stream.
const USUAL_PRIORITY: u8 = 2;

impl ReticulumNode {
    /// Open a stream to the peer of `link_id` and tell it `meta` (at most
    /// [`BULK_META_MAX`](crate::bulk::BULK_META_MAX) bytes): how to send a
    /// file, or anything else that is big, as fast as the path goes.
    ///
    /// The first stream of a link waits for the peer's answer, one round
    /// trip. [`BulkError::Unsupported`] after some seconds without one: send
    /// a resource then. While the peer has as many streams open as it takes
    /// (64), this waits for one to end.
    pub async fn open_bulk(&self, link_id: &LinkId, meta: &[u8]) -> Result<BulkWriter, BulkError> {
        self.open_bulk_with_priority(link_id, meta, USUAL_PRIORITY)
            .await
    }

    /// [`open_bulk`](Self::open_bulk) for a stream that goes ahead of the
    /// link's others, or behind them: 0 is the first, 3 the last, 2 the
    /// usual. Streams of one priority share the path evenly.
    pub async fn open_bulk_with_priority(
        &self,
        link_id: &LinkId,
        meta: &[u8],
        priority: u8,
    ) -> Result<BulkWriter, BulkError> {
        self.bulk.open(link_id, meta, priority).await
    }

    /// Take the streams that peers open, from now on and until the
    /// [`BulkIncoming`] is dropped. There is one at a time: the next call
    /// ends the one before.
    pub fn bulk_incoming(&self) -> BulkIncoming {
        self.bulk.incoming()
    }

    /// What a link's bulk streams have done and what they make of its path.
    /// `None` before the first stream.
    pub fn bulk_stats(&self, link_id: &LinkId) -> Option<BulkStats> {
        self.bulk.stats(link_id)
    }

    /// How many bytes all links together may promise their peers to hold for
    /// readers that are behind (256 MiB unless set). What is promised already
    /// stays so. Links that get little of it are slower on long fast paths.
    pub fn set_bulk_memory(&self, bytes: u64) {
        self.bulk.set_memory(bytes);
    }
}
