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
| `LinkUpkeep` | round trip, identity, keepalive and end of a link | the ends of a link | little | 2 |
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
| `LinkRequest` for itself | 4,096 links that wait for the other end, and `max_links` | takes the place of the oldest that nobody came back to | [`set_link_admission`](link-admission.md) |
| `LinkRequest`, to pass it on | 1,024 without an answer, and 8,192 links | takes the place of one from the interface with the most | `set_forward_admission`, `link_table_cap` |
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
