# Usage

The window shows a bar of transport controls at the top, a timeline of tracks
and MIDI clips under a ruler, a piano roll for the selected clip above the
bottom, and the keys or the latest message at the bottom. Use `Cmd` instead of `Ctrl` on macOS.

## Editing

- `T` adds a track, and a double click on a lane adds a one-bar clip.
- The mouse wheel or a trackpad over the tracks scrolls them when they do not
  all fit. A new track scrolls into view.
- Dragging a clip moves it by whole beats, also to another track.
- `S` splits the selected clip at the beat under the pointer, and `Delete`
  deletes it.
- A click in the piano roll adds a sixteenth note, and a click on a note
  removes it.
- The piano roll shows a keyboard from C2 to C6 at its left and numbers the
  beats of the clip above it; its notes take the color of the clip's track.
- `Ctrl-Z` and `Ctrl-Shift-Z` undo and redo.

## Mixing

- Each track has a color, shown at the left of its header and on its clips. The
  clips of a muted track are fainter.
- `M` in a track's header mutes it and `S` solos it.
- Dragging the volume up or down changes it by a quarter decibel a pixel, and
  dragging the pan (`C`, `L` or `R`) left or right moves the track between the
  channels. A double click returns either to its default. Both are heard while
  they are dragged.
- `Master` at the right of the top bar is the volume of the whole song,
  dragged and reset like a track's volume. It does not change the metronome.
- The two bars beside it meter the left and right channel of the song during
  playback, from -60 dB to +6 dB: green up to -6 dB, yellow up to full scale
  and red past it. A mark on each bar holds its latest peak for two seconds.

- A track with a plugin does not play its notes on the built-in instrument.
  While it is frozen, it plays its frozen audio, with its volume, pan, mute and
  solo as for other tracks. Otherwise it is silent, and its header shows
  `NOT FROZEN` unless it would not be heard anyway. The window cannot set or
  freeze a plugin; a project file or a proposal of an agent can name one.

## Playback

- `Space` or the play button plays and stops, and `Home` or the button before
  it returns to the start. Playback from the start matches the offline render
  sample for sample. After a jump to another place, a note is heard from its
  next start.
- An edit during playback is heard from the next block of audio, and the
  tracks it does not change sound as before. A note that sounds goes on with a
  new volume or pan. It fades out when the edit removes it, changes where it
  starts or ends or its pitch, or mutes its track. A new velocity is heard
  from the next start of the note, and so is a new note that starts before the
  playhead. Turning the loop or the metronome on or off leaves the notes that
  sound.
- A note that sounds fades out when its track gets a plugin. Frozen audio
  starts and stops at once, without a fade, so it can click after a jump, at
  the end of a loop, and when its track is muted, soloed, frozen or unfrozen.
- If frozen audio is missing, damaged or at a sample rate too far from that of
  the audio device, playback stops, the bottom shows the problem, and `Space`
  tries again. The first playback of audio at another rate than the device's
  waits for its conversion, about half a second for each minute of it.
- The top bar shows where the playhead is, as bar, beat and sixteenth, the
  time from the start, and the tempo there.
- `L` or the `Loop` button loops the selected clip, or every clip when none is
  selected, and stops looping when a loop is on. The ruler marks the loop. At
  its end the notes that sound fade out. The loop is not saved in the project.
- `K` or the `Metronome` button turns the metronome on and off. It clicks on every beat during playback,
  higher on the first beat of each bar, and is not in a rendered file.

## Files

- `Ctrl-S` saves and `Ctrl-Shift-S` saves under a new name; `Ctrl-O` opens a
  file.
- `cargo run -- song.pathos` opens `song.pathos`, or creates it on the first
  save.
- A project file lists the edits that built the project, one per line, so undo
  still works after reopening it.
- The frozen audio and the plugin states of `song.pathos` are in the folder
  `song.pathos.assets` beside it, so move and rename both together. Saving
  under a new name copies what the project needs, also for undo, into the
  folder of the new file. Nothing is deleted from a folder.
- A project does not open when something that it needs is missing from the
  folder or is wrong there, and the message names it. The project that was
  open stays.
- Closing the window with unsaved changes asks whether to save them first.

## Agents

An agent, such as a coding assistant, can read the open project and propose
edits to it through `pathos-mcp`, an MCP server (ADR 5, ADR 35). Build it and
register it with the agent, for example with Claude Code:

```sh
nix build
claude mcp add pathos -- "$PWD/result/bin/pathos-mcp"
```

- The agent's tools are `get_project`, `propose_commands`,
  `get_measurements`, `report_finding` and `get_proposal`. It reaches the
  window that is open; only one window at a time answers.
- To review a mix, ask the agent to. `get_measurements` renders the project
  and measures each track alone and the master: loudness in LUFS, true peak,
  octave bands and phase correlation, for the whole song and bar by bar. They
  use the audio of frozen tracks and list the tracks that are silent because
  their plugin is not frozen. No audio leaves the machine; the agent gets the
  numbers only.
- A finding of a review points at a track, or the master, and a range of
  bars, which the lanes mark. It may come with commands that address it; one
  without commands can only be dismissed.
- An agent only proposes. A proposal appears at the top right with its summary
  and what it changes. `Enter` or `Apply` applies it, and `Escape` or
  `Dismiss` dismisses it. Undo takes its commands back one at a time.
- A proposal with a rejected command is refused, and the agent is told which.
- A proposal can name frozen audio or a plugin state only once the project was
  saved, and only when its folder has it. This is checked again when the
  proposal is applied. If something is missing then, the message names it, and
  the proposal stays.
  A proposal goes stale when the project changes before it is applied.
- The window listens on `$XDG_RUNTIME_DIR/pathos/agent.sock`, or on
  `$PATHOS_SOCKET` when it is set, for the window and `pathos-mcp` alike.
