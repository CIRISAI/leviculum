//! What becomes of a neighbour that floods this node (+ciris, leviculum#48).
//!
//! Whoever connects to a TCP or a WebSocket server of this node may bring so
//! many a second of the packets that anybody can send ([`Traffic`]). A
//! [`Watch`] on each such connection sees to that, before the event loop hears of
//! a packet:
//!
//! 1. What is above it is dropped.
//! 2. When ten times as much is dropped in a second, the next second is not read
//!    at all, unless the connection carries a link.
//! 3. That costs its address some of the [`Patience`] this node has with it, and
//!    so does a broken or forged packet. Without any left the connection ends, and
//!    the address is blocked for a while, longer each time ([`Guard`]).
//!
//! **Nobody answers for what somebody else can make them send.** A packet does not
//! say who made it, only how often it was passed on. So the third step is for
//! packets that come from the neighbour itself. What it passes on for others has a
//! limit of its own, ten times as high, and so have its answers to who asks it for
//! a link. A neighbour can say of its own packets that it passes them on, and put
//! one of a link that does not exist among them. Then it is limited, and neither
//! paused nor blocked: that does it no good, and this node no harm.
//!
//! What the two ends of a link agreed on is not counted. A connection that this
//! node made itself, a program on this machine that shares it, and every medium
//! below has no watch: serial lines, radio, Bluetooth, I2P.
//!
//! **Over UDP nobody is blocked by this node**, because anybody can write any
//! address on a packet. What is above the limit is dropped, at a direct path and
//! for each peer on the local network by a [`Watch`] of its own, and at a plain
//! UDP interface by [`Senders`](super::udp_senders::Senders). An address that the
//! *host* blocked brings nothing over UDP either, and its direct paths end
//! ([`Guard::leads_to`]).

use std::collections::HashMap;
use std::net::IpAddr;
use std::sync::atomic::{AtomicU32, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use leviculum_core::bounded_map::LruMap;
use leviculum_core::packet::PacketHeader;
use leviculum_core::traffic::{Sender, Traffic};
use leviculum_core::DestinationType;
use tokio::sync::Notify;

use super::tcp_admission::{ConnTracker, SourceKey};
use super::Counter64;
use crate::config::ReticulumConfig;
use crate::port_mapping::netinfo::non_public_reason;
use crate::sync_ext::MutexRecover;

/// A packet that takes no key counts for this much of one that does.
pub(super) const LITTLE: f64 = 0.1;

/// What others send through a neighbour, against what it sends itself.
const PASSING: f64 = 10.0;

/// What a connection does not use it can use later, for so many seconds.
const KEPT: f64 = 10.0;

/// A flood is so many times what is allowed.
const FLOOD: f64 = 10.0;

/// How long a flood is not read.
const PAUSE: Duration = Duration::from_secs(1);

/// The longest time that anything here lasts. A clock cannot say when "for ever"
/// is over.
const FOR_EVER: Duration = Duration::from_secs(100 * 365 * 24 * 60 * 60);

/// A connection carries a link if it brought a packet of one in this time. No
/// call is quiet for so long.
const LINKED: Duration = Duration::from_secs(10);

/// An address that did nothing wrong for so long starts afresh.
const FORGOTTEN: Duration = Duration::from_secs(24 * 60 * 60);

/// How many addresses are remembered, the last ones.
const ADDRESSES: usize = 4096;

/// Whether a packet has an access code. Until that is off, nothing else in it
/// means anything.
pub(crate) fn has_access_code(packet: &[u8]) -> bool {
    packet.first().is_some_and(|flags| flags & 0x80 != 0)
}

/// Whether whoever brought a packet made it, as far as the packet says.
fn is_its_own(packet: &[u8]) -> bool {
    packet.get(1).is_none_or(|passed_on| *passed_on == 0)
}

/// What a node takes from its neighbours, and for how long it blocks the address
/// of one that connects to its servers and sends far more
/// ([`peer_limits`](crate::ReticulumNodeBuilder::peer_limits)).
///
/// The page `docs/src/concepts/traffic-rules.md` says what is limited, and what
/// follows from too much of it.
///
/// ```
/// use std::time::Duration;
/// use leviculum_std::PeerLimits;
///
/// // Half of the default, and nobody is blocked for more than ten minutes.
/// let limits = PeerLimits::new()
///     .key_work(500)
///     .block_for(Duration::from_secs(60), Duration::from_secs(600));
/// # let _ = limits;
/// ```
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct PeerLimits {
    key_work: u32,
    first: Duration,
    longest: Duration,
    private_addresses: bool,
}

impl Default for PeerLimits {
    fn default() -> Self {
        Self {
            key_work: 1_000,
            first: Duration::from_secs(10 * 60),
            longest: Duration::from_secs(60 * 60),
            private_addresses: false,
        }
    }
}

impl PeerLimits {
    /// The defaults: 1,000 a second, and 10 minutes to an hour.
    pub fn new() -> Self {
        Self::default()
    }

    /// What a config says, and the defaults for what it leaves out.
    pub(crate) fn of(config: &ReticulumConfig) -> Self {
        let defaults = Self::default();
        let time = |secs: Option<u64>, else_: Duration| secs.map_or(else_, Duration::from_secs);
        Self {
            key_work: config.peer_key_work.unwrap_or(defaults.key_work),
            first: time(config.peer_block_secs, defaults.first),
            longest: time(config.peer_block_max_secs, defaults.longest),
            private_addresses: config
                .peer_block_private
                .unwrap_or(defaults.private_addresses),
        }
    }

    /// How many packets a second one neighbour may send of its own that cost this
    /// node a key operation: announces, link requests, and what is sealed for a
    /// destination without a link. Ten path requests count for one of them. For
    /// what it passes on for others it is ten times as many. `0` is no limit.
    ///
    /// A neighbour is a connection to a server of this node, the far end of a
    /// direct path, or a peer on the local network. At a plain UDP interface it is
    /// each address that the interface sends to, and all others together.
    pub fn key_work(mut self, per_second: u32) -> Self {
        self.key_work = per_second;
        self
    }

    /// How long an address is blocked, the `first` time and at the `longest`. It is
    /// twice as long each time, until the address has done nothing wrong for a
    /// day. A `first` of zero blocks nobody.
    pub fn block_for(mut self, first: Duration, longest: Duration) -> Self {
        self.first = first;
        self.longest = longest;
        self
    }

    /// Whether an address inside a network, or on this machine, is blocked too.
    /// It is not by default: behind one there may be a proxy, and then everybody
    /// has it.
    pub fn private_addresses(mut self, too: bool) -> Self {
        self.private_addresses = too;
        self
    }

    /// Whether an address stands for one neighbour.
    pub(crate) fn is_one_neighbour(&self, ip: IpAddr) -> bool {
        self.private_addresses || non_public_reason(ip).is_none()
    }

    /// Whether it can be blocked for what that one does.
    fn block(&self, ip: IpAddr) -> bool {
        !self.first.is_zero() && self.is_one_neighbour(ip)
    }
}

/// How much somebody may still bring, counted in key operations.
#[derive(Debug)]
pub(super) struct Budget {
    /// So much a second. Zero is no limit.
    rate: f64,
    left: f64,
    most: f64,
    /// What came above it lately.
    over: f64,
    at: Instant,
}

impl Budget {
    pub(super) fn new(rate: f64, now: Instant) -> Self {
        Self {
            rate,
            left: rate,
            most: rate * KEPT,
            over: 0.0,
            at: now,
        }
    }

    /// Without what was not used earlier.
    pub(super) fn that_keeps_nothing(self) -> Self {
        Self {
            most: self.rate,
            ..self
        }
    }

    fn earns(&mut self, now: Instant) {
        let earned = now.saturating_duration_since(self.at).as_secs_f64() * self.rate;
        self.at = self.at.max(now);
        self.left = (self.left + earned).min(self.most);
        self.over = (self.over - earned * FLOOD).max(0.0);
    }

    /// Whether at least half of it is left `now`.
    pub(super) fn has_half(&mut self, now: Instant) -> bool {
        self.earns(now);
        self.left >= self.most / 2.0
    }

    /// Whether there is so much left for a packet that comes `now`.
    pub(super) fn pays(&mut self, costs: f64, now: Instant) -> bool {
        self.earns(now);
        let pays = self.rate == 0.0 || costs <= self.left;
        if pays {
            self.left -= costs;
        } else {
            // No more than is forgotten in a while.
            self.over = (self.over + costs).min(self.rate * FLOOD * KEPT);
        }
        pays
    }

    /// Whether what came lately, up to `now`, is a flood.
    pub(super) fn floods(&mut self, now: Instant) -> bool {
        self.earns(now);
        self.flood() >= 1.0
    }

    /// How much of a flood came: 1 is one second of it.
    fn flood(&self) -> f64 {
        if self.over > 0.0 {
            self.over / (self.rate * FLOOD)
        } else {
            0.0
        }
    }

    /// Whether there was one. The next one starts from nothing.
    fn had_a_flood(&mut self) -> bool {
        let had = self.flood() >= 1.0;
        if had {
            self.over = 0.0;
        }
        had
    }
}

/// What one neighbour may bring.
#[derive(Debug)]
pub(super) struct Allowance {
    own: Budget,
    /// What others make it send: what it passes on for them, and its answers.
    passing: Budget,
}

impl Allowance {
    pub(super) fn new(rate: f64, now: Instant) -> Self {
        Self {
            own: Budget::new(rate, now),
            passing: Budget::new(rate * PASSING, now),
        }
    }

    /// The host may have set another limit since the last packet.
    pub(super) fn keeps_to(&mut self, rate: f64, now: Instant) {
        if rate != self.own.rate {
            *self = Self::new(rate, now);
        }
    }

    /// Whether `packet`, that `sender` can send and that costs so much, is within it.
    pub(super) fn pays(&mut self, packet: &[u8], sender: Sender, costs: f64, now: Instant) -> bool {
        let budget = if sender == Sender::Anybody && is_its_own(packet) {
            &mut self.own
        } else {
            &mut self.passing
        };
        budget.pays(costs, now)
    }
}

/// How much this node still bears from a neighbour, in broken packets. It bears
/// one more each second, up to [`Patience::ALL`].
#[derive(Debug, Clone, Copy)]
struct Patience {
    left: f64,
    at: Instant,
}

impl Patience {
    const ALL: f64 = 100.0;

    fn new(now: Instant) -> Self {
        Self {
            left: Self::ALL,
            at: now,
        }
    }

    /// Whether there is any left after this.
    fn bears(&mut self, packets: f64, now: Instant) -> bool {
        let rest = now.saturating_duration_since(self.at).as_secs_f64();
        self.at = self.at.max(now);
        self.left = (self.left + rest).min(Self::ALL) - packets;
        self.left > 0.0
    }
}

/// What a neighbour did that nobody else can have made it do.
#[derive(Debug, Clone, Copy, PartialEq)]
pub(crate) enum Offence {
    /// It sent what is no packet.
    Broken,
    /// It announced a destination and could not sign for it.
    Forged,
    /// It sent a second of a flood, or so much of one.
    Flood(f64),
    /// Its packet had not the access code of this node. Whoever has another one
    /// gets nothing out of the connection and may as well be disconnected. But
    /// it may be a slip, and to mend that must not take until a block is over.
    AccessCode,
}

impl Offence {
    /// How many broken packets it is worth.
    fn weighs(self) -> f64 {
        match self {
            Offence::Broken | Offence::Forged | Offence::AccessCode => 1.0,
            Offence::Flood(seconds) => 10.0 * seconds,
        }
    }

    fn name(self) -> &'static str {
        match self {
            Offence::Broken => "broken",
            Offence::Forged => "forged",
            Offence::Flood(_) => "flood",
            Offence::AccessCode => "access-code",
        }
    }
}

/// An address that this node takes nothing from
/// ([`blocked_addresses`](crate::ReticulumNode::blocked_addresses)).
#[derive(Debug, Clone, PartialEq, Eq)]
#[non_exhaustive]
pub struct BlockedAddress {
    /// An IPv4 address, or the first one of an IPv6 /64, which is blocked as a
    /// whole.
    pub address: IpAddr,
    /// For how long it still is. `None` is until the host says otherwise.
    pub remaining: Option<Duration>,
    /// Whether the host blocked it. This node did, if not.
    pub by_host: bool,
}

/// What this node knows about an address that did something wrong.
#[derive(Debug)]
struct Record {
    patience: Patience,
    /// How often it was blocked.
    times: u32,
    until: Option<Instant>,
}

impl Record {
    fn new(now: Instant) -> Self {
        Self {
            patience: Patience::new(now),
            times: 0,
            until: None,
        }
    }

    fn blocked(&self, now: Instant) -> bool {
        self.until.is_some_and(|until| lasts(Some(until), now))
    }
}

/// Whether a block that ends then, or not by itself, is still one.
fn lasts(until: Option<Instant>, now: Instant) -> bool {
    until.is_none_or(|until| now < until)
}

struct Known {
    limits: PeerLimits,
    addresses: LruMap<SourceKey, Record>,
    /// What the host said of an address last, and until when that holds. These
    /// are its own to count.
    by_host: HashMap<SourceKey, (Word, Option<Instant>)>,
}

/// What a host can say of an address.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Word {
    Blocked,
    /// It knows who that is.
    Vouched,
}

impl Known {
    /// What the host said of an address, if that holds.
    fn word(&self, source: &SourceKey, now: Instant) -> Option<Word> {
        let (word, until) = self.by_host.get(source)?;
        lasts(*until, now).then_some(*word)
    }

    /// The host says something new of an address, for so long.
    fn hears(&mut self, source: SourceKey, word: Word, time: Option<Duration>, now: Instant) {
        if self.by_host.len() == self.by_host.capacity() {
            self.by_host.retain(|_, (_, until)| lasts(*until, now));
        }
        let until = time.map(|time| now + time.min(FOR_EVER));
        self.by_host.insert(source, (word, until));
    }

    /// It no longer says this of an address. Whether it did.
    fn takes_back(&mut self, source: &SourceKey, word: Word, now: Instant) -> bool {
        let said = self.word(source, now) == Some(word);
        if said {
            self.by_host.remove(source);
        }
        said
    }

    /// Every address that it said this of, and for how long that still holds.
    fn of_the_host(
        &self,
        word: Word,
        now: Instant,
    ) -> impl Iterator<Item = (IpAddr, Option<Duration>)> + '_ {
        let said = self.by_host.iter();
        said.filter(move |(_, (said, until))| *said == word && lasts(*until, now))
            .map(move |(source, (_, until))| (source.ip(), remains(*until, now)))
    }
}

/// How long something holds that ends then, or not by itself.
fn remains(until: Option<Instant>, now: Instant) -> Option<Duration> {
    until.map(|until| until.saturating_duration_since(now))
}

/// Hears of each address this node blocks, why and for how long.
pub(crate) type Tell = Box<dyn Fn(IpAddr, &'static str, Duration) + Send + Sync>;

/// What a node knows about the addresses that connect to its servers. Asked when
/// one connects, and when one did something wrong.
pub(crate) struct Guard {
    known: Mutex<Known>,
    /// What the limits say about key work. Asked with every packet.
    key_work: AtomicU32,
    /// Where the connections are. Their lock is not taken while `known` is
    /// locked: they ask here with theirs held.
    servers: Mutex<Vec<Weak<Mutex<ConnTracker>>>>,
    /// The direct paths, whom each one leads to, and what ends it.
    paths: Mutex<Vec<(SourceKey, Weak<Notify>)>>,
    tell: Tell,
}

impl Guard {
    pub(crate) fn new(limits: PeerLimits, tell: Tell) -> Arc<Self> {
        Arc::new(Self {
            key_work: AtomicU32::new(limits.key_work),
            known: Mutex::new(Known {
                limits,
                addresses: LruMap::new(ADDRESSES),
                by_host: HashMap::new(),
            }),
            servers: Mutex::default(),
            paths: Mutex::default(),
            tell,
        })
    }

    /// For a test about something else.
    #[cfg(test)]
    pub(crate) fn quiet() -> Arc<Self> {
        Self::new(PeerLimits::default(), Box::new(|_, _, _| {}))
    }

    /// A server has started whose connections are in `tracker`.
    pub(crate) fn serves(&self, tracker: &Arc<Mutex<ConnTracker>>) {
        let mut servers = self.servers.lock_recover();
        servers.retain(|server| server.strong_count() > 0);
        servers.push(Arc::downgrade(tracker));
    }

    /// There is a direct path to this address. It has to end when what this
    /// returns says so: the host has blocked the address.
    pub(crate) fn leads_to(&self, ip: IpAddr, now: Instant) -> Arc<Notify> {
        let ends = Arc::new(Notify::new());
        let mut paths = self.paths.lock_recover();
        paths.retain(|(_, path)| path.strong_count() > 0);
        paths.push((ip.into(), Arc::downgrade(&ends)));
        drop(paths);
        // Maybe just before.
        if !self.lets_in(ip, false, now) {
            ends.notify_one();
        }
        ends
    }

    pub(crate) fn limits(&self) -> PeerLimits {
        self.known.lock_recover().limits
    }

    /// They hold from now on, for whoever is there too.
    pub(crate) fn set_limits(&self, limits: PeerLimits) {
        self.known.lock_recover().limits = limits;
        self.key_work.store(limits.key_work, Ordering::Relaxed);
    }

    /// How much a neighbour may bring in a second, zero for no limit.
    pub(super) fn rate(&self) -> f64 {
        f64::from(self.key_work.load(Ordering::Relaxed))
    }

    /// Whether `source` may connect to a server of this node, that blocks addresses
    /// itself or only for the host. The host has the last word.
    pub(crate) fn lets_in(&self, source: impl Into<SourceKey>, itself: bool, now: Instant) -> bool {
        let source = source.into();
        let mut known = self.known.lock_recover();
        match known.word(&source, now) {
            Some(word) => word == Word::Vouched,
            None => {
                let record = known.addresses.get(&source).filter(|_| itself);
                !record.is_some_and(|record| record.blocked(now))
            }
        }
    }

    /// Whether the host knows who is at that address.
    pub(super) fn vouches_for(&self, source: SourceKey, now: Instant) -> bool {
        self.known.lock_recover().word(&source, now) == Some(Word::Vouched)
    }

    /// Hold `what` against an address. Whether that was too much.
    fn blames(&self, source: SourceKey, what: Offence, now: Instant) -> bool {
        let mut known = self.known.lock_recover();
        let limits = known.limits;
        if !limits.block(source.ip()) || known.word(&source, now) == Some(Word::Vouched) {
            return false;
        }
        if !known.addresses.contains_key(&source) {
            if known.addresses.len() == ADDRESSES {
                // Nobody gets out of a block because others do something wrong.
                known
                    .addresses
                    .evict_lru_where(|_, record| !record.blocked(now));
            }
            known.addresses.insert(source, Record::new(now));
        }
        let Some(record) = known.addresses.get_mut(&source) else {
            return false;
        };
        if record.blocked(now) {
            return true;
        }
        let quiet = now.saturating_duration_since(record.patience.at);
        if quiet >= FORGOTTEN {
            *record = Record::new(now);
        }
        if record.patience.bears(what.weighs(), now) {
            return false;
        }
        let doubled = 2u32.saturating_pow(record.times);
        let longest = limits.longest.max(limits.first);
        let time = limits.first.saturating_mul(doubled).min(longest);
        let until = now + time.min(FOR_EVER);
        *record = Record {
            patience: Patience::new(until),
            times: record.times.saturating_add(1),
            until: Some(until),
        };
        drop(known);
        (self.tell)(source.ip(), what.name(), time);
        true
    }

    /// Block an address for the host, for so long or until it says otherwise, and
    /// end every connection from there and every direct path to it.
    pub(crate) fn block(&self, ip: IpAddr, time: Option<Duration>, now: Instant) {
        let source = SourceKey::from(ip);
        let known = &self.known;
        known.lock_recover().hears(source, Word::Blocked, time, now);
        let servers = self.servers.lock_recover();
        for server in servers.iter().filter_map(Weak::upgrade) {
            server.lock_recover().dismiss_from(source);
        }
        let paths = self.paths.lock_recover();
        let there = paths.iter().filter(|(to, _)| *to == source);
        for ends in there.filter_map(|(_, path)| path.upgrade()) {
            ends.notify_one();
        }
    }

    /// Whether the address was blocked. This node has forgotten why, too.
    pub(crate) fn unblock(&self, ip: IpAddr, now: Instant) -> bool {
        let source = SourceKey::from(ip);
        let mut known = self.known.lock_recover();
        let itself = known.addresses.remove(&source);
        known.takes_back(&source, Word::Blocked, now)
            || itself.is_some_and(|record| record.blocked(now))
    }

    /// The host knows who is at an address, for so long or until it says otherwise.
    /// What was held against it is forgotten.
    pub(crate) fn vouch(&self, ip: IpAddr, time: Option<Duration>, now: Instant) {
        let source = SourceKey::from(ip);
        let mut known = self.known.lock_recover();
        known.addresses.remove(&source);
        known.hears(source, Word::Vouched, time, now);
    }

    /// Whether the host had vouched for the address. It does not any more.
    pub(crate) fn unvouch(&self, ip: IpAddr, now: Instant) -> bool {
        let mut known = self.known.lock_recover();
        known.takes_back(&ip.into(), Word::Vouched, now)
    }

    /// Every address the host vouches for, and for how long it still does.
    pub(crate) fn vouched(&self, now: Instant) -> Vec<(IpAddr, Option<Duration>)> {
        let known = self.known.lock_recover();
        let vouched = known.of_the_host(Word::Vouched, now).collect();
        vouched
    }

    /// Every blocked address. One that the host blocked is there once, as that.
    pub(crate) fn blocked(&self, now: Instant) -> Vec<BlockedAddress> {
        let known = &*self.known.lock_recover();
        let of_the_host = known.of_the_host(Word::Blocked, now);
        let its_own = known.addresses.iter().filter_map(|(source, record)| {
            let blocked = record.blocked(now) && known.word(source, now).is_none();
            blocked.then(|| (source.ip(), remains(record.until, now)))
        });
        let blocked = |by_host: bool| {
            move |(address, remaining): (IpAddr, Option<Duration>)| BlockedAddress {
                address,
                remaining,
                by_host,
            }
        };
        let of_the_host = of_the_host.map(blocked(true));
        of_the_host.chain(its_own.map(blocked(false))).collect()
    }
}

/// Whoever is at the other end of a connection to one of this node's servers, or
/// sends to one of its UDP sockets ([`Neighbour::by_udp`]).
pub(crate) struct Neighbour {
    guard: Arc<Guard>,
    source: SourceKey,
    /// Whether an address stands for one neighbour at this server.
    itself: bool,
    /// For packets with another access code.
    patience: Mutex<Patience>,
    /// Ends the connection.
    dismiss: Box<dyn Fn() + Send + Sync>,
    pub(crate) counts: Arc<Counts>,
}

/// What there was of a neighbour's packets, for the status tools.
#[derive(Debug)]
pub(crate) struct Counts {
    /// This node did not take them: too many, or none at all.
    pub(crate) refused: Counter64,
    /// Those that were none, and forged ones. The reference's
    /// `protocol_violations`.
    pub(crate) wrong: Counter64,
    /// Those with another access code. Its `ifac_violations`.
    pub(crate) wrong_codes: Counter64,
}

impl Default for Counts {
    fn default() -> Self {
        let [refused, wrong, wrong_codes] = [0; 3].map(Counter64::new);
        Self {
            refused,
            wrong,
            wrong_codes,
        }
    }
}

impl Counts {
    pub(crate) fn now(&self) -> NotTaken {
        let [refused, wrong, wrong_codes] =
            [&self.refused, &self.wrong, &self.wrong_codes].map(|n| n.load(Ordering::Relaxed));
        NotTaken {
            refused,
            wrong,
            wrong_codes,
        }
    }
}

/// [`Counts`] at one time, of one neighbour or of several.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub(crate) struct NotTaken {
    pub(crate) refused: u64,
    pub(crate) wrong: u64,
    pub(crate) wrong_codes: u64,
}

impl std::ops::AddAssign for NotTaken {
    fn add_assign(&mut self, more: Self) {
        self.refused += more.refused;
        self.wrong += more.wrong;
        self.wrong_codes += more.wrong_codes;
    }
}

impl Neighbour {
    /// `itself` is whether the server blocks addresses for what they do.
    pub(crate) fn new(
        guard: &Arc<Guard>,
        ip: IpAddr,
        itself: bool,
        dismiss: Box<dyn Fn() + Send + Sync>,
        counts: Arc<Counts>,
        now: Instant,
    ) -> Arc<Self> {
        Arc::new(Self {
            guard: Arc::clone(guard),
            source: ip.into(),
            itself,
            patience: Mutex::new(Patience::new(now)),
            dismiss,
            counts,
        })
    }

    /// Whoever sends to a UDP socket. A packet says itself where it comes from
    /// there, so nothing is held against anybody. It is only counted.
    pub(crate) fn by_udp(guard: &Arc<Guard>, now: Instant) -> Arc<Self> {
        let nowhere = IpAddr::V4(std::net::Ipv4Addr::UNSPECIFIED);
        Self::new(guard, nowhere, false, Box::new(|| {}), Arc::default(), now)
    }

    /// Whether it came to a server where an address is nobody in particular, as
    /// behind a proxy.
    pub(crate) fn has_everybodys_address(&self) -> bool {
        !self.itself && !self.source.ip().is_unspecified()
    }

    /// Whether the connection has to end for `what` it did.
    fn has_to_go(&self, what: Offence, now: Instant) -> bool {
        match what {
            Offence::AccessCode => {
                self.counts.wrong_codes.fetch_add(1, Ordering::Relaxed);
                return !self.patience.lock_recover().bears(what.weighs(), now);
            }
            Offence::Broken | Offence::Forged => {
                self.counts.wrong.fetch_add(1, Ordering::Relaxed);
            }
            Offence::Flood(_) => {}
        }
        self.itself && self.guard.blames(self.source, what, now)
    }

    /// It did `what`: the event loop found out.
    pub(crate) fn blame(&self, what: Offence, now: Instant) {
        if self.has_to_go(what, now) {
            (self.dismiss)();
        }
    }
}

/// How a connection goes on after a read.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum Next {
    Read,
    /// Nothing is read before then.
    ReadAt(Instant),
    End,
}

/// What a connection's task asks about what it has read.
pub(crate) struct Watch {
    neighbour: Arc<Neighbour>,
    allowance: Allowance,
    /// When it last carried something of a link.
    linked: Option<Instant>,
    ends: bool,
}

impl Watch {
    pub(crate) fn new(neighbour: Arc<Neighbour>, now: Instant) -> Self {
        let allowance = Allowance::new(neighbour.guard.rate(), now);
        Self {
            neighbour,
            allowance,
            linked: None,
            ends: false,
        }
    }

    /// Whether to hand on a frame that was read `now`.
    pub(crate) fn takes(&mut self, frame: &[u8], now: Instant) -> bool {
        self.allowance.keeps_to(self.neighbour.guard.rate(), now);
        let takes = has_access_code(frame) || self.judges(frame, now);
        if !takes {
            let refused = &self.neighbour.counts.refused;
            refused.fetch_add(1, Ordering::Relaxed);
        }
        takes
    }

    fn judges(&mut self, frame: &[u8], now: Instant) -> bool {
        let Ok(header) = PacketHeader::parse(frame) else {
            if is_its_own(frame) {
                self.ends |= self.neighbour.has_to_go(Offence::Broken, now);
            }
            self.allowance.pays(frame, Sender::Anybody, LITTLE, now);
            return false;
        };
        if header.flags.dest_type == DestinationType::Link {
            self.linked = Some(now);
        }
        let rule = Traffic::of(&header).rule();
        let costs = match (rule.costs_a_key, rule.from) {
            (true, _) => 1.0,
            (false, Sender::Anybody) => LITTLE,
            (false, Sender::Asked | Sender::LinkEnds) => return true,
        };
        self.allowance.pays(frame, rule.from, costs, now)
    }

    /// How to go on, after a read whose frames were all asked about.
    pub(crate) fn next(&mut self, now: Instant) -> Next {
        let own_flood = self.allowance.own.had_a_flood();
        let floods = self.allowance.passing.had_a_flood() || own_flood;
        if own_flood {
            self.ends |= self.neighbour.has_to_go(Offence::Flood(1.0), now);
        }
        let carries_a_link = self
            .linked
            .is_some_and(|at| now.saturating_duration_since(at) < LINKED);
        if self.ends {
            Next::End
        } else if floods && !carries_a_link {
            Next::ReadAt(now + PAUSE)
        } else {
            Next::Read
        }
    }
}

/// To connect anew is no way out: what there was of a flood counts.
impl Drop for Watch {
    fn drop(&mut self) {
        let own = &self.allowance.own;
        if own.over > 0.0 {
            let part = Offence::Flood(own.flood());
            self.neighbour.has_to_go(part, own.at);
        }
    }
}

/// Packets as they are on the wire, for the tests of who may bring how many.
#[cfg(test)]
pub(super) mod packets {
    /// One that was passed on so often.
    pub(in crate::interfaces) fn frame(flags: u8, to: u8, context: u8, hops: u8) -> Vec<u8> {
        let mut frame = vec![flags, hops];
        frame.extend([to; 16]);
        frame.push(context);
        frame.extend([0x33; 80]);
        frame
    }

    pub(in crate::interfaces) fn announce(hops: u8) -> Vec<u8> {
        frame(0x01, 0x11, 0, hops)
    }

    pub(in crate::interfaces) fn link_request(hops: u8) -> Vec<u8> {
        frame(0x02, 0x11, 0, hops)
    }

    pub(in crate::interfaces) fn sealed(hops: u8) -> Vec<u8> {
        frame(0x00, 0x11, 0, hops)
    }

    pub(in crate::interfaces) fn path_request(hops: u8) -> Vec<u8> {
        let mut frame = frame(0x08, 0x11, 0, hops);
        frame[2..18].copy_from_slice(&leviculum_core::egress::PATH_REQUEST_DEST);
        frame
    }

    /// What a link proof is to whoever looks at the header.
    pub(in crate::interfaces) fn link_proof(hops: u8) -> Vec<u8> {
        frame(0x0f, 0x11, 0xff, hops)
    }

    pub(in crate::interfaces) fn proof_on_a_link() -> Vec<u8> {
        frame(0x0f, 0x11, 0, 0)
    }

    pub(in crate::interfaces) fn datagram() -> Vec<u8> {
        frame(0x0c, 0x11, 0xf0, 0)
    }

    /// The header of the longer kind, and not all of it.
    pub(in crate::interfaces) fn broken(hops: u8) -> Vec<u8> {
        frame(0x41, 0x11, 0, hops)[..30].to_vec()
    }
}

#[cfg(test)]
mod tests {
    use std::sync::atomic::AtomicUsize;

    use super::super::tcp_admission::AdmissionConfig;
    use super::packets::*;
    use super::*;

    const HERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 88, 99, 7));
    const THERE: IpAddr = IpAddr::V4(std::net::Ipv4Addr::new(192, 88, 99, 8));

    type Told = Arc<Mutex<Vec<(IpAddr, &'static str, u64)>>>;

    fn node(limits: PeerLimits) -> (Arc<Guard>, Told) {
        let told = Told::default();
        let hears = Arc::clone(&told);
        let tell = move |ip, why, time: Duration| {
            hears.lock_recover().push((ip, why, time.as_secs()));
        };
        (Guard::new(limits, Box::new(tell)), told)
    }

    /// Somebody who connected, and how often it was told to leave.
    fn neighbour(
        guard: &Arc<Guard>,
        ip: IpAddr,
        itself: bool,
        now: Instant,
    ) -> (Arc<Neighbour>, Arc<AtomicUsize>) {
        let told = Arc::new(AtomicUsize::new(0));
        let hears = Arc::clone(&told);
        let dismiss = Box::new(move || {
            hears.fetch_add(1, Ordering::Relaxed);
        });
        let counts = Arc::default();
        (
            Neighbour::new(guard, ip, itself, dismiss, counts, now),
            told,
        )
    }

    /// Whether `what` is what it may do a hundred times, less one.
    fn is_borne_ninety_nine_times(
        (neighbour, told): &(Arc<Neighbour>, Arc<AtomicUsize>),
        what: Offence,
        now: Instant,
    ) {
        for n in 1..=100 {
            assert_eq!(
                told.load(Ordering::Relaxed),
                0,
                "{what:?} for the {n}. time"
            );
            neighbour.blame(what, now);
        }
        assert_eq!(told.load(Ordering::Relaxed), 1, "{what:?}");
    }

    /// The end of a connection that reads what the other end sends.
    struct End {
        watch: Watch,
        now: Instant,
        read: u64,
        taken: u64,
        not_read: Duration,
        ended: bool,
    }

    impl End {
        fn new(guard: &Arc<Guard>, ip: IpAddr, now: Instant) -> Self {
            Self::at_a_server(guard, ip, true, now)
        }

        fn at_a_server(guard: &Arc<Guard>, ip: IpAddr, itself: bool, now: Instant) -> Self {
            Self {
                watch: Watch::new(neighbour(guard, ip, itself, now).0, now),
                now,
                read: 0,
                taken: 0,
                not_read: Duration::ZERO,
                ended: false,
            }
        }

        fn reads(&mut self, frames: &[&[u8]]) {
            for frame in frames {
                self.read += 1;
                self.taken += u64::from(self.watch.takes(frame, self.now));
            }
            match self.watch.next(self.now) {
                Next::Read => {}
                Next::ReadAt(at) => {
                    self.not_read += at - self.now;
                    self.now = at;
                }
                Next::End => self.ended = true,
            }
        }

        /// So many of `frame` a second, for so many seconds or until it ends.
        /// What the other end has to send while nobody reads is not sent.
        fn goes_on(&mut self, frame: &[u8], a_second: u32, seconds: f64) {
            let until = self.now + Duration::from_secs_f64(seconds);
            // A read is a millisecond's worth, and one frame at the least.
            let at_once = (a_second / 1_000).max(1);
            let frames = vec![frame; at_once as usize];
            while self.now < until && !self.ended {
                self.reads(&frames);
                self.now += Duration::from_secs(1) * at_once / a_second;
            }
        }

        fn waits(&mut self, seconds: u64) {
            self.now += Duration::from_secs(seconds);
        }
    }

    /// A call, a fast transfer of messages with a proof for each, and what a node
    /// has to say besides: none of it is touched, however long it goes on.
    #[test]
    fn a_neighbour_that_floods_nobody_notices_nothing() {
        let (guard, told) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        // Whoever has hundreds of destinations says so when it connects.
        for _ in 0..450 {
            end.reads(&[&announce(0), &link_request(0)]);
        }
        for second in 0..60 {
            for _ in 0..10 {
                let mut frames = vec![datagram(); 100];
                frames.extend(vec![proof_on_a_link(); 10_000]);
                frames.extend([link_request(0), sealed(0), path_request(0)]);
                // It is a relay, and they come from all over.
                for frame in [announce(3), link_request(1), sealed(2), path_request(1)] {
                    frames.extend(vec![frame; 100]);
                }
                end.reads(&frames.iter().map(Vec::as_slice).collect::<Vec<_>>());
                end.now += Duration::from_millis(100);
            }
            assert_eq!(end.taken, end.read, "after {second} s");
        }
        assert_eq!((end.not_read, end.ended), (Duration::ZERO, false));
        assert!(told.lock_recover().is_empty());
    }

    /// As many as it may from the start, and what it did not use for ten seconds.
    #[test]
    fn what_is_not_used_is_kept_for_a_while() {
        let (guard, _) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        for (waits, may) in [(0, 1_000), (3, 3_000), (3_600, 10_000)] {
            end.waits(waits);
            let before = end.taken;
            for _ in 0..12_000 {
                end.taken += u64::from(end.watch.takes(&announce(0), end.now));
            }
            assert_eq!(end.taken - before, may, "after {waits} s");
        }
    }

    /// The time of a packet is when its reader looked, and two readers can have
    /// looked in the other order.
    #[test]
    fn no_time_counts_twice() {
        let now = Instant::now();
        let later = now + Duration::from_secs(1);
        let mut budget = Budget::new(10.0, now);
        let paid = [now, later, now, later, now, later]
            .map(|at| (0..100).filter(|_| budget.pays(1.0, at)).count());
        assert_eq!(paid, [10, 10, 0, 0, 0, 0]);
    }

    /// What each kind counts for. What is passed on may be ten times as many.
    #[test]
    fn each_kind_has_its_price() {
        for (frame, may) in [
            (announce(0), 1_000),
            (link_request(0), 1_000),
            (sealed(0), 1_000),
            (link_proof(0), 10_000),
            (path_request(0), 10_000),
            (announce(1), 10_000),
            (link_proof(7), 10_000),
            (path_request(1), 100_000),
            (datagram(), u64::MAX),
            (proof_on_a_link(), u64::MAX),
        ] {
            let (guard, _) = node(PeerLimits::new());
            let mut end = End::new(&guard, HERE, Instant::now());
            for _ in 0..200_000 {
                end.taken += u64::from(end.watch.takes(&frame, end.now));
            }
            // Ten tenths are not one to a computer.
            let expected = may.min(200_000);
            assert!(
                end.taken.abs_diff(expected) <= 1,
                "{}: {frame:?}",
                end.taken
            );
        }
    }

    /// Five times too much is a neighbour that is badly set up: it gets what it
    /// may have, and nothing else follows.
    #[test]
    fn a_little_too_much_is_dropped_and_no_more() {
        let (guard, told) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        end.goes_on(&announce(0), 5_000, 3_600.0);
        assert!(
            (3_600_000..=3_602_000).contains(&end.taken),
            "{}",
            end.taken
        );
        assert_eq!((end.not_read, end.ended), (Duration::ZERO, false));
        assert!(told.lock_recover().is_empty());
    }

    /// A flood is hardly read, ends in half a minute, and does not come back for
    /// ten minutes.
    #[test]
    fn a_flood_is_not_read_and_ends() {
        let (guard, told) = node(PeerLimits::new());
        let began = Instant::now();
        let mut end = End::new(&guard, HERE, began);
        end.goes_on(&link_request(0), 200_000, 600.0);
        let took = end.now - began;
        assert!(end.ended);
        assert!(took < Duration::from_secs(30), "{took:?}");
        assert!(
            end.not_read > took * 9 / 10,
            "{:?} of {took:?}",
            end.not_read
        );
        assert!(end.taken < 1_000 * (took.as_secs() + 2), "{}", end.taken);
        assert_eq!(*told.lock_recover(), [(HERE, "flood", 600)]);

        assert!(!guard.lets_in(HERE, true, end.now));
        assert!(guard.lets_in(THERE, true, end.now));
        end.waits(599);
        assert!(!guard.lets_in(HERE, true, end.now));
        end.waits(1);
        assert!(guard.lets_in(HERE, true, end.now));
    }

    /// The same over many connections ends the sooner.
    #[test]
    fn sixteen_connections_are_no_better_than_one() {
        let (guard, _) = node(PeerLimits::new());
        let began = Instant::now();
        let mut ends = Vec::from_iter((0..16).map(|_| End::new(&guard, HERE, began)));
        let mut now = began;
        while ends.iter().any(|end| !end.ended) {
            now += Duration::from_millis(10);
            for end in &mut ends {
                if end.now < now && !end.ended {
                    end.now = now;
                    end.reads(&vec![announce(0).as_slice(); 1_000]);
                }
            }
            assert!(now - began < Duration::from_secs(5));
        }
    }

    /// Nor is it to connect anew before a flood is one.
    #[test]
    fn to_connect_anew_is_no_way_out() {
        let (guard, told) = node(PeerLimits::new());
        let began = Instant::now();
        let mut now = began;
        while guard.lets_in(HERE, true, now) {
            let mut end = End::new(&guard, HERE, now);
            end.reads(&vec![announce(0).as_slice(); 10_000]);
            assert_eq!(end.not_read, Duration::ZERO);
            now += Duration::from_millis(100);
            assert!(now - began < Duration::from_secs(5));
        }
        assert_eq!(*told.lock_recover(), [(HERE, "flood", 600)]);
    }

    /// A call goes on whatever comes beside it. The neighbour has to go all the
    /// same, if it is its own flood.
    #[test]
    fn a_connection_with_a_link_is_read_all_the_time() {
        for (hops, goes) in [(0, true), (1, false)] {
            let (guard, _) = node(PeerLimits::new());
            let mut end = End::new(&guard, HERE, Instant::now());
            let flood = vec![announce(hops); 1_000];
            let mut frames = Vec::from_iter(flood.iter().map(Vec::as_slice));
            let of_the_call = datagram();
            frames.push(&of_the_call);
            for _ in 0..60_000 {
                end.reads(&frames);
                end.now += Duration::from_millis(1);
            }
            assert_eq!(end.not_read, Duration::ZERO);
            assert_eq!(end.ended, goes, "passed on {hops} times");
            // A quarter of a minute after the call it is not read again.
            end.waits(15);
            end.ended = false;
            end.goes_on(&announce(1), 1_000_000, 1.0);
            assert!(goes || !end.not_read.is_zero());
        }
    }

    /// Twenty times the limit beside a call, which is just a flood: that is held
    /// against the neighbour second by second, not read by read.
    #[test]
    fn a_flood_beside_a_call_counts_once() {
        let (guard, _) = node(PeerLimits::new());
        let began = Instant::now();
        let mut end = End::new(&guard, HERE, began);
        let (one, of_the_call) = (announce(0), datagram());
        let mut frames = vec![one.as_slice(); 20];
        frames.push(&of_the_call);
        while !end.ended {
            end.reads(&frames);
            end.now += Duration::from_millis(1);
            assert!(end.now - began < Duration::from_secs(60));
        }
        let took = end.now - began;
        assert!(took > Duration::from_secs(10), "{took:?}");
        assert_eq!(end.not_read, Duration::ZERO);
    }

    /// Whatever others send through a neighbour, it is not blamed for it. It is
    /// limited, at ten times as much, and not read when it is far more.
    #[test]
    fn nobody_answers_for_what_others_send_through_them() {
        let (guard, told) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        for frame in [announce(1), link_request(4), sealed(128)] {
            end.goes_on(&frame, 1_000_000, 100.0);
        }
        let not_read = end.not_read;
        assert!(not_read > Duration::from_secs(250), "{not_read:?}");
        end.goes_on(&broken(1), 1_000_000, 100.0);
        assert!(!end.ended);
        assert!(told.lock_recover().is_empty());
        assert!(guard.lets_in(HERE, true, end.now));

        // An honest relay behind which somebody floods passes on what it can.
        let mut end = End::new(&guard, HERE, Instant::now());
        end.goes_on(&link_request(1), 50_000, 100.0);
        assert_eq!((end.not_read, end.ended), (Duration::ZERO, false));
    }

    /// Nor for whoever asks a server for a link, again and again: it answers, and
    /// what it says for itself has its place as before.
    #[test]
    fn nobody_answers_for_who_asks_them() {
        // Two hundred a second are far too many for the second one.
        for limit in [1_000, 20] {
            let (guard, told) = node(PeerLimits::new().key_work(limit));
            let mut end = End::new(&guard, HERE, Instant::now());
            let (answer, own) = (link_proof(0), announce(0));
            let answers = vec![answer.as_slice(); 15 * limit as usize / 1_000 + 5];
            for _ in 0..100_000 {
                end.reads(&answers);
                end.now += Duration::from_millis(1);
                if limit == 1_000 {
                    let before = end.taken;
                    end.reads(&[&own]);
                    assert_eq!(end.taken, before + 1);
                }
            }
            assert!(!end.ended, "with {limit}");
            assert!(told.lock_recover().is_empty(), "with {limit}");
            assert!(guard.lets_in(HERE, true, end.now));
        }
    }

    /// What is no packet, and what nobody signed: a hundred of them, and one more
    /// each second.
    #[test]
    fn a_neighbour_that_makes_no_sense_has_to_go() {
        let (guard, told) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        end.goes_on(&broken(0), 1, 3_600.0);
        assert!(!end.ended);
        end.waits(100);
        for n in 1..=100 {
            assert!(!end.ended, "after {n}");
            end.reads(&[&broken(0)]);
        }
        assert!(end.ended);
        assert_eq!(end.taken, 0);
        assert_eq!(*told.lock_recover(), [(HERE, "broken", 600)]);

        // The event loop finds out about the signatures.
        let there = neighbour(&guard, THERE, true, end.now);
        is_borne_ninety_nine_times(&there, Offence::Forged, end.now);
        assert_eq!(told.lock_recover()[1..], [(THERE, "forged", 600)]);
    }

    /// Whoever has not the access code is disconnected, wherever it is, and may
    /// come back: that may have been a slip.
    #[test]
    fn a_wrong_access_code_ends_the_connection_and_blocks_nobody() {
        let (guard, told) = node(PeerLimits::new());
        let now = Instant::now();
        for (ip, itself) in [(HERE, true), (THERE, false), ([127, 0, 0, 1].into(), true)] {
            let somebody = neighbour(&guard, ip, itself, now);
            is_borne_ninety_nine_times(&somebody, Offence::AccessCode, now);
            assert!(guard.lets_in(ip, true, now));
        }
        assert!(told.lock_recover().is_empty());
        // What has one says nothing that could be judged here.
        let mut end = End::new(&guard, HERE, now);
        let mut masked = broken(0);
        masked[0] |= 0x80;
        end.goes_on(&masked, 100_000, 60.0);
        assert_eq!((end.taken, end.ended), (end.read, false));
    }

    /// An address that is not one neighbour's is never blocked: what is inside a
    /// network, and whatever comes to a server behind a proxy.
    #[test]
    fn an_address_that_many_have_is_not_blocked() {
        let private: [IpAddr; 5] = [
            [127, 0, 0, 1].into(),
            [10, 1, 2, 3].into(),
            [100, 64, 0, 1].into(),
            "fd00::1".parse().unwrap(),
            "::ffff:192.168.1.1".parse().unwrap(),
        ];
        let open = private.map(|ip| (ip, true)).into_iter();
        for (ip, itself) in open.chain([(HERE, false)]) {
            let (guard, told) = node(PeerLimits::new());
            let now = Instant::now();
            let mut end = End::at_a_server(&guard, ip, itself, now);
            for (flood, a_second) in [(announce(0), 200_000), (broken(0), 1_000_000)] {
                let before = end.not_read;
                end.goes_on(&flood, a_second, 20.0);
                let paused = end.not_read - before;
                assert!(paused > Duration::from_secs(15), "{ip}: {paused:?}");
            }
            assert!(!end.ended, "{ip}");
            assert!(guard.lets_in(ip, true, end.now));
            assert!(told.lock_recover().is_empty());
        }
        // Unless the host wants it so.
        let (guard, _) = node(PeerLimits::new().private_addresses(true));
        assert!(private.iter().all(|ip| guard.limits().block(*ip)));
    }

    /// Twice as long each time and an hour at the most, and a day after the last
    /// one was over from the start again.
    #[test]
    fn a_block_is_longer_each_time() {
        let (guard, told) = node(PeerLimits::new());
        let mut now = Instant::now();
        let has_to_go = |now| {
            let here = neighbour(&guard, HERE, true, now);
            is_borne_ninety_nine_times(&here, Offence::Forged, now);
            assert!(!guard.lets_in(HERE, true, now));
        };
        for minutes in [10, 20, 40, 60, 60] {
            has_to_go(now);
            now += Duration::from_secs(minutes * 60 - 1);
            assert!(!guard.lets_in(HERE, true, now), "after {minutes} min");
            now += Duration::from_secs(1);
            assert!(guard.lets_in(HERE, true, now), "after {minutes} min");
        }
        now += FORGOTTEN - Duration::from_secs(60);
        has_to_go(now);
        now += Duration::from_secs(60 * 60) + FORGOTTEN;
        has_to_go(now);
        let times = Vec::from_iter(told.lock_recover().iter().map(|(_, _, time)| time / 60));
        assert_eq!(times, [10, 20, 40, 60, 60, 60, 10]);
    }

    /// Whoever sets only the first time to more than an hour means it.
    #[test]
    fn a_block_is_as_long_as_the_first_time_says() {
        let [short, long] = [600, 7_200].map(Duration::from_secs);
        for (first, longest, times) in [(long, short, [7_200; 2]), (short, short, [600; 2])] {
            let (guard, told) = node(PeerLimits::new().block_for(first, longest));
            let mut now = Instant::now();
            for _ in 0..2 {
                let here = neighbour(&guard, HERE, true, now);
                is_borne_ninety_nine_times(&here, Offence::Forged, now);
                now += first;
            }
            assert_eq!([0, 1].map(|n| told.lock_recover()[n].2), times);
        }
    }

    /// A time that no clock can add up is for ever.
    #[test]
    fn a_block_can_last_for_ever() {
        let (guard, told) = node(PeerLimits::new().block_for(Duration::MAX, Duration::ZERO));
        let now = Instant::now();
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Forged, now);
        guard.block(THERE, Some(Duration::MAX), now);
        let later = now + FOR_EVER / 2;
        for ip in [HERE, THERE] {
            assert!(!guard.lets_in(ip, true, later), "{ip}");
        }
        assert_eq!(guard.blocked(later).len(), 2);
        assert_eq!(*told.lock_recover(), [(HERE, "forged", u64::MAX)]);
    }

    /// The others at a blocked address stay until they do something wrong
    /// themselves, and then they go at once.
    #[test]
    fn a_block_is_for_new_connections() {
        let (guard, told) = node(PeerLimits::new());
        let now = Instant::now();
        let mut good = End::new(&guard, HERE, now);
        let mut other = End::new(&guard, HERE, now);
        let mut bad = End::new(&guard, HERE, now);
        bad.reads(&vec![broken(0).as_slice(); 100]);
        assert!(bad.ended);
        assert!(!guard.lets_in(HERE, true, now));
        good.goes_on(&announce(0), 100, 60.0);
        good.goes_on(&datagram(), 1_000, 60.0);
        assert_eq!((good.taken, good.ended), (good.read, false));
        other.reads(&[&broken(0)]);
        assert!(other.ended);
        assert_eq!(told.lock_recover().len(), 1);
    }

    /// Without a limit nothing is dropped, and what makes no sense is still held
    /// against its sender. Without a time nobody is blocked.
    #[test]
    fn a_host_can_do_without() {
        let (guard, _) = node(PeerLimits::new().key_work(0));
        let mut end = End::new(&guard, HERE, Instant::now());
        end.goes_on(&announce(0), 1_000_000, 10.0);
        assert_eq!((end.taken, end.ended), (end.read, false));
        end.goes_on(&broken(0), 1_000, 10.0);
        assert!(end.ended);

        let nobody = PeerLimits::new().block_for(Duration::ZERO, Duration::ZERO);
        let (guard, told) = node(nobody);
        let mut end = End::new(&guard, HERE, Instant::now());
        end.goes_on(&announce(0), 1_000_000, 100.0);
        end.goes_on(&broken(0), 1_000, 100.0);
        assert!(!end.ended && told.lock_recover().is_empty());
        assert!(end.not_read > Duration::from_secs(90));
    }

    /// In both kinds of config. A value that is none stops the node, or it would
    /// run without the limit that somebody meant to set.
    #[test]
    fn the_limits_are_what_the_config_says() {
        let ini = |lines: &str| {
            let config = crate::ini_config::parse_ini(&format!("[reticulum]\n{lines}"))?;
            Ok::<_, String>(PeerLimits::of(&config.reticulum))
        };
        let toml = |lines: &str| {
            let config: Result<crate::config::Config, _> =
                toml::from_str(&format!("[reticulum]\n{lines}"));
            let config = config.map_err(|e| e.to_string())?;
            Ok::<_, String>(PeerLimits::of(&config.reticulum))
        };
        let seconds = Duration::from_secs;
        let all = "peer_key_work = 50\npeer_block_secs = 5\npeer_block_max_secs = 500\n";
        let set = PeerLimits::new()
            .key_work(50)
            .block_for(seconds(5), seconds(500))
            .private_addresses(true);
        assert_eq!(ini(&format!("{all}peer_block_private = yes\n")), Ok(set));
        assert_eq!(toml(&format!("{all}peer_block_private = true\n")), Ok(set));
        for says in [ini(""), toml("")] {
            assert_eq!(says, Ok(PeerLimits::new()));
        }
        let none = PeerLimits::new().block_for(Duration::ZERO, seconds(3_600));
        for says in [ini("peer_block_secs = 0\n"), toml("peer_block_secs = 0\n")] {
            assert_eq!(says, Ok(none));
        }
        for key in [
            "peer_key_work",
            "peer_block_secs",
            "peer_block_max_secs",
            "peer_block_private",
        ] {
            for wrong in ["-1", "many"] {
                let told = ini(&format!("{key} = {wrong}\n")).expect_err(key);
                assert!(told.contains(key), "{told}");
                assert!(toml(&format!("{key} = \"{wrong}\"\n")).is_err(), "{key}");
            }
        }
    }

    /// Would catch: a limit that the host raises or lifts for a neighbour that is
    /// losing packets, and that goes on losing them until it connects again.
    #[test]
    fn a_new_limit_holds_for_who_is_there() {
        let (guard, _) = node(PeerLimits::new());
        let mut end = End::new(&guard, HERE, Instant::now());
        let mut takes = |limit: u32| {
            guard.set_limits(PeerLimits::new().key_work(limit));
            let before = end.taken;
            end.goes_on(&announce(0), 2_000, 10.0);
            end.taken - before
        };
        // A second's worth at first, and then as they come.
        for (limit, expected) in [
            (1_000, 11_000),
            (1_000, 10_000),
            (200, 2_200),
            (0, 20_000),
            (1_500, 16_500),
        ] {
            let took = takes(limit);
            assert!(took.abs_diff(expected) <= 2, "{took} with {limit}");
        }
    }

    /// The host blocks whom it wants, at every server, and for as long as it
    /// wants.
    #[test]
    fn the_host_has_the_last_word() {
        let (guard, told) = node(PeerLimits::new());
        let mut now = Instant::now();
        let home = IpAddr::from([192, 168, 1, 7]);
        guard.block(home, None, now);
        guard.block(THERE, Some(Duration::from_secs(60)), now);
        for itself in [false, true] {
            assert!(!guard.lets_in(home, itself, now));
            assert!(!guard.lets_in(THERE, itself, now));
            assert!(guard.lets_in(HERE, itself, now));
        }
        let mut listed = guard.blocked(now);
        listed.sort_by_key(|blocked| blocked.address);
        let blocked = |address, seconds: Option<u64>, by_host| BlockedAddress {
            address,
            remaining: seconds.map(Duration::from_secs),
            by_host,
        };
        let expected = [blocked(THERE, Some(60), true), blocked(home, None, true)];
        listed.sort_by_key(|blocked| blocked.address != THERE);
        assert_eq!(listed, expected);

        now += Duration::from_secs(60);
        assert!(guard.lets_in(THERE, true, now));
        assert!(!guard.unblock(THERE, now));
        assert_eq!(guard.blocked(now), [blocked(home, None, true)]);
        assert!(guard.unblock(home, now));
        assert!(guard.lets_in(home, true, now));

        // It lets go of what the node blocked, and what it blocks twice is there
        // once, as the host's.
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Forged, now);
        assert_eq!(guard.blocked(now), [blocked(HERE, Some(600), false)]);
        guard.block(HERE, Some(Duration::from_secs(5)), now);
        assert_eq!(guard.blocked(now), [blocked(HERE, Some(5), true)]);
        now += Duration::from_secs(5);
        assert_eq!(guard.blocked(now), [blocked(HERE, Some(595), false)]);
        assert!(guard.unblock(HERE, now));
        assert!(guard.lets_in(HERE, true, now));
        // And the next time is the first one again.
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Forged, now);
        assert_eq!(told.lock_recover()[1..], [(HERE, "forged", 600)]);
    }

    /// An address of IPv6 costs nothing to change within its /64.
    #[test]
    fn a_whole_prefix_is_one_neighbour() {
        let (guard, _) = node(PeerLimits::new());
        let now = Instant::now();
        let at = |ip: &str| ip.parse::<IpAddr>().unwrap();
        for n in 0..100 {
            let ip = at(&format!("2a01:4f8:1:2::{n:x}"));
            neighbour(&guard, ip, true, now)
                .0
                .blame(Offence::Forged, now);
        }
        assert!(!guard.lets_in(at("2a01:4f8:1:2:ffff::1"), true, now));
        assert!(guard.lets_in(at("2a01:4f8:1:3::1"), true, now));
        assert_eq!(guard.blocked(now)[0].address, at("2a01:4f8:1:2::"));
    }

    /// However many addresses there are, the table has its size, and what is let
    /// go of first is what has been quiet for longest.
    #[test]
    fn as_many_addresses_as_there_are_places() {
        let (guard, _) = node(PeerLimits::new());
        let now = Instant::now();
        let ip = |n: u32| IpAddr::from((0x0b00_0000 + n).to_be_bytes());
        let bad = |n| {
            let somebody = neighbour(&guard, ip(n), true, now);
            is_borne_ninety_nine_times(&somebody, Offence::Forged, now);
        };
        bad(0);
        bad(1);
        for n in 2..=ADDRESSES as u32 {
            // The first one keeps trying.
            assert!(!guard.lets_in(ip(0), true, now));
            bad(n);
        }
        assert!(!guard.lets_in(ip(0), true, now));
        assert!(guard.lets_in(ip(1), true, now));
        assert!(!guard.lets_in(ip(2), true, now));
        assert_eq!(guard.blocked(now).len(), ADDRESSES);
        // The host's own are not among them.
        for n in 0..5_000 {
            guard.block(ip(1_000_000 + n), None, now);
        }
        assert_eq!(guard.blocked(now).len(), ADDRESSES + 5_000);
    }

    /// This node blocks nobody that the host knows, whatever comes from there: only
    /// what is too much is dropped. When the host no longer knows them they start
    /// afresh.
    #[test]
    fn whom_the_host_knows_is_not_blocked() {
        let (guard, told) = node(PeerLimits::new());
        let mut now = Instant::now();
        let is_let_in = |now| [false, true].map(|itself| guard.lets_in(HERE, itself, now));
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Broken, now);
        assert_eq!(is_let_in(now), [true, false]);

        let hour = Duration::from_secs(3_600);
        guard.vouch(HERE, Some(hour), now);
        assert_eq!(is_let_in(now), [true; 2]);
        assert_eq!(guard.blocked(now), []);
        assert_eq!(guard.vouched(now), [(HERE, Some(hour))]);
        let mut end = End::new(&guard, HERE, now);
        end.goes_on(&broken(0), 1_000, 10.0);
        end.goes_on(&announce(0), 100_000, 60.0);
        assert!(!end.ended && end.not_read > Duration::from_secs(20));
        assert!(end.taken < 100_000, "{}", end.taken);
        drop(end);
        assert_eq!(told.lock_recover().len(), 1, "that was before");

        now += hour;
        assert_eq!(guard.vouched(now), []);
        assert_eq!(is_let_in(now), [true; 2]);
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Broken, now);
        assert_eq!(is_let_in(now), [true, false]);
        assert_eq!(told.lock_recover().len(), 2);
    }

    /// What the host says last holds, and to take one thing back leaves the other.
    #[test]
    fn the_last_word_of_the_host_holds() {
        let (guard, _) = node(PeerLimits::new());
        let now = Instant::now();
        let lists = || (guard.blocked(now).len(), guard.vouched(now).len());
        guard.vouch(HERE, None, now);
        assert_eq!(guard.vouched(now), [(HERE, None)]);
        assert!(!guard.unblock(HERE, now), "nobody had");
        assert_eq!(lists(), (0, 1));
        guard.block(HERE, None, now);
        assert_eq!(lists(), (1, 0));
        assert!(!guard.lets_in(HERE, false, now));
        assert!(!guard.unvouch(HERE, now), "that is over");
        assert_eq!(lists(), (1, 0));
        guard.vouch(HERE, None, now);
        assert_eq!(lists(), (0, 1));
        assert!(guard.lets_in(HERE, true, now));
        assert!(guard.unvouch(HERE, now));
        assert!(!guard.unvouch(HERE, now));
        assert_eq!(lists(), (0, 0));
        assert!(guard.lets_in(HERE, true, now));
    }

    /// The host lets in whom the node had blocked. When it takes that back, what
    /// was held against them before is forgotten.
    #[test]
    fn whom_the_host_knew_starts_afresh() {
        let (guard, _) = node(PeerLimits::new());
        let now = Instant::now();
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Broken, now);
        assert!(!guard.lets_in(HERE, true, now));
        guard.vouch(HERE, None, now);
        assert!(guard.unvouch(HERE, now));
        assert!(guard.lets_in(HERE, true, now));
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Broken, now);
    }

    /// Whoever has thousands of addresses gets nobody out of a block with one
    /// mistake at each.
    #[test]
    fn a_block_outlasts_what_others_do() {
        let (guard, _) = node(PeerLimits::new());
        let now = Instant::now();
        let here = neighbour(&guard, HERE, true, now);
        is_borne_ninety_nine_times(&here, Offence::Forged, now);
        for n in 0..3 * ADDRESSES as u32 {
            let ip = IpAddr::from((0x0b00_0000 + n).to_be_bytes());
            let (somebody, _) = neighbour(&guard, ip, true, now);
            somebody.blame(Offence::Forged, now);
        }
        assert_eq!(guard.known.lock_recover().addresses.len(), ADDRESSES);
        assert_eq!(guard.blocked(now).len(), 1);
        assert!(!guard.lets_in(HERE, true, now));
    }

    /// What a server asks when somebody connects.
    mod at_the_door {
        use tokio::sync::oneshot::Receiver;

        use super::super::super::tcp_admission::{Admission, Refusal};
        use super::*;

        fn server(guard: &Guard, config: AdmissionConfig) -> Arc<Mutex<ConnTracker>> {
            let tracker = Arc::new(Mutex::new(ConnTracker::new(config)));
            guard.serves(&tracker);
            tracker
        }

        /// Whether the log says so when somebody is turned away.
        fn is_logged(
            tracker: &Mutex<ConnTracker>,
            guard: &Guard,
            ip: IpAddr,
            now: Instant,
        ) -> bool {
            match tracker.lock_recover().admit_by(guard, ip, now) {
                Admission::Accept { .. } => panic!("{ip} is let in"),
                Admission::Refuse { report, .. } => report,
            }
        }

        fn connects(
            tracker: &Mutex<ConnTracker>,
            guard: &Guard,
            ip: IpAddr,
            now: Instant,
        ) -> Result<(u64, Receiver<()>), Refusal> {
            match tracker.lock_recover().admit_by(guard, ip, now) {
                Admission::Accept { id, close, .. } => Ok((id, close)),
                Admission::Refuse { reason, .. } => Err(reason),
            }
        }

        fn is_told(close: &mut Receiver<()>) -> bool {
            close.try_recv().is_ok()
        }

        /// The host's word is for those who are connected too, at every server.
        #[test]
        fn a_host_ends_what_it_blocks() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            let first = server(&guard, AdmissionConfig::default());
            let second = server(
                &guard,
                AdmissionConfig {
                    block_peers: false,
                    ..Default::default()
                },
            );
            let mut of =
                |ip| [&first, &second, &second].map(|to| connects(to, &guard, ip, now).unwrap().1);
            let [mut here, mut there] = [HERE, THERE].map(&mut of);
            guard.block(HERE, None, now);
            assert!(here.iter_mut().all(is_told));
            assert!(!there.iter_mut().any(is_told));
            for to in [&first, &second] {
                // The log has it already, with the time and the reason.
                assert!(!is_logged(to, &guard, HERE, now));
                assert_eq!(
                    connects(to, &guard, HERE, now).unwrap_err(),
                    Refusal::Blocked
                );
                assert_eq!(to.lock_recover().stats().blocked, 2);
                // The connections it ends hold their places until they have.
                assert!(to.lock_recover().stats().connections > 1);
            }
            guard.unblock(HERE, now);
            assert!(connects(&first, &guard, HERE, now).is_ok());
        }

        /// What a node blocks itself is blocked where an address is one
        /// neighbour's.
        #[test]
        fn a_server_behind_a_proxy_takes_everybody() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            let open = server(&guard, AdmissionConfig::default());
            let behind = AdmissionConfig {
                block_peers: false,
                ..Default::default()
            };
            let behind = server(&guard, behind);
            let here = neighbour(&guard, HERE, true, now);
            is_borne_ninety_nine_times(&here, Offence::Broken, now);
            assert_eq!(
                connects(&open, &guard, HERE, now).unwrap_err(),
                Refusal::Blocked
            );
            assert!(connects(&behind, &guard, HERE, now).is_ok());
        }

        /// To come and go all the time: four times what an address may hold in
        /// sixteen seconds, whether or not it is gone again.
        #[test]
        fn who_connects_all_the_time_waits() {
            // That is no block, so it is not over without any.
            let nobody = PeerLimits::new().block_for(Duration::ZERO, Duration::ZERO);
            for limits in [PeerLimits::new(), nobody] {
                has_to_wait_with(limits);
            }
        }

        fn has_to_wait_with(limits: PeerLimits) {
            let (guard, told) = node(limits);
            let began = Instant::now();
            let places = AdmissionConfig {
                max_connections_per_source: 3,
                ..Default::default()
            };
            let tracker = server(&guard, places);
            let comes_and_goes = |ip, now| {
                let came = connects(&tracker, &guard, ip, now).map(|(id, _)| id);
                came.map(|id| tracker.lock_recover().remove(id))
            };
            for second in 0..12 {
                let now = began + Duration::from_secs(second);
                assert_eq!(comes_and_goes(HERE, now), Ok(()));
            }
            let now = began + Duration::from_secs(12);
            // The log says so once.
            assert!(is_logged(&tracker, &guard, HERE, now));
            assert!(!is_logged(&tracker, &guard, HERE, now));
            assert_eq!(comes_and_goes(HERE, now), Err(Refusal::Hurry));
            assert_eq!(comes_and_goes(THERE, now), Ok(()));
            assert_eq!(tracker.lock_recover().stats().capped, 3);
            // The sixteen seconds began with the first, and are over then.
            let sixteen = Duration::from_secs(16);
            let too_soon = began + sixteen - Duration::from_millis(1);
            assert_eq!(comes_and_goes(HERE, too_soon), Err(Refusal::Hurry));
            let over = began + sixteen + Duration::from_millis(10);
            assert_eq!(comes_and_goes(HERE, over), Ok(()));
            // Nobody is blocked for it, and an address many have is not counted.
            assert!(told.lock_recover().is_empty());
            for _ in 0..1_000 {
                assert_eq!(comes_and_goes([127, 0, 0, 1].into(), now), Ok(()));
            }
            // Nor is any at a server behind a proxy.
            let places = AdmissionConfig {
                block_peers: false,
                ..places
            };
            let behind = server(&guard, places);
            for _ in 0..1_000 {
                let (id, _) = connects(&behind, &guard, HERE, now).unwrap();
                behind.lock_recover().remove(id);
            }
        }

        /// Everybody behind a proxy has the proxy's address. The host may know who is
        /// at that address elsewhere: here it still is nobody, and connections that say
        /// nothing make room.
        #[test]
        fn behind_a_proxy_nobody_is_known_by_the_address() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            guard.vouch(HERE, None, now);
            let places = AdmissionConfig {
                max_connections_per_source: 3,
                max_connections: 2,
                block_peers: false,
                ..Default::default()
            };
            let behind = server(&guard, places);
            for _ in 0..2 {
                connects(&behind, &guard, HERE, now).unwrap();
            }
            match behind.lock_recover().admit_by(&guard, HERE, now) {
                Admission::Accept { evicted, .. } => {
                    assert_eq!(evicted.expect("one goes").reason, "evicted");
                }
                refused => panic!("{refused:?}"),
            }
            let places = AdmissionConfig {
                max_connections: 0,
                ..places
            };
            let behind = server(&guard, places);
            for _ in 0..3 {
                connects(&behind, &guard, HERE, now).unwrap();
            }
            let refused = connects(&behind, &guard, HERE, now).unwrap_err();
            assert_eq!(refused, Refusal::Source);
        }

        /// Somebody the host knows has four times the places, and may come four
        /// times as often.
        #[test]
        fn whom_the_host_knows_has_more_places() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            let places = AdmissionConfig {
                max_connections_per_source: 3,
                ..Default::default()
            };
            let tracker = server(&guard, places);
            guard.vouch(THERE, None, now);
            for (ip, may_hold) in [(HERE, 3), (THERE, 12)] {
                let came: Vec<_> = (0..may_hold)
                    .map(|_| connects(&tracker, &guard, ip, now).unwrap().0)
                    .collect();
                assert_eq!(
                    connects(&tracker, &guard, ip, now).unwrap_err(),
                    Refusal::Source
                );
                for id in came {
                    tracker.lock_recover().remove(id);
                }
                let mut more = 0;
                let refused = loop {
                    match connects(&tracker, &guard, ip, now) {
                        Ok((id, _)) => tracker.lock_recover().remove(id),
                        Err(refused) => break refused,
                    }
                    more += 1;
                };
                // The one that found no place counted as well.
                assert_eq!((more, refused), (3 * may_hold - 1, Refusal::Hurry));
            }
        }

        /// Strangers hold every place, and all of them have said something. Nobody
        /// gets in but whom the host knows, in the place of who came last from where
        /// the most are. Nobody the host knows has to make room, with or without a
        /// word.
        #[test]
        fn a_full_server_has_room_for_whom_the_host_knows() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            let places = AdmissionConfig {
                max_connections: 7,
                ..Default::default()
            };
            let tracker = server(&guard, places);
            let [other, silent, known] = [9, 10, 11].map(|n| IpAddr::from([192, 88, 99, n]));
            guard.vouch(THERE, None, now);
            guard.vouch(known, None, now);
            let comes = |ip, speaks| {
                let (id, close) = connects(&tracker, &guard, ip, now).unwrap();
                if speaks {
                    tracker.lock_recover().mark_spoken(id);
                }
                close
            };
            let mut stay = vec![
                comes(HERE, true),
                comes(THERE, true),
                comes(THERE, true),
                comes(THERE, false),
            ];
            let mut goes = [comes(HERE, true), comes(silent, false)];
            stay.push(comes(other, true));

            let makes_room = || match tracker.lock_recover().admit_by(&guard, known, now) {
                Admission::Accept { evicted, .. } => evicted.expect("somebody goes"),
                refused => panic!("{refused:?}"),
            };
            let first = makes_room();
            assert_eq!((first.peer, first.reason), (silent, "evicted"));
            for stranger in [HERE, other, silent] {
                let refused = connects(&tracker, &guard, stranger, now).unwrap_err();
                assert_eq!(refused, Refusal::Total);
            }
            let next = makes_room();
            assert_eq!((next.peer, next.reason), (HERE, "replaced"));
            for closed in [first, next] {
                closed.close();
            }
            assert!(goes.iter_mut().all(is_told) && !stay.iter_mut().any(is_told));
            let stats = tracker.lock_recover().stats();
            assert_eq!((stats.connections, stats.silent_closed), (7, 1));
            assert_eq!(stats.capped, 4);

            // Until nobody is left but whom the host knows.
            assert_eq!([(); 2].map(|()| makes_room().peer), [other, HERE]);
            let refused = connects(&tracker, &guard, known, now).unwrap_err();
            assert_eq!(refused, Refusal::Total);
        }

        /// A neighbour that has to go is told once, and its place is free when it
        /// went.
        #[test]
        fn a_neighbour_leaves_its_place() {
            let (guard, _) = node(PeerLimits::new());
            let now = Instant::now();
            let tracker = server(&guard, AdmissionConfig::default());
            let (id, mut close) = connects(&tracker, &guard, HERE, now).unwrap();
            let (_, mut other) = connects(&tracker, &guard, HERE, now).unwrap();
            let at = Arc::clone(&tracker);
            let dismiss = Box::new(move || at.lock_recover().dismiss(id));
            let neighbour = Neighbour::new(&guard, HERE, true, dismiss, Arc::default(), now);
            for _ in 0..200 {
                neighbour.blame(Offence::Broken, now);
            }
            assert!(is_told(&mut close));
            assert!(!is_told(&mut other));
            assert_eq!(tracker.lock_recover().stats().connections, 2);
            tracker.lock_recover().remove(id);
            assert_eq!(tracker.lock_recover().stats().connections, 1);
        }
    }
}
