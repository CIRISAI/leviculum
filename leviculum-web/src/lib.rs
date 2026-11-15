//! A Reticulum node in the browser (+ciris, leviculum#109).
//!
//! `leviculum-core` is sans-IO: it needs a clock, randomness, a timer and
//! interfaces, and the host supplies them. Here the host is a web page:
//!
//! - the one interface is a `WebSocket` to a leviculum node's WebSocket
//!   server, one Reticulum packet per binary message (no HDLC or KISS);
//! - the timer is `setTimeout`, set to core's next deadline;
//! - the clock is `performance`, randomness `crypto.getRandomValues`.
//!
//! No tokio and no threads: the page's event loop drives everything.
//! [`host`] is the browser-free driver (tested on the host with `cargo
//! test`); the `web` module, built for `wasm32-unknown-unknown` only, is the
//! JS API, `WebNode`. See `docs/src/concepts/browser-node.md`.

pub mod host;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
mod web;

#[cfg(all(target_arch = "wasm32", target_os = "unknown"))]
pub use web::{WebClock, WebNode};
