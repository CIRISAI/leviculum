# A node in the browser

*CIRIS fork, leviculum#108 and #109.*

A browser can't open raw TCP or UDP sockets, so a browser node reaches the
mesh over a WebSocket to a leviculum node. `leviculum-web` is that node:
`leviculum-core` compiled to WebAssembly, plus a small shim over the
browser's `WebSocket`, `setTimeout`, `performance` and `crypto` APIs. The
server end is the `WebSocketServerInterface` in `leviculum-std` (#109, item
1).

This page answers four questions the CIRISEdge team asked.

## What the WASM target covers

There are two layers, and each one is tested.

**Core only.** `leviculum-core` builds for `wasm32-unknown-unknown`, with
and without default features (`cargo check-wasm`). Its lib tests also *run*
on `wasm32-wasip1` under wasmtime:

```sh
cargo test -p leviculum-core --lib --target wasm32-wasip1   # runner: wasmtime
```

All 2642 tests pass. Seven are ignored: four that are ignored on every target
(benches and sweeps), and three that are ignored on wasm only. A panic aborts
the whole module on wasm, because it has no unwinding, so the two
`should_panic` tests (`test_envelope_data_too_large`,
`test_stream_data_message_invalid_stream_id`) can't run there. WASI also has
no threads, which rules out `capture_is_thread_local`. All three carry
`cfg_attr(target_family = "wasm", ignore = ...)`; none was deleted. On wasm,
proptest is built without its `fork` and `timeout` features (they spawn
processes).

**A usable node.** `leviculum-web` adds an interface and a driver. Its JS
class, `WebNode`, does the following:

| Call | What it does |
|---|---|
| `new WebNode(secret?)` | Restores the identity from its 64-byte secret, or creates a new one |
| `identitySecret()`, `identityHash()` | Export the secret (the page persists it) and the identity hash |
| `registerDestination(app, aspects, acceptLinks)` | Registers an inbound SINGLE destination and returns its hash |
| `announce(dest, appData?)` | Announces the destination; it is announced again each time the socket opens |
| `connect(url)`, `disconnect()`, `connected` | Opens `ws://` or `wss://` and reconnects with backoff |
| `requestPath(dest)`, `hasPath(dest)` | Path discovery |
| `openLink(dest)` | Returns the link id. Throws, after sending a path request, if no announce has been heard yet |
| `send(link, bytes)` | Sends a Channel message, reliable and ordered. Throws `Busy` or `PacingDelay` when the window is full |
| `closeLink(link)` | Closes the link |
| `onEvent(fn)` | Receives `{type, ...}` events: `connected`, `disconnected`, `announce`, `pathFound`, `linkEstablished`, `message`, `linkData`, `linkClosed`, `packet` |
| `injectFrame(bytes)` | Feeds in a frame that arrived some other way |

Hashes are passed as 32-digit hex strings and payloads as `Uint8Array`.

The node is an endpoint: transport is off, and it has one interface. Some
things are deliberately out of scope for now:

- Resources (file transfer), requests and responses, and LXMF are not
  exposed, although core has all of them.
- IFAC is not supported.
- Storage is `MemoryStorage`, so paths and known identities are lost when
  the page reloads. Only the identity is meant to persist, and keeping it is
  the page's job.
- `leviculum-std` (tokio, sockets) does not build for the browser, and the
  web crate doesn't depend on it.

Size: the `wasm-release` profile (`opt-level = "z"`, fat LTO, one codegen
unit, `panic = "abort"`) gives a 764,392-byte module after wasm-bindgen and
wasm-opt, or 275,920 bytes gzipped. The plain release profile gives
1,258,185 bytes (396,462 gzipped).

```sh
wasm-pack build leviculum-web --target web --profile wasm-release --out-dir www/pkg
```

`leviculum-web/www/` holds an example page.

## Which runtime and timer it expects

None: there's no async runtime and no tokio. The page's own event loop
drives the node, on a single thread with `Rc<RefCell<_>>`:

- **Inbound.** The socket's `onmessage` hands one packet to core
  (`handle_packet`).
- **Timer.** After every entry into the node, the shim re-arms one
  `setTimeout` for core's `next_deadline()`, clamped to between 1 ms and
  1 s, or 1 s when core has no deadline. This is the same clamp the std
  driver's event loop uses (`leviculum-std/src/driver/mod.rs`, the
  `next_poll` interval). When the timer fires, it calls `handle_timeout`.
- **Clock.** `now_ms` is `performance.timeOrigin + performance.now()`. It is
  monotonic and epoch-sized. Wall time for announce timestamps comes from
  `Date.now()`.
- **Randomness.** getrandom 0.2's `js` backend (`crypto.getRandomValues`).
  Core itself takes any `CryptoRngCore` and doesn't pull in getrandom. The
  `js` feature is enabled in `leviculum-web/Cargo.toml`, for
  `wasm32-unknown-unknown` only, so no other target or crate sees it.

The globals the shim uses exist in a window and in a worker alike, so the
node can also run in a Web Worker.

On native platforms, edge keeps `leviculum-std` on tokio, and nothing there
changes. The browser crate's driver is split so that edge, or anything else,
can reuse it without the JS layer. `leviculum_web::host::Host` is sans-IO
and browser-free. You call `receive(frame)` for each inbound message, call
`tick()` at `next_deadline()`, and after each call send `take_outbox()` (one
message per entry) and handle `take_events()`. Any single-threaded loop can
drive it, including `wasm-bindgen-futures` inside an edge WASM build. Its
tests run two `Host`s back to back on the host under plain `cargo test`.

## The client and server split

- **The browser is a client only.** A page can't listen. `connect(url)`
  dials the `WebSocketServerInterface` of a std node.
- **The server is `leviculum-std`.** It runs under the same admission
  control as the TCP server (per-source and total caps, and the timeout for
  silent clients), because browser clients arrive from shared addresses.
  Each accepted connection becomes its own interface. The std side also has
  a `WebSocketClientInterface`, so two std nodes can link over WebSocket too.
- **TLS.** The browser handles `wss://`. A page served over HTTPS has to
  use `wss://`, because browsers block mixed content. The std server speaks
  plain `ws://` and sits behind a reverse proxy that terminates TLS.
- **Reaching the mesh.** Python RNS has no WebSocket interface, so these
  links run from leviculum to leviculum. The server node bridges them onto
  the rest of the mesh like any other interface, and forwards when transport
  is on. Two browsers reach each other through a server node.

## Wire and framing compared with TCP

The packets are the same; only the delimiting differs.

- **TCP** is a byte stream, so packets are delimited with HDLC-style
  framing: `0x7E` flags, with `0x7E` and `0x7D` escaped as `0x7D, byte ^
  0x20`, and no CRC (`leviculum-core/src/framing/hdlc.rs`,
  `leviculum-std/src/interfaces/tcp.rs`). This matches Python's
  `TCPInterface`.
- **WebSocket** already delimits messages. Each Reticulum packet is one
  binary WebSocket message, with its bytes exactly as the transport hands
  them to an interface (the IFAC wrapper included, on an IFAC'd server
  interface). There's no HDLC, no KISS and no escaping, and the client sets
  `binaryType = "arraybuffer"`. A text message breaks the protocol, and the
  std server closes the connection with code 1003. The browser node ignores
  text.
- **MTU and bitrate.** Both ends report the TCP interface's values: a
  hardware MTU of 16384 (for its 10 Mbit/s bitrate guess), which is the
  ceiling for a link MTU upgrade. The std server refuses any message longer
  than that.
