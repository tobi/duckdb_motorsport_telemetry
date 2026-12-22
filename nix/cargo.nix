# Cargo over the whole workspace, with dependencies built in their own derivation
# so they are reused until Cargo.toml or Cargo.lock change. This is the builder
# behind baseline's clippy and doc checks, with the same vendored crates; used
# where baseline's per-crate derivations don't work (macOS).
{
  lib,
  pkgs,
  baseline, # the flake input
  root, # the repository, as a path
  toolchain,
  stdenv,
  native, # buildInputs and nativeBuildInputs
}:
let
  manifest = lib.importTOML (root + "/Cargo.toml");
  rustLib = "${baseline}/modules/rust/lib";
  lockFile = root + "/Cargo.lock";
  git = import "${rustLib}/git.nix" {
    inherit lib pkgs;
    data = lib.importJSON (root + "/baseline.lock");
    locked = (lib.importTOML lockFile).package;
    stale = message: throw "baseline.lock doesn't match Cargo.lock (${message}). Run `just lock`.";
  };
in
import "${rustLib}/cargo-check.nix" {
  inherit lib stdenv native;
  rustToolchain = toolchain;
  src = lib.fileset.toSource {
    inherit root;
    fileset = lib.fileset.unions [
      (root + "/Cargo.toml")
      (root + "/Cargo.lock")
      (root + "/crates")
    ];
  };
  cargoArtifacts = import "${rustLib}/cargo-artifacts.nix" {
    inherit lib manifest root;
    inherit (pkgs) formats runCommand;
    localPaths = manifest.workspace.members;
  };
  cargoDeps = import "${rustLib}/cargo-vendor.nix" {
    inherit lib pkgs lockFile;
    gitCrates = git.crates;
    planFile = null;
    vendored = pkgs.rustPlatform.importCargoLock {
      inherit lockFile;
      inherit (git) outputHashes;
    };
  };
}
