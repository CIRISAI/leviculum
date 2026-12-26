//! +ciris: a link's packets say which end sealed them.
//!
//! Both ends of a link seal with one key, and nothing in a token says whose
//! it is. Whoever hands a node its own packet back on the link's interface
//! (a peer on a shared medium, a relay, anybody who can replay) therefore
//! had it taken as the peer's: an unordered datagram, or a Channel message,
//! which the packet filter lets through twice by design, was delivered to
//! the application as if the other end had said it.
//!
//! The mark is in the IV, so the wire format stays. An end does not draw its
//! IV directly: it encrypts ten random bytes and six zero bytes under a key
//! of its own, made from the link key and its role. That is as unpredictable
//! as a random IV to anybody without the link key. Opening a token, an end
//! decrypts the IV under its own key: six zero bytes say it sealed this
//! itself. A peer that draws its IVs at random (the reference
//! implementation, an older version of this one) is understood as before,
//! and shows the six zero bytes once in 2^48 packets, which is then one
//! lost packet. It gets no protection itself.

use aes::cipher::generic_array::GenericArray;
use aes::cipher::{BlockDecrypt, BlockEncrypt, KeyInit};
use rand_core::CryptoRngCore;

use crate::constants::AES_BLOCK_SIZE;
use crate::crypto::hmac_sha256;

/// The random part of the block an IV is made from; the rest is zero.
const RANDOM: usize = 10;
const LABEL: &[u8] = b"leviculum link own-packet mark";

/// One end's key for its IVs.
pub(crate) struct OwnMark(aes::Aes256);

impl OwnMark {
    /// For the end of the link with `link_key` that opened it (`initiator`)
    /// or the other one.
    pub(crate) fn new(link_key: &[u8; 64], initiator: bool) -> Self {
        let mut label = [0u8; LABEL.len() + 1];
        label[..LABEL.len()].copy_from_slice(LABEL);
        label[LABEL.len()] = u8::from(initiator);
        let key = hmac_sha256(link_key, &label);
        Self(aes::Aes256::new(GenericArray::from_slice(&key)))
    }

    /// An IV for a token this end seals.
    pub(crate) fn iv(&self, rng: &mut impl CryptoRngCore) -> [u8; AES_BLOCK_SIZE] {
        let mut block = [0u8; AES_BLOCK_SIZE];
        rng.fill_bytes(&mut block[..RANDOM]);
        self.0
            .encrypt_block(GenericArray::from_mut_slice(&mut block));
        block
    }

    /// Whether this end sealed the token that begins with `iv`.
    pub(crate) fn is_own(&self, iv: &[u8]) -> bool {
        let Some(iv) = iv.first_chunk::<AES_BLOCK_SIZE>() else {
            return false;
        };
        let mut block = *iv;
        self.0
            .decrypt_block(GenericArray::from_mut_slice(&mut block));
        block[RANDOM..].iter().all(|byte| *byte == 0)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use rand_core::{OsRng, RngCore};

    #[test]
    fn an_end_knows_its_own_ivs_and_not_the_other_ends() {
        let key = [7u8; 64];
        let (a, b) = (OwnMark::new(&key, true), OwnMark::new(&key, false));
        let other_link = OwnMark::new(&[8u8; 64], true);
        for _ in 0..1000 {
            let iv = a.iv(&mut OsRng);
            assert!(a.is_own(&iv));
            assert!(!b.is_own(&iv));
            assert!(!other_link.is_own(&iv));
            let mut random = [0u8; AES_BLOCK_SIZE];
            OsRng.fill_bytes(&mut random);
            assert!(!a.is_own(&random));
        }
        assert!(!a.is_own(&[0u8; 5]));
    }

    #[test]
    fn ivs_do_not_repeat() {
        let mark = OwnMark::new(&[7u8; 64], true);
        let mut seen = alloc::collections::BTreeSet::new();
        for _ in 0..10_000 {
            assert!(seen.insert(mark.iv(&mut OsRng)));
        }
    }
}
