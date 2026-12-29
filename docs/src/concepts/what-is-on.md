# What is on, and what a host turns on

Everything this fork adds (`+ciris`), what a node does with it that nobody has told
anything, and how to change that. A name with brackets is a call in `leviculum-std`,
one without is a key in the `[reticulum]` section of the configuration file. What has
no key cannot be set in `lnsd`.

The library moves packets. It does not know whom a node trusts, what its user has
agreed to, or what is needed first. That is the host's to decide, and three kinds of
things are therefore off until it says so:

- what shows somebody something about the user, such as the node's address to a peer;
- what lets somebody use the node, such as a stream that arrives;
- what needs a figure that only the host has, such as what the uplink takes.

## The handles of a host

The same calls by the question that a host answers with them. An answer holds until the
host takes it back.

| | The handle | Taking it back |
| --- | --- | --- |
| **Who gets in?** | | |
| Is a link request answered? | `set_link_admission()`, asked before a key is made | `close_link()` for a link that is up |
| Is anything taken from this address, or from this identity? | `block_address()`, `block_identity()` | `unblock_address()`, `unblock_identity()` |
| Does the host know who is there, so that they get in where a stranger does not? | `vouch_for_link()`, `vouch_for_address()` | `unvouch_for_address()` |
| **What may they use?** | | |
| A direct path, which shows them the node's address | `accept_direct_link()`, `reject_direct_link()`; with `confirm_address` also `show_direct_link_address()` | `retire_direct_link()`, and the link goes back to its relay |
| This node, to reach others | `set_forward_admission()`, with a limit for each link | `set_forwarded_link()`: another limit, or nothing more of it |
| Sending us streams | `bulk_incoming()`, for all links at once; with `links_need_host_key()` or `bulk_needs_key()` only on a link that the host gave a key of its own | `BulkReader::stop()` for one stream |
| The ports of the user's router | `set_port_mapping()`, `set_punch_port_mapping()` | the same with `false`, which deletes them |
| **What goes first?** | | |
| Which stream, and until when it is worth sending | `BulkOptions::priority()`, `group()`, `within()` | `set_priority()` while it runs, or a `priority_handle()` also while a write waits |
| Sound before pictures | `MediaKind`, `set_link_egress_class()` | the same call |
| How much the uplink takes | `set_egress_rate()`, or `find_egress_rate()` and the node looks for it | the same call |

A relay learns nothing of this. It sees that a packet belongs to a stream or is a
datagram, and how long it is; the priority and what it is for are inside the link's
encryption.

One handle is missing: for the receiver to say what it needs first, and what its line
takes.

## Connections

| | Default | To change it |
| --- | --- | --- |
| [WebSocket](websocket-interface.md) | nothing listens or dials | `add_websocket_server()`, `add_websocket_interface()`; the sections `WebSocketServerInterface` and `WebSocketClientInterface` |
| [Ports that listen, mapped at the router](port-mapping.md) | **on** | `port_mapping = no`, `enable_port_mapping(false)`, `set_port_mapping(false)` while it runs |
| Three quick dials when a connection is lost that had stood for 10 s | **on** | – |
| Dialling again when the device changes its network | off, the host says when | `reconnect_all_clients()`, `reconnect_interface()` |
| Largest packet on TCP and WebSocket | 16384 bytes | `fixed_mtu` in the interface's section, `interface_hw_mtu()` |

## Direct links

[Direct links](direct-links.md) has more on each.

| | Default | To change it |
| --- | --- | --- |
| Agreeing to a peer's proposal | **off**, all are refused | `direct_connect_policy`; `direct_link()` with a `policy` |
| Proposing one | off, by call | `propose_direct_link()`, `propose_direct_link_via()` |
| The facilitators that are asked for the own address | none | `probe_addr`, `probe_addr2`; `set_direct_link_facilitators()` while it runs |
| Proposing again after a failure | **on** | `set_direct_link_retry(false)` |
| Asking the host once more before the address goes out | off | `DirectLinkSettings::confirm_address` |
| Trying many ports against a hard NAT | for a peer that this node dialled, or whose proposal the host accepted | `set_direct_link_escalation()` |
| [A port at the router for each direct link](punch-port-mapping.md) | off | `punch_port_mapping`, `set_punch_port_mapping()` |
| Sign of life, and when a path counts as dead | 5 s, 15 s | `direct_link_keepalive()` |
| Being a facilitator for others | off | `probe_port`, `probe_second_port`, `probe_alt_ip` |
| Finding out what kind of NAT the node is behind | off, by call | `probe_nat()`, with `nat_probe_addrs` or `nat_probe_servers()` |
| Answering a peer that wants to find that out | **on** | `answer_probes = no`, `answer_probes(false)` |

## Calls and files

| | Default | To change it |
| --- | --- | --- |
| [Streams](bulk-streams.md): sending | by call | `open_bulk()`, `open_bulk_with()` |
| Streams: taking them | off, until the host asks for them | `bulk_incoming()` |
| [A key of the host's for all of a link](quantum-safe-links.md), besides its own, against a quantum computer | none | `set_host_key()`; `links_need_host_key()` for no streams and no direct path without |
| The same for [its streams alone](bulk-streams.md#a-key-of-the-hosts) | none | `set_bulk_key()`; `bulk_needs_key()` for no streams without |
| Memory for streams under way | 256 MiB | `set_bulk_memory()` |
| [Datagrams](datagrams.md) | by call | `send_unordered()`, `send_unordered_as()` |
| What the uplink takes | not known, and **without it the queue puts nothing in order** | `set_egress_rate()`, nine tenths of it |
| Looking for what the uplink takes (`docs/egress-scheduler.md`) | off: where somebody else uses the same line, a call loses more by it than it gains | `find_egress_rate(true)` |
| How TCP finds out how fast it may send | as the system does; `bbr` is [bad for calls](../guide/configuration.md#calls-and-the-systems-tcp-ciris) | `tcp_congestion_control("cubic")` of the builder |
| How long a datagram waits in that queue | 800 ms | `set_egress_media_age_bound()` |
| A message with a time after which it is worthless | by call | `try_send_timed()` |
| Resources unpacked without holding up the node | **on** | `assemble_resources_off_lock(false)` |
| A long resource delivered in one piece | **on**, up to 64 MiB | `max_assembled_resource_size()` |
| A resource's window by the kind of medium | off, it is not shown to be better everywhere | `resource_window_policy()`; the environment variable `LEVICULUM_RESOURCE_WINDOW_POLICY` |

## Who may use the node

| | Default | To change it |
| --- | --- | --- |
| [Passing on what is for others](relaying.md) | **on**; off in `lnsd` when it runs without a configuration file | `enable_transport`, `enable_transport()` |
| A rule for links that are passed on | none, all are | `set_forward_admission()` |
| An interface that takes no part in it | none | `transit = no`, `add_tcp_server_no_transit()` |
| [A rule for link requests](link-admission.md) | none, a destination that takes links takes all | `set_link_admission()` |
| The most links at once | no limit | `max_links`, `max_links()` |
| Connections from one address to a server | 16 | `max_connections_per_source` for a server, `max_connections_per_source()` for all |
| [What one neighbour may send](traffic-rules.md#what-one-neighbour-may-send) | **on**: 1,000 packets a second that cost a key | `peer_key_work`, `peer_limits()`, `set_peer_limits()` |
| Blocking an address that floods a server | **on**, 10 minutes to an hour; not for private addresses | `peer_block_secs`, `peer_block_max_secs`, `peer_block_private`, `block_peers` for a server |
| Relays remembered for each destination | four, for 1,024 destinations | `set_relay_route_bounds()`; `connect_via()` uses one |
| [A destination that is never announced](private-destinations.md) | off | `Destination::never_announced()` |
| Dialling toward one neighbour alone | by call | `connect_toward()` |
| Another access code while the node runs | by call | `ifac_install_next()`, `ifac_activate_next()`, `ifac_seal_rotation()` |

## Watching it

| | Default | To change it |
| --- | --- | --- |
| Metrics | none | `publish_metrics()`, with a recorder of the host |

## Always on

- **Room for strangers is limited.** What needs a key operation waits behind what does
  not, links that nobody comes back to give way, and so do packets that are only
  passing through ([What a relay does for others](relaying.md)). Every table has a limit
  ([Bounded tables](bounded-tables.md)).
- **What the host has to hear gets through.** News of links has room of its own, which
  traffic cannot take.
- **A peer that takes nothing more is left alone for a while**: after three refused
  sends for half a second, and for up to 5 minutes.
- **A rule of the host that panics** refuses, and the node goes on.
- **AES and SHA-256 with the processor's own instructions**, on 64-bit ARM too.

## In a build

`websocket` and `port-mapping` are features of `leviculum-std`, on by default. `lnsd`,
`lnpnd` and `lnomad` have them since `0.36.0+ciris.4`. Before, `cargo build -p
leviculum-cli --bin lnsd` built an `lnsd` without either.

A program in C that calls `lev_builder_add_tcp_server` has that port mapped at the
router. The C API has no call against it: `port_mapping = no` in the file that
`lev_builder_config_file` names turns it off, and so does
`LEVICULUM_PORT_MAPPING_DEFAULT=off` in the environment.
