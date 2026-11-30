---
number: 39
title: Hand the audio thread a plan and keep the state of each device on it
status: proposed
date: 2026-11-30
---

# Hand the audio thread a plan and keep the state of each device on it

## Context and Problem Statement

After each edit the UI thread builds a whole new snapshot and hands it to the
audio thread (ADR 18). The snapshot is immutable and holds everything the
audio thread needs, which works while the instrument keeps no state. With
devices that keep state (ADR 38), a new snapshot for every edit would drop the
state at every edit: moving a note on one track would cut the reverb tail of
another. Where does the state of a device live, and which thread allocates and
frees it?

## Decision Drivers

* The audio thread never waits, allocates or frees (ADR 18).
* An edit during playback must not interrupt the sound of a device that the
  edit did not remove.
* The hand-off stays small enough to specify in TLA+ and to check with TLC and
  loom (ADR 17).
* The offline render and playback can run at the same time, for example when
  an agent measures the render (ADR 36) while the song plays.

## Considered Options

* An immutable plan, with the state of each device in an allocation that the
  plans containing the device share
* The state inside the snapshot, copied from the previous one by the audio
  thread
* Commands sent to the audio thread, which owns the devices

## Decision Outcome

Chosen option: "An immutable plan, with the state of each device in an
allocation that the plans containing the device share", because the hand-off
of ADR 18 then carries the state without a new protocol: whatever keeps a plan
alive keeps its states alive.

What the UI thread hands over is a plan: the note schedule, the loop and the
tempo, as today, and for each track its devices with their parameters. A plan
is immutable. Each device of the project has an identity that is never reused,
as a clip id is not (ADR 10).

Until tracks can carry other devices, each has only its instrument, and its
place in the open document is its identity. A project gains tracks only at its
end and loses them only there, by undo, so a track keeps its place for as long
as it exists. The place alone does not tell a track from a later one at the
same place, so the window drops what it knows of a track as soon as an edit
removes it, whether or not it makes a plan before the next edit, and starts
anew when it opens another document.

The state of a device is one allocation, made and reset by the UI thread when
the device first appears in a plan, with all the memory the device can need at
its largest parameters, such as the longest delay line. Every later plan that
contains the device refers to the same allocation. The UI thread remembers the
state of each device with a weak reference, which does not keep it alive, and
forgets those of the devices that a new plan lacks. Only the audio thread reads
and writes a state. The UI thread never touches a state after publishing a
plan that refers to it, and frees it when the last plan that refers to it is
freed. A plan is freed only by the UI thread, after the audio thread has
retired it or without the audio thread ever having seen it (ADR 18), so a
state is never freed while the audio thread can reach it.

A change of a parameter builds a new plan with the same state, so the device
sounds on; smoothing a jump of a parameter is the device's own matter. The
instrument reads the gains of its track and the master while it processes, so
a change of them is heard on the notes that sound. A device that an edit
removes is no longer processed. One that a redo brings back gets a new state.
A seek resets every state of the plan that plays on the audio thread (ADR 38);
a reset does not allocate. A new plan that contains a device has the same
state, so it does not matter which of the two the seek meets.

A new plan may lack a note that sounds, or end it at another frame, and then
its note-off would never come. So the state of each track also holds the notes
that sound, with the frames at which they start and stop. When the audio
thread first plays a track of a new plan, it searches the track for each of
them, and releases those it does not have with the same pitch and the same
frames. So an edit that is undone while playback is stopped leaves the notes
that sound. The velocity is read at the note-on: a changed one is heard from
the next note-on. A muted track has no notes in the plan, so those that sound
fade out. A note of the new plan that started before the
playhead does not sound until its next note-on, as after a seek. A track also
releases its notes when the next frame does not follow the last one it
processed, as at the end of a loop, so a run that it misses leaves no note
that never ends.

The state is in a cell with an atomic flag that a thread must set to reach it.
The audio thread never waits for the flag: if it were ever set, the device
would be silent for that run. The flag makes the cell safe to use whatever its
callers do; the hand-off is why it is never found set. A plan goes to one
audio thread, in the order in which plans are made.

The offline render does not share states with playback: it allocates its own
for each render, so both can run at once.

`tla/SnapshotHandoff.tla` gains the states: plans refer to them, the audio
thread writes them, the UI thread frees them. TLC checks that no state is
written after it is freed, that each is freed exactly once, and that at most
one thread can reach a state at any time other than to free it.

### Consequences

* Good, because an edit leaves the sound of every other device as it was.
* Good, because the audio thread still only swaps two slots per block.
* Good, because the state needs no table, no copy and no second queue.
* Good, because unsafe code stays inside the cell, and the loom tests run it.
* Bad, because a note whose start or stop an edit moves while it sounds is cut
  short.
* Bad, because a state is allocated for the largest parameters, which costs
  memory for devices with long delay lines.
* Bad, because the number of devices that the UI thread builds per edit grows
  with the project. Sharing unchanged tracks between plans can come later.
* Neutral, because a parameter whose change must resize the state needs a
  bound in the model or a new device identity.

### Confirmation

* CI checks the extended `tla/SnapshotHandoff.tla` with TLC, with more
  snapshots and no track, and as `tla/SharedStates.tla` with fewer snapshots
  and two tracks.
* The loom tests assert the invariants of the specification for the states,
  and that the cell gives a state to one thread at a time.
* An engine test edits one track during playback and expects the samples of a
  device on another track to be those of playback without the edit, bit for
  bit.
* Engine tests delete, shorten, move and repitch a note while it sounds, mute
  its track and change the tempo, and expect silence after its release. Others
  expect a note that sounds to go on when an edit leaves it, with the new
  gains.
* A property test plays random edits, seeks, loops and blocks, and expects the
  bits that a model of these rules in the test computes frame by frame.
* Tests of the window expect that neither another document nor another track
  at the same place goes on with the sound of the one before.
* `tests/no_allocation.rs` covers edits that add, change and remove devices
  during playback.

## Pros and Cons of the Options

### An immutable plan, with the state of each device in an allocation that the plans containing the device share

* Good, because the lifetime of a state follows from the lifetime of plans,
  which ADR 18 already specifies.
* Bad, because the cell that holds the shared state needs unsafe code.

### The state inside the snapshot, copied from the previous one by the audio thread

* Good, because each snapshot is whole and owns what it uses.
* Bad, because copying megabytes of delay lines at the start of a block can
  miss the deadline.
* Bad, because the audio thread must match the devices of two snapshots.

### Commands sent to the audio thread, which owns the devices

* Good, because the state has one owner and needs no sharing.
* Bad, because applying a command can allocate, and the audio thread would
  rebuild the schedule in its callback, as ADR 18 found.
