"""Read CORFS archives (Cloud Optimized Read-Only File Store) in pure Python.

A CORFS archive is a persistent, read-only ``Map<Path, Bytes>`` in one file, readable
from a local file (memory-mapped or with positioned reads) or over HTTP Range
requests. This package is an independent reader written from ``spec/format.md``; it
has no required dependencies. Creating, verifying and
extracting archives is done with the ``corfs`` command-line tool.

    with corfs.Archive.open_mapped("dataset.corfs") as a:
        data = a.get("map/osaka/roads.shp")
        for e in a.list("map/osaka"):
            print(e.name, e.kind, e.size)

With fsspec installed, ``corfs://`` URLs work too (see :mod:`corfs.fs`).
"""

from ._archive import (
    Archive,
    CorfsFile,
    Entry,
    Kind,
    ListKinds,
    Stat,
)
from ._crc import IMPLEMENTATION as CRC32C_IMPLEMENTATION
from ._errors import (
    CorfsError,
    CorfsIOError,
    CorruptError,
    NotFoundError,
    RemoteError,
    UnsupportedError,
    UnsupportedVersionError,
)
from ._source import FileSource, FsspecSource, HttpSource, RangeSource

__version__ = "0.1.1"

__all__ = [
    "CRC32C_IMPLEMENTATION",
    "Archive",
    "CorfsError",
    "CorfsFile",
    "CorfsIOError",
    "CorruptError",
    "Entry",
    "FileSource",
    "FsspecSource",
    "HttpSource",
    "Kind",
    "ListKinds",
    "NotFoundError",
    "RangeSource",
    "RemoteError",
    "Stat",
    "UnsupportedError",
    "UnsupportedVersionError",
]
