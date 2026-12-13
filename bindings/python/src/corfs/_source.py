"""Where archive bytes come from when an archive is not memory-mapped.

A source answers three questions: the bytes of a range, the first bytes of the
object, and the object's total length if known. That is all a reader needs
(``spec/format.md``: everything is located by extents), so any storage can be read
by implementing :class:`RangeSource`.
"""

from __future__ import annotations

import os
import re
import threading
import urllib.error
import urllib.request
from collections.abc import Mapping
from typing import Any, Protocol, runtime_checkable

from ._errors import CorfsIOError, NotFoundError, RemoteError


@runtime_checkable
class RangeSource(Protocol):
    """Random access to the bytes of one immutable object.

    Implementations must be safe to call from several threads at once. A source may
    also have a ``close()`` method; the archive calls it when it is done with the source.
    """

    def read_range(self, offset: int, length: int) -> bytes:
        """Exactly ``length`` bytes at ``offset``; raise if fewer are available."""
        ...

    def read_head(self, length: int) -> bytes:
        """The first ``min(length, total length)`` bytes (fewer only at the end of the object)."""
        ...

    def size(self) -> int | None:
        """The total length in bytes, or ``None`` if not known (yet)."""
        ...


class FileSource:
    """Positioned reads of a local file (``os.pread``), for archives on network file
    systems where a failed read of a memory mapping would kill the process.

    Windows has no ``os.pread``; there a lock serialises seek-and-read on one handle,
    which keeps the source thread-safe at the cost of parallel reads.
    """

    def __init__(self, path: str | os.PathLike[str]) -> None:
        self._path = os.fspath(path)
        try:
            self._fd = os.open(self._path, os.O_RDONLY | getattr(os, "O_BINARY", 0))
        except FileNotFoundError as e:
            raise NotFoundError(f"{self._path}: no such file") from e
        except OSError as e:
            raise CorfsIOError(f"{self._path}: {e}") from e
        try:
            self._size = os.fstat(self._fd).st_size
        except OSError as e:
            os.close(self._fd)
            raise CorfsIOError(f"{self._path}: {e}") from e
        self._lock = threading.Lock()
        self._closed = False

    def _pread(self, length: int, offset: int) -> bytes:
        if hasattr(os, "pread"):
            return os.pread(self._fd, length, offset)
        with self._lock:
            os.lseek(self._fd, offset, os.SEEK_SET)
            return os.read(self._fd, length)

    def read_range(self, offset: int, length: int) -> bytes:
        parts = []
        done = 0
        try:
            while done < length:
                chunk = self._pread(length - done, offset + done)
                if not chunk:
                    raise CorfsIOError(
                        f"{self._path}: unexpected end of file at {offset + done}"
                        " (was the archive truncated while open?)"
                    )
                parts.append(chunk)
                done += len(chunk)
        except CorfsIOError:
            raise
        except OSError as e:
            raise CorfsIOError(f"{self._path}: {e}") from e
        return b"".join(parts)

    def read_head(self, length: int) -> bytes:
        return self.read_range(0, min(length, self._size))

    def size(self) -> int | None:
        return self._size

    def close(self) -> None:
        if not self._closed:
            self._closed = True
            os.close(self._fd)

    def __del__(self) -> None:
        # An archive that is never closed must not leak its descriptor.
        if not getattr(self, "_closed", True):
            self.close()


_CONTENT_RANGE = re.compile(r"bytes (\d+)-(\d+)/(\d+|\*)\Z")


class HttpSource:
    """HTTP(S) Range requests with the standard library (``urllib``).

    Every request is checked: the server must answer ``206 Partial Content`` with a
    ``Content-Range`` for exactly the range asked and a body of that length, and the
    total length must not change between requests (a sign that the object was
    replaced). A server that ignores ``Range`` is an error rather than a download of
    the whole object. Each request opens a new connection (``urllib`` keeps none
    alive); for many small reads over a slow link an fsspec HTTP file system, which
    pools connections, may be faster.
    """

    def __init__(
        self,
        url: str,
        *,
        timeout: float = 30.0,
        headers: Mapping[str, str] | None = None,
    ) -> None:
        if not url.lower().startswith(("http://", "https://")):
            raise ValueError(f"not an http(s) URL: {url!r}")
        self.url = url
        self._timeout = timeout
        self._headers = dict(headers or {})
        self._size: int | None = None
        self._lock = threading.Lock()

    def _get(self, first: int, last: int) -> tuple[bytes, int | None]:
        """Bytes ``first..=last`` (fewer at the end of the object) and the total length."""
        req = urllib.request.Request(
            self.url, headers={**self._headers, "Range": f"bytes={first}-{last}"}
        )
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                status = resp.status
                if status != 206:
                    raise RemoteError(
                        f"{self.url}: server answered {status} to a Range request"
                        " (Range requests are not supported?)",
                        status,
                    )
                m = _CONTENT_RANGE.match(resp.headers.get("Content-Range", "").strip())
                if m is None:
                    raise RemoteError(f"{self.url}: missing or invalid Content-Range", status)
                start, end = int(m.group(1)), int(m.group(2))
                total = None if m.group(3) == "*" else int(m.group(3))
                want = end - start + 1
                if start != first or end > last or end < start:
                    raise RemoteError(
                        f"{self.url}: asked for bytes {first}-{last}, got {start}-{end}", status
                    )
                body: bytes = resp.read(want + 1)
                if len(body) != want:
                    raise RemoteError(
                        f"{self.url}: expected {want} bytes, received {len(body)}", status
                    )
        except urllib.error.HTTPError as e:
            if e.code == 416:
                # The range starts at or past the end: what an empty object gives.
                cr = (e.headers.get("Content-Range", "") if e.headers else "") or ""
                m416 = re.fullmatch(r"bytes \*/(\d+)", cr.strip())
                return b"", int(m416.group(1)) if m416 else None
            raise RemoteError(f"{self.url}: HTTP {e.code} {e.reason}", e.code) from e
        except RemoteError:
            raise
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise RemoteError(f"{self.url}: {e}") from e
        return body, total

    def _check_total(self, total: int | None) -> None:
        if total is None:
            return
        with self._lock:
            if self._size is None:
                self._size = total
            elif self._size != total:
                raise RemoteError(
                    f"{self.url}: object length changed from {self._size} to {total}"
                    " (replaced while open?)"
                )

    def read_range(self, offset: int, length: int) -> bytes:
        if length == 0:
            return b""
        body, total = self._get(offset, offset + length - 1)
        self._check_total(total)
        if len(body) != length:
            raise RemoteError(
                f"{self.url}: expected {length} bytes at {offset}, received {len(body)}"
            )
        return body

    def read_head(self, length: int) -> bytes:
        if length == 0:
            return b""
        body, total = self._get(0, length - 1)
        self._check_total(total)
        if total is not None and len(body) != min(length, total):
            raise RemoteError(f"{self.url}: short response for the first {length} bytes")
        return body

    def size(self) -> int | None:
        with self._lock:
            return self._size

    def get_all(self, limit: int) -> bytes:
        """The whole object with a plain GET, refusing more than ``limit`` bytes (for manifests)."""
        req = urllib.request.Request(self.url, headers=self._headers)
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                body: bytes = resp.read(limit + 1)
        except urllib.error.HTTPError as e:
            raise RemoteError(f"{self.url}: HTTP {e.code} {e.reason}", e.code) from e
        except (urllib.error.URLError, OSError, ValueError) as e:
            raise RemoteError(f"{self.url}: {e}") from e
        return body


class FsspecSource:
    """A file on any fsspec file system (s3, gcs, http, memory, ...), read by range.

    Uses ``fs.cat_file(path, start, end)``, which every fsspec implementation maps to
    its native ranged read. The total length is not asked for (that would cost a
    request on most stores); a short read is reported instead.
    """

    def __init__(self, fs: Any, path: str) -> None:
        self.fs = fs
        self.path = path

    def _cat(self, start: int, end: int) -> bytes:
        try:
            data = self.fs.cat_file(self.path, start=start, end=end)
        except FileNotFoundError as e:
            raise NotFoundError(f"{self.path}: no such file") from e
        except Exception as e:  # each fsspec backend raises its own types
            raise RemoteError(f"{self.path}: {e}") from e
        return bytes(data)

    def read_range(self, offset: int, length: int) -> bytes:
        if length == 0:
            return b""
        data = self._cat(offset, offset + length)
        if len(data) != length:
            raise RemoteError(
                f"{self.path}: expected {length} bytes at {offset}, received {len(data)}"
                " (truncated?)"
            )
        return data

    def read_head(self, length: int) -> bytes:
        if length == 0:
            return b""
        data = self._cat(0, length)
        if len(data) > length:
            raise RemoteError(f"{self.path}: received more bytes than asked for")
        return data

    def size(self) -> int | None:
        return None
