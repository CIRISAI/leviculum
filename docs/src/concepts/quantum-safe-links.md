# Quantum-safe links (CIRIS fork)

The key of a link comes from X25519. Whoever records a link today and has a
quantum computer one day undoes that exchange and reads all of it. Reticulum's
link request has no room for an exchange that withstands one, and no other
Reticulum would understand it.

But two hosts with a link have something to talk over. They can run a handshake
of their own there, with X25519 and ML-KEM-768 together as CIRISEdge does, or
have agreed on a secret long before. That secret they give to their nodes, and
from then on **everything on the link is sealed under a key made of theirs and
the link's**, what the nodes say to each other included.

```rust
use leviculum_std::{HostKey, HostKeyState, NodeEvent};

// Both hosts, each as soon as it has the secret, and with the same number.
node.set_host_key(&link_id, 0, &HostKey::new(secret))?;

// Later, from the event stream:
NodeEvent::LinkKeyed { link_id, key, state } => match state {
    state if state.seals() => { /* whatever is secret can go now */ }
    HostKeyState::Unanswered => match node.host_key_state(&link_id) {
        Some((_, state)) if state.seals() => { /* safe under the one before */ }
        _ => { /* close the link, or go on without */ }
    },
    _ => {}
}
```

leviculum makes no such secret and agrees on none. It does not know who the peer
is either: the hosts' handshake says that.

## What a host does

1. **Derive 32 bytes for this** from what the handshake gave, with a label of
   their own and bound to the link, for example HKDF-SHA256 with the link id as
   the salt. Not the key that something else is sealed with. The id has to be the
   one that both ends see: `wire_link_id()`.
2. **Give them to the node** as soon as they are there. The call waits for nothing, so
   it can stand in the step of the handshake that makes them. One end has them half a
   round trip before the other, which does not matter.
3. **Wait for `state.seals()`** with whatever must never be under X25519 alone. If
   nothing gets lost it comes half a round trip after the second host gave its key,
   or before. On `Unanswered` look which key the link is under, and if it is none,
   decide whether it may go on so.
4. **Give another** the same way whenever there is one, for example once the
   handshake has shown who the peer is, **with a higher number**. Both hosts give a
   key the same number. It says which of two is the newer one, so it does not matter
   in which order they come. A handshake has such a number of its own, the phase or
   the round. If one is run again, it needs a new one: maybe one end was through
   with it, and refuses another key of the same number (`HostKeyNumberTaken`).

The link goes to the highest number that both hosts have given, and never back to
a lower one. A node has room for three of these keys. An old one makes room a while
after the peer has gone past it, a second, or up to ten on a slow link. Until then a
fourth is refused (`TooManyHostKeys`). So three that the other host never gives take
all there is, and then only a new link helps.

| `HostKeyState` | |
|---|---|
| `Waiting` | The peer has not shown yet that it has the key too. All goes on under the one before, at first the link's own. |
| `Unanswered` | This end has asked five times. That takes eight seconds, or sixty round trips if those are longer. The peer's host has given no such key, its version knows of none, or somebody holds back what the nodes say about it. This end goes on asking, ever less often, and at once if its host gives the key again. |
| `Sealing` | The peer has it: all that this end sends is under it. |
| `Holds` | And all that the peer sends. |

`host_key_state(&link_id)` says at any time which key the link is under and how far
it has got with that, or with the newest if it is under none.

**A node that will not do without** is built with `links_need_host_key()`:

- It opens and takes no stream on a link that has no key (`NoKey`), and lets no
  address for a [direct path](direct-links.md) onto one: proposing one fails with
  `NoHostKey`, and a peer that proposes one hears "not yet".
- What comes under the link's own key is refused from the moment on that the peer
  seals under the hosts'. A datagram that is overtaken just then is lost.
- A Channel message that came before and still waits for one that is missing is
  dropped then. The peer sends it again, for it was not told that it is here. What
  nothing is missing for goes to the host as ever, even if that reads it later.
- A file that was on its way cannot be put together any more. Its sender hears so
  when the last part is in (`ResourceFailed`), and has to start it again.
- The host's own messages go out before that all the same, because its handshake
  has to.

## What is covered

| On the link | |
|---|---|
| Channel messages, datagrams, plain packets, requests and their answers | sealed, with their numbers and lengths |
| Resources: advertisement, parts, requests for parts, cancelling, and the proof that all of it has arrived | sealed |
| [Bulk streams](bulk-streams.md) | sealed, with names, offsets, priorities and codes |
| Direct paths: every address, and the secret that picks the path | sealed |
| Who identifies themselves, and the end of the link | sealed, if it comes after the key |
| The proof that a packet has arrived | an HMAC under the key, not an Ed25519 signature. So nobody forges one who breaks Ed25519 |

| Not covered | |
|---|---|
| Announces, path requests, the link's own request and proof, the hosts' handshake | They come before the key. Who dialled whom can be read from them, if the handshake says it before its keys are there |
| A packet's header and length, and when it goes | Every relay has to see them: which link, how many hops, what kind of packet |
| Keepalives | One byte, the same for everybody |
| A resource that was on its way when the key came | It is finished as it was begun, under the key before, or not at all with `links_need_host_key()`. The next one is under the new one |
| The first packets that open a way through a NAT | They carry a token that anybody on that way sees. The way is chosen with the secret from the link |

Without such a key the proof that a whole resource has arrived goes in the clear, as
the reference sends it. It is a hash over the contents, and somebody with a guess at
those can test it.

Sealing costs what it did: the same AES-256 and HMAC-SHA256 with another key, and
no byte more in a packet. A proof is shorter, 48 bytes and not 96, and takes no
signature. Only the one for a whole resource gets longer, by 64 bytes, and the question
for one that was lost. Going over takes three to six packets of 83 bytes.

## How safe it is

- **Who knows only one of the two keys opens nothing** that goes out from `seals()`
  on, **and forges nothing** once the link `holds()`. If the hosts' handshake should
  turn out to be weak, X25519 still holds against everybody without a quantum
  computer, and the other way round.
- **AES-256 and SHA-256 hold against a quantum computer** as far as anybody knows.
  It halves the bits that a search has to go through, and 128 are left.
- **A relay learns nothing new** but that one more kind of packet passes a few times
  when a link gets a key, and every six minutes as long as the peer does not answer.
- **Keys are not wiped** from the memory when a link ends, neither these nor the
  link's own.

### Somebody who breaks X25519 while the link is there

All this protects what is recorded today. It is harder against somebody who has the
link's own key while the link begins, and who can hold packets back:

- **They can put the key off, but not unseen.** The link stays under its own key, and
  both hosts hear `Unanswered`. Once the nodes' words get through again the link goes
  over by itself, at the next one that is due. That can be six minutes, or no time if
  the host gives the key again.
- **What this end sends is safe from `seals()` on**, for only the peer's host could
  answer.
- **What this end takes is the peer's from `Holds` on**, and in the default mode only
  after another second, or a round trip if that is longer, but no more than ten
  seconds: so long a packet under the key before is taken, because packets overtake
  each other. With `links_need_host_key()` it is so at once.
- **What it took before is only as safe as X25519, and part of that is handed on
  later.** `LinkKeyed` comes to the host before messages that wait for it. And in the
  default mode a Channel message that came early waits in the node until none is
  missing before it, however long that takes.
- **It can have consequences.** Whoever sent messages in the peer's name has used up
  their numbers. The peer's own messages of those numbers then look like repeats: the
  node proves them and does not hand them on.

So a host that has to be safe from that goes by nothing that a message says by coming
after `Holds`. It seals and numbers its messages itself, as CIRISEdge does. Or both say
how many they have sent, with an HMAC over it that is made with another key from the same
handshake: without one, that count can be made up as well.

## Peers that know nothing of it

Reticulum in Python, upstream's leviculum and the fork before this version ignore
the packet about the key. The link goes on as before, streams too, and the host
hears `Unanswered`.

The fork's `0.36.0+ciris.5` has `set_bulk_key()`, for a link's
[streams alone](bulk-streams.md#a-key-of-the-hosts). It says nothing on the wire
about that. A host whose peers may still have that version gives the key to both:
`set_bulk_key()` first, then `set_host_key()`. Once the link is under the second, the
first has no effect any more.

## On the wire

For whoever builds the same, or reads a capture. The code is
`leviculum-core/src/link/host_key.rs`, and one of its tests has values that were
made with other code.

**The keys.** HKDF-SHA256 over the host's 32 bytes and the link's own 64, with the
link id on the wire as the salt and `leviculum link packets, link key and host key`
and the number, four bytes, the highest first, as the info. That gives 96 bytes: 64 in
place of the link's key (32 for HMAC, then 32 for AES), and 32 for proofs. Streams have
a key of their own from the same input, 64 bytes with `leviculum bulk packets, link key
and host key` and no number.

**The sign.** A data packet on the link with context `0xF2`. Its token is under the
key it speaks of and says one byte: bit 0, "I seal under this key or a newer one"; bit 1,
"I have not seen you do so, please answer".

**The rules.**

- Of two keys the one with the higher number is the newer. All are newer than the
  link's own.
- An end that is given a key sends a sign under it with bit 1, unless it has seen the
  peer seal under it already.
- It seals under the newest key that the peer has shown to have: by a sign, or by
  any other packet under it.
- It answers a sign that asks, with bit 1 clear unless it wants to know itself.
- It repeats its own for every key that is newer than what it has seen the peer seal
  under: after half a second or four round trips, whichever is longer but no more than
  30 seconds, then twice as long after each, and in the end every six minutes.
- A sign that it cannot open it keeps, one per link, and tries it when its host
  gives the next key.
- Once the peer seals under a key, older ones are taken for one second more, or one
  round trip on a slower link, but no more than ten seconds. Streams always have one
  second. With `links_need_host_key()` the link's own is not taken any more at all.

**The proof.** The first 16 bytes of the packet's hash, then HMAC-SHA256 under the
proof key over one byte, 1 if the end that asked for the link proves it and else 0,
and the whole hash of 32 bytes. An end sends one as soon as it seals under a key of
the hosts', and signed ones before.

**The proof for a whole resource.** What the reference sends in the clear as a proof
packet (the resource's hash and the proof, 64 bytes) is sealed in a data packet with the
same context, `0x05`. An end that asks for it again seals the resource's hash in a packet
with context `0x08`, instead of the hash of the proof packet in the clear.

```text
   the dialler                              the dialled
        |  <---- handshake of the hosts ----->  |
        |                                       |  has the key
        |  <------ sign: please answer -------  |  still seals under the old one
        |  kept: no key opens it yet            |
        |  <------ handshake of the hosts ----  |
        |  has the key, and finds the sign:     |
        |  seals under it from here on          |
        |  ------- sign: I seal, please answer >|  seals under it, holds it
        |  <------ sign: I seal --------------  |
        |  holds it                             |
```
