//! Which lap of its sequence numbers a Channel frame belongs to (+ciris,
//! leviculum#118).
//!
//! An envelope carries 16 bits of its message's number, so message 65,536 + n
//! looks like message n. A frame of the lap before, recorded on the way or
//! only late, decrypts for as long as the link lives, and [`Channel`] on its
//! own takes it for the new message.
//!
//! Each frame therefore says its message's whole number, where every link
//! packet says what it is (`link/label.rs`), and the receiver refuses one that
//! is half a lap or more behind the message it expects next, whatever its 16
//! bits look like. A peer that does not know of this says nothing: from it a
//! frame can still be replayed one lap later.

use super::{Channel, CHANNEL_SEQ_MODULUS};

/// A frame this far behind the next expected message was delivered long ago;
/// one less far behind is told by its 16 bits.
pub(in crate::link) const HALF_A_LAP: u64 = CHANNEL_SEQ_MODULUS as u64 / 2;

/// The 16 bits of its message's number that a packed `envelope` carries.
pub(in crate::link) fn sequence_of(envelope: &[u8]) -> Option<u16> {
    Some(u16::from_be_bytes(*envelope.get(2..)?.first_chunk()?))
}

impl Channel {
    /// How many messages this end has sent on the link.
    pub(in crate::link) fn sent(&self) -> u64 {
        self.tx_laps * u64::from(CHANNEL_SEQ_MODULUS) + u64::from(self.next_tx_sequence)
    }

    /// The whole number of the message in a packed `envelope`, counted from 0:
    /// of the latest one sent with its 16 bits.
    pub(in crate::link) fn number_of(&self, envelope: &[u8]) -> Option<u64> {
        let sequence = sequence_of(envelope)?;
        // From 1 for the last one sent to a whole lap.
        let ago = self.next_tx_sequence.wrapping_sub(sequence).wrapping_sub(1);
        self.sent().checked_sub(u64::from(ago) + 1)
    }

    /// The whole number of the peer's message expected next. Asked for every
    /// frame that says a number: between two of them it moves by far less than
    /// a lap, so its 16 bits are enough to follow it.
    pub(in crate::link) fn expected(&mut self) -> u64 {
        let moved = self.next_rx_sequence.wrapping_sub(self.rx_number as u16);
        self.rx_number += u64::from(moved);
        self.rx_number
    }

    /// The messages that wait and for which nothing is missing any more, by the
    /// 16 bits and the hash of the packet that brought each.
    pub(in crate::link) fn in_order(&self) -> impl Iterator<Item = (u16, [u8; 32])> + '_ {
        let waiting = self.rx_ring.iter().map_while(Option::as_ref);
        waiting.map(|(envelope, hash)| (envelope.sequence, *hash))
    }

    /// Give up messages that wait for one before them, as if they had not come.
    pub(in crate::link) fn forget_kept(&mut self, sequences: &[u16]) {
        for sequence in sequences {
            let ahead = usize::from(sequence.wrapping_sub(self.next_rx_sequence));
            if let Some(slot) = self.rx_ring.get_mut(ahead) {
                *slot = None;
            }
        }
        while self.rx_ring.back().is_some_and(Option::is_none) {
            self.rx_ring.pop_back();
        }
    }

    /// As after `sent` messages this way and `came` the other.
    #[cfg(test)]
    pub(in crate::link) fn set_numbers_for_test(&mut self, sent: u64, came: u64) {
        self.next_tx_sequence = sent as u16;
        self.tx_laps = sent / u64::from(CHANNEL_SEQ_MODULUS);
        self.next_rx_sequence = came as u16;
        self.rx_number = came;
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::constants::CHANNEL_RX_RING_MAX;
    use crate::link::channel::{Envelope, ReceiveOutcome};
    use alloc::vec::Vec;

    const LAP: u64 = CHANNEL_SEQ_MODULUS as u64;

    /// Around the start, half a lap, and the first wraps.
    const POINTS: [u64; 12] = [
        0,
        1,
        600,
        LAP / 2 - 1,
        LAP / 2,
        LAP / 2 + 1,
        LAP - 1,
        LAP,
        LAP + 1,
        3 * LAP / 2 + 1,
        2 * LAP,
        2 * LAP + 7,
    ];

    fn envelope(number: u64) -> Vec<u8> {
        Envelope::new(1, number as u16, Vec::new()).pack()
    }

    /// Every message a link has carried, offered again at each of the points:
    /// not one is taken, and what the 16 bits still show is left to the
    /// channel, which proves it again. Every one that fits in the ring from
    /// there on is taken.
    #[test]
    fn a_message_is_taken_once_whatever_lap_it_is_from() {
        for expected in POINTS {
            let at = || {
                let mut channel = Channel::new();
                channel.set_numbers_for_test(0, expected);
                channel
            };
            let mut channel = at();
            for number in 0..expected {
                if number + HALF_A_LAP < channel.expected() {
                    assert!(expected - number > LAP / 2, "{number} is not proved again");
                    continue;
                }
                assert_eq!(
                    channel.receive(&envelope(number), [0; 32]),
                    Ok(ReceiveOutcome::AlreadyDelivered),
                    "{number} taken again with {expected} expected"
                );
            }
            for number in expected..expected + CHANNEL_RX_RING_MAX as u64 {
                let mut channel = at();
                assert!(number + HALF_A_LAP >= channel.expected());
                assert!(matches!(
                    channel.receive(&envelope(number), [0; 32]),
                    Ok(ReceiveOutcome::Delivered(_) | ReceiveOutcome::Buffered)
                ));
            }
        }
    }

    #[test]
    fn a_sequence_number_names_the_latest_message_sent_with_it() {
        for next in POINTS {
            let mut channel = Channel::new();
            channel.set_numbers_for_test(next, 0);
            assert_eq!(channel.sent(), next);
            for ago in 1..=LAP {
                assert_eq!(
                    channel.number_of(&envelope(next.wrapping_sub(ago))),
                    next.checked_sub(ago)
                );
            }
        }
        assert_eq!(Channel::new().number_of(&[0; 3]), None);
    }

    /// As if those had not come, and only those: the rest is handed on once they
    /// have. One that has been handed on already is nowhere to be found.
    #[test]
    fn what_is_forgotten_can_come_again() {
        const DUE: u16 = u16::MAX - 1;
        let envelope =
            |ahead: u16| Envelope::new(0x0101, DUE.wrapping_add(ahead), alloc::vec![7]).pack();
        let come = |channel: &mut Channel, ahead: u16| {
            let came = channel.receive(&envelope(ahead), [0; 32]);
            let handed_on = channel.drain_received().len();
            handed_on + usize::from(matches!(came, Ok(ReceiveOutcome::Delivered(_))))
        };
        let numbers = |ahead: &[u16]| -> Vec<u16> {
            let numbers = ahead.iter().map(|ahead| DUE.wrapping_add(*ahead));
            numbers.collect()
        };
        for (gone, handed_on) in [
            (&[][..], [5, 0, 0]),
            (&[2, 4], [2, 2, 1]),
            (&[4, 3], [3, 0, 0]),
            (&[1, 2, 3, 4], [1, 0, 0]),
            (&[2, 65_535, 300], [2, 3, 0]),
        ] {
            let mut channel = Channel::new();
            channel.set_numbers_for_test(0, DUE.into());
            for ahead in [2, 1, 4, 3] {
                assert_eq!(come(&mut channel, ahead), 0);
            }
            channel.forget_kept(&numbers(gone));
            assert_eq!(channel.rx_ring_is_empty(), gone.len() == 4);
            let came: Vec<_> = [0, 2, 4].map(|ahead| come(&mut channel, ahead)).into();
            assert_eq!(came, handed_on, "{gone:?}");
        }
    }
}
