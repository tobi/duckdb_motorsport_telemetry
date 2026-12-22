# The loadable extension: baseline's cdylib plus DuckDB's metadata footer.
{
  lib,
  stdenv,
  stdenvNoCC,
  python3,
  crate,
  platform,
}:
stdenvNoCC.mkDerivation {
  pname = "motorsport-telemetry-duckdb-extension";
  version = lib.removePrefix "v" (lib.fileContents ../VERSION);
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../VERSION
      ../scripts/append_metadata.py
      ../scripts/package_extension.py
    ];
  };
  nativeBuildInputs = [ python3 ];
  # Rewriting or stripping the library would break the footer.
  dontFixup = true;
  installPhase = ''
    runHook preInstall
    # package_extension.py copies permissions, and store files are read-only.
    install -m755 ${crate}/lib/libmotorsport_telemetry${stdenv.hostPlatform.extensions.sharedLibrary} library
    python3 scripts/package_extension.py \
      --library library \
      --output "$out/motorsport_telemetry.duckdb_extension" \
      --platform ${platform}
    runHook postInstall
  '';
}
