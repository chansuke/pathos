------------------------- MODULE PluginEditsMoreChanges -------------------------
(***************************************************************************)
(* The same specification, checked with more changes of the plugin and     *)
(* more edits of the user in one run of one document, which is what echoes, *)
(* undo and redo, and a change during a capture need. Both bounds at once  *)
(* would take TLC far longer than a minute, so PluginEdits.cfg has the     *)
(* documents and the runs, and PluginEditsMoreChanges.cfg has these.       *)
(***************************************************************************)
EXTENDS PluginEdits
===============================================================================
