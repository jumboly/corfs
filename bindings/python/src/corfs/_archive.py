"""The public reading API: :class:`Archive` and :class:`CorfsFile`."""

from __future__ import annotations

import builtins
import enum
import io
import os
from collections.abc import Callable, Iterator
from typing import Any, NamedTuple, Protocol

from . import _core as C
from . import _format as F
from ._errors import NotFoundError, UnsupportedError
from ._source import FileSource, HttpSource, RangeSource

DEFAULT_MAX_OPEN_ARCHIVES = 128


class Kind(enum.IntEnum):
    """What a path is. The values match the C ABI's ``CORFS_KIND_*``."""

    FILE = 1
    DIR = 2


class ListKinds(enum.IntFlag):
    """What :meth:`Archive.list` returns. The values match the C ABI's ``CORFS_LIST_*``."""

    FILES = 1
    DIRS = 2
    ALL = 3


class Stat(NamedTuple):
    kind: Kind
    size: int
    """Length in bytes of a file; 0 for a directory."""


class Entry(NamedTuple):
    """A child of a directory, as listed."""

    name: str
    """The name as spelled in the archive (in a case-insensitive archive, its stored spelling)."""
    kind: Kind
    size: int
    """Length in bytes of a file; 0 for a directory."""


class Row(NamedTuple):
    """One row of a collection manifest (``spec/collection.md`` section 3)."""

    path: str
    archive: str
    size: int
    root_crc32c: int


_KIND_BYTE = {Kind.FILE: F.KIND_FILE, Kind.DIR: F.KIND_DIR}
_BYTE_KIND = {F.KIND_FILE: Kind.FILE, F.KIND_DIR: Kind.DIR}


class Backend(Protocol):
    """What :class:`Archive` needs from a single archive or a collection.

    Paths are valid UTF-8 archive paths (or ``b""``) as bytes. ``file`` returns an
    acquired :class:`~corfs._core.Core` that the caller must release.
    """

    case_insensitive: bool

    def stat(self, p: bytes) -> Stat | None: ...

    def stored_path(self, p: bytes) -> bytes | None: ...

    def file(self, p: bytes) -> tuple[C.Core, F.Extent] | None: ...

    def children(
        self, d: bytes, files: bool, dirs: bool, after: tuple[bytes, int] | None
    ) -> Iterator[tuple[int, bytes, int]]: ...

    def close(self) -> None: ...


class SingleBackend:
    """One archive."""

    def __init__(self, core: C.Core) -> None:
        self.core = core
        self.case_insensitive = core.ci

    def _use(self) -> C.Core:
        return self.core.acquire()

    def stat(self, p: bytes) -> Stat | None:
        core = self._use()
        try:
            return stat_in(core, p)
        finally:
            core.release()

    def stored_path(self, p: bytes) -> bytes | None:
        core = self._use()
        try:
            return stored_path_in(core, p, b"", 0)
        finally:
            core.release()

    def file(self, p: bytes) -> tuple[C.Core, F.Extent] | None:
        core = self._use()
        try:
            found = core.lookup(p, F.KIND_FILE) if p else None
            if found is None:
                core.release()
                return None
            _, blk, i = found
            ext = blk.extent(i)
            core.check_file_extent(ext)
        except BaseException:
            core.release()
            raise
        return core, ext

    def children(
        self, d: bytes, files: bool, dirs: bool, after: tuple[bytes, int] | None
    ) -> Iterator[tuple[int, bytes, int]]:
        core = self._use()
        try:
            produced = False
            for item in C.children(core, d, files, dirs, after):
                produced = True
                yield item
            # An empty listing does not tell an empty directory from a missing one.
            if not produced and not C.is_dir(core, d):
                raise NotFoundError(f"{d.decode('utf-8')}: no such directory")
        finally:
            core.release()

    def close(self) -> None:
        self.core.release()


def stat_in(core: C.Core, p: bytes) -> Stat | None:
    """What ``p`` is in one archive. The file key is looked up first, so that the usual
    "stat, then read" of a file reads one index block in all."""
    if p == b"":
        return Stat(Kind.DIR, 0)
    found = core.lookup(p, F.KIND_FILE)
    if found is not None:
        _, blk, i = found
        return Stat(Kind.FILE, blk.extent(i).length)
    if core.lookup(p, F.KIND_DIR) is not None:
        return Stat(Kind.DIR, 0)
    return None


def stored_path_in(core: C.Core, p: bytes, known: bytes, known_parts: int) -> bytes | None:
    """The stored spelling of ``p`` in one archive, or ``None`` if nothing is there.

    ``known`` is the stored spelling of the first ``known_parts`` components (already
    known by the caller, e.g. from a collection's rows). In a case-insensitive archive
    each further ancestor's spelling comes from its own directory entry (section 6.4).
    """
    if not core.ci:
        return p if stat_in(core, p) is not None else None
    if p == b"":
        return b""
    parts = p.split(b"/")
    out = [known] if known_parts else []
    for k in range(known_parts, len(parts)):
        sub = b"/".join(parts[: k + 1])
        last = k == len(parts) - 1
        found = core.lookup(sub, F.KIND_FILE) if last else None
        if found is None:
            found = core.lookup(sub, F.KIND_DIR)
        if found is None:
            return None
        key = found[0]
        kind_pos = len(F.dir_prefix(b"/".join(parts[:k]), True)) if k else 0
        out.append(F.name_of(key[kind_pos + 1 :], True))
    return b"/".join(out)


class CorfsFile(io.RawIOBase):
    """A read-only, seekable file in an archive.

    ``read``/``seek`` use a position and are for one thread at a time; ``read_at``
    has no position and may be called from several threads at once. The file keeps
    its archive open, so it stays readable after the archive is closed.

    For an archive that is not memory-mapped every read is one positioned read or
    range request; wrap the file in ``io.BufferedReader`` for many small reads. A read
    that covers the whole file at once is checked against the file's CRC-32C (when
    file checks are on); partial reads cannot be.
    """

    def __init__(self, core: C.Core, ext: F.Extent, name: str) -> None:
        super().__init__()
        self._core: C.Core | None = core
        self._ext = ext
        self._pos = 0
        self.name = name

    @property
    def size(self) -> int:
        return self._ext.length

    def readable(self) -> bool:
        return True

    def seekable(self) -> bool:
        return True

    def _live(self) -> C.Core:
        if self._core is None:
            raise ValueError("I/O operation on closed file")
        return self._core

    def read_at(self, offset: int, n: int) -> bytes:
        """Up to ``n`` bytes at ``offset``: exactly ``min(n, size - offset)``, so ``b""``
        only at or past the end."""
        core = self._live()
        if offset < 0:
            raise ValueError("negative offset")
        size = self._ext.length
        if n <= 0 or offset >= size:
            return b""
        if offset == 0 and n >= size:
            return core.file_bytes(self._ext)
        return core.read(self._ext.offset + offset, min(n, size - offset))

    def read(self, size: int | None = -1) -> bytes:
        if size is None or size < 0:
            return self.readall()
        data = self.read_at(self._pos, size)
        self._pos += len(data)
        return data

    def readall(self) -> bytes:
        data = self.read_at(self._pos, max(self._ext.length - self._pos, 0))
        self._pos += len(data)
        return data

    def readinto(self, b: Any) -> int:
        with memoryview(b) as view, view.cast("B") as out:
            data = self.read(len(out))
            out[: len(data)] = data
        return len(data)

    def seek(self, offset: int, whence: int = os.SEEK_SET) -> int:
        self._live()
        if whence == os.SEEK_SET:
            pos = offset
        elif whence == os.SEEK_CUR:
            pos = self._pos + offset
        elif whence == os.SEEK_END:
            pos = self._ext.length + offset
        else:
            raise ValueError(f"invalid whence {whence}")
        if pos < 0:
            raise ValueError("negative seek position")
        self._pos = pos
        return pos

    def tell(self) -> int:
        self._live()
        return self._pos

    def getbuffer(self) -> memoryview:
        """Zero-copy, read-only view of the file's bytes in the archive's memory mapping.

        Only for memory-mapped archives (:class:`UnsupportedError` otherwise). The view
        stays valid however long it is kept, even after this file and the archive are
        closed: it holds the mapping, which is unmapped only when the last view is
        released (call ``release()`` or let it be collected; on Windows the archive
        file cannot be deleted before that). Not checked against the file's CRC.
        """
        core = self._live()
        if core.mm is None:
            raise UnsupportedError("zero-copy access needs a memory-mapped archive")
        start = self._ext.offset
        with memoryview(core.mm) as whole:
            # The slice keeps the export alive after `whole` is released.
            return whole[start : start + self._ext.length]

    def close(self) -> None:
        core, self._core = self._core, None
        if core is not None:
            core.release()
        super().close()


def _check_after(after: Entry | tuple[str, Kind] | None) -> tuple[bytes, int] | None:
    if after is None:
        return None
    name, kind = after[0], after[1]
    if not isinstance(name, str):
        raise TypeError(f"after: name must be str, not {type(name).__name__}")
    # Not empty (spec/format.md section 6.5): "" would be before every name in a
    # case-sensitive archive and after every name in a case-insensitive one. Any other
    # string is a position, a name or not. A lone surrogate raises UnicodeEncodeError,
    # a ValueError.
    if not name:
        raise ValueError("after: the name to resume after is empty")
    return name.encode("utf-8"), _KIND_BYTE[Kind(kind)]


class Archive:
    """A CORFS archive, or a collection of archives read as one, opened for reading.

    Open it with one of the ``open_*`` class methods; the name says how it is read
    (memory-mapped, positioned reads, HTTP, any source), and a collection is read with
    the same methods as a single archive. Paths use ``/``, no leading ``/``, and ``""``
    is the root directory. A path that cannot be in an archive (``"a//b"``, ``"/a"``)
    is simply not found.

    All methods may be called from several threads at once. ``close()`` (or leaving a
    ``with`` block) ends the archive; files opened from it keep working until they are
    closed themselves.
    """

    def __init__(self, backend: Backend, *, mapped: bool, info: dict[str, Any]) -> None:
        # Not for direct use: the open_* methods build the backend.
        self._backend: Backend | None = backend
        self._mapped = mapped
        self._info = info

    # ---- opening ------------------------------------------------------------------

    @classmethod
    def open_mapped(cls, path: str | os.PathLike[str], *, verify_files: bool = True) -> Archive:
        """Open a local archive by memory-mapping it: the fastest way, for local disks.

        Index blocks are not CRC-checked (the header and root table are); ``get`` and
        whole-file reads check the file's CRC-32C unless ``verify_files`` is false. The
        file must not be modified or truncated while open. On a network file system use
        :meth:`open_unmapped` instead: a failed read of a mapping can kill the process.
        """
        core = C.open_mapped(path, verify_files=verify_files)
        return cls._single(core, mapped=True)

    @classmethod
    def open_unmapped(
        cls,
        path: str | os.PathLike[str],
        *,
        verify_files: bool = True,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """Open a local archive with positioned reads instead of a memory mapping.

        For archives on network file systems (NFS, SMB, EFS, ...), where a read error
        becomes an exception instead of a crash. Read like a remote archive: one read
        to open, at most one index block per lookup (CRC-checked, cached up to
        ``cache_bytes``), one read per file read. An archive whose root table is
        larger than ``max_root_bytes`` is refused (the root stays in memory while open).
        """
        return cls.open_remote(
            FileSource(path),
            verify_files=verify_files,
            cache_bytes=cache_bytes,
            max_root_bytes=max_root_bytes,
        )

    @classmethod
    def open_url(
        cls,
        url: str,
        *,
        timeout: float = 30.0,
        headers: dict[str, str] | None = None,
        verify_files: bool = True,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        prefix_bytes: int = C.DEFAULT_PREFIX_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """Open an archive over HTTP(S) Range requests (standard library only).

        One request to open (two if the root table is not in the first
        ``prefix_bytes``); a lookup fetches at most one index block (CRC-checked,
        cached); ``get`` is one more request. An archive no longer than
        ``prefix_bytes`` arrives whole with the first request and needs no more.
        ``max_root_bytes`` as for :meth:`open_unmapped`.
        """
        source = HttpSource(url, timeout=timeout, headers=headers)
        return cls.open_remote(
            source,
            verify_files=verify_files,
            cache_bytes=cache_bytes,
            prefix_bytes=prefix_bytes,
            max_root_bytes=max_root_bytes,
        )

    @classmethod
    def open_remote(
        cls,
        source: RangeSource,
        *,
        verify_files: bool = True,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        prefix_bytes: int = C.DEFAULT_PREFIX_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """Open an archive from any :class:`RangeSource` (the archive closes it when done)."""
        cache = C.BlockCache(cache_bytes)
        core = C.open_source(
            source,
            prefix_bytes=prefix_bytes,
            max_root_bytes=max_root_bytes,
            cache=cache,
            cache_id=cache.new_id(),
            verify_files=verify_files,
        )
        return cls._single(core, mapped=False)

    @classmethod
    def _single(cls, core: C.Core, *, mapped: bool) -> Archive:
        h = core.header
        info = {
            "file_count": h.file_count,
            "archive_size": h.archive_length,
            "case_insensitive": core.ci,
            "collection_rows": None,
        }
        return cls(SingleBackend(core), mapped=mapped, info=info)

    @classmethod
    def open_collection_mapped(
        cls,
        path: str | os.PathLike[str],
        *,
        verify_files: bool = True,
        max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
    ) -> Archive:
        """Open a collection manifest (``spec/collection.md``) whose archives are memory-mapped.

        Archive references are relative to the manifest's directory. Each archive is
        opened when first used and checked against its row. If the manifest names at
        most ``max_open_archives`` distinct archives, each stays open once used;
        otherwise at most that many are kept, the least recently used closed first.
        """
        from . import _collection

        base = os.path.dirname(os.path.abspath(os.fspath(path)))

        def opener(ref: str, cache_id: int, cache: C.BlockCache) -> C.Core:
            return C.open_mapped(
                os.path.join(base, *ref.split("/")), verify_files=verify_files, cache_id=cache_id
            )

        manifest = _collection.read_manifest_file(path)
        return cls._collection(manifest, opener, max_open_archives, C.DEFAULT_CACHE_BYTES, True)

    @classmethod
    def open_collection_unmapped(
        cls,
        path: str | os.PathLike[str],
        *,
        verify_files: bool = True,
        max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        prefix_bytes: int = C.COLLECTION_PREFIX_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """As :meth:`open_collection_mapped`, reading each archive as :meth:`open_unmapped`
        does. All archives share one index-block cache of ``cache_bytes``;
        ``max_root_bytes`` bounds the root table of each."""
        from . import _collection

        base = os.path.dirname(os.path.abspath(os.fspath(path)))
        manifest = _collection.read_manifest_file(path)

        def source_for(ref: str) -> RangeSource:
            return FileSource(os.path.join(base, *ref.split("/")))

        return cls._remote_collection(
            manifest,
            source_for,
            verify_files,
            max_open_archives,
            cache_bytes,
            prefix_bytes,
            max_root_bytes,
        )

    @classmethod
    def open_collection_url(
        cls,
        url: str,
        *,
        timeout: float = 30.0,
        headers: dict[str, str] | None = None,
        verify_files: bool = True,
        max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        prefix_bytes: int = C.COLLECTION_PREFIX_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """Open the manifest at ``url`` (one request) and read each archive over HTTP(S)
        at the URL its reference resolves to, with the manifest's query string
        (``spec/collection.md`` section 4)."""
        from . import _collection

        manifest = _collection.fetch_manifest(url, timeout=timeout, headers=headers)

        def source_for(ref: str) -> RangeSource:
            return HttpSource(_collection.resolve_url(url, ref), timeout=timeout, headers=headers)

        return cls._remote_collection(
            manifest,
            source_for,
            verify_files,
            max_open_archives,
            cache_bytes,
            prefix_bytes,
            max_root_bytes,
        )

    @classmethod
    def open_collection_remote(
        cls,
        manifest: bytes,
        source_for: Callable[[str], RangeSource],
        *,
        verify_files: bool = True,
        max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
        cache_bytes: int = C.DEFAULT_CACHE_BYTES,
        prefix_bytes: int = C.COLLECTION_PREFIX_BYTES,
        max_root_bytes: int = C.DEFAULT_MAX_ROOT_BYTES,
    ) -> Archive:
        """Open a collection from the manifest's bytes; ``source_for(reference)`` gives
        the :class:`RangeSource` of the archive a row refers to (resolving the
        reference against the manifest's location is up to the caller)."""
        return cls._remote_collection(
            bytes(manifest),
            source_for,
            verify_files,
            max_open_archives,
            cache_bytes,
            prefix_bytes,
            max_root_bytes,
        )

    @classmethod
    def _remote_collection(
        cls,
        manifest: bytes,
        source_for: Callable[[str], RangeSource],
        verify_files: bool,
        max_open_archives: int,
        cache_bytes: int,
        prefix_bytes: int,
        max_root_bytes: int,
    ) -> Archive:
        def opener(ref: str, cache_id: int, cache: C.BlockCache) -> C.Core:
            return C.open_source(
                source_for(ref),
                prefix_bytes=prefix_bytes,
                max_root_bytes=max_root_bytes,
                cache=cache,
                cache_id=cache_id,
                verify_files=verify_files,
            )

        return cls._collection(manifest, opener, max_open_archives, cache_bytes, False)

    @classmethod
    def _collection(
        cls,
        manifest: bytes,
        opener: Any,
        max_open_archives: int,
        cache_bytes: int,
        mapped: bool,
    ) -> Archive:
        from . import _collection

        if max_open_archives < 1:
            raise ValueError("max_open_archives must be at least 1")
        m = _collection.parse_manifest(manifest)
        backend = _collection.CollectionBackend(
            m, opener, max_open_archives, C.BlockCache(cache_bytes)
        )
        info = {
            "file_count": None,
            "archive_size": None,
            "case_insensitive": m.case_insensitive,
            "collection_rows": tuple(m.rows),
        }
        return cls(backend, mapped=mapped, info=info)

    # ---- information --------------------------------------------------------------

    @property
    def file_count(self) -> int | None:
        """Number of files (from the header); ``None`` for a collection (counting would
        open every archive)."""
        v: int | None = self._info["file_count"]
        return v

    @property
    def archive_size(self) -> int | None:
        """Length of the archive in bytes; ``None`` for a collection."""
        v: int | None = self._info["archive_size"]
        return v

    @property
    def case_insensitive(self) -> bool:
        """Whether paths are looked up ignoring ASCII case (``spec/format.md`` section 6.4)."""
        return bool(self._info["case_insensitive"])

    @property
    def collection_rows(self) -> tuple[Row, ...] | None:
        """The manifest's rows for a collection, ``None`` for a single archive."""
        v: tuple[Row, ...] | None = self._info["collection_rows"]
        return v

    @property
    def is_mapped(self) -> bool:
        """Whether :meth:`CorfsFile.getbuffer` (zero-copy) works for files of this archive."""
        return self._mapped

    # ---- reading ------------------------------------------------------------------

    def _live(self) -> Backend:
        if self._backend is None:
            raise ValueError("archive is closed")
        return self._backend

    def stat(self, path: str) -> Stat | None:
        """What ``path`` is (a file and its size, or a directory), or ``None``."""
        b = self._live()
        p = F.encode_path(path)
        return None if p is None else b.stat(p)

    def stored_path(self, path: str) -> str | None:
        """``path`` as spelled in the archive, or ``None`` if nothing is there.

        In a case-sensitive archive that is ``path`` itself; in a case-insensitive one
        each component's stored spelling (one lookup per component)."""
        b = self._live()
        p = F.encode_path(path)
        if p is None:
            return None
        s = b.stored_path(p)
        return None if s is None else F.decode_name(s)

    def get(self, path: str) -> bytes | None:
        """The bytes of the file at ``path``, or ``None`` if there is no file there
        (also when it is a directory). Checked against the file's CRC-32C unless the
        archive was opened with ``verify_files=False``."""
        b = self._live()
        p = F.encode_path(path)
        found = None if p is None else b.file(p)
        if found is None:
            return None
        core, ext = found
        try:
            return core.file_bytes(ext)
        finally:
            core.release()

    def open_file(self, path: str) -> CorfsFile | None:
        """The file at ``path`` as a read-only, seekable file object, or ``None``."""
        b = self._live()
        p = F.encode_path(path)
        found = None if p is None else b.file(p)
        if found is None:
            return None
        core, ext = found
        return CorfsFile(core, ext, path)

    def list(
        self,
        dir: str = "",
        *,
        kinds: ListKinds = ListKinds.ALL,
        after: Entry | tuple[str, Kind] | None = None,
    ) -> Iterator[Entry]:
        """The children of directory ``dir``, lazily: its files, then its directories,
        each in the archive's key order (by name bytes; in a case-insensitive archive
        by the lower-cased name followed by ``0xFE``, so ``ab`` before ``a``).

        Memory does not grow with the size of the directory. ``kinds`` selects files or
        directories (and then only that part of the index is read). ``after`` resumes
        after an entry (``(name, kind)``) of an earlier listing of the same directory;
        it need not exist any more (the name is a position), but an empty name raises
        :class:`ValueError`. Raises :class:`NotFoundError` if ``dir`` is not a
        directory (a file or nothing: when iteration starts; a path that is not valid:
        at once). A missing directory is an error rather than an empty listing so
        that a mistyped path is noticed (``spec/format.md`` section 6.5).
        """
        b = self._live()
        d = F.encode_path(dir)
        kinds = ListKinds(kinds)
        a = _check_after(after)
        if d is None:
            raise NotFoundError(f"{dir!r}: not a valid directory path")
        return self._entries(b, d, kinds, a)

    @staticmethod
    def _entries(
        b: Backend, d: bytes, kinds: ListKinds, a: tuple[bytes, int] | None
    ) -> Iterator[Entry]:
        for kind, name, size in b.children(
            d, bool(kinds & ListKinds.FILES), bool(kinds & ListKinds.DIRS), a
        ):
            yield Entry(F.decode_name(name), _BYTE_KIND[kind], size)

    def read_dir(self, dir: str = "") -> builtins.list[Entry]:
        """All children of ``dir`` (as :meth:`list`, collected)."""
        return builtins.list(self.list(dir))

    # ---- lifetime -----------------------------------------------------------------

    def close(self) -> None:
        """Release the archive (or every archive of a collection). Files still open keep
        their archive until they are closed. Calling it again does nothing."""
        b, self._backend = self._backend, None
        if b is not None:
            b.close()

    @property
    def closed(self) -> bool:
        return self._backend is None

    def __enter__(self) -> Archive:
        return self

    def __exit__(self, *exc: object) -> None:
        self.close()
