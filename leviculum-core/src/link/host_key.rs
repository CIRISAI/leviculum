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
//! - A sign says whether its sender seals under the key by now, and whether it
//!   has yet to see the same of the peer. That is answered, and said again for a
//!   while if it is not.
//! - A sign that no key opens comes from a peer whose host was faster. It is
//!   kept for the key that this end's host gives next.
//!
//! So a link between two hosts of which only one gives it a key goes on as
//! before, and its host can tell ([`HostKeyState`]).
//!
//! [`NodeCore::set_host_key`]: crate::node::NodeCore::set_host_key

use alloc::vec::Vec;

use rand_core::CryptoRngCore;

use super::{Link, LinkError, LinkId, LinkState};
use crate::constants::{TOKEN_KEY_SIZE, TRUNCATED_HASHBYTES};
use crate::crypto::{decrypt_token, derive_key, hmac_sha256, verify_hmac};
use crate::packet::PacketContext;

/// Bytes of the secret that the hosts at both ends of a link have for it.
pub const HOST_KEY_LEN: usize = 32;
/// What the keys made of it and of the link's own are for.
const INFO: &[u8] = b"leviculum link packets, link key and host key";
const PROOF_KEY_LEN: usize = 32;

/// How many keys a link knows at once, its own among them.
const MOST: usize = 4;
/// How long the one before is still taken, once the peer seals under the new
/// one (ms). Longer on a link whose round trip is.
const LATE_MS: u64 = 1_000;
/// How often an end says that it has a key, if it does not hear the same. The
/// pause after the first is four round trips or this long, and doubles.
const SIGNS: u8 = 8;
const PAUSE_MIN_MS: u64 = 500;
/// After so many the host hears that nothing came back.
const SIGNS_BEFORE_UNANSWERED: u8 = 5;

/// Whoever sends the sign seals under its key.
const SEALS: u8 = 1;
/// It has not seen the peer do so, and asks for a sign.
const ASKS: u8 = 2;
/// The token of a sign: IV, one block, HMAC.
const SIGN_LEN: usize = 64;

/// The proof that a packet came in, under a key of the hosts': the first half
/// of the packet's hash and an HMAC-SHA256 over who proves it and all of the
/// hash. No other proof is as long.
pub(crate) const SEALED_PROOF_LEN: usize = TRUNCATED_HASHBYTES + 32;

/// How far a link has got with the key its hosts give it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
#[non_exhaustive]
pub enum HostKeyState {
    /// The host has not given one.
    None,
    /// The peer has not shown yet that it has it too. All goes on under the key
    /// before, at first the link's own.
    Waiting,
    /// The same, and several signs went unanswered. The peer's host has given
    /// its node no such key, the node's version does not know of them, or
    /// somebody on the way holds the signs back. It may still come.
    Unanswered,
    /// The peer has it: all that this end sends is under it.
    Sealing,
    /// And all that the peer sends. What comes under an older one is refused.
    Holds,
}

impl HostKeyState {
    /// Whether all that this end sends is under the key.
    pub const fn seals(self) -> bool {
        matches!(self, HostKeyState::Sealing | HostKeyState::Holds)
    }
}

/// What a link's packets are sealed under.
struct Key {
    token: [u8; TOKEN_KEY_SIZE],
    /// What proofs are made with. The link's own has none: they are signed.
    proof: Option<[u8; PROOF_KEY_LEN]>,
    /// The first that the host gave is 1.
    number: u32,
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
    /// Which the peer does, as far as it has shown.
    theirs: usize,
    /// How often this end has said that it has the newest, and when it does so
    /// again.
    signs: u8,
    again_ms: Option<u64>,
    /// The link's own goes as soon as the peer seals under a key of the hosts'.
    alone: bool,
    /// The peer's last sign that no key opened.
    early: Option<[u8; SIGN_LEN]>,
}

/// What comes of a word about a key.
#[derive(Default)]
pub(crate) struct KeyNews {
    /// A packet for the peer.
    pub(crate) sign: Option<Vec<u8>>,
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
    fn of(
        host_key: &[u8; HOST_KEY_LEN],
        link_key: &[u8; TOKEN_KEY_SIZE],
        wire_id: &LinkId,
    ) -> Self {
        let mut both = [0; HOST_KEY_LEN + TOKEN_KEY_SIZE];
        both[..HOST_KEY_LEN].copy_from_slice(host_key);
        both[HOST_KEY_LEN..].copy_from_slice(link_key);
        let mut out = [0; TOKEN_KEY_SIZE + PROOF_KEY_LEN];
        derive_key(&both, Some(wire_id.as_bytes()), Some(INFO), &mut out);
        let (mut token, mut proof) = ([0; TOKEN_KEY_SIZE], [0; PROOF_KEY_LEN]);
        token.copy_from_slice(&out[..TOKEN_KEY_SIZE]);
        proof.copy_from_slice(&out[TOKEN_KEY_SIZE..]);
        Self::new(token, Some(proof))
    }

    fn new(token: [u8; TOKEN_KEY_SIZE], proof: Option<[u8; PROOF_KEY_LEN]>) -> Self {
        Key {
            token,
            proof,
            number: 0,
            until_ms: None,
            gone: false,
        }
    }

    fn is_the_links(&self) -> bool {
        self.proof.is_none()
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
    /// Those that packets are taken under, with their places.
    fn taken(&self) -> impl Iterator<Item = (usize, &Key)> {
        self.keys.iter().enumerate().filter(|(_, key)| !key.gone)
    }

    /// The number of the newest.
    fn given(&self) -> u32 {
        self.keys.first().map_or(0, |newest| newest.number)
    }

    /// One more, before all others. `false` if it is the newest already.
    fn add(&mut self, mut key: Key, links_own: &[u8; TOKEN_KEY_SIZE]) -> bool {
        match self.keys.first() {
            Some(newest) if newest.token == key.token => return false,
            Some(_) => {}
            None => self.keys.push(Key::new(*links_own, None)),
        }
        key.number = self.given().saturating_add(1);
        self.keys.insert(0, key);
        self.sealing += 1;
        self.theirs += 1;
        if self.keys.len() > MOST {
            // The oldest that neither end still seals under.
            let needed = [self.sealing, self.theirs];
            if let Some(old) = (0..=MOST).rev().find(|at| !needed.contains(at)) {
                self.keys.remove(old);
                self.sealing -= usize::from(self.sealing > old);
                self.theirs -= usize::from(self.theirs > old);
            }
        }
        true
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

    /// How far the link has got with the key that this end seals under.
    fn in_use(&self) -> Option<(u32, HostKeyState)> {
        let key = self.keys.get(self.sealing)?;
        let state = match self.theirs <= self.sealing {
            true => HostKeyState::Holds,
            false => HostKeyState::Sealing,
        };
        Some((key.number, state))
    }

    /// And with the newest.
    fn state(&self) -> HostKeyState {
        match self.in_use() {
            None => HostKeyState::None,
            Some((_, state)) if self.sealing == 0 => state,
            _ if self.signs >= SIGNS_BEFORE_UNANSWERED => HostKeyState::Unanswered,
            _ => HostKeyState::Waiting,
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
        core::mem::size_of::<Self>() + self.keys.capacity() * core::mem::size_of::<Key>()
    }
}

impl Link {
    /// How far the link has got with the key its host gave it.
    pub fn host_key_state(&self) -> HostKeyState {
        let keys = self.host_keys.as_ref();
        keys.map_or(HostKeyState::None, |keys| keys.state())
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

    /// What a token of the peer's may be under, the newest first.
    pub(super) fn token_keys_taken(&self) -> impl Iterator<Item = &[u8; TOKEN_KEY_SIZE]> {
        let given = self.given();
        let own = self.link_key.iter().filter(move |_| given.is_none());
        let taken = given.into_iter().flat_map(|keys| keys.taken());
        taken.map(|(_, key)| &key.token).chain(own)
    }

    /// What a resource of the peer's may be under: all there ever was.
    pub(crate) fn resource_keys(&self) -> Vec<[u8; TOKEN_KEY_SIZE]> {
        match self.given() {
            Some(keys) => keys.keys.iter().map(|key| key.token).collect(),
            None => self.link_key.into_iter().collect(),
        }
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

    /// Whether the link's own key is out of use, at this end and for all that
    /// the peer sends.
    pub(crate) fn is_under_host_keys(&self) -> bool {
        self.given().is_some() && !self.takes_signed_proofs()
    }

    /// Give up the keys whose time is over.
    pub(crate) fn let_old_keys_go(&mut self, now_ms: u64) {
        if let Some(keys) = self.host_keys.as_mut() {
            keys.let_go(now_ms);
        }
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
        let late_ms = LATE_MS.max(self.rtt_ms());
        self.host_keys.as_mut()?.heard(at, true, now_ms, late_ms)
    }

    /// The host has agreed on this key with the host at the other end. `alone`:
    /// the link's own goes as soon as it can. Returns the key's number too.
    pub(crate) fn give_host_key(
        &mut self,
        host_key: &[u8; HOST_KEY_LEN],
        now_ms: u64,
        alone: bool,
        rng: &mut impl CryptoRngCore,
    ) -> Result<(u32, KeyNews), LinkError> {
        if !matches!(self.state, LinkState::Active | LinkState::Stale) {
            return Err(LinkError::InvalidState);
        }
        let own = self.link_key.ok_or(LinkError::InvalidState)?;
        let key = Key::of(host_key, &own, &self.id);
        let (late_ms, pause_ms) = (LATE_MS.max(self.rtt_ms()), self.first_pause_ms());
        let keys = self.host_keys.get_or_insert_default();
        keys.alone = alone;
        if !keys.add(key, &own) {
            return Ok((keys.given(), KeyNews::default()));
        }
        let number = keys.given();
        keys.signs = 1;
        keys.again_ms = Some(now_ms.saturating_add(pause_ms));
        let early = keys.early.filter(|early| keys.read(early).is_some());
        let mut state = None;
        if let Some(early) = early {
            let says = !self.is_out_of_place_under(Under::Key(0), PacketContext::LinkKey, &early);
            let keys = self.host_keys.get_or_insert_default();
            keys.early = None;
            if let Some((at, said)) = keys.read(&early).filter(|_| says) {
                state = keys.heard(at, said & SEALS != 0, now_ms, late_ms);
            }
        }
        let sign = self.build_sign(0, rng).ok();
        Ok((number, KeyNews { sign, state }))
    }

    /// A sign of the peer's has come.
    pub(crate) fn take_sign(
        &mut self,
        sign: &[u8],
        now_ms: u64,
        rng: &mut impl CryptoRngCore,
    ) -> KeyNews {
        let late_ms = LATE_MS.max(self.rtt_ms());
        let read = self.given().and_then(|keys| keys.read(sign));
        let Some((at, said)) = read else {
            if let Ok(sign) = sign.try_into() {
                self.host_keys.get_or_insert_default().early = Some(sign);
            }
            return KeyNews::default();
        };
        let keys = self.host_keys.get_or_insert_default();
        let state = keys.heard(at, said & SEALS != 0, now_ms, late_ms);
        let asked = said & ASKS != 0;
        let sign = asked.then(|| self.build_sign(at, rng).ok()).flatten();
        KeyNews { sign, state }
    }

    /// Say again that this end has the newest key, if it is time to.
    pub(crate) fn sign_again(&mut self, now_ms: u64, rng: &mut impl CryptoRngCore) -> KeyNews {
        let pause_ms = self.first_pause_ms();
        let Some(keys) = self.host_keys.as_mut() else {
            return KeyNews::default();
        };
        if keys.again_ms.is_none_or(|again| now_ms < again) {
            return KeyNews::default();
        }
        let before = keys.state();
        let pause_ms = pause_ms.saturating_mul(1 << keys.signs);
        keys.signs += 1;
        keys.again_ms = (keys.signs < SIGNS).then(|| now_ms.saturating_add(pause_ms));
        let state = Some(keys.state()).filter(|state| *state != before);
        let state = state.map(|state| (keys.given(), state));
        let sign = self.build_sign(0, rng).ok();
        KeyNews { sign, state }
    }

    /// When [`Self::sign_again`] has something to do.
    pub(crate) fn sign_due_ms(&self) -> Option<u64> {
        self.host_keys.as_ref()?.again_ms
    }

    fn first_pause_ms(&self) -> u64 {
        PAUSE_MIN_MS.max(self.rtt_ms().saturating_mul(4))
    }

    /// A packet that says that this end has the key at that place.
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
        if at == 0 && keys.theirs > 0 {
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

    /// Whether a signed proof of the peer's is good for anything: as long as
    /// the link's own key is.
    pub(crate) fn takes_signed_proofs(&self) -> bool {
        self.given()
            .is_none_or(|keys| keys.taken().any(|(_, key)| key.is_the_links()))
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    /// Both ends have to make the same of the two halves, whichever version of
    /// this each of them has. The sign and the proof are not from here: keys by
    /// RFC 5869 out of the hosts' and the link's, with the link's id as the salt,
    /// then AES-256-CBC and HMAC-SHA256, by Python's `hashlib` and
    /// `cryptography`.
    #[test]
    fn a_sign_and_a_proof_are_as_others_make_them() {
        let sign = [
            0xc8, 0xc9, 0xca, 0xcb, 0xcc, 0xcd, 0xce, 0xcf, 0xd0, 0xd1, 0xd2, 0xd3, 0xd4, 0xd5,
            0xd6, 0xd7, 0xab, 0xc9, 0x27, 0x20, 0x7b, 0xf2, 0x08, 0x70, 0x72, 0x17, 0x50, 0x6f,
            0x24, 0xc5, 0x2d, 0xce, 0xe7, 0xf7, 0x9e, 0x92, 0x3c, 0x5e, 0xbd, 0x57, 0x33, 0xd0,
            0x33, 0x9b, 0xd4, 0x64, 0x72, 0xda, 0x90, 0xa3, 0x80, 0xb0, 0xc9, 0x78, 0x14, 0x6f,
            0x7c, 0x5a, 0x38, 0x80, 0x3c, 0x3a, 0x41, 0xdd,
        ];
        let packet_hash = [
            0x1c, 0x71, 0xdf, 0x3a, 0x28, 0xcc, 0x88, 0x57, 0x24, 0x67, 0xbb, 0x33, 0xcf, 0x06,
            0x80, 0x36, 0xdf, 0x19, 0xe2, 0x48, 0x54, 0x39, 0x7e, 0x1a, 0x1e, 0xf7, 0xc2, 0x1f,
            0xae, 0x24, 0xa9, 0x72,
        ];
        let proof = [
            0xdb, 0x26, 0x66, 0x53, 0xbb, 0x02, 0x62, 0xfb, 0x40, 0x9d, 0xe3, 0xba, 0x01, 0xd0,
            0xaf, 0x57, 0xc1, 0xf2, 0x6b, 0x40, 0x69, 0xe5, 0xac, 0x2c, 0xb8, 0x4b, 0xea, 0xa9,
            0x45, 0xa1, 0x1b, 0xb3,
        ];
        let link_key = core::array::from_fn(|n| n as u8);
        let wire_id = LinkId::new(core::array::from_fn(|n| 100 + n as u8));
        let key = Key::of(&[7; HOST_KEY_LEN], &link_key, &wire_id);
        let mut said = [0; SIGN_LEN];
        assert_eq!(decrypt_token(&key.token, &sign, &mut said), Ok(1));
        assert_eq!(said[0], SEALS | ASKS);
        assert_eq!(key.proves(true, &packet_hash), Some(proof));
        assert_ne!(key.proves(false, &packet_hash), Some(proof));
    }
}
