------------------------------ MODULE PluginEdits ------------------------------
(***************************************************************************)
(* How the window keeps in the project what a live plugin changes by       *)
(* itself (ADR 41). The UI sends the run the project's voice and asks it   *)
(* to capture the plugin's state; the run's thread and its host load and   *)
(* save; the plugin changes and reports. They talk through two FIFO        *)
(* queues: `orders` from the UI, and `reports` from the host, which the    *)
(* host's main and audio threads and the run's thread fill in order. A     *)
(* request and its answer are separate steps, and the host can crash or    *)
(* the user can unload it between any two.                                 *)
(*                                                                         *)
(* A voice is what the project says that the plugin plays. `v` stands for  *)
(* the values that one gesture can set, and `h` for the rest of its state. *)
(* Each new value is a new number, so two voices are equal only if they    *)
(* are the same settings. The bytes of a saved state are its voice.        *)
(*                                                                         *)
(* The UI makes an edit from a report only if the report is of its         *)
(* document, its run and the latest settings that it sent, and the project *)
(* has nothing that it has not sent yet. A capture that the user did not   *)
(* ask for with `Keep` never takes away a redo: the window offers `Keep`   *)
(* instead. Runs are numbered within a document, and a run that starts     *)
(* again after a crash has the same settings number, so neither the run    *)
(* nor the document can be left out of the check.                          *)
(*                                                                         *)
(* Two limits are stated here, and the window's documents say them too:    *)
(*                                                                         *)
(* - A plugin can change without saying so. pathos cannot know about it,   *)
(*   so `PluginChange` here always says so, or marks the loss of its       *)
(*   report, and `Keep` captures without a report.                         *)
(* - A plugin does not say whether a report while it loads a voice is an   *)
(*   echo of that voice or a change of the user. The host saves the state  *)
(*   once it has loaded, and that saved state counts as the settled one.   *)
(*   So `LoadVoice` is one step here, and a change of the user during it   *)
(*   is found only with the next change.                                   *)
(*                                                                         *)
(* A value that no later step, invariant or property reads is set back to  *)
(* its first value, which keeps the number of states small. The edits made *)
(* from reports are not kept: `wrong` names each rule that one broke.     *)
(***************************************************************************)
EXTENDS Naturals, Sequences

CONSTANTS
    MaxRuns,     \* How many runs the user starts in each document.
    MaxChanges,  \* How many changes, echoes and refusals the plugin makes.
    MaxEdits,    \* How many edits, undos and redos the user makes.
    MaxDocs      \* How many documents are opened, one after another.

ASSUME /\ MaxRuns \in Nat \ {0}
       /\ MaxChanges \in Nat
       /\ MaxEdits \in Nat
       /\ MaxDocs \in Nat \ {0}

None == 0
Val == 0..(MaxChanges + MaxEdits + MaxDocs)
Voice == [v : Val, h : Val]
First == [v |-> 0, h |-> 0]

(* An order is a voice to load, `full` when its state differs from the     *)
(* voice before, or a capture, which compares with the settled state       *)
(* unless `compare` is false.                                              *)
Order == [kind : {"voice", "capture"}, number : Nat, voice : Voice,
          full : BOOLEAN, compare : BOOLEAN]

(* A report has the document and the run of its host, and the settings     *)
(* number that the plugin had, if the UI reads it. `echo` and `copy` are   *)
(* not seen by the UI: they mark the report of a value that the plugin was *)
(* just sent and a report said a second time, for the invariants.          *)
Kinds == {"change", "gesture", "done", "captured", "unchanged", "refused", "ended"}
Report == [kind : Kinds, doc : Nat, run : Nat, number : Nat, voice : Voice,
           ask : Nat, echo : BOOLEAN, copy : BOOLEAN]

Rules == {"another", "twice", "redo", "stale"}

VARIABLES
    doc,         \* The document that the window has open.
    project,     \* The voice of the plugin in the project.
    past,        \* The voices that undo goes back to, the last last.
    future,      \* The voices that redo goes to, the next first.
    steps,       \* The edits, undos and redos so far.
    fresh,       \* The last new value.
    run,         \* The run of the UI, or None if it has none.
    runs,        \* The runs started in this document.
    sent,        \* The number of the last settings that the UI sent.
    asks,        \* The number of the last capture that the UI asked for.
    has,        \* The voice that the UI last sent.
    pending,     \* Whether the UI must capture a change.
    asked,       \* The capture that the UI waits for: "none", "auto" or "keep".
    force,       \* Whether the next capture must not compare.
    offer,       \* Whether the window shows `Keep settings` with a reason.
    comparable,  \* Whether two saves of the run gave the same bytes.
    alive,       \* Whether the host runs.
    hostDoc,     \* The document and the run of the host.
    hostRun,
    plugin,      \* The voice that the plugin has.
    number,      \* The settings number that the plugin has.
    settled,     \* The state that the host saved after its last load or capture.
    dirty,       \* Whether the plugin changed since then.
    lost,        \* Whether a report did not fit, and its loss is not told yet.
    changes,     \* The changes, echoes and refusals of the plugin so far.
    resent,      \* Whether the host has said a capture twice.
    orders,      \* The queue from the UI to the host.
    reports,     \* The queue from the host to the UI.
    wrong,       \* The rules that an edit made from a report broke.
    owed         \* A change came while a capture was asked, and no capture since.

edit == <<doc, project, past, future, steps, fresh>>
ui == <<run, runs, sent, asks, has,pending, asked, force, offer, comparable>>
host == <<alive, hostDoc, hostRun, plugin, number, settled, dirty, lost, changes, resent>>
queues == <<orders, reports>>
ghost == <<wrong, owed>>
vars == <<edit, ui, host, queues, ghost>>

Init ==
    /\ doc = 1
    /\ project = First
    /\ past = <<>>
    /\ future = <<>>
    /\ steps = 0
    /\ fresh = 0
    /\ run = 1
    /\ runs = 1
    /\ sent = 1
    /\ asks = 0
    /\ has = First
    /\ pending = FALSE
    /\ asked = "none"
    /\ force = FALSE
    /\ offer = FALSE
    /\ comparable \in BOOLEAN
    /\ alive = TRUE
    /\ hostDoc = 1
    /\ hostRun = 1
    /\ plugin = First
    /\ number = 1
    /\ settled = First
    /\ dirty = FALSE
    /\ lost = FALSE
    /\ changes = 0
    /\ resent = FALSE
    /\ orders = <<>>
    /\ reports = <<>>
    /\ wrong = {}
    /\ owed = FALSE

TypeOK ==
    /\ doc \in 1..MaxDocs
    /\ project \in Voice /\ has \in Voice /\ plugin \in Voice /\ settled \in Voice
    /\ past \in Seq(Voice) /\ future \in Seq(Voice)
    /\ run \in 0..MaxRuns /\ runs \in 0..MaxRuns /\ hostRun \in 0..MaxRuns
    /\ asked \in {"none", "auto", "keep"}
    /\ {pending, force, offer, comparable, alive, dirty, lost, resent, owed} \subseteq BOOLEAN
    /\ orders \in Seq(Order)
    /\ reports \in Seq(Report)
    /\ wrong \subseteq Rules

(* A report of the host. *)
Say(kind, n, voice, echo) ==
    [kind |-> kind, doc |-> hostDoc, run |-> hostRun, number |-> n,
     voice |-> voice, ask |-> 0, echo |-> echo, copy |-> FALSE]

(* The host's answer to the capture that it was asked for first. *)
Answer(kind, n, voice) == [Say(kind, n, voice, FALSE) EXCEPT !.ask = Head(orders).number]

Changed == Say("change", 0, First, FALSE)

(* The report of the loss of a report, before any answer. *)
Loss == IF lost THEN <<Changed>> ELSE <<>>

(* The UI's flags for a run that it has no more. *)
Forget ==
    /\ pending' = FALSE
    /\ asked' = "none"
    /\ force' = FALSE
    /\ offer' = FALSE
    /\ owed' = FALSE

(* The UI sends an order to its run. One to a host that has gone is lost.  *)
Send(order) ==
    orders' = IF alive /\ hostDoc = doc /\ hostRun = run
              THEN Append(orders, order)
              ELSE orders

(* A capture has its own number, which its answer has too. *)
Capture(compare) ==
    /\ asks' = asks + 1
    /\ Send([kind |-> "capture", number |-> asks + 1, voice |-> First, full |-> FALSE,
             compare |-> compare])

(* The answer to the capture that the UI waits for. *)
Asked(r) == asked # "none" /\ r.ask = asks

---------------------------------------------------------------------------
(* The user *)

(* An edit sets a value or the state, also from an agent or a proposal. *)
Edit ==
    /\ steps < MaxEdits
    /\ \E new \in {[project EXCEPT !.v = fresh + 1], [project EXCEPT !.h = fresh + 1]} :
        project' = new
    /\ past' = Append(past, project)
    /\ future' = <<>>
    /\ steps' = steps + 1
    /\ fresh' = fresh + 1
    /\ UNCHANGED <<doc, ui, host, queues, ghost>>

Undo ==
    /\ steps < MaxEdits
    /\ past # <<>>
    /\ project' = past[Len(past)]
    /\ past' = SubSeq(past, 1, Len(past) - 1)
    /\ future' = <<project>> \o future
    /\ steps' = steps + 1
    /\ UNCHANGED <<doc, fresh, ui, host, queues, ghost>>

Redo ==
    /\ steps < MaxEdits
    /\ future # <<>>
    /\ project' = Head(future)
    /\ future' = Tail(future)
    /\ past' = Append(past, project)
    /\ steps' = steps + 1
    /\ UNCHANGED <<doc, fresh, ui, host, queues, ghost>>

(* Another document ends the run, whose reports may still come. *)
OpenAnother ==
    /\ doc < MaxDocs
    /\ doc' = doc + 1
    /\ project' = [v |-> fresh + 1, h |-> fresh + 1]
    /\ fresh' = fresh + 1
    /\ past' = <<>>
    /\ future' = <<>>
    /\ run' = None
    /\ runs' = 0
    /\ alive' = FALSE
    /\ orders' = <<>>
    /\ Forget
    /\ UNCHANGED <<steps, sent, asks, has, comparable, hostDoc, hostRun, plugin,
                   number, settled, dirty, lost, changes, resent, reports, wrong>>

(* `Unload`, or a run that the UI ends to start a new one. The UI does not *)
(* wait for the host, whose reports may still come.                        *)
Unload ==
    /\ run # None
    /\ run' = None
    /\ alive' = FALSE
    /\ orders' = <<>>
    /\ Forget
    /\ UNCHANGED <<edit, runs, sent, asks, has, comparable, hostDoc, hostRun, plugin,
                   number, settled, dirty, lost, changes, resent, reports, wrong>>

(* `Load`, or the start again of a run that ended. It plays the project's  *)
(* voice with the settings number that the UI sent last.                   *)
NewRun ==
    /\ run = None
    /\ ~alive
    /\ runs < MaxRuns
    /\ runs' = runs + 1
    /\ run' = runs + 1
    /\ has' = project
    /\ Forget
    /\ comparable' \in BOOLEAN
    /\ alive' = TRUE
    /\ hostDoc' = doc
    /\ hostRun' = runs + 1
    /\ plugin' = project
    /\ number' = sent
    /\ settled' = IF comparable' THEN project ELSE First
    /\ dirty' = FALSE
    /\ lost' = FALSE
    /\ orders' = <<>>
    /\ UNCHANGED <<edit, sent, asks, changes, resent, reports, wrong>>

(* The user asks to keep what the window offers. *)
Keep ==
    /\ run # None
    /\ offer
    /\ asked = "none"
    /\ asks < MaxChanges + MaxEdits
    /\ asked' = "keep"
    /\ Capture(FALSE)
    /\ pending' = FALSE
    /\ force' = FALSE
    /\ offer' = FALSE
    /\ owed' = FALSE
    /\ UNCHANGED <<edit, run, runs, sent, has, comparable, host, reports, wrong>>

---------------------------------------------------------------------------
(* The UI *)

(* The UI sends the project's voice after an edit, undo or redo. *)
SendVoice ==
    /\ run # None
    /\ has # project
    /\ sent' = sent + 1
    /\ has' = project
    /\ Send([kind |-> "voice", number |-> sent + 1, voice |-> project,
             full |-> project.h # has.h, compare |-> FALSE])
    /\ UNCHANGED <<edit, run, runs, asks, pending, asked, force, offer, comparable,
                   host, reports, ghost>>

(* After a quiet second, the UI asks to capture a change. A plugin whose   *)
(* saves differ needs `Keep` instead. The window sends each edit at once,  *)
(* so it never asks while one waits to be sent.                            *)
AskCapture ==
    /\ run # None
    /\ comparable
    /\ pending
    /\ has = project
    /\ asked = "none"
    /\ asked' = "auto"
    /\ Capture(~force)
    /\ pending' = FALSE
    /\ force' = FALSE
    /\ owed' = FALSE
    /\ UNCHANGED <<edit, run, runs, sent, has, offer, comparable, host,
                   reports, wrong>>

Current(r) == run # None /\ r.doc = doc /\ r.run = run

(* An edit made from report `r`, which the run has already. `wrong` gets   *)
(* each rule that it breaks.                                               *)
PluginEdit(new, r, kind) ==
    LET waiting == has # project \/ \E i \in 1..Len(orders) : orders[i].kind = "voice"
        background == r.echo \/ (kind = "state" /\ asked # "keep")
    IN /\ project' = new
       /\ past' = Append(past, project)
       /\ future' = <<>>
       /\ has' = new
       /\ wrong' = wrong
             \cup (IF r.doc # doc \/ r.run # run \/ r.number # sent THEN {"another"} ELSE {})
             \cup (IF r.copy THEN {"twice"} ELSE {})
             \cup (IF background /\ future # <<>> THEN {"redo"} ELSE {})
             \cup (IF kind = "state" /\ (waiting \/ r.number # sent) THEN {"stale"} ELSE {})

(* A change that the UI cannot make an edit of now. *)
Unsure ==
    IF comparable
    THEN /\ pending' = TRUE
         /\ offer' = offer
    ELSE /\ pending' = pending
         /\ offer' = TRUE

(* What is old or needs nothing: a report of another document or run, a   *)
(* run's `done`, and an answer that the UI did not ask for.                *)
Drop ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN \/ ~Current(r)
          \/ r.kind = "done"
          \/ r.kind \in {"captured", "unchanged", "refused"} /\ ~Asked(r)
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<edit, ui, host, orders, ghost>>

HearChange ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN /\ Current(r)
          /\ r.kind = "change"
    /\ reports' = Tail(reports)
    /\ Unsure
    /\ owed' = (owed \/ asked # "none")
    /\ UNCHANGED <<edit, run, runs, sent, asks, has, asked, force, comparable, host,
                   orders, wrong>>

(* A clean gesture of one value becomes one edit if the plugin had the     *)
(* latest settings, and the project has nothing that the run lacks.        *)
HearGesture ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN /\ Current(r)
          /\ r.kind = "gesture"
          /\ IF r.number = sent /\ has = project
             THEN /\ IF r.voice.v = project.v
                     THEN UNCHANGED <<past, future, project, has, wrong>>
                     ELSE PluginEdit([project EXCEPT !.v = r.voice.v], r, "gesture")
                  /\ UNCHANGED <<pending, offer>>
             ELSE /\ Unsure
                  /\ UNCHANGED <<past, future, project, has, wrong>>
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<doc, steps, fresh, run, runs, sent, asks, asked, force, comparable,
                   host, orders, owed>>

(* A captured state becomes one edit if it is of the latest settings, the *)
(* project has nothing that the run lacks, and the edit takes no redo away *)
(* unless the user asked with `Keep`. An old one is captured again without *)
(* a comparison, since the host has settled on it.                         *)
HearCapture ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
           latest == r.number = sent /\ has = project
       IN /\ Current(r)
          /\ r.kind = "captured"
          /\ Asked(r)
          /\ IF r.voice = project
             THEN UNCHANGED <<past, future, project, has, wrong, pending, force, offer>>
             ELSE IF latest /\ (asked = "keep" \/ future = <<>>)
             THEN /\ PluginEdit(r.voice, r, "state")
                  /\ UNCHANGED <<pending, force, offer>>
             ELSE IF latest
             THEN /\ offer' = TRUE
                  /\ UNCHANGED <<past, future, project, has, wrong, pending, force>>
             ELSE /\ Unsure
                  /\ force' = comparable
                  /\ UNCHANGED <<past, future, project, has, wrong>>
    /\ asked' = "none"
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<doc, steps, fresh, run, runs, sent, asks, comparable, host, orders,
                   owed>>

HearUnchanged ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN /\ Current(r)
          /\ r.kind = "unchanged"
          /\ Asked(r)
    /\ asked' = "none"
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<edit, run, runs, sent, asks, has, pending, force, offer, comparable,
                   host, orders, ghost>>

(* A save that failed leaves the change, and offers `Keep` to try again. *)
(* The host may have settled on the state that it could not store.       *)
HearRefused ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN /\ Current(r)
          /\ r.kind = "refused"
          /\ Asked(r)
    /\ asked' = "none"
    /\ offer' = TRUE
    /\ force' = TRUE
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<edit, run, runs, sent, asks, has, pending, comparable, host,
                   orders, ghost>>

HearEnded ==
    /\ reports # <<>>
    /\ LET r == Head(reports)
       IN /\ Current(r)
          /\ r.kind = "ended"
    /\ run' = None
    /\ Forget
    /\ reports' = Tail(reports)
    /\ UNCHANGED <<edit, runs, sent, asks, has, comparable, host, orders, wrong>>

---------------------------------------------------------------------------
(* The host and the run's thread *)

(* The host loads a voice: the whole state, or only the values. Its       *)
(* plugin may report the values as a gesture of the settings before. It   *)
(* tells a loss, says that it is done, and then saves the settled state,  *)
(* unless the plugin had changed before, which a capture must find.       *)
LoadVoice ==
    /\ alive
    /\ orders # <<>>
    /\ Head(orders).kind = "voice"
    /\ LET o == Head(orders)
           loaded == IF o.full THEN o.voice ELSE [plugin EXCEPT !.v = o.voice.v]
           echoes == {<<>>} \cup
               (IF changes < MaxChanges /\ loaded.v # plugin.v
                THEN {<<Say("gesture", number, loaded, TRUE)>>}
                ELSE {})
       IN \E echo \in echoes :
            /\ reports' = reports \o echo \o Loss \o <<Say("done", 0, First, FALSE)>>
            /\ changes' = changes + Len(echo)
            /\ plugin' = loaded
            /\ number' = o.number
            /\ settled' = IF ~comparable THEN First
                          ELSE IF o.full \/ ~dirty THEN loaded ELSE settled
            /\ dirty' = (dirty /\ ~o.full)
    /\ lost' = FALSE
    /\ orders' = Tail(orders)
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, resent, ghost>>

(* The plugin changes a value in a clean gesture. *)
PluginGesture ==
    /\ alive
    /\ changes < MaxChanges
    /\ plugin' = [plugin EXCEPT !.v = fresh + 1]
    /\ fresh' = fresh + 1
    /\ changes' = changes + 1
    /\ dirty' = comparable
    /\ reports' = Append(reports, Say("gesture", number, plugin', FALSE))
    /\ UNCHANGED <<doc, project, past, future, steps, ui, alive, hostDoc, hostRun,
                   number, settled, lost, resent, orders, ghost>>

(* The plugin changes something else, and reports it. *)
PluginChange ==
    /\ alive
    /\ changes < MaxChanges
    /\ plugin' = [plugin EXCEPT !.h = fresh + 1]
    /\ fresh' = fresh + 1
    /\ changes' = changes + 1
    /\ dirty' = comparable
    /\ reports' = Append(reports, Changed)
    /\ UNCHANGED <<doc, project, past, future, steps, ui, alive, hostDoc, hostRun,
                   number, settled, lost, resent, orders, ghost>>

(* The same, but the report does not fit, which marks the loss. *)
LoseReport ==
    /\ alive
    /\ changes < MaxChanges
    /\ plugin' = [plugin EXCEPT !.h = fresh + 1]
    /\ fresh' = fresh + 1
    /\ changes' = changes + 1
    /\ dirty' = comparable
    /\ lost' = TRUE
    /\ UNCHANGED <<doc, project, past, future, steps, ui, alive, hostDoc, hostRun,
                   number, settled, resent, queues, ghost>>

(* The plugin reports a change that changed nothing, such as a value that *)
(* it was sent.                                                            *)
Echo ==
    /\ alive
    /\ changes < MaxChanges
    /\ changes' = changes + 1
    /\ reports' = Append(reports, Changed)
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, plugin, number, settled,
                   dirty, lost, resent, orders, ghost>>

(* The host's main thread tells a loss as a change. *)
Flush ==
    /\ alive
    /\ lost
    /\ lost' = FALSE
    /\ reports' = reports \o Loss
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, plugin, number, settled,
                   dirty, changes, resent, orders, ghost>>

(* The run saves the state, after it has told a loss. It answers that the *)
(* state is the settled one, if it may compare and the saves are           *)
(* comparable, or gives it. Either way that state is now settled.          *)
SaveState ==
    /\ alive
    /\ orders # <<>>
    /\ Head(orders).kind = "capture"
    /\ LET same == Head(orders).compare /\ comparable /\ settled = plugin
           answer == IF same THEN Answer("unchanged", 0, First)
                     ELSE Answer("captured", number, plugin)
       IN reports' = reports \o Loss \o <<answer>>
    /\ settled' = IF comparable THEN plugin ELSE First
    /\ dirty' = FALSE
    /\ lost' = FALSE
    /\ orders' = Tail(orders)
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, plugin, number, changes,
                   resent, ghost>>

(* The save fails: the plugin refuses, or the state cannot be stored. The *)
(* host may have settled on it already.                                   *)
RefuseCapture ==
    /\ alive
    /\ changes < MaxChanges
    /\ orders # <<>>
    /\ Head(orders).kind = "capture"
    /\ reports' = reports \o Loss \o <<Answer("refused", 0, First)>>
    /\ changes' = changes + 1
    /\ \E s \in IF comparable THEN {settled, plugin} ELSE {First} : settled' = s
    /\ dirty' = FALSE
    /\ lost' = FALSE
    /\ orders' = Tail(orders)
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, plugin, number, resent, ghost>>

(* A captured state is said twice. *)
Resend ==
    /\ alive
    /\ ~resent
    /\ \E i \in 1..Len(reports) :
        /\ reports[i].kind = "captured"
        /\ reports' = Append(reports, [reports[i] EXCEPT !.copy = TRUE])
    /\ resent' = TRUE
    /\ UNCHANGED <<edit, ui, alive, hostDoc, hostRun, plugin, number, settled,
                   dirty, lost, changes, orders, ghost>>

(* The host crashes or hangs, and its run's thread says that it ended. *)
Crash ==
    /\ alive
    /\ alive' = FALSE
    /\ orders' = <<>>
    /\ reports' = Append(reports, Say("ended", 0, First, FALSE))
    /\ UNCHANGED <<edit, ui, hostDoc, hostRun, plugin, number, settled, dirty,
                   lost, changes, resent, ghost>>

---------------------------------------------------------------------------

Environment ==
    \/ Edit \/ Undo \/ Redo \/ OpenAnother \/ Unload \/ NewRun \/ Keep
    \/ PluginGesture \/ PluginChange \/ LoseReport \/ Echo \/ RefuseCapture
    \/ Resend \/ Crash

Progress ==
    \/ SendVoice \/ AskCapture \/ Drop \/ HearChange \/ HearGesture
    \/ HearCapture \/ HearUnchanged \/ HearRefused \/ HearEnded
    \/ LoadVoice \/ Flush \/ SaveState

Next == Environment \/ Progress

(* Every thread goes on, but the user, the plugin and a crash need not. A *)
(* host that hangs is a crash: its thread ends the wait. Each step has its *)
(* own fairness, so that no user's click can starve one of them.          *)
Fairness ==
    /\ WF_vars(SendVoice) /\ WF_vars(AskCapture) /\ WF_vars(Drop)
    /\ WF_vars(HearChange) /\ WF_vars(HearGesture) /\ WF_vars(HearCapture)
    /\ WF_vars(HearUnchanged) /\ WF_vars(HearRefused) /\ WF_vars(HearEnded)
    /\ WF_vars(LoadVoice) /\ WF_vars(Flush) /\ WF_vars(SaveState)

Spec == Init /\ [][Next]_vars /\ Fairness

---------------------------------------------------------------------------
(* Safety *)

(* News from another document, run or settings number makes no edit. *)
NoEditForAnotherDocument == "another" \notin wrong

(* One report makes at most one edit, even if it is said twice. *)
OneEditForEachResult == "twice" \notin wrong

(* Loading a voice, and its echo, never takes a redo away; nor does a     *)
(* capture that the user did not ask for.                                  *)
EchoNeverClearsRedo == "redo" \notin wrong

(* A state edit is of the latest settings sent, and no settings wait. *)
NoStaleCapture == "stale" \notin wrong

(* Once nothing is on its way, a plugin that differs from the project has *)
(* a change that the window shows with `Keep settings`.                    *)
Quiet ==
    /\ ~pending
    /\ asked = "none"
    /\ ~lost
    /\ has = project
    /\ orders = <<>>
    /\ \A i \in 1..Len(reports) :
        ~(Current(reports[i]) /\ reports[i].kind \in {"change", "gesture", "captured", "refused"})

Hosted == alive /\ Current([doc |-> hostDoc, run |-> hostRun])

NoSilentLoss == (Hosted /\ Quiet) => plugin = project \/ offer

(* A change during a capture leaves another capture to do. *)
LaterChangeWins == owed => pending \/ asked # "none" \/ offer

---------------------------------------------------------------------------
(* Progress *)

(* Once the user, the plugin and crashes stop, nothing is left to capture, *)
(* and the plugin has the project's voice, or `Keep settings` is shown.    *)
Settles ==
    <>[](Hosted => ~pending /\ asked = "none" /\ (plugin = project \/ offer))
===============================================================================
