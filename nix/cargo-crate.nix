# The extension crate built and tested by Cargo as a single derivation, for the
# systems baseline doesn't build.
{
  lib,
  makeRustPlatform,
  pkg-config,
  zstd,
  toolchain,
}:
let
  rustPlatform = makeRustPlatform {
    cargo = toolchain;
    rustc = toolchain;
  };
  crate = rustPlatform.buildRustPackage {
    pname = "duckdb-motorsport-telemetry";
    # nixpkgs builds Rust against its own zstd rather than the bundled copy.
    nativeBuildInputs = [ pkg-config ];
    buildInputs = [ zstd ];
    version = (lib.importTOML ../Cargo.toml).workspace.package.version;
    src = lib.fileset.toSource {
      root = ../.;
      fileset = lib.fileset.unions [
        ../Cargo.toml
        ../Cargo.lock
        ../crates
      ];
    };
    cargoLock = {
      lockFile = ../Cargo.lock;
      # Git dependencies are fetched at the revision Cargo.lock records.
      allowBuiltinFetchGit = true;
    };
    passthru.clippy = crate.overrideAttrs {
      pname = "clippy";
      buildPhase = "cargo clippy --offline --locked --workspace --all-targets -- -D warnings";
      doCheck = false;
      installPhase = "touch $out";
      # Nothing was built, so there is no library to fix up.
      dontFixup = true;
    };
  };
in
crate
