//! Asking the host before a link request is answered (+ciris, leviculum#79);
//! see [`leviculum_core::link_admission`].
//!
//! The core calls the rule in the middle of packet processing, on the event
//! loop. The driver puts itself in between for what the core cannot do: name
//! the remote address, and what [`ask_host`] does for every rule.

use std::sync::{Arc, Weak};

use leviculum_core::link_admission::{LinkAdmissionHook, LinkDecision, LinkRequest};
use leviculum_core::LinkId;

use super::host_rule::ask_host;
use super::ReticulumNode;
use crate::interfaces::InterfaceStatsMap;
use crate::sync_ext::MutexRecover;

impl ReticulumNode {
    /// Set the rule that says which link requests for this node's destinations
    /// are answered (leviculum#79), or take it away with `None`. Without one
    /// all of them are.
    ///
    /// It is asked before any key is made for the link, so a refused request
    /// costs the call and nothing else. The peer is not told: it hears nothing
    /// and runs into its own time-out. A leviculum peer repeats the request
    /// before that, and each repeat is a new question. Set the rule before
    /// [`start`](Self::start) and no request goes unasked.
    ///
    /// **The rule runs on the event loop with the core lock held.** Nothing is
    /// read or sent until it returns. It decides from the request and from its
    /// own state, in microseconds, under the same rules as a
    /// [`CoreProcessor`](super::CoreProcessor):
    ///
    /// - It never calls the node. That would take the core lock a second time,
    ///   which panics.
    /// - It never waits, least of all for a lock that another thread holds
    ///   while it calls the node. Neither would ever go on, and nothing can
    ///   report it.
    /// - A panic in it refuses the request it was asked about. It is logged as
    ///   `HOST_RULE_PANICKED`, and the rule is asked about the next one.
    /// - More than [`PROCESSOR_TICK_BUDGET`](super::PROCESSOR_TICK_BUDGET) is
    ///   logged as `HOST_RULE_OVER_BUDGET`.
    ///
    /// Takes the core lock.
    pub fn set_link_admission(&self, hook: Option<LinkAdmissionHook>) {
        let interfaces = Arc::downgrade(&self.iface_stats_map);
        let hook = hook.map(|hook| on_the_event_loop(hook, interfaces));
        self.inner.lock_recover().set_link_admission(hook);
    }

    /// Link requests the rule has refused so far, those included in which it
    /// panicked. Takes the core lock.
    pub fn link_refusals(&self) -> u64 {
        self.inner.lock_recover().link_refusals()
    }
}

type Interfaces = Weak<<InterfaceStatsMap as std::ops::Deref>::Target>;

/// The host's rule, as the core may call it.
fn on_the_event_loop(mut hook: LinkAdmissionHook, interfaces: Interfaces) -> LinkAdmissionHook {
    Box::new(move |request| {
        let request = LinkRequest {
            remote_addr: remote_addr(&interfaces, request.interface),
            ..*request
        };
        let link = LinkId::new(request.link_id);
        let no = LinkDecision::Refuse { reason: "panic" };
        ask_host("link_admission", &link, no, || hook(&request))
    })
}

fn remote_addr(interfaces: &Interfaces, index: usize) -> Option<std::net::SocketAddr> {
    let interfaces = interfaces.upgrade()?;
    let counters = interfaces.lock_recover().get(&index).cloned()?;
    counters.remote.get()
}

#[cfg(test)]
mod tests {
    use std::collections::BTreeMap;
    use std::sync::Mutex;

    use super::*;
    use crate::interfaces::InterfaceCounters;

    fn request(interface: usize) -> LinkRequest {
        LinkRequest {
            link_id: [0x79; 16],
            destination_hash: [0x0d; 16],
            interface,
            hops: 1,
            direct: false,
            remote_addr: None,
        }
    }

    #[test]
    fn a_rule_that_panics_refuses() {
        let interfaces = InterfaceStatsMap::default();
        let mut rule = on_the_event_loop(Box::new(|_| panic!()), Arc::downgrade(&interfaces));
        let refused = LinkDecision::Refuse { reason: "panic" };
        assert_eq!(rule(&request(0)), refused);
    }

    /// The address is the interface's, and there is none for one that has not
    /// said any, is gone, or outlived its node.
    #[test]
    fn the_address_is_the_one_of_the_interface() {
        let peer = "192.0.2.79:4242".parse().unwrap();
        let named = Arc::new(InterfaceCounters::new());
        named.remote.set(peer);
        let nameless = Arc::new(InterfaceCounters::new());
        let interfaces: InterfaceStatsMap =
            Arc::new(Mutex::new(BTreeMap::from([(4, named), (5, nameless)])));
        let (told, asked) = std::sync::mpsc::channel();
        let mut rule = on_the_event_loop(
            Box::new(move |request| {
                told.send(*request).unwrap();
                LinkDecision::Accept
            }),
            Arc::downgrade(&interfaces),
        );
        for (interface, remote_addr) in [(4, Some(peer)), (5, None), (6, None)] {
            rule(&request(interface));
            let expected = LinkRequest {
                remote_addr,
                ..request(interface)
            };
            assert_eq!(asked.try_recv(), Ok(expected));
        }
        drop(interfaces);
        rule(&request(4));
        assert_eq!(asked.try_recv(), Ok(request(4)));
    }
}
