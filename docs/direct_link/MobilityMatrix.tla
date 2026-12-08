-------------------------- MODULE MobilityMatrix --------------------------
(* Probe for run_mobility.py, as StrategyMatrix is for run_strategy.py:   *)
(* print the NAME of every property a reachable state or step violates   *)
(* (TLC with -continue names only the first invariant per state and      *)
(* prints a full trace each time), and the outcome of every settled state *)
(* after the move.                                                         *)
EXTENDS DirectPathMobility, Sequences, TLC
InvNames == <<"TypeOK", "NoPathToStranger", "ForgedReflexiveNeverWrongDirect",
              "NoTokenToStranger", "StrangerKnowledge", "NoLearnedAddressPersisted",
              "NoReplay", "ChallengeBounded", "NoLoneRepunch">>
Inv(n) ==
    CASE n = "TypeOK" -> TypeOK [] n = "NoPathToStranger" -> NoPathToStranger
      [] n = "ForgedReflexiveNeverWrongDirect" -> ForgedReflexiveNeverWrongDirect
      [] n = "NoTokenToStranger" -> NoTokenToStranger
      [] n = "StrangerKnowledge" -> StrangerKnowledge
      [] n = "NoLearnedAddressPersisted" -> NoLearnedAddressPersisted
      [] n = "NoReplay" -> NoReplay [] n = "ChallengeBounded" -> ChallengeBounded
      [] n = "NoLoneRepunch" -> NoLoneRepunch
InvProbe == \A i \in 1..Len(InvNames) : ~Inv(InvNames[i]) => PrintT(<<"VIOLATED", InvNames[i]>>)
ActProbe ==
    /\ (~RoamOnlyProvenStep => PrintT(<<"VIOLATED", "RoamOnlyProven">>))
    /\ (~AbortLeavesLinkUnchangedStep => PrintT(<<"VIOLATED", "AbortLeavesLinkUnchanged">>))
=============================================================================
