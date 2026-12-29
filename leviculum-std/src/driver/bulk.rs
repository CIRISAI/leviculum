//! Bulk streams on the node's links (+ciris). See [`crate::bulk`].

use leviculum_core::LinkId;

use super::host_key::Needed;
use super::{ReticulumNode, ReticulumNodeBuilder};
use crate::bulk::BULK_META_MAX;
use crate::bulk::{BulkError, BulkIncoming, BulkKey, BulkOptions, BulkStats, BulkWriter};

impl ReticulumNode {
    /// Open a stream to the peer of `link_id` and tell it `meta` (at most
    /// [`BULK_META_MAX`](crate::bulk::BULK_META_MAX) bytes): how to send a
    /// file, or anything else that is big, as fast as the path goes.
    ///
    /// The first stream of a link waits for the peer's answer, one round
    /// trip. [`BulkError::Unsupported`] after some seconds without one: send
    /// a resource then. While the peer has as many streams open as it takes
    /// (1024), this waits for one to end.
    pub async fn open_bulk(&self, link_id: &LinkId, meta: &[u8]) -> Result<BulkWriter, BulkError> {
        self.open_bulk_with(link_id, meta, BulkOptions::new()).await
    }

    /// [`open_bulk`](Self::open_bulk) for a stream that goes ahead of others,
    /// or behind them, or is worth something for a while only: `options` say
    /// how.
    pub async fn open_bulk_with(
        &self,
        link_id: &LinkId,
        meta: &[u8],
        options: BulkOptions,
    ) -> Result<BulkWriter, BulkError> {
        if meta.len() > BULK_META_MAX {
            return Err(BulkError::MetaTooLong);
        }
        self.bulk.open(link_id, |_| meta.to_vec(), options).await
    }

    /// [`open_bulk_with`](Self::open_bulk_with) for a host that puts the
    /// stream's number into what the stream begins with, as a seal of its own
    /// may have to: `meta` is asked for it once there is one
    /// ([`BulkWriter::id`]).
    pub async fn open_bulk_numbered(
        &self,
        link_id: &LinkId,
        options: BulkOptions,
        meta: impl FnOnce(u64) -> Vec<u8>,
    ) -> Result<BulkWriter, BulkError> {
        self.bulk.open(link_id, meta, options).await
    }

    /// [`open_bulk_with`](Self::open_bulk_with) for a caller that only has a
    /// [`priority`](BulkOptions::priority) to give: 0 is the first, 3 the
    /// last, 2 the usual.
    pub async fn open_bulk_with_priority(
        &self,
        link_id: &LinkId,
        meta: &[u8],
        priority: u8,
    ) -> Result<BulkWriter, BulkError> {
        let options = BulkOptions::new().priority(priority);
        self.open_bulk_with(link_id, meta, options).await
    }

    /// Seal all packets of a link's streams under `key` as well from now on, and
    /// nothing else of the link. [`Self::set_host_key`] does it for all of it,
    /// and stops nothing meanwhile; this is for a host whose streams are not to
    /// run at all without its key, on a node where other links may, and for a
    /// peer of version 0.36.0+ciris.5, which knows only this.
    ///
    /// The host has agreed on the key with the one at the other end in a way that
    /// it trusts more than the link's own key exchange (X25519), such as one that
    /// a quantum computer does not break. The peer's node has to be told too:
    /// until it is, neither end hears the other's streams.
    ///
    /// The seal stays Reticulum's (AES-256 and HMAC-SHA256), under a key made
    /// of the link's and this one: who knows only one of them opens nothing
    /// and forges nothing. It covers all that a stream's packets say, so also
    /// what a host cannot seal itself: how much goes at which priority, and
    /// that a stream was given up, with the code. Only that they are stream
    /// packets and how long they are can be seen on the way.
    ///
    /// The first key takes the place of the link's own at once, both ways: what
    /// is written after this call never goes under the link's key alone, and
    /// nothing that comes under it is taken. Streams that run stop until the
    /// other end has the key too, and then go on. So best give it before the
    /// first stream.
    ///
    /// After that it can be changed while streams run, and none of them notices
    /// if the other end gets it within a second: this end goes on under the old
    /// one until the peer uses the new one, or for a second. It opens what comes
    /// under the old one until a second after the peer used the new one, for ten
    /// seconds at most, and knows three old ones at once.
    ///
    /// Nothing on the wire says which of two keys is the newer one, so both hosts
    /// give them in the same order. The other way round each end goes over to the
    /// one that the other gives up, and after ten seconds no stream gets through.
    /// ([`Self::set_host_key`] has a number for that.) On a link that is under a
    /// key for all of it, one given here changes nothing.
    ///
    /// Fails with [`BulkError::NoLink`] if there is no such link. Takes the
    /// core lock.
    pub fn set_bulk_key(&self, link_id: &LinkId, key: &BulkKey) -> Result<(), BulkError> {
        self.bulk.set_key(link_id, key)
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

impl ReticulumNodeBuilder {
    /// No streams on a link before the host has given it a key of its own
    /// ([`ReticulumNode::set_host_key`], or [`ReticulumNode::set_bulk_key`] for
    /// the streams alone): opening one fails with
    /// [`BulkError::NoKey`], and to a peer that opens one it looks as if this
    /// node took none. So nothing of a stream is ever under the link's key
    /// alone.
    pub fn bulk_needs_key(mut self) -> Self {
        self.needs_host_key = self.needs_host_key.max(Needed::ForStreams);
        self
    }
}
