# The punch strategy: choosing the technique from evidence

> **Status, 0.36.0+ciris.3.** Sections 1 to 11 are the design and the model. The
> planner they describe is not built. What the program does is in
> [CONFORMANCE.md](CONFORMANCE.md#what-the-code-does-today).

This is a **formalization of established practice**:

- the IETF's NAT behaviour requirements and traversal techniques: RFC 4787,
  RFC 5128, RFC 5780, RFC 6887;
- ICE's roles and nomination (RFC 8445);
- what shipping systems do (SURVEY.md);
- the one prior pair → technique matrix, NATCracker (Roverso et al., ICCCN
  2009).

Our additions are few and marked **ours**. REFERENCES.md has every
source, and the traceability table classes each row and property as one of:

- **implements**: implements the source as written;
- **formalizes**: formalizes practice the source describes;
- **ours**: no source found.

`DirectLinkPunch.tla` models HOW the punch works: sockets, mappings,
filters, tokens, the commit. This document and `Strategy.tla` cover WHICH
technique runs, chosen from the evidence (EVIDENCE.md), how both ends agree
on it and on the pair, and how an attempt's outcome becomes the next
attempt's evidence.

Eric's direction is the specification:

- Use the technique the situation calls for. Spamming techniques is not
  effective.
- Never dismiss evidence that arrives through secondary channels:
  durations, partial results, the peer's verdict.
- Rule out halting and race states.

A change to the punch changes `Row` in `Strategy.tla` first
(CONFORMANCE.md).

Vocabulary is RFC 4787's:

- Mapping: EIM / ADM / APDM, §4.1. Our `EDM` is ADM or APDM. `EDMseq` and
  `EDMrand` add the port assignment, §4.2.1.
- Filtering: EIF / ADF / APDF, §5.
- Candidates are ICE's (RFC 8445 §5.1.1).
- NATCracker's names are mapped onto these in `natcracker.md`.

## 1. Who decides

**The initiator, as ICE's controlling agent**, decides and nominates. The
responder is the controlled agent, which we call the follower. This
implements RFC 8445 §6.1.1 and §8.1.1, regular nomination in-band on the
checked pair.

Epoch 1 costs no extra round trip. It is `Row` over the two profiles plus
the history the REQUEST and READY carry. Both ends hold exactly that set
once READY has been sent and received, so both compute epoch 1 themselves:
the responder when it sends READY, the initiator when it receives it.
`SamePlan` checks that they agree (**ours**).

After epoch 1, only the controller re-plans, in the step a fact arrives. It
sends `PLAN(epoch, technique, why)`. The follower reports its own partials
and its verdict in `OBS`.

**What one controller costs (D1).** Sending epoch 1's plan from the
initiator would cost one relay round trip before the responder could start:
READY one way, then PLAN back. That is the link's RTT, which today's code
already measures for `RESPONDER_START_DELAY` (`node` :1303-1307; RTT/2
capped at 1.5 s, so up to 3 s on a slow relay). Typical relayed RTTs are
tens to a few hundred milliseconds, but we have no field distribution.

Computing epoch 1 on both ends removes that round trip:

- the responder starts at READY plus RTT/2, exactly as today;
- the initiator starts on READY;
- `SamePlan` checks that both computed the same plan.

So there is one controller for the plan and for the pair at no added
latency. Each mid-attempt re-plan costs one relay one-way delay: the
follower switches when the PLAN lands. If `SamePlan` ever failed in the
field, the fallback is the one-round-trip version: the initiator sends
epoch 1, the responder waits for it.

Why not have both ends re-plan from shared evidence? The decisive
secondary evidence is asymmetric. Only the side that heard without being
acked knows it, and only the side that saw the peer's port move knows that.
The two ends learn these at different moments. The model showed the
divergence before the two-sided stop (section 5) was added; see section 10.

## 2. The techniques, as DirectLinkPunch configurations

Our caps follow HyperDHT's: **256 birthday sockets and 1,750 knocks** (Eric's decision). The
table decides how much of that a situation needs.

| technique | what runs | source | DirectLinkPunch configuration | holds | cost bound per attempt |
|---|---|---|---|---|---|
| `lan` | tokened punches to host candidates (same LAN), or carrier-side candidates (same CGN), only | RFC 8445 §5.1.1.1; RFC 5128 §3.3.2 | `targets = {Lan(o)}` | nothing | 10 pps x candidates (≤ 4) x stop |
| `v6` | punches to the peer's global v6 address only | RFC 8445; RFC 8305; RFC 6092 REC-11/14 | not in DLP (gap G6) | nothing | 10 pps x stop |
| `hair` | punches to the reflexive address through the shared NAT | RFC 4787 §6 REQ-9; RFC 5128 §3.3.3 | `SameNAT`, Hairpin | nothing | 10 pps x stop |
| `rev` | **connection reversal**: the NATed side sends to the reachable side; no simultaneous punch | RFC 5128 §3.2; Nebula punch_back; BEP 55 | one side EIM+EIF | nothing | 10 pps x stop, one side |
| `plain` | tokened punches to the reflexive address, plus proven peer-reflexive sources | RFC 5128 §3.3; RFC 8445 §7.2.5.3.1 | `HostTrust = deny` | nothing | 10 pps x (1 + ≤ 4) x stop |
| `mapX` | X maps its SESSION socket (PCP, then NAT-PMP, then UPnP-IGD), advertises the mapping in PLAN, then plain; plus the static local-port guess (Tailscale, iroh) as one extra candidate | RFC 6887 §11; RFC 6886; RFC 6970 | X becomes EIM+EIF | the router lease (deleted on release) | ≤ 3 router transactions + plain |
| `predX` | plain, plus knocks from the other side to X's predicted ports (≤ 16) | RFC 5128 §3.5; draft-takeda §6.1; NATCracker PRC | DLP `held`/`knocking` from tick 0 | the pair's budget | 16 knocks/tick x stop; 1 escalation |
| `predAB` | both sequential: **authenticated** punches to each other's predicted ports | NATCracker §5.8 interleaved | DLP `MacFrames` | the pair's budget | 2 x 16 MAC'd frames/tick x stop; 1 escalation |
| `bdayX` | plain; X opens a TRANCHE of birthday sockets toward the other side, each refreshed so its mapping lives (RFC 4787 §4.3), first sends at low TTL (HyperDHT TTL 5; Guha 2005 §2.2); the other side sprays knocks on X's IP, inside a known port block when there is one | Tailscale blog; HyperDHT; Keller 2022 | DLP `bday`/`spray` from tick 0 | the tranche's sockets and permits on X; the spray budget on the other | tranche x 2 pps + ≤ 1,750 knocks; 1 escalation |

**The birthday tranches** are 64, then 128, then 256 sockets, one per
attempt, within the pair's 3 escalations (DCUtR's 3 attempts).

- A tranche never takes more than half of a CGN subscriber's port quota.
  RFC 6888 REQ-4 makes the quota configurable, and Richter 2016 saw as few
  as 512 ports per subscriber. When P13 (EVIDENCE.md) shows the quota, the
  tranche is capped at half of it.
- Opening 256 sockets at once would take half of a 512-port quota. That is
  why the ramp is never a flat 256.
- The ramp is **ours**.

**Candidate techniques, not in the table:**

- **R5b PCP PEER** (RFC 6887 §12) learns the external port toward this
  peer. That makes an EDM side exactly predictable, but no surveyed system
  ships it (SURVEY.md §3b.1). Precondition: a PCP server answers, it is the
  outermost NAT (not `CgnatDetected`), and it supports PEER.
- **R6c** prediction on a sequential side against a random side with
  non-strict filtering. See `natcracker.md` and open decision D10.

## 3. The decision table

The table is a total, deterministic decision list over the controller's
evidence. Rows are tried in order. A technique that has failed (both
verdicts in, section 5) is skipped while that failure is valid (history H).
A birthday is the exception: it may run again at its next tranche.

`Row` in `Strategy.tla` is this table, word for word. `Cheapest` computes
the same answer from the physics: each technique's sufficiency
precondition (`Pre`, which captures reachability), the **likelihood floor**
(`Likely`), and the cost order. TLC checks that the two agree on every view
either side reaches (`PlanIsCheapest`).

**Reachability is not likelihood.** TLC's nondeterministic port draws show
only that an outcome is reachable. The column "expected" gives the
expected success from the cited arithmetic, as a class:

| class | expected success |
|---|---|
| certain | ≥ 95% |
| high | 50–95% |
| low | 1–50% |
| negligible | < 1% |

**The floor: no plan uses a negligible row, however reachable**
(`NoNegligibleRow`). Example: with MAC'd frames, the mechanism model's NP=4
"opens" EDMrand against EDMrand. In 16 bits that is the squared model,
1−exp(−N·M/65536²) ≈ 0.01% at 256 x 1,750 (SURVEY.md §4; corrected
2026-12-08: 0.003% was the old 128 x 960 figure, see section 12.5).

"Auth" below means the HMAC wire is negotiated (section 9). The class
column refers to REFERENCES.md §2.

| row | situation (evidence, EVIDENCE.md) | technique | expected (class: source and assumptions) | class | stop condition | moves mid-attempt |
|---|---|---|---|---|---|---|
| **R0** anonymous, by rule | either end is an Anonymous-Tier identity: only layer and rendezvous links, all shaped | **none**, stays relayed; no probe, no REQUEST/READY/PLAN/OBS; the responder refuses on the link (REJECT POLICY) | — (a rule, not a failure: a punch hands the peer this end's address) | implements CC 5.4.6 and CC 1.13.3.1 | at once | — |
| **R1** same network | the same public IP (P8), with LAN or carrier-side candidates (P8) | `lan` only, **never the hairpin** | certain on one LAN (a host path, RFC 8445 §5.1.2 host first); carrier side: high, assumed (unmeasured) | formalizes; carrier candidates are **ours** | silent past `Stop` | silent: R2, else R3 |
| **R2** both global v6 | both have a global v6 address (P6) | `v6` only | high, assumed: a stateful v6 firewall passes a simultaneous punch (RFC 6092 REC-11/14); unmeasured | formalizes (RFC 8305 preference); exclusivity is **ours** | silent past `Stop`, or ICMP no-route at once (S8) | to R3/R3b/R4 |
| **R3** one public IP, no usable candidates | the same public IP, no candidates (or R1 failed), both reflexive | `hair` | low: hairpin UDP on 24% of NATs (Ford 2005); a CGN MUST hairpin (RFC 6888 REQ-9): high there | formalizes | silent past `Stop` | to R5 |
| **R3b** one side reachable | one side known EIM with EIF (P1 + P3), or no NAT | `rev` | certain (RFC 5128 §3.2) | implements | silent past `Stop` | to R4 |
| **R4** apart, the classes allow plain | different public IPs, both reflexive, and NOT (both EDM and neither may filter openly) and NOT (a closed EDM facing a strict filter) | `plain` | high: UDP punching 82% (Ford 2005); 70% ± 7.1% at scale (Trautwein 2025/26); EIM pairs 100% in our live runs | formalizes; the open-EDM race is **ours** | silent past `Stop` | heard-not-acked (S4): this side is EDM, the peer strict: R6/R7/R8 at once. Same IP, other port (S7): reclassify; both EDM: R8 at once |
| **R5** a router maps | P7 on either side, not `CgnatDetected` | `mapX` (A first) | high, assumed (RFC 6886/6887); `Mapped` is not proof | formalizes | refused, or plain silent past `Stop` | the other side's map, or R6/R7 |
| **R6** one sequential EDM | X EDM-sequential (P1 + P1b: a reading of a few samples that may be chance, so the steps must agree; a failed prediction takes it back and the side counts as random), the other EIM or unknown, the knocker's gate (P11), budget left | `predX` | high: 76–78% for progressing allocators (Keller 2022, mobile); assumes the step holds between measurement and punch | formalizes | silent past `Stop` after the knocks begin | to R7 inside the same escalation; else R6b/R8 |
| **R6b** both sequential | both EDM-sequential, **Auth**, not both filtering strictly (P3), both gates, budget | `predAB` | low: NATCracker §5.9.3 (PRC-PRC success "drops significantly"); DirectLinkPunch reaches it only with MAC'd frames and not both-APDF | formalizes NATCracker §5.8; the Auth precondition is from DLP | silent past `Stop` | to R8 |
| **R7** one random EDM | X EDM-random (P1); or, on own evidence, random steps on exactly ONE side, class unknown, and plain failed; the other EIM or unknown; both gates; budget | `bdayX` at tranche k | tranche 1 (64 sockets x 1,750): 82%; 2 (128): 97%; 3 (256): 99.9% (over 64,512 ports, uniform). Inside a known port block (S9, S10, P12): ~100% (SURVEY.md §4). Assumes the mappings live through the window (refresh; S17 lifetime) | formalizes; the tranches are **ours** | the knocks spent and one refresh later, or a hit | heard on the session socket: stay. A miss: the next attempt runs tranche k+1 |
| **R7b** ambiguous own evidence, trusted peer (D4) | random allocation steps on BOTH sides, no class, plain failed; both gates allow (a trusted peer: the host's decision under ask_host); budget left | `bdaySym`: one symmetric birthday, both sides holding a first tranche (64) and both spraying, ONCE; then Learning decides | high for whichever side is truly random: 82% at tranche 1. **The costliest row** (cost 24: twice a birthday) | ours (D4); the symmetric case is today's behaviour, now gated | the knocks spent and one refresh later | never toward an untrusted peer (R8). The first row to replace once a distinct-IP observer (P1) exists |
| **R8** nothing above the floor | otherwise: e.g. both random (negligible: 0.01%); both EDM with filtering known closed; no v6, mapping or candidates; or every row failed or gated | **none**: "no direct path" at once, the link unchanged, handed to #1024 (multi-reflector relaying; RFC 5128 §3.1) | — | formalizes (HyperDHT; Tailscale; NATCracker §5.8.3) | at once | — |

Notes:

- **R4 keeps plain** for an unclassified pair, and for a pair whose
  filtering is unknown. Plain is the cheapest technique that may work. Our
  DirectLinkPunch cross-check found that an EDM NAT with endpoint-independent filtering
  punches plain against ANY EDM peer (section 7). Eric's "both random,
  report at once" holds as stated once filtering is known closed (P3). With
  filtering unknown, R4 spends one plain round first, bounded by `Stop`,
  with no knocks and no sockets, then R8. The partials usually end it
  early (D3, decided).
- **R7 on own evidence** needs random steps on exactly ONE side. An EIM NAT
  that allocates SOCKETS at random reads like a random EDM (P1b). With
  random steps on both sides and no class, R7b toward a trusted peer, and
  R8 otherwise (D4). Both kinds of evidence use the same caps and tranches:
  there is no separate fallback socket count (D8).
- A facilitator's silence used to end the session at once. Here it removes
  only the rows that need a reflexive address (R3, R3b, R4, R6, R6b, R7);
  R1, R2 and R5 stand.

## 4. Mid-attempt moves (secondary evidence)

Every fact enters the controller's evidence in the step it arrives. The
plan becomes `Row(evidence)` in that same step (`PlanFollowsEvidence`).
Using partials to reclassify the NAT is **ours**. The nearest practice is
ICE's triggered checks (RFC 8445 §7.3.1.4).

| evidence | seen by | effect |
|---|---|---|
| S4 heard, never acked, on plain | the EDM side | that side is EDM; the peer filters strictly; plain is impossible: R6, R7 or R8 without the silence timer |
| S7 the peer on its IP from another port (RFC 4787 §4.1) | the peer of an EDM side | the peer is EDM; with P1b, sequential or random; both EDM: R8 at once |
| S8 host or net unreachable on v6 | either | v6 fails at once |
| S11 REJECT PUNCH_FAILED, or OBS "silent" | the other side's verdict | completes the two-sided stop (section 5) |
| S13 the link lost | either | the attempt ends; no technique failure is recorded |
| S14 facilitator silence | the prober | rows needing a reflexive address drop out |
| S3 first heard late (beyond 7–567 ms) | either | widens `Stop` for the next technique |
| S9, S10 knocks / socket at the first hit | the easy / hard side | port block: R7's spray range and tranche next time |
| S17 binding lifetime (RFC 5780 §4.6) | either | refresh interval for birthday sockets and the keepalive: a function of the measured lifetime |

## 5. Stop conditions, and the two-sided stop

`Stop(t) = max(600 ms, 2 x relay RTT)` for lan, v6, hair, rev and plain.
Live clean pairs are heard within 567 ms. The RTT scaling formalizes DCUtR's
RTT/2 synchronization and RFC 8445 §14. For pred, predAB and bday the clock
starts when the knocks begin; for bday the stop is the spray plus one
refresh.

Each side's own stop gives its **verdict**: "silent", and "heard-only" if it
heard but was never acked. The follower sends its verdict in OBS.

**A technique has FAILED only when the controller holds both verdicts**
(`TwoSided`). Under loss, it fails at the controller's deadline instead.
This is **ours**: it generalizes leviculum's two-sided commit (#89). ICE
marks pairs failed per agent (RFC 8445 §6.1.2.6).

Without the two-sided stop, the controller re-planned on its own silence
and missed the peer's partials (section 10).

## 6. Commit: the controller nominates the pair

The controller nominates the pair it proved, heard and acked on its plan's
technique. It does so in-band, by repeated NOMINATE frames on that pair,
like ICE's USE-CANDIDATE (RFC 8445 §8.1.1). From then on the plan is frozen.

The follower commits only to the pair a NOMINATE arrived on, and only after
it has itself heard and been acked there. It confirms with
`COMPLETE(epoch, technique)`. The controller moves on that COMPLETE and
echoes it; the follower moves on the echo. This is make-before-break, as in
RFC 9000 §9 (migration keeps the old path until the new one is validated).

Each side used to settle on the first address it heard and acked. That was
DirectLinkPunch's `samenat-hairpin` SamePath counterexample. Since then the
initiator names the pair and the responder takes it ([nomination.md](nomination.md)).
COMPLETE still names none.

## 7. The plain-punch oracle

`Strategy.tla` abstracts the mechanism into `HPub(s)` ("s hears the
peer's punches") and `APub(s)` ("an ack reaches s from an address s
punched"), after peer-reflexive learning (RFC 8445 §7.2.5.3.1). They follow
RFC 4787 §4.1 and §5, plus one behaviour the first draft missed:

- **An EDM NAT with endpoint-independent filtering admits a packet from a
  remote it never sent to.** The flow that packet opens carries the side's
  replies to that remote from the port it arrived at (`Reuse`, `EffEIM`).
- Toward an EDM peer this always happens, because the peer's punches come
  from a port this side never sent to.
- Toward an EIM peer it races with this side's own first punch, which makes
  a new mapping (the `race` variable).

`run_strategy.py --oracle` runs DirectLinkPunch (pushed version
`acb936328`) with escalation denied on both sides (exactly `plain`) for all
81 (mapping, filtering) pairs. It compares each side's heard,
heard-and-acked, acked and other-port flags in every terminal state:

- **81/81 pairs agree.**
  - 73 agree exactly.
  - 4 differ only by a DirectLinkPunch artifact (EVIDENCE.md): an ack sent
    from the arrival port although the socket has a mapping toward its
    destination.
  - 4 (both EDM, both filtering openly) agree on the outcome; whether a
    side also saw the other's port move is a race.
- The first draft of the oracle disagreed on 32 pairs, all with an
  open-filtering EDM side. The cross-check is what corrected it.
- `oracle.md` has the table.

NATCracker's Thm 5.6.1 is a SEQUENTIAL hole punch: one side first, then
the other. That explains its stricter condition for plain (`natcracker.md`).

## 8. Learning

- Every technique outcome is a fact: `failed(t)` and `ok(t)`. So are the
  inferences: `heardOnly`, `otherPort`. Their validity is history(H).
  REQUEST, READY, PLAN and ABORT carry them, so the next attempt's
  controller holds them whichever side it is.
- The next attempt skips what failed and starts where it worked
  (`StartsWhereItWorked`). A failed birthday runs again at its next
  tranche, up to 3 tranches within the pair's 3 escalations.
- A peer known unpunchable gets R8 at once until the history expires
  (`NotRetriedSameWay`).
- **Retry is a function of the evidence**: propose again exactly when `Row`
  on the evidence the next attempt will hold is not R8
  (`RetryIsEvidenceFunction`).
- Per-peer technique history is **ours**: no surveyed system keeps one.
  DCUtR retries 3 times without learning.

## 9. Wire, and frame authentication

The planner's inputs travel in REQUEST and READY: the profile
(EVIDENCE.md P1–P13), as classes, never learned addresses. The other
signals:

- `PLAN(epoch, technique, why)` and `OBS(facts)`;
- ABORT reason `NODIRECT`;
- a NOMINATE frame kind;
- `COMPLETE(epoch, technique)`;
- the attempt tag on every signal. `UntaggedPlant` shows what goes wrong
  without it.

**PLAN and OBS under the Constitution (D7, answered by the Constitution):**

- They are within CC 5.4.6, with no padding required: the relay already
  concedes "that a link exists … and that ciphertext flows on it at certain
  times and sizes" (CC 1.13.3.1).
- **On a shaped link they ride as bodies of the link's constant-size shaped
  frames, at the shaped rate, never as an extra emission outside the
  shape.** In the model (`Shaped`), the relay then observes no signal type,
  count or timing (`ShapedHidesSignals`).
- OBS reports what one end observed of the other's reflexive address
  behaviour, as classes. It goes to the peer, inside the link's encryption
  only, and never to a facilitator. It names no room, no derived address
  and no third party. Nothing is retained beyond the in-memory history.
  `PlanObsToPeerOnly`, `FacilitatorCarriesNothing` and
  `NoLearnedAddressPersisted` (a fact has a kind, a side, a technique and an
  attempt, never an address) cover PLAN and OBS in Strategy.tla itself.
- Padding unshaped links to a fixed number of signals is optional defence
  in depth for later, not a requirement.

**Frame authentication is a precondition, not only a security property.**
The design adopts rns-rs's wire (rns-net ≥ 0.14), negotiated per link by HELLO.
**It is not built** (leviculum#112): our frames still carry the token in clear. It
**implements** the rns-rs DirectLink protocol document and commits:

- signals in link DATA context 0x80, preceded by HELLO;
- 52-byte punch and ack frames with a random nonce and
  HMAC-SHA256(token, …)[..16]. The token never appears on the wire;
- RNSK keepalives with a counter and a separate key, every 15 s, down after
  45 s.

Toward a peer that does not answer HELLO, the legacy raw-token wire stays
(leviculum#112).

`Strategy.tla` models the wire as a parameter: `HelloA`, `HelloB`, and
`Wire` ∈ {raw, mac}. Under it:

- **NoTokenToStranger, StrangerKnowledge.** Hold under either wire for the
  strategy. Under raw, today's LAN host-candidate punch leaks the token to a
  stranger on our own LAN (`lan-leak-cgn-raw`). Under mac the stranger
  receives an authenticated frame it can neither verify nor replay.
- **NoReplay.** Holds under mac. FAILS under raw, for either planner: an
  on-path observer replays the legacy keepalive (constant seq u32::MAX) to
  a side whose peer has gone (`replay-onpath-raw`). This implements rns-rs's
  RNSK counter freshness (RFC 7675 §5: consent only from an authenticated,
  fresh response).
- **NoRawToCapablePeer.** Never a raw frame to a peer that has shown HELLO.
  `DowngradePlant` violates it.
- **R6b exists only under mac.** Authenticated frames may go to predicted
  ports, which may be anyone's; raw-token frames may not. This is the
  mechanism model's exhaustive finding: without MAC, EDM on both sides is
  relayed-only.


## 10. What TLC checked

### The run

`run_strategy.py` ran 218 scenarios (v3), generated into
`strategy-matrix.md`:

- 98 environments, each under both planners;
- fault, learning, stranger, wire, anonymous-tier, shaped-link and plant
  scenarios.

All 218 runs completed with no TLC error and none was capped. In all, TLC
explored 1,045,265 distinct states under the strategy planner (the largest
run, `plant-untagged`, 847,232) and 368,064 under today's. The tool was
TLC 2.19, with `-workers 2`, under `nice -n 19 ionice -c3`.

Every run checks every property:

- the invariants by a probe that names each violation without stopping;
- the action properties (`NoSpam`, `UsesEvidence`, `NoNegligibleRow`,
  `Variant`, `MonotoneEvidence`) by an always-true action constraint;
- `Termination` as liveness, under weak fairness.

### Scale (what TLC did NOT check)

The bounds are:

- 1 to 3 attempts, `Hist` = 3 (D5), up to 3 tranches;
- stop and deadline timers of 2 and 3 ticks; today's window 3, its
  escalation at 1;
- one oracle draw per run: the tranche at which a birthday hits, and hit
  or miss for map, pred and both-random.

The success RATES are not in TLC. They are the quantitative column of
section 3, from the cited arithmetic and measurements. The likelihood
classes are checked only as a FLOOR (`NoNegligibleRow`). The environment
is fixed per run (no network change: gap M-N1).

v6, map, rev and the lan/hair split rest on the cited RFC reasoning. Only
the plain punch's oracle is cross-checked mechanically: 81/81 against
DirectLinkPunch `acb936328`.

### Results per property, strategy planner (110 runs)

| property | result |
|---|---|
| **Total** (`OneTechnique` + `PlanIsCheapest`) | holds in every run. The table agrees with the physics' cheapest sufficient technique above the floor, on every view either side reached. Determinism is by construction. |
| **NoSpam** (`NoSpamStep`, `EscPerAttempt`, `AttemptCost`, `CapsHeld`) | holds. An escalation is one attempt's grant, as in the code (`ESCALATION_SENDS` counts the knocks on predicted ports, the spray and the sockets together): inside it one birthday, which a failed prediction may come before (`misread-hard`) |
| **UsesEvidence** (`UsesEvidenceStep`, `PlanFollowsEvidence`) | holds |
| **NoNegligibleRow** (the floor) | holds, including `bothrandom-mac-reachable`. There the authenticated wire makes the both-random birthday REACHABLE; the strategy never plans it, and today's code does. |
| **DirectWhenPossible** | holds except in **3 evidence-gap runs**: an unclassified sequential EDM against a strict-filtering EIM, in 3 filtering variants. No secondary evidence separates them without the distinct-IP classifier (P1). The former fourth gap (`hard-unclassified-eimrandalloc`) is closed toward a trusted peer by R7b (D4). Toward an untrusted one, R8 by rule (`ambiguous-untrusted`). |
| **NoFalseAbort** | holds, per tranche: a birthday failed at tranche k is not a false abort if only tranche k+1 would hit |
| **Agreement**, **SamePlan** | hold. Both ends compute the same epoch 1 in every run, and samenat-hairpin, the carrier NAT and dual-stack all agree, where today fails. |
| **NoHalt** (`Variant`, `NotStuck`, `Termination`) | holds in every run, including relay loss, datagram loss and three attempts |
| **NoRace** | holds. **`UntaggedPlant`** violates it. |
| **Learning** (`NotRetriedSameWay`, `RetryIsEvidenceFunction`, `StartsWhereItWorked`) | holds, including the tranche ramp (`tranches-hard`: a miss at 64 sockets runs 128, then 256, within the budget; `tranches-hard-budget2` stops at the budget) |
| **NoTokenToStranger**, **StrangerKnowledge**, **NoPathToStranger** | hold, under both wires. **`HijackPlant`** violates the first two; nomination still keeps the path off the stranger. |
| **NoReplay** | holds under the HMAC wire. **FAILS under the raw wire** (`replay-onpath-raw`), for either planner: the property needs the rns-rs wire, not a better planner. |
| **NoRawToCapablePeer** | holds. **`DowngradePlant`** violates it, and NoReplay with it. |
| **FacilitatorKnowledge** and the rest kept from DirectLinkPunch | hold. **`NamedFacilitatorPlant`** violates FacilitatorKnowledge. |
| **AnonymousNeverUpgrades** (R0) | holds (`anon-initiator`, `anon-responder`): an Anonymous-Tier end never probes, never runs a technique, and sends no REQUEST, READY, PLAN, OBS or COMPLETE |
| **ShapedHidesSignals**, **PlanObsToPeerOnly**, **NoLearnedAddressPersisted**, **FacilitatorCarriesNothing** (now covering PLAN and OBS, D7) | hold in every run; `shaped-hard` direct with nothing observable to the relay |

### Today's behaviour (108 runs): the counterexamples

"Real" means confirmed against the code by reading it, on 22 November 2026. Of
these, 1, 4 and 5 are fixed since, and so is the order of arrival in 6. The others
(2, 3, 7, 8) still hold, and a failed attempt is still made again in the same way.

1. **Two pairs on one link (Agreement)**:
   - `samelan-hairpin`: LAN on one side, hairpin on the other. This is
     DirectLinkPunch's samenat-hairpin; real (`std` :1313, `udp` :220).
   - `samecgn-cand`: the same split on a carrier NAT.
   - `v6-both`: v4 on one side, v6 on the other.
2. **Techniques racing (OneTechnique, 67 runs)** and **escalation without
   evidence (NoSpam, 67 runs)**. For example: both random, so both sides
   open sockets and spray (AttemptCost, EscPerAttempt).
3. **Below the floor (NoNegligibleRow, 10 runs)**: today runs the birthday
   against a random or sequential EDM peer, the squared model. With MAC'd
   frames it is even reachable (`bothrandom-mac-reachable` reaches direct),
   but at about 0.01%.
4. **The cheaper technique ignored (UsesEvidence, 60 runs)**:
   - a facilitator's silence ends the session although v6 or a router
     mapping would work; real (`core probe_failed` :461-474);
   - router mapping is never used;
   - reversal is never used.
5. **A partial result suppresses the escalation it calls for (NoFalseAbort
   and DirectWhenPossible)**. A random side that hears without being acked
   never opens its birthday sockets, while the peer sprays into nothing.
   Real (`std` :964, :1170).
6. **Retried the same way (63 runs)**, and **the retry depends on arrival
   order (63 runs)**: the peer's REJECT PUNCH_FAILED, arriving first,
   clears the retry. Real (`node` :1417-1421).
7. **The raw wire.** Two failures:
   - `lan-leak-cgn-raw`: the LAN host-candidate punch sends the token to a
     stranger on our own LAN (NoTokenToStranger). Real (`core
     same_nat_alternates` :106-121: one public IP is taken for one LAN).
   - `replay-onpath-raw`: keepalive replay (NoReplay). Real: keepalives
     carry seq u32::MAX and the raw token (SURVEY.md §8).

   **Both disappear under the HMAC wire** (`lan-leak-cgn-mac`,
   `replay-onpath-mac`: no violation).

8. **No Anonymous-Tier rule.** Today's code upgrades an anonymous end
   (`anon-initiator`, `anon-responder` reach direct). The host would have
   to set the policy to reject; leviculum itself has no such rule.

Where today does better: `bothrandom-mac-reachable`, where it reaches
direct only by drawing a negligible outcome. The other former case,
`hard-unclassified-eimrandalloc`, is now matched by R7b toward a trusted
peer: one symmetric birthday, as D4 decided.

### What the design fixed on the way (the model's own findings)

- The **two-sided stop** (section 5). Without it the controller re-planned
  on its own silence while the peer's partial was in flight, and either
  sprayed a hopeless pair or gave up on a predictable one.
- The **open-EDM reuse race**, found by the cross-check (section 7).
- **Initiator as controller** with a shared epoch 1: SamePlan holds.
- A DirectLinkPunch **ack artifact** (EVIDENCE.md), reported to its owner.

### Model choices (Strategy.tla)

- **S-M1, timers.** A timer does not run while a datagram it waits for is
  in flight (unless NetLossy), while a signal of this attempt is in flight
  (unless RelayLossy), or while the peer is still producing its verdict or
  plan. This is DirectLinkPunch's M1 and M3.
- **S-M2, skew.** Both ends run one epoch's timers in step (`SkewOK`;
  DirectLinkPunch MaxSkew 0).
- **S-M3, the mechanism as an oracle**, checked for plain.
- **S-M4, the relay is a set**: always reordered, lost only with
  RelayLossy.
- **S-M5, facts carry no addresses.** The profile is constant per run.
- **S-M6, the wire is a constant per run.** Negotiation failure modes
  (HELLO timeout, a stripped HELLO) are not modelled. Signals ride the
  encrypted link, so a third party cannot strip them.

## 11. Decisions

The decisions below were recorded on 2026-11-22. "Team lead" means the
team lead, acting for Eric, unless marked otherwise.

| # | decision | by | in the model |
|---|---|---|---|
| D1 | **The controller is the INITIATOR**: one controller for the plan and the pair (RFC 8445 controlling agent; built: [nomination.md](nomination.md)). Epoch 1 is computed by both ends, so the round trip is not paid (section 1). | team lead | `Ctl == ini`; `SamePlan` |
| D2 | **The hairpin is allowed in R3**, only with no LAN or carrier candidates, or after R1 failed | team lead | R3 |
| D3 | **Both EDM, filtering unknown: one plain round, bounded by `Stop`, then R8** | team lead | R4 / R8 |
| D4 | **Ambiguous own evidence: toward a TRUSTED peer only, one symmetric birthday within the budget, then Learning; never untrusted.** It is the costliest row, and the first to replace once a distinct-IP observer exists | team lead | R7b `bdaySym`; `ambiguous-trusted` / `ambiguous-untrusted` |
| D5 | **H = 3 attempts, per (peer, network epoch), in memory only** | team lead | `Hist = 3` |
| D6 | **An old (raw-wire, no-strategy) peer keeps today's flow, pair split included; the strategy node cannot refuse, but logs the class** | team lead | the `today` planner is that flow |
| D7 | **PLAN and OBS are within CC 5.4.6, with no padding required**. Conditions: shaped links carry them inside the shape; the address and facilitator properties cover them; OBS goes to the peer only. Plus **R0**: the Anonymous Tier never upgrades | **the Constitution** (CC 5.4.6, CC 1.13.3.1), via the team lead | `Shaped`, `ShapedHidesSignals`, `PlanObsToPeerOnly`, `NoLearnedAddressPersisted`, `AnonymousNeverUpgrades` |
| D8 | **Caps of 256 sockets / 1,750 knocks for both evidence kinds, ramped in tranches of 64 → 128 → 256; no 32-socket fallback; `Stop` floor 600 ms and 2x RTT; the likelihood floor at "negligible"** | Eric (caps); team lead | `Tranches`, `Likely`, `NoNegligibleRow` |
| D9 | **PCP PEER stays a candidate row**, to build with session-socket port mapping on leviculum's 0.35 line; not in the first conformance pass | team lead | not in `Row` |
| D10 | **Both NATCracker disagreements stay candidate rows**, not built until a live witness exists; the planner must not select them | team lead | not in `Row` (R6b excludes both-APDF; R6c is absent) |

### D10: what a live witness needs

**seq-APDF × seq-APDF.** NATCracker Thm 5.8.1 calls it traversable by
interleaved prediction (PRC-PRC). DirectLinkPunch says relayed, even with
MAC'd frames. A witness needs:

1. **Two NATs, both endpoint-dependent with SEQUENTIAL port assignment**
   (RFC 4787 §4.2.1; a measured steady step, P1b) and
   address-and-port-dependent filtering (RFC 4787 §5).
   - Each must be verified by RFC 5780 §4.3 (mapping) and §4.4 (filtering)
     tests from two observers at distinct IPs.
   - Linux netfilter's default MASQUERADE PRESERVES ports. That is not this
     class, so the NAT must be found in the field (Keller 2022's
     "progressing" mobile carriers are candidates) or emulated. The natlab
     namespaces on main (`natlab-nat-type.yml`) are the place to emulate one.
2. **Little other traffic through either NAT during the attempt**, so the
   step holds between the measurement and the punch (NATCracker §5.7.1
   "port scanning" caveat). Then a run with background traffic, to measure
   the loss.
3. **The authenticated wire on both ends**: MAC'd frames to predicted
   ports.
4. **What to record**:
   - per attempt, success, and the time from READY to the first heard;
   - which predicted offset (1..16) hit on each side;
   - the steps measured before and after.

   At least 30 attempts, to tell "never" (DirectLinkPunch) from "sometimes"
   (NATCracker reports PRC-PRC success "drops significantly", no number).
5. **The verdict decides**:
   - Works: R6b drops its "not both strict" condition, with the measured
     rate as its likelihood.
   - Never works: the both-APDF exclusion stands, citing the run.

**seq-ADF × rand-ADF (R6c).** NATCracker Thm 5.7.1 calls it traversable by
single-side prediction. Keller 2022 measured 14–17.5% for random ×
progressing. A witness needs:

- a sequential-EDM NAT with address-dependent filtering, against a
  random-EDM NAT with address-dependent filtering;
- the same recording as above.

### What the planner must not select

No plan can select R5b (PCP PEER) or R6c: neither is a technique in the
model (`Techs`). R6b with both sides filtering strictly is excluded by
R6b's own precondition, and that exclusion IS checked: `PlanIsCheapest` and
NoSpam hold on every view in every run.

An explicit "unproven" class can replace their absence once they are
added: a fifth likelihood class below the floor, so `NoNegligibleRow` keeps
them out until a witness moves them.

## 12. Situation → technique, against the literature (2026-12-08)

This section compares what SHIPS with what the design above calls for
(sections 2–3) and with the best technique the literature or a shipping
system offers. Literature and system facts are from the 2026-12-08 update
of SURVEY.md (§9) and REFERENCES.md (§3). The ranked gaps are in
GAP_REVIEW.md, "Ranked gaps, 2026-12-08".

> **Since then, at 0.36.0+ciris.3:** the same network goes first, then IPv6, then
> the public address (T1, T3). A silent facilitator ends no attempt where IPv6 or an
> opened port is left (T4). An end that can be reached is dialled (T5). The router can
> be asked for the punch's own port, off by default (T6). Observers at other IPs and
> the NAT-type probe decide the class (T9, T18). A filtering test exists and serves
> reversal only. Pooling is seen and reported, not acted on (T13). A probe that is
> answered late still measures the allocation (T18). The host can set the keepalive
> (T16). The rest of the tables still holds.

### 12.1 What "shipped" means here

"Shipped" means it is in tag `v0.34.0+ciris.5` (commit `1af9a23`), the tag
CIRISEdge pins (edge `Cargo.toml` :85-86). File:line references are at
`1af9a23`. Abbreviations:

- `std` is `leviculum-std/src/direct_link.rs`;
- `core` is `leviculum-core/src/direct_link/session.rs`;
- `wire` is `leviculum-core/src/direct_link/wire.rs`;
- `node` is `leviculum-core/src/node/direct_link.rs`;
- `udp` is `leviculum-std/src/interfaces/direct_udp.rs`;
- `edge` is CIRISEdge `src/mesh/direct.rs` at the edge head that pins
  `1af9a23`.

**The planner of sections 1–11 is NOT shipped.** None of `Row`, PLAN, OBS,
epochs, the two-sided stop, per-peer history or R0 is in `1af9a23`. What
ships is the ciris.4/ciris.5 punch:

- every target is punched at once;
- after 1.0–1.5 s of silence it escalates on its own evidence: predicted
  ports, the spray and birthday tranches (`std` :1139-1156);
- the two-sided commit;
- initiator nomination (`wire` :849, :901-919; `std` :1543).

Port mapping (#101) and NAT typing from two distinct peers (#100) are on
the 0.35 line (`v0.35.0+ciris.2`), not on the line edge pins.

### 12.2 The table

Expected success uses the classes of section 3: certain ≥ 95%, high
50–95%, low 1–50%, negligible < 1%.

| # | situation | our technique as shipped | shipped? (`1af9a23`) | best known technique, source | expected success (ours / best) | gap |
|---|---|---|---|---|---|---|
| T0 | either end is Anonymous-Tier | none in leviculum; edge never proposes for an anonymous end and gates every answer on consent (edge rule D1, `may_go_direct`: an accepted contact since edge 47.2.2) | edge only. leviculum has no R0 rule (section 10, item 8) | none: no surveyed system has an anonymity tier | — | R0 inside leviculum (defence in depth); low priority while edge's gate holds |
| T1 | one LAN (same public IP, private host candidates) | tokened punches to the peer's v4 host candidates when the public IPs are equal; the hairpin (target 0) races beside them | yes: `core` :134-149; `std` :2736-2767, :2720-2728 | ICE host candidates first (RFC 8445 §5.1.2); host addresses from every interface, mDNS-hidden (pion, libwebrtc); HyperDHT LAN prefix match | certain / certain | only the default-route interface is offered (`std` :2747); the hairpin still races (D2 not shipped); host addresses are sent in clear to the peer (no mDNS hiding, which is within CC 5.4.6 to a consented peer) |
| T2 | same carrier NAT, different home LANs, or both directly on CGN shared addresses | the same rule: equal public IP means "same NAT", so each punches the other's HOME LAN address | partly. Correct only when the CGN-side address is the host's own interface (a phone on cellular); wrong for two homes behind one CGN | carrier-side (RFC 6598) candidates. No surveyed system offers them (still true 2026-12-08); RFC 6888 REQ-9 says a CGN MUST hairpin, so the hairpin is the literature's answer | high when the interface is on the CGN, else the hairpin's luck / high (hairpin on a compliant CGN) | queued follow-up "CGNAT shared-range host candidates": NOT shipped. Tokened frames still go onto our own LAN for the two-homes case (`lan-leak-cgn-raw`) |
| T3 | both have a global IPv6 address | v6 host candidate raced beside v4 on a dual-stack socket; nomination picks one pair | yes: `core` :140-146, :174; `std` :2696-2716, :2755-2764; agreement via nomination (`std` :5016 test) | ICE pairs v6 first (RFC 8445 §5.1.2; RFC 8305 prefer v6); a residential-IPv6 scan found 14.9 M reachable in-home addresses and many gateways with the firewall off (arXiv 2509.04792) | high, unmeasured by us / high | v6-first or v6-exclusive (R2) not shipped; only the default-route v6 address |
| T4 | the v4 facilitator is silent (v6-only or NAT64 network, UDP to the facilitator blocked) | the session ends at once: no punch, even with v6 or a mapping available | yes, and that is the gap: `core` :586-598 (`probe_failed`) | ICE goes on with the candidates it has (RFC 8445 §5.1.1); iroh and Tailscale punch v6 independently | 0 / high on v6 | the design's S14 rule ("only rows that need a reflexive address drop out") is not shipped |
| T5 | one side reachable (no NAT, EIM with EIF, or a router mapping) | treated as a plain punch: both send at once | no `rev` (R3b) | connection reversal (RFC 5128 §3.2; Nebula punch_back; BEP 55). The IMC'26 DCUtR study recommends UPnP/PMP so reversal works | certain either way, since a plain punch also opens | none in success; reversal only saves the other side's punch traffic |
| T6 | the home router answers PCP / NAT-PMP / UPnP-IGD | none on the session socket; #101 maps only listeners and the facilitator port, and only on the 0.35 line | no `map` (R5); no local-port guess (P16) | map the punch socket and advertise it (Tailscale, iroh, NetBird, libtorrent all ship UPnP/PMP/PCP; Tailscale 2026 fixed "UPnP long-lived mappings including hard NAT" and added a portmapper availability census). PCP PEER (RFC 6887 §12): shipped by nobody (NetBird's go-nat defines the opcode but does not use it) | high, assumed / high | the largest cheap gap for home EDM routers (GAP_REVIEW G1) |
| T7 | both EIM, apart, any filtering | plain simultaneous punch, 100 ms pacing, peer-reflexive learning, RTT/2 start | yes: `std` :386, :424, :1599; `node` :1609-1615 (start at RTT/2, capped 1.5 s at :75) | the same everywhere (ICE, DCUtR, Tailscale, iroh). ProbeLab 2026: port-restricted cone 82.9% (3,042/3,669) | certain in our live runs (EIM pairs 100%); field: high | none in technique. the IMC'26 DCUtR study suggests adding each side's RTT to its own NAT to the wait; kozuka-00 waits one SRTT |
| T8 | EIM against an EDM with open filtering (EIF/ADF) | plain; the open-EDM reuse race usually wins it | yes (plain) | plain (RFC 4787 §5; NATCracker SHP) | high / high | none |
| T9 | EIM (strict filtering) against a sequential EDM | knocks to the EDM side's 16 predicted ports after 1.5 s of silence | yes: `std` :1925-1963, :2084-2104, :1139; `core` :155-170 | port prediction (RFC 5128 §3.5; NATCracker PRC). **No surveyed system ships it** (ZeroTier removed it after 1.2.x). Keller 2022 measured cone ↔ progressing at about 93% | high (93%, see 12.5) / the same | prediction starts only after 1.5 s of silence (R6 says from tick 0); the step's freshness across the relay round is unbounded; the second observer at the facilitator's IP cannot see address-dependent mapping |
| T10 | both sequential EDM | each side knocks the other's predictions (raw wire) | partly: knocks only; no interleaved authenticated punch (R6b needs the HMAC wire) | NATCracker interleaved PRC-PRC; Keller 2022 progressing ↔ progressing 76–78% | low per the model / high per Keller | R6b not shipped (HMAC wire, leviculum#112). Keller's number disagrees with our "low" class (12.5) |
| T11 | EIM against a random EDM, paired pooling, full port range | birthday: the random side opens 64 sockets at +1.0 s (two observers) or +1.5 s (own evidence), +64 every 500 ms to 256, each punching every 500 ms; the easy side sends 1,750 knocks at 320/s from +1.5 s; first hit wins | yes: `std` :1150-1156, :1866-1892, :1471-1539, :1089, :1895-1897; caps `wire` :58-73 | the same design as HyperDHT, the only other shipping birthday (256 sockets, 1,750 probes, TTL-5 priming; unchanged at `9e0a529`, 2026-12-02). Tailscale, iroh, libp2p, NetBird: none; they relay | about 99.8% with the shipped ramp, 99.9% at the full set (12.5) / the same | no low-TTL priming (HyperDHT TTL 5; ZeroTier TTL 2; recommended by the IMC'26 study); tranches open within ONE attempt, not one per attempt as in section 2 |
| T12 | the same, behind a CGN with port blocks or a per-subscriber quota | the same spray over 1024–65535; the ramp stops at the first failed bind (`std` :1886-1889) | partly: the quota stop ships; block targeting does not | spray inside the block. Knocks needed for 99% inside a 1K block: 17 at 256 sockets, 72 at 64 (12.5). RFC 7768 and RFC 7422 prescribe random choice INSIDE the block. Vendor PBA defaults are 128-port blocks (Juniper NGS, Fortinet); Cisco's default limit is 100 ports per subscriber (not verified) | ≥ 93% at a 100-port quota (N ≈ 100) / about 100% inside a known block | no block learning (P12, S9, S10): the birthday sockets never learn their own mapped ports |
| T13 | the same, with arbitrary IP pooling (21% of CGNs, Richter 2016) | the spray targets only the advertised IP | no | learn each birthday socket's public IP (a probe from a few sockets), then spray the IPs actually used | about N/k effective sockets for k pool IPs, e.g. 82% at k = 4 / near the paired case | pooling is not detected (`std` targets the advertised IP); the model has no pooling constant |
| T14 | both random EDM, or both EDM with strict filtering | today both sides escalate on their own evidence and can both spray (the "below the floor" runs, section 10 item 3) | yes, and that is wrong per R8 | no direct path: relay (HyperDHT, Tailscale, NATCracker §5.8.3). The both-hard birthday is 0.01% at 256 x 1,750 | 0.01% / 0.01% | R8 not shipped. The waste is bounded by the budgets (`std` :692-728). Unpunchable pairs go to #1024 (open) |
| T15 | UDP blocked | none | — | relay (TURN RFC 8656; DERP; MASQUE connect-udp-listen, in the RFC Editor queue) | 0 / 0 direct | out of scope; the link stays relayed |
| T16 | an established path: NAT idle timeout | acked probe every 5 s, dead after 15 s, with commit peers; 15 s / 120 s with rns-rs peers | yes: `udp` :47-57. The host-set keepalive (#99) is on 0.34.1/0.35 only | measure the lifetime and set the keepalive from it (RFC 5780 §4.6; Tailscale ProbeUDPLifetime cliffs at 10/30/60 s, gated by control). Floors: RFC 8445 Tr ≥ 15 s; RFC 8085 15 s; RFC 9308 assumes 30 s | survives every measured timeout (the lowest are 10 s at a CGN, Richter 2016; 30 s at home gateways, ITC 36 2025; 30 s unreplied in Linux conntrack) / the same | 5 s is three times the ICE floor and keeps a cellular radio awake (leviculum#99). No lifetime measurement (S17) |
| T17 | an established path: NAT rebinding or a network change | path dead after 15 s, back to the relay, edge re-proposes after its backoff (60 s base; 1 h after `PunchFailed`) | yes: `udp` :57; `edge` :192-195 | accept a token-proven new source (roaming; RFC 9000 §9 migration); re-punch on a network change (iroh 0.98 restored it; Tailscale re-STUNs on link change) | relayed for at least the backoff / direct again in seconds | roaming and network-change detection not shipped (model gap M-N1) |
| T18 | the NAT is not classified (no second observer answers, or the probe took over 3 s) | own evidence: random steps plus 1.5 s of silence means birthday sockets; a probe over 3 s measures no steps, so there is no fallback at all | yes: `std` :2028-2058; the late-probe limit is in the ciris.5 CHANGELOG ("Known limits"). The dial+1 observer (edge 45.3.0) answers only once the bridge publishes the UDP port | two observers at distinct IPs (RFC 5780 §4.3; libp2p AutoNAT v2; #100 on 0.35) | the fallback works for one random side; ADM and pooling are invisible / classified | dial+1 shares the facilitator's IP, so it cannot see address-dependent mapping. A slow cellular probe loses the spray entirely |

### 12.3 Designed but not shipped (design → `1af9a23`)

| design element (sections) | at `1af9a23` |
|---|---|
| `Row` R0–R8, PLAN, OBS, epochs, SamePlan (1–3) | absent. Every target is punched at once and escalated on silence |
| R0 Anonymous Tier inside leviculum | absent. Edge enforces it at the host |
| R2 v6 alone | absent. v6 races v4; nomination keeps the pair consistent |
| R3 hairpin only after R1 | absent. The hairpin is always target 0 |
| R3b connection reversal | absent |
| R5 map the session socket; P16 local-port guess | absent. #101 exists on 0.35 for listeners only |
| R6 prediction from tick 0 | partial. It starts after 1.5 s of silence |
| R6b authenticated interleaved prediction | absent. Needs the HMAC wire |
| R7 one tranche per attempt (64 → 128 → 256 over 3 attempts) | different. All four tranches open within one attempt (+1.0 to +2.5 s), up to 256 |
| R7 per-socket refresh | shipped. Every 500 ms (`std` :1156) |
| R7 low-TTL priming (S18) | absent |
| R7 port-block targeting (P12) | absent |
| R7b gated symmetric birthday; R8 no punch | absent. Both random still escalate when the trust gate allows |
| Two-sided stop; history and learning (5, 8) | partial. The two-sided commit (#89) ships; there is no per-peer history, and retries are a fixed backoff (`node` :52; edge 1 h) |
| Nomination (6) | shipped (initiator nominates with a secret) |
| HMAC wire, HELLO (9) | absent (leviculum#112). The raw-token wire remains |
| P3 filtering test, P4 hairpin test, S17 lifetime, S8 ICMP | absent |
| P1 distinct-IP classification driving the punch | absent on 0.34. 0.35's #100 is telemetry only |

### 12.4 The queued follow-ups (2026-11-22), as of `1af9a23` and edge 47.2.2

| follow-up | status |
|---|---|
| direct-link keepalive against about 30 s NAT idle timeouts | **Already below 30 s on the LTS**: 5 s acked, or 15 s toward rns-rs peers (`udp` :47-57). The host-set interval (#99) is only on 0.34.1/0.35. Lifetime measurement is NOT shipped. The open problem is now the other direction: 5 s is battery cost (leviculum#99), not too slow |
| RFC 5780 filtering classification | NOT shipped |
| DCUtR-style RTT/2 synchronised start | shipped: the responder starts at relay RTT/2, capped at 1.5 s (`node` :1609-1615, :75). It predates 11-22. The refinements in the literature (own-NAT RTT, one SRTT) are not adopted |
| CGNAT shared-range host candidates for same-carrier peers | NOT shipped (`core` :134-149 keys on equal public IPs only) |
| multi-reflector striping for unpunchable pairs (CIRISEdge#1024) | NOT shipped; the issue is open |
| the canonical's dial+1 second observer | shipped in edge 45.3.0 (probes the bundle's serve host at dial port + 1). leviculum ciris.5 fixed the silent-observer case (only an observer that ANSWERS ends the fallback). Whether the bridge publishes the UDP port and the firewall allows it is an operations step that cannot be checked from the repositories. It shares the facilitator's IP, so it detects port-dependent mapping only |

### 12.5 Numbers re-checked against newer evidence

- **256 x 1,750 → 99.9%.** The arithmetic is right: 1−(1−256/64,512)^1,750
  = 99.905%, and 99.914% without replacement. Two corrections:
  - The shipped ramp lowers it slightly. Knocks start at +1.5 s, while
    sockets reach 256 only at +2.5 s, giving about 99.8%.
  - The 99.9% holds only under three conditions: paired pooling, a full
    allocation range, and all 256 mappings actually made. Under a
    per-subscriber quota of about 100 ports, N ≈ 100 gives about 93%.
    Under arbitrary pooling over k IPs, N/k: k = 4 gives 82%.
    Non-uniform allocation (Keller 2022: random carriers use half the
    range and cluster at +1/+2) does NOT lower the uniform spray's odds.
    Our N ports are still N of the 64,512 sprayed.
- **"85% at 128".** That was 128 x 960, the pre-ciris.4 configuration. It
  and GAP_REVIEW's "38% in production (32-socket fallback)" are stale:
  ciris.4 made the caps 256 / 1,750 on both kinds of evidence. 64 x 1,750
  = 82.4% and 128 x 1,750 = 96.9% stand.
- **Both hard: "0.003% at 256 x 1,750"** was wrong: 1−exp(−448,000/65,536²)
  = 0.0104%. 0.003% is 128 x 960. Still negligible, so the floor and R8
  stand. Corrected above, in `natcracker_compare.py`, in `natcracker.md` and in
  the comment of `Strategy.tla`.
- **R4 "82% (Ford 2005)"** is the share of NATs that support UDP punching
  (310 of 380), not a pair success rate. For pair rates, the IMC'26 study
  gives 70% ± 7.1%, but:
  - it is conditional on a relay reservation and address discovery (about
    29% of attempts fail before that);
  - its data is from December 2022.

  ProbeLab 2026, the newest per-class field data, gives:
  - port-restricted cone 82.9%;
  - APDF with unresolved mapping 37.0%;
  - symmetric 39.7%;
  - weighted over the classes it probed, about 59%.
- **R6 "76–78% (Keller 2022)"** is Keller's PROGRESSING ↔ PROGRESSING
  figure. One sequential side against a cone (R6's case) measured about
  93%. So R6 is understated, though still "high".
- **R6b "low" (NATCracker: PRC-PRC "drops significantly")** disagrees with
  Keller's 76–78% for progressing ↔ progressing on German mobile carriers.
  Those carriers' filtering class was not measured, so this is evidence
  for D10's witness, not a verdict. Moving R6b to "high" changes `Likely`
  in `Strategy.tla`, so the model changes first (CONFORMANCE.md).
- **R7 "Keller: random with 3,000 ports 73–83%"** had the roles reversed:
  the random side opened 3,000 ports against 30 probes. It is not a
  measurement of our configuration.
- **Timeouts.** Richter 2016's 10–200 s (74% ≤ 1 min; cellular median
  65 s, non-cellular 35 s) stands, and no newer CGN measurement exists. A
  2025 home-gateway study (ITC 36) measured a low end of 30 s, below
  RFC 4787's 120 s. Linux conntrack keeps an unreplied UDP entry 30 s. Our
  500 ms birthday refresh and 5 s / 15 s keepalives are inside all of
  these.
- **EDM prevalence.** The IMC'26 study derives 19.6% mixed pairs and 1.2%
  both-EDM pairs from a 2011 Tribler figure of 11% EDM. ProbeLab 2026
  confirmed symmetric for 3.9% of the peers it classified, but left 42.5%
  with mapping unresolved. Neither is a measured pair-class distribution;
  ours (P9 priors) has none either.
