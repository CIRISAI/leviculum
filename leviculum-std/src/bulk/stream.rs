//! The application's ends of bulk streams.

use std::collections::VecDeque;
use std::future::poll_fn;
use std::io;
use std::pin::Pin;
use std::sync::{Arc, Weak};
use std::task::{ready, Context, Poll};
use std::time::Instant;

use leviculum_core::bulk::{Chunk, REFUSED};
use leviculum_core::LinkId;
use tokio::io::{AsyncRead, AsyncWrite, ReadBuf};
use tokio::sync::mpsc;

use super::lane::{self, Arrival, Lane};
use super::{BulkError, BulkOptions};

/// The most one call of `AsyncWrite` copies.
const COPY_MAX: u64 = 1 << 20;

/// The streams peers open on this node's links, over all links.
///
/// While there is one, streams are taken from every peer; dropped, they are
/// refused. A stream not taken from here holds what its writer may send
/// ahead, and counts among the 1024 a peer may have open.
pub struct BulkIncoming {
    pub(super) streams: mpsc::UnboundedReceiver<BulkReader>,
}

impl BulkIncoming {
    /// The next stream. `None` when another call of
    /// [`bulk_incoming`](crate::ReticulumNode::bulk_incoming) has taken over,
    /// or the node is gone.
    pub async fn next(&mut self) -> Option<BulkReader> {
        poll_fn(|cx| self.poll_next(cx)).await
    }

    /// [`next`](Self::next), for a caller that polls.
    pub fn poll_next(&mut self, cx: &mut Context<'_>) -> Poll<Option<BulkReader>> {
        let mut stream = ready!(self.streams.poll_recv(cx));
        if let Some(stream) = &mut stream {
            stream.take();
        }
        Poll::Ready(stream)
    }
}

/// The reading end of a stream. Dropped before the end, it tells the writer
/// to stop (code 0).
pub struct BulkReader {
    lane: Arc<Lane>,
    id: u64,
    meta: Vec<u8>,
    ready: VecDeque<Chunk>,
    /// Nothing comes after `ready`: the stream has ended, or gone wrong.
    over: bool,
    /// Bytes of its beginning that count against what the peer may send, as
    /// long as nobody has taken the stream.
    kept: u64,
}

impl BulkReader {
    pub(super) fn new(lane: Arc<Lane>, arrival: Arrival) -> Self {
        let Arrival {
            id,
            meta,
            rest,
            kept,
        } = arrival;
        BulkReader {
            lane,
            id,
            meta,
            ready: Some(rest)
                .filter(|rest| !rest.is_empty())
                .into_iter()
                .collect(),
            over: false,
            kept,
        }
    }

    /// Somebody has the stream now, or nobody ever will.
    pub(super) fn take(&mut self) {
        let kept = std::mem::take(&mut self.kept);
        if kept > 0 {
            self.lane.release(kept);
        }
    }

    /// The link the stream came over.
    pub fn link_id(&self) -> LinkId {
        self.lane.link_id
    }

    /// The stream's number on its link ([`BulkWriter::id`]).
    pub fn id(&self) -> u64 {
        self.id
    }

    /// What the writer said the stream is.
    pub fn meta(&self) -> &[u8] {
        &self.meta
    }

    /// The next bytes, `None` at the end. Cancel-safe.
    ///
    /// What has arrived can be read even when the link has closed since.
    pub async fn chunk(&mut self) -> Result<Option<Chunk>, BulkError> {
        poll_fn(|cx| self.poll_chunk(cx)).await
    }

    /// [`chunk`](Self::chunk), for a caller that polls.
    pub fn poll_chunk(&mut self, cx: &mut Context<'_>) -> Poll<Result<Option<Chunk>, BulkError>> {
        while self.ready.is_empty() && !self.over {
            match ready!(self.lane.poll_read(cx, self.id, &mut self.ready)) {
                Ok(more) => self.over = !more,
                Err(why) => {
                    self.over = true;
                    return Poll::Ready(Err(why));
                }
            }
        }
        Poll::Ready(Ok(self.ready.pop_front()))
    }

    /// Read to the end. More than `limit` bytes stop the stream (code 0), and
    /// `None` says so.
    pub async fn read_all(mut self, limit: usize) -> Result<Option<Vec<u8>>, BulkError> {
        let mut all = Vec::new();
        while let Some(bytes) = self.chunk().await? {
            if all.len() + bytes.len() > limit {
                return Ok(None);
            }
            all.extend_from_slice(&bytes);
        }
        Ok(Some(all))
    }

    /// Want no more of the stream. The writer is told `code`.
    pub fn stop(mut self, code: u32) {
        self.stop_with(code.into());
    }

    /// Nobody takes the stream.
    pub(super) fn refuse(mut self) {
        self.stop_with(REFUSED);
    }

    fn stop_with(&mut self, code: u64) {
        if !std::mem::replace(&mut self.over, true) {
            self.lane.stop(self.id, code);
        }
    }
}

impl Drop for BulkReader {
    fn drop(&mut self) {
        self.stop_with(0);
        self.take();
    }
}

impl AsyncRead for BulkReader {
    fn poll_read(
        mut self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &mut ReadBuf<'_>,
    ) -> Poll<io::Result<()>> {
        let from = buf.filled().len();
        while buf.remaining() > 0 {
            if self.ready.is_empty() && buf.filled().len() > from {
                break;
            }
            let Some(mut chunk) = ready!(self.poll_chunk(cx))? else {
                break;
            };
            let n = chunk.len().min(buf.remaining());
            buf.put_slice(&chunk[..n]);
            chunk.advance(n);
            if !chunk.is_empty() {
                self.ready.push_front(chunk);
            }
        }
        Poll::Ready(Ok(()))
    }
}

/// The writing end of a stream. Dropped before [`finish`](Self::finish), it
/// gives the stream up (code 0), and the reader gets an error.
pub struct BulkWriter {
    lane: Arc<Lane>,
    id: u64,
    finished: bool,
}

impl BulkWriter {
    /// Open a stream on `lane` once the peer takes one, if that is before
    /// `by`. `meta` makes what it begins with, given its number.
    pub(super) async fn open(
        lane: Arc<Lane>,
        meta: impl FnOnce(u64) -> Vec<u8>,
        options: BulkOptions,
        by: Option<Instant>,
    ) -> Result<Self, BulkError> {
        let id = poll_fn(|cx| lane.poll_open(cx, options, by)).await?;
        // Dropped if there is no head: the stream is given up then.
        let stream = BulkWriter {
            lane,
            id,
            finished: false,
        };
        stream.lane.write(id, lane::head(&meta(id))?);
        Ok(stream)
    }

    /// The stream's number: at both ends the same, and no other stream of the
    /// link's has it, whoever opens it and for as long as the link is there.
    pub fn id(&self) -> u64 {
        self.id
    }

    /// The link the stream goes over.
    pub fn link_id(&self) -> LinkId {
        self.lane.link_id
    }

    /// Give the stream another [priority](BulkOptions::priority), with what of
    /// it has not left yet.
    pub fn set_priority(&self, priority: u8) {
        self.lane.set_priority(self.id, priority);
    }

    /// The same from elsewhere, also while a [`write`](Self::write) waits.
    pub fn priority_handle(&self) -> BulkPriority {
        BulkPriority {
            lane: Arc::downgrade(&self.lane),
            id: self.id,
        }
    }

    /// Append `data`, waiting while the stream holds as much as the path can
    /// use. The piece is taken whole, so pieces of 64 KB to a few MB are a
    /// good size. An error means that the stream is over.
    ///
    /// Cancelled while it waits, it has taken nothing.
    pub async fn write(&mut self, data: Vec<u8>) -> Result<(), BulkError> {
        poll_fn(|cx| self.lane.poll_room(cx, self.id)).await?;
        self.lane.write(self.id, data);
        Ok(())
    }

    /// End the stream, and wait until the peer's node has all of it. That is
    /// not yet its application: one that needs to know what was done with the
    /// stream says so itself.
    ///
    /// The stream goes on to its end if the wait is cancelled.
    pub async fn finish(mut self) -> Result<(), BulkError> {
        self.end();
        poll_fn(|cx| self.lane.poll_delivered(cx, self.id)).await
    }

    /// Give the stream up. The reader is told `code`.
    pub fn reset(mut self, code: u32) {
        self.finished = true;
        self.lane.reset(self.id, code.into());
    }

    fn end(&mut self) {
        if !std::mem::replace(&mut self.finished, true) {
            self.lane.finish(self.id);
        }
    }
}

/// Changes the priority of one stream ([`BulkWriter::priority_handle`]). It
/// keeps nothing alive: once the stream is over it does nothing.
#[derive(Clone)]
pub struct BulkPriority {
    lane: Weak<Lane>,
    id: u64,
}

impl BulkPriority {
    /// [`BulkWriter::set_priority`].
    pub fn set(&self, priority: u8) {
        if let Some(lane) = self.lane.upgrade() {
            lane.set_priority(self.id, priority);
        }
    }
}

impl Drop for BulkWriter {
    fn drop(&mut self) {
        if self.finished {
            self.lane.forget_writer(self.id);
        } else {
            self.lane.reset(self.id, 0);
        }
    }
}

impl AsyncWrite for BulkWriter {
    fn poll_write(
        self: Pin<&mut Self>,
        cx: &mut Context<'_>,
        buf: &[u8],
    ) -> Poll<io::Result<usize>> {
        let room = ready!(self.lane.poll_room(cx, self.id))?;
        let n = buf.len().min(room.min(COPY_MAX) as usize);
        self.lane.write(self.id, buf[..n].to_vec());
        Poll::Ready(Ok(n))
    }

    /// Nothing is held back, so there is nothing to flush.
    fn poll_flush(self: Pin<&mut Self>, _: &mut Context<'_>) -> Poll<io::Result<()>> {
        Poll::Ready(Ok(()))
    }

    /// [`finish`](BulkWriter::finish): ready when the peer's node has all.
    fn poll_shutdown(mut self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        self.end();
        Poll::Ready(Ok(ready!(self.lane.poll_delivered(cx, self.id))?))
    }
}
