"""The test vectors of the specification (``spec/vectors``)."""

from __future__ import annotations

import json
from pathlib import Path
from typing import Any

import pytest
from conftest import Opener
from helpers import REPO
from test_robustness import exercise

import corfs
from corfs import Entry, Kind, ListKinds

VECTORS = REPO / "spec" / "vectors"
DATA: dict[str, list[dict[str, Any]]] = json.loads((VECTORS / "vectors.json").read_bytes())
KIND = {"file": Kind.FILE, "dir": Kind.DIR}
ONLY = {None: ListKinds.ALL, "file": ListKinds.FILES, "dir": ListKinds.DIRS}


def by_name(v: dict[str, Any]) -> str:
    return Path(v["archive"]).stem


def copy_of(v: dict[str, Any], tmp_path: Path) -> Path:
    """The archive under the test HTTP server's root."""
    copy = tmp_path / Path(v["archive"]).name
    copy.write_bytes((VECTORS / v["archive"]).read_bytes())
    return copy


@pytest.mark.parametrize("v", DATA["valid"], ids=by_name)
def test_valid(v: dict[str, Any], open_archive: Opener, tmp_path: Path) -> None:
    a = open_archive(copy_of(v, tmp_path))
    files = {p: bytes.fromhex(d) for p, d in v["files"]}
    assert a.case_insensitive == v["case_insensitive"]
    assert a.file_count == len(files)
    for p, d in files.items():
        assert a.get(p) == d, p
        assert a.stored_path(p) == p
    for d, want in v["lists"]:
        base = d + "/" if d else ""
        entries = [Entry(n, KIND[k], len(files[base + n]) if k == "file" else 0) for n, k in want]
        assert a.read_dir(d) == entries, d
        stat = a.stat(d)
        assert stat is not None and stat.kind == Kind.DIR
        assert a.get(d) is None
    for p in v["absent"]:
        assert a.stat(p) is None, p
        assert a.get(p) is None, p
        with pytest.raises(corfs.NotFoundError):
            a.read_dir(p)
    for asked, stored in v["spellings"]:
        assert a.stored_path(asked) == stored
        assert a.stat(asked) == a.stat(stored)
    for r in v["resume"]:
        name, kind = r["after"]
        got = a.list(r["dir"], kinds=ONLY[r["only"]], after=(name, KIND[kind]))
        assert [e.name for e in got] == r["names"], r


@pytest.mark.parametrize("v", DATA["invalid"], ids=by_name)
def test_invalid(v: dict[str, Any], open_archive: Opener, tmp_path: Path) -> None:
    path = copy_of(v, tmp_path)
    if v["refused_by"] == "open":
        with pytest.raises(corfs.CorfsError):
            open_archive(path)
        return
    try:
        a = open_archive(path)
    except corfs.CorruptError:
        return  # refusing earlier than required is allowed
    if v["refused_by"] == "read":
        with pytest.raises(corfs.CorruptError):
            a.get(v["get"])
    # This package has no full verification. Its reads may answer anything here, but
    # must end, and fail only with the package's own exceptions.
    exercise(a)
