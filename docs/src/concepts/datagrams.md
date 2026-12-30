# Datagrams

A datagram is one packet over a link, sent once (`+ciris`, leviculum#102). It is
for sound, and for whatever else is worth nothing once it is late. Nothing is
acknowledged or sent again, and none waits for an earlier one. The link encrypts
it like everything else.

```rust,ignore
use leviculum_std::egress::MediaKind;

// Sending. It never waits; an error means: drop this one.
let fits = node.link_datagram_mdu(&link_id);
let number = link.try_send_unordered_as(&sound, MediaKind::Audio)?;

// Receiving, among the node's events.
NodeEvent::LinkDatagramReceived { link_id, sequence, data } => player.put(sequence, data),
```

| Call | |
| --- | --- |
| `LinkHandle::try_send_unordered(&bytes)` | Sends, and returns the number it went under. Never waits: `SendError::Busy` if the node has no room for more work. |
| `LinkHandle::send_unordered(&bytes)` | The same, but waits for that room. |
| `try_send_unordered_as`, `send_unordered_as` | The same with `MediaKind::Audio` or `MediaKind::Video`. Without it the link's kind counts (`set_link_egress_class`), and without that it is video. |
| `ReticulumNode::link_datagram_mdu(&link_id)` | How many bytes fit into one: what the link carries in a packet, less four. |
| `ReticulumNode::link_datagram_stats(&link_id)` | How many were sent, received, refused, repeated, too late, and dropped because the host was behind. |

What does not fit into one packet is better sent as a
[stream](bulk-streams.md), which can have a time after which it is worthless as
well (`BulkOptions::within`). A picture is that, in most cases.

## What arrives

Each has the sender's number for this link. It counts up by one and starts again
after 4,294,967,295. A gap is one that was lost or is still on its way, and a
number smaller than the last is one that comes late. What to do with either is
the host's decision.

None arrives twice. One that is 64 or more behind the newest is not delivered.

## Where one is lost

- **On the way.** The sender does not hear of it.
- **At the interface**, if that is full. It is dropped at once, and counted
  (`DropReason::DatagramShed`), and does not hold up what comes after it.
- **In the uplink queue**, if it has waited there for longer than 800 ms.
  `set_egress_media_age_bound` changes that for each kind.
- **At the host**, if it does not keep up with its events. Datagrams leave a
  quarter of the room to other messages, so they never push one of those out.

## Who goes first

Sound goes ahead of pictures, both ahead of files, and only the most important
streams (priority 0) come between the two. That holds in the node's own queue,
and so only once the node knows what its uplink takes. It is told
(`set_egress_rate`, nine tenths of it), or asked to find it out (`find_egress_rate`),
which needs streams to several peers. Datagrams alone do not show it. How the queue
works is in `docs/egress-scheduler.md`.
Streams count the datagrams of all links and leave them their room, with that rate
or without.

## Both ends

The peer has to run this fork, from `0.34.0+ciris.2` on. Another implementation
drops a datagram without reading it, and the sender does not hear of that. For a
peer whose version is not known there is `LinkHandle::try_send_timed`: a message
that is sent again until its time is over, from `0.33.0+ciris.1` on.
