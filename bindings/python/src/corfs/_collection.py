"""CORFS collections: several archives read as one through a manifest
(``spec/collection.md``)."""

from __future__ import annotations

import json
import os
import re
import threading
from collections.abc import Callable, Iterator
from dataclasses import dataclass, field
from typing import Any

from . import _core as C
from . import _format as F
from ._archive import Archive, Kind, Row, Stat, stat_in
from ._errors import CollectionError, CorfsError, NotFoundError, UnsupportedVersionError
from ._source import HttpSource

MAX_MANIFEST_LEN = 16 * 2**20
MAX_SIZE = 2**53 - 1
MAX_CRC = 2**32 - 1
_INTEGER = re.compile(r"0|[1-9][0-9]*\Z")
_REF_PART = re.compile(r"[A-Za-z0-9._~-]+\Z")


@dataclass(frozen=True)
class Manifest:
    case_insensitive: bool
    rows: list[Row]


class _Number:
    """A JSON number kept as its text, so that ``1.0``, ``-0`` and ``1e3`` can be told
    from integers (section 3 accepts only ``0|[1-9][0-9]*``)."""

    __slots__ = ("text",)

    def __init__(self, text: str) -> None:
        self.text = text

    def integer(self) -> int | None:
        return int(self.text) if _INTEGER.match(self.text) else None


def _no_constant(name: str) -> Any:
    raise CollectionError(f"invalid manifest: {name} is not JSON")


def _pairs(pairs: list[tuple[str, Any]]) -> dict[str, Any]:
    out: dict[str, Any] = {}
    for k, v in pairs:
        if k in out:
            raise CollectionError(f"invalid manifest: member {k!r} appears twice in an object")
        out[k] = v
    return out


def _check_strings(value: Any) -> None:
    """Escapes such as ``\\ud800`` decode to lone surrogates, which are not Unicode
    scalar values (section 3); encoding to UTF-8 finds them."""
    stack = [value]
    while stack:
        v = stack.pop()
        if isinstance(v, str):
            try:
                v.encode("utf-8")
            except UnicodeEncodeError:
                raise CollectionError("invalid manifest: string with a lone surrogate") from None
        elif isinstance(v, dict):
            stack.extend(v.keys())
            stack.extend(v.values())
        elif isinstance(v, list):
            stack.extend(v)


def _integer(value: Any, what: str, maximum: int) -> int:
    n = value.integer() if isinstance(value, _Number) else None
    if n is None:
        raise CollectionError(f"invalid manifest: {what} is not an integer")
    if n > maximum:
        raise CollectionError(f"invalid manifest: {what} is out of range")
    return n


def _check_ref(ref: str) -> None:
    b = ref.encode("utf-8")
    if not 1 <= len(b) <= 4095:
        raise CollectionError(f"invalid manifest: archive reference {ref!r} has a bad length")
    for part in ref.split("/"):
        if part in (".", "..") or not _REF_PART.match(part):
            raise CollectionError(
                f"invalid manifest: archive reference {ref!r} is not a plain relative path"
                " (letters, digits and -._~ separated by /)"
            )


def parse_manifest(data: bytes) -> Manifest:
    """Check a manifest against every rule of ``spec/collection.md`` sections 2, 3, 4
    and 6, in the order section 3 fixes, and decode it."""
    if len(data) > MAX_MANIFEST_LEN:
        raise CollectionError("invalid manifest: larger than 16 MiB")
    if data.startswith(b"\xef\xbb\xbf"):
        raise CollectionError("invalid manifest: starts with a byte order mark")
    try:
        text = data.decode("utf-8")
        # Python's json accepts NaN/Infinity and parses numbers itself; both hooks are
        # replaced so that only RFC 8259 is accepted and numbers keep their spelling.
        top = json.loads(
            text,
            object_pairs_hook=_pairs,
            parse_int=_Number,
            parse_float=_Number,
            parse_constant=_no_constant,
        )
    except CollectionError:
        raise
    except (UnicodeDecodeError, ValueError, RecursionError) as e:
        raise CollectionError(f"invalid manifest: not valid JSON ({e})") from None
    _check_strings(top)

    if not isinstance(top, dict):
        raise CollectionError("invalid manifest: the top-level value is not an object")
    if top.get("format") != "corfs-collection":
        raise CollectionError('invalid manifest: "format" is not "corfs-collection"')
    version = top.get("version")
    v = version.integer() if isinstance(version, _Number) else None
    if v is None:
        raise CollectionError('invalid manifest: "version" is not an integer')
    if v != 1:
        raise UnsupportedVersionError(f"unsupported collection manifest version {v}")

    if set(top) != {"format", "version", "case_insensitive", "rows"}:
        raise CollectionError(
            "invalid manifest: the top-level object must have exactly"
            " format, version, case_insensitive and rows"
        )
    ci = top["case_insensitive"]
    if not isinstance(ci, bool):
        raise CollectionError('invalid manifest: "case_insensitive" is not true or false')
    rows_v = top["rows"]
    if not isinstance(rows_v, list):
        raise CollectionError('invalid manifest: "rows" is not an array')

    rows: list[Row] = []
    for r in rows_v:
        if not isinstance(r, dict) or set(r) != {"path", "archive", "size", "root_crc32c"}:
            raise CollectionError(
                "invalid manifest: a row must be an object with exactly"
                " path, archive, size and root_crc32c"
            )
        path, ref = r["path"], r["archive"]
        if not isinstance(path, str) or F.encode_path(path) is None:
            raise CollectionError(f"invalid manifest: row path {path!r} is not a valid path")
        if not isinstance(ref, str):
            raise CollectionError("invalid manifest: archive reference is not a string")
        _check_ref(ref)
        size = _integer(r["size"], "size", MAX_SIZE)
        crc = _integer(r["root_crc32c"], "root_crc32c", MAX_CRC)
        rows.append(Row(path, ref, size, crc))

    _check_rows(rows, ci)
    return Manifest(ci, rows)


def _ancestors(p: bytes) -> Iterator[bytes]:
    """The ancestors of ``p`` (section 1), nearest first (``""`` last; none for ``""``)."""
    while p:
        i = p.rfind(b"/")
        p = p[:i] if i >= 0 else b""
        yield p


def _check_rows(rows: list[Row], ci: bool) -> None:
    """The rules of sections 4 and 6 that the manifest alone decides."""
    paths: set[bytes] = set()
    versions: dict[str, tuple[int, int]] = {}
    for row in rows:
        p = row.path.encode("utf-8")
        if p in paths:
            raise CollectionError(f"invalid manifest: two rows for path {row.path!r}")
        paths.add(p)
        if ci and F.fold(p) != p:
            # Archives of the collection store folded paths, and so must rows, so that
            # a folded path is compared with them as it is (section 6).
            raise CollectionError(
                f"invalid manifest: row path {row.path!r} has upper-case letters"
                " in a case-insensitive collection"
            )
        prev = versions.setdefault(row.archive, (row.size, row.root_crc32c))
        if prev != (row.size, row.root_crc32c):
            raise CollectionError(
                f"invalid manifest: rows for archive {row.archive!r} differ in size or root_crc32c"
            )
    # Rows must not overlap (section 6): equal paths are found above, and a row covers
    # another exactly when it is one of that row's ancestors. One set lookup per
    # component, so tens of thousands of rows cost little.
    for p in paths:
        for anc in _ancestors(p):
            if anc in paths:
                raise CollectionError(
                    f"invalid manifest: row {anc.decode()!r} covers row {p.decode()!r}"
                    " (rows must not overlap)"
                )


def entries_outside_rows(
    m: Manifest, archives: dict[str, Archive], limit: int | None = None
) -> list[tuple[str, str]]:
    """The entries of each archive in ``archives`` that are outside its rows (section
    6, the archive's range), as ``(archive reference, path)``, at most ``limit`` of
    them (all if ``None``). ``archives`` maps each distinct reference of the manifest
    to the archive opened from it, already checked against its rows (section 5).

    Follows the procedure recommended in section 6: for an archive, ``P`` is the
    paths of its rows and ``T`` their ancestors; starting at ``""``, a directory in
    ``P`` is not read at all, and in a directory of ``T`` every entry must be a
    directory in ``P`` or ``T`` (which is then visited the same way). So only the
    listings of ``T`` are read, as many as the rows' depth makes, not every entry,
    and an entry outside the rows is reported itself or through an ancestor.

    This is for tools that check a collection; a reader assumes there are no such
    entries and never looks for them."""
    rows_of: dict[str, set[str]] = {}
    for row in m.rows:
        rows_of.setdefault(row.archive, set()).add(row.path)
    out: list[tuple[str, str]] = []
    for ref, archive in archives.items():
        p_set = rows_of.get(ref, set())
        t_set = {anc.decode("utf-8") for p in p_set for anc in _ancestors(p.encode("utf-8"))}
        stack = [] if "" in p_set else [""]
        while stack:
            d = stack.pop()
            for e in archive.list(d):
                path = f"{d}/{e.name}" if d else e.name
                if e.kind == Kind.DIR and path in t_set:
                    stack.append(path)
                elif e.kind != Kind.DIR or path not in p_set:
                    out.append((ref, path))
                    if limit is not None and len(out) >= limit:
                        return out
    return out


def read_manifest_file(path: str | os.PathLike[str]) -> bytes:
    p = os.fspath(path)
    try:
        with open(p, "rb") as f:
            data = f.read(MAX_MANIFEST_LEN + 1)
    except FileNotFoundError as e:
        raise NotFoundError(f"{p}: no such file") from e
    except OSError as e:
        from ._errors import CorfsIOError

        raise CorfsIOError(f"{p}: {e}") from e
    return data


def fetch_manifest(url: str, *, timeout: float, headers: dict[str, str] | None) -> bytes:
    source = HttpSource(url, timeout=timeout, headers=headers)
    try:
        return source.get_all(MAX_MANIFEST_LEN)
    finally:
        # Not left to the garbage collector: the source keeps its connection open.
        source.close()


def resolve_url(manifest_url: str, ref: str) -> str:
    """The URL of the archive ``ref`` for a manifest at ``manifest_url`` (section 4):
    the manifest's directory plus ``ref``, with the manifest's query string."""
    u = manifest_url.split("#", 1)[0]
    u, sep, query = u.partition("?")
    q = sep + query
    scheme_end = u.find("://")
    rest_start = scheme_end + 3 if scheme_end >= 0 else 0
    slash = u.find("/", rest_start)  # the first '/' after the authority starts the path
    base = u + "/" if slash < 0 else u[: u.rfind("/") + 1]
    return base + ref + q


@dataclass
class _Slot:
    ref: str
    size: int
    crc: int
    cache_id: int
    core: C.Core | None = None
    used: int = 0
    open_lock: threading.Lock = field(default_factory=threading.Lock)


Opener = Callable[[str, int, C.BlockCache], C.Core]


class CollectionBackend:
    """Routes each path to the archive of the one row that covers it (section 7),
    opening archives on first use and keeping a bounded number open. Paths come
    folded in a case-insensitive collection (see :class:`~corfs._archive.Backend`),
    where row paths are lower case, so rows are compared with them as they are."""

    def __init__(self, m: Manifest, opener: Opener, max_open: int, cache: C.BlockCache) -> None:
        self.case_insensitive = m.case_insensitive
        self._opener = opener
        self._cache = cache
        self._lock = threading.Lock()
        self._clock = 0
        self._closed = False

        self._row_of: dict[bytes, int] = {}
        slot_of_ref: dict[str, int] = {}
        self._slots: list[_Slot] = []
        self._row_slot: list[int] = []
        # U (section 7), the ancestors of the rows (with "" even without rows), each
        # with the names the rows make in it: all of its listing. The rest of V is
        # the row paths themselves.
        above: dict[bytes, set[bytes]] = {b"": set()}
        for i, row in enumerate(m.rows):
            p = row.path.encode("utf-8")
            self._row_of[p] = i
            if row.archive not in slot_of_ref:
                slot_of_ref[row.archive] = len(self._slots)
                self._slots.append(_Slot(row.archive, row.size, row.root_crc32c, cache.new_id()))
            self._row_slot.append(slot_of_ref[row.archive])
            child = p
            for anc in _ancestors(p):
                above.setdefault(anc, set()).add(F.split_path(child)[1])
                child = anc
        if b"" in self._row_of:
            del above[b""]  # the root row is the only row: nothing is above it
        self._above = {d: sorted(names) for d, names in above.items()}
        # At most `max_open` distinct archives: each stays open once used (no eviction).
        self._lru = len(self._slots) > max_open
        self._max_open = max_open
        self._open_slots: set[int] = set()

    def _owner(self, p: bytes) -> int | None:
        """The row covering ``p``; there is at most one, as rows do not overlap."""
        row = self._row_of.get(p)
        if row is not None:
            return row
        for anc in _ancestors(p):
            row = self._row_of.get(anc)
            if row is not None:
                return row
        return None

    # ---- archives -----------------------------------------------------------------

    def _acquire(self, row: int) -> C.Core:
        slot = self._slots[self._row_slot[row]]
        with self._lock:
            if self._closed:
                raise ValueError("archive is closed")
            if slot.core is not None:
                return self._hit(slot)
        # One opening per archive at a time, so concurrent first uses open it once; the
        # I/O happens outside the collection-wide lock.
        with slot.open_lock:
            with self._lock:
                if self._closed:
                    raise ValueError("archive is closed")
                if slot.core is not None:
                    return self._hit(slot)
            core = self._open(slot)
            victim = None
            with self._lock:
                if self._closed:
                    core.release()
                    raise ValueError("archive is closed")
                slot.core = core
                got = self._hit(slot)
                if self._lru:
                    index = self._row_slot[row]
                    self._open_slots.add(index)
                    if len(self._open_slots) > self._max_open:
                        oldest = min(
                            (i for i in self._open_slots if i != index),
                            key=lambda i: self._slots[i].used,
                        )
                        self._open_slots.discard(oldest)
                        victim, self._slots[oldest].core = self._slots[oldest].core, None
        if victim is not None:
            # Operations and files still using it hold their own references.
            victim.release()
        return got

    def _hit(self, slot: _Slot) -> C.Core:
        assert slot.core is not None
        self._clock += 1
        slot.used = self._clock
        return slot.core.acquire()

    def _open(self, slot: _Slot) -> C.Core:
        try:
            core = self._opener(slot.ref, slot.cache_id, self._cache)
        except (CorfsError, OSError) as e:
            raise CollectionError(f"archive {slot.ref!r} of the collection: {e}") from e
        h = core.header
        problem = None
        if h.archive_length != slot.size:
            problem = f"is {h.archive_length} bytes, the manifest says {slot.size}"
        elif h.root.crc32c != slot.crc:
            problem = f"has root CRC-32C {h.root.crc32c}, the manifest says {slot.crc}"
        elif h.case_insensitive != self.case_insensitive:
            problem = "does not have the manifest's case mode"
        if problem is not None:
            core.release()
            raise CollectionError(f"archive {slot.ref!r} of the collection {problem}")
        return core

    # ---- reading (section 7) ------------------------------------------------------

    def _made(self, p: bytes) -> bool:
        """Whether ``p`` is in V, a directory the rows make."""
        return p in self._above or p in self._row_of

    def stat(self, p: bytes) -> Stat | None:
        if self._made(p):
            return Stat(Kind.DIR, 0)
        row = self._owner(p)
        if row is None:
            return None
        core = self._acquire(row)
        try:
            return stat_in(core, p)
        finally:
            core.release()

    def file(self, p: bytes) -> tuple[C.Core, F.Extent] | None:
        if self._made(p):
            return None
        row = self._owner(p)
        if row is None:
            return None
        core = self._acquire(row)
        try:
            found = core.lookup(p, F.KIND_FILE)
            if found is None:
                core.release()
                return None
            blk, i = found
            ext = blk.extent(i)
            core.check_file_extent(ext)
        except BaseException:
            core.release()
            raise
        return core, ext

    def children(
        self, d: bytes, files: bool, dirs: bool, after: tuple[bytes, int] | None
    ) -> Iterator[tuple[int, bytes, int]]:
        names = self._above.get(d)
        if names is not None:
            # An ancestor of rows: the names the rows make, all directories, and no
            # archive is read (section 7.2), so this works with archives missing.
            if not dirs:
                return
            if after is not None and after[1] == F.KIND_DIR:
                names = [n for n in names if n > after[0]]
            for n in names:
                yield F.KIND_DIR, n, 0
            return
        row = self._owner(d)
        if row is None:
            raise NotFoundError(f"{d.decode('utf-8')}: no such directory")
        core = self._acquire(row)
        try:
            produced = False
            for item in C.children(core, d, files, dirs, after):
                produced = True
                yield item
            # A row path is a directory whatever its archive holds there (empty if
            # nothing); below it, an empty listing must still be told from a missing
            # directory.
            if not produced and d not in self._row_of and not C.is_dir(core, d):
                raise NotFoundError(f"{d.decode('utf-8')}: no such directory")
        finally:
            core.release()

    def close(self) -> None:
        with self._lock:
            self._closed = True
            cores = [s.core for s in self._slots if s.core is not None]
            for s in self._slots:
                s.core = None
            self._open_slots.clear()
        for core in cores:
            core.release()
