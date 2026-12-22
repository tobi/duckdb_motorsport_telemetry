# The official DuckDB CLI. The native extension uses the unstable C API v2, so it
# loads only in exactly this core version.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
}:
let
  version = "2.0.0";
  sources = {
    x86_64-linux = {
      platform = "linux_amd64";
      asset = "linux-amd64";
      hash = "sha256-xlByBrr3eTxgE9vYI2hGmkXyDcDhem+S8gRgL2Uu0rw=";
    };
    aarch64-linux = {
      platform = "linux_arm64";
      asset = "linux-arm64";
      hash = "sha256-hZ4YddKpUV+7S/iHEGFDehSvgjINpox1PwlMS3djSP4=";
    };
    aarch64-darwin = {
      platform = "osx_arm64";
      asset = "osx-arm64";
      hash = "sha256-GIo2/oiD71LmkWWgy7YDHvZ5yObESKHOIpUZZBSbf5Y=";
    };
  };
  system = stdenv.hostPlatform.system;
  source = sources.${system} or (throw "duckdb: unsupported system ${system}");
in
stdenv.mkDerivation {
  pname = "duckdb-cli";
  inherit version;
  src = fetchurl {
    url = "https://github.com/duckdb/duckdb/releases/download/v${version}/duckdb-cli-${source.asset}.tar.gz";
    inherit (source) hash;
  };
  sourceRoot = ".";
  nativeBuildInputs = lib.optional stdenv.hostPlatform.isLinux autoPatchelfHook;
  buildInputs = lib.optional stdenv.hostPlatform.isLinux stdenv.cc.cc.lib;
  dontStrip = true;
  installPhase = ''
    runHook preInstall
    install -Dm755 duckdb "$out/bin/duckdb"
    runHook postInstall
  '';
  passthru = {
    # DuckDB's name for this system, written into the extension footer.
    inherit (source) platform;
  };
  meta = {
    description = "DuckDB command line shell";
    mainProgram = "duckdb";
    platforms = builtins.attrNames sources;
  };
}
