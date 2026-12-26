//! Two lanes whose tasks are the test: it hands their packets over.

use std::future::Future;
use std::panic::{catch_unwind, AssertUnwindSafe};
use std::sync::{Arc, Mutex};
use std::task::{Context, Poll, Wake, Waker};
use std::time::{Duration, Instant};

use leviculum_core::bulk::{Config, Session};
use leviculum_core::crypto::TokenCipher;
use leviculum_core::node::{BulkLane, BulkRoute, NodeCoreBuilder};
use leviculum_core::LinkId;

use super::hub::{Hub, Share};
use super::lane::{Happened, Lane};
use super::stream::{BulkReader, BulkWriter};
use super::task::Served;
use super::{BulkError, BulkOptions};
use crate::clock::SystemClock;
use crate::egress::EgressScheduler;
use crate::storage::Storage;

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
    let link = BulkLane {
        link_id: LinkId::new([1; 16]),
        wire_id: LinkId::new([1; 16]),
        is_initiator: first,
        rtt_us: Some(1000),
        cipher: TokenCipher::new(&[7; 64]),
    };
    let route = BulkRoute {
        interface: None,
        mdu: MDU,
        masked: false,
    };
    let session = Session::new(first, config, MDU, 1 + u64::from(first));
    let answer = Duration::from_secs(4);
    let share = Share::alone(session.promised());
    Arc::new(Lane::new(1, link, route, session, share, answer))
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
        let writer = BulkWriter::open(Arc::clone(lane), meta, options, by).await?;
        // The test looks at streams, not at their writers.
        let id = writer.id();
        std::mem::forget(writer);
        Ok(id)
    })
}

/// Two lanes that hold 150,000 bytes unread each, and have met.
fn small() -> [Arc<Lane>; 2] {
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
