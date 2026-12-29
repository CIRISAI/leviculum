# What a relay does for others

A node with `enable_transport = true` passes on what is for others. Whoever can
send it a packet can make it work, so this page says how much a relay does for
one packet, how it shares its time among many of them, what it counts, and how to
keep strangers out (`+ciris`, leviculum#48).

What it keeps for others has limits too: see [Bounded tables](bounded-tables.md).
[Traffic rules](traffic-rules.md) has every kind of packet and its limits, for a
node that is no relay as well.

## What it sends for a packet

| What comes in | What goes out |
| --- | --- |
| a packet for a destination it knows a path to | one copy, on the way there |
| a packet of a link that goes through it | one copy, to the other end. The second time it comes, nothing, except for what a link repeats on purpose: parts of a resource, channel frames, keepalives, and the numbered packets of datagrams and streams |
| an announce that is new to it | one copy on each other interface but those in the mode access point, and one more if no neighbour is heard repeating it. One with more than 317 bytes of the application's (285 with a ratchet) goes no further, for with the relay's id it would be longer than a packet can be: only direct neighbours hear it, and the host of the relay gets `AnnounceLearnedNotRelayed` |
| a question for a path it knows | one answer, to whoever asked, 0.4 s later (1.9 s on an interface in the mode roaming). Everybody who asks has one |
| a question for a path it does not know, on an interface in the mode gateway, access point or roaming | the same question on each other interface, at most 7 times in 30 s. On any other interface it goes on to connected Bluetooth neighbours only |
| a packet that names it as the next hop to a destination it does not know, or a link request that nobody answers | nothing, and a question for the path: on each interface, 16 of them in 16 s for all strangers together, and 8 at the most for what came in on one interface |

`leviculum-core/src/node/mvr_relay_copies.rs` holds every kind of packet to that,
whatever its header says of itself.

## How it shares its time

What is new to a node costs it a key: it checks the signature of an announce, it
makes two key pairs for a link request and checks the signature of the answer to
one, and it opens what is sealed for a destination of its own. That takes 40 to
150 µs. A packet of a link costs a few, whether it passes by or is for this node.

So a node takes in what comes on all its interfaces and puts what costs a key
aside. That has its turn when nothing else is there, and a quarter of the time
when something always is. One MiB of it can wait, 2,048 packets if they are short.
The interfaces take turns, and when there is no room left, those that send the
most lose theirs. The answers to link requests go before the rest of their
interface: somebody waits for them. A relay puts aside what it only passes on as
well, because that is as new to the one it goes to.

The core is one lock (see [The core lock budget](core-lock-budget.md)), and the
loop that holds it gives its thread to the other tasks every 0.2 ms. A packet
that it has handed on would wait for the loop to run dry without that.

On the way out strangers come last as well. A link request that passes by, and a
sealed packet, need nobody's consent, so every link goes before them. 32 KiB of
them a second, about 300 link requests, leave a quarter of an interface's queue
to the rest, and a call can begin while a file takes half of it. What is more
than that leaves three quarters, and on a node that is told its rate it goes only
when nothing waits. What finds no room is gone. How that queue works is in
`docs/egress-scheduler.md`.

Two things more keep a call going while strangers call:

- **Links that nobody comes back to.** A node answers a link request and keeps
  the link for about a minute until the other end speaks up. It keeps 4,096 of
  them, and gives up the oldest of the interface that asked for the most. When it
  has all the links that `max_links` allows, that one goes as well, for whoever
  asks next and for a link of its own. A node with a `max_links` of 64 or less,
  like a board, gives up none: its lines are slow, and two who call at once would
  keep each other out.
- **Events.** What any packet can raise (an announce, a path, a question for a
  path) has the capacity of the control plane that the host asked for. Half as
  much again is there for what happens to links. What a relay drops or passes on
  has half of the data plane. A link request that became no link raises no event,
  unless the host has [a rule for them](link-admission.md) or a small `max_links`.

## A relay under a flood

A call and a stream go through a relay, while a stranger on one connection sends to
it as fast as it takes things in. How much it read of that, how long 19 in 20 of the
call's packets took and the longest of them, what the stream had, and what it was with
0.36.0+ciris.2:

| The stranger sends | per second | 19 in 20 | the longest | stream | before |
| --- | ---: | ---: | ---: | ---: | --- |
| nothing | | 0.9 ms | 5 ms | 2.3 Gbit/s | 0.9 ms, 2.2 Gbit/s |
| packets for nowhere | 17,000 | 0.9 ms | 3 ms | 2.2 Gbit/s | 7 ms, 1.8 Gbit/s, of 68,000 |
| packets for one of the two | 17,000 | 1.2 ms | 4 ms | 2.2 Gbit/s | nine in ten lost, no stream |
| packets for the relay | 17,000 | 1.1 ms | 3 ms | 2.1 Gbit/s | 40 ms, 0.4 Gbit/s, of 16,000 |
| link requests for one of the two | 26,000 | 1.4 ms | 5 ms | 2.1 Gbit/s | eight in ten lost, no stream |
| link requests for the relay | 29,000 | 1.5 ms | 5 ms | 1.9 Gbit/s | 35 ms, 0.4 Gbit/s |
| packets of links that do not exist | 142,000 | 1.7 ms | 4 ms | 1.8 Gbit/s | not measured |
| forged announces | 148,000 | 1.2 ms | 4 ms | 1.9 Gbit/s | 48 ms, 0.3 Gbit/s |
| questions for paths | 153,000 | 3.1 ms | 5 ms | 2.1 Gbit/s | 2.8 ms, 1.9 Gbit/s |
| noise | 173,000 | 1.0 ms | 6 ms | 1.8 Gbit/s | 3.0 ms, 2.1 Gbit/s |

No packet of the call was lost. The relay's own call was quicker than that in each row.

The relay looks at a thousand of the stranger's packets that cost a key in a second,
and stops reading for a second when far too many come
([Traffic rules](traffic-rules.md#what-one-neighbour-may-send)). Who brings forged
announces or noise is disconnected again and again, and blocked if they have a public
address. Without that limit (`peer_key_work = 0`) the relay reads 300,000 to a million
a second. Then 19 in 20 of the call's packets are there after 1 to 3 ms all the same,
none is lost, and the stream has 1.1 to 2.3 Gbit/s.

`leviculum-std/tests/relay_flood.rs` measures it. The call is 200 bytes every
5 ms. Everything runs in one process on a virtual machine with four cores, the
stranger too, so a relay of its own does better.

## What it counts

| Where | What it says |
| --- | --- |
| `plane_stats().key_work_shed_total`, `leviculum.shed.key_work` | packets that cost a key and found no room |
| `TransportStats::path_request_stranger_withholds()`, `leviculum.transport.suppressed` with `kind="path_request_stranger"` | paths that it did not ask for |
| `forwarded_links()` | the links through it, with packets and bytes each way |
| `forward_refusals()` | those that the host's rule turned away |
| `wire_totals()` | bytes in and out by medium since the node was built, direct paths apart |
| `lnstatus -j --tables`, `leviculum.table.evictions` | what had to go from a full table |
| `LINK_DIED … detail=half_open_limit` in the log at `debug` | a link that nobody came back to, given up before its time |

The metrics (`leviculum.…`) come when the host calls `publish_metrics()`, with a
recorder installed. Their names are in `leviculum_std::telemetry::METRIC_CATALOG`.

## Who may use it

- `enable_transport = false` is no relay at all. **A program built on
  `leviculum-std` relays unless it is told not to**: `enable_transport(false)` on
  the builder, or the key in its config. So does `lnsd` with a config file that does
  not name the key. The file that `lnsd` writes on its first start says
  `enable_transport = False`.
- `transit = no` on an interface: nothing of others passes through that one.
- A `networkname` and `passphrase` on an interface: whoever does not know them is
  not heard. The node checks a signature for each packet of such an interface.
- `set_forward_admission` asks the host about each link that would go through, and
  can limit its bytes and packets per second. Proofs count too. A request that comes
  again is part of the same link, whose limit goes on.
- `set_forwarded_link` changes that for a link that is up: another limit, none, or
  nothing more of it. The relay has no key of the link and cannot close it, so the two
  ends notice only when nothing comes any more, after 10 s to 12 minutes. A host that
  can reach them says it to them before. The request of an ended link is refused when
  it comes again; the next new one goes to the host's rule.

## Choosing a relay

A node can choose which relay a link goes through. `relay_routes(&destination)` lists
those that a destination was heard through, and `connect_via(&destination, &key,
relay, budget)` dials through one of them. When that one is not known, or its line is
down, it says `NoRouteViaRelay` at once. `request_path_on` asks for a path on one
interface only, and `NodeEvent::RelayRouteLearned` says that there is one more.

## What it does not prevent

**Many strangers can fill the line of somebody behind the relay**, as anybody can who
knows an address on the internet. One cannot: when that line takes 20 Mbit/s and the
packets above are for the one behind it, the stream has 19 of them, a call's packet
typically takes 0.7 ms, and 19 in 20 are there after 57 ms, for a connection may begin
with a thousand packets at once. Without the limit, or from many connections, a call's
packet is there after 0.11 s and the stream has a fifth of the line. With
0.36.0+ciris.2 it was 0.7 s, and nine in ten were lost. What is for somebody else, or
for nobody, takes no room on that line. An access code on the relay's interfaces keeps
strangers out altogether.

**A stranger can make it hard to call somebody.** Link requests are all alike
until the other end has spoken. On an interface where others send more of them
than the node can take in, a caller gets through by chance, and has to try
again. On another interface they have their turn.
