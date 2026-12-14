"""HTTP and positioned reads: request counts, misbehaving servers, threads, lifetimes
and the CRC implementations."""

from __future__ import annotations

import inspect
import os
import random
import shutil
import threading
from pathlib import Path

import pytest
from helpers import CountingSource, RangeServer, Tree, pack, range_server
from test_fixtures import FIXTURES

import corfs
from corfs import _core, _crc
from corfs import _format as F


def tile_tree(n: int = 16) -> Tree:
    """Tiles of 2-4 KB in `tiles/z/x/y.png` (like the Rust request-count tests)."""
    rng = random.Random(5)
    t = Tree()
    for x in range(n):
        for y in range(n):
            t.add_file(f"tiles/14/{x}/{y}.png", rng.randbytes(rng.randint(2000, 4000)))
    t.add_file("readme.txt", b"tiles\n")
    return t


def counted(
    path: Path, prefix_bytes: int = 64 * 1024
) -> tuple[corfs.Archive, list[tuple[int, int]]]:
    log: list[tuple[int, int]] = []
    source = CountingSource(corfs.FileSource(path), log)
    a = corfs.Archive.open_remote(source, prefix_bytes=prefix_bytes)
    return a, log


def test_request_counts(tmp_path: Path) -> None:
    """The counts of ``docs/design.md`` section 5 for the Rust reader: open = 1 request
    when the root is at the front within the first 64 KiB, an uncached file = block +
    body, a cached one = body only, stat of a file = one block."""
    path = pack(tile_tree(), tmp_path / "tiles.corfs")
    a, log = counted(path)
    assert len(log) == 1  # header and root in the first 64 KiB
    log.clear()
    assert a.get("tiles/14/3/4.png") is not None
    assert len(log) == 2  # index block + body
    log.clear()
    assert a.get("tiles/14/3/5.png") is not None
    assert len(log) == 1  # block cached
    log.clear()
    assert a.stat("tiles/14/9/9.png") is not None
    assert len(log) == 0  # same (only) block
    a.close()

    a, log = counted(path)
    log.clear()
    assert a.stat("tiles/14/9/9.png") is not None
    assert len(log) == 1
    f = a.open_file("tiles/14/9/9.png")
    assert f is not None
    assert len(log) == 1  # opening a file reads nothing more
    f.read_at(10, 100)
    assert len(log) == 2  # each read is one request
    f.close()
    log.clear()
    assert len(a.read_dir("tiles/14/2")) == 16
    assert len(log) == 0
    a.close()


def test_request_counts_root_at_the_end(tmp_path: Path) -> None:
    # The golden fixture keeps its root at the end: one more read to open when the
    # first read does not reach it (the fixtures are smaller than the default prefix).
    a, log = counted(FIXTURES / "v1.corfs", prefix_bytes=1024)
    assert len(log) == 2
    a.close()
    a, log = counted(FIXTURES / "v1-front-root.corfs", prefix_bytes=1024)
    assert len(log) == 1
    a.close()


def test_small_prefix_needs_a_second_read(tmp_path: Path) -> None:
    path = pack(tile_tree(4), tmp_path / "small.corfs")
    a, log = counted(path, prefix_bytes=64)
    assert len(log) == 2
    assert a.get("readme.txt") == b"tiles\n"
    a.close()


def test_whole_archive_in_the_first_read_is_reused(tmp_path: Path) -> None:
    """An archive no longer than the first read is read from it: ``open`` + ``get`` is
    one request (it was three: head, index block, body) and nothing more is fetched.
    One byte less in the first read and blocks and bodies are fetched as before."""
    t = Tree()
    t.add_file("a.txt", b"hello!\n")
    t.add_file("d/b", b"bb")
    path = pack(t, tmp_path / "t.corfs")
    size = path.stat().st_size
    a, log = counted(path)
    assert a.get("a.txt") == b"hello!\n"
    assert [e.name for e in a.read_dir("d")] == ["b"]
    assert a.stat("d/b") is not None
    f = a.open_file("d/b")
    assert f is not None
    assert f.read_at(0, 2) == b"bb"
    f.close()
    assert len(log) == 1
    a.close()
    for prefix, gets in ((size, 0), (size - 1, 2)):
        a, log = counted(path, prefix_bytes=prefix)
        log.clear()
        assert a.get("d/b") == b"bb"
        assert len(log) == gets, prefix
        a.close()


def test_listing_ends_without_the_block_past_the_range(tmp_path: Path) -> None:
    """One entry per block: listing the files of ``b`` reads the block where the range
    starts and ``b/f``'s, but not ``c/f``'s, whose root key already shows that the range
    has ended (``A`` of the Rust test is ``0`` here: the source tree is written to a
    file system that may fold case)."""
    t = Tree()
    for p in ("0", "a", "b/f", "c/f"):
        t.add_file(p, p.encode())
    path = pack(t, tmp_path / "t.corfs", block_size=1)
    a, log = counted(path, prefix_bytes=64)
    log.clear()
    assert [e.name for e in a.list("b", kinds=corfs.ListKinds.FILES)] == ["f"]
    assert len(log) == 2  # was 3
    a.close()


def test_http_counts_and_reads(tmp_path: Path, http: RangeServer) -> None:
    path = pack(tile_tree(), tmp_path / "tiles.corfs")
    before = http.count()
    with corfs.Archive.open_url(http.url(path)) as a:
        assert http.count() - before == 1
        assert a.get("tiles/14/0/0.png") is not None
        assert http.count() - before == 3
        assert a.get("readme.txt") == b"tiles\n"
        assert http.count() - before == 4


def test_http_keeps_connections(tmp_path: Path) -> None:
    """Requests share one connection (one per request ran the test runner out of local
    ports on Windows); one the server dropped while idle is replaced without a failed
    read or an extra request; redirects are followed."""
    t = tile_tree()
    path = pack(t, tmp_path / "tiles.corfs")
    names = [p for p in t.files if p.startswith("tiles/")][:40]
    with range_server(tmp_path) as s:
        url = s.url(path)

        def run(u: str) -> tuple[int, int]:
            """Requests and connections the server saw for reading every name."""
            before = (s.count(), s.connections)
            with corfs.Archive.open_url(u) as a:
                for p in names:
                    assert a.get(p) == t.files[p]
            return s.count() - before[0], s.connections - before[1]

        requests, connections = run(url)
        assert requests > len(names)
        assert connections == 1

        s.mode = "drop"
        assert run(url) == (requests, requests)  # a new connection for every request
        s.mode = "ok"

        # Each request is redirected once, on the same connection.
        assert run(url.replace("/tiles.corfs", "/redirect/tiles.corfs")) == (2 * requests, 1)


def test_http_errors(tmp_path: Path) -> None:
    path = pack(tile_tree(4), tmp_path / "t.corfs")
    with range_server(tmp_path) as s:
        with pytest.raises(corfs.RemoteError) as e:
            corfs.Archive.open_url(s.url(tmp_path / "missing.corfs"))
        assert e.value.status == 404

        for mode in ["norange", "short", "wrongrange"]:
            s.mode = mode
            with pytest.raises(corfs.RemoteError):
                corfs.Archive.open_url(s.url(path))

        s.mode = "ok"
        # The header only at open: the archive would otherwise arrive whole, and the
        # get would need no response to compare.
        a = corfs.Archive.open_url(s.url(path), prefix_bytes=64)
        s.mode = "changed"  # the object's length differs from one response to the next
        with pytest.raises(corfs.RemoteError):
            a.get("readme.txt")
        s.mode = "ok"
        a.close()

        s.mode = "sleep"
        with pytest.raises(corfs.RemoteError):
            corfs.Archive.open_url(s.url(path), timeout=0.3)
        s.mode = "ok"

        (tmp_path / "empty").write_bytes(b"")
        with pytest.raises(corfs.CorruptError):
            corfs.Archive.open_url(s.url(tmp_path / "empty"))
        (tmp_path / "text").write_bytes(b"hello" * 100)
        with pytest.raises(corfs.CorruptError):
            corfs.Archive.open_url(s.url(tmp_path / "text"))
        # Truncated on the server: the length in the header disagrees.
        (tmp_path / "cut.corfs").write_bytes(path.read_bytes()[:-1])
        with pytest.raises(corfs.CorruptError):
            corfs.Archive.open_url(s.url(tmp_path / "cut.corfs"))

    with pytest.raises(ValueError):
        corfs.Archive.open_url("ftp://example.com/a.corfs")


def test_http_does_not_mix_versions(tmp_path: Path) -> None:
    """A file read in parts while the archive is replaced by one of the same length
    fails rather than returning ``AAAABBBB``: the first response's ETag is sent back as
    ``If-Match`` (when strong) and compared on every response, as the length is."""
    one, two = Tree(), Tree()
    one.add_file("f", b"AAAAAAAA")
    two.add_file("f", b"BBBBBBBB")
    a_bytes = pack(one, tmp_path / "a.corfs").read_bytes()
    b_bytes = pack(two, tmp_path / "b.corfs").read_bytes()
    assert len(a_bytes) == len(b_bytes)
    served = tmp_path / "served.corfs"

    with range_server(tmp_path) as s:

        def replaced(etag: str | None, new_etag: str | None, new: bytes) -> corfs.RemoteError:
            """Reads the first half, replaces the archive, and returns the error the
            second half raises."""
            served.write_bytes(a_bytes)
            s.etag = etag
            s.if_match.clear()
            # A prefix of only the header, so that the reads after the first one are
            # requests of their own (the whole archive would fit in the default one).
            with corfs.Archive.open_url(s.url(served), prefix_bytes=64) as a:
                f = a.open_file("f")
                assert f is not None
                with f:
                    assert f.read_at(0, 4) == b"AAAA"
                    served.write_bytes(new)
                    s.etag = new_etag
                    with pytest.raises(corfs.RemoteError) as e:
                        f.read_at(4, 4)
            return e.value

        # A strong tag is sent back on every request after the first.
        e = replaced('"A"', '"B"', b_bytes)
        assert e.status == 412
        assert len(s.if_match) >= 3
        assert s.if_match[0] is None and set(s.if_match[1:]) == {'"A"'}

        # A server that ignores If-Match: the response's tag tells.
        s.check_if_match = False
        e = replaced('"A"', '"B"', b_bytes)
        assert e.status is None and "ETag" in str(e)
        # A weak tag is not sent (If-Match compares strongly) but still compared.
        e = replaced('W/"A"', 'W/"B"', b_bytes)
        assert "ETag" in str(e)
        assert len(s.if_match) >= 3 and set(s.if_match) == {None}
        # A tag that disappears, or appears, is a change too.
        assert "ETag" in str(replaced('"A"', None, b_bytes))
        assert "ETag" in str(replaced(None, '"B"', b_bytes))
        s.check_if_match = True
        # The same tag but another length.
        assert "length" in str(replaced('"A"', '"A"', a_bytes + b"x"))

        # Without tags, reading works as before and sends no If-Match.
        served.write_bytes(a_bytes)
        s.etag = None
        s.if_match.clear()
        with corfs.Archive.open_url(s.url(served), prefix_bytes=64) as a:
            f = a.open_file("f")
            assert f is not None
            with f:
                assert f.read_at(0, 4) + f.read_at(4, 4) == b"AAAAAAAA"
            assert a.get("f") == b"AAAAAAAA"
        assert len(s.if_match) >= 3 and set(s.if_match) == {None}


def root_length(path: Path) -> int:
    data = path.read_bytes()
    return F.parse_header(data[: F.HEADER_LEN], len(data)).root.length


def test_max_root_bytes_default() -> None:
    # The same as `RemoteOptions::default().max_root_bytes` in
    # crates/corfs/src/remote.rs (256 << 20), which `corfs pack` warns about.
    assert _core.DEFAULT_MAX_ROOT_BYTES == 256 * 2**20
    A = corfs.Archive
    for f in (A.open_unmapped, A.open_url, A.open_remote, A.open_collection_unmapped,
              A.open_collection_url, A.open_collection_remote):  # fmt: skip
        assert inspect.signature(f).parameters["max_root_bytes"].default == 256 * 2**20
    # A mapping holds no copy of the root, so it has no limit to set.
    for m in (A.open_mapped, A.open_collection_mapped):
        assert "max_root_bytes" not in inspect.signature(m).parameters


@pytest.mark.parametrize("mode", ["unmapped", "http", "remote"])
def test_max_root_bytes(tmp_path: Path, http: RangeServer, mode: str) -> None:
    """A root larger than ``max_root_bytes`` is refused with a message that names the
    argument; one of exactly that size opens. A mapping opens regardless."""
    path = tmp_path / "v1.corfs"
    shutil.copyfile(FIXTURES / "v1.corfs", path)
    n = root_length(path)

    def open_(limit: int) -> corfs.Archive:
        if mode == "unmapped":
            return corfs.Archive.open_unmapped(path, max_root_bytes=limit)
        if mode == "http":
            return corfs.Archive.open_url(http.url(path), max_root_bytes=limit)
        return corfs.Archive.open_remote(corfs.FileSource(path), max_root_bytes=limit)

    with pytest.raises(corfs.CorruptError, match=f"root table is {n} bytes.*max_root_bytes"):
        open_(n - 1)
    for limit in (n, n + 1):
        with open_(limit) as a:
            assert a.get("a.txt") == b"a\n"
    with corfs.Archive.open_mapped(path) as a:
        assert a.get("a.txt") == b"a\n"


def test_missing_and_not_corfs_files(tmp_path: Path) -> None:
    for opener in (corfs.Archive.open_mapped, corfs.Archive.open_unmapped):
        with pytest.raises(corfs.NotFoundError):
            opener(tmp_path / "missing.corfs")
        with pytest.raises(FileNotFoundError):  # also the built-in type
            opener(tmp_path / "missing.corfs")
        (tmp_path / "empty").write_bytes(b"")
        with pytest.raises(corfs.CorruptError):
            opener(tmp_path / "empty")


@pytest.mark.parametrize("mode", ["mapped", "unmapped", "http"])
def test_threads(tmp_path: Path, http: RangeServer, mode: str) -> None:
    t = tile_tree(8)
    path = pack(t, tmp_path / "t.corfs", block_size=1024)
    if mode == "mapped":
        a = corfs.Archive.open_mapped(path)
    elif mode == "unmapped":
        a = corfs.Archive.open_unmapped(path, cache_bytes=4096)  # evicts constantly
    else:
        a = corfs.Archive.open_url(http.url(path))
    shared = a.open_file("tiles/14/1/1.png")
    assert shared is not None
    whole = t.files["tiles/14/1/1.png"]
    errors: list[BaseException] = []

    def work(seed: int) -> None:
        rng = random.Random(seed)
        try:
            items = list(t.files.items())
            rng.shuffle(items)
            for p, data in items[:40]:
                assert a.get(p) == data
                assert a.stat(p) == corfs.Stat(corfs.Kind.FILE, len(data))
                off = rng.randrange(len(whole))
                assert shared.read_at(off, 50) == whole[off : off + 50]
            assert len(a.read_dir("tiles/14")) == 8
        except BaseException as e:
            errors.append(e)

    threads = [threading.Thread(target=work, args=(i,)) for i in range(8)]
    for th in threads:
        th.start()
    for th in threads:
        th.join()
    shared.close()
    a.close()
    assert not errors, errors


@pytest.mark.parametrize("mapped", [True, False])
def test_lifetimes(tmp_path: Path, mapped: bool) -> None:
    t = Tree()
    t.add_file("f", b"0123456789")
    path = pack(t, tmp_path / "l.corfs")
    a = corfs.Archive.open_mapped(path) if mapped else corfs.Archive.open_unmapped(path)
    f = a.open_file("f")
    assert f is not None
    a.close()
    a.close()  # twice is fine
    assert a.closed
    with pytest.raises(ValueError):
        a.get("f")
    assert f.read() == b"0123456789"  # the file keeps its archive
    if mapped:
        view = f.getbuffer()
        f.close()
        assert bytes(view[2:5]) == b"234"  # the view outlives the file and the archive
        view.release()
    else:
        with pytest.raises(corfs.UnsupportedError):
            f.getbuffer()
        f.close()
    with pytest.raises(ValueError):
        f.read()
    # Everything is released: the file can be deleted, also on Windows.
    os.remove(path)


def test_view_alive_when_archive_closes(tmp_path: Path) -> None:
    t = Tree()
    t.add_file("f", b"abc")
    path = pack(t, tmp_path / "v.corfs")
    with corfs.Archive.open_mapped(path) as a:
        f = a.open_file("f")
        assert f is not None
        view = f.getbuffer()
        f.close()
    assert view.readonly
    assert bytes(view) == b"abc"
    del view


def test_crc_implementations() -> None:
    assert _crc.crc32c_python(b"123456789") == 0xE3069283
    assert _crc.crc32c_python(b"") == 0
    assert _crc.crc32c(b"123456789") == 0xE3069283
    data = random.Random(3).randbytes(10000)
    whole = _crc.crc32c_python(data)
    assert _crc.crc32c_python(data[5000:], _crc.crc32c_python(data[:5000])) == whole
    assert _crc.crc32c(memoryview(data)) == whole
    if _crc.crc32c_accelerated is None:
        pytest.skip("no CRC-32C extension installed (crc32c or google-crc32c)")
    for n in [0, 1, 7, 8, 63, 64, 1000, 10000]:
        assert _crc.crc32c_accelerated(data[:n], 0) == _crc.crc32c_python(data[:n])
    assert _crc.crc32c_accelerated(data[5000:], _crc.crc32c_python(data[:5000])) == whole
    assert corfs.CRC32C_IMPLEMENTATION in ("crc32c", "google-crc32c")
