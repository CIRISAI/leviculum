# Gaps 3 and 4: a CGN-robust birthday, and mobility (design, 2026-12-08)

Status: WORK IN PROGRESS, stopped 2026-12-08 at the spin-down. Sections 2, 3.3 and 9 are placeholders; the mobility and Strategy runs completed, the full DirectLinkPunch regression was stopped part-way. Nothing here is code yet. The models changed
first, as CONFORMANCE.md requires (GAP_REVIEW.md "Ranked gaps", G3 and G4
both say "TLA+ first: yes").

Code references are at `v0.34.0+ciris.5` (`1af9a23`, the tag CIRISEdge
pins), with STRATEGY.md §12.1's abbreviations:

- `std` = `leviculum-std/src/direct_link.rs`;
- `udp` = `leviculum-std/src/interfaces/direct_udp.rs`;
- `wire` = `leviculum-core/src/direct_link/wire.rs`;
- `core` = `leviculum-core/src/direct_link/session.rs`;
- `node` = `leviculum-core/src/node/direct_link.rs`;
- `edge` = CIRISEdge `src/transport/direct_path.rs` at `origin/main`
  (`ad1a68aa`).

leviculum#112 tracks both: item 1 (authenticated frames and liveness) is
the prerequisite for gap 4, and item 6 (the port-block-aware spray) is
part of gap 3.

## 1. What the models now say

### 1.1 Gap 3, in DirectLinkPunch.tla

New constants (all off by default, so every earlier scenario is the same
run as before):

| constant | meaning | source |
|---|---|---|
| `Pooling = "spread"` | each mapping of a random-EDM side may sit on any of the subscriber's pool IPs; the facilitator's sample shows only the IP its own mapping got | Richter 2016: 21% of CGNs pool arbitrarily; RFC 6888 REQ-2 makes paired the default, so this is the non-compliant 21% |
| `BlockSize` | a random-EDM side allocates only inside a block of this many ports | RFC 7422; RFC 7768 §2; Juniper NGS / Fortinet PBA default 128 |
| `Quota`, `QuotaKnown`, `Headroom` | the CGN maps at most `Quota` ports for the subscriber; the node knows it or not; the punch must leave `Headroom` | RFC 6888 REQ-4; RFC 7753; Cisco CGv6 100 ports default [NV] |
| `LearnSpray` | the gap-3 rule: learn own IPs and block, carry them in REQUEST/READY, spray only there | this design |
| `BlockPrior` | the block size the learner assumes when it aligns the ports it saw | the vendor default (128) in the code |

New state: `poolOf` (the IP each socket's mappings use), `ips`/`blk` (what
a side learned of itself), `peerIps`/`peerBlk` (what it was told). The
facilitator now also sees a sample mapping (`SampleSock`), as
`allocation_steps` makes today (std :1925-1963): it is closed after the
probe, but its CGN mapping stays until the idle timeout, so it counts
against the quota.

Rules:

- `ProbeAnswer`: with `LearnSpray`, the side records the IPs and ports its
  own probes were mapped to, and the aligned `BlockPrior` blocks they fall
  in (`BlockInfer`); REQUEST and READY carry `ips` and `blk`.
- `SprayRange`: with `LearnSpray`, learned IPs x learned block; without,
  every port of the advertised IP (std :1715, `targets[0].ip()`).
- `Tick`: a tranche opens `Min(BdayK, Quota - Headroom - used)` sockets
  when the quota is known; the NAT itself refuses past the quota.

New properties:

- `QuotaHeadroom`: the punch never takes the subscriber's last `Headroom`
  ports.
- `SprayInsidePool`: every sprayed address is on one of the peer NAT's own
  IPs.
- `SprayInsideBlock`: with the rule, every sprayed port is inside the
  block the peer reported.
- `StrangerUntouched` (per scenario): a stranger outside the block gets
  nothing.
- `LearnedIsOwn`: a side learns only its own IPs.

The existing safety properties (`NoTokenToStranger`,
`ForgedReflexiveNeverWrongDirect`, `NoLearnedAddressPersisted`,
`AbortLeavesLinkUnchanged`, and the rest of `INVS`) are checked in every
new scenario.

### 1.2 Gap 3, in Strategy.tla

- `Pooling` and `LearnOwn` are new constants. `BlockV(kn)` (the port-block
  evidence) now needs `LearnOwn`; `PoolV(kn)` reports the pooling class
  only when it was learned or classified, else `"unk"`.
- `Likely` for a birthday: a learned block makes it `certain`; arbitrary
  pooling without learning makes the first tranche `low`. The comment's
  both-hard figure is corrected from 0.003% to 0.0104% (STRATEGY §12.5).
- StrategyVectors gains `pooling`, so conformance vectors carry it.

### 1.3 Gap 4, in DirectPathMobility.tla (new)

DirectLinkPunch ends at the commit and has no traffic after it, so the
established path gets its own module rather than another phase in the
large one. It models two sides on a committed direct path, their NATs
(`MapA/B` in {EIM, EDM}, `FiltA/B` in {EIF, ADF, APDF}), keepalives,
an optional on-path attacker that replays, rewrites the source of, and
(raw wire only) forges datagrams, and one move of side A:

- `Move = "rebind"`: A's NAT drops its mapping and the next one gets a new
  port on the same IP; A is not told (RFC 9000 §9.3 "NAT rebinding").
- `Move = "netchange"`: A's public IP changes, and A's host tells it.

The wire is the parameter the punch models already use:
`Wire == IF HelloA /\ HelloB THEN "mac" ELSE "raw"`.

The rules (constants `Roam`, `RePunch`):

- **Liveness** comes only from a keepalive from the path's address that is
  authentic: any keepalive on the raw wire, only a fresh one (counter and
  MAC) on the mac wire.
- **Roaming** (`Roam`, mac wire only): an authentic keepalive from a new
  source starts a validation. The receiver sends one challenge (`CH`) to
  the new source from the path's socket and keeps the old path. It moves
  the path only on a response (`CR`) that comes from that source and echoes
  that challenge. A validation with nothing on its way ends with the path
  unchanged. A source whose validation failed is not challenged again (see
  §1.4).
- **Re-punch** (`RePunch`): when a side's path goes down (nothing useful
  heard, nothing on its way), both sides leave at once for a new attempt
  instead of each waiting on its backoff.
- The plants: `RoamRawPlant` (roam on the raw wire) and
  `NoValidationPlant` (move on the first new source, no challenge).

Properties:

- `RoamOnlyProven` (new, action): a path changes only to an address where
  the peer's own socket is mapped now.
- `NoPathToStranger`, `ForgedReflexiveNeverWrongDirect`: a live path always
  joins A and B.
- `NoTokenToStranger`, `StrangerKnowledge`: a stranger never gets the token
  (on mac: only frames it can neither verify nor replay).
- `NoLearnedAddressPersisted`.
- `AbortLeavesLinkUnchanged` (action): an aborted validation leaves the
  path where it was.
- `NoReplay`: liveness never rests on a replayed frame.
- `ChallengeBounded`: at most one challenge in flight per side.
- `NoLoneRepunch`: never one side re-punching while the other stays on a
  dead path.
- `Settles` (liveness): every behaviour ends direct (moved or roamed),
  re-punching, or relayed.

### 1.4 What the models found

- **EDM on both sides makes path validation repeat forever.** The mover's
  new keepalive starts a validation; the challenge reaches the mover's NAT
  from the validator's EDM mapping for the new destination, and the
  mover's EDM NAT answers from a third mapping. The response never comes
  from the candidate, the validation aborts, the next keepalive starts it
  again, and the path never goes down because validating counts as
  pending (TLC `Settles` counterexample, a 4-state loop). Fix, in the
  model and the design: a source whose validation failed is never
  challenged again on that path (`failed`), so the 15 s silence takes the
  path down and re-punch starts. RFC 9000 §8.2.2 has the same rule (the
  response must arrive on the challenged path) and limits validations
  (§9.3).
- **Keepalives must not be modelled faster than the network.** The first
  run kept a side "alive" on keepalives queued behind each other. As in
  DirectLinkPunch (model choice M1), a keepalive is now sent only when no
  genuine datagram is in flight.
- **Roaming alone is not enough.** See §3.3: roaming succeeds only where
  the receiver's filter admits the new source and the mover is EIM;
  everything else needs re-punch.
- **Re-punch without expiring the old network's evidence is wrong.** In
  Strategy.tla, a move with re-punch but without `ExpireOnMove` keeps the
  old network's failures in the history, and the planner skips a technique
  that works on the new network (§3.4).
- **Spraying every learned IP gives no gain on its own.** If each mapping
  picks one of k IPs uniformly, a spray over the k IPs x R ports hits with
  the same odds as a spray over the advertised IP alone:
  1 - exp(-NS/(kR)) either way. The gain comes from the block (R falls from
  64,512 to the block), or from pooling where the facilitator's IP is not
  among the peer-facing ones.

## 2. TLC results

(Filled from the runs; see §7 for the commands.)

RESULTS_PLACEHOLDER

## 3. Likelihood

### 3.1 The birthday inside a block (gap 3)

The odds that S knocks from one side meet N open mappings of the other,
uniform over R ports, are 1 - (1 - N/R)^S.

| R (where the peer's ports can be) | N = 64 | N = 128 | N = 256 | knocks for 99% at N = 256 |
|---|---|---|---|---|
| full range, 64,512 (today) | 82.4% | 96.9% | 99.9% | 1,159 |
| full range, arbitrary pooling over k = 4 IPs (today) | 35% | 58% | 82% | not reachable inside 1,750 |
| 1,024-port block (Richter 2016 chunk sizes; RFC 7422) | 99% after 72 knocks | 99% after 35 | 99% after 17 | 17 |
| 128-port block (Juniper NGS, Fortinet PBA default) | 99% after 7 knocks (N = 64 fills half) | n/a: needs more than one block | n/a | see below |
| quota of 100 ports (Cisco CGv6 default [NV]) | — | — | N = 100: 93% over the full range | — |

Sources: the 64/128/256 x 1,750 figures and the quota and pooling cases
are STRATEGY.md §12.5; Richter 2016 (21% arbitrary pooling; chunk sizes);
RFC 7422 and RFC 7768 §2 (random choice inside a block); vendor defaults in
REFERENCES.md §3.

Two consequences shape the design:

- **A 128-port block cannot hold 256 sockets.** A PBA CGN hands the
  subscriber a second block when the first fills (Juniper: up to 8 blocks,
  allocated round-robin from 1024, so not adjacent). The spray must follow
  every block the peer's sockets land in, so each tranche learns its own
  block (§4.2, step G3.3).
- **A known quota sizes the tranche.** Under a quota of Q with headroom H
  and U ports already in use, at most Q - H - U sockets open. With H =
  Q/2 (this design) and Q = 100, N <= 50, which inside a 128 block is 99%
  after 7 knocks and over the full range 74%.

### 3.2 Pooling (gap 3)

- Paired pooling (RFC 6888 REQ-2): every mapping on one IP. Learning
  changes nothing; the block is the gain.
- Arbitrary pooling (Richter 2016: 21% of CGNs), per mapping: learning the
  IPs alone does not raise the odds (§1.4); the block does. The model's
  `cgn-*-spread` rows check the targeting is safe and reaches direct.
- Arbitrary pooling per destination (the model's existing
  `Pooling = "arbitrary"`: the facilitator's mapping is on one IP, every
  peer-facing mapping on another): no facilitator sample can reveal the
  peer-facing IP. Learning cannot help; the model's `cgn-learn-arbitrary`
  stays relayed. Only peer-reflexive learning (a knock that arrives) or the
  relay serves this case.

### 3.3 Roaming and re-punch (gap 4)

From DirectPathMobility (§2), which pairs succeed by which rule:

ROAM_TABLE_PLACEHOLDER

What the numbers mean for time on the direct path:

- Today a rebinding is silent: the path goes down after 15 s of silence
  (`FAST_INACTIVITY_TIMEOUT`, udp :57; 120 s toward an rns-rs peer,
  udp :49), the link falls back, and edge asks
  again only after `DIRECT_RETRY_BASE` (60 s, `PROPOSAL_COOLDOWN_MS`, edge
  :166) or, after a `PunchFailed`, an hour (edge :190). At least 75 s on
  the relay per rebinding.
- With roaming, where it applies, the path moves after one round trip and
  is never down.
- With re-punch, the path is down for the detection time (15 s for a
  silent rebinding, at once for a network change the host reports) plus
  one punch (bounded by `DIRECT_PATH_BUDGET`, 20 s, edge :138).
- Rebinding rate: our keepalives (5 s / 15 s) sit inside every measured
  CGN timeout (Richter 2016: 10–200 s, 74% <= 1 min), so idle-timeout
  rebinding should be rare; rebinding then comes from CGN state loss or
  load-balancer moves. No source in REFERENCES.md measures how often, nor
  how often a phone changes network. These are the numbers the field
  witness must report (§6).

### 3.4 History across a move

Strategy.tla's `move-*` scenarios (§2): with re-punch but without
expiring the evidence of the old network, a pair that moves from a
both-random network (where the history says "birthday failed") to an easy
one keeps planning from the old facts, and `DirectWhenPossible` fails.
With `ExpireOnMove`, facts from attempts before the move are not used
(`Valid` requires `f.n >= nstart`) and the plan follows the new network.
The shipped code has no planner history yet (G9), but edge has the same
problem in its per-peer backoff: an hour's `PunchFailed` hold from the old
network outlives the move (§4.3, step G4.4).

## 4. The code changes, in order

### 4.1 G6 / #112 item 1: the authenticated wire and authenticated liveness (prerequisite)

Model: `Wire = "mac"`; `NoReplay`, `NoTokenToStranger` and `RoamRawPlant`
show why roaming must not exist without it.

1. **wire**: adopt rns-rs's DirectLink wire (rns-net >= 0.14), as STRATEGY
   §9 records:
   - a HELLO signal in link DATA context 0x80 before any other signal;
     a new optional key in REQUEST/READY is not enough, because the peer
     must know before the first punch frame which wire to expect;
   - `punch_frame` (wire :883) gets a mac variant: the 52-byte frame with
     a random nonce and HMAC-SHA256(token, ...)[..16]; the token itself
     never leaves the node. `parse_punch_frame` (:958) verifies;
   - RNSK keepalives with a counter and a separate key, replacing the
     constant `KEEPALIVE_SEQ` (:834) on the mac wire;
   - `punch_token` (:622) stays as the key input.
2. **core**: the session records whether both ends said HELLO
   (`Wire`), next to `peer_birthday` (core :254). No raw frame to a peer
   that has shown HELLO (`NoRawToCapablePeer`, Strategy.tla).
3. **udp** (`direct_io_task`, udp :177):
   - liveness (`last_heard`) is refreshed only by a frame that verifies
     and is fresh: an RNSK keepalive past the replay window, or a verified
     punch/ack. Today any datagram from the peer's address refreshes it
     (udp :256); that line goes. Reticulum packets still flow, but they
     prove nothing at this layer (the link layer decrypts them later);
   - the 15 s / 45 s windows stay as they are (rns-rs: every 15 s, down
     after 45 s; ours FAST 5 s / 15 s on the punched path).
4. Toward a peer that does not answer HELLO, today's raw wire stays
   (leviculum#112), and with it no roaming.

### 4.2 Gap 3: the birthday inside the peer's pool and block

1. **G3.1, learn at no cost.** `allocation_steps` (std :1925) already
   probes the facilitator from two fresh sockets and keeps only the ports
   (std :1949). Keep the whole `SocketAddr` of both answers. Return, with
   the steps, `pool: Vec<IpAddr>` (the distinct public IPs the three
   probes saw) and `block: Option<(u16, u16)>` (the aligned 128-port
   blocks that hold all three ports, merged when adjacent; `None` when
   they span more than `MAX_BLOCKS_LEARNED` = 8 blocks, which reads as no
   block). Carry both on `Outcome::Probed` (std :2908) and into the
   session. No extra packet: these probes and their CGN mappings exist
   today.
2. **G3.2, advertise.** Two optional REQUEST/READY keys in wire's Signal
   (wire :128-218), written only when set, as `"q"` and `"b"` were:
   - `"i"`: extra public IPs of this node's pool (not the advertised one);
   - `"w"`: the port windows, as (first, last) pairs.
   An rns-rs peer skips unknown keys (wire :479 does the same).
   `core::set_peer_birthday` (core :437) gains the peer's pool and windows.
   These are addresses to the peer only, inside the link's encryption, as
   the reflexive address is today; never to a facilitator, never persisted
   (`NoLearnedAddressPersisted`, `FacilitatorKnowledge`).
3. **G3.3, learn per tranche.** When `open_tranche` (std :1866) opens a
   tranche, one of its new sockets probes the node's own facilitator once.
   A new IP or a port outside the windows already sent goes to the peer in
   an OBS update over the link (STRATEGY §9's OBS; until the planner
   ships, a REQUEST-shaped update keyed to the session). One facilitator
   probe per tranche: 3 at most per attempt, inside the per-source limits
   (std :2817-2820). The model checks only the first observation; this
   step is the code's answer to §3.1's "a 128 block cannot hold 256".
4. **G3.4, spray there.** In `punch_inner` the spray loop (std :1714-1725)
   takes `peer_ip = targets[0].ip()` and `spray_port` (std :1895, 1024 to
   65535). Replace both with a `SprayTargets` draw: a uniform choice over
   (peer pool IPs) x (peer windows), falling back to today's range only
   when the peer sent no window. `SprayPorts` (std :972) becomes
   `SprayTargets` (tests keep a fixed draw). The cap stays
   `MAX_SPRAY_PORTS` (1,750, wire :68); the spray simply stops sooner
   because the space is small (`sprayed.len() >= window size x IPs`).
   `core::predicted_targets` (core :155-172) uses `peer_public.ip()` for
   the predicted ports; it takes the pool too.
5. **G3.5, quota.** `BirthdaySet` (std :1169-1202) keeps its quota flag;
   add `quota_ports: Option<u16>`, known only from the windows (8 blocks x
   128 is the vendor ceiling) or from a PCP port-set grant (RFC 7753; none
   today). `open_tranche` opens at most
   `min(BIRTHDAY_TRANCHE, MAX_BIRTHDAY_SOCKETS - opened, quota/2 - used)`
   where `used` counts the session socket and the two sample mappings
   (they live on in the CGN until its timeout, model `SampleSock`). When
   the quota is unknown, nothing changes from today: the first failed
   bind sets the flag, and `cgn-*-quota4-unknown` records the honest
   result (§2).

### 4.3 Gap 4: roaming, then re-punch

Needs 4.1 shipped on both ends (`Wire = "mac"`).

1. **G4.1, path validation in `direct_io_task`.** Today a datagram whose
   source is not the peer is dropped (udp :226) and `send_to` always goes
   to the fixed peer (udp :207). Change to:
   - `peer` becomes mutable state of the task;
   - a verified, fresh keepalive or punch frame from a new source, when
     none is being validated and the source is not in the task's
     `failed` set, sends one PATH_CHALLENGE (a mac frame kind with a fresh
     nonce, no larger than the frame that triggered it: RFC 9000 §8
     anti-amplification) to that source from the same socket, and keeps
     `peer`;
   - a PATH_RESPONSE that verifies, echoes the nonce, and comes FROM that
     source moves `peer` to it; the old address is forgotten (nothing is
     persisted);
   - no response within `VALIDATION_TIMEOUT` (3 x the punch round trip
     measured at commit, floor 1 s): the candidate goes into `failed`
     (bounded, 4 entries, cleared when `peer` changes), `peer` unchanged
     (`AbortLeavesLinkUnchanged`);
   - a frame from a new source does not refresh liveness. Only frames from
     `peer` do.
   The node is told only by a new `DirectEvent::PathMoved` count in the
   punch diagnostics; the link does not change interfaces.
2. **G4.2, re-punch when a working path goes down.** In `node`:
   - `direct_link_link_stale` (node :2386) and `direct_link_interface_down`
     (node :2064) both end in `release_direct_attachment` (node :2110),
     which schedules a retry through `schedule_direct_link_retry` (node
     :686, `RETRY_BACKOFF_MS`, node :52). Add a `repunch` flag to the
     attachment's release: when the path had carried traffic (it was
     attached, not just deferred), the proposer re-proposes after the
     proposal cooldown is waived for this one attempt, with a small jitter
     only. The COMPLETE nudge over the relay (already sent there) tells
     the peer, so both ends leave the dead path together (`NoLoneRepunch`);
   - one immediate re-punch per link per network epoch; after that, the
     usual backoff (`ChallengeBounded`'s counterpart for punches).
3. **G4.3, a network-change signal.** A new host call
   `Node::network_changed()` (core) and `DirectLinks::network_changed()`
   (std): every attached direct link is released at once
   (`release_direct_attachment(.., retire = true)`) and re-punched as in
   G4.2, without waiting for the 15 s silence. std's driver calls it when
   the probe socket's local address set changes; edge calls it from the
   platform's network callback (Android ConnectivityManager, iOS
   NWPathMonitor) through its FFI.
4. **G4.4, edge.** In `direct_path.rs`:
   - `lost()` (edge :1010) sets `BackingOff { until: now +
     DIRECT_RETRY_BASE }`. For a loss that leviculum marks `repunch`, edge
     must not hold the peer: it lets leviculum's re-proposal through;
   - a new `network_changed()` clears every per-peer entry, including the
     one-hour `PunchFailed` hold (edge :190, `retry_after` :537): those
     were facts about the old network (`ExpireOnMove`);
   - nothing about the old network is persisted (it is all in memory
     today).

### 4.4 What is NOT changed

- The two-sided commit (#89) and nomination: a roam moves an established
  path, it never commits one.
- The facilitators: no new observer, no new third party (CC 5.4.6). The
  per-tranche probe goes to the node's own facilitator.
- The Anonymous Tier never upgrades (R0); the trust gate is unchanged.

## 5. IDS footprint

| change | before | after |
|---|---|---|
| spray targets | up to 1,750 knocks per side over 64,512 ports of one IP (std :1715, :1895) | inside the peer's windows on the peer's pool IPs only (`SprayInsidePool`, `SprayInsideBlock`): 17 knocks for 99% in a 1K block at 256 sockets, 7 in a 128 block at 64 |
| spray rate | `SPRAY_PER_TICK` (32) per tick | unchanged per tick, far fewer in total: below Juniper SRX's default port-scan screen (10 ports in 5,000 µs) as before, and over in a fraction of the time |
| facilitator probes | 3 per attempt (session socket + 2 samples) | the same 3, plus at most 1 per tranche (3), to the node's own facilitator |
| CGN mappings | up to 256 birthday sockets plus 2 samples, no regard to quota | at most half the known quota (`QuotaHeadroom`); the same when unknown |
| roaming | none: a new source is dropped | one PATH_CHALLENGE per new source per path, no larger than the frame that caused it, never repeated for a failed source (`ChallengeBounded`, `failed`) |
| re-punch | a new proposal after 60 s or 1 h | one immediate proposal per network epoch, then the usual backoff: the same packets as one proposal, sooner |

The IMC'26 study's IDS caution (GAP_REVIEW G3) is about the volume and
spread of the spray. Both fall: the knocks go only where the peer's own
mappings are.

## 6. Conformance vectors and witnesses to add

Vectors (CONFORMANCE.md):

- `plan-vectors.jsonl`: every record gains `pooling` ("paired" |
  "arbitrary" | "unk"), and `portBlock` is now true only with learned
  evidence (StrategyVectors.tla). The planner's tests read both.
- From DirectLinkPunch (`cgn-*`): for a fixed draw, every sprayed address
  is in (peer pool IPs) x (peer windows); a tranche never opens more than
  `quota/2 - used` sockets when the quota is known; a stranger port outside
  the window is never knocked.
- From DirectPathMobility, unit tests of `direct_io_task` against a fake
  socket (each names the property it witnesses):
  1. verified keepalive from a new source -> exactly one PATH_CHALLENGE to
     it, from the path's socket, `peer` unchanged (`ChallengeBounded`);
  2. PATH_RESPONSE from the candidate echoing the nonce -> `peer` moves
     (`RoamOnlyProven`);
  3. a response from any other source, or one echoing another nonce ->
     ignored; after the timeout `peer` is unchanged
     (`AbortLeavesLinkUnchanged`);
  4. a second keepalive from a failed source -> no challenge; 15 s later
     the interface is down (the EDM-EDM finding, `Settles`);
  5. a replayed keepalive (same counter) -> no liveness (`NoReplay`);
  6. raw wire: a new source is dropped as today (`RoamRawPlant`);
  7. a datagram from the peer's address that does not verify -> no
     liveness (udp :256 removed).
- Node tests: a stale direct link re-proposes at once once per epoch, and
  the peer comes back over the COMPLETE nudge (`NoLoneRepunch`);
  `network_changed()` releases every direct link and clears the epoch.
- Edge tests: `network_changed()` clears a `PunchFailed` hold;
  a `repunch` loss does not back off.
- Field witness (D10's shape): per attempt, the learned pool size and
  window count (classes, never addresses), knocks to first hit, and per
  move: rule used (roamed / re-punched / relayed), time on relay.

## 7. How the models were run

Every run went through the host's scheduler (`cargo_guard.sh`, owner
edge, 4 GB declared), with `nice -n 19 ionice -c3`, TLC 2.19
(`tla2tools-1.7.4.jar`), 2 workers, `-Xmx3g` (Matrix: `-Xmx4g`):

    python3 docs/direct_link/run_matrix.py OUTDIR            # all 121 DLP scenarios
    python3 docs/direct_link/run_mobility.py OUTDIR          # all mobility scenarios
    python3 docs/direct_link/run_strategy.py OUTDIR --only 'portblock|pool-|move-|pair-.*EDMrand|tranches-|ambiguous-'

`run_mobility.py` checks `MobilityMatrix.tla`, a probe module that names
every violated property per state (as StrategyMatrix does), so one run
reports all of them; attacker scenarios check safety only. Every run has a
cap (`timeout`); a run that hit it is marked PARTIAL in §2.

## 8. Limits of the models

- DirectLinkPunch checks one observation of the block (at discovery);
  per-tranche learning (G3.3) is argued in §3.1, not model-checked.
- `Pooling = "spread"` picks an IP per socket, and ports are unique across
  a subscriber's pool IPs (model choice M8). Real CGNs may reuse a port
  number on two IPs; that only adds states the model removes.
- The sample mappings exist in the model only when `LearnSpray` is on, so
  that every earlier scenario is unchanged; the "today" rows therefore
  undercount the quota the shipped `allocation_steps` uses by two.
- DirectPathMobility has one move, one attacker budget (`EveBudget = 2`),
  and three ports per NAT. It does not model the keepalive timers'
  values, only their order relative to the network (M1).
- Strategy.tla's move is an environment change between attempts; it
  checks the planner's choices, not the timing.
- No model gives the field distribution of NAT classes; §3's figures are
  conditional on the class.

## 9. What to code first

RECOMMEND_PLACEHOLDER
