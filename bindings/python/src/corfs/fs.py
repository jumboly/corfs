"""An fsspec file system over a CORFS archive or collection (needs ``fsspec``).

Registered as the ``corfs`` protocol through the ``fsspec.specs`` entry point, and
modelled on fsspec's own archive file systems (``zip``, ``tar``): the container is
given as ``fo`` (a path or URL on any fsspec file system), optionally with
``target_protocol`` and ``target_options``, or through a chained URL::

    fs = fsspec.filesystem("corfs", fo="s3://bucket/world.corfs", target_options={"anon": True})
    with fsspec.open("corfs://map/osaka/roads.shp::s3://bucket/world.corfs") as f: ...

The container is read by range requests through its file system, so nothing is
downloaded as a whole. A name ending in ``.json`` (any case; for a URL, before any
query or fragment) is opened as a collection manifest, the rule of
``spec/collection.md`` section 2 that the ``corfs`` command and the viewer follow too.
Read-only: every writing
method raises :class:`~corfs.UnsupportedError`.
"""

from __future__ import annotations

import io
import os
import posixpath
from typing import Any

import fsspec
from fsspec.spec import AbstractFileSystem

from ._archive import DEFAULT_MAX_OPEN_ARCHIVES, Archive, Kind
from ._collection import MAX_MANIFEST_LEN, resolve_url
from ._core import DEFAULT_PREFIX_BYTES
from ._errors import NotFoundError, UnsupportedError
from ._source import FsspecSource, RangeSource

_BUFFER = 64 * 1024


def is_manifest_name(path: str) -> bool:
    """A name ending in ``.json`` (ASCII case ignored) is a collection manifest; for a
    URL (a name with ``://``), the part before the first ``?`` or ``#`` is looked at,
    while in other names those are plain characters (``spec/collection.md`` section 2)."""
    if "://" in path:
        path = path.split("#", 1)[0].split("?", 1)[0]
    return path.lower().endswith(".json")


def _is_local(fs: Any) -> bool:
    return "file" in (fs.protocol if isinstance(fs.protocol, tuple) else (fs.protocol,))


def open_on(
    fs: Any,
    path: str,
    *,
    mapped: bool = False,
    verify_files: bool = True,
    max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
) -> Archive:
    """Open the archive or manifest at ``path`` on the fsspec file system ``fs``.

    Local files are read with positioned reads (or memory-mapped with ``mapped=True``);
    files on other file systems with ``fs.cat_file`` ranges. A collection's archive
    references resolve against the manifest's location (for an http(s) URL with the
    rules of ``spec/collection.md`` section 4, query string included).
    """
    if _is_local(fs):
        local = fs._strip_protocol(path)
        if is_manifest_name(local):
            open_c = Archive.open_collection_mapped if mapped else Archive.open_collection_unmapped
            return open_c(local, verify_files=verify_files, max_open_archives=max_open_archives)
        open_a = Archive.open_mapped if mapped else Archive.open_unmapped
        return open_a(local, verify_files=verify_files)
    if not is_manifest_name(path):
        return Archive.open_remote(
            FsspecSource(fs, path), verify_files=verify_files, prefix_bytes=DEFAULT_PREFIX_BYTES
        )
    try:
        with fs.open(path, "rb") as f:
            manifest = f.read(MAX_MANIFEST_LEN + 1)
    except FileNotFoundError as e:
        raise NotFoundError(f"{path}: no such file") from e

    def source_for(ref: str) -> RangeSource:
        if path.lower().startswith(("http://", "https://")):
            return FsspecSource(fs, resolve_url(path, ref))
        return FsspecSource(fs, posixpath.join(posixpath.dirname(path), ref))

    return Archive.open_collection_remote(
        manifest, source_for, verify_files=verify_files, max_open_archives=max_open_archives
    )


class CorfsFileSystem(AbstractFileSystem):  # type: ignore[misc]
    """Read-only view of a CORFS archive or collection as an fsspec file system.

    Parameters
    ----------
    fo:
        The archive or manifest: a path or URL (resolved with fsspec, or on
        ``target_protocol`` if given), or an already opened :class:`~corfs.Archive`.
    target_protocol, target_options:
        The file system holding ``fo`` and its options, as for fsspec's ``zip``.
    mapped:
        For a local ``fo``: memory-map instead of positioned reads. Faster, but a
        failed read of a mapping (network file system) kills the process.
    verify_files:
        Check each whole-file read against its CRC-32C (see :class:`~corfs.Archive`).
    max_open_archives:
        For a collection, how many archives to keep open.
    """

    protocol = "corfs"
    root_marker = ""
    # Each instance holds open archive handles; like fsspec's zip, do not share
    # instances through the cache.
    cachable = False

    def __init__(
        self,
        fo: str | os.PathLike[str] | Archive = "",
        mode: str = "r",
        target_protocol: str | None = None,
        target_options: dict[str, Any] | None = None,
        *,
        mapped: bool = False,
        verify_files: bool = True,
        max_open_archives: int = DEFAULT_MAX_OPEN_ARCHIVES,
        **kwargs: Any,
    ) -> None:
        super().__init__(**kwargs)
        if mode != "r":
            raise UnsupportedError("CORFS archives are read-only")
        if isinstance(fo, Archive):
            self.archive = fo
            return
        url = os.fspath(fo)
        if not url:
            raise ValueError("fo= must name the archive or manifest")
        if target_protocol:
            fs = fsspec.filesystem(target_protocol, **(target_options or {}))
            path = fs._strip_protocol(url)
        else:
            fs, path = fsspec.core.url_to_fs(url, **(target_options or {}))
        self.archive = open_on(
            fs,
            path,
            mapped=mapped,
            verify_files=verify_files,
            max_open_archives=max_open_archives,
        )

    @classmethod
    def _strip_protocol(cls, path: Any) -> str:
        # Paths are always relative to the archive root, like fsspec's zip.
        p: str = super()._strip_protocol(path)
        return p.strip("/")

    def close(self) -> None:
        self.archive.close()

    # ---- reading ------------------------------------------------------------------

    @staticmethod
    def _join(d: str, name: str) -> str:
        return f"{d}/{name}" if d else name

    def info(self, path: str, **kwargs: Any) -> dict[str, Any]:
        path = self._strip_protocol(path)
        st = self.archive.stat(path)
        if st is None:
            raise FileNotFoundError(path)
        kind = "file" if st.kind == Kind.FILE else "directory"
        return {"name": path, "size": st.size, "type": kind}

    def ls(self, path: str, detail: bool = True, **kwargs: Any) -> list[Any]:
        path = self._strip_protocol(path)
        st = self.archive.stat(path)
        if st is None:
            raise FileNotFoundError(path)
        if st.kind == Kind.FILE:
            out = [{"name": path, "size": st.size, "type": "file"}]
        else:
            out = [
                {
                    "name": self._join(path, e.name),
                    "size": e.size,
                    "type": "file" if e.kind == Kind.FILE else "directory",
                }
                for e in self.archive.list(path)
            ]
        return out if detail else [o["name"] for o in out]

    def cat_file(
        self, path: str, start: int | None = None, end: int | None = None, **kwargs: Any
    ) -> bytes:
        path = self._strip_protocol(path)
        if start is None and end is None:
            data = self.archive.get(path)
            if data is None:
                raise self._not_a_file(path)
            return data
        f = self.archive.open_file(path)
        if f is None:
            raise self._not_a_file(path)
        with f:
            size = f.size
            s = 0 if start is None else (start if start >= 0 else max(size + start, 0))
            e = size if end is None else (end if end >= 0 else size + end)
            return f.read_at(s, e - s) if e > s else b""

    def _not_a_file(self, path: str) -> OSError:
        st = self.archive.stat(path)
        if st is not None and st.kind == Kind.DIR:
            return IsADirectoryError(path)
        return FileNotFoundError(path)

    def _open(
        self,
        path: str,
        mode: str = "rb",
        block_size: int | None = None,
        autocommit: bool = True,
        cache_options: dict[str, Any] | None = None,
        **kwargs: Any,
    ) -> io.BufferedReader:
        if mode != "rb":
            raise UnsupportedError("CORFS archives are read-only")
        path = self._strip_protocol(path)
        f = self.archive.open_file(path)
        if f is None:
            raise self._not_a_file(path)
        # Remote reads are one request each; buffering keeps small reads (parsers,
        # readline) from becoming one request apiece.
        return io.BufferedReader(f, buffer_size=block_size or _BUFFER)

    def ukey(self, path: str) -> str:
        info = self.info(path)
        return f"{id(self.archive)}:{info['name']}:{info['size']}"

    # ---- writing: not supported ---------------------------------------------------

    def _read_only(self, *args: Any, **kwargs: Any) -> Any:
        raise UnsupportedError("CORFS archives are read-only")

    mkdir = makedirs = rmdir = _read_only
    rm = rm_file = _rm = _read_only
    pipe_file = put_file = cp_file = mv = touch = _read_only
