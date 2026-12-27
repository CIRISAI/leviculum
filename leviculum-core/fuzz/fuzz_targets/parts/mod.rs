//! What both targets with whole nodes are made of.
use core::cell::Cell;
use core::net::SocketAddr;
use std::rc::Rc;

use leviculum_core::traits::Clock;
use leviculum_core::{Destination, DestinationType, Direction, Identity, ProofStrategy};
use rand_core::{CryptoRng, RngCore};

/// Packets and contents to use again.
const KEPT: usize = 64;

/// The same numbers in every run, so that a finding can be repeated.
pub struct Dice(pub u64);

impl RngCore for Dice {
    fn next_u32(&mut self) -> u32 {
        self.next_u64() as u32
    }

    fn next_u64(&mut self) -> u64 {
        // SplitMix64.
        self.0 = self.0.wrapping_add(0x9E37_79B9_7F4A_7C15);
        let mut z = self.0;
        z = (z ^ z >> 30).wrapping_mul(0xBF58_476D_1CE4_E5B9);
        z = (z ^ z >> 27).wrapping_mul(0x94D0_49BB_1331_11EB);
        z ^ z >> 31
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        for chunk in dest.chunks_mut(8) {
            let bytes = self.next_u64().to_le_bytes();
            chunk.copy_from_slice(&bytes[..chunk.len()]);
        }
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        self.fill_bytes(dest);
        Ok(())
    }
}

/// Only for tests: anybody can tell what comes next.
impl CryptoRng for Dice {}

#[derive(Clone)]
pub struct Time(pub Rc<Cell<u64>>);

impl Clock for Time {
    fn now_ms(&self) -> u64 {
        self.0.get()
    }
}

pub fn destination(dice: &mut Dice, name: &str) -> Destination {
    let identity = Some(Identity::generate(dice));
    let (way, kind) = (Direction::In, DestinationType::Single);
    let mut destination = Destination::new(identity, way, kind, "fuzz", &[name]).unwrap();
    destination.set_accepts_links(true);
    destination.set_proof_strategy(ProofStrategy::App);
    destination
}

pub fn verifying_key(destination: &Destination) -> [u8; 32] {
    destination
        .identity()
        .unwrap()
        .ed25519_verifying()
        .to_bytes()
}

/// The last few of what came by.
pub struct Kept<T>(pub Vec<T>, pub usize);

impl<T> Kept<T> {
    pub fn keep(&mut self, new: T) {
        match self.0.get_mut(self.1 % KEPT) {
            Some(old) => *old = new,
            None => self.0.push(new),
        }
        self.1 += 1;
    }
}

/// The bytes as one msgpack value, which is what requests and answers carry.
pub fn value(bytes: &[u8]) -> Vec<u8> {
    let len = bytes.len() as u16;
    [&[0xC5], &len.to_be_bytes()[..], bytes].concat()
}

pub fn at(last: u8, port: u16) -> SocketAddr {
    SocketAddr::from(([198, 51, 100, last], port))
}
