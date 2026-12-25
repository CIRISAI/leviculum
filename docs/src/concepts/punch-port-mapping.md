# Punch port mapping and connection reversal

+ciris (NAT gap 1; leviculum#101's clients, leviculum#112 item 3).

A plain punch fails when the NAT maps each destination to a fresh port
(endpoint-dependent mapping) or when it filters strictly. Field data from
2026 puts this class at about 42.5% of classified peers, with 37% punch
success (GAP_REVIEW G1). Most home routers will forward a port if they are
asked over PCP (RFC 6887), NAT-PMP (RFC 6886) or UPnP-IGD. With that port,
the NAT is open for that socket.

## The switch

`[reticulum] punch_port_mapping = yes`, or
`DirectLinkSettings::punch_port_mapping = true`. It is **off by default**,
because it opens a port on the user's router: the host asks the user.
`ReticulumNode::set_punch_port_mapping` turns it on or off on a running
node. Words other than yes and no
are a config error. On without the `port-mapping` cargo feature (on by
default) is refused at build.

## What happens in a session

1. `start_probe` binds the session socket and, with the switch on, starts
   a `SessionPortMapper` job for its port. The job runs beside the
   facilitator probe.
2. The job asks the gateway: PCP first, then NAT-PMP, then UPnP-IGD. The
   gateway is the one the host names, or the routing table's; UPnP finds its
   device by SSDP. A per-network memory puts the method that worked first and
   skips one that stayed silent for 10 minutes. A network whose router reports
   a private or carrier-grade external address is not asked for 6 hours, and
   the mapping that showed it is deleted.
3. The probe waits for the job until 2 s after the probe's start
   (`MAP_WAIT`). A grant in time becomes the session's reachable address.
   With no grant, a socket anyone can reach is reachable at its public
   address: NAT class `no_nat` with no firewall seen, or an
   endpoint-independent NAT that the filtering test saw let a stranger in.
   That needs no router, so it holds with the switch off too. `NodeCore::note_direct_link_reachable` hands it
   to the session before REQUEST or READY is sent.
4. REQUEST and READY carry `"e"` (reachable endpoint) and `"w"` (reversal
   understood). `"w"` is sent by every build, so a node with the switch off
   still lets a mapped peer listen first, and still dials it.
5. The peer's `"e"` is the first alternate of `Step::Punch`, so it is
   punched first, with a tokened punch.
6. `Reversal::decide` (both ends get the same answer):

   | own reachable | peer reachable | both sent `"w"` | initiator | responder |
   |---|---|---|---|---|
   | yes | no | yes | Listen | Dial |
   | no | yes | yes | Dial | Listen |
   | yes | yes | yes | Dial | Listen |
   | any | any | no | None | None |
   | no | no | yes | None | None |

   The listener does not wait out the READY trip (start delay 0). For
   `reversal_hold_ms = clamp(2 x RTT, 600 ms, 3 s)` it punches only sources
   it heard from, and it escalates (knocks, spray, birthday) no sooner.
   After the hold it punches every target as before.
7. The mapping is renewed at half its 20-minute lease. A punch that settles
   on the session socket hands the mapping to the direct interface. It is
   deleted when the interface closes, when the session fails, when the path
   runs on a birthday socket, and at a clean stop (bounded to 5 s). A
   network change, another gateway named by the host, or a renewal failing
   past the lease counts as `lost`. UPnP entries carry
   `leviculum:<tag>:dl:udp/<port>`, where `<tag>` is a hash of the identity,
   never the identity itself. The first time this node finds a gateway, it
   deletes every entry with its tag: those are a crash's leftovers.

## Conformance to Strategy.tla

The model already has the rows, so no model change is needed:

- R5 ("a router maps → map then plain"): here the mapping is a candidate
  inside the same attempt, beside the plain targets, not a separate step
  before plain. The plain punch still runs, so if the mapping is refused or
  silent, the attempt is the R4 punch it was before. The model's "then
  plain" move holds.
- R3b (`rev`, "one side reachable"): the listener's hold is the model's
  `Stop` for `rev`, `max(600 ms, 2 x relay RTT)` (STRATEGY.md section 5).
  Silence past it moves to R4 (plain), as the row says.
- The planner (`plan()`, CONFORMANCE.md step 2) has not shipped on this
  line. Reversal is applied in the existing session flow, as conformance
  steps 9 and 10 describe. When the planner lands, `Reversal::decide` is
  its `Plan::Reversal` / `Plan::Map` answer for these inputs.

## Privacy (CC 5.4.6)

- The external address goes only to the peer the punch is for, inside the
  encrypted link, as the reflexive address already does.
- It is held in memory for the session and never persisted.
- No log line at info or above carries an address or a port.
  `PunchPortMapStats` and the punch event carry counts and classes only.
- The router is already on the path, so it is not a new observer. The UPnP
  table, which anyone on the LAN can read, shows only the hashed tag.

## Counters

`ReticulumNode::punch_port_mapping_stats()` returns `PunchPortMapStats`:
`enabled`, `attempts`, `mapped_{pcp,nat_pmp,upnp}`, `no_gateway`,
`refused`, `cgnat`, `late`, `renewed`, `lost`, `removed`, `remove_failed`,
`reclaimed_stale`, `held` (a gauge), `advertised`, `peer_reachable`,
`reversal_dial`, `reversal_listen`, `path_on_reachable`,
`reversal_heard_in_hold`. Per attempt, `PunchCounts` carries
`path_on_reachable` and `reversal_heard_in_hold`. The punch event adds
`reversal_listen` and `heard_in_hold`.

## Limits

- IPv4 only: the session socket's IPv6 candidates need no mapping
  (STRATEGY.md T3); #101's PCP IPv6 pinholes serve the listeners.
- The session mappings run on #101's clients, discovery and timing rules
  (`port_mapping::clients`, `engine::renew_after`), with their own
  per-session schedule (`port_mapping::session`) beside #101's listener
  engine; UPnP entries are tagged `dl:` so neither reclaim touches the
  other's. The session discovery uses the default method order.
- Android 10+ does not let an app read the routing table: the host names the
  gateway, see [Port mapping](port-mapping.md#the-gateway-on-a-phone).
- Upstream PCP behind a double NAT is not attempted (detected only).
- `Mapped` does not prove the port is reachable. The hold bounds the cost
  of a mapping the router never honours.
- Some IDS and router firmware log or rate-limit PCP, NAT-PMP or SSDP.
  Each session costs at most one request per method on a new network, and
  one request after that.
