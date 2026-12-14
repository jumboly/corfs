"""Decoding of the version-1 archive format (``spec/format.md``), without any I/O.

Everything here takes bytes (or any object ``struct.unpack_from`` and slicing accept,
such as an ``mmap``) and either returns decoded values or raises
:class:`CorruptError`. Every offset read from the archive is checked before it is
used, so damaged input cannot index out of range, allocate without bound or loop
forever (``spec/format.md`` section 7).
"""

from __future__ import annotations

import struct
from collections.abc import Iterator
from typing import Any, NamedTuple

from ._crc import crc32c
from ._errors import CorruptError, UnsupportedVersionError

MAGIC = b"\x89CORFS\r\n"
HEADER_LEN = 64
VERSION = 1
FLAG_CASE_INSENSITIVE = 1
MAX_BLOCK_LEN = 16 * 2**20
MAX_KEY_LEN = 4096
MAX_PATH_LEN = 4095
RESTART_INTERVAL = 16

KIND_FILE = 0x00
KIND_DIR = 0xFF
NAME_END = 0xFE

_U32 = struct.Struct("<I")
_U32X2 = struct.Struct("<II")
_EXTENT = struct.Struct("<QQI")
_HEADER = struct.Struct("<8sIIQQQQI8sI")


class Extent(NamedTuple):
    offset: int
    length: int
    crc32c: int


class Header(NamedTuple):
    flags: int
    archive_length: int
    file_count: int
    root: Extent

    @property
    def case_insensitive(self) -> bool:
        return bool(self.flags & FLAG_CASE_INSENSITIVE)


def parse_header(data: bytes, actual_length: int | None) -> Header:
    """Check and decode the header in the order ``spec/format.md`` section 3 fixes.

    ``data`` is the start of the archive (at least what is available of the first 64
    bytes); ``actual_length`` the archive's real length when the reader knows it.
    """
    # The magic and the version come first and need only 12 bytes, so that a file of
    # a later version is reported as such even if its header is laid out differently.
    if len(data) < 8 or data[:8] != MAGIC:
        raise CorruptError("not a CORFS archive (bad magic)")
    if len(data) < 12:
        raise CorruptError("archive is shorter than its header")
    (version,) = _U32.unpack_from(data, 8)
    if version != VERSION:
        raise UnsupportedVersionError(f"unsupported CORFS format version {version}")
    if len(data) < HEADER_LEN:
        raise CorruptError("archive is shorter than its header")
    (
        _magic,
        _version,
        flags,
        archive_length,
        file_count,
        root_offset,
        root_length,
        root_crc,
        padding,
        header_crc,
    ) = _HEADER.unpack_from(data, 0)
    if crc32c(data[:60]) != header_crc:
        raise CorruptError("header CRC mismatch")
    if flags & ~FLAG_CASE_INSENSITIVE:
        # Flags may change how paths are looked up; ignoring one would give wrong answers.
        raise UnsupportedVersionError(f"archive has unknown flags {flags:#x}")
    if padding != bytes(8):
        raise CorruptError("header padding is not zero")
    if actual_length is not None and archive_length != actual_length:
        raise CorruptError(
            f"archive length is {actual_length} bytes but the header says {archive_length}"
            " (truncated or appended to?)"
        )
    root = Extent(root_offset, root_length, root_crc)
    check_extent(root, archive_length, "root table")
    return Header(flags, archive_length, file_count, root)


def check_extent(ext: Extent, archive_length: int, what: str) -> None:
    """An extent must lie within ``[64, archive_length]`` (Python ints cannot overflow)."""
    if ext.offset < HEADER_LEN or ext.offset + ext.length > archive_length:
        raise CorruptError(f"{what} extent {ext.offset}+{ext.length} is outside the archive")


def check_crc(data: Any, expected: int, what: str) -> None:
    if crc32c(data) != expected:
        raise CorruptError(f"{what} CRC mismatch")


class Table:
    """A sorted table of ``key -> extent`` (``spec/format.md`` section 4), decoded lazily.

    Only the 8-byte count fields and the total length are checked up front; keys are
    decoded and checked as they are visited, so a lookup costs a binary search over
    restart points plus at most 16 keys, whatever the table's size.
    """

    __slots__ = ("_buf", "_end", "_ext", "_keys", "_r", "_rst", "n")

    def __init__(self, buf: Any, start: int, length: int) -> None:
        if length < 8:
            raise CorruptError("table is shorter than its counts")
        n: int
        k: int
        n, k = _U32X2.unpack_from(buf, start)
        r = (n + RESTART_INTERVAL - 1) // RESTART_INTERVAL
        if 8 + 20 * n + 4 * r + k != length:
            raise CorruptError("table length does not match its counts")
        if n == 0 and k != 0:
            raise CorruptError("empty table with a non-empty key area")
        self._buf = buf
        self.n = n
        self._r = r
        self._ext = start + 8
        self._rst = self._ext + 20 * n
        self._keys = self._rst + 4 * r
        self._end = self._keys + k

    def extent(self, i: int) -> Extent:
        return Extent(*_EXTENT.unpack_from(self._buf, self._ext + 20 * i))

    def _varint(self, pos: int) -> tuple[int, int]:
        # LEB128 of at most two bytes, minimal, value 0..=4096 (section 4.3).
        if pos >= self._end:
            raise CorruptError("key area ends inside a varint")
        b0 = self._buf[pos]
        if b0 < 0x80:
            return b0, pos + 1
        if pos + 1 >= self._end:
            raise CorruptError("key area ends inside a varint")
        b1 = self._buf[pos + 1]
        if b1 >= 0x80 or b1 == 0:
            raise CorruptError("invalid varint in key area")
        value = (b0 & 0x7F) | (b1 << 7)
        if value > MAX_KEY_LEN:
            raise CorruptError("varint out of range in key area")
        return value, pos + 2

    def _decode(self, pos: int, prev: bytes) -> tuple[bytes, int]:
        """The key stored at ``pos`` given the previous key, and the position after it."""
        shared, pos = self._varint(pos)
        unshared, pos = self._varint(pos)
        if shared > len(prev):
            raise CorruptError("key shares more bytes than the previous key has")
        if not 1 <= shared + unshared <= MAX_KEY_LEN:
            raise CorruptError("key length out of range")
        end = pos + unshared
        if end > self._end:
            raise CorruptError("key runs past the key area")
        return prev[:shared] + bytes(self._buf[pos:end]), end

    def _restart_pos(self, j: int) -> int:
        off: int = _U32.unpack_from(self._buf, self._rst + 4 * j)[0]
        pos = self._keys + off
        if pos >= self._end:
            raise CorruptError("restart offset outside the key area")
        return pos

    def _restart_key(self, j: int) -> tuple[bytes, int]:
        pos = self._restart_pos(j)
        if self._buf[pos] != 0:
            raise CorruptError("key at a restart point shares bytes")
        return self._decode(pos, b"")

    def lower_bound(self, q: bytes) -> tuple[int, bytes | None]:
        """Position and key of the smallest key ``>= q`` (``(n, None)`` if none), section 4.4."""
        r = self._r
        if r == 0:
            return 0, None
        lo, hi = 0, r  # find the first restart point whose key is >= q
        while lo < hi:
            mid = (lo + hi) // 2
            if self._restart_key(mid)[0] < q:
                lo = mid + 1
            else:
                hi = mid
        j = lo
        if j > 0:
            for i, key in self._run(j - 1):
                if key >= q:
                    return i, key
        if j == r:
            return self.n, None
        return RESTART_INTERVAL * j, self._restart_key(j)[0]

    def _run(self, j: int) -> Iterator[tuple[int, bytes]]:
        """The keys of restart interval ``j`` as ``(index, key)``."""
        first = RESTART_INTERVAL * j
        last = min(first + RESTART_INTERVAL, self.n)
        key, pos = self._restart_key(j)
        yield first, key
        for i in range(first + 1, last):
            key, pos = self._decode(pos, key)
            yield i, key

    def key(self, i: int) -> bytes:
        """The key at position ``i`` (``0 <= i < n``)."""
        for _, key in self.keys_from(i):
            return key
        raise CorruptError("entry index out of range")

    def keys_from(self, i: int) -> Iterator[tuple[int, bytes]]:
        """``(index, key)`` for every key from position ``i`` to the end of the table."""
        for j in range(i // RESTART_INTERVAL, self._r):
            for idx, key in self._run(j):
                if idx >= i:
                    yield idx, key


# ---- Paths and entry keys (section 6) ---------------------------------------------


def encode_path(path: str) -> bytes | None:
    """The UTF-8 bytes of ``path`` if it is a valid archive path (section 6.1) or ``""``
    (the root), else ``None``: such a path can never be in an archive."""
    if not isinstance(path, str):
        raise TypeError(f"path must be str, not {type(path).__name__}")
    try:
        b = path.encode("utf-8")  # rejects lone surrogates, so the bytes are well-formed
    except UnicodeEncodeError:
        return None
    if b == b"":
        return b
    if len(b) > MAX_PATH_LEN or b"\x00" in b:
        return None
    for part in b.split(b"/"):
        if part in (b"", b".", b".."):
            return None
    return b


def fold(b: bytes) -> bytes:
    """ASCII lower-casing of bytes ``A``..``Z`` only (section 6.4)."""
    return b.lower()  # bytes.lower() touches exactly the ASCII letters


def split_path(p: bytes) -> tuple[bytes, bytes]:
    """``(parent prefix including the last '/', name)``."""
    i = p.rfind(b"/")
    return p[: i + 1], p[i + 1 :]


def entry_key(p: bytes, kind: int, ci: bool) -> bytes:
    """The key of ``p`` (non-empty) as a file or directory; for a case-insensitive
    archive the search key ``fold(parent) kind fold(name) FE`` that the stored key begins with."""
    parent, name = split_path(p)
    if ci:
        return fold(parent) + bytes((kind,)) + fold(name) + bytes((NAME_END,))
    return parent + bytes((kind,)) + name


def dir_prefix(d: bytes, ci: bool) -> bytes:
    """What the keys of the children of directory ``d`` begin with, before the kind byte."""
    if d == b"":
        return b""
    return (fold(d) if ci else d) + b"/"


def name_of(rest: bytes, ci: bool) -> bytes:
    """The stored spelling of a name from the part of a key after the kind byte."""
    if not ci:
        return rest
    i = rest.find(bytes((NAME_END,)))
    if i < 0:
        raise CorruptError("case-insensitive key without a name terminator")
    original = rest[i + 1 :]
    return original if original else rest[:i]


def decode_name(b: bytes) -> str:
    try:
        return b.decode("utf-8")
    except UnicodeDecodeError:
        raise CorruptError("name in the index is not valid UTF-8") from None
