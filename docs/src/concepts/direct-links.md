# Direct links

Two nodes that share a Reticulum link, over a transport node or any relay, can
move it onto a direct UDP path between them. Its traffic then no longer crosses
the relay, and if the direct path dies the link falls back to the relayed one.
This is a fork addition (`+ciris`).

The host asks for it with `ReticulumNode::propose_direct_link` and learns how it
went from `NodeEvent::DirectLinkEstablished` or `DirectLinkFailed`.
`DirectLinkLost` says later that the link is back on its relay.

What the program does is on this page and in `docs/direct_link/CONFORMANCE.md`
("What the code does today"). The other files of that directory are the design, the
model and the evidence, and describe more than is built.

## What turns it on

Nothing of this happens by itself, because it shows a node's public address to the
peer.

- **A facilitator** says how a node looks from outside: `probe_addr`, or up to four
  that the host names (`set_direct_link_facilitators`). Any node with a `probe_port`
  is one. Without one a node cannot propose, and declines what others propose.
- **Consent.** A node refuses every proposal unless `direct_connect_policy` says
  otherwise. Under `ask_host` a request waits 5 s for `accept_direct_link`. With
  `DirectLinkSettings::confirm_address` the host is asked once more before the
  address goes out, and has 2 s.
- **Trust.** If one side's NAT is a hard one, hundreds of ports have to be tried, and
  that happens only toward a peer that is trusted
  (`set_direct_link_escalation`; see "Who may escalate" below).

The addresses go over the link, sealed. A node that is built with
`links_need_host_key()` gives none away before the link is under
[a key of the hosts'](quantum-safe-links.md): proposing fails with
`DirectLinkError::NoHostKey`, and who proposes to it hears "not yet" and asks again.

The keys are in [Configuration](../guide/configuration.md).

## In detail

- **Wire-compatible with rns-rs through rns-net v0.13.0** direct links (leviculum#70): UDP hole punching coordinated over the existing link, with a facilitator probe for each side's public mapping. The fork's additions are extra keys an rns-rs decoder skips. Two messages go only to a peer that said it takes them: the 72-byte nomination and the path-MTU message (`0xFE05`). (rns-rs changed its wire in v0.14; that later wire is not implemented.)
- **Two-sided commit** (leviculum#89): each side tells the other how its punch went, and the link moves only when both succeeded.
- **Pair agreement by nomination** (two-sided commit peers, `"n"`): each punch names the target it was sent to, so the initiator counts only an ack for a punch it sent to that very address; it then nominates the pair it settled on with a flagged punch on it, and the responder settles on exactly that pair (RFC 8445's controlling agent). The nomination proves a per-session secret that only the encrypted link carried (`"k"`), so a passive observer of the punch path, who has the clear token, cannot nominate. Two ends can no longer commit to different pairs and drop each other's frames. Peers without the commit settle each on its own, as before.
- **NAT classification from any two peers** (#100), and **router port mapping** (UPnP-IGD / NAT-PMP / PCP) for the listening ports, on by default (#101), from v0.35.0+ciris.2; see [Port mapping](port-mapping.md). Mapping the punch's own socket is off by default; see [Punch port mapping](punch-port-mapping.md).
- **Own facilitators only.** Each side probes facilitators it was given itself: `probe_addr`, then `probe_addr2`, or up to four that the host sets instead. The next is asked after 1 s of silence, and the first answer counts. `propose_direct_link_via` names one for a single proposal. A node never probes one that only the peer named. If all stay silent, the node gives its global IPv6 address instead, and then only IPv6 and a port that one end's router opened are tried.
- **Order of addresses.** The peer's address on the same network goes first, then IPv6, then the public one. Each of the first two is punched alone for twice the relay's round trip, at least 0.6 s and at most 1 s. A pair proven on the public address waits 250 ms for one over IPv6. A node tells at most four addresses of its own.
- **Connection reversal.** Where one side can be reached (its router opened a port, it has no NAT, or a stranger's answer got in), the other dials it, and this one first listens for 0.6 to 3 s. If both can, the side that proposed dials. See [Punch port mapping and connection reversal](punch-port-mapping.md).
- **NAT classification** compares what the facilitator and up to four observers see of the session socket. Observers are the node's other facilitators and those of `probe_observers`. One at another IP tells every kind of mapping. One at the facilitator's own IP (its next UDP port, `probe_second_port`) tells only a mapping that depends on the port. Where none at another IP answered, the NAT-type probe counts: it asks the servers of `nat_probe_addrs` and the peers this node has a direct path with. Without that too, a node goes by its own evidence: its allocation probes look random, and none of its punches has been acked for 1.5 s. Answers of different address families are never compared. A second test asks the facilitator to answer from another port, and from another IP if it has one (`probe_alt_ip`). It decides only whether the peer may dial this side.
- **Port prediction** for endpoint-dependent NATs that allocate ports in sequence (two-observer evidence only): the side behind it measures its allocation step and advertises the next 16 ports it expects to use (never below 1024). The step is measured twice. Both must go the same way, by at most 64, and the larger may be at most twice the smaller unless it is 8 or less. Such a side opens birthday sockets too.
- **Birthday spray** for endpoint-dependent NATs that allocate ports at random, at HyperDHT's caps. The random side opens up to 256 sockets toward the peer's stable address, in tranches: 64 once none of its own punches has been acked for 1 s (two-observer evidence) or 1.5 s (own evidence), heard or not, then 64 more every 500 ms while still nothing is acked. It stops at the first hit and closes every socket but the winner at once; a bind or send that fails (a carrier NAT's per-subscriber port quota, a host out of sockets) stops the ramp where it is. Each socket sends one punch every 500 ms. The whole process holds at most 512 birthday sockets (two sessions' full sets); a third concurrent session gets what is left and punches on its session socket whatever it gets. On the default trust rule (no host decision) at most two punches escalate at once; a third punches plain (logged as `escalation_capped`). After 1.5 s of silence the peer sends a **knock** (16 random bytes, told apart by length alone: no session id, no token, no magic) to at most 1,750 random ports on the random side's IP, 32 every 100 ms (320 a second, so the spray lasts about 5.5 s and ends by about 7 s), and stops at the first answer. The knock only opens the peer's own NAT filter, so the random side's next punch from one of its sockets gets in; tokened punches go only to addresses the peer advertised over the link or that proved the token. Collision odds follow the birthday paradox, about 99.9% over a full 16-bit port range with all 256 sockets open ([Tailscale, "How NAT traversal works"](https://tailscale.com/blog/how-nat-traversal-works), "The benefits of birthdays"). The peer's "b" is only a hint: each side escalates on its own evidence, and says "b" only if its own gate lets it open sockets.
- **Punch windows.** A plain punch runs 10 s, as rns-rs's; unchanged. A punch is **escalated** when either side advertised "b" or "q" and both negotiated nomination; then both ends, deriving it from the same exchanged keys, punch for 13 s, so the side that only answers an escalation never gives up while the other still sprays. Under nomination the responder waits 2 s past its window for the nomination, and a settled initiator nominates as long. An escalated attempt, end to end (a host showing "connecting directly…" waits at most this long before `DirectLinkFailed`) is below. Its times from +1.0 s to +7.0 s count from the first punch on the peer's public address. That is the start, unless an address on the same network or IPv6 goes first, and then up to 2 s later; the ends of the window do not move. On own evidence each step of the random side comes 0.5 s later: 64 sockets at +1.5 s, all 256 at +3.0 s.

| when (from the responder's READY; the initiator starts on its arrival) | what happens |
|---|---|
| before: the proposal | each side probes its own facilitators: one round trip when one answers, at most 6 s (3 attempts of 2 s). The observers are asked only if the answer came within 3 s. The allocation probes also run after a later answer, if at least 0.3 s is left. Nothing of this runs past 6 s |
| 0 to 1.5 s | the responder starts punching RTT/2 after its READY (at most 1.5 s), so both ends start together |
| +1.0 s (two-observer evidence) or +1.5 s (own evidence) | the random side, if none of its punches is acked yet: the first 64 birthday sockets |
| +1.5 s | if nothing is heard: knocks to predicted ports, and the spray (320 knocks a second); the random side's second tranche (128 sockets) |
| +2.0 s, +2.5 s | third and fourth tranches (192, then all 256), while nothing is acked |
| about +7.0 s | the spray's 1,750 knocks are spent |
| +13 s | the escalated window ends (a plain punch: +10 s, as rns-rs) |
| +15 s | the nomination grace ends: the responder stops waiting for a nomination, the settled initiator stops nominating (plain with nomination: +12 s) |
| +18 s after the session began punching | the core's punch and commit waits: no verdict means `DirectLinkFailed` (plain: 12 s, 14 s with nomination; an older peer without `"n"` sees exactly the 10 s window and 12 s waits it always did) |
| after both COMPLETEs | the link moves, one relay trip later |

- **Who may escalate.** Escalation (knocks, the spray, birthday sockets) is decided by trust in the peer, not by how a node answers: the host decides per link (`set_direct_link_escalation`, kept across the link's establishment retries); by default a node escalates toward a peer it chose (it initiated the link) and toward a peer whose request the host accepted under `ask_host`; under `accept_all` it never does, not even toward a peer it chose, and under `identified_only` it does not toward a peer that opened the link, because an identity costs nothing to make. That this node proposed the upgrade does not count. The socket caps are the same on both evidence kinds; the own-evidence fallback ends only once a second observer answers (one configured but silent leaves a node on its own evidence, as with none).
- **Escalation budget.** Each link, and each peer identity, may escalate 3 times per 5 minutes, whatever it targets (a retry after a birthday miss escalates again within these), decided before anything is bound; each pair may send one target at most its three escalations' worth, and each target (an IPv4 address, an IPv6 /64) receives at most twice that from all pairs together, over a sliding window; the whole process sends at most 1,664 escalated datagrams a second (two escalations at their peak of 320 knocks and 512 birthday punches a second), each active pair keeping a fair share never below what it actually has open. All are hard caps, spent per datagram, and the traffic flows only between the two peers. A facilitator answers each source (IP and port) at most 10 times a second, each IP at most 200 (a carrier-NAT address is many subscribers), and 5,000 in all, on both ports; a full source table forgets its least recently used entries rather than refusing newcomers.
- **Diagnostics without addresses:** one INFO line per punch, per facilitator probe and per REJECT received, on target `direct_link_diag`, in counts, classes and milliseconds only (the window, the tranche reached, knocks sent and knocks before the first answer, the winning socket's index, time to first heard and first acked, heard-not-acked and acked-not-heard counts, the settled pair's class, the nomination, the probe's attempts and round trip, the REJECT's reason and arrival). `punch-probe` (in `leviculum-cli`) runs the same attempt live between two machines over a relay.
- **Keepalives** toward a peer without the two-sided commit (rns-rs) every 15 s, its path given up after 120 s of silence (four of the peer's own 30 s keepalives, so one lost does not drop it); with a commit peer, acked probes every 5 s and 15 s, as before. The host can set these two (`ReticulumNodeBuilder::direct_link_keepalive`). While a link is direct, its relay gets a keepalive every 2 minutes, so that it does not forget the link.
- **Retries.** A proposal that failed on the punch, a timeout, the probe or a busy peer is made again after 1, 2, 5, 10, 15 and 15 minutes, each up to a quarter longer. So is one whose path was lost. A refusal or `retire_direct_link` ends it. A peer without a facilitator is asked about every 10 minutes. `set_direct_link_retry(false)` turns it off.
- **The path's MTU.** The path is asked for larger packets after 5 s, 30 s, 2, 10 and 30 minutes, and both ends then raise the link's MTU (leviculum#133).
- **The link MTU after an aborted commit:** a side lowers its link MTU exactly when it holds both COMPLETEs, its own and the peer's: on its move, or when the peer's COMPLETE arrives after its own commit wait ran out (the peer moved on this side's COMPLETE and comes back on its REJECT). The two ends therefore agree once the relay has delivered what it carries.
