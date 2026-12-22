{
  description = "DuckDB extension for AiM, Cosworth, MoTeC, VBOX and .telemetry recordings";

  nixConfig = {
    extra-substituters = [ "https://tobi-cache.cachix.org" ];
    extra-trusted-public-keys = [
      "tobi-cache.cachix.org-1:i54Mum+xM1UVQI1jqFz7G3SrXfVVTZvzkU+963Yj0tU="
    ];
  };

  inputs = {
    nixpkgs.url = "github:NixOS/nixpkgs/1e69be93f90631933f1b6cb823bc985c152d2575";
    baseline = {
      url = "github:ominit/baseline/f35da47ca8061d3f722d13293daed455dab69df6";
      inputs.nixpkgs.follows = "nixpkgs";
    };
    # Synthetic recordings for the SQL integration tests. Keep on the same tag as
    # the parser crates in Cargo.toml; `checks.fixtures-pin` enforces it.
    telemetry-rs-fixtures = {
      url = "git+https://github.com/tobi/motorsport-telemetry-rs?ref=refs/tags/v1.5.2&shallow=1";
      flake = false;
    };
  };

  outputs =
    inputs:
    inputs.baseline.lib.mkFlake { inherit inputs; } {
      # Windows artifacts are built by the GitHub workflows without Nix.
      systems = [
        "x86_64-linux"
        "aarch64-linux"
        "aarch64-darwin"
      ];

      baseline.rust = {
        enable = true;
        deny.settings = {
          licenses.allow = [
            "MIT"
            "Apache-2.0"
            "BSD-2-Clause"
            "BSD-3-Clause"
            "Unicode-3.0"
          ];
          advisories.ignore = [
            {
              id = "RUSTSEC-2026-0194";
              reason = "quick-xml 0.37 in motec-telemetry 1.5.2 reads local MoTeC files; the upgrade belongs in motorsport-telemetry-rs.";
            }
            {
              id = "RUSTSEC-2026-0195";
              reason = "quick-xml 0.37 in motec-telemetry 1.5.2 reads local MoTeC files; the upgrade belongs in motorsport-telemetry-rs.";
            }
            {
              id = "RUSTSEC-2026-0543";
              reason = "chrono is marked unmaintained with no drop-in upgrade; replacing it is a code change.";
            }
          ];
          sources.allow-git = [
            "https://github.com/tobi/motorsport-telemetry-rs"
            # C API v2 crates, not yet published on crates.io.
            "https://github.com/duckdb/duckdb-rs"
          ];
        };
      };

      # Keep the project's own rustfmt/nixfmt policy. `nix fmt` still refreshes
      # baseline.lock from Cargo's unit graph.
      baseline.formatters = {
        nix.enable = false;
        rust.enable = false;
        toml.enable = false;
      };

      perSystem =
        {
          config,
          pkgs,
          lib,
          baseline,
          ...
        }:
        let
          baselineLock = import "${inputs.baseline}/modules/rust/lib/bootstrap.nix" {
            inherit lib pkgs;
            root = /. + builtins.unsafeDiscardStringContext inputs.baseline.outPath;
          } "baseline-lock";
          duckdb = pkgs.callPackage ./nix/duckdb.nix { };
          emsdk = pkgs.callPackage ./nix/emsdk.nix { nodejs = pkgs.nodejs_24; };
          # The frozen browser adapter's compiler; matches the release workflow.
          wasmToolchain = baseline.rust.rustBin.stable."1.98.1".minimal.override {
            targets = [ "wasm32-unknown-emscripten" ];
          };
          wasmExtension = pkgs.callPackage ./nix/wasm-extension.nix {
            inherit emsdk;
            toolchain = wasmToolchain;
          };
          # baseline.lock records Cargo's build plan on Linux, and baseline names
          # proc-macro libraries the Linux way, so macOS builds the crate with
          # plain Cargo.
          inherit (pkgs.stdenv.hostPlatform) isDarwin;
          cargoCrate = pkgs.callPackage ./nix/cargo-crate.nix { toolchain = baseline.rust.toolchain; };
          extension = pkgs.callPackage ./nix/extension.nix {
            crate = if isDarwin then cargoCrate else baseline.crates.duckdb-motorsport-telemetry;
            inherit (duckdb) platform;
          };
          shellEnv = {
            TZDIR = "${pkgs.tzdata}/share/zoneinfo";
            RUST_BACKTRACE = "1";
            LANG = "C.UTF-8";
            LC_ALL = "C.UTF-8";
            # Use the Nix Python: uv's downloads don't run on every host.
            UV_PYTHON_DOWNLOADS = "never";
            UV_PYTHON_PREFERENCE = "only-system";
          };
          sqlEnv = {
            DUCKDB = lib.getExe duckdb;
            TELEMETRY_FIXTURES = "${inputs.telemetry-rs-fixtures}/tests/fixtures";
          }
          // lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            # For the PyPI duckdb wheel in the Community Extension test runner.
            PYPI_LIBRARY_PATH = lib.makeLibraryPath [ pkgs.stdenv.cc.cc.lib ];
          };
          webEnv = lib.optionalAttrs pkgs.stdenv.hostPlatform.isLinux {
            CHROME = lib.getExe pkgs.chromium;
          };
        in
        {
          # The browser adapter is its own Cargo workspace: baseline.lock doesn't
          # cover it, and locking it would need network inside the check.
          treefmt.settings.formatter.baseline-lock.excludes = [ "wasm-extension/*" ];

          baseline.devShell.packages = [
            baselineLock
            duckdb
            pkgs.actionlint
            pkgs.bun
            pkgs.git
            pkgs.gnumake
            pkgs.jq
            pkgs.just
            pkgs.mold
            pkgs.nix-prefetch-git
            pkgs.nixfmt
            pkgs.nodejs_24
            pkgs.python312
            pkgs.secretspec
            pkgs.shellcheck
            pkgs.uv
          ]
          ++ lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.chromium;

          devShells = {
            default = lib.mkForce (
              (pkgs.mkShell.override { inherit (config.baseline.devShell) stdenv; }) {
                inherit (config.baseline.devShell) packages buildInputs;
                env = config.baseline.devShell.env // shellEnv // sqlEnv // webEnv;
              }
            );

            # CI jobs take only what they use, so they start sooner.
            ci-sql = (pkgs.mkShell.override { inherit (config.baseline.devShell) stdenv; }) {
              packages = [
                baseline.rust.toolchain
                duckdb
                pkgs.git
                pkgs.gnumake
                pkgs.just
                pkgs.python312
                pkgs.uv
              ];
              env = shellEnv // sqlEnv;
            };
            ci-web = pkgs.mkShellNoCC {
              packages = [
                pkgs.bun
                pkgs.just
                pkgs.nodejs_24
              ]
              ++ lib.optional pkgs.stdenv.hostPlatform.isLinux pkgs.chromium;
              env = shellEnv // webEnv;
            };
            # Release builds; see scripts/dist_native.sh.
            dist = (if pkgs.stdenv.hostPlatform.isLinux then pkgs.mkShell else pkgs.mkShellNoCC) {
              packages = [
                baseline.rust.toolchain
                duckdb
                pkgs.just
                pkgs.python312
                pkgs.uv
              ]
              ++ lib.optionals pkgs.stdenv.hostPlatform.isLinux [
                pkgs.cargo-zigbuild
                pkgs.zig
              ];
              env = shellEnv // sqlEnv;
            };
          };

          packages = (if isDarwin then lib.mkForce else lib.id) (
            lib.optionalAttrs (!isDarwin) (baseline.crates // { baseline-lock = baselineLock; })
            // {
              inherit duckdb;
              default = extension;
              motorsport-telemetry = extension;
              wasm-extension = wasmExtension;
            }
          );

          # On macOS, Cargo's equivalents replace baseline's checks.
          checks =
            let
              own = import ./nix/checks.nix {
                inherit
                  lib
                  pkgs
                  duckdb
                  extension
                  ;
                fixturesLock = inputs.telemetry-rs-fixtures;
              };
              darwin = {
                inherit (own) duckdb-load fixtures-pin;
                clippy = cargoCrate.clippy;
                test-duckdb-motorsport-telemetry = cargoCrate;
                package-default = extension;
              };
            in
            if isDarwin then lib.mkForce darwin else own;
        };
    };
}
