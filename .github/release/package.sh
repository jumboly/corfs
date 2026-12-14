#!/bin/sh
# Builds the CLI and the C library in release mode and packs them for a release:
#
#   dist/corfs-cli-<version>-<os>-<arch>.tar.gz   corfs, INSTALL.txt, licenses
#   dist/corfs-c-<version>-<os>-<arch>.tar.gz     include/ (corfs.h, corfs.hpp), lib/,
#                                                 INSTALL.txt, licenses
#   (.zip instead of .tar.gz on Windows; run from Git Bash)
#
# Same layout and conventions as bindings/gdal/package.sh, which packs the GDAL plugin.
#
# Usage: .github/release/package.sh [rust-target ...]
#   no target: the host. Two macOS targets (aarch64-apple-darwin x86_64-apple-darwin)
#   are merged into universal binaries.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
cd "$repo"

version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' crates/corfs-cli/Cargo.toml | head -n 1)
host=$(rustc -vV | sed -n 's/^host: //p')
[ "$#" -gt 0 ] || set -- "$host"

case "$1" in
*-apple-darwin) os=macos exe=corfs libs="libcorfs_c.dylib libcorfs_c.a"
    # The same deployment target as the GDAL plugin: 11.0 is the first macOS on Apple
    # silicon, and pinning it keeps the binaries from requiring the runner's macOS.
    export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}" ;;
*-linux-*) os=linux exe=corfs libs="libcorfs_c.so libcorfs_c.a" ;;
*-windows-*) os=windows exe=corfs.exe libs="corfs_c.dll corfs_c.dll.lib corfs_c.lib" ;;
*) echo "package.sh: unsupported target $1" >&2; exit 1 ;;
esac
if [ "$#" -gt 1 ]; then
    [ "$os" = macos ] || { echo "package.sh: several targets only for macOS" >&2; exit 1; }
    arch=universal
else
    arch=${1%%-*}
fi

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
cli="corfs-cli-$version-$os-$arch"
c="corfs-c-$version-$os-$arch"
mkdir -p "$stage/$cli" "$stage/$c/include" "$stage/$c/lib" "$stage/bin"

for t in "$@"; do
    cargo build --release --locked --target "$t" -p corfs-c
    mkdir -p "$stage/bin/$t"
    for f in $libs; do cp "target/$t/release/$f" "$stage/bin/$t/"; done
    if [ "$os" = windows ]; then
        # The CLI links the C runtime statically, so that corfs.exe runs on a Windows
        # without the Visual C++ Redistributable. Not the C library: its static
        # corfs_c.lib must match the /MD runtime that C and C++ projects use by default.
        # The flag changes every crate's build, hence a separate cargo run.
        RUSTFLAGS="-C target-feature=+crt-static" cargo build --release --locked --target "$t" -p corfs-cli
    else
        cargo build --release --locked --target "$t" -p corfs-cli
    fi
    cp "target/$t/release/$exe" "$stage/bin/$t/"
done

if [ "$#" -gt 1 ]; then
    for f in $exe $libs; do
        # shellcheck disable=SC2046 # one path per target, none with spaces
        lipo -create -output "$stage/$f" $(for t in "$@"; do echo "$stage/bin/$t/$f"; done)
    done
    # Apple silicon refuses unsigned code; re-sign the merged files ad hoc, as
    # bindings/gdal/package.sh does (the linker signed each slice).
    codesign --force --sign - "$stage/$exe" "$stage/libcorfs_c.dylib"
else
    cp "$stage/bin/$1/"* "$stage/"
fi
mv "$stage/$exe" "$stage/$cli/"
for f in $libs; do mv "$stage/$f" "$stage/$c/lib/"; done
cp bindings/c/include/corfs.h bindings/cpp/include/corfs.hpp "$stage/$c/include/"
cp "$here/INSTALL-cli.txt" "$stage/$cli/INSTALL.txt"
cp "$here/INSTALL-c.txt" "$stage/$c/INSTALL.txt"

for d in "$cli" "$c"; do
    cp LICENSE-APACHE LICENSE-MIT "$stage/$d/"
done
# The crates compiled into each, with their licenses (local source paths of the
# workspace crates removed), as bindings/gdal/package.sh lists the plugin's.
for p in corfs-cli:"$cli" corfs-c:"$c"; do
    cargo tree --locked -p "${p%%:*}" --edges normal --prefix none --format '{p} {l}' --target "$1" \
        | sed 's/ ([^)]*)//' | sort -u > "$stage/${p#*:}/THIRD-PARTY.txt"
done

mkdir -p dist
for d in "$cli" "$c"; do
    if [ "$os" = windows ]; then
        rm -f "dist/$d.zip"
        # Windows' own tar (bsdtar), not Compress-Archive: Windows PowerShell 5.1 writes
        # the entry names with "\", which unzip on Linux and macOS keeps as part of the name.
        (cd "$stage" && "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -a -c -f "$d.zip" "$d")
        mv "$stage/$d.zip" dist/
        echo "dist/$d.zip"
    else
        tar -C "$stage" -czf "dist/$d.tar.gz" "$d"
        echo "dist/$d.tar.gz"
    fi
done
