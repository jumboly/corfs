#!/bin/sh
# Checks that every component declares the same version, and that it is the expected
# one when given (the release tag without its "v"). One tag releases everything, so a
# component left at an older version would ship under the wrong number.
#
# Usage: .github/release/check-versions.sh [expected-version]
# Prints the version on success. Plain POSIX sh and sed, so it runs on any runner.
set -eu

repo=$(cd "$(dirname "$0")/../.." && pwd)
cd "$repo"

# The first `version = "..."` of a Cargo.toml is the package's (it comes first in
# [package]; dependency tables follow).
cargo_version() { sed -n 's/^version *= *"\(.*\)"/\1/p' "$1" | head -n 1; }
# The first top-level `"version": "..."` of a JSON file (package.json, tauri.conf.json).
json_version() { sed -n 's/^  "version": *"\(.*\)",*$/\1/p' "$1" | head -n 1; }

list=$(
    for f in crates/corfs-core/Cargo.toml crates/corfs/Cargo.toml crates/corfs-cli/Cargo.toml \
        bindings/c/Cargo.toml bindings/gdal/Cargo.toml apps/viewer/src-tauri/Cargo.toml; do
        echo "$f $(cargo_version "$f")"
    done
    # The versions on the path dependencies: crates.io ignores the path.
    for f in crates/corfs/Cargo.toml crates/corfs-cli/Cargo.toml; do
        grep '^corfs.* path *= ' "$f" | while read -r name rest; do
            echo "$f:$name $(echo "$rest" | sed -n 's/.*version *= *"\([^"]*\)".*/\1/p')"
        done
    done
    echo "bindings/python/pyproject.toml $(sed -n 's/^version *= *"\(.*\)"/\1/p' bindings/python/pyproject.toml | head -n 1)"
    echo "bindings/python/src/corfs/__init__.py $(sed -n 's/^__version__ *= *"\(.*\)"/\1/p' bindings/python/src/corfs/__init__.py)"
    echo "bindings/dotnet/src/Corfs/Corfs.csproj $(sed -n 's/.*<Version>\(.*\)<\/Version>.*/\1/p' bindings/dotnet/src/Corfs/Corfs.csproj)"
    echo "apps/viewer/package.json $(json_version apps/viewer/package.json)"
    echo "apps/viewer/src-tauri/tauri.conf.json $(json_version apps/viewer/src-tauri/tauri.conf.json)"
)
echo "$list" >&2

expected=${1:-$(echo "$list" | head -n 1 | cut -d' ' -f2)}
bad=$(echo "$list" | awk -v v="$expected" '$2 != v')
if [ -z "$expected" ] || [ -n "$bad" ]; then
    echo "check-versions.sh: expected version '$expected'; these differ (or were not found):" >&2
    echo "$bad" >&2
    exit 1
fi
echo "$expected"
