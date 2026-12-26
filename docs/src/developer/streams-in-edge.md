# Edge: pictures and files on streams

For whoever works on CIRISEdge: what `0.35.0+ciris.8` offers a call, where it
goes in Edge's code, and what is still missing for a call with many people.
Edge's files are named as they are in `c170d113` (`video/47.9.0`).

## What gets better

Edge cuts a picture into chunks, the chunks into datagrams, and asks again for
what was lost (`src/call/parts.rs`). Pictures go in the order in which they
were made, spread by a fixed number of bytes a millisecond, and nobody knows
what the path takes.

A [bulk stream](../concepts/bulk-streams.md) does this below Edge. With one
stream for each picture and layer:

- a picture arrives whole, or its reader is told that it was given up. A lost
  packet is repaired in about a round trip, and only its own picture waits;
- a picture waits for no other, and for no file;
- when the path is full, the priority decides what goes first;
- the path is measured: its rate, its round trip, its loss. What waits in it
  stays near 25 ms.

Between two nodes on one machine, a picture of 160 kB, 60 times a second,
arrives in 2 ms, through a relay in 3. With a file at full speed on the same
link it takes 2 to 8 ms on a direct path, over TCP or over a WebSocket.

Sound stays in datagrams: a sound chunk fits one, and nobody wants it late.
Sealing and signatures stay as they are.

## 1. Move the pin

Take the newest commit of the branch `rc/0.35.0+ciris.8`, for both
`leviculum-core` and `leviculum-std`, and run
`cargo update leviculum-core leviculum-std`. Edge builds with it as it is: no
source line has to change.

To try it without touching `Cargo.toml`, a `[patch]` on the command line works
only after the same `cargo update` with the same patch. Until then `Cargo.lock`
still names the old commit, and Cargo leaves the patch unused with no more than
a warning.

What else comes with it is in the changelog under `0.35.0+ciris.8`.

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
    #[error("link_stream_failed")]
    Failed,
}

#[async_trait::async_trait]
pub trait StreamOut: Send {
    /// Append `bytes`. Waits while the path holds as much as it can use.
    async fn write(&mut self, bytes: Vec<u8>) -> Result<(), StreamError>;
    /// Nothing more comes. Returns once the far node has all of it.
    async fn finish(&mut self) -> Result<(), StreamError>;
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

/// `rank`: 0 ahead of the link's other streams, 3 behind them.
async fn open_stream(&self, _link: LinkHandle, _meta: &[u8], _rank: u8)
    -> Result<Box<dyn StreamOut>, StreamError> {
    Err(StreamError::Unsupported)
}

/// The streams far ends open. Taken once.
fn take_streams(&self) -> Option<mpsc::Receiver<Box<dyn StreamIn>>> {
    None
}
```

Over leviculum they are a few lines each (`src/mesh/rns/streams.rs`):

```rust
struct Out(BulkWriter);

#[async_trait::async_trait]
impl StreamOut for Out {
    async fn write(&mut self, bytes: Vec<u8>) -> Result<(), StreamError> {
        self.0.write(bytes).await.map_err(why)
    }

    // `BulkWriter::finish` takes the writer; `shutdown` is the same and leaves
    // it here, to be given up if the wait takes too long.
    async fn finish(&mut self) -> Result<(), StreamError> {
        self.0.shutdown().await.map_err(|e| match e.get_ref() {
            Some(e) => e.downcast_ref().copied().map_or(StreamError::Failed, why),
            None => StreamError::Failed,
        })
    }

    fn give_up(self: Box<Self>, code: u32) {
        self.0.reset(code);
    }
}
```

`open_stream` is `node.open_bulk_with_priority(&id, meta, rank)`. Reading is
`BulkReader::chunk()`. One task, started in `RnsLink::new`, takes every stream
from `node.bulk_incoming()`, finds its link's handle in the table and passes it
on. It has to run from the start: a node that takes no streams refuses them.

## 3. Send a picture

One stream for each picture, layer and child link. Its `meta` is the header all
its units share: stream, epoch, codec, layer, capture time. Its bytes are the
units as `HopLink` seals them, each with its hop counter and its length before
it. `divide`, the copies kept to send again and the asks fall away.

```rust
/// One picture of one layer to one child, by `by` or not at all.
async fn send_picture(
    layer: &dyn LinkLayer,
    to: LinkHandle,
    meta: &[u8],
    rank: u8,
    units: Vec<Vec<u8>>,
    by: Instant,
) -> Result<(), StreamError> {
    let late = StreamError::GivenUp(LATE);
    let open = timeout_at(by, layer.open_stream(to, meta, rank));
    let mut stream = open.await.map_err(|_| late)??;
    let whole = timeout_at(by, async {
        for unit in units {
            stream.write(unit).await?;
        }
        stream.finish().await
    });
    match whole.await {
        Ok(done) => done,
        Err(_) => {
            stream.give_up(LATE);
            Err(late)
        }
    }
}
```

- **Give up by name.** Cancelling the wait alone is not enough: a stream whose
  end was handed over goes on to it. `give_up` takes back what was not sent.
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

Rank 0 goes before rank 1 whenever both wait, down to nothing for rank 3.
Streams of one rank take turns. The rank is fixed when a stream opens, so a new
speaker counts from the next picture on.

A relay knows from each child's `LayerPolicy` what it wants to see; who the
child looks at belongs in there too, and gives the rank.

Files belong on streams as well, at rank 3. As resources they share the node's
one thread and its queues with the sound, and are ten times as slow.

## 5. The rate

Streams do not go through the pacer, and need not: each link's session paces
itself. Do not charge them against `R`. With a rate set (`set_egress`) they
take what control, sound and datagram video leave of it, and `egress_age_ms`
does not count them.

`bulk_stats(&link)` tells the encoder what the path does. `rate` is the highest
rate at which bytes were delivered of late: what the path takes while it is
full, and less than that while the call leaves room. So raise the encoder in
steps while pictures arrive in time, and lower it to under `rate` when one was
given up or `finish` takes longer from picture to picture.

Once the pictures have left the datagrams, sound can be tagged:
`try_send_unordered_as(…, MediaKind::Audio)`. It then goes ahead of everything
but control.

## 6. Agree on it

A peer without streams ignores them, and `open_stream` says `Unsupported` only
after some seconds. So say it before: `Carries` lets more follow its two
numbers, and older nodes ignore that. Send pictures as streams to an end that
said so, and as today to the others. A tree can hold both.

## What is still missing

| | until then |
|---|---|
| **Rank between links.** A rank counts within a link. On one uplink, the pictures to one child and a file to another share evenly. | Hold files back while a call runs, or set a rate. |
| **Older pictures first.** Two pictures of one rank take turns, and on a full path both are late. | Two or three in flight for each layer. |
| **A deadline the engine keeps**, so that no timeout is needed around the calls. | `send_picture` above. |
| **The viewer's say.** The receiving end can't tell its senders how to share its downlink. | The parent decides, by the child's policy. |
| **Relays that know ranks.** A transport node between two ends has one queue. Pictures beside a file at full speed through it take 20 ms, at worst 1.5 s. | Calls and files on separate links do not help here; a rate does. |

They come to the same branch as additions; nothing above changes. In this
order: deadline and older first, rank between links, the viewer's say, relays.

## Check it

- Time each picture from its capture until `next()` returns `None`, at the
  viewer, and count those given up. Mean values hide what people see: look at
  the longest of a minute.
- Once with a file on the same link, once with one on another link.
- `lost_bytes` over `sent_bytes` in `bulk_stats` says whether the path or the
  sender is at fault.
- For comparison, without Edge:
  `cargo test --release -p leviculum-std --test high_rate_bench -- --ignored --nocapture`.
