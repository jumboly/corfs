"""Collections (``spec/collection.md``) made with ``corfs collection create`` from
archives made with ``corfs pack`` / ``corfs merge``, compared with the tree the rules
of section 7 say they show."""

from __future__ import annotations

import json
import os
import random
import threading
import time
from collections.abc import Callable, Iterator
from pathlib import Path
from typing import Any

import pytest
from helpers import (
    CountingSource,
    RangeServer,
    Tree,
    fold,
    pack,
    random_tree,
    run_cli,
)
from test_compare import check_archive

import corfs
from corfs import Entry, Kind, ListKinds, Stat
from corfs import _format as F
from corfs._collection import entries_outside_rows, parse_manifest, resolve_url

COLLECTION_MODES = ["mapped", "unmapped", "http", "remote"]

OpenCollection = Callable[..., corfs.Archive]


@pytest.fixture(params=COLLECTION_MODES)
def open_collection(request: pytest.FixtureRequest, http: RangeServer) -> Iterator[OpenCollection]:
    mode = request.param
    opened: list[corfs.Archive] = []

    def open_(manifest: Path, **kw: Any) -> corfs.Archive:
        if mode == "mapped":
            a = corfs.Archive.open_collection_mapped(manifest, **kw)
        elif mode == "unmapped":
            a = corfs.Archive.open_collection_unmapped(manifest, **kw)
        elif mode == "http":
            a = corfs.Archive.open_collection_url(http.url(manifest), **kw)
        else:
            base = manifest.parent

            def source_for(ref: str) -> corfs.RangeSource:
                return corfs.FileSource(base.joinpath(*ref.split("/")))

            a = corfs.Archive.open_collection_remote(manifest.read_bytes(), source_for, **kw)
        opened.append(a)
        return a

    yield open_
    for a in opened:
        a.close()


def write_manifest(root: Path, rows: list[tuple[str, str]], ci: bool) -> Path:
    """Write ``root/m.corfs.json`` for ``rows`` directly, without the CLI's check:
    for tests of the reading rules on collections the check refuses (archives with
    entries outside their rows, section 6, which the reading rules still answer for)."""
    out = []
    for p, name in rows:
        data = (root / name).read_bytes()
        h = F.parse_header(data[:64], len(data))
        out.append(
            {"path": p, "archive": name, "size": h.archive_length, "root_crc32c": h.root.crc32c}
        )
    m = {"format": "corfs-collection", "version": 1, "case_insensitive": ci, "rows": out}
    path = root / "m.corfs.json"
    path.write_text(json.dumps(m), encoding="utf-8")
    return path


def make_collection(
    root: Path,
    archives: dict[str, Tree],
    rows: list[tuple[str, str]],
    *,
    ci: bool = False,
    block_size: int | None = 512,
    checked: bool = True,
) -> Path:
    """Pack each tree into ``root/<name>`` and write ``root/m.corfs.json`` with the rows
    ``(path, archive name)``, using the CLI (which checks the collection, section 6)
    unless ``checked`` is false."""
    root.mkdir(parents=True, exist_ok=True)
    for name, t in archives.items():
        out = root / name
        out.parent.mkdir(parents=True, exist_ok=True)
        pack(t, out, block_size=block_size, ignore_case=ci)
    if checked:
        run_cli("collection", "create", "m.corfs.json", *[f"{p}={a}" for p, a in rows], cwd=root)
        return root / "m.corfs.json"
    return write_manifest(root, rows, ci)


def union(*trees: Tree) -> Tree:
    out = Tree()
    for t in trees:
        out = out.merged(t)
    return out


def split_rows(t: Tree) -> tuple[Tree, dict[str, Tree], list[tuple[str, str]]]:
    """Rows over a random tree: a directory below one top-level directory in an
    archive of its own (the rest of that top is under no row, nor are the top-level
    files), another top in a second archive, and the remaining tops sharing a third.
    Returns what the collection shows, the archives and the rows."""
    tops = [f"d{i}" for i in range(4)]
    top = next(d for d in tops if any(p.startswith(d + "/") for p in t.dirs))
    nested = min(p for p in t.dirs if p.startswith(top + "/") and p.count("/") == 1)
    rest = [d for d in tops if d != top]
    archives = {
        "r/nested.corfs": t.subtree(nested),
        "r/one.corfs": t.subtree(rest[0]),
        "shared.corfs": union(*(t.subtree(d) for d in rest[1:])),
    }
    rows = [(nested, "r/nested.corfs"), (rest[0], "r/one.corfs")]
    rows += [(d, "shared.corfs") for d in rest[1:]]
    return union(*archives.values()), archives, rows


def test_split_matches_the_whole(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Rows (siblings, deeper, two sharing an archive) read like the tree they cover."""
    want, archives, rows = split_rows(random_tree(11, files=200))
    m = make_collection(tmp_path / "c", archives, rows)
    a = open_collection(m)
    assert a.file_count is None and a.archive_size is None
    assert a.collection_rows is not None and len(a.collection_rows) == len(rows)
    check_archive(a, want, False, 11)


def test_split_case_insensitive(tmp_path: Path, open_collection: OpenCollection) -> None:
    """The same over case-insensitive archives: everything shows lower-cased and is
    found in any case; rows given in mixed case are written lower-cased by the CLI."""
    t = random_tree(12, files=150, ci=True)
    want, archives, rows = split_rows(t)
    m = make_collection(tmp_path / "c", archives, rows, ci=True)
    a = open_collection(m)
    assert a.case_insensitive
    assert a.collection_rows is not None
    assert sorted(r.path for r in a.collection_rows) == sorted(fold(p) for p, _ in rows)
    check_archive(a, want, True, 12)


def test_reading_rules(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 7.1: a row path and its ancestors are directories, a row's subtree comes
    only from its archive, an empty subtree is an empty directory. Entries outside
    the rows (an invalid collection, written unchecked) are never seen."""
    a_t = Tree()
    a_t.add_file("a/f", b"a f")
    a_t.add_file("a/sub/g", b"a g")
    c_t = Tree()
    c_t.add_file("c", b"a file at its own row's path")
    c_t.add_file("a/f", b"under another archive's row")
    c_t.add_file("z/f", b"under no row")
    d_t = Tree()
    d_t.add_file("d/e/f", b"d e f")
    d_t.add_file("d/x", b"a file in an ancestor of its row")
    rows = [("a", "a.corfs"), ("b", "b.corfs"), ("c", "c.corfs"), ("d/e", "d.corfs")]
    archives = {"a.corfs": a_t, "b.corfs": Tree(), "c.corfs": c_t, "d.corfs": d_t}
    m = make_collection(tmp_path / "c", archives, rows, checked=False)
    a = open_collection(m)
    assert a.read_dir("") == [Entry(n, Kind.DIR, 0) for n in "abcd"]
    assert a.get("a/f") == b"a f"
    assert a.get("a/sub/g") == b"a g"
    assert a.stat("b") == Stat(Kind.DIR, 0)
    assert a.read_dir("b") == []
    assert a.stat("c") == Stat(Kind.DIR, 0)
    assert a.get("c") is None
    assert a.read_dir("c") == []
    assert a.stat("z") is None and a.stat("z/f") is None
    assert a.read_dir("d") == [Entry("e", Kind.DIR, 0)]
    assert a.stat("d/x") is None
    assert a.get("d/e/f") == b"d e f"
    with pytest.raises(corfs.NotFoundError):
        a.read_dir("z")
    with pytest.raises(corfs.NotFoundError):
        a.read_dir("a/nope")


def test_no_root_row(tmp_path: Path, open_collection: OpenCollection) -> None:
    t = random_tree(13, files=80)
    rows = [("d0", "a.corfs"), ("d1/x/y", "b.corfs")]
    sub_b = Tree()
    sub_b.add_file("d1/x/y/z", b"z")
    m = make_collection(tmp_path / "c", {"a.corfs": t.subtree("d0"), "b.corfs": sub_b}, rows)
    want = t.subtree("d0").merged(sub_b)
    a = open_collection(m)
    assert a.read_dir("") == [Entry("d0", Kind.DIR, 0), Entry("d1", Kind.DIR, 0)]
    assert a.read_dir("d1") == [Entry("x", Kind.DIR, 0)]
    assert a.stat("top.txt") is None  # no row covers it
    assert a.get("top.txt") is None
    for p, data in want.files.items():
        assert a.get(p) == data
    with pytest.raises(corfs.NotFoundError):
        a.read_dir("d2")


def test_one_archive_many_rows_and_merge(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 11.2: regions merged with ``corfs merge`` into one archive that two rows
    point to read the same as the separate region archives."""
    t = Tree()
    rng = random.Random(4)
    for region in ("56/25", "57/25"):
        for x in range(4):
            for y in range(4):
                t.add_file(f"tiles/14/{region}/{x}/{y}.png", rng.randbytes(rng.randint(10, 300)))
    rows_sep = [("tiles/14/56/25", "r1.corfs"), ("tiles/14/57/25", "r2.corfs")]
    root = tmp_path / "c"
    m1 = make_collection(
        root,
        {"r1.corfs": t.subtree("tiles/14/56/25"), "r2.corfs": t.subtree("tiles/14/57/25")},
        rows_sep,
    )
    run_cli("merge", "r1.corfs", "r2.corfs", "-o", "merged.corfs", cwd=root)
    run_cli(
        "collection",
        "create",
        "m2.corfs.json",
        "tiles/14/56/25=merged.corfs",
        "tiles/14/57/25=merged.corfs",
        cwd=root,
    )
    a, b = open_collection(m1), open_collection(root / "m2.corfs.json")
    check_archive(a, t, False, 4)
    check_archive(b, t, False, 4)
    rows = b.collection_rows
    assert rows is not None and rows[0].archive == rows[1].archive == "merged.corfs"


def test_sixteen_rows_one_archive(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 11.2: 4 x 4 regions at ``tiles/14/<rx>/<ry>`` merged into one archive
    that 16 rows point to (the regions are not one directory: ``rx`` takes four
    values), next to a region kept in its own archive. Reads the same as the separate
    archives, and nothing is outside the rows."""
    rng = random.Random(16)
    root = tmp_path / "c"
    root.mkdir()
    regions_t: dict[tuple[int, int], Tree] = {}
    for rx in range(5):
        for ry in range(4 if rx < 4 else 1):
            sub = Tree()
            for k in range(3):
                sub.add_file(f"tiles/14/{rx}/{ry}/{k}.png", rng.randbytes(rng.randint(10, 200)))
            regions_t[(rx, ry)] = sub
            pack(sub, root / f"r-{rx}-{ry}.corfs", block_size=256)
    merged = [f"r-{rx}-{ry}.corfs" for rx in range(4) for ry in range(4)]
    run_cli("merge", *merged, "-o", "r-14-v2.corfs", cwd=root)
    rows = [f"tiles/14/{rx}/{ry}=r-14-v2.corfs" for rx in range(4) for ry in range(4)]
    run_cli("collection", "create", "m.corfs.json", *rows, "tiles/14/4/0=r-4-0.corfs", cwd=root)
    a = open_collection(root / "m.corfs.json")
    got = a.collection_rows
    assert got is not None and len(got) == 17
    assert sum(r.archive == "r-14-v2.corfs" for r in got) == 16
    check_archive(a, union(*regions_t.values()), False, 16)
    manifest = parse_manifest((root / "m.corfs.json").read_bytes())
    with (
        corfs.Archive.open_mapped(root / "r-14-v2.corfs") as m,
        corfs.Archive.open_mapped(root / "r-4-0.corfs") as r,
    ):
        assert entries_outside_rows(manifest, {"r-14-v2.corfs": m, "r-4-0.corfs": r}) == []


def test_same_archive_rows_see_only_their_subtree(
    tmp_path: Path, open_collection: OpenCollection
) -> None:
    """Section 7.1: rows that share an archive each read only below their own path;
    the archive's ``c/f`` is outside its rows (invalid, written unchecked) and unseen."""
    shared = Tree()
    shared.add_file("a/f", b"a")
    shared.add_file("b/f", b"b")
    shared.add_file("c/f", b"c (no row covers this)")
    rows = [("a", "s.corfs"), ("b", "s.corfs")]
    m = make_collection(tmp_path / "c", {"s.corfs": shared}, rows, checked=False)
    a = open_collection(m)
    assert a.get("a/f") == b"a"
    assert a.get("b/f") == b"b"
    assert a.get("c/f") is None
    assert a.read_dir("") == [Entry("a", Kind.DIR, 0), Entry("b", Kind.DIR, 0)]


def test_spec_example_11_1(tmp_path: Path, open_collection: OpenCollection) -> None:
    kyoto = Tree()
    kyoto.add_file("map/kinki/kyoto/roads.shp", b"kyoto")
    osaka = Tree()
    osaka.add_file("map/kinki/osaka/roads.shp", b"new roads")
    osaka.add_file("map/kinki/osaka/rail.shp", b"rail")
    m = make_collection(
        tmp_path / "c",
        {"kyoto-v1.corfs": kyoto, "osaka-v2.corfs": osaka},
        [("map/kinki/kyoto", "kyoto-v1.corfs"), ("map/kinki/osaka", "osaka-v2.corfs")],
    )
    a = open_collection(m)
    assert a.get("map/kinki/osaka/roads.shp") == b"new roads"
    assert a.stat("map/kinki/osaka/old.shp") is None
    assert a.get("map/kinki/kyoto/roads.shp") == b"kyoto"
    assert a.stat("map/kinki") == Stat(Kind.DIR, 0)
    assert a.stat("map/kinki/osakax") is None
    assert a.stat("readme.txt") is None
    assert a.read_dir("map/kinki") == [Entry("kyoto", Kind.DIR, 0), Entry("osaka", Kind.DIR, 0)]
    assert a.read_dir("map/kinki/osaka") == [
        Entry("rail.shp", Kind.FILE, 4),
        Entry("roads.shp", Kind.FILE, 9),
    ]


def outside(m: Path, limit: int | None = None) -> list[tuple[str, str]]:
    manifest = parse_manifest(m.read_bytes())
    refs = {r.archive for r in manifest.rows}
    archives = {ref: corfs.Archive.open_mapped(m.parent / ref) for ref in refs}
    try:
        return entries_outside_rows(manifest, archives, limit)
    finally:
        for a in archives.values():
            a.close()


def test_entries_outside_rows(tmp_path: Path) -> None:
    """Section 6 (the archive's range): ``entries_outside_rows`` reports, as
    ``corfs collection check`` does, every kind of entry the section lists as outside
    (or an ancestor of it), and nothing for an archive that keeps to its rows."""
    a_t = Tree()
    a_t.add_file("map/kinki/kyoto/roads.shp", b"kyoto")
    a_t.add_file("map/kinki/kobe/x", b"under a row of another archive")
    a_t.add_file("map/readme", b"a file in an ancestor of a row")
    a_t.add_dir("map/kinki/nara")  # a directory in an ancestor, leading to no row
    a_t.add_file("other/f", b"under no row")
    a_t.add_file("tiles/1/2", b"a file at a row's path")
    kobe = Tree()
    kobe.add_file("map/kinki/kobe/y", b"kobe")
    rows = [
        ("map/kinki/kyoto", "a.corfs"),
        ("tiles/1/2", "a.corfs"),
        ("map/kinki/kobe", "kobe.corfs"),
    ]
    root = tmp_path / "c"
    m = make_collection(root, {"a.corfs": a_t, "kobe.corfs": kobe}, rows, checked=False)
    found = outside(m)
    assert sorted(found) == [
        ("a.corfs", "map/kinki/kobe"),
        ("a.corfs", "map/kinki/nara"),
        ("a.corfs", "map/readme"),
        ("a.corfs", "other"),
        ("a.corfs", "tiles/1/2"),
    ]
    assert len(outside(m, limit=2)) == 2
    with pytest.raises(AssertionError, match="outside its rows"):
        run_cli("collection", "check", m)
    # The CLI refuses to make such a manifest at all.
    with pytest.raises(AssertionError, match="outside its rows"):
        run_cli("collection", "create", "m2.corfs.json", *[f"{p}={a}" for p, a in rows], cwd=root)

    # The same rows over archives that keep to them: nothing outside, and the CLI agrees.
    clean = a_t.subtree("map/kinki/kyoto")
    clean.add_dir("tiles/1/2")
    clean.add_file("tiles/1/2/inner", b"below the row")
    m2 = make_collection(tmp_path / "d", {"a.corfs": clean, "kobe.corfs": kobe}, rows)
    assert outside(m2) == []


def test_entries_outside_rows_reads_only_above_the_rows(tmp_path: Path) -> None:
    """The procedure of section 6 reads the listings of the rows' ancestors only: for
    an archive whose index spans many blocks below its rows, a few blocks are read."""
    t = tiles([(0, 0), (1, 0)], 5)
    root = tmp_path / "c"
    m = make_collection(
        root,
        {"t.corfs": t},
        [("tiles/14/0/0", "t.corfs"), ("tiles/14/1/0", "t.corfs")],
        block_size=256,
    )
    log: list[tuple[int, int]] = []
    source = CountingSource(corfs.FileSource(root / "t.corfs"), log)
    with corfs.Archive.open_remote(source, prefix_bytes=64) as a:
        log.clear()
        assert entries_outside_rows(parse_manifest(m.read_bytes()), {"t.corfs": a}) == []
        reads = len(log)
    data = (root / "t.corfs").read_bytes()
    h = F.parse_header(data[:64], len(data))
    n_blocks = F.Table(data, h.root.offset, h.root.length).n
    print(f"\nchecking the range: {reads} reads of an archive of {n_blocks} index blocks")
    # "", tiles, tiles/14: three listings, each a block or two.
    assert reads <= 6 < n_blocks, (reads, n_blocks)


def test_nested_rows_are_refused(tmp_path: Path) -> None:
    """Section 6: rows must not overlap; a manifest with nested rows is refused when
    opened, and the CLI does not write one."""
    t = Tree()
    t.add_file("a/b/f", b"f")
    root = tmp_path / "c"
    with pytest.raises(AssertionError, match="overlap"):
        make_collection(root, {"x.corfs": t, "y.corfs": t.subtree("a/b")},
                        [("a", "x.corfs"), ("a/b", "y.corfs")])  # fmt: skip
    for rows in ([("", "x.corfs"), ("a/b", "y.corfs")], [("a", "x.corfs"), ("a/b", "y.corfs")]):
        m = write_manifest(root, rows, False)
        for opener in (
            corfs.Archive.open_collection_mapped,
            corfs.Archive.open_collection_unmapped,
        ):
            with pytest.raises(corfs.CollectionError, match="overlap"):
                opener(m)


def test_case_insensitive_collection(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Sections 6 and 7: rows and archives are lower case; any spelling finds an entry,
    listings and ``stored_path`` give lower case, resuming folds the name."""
    reg = Tree()
    reg.add_file("TILES/14/A/File.PNG", b"png")
    reg.add_file("TILES/14/A/b.png", b"b")
    reg.add_dir("TILES/14/A/Empty")
    other = Tree()
    other.add_file("Tiles/15/X", b"x")
    m = make_collection(
        tmp_path / "c",
        {"reg.corfs": reg, "other.corfs": other},
        [("Tiles/14", "reg.corfs"), ("TILES/15", "other.corfs")],
        ci=True,
    )
    a = open_collection(m)
    assert a.collection_rows is not None
    assert [r.path for r in a.collection_rows] == ["tiles/14", "tiles/15"]
    for q in ("TILES/14/a/file.png", "tiles/14/A/File.PNG", "Tiles/14/a/FILE.png"):
        assert a.get(q) == b"png"
        assert a.stored_path(q) == "tiles/14/a/file.png"
    assert a.stored_path("Tiles") == "tiles"
    assert a.stored_path("TILES/15") == "tiles/15"
    assert a.stored_path("tiles/14/A/EMPTY") == "tiles/14/a/empty"
    assert a.stored_path("tiles/14/nope") is None
    assert a.stored_path("tiles/16") is None
    assert a.read_dir("") == [Entry("tiles", Kind.DIR, 0)]
    assert a.read_dir("TILES") == [Entry("14", Kind.DIR, 0), Entry("15", Kind.DIR, 0)]
    assert a.read_dir("TILES/14/A") == [
        Entry("b.png", Kind.FILE, 1),
        Entry("file.png", Kind.FILE, 3),
        Entry("empty", Kind.DIR, 0),
    ]
    assert list(a.list("tiles/14/a", after=("B.PNG", Kind.FILE))) == [
        Entry("file.png", Kind.FILE, 3),
        Entry("empty", Kind.DIR, 0),
    ]
    assert list(a.list("Tiles", after=("14", Kind.DIR))) == [Entry("15", Kind.DIR, 0)]
    assert a.read_dir("Tiles/15") == [Entry("x", Kind.FILE, 1)]


def test_listing_above_rows_reads_no_archive(tmp_path: Path) -> None:
    """Section 7.2: the listing of an ancestor of rows is the names the rows make, all
    directories, and opens no archive; kinds and resuming apply to it."""
    t = Tree()
    t.add_file("d/b/in", b"in")
    t.add_file("d/d/in", b"in")
    x = Tree()
    x.add_file("d/a/x/f", b"f")
    root = tmp_path / "c"
    m = make_collection(
        root,
        {"row.corfs": t, "x.corfs": x},
        [("d/b", "row.corfs"), ("d/d", "row.corfs"), ("d/a/x", "x.corfs")],
    )
    opens = _Opens(root)
    with corfs.Archive.open_collection_remote(m.read_bytes(), opens) as a:
        want = [Entry("a", Kind.DIR, 0), Entry("b", Kind.DIR, 0), Entry("d", Kind.DIR, 0)]
        assert a.read_dir("d") == want
        for i, e in enumerate(want):
            assert list(a.list("d", after=e)) == want[i + 1 :]
        assert list(a.list("d", after=("zzz", Kind.FILE))) == want
        assert list(a.list("d", after=("c", Kind.DIR))) == want[2:]
        assert list(a.list("d", kinds=ListKinds.FILES)) == []
        assert a.read_dir("") == [Entry("d", Kind.DIR, 0)]
        assert a.read_dir("d/a") == [Entry("x", Kind.DIR, 0)]
        assert opens.counts == {}
        assert opens.log == []


def test_zero_rows(tmp_path: Path) -> None:
    m = tmp_path / "empty.corfs.json"
    m.write_text('{"format":"corfs-collection","version":1,"case_insensitive":false,"rows":[]}')
    with corfs.Archive.open_collection_mapped(m) as a:
        assert a.read_dir("") == []
        assert a.stat("") == Stat(Kind.DIR, 0)
        assert a.stat("x") is None
        assert a.collection_rows == ()


VALID = {
    "format": "corfs-collection",
    "version": 1,
    "case_insensitive": False,
    "rows": [{"path": "", "archive": "base.corfs", "size": 100, "root_crc32c": 5}],
}


def manifest_with(**changes: object) -> bytes:
    m = json.loads(json.dumps(VALID))
    row = m["rows"][0]
    for k, v in changes.items():
        if k.startswith("row_"):
            if v is None:
                del row[k[4:]]
            else:
                row[k[4:]] = v
        elif v is None:
            del m[k]
        else:
            m[k] = v
    return json.dumps(m).encode()


def rows_manifest(paths: list[str], ci: bool = False) -> bytes:
    """A manifest with a row for each path, each to its own archive."""
    rows = [
        {"path": p, "archive": f"a{i}.corfs", "size": 1, "root_crc32c": 1}
        for i, p in enumerate(paths)
    ]
    return json.dumps({**VALID, "case_insensitive": ci, "rows": rows}).encode()


ROW = '{"path": "", "archive": "a.corfs", "size": 1, "root_crc32c": 2}'
HEAD = '"format": "corfs-collection", "case_insensitive": false'

INVALID: list[bytes] = [
    # section 11.3, and more of sections 2-6
    f'{{{HEAD}, "version": 1.0, "rows": []}}'.encode(),
    f'{{{HEAD}, "version": 1, "rows": [{ROW.replace(": 1,", ": -0,")}]}}'.encode(),
    f'{{{HEAD}, "version": 1, "rows": [{ROW.replace(": 1,", ": 1e3,")}]}}'.encode(),
    f'{{{HEAD}, "version": 1, "rows": [{ROW.replace(": 1,", ": 01,")}]}}'.encode(),
    manifest_with(format=None),
    manifest_with(format="corfs"),
    manifest_with(row_comment="x"),
    manifest_with(row_root_crc32c=None),
    manifest_with(extra=1),
    manifest_with(rows=None),
    manifest_with(case_insensitive=None),
    manifest_with(case_insensitive=0),
    manifest_with(rows={}),
    f'{{{HEAD}, "version": 1, "rows": [{ROW[:-1]}, "size": 3}}]}}'.encode(),
    f'{{{HEAD}, "version": 1, "version": 1, "rows": []}}'.encode(),
    manifest_with(row_root_crc32c=4294967296),
    manifest_with(row_size=9007199254740992),
    manifest_with(row_size="1"),
    manifest_with(row_size=True),
    *[manifest_with(row_path=p) for p in ["/tiles", "tiles/", "a//b", "a/../b", "./a", "a\x00b"]],
    manifest_with(row_path=1),
    *[
        manifest_with(row_archive=r)
        for r in [
            "../base.corfs",
            "/data/a.corfs",
            "https://example.com/a.corfs",
            "a\\b.corfs",
            "C:a.corfs",
            "a b.corfs",
            "a%20b.corfs",
            "",
            "a//b.corfs",
            "a/",
            "./a.corfs",
            "a?.corfs",
            "a#.corfs",
            "é.corfs",
            "x" * 4096,
        ]
    ],
    json.dumps(
        {**VALID, "rows": [VALID["rows"][0], VALID["rows"][0]]}  # type: ignore[index]
    ).encode(),
    # Rows that overlap (section 6): the root and another row, a row and one below it
    # (in either order), and an upper-case row path in a case-insensitive collection.
    rows_manifest(["", "tiles/14"]),
    rows_manifest(["tiles/14", ""]),
    rows_manifest(["a", "a/b"]),
    rows_manifest(["a/b/c", "x", "a"]),
    rows_manifest(["tiles/14/5", "tiles/14/56", "tiles/14/5/1"]),
    rows_manifest(["Tiles"], ci=True),
    rows_manifest(["tiles/14/A"], ci=True),
    json.dumps(
        {
            **VALID,
            "rows": [
                {"path": "a", "archive": "a.corfs", "size": 1, "root_crc32c": 1},
                {"path": "b", "archive": "a.corfs", "size": 2, "root_crc32c": 1},
            ],
        }
    ).encode(),
    b"\xef\xbb\xbf" + manifest_with(),
    b" " * (16 * 2**20 - len(manifest_with()) + 1) + manifest_with(),
    json.dumps([VALID]).encode(),
    b"",
    b"null",
    b"{",
    manifest_with() + b" x",
    manifest_with().replace(b'"base.corfs"', b'"\\ud800.corfs"'),
    manifest_with().replace(b'"base.corfs"', b'"base\x01.corfs"'),
    manifest_with().replace(b": 100", b": NaN"),
    manifest_with().replace(b": 100", b": Infinity"),
    manifest_with().replace(b"base.corfs", "bäse.corfs".encode("latin-1")),
    b"[" * 100000,
    manifest_with().replace(b" ", b"\x0c"),
    manifest_with().replace(b'"version": 1', b'"version": true'),
    manifest_with().replace(b'"version": 1', b'"version": "1"'),
    manifest_with().replace(b'"version": 1', b'"version": -1'),
]


@pytest.mark.parametrize("data", INVALID, ids=range(len(INVALID)))
def test_invalid_manifests(data: bytes) -> None:
    with pytest.raises(corfs.CollectionError):
        parse_manifest(data)


@pytest.mark.parametrize(
    "data",
    [
        manifest_with(version=2),
        manifest_with(version=2, rows=None, extra=1),  # rejected before the other rules
        manifest_with(version=1000000000000000000000000),
    ],
)
def test_unsupported_manifest_version(data: bytes, tmp_path: Path) -> None:
    with pytest.raises(corfs.UnsupportedVersionError):
        parse_manifest(data)
    m = tmp_path / "v.corfs.json"
    m.write_bytes(data)
    with pytest.raises(corfs.UnsupportedVersionError):
        corfs.Archive.open_collection_mapped(m)


def test_valid_manifests() -> None:
    m = parse_manifest(manifest_with())
    assert m.rows[0] == corfs.Row("", "base.corfs", 100, 5)
    # Order of members and rows does not matter; JSON whitespace and escapes are fine.
    text = (
        '\r\n\t {"rows": [{"root_crc32c": 0, "size": 9007199254740991, "archive": "a/b-c_d.e~f",'
        ' "path": "\\u0061/\\u65e5"}], "case_insensitive": true, "version": 1,'
        ' "format": "corfs-collection"} \n'
    )
    m = parse_manifest(text.encode())
    assert m.case_insensitive
    assert m.rows[0] == corfs.Row("a/日", "a/b-c_d.e~f", 2**53 - 1, 0)
    # Rows that do not overlap: covering is by whole components.
    for paths in (["tiles/14/5", "tiles/14/56"], ["a/b", "a/c"], ["a.b", "a/b", "a-b"]):
        parse_manifest(rows_manifest(paths))
    # Upper case is refused only in a case-insensitive collection.
    parse_manifest(rows_manifest(["Tiles"]))
    parse_manifest(rows_manifest(["tiles/14/a", "日本/Ａ", "é"], ci=True))
    # The spec's examples (sections 3 and 11), and 16 rows pointing to one archive.
    for example in [
        {
            **VALID,
            "rows": [
                {
                    "path": "map/kinki/kyoto",
                    "archive": "kyoto-v1.corfs",
                    "size": 812345678901,
                    "root_crc32c": 2882400018,
                },
                {
                    "path": "tiles/14/56/25",
                    "archive": "r-14-56-25-v2.corfs",
                    "size": 23456789,
                    "root_crc32c": 305419896,
                },
            ],
        },
        {
            **VALID,
            "rows": [
                {
                    "path": f"tiles/14/{x}/{y}",
                    "archive": "r-14-v2.corfs",
                    "size": 45444159,
                    "root_crc32c": 1592642397,
                }
                for x in range(4)
                for y in range(4)
            ],
        },
    ]:
        parse_manifest(json.dumps(example).encode())


@pytest.mark.parametrize(
    ("url", "ref", "want"),
    [
        ("https://example.com/maps/world.corfs.json", "base-v1.corfs",
         "https://example.com/maps/base-v1.corfs"),
        ("https://example.com/maps/world.corfs.json?sv=1&sig=x", "r/14.corfs",
         "https://example.com/maps/r/14.corfs?sv=1&sig=x"),
        ("https://example.com/maps/world.corfs.json#top", "a.corfs",
         "https://example.com/maps/a.corfs"),
        ("https://example.com/maps/?m=1", "a.corfs", "https://example.com/maps/a.corfs?m=1"),
        ("https://example.com", "a.corfs", "https://example.com/a.corfs"),
        ("https://example.com?q=1#f?g", "a.corfs", "https://example.com/a.corfs?q=1"),
        ("http://h:8080/a/b/../m.json", "x.corfs", "http://h:8080/a/b/../x.corfs"),
    ],
)  # fmt: skip
def test_resolve_url(url: str, ref: str, want: str) -> None:
    assert resolve_url(url, ref) == want


def test_bad_archives_fail_on_first_use(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 8: a missing, mismatched or non-CORFS archive is an error of the first
    operation that needs it (never "not found"); paths the manifest answers still work;
    putting the archive back makes it work."""
    t = Tree()
    t.add_file("a/f", b"a")
    t.add_file("b/x/f", b"b")
    root = tmp_path / "c"
    m = make_collection(root, {"a.corfs": t.subtree("a"), "b.corfs": t.subtree("b")},
                        [("a", "a.corfs"), ("b/x", "b.corfs")])  # fmt: skip
    good = (root / "a.corfs").read_bytes()
    other = pack(t, tmp_path / "other.corfs").read_bytes()
    ci = pack(t.subtree("a"), tmp_path / "ci.corfs", ignore_case=True).read_bytes()
    for damage in [None, other, good[:-1], b"not a corfs archive" * 10, ci]:
        if damage is None:
            os.remove(root / "a.corfs")
        else:
            (root / "a.corfs").write_bytes(damage)
        a = open_collection(m)
        with pytest.raises(corfs.CollectionError) as e:
            a.get("a/f")
        assert not isinstance(e.value, FileNotFoundError)
        with pytest.raises(corfs.CollectionError):
            a.read_dir("a")
        with pytest.raises(corfs.CollectionError):
            a.stat("a/f")
        assert a.stat("a") == Stat(Kind.DIR, 0)  # a row path: no archive read
        assert a.stat("b") == Stat(Kind.DIR, 0)
        assert a.read_dir("") == [Entry("a", Kind.DIR, 0), Entry("b", Kind.DIR, 0)]
        assert a.stat("c/d") is None  # no row covers it
        (root / "a.corfs").write_bytes(good)
        assert a.get("a/f") == b"a"  # failures are not remembered
        a.close()


class _Opens:
    """Counts how often each archive of a collection is opened."""

    def __init__(self, base: Path, delay: float = 0.0) -> None:
        self.base = base
        self.counts: dict[str, int] = {}
        self.log: list[tuple[int, int]] = []
        self.delay = delay
        self.lock = threading.Lock()

    def __call__(self, ref: str) -> corfs.RangeSource:
        with self.lock:
            self.counts[ref] = self.counts.get(ref, 0) + 1
        time.sleep(self.delay)
        return CountingSource(corfs.FileSource(self.base / ref), self.log)


def regions(n: int) -> tuple[Tree, dict[str, Tree], list[tuple[str, str]]]:
    t = Tree()
    archives = {}
    rows = []
    for i in range(n):
        sub = Tree()
        for k in range(5):
            sub.add_file(f"r/{i}/f{k}", f"region {i} file {k}".encode())
        t = t.merged(sub)
        archives[f"r{i}.corfs"] = sub
        rows.append((f"r/{i}", f"r{i}.corfs"))
    return t, archives, rows


@pytest.mark.parametrize("max_open", [1, 2, 5, 128])
def test_open_archive_limit(tmp_path: Path, max_open: int) -> None:
    t, archives, rows = regions(5)
    root = tmp_path / "c"
    m = make_collection(root, archives, rows)
    opens = _Opens(root)
    a = corfs.Archive.open_collection_remote(m.read_bytes(), opens, max_open_archives=max_open)
    for _ in range(3):
        for p, data in sorted(t.files.items()):
            assert a.get(p) == data
    check_archive(a, t, False, 1)
    if max_open >= 5:
        assert all(n == 1 for n in opens.counts.values()), opens.counts  # fixed: never closed
    else:
        assert sum(opens.counts.values()) > 5  # least recently used ones were reopened
    a.close()
    for opener in (corfs.Archive.open_collection_mapped, corfs.Archive.open_collection_unmapped):
        with opener(m, max_open_archives=max_open) as b:
            check_archive(b, t, False, 2)
    with pytest.raises(ValueError):
        corfs.Archive.open_collection_mapped(m, max_open_archives=0)


def test_file_keeps_its_archive_after_eviction(tmp_path: Path) -> None:
    t, archives, rows = regions(3)
    m = make_collection(tmp_path / "c", archives, rows)
    with corfs.Archive.open_collection_mapped(m, max_open_archives=1) as a:
        f = a.open_file("r/0/f1")
        assert f is not None
        view = f.getbuffer()
        for p in t.files:
            a.get(p)  # evicts r0.corfs from the collection
        assert f.read() == b"region 0 file 1"
        assert bytes(view) == b"region 0 file 1"
        view.release()
        f.close()


def test_single_flight(tmp_path: Path) -> None:
    _t, archives, rows = regions(2)
    root = tmp_path / "c"
    m = make_collection(root, archives, rows)
    opens = _Opens(root, delay=0.05)
    a = corfs.Archive.open_collection_remote(m.read_bytes(), opens)
    errors: list[BaseException] = []

    def work() -> None:
        try:
            assert a.get("r/0/f0") == b"region 0 file 0"
        except BaseException as e:
            errors.append(e)

    threads = [threading.Thread(target=work) for _ in range(8)]
    for th in threads:
        th.start()
    for th in threads:
        th.join()
    assert not errors
    assert opens.counts == {"r0.corfs": 1}
    a.close()


def tiles(regions_xy: list[tuple[int, int]], seed: int) -> Tree:
    """16 x 16 tiles of 2.0-4.0 KB per region, at tiles/14/<rx>/<ry>/<x>/<y>.png."""
    rng = random.Random(seed)
    t = Tree()
    for rx, ry in regions_xy:
        for x in range(16):
            for y in range(16):
                t.add_file(
                    f"tiles/14/{rx}/{ry}/{rx * 16 + x}/{ry * 16 + y}.png",
                    rng.randbytes(rng.randint(2000, 4000)),
                )
    return t


def test_collection_request_counts(tmp_path: Path) -> None:
    """The cases of ``docs/roadmap.md`` section 10: ``tiles/14/56/25`` in an archive of
    its own, ``tiles/14/55/25`` and ``tiles/14/57/25`` in one archive merged from two
    (Rust: 0, 3, 1, 3, 0, 2, 0, 0)."""
    root = tmp_path / "c"
    root.mkdir()
    pack(tiles([(56, 25)], 1), root / "r-56.corfs")
    pack(tiles([(55, 25)], 2), root / "r-55.corfs")
    pack(tiles([(57, 25)], 3), root / "r-57.corfs")
    run_cli("merge", "r-55.corfs", "r-57.corfs", "-o", "r-55-57.corfs", cwd=root)
    rows = ["tiles/14/56/25=r-56.corfs", "tiles/14/55/25=r-55-57.corfs"]
    run_cli("collection", "create", "m.corfs.json", *rows, "tiles/14/57/25=r-55-57.corfs", cwd=root)
    manifest = (root / "m.corfs.json").read_bytes()
    opens = _Opens(root)
    log = opens.log
    counts: dict[str, tuple[int, int]] = {}

    def measure(name: str, op: Callable[[], object]) -> None:
        log.clear()
        op()
        counts[name] = (len(log), sum(n for _, n in log))

    a = corfs.Archive.open_collection_remote(manifest, opens)
    measure("open", lambda: None)
    measure("first tile of a new archive", lambda: a.get("tiles/14/56/25/896/400.png"))
    measure("second tile, same archive", lambda: a.get("tiles/14/56/25/896/401.png"))
    measure("first tile of the merged archive", lambda: a.get("tiles/14/57/25/912/400.png"))
    measure(
        "listings of the rows' ancestors (archives open)",
        lambda: (a.read_dir(""), a.read_dir("tiles/14"), a.read_dir("tiles/14/57")),
    )
    a.close()
    a = corfs.Archive.open_collection_remote(manifest, opens)
    measure(
        "listings of the rows' ancestors (nothing open)",
        lambda: (a.read_dir(""), a.read_dir("tiles/14"), a.read_dir("tiles/14/57")),
    )
    measure("region directory listing, region not open", lambda: a.read_dir("tiles/14/56/25/896"))

    def outside_every_row() -> None:
        assert a.get("tiles/14/58/25/928/400.png") is None
        with pytest.raises(corfs.NotFoundError):
            a.read_dir("tiles/14/58/25/928")

    measure("tile and its parent's listing under no row", outside_every_row)
    measure("row-made directory stat", lambda: a.stat("tiles/14/56"))
    a.close()
    print()
    for k, (n, nbytes) in counts.items():
        print(f"{k}: {n} requests, {nbytes} bytes")
    assert [n for n, _ in counts.values()] == [0, 3, 1, 3, 0, 0, 2, 0, 0]


def test_collection_url_query_and_requests(tmp_path: Path, http: RangeServer) -> None:
    _t, archives, rows = regions(2)
    m = make_collection(tmp_path / "c", archives, rows)
    before = len(http.requests)
    with corfs.Archive.open_collection_url(http.url(m) + "?sig=abc#frag") as a:
        assert len(http.requests) - before == 1  # the manifest only
        assert a.get("r/1/f2") == b"region 1 file 2"
        new = http.requests[before:]
        # The manifest and r1.corfs, which is smaller than the first read: it arrives
        # whole, and its block and the file are read from it.
        assert len(new) == 2
        assert all(r.endswith("?sig=abc") for r in new)
        assert new[1].split("?")[0].endswith("/c/r1.corfs")


def test_missing_manifest(tmp_path: Path) -> None:
    for opener in (corfs.Archive.open_collection_mapped, corfs.Archive.open_collection_unmapped):
        with pytest.raises(corfs.NotFoundError):
            opener(tmp_path / "nope.corfs.json")


def test_max_root_bytes(
    tmp_path: Path, open_collection: OpenCollection, request: pytest.FixtureRequest
) -> None:
    """``max_root_bytes`` bounds the root table of each archive, checked when the
    archive is first used; a mapped collection has no such limit (nor the argument)."""
    t = Tree()
    t.add_file("a/f", b"a")
    m = make_collection(tmp_path / "c", {"a.corfs": t.subtree("a")}, [("a", "a.corfs")])
    data = (tmp_path / "c" / "a.corfs").read_bytes()
    n = F.parse_header(data[: F.HEADER_LEN], len(data)).root.length
    if request.node.callspec.params["open_collection"] == "mapped":
        with pytest.raises(TypeError):
            open_collection(m, max_root_bytes=n)
        assert open_collection(m).get("a/f") == b"a"
        return
    a = open_collection(m, max_root_bytes=n - 1)
    with pytest.raises(corfs.CollectionError) as e:
        a.get("a/f")
    assert isinstance(e.value.__cause__, corfs.CorruptError)
    assert f"root table is {n} bytes" in str(e.value.__cause__)
    assert "max_root_bytes" in str(e.value.__cause__)
    assert open_collection(m, max_root_bytes=n).get("a/f") == b"a"
