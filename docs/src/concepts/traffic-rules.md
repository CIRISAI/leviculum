# Traffic rules

What a node does with a packet depends on what kind of packet it is, and the
header says that. This page has every kind: who can send it, what it costs, when
its turn is, and how much of it a node takes (`+ciris`, leviculum#48).

`leviculum-core/src/traffic.rs#Traffic` is the same table in the code. What takes
packets in and what sends them asks there, and a test holds this page to it.

## The kinds

<!-- the kinds -->

| Kind | What it is | Who can send it | What it costs | On the way out |
| --- | --- | --- | --- | --- |
| `Announce` | says where a destination is; the answer to a path request is one too | anybody | a key, so it waits | 4 |
| `PathRequest` | asks for the path to a destination | anybody | little | 4 |
| `Tunnel` | says that a connection carries on where an earlier one ended | anybody | a key, so it waits | 1 |
| `Broadcast` | data for whoever hears it, no further than the neighbours | anybody | little | 1 |
| `LinkRequest` | asks a destination for a link | anybody | a key, so it waits | 2, 4 passing by |
| `LinkProof` | the destination's answer to that | whoever was asked | a key, so it waits | 1 |
| `Sealed` | data sealed for a destination, without a link | anybody | a key, so it waits | 1, 4 passing by |
| `Proof` | says that a packet has arrived | whoever was asked | little | 1 |
| `LinkUpkeep` | round trip, identity, [key of the hosts](quantum-safe-links.md), keepalive and end of a link | the ends of a link | little | 2 |
| `Message` | channel messages, requests and responses | the ends of a link | little | 1 |
| `Resource` | a resource, and what its two ends say about it | the ends of a link | little | 5 |
| `Datagram` | live audio and video | the ends of a link | little | 3 |
| `Stream` | a packet of a [bulk stream](bulk-streams.md) | the ends of a link | little | 5 |

<!-- the kinds -->

**Who can send it.** Nobody has to agree before anybody sends the first six. A
link proof and a proof are answers, and one to a question that this node does not
remember is dropped. Everything else belongs to a link that two ends agreed on.

**What it costs.** A key operation takes 40 to 150 µs, everything else a few. So
whatever costs a key waits until nothing else is there to do, and has a quarter of
the time when something always is. A link proof goes before the others that wait:
somebody asked for it. See [What a relay does for others](relaying.md#how-it-shares-its-time).

**On the way out.** The place in the queue of an interface, 1 first. Audio and
video are both 3, audio first, and a stream has the place of its priority. What is
"passing by" is on its way from somebody else to somebody else. A link request and
a sealed packet then have the place of an announce, behind every call. That queue
is described in `docs/egress-scheduler.md`.

## How much of it a node takes

| Kind | As much as | And what is more | Set by |
| --- | --- | --- | --- |
| `Announce` of a destination that it does not know | 3 a second from an interface in its first two hours, 10 later | is kept, 256 at the most, and let in one by one when it is quiet again; the rest is dropped | `ingress_control`, `ic_max_held_announces` |
| `Announce`, to pass it on | each destination once an hour, with five exceptions | says where the destination is, and goes no further | `announce_rate_target`, `announce_rate_grace` |
| `Announce`, on an interface with a known bit rate | 2 % of it | waits | `announce_cap` |
| `PathRequest` for a destination that it does not know | 3 a second from an interface in its first two hours, 8 later; the same one once in 30 s | is not passed on | `ingress_control` |
| `PathRequest` of its own, because of a stranger's packet | 16 in 16 s, 8 for one interface | is not sent | |
| `PathRequest` for a destination of its own | one answer for all who ask within 400 ms, and 1,000 answers a second, for one interface no more than it leaves for the others | is not answered, and can be asked again | |
| `LinkRequest` for itself | 4,096 links that wait for the other end, and `max_links` | takes the place of the oldest that nobody came back to | [`set_link_admission`](link-admission.md) |
| `LinkRequest`, to pass it on | 1,024 without an answer, and 8,192 links | takes the place of one from the interface with the most | `set_forward_admission`, `link_table_cap` |
| `Sealed`, for a destination that changes its keys (ratchets) | what one of the two newest or the identity's own key opens | waits for the up to 510 older ones: 8 keys each 10 ms, the interfaces in turns, and on each the packet that was tried with the fewest. 64 wait at the most, and then the one that was tried with the most is dropped, of the interface that has the most | `set_retained_ratchets` |
| `Proof` that is wrong | 8 for each packet, and one every 2 ms beyond that | is not looked at | |
| `Message` | 512 of a channel out of order | is dropped, and sent again by the other end | |
| `Resource` | 4 at a time on a link | is refused, and the other end hears it | `max_incoming_resources_per_link` |
| `Stream` | 256 MiB for all links together | is not sent: the other end knows how much | `set_bulk_memory` |
| whatever costs a key | 1 MiB waiting, 2,048 short ones | is dropped, of the interface with the most | |

`ingress_control` is on where others connect to this node or share a medium with
it, and off on a line that it dials itself and on a UDP interface. A server takes
16 connections from one address and 4,096 in all: `max_connections_per_source` and
`max_connections`. The keys are in the
[configuration guide](../guide/configuration.md), the tables that remember all of
this in [Bounded tables](bounded-tables.md).

## What one neighbour may send

All of that is what the node takes in from everybody together. So that nobody uses
it up alone, each neighbour has a limit of its own as well. A neighbour is a
connection to a TCP or WebSocket server of this node, the far end of a direct path,
or a peer on the local network.

| What it sends | Its own, a second | What others make it send |
| --- | --- | --- |
| whatever costs a key | 1,000 | 10,000 |
| path requests, broadcasts, and what is no packet | ten count for one of those | the same |
| everything else: what belongs to a link, and proofs | no limit | no limit |

The second kind is what it passes on for others, and its link proofs: how many of
those there are is for the ones to say who ask it for links.

It begins with one second's worth, so a node can announce a thousand destinations at
once when it connects. What it does not use it can use later, up to ten seconds'
worth. A node with more destinations than that needs a higher `peer_key_work` at its
neighbours, or some time.

At a server, a neighbour that sends more than that meets three things, one after
the other:

1. **What is above the limit is dropped**, before the event loop has it.
2. **For a second nothing is read** from a connection when ten times the limit was
   dropped in one. TCP then slows its sender down. One that brought a packet of a link
   in the last ten seconds goes on: a call does not stop for what else its peer does.
3. **The connection ends and its address is blocked.** For 10 minutes the first
   time, twice as long each time after that, up to an hour. After a day without
   anything wrong it starts afresh.

An address comes to the third by doing wrong often. The node bears a hundred times,
and one more each second. A broken packet counts once, an announce with a wrong
signature once, a second of a flood ten times. (What is shorter than any packet or
longer than the connection takes is dropped and counts for nothing.) One connection
that sends nothing but link requests as fast as it can is gone in half a minute,
sixteen of them in five seconds. A mistake now and then has no consequence.

**Nobody is blocked for what others do.**

- A packet says how often it was passed on, not who made it. What a neighbour passes
  on for others is limited, and never held against it. One that only says so of its
  own packets has the same limit, and gets nothing out of it.
- An address inside a network, or on this machine, is not blocked: there may be a
  proxy behind it, and then it is everybody's. `peer_block_private` changes that. A
  server with `block_peers = no`, or without a cap for each address, blocks none.
- Other connections from a blocked address go on until they do something wrong
  themselves. Many phones have one address, that of their carrier, so a new neighbour
  there has to wait, and that is why it is an hour at the most.
- A wrong access code ends the connection after a hundred packets, and the address may
  connect again at once: it may be a slip in a config.
- An address may connect 64 times in 16 seconds. What is more is refused, and the
  address is not blocked. A server that blocks nobody for a time, with
  `peer_block_secs = 0`, refuses it too.

**An access code takes the place of these limits.** Only the node can look into a
packet that has one, and it does that after the point where the limits are. So on an
interface with an access code, whoever has the code may send as much as they like, and
whoever has it not is out after a hundred packets.

A connection that this node makes itself has none of this, nor has a program on this
machine that shares the node, nor any other medium: serial lines, radio, Bluetooth,
I2P.

### Over UDP

Anybody can write any address on a datagram. So this node blocks nobody for what
comes over UDP. It drops what is above the limit, and sees to it that nobody can
push out what somebody else sent.

- **A direct path** takes the packets of its peer and no others, and the peer has a
  neighbour's limit. On Linux and Android the kernel drops everybody else's before
  they take up any room.
- **A peer on the local network** has a neighbour's limit. A packet from somebody who
  was not discovered is dropped.
- **A plain UDP interface** takes every packet of a link that it sent something of
  itself: both ends are there, and only who has seen a packet of the link can know its
  number. What costs a key is none of the link's, whatever number it has. Each address
  that it sends to has a neighbour's limit. Everybody else together has one more, and
  while that is short one address has a tenth of it. What waits for the event loop
  waits in a line of its own for each link, each of those addresses and everybody else,
  and the lines take turns.

  When far too much comes from everybody else, the kernel drops most of it on Linux and
  Android. It still lets in all from the addresses that the interface sends to, and
  from where its links have their other ends: the last two addresses of a link, 64 in
  all, and none that a flood comes from as well. A machine that cannot read as many as
  the limit allows lets in fewer.
- **A facilitator** answers each address so many times, as before.

### What a host can say

It is the host that knows who somebody is and what they agreed to. An address says
where packets come from for a while, and nothing about a person. So what the node
blocks by itself is an address, for minutes, in memory only, and it says so to the
host and to nobody else.

| Call | What it does |
| --- | --- |
| `set_peer_limits()`, `ReticulumNodeBuilder::peer_limits()` | other limits, at once: `PeerLimits::new().key_work(…).block_for(…).private_addresses(…)`; 0 is no limit, a first time of 0 blocks nobody |
| `block_address()`, `unblock_address()` | nothing from this address, over TCP, WebSocket or UDP, for a time or until the host says otherwise. Connections from there and direct paths to it end; a link on such a path goes back to the way it came |
| `blocked_addresses()`, `NodeEvent::PeerBlocked` | who is blocked, by whom and for how long; and each new one that the node blocked |
| `vouch_for_link()`, `vouch_for_address()`, `unvouch_for_address()`, `vouched_addresses()` | the host knows who is at the other end of this link, or at this address, for a time or until it says otherwise. The node no longer blocks the address by itself. It may hold and open four times as many connections as another, and in a server that is full it takes the place of a stranger. What comes from there is limited as before: somebody else may have the same address. `vouch_for_link()` does nothing and says `false` where that is likely: for a private address, unless each is one neighbour, and at a server with `block_peers = no`, where an address is nobody in particular |
| `block_identity()`, `unblock_identity()`, `blocked_identities()` | nothing of an identity: no announce of it, and no link that it identifies itself on. This is the one for a person who is not to come back, whatever their address is |
| [`set_link_admission()`](link-admission.md) | a rule for each link request, before a key is made |

In a config: `peer_key_work`, `peer_block_secs`, `peer_block_max_secs` and
`peer_block_private` in `[reticulum]`, and `block_peers` for a server.

### Where to see it

| Where | What it says |
| --- | --- |
| `Refused` in `lnstatus`, `refused_packets` in `lnstatus -j` | packets that were not taken, of a connection and of its server in all |
| `Violatns.` in `lnstatus` and `rnstatus` | what was no packet or forged, and what had a wrong access code |
| `blocked=` under `Admission` | connections refused because their address is blocked |
| `PEER_BLOCKED` in the log | an address, why, and for how long |
| `TCP_SOURCE_HURRIES` in the log | an address that connects all the time |

### What it does not prevent

- Packets of links that do not exist. Each costs a microsecond or two, and nobody can
  tell them from a real link's before the event loop has looked.
- Somebody with many addresses. An IPv6 address counts as its /64, and whoever has a
  /48 has 65,536 of those.
- Somebody who has the same address as others: that of a carrier, or one from a /64
  that a hoster divides among its customers. They can have it blocked again and again,
  and each time the others have to wait before they can connect anew. Whom the host
  knows it can vouch for, and for such a place there is `block_peers = no` for one
  server and `peer_block_secs = 0` for all of them. What is above the limits is dropped
  even then.
- What the peer of an accepted link does with it. That is for the host, which knows
  the peer: `close_link()`, `block_identity()`.
- Somebody who sees a packet of this node go by, and sends thousands of wrong proofs
  for it a second from then on. The right one gets through only by chance, and the node
  takes a packet for lost that has arrived. Packets of a channel are then sent again.
- Over plain UDP: somebody on the way, who sees the numbers of links, and somebody who
  knows an address that the kernel lets in all from and writes it on their packets. If
  the interface sends to it, they use up what it may bring, and the room of the socket
  that is everybody's. If a link has its other end there, it is an address like any
  other until the flood is over, and the link's packets get in only by chance.
- In a flood from more than ten addresses a stranger's new link comes about only by
  chance. An existing one goes on.
- A flood over plain UDP beside a transfer that already takes all the machine can read.
  The kernel drops less of it then, and a call loses some of its packets.
