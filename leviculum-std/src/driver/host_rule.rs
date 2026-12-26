//! Asking a rule that the host has set (+ciris, leviculum#79, #93).
//!
//! The core asks in the middle of its work, on the event loop and with the core
//! lock held. A panic in the rule would end the event loop, and the node with
//! it. The driver puts itself in between: it keeps a panic to the one question,
//! and says so when a rule holds the loop up.

use std::fmt::Display;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::time::Instant;

use leviculum_core::{AnnounceControl, DestinationHash};

use super::processor::panic_message;
use super::PROCESSOR_TICK_BUDGET;

/// What the host's `rule` answers about `what`, or `no` if it panics.
pub(super) fn ask_host<T>(
    rule: &'static str,
    what: &dyn Display,
    no: T,
    ask: impl FnOnce() -> T,
) -> T {
    let started = Instant::now();
    let answer = catch_unwind(AssertUnwindSafe(ask));
    let elapsed = started.elapsed();
    if elapsed > PROCESSOR_TICK_BUDGET {
        tracing::warn!(
            event = "HOST_RULE_OVER_BUDGET",
            rule,
            about = %what,
            elapsed_us = elapsed.as_micros() as u64,
            budget_us = PROCESSOR_TICK_BUDGET.as_micros() as u64,
        );
    }
    answer.unwrap_or_else(|payload| {
        // Two lines: a panic's message is prose, which no field of an
        // `event=` line can hold.
        tracing::error!(event = "HOST_RULE_PANICKED", rule, about = %what);
        let message = panic_message(payload.as_ref());
        tracing::error!("the rule {rule} panicked, asked about {what}: {message}");
        no
    })
}

/// The host's [`AnnounceControl`], as the core may call it. A destination it
/// panics about is not announced.
pub(super) struct AnnounceRule(pub Box<dyn AnnounceControl>);

impl AnnounceControl for AnnounceRule {
    fn should_suppress_announce(&self, dest: &DestinationHash) -> bool {
        ask_host("announce_control", dest, true, || {
            self.0.should_suppress_announce(dest)
        })
    }
}

#[cfg(test)]
mod tests {
    use std::time::Duration;

    use super::*;
    use crate::test_support::log_capture::{capture_logs, captured};

    #[test]
    fn a_rule_that_breaks_or_dawdles_is_reported() {
        let (log, _guard) = capture_logs();
        let answer = ask_host("the_rule", &"it", false, || panic!("in so many words"));
        assert!(!answer);
        let said = captured(&log);
        assert!(said.contains("HOST_RULE_PANICKED"), "{said}");
        assert!(said.contains("in so many words"), "{said}");

        let (log, _guard) = capture_logs();
        let late = ask_host("the_rule", &"it", false, || {
            std::thread::sleep(PROCESSOR_TICK_BUDGET + Duration::from_millis(5));
            true
        });
        assert!(late, "late is not wrong");
        let said = captured(&log);
        assert!(said.contains("HOST_RULE_OVER_BUDGET"), "{said}");
        assert!(!said.contains("HOST_RULE_PANICKED"), "{said}");
    }
}
