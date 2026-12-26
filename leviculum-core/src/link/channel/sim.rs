//! The real [`Channel`] against a modelled network (tests only; +ciris,
//! leviculum#119, leviculum#113).
//!
//! [`Sim`] is what `NodeCore` does around a channel and nothing else: it
//! polls when [`Channel::next_retransmit_due_ms`] asks for it, keeps a receipt
//! per attempt (at most eight, for 30 s and again while the message is out,
//! spent once another attempt confirmed it), and turns each proof into
//! evidence and an attempt-tagged confirmation. The far end is a second real
//! channel, so whether a message is delivered twice is for the code to say
//! that would deliver it. Only the network is made up: a test says what each
//! transmission meets.
//!
//! [`explore`] runs a scenario once per sequence of the choices it can make,
//! so a test covers every combination of losses, delays and moves it allows,
//! not only the one its author thought of.

use super::*;
use crate::constants::{DATA_RECEIPT_TIMEOUT_MS, MDU};
use alloc::collections::BTreeMap;
use alloc::string::String;

/// `node::link_management::RECEIPT_ATTEMPTS_MAX`.
const RECEIPT_ATTEMPTS_MAX: usize = 8;

struct Payload;

impl Message for Payload {
    const MSGTYPE: u16 = 0x0101;
    fn pack(&self) -> Vec<u8> {
        alloc::vec![1]
    }
    fn unpack(_: &[u8]) -> Result<Self, ChannelError> {
        Ok(Self)
    }
}

/// What becomes of a transmission.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Fate {
    Lost,
    /// Its proof is back this long after it was sent (or right behind the
    /// one before it: a path does not reorder).
    Proved(u64),
}

/// What a transmission sent at the given time meets.
pub(super) type Network<'a> = &'a mut dyn FnMut(u64) -> Fate;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(super) enum Event {
    Send {
        at: u64,
        seq: u16,
    },
    /// `timer`: its own timer had run out; else RACK judged it lost.
    Resend {
        at: u64,
        seq: u16,
        timer: bool,
    },
    Proof {
        at: u64,
        seq: u16,
        attempt: u8,
    },
    Move {
        at: u64,
    },
    Torn {
        at: u64,
    },
}

struct Receipt {
    seq: u16,
    /// 1 = the first send.
    attempt: u8,
    sent_ms: u64,
    data: Vec<u8>,
    proof_at: Option<u64>,
    spent_at: Option<u64>,
}

pub(super) struct Sim {
    pub(super) channel: Channel,
    peer: Channel,
    handshake_ms: u64,
    bound_ms: u64,
    pub(super) now: u64,
    receipts: Vec<Receipt>,
    /// When the path's last proof so far arrives.
    busy_until: u64,
    pub(super) evidence: Option<u64>,
    pub(super) log: Vec<Event>,
    /// How often the peer's channel handed over each sequence.
    pub(super) delivered: BTreeMap<u16, usize>,
    pub(super) torn_at: Option<u64>,
    /// The node polls every channel whenever ANY of its timers fires: every
    /// this many ms, or only when this channel asks. Nothing may depend on it.
    pub(super) tick_ms: Option<u64>,
    /// The peer's own traffic: evidence every this many ms, until then.
    pub(super) peer_every_ms: Option<u64>,
    pub(super) peer_until: u64,
}

impl Sim {
    /// A link whose handshake took `handshake_ms`, with the stale bound
    /// `bound_ms`, its window open, at time 1000.
    pub(super) fn new(handshake_ms: u64, bound_ms: u64) -> Self {
        let mut channel = Channel::new();
        channel.seed_srtt(handshake_ms);
        channel.update_window_for_rtt(handshake_ms);
        channel.window = channel.window_max;
        let _ = channel.poll_with_inbound(1_000, handshake_ms, None, bound_ms);
        Self {
            channel,
            peer: Channel::new(),
            handshake_ms,
            bound_ms,
            now: 1_000,
            receipts: Vec::new(),
            busy_until: 0,
            evidence: None,
            log: Vec::new(),
            delivered: BTreeMap::new(),
            torn_at: None,
            tick_ms: None,
            peer_every_ms: None,
            peer_until: u64::MAX,
        }
    }

    /// Send one message now, paced by the scenario alone.
    pub(super) fn send(&mut self, network: Network) -> u16 {
        let seq = self.channel.next_tx_sequence();
        self.channel.set_pacing_for_test(0, 0);
        let data = self
            .channel
            .send(&Payload, MDU, self.now, self.handshake_ms)
            .expect("the window has room");
        self.log.push(Event::Send { at: self.now, seq });
        self.transmit(seq, 1, data, network);
        seq
    }

    /// `ReceiptTracker::register_attempt`, and the network's answer.
    fn transmit(&mut self, seq: u16, attempt: u8, data: Vec<u8>, network: Network) {
        let proof_at = match network(self.now) {
            Fate::Lost => None,
            Fate::Proved(after) => {
                self.busy_until = self.busy_until.max(self.now + after);
                Some(self.busy_until)
            }
        };
        let mut unspent = (0..self.receipts.len())
            .filter(|&i| self.receipts[i].seq == seq && self.receipts[i].spent_at.is_none());
        if unspent.clone().count() >= RECEIPT_ATTEMPTS_MAX {
            // Never the original, the likeliest to arrive.
            let second = unspent.nth(1).expect("more than one");
            self.receipts.remove(second);
        }
        self.receipts.push(Receipt {
            seq,
            attempt,
            sent_ms: self.now,
            data,
            proof_at,
            spent_at: None,
        });
    }

    /// One message proved `rtt` later with no poll in between: what the path
    /// has shown before the scenario starts.
    pub(super) fn measure(&mut self, rtt: u64) {
        self.send(&mut |_| Fate::Proved(rtt));
        self.now += rtt;
        self.take_proofs();
        self.now += 1;
    }

    /// `Link::set_attached_interface`: the channel is told, not polled.
    pub(super) fn move_path(&mut self) {
        self.channel.path_changed(self.handshake_ms);
        self.busy_until = 0;
        self.log.push(Event::Move { at: self.now });
        self.now += 1;
    }

    /// The path stops working, with everything that is on it.
    pub(super) fn lose_what_is_on_its_way(&mut self) {
        for receipt in &mut self.receipts {
            receipt.proof_at = None;
        }
    }

    fn poll(&mut self, network: Network) {
        let cold = self.channel.effective_rtt_ms(self.handshake_ms);
        let learned = self.channel.effective_learned_rtt_ms(self.handshake_ms);
        let due = |e: &&OutboundEnvelope| {
            let due = self.channel.retransmit_due_ms(e, cold, learned);
            due.is_some_and(|due| due <= self.now)
        };
        let ring = self.channel.tx_ring.iter().filter(due);
        let timers: Vec<u16> = ring.map(|e| e.envelope.sequence).collect();
        for action in self.channel.poll_with_inbound(
            self.now,
            self.handshake_ms,
            self.evidence,
            self.bound_ms,
        ) {
            match action {
                ChannelAction::Retransmit {
                    sequence: seq,
                    data,
                    tries,
                } => {
                    self.log.push(Event::Resend {
                        at: self.now,
                        seq,
                        timer: timers.contains(&seq),
                    });
                    self.transmit(seq, tries, data, network);
                }
                ChannelAction::TearDownLink => {
                    self.log.push(Event::Torn { at: self.now });
                    self.torn_at = Some(self.now);
                }
                ChannelAction::Expired { .. } => {}
            }
        }
    }

    /// The peer's own traffic until `at`. It wakes nobody.
    fn hear(&mut self, at: u64) {
        let last = |every| at.min(self.peer_until) / every * every;
        self.evidence = self.evidence.max(self.peer_every_ms.map(last));
    }

    fn next_proof(&self) -> Option<u64> {
        self.receipts.iter().filter_map(|r| r.proof_at).min()
    }

    /// `NodeCore::handle_data_proof` for every proof due by now, in the order
    /// they arrive.
    fn take_proofs(&mut self) {
        while let Some(at) = self.next_proof().filter(|at| *at <= self.now) {
            let i = self.receipts.iter().position(|r| r.proof_at == Some(at));
            let receipt = self.receipts.remove(i.expect("just found"));
            let Receipt {
                seq,
                attempt,
                sent_ms,
                ..
            } = receipt;
            // The frame reached the peer on the way.
            if let Ok(ReceiveOutcome::Delivered(e)) = self.peer.receive(&receipt.data, [0; 32]) {
                *self.delivered.entry(e.sequence).or_default() += 1;
            }
            for (e, _) in self.peer.drain_received() {
                *self.delivered.entry(e.sequence).or_default() += 1;
            }
            let out_until = receipt.spent_at.unwrap_or(at);
            let renewed = (out_until - sent_ms) / DATA_RECEIPT_TIMEOUT_MS;
            if at >= sent_ms + (renewed + 1) * DATA_RECEIPT_TIMEOUT_MS
                && !self.channel.may_show_the_queue(sent_ms)
            {
                continue; // its receipt expired: the proof matches nothing
            }
            self.log.push(Event::Proof {
                at: self.now,
                seq,
                attempt,
            });
            self.evidence = Some(self.now);
            if receipt.spent_at.is_some() {
                self.channel
                    .note_proved_transmission(seq, sent_ms, self.now);
            } else {
                self.channel.mark_delivered_attempt(
                    seq,
                    attempt,
                    sent_ms,
                    self.now,
                    self.handshake_ms,
                );
                for other in self.receipts.iter_mut().filter(|r| r.seq == seq) {
                    other.spent_at.get_or_insert(self.now);
                }
            }
        }
    }

    /// Let the clock run to `until`, or to the teardown, or until nothing is
    /// left to happen. A proof only changes what the channel knows, as in the
    /// node, so a wake the channel fails to ask for is a resend that comes
    /// late here. Panics on a wake it asks for in vain: the driver would come
    /// back every millisecond.
    pub(super) fn run_until(&mut self, until: u64, network: Network) {
        while self.torn_at.is_none() && !(self.all_proved() && self.next_proof().is_none()) {
            let tick = self.tick_ms.map(|n| (self.now / n + 1) * n);
            let wake = self.channel.next_retransmit_due_ms(self.handshake_ms);
            let proof = self.next_proof();
            let next = [wake, proof, tick].into_iter().flatten().min();
            let Some(at) = next.map(|at| at.max(self.now)).filter(|at| *at <= until) else {
                break;
            };
            self.now = at;
            self.hear(at);
            if proof.is_some_and(|p| p <= at) {
                self.take_proofs();
                continue;
            }
            self.poll(network);
            let again = self.channel.next_retransmit_due_ms(self.handshake_ms);
            assert!(
                self.torn_at.is_some() || again.is_none_or(|again| again > at),
                "idle wake: polled at {at}, and asked for {again:?} again\n{}",
                self.story()
            );
        }
        if self.torn_at.is_none() {
            self.now = until;
            self.hear(until);
        }
    }

    pub(super) fn all_proved(&self) -> bool {
        self.channel.outstanding() == 0
    }

    /// When the message was first sent, and first proved.
    pub(super) fn span(&self, seq: u16) -> (u64, Option<u64>) {
        let sent = self.log.iter().find_map(|e| match e {
            Event::Send { at, seq: s } if *s == seq => Some(*at),
            _ => None,
        });
        let proved = self.log.iter().find_map(|e| match e {
            Event::Proof { at, seq: s, .. } if *s == seq => Some(*at),
            _ => None,
        });
        (sent.expect("a message this sim sent"), proved)
    }

    /// When RACK, not its own timer, had `seq` resent.
    pub(super) fn judged_lost(&self, seq: u16) -> Vec<u64> {
        let judged = |e: &Event| match e {
            Event::Resend {
                at,
                seq: s,
                timer: false,
            } if *s == seq => Some(*at),
            _ => None,
        };
        self.log.iter().filter_map(judged).collect()
    }

    /// The log, for a failure's message.
    pub(super) fn story(&self) -> String {
        use core::fmt::Write;
        let mut out = String::new();
        for event in &self.log {
            let _ = writeln!(out, "  {event:?}");
        }
        out
    }
}

/// The choices of one run of a scenario.
pub(super) struct Choices {
    script: Vec<(usize, usize)>,
    at: usize,
}

impl Choices {
    pub(super) fn of<T: Copy>(&mut self, options: &[T]) -> T {
        if self.at == self.script.len() {
            self.script.push((0, options.len()));
        }
        let (pick, _) = self.script[self.at];
        self.at += 1;
        options[pick]
    }
}

/// Run `scenario` once for every sequence of choices it can make, and say how
/// many runs that took.
pub(super) fn explore(mut scenario: impl FnMut(&mut Choices)) -> usize {
    let mut script = Vec::new();
    let mut runs = 0;
    loop {
        let mut choices = Choices { script, at: 0 };
        scenario(&mut choices);
        runs += 1;
        script = choices.script;
        // The last choice with an option left takes it.
        while script.last().is_some_and(|(pick, of)| pick + 1 == *of) {
            script.pop();
        }
        match script.last_mut() {
            Some((pick, _)) => *pick += 1,
            None => return runs,
        }
    }
}
