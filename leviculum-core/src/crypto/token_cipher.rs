//! The token cipher with its key schedules kept (+ciris).
//!
//! [`encrypt_token`](super::encrypt_token) and
//! [`decrypt_token`](super::decrypt_token) expand the AES key and key the HMAC
//! on every call, which is right for a token now and then. A host that seals
//! and opens every packet of a fast link under one key does that once, in a
//! [`TokenCipher`], and works on whole batches: CBC chains the blocks of one
//! token, so a token on its own is encrypted one block at a time, but the
//! blocks of several tokens do not depend on each other and go through the
//! cipher side by side.
//!
//! Nor does it draw IVs. A token begins with a block that is never used twice
//! and is encrypted with the rest: that is an IV as good as a random one (NIST
//! SP 800-38A, appendix C), and says something to whoever opens it
//! (`link/label.rs`).
//!
//! The tokens are the ones [`encrypt_token`](super::encrypt_token) makes with
//! that IV, byte for byte (`a_batch_seals_what_encrypt_token_seals`).

use super::aes_cbc::{cbc_decrypt_in_place, pkcs7_unpad};
use super::hmac_impl::constant_time_eq;
use super::processor::{
    hmac_sha256_with, xor, Aes256Dec, Aes256Enc, Block, Engine, HmacSha256, Mac, Work, MIN_LANES,
};
use super::token::{token_len, TokenError, MIN_TOKEN_SIZE};
use crate::constants::{AES_BLOCK_SIZE, HMAC_SIZE, TOKEN_HMAC_KEY_SIZE, TOKEN_KEY_SIZE};

/// A token key (64 bytes: 32 HMAC, 32 AES), ready to seal and open with.
#[derive(Clone)]
pub(crate) struct TokenCipher {
    seal: Aes256Enc,
    open: Aes256Dec,
    mac: HmacSha256,
}

impl core::fmt::Debug for TokenCipher {
    /// Names the type and nothing of the key.
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        f.write_str("TokenCipher")
    }
}

/// A token about to be sealed where it lies: the block its IV is made of, the
/// padded plaintext, and room for the HMAC.
pub struct Unsealed<'a> {
    blocks: &'a mut [Block],
    tag: &'a mut [u8; HMAC_SIZE],
}

impl<'a> Unsealed<'a> {
    /// `token` holds `plaintext_len` bytes of plaintext from the 17th on, and
    /// is [`token_len`]`(plaintext_len)` long; the padding is written here.
    /// `None` for any other length.
    pub fn new(token: &'a mut [u8], plaintext_len: usize) -> Option<Self> {
        if token.len() != token_len(plaintext_len) {
            return None;
        }
        let (body, tag) = token.split_last_chunk_mut::<HMAC_SIZE>()?;
        let padding = &mut body[AES_BLOCK_SIZE + plaintext_len..];
        padding.fill(padding.len() as u8);
        let (blocks, _) = body.as_chunks_mut::<AES_BLOCK_SIZE>();
        Some(Self { blocks, tag })
    }

    /// The block the IV is made of. No two tokens under one key may have the
    /// same.
    pub(crate) fn first_block(&mut self) -> &mut Block {
        &mut self.blocks[0]
    }
}

impl TokenCipher {
    /// Expand `key` (32 bytes HMAC key, 32 bytes AES key).
    pub(crate) fn new(key: &[u8; TOKEN_KEY_SIZE]) -> Self {
        let (hmac_key, aes_key) = key.split_at(TOKEN_HMAC_KEY_SIZE);
        let aes_key = aes_key.try_into().expect("half of the key");
        Self {
            seal: Aes256Enc::new(aes_key),
            open: Aes256Dec::new(aes_key),
            mac: hmac_sha256_with(hmac_key),
        }
    }

    /// Seal every token in `tokens` where it lies. The slice comes back in
    /// another order: tokens of one length are encrypted side by side.
    pub(crate) fn seal(&self, tokens: &mut [Unsealed<'_>]) {
        tokens.sort_unstable_by_key(|t| core::cmp::Reverse(t.blocks.len()));
        self.seal.run(CbcLanes {
            tokens: &mut *tokens,
        });
        for token in tokens {
            let mut mac = self.mac.clone();
            mac.update(token.blocks.as_flattened());
            token.tag.copy_from_slice(&mac.finalize().into_bytes());
        }
    }

    /// Check a token and decrypt it where it lies, returning the block its IV
    /// was made of and the plaintext. Nothing is decrypted, or changed, unless
    /// the HMAC is right.
    pub(crate) fn open<'a>(
        &self,
        token: &'a mut [u8],
    ) -> Result<(&'a Block, &'a mut [u8]), TokenError> {
        if token.len() < MIN_TOKEN_SIZE {
            return Err(TokenError::TokenTooShort);
        }
        let (body, tag) = token
            .split_last_chunk_mut::<HMAC_SIZE>()
            .ok_or(TokenError::TokenTooShort)?;
        let mut mac = self.mac.clone();
        mac.update(body);
        if !constant_time_eq(&mac.finalize().into_bytes(), tag) {
            return Err(TokenError::HmacVerificationFailed);
        }
        if !body.len().is_multiple_of(AES_BLOCK_SIZE) {
            return Err(TokenError::DecryptionFailed);
        }
        cbc_decrypt_in_place(&self.open, &[0; AES_BLOCK_SIZE], body);
        let (first, plaintext) = body
            .split_first_chunk_mut::<AES_BLOCK_SIZE>()
            .ok_or(TokenError::TokenTooShort)?;
        let len = pkcs7_unpad(plaintext).map_err(|_| TokenError::DecryptionFailed)?;
        Ok((first, &mut plaintext[..len]))
    }
}

/// CBC over several tokens at once, longest first: one lane of the parallel
/// cipher call per token.
struct CbcLanes<'t, 'a> {
    tokens: &'t mut [Unsealed<'a>],
}

impl Work for CbcLanes<'_, '_> {
    #[inline(always)]
    fn run<E: Engine>(self, engine: &mut E) {
        for lanes in self.tokens.chunks_mut(E::LANES) {
            // Each lane's last ciphertext block. The first block is encrypted
            // as it is.
            let mut chain = E::Lanes::default();
            // Blocks ..at are done in every lane; `running` lanes have more.
            let mut at = 0;
            let mut running = lanes.len();
            loop {
                while running > 0 && lanes[running - 1].blocks.len() == at {
                    running -= 1;
                }
                if running == 0 {
                    break;
                }
                let end = lanes[running - 1].blocks.len();
                let lanes = &mut lanes[..running];
                if running < MIN_LANES {
                    for (chain, lane) in E::lanes(&mut chain).zip(lanes) {
                        for block in &mut lane.blocks[at..end] {
                            xor(chain, block);
                            engine.one(chain);
                            *block = *chain;
                        }
                    }
                } else {
                    for at in at..end {
                        for (chain, lane) in E::lanes(&mut chain).zip(lanes.iter()) {
                            xor(chain, &lane.blocks[at]);
                        }
                        engine.all(&mut chain);
                        for (chain, lane) in E::lanes(&mut chain).zip(lanes.iter_mut()) {
                            lane.blocks[at] = *chain;
                        }
                    }
                }
                at = end;
            }
        }
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::token::{decrypt_token, encrypt_token};
    use super::*;
    use alloc::vec;
    use alloc::vec::Vec;
    use proptest::prelude::*;

    /// `first`, `plaintext` and room for the rest, as [`Unsealed`] wants it.
    fn laid_out(first: &[u8; 16], plaintext: &[u8]) -> Vec<u8> {
        let mut token = vec![0xEE; token_len(plaintext.len())];
        token[..16].copy_from_slice(first);
        token[16..16 + plaintext.len()].copy_from_slice(plaintext);
        token
    }

    /// The IV made of `first`.
    fn iv_of(key: &[u8; 32], first: &Block) -> Block {
        let mut iv = *first;
        Aes256Enc::new(key).block(&mut iv);
        iv
    }

    proptest! {
        /// Any batch: empty, one, more than the cipher has lanes, of one
        /// length or mixed, block-aligned or not. Every token is the one
        /// `encrypt_token` makes and opens to its plaintext.
        #[test]
        fn a_batch_seals_what_encrypt_token_seals(
            key in proptest::array::uniform32(any::<u8>()),
            mac_key in proptest::array::uniform32(any::<u8>()),
            packets in proptest::collection::vec(
                (
                    proptest::array::uniform16(any::<u8>()),
                    prop_oneof![
                        proptest::collection::vec(any::<u8>(), 0..70),
                        proptest::collection::vec(any::<u8>(), 256),
                        proptest::collection::vec(any::<u8>(), 0..1500),
                    ],
                ),
                0..21,
            ),
        ) {
            let mut full = [0u8; 64];
            full[..32].copy_from_slice(&mac_key);
            full[32..].copy_from_slice(&key);
            let cipher = TokenCipher::new(&full);
            let mut tokens: Vec<Vec<u8>> =
                packets.iter().map(|(first, p)| laid_out(first, p)).collect();
            let mut batch: Vec<Unsealed> = tokens
                .iter_mut()
                .zip(&packets)
                .map(|(t, (_, p))| Unsealed::new(t, p.len()).unwrap())
                .collect();
            cipher.seal(&mut batch);
            for (token, (first, plaintext)) in tokens.iter_mut().zip(&packets) {
                let mut want = vec![0u8; token_len(plaintext.len())];
                let iv = iv_of(&key, first);
                let n = encrypt_token(&full, &iv, plaintext, &mut want).unwrap();
                prop_assert_eq!(n, want.len());
                prop_assert_eq!(&*token, &want);
                let (opened, plain) = cipher.open(token).unwrap();
                prop_assert_eq!((opened, &*plain), (first, &plaintext[..]));
            }
        }

        /// `open` says what `decrypt_token` says, for a token with any one
        /// byte changed, for one cut short, and for noise. A refused token
        /// is left as it was.
        #[test]
        fn open_refuses_what_decrypt_token_refuses(
            plaintext in proptest::collection::vec(any::<u8>(), 0..200),
            at in any::<proptest::sample::Index>(),
            flip in 1u8..,
            cut in 0usize..80,
            noise in proptest::collection::vec(any::<u8>(), 0..200),
        ) {
            let key: [u8; 64] = core::array::from_fn(|i| i as u8);
            let cipher = TokenCipher::new(&key);
            let mut token = laid_out(&[0x24; 16], &plaintext);
            cipher.seal(&mut [Unsealed::new(&mut token, plaintext.len()).unwrap()]);

            let mut flipped = token.clone();
            let i = at.index(flipped.len());
            flipped[i] ^= flip;
            let short = token[..token.len().saturating_sub(cut + 1)].to_vec();
            for mut bad in [flipped, short, noise] {
                let before = bad.clone();
                let mut out = vec![0u8; bad.len()];
                let want = decrypt_token(&key, &bad, &mut out).unwrap_err();
                prop_assert_eq!(cipher.open(&mut bad).unwrap_err(), want);
                prop_assert_eq!(bad, before);
            }
        }
    }

    /// A token authentic but not whole blocks: refused, as `decrypt_token`
    /// refuses it, not decrypted in part.
    #[test]
    fn an_authentic_token_of_broken_length_is_refused() {
        let key: [u8; 64] = core::array::from_fn(|i| (7 * i) as u8);
        let mut token = vec![0x55u8; 16 + 16 + 3];
        let tag = super::super::hmac_sha256(&key[..32], &token);
        token.extend_from_slice(&tag);
        let mut out = vec![0u8; token.len()];
        assert_eq!(
            decrypt_token(&key, &token, &mut out),
            Err(TokenError::DecryptionFailed)
        );
        assert_eq!(
            TokenCipher::new(&key).open(&mut token),
            Err(TokenError::DecryptionFailed)
        );
    }

    /// The layout is checked, not assumed: a buffer of another length than
    /// the token's is refused before a byte is written.
    #[test]
    fn a_buffer_of_the_wrong_length_is_refused() {
        for len in [
            0,
            63,
            token_len(20) - 1,
            token_len(20) + 1,
            token_len(20) + 16,
        ] {
            let mut buf = vec![0u8; len];
            assert!(Unsealed::new(&mut buf, 20).is_none(), "{len} bytes");
            assert!(buf.iter().all(|b| *b == 0));
        }
    }

    /// A measurement, for one core of the machine it runs on:
    /// `cargo test --release -p leviculum-core --lib how_fast -- --ignored --nocapture`
    #[test]
    #[ignore = "a measurement, not a check"]
    fn how_fast() {
        const PACKETS: usize = 64;
        const BYTES: usize = 1392;
        let report = |what: &str, mut work: std::boxed::Box<dyn FnMut() + '_>| {
            let quickest = (0..20)
                .map(|_| {
                    let start = std::time::Instant::now();
                    (0..100).for_each(|_| work());
                    start.elapsed()
                })
                .min()
                .unwrap();
            let bits = (8 * 100 * PACKETS * BYTES) as f64;
            let rate = bits / quickest.as_secs_f64() / 1e9;
            std::println!("{what:32} {rate:6.2} Gbit/s");
        };

        let cipher = TokenCipher::new(&[7; TOKEN_KEY_SIZE]);
        let mut tokens: Vec<Vec<u8>> = (0..PACKETS)
            .map(|at| laid_out(&[at as u8; 16], &[0xA5; BYTES]))
            .collect();
        report(
            "seal, 64 packets at a time",
            std::boxed::Box::new(|| {
                let mut batch: Vec<Unsealed<'_>> = tokens
                    .iter_mut()
                    .map(|token| Unsealed::new(token, BYTES).unwrap())
                    .collect();
                cipher.seal(&mut batch);
            }),
        );
        let sealed = tokens.clone();
        report(
            "open, a packet at a time",
            std::boxed::Box::new(|| {
                for (token, sealed) in tokens.iter_mut().zip(&sealed) {
                    token.copy_from_slice(sealed);
                    cipher.open(token).unwrap();
                }
            }),
        );
        report(
            "SHA-256 of a packet",
            std::boxed::Box::new(|| {
                for token in &sealed {
                    core::hint::black_box(crate::crypto::sha256(&token[..BYTES]));
                }
            }),
        );
    }

    /// Nothing of the key in what a log line would print.
    #[test]
    fn debug_names_no_key() {
        let shown = alloc::format!("{:?}", TokenCipher::new(&[0xAB; 64]));
        assert_eq!(shown, "TokenCipher");
    }
}
