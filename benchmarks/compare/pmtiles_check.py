# /// script
# requires-python = ">=3.10"
# dependencies = ["pmtiles==3.8.2"]
# ///
"""Checks PMTiles files of `corfs-compare build pmtiles[-nodedup]` against dataset A
with the official Python reader (protomaps' `pmtiles` package), a reader independent
of the Rust crate that wrote them:

    uv run benchmarks/compare/pmtiles_check.py TREE FILE.pmtiles...

`corfs-compare check` reads the files back with the same crate that wrote them, so a
bug shared by its writer and reader would go unnoticed; the Rust crate's 0.16 wrote
leaf directories wrongly (docs/benchmark-compare.md, "check"). The official reader does
not check bounds itself (slices of a mapping are cut short silently), so every read is
required to lie inside one of the sections the header declares.

For each file: the sections lie inside the file without overlapping; walking every
directory yields each tile of the tree exactly once with its bytes; looking each tile
up by (z, x, y) gives the same bytes; a z9 tile is absent. Exits 1 on any mismatch.
"""

import itertools
import mmap
import os
import sys

from pmtiles.reader import Reader, all_tiles
from pmtiles.tile import deserialize_header


def tree_tiles(tree):
    """`tiles/{z}/{x}/{y}.png` -> bytes, the only paths dataset A has."""
    out = {}
    base = os.path.join(tree, "tiles")
    for z in os.listdir(base):
        for x in os.listdir(os.path.join(base, z)):
            for name in os.listdir(os.path.join(base, z, x)):
                y = name.removesuffix(".png")
                with open(os.path.join(base, z, x, name), "rb") as f:
                    out[(int(z), int(x), int(y))] = f.read()
    return out


def check(path, want):
    with open(path, "rb") as f:
        m = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
    size = len(m)
    h = deserialize_header(m[0:127])
    sections = {
        "root": (h["root_offset"], h["root_length"]),
        "metadata": (h["metadata_offset"], h["metadata_length"]),
        "leaves": (h["leaf_directory_offset"], h["leaf_directory_length"]),
        "data": (h["tile_data_offset"], h["tile_data_length"]),
    }
    errors = []
    spans = sorted((o, o + n, k) for k, (o, n) in sections.items() if n > 0)
    if spans[0][0] < 127 or spans[-1][1] > size:
        errors.append(f"sections {sections} outside 127..{size}")
    for a, b in itertools.pairwise(spans):
        if a[1] > b[0]:
            errors.append(f"sections {a[2]} and {b[2]} overlap")

    reads_outside = []
    # The reader also rereads the header on every lookup.
    readable = [(0, 127), *sections.values()]

    def get_bytes(offset, length):
        if not any(o <= offset and offset + length <= o + n for o, n in readable):
            reads_outside.append((offset, length))
        return m[offset : offset + length]

    walked = {}
    for zxy, data in all_tiles(get_bytes):
        if zxy in walked:
            errors.append(f"tile {zxy} listed twice")
        walked[zxy] = data
    if walked.keys() != want.keys():
        errors.append(
            f"walk: {len(walked)} tiles, tree {len(want)}; "
            f"missing {len(want.keys() - walked.keys())}, extra {len(walked.keys() - want.keys())}"
        )
    walk_bad = sum(1 for k, v in want.items() if walked.get(k) != v)

    r = Reader(get_bytes)
    get_bad = sum(1 for (z, x, y), v in want.items() if r.get(z, x, y) != v)
    absent = r.get(9, 0, 0) is None
    if walk_bad or get_bad or not absent:
        errors.append(
            f"bytes differ: walk {walk_bad}, get {get_bad}; z9 absent {absent}"
        )
    if reads_outside:
        errors.append(
            f"{len(reads_outside)} reads outside the sections, first {reads_outside[0]}"
        )
    if h["addressed_tiles_count"] != len(want):
        errors.append(f"addressed tiles {h['addressed_tiles_count']}, tree {len(want)}")

    print(
        f"pmtiles_check {path}: size={size} "
        + " ".join(f"{k}={o}+{n}" for k, (o, n) in sections.items())
        + f" entries={h['tile_entries_count']} walked={len(walked)} looked_up={len(want)}"
        + f" match={not errors}"
    )
    for e in errors:
        print(f"  {e}")
    return not errors


def main():
    if len(sys.argv) < 3:
        sys.exit(__doc__)
    want = tree_tiles(sys.argv[1])
    # A list first, so every file is checked even after one fails.
    results = [check(p, want) for p in sys.argv[2:]]
    ok = all(results)
    print(f"pmtiles_check tree: files={len(want)} all_match={ok}")
    sys.exit(0 if ok else 1)


if __name__ == "__main__":
    main()
