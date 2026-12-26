//! A link request that one neighbour hears and nobody else (+ciris,
//! leviculum#72); see [`leviculum_core::node::NodeCore::connect_toward`].

use std::time::Duration;

use leviculum_core::node::NextHop;
use leviculum_core::transport::TickOutput;
use leviculum_core::{DestinationHash, LinkId};

use super::{dispatch_committed, LinkHandle, ReticulumNode, StdNodeCore};
use crate::error::Error;
use crate::sync_ext::MutexRecover;

impl ReticulumNode {
    /// Open a link to `dest` with a request that goes to `hop` and nowhere
    /// else (leviculum#72). For a destination that is never announced
    /// ([`Destination::never_announced`](leviculum_core::Destination::never_announced)):
    /// [`connect`](Self::connect) has no path to one, and would show its
    /// address on every interface.
    ///
    /// Every repeat of the request goes the same way, and only an answer from
    /// there is taken. If the interface goes away the dial fails with it. No
    /// path request is ever sent for `dest`, and a path to it is not used.
    /// Everybody on the interface hears the request if it is a shared medium.
    ///
    /// `establish_timeout` is the budget for the link: one request, this long,
    /// and no repeat. `None`: the usual timeout and repeats.
    ///
    /// # Errors
    /// Nothing has been sent when this fails. [`Error::NoRouteToHop`] when
    /// there is no way to `hop`, or its line is down. Ask for a way with
    /// [`request_path`](Self::request_path), which names only the neighbour.
    /// [`Error::HopNotDirect`] when it is behind another node, which would have
    /// to pass the request on and cannot. Otherwise as
    /// [`connect`](Self::connect). Takes the core lock.
    pub async fn connect_toward(
        &self,
        dest: &DestinationHash,
        dest_signing_key: &[u8; 32],
        hop: NextHop,
        establish_timeout: Option<Duration>,
    ) -> Result<LinkHandle, Error> {
        self.dial_by_a_chosen_way(|core| {
            let budget = establish_timeout.map(as_budget);
            Ok(core.connect_toward(*dest, dest_signing_key, hop, budget)?)
        })
        .await
    }

    /// Dial by a way that the host chose, once the core knows which interfaces
    /// are connected. The event loop says so only with its next output.
    pub(super) async fn dial_by_a_chosen_way(
        &self,
        dial: impl FnOnce(&mut StdNodeCore) -> Result<(LinkId, TickOutput), Error>,
    ) -> Result<LinkHandle, Error> {
        let link_id = dispatch_committed(&self.action_dispatch_tx(), &self.inner, || {
            let mut core = self.inner.lock_recover();
            for (&interface, counters) in self.iface_stats_map.lock_recover().iter() {
                core.set_interface_connected(interface, counters.is_online());
            }
            dial(&mut core)
        })
        .await?;
        Ok(self.link_handle(&link_id))
    }
}

/// The time a host gives a dial, in the core's milliseconds.
pub(super) fn as_budget(time: Duration) -> u32 {
    u32::try_from(time.as_millis()).unwrap_or(u32::MAX).max(1)
}

#[cfg(test)]
mod tests {
    use std::collections::{BTreeMap, BTreeSet};
    use std::sync::Arc;

    use leviculum_core::traits::{InterfaceKind, InterfaceMode};
    use leviculum_core::transport::{dispatch_actions, Action, InterfaceId, PathChoice};
    use tokio::sync::mpsc;

    use crate::driver::{drain_retry_queues, queue_send_retries, PlaneCounters};
    use crate::interfaces::{
        InterfaceCounters, InterfaceHandle, InterfaceInfo, InterfaceRegistry, ReadySignal,
    };

    /// An interface with several peers behind it is full when the request comes
    /// and takes it later. It is still for the one peer: without its name the
    /// interface would give it to all of them.
    #[tokio::test]
    async fn a_request_that_had_to_wait_is_still_for_one_peer() {
        const PEER: [u8; 16] = [0x72; 16];
        let (_in, incoming) = mpsc::channel(1);
        let (outgoing, mut sent) = mpsc::channel(1);
        let mut registry = InterfaceRegistry::new();
        registry.register(InterfaceHandle {
            next_tag: None,
            egress: Default::default(),
            info: InterfaceInfo {
                transit: true,
                id: InterfaceId(0),
                name: "several_peers".into(),
                hw_mtu: None,
                is_local_client: false,
                bitrate: None,
                announce_cap_bitrate: None,
                tx_jitter_max_ms: None,
                tx_hold_spread_max_ms: None,
                acquisition: None,
                frame_turnaround_ms: None,
                ifac: None,
                mode: InterfaceMode::default(),
                kind: InterfaceKind::Unknown,
                ingress_control: None,
                path_choice: PathChoice::Hops,
            },
            incoming,
            outgoing,
            counters: Arc::new(InterfaceCounters::new()),
            credit: None,
            ready: ReadySignal::ready_immediate(),
            teardown: None,
        });
        let request = |n| Action::SendPacket {
            iface: InterfaceId(0),
            data: vec![n; 80],
            peer: Some(PEER),
        };
        let refused = dispatch_actions(
            registry.handles_mut_slice(),
            vec![request(1), request(2)],
            &BTreeMap::new(),
        );
        assert_eq!(refused.retries.len(), 1);
        let mut waiting = BTreeMap::new();
        queue_send_retries(
            refused.retries,
            &mut waiting,
            &mut BTreeSet::new(),
            &mut BTreeMap::new(),
            &PlaneCounters::default(),
            &registry,
        );
        assert_eq!(sent.try_recv().unwrap().peer, Some(PEER));
        drain_retry_queues(&mut waiting, &mut registry, 0);
        let late = sent.try_recv().unwrap();
        assert_eq!(late.data[0], 2);
        assert_eq!(late.peer, Some(PEER));
    }
}
