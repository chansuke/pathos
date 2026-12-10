---
number: 42
title: Build the GPUI window on Silon and split its pure state into pathos-window
status: accepted
date: 2026-12-08
---

# Build the GPUI window on Silon and split its pure state into pathos-window

## Context and Problem Statement

The GPUI window in `src/main.rs` holds its document editor, audio output,
plugin processes, agent socket, timers, focus handle, and close prompt in one
`Pathos` view that implements `gpui::Render` directly and calls `cx.notify()`
from scattered event handlers and async tasks. While `src/editor.rs` and
`src/controller.rs` already separate much of the logic from `gpui`, the window
itself has no typed effect boundary, no declarative subscriptions, and no
replayable action history for runtime inspection. How should pathos structure
its GPUI window layer while keeping `pathos-core` dependency-free (ADR 3),
preserving the DAW's shared hit-test geometry and dark palette (ADR 26 to
ADR 31), and keeping the proposal-based agent protocol (ADR 35, ADR 36) intact?

## Decision Drivers

* `pathos-core` must remain dependency-free so that the Lean model stays its
  whole specification (ADR 3).
* Window state transitions, key routing, subscriptions, and emitted side
  effects should be pure, serializable, and testable without opening a window.
* Existing DAW layout rectangles, hit testing, and visual appearance (ADR 26 to
  ADR 31) and live plugin isolation rules (ADR 41) must not regress.
* Runtime GUI introspection should be opt-in with zero release overhead and
  coexist cleanly with `pathos-agent` / `pathos-mcp` (ADR 35, ADR 36).

## Considered Options

* Adopt Silon (`silon-core`, `silon-gpui`, `silon-ui`, optional
  `silon-introspect`) with a new pure `crates/pathos-window` crate and the root
  `pathos` crate as the GPUI application
* Keep a single `pathos` crate and adopt Silon only as internal modules
* Keep the hand-written `gpui::Render` loop in `src/main.rs`

## Decision Outcome

Chosen option: "Adopt Silon (`silon-core`, `silon-gpui`, `silon-ui`, optional
`silon-introspect`) with a new pure `crates/pathos-window` crate and the root
`pathos` crate as the GPUI application", because it enforces the boundary
between pure Elm Architecture state and GPUI / IO side effects at the Cargo
crate level while leaving `pathos-core` untouched.

The workspace adds `crates/pathos-window`, which depends only on `silon-core`,
`pathos-core`, `pathos-live`, `pathos-render`, `serde`, and `schemars` — never
on `gpui`, `silon-gpui`, `silon-ui`, `silon-introspect`, or `tokio`. It holds
the pure geometry (`layout`), readout formatting (`readout`), level meter
(`meter`), editing state machine (`editor`), saved-file metadata (`saved`), key
routing (`routing`), serializable view models (`view_model`), and the
`PathosWindow` `silon_core::Feature`. Frequent idempotent actions
(`FrameSynced`, `FrameTick`, `Resized`, `MouseMove`) coalesce in the history so
high-frequency updates do not crowd out user edits.

The root `pathos` crate implements the GPUI shell:

* `src/runner.rs` implements `silon_gpui::AppEffectRunner<PathosWindow>`,
  bridging pure `WindowEffect`s and `WindowSubscription`s (`AgentSocket`,
  `LivePlugins`, `PluginJobs`, `AnimationFrame`, `LivePoll`, `SaveWait`) to
  `Controller`, audio `Output`, file prompts and disk IO, the Unix agent socket
  (ADR 35), and external plugin host processes (ADR 41).
* `src/view.rs`, `src/agent.rs`, and `src/plugin_panel.rs` render purely from
  `&WindowState` and dispatch `WindowAction`s through `silon_gpui::Dispatcher`,
  connected to the `Store` by `silon_gpui::FeatureRoot` with no manual
  `gpui::Render` implementation.
* `src/theme.rs` initializes `silon_ui::Theme` with pathos's dark palette and
  bundled JetBrains Mono font (ADR 31) while retaining the DAW-specific color
  tokens and shared hit-test rectangles (ADR 26 to ADR 29).
* An optional `introspect` Cargo feature (`--features introspect`) turns on
  `silon-gpui/introspect` and `silon-introspect`, serving the `pathos` store
  over loopback HTTP for `silon-mcp` and `inspector-app` without changing
  `pathos-agent` / `pathos-mcp` (ADR 35, ADR 36).

### Consequences

* Good, because window transitions, key routing, close confirmation, parameter
  sliding, and subscription lifecycle are verified headlessly via
  `silon_core::TestHarness`.
* Good, because `views` no longer borrow a mutable root `Context<Pathos>`,
  removing every upward `ROOT_ITEMS` exception in `tests/architecture.rs`.
* Good, because `--features introspect` enables live state inspection, action
  dispatch, replay, and crash capture with zero overhead in default builds.
* Bad, because runtime engines (`Controller`, `Output`, `Live`, `Jobs`,
  `Proposals`) synchronize snapshots back into `WindowState` through
  `RuntimeSynced` actions, adding a projection layer.
* Neutral, because `pathos-agent` continues to own user-accepted music
  proposals (ADR 35, ADR 36) separately from Silon's developer introspection.

### Confirmation

* `tests/architecture.rs` enforces that `pathos-window` never depends on
  `gpui`, `silon-gpui`, `silon-ui`, `silon-introspect`, or `tokio`, and that
  `src/` modules obey `LAYERS` and `VIEWS` with empty `ROOT_ITEMS`.
* `deny.toml` restricts `gpui`, `silon-gpui`, and `silon-ui` to the root
  `pathos` crate (and their internal wrappers).
* `crates/pathos-window` tests run under `silon_core::TestHarness`, verify JSON
  round-tripping of `WindowState` and `JsonSchema` generation for
  `WindowAction`, and verify idempotence of every coalesced action.
* `scripts/verify` and `.github/workflows/mutants.yml` cover
  `crates/pathos-window` in mutation testing.

## Pros and Cons of the Options

### Adopt Silon with a new pure `crates/pathos-window` crate

* Good, because Cargo itself prevents `gpui` or `tokio` from entering the pure
  window state machine.
* Good, because `pathos-core` keeps zero dependencies (ADR 3).
* Bad, because it adds one crate to the workspace and a projection layer from
  runtime engines into serializable `WindowState`.

### Keep a single `pathos` crate and adopt Silon as internal modules

* Good, because it adds no workspace crate.
* Bad, because `silon-core` logic would share a Cargo manifest with `gpui`,
  `cpal`, and `tokio`, weakening the compile-time dependency boundary.

### Keep the hand-written `gpui::Render` loop in `src/main.rs`

* Good, because no migration is needed.
* Bad, because async tasks, timers, and views remain coupled to `Context<Pathos>`
  with no typed effect log, replay, or opt-in introspection.

## More Information

* Silon framework: <https://github.com/chansuke/silon>
