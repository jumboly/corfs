#!/bin/sh
# Prints THIRD-PARTY.txt: the Rust crates compiled into a program or library, the Rust
# standard library and, for the viewer, the npm packages in its frontend, each with its
# license and the copyright notices and license texts that it ships.
#
# Usage: .github/release/third-party.sh [--npm <license.md>] <cargo tree options>
#   e.g. third-party.sh --locked -p corfs-cli --target x86_64-unknown-linux-gnu
#   --npm: the file that Vite's `build.license` writes, appended as it is.
# Fails on a crate without a license text, so that a new dependency is not missed; see
# extra() for those. Plain POSIX sh and awk, so that it runs on any runner.
set -eu
export LC_ALL=C

here=$(cd "$(dirname "$0")" && pwd)
npm=
if [ "${1:-}" = --npm ]; then
    npm=$2
    [ -s "$npm" ] || { echo "third-party.sh: $npm is missing or empty" >&2; exit 1; }
    shift 2
fi

tmp=$(mktemp -d)
trap 'rm -rf "$tmp"' EXIT

# Only the name and the version of {p}: a path crate's goes on with its local path.
# Proc macros and what they use are listed too, although they only run in the compiler.
# The workflows set CARGO_TERM_COLOR=always, and the escape codes would end up in the list.
cargo tree --color never --edges normal --prefix none --format '{p}|{l}' "$@" > "$tmp/tree"
sed -e '/^$/d' -e 's/ (\*)$//' "$tmp/tree" | awk -F'|' '{ split($1, p, " "); print p[1], substr(p[2], 2), $2 }' \
    | grep -v '^corfs[a-z-]* ' | sort -u > "$tmp/crates"

cargo_home=$(printf %s "${CARGO_HOME:-$HOME/.cargo}" | tr '\\' '/')
registry=$(echo "$cargo_home"/registry/src/index.crates.io-*)
[ -d "$registry" ] || { echo "third-party.sh: no single crates.io source directory: $registry" >&2; exit 1; }

# The texts of crates published without one: the same project's other crate, or a copy
# from the project's repository.
extra() {
    case "$1" in
    alloc-stdlib) ls "$registry"/alloc-no-stdlib-*/LICENSE ;;
    selectors) ls "$registry"/cssparser-[0-9]*/LICENSE ;; # the plain MPL-2.0
    block2 | dispatch2 | objc2 | objc2-*) echo "$here/licenses/objc2.txt" ;;
    dlopen2 | dlopen2_derive) echo "$here/licenses/dlopen2.txt" ;;
    webview2-com | webview2-com-*) echo "$here/licenses/webview2-com.txt" ;;
    esac
}

# "<crate> <version>|<file>" for every license file, those of code copied into the crate
# included. Not those of sources that are not compiled here: SQLCipher (libsqlite3-sys)
# and a vendored libdbus (libdbus-sys uses the system's).
while read -r name version _; do
    dir=$registry/$name-$version
    [ -d "$dir" ] || { echo "third-party.sh: $dir does not exist" >&2; exit 1; }
    files=$(find "$dir" \( -path '*/sqlcipher' -o -path '*/vendor/dbus' -o -path '*/tests' \) -prune -o \
        -type f \( -iname 'license*' -o -iname 'licence*' -o -iname 'unlicense*' \
        -o -iname 'copying*' -o -iname 'copyright*' -o -iname 'notice*' \) ! -name '*.rs' -print | sort)
    [ -n "$files" ] || files=$(extra "$name")
    [ -n "$files" ] || { echo "third-party.sh: $name $version has no license text; add it to extra()" >&2; exit 1; }
    echo "$files" | sed "s|^|$name $version\||"
done < "$tmp/crates" > "$tmp/files"

rule="================================================================================"
cat <<END
Third-party software in this package of CORFS, with its licenses.
CORFS itself is licensed under MIT OR Apache-2.0.

$rule
Rust crates (name, version, license)
The source code of each is at https://crates.io/crates/<name>/<version>
$rule

END
cat "$tmp/crates"
echo "The Rust standard library $(rustc --version | cut -d' ' -f2) (https://github.com/rust-lang/rust) MIT OR Apache-2.0"
[ -z "$npm" ] || echo "The npm packages of the user interface: see the end of this file"

# Each distinct text once, after the crates that carry it.
awk -v rule="$rule" '
{
    i = index($0, "|"); crate = substr($0, 1, i - 1); file = substr($0, i + 1)
    text = ""; blank = ""
    while ((r = (getline line < file)) > 0) {
        sub(/[ \t\r]+$/, "", line)
        if (line == "") { if (text != "") blank = blank "\n"; continue }
        text = text blank line "\n"; blank = ""
    }
    close(file)
    if (r < 0 || text == "") { print "third-party.sh: cannot read " file > "/dev/stderr"; failed = 1; exit 1 }
    if (!(text in users)) { texts[++n] = text; users[text] = crate }
    else if (last[text] != crate) users[text] = users[text] ", " crate
    last[text] = crate
}
END {
    if (failed) exit 1
    for (i = 1; i <= n; i++) printf "\n%s\n%s\n%s\n\n%s", rule, users[texts[i]], rule, texts[i]
}' "$tmp/files"

# The notices that the toolchain ships for the standard library, which every Rust
# program contains; HTML, made plain text here.
rust_doc=$(rustc --print sysroot | tr '\\' '/')/share/doc/rust
printf '\n%s\n%s\n%s\n\n' "$rule" "The Rust standard library" "$rule"
sed -e '1,/<body>/d' -e 's/<[^>]*>//g' -e 's/&#60;/</g' -e 's/&#62;/>/g' -e 's/&#34;/"/g' \
    -e "s/&#39;/'/g" -e 's/&#38;/\&/g' -e 's/&amp;/\&/g' -e 's/[[:space:]]*$//' \
    "$rust_doc/COPYRIGHT-library.html" > "$tmp/std"
cat -s "$tmp/std"
echo
cat "$rust_doc/licenses/Unicode-3.0.txt"

if [ -n "$npm" ]; then
    printf '\n%s\n%s\n%s\n\n' "$rule" "npm packages in the user interface" "$rule"
    cat "$npm"
fi
