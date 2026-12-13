//! Just enough of a PMTiles v3 reader for `--expand pmtiles`: the header, every
//! directory (root and leaves) flattened into one sorted list of tile entries, the
//! metadata, and the tile IDs' Hilbert curve.
//!
//! Written here rather than taken from the `pmtiles` crate because that crate reads
//! asynchronously (it pulls in an async runtime for files), needs a newer Rust than
//! this workspace, and is built for serving tiles, not for refusing a damaged file: a
//! packer must notice overlapping or duplicated tiles, entries out of order and
//! counts that do not add up, and stop. What remains is small: gzip comes from
//! `flate2`; brotli and zstd (rare for directories) are refused rather than added as
//! dependencies.
//!
//! Every offset, length and count read from the file is checked against the file's
//! length or against the bytes actually decoded, with checked arithmetic, so a damaged
//! file is an error, never a panic or an allocation sized by a declaration.

use flate2::read::GzDecoder;
use std::fs::File;
use std::io::{self, BufReader, Read, Seek, SeekFrom};

pub const HEADER_LEN: u64 = 127;

/// A decompressed directory larger than this is refused. Real leaves are far smaller
/// (writers aim for leaves of thousands of entries, kilobytes to a megabyte or so),
/// and the cap is what keeps a small gzip stream from inflating without end.
pub const MAX_DIRECTORY_LEN: u64 = 64 << 20;

/// Leaf directories may nest below the root this many levels deep: the depth the
/// official reader follows (`pmtiles` for JavaScript gives up after 3). It also ends
/// any cycle of leaves pointing back at each other.
pub const MAX_LEAF_DEPTH: u32 = 3;

/// Tile IDs exist for zoom levels 0 to 31: the IDs of all of them fill most of a u64.
pub const MAX_ZOOM: u8 = 31;

/// The compression codes of the header (`internal_compression`, `tile_compression`);
/// 0 is "unknown".
pub const NONE: u8 = 1;
pub const GZIP: u8 = 2;
pub const BROTLI: u8 = 3;
pub const ZSTD: u8 = 4;

/// The fields of a v3 header, as stored.
#[derive(Debug, Clone)]
pub struct Header {
    pub root_offset: u64,
    pub root_length: u64,
    pub metadata_offset: u64,
    pub metadata_length: u64,
    pub leaf_offset: u64,
    pub leaf_length: u64,
    pub data_offset: u64,
    pub data_length: u64,
    pub addressed_tiles: u64,
    pub tile_entries: u64,
    pub internal_compression: u8,
    pub tile_compression: u8,
    pub tile_type: u8,
    pub min_zoom: u8,
    pub max_zoom: u8,
    /// Longitudes and latitudes in units of 1e-7 degree.
    pub min_lon_e7: i32,
    pub min_lat_e7: i32,
    pub max_lon_e7: i32,
    pub max_lat_e7: i32,
    pub center_zoom: u8,
    pub center_lon_e7: i32,
    pub center_lat_e7: i32,
}

/// A run of tiles with the same contents: tiles `tile_id .. tile_id + run_length`,
/// whose data is `length` bytes at `offset` in the tile data section.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct Entry {
    pub tile_id: u64,
    pub offset: u64,
    pub length: u32,
    pub run_length: u32,
}

impl Entry {
    /// The first tile ID after the run (no overflow: checked when the entry is read).
    pub fn end(&self) -> u64 {
        self.tile_id + u64::from(self.run_length)
    }
}

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

fn u64_at(b: &[u8], at: usize) -> u64 {
    let mut a = [0; 8];
    a.copy_from_slice(&b[at..at + 8]);
    u64::from_le_bytes(a)
}

fn i32_at(b: &[u8], at: usize) -> i32 {
    let mut a = [0; 4];
    a.copy_from_slice(&b[at..at + 4]);
    i32::from_le_bytes(a)
}

/// Bytes `at .. at + len` of the file, which must lie within it.
fn read_range(f: &File, file_len: u64, at: u64, len: u64, what: &str) -> io::Result<Vec<u8>> {
    if at.checked_add(len).is_none_or(|end| end > file_len) {
        return Err(bad(format!("{what} out of range")));
    }
    let len = usize::try_from(len).map_err(|_| bad(format!("{what} too large")))?;
    let mut r = f;
    r.seek(SeekFrom::Start(at))?;
    let mut buf = vec![0; len];
    r.read_exact(&mut buf)?;
    Ok(buf)
}

/// Reads and checks the header: a v3 header whose sections lie within the file.
/// Older versions are refused by name (`PM` followed by the version as a u16).
pub fn read_header(f: &File) -> io::Result<Header> {
    let file_len = f.metadata()?.len();
    if file_len < HEADER_LEN {
        return Err(bad("too short for a PMTiles header"));
    }
    let b = read_range(f, file_len, 0, HEADER_LEN, "header")?;
    if !b.starts_with(b"PMTiles") {
        if b.starts_with(b"PM") && b[3] == 0 && (1..=2).contains(&b[2]) {
            return Err(bad(format!(
                "PMTiles version {} is not supported (version 3 only)",
                b[2]
            )));
        }
        return Err(bad("not a PMTiles archive"));
    }
    if b[7] != 3 {
        return Err(bad(format!(
            "PMTiles version {} is not supported (version 3 only)",
            b[7]
        )));
    }
    let h = Header {
        root_offset: u64_at(&b, 8),
        root_length: u64_at(&b, 16),
        metadata_offset: u64_at(&b, 24),
        metadata_length: u64_at(&b, 32),
        leaf_offset: u64_at(&b, 40),
        leaf_length: u64_at(&b, 48),
        data_offset: u64_at(&b, 56),
        data_length: u64_at(&b, 64),
        addressed_tiles: u64_at(&b, 72),
        tile_entries: u64_at(&b, 80),
        internal_compression: b[97],
        tile_compression: b[98],
        tile_type: b[99],
        min_zoom: b[100],
        max_zoom: b[101],
        min_lon_e7: i32_at(&b, 102),
        min_lat_e7: i32_at(&b, 106),
        max_lon_e7: i32_at(&b, 110),
        max_lat_e7: i32_at(&b, 114),
        center_zoom: b[118],
        center_lon_e7: i32_at(&b, 119),
        center_lat_e7: i32_at(&b, 123),
    };
    for (what, at, len) in [
        ("root directory", h.root_offset, h.root_length),
        ("metadata", h.metadata_offset, h.metadata_length),
        ("leaf directories", h.leaf_offset, h.leaf_length),
        ("tile data", h.data_offset, h.data_length),
    ] {
        if at.checked_add(len).is_none_or(|end| end > file_len) {
            return Err(bad(format!("{what} out of range")));
        }
    }
    match h.internal_compression {
        NONE | GZIP => {}
        BROTLI | ZSTD => {
            return Err(bad(format!(
                "directories compressed with {} are not supported (only none and gzip)",
                compression_name(h.internal_compression)
            )));
        }
        c => return Err(bad(format!("unknown internal compression {c}"))),
    }
    Ok(h)
}

/// The name of a compression code, as `pmtiles show` prints it.
pub fn compression_name(c: u8) -> &'static str {
    match c {
        NONE => "none",
        GZIP => "gzip",
        BROTLI => "br",
        ZSTD => "zstd",
        _ => "unknown",
    }
}

/// Decompresses one directory (or the metadata) read from the file, refusing more than
/// `MAX_DIRECTORY_LEN` bytes of output and data after the end of a gzip stream.
fn decompress(raw: Vec<u8>, compression: u8, what: &str) -> io::Result<Vec<u8>> {
    if compression == NONE {
        if raw.len() as u64 > MAX_DIRECTORY_LEN {
            return Err(bad(format!("{what} too large")));
        }
        return Ok(raw);
    }
    // `read_header` lets only none and gzip through.
    let mut d = GzDecoder::new(&raw[..]);
    let mut out = Vec::new();
    (&mut d)
        .take(MAX_DIRECTORY_LEN + 1)
        .read_to_end(&mut out)
        .map_err(|e| bad(format!("{what}: {e}")))?;
    if out.len() as u64 > MAX_DIRECTORY_LEN {
        return Err(bad(format!(
            "{what} decompresses to more than {MAX_DIRECTORY_LEN} bytes"
        )));
    }
    if !d.into_inner().is_empty() {
        return Err(bad(format!(
            "{what}: data after the end of its gzip stream"
        )));
    }
    Ok(out)
}

/// A cursor over the varints of a directory.
struct Varints<'a> {
    b: &'a [u8],
    at: usize,
}

impl Varints<'_> {
    fn next(&mut self) -> io::Result<u64> {
        let mut v = 0u64;
        for shift in (0..64).step_by(7) {
            let byte = *self
                .b
                .get(self.at)
                .ok_or_else(|| bad("directory ends inside a varint"))?;
            self.at += 1;
            let bits = u64::from(byte & 0x7f);
            // The tenth byte may only hold the top bit of a u64.
            if shift == 63 && bits > 1 {
                return Err(bad("varint overflows 64 bits"));
            }
            v |= bits << shift;
            if byte & 0x80 == 0 {
                return Ok(v);
            }
        }
        Err(bad("varint overflows 64 bits"))
    }

    fn next_u32(&mut self, what: &str) -> io::Result<u32> {
        u32::try_from(self.next()?).map_err(|_| bad(format!("{what} exceeds 32 bits")))
    }
}

/// Decodes a directory: entries as stored (a run length of 0 is a leaf pointer, whose
/// offset and length are within the leaf section). Every entry needs at least four
/// bytes, so the declared count is checked against the bytes before anything is
/// reserved for it.
fn parse_directory(b: &[u8]) -> io::Result<Vec<Entry>> {
    let mut v = Varints { b, at: 0 };
    let n = v.next()?;
    let left = (b.len() - v.at) as u64;
    if n > left / 4 {
        return Err(bad("directory declares more entries than it holds"));
    }
    let n = n as usize;
    let mut e = vec![
        Entry {
            tile_id: 0,
            offset: 0,
            length: 0,
            run_length: 0,
        };
        n
    ];
    let mut id = 0u64;
    for (i, x) in e.iter_mut().enumerate() {
        let delta = v.next()?;
        // IDs ascend: the same ID twice would be two answers for one tile.
        if i > 0 && delta == 0 {
            return Err(bad("directory repeats a tile ID"));
        }
        id = id
            .checked_add(delta)
            .ok_or_else(|| bad("tile ID overflows"))?;
        x.tile_id = id;
    }
    for x in e.iter_mut() {
        x.run_length = v.next_u32("run length")?;
    }
    for x in e.iter_mut() {
        x.length = v.next_u32("length")?;
        if x.length == 0 {
            return Err(bad("directory entry of length 0"));
        }
    }
    for i in 0..n {
        let raw = v.next()?;
        // 0 means "right after the previous entry's data"; anything else is offset + 1.
        e[i].offset = if raw == 0 {
            let p = i
                .checked_sub(1)
                .map(|j| e[j])
                .ok_or_else(|| bad("first directory entry has no offset"))?;
            p.offset
                .checked_add(u64::from(p.length))
                .ok_or_else(|| bad("offset overflows"))?
        } else {
            raw - 1
        };
    }
    if v.at != b.len() {
        return Err(bad("data after the end of a directory"));
    }
    Ok(e)
}

/// One tile ID past the last tile of zoom `MAX_ZOOM`: the sum of 4^z for z ≤ 31.
pub const END_TILE_ID: u64 = ((1u128 << 64) / 3) as u64;

/// The first tile ID of zoom `z` (≤ 32): the number of tiles of all lower zooms.
pub fn zoom_start(z: u8) -> u64 {
    ((1u128 << (2 * u32::from(z))) / 3) as u64
}

/// Reads every directory, following leaf pointers, and returns the tile entries in
/// ascending tile ID order. Fails on anything a reader would have to guess about:
/// a tile reachable twice (overlapping runs, a leaf read twice, entries out of
/// order), data or leaves outside their sections, IDs past zoom 31, leaves nested
/// deeper than `MAX_LEAF_DEPTH`, and counts the header gives that do not match.
pub fn read_entries(f: &File, h: &Header) -> io::Result<Vec<Entry>> {
    let file_len = f.metadata()?.len();
    let mut out = Vec::new();
    let root = read_range(f, file_len, h.root_offset, h.root_length, "root directory")?;
    let root = decompress(root, h.internal_compression, "root directory")?;
    walk(f, file_len, h, &parse_directory(&root)?, 0, &mut out)?;
    if h.tile_entries != 0 && h.tile_entries != out.len() as u64 {
        return Err(bad(format!(
            "the header counts {} tile entries, the directories hold {}",
            h.tile_entries,
            out.len()
        )));
    }
    let addressed: u64 = out.iter().map(|e| u64::from(e.run_length)).sum();
    if h.addressed_tiles != 0 && h.addressed_tiles != addressed {
        return Err(bad(format!(
            "the header counts {} addressed tiles, the directories address {addressed}",
            h.addressed_tiles
        )));
    }
    Ok(out)
}

fn walk(
    f: &File,
    file_len: u64,
    h: &Header,
    dir: &[Entry],
    depth: u32,
    out: &mut Vec<Entry>,
) -> io::Result<()> {
    for e in dir {
        // Every tile after every tile before it, across leaves too: no tile twice.
        if out.last().is_some_and(|p: &Entry| e.tile_id < p.end()) {
            return Err(bad(format!(
                "tile {} is out of order or listed twice",
                e.tile_id
            )));
        }
        if e.run_length == 0 {
            if depth >= MAX_LEAF_DEPTH {
                return Err(bad(format!(
                    "leaf directories nested more than {MAX_LEAF_DEPTH} deep"
                )));
            }
            let end = e
                .offset
                .checked_add(u64::from(e.length))
                .ok_or_else(|| bad("leaf directory out of range"))?;
            if end > h.leaf_length {
                return Err(bad("leaf directory out of range"));
            }
            let at = h.leaf_offset + e.offset;
            let raw = read_range(f, file_len, at, u64::from(e.length), "leaf directory")?;
            let leaf =
                parse_directory(&decompress(raw, h.internal_compression, "leaf directory")?)?;
            // A leaf holds the tiles from its pointer's ID on.
            if leaf.first().is_some_and(|x| x.tile_id < e.tile_id) {
                return Err(bad(format!(
                    "leaf directory for tiles from {} starts at tile {}",
                    e.tile_id, leaf[0].tile_id
                )));
            }
            walk(f, file_len, h, &leaf, depth + 1, out)?;
        } else {
            if e.tile_id
                .checked_add(u64::from(e.run_length))
                .is_none_or(|end| end > END_TILE_ID)
            {
                return Err(bad(format!(
                    "tile {} is beyond zoom level {MAX_ZOOM}",
                    e.tile_id
                )));
            }
            if e.offset
                .checked_add(u64::from(e.length))
                .is_none_or(|end| end > h.data_length)
            {
                return Err(bad(format!("data of tile {} out of range", e.tile_id)));
            }
            if out.len() == u32::MAX as usize {
                return Err(bad("more than 2^32 - 1 tile entries"));
            }
            out.push(*e);
        }
    }
    Ok(())
}

/// The metadata, decompressed as it is read (it is stored as it is, so its size is
/// not bounded here).
pub fn metadata<'a>(f: &'a File, h: &Header) -> io::Result<Box<dyn Read + 'a>> {
    let mut r = f;
    r.seek(SeekFrom::Start(h.metadata_offset))?;
    let raw = BufReader::new(r).take(h.metadata_length);
    Ok(match h.internal_compression {
        GZIP => Box::new(GzDecoder::new(raw)),
        _ => Box::new(raw),
    })
}

/// The stored bytes of entry `e`'s tile (within the file: checked by `read_entries`).
pub fn tile<'a>(f: &'a File, h: &Header, e: &Entry) -> io::Result<impl Read + 'a> {
    let mut r = f;
    r.seek(SeekFrom::Start(h.data_offset + e.offset))?;
    Ok(BufReader::new(r).take(u64::from(e.length)))
}

/// The zoom, column and row (XYZ: row 0 at the top) of tile `id`, or `None` past zoom
/// 31. The ID numbers zoom levels in turn, each along a Hilbert curve.
pub fn zxy(id: u64) -> Option<(u8, u32, u32)> {
    if id >= END_TILE_ID {
        return None;
    }
    let mut z = 0u8;
    while zoom_start(z + 1) <= id {
        z += 1;
    }
    let mut t = id - zoom_start(z);
    let (mut x, mut y) = (0u32, 0u32);
    // `s` doubles up to 2^z, which fits a u32 for z ≤ 31.
    let mut s = 1u32;
    while s < 1u32 << z {
        let rx = ((t >> 1) & 1) as u32;
        let ry = ((t ^ u64::from(rx)) & 1) as u32;
        if ry == 0 {
            if rx == 1 {
                x = s - 1 - x;
                y = s - 1 - y;
            }
            std::mem::swap(&mut x, &mut y);
        }
        x += s * rx;
        y += s * ry;
        t >>= 2;
        s *= 2;
    }
    Some((z, x, y))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn hilbert_ids() {
        assert_eq!(zxy(0), Some((0, 0, 0)));
        // Zoom 1 goes around its four tiles from the top left, down, right, up.
        assert_eq!(zxy(1), Some((1, 0, 0)));
        assert_eq!(zxy(2), Some((1, 0, 1)));
        assert_eq!(zxy(3), Some((1, 1, 1)));
        assert_eq!(zxy(4), Some((1, 1, 0)));
        assert_eq!(zxy(5), Some((2, 0, 0)));
        assert_eq!(zoom_start(32), END_TILE_ID);
        let (z, _, _) = zxy(END_TILE_ID - 1).unwrap();
        assert_eq!(z, 31);
        assert_eq!(zxy(END_TILE_ID), None);
        // Each zoom's IDs visit every tile once.
        for z in 0..6u8 {
            let mut seen = std::collections::HashSet::new();
            for id in zoom_start(z)..zoom_start(z + 1) {
                let (zz, x, y) = zxy(id).unwrap();
                assert_eq!(zz, z);
                assert!(x < 1 << z && y < 1 << z);
                assert!(seen.insert((x, y)));
            }
        }
    }

    #[test]
    fn varints_and_directories() {
        let dir = |b: &[u8]| parse_directory(b);
        // One entry: id 5, run 1, length 3, offset 0 (stored as 1).
        assert_eq!(
            dir(&[1, 5, 1, 3, 1]).unwrap(),
            vec![Entry {
                tile_id: 5,
                offset: 0,
                length: 3,
                run_length: 1
            }]
        );
        // Two entries, the second contiguous with the first.
        let e = dir(&[2, 0, 1, 1, 2, 3, 4, 1, 0]).unwrap();
        assert_eq!(e[1].tile_id, 1);
        assert_eq!(e[1].offset, 3);
        assert!(dir(&[2, 0, 0, 1, 1, 1, 1, 1, 0]).is_err(), "repeated ID");
        assert!(dir(&[1, 0, 1, 0, 1]).is_err(), "length 0");
        assert!(dir(&[1, 0, 1, 1, 0]).is_err(), "first offset omitted");
        assert!(dir(&[1, 0, 1, 1, 1, 0]).is_err(), "trailing byte");
        assert!(dir(&[200, 1]).is_err(), "count beyond the bytes");
        assert!(dir(&[1, 0x80]).is_err(), "cut varint");
        let mut over = vec![1];
        over.extend_from_slice(&[0xff; 10]);
        assert!(dir(&over).is_err(), "varint past 64 bits");
    }
}
