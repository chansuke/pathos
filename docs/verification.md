# Verification

Run `scripts/verify` before a pull request. It prints one line per step,
keeps each step's log in `target/verify/logs/`, and writes
`target/verify/summary.md`, which says what to fix for each failed step and
lists the items below that the change triggers.

| Mode | What it runs |
|---|---|
| `scripts/verify quick [--staged]` | `cargo fmt`, `cargo clippy`, `cargo deny`, the tests of every crate but the core, and `scripts/check-escape-hatches.sh` on the lines added since `origin/main` (or staged lines with `--staged`); the pre-commit hook runs `scripts/verify quick --staged` |
| `scripts/verify` | `quick`, then `lake -d spec build`, the audit of `spec/theorems.txt` and `spec/definitions.txt`, the window close-policy fixture, `cargo test -p pathos-core` (which defaults to `PROPTEST_CASES=2000` locally; CI's Spec workflow runs with `PROPTEST_CASES=10000`), the check that new proptest seeds are committed, the loom tests and the ADR index |
| `scripts/verify mutants` | `cargo mutants` on the lines of `crates/pathos-core`, `crates/pathos-dsp`, `crates/pathos-assets`, `crates/pathos-folder`, `crates/pathos-agent`, `crates/pathos-window`, `crates/pathos-measure`, `crates/pathos-render`, `crates/pathos-plugin-ipc`, `crates/pathos-plugins`, `crates/pathos-playback`, `crates/pathos-live`, `src/live.rs` and `src/controller.rs` changed since the merge-base with `origin/main`, as CI does for a pull request (weekly CI mutates `pathos-core`, `pathos-agent` and `pathos-window` in full; CI splits the mutants into shards with `--shard`; ADR 13) |
| `scripts/verify tla` | TLC on each specification in `tla/` (ADR 17) |
| `scripts/verify kani [--harness NAME]` | the Kani harnesses of the core, or one of them, plus the cover-property check (`scripts/check-kani-covers.sh`, ADR 11); run it outside `nix develop` |
| `scripts/verify reaper` | the comparison with REAPER (ADR 33, ADR 34), on Linux |
| `scripts/verify full` | the default, then `tla`, `mutants` and `nix build` with `scripts/check-package.sh` |

`--base REV` compares with another revision than `origin/main`.

The items below are what the steps cannot decide on their own. The script
`scripts/verification-checklist.sh [BASE]` prints those whose trigger matches
a change: a path is a shell pattern in which `*` also matches `/`, and an
added-lines pattern is an extended regular expression matched against the
lines the diff adds.

## Adding and removing items

Add an item when a check cannot express the rule and a diff shows when it
applies. Cite the ADR or the commits behind it. Remove an item when a test,
a lint or a CI step now catches the mistake on its own.

## Items

### Window protocol and replay

- Paths: `crates/pathos-window/src/*`, `src/runner.rs`, `spec/WindowProtocol.lean`, `spec/window-close.txt`
- Check: Review the action/effect protocol, snapshot ordering assumptions, close authorization and replay compatibility in [window verification](window-verification.md). In the dev shell run `lean --run spec/WindowProtocol.lean` and compare its output with `spec/window-close.txt`, then run `cargo test --locked -p pathos-window invariants::`. The standalone window projection is not included in the core model's audit; changes to its statements and fixture need explicit human review.
- Basis: ADR 19, ADR 42.

### The model changes first

- Paths: `crates/pathos-core/src/*`
- Check: A change to what a command does starts in `spec/`, and the same pull
  request changes both. If the differential tests fail, the Rust core is
  wrong unless the model was meant to change. Add a failing trace that sits
  on a boundary of a rule to `core_agrees_with_model_on_boundaries`.
- Basis: ADR 2, ADR 3, ADR 4.

### Definitions and theorem statements get a human review

- Paths: `spec/Pathos/*`, `spec/Pathos.lean`, `spec/Audit.lean`, `spec/Main.lean`
- Check: Name each definition that `spec/definitions.txt` shows as changed
  and each restated theorem in the pull request, so that a reviewer reads
  them. Never weaken a statement to make a proof go through.
- Basis: ADR 9, ADR 12.

### A new command gets a Kani harness and reaches the generators

- Paths: `crates/pathos-core/src/project.rs`
- Check: `harnesses` in `crates/pathos-core/src/project/verification.rs`
  matches every `Command`, but it builds only under Kani, so a new command
  compiles without a harness until Kani builds it. Give it one, run
  `scripts/verify kani --harness <name>`, and check with
  `cargo test -p pathos-core --test differential generators_reach_every_rule -- --nocapture`
  that the generators reach its rule.
- Basis: ADR 11, ADR 16.

### The render agrees with REAPER

- Paths: `crates/pathos-core/*`, `crates/pathos-dsp/*`, `crates/pathos-assets/*`, `crates/pathos-render/*`, `crates/pathos-folder/*`, `crates/pathos-reaper/*`
- Check: The pre-push hook runs the comparison (`scripts/verify reaper`)
  before the push. Put the line it prints, `REAPER comparison: passed <key>`,
  in the pull request. The key (`scripts/reaper-key`) names the code that was
  compared, so a line from an older push fails CI. When REAPER disagrees, find
  whether pathos, the converter or the JSFX instrument is wrong, and record
  a deliberate difference in an ADR.
- Basis: ADR 7, ADR 33, ADR 34.

### The render is the same on every platform

- Paths: `crates/pathos-dsp/src/*`, `crates/pathos-assets/src/*`, `crates/pathos-render/src/*`
- Check: The hash tests in `crates/pathos-render/tests/render.rs` and
  `crates/pathos-dsp/tests/resample.rs` and the ids in
  `crates/pathos-assets/tests/asset.rs` are checked on Linux x86_64, Linux
  arm64 and macOS in CI. A deliberate change to the render or the resampler
  changes its hashes; write the new values with the reason in the commit. The
  id of an asset or a plugin state never changes, since the projects on disk
  name it.
- Basis: ADR 15, ADR 32, ADR 40, ADR 41.

### The audio thread stays within the hand-off

- Paths: `crates/pathos-playback/src/*`, `crates/pathos-dsp/src/*`, `crates/pathos-render/src/*`, `tla/*`
- Check: The engine, with the devices it runs, does not allocate or free
  while it fills a block (`tests/no_allocation.rs`). A change to `handoff.rs` or
  `state.rs` keeps `tla/SnapshotHandoff.tla` in step; run `scripts/verify tla`.
- Basis: ADR 17, ADR 18, ADR 25, ADR 38, ADR 39, ADR 41.

### The exchange with the plugin host stays within its specification

- Paths: `crates/pathos-plugin-ipc/*`, `crates/pathos-plugin-host/*`, `tla/*`
- Check: A change to `ring.rs` keeps `tla/PluginBlocks.tla` in step; run
  `scripts/verify tla`. The app's audio thread does not wait, allocate or free
  in `Playback::exchange` (`crates/pathos-plugin-host/tests/no_allocation.rs`).
  Every value read from the shared memory or the control channel is checked
  before it is used. A change to the layout of the memory or to a message
  changes `VERSION`. A call into the plugin is on the thread that the CLAP
  headers name.
- Basis: ADR 17, ADR 41.

### The edits of a live plugin stay within their specification

- Paths: `crates/pathos-live/src/*`, `crates/pathos-plugins/src/live.rs`, `src/live.rs`, `tla/*`
- Check: A change to how a live plugin's changes, captures or answers become
  edits keeps `tla/PluginEdits.tla` in step; run `scripts/verify tla`. Each
  invariant there must still fail in a deliberately wrong copy, as the pull
  request that added it showed. The window syncs the runs after each edit,
  so the session's voice is the project's when an answer comes; an edit path
  that skips the sync breaks that. A value that the user drags is in the
  plugin and not in the project until the button is let go, so nothing may
  be captured meanwhile, or a capture would keep a value that `Escape` takes
  back.
- Basis: ADR 17, ADR 41.

### The main loop of the plugin host is checked without mutants and on a Mac

- Paths: `crates/pathos-plugin-host/src/main_loop*`, `crates/pathos-plugin-host/src/files.rs`, `crates/pathos-plugin-host/src/timers.rs`, `crates/pathos-test-plugin/src/main_loop.rs`
- Check: No mutation row covers the host, so break each rule that the change
  touches in a copy, such as calling a timer that a call removed, telling a
  number registered again of an old event, or closing a file of the plugin,
  and see a test in `crates/pathos-plugin-host/tests/main_loop.rs` or a unit
  test of the host fail. Keep the rules of timers and files out of
  `main_loop/run_loop.rs` and `cocoa.rs`, which only wait and handle events
  on macOS. On a real Mac, with a plugin whose window is open, check that
  timers, files and requests go on while the window is open, moved, closed,
  and after a menu, a live resize or a modal dialog of the plugin ends.
- Basis: ADR 41.

### A plugin's window is checked without mutants and on real desktops

- Paths: `crates/pathos-plugin-host/src/plugin/gui.rs`, `crates/pathos-plugin-host/src/window.rs`, `crates/pathos-plugin-host/src/x11.rs`, `crates/pathos-plugin-host/src/cocoa.rs`, `crates/pathos-test-plugin/src/window.rs`
- Check: No mutation row covers the host, so break each rule that the change
  touches in a copy, such as trying a floating window before an embedded
  one, hiding a window that the plugin destroyed, destroying the plugin
  before its window, or losing a close that the plugin asked for from
  another thread, and see `crates/pathos-plugin-host/tests/window.rs` or a
  unit test of the host fail. Keep the rules in `gui.rs` and `window.rs`,
  and only the system's window in `x11.rs` and `cocoa.rs`. On Linux those
  tests start a virtual X server of their own and never use the desktop's
  display; keep it so. On macOS they need the window server of CI's runner;
  a test that finds none says `skipped` in its output, so read the macOS
  job's log and check that they ran. The tests cannot show that a real
  plugin draws, types or scales well, so open a real plugin's window on an
  X11 desktop, under XWayland, in a Wayland session without XWayland, and
  on a real Mac with a native plugin, and check focus, typing, menus,
  scaling on more than one screen, resizing, the close button, Escape, full
  screen and spaces on macOS, and that a knob turned in it is kept in the
  project.
- Basis: ADR 41.

### A new input of a plugin joins what the track plays

- Paths: `crates/pathos-plugins/src/freeze/*`, `crates/pathos-plugin-ipc/src/block.rs`, `crates/pathos-plugin-host/src/*`
- Check: A freeze stays as long as the model's `Project.played` is the same,
  and a result is put into the project only if `Played` is. So whatever else
  can change what a plugin plays, such as a meter, an audio input or a file
  that the project names, must be in `Project.played` in `spec/` first, and
  then in `Played` and its tests. Otherwise an old freeze stays although the
  track would sound different. No test can know of an input that is new.
- Basis: ADR 41.

### Both programs of a package are in one folder

- Paths: `flake.nix`, `Cargo.toml`, `crates/pathos-plugin-host/Cargo.toml`, `crates/pathos-plugin-ipc/src/app.rs`, `scripts/check-package.sh`
- Check: The window starts the `pathos-plugin-host` in its own folder. CI
  checks this with `scripts/check-package.sh`, but only in the Nix package on
  Linux, and loads no plugin there. Run each package that changed on its own
  platform, such as on a Mac, and freeze a track with a plugin from outside
  the Nix store.
- Basis: ADR 41.

### The window is looked at

- Paths: `src/main.rs`, `src/view.rs`, `src/agent.rs`, `src/plugin_panel.rs`, `crates/pathos-window/src/layout.rs`, `src/theme.rs`
- Check: No test draws the window. Run `cargo run` inside `nix develop` and
  look at what the change draws, at the default size and a small one.
- Basis: ADR 26 to ADR 29, ADR 41.
