{
  description = "pathos: a gpui desktop app";

  inputs = {
    nixpkgs.url = "github:nixos/nixpkgs/nixos-unstable";
    # REAPER 7.83 crashes when it renders a project; 7.86 does not (ADR 33).
    nixpkgs-reaper.url = "github:nixos/nixpkgs/nixpkgs-unstable";
    # Outside NixOS, the Vulkan loader from Nix finds no driver of the host.
    # nixGL wraps a program with the host's NVIDIA driver (see cargoRunner).
    # It keeps its own nixpkgs: the NVIDIA driver of nixos-unstable no longer
    # takes the arguments nixGL builds it with.
    nixgl.url = "github:nix-community/nixGL";
  };

  outputs =
    {
      self,
      nixpkgs,
      nixpkgs-reaper,
      nixgl,
    }:
    let
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];
      forAllSystems = f: nixpkgs.lib.genAttrs systems (system: f nixpkgs.legacyPackages.${system});

      # Libraries gpui and cpal link against or load with dlopen at runtime on
      # Linux (Vulkan via blade, Wayland/X11 windowing, xkbcommon keymaps, fonts,
      # ALSA).
      linuxRuntimeLibs =
        pkgs: with pkgs; [
          fontconfig
          freetype
          libxkbcommon
          vulkan-loader
          wayland
          libx11
          libxcursor
          libxi
          libxrandr
          libxcb
          # cpal plays through ALSA (ADR 18).
          alsa-lib
        ];

      # The ALSA plugins that a host's configuration may route the default
      # device through, such as PipeWire's or PulseAudio's. Nix's alsa-lib
      # does not look for them where the host keeps its own.
      alsaPlugins =
        pkgs:
        pkgs.symlinkJoin {
          name = "pathos-alsa-plugins";
          paths = [
            "${pkgs.pipewire}/lib/alsa-lib"
            "${pkgs.alsa-plugins}/lib/alsa-lib"
          ];
        };

      # Cargo runs each program through this, so that `cargo run` inside
      # `nix develop` finds a GPU. On a host that is not NixOS but has an
      # NVIDIA driver, it runs the program through nixGL, which it builds once
      # for the driver's version into ~/.cache/pathos. Anywhere else it runs
      # the program as is. The driver is unfree, and only it is allowed there.
      cargoRunner =
        pkgs:
        let
          nvidiaVulkan = pkgs.writeText "pathos-nvidia-vulkan.nix" ''
            version:
            (import ${nixgl}/default.nix {
              pkgs = import ${nixgl.inputs.nixpkgs} {
                system = "${pkgs.stdenv.hostPlatform.system}";
                config.allowUnfreePredicate =
                  package: (import ${nixgl.inputs.nixpkgs}/lib).getName package == "nvidia";
              };
              enable32bits = false;
              nvidiaVersion = version;
            }).nixVulkanNvidia
          '';
        in
        pkgs.writeShellScript "pathos-cargo-runner" ''
          if [ -e /run/opengl-driver ] || [ ! -r /proc/driver/nvidia/version ]; then
            exec "$@"
          fi
          version=$(${pkgs.gnused}/bin/sed -n 's/.*Kernel Module  *\([0-9.]*\) .*/\1/p' /proc/driver/nvidia/version)
          link="''${XDG_CACHE_HOME:-$HOME/.cache}/pathos/nvidia-vulkan-$version"
          if [ ! -e "$link" ]; then
            echo "pathos: building nixGL for the NVIDIA driver $version, once" >&2
            mkdir -p "$(dirname "$link")"
            nix build --impure --out-link "$link" --expr "import ${nvidiaVulkan} \"$version\"" || exit
          fi
          exec "$link"/bin/nixVulkanNvidia-* "$@"
        '';
    in
    {
      packages = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib stdenv;
        in
        {
          default = pkgs.rustPlatform.buildRustPackage {
            pname = "pathos";
            version = "0.1.0";
            src = self;
            cargoLock.lockFile = ./Cargo.lock;
            # The window, the MCP server through which agents reach it
            # (ADR 35), and the process that loads plugins, which the window
            # looks for in its own folder (ADR 41).
            cargoBuildFlags = [
              "-p"
              "pathos"
              "-p"
              "pathos-agent"
              "-p"
              "pathos-plugin-host"
            ];

            nativeBuildInputs = [
              pkgs.pkg-config
            ]
            ++ lib.optionals stdenv.hostPlatform.isLinux [ pkgs.makeWrapper ]
            # gpui's build script runs bindgen for libdispatch on macOS.
            ++ lib.optionals stdenv.hostPlatform.isDarwin [ pkgs.rustPlatform.bindgenHook ];
            buildInputs = lib.optionals stdenv.hostPlatform.isLinux (linuxRuntimeLibs pkgs);

            # The Metal shader compiler ships only with Xcode, which the Nix
            # sandbox cannot reach, so compile shaders at runtime instead.
            buildFeatures = lib.optionals stdenv.hostPlatform.isDarwin [ "gpui/runtime_shaders" ];

            postFixup = lib.optionalString stdenv.hostPlatform.isLinux ''
              wrapProgram $out/bin/pathos \
                --prefix LD_LIBRARY_PATH : ${lib.makeLibraryPath (linuxRuntimeLibs pkgs)} \
                --set-default ALSA_PLUGIN_DIR ${alsaPlugins pkgs}
            '';
          };
        }
      );

      devShells = forAllSystems (
        pkgs:
        let
          inherit (pkgs) lib stdenv;
          cargoTarget = stdenv.hostPlatform.rust.cargoEnvVarTarget;
          # REAPER is unfree, and only it is allowed here.
          reaper =
            (import nixpkgs-reaper {
              inherit (stdenv.hostPlatform) system;
              config.allowUnfreePredicate = package: lib.getName package == "reaper";
            }).reaper;
          default = pkgs.mkShell (
            {
              inputsFrom = [ self.packages.${stdenv.hostPlatform.system}.default ];
              # The pre-push hook compares with REAPER before a push that
              # changes the render (ADR 34).
              shellHook = ''
                if git rev-parse --is-inside-work-tree >/dev/null 2>&1; then
                  git config core.hooksPath .githooks
                fi
              '';
              packages =
                with pkgs;
                [
                  adrs
                  cargo-deny
                  cargo-mutants
                  lean4
                  # TLC checks the TLA+ specifications in tla/ (ADR 17).
                  tlaplus
                  clippy
                  rust-analyzer
                  rustfmt
                ]
                ++ lib.optionals stdenv.hostPlatform.isLinux [
                  mold
                  # The tests of plugin windows start a virtual X server of
                  # their own, and never use the desktop's (ADR 41).
                  xvfb
                ];
            }
            // lib.optionalAttrs stdenv.hostPlatform.isLinux {
              LD_LIBRARY_PATH = lib.makeLibraryPath (linuxRuntimeLibs pkgs);
              ALSA_PLUGIN_DIR = alsaPlugins pkgs;

              # Override a host-level ~/.cargo/config.toml linker so binaries link
              # against Nix glibc, matching the libraries in LD_LIBRARY_PATH.
              # RUSTFLAGS replaces target.*.rustflags, whereas the per-target env
              # var would be merged with them.
              "CARGO_TARGET_${cargoTarget}_LINKER" = "cc";
              RUSTFLAGS = "-C link-arg=-fuse-ld=mold";
              "CARGO_TARGET_${cargoTarget}_RUNNER" = cargoRunner pkgs;
            }
          );
        in
        {
          inherit default;
        }
        # The comparison with REAPER (ADR 33) renders on a virtual display.
        // lib.optionalAttrs stdenv.hostPlatform.isLinux {
          reaper = default.overrideAttrs (old: {
            nativeBuildInputs = old.nativeBuildInputs ++ [
              reaper
              pkgs.xvfb-run
            ];
            PATHOS_REAPER = "xvfb-run -a reaper";
          });
        }
      );

      formatter = forAllSystems (pkgs: pkgs.nixfmt);
    };
}
