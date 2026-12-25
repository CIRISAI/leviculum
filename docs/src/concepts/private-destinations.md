# Destinations nobody is told about

An ordinary destination is public. Its announce carries its hash and its
public key to every node in reach, transport nodes keep both, and anyone who
asks for the way to it gets an answer. That is wrong for an address whose
existence is itself private, such as one derived for the members of a group.
They compute the hash and the key themselves, and nobody else should learn
that there is something to compute.

This page is about that kind of destination (`+ciris`, leviculum#47).

## Marking it

```rust,ignore
let dest = Destination::new(Some(identity), Direction::In, DestinationType::Single, "app", &["group"])?
    .never_announced();
node.register_destination(dest);
```

From the registration on, the node sends no frame that names the destination's
hash, and no announce that carries its key. It does this by itself, no hook has
to be installed. It applies to the network, to the programs attached to the
node's shared instance, and to the shared instance the node is itself a client
of.

| What happens | What the node does |
|---|---|
| The host announces it, on all interfaces, on one, or to one peer | `AnnounceError::NeverAnnounced`. Nothing is sent or cached. |
| The management schedule, an interface or a peer that comes up, a connection that is back, the repeat on the node's other lines | The destination is left out. |
| Somebody asks for the way to it | Silence, see below. The host gets `NodeEvent::PathRequestReceived`, because somebody out there knows the hash. |
| An announce for it is heard, a replayed one or one of another node with the same key | It is not taken, so it is not passed on, cached or handed to a local program. |
| It was an ordinary destination before, and an announce, an answer or a search for it still waits in a queue | Dropped at the registration, with the cached announce and the path. |
| The host dials it or asks for the way to it from the node that has it | The frame is dropped on its way out. The link fails by its timeout. |
| The node is asked to relay a packet to it after it was taken off | No path request goes out in search of it. |

Everything the node sends passes one gate, and a frame whose header or path
request names a marked hash is dropped there, whatever built it. The event
`NEVER_ANNOUNCE_WITHHELD` says so in the log.

Links and packets to the destination work as for any other. The mark is for a
`SINGLE` destination of this node. A `GROUP` or `PLAIN` destination and an
`OUT` one have no announce, and the traffic to them names them, so the mark
does nothing there.

### It stays

No call takes the mark back. Taking the destination off does not, and neither
does registering it again without the mark: the new one is marked again and
the node logs a warning. The node remembers the hash until it is dropped, which
costs about 16 bytes for each.

The mark is not stored. Register the destination with it at every start, before
the node starts, so that there is no moment without it. A frame that was handed
to an interface before the registration cannot be called back.

### Why a path request gets silence

Any answer confirms that the destination exists, and an announce, the only
answer there is, publishes its key as well. The request is not passed on
either, not even after the destination was taken off, because the frame that
passes it on names the hash.

An error would tell the asker as much as an answer. So the asker sees what it
sees for an address that nobody has: nothing, until its own timeout.

A neighbour on two of the node's interfaces can tell the difference if it knows
the hash already: for an unknown hash a gateway, access point or roaming
interface has the request passed on, for this one it has not. A link request
tells that neighbour more.

### Who can reach it

A node that has the hash and the key from elsewhere, and is a direct neighbour of
the node that hosts the destination. A transport node further out has no path to
it, because paths come from announces. For the same reason a program cannot be
reached at such a destination through a shared instance: the instance does not
know which of its programs has it.

### Not the same as `AnnounceControl`

`AnnounceControl` is policy. The host can change its mind, and the node asks it
before a *scheduled* announce only: not when the host announces by itself, and
not when it answers a path request. For a destination that must never be
announced, use the mark.

## What it does not hide

- **Whoever knows the hash can use it.** The destination answers a link request
  with a proof. Decide after the link is up who may stay, or refuse the request.
- **A request travels in the clear.** Every node that carries a link request or
  a packet to the destination reads the hash in its header. That is up to the
  side that dials.
- **An identity shared with another destination.** The public key belongs to the
  identity. If another destination on the same one is announced, the key is
  public, and the hash can be computed from it and the name. Give a private
  destination an identity of its own.
- **Its ratchets.** A sender learns a ratchet from an announce. Packets to a
  destination without one are encrypted to the identity's key, so forward
  secrecy comes from a link.
- **This machine.** The node's own log and its control socket name the
  destination like any other. Both are for the operator.
