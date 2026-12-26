//! Which lap of its sequence numbers a Channel frame belongs to (+ciris,
//! leviculum#118).
//!
//! An envelope carries 16 bits of its message's number, so message 65,536 + n
//! looks like message n. A frame of the lap before, recorded on the way or
//! only late, decrypts for as long as the link lives, and [`Channel`] on its
//! own takes it for the new message.
//!
//! Each frame therefore says its message's whole number, in the one place of
//! a link token that a receiver needs but does not read: the IV. The
//! reference draws those 16 bytes at random. A Channel frame's are the
//! encryption, under the link's AES key, of
//!
//! ```text
//! [random: 8 bytes][1 bit: sent by the initiator][number: 63 bits, big-endian]
//! ```
//!
//! - It costs no byte and nothing is negotiated: a peer that does not know of
//!   it (Python, leviculum before this) sees an IV like any other.
//! - CBC needs an IV nobody can predict. Encrypting a block that is never
//!   used twice is the first of the two ways to make one in NIST SP 800-38A,
//!   appendix C. Here the number differs, or for a resend the random half.
//! - The token's HMAC covers the IV: nobody without the key can change it.
//!
//! The receiver refuses a frame that says it is half a lap or more behind the
//! message it expects next, whatever its 16 bits look like, and one that it
//! sent itself, which decrypts because both ends use the same key. An IV that
//! does not open to a number is a random one, and its frame is taken as
//! before: from such a peer a frame can still be replayed one lap later.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use rand_core::CryptoRngCore;

use super::super::{Link, LinkError};
use super::{Channel, CHANNEL_SEQ_MODULUS};
use crate::constants::{AES_BLOCK_SIZE, TOKEN_HMAC_KEY_SIZE, TOKEN_KEY_SIZE};
use crate::crypto::encrypt_token;
use crate::packet::PacketContext;

/// Set in what an IV says when the link's initiator sent the frame.
const BY_INITIATOR: u64 = 1 << 63;

/// A frame this far behind the next expected message was delivered long ago;
/// one less far behind is told by its 16 bits.
const HALF_A_LAP: u64 = CHANNEL_SEQ_MODULUS as u64 / 2;

/// The 16-bit sequence number in a packed envelope.
fn sequence_of(envelope: &[u8]) -> Option<u16> {
    let bytes = envelope.get(2..4)?;
    Some(u16::from_be_bytes([bytes[0], bytes[1]]))
}

fn cipher(link_key: &[u8; TOKEN_KEY_SIZE]) -> aes::Aes256 {
    aes::Aes256::new(GenericArray::from_slice(&link_key[TOKEN_HMAC_KEY_SIZE..]))
}

impl Channel {
    /// The whole number of the latest message sent as `sequence`, counted
    /// from 0 on this link.
    fn number_sent(&self, sequence: u16) -> Option<u64> {
        let next = self.tx_laps * u64::from(CHANNEL_SEQ_MODULUS) + u64::from(self.next_tx_sequence);
        // From 1 for the last one sent to a whole lap.
        let ago = self.next_tx_sequence.wrapping_sub(sequence).wrapping_sub(1);
        next.checked_sub(u64::from(ago) + 1)
    }

    /// Whether the peer's message `number` is so far behind the one expected
    /// next that its 16 bits do not show it. Asked once per frame: a frame
    /// and what it lets out of the ring move the next one by far less than a
    /// lap, so its 16 bits are enough to follow it.
    fn is_of_an_earlier_lap(&mut self, number: u64) -> bool {
        let moved = self.next_rx_sequence.wrapping_sub(self.rx_number as u16);
        self.rx_number += u64::from(moved);
        number + HALF_A_LAP < self.rx_number
    }
}

impl Link {
    /// [`Link::encrypt`] for the payload of a packet with that context. A
    /// packed envelope of this link's channel says its message's whole number
    /// in the IV.
    pub(in crate::link) fn encrypt_payload(
        &self,
        context: PacketContext,
        payload: &[u8],
        output: &mut [u8],
        rng: &mut impl CryptoRngCore,
    ) -> Result<usize, LinkError> {
        let number = sequence_of(payload)
            .filter(|_| context == PacketContext::Channel)
            .and_then(|sequence| self.channel.as_ref()?.number_sent(sequence));
        let (Some(key), Some(number)) = (self.link_key, number) else {
            return self.encrypt(payload, output, rng);
        };
        let said = if self.initiator {
            number | BY_INITIATOR
        } else {
            number
        };
        let mut iv = [0u8; AES_BLOCK_SIZE];
        rng.fill_bytes(&mut iv);
        iv[8..].copy_from_slice(&said.to_be_bytes());
        cipher(&key).encrypt_block(GenericArray::from_mut_slice(&mut iv));
        encrypt_token(&key, &iv, payload, output).map_err(|_| LinkError::KeyExchangeFailed)
    }

    /// Whether the channel frame `token`, which decrypted to `envelope`, is
    /// one of an earlier lap or one this end sent itself. Authentic, but no
    /// message, and no sign that the peer is there.
    pub(crate) fn is_old_channel_frame(&mut self, token: &[u8], envelope: &[u8]) -> bool {
        let (Some(key), Some(channel), Some(sequence), Some(iv)) = (
            self.link_key,
            self.channel.as_mut(),
            sequence_of(envelope),
            token.first_chunk::<AES_BLOCK_SIZE>(),
        ) else {
            return false;
        };
        let mut opened = *iv;
        cipher(&key).decrypt_block(GenericArray::from_mut_slice(&mut opened));
        let said = opened[8..]
            .iter()
            .fold(0, |said, byte| said << 8 | u64::from(*byte));
        let number = said & !BY_INITIATOR;
        if number as u16 != sequence {
            return false;
        }
        if (said != number) == self.initiator {
            channel
                .number_sent(sequence)
                .is_some_and(|latest| number <= latest)
        } else {
            channel.is_of_an_earlier_lap(number)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::decrypt_token;
    use crate::link::channel::{Envelope, ReceiveOutcome};
    use crate::{constants::CHANNEL_RX_RING_MAX, DestinationHash};
    use alloc::vec::Vec;
    use rand_core::OsRng;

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
                channel.next_rx_sequence = expected as u16;
                channel.rx_number = expected;
                channel
            };
            let mut channel = at();
            for number in 0..expected {
                if channel.is_of_an_earlier_lap(number) {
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
                assert!(!channel.is_of_an_earlier_lap(number));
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
            channel.next_tx_sequence = next as u16;
            channel.tx_laps = next / LAP;
            for ago in 1..=LAP {
                assert_eq!(
                    channel.number_sent(next.wrapping_sub(ago) as u16),
                    next.checked_sub(ago)
                );
            }
        }
    }

    /// An IV that names another message than the envelope does is a random
    /// one: nothing follows from it.
    #[test]
    fn a_number_that_is_not_the_envelopes_says_nothing() {
        let mut link = Link::new_outgoing(DestinationHash::new([7; 16]), &mut OsRng);
        let key = [9; TOKEN_KEY_SIZE];
        link.set_link_key_for_test(key);
        link.ensure_channel(10).rx_number = 2 * LAP;
        for (number, old) in [
            (4u64, false),
            (5, true),
            (LAP + 5, true),
            (2 * LAP + 5, false),
        ] {
            let mut iv = GenericArray::default();
            iv[8..].copy_from_slice(&number.to_be_bytes());
            cipher(&key).encrypt_block(&mut iv);
            assert_eq!(
                link.is_old_channel_frame(&iv, &envelope(5)),
                old,
                "{number}"
            );
        }
    }

    /// The token has the length and the reading it had with a random IV, and
    /// no two frames of one message share an IV. No other packet says a
    /// number, whatever is in it.
    #[test]
    fn a_frame_reads_like_any_other_to_a_peer_that_does_not_ask() {
        let mut link = Link::new_outgoing(DestinationHash::new([7; 16]), &mut OsRng);
        let key = [9; TOKEN_KEY_SIZE];
        link.set_link_key_for_test(key);
        let channel = link.ensure_channel(10);
        channel.next_tx_sequence = 6;
        channel.tx_laps = 3;
        let sent = Envelope::new(1, 5, alloc::vec![7; 40]).pack();
        let said = |token: &[u8]| {
            let mut iv = GenericArray::clone_from_slice(&token[..AES_BLOCK_SIZE]);
            cipher(&key).decrypt_block(&mut iv);
            iv[8..].to_vec()
        };
        let number = (BY_INITIATOR | (3 * LAP + 5)).to_be_bytes();
        let mut tokens = [[0u8; 128]; 2];
        for token in &mut tokens {
            let len = link.encrypt_payload(PacketContext::Channel, &sent, token, &mut OsRng);
            assert_eq!(len, Ok(Link::encrypted_size(sent.len())));
            let mut read = [0u8; 128];
            let len = decrypt_token(&key, &token[..len.unwrap()], &mut read).unwrap();
            assert_eq!(read[..len], sent);
            assert_eq!(said(token), number);
        }
        assert_ne!(tokens[0][..AES_BLOCK_SIZE], tokens[1][..AES_BLOCK_SIZE]);

        let mut other = [0u8; 128];
        let len = link.encrypt_payload(PacketContext::None, &sent, &mut other, &mut OsRng);
        assert_eq!(len, Ok(Link::encrypted_size(sent.len())));
        assert_ne!(said(&other), number);
    }
}
