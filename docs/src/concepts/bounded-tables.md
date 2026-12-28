# Bounded tables

Most of what a node stores is chosen by others: the destinations it hears of,
the packets it forwards, the addresses that ask it for something. So every such
table has a limit, and something has to go when it is reached.
`leviculum_core::bounded_map` does that for the node and for programs built on
it (leviculum#124). It needs no `std`.

## Which map to use

| The table | Use |
| --- | --- |
| keeps the newest entries, and one written again counts as new | `BoundedMap` |
| forgets entries in the order they first came, like ids already seen | `BoundedMap` with `insert_if_absent`, or with `Reinsert::KeepPosition` |
| must not lose an entry to a newcomer, like a mailbox | `WhenFull::Refuse` and `try_insert` |
| keeps some of its places for others | `insert_with_cap` |
| has a limit in bytes as well | `max_weight` |
| lets an entry go after a time | `ExpiringMap` with `expire` and `next_expiry` |
| keeps what was used last | `LruMap`: `get` uses an entry, `peek` only looks |
| limits how much each key may do in a while | `RateWindow` |

They share one store. The entries lie in arrays without gaps, linked in their
order, and a hash index of slot numbers finds them by key. Each key is held
once, and an insert, a refresh, a removal or an eviction costs the same at any
size. The index is keyed, because others choose the keys. Time is whatever the
caller says it is.

`evicted()` counts what had to go for another. A number that grows says that
the limit is too small for what comes. `lnstatus -j --tables` shows it for the
storage tables, and `publish_metrics` as `leviculum.table.evictions`.

## No order kept by hand

A second collection that holds the order of the first has to follow every
insert, refresh and removal, and holds each key again. `bounded_map` does this
once. `leviculum-std/tests/order_index_guard.rs` reads the sources of
`leviculum-core` and `leviculum-std` and fails on an order index anywhere else.
If none of the maps fits, its `ALLOWED` list takes the exception, with the
reason.

`embedded_storage::OrderedMap` is the sibling for boards: at most 32 fixed
slots and no allocation.

## The storage tables

All of these are `BoundedMap`s in `MemoryStorage`, except the packet dedup and
the two for links, which are `LruMap`s. So each holds a key once, and all but
those two make room at the same cost at any size, and one look more for each
retained destination that is older than the one to go. `TableCaps`
documents their limits and what an entry costs, and
`leviculum-core/tests/storage_table_memory.rs` measures it on every run.

| Table | Written for each | Who goes first when it is full | How entries expire |
| --- | --- | --- | --- |
| `path_table` | announce | announced least recently | each at its own time, by interface |
| `path_states` | path that fails or recovers | oldest | with the path |
| `announce_table` | announce to repeat | oldest | when it has been repeated |
| `announce_cache` | announce | oldest that nobody retained, then oldest | with the path, unless used or retained |
| `announce_rate_table` | announce | oldest | with the path |
| `known_identities` | announce | announced least recently | never |
| `known_ratchets` | announce | announced least recently | after 30 days; a file brings old ones along |
| `known_dest_use` | use of a destination | oldest that is not retained, then oldest | with the cached announce |
| `reverse_table` | packet forwarded | oldest | after 8 minutes, from the front |
| packet dedup | packet | the older half, all at once | never |
| `receipts` | packet sent | delivered or failed, then oldest, which still gets its timeout | each at its own time |
| `link_table` | link through this node | of the interface with the most links, the one unused for longest | 15 minutes after its last use, from the front |
| `half_open_links` | request for such a link | of the interface with the most requests, the oldest | each at its own time, if its proof does not come |
| `path_requests` | path request sent | oldest | after 20 seconds, from the front |
| `path_request_tags` | path request heard | first come, first to go | never |
| `discovery_path_requests` | path request passed on | first come, first to go: the first one counts | each at its own time |
| `local_client_dest_map` | destination of a local client | oldest | with the client |
| `local_client_known_dests` | announce of a local client | oldest | after 6 hours, from the front |
| `dest_ratchet_keys` | destination of this node | oldest | never |

A destination that has announced itself and has a path takes about 1,220 bytes
in these tables, and took more than 1,880 before leviculum#124. A node with a
storage on disk holds another 260 bytes and the application data of the
announce in `known_dest_entries`.

### What has run out

The transport asks after every packet when it wants to be woken up next, and
every timer looks for what has run out. Neither may look at every entry: with
30,000 paths that took twenty times as long as the packet, and a stranger whose
link requests ran out one after the other kept a relay busy with it. So
(`leviculum-core/src/due.rs`):

- A table whose entries have times of their own keeps the first one, `Due`. It
  is found anew by the look at them all that it calls for.
- After a look through a whole table the next one waits, the longer the more
  there is to look at, up to a second.
- The node's own links are a `DueMap`: each has its place by the time it needs
  looking after, and is asked again when it may have changed.

## The rest

Work queues are not listed: nothing in them expires or goes for another entry.
Each key is held once where the table does not say otherwise.

| In `leviculum-core` | Shape | Limit | Making room costs | Used for each | Why it is what it is |
| --- | --- | --- | --- | --- | --- |
| `interface_held_announces` | no order | 256 an interface | nothing, a new destination is turned away | announce in a burst | the closest one leaves first, as in Python |
| `loop_refusals` | FIFO that expires | 8 | a look at all | routing loop found | boards have it too |
| `LossPricing::evidence` | freshness | 64 | a look at all | announce on a lossy interface | by the time an announce states, not when it came |
| `interface_incoming_announce_times` and the like, `RateSlot` | samples | 48, 16 | one sample | announce, path request | Python works out a frequency from them |
| `pending_local_path_requests` | expiry | 15 seconds | a walk on each poll | path request of a local client | boards have it too |
| `shared_instance_first_hop_answers` | expiry | a minute | a walk on each write | answer of a shared instance | holds what was sent to in the last minute |
| `Tunnels` | expiry, and who has the most paths | one a connection, 1,024 of peers that are away, no more paths than `path_table` | a look at all | peer with a tunnel, path it announces | each holds paths with times of their own |
| `RelayRoutes` | LRU with pins | 1,024 destinations, 4 relays each | a look at all | announce through a relay | each route has its own time, and which of four goes depends on their interfaces |
| `ReceiptTracker` | expiry | 8 attempts a message | logarithmic, each hash is held four times | packet on a channel | each receipt has its own time |
| `NatState::notes`, `DirectLinkOutcomes::recent` | FIFO | 32 | a look at all | direct link session | boards have the first, the second is read as a list |
| `HalfOpen` | FIFO for each interface | 4,096 | a look at the interfaces, and at all after every quarter of the limit | link request for this node | whoever asks for the most gives up theirs, the oldest first; those that came up or are gone stay in it until that look |
| `PathRequests` in `transport/path_requests.rs` | by the time an answer is due | one for each interface that asks for a path, 0.4 s | nothing | question for a path while an answer about it is under way | each answer has its own time |
| `OlderKeys` in `node/older_keys.rs` | the interfaces take turns, on each the packet that was tried with the fewest keys is first | 64 packets | a look at all: the one that was tried with the most, of the interface that has the most | packet that none of a destination's newest keys opens, and a look at all each 10 ms | trying them all at once is 25 ms of the node's time, and nobody is to keep the others out |
| `ForwardMeters`, all state of a link | none | goes with the link | nothing | link | |

| In `leviculum-std` | Shape | Limit | Making room costs | Used for each | Why it is what it is |
| --- | --- | --- | --- | --- | --- |
| outcomes in `CompletionRegistry` | FIFO, the last of each key | 256 | a `BoundedMap` since leviculum#124 | link closed, transfer, request | |
| established links in `CompletionRegistry` | none | none, with an alarm near 1,024 | nothing | link | a live link must not be forgotten |
| `KeyWork` | FIFO for each interface, which take turns | 1 MiB, or 2,048 packets | one entry, of an interface with more than its share, the last one it brought, and the answers to link requests last of all | what costs a key ([Traffic rules](traffic-rules.md)) | [What a relay does for others](relaying.md#how-it-shares-its-time) |
| `ReplyLimit` | LRU | 4,096 sources | an `LruMap` since leviculum#124 | reply of a facilitator | |
| `Guard`: addresses that did something wrong | LRU | 4,096 | an `LruMap` | something wrong at a server, a new connection | who has forgotten an address starts afresh with it, and who comes with more than 4,096 is not stopped by a block |
| `Guard`: addresses that the host blocked | none | the host's | a look at all when it grows | each packet over UDP, a new connection | the host counts them |
| `ConnTracker::arrivals` | sliding window | 4,096 sources | a `RateWindow` since leviculum#124 | new connection | |
| `Senders`: links, addresses, and where links come from | LRU | 4,096, 4,096 and 64 for each plain UDP interface | `LruMap`s | packet over UDP | |
| `Lines` of a plain UDP interface | FIFO for each link and address, which take turns | 1 MiB, or 2,048 packets | one entry, of a line with more than its share, the last one | packet over UDP that the event loop has not taken yet | nobody pushes out what somebody else brought |
| `KnockBudget` | sliding windows, token buckets | the last ten minutes | a walk for each datagram | escalated knock | a fixed window lets twice its limit through around its edge |
| `Reprobe::probed` | a set | 256 | forgets all | address of a peer | starting over costs a probe or two |
| link hints in `EgressScheduler` | no order | 4,096 | nothing, a new one is turned away | link with a class | |
| media hints in `EgressScheduler` | FIFO, each key twice | 1,024 | one entry | media packet | can be a `BoundedMap` once the scheduler's rework is in |
| `SegmentAssembler` | by bytes | 64 MiB a transfer, 256 in all | nothing, a larger one passes in pieces | transfer in segments | no transfer is dropped for another |
| `PacketRadioCache` | FIFO | 512 | one entry, but a read looks at all | packet by radio | as in Python, a packet heard twice is held twice |
| `ScanLineGate` | LRU that expires | 64 | a look at all | Bluetooth sighting | small |
| `OwedRemovals` | expiry | 10 seconds | from the front | Bluetooth peer removed | a list of events, one address may be in it twice |
| `ConnTracker` | live connections | 4,096 | nothing, a new one is turned away or replaces a silent one | connection | |
| `known_dest_entries` | by age of the announce | as many as identities | a sort at a flush | flush | the file keeps them all |
| `FilePropagationStore` | sorted indexes, each id three times | the quota | logarithmic | message stored | a sync reads ranges |
| `MethodMemory` | expiry | 10 minutes, 6 hours | a walk on each use | port mapped | a handful of networks |

## Walks over a whole table

A `retain` that looks for expired entries reads all of them to find a few. The
calls of `retain` in core and std look for:

| What | Where | When |
| --- | --- | --- |
| entries that expire in the order they came | `expire_reverses`, `expire_path_requests`, `expire_local_client_known_dests` | no walk since leviculum#124: taken from the front |
| entries that expire at a time of their own | `expire_paths`, `expire_receipts`, `expire_link_entries`, `expire_known_ratchets`, `expire_discovery_path_requests`, `RelayRoutes::expire` | on each poll |
| entries whose path, link or announce is gone | `clean_stale_path_metadata`, `clean_announce_cache`, `ForwardMeters::retain` | on each poll, with a lookup for each entry |
| what belongs to an interface or a link | `interface_down`, `remove_link` and the like in the storage, the transport, `RelayRoutes`, `ReceiptTracker` | once for each that goes |
| a few entries | `loop_refusals`, `tunnels`, `retry_pending_discoveries`, `KnockBudget`, `ConnTracker`, `MethodMemory`, `AutoConnectManager` | on each use, or on a timer |
| something in a list or queue | the egress queues, the drivers for RNode, Bluetooth and serial ports, `EventLog`, `embedded_storage` | not a table that grows |

At 30,000 paths and 195,000 forwarded packets, the walks on each poll took
9.2 ms and take 2.6 ms now, under [the core lock](core-lock-budget.md). 2.5 ms
of that are the lookups for what is gone. (Release build, median of 21, one core
of a virtual machine.)

## What the fork changed

To find these again after a merge from upstream:

- `bounded_map.rs` has a new store, in `bounded_map/`. Its interface and what it
  does are upstream's. Two things show: `iter` runs in the order of age and not
  of keys, and keys need `Hash + Eq` in place of `Ord + Copy`.
- `MemoryStorage` sorts its listings by key, and `Transport` the announces that
  are due together. Both came sorted out of the trees before.
- `Storage` sets the hash key (`set_hash_key`), and its flush lists the
  identities once and reads its slices from that list.
- `pop_oldest_while` in the three sweeps from the front, and `path_request_tags`
  as one map.
- `CompletionRegistry` and `ReplyLimit` as above.
- `Tunnels` in `tunnel.rs` holds the tunnels and their limits (leviculum#48).
  `Transport` had them as a tree that only time emptied.
