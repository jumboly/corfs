"""The fsspec file system (``corfs://``)."""

from __future__ import annotations

import io
from collections.abc import Callable
from pathlib import Path
from typing import Any

import pytest
from helpers import Tree, expected_children, pack, random_tree, run_cli

import corfs

fsspec = pytest.importorskip("fsspec")
from fsspec.implementations.memory import MemoryFileSystem  # noqa: E402

from corfs.fs import CorfsFileSystem  # noqa: E402


class CountingMemoryFS(MemoryFileSystem):  # type: ignore[misc]
    """A memory file system that records every ranged read (as a remote store would see)."""

    protocol = "countmem"
    reads: list[tuple[str, int | None, int | None]] = []  # noqa: RUF012

    @classmethod
    def _strip_protocol(cls, path: Any) -> Any:
        if isinstance(path, str) and path.startswith("countmem://"):
            path = path[len("countmem://") :]
        return super()._strip_protocol(path)

    def cat_file(
        self, path: str, start: int | None = None, end: int | None = None, **kw: Any
    ) -> Any:
        CountingMemoryFS.reads.append((path, start, end))
        return super().cat_file(path, start=start, end=end, **kw)


fsspec.register_implementation("countmem", CountingMemoryFS, clobber=True)


def tree() -> Tree:
    t = random_tree(21, files=80)
    t.add_file("data/table.csv", b"a,b\n1,2\n3,4\n")
    return t


def check_fs(fs: Any, t: Tree) -> None:
    assert fs.isdir("")
    for p, data in t.files.items():
        assert fs.isfile(p)
        assert not fs.isdir(p)
        assert fs.exists(p)
        assert fs.info(p) == {"name": p, "size": len(data), "type": "file"}
        assert fs.cat_file(p) == data
        assert fs.cat(p) == data
        assert fs.cat_file(p, start=1, end=5) == data[1:5]
        assert fs.cat_file(p, start=-3) == data[-3:]
        assert fs.cat_file(p, end=-1) == data[:-1]
        assert fs.cat_file(p, start=10**9) == b""
        with fs.open(p, "rb") as f:
            assert f.read() == data
            f.seek(0)
            assert f.read(3) == data[:3]
        assert fs.ls(p, detail=False) == [p]
    for d in ["", *t.dirs]:
        assert fs.isdir(d)
        want = expected_children(t, d)
        got = fs.ls(d, detail=True)
        assert [x["name"] for x in got] == [f"{d}/{e.name}" if d else e.name for e in want]
        assert [x["size"] for x in got] == [e.size for e in want]
        assert [x["type"] for x in got] == [
            "file" if e.kind == corfs.Kind.FILE else "directory" for e in want
        ]
    assert sorted(fs.find("")) == sorted(t.files)
    assert sorted(fs.find("", withdirs=True)) == sorted([*t.files, *t.dirs])
    walked = {root: (sorted(dirs), sorted(files)) for root, dirs, files in fs.walk("")}
    assert set(walked) == {"", *t.dirs}
    assert not fs.exists("nope")
    with pytest.raises(FileNotFoundError):
        fs.info("nope")
    with pytest.raises(FileNotFoundError):
        fs.ls("nope")
    with pytest.raises(FileNotFoundError):
        fs.cat_file("nope")
    with pytest.raises(FileNotFoundError):
        fs.open("nope")
    with pytest.raises(IsADirectoryError):
        fs.cat_file("d0")


def test_registered() -> None:
    assert fsspec.get_filesystem_class("corfs") is CorfsFileSystem


@pytest.mark.parametrize("mapped", [False, True])
def test_local_fo(tmp_path: Path, mapped: bool) -> None:
    t = tree()
    path = pack(t, tmp_path / "a.corfs", block_size=400)
    fs = fsspec.filesystem("corfs", fo=str(path), mapped=mapped)
    assert fs.archive.is_mapped == mapped
    check_fs(fs, t)
    fs.close()


def test_chained_urls_and_target_protocol(tmp_path: Path) -> None:
    t = tree()
    path = pack(t, tmp_path / "a.corfs")
    mem = fsspec.filesystem("memory")
    mem.pipe_file("/store/a.corfs", path.read_bytes())

    with fsspec.open(f"corfs://data/table.csv::{path.as_uri()}", "rb") as f:
        assert f.read() == t.files["data/table.csv"]
    with fsspec.open("corfs://data/table.csv::memory://store/a.corfs", "rt") as f:
        assert f.read().splitlines() == ["a,b", "1,2", "3,4"]
    fs, inner = fsspec.core.url_to_fs("corfs://d0::memory://store/a.corfs")
    assert isinstance(fs, CorfsFileSystem) and inner == "d0"
    assert fs.ls("d0", detail=False) == [f"d0/{e.name}" for e in expected_children(t, "d0")]

    fs = CorfsFileSystem(fo="/store/a.corfs", target_protocol="memory")
    check_fs(fs, t)
    fs = CorfsFileSystem(fo="memory://store/a.corfs")
    assert fs.cat("top.txt") == t.files["top.txt"]


def test_reads_by_range_on_a_remote_store(tmp_path: Path) -> None:
    t = tree()
    data = pack(t, tmp_path / "a.corfs").read_bytes()
    big = Tree()
    big.add_file("big.bin", bytes(range(256)) * 4000)  # ~1 MB
    big_data = pack(big, tmp_path / "big.corfs").read_bytes()
    mem = fsspec.filesystem("countmem")
    mem.pipe_file("/r/a.corfs", data)
    mem.pipe_file("/r/big.corfs", big_data)
    CountingMemoryFS.reads.clear()
    fs = CorfsFileSystem(fo="countmem://r/big.corfs")
    assert (
        fs.cat_file("big.bin", start=500_000, end=500_010) == big.files["big.bin"][500_000:500_010]
    )
    reads = CountingMemoryFS.reads
    assert len(reads) == 3  # head, index block, the 10 bytes
    assert reads[0][1:] == (0, 65536)
    assert reads[-1][2] - reads[-1][1] == 10  # type: ignore[operator]
    check_fs(CorfsFileSystem(fo="countmem://r/a.corfs"), t)


def test_collection_on_any_store(tmp_path: Path) -> None:
    # Rows do not overlap and cover no top-level file (spec/collection.md section 6),
    # so the collection shows the tree without those; three rows share one archive.
    t = random_tree(22, files=60).without("top.txt").without("empty.bin")
    root = tmp_path / "c"
    root.mkdir()
    pack(t.without("d1"), root / "rest.corfs")
    (root / "sub").mkdir()
    pack(t.subtree("d1"), root / "sub" / "d1.corfs")
    rows = ["d0=rest.corfs", "d1=sub/d1.corfs", "d2=rest.corfs", "d3=rest.corfs"]
    run_cli("collection", "create", "w.corfs.json", *rows, cwd=root)
    mem = fsspec.filesystem("countmem")
    for name in ["w.corfs.json", "rest.corfs", "sub/d1.corfs"]:
        mem.pipe_file(f"/col/{name}", (root / name).read_bytes())
    for fo in ["countmem://col/w.corfs.json", str(root / "w.corfs.json")]:
        fs = CorfsFileSystem(fo=fo)
        assert fs.archive.collection_rows is not None
        check_fs(fs, t)
        fs.close()
    fs, inner = fsspec.core.url_to_fs("corfs://d1::countmem://col/w.corfs.json")
    assert fs.ls(inner, detail=False) == [f"d1/{e.name}" for e in expected_children(t, "d1")]
    with pytest.raises(IsADirectoryError):
        fsspec.open("corfs://d1::countmem://col/w.corfs.json", "rb").open()


def test_read_only(tmp_path: Path) -> None:
    t = tree()
    fs = CorfsFileSystem(fo=str(pack(t, tmp_path / "a.corfs")))
    calls: list[Callable[[], object]] = [
        lambda: fs.mkdir("x"),
        lambda: fs.makedirs("x/y"),
        lambda: fs.rm("top.txt"),
        lambda: fs.rm_file("top.txt"),
        lambda: fs.pipe_file("x", b"1"),
        lambda: fs.pipe("x", b"1"),
        lambda: fs.touch("x"),
        lambda: fs.cp_file("top.txt", "y"),
        lambda: fs.mv("top.txt", "y"),
        lambda: fs.open("top.txt", "wb"),
        lambda: fs.open("new", "ab"),
        lambda: CorfsFileSystem(fo=str(tmp_path / "a.corfs"), mode="w"),
    ]
    for call in calls:
        with pytest.raises(corfs.UnsupportedError):
            call()
        with pytest.raises(NotImplementedError):  # also the built-in type
            call()


def test_existing_archive_and_text_io(tmp_path: Path) -> None:
    t = tree()
    a = corfs.Archive.open_mapped(pack(t, tmp_path / "a.corfs"))
    fs = CorfsFileSystem(fo=a)
    with fs.open("data/table.csv", "rb") as f:
        rows = io.TextIOWrapper(f, encoding="utf-8").read().splitlines()
    assert rows == ["a,b", "1,2", "3,4"]
    a.close()


def test_missing_container(tmp_path: Path) -> None:
    with pytest.raises(FileNotFoundError):
        CorfsFileSystem(fo=str(tmp_path / "missing.corfs"))
    with pytest.raises(FileNotFoundError):
        CorfsFileSystem(fo="memory://nothing/here.corfs.json")
    with pytest.raises(corfs.CorfsError):
        CorfsFileSystem(fo="memory://nothing/here.corfs")


def test_manifests_are_told_by_name() -> None:
    # The same cases as the CLI's and the viewer's: spec/collection.md section 2.
    from corfs.fs import is_manifest_name

    for yes in [
        "/d/world.corfs.json",
        "m.JSON",
        "https://h/m.corfs.json?sig=1",
        "https://h/m.json#x",
        "/d/a#1.corfs.json",
        "/d/a?b.json",
    ]:
        assert is_manifest_name(yes), yes
    for no in [
        "/d/a.corfs",
        "https://h/a.corfs?x=.json",
        "https://h/a.corfs#.json",
        "json",
        "/d/.jsonx",
        "/d/a.json#x",
    ]:
        assert not is_manifest_name(no), no
