//! Bulk streams: reliable transfers over one link at the speed of the path
//! (+ciris).
//!
//! The two reliable shapes a link has were made for slow paths and stay as
//! they are, for every peer: a Channel is one ordered window of small
//! messages, and a Resource has at most 75 parts in flight, a hundred
//! kilobytes a round trip on a direct path. A gigabit path tens of
//! milliseconds long holds megabytes.
//!
//! A [`Session`] is the third shape, for two ends that both have it. It
//! carries any number of independent one-way byte streams, each with its own
//! priority; a lost packet holds up only the streams whose bytes it carried,
//! and a small message does not wait for a big file. The receiver says how
//! much it is ready to hold, for each stream and in all, so a reader that is
//! slow or absent costs a bounded amount of memory. What is in flight is
//! bounded by a model of the path (`control`) that keeps the queue it
//! builds short, whoever else shares the path.
//!
//! On the wire it is link DATA packets with context
//! [`crate::packet::PacketContext::Bulk`] (`0xF1`, a byte the reference does
//! not assign), sealed like any link packet; [`wire`] says what is inside.
//! The rules for loss, acknowledgement and credit are those of QUIC
//! (RFC 9000 and 9002). A peer that does not know the context drops the
//! packets unread, so an opener that hears nothing back knows to fall back
//! ([`Session::answered`]).
//!
//! Sans-io: the host feeds [`Session::handle`] opened packets, takes what
//! [`Session::poll`] writes, seals and sends it, and calls again when
//! [`Session::next_timeout`] says so. Nothing here reads a clock, and
//! nothing runs unless a host makes a session: a board that never does pays
//! nothing.

mod company;
mod control;
mod insist;
mod line;
mod ranges;
mod session;
#[cfg(test)]
mod sim;
#[cfg(test)]
mod tests;
mod trains;
mod turns;
mod uplink;
pub mod wire;

pub use company::{Company, Flows, Traffic};
pub use session::{
    Chunk, Config, Event, Failure, HomeRoom, Packet, Read, Session, SessionStats, Taken,
};
pub use uplink::{Through, Uplink, Waits};

/// Bytes a stream, and a session, may send before the peer has said how much
/// it takes: a small message goes out with the first packet.
pub const FIRST_CREDIT: u64 = 64 * 1024;
/// And how many streams.
pub const FIRST_STREAMS: u64 = 16;

/// Why a stream was given up. Codes up to `u32::MAX` are the applications';
/// this one says that nobody takes it,
pub const REFUSED: u64 = 1 << 32;
/// and this one that it has not arrived by the time its writer set
/// ([`Session::set_deadline`]).
pub const LATE: u64 = REFUSED + 1;
