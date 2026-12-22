# The frozen API-v1 browser adapter for DuckDB-Wasm. It changes rarely, so a
# derivation means it is compiled once and then comes from the cache.
{
  lib,
  stdenv,
  rustPlatform,
  python3,
  emsdk,
  # Rust 1.98.1 with wasm32-unknown-emscripten.
  toolchain,
}:
stdenv.mkDerivation {
  pname = "motorsport-telemetry-wasm-extension";
  version = "1.3.5";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../wasm-extension
      ../scripts/append_metadata.py
      ../scripts/build_wasm_extension.sh
      ../scripts/package_extension.py
    ];
  };
  cargoRoot = "wasm-extension";
  cargoDeps = rustPlatform.importCargoLock {
    lockFile = ../wasm-extension/Cargo.lock;
    outputHashes = {
      "duckdb-motorsport-telemetry-1.3.5" = "sha256-DPnPyxbLPFKTSA/DrhxNrgf6xXFYTwPaeW3z3bPVir4=";
      "motorsport-telemetry-1.3.5" = "sha256-mtLmsJv65iXGOSG8DhwUgIXCg1w36qUHxwAOcrEmeV8=";
    };
  };
  nativeBuildInputs = [
    rustPlatform.cargoSetupHook
    emsdk
    python3
  ];
  # A wasm side module: nothing for the ELF fixups to do.
  dontFixup = true;
  buildPhase = ''
    runHook preBuild
    export HOME="$TMPDIR"
    WASM_RUST_TOOLCHAIN=${toolchain}/bin bash scripts/build_wasm_extension.sh
    runHook postBuild
  '';
  # The layout of build/wasm, plus the release ZIPs.
  installPhase = ''
    runHook preInstall
    for platform in wasm_eh wasm_mvp; do
      module=motorsport_telemetry.duckdb_extension.wasm
      install -Dm644 "build/wasm/$platform/$module" "$out/$platform/$module"
      (cd "$out/$platform" && python3 -m zipfile -c "$out/motorsport_telemetry-$platform.zip" "$module")
    done
    runHook postInstall
  '';
}
