"""Where archive bytes come from when an archive is not memory-mapped.

A source answers three questions: the bytes of a range, the first bytes of the
object, and the object's total length if known. That is all a reader needs
(``spec/format.md``: everything is located by extents), so any storage can be read
by implementing :class:`RangeSource`.
"""

from __future__ import annotations

import http.client
import os
import re
import sys
import threading
import urllib.error
import urllib.parse
import urllib.request
from collections.abc import Mapping
from email.message import Message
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
# The limit of urllib's redirect handler, so that a redirected URL is followed as far
# as before connections were kept.
_MAX_REDIRECTS = 10
_REDIRECTS = frozenset({301, 302, 303, 307, 308})
# What is left of a response after the part we need (an error page, a body longer than
# asked) is read to its end so that the connection can carry the next request, but only
# up to this size: a larger rest (a server sending the whole object) costs less to drop
# together with its connection.
_DRAIN_LIMIT = 64 * 1024
# urllib's default, kept so that servers see the same requests as before.
_USER_AGENT = f"Python-urllib/{sys.version_info[0]}.{sys.version_info[1]}"


class HttpSource:
    """HTTP(S) Range requests with the standard library (``http.client``).

    Every request is checked: the server must answer ``206 Partial Content`` with a
    ``Content-Range`` for exactly the range asked and a body of that length, and the
    total length and the ``ETag`` must not change between requests (a sign that the
    object was replaced, whose parts must not be mixed with the old one's). A strong
    ``ETag`` of the first response is sent back as ``If-Match``, so that a server
    refuses (412) rather than serves a replaced object. A server that ignores
    ``Range`` is an error rather than a download of the whole object.

    Connections are kept alive and reused, one request at a time each, so that many
    small reads do not each pay for a new connection (and, on Windows, do not run out
    of local ports, each closed connection holding one for minutes). A connection the
    server has closed while idle is replaced by a new one. Redirects are followed as
    ``urllib`` follows them; URLs that need a proxy (the environment's, as ``urllib``
    finds it) or carry user information are read with ``urllib`` itself, without
    keeping connections.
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
        if not any(k.lower() == "user-agent" for k in self._headers):
            self._headers["User-Agent"] = _USER_AGENT
        self._size: int | None = None
        # The first 206 response's ETag, once ``_etag_seen`` (``None`` if it had none:
        # a tag appearing later is a change as well). Both guarded by ``_lock``.
        self._etag: str | None = None
        self._etag_seen = False
        self._lock = threading.Lock()
        # Idle connections by (scheme, host[:port]), guarded by ``_lock``.
        self._idle: dict[tuple[str, str], list[http.client.HTTPConnection]] = {}
        self._closed = False
        self._proxies = urllib.request.getproxies()

    # ---- one request ---------------------------------------------------------------

    def _direct(self, parts: urllib.parse.SplitResult) -> bool:
        """Whether ``parts`` is fetched over a kept connection rather than by ``urllib``."""
        if "@" in parts.netloc:
            return False
        scheme = parts.scheme.lower()
        return scheme not in self._proxies or bool(urllib.request.proxy_bypass(parts.netloc))

    def _take(self, key: tuple[str, str]) -> tuple[http.client.HTTPConnection, bool]:
        """An idle connection to ``key`` (reused: True) or a new one."""
        with self._lock:
            idle = self._idle.get(key)
            if idle:
                return idle.pop(), True
        scheme, netloc = key
        if scheme == "https":
            return http.client.HTTPSConnection(netloc, timeout=self._timeout), False
        return http.client.HTTPConnection(netloc, timeout=self._timeout), False

    def _give(
        self, key: tuple[str, str], conn: http.client.HTTPConnection, resp: http.client.HTTPResponse
    ) -> None:
        # Only a connection whose response is read to the end and that the server keeps
        # open can carry another request.
        if resp.isclosed() and not resp.will_close:
            with self._lock:
                if not self._closed:
                    self._idle.setdefault(key, []).append(conn)
                    return
        conn.close()

    def _fetch_kept(
        self, parts: urllib.parse.SplitResult, headers: Mapping[str, str], limit: int
    ) -> tuple[int, str, Message, bytes]:
        key = (parts.scheme.lower(), parts.netloc)
        target = (parts.path or "/") + (f"?{parts.query}" if parts.query else "")
        while True:
            conn, reused = self._take(key)
            try:
                conn.request("GET", target, headers=dict(headers))
                resp = conn.getresponse()
            except ConnectionError:
                conn.close()
                # A kept connection the server closed while it was idle (servers drop
                # idle connections after a while). A GET changes nothing, so it is sent
                # again on another connection; a new connection that fails is an error,
                # so this ends after at most the idle connections.
                if reused:
                    continue
                raise
            except BaseException:
                conn.close()
                raise
            try:
                body = resp.read(limit) if 200 <= resp.status < 300 else b""
                if not resp.isclosed() and resp.length is not None and resp.length <= _DRAIN_LIMIT:
                    resp.read()
            except BaseException:
                conn.close()
                raise
            self._give(key, conn, resp)
            return resp.status, resp.reason, resp.headers, body

    def _fetch_urllib(
        self, url: str, headers: Mapping[str, str], limit: int
    ) -> tuple[int, str, Message, bytes]:
        req = urllib.request.Request(url, headers=dict(headers))
        try:
            with urllib.request.urlopen(req, timeout=self._timeout) as resp:
                return resp.status, resp.reason, resp.headers, resp.read(limit)
        except urllib.error.HTTPError as e:
            with e:
                return e.code, str(e.reason), e.headers, b""

    def _fetch(self, headers: Mapping[str, str], limit: int) -> tuple[int, str, Message, bytes]:
        """Status, reason, headers and (for a 2xx answer) up to ``limit`` bytes of the
        body of a GET of the URL, after redirects."""
        url = self.url
        for _ in range(_MAX_REDIRECTS + 1):
            parts = urllib.parse.urlsplit(url)
            if not self._direct(parts):
                return self._fetch_urllib(url, headers, limit)
            status, reason, msg, body = self._fetch_kept(parts, headers, limit)
            location = msg.get("Location")
            if status not in _REDIRECTS or location is None:
                return status, reason, msg, body
            url = urllib.parse.urljoin(url, location)
            if urllib.parse.urlsplit(url).scheme.lower() not in ("http", "https"):
                raise RemoteError(f"{self.url}: redirected to {url}, not http(s)", status)
        raise RemoteError(f"{self.url}: more than {_MAX_REDIRECTS} redirects", status)

    def _request(self, headers: Mapping[str, str], limit: int) -> tuple[int, str, Message, bytes]:
        try:
            return self._fetch(headers, limit)
        except RemoteError:
            raise
        except (OSError, http.client.HTTPException, ValueError) as e:
            raise RemoteError(f"{self.url}: {e}") from e

    # ---- RangeSource ---------------------------------------------------------------

    def _get(self, first: int, last: int) -> tuple[bytes, int | None]:
        """Bytes ``first..=last`` (fewer at the end of the object) and the total length."""
        headers = {**self._headers, "Range": f"bytes={first}-{last}"}
        with self._lock:
            etag = self._etag
        # If-Match uses strong comparison, so a weak tag would always fail with 412;
        # weak tags are still compared on the response below.
        if etag is not None and not etag.startswith("W/"):
            headers["If-Match"] = etag
        # One byte more than asked, to tell a body longer than the range.
        status, reason, msg, body = self._request(headers, last - first + 2)
        if status == 412:
            raise RemoteError(f"{self.url}: archive changed on the server (HTTP 412)", status)
        if status == 416:
            # The range starts at or past the end: what an empty object gives.
            m416 = re.fullmatch(r"bytes \*/(\d+)", (msg.get("Content-Range") or "").strip())
            return b"", int(m416.group(1)) if m416 else None
        if not 200 <= status < 300:
            raise RemoteError(f"{self.url}: HTTP {status} {reason}", status)
        if status != 206:
            raise RemoteError(
                f"{self.url}: server answered {status} to a Range request"
                " (Range requests are not supported?)",
                status,
            )
        m = _CONTENT_RANGE.match((msg.get("Content-Range") or "").strip())
        if m is None:
            raise RemoteError(f"{self.url}: missing or invalid Content-Range", status)
        start, end = int(m.group(1)), int(m.group(2))
        total = None if m.group(3) == "*" else int(m.group(3))
        want = end - start + 1
        if start != first or end > last or end < start:
            raise RemoteError(
                f"{self.url}: asked for bytes {first}-{last}, got {start}-{end}", status
            )
        if len(body) != want:
            raise RemoteError(f"{self.url}: expected {want} bytes, received {len(body)}", status)
        self._check_etag(msg.get("ETag"))
        return body, total

    def _check_etag(self, etag: str | None) -> None:
        with self._lock:
            if not self._etag_seen:
                self._etag, self._etag_seen = etag, True
            elif etag != self._etag:
                raise RemoteError(
                    f"{self.url}: archive changed on the server (ETag {self._etag!r}, now {etag!r})"
                )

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
        status, reason, _, body = self._request(self._headers, limit + 1)
        if not 200 <= status < 300:
            raise RemoteError(f"{self.url}: HTTP {status} {reason}", status)
        return body

    def close(self) -> None:
        """Closes the idle connections; a request after this opens and closes its own."""
        with self._lock:
            self._closed = True
            idle = [c for conns in self._idle.values() for c in conns]
            self._idle.clear()
        for c in idle:
            c.close()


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
