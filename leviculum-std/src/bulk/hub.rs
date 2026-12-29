//! The node's bulk sessions, one per link that has streams.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leviculum_core::bulk::{Company, Config, Session, Traffic};
use leviculum_core::link::host_key::HostKeyState;
use leviculum_core::node::{bulk_link_of, BulkLane, BulkRoute, BULK_HEADER_LEN};
use leviculum_core::traits::InterfaceKind;
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;
use rand_core::RngCore;
use tokio::sync::mpsc;

use super::keys::{Keys, SharedKeys};
use super::lane::{Inbound, Lane};
use super::stream::{BulkIncoming, BulkReader, BulkWriter};
use super::{task, BulkError, BulkOptions, BulkStats};
use crate::driver::{ActionTx, HostKey, StdNodeCore};
use crate::egress::{exempt, EgressScheduler};
use crate::interfaces::IncomingPacket;
use crate::sync_ext::MutexRecover;

/// What all sessions of a node together may promise their peers to hold.
pub(crate) const MEMORY: u64 = 256 << 20;
/// The first window of a session that got no share of it.
const FIRST_WINDOW_MIN: u64 = 64 * 1024;
/// The least a packet has to hold for a link to be of any use to a stream, and
/// the most a session puts into one, whatever the peer says that it takes:
/// packets are built side by side, and room for them is set aside.
const PACKET_MIN: usize = 128;
pub(super) const PACKET_MAX: usize = 64 * 1024;
/// How long the peer's first packet may take, at least and at most, and in
/// round trips of the link.
const ANSWER_MIN: Duration = Duration::from_secs(4);
const ANSWER_MAX: Duration = Duration::from_secs(30);
const ANSWER_ROUND_TRIPS: u32 = 8;
/// Threads the sessions run on, at most.
const THREADS_MAX: usize = 4;
/// Who the node's calls are among its sessions, and for how long after its
/// last datagram there is a call.
const CALLS: u64 = 0;
const CALL_LASTS: Duration = Duration::from_secs(1);
/// What moved in so long shows how much there is of a call, microseconds.
const CALL_LATELY: f64 = 200_000.0;
/// What a call's datagrams count as. The peer does not say which of them are
/// audio.
const AUDIO: usize = 0;
const VIDEO: usize = 1;

/// Every link's session, and what they share. One per node.
///
/// Locks are taken in this order: the core, `lanes`, `keyed`, `run`, a lane's
/// own, `company`.
pub(crate) struct Hub {
    pub(super) core: Arc<Mutex<StdNodeCore>>,
    pub(super) egress: Arc<EgressScheduler>,
    /// By the link's id in its packets.
    lanes: Mutex<HashMap<LinkId, Arc<Lane>>>,
    /// What the host gave links a key of its own for, by the link's id as the
    /// host knows it; and whether there are no streams on any other.
    keyed: Mutex<HashMap<LinkId, SharedKeys>>,
    only_keyed: AtomicBool,
    run: Mutex<Run>,
    /// Where incoming streams go; `None` while the application takes none.
    acceptor: Mutex<Option<mpsc::UnboundedSender<BulkReader>>>,
    memory: Arc<Memory>,
    /// What the sessions have to know of each other and of the node's calls, by
    /// a clock that counts from `born`.
    company: Mutex<(Company, Calls)>,
    born: Instant,
    /// The number of the next lane.
    next: AtomicU64,
    /// When a call's datagram last came in, 0 for never, and the bytes of all
    /// that did.
    called_at: AtomicU64,
    called: AtomicU64,
}

/// How much the node's calls had moved when that was last looked up: audio and
/// video sent, and what came in.
#[derive(Default)]
struct Calls {
    seen: [u64; 3],
    at: u64,
}

impl Calls {
    /// What they have under way at `now`, when they had moved `all` so far.
    /// `None`: nothing of that kind lately.
    fn traffic(&mut self, all: [Option<u64>; 3], now: u64) -> Traffic {
        // If no session asked for a while, much of it is long gone.
        let since = now.saturating_sub(core::mem::replace(&mut self.at, now));
        let lately = (CALL_LATELY / since.max(1) as f64).min(1.0);
        let mut calls = Traffic::default();
        let kinds = [(true, AUDIO), (true, VIDEO), (false, VIDEO)];
        for ((sent, priority), (seen, all)) in kinds.into_iter().zip(self.seen.iter_mut().zip(all))
        {
            let Some(all) = all else { continue };
            let more = all.saturating_sub(core::mem::replace(seen, all));
            let flows = if sent {
                &mut calls.sends
            } else {
                &mut calls.gets
            };
            flows.add(priority, false);
            flows.count(priority, (more as f64 * lately) as u64);
        }
        calls
    }
}

/// What there is only while the node runs.
#[derive(Default)]
struct Run {
    actions: Option<ActionTx>,
    /// Built with the first session.
    runtime: Option<tokio::runtime::Runtime>,
}

/// The bytes sessions have promised their peers to hold, or hold for a reader
/// once their link is closed, against what they may.
struct Memory {
    limit: AtomicU64,
    promised: AtomicU64,
}

/// One session's part of it. Given back when the session ends.
pub(super) struct Share {
    memory: Arc<Memory>,
    bytes: u64,
    over: bool,
}

/// A route within what a session puts into a packet, if that is worth it.
fn sane(mut route: BulkRoute) -> Option<BulkRoute> {
    route.mdu = route.mdu.min(PACKET_MAX);
    (route.mdu >= PACKET_MIN).then_some(route)
}

impl Share {
    /// `bytes` more, if that leaves at least as much for the others as this
    /// one then has: half of all there is for one alone, a third each for two.
    /// So no peer takes it all, and there is always some for the next.
    pub(super) fn grow(&mut self, bytes: u64) -> bool {
        let limit = self.memory.limit.load(Ordering::Relaxed);
        let Some(own) = self.bytes.checked_add(bytes).filter(|_| !self.over) else {
            return false;
        };
        let more = |held: u64| {
            let all = held.checked_add(bytes)?;
            (own <= limit.checked_sub(all)?).then_some(all)
        };
        let promised = &self.memory.promised;
        let granted = promised
            .fetch_update(Ordering::Relaxed, Ordering::Relaxed, more)
            .is_ok();
        if granted {
            self.bytes = own;
        }
        granted
    }

    /// `bytes` more, whatever the limit.
    fn insist(&mut self, bytes: u64) {
        self.memory.promised.fetch_add(bytes, Ordering::Relaxed);
        self.bytes += bytes;
    }

    /// `bytes` of it are no longer needed.
    pub(super) fn shrink(&mut self, bytes: u64) {
        let bytes = bytes.min(self.bytes);
        self.bytes -= bytes;
        self.memory.promised.fetch_sub(bytes, Ordering::Relaxed);
    }

    /// The session has ended: no more is given, and all goes back but the
    /// `held` bytes that somebody may still read.
    pub(super) fn keep(&mut self, held: u64) {
        self.over = true;
        self.shrink(self.bytes.saturating_sub(held));
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.keep(0);
    }
}

impl Memory {
    fn new(limit: u64) -> Arc<Self> {
        Arc::new(Memory {
            limit: AtomicU64::new(limit),
            promised: AtomicU64::new(0),
        })
    }

    /// A share of nothing yet.
    fn share(self: &Arc<Self>) -> Share {
        Share {
            memory: Arc::clone(self),
            bytes: 0,
            over: false,
        }
    }
}

impl Hub {
    pub(crate) fn new(core: Arc<Mutex<StdNodeCore>>, egress: Arc<EgressScheduler>) -> Arc<Self> {
        Arc::new(Hub {
            core,
            egress,
            lanes: Mutex::default(),
            keyed: Mutex::default(),
            only_keyed: AtomicBool::new(false),
            run: Mutex::default(),
            acceptor: Mutex::default(),
            memory: Memory::new(MEMORY),
            company: Mutex::default(),
            born: Instant::now(),
            next: AtomicU64::new(CALLS + 1),
            called_at: AtomicU64::new(0),
            called: AtomicU64::new(0),
        })
    }

    fn now_us(&self) -> u64 {
        self.born.elapsed().as_micros() as u64 + 1
    }

    /// Where a link's packets go. `None` once the link is gone, or if they
    /// hold too little for streams.
    pub(super) fn route(core: &StdNodeCore, link: &LinkId) -> Option<BulkRoute> {
        core.bulk_route(link).and_then(sane)
    }

    // The node's life.

    /// The node runs, and takes what its sessions send through `actions`.
    /// Sessions of links that outlived a stop go on.
    pub(crate) fn start(self: &Arc<Self>, actions: ActionTx) {
        self.run.lock_recover().actions = Some(actions);
        let lanes: Vec<_> = self.lanes.lock_recover().values().cloned().collect();
        for lane in lanes {
            self.spawn(&lane);
        }
    }

    /// The node stops. A link it did not close keeps its session.
    pub(crate) fn pause(&self) {
        let mut run = self.run.lock_recover();
        run.actions = None;
        if let Some(runtime) = run.runtime.take() {
            runtime.shutdown_background();
        }
    }

    /// The node is gone.
    pub(crate) fn shut(&self) {
        self.pause();
        self.acceptor.lock_recover().take();
        let lanes = std::mem::take(&mut *self.lanes.lock_recover());
        for lane in lanes.into_values() {
            lane.close(BulkError::NotRunning, true);
        }
    }

    fn runs(&self) -> bool {
        self.run.lock_recover().actions.is_some()
    }

    fn spawn(self: &Arc<Self>, lane: &Arc<Lane>) {
        let mut run = self.run.lock_recover();
        let Some(actions) = run.actions.clone() else {
            return;
        };
        if run.runtime.is_none() {
            let cores = std::thread::available_parallelism().map_or(2, |n| n.get());
            let runtime = tokio::runtime::Builder::new_multi_thread()
                .worker_threads((cores / 2).clamp(1, THREADS_MAX))
                .thread_name("reticulum-bulk")
                .enable_time()
                .build();
            match runtime {
                Ok(runtime) => run.runtime = Some(runtime),
                Err(e) => {
                    tracing::error!("no threads for bulk streams: {e}");
                    lane.close(BulkError::NotRunning, true);
                }
            }
        }
        if let Some(runtime) = &run.runtime {
            runtime.spawn(task::run(Arc::clone(self), Arc::clone(lane), actions));
        }
    }

    // What shares the way.

    /// Lane `who` has `own` under way, and its clock says `its_us`. Returns
    /// what all else has that this node sends or gets.
    pub(super) fn meet(&self, who: u64, own: Traffic, its_us: u64) -> Traffic {
        let now = self.now_us();
        let [audio, video] = self.egress.media_within(CALL_LASTS);
        let called_at = self.called_at.load(Ordering::Relaxed);
        let called = called_at > 0 && now < called_at + CALL_LASTS.as_micros() as u64;
        let came = called.then(|| self.called.load(Ordering::Relaxed));
        let mut shared = self.company.lock_recover();
        let (company, calls) = &mut *shared;
        company.meet(CALLS, calls.traffic([audio, video, came], now), now, now);
        company.meet(who, own, its_us, now)
    }

    // Links.

    /// Open a stream on a link once the peer takes one. `meta` makes what it
    /// begins with, given its number.
    pub(crate) async fn open(
        self: &Arc<Self>,
        link_id: &LinkId,
        meta: impl FnOnce(u64) -> Vec<u8>,
        options: BulkOptions,
    ) -> Result<BulkWriter, BulkError> {
        let by = options
            .within
            .and_then(|time| Instant::now().checked_add(time));
        BulkWriter::open(self.lane(link_id)?, meta, options, by).await
    }

    /// The session of an established link, begun if there is none.
    fn lane(self: &Arc<Self>, link_id: &LinkId) -> Result<Arc<Lane>, BulkError> {
        if !self.runs() {
            return Err(BulkError::NotRunning);
        }
        let mut core = self.core.lock_recover();
        let link = core.bulk_lane(link_id).ok_or(BulkError::NoLink)?;
        let keys = self.keys_of(&link).ok_or(BulkError::NoKey)?;
        let route = Self::route(&core, link_id).ok_or(BulkError::Unsupported)?;
        // The answer may come over an interface with an access code, which
        // only the node can take off.
        core.set_bulk_intake(true);
        self.adopt(link, keys, route)
    }

    /// The keys that the host gave a link, if it did, or else its own. `None` if
    /// it has to and did not. The core lock is held here, as wherever a key comes
    /// or goes.
    fn keys_of(&self, link: &BulkLane) -> Option<SharedKeys> {
        match self.keyed.lock_recover().get(&link.link_id) {
            Some(keys) => Some(Arc::clone(keys)),
            None if self.only_keyed.load(Ordering::Relaxed) => None,
            None => Some(Keys::new(link.cipher.clone()).shared()),
        }
    }

    /// The hosts at both ends of a link have a secret of their own for its
    /// streams.
    pub(crate) fn set_key(&self, link_id: &LinkId, key: &HostKey) -> Result<(), BulkError> {
        self.renew(&self.core.lock_recover(), link_id, key, None)
    }

    /// They have one for all of the link, which calls it by `number`, or for its
    /// streams alone.
    pub(crate) fn renew(
        &self,
        core: &StdNodeCore,
        link_id: &LinkId,
        key: &HostKey,
        number: Option<u32>,
    ) -> Result<(), BulkError> {
        let own = core.bulk_lane(link_id).ok_or(BulkError::NoLink)?;
        let under = core.bulk_lane_under(link_id, &key.0);
        let under = under.ok_or(BulkError::NoLink)?;
        let lanes = self.lanes.lock_recover();
        let mut keyed = self.keyed.lock_recover();
        let lane = lanes.get(&own.wire_id);
        let keys = keyed.entry(own.link_id).or_insert_with(|| match lane {
            Some(lane) => Arc::clone(&lane.keys),
            None => Keys::new(own.cipher).shared(),
        });
        let goes_on = number.is_some() && !self.only_keyed.load(Ordering::Relaxed);
        let now = Instant::now();
        keys.lock_recover()
            .renew(under.cipher, number, goes_on, now);
        if let Some(lane) = lane {
            lane.ask_again();
        }
        Ok(())
    }

    /// The link says that the peer has a key, or uses it.
    pub(crate) fn link_keyed(&self, link_id: &LinkId, number: u32, state: HostKeyState) {
        if !state.seals() {
            return;
        }
        let lanes = self.lanes.lock_recover();
        if let Some(keys) = self.keyed.lock_recover().get(link_id) {
            let used = state == HostKeyState::Holds;
            keys.lock_recover().is_there(number, used, Instant::now());
        }
        if let Some(lane) = lanes.values().find(|lane| lane.link_id == *link_id) {
            lane.ask_again();
        }
    }

    /// No streams on a link that the host has given no key.
    pub(crate) fn needs_keys(&self) {
        self.only_keyed.store(true, Ordering::Relaxed);
    }

    /// The core lock is held here, so that a link that closes now finds its
    /// lane when the news comes by ([`Self::link_closed`]).
    fn adopt(
        self: &Arc<Self>,
        link: BulkLane,
        keys: SharedKeys,
        route: BulkRoute,
    ) -> Result<Arc<Lane>, BulkError> {
        let mut lanes = self.lanes.lock_recover();
        if let Some(lane) = lanes.get(&link.wire_id) {
            return Ok(Arc::clone(lane));
        }
        // Interfaces with an airtime budget of their own; the link's other
        // hops may still be slow, which the session finds out.
        let port = route.interface.and_then(|id| self.egress.port(id));
        if port.is_some_and(|p| exempt(p.kind()) && p.kind() != InterfaceKind::Local) {
            return Err(BulkError::Unsupported);
        }
        let mut config = Config::default();
        if let Some(rtt) = link.rtt_us {
            config.first_rtt_us = rtt.max(10_000);
        }
        let answer = Duration::from_micros(config.first_rtt_us) * ANSWER_ROUND_TRIPS;
        let dice = rand_core::OsRng.next_u64();
        let mut session = Session::new(link.is_initiator, config, route.mdu, dice);
        let mut share = self.memory.share();
        if !share.grow(session.promised()) {
            // A little beyond the limit: a link without a window would not
            // work at all.
            config.first_window = FIRST_WINDOW_MIN;
            session = Session::new(link.is_initiator, config, route.mdu, dice);
            share.insist(session.promised());
        }
        let answer = answer.clamp(ANSWER_MIN, ANSWER_MAX);
        let number = self.next.fetch_add(1, Ordering::Relaxed);
        let lane = Lane::new(number, link, keys, route, session, share, answer);
        let lane = Arc::new(lane);
        lanes.insert(lane.wire_id, Arc::clone(&lane));
        drop(lanes);
        self.spawn(&lane);
        Ok(lane)
    }

    /// A link has closed.
    pub(crate) fn link_closed(&self, link_id: &LinkId) {
        let mut lanes = self.lanes.lock_recover();
        self.keyed.lock_recover().remove(link_id);
        let wire_id = lanes.values().find(|l| l.link_id == *link_id);
        let Some(wire_id) = wire_id.map(|l| l.wire_id) else {
            return;
        };
        let lane = lanes.remove(&wire_id);
        drop(lanes);
        if let Some(lane) = lane {
            lane.close(BulkError::LinkClosed, !self.runs());
        }
    }

    pub(crate) fn set_memory(&self, bytes: u64) {
        self.memory.limit.store(bytes, Ordering::Relaxed);
    }

    pub(crate) fn stats(&self, link_id: &LinkId) -> Option<BulkStats> {
        let lanes = self.lanes.lock_recover();
        let lane = lanes
            .values()
            .find(|l| l.link_id == *link_id || l.wire_id == *link_id)
            .cloned();
        drop(lanes);
        Some(lane?.stats())
    }

    // Packets.

    /// Sort the packets one interface poll finds.
    pub(crate) fn sorter(&self) -> Sorter<'_> {
        Sorter {
            hub: self,
            last: None,
        }
    }

    /// Take what the node put aside: packets it had to unmask first, and the
    /// first ones on links without a session. Called with the core locked.
    pub(crate) fn receive(self: &Arc<Self>, core: &mut StdNodeCore) {
        for packet in core.take_bulk_packets() {
            let lane = self.lanes.lock_recover().get(&packet.wire_id).cloned();
            let lane = lane.or_else(|| {
                if !self.accepts() {
                    return None;
                }
                let link = core.bulk_lane(&packet.wire_id)?;
                let keys = self.keys_of(&link)?;
                let route = Self::route(core, &packet.wire_id)?;
                // Anybody on the way knows a link's id. Only the peer begins
                // a session.
                let token = &mut packet.token.clone();
                let opened = keys.lock_recover().open(token, Instant::now());
                (opened > 0).then_some(())?;
                self.adopt(link, keys, route).ok()
            });
            if let Some(lane) = lane {
                lane.push(Inbound {
                    interface: packet.interface,
                    buf: packet.token,
                    token_at: 0,
                    opened: 0,
                });
                lane.wake.notify_one();
            }
        }
    }

    /// A datagram of a call with so many bytes has come in, and it was the
    /// peer's.
    pub(crate) fn heard_call(&self, bytes: usize) {
        self.called.fetch_add(bytes as u64, Ordering::Relaxed);
        self.called_at.store(self.now_us(), Ordering::Relaxed);
    }

    // Incoming streams.

    /// Take streams from peers from now on; whoever took them before gets no
    /// more.
    pub(crate) fn incoming(&self) -> BulkIncoming {
        let (tx, streams) = mpsc::unbounded_channel();
        *self.acceptor.lock_recover() = Some(tx);
        self.core.lock_recover().set_bulk_intake(true);
        BulkIncoming { streams }
    }

    pub(super) fn accepts(&self) -> bool {
        let acceptor = self.acceptor.lock_recover();
        acceptor.as_ref().is_some_and(|tx| !tx.is_closed())
    }

    /// Hand a stream to the application, or refuse it if nobody takes it any
    /// more.
    pub(super) fn deliver(&self, stream: BulkReader) {
        let acceptor = self.acceptor.lock_recover().clone();
        let refused = match acceptor {
            Some(acceptor) => acceptor.send(stream).err().map(|e| e.0),
            None => Some(stream),
        };
        if let Some(stream) = refused {
            stream.refuse();
        }
    }
}

impl Drop for Hub {
    fn drop(&mut self) {
        // Not left to the runtime's own drop, which may not happen on a
        // thread of an async runtime, such as one of its own.
        self.pause();
    }
}

/// Puts the bulk packets among those an interface received where their
/// session finds them, and wakes it when it has seen the last one.
pub(crate) struct Sorter<'a> {
    hub: &'a Hub,
    last: Option<Arc<Lane>>,
}

impl Sorter<'_> {
    /// Take `packet` if it is one, else give it back.
    pub(crate) fn sort(
        &mut self,
        interface: InterfaceId,
        packet: IncomingPacket,
    ) -> Option<IncomingPacket> {
        let Some(link) = bulk_link_of(&packet.data) else {
            return Some(packet);
        };
        if self.last.as_ref().is_none_or(|lane| lane.wire_id != link) {
            let Some(lane) = self.hub.lanes.lock_recover().get(&link).cloned() else {
                return Some(packet);
            };
            self.wake();
            self.last = Some(lane);
        }
        if let Some(lane) = &self.last {
            lane.push(Inbound {
                interface,
                buf: packet.data,
                token_at: BULK_HEADER_LEN,
                opened: 0,
            });
        }
        None
    }

    fn wake(&mut self) {
        if let Some(lane) = self.last.take() {
            lane.wake.notify_one();
        }
    }
}

impl Drop for Sorter<'_> {
    fn drop(&mut self) {
        self.wake();
    }
}

#[cfg(test)]
impl Hub {
    pub(crate) fn has_heard_call(&self) -> bool {
        self.called_at.load(Ordering::Relaxed) > 0
    }
}

#[cfg(test)]
impl Share {
    /// `bytes` in a node that promises nothing else.
    pub(super) fn alone(bytes: u64) -> Self {
        let mut share = Memory::new(MEMORY).share();
        share.insist(bytes);
        share
    }

    /// What all of its node have together.
    pub(super) fn promised(&self) -> u64 {
        self.memory.promised.load(Ordering::Relaxed)
    }
}

#[cfg(test)]
mod tests {
    use leviculum_core::packet::PacketContext;

    use leviculum_core::node::BulkCipher;

    use super::*;
    use crate::egress::EgressClass;

    /// A datagram of some link, as it is on the wire.
    fn datagram() -> Vec<u8> {
        let mut raw = vec![0x0c, 0];
        raw.extend([9; 16]);
        raw.push(PacketContext::Datagram.to_byte());
        raw.extend([1; 64]);
        raw
    }

    /// A call's datagrams have a session's streams make room, sent or
    /// received, though no session knows of them, and say how much there is.
    /// What only looks like one does not: anybody on the way can make that up.
    #[test]
    fn a_call_of_datagrams_is_company() {
        let (_storage, hub) = super::super::tests::hub();
        // Whether there is sound and pictures that go out, and what comes in:
        // all that did just now, or less if this takes long.
        let meet = |bytes: u64| {
            let all = hub.meet(1, Traffic::default(), 0);
            let rates = [
                all.sends.rate(AUDIO),
                all.sends.rate(VIDEO),
                all.gets.rate(VIDEO),
            ];
            rates.map(|rate| rate.map(|rate| (1..=bytes * 5).contains(&rate)))
        };
        assert_eq!(meet(0), [None; 3]);

        hub.egress
            .note_media(EgressClass::Audio, 9_000, Instant::now());
        assert_eq!(meet(9_000), [Some(true), None, None]);

        let packet = IncomingPacket {
            data: datagram(),
            peer: None,
            radio: None,
        };
        let mut sorter = hub.sorter();
        assert!(sorter.sort(InterfaceId(1), packet).is_some());
        assert_eq!(meet(9_000), [Some(true), None, None]);

        hub.heard_call(9_000);
        assert_eq!(meet(9_000), [Some(true), None, Some(true)]);
        hub.egress
            .note_media(EgressClass::Video, 9_000, Instant::now());
        assert_eq!(meet(9_000), [Some(true); 3]);
    }

    /// What a call moved in ten seconds in which nobody looked is no more than
    /// what it moves in any other.
    #[test]
    fn a_call_nobody_looked_at_is_not_taken_for_a_flood() {
        const SECOND: u64 = 1_000_000;
        let mut calls = Calls::default();
        let mut company = Company::default();
        let mut kilobytes = |video: u64, now: u64| {
            let moved = calls.traffic([None, Some(video), None], now);
            company.meet(CALLS, moved, now, now);
            let all = company.meet(1, Traffic::default(), now, now);
            all.sends.rate(VIDEO).map(|rate| (rate + 500) / 1_000)
        };
        assert_eq!(kilobytes(0, SECOND), Some(0));
        assert_eq!(kilobytes(10_000_000, 11 * SECOND), Some(1_000));
        // What goes from now on counts in full.
        assert_eq!(kilobytes(10_050_000, 11 * SECOND + 50_000), Some(1_250));
    }

    /// The key that a host gave a link goes with it, whether there was a stream
    /// or not.
    #[test]
    fn no_key_outlives_its_link() {
        let (_storage, hub) = super::super::tests::hub();
        let [gone, other] = [1, 2].map(|n| LinkId::new([n; 16]));
        for link in [gone, other] {
            let keys = Keys::new(BulkCipher::new(&[1; 64], true)).shared();
            hub.keyed.lock_recover().insert(link, keys);
        }
        hub.link_closed(&gone);
        let left: Vec<_> = hub.keyed.lock_recover().keys().copied().collect();
        assert_eq!(left, [other]);
    }

    #[test]
    fn shares_never_exceed_the_limit_and_come_back() {
        let memory = Memory::new(100);
        let promised = || memory.promised.load(Ordering::Relaxed);
        // One never has more than what is left for the others.
        let [mut a, mut b, mut c] = std::array::from_fn(|_| memory.share());
        assert!(!a.grow(51) && a.grow(20) && a.grow(30) && !a.grow(1));
        assert!(!b.grow(26) && b.grow(25));
        assert!(!c.grow(13) && c.grow(12));
        assert!(!a.grow(u64::MAX) && !memory.share().grow(u64::MAX));
        assert_eq!(promised(), 87);
        // A link without any would not work: a little goes beyond.
        c.insist(20);
        assert_eq!(promised(), 107);
        assert!(!c.grow(1));
        // No more than it has.
        c.shrink(1000);
        assert_eq!(promised(), 75);
        // One that is over keeps what somebody may still read.
        a.keep(60);
        assert_eq!(promised(), 75);
        a.keep(10);
        assert_eq!(promised(), 35);
        assert!(!a.grow(1), "it is over");
        assert!(b.grow(20));
        a.keep(20);
        assert_eq!(promised(), 55, "and gets no more");
        drop((a, b, c));
        assert_eq!(promised(), 0);
    }

    /// Whatever its peer says that a packet may hold: room for many is set
    /// aside on every thread, and next to nothing is of no use to a stream.
    #[test]
    fn a_link_with_silly_packets_has_no_route_or_a_sane_one() {
        let (_storage, hub) = super::super::tests::hub();
        let core = hub.core.lock_recover();
        assert!(Hub::route(&core, &LinkId::new([1; 16])).is_none());
        for (mdu, holds) in [
            (0, None),
            (PACKET_MIN - 1, None),
            (PACKET_MIN, Some(PACKET_MIN)),
            (16_303, Some(16_303)),
            (2_097_000, Some(PACKET_MAX)),
        ] {
            let route = BulkRoute {
                interface: None,
                mdu,
                masked: false,
            };
            assert_eq!(sane(route).map(|r| r.mdu), holds, "{mdu}");
        }
    }
}
