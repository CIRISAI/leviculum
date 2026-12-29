//! Channel system for reliable, bidirectional message delivery over Links
//!
//! Channels provide:
//! - Reliability (automatic retries)
//! - Ordering (16-bit sequence numbers)
//! - Message framing (typed messages with registration)
//! - Flow control (window-based congestion control)
//!
//! # Wire Format
//!
//! ```text
//! [MSGTYPE: 2 bytes BE] [SEQUENCE: 2 bytes BE] [LENGTH: 2 bytes BE] [DATA: variable]
//! ```
//!
//! # Example
//!
//! ```
//! use leviculum_core::link::channel::{Channel, Message, ChannelError};
//!
//! // Define a custom message type
//! struct MyMessage { data: Vec<u8> }
//!
//! impl Message for MyMessage {
//!     const MSGTYPE: u16 = 0x0001;
//!     fn pack(&self) -> Vec<u8> { self.data.clone() }
//!     fn unpack(data: &[u8]) -> Result<Self, ChannelError> {
//!         Ok(Self { data: data.to_vec() })
//!     }
//! }
//!
//! // Create channel and send message
//! let mut channel = Channel::new();
//! let msg = MyMessage { data: vec![1, 2, 3] };
//! let packet_data = channel.send(&msg, 400, 1000, 100).unwrap();
//! assert!(!packet_data.is_empty());
//! ```

mod buffer;
mod envelope;
mod error;
mod stream;

pub use buffer::{max_data_len, stream_overhead, ReadResult, MAX_CHUNK_LEN};
#[cfg(feature = "compression")]
pub use buffer::{CompressingWriter, COMPRESSION_MIN_SIZE, COMPRESSION_TRIES, MAX_DECOMPRESS_SIZE};
pub use envelope::Envelope;
pub use error::ChannelError;
pub use stream::StreamDataMessage;

use alloc::collections::VecDeque;
use alloc::vec::Vec;

use crate::constants::{
    CHANNEL_BACKOFF_BASE, CHANNEL_ENVELOPE_HEADER_SIZE, CHANNEL_MAX_TRIES,
    CHANNEL_MIN_TIMEOUT_BASE_MS, CHANNEL_MSGTYPE_RESERVED, CHANNEL_RTT_FAST_MS,
    CHANNEL_RTT_MEDIUM_MS, CHANNEL_RTT_TIMEOUT_MULTIPLIER, CHANNEL_RTT_VERY_SLOW_MS,
    CHANNEL_RX_RING_MAX, CHANNEL_SEQ_MODULUS, CHANNEL_WINDOW_INITIAL, CHANNEL_WINDOW_MAX_FAST,
    CHANNEL_WINDOW_MAX_MEDIUM, CHANNEL_WINDOW_MAX_SLOW, CHANNEL_WINDOW_MAX_VERY_SLOW,
    CHANNEL_WINDOW_MIN_FAST, CHANNEL_WINDOW_MIN_SLOW, CHANNEL_WINDOW_MIN_VERY_SLOW,
};

/// Calculate f64 power for small non-negative integer exponents
///
/// This is a no_std compatible implementation of `f64::powf()`. In no_std
/// environments, the standard library's `f64::powf()` is not available
/// because it relies on the system's math library (libm).
///
/// For the channel timeout formula, exponents are always small non-negative
/// integers (typically 0-5), so simple iterative multiplication is sufficient
/// and more efficient than a general power function.
///
/// # Arguments
/// * `base` - The base value
/// * `exp` - The exponent (must be a small non-negative integer)
///
/// # Example
/// ```text
/// pow_f64(1.5, 0) == 1.0
/// pow_f64(1.5, 1) == 1.5
/// pow_f64(1.5, 2) == 2.25
/// ```
fn pow_f64(base: f64, exp: u32) -> f64 {
    let mut result = 1.0;
    for _ in 0..exp {
        result *= base;
    }
    result
}

/// +ciris (RACK, re-review 8 R4): `a` comes after `b` in 16-bit serial
/// order (RFC 1982); the ring never holds more than a window, far below 2^15.
fn seq_after(a: u16, b: u16) -> bool {
    let d = a.wrapping_sub(b);
    d != 0 && d < 0x8000
}

/// +ciris (RACK, re-review 8 R4): `outbound`'s last transmission was sent
/// before the one sent at `latest` with sequence `latest_seq`: earlier in
/// time, or in the same millisecond and earlier in sequence order (RFC 8985
/// breaks ties by send order; a poll's retransmissions share one `now`).
fn sent_before(outbound: &OutboundEnvelope, latest: u64, latest_seq: u16) -> bool {
    outbound.sent_at_ms < latest
        || (outbound.sent_at_ms == latest && seq_after(latest_seq, outbound.envelope.sequence))
}

/// Calculate retransmit timeout with additive queue delay.
///
/// Formula: (base_rto + queue_delay) * BACKOFF_BASE^(tries-1)
///   where base_rto = max(rtt * RTT_MULTIPLIER, MIN_TIMEOUT)
///         queue_delay = queue_len * (rtt / window)
///
/// The queue delay estimates how long this packet must wait behind
/// earlier packets in the tx_ring, using SRTT/window as inter-delivery time.
fn calculate_timeout(tries: u8, rtt_ms: u64, queue_len: usize, window: usize) -> u64 {
    let base_rto =
        (rtt_ms as f64 * CHANNEL_RTT_TIMEOUT_MULTIPLIER).max(CHANNEL_MIN_TIMEOUT_BASE_MS);
    let retry_factor = pow_f64(CHANNEL_BACKOFF_BASE, tries.saturating_sub(1) as u32);
    let w = (window as f64).max(1.0);
    let queue_delay = queue_len as f64 * (rtt_ms as f64 / w);

    ((base_rto + queue_delay) * retry_factor) as u64
}

/// Message trait - all channel messages must implement this
pub trait Message: Sized {
    /// Unique message type identifier (< 0xf000)
    const MSGTYPE: u16;

    /// Pack message into bytes
    fn pack(&self) -> Vec<u8>;

    /// Unpack message from bytes
    fn unpack(data: &[u8]) -> Result<Self, ChannelError>;
}

/// Message delivery state
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum MessageState {
    /// Message created but not yet sent
    New,
    /// Message sent, awaiting acknowledgment
    Sent,
    /// Message delivery confirmed
    Delivered,
    /// Message delivery failed (max retries exceeded)
    Failed,
}

/// +ciris: the path's RTT floor: the minimum over two epochs, the running
/// one and the one before (see [`crate::constants::CHANNEL_RTT_FLOOR_EPOCH_MS`]).
/// It falls at once on a lower sample and rises only when an epoch that held
/// the lower one ages out, or when the link moves to another interface.
#[derive(Debug, Default)]
struct RttFloor {
    previous: Option<u64>,
    current: Option<u64>,
    started_ms: u64,
    samples: u32,
    /// The first epoch on this path is full (its time and its samples):
    /// until then a queue may be all the floor has seen.
    seasoned: bool,
}

impl RttFloor {
    fn value(&self) -> Option<u64> {
        match (self.previous, self.current) {
            (Some(a), Some(b)) => Some(a.min(b)),
            (a, b) => a.or(b),
        }
    }

    fn record(&mut self, sent_ms: u64, now_ms: u64) {
        let rtt = now_ms.saturating_sub(sent_ms);
        if rtt == 0 {
            return;
        }
        let epoch_over = self.samples >= crate::constants::CHANNEL_RTT_FLOOR_EPOCH_SAMPLES
            && now_ms.saturating_sub(self.started_ms)
                >= crate::constants::CHANNEL_RTT_FLOOR_EPOCH_MS;
        if epoch_over {
            self.seasoned = true;
            self.previous = self.current.take();
            self.samples = 0;
        }
        if self.samples == 0 {
            self.started_ms = now_ms;
        }
        self.samples = self.samples.saturating_add(1);
        self.current = Some(self.current.map_or(rtt, |m| m.min(rtt)));
    }
}

/// Outbound envelope tracking
#[derive(Debug)]
struct OutboundEnvelope {
    /// The envelope data
    envelope: Envelope,
    /// Current delivery state
    state: MessageState,
    /// Number of transmission attempts
    tries: u8,
    /// When the envelope was last sent (milliseconds)
    sent_at_ms: u64,
    /// +ciris (leviculum#113, RACK while held): when its timer was last
    /// armed: at each send, and at a timeout that did not resend it (a
    /// queued message). `sent_at_ms` stays the last real transmission.
    armed_at_ms: u64,
    /// +ciris (RACK while held, re-review 8 R1): its #94 deadline passed and
    /// the MSG_EXPIRED marker that replaced it has not been sent yet: it is
    /// resent at its next timer whatever RACK says, so a receiver waiting
    /// on that sequence is released.
    marker_unsent: bool,
    /// +ciris (leviculum#113): when it was first sent: the start of its
    /// retry span.
    first_sent_ms: u64,
    /// tx_ring length at the time this envelope was first sent.
    /// Used for timeout calculation to avoid death-spiral where growing
    /// queue inflates timeouts during drain.
    queue_len_at_send: usize,
    /// +ciris (leviculum#113, review 6 finding 2): the window when it was
    /// first sent, before any of its retransmissions shrank it: what a
    /// proof showing them spurious restores, and no more.
    window_at_send: usize,
    /// +ciris (re-review 7 N1): the window decrements this message's own
    /// timeouts actually APPLIED, by retransmission (index 0 = the timeout
    /// that sent attempt 2; the last slot gathers every one past 8). A
    /// timeout at the window floor applies none. What a proof showing those
    /// retransmissions spurious gives back, and no more.
    applied_decrements: [u8; 8],
    /// +ciris (leviculum#94): past this, retransmit a [`timed::MSG_EXPIRED`]
    /// in the frame's place.
    deadline_ms: Option<u64>,
    /// +ciris (leviculum#131): sent past the window
    /// ([`Channel::send_system_raw_now`]), so it takes no place in it.
    past_window: bool,
    /// +ciris (leviculum#122): the tries spent before the link moved to the
    /// path it is on ([`Channel::path_changed`]).
    tries_elsewhere: u8,
    /// +ciris (leviculum#113): how often it was sent on the path the link is
    /// on. Not `tries`, which also counts the timeouts at which it only
    /// waited behind an older message.
    sends: u8,
    /// +ciris (leviculum#122): what its retries may last is counted from
    /// here: its first send, or a later move of the link, at most one stale
    /// bound after it.
    span_from_ms: u64,
}

impl OutboundEnvelope {
    fn new(envelope: Envelope) -> Self {
        Self {
            envelope,
            state: MessageState::New,
            tries: 0,
            sent_at_ms: 0,
            armed_at_ms: 0,
            marker_unsent: false,
            first_sent_ms: 0,
            queue_len_at_send: 0,
            window_at_send: 0,
            applied_decrements: [0; 8],
            deadline_ms: None,
            past_window: false,
            tries_elsewhere: 0,
            sends: 0,
            span_from_ms: 0,
        }
    }

    /// +ciris (leviculum#122): the tries that count on the path the link is
    /// on: what a timeout backs off by, and what it runs out of. `tries`
    /// itself goes on, it numbers the attempts.
    fn tries_here(&self) -> u8 {
        self.tries.saturating_sub(self.tries_elsewhere)
    }
}

/// Actions that may need to be taken after polling
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ChannelAction {
    /// Retransmit this packet data
    Retransmit {
        /// Sequence number of the envelope
        sequence: u16,
        /// Packed envelope data to transmit
        data: Vec<u8>,
        /// Which attempt this is (2 = first retry, 3 = second, etc.)
        tries: u8,
    },
    /// Link should be torn down (max retries exceeded)
    TearDownLink,
    /// +ciris (leviculum#94): a frame's deadline passed before it was
    /// confirmed; its retransmissions now carry [`timed::MSG_EXPIRED`].
    Expired {
        /// Sequence number of the frame.
        sequence: u16,
    },
}

/// Outcome of receiving a channel message, determines proof behavior.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ReceiveOutcome {
    /// Message delivered in-order. Caller should send proof and emit event.
    Delivered(Envelope),
    /// Out-of-order, buffered in rx_ring. Do NOT send proof yet.
    Buffered,
    /// Duplicate of already-delivered message (seq < next_expected).
    /// Caller should send proof so sender stops retransmitting.
    AlreadyDelivered,
    /// Duplicate of message already in rx_ring buffer.
    /// Do NOT send proof, the gap is still open.
    DuplicateBuffered,
}

/// Channel for reliable message delivery over a Link
#[derive(Debug)]
pub struct Channel {
    /// Next sequence number to use for outgoing messages
    next_tx_sequence: u16,
    /// Next expected sequence number for incoming messages
    next_rx_sequence: u16,
    /// Outbound envelopes awaiting acknowledgment
    tx_ring: VecDeque<OutboundEnvelope>,
    /// Inbound envelopes received out of order, with proof hash for deferred proving.
    /// The `[u8; 32]` is the packet hash needed to build a proof when the message is
    /// eventually drained and delivered in-order to the application.
    rx_ring: VecDeque<Option<(Envelope, [u8; 32])>>,
    /// Current window size
    window: usize,
    /// Minimum window size
    window_min: usize,
    /// Maximum window size
    window_max: usize,
    /// Maximum transmission attempts
    max_tries: u8,
    /// Current pacing interval between sends (milliseconds).
    /// Base: rtt_ms / window. Adjusted by AIMD.
    pacing_interval_ms: u64,
    /// Earliest allowed time for the next send (milliseconds).
    next_send_at_ms: u64,
    /// Smoothed round-trip time (f64, milliseconds). 0.0 = not yet measured.
    srtt_ms: f64,
    /// RTT variance (f64, milliseconds). 0.0 = not yet measured.
    rttvar_ms: f64,
    /// Minimum RTT observed across unambiguous delivery samples: Karn-valid
    /// ones and, +ciris (leviculum#113), every attempt-tagged one
    /// ([`Channel::mark_delivered_attempt`]) (milliseconds).
    /// `None` until the first sample. Telemetry (leviculum#35) and, +ciris,
    /// what pacing divides by the window ([`Self::pacing_rtt_ms`]): so it is
    /// the floor of the path the link is on NOW, not of the link's life.
    rtt_floor: RttFloor,
    /// +ciris: the latest clock value this channel was handed.
    last_seen_ms: u64,
    /// +ciris: the link moved to another interface when the clock read this.
    /// A transmission sent no later went out on the path it left: its proof
    /// measures neither the new path's floor nor RACK's RTT, and RACK judges
    /// it with the slower of the two paths' RTTs ([`Self::old_path_rtt_ms`]).
    path_since_ms: Option<u64>,
    /// +ciris (review 10 D8): the RTT of the path the link left, kept at the
    /// move: the longest it showed lately (leviculum#119,
    /// [`Self::path_rtt_max`]).
    /// A transmission sent before the move is lost at its send plus the
    /// larger of this and the new path's RACK RTT, plus the reorder window:
    /// a relay's window is not judged by a direct path's 5 ms (D7), and a
    /// window lost on a dead direct path is resent together once the relay
    /// proves a later transmission, not one per held wait (D8).
    old_path_rtt_ms: u64,
    /// +ciris (leviculum#119): the longest RTT a proof has shown on the path
    /// the link is on, and when; a stale bound later the next proof replaces
    /// it. Not the latest: one fast proof just before a move says little
    /// about the messages behind it. Not the longest ever: a queue that
    /// drained a while ago would keep lost messages waiting for it.
    path_rtt_max: Option<(u64, u64)>,
    /// +ciris (leviculum#118): how often the sequence numbers sent have
    /// wrapped, and the whole number of the message expected next, as of the
    /// last frame that said its own ([`lap`]).
    tx_laps: u64,
    rx_number: u64,
    /// Cumulative bytes confirmed delivered on this channel: the packed size
    /// of every envelope removed from `tx_ring` by a delivery proof. The
    /// BBR-style delivery-rate numerator (leviculum#35); callers sample this
    /// counter periodically and difference it.
    delivered_bytes: u64,
    /// Cumulative sends rejected because the window was full
    /// (`ChannelError::Busy`) — the congestion-limited signal (leviculum#35).
    busy_rejections: u64,
    /// Cumulative sends rejected by the link pacer
    /// (`ChannelError::PacingDelay`) — backpressure, but from pacing rather
    /// than a full window (leviculum#35).
    pacing_rejections: u64,
    /// +ciris (leviculum#113): the link's stale bound as last handed to
    /// [`Channel::poll_with_inbound`], 0 until then. It bounds the RTT
    /// estimate ([`Channel::srtt_cap_ms`]).
    hold_bound_ms: u64,
    /// +ciris (leviculum#113, review 6 finding 4): the LEARNED RTT estimate,
    /// fed by every attempt-tagged proof ([`Channel::mark_delivered_attempt`])
    /// and capped at [`Channel::srtt_cap_ms`]; 0.0 when there is none.
    /// `srtt_ms` keeps today's meaning (first-try samples only, Karn): it
    /// drives pacing and the COLD ladder.
    learned_srtt_ms: f64,
    /// When the last attempt-tagged sample arrived (the learned estimate is
    /// dropped one stale bound after it).
    last_learned_sample_ms: u64,
    /// The newest evidence that the peer is alive, as last handed to
    /// [`Channel::poll_with_inbound`]: it picks the ladder per message.
    last_evidence_ms: Option<u64>,
    /// +ciris (leviculum#113): retransmissions this channel sent, and their
    /// packed envelope bytes: what a host attributes its uplink by.
    retransmits: u64,
    retransmitted_bytes: u64,
    /// +ciris (leviculum#113, RACK while held, RFC 8985): the latest
    /// transmission time among the transmissions a proof has answered
    /// (confirming or spent), and that proof's RTT; `None` before any.
    rack: Option<(u64, u64, u16)>,
}

impl Default for Channel {
    fn default() -> Self {
        Self::new()
    }
}

impl Channel {
    /// Create a new channel with default settings
    pub fn new() -> Self {
        Self {
            next_tx_sequence: 0,
            next_rx_sequence: 0,
            tx_ring: VecDeque::new(),
            rx_ring: VecDeque::new(),
            window: CHANNEL_WINDOW_INITIAL,
            window_min: CHANNEL_WINDOW_MIN_SLOW,
            window_max: CHANNEL_WINDOW_MAX_SLOW,
            max_tries: CHANNEL_MAX_TRIES,
            pacing_interval_ms: 0,
            next_send_at_ms: 0,
            srtt_ms: 0.0,
            rttvar_ms: 0.0,
            rtt_floor: RttFloor::default(),
            last_seen_ms: 0,
            path_since_ms: None,
            old_path_rtt_ms: 0,
            path_rtt_max: None,
            tx_laps: 0,
            rx_number: 0,
            delivered_bytes: 0,
            busy_rejections: 0,
            pacing_rejections: 0,
            hold_bound_ms: 0,
            learned_srtt_ms: 0.0,
            last_learned_sample_ms: 0,
            last_evidence_ms: None,
            retransmits: 0,
            retransmitted_bytes: 0,
            rack: None,
        }
    }

    /// Check if the channel is ready to send more messages
    ///
    /// Returns false if the send window is full.
    pub fn is_ready_to_send(&self) -> bool {
        self.tx_ring.iter().filter(|o| !o.past_window).count() < self.window
    }

    /// Estimated heap bytes this channel pins: both ring spines plus the
    /// envelope payloads queued in them (#388 census).
    pub(crate) fn heap_bytes(&self) -> usize {
        use crate::heap_census::vec_deque_bytes;
        let mut bytes = vec_deque_bytes(&self.tx_ring) + vec_deque_bytes(&self.rx_ring);
        for out in &self.tx_ring {
            bytes += out.envelope.data.capacity();
        }
        for (envelope, _) in self.rx_ring.iter().flatten() {
            bytes += envelope.data.capacity();
        }
        bytes
    }

    /// Get the maximum data unit for channel messages
    ///
    /// This is the link MDU minus the envelope header size, capped at the
    /// envelope's own hard ceiling: the wire length field is `u16`, so no
    /// channel payload can exceed `u16::MAX` bytes regardless of how large an
    /// MTU the link negotiated (#242 — an uncapped value let an
    /// oversized send pass the `TooLarge` guard and reach the `Envelope`
    /// length assert as a panic).
    pub fn mdu(&self, link_mdu: usize) -> usize {
        link_mdu
            .saturating_sub(CHANNEL_ENVELOPE_HEADER_SIZE)
            .min(u16::MAX as usize)
    }

    /// Get the current window size
    pub fn window(&self) -> usize {
        self.window
    }

    /// Get the maximum window size
    pub fn window_max(&self) -> usize {
        self.window_max
    }

    /// Get the number of outstanding (unacknowledged) messages
    pub fn outstanding(&self) -> usize {
        self.tx_ring.len()
    }

    /// Get the current pacing interval in milliseconds
    pub fn pacing_interval_ms(&self) -> u64 {
        self.pacing_interval_ms
    }

    /// Get the earliest allowed time for the next send
    pub fn next_send_at_ms(&self) -> u64 {
        self.next_send_at_ms
    }

    /// Get the next transmit sequence number (without incrementing)
    pub fn next_tx_sequence(&self) -> u16 {
        self.next_tx_sequence
    }

    /// Get the next expected receive sequence number
    pub fn next_rx_sequence(&self) -> u16 {
        self.next_rx_sequence
    }

    /// Get the sequence number of the most recently sent message
    ///
    /// This wraps around correctly at the sequence modulus boundary.
    pub fn last_sent_sequence(&self) -> u16 {
        if self.next_tx_sequence == 0 {
            (CHANNEL_SEQ_MODULUS - 1) as u16
        } else {
            self.next_tx_sequence - 1
        }
    }

    /// Get the smoothed RTT in milliseconds (0.0 if not yet measured)
    pub fn srtt_ms(&self) -> f64 {
        self.srtt_ms
    }

    /// +ciris (leviculum#113): the learned RTT estimate (every attempt-tagged
    /// proof, the queue delay included, capped at [`Self::srtt_cap_ms`]), or
    /// 0.0 when there is none. The retransmission timer uses it only for a
    /// message with evidence of the peer since its first send; `srtt_ms` is
    /// the first-try estimate it uses otherwise.
    pub fn learned_srtt_ms(&self) -> f64 {
        self.learned_srtt_ms
    }

    #[cfg(test)]
    pub(crate) fn set_learned_srtt_for_test(&mut self, srtt_ms: f64, sampled_at_ms: u64) {
        self.learned_srtt_ms = srtt_ms;
        self.last_learned_sample_ms = sampled_at_ms;
    }

    /// Get the RTT variance in milliseconds (0.0 if not yet measured)
    pub fn rttvar_ms(&self) -> f64 {
        self.rttvar_ms
    }

    /// Minimum unambiguous delivery RTT of the link's current path, in
    /// milliseconds (leviculum#35; attempt-tagged samples count,
    /// leviculum#113). +ciris: over the last one to two epochs of
    /// [`crate::constants::CHANNEL_RTT_FLOOR_EPOCH_MS`], and from the start
    /// when the link moves to another interface.
    pub fn min_rtt_ms(&self) -> Option<u64> {
        self.rtt_floor.value()
    }

    /// +ciris: the link moved to another interface (a direct path gained or
    /// lost): the old path's floor and RACK's RTT say nothing about this
    /// one, and transmissions already out when it moved are not its samples
    /// (RACK judged a whole relayed window lost by the first direct proof).
    /// The longest RTT the old path showed is kept for judging those
    /// transmissions ([`Self::rack_rtt_for`]). Pacing follows at once, off the
    /// handshake RTT: neither the old path's backed-off interval nor a next
    /// send it put far out carries over.
    pub(crate) fn path_changed(&mut self, handshake_rtt_ms: u64) {
        self.rtt_floor = RttFloor::default();
        // leviculum#119: a path left before it proved anything gets the wait
        // any first try gets, not the bare handshake RTT, which its own may
        // well exceed. While a message first sent before the previous move is
        // still out, that path counts too: what it was given may yet arrive.
        let mut left = match self.path_rtt_max.take() {
            Some((rtt, _)) => rtt,
            None => calculate_timeout(1, handshake_rtt_ms, 0, 1),
        };
        let mut out = self
            .tx_ring
            .iter()
            .filter(|e| e.state == MessageState::Sent);
        if out.any(|e| !self.on_this_path(e.first_sent_ms)) {
            left = left.max(self.old_path_rtt_ms);
        }
        self.old_path_rtt_ms = left;
        self.rack = None;
        self.path_since_ms = Some(self.last_seen_ms);
        // +ciris: nor does its SRTT, where it is shorter: a
        // link back on its relay judged by the direct path's few milliseconds
        // spends all its tries (1.3 s) before a slow relay's first proof can
        // arrive, and tears itself down. The handshake crossed the relay, so
        // its RTT is the least a timeout starts from; samples refine it.
        self.srtt_ms = self.srtt_ms.max(handshake_rtt_ms as f64);
        self.rttvar_ms = self.rttvar_ms.max(handshake_rtt_ms as f64 / 2.0);
        // +ciris (leviculum#122): nor do the tries a message spent there, and
        // its retry span starts here: a link back on its relay after its
        // direct path died had none left for the relay, and closed.
        // When it was first sent stays: what the old path still brings is
        // judged by that (leviculum#119).
        let latest = |first: u64| match self.hold_bound_ms {
            0 => u64::MAX,
            bound => first.saturating_add(bound),
        };
        for out in &mut self.tx_ring {
            out.tries_elsewhere = out.tries.saturating_sub(1);
            out.sends = 1;
            out.span_from_ms = self.last_seen_ms.min(latest(out.first_sent_ms));
        }
        let pacing_rtt = self.pacing_rtt_ms(handshake_rtt_ms);
        self.recalculate_pacing(pacing_rtt);
        self.pull_in_next_send(true, self.last_seen_ms);
    }

    /// +ciris (leviculum#122): the message that ran out of tries
    /// ([`ChannelAction::TearDownLink`]) ended the path the link was on and not
    /// the link: it goes out again on the one it is on now, at once.
    pub(crate) fn retry_failed(&mut self) {
        for out in &mut self.tx_ring {
            if out.state == MessageState::Failed {
                out.state = MessageState::Sent;
                out.armed_at_ms = 0;
            }
        }
    }

    /// `sent_ms` is a transmission on the path the link is on now.
    fn on_this_path(&self, sent_ms: u64) -> bool {
        self.path_since_ms.is_none_or(|since| sent_ms > since)
    }

    /// +ciris (review 10 D8): the RTT RACK judges the transmission sent at
    /// `sent_ms` by, given the current path's RACK RTT `rtt_ms`: that RTT
    /// for one sent on this path; for one sent before the move, the larger
    /// of it and the old path's ([`Self::old_path_rtt_ms`]), so neither a
    /// faster new path (D7) nor a dead old one (D8) misjudges it. The old
    /// path's counts up to half the stale bound (leviculum#119): a message
    /// lost behind a queue almost as long as the hold would otherwise be
    /// resent so late that one more loss ends a live link.
    fn rack_rtt_for(&self, sent_ms: u64, rtt_ms: u64) -> u64 {
        if self.on_this_path(sent_ms) {
            rtt_ms
        } else {
            rtt_ms.max(self.old_path_rtt_ms.min(self.hold_bound_ms / 2))
        }
    }

    /// Take one floor sample; a floor that FELL also pulls in the next send,
    /// which an older, higher floor (a queue longer than an epoch) may have
    /// put seconds away.
    fn note_rtt_floor(&mut self, sent_ms: u64, now_ms: u64) -> bool {
        if !self.on_this_path(sent_ms) {
            return false;
        }
        let before = self.rtt_floor.value();
        self.rtt_floor.record(sent_ms, now_ms);
        matches!((before, self.rtt_floor.value()), (Some(b), Some(a)) if a < b)
    }

    /// Cumulative confirmed-delivered envelope bytes (leviculum#35).
    pub fn delivered_bytes(&self) -> u64 {
        self.delivered_bytes
    }

    /// +ciris (leviculum#113): retransmissions sent so far (each counted
    /// once, whether the link built it or not).
    pub fn retransmits(&self) -> u64 {
        self.retransmits
    }

    /// +ciris (leviculum#113): the packed envelope bytes of those
    /// retransmissions (before link encryption and the packet header).
    pub fn retransmitted_bytes(&self) -> u64 {
        self.retransmitted_bytes
    }

    /// Cumulative window-full send rejections (leviculum#35).
    pub fn busy_rejections(&self) -> u64 {
        self.busy_rejections
    }

    /// Cumulative pacing send rejections (leviculum#35).
    pub fn pacing_rejections(&self) -> u64 {
        self.pacing_rejections
    }

    /// Check if the receive ring is empty
    pub fn rx_ring_is_empty(&self) -> bool {
        self.rx_ring.is_empty()
    }

    /// Whether the next expected message is buffered, so a drain would hand
    /// at least one over (a message held for a full host, 748).
    pub fn has_in_order_received(&self) -> bool {
        matches!(
            self.rx_ring.front(),
            Some(Some((envelope, _))) if envelope.sequence == self.next_rx_sequence
        )
    }

    #[cfg(test)]
    pub(crate) fn set_window_for_test(&mut self, w: usize) {
        self.window = w;
    }

    #[cfg(test)]
    pub(crate) fn set_srtt_for_test(&mut self, srtt_ms: f64) {
        self.srtt_ms = srtt_ms;
    }

    #[cfg(test)]
    pub(crate) fn set_max_tries_for_test(&mut self, t: u8) {
        self.max_tries = t;
    }

    #[cfg(test)]
    pub(crate) fn set_pacing_for_test(&mut self, interval_ms: u64, next_send_at_ms: u64) {
        self.pacing_interval_ms = interval_ms;
        self.next_send_at_ms = next_send_at_ms;
    }

    #[cfg(test)]
    pub(crate) fn set_window_bounds_for_test(&mut self, window: usize, min: usize, max: usize) {
        self.window = window;
        self.window_min = min;
        self.window_max = max;
    }

    #[cfg(test)]
    pub(crate) fn set_next_rx_sequence_for_test(&mut self, seq: u16) {
        self.next_rx_sequence = seq;
    }

    /// Seed SRTT from the handshake RTT (RFC 6298 §2.2).
    ///
    /// Treats the handshake measurement as the first RTT sample so that
    /// the very first channel timeout uses `handshake_rtt * 2.5` instead
    /// of falling back to the raw handshake value. Subsequent ACK samples
    /// refine through the normal EWMA path in `update_srtt`.
    pub fn seed_srtt(&mut self, rtt_ms: u64) {
        if rtt_ms > 0 {
            self.srtt_ms = rtt_ms as f64;
            self.rttvar_ms = rtt_ms as f64 / 2.0;
        }
    }

    /// Update SRTT from a sample RTT measurement (RFC 6298).
    fn update_srtt(&mut self, sample_ms: u64) {
        let sample = sample_ms as f64;
        if self.srtt_ms == 0.0 {
            // First measurement
            self.srtt_ms = sample;
            self.rttvar_ms = sample / 2.0;
        } else {
            // RTTVAR = (1-beta)*RTTVAR + beta*|SRTT - R|, beta = 1/4
            self.rttvar_ms = 0.75 * self.rttvar_ms + 0.25 * (self.srtt_ms - sample).abs();
            // SRTT = (1-alpha)*SRTT + alpha*R, alpha = 1/8
            self.srtt_ms = 0.875 * self.srtt_ms + 0.125 * sample;
        }
        crate::tracing::debug!(
            sample_ms,
            srtt = self.srtt_ms,
            rttvar = self.rttvar_ms,
            "channel: srtt updated"
        );
    }

    /// +ciris (leviculum#113): the RTT the learned ladder uses: the learned
    /// estimate, never below the cold one.
    fn effective_learned_rtt_ms(&self, fallback_rtt_ms: u64) -> u64 {
        let cold = self.effective_rtt_ms(fallback_rtt_ms);
        if self.learned_srtt_ms > 0.0 {
            cold.max(self.learned_srtt_ms as u64)
        } else {
            cold
        }
    }

    /// +ciris (the post-drain pacing jam): the RTT pacing divides by the
    /// window. The path's floor, `min_rtt_ms` (the minimum of every
    /// unambiguous sample of one to two epochs on this path: a queue shorter
    /// than an epoch never raises it, one fast proof after a longer queue
    /// brings it back, and a path that slowed is followed within two epochs,
    /// at once when the link moved interface), with a quarter's margin;
    /// before the first sample, today's effective RTT. Not SRTT: a queue
    /// episode's first-try proofs carry the queue's delay into SRTT, which
    /// comes down only 1/8 of its excess per new first-try sample, and each
    /// of those can only be sent at the pacing SRTT itself set: after a 3 to
    /// 15 s queue every link sat at seconds per message for tens of seconds.
    /// Timeouts keep their own estimates (cold Karn SRTT, the learned one);
    /// SRTT keeps its other readers (LinkStats, the FFI).
    fn pacing_rtt_ms(&self, fallback_rtt_ms: u64) -> u64 {
        match self.pacing_floor_ms(fallback_rtt_ms) {
            Some(floor) => (floor + floor / 4).max(1),
            None => self.effective_rtt_ms(fallback_rtt_ms),
        }
    }

    /// +ciris (review 9 D1): the floor pacing may use. Until the first epoch
    /// on this path is full, all its samples may come out of one queue (a
    /// link whose first channel message goes out behind datagram media; a
    /// link that moves mid-media, which is when a punch completes), so the
    /// floor counts only up to the handshake RTT, and after a move, before
    /// any sample, the handshake RTT stands in (SRTT may hold the old path's
    /// queue). The handshake was measured on the path the link was made on,
    /// the relay's where a direct path is gained: slower than the direct one,
    /// so a conservative figure, yet never a queue this channel sat in. That
    /// "nothing else of this channel was outstanding" would not tell a queue
    /// apart: it is other traffic's. The price: a path really slower than the
    /// handshake is paced too fast for that one epoch (the window still
    /// bounds what is out); after it the measured floor stands alone.
    fn pacing_floor_ms(&self, handshake_rtt_ms: u64) -> Option<u64> {
        let handshake = (handshake_rtt_ms > 0).then_some(handshake_rtt_ms);
        match self.min_rtt_ms() {
            Some(floor) if self.rtt_floor.seasoned => Some(floor),
            Some(floor) => Some(handshake.map_or(floor, |h| floor.min(h))),
            None => handshake.filter(|_| self.path_since_ms.is_some()),
        }
    }

    /// +ciris: the most multiplicative decrease may stretch the pacing
    /// interval: SRTT as it always was (never slower on a clear path), but no
    /// more than 4 x the path's floor (`pacing_floor_ms`): SRTT grows with a
    /// queue, and a storm drove pacing to seconds per message. Why 4: four
    /// floors per message is a quarter of the rate a clear path carries at
    /// window 1, a strong back-off that still lets enough proofs through to
    /// measure the path again. An SRTT still below the floor is the path the
    /// link left (a move): the floor stands.
    fn pacing_cap_ms(&self, fallback_rtt_ms: u64) -> u64 {
        let srtt = self.effective_rtt_ms(fallback_rtt_ms);
        match self.pacing_floor_ms(fallback_rtt_ms) {
            Some(floor) => floor.saturating_mul(4).min(srtt.max(floor)),
            None => srtt,
        }
        .max(1)
    }

    /// Return the effective RTT: SRTT if measured, else fallback.
    fn effective_rtt_ms(&self, fallback_rtt_ms: u64) -> u64 {
        if self.srtt_ms > 0.0 {
            self.srtt_ms as u64
        } else {
            fallback_rtt_ms
        }
    }

    /// Update window limits based on RTT
    ///
    /// Faster links get larger windows for better throughput.
    pub fn update_window_for_rtt(&mut self, rtt_ms: u64) {
        if rtt_ms < CHANNEL_RTT_FAST_MS {
            self.window_min = CHANNEL_WINDOW_MIN_FAST;
            self.window_max = CHANNEL_WINDOW_MAX_FAST;
        } else if rtt_ms < CHANNEL_RTT_MEDIUM_MS {
            self.window_min = CHANNEL_WINDOW_MIN_SLOW;
            self.window_max = CHANNEL_WINDOW_MAX_MEDIUM;
        } else if rtt_ms < CHANNEL_RTT_VERY_SLOW_MS {
            self.window_min = CHANNEL_WINDOW_MIN_SLOW;
            self.window_max = CHANNEL_WINDOW_MAX_SLOW;
        } else {
            self.window_min = CHANNEL_WINDOW_MIN_VERY_SLOW;
            self.window_max = CHANNEL_WINDOW_MAX_VERY_SLOW;
            crate::tracing::debug!(rtt_ms, "channel: VERY_SLOW tier (RTT >= 2s), window_max=3");
        }
        // Clamp current window to new limits
        self.window = self.window.clamp(self.window_min, self.window_max);
    }

    /// Get the next sequence number and increment the counter
    fn next_sequence(&mut self) -> u16 {
        let seq = self.next_tx_sequence;
        self.next_tx_sequence = ((self.next_tx_sequence as u32 + 1) % CHANNEL_SEQ_MODULUS) as u16;
        self.tx_laps += u64::from(self.next_tx_sequence == 0);
        seq
    }

    /// Validate a message type
    fn validate_msgtype(msgtype: u16) -> Result<(), ChannelError> {
        if msgtype >= CHANNEL_MSGTYPE_RESERVED {
            return Err(ChannelError::InvalidMsgType);
        }
        Ok(())
    }

    /// Send a message on the channel
    ///
    /// Returns the packed envelope data to be encrypted and sent over the link.
    ///
    /// # Arguments
    /// * `message` - The message to send
    /// * `link_mdu` - Maximum data unit for the link
    /// * `now_ms` - Current time in milliseconds
    /// * `rtt_ms` - Round-trip time in milliseconds
    ///
    /// # Errors
    /// - `InvalidMsgType` if the message type is reserved (>= 0xf000)
    /// - `TooLarge` if the message exceeds the channel MDU
    /// - `Busy` if the send window is full
    pub fn send<M: Message>(
        &mut self,
        message: &M,
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        Self::validate_msgtype(M::MSGTYPE)?;
        self.send_raw(M::MSGTYPE, &message.pack(), link_mdu, now_ms, rtt_ms)
    }

    /// Send a system message on the channel (bypasses MSGTYPE validation)
    ///
    /// This method is for system messages (MSGTYPE >= 0xf000) like StreamDataMessage.
    /// Unlike `send()`, it does not validate that the message type is in the user range.
    ///
    /// # Arguments
    /// * `message` - The system message to send
    /// * `link_mdu` - Maximum data unit for the link
    /// * `now_ms` - Current time in milliseconds
    /// * `rtt_ms` - Round-trip time in milliseconds
    ///
    /// # Errors
    /// - `TooLarge` if the message exceeds the channel MDU
    /// - `Busy` if the send window is full
    pub fn send_system<M: Message>(
        &mut self,
        message: &M,
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        self.send_raw(M::MSGTYPE, &message.pack(), link_mdu, now_ms, rtt_ms)
    }

    /// Send an already-packed system message whose MSGTYPE is only known at
    /// run time (the direct-link signals, leviculum#70, are five types sharing
    /// one codec). Same contract as [`Self::send_system`].
    pub(crate) fn send_system_raw(
        &mut self,
        msgtype: u16,
        data: &[u8],
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        self.send_raw(msgtype, data, link_mdu, now_ms, rtt_ms)
    }

    /// Low-level send without MSGTYPE validation
    ///
    /// Called by `send()` (which validates MSGTYPE) and `send_system()` (which
    /// skips validation for system messages like StreamDataMessage).
    fn send_raw(
        &mut self,
        msgtype: u16,
        data: &[u8],
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        let mdu = self.mdu(link_mdu);

        if data.len() > mdu {
            return Err(ChannelError::TooLarge);
        }

        // 1. Window check FIRST, no point pacing if there's no slot
        if !self.is_ready_to_send() {
            crate::tracing::debug!(
                tx_ring = self.tx_ring.len(),
                window = self.window,
                window_max = self.window_max,
                "channel: busy — send rejected"
            );
            self.busy_rejections = self.busy_rejections.saturating_add(1);
            return Err(ChannelError::Busy);
        }
        // 2. Pacing check SECOND, only when window has room
        if now_ms < self.next_send_at_ms {
            self.pacing_rejections = self.pacing_rejections.saturating_add(1);
            return Err(ChannelError::PacingDelay {
                ready_at_ms: self.next_send_at_ms,
            });
        }
        self.send_ungated(msgtype, data, now_ms, rtt_ms)
    }

    /// +ciris (leviculum#131): [`Self::send_system_raw`] past a full window
    /// and the pacing, for the word that this end left its direct path. What
    /// fills the window then was sent into that path, and nothing proves it
    /// before the peer has heard the word. It takes no place in the window
    /// from the application either. One message a fallback, and the peer keeps
    /// [`CHANNEL_RX_RING_MAX`] out of order, ten windows' worth.
    pub(crate) fn send_system_raw_now(
        &mut self,
        msgtype: u16,
        data: &[u8],
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        if data.len() > self.mdu(link_mdu) {
            return Err(ChannelError::TooLarge);
        }
        let packed = self.send_ungated(msgtype, data, now_ms, rtt_ms)?;
        if let Some(out) = self.tx_ring.back_mut() {
            out.past_window = true;
        }
        Ok(packed)
    }

    /// The send itself, once [`Self::send_raw`]'s gates are passed.
    fn send_ungated(
        &mut self,
        msgtype: u16,
        data: &[u8],
        now_ms: u64,
        rtt_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        self.last_seen_ms = self.last_seen_ms.max(now_ms);
        let sequence = self.next_sequence();
        // Unreachable while the mdu() cap holds (checked above), but a length
        // that slipped through must surface as TooLarge, never as the
        // Envelope assert panicking a lock-holding thread (#242).
        let envelope =
            Envelope::try_new(msgtype, sequence, data.to_vec()).ok_or(ChannelError::TooLarge)?;
        let packed = envelope.pack();

        let mut outbound = OutboundEnvelope::new(envelope);
        outbound.state = MessageState::Sent;
        outbound.tries = 1;
        outbound.sends = 1;
        outbound.sent_at_ms = now_ms;
        outbound.armed_at_ms = now_ms;
        outbound.first_sent_ms = now_ms;
        outbound.span_from_ms = now_ms;
        outbound.queue_len_at_send = self.tx_ring.len() + 1; // +1 for this entry
        outbound.window_at_send = self.window;

        self.tx_ring.push_back(outbound);
        self.next_send_at_ms = now_ms.saturating_add(self.pacing_interval_ms);

        let queue_len = self.tx_ring.len();
        let timeout_ms = calculate_timeout(1, rtt_ms, queue_len, self.window); // for logging only
        crate::tracing::debug!(
            seq = sequence,
            tx_ring = queue_len,
            window = self.window,
            window_max = self.window_max,
            timeout_ms,
            pacing_ms = self.pacing_interval_ms,
            "channel: sent"
        );

        Ok(packed)
    }

    /// Receive decrypted channel data from link
    ///
    /// Returns a `ReceiveOutcome` indicating what happened:
    /// - `Delivered`: in-order message, caller should prove and emit event
    /// - `Buffered`: out-of-order, stored for later delivery, do NOT prove yet
    /// - `AlreadyDelivered`: duplicate of delivered message, re-prove so sender clears retransmit
    /// - `DuplicateBuffered`: duplicate of buffered message, do NOT prove
    ///
    /// # Arguments
    /// * `data` - Decrypted envelope data from the link
    /// * `proof_hash` - 32-byte packet hash for deferred proof generation
    pub fn receive(
        &mut self,
        data: &[u8],
        proof_hash: [u8; 32],
    ) -> Result<ReceiveOutcome, ChannelError> {
        self.receive_inner(data, proof_hash, true)
    }

    /// [`receive`](Self::receive) for a host that has no room to take a
    /// message now: the next expected envelope is kept in the rx ring like an
    /// out-of-order one (`Buffered`) instead of being handed back, and leaves
    /// through [`drain_received_limit`](Self::drain_received_limit) once the
    /// host has room. Everything else is as `receive`.
    ///
    /// The reference receiver never refuses a channel packet for a busy
    /// application; it proves and keeps it. A refusal here would spend the
    /// sender's retry budget, which is sized for loss on the wire, on the
    /// host's pace, and tear the link down when the host is merely slow (748).
    pub fn receive_held(
        &mut self,
        data: &[u8],
        proof_hash: [u8; 32],
    ) -> Result<ReceiveOutcome, ChannelError> {
        self.receive_inner(data, proof_hash, false)
    }

    fn receive_inner(
        &mut self,
        data: &[u8],
        proof_hash: [u8; 32],
        deliver_in_order: bool,
    ) -> Result<ReceiveOutcome, ChannelError> {
        let envelope = Envelope::unpack(data)?;

        // Check if this is the next expected sequence
        if deliver_in_order && envelope.sequence == self.next_rx_sequence {
            self.next_rx_sequence =
                ((self.next_rx_sequence as u32 + 1) % CHANNEL_SEQ_MODULUS) as u16;

            // Pop placeholder from front of rx_ring if present (we just consumed this slot)
            if !self.rx_ring.is_empty() {
                self.rx_ring.pop_front();
            }

            return Ok(ReceiveOutcome::Delivered(envelope));
        }

        // Calculate the offset from expected sequence (handling wraparound)
        let offset = self.sequence_offset(envelope.sequence);

        // Backward sequence (retransmit of already-delivered message).
        // sequence_offset() wraps around for backward sequences, producing
        // values in the upper half of the sequence space (>= 32768).
        // Return AlreadyDelivered so the caller generates a proof, the original
        // proof was likely lost on the return path.
        if offset >= CHANNEL_SEQ_MODULUS as usize / 2 {
            crate::tracing::debug!(
                seq = envelope.sequence,
                next_rx = self.next_rx_sequence,
                "channel: duplicate/backward sequence, re-proving"
            );
            return Ok(ReceiveOutcome::AlreadyDelivered);
        }

        // If offset is too large, the rx_ring is full
        if offset >= CHANNEL_RX_RING_MAX {
            return Err(ChannelError::RxRingFull);
        }

        // Buffer the out-of-order envelope with proof hash for deferred proving
        while self.rx_ring.len() <= offset {
            self.rx_ring.push_back(None);
        }

        // Check if slot is already occupied (duplicate of buffered message)
        let is_duplicate = self.rx_ring[offset].is_some();
        self.rx_ring[offset] = Some((envelope, proof_hash));

        if is_duplicate {
            Ok(ReceiveOutcome::DuplicateBuffered)
        } else {
            Ok(ReceiveOutcome::Buffered)
        }
    }

    /// Calculate sequence offset accounting for wraparound
    fn sequence_offset(&self, sequence: u16) -> usize {
        let expected = self.next_rx_sequence as u32;
        let received = sequence as u32;

        if received >= expected {
            (received - expected) as usize
        } else {
            // Wraparound case
            (CHANNEL_SEQ_MODULUS - expected + received) as usize
        }
    }

    /// Receive and unpack a typed message from the channel
    ///
    /// This is the symmetric counterpart to `send<M>()`. It receives an envelope
    /// and unpacks it into the specified message type.
    ///
    /// # Arguments
    /// * `data` - Decrypted envelope data from the link
    ///
    /// # Returns
    /// - `Ok(Some(msg))` if a message was received and unpacked in sequence
    /// - `Ok(None)` if the message was buffered (out of order) or invalid type
    /// - `Err(...)` if unpacking failed
    ///
    /// # Example
    ///
    /// ```
    /// use leviculum_core::link::channel::{Channel, Message, ChannelError};
    ///
    /// struct MyMessage { data: Vec<u8> }
    /// impl Message for MyMessage {
    ///     const MSGTYPE: u16 = 0x0001;
    ///     fn pack(&self) -> Vec<u8> { self.data.clone() }
    ///     fn unpack(data: &[u8]) -> Result<Self, ChannelError> {
    ///         Ok(Self { data: data.to_vec() })
    ///     }
    /// }
    ///
    /// // Sender
    /// let mut sender = Channel::new();
    /// let packet_data = sender.send(&MyMessage { data: vec![1, 2, 3] }, 400, 1000, 100).unwrap();
    ///
    /// // Receiver
    /// let mut receiver = Channel::new();
    /// if let Some(msg) = receiver.receive_message::<MyMessage>(&packet_data).unwrap() {
    ///     assert_eq!(msg.data, vec![1, 2, 3]);
    /// }
    /// ```
    pub fn receive_message<M: Message>(&mut self, data: &[u8]) -> Result<Option<M>, ChannelError> {
        // First receive the envelope (test convenience, no real proof hash needed)
        let envelope = match self.receive(data, [0u8; 32])? {
            ReceiveOutcome::Delivered(env) => env,
            _ => return Ok(None), // Buffered, duplicate, or already delivered
        };

        // Check message type
        if envelope.msgtype != M::MSGTYPE {
            // Wrong type - this could be a different message type
            // We've already consumed it from the sequence, so return None
            return Ok(None);
        }

        // Unpack the message
        let msg = M::unpack(&envelope.data)?;
        Ok(Some(msg))
    }

    /// Drain received messages that are ready (in sequence order)
    ///
    /// Call this after `receive()` to get any buffered messages that
    /// are now in sequence. Returns `(Envelope, proof_hash)` tuples so
    /// the caller can build deferred proofs for each delivered message.
    pub fn drain_received(&mut self) -> Vec<(Envelope, [u8; 32])> {
        self.drain_received_limit(usize::MAX)
    }

    /// Drain at most `limit` ready messages, leaving the rest buffered.
    ///
    /// Codeberg #280: a drained message is proofed to the sender, so a caller
    /// that can only hand `limit` messages to the application must not drain
    /// more than that. What stays in the ring keeps its stored proof hash and
    /// is drained (and proofed) on a later call.
    pub fn drain_received_limit(&mut self, limit: usize) -> Vec<(Envelope, [u8; 32])> {
        let mut ready = Vec::new();

        while ready.len() < limit {
            let Some(front) = self.rx_ring.front() else {
                break;
            };
            match front {
                Some((envelope, _hash)) if envelope.sequence == self.next_rx_sequence => {
                    if let Some(Some((env, hash))) = self.rx_ring.pop_front() {
                        self.next_rx_sequence =
                            ((self.next_rx_sequence as u32 + 1) % CHANNEL_SEQ_MODULUS) as u16;
                        ready.push((env, hash));
                    }
                }
                None => {
                    // Placeholder for a message we haven't received yet - stop draining
                    break;
                }
                Some(_) => {
                    // Message with wrong sequence (shouldn't happen with proper buffering)
                    break;
                }
            }
        }

        ready
    }

    /// Mark an envelope as delivered (ACK received)
    ///
    /// This removes the envelope from the TX ring, updates SRTT using
    /// Karn's algorithm (non-retransmitted messages only), and adjusts
    /// the window.
    ///
    /// # Arguments
    /// * `sequence` - Sequence number of the delivered envelope
    /// * `now_ms` - Current time in milliseconds (for SRTT measurement)
    /// * `rtt_ms` - Handshake RTT in milliseconds (fallback for window adjustment)
    ///
    /// # Returns
    /// `true` if the ACK was for a known pending envelope, `false` otherwise
    /// (e.g., duplicate ACK or ACK for unknown sequence).
    pub fn mark_delivered(&mut self, sequence: u16, now_ms: u64, rtt_ms: u64) -> bool {
        if let Some(pos) = self
            .tx_ring
            .iter()
            .position(|e| e.envelope.sequence == sequence)
        {
            // Karn's algorithm: update SRTT only from non-retransmitted messages
            let sent_at = self.tx_ring[pos].sent_at_ms;
            let tries = self.tx_ring[pos].tries;
            self.last_seen_ms = self.last_seen_ms.max(now_ms);
            let mut floor_fell = false;
            if tries == 1 {
                let sample_rtt = now_ms.saturating_sub(sent_at);
                if sample_rtt > 0 {
                    self.update_srtt(sample_rtt);
                    // Telemetry (leviculum#35): track the floor of Karn-valid
                    // samples — the conservative propagation-delay estimate a
                    // delivery-rate consumer wants alongside the smoothed RTT.
                    floor_fell = self.note_rtt_floor(sent_at, now_ms);
                }
            }

            // Telemetry (leviculum#35): every envelope a delivery proof
            // removes from the ring is confirmed-delivered payload — the
            // delivery-rate numerator.
            self.delivered_bytes = self
                .delivered_bytes
                .saturating_add(self.tx_ring[pos].envelope.packed_size() as u64);
            self.tx_ring.remove(pos);
            // Window tiers use handshake RTT (conservative), not SRTT.
            // SRTT from proof round-trips can be much lower than the true
            // end-to-end RTT, causing spurious promotion to FAST tier.
            self.adjust_window(true, rtt_ms);
            // Overwrite pacing with the pacing RTT (adjust_window used
            // handshake RTT): the path's floor, not its queue (+ciris).
            let pacing_rtt = self.pacing_rtt_ms(rtt_ms);
            self.recalculate_pacing(pacing_rtt);
            self.pull_in_next_send(floor_fell, now_ms);
            crate::tracing::debug!(
                seq = sequence,
                tx_ring = self.tx_ring.len(),
                window = self.window,
                srtt = self.srtt_ms,
                "channel: delivered"
            );
            true
        } else {
            crate::tracing::debug!(
                seq = sequence,
                tx_ring = self.tx_ring.len(),
                "channel: delivered — seq not found (duplicate ACK?)"
            );
            false
        }
    }

    /// +ciris (leviculum#113): a delivery proof that names the ATTEMPT it
    /// answers. Every retransmit is re-encrypted, so each attempt has its own
    /// packet hash and its own receipt, and the receipt says which attempt
    /// (`attempt`, 1 = the first send) went out when (`attempt_sent_ms`).
    /// That is what TCP's timestamp option gives a sender (RFC 7323 §4; the
    /// Eifel detection of RFC 3522 rests on it): Karn's ambiguity (RFC 6298
    /// §5), which [`mark_delivered`](Self::mark_delivered) honours by taking
    /// no sample from a retransmitted message, does not arise. So:
    ///
    /// - every proof is an RTT sample, `now_ms - attempt_sent_ms`, fed to the
    ///   RFC 6298 estimator. On a queueing uplink the sample is the queue
    ///   delay, and the retransmission timeout (`max(srtt × 2.5, 100 ms) ×
    ///   1.5^(tries-1)`, Python's `Channel.py:551` without its tx-ring
    ///   factor) grows to cover it instead of spending the message's five
    ///   tries in about 1.3 s on a short path. Once the queue drains, proofs
    ///   of first sends come back fast and the same estimator brings it down
    ///   again: each sample takes 1/8 of the excess off SRTT.
    /// - the estimate is bounded ([`Self::srtt_cap_ms`]): SRTT never exceeds
    ///   the value whose ordinary retry span (all `max_tries` waits, the
    ///   queue term included) equals the link's stale bound. A channel whose
    ///   peer then falls silent gives the link up no later than the link's
    ///   own stale check would, however long the queue it learned was.
    /// - a proof for an attempt EARLIER than the latest shows the later
    ///   retransmissions were spurious (the attempt was queued, not lost: the
    ///   detection of RFC 3522 and, by other means, RFC 5682 F-RTO). The
    ///   message is confirmed, and the window decrements the spurious
    ///   retransmissions cost are given back (RFC 3522's response restores
    ///   the congestion state likewise). The messages queued BEHIND that
    ///   attempt keep their tries: the proof is itself authenticated inbound
    ///   (`record_authenticated_inbound` runs before the confirm), so the
    ///   hold of [`poll_with_inbound`](Self::poll_with_inbound) already keeps
    ///   every message first sent before it from being torn down for its
    ///   tries until the stale bound at least; a per-message credit for the
    ///   same evidence would change nothing.
    /// - a link with no authenticated inbound gets no samples, so its timeout
    ///   is what it was and it is torn down exactly as before.
    ///
    /// Python Reticulum (`Channel.py:551`) instead scales every timeout by
    /// the tx ring's length and never updates its RTT after the handshake
    /// (`Link.py:540`); that grows the timeout with the number of messages
    /// outstanding, not with the delay they meet.
    ///
    /// Returns `true` if the sequence was outstanding.
    pub fn mark_delivered_attempt(
        &mut self,
        sequence: u16,
        attempt: u8,
        attempt_sent_ms: u64,
        now_ms: u64,
        rtt_ms: u64,
    ) -> bool {
        let Some(pos) = self
            .tx_ring
            .iter()
            .position(|e| e.envelope.sequence == sequence)
        else {
            crate::tracing::debug!(
                seq = sequence,
                attempt,
                "channel: delivered — seq not found (duplicate ACK?)"
            );
            return false;
        };
        let tries = self.tx_ring[pos].tries;
        self.last_seen_ms = self.last_seen_ms.max(now_ms);
        let mut floor_fell = false;
        self.note_proved_transmission(sequence, attempt_sent_ms, now_ms);
        let sample_rtt = now_ms.saturating_sub(attempt_sent_ms);
        if sample_rtt > 0 {
            // Today's estimator: first-try samples only (Karn), as before.
            if attempt == 1 && tries == 1 {
                self.update_srtt(sample_rtt);
            }
            // The learned one: every attempt-tagged sample, capped.
            let prior = if self.learned_srtt_ms > 0.0 {
                self.learned_srtt_ms
            } else if self.srtt_ms > 0.0 {
                self.srtt_ms
            } else {
                sample_rtt as f64
            };
            let mut learned = 0.875 * prior + 0.125 * sample_rtt as f64;
            if let Some(cap) = self.srtt_cap_ms(rtt_ms) {
                learned = learned.min(cap);
            }
            self.learned_srtt_ms = learned;
            self.last_learned_sample_ms = now_ms;
            floor_fell = self.note_rtt_floor(attempt_sent_ms, now_ms);
        }
        let spurious = if attempt >= 1 {
            tries.saturating_sub(attempt)
        } else {
            0
        };
        self.delivered_bytes = self
            .delivered_bytes
            .saturating_add(self.tx_ring[pos].envelope.packed_size() as u64);
        let window_at_send = self.tx_ring[pos].window_at_send;
        let applied = self.tx_ring[pos].applied_decrements;
        self.tx_ring.remove(pos);
        if spurious > 0 {
            // Transition (review 6 finding 2, re-review 7 N1; the Eifel
            // response, RFC 3522 section 3): a proof of attempt k shows the
            // retransmissions after it (attempts k+1..=tries) spurious. Give
            // back the window decrements THOSE timeouts of THIS message
            // actually applied (none for a timeout at the floor), and never
            // more than the window was at this message's first send. Both
            // clamps: crediting one step per spurious try opened the window
            // past where it was before the loss (16 -> 48 in about 7 proofs);
            // restoring the whole window at send undid every OTHER message's
            // decrements too (16 -> 48 in one proof, while the queue still
            // held the retransmits). A window already at or above the cap is
            // kept as it is.
            let first = usize::from(attempt.max(1)) - 1;
            let last = usize::from(tries).saturating_sub(2);
            let give: usize = if first <= last {
                applied[first.min(7)..=last.min(7)]
                    .iter()
                    .map(|d| usize::from(*d))
                    .sum()
            } else {
                0
            };
            self.update_window_for_rtt(rtt_ms);
            let cap = window_at_send.min(self.window_max);
            if self.window < cap {
                self.window = (self.window + give).min(cap);
            }
            self.recalculate_pacing(rtt_ms);
        } else {
            self.adjust_window(true, rtt_ms);
        }
        let pacing_rtt = self.pacing_rtt_ms(rtt_ms);
        self.recalculate_pacing(pacing_rtt);
        self.pull_in_next_send(floor_fell, now_ms);
        crate::tracing::debug!(
            seq = sequence,
            attempt,
            tries,
            sample_rtt,
            spurious,
            tx_ring = self.tx_ring.len(),
            window = self.window,
            srtt = self.srtt_ms,
            "channel: delivered (attempt-tagged)"
        );
        true
    }

    /// +ciris (leviculum#113, RACK while held): a proof answered the
    /// transmission sent at `xmit_ms` (an attempt that confirmed its
    /// message, or a spent one: `NodeCore`'s proof handler reports both).
    /// RACK keeps the latest such transmission and its RTT (RFC 8985 6.2).
    pub(crate) fn note_proved_transmission(&mut self, sequence: u16, xmit_ms: u64, now_ms: u64) {
        let rtt = now_ms.saturating_sub(xmit_ms);
        if !self.on_this_path(xmit_ms) {
            // The path it left still delivers, this late (leviculum#119).
            self.old_path_rtt_ms = self.old_path_rtt_ms.max(rtt);
            return;
        }
        if self
            .path_rtt_max
            .is_none_or(|(max, at)| rtt >= max || now_ms >= at.saturating_add(self.hold_bound_ms))
        {
            self.path_rtt_max = Some((rtt, now_ms));
        }
        let newer = self.rack.is_none_or(|(latest, _, latest_seq)| {
            xmit_ms > latest || (xmit_ms == latest && seq_after(sequence, latest_seq))
        });
        if newer {
            self.rack = Some((xmit_ms, rtt, sequence));
        }
    }

    /// +ciris (RACK while held): the peer is shown alive by evidence within
    /// the stale bound: as last handed to poll_with_inbound, or the proof
    /// RACK rests on, which may have come since that poll (leviculum#119).
    /// Both the resend and the wake for it ask this.
    fn evidence_fresh(&self, now_ms: u64) -> bool {
        now_ms < self.fresh_until_ms()
    }

    /// When the latest evidence is one stale bound old.
    fn fresh_until_ms(&self) -> u64 {
        let proved = self.rack.map(|(sent, rtt, _)| sent.saturating_add(rtt));
        match self.last_evidence_ms.max(proved) {
            Some(at) if self.hold_bound_ms > 0 => at.saturating_add(self.hold_bound_ms),
            _ => 0,
        }
    }

    /// +ciris (RACK while held): when the oldest message out is OVERDUE: its
    /// proof is later than the path explains, 2 x the latest measured RTT
    /// since its FIRST send (its own probes do not move that: on a FIFO path
    /// the original is what arrives). On a path the link just moved to, with
    /// nothing measured yet, 2 x the handshake RTT (review 9 D7: a direct
    /// path's 5 ms on the relay it fell back to switched head-of-line off);
    /// with no RTT measured ever, at once.
    fn overdue_at_ms(&self, handshake_rtt_ms: u64) -> u64 {
        let Some(oldest) = self.tx_ring.iter().find(|e| e.state == MessageState::Sent) else {
            return 0;
        };
        let rtt = match self.rack {
            Some((_, rtt, _)) => rtt,
            None if self.path_since_ms.is_some() => handshake_rtt_ms,
            None => return 0,
        };
        oldest.first_sent_ms.saturating_add(rtt.saturating_mul(2))
    }

    /// +ciris (RACK while held): the first message sent since the peer was
    /// last heard from, where it is not the oldest one out, and from when on
    /// it is resent at its timers like that one: once the oldest is overdue,
    /// or the evidence is no longer fresh.
    fn first_unheard(&self, handshake_rtt_ms: u64) -> Option<(usize, u64)> {
        let heard = self.last_evidence_ms?;
        let out = self.tx_ring.iter().enumerate();
        let mut out = out.filter(|(_, e)| e.state == MessageState::Sent);
        let (_, oldest) = out.next()?;
        let (first, unheard) = out.find(|(_, e)| e.first_sent_ms >= heard)?;
        if oldest.first_sent_ms >= heard {
            return None;
        }
        let from = self.overdue_at_ms(handshake_rtt_ms);
        match unheard.marker_unsent {
            true => Some((first, 0)),
            false => Some((first, from.min(self.fresh_until_ms()))),
        }
    }

    /// +ciris (RACK while held): the reorder window, a quarter of the
    /// learned RTT, at least 20 ms (RFC 8985 6.2: min_rtt / 4).
    fn reorder_window_ms(&self, rtt_ms: u64) -> u64 {
        (self.effective_learned_rtt_ms(rtt_ms) / 4).max(20)
    }

    /// +ciris (RACK while held): `outbound` is LOST: a transmission sent
    /// after its last one was proved, and the RTT that proof measured plus
    /// the reorder window has passed since its last one (RFC 8985 6.2).
    fn rack_lost(&self, outbound: &OutboundEnvelope, now_ms: u64, reo_ms: u64) -> bool {
        self.rack.is_some_and(|(latest, rtt, latest_seq)| {
            sent_before(outbound, latest, latest_seq)
                && now_ms
                    >= outbound
                        .sent_at_ms
                        .saturating_add(self.rack_rtt_for(outbound.sent_at_ms, rtt))
                        .saturating_add(reo_ms)
        })
    }

    /// +ciris (leviculum#113): the most an RTT sample may raise SRTT to, once
    /// the link's stale bound is known (`None` before): the SRTT whose
    /// ordinary retry span, every one of `max_tries` waits at the largest
    /// queue term (`queue_len ≤ window`, so `base + queue ≤ (2.5 + 1) ×
    /// SRTT`), equals the stale bound. On a short path's 10 s bound that is
    /// 216.7 ms (a 540 ms base timeout, a 7.1 s span without the queue
    /// term, 10 s with it at its largest). Never below the
    /// handshake RTT `rtt_ms`, so it can only hold a learned queue back,
    /// never shorten a timeout below what the path itself measured.
    pub fn srtt_cap_ms(&self, rtt_ms: u64) -> Option<f64> {
        if self.hold_bound_ms == 0 {
            return None;
        }
        let span: f64 = (0..u32::from(self.max_tries))
            .map(|k| pow_f64(CHANNEL_BACKOFF_BASE, k))
            .sum();
        let per_srtt = (CHANNEL_RTT_TIMEOUT_MULTIPLIER + 1.0) * span;
        Some((self.hold_bound_ms as f64 / per_srtt).max(rtt_ms as f64))
    }

    /// +ciris (leviculum#113, review 6 finding 3): the longest wait ordinary
    /// try `tries` may take, once the stale bound is known: its share of the
    /// bound, `bound × 1.5^(tries-1) / Σ_{j<max_tries} 1.5^j`, so the
    /// `max_tries` ordinary waits add up to at most the bound WHATEVER their
    /// terms. srtt_cap_ms alone did not guarantee it: the queue term divides
    /// `queue_len_at_send` (up to the tier's window_max) by the CURRENT
    /// window, which retransmissions shrink to window_min, so a wait reached
    /// (2.5 + max/min) × SRTT: 5.5 on the fast tier (a 15.7 s span against a
    /// 10 s bound), 8.5 on the medium tier (about 199 s against 82 s).
    ///
    /// It does not bind today's cold ladder on any ordinary link: that span
    /// is at most (2.5 + max/min) × 13.19 × RTT (72.5 × RTT on the fast
    /// tier, 112 × on the medium), and the stale bound is 2 × the keepalive
    /// (411 × RTT, at least 10 s, at most 720 s), so it binds only past an
    /// RTT of about 6.4 s (720 s / 112), where the link's own stale check
    /// already ends it at the bound.
    fn wait_share_ms(&self, tries: u8) -> Option<u64> {
        if self.hold_bound_ms == 0 {
            return None;
        }
        let span: f64 = (0..u32::from(self.max_tries))
            .map(|k| pow_f64(CHANNEL_BACKOFF_BASE, k))
            .sum();
        let k = u32::from(tries.clamp(1, self.max_tries)) - 1;
        Some((self.hold_bound_ms as f64 * pow_f64(CHANNEL_BACKOFF_BASE, k) / span) as u64)
    }

    /// When `outbound` times out and [`poll`](Self::poll) retransmits it, or
    /// `None` if it is not awaiting a proof.
    ///
    /// +ciris (leviculum#113, review 6 finding 4), the ladder per message:
    /// - observable: evidence the peer is alive (own link, the same proven
    ///   peer on another link, or the host) NEWER than this message's first
    ///   send. Action: the LEARNED ladder: the learned RTT, each ordinary
    ///   wait capped at its share of the stale bound (finding 3), and never
    ///   shorter than the cold ladder's wait (learning only lengthens).
    /// - observable: no such evidence. Action: the COLD ladder, exactly
    ///   today's: the first-try (Karn) RTT, no share cap. A peer that died,
    ///   whatever delay its link learned before, is given up at today's
    ///   time; a party that delays proofs to pin the learned RTT gains
    ///   nothing once the peer is silent.
    ///
    /// Never: the learned RTT without evidence; a learned ordinary span past
    /// the stale bound.
    ///
    /// Evidence is state-advancing packets only (finding 1), which needs the
    /// per-attempt receipts: on a queueing path the late proof of an EARLIER
    /// attempt is the evidence a link has; with that attempt's receipt
    /// replaced it matches nothing, every message runs the cold ladder, and
    /// the link dies. Never ship one without the other.
    fn retransmit_due_ms(
        &self,
        outbound: &OutboundEnvelope,
        eff_cold: u64,
        eff_learned: u64,
    ) -> Option<u64> {
        if outbound.state != MessageState::Sent {
            return None;
        }
        let learned = self
            .last_evidence_ms
            .is_some_and(|t| t > outbound.first_sent_ms);
        // Use queue_len from when message was sent, not current tx_ring size.
        // Prevents death spiral: growing queue → inflated timeout → no retransmit → queue stays.
        // The wait for ordinary try `tries`: the cold ladder's, or with
        // evidence the learned one capped at its share of the bound, never
        // below the cold one (learning only ever lengthens a wait).
        let wait = |tries: u8| {
            let cold = calculate_timeout(tries, eff_cold, outbound.queue_len_at_send, self.window);
            if !learned {
                return cold;
            }
            let long =
                calculate_timeout(tries, eff_learned, outbound.queue_len_at_send, self.window);
            let long = match self.wait_share_ms(tries) {
                Some(share) => long.min(share),
                None => long,
            };
            cold.max(long)
        };
        // +ciris (leviculum#113): a message held past max_tries keeps
        // backing off, but never waits longer than CHANNEL_HELD_RETRY_MAX_MS
        // (or the last ordinary try's wait, if that was longer).
        let tries = outbound.tries_here();
        let timeout = if tries > self.max_tries {
            let held = calculate_timeout(
                tries,
                if learned { eff_learned } else { eff_cold },
                outbound.queue_len_at_send,
                self.window,
            );
            held.min(crate::constants::CHANNEL_HELD_RETRY_MAX_MS.max(wait(self.max_tries)))
        } else {
            wait(tries)
        };
        Some(outbound.armed_at_ms.saturating_add(timeout))
    }

    /// The earliest time [`poll`](Self::poll) has an envelope to time out, so
    /// the timer can wake for it instead of at the next whole second (749).
    pub fn next_retransmit_due_ms(&self, rtt_ms: u64) -> Option<u64> {
        let eff_rtt = self.effective_rtt_ms(rtt_ms);
        let eff_learned = self.effective_learned_rtt_ms(rtt_ms);
        let unheard = self.first_unheard(rtt_ms);
        let timers = self.tx_ring.iter().enumerate().filter_map(|(i, outbound)| {
            let due = self.retransmit_due_ms(outbound, eff_rtt, eff_learned)?;
            let from = unheard.filter(|(first, _)| *first == i);
            Some(due.max(from.map_or(0, |(_, at)| at)))
        });
        // +ciris (RACK while held): wake when a message behind a proved
        // later transmission becomes lost, unless the evidence is stale by
        // then: the poll would resend nothing, and be asked for again at once
        // (leviculum#119).
        let reo = self.reorder_window_ms(rtt_ms);
        let losses = self.tx_ring.iter().filter_map(move |outbound| {
            let (latest, rtt, latest_seq) = self.rack?;
            (outbound.state == MessageState::Sent && sent_before(outbound, latest, latest_seq))
                .then(|| {
                    outbound
                        .sent_at_ms
                        .saturating_add(self.rack_rtt_for(outbound.sent_at_ms, rtt))
                        .saturating_add(reo)
                })
                .filter(|due| self.evidence_fresh(self.last_seen_ms.max(*due)))
        });
        timers.chain(losses).min()
    }

    /// Poll for timeouts and get actions to take
    ///
    /// Call this periodically to check for timed-out envelopes.
    ///
    /// # Arguments
    /// * `now_ms` - Current time in milliseconds
    /// * `rtt_ms` - Round-trip time in milliseconds
    pub fn poll(&mut self, now_ms: u64, rtt_ms: u64) -> Vec<ChannelAction> {
        self.poll_with_inbound(now_ms, rtt_ms, None, 0)
    }

    /// +ciris (leviculum#113): [`poll`](Self::poll), told when an
    /// AUTHENTICATED packet last arrived on the link
    /// (`authenticated_inbound_ms`) and the link's stale bound
    /// (`hold_bound_ms`). A message out of tries is not the end of the link
    /// while the link is visibly alive: when an authenticated packet arrived
    /// after the message was first sent, and the stale bound since then has
    /// not passed, the channel keeps retransmitting it (each wait capped at
    /// [`crate::constants::CHANNEL_HELD_RETRY_MAX_MS`]) instead of tearing
    /// the link down. Its acks are late, not lost: they queue behind the
    /// peer's (or this node's) own traffic in a capped uplink. A silent link
    /// (`None`, or nothing since the first send) is torn down exactly when it
    /// always was; a held one at the stale bound, or behind a deeper queue
    /// once that no longer explains the wait (below).
    ///
    /// What counts, and what it covers: evidence a replay cannot produce
    /// within one sequence lap (review 6 finding 1: link tokens carry no
    /// replay protection and channel packets are exempt from the packet-hash
    /// dedup, so a captured frame decrypts again). A channel frame counts
    /// only when the channel takes it as a NEW sequence (delivered or
    /// buffered; a duplicate, an already-delivered or a refused one counts
    /// for nothing); a datagram only when its replay window takes it as
    /// fresh; a proof only for an outstanding (or spent) receipt it
    /// verifies, which it consumes. Plus, from the node: the same for any
    /// other link whose far end proved the same identity key, and the
    /// host's `NodeCore::note_peer_evidence`. A link whose peer sends
    /// nothing that counts while this node's message is out is NOT held: it
    /// is torn down at its 5th timeout, as before.
    ///
    /// RACK while held (RFC 8985; leviculum#113, the queued link's uplink):
    /// with the peer shown alive by evidence within the stale bound, a
    /// timer that runs out is not a loss signal on a queued path: every
    /// message behind a 3 to 15 s queue would be resent, and each resend
    /// would join the same queue. Transitions:
    /// - observable: a transmission sent after this message's last one was
    ///   proved (confirming or spent), and that proof's RTT plus the reorder
    ///   window (a quarter of the learned RTT, at least 20 ms) has passed
    ///   since its last one. Action: LOST, resent at once (not waiting for
    ///   its timer). Once resent it is not lost again until something sent
    ///   after the resend is proved.
    /// - observable: its timer, nothing sent after it proved. Action: the
    ///   OLDEST message out is resent at every one of its own timers
    ///   (backed off, each held wait capped at CHANNEL_HELD_RETRY_MAX_MS:
    ///   RFC 8985's RTO backstop, so a lost tail message is retried as
    ///   often as before, re-review 8 R1); any other is QUEUED behind it:
    ///   not resent, no window taken and no try spent, though its next wait
    ///   is longer as after one. An expired frame's MSG_EXPIRED marker always
    ///   goes out at its next timer. Ties in send time break by sequence
    ///   order.
    /// - head-of-line: observable, an older message out that is not
    ///   OVERDUE (its proof is not yet later than 2 x the latest measured
    ///   RTT since its first send). Action: this message's own timer does not
    ///   end the link: on a FIFO path it cannot be proved before the older
    ///   one is, so its timer says nothing about the peer. The oldest keeps
    ///   today's rule (out of tries and not alive: torn down). From when it
    ///   is overdue the first message sent since the peer was last heard
    ///   from is resent too, at once if its own first wait is over, and has
    ///   the tries and waits of a new message: it tells a peer that is gone
    ///   from messages that were lost. (Its timeouts behind the oldest were
    ///   tries before, and lost messages that were not sent again ended a
    ///   live link: loss_tests.rs, docs/channel/PathMoveLoss.cfg.) Must never:
    ///   delay the detection of a peer silent on every link past the cold
    ///   ladder of the first message sent after it fell silent; or, where the
    ///   oldest is overdue only after that one's first wait, past that point
    ///   plus the rest of the ladder (1.2 s on the fast tier; 15 s at an RTT
    ///   of 500 ms, 61 s at 2 s, more with a full queue term). A peer that
    ///   dies mid-queue is so found once the queue it left behind should have
    ///   drained, not at the stale bound. From its own stale bound on each
    ///   timeout of a message is a try, sent or not.
    /// - past the stale bound (docs/channel/HeadOfLineQueue.cfg): observable,
    ///   the oldest message out is not overdue, or this one was first sent
    ///   over a path the link has left and twice that path's RTT has not
    ///   passed. Action: a held message is held on. An uplink that takes in
    ///   more than it drains is soon deeper than a short path's 10 s, and all
    ///   that is in it still arrives. Only an RTT measured above half the
    ///   bound makes a difference here, never the clock alone. Must never:
    ///   hold a link once its last evidence is one stale bound old (judged
    ///   at the message's next timer, as above).
    /// - no fresh evidence: exactly today's cold ladder, a resend at every
    ///   timeout; a silent link dies as fast as ever.
    /// - after a path move (leviculum#119; docs/channel/PathMove.tla):
    ///   observable, its last transmission went over a path the link has
    ///   left. Action: out of tries, it is given one on the path the link is
    ///   on before it can end the link. A relay that died under a message
    ///   otherwise took the link with it after the direct path was up. From
    ///   its second try there it has the tries of a new message
    ///   (leviculum#122), up to two stale bounds after its first send. A new
    ///   path that is dead too is so found one ladder after the move.
    ///
    /// A peer (upstream Python included) sees nothing new on the wire, only
    /// fewer resends.
    ///
    /// Known limits, each bounded by the end of the hold:
    /// - queue onset (review 9 D4; HeadOfLineDeep.cfg): the RTT the overdue
    ///   point uses was measured before the queue, so while a queue more than
    ///   doubles between two proofs (10 ms to seconds at its onset) the oldest
    ///   is overdue at once and head-of-line protects nothing: a message sent
    ///   after the last evidence can end a live link at its cold ladder.
    ///   Evidence from elsewhere (the same peer's other link, the host's
    ///   `note_peer_evidence`) is what covers it. Without, a link lives
    ///   through the onset of a queue that grows 1.3 s a second if it sends
    ///   every 750 ms (uplink_queue_tests.rs). A link that comes back to a path
    ///   with a queue is at an onset again for all it sent since it left.
    /// - a lost message behind the oldest (review 9 D6) that nothing later
    ///   proves lost, unless it is the first sent since the peer was last
    ///   heard from, waits for the oldest's proof plus the rest of the wait
    ///   it had re-armed as queued (2 s on the fast tier, its 5th wait
    ///   elsewhere: 6 to 79 s at an RTT of 500 ms, 25 to 276 s at 2 s), then
    ///   is resent at its own timers as the oldest.
    /// - the sequence lap (N2), from a peer whose frames do not say which lap
    ///   they are from (Python, leviculum before leviculum#118; see lap.rs):
    ///   the 16-bit channel sequence wraps after 65,536 messages, and a frame
    ///   is "backward" only when it is 32,768 or more behind, so on a link
    ///   older than one lap a frame recorded a lap earlier is taken as NEW
    ///   and counts. The worst it does here is a dead peer detected at the
    ///   end of the hold instead of the cold ladder's time. (Whoever recorded it
    ///   can already freeze the stale check itself, by replaying anything
    ///   addressed to the link: `record_inbound` runs before decrypt, as
    ///   upstream does.)
    /// - not evidence, by design (N3): requests, responses, resource
    ///   advertisements, parts and their controls, LINKIDENTIFY and
    ///   keepalives (sent unencrypted). A link whose peer is busy with only
    ///   those while this node's message is out runs the cold ladder: the
    ///   upstream timing.
    /// - withheld, not replayed (N4): authentic packets an on-path party held
    ///   back while the peer lived (proofs whose receipt still lives,
    ///   out-of-order frames, datagrams within the window) still advance
    ///   state when it releases them, so they count when they arrive. A
    ///   message first sent after the peer died can be held by them, at most
    ///   to the end of its hold.
    pub fn poll_with_inbound(
        &mut self,
        now_ms: u64,
        rtt_ms: u64,
        authenticated_inbound_ms: Option<u64>,
        hold_bound_ms: u64,
    ) -> Vec<ChannelAction> {
        self.last_seen_ms = self.last_seen_ms.max(now_ms);
        if hold_bound_ms > 0 {
            self.hold_bound_ms = hold_bound_ms;
        }
        // Re-review 8 R2: evidence only grows. A poll on a tick where the
        // node built no per-peer map hands only this link's own evidence;
        // never let it overwrite the newer evidence an earlier poll had.
        let authenticated_inbound_ms = match (self.last_evidence_ms, authenticated_inbound_ms) {
            (Some(a), Some(b)) => Some(a.max(b)),
            (a, b) => a.or(b),
        };
        self.last_evidence_ms = authenticated_inbound_ms;
        // +ciris (leviculum#113, review 6 finding 4): the learned estimate
        // decays to nothing one stale bound after its last sample: a link
        // that has proved nothing for that long has nothing current to say
        // about its queue.
        if self.learned_srtt_ms > 0.0
            && self.hold_bound_ms > 0
            && now_ms
                >= self
                    .last_learned_sample_ms
                    .saturating_add(self.hold_bound_ms)
        {
            self.learned_srtt_ms = 0.0;
        }
        let mut actions = self.expire_due(now_ms);
        // Whose timeout each window decrement is (None: the teardown's).
        let mut decrement_for: Vec<Option<(usize, u8)>> = Vec::new();
        let mut pacing_doublings = 0usize;
        let eff_rtt = self.effective_rtt_ms(rtt_ms);
        let eff_learned = self.effective_learned_rtt_ms(rtt_ms);

        // +ciris (leviculum#113, RACK while held): with the peer shown alive,
        // a message is resent only on loss evidence, not because a timer
        // ran out behind a queue (see the method doc).
        let fresh = self.evidence_fresh(now_ms);
        let reo = self.reorder_window_ms(rtt_ms);
        let oldest = self
            .tx_ring
            .iter()
            .position(|e| e.state == MessageState::Sent);
        let oldest_overdue = now_ms >= self.overdue_at_ms(rtt_ms);
        let unheard = self.first_unheard(rtt_ms);

        // First pass: collect indices that need processing and their current
        // tries, and whether only RACK (not the timer) flagged them.
        let mut timed_out: Vec<(usize, u8, bool)> = Vec::new();
        for (i, outbound) in self.tx_ring.iter().enumerate() {
            let from = unheard.filter(|(first, _)| *first == i);
            let timer = self
                .retransmit_due_ms(outbound, eff_rtt, eff_learned)
                .is_some_and(|due| now_ms >= due.max(from.map_or(0, |(_, at)| at)));
            if timer {
                timed_out.push((i, outbound.tries, false));
            } else if fresh
                && outbound.state == MessageState::Sent
                && self.rack_lost(outbound, now_ms, reo)
            {
                timed_out.push((i, outbound.tries, true));
            }
        }

        // Second pass: process timed out envelopes
        for (i, tries, rack_only) in timed_out {
            // Timeout occurred
            let first = self.tx_ring[i].first_sent_ms;
            // +ciris (leviculum#122): fresh tries on a new path, while the
            // retry span lasts.
            let in_span = now_ms < self.tx_ring[i].span_from_ms.saturating_add(hold_bound_ms);
            // +ciris (leviculum#113): and what was not sent was not tried.
            let tried = match in_span {
                true => self.tx_ring[i].sends,
                false => tries,
            };
            // First sent over a path the link has left, and not overdue there.
            let overdue_there = first.saturating_add(self.old_path_rtt_ms.saturating_mul(2));
            let there = !self.on_this_path(first) && now_ms < overdue_there;
            let alive = authenticated_inbound_ms.is_some_and(|t| t > first)
                && (in_span || (fresh && (!oldest_overdue || there)));
            // +ciris (RACK while held): head-of-line liveness, see the
            // method doc. Behind an oldest message that is not overdue, a
            // message's own timer says nothing about the peer.
            let behind_oldest = fresh && oldest != Some(i) && !oldest_overdue;
            // +ciris (leviculum#119): last sent over a path the link has
            // left, it says nothing about the one the link is on.
            let untried = !self.on_this_path(self.tx_ring[i].sent_at_ms) && in_span;
            if !rack_only && !behind_oldest && !untried && tried >= self.max_tries && !alive {
                let seq = self.tx_ring[i].envelope.sequence;
                crate::tracing::debug!(
                    seq,
                    tries,
                    max_tries = self.max_tries,
                    "channel: max retries exceeded — tearing down link"
                );
                self.tx_ring[i].state = MessageState::Failed;
                actions.push(ChannelAction::TearDownLink);
                decrement_for.push(None);
                break; // Link is being torn down, no point continuing
            }

            let new_tries = tries.saturating_add(1);
            let tx_ring_len = self.tx_ring.len(); // snapshot before mutation

            if fresh {
                let outbound = &self.tx_ring[i];
                let lost = self.rack_lost(outbound, now_ms, reo);
                // Re-review 8 R1: the OLDEST message out resends at every one
                // of its own (backed-off, held-capped) timers, as the cold
                // ladder does: that is RFC 8985's RTO backstop, and one resend
                // per held wait per link still breaks the queue's feedback.
                // An expired frame's marker always goes out. So does the
                // first message sent since the peer was last heard from,
                // whose timer waited for the oldest to be overdue.
                let due = oldest == Some(i)
                    || outbound.marker_unsent
                    || unheard.is_some_and(|(first, _)| first == i);
                let resend = lost || (!rack_only && due);
                if !resend {
                    // Queued, not lost: a message behind the oldest, nothing
                    // sent after it proved (or the reorder window not passed).
                    // The timeout lengthens its next wait, but nothing is
                    // resent, no window is taken and no try is spent.
                    let outbound = &mut self.tx_ring[i];
                    outbound.tries = new_tries;
                    outbound.armed_at_ms = now_ms;
                    crate::tracing::debug!(
                        seq = outbound.envelope.sequence,
                        tries = new_tries,
                        "channel: queued behind traffic, not resent"
                    );
                    continue;
                }
            }

            // Mutate the outbound envelope
            let outbound = &mut self.tx_ring[i];
            outbound.tries = new_tries;
            outbound.sends = outbound.sends.saturating_add(1);
            outbound.sent_at_ms = now_ms;
            outbound.armed_at_ms = now_ms;
            outbound.marker_unsent = false;

            let seq = outbound.envelope.sequence;
            let data = outbound.envelope.pack();
            self.retransmits = self.retransmits.saturating_add(1);
            self.retransmitted_bytes = self.retransmitted_bytes.saturating_add(data.len() as u64);
            actions.push(ChannelAction::Retransmit {
                sequence: seq,
                data,
                tries: new_tries,
            });

            crate::tracing::debug!(
                seq,
                tries = new_tries,
                tx_ring = tx_ring_len,
                timeout_ms = calculate_timeout(new_tries, rtt_ms, tx_ring_len, self.window),
                pacing_ms = self.pacing_interval_ms,
                "channel: retransmit"
            );

            decrement_for.push(Some((i, new_tries))); // always — matches Python
            if tried >= 2 {
                pacing_doublings += 1; // only 2nd+ retry triggers pacing MD
            }
        }

        // Apply window adjustments after iteration is complete.
        // Window tiers use handshake RTT (conservative), not SRTT.
        // +ciris (re-review 7 N1): each message records the decrement its
        // timeout actually applied (0 at the floor), for the give-back.
        let window_decrements = decrement_for.len();
        for owner in decrement_for {
            let before = self.window;
            self.adjust_window(false, rtt_ms);
            let applied = before.saturating_sub(self.window).min(usize::from(u8::MAX)) as u8;
            if let Some((i, new_tries)) = owner {
                let slot = usize::from(new_tries.saturating_sub(2)).min(7);
                let d = &mut self.tx_ring[i].applied_decrements[slot];
                *d = d.saturating_add(applied);
            }
        }
        // Overwrite pacing with the pacing RTT (adjust_window used handshake
        // RTT): the path's floor, not its queue (+ciris).
        let pacing_rtt = self.pacing_rtt_ms(rtt_ms);
        if window_decrements > 0 {
            self.recalculate_pacing(pacing_rtt);
        }

        // Multiplicative decrease: double pacing per retransmit, capped (+ciris)
        // at pacing_cap_ms: SRTT, but no more than 4 x the path's floor once a
        // queue inflated it; never below the base (window 1: 1.25 floors).
        // adjust_window() already called recalculate_pacing(), so pacing_interval_ms > 0
        // (assuming RTT is known). If still 0 (no RTT yet), skip, no timing data to pace with.
        // Only 2nd+ retransmits trigger MD, first retransmit may be spurious (jitter).
        if pacing_doublings > 0 && self.pacing_interval_ms > 0 {
            let doublings = pacing_doublings.min(10); // safety cap against overflow
            self.pacing_interval_ms = self
                .pacing_interval_ms
                .saturating_mul(1u64 << doublings)
                .min(self.pacing_cap_ms(rtt_ms).max(self.pacing_interval_ms));
            crate::tracing::debug!(
                pacing_ms = self.pacing_interval_ms,
                doublings,
                pacing_rtt,
                "channel: pacing backoff"
            );
        }

        actions
    }

    /// Adjust window based on transmission success/failure
    fn adjust_window(&mut self, success: bool, rtt_ms: u64) {
        // First update limits based on RTT
        self.update_window_for_rtt(rtt_ms);

        if success {
            // Increase window on success
            if self.window < self.window_max {
                self.window += 1;
            }
        } else {
            // Decrease window on failure
            if self.window > self.window_min {
                self.window = self.window.saturating_sub(1);
            }
        }
        self.recalculate_pacing(rtt_ms);
    }

    /// Recalculate pacing interval from current RTT and window.
    /// Sets pacing to rtt_ms / window, clamped to [1, rtt_ms].
    fn recalculate_pacing(&mut self, rtt_ms: u64) {
        if self.window == 0 || rtt_ms == 0 {
            return;
        }
        let base = rtt_ms / self.window as u64;
        self.pacing_interval_ms = base.clamp(1, rtt_ms);
    }

    /// +ciris: after the floor fell, the next send is at most one interval
    /// away (see [`Self::note_rtt_floor`]).
    fn pull_in_next_send(&mut self, floor_fell: bool, now_ms: u64) {
        if floor_fell {
            self.next_send_at_ms = self
                .next_send_at_ms
                .min(now_ms.saturating_add(self.pacing_interval_ms));
        }
    }

    /// Clear all pending outbound envelopes
    pub fn clear_tx(&mut self) {
        self.tx_ring.clear();
    }

    /// Clear all pending inbound envelopes
    pub fn clear_rx(&mut self) {
        self.rx_ring.clear();
    }

    /// Set the next TX sequence number for testing purposes.
    ///
    /// Allows tests to create far-future sequence numbers to trigger
    /// RxRingFull on the receiving side.
    #[cfg(test)]
    pub fn force_next_tx_sequence_for_test(&mut self, seq: u16) {
        self.next_tx_sequence = seq;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::{MDU, STREAM_DATA_HEADER_SIZE};
    use crate::link::channel::buffer::RawChannelReader;
    use alloc::vec;

    /// Test message implementation
    struct TestMessage {
        data: Vec<u8>,
    }

    impl Message for TestMessage {
        const MSGTYPE: u16 = 0x0001;

        fn pack(&self) -> Vec<u8> {
            self.data.clone()
        }

        fn unpack(data: &[u8]) -> Result<Self, ChannelError> {
            Ok(Self {
                data: data.to_vec(),
            })
        }
    }

    #[test]
    fn test_channel_new() {
        let channel = Channel::new();
        assert_eq!(channel.next_tx_sequence, 0);
        assert_eq!(channel.next_rx_sequence(), 0);
        assert_eq!(channel.window(), CHANNEL_WINDOW_INITIAL);
        assert!(channel.is_ready_to_send());
    }

    #[test]
    fn test_sequence_increment() {
        let mut channel = Channel::new();
        assert_eq!(channel.next_sequence(), 0);
        assert_eq!(channel.next_sequence(), 1);
        assert_eq!(channel.next_sequence(), 2);
    }

    #[test]
    fn test_sequence_wraparound() {
        let mut channel = Channel::new();
        channel.next_tx_sequence = 0xFFFF;
        assert_eq!(channel.next_sequence(), 0xFFFF);
        assert_eq!(channel.next_sequence(), 0);
        assert_eq!(channel.next_sequence(), 1);
    }

    #[test]
    fn test_mdu_calculation() {
        let channel = Channel::new();
        let link_mdu = MDU;
        let expected = link_mdu - CHANNEL_ENVELOPE_HEADER_SIZE;
        assert_eq!(channel.mdu(link_mdu), expected);
    }

    #[test]
    fn test_send_basic() {
        let mut channel = Channel::new();
        let msg = TestMessage {
            data: vec![1, 2, 3],
        };
        let result = channel.send(&msg, MDU, 1000, 100);
        assert!(result.is_ok());

        let packed = result.unwrap();
        assert_eq!(packed.len(), CHANNEL_ENVELOPE_HEADER_SIZE + 3);

        // Check envelope contents
        let envelope = Envelope::unpack(&packed).unwrap();
        assert_eq!(envelope.msgtype, TestMessage::MSGTYPE);
        assert_eq!(envelope.sequence, 0);
        assert_eq!(envelope.data, vec![1, 2, 3]);
    }

    /// #331 finding 2. RNS 1.5.x sizes stream chunks from `channel.mdu -
    /// StreamDataMessage.HEADER_LEN` where 1.3.5 used `- OVERHEAD`
    /// (1.3.5 `Buffer.py:229` with `OVERHEAD = 2 + 6` at `:56`). The six bytes
    /// are the channel envelope header, which `channel.mdu` has already
    /// subtracted, so 1.3.5 charged them twice and 1.5.x stopped: a 1.5.x peer
    /// puts six more payload bytes in every chunk, and its envelope lands on
    /// the link MDU exactly rather than six below it.
    ///
    /// Two things have to hold for us to take that, and this test pins both.
    /// Our reader has no length gate at all — `RawChannelReader::receive`
    /// appends whatever arrives — so the binding check is the envelope guard
    /// in `send_raw`, which is the same `len > mdu` comparison the RX side
    /// would face if it ever grew one. Feeding the largest chunk 1.5.x can
    /// build through it proves the boundary is inclusive, not off by one.
    #[test]
    fn a_1_5_x_sized_stream_chunk_fits_the_channel_and_reads_back_whole() {
        let mut sender = Channel::new();
        let link_mdu = MDU;
        let channel_mdu = sender.mdu(link_mdu);

        // 1.5.x sizing: channel MDU less the two-byte stream header only.
        let payload_len = channel_mdu - STREAM_DATA_HEADER_SIZE;
        assert_eq!(
            payload_len,
            max_data_len(channel_mdu),
            "our writer already sizes chunks the way 1.5.x does, so the \
             larger chunk is not new traffic to us — only newly observable"
        );
        let payload: Vec<u8> = (0..payload_len).map(|i| (i % 251) as u8).collect();
        let msg = StreamDataMessage::new(7, payload.clone(), true, false);
        assert_eq!(
            msg.pack().len(),
            channel_mdu,
            "the packed stream message fills the channel MDU exactly"
        );

        let packed = sender
            .send_system(&msg, link_mdu, 1000, 100)
            .expect("the largest 1.5.x chunk must pass the envelope guard");
        assert_eq!(
            packed.len(),
            link_mdu,
            "and its envelope lands on the link MDU exactly, not above it"
        );

        let mut receiver = Channel::new();
        let envelope = match receiver.receive(&packed, [0u8; 32]).unwrap() {
            ReceiveOutcome::Delivered(envelope) => envelope,
            other => panic!("expected delivery, got {other:?}"),
        };
        let decoded: StreamDataMessage = envelope.unpack_message().unwrap();

        let mut reader = RawChannelReader::new(7);
        assert!(reader.receive(&decoded));
        assert!(reader.is_eof());
        assert_eq!(
            reader.read_all(),
            payload,
            "every byte of the larger chunk has to survive reassembly"
        );
    }

    #[test]
    fn test_send_too_large() {
        let mut channel = Channel::new();
        let msg = TestMessage {
            data: vec![0; 1000],
        };
        let result = channel.send(&msg, 100, 1000, 100);
        assert_eq!(result, Err(ChannelError::TooLarge));
    }

    /// #242 field regression: on a link that negotiated a large MTU,
    /// an oversized send must be refused as `TooLarge` — the envelope's wire
    /// length field is u16, so the channel MDU is capped at `u16::MAX`
    /// regardless of link MDU. Before the cap, the guard passed and the
    /// `Envelope` length assert panicked a lock-holding delivery thread
    /// ("envelope data length 115764 exceeds maximum 65535" on a live node).
    #[test]
    fn test_send_oversized_on_large_mtu_link_is_too_large_not_panic() {
        let mut channel = Channel::new();
        // The link MDU is far above the envelope ceiling — MTU discovery can
        // negotiate this; it must not raise the channel's payload ceiling.
        let link_mdu = 200_000usize;
        assert_eq!(channel.mdu(link_mdu), u16::MAX as usize);

        // The exact frame length from the field failure.
        let msg = TestMessage {
            data: vec![0; 115_764],
        };
        let result = channel.send(&msg, link_mdu, 1000, 100);
        assert_eq!(result, Err(ChannelError::TooLarge));

        // At the ceiling itself the send is accepted.
        let ok = TestMessage {
            data: vec![0; u16::MAX as usize],
        };
        assert!(channel.send(&ok, link_mdu, 2000, 100).is_ok());
    }

    /// #242 boundary: one byte past the u16 wire ceiling is refused
    /// at the channel guard, on a link whose MDU would otherwise allow it.
    #[test]
    fn test_send_one_past_u16_ceiling_is_too_large() {
        let mut channel = Channel::new();
        let msg = TestMessage {
            data: vec![0; u16::MAX as usize + 1],
        };
        assert_eq!(
            channel.send(&msg, 200_000, 1000, 100),
            Err(ChannelError::TooLarge)
        );
    }

    #[test]
    fn test_send_busy() {
        let mut channel = Channel::new();
        channel.set_window_for_test(1);

        let msg = TestMessage { data: vec![1] };

        // First send should succeed
        assert!(channel.send(&msg, MDU, 1000, 100).is_ok());

        // Second send should fail (busy)
        assert_eq!(channel.send(&msg, MDU, 1000, 100), Err(ChannelError::Busy));
    }

    #[test]
    fn test_invalid_msgtype() {
        struct ReservedMessage;
        impl Message for ReservedMessage {
            const MSGTYPE: u16 = CHANNEL_MSGTYPE_RESERVED;
            fn pack(&self) -> Vec<u8> {
                Vec::new()
            }
            fn unpack(_: &[u8]) -> Result<Self, ChannelError> {
                Ok(Self)
            }
        }

        let mut channel = Channel::new();
        let result = channel.send(&ReservedMessage, MDU, 1000, 100);
        assert_eq!(result, Err(ChannelError::InvalidMsgType));
    }

    #[test]
    fn test_receive_in_order() {
        let mut channel = Channel::new();

        let envelope = Envelope::new(0x0001, 0, vec![1, 2, 3]);
        let packed = envelope.pack();

        let result = channel.receive(&packed, [0u8; 32]);
        assert!(result.is_ok());
        match result.unwrap() {
            ReceiveOutcome::Delivered(env) => assert_eq!(env.sequence, 0),
            other => panic!("expected Delivered, got {:?}", other),
        }
        assert_eq!(channel.next_rx_sequence(), 1);
    }

    #[test]
    fn test_receive_out_of_order() {
        let mut channel = Channel::new();

        // Receive sequence 1 first (out of order)
        let envelope1 = Envelope::new(0x0001, 1, vec![2]);
        let result = channel.receive(&envelope1.pack(), [1u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::Buffered));
        assert_eq!(channel.next_rx_sequence(), 0); // Still expecting 0

        // Now receive sequence 0
        let envelope0 = Envelope::new(0x0001, 0, vec![1]);
        let result = channel.receive(&envelope0.pack(), [0u8; 32]);
        match result.unwrap() {
            ReceiveOutcome::Delivered(env) => assert_eq!(env.sequence, 0),
            other => panic!("expected Delivered, got {:?}", other),
        }
        assert_eq!(channel.next_rx_sequence(), 1);

        // Drain should give us sequence 1 with its proof hash
        let drained = channel.drain_received();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.sequence, 1);
        assert_eq!(drained[0].1, [1u8; 32]); // proof hash preserved
        assert_eq!(channel.next_rx_sequence(), 2);
    }

    #[test]
    fn test_mark_delivered() {
        let mut channel = Channel::new();
        let msg = TestMessage { data: vec![1] };

        channel.send(&msg, MDU, 1000, 100).unwrap();
        assert_eq!(channel.outstanding(), 1);

        // Should return true for known sequence
        assert!(channel.mark_delivered(0, 1100, 100));
        assert_eq!(channel.outstanding(), 0);

        // Should return false for unknown sequence
        assert!(!channel.mark_delivered(0, 1200, 100));
        assert!(!channel.mark_delivered(999, 1200, 100));
    }

    // leviculum#35: the per-link delivery telemetry counters.

    /// Every proof-confirmed envelope adds its packed size to
    /// `delivered_bytes`; a duplicate/unknown ack adds nothing.
    #[test]
    fn test_delivered_bytes_accumulates_on_proofed_envelopes_only() {
        let mut channel = Channel::new();
        let msg = TestMessage {
            data: vec![1, 2, 3],
        };

        channel.send(&msg, MDU, 1000, 100).unwrap();
        channel.send(&msg, MDU, 1010, 100).unwrap();
        assert_eq!(channel.delivered_bytes(), 0, "nothing proofed yet");

        assert!(channel.mark_delivered(0, 1100, 100));
        let after_one = channel.delivered_bytes();
        assert!(after_one > 0, "proofed envelope must count its bytes");

        // Duplicate ack for the same sequence adds nothing.
        assert!(!channel.mark_delivered(0, 1150, 100));
        assert_eq!(channel.delivered_bytes(), after_one);

        assert!(channel.mark_delivered(1, 1200, 100));
        assert_eq!(
            channel.delivered_bytes(),
            after_one * 2,
            "identical envelopes must count identical bytes"
        );
    }

    /// `min_rtt_ms` tracks the floor of Karn-valid samples: it starts unset,
    /// takes the first sample, keeps the minimum thereafter, and ignores
    /// retransmitted (tries > 1) deliveries entirely.
    #[test]
    fn test_min_rtt_tracks_karn_valid_floor() {
        let mut channel = Channel::new();
        let msg = TestMessage { data: vec![1] };

        assert_eq!(channel.min_rtt_ms(), None);

        // First delivery: 100 ms sample.
        channel.send(&msg, MDU, 1000, 100).unwrap();
        assert!(channel.mark_delivered(0, 1100, 100));
        assert_eq!(channel.min_rtt_ms(), Some(100));

        // Faster delivery lowers the floor.
        channel.send(&msg, MDU, 2000, 100).unwrap();
        assert!(channel.mark_delivered(1, 2040, 100));
        assert_eq!(channel.min_rtt_ms(), Some(40));

        // Slower delivery does not raise it.
        channel.send(&msg, MDU, 3000, 100).unwrap();
        assert!(channel.mark_delivered(2, 3300, 100));
        assert_eq!(channel.min_rtt_ms(), Some(40));

        // A retransmitted envelope (tries > 1 after a timeout retransmit) is
        // Karn-excluded: even an apparently-tiny RTT must not move the floor.
        channel.send(&msg, MDU, 4000, 100).unwrap();
        let actions = channel.poll(100_000, 100);
        assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));
        assert!(channel.mark_delivered(3, 100_001, 100));
        assert_eq!(channel.min_rtt_ms(), Some(40));
    }

    /// Window-full and pacing rejections increment their distinct counters —
    /// the congestion-limited vs pacing-limited backpressure signals.
    #[test]
    fn test_backpressure_rejection_counters() {
        let mut channel = Channel::new();
        let msg = TestMessage { data: vec![1] };

        assert_eq!(channel.busy_rejections(), 0);
        assert_eq!(channel.pacing_rejections(), 0);

        // Fill the window (initial window = CHANNEL_WINDOW_INITIAL) with
        // sends spaced past any pacing delay, then one more send must be Busy.
        let mut now = 1_000u64;
        while channel.is_ready_to_send() {
            channel.send(&msg, MDU, now, 100).unwrap();
            now += channel.pacing_interval_ms().max(1) + 1;
        }
        assert!(matches!(
            channel.send(&msg, MDU, now, 100),
            Err(ChannelError::Busy)
        ));
        assert_eq!(channel.busy_rejections(), 1);
        assert_eq!(channel.pacing_rejections(), 0);

        // Free a slot, then send again immediately inside the pacing window.
        assert!(channel.mark_delivered(0, now, 100));
        let ready_at = channel.next_send_at_ms();
        if ready_at > 0 {
            assert!(matches!(
                channel.send(&msg, MDU, ready_at - 1, 100),
                Err(ChannelError::PacingDelay { .. })
            ));
            assert_eq!(channel.pacing_rejections(), 1);
            assert_eq!(channel.busy_rejections(), 1, "busy count untouched");
        }
    }

    #[test]
    fn test_poll_timeout() {
        let mut channel = Channel::new();
        let msg = TestMessage { data: vec![1] };

        // Send message at time 1000
        channel.send(&msg, MDU, 1000, 100).unwrap();

        // Poll before timeout - no actions
        let actions = channel.poll(1000, 100);
        assert!(actions.is_empty());

        // Poll after timeout - should get retransmit
        let actions = channel.poll(100_000, 100);
        assert_eq!(actions.len(), 1);
        match &actions[0] {
            ChannelAction::Retransmit { sequence, .. } => {
                assert_eq!(*sequence, 0);
            }
            _ => panic!("Expected Retransmit action"),
        }
    }

    #[test]
    fn test_poll_max_retries() {
        let mut channel = Channel::new();
        channel.set_max_tries_for_test(2);
        let msg = TestMessage { data: vec![1] };

        channel.send(&msg, MDU, 0, 100).unwrap();

        // First timeout - retransmit
        let actions = channel.poll(10_000, 100);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));

        // Second timeout - tear down
        let actions = channel.poll(100_000, 100);
        assert_eq!(actions.len(), 1);
        assert!(matches!(&actions[0], ChannelAction::TearDownLink));
    }

    #[test]
    fn test_window_adjustment_on_rtt() {
        let mut channel = Channel::new();

        // Fast RTT should increase max window
        channel.update_window_for_rtt(100);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_FAST);

        // Medium RTT
        channel.update_window_for_rtt(500);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_MEDIUM);

        // Slow RTT (just below VERY_SLOW threshold)
        channel.update_window_for_rtt(1999);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_SLOW);

        // Very slow RTT (>= 2000ms, LoRa-class)
        channel.update_window_for_rtt(2000);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_VERY_SLOW);
    }

    #[test]
    fn test_timeout_formula() {
        // Basic timeout: (max(100*2.5, 25) + 0) * 1.5^0 = 250
        let timeout = calculate_timeout(1, 100, 0, 2);
        assert_eq!(timeout, 250);

        // With retries: (250 + 0) * 1.5^1 = 375
        let timeout = calculate_timeout(2, 100, 0, 2);
        assert_eq!(timeout, 375);
    }

    #[test]
    fn test_timeout_additive_queue_delay() {
        // Verify additive formula at key operating points
        // (base_rto + queue_delay) * backoff where queue_delay = qlen * (rtt / window)

        // LoRa failure scenario: SRTT=6421, queue=12, window=12
        let t = calculate_timeout(1, 6421, 12, 12);
        // base_rto = 6421*2.5 = 16052.5, queue_delay = 12*(6421/12) = 6421
        assert_eq!(t, 22473);

        // Same SRTT, smaller window (AIMD reduced)
        let t = calculate_timeout(1, 6421, 12, 5);
        // queue_delay = 12*(6421/5) = 15410.4
        assert_eq!(t, 31462);

        // Fast link: rtt=500, queue=1, window=2
        let t = calculate_timeout(1, 500, 1, 2);
        // base_rto=1250, queue_delay=250
        assert_eq!(t, 1500);

        // Empty queue: pure base_rto
        let t = calculate_timeout(1, 500, 0, 2);
        assert_eq!(t, 1250);
    }

    #[test]
    fn test_timeout_window_floor() {
        // window=0 must not panic or produce infinity, clamped to 1
        let t = calculate_timeout(1, 1000, 5, 0);
        // base_rto=2500, queue_delay=5*1000=5000
        assert_eq!(t, 7500);
    }

    #[test]
    fn test_timeout_backoff_on_full_sum() {
        // Backoff applies to (base_rto + queue_delay), not just base_rto
        let t1 = calculate_timeout(1, 6421, 12, 12);
        let t2 = calculate_timeout(2, 6421, 12, 12);
        let t3 = calculate_timeout(3, 6421, 12, 12);

        // t2 ≈ t1 * 1.5, t3 ≈ t1 * 2.25 (allow ±1 for f64 truncation)
        assert!((t2 as i64 - (t1 as f64 * 1.5) as i64).abs() <= 1);
        assert!((t3 as i64 - (t1 as f64 * 2.25) as i64).abs() <= 1);
    }

    #[test]
    fn test_timeout_vs_old_formula_regression() {
        // At the operating point that caused lora_link_rust failure:
        // Old multiplicative: 16053 * 1.0 * 13.5 = 216,716ms (217s!)
        // New additive: (16053 + 6421) * 1.0 = 22,474ms
        let timeout = calculate_timeout(1, 6421, 12, 12);
        assert!(
            timeout < 30_000,
            "timeout {} must be well under 30s (old formula gave 217s)",
            timeout
        );
        assert!(
            timeout > 15_000,
            "timeout {} must include meaningful queue delay",
            timeout
        );
    }

    #[test]
    fn test_send_system_allows_reserved_msgtype() {
        // send_system should allow system message types (>= 0xf000)
        let msg = StreamDataMessage::new(0, vec![1, 2, 3], false, false);

        let mut channel = Channel::new();
        let result = channel.send_system(&msg, MDU, 1000, 100);
        assert!(result.is_ok(), "send_system should allow reserved MSGTYPE");

        let packed = result.unwrap();
        let envelope = Envelope::unpack(&packed).unwrap();
        assert_eq!(envelope.msgtype, StreamDataMessage::MSGTYPE);
        assert_eq!(envelope.msgtype, 0xff00);
    }

    #[test]
    fn test_send_rejects_system_msgtype() {
        // Regular send() should reject system message types
        let msg = StreamDataMessage::new(0, vec![1, 2, 3], false, false);

        let mut channel = Channel::new();
        let result = channel.send(&msg, MDU, 1000, 100);
        assert_eq!(
            result,
            Err(ChannelError::InvalidMsgType),
            "send should reject reserved MSGTYPE"
        );
    }

    #[test]
    fn test_send_system_respects_window() {
        let mut channel = Channel::new();
        channel.set_window_for_test(1);

        let msg = StreamDataMessage::new(0, vec![1], false, false);

        // First send should succeed
        assert!(channel.send_system(&msg, MDU, 1000, 100).is_ok());

        // Second send should fail (busy)
        assert_eq!(
            channel.send_system(&msg, MDU, 1000, 100),
            Err(ChannelError::Busy)
        );
    }

    #[test]
    fn test_window_max_accessor() {
        let mut channel = Channel::new();
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_SLOW);

        channel.update_window_for_rtt(100);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_FAST);

        channel.update_window_for_rtt(500);
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_MEDIUM);
    }

    #[test]
    fn test_send_system_respects_mdu() {
        let mut channel = Channel::new();
        let msg = StreamDataMessage::new(0, vec![0; 1000], false, false);

        // With small MDU, should fail
        let result = channel.send_system(&msg, 100, 1000, 100);
        assert_eq!(result, Err(ChannelError::TooLarge));
    }

    #[test]
    fn test_channel_receive_message_typed() {
        let mut sender = Channel::new();
        let mut receiver = Channel::new();

        let msg = TestMessage {
            data: vec![1, 2, 3, 4],
        };

        // Send message
        let packed = sender.send(&msg, MDU, 1000, 100).unwrap();

        // Receive using typed API
        let received: Option<TestMessage> = receiver.receive_message(&packed).unwrap();
        assert!(received.is_some());
        assert_eq!(received.unwrap().data, vec![1, 2, 3, 4]);
    }

    #[test]
    fn test_channel_send_receive_symmetric() {
        // Test the complete symmetric workflow: send<M> -> receive_message<M>
        let mut sender = Channel::new();
        let mut receiver = Channel::new();

        // Send multiple messages
        let msg1 = TestMessage {
            data: vec![10, 20, 30],
        };
        let msg2 = TestMessage {
            data: vec![40, 50, 60],
        };

        let packed1 = sender.send(&msg1, MDU, 1000, 100).unwrap();
        let packed2 = sender.send(&msg2, MDU, 2000, 100).unwrap();

        // Receive in order
        let r1: Option<TestMessage> = receiver.receive_message(&packed1).unwrap();
        assert!(r1.is_some());
        assert_eq!(r1.unwrap().data, vec![10, 20, 30]);

        let r2: Option<TestMessage> = receiver.receive_message(&packed2).unwrap();
        assert!(r2.is_some());
        assert_eq!(r2.unwrap().data, vec![40, 50, 60]);
    }

    #[test]
    fn test_channel_receive_message_wrong_type() {
        // Define a different message type
        struct OtherMessage {
            value: u8,
        }

        impl Message for OtherMessage {
            const MSGTYPE: u16 = 0x9999;

            fn pack(&self) -> Vec<u8> {
                vec![self.value]
            }

            fn unpack(data: &[u8]) -> Result<Self, ChannelError> {
                if data.is_empty() {
                    return Err(ChannelError::EnvelopeTruncated);
                }
                Ok(Self { value: data[0] })
            }
        }

        let mut sender = Channel::new();
        let mut receiver = Channel::new();

        // Send OtherMessage
        let msg = OtherMessage { value: 42 };
        let packed = sender.send(&msg, MDU, 1000, 100).unwrap();

        // Try to receive as TestMessage - should return None (type mismatch)
        let result: Option<TestMessage> = receiver.receive_message(&packed).unwrap();
        assert!(result.is_none());
    }

    #[test]
    fn test_channel_receive_message_out_of_order() {
        let mut sender = Channel::new();
        let mut receiver = Channel::new();

        let msg0 = TestMessage { data: vec![0] };
        let msg1 = TestMessage { data: vec![1] };

        let packed0 = sender.send(&msg0, MDU, 1000, 100).unwrap();
        let packed1 = sender.send(&msg1, MDU, 2000, 100).unwrap();

        // Receive out of order (msg1 first)
        let r1: Option<TestMessage> = receiver.receive_message(&packed1).unwrap();
        assert!(r1.is_none()); // Should be buffered

        // Now receive msg0
        let r0: Option<TestMessage> = receiver.receive_message(&packed0).unwrap();
        assert!(r0.is_some());
        assert_eq!(r0.unwrap().data, vec![0]);

        // Drain should give us msg1
        let drained = receiver.drain_received();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.data, vec![1]);
    }

    #[test]
    fn test_receive_rx_ring_full() {
        use super::envelope::Envelope;

        let mut channel = Channel::new();
        // next_rx_sequence is 0; send a packet with offset == CHANNEL_RX_RING_MAX
        let seq = CHANNEL_RX_RING_MAX as u16;
        let envelope = Envelope::new(0x0001, seq, vec![42]);
        let packed = envelope.pack();

        let result = channel.receive(&packed, [0u8; 32]);
        assert_eq!(result, Err(ChannelError::RxRingFull));
    }

    #[test]
    fn test_receive_within_rx_ring_max() {
        use super::envelope::Envelope;

        let mut channel = Channel::new();
        // next_rx_sequence is 0; send a packet with offset == CHANNEL_RX_RING_MAX - 1
        let seq = (CHANNEL_RX_RING_MAX - 1) as u16;
        let envelope = Envelope::new(0x0001, seq, vec![42]);
        let packed = envelope.pack();

        let result = channel.receive(&packed, [0u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::Buffered));
    }

    #[test]
    fn test_receive_backward_sequence_reproving() {
        use super::envelope::Envelope;

        let mut channel = Channel::new();

        // Receive seq 0 in-order
        let env0 = Envelope::new(0x0001, 0, vec![1]);
        let result = channel.receive(&env0.pack(), [0u8; 32]);
        match result.unwrap() {
            ReceiveOutcome::Delivered(env) => assert_eq!(env.sequence, 0),
            other => panic!("expected Delivered, got {:?}", other),
        }
        // next_rx_sequence is now 1

        // Drain (no buffered messages)
        assert!(channel.drain_received().is_empty());

        // Simulate retransmit: receive seq 0 again (proof was lost)
        let env0_retx = Envelope::new(0x0001, 0, vec![1]);
        let result = channel.receive(&env0_retx.pack(), [0u8; 32]);
        // Must be AlreadyDelivered, NOT Err(RxRingFull)
        assert_eq!(result, Ok(ReceiveOutcome::AlreadyDelivered));

        // rx_ring must not grow (duplicate was not buffered)
        assert!(channel.rx_ring_is_empty());
    }

    #[test]
    fn test_receive_backward_sequence_many_ahead() {
        use super::envelope::Envelope;

        let mut channel = Channel::new();

        // Advance next_rx_sequence to 141 by receiving 0..140 in order
        for seq in 0..141u16 {
            let env = Envelope::new(0x0001, seq, vec![seq as u8]);
            let result = channel.receive(&env.pack(), [0u8; 32]);
            assert_eq!(
                result,
                Ok(ReceiveOutcome::Delivered(Envelope::new(
                    0x0001,
                    seq,
                    vec![seq as u8]
                )))
            );
        }
        assert_eq!(channel.next_rx_sequence(), 141);

        // Retransmit seq=128 (the scenario from the bug report)
        let env_retx = Envelope::new(0x0001, 128, vec![128]);
        let result = channel.receive(&env_retx.pack(), [0u8; 32]);
        // Must be AlreadyDelivered, backward sequence re-proved
        assert_eq!(result, Ok(ReceiveOutcome::AlreadyDelivered));
    }

    #[test]
    fn test_receive_backward_sequence_wraparound() {
        use super::envelope::Envelope;

        let mut channel = Channel::new();

        // Set next_rx_sequence near the modulus boundary
        channel.set_next_rx_sequence_for_test(5);

        // Receive seq=65534, behind next_rx=5 across the wraparound boundary
        // offset = (65536 - 5 + 65534) % 65536 = 65529, which is >= 32768
        let env = Envelope::new(0x0001, 65534, vec![1]);
        let result = channel.receive(&env.pack(), [0u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::AlreadyDelivered));
    }

    // Pacing Tests
    #[test]
    fn test_pacing_delay_returned() {
        let mut channel = Channel::new();
        channel.set_pacing_for_test(100, 1100);

        let msg = TestMessage { data: vec![1] };

        // Send at t=1000, before next_send_at (1100) → PacingDelay
        let result = channel.send(&msg, MDU, 1000, 100);
        assert_eq!(result, Err(ChannelError::PacingDelay { ready_at_ms: 1100 }));

        // Send at t=1100, at next_send_at → Ok
        let result = channel.send(&msg, MDU, 1100, 100);
        assert!(result.is_ok());
    }

    #[test]
    fn test_pacing_next_send_set_on_send() {
        let mut channel = Channel::new();
        channel.set_pacing_for_test(50, 0);

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 1000, 100).unwrap();

        assert_eq!(channel.next_send_at_ms(), 1050);
    }

    #[test]
    fn test_busy_before_pacing() {
        // Window=1 with pacing active. After one send, the second should
        // return Busy (not PacingDelay), because there's no window slot.
        let mut channel = Channel::new();
        channel.set_window_for_test(1);
        channel.set_pacing_for_test(10, 0);

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 1000, 100).unwrap();

        // Second send: busy takes priority over pacing
        let result = channel.send(&msg, MDU, 1000, 100);
        assert_eq!(result, Err(ChannelError::Busy));
    }

    #[test]
    fn test_retransmit_doubles_pacing() {
        let mut channel = Channel::new();
        // Use slow RTT (below VERY_SLOW threshold) to avoid window_min clamping overriding pacing
        let rtt_ms = 1999u64;
        let msg = TestMessage { data: vec![1] };

        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        // First retransmit (tries=1→2): window shrinks but pacing does NOT
        // double (Change D: first retransmit may be spurious)
        let actions = channel.poll(100_000, rtt_ms);
        assert!(!actions.is_empty());
        assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));
        let pacing_after_first = channel.pacing_interval_ms();

        // Second retransmit (tries=2→3): now pacing DOES double
        let actions = channel.poll(200_000, rtt_ms);
        assert!(!actions.is_empty());
        assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));

        // After recalculate_pacing + MD: pacing > base pacing
        let base_pacing = rtt_ms / channel.window() as u64;
        assert!(
            channel.pacing_interval_ms() > base_pacing,
            "MD should push pacing {} above recalculated base {}",
            channel.pacing_interval_ms(),
            base_pacing
        );
        // Pacing should have increased from the first retransmit's level
        assert!(
            channel.pacing_interval_ms() > pacing_after_first,
            "second retransmit pacing {} should exceed first retransmit pacing {}",
            channel.pacing_interval_ms(),
            pacing_after_first
        );
        // And pacing should not exceed rtt_ms
        assert!(
            channel.pacing_interval_ms() <= rtt_ms,
            "pacing {} should not exceed rtt {}",
            channel.pacing_interval_ms(),
            rtt_ms
        );
    }

    #[test]
    fn test_pacing_ceiling_on_retransmit() {
        let mut channel = Channel::new();
        let rtt_ms = 100u64;

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        // First retransmit (tries=1→2): no pacing MD (Change D)
        channel.poll(100_000, rtt_ms);

        // Set pacing near the ceiling before second retransmit
        channel.set_pacing_for_test(80, 0);

        // Second retransmit (tries=2→3): MD doubles to 160, capped at rtt_ms=100
        channel.poll(200_000, rtt_ms);

        assert!(
            channel.pacing_interval_ms() <= rtt_ms,
            "pacing {} should not exceed rtt {}",
            channel.pacing_interval_ms(),
            rtt_ms
        );
    }

    #[test]
    fn test_recalculate_pacing() {
        let mut channel = Channel::new();

        // rtt=100, window=5 → 20ms
        channel.set_window_for_test(5);
        channel.recalculate_pacing(100);
        assert_eq!(channel.pacing_interval_ms(), 20);

        // rtt=1000, window=2 → 500ms
        channel.set_window_for_test(2);
        channel.recalculate_pacing(1000);
        assert_eq!(channel.pacing_interval_ms(), 500);

        // window=0 → no change (stays at 500)
        channel.set_window_for_test(0);
        channel.recalculate_pacing(100);
        assert_eq!(channel.pacing_interval_ms(), 500);

        // rtt=0 → no change (stays at 500)
        channel.set_window_for_test(5);
        channel.recalculate_pacing(0);
        assert_eq!(channel.pacing_interval_ms(), 500);
    }

    #[test]
    fn test_delivery_recalculates_pacing() {
        let mut channel = Channel::new();
        // Use medium RTT (180..750ms): window_min=2, window_max=12
        let rtt_ms = 500u64;
        channel.set_window_bounds_for_test(5, CHANNEL_WINDOW_MIN_SLOW, CHANNEL_WINDOW_MAX_MEDIUM);
        channel.set_pacing_for_test(rtt_ms / 5, 0); // 100ms

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 1000, rtt_ms).unwrap();

        // Deliver → window goes to 6, pacing = the path's floor (the 500 ms
        // sample) x 1.25 over the window = 625/6 = 104 (+ciris: was SRTT/6)
        channel.mark_delivered(0, 1500, rtt_ms);

        assert_eq!(channel.window(), 6);
        assert_eq!(channel.pacing_interval_ms(), 104);
    }

    #[test]
    fn test_no_pacing_before_first_rtt() {
        // Fresh channel: pacing_interval=0, next_send_at=0
        // Should allow immediate sends at any time
        let mut channel = Channel::new();
        assert_eq!(channel.pacing_interval_ms(), 0);
        assert_eq!(channel.next_send_at_ms(), 0);

        let msg = TestMessage { data: vec![1] };

        // Send at t=5000 → should succeed (no PacingDelay)
        let result = channel.send(&msg, MDU, 5000, 0);
        assert!(
            result.is_ok(),
            "fresh channel should not pace: {:?}",
            result
        );

        // next_send_at should be 5000 + 0 = 5000
        assert_eq!(channel.next_send_at_ms(), 5000);
    }

    // Live Timeout Tests
    #[test]
    fn test_timeout_uses_send_time_queue_len() {
        // Send 5 messages. Deliver 3. Remaining 2 still use their
        // send-time queue_len for timeout (not the shrunk tx_ring).
        // This prevents the opposite problem: queue shrinking shouldn't
        // speed up retransmit for messages sent when queue was large.
        let mut channel = Channel::new();
        channel.set_window_for_test(10);
        // Use slow RTT (>750ms) so window stays at max=5 after adjust_window
        let rtt_ms = 1000;

        // Send 5 messages at t=0. queue_len_at_send: 1,2,3,4,5
        for i in 0..5u8 {
            let msg = TestMessage { data: vec![i] };
            channel.send(&msg, MDU, 0, rtt_ms).unwrap();
        }
        assert_eq!(channel.outstanding(), 5);

        // Mark seq=0,1,2 delivered. Window clamped to max=5.
        // Remaining: seq 3 (qlen=4), seq 4 (qlen=5).
        channel.mark_delivered(0, 0, rtt_ms);
        channel.mark_delivered(1, 0, rtt_ms);
        channel.mark_delivered(2, 0, rtt_ms);
        assert_eq!(channel.outstanding(), 2);

        // Timeout for seq 3: (2500 + 4*(1000/5)) = 3300ms
        // Timeout for seq 4: (2500 + 5*(1000/5)) = 3500ms
        // Poll at t=2600: neither triggers (send-time queue_len is preserved)
        let actions = channel.poll(2600, rtt_ms);
        assert!(
            actions.is_empty(),
            "send-time queue_len preserved: seq3 timeout=3300, seq4 timeout=3500"
        );

        // Poll at t=3301: seq 3 triggers (3300 < 3301), seq 4 does not (3500 > 3301)
        let actions = channel.poll(3301, rtt_ms);
        assert_eq!(actions.len(), 1, "only seq 3 should retransmit at t=3301");
        assert!(matches!(
            &actions[0],
            ChannelAction::Retransmit { sequence: 3, .. }
        ));
    }

    #[test]
    fn test_timeout_not_inflated_by_later_sends() {
        // Send 1 message (queue_len_at_send=1). Send 4 more.
        // First message's timeout stays based on queue_len=1, not 5.
        let mut channel = Channel::new();
        channel.set_window_for_test(10);
        // Use slow RTT (>750ms) so window stays at max=5
        let rtt_ms = 1000;

        // Send 1 message at t=0 → queue_len_at_send=1
        let msg = TestMessage { data: vec![0] };
        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        // Send 4 more → queue_len_at_send: 2,3,4,5
        for i in 1..5u8 {
            let msg = TestMessage { data: vec![i] };
            channel.send(&msg, MDU, 0, rtt_ms).unwrap();
        }
        assert_eq!(channel.outstanding(), 5);

        // Window is still 10 (no mark_delivered, so no adjust_window call).
        // Timeout for seq 0: (2500 + 1*(1000/10)) = 2600ms
        // Timeout for seq 1: (2500 + 2*(1000/10)) = 2700ms
        // Poll at t=2601: seq 0 triggers (2600 < 2601), but not seq 1 (2700 > 2601)
        let actions = channel.poll(2601, rtt_ms);
        assert_eq!(
            actions.len(),
            1,
            "seq 0 should retransmit: send-time queue_len=1 → timeout=2600ms"
        );
        assert!(matches!(
            &actions[0],
            ChannelAction::Retransmit { sequence: 0, .. }
        ));
    }

    // SRTT Tests
    #[test]
    fn test_srtt_first_measurement() {
        // Send message at t=1000, deliver at t=1100. SRTT = 100, RTTVAR = 50.
        let mut channel = Channel::new();
        channel.set_window_for_test(10);
        let rtt_ms = 500; // handshake RTT (fallback)

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 1000, rtt_ms).unwrap();

        assert_eq!(channel.srtt_ms(), 0.0, "SRTT should start unmeasured");

        channel.mark_delivered(0, 1100, rtt_ms);

        assert!(
            (channel.srtt_ms() - 100.0).abs() < 0.001,
            "SRTT should be 100ms, got {}",
            channel.srtt_ms()
        );
        assert!(
            (channel.rttvar_ms() - 50.0).abs() < 0.001,
            "RTTVAR should be 50ms, got {}",
            channel.rttvar_ms()
        );
    }

    #[test]
    fn test_srtt_converges() {
        // Send and deliver multiple messages. Verify SRTT converges
        // toward the average and reflects the samples.
        let mut channel = Channel::new();
        channel.set_window_for_test(10);
        let rtt_ms = 500;

        // Sample RTTs: 100, 120, 80, 110, 90
        let samples = [100u64, 120, 80, 110, 90];
        for (i, &sample) in samples.iter().enumerate() {
            let msg = TestMessage {
                data: vec![i as u8],
            };
            let t_send = (i as u64) * 1000;
            channel.send(&msg, MDU, t_send, rtt_ms).unwrap();
            channel.mark_delivered(i as u16, t_send + sample, rtt_ms);
        }

        // After 5 samples around 100ms, SRTT should be close to 100
        assert!(
            (channel.srtt_ms() - 100.0).abs() < 15.0,
            "SRTT should converge near 100ms, got {}",
            channel.srtt_ms()
        );
    }

    #[test]
    fn test_srtt_karn_skips_retransmits() {
        // Send, timeout, retransmit, deliver. SRTT should NOT be updated
        // (Karn's algorithm: ambiguous RTT for retransmitted messages).
        let mut channel = Channel::new();
        channel.set_window_for_test(10);
        let rtt_ms = 100;

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        // Force a retransmit by polling after timeout
        let actions = channel.poll(100_000, rtt_ms);
        assert!(!actions.is_empty());
        assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));

        // Now deliver, tries > 1, so Karn's algorithm skips SRTT update
        channel.mark_delivered(0, 200_000, rtt_ms);

        assert_eq!(
            channel.srtt_ms(),
            0.0,
            "SRTT should NOT be updated for retransmitted messages"
        );
    }

    #[test]
    fn test_srtt_effective_rtt_ms_fallback() {
        // Before any deliveries, effective_rtt_ms returns fallback.
        // After delivery with sample, it returns SRTT.
        let mut channel = Channel::new();
        channel.set_window_for_test(10);

        assert_eq!(
            channel.effective_rtt_ms(500),
            500,
            "should return fallback before any measurement"
        );

        // Send and deliver to establish SRTT
        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 1000, 500).unwrap();
        channel.mark_delivered(0, 1200, 500);

        assert_eq!(
            channel.effective_rtt_ms(500),
            200,
            "should return SRTT (200ms) after measurement"
        );
    }

    // MAX_TRIES and Pacing MD Tests
    #[test]
    fn test_max_tries_matches_reference() {
        // Python's `_max_tries` is 5 (`Channel.py:295`): the first send sets
        // tries to 1, each timeout below 5 resends with tries + 1
        // (`Channel.py:569-572`), and the timeout at tries 5 tears the link
        // down. That is 4 retransmits, then TearDownLink.
        let mut channel = Channel::new();
        let rtt_ms = 100;

        let msg = TestMessage { data: vec![1] };
        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        let mut t = 0u64;
        for i in 0..4 {
            t += 1_000_000; // far enough in the future to trigger timeout
            let actions = channel.poll(t, rtt_ms);
            assert_eq!(
                actions.len(),
                1,
                "retry {} should produce exactly one action",
                i + 1
            );
            assert!(
                matches!(&actions[0], ChannelAction::Retransmit { tries, .. } if *tries == (i as u8 + 2)),
                "retry {} should be Retransmit with tries={}, got {:?}",
                i + 1,
                i + 2,
                actions[0]
            );
        }

        // 5th timeout, tries=5 >= max_tries=5 -> TearDownLink
        t += 1_000_000;
        let actions = channel.poll(t, rtt_ms);
        assert_eq!(actions.len(), 1);
        assert!(
            matches!(&actions[0], ChannelAction::TearDownLink),
            "5th timeout should tear down link, got {:?}",
            actions[0]
        );
    }

    /// When the tries for one message go out, from its send to the teardown, on
    /// a link back on its relay after a fast direct path: nothing answers.
    /// `from_the_path_left`: timeouts taken from the direct path's round trip.
    fn tries_after_a_fall_back(relay_rtt: u64, from_the_path_left: bool) -> Vec<u64> {
        let mut channel = Channel::new();
        channel.seed_srtt(relay_rtt);
        for _ in 0..80 {
            channel.update_srtt(5);
        }
        let direct = channel.srtt_ms();
        assert!(direct < 10.0, "the direct path's RTT is learned");
        channel.path_changed(relay_rtt);
        if from_the_path_left {
            channel.set_srtt_for_test(direct);
        }
        let t0 = 10_000;
        channel
            .send(&TestMessage { data: vec![1] }, MDU, t0, relay_rtt)
            .unwrap();
        let mut at = vec![0];
        for t in (t0..t0 + 200_000).step_by(10) {
            for action in channel.poll(t, relay_rtt) {
                match action {
                    ChannelAction::Retransmit { .. } => at.push(t - t0),
                    ChannelAction::TearDownLink => {
                        at.push(t - t0);
                        return at;
                    }
                    _ => {}
                }
            }
        }
        panic!("never torn down: {at:?}");
    }

    /// A link falls back from a fast direct path to its slow relay: its tries
    /// spread out over the relay's round trip. By the direct path's all five are
    /// spent in about 1.3 s, before the relay's first proof can be back, and the
    /// link ends with the relay working.
    #[test]
    fn a_link_back_on_a_slow_relay_outlasts_the_relays_round_trip() {
        extern crate std;
        let relay_rtt = 1_500;
        let before = tries_after_a_fall_back(relay_rtt, true);
        let now = tries_after_a_fall_back(relay_rtt, false);
        std::eprintln!("tries, then the teardown, in ms: before {before:?}, now {now:?}");
        assert_eq!((before.len(), now.len()), (6, 6), "five tries and the end");
        assert!((1_200..1_400).contains(&before[5]), "{before:?}");
        assert!(now[1] > relay_rtt, "nothing is resent too early: {now:?}");
        assert!(now[5] > 10 * relay_rtt, "{now:?}");
    }

    /// Drive one message to its 5th timeout, the given authenticated-inbound
    /// time and stale bound passed on every poll; the actions of that poll.
    fn exhaust(authenticated: Option<u64>, bound: u64) -> (Channel, u64, Vec<ChannelAction>) {
        let mut channel = Channel::new();
        let rtt_ms = 10;
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 1_000, rtt_ms)
            .unwrap();
        for _ in 0..4 {
            let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let actions = channel.poll_with_inbound(t, rtt_ms, authenticated, bound);
            // The only message out is the oldest: resent at every timeout,
            // held or not (re-review 8 R1).
            assert!(
                matches!(&actions[0], ChannelAction::Retransmit { .. }),
                "{actions:?}"
            );
        }
        let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
        let actions = channel.poll_with_inbound(t, rtt_ms, authenticated, bound);
        (channel, t, actions)
    }

    /// +ciris (leviculum#113): a silent link (no authenticated inbound at
    /// all, or none since the message was first sent) is torn down at its
    /// 5th timeout, exactly as before: about 1.3 s on a short path.
    #[test]
    fn a_silent_link_is_torn_down_as_fast_as_ever() {
        for authenticated in [None, Some(500)] {
            let (_, t, actions) = exhaust(authenticated, 10_000);
            assert!(
                matches!(&actions[0], ChannelAction::TearDownLink),
                "{authenticated:?}"
            );
            assert!(t - 1_000 < 1_500, "{} ms", t - 1_000);
        }
        // `poll` is the same as no inbound.
        let mut channel = Channel::new();
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 0, 10)
            .unwrap();
        let mut last = Vec::new();
        for _ in 0..5 {
            let t = channel.next_retransmit_due_ms(10).unwrap();
            last = channel.poll(t, 10);
        }
        assert!(matches!(&last[0], ChannelAction::TearDownLink));
    }

    /// +ciris (leviculum#113): a link that is visibly alive (an
    /// authenticated packet after the message was first sent) is not torn
    /// down for late acks: its timer keeps running, each wait capped at
    /// CHANNEL_HELD_RETRY_MAX_MS, and an ack that comes late still lands.
    /// It is the oldest message out, so RACK while held still resends it at
    /// every held timer (re-review 8 R1: the RTO backstop).
    #[test]
    fn a_link_with_inbound_survives_late_acks() {
        let (mut channel, mut t, actions) = exhaust(Some(1_200), 10_000);
        assert!(
            matches!(&actions[0], ChannelAction::Retransmit { tries: 6, .. }),
            "{actions:?}"
        );
        let mut timeouts = 0;
        while t < 1_000 + 9_000 {
            let due = channel.next_retransmit_due_ms(10).unwrap();
            assert!(
                due - t <= crate::constants::CHANNEL_HELD_RETRY_MAX_MS,
                "a held wait of {} ms",
                due - t
            );
            t = due;
            let actions = channel.poll_with_inbound(t, 10, Some(t - 1), 10_000);
            if t < 1_000 + 10_000 {
                // The oldest (only) message: a resend at every held timeout.
                assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));
                timeouts += 1;
            }
        }
        assert!(timeouts >= 4, "retried {timeouts} times before the bound");
    }

    /// +ciris (leviculum#113): a held link still dies at its stale bound,
    /// however much inbound it sees: nothing waits forever.
    #[test]
    fn a_held_link_dies_at_the_stale_bound() {
        let bound = 4_000;
        let (mut channel, _, actions) = exhaust(Some(1_200), bound);
        assert!(!actions.contains(&ChannelAction::TearDownLink));
        let mut t;
        loop {
            t = channel.next_retransmit_due_ms(10).unwrap();
            let actions = channel.poll_with_inbound(t, 10, Some(t - 1), bound);
            if actions.contains(&ChannelAction::TearDownLink) {
                break;
            }
            assert!(t < 1_000 + bound, "held past the bound at {t}");
        }
        assert!(t >= 1_000 + bound);
        assert!(t < 1_000 + bound + crate::constants::CHANNEL_HELD_RETRY_MAX_MS);
    }

    /// The learned ladder's base timeout `max(srtt × 2.5, 100)` now.
    fn base_rto_ms(channel: &Channel, rtt_ms: u64) -> u64 {
        calculate_timeout(1, channel.effective_learned_rtt_ms(rtt_ms), 0, 1)
    }

    /// Teach `channel` one delay `sample` through a RETRANSMITTED message
    /// (sent at `*t`, retransmitted once, its original proved): only the
    /// learned estimate sees it (today's first-try estimate takes no sample
    /// from a retransmitted message).
    fn learn(channel: &mut Channel, t: &mut u64, seq: u16, sample: u64, rtt_ms: u64) {
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, *t, rtt_ms)
            .unwrap();
        let due = channel.next_retransmit_due_ms(rtt_ms).unwrap();
        let _ = channel.poll(due, rtt_ms);
        assert!(channel.mark_delivered_attempt(seq, 1, *t, *t + sample, rtt_ms));
        *t += sample + 1;
    }

    /// +ciris (leviculum#113): a proof that names an attempt is an RTT
    /// sample even for a retransmitted message (no Karn exclusion: the
    /// attempt is known), so the LEARNED estimate takes the queue's delay. A
    /// proof of the ORIGINAL send, 1.4 s late, after four retransmissions,
    /// raises the learned base timeout from the 100 ms floor; a proof of the
    /// LATEST attempt is a sample of that attempt. Today's first-try
    /// estimate takes neither.
    #[test]
    fn an_attempt_tagged_proof_is_an_rtt_sample_for_a_retransmitted_message() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, 10_000);
        assert_eq!(base_rto_ms(&channel, rtt_ms), 100);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 1_000, rtt_ms)
            .unwrap();
        for _ in 0..4 {
            let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let _ = channel.poll_with_inbound(t, rtt_ms, None, 10_000);
        }
        assert!(channel.mark_delivered_attempt(0, 1, 1_000, 2_400, rtt_ms));
        // 0.875 × 10 + 0.125 × 1400 = 183.75
        assert!(
            (channel.learned_srtt_ms() - 183.75).abs() < 0.01,
            "{}",
            channel.learned_srtt_ms()
        );
        assert_eq!(base_rto_ms(&channel, rtt_ms), 457);
        assert_eq!(channel.srtt_ms(), 10.0, "today's estimate: no sample");

        // The latest attempt's proof: a sample of that attempt alone.
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 0, rtt_ms)
            .unwrap();
        let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
        let _ = channel.poll(t, rtt_ms);
        assert!(channel.mark_delivered_attempt(0, 2, t, t + 30, rtt_ms));
        assert!((channel.learned_srtt_ms() - (0.875 * 10.0 + 0.125 * 30.0)).abs() < 0.01);
    }

    /// Drive one message sent at `first` to its teardown, `evidence` handed
    /// to every poll; the teardown's time after `first`.
    fn time_to_teardown(
        channel: &mut Channel,
        first: u64,
        evidence: Option<u64>,
        bound: u64,
    ) -> u64 {
        let rtt_ms = 10;
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, first, rtt_ms)
            .unwrap();
        loop {
            let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let actions = channel.poll_with_inbound(t, rtt_ms, evidence, bound);
            if actions.contains(&ChannelAction::TearDownLink) {
                return t - first;
            }
        }
    }

    /// +ciris (leviculum#113, review 6 finding 4): the learned timeout is
    /// conditional on evidence. Learn a 30 s queue delay (SRTT to the cap,
    /// 216.7 ms on a 10 s bound), then the peer goes silent on every link:
    /// the next message has no evidence since its first send, runs the COLD
    /// ladder, and is torn down exactly when a link that never learned
    /// anything is: 1318 ms on this 10 ms path (100 + 150 + 225 + 337 + 506),
    /// not the ~7 s the learned ladder would take. The cap still bounds what
    /// was learned.
    #[test]
    fn a_link_that_learned_a_long_delay_still_gives_a_silent_peer_up_at_todays_time() {
        let rtt_ms = 10;
        let bound = 10_000;
        let fresh = || {
            let mut channel = Channel::new();
            channel.seed_srtt(rtt_ms);
            let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
            channel
        };
        let mut channel = fresh();
        let cap = channel.srtt_cap_ms(rtt_ms).unwrap();
        assert!((cap - 216.7).abs() < 0.1, "cap {cap}");
        let mut t = 1_000;
        for seq in 0..40u16 {
            learn(&mut channel, &mut t, seq, 30_000, rtt_ms);
        }
        assert!((channel.learned_srtt_ms() - cap).abs() < 0.01, "at the cap");
        // Today's ladder: a channel that learned nothing, in the same window.
        let mut today = fresh();
        today.set_window_bounds_for_test(channel.window, channel.window_min, channel.window_max);
        let cold = time_to_teardown(&mut today, 1_000, None, bound);
        assert!((1_318..1_330).contains(&cold), "cold ladder {cold} ms");
        // Silent: the only evidence is older than the message.
        let first = t;
        let silent = time_to_teardown(&mut channel, first, Some(first - 1), bound);
        assert_eq!(silent, cold, "the cold ladder, exactly");
        // With evidence since the send, the learned ladder applies (and the
        // hold, to the bound): the two ladders do differ.
        let mut held = fresh();
        let mut t = 1_000;
        for seq in 0..40u16 {
            learn(&mut held, &mut t, seq, 30_000, rtt_ms);
        }
        let first = t;
        let learned = time_to_teardown(&mut held, first, Some(first + 1), bound);
        assert!(learned >= bound, "learned and held: {learned} ms");
    }

    /// +ciris (leviculum#113, review 6 finding 4): with no attempt-tagged
    /// sample for one stale bound, the learned estimate is dropped and the
    /// learned ladder falls back to today's estimate.
    #[test]
    fn the_learned_estimate_decays_after_a_stale_bound_without_samples() {
        let rtt_ms = 10;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
        let mut t = 1_000;
        learn(&mut channel, &mut t, 0, 3_000, rtt_ms);
        assert!(channel.learned_srtt_ms() > 100.0);
        let _ = channel.poll_with_inbound(t - 1 + bound - 1, rtt_ms, None, bound);
        assert!(channel.learned_srtt_ms() > 100.0, "not before the bound");
        let _ = channel.poll_with_inbound(t - 1 + bound, rtt_ms, None, bound);
        assert_eq!(channel.learned_srtt_ms(), 0.0, "dropped at the bound");
        assert_eq!(base_rto_ms(&channel, rtt_ms), 100);
    }

    /// +ciris (leviculum#113, review 6 finding 3): on every window tier, a
    /// message queued at the tier's window_max with the learned SRTT at the
    /// cap and the window then shrunk to window_min by retransmissions (the
    /// worst queue term, (2.5 + max/min) × SRTT), whose peer showed itself
    /// once after the send and then fell silent, is torn down by the stale
    /// bound plus one held wait: the learned ordinary waits fit the bound.
    /// The bounds are the link's for each tier's RTT: 2 × clamp(RTT × 360 /
    /// 1.75 s, 5 s, 360 s).
    #[test]
    fn on_every_tier_the_worst_queued_message_on_a_silent_link_dies_by_the_stale_bound() {
        for (rtt_ms, min, max) in [
            (10u64, CHANNEL_WINDOW_MIN_FAST, CHANNEL_WINDOW_MAX_FAST),
            (200, CHANNEL_WINDOW_MIN_SLOW, CHANNEL_WINDOW_MAX_MEDIUM),
            (1_000, CHANNEL_WINDOW_MIN_SLOW, CHANNEL_WINDOW_MAX_SLOW),
            (
                2_500,
                CHANNEL_WINDOW_MIN_VERY_SLOW,
                CHANNEL_WINDOW_MAX_VERY_SLOW,
            ),
        ] {
            let keepalive = ((rtt_ms as f64 * 360.0 / 1.75) as u64).clamp(5_000, 360_000);
            let bound = 2 * keepalive;
            let mut channel = Channel::new();
            channel.seed_srtt(rtt_ms);
            let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
            channel.update_window_for_rtt(rtt_ms);
            channel.set_window_bounds_for_test(max, min, max);
            let cap = channel.srtt_cap_ms(rtt_ms).unwrap();
            channel.set_learned_srtt_for_test(cap, 1_000);
            let first = 1_000;
            for i in 0..max {
                channel.set_pacing_for_test(0, 0);
                channel
                    .send(&TestMessage { data: vec![1] }, MDU, first, rtt_ms)
                    .unwrap_or_else(|e| panic!("send {i} at rtt {rtt_ms}: {e:?}"));
            }
            // Only the last (queue_len_at_send = max) stays out.
            for seq in 0..(max as u16 - 1) {
                channel.tx_ring.retain(|e| e.envelope.sequence != seq);
            }
            assert_eq!(channel.tx_ring[0].queue_len_at_send, max);
            channel.set_window_for_test(min);
            let mut t;
            loop {
                t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
                let actions = channel.poll_with_inbound(t, rtt_ms, Some(first + 1), bound);
                channel.set_window_for_test(min);
                if actions.contains(&ChannelAction::TearDownLink) {
                    break;
                }
            }
            let held_wait = crate::constants::CHANNEL_HELD_RETRY_MAX_MS
                .max(channel.wait_share_ms(channel.max_tries).unwrap());
            assert!(
                t - first <= bound + held_wait,
                "rtt {rtt_ms} ms: torn down {} ms after the send, bound {bound} ms + {held_wait}",
                t - first
            );
        }
    }

    /// +ciris (leviculum#113): the recovery direction. Once the queue
    /// drains, proofs of first sends come back fast and the learned timeout
    /// comes down again: from the cap (SRTT 216.7 ms, base 540 ms) to the
    /// 100 ms floor within 15 samples of 10 ms (each takes 1/8 of the
    /// excess off: 206.7 × 0.875^15 < 31).
    #[test]
    fn the_learned_timeout_comes_back_down_within_15_samples_after_the_queue_drains() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, 10_000);
        let mut t = 1_000;
        let mut seq = 0u16;
        for _ in 0..10 {
            learn(&mut channel, &mut t, seq, 4_000, rtt_ms);
            seq += 1;
        }
        assert_eq!(base_rto_ms(&channel, rtt_ms), 540, "at the cap");
        let mut samples = 0;
        while base_rto_ms(&channel, rtt_ms) > 100 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
                .unwrap();
            assert!(channel.mark_delivered_attempt(seq, 1, t, t + 10, rtt_ms));
            seq += 1;
            t += 11;
            samples += 1;
            assert!(samples <= 15, "still {} ms", base_rto_ms(&channel, rtt_ms));
        }
        assert!(
            samples >= 10,
            "came down in {samples}: faster than the estimator"
        );
    }

    /// +ciris (leviculum#113, RFC 3522 / RFC 5682): a proof of an EARLIER
    /// attempt shows the later retransmissions were spurious: the window is
    /// RESTORED to what it was at the first send (review 6 finding 2), where
    /// a proof of the latest attempt is one ordinary success.
    #[test]
    fn a_spurious_retransmission_restores_the_window_it_cost() {
        let rtt_ms = 10;
        let mut windows = Vec::new();
        for attempt in [1u8, 4] {
            let mut channel = Channel::new();
            channel.seed_srtt(rtt_ms);
            channel.set_window_bounds_for_test(30, 16, 48);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, 1_000, rtt_ms)
                .unwrap();
            let mut sent = [0u64; 5];
            sent[1] = 1_000;
            for slot in sent.iter_mut().skip(2) {
                let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
                let _ = channel.poll(t, rtt_ms);
                *slot = t;
            }
            let shrunk = channel.window();
            assert!(channel.mark_delivered_attempt(
                0,
                attempt,
                sent[usize::from(attempt)],
                sent[4] + 5,
                rtt_ms
            ));
            windows.push((shrunk, channel.window()));
        }
        let (shrunk, after_original) = windows[0];
        let (_, after_latest) = windows[1];
        assert_eq!(shrunk, 27, "three retransmissions, three decrements");
        assert_eq!(after_latest, shrunk + 1, "the latest attempt: one success");
        assert_eq!(
            after_original, 30,
            "the original: restored to the send's 30"
        );
    }

    /// +ciris (leviculum#113, RACK while held, RFC 8985): a really lost
    /// message on a clear path. M1's frame is dropped, M2 (sent 10 ms
    /// later) is proved 5 ms after its send: a transmission sent after M1
    /// was proved, so once that proof's RTT plus the reorder window (a
    /// quarter of the RTT, at least 20 ms) has passed since M1's send, M1
    /// is lost and resent at once, at 1025 ms, not at its timer (100 ms on
    /// this 10 ms path). The timer wakes for it, too.
    #[test]
    fn a_lost_message_is_resent_within_the_reorder_window() {
        let rtt_ms = 10;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 1_000, rtt_ms)
            .unwrap();
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![2] }, MDU, 1_010, rtt_ms)
            .unwrap();
        assert!(channel.mark_delivered_attempt(1, 1, 1_010, 1_015, rtt_ms));
        // The proof is evidence the peer is alive.
        let actions = channel.poll_with_inbound(1_024, rtt_ms, Some(1_015), bound);
        assert!(actions.is_empty(), "not yet: {actions:?}");
        assert_eq!(channel.next_retransmit_due_ms(rtt_ms), Some(1_025));
        let actions = channel.poll_with_inbound(1_025, rtt_ms, Some(1_015), bound);
        assert!(
            matches!(
                &actions[..],
                [ChannelAction::Retransmit {
                    sequence: 0,
                    tries: 2,
                    ..
                }]
            ),
            "{actions:?}"
        );
        // Resent once: not again until something sent after the resend is
        // proved.
        let actions = channel.poll_with_inbound(1_060, rtt_ms, Some(1_015), bound);
        assert!(actions.is_empty(), "{actions:?}");
    }

    /// +ciris (RACK while held, head-of-line): a peer that dies mid-queue
    /// is found once the queue it left behind should have drained, not at
    /// the stale bound. M0 (sent 900) is proved at 1400, 500 ms: the peer
    /// was alive then, so M1 (sent 1000, the oldest now) is held to its
    /// bound. The peer is silent from there. M2 (sent 2000) has nothing
    /// after its send; behind M1 it is exempt only while M1 is not overdue
    /// (2 x 500 ms after M1's send: 2000). So M2 is torn down at its own
    /// cold ladder, exactly when a channel that never queued would tear it,
    /// not at M1's bound (11 s).
    #[test]
    fn a_peer_that_dies_mid_queue_is_found_at_the_cold_ladder_not_the_bound() {
        let rtt_ms = 10;
        let bound = 10_000;
        let fresh = || {
            let mut channel = Channel::new();
            channel.seed_srtt(rtt_ms);
            let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
            channel
        };
        let mut channel = fresh();
        for (t, data) in [(900, 0u8), (1_000, 1)] {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![data] }, MDU, t, rtt_ms)
                .unwrap();
        }
        assert!(channel.mark_delivered_attempt(0, 1, 900, 1_400, rtt_ms));
        let evidence = Some(1_400);
        let _ = channel.poll_with_inbound(1_400, rtt_ms, evidence, bound);
        // M1's timer runs (queued, not resent) until M2 is sent at 2000.
        let mut t;
        loop {
            t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            if t >= 2_000 {
                break;
            }
            let _ = channel.poll_with_inbound(t, rtt_ms, evidence, bound);
        }
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![2] }, MDU, 2_000, rtt_ms)
            .unwrap();
        let torn_at = loop {
            let t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            assert!(t < 1_000 + bound, "held to M1's bound");
            let actions = channel.poll_with_inbound(t, rtt_ms, evidence, bound);
            if actions.contains(&ChannelAction::TearDownLink) {
                break t;
            }
        };
        // M2's own cold ladder: its five waits at today's first-try SRTT
        // (M0's 500 ms sample), with M2's queue term (queue_len 2).
        let srtt = channel.srtt_ms() as u64;
        let cold: u64 = (1..=5u8)
            .map(|k| calculate_timeout(k, srtt, 2, channel.window()))
            .sum();
        assert!(cold < 3_000, "cold ladder {cold} ms");
        // (Each wait is computed at its own poll from the window then: the
        // sum agrees to the rounding of five integer waits.)
        let took = torn_at - 2_000;
        assert!(
            took.abs_diff(cold) <= 5,
            "M2 torn {took} ms after its send; its cold ladder is {cold} ms"
        );
    }

    /// +ciris (re-review 8 R4): RACK breaks ties in send time by sequence
    /// order. M0 and M1 go out in the same millisecond; M0 is lost and M1
    /// proved: M0 is lost once the reorder window passes (strict `<` on the
    /// send time alone never showed it).
    #[test]
    fn rack_breaks_a_same_millisecond_tie_by_sequence_order() {
        let rtt_ms = 10;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
        for data in [0u8, 1] {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![data] }, MDU, 1_000, rtt_ms)
                .unwrap();
        }
        assert!(channel.mark_delivered_attempt(1, 1, 1_000, 1_005, rtt_ms));
        let actions = channel.poll_with_inbound(1_025, rtt_ms, Some(1_005), bound);
        assert!(
            matches!(
                &actions[..],
                [ChannelAction::Retransmit { sequence: 0, .. }]
            ),
            "{actions:?}"
        );
    }

    /// +ciris (re-review 8 R1): a lost tail message right after a queue
    /// drained, so RACK's last RTT is a queued one (15 s). M0's original is
    /// proved at 15 s (after one resend: the learned estimate takes it, the
    /// first-try one does not); M1, sent at 15010 and lost, is the oldest
    /// out: it is resent at its own timer (100 ms on this 10 ms path), not
    /// at a probe timeout of 2 x 15 s, past the 10 s bound.
    #[test]
    fn a_lost_tail_after_a_drained_queue_is_resent_at_its_own_timer() {
        let rtt_ms = 10;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
        channel
            .send(&TestMessage { data: vec![0] }, MDU, 0, rtt_ms)
            .unwrap();
        let due = channel.next_retransmit_due_ms(rtt_ms).unwrap();
        let _ = channel.poll(due, rtt_ms);
        assert!(channel.mark_delivered_attempt(0, 1, 0, 15_000, rtt_ms));
        assert_eq!(channel.srtt_ms(), 10.0);
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, 15_010, rtt_ms)
            .unwrap();
        let due = channel.next_retransmit_due_ms(rtt_ms).unwrap();
        assert!(due <= 15_010 + 150, "its own timer, due at {due}");
        let actions = channel.poll_with_inbound(due, rtt_ms, Some(15_000), bound);
        assert!(
            matches!(
                &actions[..],
                [ChannelAction::Retransmit { sequence: 1, .. }]
            ),
            "{actions:?}"
        );
    }

    /// +ciris (re-review 8 R1): an expired frame's MSG_EXPIRED marker goes
    /// out while the peer is shown alive, even queued behind an older
    /// message, so a receiver waiting on that sequence is released.
    #[test]
    fn an_expiry_marker_is_sent_while_the_peer_is_shown_alive() {
        let rtt_ms = 10;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let _ = channel.poll_with_inbound(0, rtt_ms, None, bound);
        channel
            .send(&TestMessage { data: vec![0] }, MDU, 1_000, rtt_ms)
            .unwrap();
        channel.set_pacing_for_test(0, 0);
        channel
            .send_raw_with_deadline(0x0001, &[7], MDU, 1_010, rtt_ms, 1_050)
            .unwrap();
        let mut sent_marker = false;
        let mut t = 1_010;
        while t < 3_000 && !sent_marker {
            t = channel
                .next_retransmit_due_ms(rtt_ms)
                .unwrap()
                .min(t + 10)
                .max(t + 1);
            for action in channel.poll_with_inbound(t, rtt_ms, Some(t), bound) {
                if let ChannelAction::Retransmit {
                    sequence: 1, data, ..
                } = action
                {
                    let envelope = Envelope::unpack(&data).unwrap();
                    assert_eq!(envelope.msgtype, timed::MSG_EXPIRED);
                    sent_marker = true;
                }
            }
        }
        assert!(sent_marker, "the marker never went out");
    }

    /// Deliver one fresh message proved `sample` ms after its send.
    fn prove_one(channel: &mut Channel, t: &mut u64, seq: u16, sample: u64, rtt_ms: u64) {
        channel.set_pacing_for_test(channel.pacing_interval_ms(), 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, *t, rtt_ms)
            .unwrap();
        assert!(channel.mark_delivered_attempt(seq, 1, *t, *t + sample, rtt_ms));
        *t += sample + 1;
    }

    /// +ciris (post-drain pacing): a queue episode, then the drain. Ten
    /// first-try proofs 2 s late (the queue's delay, carried into the
    /// first-try SRTT), then proofs at the path's 10 ms again: pacing is
    /// at its floor, min_rtt x 1.25 over the window, after the FIRST fast
    /// proof (it was at the floor all along: the path's floor never held
    /// the queue). Before, pacing was SRTT over the window, seconds per
    /// message, and came down 1/8 of the excess per proof.
    #[test]
    fn pacing_is_back_at_the_floor_as_soon_as_the_queue_drains() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        let mut seq = 0u16;
        prove_one(&mut channel, &mut t, seq, 10, rtt_ms);
        seq += 1;
        for _ in 0..10 {
            prove_one(&mut channel, &mut t, seq, 2_000, rtt_ms);
            seq += 1;
        }
        assert!(channel.srtt_ms() > 1_000.0, "the queue reached SRTT");
        prove_one(&mut channel, &mut t, seq, 10, rtt_ms);
        let floor = (12 / channel.window() as u64).max(1);
        assert_eq!(
            channel.pacing_interval_ms(),
            floor,
            "pacing at min_rtt x 1.25 / window"
        );
    }

    /// +ciris (post-drain pacing): a link that took ONE queued first-try
    /// sample (2 s) is not throttled afterwards: pacing stays at the floor.
    /// Before, SRTT 0.875 x 10 + 0.125 x 2000 = 258 ms paced it at 258 ms
    /// over the window.
    #[test]
    fn one_queued_sample_does_not_throttle_a_link() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, 10, rtt_ms);
        prove_one(&mut channel, &mut t, 1, 2_000, rtt_ms);
        let floor = (12 / channel.window() as u64).max(1);
        assert_eq!(channel.pacing_interval_ms(), floor);
    }

    /// +ciris: a path that slows tenfold with no interface move. Proofs
    /// every 10 s, first at 10 ms, then at 100 ms: the old floor is kept for
    /// at least one epoch (120 s), so a shorter queue cannot pass for a
    /// slower path, and is gone within two: 240 s here, 25 proofs (the rule's
    /// own bound at any rate is two epochs of at least 8 samples). A lifetime
    /// minimum paced the link off 10 ms for good.
    #[test]
    fn a_path_that_slows_is_followed_within_two_epochs() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let epoch = crate::constants::CHANNEL_RTT_FLOOR_EPOCH_MS;
        let mut seq = 0u16;
        let mut prove_at = |channel: &mut Channel, at: u64, sample: u64| {
            let mut t = at;
            prove_one(channel, &mut t, seq, sample, rtt_ms);
            seq += 1;
        };
        for i in 0..3u64 {
            prove_at(&mut channel, 1_000 + i * 10_000, 10);
        }
        let slow_from = 31_000;
        let mut proofs = 0u64;
        while channel.min_rtt_ms() == Some(10) {
            prove_at(&mut channel, slow_from + proofs * 10_000, 100);
            proofs += 1;
            assert!(proofs <= 25, "still the old floor after {proofs} proofs");
        }
        let took = (proofs - 1) * 10_000;
        assert_eq!(channel.min_rtt_ms(), Some(100));
        assert!(took >= epoch - 30_000, "dropped after {took} ms");
        assert!(took <= 2 * epoch, "followed after {took} ms");
        assert_eq!(
            channel.pacing_interval_ms(),
            (125 / channel.window() as u64).max(1)
        );
    }

    /// +ciris: a queue does not raise the floor, and one longer than an
    /// epoch cannot leave it raised. Two-second proofs every second for
    /// 119 s: the floor stays 10 ms. Kept up for 400 s they do raise it (by
    /// then nothing distinguishes them from a slow path), and the first
    /// 10 ms proof after the drain brings the floor, the pacing interval and
    /// the next send back at once.
    #[test]
    fn a_queue_shorter_than_an_epoch_never_raises_the_floor_and_a_drain_restores_it() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut seq = 0u16;
        let mut prove_at = |channel: &mut Channel, at: u64, sample: u64| {
            let mut t = at;
            prove_one(channel, &mut t, seq, sample, rtt_ms);
            seq += 1;
        };
        for i in 0..20u64 {
            prove_at(&mut channel, 1_000 + i * 7_000, 10);
        }
        let queue_from = 141_000;
        for i in 0..119u64 {
            prove_at(&mut channel, queue_from + i * 1_000, 2_000);
            assert_eq!(channel.min_rtt_ms(), Some(10), "{i} s into the queue");
        }
        for i in 119..400u64 {
            prove_at(&mut channel, queue_from + i * 1_000, 2_000);
        }
        assert_eq!(channel.min_rtt_ms(), Some(2_000), "a 400 s queue raises it");
        let now = queue_from + 403_000;
        prove_at(&mut channel, now, 10);
        assert_eq!(channel.min_rtt_ms(), Some(10), "one fast proof");
        let floor = (12 / channel.window() as u64).max(1);
        assert_eq!(channel.pacing_interval_ms(), floor);
        assert!(channel.next_send_at_ms() <= now + 10 + floor);
    }

    /// +ciris (review 9 D1): a link whose FIRST sample comes out of a queue
    /// (handshake 10 ms, first proof 3 s late) paces off the handshake RTT,
    /// not off the queue: 12 ms over the window, a 40 ms back-off cap.
    /// Before, 3750 ms over the window and a 12 s cap.
    #[test]
    fn a_first_sample_out_of_a_queue_is_not_the_floor() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, 3_000, rtt_ms);
        let paced = (12 / channel.window() as u64).max(1);
        assert_eq!(channel.pacing_interval_ms(), paced);
        assert_eq!(channel.pacing_cap_ms(rtt_ms), 40);
        assert_eq!(channel.min_rtt_ms(), Some(3_000), "what was measured");
    }

    /// +ciris (review 9 D1 after a move): a link moves mid-media; every
    /// sample of its new path comes out of a queue for 100 s. Pacing does
    /// not take the queue as its floor. A path that IS that slow is followed
    /// once its first epoch is full (120 s and 8 samples).
    #[test]
    fn a_move_mid_media_does_not_take_the_queue_as_its_floor() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        let mut seq = 0u16;
        prove_one(&mut channel, &mut t, seq, 10, rtt_ms);
        seq += 1;
        // The old path's queue is in SRTT, and not in the pacing after the
        // move, before any sample of the new path.
        for _ in 0..6 {
            prove_one(&mut channel, &mut t, seq, 3_000, rtt_ms);
            seq += 1;
        }
        assert!(channel.srtt_ms() > 1_000.0);
        channel.set_pacing_for_test(40, t + 60_000);
        channel.path_changed(rtt_ms);
        let paced = (12 / channel.window() as u64).max(1);
        assert_eq!(channel.pacing_interval_ms(), paced, "at the move");
        assert!(channel.next_send_at_ms() <= t + paced, "at the move");
        let moved = t;
        while t < moved + 100_000 {
            prove_one(&mut channel, &mut t, seq, 3_000, rtt_ms);
            seq += 1;
            let paced = (12 / channel.window() as u64).max(1);
            assert_eq!(channel.pacing_interval_ms(), paced, "at {t} ms");
        }
        while t < moved + 130_000 {
            prove_one(&mut channel, &mut t, seq, 3_000, rtt_ms);
            seq += 1;
        }
        let followed = (3_750 / channel.window() as u64).max(1);
        assert_eq!(
            channel.pacing_interval_ms(),
            followed,
            "a slow path is followed"
        );
    }

    /// +ciris (review 9 D1 after a move): a link whose first path only ever
    /// gave it queue samples moves; what it measured there is not a bound on
    /// the new path either.
    #[test]
    fn a_queue_measured_before_a_move_does_not_bound_the_path_after_it() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, 3_000, rtt_ms);
        channel.path_changed(rtt_ms);
        prove_one(&mut channel, &mut t, 1, 2_000, rtt_ms);
        let paced = (12 / channel.window() as u64).max(1);
        assert_eq!(channel.pacing_interval_ms(), paced);
        assert_eq!(channel.pacing_cap_ms(rtt_ms), 40);
    }

    /// +ciris (review 9 D7, upgrade): relay (150 ms) to direct (5 ms). Four
    /// messages are in flight on the relay when the link moves; one sent on
    /// the direct path is proved 5 ms later, and the relay delivers the four
    /// proofs at 150 ms, as a real relay does. They were not lost: nothing is
    /// resent, through their own timers (RACK by the direct path's 5 ms
    /// judged them all lost 37 ms after their send). Review 10 D8: before,
    /// this test never delivered the relay's proofs and asserted no resend
    /// and "a wake ... for no loss" until their own timers, which is false of
    /// a network: a relay message unproved after the relay's RTT and the
    /// reorder window is lost (the boundary is
    /// `an_upgrade_judges_unproved_relay_messages_by_the_relays_rtt`).
    #[test]
    fn an_upgrade_to_a_faster_path_does_not_resend_what_is_in_flight() {
        let rtt_ms = 150;
        let relay = 150;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, relay, rtt_ms);
        channel.set_window_bounds_for_test(8, 2, 48);
        for _ in 0..4 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
                .unwrap();
        }
        channel.path_changed(rtt_ms);
        let sent = t + 10;
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, sent, rtt_ms)
            .unwrap();
        assert!(channel.mark_delivered_attempt(5, 1, sent, sent + 5, rtt_ms));
        // Their earliest own timer: the cold first wait (the 5 ms proof is a
        // first-try sample, so SRTT is 131 ms).
        let own_timer = t + calculate_timeout(1, channel.srtt_ms() as u64, 0, 1);
        assert!(own_timer > t + 300);
        let mut evidence = sent + 5;
        let mut delivered = false;
        for at in (sent + 5..own_timer).step_by(5) {
            if !delivered && at >= t + relay {
                for seq in 1..=4 {
                    assert!(channel.mark_delivered_attempt(seq, 1, t, t + relay, rtt_ms));
                }
                evidence = t + relay;
                delivered = true;
            }
            let actions = channel.poll_with_inbound(at, rtt_ms, Some(evidence), bound);
            assert!(actions.is_empty(), "at {at}: {actions:?}");
            if let Some(wake) = channel.next_retransmit_due_ms(rtt_ms) {
                assert!(wake > t + relay, "a wake at {wake} before the relay's RTT");
            }
        }
        assert!(delivered && channel.tx_ring.is_empty());
        // The late relay proofs measured neither the floor nor RACK.
        assert_eq!(channel.min_rtt_ms(), Some(5));
        assert_eq!(channel.rack.map(|(_, rtt, _)| rtt), Some(5));
    }

    /// +ciris (review 10 D8, the upgrade's boundary): the same move, but the
    /// relay's four proofs never come. RACK judges them by the relay's RTT
    /// kept at the move, not the direct path's: no resend and no loss wake
    /// before their send + 150 ms + the reorder window (not at about 37 ms,
    /// the D7 bug), and at that point all four are resent together, once
    /// (not left to their own timers one by one, the D8 bug).
    #[test]
    fn an_upgrade_judges_unproved_relay_messages_by_the_relays_rtt() {
        let rtt_ms = 150;
        let relay = 150;
        let bound = 10_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, relay, rtt_ms);
        channel.set_window_bounds_for_test(8, 2, 48);
        for _ in 0..4 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
                .unwrap();
        }
        channel.path_changed(rtt_ms);
        let sent = t + 10;
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, sent, rtt_ms)
            .unwrap();
        assert!(channel.mark_delivered_attempt(5, 1, sent, sent + 5, rtt_ms));
        let own_timer = t + calculate_timeout(1, channel.srtt_ms() as u64, 0, 1);
        let reo = channel.reorder_window_ms(rtt_ms);
        let lost_at = t + relay + reo;
        assert!(
            lost_at > t + 5 + reo,
            "judged by the relay's RTT, not the direct one's"
        );
        assert!(lost_at < own_timer, "before their own timers");
        let mut resent: Vec<(u16, u64)> = Vec::new();
        for at in sent + 5..own_timer {
            for action in channel.poll_with_inbound(at, rtt_ms, Some(sent + 5), bound) {
                match action {
                    ChannelAction::Retransmit { sequence, .. } => resent.push((sequence, at)),
                    other => panic!("at {at}: {other:?}"),
                }
            }
            if at < lost_at {
                assert!(resent.is_empty(), "resent at {at}, before {lost_at}");
                let wake = channel.next_retransmit_due_ms(rtt_ms).unwrap();
                assert!(wake >= lost_at, "a wake at {wake}, before {lost_at}");
            }
        }
        assert_eq!(
            resent,
            (1..=4).map(|seq| (seq, lost_at)).collect::<Vec<_>>(),
            "all four resent together at {lost_at}, once"
        );
    }

    /// +ciris (review 9 D7, fallback): direct (5 ms) to relay (handshake
    /// 150 ms). The first message sent on the relay is not overdue at 10 ms
    /// (2 x the direct RTT) but at 300 ms (2 x the handshake's), until a
    /// relay proof measures the path.
    #[test]
    fn a_fallback_to_a_slower_path_does_not_collapse_the_overdue_point() {
        let rtt_ms = 150;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, 5, rtt_ms);
        // One more on the direct path, proved only after the move: its 5 ms
        // is the old path's and measures nothing here.
        let direct = t;
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, direct, rtt_ms)
            .unwrap();
        channel.path_changed(rtt_ms);
        t += 1;
        channel.set_pacing_for_test(0, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
            .unwrap();
        assert!(channel.mark_delivered_attempt(1, 1, direct, direct + 5, rtt_ms));
        assert_eq!(channel.overdue_at_ms(rtt_ms), t + 300);
        // SRTT (131 ms) is still partly the left path's: the cap is the
        // handshake's 150 ms.
        assert!(channel.srtt_ms() < 150.0);
        assert_eq!(channel.pacing_cap_ms(rtt_ms), 150);
    }

    /// +ciris (review 10 D8, fallback with loss): a window of five is out on
    /// a 5 ms direct path when that path dies (nothing sent on it is
    /// delivered or proved); 1 s later the link falls back to a 150 ms relay
    /// that works, and the peer answers the fallback's keepalive nudge over
    /// it. The oldest's resend is proved on the relay, and RACK then
    /// judges the rest lost by the old path's RTT: they go out together, not
    /// one per held wait, and the live link is not torn at first + B.
    #[test]
    fn a_window_lost_on_a_dead_direct_path_is_recovered_together_on_the_relay() {
        let rtt_ms = 150; // the handshake: the link was made on the relay
        let direct = 5;
        let relay = 150;
        let bound = 10_000; // the fast tier's stale bound B
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        channel.set_window_bounds_for_test(8, 2, 48);
        let mut t = 1_000;
        let mut seq = 0u16;
        for _ in 0..8 {
            prove_one(&mut channel, &mut t, seq, direct, rtt_ms);
            seq += 1;
        }
        let mut evidence = t - 1;
        let first = t;
        for _ in 0..5 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, first, rtt_ms)
                .unwrap();
        }
        let lost: Vec<u16> = (seq..seq + 5).collect();
        let moved = first + 1_000;
        let mut has_moved = false;
        // Relay transmissions in flight: (sequence, attempt, sent).
        let mut in_flight: Vec<(u16, u8, u64)> = Vec::new();
        let mut resent_at: alloc::collections::BTreeMap<u16, u64> = Default::default();
        let mut first_proof: Option<u64> = None;
        let mut reo = 0;
        let mut now = first;
        while !channel.tx_ring.is_empty() {
            assert!(now < first + bound, "still undelivered at {now} ms");
            if !has_moved && now >= moved {
                channel.path_changed(rtt_ms);
                has_moved = true;
            }
            if has_moved && now >= moved + relay {
                // The peer's answer to the fallback's keepalive nudge.
                evidence = evidence.max(moved + relay);
            }
            in_flight.retain(|&(s, attempt, sent)| {
                if sent + relay > now {
                    return true;
                }
                channel.mark_delivered_attempt(s, attempt, sent, sent + relay, rtt_ms);
                evidence = evidence.max(sent + relay);
                if first_proof.is_none() {
                    first_proof = Some(sent + relay);
                    reo = channel.reorder_window_ms(rtt_ms);
                }
                false
            });
            for action in channel.poll_with_inbound(now, rtt_ms, Some(evidence), bound) {
                match action {
                    ChannelAction::Retransmit {
                        sequence, tries, ..
                    } => {
                        // On the dead direct path nothing arrives.
                        if has_moved {
                            in_flight.push((sequence, tries, now));
                            resent_at.entry(sequence).or_insert(now);
                        }
                    }
                    ChannelAction::TearDownLink => {
                        panic!("a live link on a working relay torn at {now} ms")
                    }
                    ChannelAction::Expired { .. } => {}
                }
            }
            let next = [
                channel.next_retransmit_due_ms(rtt_ms),
                in_flight.iter().map(|&(_, _, sent)| sent + relay).min(),
                Some(moved),
                Some(moved + relay),
            ]
            .into_iter()
            .flatten()
            .filter(|&at| at > now)
            .min();
            now = next.unwrap_or(now + 1);
        }
        let first_proof = first_proof.expect("a relay proof");
        // The rule: a message sent before the move is lost at
        // sent + max(relay RTT, direct RTT) + reorder window once a later
        // transmission is proved; theirs went out at `first`, long before,
        // so all are due at the first relay proof. Allow one relay RTT and
        // the reorder window on top (one held wait each was the defect).
        let latest = first_proof + relay + reo;
        for s in &lost {
            let at = resent_at.get(s).copied();
            assert!(
                at.is_some_and(|at| at <= latest),
                "seq {s} resent at {at:?}, not by {latest} (first relay proof {first_proof})"
            );
        }
        assert!(
            now <= latest + relay,
            "all delivered by {now} ms, not {} ms",
            latest + relay
        );
        assert!(now < first + bound / 2, "{now} ms is near first + B");
    }

    /// +ciris (post-drain pacing): the congestion response still works. On
    /// a clear 1 s path with real loss (nothing proved, no evidence: the
    /// cold ladder) the window drops, and the multiplicative decrease
    /// stretches the pacing interval PAST what the smaller window alone
    /// gives, to its cap of one SRTT and no further (4 x the floor, 4000 ms,
    /// is the looser limit here; `a_first_sample_out_of_a_queue_is_not_the_floor`
    /// has the case where it is the tighter one).
    #[test]
    fn under_loss_pacing_still_backs_off_to_its_cap_and_the_window_drops() {
        let rtt_ms = 1_000;
        let run = |messages: usize| {
            let mut channel = Channel::new();
            channel.seed_srtt(rtt_ms);
            let mut t = 1_000;
            let mut seq = 0;
            // The window opens to the tier's 5.
            while channel.window() < 5 {
                prove_one(&mut channel, &mut t, seq, 1_000, rtt_ms);
                seq += 1;
            }
            for _ in 0..messages {
                channel.set_pacing_for_test(channel.pacing_interval_ms(), 0);
                channel
                    .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
                    .unwrap();
            }
            let mut peak = 0;
            let mut window_alone = 0;
            let mut due = t;
            while channel.tx_ring.iter().any(|e| e.tries < 4) {
                // One message: at its own timer. Several: once all are due,
                // so they are lost together.
                due = if messages == 1 {
                    channel.next_retransmit_due_ms(rtt_ms).unwrap()
                } else {
                    due + 100_000
                };
                let actions = channel.poll(due, rtt_ms);
                assert!(matches!(&actions[0], ChannelAction::Retransmit { .. }));
                peak = peak.max(channel.pacing_interval_ms());
                window_alone = window_alone.max(1_250 / channel.window() as u64);
            }
            assert!(channel.window() < 5, "the window dropped");
            (peak, window_alone)
        };
        let (peak, window_alone) = run(1);
        assert!(
            peak > window_alone,
            "{peak} ms is the smaller window alone ({window_alone} ms), no decrease"
        );
        let (peak, _) = run(5);
        assert_eq!(peak, 1_000, "five losses at once: the cap");
    }

    /// +ciris: at window 1 the base interval (1.25 floors) is over the cap
    /// (one SRTT on a clear path): a loss never paces the link FASTER than
    /// the base.
    #[test]
    fn at_window_one_a_back_off_never_goes_below_the_base_interval() {
        let rtt_ms = 2_000;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        let mut t = 1_000;
        prove_one(&mut channel, &mut t, 0, 2_000, rtt_ms);
        channel.set_window_bounds_for_test(1, 1, 1);
        channel.set_pacing_for_test(2_500, 0);
        channel
            .send(&TestMessage { data: vec![1] }, MDU, t, rtt_ms)
            .unwrap();
        while channel.tx_ring[0].tries < 4 {
            let due = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let _ = channel.poll(due, rtt_ms);
            assert_eq!(channel.window(), 1, "the very slow tier");
            assert_eq!(channel.pacing_interval_ms(), 2_500);
        }
    }

    /// +ciris (re-review 7 N1): the onset case. 48 messages sent at window
    /// 48 on the fast tier; the queue builds, every one times out and the
    /// decrements take the window to its floor of 16 (M1's own first
    /// timeout applied one of them; its later ones, at the floor, none).
    /// The first late proof of M1's original gives back only M1's own: the
    /// window rises by 1, to 17, not to the 48 it had when M1 was sent,
    /// while the queue still holds every retransmission.
    #[test]
    fn one_late_proof_gives_back_only_its_own_messages_decrements() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        channel.update_window_for_rtt(rtt_ms);
        channel.set_window_bounds_for_test(48, 16, 48);
        for i in 0..48u64 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, 1_000 + i, rtt_ms)
                .unwrap();
        }
        assert!(channel.tx_ring.iter().all(|e| e.window_at_send == 48));
        let mut t = 1_000;
        while channel.tx_ring.iter().any(|e| e.tries < 4) {
            t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let _ = channel.poll_with_inbound(t, rtt_ms, None, 60_000);
        }
        assert_eq!(channel.window(), 16, "the floor");
        let own: u8 = channel.tx_ring[0].applied_decrements.iter().sum();
        assert_eq!(own, 1, "M1 applied one decrement, its later ones none");
        assert!(channel.mark_delivered_attempt(0, 1, 1_000, t + 1, rtt_ms));
        assert_eq!(channel.window(), 17, "16 + M1's own one, not 48");
    }

    /// +ciris (leviculum#113, review 6 finding 2): at the window floor the
    /// decrements stopped, so there is nothing to give back: after a storm
    /// of spurious retransmissions and their late proofs the window is no
    /// wider than it was when the messages were first sent. (Before, each
    /// proof credited one step per spurious try: 16 -> 48 on the fast tier.)
    #[test]
    fn late_proofs_after_a_storm_never_open_the_window_past_its_value_at_send() {
        let rtt_ms = 10;
        let mut channel = Channel::new();
        channel.seed_srtt(rtt_ms);
        channel.set_window_bounds_for_test(16, 16, 48);
        let mut sent_at = Vec::new();
        for i in 0..16u64 {
            channel.set_pacing_for_test(0, 0);
            channel
                .send(&TestMessage { data: vec![1] }, MDU, 1_000 + i, rtt_ms)
                .unwrap();
            sent_at.push(1_000 + i);
        }
        // Every one is retransmitted five times while it sits in the queue.
        let mut t = 1_000;
        // (No evidence: the cold ladder resends at each timeout, as a storm
        // without RACK's loss detection does.)
        while channel
            .tx_ring
            .iter()
            .any(|e| e.state == MessageState::Sent && e.tries < 5)
        {
            t = channel.next_retransmit_due_ms(rtt_ms).unwrap();
            let _ = channel.poll_with_inbound(t, rtt_ms, None, 60_000);
        }
        assert_eq!(channel.window(), 16, "the floor");
        // Then the originals drain and are proved, one after another.
        for (seq, at) in sent_at.iter().enumerate() {
            t += 1;
            assert!(channel.mark_delivered_attempt(seq as u16, 1, *at, t, rtt_ms));
            assert!(
                channel.window() <= 16,
                "after {} proofs the window is {}",
                seq + 1,
                channel.window()
            );
        }
    }

    #[test]
    fn test_first_retransmit_no_pacing_md() {
        // First retransmit (tries=1→2): window decreases but pacing does NOT
        // double. Second retransmit (tries=2→3): window decreases AND pacing
        // doubles.
        let mut channel = Channel::new();
        let rtt_ms = 1999u64; // slow RTT (below VERY_SLOW threshold) for manageable window
        let msg = TestMessage { data: vec![1] };

        channel.send(&msg, MDU, 0, rtt_ms).unwrap();

        // First retransmit
        let actions = channel.poll(100_000, rtt_ms);
        assert!(!actions.is_empty());
        assert!(matches!(
            &actions[0],
            ChannelAction::Retransmit { tries: 2, .. }
        ));

        // Pacing should be recalculate_pacing result only (no MD doubling)
        let pacing_after_first = channel.pacing_interval_ms();
        let base_pacing = rtt_ms / channel.window() as u64;
        assert_eq!(
            pacing_after_first, base_pacing,
            "first retransmit: pacing {} should equal base {} (no MD)",
            pacing_after_first, base_pacing
        );

        // Second retransmit
        let actions = channel.poll(200_000, rtt_ms);
        assert!(!actions.is_empty());
        assert!(matches!(
            &actions[0],
            ChannelAction::Retransmit { tries: 3, .. }
        ));

        // Now pacing SHOULD be doubled (MD kicks in for tries >= 2)
        assert!(
            channel.pacing_interval_ms() > base_pacing,
            "second retransmit: pacing {} should exceed base {} (MD applied)",
            channel.pacing_interval_ms(),
            base_pacing
        );
    }

    // T8: FAST Tier Guard
    #[test]
    fn test_fast_tier_guard_handshake_rtt_prevents_promotion() {
        // Guards the v0.5.19 fix: mark_delivered() calls adjust_window(true, rtt_ms)
        // where rtt_ms is the handshake RTT, not the SRTT. This prevents spurious
        // promotion to FAST tier when proof round-trips are fast but the link is slow.
        let mut channel = Channel::new();

        // Default window bounds: SLOW tier (min=2, max=5)
        assert_eq!(channel.window_max(), CHANNEL_WINDOW_MAX_SLOW);

        // Send a message at t=1000 with a slow handshake RTT (1200ms)
        let msg = TestMessage {
            data: vec![1, 2, 3],
        };
        channel.send(&msg, MDU, 1000, 1200).unwrap();

        // Deliver it: handshake RTT=1200ms, sample RTT=(1200-1000)=200ms
        channel.mark_delivered(0, 1200, 1200);

        // Window tier should remain SLOW because handshake RTT (1200ms) >= CHANNEL_RTT_MEDIUM_MS (750ms)
        assert_eq!(
            channel.window_max(),
            CHANNEL_WINDOW_MAX_SLOW,
            "window_max should stay SLOW (5) because handshake RTT 1200ms > 750ms threshold"
        );

        // SRTT should be ~200ms (fast), but that doesn't affect the tier
        assert!(
            (channel.srtt_ms() - 200.0).abs() < 1.0,
            "SRTT should be ~200ms from sample, got {}",
            channel.srtt_ms()
        );
    }

    // T9: Channel Edge Cases
    #[test]
    fn test_poll_empty_tx_ring() {
        let mut channel = Channel::new();
        // Poll on empty channel, should return no actions
        let actions = channel.poll(1000, 500);
        assert!(actions.is_empty());
    }

    #[test]
    fn test_poll_after_delivery_no_retransmit() {
        let mut channel = Channel::new();
        let msg = TestMessage { data: vec![1] };

        // Send a message, then mark it delivered
        channel.send(&msg, MDU, 1000, 100).unwrap();
        assert_eq!(channel.outstanding(), 1);
        channel.mark_delivered(0, 1100, 100);
        assert_eq!(channel.outstanding(), 0);

        // Poll should return no actions (tx_ring is empty)
        let actions = channel.poll(100_000, 100);
        assert!(actions.is_empty());
    }

    #[test]
    fn test_window_floor_enforcement() {
        let mut channel = Channel::new();
        channel.set_window_bounds_for_test(3, 2, 5);

        // Decrement window: 3 → 2 (use rtt < 2000 to stay in SLOW tier)
        channel.adjust_window(false, 1999);
        assert_eq!(channel.window(), 2);

        // Decrement again: should stay at 2 (floor = window_min)
        channel.adjust_window(false, 1999);
        assert_eq!(channel.window(), 2, "window should not go below window_min");
    }

    #[test]
    fn test_adjust_window_increment_to_max() {
        let mut channel = Channel::new();
        channel.set_window_bounds_for_test(3, 2, 5);

        // Increment: 3 → 4 → 5 (use rtt < 2000 to stay in SLOW tier)
        channel.adjust_window(true, 1999);
        assert_eq!(channel.window(), 4);
        channel.adjust_window(true, 1999);
        assert_eq!(channel.window(), 5);

        // At max, should not go higher
        channel.adjust_window(true, 1999);
        assert_eq!(channel.window(), 5, "window should not exceed window_max");
    }

    #[test]
    fn test_pacing_uses_srtt_not_handshake_rtt() {
        // Handshake RTT is high (1200ms), but actual RTT is much faster (200ms).
        // After SRTT is measured, pacing should use SRTT, not handshake RTT.
        let mut channel = Channel::new();
        let handshake_rtt = 1200u64;

        // Send first message at t=1000
        let msg1 = TestMessage {
            data: vec![1, 2, 3],
        };
        channel.send(&msg1, MDU, 1000, handshake_rtt).unwrap();

        // Deliver at t=1200 → sample RTT = 200ms, SRTT = 200.0 (first sample)
        channel.mark_delivered(0, 1200, handshake_rtt);
        assert!(
            (channel.srtt_ms() - 200.0).abs() < 1.0,
            "SRTT should be ~200ms"
        );

        // Send and deliver a second message to trigger adjust_window + recalculate_pacing
        let msg2 = TestMessage {
            data: vec![4, 5, 6],
        };
        channel.send(&msg2, MDU, 1300, handshake_rtt).unwrap();
        channel.mark_delivered(1, 1500, handshake_rtt);

        // SRTT should still be ~200ms (second sample also 200ms)
        let srtt = channel.srtt_ms() as u64;
        assert!(
            (180..=220).contains(&srtt),
            "SRTT should be ~200ms, got {}",
            srtt
        );

        // Pacing should be based on the measured path (+ciris: its floor,
        // min_rtt 200 ms x 1.25), NOT handshake RTT (1200ms)
        let floor = channel.min_rtt_ms().unwrap();
        let expected_pacing = (floor + floor / 4) / channel.window() as u64;
        let srtt = floor + floor / 4;
        assert_eq!(
            channel.pacing_interval_ms(),
            expected_pacing,
            "pacing should be floor x 1.25 / window = {}/{} = {}, got {}",
            srtt,
            channel.window(),
            expected_pacing,
            channel.pacing_interval_ms()
        );

        // Specifically: pacing must NOT be based on handshake RTT
        let handshake_pacing = handshake_rtt / channel.window() as u64;
        assert!(
            channel.pacing_interval_ms() < handshake_pacing,
            "pacing {} should be less than handshake-based pacing {}",
            channel.pacing_interval_ms(),
            handshake_pacing
        );
    }

    // Deferred Proof Tests
    #[test]
    fn test_receive_buffered_no_proof() {
        let mut channel = Channel::new();

        // Send seq 1 (skip 0), out of order
        let env1 = Envelope::new(0x0001, 1, vec![42]);
        let result = channel.receive(&env1.pack(), [1u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::Buffered));
        // next_rx_sequence unchanged
        assert_eq!(channel.next_rx_sequence(), 0);
    }

    #[test]
    fn test_receive_in_order_delivered_outcome() {
        let mut channel = Channel::new();

        let env0 = Envelope::new(0x0001, 0, vec![10, 20]);
        let result = channel.receive(&env0.pack(), [0u8; 32]);
        match result.unwrap() {
            ReceiveOutcome::Delivered(env) => {
                assert_eq!(env.sequence, 0);
                assert_eq!(env.data, vec![10, 20]);
            }
            other => panic!("expected Delivered, got {:?}", other),
        }
        assert_eq!(channel.next_rx_sequence(), 1);
    }

    #[test]
    fn test_receive_already_delivered_reprove() {
        let mut channel = Channel::new();

        // Deliver seq 0
        let env0 = Envelope::new(0x0001, 0, vec![1]);
        let result = channel.receive(&env0.pack(), [0u8; 32]);
        assert!(matches!(result, Ok(ReceiveOutcome::Delivered(_))));

        // Send seq 0 again, already delivered, should re-prove
        let env0_dup = Envelope::new(0x0001, 0, vec![1]);
        let result = channel.receive(&env0_dup.pack(), [0u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::AlreadyDelivered));
    }

    #[test]
    fn test_receive_duplicate_buffered() {
        let mut channel = Channel::new();

        // Buffer seq 2 (out of order)
        let env2 = Envelope::new(0x0001, 2, vec![42]);
        let result = channel.receive(&env2.pack(), [2u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::Buffered));

        // Send seq 2 again, duplicate of buffered
        let env2_dup = Envelope::new(0x0001, 2, vec![42]);
        let result = channel.receive(&env2_dup.pack(), [22u8; 32]);
        assert_eq!(result, Ok(ReceiveOutcome::DuplicateBuffered));
    }

    /// 748: `receive_held` keeps even the next expected envelope in the ring,
    /// without advancing the sequence, and the drain hands it over in order
    /// once there is room.
    #[test]
    fn test_receive_held_keeps_the_in_order_envelope_for_the_drain() {
        let mut channel = Channel::new();
        let env0 = Envelope::new(0x0001, 0, vec![0]);
        let env1 = Envelope::new(0x0001, 1, vec![1]);

        assert_eq!(
            channel.receive_held(&env0.pack(), [0u8; 32]),
            Ok(ReceiveOutcome::Buffered)
        );
        assert_eq!(
            channel.next_rx_sequence(),
            0,
            "a held envelope is not consumed"
        );
        assert_eq!(
            channel.receive_held(&env0.pack(), [0u8; 32]),
            Ok(ReceiveOutcome::DuplicateBuffered)
        );
        assert_eq!(
            channel.receive_held(&env1.pack(), [1u8; 32]),
            Ok(ReceiveOutcome::Buffered)
        );

        assert!(channel.drain_received_limit(0).is_empty());
        let drained = channel.drain_received_limit(1);
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.sequence, 0);
        let drained = channel.drain_received();
        assert_eq!(drained.len(), 1);
        assert_eq!(drained[0].0.sequence, 1);
        assert_eq!(channel.next_rx_sequence(), 2);

        // Once drained, a retransmit is a duplicate of a delivered message.
        assert_eq!(
            channel.receive_held(&env0.pack(), [0u8; 32]),
            Ok(ReceiveOutcome::AlreadyDelivered)
        );
    }

    #[test]
    fn test_drain_returns_proof_hashes() {
        let mut channel = Channel::new();

        // Buffer seq 1, 2, 3 with distinct proof hashes
        let hash1 = [1u8; 32];
        let hash2 = [2u8; 32];
        let hash3 = [3u8; 32];
        let env1 = Envelope::new(0x0001, 1, vec![10]);
        let env2 = Envelope::new(0x0001, 2, vec![20]);
        let env3 = Envelope::new(0x0001, 3, vec![30]);
        assert_eq!(
            channel.receive(&env1.pack(), hash1),
            Ok(ReceiveOutcome::Buffered)
        );
        assert_eq!(
            channel.receive(&env2.pack(), hash2),
            Ok(ReceiveOutcome::Buffered)
        );
        assert_eq!(
            channel.receive(&env3.pack(), hash3),
            Ok(ReceiveOutcome::Buffered)
        );

        // Deliver seq 0 to unblock the drain
        let env0 = Envelope::new(0x0001, 0, vec![0]);
        assert!(matches!(
            channel.receive(&env0.pack(), [0u8; 32]),
            Ok(ReceiveOutcome::Delivered(_))
        ));

        // Drain returns 3 entries with correct proof hashes
        let drained = channel.drain_received();
        assert_eq!(drained.len(), 3);
        assert_eq!(drained[0].0.sequence, 1);
        assert_eq!(drained[0].1, hash1);
        assert_eq!(drained[1].0.sequence, 2);
        assert_eq!(drained[1].1, hash2);
        assert_eq!(drained[2].0.sequence, 3);
        assert_eq!(drained[2].1, hash3);
        assert_eq!(channel.next_rx_sequence(), 4);
    }

    #[test]
    fn test_retransmit_fires_for_unproved() {
        // Sender sends seq 0 and 1. Only seq 0 gets proved (mark_delivered).
        // After timeout, poll() should retransmit seq 1.
        let mut channel = Channel::new();
        let msg0 = TestMessage { data: vec![0] };
        let msg1 = TestMessage { data: vec![1] };

        channel.send(&msg0, MDU, 1000, 100).unwrap();
        channel.send(&msg1, MDU, 1000, 100).unwrap();
        assert_eq!(channel.outstanding(), 2);

        // Prove seq 0 only
        assert!(channel.mark_delivered(0, 1100, 100));
        assert_eq!(channel.outstanding(), 1);

        // Advance well past timeout for seq 1
        let actions = channel.poll(10000, 100);
        assert!(
            actions
                .iter()
                .any(|a| matches!(a, ChannelAction::Retransmit { sequence: 1, .. })),
            "expected retransmit for seq 1, got {:?}",
            actions
        );
    }
}

// leviculum#70, declared last so the fork moves no cited line.
mod free_drain;

// +ciris (leviculum#94): frames with a deadline, declared last so the fork
// moves no line an upstream citation points at.
pub mod timed;

impl Channel {
    /// [`Self::send_system_raw`] for a frame worth sending only until
    /// `deadline_ms` (+ciris, leviculum#94): past it, an unconfirmed frame is
    /// retransmitted as [`timed::MSG_EXPIRED`], never as itself.
    pub(crate) fn send_raw_with_deadline(
        &mut self,
        msgtype: u16,
        data: &[u8],
        link_mdu: usize,
        now_ms: u64,
        rtt_ms: u64,
        deadline_ms: u64,
    ) -> Result<Vec<u8>, ChannelError> {
        let packed = self.send_raw(msgtype, data, link_mdu, now_ms, rtt_ms)?;
        if let Some(out) = self.tx_ring.back_mut() {
            out.deadline_ms = Some(deadline_ms);
        }
        Ok(packed)
    }

    /// Swap every unconfirmed frame past its deadline for an expired marker
    /// under the same sequence number, so the stream stays whole and the
    /// stale frame is never sent again.
    fn expire_due(&mut self, now_ms: u64) -> Vec<ChannelAction> {
        let mut actions = Vec::new();
        for out in &mut self.tx_ring {
            if out.deadline_ms.is_some_and(|d| now_ms >= d) {
                out.deadline_ms = None;
                let sequence = out.envelope.sequence;
                if let Some(marker) = Envelope::try_new(timed::MSG_EXPIRED, sequence, Vec::new()) {
                    out.envelope = marker;
                    out.marker_unsent = true;
                    actions.push(ChannelAction::Expired { sequence });
                }
            }
        }
        actions
    }

    /// When the next frame's deadline falls, if any frame has one.
    pub fn next_deadline_ms(&self) -> Option<u64> {
        self.tx_ring.iter().filter_map(|o| o.deadline_ms).min()
    }
}

// +ciris: the per-message delivery proof, declared last so the fork moves no
// line an upstream citation points at.
impl Channel {
    /// The sequence of the oldest envelope still awaiting its delivery
    /// proof, or `None` when every envelope sent has been proved.
    ///
    /// The tx ring is send-ordered: envelopes join only at the back
    /// ([`Self::send`] and its variants), a proof removes its envelope in
    /// place ([`Self::mark_delivered`]), and a retransmit or an expiry
    /// rewrites an envelope where it stands under the same sequence. So the
    /// front is the oldest unproved send, and every sequence sent before it
    /// has been proved delivered.
    pub fn oldest_unacked_sequence(&self) -> Option<u16> {
        self.tx_ring.front().map(|o| o.envelope.sequence)
    }

    /// +ciris (leviculum#113): the message sent as `sequence` still awaits
    /// its proof.
    pub(crate) fn is_out(&self, sequence: u16) -> bool {
        let mut out = self.tx_ring.iter();
        out.any(|o| o.envelope.sequence == sequence)
    }

    /// +ciris (leviculum#113): the proof of a transmission sent at `sent_ms`
    /// is still worth waiting for, whatever became of its own message: it went
    /// over a path the link has left, and a message first sent less than a
    /// receipt's life later is still out. That one may be behind it in the
    /// same queue, and then this proof is what shows that the queue moves.
    pub(crate) fn may_show_the_queue(&self, sent_ms: u64) -> bool {
        let soon = sent_ms.saturating_add(crate::constants::DATA_RECEIPT_TIMEOUT_MS);
        let mut out = self.tx_ring.iter();
        !self.on_this_path(sent_ms)
            && out.any(|o| o.state == MessageState::Sent && o.first_sent_ms < soon)
    }
}

// Which lap a frame belongs to (+ciris, leviculum#118).
mod lap;
pub(super) use lap::{sequence_of, HALF_A_LAP};

// +ciris (leviculum#119, leviculum#113): the channel against a modelled
// network, declared last so the fork moves no line an upstream citation
// points at.
#[cfg(test)]
mod loss_tests;
#[cfg(test)]
mod path_move_tests;
#[cfg(test)]
mod sim;
#[cfg(test)]
mod uplink_queue_tests;
