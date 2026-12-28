# Compared with the state of the art

Where this fork stands next to other libraries that connect nodes directly, and
next to what calls are made with. As of 28 December 2026 and `0.36.0+ciris.3`
(`+ciris`). What is said about the fork was measured or is tested, and the page
that shows it is linked. What is said about others has its source.

| | Here | Elsewhere | |
| --- | --- | --- | --- |
| A file over a WebSocket or TCP | 4.3 to 4.6 Gbit/s | QUIC: 5.3 on the same machine | close |
| A file over UDP, directly | 2.6 to 2.7 Gbit/s | QUIC: 5.3 | half |
| A picture of 160 kB beside such a file | 3 to 7 ms, the slowest 49 | QUIC: 1 to 2 ms, the slowest 34 | close |
| A file that begins on a long, fast TCP line | over 10 s until it is at full speed | plain TCP: 2 s | behind |
| What goes first | is settled among all links of a node, with a time after which it is worthless | within one connection | ahead |
| What the receiver needs first | is not asked | is asked | behind |
| A call through a relay that strangers flood | loses nothing | no figures found | ahead |
| Limits for a peer, and blocking it | for the next version | common | behind |
| A way through two NATs | also if one of them is hard | often a relay then | ahead, but only shown in a lab |
| Keys that a quantum computer does not break | none in a link | in TLS and in Tailscale | behind |
| A browser as a node | no | WebRTC, WebTransport | behind |

## Speed

One link between two nodes over loopback, a virtual machine with four cores, three
rounds in turns with quinn 0.11 and CUBIC on 28 December 2026. The pictures are those
of a call: 30 a second each way, one of them 2 MB, for four seconds.

| | One stream | One each way | Processor time | A picture | Beside a file at full speed |
| --- | --- | --- | --- | --- | --- |
| WebSocket | 4.3 to 4.5 Gbit/s | 5.8 to 6.3 | 0.6 s per Gbit | 2.0 to 2.7 ms, the slowest 20 | 4.5 to 5.1 ms, the slowest 27 |
| TCP | 4.5 to 4.6 Gbit/s | 4.4 to 5.0 | 0.7 s | 2.1 to 2.4 ms, the slowest 23 | 5.4 to 5.8 ms, the slowest 29 |
| Direct UDP | 2.6 to 2.7 Gbit/s | 3.1 to 3.4 | 1.0 s | 2.3 to 2.4 ms, the slowest 21 | 2.6 to 2.9 ms, the slowest 20 |
| Through a relay | 2.5 to 2.8 Gbit/s | 2.4 to 2.6 | 1.1 s | 2.8 to 3.0 ms, the slowest 26 | 6.5 to 7.1 ms, the slowest 49 |
| QUIC | 5.3 Gbit/s | 6.1 to 6.4 | 0.5 s | 0.7 ms, the slowest 38 | 1.0 to 1.5 ms, the slowest 34 |

A picture is given by its typical time. With BBR instead of CUBIC, quinn was a
little slower and its slowest picture took 92 ms. On a line of 10 Gbit/s between two
machines, four implementations of QUIC were measured at 2.4 to 8.2 Gbit/s (cited in
[Networking 2025](https://networking.ifip.org/2025/images/Net25_papers/1571125566.pdf)).
Reticulum's own file transfer carries 0.3 to 0.4 Gbit/s on the same machine.

**Behind: long, fast TCP and WebSocket lines.** At 400 Mbit/s and 80 ms round trip
a stream takes more than ten seconds until it uses the line. Over UDP it takes
three, and plain TCP takes two.

## Calls

**Ahead: order among all peers.** A node with ten links has one uplink. Its
sessions tell each other, and their peers, what they have to send and how
important it is. The more important goes first, and a picture that is too late is
given up on both sides ([Bulk streams](bulk-streams.md#who-goes-first)). In
WebTransport a group of streams belongs to one connection
([W3C](https://www.w3.org/TR/webtransport)). The order is exact only when the node
is told what its uplink takes (`set_egress_rate`). It does not find that out by
itself, and then the streams share by rules that take a round trip or two.

**Behind: the receiver has no say.** The sender alone decides what goes first. In
Media over QUIC, still a draft, a subscriber can say in which order it wants what
it asked for
([draft 23](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html)). A
conference server measures what each viewer's line takes and picks the quality for
it ([LiveKit](https://docs.livekit.io/reference/internals/livekit-sfu)). Such a
server knows who watches what. A relay here is not to learn that: priorities are
inside the link's encryption. So the receiver has to tell its senders, and it can't
yet.

**Missing:** error correction for lossy lines, and the marks with which routers say
that a queue grows (ECN).

## Strangers

**Ahead: a call through a relay under a flood.** With up to a million packets a
second from a stranger, the call through the relay loses nothing, and 19 in 20 of
its packets are there after 3 ms ([What a relay does for others](relaying.md#a-relay-under-a-flood)).
On a plain UDP interface, where everybody's packets come in on one socket, it does
not hold: there a call loses between a tenth and four fifths.

**Behind: limits for each peer.** There are limits for what a node keeps and for
how many connect from one address, and strangers' work comes last. What one
neighbour may send is not limited yet, and none is blocked. Others do:

| | |
| --- | --- |
| [Reticulum 1.6.2](https://pypi.org/project/rns/1.6.2/) | stops reading from whoever sends the most when it is 90 % full; ignores an address for 12 h that connects briefly again and again |
| [go-libp2p](https://pkg.go.dev/github.com/libp2p/go-libp2p/p2p/host/resource-manager) | 8 connections from an IPv4 address; peers on a list of trusted ones have limits of their own |
| [WireGuard](https://www.wireguard.com/papers/wireguard.pdf) | under load an address has to show that it is its own, then has 20 handshakes a second |

**What is decided by whom.** Whom a node trusts and what it consents to only its
host knows, and it is asked: before a link is answered
([Refusing a link request](link-admission.md)), before a link is passed on
(`set_forward_admission`), and before an address is shown for a direct path. What
is missing is the reverse: a host cannot say that a neighbour is one it trusts.

## Ways through NATs

Direct paths are looked for as others do it: the address is learned from a node
outside, both ends send at once, and IPv6 is tried. The router can be asked for a
port as well (PCP, NAT-PMP, UPnP), if the host allows that. If the ports of one side
cannot be known beforehand, many are tried from many sockets, toward a peer that the
host trusts ([Direct links](direct-links.md)).

In the lab with real nodes behind simulated NATs, on the commit of this version,
three attempts each:

| | a direct path |
| --- | --- |
| both easy (the port is the same for every destination) | 3 of 3 |
| one hard, the peer trusted | 3 of 3, on either side |
| one hard, the peer a stranger | none, it stays on the relay |
| both hard | none, it stays on the relay |

[Tailscale](https://tailscale.com/docs/reference/device-connectivity) relays a pair
with one hard NAT by its own table, and says that well over nine in ten of its
connections are direct
([blog](https://tailscale.com/blog/nat-traversal-improvements-pt-1)). In a study of
libp2p the same step worked for 70 % ([paper](https://arxiv.org/html/2510.27500v1)).
**Nobody has measured the fork in the field.** A node counts how its attempts end
(`direct_link_outcomes()`), and somebody would have to collect that.

A link uses one path at a time. QUIC can use several at once since November 2026
([RFC 10069](https://www.rfc-editor.org/rfc/rfc10069.html)).

## Keys

A link has the cipher that Reticulum gives it: X25519, Ed25519, AES-256 and
HMAC-SHA256, with new keys for each link. They stay the same until it ends. Nothing
in it holds against a quantum computer, while TLS has a way since August 2026
([RFC 10024](https://datatracker.ietf.org/doc/rfc10024/)), and Tailscale has it on
by default since December
([blog](https://tailscale.com/blog/pqc-key-exchange)). A host can put its own
encryption above the link, as CIRISEdge does.

No outside party has audited the code.

## What is missing, in one list

- A file that is at full speed soon on a long TCP or WebSocket line.
- Limits for each neighbour, blocking, and a way to say whom the node trusts. The
  same on UDP.
- An uplink limit that a node finds by itself.
- A receiver that says what it needs first, and how much its line takes.
- A node that passes a picture on to many viewers, to each what its line takes.
- A browser. The core builds for WebAssembly, and the server speaks WebSocket. The
  part between them is missing.
- Success rates of direct paths from the field.
