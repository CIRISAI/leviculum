//! The state a run of the node owns, behind one lock so `start` and `stop`
//! work through a shared handle (+ciris, leviculum#90: mobile suspend and
//! resume, where the host holds the node as an `Arc` across many tasks).
//!
//! Everything `start` creates and `stop` tears down lives in [`RunState`]:
//! the shutdown signal, the event-loop task, the node's runtime, the senders
//! runtime-attached interfaces need, and the traffic-counter thread. The
//! node's identity, destinations, configuration and event channel stay on
//! the node itself, so a restarted node is the same node and an event
//! receiver taken before a stop keeps receiving after the next start.

use std::future::Future;
use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::Arc;

use tokio::sync::{mpsc, oneshot, watch};
use tokio::time::Instant;

use super::{InterfaceHandle, InterfaceId, ReticulumNode};
use crate::error::Error;
use crate::sync_ext::{MutexRecover, TrackedGuard};

/// What one run of the node owns. Empty (all `None`) while stopped.
pub(crate) struct RunState {
    pub(crate) shutdown_tx: Option<watch::Sender<StopSignal>>,
    pub(crate) runner_handle: Option<tokio::task::JoinHandle<()>>,
    /// The node's own runtime, hosting the event loop and every interface
    /// task. Shut down by `stop`, which is what closes every socket.
    pub(crate) runtime: Option<tokio::runtime::Runtime>,
    /// Commits outside the event loop (connect, send, close, announce)
    /// dispatch through here. Before the first start it is a channel whose
    /// receiver is already gone, so a call fails as not running.
    pub(crate) action_dispatch_tx: super::ActionTx,
    pub(crate) running: Option<Running>,
    pub(crate) traffic_counter: Option<TrafficCounter>,
    /// +ciris (leviculum#101): the port-mapping task of this run.
    pub(crate) port_mapping: Option<super::port_mapping::RunHandle>,
    /// +ciris (leviculum#132): open while a stop is at work on the run
    /// before this one.
    ending: Option<watch::Receiver<()>>,
}

impl RunState {
    pub(crate) fn new(action_dispatch_tx: super::ActionTx) -> Self {
        RunState {
            shutdown_tx: None,
            runner_handle: None,
            runtime: None,
            action_dispatch_tx,
            running: None,
            traffic_counter: None,
            port_mapping: None,
            ending: None,
        }
    }

    /// Shut the runtime down, which closes every socket, and end the counter
    /// thread. Blocks. `false` when something on the runtime was still at
    /// work after `RUNTIME_SHUTDOWN_BOUND`.
    pub(super) fn end(mut self) -> bool {
        let began = std::time::Instant::now();
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_timeout(super::RUNTIME_SHUTDOWN_BOUND);
        }
        let all_ended = began.elapsed() < super::RUNTIME_SHUTDOWN_BOUND;
        if let Some(counter) = self.traffic_counter.take() {
            counter.end();
        }
        all_ended
    }
}

impl Drop for RunState {
    /// +ciris (leviculum#132): a tokio runtime dropped in an async context
    /// panics, so wherever a run is dropped, this ends it without waiting.
    fn drop(&mut self) {
        if let Some(runtime) = self.runtime.take() {
            runtime.shutdown_background();
        }
        if let Some(counter) = self.traffic_counter.take() {
            counter.tell();
        }
    }
}

/// How long a stop goes on waiting for others (+ciris, leviculum#132):
/// without end while the host waits for it, and from the moment the host
/// gives up as long as a dropped node does, `DROP_FLUSH_BOUND`.
pub(super) struct Patience {
    /// Closed when the host drops the stop's future.
    host: watch::Receiver<()>,
    until: Option<Instant>,
}

impl Patience {
    /// Returns once there is none left. May be dropped and called again.
    pub(super) async fn run_out(&mut self) {
        let until = match self.until {
            Some(until) => until,
            None => {
                let _ = self.host.changed().await;
                *self.until.insert(Instant::now() + super::DROP_FLUSH_BOUND)
            }
        };
        tokio::time::sleep_until(until).await;
    }

    /// What `wait` came to, or `None` when patience ran out first.
    pub(super) async fn wait_for<T>(&mut self, wait: impl Future<Output = T>) -> Option<T> {
        tokio::select! {
            biased;
            done = wait => Some(done),
            () = self.run_out() => None,
        }
    }
}

/// The senders and allocator a runtime-attached interface needs, valid for
/// one run. Cloned out of the lock by each caller.
#[derive(Clone)]
pub(crate) struct Running {
    pub(crate) runtime: tokio::runtime::Handle,
    pub(crate) new_iface_tx: mpsc::Sender<InterfaceHandle>,
    pub(crate) iface_id_counter: Arc<AtomicUsize>,
    pub(crate) reconnect_tx: mpsc::Sender<InterfaceId>,
    pub(crate) tunnel_notify_tx: mpsc::Sender<InterfaceId>,
    pub(crate) peer_event_tx: mpsc::Sender<(InterfaceId, crate::interfaces::PeerEvent)>,
    pub(crate) remove_iface_tx: mpsc::Sender<InterfaceId>,
}

/// The once-a-second traffic sampler of one run, and the flag that ends it.
/// Before leviculum#90 each `start` spawned one that ended only when the
/// node was dropped, so every suspend/resume cycle leaked a thread.
pub(crate) struct TrafficCounter {
    stop: Arc<AtomicBool>,
    thread: std::thread::JoinHandle<()>,
}

impl TrafficCounter {
    pub(crate) fn new(stop: Arc<AtomicBool>, thread: std::thread::JoinHandle<()>) -> Self {
        TrafficCounter { stop, thread }
    }

    /// Ask the thread to end and wait for it. It parks between samples, so
    /// the wait is a wake-up, not a sleep.
    pub(crate) fn end(self) {
        self.tell();
        let _ = self.thread.join();
    }

    fn tell(&self) {
        self.stop.store(true, Ordering::Release);
        self.thread.thread().unpark();
    }
}

impl ReticulumNode {
    /// The per-run senders, or `NotRunning`.
    pub(crate) fn running(&self) -> Result<Running, Error> {
        self.run
            .lock_recover()
            .running
            .clone()
            .ok_or(Error::NotRunning)
    }

    /// The commit channel of the current run (see [`RunState`]).
    pub(crate) fn action_dispatch_tx(&self) -> super::ActionTx {
        self.run.lock_recover().action_dispatch_tx.clone()
    }

    /// The run's state, once no stop is at work on the run before it
    /// (+ciris, leviculum#132). Until that one ends it has its ports bound,
    /// and its event loop closes the completion waits on the way out, which
    /// would be the next run's.
    pub(super) async fn run_at_rest(&self) -> TrackedGuard<'_, RunState> {
        loop {
            let mut ending = {
                let run = self.run.lock_recover();
                match run.ending.clone() {
                    Some(ending) if ending.has_changed().is_ok() => ending,
                    _ => return run,
                }
            };
            let _ = ending.changed().await;
        }
    }

    /// End the current run on a thread of its own and wait for that (+ciris,
    /// leviculum#132). The caller may drop this future at any await, so
    /// nothing of the run is in it: a stop that is given up on still ends,
    /// only without waiting for others.
    pub(super) async fn stop_run(&self, signal: StopSignal) -> Result<(), Error> {
        let (done, ended) = oneshot::channel();
        let (over, ending) = watch::channel(());
        let (waiting, host) = watch::channel(());
        {
            let dispatch = super::ActionTx::detached(mpsc::channel(1).0);
            let mut stopped = RunState::new(dispatch);
            stopped.ending = Some(ending);
            let mut at_rest = self.run_at_rest().await;
            self.bulk.pause(); // +ciris: what waits to leave is the node's own
            let run = std::mem::replace(&mut *at_rest, stopped);
            drop(at_rest);
            let inner = Arc::clone(&self.inner);
            let goodbyes = self.goodbyes.clone();
            let patience = Patience { host, until: None };
            // With no thread to be had the run is dropped, which closes its
            // sockets; what it learnt stays in memory for the next stop.
            std::thread::Builder::new()
                .name("reticulum-stop".to_string())
                .spawn(move || {
                    // Its own small runtime, so no wait here depends on the
                    // one being ended, or on what the host's has enabled.
                    let result = tokio::runtime::Builder::new_current_thread()
                        .enable_time()
                        .build()
                        .map_err(Error::Io)
                        .and_then(|rt| {
                            rt.block_on(Self::wind_down(run, signal, &inner, &goodbyes, patience))
                        });
                    drop(over);
                    let _ = done.send(result);
                })
                .map_err(Error::Io)?;
        }
        let result = ended.await;
        drop(waiting);
        result.unwrap_or_else(|_| Err(Error::Config("the stop panicked".to_string())))
    }
}

/// What the event loop is told about stopping (leviculum#97).
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum StopSignal {
    /// Keep running.
    Run,
    /// Stop; links stay in the table, as [`ReticulumNode::stop`] always left
    /// them.
    ///
    /// [`ReticulumNode::stop`]: super::ReticulumNode::stop
    Stop,
    /// Stop, closing every link last thing (`stop_shared`): the loop is the
    /// only thing that can still land one, so once it has closed them
    /// nothing is left frozen for a host to find on a stopped node.
    StopClosingLinks,
}

#[cfg(test)]
mod tests;
