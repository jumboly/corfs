"""One opened archive: header, root table, index blocks and file bytes, with lookups
and prefix scans over them (``spec/format.md`` sections 3 to 6).

An archive is read either from a memory mapping or from a :class:`RangeSource`. With
a mapping, index blocks are parsed in place and not CRC-checked (the spec leaves that
to a full verification, and a local lookup should not hash 64 KiB); with a source,
every block is CRC-checked when fetched and then kept in a bounded cache.
"""

from __future__ import annotations

import contextlib
import mmap
import os
import threading
from collections import OrderedDict
from collections.abc import Iterator

from . import _format as F
from ._errors import CorfsIOError, CorruptError, NotFoundError
from ._source import RangeSource

DEFAULT_CACHE_BYTES = 64 * 2**20
DEFAULT_PREFIX_BYTES = 64 * 1024
COLLECTION_PREFIX_BYTES = 16 * 1024
# The spec sets no limit on the root table, but lets readers set one (section 4.5);
# a reader that is not mapped holds the root in memory while open, and the limit stops
# a damaged header from asking for an absurd allocation. The same default as the Rust
# reader (`RemoteOptions::max_root_bytes`), so that the warning of `corfs pack` and
# `corfs merge` about a root over it holds for both.
DEFAULT_MAX_ROOT_BYTES = 256 * 2**20


class BlockCache:
    """Index blocks of one or more archives, bounded by their total size, least
    recently used evicted first. Thread-safe."""

    def __init__(self, max_bytes: int = DEFAULT_CACHE_BYTES) -> None:
        self.max_bytes = max_bytes
        self._items: OrderedDict[tuple[int, int], tuple[F.Table, int]] = OrderedDict()
        self._bytes = 0
        self._lock = threading.Lock()
        self._next_id = 0

    def new_id(self) -> int:
        """A key prefix for one archive; reopening a collection's archive reuses its id."""
        with self._lock:
            self._next_id += 1
            return self._next_id

    def get(self, key: tuple[int, int]) -> F.Table | None:
        with self._lock:
            item = self._items.get(key)
            if item is None:
                return None
            self._items.move_to_end(key)
            return item[0]

    def put(self, key: tuple[int, int], table: F.Table, size: int) -> None:
        with self._lock:
            if key in self._items or size > self.max_bytes:
                return
            self._items[key] = (table, size)
            self._bytes += size
            while self._bytes > self.max_bytes:
                _, (_, s) = self._items.popitem(last=False)
                self._bytes -= s


class Core:
    """An opened archive. Shared by the :class:`Archive` that opened it, the files
    opened from it and (in a collection) the slot that holds it; the underlying file,
    mapping or source is closed when the last of them lets go (reference counted, so
    that closing an archive never pulls the bytes from under another thread or an
    open file)."""

    def __init__(
        self,
        header: F.Header,
        root: F.Table,
        *,
        mm: mmap.mmap | None,
        source: RangeSource | None,
        cache: BlockCache | None,
        cache_id: int,
        verify_files: bool,
        whole: bytes | None = None,
    ) -> None:
        self.header = header
        self.root = root
        self.ci = header.case_insensitive
        self.mm = mm
        self.source = source
        self.cache = cache
        self.cache_id = cache_id
        self.verify_files = verify_files
        # The whole archive when the open's first read returned all of it (at most
        # ``prefix_bytes``): later reads come from here instead of the source, with the
        # same checks. Blocks read from it are still cached, within the cache's budget.
        self.whole = whole
        self._count = 1
        self._lock = threading.Lock()

    # ---- lifetime -----------------------------------------------------------------

    def acquire(self) -> Core:
        with self._lock:
            if self._count == 0:
                raise ValueError("archive is closed")
            self._count += 1
        return self

    def release(self) -> None:
        with self._lock:
            self._count -= 1
            last = self._count == 0
        if last:
            self._close()

    def _close(self) -> None:
        if self.mm is not None:
            # A memoryview from CorfsFile.getbuffer() may still be alive (BufferError).
            # The view keeps the mapping object alive, and dropping our reference lets it
            # be unmapped when the last view goes.
            with contextlib.suppress(BufferError):
                self.mm.close()
            self.mm = None
        if self.source is not None:
            close = getattr(self.source, "close", None)
            if close is not None:
                close()

    # ---- raw reads ----------------------------------------------------------------

    def read(self, offset: int, length: int) -> bytes:
        """``length`` bytes at ``offset``, which the caller has checked against the archive."""
        if self.mm is not None:
            return self.mm[offset : offset + length]
        return self._fetch(offset, length)

    def _fetch(self, offset: int, length: int) -> bytes:
        if self.whole is not None:
            return self.whole[offset : offset + length]
        assert self.source is not None
        return self.source.read_range(offset, length)

    def file_bytes(self, ext: F.Extent) -> bytes:
        data = self.read(ext.offset, ext.length)
        if self.verify_files:
            F.check_crc(data, ext.crc32c, "file")
        return data

    def check_file_extent(self, ext: F.Extent) -> None:
        F.check_extent(ext, self.header.archive_length, "file")

    # ---- index --------------------------------------------------------------------

    def block(self, j: int) -> F.Table:
        ext = self.root.extent(j)
        F.check_extent(ext, self.header.archive_length, "index block")
        if ext.length > F.MAX_BLOCK_LEN:
            raise CorruptError(f"index block {j} is larger than 16 MiB")
        if self.mm is not None:
            return F.Table(self.mm, ext.offset, ext.length)
        assert self.cache is not None and self.source is not None
        key = (self.cache_id, j)
        table = self.cache.get(key)
        if table is None:
            data = self._fetch(ext.offset, ext.length)
            F.check_crc(data, ext.crc32c, "index block")
            table = F.Table(data, 0, ext.length)
            self.cache.put(key, table, ext.length)
        return table

    def find_exact(self, q: bytes) -> tuple[F.Table, int] | None:
        """The entry whose key is ``q`` (section 5): it can only be in the last block
        whose first key is ``<= q``, so one block is read."""
        j, rk = self.root.lower_bound(q)
        if rk != q:
            j -= 1
        if j < 0:
            return None
        blk = self.block(j)
        i, key = blk.lower_bound(q)
        return (blk, i) if key == q else None

    def find_unique_prefix(self, q: bytes) -> tuple[bytes, F.Table, int] | None:
        """The entry whose key begins with ``q``, of which there is at most one (section 6.4).

        If root key ``j`` (the first ``>= q``) begins with ``q`` it is the answer and only
        block ``j`` is read; otherwise the answer can only be in block ``j - 1`` (section 5).
        """
        j, rk = self.root.lower_bound(q)
        if rk is not None and rk.startswith(q):
            return rk, self.block(j), 0
        if j == 0:
            return None
        blk = self.block(j - 1)
        i, key = blk.lower_bound(q)
        if key is not None and key.startswith(q):
            return key, blk, i
        return None

    def lookup(self, p: bytes, kind: int) -> tuple[bytes, F.Table, int] | None:
        """``(stored key, block, index)`` of the file or directory entry for path ``p``."""
        q = F.entry_key(p, kind, self.ci)
        if self.ci:
            return self.find_unique_prefix(q)
        found = self.find_exact(q)
        return None if found is None else (q, found[0], found[1])

    def scan(self, start: bytes, prefix: bytes) -> Iterator[tuple[bytes, F.Table, int]]:
        """Entries with keys ``>= start`` that begin with ``prefix``, in key order
        (``start`` itself begins with ``prefix``). Uses the archive-wide lower bound of
        section 5, so only one block is read to find the first entry."""
        root = self.root
        j, rk = root.lower_bound(start)
        bj = j
        blk: F.Table | None = None
        i = 0
        if j > 0:
            cand = self.block(j - 1)
            ci, ckey = cand.lower_bound(start)
            if ckey is not None:
                blk, bj, i = cand, j - 1, ci
        if blk is None:
            if rk is None or not rk.startswith(prefix):
                return  # the first key >= start is root key j, or there is none
            blk, bj, i = self.block(j), j, 0
        # Blocks are visited in order and each is finite, so this ends even on damaged input.
        while True:
            for idx, key in blk.keys_from(i):
                if not key.startswith(prefix):
                    return
                yield key, blk, idx
            bj += 1
            # Root key `bj` is block `bj`'s first key and is past `start` here: if it
            # does not begin with `prefix`, neither does any key from it on (section 5),
            # so the block need not be fetched to find that out.
            if bj >= root.n or not root.key(bj).startswith(prefix):
                return
            blk, i = self.block(bj), 0


def open_mapped(path: str | os.PathLike[str], *, verify_files: bool, cache_id: int = 0) -> Core:
    p = os.fspath(path)
    try:
        with open(p, "rb") as f:
            size = os.fstat(f.fileno()).st_size
            if size == 0:
                raise CorruptError(f"{p}: empty file, not a CORFS archive")
            # The mapping keeps its own handle, so the file object can be closed now.
            mm = mmap.mmap(f.fileno(), 0, access=mmap.ACCESS_READ)
    except FileNotFoundError as e:
        raise NotFoundError(f"{p}: no such file") from e
    except CorruptError:
        raise
    except (OSError, ValueError) as e:
        raise CorfsIOError(f"{p}: {e}") from e
    try:
        header = F.parse_header(mm[: F.HEADER_LEN], size)
        r = header.root
        data = mm[r.offset : r.offset + r.length]
        F.check_crc(data, r.crc32c, "root table")
        root = F.Table(mm, r.offset, r.length)
    except BaseException:
        mm.close()
        raise
    return Core(
        header, root, mm=mm, source=None, cache=None, cache_id=cache_id, verify_files=verify_files
    )


def open_source(
    source: RangeSource,
    *,
    prefix_bytes: int,
    max_root_bytes: int,
    cache: BlockCache,
    cache_id: int,
    verify_files: bool,
) -> Core:
    """Open with one read of the first ``prefix_bytes`` (header, and the root too when
    the writer put it at the front and it fits), plus one read of the root otherwise."""
    try:
        head = source.read_head(max(prefix_bytes, F.HEADER_LEN))
        size = source.size()
        if size is None and len(head) < max(prefix_bytes, F.HEADER_LEN):
            size = len(head)  # a short head is the whole object
        header = F.parse_header(head[: F.HEADER_LEN], size)
        if size is None and len(head) < min(prefix_bytes, header.archive_length):
            raise CorruptError("archive is shorter than its header says")
        r = header.root
        # Checked before fetching it, so that a damaged or hostile header cannot make
        # us download and hold an arbitrarily large root.
        if r.length > max_root_bytes:
            raise CorruptError(
                f"root table is {r.length} bytes, over the limit of {max_root_bytes}"
                " (raise it with max_root_bytes)"
            )
        if r.offset + r.length <= len(head):
            data = head[r.offset : r.offset + r.length]
        else:
            data = source.read_range(r.offset, r.length)
        F.check_crc(data, r.crc32c, "root table")
        root = F.Table(data, 0, r.length)
    except BaseException:
        close = getattr(source, "close", None)
        if close is not None:
            close()
        raise
    # A small archive arrives whole with the first read: keep it rather than ask the
    # source again for its blocks and files.
    whole = head if len(head) == header.archive_length else None
    return Core(
        header,
        root,
        mm=None,
        source=source,
        cache=cache,
        cache_id=cache_id,
        verify_files=verify_files,
        whole=whole,
    )


def is_dir(core: Core, p: bytes) -> bool:
    return p == b"" or core.lookup(p, F.KIND_DIR) is not None


def children(
    core: Core, d: bytes, files: bool, dirs: bool, after: tuple[bytes, int] | None
) -> Iterator[tuple[int, bytes, int]]:
    """``(kind byte, stored name, size)`` of the children of directory ``d``: files, then
    directories, each in key order; with ``after = (name, kind byte)``, only those
    after that item in this order (``spec/format.md`` section 6.5)."""
    base = F.dir_prefix(d, core.ci)
    for kind, wanted in ((F.KIND_FILE, files), (F.KIND_DIR, dirs)):
        if not wanted:
            continue
        prefix = base + bytes((kind,))
        start = prefix
        if after is not None:
            a_name, a_kind = after
            if a_kind == F.KIND_DIR and kind == F.KIND_FILE:
                continue
            if a_kind == kind:
                # The smallest key after every key of name `a`: `a 00` for exact names;
                # for folded names, past every key that starts with `fold(a) FE`.
                start = prefix + (F.fold(a_name) + b"\xff" if core.ci else a_name + b"\x00")
        n = len(prefix)
        for key, blk, i in core.scan(start, prefix):
            name = F.name_of(key[n:], core.ci)
            size = blk.extent(i).length if kind == F.KIND_FILE else 0
            yield kind, name, size
