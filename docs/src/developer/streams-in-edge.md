# Edge: pictures and files on streams

For whoever works on CIRISEdge: what leviculum offers a call since
`0.35.0+ciris.8`, where it goes in Edge's code, and what is still missing for a
call with many people. Edge's files are named as they are in Edge 47.9.0.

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

Between two nodes on one machine, a picture of 160 kB, 60 times a second,
arrives in 2 ms, through a relay in 3. With a file at full speed on the same
link it takes 3 to 5 ms on a direct path, over TCP or over a WebSocket.

Sound stays in datagrams: a sound chunk fits one, and nobody wants it late.
Sealing and signatures stay as they are.

## 1. Move the pin

For both `leviculum-core` and `leviculum-std`, write
`tag = "v0.36.0+ciris.3", version = "0.36"` and run
`cargo update leviculum-core leviculum-std`. Edge builds with it as it is: no
source line has to change. The other end may still have an older one, from
`0.35.0+ciris.8` on. The two exchange streams as they are, and pictures come
sooner wherever the sender has the newer one.

To try it without touching `Cargo.toml`, a `[patch]` on the command line works
only after the same `cargo update` with the same patch. Until then `Cargo.lock`
still names the old commit, and Cargo leaves the patch unused with no more than
a warning.

What else comes with it is in the changelog under `0.36.0+ciris.3`,
`0.36.0+ciris.2`, `0.36.0+ciris.1` and `0.35.0+ciris.8`.

## 2. Give the link layer streams

`LinkLayer` (`src/mesh/link.rs`) gets two methods. Both have a default, so the
other layers and the doubles stay as they are.

```rust
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum StreamError {
    #[error("link_stream_closed")]
    Closed,
    /// The layer or the far end carries no streams: use datagrams.
    #[error("link_stream_unsupported")]
    Unsupported,
    /// The far end gave the stream up, with its code.
    #[error("link_stream_given_up")]
    GivenUp(u32),
    /// It had not arrived in the time it was given.
    #[error("link_stream_late")]
    Late,
    #[error("link_stream_failed")]
    Failed,
}

/// How a stream goes among others.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq)]
pub struct StreamOptions {
    /// 0 goes first, 3 last: on its link, and beside what the node's other
    /// links carry.
    pub rank: u8,
    /// Of the streams in one group the one opened first goes first.
    pub group: Option<u64>,
    /// Given up if the far node does not have all of it by then.
    pub within: Option<Duration>,
}

#[async_trait::async_trait]
pub trait StreamOut: Send {
    /// Append `bytes`. Waits while the path holds as much as it can use.
    async fn write(&mut self, bytes: Vec<u8>) -> Result<(), StreamError>;
    /// Nothing more comes. Returns once the far node has all of it.
    async fn finish(&mut self) -> Result<(), StreamError>;
    /// Another rank, for what of it has not left yet.
    fn set_rank(&self, rank: u8);
    /// Give it up, finished or not. Dropping it unfinished does the same.
    fn give_up(self: Box<Self>, code: u32);
}

#[async_trait::async_trait]
pub trait StreamIn: Send {
    fn link(&self) -> LinkHandle;
    /// What the far end said it is.
    fn meta(&self) -> &[u8];
    /// The next bytes, `None` at the end.
    async fn next(&mut self) -> Result<Option<Vec<u8>>, StreamError>;
}

// In `LinkLayer`:

async fn open_stream(&self, _link: LinkHandle, _meta: &[u8], _options: StreamOptions)
    -> Result<Box<dyn StreamOut>, StreamError> {
    Err(StreamError::Unsupported)
}

/// The streams far ends open. Taken once.
fn take_streams(&self) -> Option<mpsc::Receiver<Box<dyn StreamIn>>> {
    None
}
```

Over leviculum they are a few lines each (`src/mesh/rns/streams.rs`).
`open_stream` is `node.open_bulk_with(&id, meta, options)` with the same three
things in `BulkOptions`, `write` and `set_rank` are `BulkWriter::write` and
`set_priority`, `give_up` is `reset`, `next` is `BulkReader::chunk`. `finish` is
tokio's `shutdown()`: it does the same as `BulkWriter::finish` and leaves the
writer here.

One task, started in `RnsLink::new`, takes every stream from
`node.bulk_incoming()`, finds its link's handle in the table and passes it on. It
has to run from the start: a node that takes no streams refuses them.

## 3. Send a picture

One stream for each picture, layer and child link. Its `meta` is the header all
its units share: stream, epoch, codec, layer, capture time. Its bytes are the
units as `HopLink` seals them, each with its hop counter and its length before
it. `divide`, the copies kept to send again and the asks fall away.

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
in where `on_part` (`src/call/recv.rs`) hands over a whole one, with the hop
counter it came with; everything after that stays. A relay passes a unit on as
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
still waiting, and the next pictures are opened with their new rank.

A relay knows from each child's `LayerPolicy` what it wants to see; who the
child looks at belongs in there too, and gives the rank.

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
| 20 Mbit/s | 13 ms | 27 ms | 92 % |
| 100 Mbit/s | 12 ms | 25 ms | 98 % |
| 500 Mbit/s | 13 ms | 25 ms | 99 % |

`set_egress` does it, and Edge has it (`PacerTask` in `src/mesh/pace.rs`). But:

- **The rate now holds for everything**, streams and files too. The pacer sets
  twice its budget, and only while it has one. For streams set what the uplink
  takes, less five in a hundred: a server is told that number, elsewhere the
  budget is the best there is.
- **Do not charge streams against `R`**, and leave them out of the pacer. Each
  link's session measures its path and paces itself.
- `egress_age_ms` does not count streams. They wait with their session, not in the
  queue: `bulk_stats(&link)` has `queue_us` for that.
- Set too high, nothing breaks. It is then as without a rate.

## 6. Choose the quality

`bulk_stats(&link)` tells the encoder what the path does. `rate` is what the path
takes, also while the call leaves room (before `0.36.0+ciris.1` it was then only
what the call sent). Over a radio it can be the rate of a short turn, which is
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
after some seconds. So say it before: `Carries` lets more follow its two
numbers, and older nodes ignore that. Send pictures as streams to an end that
said so, and as today to the others. A tree can hold both.

## What is still missing

| | until then |
|---|---|
| **The viewer's say.** The receiving end can't tell its senders how to share its downlink: they make room for what is more important, and share evenly what is not. | The parent decides, by the child's policy. |
| **Who gets how much.** Ranks say who goes first, not that the camera of somebody nobody looks at should be smaller. | Edge chooses the layers, from `rate` and `queue_us`. |
| **Relays that know ranks.** A transport node between two ends has one queue. Pictures beside a file at full speed through it take 6 ms, the slowest 35. | A rate at the sender, below what the relay passes on. |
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
  `cargo test --release -p leviculum-std --test high_rate_bench -- --ignored --nocapture`.
