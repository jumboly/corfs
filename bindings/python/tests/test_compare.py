"""Archives written by the Rust writer (``corfs pack``) read back by this reader, in
every way of opening, compared with the tree they were made from."""

from __future__ import annotations

import io
import random
from pathlib import Path

import pytest
from conftest import Opener
from helpers import Tree, expected_children, fold, pack, random_case, random_tree

import corfs
from corfs import Entry, Kind, ListKinds, Stat


def check_archive(a: corfs.Archive, t: Tree, ci: bool, seed: int) -> None:
    """Compare ``a`` with the tree ``t`` it was made from. With ``ci``, ``a`` holds
    ``t`` with every path lower-cased, and every path is asked for in a random case."""
    rng = random.Random(seed)
    assert a.case_insensitive == ci
    if ci:
        t = t.folded()
    if a.collection_rows is None:
        assert a.file_count == len(t.files)

    for path, data in t.files.items():
        q = random_case(rng, path) if ci else path
        assert a.stat(q) == Stat(Kind.FILE, len(data)), path
        assert a.get(q) == data, path
        assert a.stored_path(q) == path
        f = a.open_file(q)
        assert f is not None
        with f:
            assert f.size == len(data)
            assert f.read() == data
            assert f.read() == b""
            if data:
                mid = rng.randrange(len(data))
                assert f.seek(mid) == mid
                assert f.read(7) == data[mid : mid + 7]
                assert f.seek(-1, io.SEEK_END) == len(data) - 1
                assert f.read(10) == data[-1:]
                assert f.read_at(mid, 3) == data[mid : mid + 3]
            assert f.read_at(len(data), 5) == b""
            assert f.read_at(len(data) + 10, 5) == b""
            buf = io.BufferedReader(f)
            buf.seek(0)
            assert buf.read() == data
            buf.detach()
        if not ci:
            # A different case is a different path (or nothing).
            other = path.swapcase()
            if other != path and other not in t.files:
                assert a.get(other) is None

    for d in ["", *sorted(t.dirs)]:
        q = random_case(rng, d) if ci else d
        if d:
            assert a.stat(q) == Stat(Kind.DIR, 0), d
            assert a.get(q) is None
            assert a.open_file(q) is None
            assert a.stored_path(q) == d
        want = expected_children(t, d)
        assert a.read_dir(q) == want, d
        assert list(a.list(q, kinds=ListKinds.FILES)) == [e for e in want if e.kind == Kind.FILE]
        assert list(a.list(q, kinds=ListKinds.DIRS)) == [e for e in want if e.kind == Kind.DIR]
        # Resuming after every entry, and paging two at a time.
        for i, e in enumerate(want):
            after = (random_case(rng, e.name), e.kind) if ci else e
            assert list(a.list(q, after=after)) == want[i + 1 :], (d, e)
            kinds = ListKinds.DIRS if e.kind == Kind.DIR else ListKinds.FILES
            assert list(a.list(q, kinds=kinds, after=after)) == [
                x for x in want[i + 1 :] if x.kind == e.kind
            ]
        got: list[Entry] = []
        last: Entry | None = None
        while True:
            page = []
            for e in a.list(q, after=last):
                page.append(e)
                if len(page) == 2:
                    break
            if not page:
                break
            got += page
            last = page[-1]
        assert got == want

    # Resuming after a name that is not there continues from where it would be.
    for d in sorted(t.dirs)[:5]:
        want = expected_children(t, d)
        ghost = ("\U0010ffff-not-there", Kind.FILE)
        assert list(a.list(d, after=ghost)) == [e for e in want if e.kind == Kind.DIR]
        # The name to resume after must not be empty (spec/format.md 6.5): no listing
        # returns one. Other strings are positions, names or not.
        for kind in (Kind.FILE, Kind.DIR):
            with pytest.raises(ValueError):
                a.list(d, after=("", kind))
        with pytest.raises(ValueError):
            a.list(d, after=("\udc80", Kind.FILE))
        files = [e for e in want if e.kind == Kind.FILE]
        for pos in (".", "M", "m"):
            # In a case-insensitive archive the position is folded like a name.
            key = fold(pos) if ci else pos
            assert list(a.list(d, kinds=ListKinds.FILES, after=(pos, Kind.FILE))) == [
                e for e in files if e.name.encode() > key.encode()
            ]

    # Things that are not there.
    for p in ["nope", "d0/nope", "top.txt/x", "d0/" + "x" * 300]:
        assert a.stat(p) is None
        assert a.get(p) is None
        assert a.open_file(p) is None
        assert a.stored_path(p) is None
    for bad in ["/top.txt", "top.txt/", "d0//x", "./top.txt", "d0/../top.txt", "a\x00b", "\udc80"]:
        assert a.stat(bad) is None
        assert a.get(bad) is None
        with pytest.raises(corfs.NotFoundError):
            list(a.list(bad))
    for not_dir in ["top.txt", "nope", "d0/nope"]:
        with pytest.raises(corfs.NotFoundError):
            a.read_dir(not_dir)


CONFIGS = [
    # (dedup, block size, ignore case)
    ("none", None, False),
    ("archive", 512, False),
    ("directory", 300, True),
    ("archive", 4096, True),
    # A few entries per block: listings start and end at many block boundaries.
    ("none", 40, False),
    ("none", 40, True),
]


@pytest.mark.parametrize(("dedup", "block", "ci"), CONFIGS)
def test_random_trees(
    tmp_path: Path, open_archive: Opener, dedup: str, block: int | None, ci: bool
) -> None:
    seed = CONFIGS.index((dedup, block, ci)) + 1
    t = random_tree(seed, ci=ci)
    path = pack(t, tmp_path / "t.corfs", dedup=dedup, block_size=block, ignore_case=ci)
    check_archive(open_archive(path), t, ci, seed)


@pytest.mark.parametrize("ci", [False, True])
def test_edge_shapes(tmp_path: Path, open_archive: Opener, ci: bool) -> None:
    """Deep paths, long names, a directory spanning many index blocks, empty files and
    directories, names that sort around the kind bytes."""
    t = Tree()
    t.add_file("top.txt", b"top\n")
    t.add_file("empty.bin", b"")
    deep = "/".join(f"l{i}" for i in range(60))
    t.add_file(f"deep/{deep}/leaf", b"leaf")
    t.add_dir(f"deep/{deep}/empty")
    long_name = "n" * 1000 + ("Ab" if not ci else "ab")
    t.add_file(f"long/{long_name}", b"long")
    t.add_file("long/" + "/".join(["x" * 200] * 18) + "/y", b"near the path limit")
    for i in range(400):
        t.add_file(f"many/f{i:04}", f"file {i}".encode())
    for i in range(60):
        t.add_dir(f"many/sub{i:03}")
    t.add_file("many/sub000/inner", b"inner")
    t.add_file("sort/a", b"1")
    t.add_file("sort/a b", b"2")
    t.add_file("sort/a.b", b"3")
    t.add_file("sort/ab", b"4")
    t.add_dir("sort/a-dir")
    t.add_file("d0/x", b"")
    if not ci:
        t.add_file("case/A", b"upper")
        t.add_file("case/a", b"lower")
        t.add_dir("case/Dir")
        t.add_dir("case/dir")
    else:
        t.add_file("case/MiXeD.TxT", b"mixed")
        t.add_dir("case/UPPER")
        t.add_file("case/UPPER/Inner.Txt", b"inner")
    path = pack(t, tmp_path / "e.corfs", block_size=256, ignore_case=ci)
    check_archive(open_archive(path), t, ci, 7)


def test_case_insensitive_paths_are_stored_folded(tmp_path: Path, open_archive: Opener) -> None:
    """``spec/format.md`` section 6.4: every spelling finds the entry; listings and
    ``stored_path`` give the lower-cased path, not the spelling packed."""
    t = Tree()
    t.add_file("Map/ROADS.SHP", b"roads")
    t.add_file("Map/rail.shp", b"rail")
    t.add_file("Map/Ab", b"ab")
    t.add_file("Map/a", b"a")
    t.add_dir("Map/Old")
    t.add_file("x/日本/Ａ.txt", b"full width")
    t.add_file("x/É.txt", b"e-acute upper")
    path = pack(t, tmp_path / "ci.corfs", ignore_case=True)
    a = open_archive(path)
    for q in ("map/roads.shp", "MAP/Roads.Shp", "Map/ROADS.SHP", "mAp/rOaDs.sHp"):
        assert a.get(q) == b"roads"
        assert a.stat(q) == Stat(Kind.FILE, 5)
        assert a.stored_path(q) == "map/roads.shp"
    assert a.stored_path("mAp/OLD") == "map/old"
    assert a.stored_path("MAP") == "map"
    assert a.stored_path("map/nope") is None
    # Only A-Z fold; full-width and accented letters do not.
    assert a.get("X/日本/Ａ.TXT") == b"full width"
    assert a.get("x/日本/ａ.txt") is None
    assert a.get("x/É.txt") == b"e-acute upper"
    assert a.get("x/é.txt") is None
    assert a.stored_path("X/É.TXT") == "x/É.txt"
    # By the bytes of the stored (lower-case) names: `a` before `ab`.
    assert a.read_dir("MAP") == [
        Entry("a", Kind.FILE, 1),
        Entry("ab", Kind.FILE, 2),
        Entry("rail.shp", Kind.FILE, 4),
        Entry("roads.shp", Kind.FILE, 5),
        Entry("old", Kind.DIR, 0),
    ]
    assert a.read_dir("") == [Entry("map", Kind.DIR, 0), Entry("x", Kind.DIR, 0)]
    assert list(a.list("map", after=("AB", Kind.FILE))) == [
        Entry("rail.shp", Kind.FILE, 4),
        Entry("roads.shp", Kind.FILE, 5),
        Entry("old", Kind.DIR, 0),
    ]


def test_empty_archive(tmp_path: Path, open_archive: Opener) -> None:
    path = pack(Tree(), tmp_path / "empty.corfs")
    a = open_archive(path)
    assert a.file_count == 0
    assert a.read_dir("") == []
    assert a.stat("") == Stat(Kind.DIR, 0)
    assert a.stat("x") is None
    assert a.get("x") is None
    with pytest.raises(corfs.NotFoundError):
        a.read_dir("x")
