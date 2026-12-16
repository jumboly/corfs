"""The golden fixtures of the Rust crate (``crates/corfs/tests/fixtures``), compared
with models of what they hold (listed here from the CLI's ``corfs list``)."""

from __future__ import annotations

from pathlib import Path

import pytest
from conftest import Opener
from helpers import REPO, CountingSource, Tree
from test_compare import check_archive

from corfs import _format as F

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
    """The tree packed into ``v1-case-insensitive.corfs``; the archive holds it
    lower-cased (``check_archive`` folds it), so ``É.txt`` and ``é.txt`` stay apart."""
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


def test_listing_starts_in_the_block_before_the_matching_root_key(
    open_archive: Opener, tmp_path: Path
) -> None:
    """In ``v1.corfs``, ``n/00``..``n/09`` end the block before the first root key under
    ``n/`` + ``0x00``, which is ``n/10`` (spec section 5). Starting the listing at that
    root key would drop ten files."""
    import corfs

    data = (FIXTURES / "v1.corfs").read_bytes()
    h = F.parse_header(data[:64], len(data))
    root = F.Table(data, h.root.offset, h.root.length)
    keys = [k for _, k in root.keys_from(0)]
    j = next(i for i, k in enumerate(keys) if k.startswith(b"n/\x00"))
    # The situation this test is about.
    assert keys[j] == b"n/\x0010"
    assert j > 0 and keys[j - 1] < b"n/\x0000"

    want = [f"{i:02}" for i in range(40)]
    copy = tmp_path / "v1.corfs"  # under the test HTTP server's root
    copy.write_bytes(data)
    assert [e.name for e in open_archive(copy).read_dir("n")] == want

    # With the first read reaching only the header, the blocks the listing reads are
    # visible: the one before root key j is among them.
    log: list[tuple[int, int]] = []
    source = CountingSource(corfs.FileSource(copy), log)
    with corfs.Archive.open_remote(source, prefix_bytes=64) as a:
        log.clear()
        names = [e.name for e in a.list("n", kinds=corfs.ListKinds.FILES)]
        assert names == want
        for b in (j - 1, j):
            ext = root.extent(b)
            assert (ext.offset, ext.length) in log, log
