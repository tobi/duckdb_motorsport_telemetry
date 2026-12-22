#!/usr/bin/env bash
# Build the distributable native extension for one platform, check that it runs
# outside Nix, and write the release ZIP. Run inside `nix develop .#dist`.
#
# Nix libraries must not leak into it: on Linux Zig links against an old glibc,
# on macOS Apple's clang links against the system SDK.
set -euo pipefail

platform=${1:?usage: dist_native.sh linux_amd64|linux_arm64|osx_arm64}
cd "$(dirname "$0")/.."
version=${EXTENSION_VERSION:-}
[[ -n "$version" ]] || version=$(tr -d '\r\n' <VERSION)
# The oldest glibc DuckDB's own Linux builds support.
glibc=2.28
package=(cargo build --locked --release -p duckdb-motorsport-telemetry)

case "$platform" in
  linux_amd64 | linux_arm64)
    target=x86_64-unknown-linux-gnu
    [[ "$platform" == linux_amd64 ]] || target=aarch64-unknown-linux-gnu
    package=(cargo zigbuild --locked --release -p duckdb-motorsport-telemetry --target "$target.$glibc")
    "${package[@]}"
    library=target/$target/release/libmotorsport_telemetry.so
    if readelf -d "$library" | grep -E 'RPATH|RUNPATH|/nix/store'; then
      echo "$library depends on the Nix store" >&2
      exit 1
    fi
    newest=$(readelf -V "$library" | grep -o 'GLIBC_[0-9.]*' | sed 's/GLIBC_//' | sort -uV | tail -1)
    if [[ "$(printf '%s\n%s\n' "$newest" "$glibc" | sort -V | tail -1)" != "$glibc" ]]; then
      echo "$library needs glibc $newest, newer than $glibc" >&2
      exit 1
    fi
    ;;
  osx_arm64)
    env -u SDKROOT -u DEVELOPER_DIR \
      MACOSX_DEPLOYMENT_TARGET=11.0 CC=/usr/bin/clang CXX=/usr/bin/clang++ AR=/usr/bin/ar \
      CARGO_TARGET_AARCH64_APPLE_DARWIN_LINKER=/usr/bin/clang \
      "${package[@]}"
    library=target/release/libmotorsport_telemetry.dylib
    # The first line of otool -L names the file, the second the library itself.
    if /usr/bin/otool -L "$library" | tail -n +3 | grep /nix/store; then
      echo "$library depends on the Nix store" >&2
      exit 1
    fi
    ;;
  *)
    echo "unsupported platform: $platform" >&2
    exit 2
    ;;
esac

uv run --no-project scripts/package_extension.py \
  --library "$library" \
  --output "dist/$platform/motorsport_telemetry.duckdb_extension" \
  --platform "$platform" \
  --extension-version "$version"

# The artifact that ships must load in the DuckDB release it targets.
EXTENSION="$PWD/dist/$platform/motorsport_telemetry.duckdb_extension" tests/api_v2.sh

(cd "dist/$platform" &&
  uv run --no-project python -m zipfile -c \
    "../motorsport_telemetry-$platform.zip" motorsport_telemetry.duckdb_extension)
