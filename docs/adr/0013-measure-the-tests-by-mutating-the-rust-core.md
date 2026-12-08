---
number: 13
title: Measure the tests by mutating the Rust core
status: accepted
date: 2026-11-14
---

# Measure the tests by mutating the Rust core

## Context and Problem Statement

The differential tests are the merge gate (ADR 4), and
`generators_reach_every_rule` shows that the generators reach every error and
every kind of request. Neither shows that the tests notice a wrong rule: a
generator can reach a rule often and still never produce the input on which an
off-by-one in the Rust core differs from the model. How should pathos measure
whether the tests catch a defect in the core?

## Decision Drivers

* The measure must exercise the real tests against the real core.
* A change to the core must be measured before it merges, at a cost that fits
  in a pull request.
* A defect the tests cannot catch must be visible, not averaged into a score.

## Considered Options

* cargo-mutants: on the lines a pull request changes, and weekly on the whole
  core
* cargo-mutants weekly only
* Hand-written mutations, checked once

## Decision Outcome

Chosen option: "cargo-mutants on the lines a pull request changes, and weekly
on the whole core", because it measures each change when it is made and
catches tests that weaken later.

The Mutants workflow builds the model and runs `cargo mutants` on the crates
covered by the suite. On a pull request it mutates only the lines changed in
`crates/pathos-core`, `crates/pathos-dsp`, `crates/pathos-assets`,
`crates/pathos-folder`, `crates/pathos-agent`, `src/editor.rs`,
`crates/pathos-measure`, `crates/pathos-render`, `crates/pathos-plugin-ipc`,
`crates/pathos-plugins`, `crates/pathos-playback`, `crates/pathos-live`,
`src/live.rs` and `src/controller.rs` (matching `scripts/verify mutants`); on Mondays it mutates `pathos-core`,
`pathos-agent` and `src/editor.rs` in full. The mutants of the exchange
with the plugin host and of the plugins also run the tests with the real
host process. Those of playback run only the tests of `pathos-playback`,
which play live plugins through a host in memory and start no process
(ADR 41). Those of the rules for live plugins run only the tests of
`pathos-live`, which start no process either. Those of the app glue for
live plugins, `src/live.rs` and `src/controller.rs`, run the tests of the
app, which give each live plugin a host that has ended. It fails when a mutant is missed or times out and lists the
missed mutants in the job summary. The mutants are tested in shards
that run side by side, four on a pull request and eight on the schedule: each
shard selects the same mutants with `cargo mutants --shard`, and a job named
`mutants` passes when every shard has passed. A pull request that changes none
of these paths starts no shard.

A missed mutant is a gap in the tests, to be closed with a test or a better
generator. It is excluded in `.cargo/mutants.toml` only when no test can catch
it, with the reason in a comment: the Kani harnesses, which build only under
`cfg(kani)`, and equivalent mutants, which do not change behavior.

The measurement also keeps the lists in the tests complete: `ERRORS` and
`REQUEST_KINDS` are generated from exhaustive matches, and each command must
name its Kani harnesses, so a new error, request or command does not compile
until the tests account for it.

### Consequences

* Good, because a pull request that adds a rule the tests do not catch fails.
* Good, because the weekly run notices tests weakened by changes outside the
  mutated lines, such as a narrower generator.
* Bad, because the whole crate takes about ten minutes, since every mutant
  runs the differential tests.
* Bad, because equivalent mutants have to be found and excluded by hand.

### Confirmation

On the whole crate, cargo-mutants caught 82 mutants and missed 50. 48 of the
missed were in the Kani harnesses, which the tests never build. The other two
were the `Display` of `EditError`, which no test checked and which
`every_error_has_a_message` now does, and an equivalent mutant in
`tick_to_micros`. With both excluded or caught, every remaining mutant of those
functions is caught.

## Pros and Cons of the Options

### cargo-mutants on the lines a pull request changes, and weekly on the whole core

* Good, because a change is measured before it merges.
* Bad, because a pull request that changes many lines of the core waits longer.

### cargo-mutants weekly only

* Good, because pull requests do not wait for it.
* Bad, because a gap is found after the change that opened it has merged.

### Hand-written mutations, checked once

* Good, because it needs no tool.
* Bad, because it covers only the mutations someone thought of, once.
