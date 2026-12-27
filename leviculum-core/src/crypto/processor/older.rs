//! By `aes` 0.8, `sha2` 0.10 and `hmac` 0.12.

use aes::cipher::consts::U16;
use aes::cipher::generic_array::GenericArray;
use aes::cipher::typenum::Unsigned;
use aes::cipher::{
    BlockBackend, BlockClosure, BlockDecrypt, BlockEncrypt, BlockSizeUser, ParBlocks,
};
pub(crate) use hmac::digest::KeyInit;
pub(crate) use hmac::Mac;
pub(crate) use sha2::{Digest, Sha256};

use super::{Block, Engine, One, Work, AES256_KEY_SIZE};

pub(crate) type HmacSha256 = hmac::Hmac<Sha256>;

#[derive(Clone)]
pub(crate) struct Aes256Enc(aes::Aes256Enc);

impl Aes256Enc {
    pub(crate) fn new(key: &[u8; AES256_KEY_SIZE]) -> Self {
        Self(aes::Aes256Enc::new(GenericArray::from_slice(key)))
    }

    pub(crate) fn run(&self, work: impl Work) {
        self.0.encrypt_with_backend(Closure(work));
    }

    pub(crate) fn block(&self, block: &mut Block) {
        self.run(One(block));
    }
}

#[derive(Clone)]
pub(crate) struct Aes256Dec(aes::Aes256Dec);

impl Aes256Dec {
    pub(crate) fn new(key: &[u8; AES256_KEY_SIZE]) -> Self {
        Self(aes::Aes256Dec::new(GenericArray::from_slice(key)))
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

impl<W: Work> BlockClosure for Closure<W> {
    #[inline(always)]
    fn call<B: BlockBackend<BlockSize = U16>>(self, backend: &mut B) {
        self.0.run(&mut Backend(backend));
    }
}

struct Backend<'b, B>(&'b mut B);

impl<B: BlockBackend<BlockSize = U16>> Engine for Backend<'_, B> {
    type Lanes = ParBlocks<B>;
    const LANES: usize = B::ParBlocksSize::USIZE;

    #[inline(always)]
    fn one(&mut self, block: &mut Block) {
        self.0
            .proc_block(GenericArray::from_mut_slice(block).into());
    }

    #[inline(always)]
    fn all(&mut self, lanes: &mut Self::Lanes) {
        self.0.proc_par_blocks(lanes.into());
    }

    #[inline(always)]
    fn lanes(lanes: &mut Self::Lanes) -> impl Iterator<Item = &mut Block> {
        lanes.iter_mut().map(AsMut::as_mut)
    }
}
