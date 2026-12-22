# node_modules assembled from bun.lock: every tarball is fetched by the
# integrity hash the lock already records, so there is no extra hash to refresh.
{
  lib,
  stdenvNoCC,
  fetchurl,
  lockFile,
}:
let
  # bun.lock is JSON with trailing commas.
  json = lib.concatMapStrings (part: if builtins.isList part then builtins.head part else part) (
    builtins.split ",[[:space:]]*([]}])" (builtins.readFile lockFile)
  );
  packages = (builtins.fromJSON json).packages;

  os = if stdenvNoCC.hostPlatform.isDarwin then "darwin" else "linux";
  cpu = if stdenvNoCC.hostPlatform.isAarch64 then "arm64" else "x64";
  supports =
    meta: key: value:
    !(meta ? ${key}) || builtins.elem value (lib.toList meta.${key});

  # "a/@scope/b" is nested: node_modules/a/node_modules/@scope/b
  directory =
    key:
    let
      join =
        parts:
        if parts == [ ] then
          [ ]
        else if lib.hasPrefix "@" (builtins.head parts) then
          [ "${builtins.head parts}/${builtins.elemAt parts 1}" ] ++ join (lib.drop 2 parts)
        else
          [ (builtins.head parts) ] ++ join (lib.tail parts);
    in
    lib.concatStringsSep "/node_modules/" (join (lib.splitString "/" key));

  unpack =
    key: entry:
    let
      spec = builtins.match "(.+)@([^@]+)" (builtins.elemAt entry 0);
      name = builtins.elemAt spec 0;
      version = builtins.elemAt spec 1;
      meta = builtins.elemAt entry 2;
      tarball = fetchurl {
        url = "https://registry.npmjs.org/${name}/-/${baseNameOf name}-${version}.tgz";
        hash = builtins.elemAt entry 3;
      };
    in
    lib.optionalString (supports meta "os" os && supports meta "cpu" cpu) ''
      mkdir -p "$out/node_modules/${directory key}"
      tar -xzf ${tarball} -C "$out/node_modules/${directory key}" --strip-components=1 --no-same-permissions
    '';
in
stdenvNoCC.mkDerivation {
  name = "motorsport-telemetry-lab-node-modules";
  dontUnpack = true;
  dontFixup = true;
  installPhase = ''
    mkdir -p "$out/node_modules"
    ${lib.concatStrings (lib.mapAttrsToList unpack packages)}
    chmod -R u+w "$out"
  '';
}
