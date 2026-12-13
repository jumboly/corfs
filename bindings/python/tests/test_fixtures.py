"""The golden fixtures of the Rust crate (``crates/corfs/tests/fixtures``), read with
the models documented in ``crates/corfs/tests/golden.rs``."""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import Opener
from helpers import REPO, Tree
from test_compare import check_archive

FIXTURES = REPO / "crates" / "corfs" / "tests" / "fixtures"


def golden_model() -> Tree:
    t = Tree()
    t.add_file("empty", b"")
    t.add_file("日本語/ファイル.txt", "こんにちは\n".encode())
    t.add_file("a/b/c/deep.txt", b"deep\n")
    t.add_file("a/b/note", b"note\n")
    t.add_file("a.txt", b"a\n")
    t.add_file("dup/one", b"identical content\n")
    t.add_file("dup/two", b"identical content\n")
    for i in range(40):
        t.add_file(f"n/{i:02}", f"file {i}\n".encode())
    t.add_dir("void")
    t.add_dir("a/b/empty")
    return t


def ci_model() -> Tree:
    t = Tree()
    for p, d in {
        "README.md": b"read me\n",
        "a": b"a\n",
        "Ab": b"Ab\n",
        "Docs/Guide.TXT": b"guide\n",
        "Docs/INDEX": b"index\n",
        "Docs/Sub/x": b"x\n",
        "docs.txt": b"docs\n",
        "É.txt": b"e-acute upper\n",
        "é.txt": b"e-acute lower\n",
        "日本/Ａ.txt": b"full-width A\n",
    }.items():
        t.add_file(p, d)
    t.add_dir("Docs/Old")
    return t


@pytest.mark.parametrize(
    ("name", "model", "ci"),
    [
        ("v1.corfs", golden_model, False),
        ("v1-front-root.corfs", golden_model, False),
        ("v1-case-insensitive.corfs", ci_model, True),
    ],
)
def test_fixture(name: str, model: object, ci: bool, open_archive: Opener, tmp_path: Path) -> None:
    t = model()  # type: ignore[operator]
    copy = tmp_path / name  # under the test HTTP server's root
    copy.write_bytes((FIXTURES / name).read_bytes())
    a = open_archive(copy)
    # check_archive also probes a few paths of the random trees; they are absent here.
    check_archive(a, t, ci, 3)


def test_fixture_dedup_shares_extent(tmp_path: Path) -> None:
    import corfs

    with corfs.Archive.open_mapped(FIXTURES / "v1.corfs") as a:
        one, two = a.open_file("dup/one"), a.open_file("dup/two")
        assert one is not None and two is not None
        with one, two:
            v1, v2 = one.getbuffer(), two.getbuffer()
            assert bytes(v1) == bytes(v2) == b"identical content\n"
            v1.release()
            v2.release()
