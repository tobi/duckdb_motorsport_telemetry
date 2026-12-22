#!/usr/bin/env bash
# Add to the file:// cache in /tmp/nix-cache what this job built or took from
# it. Public caches' paths stay out, as does what is quick to fetch again.
set -euo pipefail

cache=/tmp/nix-cache
# The Rust toolchain and the vendored crates stay in: what was compiled refers to
# them, and could not be substituted without them.
skip='-emsdk-|wasm-binaries|-nix-shell|\.tar\.[gx]z|\.drv$'
public='cache\.nixos\.org-1:|tobi-cache\.cachix\.org-1:'

sudo mkdir -p "$cache"
sudo chown -R "$(id -u)" "$cache"
# A cache that keeps growing across dependency updates starts over.
if (($(du -sm "$cache" | cut -f1) > 2500)); then
  rm -rf "${cache:?}"/*
fi

nix path-info --all | sort | comm -13 /tmp/nix-paths-before - | grep -Ev -- "$skip" >/tmp/nix-paths-new || true
# Keep the paths no public cache signed.
xargs -r nix path-info --json --json-format 1 </tmp/nix-paths-new |
  jq -r --arg public "$public" '
    (if type == "array" then .[] else to_entries[] | .value + {path: .key} end)
    | select((.signatures // []) | any(test($public)) | not) | .path' >/tmp/nix-paths-keep
xargs -r nix copy --to "file://$cache?compression=zstd" </tmp/nix-paths-keep

# nix copy follows references: drop again what does not need to be here.
: >/tmp/nix-nars-keep
: >/tmp/nix-nars-drop
shopt -s nullglob
for info in "$cache"/*.narinfo; do
  url=$(sed -n 's/^URL: //p' "$info")
  if grep -qE "^Sig: ($public)" "$info" || sed -n 's/^StorePath: //p' "$info" | grep -qE -- "$skip"; then
    echo "$url" >>/tmp/nix-nars-drop
    rm "$info"
  else
    echo "$url" >>/tmp/nix-nars-keep
  fi
done
# Identical contents share one NAR, so delete only those nothing kept uses.
comm -13 <(sort -u /tmp/nix-nars-keep) <(sort -u /tmp/nix-nars-drop) | while read -r url; do
  rm -f "$cache/$url"
done
du -sh "$cache"
