//! The browser-free half of the node: `leviculum-core`, one wire interface,
//! and the translation of core's output into frames and events.
//!
//! Nothing here touches JavaScript. The page shim (`web.rs`) owns the
//! WebSocket and the timer; it hands inbound frames to [`Host::receive`],
//! calls [`Host::tick`] at [`Host::next_deadline`], and after every call
//! sends what [`Host::take_outbox`] returns and reports what
//! [`Host::take_events`] returns. That split is what lets the whole driver
//! run under `cargo test` on the host, two nodes wired back to back.

use std::collections::BTreeMap;

use leviculum_core::link::LinkId;
use leviculum_core::node::{NodeCore, NodeCoreBuilder, NodeEvent};
use leviculum_core::transport::dispatch_actions;
use leviculum_core::{
    Clock, Destination, DestinationHash, DestinationType, Direction, Identity, Interface,
    InterfaceError, InterfaceId, MemoryStorage, Storage, TickOutput,
};
use rand_core::{CryptoRng, RngCore};

/// The one interface a browser node has: its WebSocket to a node's server.
pub const WIRE_IFACE: usize = 0;

/// The interface name core logs and reports.
pub const WIRE_NAME: &str = "WebSocket";

/// Reticulum's base MTU, what every packet fits in before a link upgrades.
pub const WIRE_MTU: usize = 500;

/// The hardware MTU the interface signals, the ceiling of a link MTU
/// upgrade over it: the std WebSocket server's (`WS_HW_MTU`), which is the
/// TCP interface's (16384 for its 10 Mbit/s bitrate guess). Both ends of a
/// WebSocket hop report the same value, and the server refuses a message
/// longer than this.
pub const WIRE_HW_MTU: u32 = 16_384;

/// The bitrate the interface reports, again the std server's (TCP's guess).
pub const WIRE_BITRATE_BPS: u32 = 10_000_000;

/// Hash length of destinations, identities and links (truncated SHA-256).
pub const HASH_LEN: usize = 16;

/// A 16-byte truncated hash: destination, identity or link.
pub type Hash = [u8; HASH_LEN];

/// Randomness from the platform: `crypto.getRandomValues` in a browser
/// (getrandom's `js` backend), the OS elsewhere.
#[derive(Clone, Copy, Default)]
pub struct WebRng;

impl RngCore for WebRng {
    fn next_u32(&mut self) -> u32 {
        let mut b = [0u8; 4];
        self.fill_bytes(&mut b);
        u32::from_le_bytes(b)
    }

    fn next_u64(&mut self) -> u64 {
        let mut b = [0u8; 8];
        self.fill_bytes(&mut b);
        u64::from_le_bytes(b)
    }

    fn fill_bytes(&mut self, dest: &mut [u8]) {
        // A node without randomness cannot make a key or a link; there is
        // nothing to fall back to, so this is the one panic in the crate.
        getrandom::getrandom(dest).expect("no platform randomness (getrandom)");
    }

    fn try_fill_bytes(&mut self, dest: &mut [u8]) -> Result<(), rand_core::Error> {
        getrandom::getrandom(dest).map_err(|e| rand_core::Error::from(e.code()))
    }
}

impl CryptoRng for WebRng {}

/// What the node reports to the page.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum Event {
    /// The WebSocket opened and the interface is up.
    Connected,
    /// The WebSocket closed; the shim reconnects with backoff.
    Disconnected,
    /// A validated announce. `identity` is the announcing identity's hash.
    Announce {
        /// The announced destination.
        destination: Hash,
        /// The hash of the identity behind it.
        identity: Hash,
        /// The announce's application data.
        app_data: Vec<u8>,
        /// Hops to it, when core holds a path.
        hops: Option<u8>,
    },
    /// Core learned or improved a path.
    PathFound {
        /// The destination.
        destination: Hash,
        /// Hops to it.
        hops: u8,
    },
    /// A link is active, ours or an inbound one.
    LinkEstablished {
        /// The link id (the one [`Host::open_link`] returned, for ours).
        link: Hash,
        /// The destination the link is to (or, inbound, at).
        destination: Hash,
        /// Whether this node opened it.
        initiator: bool,
    },
    /// A Channel message arrived on a link ([`Host::send`] on the far side).
    Message {
        /// The link.
        link: Hash,
        /// The Channel message type.
        msgtype: u16,
        /// The payload.
        data: Vec<u8>,
    },
    /// Plain (non-Channel) link data arrived.
    LinkData {
        /// The link.
        link: Hash,
        /// The payload.
        data: Vec<u8>,
    },
    /// A link closed.
    LinkClosed {
        /// The link.
        link: Hash,
        /// Core's close reason, as its debug name.
        reason: String,
    },
    /// A single packet arrived at one of our destinations.
    Packet {
        /// Our destination it arrived at.
        destination: Hash,
        /// The decrypted payload.
        data: Vec<u8>,
    },
}

/// Why a [`Host`] call failed. The shim turns it into a JS `Error`.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum HostError {
    /// The secret is not a 64-byte Reticulum private key.
    BadSecret,
    /// A hash argument is not 16 bytes.
    BadHash,
    /// The destination name was refused by core.
    BadName(String),
    /// No announce from this destination yet, so its key is unknown. A path
    /// request went out; retry after its announce arrives.
    UnknownDestination,
    /// Core refused the call; its error, as its debug name.
    Core(String),
}

impl core::fmt::Display for HostError {
    fn fmt(&self, f: &mut core::fmt::Formatter<'_>) -> core::fmt::Result {
        match self {
            HostError::BadSecret => write!(f, "identity secret must be 64 bytes"),
            HostError::BadHash => write!(f, "a hash must be 16 bytes (32 hex digits)"),
            HostError::BadName(e) => write!(f, "destination name refused: {e}"),
            HostError::UnknownDestination => write!(
                f,
                "destination unknown (no announce yet); a path request was sent"
            ),
            HostError::Core(e) => write!(f, "{e}"),
        }
    }
}

/// The wire interface core dispatches into: an outbox the shim drains.
struct Wire {
    online: bool,
    outbox: Vec<Vec<u8>>,
}

impl Interface for Wire {
    fn id(&self) -> InterfaceId {
        InterfaceId(WIRE_IFACE)
    }

    fn name(&self) -> &str {
        WIRE_NAME
    }

    fn mtu(&self) -> usize {
        WIRE_MTU
    }

    fn is_online(&self) -> bool {
        self.online
    }

    fn try_send(&mut self, data: &[u8]) -> Result<(), InterfaceError> {
        if !self.online {
            // Core already holds the interface offline (`wire_down`); this
            // only reaches here for a frame built before that.
            return Err(InterfaceError::Disconnected);
        }
        // One Reticulum packet per WebSocket message: no HDLC, no KISS.
        self.outbox.push(data.to_vec());
        Ok(())
    }
}

/// Reconnect delays: 1 s doubling to 30 s, each drawn in its upper half so
/// a server restart does not bring every page back in the same instant.
#[derive(Debug, Clone, Default)]
pub struct Backoff {
    attempt: u32,
}

impl Backoff {
    /// First delay, ms.
    pub const BASE_MS: u32 = 1_000;
    /// Longest delay, ms.
    pub const MAX_MS: u32 = 30_000;

    /// The delay before the next attempt, given a random draw.
    pub fn next_delay_ms(&mut self, random: u32) -> u32 {
        let ceiling = Self::BASE_MS
            .saturating_mul(1u32 << self.attempt.min(5))
            .min(Self::MAX_MS);
        self.attempt = self.attempt.saturating_add(1);
        let half = ceiling / 2;
        half + random % (half + 1)
    }

    /// The connection held; start again from the base delay.
    pub fn reset(&mut self) {
        self.attempt = 0;
    }
}

/// How long to wait before the next [`Host::tick`]: until core's deadline,
/// within 1 ms to 1 s, and 1 s when core has none. The same clamp the std
/// driver's event loop uses, so a browser node keeps the same cadence.
pub fn tick_delay_ms(deadline: Option<u64>, now_ms: u64) -> u64 {
    match deadline {
        Some(d) => d.saturating_sub(now_ms).clamp(1, 1_000),
        None => 1_000,
    }
}

/// Parse a 16-byte hash from a byte slice.
pub fn hash_from(bytes: &[u8]) -> Result<Hash, HostError> {
    bytes.try_into().map_err(|_| HostError::BadHash)
}

/// The node: core, its wire, and the events not yet handed to the page.
pub struct Host<C: Clock> {
    node: NodeCore<WebRng, C, MemoryStorage>,
    wire: Wire,
    events: Vec<Event>,
    ifac: BTreeMap<usize, leviculum_core::ifac::IfacConfig>,
}

impl<C: Clock> Host<C> {
    /// A node with the identity `secret` (64 bytes, as
    /// [`Self::identity_secret`] exported it), or a new one when `None`.
    pub fn new(secret: Option<&[u8]>, clock: C) -> Result<Self, HostError> {
        let identity = match secret {
            Some(bytes) => {
                Identity::from_private_key_bytes(bytes).map_err(|_| HostError::BadSecret)?
            }
            None => Identity::generate(&mut WebRng),
        };
        let mut node = NodeCoreBuilder::new().identity(identity).build(
            WebRng,
            clock,
            MemoryStorage::with_defaults(),
        );
        node.set_interface_name(WIRE_IFACE, WIRE_NAME.into());
        node.register_interface_bitrate(WIRE_IFACE, WIRE_BITRATE_BPS);
        node.set_interface_hw_mtu(WIRE_IFACE, WIRE_HW_MTU);
        node.set_interface_online(WIRE_IFACE, false);
        Ok(Self {
            node,
            wire: Wire {
                online: false,
                outbox: Vec::new(),
            },
            events: Vec::new(),
            ifac: BTreeMap::new(),
        })
    }

    /// The identity's 64-byte private key, for the page to persist.
    pub fn identity_secret(&self) -> Vec<u8> {
        self.node
            .identity()
            .private_key_bytes()
            .map(|k| k.to_vec())
            .unwrap_or_default()
    }

    /// The identity's hash.
    pub fn identity_hash(&self) -> Hash {
        *self.node.identity().hash()
    }

    /// Register an inbound destination `app_name.aspect...` under this
    /// node's identity, and return its hash.
    pub fn register_destination(
        &mut self,
        app_name: &str,
        aspects: &[&str],
        accept_links: bool,
    ) -> Result<Hash, HostError> {
        let mut dest = Destination::new(
            Some(self.node.identity().clone()),
            Direction::In,
            DestinationType::Single,
            app_name,
            aspects,
        )
        .map_err(|e| HostError::BadName(format!("{e:?}")))?;
        dest.set_accepts_links(accept_links);
        let hash = *dest.hash().as_bytes();
        self.node.register_destination(dest);
        Ok(hash)
    }

    /// Announce one of our destinations on the wire.
    pub fn announce(&mut self, dest: &Hash, app_data: Option<&[u8]>) -> Result<(), HostError> {
        let out = self
            .node
            .announce_destination(&DestinationHash::new(*dest), app_data)
            .map_err(|e| HostError::Core(format!("announce: {e:?}")))?;
        self.absorb(out);
        Ok(())
    }

    /// The WebSocket opened.
    pub fn wire_up(&mut self) {
        self.wire.online = true;
        // Clears core's torn-down mark, should the index ever carry one.
        self.node.set_interface_name(WIRE_IFACE, WIRE_NAME.into());
        self.node.set_interface_online(WIRE_IFACE, true);
        self.events.push(Event::Connected);
        // Re-announces our destinations, so the server side learns them.
        let out = self.node.handle_interface_up(WIRE_IFACE);
        self.absorb(out);
    }

    /// The WebSocket closed. The interface keeps its index, its paths and
    /// its links: a reconnect reaches the same server, and a link that
    /// survives the gap resumes; one that does not goes stale in core.
    pub fn wire_down(&mut self) {
        if !self.wire.online {
            return;
        }
        self.wire.online = false;
        self.wire.outbox.clear();
        self.node.set_interface_online(WIRE_IFACE, false);
        self.events.push(Event::Disconnected);
    }

    /// Whether the wire is up.
    pub fn is_online(&self) -> bool {
        self.wire.online
    }

    /// One inbound WebSocket message: one Reticulum packet.
    pub fn receive(&mut self, frame: &[u8]) {
        let out = self.node.handle_packet(InterfaceId(WIRE_IFACE), frame);
        self.absorb(out);
    }

    /// Run core's timers. Call at [`Self::next_deadline`].
    pub fn tick(&mut self) {
        let out = self.node.handle_timeout();
        self.absorb(out);
    }

    /// Core's earliest timer, in the clock's ms, if it has one.
    pub fn next_deadline(&self) -> Option<u64> {
        self.node.next_deadline()
    }

    /// Ask the network for a path to `dest`.
    pub fn request_path(&mut self, dest: &Hash) {
        let out = self.node.request_path(&DestinationHash::new(*dest));
        self.absorb(out);
    }

    /// Whether core holds a path to `dest`.
    pub fn has_path(&self, dest: &Hash) -> bool {
        self.node.has_path(&DestinationHash::new(*dest))
    }

    /// Open a link to `dest`, whose announce this node has heard. Returns
    /// the link id; [`Event::LinkEstablished`] follows when it is active.
    pub fn open_link(&mut self, dest: &Hash) -> Result<Hash, HostError> {
        let key = self
            .node
            .storage()
            .get_identity(dest)
            .map(|id| id.ed25519_verifying().to_bytes());
        let Some(key) = key else {
            self.request_path(dest);
            return Err(HostError::UnknownDestination);
        };
        let (link, _routed, out) = self
            .node
            .connect(DestinationHash::new(*dest), &key)
            .map_err(|e| HostError::Core(format!("connect: {e:?}")))?;
        self.absorb(out);
        Ok(link.into_bytes())
    }

    /// Send `data` on a link as a Channel message: reliable and ordered.
    /// `Busy` and `PacingDelay` mean the window is full; retry later.
    pub fn send(&mut self, link: &Hash, data: &[u8]) -> Result<(), HostError> {
        let out = self
            .node
            .send_on_link(&LinkId::new(*link), data)
            .map_err(|e| HostError::Core(format!("send: {e:?}")))?;
        self.absorb(out);
        Ok(())
    }

    /// Close a link.
    pub fn close_link(&mut self, link: &Hash) {
        let out = self.node.close_link(&LinkId::new(*link));
        self.absorb(out);
    }

    /// Frames to put on the WebSocket, one message each.
    pub fn take_outbox(&mut self) -> Vec<Vec<u8>> {
        core::mem::take(&mut self.wire.outbox)
    }

    /// Events for the page.
    pub fn take_events(&mut self) -> Vec<Event> {
        core::mem::take(&mut self.events)
    }

    /// Dispatch core's actions into the wire and translate its events.
    fn absorb(&mut self, out: TickOutput) {
        let TickOutput {
            actions, events, ..
        } = out;
        if !actions.is_empty() {
            let mut ifaces: [&mut dyn Interface; 1] = [&mut self.wire];
            let result = dispatch_actions(&mut ifaces, actions, &self.ifac);
            self.node.record_dispatch_drops(&result);
        }
        for event in events {
            if let Some(e) = self.translate(event) {
                self.events.push(e);
            }
        }
    }

    fn translate(&self, event: NodeEvent) -> Option<Event> {
        Some(match event {
            NodeEvent::AnnounceReceived { announce, .. } => {
                let destination = *announce.destination_hash();
                Event::Announce {
                    destination: destination.into_bytes(),
                    identity: announce.computed_identity_hash(),
                    app_data: announce.app_data().to_vec(),
                    hops: self.node.hops_to(&destination),
                }
            }
            NodeEvent::PathFound {
                destination_hash,
                hops,
                ..
            } => Event::PathFound {
                destination: destination_hash.into_bytes(),
                hops,
            },
            NodeEvent::LinkEstablished {
                link_id,
                is_initiator,
                destination_hash,
            } => Event::LinkEstablished {
                link: link_id.into_bytes(),
                destination: destination_hash.into_bytes(),
                initiator: is_initiator,
            },
            NodeEvent::MessageReceived {
                link_id,
                msgtype,
                data,
                ..
            } => Event::Message {
                link: link_id.into_bytes(),
                msgtype,
                data,
            },
            NodeEvent::LinkDataReceived { link_id, data } => Event::LinkData {
                link: link_id.into_bytes(),
                data,
            },
            NodeEvent::LinkClosed {
                link_id, reason, ..
            } => Event::LinkClosed {
                link: link_id.into_bytes(),
                reason: format!("{reason:?}"),
            },
            NodeEvent::PacketReceived {
                destination, data, ..
            } => Event::Packet {
                destination: destination.into_bytes(),
                data,
            },
            _ => return None,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use core::cell::Cell;
    use std::rc::Rc;

    #[derive(Clone)]
    struct TestClock(Rc<Cell<u64>>);

    impl Clock for TestClock {
        fn now_ms(&self) -> u64 {
            self.0.get()
        }
    }

    /// Carry every queued frame both ways until the wire is quiet.
    fn pump(a: &mut Host<TestClock>, b: &mut Host<TestClock>) {
        for _ in 0..32 {
            let ab = a.take_outbox();
            let ba = b.take_outbox();
            if ab.is_empty() && ba.is_empty() {
                return;
            }
            for f in ab {
                b.receive(&f);
            }
            for f in ba {
                a.receive(&f);
            }
        }
        panic!("the wire never went quiet");
    }

    fn pair() -> (Host<TestClock>, Host<TestClock>, Rc<Cell<u64>>) {
        let t = Rc::new(Cell::new(1_000_000));
        let a = Host::new(None, TestClock(t.clone())).unwrap();
        let b = Host::new(None, TestClock(t.clone())).unwrap();
        (a, b, t)
    }

    #[test]
    fn a_secret_round_trips_to_the_same_identity() {
        let t = Rc::new(Cell::new(0));
        let a = Host::new(None, TestClock(t.clone())).unwrap();
        let secret = a.identity_secret();
        assert_eq!(secret.len(), 64);
        let b = Host::new(Some(&secret), TestClock(t.clone())).unwrap();
        assert_eq!(a.identity_hash(), b.identity_hash());
        assert!(matches!(
            Host::new(Some(&[1, 2, 3]), TestClock(t)),
            Err(HostError::BadSecret)
        ));
    }

    #[test]
    fn nothing_goes_out_while_the_wire_is_down() {
        let (mut a, _b, _t) = pair();
        let d = a.register_destination("webtest", &["down"], true).unwrap();
        a.announce(&d, None).unwrap();
        assert!(a.take_outbox().is_empty());
    }

    #[test]
    fn wire_up_announces_and_reports_connected() {
        let (mut a, _b, t) = pair();
        let d = a.register_destination("webtest", &["up"], true).unwrap();
        a.announce(&d, None).unwrap();
        a.wire_up();
        assert_eq!(a.take_events(), vec![Event::Connected]);
        // The re-announce on a fresh interface is paced: it leaves on a tick.
        let mut sent = a.take_outbox().len();
        for _ in 0..20 {
            t.set(t.get() + 1_000);
            a.tick();
            sent += a.take_outbox().len();
        }
        assert!(sent > 0, "interface-up re-announces what was announced");
        a.wire_down();
        assert_eq!(a.take_events(), vec![Event::Disconnected]);
        assert!(!a.is_online());
    }

    #[test]
    fn an_unknown_destination_requests_a_path() {
        let (mut a, _b, _t) = pair();
        a.wire_up();
        let _ = a.take_outbox();
        assert_eq!(a.open_link(&[7; 16]), Err(HostError::UnknownDestination));
        assert!(!a.take_outbox().is_empty(), "a path request went out");
    }

    /// The node end to end over a back-to-back wire: announce, link,
    /// Channel message both ways, close.
    #[test]
    fn two_hosts_link_and_exchange_messages() {
        let (mut a, mut b, t) = pair();
        let dest = b.register_destination("webtest", &["echo"], true).unwrap();
        a.wire_up();
        b.wire_up();
        pump(&mut a, &mut b);
        b.announce(&dest, Some(b"hello")).unwrap();
        pump(&mut a, &mut b);
        let heard = a.take_events().into_iter().any(|e| {
            matches!(e, Event::Announce { destination, ref app_data, .. }
                if destination == dest && app_data == b"hello")
        });
        assert!(heard, "a heard b's announce");

        let link = a.open_link(&dest).unwrap();
        pump(&mut a, &mut b);
        t.set(t.get() + 10);
        assert!(a.take_events().contains(&Event::LinkEstablished {
            link,
            destination: dest,
            initiator: true,
        }));
        let b_link = b
            .take_events()
            .into_iter()
            .find_map(|e| match e {
                Event::LinkEstablished {
                    link,
                    initiator: false,
                    ..
                } => Some(link),
                _ => None,
            })
            .expect("b saw the inbound link");
        assert_eq!(b_link, link, "both ends name the link alike");

        a.send(&link, b"ping").unwrap();
        pump(&mut a, &mut b);
        let got = b.take_events().into_iter().find_map(|e| match e {
            Event::Message { link: l, data, .. } if l == link => Some(data),
            _ => None,
        });
        assert_eq!(got.as_deref(), Some(&b"ping"[..]));

        b.send(&link, b"pong").unwrap();
        pump(&mut a, &mut b);
        let got = a.take_events().into_iter().find_map(|e| match e {
            Event::Message { data, .. } => Some(data),
            _ => None,
        });
        assert_eq!(got.as_deref(), Some(&b"pong"[..]));

        a.close_link(&link);
        pump(&mut a, &mut b);
        assert!(b
            .take_events()
            .iter()
            .any(|e| matches!(e, Event::LinkClosed { link: l, .. } if *l == link)));
    }

    #[test]
    fn the_tick_follows_the_deadline_within_a_second() {
        assert_eq!(tick_delay_ms(None, 5), 1_000);
        assert_eq!(tick_delay_ms(Some(5), 5), 1);
        assert_eq!(tick_delay_ms(Some(3), 5), 1);
        assert_eq!(tick_delay_ms(Some(255), 5), 250);
        assert_eq!(tick_delay_ms(Some(60_000), 5), 1_000);
    }

    #[test]
    fn backoff_doubles_to_the_cap_and_resets() {
        let mut b = Backoff::default();
        let tops: Vec<u32> = (0..8).map(|_| b.next_delay_ms(u32::MAX)).collect();
        let lows: Vec<u32> = {
            let mut c = Backoff::default();
            (0..8).map(|_| c.next_delay_ms(0)).collect()
        };
        assert_eq!(lows[0], 500);
        assert!(tops.windows(2).all(|w| w[0] <= w[1]));
        assert!(tops.iter().all(|&d| d <= Backoff::MAX_MS));
        assert_eq!(lows[7], Backoff::MAX_MS / 2);
        b.reset();
        assert_eq!(b.next_delay_ms(0), 500);
    }
}
