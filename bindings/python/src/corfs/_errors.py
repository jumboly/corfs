"""Exception types.

Each kind of failure has its own class so callers can tell a damaged archive from a
network outage without parsing messages. The classes also derive from the closest
built-in exception, so code that already catches ``FileNotFoundError`` or
``OSError`` keeps working.
"""

from __future__ import annotations


class CorfsError(Exception):
    """Base class of every error raised by this package."""


class NotFoundError(CorfsError, FileNotFoundError):
    """An archive or manifest file does not exist, or a directory to list is not there.

    A path that is simply absent inside an archive is not an error: ``stat``,
    ``get`` and ``open_file`` return ``None`` for it.
    """


class CorruptError(CorfsError, ValueError):
    """The bytes are not a valid CORFS archive (bad magic, CRC mismatch, an extent
    outside the archive, ...)."""


class UnsupportedVersionError(CorfsError):
    """An archive or manifest of a format version, or with flags, this reader does not know.

    Kept apart from :class:`CorruptError` so that a user who meets a newer file can
    tell that upgrading the reader is the fix, not replacing the file.
    """


class CorfsIOError(CorfsError, OSError):
    """Reading the underlying storage failed (operating system error, short read)."""


class RemoteError(CorfsIOError):
    """A range request failed: network error, timeout, HTTP status, a server without
    Range support, or a response that does not match what was asked.

    ``status`` is the HTTP status code when there was one, else ``None``.
    """

    def __init__(self, message: str, status: int | None = None) -> None:
        super().__init__(message)
        self.status = status

    def __str__(self) -> str:
        # OSError formats (errno, strerror) pairs specially; a plain message is clearer.
        return str(self.args[0]) if self.args else ""


class UnsupportedError(CorfsError, NotImplementedError):
    """The operation is not available here: writing, or zero-copy access to an archive
    that is not memory-mapped."""


class CollectionError(CorfsError):
    """An invalid collection manifest, or an archive a manifest row refers to that is
    missing or does not match its row (size, root CRC-32C, case mode).

    A missing archive is reported with this class, never as "not found", because
    answering "no such file" for a broken deployment would hide the breakage
    (``spec/collection.md`` section 8). The original error is in ``__cause__``.
    """
