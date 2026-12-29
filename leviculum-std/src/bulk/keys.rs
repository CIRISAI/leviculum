//! What a link's stream packets are sealed and opened with: the link's own key,
//! or one that the host gives, which it may change while streams run.
//!
//! The host at the other end does the same about when this one does. If it is a
//! key for the whole link, the nodes tell each other that they have it, and this
//! end goes over when it hears so of the peer. Of one for the streams alone
//! nothing on the wire says so. Then an end goes on under the old key until the
//! peer has shown that it has the new one, or until it should, and takes the old
//! one from the peer for a time. Not so for the link's own key there: once the
//! host has given one it is good for nothing, or the host's would not say who
//! can read a stream.

use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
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

/// The keys of a link, for the host that gives them and the session that uses
/// them.
pub(super) type SharedKeys = Arc<Mutex<Keys>>;

struct Key {
    cipher: BulkCipher,
    /// What the link calls it when it says that the peer has it. `None` if
    /// nothing will say so.
    number: Option<u32>,
    since: Instant,
    /// The link has said it.
    there: AtomicBool,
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
    fn new(cipher: BulkCipher, number: Option<u32>, now: Instant) -> Arc<Self> {
        Arc::new(Key {
            cipher,
            number,
            since: now,
            there: AtomicBool::new(false),
            used: OnceLock::new(),
        })
    }

    /// Whether the peer has it at `now`, as far as can be told.
    fn is_there(&self, now: Instant) -> bool {
        let said = match self.number {
            Some(_) => self.there.load(Ordering::Relaxed),
            None => now >= self.since + COMES_WITHIN,
        };
        said || self.used.get().is_some()
    }

    /// Whether nothing under the one before it is taken any more.
    fn stands_alone(&self, now: Instant) -> bool {
        let used = self.used.get().is_some_and(|at| now >= *at + COMES_WITHIN);
        used || self.number.is_none() && now >= self.since + OLD_KEY_UNTIL
    }
}

impl Keys {
    pub(super) fn new(cipher: BulkCipher) -> Self {
        Keys {
            newest: Key::new(cipher, None, Instant::now()),
            before: Default::default(),
        }
    }

    pub(super) fn shared(self) -> SharedKeys {
        Arc::new(Mutex::new(self))
    }

    fn all(&self) -> impl Iterator<Item = &Arc<Key>> {
        std::iter::once(&self.newest).chain(self.before.iter().flatten())
    }

    /// Whether the host gave one, and it is not the link's own.
    fn are_the_hosts(&self) -> bool {
        self.newest.cipher.is_under_a_host_key()
    }

    /// Whether the peer may get the newest at any time and nothing would say so.
    pub(super) fn may_come_unsaid(&self) -> bool {
        self.are_the_hosts() && self.newest.number.is_none()
    }

    /// From `now` on there is another. If the link says when the peer has it, it
    /// calls it by `number`. `goes_on`: the link's own is in use until then.
    pub(super) fn renew(
        &mut self,
        cipher: BulkCipher,
        number: Option<u32>,
        goes_on: bool,
        now: Instant,
    ) {
        self.forget(now);
        if self.before[BEFORE - 1].is_some() {
            self.make_room(now);
        }
        let goes_on = goes_on || self.are_the_hosts();
        let before = std::mem::replace(&mut self.newest, Key::new(cipher, number, now));
        if goes_on {
            self.before.rotate_right(1);
            self.before[0] = Some(before);
        }
    }

    /// Drop the oldest but for the one that this end seals with and the very
    /// first, which may be the only one that the peer has.
    fn make_room(&mut self, now: Instant) {
        let sealing = self.place(now);
        let old = (0..BEFORE - 1).rev().find(|before| before + 1 != sealing);
        let after = old.and_then(|old| self.before.get_mut(old..));
        if let Some(after) = after {
            after.rotate_left(1);
            self.before[BEFORE - 1] = None;
        }
    }

    /// The link has said that the peer has a key, and whether the peer uses it.
    pub(super) fn is_there(&self, number: u32, used: bool, now: Instant) {
        let Some(key) = self.all().find(|key| key.number == Some(number)) else {
            return;
        };
        key.there.store(true, Ordering::Relaxed);
        if used {
            key.used.get_or_init(|| now);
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
        let key = self.all().nth(self.place(now));
        &key.unwrap_or(&self.newest).cipher
    }

    /// Where in the line that one is.
    fn place(&self, now: Instant) -> usize {
        let there = self.all().position(|key| key.is_there(now));
        there.unwrap_or_else(|| self.all().count() - 1)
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
                end.gets(n as u8 + 2, *ms);
            }
            end
        }

        /// One for the streams alone.
        fn gets(&mut self, key: u8, ms: u64) {
            let at = self.at(ms);
            self.keys.renew(cipher(key, OURS), None, false, at);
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
            (1..200).find(opens).unwrap()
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
        end.gets(1, 100);
        assert_eq!(end.uses(100), 1);
        assert_eq!(end.keys.open(&mut before, end.at(100)), 0);

        end.gets(2, 200);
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

    /// However often a host changes it, no more than a few are kept: the one in
    /// use, the one that the peer may still use, and of the others the last.
    #[test]
    fn many_keys_at_once_are_not_kept() {
        let mut end = End::new(&[]);
        for key in 0..100 {
            end.gets(100 + key, u64::from(key));
        }
        assert_eq!(end.keys.all().count(), 1 + BEFORE);
        assert_eq!(end.uses(100), 1);
        assert!([1, 197, 198, 199].iter().all(|key| end.takes(*key, 100)));
        assert!(![100, 196].iter().any(|key| end.takes(*key, 100)));
        // One of them is there, and what the peer sent before may come after.
        let mut end = End::new(&[]);
        for key in 0..3 {
            end.gets(100 + key, 0);
        }
        assert!(end.takes(101, 0));
        for key in 3..9 {
            end.gets(100 + key, 0);
            assert_eq!(end.uses(0), 101);
        }
        assert!([1, 101, 107, 108].iter().all(|key| end.takes(*key, 0)));
    }

    /// For a key of the whole link this end waits for word that the peer has it,
    /// however long that takes, and gives nothing up before the peer uses it.
    #[test]
    fn the_link_says_when_the_peer_has_a_key() {
        for goes_on in [true, false] {
            let links_own = |first| BulkCipher::new(&[7; 64], first);
            let own = |end: &End, ms: u64| {
                let uses = sealed(end.keys.sealing(end.at(ms)));
                let takes = &mut sealed(&links_own(THEIRS));
                let takes = end.keys.open(takes, end.at(ms)) > 0;
                [links_own(THEIRS).open(&mut uses.clone()).is_some(), takes]
            };
            let mut end = End::new(&[]);
            end.keys = Keys::new(links_own(OURS));
            end.keys.renew(cipher(1, OURS), Some(1), goes_on, end.at(0));
            // It is another that has come.
            end.keys.is_there(2, true, end.at(0));
            end.keys.forget(end.at(60_000));
            assert_eq!(own(&end, 60_000), [goes_on; 2]);
            end.keys.is_there(1, false, end.at(60_000));
            assert_eq!(end.uses(60_000), 1);
            // Its own packets show it, or the link says so.
            end.keys.forget(end.at(90_000));
            assert_eq!(own(&end, 90_000), [false, goes_on]);
            end.keys.is_there(1, true, end.at(90_000));
            end.keys.forget(end.at(90_999));
            assert_eq!(own(&end, 90_999), [false, goes_on]);
            end.keys.forget(end.at(91_000));
            assert_eq!(own(&end, 91_000), [false; 2]);

            // The next one never comes, and the one after that does.
            end.keys
                .renew(cipher(2, OURS), Some(2), goes_on, end.at(91_000));
            end.keys
                .renew(cipher(3, OURS), Some(3), goes_on, end.at(91_000));
            assert_eq!(end.uses(200_000), 1);
            assert!(end.takes(3, 200_000));
            assert_eq!(end.uses(200_000), 3);
            assert!(end.takes(1, 200_999) && !end.takes(1, 201_000));
        }
    }

    /// What one copy finds out of a key the other knows.
    #[test]
    fn a_copy_knows_what_the_other_does() {
        let mut end = End::new(&[100]);
        let mut copy = End {
            begins: end.begins,
            keys: end.keys.clone(),
        };
        end.gets(3, 150);
        assert!(copy.takes(2, 200));
        assert_eq!(end.uses(200), 2);
        assert!(!end.takes(1, 1_200) && end.takes(2, 1_200));
    }
}
