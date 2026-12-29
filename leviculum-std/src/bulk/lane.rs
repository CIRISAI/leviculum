//! One link's bulk session as its task and the application share it.

use std::collections::{HashMap, VecDeque};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Waker};
use std::time::{Duration, Instant};

use leviculum_core::bulk::{Chunk, Event, Failure, Read, Session, LATE, REFUSED};
use leviculum_core::node::{BulkCipher, BulkLane, BulkRoute, BULK_HEADER_LEN};
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;
use tokio::sync::Notify;

use super::hub::Share;
use super::keys::Keys;
use super::{BulkError, BulkOptions, BulkStats, BULK_META_MAX};
use crate::sync_ext::MutexRecover;

/// Sealed packets that may wait for the task, in bytes: 20 ms at 3 Gbit/s.
/// Beyond it they are dropped, and the sender slows down.
const INBOX_MAX: usize = 8 << 20;
/// What one call of a reader takes at most, so that what is read ahead of
/// the application stays small.
const READ_MAX: usize = 256 * 1024;
/// How long a peer that did not answer is not asked again. With a key of the
/// hosts' not for long: the other one has it, or will have it soon.
const ASK_AGAIN_US: u64 = 60_000_000;
const ASK_AGAIN_SOON_US: u64 = 1_000_000;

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
    /// Which of the node's it is, of all there ever were.
    pub(super) number: u64,
    /// The link, as the application knows it.
    pub(super) link_id: LinkId,
    /// And as its packets name it.
    pub(super) wire_id: LinkId,
    pub(super) header: [u8; BULK_HEADER_LEN],
    keys: Mutex<Keys>,
    /// Where its packets went when the session began.
    pub(super) first_route: BulkRoute,
    /// The session's clock counts from here.
    born: Instant,
    /// How long to wait for the peer's first packet.
    answer_us: u64,
    inbox: Mutex<Inbox>,
    /// There is something for the task to do.
    pub(super) wake: Arc<Notify>,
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
    /// How important what is that it waits with for room in the node's queue.
    pub(super) waits_with: Option<u8>,
    /// When an opener stops waiting for the peer's first packet, and from
    /// then on when the next may ask again.
    answer_by: Option<u64>,
    ask_again_at: u64,
    openers: Vec<Opener>,
    writers: HashMap<u64, Writing>,
    readers: HashMap<u64, Reading>,
    /// Incoming streams whose head is whole and that nobody has taken.
    untaken: usize,
}

/// Somebody waits for a stream to open, until this time at the longest.
struct Opener {
    waker: Waker,
    by: Option<u64>,
}

#[derive(Default)]
struct Writing {
    waker: Option<Waker>,
    /// Delivered, or over with this code: stopped by the peer, or [`LATE`].
    outcome: Option<Result<(), u64>>,
}

#[derive(Default)]
struct Reading {
    waker: Option<Waker>,
    /// The stream's head as far as it is here; `None` once that is whole.
    head: Option<Head>,
}

#[derive(Default)]
struct Head {
    bytes: Vec<u8>,
    /// Bytes read that the peer has no credit for again.
    kept: u64,
}

/// An incoming stream whose head has arrived.
pub(super) struct Arrival {
    pub(super) id: u64,
    pub(super) meta: Vec<u8>,
    /// What came with the head.
    pub(super) rest: Chunk,
    /// The bytes of both: they count against what the peer may send until the
    /// application takes the stream ([`Lane::release`]).
    pub(super) kept: u64,
}

/// What is left to do for the task when it has let the state go.
#[derive(Default)]
pub(super) struct Happened {
    pub(super) wakers: Vec<Waker>,
    pub(super) arrivals: Vec<Arrival>,
}

impl Lane {
    pub(super) fn new(
        number: u64,
        link: BulkLane,
        first_route: BulkRoute,
        session: Session,
        share: Share,
        answer: Duration,
    ) -> Self {
        Lane {
            number,
            link_id: link.link_id,
            wire_id: link.wire_id,
            header: link.header(),
            keys: Mutex::new(Keys::new(link.cipher)),
            first_route,
            born: Instant::now(),
            answer_us: answer.as_micros() as u64,
            inbox: Mutex::default(),
            wake: Arc::default(),
            state: Mutex::new(State {
                session,
                share,
                relieved: 0,
                ended: None,
                sleeps_until: 0,
                waits_with: None,
                answer_by: None,
                ask_again_at: 0,
                openers: Vec::new(),
                writers: HashMap::new(),
                readers: HashMap::new(),
                untaken: 0,
            }),
        }
    }

    pub(super) fn now_us(&self) -> u64 {
        self.born.elapsed().as_micros() as u64
    }

    pub(super) fn at(&self, us: u64) -> Instant {
        self.born + Duration::from_micros(us)
    }

    /// What the session's clock says at `at`.
    pub(super) fn us(&self, at: Instant) -> u64 {
        at.saturating_duration_since(self.born).as_micros() as u64
    }

    pub(super) fn state(&self) -> crate::sync_ext::TrackedGuard<'_, State> {
        self.state.lock_recover()
    }

    pub(super) fn stats(&self) -> BulkStats {
        self.state().session.stats()
    }

    /// The host has given the link another key. A peer that did not answer may
    /// have this one.
    pub(super) fn renew(&self, cipher: BulkCipher, now: Instant) {
        self.keys.lock_recover().renew(cipher, now);
        self.state().ask_again_at = 0;
    }

    /// What to seal with. To be asked for when there is something to seal, so
    /// that what was written after [`Self::renew`] never is under the old one.
    pub(super) fn keys(&self) -> Keys {
        self.keys.lock_recover().clone()
    }

    // The task's side.

    /// Open `packets` where they lie.
    pub(super) fn open<'a>(&self, packets: impl Iterator<Item = &'a mut Inbound>) {
        let now = Instant::now();
        let keys = {
            let mut keys = self.keys.lock_recover();
            keys.forget(now);
            keys.clone()
        };
        for packet in packets {
            packet.opened = keys.open(&mut packet.buf[packet.token_at..], now);
        }
    }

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
        state.let_go();
        state.wake_all(&mut happened);
        drop(state);
        happened.wakers.into_iter().for_each(Waker::wake);
    }

    // The application's side.

    /// The state, for a call that may give the session something to send.
    fn state_by_now(&self) -> crate::sync_ext::TrackedGuard<'_, State> {
        let mut state = self.state();
        state.session.set_now(self.now_us());
        state
    }

    /// After a call that may have given the session something to send: wake
    /// the task if it would sleep through it.
    fn nudge(&self, state: &State) {
        let now = self.now_us();
        let sooner = |at: u64| at < state.sleeps_until;
        let next = state.session.next_stream();
        let asks_for_room = match state.waits_with {
            // There may be some for this, or it goes before others that wait.
            Some(waits) => next.is_some_and(|(priority, _)| priority < waits),
            // It has no place in line, and how much there was it saw when it had
            // nothing to send.
            None => state.session.waits_for_room(now).is_some(),
        };
        if state.session.is_due(now)
            || state.session.next_timeout().is_some_and(sooner)
            || asks_for_room
        {
            self.wake.notify_one();
        }
    }

    /// Open a stream, once the peer has answered on this link and takes one
    /// more, and before `by`.
    pub(super) fn poll_open(
        &self,
        cx: &mut Context<'_>,
        options: BulkOptions,
        by: Option<Instant>,
    ) -> Poll<Result<u64, BulkError>> {
        let mut state = self.state();
        if let Some(why) = state.over() {
            return Poll::Ready(Err(why));
        }
        let now = self.now_us();
        let by = by.map(|by| self.us(by));
        if by.is_some_and(|by| now >= by) {
            return Poll::Ready(Err(BulkError::Late));
        }
        if state.session.answered() {
            if let Some(id) = state.session.open(options.priority, now) {
                state.session.set_group(id, options.group);
                state.session.set_deadline(id, by);
                state.writers.insert(id, Writing::default());
                return Poll::Ready(Ok(id));
            }
        } else {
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
                let pause = match self.keys.lock_recover().are_the_hosts() {
                    true => ASK_AGAIN_SOON_US,
                    false => ASK_AGAIN_US,
                };
                state.ask_again_at = now + self.answer_us + pause;
                self.wake.notify_one();
            }
        }
        state.remember_opener(cx, by);
        // The task tells the openers when their time is over.
        if by.is_some_and(|by| by < state.sleeps_until) {
            self.wake.notify_one();
        }
        Poll::Pending
    }

    pub(super) fn set_priority(&self, id: u64, priority: u8) {
        let mut state = self.state_by_now();
        state.session.set_priority(id, priority);
        self.nudge(&state);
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
        let mut state = self.state_by_now();
        state.session.write(id, data);
        self.nudge(&state);
    }

    pub(super) fn finish(&self, id: u64) {
        let mut state = self.state_by_now();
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
        let mut state = self.state_by_now();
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
                Read::Reset(LATE) => {
                    state.readers.remove(&id);
                    break Poll::Ready(Err(BulkError::Late));
                }
                Read::Reset(code) => {
                    state.readers.remove(&id);
                    let code = u32::try_from(code).unwrap_or(u32::MAX);
                    break Poll::Ready(Err(BulkError::Reset(code)));
                }
                Read::Gone => {
                    state.readers.remove(&id);
                    let why = state.over().unwrap_or(BulkError::LinkClosed);
                    break Poll::Ready(Err(why));
                }
            }
        };
        state.let_go();
        self.nudge(&state);
        found
    }

    /// The application took a stream: the peer may send others in place of
    /// what was kept of its beginning.
    pub(super) fn release(&self, bytes: u64) {
        let mut state = self.state();
        state.untaken = state.untaken.saturating_sub(1);
        state.session.release(bytes);
        state.relieve();
        self.nudge(&state);
    }

    /// Want no more of a stream; the writer is told `code`.
    pub(super) fn stop(&self, id: u64, code: u64) {
        let mut state = self.state();
        state.readers.remove(&id);
        state.session.stop(id, code);
        state.let_go();
        self.nudge(&state);
    }
}

impl State {
    /// Whoever polls with `cx` waits for a stream. One that waits for several
    /// is told when the first of them is late.
    fn remember_opener(&mut self, cx: &Context<'_>, by: Option<u64>) {
        let known = |o: &&mut Opener| o.waker.will_wake(cx.waker());
        match self.openers.iter_mut().find(known) {
            Some(opener) => opener.by = opener.by.into_iter().chain(by).min(),
            None => self.openers.push(Opener {
                waker: cx.waker().clone(),
                by,
            }),
        }
    }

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
            Some(Err(LATE)) => Some(BulkError::Late),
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
    ///
    /// The same goes for a stream whose head is not whole yet, for then
    /// nobody can take it: unless others are there to be taken first, which
    /// makes room as well.
    pub(super) fn relieve(&mut self) {
        if self.over().is_some() {
            return self.let_go();
        }
        let left = self.session.relief();
        self.share.shrink(self.relieved.saturating_sub(left));
        self.relieved = left;
        let heads = self.untaken == 0;
        let waits = |r: &Reading| r.waker.is_some() || heads && r.head.is_some();
        let waiting = self.readers.iter().filter(|(_, r)| waits(r));
        let wanted = self.session.starved(waiting.map(|(id, _)| *id));
        if let Some(bytes) = wanted.filter(|bytes| self.share.grow(*bytes)) {
            self.session.relieve(bytes);
            self.relieved += bytes;
        }
    }

    /// Once nothing more can come, the session needs memory for no more than
    /// what lies here unread.
    fn let_go(&mut self) {
        if self.over().is_some() {
            self.share.keep(self.session.held() as u64);
        }
    }

    /// When the task has to look at the openers again.
    pub(super) fn openers_deadline(&self) -> Option<u64> {
        let first = self.openers.iter().filter_map(|o| o.by).min();
        self.answer_by
            .filter(|_| !self.openers.is_empty() && !self.session.answered())
            .into_iter()
            .chain(first)
            .min()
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
                    let head = Some(Head::default());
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
                Event::Late(id) => self.writer_done(id, Err(LATE), happened),
                Event::MayOpen => {}
            }
        }
        // Openers wait for the peer's first packet, or for its leave.
        let decided = match self.session.answered() {
            true => self.session.may_open(),
            false => self.answer_by.is_some_and(|by| now >= by),
        };
        if self.over().is_some() {
            self.let_go();
            self.wake_all(happened);
        } else {
            let over = |o: &mut Opener| decided || o.by.is_some_and(|by| now >= by);
            let over = self.openers.extract_if(.., over);
            happened.wakers.extend(over.map(|o| o.waker));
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
        happened
            .wakers
            .extend(self.openers.drain(..).map(|o| o.waker));
    }

    /// Go on with the head of an incoming stream: the length of its metadata
    /// in two bytes, and the metadata.
    fn read_head(&mut self, id: u64, happened: &mut Happened) {
        let Some(head) = self.readers.get_mut(&id).and_then(|r| r.head.as_mut()) else {
            return;
        };
        loop {
            match self.session.read_keep(id) {
                Read::Chunk(mut chunk) => {
                    head.kept += chunk.len() as u64;
                    let bytes = &mut head.bytes;
                    while let Some(more) = head_wants(bytes).filter(|_| !chunk.is_empty()) {
                        let more = more.min(chunk.len());
                        bytes.extend_from_slice(&chunk[..more]);
                        chunk.advance(more);
                    }
                    if head_wants(bytes).is_none() {
                        self.untaken += 1;
                        happened.arrivals.push(Arrival {
                            id,
                            meta: bytes.split_off(2),
                            rest: chunk,
                            kept: head.kept,
                        });
                        self.readers.insert(id, Reading::default());
                        return;
                    }
                }
                Read::Pending => return,
                // Over before it began: nothing to give the application.
                Read::End | Read::Reset(_) | Read::Gone => {
                    self.session.release(head.kept);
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

#[cfg(test)]
impl Lane {
    /// What the node has promised to hold, or holds.
    pub(super) fn promised(&self) -> u64 {
        self.state().share.promised()
    }

    /// How many streams the lane has a reader's entry for.
    pub(super) fn readers(&self) -> usize {
        self.state().readers.len()
    }
}
