//! One link's bulk session as its task and the application share it.

use std::collections::{HashMap, VecDeque};
use std::sync::Mutex;
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use leviculum_core::bulk::{Chunk, Event, Failure, Read, Session};
use leviculum_core::crypto::TokenCipher;
use leviculum_core::node::{BulkLane, BulkRoute, BULK_HEADER_LEN};
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;
use tokio::sync::Notify;

use super::hub::Share;
use super::{BulkError, BulkStats, BULK_META_MAX};
use crate::sync_ext::MutexRecover;

/// Sealed packets that may wait for the task, in bytes: 20 ms at 3 Gbit/s.
/// Beyond it they are dropped, and the sender slows down.
const INBOX_MAX: usize = 8 << 20;
/// What one call of a reader takes at most, so that what is read ahead of
/// the application stays small.
const READ_MAX: usize = 256 * 1024;
/// The code a stream is stopped with that nobody takes. Codes up to
/// `u32::MAX` are the applications'.
pub(super) const REFUSED: u64 = 1 << 32;
/// How long a peer that did not answer is not asked again.
const ASK_AGAIN_US: u64 = 60_000_000;

/// A sealed packet on its way to the session.
pub(super) struct Inbound {
    pub(super) interface: InterfaceId,
    pub(super) buf: Vec<u8>,
    /// Where the token begins in `buf`.
    pub(super) token_at: usize,
    /// The length of what was in it, once it is open.
    pub(super) opened: usize,
}

#[derive(Default)]
struct Inbox {
    packets: VecDeque<Inbound>,
    bytes: usize,
    /// The link is gone: take what is here and end.
    closed: Option<BulkError>,
}

pub(super) struct Lane {
    /// The link, as the application knows it.
    pub(super) link_id: LinkId,
    /// And as its packets name it.
    pub(super) wire_id: LinkId,
    pub(super) header: [u8; BULK_HEADER_LEN],
    pub(super) cipher: TokenCipher,
    /// Where its packets went when the session began.
    pub(super) first_route: BulkRoute,
    /// The session's clock counts from here.
    born: Instant,
    /// How long to wait for the peer's first packet.
    answer_us: u64,
    inbox: Mutex<Inbox>,
    /// There is something for the task to do.
    pub(super) wake: Notify,
    state: Mutex<State>,
}

/// The session, and who waits for what of it.
pub(super) struct State {
    pub(super) session: Session,
    /// What the session has promised to hold, of what the node may.
    share: Share,
    /// Of that, what a reader that waited was given beyond the windows.
    relieved: u64,
    /// The link is gone, or the node.
    ended: Option<BulkError>,
    /// Until when the task sleeps if nobody wakes it.
    pub(super) sleeps_until: u64,
    /// When an opener stops waiting for the peer's first packet, and from
    /// then on when the next may ask again.
    answer_by: Option<u64>,
    ask_again_at: u64,
    openers: Vec<Waker>,
    writers: HashMap<u64, Writing>,
    readers: HashMap<u64, Reading>,
}

#[derive(Default)]
struct Writing {
    waker: Option<Waker>,
    /// Delivered, or stopped by the peer with this code.
    outcome: Option<Result<(), u64>>,
}

#[derive(Default)]
struct Reading {
    waker: Option<Waker>,
    /// The stream's head as far as it is here; `None` once the application
    /// has the stream.
    head: Option<Vec<u8>>,
}

/// An incoming stream whose head has arrived.
pub(super) struct Arrival {
    pub(super) id: u64,
    pub(super) meta: Vec<u8>,
    /// What came with the head.
    pub(super) rest: Chunk,
}

/// What is left to do for the task when it has let the state go.
#[derive(Default)]
pub(super) struct Happened {
    pub(super) wakers: Vec<Waker>,
    pub(super) arrivals: Vec<Arrival>,
}

impl Lane {
    pub(super) fn new(
        link: BulkLane,
        first_route: BulkRoute,
        session: Session,
        share: Share,
        answer: Duration,
    ) -> Self {
        Lane {
            link_id: link.link_id,
            wire_id: link.wire_id,
            header: link.header(),
            cipher: link.cipher,
            first_route,
            born: Instant::now(),
            answer_us: answer.as_micros() as u64,
            inbox: Mutex::default(),
            wake: Notify::new(),
            state: Mutex::new(State {
                session,
                share,
                relieved: 0,
                ended: None,
                sleeps_until: 0,
                answer_by: None,
                ask_again_at: 0,
                openers: Vec::new(),
                writers: HashMap::new(),
                readers: HashMap::new(),
            }),
        }
    }

    pub(super) fn now_us(&self) -> u64 {
        self.born.elapsed().as_micros() as u64
    }

    pub(super) fn at(&self, us: u64) -> Instant {
        self.born + Duration::from_micros(us)
    }

    pub(super) fn state(&self) -> crate::sync_ext::TrackedGuard<'_, State> {
        self.state.lock_recover()
    }

    pub(super) fn stats(&self) -> BulkStats {
        self.state().session.stats()
    }

    // The task's side.

    /// Put a packet where the task finds it; the caller wakes it.
    pub(super) fn push(&self, packet: Inbound) {
        let mut inbox = self.inbox.lock_recover();
        if inbox.bytes < INBOX_MAX {
            inbox.bytes += packet.buf.len();
            inbox.packets.push_back(packet);
        }
    }

    /// Take the packets that wait, for `taken`, which is empty. Says whether
    /// the link has closed.
    pub(super) fn take_inbox(&self, taken: &mut VecDeque<Inbound>) -> bool {
        let mut inbox = self.inbox.lock_recover();
        std::mem::swap(&mut inbox.packets, taken);
        inbox.bytes = 0;
        inbox.closed.is_some()
    }

    /// The link closed. The session's task takes in what has arrived and
    /// then ends the session ([`Self::end_if_closed`]); `now` does it here,
    /// for want of a task.
    pub(super) fn close(&self, why: BulkError, now: bool) {
        self.inbox.lock_recover().closed = Some(why);
        self.wake.notify_one();
        if now {
            self.end_if_closed();
        }
    }

    /// If the link has closed: nothing will arrive or leave any more. What
    /// has arrived can still be read.
    pub(super) fn end_if_closed(&self) {
        let Some(why) = self.inbox.lock_recover().closed else {
            return;
        };
        let mut happened = Happened::default();
        let mut state = self.state();
        state.ended = Some(why);
        state.share.give_back();
        state.wake_all(&mut happened);
        drop(state);
        happened.wakers.into_iter().for_each(Waker::wake);
    }

    // The application's side.

    /// After a call that may have given the session something to send: wake
    /// the task if it would sleep through it.
    fn nudge(&self, state: &State) {
        let now = self.now_us();
        let sooner = |at: u64| at < state.sleeps_until;
        if state.session.is_due(now) || state.session.next_timeout().is_some_and(sooner) {
            self.wake.notify_one();
        }
    }

    /// Open a stream, once the peer has answered on this link and takes one
    /// more.
    pub(super) fn poll_open(
        &self,
        cx: &mut Context<'_>,
        priority: u8,
    ) -> Poll<Result<u64, BulkError>> {
        let mut state = self.state();
        if let Some(why) = state.over() {
            return Poll::Ready(Err(why));
        }
        if state.session.answered() {
            if let Some(id) = state.session.open(priority) {
                state.writers.insert(id, Writing::default());
                return Poll::Ready(Ok(id));
            }
        } else {
            let now = self.now_us();
            match state.answer_by {
                Some(by) if now >= by => {
                    if now < state.ask_again_at {
                        return Poll::Ready(Err(BulkError::Unsupported));
                    }
                    state.answer_by = None;
                }
                _ => {}
            }
            if state.answer_by.is_none() {
                state.answer_by = Some(now + self.answer_us);
                state.ask_again_at = now + self.answer_us + ASK_AGAIN_US;
                self.wake.notify_one();
            }
        }
        remember(&mut state.openers, cx);
        Poll::Pending
    }

    /// How much a stream takes now; more than nothing.
    pub(super) fn poll_room(&self, cx: &mut Context<'_>, id: u64) -> Poll<Result<u64, BulkError>> {
        let mut state = self.state();
        if let Some(why) = state.writer_over(id) {
            return Poll::Ready(Err(why));
        }
        match state.session.room(id) {
            Some(0) => {}
            Some(room) => return Poll::Ready(Ok(room)),
            // Finished: the caller's mistake, and nothing will change it.
            None => return Poll::Ready(Err(BulkError::Failed("written after its end"))),
        }
        state.writers.entry(id).or_default().waker = Some(cx.waker().clone());
        Poll::Pending
    }

    pub(super) fn write(&self, id: u64, data: Vec<u8>) {
        let mut state = self.state();
        state.session.write(id, data);
        self.nudge(&state);
    }

    pub(super) fn finish(&self, id: u64) {
        let mut state = self.state();
        state.session.finish(id);
        self.nudge(&state);
    }

    /// Resolves when the peer has everything of a finished stream.
    pub(super) fn poll_delivered(
        &self,
        cx: &mut Context<'_>,
        id: u64,
    ) -> Poll<Result<(), BulkError>> {
        let mut state = self.state();
        let outcome = state.writers.get(&id).and_then(|w| w.outcome);
        if outcome == Some(Ok(())) {
            return Poll::Ready(Ok(()));
        }
        if let Some(why) = state.writer_over(id) {
            return Poll::Ready(Err(why));
        }
        state.writers.entry(id).or_default().waker = Some(cx.waker().clone());
        Poll::Pending
    }

    /// The writer is through with a stream it finished.
    pub(super) fn forget_writer(&self, id: u64) {
        self.state().writers.remove(&id);
    }

    /// Give a stream up; the reader is told `code`.
    pub(super) fn reset(&self, id: u64, code: u64) {
        let mut state = self.state();
        state.writers.remove(&id);
        state.session.reset(id, code);
        self.nudge(&state);
    }

    /// Take what has arrived of a stream, up to [`READ_MAX`], for `ready`,
    /// which is empty. `false` when the stream ends with that.
    pub(super) fn poll_read(
        &self,
        cx: &mut Context<'_>,
        id: u64,
        ready: &mut VecDeque<Chunk>,
    ) -> Poll<Result<bool, BulkError>> {
        let mut state = self.state();
        let mut bytes = 0;
        let found = loop {
            match state.session.read(id) {
                Read::Chunk(chunk) => {
                    bytes += chunk.len();
                    ready.push_back(chunk);
                    if bytes >= READ_MAX {
                        break Poll::Ready(Ok(true));
                    }
                }
                Read::Pending if !ready.is_empty() => break Poll::Ready(Ok(true)),
                Read::Pending => {
                    if let Some(why) = state.over() {
                        break Poll::Ready(Err(why));
                    }
                    state.readers.entry(id).or_default().waker = Some(cx.waker().clone());
                    state.relieve();
                    break Poll::Pending;
                }
                Read::End => {
                    state.readers.remove(&id);
                    break Poll::Ready(Ok(false));
                }
                Read::Reset(code) => {
                    state.readers.remove(&id);
                    let code = u32::try_from(code).unwrap_or(u32::MAX);
                    break Poll::Ready(Err(BulkError::Reset(code)));
                }
                Read::Gone => {
                    let why = state.over().unwrap_or(BulkError::LinkClosed);
                    break Poll::Ready(Err(why));
                }
            }
        };
        self.nudge(&state);
        found
    }

    /// Want no more of a stream; the writer is told `code`.
    pub(super) fn stop(&self, id: u64, code: u64) {
        let mut state = self.state();
        state.readers.remove(&id);
        state.session.stop(id, code);
        self.nudge(&state);
    }
}

/// Keep `cx`'s waker among `wakers`, once.
fn remember(wakers: &mut Vec<Waker>, cx: &Context<'_>) {
    if !wakers.iter().any(|w| w.will_wake(cx.waker())) {
        wakers.push(cx.waker().clone());
    }
}

impl State {
    /// Why nothing more comes of the session, if so.
    fn over(&self) -> Option<BulkError> {
        self.ended.or_else(|| {
            Some(BulkError::Failed(match self.session.failure()? {
                Failure::Broken(why) => why,
                Failure::Closed(_) => "the peer ended it",
            }))
        })
    }

    fn writer_over(&self, id: u64) -> Option<BulkError> {
        match self.writers.get(&id).and_then(|w| w.outcome) {
            Some(Err(code)) => {
                Some(u32::try_from(code).map_or(BulkError::Refused, BulkError::Stopped))
            }
            _ => self.over(),
        }
    }

    /// Let the session promise its peer more, if it wants to and the node has
    /// it to give.
    pub(super) fn widen(&mut self) {
        let wanted = self.session.window_wanted();
        if wanted.is_some_and(|bytes| self.share.grow(bytes)) {
            self.session.widen();
        }
    }

    /// A reader that waits for a stream while what lies unread of others
    /// uses up all the session takes would wait for ever: it reads its
    /// streams one after another. Give it room, as long as the node has
    /// memory to promise, and take back what was read since.
    pub(super) fn relieve(&mut self) {
        let left = self.session.relief();
        self.share.shrink(self.relieved.saturating_sub(left));
        self.relieved = left;
        let waiting = self.readers.iter().filter(|(_, r)| r.waker.is_some());
        let wanted = waiting
            .map(|(id, _)| *id)
            .find_map(|id| self.session.starved(id));
        if let Some(bytes) = wanted.filter(|bytes| self.share.grow(*bytes)) {
            self.session.relieve(bytes);
            self.relieved += bytes;
        }
    }

    /// When the task has to look at the openers again.
    pub(super) fn answer_deadline(&self) -> Option<u64> {
        self.answer_by
            .filter(|_| !self.openers.is_empty() && !self.session.answered())
    }

    /// Whether the session is to say nothing, for a peer that did not answer
    /// and is not being asked: it would go on asking for ever.
    pub(super) fn is_silent(&self, now: u64) -> bool {
        !self.session.answered() && self.answer_by.is_none_or(|by| now >= by)
    }

    /// Tell the application what became of its streams. `accepts` says
    /// whether anybody takes incoming ones.
    pub(super) fn settle(&mut self, now: u64, accepts: bool, happened: &mut Happened) {
        while let Some(event) = self.session.next_event() {
            match event {
                Event::Incoming(id) if accepts => {
                    let head = Some(Vec::new());
                    self.readers.insert(id, Reading { waker: None, head });
                    self.read_head(id, happened);
                }
                Event::Incoming(id) => self.session.stop(id, REFUSED),
                Event::Readable(id) => match self.readers.get_mut(&id) {
                    Some(reading) if reading.head.is_some() => self.read_head(id, happened),
                    Some(reading) => happened.wakers.extend(reading.waker.take()),
                    None => {}
                },
                Event::Writable(id) => {
                    if let Some(writing) = self.writers.get_mut(&id) {
                        happened.wakers.extend(writing.waker.take());
                    }
                }
                Event::Delivered(id) => self.writer_done(id, Ok(()), happened),
                Event::Stopped { id, code } => self.writer_done(id, Err(code), happened),
                Event::MayOpen => {}
            }
        }
        // Openers wait for the peer's first packet, or for its leave.
        let decided = match self.session.answered() {
            true => self.session.may_open(),
            false => self.answer_by.is_some_and(|by| now >= by),
        };
        if self.over().is_some() {
            self.wake_all(happened);
        } else if decided {
            happened.wakers.append(&mut self.openers);
        }
    }

    fn writer_done(&mut self, id: u64, outcome: Result<(), u64>, happened: &mut Happened) {
        if let Some(writing) = self.writers.get_mut(&id) {
            writing.outcome = Some(outcome);
            happened.wakers.extend(writing.waker.take());
        }
    }

    fn wake_all(&mut self, happened: &mut Happened) {
        let writers = self.writers.values_mut().filter_map(|w| w.waker.take());
        happened.wakers.extend(writers);
        let readers = self.readers.values_mut().filter_map(|r| r.waker.take());
        happened.wakers.extend(readers);
        happened.wakers.append(&mut self.openers);
    }

    /// Go on with the head of an incoming stream: the length of its metadata
    /// in two bytes, and the metadata.
    fn read_head(&mut self, id: u64, happened: &mut Happened) {
        let Some(head) = self.readers.get_mut(&id).and_then(|r| r.head.as_mut()) else {
            return;
        };
        loop {
            match self.session.read(id) {
                Read::Chunk(mut chunk) => {
                    while let Some(more) = head_wants(head).filter(|_| !chunk.is_empty()) {
                        let more = more.min(chunk.len());
                        head.extend_from_slice(&chunk[..more]);
                        chunk.advance(more);
                    }
                    if head_wants(head).is_none() {
                        let meta = head.split_off(2);
                        let rest = chunk;
                        happened.arrivals.push(Arrival { id, meta, rest });
                        self.readers.insert(id, Reading::default());
                        return;
                    }
                }
                Read::Pending => return,
                // Over before it began: nothing to give the application.
                Read::End | Read::Reset(_) | Read::Gone => {
                    self.readers.remove(&id);
                    return;
                }
            }
        }
    }
}

/// How many bytes a head still wants, as far as can be told; `None` when it
/// is whole.
fn head_wants(head: &[u8]) -> Option<usize> {
    let whole = match head {
        [a, b, ..] => 2 + usize::from(u16::from_be_bytes([*a, *b])),
        _ => 2,
    };
    (head.len() < whole).then(|| whole - head.len())
}

/// What a stream with `meta` begins with.
pub(super) fn head(meta: &[u8]) -> Result<Vec<u8>, BulkError> {
    let len = u16::try_from(meta.len()).map_err(|_| BulkError::MetaTooLong)?;
    debug_assert!(meta.len() <= BULK_META_MAX);
    Ok([&len.to_be_bytes()[..], meta].concat())
}
