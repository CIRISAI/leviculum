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
| [Quantum-safe links](docs/src/concepts/quantum-safe-links.md) | Two hosts that have agreed on a key which a quantum computer does not break put all of a link under it. |
| [Direct links](docs/src/concepts/direct-links.md) | A relayed link moves to a direct UDP path between the two nodes, through their NATs, and back if that path dies. When the host asks for it, and the other end allows it. |
| [WebSocket](docs/src/concepts/websocket-interface.md) | Listen and dial over `ws://`, dial `wss://`. As fast as TCP, and it passes where only web traffic does. |
| [Port mapping](docs/src/concepts/port-mapping.md) | Asks the router to forward the listening ports (PCP, NAT-PMP, UPnP). On by default; `port_mapping = no` turns it off. |
| [Datagrams](docs/src/concepts/datagrams.md) | For audio and other media that is worthless when late: unordered, and never sent twice. They go ahead of files. |
| [Order on the uplink](docs/egress-scheduler.md) | What is urgent goes first, whichever peer it is for, once the node is told what its uplink takes. |
| [Relays under load](docs/src/concepts/relaying.md) | A stranger who floods a relay ends no call that goes through it. |
| [Limits for neighbours](docs/src/concepts/traffic-rules.md) | What one neighbour may send has a limit, over TCP, WebSocket and UDP. An address that floods a node is blocked for a while. The host can block an address or an identity itself. |
| Admission and privacy | [Refuse a link request](docs/src/concepts/link-admission.md) before answering it, by where it comes from; [destinations that are never announced](docs/src/concepts/private-destinations.md); dialling through one named neighbour. |

[What is on, and what a host turns on](docs/src/concepts/what-is-on.md) lists each
with its switch, and [Compared with the state of the art](docs/src/concepts/state-of-the-art.md)
says what is still missing. The [changelog](CHANGELOG.md) has all of it by version.
In the code, a change that only the fork has is marked `+ciris`.

**Both ends.** Bulk streams, WebSocket and datagrams need this fork at both ends:
streams from version `0.35.0+ciris.8` on, WebSocket from `0.35.0+ciris.1`,
datagrams from `0.34.0+ciris.2`. CIRIS nodes talk to CIRIS nodes, and that is what
the fork is tested for first. Plain Reticulum links still work with other
implementations.

## Speed

One link between two nodes on one machine, over loopback, four cores, release
build. QUIC is quinn 0.11 with CUBIC, on the same machine, built alike and in turns
with it (`0.36.0+ciris.4`, 2026-12-28, three rounds):

| Path | One stream | One each way | A picture of 160 kB, 30 a second each way | The same beside a file at full speed |
|---|---|---|---|---|
| WebSocket | 5.8 to 6.2 Gbit/s | 5.3 to 6.6 Gbit/s | 1 ms, slowest 54 ms | 4 ms, slowest 20 ms |
| TCP | 5.4 to 6.1 Gbit/s | 6.1 to 6.2 Gbit/s | 1 ms, slowest 14 ms | 4 ms, slowest 21 ms |
| Direct UDP | 3.5 to 3.7 Gbit/s | 4.0 to 4.7 Gbit/s | 1 ms, slowest 13 ms | 1 to 2 ms, slowest 20 ms |
| Through a relay | 3.8 to 4.3 Gbit/s | 4.1 to 5.0 Gbit/s | 2 ms, slowest 20 ms | 5 to 7 ms, slowest 27 ms |
| QUIC, to compare | 4.9 to 5.0 Gbit/s | 5.6 to 5.9 Gbit/s | 1 ms, slowest 38 ms | 2 ms, slowest 31 ms |

The first figure of a pair is the typical time to deliver one picture. None came
too late. Real networks add their own delay and loss, which loopback has not.

A Reticulum resource, the protocol's own file transfer, carries 0.2 to 0.7
Gbit/s on the same machine. To measure yours:

```sh
T="--release --target x86_64-unknown-linux-gnu -p leviculum-std"
cargo test $T --test high_rate_bench one_link -- --ignored --nocapture
ONLY=ws cargo test $T --test high_rate_bench one_link -- --ignored --nocapture
```

Without `--target` this repository builds for musl, whose memory allocator makes a
stream a third slower or more. A program that brings mimalloc, as those here do, is as
fast there as the table says.

## Use it

Pin a release tag, or a commit:

```toml
[dependencies]
leviculum-core = { git = "https://github.com/CIRISAI/leviculum", tag = "vX.Y.Z+ciris.N" }
leviculum-std = { git = "https://github.com/CIRISAI/leviculum", tag = "vX.Y.Z+ciris.N" }
```

A server that listens for WebSocket connections and relays, and a client that
sends a file over it:

```rust,no_run
use leviculum_core::DestinationHash;
use leviculum_std::driver::ReticulumNodeBuilder;

type Result<T> = std::result::Result<T, Box<dyn std::error::Error>>;

async fn server() -> Result<()> {
    let mut node = ReticulumNodeBuilder::new()
        .add_websocket_server("0.0.0.0:8765".parse()?)
        .storage_path("server".into())
        .build()
        .await?;
    node.start().await?;
    // A node that does not ask for them takes no streams.
    let mut incoming = node.bulk_incoming();
    while let Some(mut stream) = incoming.next().await {
        println!("{}", String::from_utf8_lossy(stream.meta()));
        while let Some(bytes) = stream.chunk().await? {
            println!("{} bytes", bytes.len());
        }
    }
    Ok(())
}

/// `address` and `key` are those of a destination that the server announces.
async fn client(address: DestinationHash, key: [u8; 32], file: Vec<u8>) -> Result<()> {
    let mut node = ReticulumNodeBuilder::new()
        .enable_transport(false) // a node relays for others unless told not to
        .add_websocket_interface("wss://node.example.org/reticulum")
        .storage_path("client".into())
        .build()
        .await?;
    node.start().await?;
    let link = *node.connect(&address, &key).await?.link_id();
    node.await_link_established(&link).await?;
    let mut stream = node.open_bulk(&link, b"holiday.mov").await?;
    stream.write(file).await?;
    stream.finish().await?; // every byte is delivered
    Ok(())
}
```

The whole program, with the destination it announces, is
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
cargo test -p leviculum-std --test bulk_streams --test bulk_uplink --test websocket_interface --test direct_link_upgrade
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
