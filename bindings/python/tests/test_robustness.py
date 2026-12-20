"""Damaged archives give this package's own exceptions: never another exception type,
a hang, or an allocation that grows with a value read from the archive."""

from __future__ import annotations

import contextlib
import random
import struct
import tracemalloc
from pathlib import Path

import pytest
from helpers import BytesSource, CountingSource, RangeServer, Tree, pack
from test_fixtures import FIXTURES

import corfs
from corfs._crc import crc32c


def exercise(a: corfs.Archive, budget: int = 300) -> None:
    """Walk the archive through listings and read what is found, within a budget."""
    todo = [""]
    seen = 0
    while todo and seen < budget:
        d = todo.pop()
        try:
            entries = a.list(d)
            for e in entries:
                seen += 1
                if seen >= budget:
                    break
                p = f"{d}/{e.name}" if d else e.name
                a.stat(p)
                a.stored_path(p)
                if e.kind == corfs.Kind.DIR:
                    todo.append(p)
                else:
                    a.get(p)
                    f = a.open_file(p)
                    if f is not None:
                        with f:
                            f.read_at(1, 10)
                            f.read()
        except corfs.CorfsError:
            pass
    for p in ["a/b/c/deep.txt", "n/17", "dup/one", "日本語/ファイル.txt", "Docs/Sub/x", "zz"]:
        try:
            a.stat(p)
            a.get(p)
        except corfs.CorfsError:
            pass


def open_all_ways(data: bytes, tmp: Path) -> list[corfs.Archive]:
    path = tmp / "x.corfs"
    path.write_bytes(data)
    out = []
    # Positioned reads share every code path with the in-memory source but the read
    # itself, which the truncation test covers.
    with contextlib.suppress(corfs.CorfsError):
        out.append(corfs.Archive.open_mapped(path))
    with contextlib.suppress(corfs.CorfsError):
        out.append(corfs.Archive.open_remote(BytesSource(data, known_size=False)))
    # The fixtures fit in the first read and are then read from it; with the header
    # only, blocks and files are fetched (the capped head needs the size known).
    with contextlib.suppress(corfs.CorfsError):
        out.append(corfs.Archive.open_remote(CountingSource(BytesSource(data), head=64)))
    return out


def check_damaged(data: bytes, tmp: Path) -> None:
    for a in open_all_ways(data, tmp):
        with a:
            exercise(a)


def refix(d: bytearray) -> None:
    """Recompute the block CRCs in the root, the root CRC and the header CRC (where the
    extents allow), so that a mutation reaches the parsers behind the CRC checks."""
    if len(d) < 64:
        return
    struct.pack_into("<Q", d, 16, len(d))
    off, length = struct.unpack_from("<QQ", d, 32)
    if off >= 64 and off + length <= len(d) and length >= 8:
        (n,) = struct.unpack_from("<I", d, off)
        for i in range(min(n, (length - 8) // 20)):
            bo, bl = struct.unpack_from("<QQ", d, off + 8 + 20 * i)
            if bo >= 64 and bo + bl <= len(d):
                struct.pack_into("<I", d, off + 8 + 20 * i + 16, crc32c(bytes(d[bo : bo + bl])))
        struct.pack_into("<I", d, 48, crc32c(bytes(d[off : off + length])))
    struct.pack_into("<I", d, 60, crc32c(bytes(d[:60])))


FIXTURE_NAMES = ["v1.corfs", "v1-front-root.corfs", "v1-case-insensitive.corfs"]


@pytest.mark.parametrize("name", FIXTURE_NAMES)
def test_truncated(name: str, tmp_path: Path) -> None:
    data = (FIXTURES / name).read_bytes()
    for n in [*range(0, 80), *range(80, len(data), 37), len(data) - 1]:
        cut = data[:n]
        path = tmp_path / "cut.corfs"
        path.write_bytes(cut)
        for opener in (corfs.Archive.open_mapped, corfs.Archive.open_unmapped):
            with pytest.raises(corfs.CorfsError):
                opener(path)
        check_damaged(cut, tmp_path)


@pytest.mark.parametrize("name", FIXTURE_NAMES)
def test_every_bit_flip_of_a_fixture(name: str, tmp_path: Path) -> None:
    data = (FIXTURES / name).read_bytes()
    rng = random.Random(1)
    # Every byte of the header, every third byte after it (the run stays short).
    for pos in [*range(64), *range(64, len(data), 3)]:
        d = bytearray(data)
        d[pos] ^= 1 << rng.randrange(8)
        if pos % 2:
            refix(d)  # half of them get past the CRCs
        check_damaged(bytes(d), tmp_path)


def test_random_mutations(tmp_path: Path) -> None:
    """A short, seeded fuzz run over archives of a random tree with small blocks."""
    t = Tree()
    for i in range(60):
        t.add_file(f"d{i % 3}/s{i % 5}/f{i}", bytes([i]) * (i % 7))
    t.add_dir("d0/empty")
    archives = [
        pack(t, tmp_path / "a.corfs", block_size=200).read_bytes(),
        pack(t, tmp_path / "b.corfs", block_size=200, ignore_case=True).read_bytes(),
    ]
    rng = random.Random(1234)
    tracemalloc.start()
    try:
        for _ in range(400):
            d = bytearray(rng.choice(archives))
            for _ in range(rng.randint(1, 8)):
                r = rng.random()
                pos = rng.randrange(len(d))
                if r < 0.6:
                    d[pos] = rng.randrange(256)
                elif r < 0.8:
                    # Large values where counts, lengths and offsets live.
                    struct.pack_into(
                        "<I", d, min(pos, len(d) - 4), rng.choice([0xFFFFFFFF, 0x7FFFFFFF, 4097])
                    )
                else:
                    del d[pos : pos + rng.randint(1, 50)]
            if rng.random() < 0.7:
                refix(d)
            check_damaged(bytes(d), tmp_path)
        _, peak = tracemalloc.get_traced_memory()
    finally:
        tracemalloc.stop()
    assert peak < 64 * 2**20


def header(**kw: int) -> bytearray:
    """A header with chosen fields and a correct CRC, followed by nothing."""
    v = {
        "version": 1,
        "flags": 0,
        "length": 64,
        "count": 0,
        "root_off": 64,
        "root_len": 8,
        "root_crc": 0,
    }
    v.update(kw)
    d = bytearray(64)
    d[0:8] = b"\x89CORFS\r\n"
    struct.pack_into(
        "<IIQQQQI",
        d,
        8,
        v["version"],
        v["flags"],
        v["length"],
        v["count"],
        v["root_off"],
        v["root_len"],
        v["root_crc"],
    )
    struct.pack_into("<I", d, 60, crc32c(bytes(d[:60])))
    return d


def test_hand_made_headers() -> None:
    def opens(d: bytes | bytearray) -> corfs.Archive:
        return corfs.Archive.open_remote(BytesSource(bytes(d), known_size=False))

    root = struct.pack("<II", 0, 0)
    ok = header(length=72, root_crc=crc32c(root)) + root
    with opens(ok) as a:
        assert a.read_dir("") == []

    with pytest.raises(corfs.UnsupportedVersionError):
        opens(header(version=2))
    with pytest.raises(corfs.UnsupportedVersionError):
        opens(header(flags=2))
    with pytest.raises(corfs.CorruptError):  # root beyond the archive (and 2**63)
        opens(header(root_len=2**63))
    with pytest.raises(corfs.CorruptError):
        opens(header(root_off=2**64 - 8, root_len=8))
    with pytest.raises(corfs.CorruptError):  # root inside the header
        opens(header(root_off=0, length=72))
    with pytest.raises(corfs.CorruptError):  # length disagrees with a short object
        opens(header(length=10**12, root_off=64, root_len=8, root_crc=crc32c(root)) + root)

    # A root table claiming 2**32 - 1 entries in 8 bytes: rejected by its length.
    big = struct.pack("<II", 0xFFFFFFFF, 0xFFFFFFFF)
    with pytest.raises(corfs.CorruptError):
        opens(header(length=72, root_crc=crc32c(big)) + big)

    # A huge root of an archive of unknown length is refused before reading it.
    with pytest.raises(corfs.CorruptError):
        opens(header(length=2**40, root_off=64, root_len=2**31) + bytes(70000))


def table(keys_area: bytes, n: int, restarts: list[int]) -> bytes:
    return (
        struct.pack("<II", n, len(keys_area))
        + bytes(20 * n)
        + b"".join(struct.pack("<I", r) for r in restarts)
        + keys_area
    )


@pytest.mark.parametrize(
    "keys",
    [
        b"\x00\x03ab",  # key runs past the area
        b"\x01\x01a",  # restart key shares bytes
        b"\x80\x00\x01a",  # non-minimal varint
        b"\x00\x81\x80\x01",  # three-byte varint
        b"\x00\x81\x20",  # varint above 4096 (4097)
        b"\x00\x00",  # zero-length key
        b"\x00",  # ends inside a varint
    ],
)
def test_bad_keys_in_root(keys: bytes) -> None:
    root = table(keys, 1, [0])
    d = header(length=64 + len(root), root_len=len(root), root_crc=crc32c(root)) + root
    with pytest.raises(corfs.CorruptError):
        a = corfs.Archive.open_remote(BytesSource(bytes(d)))
        a.stat("a")


def test_restart_offset_out_of_range() -> None:
    root = table(b"\x00\x01a", 1, [1000])
    d = header(length=64 + len(root), root_len=len(root), root_crc=crc32c(root)) + root
    a = corfs.Archive.open_remote(BytesSource(bytes(d)))
    with pytest.raises(corfs.CorruptError):
        a.stat("a")


def test_file_crc_is_checked_unless_disabled(tmp_path: Path, http: RangeServer) -> None:
    """One flipped bit in a file's data, read every way (the table in docs/design.md 5)."""
    t = Tree()
    t.add_file("f", b"hello world")
    data = bytearray(pack(t, tmp_path / "f.corfs").read_bytes())
    i = data.index(b"hello world")
    data[i] ^= 0x20
    path = tmp_path / "bad.corfs"
    path.write_bytes(data)

    def over_http(p: Path, *, verify_files: bool = True) -> corfs.Archive:
        return corfs.Archive.open_url(http.url(p), verify_files=verify_files)

    for opener in (corfs.Archive.open_mapped, corfs.Archive.open_unmapped, over_http):
        with opener(path) as a:
            with pytest.raises(corfs.CorruptError):
                a.get("f")
            f = a.open_file("f")
            assert f is not None
            with f:
                with pytest.raises(corfs.CorruptError):
                    f.read()
                # Not detected, by contract: the CRC covers the whole file, so a read of
                # part of it has nothing to be checked against.
                assert f.read_at(1, 4) == b"ello"
        # Not detected, by contract: the caller turned file checks off, for instance
        # to skip the CRC's cost on data it trusts.
        with opener(path, verify_files=False) as a:
            assert a.get("f") == b"Hello world"
            f = a.open_file("f")
            assert f is not None
            with f:
                assert f.read() == b"Hello world"
