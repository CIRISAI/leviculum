---------------------------- MODULE HeadOfLine ----------------------------
(***************************************************************************)
(* leviculum#113, RACK while held: the head-of-line rule, the one part of  *)
(* the held channel that needs two messages (ChannelHold.tla has one).     *)
(*                                                                         *)
(* Code: core link/channel/mod.rs poll_with_inbound (behind_oldest,       *)
(* oldest_overdue). On a FIFO path a message B sent after an older message *)
(* A cannot be proved before A is. So while the peer is shown alive       *)
(* (Fresh: evidence within the bound) and A is still out and NOT OVERDUE  *)
(* (A's proof is not yet later than 2 x the latest measured RTT since its *)
(* first send), B's own timer does not end the link. A keeps today's rule *)
(* (out of tries and not alive: torn), and once A is overdue B's does too. *)
(*                                                                         *)
(* A timeout at which B only waits behind A is no try, as nothing is sent  *)
(* (WaitsCount: before, it was one). If the peer was heard from since A    *)
(* was sent and not since B was, B is what tells whether it is still       *)
(* there (Decides): it is due no sooner than A is overdue, and from then   *)
(* on it is sent again at its timers and has its tries. From the end of    *)
(* B's own bound on every timeout counts. What that is for are losses:     *)
(* PathMove.tla, PathMoveLoss.cfg. Here: what it costs.                    *)
(*                                                                         *)
(* A message that was held while the peer was heard from (AliveA, AliveB)  *)
(* is so for one stale bound after its first send, and longer while the    *)
(* oldest message out is not overdue (PastBound): a queue deeper than the  *)
(* bound is a slow link, not a dead one.                                   *)
(*                                                                         *)
(* The peer gives evidence and proves only until it dies (Death: the last *)
(* tick it can). A's proof is the original, queued: QA ticks after A's    *)
(* send; B's QB after B's, and never before A's. A's is the latest RTT    *)
(* when it comes. The cold ladder is Ord.                                  *)
(***************************************************************************)
EXTENDS Integers, Sequences

CONSTANTS
    Max,      \* CHANNEL_MAX_TRIES
    Ord,      \* the cold waits, try 1..Max
    Cap,      \* the held wait's floor (CHANNEL_HELD_RETRY_MAX_MS)
    Bound,    \* the stale bound
    BSend,    \* when B is first sent (A at 0)
    Rtt,      \* the latest measured RTT at A's send (A is overdue at 2 x)
    QA, QB,   \* the queue delays of A's and B's proofs
    Death,    \* the peer's last tick of life
    PastBound,\* FALSE: the stale bound ends every hold (before)
    WaitsCount \* TRUE: B's timeouts behind A count as tries (before)

VARIABLES now, lastAuth, aState, aTries, aSent, bState, bTries, bSent,
          bReal,      \* how often B was sent: bTries without the waits
          rtt,        \* the latest measured RTT
          tornLive    \* the link was torn down with a proof still to come

vars == <<now, lastAuth, aState, aTries, aSent, bState, bTries, bSent, bReal, rtt,
          tornLive>>

Sum(f) == LET RECURSIVE S(_) S(k) == IF k = 0 THEN 0 ELSE f[k] + S(k - 1)
          IN S(Max)
Today == Sum(Ord)
Maxi(a, b) == IF a > b THEN a ELSE b
Mini(a, b) == IF a < b THEN a ELSE b
HeldWait == Maxi(Cap, Ord[Max])
Wait(k) == IF k <= Max THEN Ord[k] ELSE HeldWait

ASSUME BSend > 0 /\ Rtt >= 1 /\ QA >= 1 /\ QB >= 1

Init == /\ now = 0 /\ lastAuth = -1
        /\ aState = "pending" /\ aTries = 1 /\ aSent = 0
        /\ bState = "unsent" /\ bTries = 0 /\ bSent = 0 /\ bReal = 0
        /\ rtt = Rtt /\ tornLive = FALSE

Fresh == lastAuth >= 0 /\ now < lastAuth + Bound
\* The oldest message out: A, then B.
Overdue == now >= (IF aState = "pending" THEN 0 ELSE BSend) + 2 * rtt
Waiting == PastBound /\ Fresh /\ ~Overdue
AliveA == lastAuth > 0 /\ (now < Bound \/ Waiting)
AliveB == lastAuth > BSend /\ (now < BSend + Bound \/ Waiting)
Queued == Fresh /\ aState = "pending" /\ ~Overdue
\* The ground truth these only estimate: the peer is alive, showed itself
\* within the bound, and the message's proof is still in the queue.
AQueued == /\ Fresh /\ now <= Death
           /\ aState = "pending" /\ now < QA
BQueued == /\ Fresh /\ now <= Death
           /\ aState = "acked" /\ now < BSend + QB
LinkTorn == aState = "torn" \/ bState = "torn"
Live == ~LinkTorn

\* The peer was heard from since A was sent, but not since B was.
Decides == ~WaitsCount /\ aState = "pending" /\ lastAuth > 0 /\ lastAuth <= BSend
\* B is sent again at its timers: it is the oldest, or it decides, or the
\* peer was not heard from within the bound.
Resent == ~Fresh \/ aState = "acked" \/ Decides
\* The tries it has had. (Each timeout lengthens its next wait.)
Tried == IF WaitsCount \/ now >= BSend + Bound THEN bTries ELSE bReal

ADue == aSent + Wait(aTries)
\* If B decides, not before A is overdue, or the evidence is too old.
BDue == Maxi(bSent + Wait(bTries),
             IF Decides THEN Mini(2 * rtt, lastAuth + Bound) ELSE 0)

Tick ==
    /\ Live /\ (aState = "pending" \/ bState \in {"unsent", "pending"})
    /\ aState = "pending" => now < ADue
    /\ bState = "pending" => now < BDue
    /\ bState = "unsent" => now < BSend
    /\ now' = now + 1
    /\ UNCHANGED <<lastAuth, aState, aTries, aSent, bState, bTries, bSent, bReal,
                   rtt, tornLive>>

SendB ==
    /\ Live /\ bState = "unsent" /\ now = BSend
    /\ bState' = "pending" /\ bTries' = 1 /\ bSent' = now /\ bReal' = 1
    /\ UNCHANGED <<now, lastAuth, aState, aTries, aSent, rtt, tornLive>>

\* Evidence while the peer lives (its frames, other links, the host).
AuthIn ==
    /\ Live /\ now <= Death /\ lastAuth /= now
    /\ lastAuth' = now
    /\ UNCHANGED <<now, aState, aTries, aSent, bState, bTries, bSent, bReal,
                   rtt, tornLive>>

\* A's original is proved after its queue delay, if the peer was alive to
\* prove it (it is evidence too).
AckA ==
    /\ Live /\ aState = "pending" /\ now >= QA /\ QA <= Death
    /\ aState' = "acked" /\ lastAuth' = now /\ rtt' = now
    /\ UNCHANGED <<now, aTries, aSent, bState, bTries, bSent, bReal, tornLive>>

\* B's, never before A's (FIFO).
AckB ==
    /\ Live /\ bState = "pending" /\ aState = "acked"
    /\ now >= BSend + QB /\ BSend + QB <= Death
    /\ bState' = "acked" /\ lastAuth' = now
    /\ UNCHANGED <<now, aState, aTries, aSent, bTries, bSent, bReal, rtt, tornLive>>

TimeoutA ==
    /\ Live /\ aState = "pending" /\ now >= ADue
    /\ IF aTries >= Max /\ ~AliveA
       THEN /\ aState' = "torn" /\ tornLive' = (AQueued /\ lastAuth > 0)
            /\ UNCHANGED <<aTries, aSent>>
       ELSE /\ aTries' = aTries + 1 /\ aSent' = now
            /\ UNCHANGED <<aState, tornLive>>
    /\ UNCHANGED <<now, lastAuth, bState, bTries, bSent, bReal, rtt>>

\* B's timer: its own rule ends the link only when it is not queued
\* behind a held, not overdue A (the head-of-line rule).
TimeoutB ==
    /\ Live /\ bState = "pending" /\ now >= BDue
    /\ IF Tried >= Max /\ ~AliveB /\ ~Queued
       THEN /\ bState' = "torn"
            /\ tornLive' = (AQueued \/ (BQueued /\ lastAuth > BSend))
            /\ UNCHANGED <<bTries, bSent, bReal>>
       ELSE /\ bTries' = bTries + 1 /\ bSent' = now
            /\ bReal' = (IF Resent THEN bReal + 1 ELSE bReal)
            /\ UNCHANGED <<bState, tornLive>>
    /\ UNCHANGED <<now, lastAuth, aState, aTries, aSent, rtt>>

Next == Tick \/ SendB \/ AuthIn \/ AckA \/ AckB \/ TimeoutA \/ TimeoutB

Spec == Init /\ [][Next]_vars /\ WF_vars(Tick) /\ WF_vars(SendB)
        /\ WF_vars(TimeoutA) /\ WF_vars(TimeoutB)

-----------------------------------------------------------------------------
\* Nothing waits forever.
EventuallyDone == <>(LinkTorn \/ (aState = "acked" /\ bState = "acked"))

\* The link is never torn down while a proof is truly still coming (A's, or
\* once A is proved B's; for its own message only with evidence since that
\* was sent), PROVIDED the queue is not deeper than the rule allows for: at
\* most 2 x the latest measured RTT, which is Rtt for A and QA for B. Stated
\* against the ground truth, not against the rule's own condition, so it can
\* fail. Without the proviso it does (QA = 10, Rtt = 2, HeadOfLineDeep.cfg): a
\* queue that more than doubled since the last proof, as at its very onset,
\* is not covered, and B ends the link at its own cold ladder unless evidence
\* newer than B's send holds it.
QueuedNotTornAtAll == ~tornLive
QueuedNotTorn == (QA <= 2 * Rtt /\ QB <= 2 * QA) => ~tornLive

\* Every message out ends, one held wait later at most, by the later of the
\* bound and today's cold span after its send; or, on a path that takes
\* longer than that, once it is overdue, or one bound after the last sign of
\* life.
EndsBy(first) == Maxi(first + Maxi(Bound, Today),
                      Mini(first + 2 * rtt, lastAuth + Bound)) + HeldWait
EndsInTime == /\ aState = "pending" => now <= EndsBy(0)
              /\ bState = "pending" => now <= EndsBy(BSend)

\* A peer silent from before B's send is found by B's cold ladder; or, where
\* A is overdue only after B's first wait, by the rest of that ladder from
\* then on. Never at the bound. (Before: one held wait after the later of the
\* cold ladder's end and A's overdue point.)
DeadFound == (Live /\ lastAuth < BSend
              /\ now > (IF WaitsCount THEN Maxi(BSend + Today, 2 * Rtt) + HeldWait
                        ELSE Maxi(BSend + Ord[1], 2 * Rtt) + Today - Ord[1]))
                 => bState /= "pending"
=============================================================================
