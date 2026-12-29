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

// Both hosts, each as soon as it has the secret.
let number = node.set_host_key(&link_id, &HostKey::new(secret)).await?;

// Later, from the event stream:
NodeEvent::LinkKeyed { link_id, key, state } if state.seals() => { /* from now on */ }
```

leviculum makes no such secret and agrees on none. It does not know who the peer
is either: the hosts' handshake says that.

## What a host does

1. **Derive 32 bytes for this** from what the handshake gave, with a label of
   their own and bound to the link, for example HKDF-SHA256 with the link id as
   the salt. Not the key that something else is sealed with. The id has to be the
   one that both ends see: `wire_link_id()`.
2. **Give them to the node** as soon as they are there. One end has them half a
   round trip before the other. That does not matter, and neither does the order.
3. **Wait for `state.seals()`** with whatever must never be under X25519 alone. If
   nothing gets lost it comes half a round trip after the second host gave its key,
   or before.
4. **Give another** the same way whenever there is one, for example once the
   handshake has shown who the peer is. `key` in the event says which one is
   meant: the first a host gives a link is 1, the next one 2.

| `HostKeyState` | |
|---|---|
| `None` | The host has given the link no key. |
| `Waiting` | The peer has not shown yet that it has the key too. All goes on under the one before, at first the link's own. |
| `Unanswered` | The same after about eight seconds. The peer's host has given no such key, its version knows of none, or somebody holds back what the nodes say about it. It may still come. |
| `Sealing` | The peer has it: all that this end sends is under it. |
| `Holds` | And all that the peer sends. A second later what comes under an older one is refused. |

`host_key_state(&link_id)` says the same of the newest key at any time.

**A node that will not do without** is built with `links_need_host_key()`. It
opens and takes no stream on a link that has no key (`NoKey`), and lets no address
for a [direct path](direct-links.md) onto one: proposing one fails with
`NoHostKey`, and a peer that proposes one hears "not yet". The host's own messages
go out all the same, because its handshake has to.

## What is covered

| On the link | |
|---|---|
| Channel messages, datagrams, plain packets, requests and their answers | sealed, with their numbers and lengths |
| Resources: advertisement, parts, requests for parts, cancelling | sealed |
| [Bulk streams](bulk-streams.md) | sealed, with names, offsets, priorities and codes |
| Direct paths: every address, and the secret that picks the path | sealed |
| Who identifies themselves, and the end of the link | sealed, if it comes after the key |
| The proof that a packet has arrived | an HMAC under the key, not an Ed25519 signature. So nobody forges one who breaks Ed25519 |

| Not covered | |
|---|---|
| Announces, path requests, the link's own request and proof, the hosts' handshake | They come before the key. Who dialled whom can be read from them, if the handshake says it before its keys are there |
| A packet's header and length, and when it goes | Every relay has to see them: which link, how many hops, what kind of packet |
| Keepalives | One byte, the same for everybody |
| The proof that a whole resource has arrived | It is a hash over the resource. Only who has read it can make it |
| A resource that was on its way when the key came | It is finished as it was begun. The next one is under the key |
| The first packets that open a way through a NAT | They carry a token that anybody on that way sees. The way is chosen with the secret from the link |

Sealing costs what it did: the same AES-256 and HMAC-SHA256 with another key, and
no byte more in any packet. A proof is shorter, 48 bytes and not 96, and takes no
signature. Going over takes three to six packets of 83 bytes.

## How safe it is

- **Who knows only one of the two keys opens nothing and forges nothing.** If the
  hosts' handshake should turn out to be weak, X25519 still holds against everybody
  without a quantum computer, and the other way round.
- **AES-256 and SHA-256 hold against a quantum computer** as far as anybody knows.
  It halves the bits that a search has to go through, and 128 are left.
- **It protects what is recorded today.** Somebody who breaks X25519 *while* a link
  begins can hold back what the nodes say about the key. The link then stays under
  its own, and the host hears `Unanswered`. So a host that has to be safe from that
  waits for `seals()`, and closes the link if it does not come.
- **After `Holds` the link's own key is worth nothing**: what comes under it is
  refused. For a second after the change it is still taken, because packets overtake
  each other; with `links_need_host_key()` not even that long.
- **A relay learns nothing new** but that one more kind of packet passes a few times
  when a link gets a key.

## Peers that know nothing of it

Reticulum in Python, upstream's leviculum and the fork before this version ignore
the packet about the key. The link goes on as before, streams too, and the host
hears `Unanswered`.

The fork's `0.36.0+ciris.5` has `set_bulk_key()`, for a link's
[streams alone](bulk-streams.md#a-key-of-the-hosts). It says nothing on the wire
about that. A host whose peers may still have that version gives the key to both:
`set_bulk_key()` first, then `set_host_key()`.

## On the wire

For whoever builds the same, or reads a capture. The code is
`leviculum-core/src/link/host_key.rs`, and one of its tests has values that were
made with other code.

**The keys.** HKDF-SHA256 over the host's 32 bytes and the link's own 64, with the
link id as the salt and `leviculum link packets, link key and host key` as the info,
gives 96 bytes: 64 in place of the link's key (32 for HMAC, then 32 for AES), and 32
for proofs. Streams have a key of their own from the same input, 64 bytes with
`leviculum bulk packets, link key and host key`.

**The sign.** A data packet on the link with context `0xF2`. Its token is under the
key it speaks of and says one byte: bit 0, "I seal under this key"; bit 1, "I have not
seen you do so, please answer".

**The rules.**

- An end that is given a key sends a sign with bit 1.
- It seals under the newest key that the peer has shown to have: by a sign, or by
  any other packet under it.
- It answers a sign that asks, with bit 1 clear unless it wants to know itself.
- Without an answer it repeats its own after half a second or four round trips,
  whichever is longer, then twice as long after each, eight times in all.
- A sign that it cannot open it keeps, one per link, and tries it when its host
  gives the next key.
- Once the peer seals under a key, older ones are taken for one second more, or one
  round trip on a slower link.

**The proof.** The first 16 bytes of the packet's hash, then HMAC-SHA256 under the
proof key over one byte, 1 if the end that asked for the link proves it and else 0,
and the whole hash of 32 bytes. An end sends one as soon as it seals under a key of
the hosts', and signed ones before.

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
