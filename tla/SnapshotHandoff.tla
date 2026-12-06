---------------------------- MODULE SnapshotHandoff ----------------------------
(***************************************************************************)
(* How the UI thread hands snapshots of the project to the audio thread    *)
(* during playback (ADR 18), and how the snapshots share the states of the *)
(* tracks (ADR 39). The audio thread must never wait, allocate or free, so *)
(* it only takes a snapshot from a slot and gives the one it played back   *)
(* through a bounded queue, and the UI thread frees it there. The UI       *)
(* thread frees a state with the last snapshot that refers to it.          *)
(*                                                                         *)
(* A snapshot is an opaque number: what it holds is the Lean model's       *)
(* (ADR 17), except for the states it refers to. Snapshots are numbered in *)
(* the order the UI publishes them.                                        *)
(***************************************************************************)
EXTENDS Naturals, Integers, Sequences, FiniteSets

CONSTANTS
    Snapshots,  \* How many snapshots the UI publishes in a behavior.
    Capacity,   \* The length of the queue of retired snapshots.
    Tracks      \* How many places for a track a project has.

ASSUME Snapshots \in Nat /\ Capacity \in Nat \ {0} /\ Tracks \in Nat

None == 0
Snapshot == 1..Snapshots
Track == 1..Tracks

(* A state is its track with its address. An address is used again after   *)
(* the state there was freed. Living snapshots are in the slot, taken,     *)
(* playing, in the queue or not yet published, so there are enough.        *)
State == Track \X (1..(Capacity + 4))

VARIABLES
    published,  \* The last snapshot the UI published.
    slot,       \* The snapshot waiting for the audio thread, or None.
    playing,    \* The snapshot the audio thread plays, or None.
    retired,    \* The queue from the audio thread back to the UI thread.
    freed,      \* The snapshots the UI thread has freed.
    audio,      \* Where the audio thread is in its block.
    taken,      \* The snapshot the audio thread has swapped out, or None.
    states,     \* The states that each living snapshot refers to.
    allocated,  \* How often each state was made, less how often it was freed.
    building,   \* Whether the UI has made a snapshot it has not published.
    making,     \* The states that the UI makes for that snapshot.
    known,      \* The state the UI remembers for each track, at most one.
                \* This does not keep it alive.
    left,       \* The living states whose tracks have left the project.
    todo,       \* The states the audio thread has yet to play in this block.
    held,       \* The state the audio thread has taken, at most one.
    flags       \* The states whose flag is set.

handoff == <<published, slot, playing, retired, freed, taken>>
ui == <<building, making, known>>
block == <<audio, todo, held, flags>>
vars == <<handoff, ui, block, states, allocated, left>>

Init ==
    /\ published = None
    /\ slot = None
    /\ playing = None
    /\ retired = <<>>
    /\ freed = {}
    /\ audio = "idle"
    /\ taken = None
    /\ states = [s \in Snapshot |-> {}]
    /\ allocated = [x \in State |-> 0]
    /\ building = FALSE
    /\ making = {}
    /\ known = [t \in Track |-> {}]
    /\ left = {}
    /\ todo = {}
    /\ held = {}
    /\ flags = {}

StatesOf(s) == IF s = None THEN {} ELSE states[s]

Alive(x) == allocated[x] = 1

(* The UI frees the snapshot `s`, if any, and the states that no other     *)
(* snapshot refers to.                                                     *)
FreeStates(s) ==
    LET last == StatesOf(s) \ UNION {states[o] : o \in Snapshot \ {s}}
    IN  /\ states' = [states EXCEPT ![s] = {}]
        /\ allocated' =
            [x \in State |-> allocated[x] - (IF x \in last THEN 1 ELSE 0)]
        /\ left' = left \ last

(* An edit removes the track `t`. Another track may take its place before  *)
(* the UI makes a snapshot, so the UI forgets its state. A new run of the  *)
(* live plugin of a track that stays is this step too: the next snapshot   *)
(* has a new state for the track.                                          *)
Leave(t) ==
    /\ ~building
    /\ known[t] # {}
    /\ known' = [known EXCEPT ![t] = {}]
    /\ left' = left \union {x \in known[t] : Alive(x)}
    /\ UNCHANGED <<handoff, block, building, making, states, allocated>>

(* The UI makes a snapshot with the tracks `ts`. A track keeps the state   *)
(* that the UI remembers if it is alive, and gets a new one otherwise.     *)
(* The UI forgets the states of the other tracks, which have left.         *)
Build(ts) ==
    /\ ~building
    /\ published < Snapshots
    /\ LET kept(t) == {x \in known[t] : Alive(x)}
           new(t) == CHOOSE x \in State :
               /\ x[1] = t
               /\ ~Alive(x)
               /\ \A y \in State : y[1] = t /\ ~Alive(y) => x[2] <= y[2]
           of(t) == IF kept(t) # {} THEN kept(t) ELSE {new(t)}
           all == UNION {of(t) : t \in ts}
       IN  /\ states' = [states EXCEPT ![published + 1] = all]
           /\ making' = {x \in all : ~Alive(x)}
           /\ allocated' =
               [x \in State |-> allocated[x] + (IF x \in making' THEN 1 ELSE 0)]
           /\ known' = [t \in Track |-> IF t \in ts THEN of(t) ELSE {}]
           /\ left' = left \union UNION {kept(t) : t \in Track \ ts}
    /\ building' = TRUE
    /\ UNCHANGED <<handoff, block>>

(* The UI drops the snapshot it made instead of publishing it.             *)
Discard ==
    /\ building
    /\ building' = FALSE
    /\ making' = {}
    /\ FreeStates(published + 1)
    /\ UNCHANGED <<handoff, block, known>>

(* The UI publishes the snapshot it made with one atomic swap. A snapshot  *)
(* it takes back from the slot was never seen by the audio thread, so the  *)
(* UI frees it at once.                                                    *)
Publish ==
    /\ building
    /\ building' = FALSE
    /\ making' = {}
    /\ published' = published + 1
    /\ slot' = published + 1
    /\ IF slot = None
       THEN UNCHANGED <<freed, states, allocated, left>>
       ELSE freed' = freed \union {slot} /\ FreeStates(slot)
    /\ UNCHANGED <<playing, retired, taken, block, known>>

(* The audio thread plays the states of `s` one after another, and then    *)
(* its block ends.                                                         *)
PlayStates(x) ==
    /\ todo' = x
    /\ audio' = IF x = {} THEN "idle" ELSE "play"

(* At the start of a block, the audio thread checks that the queue has   *)
(* room, swaps the waiting snapshot out of the slot, and queues the one   *)
(* it played. Each is a separate step. The UI only removes from the       *)
(* queue, so the room it saw is still there when it pushes. Without room, *)
(* it keeps the snapshot it plays.                                         *)
CheckRoom ==
    /\ audio = "idle"
    /\ Len(retired) < Capacity
    /\ audio' = "swap"
    /\ UNCHANGED <<handoff, ui, states, allocated, left, todo, held, flags>>

NoRoom ==
    /\ audio = "idle"
    /\ Len(retired) = Capacity
    /\ PlayStates(StatesOf(playing))
    /\ UNCHANGED <<handoff, ui, states, allocated, left, held, flags>>

Swap ==
    /\ audio = "swap"
    /\ taken' = slot
    /\ slot' = None
    /\ IF slot = None
       THEN PlayStates(StatesOf(playing))
       ELSE audio' = "push" /\ UNCHANGED todo
    /\ UNCHANGED <<published, playing, retired, freed>>
    /\ UNCHANGED <<ui, states, allocated, left, held, flags>>

Push ==
    /\ audio = "push"
    /\ retired' = IF playing = None THEN retired ELSE Append(retired, playing)
    /\ playing' = taken
    /\ taken' = None
    /\ PlayStates(StatesOf(taken))
    /\ UNCHANGED <<published, slot, freed>>
    /\ UNCHANGED <<ui, states, allocated, left, held, flags>>

(* For each track, the audio thread sets the flag of its state with one    *)
(* atomic swap, reads and writes the state, and clears the flag. If it     *)
(* finds the flag set, the track is silent for this block.                 *)
TakeState ==
    /\ audio = "play"
    /\ \E x \in todo :
        IF x \in flags
        THEN PlayStates(todo \ {x}) /\ UNCHANGED <<held, flags>>
        ELSE /\ audio' = "taken"
             /\ held' = {x}
             /\ flags' = flags \union {x}
             /\ todo' = todo \ {x}
    /\ UNCHANGED <<handoff, ui, states, allocated, left>>

WriteState ==
    /\ audio = "taken"
    /\ audio' = "written"
    /\ UNCHANGED <<handoff, ui, states, allocated, left, todo, held, flags>>

GiveBack ==
    /\ audio = "written"
    /\ flags' = flags \ held
    /\ held' = {}
    /\ PlayStates(todo)
    /\ UNCHANGED <<handoff, ui, states, allocated, left>>

Take == CheckRoom \/ NoRoom \/ Swap \/ Push
Play == TakeState \/ WriteState \/ GiveBack

(* The UI frees the oldest retired snapshot. *)
Free ==
    /\ retired # <<>>
    /\ freed' = freed \union {Head(retired)}
    /\ retired' = Tail(retired)
    /\ FreeStates(Head(retired))
    /\ UNCHANGED <<published, slot, playing, taken, ui, block>>

Next ==
    \/ \E t \in Track : Leave(t)
    \/ \E ts \in SUBSET Track : Build(ts)
    \/ Discard \/ Publish \/ Take \/ Play \/ Free

(* The audio thread runs a block now and then, and the UI drains the      *)
(* queue now and then. CheckRoom needs only weak fairness once the slot   *)
(* holds a snapshot, since the queue then drains and a block that has     *)
(* started ends.                                                           *)
Fairness ==
    /\ WF_vars(slot # None /\ CheckRoom)
    /\ WF_vars(Swap) /\ WF_vars(Push) /\ WF_vars(Play) /\ WF_vars(Free)

Spec == Init /\ [][Next]_vars /\ Fairness

-------------------------------------------------------------------------------
TypeOK ==
    /\ published \in 0..Snapshots
    /\ slot \in {None} \union Snapshot
    /\ playing \in {None} \union Snapshot
    /\ retired \in Seq(Snapshot)
    /\ Len(retired) <= Capacity
    /\ freed \subseteq Snapshot
    /\ audio \in {"idle", "swap", "push", "play", "taken", "written"}
    /\ taken \in {None} \union Snapshot
    /\ \A s \in Snapshot : states[s] \subseteq State
    /\ allocated \in [State -> Int]
    /\ building \in BOOLEAN
    /\ \A x \in {making, left, todo, held, flags} : x \subseteq State
    /\ \A t \in Track : known[t] \subseteq {t} \X (1..(Capacity + 4))

Range(s) == {s[i] : i \in DOMAIN s}

(* No snapshot is used after it is freed: what the audio thread plays,   *)
(* what waits for it and what waits for the UI are all alive.            *)
NoUseAfterFree ==
    /\ playing \notin freed
    /\ slot \notin freed
    /\ taken \notin freed
    /\ Range(retired) \intersect freed = {}

(* Every published snapshot is in exactly one place, so none leaks and   *)
(* none is freed twice.                                                  *)
EachSnapshotOnce ==
    \A s \in 1..published :
        Cardinality({w \in {"slot", "taken", "playing", "freed"} :
            \/ w = "slot" /\ slot = s
            \/ w = "taken" /\ taken = s
            \/ w = "playing" /\ playing = s
            \/ w = "freed" /\ s \in freed})
          + Cardinality({i \in DOMAIN retired : retired[i] = s}) = 1

(* The audio thread takes and writes no state after it is freed: those   *)
(* it has yet to take in this block and the one it holds are alive.      *)
NoStateUseAfterFree == \A x \in todo \union held : Alive(x)

(* A state is freed exactly once, with the last snapshot that refers to  *)
(* it: it was made once more than it was freed as long as a snapshot     *)
(* refers to it, and as often after that. So none leaks.                 *)
EachStateFreedOnce ==
    LET referred == UNION {states[s] : s \in Snapshot}
    IN  \A x \in State : allocated[x] = IF x \in referred THEN 1 ELSE 0

(* At most one thread can reach a state, except to free it: the UI thread *)
(* those it makes, and the audio thread those of the snapshots that it    *)
(* has or can take.                                                       *)
OneThreadPerState ==
    making \intersect
        (todo \union held
            \union UNION {StatesOf(s) : s \in {slot, taken, playing}}) = {}

(* The audio thread never finds a flag set, and the flag is set for as   *)
(* long as it holds the state.                                            *)
FlagsHold ==
    /\ flags = held
    /\ audio \in {"taken", "written"} <=> held # {}
    /\ audio = "play" => todo \intersect flags = {}

(* A new snapshot refers to no state of a track that left, so one that   *)
(* comes back, and another one at its place, gets a new state.           *)
NoStateComesBack == building => states[published + 1] \intersect left = {}

(* The audio thread plays newer snapshots over time. *)
PlaysInOrder == [][playing' = playing \/ playing' > playing]_vars

(* Once the UI stops publishing, the audio thread plays the last snapshot *)
(* and every other one is freed.                                           *)
Settles ==
    <>[](published = Snapshots) ~>
        (playing = Snapshots /\ freed = Snapshot \ {Snapshots})
================================================================================
