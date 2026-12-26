//! Test-harness scaffolding shared between integration tests and mvr tests.
//!
//! Stage 6 (Codeberg #39 piece 1) introduces:
//!
//! - [`tracing_setup`] — process-global subscriber installer that
//!   composes the standard fmt layer with an optional event-log layer.
//!   Used by `tests/rnsd_interop/common.rs::init_tracing()`.
//!
//! [`log_capture`] is the per-test counterpart: a thread-local `fmt`
//! subscriber writing into a buffer, shared by the interface test modules
//! that assert on a formatted line.

pub mod event_log;
pub mod log_capture;
/// The host-wide test port allocator the integration suites draw from,
/// shared by source so a unit test that binds real sockets on fixed numbers
/// can draw from the same counter instead (LV-1494). Its band 61000-65000
/// sits above the kernel's ephemeral range and its flock'd counter keeps two
/// test processes from ever being handed the same number; see that file's
/// module docs for the contract.
#[cfg(test)]
#[path = "../../tests/support/port_alloc.rs"]
#[allow(dead_code)]
pub mod port_alloc;
pub mod tracing_setup;
pub mod warn_capture;
