# Edge: pictures and files on streams

For whoever works on CIRISEdge: what leviculum offers a call since
`0.35.0+ciris.8`, where it goes in Edge's code, and what is still missing for a
call with many people. Edge's files are named as they are in Edge 47.10.0. The
rebuilt Edge has done most of it. What it asked for besides, and all the other
handles, are in [Edge: which handle for what](edge-handles.md).

## What gets better

Edge cuts a picture into chunks, the chunks into datagrams, and asks again for
what was lost (`src/call/parts.rs`). Pictures go in the order in which they
were made, spread by a fixed number of bytes a millisecond, and nobody knows
what the path takes.

A [bulk stream](../concepts/bulk-streams.md) does this below Edge. With one
stream for each picture and layer:

- a picture arrives whole, or both ends are told that it was late. A lost packet
  is repaired in about a round trip, and only its own picture waits;
- a picture waits for no other, and for no file, whichever viewer that is for;
- when the path is full, the rank decides what goes first, and of pictures the
  oldest;
- the path is measured: its rate, its round trip, its loss, its queue.

Between two nodes on one machine, a picture of 160 kB, 30 times a second each way,
arrives in 2 to 3 ms, also through a relay. With a file at full speed on the same
link it takes 3 ms on a direct path, and 5 to 6 over TCP or a WebSocket.

Sound stays in datagrams: a sound chunk fits one, and nobody wants it late.
Signatures stay as they are. The seal does not: see 2.

## 1. Move the pin

For both `leviculum-core` and `leviculum-std`, write
`tag = "v0.36.0+ciris.7", version = "0.36"` and run
`cargo update leviculum-core leviculum-std`. Edge builds with it as it is: no
source line has to change. The other end may still have an older one, from
`0.35.0+ciris.8` on. The two exchange streams as they are, and pictures come
sooner wherever the sender has the newer one.

To try it without touching `Cargo.toml`, a `[patch]` on the command line works
only after the same `cargo update` with the same patch. Until then `Cargo.lock`
still names the old commit, and Cargo leaves the patch unused with no more than
a warning.

What else comes with it is in the changelog under `0.36.0+ciris.7` and the versions
before it, down to `0.35.0+ciris.8`.

## 2. The seal comes first

The link layer has streams since Edge 47.10.0: `LinkLayer::open_stream` and
`take_streams` (`src/mesh/rns/streams.rs`). Nothing uses them yet, and they carry
bytes as they are. Today every datagram and every message passes Edge's seal for
the link (`src/mesh/seal.rs`), which is what holds against a quantum computer. What
goes into a stream has only Reticulum's own encryption, X25519 and AES-256, and that
is not enough by the constitution (CC 5.3.3.10, E1, rule 3).

There is a part of it below Edge: a key of the host's for all of a link
(`set_host_key`), so that also ids, lengths, priorities and codes are under more than
X25519, and what leviculum says there itself
([what it covers](../concepts/quantum-safe-links.md), and
[what Edge does for it](edge-handles.md#quantum-safe-links)). Whether the contents then
still need a seal of Edge's own is for Edge to say. If they do:

The seal as it is does not fit streams. It counts the frames of a lane and refuses
one that is more than 128 behind. Streams overtake each other: that is what ranks
are for, and then a frame of the lower rank is easily that far behind.

- **Give each stream a key and a count of its own.** The bytes of a stream come in
  order, without a gap and without a repeat, so its count needs no window. The key
  comes from the link's keys and the stream's number, which both ends know (`id()`,
  and `open_bulk_numbered` before the `meta` is sealed) and which never comes twice.
  The last frame says that it is the last, so that a stream that was cut off is told
  from one that ended.
- **That is a new construction**, and the lanes are not Edge's to define: it belongs
  in CIRISVerify and in the constitution. Decide it before anything else here.
- **For files alone there is a way without it**: the lane `Resource`, which nothing
  uses, with one stream at a time on a link. Pictures can't go like that, because they
  would wait for each other.
- **Of a picture's units, the hop seal covers all but the header**, and its count can
  be sent with it, as divided media does already. The header, and with it who sends
  which stream, would lose the cover that it has today.

A stream can also come before the link's handshake is over. Refuse it then, as
`src/mesh/media.rs` refuses datagrams: dropping the `StreamIn` tells the far end.

## 3. Send a picture

One stream for each picture, layer and child link. Its `meta` is the header all
its units share: stream, epoch, codec, layer, capture time. Its bytes are the
units, sealed as 2 says, each with its length before it. `divide`, the copies kept
to send again and the asks fall away for pictures.

```rust
/// The pictures of the call, so that of those that wait the oldest goes first.
const PICTURES: u64 = 1;

/// One picture of one layer to one child, in time or not at all.
async fn send_picture(
    layer: &dyn LinkLayer,
    to: LinkHandle,
    meta: &[u8],
    rank: u8,
    units: Vec<Vec<u8>>,
    within: Duration,
) -> Result<(), StreamError> {
    let options = StreamOptions { rank, group: Some(PICTURES), within: Some(within) };
    let mut stream = layer.open_stream(to, meta, options).await?;
    for unit in units {
        stream.write(unit).await?;
    }
    stream.finish().await
}
```

- **`Late` comes to both ends**, and what had not been sent is not. No timeout is
  needed around the calls. If more waits than the path takes, a picture that
  cannot be in time is given up as soon as that shows, so `Late` can come before
  `within` is over: the ones after it then arrive.
- **After a lost picture** the ones that build on it are of no use. Leave them
  out down to the next one that stands alone, and tell the encoder, as
  `PictureMissing` does today. An upper layer can go without anybody noticing.
- **A slow child loses only its own pictures**: each has its own streams. Give
  each child and layer a queue of two or three pictures at most.

At the other end every stream gets a task that reads unit by unit. A unit goes
in where `on_part` (`src/call/recv.rs`) hands over a whole one; everything after
that stays. A relay passes a unit on as
soon as its signature was checked, not when the picture is whole: it opens the
children's streams with the first unit and gives them up when its own is given
up.

## 4. Say what goes first

| rank | what |
|---|---|
| 0 | base layer of whom the viewer looks at |
| 1 | base layers of the others |
| 2 | upper layers |
| 3 | files, history, everything that can wait |

Sound goes before all of them. Rank 0 goes before rank 1 whenever both wait, down
to nothing for rank 3. That holds between the links of a node as well: a file to
one child gives way to the picture for another, and so does what two senders send
to one viewer. An upper layer that finds no room takes it from the files, not from
the base layers of the others. Streams of one rank take turns, those of one group
the oldest first. When somebody else begins to speak, `set_rank` moves what is
still waiting, and the next pictures are opened with their new rank. A write that
waits does not have to be broken off for that: `priority_handle()` changes the rank
beside it.

A relay knows from each child's `LayerPolicy` what it wants to see; who the
child looks at belongs in there too, and gives the rank. In a mesh the viewer tells
each of the others. Keep to ranks 0 and 1 for the base layers, and not to 1 and 2:
beside somebody else's download rank 2 gives way, and the others' pictures go
([with figures](../concepts/bulk-streams.md#more-than-a-viewers-line-carries)).

Files belong on streams as well, at rank 3. As resources they share the node's
one thread and its queues with the sound, and are ten times as slow.

## 5. Say what the uplink takes

Without that, packets wait in the router, which knows nothing of ranks, and a file
makes room for a picture by sending less: that takes a round trip or two. With it
they wait in the node, and the picture simply goes first. Real nodes, pictures at
60 % of the uplink to twelve viewers, each moment's 20 ms long, and a file for one
more:

| uplink | a picture in the middle | the longest | the file has of the rest |
|---|---|---|---|
| 20 Mbit/s | 12 ms | 31 ms | 92 % |
| 100 Mbit/s | 13 ms | 26 ms | 98 % |
| 500 Mbit/s | 13 ms | 26 ms | 98 % |

`ReticulumNode::set_egress_rate(Some(bits per second))` does it. **Edge 47.10.0 sets
none**, on TCP, UDP, WebSocket or direct paths: `LayerEgress::set_egress`
(`src/mesh/node.rs`), which the pacer of `src/mesh/pace.rs` calls, is empty, and the
pacers of the links pass a rate on only if every link states a bitrate, which those
do not. To use it:

- **Fill in `LayerEgress::set_egress`, and let nothing else set the rate.** A link's
  pacer that passes on `None` clears it.
- **Move the files first.** Edge sends them as messages of the Channel, and those go
  ahead of everything, sound and pictures too. As streams of rank 3 they go last.
  Until then `LinkHandle::send_as(…, EgressClass::Bulk)` ranks them there.
- **The rate holds for everything**, streams and files too. Set nine tenths of what
  the uplink takes, because it counts neither TCP's headers nor IP's: a server is
  told that number, elsewhere the pacer's budget is the best there is.
- `None` takes it back. Pass it on wherever nobody told the host what the uplink takes: a
  pacer's budget, or 10 Gbit/s that is meant as "no limit", does not say it either.
- **Or let the node find it out**: `find_egress_rate(true)`, once its streams go to several
  peers (`docs/egress-scheduler.md` has how). It is off by default, and a rate that the
  host sets goes first.
- **Do not charge streams against `R`**, and leave them out of the pacer. Each
  link's session measures its path and paces itself.
- `egress_age_ms` does not count streams. They wait with their session, not in the
  queue: `bulk_stats(&link)` has `queue_us` for that.
- Set too high, nothing breaks. It is then as without a rate.

## 6. Choose the quality

`bulk_stats(&link)` tells the encoder what the path does. `rate` is what the path
takes, in bytes a second (`set_egress_rate` takes bits), also while the call leaves
room (before `0.36.0+ciris.1` it was then only what the call sent). Over a radio it can be the rate of a short turn, which is
more than the call gets in the long run. So raise the encoder in steps while
pictures arrive in time, and lower it to under `rate` when one was late or
`finish` takes longer from picture to picture. For a node with many
viewers the sum of the rates it sends at has to stay under what the uplink takes:
what is above that costs the pictures of the last rank first.

Once the pictures have left the datagrams, sound can be tagged:
`try_send_unordered_as(…, MediaKind::Audio)`. It then goes ahead of everything
but control, and files keep the queue short beside it.

## 7. Agree on it

A peer without streams ignores them, and `open_stream` says `Unsupported` only
after some seconds. **Edge 47.10.0 says nothing at all**: it takes every stream into
a queue that nothing reads, so `finish` returns as if all were well. So say it
before: `Carries` lets more follow its two numbers, and older nodes ignore that. Send pictures as streams to an end that
said so, and as today to the others. A tree can hold both.

## What is still missing

| | until then |
|---|---|
| **How much the viewer's line takes.** Each sender sees only what its own streams get. Whom the viewer looks at Edge says itself, and the ranks do the rest. | The parent decides, by the child's policy. |
| **Who gets how much.** Ranks say who goes first, not that the camera of somebody nobody looks at should be smaller. | Edge chooses the layers, from `rate` and `queue_us`. |
| **Relays that know ranks.** A transport node between two ends has one queue. Pictures beside a file at full speed through it take 7 ms, the slowest 49. | A rate at the sender, below what the relay passes on. |
| **Repair without asking.** A lost packet costs a round trip. | Nothing to do up to 50 ms; beyond that a longer `within`. |

They come as additions; nothing above changes.

## Check it

- Time each picture from its capture until `next()` returns `None`, at the
  viewer, and count those given up. Mean values hide what people see: look at
  the longest of a minute.
- Once with a file on the same link, once with one on another link, and that with
  a rate and without.
- `lost_bytes` over `sent_bytes` in `bulk_stats` says whether the path or the
  sender is at fault.
- For comparison, without Edge:
  `cargo test --release -p leviculum-std --test high_rate_bench one_link -- --ignored --nocapture`.
