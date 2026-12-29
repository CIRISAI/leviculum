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
//!
//! Both ends have to agree on which of two keys is the newer one, or each goes
//! over to the one that the other gives up. Those for the whole link say it
//! themselves, by a number. They are newer than any for the streams alone, and of
//! those it is the order in which the host gave them.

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
/// How many there are at once for the whole link, and how many for the streams
/// alone. Of the first the link gives up its oldest before it takes a fifth.
const OF_EITHER_KIND: usize = 4;

/// The keys of a link, for the host that gives them and the session that uses
/// them.
pub(super) type SharedKeys = Arc<Mutex<Keys>>;

struct Key {
    cipher: BulkCipher,
    /// Its place among those for the whole link, by which the link says that the
    /// peer has it. `None` if nothing will say so.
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
    /// The newest first, never none.
    all: Arc<[Arc<Key>]>,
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

    /// Whether nothing under an older one is taken any more.
    fn stands_alone(&self, now: Instant) -> bool {
        let used = self.used.get().is_some_and(|at| now >= *at + COMES_WITHIN);
        used || self.number.is_none() && now >= self.since + OLD_KEY_UNTIL
    }
}

impl Keys {
    pub(super) fn new(cipher: BulkCipher) -> Self {
        Keys {
            all: Arc::new([Key::new(cipher, None, Instant::now())]),
        }
    }

    pub(super) fn shared(self) -> SharedKeys {
        Arc::new(Mutex::new(self))
    }

    /// Whether the peer may get one at any time that it would go over to, and
    /// nothing would say so.
    pub(super) fn may_come_unsaid(&self) -> bool {
        let mut newer = self.all.iter().take_while(|key| key.used.get().is_none());
        newer.any(|key| key.number.is_none() && key.cipher.is_under_a_host_key())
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
        let mut all = self.all.to_vec();
        self.make_room(&mut all, number.is_some(), now);
        all.retain(|key| goes_on || key.cipher.is_under_a_host_key());
        let at = all.iter().position(|key| key.number <= number);
        all.insert(at.unwrap_or(all.len()), Key::new(cipher, number, now));
        self.all = all.into();
    }

    /// Let there be no more of one kind than may be. The link says which of its
    /// own the peer is done with, always the oldest. Of the others it is the
    /// oldest but for the one that this end seals with and the very first, which
    /// may be the only one that the peer has.
    fn make_room(&self, all: &mut Vec<Arc<Key>>, of_the_link: bool, now: Instant) {
        let of_the_kind = |at: &usize| all[*at].number.is_some() == of_the_link;
        let of_the_kind: Vec<_> = (0..all.len()).filter(of_the_kind).collect();
        if of_the_kind.len() < OF_EITHER_KIND {
            return;
        }
        let sealing = self.place(now);
        let mut old = of_the_kind.into_iter().rev();
        let old = match of_the_link {
            true => old.next(),
            false => old.skip(1).find(|at| *at != sealing),
        };
        if let Some(old) = old {
            all.remove(old);
        }
    }

    /// The link has said that the peer has a key, and whether the peer uses it.
    pub(super) fn is_there(&self, number: u32, used: bool, now: Instant) {
        let Some(key) = self.all.iter().find(|key| key.number == Some(number)) else {
            return;
        };
        key.there.store(true, Ordering::Relaxed);
        if used {
            key.used.get_or_init(|| now);
        }
    }

    /// Drop those that nothing is taken under any more.
    pub(super) fn forget(&mut self, now: Instant) {
        let alone = self.all.iter().position(|key| key.stands_alone(now));
        let good = alone.map_or(self.all.len(), |at| at + 1);
        if good < self.all.len() {
            self.all = self.all[..good].into();
        }
    }

    /// What to seal with at `now`: the newest that the peer has, else the oldest.
    pub(super) fn sealing(&self, now: Instant) -> &BulkCipher {
        &self.all[self.place(now)].cipher
    }

    /// Where in the line that one is.
    fn place(&self, now: Instant) -> usize {
        let there = self.all.iter().position(|key| key.is_there(now));
        there.unwrap_or(self.all.len() - 1)
    }

    /// Those that a packet of the peer's may be under, the likeliest first: the
    /// last that it has gone over to, and then the newer ones.
    fn taken(&self) -> impl Iterator<Item = &Arc<Key>> {
        let last = self.all.iter().position(|key| key.used.get().is_some());
        let (newer, rest) = self.all.split_at(last.unwrap_or(0));
        let (last, older) = rest.split_at(1);
        last.iter().chain(newer).chain(older)
    }

    /// Open a packet of the peer's where it lies and say how long it is, 0 for
    /// what is none or under a key that is out of use.
    pub(super) fn open(&mut self, token: &mut [u8], now: Instant) -> usize {
        self.forget(now);
        for key in self.taken() {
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

    fn links_own(first: bool) -> BulkCipher {
        BulkCipher::new(&[7; 64], first)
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

        /// One for the whole link, of the number that the key has here.
        fn gets_for_all(&mut self, key: u8, ms: u64) {
            let at = self.at(ms);
            let number = Some(key.into());
            self.keys.renew(cipher(key, OURS), number, true, at);
        }

        /// With the link's own key, that is the first here.
        fn with_the_links() -> Self {
            let mut end = End::new(&[]);
            end.keys = Keys::new(links_own(OURS));
            end
        }

        /// Whether it seals with that at `ms`, and takes it.
        fn is_at_the_links(&mut self, ms: u64) -> [bool; 2] {
            let mut said = sealed(self.keys.sealing(self.at(ms)));
            let takes = &mut sealed(&links_own(THEIRS));
            let takes = self.keys.open(takes, self.at(ms)) > 0;
            [links_own(THEIRS).open(&mut said).is_some(), takes]
        }

        fn at(&self, ms: u64) -> Instant {
            self.begins + Duration::from_millis(ms)
        }

        fn takes(&mut self, key: u8, ms: u64) -> bool {
            let now = self.at(ms);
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
        let mut end = End::with_the_links();
        assert_eq!(end.is_at_the_links(100), [true; 2]);
        end.gets(1, 100);
        assert_eq!(end.uses(100), 1);
        assert_eq!(end.is_at_the_links(100), [false; 2]);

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
        assert_eq!(end.keys.all.len(), OF_EITHER_KIND);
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
            let mut end = End::with_the_links();
            end.keys.renew(cipher(1, OURS), Some(1), goes_on, end.at(0));
            // It is another that has come.
            end.keys.is_there(2, true, end.at(0));
            assert_eq!(end.is_at_the_links(60_000), [goes_on; 2]);
            end.keys.is_there(1, false, end.at(60_000));
            assert_eq!(end.uses(60_000), 1);
            // Its own packets show it, or the link says so.
            assert_eq!(end.is_at_the_links(90_000), [false, goes_on]);
            end.keys.is_there(1, true, end.at(90_000));
            assert_eq!(end.is_at_the_links(90_999), [false, goes_on]);
            assert_eq!(end.is_at_the_links(91_000), [false; 2]);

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

    /// In whatever order this end's host gives them, both ends have to go over to
    /// the same one: the highest number that the peer has.
    #[test]
    fn the_number_says_which_key_is_newer() {
        for order in [
            [1, 2, 3],
            [1, 3, 2],
            [2, 1, 3],
            [2, 3, 1],
            [3, 1, 2],
            [3, 2, 1],
        ] {
            for there in [
                [1, 2, 3],
                [1, 3, 2],
                [2, 1, 3],
                [2, 3, 1],
                [3, 1, 2],
                [3, 2, 1],
            ] {
                let mut end = End::with_the_links();
                for key in order {
                    end.gets_for_all(key, 0);
                }
                assert_eq!(end.is_at_the_links(50_000), [true; 2]);
                let mut newest = 0;
                for key in there {
                    end.keys.is_there(key.into(), false, end.at(50_000));
                    newest = newest.max(key);
                    assert_eq!(end.uses(50_000), newest, "{order:?} {there:?}");
                }
                // Whoever uses one uses none before it any more.
                assert!(end.takes(2, 50_000) && end.takes(1, 50_999));
                assert!(!end.takes(1, 51_000) && end.takes(2, 51_000) && end.takes(3, 51_000));
            }
        }
    }

    /// One for the whole link is newer than all for the streams alone, whichever
    /// came first. And with one for the streams alone the link's own is good for
    /// nothing at once, also if another is on its way.
    #[test]
    fn a_key_for_the_whole_link_comes_before_one_for_its_streams() {
        for streams_first in [true, false] {
            let mut end = End::with_the_links();
            if streams_first {
                end.gets(9, 0);
            }
            end.gets_for_all(1, 0);
            if !streams_first {
                assert_eq!(end.is_at_the_links(0), [true; 2]);
                end.gets(9, 0);
            }
            assert_eq!(end.is_at_the_links(0), [false; 2]);
            assert_eq!([0, 5_000].map(|ms| end.uses(ms)), [9; 2]);
            // The peer may get the one for the streams at any time.
            assert!(end.keys.may_come_unsaid());
            end.keys.is_there(1, true, end.at(5_000));
            assert!(!end.keys.may_come_unsaid());
            assert_eq!(end.uses(5_000), 1);
            assert!(end.takes(9, 5_999) && !end.takes(9, 6_000));
        }
    }

    /// The link takes a fifth of its own only when the peer is done with the
    /// oldest, and so does this. There is room for those of the streams besides.
    #[test]
    fn there_are_as_many_as_the_link_has() {
        let mut end = End::new(&[0, 0, 0]);
        for key in 11..=14 {
            end.gets_for_all(key, 0);
        }
        assert_eq!(end.keys.all.len(), 2 * OF_EITHER_KIND);
        for (key, old) in [(15, 11), (16, 12)] {
            end.gets_for_all(key, 0);
            assert!(!end.takes(old, 0));
        }
        assert!([1, 2, 3, 4, 13, 14, 15, 16]
            .iter()
            .all(|key| end.takes(*key, 0)));
        assert_eq!(end.keys.all.len(), 2 * OF_EITHER_KIND);
    }

    /// Most packets are under the last key that the peer has gone over to. That is
    /// tried first, however many newer ones it has not shown.
    #[test]
    fn the_likeliest_key_is_tried_first() {
        let tried = |end: &End| {
            let keys = end.keys.taken().map(|key| key.number.unwrap_or(0));
            keys.collect::<Vec<_>>()
        };
        let mut end = End::with_the_links();
        for key in 1..=3 {
            end.gets_for_all(key, 0);
        }
        assert_eq!(tried(&end), [3, 2, 1, 0]);
        assert_eq!(end.is_at_the_links(0), [true; 2]);
        assert_eq!(tried(&end), [0, 3, 2, 1]);
        assert!(end.takes(2, 0));
        assert_eq!(tried(&end), [2, 3, 1, 0]);
        assert!(end.takes(1, 0));
        assert_eq!(tried(&end), [2, 3, 1, 0]);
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
