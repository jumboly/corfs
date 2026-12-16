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
    expected_children,
    pack,
    random_tree,
    run_cli,
)
from test_compare import check_archive

import corfs
from corfs import Entry, Kind, ListKinds, Stat
from corfs import _format as F
from corfs._collection import double_owned, parse_manifest, resolve_url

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
    for tests of the reading rules on collections a check would refuse (the
    double ownership of section 6, which the reader's rules still answer for)."""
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


def test_split_matches_the_whole(tmp_path: Path, open_collection: OpenCollection) -> None:
    """A tree split over rows (root, sibling, nested) reads like the whole tree."""
    t = random_tree(11, files=200)
    rows = [("", "base.corfs"), ("d1", "r/d1.corfs"), ("d2", "r/d2.corfs")]
    archives = {"base.corfs": t.without("d1").without("d2"), "r/d1.corfs": t.subtree("d1")}
    nested = sorted(p for p in t.dirs if p.startswith("d2/"))[:1]
    d2 = t.subtree("d2")
    for p in nested:
        rows.append((p, "r/nested.corfs"))
        archives["r/nested.corfs"] = t.subtree(p)
        d2 = d2.without(p)
    archives["r/d2.corfs"] = d2
    m = make_collection(tmp_path / "c", archives, rows)
    a = open_collection(m)
    assert a.file_count is None and a.archive_size is None
    assert a.collection_rows is not None and len(a.collection_rows) == len(rows)
    check_archive(a, t, False, 11)


def test_split_case_insensitive(tmp_path: Path, open_collection: OpenCollection) -> None:
    t = random_tree(12, files=150, ci=True)
    sub = sorted(p for p in t.dirs if p.startswith("d1/"))[:1]
    rows = [("", "base.corfs"), ("d1", "d1.corfs")]
    archives = {"base.corfs": t.without("d1"), "d1.corfs": t.subtree("d1")}
    for p in sub:
        rows.append((p, "sub.corfs"))
        archives["sub.corfs"] = t.subtree(p)
        archives["d1.corfs"] = archives["d1.corfs"].without(p)
    m = make_collection(tmp_path / "c", archives, rows, ci=True)
    a = open_collection(m)
    assert a.case_insensitive
    check_archive(a, t, True, 12)


def test_replacement_rules(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 7.1: the row wins, its subtree comes only from its archive, an empty
    subtree is an empty directory, a row path that is a file in the base is a directory."""
    base = Tree()
    base.add_file("top.txt", b"base top")
    base.add_file("keep/a", b"keep a")
    base.add_file("d1/old", b"stale")
    base.add_file("d1/same", b"old same")
    base.add_file("d1/sub/deep", b"stale deep")
    base.add_file("d3/x", b"x")
    base.add_file("d3/hole/inside", b"hidden by an empty row")
    new = Tree()
    new.add_file("d1/same", b"new same")
    new.add_file("d1/added", b"added")
    new.add_dir("d1/emptydir")
    as_dir = Tree()
    as_dir.add_file("top.txt/inner", b"under a row whose path is a base file")
    elsewhere = Tree()
    elsewhere.add_file("other/f", b"outside its row")
    rows = [
        ("", "base.corfs"),
        ("d1", "new.corfs"),
        ("top.txt", "asdir.corfs"),
        ("d3/hole", "elsewhere.corfs"),
    ]
    archives = {
        "base.corfs": base,
        "new.corfs": new,
        "asdir.corfs": as_dir,
        "elsewhere.corfs": elsewhere,
    }
    # The base holds the rows' subtrees: double ownership (section 6), which a check
    # refuses. The reading rules still answer for it, so the manifest is written
    # without the CLI's check.
    m = make_collection(tmp_path / "c", archives, rows, checked=False)
    want = base.without("d1").without("top.txt").without("d3/hole").merged(new).merged(as_dir)
    want.add_dir("d3/hole")
    a = open_collection(m)
    # check_archive's "top.txt is not a directory" probe does not apply here.
    assert a.read_dir("top.txt") == [
        Entry("inner", Kind.FILE, len(b"under a row whose path is a base file"))
    ]
    for p, data in want.files.items():
        assert a.get(p) == data, p
    for d in ["", *want.dirs]:
        assert a.read_dir(d) == expected_children(want, d, False), d
    assert a.stat("d1/old") is None
    assert a.stat("d1/sub") is None
    assert a.stat("other/f") is None
    assert a.stat("d3/hole") == Stat(Kind.DIR, 0)
    assert a.read_dir("d3/hole") == []


def test_no_root_row(tmp_path: Path, open_collection: OpenCollection) -> None:
    t = random_tree(13, files=80)
    rows = [("d0", "a.corfs"), ("d1/x/y", "b.corfs")]
    sub_b = Tree()
    sub_b.add_file("d1/x/y/z", b"z")
    # a.corfs holds entries under b.corfs's row: double ownership, written unchecked
    # as in test_replacement_rules.
    m = make_collection(tmp_path / "c", {"a.corfs": t, "b.corfs": sub_b}, rows, checked=False)
    want = t.subtree("d0").merged(sub_b)
    a = open_collection(m)
    assert a.read_dir("") == [Entry("d0", Kind.DIR, 0), Entry("d1", Kind.DIR, 0)]
    assert a.read_dir("d1") == [Entry("x", Kind.DIR, 0)]
    assert a.stat("top.txt") is None  # in a.corfs, but no row covers it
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


def test_same_archive_rows_see_only_what_they_own(
    tmp_path: Path, open_collection: OpenCollection
) -> None:
    shared = Tree()
    shared.add_file("a/f", b"a")
    shared.add_file("b/f", b"b")
    shared.add_file("c/f", b"c (no row owns this)")
    m = make_collection(tmp_path / "c", {"s.corfs": shared}, [("a", "s.corfs"), ("b", "s.corfs")])
    a = open_collection(m)
    assert a.get("a/f") == b"a"
    assert a.get("b/f") == b"b"
    assert a.get("c/f") is None
    assert a.read_dir("") == [Entry("a", Kind.DIR, 0), Entry("b", Kind.DIR, 0)]


def test_spec_example_11_1(tmp_path: Path, open_collection: OpenCollection) -> None:
    # Section 11.1: the base holds nothing under osaka (no double ownership, section
    # 6); replacing the region is a new osaka archive and a rebuilt base.
    base = Tree()
    base.add_file("map/kinki/kyoto/roads.shp", b"kyoto")
    base.add_file("readme.txt", b"readme")
    osaka = Tree()
    osaka.add_file("map/kinki/osaka/roads.shp", b"new roads")
    osaka.add_file("map/kinki/osaka/rail.shp", b"rail")
    m = make_collection(
        tmp_path / "c",
        {"base-v1.corfs": base, "osaka-v2.corfs": osaka},
        [("", "base-v1.corfs"), ("map/kinki/osaka", "osaka-v2.corfs")],
    )
    a = open_collection(m)
    assert a.get("map/kinki/osaka/roads.shp") == b"new roads"
    assert a.stat("map/kinki/osaka/old.shp") is None
    assert a.get("map/kinki/kyoto/roads.shp") == b"kyoto"
    assert a.stat("map/kinki") == Stat(Kind.DIR, 0)
    assert a.stat("map/kinki/osakax") is None
    assert a.read_dir("map/kinki") == [Entry("kyoto", Kind.DIR, 0), Entry("osaka", Kind.DIR, 0)]
    assert a.read_dir("map/kinki/osaka") == [
        Entry("rail.shp", Kind.FILE, 4),
        Entry("roads.shp", Kind.FILE, 9),
    ]


def test_double_owned_is_found_by_the_check(tmp_path: Path) -> None:
    """Section 6: entries another row owns are reported by ``double_owned`` and by
    ``corfs collection check``; a disjoint collection has none."""
    base = Tree()
    base.add_file("map/kinki/osaka/roads.shp", b"old roads")
    base.add_file("map/kinki/osaka/old.shp", b"old")
    base.add_file("map/kinki/kyoto/roads.shp", b"kyoto")
    osaka = Tree()
    osaka.add_file("map/kinki/osaka/roads.shp", b"new roads")
    osaka.add_file("map/kinki/osaka/rail.shp", b"rail")
    rows = [("", "base-v1.corfs"), ("map/kinki/osaka", "osaka-v2.corfs")]
    root = tmp_path / "c"
    m = make_collection(root, {"base-v1.corfs": base, "osaka-v2.corfs": osaka}, rows, checked=False)
    manifest = parse_manifest(m.read_bytes())
    archives = {
        name: corfs.Archive.open_mapped(root / name) for name in ("base-v1.corfs", "osaka-v2.corfs")
    }
    try:
        found = double_owned(manifest, archives)
    finally:
        for a in archives.values():
            a.close()
    assert sorted(found) == [
        ("base-v1.corfs", "map/kinki/osaka/old.shp", "map/kinki/osaka"),
        ("base-v1.corfs", "map/kinki/osaka/roads.shp", "map/kinki/osaka"),
    ]
    with pytest.raises(AssertionError, match="double ownership"):
        run_cli("collection", "check", m)

    # The same rows over disjoint archives: nothing is double-owned.
    clean = Tree()
    clean.add_file("map/kinki/kyoto/roads.shp", b"kyoto")
    root2 = tmp_path / "d"
    m2 = make_collection(root2, {"base-v1.corfs": clean, "osaka-v2.corfs": osaka}, rows)
    manifest2 = parse_manifest(m2.read_bytes())
    archives2 = {
        name: corfs.Archive.open_mapped(root2 / name)
        for name in ("base-v1.corfs", "osaka-v2.corfs")
    }
    try:
        assert double_owned(manifest2, archives2) == []
    finally:
        for a in archives2.values():
            a.close()


def test_case_insensitive_spellings(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Section 7.4: rows spell the directories they make, the owner's archive the rest;
    a row's name wins over a differently spelled archive entry (section 7.2)."""
    base = Tree()
    base.add_file("Tiles/README", b"base readme")
    base.add_file("Tiles/Old/x", b"stale")
    reg = Tree()
    reg.add_file("TILES/14/A/File.PNG", b"png")
    reg.add_dir("TILES/14/A/Empty")
    m = make_collection(
        tmp_path / "c",
        {"base.corfs": base, "reg.corfs": reg},
        [("", "base.corfs"), ("tiles/14", "reg.corfs")],
        ci=True,
    )
    a = open_collection(m)
    assert a.stored_path("TILES/14/a/file.png") == "tiles/14/A/File.PNG"
    assert a.stored_path("Tiles") == "tiles"
    assert a.stored_path("tiles/readme") == "tiles/README"
    assert a.stored_path("tiles/14/a/empty") == "tiles/14/A/Empty"
    assert a.stored_path("tiles/old") == "tiles/Old"
    assert a.stored_path("tiles/14/nope") is None
    assert a.read_dir("") == [Entry("tiles", Kind.DIR, 0)]
    assert a.read_dir("TILES") == [
        Entry("README", Kind.FILE, 11),
        Entry("14", Kind.DIR, 0),
        Entry("Old", Kind.DIR, 0),
    ]
    assert list(a.list("tiles", after=("14", Kind.DIR))) == [Entry("Old", Kind.DIR, 0)]
    assert list(a.list("tiles", kinds=ListKinds.DIRS, after=("readme", Kind.FILE))) == [
        Entry("14", Kind.DIR, 0),
        Entry("Old", Kind.DIR, 0),
    ]
    assert a.get("tiles/14/a/file.png") == b"png"


def test_row_names_merge_into_listings(tmp_path: Path, open_collection: OpenCollection) -> None:
    """Row-made names interleave with the archive's directories in key order, hide a
    file of the same name, and take part in kinds and resuming."""
    base = Tree()
    for n in ["a", "c", "e"]:
        base.add_dir(f"d/{n}")
    base.add_file("d/b", b"file b, hidden by row d/b")
    base.add_file("d/z", b"z")
    rowt = Tree()
    rowt.add_file("d/b/in", b"in")
    m = make_collection(
        tmp_path / "c",
        {"base.corfs": base, "row.corfs": rowt},
        [("", "base.corfs"), ("d/b", "row.corfs"), ("d/d", "row.corfs")],
        checked=False,  # the file at d/b in the base is double ownership (section 6)
    )
    a = open_collection(m)
    want = [
        Entry("z", Kind.FILE, 1),
        Entry("a", Kind.DIR, 0),
        Entry("b", Kind.DIR, 0),
        Entry("c", Kind.DIR, 0),
        Entry("d", Kind.DIR, 0),
        Entry("e", Kind.DIR, 0),
    ]
    assert a.read_dir("d") == want
    for i, e in enumerate(want):
        assert list(a.list("d", after=e)) == want[i + 1 :]
    assert list(a.list("d", kinds=ListKinds.FILES)) == want[:1]
    assert a.stat("d/b") == Stat(Kind.DIR, 0)
    assert a.get("d/b") is None
    assert a.read_dir("d/d") == []  # row.corfs has nothing under d/d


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
    json.dumps(
        {
            **VALID,
            "case_insensitive": True,
            "rows": [
                {"path": "Tiles", "archive": "a.corfs", "size": 1, "root_crc32c": 1},
                {"path": "tiles", "archive": "b.corfs", "size": 1, "root_crc32c": 1},
            ],
        }
    ).encode(),
    json.dumps(
        {
            **VALID,
            "case_insensitive": True,
            "rows": [
                {"path": "Tiles/a", "archive": "a.corfs", "size": 1, "root_crc32c": 1},
                {"path": "tiles/b", "archive": "b.corfs", "size": 1, "root_crc32c": 1},
            ],
        }
    ).encode(),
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
    # The spec's examples.
    for example in [
        {
            **VALID,
            "rows": [
                {
                    "path": "",
                    "archive": "base-v1.corfs",
                    "size": 812345678901,
                    "root_crc32c": 2882400018,
                }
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
    t.add_file("b/f", b"b")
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
    """The cases of ``docs/roadmap.md`` section 10 (Rust: 3, 1, 3, 0, 2, 2, 0, 0)."""
    # The base holds nothing under the region's row (double ownership, section 6);
    # no measured operation read the base's copies there.
    base = tiles([(0, 0), (2, 0)], 1)
    reg = tiles([(1, 0)], 2)
    root = tmp_path / "c"
    m = make_collection(
        root,
        {"base.corfs": base, "reg.corfs": reg},
        [("", "base.corfs"), ("tiles/14/1/0", "reg.corfs")],
        block_size=None,
    )
    opens = _Opens(root)
    log = opens.log
    a = corfs.Archive.open_collection_remote(m.read_bytes(), opens)
    counts: dict[str, tuple[int, int]] = {}

    def measure(name: str, op: Callable[[], object]) -> None:
        log.clear()
        op()
        counts[name] = (len(log), sum(n for _, n in log))

    measure("open", lambda: None)
    measure("first tile of a new archive", lambda: a.get("tiles/14/1/0/16/0.png"))
    measure("second tile, same archive", lambda: a.get("tiles/14/1/0/16/1.png"))
    measure("first tile of the base", lambda: a.get("tiles/14/0/0/0/0.png"))
    measure("parent listing, owner open", lambda: a.read_dir("tiles/14/0/0/0"))
    a.close()
    a = corfs.Archive.open_collection_remote(m.read_bytes(), opens)
    measure("parent listing, base not open", lambda: a.read_dir("tiles/14/0/0"))
    measure("region listing, region not open", lambda: a.read_dir("tiles/14/1/0/16"))
    measure("row-made directory stat", lambda: a.stat("tiles/14/1"))
    a.close()
    noroot = make_collection(
        tmp_path / "n", {"reg.corfs": reg}, [("tiles/14/1/0", "reg.corfs")], block_size=None
    )
    opens2 = _Opens(tmp_path / "n")
    b = corfs.Archive.open_collection_remote(noroot.read_bytes(), opens2)
    log2 = opens2.log
    b.get("tiles/14/5/5/80/80.png")
    b.read_dir("tiles/14")
    counts["tile and listing outside every row (no base)"] = (len(log2), sum(n for _, n in log2))
    b.close()
    print()
    for k, (n, nbytes) in counts.items():
        print(f"{k}: {n} requests, {nbytes} bytes")
    assert [n for n, _ in counts.values()] == [0, 3, 1, 3, 0, 2, 2, 0, 0]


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
