---
number: 40
title: Refer to audio by the hash of its samples, in files beside the project
status: proposed
date: 2026-11-30
---

# Refer to audio by the hash of its samples, in files beside the project

## Context and Problem Statement

A song is mostly recorded sound: the one-shots of a drum kit, an 808, a vocal,
a chopped phrase, and the tracks of an external plugin once they are frozen
(ADR 41). pathos has no audio yet. A project file is the text of the accepted
edits (ADR 19), and the model cannot hold millions of samples (ADR 3). Where
do the samples live, and how does a command refer to them so that the render
stays a function of the project?

## Decision Drivers

* The render must be the same every time (ADR 15, ADR 38), so the samples a
  project refers to must not change under it.
* The project file stays text that the model can check line by line (ADR 19).
* The model needs the length of a piece of audio to state the rules of a clip
  that plays it, but not its samples.
* A project should move to another machine, Linux or macOS, and sound the
  same.
* The same one-shot is used by many clips and projects and should be stored
  once per project.
* REAPER should be able to play the same audio, so that the mix layer of
  ADR 7 can be compared.

## Considered Options

* Files named by the hash of their samples, in a folder beside the project
* Paths to the user's files in the commands
* The samples inside the project file

## Decision Outcome

Chosen option: "Files named by the hash of their samples, in a folder beside
the project", because a command then names the samples themselves and not a
place where some samples happen to be.

An asset is a piece of audio: a sample rate, one or two channels, and frames
of `f32` samples. Its name is the SHA-256 hash of those values in one fixed
encoding, not of the file it was imported from, so the same audio imported
from two formats is one asset. Importing a file decodes it, computes the hash
and writes the asset as a 32-bit float WAV file named by the hash into the
folder `<project file>.assets`. The file the user chose is not referred to
again.

A FLAC file is imported only if it states the MD5 hash of its samples and they
match it. The frames of a FLAC file have checksums, but these cover the
encoded bytes and not the samples: random tests found files with the right
checksums whose samples wrapped in the decoder, and without an MD5 nothing
refused them. So a file without one is refused, also when it is valid, and the
user converts it to a FLAC file that has one or to WAV. The MD5 shows whether
the samples are the ones it was calculated from. It does not show that those
were right, it does not protect against someone who makes a file with an MD5
to match, and it does not show who made the file.

A command that uses an asset carries its hash, its number of frames, its
sample rate and its number of channels. The model treats the hash as a token
and uses the numbers in its rules. The core does not read files. Loading a
project checks, before the first line is applied, that every asset the file
names is in the folder and has the hash and the numbers the command states;
if one is missing or differs, the load fails and names it, and nothing is
opened, as for a line that does not parse (ADR 19).

Every line of the file is parsed first. If one is not an edit, the error is
that of the first line that is not an accepted edit, as without assets. Only
then is everything that an edit names checked, also what an undone edit names,
since a redo or a later undo can bring it back. Only after that is the first
edit applied, so a missing asset is reported before a rejected line of a file
whose lines all parse. A freeze with a number out of range names nothing, as
its line is rejected. A file that names nothing needs no folder.

A project that was never saved has no folder, also when the command line
already named its file. So an edit that names an asset or a plugin state
(ADR 41) is refused before the first save, and the message says to save first.
What an agent proposes (ADR 35) is checked when it arrives, after its commands
are accepted in turn, and again when the user applies it. If something has
gone missing by then, the document does not change and the proposal stays, so
that the user can apply it once the file is back. The window passes this check
to `pathos-agent`, and `pathos-mcp` reads the assets that it measures from
beside the path that the window sends with the project.

Saving to the same file copies nothing. Saving to another file first checks
everything that any edit names in the old folder, copies it to the new one and
checks it there, and only then writes the file. A failure leaves the old file,
its folder and a file at the new path as they were, and the document stays
where it is. The new folder may then have more whole files than before, and
one of its damaged files may be repaired. A file gets its name only when it is
whole. Nothing is deleted.

A new crate, `pathos-folder`, is the only place where the hashes of the core
and the ids of `pathos-assets` are converted into each other. It checks and
copies what edits name, and loads the audio for a render. The window,
`pathos-mcp` and the comparison with REAPER share it, so neither the core nor
the render reads a file.

The render takes the assets as an argument beside the project and stays a pure
function. The argument is a map from the hash to shared audio at its own rate.
A frozen track whose audio is not in the map makes the render an error, also
when the track is not heard, so that it is never silence. An asset at another
rate than the render is converted when the plan
is built, off the audio thread (ADR 39), by a resampler of `pathos-dsp` that
follows the rules of ADR 38, so that the result is the same on every platform.

The plans share the converted audio, and the UI thread finds it by its hash
and rate in a cache that holds only weak references. So an edit does not load
or convert it again while a plan has it, and it is freed with the last plan
that has it. A plan keeps the audio of every frozen track, also one that is
not heard, so a mute and an unmute do not load it again. Undoing a freeze and
redoing it can. A plan is freed only by the UI thread (ADR 39), and the audio
thread only reads audio through the plan it plays, so it never frees any. If
the audio cannot be loaded or converted, there is no plan: playback stops, the
window shows why, and playback cannot start before a plan can be made.

An asset is never changed. It is not deleted when the last clip that uses it
is deleted, because an undo may bring the clip back; removing assets that no
line of the file names is left for later. The commands for audio clips and
for a sampler are later decisions, which change the model first.

No command names an asset until then, and the first one is the freeze of
ADR 41. So the parts of this decision come at two times. First come the parts
that need no command: a crate, `pathos-assets`, with the asset, its hash, the
import, the folder and the check of what a project refers to, and the
resampler in `pathos-dsp`. The parts that need a command come with the freeze:
a project file that names assets, the check before its first line is applied,
and assets as an argument of the render.

### Consequences

* Good, because the render is a function of the project file and the assets
  it names, and a changed or swapped file is found at load.
* Good, because a project moves as one file and one folder.
* Good, because an asset is a plain WAV file that REAPER and other tools open,
  so the converter (ADR 33) can place the same audio in a REAPER project.
* Good, because a frozen plugin track (ADR 41) is one more asset.
* Bad, because a project is now a file and a folder, and the file alone does
  not open.
* Bad, because 32-bit float audio is large, and importing copies it.
* Bad, because importing a long file hashes all of it before the edit is
  accepted.
* Bad, because loading audio and converting it to another rate stops the
  window, for about half a second for each minute converted.
* Bad, because opening a project reads everything that any edit names, also
  what only its undo history uses.
* Bad, because a valid FLAC file without an MD5 has to be converted first.
* Neutral, because sharing assets between projects, and a library of them, is
  left to a later decision.

### Confirmation

With `pathos-assets` and the resampler:

* A test imports the same audio from WAV and from FLAC, mono and stereo, at
  each number of bits that both can hold, and expects one hash.
* A test compares the hashes of known assets with stored ones, and another
  test does so for resampled audio. CI runs both on the three platforms.
* Tests expect a FLAC file without an MD5 to be refused, also when it is
  valid, and so is one whose samples wrapped in the decoder and do not match
  its MD5.
* A property test stores generated assets in a folder, loads them and expects
  the same bits and the same hash.
* Tests of the check of a folder expect a failure that names the asset when
  its file is missing, when a sample was changed, and when a reference states
  another length, sample rate or number of channels.

With the freeze of ADR 41, whose command is the first to name an asset:

* Tests of loading a project expect the same failures, and that nothing is
  opened.
* A property test saves and loads a generated project with assets and expects
  an equal history.
* The hash test of `pathos-render` gains a scenario with an asset at another
  rate than the render, checked on the three platforms.

## Pros and Cons of the Options

### Files named by the hash of their samples, in a folder beside the project

* Good, because two clips that use the same audio store it once.
* Bad, because the folder grows and nothing removes from it yet.

### Paths to the user's files in the commands

* Good, because nothing is copied.
* Bad, because the file at a path can change or vanish, and the render with
  it.
* Bad, because a path means nothing on another machine.

### The samples inside the project file

* Good, because the project is one file.
* Bad, because the model would read megabytes of samples to check a file, and
  the text would no longer be readable or diff well (ADR 19).
