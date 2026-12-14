//! Tilesets (PMTiles, MBTiles) read as a directory for `--expand`:
//!
//! ```text
//! header.json      what a server needs to serve the tiles (type, compression, zooms)
//! metadata.json    the tileset's own metadata
//! {z}/{x}/{y}.ext  the tiles, XYZ (row 0 at the top), ext from the tile type
//! ```
//!
//! The walk asks for one directory at a time in name order, which for numbers is not
//! the containers' order (`10` sorts before `9`, and PMTiles orders tiles along a
//! Hilbert curve). So a tileset keeps its list of tiles (PMTiles: the directory
//! entries; MBTiles: the database's own index), and when the walk lists a zoom level,
//! the tiles of that level are gathered into a table sorted by column and row, held
//! while the walk is inside that level: 12 bytes per tile of the level.

use crate::pmtiles;
use flate2::read::GzDecoder;
#[cfg(feature = "mbtiles")]
use std::fmt::Write as _;
use std::fs::File;
use std::io::{self, Read};

/// `--tile-compression`: what to do with tiles stored compressed.
#[derive(Clone, Copy, PartialEq, Eq, Debug, Default, clap::ValueEnum)]
pub enum TileCompression {
    /// Store the tiles' bytes as they are; `header.json` says how they are compressed
    #[default]
    Keep,
    /// Decompress gzip-compressed tiles (other compressions are an error)
    Decompress,
}

/// How the tiles of a set are compressed, as stored in the container.
#[derive(Clone, Copy, PartialEq, Eq, Debug)]
pub enum Stored {
    None,
    Gzip,
    /// Brotli, zstd or unknown (PMTiles only): kept as it is, never checked.
    Other(u8),
}

impl Stored {
    fn name(self) -> &'static str {
        match self {
            Stored::None => "none",
            Stored::Gzip => "gzip",
            Stored::Other(c) => pmtiles::compression_name(c),
        }
    }
}

/// One tile of a zoom level: its column and row (XYZ), and for PMTiles the index of
/// its directory entry.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub struct Row {
    pub x: u32,
    pub y: u32,
    pub entry: u32,
}

pub enum Source {
    Pmtiles {
        file: File,
        header: pmtiles::Header,
        entries: Vec<pmtiles::Entry>,
    },
    #[cfg(feature = "mbtiles")]
    Mbtiles {
        db: crate::mbtiles::Mbtiles,
        /// `metadata.json`, made from the metadata table.
        metadata_json: String,
    },
}

pub struct Tileset {
    pub label: String,
    /// The tiles' file extension, from the tile type.
    pub ext: &'static str,
    /// Zoom levels that have tiles, ascending.
    pub zooms: Vec<u8>,
    pub header_json: String,
    stored: Stored,
    decompress: bool,
    source: Source,
    /// Dropped after `source` (fields drop in order): Windows cannot delete an open file.
    _temp: Option<tempfile::NamedTempFile>,
}

fn bad(why: impl Into<String>) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, why.into())
}

/// What `header.json` says, in the words of the PMTiles header (as `pmtiles show
/// --header-json` names them).
pub struct HeaderInfo {
    pub container: &'static str,
    pub tile_type: &'static str,
    /// After `--tile-compression`: what the stored tiles are.
    pub tile_compression: &'static str,
    pub minzoom: Option<u8>,
    pub maxzoom: Option<u8>,
    pub bounds: Option<[f64; 4]>,
    pub center: Option<[f64; 3]>,
}

impl HeaderInfo {
    /// One key per line, in a fixed order, so that the same tileset gives the same bytes.
    pub fn to_json(&self) -> String {
        let num = |v: Option<u8>| v.map_or("null".to_owned(), |v| v.to_string());
        let arr = |v: Option<&[f64]>| {
            v.map_or("null".to_owned(), |v| {
                let items: Vec<String> = v.iter().map(|x| x.to_string()).collect();
                format!("[{}]", items.join(", "))
            })
        };
        format!(
            "{{\n  \"container\": \"{}\",\n  \"tile_type\": \"{}\",\n  \"tile_compression\": \"{}\",\n  \
             \"minzoom\": {},\n  \"maxzoom\": {},\n  \"bounds\": {},\n  \"center\": {}\n}}\n",
            self.container,
            self.tile_type,
            self.tile_compression,
            num(self.minzoom),
            num(self.maxzoom),
            arr(self.bounds.as_ref().map(|b| &b[..])),
            arr(self.center.as_ref().map(|c| &c[..])),
        )
    }
}

/// `s` as a JSON string.
#[cfg(feature = "mbtiles")]
fn json_string(s: &str) -> String {
    let mut out = String::with_capacity(s.len() + 2);
    out.push('"');
    for c in s.chars() {
        match c {
            '"' => out.push_str("\\\""),
            '\\' => out.push_str("\\\\"),
            '\n' => out.push_str("\\n"),
            '\r' => out.push_str("\\r"),
            '\t' => out.push_str("\\t"),
            c if c < ' ' => {
                let _ = write!(out, "\\u{:04x}", c as u32);
            }
            c => out.push(c),
        }
    }
    out.push('"');
    out
}

/// The extension and `header.json` name of a PMTiles tile type; unknown types are an
/// error rather than a guess.
fn pmtiles_type(t: u8) -> io::Result<(&'static str, &'static str)> {
    Ok(match t {
        1 => ("mvt", "mvt"),
        2 => ("png", "png"),
        3 => ("jpg", "jpeg"),
        4 => ("webp", "webp"),
        5 => ("avif", "avif"),
        t => {
            return Err(bad(format!(
                "tile type {t} is unknown, so the tiles' file extension is too"
            )));
        }
    })
}

fn e7(v: i32) -> f64 {
    f64::from(v) / 1e7
}

fn check_decompress(stored: Stored, decompress: bool) -> io::Result<()> {
    if decompress && matches!(stored, Stored::Other(_)) {
        return Err(bad(format!(
            "tiles compressed with {} cannot be decompressed (only gzip); \
             use --tile-compression keep",
            stored.name()
        )));
    }
    Ok(())
}

impl Tileset {
    pub fn open_pmtiles(
        label: String,
        file: File,
        temp: Option<tempfile::NamedTempFile>,
        decompress: bool,
    ) -> io::Result<Tileset> {
        let header = pmtiles::read_header(&file)?;
        let (ext, tile_type) = pmtiles_type(header.tile_type)?;
        let stored = match header.tile_compression {
            pmtiles::NONE => Stored::None,
            pmtiles::GZIP => Stored::Gzip,
            c => Stored::Other(c),
        };
        check_decompress(stored, decompress)?;
        let entries = pmtiles::read_entries(&file, &header)?;
        let mut has = [false; pmtiles::MAX_ZOOM as usize + 1];
        for e in &entries {
            // `read_entries` keeps every tile within zoom 31.
            let first = pmtiles::zxy(e.tile_id).map_or(0, |t| t.0);
            let last = pmtiles::zxy(e.end() - 1).map_or(0, |t| t.0);
            for z in first..=last {
                has[usize::from(z)] = true;
            }
        }
        let zooms = (0..=pmtiles::MAX_ZOOM)
            .filter(|&z| has[usize::from(z)])
            .collect();
        let after = if decompress && stored == Stored::Gzip {
            Stored::None
        } else {
            stored
        };
        let h = &header;
        let header_json = HeaderInfo {
            container: "pmtiles",
            tile_type,
            tile_compression: after.name(),
            minzoom: Some(h.min_zoom),
            maxzoom: Some(h.max_zoom),
            bounds: Some([
                e7(h.min_lon_e7),
                e7(h.min_lat_e7),
                e7(h.max_lon_e7),
                e7(h.max_lat_e7),
            ]),
            center: Some([
                e7(h.center_lon_e7),
                e7(h.center_lat_e7),
                f64::from(h.center_zoom),
            ]),
        }
        .to_json();
        Ok(Tileset {
            label,
            ext,
            zooms,
            header_json,
            stored,
            decompress,
            source: Source::Pmtiles {
                file,
                header,
                entries,
            },
            _temp: temp,
        })
    }

    #[cfg(feature = "mbtiles")]
    pub fn open_mbtiles(
        label: String,
        path: &std::path::Path,
        temp: Option<tempfile::NamedTempFile>,
        decompress: bool,
    ) -> io::Result<Tileset> {
        let m = crate::mbtiles::Mbtiles::open(path)?;
        let meta = m.metadata()?;
        let text = |name: &str| {
            meta.iter().find(|(n, _)| n == name).map(|(_, v)| match v {
                crate::mbtiles::Value::Text(s) => s.clone(),
                crate::mbtiles::Value::Number(s) => s.clone(),
            })
        };
        let format = text("format").ok_or_else(|| bad("the metadata has no format"))?;
        // `pbf` is the MBTiles name for Mapbox Vector Tiles, which PMTiles calls `mvt`:
        // one name for the same tiles, whichever container they came from.
        let (ext, tile_type) = match format.as_str() {
            "pbf" => ("mvt", "mvt"),
            "png" => ("png", "png"),
            "jpg" => ("jpg", "jpeg"),
            "webp" => ("webp", "webp"),
            f => {
                return Err(bad(format!(
                    "format {} is unknown (pbf, png, jpg or webp), so the tiles' file \
                     extension is too",
                    json_string(f)
                )));
            }
        };
        let numbers = |name: &str, n: usize| -> io::Result<Option<Vec<f64>>> {
            let Some(s) = text(name) else {
                return Ok(None);
            };
            let v: Vec<f64> = s
                .split(',')
                .map(|p| p.trim().parse::<f64>().ok().filter(|x| x.is_finite()))
                .collect::<Option<_>>()
                .filter(|v: &Vec<f64>| v.len() == n)
                .ok_or_else(|| {
                    bad(format!(
                        "metadata {name} is {}, not {n} numbers separated by commas",
                        json_string(&s)
                    ))
                })?;
            Ok(Some(v))
        };
        let bounds = numbers("bounds", 4)?.map(|v| [v[0], v[1], v[2], v[3]]);
        let center = numbers("center", 3)?.map(|v| [v[0], v[1], v[2]]);
        let zooms = m.zooms()?;
        // MBTiles does not say whether tiles are compressed (vector tiles are gzip by
        // convention, not always): the first tile decides, and every tile is then
        // checked against it as it is read, so `header.json` cannot be wrong.
        let stored = match m.first_tile()? {
            Some(t) if t.starts_with(&[0x1f, 0x8b]) => Stored::Gzip,
            _ => Stored::None,
        };
        check_decompress(stored, decompress)?;
        let after = if decompress { Stored::None } else { stored };
        let header_json = HeaderInfo {
            container: "mbtiles",
            tile_type,
            tile_compression: after.name(),
            minzoom: zooms.first().copied(),
            maxzoom: zooms.last().copied(),
            bounds,
            center,
        }
        .to_json();
        let mut metadata_json = String::from("{");
        for (i, (name, value)) in meta.iter().enumerate() {
            let sep = if i == 0 { "" } else { "," };
            let v = match value {
                crate::mbtiles::Value::Text(s) => json_string(s),
                crate::mbtiles::Value::Number(s) => s.clone(),
            };
            let _ = write!(metadata_json, "{sep}\n  {}: {v}", json_string(name));
        }
        metadata_json.push_str(if meta.is_empty() { "}\n" } else { "\n}\n" });
        Ok(Tileset {
            label,
            ext,
            zooms,
            header_json,
            stored,
            decompress,
            source: Source::Mbtiles {
                db: m,
                metadata_json,
            },
            _temp: temp,
        })
    }

    /// The tiles of zoom level `z`, sorted by column and row.
    pub fn zoom(&self, z: u8) -> io::Result<Vec<Row>> {
        let mut rows = Vec::new();
        match &self.source {
            Source::Pmtiles { entries, .. } => {
                let (lo, hi) = (pmtiles::zoom_start(z), pmtiles::zoom_start(z + 1));
                let first = entries.partition_point(|e| e.end() <= lo);
                let within = || {
                    entries[first..]
                        .iter()
                        .enumerate()
                        .take_while(|(_, e)| e.tile_id < hi)
                        .map(|(i, e)| (first + i, e.tile_id.max(lo)..e.end().min(hi)))
                };
                let n: u64 = within().map(|(_, r)| r.end - r.start).sum();
                reserve(&mut rows, n, z)?;
                for (i, ids) in within() {
                    for id in ids {
                        let (_, x, y) = pmtiles::zxy(id).ok_or_else(|| bad("tile ID"))?;
                        // `read_entries` caps the entries at u32::MAX.
                        rows.push(Row {
                            x,
                            y,
                            entry: i as u32,
                        });
                    }
                }
                rows.sort_unstable();
            }
            #[cfg(feature = "mbtiles")]
            Source::Mbtiles { db, .. } => {
                db.zoom(z, &mut |x, y| {
                    if rows.len() == rows.capacity() {
                        let more = rows.len().max(1024) as u64;
                        reserve(&mut rows, more, z)?;
                    }
                    rows.push(Row { x, y, entry: 0 });
                    Ok(())
                })?;
                rows.sort_unstable();
                if let Some(w) = rows.windows(2).find(|w| w[0] == w[1]) {
                    return Err(bad(format!(
                        "tile {z}/{}/{} (tile_row {}) is in the tiles table more than once",
                        w[0].x,
                        w[0].y,
                        ((1u64 << z) - 1 - u64::from(w[0].y))
                    )));
                }
            }
        }
        Ok(rows)
    }

    /// Calls `f` with tile `row` of zoom `z`, as `--tile-compression` asks, checking that
    /// it is compressed as `header.json` says.
    // PMTiles finds a tile by its entry alone; MBTiles needs the zoom.
    #[cfg_attr(not(feature = "mbtiles"), allow(unused_variables))]
    pub fn read_tile(
        &self,
        z: u8,
        row: &Row,
        f: &mut dyn FnMut(&mut dyn Read) -> corfs::Result<()>,
    ) -> corfs::Result<()> {
        match &self.source {
            Source::Pmtiles {
                file,
                header,
                entries,
            } => {
                let e = entries
                    .get(row.entry as usize)
                    .ok_or_else(|| bad("tile entry"))?;
                let r = pmtiles::tile(file, header, e)?;
                self.deliver(r, f)
            }
            #[cfg(feature = "mbtiles")]
            Source::Mbtiles { db, .. } => {
                let data = db.tile(z, row.x, row.y)?;
                self.deliver(&data[..], f)
            }
        }
    }

    fn deliver(
        &self,
        mut r: impl Read,
        f: &mut dyn FnMut(&mut dyn Read) -> corfs::Result<()>,
    ) -> corfs::Result<()> {
        let mut head = [0u8; 2];
        let mut n = 0;
        while n < 2 {
            match r.read(&mut head[n..])? {
                0 => break,
                k => n += k,
            }
        }
        let gzip = n == 2 && head == [0x1f, 0x8b];
        // An empty tile (MBTiles allows them) is neither, and stays empty.
        if n > 0 {
            match self.stored {
                Stored::None if gzip => {
                    return Err(bad(
                        "the tile is gzip-compressed, unlike the tileset's first tile or header",
                    )
                    .into());
                }
                Stored::Gzip if !gzip => {
                    return Err(bad(
                        "the tile is not gzip-compressed, unlike the tileset's first tile or header",
                    )
                    .into());
                }
                _ => {}
            }
        }
        let mut whole = (&head[..n]).chain(r);
        if self.decompress && gzip {
            f(&mut GzDecoder::new(whole))
        } else {
            f(&mut whole)
        }
    }

    /// Calls `f` with `metadata.json`.
    pub fn read_metadata(
        &self,
        f: &mut dyn FnMut(&mut dyn Read) -> corfs::Result<()>,
    ) -> corfs::Result<()> {
        match &self.source {
            Source::Pmtiles { file, header, .. } => f(&mut pmtiles::metadata(file, header)?),
            #[cfg(feature = "mbtiles")]
            Source::Mbtiles { metadata_json, .. } => f(&mut metadata_json.as_bytes()),
        }
    }
}

/// Room for `n` more rows, or an error instead of an abort when there is no memory
/// for them (a small file can address billions of tiles with run lengths).
fn reserve(rows: &mut Vec<Row>, n: u64, z: u8) -> io::Result<()> {
    usize::try_from(n)
        .ok()
        .and_then(|n| rows.try_reserve_exact(n).ok())
        .ok_or_else(|| {
            io::Error::new(
                io::ErrorKind::OutOfMemory,
                format!("not enough memory for the {n} tiles of zoom level {z}"),
            )
        })
}
