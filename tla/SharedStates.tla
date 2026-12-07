----------------------------- MODULE SharedStates -----------------------------
(***************************************************************************)
(* The same specification, checked with tracks whose states the snapshots  *)
(* share (ADR 39). That needs more states than the hand-off alone, so      *)
(* SharedStates.cfg has fewer snapshots than SnapshotHandoff.cfg, which    *)
(* has no track. They are still enough for one in each place at once, so   *)
(* that each can refer to a state that another one does or does not.       *)
(***************************************************************************)
EXTENDS SnapshotHandoff
===============================================================================
