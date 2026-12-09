# Development

## Platform notes

- On NixOS, enable Vulkan with `hardware.graphics.enable = true;`. On other
  Linux distributions, run the Nix-built binary through
  [nixGL](https://github.com/nix-community/nixGL), or build outside
  `nix develop`. With an NVIDIA GPU, the shell sets a Cargo runner that does
  this: it builds nixGL for the driver's version into `~/.cache/pathos` the
  first time, and runs each program through it. Delete that link to build it
  again. The runner leaves programs as they are on NixOS and without an
  NVIDIA driver.
- On Linux, the file prompts need an XDG desktop portal.
- On macOS with Xcode installed, a plain `cargo run` outside `nix develop` also
  works.
- On Windows, if a release build cannot find `fxc.exe`, set `GPUI_FXC_PATH` to
  its path in the Windows SDK.

## Freezing with plugins

`cargo run` builds the window, but not `pathos-plugin-host`, the program that
loads plugins. The window looks for it only beside itself, and works without
it except that it cannot search for plugins or freeze a track. Build it first,
each time that it or `pathos-plugin-ipc` has changed:

```sh
cargo build -p pathos-plugin-host && cargo run
```

Use the same profile for both, such as `--release`. The Nix package has both
programs, which `scripts/check-package.sh` checks.

## Audio without the window

Play a short phrase on the default output device:

```sh
cargo run -p pathos-playback --example play
```

Render a short phrase of the built-in instrument to a WAV file:

```sh
cargo run -p pathos-render --example render -- phrase.wav
```

On Linux, the dev shell points ALSA at the PipeWire and PulseAudio plugins from
nixpkgs, since the host's own plugins do not load into Nix's alsa-lib.

## Comparison with REAPER

On Linux, the dev shell `.#reaper` adds REAPER and a virtual display, and the
ignored tests of `pathos-reaper` render each scenario in
`crates/pathos-reaper/scenarios` and generated projects with pathos and with
REAPER:

```sh
nix develop .#reaper -c cargo test -p pathos-reaper -- --ignored
```

CI does not run it (ADR 34). The dev shell sets `core.hooksPath` to
`.githooks`, whose pre-push hook runs it before a push that changes
`crates/pathos-core`, `crates/pathos-dsp`, `crates/pathos-assets`,
`crates/pathos-render`, `crates/pathos-folder` or `crates/pathos-reaper`, and skips code that has passed before. Either way it prints the line
`REAPER comparison: passed <key>`, where the key from `scripts/reaper-key`
names the code that was compared. Such a pull request needs that line in its
description, and CI checks that the key matches its head.

REAPER is not free software. Its evaluation lasts 60 days, after which a
license is needed.

## Pinned dependencies

`Cargo.lock` pins `libc` to 0.2.189 because gpui 0.2.2 depends on an `xattr`
release that does not build with newer `libc` on Linux. Avoid a bare
`cargo update`.
