//! What a session's task does: open what arrived, let the session decide,
//! seal what it wants sent, and hand that to the link's interface.
//!
//! All cryptography happens here, outside every lock. The session's lock is
//! held while it takes in a batch and writes the next one.

use std::cell::RefCell;
use std::collections::VecDeque;
use std::sync::{Arc, TryLockError};
use std::time::Duration;

use leviculum_core::bulk::{Packet, Taken};
use leviculum_core::constants::AES_BLOCK_SIZE;
use leviculum_core::crypto::{token_len, Unsealed};
use leviculum_core::node::{BulkRoute, BULK_HEADER_LEN};
use leviculum_core::transport::InterfaceId;
use rand_core::RngCore;
use tokio::time::Instant;

use super::hub::Hub;
use super::lane::{Happened, Inbound, Lane};
use super::stream::BulkReader;
use super::BulkError;
use crate::driver::{dispatch_committed, ActionTx};
use crate::egress::{Desk, Left, Offered, Port, StreamPacket};
use crate::sync_ext::MutexRecover;

/// A token begins with its IV.
const IV: usize = AES_BLOCK_SIZE;
/// Packets sealed at a time: what one system call sends.
const BATCH: usize = 64;
/// Packets opened at a time, so that a flood of them does not keep the
/// session from answering.
const INTAKE: usize = 256;
/// How often a busy session asks where its packets go.
const ROUTE_EVERY: Duration = Duration::from_millis(10);
/// How often it tells the node that the link is alive.
const REPORT_EVERY: Duration = Duration::from_secs(1);
/// How long to wait for an interface that has no room and may not say when
/// it has.
const ROOM_WAIT: Duration = Duration::from_millis(1);
/// How long to wait for an interface to come back.
const GONE_WAIT: Duration = Duration::from_millis(50);

thread_local! {
    /// Room for a batch of packets, each built in place. All sessions of a
    /// thread take turns with it: a megabyte or more is too much for each of
    /// ten thousand links.
    static PLAIN: RefCell<Vec<u8>> = const { RefCell::new(Vec::new()) };
}

/// Run `lane`'s session until its link closes.
pub(super) async fn run(hub: Arc<Hub>, lane: Arc<Lane>, actions: ActionTx) {
    let _served = Served(Arc::clone(&lane));
    let mut worker = Worker::new(hub, lane, actions);
    loop {
        worker.find_port();
        let next = worker.turn();
        worker.report().await;
        let blocked = worker.send().await;
        match next {
            Next::Ended => return,
            Next::Now => {}
            Next::Batch if blocked == Blocked::No => {}
            Next::Batch => worker.rest(None, blocked).await,
            Next::At(at) => worker.rest(at, blocked).await,
        }
        // Others on this thread get their turn, also when what this one waited
        // for was there already: in a busy session it always is.
        tokio::task::yield_now().await;
    }
}

/// When there is something to do again, as far as the session knows.
enum Next {
    /// More has arrived than was looked at.
    Now,
    /// As soon as the batch written has left.
    Batch,
    /// At this time, or not before somebody wakes the task.
    At(Option<u64>),
    /// Never: the link is gone.
    Ended,
}

/// What keeps packets from leaving.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Blocked {
    No,
    /// The interface has no room.
    Full,
    /// There is no interface.
    Gone,
}

struct Worker {
    hub: Arc<Hub>,
    lane: Arc<Lane>,
    actions: ActionTx,
    route: BulkRoute,
    route_at: Option<Instant>,
    port: Option<Port>,
    /// What the queue for the node's uplink says, and what it said that the
    /// session was not told of yet.
    desk: Arc<Desk>,
    left: Vec<Left>,
    arrived: VecDeque<Inbound>,
    lens: Vec<Packet>,
    /// Sealed packets that wait for the interface, and ones that only
    /// acknowledge, which go ahead.
    leaving: VecDeque<StreamPacket>,
    answers: VecDeque<StreamPacket>,
    /// Interfaces the peer was heard on that the node was not told of yet,
    /// the ones it was in the last [`REPORT_EVERY`], and whether anything
    /// was sent since.
    heard: Vec<InterfaceId>,
    reported: Vec<InterfaceId>,
    sent: bool,
    reported_at: Instant,
}

impl Worker {
    fn new(hub: Arc<Hub>, lane: Arc<Lane>, actions: ActionTx) -> Self {
        Worker {
            route: lane.first_route,
            route_at: None,
            port: None,
            desk: Desk::new(Arc::clone(&lane.wake)),
            left: Vec::new(),
            arrived: VecDeque::new(),
            lens: Vec::with_capacity(BATCH),
            leaving: VecDeque::with_capacity(BATCH),
            answers: VecDeque::new(),
            heard: Vec::new(),
            reported: Vec::new(),
            sent: false,
            reported_at: Instant::now(),
            hub,
            lane,
            actions,
        }
    }

    /// Find the interface that the link's packets go to. `None` if there is
    /// none, or if the node puts an access code on them.
    fn find_port(&mut self) {
        self.find_route();
        if self.port.is_none() {
            let interface = self.route.interface.filter(|_| !self.route.masked);
            self.port = interface.and_then(|id| self.hub.egress.port(id));
        }
    }

    /// Ask the node where the link's packets go. Never waits for the node: it
    /// may be busy, and the old answer is good for a while.
    fn find_route(&mut self) {
        if self.route_at.is_some_and(|at| at.elapsed() < ROUTE_EVERY) {
            return;
        }
        let core = match self.hub.core.try_lock() {
            Ok(core) => core,
            Err(TryLockError::Poisoned(core)) => core.into_inner(),
            Err(TryLockError::WouldBlock) => return,
        };
        let route = Hub::route(&core, &self.lane.wire_id);
        drop(core);
        self.route_at = Some(Instant::now());
        // Without a link the news is on its way to the inbox. No link's
        // packets become too small for streams.
        let Some(route) = route else {
            return;
        };
        let old = std::mem::replace(&mut self.route, route);
        if old.masked != route.masked {
            self.port = None;
        }
        if (old.interface, old.mdu) != (route.interface, route.mdu) {
            self.port = None;
            let now = self.lane.now_us();
            self.lane.state().session.path_changed(route.mdu, now);
        }
    }

    /// Take in what arrived and seal what is to go.
    fn turn(&mut self) -> Next {
        let mut closed = false;
        if self.arrived.is_empty() {
            closed = self.lane.take_inbox(&mut self.arrived);
        }
        // Opened where they are; one that does not open is nobody's.
        let batch = self.arrived.len().min(INTAKE);
        for packet in self.arrived.range_mut(..batch) {
            let token = &mut packet.buf[packet.token_at..];
            let opened = self.lane.cipher.open(token);
            packet.opened = opened.map_or(0, |plain| plain.len());
        }

        // After the inbox, so that the session hears that a packet left
        // before it sees the answer.
        let egress = &self.hub.egress;
        let room = egress.look(self.port.as_ref(), &self.desk, &mut self.left);

        let accepts = self.hub.accepts();
        let mut happened = Happened::default();
        let mdu = self.route.mdu;
        let stride = BULK_HEADER_LEN + token_len(mdu);
        let mut plain = PLAIN.take();
        let next = {
            let mut state = self.lane.state();
            let now = self.lane.now_us();
            for left in self.left.drain(..) {
                let yielded = left.yielded.as_micros() as u64;
                let at = self.lane.us(left.at);
                state.session.left(left.number, at, yielded);
            }
            state.session.set_room_at_home(room);
            for packet in self.arrived.drain(..batch) {
                if packet.opened == 0 {
                    continue;
                }
                let from = packet.token_at + IV;
                let at = from..from + packet.opened;
                let taken = state.session.handle_in(packet.buf, at, now);
                if taken == Taken::Fresh && !self.heard.contains(&packet.interface) {
                    self.heard.push(packet.interface);
                }
            }
            state.widen();
            state.relieve();
            let own = state.session.traffic(now);
            state
                .session
                .set_company(self.hub.meet(self.lane.number, own));
            let silent = state.is_silent(now);
            // One batch at a time: what waits here was sent as far as the
            // session knows, and ages.
            if !silent && self.leaving.is_empty() {
                for _ in 0..4 {
                    if state.session.next_timeout().is_none_or(|at| at > now) {
                        break;
                    }
                    state.session.on_timeout(now);
                }
                if plain.len() < BATCH * stride {
                    plain.resize(BATCH * stride, 0);
                }
                for room in plain.chunks_exact_mut(stride).take(BATCH) {
                    let room = &mut room[BULK_HEADER_LEN + IV..][..mdu];
                    match state.session.poll(now, room) {
                        Some(packet) => self.lens.push(packet),
                        None => break,
                    }
                }
            }
            state.settle(now, accepts, &mut happened);
            let next = if !self.arrived.is_empty() {
                Next::Now
            } else if closed {
                Next::Ended
            } else if self.lens.len() == BATCH {
                Next::Batch
            } else {
                let timeout = state.session.next_timeout().filter(|_| !silent);
                let deadlines = [timeout, state.openers_deadline()];
                Next::At(deadlines.into_iter().flatten().min())
            };
            state.sleeps_until = match next {
                Next::At(at) => at.unwrap_or(u64::MAX),
                _ => 0,
            };
            next
        };
        for waker in happened.wakers {
            waker.wake();
        }
        for arrival in happened.arrivals {
            let stream = BulkReader::new(Arc::clone(&self.lane), arrival);
            self.hub.deliver(stream);
        }
        self.seal(&mut plain, stride, room.is_some());
        PLAIN.set(plain);
        next
    }

    /// Seal the batch in `plain` and queue it. `tells`: the session waits to
    /// hear when it left.
    fn seal(&mut self, plain: &mut [u8], stride: usize, tells: bool) {
        if self.lens.is_empty() {
            return;
        }
        self.sent = true;
        let mut ivs = [0u8; BATCH * IV];
        let ivs = &mut ivs[..self.lens.len() * IV];
        rand_core::OsRng.fill_bytes(ivs);
        let mut tokens = Vec::with_capacity(self.lens.len());
        let rooms = plain.chunks_exact_mut(stride);
        for ((room, iv), packet) in rooms.zip(ivs.chunks_exact(IV)).zip(&self.lens) {
            let (header, token) = room.split_at_mut(BULK_HEADER_LEN);
            header.copy_from_slice(&self.lane.header);
            token[..IV].copy_from_slice(iv);
            tokens.extend(Unsealed::new(
                &mut token[..token_len(packet.len)],
                packet.len,
            ));
        }
        debug_assert_eq!(tokens.len(), self.lens.len());
        self.lane.cipher.seal(&mut tokens);
        for (room, packet) in plain.chunks_exact(stride).zip(self.lens.drain(..)) {
            let sealed = StreamPacket {
                data: Arc::from(&room[..BULK_HEADER_LEN + token_len(packet.len)]),
                number: (tells && !packet.quiet).then_some(packet.number),
                priority: packet.priority,
                since: packet.since_us.map(|us| self.lane.at(us)),
            };
            match packet.quiet {
                true => self.answers.push_back(sealed),
                false => self.leaving.push_back(sealed),
            }
        }
    }

    /// Hand over what is sealed.
    async fn send(&mut self) -> Blocked {
        if self.leaving.is_empty() && self.answers.is_empty() {
            return Blocked::No;
        }
        if self.route.masked || self.route.interface.is_none() {
            return self.send_through_the_node().await;
        }
        let Some(port) = &self.port else {
            return self.lose();
        };
        let egress = &self.hub.egress;
        if egress.answer(port, &mut self.answers) == Offered::Gone {
            return self.lose();
        }
        match egress.offer(port, &self.desk, &mut self.leaving) {
            Offered::All => Blocked::No,
            Offered::Some => Blocked::Full,
            Offered::Gone => self.lose(),
        }
    }

    /// The interface is gone: what was to leave on it is lost, and the node
    /// is asked for another.
    fn lose(&mut self) -> Blocked {
        self.port = None;
        self.route_at = None;
        self.take_sealed();
        Blocked::Gone
    }

    /// Take what is sealed past the queue. The session does not wait for any
    /// of it to leave.
    fn take_sealed(&mut self) -> Vec<Vec<u8>> {
        self.desk.pass(&self.leaving);
        let sealed = self.answers.drain(..).chain(self.leaving.drain(..));
        sealed.map(|packet| packet.data.to_vec()).collect()
    }

    /// For an interface with an access code, which the node puts on. Waits
    /// for the event loop, so the session does not run ahead of it.
    async fn send_through_the_node(&mut self) -> Blocked {
        let packets = self.take_sealed();
        let sent = dispatch_committed(&self.actions, &self.hub.core, || {
            let mut core = self.hub.core.lock_recover();
            Ok(((), core.send_bulk_packets(&self.lane.wire_id, &packets)))
        });
        match sent.await {
            Ok(()) => Blocked::No,
            Err(_) => Blocked::Gone,
        }
    }

    /// Tell the node now and then that the link is alive: it does not see
    /// these packets, and closes a link it hears nothing on. An interface it
    /// was not told of is news at once: the peer has moved there.
    async fn report(&mut self) {
        let due = self.reported_at.elapsed() >= REPORT_EVERY;
        if due {
            self.reported.clear();
        }
        let moved = self.heard.iter().any(|i| !self.reported.contains(i));
        if !(moved || due && self.is_news()) {
            return;
        }
        let heard = std::mem::take(&mut self.heard);
        let sent = std::mem::take(&mut self.sent);
        self.reported_at = Instant::now();
        // Without a node there is no link to keep alive.
        let _ = dispatch_committed(&self.actions, &self.hub.core, || {
            let mut core = self.hub.core.lock_recover();
            Ok(((), core.note_bulk_traffic(&self.lane.wire_id, sent, &heard)))
        })
        .await;
        self.reported.extend(heard);
    }

    fn is_news(&self) -> bool {
        self.sent || !self.heard.is_empty()
    }

    /// Sleep until there is something to do.
    async fn rest(&mut self, at: Option<u64>, blocked: Blocked) {
        // While nothing can leave, the session's own times do not matter.
        let mut until = match blocked {
            Blocked::No => at.map(|us| Instant::from_std(self.lane.at(us))),
            Blocked::Full => Some(Instant::now() + ROOM_WAIT),
            Blocked::Gone => Some(Instant::now() + GONE_WAIT),
        };
        if self.is_news() {
            let report = self.reported_at + REPORT_EVERY;
            until = Some(until.map_or(report, |until| until.min(report)));
        }
        let port = self.port.as_ref().filter(|_| blocked == Blocked::Full);
        let room = async {
            let Some(port) = port else {
                return std::future::pending().await;
            };
            let room = port.room();
            tokio::pin!(room);
            // Asked again once the news can no longer be missed.
            room.as_mut().enable();
            if !port.has_room() {
                room.await;
            }
        };
        let timer = async {
            match until {
                Some(until) => tokio::time::sleep_until(until).await,
                None => std::future::pending().await,
            }
        };
        tokio::select! {
            () = self.lane.wake.notified() => {}
            () = room => {}
            () = timer => {}
        }
    }
}

/// A lane that has a task. When it loses that, whoever waits for a stream of a
/// closed link has to hear of it, also when the node stops and the task never
/// gets another turn. If it panicked everybody has to, for nobody will do its
/// work.
pub(super) struct Served(pub(super) Arc<Lane>);

impl Drop for Served {
    fn drop(&mut self) {
        if std::thread::panicking() {
            let why = BulkError::Failed("its task panicked");
            self.0.close(why, true);
        }
        self.0.end_if_closed();
    }
}

#[cfg(test)]
mod tests {
    use leviculum_core::bulk::Config;
    use tokio::sync::mpsc;

    use super::super::tests::{hub, lane, open};
    use super::super::BulkOptions;
    use super::*;

    /// What a session builds its packets in is its thread's: ten thousand
    /// links with a megabyte each would be too much.
    #[tokio::test]
    async fn sessions_take_turns_with_the_room_for_packets() {
        let (_storage, hub) = hub();
        let (tx, _node) = mpsc::channel(1);
        let mut workers = Vec::new();
        let mut rooms = Vec::new();
        for _ in 0..3 {
            let lane = lane(true, Config::default());
            assert!(open(&lane, b"", BulkOptions::new()).is_pending());
            let mut worker = Worker::new(Arc::clone(&hub), lane, ActionTx::detached(tx.clone()));
            worker.turn();
            assert_eq!(worker.leaving.len() + worker.answers.len(), 1);
            workers.push(worker);
            rooms.push(PLAIN.with_borrow(|room| (room.as_ptr(), room.len())));
        }
        assert!(rooms[0].1 >= BATCH * workers[0].route.mdu);
        assert!(rooms.iter().all(|room| *room == rooms[0]));
    }

    /// A session whose packets wait in the node's queue hears of each when it
    /// leaves. It has to hear as well of one that never gets there, or it would
    /// wait for good.
    #[tokio::test]
    async fn what_goes_past_the_queue_is_told() {
        let (_storage, hub) = hub();
        let (tx, mut node) = mpsc::channel(1);
        let lane = lane(true, Config::default());
        let mut worker = Worker::new(hub, lane, ActionTx::detached(tx));
        for (number, lost) in [(7, true), (8, false)] {
            worker.leaving.push_back(StreamPacket {
                data: Arc::from([0; 40]),
                number: Some(number),
                priority: 2,
                since: None,
            });
            let blocked = match lost {
                true => worker.lose(),
                false => worker.send_through_the_node().await,
            };
            assert_eq!(blocked == Blocked::Gone, lost);
            assert_eq!(node.try_recv().is_ok(), !lost);
            assert!(worker.leaving.is_empty());
            let mut left = Vec::new();
            worker.hub.egress.look(None, &worker.desk, &mut left);
            let told: Vec<_> = left.iter().map(|left| left.number).collect();
            assert_eq!(told, [number]);
        }
    }
}
