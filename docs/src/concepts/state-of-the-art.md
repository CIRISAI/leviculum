# Compared with the state of the art

Where this fork stands next to other libraries that connect nodes directly, and
next to what calls are made with. As of 2 January 2027 and the version after
`0.36.0+ciris.7` (`+ciris`). What is said about the fork was measured or is tested, and
the page that shows it is linked. What is said about others has its source.

| | Here | Elsewhere | |
| --- | --- | --- | --- |
| A file over a WebSocket or TCP | 5.4 to 6.2 Gbit/s | QUIC: 4.9 to 5.0 on the same machine | level |
| A file over UDP, directly | 3.5 to 3.7 Gbit/s | QUIC: 4.9 to 5.0 | three quarters |
| A picture of 160 kB beside such a file | 1 to 7 ms, the slowest 27 | QUIC: 2 ms, the slowest 31 | close |
| A file that begins on a long, fast TCP line | 2 s until it is at full speed | plain TCP: 2 s | level |
| A call beside somebody else's upload | goes on with what it needs; over TCP a seventh to a quarter of the pictures is late | no figures found | ahead over UDP |
| What goes first | is settled among all links of a node, with a time after which it is worthless | within one connection | ahead |
| What the receiver needs first | its host tells the senders; the one it looks at then loses next to nothing on most lines too narrow for all | is asked by the protocol, a draft | level |
| A picture as good as each viewer's line allows | each sender's host sees what arrives in time | a server measures the line and picks | behind |
| A call through a relay that strangers flood | loses nothing | no figures found | ahead |
| Limits for a peer, and blocking it | on by default | common | level |
| A way through two NATs | also if one of them is hard | often a relay then | ahead, but only shown in a lab |
| Keys that a quantum computer does not break | for all of a link once its hosts give one; leviculum makes none itself | in TLS and in Tailscale | level with a host that has a handshake for it, as CIRISEdge |
| A browser as a node | no | WebRTC, WebTransport | behind |

## Speed

One link between two nodes over loopback, a virtual machine with four cores, three
rounds in turns with quinn 0.11 and CUBIC on 28 December 2026, all built for glibc.
The pictures are those of a call: 30 a second each way, one of them 2 MB, for four
seconds.

| | One stream | One each way | Processor time | A picture | Beside a file at full speed |
| --- | --- | --- | --- | --- | --- |
| WebSocket | 5.8 to 6.2 Gbit/s | 5.3 to 6.6 | 0.5 s per Gbit | 1.3 to 1.4 ms, the slowest 54 | 3.7 to 4.0 ms, the slowest 20 |
| TCP | 5.4 to 6.1 Gbit/s | 6.1 to 6.2 | 0.5 s | 1.3 to 1.4 ms, the slowest 14 | 3.7 to 4.4 ms, the slowest 21 |
| Direct UDP | 3.5 to 3.7 Gbit/s | 4.0 to 4.7 | 0.8 s | 1.3 ms, the slowest 13 | 1.3 to 1.6 ms, the slowest 20 |
| Through a relay | 3.8 to 4.3 Gbit/s | 4.1 to 5.0 | 0.8 s | 1.6 to 1.9 ms, the slowest 20 | 5.3 to 6.5 ms, the slowest 27 |
| QUIC | 4.9 to 5.0 Gbit/s | 5.6 to 5.9 | 0.5 s | 0.8 to 0.9 ms, the slowest 38 | 1.7 to 1.9 ms, the slowest 31 |

A picture is given by its typical time. With BBR instead of CUBIC, quinn was a
little slower and its slowest picture took 77 ms. On a line of 10 Gbit/s between two
machines, four implementations of QUIC were measured at 2.4 to 8.2 Gbit/s (cited in
[Networking 2025](https://networking.ifip.org/2025/images/Net25_papers/1571125566.pdf)).
Reticulum's own file transfer carries 0.2 to 0.7 Gbit/s on the same machine.

This page said before that over UDP the fork was half as fast as QUIC. The fork had
been built for musl then, whose memory allocator is slow, and quinn for glibc. A host
that is built for musl should bring another allocator: with mimalloc it is as fast as
the table says.

**Behind: UDP takes more processor time.** A quarter of it is HMAC-SHA256, which every
packet of a Reticulum link has. QUIC seals with AES-GCM, which does both in one go.

**Level: long, fast TCP and WebSocket lines.** At 400 Mbit/s and 80 ms round trip
a stream carries 240 to 270 Mbit/s in its second second and 300 to 350 after that,
beside a call. Until `0.36.0+ciris.4` it took more than ten seconds to get there.
Plain TCP takes two.

## Calls

**Ahead: order among all peers.** A node with ten links has one uplink. Its
sessions tell each other, and their peers, what they have to send and how
important it is. The more important goes first, and a picture that is too late is
given up on both sides ([Bulk streams](bulk-streams.md#who-goes-first)). In
WebTransport a group of streams belongs to one connection
([W3C](https://www.w3.org/TR/webtransport)). The order is exact only when the node
is told what its uplink takes (`set_egress_rate`). Without that the streams share by
rules that take a round trip or two. A node can look for the rate itself
(`docs/egress-scheduler.md` has how). That is off by default until it has been measured
to the end beside other traffic (leviculum#138).

**Ahead: a call beside somebody else's upload.** A TCP upload on the same line fills
the router's queue and takes what others leave. A call here does not leave it what it
needs itself ([with figures](bulk-streams.md#beside-somebody-elses-upload)).

**Level: what the receiver needs first.** In Media over QUIC, still a draft, a
subscriber can say in which order it wants what it asked for
([draft 23](https://www.ietf.org/archive/id/draft-ietf-moq-transport-23.html)). Here the
receiver's host says it to the senders' hosts in a message of its own, and they give
their streams the priority. Whom it looks at loses 1 % at the most in a minute then, also
where its line carries only half of all the pictures, and 6 % where the router lets
connections take turns. Beside somebody's download it is more, and where packets come in
clumps, as on some radios, it helps little
([with figures](bulk-streams.md#more-than-a-viewers-line-carries)). leviculum has no
message of its own for it.

**Behind: nobody picks the quality for each viewer.** A conference server measures what
each viewer's line takes and sends the picture that fits
([LiveKit](https://docs.livekit.io/reference/internals/livekit-sfu)). Such a server
knows who watches what. A relay here is not to learn that, for priorities are inside the
link's encryption. Each sender sees what of its own arrives in time, and its host has to
send less.

**Missing:** error correction for lossy lines, and the marks with which routers say
that a queue grows (ECN).

## Strangers

**Ahead: a call through a relay under a flood.** With up to a million packets a
second from a stranger, the call through the relay loses nothing, and 19 in 20 of
its packets are there after 3 ms ([What a relay does for others](relaying.md#a-relay-under-a-flood)).
On a plain UDP interface, where everybody's packets come in on one socket, a call
beside a stranger with half a million to a million packets a second loses at most 3 of
600. In version 0.36.0+ciris.3 it lost 67 to 475.

**Level: limits for each neighbour.** What one may send is limited by what it costs
this node, and an address that floods a server is blocked for 10 minutes to an hour
([Traffic rules](traffic-rules.md#what-one-neighbour-may-send)). Over UDP, where
anybody can write any address, nobody is blocked and nobody can push out what somebody
else sent. The others:

| | |
| --- | --- |
| [Reticulum 1.6.2](https://pypi.org/project/rns/1.6.2/) | stops reading from whoever sends the most when it is 90 % full; ignores an address for 12 h that connects briefly again and again |
| [go-libp2p](https://pkg.go.dev/github.com/libp2p/go-libp2p/p2p/host/resource-manager) | 8 connections from an IPv4 address; peers on a list of trusted ones have limits of their own |
| [WireGuard](https://www.wireguard.com/papers/wireguard.pdf) | under load an address has to show that it is its own, then has 20 handshakes a second |

**What is decided by whom.** Whom a node trusts and what it consents to only its
host knows, and it is asked: before a link is answered
([Refusing a link request](link-admission.md)), before a link is passed on
(`set_forward_admission`), and before an address is shown for a direct path. It can
block an address or an identity itself. And it can vouch for whoever is at the other
end of a link, who then gets in where a stranger does not: when somebody else had the
address blocked, or when strangers hold all the places. libp2p has a list of trusted
addresses for that.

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
HMAC-SHA256, with new keys for each link. The exchange does not hold against a
quantum computer. TLS has one that does since August 2026
([RFC 10024](https://datatracker.ietf.org/doc/rfc10024/)), and Tailscale has it on
by default since December
([blog](https://tailscale.com/blog/pqc-key-exchange)).

leviculum has none of its own, because a link request has no room for one and other
Reticulums would not know it. It takes the key from its host: two hosts that have
agreed on a secret over the link, as CIRISEdge does with X25519 and ML-KEM-768, give
it to their nodes, and from then on all that goes over the link is under it, the
nodes' own packets too ([how](quantum-safe-links.md)). They can change it while the
link runs. Without one the link's own key stays the same until it ends.

No outside party has audited the code.

## What is missing, in one list

- An uplink limit that a node finds by itself without being asked to (leviculum#138).
- A receiver that says how much its line takes. What it needs first its host says.
- A node that passes a picture on to many viewers, to each what its line takes.
- A browser. The core builds for WebAssembly, and the server speaks WebSocket. The
  part between them is missing.
- Success rates of direct paths from the field.
