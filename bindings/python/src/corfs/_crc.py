"""CRC-32C (Castagnoli, the iSCSI / RFC 3720 variant, ``spec/format.md`` section 1).

The standard library has no CRC-32C (``zlib.crc32`` uses another polynomial). A C
implementation is used when one of the optional packages ``crc32c`` or
``google-crc32c`` is installed; otherwise a table-driven pure-Python loop, which is
correct but slow (roughly 15 MiB/s on a current desktop CPU).
"""

from __future__ import annotations

from collections.abc import Callable

Buffer = bytes | bytearray | memoryview


def _make_table() -> list[int]:
    table = []
    for i in range(256):
        c = i
        for _ in range(8):
            c = (c >> 1) ^ 0x82F63B78 if c & 1 else c >> 1
        table.append(c)
    return table


_TABLE = _make_table()


def crc32c_python(data: Buffer, crc: int = 0) -> int:
    """CRC-32C of ``data``, continuing from ``crc`` (the CRC of the bytes before it)."""
    table = _TABLE
    c = crc ^ 0xFFFFFFFF
    for b in memoryview(data).cast("B"):
        c = table[(c ^ b) & 0xFF] ^ (c >> 8)
    return c ^ 0xFFFFFFFF


def _find_accelerated() -> tuple[Callable[[Buffer, int], int] | None, str]:
    try:
        import crc32c as _crc32c_pkg

        def _ext(data: Buffer, crc: int = 0) -> int:
            return int(_crc32c_pkg.crc32c(data, crc))

        return _ext, "crc32c"
    except ImportError:
        pass
    try:
        import google_crc32c as _google

        # google-crc32c silently falls back to its own pure-Python code when its C
        # extension is missing; that would be no faster than ours, so skip it.
        if getattr(_google, "implementation", "") == "c":

            def _google_ext(data: Buffer, crc: int = 0) -> int:
                return int(_google.extend(crc, bytes(data)))

            return _google_ext, "google-crc32c"
    except ImportError:
        pass
    return None, "python"


crc32c_accelerated, IMPLEMENTATION = _find_accelerated()
"""The C implementation in use (``None`` without one), and its name: ``"crc32c"``,
``"google-crc32c"`` or ``"python"``."""

_impl: Callable[[Buffer, int], int] = crc32c_accelerated or crc32c_python


def crc32c(data: Buffer, crc: int = 0) -> int:
    """CRC-32C of ``data`` with the fastest implementation available."""
    return _impl(data, crc)
