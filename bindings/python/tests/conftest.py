from __future__ import annotations

from collections.abc import Callable, Iterator
from pathlib import Path

import pytest
from helpers import RangeServer

import corfs

MODES = ["mapped", "unmapped", "http", "fsspec"]


@pytest.fixture(scope="session")
def http(tmp_path_factory: pytest.TempPathFactory) -> Iterator[RangeServer]:
    """One server for the session, serving every test's temporary files."""
    s = RangeServer(tmp_path_factory.getbasetemp())
    yield s
    s.close()


Opener = Callable[[Path], corfs.Archive]


@pytest.fixture(params=MODES)
def open_archive(request: pytest.FixtureRequest, http: RangeServer) -> Iterator[Opener]:
    """Opens an archive file in each of the ways a user can: memory-mapped, positioned
    reads, HTTP Range and an fsspec file system (local, through fsspec's own API)."""
    mode = request.param
    opened: list[corfs.Archive] = []

    def open_(path: Path) -> corfs.Archive:
        if mode == "mapped":
            a = corfs.Archive.open_mapped(path)
        elif mode == "unmapped":
            a = corfs.Archive.open_unmapped(path)
        elif mode == "http":
            a = corfs.Archive.open_url(http.url(path))
        else:
            fsspec = pytest.importorskip("fsspec")
            fs = fsspec.filesystem("memory")
            key = f"/archives/{path.name}-{len(opened)}"
            fs.pipe_file(key, path.read_bytes())
            a = corfs.Archive.open_remote(corfs.FsspecSource(fs, key))
        opened.append(a)
        return a

    yield open_
    for a in opened:
        a.close()
