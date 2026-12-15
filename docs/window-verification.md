# Window verification after the Silon migration

Scope: Pathos main at [24b6ac2](https://github.com/chansuke/pathos/commit/24b6ac21267054ec2fd00b21c9b3d2e176cec662)
(PR [#107](https://github.com/chansuke/pathos/pull/107), ADR 42) and Silon main
at [8be3484](https://github.com/chansuke/silon/commit/8be348429ac67d876a2f78fbd3cbe54d21da2bc6).
Pathos locks the published Silon libraries to 0.1.1; the repository source is
reviewed separately, not assumed to be byte-identical to the registry release.

## Boundary

`PathosWindow::update(&mut WindowState, WindowAction)` produces a
`Command<WindowEffect>`; `subscriptions` is calculated from state.
`pathos-window` owns the editor projection, dirty state, close intent, UI
gestures and subscription selection, not the filesystem, clock, device or
plugin host. The runner owns an independent `Controller` and feeds
`RuntimeSynced` actions back to the store. Its synchronous work happens
on the application thread, while follow-up actions come through futures.
This is a replicated projection, not a single authoritative document.

The Silon store reconciles subscription keys before running effects, and
drops stopped tasks and checks their keys before dispatch. The framework's
history folds dropped entries into its base; it replaces adjacent entries
with the same coalesce key only when applying both gives the same state as
applying the last. Replay deserializes the actions and calls update, discarding
effects. It does not save files, replay audio, or drive a plugin twice.
See [Silon Store](https://github.com/chansuke/silon/blob/8be348429ac67d876a2f78fbd3cbe54d21da2bc6/crates/silon-gpui/src/store.rs),
[history](https://github.com/chansuke/silon/blob/8be348429ac67d876a2f78fbd3cbe54d21da2bc6/crates/silon-gpui/src/history.rs)
and [core verification](https://github.com/chansuke/silon/blob/8be348429ac67d876a2f78fbd3cbe54d21da2bc6/crates/silon-core/src/verification.rs).

## Contracts and ownership

| Priority | Contract | Owner and check |
|---|---|---|
| P0 | Non-discard close is allowed only when the document and live settings are clean, no save is waiting, and either the user requested a clean close or an active close-after-save intent receives a successful terminal outcome. A failed outcome or contradictory success/failure is not success. | Lean WindowProtocol, 32-row reducer conformance, runner recheck |
| P0 | A discard answer requires an active close prompt. A repeated request cannot bypass a prompt or in-progress save. Failed/cancelled save clears the close intent; a later ordinary save does not unexpectedly close the app. | Reducer regressions; explicit DiscardAndClose effect |
| P0 | A successful Open replaces a document only if it is still safe to open when the file picker returns, not just at picker creation. | Reducer and controller checks |
| P0 | A SaveWait event must carry the currently requested generation; absent/stale generation has no effect and leaves state unchanged. One generation persists for one continuous observed wait; a new observed wait gets a new generation. | Lean abstract timer predicate, headless event regressions, Silon subscription lifecycle |
| P0 | Persisted checkpoint must refer to the same document and edit prefix that was durably written; no later edit or live setting can be marked saved by an obsolete acknowledgement. | Existing file tests, reducer tests; stronger protocol still needed (below) |
| P1 | Every accepted editor edit emits exactly one matching ProjectEdited; rejected edits emit none and do not extend the trace. Undo/Redo are edits in the append-only document trace, even when the present project equals its saved project. A new accepted edit invalidates redo; clip IDs never go backwards. | Core Lean History/Trace/WellFormed, differential tests, Kani; reducer integration tests |
| P1 | A valid runtime edit delta is applied exactly once and in order; replacing a document invalidates old deltas, dialogs and plugin gestures. | Existing replacement tests; follow-up protocol |
| P1 | Replay of JSON actions from the same base under the same reducer version gives the same state and subscriptions. Coalescing requires last-wins state equality for every reachable state; the effect log need not be identical because preview effects ran before replay. | Silon History/Kani and Pathos reducer replay/active drag tests |
| P2 | AnimationFrame iff playing, meter active or live animating; LivePoll and SaveWait iff their respective required state is present. | Existing subscription tests and mutants |

The checkpoint is intentionally an edit-count comparison, not a comparison
of the current project graph (ADR 19). This preserves the complete edit log
and allocator history after undo and redo. It is valid for one ordered
document trace with a trusted checkpoint; it is not a document identity.

## Changes in this increment

Before the change a failed initial write reported neither completion nor
failure, leaving `closing_after_save` set; a later successful ordinary save
could then emit CloseWindow. A timeout/tick discarded the generation stored
in its subscription, and a picker response did not redo the unsaved check.
Repeated close while a live capture waited could skip the wait if the
project appeared clean. These are concrete control-flow gaps; the current
Silon subscription cancellation already reduces the stale timer risk in
normal GUI use, so this is defense in depth rather than a claim of an
observed live data loss.

The reducer consumes terminal outcomes, refuses unprompted discard, checks
the guard on both open actions, and accepts only matching generation-tagged
timer callbacks. The runner checks authoritative dirty/live-wait state
before non-discard close and rechecks `can_open` before reading a selected
file. Old unit timer actions remain deserializable but are inert on dispatch.
The new `save_failed` field defaults to false in old JSON. Historical
replay across changed reducer semantics is not guaranteed.

`spec/WindowProtocol.lean` describes the post-sync close decision, proves
the authorization condition and intent consumption, and states the timer
predicate. Its executable outputs all 32 Boolean cases in
`spec/window-close.txt`. The Rust test drives the actual reducer from
that fixture, including contradictory outcomes and live-only dirty
snapshots. The existing Spec workflow compares the fixture with Lean
before running the tests. This is not a proof of the Rust implementation
or the filesystem; the projection has explicit assumptions. The core
`Pathos` Lean library and its existing audited theorem/definition
inventories are unchanged. Review statements in this separate, no-warning
model explicitly; if the window model grows, extend the audit with its
own inventory rather than mixing it with the core.

## Verification responsibilities

- Lean: state what is correct at the domain and window protocol boundaries,
  with executable differential conformance. Keep the existing core model as
  the specification of edits, project well-formedness, history and schedule;
  do not port its entire DAW or pixel geometry into a second window model.
- Kani: bounded checks against actual Rust for arithmetic, indexing,
  edit/history invariants and small protocol helpers with symbolic inputs
  (Silon has generic history proofs). The five-Boolean close decision is
  already exhaustively covered here, so duplicating it in Kani adds little.
  The next useful window Kani target is the generation/sequence allocation
  and acceptance helper after extracting it into a small leaf module; assert
  non-reuse and boundary behavior, with cover properties. Avoid feeding full
  WindowState, serde, GPUI, strings and plugin IO into CBMC.
- TLA+/TLC (existing ADR 17): model interleavings among the runner, UI,
  callbacks, capture, file save and open. This is the correct next step for
  cross-thread ordering and liveness, not an unbounded Kani loop.
- Mutation testing: the existing window package row mutates changed Rust
  on PRs and the whole package weekly. Kill removal or inversion of the dirty,
  outcome, active-prompt and generation guards using the reducer tests.
  Do not add exclusions or replace differential tests with line coverage.
  Check the mutation result before merging; runner.rs is not currently in
  the mutation selection, so its OS-facing guards need targeted runner or
  controller contract tests rather than claiming they were mutated.
- Rust tests: fast, hermetic TestHarness tests for effects, subscriptions,
  edit-count semantics and replay; boundary integration tests with a fake
  runner for projection/IO and real platform tests for atomic disk writes
  and actual dialogs. Never execute effects during a history replay.

## Remaining P0 work

The current RuntimeSync payload is an unconditional snapshot with
`applied_edits` and no document/session identity, monotonically increasing
sequence or save transaction identity. A follow-up future can be queued
after a newer user action; it is not proved that all completion snapshots
arrive in controller order. The current change is not an exactly-once
protocol. For the next increment:

1. Introduce a document epoch that changes on successful Open/New, a
   monotonic runtime sequence, and a distinct save request ID carried
   through prompt, capture, completion and failure. Old or duplicate
   completions must be no-ops; reject gaps or request a full authoritative
   resync rather than silently applying an out-of-order delta. Ensure ID
   exhaustion fails closed instead of relying on wrapping equality.
2. Carry the document epoch and its saved trace revision (or exact trace
   prefix identity) on checkpoint acknowledgements; only the acknowledged
   revision is clean. Make a successful replacement plus its checkpoint one
   atomic protocol transition. Correlate Open/Save/Close picker answers with
   their own request IDs, not just the fact that some prompt is open.
3. Model the asynchronous protocol in TLA+ including duplicate, delayed,
   stale, reversed and lost notifications, IO failure and cancellation;
   verify safety for all explored traces and liveness only with explicit
   fairness/response assumptions. Differentially exercise a fake runner.
4. Expand coalescing checks to all reachable drag/slide states and JSON
   boundary values (NaN/Infinity are not valid JSON). Test bounded-history
   folding through Silon and do not compare the replayed effect stream
   against every originally executed preview. Version recorded actions if
   persisted introspection histories must replay across releases.

## Commands

Inside the repository dev shell:

```sh
lean --run spec/WindowProtocol.lean > /tmp/window-close.txt
diff -u spec/window-close.txt /tmp/window-close.txt
cargo test --locked -p pathos-window invariants::
cargo test --locked -p pathos-window
scripts/verify
scripts/verify mutants
```

Run the existing Kani and TLA checks when changing their respective protocol
or core algorithms. Do not consider an unrun test or a model-only proof a
verified end-to-end claim.
