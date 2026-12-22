# Emscripten exactly as emsdk installs it, at the version the release workflow
# uses for the browser adapter. nixpkgs carries a different one.
{
  lib,
  stdenv,
  fetchurl,
  autoPatchelfHook,
  makeWrapper,
  nodejs,
  python3,
  zlib,
}:
let
  version = "6.0.10";
  # emsdk's emscripten-releases hash for this version.
  release = "666337b525e673e769121856d175f6f52b8ead64";
  sources = {
    x86_64-linux = {
      path = "linux/${release}/wasm-binaries.tar.xz";
      hash = "sha256-pR3Sgpvfcl0miXRyjgMlM7EG6gHLSCpiKI7BJienq74=";
    };
    aarch64-linux = {
      path = "linux/${release}/wasm-binaries-arm64.tar.xz";
      hash = "sha256-y8mWHdo40FROZCB4cznaR5IEigQlkFTR5M1OhcGYuvM=";
    };
    aarch64-darwin = {
      path = "mac/${release}/wasm-binaries-arm64.tar.xz";
      hash = "sha256-CEiWxyjYLkTXqlSvxKe/ZAMd2oPzpMR+4xZM7OJHzXY=";
    };
  };
  system = stdenv.hostPlatform.system;
  source = sources.${system} or (throw "emsdk: unsupported system ${system}");
in
stdenv.mkDerivation {
  pname = "emsdk";
  inherit version;
  src = fetchurl {
    url = "https://storage.googleapis.com/webassembly/emscripten-releases-builds/${source.path}";
    inherit (source) hash;
  };
  nativeBuildInputs = [ makeWrapper ] ++ lib.optional stdenv.hostPlatform.isLinux autoPatchelfHook;
  buildInputs = lib.optionals stdenv.hostPlatform.isLinux [
    stdenv.cc.cc.lib
    zlib
  ];
  dontStrip = true;
  installPhase = ''
    runHook preInstall
    mkdir -p "$out/upstream" "$out/bin"
    cp -R . "$out/upstream/"
    cat > "$out/config" <<CONFIG
    LLVM_ROOT = '$out/upstream/bin'
    BINARYEN_ROOT = '$out/upstream'
    EMSCRIPTEN_ROOT = '$out/upstream/emscripten'
    NODE_JS = '${nodejs}/bin/node'
    FROZEN_CACHE = True
    CONFIG
    for tool in emcc em++ emar emranlib; do
      makeWrapper "$out/upstream/emscripten/$tool" "$out/bin/$tool" \
        --set EM_CONFIG "$out/config" \
        --set EMSDK_PYTHON ${python3}/bin/python3
    done
    runHook postInstall
  '';
  meta = {
    description = "Emscripten ${version} compiler toolchain (prebuilt emsdk release)";
    platforms = builtins.attrNames sources;
  };
}
