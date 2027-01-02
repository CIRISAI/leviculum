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
| loopback, one direct path | 0.4 Gbit/s | | 0.2 Gbit/s | 3.6 Gbit/s |

The last row is `leviculum-std/tests/high_rate_bench.rs` on four cores, both
ends in one process. Over TCP or a WebSocket a stream carries about 6 Gbit/s,
through a relay 4. QUIC carries 5 there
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
| `BulkWriter::set_priority(p)` | Another priority, for what is not sent yet. `priority_handle()` gives a handle that does it while a `write` waits. |
| `id()` of a writer and a reader | The stream's number, the same at both ends. No other stream of the link gets it. `open_bulk_numbered` says it before the metadata is made, for a host that seals each stream under its number. |
| `set_bulk_key(&link, &key)` | A key that the hosts at both ends have, besides the link's own, for the streams alone ([Security](#a-key-of-the-hosts)). |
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
  `BulkError::Late`, and what had not been sent never is. The reader's end hears
  of it with the next packet, whatever that carries. If at that time all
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

**With a rate, order replaces courtesy.** Sending less takes a round trip or two to
show. If the node knows what its uplink takes, packets wait with their sessions and in
the node's own queue instead of the router's, and there the most important goes first,
whichever peer it is for and on whichever link. It is told (`set_egress_rate`, in
**bits** a second, nine tenths of it), or asked to find it out (`find_egress_rate`), for
which it needs about half a second once its streams go to several peers. How that queue
works, and how the rate is found, is in `docs/egress-scheduler.md`.

Real nodes over TCP on one machine, the uplink at 60 % with the pictures of a
call, each moment's together 20 ms long, and a file for one more peer beside
them:

| uplink | viewers | a picture in the middle | the longest | the file has of the rest |
|---|---|---|---|---|
| 20 Mbit/s | 1 | 24 ms | 27 ms | 96 % |
| 20 Mbit/s | 12 | 12 ms | 31 ms | 92 % |
| 100 Mbit/s | 1 | 24 ms | 31 ms | 99 % |
| 100 Mbit/s | 12 | 13 ms | 26 ms | 98 % |
| 500 Mbit/s | 12 | 13 ms | 26 ms | 98 % |

With the file for one of the twelve viewers, so on the link of that viewer's pictures,
it is 15 and 34 ms at 20 Mbit/s, 14 and 30 at 100, 15 and 28 at 500.

**Somebody else's upload.** Another device on the same line uploads something over
TCP. That fills the router's queue and does not make room for anybody. A file on
a stream does make room, and gets little beside it. A call does not: when it falls
behind although what it needs is well under what the line has carried, it goes on
sending what it needs, and the upload has to give way. If that does not help within
half a second, the queue was its own, and it makes room again; the next try comes
after 2 s, then after twice as long each time. While it goes on, nothing of it waits
longer than 20 ms for the packet before, however little it needs at the moment. What a
session sends at priorities 0 and 1 counts as a call when all of it is on its way now
and then, or when its streams have a `within`. A file on the same link has what the
call leaves. What that comes to is [below](#beside-somebody-elses-upload).

**The receiver's say.** A node that sends does not know whom the viewer looks at. So the
viewer's host tells the hosts that send, in a message of its own, and each of them gives
its pictures for that viewer their priority: 0 if it is the one looked at, 1 if not
(`priority()` when it opens a stream, `set_priority()` or a `priority_handle()` for one
that is open). The sessions of all senders hold to that, also where the viewer's line
does not carry all of them ([with figures](#more-than-a-viewers-line-carries)).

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

Over TCP and WebSocket a packet may be large. It is as large as what the path
carries in 2 ms, or a set uplink in 2.5 ms if that is less, and 1,500 bytes at
least, because whatever is more urgent has to wait until it is through.

In its first seconds a stream sends faster and faster until a queue shows that the
path is full. At 400 Mbit/s and 80 ms round trip it has more than half of the line
in its second second. Until `0.36.0+ciris.4` that took eight.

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

## Beside somebody else's upload

A call of four viewers, sound and pictures, and a file for one more peer, on a line of
20 Mbit/s with 30 ms round trip and a router that holds 200 ms. Another device uploads
over TCP all the while. A picture that is not there after 500 ms is given up. Simulated,
the mean of 24 runs of 30 s:

| the call takes | the upload goes by | given up without the rule | with it | in the worst run |
|---|---|---|---|---|
| 40 % | CUBIC | 13 % | none | none |
| 60 % | CUBIC | 36 % | none | none |
| 60 % | CUBIC, four at a time | 47 % | 0.4 % | 4 % |
| 60 % | Reno | 50 % | 0.4 % | 3 % |
| 75 % | CUBIC | 44 % | 0.5 % | 4 % |
| 75 % | Reno | 77 % | 1.6 % | 5 % |
| 90 % | CUBIC | 61 % | 0.7 % | 9 % |
| 60 %, on links over TCP | CUBIC | 73 % | 28 % | 70 % |
| 60 %, on links over TCP | Reno | 85 % | 13 % | 62 % |

Of the sound 19 in 20 pieces are there within 200 ms (over TCP within 310), and without
the rule within 0.2 to 1.4 s. That is as long as the router's queue is: somebody else
fills it, and nobody on this line can empty it. For voices alone, without pictures, it is
about the same, also where a file goes over the same link.

All of that holds for as long as the upload goes on. In nine calls of five minutes, at
60 % beside CUBIC, 0.2 % of the pictures at the most were given up.

A file may go on the link of a viewer's pictures as well. Of that viewer's pictures 0 to
4 % are given up then, and over TCP 7 and 8 %, instead of 94 to 99 % without the rule.
The file has 0.5 to 1 Mbit/s while the upload lasts, and what the call leaves of the line
within three seconds of its end.

Weak spots:

- **Over TCP and WebSocket** the call's own connection gives way too, whatever its
  sessions do. Between two real kernels with CUBIC none to a seventh of the pictures
  were late, and half of them with BBR, which is the system's on some servers
  ([how to change that](../guide/configuration.md#calls-and-the-systems-tcp-ciris)).
- **Two nodes that do not know of each other** and together want more than their line
  carries: both think that the other one has to make room.
- **A line that suddenly carries a third** of what it did: it takes the call some
  seconds to believe that. If the call needs more than there is now, and a file goes over
  one of its links, it overfills the line now and then for 20 s: at 0.6 Mbit/s the sound
  is a second late then.

Where the host can choose, less picture is the better answer: `rate` in
`bulk_stats` falls when somebody else takes part of the line.

## More than a viewer's line carries

Four people send their pictures to one viewer, whose line does not carry them all. Each of
the four is a node of its own. Who of them comes through is settled by the priorities, and
by what the viewer's node tells each of them about the others. The line has 20 Mbit/s, 30 ms
round trip and a router that holds 200 ms. A picture that is not there after 500 ms is
given up. So many are in a call of a minute, simulated, the mean of 12 calls and in
brackets the worst:

| the pictures take | besides | the one at 0 | the three at 1 | if all four are at 1 |
|---|---|---|---|---|
| 60 or 80 % | nothing | none | none | none |
| 60 or 80 % | a download over TCP | 0.1 % (0.9) | 0.1 % (1) | 0.4 % (9) |
| 120 % | nothing | none | 45 % (53) | 33 % (62) |
| 120 % | a download | 17 % (24) | 77 % (82) | 69 % (80) |
| 200 % | nothing | 0.1 % (1) | 78 % (80) | 63 % (79) |
| 200 % | a download | 28 % (36) | 93 % (95) | 87 % (93) |

At 120 % a sixth of all has to be given up, and at 200 % half. Up to `0.36.0+ciris.7` the
one at 0 lost 47 and 95 % there, in the first seconds 76 and 87 %, and four alike 60 and
95 %: each call took the others for somebody's upload, went on with what it needed, and they
pushed each other aside. Sound on the links of the pictures gains as well, for the queue is
gone: 19 in 20 pieces are there within 40 ms instead of 260 to 650.

**How they know.** A download gives way to a call that goes on. Another call does not. So
each session works out whether calls alone fill the viewer's line. It knows what comes
of its own, the viewer's node says what comes from the others and at which priority, and
packet trains show what the line carries at the least. Where calls have nine tenths of
that, and one of them still lacks something, each makes room for what is more important
and shares with its like. To find out takes two seconds.

**Where the router lets connections take turns**, as with fq_codel or CAKE, none of that
shows. Each has its turn whatever it sends, and loses what is more than that, and no queue
says who else is there. So a session that loses packets there without a queue makes room as
soon as something more important lacks something:

| the pictures take | besides | the one at 0 | the three at 1 | if all four are at 1 |
|---|---|---|---|---|
| 60 or 80 % | nothing | none | none | none |
| 60 % | a download over TCP | none | none | none |
| 80 % | a download | 3 % (12) | 8 % (10) | 3 % (5) |
| 120 % | nothing | 0.2 % (1) | 43 % (45) | 62 % (66) |
| 120 % | a download | 11 % (15) | 73 % (76) | 61 % (62) |
| 200 % | nothing | 6 % (9) | 87 % (90) | 80 % (82) |
| 200 % | a download | 83 % (86) | 96 % (97) | 78 % (78) |

Up to `0.36.0+ciris.7` the one at 0 lost 72 and 93 % there, more than the others.

**0 and 1, not 1 and 2.** What goes at 2 or 3 gives way to everything, to somebody's
download as well. With the one looked at on 1 and the others on 2, 93 to 95 % of the others'
pictures are given up beside a download, even where all of them take only 60 or 80 % of the
line.

**Layers are the better answer** where a picture comes in layers. With the lowest layer at 0
or 1 and the others at 2, no lowest layer is given up as long as those fit on the line
together, whatever goes at 2 and behind either router: measured up to twice what the line
carries, with two fifths of that in the lowest. Beside a download it is 0.5 % there. Where
the lowest layers alone are a fifth more than the line carries, the one at 0 loses 1 % and
the others 45 %. Behind a router that lets connections take turns a download has its turn
too: what it leaves is a fifth of the line for each of the four, and there the others lose
19 % at twice the line.

Weak spots:

- **All senders need it.** One with `0.36.0+ciris.7` or older goes on sending there and
  pushes the newer ones aside. With two of each at 120 % of the line, all at 1, the older
  two lose 4 % and the newer two 77 %. The viewer's own version does not matter.
- **Where packets come in clumps**, as on a radio that gives each station its turn, they find
  out late or not at all. With 10 ms of it the one at 0 loses 24 % at 120 % of the line and
  7 % at 200 %, instead of 49 % and all. With 30 ms it loses 33 and 90 %, little less than
  before.
- **Behind a router that lets connections take turns** the one at 0 does not get more than its
  turn while a download takes one as well. At 200 % half of the line is not enough for it,
  and four alike share no better than before.
- **A download is now and then taken for a call.** That costs one caller some seconds of its
  pictures: in one of 12 calls of a minute 9 %. It is worst for calls that begin together
  with a download on a short way, 10 ms there and back: 11 % of all their pictures are given
  up in that minute, and 8 % up to `0.36.0+ciris.7`. Over 48 such cases, on different lines
  and beside different downloads, it is 1.5 % instead of 1.2 %.
- **The sender's own uplink** is another matter. Where that is too narrow for all its
  viewers, the order is exact only with a rate ([above](#who-goes-first)).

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

A stream has the link's protection, and that of [a key of the
host's](#a-key-of-the-hosts) if there is one. The packets are sealed with the link's
key, so nobody on the way reads or changes them, and a link to an identified peer says
whom they are from. Whoever relays them sees their size, their time, and by the context
byte that they are bulk.

### A key of the host's

A link's key comes from X25519, which a quantum computer breaks. Hosts that have
agreed on a key in another way, as CIRISEdge does with X25519 and ML-KEM-768
together, can put it under all of a link with `set_host_key()`, streams included.
They go over while they run, and nothing stops
([Quantum-safe links](quantum-safe-links.md)).

There is also one for the streams alone, for a peer of `0.36.0+ciris.5`, or for a
host that wants no streams without it on a node where direct paths need none:

```rust
node.set_bulk_key(&link, &BulkKey::new(key))?;    // 32 bytes, at both ends
```

With that, at once and in both directions, every packet of a stream is sealed under
a key made of the link's and this one. Who knows only one of them opens nothing and forges
nothing. It covers the names, offsets and lengths of streams, how much goes at which
priority, and that a stream was given up, which a host cannot seal itself. It costs
nothing: there is one seal as before.

- **Both ends have to have it.** With only one, neither hears the other's streams.
  Those that run stop until the other end has it too, and then go on. Opening the first
  one ends in `Unsupported` or `Late`; the next try asks the peer again. So best give
  it before there are any.
- **A builder with `bulk_needs_key()`** makes a node that has no streams on a link
  before there is a key for it. Opening one then fails with `NoKey`. Without that,
  what was sent before the first key was set went under the link's key alone.
- **It can be changed for another while streams run**, and nothing of them is lost if
  the other end changes it within a second. An end goes on under the one before until
  the peer has used the new one, or for a second, and takes the old one for ten at the
  most.
- **Both hosts give them in the same order.** They have no number, so with two the other
  way round each end goes over to the one that the other gives up, and after ten seconds
  no stream gets through. `set_host_key()` has a number.
- On a link that is under a key of `set_host_key()` it changes nothing.
- The key goes when the link closes. leviculum makes none and agrees on none.
- Datagrams, messages and files of Reticulum's own stay under the link's key. That is
  what `set_host_key()` is for.

### What a session makes sure of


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

Link DATA packets with context `0xF1`, a byte the reference does not assign. The
seal is Reticulum's token, AES-256-CBC and HMAC-SHA256, whose 64 bytes of key are the
link's. With a key of the host's they are HKDF-SHA256 of that key and the link's, one
after the other, with the link's id as the salt and
`leviculum bulk packets, link key and host key` as the purpose. Under the seal:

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
  sessions tell each other, `insist.rs` when a call does not make room,
  `line.rs` whether calls fill the peer's line, `uplink.rs` what an uplink takes,
  `wire.rs` the frames.
- `leviculum-core/src/node/bulk.rs`: what the node gives a host to run it.
- `leviculum-std/src/bulk/`: a task for each link. It opens and seals outside
  every lock, a batch at a time, and hands the packets to the link's interface
  directly; UDP sends and receives in batches. The node's event loop does not see
  them, so the task tells it once a second that the link is alive, and at once
  when the peer is heard on another interface.

The engine's tests run it over a simulated network with loss, reordering,
repeats, changing rates and clocks that disagree: random ones that check every
byte, and fixed ones that hold rates and delays to numbers. What is between that
and a real node is in `leviculum-std/tests/bulk_streams.rs` and `bulk_uplink.rs`,
with real sockets.
