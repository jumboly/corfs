"""Writes leaves.pmtiles, the fixture of `pmtiles_from_the_official_writer` in
../expand_tiles.rs, with the official Python writer (protomaps' `pmtiles` package,
3.8.2 when the fixture was made):

    python -m venv venv && venv/bin/pip install pmtiles==3.8.2
    PYTHONHASHSEED=0 venv/bin/python leaves.py

A fixed file rather than one written by the tests because the Rust `pmtiles` crate
that builds with this workspace's Rust (0.16) writes leaf directories wrongly, and the
versions that do not need a newer Rust.

Zooms 0 to 7 (21,845 tiles) with one-byte contents spread over 251 values, so that
the gzip-compressed directory overflows the 16 KiB root and the writer makes leaves;
then a run of 1,000 identical tiles at zoom 8. The test computes the same contents
from each tile's coordinates.
"""

from pmtiles.tile import Compression, TileType, tileid_to_zxy, zxy_to_tileid
from pmtiles.writer import Writer


def content(z, x, y):
    return bytes([(x * 73 + y * 151 + z * 31 + (x * y) % 7) % 251])


with open("leaves.pmtiles", "wb") as f:
    w = Writer(f)
    for tile_id in range(zxy_to_tileid(8, 0, 0)):
        w.write_tile(tile_id, content(*tileid_to_zxy(tile_id)))
    for tile_id in range(zxy_to_tileid(8, 0, 0), zxy_to_tileid(8, 0, 0) + 1000):
        w.write_tile(tile_id, b"sea")
    w.finalize(
        {
            "tile_type": TileType.PNG,
            "tile_compression": Compression.NONE,
            "center_zoom": 3,
        },
        {"name": "leaves"},
    )
