---
number: 41
title: Host external plugins in a separate process, outside the verified render, and freeze them to audio
status: proposed
date: 2026-11-30
---

# Host external plugins in a separate process, outside the verified render, and freeze them to audio

## Context and Problem Statement

The built-in devices (ADR 38) will cover a sampler, a few synthesizers and the
common effects. They will not cover what the instruments and effects on the
market offer, and producers already own those. ADR 15 left plugin hosting to a
later decision. A plugin is native code from a third party: it can crash,
block, call the platform's math library, and give different samples on
different runs. pathos is developed and used on Linux and on macOS, and both
count the same. How does pathos host plugins without giving up the render
that the tests and the review rely on?

## Decision Drivers

* A crash or a hang in a plugin must not take the project or the playback of
  the other tracks with it.
* The reference render (ADR 38) stays the same bit for bit on every run and
  platform.
* The project changes only by commands (ADR 2), so that undo, saving (ADR 19)
  and agents (ADR 35) work for plugins as for everything else.
* Unsafe code and foreign functions stay out of the app's process as far as
  possible.
* Linux and macOS are supported equally, with as little code as possible that
  only one of them runs.
* The license of a plugin format must allow an open-source host.

## Considered Options

* A separate host process, outside the reference render, frozen to audio;
  CLAP first, then VST3, then Audio Units
* Plugins loaded into the app's process
* No external plugins: built-in devices only

## Decision Outcome

Chosen option: "A separate host process, outside the reference render, frozen
to audio; CLAP first, then VST3, then Audio Units", because it gives users
their plugins while the part of pathos that is verified stays verifiable.

A new binary, `pathos-plugin-host`, loads plugins. The app starts it and
exchanges audio and events with it through shared memory, block by block. The
audio thread never waits for the host: a block that the host has not
delivered in time plays as silence on that track, and the window shows it. If
the host dies, the app keeps playing the other tracks and can start the host
again. A plugin's own window is opened by the host process as a window of its
own, not inside the window that gpui draws.

Each plugin has a host process of its own, so a crash costs one track. The app
talks to it over a socket that the host inherits, since plugins print to the
standard output. The messages have a version and a largest length, and neither
process trusts what the other sends. The app ends a host that breaks the
protocol, does not answer in time, or leaves a block of playback waiting for
two seconds. It also looks at the blocks every 100 ms while a request of
playback waits, so that a long request cannot hide a hang. Each look counts
at most 200 ms, so that a late look or a sleep of the system is not a hang by
itself. The app can also cancel every wait for a host's messages, also
while the host starts or its plugin hangs, and between messages that keep
arriving. This kills the host with its process group, as a timeout does, but
it is reported as a cancel. A host ends at once when the app does, even while
its plugin hangs. The app finds the host's program in the folder of its own.
The app can list the plugins of a file. Each says whether it has CLAP's
`instrument` feature, and one without a list of features does not. Whether a
plugin can be loaded does not depend on its features.

The shared memory has no name that another process could open, its size cannot
change, and each host gets new memory, so an old host cannot reach that of a
new one. It holds a ring of four slots, all of it atomics, and each slot has
two sequence numbers: the app sets one when the block is ready for the host,
and the host sets the other when the result is ready. A result is used only if
the second number is exactly that of the block, so it is never played as
another block. `tla/PluginBlocks.tla` specifies the ring. After each block that
it sends, the app wakes the host with one write to a pipe that does not wait.
The write is lost only when the pipe is full of bytes that the host has not
read, and the host looks for blocks after it has read, so it still sees the
block.

The host's main thread makes every call that CLAP reserves for it in one
loop. The control thread and every thread of the plugin wake it the same way,
through a pipe of its own, and it takes the bytes before it looks for work.
Each round answers at most 16 requests, serves the plugin, calls each timer
of CLAP's `timer-support` that is due once, and tells each file of its
`posix-fd-support` what the last wait found, so a file that is always ready
or a stream of requests leaves room for the others. A timer has a period of
at least 16 ms, and one that is late is called once, not for each period
that it missed. A plugin has at most 256 timers, whose identifiers never
repeat, and at most 1024 files. The host never closes or reads a file of the
plugin. An event that it found for a number is not told once the plugin has
registered the number again, and a number that is no longer open is told
once, as an error, and forgotten. On Linux the loop waits in poll(2).
On macOS it waits in the run loop of the program's main thread, which CLAP
names for the events of a GUI and of timers, so what a plugin puts on the
main queue or into that run loop runs too; it opens no window. There a number
that is closed while it is registered is found only at the next wake-up.

On Linux the host opens a plugin's own window when the user clicks `Open
window` for a live plugin, in CLAP's order on the main thread. CLAP's
Wayland API has floating windows only, and common plugins refuse to float,
so the host first makes an X11 window of its own, through XWayland on a
Wayland desktop, and embeds the plugin's window in it. A plugin that cannot
be embedded gets a floating Wayland window, and then a floating X11 one. A
window that fails after the plugin created it is destroyed, and no other
kind is tried; without one, the panel says why and its list of parameters
still works. The host's window has the plugin's size, at least 100 pixels
on a side, and takes none over 16,384. A size that the user gives is the
plugin's to adjust, take or refuse, and one that cannot resize keeps its
size. The close button and Escape close only the window, and the app hears
of it. What the plugin asks of its window, from any thread and also inside
another call, is kept as the latest size, show or hide, and close, and the
main thread does it after the call; a close is never lost. The window is
destroyed before its plugin, and goes with the host's process. The app
sends no window's identifier and does not keep the window over its own.
What the user changes in the window reaches the project only as any other
change of the plugin does.

On macOS the same rules hold for a Cocoa window of the host, in which the
plugin embeds its view, and then for a floating Cocoa window of the plugin.
The host starts its application, as an accessory without a menu or a Dock
icon, only when the user opens the first window, and only if the process is
in a login session of the window server; otherwise the panel says that no
window server is reachable. From then on the main thread waits in the
application's queue of events in the run loop's default mode, where the
main queue and the plugin's run-loop sources still run, and each round of
the loop handles at most 64 events, as for X11. The wake-up pipe and the
plugin's files end that wait with an event of the application. The host
does not enter AppKit's `run`, which would keep the main thread until it
stops, while the one loop of the host also answers requests and calls
timers between events. Each round of that loop drains an autorelease pool
of its own, which `run` would otherwise drain for each event.

While AppKit runs a loop of its own inside the host's `sendEvent`, for a
resize that the user drags or a modal dialog that the plugin opens, such as
`runModal` of `NSOpenPanel`, that loop has the main thread. It runs only the
sources of its own mode, and the wake-up pipe and the plugin's files are in
the default mode only. So requests, the audio thread's answers to values,
CLAP's timers and `on_main_thread` wait until it ends. The app ends a host
that does not answer a request by its deadline, which is 10 seconds for a
change of parameters, a save of the state and a window. A dialog that stays
open that long while such a request waits therefore ends the run as one
that hangs: a run that was live starts again in a new process, and what the
plugin changed and did not report is lost. These limits stay as they are.
The host does not yet serve requests from inside such a loop, because:

* The loop starts inside a round of the host, which holds the host's state
  and its plugin by a mutable borrow. A callback of the run loop can reach
  them only once that state is in a cell that a round borrows, and the host
  hands events to AppKit while it does not borrow it.
* A dialog can also start inside a call into the plugin: a timer, a file,
  `on_main_thread`, or the creation of its window. Before each answer the
  host reads the values of the parameters that the plugin reported, which
  calls the plugin. Doing that inside another of its main-thread calls
  enters the plugin again, which CLAP does not define, while clack holds the
  plugin mutably for the whole call.
* CLAP's timers then need a timer of the run loop in the common modes, since
  that loop does not use the host's limit for its wait, and the callbacks of
  the files, which fire once, have to be enabled again inside that loop.
* No Mac was at hand to try it: only CI's runner can run it, and a test
  needs a plugin that opens a modal session from a click in its view and
  ends it while a request waits.

The change that fixes it keeps the host's state in that cell, adds its
sources and a timer for the next CLAP timer to the common modes, and, when
one of them fires inside a loop of AppKit while no round borrows the cell,
does one round without events and without a wait, with the same code as
every round. Inside a call into the plugin a round borrows the cell, so
that case still waits.

Every block carries its notes and parameter changes at exact frames:

* In playback, each call of the audio thread sends one block and plays the
  result of the block that the call before it sent, so the delay is one block.
  All blocks have the same length. A result that is not ready is silence and
  is never played later.
* A block is not sent when the ring is full or the block is not valid. Its
  notes and parameter changes are then lost, the app is told, and it sends the
  parameters again. The next block that is sent first tells the host to stop
  every key that had a note-on since the notes were last stopped, so no note
  hangs. Notes that should have gone on are cut short.
* A seek drops the result that is due and resets the plugin before the next
  block that is sent.
* A block that the plugin fails to process, or that holds a sample that is not
  finite, is silence and is reported.

Freezing prepares a host of its own in this order. The host loads the plugin
and then its state, if there is one. It sets the parameters that changed after
the state. If the plugin has CLAP's render extension, the host tells it that
it renders offline. Then it activates the plugin and reads its latency. The
plugin is reset before frame 0. A plugin that works only in real time, or that
refuses to render offline, is not frozen, since it could leave out sound that
it does not have in time.

The parameters are set in one flush on the main thread, since CLAP allows this
only while the plugin is inactive. In the first block they would be too late:
a change of latency takes effect only at an activation. Before the flush, the
host reads the range and the flags of every parameter. It sends the plugin
nothing if one value is not finite or outside its range, the range is not
valid, or the plugin does not have the parameter or says that it is read-only,
which CLAP does not let a host change. A request has at most 16384 values, and
a plugin with more than a million parameters is refused. The host does not
compare the values afterwards, since a plugin can round them.

An active plugin gets the same checked values from its audio thread, as one
group, since CLAP lets only that thread flush or process them then. The main
thread sends them through a queue with fixed slots in the host's own memory,
in parts if they do not fit, and does not wait: it serves the plugin and
takes no other request until the audio thread answers. The audio thread
keeps the group in room that was reserved before the activation, and sets it
at the first frame of the next block, or in a flush while no block comes. It
answers after that call, so the answer `Done` means that the plugin has every
value. A block that fails with the group gives a refusal instead, and a crash
or a hang ends the host, so neither is `Done`. A restart keeps what the audio
thread has of the group.

What an active plugin reports about its parameters in a block or a flush goes
the other way, through a second queue of the same kind. The audio thread
copies only the start and the end of a gesture and each value for every note
and channel, with its flag `DONT_RECORD`, and reads no parameter. An output
that does not fit is refused, as CLAP lets a host do, and so is every one
after it until the main thread has taken the loss, which it gives after the
outputs before it. The main thread knows the parameters, and reads them
again after a rescan. It drops the values of a read-only parameter, which can
be a meter, and reads the value of a parameter at the end of its gesture. A
value that may not be recorded or is outside its range, a parameter that the
plugin does not describe, a loss, a mark of the state and a rescan of the
values, the ranges or the list are another change for the app. So is every
change of a plugin without the state extension. The host tells all of these
in order and before the answer to the next group of values, so the live run
says each with the settings that the plugin had then. A rescan of the whole
list while the plugin is active, which CLAP forbids, restarts it.

A gesture is clean if it starts while none is open, has only values of its
own parameter and ends, all with the same settings. If those are the latest
that the app sent, the project keeps its last value, or the one at its end,
as one `set-plugin-parameter`, and the run keeps it too, so it is not sent
back. Any other change marks the track as modified, and its state is
captured once the plugin has been quiet for a second, at most ten seconds
after the change; a gesture that stays open that long is such a change too.

The panel lists the parameters of a loaded plugin, which its run reads from
the host when the window asks, with whether the plugin lets a host set each.
A drag on the slider of one sends each value to the run as a group of
values, one group at a time: while the plugin has not used one, only the
newest value waits. The project gets nothing until the button is let go,
which makes one `set-plugin-parameter` of the last value, unless the project
has it. `Escape` ends the drag without an edit, and the plugin goes back to
the project's voice, by the value that the project has, or else by a reload,
since the value before may have come from a state. No state is captured
during a drag, and an edit of the project during one keeps the dragged value
in the plugin. A plugin that cannot save its state takes no drag.

`tla/PluginEdits.tla` specifies how changes become edits. At its start, a run
saves the state twice: if the bytes are the same, its saves compare. After
each group of values the run saves the settled state again, unless the
plugin reported a change before the group, which a capture must still find.
A change that the plugin reports while it gets a group counts as settled
with it, since no plugin says whether it is an echo. A capture saves the
state and stores it in the project's folder, unless it is the settled one,
and that state is settled from then on. Each capture has its own number, and
the window takes only the answer to the capture that it waits for, of its
document and run, and of the latest settings that it sent; an older answer
is captured again without a comparison. The window makes one
`set-plugin-state` of a new state, unless that would take the redo away and
the user did not ask with `Keep settings`. A change reported while a capture
waits is captured again. A plugin whose saves do not compare, or that cannot
save, gets `Keep settings` instead of a check, as does a capture that
failed. After three checks in a row that found the settled state, the checks
wait 2, 4, 8, 16 and then 30 seconds.

A save writes the project, asks each live run for its changes, and writes
it again once they have answered or after twelve seconds; a project that
was never saved has no folder for a state until then. Closing and opening
count a change that the project does not have as unsaved. A freeze keeps
the plugin's changes first and freezes only once they are in the project;
if they cannot be kept, the user chooses `Keep settings` or
`Use project settings`, which starts the plugin again without them. A
state stored before a Save As is not in the new folder, so it makes no edit
and is offered again.

CLAP says that a host should not save and restore the values of a plugin
without its state extension. The values of a project would do that, so the
host refuses them for such a plugin, and the freeze fails with that reason.
They are never left out, since the plugin would then play something else than
the project says. Without stored values, such a plugin can be frozen.

Freezing sends one block at a time and waits for each, up to a deadline and
unless it is cancelled. It gives every frame or an error, and after an error
it gives nothing more. Each block has the song at its first frame: the
position in beats and in seconds, the tempo, and whether the song plays, which
it always does in a freeze. A block can also have a song as an event at a
later frame, such as at a change of the tempo or a jump of a loop. It comes
first at its frame, and a frame has at most one. The host calls the plugin's
process once for each song, from its frame up to the next one, with that song
at the first frame of the call, so the block keeps one length. If one call
fails or the ports change, the whole block fails, also the sound of the calls
before it. A beat is a quarter note. The plugin gets the start and the number
of the bar, in 4/4 until a project has another meter. CLAP holds a position
as a signed 64-bit number with 31 bits after the binary point, so a position
is at least 0 and less than 2^32. The tempo is finite and more than 0. Both
sides check these values. Playback sends the song with every block of a live
plugin. This adds only data to the request and no step, so
`tla/PluginBlocks.tla` needs no change. A restart that the plugin asks for
during playback is done between blocks, and the app is told the new latency;
during a freeze it is put off. The host says that it restarts before it
deactivates the plugin. Until it says that it has, blocks may wait for two
minutes instead of two seconds, since an activation can be slow. A host that
says so twice, or says that it has restarted without saying that it
restarts, breaks the protocol.

`pathos-plugins` finds the installed plugins and freezes tracks, and only the
window uses it. Plugin code runs only after the user has clicked a button that
searches, freezes or loads a plugin: opening a project or the panel, playing,
undo, redo, or accepting a proposal of an agent, starts nothing, and an agent
cannot start a freeze or a live run. One search or freeze runs at a time, on a
thread of its own.

A live run of a track's plugin has a thread of its own, which owns its host,
so a plugin that hangs or crashes stops no other one. Each run starts a new
host and prepares it as a freeze does, from the file that was chosen when the
user allowed the run: the plugin, its state and then every value. If that
file is gone, no other copy is tried. A failure there ends the run, since it
would fail again. Then the thread hands the audio thread's end to the window,
looks at the host every 100 ms, and says when the plugin restarts and when
the host ends. Dropping the run ends its host.

The window starts a run only after the user clicks `Load` for a track, or
`Load all`, in this session. The permission belongs to the document, the
place of the track, the plugin and the file chosen then, and ends with
`Unload`, another plugin or none on the track, and another document; an undo
does not give it back. If no search has listed the plugins, the click
searches first, and the run starts only if the document and the plugin are
still those of the click. `Load all` starts the unfrozen CLAP plugins that the
project has at the click, one after another, and a failure does not stop the
next. A frozen track is not loaded, and a freeze leaves a loaded plugin
without blocks. A run that ended after it played starts again after 1, 5 and
30 seconds; one that could not start waits for the user. A change that only
sets values of a loaded plugin goes to its run, which sends them to the
host as one group, in the order of the edits, and says when the plugin has
them; a run that cannot set them ends and starts again with the project's
voice. Until a host can load a state while it plays, a change of the state,
or one that removes a value, such as the undo of the first value of a
parameter, starts the run again from the same file, which discards what its
plugin changed and the project did not keep. Each block of a live plugin is the
fewest whole callbacks of the audio device that make at least 512 frames, or
1024 frames while the length of a callback is not known; a device whose
callback is longer than 8192 frames cannot play one. A callback that is longer
than the block of a run makes its blocks late until it is loaded again.

A search looks in the folders of `CLAP_PATH`, then in the user's and then in
the system's CLAP folder. The CLAP headers name these folders, but their order
is our choice, so that a user can replace a plugin of the system. The search
follows links, takes each file once, and stops after 20,000 entries or 4096
plugin files. On macOS, a folder that ends in `.clap` is one plugin. A new
host lists each file, with 30 seconds for each, so a file that crashes or
hangs is a problem that the window shows, and the search goes on. The result
lasts for the session. A freeze searches once if it does not know the plugin
or its file is gone. Of the files with the plugin, the first is used, and the
window shows it and the number of copies. If it fails, no other one is tried,
since that could sound different.

A freeze checks everything that needs no plugin before it runs one: the
parameters are finite, the state is in the folder with the right hash, and the
last note ends within ten minutes. Its notes come from the schedule of the
model for the track alone, unmuted and soloed, so the mixer is not in the
audio. It renders from frame 0 at 48 kHz in stereo, in blocks of at most 512
frames and 1024 events. A block ends at each tempo change. The notes and the
song are at their own frames, and as many frames are dropped from the start as
the latency of the plugin, which is at most ten seconds. The freeze ends when
the last note-off and the last sample above -120 dBFS are both five seconds
old. Then the quiet frames at the end are removed, but at least one stays. At
the latest, it ends 30 seconds after the last note and after ten minutes in
all. If the plugin was not quiet for five seconds by then, the sound is cut
there without a fade, and the window says so and where. A sound that comes
back after five quiet seconds is lost. The end does not depend on any other
track, and a sample that is not finite fails the freeze wherever it is, also
in the frames that are dropped.

The host has 120 seconds for each request and 60 for each block. There is no
limit on the whole render, since a plugin can be slow. The user can cancel a
freeze at any time. Only a step on the disk or a conversion still ends. Until
then, no other search or freeze starts. Closing the window, or opening another
project, also cancels it.

The thread stores the asset, reads it again and checks it. Then it converts it
to the rate of the audio device, if there is one, so that playback needs no
conversion on the thread of the window. A freeze of which the samples before
and after the conversion would take more than 1 GB fails. Only then can the
window make the edit. It does not if:

* the job was cancelled, also because another project was opened, even the
  same one again;
* the project has another folder now, which does not have the asset;
* what the track plays is not exactly what was rendered. This is the value
  that the model compares, so an edit that was undone, or one to the mixer,
  keeps the result; or
* the edit would remove steps of redo that came up while the freeze ran.

The same asset again is no edit. An asset that is not used stays in the
folder, as every asset does. A plugin can play something else each time, so
freezing again can change the sound, while a stored freeze stays the same.

This is an early preview and not ready for real productions. Opening a project
still checks every freeze of its whole history and converts its audio on the
thread of the window. Three minutes of frozen audio take 69 MB, also for each
freeze that was replaced, so a project with many of them takes long to open
and much space. A change of its own has to solve this. A plugin's own window
on macOS has been opened only by the tests, with the test plugin; no person
has used one with a real plugin on a Mac. A plugin plays its state, if the
project names one, and otherwise its default sound.

At first, the host takes only instruments: a main output that is stereo or
mono, and notes in CLAP's form or as MIDI. The main output is the one with
CLAP's flag for it, or else the first. A mono output plays on both sides. The
plugin gets a buffer for every port that it describes: its audio inputs are
silent, and its other outputs are not played. A plugin can have at most 256
inputs, 256 outputs, 64 channels in a port, and 64 MiB of samples in all
ports at the largest block. Other plugins are refused with the reason.

The host reads the ports before each activation, while the plugin is
inactive. CLAP lets a plugin change them only then. If it says that they
changed while it was being activated, the host activates it again, and
refuses it after four times. If it says so while it is active, its blocks
fail until the host has restarted it in playback, and a freeze fails. The
host ends if it cannot use the ports after a restart.

The formats come in this order:

1. CLAP, because it is a C interface under the MIT license, the same on Linux
   and macOS, and has a host library in Rust.
2. VST3, which is under the MIT license since version 3.8 and is the format
   most commercial plugins ship in on both platforms.
3. Audio Units, on macOS only, for the plugins that ship in no other format.

A plugin is a kind of device on a track. In the project it is a format, the
plugin's identifier and its state. The state is a blob that only the plugin
understands; it is stored beside the project under its hash, as an asset is
(ADR 40), and a command names the hash. A parameter is set by a command that
carries the parameter's identifier and its value. A gesture in the plugin's
own window becomes one command when it ends, so that it is one step of undo.
The model treats the identifier, the hash and the values as tokens: it
specifies that they are kept, undone and saved, not what they sound like.

A state has at most 64 MiB, the largest body of a message of the plugin host,
and can be empty. The host keeps no more while the plugin writes it: a write
that passes the limit fails, and so does the state, even if the plugin then
says that it saved it. Its hash is the SHA-256 of these bytes: `pathos-state-v1` in
ASCII and a zero byte, the number of bytes of the state as a little-endian
64-bit number, and the bytes of the state. The file holds the bytes as they
are and is named by the hash, with the extension `state`, in the folder of
the assets. States are written, checked and copied as ADR 40 says for assets.

An identifier is one word of 1 to 128 printable ASCII characters, a hash is 64
lowercase hex digits, and a value is the bits of a 64-bit float as a decimal
number. A line with another word in their place does not parse. A parameter
identifier of 2^32 or more, or an asset whose frames or rate are not from 1 to
2^32 - 1 or that does not have one or two channels, is rejected. Setting a
plugin starts it with no state, no parameters and no freeze, even when it is
the plugin the track has. A state holds a value of every parameter, so setting
it empties the parameters, and those set later apply on top of it.

A track with a plugin is outside the reference render. Freezing the track
plays it through the host from frame 0 and stores the result as an asset; a
command records the asset on the track. The reference render, the
measurements (ADR 36) and the stored hashes use the frozen audio. A track
whose plugin is not frozen is silent in the reference render, and the render
reports which tracks those are, so that a review does not take the silence
for the song. An edit that changes what a frozen track would play, such as a
note or a parameter of the plugin, removes the freeze; the model states which
edits do. It compares the tempo changes, the notes of the track in ticks of
the song, and the plugin with its state and parameters before and after each
command, and removes the freeze of each track for which they differ. A volume,
a pan, a mute, a solo or an empty clip therefore keeps it. Undo and redo
restore a freeze with the rest of the project. Playback uses the frozen audio where a track is frozen and the
plugin otherwise.

In the render, in playback and in the comparison with REAPER (ADR 33), a
frozen track plays its audio from the start of the song: after the conversion
to the rate of the render, frame n of the audio is frame n of the song, and
after its end the track is silent. Mono plays on both channels. The volume,
the pan, the master volume, the mute and the solo apply as to other tracks,
also while it plays, and the track keeps its place in the sum. A sample
follows from its position alone, so a seek, a loop and an edit play the right
frames at once, without a state. Nothing fades frozen audio: it can click when
playback starts in its middle, at the ends of a loop, and when an edit, a mute
or a solo starts or stops it.

A track with a plugin plays no notes on the built-in instrument, frozen or
not. A note that sounds when its track gets a plugin is one that the new plan
lacks (ADR 39): it is released and fades out over 5 ms, with the frozen audio
added to it if the track is frozen at once. When the plugin is removed, the
frozen audio stops at once, and a note that started before is heard from its
next start. A freeze, or a change that removes one, starts or stops the frozen
audio at once and does not change the notes, since a track with a plugin has
none that sound. An undo and a redo do the same. Other tracks do not change by
a bit.

The render and the plan report the tracks that are silent because their
plugin is not frozen. A track that is muted, or not soloed while another is,
is silent anyway and is not reported. A track without notes is reported, since
a plugin can sound without them and pathos cannot know whether it does. The
measurements (ADR 36) have the same list for the master. As each track is
measured alone and unmuted, they also say for every track whether its plugin
is not frozen. A song lasts at least as long as its frozen audio, so that they
include what rings on after the last clip. A track header in the window says
whether the plugin of its track is frozen, and `NOT FROZEN` stands out on a
reported track.

### Consequences

* Good, because a plugin that crashes costs the sound of its track, not the
  session.
* Good, because the unsafe code that calls plugins lives in one binary, apart
  from the app and from the crates that the model specifies.
* Good, because the reference render needs no plugin installed: a project
  with frozen tracks renders the same on a machine without them.
* Good, because CLAP and VST3 are each written once for both platforms.
* Bad, because passing audio between processes costs time in every block and
  may add a block of latency.
* Bad, because an agent can measure a plugin track only after it is frozen,
  and freezing a long track takes as long as rendering it.
* Bad, because frozen audio that is cut can click.
* Bad, because a plugin that loads its sounds after its state can miss the
  first notes of a freeze, since the host does not know when it is ready.
* Bad, because every freeze stays in the folder and in what is checked when a
  project is opened.
* Bad, because three formats are three hosts to write and keep working.
* Bad, because a project with a plugin that is not frozen sounds different,
  or not at all, on a machine without that plugin.
* Neutral, because a format of sandboxed devices that keeps the render
  deterministic, for example in WebAssembly, is left to a later decision.

### Confirmation

* A test kills the host process during playback and expects the other tracks
  to play on, with silence on the plugin's track.
* A test renders a project with a frozen plugin track without the plugin and
  expects the stored hash.
* A property test compares frozen tracks, next to others and cut into blocks
  of any size, with a formula, bit for bit. The property test of ADR 39 plays
  edits that set, freeze and remove plugins.
* Tests expect the list of silent tracks for each combination of a plugin, a
  freeze, a mute, a solo and notes.
* A test compares the hashes of known states with stored ones.
* REAPER renders scenarios with frozen tracks in mono and stereo, at the rate
  of their audio, within the limits of ADR 33.
* `tests/no_allocation.rs` covers edits that add, change and remove frozen
  tracks during playback.
* `tests/architecture.rs` and `deny.toml` allow the crates that bind plugin
  formats only as dependencies of `pathos-plugin-host` and of the plugin that
  its tests load, which is never shipped.
* CI checks `tla/PluginBlocks.tla` with TLC: the app never takes a result that
  is being written, plays a block out of place, waits for the host or loses a
  note-off for good, and a host that has not stopped does every block. The
  loom tests of `pathos-plugin-ipc` check the ring on weak memory, also that
  a block gets its own song position or none, and its own songs as events.
  They also check the host's queue of values: no value is torn, lost, seen
  twice or out of order, a full queue frees its slots, and a group is
  answered only once the plugin has its values. In the queue of outputs, the
  main thread that has an answer has the loss before it too, and gets a loss
  after the outputs before it and before those after it.
* In the host's process, tests find that the audio thread copies a gesture in
  a block or a flush, and a flood of outputs, without an allocation, that
  meters are dropped and invalid values, a loss, a mark of the state and a
  rescan of the values are other changes, and that a plugin without state
  has only other changes. With the real host, a live run says each change
  with the settings that the plugin had, also one before its first block and
  one before a group of values. Generated gestures in all orders find that a
  clean one ends once with its last value and anything inside it is unclear.
* CI checks `tla/PluginEdits.tla` with TLC, with two documents and two runs
  in `PluginEdits.cfg` and more changes and edits in one run in
  `PluginEditsMoreChanges.cfg`: no edit comes from another document, run or
  settings, one answer makes at most one edit, neither an echo nor a check
  takes a redo away, a state edit is of the latest settings, a change during
  a capture is captured again, and once nothing is on its way the plugin has
  the project's voice or the window offers `Keep settings`. Each of these
  fails in a deliberately wrong copy. Tests of `pathos-live` check the same
  rules on the session, and with the real host a run says whether its
  plugin's saves compare, stores a new state and finds a change from before
  a group of values.
* Tests of `pathos-live` find that a drag of a parameter sends one group at
  a time and then its newest value, makes one edit when it is let go, or none
  if the project has the value, takes the plugin back with `Escape` by a
  value or a reload, asks for no capture meanwhile, and is refused for a
  plugin that cannot save. Tests of the window drag a slider, filter the list
  and refuse a read-only parameter. With the real host, a run lists its
  plugin's parameters with the values it has and which are read-only.
* With the real host process, tests cancel a host that hangs at its start and
  one whose plugin hangs as it is loaded, and expect that no process is left.
  They check that a refused parameter leaves the plugin unchanged, that a
  latency that is set applies from the first frame, that an active plugin
  gets each group of 0 to 16384 values whole and is not answered `Done`
  when it crashes on the way, and every field of the
  song that the plugin gets, at the first frame of each call. A block that is
  split into calls sounds the same as one that is not, and a state is kept up
  to its limit and refused one byte after it.
* With the real host process, the test plugin registers timers and files.
  Tests find that each call is on the main thread, that a timer that a call
  removed is not called, that a number registered again is not told of an
  event of the old one, that a number closed while it is registered is told
  once, and that the host closes no file. A file that is always ready leaves
  room for timers, requests, a freeze and playback, and a timer that hangs
  ends the host at the deadline of a request. On macOS, work that the plugin
  puts on the main queue runs on the main thread while the host waits.
* With the real host process, tests of the plugin's window start a virtual
  X server of their own and never use the desktop's display. They find that
  the plugin's window is embedded in one of the host's with the title, its
  size and a close button; that the close button and Escape close only the
  window, once; that a size that the user gives is adjusted, taken or
  refused by the plugin; that what it asks from another thread or inside a
  call is done after the call; that a plugin that cannot be embedded floats,
  and one that destroys its floating window is destroyed once; that with
  only Wayland it floats, and without a display the reason is given; and
  that a click in the window reaches the app as a gesture or a change, as
  any change of the plugin does. A unit test finds that the window is
  destroyed before its plugin.
* `crates/pathos-plugin-host/tests/no_allocation.rs` covers the audio thread
  while it exchanges blocks with the host.
* A property test makes random edits and finds that what the app compares
  changes exactly when the core removes a freeze, except for `set-plugin` and
  `freeze-track`, which change the freeze themselves.
* With the real host process, a property test freezes random notes, tempos,
  states, parameters, latencies and block sizes. It compares every frame with
  the formula of the test plugin, and changes of the mixer change none. Tests
  cover each limit on the end, and samples that are not finite anywhere. They
  also cover a crash and a hang in each step, a cancel in each step and while
  the blocks of a fast plugin keep arriving, an asset that is damaged after it
  was stored, a folder that cannot be written, a result that no longer fits,
  and a window that goes while the plugin hangs. After each, they find that no
  process is left.
* CI checks that the Nix package on Linux has both programs in one folder,
  that the host starts and that the plugin of the tests is not shipped.
* Locally, as for ADR 34, REAPER loads the same plugin with the same state
  from a converted project, and the two renders are compared by measurements,
  to check the host's timing of events and its compensation of delay.

## Pros and Cons of the Options

### A separate host process, outside the reference render, frozen to audio; CLAP first, then VST3, then Audio Units

* Good, because the determinism of the render does not depend on any plugin.
* Bad, because the exchange between processes is a protocol of its own, which
  needs a specification as the hand-off did (ADR 17).

### Plugins loaded into the app's process

* Good, because it is the least code and has no cost per block.
* Bad, because one bad plugin ends the session, and its code runs on the
  audio thread without any guarantee.
* Bad, because the calls into plugins put unsafe code in the app.

### No external plugins: built-in devices only

* Good, because every sound stays inside the reference render.
* Bad, because the sounds of a current pop production cannot all be rebuilt,
  and users cannot bring the instruments they own.

## More Information

* The VST3 license: <https://steinbergmedia.github.io/vst3_dev_portal/pages/VST+3+Licensing/VST3+License>
* The CLAP host library in Rust: <https://github.com/prokopyl/clack>
* Not yet checked: that REAPER loads CLAP plugins from a converted project on
  Linux, that a real plugin's window works embedded on an X11 desktop and
  under XWayland, and that plugin windows open as separate windows under
  Wayland without XWayland. A
  freeze was made only with the test plugin and with Surge XT from the Nix
  store. Plugins from outside the Nix store, which can need libraries of
  another system, plugins with a license, a signed app and bundles on macOS,
  and whether five seconds at -120 dBFS suit real sounds are not checked.
