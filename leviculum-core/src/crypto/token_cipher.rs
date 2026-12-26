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

use aes::cipher::consts::U16;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::typenum::Unsigned;
use aes::cipher::{BlockBackend, BlockClosure, BlockEncrypt, BlockSizeUser, KeyInit, ParBlocks};
use aes::{Aes256Dec, Aes256Enc};
use hmac::Mac;

use super::aes_cbc::{cbc_decrypt_in_place, pkcs7_unpad};
use super::hmac_impl::{constant_time_eq, HmacSha256};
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
    blocks: &'a mut [[u8; AES_BLOCK_SIZE]],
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
    pub(crate) fn first_block(&mut self) -> &mut [u8; AES_BLOCK_SIZE] {
        &mut self.blocks[0]
    }
}

impl TokenCipher {
    /// Expand `key` (32 bytes HMAC key, 32 bytes AES key).
    pub(crate) fn new(key: &[u8; TOKEN_KEY_SIZE]) -> Self {
        let (hmac_key, aes_key) = key.split_at(TOKEN_HMAC_KEY_SIZE);
        Self {
            seal: Aes256Enc::new(GenericArray::from_slice(aes_key)),
            open: Aes256Dec::new(GenericArray::from_slice(aes_key)),
            mac: <HmacSha256 as Mac>::new_from_slice(hmac_key)
                .expect("HMAC can take key of any size"),
        }
    }

    /// Seal every token in `tokens` where it lies. The slice comes back in
    /// another order: tokens of one length are encrypted side by side.
    pub(crate) fn seal(&self, tokens: &mut [Unsealed<'_>]) {
        tokens.sort_unstable_by_key(|t| core::cmp::Reverse(t.blocks.len()));
        self.seal.encrypt_with_backend(CbcLanes {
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
    ) -> Result<(&'a [u8; AES_BLOCK_SIZE], &'a mut [u8]), TokenError> {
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

/// From this many tokens on, the parallel cipher call is cheaper than one
/// call per token, even with lanes left empty.
const MIN_LANES: usize = 3;

/// CBC over several tokens at once, longest first: one lane of the parallel
/// cipher call per token.
struct CbcLanes<'t, 'a> {
    tokens: &'t mut [Unsealed<'a>],
}

impl BlockSizeUser for CbcLanes<'_, '_> {
    type BlockSize = U16;
}

impl BlockClosure for CbcLanes<'_, '_> {
    #[inline(always)]
    fn call<B: BlockBackend<BlockSize = U16>>(self, backend: &mut B) {
        for lanes in self.tokens.chunks_mut(B::ParBlocksSize::USIZE) {
            // Each lane's last ciphertext block. The first block is encrypted
            // as it is.
            let mut chain = ParBlocks::<B>::default();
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
                    for (chain, lane) in chain.iter_mut().zip(lanes) {
                        for block in &mut lane.blocks[at..end] {
                            xor(chain, block);
                            backend.proc_block((&mut *chain).into());
                            block.copy_from_slice(chain);
                        }
                    }
                } else {
                    for at in at..end {
                        for (chain, lane) in chain.iter_mut().zip(lanes.iter()) {
                            xor(chain, &lane.blocks[at]);
                        }
                        backend.proc_par_blocks((&mut chain).into());
                        for (chain, lane) in chain.iter().zip(lanes.iter_mut()) {
                            lane.blocks[at].copy_from_slice(chain);
                        }
                    }
                }
                at = end;
            }
        }
    }
}

/// A block as one number, so that chaining is one instruction and not
/// sixteen.
#[inline(always)]
fn xor(into: &mut GenericArray<u8, U16>, block: &[u8; AES_BLOCK_SIZE]) {
    let into: &mut [u8; AES_BLOCK_SIZE] = into.as_mut();
    *into = (u128::from_ne_bytes(*into) ^ u128::from_ne_bytes(*block)).to_ne_bytes();
}

#[cfg(test)]
mod tests {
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
    fn iv_of(key: &[u8], first: &[u8; 16]) -> [u8; 16] {
        let mut iv = *first;
        Aes256Enc::new(GenericArray::from_slice(key))
            .encrypt_block(GenericArray::from_mut_slice(&mut iv));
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

    /// Nothing of the key in what a log line would print.
    #[test]
    fn debug_names_no_key() {
        let shown = alloc::format!("{:?}", TokenCipher::new(&[0xAB; 64]));
        assert_eq!(shown, "TokenCipher");
    }
}
