//! Asking the host before a link request is answered (+ciris, leviculum#79);
//! see [`leviculum_core::link_admission`].
//!
//! The core calls the rule in the middle of packet processing, on the event
//! loop. The driver puts itself in between for what the core cannot do: name
//! the remote address, keep a panic from ending the event loop, and say so when
//! the rule holds the loop up.

use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Weak};
use std::time::Instant;

use leviculum_core::link_admission::{LinkAdmissionHook, LinkDecision, LinkRequest};
use leviculum_core::LinkId;

use super::{ReticulumNode, PROCESSOR_TICK_BUDGET};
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
    ///   `LINK_ADMISSION_PANICKED`, and the rule is asked about the next one.
    /// - More than [`PROCESSOR_TICK_BUDGET`] is logged as
    ///   `LINK_ADMISSION_OVER_BUDGET`.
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
        let started = Instant::now();
        let answer = catch_unwind(AssertUnwindSafe(|| hook(&request)));
        let elapsed = started.elapsed();
        if elapsed > PROCESSOR_TICK_BUDGET {
            tracing::warn!(
                event = "LINK_ADMISSION_OVER_BUDGET",
                link = %link,
                elapsed_us = elapsed.as_micros() as u64,
                budget_us = PROCESSOR_TICK_BUDGET.as_micros() as u64,
            );
        }
        answer.unwrap_or_else(|payload| {
            let message = payload
                .downcast_ref::<&'static str>()
                .copied()
                .or_else(|| payload.downcast_ref::<String>().map(String::as_str))
                .unwrap_or("<non-string panic payload>");
            // Two lines: a panic's message is prose, which no field of an
            // `event=` line can hold.
            tracing::error!(event = "LINK_ADMISSION_PANICKED", link = %link);
            tracing::error!("the link admission rule panicked, link {link} is refused: {message}");
            LinkDecision::Refuse { reason: "panic" }
        })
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
    use std::fmt::Debug;
    use std::sync::Mutex;
    use std::time::Duration;

    use tracing::field::{Field, Visit};
    use tracing_subscriber::layer::{Context, Layer, SubscriberExt};

    use super::*;
    use crate::interfaces::InterfaceCounters;

    /// The `event=` names logged on this thread.
    #[derive(Clone, Default)]
    struct Events(Arc<Mutex<Vec<String>>>);

    impl Visit for Events {
        fn record_debug(&mut self, _: &Field, _: &dyn Debug) {}
        fn record_str(&mut self, field: &Field, value: &str) {
            if field.name() == "event" {
                self.0.lock().unwrap().push(value.to_string());
            }
        }
    }

    impl<S: tracing::Subscriber> Layer<S> for Events {
        fn on_event(&self, event: &tracing::Event<'_>, _: Context<'_, S>) {
            event.record(&mut self.clone());
        }
    }

    fn events_of(run: impl FnOnce()) -> Vec<String> {
        let events = Events::default();
        let log = tracing_subscriber::registry().with(events.clone());
        tracing::subscriber::with_default(log, run);
        let logged = events.0.lock().unwrap().clone();
        logged
    }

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
    fn a_rule_that_breaks_or_dawdles_is_reported() {
        let interfaces = InterfaceStatsMap::default();
        let ask = |hook: LinkAdmissionHook| {
            on_the_event_loop(hook, Arc::downgrade(&interfaces))(&request(0))
        };
        let refused = LinkDecision::Refuse { reason: "panic" };
        let logged = events_of(|| {
            assert_eq!(ask(Box::new(|_| panic!("in so many words"))), refused);
        });
        // Printing the panic can take longer than the budget is.
        assert!(logged.contains(&"LINK_ADMISSION_PANICKED".to_string()));

        let logged = events_of(|| {
            let slow = ask(Box::new(|_| {
                std::thread::sleep(PROCESSOR_TICK_BUDGET + Duration::from_millis(5));
                LinkDecision::Accept
            }));
            assert_eq!(slow, LinkDecision::Accept, "late is not wrong");
        });
        assert_eq!(logged, ["LINK_ADMISSION_OVER_BUDGET"]);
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
