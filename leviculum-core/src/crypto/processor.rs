//! AES-256 and SHA-256 with the instructions of this processor (+ciris).
//!
//! 64-bit ARM has both in hardware: phones, Apple silicon, most servers. The
//! versions of the crates that the rest of the tree has use that only if
//! whoever builds the program sets a cfg (`aes`) and has a C compiler for the
//! target (`sha2`); without, they compute in software, several times slower.
//! The versions after those look for the instructions when the program runs.
//! So 64-bit ARM gets the new ones, and everything else keeps what it had: a
//! board its code size, a UEFI build its cfgs (leviculum#108).
//!
//! Both are behind one face here. AES is an [`Engine`] that takes a block, or
//! several side by side for little more than the time of one, and CBC over it
//! is written once ([`super::aes_cbc`], [`super::token_cipher`]).

use crate::constants::{AES256_KEY_SIZE, AES_BLOCK_SIZE};

#[cfg(any(test, target_arch = "aarch64"))]
mod newer;
#[cfg(any(test, not(target_arch = "aarch64")))]
mod older;

#[cfg(target_arch = "aarch64")]
use newer as version;
#[cfg(not(target_arch = "aarch64"))]
use older as version;

pub(crate) use version::{Aes256Dec, Aes256Enc, Digest, HmacSha256, Mac, Sha256};

pub(crate) type Block = [u8; AES_BLOCK_SIZE];

/// AES-256 in one direction, as this processor does it.
pub(crate) trait Engine {
    /// The blocks that go through it side by side.
    type Lanes: Default;
    const LANES: usize;

    fn one(&mut self, block: &mut Block);
    fn all(&mut self, lanes: &mut Self::Lanes);
    fn lanes(lanes: &mut Self::Lanes) -> impl Iterator<Item = &mut Block>;
}

/// From this many blocks on, [`Engine::all`] is cheaper than [`Engine::one`]
/// for each of them, even with lanes left empty.
pub(crate) const MIN_LANES: usize = 3;

/// Work for an [`Engine`]. It is compiled for each kind of instructions that
/// the processor may have, and runs with those it has.
pub(crate) trait Work {
    fn run<E: Engine>(self, engine: &mut E);
}

/// A block as one number, so that chaining is one instruction and not
/// sixteen.
#[inline(always)]
pub(crate) fn xor(into: &mut Block, block: &Block) {
    *into = (u128::from_ne_bytes(*into) ^ u128::from_ne_bytes(*block)).to_ne_bytes();
}

pub(crate) fn hmac_sha256_with(key: &[u8]) -> HmacSha256 {
    <HmacSha256 as version::KeyInit>::new_from_slice(key).expect("HMAC can take key of any size")
}

/// One block on its own.
struct One<'a>(&'a mut Block);

impl Work for One<'_> {
    #[inline(always)]
    fn run<E: Engine>(self, engine: &mut E) {
        engine.one(self.0);
    }
}

#[cfg(test)]
mod tests {
    extern crate std;

    use super::super::aes_cbc::{Decrypt, Encrypt};
    use super::*;
    use alloc::vec::Vec;

    /// FIPS 197, appendix C.3.
    #[test]
    fn a_block_of_the_standard() {
        let key: [u8; AES256_KEY_SIZE] = core::array::from_fn(|i| i as u8);
        let plain: Block = core::array::from_fn(|i| i as u8 * 0x11);
        let sealed = 0x8ea2b7ca_516745bf_eafc4990_4b496089_u128.to_be_bytes();

        let mut block = plain;
        older::Aes256Enc::new(&key).block(&mut block);
        assert_eq!(block, sealed);
        older::Aes256Dec::new(&key).block(&mut block);
        assert_eq!(block, plain);
        newer::Aes256Enc::new(&key).block(&mut block);
        assert_eq!(block, sealed);
        newer::Aes256Dec::new(&key).block(&mut block);
        assert_eq!(block, plain);
    }

    /// Up to several times the blocks that either takes side by side, and
    /// with every number of them left over.
    #[test]
    fn both_versions_do_the_same_at_every_length() {
        let key: [u8; AES256_KEY_SIZE] = core::array::from_fn(|i| (i * 7) as u8);
        let iv: Block = core::array::from_fn(|i| (i * 13) as u8);
        for len in 0..=70 {
            let plain: Vec<Block> = (0..len)
                .map(|at| core::array::from_fn(|i| (at * 31 + i) as u8))
                .collect();

            // What CBC is, a block at a time.
            let mut chain = iv;
            let sealed: Vec<Block> = plain
                .iter()
                .map(|block| {
                    xor(&mut chain, block);
                    older::Aes256Enc::new(&key).block(&mut chain);
                    chain
                })
                .collect();

            let mut chains = [iv; 2];
            let [mut by_older, mut by_newer] = [plain.clone(), plain.clone()];
            older::Aes256Enc::new(&key).run(Encrypt {
                chain: &mut chains[0],
                blocks: &mut by_older,
            });
            newer::Aes256Enc::new(&key).run(Encrypt {
                chain: &mut chains[1],
                blocks: &mut by_newer,
            });
            assert_eq!([&by_older, &by_newer], [&sealed; 2]);
            assert_eq!(chains, [*sealed.last().unwrap_or(&iv); 2]);

            older::Aes256Dec::new(&key).run(Decrypt {
                iv: &iv,
                blocks: &mut by_older,
            });
            newer::Aes256Dec::new(&key).run(Decrypt {
                iv: &iv,
                blocks: &mut by_newer,
            });
            assert_eq!([&by_older, &by_newer], [&plain; 2]);
        }
    }

    #[test]
    fn both_versions_hash_and_authenticate_the_same() {
        let data: Vec<u8> = (0..300u32).map(|i| (i * 13) as u8).collect();
        for len in 0..data.len() {
            let data = &data[..len];
            let older: [u8; 32] = <older::Sha256 as older::Digest>::digest(data).into();
            let newer: [u8; 32] = <newer::Sha256 as newer::Digest>::digest(data).into();
            assert_eq!(older, newer);

            let mut older = <older::HmacSha256 as older::KeyInit>::new_from_slice(data).unwrap();
            older::Mac::update(&mut older, data);
            let mut newer = <newer::HmacSha256 as newer::KeyInit>::new_from_slice(data).unwrap();
            newer::Mac::update(&mut newer, data);
            let older: [u8; 32] = older::Mac::finalize(older).into_bytes().into();
            let newer: [u8; 32] = newer::Mac::finalize(newer).into_bytes().into();
            assert_eq!(older, newer);
        }
    }

    /// A measurement, for one core of the machine it runs on: what the
    /// instructions are worth there.
    #[test]
    #[ignore = "a measurement, not a check"]
    fn how_fast_is_either_version() {
        const BLOCKS: usize = 87;
        fn report(what: &str, mut work: impl FnMut()) {
            let quickest = (0..20)
                .map(|_| {
                    let start = std::time::Instant::now();
                    (0..1000).for_each(|_| work());
                    start.elapsed()
                })
                .min()
                .unwrap();
            let bits = (8 * 1000 * BLOCKS * AES_BLOCK_SIZE) as f64;
            let rate = bits / quickest.as_secs_f64() / 1e9;
            std::println!("{what:32} {rate:6.2} Gbit/s");
        }

        let key = [7; AES256_KEY_SIZE];
        let iv = [0; AES_BLOCK_SIZE];
        let mut packet = [[0xA5; AES_BLOCK_SIZE]; BLOCKS];
        let aes = older::Aes256Dec::new(&key);
        report("AES, by the older crates", || {
            let blocks = &mut packet;
            aes.run(Decrypt { iv: &iv, blocks });
        });
        let aes = newer::Aes256Dec::new(&key);
        report("AES, by the newer crates", || {
            let blocks = &mut packet;
            aes.run(Decrypt { iv: &iv, blocks });
        });
        let packet = packet.as_flattened();
        report("SHA-256, by the older crates", || {
            core::hint::black_box(<older::Sha256 as older::Digest>::digest(packet));
        });
        report("SHA-256, by the newer crates", || {
            core::hint::black_box(<newer::Sha256 as newer::Digest>::digest(packet));
        });
    }
}
