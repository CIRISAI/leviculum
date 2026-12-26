//! The keyed hash behind the maps' index (+ciris leviculum#124).
//!
//! The tables are keyed by hashes other people choose: destination hashes,
//! link ids, packet hashes. If every node put a given key into the same bucket,
//! a peer could grind keys that all land in one, and each lookup would walk
//! through all of them. SipHash under a key the network does not know is the
//! standard answer, and `core` has it, so it works on a board as well.

use core::hash::{Hash, Hasher};
use core::sync::atomic::{AtomicU32, Ordering};

/// The key of this process. In 32-bit words, because a Cortex-M0 has atomic
/// loads and stores of that size and nothing larger.
static PROCESS_KEY: [AtomicU32; 4] = [const { AtomicU32::new(0) }; 4];

/// Give the maps of this process a hash key the network cannot know: 16 random
/// bytes, at start.
///
/// `leviculum-std` does it whenever it opens a storage. A host that uses this
/// crate without it, a board for example, passes bytes from its own random
/// number generator. Until then the key is only as hard to guess as the
/// addresses the process was loaded at, which on a board is not hard.
///
/// A map takes the key when its first entry arrives and keeps it until it is
/// empty again, so the order of the calls at start does not matter, and a later
/// call changes nothing about a map in use. Nothing a map returns depends on
/// the key, only how its index is laid out.
pub fn set_hash_key(key: [u8; 16]) {
    for (word, bytes) in PROCESS_KEY.iter().zip(key.chunks_exact(4)) {
        let bytes = [bytes[0], bytes[1], bytes[2], bytes[3]];
        word.store(u32::from_le_bytes(bytes), Ordering::Relaxed);
    }
}

/// The hash function of one map.
#[derive(Clone, Copy)]
pub(super) struct KeyedHash(pub(super) [u64; 2]);

impl KeyedHash {
    /// The process's key, mixed with two addresses. Where the system
    /// randomises them, they are what protects a host that never set a key.
    pub(super) fn current() -> Self {
        let word = |n: usize| u64::from(PROCESS_KEY[n].load(Ordering::Relaxed));
        let on_the_stack = 0u8;
        let code = core::ptr::from_ref(&PROCESS_KEY).addr() as u64;
        let stack = core::ptr::from_ref(&on_the_stack).addr() as u64;
        Self([
            (word(0) | word(1) << 32) ^ code,
            (word(2) | word(3) << 32) ^ stack,
        ])
    }

    // Deprecated in favour of `std::hash::DefaultHasher`, which `core` lacks.
    #[allow(deprecated)]
    pub(super) fn of<K: Hash>(&self, key: &K) -> u64 {
        let mut hasher = core::hash::SipHasher::new_with_keys(self.0[0], self.0[1]);
        key.hash(&mut hasher);
        hasher.finish()
    }
}

#[cfg(test)]
mod tests {
    use super::super::slab::Slab;
    use super::*;

    /// The address on the stack may differ from call to call, so the half of
    /// the key without it is the one to look at.
    #[test]
    fn a_map_takes_the_hosts_key_at_its_first_entry() {
        let mut built_early = Slab::new();
        let before = built_early.hash().0[0];
        set_hash_key([7; 16]);
        assert_eq!(built_early.hash().0[0], before);
        built_early.push(1, "one", 0, (), 8);
        assert_eq!(built_early.hash().0[0], KeyedHash::current().0[0]);
        assert_ne!(built_early.hash().0[0], before);

        set_hash_key([8; 16]);
        built_early.push(2, "two", 0, (), 8);
        assert_eq!(built_early.find(&1), Some(0), "a map in use keeps its key");
    }

    #[test]
    fn the_key_decides_where_an_entry_lands() {
        let hash = |key| KeyedHash(key).of(&[9u8; 16]);
        assert_eq!(hash([1, 2]), hash([1, 2]));
        assert_ne!(hash([1, 2]), hash([1, 3]));
        assert_ne!(hash([1, 2]), hash([0, 2]));
    }
}
