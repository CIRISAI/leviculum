# Edge: which handle for what

For whoever reworks CIRISEdge on leviculum. Edge decides whom it trusts, what its
user has agreed to and what is needed first. leviculum moves the packets, and this
is where it asks Edge or takes its word. Edge's files are named as in Edge 47.10.0.

**Pin** `tag = "v0.36.0+ciris.3", version = "0.36"` for `leviculum-core` and
`leviculum-std`; everything on this page is in it. No line of Edge has to change for
the pin itself. What comes later comes as additions.

**Then read**
- [Edge: pictures and files on streams](streams-in-edge.md), for calls and files;
- [What is on, and what a host turns on](../concepts/what-is-on.md), for every switch
  and what it is without a word from the host.

## The handles

| Edge decides | with | Edge 47.10.0 |
|---|---|---|
| **Who gets in** | | |
| Whose link request is answered | `set_link_admission()`: a rule that sees the address, the interface, the hops and the destination, before a key is made. It cannot see who it is: that comes with the handshake | not used. Its limits (`src/mesh/admit.rs`) start when a link is up, and by then the node has made the keys |
| How many may come from one address | `max_connections_per_source` in the server's `InterfaceConfig` | WebSocket has it. TCP has not: the 17th connection from one address is refused, so an office behind one address is full at 16 |
| **What they may use** | | |
| The way through this node | `enable_transport`, and `set_forward_admission()` with a limit for each link | the first only |
| The node's address | `accept_direct_link()`, `show_direct_link_address()`, `retire_direct_link()` | used |
| The router's ports | `set_port_mapping()`, `set_punch_port_mapping()` | used |
| Whether anybody hears that a destination exists | `Destination::never_announced()`, dialled with `connect_toward()` | not used |
| **What goes first** | | |
| Which picture, before what, until when | `open_bulk_with()` with `priority`, `group` and `within`; `set_priority()` later | `LinkLayer::open_stream` is there, nothing calls it |
| Sound before pictures | `try_send_unordered_as(…, MediaKind::Audio)` | not used: a datagram has no rank |
| What the uplink takes | `set_egress_rate()` | in effect never set, so nothing below has an order: packets wait in the kernel or the router as they came |
| **What it sees** | | |
| What a path takes, and how long its queue is | `bulk_stats()` | not used. The call measures by its own reports |
| That a peer takes nothing more | `NodeEvent::PeerCongested` | not heard |
| That somebody floods the node | `plane_stats().key_work_shed_total`, or `publish_metrics()` for all counters | not used |

## In this order

1. **Move the pin.**
2. **Decide how a stream is sealed** ([why](streams-in-edge.md#2-the-seal-comes-first)).
   Everything about streams waits for it, and it concerns CIRISVerify and the
   constitution too.
3. **Files onto streams of rank 3.** Today they are messages of the Channel, which go
   ahead of everything, sound too.
4. **Set the uplink's rate, in one place.** `LayerEgress` in `src/mesh/node.rs` leaves
   `set_egress` empty, and `pace_loop` there passes on `None`, which would clear it.
   Not before 3: with a rate, the files would push the sound back. And once it is
   set, leave one set: a node on `0.36.0+ciris.3` whose rate is taken away again can
   drop what it passes on for others. The next version has that right.
5. **Pictures onto streams**, with the rank by whom the viewer looks at. Say it to the
   other end in `Carries`, and keep the old way for those who do not say it. That goes
   for files as well: Edge 47.10.0 takes streams and reads none, without a word.
6. **Mark the sound**, once the pictures have left the datagrams. Before, it would
   overtake them, and the seal refuses what is more than 128 behind.
7. **Strangers**: the rule for link requests, and the limit for TCP.

## What Edge can then leave to leviculum

- Cutting a picture into parts, keeping copies, asking again (`src/call/parts.rs`).
- Spreading the bytes over time (`src/mesh/pace.rs`): a stream goes at the speed that
  its path has, and gives way by its rank, also between peers.
- Finding out what a path takes, from the far end's reports.
- Messages in pieces with their own repeats (`src/transport/frame_fragment.rs`), for
  what is long: a stream takes any length, and nothing waits behind it. Rows need no
  order among each other, so each long one can have a stream of its own.

The first three stay for as long as a peer has none of this.

## What is missing here

| Edge cannot say yet | Until then |
|---|---|
| "I trust this neighbour": that it is not limited like a stranger | nobody is limited by neighbour yet. That comes with the next version, and this with it |
| "Block this address" or "this identity" for a time | the rule for link requests refuses them; Edge ends the links |
| "End this link that I pass on" | no more than a limit when it begins |
| "This I need first", from the end that receives, and "my line takes so much" | Edge's own messages to the senders |
| "Find out what the uplink takes" | `set_egress_rate()` with what Edge measured or was told |

`NodeEvent` gets new kinds without a new major version, so a `match` on it needs its
arm for the rest.
