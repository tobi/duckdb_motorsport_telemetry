# The browser lab: type check, production build, then the smoke test that parses
# synthetic recordings in headless Chromium. The result is web/dist.
{
  lib,
  stdenvNoCC,
  callPackage,
  nodejs,
  chromium,
  makeFontsConf,
  dejavu_fonts,
  wasmExtension,
}:
let
  nodeModules = callPackage ./node-modules.nix { lockFile = ../web/bun.lock; };
in
stdenvNoCC.mkDerivation {
  pname = "motorsport-telemetry-lab";
  version = "1.3.5";
  src = lib.fileset.toSource {
    root = ../.;
    fileset = lib.fileset.unions [
      ../scripts/smoke_web.sh
      ../scripts/stage_wasm.sh
      ../web/bun.lock
      ../web/index.html
      ../web/package.json
      ../web/src
      ../web/tests
      ../web/tsconfig.json
      ../web/vite.config.ts
    ];
  };
  nativeBuildInputs = [ nodejs ];
  CHROME = lib.getExe chromium;
  FONTCONFIG_FILE = makeFontsConf { fontDirectories = [ dejavu_fonts ]; };
  # A static site: nothing for the fixups to do.
  dontFixup = true;
  buildPhase = ''
    runHook preBuild
    export HOME="$TMPDIR"
    cp -r ${nodeModules}/node_modules web/node_modules
    chmod -R u+w web/node_modules
    mkdir -p build
    ln -s ${wasmExtension} build/wasm
    bash scripts/stage_wasm.sh
    (
      cd web
      node node_modules/typescript/bin/tsc --noEmit
      node node_modules/vite/bin/vite.js build
    )
    runHook postBuild
  '';
  doCheck = true;
  checkPhase = ''
    runHook preCheck
    bash scripts/smoke_web.sh
    runHook postCheck
  '';
  installPhase = ''
    runHook preInstall
    cp -r web/dist "$out"
    runHook postInstall
  '';
}
