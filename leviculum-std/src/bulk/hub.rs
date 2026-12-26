//! The node's bulk sessions, one per link that has streams.

use std::collections::HashMap;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use leviculum_core::bulk::{Config, Session};
use leviculum_core::node::{bulk_link_of, BulkLane, BulkRoute, BULK_HEADER_LEN};
use leviculum_core::traits::InterfaceKind;
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;
use rand_core::RngCore;
use tokio::sync::mpsc;

use super::lane::{Inbound, Lane};
use super::stream::{BulkIncoming, BulkReader, BulkWriter};
use super::{task, BulkError, BulkStats};
use crate::driver::{ActionTx, StdNodeCore};
use crate::egress::{exempt, EgressScheduler};
use crate::interfaces::IncomingPacket;
use crate::sync_ext::MutexRecover;

/// What all sessions of a node together may promise their peers to hold.
const MEMORY: u64 = 256 << 20;
/// The first window of a session that got no share of it.
const FIRST_WINDOW_MIN: u64 = 64 * 1024;
/// How long the peer's first packet may take, at least and at most, and in
/// round trips of the link.
const ANSWER_MIN: Duration = Duration::from_secs(4);
const ANSWER_MAX: Duration = Duration::from_secs(30);
const ANSWER_ROUND_TRIPS: u32 = 8;
/// Threads the sessions run on, at most.
const THREADS_MAX: usize = 4;

/// Every link's session, and what they share. One per node.
///
/// Locks are taken in this order: the core, `lanes`, `run`; a lane's own last
/// and alone.
pub(crate) struct Hub {
    pub(super) core: Arc<Mutex<StdNodeCore>>,
    pub(super) egress: Arc<EgressScheduler>,
    /// By the link's id in its packets.
    lanes: Mutex<HashMap<LinkId, Arc<Lane>>>,
    run: Mutex<Run>,
    /// Where incoming streams go; `None` while the application takes none.
    acceptor: Mutex<Option<mpsc::UnboundedSender<BulkReader>>>,
    memory: Arc<Memory>,
}

/// What there is only while the node runs.
#[derive(Default)]
struct Run {
    actions: Option<ActionTx>,
    /// Built with the first session.
    runtime: Option<tokio::runtime::Runtime>,
}

/// The bytes sessions have promised their peers to hold, against what they
/// may.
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

impl Share {
    /// `bytes` more, if they are to be had.
    pub(super) fn grow(&mut self, bytes: u64) -> bool {
        let limit = self.memory.limit.load(Ordering::Relaxed);
        let more = |held: u64| held.checked_add(bytes).filter(|sum| *sum <= limit);
        let promised = &self.memory.promised;
        let granted = !self.over
            && promised
                .fetch_update(Ordering::Relaxed, Ordering::Relaxed, more)
                .is_ok();
        if granted {
            self.bytes += bytes;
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

    /// The session has ended: all of it, and no more is given.
    pub(super) fn give_back(&mut self) {
        self.over = true;
        let bytes = std::mem::take(&mut self.bytes);
        self.memory.promised.fetch_sub(bytes, Ordering::Relaxed);
    }
}

impl Drop for Share {
    fn drop(&mut self) {
        self.give_back();
    }
}

impl Hub {
    pub(crate) fn new(core: Arc<Mutex<StdNodeCore>>, egress: Arc<EgressScheduler>) -> Arc<Self> {
        Arc::new(Hub {
            core,
            egress,
            lanes: Mutex::default(),
            run: Mutex::default(),
            acceptor: Mutex::default(),
            memory: Arc::new(Memory {
                limit: AtomicU64::new(MEMORY),
                promised: AtomicU64::new(0),
            }),
        })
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

    // Links.

    /// Open a stream on a link once the peer takes one.
    pub(crate) async fn open(
        self: &Arc<Self>,
        link_id: &LinkId,
        meta: &[u8],
        priority: u8,
    ) -> Result<BulkWriter, BulkError> {
        BulkWriter::open(self.lane(link_id)?, priority, meta).await
    }

    /// The session of an established link, begun if there is none.
    fn lane(self: &Arc<Self>, link_id: &LinkId) -> Result<Arc<Lane>, BulkError> {
        if !self.runs() {
            return Err(BulkError::NotRunning);
        }
        let mut core = self.core.lock_recover();
        let link = core.bulk_lane(link_id).ok_or(BulkError::NoLink)?;
        let route = core.bulk_route(link_id).ok_or(BulkError::NoLink)?;
        // The answer may come over an interface with an access code, which
        // only the node can take off.
        core.set_bulk_intake(true);
        self.adopt(link, route)
    }

    /// The core lock is held here, so that a link that closes now finds its
    /// lane when the news comes by ([`Self::link_closed`]).
    fn adopt(self: &Arc<Self>, link: BulkLane, route: BulkRoute) -> Result<Arc<Lane>, BulkError> {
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
        let mut share = Share {
            memory: Arc::clone(&self.memory),
            bytes: 0,
            over: false,
        };
        if !share.grow(session.promised()) {
            // A little beyond the limit: a link without a window would not
            // work at all.
            config.first_window = FIRST_WINDOW_MIN;
            session = Session::new(link.is_initiator, config, route.mdu, dice);
            share.insist(session.promised());
        }
        let answer = answer.clamp(ANSWER_MIN, ANSWER_MAX);
        let lane = Arc::new(Lane::new(link, route, session, share, answer));
        lanes.insert(lane.wire_id, Arc::clone(&lane));
        drop(lanes);
        self.spawn(&lane);
        Ok(lane)
    }

    /// A link has closed.
    pub(crate) fn link_closed(&self, link_id: &LinkId) {
        let mut lanes = self.lanes.lock_recover();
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
                let route = core.bulk_route(&packet.wire_id)?;
                self.adopt(link, route).ok()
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
