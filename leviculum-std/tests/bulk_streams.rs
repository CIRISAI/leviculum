//! Bulk streams between real nodes over real sockets (+ciris).
//!
//! How a session behaves on a bad path is tested in the core, against a
//! simulated one. Here it is about the host around it: that the bytes come
//! through on every kind of path a link takes, what an application is told,
//! and what is left when a link, a node or a path goes away.

use std::net::SocketAddr;
use std::pin::pin;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use leviculum_std::bulk::{
    BulkError, BulkIncoming, BulkKey, BulkOptions, BulkReader, BulkStats, BULK_META_MAX,
};
use leviculum_std::driver::{ReticulumNode, ReticulumNodeBuilder};
use leviculum_std::LinkId;
use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::UdpSocket;

#[path = "support/port_alloc.rs"]
#[allow(dead_code)]
mod port_alloc;

#[path = "support/ports.rs"]
#[allow(dead_code)]
mod ports;

#[path = "support/pairs.rs"]
#[allow(dead_code)]
mod pairs;

use pairs::{Pair, Path, Star};

const LIMIT: Duration = Duration::from_secs(60);

/// Of the many streams, per end: written, delivered, read.
static PROGRESS: [std::sync::atomic::AtomicUsize; 6] =
    [const { std::sync::atomic::AtomicUsize::new(0) }; 6];

/// Bytes that no shifted, repeated or missing piece of themselves equals.
fn bytes(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    let mut out = Vec::with_capacity(len + 8);
    while out.len() < len {
        state ^= state << 13;
        state ^= state >> 7;
        state ^= state << 17;
        out.extend_from_slice(&state.to_le_bytes());
    }
    out.truncate(len);
    out
}

async fn within<T>(what: &str, work: impl std::future::Future<Output = T>) -> T {
    tokio::time::timeout(LIMIT, work)
        .await
        .unwrap_or_else(|_| panic!("{what}: not done after {LIMIT:?}"))
}

async fn whole(stream: BulkReader) -> Vec<u8> {
    let all = stream.read_all(usize::MAX).await;
    all.expect("the whole stream").expect("no limit")
}

/// Send `len` bytes over `link` each `every`, `count` times, as a call does its
/// pictures. Says how long each took from its time until it was there whole.
async fn pictures(
    (node, link): (&ReticulumNode, &LinkId),
    mut incoming: BulkIncoming,
    (len, every, count): (usize, Duration, u32),
) -> Vec<Duration> {
    let start = Instant::now();
    let send = async {
        let options = BulkOptions::new().priority(1).group(1);
        let all = (0..count).map(|n| async move {
            tokio::time::sleep_until((start + every * n).into()).await;
            let meta = n.to_be_bytes();
            let mut stream = node.open_bulk_with(link, &meta, options).await?;
            stream.write(vec![1; len]).await?;
            stream.finish().await
        });
        futures::future::try_join_all(all).await.unwrap();
    };
    let take = async {
        let mut took = vec![Duration::MAX; count as usize];
        for _ in 0..count {
            let stream = incoming.next().await.unwrap();
            let n = u32::from_be_bytes(stream.meta().try_into().unwrap());
            assert_eq!(whole(stream).await.len(), len);
            took[n as usize] = start.elapsed() - every * n;
        }
        took
    };
    within("the pictures", async { tokio::join!(send, take) })
        .await
        .1
}

async fn a_file_crosses(path: Path, len: usize) {
    let pair = Pair::new(path).await;
    let mut incoming = pair.a.node.bulk_incoming();
    let file = bytes(len, 7);
    let send = async {
        let node = &pair.b.node;
        let mut stream = node.open_bulk(&pair.link, b"holiday.mov").await?;
        assert_eq!(stream.link_id(), pair.link);
        for piece in file.chunks(700_000) {
            stream.write(piece.to_vec()).await?;
        }
        stream.finish().await
    };
    let take = async {
        let stream = incoming.next().await.expect("a stream");
        assert_eq!(stream.meta(), b"holiday.mov");
        assert_eq!(stream.link_id(), pair.link);
        whole(stream).await
    };
    let done = tokio::time::timeout(LIMIT / 2, async { tokio::join!(send, take) }).await;
    let stats = [&pair.a, &pair.b].map(|end| end.node.bulk_stats(&pair.link));
    let (sent, got) = done.unwrap_or_else(|_| panic!("not done: {stats:?}"));
    assert_eq!(sent, Ok(()));
    assert!(got == file, "the bytes differ");
    let delivered = stats[1].unwrap().delivered_bytes;
    assert!(delivered as usize > file.len(), "{stats:?}");
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_tcp() {
    a_file_crosses(Path::Tcp, 6_000_001).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_an_interface_with_an_access_code() {
    // Every packet is signed and checked by the node, which an unoptimised
    // build on a busy machine does a few times a second.
    a_file_crosses(Path::Coded, 1_000_001).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_a_websocket() {
    a_file_crosses(Path::WebSocket, 6_000_001).await;
}

/// Its packets fill the interface's MTU, and the access code comes on top.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_a_websocket_with_an_access_code() {
    a_file_crosses(Path::CodedWebSocket, 1_000_001).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_a_relay() {
    a_file_crosses(Path::Relayed, 6_000_001).await;
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_crosses_a_direct_path() {
    a_file_crosses(Path::Direct, 6_000_001).await;
}

/// What is urgent waits for all of the packet before it. So none is larger than
/// what an uplink takes in a moment, once the node was told how much that is.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_packet_is_no_larger_than_the_uplink_likes() {
    let pair = Pair::new(Path::Tcp).await;
    let node = &pair.a.node;
    let mut incoming = pair.b.node.bulk_incoming();
    let mut sizes = vec![];
    for rate in [None, Some(20_000_000), None] {
        node.set_egress_rate(rate);
        let before = node.bulk_stats(&pair.link).unwrap_or_default();
        let send = async {
            let mut stream = node.open_bulk(&pair.link, b"").await?;
            stream.write(vec![1; 1_000_000]).await?;
            stream.finish().await
        };
        let take = async { whole(incoming.next().await.unwrap()).await.len() };
        let done = within("a file", async { tokio::join!(send, take) }).await;
        assert_eq!(done, (Ok(()), 1_000_000));
        let now = node.bulk_stats(&pair.link).unwrap();
        let packets = now.sent_packets - before.sent_packets;
        sizes.push((now.sent_bytes - before.sent_bytes) / packets);
    }
    // 2.5 ms of it are 6,250 bytes.
    assert!((5_000..=6_250).contains(&sizes[1]), "{sizes:?}");
    assert!(sizes[0] > 7_000 && sizes[2] > 10_000, "{sizes:?}");
}

/// A stream has one number, which both ends know and no other stream of the link
/// has, and what it begins with can name it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_has_one_number_at_both_ends() {
    let pair = Pair::new(Path::Tcp).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    let mut incoming = [a.bulk_incoming(), b.bulk_incoming()];
    let mut numbers = std::collections::BTreeSet::new();
    for _ in 0..3 {
        for (from, taker) in [(a, 1), (b, 0)] {
            let named = |id: u64| id.to_be_bytes().to_vec();
            let stream = from.open_bulk_numbered(link, BulkOptions::new(), named);
            let stream = within("open", stream).await.expect("open");
            let came = within("next", incoming[taker].next()).await.unwrap();
            assert_eq!(came.id(), stream.id());
            assert_eq!(came.meta(), came.id().to_be_bytes());
            assert!(numbers.insert(came.id()), "twice: {}", came.id());
            stream.finish().await.expect("finish");
        }
    }
    // One whose name is too long is given up.
    let long = |_| vec![0; BULK_META_MAX + 1];
    let opened = b.open_bulk_numbered(link, BulkOptions::new(), long).await;
    assert_eq!(opened.err(), Some(BulkError::MetaTooLong));
    let after = b.open_bulk(link, b"after").await.expect("open");
    let came = within("next", incoming[0].next()).await.unwrap();
    assert_eq!((came.meta(), came.id()), (&b"after"[..], after.id()));
}

/// Hosts that need a key of their own for every stream: without one there are
/// none, neither from here nor from the peer, and with the same one at both
/// ends they are as fast and whole as any.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_go_under_a_key_of_the_hosts() {
    let pair = Pair::with(Path::Tcp, |builder| builder.bulk_needs_key()).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    let mut incoming = a.bulk_incoming();
    let none = b.open_bulk(link, b"").await.err();
    assert_eq!(none, Some(BulkError::NoKey));

    // One end has a key, and the other none, then another one.
    b.set_bulk_key(link, &BulkKey::new([7; 32])).unwrap();
    let soon = BulkOptions::new().within(Duration::from_millis(700));
    assert_eq!(
        b.open_bulk_with(link, b"", soon).await.err(),
        Some(BulkError::Late)
    );
    assert!(a.bulk_stats(link).is_none(), "nobody has a key here");
    a.set_bulk_key(link, &BulkKey::new([8; 32])).unwrap();
    assert_eq!(
        b.open_bulk_with(link, b"", soon).await.err(),
        Some(BulkError::Late)
    );
    assert!(a.bulk_stats(link).is_none(), "it is another key");

    a.set_bulk_key(link, &BulkKey::new([7; 32])).unwrap();
    let file = bytes(3_000_000, 9);
    let send = async {
        let mut stream = b.open_bulk(link, b"sealed").await?;
        stream.write(file.clone()).await?;
        stream.finish().await
    };
    let take = async { whole(incoming.next().await.expect("a stream")).await };
    let (sent, got) = within("the file", async { tokio::join!(send, take) }).await;
    assert_eq!(sent, Ok(()));
    assert!(got == file, "the bytes differ");

    let gone = LinkId::new([9; 16]);
    let answer = a.set_bulk_key(&gone, &BulkKey::new([7; 32]));
    assert_eq!(answer, Err(BulkError::NoLink));
}

/// The first key of the hosts holds from the moment on that it is given, both
/// ways: what runs on the link stops until the other end has the key too, and
/// then goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn the_first_key_holds_at_once_for_what_runs() {
    let pair = Pair::new(Path::Tcp).await;
    let ends = [&pair.a.node, &pair.b.node];
    let link = &pair.link;
    let mut incoming = ends.map(|end| end.bulk_incoming());
    let mut streams = Vec::new();
    for (from, to) in [(0, 1), (1, 0)] {
        let mut stream = within("open", ends[from].open_bulk(link, b""))
            .await
            .unwrap();
        stream.write(vec![1; 1_000]).await.unwrap();
        let mut taken = within("next", incoming[to].next()).await.unwrap();
        let first = within("the first", taken.chunk()).await.unwrap().unwrap();
        assert!(first.iter().all(|byte| *byte == 1));
        streams.push((stream, taken, 1_000 - first.len()));
    }

    let key = BulkKey::new([7; 32]);
    ends[1].set_bulk_key(link, &key).unwrap();
    for (stream, taken, left) in &mut streams {
        stream.write(vec![2; 1_000]).await.unwrap();
        let more = async {
            while let Some(chunk) = taken.chunk().await.unwrap() {
                *left = left.saturating_sub(chunk.len());
                assert!(chunk.iter().all(|byte| *byte == 1), "under the link's key");
            }
        };
        let ended = tokio::time::timeout(Duration::from_millis(1_500), more).await;
        assert!(ended.is_err() && *left == 0);
    }
    ends[0].set_bulk_key(link, &key).unwrap();
    for (stream, mut taken, _) in streams {
        let take = async {
            let mut got = 0;
            while let Some(chunk) = taken.chunk().await.unwrap() {
                assert!(chunk.iter().all(|byte| *byte == 2));
                got += chunk.len();
            }
            got
        };
        let (sent, got) = within("the rest", async { tokio::join!(stream.finish(), take) }).await;
        assert_eq!((sent, got), (Ok(()), 1_000));
    }
}

/// The keys change while a file is on its way, one end some time after the
/// other, and nothing is lost on that account.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_key_can_change_while_a_file_is_on_its_way() {
    let pair = Pair::new(Path::Tcp).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    for end in [a, b] {
        end.set_bulk_key(link, &BulkKey::new([9; 32])).unwrap();
    }
    let mut incoming = a.bulk_incoming();
    let mut stream = within("open", b.open_bulk(link, b"")).await.unwrap();
    let mut taken = within("next", incoming.next()).await.unwrap();
    let piece = bytes(100_000, 3);
    let send = async {
        for round in 0..3 {
            let (first, second) = if round == 1 { (a, b) } else { (b, a) };
            let key = BulkKey::new([round; 32]);
            first.set_bulk_key(link, &key).unwrap();
            for step in 0..20 {
                if step == 10 {
                    second.set_bulk_key(link, &key).unwrap();
                }
                stream.write(piece.clone()).await.unwrap();
                tokio::time::sleep(Duration::from_millis(20)).await;
            }
        }
        stream.finish().await
    };
    let take = async {
        let mut got = 0;
        while let Some(chunk) = taken.chunk().await.unwrap() {
            for byte in chunk.iter() {
                assert_eq!(*byte, piece[got % piece.len()]);
                got += 1;
            }
        }
        got
    };
    let (sent, got) = within("the file", async { tokio::join!(send, take) }).await;
    assert_eq!((sent, got), (Ok(()), 60 * piece.len()));
    let stats = b.bulk_stats(link).unwrap();
    assert_eq!(stats.lost_bytes, 0, "{stats:?}");
}

/// Whoever passes a link's packets on knows its id. That is not enough to begin
/// a session on it, which takes memory: only the peer can.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stranger_begins_no_session() {
    let (pair, stranger) = Pair::with_someone_between().await;
    let mut incoming = pair.a.node.bulk_incoming();
    for seed in 0..5 {
        let mut packet = vec![0x0c, 0];
        packet.extend(pair.link.as_bytes());
        packet.push(0xf1);
        packet.extend(bytes(80, seed));
        let mut framed = Vec::new();
        leviculum_core::framing::hdlc::frame(&packet, &mut framed);
        stranger.send(framed).expect("somebody on the way");
    }
    tokio::time::sleep(Duration::from_millis(500)).await;
    assert_eq!(pair.a.node.bulk_stats(&pair.link), None);

    let mut stream = pair.b.node.open_bulk(&pair.link, b"").await.expect("open");
    stream.write(vec![7; 1000]).await.expect("write");
    let send = stream.finish();
    let take = async { whole(incoming.next().await.expect("a stream")).await };
    let (sent, got) = within("a stream", async { tokio::join!(send, take) }).await;
    assert_eq!((sent, got.len()), (Ok(()), 1000));
    assert!(pair.a.node.bulk_stats(&pair.link).is_some());
}

/// Both ends, more streams than are open at a time, and every size a packet
/// boundary could trip over.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_streams_run_side_by_side_both_ways() {
    let pair = Pair::new(Path::Tcp).await;
    let sizes = [0, 1, 1000, 1332, 1333, 16_000, 65_535, 65_536, 300_000];
    const STREAMS: usize = 150;
    let end = |own: usize| {
        let (node, link) = ([&pair.a.node, &pair.b.node][own], pair.link);
        let mut incoming = node.bulk_incoming();
        let size = move |n: usize| sizes[n % sizes.len()];
        let send = async move {
            let all = (0..STREAMS).map(|n| async move {
                let meta = [&n.to_be_bytes()[..], &vec![own as u8; n * 7]].concat();
                let priority = (n % 4) as u8;
                let stream = node.open_bulk_with_priority(&link, &meta, priority);
                let mut stream = stream.await.expect("open");
                let data = bytes(size(n), (n * 2 + own) as u64);
                stream.write(data).await.expect("write");
                PROGRESS[own].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
                stream.finish().await.expect("finish");
                PROGRESS[own + 2].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            });
            futures::future::join_all(all).await;
        };
        let take = async move {
            let mut seen = std::collections::BTreeSet::new();
            while seen.len() < STREAMS {
                let stream = incoming.next().await.expect("a stream");
                let (n, rest) = stream.meta().split_first_chunk::<8>().unwrap();
                let n = usize::from_be_bytes(*n);
                assert_eq!(rest, vec![(own ^ 1) as u8; n * 7]);
                let data = bytes(size(n), (n * 2 + (own ^ 1)) as u64);
                assert!(whole(stream).await == data, "stream {n}");
                assert!(seen.insert(n), "stream {n} came twice");
                PROGRESS[own + 4].fetch_add(1, std::sync::atomic::Ordering::Relaxed);
            }
        };
        async move { tokio::join!(send, take) }
    };
    let done = tokio::time::timeout(LIMIT, async { tokio::join!(end(0), end(1)) }).await;
    let stats = [&pair.a, &pair.b].map(|end| end.node.bulk_stats(&pair.link));
    assert!(done.is_ok(), "not done: {:?} {stats:#?}", PROGRESS);
}

/// A peer that takes no streams stays silent, and that is found out once,
/// not for every file. When it does speak, the link takes streams.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_peer_without_bulk_streams_is_reported() {
    let pair = Pair::new(Path::Tcp).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    let at = Instant::now();
    let soon = BulkOptions::new().within(Duration::from_millis(200));
    let error = within("one in a hurry", b.open_bulk_with(link, b"", soon))
        .await
        .err();
    assert_eq!(error, Some(BulkError::Late));
    let took = at.elapsed();
    assert!(
        took >= Duration::from_millis(200) && took < Duration::from_secs(2),
        "{took:?}"
    );
    let at = Instant::now();
    let error = within("the first", b.open_bulk(link, b"")).await.err();
    assert_eq!(error, Some(BulkError::Unsupported));
    let took = at.elapsed();
    assert!(
        took >= Duration::from_secs(3) && took < Duration::from_secs(12),
        "{took:?}"
    );
    let at = Instant::now();
    let error = b.open_bulk(link, b"").await.err();
    assert_eq!(error, Some(BulkError::Unsupported));
    assert!(at.elapsed() < Duration::from_secs(2));

    let mut incoming = b.bulk_incoming();
    let (sent, got) = within("the other way", async {
        tokio::join!(
            async { a.open_bulk(link, b"hello").await?.finish().await },
            async { whole(incoming.next().await.unwrap()).await }
        )
    })
    .await;
    assert_eq!((sent, got), (Ok(()), Vec::new()));
    // Now it is known, and says so itself: it takes none.
    let mut stream = within("again", b.open_bulk(link, b"")).await.unwrap();
    let refused = within("the refusal", async {
        loop {
            if let Err(e) = stream.write(vec![0; 100_000]).await {
                return e;
            }
        }
    })
    .await;
    assert_eq!(refused, BulkError::Refused);
}

#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn each_end_learns_how_the_other_ended_a_stream() {
    let pair = Pair::new(Path::Tcp).await;
    let (b, link) = (&pair.b.node, &pair.link);
    let mut incoming = pair.a.node.bulk_incoming();

    // The writer gives up.
    for code in [Some(42), None] {
        let mut stream = within("open", b.open_bulk(link, b"x")).await.unwrap();
        stream.write(bytes(1000, 1)).await.unwrap();
        let mut taken = within("next", incoming.next()).await.unwrap();
        assert!(within("a chunk", taken.chunk()).await.unwrap().is_some());
        match code {
            Some(code) => stream.reset(code),
            None => drop(stream),
        }
        let error = within("the news", taken.chunk()).await.err();
        assert_eq!(error, Some(BulkError::Reset(code.unwrap_or(0))));
        assert_eq!(taken.chunk().await.unwrap(), None, "and nothing after it");
    }

    // It gives up after all: the end was handed over, and it takes too long.
    let mut stream = within("open", b.open_bulk(link, b"late")).await.unwrap();
    stream.write(vec![0; 64 << 20]).await.unwrap();
    let whole = tokio::time::timeout(Duration::from_millis(300), stream.shutdown());
    assert!(whole.await.is_err(), "nobody reads it");
    let mut taken = within("next", incoming.next()).await.unwrap();
    stream.reset(44);
    let error = within("the news", async {
        loop {
            match taken.chunk().await {
                Ok(Some(_)) => {}
                other => return other.err(),
            }
        }
    });
    assert_eq!(error.await, Some(BulkError::Reset(44)));

    // The reader wants no more.
    for code in [Some(43), None] {
        let mut stream = within("open", b.open_bulk(link, b"y")).await.unwrap();
        stream.write(bytes(1000, 1)).await.unwrap();
        let taken = within("next", incoming.next()).await.unwrap();
        match code {
            Some(code) => taken.stop(code),
            None => drop(taken),
        }
        let error = within("the news", stream.finish()).await.err();
        // A stream that ended before the news came had arrived.
        assert!(
            [Some(BulkError::Stopped(code.unwrap_or(0))), None].contains(&error),
            "{error:?}"
        );
    }

    // More than the reader asked for.
    let mut stream = within("open", b.open_bulk(link, b"z")).await.unwrap();
    stream.write(bytes(2_000_000, 1)).await.unwrap();
    let taken = within("next", incoming.next()).await.unwrap();
    let all = within("too much", taken.read_all(1_000_000)).await;
    assert_eq!(all, Ok(None));

    // Nobody takes streams any more.
    drop(incoming);
    let mut stream = within("open", b.open_bulk(link, b"w")).await.unwrap();
    let refused = within("the refusal", async {
        loop {
            if let Err(e) = stream.write(vec![0; 100_000]).await {
                return e;
            }
        }
    })
    .await;
    assert_eq!(refused, BulkError::Refused);

    let long = vec![0; BULK_META_MAX + 1];
    let error = b.open_bulk(link, &long).await.err();
    assert_eq!(error, Some(BulkError::MetaTooLong));
    let mut incoming = pair.a.node.bulk_incoming();
    let stream = within("open", b.open_bulk(link, &long[1..])).await.unwrap();
    let taken = within("next", incoming.next()).await.unwrap();
    assert_eq!(taken.meta().len(), BULK_META_MAX);
    drop((stream, taken));
}

/// A reader that is behind holds up its own stream after a bounded amount,
/// and no other.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_slow_reader_holds_up_only_its_own_stream() {
    let pair = Pair::new(Path::Tcp).await;
    let (b, link) = (&pair.b.node, &pair.link);
    let mut incoming = pair.a.node.bulk_incoming();
    let mut stuck = within("open", b.open_bulk(link, b"stuck")).await.unwrap();
    let unread = within("next", incoming.next()).await.unwrap();
    let data = bytes(100_000, 3);
    let mut written = 0;
    // As long as it is taken at once.
    while let Ok(sent) =
        tokio::time::timeout(Duration::from_millis(500), stuck.write(data.clone())).await
    {
        sent.unwrap();
        written += 1;
        assert!(written < 1000, "100 MB for a reader that reads nothing");
    }

    let other = bytes(20_000_000, 4);
    let send = async {
        let mut stream = b.open_bulk(link, b"other").await?;
        stream.write(other.clone()).await?;
        stream.finish().await
    };
    let take = async { whole(incoming.next().await.unwrap()).await };
    let (sent, got) = within("the other", async { tokio::join!(send, take) }).await;
    assert_eq!(sent, Ok(()));
    assert!(got == other);

    let (sent, got) = within("the rest", async {
        tokio::join!(stuck.finish(), whole(unread))
    })
    .await;
    assert_eq!(sent, Ok(()));
    assert!(got == data.repeat(written));
}

/// A stream that is worth something for a while only: when its time is over
/// both ends hear so, and the link goes on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn both_ends_learn_that_a_stream_is_late() {
    let pair = Pair::new(Path::Tcp).await;
    let (b, link) = (&pair.b.node, &pair.link);
    let mut incoming = pair.a.node.bulk_incoming();
    let mut first = within("open", b.open_bulk(link, b"")).await.unwrap();
    let at = Instant::now();
    let time = Duration::from_millis(700);
    let options = BulkOptions::new().within(time);
    let mut late = within("open", b.open_bulk_with(link, b"late", options))
        .await
        .unwrap();
    within("the first", incoming.next()).await.unwrap();
    let mut taken = within("next", incoming.next()).await.unwrap();
    assert_eq!(taken.meta(), b"late");
    // Nobody reads it, so it cannot get through.
    let error = within("the writer", async {
        loop {
            if let Err(e) = late.write(vec![0; 1_000_000]).await {
                return e;
            }
        }
    })
    .await;
    assert_eq!(error, BulkError::Late);
    let took = at.elapsed();
    assert!(took >= time && took < 3 * time, "{took:?}");
    let error = within("the reader", async {
        loop {
            match taken.chunk().await {
                Ok(Some(_)) => {}
                other => return other.err(),
            }
        }
    })
    .await;
    assert_eq!(error, Some(BulkError::Late));
    assert_eq!(late.finish().await, Err(BulkError::Late));
    // The first one's reader is gone. A new one has all the time it needs.
    first.write(vec![0; 10]).await.ok();
    let sent = async {
        let mut stream = b.open_bulk(link, b"next").await?;
        stream.write(bytes(3_000_000, 1)).await?;
        stream.finish().await
    };
    let (sent, got) = within("the next", async {
        tokio::join!(sent, async { whole(incoming.next().await.unwrap()).await })
    })
    .await;
    assert_eq!(sent, Ok(()));
    assert!(got == bytes(3_000_000, 1));
}

/// Two of the same priority take turns, until one of them gets another.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_can_change_its_place_in_line() {
    let pair = Pair::new(Path::Tcp).await;
    let (b, link) = (&pair.b.node, &pair.link);
    let mut incoming = pair.a.node.bulk_incoming();
    let mut writers = Vec::new();
    for name in [b"a", b"b"] {
        writers.push(within("open", b.open_bulk(link, name)).await.unwrap());
    }
    writers[0].set_priority(3);
    const LEN: usize = 20_000_000;
    let sending = writers.into_iter().map(|mut stream| async move {
        stream.write(vec![1; LEN]).await?;
        stream.finish().await
    });
    let sending = tokio::spawn(futures::future::join_all(sending));
    let read = [const { std::sync::atomic::AtomicUsize::new(0) }; 2];
    let mut readers = Vec::new();
    for _ in 0..2 {
        readers.push(within("next", incoming.next()).await.unwrap());
    }
    let reading = readers.into_iter().map(|mut stream| {
        let read = &read;
        async move {
            let own = usize::from(stream.meta() == b"b");
            while let Some(chunk) = stream.chunk().await.unwrap() {
                read[own].fetch_add(chunk.len(), std::sync::atomic::Ordering::Relaxed);
            }
            let other = read[own ^ 1].load(std::sync::atomic::Ordering::Relaxed);
            (own, other)
        }
    });
    let read = within("both", futures::future::join_all(reading)).await;
    for sent in within("the writers", sending).await.unwrap() {
        assert_eq!(sent, Ok(()));
    }
    let (_, of_a) = read.into_iter().find(|(own, _)| *own == 1).unwrap();
    assert!(
        of_a < LEN / 2,
        "{of_a} bytes of the last when the first is through"
    );
}

/// Stands on the way from the node at `own` to the one at `other`, and passes on
/// what both send, after 15 ms. What `own` sends goes through a line that takes
/// `rate` bits a second, `free` says when it has nothing more to do, and there may
/// be more ways that go through the same.
async fn a_slow_line(
    own: SocketAddr,
    other: SocketAddr,
    rate: u64,
    free: Arc<Mutex<Instant>>,
) -> SocketAddr {
    const WAY: Duration = Duration::from_millis(15);
    let socket = Arc::new(UdpSocket::bind("127.0.0.1:0").await.expect("bind"));
    let at = socket.local_addr().unwrap();
    let goes_to = |to: SocketAddr| {
        let socket = Arc::clone(&socket);
        let (tx, mut rx) = tokio::sync::mpsc::unbounded_channel::<(Instant, Vec<u8>)>();
        tokio::spawn(async move {
            while let Some((when, packet)) = rx.recv().await {
                tokio::time::sleep_until(when.into()).await;
                let _ = socket.send_to(&packet, to).await;
            }
        });
        tx
    };
    let (there, back) = (goes_to(other), goes_to(own));
    tokio::spawn(async move {
        let mut packet = [0; 2_048];
        loop {
            let Ok((len, from)) = socket.recv_from(&mut packet).await else {
                tokio::task::yield_now().await;
                continue;
            };
            let now = Instant::now();
            let (way, through) = match from == own {
                true => {
                    let mut free = free.lock().unwrap();
                    let takes = Duration::from_nanos(len as u64 * 8 * 1_000_000_000 / rate);
                    *free = now.max(*free) + takes;
                    (&there, *free)
                }
                false => (&back, now),
            };
            if way.send((through + WAY, packet[..len].to_vec())).is_err() {
                return;
            }
        }
    });
    at
}

/// A node that is asked to finds out how much its line takes when it sends files
/// to several others, and sends a little less than that from then on.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_finds_out_what_its_uplink_takes() {
    const RATE: u64 = 8_000_000;
    let end = || ReticulumNodeBuilder::new().enable_transport(false);
    let free = Arc::new(Mutex::new(Instant::now()));
    let mut middle = end();
    let mut nodes = Vec::new();
    for _ in 0..3 {
        // port-handoff: whoever stands between has to know both.
        let port = || port_alloc::try_free_udp_port().expect("a free UDP port");
        let [own, other] = [(); 2].map(|()| SocketAddr::from(([127, 0, 0, 1], port())));
        let line = a_slow_line(own, other, RATE, Arc::clone(&free)).await;
        middle = middle.add_udp_interface(own, line);
        nodes.push(pairs::start(end().add_udp_interface(other, line)).await);
    }
    let mut middle = pairs::start(middle).await;
    let mut links = Vec::new();
    for node in &nodes {
        links.push(*pairs::join(node, &mut middle).await.0.link_id());
    }
    let node = &middle.node;
    assert_eq!(node.egress_rate(), None);
    node.find_egress_rate(true);
    let send = links.iter().map(|link| async move {
        let mut file = node.open_bulk(link, b"").await.expect("open");
        while file.write(vec![7; 20_000]).await.is_ok() {}
    });
    let take = nodes.iter().map(|other| async {
        let mut file = other.node.bulk_incoming().next().await.unwrap();
        while file.chunk().await.unwrap().is_some() {}
    });
    let found = async {
        let is_found = |rate: u64| (RATE * 7 / 10..RATE).contains(&rate);
        while !node.egress_rate().is_some_and(is_found) {
            tokio::time::sleep(Duration::from_millis(20)).await;
        }
    };
    let files = futures::future::join(
        futures::future::join_all(send),
        futures::future::join_all(take),
    );
    within(
        "the rate",
        futures::future::select(pin!(found), pin!(files)),
    )
    .await;
    node.find_egress_rate(false);
    assert_eq!(node.egress_rate(), None);
}

/// A node sends one peer a file and another peer pictures. They share its
/// uplink, and the pictures get what they need of it.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_file_to_one_peer_makes_room_for_pictures_to_another() {
    let star = Star::new(2).await;
    let node = &star.middle.node;
    // Pictures take 12 Mbit/s of it.
    node.set_egress_rate(Some(20_000_000));
    let link = |n: usize| *star.others[n].1.link_id();
    let mut files = star.others[0].0.node.bulk_incoming();
    let incoming = star.others[1].0.node.bulk_incoming();

    let file = async {
        let options = BulkOptions::new().priority(3);
        let mut stream = node.open_bulk_with(&link(0), b"", options).await.unwrap();
        loop {
            stream.write(vec![7; 100_000]).await.unwrap();
        }
    };
    let take_file = async {
        let mut stream = files.next().await.unwrap();
        while stream.chunk().await.unwrap().is_some() {}
    };
    let start = Instant::now();
    let (link_1, kind) = (link(1), (50_000, Duration::from_millis(33), 180));
    let mut last = tokio::select! {
        took = pictures((node, &link_1), incoming, kind) => took[90..].to_vec(),
        _ = async { tokio::join!(file, take_file) } => unreachable!(),
    };
    last.sort();
    let sent = node.bulk_stats(&link(0)).unwrap();
    println!(
        "pictures after {:?} at the most, {:?} in the middle; the file: {sent:?}",
        last.last(),
        last[last.len() / 2]
    );
    assert!(
        last[last.len() / 2] < Duration::from_millis(120),
        "{last:?}"
    );
    // And the file gets what they leave.
    let rate = sent.delivered_bytes as f64 * 8.0 / start.elapsed().as_secs_f64();
    assert!(rate > 3e6, "{rate} bit/s");
}

/// A call that needs half of the rate gets it, however late the machine's timer
/// wakes the node: on Windows by up to 16 ms, in which a good part of a picture
/// would leave.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn pictures_come_in_time_at_a_set_rate() {
    let pair = Pair::new(Path::Tcp).await;
    let (node, incoming) = (&pair.a.node, pair.b.node.bulk_incoming());
    node.set_egress_rate(Some(8_000_000));
    let kind = (20_000, Duration::from_millis(40), 75);
    let mut took = pictures((node, &pair.link), incoming, kind).await;
    took.sort();
    let [middle, longest] = [took.len() / 2, took.len() - 1].map(|at| took[at]);
    println!("pictures after {middle:?} in the middle, {longest:?} at the most");
    // The rate lets one through in 20 ms.
    assert!(middle > Duration::from_millis(15), "no rate: {took:?}");
    assert!(middle < Duration::from_millis(80), "{took:?}");
}

/// A file keeps the queue of a slow uplink full. A link that has something to send
/// now and then gets its turn all the same, each time at once: not only when its
/// session wakes for its report, once a second.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_link_that_was_idle_gets_its_turn_beside_a_file() {
    let star = Star::new(2).await;
    let node = &star.middle.node;
    node.set_egress_rate(Some(4_000_000));
    let link = |n: usize| *star.others[n].1.link_id();
    let mut files = star.others[0].0.node.bulk_incoming();
    let mut words = star.others[1].0.node.bulk_incoming();
    let file = async {
        let mut stream = node.open_bulk(&link(0), b"").await.unwrap();
        loop {
            stream.write(vec![7; 100_000]).await.unwrap();
        }
    };
    let take_file = async {
        let mut stream = files.next().await.unwrap();
        while stream.chunk().await.unwrap().is_some() {}
    };
    let word = async {
        let mut took = vec![];
        for n in 0..11 {
            tokio::time::sleep(Duration::from_millis(20)).await;
            let began = Instant::now();
            let send = async {
                let mut stream = node.open_bulk(&link(1), b"").await?;
                stream.write(vec![n; 5_000]).await?;
                stream.finish().await
            };
            let take = async { whole(words.next().await.unwrap()).await };
            let both = async { tokio::join!(send, take) };
            assert_eq!(both.await, (Ok(()), vec![n; 5_000]));
            took.push(began.elapsed());
        }
        took.sort();
        assert!(took[5] < Duration::from_millis(500), "{took:?}");
    };
    tokio::select! {
        () = word => {}
        _ = async { tokio::join!(file, take_file) } => unreachable!(),
    }
}

/// Streams on more links than there are threads for them all wait for a slow
/// uplink. None of them keeps the others from it, or what empties the queue
/// from its work.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn many_links_share_a_slow_uplink() {
    const LEN: usize = 200_000;
    let star = Star::new(6).await;
    let node = &star.middle.node;
    // All six take 2.4 seconds.
    node.set_egress_rate(Some(4_000_000));
    let files = star.others.iter().map(|(other, handle)| async move {
        let mut incoming = other.node.bulk_incoming();
        let send = async {
            let mut stream = node.open_bulk(handle.link_id(), b"").await?;
            stream.write(vec![3; LEN]).await?;
            stream.finish().await
        };
        let take = async { whole(incoming.next().await.unwrap()).await.len() };
        tokio::join!(send, take)
    });
    let stats = || [0, 1, 2, 3, 4, 5].map(|n| node.bulk_stats(star.others[n].1.link_id()));
    let (mut waiting, mut rtt_us) = (0, 0);
    let look = async {
        loop {
            tokio::time::sleep(Duration::from_millis(20)).await;
            waiting = waiting.max(node.egress_depth().total_bytes());
            let rtts = stats().map(|stats| stats.map_or(0, |stats| stats.rtt_us));
            rtt_us = rtt_us.max(*rtts.iter().min().unwrap());
        }
    };
    let at = Instant::now();
    let done = async {
        tokio::select! {
            done = futures::future::join_all(files) => done,
            () = look => unreachable!(),
        }
    };
    let done = tokio::time::timeout(LIMIT / 3, done).await;
    let done =
        done.unwrap_or_else(|_| panic!("not done: {:?} {:#?}", node.egress_depth(), stats()));
    for (sent, got) in done {
        assert_eq!((sent, got), (Ok(()), LEN));
    }
    let took = at.elapsed();
    assert!(
        took > Duration::from_secs(2),
        "faster than allowed: {took:?}"
    );
    // One packet of each link, however slow the uplink is. Their turns take
    // 200 ms, which no session takes for its path's.
    assert!(waiting < 6 * 17_000, "{waiting} bytes waited in the node");
    assert!(rtt_us < 60_000, "round trips of {rtt_us} us");
}

/// The link closes under its streams: what has arrived can be read, and
/// nobody is left waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_closed_link_ends_its_streams() {
    let mut pair = Pair::new(Path::Tcp).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    let mut incoming = a.bulk_incoming();
    let data = bytes(500_000, 5);
    let mut stream = within("open", b.open_bulk(link, b"")).await.unwrap();
    stream.write(data.clone()).await.unwrap();
    let mut taken = within("next", incoming.next()).await.unwrap();
    // All but the end is there.
    let sent = Instant::now();
    // Delivered counts whole packets, so it passes the stream's length early.
    let on_the_way =
        |stats: BulkStats| stats.delivered_bytes < data.len() as u64 || stats.in_flight > 0;
    while on_the_way(b.bulk_stats(link).unwrap()) {
        assert!(sent.elapsed() < LIMIT);
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    pair.handle.close().await.unwrap();

    let error = within("the writer", stream.finish()).await.err();
    assert_eq!(error, Some(BulkError::LinkClosed));
    // The end the writer asked for may have left before its node heard of
    // the close, and may then arrive before the reader's node does.
    let mut got = Vec::new();
    let end = within("the reader", async {
        loop {
            match taken.chunk().await {
                Ok(Some(chunk)) => got.extend_from_slice(&chunk),
                Ok(None) => return None,
                Err(e) => return Some(e),
            }
        }
    })
    .await;
    assert!(matches!(end, None | Some(BulkError::LinkClosed)), "{end:?}");
    assert!(got == data);
    for node in [a, b] {
        assert_eq!(
            node.open_bulk(link, b"").await.err(),
            Some(BulkError::NoLink)
        );
        assert!(node.bulk_stats(link).is_none());
    }
}

/// A stream does not notice that its link moves to a direct path.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_survives_the_move_to_a_direct_path() {
    let mut pair = Pair::new(Path::Relayed).await;
    let mut incoming = pair.a.node.bulk_incoming();
    let link = pair.link;
    let mut stream = within("open", pair.b.node.open_bulk(&link, b""))
        .await
        .unwrap();
    let (first, second) = (bytes(5_000_000, 1), bytes(20_000_000, 2));
    let (more, rest) = (first.clone(), second.clone());
    let (moved, wait) = tokio::sync::oneshot::channel::<()>();
    let send = tokio::spawn(async move {
        let mut wait = wait;
        // Keeps sending while the link moves.
        let mut rounds = 0;
        while wait.try_recv().is_err() {
            stream.write(more.clone()).await?;
            rounds += 1;
        }
        stream.write(rest).await?;
        stream.finish().await.map(|()| rounds)
    });
    let take = tokio::spawn(async move { whole(incoming.next().await.unwrap()).await });
    within("the punch", pair.punch()).await;
    let relayed = |pair: &Pair| {
        let relay = &pair.relay.as_ref().unwrap().node;
        relay.transport_stats().packets_forwarded()
    };
    // Until the relay carries nothing of it any more.
    let at = Instant::now();
    loop {
        let before = relayed(&pair);
        tokio::time::sleep(Duration::from_millis(300)).await;
        if relayed(&pair) - before < 50 {
            break;
        }
        assert!(at.elapsed() < LIMIT, "still over the relay");
    }
    moved.send(()).unwrap();
    let rounds = within("the writer", send).await.unwrap().unwrap();
    let got = within("the reader", take).await.unwrap();
    assert!(got == [first.repeat(rounds), second].concat());
}

/// Nor that the path ends: files both ways go on over the relay, also where a
/// rate is set and what was to leave on that path waits in the node.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_survives_the_end_of_its_direct_path() {
    for rate in [None, Some(100_000_000)] {
        let pair = Pair::new(Path::Direct).await;
        let file = bytes(10_000_000, 7);
        let send = |from: usize| {
            let (pair, file) = (&pair, &file);
            async move {
                let node = [&pair.a.node, &pair.b.node][from];
                node.set_egress_rate(rate);
                let mut stream = node.open_bulk(&pair.link, b"").await?;
                stream.write(file.clone()).await?;
                stream.finish().await
            }
        };
        let take = |mut incoming: BulkIncoming| async move {
            whole(incoming.next().await.expect("a stream")).await
        };
        let [to_a, to_b] = [&pair.a, &pair.b].map(|end| take(end.node.bulk_incoming()));
        let end = async {
            let got = || {
                let stats = pair.b.node.bulk_stats(&pair.link);
                stats.map_or(0, |stats| stats.delivered_bytes)
            };
            while got() < 1_000_000 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
            pair.b.node.retire_direct_link(&pair.link).await.unwrap();
            got()
        };
        let files = async { tokio::join!(send(0), send(1), to_a, to_b, end) };
        let done = within("two files", files).await;
        assert_eq!((done.0, done.1), (Ok(()), Ok(())), "{rate:?}");
        assert!(done.2 == file && done.3 == file, "the bytes differ");
        assert!(done.4 < 9_000_000, "{} bytes were over already", done.4);
        assert_eq!(pair.b.node.direct_link_interface(&pair.link), None);
    }
}

/// The same ends as tokio's readers and writers.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn streams_are_tokio_readers_and_writers() {
    let pair = Pair::new(Path::Tcp).await;
    let mut incoming = pair.a.node.bulk_incoming();
    let data = bytes(3_000_000, 9);
    let send = async {
        let mut stream = pair.b.node.open_bulk(&pair.link, b"").await.unwrap();
        stream.write_all(&data).await.unwrap();
        stream.shutdown().await.unwrap();
    };
    let take = async {
        let mut stream = incoming.next().await.unwrap();
        let mut head = [0; 10];
        stream.read_exact(&mut head).await.unwrap();
        let mut rest = head.to_vec();
        stream.read_to_end(&mut rest).await.unwrap();
        rest
    };
    let ((), got) = within("copy", async { tokio::join!(send, take) }).await;
    assert!(got == data);
}

/// A node that stops and starts again: its links are closed by
/// `stop_shared`, and nothing that waited is left waiting.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_node_that_stops_leaves_nobody_waiting() {
    let pair = Pair::new(Path::Tcp).await;
    let (a, b, link) = (&pair.a.node, &pair.b.node, &pair.link);
    let mut incoming = a.bulk_incoming();
    let mut stream = within("open", b.open_bulk(link, b"")).await.unwrap();
    stream.write(bytes(1000, 1)).await.unwrap();
    let mut taken = within("next", incoming.next()).await.unwrap();
    assert!(within("a chunk", taken.chunk()).await.unwrap().is_some());

    within("stop", a.stop_shared()).await.unwrap();
    let error = within("the reader", taken.chunk()).await.err();
    assert_eq!(error, Some(BulkError::LinkClosed));
    assert_eq!(
        a.open_bulk(link, b"").await.err(),
        Some(BulkError::NotRunning)
    );
    let error = within("the writer", stream.finish()).await.err();
    assert_eq!(error, Some(BulkError::LinkClosed));

    drop(pair.a);
    assert!(within("the end", incoming.next()).await.is_none());
}

/// `stop` leaves a node its links, and over UDP the other end notices nothing of
/// it. What was on its way goes on when the node starts again, and what waited in
/// its queue for its turn is sent anew.
#[tokio::test(flavor = "multi_thread", worker_threads = 2)]
async fn a_stream_goes_on_when_its_node_stops_and_starts() {
    let Pair { a, mut b, link, .. } = Pair::new(Path::Udp).await;
    b.node.set_egress_rate(Some(20_000_000));
    let mut incoming = a.node.bulk_incoming();
    let data = bytes(2_000_000, 1);
    let mut stream = within("open", b.node.open_bulk(&link, b"")).await.unwrap();
    let sent = data.clone();
    let send = tokio::spawn(async move {
        stream.write(sent).await?;
        stream.finish().await
    });
    let mut taken = within("next", incoming.next()).await.unwrap();
    let first = within("a chunk", taken.chunk()).await.unwrap().unwrap();
    assert!(!send.is_finished(), "all of it was there at once");

    within("stop", b.node.stop()).await.unwrap();
    within("start", b.node.start()).await.unwrap();
    let rest = within("the rest", whole(taken)).await;
    assert!([&first[..], &rest].concat() == data);
    within("the writer", send).await.unwrap().unwrap();
}
