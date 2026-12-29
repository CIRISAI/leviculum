# Refusing a link request

A node answers every link request for a destination that accepts links. The
answer costs it two key pairs, a key exchange and a signature, and only then can
the peer say who it is. A host that does not want the link for a reason it knows
without a name, such as the address it comes from or how many came before it, has
paid by then.

So the host can be asked first (`+ciris`, leviculum#79):

```rust,ignore
node.set_link_admission(Some(Box::new(move |request: &LinkRequest| {
    match request.remote_addr {
        Some(from) if !limits.has_room_for(from.ip()) => LinkDecision::Refuse { reason: "rate" },
        _ => LinkDecision::Accept,
    }
})));
```

For a refused request no key is made, nothing is signed, nothing is sent and
nothing is kept. Without a rule the node answers all of them, as before.

Set the rule after `build` and before `start`, and no request goes unasked. A
limit by identity still needs the link: the peer names itself on it.

## What the rule is told

| Field | What it says |
|---|---|
| `destination_hash` | the destination the request is for |
| `link_id` | the link it would open, under the id that every event of the link carries |
| `interface` | the interface it came in on |
| `hops` | 1 from the node at the other end of that interface, more if a relay passed it on, 0 from a program on the shared instance |
| `direct` | whether it came over a direct path, the line to one peer that a direct-link upgrade made |
| `remote_addr` | the address at the other end of the interface |
| `dialled` | whether this node opened the connection it came over: TCP and WebSocket clients, also through a proxy, and I2P |

`remote_addr` is known for TCP and WebSocket connections, whoever opened them,
and for direct paths. It is `None` for everything else: `UDPInterface` and
`AutoInterface`, I2P, radio, a program on the shared instance, and a TCP client
that goes through a SOCKS proxy. It is the address of a connection, so it is the
relay's if a relay passed the request on, and the proxy's behind a reverse proxy.

A relay that this node dialled itself, from its own configuration, is no stranger, and
all that its other peers send has its address. `dialled` tells it from the others, so
that a rule can count it apart.

A host's own test of its rule makes such requests. It names the fields that the rule
goes by and takes the rest from `LinkRequest::default()`, so that a new field does not
break it.

Two things to mind when limiting by it:

- `hops` is what the sender says, plus one. A neighbour can claim that its request
  has come a long way. Do not let one pass for that.
- One IPv6 subscriber has a whole /64 to pick addresses from. Count the prefix.

## When it is asked

About each request that would open a new link here. The destination accepts links,
and the table has room (`max_links`) or holds a link that nobody has come back to: a
request that fails on either is dropped as before, without a question.

- A repeat of a request that was refused is a new question. So is a copy of it on
  another interface, which has the same `link_id`.
- A repeat of one that was let in is not. It gets the same answer again.
- A request that a transport node passes on for others is not. That is what
  `set_forward_admission` is for.

A request that is let in is not a link yet. If the peer never finishes, a host with
a rule gets a `LinkClosed` for it after a minute or so. A host without one hears
nothing of it: anybody can send as many requests as they like, and each of them
was an event. If the request is malformed, it is dropped without one. To count
links, count `LinkEstablished` and `LinkClosed`.

4,096 of them wait at the most. For one more the interface that asked for the most
gives up its oldest, and the log says `LINK_DIED … detail=half_open_limit`. So it
does when the node has all the links that `max_links` allows. Those who never come
back do not fill the table, and the next one finds a place, as does a link of the
node's own. A node with a `max_links` of 64 or less, like a board, refuses the next
one instead, and tells its host of each that ran out.

## What the peer sees

Nothing, and then its own time-out, as for a request that was lost. A leviculum
node repeats its request at least twice before it gives up, with new keys and so
with a new `link_id`, unless it dials with a time budget. A Python node does not
repeat it.

A peer that is not a transport node then asks for a new path, and it gets an
answer: a refusal does not hide the destination. For that see
[Destinations nobody is told about](private-destinations.md).

## What the host sees

`link_refusals()` counts what the rule has refused. It is part of
`LinkLifecycle::rejected`, and so of the metric
`leviculum.link.handshake_failed{reason="rejected"}`. The log has a line for each
at the `debug` level, in the same words as for a full table, whose reason is
`budget`:

```text
LINK_REFUSED reason=rate iface=tcp_server/… link=5e0c1f2a dest=8f3b90d4
```

There is no event for it: the host has just decided it.

## What the rule may do

It runs on the event loop, in the middle of a packet, with the core lock held.
Until it returns the node handles no other packet, from any interface. That makes
it subject to the rules in [The core lock budget](core-lock-budget.md):

- **Decide from the request and from state of its own**, in microseconds. A call
  that takes longer than `PROCESSOR_TICK_BUDGET` (5 ms) is logged as
  `HOST_RULE_OVER_BUDGET rule=link_admission`.
- **Never call the node**, or a handle of it. Such a call takes the core lock a
  second time. The node notices and panics, see
  [Self-deadlock tripwire](self-deadlock-tripwire.md).
- **Never wait**, not for a channel, and not for a lock that another thread holds
  while it calls the node. In the second case each waits for the other, for good,
  and nothing can notice. Keep the state of the rule under a lock of its own that
  is held for a lookup and no longer.

A panic in the rule refuses the request it was asked about. It is logged as
`HOST_RULE_PANICKED rule=link_admission` and counted as a refusal, and the rule is
asked about the next request. A rule that always panics therefore lets nobody in: it is there to
keep somebody out, and a node that went on without it would not do that.

This is the driver's doing. A host that runs `leviculum-core` without it gets the
panic in its own call to `handle_packet`, and `remote_addr` is always `None`,
because the core has no sockets.
