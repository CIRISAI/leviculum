# Destinations nobody is told about

An ordinary destination is public. Its announce carries its hash and its
public key to every node in reach, transport nodes keep both, and anyone who
asks for the way to it gets an answer. That is wrong for an address whose
existence is itself private, such as one derived for the members of a group.
They compute the hash and the key themselves, and nobody else should learn
that there is something to compute.

This page is about that kind of destination (`+ciris`, leviculum#47): what the
node that has it does, and how to dial it without telling anybody (leviculum#72).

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

## Dialling one

A destination nobody announces has no path, and `connect` sends the request for
a destination without a path on every interface. Everybody attached to the node
then reads the address, once for each try, and once more when the node gives up
and asks all of them for the way. A path does not make `connect` safe either:
while its interface is down or busy, the request goes out on all of them.

`connect_toward` sends it to one neighbour, or not at all:

```rust,ignore
// `member` is a destination of the same node that does announce itself.
let link = node
    .connect_toward(&hash, &signing_key, NextHop::Neighbour(member), None)
    .await?;
```

| Next hop | The request goes |
|---|---|
| `NextHop::Neighbour(known)` | to the neighbour that has this destination, on the interface the path to it runs over |
| `NextHop::Interface(id)` | out on this interface, to whoever is on it |

Where that is, is settled by the call and does not change. Every repeat goes the
same way, and an answer that arrives anywhere else is not taken. The node never
asks for the way to the address, neither when the dial times out nor when the
link has moved onto a direct path, and it does not use one that turns up. If the
line is lost and comes back, the tries that are left go out on it again. If the
interface is removed, the dial ends with `InterfaceRemoved`.

The last argument is a budget: one request, that long, and no repeat.

### When there is no way

Nothing is sent, on any interface, and the call says why:

- `Error::NoRouteToHop`: no path to the known destination, or its line is down.
  `request_path` for the known destination names only that one.
- `Error::HopNotDirect`: the known destination is behind another node, a relay
  or the shared instance this node is a client of. That node would have to pass
  the request on, and it has no path to the address, because paths come from
  announces. A relay of ours would then ask all *its* interfaces for one. So a
  request through a relay cannot arrive, and shows the address to strangers.

### What the neighbour does with it

If it has the destination, it answers. If it does not, it drops the request like
any other that is not for it: it passes nothing on, asks nobody, and keeps only
the hash of the packet, to know a second copy. Its log names the address from the
`debug` level on, and its host gets a `NodeEvent::PacketDropped` that does, too.
The side that dials sees its own timeout.

### Who else hears it

The node picks the interface, and the medium does the rest. On LoRa and on a UDP
broadcast everybody in reach hears the request. Bluetooth gives it to the one
peer if the path says which, but peers that share a notification channel with it
read along.

An interface is what it was configured to be. When a TCP client has lost its
connection, whoever answers at its address next is on that interface. For one of
`lnsd`'s automatic servers that is the next one on its list.

`NextHop::Neighbour(known)` goes by the length of the path to `known`, and that
is what the nodes on the way say it is: nobody signs it. A relay that passes an
announce on as if the announcer were its neighbour's neighbour is taken for it,
and reads the address. Where a relay must not, name the line itself with
`NextHop::Interface(id)`.

## What it does not hide

- **Whoever knows the hash can use it.** The destination answers a link request
  with a proof. Decide after the link is up who may stay, or
  [refuse the request](link-admission.md).
- **A request travels in the clear.** Every node that carries a link request or
  a packet to the destination reads the hash in its header. Who that is, is up to
  the side that dials, see [Dialling one](#dialling-one).
- **An identity shared with another destination.** The public key belongs to the
  identity. If another destination on the same one is announced, the key is
  public, and the hash can be computed from it and the name. Give a private
  destination an identity of its own.
- **Its ratchets.** A sender learns a ratchet from an announce. Packets to a
  destination without one are encrypted to the identity's key, so forward
  secrecy comes from a link.
- **This machine.** The node's own log and its control socket name the
  destination like any other. Both are for the operator.
