# Edge: which handle for what

For whoever reworks CIRISEdge on leviculum. Edge decides whom it trusts, what its
user has agreed to and what is needed first. leviculum moves the packets, and this
is where it asks Edge or takes its word. Edge's files are named as in Edge 47.10.0.
The rebuilt Edge does much of this already. What it asked for on top is
[answered next](#edges-list-answered).

**Pin** `tag = "v0.36.0+ciris.7", version = "0.36"` for `leviculum-core` and
`leviculum-std`; everything on this page is in it. No line of Edge 47.11.1 has to
change for the pin itself. What comes later comes as additions.

**Then read**
- [Edge: pictures and files on streams](streams-in-edge.md), for calls and files;
- [What is on, and what a host turns on](../concepts/what-is-on.md), for every switch
  and what it is without a word from the host.

## Edge's list, answered

`docs/LEVICULUM_NEEDS.md` of the rebuilt Edge was written against `0.36.0+ciris.3`.
All of it is there now.

| Asked for | There is | What Edge can do with it |
|---|---|---|
| 1. A key of the host's for stream packets | `set_bulk_key(&link, &BulkKey::new(key))`, and `bulk_needs_key()` for the builder. [What it covers and what not](../concepts/bulk-streams.md#a-key-of-the-hosts) | Rather use `set_host_key()`, [which covers all of the link](#quantum-safe-links). For the streams alone: derive 32 bytes for it from the exchange that Edge makes on each link and set them at both ends where Edge changes its own keys, so after the handshake and again at a promotion. The first one goes before the first stream: until both ends have it neither hears the other's. Then ids, lengths, priorities and codes are under the hybrid key as well, and a refusal is the peer's word: rule S6 is no longer needed. Whether the contents still need Edge's own seal is for Edge to say. The key is the same exchange's; the cipher is AES-256-CBC with HMAC-SHA256, not AES-256-GCM |
| 2. A stream's number at both ends | `id()` of `BulkWriter` and `BulkReader`, and `open_bulk_numbered()`, which says it before the metadata is sealed | Bind a stream's key to it. It never comes twice on a link, so the window of numbers can go, and with it the refusal of a stream that waited too long |
| 3. A rate that can be taken away | `set_egress_rate(None)`, since `0.36.0+ciris.4` | `None` instead of 10 Gbit/s |
| 4. Who dialled, in a link request | `LinkRequest::dialled` | A budget of its own for a relay that this node dialled itself. Or say `vouch_for_link()` once it is known who is there |
| 5. Connections per source, in the builder | `max_connections_per_source(256)`, for every TCP and WebSocket server that was not told a number of its own | `add_tcp_server` and the other two instead of a whole `InterfaceConfig` |
| 6. The priority while a write waits | `priority_handle()` of a `BulkWriter`: a handle to keep apart from it | One call instead of three |
| 7. A file on the pictures' link, under a rate | All sessions share one short queue, and a file on the same link holds nothing up that is written after it. The bench has the case (`a_call_over_a_slow_uplink`, "a file for a viewer") | Nothing. [What it comes to](#a-file-on-the-pictures-link) |
| 8. A rate where the timer wakes late, as on Windows | Since `0.36.0+ciris.7` a node makes up at each wake-up for what it missed while it slept, up to 20 ms of the rate, and by priority. It asks the system for no finer timer. Edge's own case, pictures of 20 kB 25 times a second at 8 Mbit/s, takes 42 ms in the middle and 84 at the longest on the Windows machine of the fork's CI. At that rate a picture takes 20 by itself | Nothing. Set the rate there as elsewhere. Up to 16 ms of it then go at once |

New besides, without a word from Edge:

- A call goes on beside somebody else's upload on the same line
  ([what that comes to](../concepts/bulk-streams.md#beside-somebody-elses-upload)),
  also with a file on the link of the pictures, as Edge sends them, with priority 0 or 1.
- A stream over a long TCP or WebSocket line is at full speed after two seconds
  instead of ten.
- Whom a viewer looks at keeps all its pictures where the viewer's line does not carry
  everybody's, with priority 0 for that one and 1 for the others, as Edge gives them. That
  comes with the version after `0.36.0+ciris.7`; until then the calls push each other
  aside there. 1 and 2 would be no way around it
  ([why, and what it comes to](../concepts/bulk-streams.md#more-than-a-viewers-line-carries)).
- Pictures given up because they would be late no longer keep a place among the open
  streams. On a line that carries a third of a call they had taken all 1,024 within a
  minute, and then nothing could be sent as a stream on that link for many seconds. That
  comes with the version after `0.36.0+ciris.7` too.

### Quantum-safe links

New in `0.36.0+ciris.6`, and since `.7` the call waits for nothing. How Edge 48 goes
over to it is agreed on ([the plan](https://github.com/CIRISAI/leviculum/issues/137)).
Edge's seal (CC 5.3.3.10, E1) covers what Edge sends. Under
X25519 alone stays what leviculum sends by itself on the same link: the addresses for a
direct path, the numbers and lengths of messages and streams, the end of the link, and
every proof that a packet came in. The key that Edge's handshake makes can cover all of
that too ([how it works](../concepts/quantum-safe-links.md)), and nothing in the handshake
changes for it.

- **Derive 32 bytes from the session keys**, of both directions, as Edge does for its hop
  seal: with a label of their own, and Edge's own link id as the salt.
- **Give them to the node where the session keys are there**: `ResponderStep::Answer` at
  the end that was dialled, `InitiatorStep::Keyed` at the other. After a promotion give
  the next one from phase 1. The phase is the number that the node wants to have, the
  same at both ends:
  `node.set_host_key(&link_id, phase.into(), &HostKey::new(bytes))`. So it takes the
  place of `set_bulk_key()`, for streams are under this key too.
  That works because Edge runs its handshake once on a link. Were it ever run again
  there, the keys of the second would need numbers of their own.
- **Keep `bulk_needs_key()`**: no stream is opened or taken before there is a key.
- **Show no address before the key is in use.** Between two nodes that have it a direct
  path is proposed and accepted once `NodeEvent::LinkKeyed` has said `seals()`.
- **An Edge 47 knows nothing of the key.** Its link stays under its own, the event says
  `Unanswered` after eight seconds, and direct paths with it go on as they did.
- **Build the node with `links_need_host_key()` once there is no Edge 47 left.** It holds
  for all links of the node, and an address for a direct path is then refused with
  `NoHostKey` by leviculum itself. From then on close a link that is `Unanswered` for phase
  0: CC allows no way back to X25519 alone (rule 11). For phase 1 there is no need to,
  for the link stays under the key from phase 0, which is as safe (`host_key_state()` says
  which one it is under).
- **Edge's own seal stays** for what Edge sends. It numbers its frames, so that one that
  somebody has taken away is missed, and it is what CC asks for.

What this does not cover is what Edge says before it has the keys. The first frame on a
link, `CLNK`, has the destination of whoever dialled in it, so that somebody who breaks
X25519 later learns who talked to whom.

And handles that Edge has not asked for: `set_forwarded_link()`, `vouch_for_link()`
and `vouch_for_address()`, `find_egress_rate()`, `tcp_congestion_control()`. They are in
the table below.

### A file on the pictures' link

Edge's own case: 8 Mbit/s told, a picture 30 times a second whose bytes take 17 ms at
that rate, and a file. From the write to its last byte read, a picture takes this many
milliseconds in the middle, and at the longest:

| the file is | `0.36.0+ciris.4` | now |
|---|---|---|
| for the viewer, on the same link | 41, 51 | 20, 24 |
| for somebody else | 23, 29 | 19, 22 |
| not there | 8, 10 | 16, 17 |

The last row is no loss. Up to now a node that had been silent sent 10 ms of its rate at
once, so half of a picture was gone before its time. In the bench no line comes after
the node. On a real one that half stood in the router's queue, and a sound behind it.

## The handles

| Edge decides | with | Edge 47.10.0 |
|---|---|---|
| **Who gets in** | | |
| Whose link request is answered | `set_link_admission()`: a rule that sees the address, the interface, the hops and the destination, before a key is made. It cannot see who it is: that comes with the handshake | not used. Its limits (`src/mesh/admit.rs`) start when a link is up, and by then the node has made the keys |
| How many may come from one address | `max_connections_per_source()` of the builder for all servers, or in one server's `InterfaceConfig` | WebSocket has it. TCP has not: the 17th connection from one address is refused, so an office behind one address is full at 16 |
| From whom nothing is taken any more | `block_address()`, `block_identity()`, for a time or until Edge says otherwise | new |
| Who is let in where a stranger is not | `vouch_for_link()` as soon as Edge knows who is at the other end, `vouch_for_address()` for a seat whose address it knows; each for a time or until Edge says otherwise. The address is not blocked, has 64 places instead of 16, and gets into a server that is full. Behind a proxy, and for a private address, `vouch_for_link()` says `false` and does nothing: many may have that | new |
| How much one neighbour may send | `set_peer_limits()`, and `block_peers = no` for a server behind a proxy | new, and on without a word from Edge: see [what is new](#what-changed-for-edge-with-0360ciris4) |
| **What they may use** | | |
| The way through this node | `enable_transport`, and `set_forward_admission()` with a limit for each link; `set_forwarded_link()` changes it for one that is up | the first only |
| The node's address | `accept_direct_link()`, `show_direct_link_address()`, `retire_direct_link()` | used |
| The router's ports | `set_port_mapping()`, `set_punch_port_mapping()` | used |
| Whether anybody hears that a destination exists | `Destination::never_announced()`, dialled with `connect_toward()` | not used |
| **What goes first** | | |
| Which picture, before what, until when | `open_bulk_with()` with `priority`, `group` and `within`; `set_priority()` or a `priority_handle()` later | `LinkLayer::open_stream` is there, nothing calls it |
| Sound before pictures | `try_send_unordered_as(…, MediaKind::Audio)` | not used: a datagram has no rank |
| What the uplink takes | `set_egress_rate()`, nine tenths of it; or `find_egress_rate(true)`, and the node looks for it once its streams go to several peers (`docs/egress-scheduler.md` has how). That is off by default until it has been measured to the end (leviculum#138) | in effect never set, so nothing below has an order: packets wait in the kernel or the router as they came |
| How the system's TCP sends, under a call | `tcp_congestion_control("cubic")` of the builder, or in one interface's config. For a server whose system uses BBR, [which is bad for calls](../guide/configuration.md#calls-and-the-systems-tcp-ciris) | new |
| **Under which key** | | |
| What seals all of a link besides its own key, against a quantum computer | [`set_host_key()`, `links_need_host_key()`](#quantum-safe-links) | new |
| The same for its streams alone | `set_bulk_key()`, `bulk_needs_key()` | new |
| **What it sees** | | |
| What a path takes, and how long its queue is | `bulk_stats()` | not used. The call measures by its own reports |
| That a peer takes nothing more | `NodeEvent::PeerCongested` | not heard |
| That somebody floods the node | `NodeEvent::PeerBlocked`, `plane_stats().key_work_shed_total`, or `publish_metrics()` for all counters | not used |

## In this order

1. **Move the pin.**
2. **Decide how a stream is sealed** ([why](streams-in-edge.md#2-the-seal-comes-first)).
   Everything about streams waits for it, and it concerns CIRISVerify and the
   constitution too.
3. **Files onto streams of rank 3.** Today they are messages of the Channel, which go
   ahead of everything, sound too.
4. **Set the uplink's rate, in one place.** `LayerEgress` in `src/mesh/node.rs` leaves
   `set_egress` empty, and `pace_loop` there passes on `None`, which would clear it.
   Not before 3: with a rate, the files would push the sound back.
5. **Pictures onto streams**, with the rank by whom the viewer looks at. Say it to the
   other end in `Carries`, and keep the old way for those who do not say it. That goes
   for files as well: Edge 47.10.0 takes streams and reads none, without a word.
6. **Mark the sound**, once the pictures have left the datagrams. Before, it would
   overtake them, and the seal refuses what is more than 128 behind.
7. **Strangers**: the rule for link requests, and how many connections TCP takes from
   one address.

## What changed for Edge with 0.36.0+ciris.4

Nothing has to be changed for it. This happens by itself:

- **A neighbour that sends more than 1,000 packets a second that cost a key** loses
  what is more. What belongs to a link, so calls, files and messages, does not count
  ([the rules](../concepts/traffic-rules.md#what-one-neighbour-may-send)). A node can
  announce a thousand destinations when it connects, and another thousand each second
  after that. One with more has to take its time, or its neighbours need a higher
  `peer_key_work`.
- **An address that floods a server** is blocked for 10 minutes, then for longer, and
  Edge gets `NodeEvent::PeerBlocked` with the address. Behind a reverse proxy with a
  public address say `block_peers = no`, or everybody is blocked for one. A proxy
  inside the network is never blocked. Somebody who has the same address as others,
  that of a carrier, can keep them from connecting anew. Who is connected stays so.
- **Edge can block somebody itself**: an address, or the identity, which goes with a
  person from one address to the next.

A test that sends thousands of announces or link requests at once from one connection
needs `peer_limits(PeerLimits::new().key_work(0))`.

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
| "This one is a contact", of somebody who asks for a link through a relay that a flood comes through as well | nothing: it gets through by chance. A link that is up meets no limit |
| "My line takes so much", from the end that receives | Edge's own messages to the senders, as it already says whom its user looks at |
| "Find out what the uplink takes", on a line that others use as well | `set_egress_rate()` with what Edge measured or was told |

`NodeEvent` gets new kinds without a new major version, so a `match` on it needs its
arm for the rest.
