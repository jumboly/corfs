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
from ._archive import Kind, Row, Stat, stat_in, stored_path_in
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


def _check_rows(rows: list[Row], ci: bool) -> None:
    key = F.fold if ci else (lambda b: b)
    seen: set[bytes] = set()
    spelling: dict[bytes, bytes] = {}
    versions: dict[str, tuple[int, int]] = {}
    for row in rows:
        p = row.path.encode("utf-8")
        if key(p) in seen:
            raise CollectionError(f"invalid manifest: two rows for path {row.path!r}")
        seen.add(key(p))
        if ci and p:
            # Every directory a row makes must have one spelling (section 6).
            parts = p.split(b"/")
            for k in range(1, len(parts) + 1):
                prefix = b"/".join(parts[:k])
                other = spelling.setdefault(F.fold(prefix), prefix)
                if other != prefix:
                    raise CollectionError(
                        "invalid manifest: rows spell the same directory differently"
                        f" ({other.decode()!r} and {prefix.decode()!r})"
                    )
        prev = versions.setdefault(row.archive, (row.size, row.root_crc32c))
        if prev != (row.size, row.root_crc32c):
            raise CollectionError(
                f"invalid manifest: rows for archive {row.archive!r} differ in size or root_crc32c"
            )


def double_owned(m: Manifest, archives: dict[str, Any]) -> list[tuple[str, str, str]]:
    """The double-owned entries of a collection (section 6), as ``(archive, path,
    owning row path)``: the entries of each archive in ``archives`` — which maps
    each distinct reference to the archive opened from it, already checked against
    its row (section 5) — whose owner is a row of another archive. A directory
    entry at a path the rows make is not double ownership (it states the same
    directory, and an archive holding complete paths reaches its own subtree
    through such entries), and neither is an entry no row covers; those are simply
    never read.

    Every entry is looked at, so this belongs to checking a collection, not to
    reading one: the reader assumes there are none and never scans for them."""
    key = F.fold if m.case_insensitive else (lambda b: b)
    row_of: dict[bytes, tuple[bytes, str]] = {}
    dirs: set[bytes] = {b""}
    for row in m.rows:
        p = row.path.encode("utf-8")
        row_of[key(p)] = (p, row.archive)
        parts = p.split(b"/") if p else []
        for k in range(1, len(parts) + 1):
            dirs.add(key(b"/".join(parts[:k])))

    def owner(p: bytes) -> tuple[bytes, str] | None:
        k = key(p)
        while True:
            r = row_of.get(k)
            if r is not None:
                return r
            if not k:
                return None
            i = k.rfind(b"/")
            k = k[:i] if i >= 0 else b""

    out: list[tuple[str, str, str]] = []
    for ref, archive in archives.items():
        stack = [""]
        while stack:
            d = stack.pop()
            for e in archive.read_dir(d):
                entry_path = f"{d}/{e.name}" if d else e.name
                if e.kind == Kind.DIR:
                    stack.append(entry_path)
                    if key(entry_path.encode("utf-8")) in dirs:
                        continue
                o = owner(entry_path.encode("utf-8"))
                if o is not None and o[1] != ref:
                    out.append((ref, entry_path, o[0].decode("utf-8")))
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
    """Routes each path to the archive of the row with the longest path covering it
    (section 7), opening archives on first use and keeping a bounded number open."""

    def __init__(self, m: Manifest, opener: Opener, max_open: int, cache: C.BlockCache) -> None:
        self.case_insensitive = ci = m.case_insensitive
        self._key: Callable[[bytes], bytes] = F.fold if ci else (lambda b: b)
        self._opener = opener
        self._cache = cache
        self._lock = threading.Lock()
        self._clock = 0
        self._closed = False

        # The directories the rows make (section 7, V) with their spelling, and the
        # names each of them gets from rows, in key order.
        self._dirs: dict[bytes, bytes] = {b"": b""}
        children: dict[bytes, dict[bytes, bytes]] = {}
        self._row_of: dict[bytes, int] = {}
        slot_of_ref: dict[str, int] = {}
        self._slots: list[_Slot] = []
        self._row_slot: list[int] = []
        for i, row in enumerate(m.rows):
            p = row.path.encode("utf-8")
            self._row_of[self._key(p)] = i
            if row.archive not in slot_of_ref:
                slot_of_ref[row.archive] = len(self._slots)
                self._slots.append(_Slot(row.archive, row.size, row.root_crc32c, cache.new_id()))
            self._row_slot.append(slot_of_ref[row.archive])
            if p:
                parts = p.split(b"/")
                for k in range(1, len(parts) + 1):
                    sub = b"/".join(parts[:k])
                    parent = self._key(b"/".join(parts[: k - 1]))
                    self._dirs[self._key(sub)] = sub
                    children.setdefault(parent, {})[self._sort_key(parts[k - 1])] = parts[k - 1]
        self._names = {d: sorted(names.items()) for d, names in children.items()}
        self._rows = m.rows
        # At most `max_open` distinct archives: each stays open once used (no eviction).
        self._lru = len(self._slots) > max_open
        self._max_open = max_open
        self._open_slots: set[int] = set()

    def _sort_key(self, name: bytes) -> bytes:
        """Position of a name in a listing (``spec/collection.md`` section 1, key order)."""
        return F.fold(name) + b"\xfe" if self.case_insensitive else name

    def _owner(self, p: bytes) -> int | None:
        k = self._key(p)
        while True:
            row = self._row_of.get(k)
            if row is not None:
                return row
            if not k:
                return None
            i = k.rfind(b"/")
            k = k[:i] if i >= 0 else b""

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

    def stat(self, p: bytes) -> Stat | None:
        if self._key(p) in self._dirs:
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
        if self._key(p) in self._dirs:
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
            _, blk, i = found
            ext = blk.extent(i)
            core.check_file_extent(ext)
        except BaseException:
            core.release()
            raise
        return core, ext

    def stored_path(self, p: bytes) -> bytes | None:
        if not self.case_insensitive:
            return p if self.stat(p) is not None else None
        spelled = self._dirs.get(F.fold(p))
        if spelled is not None:
            return spelled
        row = self._owner(p)
        if row is None:
            return None
        # The longest directory made by rows that covers p: its spelling comes from the
        # rows, the rest from the owner's archive (section 7.4).
        parts = p.split(b"/")
        k = len(parts) - 1
        while k > 0 and F.fold(b"/".join(parts[:k])) not in self._dirs:
            k -= 1
        known = self._dirs[F.fold(b"/".join(parts[:k]))]
        core = self._acquire(row)
        try:
            return stored_path_in(core, p, known, k)
        finally:
            core.release()

    def children(
        self, d: bytes, files: bool, dirs: bool, after: tuple[bytes, int] | None
    ) -> Iterator[tuple[int, bytes, int]]:
        kd = self._key(d)
        made = kd in self._dirs
        row = self._owner(d)
        if not made and row is None:
            raise NotFoundError(f"{d.decode('utf-8')}: no such directory")
        # Names rows make here, as directories, after `after` if given.
        names = self._names.get(kd, []) if dirs else []
        if after is not None and after[1] == F.KIND_DIR:
            a = self._sort_key(after[0])
            names = [(s, n) for s, n in names if s > a]
        made_keys = {s for s, _ in self._names.get(kd, [])}
        pending = iter(names)
        nxt = next(pending, None)
        if row is None:
            for _, n in names:
                yield F.KIND_DIR, n, 0
            return
        core = self._acquire(row)
        try:
            produced = False
            for kind, name, size in C.children(core, d, files, dirs, after):
                produced = True
                s = self._sort_key(name)
                if kind == F.KIND_DIR:
                    while nxt is not None and nxt[0] < s:
                        yield F.KIND_DIR, nxt[1], 0
                        nxt = next(pending, None)
                if s in made_keys:
                    continue  # the row's directory wins over the archive's entry
                yield kind, name, size
            while nxt is not None:
                yield F.KIND_DIR, nxt[1], 0
                nxt = next(pending, None)
            if not made and not produced and not C.is_dir(core, d):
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
