----------------------------- MODULE PluginBlocks -----------------------------
(***************************************************************************)
(* How the app's audio thread exchanges blocks with the process that hosts *)
(* a plugin (ADR 41). The two share a ring of slots. Block number n of a   *)
(* memory, from 1, uses slot n % Slots. Each slot has two sequence words:  *)
(* the app sets `sent` to n after it has written the request, and the host *)
(* sets `done` to n after it has written the result. Nothing else says who *)
(* may touch the rest of the slot.                                         *)
(*                                                                         *)
(* In each call the app takes the result of the block it sent in the call  *)
(* before, if it is done, and sends one block. It never waits. A block     *)
(* that cannot be sent leaves `stop` set, and the next block that is sent  *)
(* tells the host to stop all notes before anything else.                  *)
(*                                                                         *)
(* In playback, a call is one exchange of a block. Many callbacks of the   *)
(* device can come between two calls.                                      *)
(*                                                                         *)
(* Each request and each result has two parts, written and read in         *)
(* separate steps, so that a torn one can be seen. What they hold is the   *)
(* number of the call that sent the block, which no other block has, even  *)
(* in the memory of another host. One key stands for all keys.             *)
(*                                                                         *)
(* A host that crashes or hangs stops taking steps, at any step. A hang    *)
(* that ends is a host that is slow. At any time between two calls the app *)
(* may go on with a new host, while the old one still runs. TLC checks     *)
(* every order of the steps, but not weak memory, which the loom tests do. *)
(*                                                                         *)
(* A value that no later step, invariant or property reads is set back to  *)
(* its first value, which keeps the number of states small. The numbers of *)
(* the calls in a slot stay, so a stale read is still seen, and a host     *)
(* that has stopped keeps its state, since invariants read it.             *)
(***************************************************************************)
EXTENDS Naturals

CONSTANTS
    Calls,  \* How many times the audio thread runs in a behavior.
    Slots,  \* The number of slots of a ring.
    Hosts   \* How many hosts are started in a behavior.

ASSUME Calls \in Nat /\ Slots \in Nat \ {0} /\ Hosts \in Nat \ {0}

None == 0
Host == 1..Hosts
Slot == 0..(Slots - 1)
SlotOf(n) == n % Slots

VARIABLES
    memory,   \* For each memory, its slots.
    wake,     \* For each memory, whether a byte waits in its wake-up pipe.
    maps,     \* For each host, the memory it maps, or None before it starts.
    host,     \* For each host, where it is and what it has read.
    stopped,  \* The hosts that have crashed or hang for good.
    current,  \* The host that the app sends to.
    app,      \* Where the audio thread is and what it keeps between calls.
    playing   \* The block that a call should play, and what it took.

vars == <<memory, wake, maps, host, stopped, current, app, playing>>

Requests == [note: {"none", "on", "off"}, stop: BOOLEAN, reset: BOOLEAN]
NoRequest == [note |-> "none", stop |-> FALSE, reset |-> FALSE]
NotPlaying == [expected |-> None, first |-> None, second |-> None]

EmptySlot ==
    [sent |-> None, done |-> None,
     first |-> None, second |-> None, request |-> NoRequest,
     resultFirst |-> None, resultSecond |-> None]

NewHost ==
    [pc |-> "wait", next |-> 1, first |-> None, second |-> None,
     sounding |-> FALSE]

(* The audio thread's state for a new memory. No block is due, so it does  *)
(* not matter any more when the last seek was.                             *)
NewEnd(old) ==
    [old EXCEPT !.next = 1, !.previous = None, !.previousCall = None,
                !.stop = FALSE, !.reset = FALSE, !.since = 1]

Init ==
    /\ memory = [m \in Host |-> [s \in Slot |-> EmptySlot]]
    /\ wake = [m \in Host |-> FALSE]
    /\ maps = [h \in Host |-> IF h = 1 THEN 1 ELSE None]
    /\ host = [h \in Host |-> NewHost]
    /\ stopped = {}
    /\ current = 1
    /\ app = [pc |-> "idle", call |-> 0, next |-> 1,
              previous |-> None, previousCall |-> None,
              stop |-> FALSE, reset |-> FALSE,
              note |-> "none", sounding |-> FALSE, since |-> 1]
    /\ playing = NotPlaying

Memory == maps[current]
At(n) == memory[Memory][SlotOf(n)]

-------------------------------------------------------------------------------
(* The app's audio thread. *)

(* A call starts. The song may start or end its note in the block, and the *)
(* user may have moved the playhead. A seek drops the result that is due,  *)
(* since it is from before the seek, and resets the plugin.                *)
Begin(note, seek) ==
    /\ app.pc = "idle"
    /\ app.call < Calls
    /\ note = "on" => ~app.sounding
    /\ note = "off" => app.sounding
    \* A seek stops the note of the song that sounds.
    /\ seek => note # "off"
    /\ app' = [app EXCEPT
          !.pc = "take",
          !.call = @ + 1,
          !.note = note,
          !.sounding = note = "on" \/ (@ /\ note # "off" /\ ~seek),
          !.reset = @ \/ seek,
          !.previous = IF seek THEN None ELSE @,
          !.since = IF seek THEN app.call + 1 ELSE @]
    /\ playing' = NotPlaying
    /\ UNCHANGED <<memory, wake, maps, host, stopped, current>>

(* The result is taken only if the host says that exactly this block is    *)
(* done. A late one is silence.                                            *)
Take ==
    /\ app.pc = "take"
    /\ LET ready == app.previous # None /\ At(app.previous).done = app.previous
       IN app' = [app EXCEPT !.pc = IF ready THEN "read first" ELSE "check"]
    /\ UNCHANGED <<memory, wake, maps, host, stopped, current, playing>>

ReadFirst ==
    /\ app.pc = "read first"
    /\ playing' = [playing EXCEPT !.first = At(app.previous).resultFirst]
    /\ app' = [app EXCEPT !.pc = "read second"]
    /\ UNCHANGED <<memory, wake, maps, host, stopped, current>>

ReadSecond ==
    /\ app.pc = "read second"
    /\ playing' = [playing EXCEPT !.second = At(app.previous).resultSecond,
                                  !.expected = app.previousCall]
    /\ app' = [app EXCEPT !.pc = "check"]
    /\ UNCHANGED <<memory, wake, maps, host, stopped, current>>

(* The slot is free once the host has done the last block sent in it. When *)
(* it is not, this block is not sent, and the notes must stop before the   *)
(* next one that is. What was played was checked in the state before this  *)
(* step. After a block that is not sent, none is due, so neither its note  *)
(* nor the last seek matters.                                              *)
Check ==
    /\ app.pc = "check"
    /\ IF At(app.next).done = At(app.next).sent
         THEN app' = [app EXCEPT !.pc = "write first"]
         ELSE app' = [app EXCEPT !.pc = "idle", !.stop = TRUE,
                                 !.previous = None, !.previousCall = None,
                                 !.note = "none", !.since = 1]
    /\ playing' = NotPlaying
    /\ UNCHANGED <<memory, wake, maps, host, stopped, current>>

WriteFirst ==
    /\ app.pc = "write first"
    /\ memory' = [memory EXCEPT ![Memory][SlotOf(app.next)].first = app.call]
    /\ app' = [app EXCEPT !.pc = "write second"]
    /\ UNCHANGED <<wake, maps, host, stopped, current, playing>>

WriteSecond ==
    /\ app.pc = "write second"
    /\ memory' = [memory EXCEPT
          ![Memory][SlotOf(app.next)].second = app.call,
          ![Memory][SlotOf(app.next)].request =
              [note |-> app.note, stop |-> app.stop, reset |-> app.reset]]
    /\ app' = [app EXCEPT !.pc = "send"]
    /\ UNCHANGED <<wake, maps, host, stopped, current, playing>>

(* The note is in the request by now. The block that is due from here on   *)
(* is this one, which the last seek was not after.                         *)
Send ==
    /\ app.pc = "send"
    /\ memory' = [memory EXCEPT ![Memory][SlotOf(app.next)].sent = app.next]
    /\ app' = [app EXCEPT !.pc = "wake", !.stop = FALSE, !.reset = FALSE,
                          !.previous = app.next, !.previousCall = app.call,
                          !.next = @ + 1, !.note = "none", !.since = 1]
    /\ UNCHANGED <<wake, maps, host, stopped, current, playing>>

(* The pipe holds one byte here, the hardest case: a byte written to a     *)
(* full pipe is lost.                                                      *)
Wake ==
    /\ app.pc = "wake"
    /\ wake' = [wake EXCEPT ![Memory] = TRUE]
    /\ app' = [app EXCEPT !.pc = "idle"]
    /\ UNCHANGED <<memory, maps, host, stopped, current, playing>>

InCall ==
    \/ Take \/ ReadFirst \/ ReadSecond \/ Check
    \/ WriteFirst \/ WriteSecond \/ Send \/ Wake

(* The app goes on with a new host and a new memory. The old host may      *)
(* still run. The new plugin has no note that sounds.                      *)
Replace ==
    /\ app.pc = "idle"
    /\ current < Hosts
    /\ current' = current + 1
    /\ maps' = [maps EXCEPT ![current + 1] = current + 1]
    /\ app' = NewEnd(app)
    /\ playing' = NotPlaying
    /\ UNCHANGED <<memory, wake, host, stopped>>

-------------------------------------------------------------------------------
(* The host's audio thread. *)

Runs(h) == maps[h] # None /\ h \notin stopped
Block(h) == memory[maps[h]][SlotOf(host[h].next)]

(* The host empties the pipe before it looks for blocks, so a byte that is *)
(* lost because the pipe is full stands before a look that has not begun.  *)
Wait(h) ==
    /\ Runs(h) /\ host[h].pc = "wait" /\ wake[maps[h]]
    /\ wake' = [wake EXCEPT ![maps[h]] = FALSE]
    /\ host' = [host EXCEPT ![h].pc = "look"]
    /\ UNCHANGED <<memory, maps, stopped, current, app, playing>>

Look(h) ==
    /\ Runs(h) /\ host[h].pc = "look"
    /\ host' = [host EXCEPT ![h].pc =
          IF Block(h).sent = host[h].next THEN "get first" ELSE "wait"]
    /\ UNCHANGED <<memory, wake, maps, stopped, current, app, playing>>

GetFirst(h) ==
    /\ Runs(h) /\ host[h].pc = "get first"
    /\ host' = [host EXCEPT ![h].first = Block(h).first,
                            ![h].pc = "get second"]
    /\ UNCHANGED <<memory, wake, maps, stopped, current, app, playing>>

(* The plugin processes the block. A reset or a stop comes before the      *)
(* events of the block.                                                    *)
GetSecond(h) ==
    /\ Runs(h) /\ host[h].pc = "get second"
    /\ LET request == Block(h).request
           before == host[h].sounding /\ ~request.stop /\ ~request.reset
       IN host' = [host EXCEPT
             ![h].second = Block(h).second,
             ![h].sounding =
                 request.note = "on" \/ (before /\ request.note # "off"),
             ![h].pc = "put first"]
    /\ UNCHANGED <<memory, wake, maps, stopped, current, app, playing>>

PutFirst(h) ==
    /\ Runs(h) /\ host[h].pc = "put first"
    /\ memory' = [memory EXCEPT
          ![maps[h]][SlotOf(host[h].next)].resultFirst = host[h].first]
    /\ host' = [host EXCEPT ![h].pc = "put second"]
    /\ UNCHANGED <<wake, maps, stopped, current, app, playing>>

PutSecond(h) ==
    /\ Runs(h) /\ host[h].pc = "put second"
    /\ memory' = [memory EXCEPT
          ![maps[h]][SlotOf(host[h].next)].resultSecond = host[h].second]
    /\ host' = [host EXCEPT ![h].pc = "finish"]
    /\ UNCHANGED <<wake, maps, stopped, current, app, playing>>

(* What the host has read is of no use after this. Neither are the events  *)
(* in the slot: the app writes them again before the next block is sent in *)
(* it, and NoNoteOffIsLost reads them only in a block that is not done.    *)
Finish(h) ==
    /\ Runs(h) /\ host[h].pc = "finish"
    /\ memory' = [memory EXCEPT
          ![maps[h]][SlotOf(host[h].next)].done = host[h].next,
          ![maps[h]][SlotOf(host[h].next)].request = NoRequest]
    /\ host' = [host EXCEPT ![h].pc = "look", ![h].next = @ + 1,
                            ![h].first = None, ![h].second = None]
    /\ UNCHANGED <<wake, maps, stopped, current, app, playing>>

HostStep(h) ==
    \/ Wait(h) \/ Look(h) \/ GetFirst(h) \/ GetSecond(h)
    \/ PutFirst(h) \/ PutSecond(h) \/ Finish(h)

Stop(h) ==
    /\ Runs(h)
    /\ stopped' = stopped \union {h}
    /\ UNCHANGED <<memory, wake, maps, host, current, app, playing>>

-------------------------------------------------------------------------------
Next ==
    \/ \E note \in {"none", "on", "off"}, seek \in BOOLEAN : Begin(note, seek)
    \/ InCall
    \/ Replace
    \/ \E h \in Host : HostStep(h) \/ Stop(h)

(* A call that has begun goes on to its end, and a host that has not       *)
(* stopped goes on. Nothing says that another call begins, that the app    *)
(* replaces a host or that a host stops.                                   *)
Fairness ==
    /\ WF_vars(InCall)
    /\ \A h \in Host : WF_vars(HostStep(h))

Spec == Init /\ [][Next]_vars /\ Fairness

-------------------------------------------------------------------------------
TypeOK ==
    /\ \A m \in Host, s \in Slot :
          /\ memory[m][s].sent \in 0..Calls
          /\ memory[m][s].done \in 0..Calls
          /\ memory[m][s].request \in Requests
    /\ wake \in [Host -> BOOLEAN]
    /\ maps \in [Host -> {None} \union Host]
    /\ stopped \subseteq Host
    /\ current \in Host
    /\ app.call \in 0..Calls
    /\ app.next \in 1..(Calls + 1)

(* A step of the app is always possible in a call, whatever the host does, *)
(* so the audio thread never waits for it.                                 *)
NeverWaits == app.pc # "idle" => ENABLED InCall

(* While the app reads a result, no host writes to its slot, whatever      *)
(* memory that host was given.                                             *)
NoResultTakenWhileWritten ==
    app.pc \in {"read first", "read second"} =>
        \A h \in Host :
            ~(/\ maps[h] = Memory
              /\ host[h].pc \in {"put first", "put second", "finish"}
              /\ SlotOf(host[h].next) = SlotOf(app.previous))

(* While the app writes a request, no host uses its slot. *)
NoRequestWrittenWhileUsed ==
    app.pc \in {"write first", "write second", "send"} =>
        \A h \in Host :
            ~(/\ maps[h] = Memory
              /\ host[h].pc \notin {"wait", "look"}
              /\ SlotOf(host[h].next) = SlotOf(app.next))

(* The host reads whole requests. *)
RequestsAreWhole ==
    \A h \in Host :
        host[h].pc \in {"put first", "put second", "finish"} =>
            host[h].first = host[h].second

(* What is played is the result of the block that is due, and whole. *)
PlaysTheBlockThatIsDue ==
    playing.expected # None =>
        playing.first = playing.expected /\ playing.second = playing.expected

(* Nothing from before the last seek is played. *)
PlaysNothingFromBeforeASeek ==
    playing.expected # None => playing.expected >= app.since

(* When a note sounds in the plugin that does not sound in the song, what  *)
(* ends it is on its way: in a block that the host has not done, or before *)
(* the next block that is sent. So no note-off is lost for good.           *)
NoNoteOffIsLost ==
    (app.pc = "idle" /\ host[current].sounding /\ ~app.sounding) =>
        \/ app.stop
        \/ app.reset
        \/ \E s \in Slot :
              LET slot == memory[Memory][s]
              IN /\ slot.sent # slot.done
                 /\ \/ slot.request.note = "off"
                    \/ slot.request.stop
                    \/ slot.request.reset

(* No host but the current one can reach the memory that the app uses. *)
OldHostsCannotReachTheMemory ==
    \A h \in Host \ {current} : maps[h] # Memory

(* A host that does not stop does every block it was sent, even when the   *)
(* byte that announced it was lost.                                        *)
EveryBlockIsDone ==
    \A h \in Host, s \in Slot :
        (maps[h] = h /\ memory[h][s].sent # memory[h][s].done) ~>
            (memory[h][s].sent = memory[h][s].done \/ h \in stopped)

(* A call that has begun ends, whatever the hosts do. *)
EveryCallEnds == (app.pc # "idle") ~> (app.pc = "idle")
===============================================================================
