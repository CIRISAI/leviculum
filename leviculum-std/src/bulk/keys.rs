//! What a link's stream packets are sealed and opened with: the link's own key,
//! or one that the host gives, which it may change while streams run.
//!
//! The host at the other end does the same about when this one does, and nothing
//! on the wire says so. So an end goes on under the old key until the peer has
//! shown that it has the new one, or until it should, and takes the old one from
//! the peer for a time. Not so for the link's own key: once the host has given
//! one it is good for nothing, or the host's would not say who can read a stream.

use std::sync::{Arc, OnceLock};
use std::time::{Duration, Instant};

use leviculum_core::node::BulkCipher;

/// How much later than here a key may be there. An end goes on under the one
/// before for so long, and takes that for so long from a peer that has shown the
/// new one: packets overtake each other.
const COMES_WITHIN: Duration = Duration::from_secs(1);
/// And for so long from one that has not.
const OLD_KEY_UNTIL: Duration = Duration::from_secs(10);
/// How many that came before may still be in use.
const BEFORE: usize = 3;

struct Key {
    cipher: BulkCipher,
    since: Instant,
    /// When the peer first used it.
    used: OnceLock<Instant>,
}

/// A copy knows what the other does of the keys that both have.
#[derive(Clone)]
pub(super) struct Keys {
    newest: Arc<Key>,
    /// The ones before, the last one first.
    before: [Option<Arc<Key>>; BEFORE],
}

impl Key {
    fn new(cipher: BulkCipher, now: Instant) -> Arc<Self> {
        Arc::new(Key {
            cipher,
            since: now,
            used: OnceLock::new(),
        })
    }

    /// Whether the peer has it at `now`, as far as can be told.
    fn is_there(&self, now: Instant) -> bool {
        self.used.get().is_some() || now >= self.since + COMES_WITHIN
    }

    /// Whether nothing under the one before it is taken any more.
    fn stands_alone(&self, now: Instant) -> bool {
        let used = self.used.get().is_some_and(|at| now >= *at + COMES_WITHIN);
        used || now >= self.since + OLD_KEY_UNTIL
    }
}

impl Keys {
    pub(super) fn new(cipher: BulkCipher) -> Self {
        Keys {
            newest: Key::new(cipher, Instant::now()),
            before: Default::default(),
        }
    }

    fn all(&self) -> impl Iterator<Item = &Arc<Key>> {
        std::iter::once(&self.newest).chain(self.before.iter().flatten())
    }

    /// Whether the host gave one, and it is not the link's own.
    pub(super) fn are_the_hosts(&self) -> bool {
        self.newest.cipher.is_under_a_host_key()
    }

    /// From `now` on there is another.
    pub(super) fn renew(&mut self, cipher: BulkCipher, now: Instant) {
        self.forget(now);
        let goes_on = self.are_the_hosts();
        let before = std::mem::replace(&mut self.newest, Key::new(cipher, now));
        if goes_on {
            self.before.rotate_right(1);
            self.before[0] = Some(before);
        }
    }

    /// Drop those that nothing is taken under any more.
    pub(super) fn forget(&mut self, now: Instant) {
        let alone = self.all().position(|key| key.stands_alone(now));
        if let Some(before) = alone.and_then(|n| self.before.get_mut(n..)) {
            before.fill(None);
        }
    }

    /// What to seal with at `now`: the newest that the peer has, else the oldest.
    pub(super) fn sealing(&self, now: Instant) -> &BulkCipher {
        let mut key = &self.newest;
        for before in self.before.iter().flatten() {
            if key.is_there(now) {
                break;
            }
            key = before;
        }
        &key.cipher
    }

    /// Open a packet of the peer's where it lies and say how long it is, 0 for
    /// what is none.
    pub(super) fn open(&self, token: &mut [u8], now: Instant) -> usize {
        for key in self.all() {
            if let Some(plain) = key.cipher.open(token) {
                key.used.get_or_init(|| now);
                return plain.len();
            }
        }
        0
    }
}

#[cfg(test)]
mod tests {
    use leviculum_core::crypto::{token_len, Unsealed};
    use leviculum_core::LinkId;

    use super::*;

    /// One of the hosts' keys.
    fn cipher(key: u8, first: bool) -> BulkCipher {
        BulkCipher::under(&[key; 32], &[0; 64], &LinkId::new([0; 16]), first)
    }

    /// The peer's end, and this one's.
    const THEIRS: bool = true;
    const OURS: bool = false;

    fn sealed(cipher: &BulkCipher) -> Vec<u8> {
        let mut token = vec![0; token_len(4)];
        token[16..20].copy_from_slice(b"word");
        let unsealed = Unsealed::new(&mut token, 4).unwrap();
        cipher.seal(&mut [unsealed], &mut rand_core::OsRng);
        token
    }

    /// The keys 1, 2 and 3 of one end, the first from the beginning and the
    /// others from the times given, in milliseconds.
    struct End {
        begins: Instant,
        keys: Keys,
    }

    impl End {
        fn new(renewed: &[u64]) -> Self {
            let mut end = End {
                begins: Instant::now(),
                keys: Keys::new(cipher(1, OURS)),
            };
            for (n, ms) in renewed.iter().enumerate() {
                let at = end.at(*ms);
                end.keys.renew(cipher(n as u8 + 2, OURS), at);
            }
            end
        }

        fn at(&self, ms: u64) -> Instant {
            self.begins + Duration::from_millis(ms)
        }

        fn takes(&mut self, key: u8, ms: u64) -> bool {
            let now = self.at(ms);
            self.keys.forget(now);
            let len = self.keys.open(&mut sealed(&cipher(key, THEIRS)), now);
            assert!(len == 0 || len == 4);
            len == 4
        }

        /// Which one it seals with.
        fn uses(&self, ms: u64) -> u8 {
            let token = sealed(self.keys.sealing(self.at(ms)));
            let opens = |key: &u8| cipher(*key, THEIRS).open(&mut token.clone()).is_some();
            [1, 2, 3].into_iter().find(opens).unwrap()
        }
    }

    /// Neither end uses a new key before the other has shown that it has it, or
    /// for a second. The old one is good for what the peer sends until then, but
    /// not for ever.
    #[test]
    fn a_new_key_takes_over_without_a_gap() {
        // The peer is slow: it still uses the old one.
        let mut end = End::new(&[100]);
        assert_eq!([100, 1_099, 1_100].map(|ms| end.uses(ms)), [1, 1, 2]);
        assert!(end.takes(1, 100) && end.takes(1, 10_099));
        assert!(!end.takes(1, 10_100));
        assert!(end.takes(2, 10_100) && !end.takes(3, 10_100));

        // The peer is first. What it sent before may come after.
        let mut end = End::new(&[100]);
        assert!(end.takes(2, 200));
        assert_eq!(end.uses(200), 2);
        assert!(end.takes(1, 1_199) && !end.takes(1, 1_200));
        assert_eq!(end.uses(1_200), 2);
    }

    /// The link's own key is good for nothing once there is one of the hosts',
    /// neither here nor from the peer. The next one is a change as any.
    #[test]
    fn the_first_key_of_the_hosts_holds_at_once() {
        let links_own = |first| BulkCipher::new(&[7; 64], first);
        let mut end = End::new(&[]);
        end.keys = Keys::new(links_own(OURS));
        let mut before = sealed(&links_own(THEIRS));
        assert_eq!(end.keys.open(&mut before.clone(), end.at(100)), 4);
        end.keys.renew(cipher(1, OURS), end.at(100));
        assert_eq!(end.uses(100), 1);
        assert_eq!(end.keys.open(&mut before, end.at(100)), 0);

        end.keys.renew(cipher(2, OURS), end.at(200));
        assert_eq!([200, 1_199, 1_200].map(|ms| end.uses(ms)), [1, 1, 2]);
        assert!(end.takes(1, 1_200) && end.takes(2, 1_200));
    }

    /// Two in a row, the second while the peer has not even the first.
    #[test]
    fn a_second_key_does_not_cut_the_first_off() {
        let mut end = End::new(&[100, 500]);
        assert_eq!(
            [500, 1_100, 1_499, 1_500].map(|ms| end.uses(ms)),
            [1, 2, 2, 3]
        );
        assert!([1, 2, 3].iter().all(|key| end.takes(*key, 600)));

        // Whoever uses the third has the second.
        let mut end = End::new(&[100, 500]);
        assert!(end.takes(3, 600));
        assert_eq!(end.uses(600), 3);
        assert!(end.takes(2, 1_599) && end.takes(1, 1_599));
        assert!(!end.takes(2, 1_600) && !end.takes(1, 1_600));
    }

    /// However often a host changes it, no more than a few are kept.
    #[test]
    fn many_keys_at_once_are_not_kept() {
        let mut end = End::new(&[]);
        for key in 0..100 {
            let at = end.at(u64::from(key));
            end.keys.renew(cipher(100 + key, OURS), at);
        }
        assert_eq!(end.keys.all().count(), 1 + BEFORE);
        assert!(end.takes(199, 100) && end.takes(196, 100) && !end.takes(195, 100));
    }

    /// What one copy finds out of a key the other knows.
    #[test]
    fn a_copy_knows_what_the_other_does() {
        let mut end = End::new(&[100]);
        let mut copy = End {
            begins: end.begins,
            keys: end.keys.clone(),
        };
        let at = end.at(150);
        end.keys.renew(cipher(3, OURS), at);
        assert!(copy.takes(2, 200));
        assert_eq!(end.uses(200), 2);
        assert!(!end.takes(1, 1_200) && end.takes(2, 1_200));
    }
}
