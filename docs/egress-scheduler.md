# The egress scheduler (+ciris)

One queue per node between the core's `dispatch_actions` and the interface
channels. It gives what a node sends a priority order, an optional pacing
rate set by the owner, and a staleness bound for live media. It is always
on, and has no runtime off switch. Instead it has a property, held by unit
witnesses: with nothing queued it adds no delay and no reordering, and with
no rate set it never queues.

Code: `leviculum-core/src/egress.rs` (the class read from the header),
`leviculum-std/src/egress.rs` (the queue, the pacer, the pump),
`leviculum-std/src/egress/lanes.rs` (the streams in the queue),
`leviculum-std/src/egress/ports.rs` (how their packets get there),
`leviculum-std/src/egress/room.rs` (how much of them waits there),
`leviculum-std/src/egress/found.rs` and `leviculum-core/src/bulk/uplink.rs`
([finding the rate](#finding-the-rate)),
`leviculum-std/src/driver/egress.rs` (the node API), and
`LinkHandle::send_unordered_as` in `leviculum-std/src/driver/stream/datagram.rs`.

## Why

Under a capped uplink (edge's mesh bench, 300 kbit/s) live call media arrived
6 to 19 s late. Everything a node sent went straight into its interface
channels and from there into the kernel's socket queue, in arrival order. A
sender-side budget above leviculum (edge 45.3) fixed most of the video
latency, but three things are below its reach:

1. **The first burst.** In the first second of a sudden cap about 450
   packets (7.7 s of queue) reached the kernel FIFO before anyone could
   react, and nothing can recall them from there.
2. **Loop delay.** The owner's only backlog signal was a Channel round trip,
   which sees a queue only after the queue's own depth, so a budget built on
   it oscillates.
3. **Unbudgeted bytes.** leviculum's own proofs (about 28 kbit/s for a
   member's inbound control) and the rest of a Resource transfer already
   started.

With the scheduler, frames wait in a queue that knows their class instead
of in a FIFO that does not: a rate set below the cap keeps the kernel queue
short, the queue's depth can be read directly, and every byte the node
sends is in it.

## Classes

The class is read in `dispatch_actions` from the wire type and the context
byte, before the IFAC wrap masks the header, and handed to the interface
beside the frame (`Interface::hint_next_frame`, next to the journey tag).
IFAC'd interfaces are therefore scheduled exactly like the others. Nothing
is decrypted and nothing is added to the wire. What kinds there are, and what else
follows from each, is in `docs/src/concepts/traffic-rules.md`.

| Header | Core `FrameClass` | Scheduled as |
|---|---|---|
| DATA, Channel / Request / Response / plain / anything else | Control | Control, or the link's hint |
| PROOF (delivery, LRPROOF, resource proof) | Proof | Proof |
| LINKREQUEST; DATA LRRTT / LinkIdentify / LinkClose / Keepalive | LinkSetup | LinkSetup |
| LINKREQUEST or plain DATA for a Single destination that has made a hop | Announce | Announce |
| DATA Datagram (leviculum#102) | Media | Audio or Video |
| ANNOUNCE (path responses too); a path request | Announce | Announce |
| DATA Resource, ResourceAdv/Req/Hmu/Prf/Icl/Rcl | Bulk | Bulk |
| DATA Bulk (`0xF1`, a packet of [streams](#streams)) | Bulk | Bulk at a relay and on an interface with an access code; else by the priority of what is in it |

The order, highest first: **Control and Proof** (one tier, oldest first
between them), **LinkSetup**, **Audio**, **Video**, **Announce**, **Bulk**.
Within a class, FIFO.

The header cannot tell a Channel on an A/V link from one on any other link,
nor audio from video, so the owner says so, without any wire change:

- **Per link**, `ReticulumNode::set_link_egress_class(link, Some(class))`:
  the link's Control frames are scheduled as `class`; with `Audio` or `Video`
  its datagrams default to that kind. Proofs, link setup and resource frames
  keep their own class. Forgotten when the link closes.
- **Per send**, `LinkHandle::send_unordered_as(data, MediaKind::Audio)` (and
  `try_send_unordered_as`) for a datagram, and
  `LinkHandle::send_as(data, EgressClass::Bulk)` (and `try_send_as`) for a
  Channel message: the frame is tagged by a fingerprint of its bytes (its
  length and the head of the token's random IV), looked up once when it
  reaches the scheduler. So one link can carry urgent control (Control) and
  bulk replication (Bulk) apart. A Channel frame sent as a media class is
  still never dropped by age. A Resource needs no hint: its frames are Bulk
  by their context.

An untagged datagram on an unmarked link is Video.

## What a relay passes on for strangers

A packet that has made a hop is not this node's own. If it is a link request, or
sealed for a destination, it belongs to no link: whoever sent it needed nobody's
consent (`FrameHint::passing`, leviculum#48). A relay puts those with the
announces, behind every call that goes through it, and lets them in as follows:

- 32 KiB of them a second, and as many at once, go where at least a quarter of an
  interface's channel is free. That is about 300 link requests, so a call can
  begin while a file fills the channel up to its half.
- What is more than that goes where three quarters are free and, if a rate is set,
  nothing waits.

What finds no room is dropped and counted (`dropped_packets` of Announce). It is
not refused: the driver tries again what was refused, before anything that comes
later, and takes an interface that refuses for one whose peer has stopped
(leviculum#66), whose calls it then drops as well.

## Streams

[Bulk streams](src/concepts/bulk-streams.md) have a priority of their own,
from 0 to 3. In the queue each stands beside the class that has its use, and
sound before all of them:

| Priority | Goes with |
|---|---|
| 0 | nothing: after Audio, before Video |
| 1 | Video |
| 2, the usual one | Bulk |
| 3 | nothing: after everything else |

What stands side by side goes oldest first. Of streams in a `group` the one
opened first goes first, whichever peer it is for: the pictures of one moment
for twelve viewers leave one after the other, each of them whole, and not a
twelfth of each at a time.

The packets of one link keep their order, for the session takes one that a
later one overtook for lost. So a packet that is urgent takes along those of
its session that wait before it. They are few. All sessions of a node together
have no more in the queue than what leaves in 2.5 ms, once for calls (priorities
0 and 1) and once for files (2 and 3), and one packet in any case. The rest
waits with its session, where what is written next can still overtake it. So a
sound or a picture does not wait for a file of the same link that was written
first.

A packet finds room there if little waits of what goes before it or with it.
What is urgent does, however much else there is. A session that finds none is
called as soon as half of the room is free, the one with the most urgent packet
first. A file keeps its place in line while something more urgent of its link goes in
between. What waits for a connection that takes nothing at the moment keeps nobody
waiting whose own does.

What waits here has not been sent as far as the session is concerned. It is
told when each packet left, and for how long others went before it, and takes
neither for a path that is slow. A file to one peer therefore gives way at once
when a picture for another comes, and takes the whole uplink between two
pictures.

This works where the queue is. **Set the rate to nine tenths of what the uplink
carries.** With a higher one, or with none, packets wait in the kernel or in
the router, which know nothing of priorities; then a file makes room only by
sending less. On Linux and Android the kernel holds 256 KiB at the most of what a
TCP or WebSocket connection was given and has not sent (`UNSENT_MAX` in
`leviculum-std/src/interfaces/tcp.rs`), instead of megabytes.

On an interface with an access code the node masks the packets. They take
their turn as Bulk, whatever the stream's priority is.

## The floor

Strict priority would let a full load of media starve Announce and Bulk.
The two together, and with them the streams of priority 2 and 3, are
guaranteed a share: every byte sent from a higher class
earns them `share / (100 - share)` bytes of credit (default share 10 %, so
they get a tenth of what is sent), and credit also accrues with time at an
absolute minimum (default 4 kbit/s, capped at the rate). When their head
frame is covered by the credit it goes ahead of everything else. Credit
banks no more than one frame (at least 1500 bytes) while they wait, so the
floor is a share, not a burst. `ReticulumNode::set_egress_floor`.

## Pacing

`ReticulumNode::set_egress_rate(Some(bits_per_second))` paces everything
the node's network interfaces send; `None` (the default) paces nothing, and
takes a rate back at any time. A token bucket lets a frame go when its balance
is not negative; a frame larger than the balance goes and the debt is paid
before the next. While nothing waits it holds 1 ms of the rate (at least 1500
bytes): what goes at once stands at the line, in the way of whatever comes
next. While something waits it holds 10 ms, so that a pump that the timer woke
late can catch up. The rate counts the frames as handed to the interfaces: IFAC
included, HDLC/IP/UDP/TCP overhead not. So nine tenths of the uplink is right.
A frame that has to wait is sent by a pump task, one per node, on the node's own
runtime, alive only while something is queued.

## Finding the rate

`ReticulumNode::find_egress_rate(true)` lets a node that was told no rate find
one. **It is off unless a host asks for it.**

Each session of streams knows how long its packets stood in queues on the way,
and the node how much it had sent before each of them. Packets to several peers
that stood in one queue at the same time stood at the uplink, and what that let
through meanwhile is how much it takes. The node then sends 2 % less, and less
than that while a queue is left, and tries now and then with a few packets
whether the line takes more. Peers in the same network are left out: what goes to
them does not go through the uplink.

It helps where a node with several peers has a line to itself. Where it does not:

- **Somebody else's upload on the same line.** The node takes up to half a second
  to see that the queue is not its own, and holds pictures back until then. A call
  loses more by that than it gains. This is why it is off.
- One peer alone shows nothing, and neither do datagrams: only streams are looked
  at.
- When a line falls to less than half at once, or takes more than twice as much
  as before, the node goes on without a rate for some seconds.
- Several peers that lie together can make a node send too little.

`egress_rate()` says what was found. A rate that the host sets goes first.

## Head-drop by age

A datagram older than its class's bound when it reaches the head of the
queue is dropped and counted, never sent (default 800 ms for both Audio and
Video, the live-media staleness budget;
`ReticulumNode::set_egress_media_age_bound`). Only a frame the header said
is a datagram is ever dropped by age. Control, Proof, LinkSetup, Announce,
Bulk, and a Channel frame a link hint moved into a media class, never are.

## The depth reading

`ReticulumNode::egress_depth() -> EgressDepth`: the rate in force, and per
class the queued packets, the queued bytes and the age of the oldest queued
packet. `egress_stats() -> EgressStats`: per class the packets and bytes
sent, dropped (by age, because their interface went away, or for want of room if
they pass through for strangers) and refused,
plus how many frames went straight through and how many waited. Both are
copies taken under the scheduler's lock in one pass, with no allocation.
Packets of streams count as Bulk in both, whatever their priority.

## Idle means no change

- Nothing queued for the frame's interface at its class or above, and (with
  a rate) nothing queued anywhere at its class or above, the bucket not in
  debt and the floor not due: the frame goes to the interface channel on the
  same call, in order. Witness: `idle_adds_no_delay_and_no_reordering`.
- No rate: nothing is ever queued. A full interface channel refuses the
  frame with `BufferFull` exactly as before, so the driver's retry queue,
  the datagram shed (leviculum#102) and the per-peer circuit breaker
  (leviculum#66) see what they saw. Witness:
  `no_rate_leaves_throughput_unchanged` (the scheduler accepts and refuses
  exactly what a bare `try_send` would).

## Interfaces: what is observable

The scheduler respects each interface channel's backpressure: it never
hands a channel more than the channel takes. A frame the channel refuses
under a rate stays at the head of its queue, the interface is skipped for
2 ms, and order holds (`a_full_channel_holds_frames_in_order`). A queue is
bounded per interface and class (256 KiB for Control, Proof and LinkSetup,
128 KiB per media class, 64 KiB for Announce, 256 KiB for Bulk, or what leaves
in 10 ms if that is more); past it a
frame is refused with `BufferFull`, so a peer that stops draining is refused
and its breaker opens as before, rather than growing the heap. Streams have no
bound of their own here: each session is told how much it may queue, and waits.

What the scheduler can and cannot see, per kind:

| Kind | Observable | Not observable |
|---|---|---|
| TCP and WebSocket | channel occupancy; the connection takes no more while the kernel holds 256 KiB that it has not sent (on Linux and Android; elsewhere while its send buffer is full), and the channel fills up behind it | the bytes in the kernel send buffer (`SIOCOUTQ` is not read), anything past the host |
| UDP | channel occupancy | the socket's `send_to` almost never blocks: the qdisc, the NIC and a bottleneck past the host are invisible, so pacing is the only control |
| Punched direct UDP | as UDP | as UDP; and its punch, ack, MTU-probe and keepalive frames are written by the interface task itself and bypass the scheduler (one small frame per keepalive interval) |

Exempt, and sent as before: serial, RNode, KISS, BLE, pipe and local IPC.
The radios carry their own airtime credit and high/normal queue, and pacing
a loopback client at the uplink's rate would be wrong. TCP, WebSocket, UDP
(punched too), I2P, Auto, byte-channel and unknown kinds are scheduled.

## Known limits

- Channel retransmits are scheduled as Control: a retransmit is encrypted
  afresh, so the per-send hint (keyed by the first frame's bytes) does not
  survive it. Safe (Control is never dropped), but not shaped. A Resource
  is always Bulk; a class for a Resource, or retransmits that keep their
  class, would need the core to stamp every frame it emits (deferred).

- The class of a frame the driver's retry queue re-sends after `BufferFull`
  is read again from its bytes; on an IFAC'd interface those are masked, so
  it is scheduled as Control (never dropped).
- A per-link hint is keyed by the link's wire id. After an establishment
  retry the initiator's events keep the first id; the hint is resolved
  through `wire_link_id` when set, but the close event names the first id,
  so a re-keyed link's hint stays until the bound (4096) or until cleared.
- Frames queued when the node stops are dropped with the scheduler.
- There is no test-only shaping seam in the production crates; the witnesses
  drive the scheduler with explicit instants.
