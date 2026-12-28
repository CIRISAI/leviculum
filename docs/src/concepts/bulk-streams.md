# Bulk streams

A bulk stream carries bytes over a link, reliably and in order, as fast as the
path takes them. It is what a host uses for a file, for a picture of a video
call, or for anything else too large for a datagram and too urgent for a
resource. It is a fork addition (`+ciris`): the peer has to run a version that
has it. One that does not is reported as `BulkError::Unsupported`.

## What it is for

| | datagram | Channel | resource | bulk stream |
|---|---|---|---|---|
| reliable | no | yes | yes | yes |
| ordered | no | yes | whole only | within a stream |
| many at once | yes | one queue | few | a thousand |
| speaks to the reference | no | yes | yes | no |
| loopback, one direct path | 0.3 Gbit/s | | 0.3 Gbit/s | 2.7 Gbit/s |

The last row is `leviculum-std/tests/high_rate_bench.rs` on four cores, both
ends in one process. Over TCP or a WebSocket a stream carries about 4.5 Gbit/s,
through a relay 2.7. QUIC carries 5.3 there
([Compared with the state of the art](state-of-the-art.md)).

One stream per message is the intended use. Opening one costs no round trip
after the link's first, and one that waits holds up no other.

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

Both ends are also tokio `AsyncWrite` and `AsyncRead`. The receiving end has to
have called `bulk_incoming()`. A node that has not ignores streams, and whoever
opens one gets `Unsupported` after some seconds. One taker gets them all: a second
call ends the first.

What a stream is worth is said when it is opened:

```rust
let picture = BulkOptions::new()
    .priority(1)                            // 0 goes first, 3 last, 2 is usual
    .group(camera)                          // of these the oldest goes first
    .within(Duration::from_millis(250));    // then it is not wanted any more
let mut stream = node.open_bulk_with(&link, &header, picture).await?;
```

| | |
|---|---|
| `BulkWriter::set_priority(p)` | Another priority, for what is not sent yet. |
| `BulkWriter::reset(code)` | Give the stream up: what was not sent is not sent, and the reader gets `Reset(code)`. Dropping a writer before `finish` resets it with 0. |
| `BulkReader::read_all(limit)` | The whole stream at once. One with more than `limit` bytes is stopped, and is `None`. |
| `BulkReader::stop(code)` | The same as `reset` from the reading end; the writer gets `Stopped(code)`. |
| `bulk_stats(&link)` | What was delivered and lost, the rate in **bytes** a second, the round trip and the queue on the way in microseconds. |
| `set_bulk_memory(bytes)` | What the node may promise to hold for all links together, 256 MiB unless set. |

## What it promises

- **Delivered** means that the peer's node has every byte, in order and
  unchanged. Not that its application has read them.
- **Whole or an error.** A reader gets all bytes and then the end, or an error.
  Nobody has to guess whether a stream was cut off.
- **Streams are independent.** A lost packet holds up the streams whose bytes
  it carried. A reader that reads nothing holds up its own stream only.
- **Late is told to both ends.** After `within` the writer and the reader get
  `BulkError::Late`, and what had not been sent never is. If at that time all
  of the stream is on its way it may still arrive. Once one was given up while
  others wait, the next that cannot be out in time are not begun, and that is
  told at once: the path is for those that can.
- **A stream follows its link.** When the link moves to a direct path, or from
  one interface to another, the session measures the new path and sends there
  what the old one lost.
- **A closed link ends its streams** with `LinkClosed`, also for whoever waits.
  A link that runs over a TCP or WebSocket connection ends with it. When that is
  back, open a new link and send again what was cut off.

`write` can be cancelled: what it had not taken is not sent. After a cancelled
`finish` the stream goes on to its end all the same. To be able to take that
back, end it with tokio's `shutdown()`, which leaves the writer to you, or say
`within` when you open it.

## Who goes first

Nothing of a stream is sent while the link has something of a more important
one. Streams of one priority take turns, those of one group as one of them.

**Other links count.** Two links of one node nearly always share its uplink, and
what comes in on two of them shares its downlink. The sessions of a node
therefore tell each other, and their peers, which priorities they have under
way, and how much of each. One that carries something less important keeps a
shorter queue on the path (a third for one step less, an eighth for two, a
twentieth for three), goes down to half of what the path takes when the other
begins, and looks for more in small steps. It takes what the other leaves, and
everything again a few seconds after it has ended. The datagrams of a call count
as well, with as much as there is of them, sound as priority 0 and pictures as 1.
Priority 0 is for what is small: beside it the queue is kept short, but nothing
is halved.

**Who is short takes only from what is less important.** A session whose stream
waits for longer than a round trip, and 50 ms at least, tries for more: for as much
as all that is less important is known to have, and no more. The rest it would take from those
before it. So a fine picture that finds no room slows down a file, and not the
faces of the others.

What that comes to on a line that carries a coarse and a fine picture of one
person (priorities 0 and 2), small ones of two or seven others (1) and a file
(3), all pictures worth nothing after 250 ms: how long 19 in 20 of them took and
the slowest, simulated over 5 to 200 Mbit/s and 20 to 60 ms round trip, the mean
of 24 such lines.

| the pictures take | coarse | small | fine | of the fine ones late | the file gets |
|---|---|---|---|---|---|
| 75 % | 36 and 41 ms | 31 and 36 ms | 52 and 65 ms | none | 20 % |
| 90 % | 39 and 47 ms | 35 and 44 ms | 114 and 133 ms | none | 5 % |
| 120 % | 40 and 51 ms | 36 and 45 ms | 275 and 282 ms | 41 % | 1 % |

With 120 % at least 36 % of the fine ones have to be late.

**With a rate set, order replaces courtesy.** Sending less takes a round trip or
two to show. If the node was told what its uplink takes (`set_egress_rate`, in
**bits** a second, a little under it), packets wait in the node's own queue instead of the router's,
and there the most important goes first, whichever peer it is for. How that
queue works is in `docs/egress-scheduler.md`.

Real nodes over TCP on one machine, the uplink at 60 % with the pictures of a
call, each moment's together 20 ms long, and a file for one more peer beside
them:

| uplink | viewers | a picture in the middle | the longest | the file has of the rest |
|---|---|---|---|---|
| 20 Mbit/s | 1 | 24 ms | 28 ms | 98 % |
| 20 Mbit/s | 12 | 13 ms | 27 ms | 92 % |
| 100 Mbit/s | 1 | 25 ms | 33 ms | 99 % |
| 100 Mbit/s | 12 | 12 ms | 25 ms | 98 % |
| 500 Mbit/s | 12 | 13 ms | 25 ms | 99 % |

**Up and down do not hold each other up.** One acknowledgement answers for up to
32 packets, so that a download takes little of the uplink. They go ahead of the
data that waits, and say when a packet arrived, so that a queue on the way back
is not taken for one on the way there.

A relay does not know priorities. Pictures beside a file at full speed through
one wait in its queue: 7 ms instead of 3, and the slowest 49.

## How fast it sends

The path is modelled the way BBR does it: the highest rate at which bytes were
delivered of late, and the shortest time a packet took. What is in flight beyond
their product stands in a queue, and a queue delays a call that shares the path.
So a session keeps in flight what the path holds and 25 ms more, whatever kind of
path it is. Loss alone does not slow it: only a round that lost clearly more than
the path always does, and no loss among the first few packets.

The pictures of a call never fill a path, so the rate at which they are delivered
says how much there was to send. What the path takes shows in each picture: its
packets leave without a pause, and the time from the sending of the first to the
arrival of the last is what the path needed for them. So after the first few
pictures the others arrive nearly as soon as the path can bring them.

A stream that sends next to nothing, such as a screen on which nothing moves,
learns nothing from that, and does not take what little it sent for all there is.
When it has much to send at last, also in the middle of a call, the first few
pictures take a round trip more, and the others do not.

A session that starts while others fill the path takes their queue for part of
the way, and would hold more than its share for as long as they run. It looks
again after half a second, then each time after twice as long, up to every ten
seconds: for two round trips it has half as much in flight, and sees what the way
is without its own packets in the queue. Transfers side by side then share the
path about evenly.

`BulkStats::rate` is what the path takes, also while the application sends less,
once pictures of several packets have gone over it. Where a radio gives each
station its turn it is the rate within the turn, which can be some times what the
station gets in the long run. So raise the quality of a call in steps while
pictures arrive in time, not at once to what `rate` says.

## Limits

| | |
|---|---|
| Streams at a time, on a link and in one direction | 1,024; `open_bulk` waits for one to end |
| Metadata | 65,535 bytes |
| Unread bytes of a stream | 1 MiB to begin with, up to 32 MiB as the node's memory allows |
| Taken from a link's writers ahead of the path | For a stream 256 KiB to 32 MiB, four times what the path holds; for all of a priority and those above it twice that; and 16 KiB for each stream at least |
| First answer of a peer | 8 round trips, 4 to 30 s; then `Unsupported`, and not asked again for a minute |

- Both ends need `0.35.0+ciris.8` or later.
- A link whose first hop is a radio, a serial line or a pipe takes no streams: a
  resource gets through, and shares the air. Nor does one with packets of less than
  128 bytes.
- On an interface with an access code each packet goes through the node, which
  signs it. That is correct and slow, and the priorities count within the link
  only.
- Memory is promised before it is used. One link gets half of it at the most,
  two a third each, so there is some left for the next. With many links on long
  fast paths, set `set_bulk_memory` to what the machine has.

## Security

A stream has the link's protection and no other: the packets are sealed with the
link's key, so nobody on the way reads or changes them, and a link to an
identified peer says whom they are from. Whoever relays them sees their size,
their time, and by the context byte that they are bulk.

What a session makes sure of itself:

- Both directions of a link have one key. A packet sent back to its sender is
  known by the role in it, one that comes twice by its number.
- What a peer can make a node hold is bounded, in bytes and in pieces: what was
  not promised is an error that ends the session, and tiny pieces count with
  their overhead. A name counts until its stream has been taken, and what lies
  unread of a closed link until it is read or dropped.
- What a peer can make a node do is bounded by what it sends. Gaps draw one
  answer for each 400 bytes, and an answer heard again costs next to nothing.
- A stranger's packet begins no session: the first one is opened with the link's
  key before anything is set up for it.
- Whatever a peer sends is parsed as a whole or not at all. A broken rule ends
  the link's session, not the link.
- What a peer says about its own traffic decides how much room this end leaves
  it. It cannot make this end's packets count as more important than they are.

What it does not: a peer that acknowledges what it never got makes this end send
faster than the path takes. The harm is to its own downlink and to what shares
the way there. QUIC has the same weakness.

## On the wire

Link DATA packets with context `0xF1`, a byte the reference does not assign.
Under the seal:

```text
packet = role:1 number:varint frame+
```

`role` is 0 for the end that opened the link and 1 for the other. `number` counts the
packets an end has sealed, and none is used twice. Integers are those of
RFC 9000 §16: the top two bits of the first byte say whether there are 1, 2, 4
or 8 bytes.

| frame | holds | |
|---|---|---|
| `0x01` HELLO | version, max data, max stream data, max streams | Goes until it is acknowledged. |
| `0x02` STREAM | id, offset, length, bytes | |
| `0x03` STREAM, last | the same | The stream ends with it. |
| `0x04` ACK | largest, delay in µs, count of further ranges, first range, then gap and length of each | 32 ranges at most. |
| `0x05` MAX_DATA | bytes in all | |
| `0x06` MAX_STREAM_DATA | id, bytes | |
| `0x07` MAX_STREAMS | streams in all | |
| `0x08` RESET | id, code, bytes sent | |
| `0x09` STOP | id, code | |
| `0x0A` PING | | Asks for an answer. |
| `0x0B` CLOSE | code | The other end broke a rule. |
| `0x0C` TRAFFIC | sends, gets | Low byte: a bit for each priority under way, four more for those that are short. Then a byte for each priority with how much of it there is, 0 if that is not said. From version 2. |
| `0x0D` ARRIVED | time in µs | When the newest packet of the ACK behind it came, by a clock of the sender's own. From version 2. |

A stream's id is twice its count and the role of the end that opened it. Its
first two bytes are the length of the metadata, then come those, then the
application's. Codes up to 2³²−1 are the application's; 2³² says that nobody
takes the stream, 2³²+1 that it was late.

How much there is of a priority is 1 + 8·*n* + *e* for (1 + *e*/8)·2ⁿ − 1 kbit/s,
rounded down: eight steps for each doubling. An end that knows only the low byte
does not look at the others.

Loss, acknowledgement and credit follow RFC 9000 and RFC 9002. A peer takes a
packet with a frame it does not know for no packet at all, so the frames of
version 2 go only to one whose HELLO says 2. Before it has heard a HELLO an end
may send 64 KiB and 16 streams.

## In the code

- `leviculum-core/src/bulk/`: the engine, without I/O and without a clock.
  `session.rs` has the streams, acknowledgements and credit, `control.rs` the
  rate, `trains.rs` what a picture's packets show of it, `company.rs` what
  sessions tell each other, `wire.rs` the frames.
- `leviculum-core/src/node/bulk.rs`: what the node gives a host to run it.
- `leviculum-std/src/bulk/`: a task for each link. It opens and seals outside
  every lock, a batch at a time, and hands the packets to the link's interface
  directly; UDP sends and receives in batches. The node's event loop does not see
  them, so the task tells it once a second that the link is alive, and at once
  when the peer is heard on another interface.

The engine's tests run it over a simulated network with loss, reordering,
repeats, changing rates and clocks that disagree: random ones that check every
byte, and fixed ones that hold rates and delays to numbers. What is between that
and a real node is in `leviculum-std/tests/bulk_streams.rs`, with real sockets.
