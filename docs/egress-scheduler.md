# The egress scheduler (+ciris)

One queue per node between the core's `dispatch_actions` and the interface
channels. It gives what a node sends a priority order, a pacing rate that the
owner sets or the node [finds out](#finding-the-rate), and a staleness bound for
live media. It is always on, and has no runtime off switch. Instead it has a
property, held by unit witnesses: with nothing queued it adds no delay and no
reordering, and without a rate it never queues.

Code: `leviculum-core/src/egress.rs` (the class read from the header),
`leviculum-std/src/egress.rs` (the queue, the pacer, the pump),
`leviculum-std/src/egress/lanes.rs` (the streams in the queue),
`leviculum-std/src/egress/ports.rs` (how their packets get there),
`leviculum-std/src/egress/room.rs` (how much of them waits there),
`leviculum-std/src/egress/found.rs`, `leviculum-std/src/egress/wire.rs`,
`leviculum-std/src/interfaces/unsent.rs`, `leviculum-core/src/bulk/uplink.rs` and
`leviculum-core/src/bulk/uplink/fit.rs` ([finding the rate](#finding-the-rate)),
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

A file also has something in the queue at the moment when the pictures there have gone
and their session has been called for more. What is less urgent waits for that one then,
5 ms at the most, and on Windows until the next time that a timer fires there. So a file
takes nothing of the pictures, also when the node makes up for a timer that was late
([Pacing](#pacing)). What the floor gives it goes all the same.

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

`ReticulumNode::set_egress_rate(Some(bits_per_second))` paces everything the
node's network interfaces send; `None` (the default) takes a rate back at any
time, and then the node paces nothing, unless it [finds one](#finding-the-rate).
A token bucket lets a frame go when its balance is not negative; a frame larger
than the balance goes and the debt is paid before the next. While nothing waits
it holds 1 ms of the rate (at least 1500 bytes): what goes at once stands at the
line, in the way of whatever comes next. While something waits it holds 20 ms,
so that a pump that the timer woke late can catch up, and 2.5 ms of a rate that
was found out, which is nearer to what the line takes. What waits for a
connection that takes nothing does not count. Most timers are late by a
millisecond or two. On Windows they fire every 15.6 ms, unless the program asks
the system for more. So there the rate holds over two or three of these, and up
to 16 ms of it go at once. The rate counts the frames as handed to the
interfaces: IFAC included, HDLC/IP/UDP/TCP overhead not. So nine tenths of the
uplink is right. A frame that has to wait is sent by a pump task, one per node,
on the node's own runtime, alive only while something is queued.

## Finding the rate

`ReticulumNode::find_egress_rate(true)` lets a node that was told no rate look for one.
**It is off unless a host asks for it**: what it brings beside other traffic has not been
measured to the end (leviculum#138). `egress_rate()` says what it found. A rate that the
host sets goes first, and `set_egress_rate(None)` leaves a found one as it is.

**What it goes by.** Each session of streams knows how long its packets stood in
queues on the way. The node knows how much it had put on the wire before each of
them, over all its interfaces and in the order in which they really left
(`leviculum-std/src/egress/wire.rs`). Packets to several peers that stood in one queue
at the same time stood at the uplink.

A packet is through there when all is that came before it: what the node had sent by
then, and what others had until it left. So how long it was on its way goes up in a
straight line with the one and down with the other, and the lines that come closest to
what all these packets say tell two things: how much the uplink takes, and which part
of that the node has (`leviculum-core/src/bulk/uplink/fit.rs`). It takes 50 to 300 ms
of a queue for that, and a node that sends now more and now less, as a call does. A
packet that waited somewhere else as well, as on its peer's own line, is far off the
lines and does not count. So one peer that is slow, or lies, misleads nobody.

From then on the node sends 2 % less than that, and less while a queue is left, and
tries now and then with a few packets whether the line takes more.

**When somebody else uses the same line.** A queue that lets less through than the
line took before has one of two reasons. Either the line has become slower: then the
node has to send less. Or somebody else sends through it as well: then it must not, for
what it leaves they take, and a call beside a large upload would starve.

If all packets of the last 300 ms together say that nobody else is there, that holds,
and the limit follows at once. Beside others they rarely say anything for certain, and
then the node asks with a burst: as many packets as the line takes in 12 ms, all at
once. Between packets that go one by one those of others come in, and between these
none do. If the burst comes through more than 8 % faster than what went before it,
somebody else is there, and as fast as it came is what the line takes. The node keeps
to that, and asks again every two seconds.

One burst can be wrong: a TCP connection may have held it back for a moment, and packets
that were lost look as if they had come through at once. So if it says that the line
takes clearly more than was known, or that nobody else is there and it takes less, the
next one has to say so too. Beside others a limit never goes down for good because of a
burst.

Until it has the answer the node sends as much as came through lately, for a quarter of
a second at the most, and no less at all if others were there a moment ago. If in doubt
it goes by the higher figure. One that is too high costs what having no rate costs. One
that is too low starves a call.

**What a TCP connection holds back.** A connection whose window is full keeps what it was
given in the system, and that has not left. On Linux and Android the node asks the
system how much that is, for TCP and WebSocket, and such a packet counts when it goes
(`leviculum-std/src/interfaces/unsent.rs`). Elsewhere it counts when it is written, which
is less exact.

**Where it does nothing.**

- With one peer alone, or several behind one address: the queue may be on their line.
  The node only begins to count when its sessions send to a second one, so a relay, or a
  single transfer, has no work with it.
- To peers in the same network, for that does not go through the uplink.
- With datagrams alone: only streams are looked at.
- Over serial lines, radio, pipes and local sockets.
- On a line that takes more than 2 Gbit/s.
- When the rate has held up nothing for three seconds. It is dropped then, and looked
  for again when a queue shows.

**Where it does harm.** On a line that wavers, sounds and pictures wait longer than
without it. And a call that needs more than nine tenths of the line, headers included,
has its pictures wait, because a tenth belongs to files (`set_egress_floor`).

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
- No rate, neither told nor found: nothing is ever queued. A full interface channel refuses the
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
in 20 ms if that is more); past it a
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
