//! A key that the hosts at both ends give a link (+ciris).
//!
//! A link's own key comes from an X25519 exchange. Who records the link today
//! and undoes that exchange one day, with a quantum computer, reads all of it.
//! Reticulum's link request has no room for an exchange that withstands one, and
//! no other Reticulum would know it. But the hosts have a link to talk over, and
//! may run a handshake of their own there. What that agrees on they hand to
//! their nodes ([`NodeCore::set_host_key`]). From then on all that is sealed on
//! the link is under a key made of theirs and the link's, and so is every proof
//! that a packet came in: who knows only one of the two opens nothing and forges
//! nothing.
//!
//! The wire stays as it is, the same tokens in the same packets, and a relay
//! passes them on as ever. There is one more kind of packet, by which the ends
//! go over to a key without losing anything: the hosts have it at different
//! times, and a peer may be of a version that knows nothing of it.
//!
//! - An end that is given a key says so in a packet under that key
//!   ([`PacketContext::LinkKey`]), its *sign*.
//! - It seals under the key once the peer has shown that it has it, by a sign or
//!   by anything else that is under it. Until then it goes on under the one
//!   before.
//! - Once the peer is seen to seal under it, what comes under the one before is
//!   taken for a second more, because packets overtake each other, and then no
//!   longer.
//! - A sign says whether its sender seals under the key or a newer one by now,
//!   and whether it has yet to see the same of the peer. That is answered. An end
//!   that has not seen it says so again, for every key that it has not seen it
//!   of, after ever longer pauses, for as long as the link is there: whoever holds
//!   the signs back only puts the key off.
//! - A sign that no key opens comes from a peer whose host was faster. It is
//!   kept for the key that this end's host gives next.
//!
//! What the reference says in the clear, the proof that a whole resource came in
//! and the question for one that was lost, is sealed under such a key as well:
//! it is made of the contents, and whoever has a guess at those could test it.
//!
//! Which key is newer the hosts say, by a number, and the number is in the key
//! that is made of it. So two ends that have a key in common agree on its place
//! among the others, in whatever order each was given them. An end that sees the
//! peer seal under one can count on it that the peer never goes back to an older
//! one, and give those up.
//!
//! So a link between two hosts of which only one gives it a key goes on as
//! before, and its host can tell ([`HostKeyState`]).
//!
//! [`NodeCore::set_host_key`]: crate::node::NodeCore::set_host_key

use alloc::vec::Vec;
use core::ops::Range;

use rand_core::CryptoRngCore;

use super::datagram::ReplayWindow;
use super::{Link, LinkError, LinkId, LinkState};
use crate::constants::{TOKEN_KEY_SIZE, TRUNCATED_HASHBYTES};
use crate::crypto::{decrypt_token, derive_key, hmac_sha256, verify_hmac};
use crate::packet::{packet_hash, PacketContext};

/// Bytes of the secret that the hosts at both ends of a link have for it.
pub const HOST_KEY_LEN: usize = 32;
/// What the keys made of it and of the link's own are for.
const INFO: &[u8] = b"leviculum link packets, link key and host key";
const PROOF_KEY_LEN: usize = 32;

/// How many keys a link knows at once, its own among them.
const MOST: usize = 4;
/// How long the one before is still taken, once the peer seals under the new
/// one (ms): a round trip, but no less and no more. It is the peer who says at
/// first how long a round trip is, or somebody who breaks the link's own key.
const LATE_MIN_MS: u64 = 1_000;
const LATE_MAX_MS: u64 = 10_000;
/// How long an end waits before it says again that it has a key, if it does not
/// hear the same: at first four round trips, but no less and no more, and then
/// twice as long each time.
const FIRST_PAUSE_MIN_MS: u64 = 500;
const FIRST_PAUSE_MAX_MS: u64 = 30_000;
/// At last as often as a slow link's keepalive goes out.
const PAUSE_MAX_MS: u64 = 360_000;
/// After so many the host hears that nothing came back.
const SIGNS_BEFORE_UNANSWERED: u8 = 5;

/// Whoever sends the sign seals under its key, or under a newer one.
const SEALS: u8 = 1;
/// It has not seen the peer do so, and asks for a sign.
const ASKS: u8 = 2;
/// The token of a sign: IV, one block, HMAC.
const SIGN_LEN: usize = 64;

/// The proof that a packet came in, under a key of the hosts': the first half
/// of the packet's hash and an HMAC-SHA256 over who proves it and all of the
/// hash. No other proof is as long.
pub(crate) const SEALED_PROOF_LEN: usize = TRUNCATED_HASHBYTES + 32;

/// How far a link has got with a key its hosts give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostKeyState {
    /// The peer has not shown yet that it has it too. All goes on under the key
    /// before, at first the link's own.
    Waiting,
    /// This end has said several times that it has it, and the peer has not
    /// shown that it seals under it. The peer's host has given its node no such
    /// key, the node's version does not know of them, or somebody on the way
    /// holds the peer's word back, or this end's. It may still come: this end
    /// goes on asking.
    Unanswered,
    /// The peer has it: all that this end sends is under it. The peer's packets
    /// may still come under the one before, and who has that one may make some.
    Sealing,
    /// And all that the peer sends. What comes under an older one is refused.
    Holds,
}

impl HostKeyState {
    /// Whether all that this end sends is under the key, so that nobody reads
    /// it who has only the link's own.
    pub const fn seals(self) -> bool {
        matches!(self, HostKeyState::Sealing | HostKeyState::Holds)
    }

    /// Whether all that comes from now on is under it too, so that nobody makes
    /// a packet of the peer's who has only the link's own.
    pub const fn holds(self) -> bool {
        matches!(self, HostKeyState::Holds)
    }
}

/// What a link's packets are sealed under.
struct Key {
    token: [u8; TOKEN_KEY_SIZE],
    /// What proofs are made with. The link's own has none: they are signed.
    proof: Option<[u8; PROOF_KEY_LEN]>,
    /// Its place among the hosts' keys. The link's own is older than any.
    number: Option<u32>,
    /// Until then packets are taken under it.
    until_ms: Option<u64>,
    /// None is any more. A resource may still be: it was sealed before, all at
    /// once, and the advertisement that its hash is from came in time.
    gone: bool,
}

/// The keys of a link besides its own.
#[derive(Default)]
pub(crate) struct HostKeys {
    /// The newest first and the link's own last. Empty if the host gave none.
    keys: Vec<Key>,
    /// Which of them this end seals under: the newest that the peer has shown.
    sealing: usize,
    /// Which the peer does, as far as it has shown. Never a newer one: who seals
    /// under a key has it.
    theirs: usize,
    /// How often this end has said that it has the newest, and when it does so
    /// again, of all that the peer may not have. `None` once the peer seals under
    /// the newest.
    signs: u8,
    again_ms: Option<u64>,
    /// The link's own goes as soon as the peer seals under a key of the hosts'.
    alone: bool,
    /// The peer's last sign that no key opened.
    early: Option<[u8; SIGN_LEN]>,
    /// The Channel messages that came under the link's own key at a node that
    /// does without that, and wait for one before them that is missing. The peer
    /// does not know that they are here.
    unproven: Vec<u16>,
    /// Which of the peer's datagrams have come under any of the hosts' keys.
    /// Whoever has the link's own could have made one with a number so high that
    /// all after it look late.
    datagrams: ReplayWindow,
}

/// What comes of a word about a key.
#[derive(Default)]
pub(crate) struct KeyNews {
    /// The link did not have it before.
    pub(crate) is_new: bool,
    /// Packets for the peer.
    pub(crate) signs: Vec<Vec<u8>>,
    /// To tell the host: how far the link has got with which of its keys.
    pub(crate) state: Option<(u32, HostKeyState)>,
}

/// Which key of the link a token is under.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Under {
    /// There is only one, and nobody has looked.
    TheOnly,
    /// The one at this place.
    Key(usize),
    /// None of them.
    Nothing,
}

impl Key {
    /// The one of that number that the hosts have, with the link's own in it.
    fn of(
        number: u32,
        host_key: &[u8; HOST_KEY_LEN],
        link_key: &[u8; TOKEN_KEY_SIZE],
        wire_id: &LinkId,
    ) -> Self {
        let mut both = [0; HOST_KEY_LEN + TOKEN_KEY_SIZE];
        both[..HOST_KEY_LEN].copy_from_slice(host_key);
        both[HOST_KEY_LEN..].copy_from_slice(link_key);
        let mut info = [0; INFO.len() + 4];
        info[..INFO.len()].copy_from_slice(INFO);
        info[INFO.len()..].copy_from_slice(&number.to_be_bytes());
        let mut out = [0; TOKEN_KEY_SIZE + PROOF_KEY_LEN];
        derive_key(&both, Some(wire_id.as_bytes()), Some(&info), &mut out);
        let (mut token, mut proof) = ([0; TOKEN_KEY_SIZE], [0; PROOF_KEY_LEN]);
        token.copy_from_slice(&out[..TOKEN_KEY_SIZE]);
        proof.copy_from_slice(&out[TOKEN_KEY_SIZE..]);
        Key {
            proof: Some(proof),
            number: Some(number),
            ..Self::the_links(token)
        }
    }

    fn the_links(token: [u8; TOKEN_KEY_SIZE]) -> Self {
        Key {
            token,
            proof: None,
            number: None,
            until_ms: None,
            gone: false,
        }
    }

    fn is_the_links(&self) -> bool {
        self.number.is_none()
    }

    /// The proof that the packet of that hash came in, by the initiator or not.
    fn proves(&self, by_initiator: bool, packet_hash: &[u8; 32]) -> Option<[u8; 32]> {
        Some(hmac_sha256(
            &self.proof?,
            &proven(by_initiator, packet_hash),
        ))
    }
}

fn proven(by_initiator: bool, packet_hash: &[u8; 32]) -> [u8; 33] {
    let mut said = [u8::from(by_initiator); 33];
    said[1..].copy_from_slice(packet_hash);
    said
}

impl HostKeys {
    /// Those that packets are taken under, with their places. The one that the
    /// peer seals under comes first, for most fit there, and then the newer ones.
    fn taken(&self) -> impl Iterator<Item = (usize, &Key)> {
        let (newer, rest) = self.keys.split_at(self.theirs.min(self.keys.len()));
        let rest = (self.theirs..).zip(rest);
        let (first, older) = (rest.clone().take(1), rest.skip(1));
        let all = first.chain(newer.iter().enumerate()).chain(older);
        all.filter(|(_, key)| !key.gone)
    }

    /// Put one where its number belongs, and say where that is and whether it is
    /// new. `None` for one that is older than what the link is under by now: it
    /// is good for nothing.
    fn add(
        &mut self,
        key: Key,
        links_own: &[u8; TOKEN_KEY_SIZE],
    ) -> Result<Option<(usize, bool)>, LinkError> {
        if self.keys.is_empty() {
            self.keys.push(Key::the_links(*links_own));
        }
        // The link's own is not there any more once there were enough others. One
        // that is older than all that are left still belongs behind them.
        let is_older = |other: &Key| other.number <= key.number;
        let at = self.keys.iter().position(is_older);
        let at = at.unwrap_or(self.keys.len());
        if at > self.sealing {
            return Ok(None);
        }
        if self.keys[at].number == key.number {
            let same = self.keys[at].token == key.token;
            let known = same.then_some(Some((at, false)));
            return known.ok_or(LinkError::HostKeyNumberTaken);
        }
        if self.keys.len() >= MOST {
            // The peer may have gone over to any of the others.
            let gone = self.keys.iter().rposition(|key| key.gone);
            self.keys.remove(gone.ok_or(LinkError::TooManyHostKeys)?);
        }
        self.keys.insert(at, key);
        self.sealing += 1;
        self.theirs += 1;
        Ok(Some((at, true)))
    }

    /// The peer has the key at that place, and seals under it or not yet.
    /// Returns how far the link has got if that is news.
    fn heard(
        &mut self,
        at: usize,
        seals: bool,
        now_ms: u64,
        late_ms: u64,
    ) -> Option<(u32, HostKeyState)> {
        let before = self.in_use();
        self.sealing = self.sealing.min(at);
        if seals {
            self.theirs = self.theirs.min(at);
            for key in &mut self.keys[at + 1..] {
                let at_once = self.alone && key.is_the_links();
                let late_ms = if at_once { 0 } else { late_ms };
                key.until_ms.get_or_insert(now_ms.saturating_add(late_ms));
            }
            self.let_go(now_ms);
            if at == 0 {
                self.again_ms = None;
            }
        }
        self.in_use().filter(|_| self.in_use() != before)
    }

    /// Give up the keys whose time is over.
    fn let_go(&mut self, now_ms: u64) {
        for key in &mut self.keys {
            key.gone |= key.until_ms.is_some_and(|until| now_ms >= until);
        }
    }

    /// How far the link has got with the key that this end seals under, if that
    /// is one of the hosts'.
    fn in_use(&self) -> Option<(u32, HostKeyState)> {
        let number = self.keys.get(self.sealing)?.number?;
        let state = match self.theirs <= self.sealing {
            true => HostKeyState::Holds,
            false => HostKeyState::Sealing,
        };
        Some((number, state))
    }

    /// The same, or if it is none of the hosts', how far with the newest.
    fn state(&self) -> Option<(u32, HostKeyState)> {
        let newest = self.keys.first()?.number?;
        let unanswered = self.theirs > 0 && self.signs >= SIGNS_BEFORE_UNANSWERED;
        match self.in_use().filter(|_| self.sealing > 0 || !unanswered) {
            None if unanswered => Some((newest, HostKeyState::Unanswered)),
            None => Some((newest, HostKeyState::Waiting)),
            in_use => in_use,
        }
    }

    /// The key a sign is under and what it says.
    fn read(&self, sign: &[u8]) -> Option<(usize, u8)> {
        let mut said = [0; SIGN_LEN];
        let room = said.get_mut(..sign.len())?;
        self.taken()
            .filter(|(_, key)| !key.is_the_links())
            .find(|(_, key)| decrypt_token(&key.token, sign, room).is_ok_and(|len| len > 0))
            .map(|(at, _)| (at, room[0]))
    }

    /// What there is on the heap.
    pub(crate) fn heap_bytes(&self) -> usize {
        core::mem::size_of::<Self>()
            + self.keys.capacity() * core::mem::size_of::<Key>()
            + self.unproven.capacity() * core::mem::size_of::<u16>()
    }
}

impl Link {
    /// Which key of the hosts' the link is under and how far it has got with
    /// that. If it is under none yet, the newest. `None`: the host gave none.
    pub fn host_key_state(&self) -> Option<(u32, HostKeyState)> {
        self.host_keys.as_ref()?.state()
    }

    /// The hosts' keys, if there are any.
    fn given(&self) -> Option<&HostKeys> {
        self.host_keys.as_deref().filter(|k| !k.keys.is_empty())
    }

    /// What this end seals under.
    fn sealing(&self) -> Option<&Key> {
        self.given().and_then(|keys| keys.keys.get(keys.sealing))
    }

    /// What this end seals tokens under: the link's own key, or one of the
    /// hosts'.
    ///
    /// Format: [hmac/signing (32)][encryption (32)], as Python Reticulum's
    /// `Token` has it.
    pub(super) fn token_key(&self) -> Option<[u8; TOKEN_KEY_SIZE]> {
        self.sealing().map(|key| key.token).or(self.link_key)
    }

    /// What a token of the peer's may be under, the likeliest first.
    pub(super) fn token_keys_taken(&self) -> impl Iterator<Item = &[u8; TOKEN_KEY_SIZE]> {
        let given = self.given();
        let own = self.link_key.iter().filter(move |_| given.is_none());
        let taken = given.into_iter().flat_map(|keys| keys.taken());
        taken.map(|(_, key)| &key.token).chain(own)
    }

    /// What a resource of the peer's may be under: also what no packet is any
    /// more, for it was sealed all at once. Not the link's own, though, if the
    /// host wants nothing under that alone.
    pub(crate) fn resource_keys(&self) -> Vec<[u8; TOKEN_KEY_SIZE]> {
        let Some(keys) = self.given() else {
            return self.link_key.into_iter().collect();
        };
        let is_out = |key: &&Key| keys.alone && key.is_the_links() && key.gone;
        let all = keys.keys.iter().filter(|key| !is_out(key));
        all.map(|key| key.token).collect()
    }

    /// Whether a resource that was sealed under that key while the link went on
    /// may still go out. One under the link's own may not once there is a better
    /// one to seal under.
    pub(crate) fn still_seals(&self, token_key: &[u8; TOKEN_KEY_SIZE]) -> bool {
        let sealing = self.sealing();
        let of_the_hosts = sealing.is_some_and(|key| !key.is_the_links());
        self.resource_keys().contains(token_key)
            && of_the_hosts != (self.link_key.as_ref() == Some(token_key))
    }

    /// Whether this end seals under a key of the hosts'.
    pub(super) fn seals_under_a_hosts_key(&self) -> bool {
        self.sealing().is_some_and(|key| !key.is_the_links())
    }

    /// Whether what the peer says with the link's own key alone, a signed proof
    /// or something in the clear, is still good for anything. If not, all that
    /// this end sends is under a key of the hosts' too.
    pub(crate) fn takes_its_own_key(&self) -> bool {
        self.given()
            .is_none_or(|keys| keys.taken().any(|(_, key)| key.is_the_links()))
    }

    /// Give up the keys whose time is over.
    pub(crate) fn let_old_keys_go(&mut self, now_ms: u64) {
        if let Some(keys) = self.host_keys.as_mut() {
            keys.let_go(now_ms);
            self.drop_unproven();
        }
    }

    /// The Channel has the message in that packed envelope. Whether the peer may
    /// hear that it is here.
    ///
    /// One `is_exposed` that is new and has to be kept for later, and came under the
    /// link's own key at a node that does without that. As long as another is
    /// missing before it the peer does not hear of it ([`Self::proves_now`]). If the
    /// link's own key is out of use by then the Channel does not have it any more:
    /// whoever has that key may have made it, and the peer says again what it has no
    /// proof of.
    pub(crate) fn may_prove(&mut self, envelope: &[u8], is_exposed: bool) -> bool {
        let Some(sequence) = super::channel::sequence_of(envelope) else {
            return false;
        };
        if is_exposed {
            let keys = self.host_keys.get_or_insert_default();
            keys.unproven.push(sequence);
        }
        let keys = self.host_keys.as_deref();
        !keys.is_some_and(|keys| keys.unproven.contains(&sequence))
    }

    /// The hashes of the packets that brought those of them for which nothing is
    /// missing any more. They are as good as handed on, only that the host may have
    /// no room yet.
    pub(crate) fn proves_now(&mut self) -> Vec<[u8; 32]> {
        let mut due = Vec::new();
        let keys = self.host_keys.as_mut().filter(|k| !k.unproven.is_empty());
        let (Some(keys), Some(channel)) = (keys, &self.channel) else {
            return due;
        };
        for (sequence, hash) in channel.in_order() {
            let waits = |other: &u16| *other == sequence;
            if let Some(at) = keys.unproven.iter().position(waits) {
                keys.unproven.swap_remove(at);
                due.push(hash);
            }
        }
        due
    }

    fn drop_unproven(&mut self) {
        if self.takes_its_own_key() {
            return;
        }
        if let (Some(keys), Some(channel)) = (&mut self.host_keys, &mut self.channel) {
            channel.forget_kept(&core::mem::take(&mut keys.unproven));
        }
    }

    /// The peer has the key at that place, and seals under it or not yet.
    fn heard(&mut self, at: usize, seals: bool, now_ms: u64) -> Option<(u32, HostKeyState)> {
        let late_ms = self.late_ms();
        let news = self.host_keys.as_mut()?.heard(at, seals, now_ms, late_ms);
        self.drop_unproven();
        news
    }

    /// Which key a packet of the peer's with that payload is under.
    pub(crate) fn key_of(&self, context: PacketContext, token: &[u8]) -> Under {
        use PacketContext::{Bulk, Keepalive, Resource, Unknown};
        let Some(keys) = self.given().filter(|keys| keys.taken().count() > 1) else {
            return Under::TheOnly;
        };
        // A piece of a token, sealed otherwise, or not at all.
        let other = matches!(context, Resource | Bulk | Keepalive | Unknown(_));
        let Some((said, mac)) = token.split_last_chunk::<32>().filter(|_| !other) else {
            return Under::Nothing;
        };
        let fits = |(_, key): &(usize, &Key)| verify_hmac(&key.token[..32], said, mac);
        match keys.taken().find(fits) {
            Some((at, _)) => Under::Key(at),
            None => Under::Nothing,
        }
    }

    /// Whether that is the link's own key.
    pub(crate) fn is_its_own(&self, under: Under) -> bool {
        match (self.given(), under) {
            (None, _) => true,
            (Some(keys), Under::Key(at)) => keys.keys.get(at).is_some_and(Key::is_the_links),
            // The only one that is left, or none.
            _ => false,
        }
    }

    /// Which datagrams have come that were sealed as this one is.
    pub(crate) fn datagrams_seen(&mut self, under: Under) -> &mut ReplayWindow {
        let own = self.is_its_own(under);
        match self.host_keys.as_mut().filter(|_| !own) {
            Some(keys) => &mut keys.datagrams,
            None => &mut self.datagrams.window,
        }
    }

    /// The token key that [`Self::key_of`] named.
    pub(super) fn token_key_at(&self, under: Under) -> Option<[u8; TOKEN_KEY_SIZE]> {
        match under {
            Under::TheOnly => self.token_keys_taken().next().copied(),
            Under::Key(at) => self.given()?.keys.get(at).map(|key| key.token),
            Under::Nothing => None,
        }
    }

    /// The peer sealed a packet under that key, and no sign.
    pub(crate) fn heard_under(&mut self, under: Under, now_ms: u64) -> Option<(u32, HostKeyState)> {
        let Under::Key(at) = under else { return None };
        self.heard(at, true, now_ms)
    }

    fn late_ms(&self) -> u64 {
        self.rtt_ms().clamp(LATE_MIN_MS, LATE_MAX_MS)
    }

    /// How long after its last sign, one of so many, this end gives another.
    fn pause_ms(&self, signs: u8) -> u64 {
        let first = self.rtt_ms().saturating_mul(4);
        let first = first.clamp(FIRST_PAUSE_MIN_MS, FIRST_PAUSE_MAX_MS);
        let twice = u32::from(signs.saturating_sub(1)).min(16);
        (first << twice).min(PAUSE_MAX_MS)
    }

    /// The host has agreed on this key with the host at the other end. `alone`:
    /// the link's own goes as soon as it can. Given again it is only said again,
    /// if the peer does not seal under it. `None` for one that is older than what
    /// the link is under by now.
    pub(crate) fn give_host_key(
        &mut self,
        number: u32,
        host_key: &[u8; HOST_KEY_LEN],
        now_ms: u64,
        alone: bool,
        rng: &mut impl CryptoRngCore,
    ) -> Result<Option<KeyNews>, LinkError> {
        if !matches!(self.state, LinkState::Active | LinkState::Stale) {
            return Err(LinkError::InvalidState);
        }
        let own = self.link_key.ok_or(LinkError::InvalidState)?;
        let key = Key::of(number, host_key, &own, &self.id);
        let pause_ms = self.pause_ms(1);
        let keys = self.host_keys.get_or_insert_default();
        keys.alone = alone;
        keys.let_go(now_ms);
        let Some((at, is_new)) = keys.add(key, &own)? else {
            return Ok(None);
        };
        if keys.theirs > at {
            keys.signs = 1;
            keys.again_ms = Some(now_ms.saturating_add(pause_ms));
        }
        let mut state = None;
        if let Some(early) = keys.early.filter(|early| keys.read(early).is_some()) {
            let under = Under::Key(at);
            let says = !self.is_out_of_place_under(under, PacketContext::LinkKey, &early);
            let keys = self.host_keys.get_or_insert_default();
            keys.early = None;
            if let Some((at, said)) = keys.read(&early).filter(|_| says) {
                state = self.heard(at, said & SEALS != 0, now_ms);
            }
        }
        // One that the peer is known to seal under needs no word.
        let open = self.given().is_some_and(|keys| keys.theirs > at);
        let signs = self.build_signs(at..at + usize::from(open), rng);
        Ok(Some(KeyNews {
            is_new,
            signs,
            state,
        }))
    }

    /// A sign of the peer's has come.
    pub(crate) fn take_sign(
        &mut self,
        sign: &[u8],
        now_ms: u64,
        rng: &mut impl CryptoRngCore,
    ) -> KeyNews {
        let read = self.given().and_then(|keys| keys.read(sign));
        let Some((at, said)) = read else {
            if let Ok(sign) = sign.try_into() {
                self.host_keys.get_or_insert_default().early = Some(sign);
            }
            return KeyNews::default();
        };
        let state = self.heard(at, said & SEALS != 0, now_ms);
        let asked = said & ASKS != 0;
        KeyNews {
            signs: self.build_signs(at..at + usize::from(asked), rng),
            state,
            ..KeyNews::default()
        }
    }

    /// Say again which keys this end has that the peer may not have, if it is
    /// time to.
    pub(crate) fn sign_again(&mut self, now_ms: u64, rng: &mut impl CryptoRngCore) -> KeyNews {
        let due = |keys: &HostKeys| keys.again_ms.is_some_and(|again| now_ms >= again);
        let Some(signs) = self.given().filter(|k| due(k)).map(|k| k.signs) else {
            return KeyNews::default();
        };
        let signs = signs.saturating_add(1);
        let pause_ms = self.pause_ms(signs);
        let keys = self.host_keys.get_or_insert_default();
        keys.signs = signs;
        keys.again_ms = Some(now_ms.saturating_add(pause_ms));
        let newest = keys.keys.first().and_then(|key| key.number);
        let theirs = keys.theirs;
        let unanswered = signs == SIGNS_BEFORE_UNANSWERED;
        KeyNews {
            state: newest
                .filter(|_| unanswered)
                .map(|number| (number, HostKeyState::Unanswered)),
            signs: self.build_signs(0..theirs, rng),
            ..KeyNews::default()
        }
    }

    /// When [`Self::sign_again`] has something to do.
    pub(crate) fn sign_due_ms(&self) -> Option<u64> {
        self.host_keys.as_ref()?.again_ms
    }

    /// Packets that say that this end has the keys at those places.
    fn build_signs(&self, of: Range<usize>, rng: &mut impl CryptoRngCore) -> Vec<Vec<u8>> {
        of.filter_map(|at| self.build_sign(at, rng).ok()).collect()
    }

    fn build_sign(&self, at: usize, rng: &mut impl CryptoRngCore) -> Result<Vec<u8>, LinkError> {
        if !matches!(self.state, LinkState::Active | LinkState::Stale) {
            return Err(LinkError::InvalidState);
        }
        let keys = self.given().ok_or(LinkError::InvalidState)?;
        let key = keys.keys.get(at).ok_or(LinkError::InvalidState)?;
        let mut says = 0;
        if keys.sealing <= at {
            says |= SEALS;
        }
        if keys.theirs > at {
            says |= ASKS;
        }
        self.encode_data_packet_under(&key.token, &[says], PacketContext::LinkKey, rng)
    }

    /// The proof for the peer that its packet of that hash came in: one under
    /// the hosts' key if this end seals under that, else a signed one.
    pub fn build_data_proof_packet(&self, packet_hash: &[u8; 32]) -> Result<Vec<u8>, LinkError> {
        let mac = self
            .sealing()
            .and_then(|key| key.proves(self.initiator, packet_hash));
        let Some(mac) = mac else {
            let signing_key = self.proof_signing_key().ok_or(LinkError::NoIdentity)?;
            return self.build_data_proof_packet_with_signing_key(packet_hash, signing_key);
        };
        let mut proof = [0; SEALED_PROOF_LEN];
        proof[..TRUNCATED_HASHBYTES].copy_from_slice(&packet_hash[..TRUNCATED_HASHBYTES]);
        proof[TRUNCATED_HASHBYTES..].copy_from_slice(&mac);
        self.assemble_data_proof_packet(&proof)
    }

    /// Which key of the hosts' the peer's proof for the packet of that hash is
    /// under.
    pub(crate) fn key_of_proof(&self, proof: &[u8], packet_hash: &[u8; 32]) -> Under {
        let proves = |key: &Key| {
            let mac = key.proof.as_ref().zip(proof.get(TRUNCATED_HASHBYTES..));
            mac.is_some_and(|(key, mac)| {
                verify_hmac(key, &proven(!self.initiator, packet_hash), mac)
            })
        };
        let mut taken = self.given().into_iter().flat_map(|keys| keys.taken());
        match taken.find(|(_, key)| proves(key)) {
            Some((at, _)) if proof.len() == SEALED_PROOF_LEN => Under::Key(at),
            _ => Under::Nothing,
        }
    }

    /// The question for the proof that the peer has got a resource whole, whose
    /// proof is `expected`: by the hash of the packet that it would be in
    /// otherwise, as the reference asks, and sealed by that of the resource.
    pub(crate) fn build_proof_request(
        &self,
        expected: &[u8],
        rng: &mut impl CryptoRngCore,
    ) -> Result<Vec<u8>, LinkError> {
        if self.seals_under_a_hosts_key() {
            let resource_hash = expected.get(..32).ok_or(LinkError::InvalidState)?;
            let context = PacketContext::CacheRequest;
            return self.build_data_packet_with_context(resource_hash, context, rng);
        }
        let proof = self.build_proof_packet_with_context(expected, PacketContext::ResourcePrf)?;
        self.build_raw_data_packet(&packet_hash(&proof), PacketContext::CacheRequest)
    }

    /// The proof that the peer asks for in that request, if this end has it.
    pub(crate) fn resource_proof_asked_for(&self, request: &[u8]) -> Option<&[u8]> {
        let mut said = alloc::vec![0; request.len()];
        let in_the_clear = request.len() == 32;
        let asked = if !in_the_clear {
            let len = self.decrypt(request, &mut said).ok()?;
            &said[..len]
        } else if self.takes_its_own_key() {
            request
        } else {
            return None;
        };
        let mut concluded = self.concluded_resources.iter();
        concluded.find_map(|c| {
            let (packet_hash, proof) = c.proof.as_ref()?;
            let name = if in_the_clear {
                packet_hash
            } else {
                &c.resource_hash
            };
            (name[..] == *asked).then_some(&proof[..])
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::DestinationHash;
    use rand_core::OsRng;

    /// Both ends have to make the same of the two halves, whichever version of
    /// this each of them has. The sign and the proof are not from here: keys by
    /// RFC 5869 out of the hosts' and the link's, with the link's id as the salt
    /// and the number after what they are for, then AES-256-CBC and HMAC-SHA256, by
    /// Python's `hashlib` and `cryptography`.
    #[test]
    fn a_sign_and_a_proof_are_as_others_make_them() {
        let sign = [
            0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5,
            0xd6, 0xd7, 0x36, 0xf5, 0x2e, 0x0a, 0x6d, 0x72, 0xad, 0x30, 0x18, 0x57, 0xf7, 0xbd,
            0xd3, 0xf9, 0x28, 0x09, 0x77, 0x16, 0x02, 0x60, 0x04, 0x92, 0x03, 0x3b, 0xef, 0x47,
            0x74, 0xfd, 0x85, 0x15, 0x4b, 0x4b, 0x61, 0x57, 0xdd, 0xf6, 0xc5, 0xd7, 0x57, 0x29,
            0xad, 0x35, 0x11, 0xa9, 0x0c, 0x3f, 0x3e, 0x1b,
        ];
        let packet_hash = [
            0x1c, 0x71, 0xdf, 0x3a, 0x28, 0xcc, 0x88, 0x57, 0x24, 0x67, 0xbb, 0x33, 0xcf, 0x06,
            0x80, 0x36, 0xdf, 0x19, 0xe2, 0x48, 0x54, 0x39, 0x7e, 0x1a, 0x1e, 0xf7, 0xc2, 0x1f,
            0xae, 0x24, 0xa9, 0x72,
        ];
        let proof = [
            0xc2, 0xb3, 0xa3, 0xb1, 0x1e, 0x5d, 0xcd, 0x30, 0x9f, 0xbd, 0xeb, 0x30, 0xec, 0x2f,
            0x0c, 0x0d, 0x6e, 0x49, 0xbb, 0x16, 0xc8, 0x05, 0x2a, 0x23, 0x4b, 0x7e, 0x6e, 0x71,
            0xc9, 0xf2, 0xa1, 0x83,
        ];
        let link_key = core::array::from_fn(|n| n as u8);
        let wire_id = LinkId::new(core::array::from_fn(|n| 100 + n as u8));
        let key = Key::of(5, &[7; HOST_KEY_LEN], &link_key, &wire_id);
        let mut said = [0; SIGN_LEN];
        assert_eq!(decrypt_token(&key.token, &sign, &mut said), Ok(1));
        assert_eq!(said[0], SEALS | ASKS);
        assert_eq!(key.proves(true, &packet_hash), Some(proof));
        assert_ne!(key.proves(false, &packet_hash), Some(proof));
        let other = Key::of(6, &[7; HOST_KEY_LEN], &link_key, &wire_id);
        assert!(decrypt_token(&other.token, &sign, &mut said).is_err());
    }

    /// An end of a link that is up.
    fn end(initiator: bool) -> Link {
        let mut link = Link::new_outgoing(DestinationHash::new([7; 16]), &mut OsRng);
        link.initiator = initiator;
        link.state = LinkState::Active;
        link.set_link_key_for_test([9; TOKEN_KEY_SIZE]);
        link
    }

    fn give(link: &mut Link) -> KeyNews {
        let given = link.give_host_key(1, &[1; HOST_KEY_LEN], 0, false, &mut OsRng);
        given.unwrap().unwrap()
    }

    /// Only the peer's own sign says anything of the peer, also one that came
    /// before its key.
    #[test]
    fn an_early_sign_is_looked_at_like_any_other() {
        for (sealed_by, says) in [(true, None), (false, Some((1, HostKeyState::Sealing)))] {
            let sign = give(&mut end(sealed_by)).signs.remove(0);
            let sign = &sign[sign.len() - SIGN_LEN..];
            let mut link = end(true);
            assert_eq!(link.take_sign(sign, 0, &mut OsRng).state, None);
            assert_eq!(give(&mut link).state, says, "sealed by {sealed_by}");
        }
    }

    /// A datagram's number is looked up among those that were sealed as it is,
    /// also when there is no other key left.
    #[test]
    fn the_hosts_keys_have_their_own_numbers() {
        let mut link = end(true);
        give(&mut link);
        let (hosts, links) = (Under::Key(0), Under::Key(1));
        for (under, is_new) in [
            (links, true),
            (hosts, true),
            (links, false),
            (Under::TheOnly, false),
        ] {
            assert_eq!(link.datagrams_seen(under).accept(7), is_new);
        }
    }
}
