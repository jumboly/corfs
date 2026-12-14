#!/bin/sh
# Builds the GDAL plugin in release mode and packs it for distribution:
#
#   dist/corfs-gdal-<version>-<os>-<arch>.tar.gz   (Linux, macOS)
#   dist/corfs-gdal-<version>-windows-<arch>.zip   (Windows; run from Git Bash)
#
# holding gdal_corfs.<so|dylib|dll> (the name GDAL looks for), INSTALL.txt, the
# license files and a list of the Rust crates compiled into the plugin.
#
# Usage: ./package.sh [rust-target ...]
#   no target: the host. Several macOS targets (aarch64-apple-darwin
#   x86_64-apple-darwin) are merged into one universal dylib.
# Plain POSIX sh plus cargo, tar (Windows' own tar.exe for the zip), and lipo/codesign
# for a universal macOS build, so that CI and a user can run the same steps.
set -eu

here=$(cd "$(dirname "$0")" && pwd)
repo=$(cd "$here/../.." && pwd)
cd "$here"

version=$(sed -n 's/^version *= *"\(.*\)"/\1/p' Cargo.toml | head -n 1)
host=$(rustc -vV | sed -n 's/^host: //p')
[ "$#" -gt 0 ] || set -- "$host"

case "$1" in
*-apple-darwin) os=macos ext=dylib lib=libcorfs_gdal.dylib
    # Deliberate rather than whatever the toolchain defaults to: 11.0 is the first
    # macOS on Apple silicon, and old enough for every GDAL/QGIS build seen.
    export MACOSX_DEPLOYMENT_TARGET="${MACOSX_DEPLOYMENT_TARGET:-11.0}" ;;
*-linux-*) os=linux ext=so lib=libcorfs_gdal.so ;;
*-windows-*) os=windows ext=dll lib=corfs_gdal.dll ;;
*) echo "package.sh: unsupported target $1" >&2; exit 1 ;;
esac

stage=$(mktemp -d)
trap 'rm -rf "$stage"' EXIT
built=""
for t in "$@"; do
    case "$t" in *-apple-darwin) [ "$os" = macos ] ;; *-linux-*) [ "$os" = linux ] ;;
        *-windows-*) [ "$os" = windows ] ;; esac ||
        { echo "package.sh: targets of different systems: $*" >&2; exit 1; }
    cargo build --release --locked --target "$t"
    built="$built target/$t/release/$lib"
done

if [ "$#" -gt 1 ]; then
    [ "$os" = macos ] || { echo "package.sh: several targets only for macOS" >&2; exit 1; }
    arch=universal
    # shellcheck disable=SC2086 # one path per word, none with spaces (cargo's layout)
    lipo -create -output "$stage/gdal_corfs.$ext" $built
    # Apple silicon refuses unsigned code; each slice was ad-hoc signed by the linker,
    # and re-signing the merged file keeps that true whatever lipo did.
    codesign --force --sign - "$stage/gdal_corfs.$ext"
else
    arch=${1%%-*}
    cp $built "$stage/gdal_corfs.$ext"
fi

name="corfs-gdal-$version-$os-$arch"
mkdir "$stage/$name"
mv "$stage/gdal_corfs.$ext" "$stage/$name/"
cp INSTALL.txt "$stage/$name/"
found_license=no
for f in "$repo"/LICENSE* "$here"/LICENSE*; do
    [ -f "$f" ] && cp "$f" "$stage/$name/" && found_license=yes
done
if [ "$found_license" = no ]; then
    echo "package.sh: WARNING: no LICENSE* file in the repository; the package has none" >&2
fi
# The crates statically linked into the plugin, with their licenses (local source
# paths of the workspace crates removed). All of them offer Apache-2.0 today.
cargo tree --locked --edges normal --prefix none --format '{p} {l}' --target "$1" \
    | sed 's/ ([^)]*)//' | sort -u > "$stage/$name/THIRD-PARTY.txt"

mkdir -p dist
out="$here/dist"
if [ "$os" = windows ]; then
    rm -f "$out/$name.zip"
    # Windows' own tar (bsdtar), not Compress-Archive: Windows PowerShell 5.1 writes
    # the entry names with "\", which unzip on Linux and macOS keeps as part of the name.
    (cd "$stage" && "$(cygpath -u "$SYSTEMROOT")/System32/tar.exe" -a -c -f "$name.zip" "$name")
    mv "$stage/$name.zip" "$out/"
    echo "$out/$name.zip"
else
    tar -C "$stage" -czf "$out/$name.tar.gz" "$name"
    echo "$out/$name.tar.gz"
fi
