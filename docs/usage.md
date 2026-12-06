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
  solo as for other tracks. Otherwise it is silent.

## Plugins

Freezing with plugins is an early preview. It is not ready for real
productions: opening a project still checks every freeze that it ever had, and
converts its frozen audio before the window reacts. Three minutes take 69 MB,
also for each freeze that was replaced. A plugin plays its state or
parameters if the project has some, such as from its own window, a proposal
of an agent or a drag in the panel of a loaded plugin, and otherwise its
default sound.

- The control beside the name of a track shows `PLUGIN` without a plugin, and
  otherwise `NOT FROZEN`, `FREEZING` with the percentage, `SAVING` or
  `FROZEN`. `NOT FROZEN` stands out when the track would be heard but is
  silent. A click opens the panel of its plugin, and `Esc` closes it. The
  percentage is that of the longest possible sound, so it can end early.
- Plugin code runs only when you click `Search`, `Rescan`, `Freeze`, `Load`
  or `Load all plugins`. Opening a project or the panel, playing, undo, redo
  and the proposals of an agent start none.
  `Search` lists the installed CLAP instruments. Type to filter them, and
  click one to set it, which is one step of undo and starts it without a
  state, parameters or a freeze. `Remove plugin` brings the built-in
  instrument back.
- pathos searches the folders of `CLAP_PATH`, which are separated by `:`, then
  `~/.clap` and `/usr/lib/clap` on Linux, or
  `~/Library/Audio/Plug-Ins/CLAP` and `/Library/Audio/Plug-Ins/CLAP` on macOS.
  This order is that of pathos, and other hosts can have another. The first
  file with a plugin is used, and the list shows it if there are more copies.
  Add other places, such as a Nix profile, to `CLAP_PATH`. A file that crashes
  or does not answer in 30 seconds is listed as a problem.
- `Freeze` renders the notes of the track with its plugin. Save the project
  first, since the audio is stored beside it. You can go on editing. If you
  change the notes, the tempo or the plugin meanwhile, save it elsewhere, or
  undo something that you can still redo, the result is not used, and the
  bottom says why. A freeze is one step of undo. `Freeze again` can give other
  audio, since a plugin can play differently each time.
- The audio ends after five quiet seconds. A plugin that does not become quiet
  is cut 30 seconds after the last note, or after ten minutes, and the bottom
  says where. A sound that comes back after five quiet seconds is missing. A
  track whose last note ends after ten minutes cannot be frozen.
- `Cancel` ends a search or a freeze. Closing the window or opening another
  project also ends it. Only one runs at a time.
- Only CLAP plugins can be frozen. VST3 and Audio Units can be named in a
  project, but not loaded. A plugin that cannot save its state cannot be
  frozen with parameters that the project has set, since CLAP does not let a
  host restore them.
- If the program `pathos-plugin-host` is missing beside `pathos`, everything
  but searching, freezing and loading still works, and the bottom shows its
  path.

### Live plugins

Playing a plugin live is an early preview too. It plays, opens the plugin's
own window, and keeps what the plugin changes, in its window or by itself,
in the project. A plugin can use CLAP's timers and file descriptors on its
main thread, and on macOS its run loop and main queue. A plugin's window on
macOS has not yet been tried with a real plugin.

- `Load` in the panel starts the plugin of the track in a host process of its
  own, so that the track plays it live. It needs an audio device. If no
  search has listed the plugins yet, `Load` searches first and then starts
  the plugin that it found, unless the project or the plugin changed
  meanwhile. It does not start while another search or a freeze runs; wait or
  cancel it. A frozen track plays its frozen audio and cannot be loaded.
- `Load all plugins` with their number starts every unfrozen CLAP plugin of
  the project that is not loaded, one after another, so that they do not all
  load at once. One that fails does not stop the next. A plugin that is set
  later does not start.
- The panel says `Not loaded`, `Waits to load`, `Loading`, `Live`,
  `Restarting`, `Plugin ended - starts again in 5 s` or `Failed`, with why it
  ended, and counts the blocks of audio that came late or failed. The control
  beside the name of the track says `LOADING`, `LIVE`, `MODIFIED`,
  `CHECKING` while the plugin's state is saved, `LATE` for two seconds after
  a late block, `RESTARTING`, `ENDED` or `FAILED`. A frozen
  track says `FROZEN`, also while its plugin is live.
- A plugin is heard one block of audio, at least 512 frames, plus its own
  delay after the notes are sent, so playback waits that long in silence at
  its start and after a jump. Other tracks are not delayed. An edit of the
  notes or the tempo is heard on a live track up to that much later than on
  the others.
- A plugin that ended after it played starts again after 1, 5 and 30 seconds,
  and then only with `Load again`. One that could not start needs
  `Load again` at once.
- A change of the plugin's parameters, such as from an undo or a proposal,
  reaches the playing plugin at the start of its next block of audio, without
  a restart. The undo of a parameter's first value, and a change of the
  state, start the plugin again with all of its settings. Removing or
  changing the plugin, or opening a project, ends it, and an undo does not
  start it again.
  `Unload` ends it at once, also while it loads.
- The plugin plays what the project has: its state and parameters if the
  project has some, and otherwise its default sound.
- While a plugin is loaded, its panel lists its parameters in place of the
  instruments, with the name, the value as a number and a slider of each.
  Type to filter them by name. Drag a slider to hear the value at once;
  letting the button go keeps the last value as one edit, which an undo takes
  back, and a click without a drag keeps nothing. `Esc` during a drag takes
  the plugin back to the project's settings without an edit: if the project
  has no value of that parameter, this loads the plugin again. A parameter
  that the plugin does not let a host set shows `read-only`, and a plugin
  that cannot save its state shows its values but takes no drag. Unload the
  plugin to choose another instrument.
- `Open window` in the panel of a live plugin shows the plugin's own window.
  Its host process opens it as a window of its own, named after the plugin
  and the track, so it does not stay over the window of pathos. On Linux the
  plugin is embedded in an X11 window, also on a Wayland desktop through
  XWayland. A plugin that cannot be embedded gets a floating window of its
  own, on Wayland or on X11; on a Wayland desktop without XWayland, only
  such a plugin has a window. On macOS the plugin is embedded in a Cocoa
  window, or floats in one of its own; the host shows no icon in the Dock
  and no menu. Some plugins have no window, or none for the display; the
  panel then says why, and the list of parameters still works. While a menu
  of the plugin is open, or its window is being resized or shows a dialog
  on macOS, the plugin's other requests, timers and work for its main
  thread wait until it is done. If a change of a parameter, a save or a
  window request waits more than 10 seconds then, pathos ends the plugin as
  one that hangs and starts it again, and what was changed in the plugin
  and not yet kept is lost. pathos can ask for a save by itself after the
  plugin changed, so close such a dialog within a few seconds on macOS.
  ADR 41 says why the host does not answer during it yet.
  The window's close button, `Esc` in it, and `Close window` in the panel
  close only the window, not the plugin or its sound. `Unload`, a restart of
  the plugin and a change that starts it again close it too. A knob turned
  in the window is kept as any other change of the plugin, below.
- When the plugin reports a gesture that sets one parameter, from its start
  to its end, the project keeps the last value as one edit, which an undo
  takes back. A gesture to the value that the project has already, or one
  that a newer change of the project overtook, makes no edit.
- Anything else that the plugin changes by itself, such as two gestures at
  once, a preset, a value that it does not let a host record, a gesture that
  stays open for ten seconds, or more changes than the host can hold, makes
  the track say `MODIFIED`. Once the plugin has been quiet for a second, at
  most ten seconds after the change, pathos saves the plugin's state into the
  project's folder and keeps it as one `set-plugin-state` edit, which an undo
  takes back. If the state is the one that the plugin had after it last
  loaded or kept its settings, there is no edit. A plugin that keeps marking
  its state is checked less often, up to every 30 seconds.
- Such a check never takes away a redo, and it needs a plugin that saves the
  same bytes twice for the same settings. Otherwise the panel says why and
  shows `Keep settings`, which keeps the state, also when that takes the
  redo away. So does a save that failed, such as before the project was
  saved for the first time: the panel then says
  `Save the project to keep these settings`.
- A save asks each live plugin for its changes, waits up to twelve seconds
  while the window stays usable, and saves the project again with them. If a
  change is not kept, the bottom names its track, and closing the window or
  opening another project still asks first. `Freeze` keeps the plugin's
  changes first and then freezes the track with them. If they cannot be
  kept, it does not freeze; `Use project settings` starts the plugin again
  without its changes and freezes the project's settings. `Unload` of a
  plugin with changes that the project lacks asks first; a second `Unload`
  discards them.
- A plugin does not say whether a change while it gets new settings, such as
  after an undo, is an echo of them or the user's own. pathos counts it as
  part of those settings, so such a change is kept only with the next one.
  pathos cannot know about a change that a plugin makes without reporting
  it; `Keep settings` keeps those too. A state can sound different on
  another machine, since a plugin can use other files or random values.
- A plugin without CLAP's state extension keeps none of its changes, since
  CLAP does not let a host restore its values; they are lost when it is
  unloaded.
- A device that asks for more than 8192 frames at once cannot play a live
  plugin. A plugin that was loaded while the device asked for fewer gets late
  blocks; `Unload` and `Load` it again. pathos does not notice a plugin
  whose main thread hangs while playback is stopped, since it asks nothing
  of it then; its blocks are checked during playback.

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
