# Rust API Reference

This chapter is a reference for the key entry points and core value types of the
Leviculum Rust API, organized by type. Each signature carries a `file:line`
citation to the source as of this writing. It is deliberately *not* exhaustive:
the complete per-type method list is generated rustdoc (see
[Full rustdoc](#full-rustdoc) at the end). Use this chapter to orient, then
rustdoc for the long tail.

The hands-on introduction is the [tutorial](rust-api-tutorial.md); the layer
overview is [Choosing a layer](choosing-a-layer.md).

All `leviculum-std` types are re-exported from the crate root
(`leviculum-std/src/lib.rs#anchor:root-reexports`), so
`use leviculum_std::{NodeEvent, LinkHandle, …}` works without naming
submodules.

## `leviculum-std` (std / tokio)

### `Reticulum`

The configuration-driven entry point, wrapping a `ReticulumNode`. Defined at
`leviculum-std/src/reticulum.rs:13`. Use this when your node is described by a
`Config` (an INI file or a programmatic `Config`); use `ReticulumNodeBuilder`
when you assemble interfaces in code.

| Signature | Purpose |
|-----------|---------|
| `fn new() -> Result<Self>` — `reticulum.rs:22` | Build from the default config path, or defaults if absent |
| `fn with_config(config: Config) -> Result<Self>` — `reticulum.rs:37` | Build from an explicit `Config` |
| `fn with_config_daemon(config: Config, resource_window_policy: WindowPolicy) -> Result<Self>` — `reticulum.rs:60` | Like `with_config` but with no application event channel (daemon mode); `take_event_receiver()` then returns `None` |
| `async fn start(&mut self) -> Result<()>` — `reticulum.rs:76` | Spawn the event loop |
| `async fn stop(&mut self) -> Result<()>` — `reticulum.rs:82` | Stop and persist |
| `fn is_running(&self) -> bool` — `reticulum.rs:89` | Whether the loop is running |
| `fn config(&self) -> &Config` — `reticulum.rs:94` | Borrow the active config |
| `fn take_event_receiver(&mut self) -> Option<EventReceiver>` — `reticulum.rs:120` | Take the event stream, once |

### `ReticulumNodeBuilder`

The programmatic builder. Defined at `leviculum-std/src/driver/builder.rs:41`;
re-exported as `leviculum_std::ReticulumNodeBuilder`. Each setter consumes and
returns `self`.

| Signature | Purpose |
|-----------|---------|
| `fn new() -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::new` | Builder with defaults |
| `fn identity(self, identity: Identity) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::identity` | Pin an explicit identity (else one is generated/persisted) |
| `fn add_tcp_client(self, addr: SocketAddr) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_tcp_client` | Connect outward to a Reticulum node |
| `fn add_tcp_server(self, addr: SocketAddr) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_tcp_server` | Listen for inbound connections |
| `fn add_udp_interface(self, listen: SocketAddr, forward: SocketAddr) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_udp_interface` | One datagram per packet |
| `fn add_rnode_interface(self, port: String, frequency: u64, bandwidth: u32, spreading_factor: u8, coding_rate: u8, tx_power: i8) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_rnode_interface` | LoRa interface; required radio settings |
| `fn add_serial_interface(self, port: String, speed: u32, databits: u8, parity: String, stopbits: u8) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_serial_interface` | KISS over raw serial |
| `fn add_auto_interface(self) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::add_auto_interface` | IPv6 multicast LAN discovery |
| `fn enable_transport(self, enabled: bool) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::enable_transport` | Act as a relay/forwarder |
| `fn config(self, config: Config) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::config` | Use a pre-loaded `Config` |
| `fn config_file(self, path: PathBuf) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::config_file` | Load an INI config file |
| `fn storage_path(self, path: PathBuf) -> Self` — `leviculum-std/src/driver/builder.rs#fn:ReticulumNodeBuilder::storage_path` | Identity / known-destinations / ratchet store dir |
| `fn connect_to_shared_instance(self, name: impl Into<String>) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::connect_to_shared_instance` | Attach to a running `lnsd`/`rnsd` instead of bringing up own interfaces |
| `fn without_events(self) -> Self` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::without_events` | Daemon mode: no application event channel |
| `async fn build(self) -> Result<ReticulumNode, Error>` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::build` | Build the node (not yet running) |
| `fn build_sync(self) -> Result<ReticulumNode, Error>` — `leviculum-std/src/driver/builder.rs#ReticulumNodeBuilder::build_sync` | Same as `build`, outside an async context |

### `ReticulumNode`

The running node. Defined at `leviculum-std/src/driver/mod.rs:1784`; re-exported
as `leviculum_std::ReticulumNode`. Selected methods:

| Signature | Purpose |
|-----------|---------|
| `async fn start(&mut self) -> Result<(), Error>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::start` | Spawn the event loop, bring interfaces up |
| `async fn stop(&mut self) -> Result<(), Error>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::stop` | Stop and flush |
| `fn is_running(&self) -> bool` — `leviculum-std/src/driver/mod.rs#ReticulumNode::is_running` | Loop state |
| `fn register_destination(&self, destination: Destination)` — `leviculum-std/src/driver/mod.rs#ReticulumNode::register_destination` | Make a local destination reachable (consumes it) |
| `async fn announce_destination(&self, dest_hash: &DestinationHash, app_data: Option<&[u8]>) -> …` — `leviculum-std/src/driver/mod.rs#ReticulumNode::announce_destination` | Announce a registered destination |
| `async fn connect(&self, dest_hash: &DestinationHash, dest_signing_key: &[u8; 32]) -> Result<LinkHandle, Error>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::connect` | Open a link; returns a pending handle |
| `fn link_handle(&self, link_id: &LinkId) -> LinkHandle` — `leviculum-std/src/driver/mod.rs#ReticulumNode::link_handle` | Writable handle for an already-established inbound link |
| `fn packet_sender(&self, dest_hash: &DestinationHash) -> PacketSender` — `leviculum-std/src/driver/mod.rs#ReticulumNode::packet_sender` | Single-packet send handle |
| `async fn send_single_packet(&self, …) -> …` — `leviculum-std/src/driver/mod.rs#ReticulumNode::send_single_packet` | Send one unreliable datagram |
| `fn take_event_receiver(&mut self) -> Option<EventReceiver>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::take_event_receiver` | Take the event stream, once |
| `fn identity_hash(&self) -> [u8; 16]` — `leviculum-std/src/driver/mod.rs#ReticulumNode::identity_hash` | The node's own identity hash |
| `fn has_path(&self, dest_hash: &DestinationHash) -> bool` — `leviculum-std/src/driver/mod.rs#ReticulumNode::has_path` | Whether a path is known |
| `fn hops_to(&self, dest_hash: &DestinationHash) -> Option<u8>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::hops_to` | Hop count to a destination |
| `async fn request_path(&self, dest_hash: &DestinationHash) -> Result<(), Error>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::request_path` | Send a PATH_REQUEST; result arrives as `PathFound` |
| `fn get_identity(&self, dest_hash: &DestinationHash) -> Option<Identity>` — `leviculum-std/src/driver/mod.rs#ReticulumNode::get_identity` | Identity learned from an announce (its signing key feeds `connect`) |
| `fn transport_stats(&self) -> TransportStats` — `leviculum-std/src/driver/mod.rs#ReticulumNode::transport_stats` | `rnstatus`-style counters |
| `fn is_transport_enabled(&self) -> bool` — `leviculum-std/src/driver/mod.rs#ReticulumNode::is_transport_enabled` | Relay mode flag |

The stable, curated facade `leviculum_std::api` — `NodeBuilder` (`leviculum-std/src/api/mod.rs:60`),
`Node` (`leviculum-std/src/api/mod.rs:245`) — re-projects this surface with core internals
hidden; it is what `leviculum-ffi` wraps. Notable facade-only helpers:
`api::generate_identity()` (`api/mod.rs:35`), `api::version()` (`api/mod.rs:42`),
`api::version_string()` (`api/mod.rs:51`), and `Node::connect_with_key`
(`api/mod.rs:479`) / `Node::accept_link` (`api/mod.rs:495`).

### `LinkHandle`

Send-only async handle for a link. Defined at `leviculum-std/src/driver/stream.rs:43`;
re-exported as `leviculum_std::LinkHandle`. Incoming data is delivered via
`NodeEvent`, not on the handle.

| Signature | Purpose |
|-----------|---------|
| `fn link_id(&self) -> &LinkId` — `leviculum-std/src/driver/stream.rs#fn:LinkHandle::link_id` | The link's id |
| `fn is_closed(&self) -> bool` — `leviculum-std/src/driver/stream.rs#LinkHandle::is_closed` | Handle state |
| `async fn try_send(&self, data: &[u8]) -> Result<(), Error>` — `leviculum-std/src/driver/stream.rs#LinkHandle::try_send` | Non-blocking send; surfaces `Busy` / `PacingDelay` |
| `async fn send(&self, data: &[u8]) -> Result<(), Error>` — `leviculum-std/src/driver/stream.rs#LinkHandle::send` | Send, retrying pacing/busy internally |
| `async fn close(&mut self) -> Result<(), Error>` — `leviculum-std/src/driver/stream.rs#LinkHandle::close` | Graceful close (sends LINKCLOSE) |

### `PacketSender`

Send-only async handle for single packets, the single-packet analog of
`LinkHandle`. Defined at `leviculum-std/src/driver/sender.rs:40`; re-exported as
`leviculum_std::PacketSender`.

| Signature | Purpose |
|-----------|---------|
| `fn dest_hash(&self) -> &DestinationHash` — `sender.rs:67` | The target destination |
| `async fn send(&self, data: &[u8]) -> Result<[u8; TRUNCATED_HASHBYTES], Error>` — `sender.rs:89` | Send one unreliable packet; returns the truncated packet hash. A path must already be known |

### `EventReceiver` and `NodeEvent`

`EventReceiver` is the merged event stream, defined at
`leviculum-std/src/driver/mod.rs:593`. It internally fronts a lossless control
plane and a droppable data plane (Codeberg #71), draining control first.

| Signature | Purpose |
|-----------|---------|
| `async fn recv(&mut self) -> Option<NodeEvent>` — `leviculum-std/src/driver/mod.rs#EventReceiver::recv` | Next event, control plane prioritized; `None` once shut down. Cancel-safe |
| `fn try_recv(&mut self) -> Result<NodeEvent, TryRecvError>` — `leviculum-std/src/driver/mod.rs#EventReceiver::try_recv` | Non-blocking receive |

`NodeEvent` is the event enum, defined in core at
`leviculum-core/src/node/event.rs:47` and re-exported as
`leviculum_std::NodeEvent`. It is `#[non_exhaustive]`, so always include a
catch-all arm. The variants most applications match (field names verbatim from
source):

| Variant | Fields | Source |
|---------|--------|--------|
| `AnnounceReceived` | `announce: Box<ReceivedAnnounce>, interface_index: usize` | `leviculum-core/src/node/event.rs#NodeEvent::AnnounceReceived` |
| `PathFound` | `destination_hash: DestinationHash, hops: u8, interface_index: usize` | `leviculum-core/src/node/event.rs#NodeEvent::PathFound` |
| `PacketReceived` | `destination: DestinationHash, data: Vec<u8>, interface_index: usize` | `leviculum-core/src/node/event.rs#NodeEvent::PacketReceived` |
| `PacketDeliveryConfirmed` | `packet_hash: [u8; TRUNCATED_HASHBYTES]` | `leviculum-core/src/node/event.rs#NodeEvent::PacketDeliveryConfirmed` |
| `LinkEstablished` | `link_id: LinkId, is_initiator: bool, destination_hash: DestinationHash` | `leviculum-core/src/node/event.rs#NodeEvent::LinkEstablished` |
| `MessageReceived` | `link_id: LinkId, msgtype: u16, sequence: u16, data: Vec<u8>` | `leviculum-core/src/node/event.rs#NodeEvent::MessageReceived` |
| `LinkDataReceived` | `link_id: LinkId, data: Vec<u8>` | `leviculum-core/src/node/event.rs#NodeEvent::LinkDataReceived` |
| `LinkClosed` | (see source) | `leviculum-core/src/node/event.rs#NodeEvent::LinkClosed` |

`MessageReceived` is the channel-multiplexed (sequenced) receive path;
`LinkDataReceived` is the raw-link-packet path. The full variant list (resources,
requests/responses, identify, stale/recovered, control-plane overflow) is in
`event.rs` and in rustdoc.

This fork adds variants (`+ciris`). An application that uses none of what they are
about needs no arm for them:

| Variant | When |
|---------|------|
| `LinkDatagramReceived` | a [datagram](../concepts/datagrams.md) came on a link |
| `DirectLinkRequested`, `DirectLinkAddressDue`, `DirectLinkProbed`, `DirectLinkEstablished`, `DirectLinkFailed`, `DirectLinkLost` | the steps of a [direct link](../concepts/direct-links.md); the first two ask the host |
| `RelayRouteLearned` | another relay has a way to a destination |
| `ChannelMessageExpired` | a message sent with `try_send_timed` was not delivered in its time |
| `PeerCongested` | an interface takes no more for now |
| `PortMappingChanged`, `NatTypeChanged` | what the router and the NAT do |
| `LinkKeyed` | a link got further with [the key that its host gave it](../concepts/quantum-safe-links.md), or the peer does not answer |
| `PeerBlocked` | an address flooded a server of the node and is [blocked](../concepts/traffic-rules.md#what-one-neighbour-may-send) |

`PathFound` also comes when a link's direct path ended and it is back on its relay.

### Calls this fork adds (`+ciris`)

Upstream has none of these. Methods are of `ReticulumNode` if nothing else is said.
[What is on, and what a host turns on](../concepts/what-is-on.md) says what each is
without a word from the host.

| Call | For | Page |
|------|-----|------|
| builder `add_websocket_server(addr)`, `add_websocket_interface(url)` | listen for WebSocket and dial it | [WebSocket](../concepts/websocket-interface.md) |
| `async open_bulk(&LinkId, meta: &[u8]) -> Result<BulkWriter, BulkError>`, `open_bulk_with(…, BulkOptions)`, `open_bulk_numbered(…, BulkOptions, impl FnOnce(u64) -> Vec<u8>)`, `bulk_incoming() -> BulkIncoming`, `bulk_stats(&LinkId)`, `set_bulk_memory(bytes)`; `BulkWriter::id()`, `priority_handle() -> BulkPriority`, `BulkReader::id()` | files and pictures as streams | [Bulk streams](../concepts/bulk-streams.md) |
| `set_bulk_key(&LinkId, &BulkKey) -> Result<(), BulkError>`; builder `bulk_needs_key()` | a key of the host's for them alone, besides the link's | [Bulk streams](../concepts/bulk-streams.md#a-key-of-the-hosts) |
| `async set_host_key(&LinkId, number: u32, &HostKey) -> Result<(), Error>`, `host_key_state(&LinkId) -> Option<(u32, HostKeyState)>`; builder `links_need_host_key()` | a key of the host's for all of a link | [Quantum-safe links](../concepts/quantum-safe-links.md) |
| `LinkHandle`: `async send_unordered(&[u8]) -> Result<u32, Error>`, `try_send_unordered`, and with a `MediaKind` `send_unordered_as`, `try_send_unordered_as`; node: `link_datagram_mdu(&LinkId)`, `link_datagram_stats(&LinkId)` | one packet that is sent once and not put in order | [Datagrams](../concepts/datagrams.md) |
| `LinkHandle`: `async try_send_timed(&[u8], ttl)` | a message that is worthless after `ttl` | |
| `async propose_direct_link(&LinkId)`, `propose_direct_link_with(…, host_payload)`, `propose_direct_link_via(…, facilitator, host_payload)`; `accept_direct_link`, `reject_direct_link`, `reject_direct_link_as`, `show_direct_link_address`, `end_direct_link_attempt`, `retire_direct_link` | move a link onto a direct path, answer who proposes one, and go back | [Direct links](../concepts/direct-links.md) |
| builder `direct_link(DirectLinkSettings)`, `direct_link_keepalive(…)`; `set_direct_link_facilitators(&[String])`, `set_direct_link_escalation(&LinkId, Option<bool>)`, `set_direct_link_retry(bool)`, `direct_link_interface(&LinkId) -> Option<usize>` | how that is done | [Direct links](../concepts/direct-links.md) |
| `nat_report()`, `async probe_nat()`, `direct_link_outcomes()` | what kind of NAT the node is behind, and how attempts ended | |
| `async set_port_mapping(bool)`, `port_mappings()`, `reachability()`, `set_punch_port_mapping(bool)`; builder `enable_port_mapping(bool)` | the router's ports | [Port mapping](../concepts/port-mapping.md), [for a direct path](../concepts/punch-port-mapping.md) |
| `set_link_admission(Option<LinkAdmissionHook>)`, `link_refusals()` | a rule for link requests, before a key is made | [Refusing a link request](../concepts/link-admission.md) |
| `set_peer_limits(PeerLimits)`, `block_address(ip, Option<Duration>)`, `unblock_address`, `blocked_addresses()`, `block_identity(hash, Option<Duration>)`, `unblock_identity`, `blocked_identities()`; builder `peer_limits(PeerLimits)`, `max_connections_per_source(usize)` | what one neighbour may send, and whom the host wants nothing from | [Traffic rules](../concepts/traffic-rules.md) |
| `set_forward_admission(Option<AdmissionHook>)`, `set_forwarded_link(&LinkId, ForwardDecision) -> bool`, `forwarded_links()`, `forward_refusals()` | what the node passes on for others | [What a relay does for others](../concepts/relaying.md) |
| `async connect_via(&dest, &key, relay, timeout)`, `relay_routes(&dest)`, `request_path_on(&dest, interface)`, `set_relay_route_bounds(…)` | a link through a chosen relay | |
| `async connect_toward(&dest, &key, NextHop, timeout)`; `Destination::never_announced()` | a destination that nobody hears of | [Private destinations](../concepts/private-destinations.md) |
| `set_egress_rate(Option<u64>)` in bits a second, `find_egress_rate(bool)`, `egress_rate()`, `set_link_egress_class(&LinkId, Option<EgressClass>)`, `egress_depth()`, `egress_stats()`; `LinkHandle::send_as(data, EgressClass)` | what the uplink takes, said by the host or found out by the node, and what goes first | `docs/egress-scheduler.md` |
| builder `tcp_congestion_control(name)` | how the system's TCP sends on the node's connections | [Calls and the system's TCP](../guide/configuration.md#calls-and-the-systems-tcp-ciris) |
| `publish_metrics()`, `plane_stats()`, `link_lifecycle()`, `wire_totals()` | counters; `telemetry::METRIC_CATALOG` has the metrics | |
| `reconnect_interface(InterfaceId) -> bool`, `reconnect_all_clients() -> usize` | dial again at once, after a change of network | |

Edge's side of it is in [Edge: which handle for what](edge-handles.md).

### `Config`

Configuration, defined at `leviculum-std/src/config.rs:12`; re-exported as
`leviculum_std::Config`. `pub reticulum: ReticulumConfig` (`config.rs:15`) and
`pub interfaces: HashMap<String, InterfaceConfig>` (`config.rs:17`).

| Signature | Purpose |
|-----------|---------|
| `fn load<P: AsRef<Path>>(path: P) -> Result<Self>` — `leviculum-std/src/config.rs#Config::load` | Load an INI config (the `rnsd`/`lnsd` format) |
| `fn default_config_dir() -> PathBuf` — `leviculum-std/src/config.rs#Config::default_config_dir` | Default config directory |
| `fn default_config_path() -> PathBuf` — `leviculum-std/src/config.rs#Config::default_config_path` | Default config file path |

## `leviculum-core` (no_std, sans-IO)

The core is the no_std engine the std layer drives. You use these types directly
only when building on `leviculum-core` — see [Embedded development](embedded.md).
All are re-exported from `leviculum-core/src/lib.rs:173-198`.

### `NodeCore<R, C, S>`

The sans-IO protocol engine, generic over an RNG `R: CryptoRngCore`, a clock
`C: Clock`, and storage `S: Storage`. Defined at
`leviculum-core/src/node/mod.rs:610`. It never performs I/O; every method that
can produce output returns a [`TickOutput`](#core-tickoutput-and-action) the
caller must dispatch.

| Signature | Purpose |
|-----------|---------|
| `fn new(identity: Identity, config: TransportConfig, proof_strategy: ProofStrategy, max_incoming_resource_size: usize, resource_window_policy: WindowPolicy, rng: R, clock: C, storage: S) -> Self` — `node/mod.rs:837` | Construct directly |
| `fn register_destination(&mut self, dest: Destination)` — `node/mod.rs:933` | Register a local destination |
| `fn announce_destination(&mut self, dest_hash: &DestinationHash, app_data: Option<&[u8]>) -> Result<TickOutput, AnnounceError>` — `node/mod.rs:1192` | Build and queue an announce |
| `fn send_single_packet(&mut self, dest_hash: &DestinationHash, data: &[u8]) -> Result<([u8; TRUNCATED_HASHBYTES], TickOutput), SendError>` — `node/mod.rs:1409` | Build an unreliable data packet |
| `fn connect(&mut self, dest_hash: DestinationHash, dest_signing_key: &[u8; 32]) -> Result<(LinkId, bool, TickOutput), LinkError>` — `node/link_management.rs:535` | Build a link request |
| `fn send_on_link(&mut self, link_id: &LinkId, data: &[u8]) -> Result<TickOutput, SendError>` — `leviculum-core/src/node/link_management.rs#NodeCore::send_on_link` | Send on an established link |
| `fn close_link(&mut self, link_id: &LinkId) -> TickOutput` — `leviculum-core/src/node/link_management.rs#NodeCore::close_link` | Close a link |
| `fn handle_packet(&mut self, iface: InterfaceId, data: &[u8]) -> TickOutput` — `node/mod.rs:2980` | Feed received bytes from an interface |
| `fn handle_timeout(&mut self) -> TickOutput` — `node/mod.rs:3255` | Run periodic maintenance (call at the next deadline) |
| `fn next_deadline(&self) -> Option<u64>` — `node/mod.rs:3289` | Earliest timer deadline (ms); when to call `handle_timeout` |

A node is more often built with `NodeCoreBuilder` (`node/builder.rs:40`), whose
`fn build<R, Clk, S>(self, rng: R, clock: Clk, storage: S) -> NodeCore<R, Clk, S>`
(`leviculum-core/src/node/builder.rs#NodeCoreBuilder::build`) supplies the platform triple. Setters include
`identity`, `proof_strategy`, and `enable_transport`.

### Core `TickOutput` and `Action`

`TickOutput` is what every core method returns. Defined at
`leviculum-core/src/transport.rs#TickOutput`. It is `#[must_use]` — dropping it silently
loses outbound packets and events.

| Field | Type | Source |
|-------|------|--------|
| `actions` | `Vec<Action>` — I/O for the driver to execute | `leviculum-core/src/transport.rs#TickOutput::actions` |
| `events` | `Vec<NodeEvent>` — application-visible events | `leviculum-core/src/transport.rs#TickOutput::events` |
| `next_deadline_ms` | `Option<u64>` — when to next call `handle_timeout` | `leviculum-core/src/transport.rs#TickOutput::next_deadline_ms` |

`Action` is the I/O the driver performs, defined at `leviculum-core/src/transport.rs#Action`:

| Variant | Fields | Source |
|---------|--------|--------|
| `SendPacket` | `iface: InterfaceId, data: Vec<u8>, peer: Option<[u8; 16]>` | `leviculum-core/src/transport.rs#Action::SendPacket` |
| `Broadcast` | `data: Vec<u8>, exclude_iface: Option<InterfaceId>, exclude_peer: Option<[u8; 16]>, exclude_ifaces: Vec<InterfaceId>` | `leviculum-core/src/transport.rs#Action::Broadcast` |

The helper `dispatch_actions<I: AsInterface>(interfaces: &mut [I], actions:
Vec<Action>, ifac_configs: &BTreeMap<usize, IfacConfig>) -> DispatchResult`
(`leviculum-core/src/transport.rs#dispatch_actions`) routes `Action`s to interfaces with broadcast-exclusion and
IFAC wrapping handled in core, so every driver gets it for free.

### Value types

`Identity` — a key pair or public-only identity. Defined at
`leviculum-core/src/identity.rs`. Re-exported as `leviculum_std::Identity`.

| Signature | Purpose |
|-----------|---------|
| `fn generate<R: CryptoRngCore>(rng: &mut R) -> Self` — `identity.rs:81` | New random identity |
| `fn from_public_key_bytes(bytes: &[u8]) -> Result<Self, IdentityError>` — `identity.rs:125` | Public-only identity |
| `fn from_private_key_bytes(bytes: &[u8]) -> Result<Self, IdentityError>` — `identity.rs:139` | From the raw 64-byte private key (Python-compatible) |
| `fn hash(&self) -> &[u8; IDENTITY_HASHBYTES]` — `identity.rs:167` | The 16-byte identity hash |
| `fn public_key_bytes(&self) -> [u8; IDENTITY_KEY_SIZE]` — `identity.rs:172` | 64 bytes: X25519 `[0..32]`, Ed25519 `[32..64]` |
| `fn has_private_keys(&self) -> bool` — `identity.rs:197` | Whether it can sign/decrypt |
| `fn sign(&self, message: &[u8]) -> Result<…, IdentityError>` — `identity.rs:202` | Ed25519 sign |
| `fn verify(&self, message: &[u8], signature: &[u8]) -> Result<bool, IdentityError>` — `identity.rs:214` | Ed25519 verify |

`Destination` — a local or remote destination. Defined at
`leviculum-core/src/destination.rs`. Re-exported as `leviculum_std::Destination`.

| Signature | Purpose |
|-----------|---------|
| `fn new(identity: Option<Identity>, direction: Direction, dest_type: DestinationType, app_name: &str, aspects: &[&str]) -> Result<Self, DestinationError>` — `destination.rs:349` | Construct a destination |
| `fn hash(&self) -> &DestinationHash` — `destination.rs:474` | Its 16-byte hash |
| `fn direction(&self) -> Direction` — `destination.rs:495` | In / Out |

`DestinationHash` — a 16-byte address (newtype, `leviculum-core/src/destination.rs#DestinationHash`):
`fn new(bytes: [u8; TRUNCATED_HASHBYTES]) -> Self` (`leviculum-core/src/destination.rs#DestinationHash::new`),
`fn as_bytes(&self) -> &[u8; TRUNCATED_HASHBYTES]` (`leviculum-core/src/destination.rs#DestinationHash::as_bytes`),
`fn into_bytes(self) -> [u8; TRUNCATED_HASHBYTES]` (`leviculum-core/src/destination.rs#DestinationHash::into_bytes`).
`Direction` (`destination.rs:160`) and `DestinationType` (`destination.rs:132`)
are the small enums passed to `Destination::new`. Packets are constructed
internally (`leviculum_core::packet::Packet`); applications work with
destinations and links, not raw packets.

### Platform traits

The three abstractions you implement to run the core on a platform. Defined in
`leviculum-core/src/traits.rs` and re-exported from `leviculum-core/src/lib.rs`.

| Trait | Required methods (selected) | Source |
|-------|------------------------------|--------|
| `Clock` | `fn now_ms(&self) -> u64` | `traits.rs:545` |
| `Storage` | key-value persistence: `has_packet_hash`, `get_path`/`set_path`, link/announce tables, identities, ratchets (large trait) | `leviculum-core/src/traits.rs#Storage` |
| `Interface` | `id`, `name`, `mtu`, `is_online`, `fn try_send(&mut self, data: &[u8]) -> Result<(), InterfaceError>` | `traits.rs:361` |

Provided `Storage` implementations: `NoStorage` (`traits.rs:1153`, zero-sized
no-op for stubs and stateless devices), `MemoryStorage`
(`leviculum-core/src/memory_storage.rs`, bounded maps with caps), and
`EmbeddedStorage` (`leviculum-core/src/embedded_storage.rs:91`, `heapless`-backed
for flash-constrained targets; `fn new() -> Self` at `leviculum-core/src/embedded_storage.rs#EmbeddedStorage::new`).
`leviculum-std` adds a file-backed `Storage` with Python-compatible on-disk
formats.

## Full rustdoc

This chapter covers the load-bearing surface; the exhaustive method list is the
generated rustdoc. Build and open it with:

```sh
cargo doc --no-deps --open -p leviculum-std    # std/tokio layer
cargo doc --no-deps --open -p leviculum-core   # no_std core
```
