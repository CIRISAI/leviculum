//! By `aes` 0.9, `sha2` 0.11 and `hmac` 0.13.

use aes_new::cipher::consts::U16;
use aes_new::cipher::typenum::Unsigned;
use aes_new::cipher::{
    BlockCipherDecBackend, BlockCipherDecClosure, BlockCipherDecrypt, BlockCipherEncBackend,
    BlockCipherEncClosure, BlockCipherEncrypt, BlockSizeUser, ParBlocks,
};
pub(crate) use hmac_new::{KeyInit, Mac};
pub(crate) use sha2_new::{Digest, Sha256};

use super::{Block, Engine, One, Work, AES256_KEY_SIZE};

pub(crate) type HmacSha256 = hmac_new::Hmac<Sha256>;

#[derive(Clone)]
pub(crate) struct Aes256Enc(aes_new::Aes256Enc);

impl Aes256Enc {
    pub(crate) fn new(key: &[u8; AES256_KEY_SIZE]) -> Self {
        Self(aes_new::Aes256Enc::new(key.into()))
    }

    pub(crate) fn run(&self, work: impl Work) {
        self.0.encrypt_with_backend(Closure(work));
    }

    pub(crate) fn block(&self, block: &mut Block) {
        self.run(One(block));
    }
}

#[derive(Clone)]
pub(crate) struct Aes256Dec(aes_new::Aes256Dec);

impl Aes256Dec {
    pub(crate) fn new(key: &[u8; AES256_KEY_SIZE]) -> Self {
        Self(aes_new::Aes256Dec::new(key.into()))
    }

    pub(crate) fn run(&self, work: impl Work) {
        self.0.decrypt_with_backend(Closure(work));
    }

    pub(crate) fn block(&self, block: &mut Block) {
        self.run(One(block));
    }
}

struct Closure<W>(W);

impl<W> BlockSizeUser for Closure<W> {
    type BlockSize = U16;
}

impl<W: Work> BlockCipherEncClosure for Closure<W> {
    #[inline(always)]
    fn call<B: BlockCipherEncBackend<BlockSize = U16>>(self, backend: &B) {
        self.0.run(&mut Encrypt(backend));
    }
}

impl<W: Work> BlockCipherDecClosure for Closure<W> {
    #[inline(always)]
    fn call<B: BlockCipherDecBackend<BlockSize = U16>>(self, backend: &B) {
        self.0.run(&mut Decrypt(backend));
    }
}

struct Encrypt<'b, B>(&'b B);

impl<B: BlockCipherEncBackend<BlockSize = U16>> Engine for Encrypt<'_, B> {
    type Lanes = ParBlocks<B>;
    const LANES: usize = B::ParBlocksSize::USIZE;

    #[inline(always)]
    fn one(&mut self, block: &mut Block) {
        self.0.encrypt_block_inplace(block.into());
    }

    #[inline(always)]
    fn all(&mut self, lanes: &mut Self::Lanes) {
        self.0.encrypt_par_blocks_inplace(lanes);
    }

    #[inline(always)]
    fn lanes(lanes: &mut Self::Lanes) -> impl Iterator<Item = &mut Block> {
        lanes.iter_mut().map(AsMut::as_mut)
    }
}

struct Decrypt<'b, B>(&'b B);

impl<B: BlockCipherDecBackend<BlockSize = U16>> Engine for Decrypt<'_, B> {
    type Lanes = ParBlocks<B>;
    const LANES: usize = B::ParBlocksSize::USIZE;

    #[inline(always)]
    fn one(&mut self, block: &mut Block) {
        self.0.decrypt_block_inplace(block.into());
    }

    #[inline(always)]
    fn all(&mut self, lanes: &mut Self::Lanes) {
        self.0.decrypt_par_blocks_inplace(lanes);
    }

    #[inline(always)]
    fn lanes(lanes: &mut Self::Lanes) -> impl Iterator<Item = &mut Block> {
        lanes.iter_mut().map(AsMut::as_mut)
    }
}
