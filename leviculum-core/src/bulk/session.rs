//! One link's bulk session: its streams, and what it takes to deliver them.

use alloc::collections::{BTreeMap, BTreeSet, VecDeque};
use alloc::vec::Vec;
use core::ops::Range;

use super::company::{Calls, Each, Flows, Meter, Traffic, UNDER_WAY_US};
use super::control::{answer_pause_us, news_pause_us, Acked, Control, Room, Trip};
use super::control::{ANSWER_BYTES, ANSWER_PACKETS_MAX, ANSWER_PAUSE_MAX_US};
use super::insist::{Beside, Needs};
use super::ranges::Ranges;
use super::trains::Trains;
use super::turns::Turns;
use super::uplink::Through;
use super::wire::{self, Frame, Reader, Writer};
use super::{FIRST_CREDIT, FIRST_STREAMS, LATE};

/// Priorities a stream can have; 0 goes first.
pub(super) const PRIORITIES: usize = 4;
/// How important a packet is that belongs to no stream, if nothing is under
/// way: as a plain transfer.
const PLAIN: usize = 2;
/// And that of pictures. Before those comes sound.
pub(super) const PICTURES: usize = 1;
/// An acknowledgement waits this long for a second packet to name.
const ACK_DELAY_US: u64 = 5_000;
const _: () = assert!(ANSWER_PAUSE_MAX_US <= ACK_DELAY_US);
/// For this many packets one is due, if the last was long enough ago.
const ACK_EVERY: u32 = 2;
/// Ranges of received packets remembered; a packet older than all of them
/// is taken for a repeat.
const SEEN_RANGES_MAX: usize = 64;
/// Ranges of acknowledged packets remembered, to be done quickly with what an
/// ACK names again. It names the newest few.
const ACKED_RANGES_MAX: usize = 256;
/// How far beyond the path's window frames may go that are no stream data. The
/// peer's transfer waits for some of them, so they do not wait for ours; but
/// they need an answer too, and a peer that gives none gets no more.
const CONTROL_ROOM: u64 = 16 * 1024;
/// The same for the most important streams, a call's sound: a third of a second
/// of it. It has to be there soon, and is too little to make a queue.
const SOUND_ROOM: u64 = 6_000;
/// Who has had more to send than its path took for so long is no call.
const BEHIND_US: u64 = 5_000_000;
/// How many newer packets have to be acknowledged before one counts as lost,
/// to begin with, and at most once the path has shown that it reorders.
const REORDER_FIRST: u64 = 3;
const REORDER_MAX: u64 = 4096;
/// Packets remembered that are not under way any more: lost ones may still
/// turn out to have been overtaken.
const SETTLED_MAX: usize = 2 * REORDER_MAX as usize;
/// The clock's grain for loss and probe timers.
const GRAIN_US: u64 = 1_000;
/// A rate is measured over at least this long, if so much time went by at all,
/// however much of it others had the uplink.
const OWN_TIME_MIN_US: u64 = 2 * GRAIN_US;
/// The longest wait between two probes of a path that does not answer.
const PROBE_WAIT_MAX_US: u64 = 3_000_000;
/// What a received piece costs beside its bytes: its place among the others
/// and what an allocation is rounded up to.
const PIECE_COST: usize = 128;
/// Pieces that follow each other are put together up to this size.
const PIECE_MIN: usize = 4 * 1024;
/// What a stream takes from its writer on however slow a path, and how many
/// times what the path holds: a lost packet keeps everything behind it for
/// another round trip or two.
const SEND_BUFFER_MIN: u64 = 256 * 1024;
const SEND_BUFFER_PATHS: u64 = 4;
/// What a stream takes however much the others have taken.
const SEND_BUFFER_LEAST: u64 = 16 * 1024;
/// And how many times what arrives in a round trip a receiver is ready to
/// hold, for the same reason, and because the peer is still speeding up.
const WINDOW_PATHS: u64 = 6;
/// A stream frame this small is not worth starting when more is to follow.
const FRAGMENT_MIN: usize = 32;
/// Streams are short when they have waited for the path for this long without
/// a break, and for a round trip: a picture that is not out by now is in the
/// way of the next.
const SHORT_AFTER_US: u64 = 50_000;
/// How long after it told its peer of its traffic it waits before it says only
/// how much that is by now.
const TELL_AGAIN_US: u64 = 100_000;

/// What all streams together may have when each may have `window`.
const fn in_all(window: u64) -> u64 {
    window + window / 2
}

/// What a session is ready to hold, and how much delay it may cause.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Config {
    /// Bytes one incoming stream may have on the way or unread, to begin
    /// with and at most. In between it doubles while it holds the peer back,
    /// each time with the host's leave ([`Session::window_wanted`]). All
    /// streams together may have half as much again, so that one stream left
    /// unread does not stop the others.
    pub first_window: u64,
    pub window: u64,
    /// Incoming streams open at a time.
    pub streams: u64,
    /// The most bytes an outgoing stream takes from its writer before they
    /// are acknowledged. It takes less where the path holds less.
    pub send_buffer: u64,
    /// The queueing delay this session may add to the path it shares,
    /// microseconds.
    pub queue_delay_us: u64,
    /// The round trip to expect before one was measured, microseconds.
    pub first_rtt_us: u64,
}

impl Default for Config {
    fn default() -> Self {
        Config {
            first_window: 1 << 20,
            window: 32 << 20,
            streams: 1024,
            send_buffer: 32 << 20,
            queue_delay_us: 25_000,
            first_rtt_us: 333_000,
        }
    }
}

/// Something the host may want to act on.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Event {
    /// The peer opened a stream.
    Incoming(u64),
    /// A stream that had nothing to read has something: bytes, its end, or
    /// the news that the peer gave it up.
    Readable(u64),
    /// A stream whose writer found no room has some.
    Writable(u64),
    /// Everything written to a stream, its end included, has reached the
    /// peer. The stream is gone.
    Delivered(u64),
    /// The peer wants no more of a stream. The stream is gone.
    Stopped { id: u64, code: u64 },
    /// A stream had not arrived by its deadline ([`Session::set_deadline`])
    /// and was given up. The stream is gone.
    Late(u64),
    /// [`Session::open`] was refused and would be granted now.
    MayOpen,
}

/// What [`Session::read`] found.
#[derive(Debug, PartialEq, Eq)]
pub enum Read {
    /// The next bytes.
    Chunk(Chunk),
    /// Nothing yet; [`Event::Readable`] says when.
    Pending,
    /// Everything was read. The stream is gone.
    End,
    /// The peer gave the stream up. The stream is gone.
    Reset(u64),
    /// There is no such stream (any more), or the host stopped it.
    Gone,
}

/// Bytes of a stream, in the buffer they arrived in.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Chunk {
    buf: Vec<u8>,
    at: usize,
    end: usize,
}

impl Chunk {
    /// Drop the first `n` bytes.
    pub fn advance(&mut self, n: usize) {
        self.at = (self.at + n).min(self.end);
    }

    /// The bytes alone.
    pub fn into_vec(mut self) -> Vec<u8> {
        self.buf.truncate(self.end);
        self.buf.drain(..self.at);
        self.buf
    }

    fn cost(&self) -> usize {
        self.buf.capacity() + PIECE_COST
    }

    /// Append what follows, in a buffer that has little to spare.
    fn join(&mut self, next: &[u8]) {
        self.buf.truncate(self.end);
        let need = self.end + next.len();
        if need > self.buf.capacity() {
            let some = (2 * self.end).min(PIECE_MIN).max(need);
            self.buf.reserve_exact(some - self.end);
        }
        self.buf.extend_from_slice(next);
        self.end = need;
    }
}

impl core::ops::Deref for Chunk {
    type Target = [u8];
    fn deref(&self) -> &[u8] {
        &self.buf[self.at..self.end]
    }
}

/// Why a session ended.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Failure {
    /// The peer broke the protocol, in this way.
    Broken(&'static str),
    /// The peer says this end did, with the code it gave.
    Closed(u64),
}

/// What [`Session::handle`] did with a packet.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Taken {
    /// It is the peer's, and new.
    Fresh,
    /// Seen before, or older than anything remembered.
    Repeat,
    /// This end's own, sent back to it.
    Own,
    /// Not a packet of this protocol.
    Malformed,
    /// The session has ended.
    Ended,
}

/// A packet that [`Session::poll`] wrote.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Packet {
    /// Its length.
    pub len: usize,
    /// Whether it only says what has arrived. It takes no room to speak of,
    /// and the peer's transfer waits for it: worth sending ahead of others.
    pub quiet: bool,
    /// The priority of the most important stream in it. Without any, that of
    /// the most important one this end has under way, or that of a plain
    /// transfer. A host with a queue of its own may let packets of other
    /// sessions go first by it, but has to keep those of one session in their
    /// order.
    pub priority: u8,
    /// When that stream was opened, if it is one of a group: of those the
    /// oldest goes first.
    pub since_us: Option<u64>,
    /// Which of the session's packets it is. A host that did not send it at
    /// once says when it did ([`Session::left`]).
    pub number: u64,
}

/// What a session has done so far.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct SessionStats {
    /// Packets sent, and bytes in them.
    pub sent_packets: u64,
    pub sent_bytes: u64,
    /// Bytes of them acknowledged, and bytes taken for lost and sent again.
    pub delivered_bytes: u64,
    pub lost_bytes: u64,
    /// Packets taken for lost that had only been overtaken.
    pub overtaken_packets: u64,
    /// Fresh packets received.
    pub received_packets: u64,
    /// Stream bytes received and read.
    pub received_bytes: u64,
    /// The rate the path is believed to carry, bytes a second; 0 before one
    /// was measured. Pictures show it too, though they never fill the path. On
    /// a medium shared by turns it is the rate within a turn.
    pub rate: u64,
    /// The smoothed round trip and the shortest, microseconds.
    pub rtt_us: u64,
    pub min_rtt_us: u64,
    /// How long what is sent now stands in queues, its own node's and those on
    /// its way, whoever filled them, microseconds.
    pub queue_us: u64,
    /// Bytes in flight, and how many may be.
    pub in_flight: u64,
    pub window: u64,
}

/// What a packet carried, to be told of its fate.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Item {
    Stream {
        id: u64,
        start: u64,
        end: u64,
        fin: bool,
    },
    Hello,
    MaxData,
    MaxStreamData(u64),
    MaxStreams,
    Reset(u64),
    Stop(u64),
    Traffic,
}

/// The items of one packet; nearly always one.
#[derive(Debug, Default)]
struct Items {
    first: Option<Item>,
    more: Vec<Item>,
}

impl Items {
    fn push(&mut self, item: Item) {
        if self.first.is_none() {
            self.first = Some(item);
        } else {
            self.more.push(item);
        }
    }

    fn into_iter(self) -> impl Iterator<Item = Item> {
        self.first.into_iter().chain(self.more)
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Fate {
    /// Written, and not yet sent by the host.
    AtHome,
    InFlight,
    Acked,
    Lost,
}

/// A packet that asks for an acknowledgement. One that does not is forgotten
/// once it is sent.
#[derive(Debug)]
struct Sent {
    number: u64,
    at: u64,
    size: u64,
    /// As large as it could be then.
    full: bool,
    fate: Fate,
    /// Which path it went out on.
    path: u32,
    /// How long, of all the time until then, the host sent others' packets
    /// while the session had some waiting.
    yielded: u64,
    /// What the host had put on the wire in all before it, if it says so.
    host_sent: Option<u64>,
    items: Items,
    mark: Mark,
    /// It went though the window had no room for it.
    beyond: bool,
}

/// How many bytes more a host's queue takes, for each priority of the stream
/// that they are of.
pub type HomeRoom = [usize; PRIORITIES];

/// The host's own queue, if packets wait there before they are sent.
#[derive(Debug, Default)]
struct Home {
    /// How much more it takes.
    room: Option<HomeRoom>,
    /// What waits there: the last so many packets that ask for an answer.
    packets: usize,
    bytes: u64,
    /// How long the one waited that left last.
    wait_us: u64,
    /// Streams wait for room there, and since when there last was some after
    /// that.
    full: bool,
    free_at: u64,
}

impl Home {
    fn empty(&mut self) {
        (self.packets, self.bytes) = (0, 0);
    }

    /// Whether it takes a packet of this priority.
    fn has_room(&self, priority: usize) -> bool {
        self.room.is_none_or(|room| room[priority] > 0)
    }

    /// It has `len` bytes more of this priority, which go before all that is
    /// less important.
    fn takes(&mut self, priority: usize, len: usize) {
        let room = self.room.iter_mut().flat_map(|room| &mut room[priority..]);
        room.for_each(|room| *room = room.saturating_sub(len));
    }
}

/// Where delivery stood when a packet was sent, for the rate it shows.
#[derive(Debug, Default, Clone, Copy)]
struct Mark {
    delivered: u64,
    delivered_at: u64,
    first_sent_at: u64,
    first_yielded: u64,
    gone: u64,
    held_back: bool,
    /// What all of the node had sent.
    of_all: u64,
}

#[derive(Debug, Default)]
struct SendStream {
    priority: usize,
    opened_at: u64,
    /// It shares its turns with the others of this group.
    group: Option<u64>,
    /// When to give it up.
    deadline: Option<u64>,
    /// That time has come, and all of it was out: it may yet arrive, but
    /// nothing of it is sent again.
    late: bool,
    /// What was written and not yet acknowledged, by the offset of each piece.
    data: VecDeque<(u64, Vec<u8>)>,
    /// Everything below is acknowledged, or given up, and gone.
    base: u64,
    /// Everything from here on was never sent.
    next: u64,
    written: u64,
    /// Acknowledged above `base`.
    acked: Ranges,
    /// Sent, lost, and to be sent again.
    lost: Ranges,
    finished: bool,
    fin_sent: bool,
    fin_acked: bool,
    credit: u64,
    /// The writer found no room and waits for an event.
    waiting: bool,
    /// Given up with this code. It has nothing else to say, and does not wait its turn
    /// for that ([`Session::write_resets`]).
    reset: Option<u64>,
    /// In its priority's queue.
    queued: bool,
}

impl SendStream {
    fn buffered(&self) -> u64 {
        self.written - self.base
    }

    /// When it was opened, if its age decides about its turn.
    fn since(&self) -> Option<u64> {
        self.group.map(|_| self.opened_at)
    }

    /// Whether all of it is out and none of it known to be lost.
    fn is_out(&self) -> bool {
        self.fin_sent && self.lost.is_empty()
    }

    /// Whether anything of it could go into a packet now.
    fn has_work(&self, session_credit: u64) -> bool {
        if self.reset.is_some() {
            return false;
        }
        !self.lost.is_empty()
            || self.next < self.written && self.next < self.credit && session_credit > 0
            || self.finished && !self.fin_sent && self.next == self.written
    }

    fn copy(&self, start: u64, out: &mut [u8]) {
        let mut piece = self.data.partition_point(|(at, _)| *at <= start) - 1;
        let mut from = (start - self.data[piece].0) as usize;
        let mut done = 0;
        while done < out.len() {
            let bytes = &self.data[piece].1[from..];
            let n = bytes.len().min(out.len() - done);
            out[done..done + n].copy_from_slice(&bytes[..n]);
            done += n;
            piece += 1;
            from = 0;
        }
    }

    fn acked(&mut self, start: u64, end: u64) {
        self.lost.remove(start, end);
        self.acked.insert(start.max(self.base), end);
        while let Some((from, to)) = self.acked.first().filter(|(from, _)| *from <= self.base) {
            debug_assert!(from <= self.base);
            self.base = to;
            self.acked.pop_first();
        }
        while self
            .data
            .front()
            .is_some_and(|(at, piece)| at + piece.len() as u64 <= self.base)
        {
            self.data.pop_front();
        }
    }
}

#[derive(Debug, Default)]
struct RecvStream {
    /// Contiguous bytes not read yet.
    ready: VecDeque<Chunk>,
    /// Pieces that arrived ahead of a missing one, by offset.
    early: BTreeMap<u64, Chunk>,
    /// Everything below was read.
    read: u64,
    /// Everything below has arrived.
    received: u64,
    /// The highest byte seen: what the session's credit is charged with.
    highest: u64,
    size: Option<u64>,
    credit: u64,
    reset: Option<u64>,
    /// The reader wants no more.
    stop: Option<u64>,
    /// The reader found nothing and waits for an event.
    waiting: bool,
}

impl RecvStream {
    fn is_readable(&self) -> bool {
        !self.ready.is_empty() || self.reset.is_some() || self.size == Some(self.received)
    }

    /// Put a piece behind what is ready. Returns how much more memory is held.
    fn make_ready(&mut self, piece: Chunk) -> usize {
        let small = piece.len() <= PIECE_MIN / 4;
        let last = self.ready.back_mut().filter(|_| small);
        if let Some(last) = last.filter(|last| last.end + piece.len() <= PIECE_MIN) {
            let before = last.cost();
            last.join(&piece);
            return last.cost() - before;
        }
        let cost = piece.cost();
        self.ready.push_back(piece);
        cost
    }
}

fn is_under_way(at: Option<u64>, now: u64) -> bool {
    at.is_some_and(|at| now < at + UNDER_WAY_US)
}

/// One end of a link's bulk session. See the [module](super).
#[derive(Debug)]
pub struct Session {
    role: u8,
    config: Config,
    control: Control,
    failure: Option<Failure>,
    close_due: bool,
    stats: SessionStats,
    events: VecDeque<Event>,

    // Packets sent.
    number: u64,
    log: VecDeque<Sent>,
    /// Numbers above the log's first that an ACK has named: no more than a way
    /// to be done with them quickly when the next one names them again. Below
    /// `acked_floor` nothing is remembered, and nothing taken from an ACK.
    acked: Ranges,
    acked_floor: u64,
    /// Every packet below this has been acknowledged or taken for lost.
    settled: u64,
    /// The newest one acknowledged, of those that asked for it. The others go
    /// ahead of what waits, and say nothing about it.
    newest_acked: Option<u64>,
    reorder: u64,
    in_flight: u64,
    /// What went though there was no room for it and is still under way, or at
    /// home.
    beyond: u64,
    /// Packets in the log whose fate is open, on whatever path they went.
    waiting: usize,
    path: u32,
    delivered: u64,
    delivered_at: u64,
    first_sent_at: u64,
    first_yielded: u64,
    yielded: u64,
    /// What the last answer showed, until the host asks ([`Self::through`]).
    through: Option<Through>,
    /// Bytes no longer in flight, delivered or not.
    gone: u64,
    /// Until more than this many are, what is measured says how much there was
    /// to send, not how much the path takes.
    held_back_until: Option<u64>,
    srtt_us: Option<f64>,
    rttvar_us: f64,
    latest_rtt_us: f64,
    lost_at: Option<u64>,
    last_sent_at: u64,
    trains: Trains,
    home: Home,
    probes: u32,
    unanswered: u32,

    // Packets received.
    seen: Ranges,
    /// Everything below is taken for seen, whatever `seen` still says.
    seen_floor: u64,
    /// The newest one that asked for an answer, and when it came.
    newest: Option<u64>,
    newest_at: u64,
    /// How many of them have come since the last answer, how much they weigh,
    /// and whether they have told more than that the path works.
    unacked: u32,
    unacked_bytes: u64,
    news: bool,
    ack_at: Option<u64>,
    ack_now: bool,
    /// When the last one went, and when the first packet came: what the peer
    /// is told of this end's clock counts from there.
    acked_at: Option<u64>,
    born_at: Option<u64>,
    answered: bool,

    // Streams sent.
    sends: BTreeMap<u64, SendStream>,
    /// Those with something to send, of each priority.
    queues: [Turns; PRIORITIES],
    /// When which one is to be given up.
    deadlines: BTreeSet<(u64, u64)>,
    opened: u64,
    peer_streams: u64,
    peer_credit: u64,
    peer_stream_credit: u64,
    /// Bytes sent for the first time, on all streams.
    offered: u64,
    /// Bytes written and not yet acknowledged, of each priority.
    buffered: Each,
    open_refused: bool,
    hello_due: bool,

    // Streams received.
    recvs: BTreeMap<u64, RecvStream>,
    accepted: u64,
    max_streams: u64,
    max_data: u64,
    /// Bytes received on all streams, as the peer's credit counts them, and
    /// bytes read or thrown away. Both count what a stream leaves out ahead of
    /// a piece; `came` is what really came.
    arrived: u64,
    consumed: u64,
    came: u64,
    /// Memory held by pieces not read yet.
    held: usize,
    /// What one stream may have now, and what it should have.
    window: u64,
    window_need: u64,
    /// Since when, and from which byte on, arrivals are counted.
    epoch_at: u64,
    epoch_from: u64,
    /// The last time the host mentioned.
    now: u64,
    credit_due: bool,
    /// Taken beyond the window for a reader that waited ([`Self::relieve`]).
    relief: u64,
    streams_due: bool,
    stream_credit_due: Vec<u64>,
    stops_due: Vec<u64>,
    /// Streams given up of which the peer has to hear: each has a place among those
    /// that may be open until then.
    resets_due: Vec<u64>,

    // Who else is about.
    /// When stream data of each priority was last sent.
    sent_at: [Option<u64>; PRIORITIES],
    /// When stream data last came.
    came_at: Option<u64>,
    /// What the host says of the node's other sessions.
    others: Traffic,
    /// What the peer says of itself, and what it was told of this end.
    peer_version: u64,
    peer: Traffic,
    told: Traffic,
    told_at: u64,
    /// How much it sends and gets of each priority, and what of that the
    /// company has not heard of.
    sent: Meter,
    got: Meter,
    sent_since: Each,
    came_until: u64,
    /// What the application gives it, and gave it since that was looked at.
    given: Meter,
    given_since: Each,
    /// What had come through when the others were told last.
    through_until: u64,
    /// Until when it counts as one that is given no more than its path takes.
    fits_until: Option<u64>,
}

impl Session {
    /// A session for the end that opened the link (`initiator`) or the other
    /// one. `packet` is the largest plaintext the link takes; `dice` any
    /// number that differs between sessions.
    pub fn new(initiator: bool, config: Config, packet: usize, dice: u64) -> Self {
        let mut config = config;
        config.first_window = config.first_window.clamp(FIRST_CREDIT, 1 << 40);
        config.window = config.window.clamp(config.first_window, 1 << 40);
        config.streams = config.streams.clamp(FIRST_STREAMS, 1 << 32);
        Session {
            role: u8::from(!initiator),
            control: Control::new(config.queue_delay_us, packet as u64, dice),
            failure: None,
            close_due: false,
            stats: SessionStats::default(),
            events: VecDeque::new(),
            number: 0,
            log: VecDeque::new(),
            acked: Ranges::default(),
            acked_floor: 0,
            settled: 0,
            newest_acked: None,
            reorder: REORDER_FIRST,
            in_flight: 0,
            beyond: 0,
            waiting: 0,
            path: 0,
            delivered: 0,
            delivered_at: 0,
            first_sent_at: 0,
            first_yielded: 0,
            yielded: 0,
            through: None,
            gone: 0,
            held_back_until: None,
            srtt_us: None,
            rttvar_us: 0.0,
            latest_rtt_us: 0.0,
            lost_at: None,
            last_sent_at: 0,
            trains: Trains::default(),
            home: Home::default(),
            probes: 0,
            unanswered: 0,
            seen: Ranges::default(),
            seen_floor: 0,
            newest: None,
            newest_at: 0,
            unacked: 0,
            unacked_bytes: 0,
            news: false,
            ack_at: None,
            ack_now: false,
            acked_at: None,
            born_at: None,
            answered: false,
            sends: BTreeMap::new(),
            queues: Default::default(),
            deadlines: BTreeSet::new(),
            opened: 0,
            peer_streams: FIRST_STREAMS,
            peer_credit: FIRST_CREDIT,
            peer_stream_credit: FIRST_CREDIT,
            offered: 0,
            buffered: Each::default(),
            open_refused: false,
            hello_due: true,
            recvs: BTreeMap::new(),
            accepted: 0,
            max_streams: config.streams,
            max_data: in_all(config.first_window),
            arrived: 0,
            consumed: 0,
            came: 0,
            held: 0,
            window: config.first_window,
            window_need: 0,
            epoch_at: 0,
            epoch_from: 0,
            now: 0,
            credit_due: false,
            relief: 0,
            streams_due: false,
            stream_credit_due: Vec::new(),
            stops_due: Vec::new(),
            resets_due: Vec::new(),
            sent_at: [None; PRIORITIES],
            came_at: None,
            others: Traffic::default(),
            peer_version: 0,
            peer: Traffic::default(),
            told: Traffic::default(),
            told_at: 0,
            sent: Meter::default(),
            got: Meter::default(),
            sent_since: Each::default(),
            came_until: 0,
            given: Meter::default(),
            given_since: Each::default(),
            through_until: 0,
            fits_until: None,
            config,
        }
    }

    /// Whether the peer has sent anything. An opener that has waited and
    /// still reads `false` faces a peer without bulk streams.
    pub fn answered(&self) -> bool {
        self.answered
    }

    /// Why the session has ended, if it has.
    pub fn failure(&self) -> Option<Failure> {
        self.failure
    }

    /// The next thing that happened.
    pub fn next_event(&mut self) -> Option<Event> {
        self.events.pop_front()
    }

    /// What the session has done and what it makes of the path.
    pub fn stats(&self) -> SessionStats {
        SessionStats {
            rate: self.control.carries(self.is_held_back()) as u64,
            rtt_us: self.srtt_us.unwrap_or(0.0) as u64,
            min_rtt_us: self.control.min_rtt_us().unwrap_or(0),
            in_flight: self.in_flight,
            queue_us: self.control.queue_now_us() + self.home.wait_us,
            window: self.control.window(),
            ..self.stats
        }
    }

    /// The link moved to another path, or its packets have another size now.
    /// What is under way is still acknowledged if it arrives, and says
    /// nothing about the new path.
    pub fn path_changed(&mut self, packet: usize, now_us: u64) {
        self.leave_path();
        self.control.restart(packet as u64, now_us);
        self.srtt_us = None;
        self.reorder = REORDER_FIRST;
        self.unanswered = 0;
        self.probes = self.probes.max(u32::from(self.waiting > 0));
    }

    // Who else is about.

    /// What this session has under way at `now_us`:
    /// [`Company::meet`](super::Company::meet) wants to know.
    pub fn traffic(&mut self, now_us: u64) -> Traffic {
        let sent = core::mem::take(&mut self.sent_since);
        let got = self.peer.sends.share(self.came - self.came_until);
        self.came_until = self.came;
        self.sent.count(sent, now_us);
        self.got.count(got, now_us);
        let given = core::mem::take(&mut self.given_since);
        self.given.count(given, now_us);
        let mut own = self.under_way_here(now_us);
        own.sends.moved = sent;
        own.gets.moved = got;
        own.calls = Calls {
            through: self.delivered - core::mem::replace(&mut self.through_until, self.delivered),
            insists: self.control.insists(),
            in_vain_at: self.control.in_vain_at(),
            queued: self.control.is_queued(),
            ..Calls::default()
        };
        own.calls.own = own.sends.call_of(own.calls.through);
        own.calls.needs = given[..=PICTURES].iter().sum();
        own
    }

    fn under_way_here(&self, now: u64) -> Traffic {
        // The peer says what it sends, and that it still does shows in what
        // comes.
        let still = is_under_way(self.came_at, now);
        let mut own = Traffic {
            sends: self.flows(now),
            gets: if still {
                self.peer.sends
            } else {
                Flows::default()
            },
            ..Traffic::default()
        };
        own.sends.rates = self.sent.rates(now);
        own.gets.rates = self.got.rates(now);
        own
    }

    /// What the node's other sessions have under way. The host says so before
    /// it polls.
    pub fn set_company(&mut self, others: Traffic) {
        self.others = others;
    }

    fn flows(&self, now: u64) -> Flows {
        let mut flows = Flows::default();
        for (priority, queue) in self.queues.iter().enumerate() {
            let since = queue.since();
            if since.is_some() || is_under_way(self.sent_at[priority], now) {
                let rtt = self.srtt_us.unwrap_or(self.config.first_rtt_us as f64);
                let most = SHORT_AFTER_US.max(rtt as u64);
                let short = since.is_some_and(|since| now >= since + most);
                flows.add(priority, short);
            }
        }
        flows
    }

    /// What this session shares its path with, as far as it knows: on another
    /// link that begins at this node, or on one that ends where this one does.
    fn rivals(&self) -> Flows {
        self.others.sends.with(self.peer.gets)
    }

    /// How many priorities are between `flows`' first and `priority`, if that
    /// is the less important one. Sound alone wants no more than a short queue:
    /// the last one, too, leaves it no more room than the one before.
    fn steps_below(priority: usize, flows: Flows) -> usize {
        let steps = priority.saturating_sub(flows.first().unwrap_or(priority));
        let large = flows.first_large().is_some_and(|p| p < priority);
        steps.min(if large { 3 } else { 2 })
    }

    /// The least important priority that gets anything of `rate`, if so much is
    /// `given` of each and `last` is the least important there is. What is more
    /// important goes first, and where that takes all, the rest fills nothing.
    fn last_that_gets(given: Each, rate: f64, last: usize) -> usize {
        let mut all = 0;
        let takes_all = |more: &u64| {
            all += more;
            all as f64 >= rate
        };
        given[..last].iter().position(takes_all).unwrap_or(last)
    }

    /// Let the rate control know who else is about.
    fn make_room(&mut self, now: u64) {
        let rate = self.control.rate().unwrap_or(f64::INFINITY);
        let room = self.room_for_others(rate, now);
        self.control.make_room(room, self.under_way(), now);
    }

    /// Who that is, for this session at `rate`. The least important stream that it
    /// sends decides how much room it leaves, for that one would fill the path.
    fn room_for_others(&mut self, rate: f64, now: u64) -> Room {
        let (own, rivals) = (self.flows(now), self.rivals());
        let last = own.last().unwrap_or(0);
        let given = self.given.rates(now);
        let gets = Self::last_that_gets(given, rate, last);
        let short = own.first_short();
        // What lacks something goes before what has it.
        let urgent = rivals.first_short().filter(|p| *p < gets);
        let keeps = urgent
            .or(rivals.first())
            .map_or(0, |p| given[..=p].iter().sum());
        Room {
            here: Self::steps_below(gets, own),
            elsewhere: Self::steps_below(gets, rivals),
            large: rivals.first_large().is_some_and(|p| p < last),
            urgent: urgent.is_some(),
            needs: self.needs(own, now),
            calls: self.others.calls,
            at_peer: Beside::of(self.peer.gets),
            keeps,
            takes: short
                .filter(|_| short < rivals.last())
                .map(|p| rivals.below(p)),
            others: rivals.known(),
        }
    }

    /// What its sound and pictures need if they are a call. A host may also send a
    /// file as such. That has more than the path takes all the time, and does not
    /// give up what is late.
    fn needs(&mut self, own: Flows, now: u64) -> Option<Needs> {
        let waits = self.buffered[..=PICTURES].iter().sum();
        let mut queues = self.queues[..=PICTURES].iter();
        // All of it is under way: nothing waits for its turn, or behind a gap.
        let is_out = waits > 0 && waits <= self.in_flight + self.home.bytes;
        if is_out && queues.all(|queue| queue.since().is_none()) {
            self.fits_until = Some(now + BEHIND_US);
        }
        let fits = self.fits_until.is_some_and(|until| now < until);
        let call = own.of_call();
        let last = call.last()?;
        (fits || !self.deadlines.is_empty()).then(|| Needs {
            rate: self.given.rates(now)[..=PICTURES].iter().sum(),
            waits,
            late: call.first_short().is_some(),
            beside: own.last() > Some(last),
        })
    }

    /// How many bytes will be gone when nothing of what is in flight now is
    /// any more.
    fn under_way(&self) -> u64 {
        self.gone + self.in_flight
    }

    /// What is in flight says nothing about the path any more.
    fn leave_path(&mut self) {
        self.path = self.path.wrapping_add(1);
        self.gone += core::mem::take(&mut self.in_flight) + self.home.bytes;
        self.beyond = 0;
        self.trains.forget();
        // Nor will what was written for it.
        let there = self.log.iter_mut().rev();
        let there = there.filter(|sent| sent.fate == Fate::AtHome);
        for sent in there.take(self.home.packets) {
            sent.fate = Fate::InFlight;
        }
        self.home.empty();
    }

    /// What the peer has to be told of this end's traffic, if it is news.
    fn news(&self, now: u64) -> Option<Traffic> {
        if self.peer_version < wire::VERSION_TRAFFIC {
            return None;
        }
        let here = self.under_way_here(now);
        // What this end sends shows by itself when it ends; what it gets is
        // the peer's business only while the peer sends.
        let mut news = self.told;
        if !here.sends.is_empty() {
            // How much that is of each, a peer that gets nothing else has no
            // use for, and one that gets a single kind sees by itself.
            let asked = here.sends.is_mixed() && !self.peer.gets.is_empty();
            news.sends = if asked {
                here.sends
            } else {
                here.sends.unmeasured()
            };
        }
        if !here.gets.is_empty() {
            news.gets = self.others.gets;
        }
        let measured = now >= self.told_at + TELL_AGAIN_US;
        let is_news = news.sends.is_news(self.told.sends, measured)
            || news.gets.is_news(self.told.gets, measured);
        is_news.then_some(news)
    }

    // Streams, sending.

    /// Whether [`Self::open`] would be granted.
    pub fn may_open(&self) -> bool {
        self.failure.is_none() && self.opened < self.peer_streams
    }

    /// Open a stream. `None` when the peer takes no more at the moment;
    /// [`Event::MayOpen`] says when to ask again. Streams of a lower
    /// `priority` (0 to 3) go first, those of the same take turns.
    pub fn open(&mut self, priority: u8, now_us: u64) -> Option<u64> {
        if self.failure.is_some() {
            return None;
        }
        if self.opened >= self.peer_streams {
            self.open_refused = true;
            return None;
        }
        let id = self.opened << 1 | u64::from(self.role);
        self.opened += 1;
        let stream = SendStream {
            priority: usize::from(priority).min(PRIORITIES - 1),
            opened_at: now_us,
            credit: self.peer_stream_credit,
            ..Default::default()
        };
        self.sends.insert(id, stream);
        Some(id)
    }

    /// Give stream `id` another priority. What is on its way stays so.
    pub fn set_priority(&mut self, id: u64, priority: u8) {
        let priority = usize::from(priority).min(PRIORITIES - 1);
        if let Some(stream) = self.sends.get(&id) {
            self.buffered[stream.priority] -= stream.buffered();
            self.buffered[priority] += stream.buffered();
        }
        self.move_in_line(id, |stream| stream.priority = priority);
    }

    /// Let stream `id` share its turns with the others of `group` that have
    /// its priority; of those the one opened first goes first. For streams
    /// that are worth nothing half done, such as the pictures of a camera:
    /// taking turns, all of them would be late.
    pub fn set_group(&mut self, id: u64, group: Option<u64>) {
        self.move_in_line(id, |stream| stream.group = group);
    }

    fn move_in_line(&mut self, id: u64, change: impl FnOnce(&mut SendStream)) {
        let Some(stream) = self.sends.get_mut(&id) else {
            return;
        };
        let (priority, group) = (stream.priority, stream.group);
        change(stream);
        if core::mem::take(&mut stream.queued) {
            self.queues[priority].remove(id, group);
            self.schedule(id);
        }
    }

    /// Give stream `id` up at `at_us` if the peer does not have all of it by
    /// then. Both ends hear of it, by [`Event::Late`] and the code [`LATE`].
    /// If all of it is on its way at that moment it may still arrive, but
    /// nothing is sent again.
    pub fn set_deadline(&mut self, id: u64, at_us: Option<u64>) {
        let Some(stream) = self.sends.get_mut(&id).filter(|s| s.reset.is_none()) else {
            return;
        };
        if let Some(before) = core::mem::replace(&mut stream.deadline, at_us) {
            self.deadlines.remove(&(before, id));
        }
        stream.late = false;
        self.deadlines.extend(at_us.map(|at| (at, id)));
    }

    /// The deadline of stream `id` is over.
    fn on_deadline(&mut self, id: u64) {
        if let Some(stream) = self.sends.get_mut(&id) {
            stream.deadline = None;
            stream.late = true;
            if !stream.is_out() {
                self.queues[stream.priority].note_late();
                self.give_up(id);
            }
        }
    }

    fn give_up(&mut self, id: u64) {
        self.events.push_back(Event::Late(id));
        self.reset(id, LATE);
    }

    /// Whether stream `id`, of which nothing was sent so far, cannot get out by
    /// its deadline. What is sent of such a one is of no use, and makes the next
    /// one late as well.
    fn is_in_vain(&self, id: u64, now: u64) -> bool {
        let Some(stream) = self.sends.get(&id).filter(|s| s.next == 0) else {
            return false;
        };
        let (Some(deadline), Some(rate)) = (stream.deadline, self.control.at_most()) else {
            return false;
        };
        let first = self.sent.rates(now);
        let first = first.iter().take(stream.priority).sum::<u64>();
        let left_us = deadline.saturating_sub(now) as f64;
        stream.written as f64 > (rate - first as f64) * left_us / 1e6
    }

    /// Bytes stream `id` takes from its writer now. `None` when it is gone
    /// or finished. At 0, [`Event::Writable`] says when to ask again.
    pub fn room(&mut self, id: u64) -> Option<u64> {
        let most = self.send_buffer(id);
        let stream = self.sends.get_mut(&id)?;
        if stream.finished || stream.reset.is_some() {
            return None;
        }
        let room = most.saturating_sub(stream.buffered());
        stream.waiting = room == 0;
        Some(room)
    }

    /// The most stream `id` may have of what was written and not yet
    /// acknowledged. All together have twice what one alone may, and no stream
    /// takes more than half of what the others leave, so there is always some
    /// for the next. What goes after it does not count, or it could not go
    /// first: what is less important, and for the oldest of a group all else in
    /// that.
    fn send_buffer(&self, id: u64) -> u64 {
        let path = self.control.window().saturating_mul(SEND_BUFFER_PATHS);
        let one = path.max(SEND_BUFFER_MIN).min(self.config.send_buffer);
        let Some(stream) = self.sends.get(&id) else {
            return 0;
        };
        let before = self.buffered[..=stream.priority].iter().sum::<u64>();
        let mut others = before - stream.buffered();
        if stream.group.is_some() {
            let place = |s: &SendStream| (s.priority, s.group);
            let group = self.sends.iter();
            let mut group = group.filter(|(_, s)| place(s) == place(stream));
            let first = group.find(|(_, s)| !s.fin_sent && s.reset.is_none());
            if first.is_some_and(|(first, _)| *first == id) {
                others -= group.map(|(_, s)| s.buffered()).sum::<u64>();
            }
        }
        let left = (2 * one).saturating_sub(others);
        (left / 2).max(SEND_BUFFER_LEAST).min(one)
    }

    /// Append `data` to stream `id`. The host asks [`Self::room`] first;
    /// a piece larger than the room is taken whole. `false` when the stream
    /// is gone or finished.
    pub fn write(&mut self, id: u64, data: Vec<u8>) -> bool {
        let Some(stream) = self.sends.get_mut(&id) else {
            return false;
        };
        if stream.finished || stream.reset.is_some() {
            return false;
        }
        if !data.is_empty() {
            let at = stream.written;
            stream.written += data.len() as u64;
            self.buffered[stream.priority] += data.len() as u64;
            self.given_since[stream.priority] += data.len() as u64;
            stream.data.push_back((at, data));
            self.schedule(id);
        }
        true
    }

    /// Nothing more will be written to stream `id`. [`Event::Delivered`]
    /// says when the peer has it all.
    pub fn finish(&mut self, id: u64) {
        if let Some(stream) = self.sends.get_mut(&id) {
            stream.finished = true;
            self.schedule(id);
        }
    }

    /// Give stream `id` up; the peer's reader is told `code`.
    pub fn reset(&mut self, id: u64, code: u64) {
        let Some(stream) = self.sends.get_mut(&id) else {
            return;
        };
        if stream.reset.is_none() {
            stream.reset = Some(code.min(wire::VARINT_MAX));
            self.buffered[stream.priority] -= stream.buffered();
            stream.base = stream.written;
            stream.data.clear();
            stream.lost.clear();
            if let Some(at) = stream.deadline.take() {
                self.deadlines.remove(&(at, id));
            }
            if core::mem::take(&mut stream.queued) {
                self.queues[stream.priority].remove(id, stream.group);
            }
            self.resets_due.push(id);
        }
    }

    /// An outgoing stream is through.
    fn send_done(&mut self, id: u64) {
        let Some(stream) = self.sends.remove(&id) else {
            return;
        };
        if stream.queued {
            self.queues[stream.priority].remove(id, stream.group);
        }
        if let Some(at) = stream.deadline {
            self.deadlines.remove(&(at, id));
        }
    }

    // Streams, receiving.

    /// Take the next bytes of stream `id`.
    pub fn read(&mut self, id: u64) -> Read {
        let read = self.read_keep(id);
        if let Read::Chunk(chunk) = &read {
            self.release(chunk.len() as u64);
        }
        read
    }

    /// [`Self::read`] for a host that holds on to the bytes: the peer may
    /// send others in their place only after [`Self::release`].
    pub fn read_keep(&mut self, id: u64) -> Read {
        let stream = self.recvs.get_mut(&id);
        let Some(stream) = stream.filter(|s| s.stop.is_none()) else {
            return Read::Gone;
        };
        if let Some(code) = stream.reset {
            self.recv_done(id);
            return Read::Reset(code);
        }
        if let Some(chunk) = stream.ready.pop_front() {
            self.held = self.held - chunk.cost() + chunk.len();
            stream.read += chunk.len() as u64;
            let (read, size, credit) = (stream.read, stream.size, stream.credit);
            // Credit goes out in steps, and none for a stream whose end is
            // known.
            if size.is_none() && read + self.window - credit >= self.window / 4 {
                stream.credit = read + self.window;
                if !self.stream_credit_due.contains(&id) {
                    self.stream_credit_due.push(id);
                }
            }
            self.stats.received_bytes += chunk.len() as u64;
            return Read::Chunk(chunk);
        }
        if stream.size == Some(stream.read) {
            self.recv_done(id);
            return Read::End;
        }
        stream.waiting = true;
        Read::Pending
    }

    /// The host let go of `bytes` that [`Self::read_keep`] gave it.
    pub fn release(&mut self, bytes: u64) {
        self.held = self.held.saturating_sub(bytes as usize);
        self.consume(bytes);
    }

    /// Want no more of stream `id`; the peer is told `code`.
    pub fn stop(&mut self, id: u64, code: u64) {
        let Some(stream) = self.recvs.get_mut(&id) else {
            return;
        };
        if stream.stop.is_some() {
            return;
        }
        stream.stop = Some(code.min(wire::VARINT_MAX));
        let unread = stream.highest - stream.read;
        stream.read = stream.highest;
        for chunk in stream.ready.drain(..) {
            self.held -= chunk.cost();
        }
        for (_, chunk) in core::mem::take(&mut stream.early) {
            self.held -= chunk.cost();
        }
        let over = stream.reset.is_some() || stream.size == Some(stream.received);
        self.consume(unread);
        if over {
            self.recv_done(id);
        } else {
            self.stops_due.push(id);
        }
    }

    fn consume(&mut self, bytes: u64) {
        self.consumed += bytes;
        // What a reader that waited was given beyond the window is not
        // given again: the credit stands still until that much was read.
        self.relief -= self.relief.min(bytes);
        let window = in_all(self.window);
        let max = self.consumed + window + self.relief;
        if max.saturating_sub(self.max_data) >= window / 4 {
            self.max_data = max;
            self.credit_due = true;
        }
    }

    /// Whether one of these streams' readers waits in vain: nothing of it is
    /// here, and the peer cannot send any, because what the session takes
    /// in all is used up by other streams that nobody has read yet. A reader
    /// that takes its streams one after another gets there. Says how many
    /// bytes more would let the peer go on; a host that has them calls
    /// [`Self::relieve`].
    pub fn starved(&self, readers: impl IntoIterator<Item = u64>) -> Option<u64> {
        let room = self.max_data.saturating_sub(self.arrived);
        if self.held == 0 || room >= self.control.packet() {
            return None;
        }
        // Not for a peer that has used its credit up by leaving most of it out.
        let unread = self.arrived - self.consumed;
        if (self.held as u64) < unread / 2 {
            return None;
        }
        let waits = |id: u64| {
            let stream = self.recvs.get(&id);
            stream.is_some_and(|s| s.size.is_none() && s.stop.is_none() && !s.is_readable())
        };
        readers.into_iter().any(waits).then_some(self.window)
    }

    /// Take `bytes` more than the window allows, until as much was read.
    pub fn relieve(&mut self, bytes: u64) {
        self.relief += bytes;
        self.max_data += bytes;
        self.credit_due = true;
    }

    /// What [`Self::relieve`] gave that was not read since.
    pub fn relief(&self) -> u64 {
        self.relief
    }

    /// `charged` bytes more count against the peer's credit, and `came` of its
    /// streams were in this packet. What comes in a round trip the windows have
    /// to hold several times, or they and not the path limit the peer.
    fn arrive(&mut self, charged: u64, came: u64) {
        self.arrived += charged;
        self.came += came;
        if came > 0 {
            self.came_at = Some(self.now);
        }
        let rtt = self.srtt_us.unwrap_or(self.config.first_rtt_us as f64) as u64;
        let took = self.now - self.epoch_at;
        if took >= rtt {
            let came = self.came - self.epoch_from;
            let came = (came as f64 * rtt as f64 / took.max(1) as f64) as u64;
            self.window_need = self.window_need.max(came.saturating_mul(WINDOW_PATHS));
            self.epoch_at = self.now;
            self.epoch_from = self.came;
        }
    }

    fn next_window(&self) -> u64 {
        let mut window = self.window;
        while window < self.window_need && window < self.config.window {
            window *= 2;
        }
        window.min(self.config.window)
    }

    /// How many bytes more the session would promise its peer to hold, when
    /// its windows hold the peer back. A host that agrees calls
    /// [`Self::widen`].
    pub fn window_wanted(&self) -> Option<u64> {
        let next = self.next_window();
        (next > self.window).then(|| in_all(next) - in_all(self.window))
    }

    /// Promise the peer what [`Self::window_wanted`] says.
    pub fn widen(&mut self) {
        self.window = self.next_window();
        self.consume(0);
        for (id, stream) in &mut self.recvs {
            let credit = stream.read + self.window;
            if stream.size.is_none() && stream.stop.is_none() && credit > stream.credit {
                stream.credit = credit;
                if !self.stream_credit_due.contains(id) {
                    self.stream_credit_due.push(*id);
                }
            }
        }
    }

    #[cfg(test)]
    pub(super) fn describe(&self) -> alloc::string::String {
        let stream = self.sends.values().next();
        alloc::format!(
            "{} | credit left {}K stream {}K buffered {}K room for {}K lost {} log {} waiting {}",
            self.control.describe(),
            self.session_credit() / 1024,
            stream.map_or(0, |s| (s.credit - s.next) / 1024),
            stream.map_or(0, |s| s.buffered() / 1024),
            self.sends
                .keys()
                .next()
                .map_or(0, |id| self.send_buffer(*id))
                / 1024,
            stream.map_or(0, |s| s.lost.len()),
            self.log.len(),
            self.waiting,
        )
    }

    /// All that it ever sent and asked an answer for, wherever that is now.
    #[cfg(test)]
    pub(super) fn accounted(&self) -> u64 {
        self.under_way() + self.home.bytes
    }

    /// The priority of what would go if it were not for the pace.
    #[cfg(test)]
    pub(super) fn held_by_pace(&self, now: u64) -> Option<usize> {
        let first = self.next_to_go(now);
        first.filter(|_| self.control.release_us() > now)
    }

    #[cfg(test)]
    pub(super) fn has_unanswered(&self) -> bool {
        self.waiting > 0
    }

    /// What is remembered of packets sent, for the tests.
    #[cfg(test)]
    pub(super) fn remembered(&self) -> usize {
        self.log.len() + self.acked.len()
    }

    /// Memory taken by what was received and not read.
    pub fn held(&self) -> usize {
        self.held
    }

    /// Bytes the session has promised its peer to hold.
    pub fn promised(&self) -> u64 {
        in_all(self.window)
    }

    /// The reader is through with a stream; the peer may open another.
    fn recv_done(&mut self, id: u64) {
        let Some(stream) = self.recvs.remove(&id) else {
            return;
        };
        for chunk in stream.ready.iter().chain(stream.early.values()) {
            self.held -= chunk.cost();
        }
        self.consume(stream.highest - stream.read);
        self.max_streams += 1;
        self.streams_due = true;
    }

    // Packets, receiving.

    /// Take in one packet, as the link opened it.
    pub fn handle(&mut self, packet: Vec<u8>, now_us: u64) -> Taken {
        let all = 0..packet.len();
        self.handle_in(packet, all, now_us)
    }

    /// Take in the packet that lies at `at` in `buf`, as when the link opened
    /// it where it arrived. What it carries stays in `buf` until it is read.
    pub fn handle_in(&mut self, buf: Vec<u8>, at: Range<usize>, now_us: u64) -> Taken {
        self.now = self.now.max(now_us);
        let Some(packet) = buf.get(at.clone()) else {
            return Taken::Malformed;
        };
        let Some((role, number, reader)) = Reader::new(packet) else {
            return Taken::Malformed;
        };
        if role == self.role {
            return Taken::Own;
        }
        if role > 1 || !reader.is_whole() {
            return Taken::Malformed;
        }
        if number < self.seen_floor || self.seen.contains(number) {
            return Taken::Repeat;
        }
        if self.failure.is_some() {
            // Say it again to a peer that goes on, but not to one that has
            // ended too: two such would tell each other for ever.
            let mut reader = reader;
            let closed = matches!(reader.frame(), Some(Frame::Close { .. }));
            self.close_due |= !closed;
            return Taken::Ended;
        }
        self.answered = true;
        self.born_at.get_or_insert(now_us);
        self.stats.received_packets += 1;
        let next = self.seen.iter().next_back().map_or(0, |(_, end)| end);
        self.seen.insert(number, number + 1);
        while self.seen.len() > SEEN_RANGES_MAX {
            if let Some((_, end)) = self.seen.pop_first() {
                self.seen_floor = end;
            }
        }

        let len = packet.len() as u64;
        let mut reader = reader;
        let mut asks = false;
        let mut ends = false;
        let mut hello = None;
        let mut traffic = None;
        let mut arrived = None;
        // The stream frame that fills most of the packet keeps its buffer.
        let mut keep: Option<(u64, u64, bool, Range<usize>)> = None;
        while let Some(frame) = reader.frame() {
            asks |= !matches!(
                frame,
                Frame::Ack { .. } | Frame::Arrived { .. } | Frame::Close { .. }
            );
            let result = match frame {
                Frame::Stream {
                    id,
                    offset,
                    fin,
                    data,
                } => {
                    ends |= fin;
                    if data.len() * 8 >= buf.capacity() * 7 {
                        let end = at.end - reader.left();
                        keep = Some((id, offset, fin, end - data.len()..end));
                        Ok(())
                    } else {
                        let chunk = Chunk {
                            buf: data.to_vec(),
                            at: 0,
                            end: data.len(),
                        };
                        self.on_stream(id, offset, fin, chunk)
                    }
                }
                Frame::Ack {
                    largest,
                    delay_us,
                    ranges,
                } => self.on_ack(largest, delay_us, arrived, ranges, now_us),
                Frame::Arrived { at_us } => {
                    arrived = Some(at_us);
                    Ok(())
                }
                Frame::Hello {
                    version,
                    max_data,
                    max_stream_data,
                    max_streams,
                } => {
                    self.peer_version = self.peer_version.max(version);
                    // Once for the packet: it touches every stream.
                    let (data, stream, streams) = hello.unwrap_or_default();
                    hello = Some((
                        max_data.max(data),
                        max_stream_data.max(stream),
                        max_streams.max(streams),
                    ));
                    Ok(())
                }
                Frame::MaxData { max } => {
                    self.on_max_data(max);
                    Ok(())
                }
                Frame::MaxStreamData { id, max } => self.on_max_stream_data(id, max),
                Frame::MaxStreams { max } => {
                    self.on_max_streams(max);
                    Ok(())
                }
                Frame::Reset { id, code, size } => self.on_reset(id, code, size),
                Frame::Stop { id, code } => self.on_stop(id, code),
                Frame::Ping => Ok(()),
                Frame::Traffic { sends, gets } => {
                    traffic = Some((sends, gets));
                    Ok(())
                }
                Frame::Close { code } => {
                    self.end(Failure::Closed(code));
                    return Taken::Fresh;
                }
            };
            if let Err(why) = result {
                self.end(Failure::Broken(why));
                self.close_due = true;
                return Taken::Fresh;
            }
        }
        if let Some((id, offset, fin, at)) = keep {
            let chunk = Chunk {
                buf,
                at: at.start,
                end: at.end,
            };
            if let Err(why) = self.on_stream(id, offset, fin, chunk) {
                self.end(Failure::Broken(why));
                self.close_due = true;
                return Taken::Fresh;
            }
        }
        if let Some((max_data, max_stream_data, max_streams)) = hello {
            self.on_hello(max_data, max_stream_data, max_streams);
        }
        // A packet that was overtaken says what is no longer so.
        if let Some((sends, gets)) = traffic.filter(|_| number >= next) {
            self.peer = Traffic {
                sends: Flows::heard(sends),
                gets: Flows::heard(gets),
                ..Traffic::default()
            };
        }
        if asks {
            self.unacked += 1;
            self.unacked_bytes += len;
            // What is missing or late is worth knowing, and so is an end: the
            // sender has nothing more that would bring a second packet. That
            // packets which only answer come early is no news.
            let expected = self.newest.map_or(0, |newest| newest + 1);
            let missing = self.seen.missing(expected, number.max(expected)).next();
            self.news |= ends || number < expected || missing.is_some();
            self.ack_now |= self.news && self.unacked_bytes >= ANSWER_BYTES;
            self.ack_now |= self.unacked >= ANSWER_PACKETS_MAX;
            if number >= expected {
                self.newest = Some(number);
                self.newest_at = now_us;
            }
            let rtt = self.srtt_us.unwrap_or(self.config.first_rtt_us as f64);
            let pause = match self.news {
                true => Some(news_pause_us(rtt)),
                false => (self.unacked >= ACK_EVERY).then(|| answer_pause_us(rtt)),
            };
            let at = match pause {
                Some(pause) => self.acked_at.map_or(0, |at| at + pause),
                None => now_us + ACK_DELAY_US,
            };
            self.ack_at = Some(self.ack_at.map_or(at, |before| before.min(at)));
        }
        Taken::Fresh
    }

    fn end(&mut self, failure: Failure) {
        self.failure = Some(failure);
        self.sends.clear();
        self.recvs.clear();
        self.queues = Default::default();
        self.deadlines.clear();
        self.log.clear();
        self.in_flight = 0;
        self.beyond = 0;
        self.waiting = 0;
        self.home.empty();
        self.buffered = Each::default();
        self.held = 0;
        self.events.clear();
    }

    fn on_stream(
        &mut self,
        id: u64,
        offset: u64,
        fin: bool,
        mut chunk: Chunk,
    ) -> Result<(), &'static str> {
        if id & 1 == u64::from(self.role) {
            return Err("sent on a stream of the other end");
        }
        let end = offset + chunk.len() as u64;
        let Some(stream) = self.recv_stream(id)? else {
            return Ok(()); // a late copy for a stream that is through
        };
        if end > stream.credit {
            return Err("sent more than a stream's credit");
        }
        if stream
            .size
            .is_some_and(|size| end > size || fin && end != size)
            || fin && end < stream.highest
        {
            return Err("changed the size of a stream");
        }
        if stream.reset.is_some() {
            // It was counted with the word that it is over, and the reader has
            // yet to hear of that.
            return Ok(());
        }
        let more = end.saturating_sub(stream.highest);
        stream.highest = stream.highest.max(end);
        if fin {
            stream.size = Some(end);
        }
        let came = chunk.len() as u64;
        let stopped = stream.stop.is_some();
        let (mut added, mut freed) = (0, 0);
        if stopped {
            // Nobody will read it: count it and let it go.
            stream.read = stream.highest;
            stream.received = stream
                .received
                .max(if offset <= stream.received { end } else { 0 });
        } else if end > stream.received && !chunk.is_empty() {
            if offset <= stream.received {
                chunk.at += (stream.received - offset) as usize;
                stream.received = end;
                added += stream.make_ready(chunk);
                while let Some(next) = stream.early.first_entry() {
                    if *next.key() > stream.received {
                        break;
                    }
                    let (at, mut piece) = next.remove_entry();
                    freed += piece.cost();
                    let piece_end = at + piece.len() as u64;
                    if piece_end <= stream.received {
                        continue;
                    }
                    piece.at += (stream.received - at) as usize;
                    stream.received = piece_end;
                    added += stream.make_ready(piece);
                }
            } else {
                added = chunk.cost();
                match stream.early.entry(offset) {
                    alloc::collections::btree_map::Entry::Occupied(mut have) => {
                        if have.get().len() < chunk.len() {
                            chunk = have.insert(chunk);
                        }
                        freed += chunk.cost();
                    }
                    alloc::collections::btree_map::Entry::Vacant(free) => {
                        free.insert(chunk);
                    }
                }
            }
        }
        let over = stopped && stream.size.is_some();
        if !stopped && stream.waiting && stream.is_readable() {
            stream.waiting = false;
            self.events.push_back(Event::Readable(id));
        }
        self.held = self.held + added - freed;
        self.arrive(more, came);
        if self.arrived > self.max_data {
            return Err("sent more than the session's credit");
        }
        // The pieces of packets of 500 bytes, all behind one that is missing,
        // take less than this. Only pieces that repeat each other, or none
        // worth its keep, get this far.
        let most = in_all(self.window) + self.relief;
        if self.held as u64 > most + most / 2 + FIRST_CREDIT {
            return Err("cut its streams into pieces that cannot be held");
        }
        if stopped {
            self.consume(more);
        }
        if over {
            self.recv_done(id);
        }
        Ok(())
    }

    /// Stream `id` of the peer's, opened now if it and those before it are
    /// new. `None` when it is through.
    fn recv_stream(&mut self, id: u64) -> Result<Option<&mut RecvStream>, &'static str> {
        let index = id >> 1;
        if index >= self.max_streams {
            return Err("opened more streams than it may");
        }
        while self.accepted <= index {
            let id = self.accepted << 1 | u64::from(self.role ^ 1);
            self.accepted += 1;
            let stream = RecvStream {
                // What HELLO said, whatever the window is by now: the first
                // bytes read bring the rest.
                credit: self.config.first_window,
                waiting: true,
                ..Default::default()
            };
            self.recvs.insert(id, stream);
            self.events.push_back(Event::Incoming(id));
        }
        Ok(self.recvs.get_mut(&id))
    }

    fn on_reset(&mut self, id: u64, code: u64, size: u64) -> Result<(), &'static str> {
        if id & 1 == u64::from(self.role) {
            return Err("reset a stream of the other end");
        }
        let Some(stream) = self.recv_stream(id)? else {
            return Ok(());
        };
        if size > stream.credit || size < stream.highest || stream.size.is_some_and(|s| s != size) {
            return Err("reset a stream at an impossible size");
        }
        if stream.reset.is_some() {
            return Ok(());
        }
        let more = size - stream.highest;
        stream.highest = size;
        if stream.size == Some(stream.received) && stream.stop.is_none() {
            // It is all here: what the peer gave up was the wait for our
            // acknowledgement. The reader gets the whole of it.
            return Ok(());
        }
        stream.size = Some(size);
        stream.reset = Some(code);
        let stopped = stream.stop.is_some();
        if core::mem::take(&mut stream.waiting) && !stopped {
            self.events.push_back(Event::Readable(id));
        }
        self.arrive(more, 0);
        if self.arrived > self.max_data {
            return Err("sent more than the session's credit");
        }
        if stopped {
            self.recv_done(id);
        }
        Ok(())
    }

    fn on_stop(&mut self, id: u64, code: u64) -> Result<(), &'static str> {
        if id & 1 != u64::from(self.role) || id >> 1 >= self.opened {
            return Err("stopped a stream that was never opened");
        }
        if let Some(stream) = self.sends.get_mut(&id) {
            if stream.reset.is_none() {
                self.events.push_back(Event::Stopped { id, code });
                self.reset(id, code);
            }
        }
        Ok(())
    }

    fn on_hello(&mut self, max_data: u64, max_stream_data: u64, max_streams: u64) {
        if max_stream_data > self.peer_stream_credit {
            self.peer_stream_credit = max_stream_data;
            for stream in self.sends.values_mut() {
                stream.credit = stream.credit.max(max_stream_data);
            }
        }
        self.on_max_streams(max_streams);
        self.on_max_data(max_data.max(self.peer_credit));
        self.schedule_all();
    }

    fn on_max_data(&mut self, max: u64) {
        if max > self.peer_credit {
            let was_out = self.offered >= self.peer_credit;
            self.peer_credit = max;
            if was_out {
                self.schedule_all();
            }
        }
    }

    fn on_max_stream_data(&mut self, id: u64, max: u64) -> Result<(), &'static str> {
        if id & 1 != u64::from(self.role) || id >> 1 >= self.opened {
            return Err("credited a stream that was never opened");
        }
        if let Some(stream) = self.sends.get_mut(&id) {
            stream.credit = stream.credit.max(max);
            self.schedule(id);
        }
        Ok(())
    }

    fn on_max_streams(&mut self, max: u64) {
        self.peer_streams = self.peer_streams.max(max);
        if self.open_refused && self.opened < self.peer_streams {
            self.open_refused = false;
            self.events.push_back(Event::MayOpen);
        }
    }

    fn on_ack(
        &mut self,
        largest: u64,
        delay_us: u64,
        arrived: Option<u64>,
        ranges: wire::AckRanges<'_>,
        now: u64,
    ) -> Result<(), &'static str> {
        if largest >= self.number {
            return Err("acknowledged a packet that was never sent");
        }
        let oldest = self.oldest().max(self.acked_floor);
        let mut fresh: Vec<(u64, u64)> = Vec::new();
        for (first, last) in ranges {
            let first = first.max(oldest);
            if first > last {
                break;
            }
            fresh.extend(self.acked.missing(first, last + 1));
        }
        if fresh.is_empty() {
            return Ok(());
        }
        let mut ack = Acked {
            now_us: now,
            in_flight: self.in_flight,
            ..Default::default()
        };
        let known = self.newest_acked;
        for (start, end) in &fresh {
            let next = self.log.partition_point(|s| s.number < *end);
            let last = next.checked_sub(1).map(|at| self.log[at].number);
            self.newest_acked = self.newest_acked.max(last.filter(|n| n >= start));
        }
        // The newest packet this ACK is the first to name.
        let mut newest = None;
        for (start, end) in fresh {
            self.acked.insert(start, end);
            let mut at = self.log.partition_point(|s| s.number < start);
            while let Some(sent) = self.log.get(at).filter(|s| s.number < end) {
                // It was sent then, whatever the host says, but who knows when.
                let home = sent.fate == Fate::AtHome;
                if home {
                    self.leave_home(at, now);
                }
                if let Some(bytes) = self.on_acked(at) {
                    ack.bytes += bytes;
                    newest = newest.max((!home).then_some(at));
                }
                at += 1;
            }
        }
        while self.acked.len() > ACKED_RANGES_MAX {
            if let Some((_, end)) = self.acked.pop_first() {
                self.acked_floor = end;
            }
        }
        self.unanswered_over(now);
        let newest = newest.map(|at| &self.log[at]);
        if let Some(sent) = newest.filter(|sent| sent.path == self.path) {
            let (number, sent_at, mark) = (sent.number, sent.at, sent.mark);
            let (yielded, full, host_sent) = (sent.yielded, sent.full, sent.host_sent);
            let rtt = now.saturating_sub(sent_at).max(1);
            // The peer says how long it kept the newest.
            let mut kept = 0;
            if Some(number) > known {
                self.measure(rtt, delay_us);
                kept = rtt - self.latest_rtt_us as u64;
                ack.trip = Some(Trip {
                    rtt_us: self.latest_rtt_us as u64,
                    there_us: arrived.map(|at| at as i64 - sent_at as i64),
                    full,
                    came: self.trains.came(number, sent_at.saturating_sub(yielded)),
                    left_us: sent_at,
                    of_all: mark.of_all,
                });
            }
            self.delivered += ack.bytes;
            let delivered_at = now - kept;
            let sending = sent_at.saturating_sub(mark.first_sent_at);
            let acking = delivered_at.saturating_sub(mark.delivered_at);
            let took = sending.max(acking);
            // In less than a round trip nothing can be measured. This one
            // counts as well, or a path that gets quicker would never be.
            let least = self.latest_rtt_us as u64;
            let least = least.min(self.control.min_rtt_us().unwrap_or(least));
            if took > 0 && took >= least {
                let bytes = self.delivered - mark.delivered;
                // While others had the uplink the path was not ours to fill.
                let others = yielded - mark.first_yielded;
                let own = took.saturating_sub(others);
                // Next to no time of our own, or less than a packet in it, says
                // as little as if there had been nothing to send.
                let little = others > 0 && own < OWN_TIME_MIN_US;
                let little = little || !self.is_full(bytes);
                let own = own.max(took.min(OWN_TIME_MIN_US));
                ack.rate = Some((bytes as f64 * 1e6 / own as f64, mark.held_back || little));
            }
            ack.delivered = self.delivered;
            ack.delivered_before = mark.delivered;
            ack.gone_before = mark.gone;
            self.first_sent_at = sent_at;
            self.first_yielded = yielded;
            self.delivered_at = delivered_at;
            ack.lost = self.find_lost(now);
            ack.under_way = self.under_way();
            self.make_room(now);
            self.control.on_ack(&ack);
            let way = ack.trip.and_then(|trip| self.control.way_there(&trip));
            if let (Some((there_us, least_us)), Some(before)) = (way, host_sent) {
                self.through = Some(Through {
                    left_us: sent_at,
                    before,
                    there_us,
                    least_us,
                    full,
                });
            }
        } else {
            self.delivered += ack.bytes;
            let lost = self.find_lost(now);
            self.control.on_lost(lost);
        }
        self.trim_log(now);
        Ok(())
    }

    /// An ACK got through after the path had been probed in vain.
    fn unanswered_over(&mut self, now: u64) {
        if core::mem::take(&mut self.unanswered) >= 2 {
            // Whatever was known of the path is older than the silence, and
            // what got lost in it says nothing about the path as it is now.
            self.leave_path();
            self.control.restart(self.control.largest(), now);
        }
        self.probes = 0;
    }

    fn packet_size(&self) -> u64 {
        self.control.packet()
    }

    /// Whether so many bytes are as good as a full packet.
    fn is_full(&self, bytes: u64) -> bool {
        bytes + bytes / 16 >= self.packet_size()
    }

    /// The oldest packet whose fate still matters.
    fn oldest(&self) -> u64 {
        self.log.front().map_or(self.number, |sent| sent.number)
    }

    /// Where in the log the newest acknowledged packet is.
    fn newer_acked(&self) -> usize {
        let newest = self.newest_acked.unwrap_or(0);
        self.log.partition_point(|sent| sent.number < newest)
    }

    /// The packet at `at` in the log arrived. Returns the bytes it takes out
    /// of flight, `None` when that was known.
    fn on_acked(&mut self, at: usize) -> Option<u64> {
        let sent = &mut self.log[at];
        let before = core::mem::replace(&mut sent.fate, Fate::Acked);
        if before == Fate::Acked {
            return None;
        }
        let bytes = if sent.path == self.path { sent.size } else { 0 };
        let beyond = if sent.beyond { bytes } else { 0 };
        self.trains.on_arrived(sent.number, sent.size);
        self.stats.delivered_bytes += sent.size;
        for item in core::mem::take(&mut sent.items).into_iter() {
            self.item_acked(item);
        }
        if before == Fate::Lost {
            // Only overtaken: be that much more patient on this path.
            self.stats.overtaken_packets += 1;
            let newer = self.newer_acked().saturating_sub(at) as u64 + 1;
            self.reorder = self.reorder.max(newer.min(REORDER_MAX));
            return Some(0);
        }
        self.waiting -= 1;
        self.in_flight = self.in_flight.saturating_sub(bytes);
        self.beyond = self.beyond.saturating_sub(beyond);
        self.gone += bytes;
        Some(bytes)
    }

    fn item_acked(&mut self, item: Item) {
        match item {
            Item::Stream {
                id,
                start,
                end,
                fin,
            } => {
                let Some(stream) = self.sends.get_mut(&id).filter(|s| s.reset.is_none()) else {
                    return;
                };
                let before = stream.buffered();
                stream.acked(start, end);
                stream.fin_acked |= fin;
                let (left, waiting) = (stream.buffered(), stream.waiting);
                let over = stream.fin_acked && left == 0;
                self.buffered[stream.priority] -= before - left;
                if over {
                    self.send_done(id);
                    self.events.push_back(Event::Delivered(id));
                } else if waiting && left <= self.send_buffer(id) / 2 {
                    if let Some(stream) = self.sends.get_mut(&id) {
                        stream.waiting = false;
                    }
                    self.events.push_back(Event::Writable(id));
                }
            }
            Item::Reset(id) => self.send_done(id),
            _ => {}
        }
    }

    fn item_lost(&mut self, item: Item) {
        match item {
            Item::Stream {
                id,
                start,
                end,
                fin,
            } => {
                let Some(stream) = self.sends.get_mut(&id).filter(|s| s.reset.is_none()) else {
                    return;
                };
                let from = start.max(stream.base);
                for (s, e) in stream.acked.missing(from, end.max(from)) {
                    stream.lost.insert(s, e);
                }
                if fin && !stream.fin_acked {
                    stream.fin_sent = false;
                }
                if stream.late && !stream.is_out() {
                    self.give_up(id);
                }
                self.schedule(id);
            }
            Item::Hello => self.hello_due = true,
            Item::MaxData => self.credit_due = true,
            Item::MaxStreams => self.streams_due = true,
            // Say it again as it is by then.
            Item::Traffic => self.told = Traffic::default(),
            Item::MaxStreamData(id) => {
                let open = self.recvs.get(&id).is_some_and(|s| s.size.is_none());
                if open && !self.stream_credit_due.contains(&id) {
                    self.stream_credit_due.push(id);
                }
            }
            Item::Reset(id) => {
                if self.sends.contains_key(&id) && !self.resets_due.contains(&id) {
                    self.resets_due.push(id);
                }
            }
            Item::Stop(id) => {
                if self.recvs.contains_key(&id) && !self.stops_due.contains(&id) {
                    self.stops_due.push(id);
                }
            }
        }
    }

    /// RFC 6298, less what the peer says it kept the packet for.
    fn measure(&mut self, rtt: u64, delay_us: u64) {
        let delay = delay_us.min(ACK_DELAY_US * 2);
        let least = self.control.min_rtt_us().unwrap_or(rtt);
        let rtt = if rtt >= least + delay {
            rtt - delay
        } else {
            rtt
        } as f64;
        self.latest_rtt_us = rtt;
        match self.srtt_us {
            None => {
                self.srtt_us = Some(rtt);
                self.rttvar_us = rtt / 2.0;
            }
            Some(srtt) => {
                let off = if srtt > rtt { srtt - rtt } else { rtt - srtt };
                self.rttvar_us = self.rttvar_us * 0.75 + off * 0.25;
                self.srtt_us = Some(srtt * 0.875 + rtt * 0.125);
            }
        }
    }

    /// Take for lost what newer packets have overtaken by too much, and what
    /// has been out for longer than a round trip explains. Returns the bytes
    /// lost on the present path.
    fn find_lost(&mut self, now: u64) -> u64 {
        self.lost_at = None;
        let Some(newest) = self.newest_acked else {
            return 0;
        };
        let end = self.newer_acked();
        let srtt = self.srtt_us.unwrap_or(self.config.first_rtt_us as f64);
        let patience = ((srtt.max(self.latest_rtt_us) * 1.125) as u64).max(GRAIN_US);
        let mut bytes = 0;
        let mut at = self.log.partition_point(|s| s.number < self.settled);
        self.settled = newest;
        while at < end {
            let sent = &mut self.log[at];
            if sent.fate == Fate::AtHome {
                self.settled = sent.number;
                break;
            }
            if sent.fate == Fate::InFlight {
                if ((end - at) as u64) < self.reorder && sent.at + patience > now {
                    self.lost_at = Some(sent.at + patience);
                    self.settled = sent.number;
                    break;
                }
                sent.fate = Fate::Lost;
                self.waiting -= 1;
                if sent.path == self.path {
                    self.in_flight = self.in_flight.saturating_sub(sent.size);
                    if sent.beyond {
                        self.beyond = self.beyond.saturating_sub(sent.size);
                    }
                    self.gone += sent.size;
                    bytes += sent.size;
                }
                self.stats.lost_bytes += sent.size;
                // The items stay, in case the packet was only overtaken.
                let first = sent.items.first;
                let more = sent.items.more.clone();
                for item in first.into_iter().chain(more) {
                    self.item_lost(item);
                }
            }
            at += 1;
        }
        bytes
    }

    /// Drop from the log what needs no memory any more.
    fn trim_log(&mut self, now: u64) {
        let keep = 3 * self.probe_wait();
        while let Some(sent) = self.log.front() {
            let done = match sent.fate {
                Fate::Acked => true,
                Fate::Lost => sent.at + keep < now || self.log.len() - self.waiting > SETTLED_MAX,
                Fate::AtHome | Fate::InFlight => false,
            };
            if !done {
                break;
            }
            self.log.pop_front();
        }
        let oldest = self.oldest();
        while let Some((start, end)) = self.acked.first().filter(|(s, _)| *s < oldest) {
            self.acked.pop_first();
            self.acked.insert(start.max(oldest), end);
        }
    }

    // Packets, sending.

    fn session_credit(&self) -> u64 {
        self.peer_credit - self.offered.min(self.peer_credit)
    }

    /// It is `now_us`. A host says so before it gives the session something from
    /// the application, for that waits from now on, and the session's last turn
    /// may be long over.
    pub fn set_now(&mut self, now_us: u64) {
        self.now = self.now.max(now_us);
    }

    /// Put a stream in its queue if it has something to send.
    fn schedule(&mut self, id: u64) {
        let credit = self.session_credit();
        if let Some(stream) = self.sends.get_mut(&id) {
            if !stream.queued && stream.has_work(credit) {
                stream.queued = true;
                self.queues[stream.priority].add(id, stream.group, self.now);
            }
        }
    }

    fn schedule_all(&mut self) {
        let ids: Vec<u64> = self.sends.keys().copied().collect();
        for id in ids {
            self.schedule(id);
        }
    }

    fn has_control(&self, now: u64) -> bool {
        self.news(now).is_some()
            || self.hello_due
            || self.credit_due
            || self.streams_due
            || !self.stream_credit_due.is_empty()
            || !self.stops_due.is_empty()
    }

    /// Whether there are frames to send that are no stream data, and they may
    /// go.
    fn may_control(&self, now: u64) -> bool {
        let room = self.control.window_for(0) + CONTROL_ROOM;
        self.has_control(now) && (self.probes > 0 || self.in_flight + self.home.bytes < room)
    }

    /// Whether the path has room for a packet that only says which streams are
    /// given up. One that goes anyway takes that along.
    fn may_reset(&self, now: u64) -> bool {
        !self.resets_due.is_empty() && self.fits(0, now)
    }

    fn has_streams(&self) -> bool {
        self.queues.iter().any(|q| !q.is_empty())
    }

    /// The most important priority with something to send.
    fn first_queue(&self) -> Option<usize> {
        self.queues.iter().position(|q| !q.is_empty())
    }

    /// Whether a packet that begins with a stream of this priority may go: the
    /// path has room for it, or it is sound and little enough of that went
    /// without.
    fn has_room(&self, priority: usize, now: u64) -> bool {
        self.fits(priority, now) || priority == 0 && self.beyond < SOUND_ROOM
    }

    fn fits(&self, priority: usize, now: u64) -> bool {
        let all = self.rivals().with(self.flows(now));
        let steps = Self::steps_below(priority, all);
        // What waits at home will be on the path as well.
        let there = self.in_flight + self.home.bytes;
        there + self.packet_size() <= self.control.window_for(steps)
    }

    /// The priority of the stream whose turn it is, if the host and the path
    /// have room for it.
    fn next_to_go(&self, now: u64) -> Option<usize> {
        let first = self.first_queue()?;
        (self.home.has_room(first) && self.has_room(first, now)).then_some(first)
    }

    /// Whether the host, the path and its pace let stream data go at `now`.
    fn may_send(&self, now: u64) -> bool {
        self.probes > 0 || self.control.release_us() <= now && self.next_to_go(now).is_some()
    }

    /// The stream whose turn it is, though its data may have to wait: its
    /// priority, and when it was opened if its age decides about its turn.
    pub fn next_stream(&self) -> Option<(u8, Option<u64>)> {
        let priority = self.first_queue()?;
        let stream = self.queues[priority].first();
        let stream = stream.and_then(|id| self.sends.get(&id));
        Some((priority as u8, stream.and_then(SendStream::since)))
    }

    /// The same if it would go at `now_us` but that the host has no room for
    /// it.
    pub fn waits_for_room(&self, now_us: u64) -> Option<(u8, Option<u64>)> {
        let priority = self.first_queue()?;
        let early = self.control.release_us() > now_us;
        let goes = !early && self.has_room(priority, now_us);
        self.next_stream()
            .filter(|_| goes && !self.home.has_room(priority))
    }

    /// Whether [`Self::poll`] may have something to send at `now_us`; never
    /// `false` when it has. After a read or a write it says if the session is
    /// worth waking.
    pub fn is_due(&self, now_us: u64) -> bool {
        if self.failure.is_some() {
            return self.close_due;
        }
        self.has_streams() && self.may_send(now_us)
            || self.may_reset(now_us) && self.control.release_us() <= now_us
            || self.may_control(now_us)
            || self.probes > 0
            || self.ack_now
            || self.ack_at.is_some_and(|at| at <= now_us)
    }

    /// Write the next packet into `buf`, whose length is the largest the link
    /// takes. `None` when nothing may go now; until [`Self::next_timeout`],
    /// or the next packet or write.
    pub fn poll(&mut self, now_us: u64, buf: &mut [u8]) -> Option<Packet> {
        self.now = self.now.max(now_us);
        if self.failure.is_some() {
            if !core::mem::take(&mut self.close_due) {
                return None;
            }
            let code = matches!(self.failure, Some(Failure::Broken(_)));
            let mut w = Writer::new(buf, self.role, self.number)?;
            self.number += 1;
            w.control(&Frame::Close {
                code: u64::from(code),
            });
            return Some(Packet {
                len: w.len(),
                quiet: true,
                priority: 0,
                since_us: None,
                number: self.number - 1,
            });
        }
        if let Some(priority) = self.first_queue() {
            if !self.home.has_room(priority) {
                self.home.full = true;
            } else if core::mem::take(&mut self.home.full) {
                self.home.free_at = now_us;
            }
        }
        if self.in_flight == 0 && self.has_streams() {
            // No answer is on its way that would let it know of the others.
            self.make_room(now_us);
        }
        let data = self.has_streams() && self.may_send(now_us);
        let control = self.may_control(now_us);
        let resets = self.may_reset(now_us) && self.control.release_us() <= now_us;
        let asks = data || control || resets || self.probes > 0;
        let answers = self.ack_now || self.ack_at.is_some_and(|at| at <= now_us);
        if !asks && !answers {
            return None;
        }
        let most = buf.len().min(self.packet_size() as usize);
        let mut w = Writer::new(&mut buf[..most], self.role, self.number)?;
        let head = w.len();
        let mut items = Items::default();
        if self.unacked > 0 {
            let delay = now_us.saturating_sub(self.newest_at);
            if self.peer_version >= wire::VERSION_TRAFFIC {
                let at_us = self.newest_at - self.born_at.unwrap_or(0);
                w.control(&Frame::Arrived { at_us });
            }
            let ranges = self.seen.iter().rev().map(|(start, end)| (start, end - 1));
            // One that finds no room now would find none in the next packet.
            w.ack(delay, ranges);
            self.unacked = 0;
            self.unacked_bytes = 0;
            self.news = false;
            self.ack_at = None;
            self.ack_now = false;
            self.acked_at = Some(now_us);
        }
        let quiet = w.len();
        if control {
            self.write_control(&mut w, &mut items, now_us);
        }
        if asks {
            self.write_resets(&mut w, &mut items);
        }
        let mut first = None;
        let beyond = data && self.first_queue() == Some(0) && !self.fits(0, now_us);
        if data {
            first = self.write_streams(&mut w, &mut items, beyond, now_us);
        }
        if self.probes > 0 {
            if w.len() == quiet {
                w.control(&Frame::Ping);
            }
            self.probes -= 1;
        }
        let len = w.len();
        if len == head {
            return None;
        }
        let quiet = len == quiet;
        self.on_written(len, !quiet, items, beyond, now_us);
        if let Some((priority, _)) = first {
            self.sent_since[priority] += len as u64;
        }
        // What the peer says it sends has no part in this, or it could have
        // its own transfer go before everybody else's.
        let (priority, since_us) = first.unwrap_or_else(|| {
            let under_way = self.flows(now_us).first();
            (under_way.unwrap_or(PLAIN), None)
        });
        if !quiet {
            self.home.takes(priority, len);
        }
        Some(Packet {
            len,
            quiet,
            priority: priority as u8,
            since_us,
            number: self.number - 1,
        })
    }

    /// What the last answer showed of the way of the newest packet it names,
    /// for the host's [`super::Uplink`].
    pub fn through(&mut self) -> Option<Through> {
        self.through.take()
    }

    /// The shortest way there and back lately, microseconds.
    pub fn min_rtt_us(&self) -> Option<u64> {
        self.control.min_rtt_us()
    }

    /// For a host in which packets wait their turn, before it polls: how much it
    /// has room for. From then on a packet that is not quiet counts as sent only
    /// once the host says so ([`Self::left`]), for how long it waited there says
    /// nothing about its path. `None`, as in the beginning: a packet is on its
    /// way when it is polled.
    pub fn set_room_at_home(&mut self, room: Option<HomeRoom>) {
        self.home.room = room;
    }

    /// Before it polls as well: the host's uplink takes `most` bytes in the time
    /// that anything urgent may wait there. No packet is larger than that,
    /// whatever the link takes, for what goes behind it waits for all of it.
    /// `None`: that is not known.
    pub fn set_most_at_home(&mut self, most: Option<usize>) {
        self.control
            .set_most(most.map_or(u64::MAX, |most| most as u64));
    }

    /// Packet `number` left the host at `at_us`, or was thrown away there. The
    /// host says so in the order of the packets, and before it hands over
    /// what arrived since. `yielded_us`: how long, while it was the first of
    /// the session's packets in line, the host sent others.
    pub fn left(&mut self, number: u64, at_us: u64, yielded_us: u64) {
        self.yielded += yielded_us;
        let Some(at) = self.logged(number) else {
            return;
        };
        let sent = &mut self.log[at];
        match sent.fate {
            Fate::AtHome => {
                if yielded_us > 0 && self.in_flight == 0 {
                    // The path was empty while others went. What comes through
                    // now says nothing about how much it takes.
                    self.held_back_until = Some(self.gone);
                }
                self.leave_home(at, at_us);
            }
            Fate::InFlight => {
                sent.at = sent.at.max(at_us);
                self.last_sent_at = self.last_sent_at.max(at_us);
            }
            Fate::Acked | Fate::Lost => {}
        }
    }

    /// Before packet `number` the host had put `before` bytes on the wire in all,
    /// those of other sessions among them. It says so if it finds out from
    /// [`Self::through`] what its uplink takes, and before it hands over the answer.
    pub fn placed(&mut self, number: u64, before: u64) {
        if let Some(at) = self.logged(number) {
            self.log[at].host_sent = Some(before);
        }
    }

    /// Where packet `number` is in the log, if it is there.
    fn logged(&self, number: u64) -> Option<usize> {
        let at = self.log.partition_point(|sent| sent.number < number);
        let is_it = self.log.get(at).is_some_and(|sent| sent.number == number);
        is_it.then_some(at)
    }

    /// The host's queue is gone, as when a node stops and starts again, and with
    /// it whatever was to be said of the packets in it. What of them did not go is
    /// missing like anything else that was lost.
    pub fn queue_is_gone(&mut self, now_us: u64) {
        for at in 0..self.log.len() {
            if self.log[at].fate == Fate::AtHome {
                self.leave_home(at, now_us);
            }
        }
    }

    fn write_control(&mut self, w: &mut Writer<'_>, items: &mut Items, now: u64) {
        if self.hello_due {
            let hello = Frame::Hello {
                version: wire::VERSION,
                max_data: self.max_data,
                max_stream_data: self.config.first_window,
                max_streams: self.max_streams,
            };
            if w.control(&hello) {
                self.hello_due = false;
                self.credit_due = false;
                self.streams_due = false;
                items.push(Item::Hello);
            }
        }
        if let Some(news) = self.news(now) {
            if w.control(&Frame::Traffic {
                sends: news.sends.said(),
                gets: news.gets.said(),
            }) {
                self.told = news;
                self.told_at = now;
                items.push(Item::Traffic);
            }
        }
        if self.credit_due && w.control(&Frame::MaxData { max: self.max_data }) {
            self.credit_due = false;
            items.push(Item::MaxData);
        }
        let max = self.max_streams;
        if self.streams_due && w.control(&Frame::MaxStreams { max }) {
            self.streams_due = false;
            items.push(Item::MaxStreams);
        }
        while let Some(id) = self.stream_credit_due.last().copied() {
            if let Some(stream) = self.recvs.get(&id).filter(|s| s.stop.is_none()) {
                let max = stream.credit;
                if !w.control(&Frame::MaxStreamData { id, max }) {
                    break;
                }
                items.push(Item::MaxStreamData(id));
            }
            self.stream_credit_due.pop();
        }
        while let Some(id) = self.stops_due.last().copied() {
            if let Some(code) = self.recvs.get(&id).and_then(|s| s.stop) {
                if !w.control(&Frame::Stop { id, code }) {
                    break;
                }
                items.push(Item::Stop(id));
            }
            self.stops_due.pop();
        }
    }

    /// Tell the peer which streams are given up, as far as there is room for that.
    fn write_resets(&mut self, w: &mut Writer<'_>, items: &mut Items) {
        while let Some(id) = self.resets_due.last().copied() {
            let stream = self.sends.get(&id);
            if let Some((code, size)) = stream.and_then(|s| Some((s.reset?, s.next))) {
                if !w.control(&Frame::Reset { id, code, size }) {
                    break;
                }
                items.push(Item::Reset(id));
            }
            self.resets_due.pop();
        }
    }

    /// Fill the packet with what the streams have. Returns the priority of the
    /// first of them, which is the most important, and when that was opened if
    /// it is one of a group. `beyond`: the path has room for none but sound.
    fn write_streams(
        &mut self,
        w: &mut Writer<'_>,
        items: &mut Items,
        beyond: bool,
        now: u64,
    ) -> Option<(usize, Option<u64>)> {
        let mut first = None;
        while let Some(queue) = self.first_queue() {
            if first.is_some() && (!self.home.has_room(queue) || beyond && queue > 0) {
                // It would keep the others from sending what is as urgent as
                // the rest of the packet.
                break;
            }
            let Some(id) = self.queues[queue].first() else {
                break;
            };
            if self.queues[queue].is_late() && self.is_in_vain(id, now) {
                self.give_up(id);
                continue;
            }
            let credit = self.session_credit();
            let Some(stream) = self.sends.get_mut(&id) else {
                self.queues[queue].remove_first();
                continue;
            };
            if !stream.has_work(credit) {
                stream.queued = false;
                self.queues[queue].remove_first();
                continue;
            }
            let (start, limit) = match stream.lost.first() {
                Some(lost) => lost,
                None => {
                    let most = stream.written.min(stream.credit);
                    (stream.next, most.min(stream.next + credit).max(stream.next))
                }
            };
            let want = (limit - start) as usize;
            let room = match w.stream_room(id, start) {
                // Rather none than a crumb of what is to follow.
                Some(room) if room >= want || room >= FRAGMENT_MIN => room,
                _ => break,
            };
            let len = want.min(room);
            let end = start + len as u64;
            let fin = stream.finished && !stream.fin_sent && end == stream.written;
            w.stream(id, start, len, fin, |out| {
                if !out.is_empty() {
                    stream.copy(start, out);
                }
            });
            stream.lost.remove(start, end);
            if end > stream.next {
                self.offered += end - stream.next;
                stream.next = end;
            }
            stream.fin_sent |= fin;
            first = first.or(Some((queue, stream.since())));
            self.sent_at[queue] = Some(now);
            items.push(Item::Stream {
                id,
                start,
                end,
                fin,
            });
        }
        // The next packet is the turn of the next stream of this priority.
        if let Some(queue) = self.queues.iter_mut().find(|q| !q.is_empty()) {
            queue.pass();
        }
        first
    }

    fn on_written(&mut self, len: usize, asks: bool, items: Items, beyond: bool, now: u64) {
        let size = len as u64;
        let number = self.number;
        self.number += 1;
        self.stats.sent_packets += 1;
        self.stats.sent_bytes += size;
        if !asks {
            return;
        }
        let could = self.control.release_us().max(self.home.free_at);
        self.trains.on_written(number, could, now);
        self.control.on_sent(size, self.is_held_back(), now);
        if self.in_flight == 0 && self.home.packets == 0 {
            // It had nothing to send, which says nothing about the path.
            self.first_sent_at = now;
            self.first_yielded = self.yielded;
            self.delivered_at = now;
        }
        self.waiting += 1;
        self.home.packets += 1;
        self.home.bytes += size;
        self.beyond += if beyond { size } else { 0 };
        self.log.push_back(Sent {
            number,
            at: now,
            size,
            full: self.is_full(size),
            fate: Fate::AtHome,
            path: self.path,
            yielded: 0,
            host_sent: None,
            items,
            mark: Mark::default(),
            beyond,
        });
        if self.home.room.is_none() {
            self.leave_home(self.log.len() - 1, now);
        }
    }

    /// The packet at `at` in the log is on its way.
    fn leave_home(&mut self, at: usize, now: u64) {
        let sent = &self.log[at];
        self.in_flight += sent.size;
        self.home.packets -= 1;
        self.home.bytes -= sent.size;
        self.home.wait_us = now.saturating_sub(sent.at);
        self.last_sent_at = self.last_sent_at.max(now);
        if self.home.packets == 0 && !self.is_up_to_the_path(now) {
            // Nothing left to send, or no room for it: until this is delivered
            // the rate says how much there was, not how much would go.
            self.held_back_until = Some(self.under_way());
        }
        let held_back = self.is_held_back();
        let sent = &mut self.log[at];
        sent.at = now;
        sent.fate = Fate::InFlight;
        sent.yielded = self.yielded;
        self.trains
            .on_left(sent.number, now.saturating_sub(self.yielded));
        sent.mark = Mark {
            delivered: self.delivered,
            delivered_at: self.delivered_at,
            first_sent_at: self.first_sent_at,
            first_yielded: self.first_yielded,
            gone: self.gone,
            held_back,
            of_all: self.others.calls.sent + self.sent_since.iter().sum::<u64>(),
        };
    }

    /// Whether the path decides how much goes: there is more to send, and it is
    /// not the host that has no room for it.
    fn is_up_to_the_path(&self, now: u64) -> bool {
        self.has_streams() && self.waits_for_room(now).is_none()
    }

    /// Whether what is measured now says how much there was to send, not how
    /// much the path takes.
    fn is_held_back(&self) -> bool {
        self.held_back_until >= Some(self.gone)
    }

    // Time.

    fn probe_wait(&self) -> u64 {
        let wait = match self.srtt_us {
            Some(srtt) => srtt + (4.0 * self.rttvar_us).max(GRAIN_US as f64),
            None => 3.0 * self.config.first_rtt_us as f64,
        };
        wait as u64 + ACK_DELAY_US
    }

    fn probe_at(&self) -> Option<u64> {
        let wait = self.probe_wait();
        let wait = (wait << self.unanswered.min(10)).min(PROBE_WAIT_MAX_US.max(wait));
        // As long as some wait at home it is no wonder that no answer comes.
        (self.waiting > 0 && self.home.packets == 0).then(|| self.last_sent_at + wait)
    }

    /// When to call [`Self::on_timeout`] and [`Self::poll`] if nothing else
    /// happens before. `None`: not at all.
    pub fn next_timeout(&self) -> Option<u64> {
        if self.failure.is_some() {
            return None;
        }
        // Its pace first. Whether the host has room it asks after that, and
        // without room it is the host that says when to go on.
        let release = self.control.release_us();
        let first = self.first_queue();
        let first = first.filter(|first| self.has_room(*first, self.now));
        let goes = |first| release > self.now || self.home.has_room(first);
        let goes = first.is_some_and(goes) || self.may_reset(self.now);
        let release = goes.then_some(release);
        let deadline = self.deadlines.first().map(|(at, _)| *at);
        let probe = self.probe_at();
        [self.ack_at, self.lost_at, probe, release, deadline]
            .into_iter()
            .flatten()
            .min()
    }

    /// Time has passed.
    pub fn on_timeout(&mut self, now_us: u64) {
        self.now = self.now.max(now_us);
        if self.failure.is_some() {
            return;
        }
        let over = |(at, _): &&(u64, u64)| *at <= now_us;
        while let Some((_, id)) = self.deadlines.first().filter(over).copied() {
            self.deadlines.pop_first();
            self.on_deadline(id);
        }
        if self.lost_at.is_some_and(|at| at <= now_us) {
            let bytes = self.find_lost(now_us);
            self.control.on_lost(bytes);
            self.trim_log(now_us);
            return;
        }
        if self.probe_at().is_some_and(|at| at <= now_us) && self.probes == 0 {
            // Nothing came back for what is out. Send the oldest of it once
            // more: whichever copy arrives, its answer says what else is
            // missing.
            self.unanswered += 1;
            self.probes = 2;
            self.last_sent_at = now_us;
            let oldest: Vec<Item> = self
                .log
                .iter()
                .filter(|s| s.fate == Fate::InFlight)
                .take(2)
                .flat_map(|s| {
                    s.items
                        .first
                        .into_iter()
                        .chain(s.items.more.iter().copied())
                })
                .collect();
            for item in oldest {
                self.item_lost(item);
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use alloc::vec;

    use super::*;

    const SEC: u64 = 1_000_000;

    /// Pictures are a call when all of them were on the way lately, or are given
    /// up when they are late. What it needs is theirs alone, however much of a
    /// file waits behind them.
    #[test]
    fn a_call_is_known_apart_from_the_file_beside_it() {
        let mut a = Session::new(true, Config::default(), 1_200, 1);
        let [picture, file] = [1, 3].map(|priority| a.open(priority, 0).unwrap());
        let needs = |a: &mut Session, now| a.needs(a.flows(now), now);
        a.write(file, vec![5; 90_000]);
        assert_eq!(needs(&mut a, 0), None, "a file alone");
        a.write(picture, vec![5; 3_000]);
        assert_eq!(needs(&mut a, 0), None, "that may be one as well");
        for step in 0..100 {
            while a.poll(step * 100, &mut [0; 1_200]).is_some() {}
        }
        let call = Needs {
            waits: 3_000,
            beside: true,
            ..Needs::default()
        };
        assert_eq!(needs(&mut a, SEC), Some(call), "all of it is under way");
        a.write(picture, vec![5; 2_000]);
        assert_eq!(needs(&mut a, SEC + BEHIND_US), None, "not all for long");
        a.set_deadline(picture, Some(60 * SEC));
        let late = Needs {
            waits: 5_000,
            late: true,
            ..call
        };
        assert_eq!(needs(&mut a, SEC + BEHIND_US), Some(late));
    }

    /// The upper layers of a picture get what the lowest ones leave.
    #[test]
    fn who_gets_nothing_fills_nothing() {
        let given = [10, 500, 900, 0];
        for (rate, last, gets) in [
            (f64::INFINITY, 3, 3),
            (1_411.0, 3, 3),
            (1_410.0, 3, 2),
            (511.0, 3, 2),
            (510.0, 3, 1),
            (10.0, 3, 0),
            (10.0, 0, 0),
            (600.0, 1, 1),
        ] {
            let found = Session::last_that_gets(given, rate, last);
            assert_eq!(found, gets, "{rate} for {last}");
        }
    }

    /// So a picture in layers makes room as the last of them that gets anything, and
    /// keeps what is as important as what the others lack, or as the first they have.
    #[test]
    fn a_picture_in_layers_makes_room_with_what_is_less_important() {
        let mut a = Session::new(true, Config::default(), 1_200, 1);
        for (priority, bytes) in [(0, 200), (1, 4_000), (2, 8_000)] {
            let id = a.open(priority, 0).unwrap();
            a.write(id, vec![5; bytes]);
        }
        a.traffic(0);
        let all = f64::INFINITY;
        // What the others have, and which of those is short. By how much this one is
        // less important than its own first and than theirs, whether they want a
        // share, and at once; and what it keeps.
        for (rate, others, short, here, elsewhere, large, urgent, keeps) in [
            (all, &[1, 2][..], None, 2, 1, true, false, 21_000),
            (all, &[1, 2], Some(1), 2, 1, true, true, 21_000),
            (all, &[0, 1, 2], None, 2, 2, true, false, 1_000),
            (all, &[0, 1, 2], Some(1), 2, 2, true, true, 21_000),
            (all, &[0, 1, 2], Some(0), 2, 2, true, true, 1_000),
            (all, &[2], Some(2), 2, 0, false, false, 61_000),
            (all, &[], None, 2, 0, false, false, 0),
            // No more than its lowest layer, or than its sound, gets through.
            (21_000.0, &[1, 2], Some(1), 1, 0, true, false, 21_000),
            (21_000.0, &[0, 1, 2], Some(0), 1, 1, true, true, 1_000),
            (1_000.0, &[0, 1, 2], Some(0), 0, 0, true, false, 1_000),
        ] {
            let mut company = Traffic::default();
            for priority in others {
                company.sends.add(*priority, short == Some(*priority));
            }
            a.set_company(company);
            let room = a.room_for_others(rate, 0);
            let found = (room.here, room.elsewhere, room.large, room.urgent);
            let case = alloc::format!("{others:?}, short {short:?}, at {rate}");
            assert_eq!(found, (here, elsewhere, large, urgent), "{case}");
            assert_eq!(room.keeps, keeps, "{case}");
        }
    }
}
