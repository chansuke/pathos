---
number: 38
title: Process sound through devices that keep state, with the render from the start as the reference
status: proposed
date: 2026-11-30
---

# Process sound through devices that keep state, with the render from the start as the reference

## Context and Problem Statement

The built-in instrument (ADR 15) computes each sample from its frame alone: a
triangle wave whose phase is a function of the frames since the note-on.
Playback relies on this. After a seek and inside a loop, what is heard is the
offline render of those frames, bit for bit (ADR 18, ADR 22). A song needs
more than one triangle wave: samplers, filters, reverbs, compressors and
synthesizers. Each of them keeps state from one frame to the next, so a sample
then depends on every frame before it. How does pathos process sound with
state, and what remains of the promise that playback is the offline render?

## Decision Drivers

* Filters, delays, compressors and samplers cannot be written as a function of
  the frame alone.
* A render must stay the same bit for bit on every run and platform (ADR 15),
  because the review measures it (ADR 36) and the tests store its hash.
* The size of the blocks a device asks for differs between machines and must
  not change the samples.
* The audio thread never waits, allocates or frees (ADR 18).
* The comparison with REAPER (ADR 33) and the stored hashes must keep passing
  while the engine changes under them.

## Considered Options

* Devices that keep state, with the render from the start as the reference
* Keep every sample a function of its frame
* Devices that keep state, rebuilt after a seek by rendering from the start

## Decision Outcome

Chosen option: "Devices that keep state, with the render from the start as the
reference", because it is the only option that allows the devices a song
needs and still leaves one deterministic render to measure, hash and compare.

A new crate, `pathos-dsp`, holds the devices. It depends on no other crate of
the workspace. A device has parameters, which do not change while it
processes, and state, which it alone changes. It can reset its state, and it
processes a run of frames, given the events (note-ons, note-offs and, later,
parameter changes) that fall on the first frame of the run. It does not
allocate, wait or read a clock. `pathos-render` builds the devices of a
project and drives them: it cuts each block at the frames that carry events,
so that an event takes effect exactly on its frame (ADR 32).

The reference render of a project is the render of the frames from 0 on, with
every device reset before frame 0. It is the same bit for bit however it is
cut into blocks, because a device advances frame by frame and nothing it
computes depends on the length of a run. The offline render, the measurements
(ADR 36), the stored hashes and the comparison with REAPER all use the
reference render.

Playback from frame 0 without a seek is the reference render, bit for bit. A
seek resets every device and continues from the new frame: what is heard is
the render that starts at that frame from reset devices, which is also
deterministic, but is not the reference render of those frames. A note that
started before the frame does not sound, and no tail of an earlier note is
heard. At the end of a loop (ADR 22) the playhead jumps to the start of the
loop without a reset: the notes that sound are released, and the tails of the
devices ring on over the start of the loop. This replaces two statements of
earlier decisions: that what a user hears is always the offline render
(ADR 18), and that a looped playback is the render of the range repeated
(ADR 22).

The rule of ADR 15 against the platform's math library stays. `pathos-dsp`
computes the functions it needs, such as a sine, a hyperbolic tangent and a
power of two, from addition, subtraction, multiplication, division and tables
built by `const fn`, so that the same formulas can be written in JSFX
(ADR 33).

The triangle instrument becomes the first device, one for each track. A
note-on tells it the length of the note, since it fades a note out over its
last 5 ms. It computes each note as before, with the gains of the track and
the master applied to each note. The notes of a track are added up in the
order of their note-ons, as before, but one track after another instead of in
the order of all note-ons. The render of one track does not change by a bit. A
frame in which three or more notes of two or more tracks sound can change in
its last bit, as a sum of floats depends on its order. The stored hashes and
the comparison with REAPER pass unchanged; that is the test of the new engine. Which devices a track carries,
and the commands that add them and set their parameters, are left to later
decisions, which change the model first (ADR 3).

### Consequences

* Good, because devices that keep state become possible, and with them every
  sound in the plan beyond the triangle wave.
* Good, because the reference render is still one pure function of the
  project, so everything built on it keeps its meaning.
* Good, because the engine can be replaced before any new device exists, with
  the existing hash and the comparison with REAPER as its test.
* Bad, because what is heard after a seek or in a loop is no longer the
  reference render, so a test of the render does not cover it.
* Bad, because the samples of a late range need the render of everything
  before it; a measurement of the last bar renders the whole song.
* Bad, because a note that started before a seek is silent until its next
  note-on.
* Bad, because the last bit of some frames of songs with several tracks
  changes once, when the order of the sum changes.
* Neutral, because compensating the delay of a device that looks ahead is left
  to the decision that adds such a device.
* Neutral, because each new device needs its own way to be checked against
  REAPER: a JSFX copy, or measurements where a copy is not worth writing.

### Confirmation

* A property test renders generated projects cut into blocks of generated
  sizes and expects the bits of the render in one block.
* A property test compares the reference render with the formula of the
  triangle wave for each note, summed track by track, bit for bit.
* An engine test seeks to a generated frame and expects the bits of the render
  that starts there from reset devices; another plays from frame 0 and expects
  the reference render.
* The hash of the stored scenario and `scripts/verify reaper` pass without a
  change to the expected values when the triangle instrument moves into a
  device.
* `tests/no_allocation.rs` covers the engine with devices.
* `tests/architecture.rs` holds `pathos-dsp` to no dependency on the
  workspace.

## Pros and Cons of the Options

### Devices that keep state, with the render from the start as the reference

* Good, because any device can be written.
* Good, because the reference render does not depend on the block size.
* Bad, because playback after a seek differs from the reference render.

### Keep every sample a function of its frame

* Good, because a seek and a loop stay exact, as ADR 18 and ADR 22 state.
* Bad, because a filter, a delay, a reverb, a compressor and a sampler with a
  filter have no such form, so the sounds of a song cannot be made.

### Devices that keep state, rebuilt after a seek by rendering from the start

* Good, because what is heard after a seek is the reference render.
* Bad, because a seek to the end of a long song renders the whole song before
  sound starts, off the audio thread, and the user waits.
* Bad, because a loop would need the same work at every repeat.

## More Information

ADR 39 decides where the state lives between snapshots. The plan of the work
is: this engine, then audio clips and a sampler (ADR 40), then built-in
synthesizers and effects, then external plugins (ADR 41).
