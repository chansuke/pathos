#!/usr/bin/env bash
# The lint job of the Rust workflow: formatting, clippy, cargo deny, the tests
# of the workspace and the loom tests, each in a group of the job's log. It
# runs inside `nix develop`, and is a file so that the workflow quotes no
# shell code.
#
# usage: nix develop -c scripts/ci-lint.sh
set -euo pipefail

echo "::group::Check formatting"
cargo fmt --all --check
echo "::endgroup::"

echo "::group::Run clippy"
cargo clippy --locked --workspace --all-targets -- -D warnings
echo "::endgroup::"

echo "::group::Check licenses, advisories and sources"
cargo deny --workspace check
echo "::endgroup::"

# Every crate except pathos-core (which runs against the Lean model in the
# Spec workflow); the REAPER comparison is ignored (ADR 34).
echo "::group::Test workspace crates"
cargo test --locked --workspace --exclude pathos-core
echo "::endgroup::"

# The loom tests run every interleaving of the snapshot hand-off and of the
# ring of plugin blocks within their bound, and check the invariants of
# tla/SnapshotHandoff.tla (ADR 18) and of tla/PluginBlocks.tla (ADR 41). They
# also check the queue of values that the host sends from its main thread to
# its audio thread.
echo "::group::Test the hand-off and the ring under loom"
RUSTFLAGS="${RUSTFLAGS:-} --cfg loom" cargo test --locked -p pathos-playback -p pathos-plugin-ipc --release --target-dir target/loom
echo "::endgroup::"
