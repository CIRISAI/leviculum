//! What a link packet says about itself (+ciris).
//!
//! A link token proves that one of the link's two ends sealed it, and no
//! more: both ends use one key, and what kind of packet it is stands outside.
//! Whoever passes packets on (a relay, a peer on a shared medium, anybody who
//! can replay) can therefore hand a node its own packet as the peer's, or
//! either end's as another kind: a Channel message as a datagram, say, which
//! goes straight to the application.
//!
//! So a packet says who sealed it and as what, in the one place of a token
//! that a receiver needs but does not read: the IV. The reference draws those
//! 16 bytes at random. Here they are the encryption, under the link's AES key,
//! of
//!
//! ```text
//! [random: 8 bytes][1 bit: sealed by the initiator][63 bits: as what]
//! ```
//!
//! The last is a Channel message's whole number (`channel/lap.rs`), or for any
//! other packet 2^62 plus its context byte times 2^48. A resource is one token
//! cut into parts, and says so in the first: that may be the only one, and then
//! it opens like any packet.
//!
//! - It costs no byte and nothing is negotiated. To a peer that does not know
//!   of it (Python, upstream) it is an IV like any other, and what such a
//!   peer's opens to is noise. That says something by chance once in 2^46
//!   packets or less often, and then one packet is lost.
//! - CBC needs an IV nobody can predict. Encrypting a block that is never used
//!   twice is the first of the two ways to make one in NIST SP 800-38A,
//!   appendix C.
//! - The token's HMAC covers the IV: nobody without the key can change it.

use rand_core::CryptoRngCore;

use super::channel::HALF_A_LAP;
use super::host_key::Under;
use super::{Link, LinkError};
use crate::constants::{AES256_KEY_SIZE, AES_BLOCK_SIZE, TOKEN_KEY_SIZE};
use crate::crypto::{encrypt_token, Aes256Dec, Aes256Enc};
use crate::packet::PacketContext;

/// The random half of the block an IV is made of.
pub(crate) const RANDOM: usize = 8;

const BY_INITIATOR: u64 = 1 << 63;
/// Set for all but a Channel message.
const OTHER: u64 = 1 << 62;

/// A packet of the link says who sealed it and as what.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct Label {
    pub(crate) by_initiator: bool,
    pub(crate) what: What,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum What {
    /// The Channel message of that number. Noise reads as one too, but not as
    /// one of a number the link has got to.
    Message(u64),
    /// A packet with that context byte.
    Other(u8),
}

impl Label {
    pub(crate) fn to_bytes(self) -> [u8; 8] {
        let what = match self.what {
            What::Message(number) => number,
            What::Other(context) => OTHER | u64::from(context) << 48,
        };
        let by = if self.by_initiator { BY_INITIATOR } else { 0 };
        (by | what).to_be_bytes()
    }

    /// What a block that an IV opened to says. `None`: noise.
    pub(crate) fn of(block: &[u8; AES_BLOCK_SIZE]) -> Option<Self> {
        let said = u64::from_be_bytes(*block.last_chunk()?);
        let what = said & !BY_INITIATOR;
        let context = (what >> 48) as u8;
        Some(Self {
            by_initiator: said != what,
            what: if what & OTHER == 0 {
                What::Message(what)
            } else if what == OTHER | u64::from(context) << 48 {
                What::Other(context)
            } else {
                return None;
            },
        })
    }

    /// An IV that says this, for a token under that key.
    pub(crate) fn iv(
        self,
        link_key: &[u8; TOKEN_KEY_SIZE],
        rng: &mut impl CryptoRngCore,
    ) -> [u8; AES_BLOCK_SIZE] {
        let mut iv = [0u8; AES_BLOCK_SIZE];
        rng.fill_bytes(&mut iv[..RANDOM]);
        iv[RANDOM..].copy_from_slice(&self.to_bytes());
        Aes256Enc::new(aes_key(link_key)).block(&mut iv);
        iv
    }
}

fn aes_key(link_key: &[u8; TOKEN_KEY_SIZE]) -> &[u8; AES256_KEY_SIZE] {
    link_key.last_chunk().expect("half of the key")
}

impl Link {
    /// [`Link::encrypt`] for the payload of a packet with that context, which
    /// the token then says. Of a packed envelope of this link's channel it
    /// says the message's whole number.
    pub(super) fn encrypt_payload(
        &self,
        context: PacketContext,
        payload: &[u8],
        output: &mut [u8],
        rng: &mut impl CryptoRngCore,
    ) -> Result<usize, LinkError> {
        let key = self.token_key().ok_or(LinkError::InvalidState)?;
        self.encrypt_payload_under(&key, context, payload, output, rng)
    }

    /// [`Self::encrypt_payload`] under that of the link's keys.
    pub(super) fn encrypt_payload_under(
        &self,
        key: &[u8; TOKEN_KEY_SIZE],
        context: PacketContext,
        payload: &[u8],
        output: &mut [u8],
        rng: &mut impl CryptoRngCore,
    ) -> Result<usize, LinkError> {
        let channel = self.channel.as_ref();
        let number = channel
            .filter(|_| context == PacketContext::Channel)
            .and_then(|channel| channel.number_of(payload));
        let label = Label {
            by_initiator: self.initiator,
            what: number.map_or(What::Other(context.to_byte()), What::Message),
        };
        let iv = label.iv(key, rng);
        encrypt_token(key, &iv, payload, output).map_err(|_| LinkError::KeyExchangeFailed)
    }

    /// Whether a packet says that it is not one the peer sent, not of this
    /// kind, or a Channel message of an earlier lap. Such a packet is no word
    /// from the peer and no sign that it is there. Whether it is authentic is
    /// not asked: one with another IV than it was sealed with opens nowhere.
    #[cfg(test)]
    pub(crate) fn is_out_of_place(&mut self, context: PacketContext, token: &[u8]) -> bool {
        self.is_out_of_place_under(self.key_of(context, token), context, token)
    }

    /// [`Self::is_out_of_place`] for a token that is `under` that key.
    pub(crate) fn is_out_of_place_under(
        &mut self,
        under: Under,
        context: PacketContext,
        token: &[u8],
    ) -> bool {
        let key = self.token_key_at(under);
        let (Some(key), Some(iv)) = (key, token.first_chunk::<AES_BLOCK_SIZE>()) else {
            return false;
        };
        if context == PacketContext::Resource {
            // A piece of a token, which the transfer it is for knows by its hash.
            return false;
        }
        let mut block = *iv;
        Aes256Dec::new(aes_key(&key)).block(&mut block);
        let Some(label) = Label::of(&block) else {
            return false;
        };
        let own = label.by_initiator == self.initiator;
        match label.what {
            What::Other(said) => own || said != context.to_byte(),
            What::Message(number) => {
                let channel = self.channel.as_mut();
                let (sent, expected) = channel.map_or((0, 0), |c| (c.sent(), c.expected()));
                let late = number + HALF_A_LAP < expected;
                let current = number < expected + HALF_A_LAP;
                own && number < sent
                    || !own && (late || current && context != PacketContext::Channel)
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::crypto::decrypt_token;
    use crate::link::channel::Envelope;
    use crate::DestinationHash;
    use alloc::vec::Vec;
    use rand_core::{OsRng, RngCore};

    const KEY: [u8; TOKEN_KEY_SIZE] = [9; TOKEN_KEY_SIZE];
    const LAP: u64 = 2 * HALF_A_LAP;

    /// An end of a link on which `sent` messages went and `came` arrived.
    fn end(initiator: bool, sent: u64, came: u64) -> Link {
        let mut link = Link::new_outgoing(DestinationHash::new([7; 16]), &mut OsRng);
        link.initiator = initiator;
        link.set_link_key_for_test(KEY);
        link.ensure_channel(10).set_numbers_for_test(sent, came);
        link
    }

    /// An IV of the block `[random][said]`.
    fn iv(said: u64) -> [u8; AES_BLOCK_SIZE] {
        let mut iv = [0x5A; AES_BLOCK_SIZE];
        iv[RANDOM..].copy_from_slice(&said.to_be_bytes());
        Aes256Enc::new(aes_key(&KEY)).block(&mut iv);
        iv
    }

    /// Every context byte there is, sealed by either end and shown to either:
    /// only the peer's under its own context is in its place.
    #[test]
    fn a_packet_is_in_its_place_only_as_what_the_peer_sent() {
        let kinds: Vec<_> = (0..=u8::MAX).map(PacketContext::from_byte).collect();
        for initiator in [true, false] {
            let (own, mut peer) = (end(initiator, 5, 5), end(!initiator, 5, 5));
            for sealed in kinds.iter().filter(|k| **k != PacketContext::Resource) {
                let mut token = [0u8; 128];
                let len = own.encrypt_payload(*sealed, b"payload", &mut token, &mut OsRng);
                let token = &token[..len.unwrap()];
                for shown in kinds.iter().filter(|k| **k != PacketContext::Resource) {
                    let case = alloc::format!("{sealed:?} as {shown:?}");
                    assert_eq!(
                        peer.is_out_of_place(*shown, token),
                        sealed != shown,
                        "{case}"
                    );
                    let mut own = end(initiator, 5, 5);
                    assert!(own.is_out_of_place(*shown, token), "own {case}");
                }
            }
        }
    }

    /// A Channel message's number is believed where the link can have got to:
    /// this end's up to the last it sent, the peer's up to where the next may
    /// be. Beyond, it is noise.
    #[test]
    fn a_message_is_told_by_its_number() {
        use PacketContext::{Channel, Datagram};
        let mut link = end(true, 1000, 2 * LAP);
        for (said, as_message, as_datagram) in [
            // The peer's.
            (0, true, true),
            (3 * LAP / 2 - 1, true, true),
            (3 * LAP / 2, false, true),
            (2 * LAP + 5, false, true),
            (5 * LAP / 2 - 1, false, true),
            (5 * LAP / 2, false, false),
            (OTHER - 1, false, false),
            // Its own.
            (BY_INITIATOR, true, true),
            (BY_INITIATOR | 999, true, true),
            (BY_INITIATOR | 1000, false, false),
            (BY_INITIATOR | (OTHER - 1), false, false),
            // No context byte, but something beside it.
            (OTHER | 1, false, false),
            (OTHER | 1 << 47, false, false),
            (OTHER | 1 << 56, false, false),
            (BY_INITIATOR | OTHER | 1 << 61, false, false),
        ] {
            let iv = iv(said);
            assert_eq!(link.is_out_of_place(Channel, &iv), as_message, "{said:#x}");
            assert_eq!(
                link.is_out_of_place(Datagram, &iv),
                as_datagram,
                "{said:#x}"
            );
        }
    }

    /// A peer that draws its IVs, as the reference does, is heard whatever it
    /// sends and however far the link's Channel has got.
    #[test]
    fn a_random_iv_says_nothing() {
        let mut link = end(true, 1 << 20, 1 << 20);
        for n in 0..100_000 {
            let mut token = [0u8; AES_BLOCK_SIZE];
            OsRng.fill_bytes(&mut token);
            let context = PacketContext::from_byte(n as u8);
            assert!(!link.is_out_of_place(context, &token), "{context:?}");
        }
        assert!(!link.is_out_of_place(PacketContext::None, &[0; 15]));
    }

    /// A Channel frame says what it said before the other kinds said
    /// anything (leviculum#118), so ends of either version understand each
    /// other's.
    #[test]
    fn a_channel_frame_says_its_number_as_it_always_did() {
        for initiator in [true, false] {
            let link = end(initiator, 3 * LAP + 6, 0);
            let sent = Envelope::new(1, 5, alloc::vec![7; 40]).pack();
            let mut tokens = [[0u8; 128]; 2];
            for token in &mut tokens {
                let len = link.encrypt_payload(PacketContext::Channel, &sent, token, &mut OsRng);
                assert_eq!(len, Ok(Link::encrypted_size(sent.len())));
                let mut read = [0u8; 128];
                let len = decrypt_token(&KEY, &token[..len.unwrap()], &mut read).unwrap();
                assert_eq!(read[..len], sent);
                let mut block: [u8; AES_BLOCK_SIZE] = *token.first_chunk().unwrap();
                Aes256Dec::new(aes_key(&KEY)).block(&mut block);
                let number = 3 * LAP + 5 + (u64::from(initiator) << 63);
                assert_eq!(block[RANDOM..], number.to_be_bytes());
            }
            // Sent again, it does not share an IV with the first.
            assert_ne!(tokens[0][..AES_BLOCK_SIZE], tokens[1][..AES_BLOCK_SIZE]);
        }
    }
}
