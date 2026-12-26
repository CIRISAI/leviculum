# Bulk streams

A bulk stream carries bytes over a link, reliably and in order, as fast as the
path takes them. It is what a host uses for a file, a picture of a video call,
or anything else too large for a datagram and too urgent for a resource. It is
a fork addition (`+ciris`): the peer has to run a version that has it, and a
peer that does not is reported as `BulkError::Unsupported`.

## What it is for

| | datagram | Channel | resource | bulk stream |
|---|---|---|---|---|
| reliable | no | yes | yes | yes |
| ordered | no | yes | whole only | within a stream |
| many at once | yes | one queue | few | thousands |
| speaks to the reference | yes | yes | yes | no |
| loopback, one direct path | 0.3 Gbit/s | | 0.3 Gbit/s | 3.5 Gbit/s |

The last row is `leviculum-std/tests/high_rate_bench.rs` on four cores. Over
TCP or a WebSocket a stream carries about 5 Gbit/s, through a relay 3.0.

## The interface

```rust
let mut stream = node.open_bulk(&link, b"holiday.mov").await?;
stream.write(bytes).await?;          // waits while the peer or the path is full
stream.finish().await?;              // returns once every byte is delivered

let mut incoming = node.bulk_incoming();
while let Some(mut stream) = incoming.next().await {
    let name = stream.meta().to_vec();
    while let Some(chunk) = stream.chunk().await? { /* ... */ }
}
```

- `open_bulk_with_priority(link, meta, 0..=3)`: a lower number goes first.
  Streams of one priority share the path in turn.
- `BulkWriter::reset(code)` gives a stream up: what was not sent is not sent,
  and the reader gets `BulkError::Reset(code)`. Dropping a writer resets it.
  `BulkReader::stop(code)` is the same from the reading end.
- Both are tokio `AsyncWrite` and `AsyncRead`.
- `bulk_stats(link)` says what was delivered and lost, the rate the path is
  taken for and its round trip. A sender of datagrams has none of these.
- `set_bulk_memory(bytes)` bounds what the node promises to hold for all
  links together.

One stream per message is the intended use. A picture of a call is a stream
of its own, opened at a priority above the file transfers, and reset when its
time has passed: a late picture then costs nothing, and the next one does not
wait behind it.

## How it works

The packets are link DATA packets with a context of their own (`0xF1`), sealed
with the link's key like every other. Inside, the engine
(`leviculum_core::bulk`) is of the QUIC kind: numbered packets that are never
sent twice, acknowledgements in ranges, loss found by packet number and by
time, credit per stream and per session, and a rate model that measures the
path's bandwidth and round trip rather than waiting for loss. It has no I/O
and no clock of its own, and runs under a simulated network in its tests.

In `leviculum-std` each link's session has a task. It opens and seals outside
every lock, a batch at a time, and hands the packets to the link's interface
directly; UDP interfaces send and receive in batches. The node's event loop
does not see these packets, so the task tells it once a second that the link
is alive, and at once when the peer is heard on another interface. On an
interface with an access code the packets go through the node, which signs
each one; that path is correct and slow.

A stream follows its link: when the link moves to a direct path, the session
measures the new path and sends there what the old one lost.

## Limits

- Both ends need this version.
- A relay does not know the priorities; beside a transfer at full speed
  through a relay, pictures wait in the relay's queue.
- A reader that reads nothing holds up its own stream only, up to the memory
  the node may promise.
