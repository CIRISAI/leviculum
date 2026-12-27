# Leviculum, the CIRIS fork

The network layer of [CIRIS](https://github.com/CIRISAI) nodes: encrypted links
between nodes, over TCP, WebSocket, UDP and direct paths through NATs, in Rust.

It is a fork of [Leviculum](https://codeberg.org/Lew_Palm/leviculum) by Lew
Palm, a Rust implementation of the
[Reticulum](https://leviculum.network/docs/appendix/reticulum-specification.html)
protocol, and follows it by regular merges. Every connection is end-to-end
encrypted, nodes are addressed by cryptographic identity, and any node can
relay for others without reading what it carries.

## What the fork adds

| | |
|---|---|
| [Bulk streams](docs/src/concepts/bulk-streams.md) | Reliable, ordered byte streams over a link, up to a thousand side by side, with priorities. For files, and for the pictures of a video call. |
| [Direct links](docs/src/concepts/direct-links.md) | A relayed link moves to a direct UDP path between the two nodes, through their NATs, and back if that path dies. |
| [WebSocket](docs/src/concepts/websocket-interface.md) | Listen and dial over `ws://`, dial `wss://`. As fast as TCP, and it passes where only web traffic does. |
| [Port mapping](docs/src/concepts/port-mapping.md) | Asks the router to forward the listening ports (PCP, NAT-PMP, UPnP). On by default; `port_mapping = no` turns it off. |
| Unordered datagrams | For audio and other media that is worthless when late. They go ahead of messages and files. |
| Admission and privacy | Refuse a link request before answering it, by who and where from; destinations that are never announced; dialling through one named neighbour. |

The [changelog](CHANGELOG.md) lists all of it by version. In the code, a change
that only the fork has is marked `+ciris`.

**Both ends.** Bulk streams, direct links and WebSocket need Leviculum at both
ends, bulk streams from version `0.35.0+ciris.8` on. CIRIS nodes talk to CIRIS
nodes, and that is what the fork is tested for first. Plain Reticulum links
still work with other implementations.

## Speed

One link between two nodes on one machine, over loopback, four cores, release
build. QUIC is quinn 0.11 with CUBIC, on the same machine in the same runs
(2026-12-26 and 27; the machine was a fifth slower on the second day):

| Path | One stream | One each way | A picture of 160 kB, 60 a second | The same beside a file at full speed |
|---|---|---|---|---|
| WebSocket | 4.1 to 5.7 Gbit/s | 5.4 to 7.2 Gbit/s | 2 ms, slowest 18 ms | 5 ms, slowest 26 ms |
| TCP | 3.9 to 5.6 Gbit/s | 4.3 to 6.3 Gbit/s | 2 ms, slowest 18 ms | 5 ms, slowest 29 ms |
| Direct UDP | 2.4 to 3.4 Gbit/s | 3.3 to 4.3 Gbit/s | 2 ms, slowest 22 ms | 3 ms, slowest 26 ms |
| Through a relay | 2.4 to 3.2 Gbit/s | 2.7 to 3.5 Gbit/s | 3 ms, slowest 32 ms | 6 ms, slowest 35 ms |
| QUIC, to compare | 4.9 to 6.1 Gbit/s | 6.0 to 7.6 Gbit/s | 1 ms, slowest 37 ms | 2 ms, slowest 62 ms |

The first figure of a pair is the typical time to deliver one picture. None came
too late. Real networks add their own delay and loss, which loopback has not.

A Reticulum resource, the protocol's own file transfer, carries 0.3 to 0.4
Gbit/s on the same machine. To measure yours:

```sh
cargo test --release -p leviculum-std --test high_rate_bench -- --ignored --nocapture
ONLY=ws cargo test --release -p leviculum-std --test high_rate_bench -- --ignored --nocapture
```

## Use it

Pin a release tag, or a commit:

```toml
[dependencies]
leviculum-core = { git = "https://github.com/CIRISAI/leviculum", tag = "vX.Y.Z+ciris.N" }
leviculum-std = { git = "https://github.com/CIRISAI/leviculum", tag = "vX.Y.Z+ciris.N" }
```

A server that listens for WebSocket connections and relays, and a client that
sends a file over it:

```rust
let mut server = ReticulumNodeBuilder::new()
    .enable_transport(true)
    .add_websocket_server("0.0.0.0:8765".parse()?)
    .storage_path("server")
    .build()
    .await?;
server.start().await?;

let mut client = ReticulumNodeBuilder::new()
    .add_websocket_interface("wss://node.example.org/reticulum")
    .storage_path("client")
    .build()
    .await?;
client.start().await?;

// `address` and `signing_key` are those of a destination the server announced.
let link = *client.connect(&address, &signing_key).await?.link_id();
client.await_link_established(&link).await?;
let mut stream = client.open_bulk(&link, b"holiday.mov").await?;
stream.write(bytes).await?;
stream.finish().await?; // every byte is delivered
```

The whole program is
[`bulk_websocket.rs`](leviculum-std/examples/bulk_websocket.rs):

```sh
cargo run --release -p leviculum-std --example bulk_websocket
```

The server speaks plain `ws://`; for `wss://` put a reverse proxy in front of
it. The [WebSocket page](docs/src/concepts/websocket-interface.md) has the nginx
lines.

## What is where

| | |
|---|---|
| `leviculum-core` | The protocol. No I/O and no clock of its own, `no_std`. |
| `leviculum-std` | The node a host embeds: tokio, the interfaces, storage, NAT traversal. |
| `leviculum-ffi` | The C API. |
| `leviculum-cli` | `lnsd`, the daemon, and its tools (`lnstatus`, `lnpath`, `lnprobe`, `lncp`), and `punch-probe`, which tries a direct link between two machines. |
| `docs/src` | The book: [configuration](docs/src/guide/configuration.md), [architecture](docs/src/architecture.md), and a page for each part. |
| `docs/direct_link` | How a way through two NATs is chosen, with the evidence and a TLA+ model. |

The rest (the messenger, the page browser, the firmware for LoRa boards) is
upstream's work and is carried along. For those, and for ready-made packages, go
to [upstream](https://codeberg.org/Lew_Palm/leviculum): its nightly packages do
not have this fork's changes.

## Build and test

`rust-toolchain.toml` names the compiler, and rustup fetches it. The default
target is musl, so `sudo apt install musl-tools` first.

```sh
cargo build --release -p leviculum-cli --bin lnsd
cargo test -p leviculum-core --lib
cargo test -p leviculum-std --lib
cargo test -p leviculum-std --test bulk_streams --test websocket_interface --test direct_link_upgrade
cargo clippy --workspace -- -D warnings
```

The binaries land in `target/x86_64-unknown-linux-musl/release/`. On another
processor, name its target: `export CARGO_BUILD_TARGET=aarch64-unknown-linux-musl`.
Tests against Python Reticulum need
`git submodule update --init reference/Reticulum reference/LXMF`.

## Releases, bugs and changes

- A release is upstream's version with a number of our own, `v0.35.0+ciris.6`.
  Pin the tag or the commit: a version string does not say which fork it is.
- Bugs in the fork belong in
  [its issues](https://github.com/CIRISAI/leviculum/issues). What upstream has
  too, we report there.
- `git config core.hooksPath .githooks/ciris` switches on the push guard in a
  clone: nothing goes to upstream's own repository, no Claude files go anywhere,
  and no AI credit goes to Codeberg, where contributions to upstream start.
- A test counts once it has been seen to fail without the change it is for. That
  rule and the rest are in [CONTRIBUTING.md](CONTRIBUTING.md).
- A security flaw does not belong in a public issue: see
  [SECURITY.md](SECURITY.md).

## License

AGPL-3.0-or-later, as upstream; see [LICENSE](LICENSE).
[THIRD-PARTY.md](THIRD-PARTY.md) names the other licences in the tree.
