# Hermetic checks on top of baseline's (tests, clippy, doc, cargo-deny, lock).
{
  lib,
  pkgs,
  duckdb,
  extension,
  fixturesLock,
}:
let
  repoSrc = lib.cleanSourceWith {
    src = ../.;
    filter =
      path: _type:
      let
        base = baseNameOf (toString path);
      in
      !(builtins.elem base [
        ".direnv"
        ".git"
        "configure"
        "dist"
        "extension-ci-tools"
        "node_modules"
        "target"
      ])
      && !(lib.hasPrefix "build" base && !(lib.hasPrefix "build_" base))
      && !(lib.hasPrefix "result" base);
  };

  check =
    name: nativeBuildInputs: script:
    pkgs.runCommand "${name}-check" { inherit nativeBuildInputs; } ''
      cd ${repoSrc}
      ${script}
      touch "$out"
    '';

  # The integration tests read fixtures from the parser release the crates come from.
  parserRevisions = lib.unique (
    map (package: lib.last (lib.splitString "#" package.source)) (
      builtins.filter (
        package: lib.hasInfix "github.com/tobi/motorsport-telemetry-rs" (package.source or "")
      ) (lib.importTOML ../Cargo.lock).package
    )
  );
in
{
  rustfmt =
    check "rustfmt"
      [
        pkgs.cargo
        pkgs.rustfmt
      ]
      ''
        cargo fmt --all --check
        cargo fmt --manifest-path wasm-extension/Cargo.toml --check
      '';

  nixfmt = check "nixfmt" [ pkgs.nixfmt ] "nixfmt --check flake.nix nix/*.nix";

  actionlint = check "actionlint" [
    pkgs.actionlint
    pkgs.shellcheck
  ] "actionlint .github/workflows/*.yml";

  version-sync = check "version-sync" [ pkgs.python3 ] "python3 scripts/sync_version.py --check";

  fixtures-pin =
    assert lib.assertMsg (parserRevisions == [ fixturesLock.rev ])
      "flake input telemetry-rs-fixtures is at ${fixturesLock.rev}, but Cargo.lock builds the parsers from ${toString parserRevisions}. Point the input at the same tag and run `nix flake lock`.";
    check "fixtures-pin" [ ] "";

  # The packaged extension installs and loads in the DuckDB release it targets.
  duckdb-load = check "duckdb-load" [ pkgs.bash ] ''
    export HOME="$TMPDIR"
    DUCKDB=${lib.getExe duckdb} EXTENSION=${extension}/motorsport_telemetry.duckdb_extension \
      bash tests/api_v2.sh
  '';
}
