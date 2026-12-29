------------------------------ MODULE PathMove ------------------------------
(***************************************************************************)
(* leviculum#119: what a Channel does with the messages still out when its *)
(* link moves to another path. ChannelHold.tla (one message) and           *)
(* HeadOfLine.tla (two) have one path with one round trip; here are two:   *)
(* the relay the link was made over, and a direct one. The link moves at   *)
(* any time, either way. A path it leaves goes on delivering what it was   *)
(* given, or it dies first and what is on it is lost.                      *)
(*                                                                         *)
(* Code: core link/channel/mod.rs path_changed, note_proved_transmission,  *)
(* rack_rtt_for, rack_lost, evidence_fresh, next_retransmit_due_ms,        *)
(* poll_with_inbound, receive_inner. The same kind of run over the code    *)
(* itself: link/channel/path_move_tests.rs.                                *)
(*                                                                         *)
(* RACK takes a message for lost once a later one was proved and the round *)
(* trip of ITS path plus the reorder window has passed since it was sent.  *)
(* On the path the link is on that is the latest round trip; on the one it *)
(* left it is what that path was last known to need (`old`). What this     *)
(* work changed can be switched back:                                      *)
(*   OldPath      "longest"  `old` is the longest round trip it showed     *)
(*                "last"     the latest (before leviculum#119, item 2)     *)
(*                "new"      only the new path's (before review 9 D7)      *)
(*                "never"    RACK does not judge it (before review 10 D8)  *)
(*   Unmeasured   for a path that showed none: "firstTry", a first try's   *)
(*                whole wait, or "handshake", its bare RTT (before, item 3)*)
(*   Capped       `old` counts up to half the stale bound                  *)
(*   Wake         a loss is woken for while the evidence that the peer     *)
(*                lives is "fresh"; or once a poll has "seen" any, however *)
(*                old it is by now (before, item 1)                        *)
(*   TryNewPath   a message out of tries, last sent over a path the link   *)
(*                left, gets one on the new path before it ends the link   *)
(*   PastBound    a hold may last longer than the stale bound: for twice   *)
(*                what the path takes, the one the link is on or the one   *)
(*                the message was first sent over (before leviculum#113    *)
(*                the bound ended every hold)                              *)
(*   WaitsCount   a timeout in which a message only waited behind an older *)
(*                one is a try (before: two lost messages could end a link *)
(*                that never sent either of them again)                    *)
(*                                                                         *)
(* Not here: how the learned waits come about (ChannelHold.tla. SRTT is at *)
(* least the handshake's after a move, so the cold waits are the relay's); *)
(* the window and its give-back, and forgetting a longest round trip after *)
(* one stale bound (the code's tests). Time is whole ticks. What is due in *)
(* a tick is done in it, arrivals before the poll, and a move last.        *)
(***************************************************************************)
EXTENDS Integers, FiniteSets

CONSTANTS
    N,            \* messages, sent in order
    Gap,          \* at most this long after the one before
    Max,          \* CHANNEL_MAX_TRIES
    Ord,          \* the cold waits, try 1..Max; Ord[1] is 2.5 x Handshake
    Learned,      \* the waits of a message since whose first send the peer
                  \* was heard from: longer where a queue was learned
    Cap,          \* CHANNEL_HELD_RETRY_MAX_MS
    Bound,        \* the stale bound
    Reo,          \* RACK's reorder window
    Handshake,    \* the handshake's round trip, over the relay
    RelayRtts,    \* the round trips a transmission on the relay may take
    DirectRtt,    \* ... and on a direct path
    From,         \* the paths it may be on when the first message goes out
    Moves,        \* how often the link moves, at most
    Faults,       \* how often something goes wrong, at most: the path the
                  \* link is on dies, or a working one loses a transmission
                  \* or its proof
    PeerSpeaks,   \* the peer sends all the time, not only proofs
    OldPath, Unmeasured, Capped, Wake, TryNewPath, PastBound, WaitsCount

VARIABLES
    now,
    path, stay,   \* the path the link is on, and which stay on one this is
    since,        \* path_since_ms: when it moved there
    dead, faults, \* that path is dead; what has gone wrong so far
    msg,          \* per message: state, first and last send, timer, how
                  \* often it was sent, how many timeouts it only waited
    air,          \* what is on its way: [m, sent, stay, at, ok]. `at`: its
                  \* proof is back (ok), or it arrives and the proof is lost
    rack,         \* the latest proved transmission: when sent, round trip, m
    longest,      \* path_rtt_max: the longest this path showed (0: none)
    old,          \* old_path_rtt_ms
    auth, seen,   \* the latest evidence of life; the latest a poll was told
    next, ring,   \* the receiver: the next in order, what waits behind it
    got,          \* how often each message was delivered
    torn,         \* the link was torn down: "no", "silent" or "bound"
    shown,        \* ground truth, per stay: the longest round trip a proof
                  \* showed there, or what it is allowed if it showed none
    needless      \* see NotResentOnItsWay

vars == <<now, path, stay, since, dead, faults, msg, air, rack, longest, old,
          auth, seen, next, ring, got, torn, shown, needless>>
network == <<path, stay, since, dead>>
receiver == <<next, ring, got>>

ASSUME /\ OldPath \in {"longest", "last", "new", "never"}
       /\ Unmeasured \in {"firstTry", "handshake"}
       /\ Wake \in {"fresh", "seen"}

None == -1000
Msgs == 1..N
Maxi(a, b) == IF a > b THEN a ELSE b
Mini(a, b) == IF a < b THEN a ELSE b
MaxOf(S) == CHOOSE x \in S : \A y \in S : y <= x
Today == LET RECURSIVE S(_) S(k) == IF k = 0 THEN 0 ELSE Ord[k] + S(k - 1)
         IN S(Max)
HeldWait == Maxi(Cap, Learned[Max])
Wait(waits, k) == IF k <= Max THEN waits[k] ELSE Maxi(Cap, waits[Max])
Rtts == IF path = "relay" THEN RelayRtts ELSE {DirectRtt}

NoProof == [sent |-> None, rtt |-> 0, m |-> 0]
Out(m) == msg[m].st = "out"
SomeOut == \E m \in Msgs : Out(m)
Sent == Cardinality({m \in Msgs : msg[m].st /= "unsent"})
Live == torn = "no" /\ (SomeOut \/ Sent < N)

\* When the first message goes out its path has shown some latest and some
\* longest round trip, or none yet.
Init ==
    /\ now = 0 /\ stay = 0 /\ since = None /\ dead = FALSE /\ faults = 0
    /\ path \in From
    /\ \/ /\ longest = 0 /\ rack = NoProof /\ auth = None
       \/ \E l, r \in Rtts : /\ r <= l
                             /\ longest = l /\ rack = [sent |-> -1 - r, rtt |-> r, m |-> 0]
                             /\ auth = -1
    /\ shown = [s \in 0..Moves |-> IF s = 0 THEN longest ELSE 0]
    /\ seen \in {None, auth}
    /\ msg = [m \in Msgs |-> [st |-> "unsent", first |-> 0, sent |-> 0, armed |-> 0,
                              sends |-> 0, waits |-> 0]]
    /\ air = {} /\ old = 0
    /\ next = 1 /\ ring = {} /\ got = [m \in Msgs |-> 0]
    /\ torn = "no" /\ needless = FALSE

-----------------------------------------------------------------------------
(* The rules, as the code has them.                                        *)

ProvedAt == rack.sent + rack.rtt
OnThisPath(sent) == sent > since
Before(m) == /\ rack /= NoProof
             /\ msg[m].sent < rack.sent \/ (msg[m].sent = rack.sent /\ m < rack.m)

RttFor(m) ==
    IF OnThisPath(msg[m].sent) \/ OldPath = "new" THEN rack.rtt
    ELSE Maxi(rack.rtt, IF Capped THEN Mini(old, Bound \div 2) ELSE old)
LossDue(m) == msg[m].sent + RttFor(m) + Reo
Judged(m) == Out(m) /\ Before(m) /\ (OldPath = "never" => OnThisPath(msg[m].sent))
\* Each of its timeouts lengthens the next wait, sent again or not.
Timeouts(m) == msg[m].sends + msg[m].waits
\* evidence_fresh, for one who was told `e` of when the peer was last heard
\* from.
FreshUntil(e) == LET known == IF Wake = "fresh" THEN Maxi(e, ProvedAt) ELSE e
                 IN IF known = None THEN None ELSE known + Bound
Fresh(e) == now < FreshUntil(e)

Oldest == CHOOSE m \in Msgs : Out(m) /\ \A k \in 1..(m - 1) : ~Out(k)
OverdueAt == msg[Oldest].first + 2 * (IF rack /= NoProof THEN rack.rtt
                                      ELSE IF stay > 0 THEN Handshake ELSE 0)
Overdue == now >= OverdueAt

\* The first message sent since the peer was last heard from, if that was
\* after the oldest one's first send: what tells whether it is still there.
\* It is due no sooner than the oldest is overdue (or the peer was not heard
\* from for a stale bound), and is then sent again as the oldest is.
Decides(m, e) == /\ ~WaitsCount /\ m /= Oldest /\ ~(e > msg[m].first)
                 /\ \A k \in 1..(m - 1) : Out(k) => e > msg[k].first
TimerDue(m, e) ==
    Maxi(msg[m].armed + Wait(IF e > msg[m].first THEN Learned ELSE Ord, Timeouts(m)),
         IF Decides(m, e) THEN Mini(OverdueAt, FreshUntil(e)) ELSE 0)

\* next_retransmit_due_ms has come: the node polls.
Woken == \E m \in Msgs :
    \/ Out(m) /\ TimerDue(m, seen) <= now
    \/ /\ Judged(m) /\ LossDue(m) <= now
       /\ IF Wake = "fresh" THEN Fresh(seen) ELSE seen /= None

\* What a poll finds to do, told `auth`.
RackLost(m) == Judged(m) /\ LossDue(m) <= now
Work(m) == Out(m) /\ (TimerDue(m, auth) <= now \/ (Fresh(auth) /\ RackLost(m)))

\* What keeps a message that is out of tries from ending the link.
InBound(m) == now < msg[m].first + Bound
There(m) == PastBound /\ ~OnThisPath(msg[m].first) /\ now < msg[m].first + 2 * old
Alive(m) == /\ auth > msg[m].first
            /\ \/ InBound(m)
               \/ Fresh(auth) /\ ((PastBound /\ ~Overdue) \/ There(m))
Behind(m) == Fresh(auth) /\ m /= Oldest /\ ~Overdue
Untried(m) == TryNewPath /\ ~OnThisPath(msg[m].sent) /\ InBound(m)
\* The tries it has had. For as long as a hold lasts only what was sent is one.
Tries(m) == IF WaitsCount \/ ~InBound(m) THEN Timeouts(m) ELSE msg[m].sends

-----------------------------------------------------------------------------
(* The network.                                                            *)

\* A path keeps the order of what it carries.
Transmit(m) ==
    LET ahead == {a.at : a \in {b \in air : b.stay = stay}}
        T(r, ok) == [m |-> m, sent |-> now, stay |-> stay, ok |-> ok,
                     at |-> MaxOf(ahead \cup {now + r})]
    IN \/ dead /\ UNCHANGED <<air, faults>>
       \/ ~dead /\ UNCHANGED faults /\ \E r \in Rtts : air' = air \cup {T(r, TRUE)}
       \/ /\ ~dead /\ faults < Faults /\ faults' = faults + 1
          /\ UNCHANGED air \/ \E r \in Rtts : air' = air \cup {T(r, FALSE)}

\* The path stops working. What is on it is gone.
Die ==
    /\ Live /\ SomeOut /\ ~dead /\ faults < Faults
    /\ dead' = TRUE /\ faults' = faults + 1
    /\ air' = {a \in air : a.stay /= stay}
    /\ UNCHANGED <<now, path, stay, since, msg, rack, longest, old, auth, seen,
                   receiver, torn, shown, needless>>

\* receive_inner, and the drain: in order, once.
Receive(m) ==
    IF m < next \/ m \in ring THEN UNCHANGED receiver
    ELSE IF m > next THEN ring' = ring \cup {m} /\ UNCHANGED <<next, got>>
    ELSE LET to == CHOOSE j \in (m + 1)..(N + 1) :
                      j \notin ring /\ \A k \in (m + 1)..(j - 1) : k \in ring
         IN /\ next' = to /\ ring' = ring \ (m..to)
            /\ got' = [k \in Msgs |-> IF k \in m..(to - 1) THEN got[k] + 1 ELSE got[k]]

Due == {a \in air : a.at <= now}
Arrive ==
    /\ Live /\ Due /= {}
    /\ LET a == CHOOSE x \in Due : \A y \in Due \ {x} :
                    \/ x.stay < y.stay
                    \/ x.stay = y.stay /\ (x.sent < y.sent \/ (x.sent = y.sent /\ x.m < y.m))
           rtt == now - a.sent
       IN /\ air' = air \ {a}
          /\ Receive(a.m)
          /\ IF ~a.ok THEN UNCHANGED <<msg, rack, longest, old, auth, shown>>
             ELSE /\ auth' = now
                  /\ msg' = [msg EXCEPT ![a.m].st = "proved"]
                  /\ shown' = [shown EXCEPT ![a.stay] = Maxi(@, rtt)]
                  /\ IF OnThisPath(a.sent)
                     THEN /\ longest' = Maxi(longest, rtt)
                          /\ rack' = IF a.sent > rack.sent \/ (a.sent = rack.sent /\ a.m > rack.m)
                                     THEN [sent |-> a.sent, rtt |-> rtt, m |-> a.m] ELSE rack
                          /\ UNCHANGED old
                     ELSE /\ old' = IF OldPath = "longest" THEN Maxi(old, rtt) ELSE old
                          /\ UNCHANGED <<longest, rack>>
    /\ UNCHANGED <<now, network, faults, seen, torn, needless>>

-----------------------------------------------------------------------------
(* The sender.                                                             *)

Settled == since /= now   \* a move is the last thing in its tick
SendDue == Sent < N /\ (Sent = 0 \/ now >= msg[Sent].first + Gap)

Send ==
    /\ Live /\ Settled /\ Sent < N
    /\ msg' = [msg EXCEPT ![Sent + 1] = [st |-> "out", first |-> now, sent |-> now,
                                         armed |-> now, sends |-> 1, waits |-> 0]]
    /\ Transmit(Sent + 1)
    /\ UNCHANGED <<now, network, rack, longest, old, auth, seen, receiver, torn,
                   shown, needless>>

\* One message of a poll. What it finds does not depend on the others'.
Handle(m) ==
    LET timer == TimerDue(m, auth) <= now
        upto(k) == Mini(k, Max + 1)
    IN IF timer /\ Tries(m) >= Max /\ ~Alive(m) /\ ~Behind(m) /\ ~Untried(m)
       THEN /\ torn' = IF auth > msg[m].first THEN "bound" ELSE "silent"
            /\ UNCHANGED <<msg, air, faults, needless>>
       ELSE IF Fresh(auth) /\ ~RackLost(m) /\ m /= Oldest /\ ~Decides(m, auth)
       THEN /\ msg' = [msg EXCEPT ![m].armed = now, ![m].waits = upto(@ + 1)]
            /\ UNCHANGED <<air, faults, needless, torn>>
       ELSE /\ msg' = [msg EXCEPT ![m].armed = now, ![m].sent = now,
                                  ![m].sends = upto(@ + 1)]
            /\ Transmit(m)
            /\ needless' = (needless \/ (~timer /\ \E a \in air :
                  /\ a.m = m /\ a.ok /\ a.stay < stay
                  /\ a.at - a.sent <= Mini(shown[a.stay], Bound \div 2)))
            /\ UNCHANGED torn

\* A node may poll at any time; when it is woken it does, see Tick. By what
\* it is told then a timer may have become a longer one: it finds nothing.
Poll ==
    /\ Live /\ Settled /\ Due = {}
    /\ IF \E m \in Msgs : Work(m)
       THEN Handle(CHOOSE m \in Msgs : Work(m) /\ \A k \in 1..(m - 1) : ~Work(k))
       ELSE Woken /\ seen /= auth /\ UNCHANGED <<msg, air, faults, needless, torn>>
    /\ seen' = auth
    /\ UNCHANGED <<now, network, rack, longest, old, auth, receiver, shown>>

Move ==
    /\ Live /\ Settled /\ SomeOut /\ stay < Moves
    /\ Due = {} /\ ~Woken /\ ~SendDue
    /\ path' = IF path = "relay" THEN "direct" ELSE "relay"
    /\ stay' = stay + 1 /\ since' = now /\ dead' = FALSE
    /\ LET showed == IF OldPath = "longest" THEN longest ELSE rack.rtt
           left == IF showed > 0 THEN showed
                   ELSE IF Unmeasured = "firstTry" THEN Ord[1] ELSE Handshake
           earlier == \E m \in Msgs : Out(m) /\ ~OnThisPath(msg[m].first)
       IN old' = IF OldPath = "longest" /\ earlier THEN Maxi(old, left) ELSE left
    /\ rack' = NoProof /\ longest' = 0
    /\ shown' = [shown EXCEPT ![stay] = IF @ = 0 THEN Ord[1] ELSE @]
    /\ UNCHANGED <<now, faults, msg, air, auth, seen, receiver, torn, needless>>

Tick ==
    /\ Live /\ Due = {}
    /\ Settled => ~Woken /\ ~SendDue
    /\ now' = now + 1
    /\ auth' = IF PeerSpeaks /\ ~dead THEN now + 1 ELSE auth
    /\ UNCHANGED <<network, faults, msg, air, rack, longest, old, seen, receiver,
                   torn, shown, needless>>

Next == Die \/ Arrive \/ Send \/ Poll \/ Move \/ Tick

Spec == Init /\ [][Next]_vars

-----------------------------------------------------------------------------
\* Every message is delivered in order, and none twice.
DeliveredOnce == \A m \in Msgs : got[m] = (IF m < next THEN 1 ELSE 0)

\* A live link is not torn down: not with an answer on its way (no queue
\* longer than today's retries take: HeadOfLine.tla has that limit) ...
NotTornBeforeAnswer == torn /= "no" => \A a \in air : ~a.ok

\* ... nor, once the peer was heard from since, with the answer to the oldest
\* message on its way on a path that showed a longer queue, unless it takes
\* more than twice that. Not claimed for a link that came back to a path and
\* sent something new there before any proof: how long that takes it cannot
\* know (queue onset, a limit of poll_with_inbound) ...
AtOnset == stay > 1 /\ rack = NoProof /\ \E m \in Msgs : Out(m) /\ OnThisPath(msg[m].first)
QueueWaitedFor == (torn = "bound" /\ ~dead /\ ~AtOnset) => \A a \in air :
    a.ok /\ a.m = Oldest => a.at > msg[a.m].first + 2 * shown[a.stay]

\* ... and not once it moved, and the new path has worked for as long as
\* those take, if two of its round trips fit in that. On a slower one
\* EndsInTime is what holds: a message lost there may end the link.
LiveNotTorn == (torn /= "no" /\ stay > 0 /\ 2 * MaxOf(Rtts) <= Today) =>
    dead \/ now < since + Today

\* ... nor by losses that the tries of one message cover, on a path that
\* works, whatever they hit.
LossesCovered == (torn /= "no" /\ ~dead /\ stay = 0) => faults >= Max

\* Every message out is proved, or ends the link, by the later of the stale
\* bound and today's cold span after its first send, plus one held wait; or, if
\* a path showed more than half that bound, by twice what it showed, and one
\* bound after the last sign of life.
EndsInTime == \A m \in Msgs :
    LET first == msg[m].first
        longer == Mini(first + 2 * MaxOf({shown[s] : s \in 0..stay}), auth + Bound)
    IN Out(m) => now <= Maxi(first + Maxi(Bound, Today), longer) + HeldWait

\* Until then something can always happen: with EndsInTime, every message
\* is proved in the end or the link torn down.
NeverStuck == Live => ENABLED Next

\* What is on its way on a path the link left, and takes no longer than that
\* path has shown (or, had it shown nothing, than a first try waits), up to
\* half the stale bound, is not resent as lost.
NotResentOnItsWay == ~needless

\* What is lost, and shown to be by a later message's proof, is resent once
\* the round trip of the path it was on is over: the latest, or on a path the
\* link left the longest any showed; but by half the stale bound, which
\* leaves time for one more resend before the hold ends.
LossResentInTime == \A m \in Msgs :
    (/\ Live /\ Out(m) /\ Before(m) /\ now < ProvedAt + Bound
     /\ \A a \in air : a.m /= m)
        => LET left == Mini(MaxOf({shown[s] : s \in 0..stay}), Bound \div 2)
               rtt == IF OnThisPath(msg[m].sent) THEN rack.rtt ELSE Maxi(rack.rtt, left)
           IN now <= Maxi(ProvedAt, msg[m].sent + rtt + Reo)

\* A wake is for something, unless the poll is told news. (Else the node is
\* woken again at once, every millisecond, until some timer runs out.)
NoIdleWake == (Live /\ Settled /\ Due = {} /\ Woken) => seen /= auth \/ \E m \in Msgs : Work(m)
=============================================================================
