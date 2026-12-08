------------------------- MODULE DirectPathMobility -------------------------
(***************************************************************************)
(* Gap 4 (GAP_REVIEW.md G4, STRATEGY.md T17, model gap M-N1): an          *)
(* ESTABLISHED direct path, and what happens to it when one end's NAT      *)
(* rebinds or its network changes.                                         *)
(*                                                                         *)
(* DirectLinkPunch.tla stops at DirectPathUp and abstracts everything      *)
(* after it into one constant (KeepaliveOK) and one action (FallBack).    *)
(* This module is that missing phase of the mechanism: the two session    *)
(* sockets, their NATs, the keepalives, and the gap-4 rules:               *)
(*                                                                         *)
(*   Roam     accept a new source for the established path only once it   *)
(*            is PROVEN: an authenticated, fresh frame from it starts a    *)
(*            challenge (RFC 9000 9.3 path validation; RFC 7675 consent), *)
(*            and only an authenticated, fresh response that echoes the   *)
(*            challenge moves the path. Only on the authenticated wire     *)
(*            (rns-rs >= 0.14 HMAC frames: Wire = "mac", the parameter    *)
(*            Strategy.tla already has).                                  *)
(*   RePunch  when the path goes down after it worked (a silent rebinding *)
(*            or the host's network-change signal), end it on both sides  *)
(*            over the relay at once and propose again, instead of        *)
(*            waiting out each side's silence timer and the host backoff. *)
(*                                                                         *)
(* The attacker (OnPath) sees every datagram on the path. It may replay   *)
(* what it captured, from any source address, and rewrite the source of a *)
(* datagram in flight (which is exactly what a NAT rebinding looks like). *)
(* It may NOT relay a challenge to the real peer and back (the on-path    *)
(* relay of RFC 9000 21.1.3.3, which no validation can stop and which     *)
(* gains it nothing it does not already have). On the raw wire it also    *)
(* holds the token, so it can forge any frame.                            *)
(*                                                                         *)
(* A moves; B stays. A's NAT behaviour is kept across the move (the       *)
(* environment change itself is Strategy.tla's NetChange).                *)
(***************************************************************************)
EXTENDS Integers, FiniteSets, TLC

CONSTANTS
    MapA, MapB,          \* "EIM" | "EDM": a new destination gets a new port (RFC 4787 4.1)
    FiltA, FiltB,        \* "EIF" | "ADF" | "APDF" (RFC 4787 5)
    HelloA, HelloB,      \* the side speaks the HMAC wire (Strategy.tla HelloA/B)
    Move,                \* "none" | "rebind" (A's mapping moves to a new port, A is
                         \* not told) | "netchange" (A's public IP changes, A's host
                         \* is told: a new interface or default route)
    Roam,                \* GAP-4 RULE (a)
    RePunch,             \* GAP-4 RULE (b)
    OnPath,              \* the attacker above
    RoamRawPlant,        \* PLANT: roam on the raw-token wire too
    NoValidationPlant,   \* PLANT: move the path on the first authentic frame,
                         \* without a challenge (RFC 9000 9.3 omitted)
    MaxPort,             \* ports a NAT may hand out (the model's bound)
    EveBudget            \* datagrams the attacker may inject or rewrite (the bound)

Sides == {"A", "B"}
Other(s) == IF s = "A" THEN "B" ELSE "A"
MapOf(s) == IF s = "A" THEN MapA ELSE MapB
FiltOf(s) == IF s = "A" THEN FiltA ELSE FiltB
\* The wire in use (Strategy.tla's Wire): HMAC frames with a fresh nonce and
\* a counter when both showed HELLO, else the raw-token frames.
Wire == IF HelloA /\ HelloB THEN "mac" ELSE "raw"
AddrE == <<"E", 1>>                  \* the attacker's own address
AddrV == <<"V", 1>>                  \* a third party (a victim to redirect at)
Strangers == {AddrE, AddrV}
None == <<"none", 0>>
Kinds == {"KA", "CH", "CR"}          \* keepalive, challenge, challenge response

VARIABLES
    nat,        \* per side: mappings <<destination, external address>> of its
                \* one session socket
    ip,         \* per side: its current public IP
    nextP,      \* per side: the next port its NAT hands out
    path,       \* per side: the peer address it sends to (the interface's peer)
    ph,         \* per side: "direct" | "validating" | "relayed" | "repunch"
    cand,       \* per side: the source being validated
    net,        \* datagrams in flight
    eve,        \* datagrams the attacker captured
    moved,      \* A's move happened
    told,       \* A's host signalled a network change
    fooled,     \* per side: its liveness was refreshed by a frame the peer did not send now
    strangerSaw,\* what genuine sides sent to a stranger: "tokened" | "mac"
    everExt,    \* per side: every external address its NAT ever held
    roamed,     \* per side: it moved its path at least once
    persisted,  \* learned addresses written to any record (CC 2.6.8): none
    eveUsed,    \* attacker actions taken
    failed      \* per side: sources whose validation failed; never challenged
                \* again (RFC 9000 9.3 limits validations; found by TLC: with
                \* EDM on both sides the response leaves from a third mapping,
                \* the challenge repeats forever, and the path never goes down)

vars == <<nat, ip, nextP, path, ph, cand, net, eve, moved, told, fooled,
          strangerSaw, everExt, roamed, persisted, eveUsed, failed>>

-----------------------------------------------------------------------------
(* NAT (RFC 4787): mapping and filtering, as DirectLinkPunch.              *)
ExtOf(s) == {m[2] : m \in nat[s]}
\* The external address s's socket uses toward d: the existing mapping; else
\* EIM reuses its one external address; else a new port (none past MaxPort).
ExtFor(s, d) ==
    IF \E m \in nat[s] : m[1] = d THEN (CHOOSE m \in nat[s] : m[1] = d)[2]
    ELSE IF MapOf(s) = "EIM" /\ nat[s] /= {} THEN (CHOOSE m \in nat[s] : TRUE)[2]
    ELSE IF nextP[s] <= MaxPort THEN <<ip[s], nextP[s]>>
    ELSE None
\* RFC 4787 5: filtering judged against the destinations the mapping at the
\* arrival address was made toward.
Admit(s, src, dst) ==
    LET ms == {m \in nat[s] : m[2] = dst} IN
    /\ ms /= {}
    /\ CASE FiltOf(s) = "EIF"  -> TRUE
         [] FiltOf(s) = "ADF"  -> \E m \in ms : m[1][1] = src[1]
         [] FiltOf(s) = "APDF" -> \E m \in ms : m[1] = src
\* The side a datagram reaches (its NAT holds the destination address).
Recv(d) == {s \in Sides : d.dst \in ExtOf(s)}

\* Sending from s to dst: maps if needed; the attacker captures it; a
\* tokened or MAC'd frame to a stranger is recorded.
Dgram(src, dst, k, f) == [src |-> src, dst |-> dst, k |-> k, f |-> f, fresh |-> TRUE]
SendTo(s, dst, k, f) ==
    LET e == ExtFor(s, dst)
        d == Dgram(e, dst, k, f)
    IN
    /\ e /= None
    /\ nat' = [nat EXCEPT ![s] = @ \cup {<<dst, e>>}]
    /\ nextP' = [nextP EXCEPT ![s] = IF e[2] = @ THEN @ + 1 ELSE @]
    /\ everExt' = [everExt EXCEPT ![s] = @ \cup {e}]
    /\ net' = net \cup {d}
    /\ eve' = IF OnPath THEN eve \cup {d} ELSE eve
    /\ strangerSaw' = IF dst \in Strangers
                      THEN strangerSaw \cup {IF Wire = "raw" THEN "tokened" ELSE "mac"}
                      ELSE strangerSaw

-----------------------------------------------------------------------------
Init ==
    /\ nat = [s \in Sides |-> {<<<<Other(s), 1>>, <<s, 1>>>>}]
    /\ ip = [s \in Sides |-> s]
    /\ nextP = [s \in Sides |-> 2]
    /\ path = [s \in Sides |-> <<Other(s), 1>>]
    /\ ph = [s \in Sides |-> "direct"]
    /\ cand = [s \in Sides |-> None]
    /\ net = {}
    /\ eve = {}
    /\ moved = FALSE
    /\ told = FALSE
    /\ fooled = [s \in Sides |-> FALSE]
    /\ strangerSaw = {}
    /\ everExt = [s \in Sides |-> {<<s, 1>>}]
    /\ roamed = [s \in Sides |-> FALSE]
    /\ persisted = {}
    /\ eveUsed = 0
    /\ failed = [s \in Sides |-> {}]

Live(s) == ph[s] \in {"direct", "validating"}
\* Sent by A or B (not injected or rewritten by the attacker).
Genuine(d) == d.fresh /\ d.src[1] \notin {"E", "V"}

\* A keepalive on the established path (RNSK on the HMAC wire; the raw
\* frame today: udp :47-57).
\* Model choice M1 (as DirectLinkPunch): the network is faster than the
\* keepalive timer (5 s / 15 s against a round trip), so no keepalive is
\* sent while a genuine datagram is still on its way.
KeepAlive(s) ==
    /\ Live(s)
    /\ ~\E d \in net : Genuine(d)
    /\ SendTo(s, path[s], "KA", None)
    /\ UNCHANGED <<ip, path, ph, cand, moved, told, fooled, roamed, persisted, eveUsed, failed>>

\* What a receiver may believe of a frame. On the HMAC wire it verifies and
\* rejects a replay (the counter / nonce window); on the raw wire a captured
\* or forged frame is indistinguishable from the peer's.
Authentic(d) == Wire = "raw" \/ d.fresh
RoamAllowed == Roam /\ (Wire = "mac" \/ RoamRawPlant)

(* Delivery. KA from the path refreshes liveness; KA from a new source     *)
(* starts a validation (Roam) or is dropped (today: udp :220); a CH is     *)
(* answered from the socket it reached; a CR that echoes the challenge     *)
(* from the candidate moves the path.                                      *)
Deliver(d) ==
    /\ d \in net
    /\ LET rs == Recv(d) IN
       IF rs = {} \/ ~Admit(CHOOSE x \in rs : TRUE, d.src, d.dst)
          \/ ~Live(CHOOSE x \in rs : TRUE) \/ ~Authentic(d)
       THEN \* to no one, filtered, to an ended side, or a rejected replay
            /\ net' = net \ {d}
            /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told, fooled,
                           strangerSaw, everExt, roamed, persisted, eveUsed, failed>>
       ELSE LET r == CHOOSE x \in rs : TRUE IN
       CASE d.k = "KA" /\ d.src = path[r] ->
              /\ net' = net \ {d}
              /\ fooled' = [fooled EXCEPT ![r] = @ \/ ~d.fresh]
              /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told,
                             strangerSaw, everExt, roamed, persisted, eveUsed, failed>>
         [] d.k = "KA" /\ RoamAllowed /\ ph[r] = "direct" /\ d.src \notin failed[r]
            /\ NoValidationPlant ->
              /\ net' = net \ {d}
              /\ path' = [path EXCEPT ![r] = d.src]
              /\ roamed' = [roamed EXCEPT ![r] = TRUE]
              /\ UNCHANGED <<nat, ip, nextP, ph, cand, eve, moved, told, fooled,
                             strangerSaw, everExt, persisted, eveUsed, failed>>
         [] d.k = "KA" /\ RoamAllowed /\ ph[r] = "direct" /\ d.src \notin failed[r] ->
              \* start validating: one challenge to the new source, from the
              \* path's socket (which maps toward it), keep the old path
              LET e == ExtFor(r, d.src)
                  ch == Dgram(e, d.src, "CH", d.src)
              IN
              /\ e /= None
              /\ ph' = [ph EXCEPT ![r] = "validating"]
              /\ cand' = [cand EXCEPT ![r] = d.src]
              /\ nat' = [nat EXCEPT ![r] = @ \cup {<<d.src, e>>}]
              /\ nextP' = [nextP EXCEPT ![r] = IF e[2] = @ THEN @ + 1 ELSE @]
              /\ everExt' = [everExt EXCEPT ![r] = @ \cup {e}]
              /\ net' = (net \ {d}) \cup {ch}
              /\ eve' = IF OnPath THEN eve \cup {ch} ELSE eve
              /\ strangerSaw' = IF d.src \in Strangers
                                THEN strangerSaw \cup {IF Wire = "raw" THEN "tokened" ELSE "mac"}
                                ELSE strangerSaw
              /\ UNCHANGED <<ip, path, moved, told, fooled, roamed, persisted, eveUsed, failed>>
         [] d.k = "CH" ->
              \* answer from the socket the challenge reached, echoing it
              LET e == ExtFor(r, d.src)
                  cr == Dgram(e, d.src, "CR", d.f)
              IN
              IF e = None
              THEN /\ net' = net \ {d}
                   /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told,
                                  fooled, strangerSaw, everExt, roamed, persisted, eveUsed, failed>>
              ELSE
              /\ nat' = [nat EXCEPT ![r] = @ \cup {<<d.src, e>>}]
              /\ nextP' = [nextP EXCEPT ![r] = IF e[2] = @ THEN @ + 1 ELSE @]
              /\ everExt' = [everExt EXCEPT ![r] = @ \cup {e}]
              /\ net' = (net \ {d}) \cup {cr}
              /\ eve' = IF OnPath THEN eve \cup {cr} ELSE eve
              /\ strangerSaw' = IF d.src \in Strangers
                                THEN strangerSaw \cup {IF Wire = "raw" THEN "tokened" ELSE "mac"}
                                ELSE strangerSaw
              /\ UNCHANGED <<ip, path, ph, cand, moved, told, fooled, roamed, persisted, eveUsed, failed>>
         [] d.k = "CR" /\ ph[r] = "validating" /\ d.src = cand[r] /\ d.f = cand[r] ->
              /\ net' = net \ {d}
              /\ path' = [path EXCEPT ![r] = cand[r]]
              /\ ph' = [ph EXCEPT ![r] = "direct"]
              /\ cand' = [cand EXCEPT ![r] = None]
              /\ roamed' = [roamed EXCEPT ![r] = TRUE]
              /\ UNCHANGED <<nat, ip, nextP, eve, moved, told, fooled, strangerSaw,
                             everExt, persisted, eveUsed, failed>>
         [] OTHER ->
              /\ net' = net \ {d}
              /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told, fooled,
                             strangerSaw, everExt, roamed, persisted, eveUsed, failed>>

-----------------------------------------------------------------------------
(* The move.                                                                *)
\* A's NAT drops its mapping. "rebind": the next one gets a new port on
\* the same IP, and A is not told (a NAT rebinding, RFC 9000 9.3 calls it
\* "NAT rebinding"). "netchange": A's public IP changes and its host tells
\* it (a new interface or default route; iroh 0.98, Tailscale link change).
MoveA ==
    /\ Move /= "none" /\ ~moved /\ \A s \in Sides : ph[s] = "direct"
    /\ moved' = TRUE
    /\ nat' = [nat EXCEPT !["A"] = {}]
    /\ ip' = IF Move = "netchange" THEN [ip EXCEPT !["A"] = "A'"] ELSE ip
    /\ told' = (Move = "netchange")
    /\ UNCHANGED <<nextP, path, ph, cand, net, eve, fooled, strangerSaw, everExt,
                   roamed, persisted, eveUsed, failed>>

-----------------------------------------------------------------------------
(* The attacker.                                                            *)
\* Replay a captured datagram from its own source or a rewritten one (it is
\* not fresh: the HMAC wire's window rejects it).
EveReplay(c, src) ==
    /\ OnPath /\ eveUsed < EveBudget /\ c \in eve /\ src \in {c.src} \cup Strangers
    /\ LET x == [c EXCEPT !.src = src, !.fresh = FALSE] IN
       /\ x \notin net
       /\ net' = net \cup {x}
    /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told, fooled,
                   strangerSaw, everExt, roamed, persisted, failed>>
    /\ eveUsed' = eveUsed + 1
\* Rewrite the source of a datagram in flight (a NAT rebinding looks the
\* same): it stays fresh and authentic.
EveRewrite(d, src) ==
    /\ OnPath /\ eveUsed < EveBudget /\ d \in net /\ d.fresh /\ src \in Strangers /\ d.src /= src
    /\ net' = (net \ {d}) \cup {[d EXCEPT !.src = src]}
    /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told, fooled,
                   strangerSaw, everExt, roamed, persisted, failed>>
    /\ eveUsed' = eveUsed + 1
\* On the raw wire the attacker holds the token (it saw a frame): it can
\* forge a keepalive or a challenge response, from its own address, to an
\* address it saw, echoing what it likes.
EveForge(k, dst) ==
    /\ OnPath /\ eveUsed < EveBudget /\ Wire = "raw" /\ eve /= {} /\ k \in {"KA", "CR"}
    /\ dst \in {c.dst : c \in eve} \cup {c.src : c \in eve}
    /\ LET x == [src |-> AddrE, dst |-> dst, k |-> k, f |-> AddrE, fresh |-> TRUE] IN
       /\ x \notin net
       /\ net' = net \cup {x}
    /\ UNCHANGED <<nat, ip, nextP, path, ph, cand, eve, moved, told, fooled,
                   strangerSaw, everExt, roamed, persisted, failed>>
    /\ eveUsed' = eveUsed + 1

-----------------------------------------------------------------------------
(* Time (DirectLinkPunch M1/M3: a timer never fires while a datagram it    *)
(* waits for is in flight; the network is faster than every timer).        *)
\* d, delivered now, would keep s alive or move its path.
Useful(s, d) ==
    /\ s \in Recv(d) /\ Admit(s, d.src, d.dst) /\ Authentic(d)
    /\ \/ d.k = "KA" /\ d.src = path[s]
       \/ d.k = "KA" /\ RoamAllowed /\ ph[s] = "direct" /\ d.src \notin failed[s]
       \/ d.k = "CR" /\ ph[s] = "validating" /\ d.src = cand[s] /\ d.f = cand[s]
       \/ d.k = "CH"
\* The keepalive the peer sends next would be useful to s.
PeerNext(s) ==
    LET o == Other(s)
        e == ExtFor(o, path[o])
    IN Live(o) /\ e /= None /\ Useful(s, Dgram(e, path[o], "KA", None))
Pending(s) == (\E d \in net : Useful(s, d)) \/ PeerNext(s)

\* A validation with no answer on its way ends; the path is unchanged.
AbortValidation(s) ==
    /\ ph[s] = "validating"
    /\ ~\E d \in net : Useful(s, d) /\ d.k = "CR"
    /\ ~\E d \in net : d.k = "CH" /\ d.f = cand[s] /\ d.fresh
    /\ ph' = [ph EXCEPT ![s] = "direct"]
    /\ cand' = [cand EXCEPT ![s] = None]
    /\ UNCHANGED <<nat, ip, nextP, path, net, eve, moved, told, fooled, strangerSaw,
                   everExt, roamed, persisted, eveUsed>>
    /\ failed' = [failed EXCEPT ![s] = @ \cup {cand[s]}]

\* The path goes down: s hears nothing useful and nothing is on its way
\* (the 15 s silence, udp :57; or, with the host's network-change signal,
\* at once). Today: this side falls back and waits for the host's backoff.
\* RePunch: both ends leave at once (a signal over the relay) and the next
\* attempt starts (DirectLinkPunch / Strategy.tla take over).
PathDown(s) ==
    /\ ph[s] = "direct" /\ ~Pending(s)
    /\ ph' = IF RePunch THEN [x \in Sides |-> IF Live(x) THEN "repunch" ELSE ph[x]]
             ELSE [ph EXCEPT ![s] = "relayed"]
    /\ cand' = IF RePunch THEN [x \in Sides |-> None] ELSE cand
    /\ UNCHANGED <<nat, ip, nextP, path, net, eve, moved, told, fooled, strangerSaw,
                   everExt, roamed, persisted, eveUsed, failed>>

-----------------------------------------------------------------------------
DeliverGenuine == \E d \in net : Genuine(d) /\ Deliver(d)
DeliverOther == \E d \in net : ~Genuine(d) /\ Deliver(d)
EveAny == \/ \E c \in eve, src \in Strangers \cup {c.src : c \in eve} : EveReplay(c, src)
          \/ \E d \in net, src \in Strangers : EveRewrite(d, src)
          \/ \E k \in {"KA", "CR"}, a \in {c.dst : c \in eve} \cup {c.src : c \in eve} : EveForge(k, a)

Next ==
    \/ \E s \in Sides : KeepAlive(s) \/ AbortValidation(s) \/ PathDown(s)
    \/ DeliverGenuine \/ DeliverOther
    \/ MoveA
    \/ EveAny

Spec == Init /\ [][Next]_vars
        /\ \A s \in Sides : WF_vars(KeepAlive(s)) /\ WF_vars(AbortValidation(s))
                            /\ WF_vars(PathDown(s))
        /\ WF_vars(DeliverGenuine) /\ WF_vars(DeliverOther) /\ WF_vars(MoveA)

-----------------------------------------------------------------------------
(* PROPERTIES                                                              *)
TypeOK ==
    /\ ph \in [Sides -> {"direct", "validating", "relayed", "repunch"}]
    /\ \A d \in net : d.k \in Kinds

\* RoamOnlyProven (new): a side moves its path only to an address where the
\* peer's own socket appears now (a mapping its NAT holds).
RoamOnlyProvenStep == \A s \in Sides : path'[s] /= path[s] => path'[s] \in ExtOf(Other(s))'
RoamOnlyProven == [][RoamOnlyProvenStep]_vars
\* Never a path to the attacker or a third party.
NoPathToStranger == \A s \in Sides : path[s] \notin Strangers
\* ForgedReflexiveNeverWrongDirect: a live path always joins A and B: it is
\* an address the peer's NAT really held.
ForgedReflexiveNeverWrongDirect == \A s \in Sides : Live(s) => path[s] \in everExt[Other(s)]
\* No raw token is ever sent to an address not proven to be the peer's.
NoTokenToStranger == "tokened" \notin strangerSaw
StrangerKnowledge == strangerSaw \subseteq {"K", "mac"}
\* CC 2.6.8: the new address is held in memory only (no action writes one).
NoLearnedAddressPersisted == persisted = {}
\* A validation that fails leaves the link as it was: a path changes only to
\* the validated candidate (or, after a down, the link is relayed).
AbortLeavesLinkUnchangedStep ==
    \A s \in Sides : (ph[s] = "validating" /\ path'[s] /= path[s]) => path'[s] = cand[s]
AbortLeavesLinkUnchanged == [][AbortLeavesLinkUnchangedStep]_vars
\* No liveness from a frame the peer did not send now (RFC 7675).
NoReplay == \A s \in Sides : ~fooled[s]
\* At most one challenge in flight per side (no amplification toward a
\* rewritten source: RFC 9000 8.2, 9.3.1).
ChallengeBounded ==
    \A s \in Sides : Cardinality({d \in net : d.k = "CH" /\ d.fresh /\ d.src \in everExt[s]}) <= 1
\* RePunch: both ends leave together (no side stays direct on a dead path
\* while the other has re-punched).
NoLoneRepunch == \A s \in Sides : ph[s] = "repunch" => ph[Other(s)] \notin {"direct", "validating"}

\* Liveness (without the attacker): the pair settles, direct on a path that
\* works both ways, or relayed / re-punching on both ends.
Works(s) == Live(s) /\ PeerNext(Other(s)) /\ path[s] \in ExtOf(Other(s))
Settled == \/ \A s \in Sides : ph[s] = "direct" /\ Works(s)
           \/ \A s \in Sides : ph[s] \in {"relayed", "repunch"}
Settles == <>[]Settled
\* With RePunch, a path that went down is re-punched by both.
Outcome ==
    IF \A s \in Sides : ph[s] = "direct" /\ Works(s)
    THEN (IF roamed["A"] \/ roamed["B"] THEN "direct-roamed" ELSE IF moved THEN "direct-moved" ELSE "direct")
    ELSE IF \A s \in Sides : ph[s] = "repunch" THEN "repunch"
    ELSE IF \A s \in Sides : ph[s] \in {"relayed", "repunch"} THEN "relayed"
    ELSE "open"
RecordOutcome == (Settled /\ moved) => PrintT(<<"OUTCOME", Outcome>>)
=============================================================================
