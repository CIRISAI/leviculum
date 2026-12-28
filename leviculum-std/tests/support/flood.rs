//! A stranger who floods a node, and a call beside that: what `relay_flood` and
//! `udp_flood` measure with (+ciris, leviculum#48).

use std::sync::atomic::{AtomicBool, AtomicU64, Ordering};
use std::sync::{Arc, Mutex, OnceLock};
use std::time::{Duration, Instant};

use leviculum_core::constants::MTU;
use leviculum_core::packet::{
    HeaderType, Packet, PacketContext, PacketData, PacketFlags, PacketType, TransportType,
};
use leviculum_core::{Destination, DestinationType, Direction, Identity};
use leviculum_std::driver::LinkHandle;
use leviculum_std::{EventReceiver, NodeEvent};
use rand_core::{OsRng, RngCore};

pub type Hash = [u8; 16];

/// What a stranger sends.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Kind {
    Nothing,
    /// To pass on, for a destination that the relay does not know.
    Packets,
    /// Sealed for the one that takes the call, or so they look.
    PacketsForOneOfThem,
    PacketsForTheRelay,
    LinkRequests,
    LinkRequestsToOneOfThem,
    LinkRequestsToTheRelay,
    /// Of links that the relay does not know.
    LinkPackets,
    Announces,
    /// With a signature that does not fit.
    ForgedAnnounces,
    /// For the paths to destinations that nobody knows.
    Questions,
    QuestionsForOneOfThem,
    /// No packets at all.
    Noise,
}

pub const KINDS: [Kind; 13] = [
    Kind::Nothing,
    Kind::Packets,
    Kind::PacketsForOneOfThem,
    Kind::PacketsForTheRelay,
    Kind::LinkRequests,
    Kind::LinkRequestsToOneOfThem,
    Kind::LinkRequestsToTheRelay,
    Kind::LinkPackets,
    Kind::Announces,
    Kind::ForgedAnnounces,
    Kind::Questions,
    Kind::QuestionsForOneOfThem,
    Kind::Noise,
];

pub struct Stranger {
    kind: Kind,
    relay: Hash,
    /// The one that takes the call.
    known: Hash,
    /// The relay's own.
    own: Hash,
    /// Where questions for a path go.
    asks: Hash,
    announces: Vec<Vec<u8>>,
    /// How many it has sent of them.
    sent: usize,
    /// A key to sign with that is one. Of all bytes half are none, and a link
    /// request with such makes no work.
    signs: [u8; 32],
    dice: u64,
}

impl Stranger {
    pub fn new(kind: Kind, relay: Hash, known: Hash, own: Hash, announces: Vec<Vec<u8>>) -> Self {
        let asks = Destination::new(
            None,
            Direction::In,
            DestinationType::Plain,
            "rnstransport",
            &["path", "request"],
        );
        let keys = Identity::generate(&mut OsRng).public_key_bytes();
        Self {
            kind,
            relay,
            known,
            own,
            asks: asks.unwrap().hash().into_bytes(),
            announces,
            sent: 0,
            signs: keys[32..].try_into().unwrap(),
            dice: OsRng.next_u64() | 1,
        }
    }

    fn random<const N: usize>(&mut self) -> [u8; N] {
        let mut bytes = [0; N];
        for part in bytes.chunks_mut(8) {
            self.dice ^= self.dice << 13;
            self.dice ^= self.dice >> 7;
            self.dice ^= self.dice << 17;
            part.copy_from_slice(&self.dice.to_le_bytes()[..part.len()]);
        }
        bytes
    }

    fn packet(&self, packet_type: PacketType, to: Hash, dest_type: DestinationType) -> Packet {
        let relayed = dest_type == DestinationType::Single && to != self.own;
        Packet {
            flags: PacketFlags {
                ifac_flag: false,
                header_type: [HeaderType::Type1, HeaderType::Type2][usize::from(relayed)],
                context_flag: false,
                transport_type: [TransportType::Broadcast, TransportType::Transport]
                    [usize::from(relayed)],
                dest_type,
                packet_type,
            },
            hops: 0,
            transport_id: relayed.then_some(self.relay),
            destination_hash: to,
            context: PacketContext::None,
            data: PacketData::Owned(Vec::new()),
        }
    }

    /// Its next packet, as it is on the wire.
    pub fn say(&mut self) -> Option<Vec<u8>> {
        use {DestinationType as To, PacketType as Type};
        let somewhere = self.random::<16>();
        let (mut packet, data) = match self.kind {
            Kind::Nothing => return None,
            Kind::Packets | Kind::PacketsForOneOfThem | Kind::PacketsForTheRelay => {
                let to = match self.kind {
                    Kind::Packets => somewhere,
                    Kind::PacketsForOneOfThem => self.known,
                    _ => self.own,
                };
                // A key, what fills whole blocks, and a code.
                (
                    self.packet(Type::Data, to, To::Single),
                    self.random::<{ 32 + 16 + 160 + 32 }>().to_vec(),
                )
            }
            Kind::LinkRequests | Kind::LinkRequestsToOneOfThem | Kind::LinkRequestsToTheRelay => {
                let to = match self.kind {
                    Kind::LinkRequests => somewhere,
                    Kind::LinkRequestsToOneOfThem => self.known,
                    _ => self.own,
                };
                (
                    self.packet(Type::LinkRequest, to, To::Single),
                    [self.random::<32>(), self.signs].concat(),
                )
            }
            Kind::LinkPackets => (
                self.packet(Type::Data, somewhere, To::Link),
                self.random::<200>().to_vec(),
            ),
            Kind::Questions | Kind::QuestionsForOneOfThem => {
                let about =
                    [somewhere, self.known][usize::from(self.kind == Kind::QuestionsForOneOfThem)];
                let tag = self.random::<32>();
                (
                    self.packet(Type::Data, self.asks, To::Plain),
                    [&about[..], &tag[..]].concat(),
                )
            }
            Kind::Announces | Kind::ForgedAnnounces => {
                let n = self.sent;
                self.sent += 1;
                let mut raw = self.announces[n % self.announces.len()].clone();
                if self.kind == Kind::ForgedAnnounces {
                    // The random part, which the signature covers.
                    let other = self.random::<8>();
                    let at = 19 + 64 + 10;
                    raw[at..at + 8].copy_from_slice(&other);
                }
                return Some(raw);
            }
            Kind::Noise => return Some(self.random::<200>().to_vec()),
        };
        packet.data = PacketData::Owned(data);
        let mut raw = [0; MTU];
        let len = packet.pack(&mut raw).expect("a packet");
        Some(raw[..len].to_vec())
    }
}

pub fn micros() -> u64 {
    static START: OnceLock<Instant> = OnceLock::new();
    START.get_or_init(Instant::now).elapsed().as_micros() as u64
}

/// What this process holds, in MB.
pub fn memory() -> f64 {
    let statm = std::fs::read_to_string("/proc/self/statm").unwrap_or_default();
    let pages = statm.split_whitespace().nth(1);
    pages.and_then(|n| n.parse::<f64>().ok()).unwrap_or(0.0) * 4_096.0 / 1e6
}

/// How long the packets took that one end sent, in ms.
#[derive(Default)]
pub struct Talk {
    sent: AtomicU64,
    took: Mutex<Vec<f64>>,
}

impl Talk {
    /// Takes note of what comes, and the node's other events off its hands.
    pub fn listen(self: &Arc<Self>, mut events: EventReceiver) {
        let talk = Arc::clone(self);
        tokio::spawn(async move {
            while let Some(event) = events.recv().await {
                if let NodeEvent::LinkDatagramReceived { data, .. } = event {
                    let sent_at = u64::from_le_bytes(data[..8].try_into().unwrap());
                    let ms = (micros() - sent_at) as f64 / 1e3;
                    talk.took.lock().unwrap().push(ms);
                }
            }
        });
    }

    pub async fn say(self: Arc<Self>, link: Arc<LinkHandle>, stop: Arc<AtomicBool>) {
        let mut each = tokio::time::interval(Duration::from_millis(5));
        while !stop.load(Ordering::Relaxed) {
            each.tick().await;
            let mut data = vec![0x5A; 200];
            data[..8].copy_from_slice(&micros().to_le_bytes());
            if link.send_unordered(&data).await.is_ok() {
                self.sent.fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    /// Half of them, 19 in 20 and all took this long, and so many never came.
    pub fn told(&self) -> (f64, f64, f64, u64) {
        let mut took = std::mem::take(&mut *self.took.lock().unwrap());
        let lost = self.sent.swap(0, Ordering::Relaxed) - took.len() as u64;
        took.sort_by(f64::total_cmp);
        let at = |part: f64| {
            let last = took.len().saturating_sub(1);
            took.get((last as f64 * part) as usize)
                .copied()
                .unwrap_or(f64::NAN)
        };
        (at(0.5), at(0.95), at(1.0), lost)
    }
}

/// Announces of destinations that nobody has heard of.
pub fn strangers(how_many: usize) -> Vec<Vec<u8>> {
    let made = |many: usize| -> Vec<Vec<u8>> {
        let one = |_| {
            let identity = Some(Identity::generate(&mut OsRng));
            let (way, kind) = (Direction::In, DestinationType::Single);
            let mut one = Destination::new(identity, way, kind, "flood", &["one"]).unwrap();
            let now = std::time::SystemTime::now()
                .duration_since(std::time::UNIX_EPOCH)
                .unwrap();
            let packet = one
                .announce(None, &mut OsRng, now.as_millis() as u64, now.as_secs())
                .unwrap();
            let mut raw = [0; MTU];
            let len = packet.pack(&mut raw).unwrap();
            raw[..len].to_vec()
        };
        (0..many).map(one).collect()
    };
    std::thread::scope(|scope| {
        let parts: Vec<_> = (0..4).map(|_| scope.spawn(|| made(how_many / 4))).collect();
        parts.into_iter().flat_map(|p| p.join().unwrap()).collect()
    })
}
