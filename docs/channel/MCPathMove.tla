----------------------------- MODULE MCPathMove -----------------------------
(* Model values for the PathMove cfgs. A tick is about 75 ms: a handshake  *)
(* of 150 ms, a relay that takes that or twice as long, and a ladder of    *)
(* 2.5 x 150 ms growing 1.5-fold (three tries of the code's five).         *)
EXTENDS PathMove
OrdV == <<5, 8, 11>>
=============================================================================
