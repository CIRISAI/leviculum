//! Two lanes whose tasks are the test: it hands their packets over.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use leviculum_core::bulk::{Config, Session};
use leviculum_core::crypto::{token_len, Unsealed};
use leviculum_core::node::{BulkCipher, BulkLane, BulkRoute, NodeCoreBuilder};
use leviculum_core::transport::InterfaceId;
use leviculum_core::LinkId;

use super::hub::{Hub, Share};
use super::keys::Keys;
use super::lane::{Happened, Inbound, Lane};
use super::stream::{BulkReader, BulkWriter};
use super::task::Served;
use super::{BulkError, BulkOptions};
use crate::clock::SystemClock;
use crate::egress::EgressScheduler;
use crate::storage::Storage;
use crate::sync_ext::MutexRecover;

const MDU: usize = 1400;

/// The hub of a node that has no links, and what the node keeps on disk.
pub(super) fn hub() -> (tempfile::TempDir, Arc<Hub>) {
    let dir = tempfile::tempdir().unwrap();
    let storage = Storage::new(&dir).unwrap();
    let core = NodeCoreBuilder::new().build(rand_core::OsRng, SystemClock::new(), storage);
    let hub = Hub::new(Arc::new(Mutex::new(core)), EgressScheduler::new());
    (dir, hub)
}

pub(super) fn lane(first: bool, config: Config) -> Arc<Lane> {
    let links_own = BulkCipher::new(&[7; 64], first);
    lane_with(first, config, links_own, Duration::from_secs(4))
}

/// A key of the hosts' for a link.
fn cipher(key: u8, first: bool) -> BulkCipher {
    BulkCipher::under(&[key; 32], &[7; 64], &LinkId::new([1; 16]), first)
}

/// `answer`: how long the peer has for the first one.
fn lane_with(first: bool, config: Config, cipher: BulkCipher, answer: Duration) -> Arc<Lane> {
    let link = BulkLane {
        link_id: LinkId::new([1; 16]),
        wire_id: LinkId::new([1; 16]),
        is_initiator: first,
        rtt_us: Some(1000),
        cipher,
    };
    let keys = Keys::new(link.cipher.clone()).shared();
    let route = BulkRoute {
        interface: None,
        mdu: MDU,
        masked: false,
    };
    let session = Session::new(first, config, MDU, 1 + u64::from(first));
    let share = Share::alone(session.promised());
    Arc::new(Lane::new(1, link, keys, route, session, share, answer))
}

/// The host has given the link of a lane another key, for its streams alone.
fn renew(lane: &Lane, cipher: BulkCipher, now: Instant) {
    lane.keys.lock_recover().renew(cipher, None, false, now);
}

/// Pass what each has to say to the other, until neither has said anything
/// for a while. Returns the streams that came to the second.
fn talk(ends: [&Arc<Lane>; 2]) -> Vec<BulkReader> {
    let mut came = Vec::new();
    let mut quiet_since = Instant::now();
    let mut buf = [0; MDU];
    while quiet_since.elapsed() < Duration::from_millis(30) {
        for (own, end) in ends.iter().enumerate() {
            let mut packets = Vec::new();
            let mut happened = Happened::default();
            let mut state = end.state();
            let now = end.now_us();
            if state.session.next_timeout().is_some_and(|at| at <= now) {
                state.session.on_timeout(now);
            }
            while let Some(packet) = state.session.poll(now, &mut buf) {
                packets.push(buf[..packet.len].to_vec());
            }
            state.settle(now, true, &mut happened);
            state.relieve();
            drop(state);
            happened.wakers.into_iter().for_each(|w| w.wake());
            let streams = happened.arrivals.into_iter();
            came.extend(streams.map(|a| BulkReader::new(Arc::clone(end), a)));
            let to = ends[1 - own];
            for packet in packets {
                quiet_since = Instant::now();
                let now = to.now_us();
                to.state().session.handle(packet, now);
            }
        }
        std::thread::sleep(Duration::from_micros(200));
    }
    came
}

/// Who asks. The test asks again by itself, so nobody needs waking.
struct Somebody;

// `Waker::noop()` can be one and the same for all who ask.
#[expect(clippy::manual_noop_waker)]
impl Wake for Somebody {
    fn wake(self: Arc<Self>) {}
}

/// Ask once, as somebody who has not asked before.
fn poll<T>(future: impl Future<Output = T>) -> Poll<T> {
    let waker = Waker::from(Arc::new(Somebody));
    std::pin::pin!(future).poll(&mut Context::from_waker(&waker))
}

pub(super) fn open(
    lane: &Arc<Lane>,
    meta: &[u8],
    options: BulkOptions,
) -> Poll<Result<u64, BulkError>> {
    let by = options.within.map(|time| Instant::now() + time);
    poll(async {
        let writer = BulkWriter::open(Arc::clone(lane), |_| meta.to_vec(), options, by).await?;
        // The test looks at streams, not at their writers.
        let id = writer.id();
        std::mem::forget(writer);
        Ok(id)
    })
}

/// Two lanes that hold 150,000 bytes unread each, and have met.
pub(super) fn small() -> [Arc<Lane>; 2] {
    let config = Config {
        first_window: 100_000,
        window: 100_000,
        ..Config::default()
    };
    let ends = [lane(true, config), lane(false, config)];
    assert!(open(&ends[0], b"", BulkOptions::new()).is_pending());
    assert!(talk([&ends[0], &ends[1]]).is_empty());
    ends
}

/// A session whose pictures wait for room in the node's queue is woken for a
/// word, for that there may be some. For more pictures there is no more than
/// before.
#[test]
fn what_is_urgent_wakes_who_waits_for_room() {
    let [lane, peer] = small();
    let opened = [0, 1, 1].map(|priority| {
        let options = BulkOptions::new().priority(priority);
        match open(&lane, b"", options) {
            Poll::Ready(Ok(id)) => id,
            other => panic!("{other:?}"),
        }
    });
    talk([&lane, &peer]);
    let woken = || std::pin::pin!(lane.wake.notified()).enable();
    woken();
    {
        // As its task leaves it.
        let mut state = lane.state();
        state.session.set_room_at_home(Some([0; 4]));
        state.waits_with = Some(1);
        state.sleeps_until = state.session.next_timeout().unwrap_or(u64::MAX);
    }
    for id in &opened[1..] {
        lane.write(*id, vec![5; 5_000]);
        assert!(!woken());
    }
    lane.write(opened[0], vec![5; 100]);
    assert!(woken());
}

/// A session that had nothing to send knows of the room in the node's queue only
/// how it was then: full of what others had. What comes to it since has to find its
/// place there, and nobody else says that there is any.
#[test]
fn what_comes_to_an_idle_session_finds_its_place_in_line() {
    type Asks = fn(&Lane, u64);
    let ways: [Asks; 3] = [
        |lane, id| lane.write(id, vec![5; 5_000]),
        |lane, id| lane.finish(id),
        |lane, id| lane.reset(id, 3),
    ];
    for (n, asks) in ways.into_iter().enumerate() {
        let [lane, peer] = small();
        let Poll::Ready(Ok(id)) = open(&lane, b"", BulkOptions::new()) else {
            panic!("no stream");
        };
        talk([&lane, &peer]);
        let woken = || std::pin::pin!(lane.wake.notified()).enable();
        woken();
        {
            // As its task leaves it.
            let mut state = lane.state();
            state.session.set_room_at_home(Some([0; 4]));
            state.waits_with = None;
            state.sleeps_until = u64::MAX;
        }
        asks(&lane, id);
        assert!(woken(), "{n}");
    }
}

/// A stream that is written to after a pause has waited since then, not since the
/// session's last turn. It would count as held up at once, and all that is less
/// important on this node would make room for it.
#[test]
fn a_pause_is_no_wait() {
    let [lane, peer] = small();
    let Poll::Ready(Ok(id)) = open(&lane, b"", BulkOptions::new()) else {
        panic!("no stream");
    };
    talk([&lane, &peer]);
    let sends = || {
        let mut state = lane.state();
        format!("{:?}", state.session.traffic(lane.now_us()).sends)
    };
    std::thread::sleep(Duration::from_millis(60));
    lane.write(id, vec![5; 5_000]);
    let at_once = sends();
    std::thread::sleep(Duration::from_millis(60));
    let held_up = sends();
    // A bit for each priority under way, and four more for those that are short.
    assert!(at_once.contains("kinds: 4,"), "{at_once}");
    assert!(held_up.contains("kinds: 68,"), "{held_up}");
}

/// A packet that says `text`, as the end that asked for the link seals it.
fn sealed(cipher: &BulkCipher, text: &[u8]) -> Vec<u8> {
    let mut token = vec![0; token_len(text.len())];
    token[16..16 + text.len()].copy_from_slice(text);
    let unsealed = Unsealed::new(&mut token, text.len()).unwrap();
    cipher.seal(&mut [unsealed], &mut rand_core::OsRng);
    token
}

/// A packet from the end that asked for the link, under a key of the hosts'.
fn packet_under(key: u8) -> Inbound {
    Inbound {
        interface: InterfaceId(0),
        buf: sealed(&cipher(key, true), b"word"),
        token_at: 0,
        opened: 0,
    }
}

/// How long the packets under these keys are to a lane, 0 for what is none.
fn opened<const N: usize>(lane: &Lane, keys: [u8; N]) -> [usize; N] {
    let mut packets = keys.map(packet_under);
    lane.open(packets.iter_mut());
    packets.map(|packet| packet.opened)
}

/// A key that another took the place of is good for a time and not for ever.
#[test]
fn a_lane_gives_an_old_key_up() {
    let began = Instant::now().checked_sub(Duration::from_secs(60)).unwrap();
    let lane = lane(false, Config::default());
    renew(&lane, cipher(8, false), began);
    renew(&lane, cipher(9, false), Instant::now());
    assert_eq!(opened(&lane, [8, 9]), [4, 4]);
    let lane = self::lane(false, Config::default());
    renew(&lane, cipher(8, false), began);
    renew(&lane, cipher(9, false), began + Duration::from_secs(1));
    assert_eq!(opened(&lane, [8, 9]), [0, 4]);
}

/// A peer whose host has not given it the key yet says nothing, as one does
/// that has no streams. So it is asked again soon, and at once if the key is
/// another here.
#[test]
fn a_peer_that_may_get_the_key_yet_is_asked_again_soon() {
    let short = Duration::from_millis(1);
    let links_own = BulkCipher::new(&[7; 64], true);
    let [without, with] = [links_own, cipher(8, true)]
        .map(|cipher| lane_with(true, Config::default(), cipher, short));
    let asks = |lane| open(lane, b"", BulkOptions::new());
    let has_none = |lane| matches!(asks(lane), Poll::Ready(Err(BulkError::Unsupported)));
    for lane in [&without, &with] {
        assert!(asks(lane).is_pending());
        std::thread::sleep(2 * short);
        assert!(has_none(lane));
    }
    std::thread::sleep(Duration::from_millis(1_100));
    assert!(has_none(&without) && asks(&with).is_pending());
    renew(&without, cipher(8, true), Instant::now());
    without.ask_again();
    assert!(asks(&without).is_pending());
}

/// A lane takes a key that comes while it opens packets under the one before.
#[test]
fn a_lane_forgets_no_key_that_came_meanwhile() {
    let lane = lane(false, Config::default());
    let now = Instant::now();
    renew(&lane, cipher(7, false), now);
    renew(&lane, cipher(8, false), now);
    // What the task opens at the moment when the next key comes.
    let mut first = Some(packet_under(8));
    let packets = std::iter::from_fn(|| {
        let next = first.take();
        if next.is_none() {
            renew(&lane, cipher(9, false), now);
        }
        next.map(|packet| &mut *Box::leak(Box::new(packet)))
    });
    lane.open(packets);
    assert_eq!(opened(&lane, [7, 8, 9]), [4, 4, 4]);
}

/// Somebody else than the writer changes the priority, also while a write
/// waits. The handle keeps nothing alive.
#[test]
fn a_priority_changes_while_a_write_waits() {
    let ends = small();
    let lane = &ends[0];
    let writer = BulkWriter::open(Arc::clone(lane), |_| Vec::new(), BulkOptions::new(), None);
    let Poll::Ready(Ok(mut writer)) = poll(writer) else {
        panic!("no stream");
    };
    let handle = writer.priority_handle();
    let mut taken = 0;
    while poll(writer.write(vec![0; 100_000])).is_ready() {
        taken += 1;
        assert!(taken < 1_000, "it never waits");
    }
    let next = || lane.state().session.next_stream().unwrap().0;
    {
        let waker = Waker::from(Arc::new(Somebody));
        let mut waits = std::pin::pin!(writer.write(vec![0; 100_000]));
        let waits = waits.as_mut().poll(&mut Context::from_waker(&waker));
        assert!(waits.is_pending());
        assert_eq!(next(), 2);
        handle.set(0);
        assert_eq!(next(), 0);
    }
    let left = Arc::downgrade(lane);
    drop((writer, ends));
    assert!(left.upgrade().is_none());
    handle.set(1);
}

/// What a stream is called takes memory as well. A peer that opens many whose
/// names nobody has looked at may send no more than any other.
#[test]
fn names_nobody_has_read_hold_the_peer_up() {
    let ends = small();
    let both = [&ends[0], &ends[1]];
    let long = vec![5; 60_000];
    let one_by_one = BulkOptions::new().group(1);
    for _ in 0..10 {
        assert!(open(both[0], &long, one_by_one).is_ready());
    }
    let mut waiting = talk(both);
    let mut names = 0;
    while !waiting.is_empty() {
        // Whole names of 150,000 bytes in all.
        assert!(waiting.len() <= 2, "{} at once", waiting.len());
        for mut stream in waiting {
            assert_eq!(stream.meta(), long);
            stream.take();
            names += 1;
        }
        waiting = talk(both);
    }
    assert_eq!(names, 10);
}

/// Long names that come side by side use up what the peer may send before one
/// of them is whole, and until then nobody can take any. They get through all
/// the same.
#[test]
fn many_long_names_at_once_get_through() {
    let ends = small();
    let both = [&ends[0], &ends[1]];
    for n in 0..10 {
        assert!(open(both[0], &vec![n; 60_000], BulkOptions::new()).is_ready());
    }
    let came = talk(both);
    let names: Vec<u8> = came.iter().map(|s| s.meta()[0]).collect();
    assert_eq!(names, [0, 1, 2, 3, 4, 5, 6, 7, 8, 9]);
}

/// So does the name of a stream behind one that somebody has taken and does
/// not read.
#[test]
fn a_name_gets_past_a_stream_that_lies_unread() {
    let ends = small();
    let both = [&ends[0], &ends[1]];
    let Poll::Ready(Ok(first)) = open(both[0], b"first", BulkOptions::new()) else {
        panic!("not open");
    };
    let mut came = talk(both);
    came[0].take();
    both[0].write(first, vec![0; 500_000]);
    assert!(talk(both).is_empty());
    assert!(open(both[0], b"second", BulkOptions::new()).is_ready());
    let second = talk(both);
    assert_eq!(second.len(), 1);
    assert_eq!(second[0].meta(), b"second");
}

/// What a closed link has brought and nobody has read yet takes memory, and
/// the next link gets that much less. It comes back as it is read or given up.
#[test]
fn what_lies_unread_of_a_closed_link_is_counted() {
    let ends = small();
    let [a, b] = &ends;
    for _ in 0..3 {
        let Poll::Ready(Ok(id)) = open(a, b"", BulkOptions::new()) else {
            panic!("no stream");
        };
        a.write(id, vec![5; 40_000]);
        a.finish(id);
    }
    let mut came = talk([a, b]);
    assert_eq!(came.len(), 3);
    came.iter_mut().for_each(BulkReader::take);
    let promised = b.promised();
    b.close(BulkError::LinkClosed, true);
    let held = b.promised();
    assert!(held >= 120_000 && held < promised, "{held} of {promised}");
    let read = poll(came.remove(0).read_all(usize::MAX));
    assert_eq!(read, Poll::Ready(Ok(Some(vec![5; 40_000]))));
    assert!((80_000..held - 40_000 + 1_000).contains(&b.promised()));
    came.pop();
    assert!((40_000..held - 80_000 + 1_000).contains(&b.promised()));
    came.pop();
    assert_eq!(b.promised(), 0);
}

/// A session that a peer has broken needs no memory either, and forgets who
/// read from it.
#[test]
fn a_broken_session_gives_everything_back() {
    let ends = small();
    let [a, b] = &ends;
    let Poll::Ready(Ok(id)) = open(a, b"", BulkOptions::new()) else {
        panic!("no stream");
    };
    a.write(id, vec![5; 40_000]);
    let mut came = talk([a, b]);
    assert!(b.promised() >= 150_000);
    // Stops a stream that b never opened.
    let broken = vec![0, 0x3f, 0x09, 0x21, 0];
    let now = b.now_us();
    let mut state = b.state();
    state.session.handle(broken, now);
    state.settle(now, true, &mut Happened::default());
    drop(state);
    assert_eq!(b.promised(), 0);
    // What the reader had with the name, and no more.
    let first = poll(came[0].chunk());
    assert!(matches!(first, Poll::Ready(Ok(Some(chunk))) if chunk.len() < MDU));
    let read = poll(came[0].chunk());
    assert!(matches!(read, Poll::Ready(Err(BulkError::Failed(_)))));
    assert_eq!(b.readers(), 0);
}

/// Who waits for a stream to open is told when his time is over, by the
/// lane's task, and not that the peer takes no streams.
#[test]
fn a_stream_that_cannot_open_in_time_is_late() {
    let lane = lane(true, Config::default());
    let time = Duration::from_secs(2);
    let started = lane.now_us();
    // Nobody hands anything over.
    assert!(open(&lane, b"", BulkOptions::new()).is_pending());
    let answer = lane.state().openers_deadline().unwrap();
    assert!(open(&lane, b"", BulkOptions::new().within(time)).is_pending());
    let deadline = lane.state().openers_deadline().unwrap();
    let after = u128::from(deadline - started);
    assert!(answer > deadline && after >= time.as_micros(), "{after}");
    let mut happened = Happened::default();
    let mut state = lane.state();
    state.settle(deadline - 1, true, &mut happened);
    assert!(happened.wakers.is_empty());
    state.settle(deadline, true, &mut happened);
    assert_eq!(happened.wakers.len(), 1, "only the one whose time is over");
    assert_eq!(state.openers_deadline(), Some(answer));
    drop(state);
    let none = BulkOptions::new().within(Duration::ZERO);
    assert_eq!(open(&lane, b"", none), Poll::Ready(Err(BulkError::Late)));
}

/// A task that panics takes nobody with it: whoever waits for one of its
/// streams, or asks for one later, gets an error.
#[test]
fn a_panic_leaves_nobody_waiting() {
    let ends = [
        lane(true, Config::default()),
        lane(false, Config::default()),
    ];
    assert!(open(&ends[0], b"", BulkOptions::new()).is_pending());
    talk([&ends[0], &ends[1]]);
    // One whose task merely ends goes on when the node does.
    drop(Served(Arc::clone(&ends[0])));
    let answer = open(&ends[0], b"", BulkOptions::new());
    assert!(matches!(answer, Poll::Ready(Ok(_))), "{answer:?}");
    let panicked = catch_unwind(AssertUnwindSafe(|| {
        let _served = Served(Arc::clone(&ends[0]));
        std::panic::resume_unwind(Box::new("made up"));
    }));
    assert!(panicked.is_err());
    let answer = open(&ends[0], b"", BulkOptions::new());
    let failed = matches!(answer, Poll::Ready(Err(BulkError::Failed(_))));
    assert!(failed, "{answer:?}");
}
