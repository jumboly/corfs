//! `corfs pack --expand pmtiles,mbtiles`: a tileset becomes `header.json`,
//! `metadata.json` and `{z}/{x}/{y}.{ext}` (XYZ). Packing a directory with tilesets in
//! it must give the same bytes as packing the same directory with the tilesets
//! expanded by hand, and every refusal must leave nothing behind.
//!
//! PMTiles files are written by the `pmtiles` crate (an implementation independent of
//! the CLI's reader) or, for what no writer produces (damage, old versions, deep
//! leaves), byte by byte. MBTiles files are made with SQLite here.

mod common;

use common::{Scratch, write};
use flate2::Compression as Level;
use flate2::write::GzEncoder;
use pmtiles::{Compression, PmTilesWriter, TileCoord, TileId, TileType};
use std::collections::BTreeMap;
use std::fs;
use std::io::{Cursor, Write};
use std::path::Path;

fn gz(data: &[u8]) -> Vec<u8> {
    let mut e = GzEncoder::new(Vec::new(), Level::default());
    e.write_all(data).unwrap();
    e.finish().unwrap()
}

fn tile_id(z: u8, x: u32, y: u32) -> u64 {
    TileId::from(TileCoord::new(z, x, y).unwrap()).value()
}

/// One tile: XYZ coordinates, its contents, and its bytes as stored.
#[derive(Clone)]
struct T {
    z: u8,
    x: u32,
    y: u32,
    plain: Vec<u8>,
    stored: Vec<u8>,
}

/// Tiles with the given coordinates and distinct contents, stored gzip-compressed
/// when `gzip`.
fn tiles(coords: &[(u8, u32, u32)], gzip: bool) -> Vec<T> {
    coords
        .iter()
        .map(|&(z, x, y)| {
            let plain = format!("tile {z}/{x}/{y} ").repeat(3).into_bytes();
            let stored = if gzip { gz(&plain) } else { plain.clone() };
            T {
                z,
                x,
                y,
                plain,
                stored,
            }
        })
        .collect()
}

/// Every tile of zooms `lo..=hi`.
fn pyramid(lo: u8, hi: u8) -> Vec<(u8, u32, u32)> {
    let mut v = Vec::new();
    for z in lo..=hi {
        for x in 0..1u32 << z {
            for y in 0..1u32 << z {
                v.push((z, x, y));
            }
        }
    }
    v
}

/// A PMTiles file to write with the `pmtiles` crate.
#[derive(Clone)]
struct Pm {
    tile_type: TileType,
    /// The tile type byte to put in the header instead (avif, which the crate lacks).
    tile_type_byte: Option<u8>,
    gzip_tiles: bool,
    gzip_internal: bool,
    metadata: String,
    tiles: Vec<T>,
}

fn pm(tile_type: TileType, gzip_tiles: bool, gzip_internal: bool, tiles: Vec<T>) -> Pm {
    Pm {
        tile_type,
        tile_type_byte: None,
        gzip_tiles,
        gzip_internal,
        metadata: r#"{"name":"test","vector_layers":[]}"#.into(),
        tiles,
    }
}

impl Pm {
    fn bytes(&self) -> Vec<u8> {
        let c = |gzip| {
            if gzip {
                Compression::Gzip
            } else {
                Compression::None
            }
        };
        let mut out = Cursor::new(Vec::new());
        let mut w = PmTilesWriter::new(self.tile_type)
            .tile_compression(c(self.gzip_tiles))
            .internal_compression(c(self.gzip_internal))
            .min_zoom(0)
            .max_zoom(9)
            .bounds(-1.5, -1.25, 1.5, 1.25)
            .center_zoom(3)
            .center(0.5, -0.75)
            .metadata(&self.metadata)
            .create(&mut out)
            .unwrap();
        let mut sorted = self.tiles.clone();
        sorted.sort_by_key(|t| tile_id(t.z, t.x, t.y));
        for t in &sorted {
            // The bytes as stored: the test decides them (and their gzip), so that the
            // tree expanded by hand can hold the very same bytes.
            w.add_raw_tile(TileCoord::new(t.z, t.x, t.y).unwrap(), &t.stored)
                .unwrap();
        }
        w.finalize().unwrap();
        let mut b = out.into_inner();
        if let Some(t) = self.tile_type_byte {
            b[99] = t;
        }
        b
    }

    fn ext(&self) -> &'static str {
        match (self.tile_type_byte, self.tile_type) {
            (Some(5), _) => "avif",
            (_, TileType::Mvt) => "mvt",
            (_, TileType::Png) => "png",
            (_, TileType::Jpeg) => "jpg",
            (_, TileType::Webp) => "webp",
            _ => unreachable!(),
        }
    }

    fn header_json(&self, decompress: bool) -> String {
        let tile_type = match self.ext() {
            "jpg" => "jpeg",
            e => e,
        };
        let comp = if self.gzip_tiles && !decompress {
            "gzip"
        } else {
            "none"
        };
        format!(
            "{{\n  \"container\": \"pmtiles\",\n  \"tile_type\": \"{tile_type}\",\n  \
             \"tile_compression\": \"{comp}\",\n  \"minzoom\": 0,\n  \"maxzoom\": 9,\n  \
             \"bounds\": [-1.5, -1.25, 1.5, 1.25],\n  \"center\": [0.5, -0.75, 3]\n}}\n"
        )
    }
}

/// An MBTiles file to make with SQLite.
#[cfg(feature = "mbtiles")]
#[derive(Clone)]
struct Mb {
    /// Tiles through a view over `map` and `images` (as some writers do) instead of a
    /// table.
    view: bool,
    metadata: Vec<(&'static str, rusqlite::types::Value)>,
    tiles: Vec<T>,
    ext: &'static str,
    /// `header.json` as expected (for `keep`; `decompress` says "none").
    header: String,
}

#[cfg(feature = "mbtiles")]
fn text(s: &str) -> rusqlite::types::Value {
    rusqlite::types::Value::Text(s.into())
}

#[cfg(feature = "mbtiles")]
fn mb(format: &'static str, view: bool, tiles: Vec<T>) -> Mb {
    let gzip = tiles.first().is_some_and(|t| t.stored != t.plain);
    let (ext, tile_type) = match format {
        "pbf" => ("mvt", "mvt"),
        "jpg" => ("jpg", "jpeg"),
        f => (f, f),
    };
    let (lo, hi) = (
        tiles.iter().map(|t| t.z).min(),
        tiles.iter().map(|t| t.z).max(),
    );
    let z = |v: Option<u8>| v.map_or("null".to_string(), |v| v.to_string());
    Mb {
        view,
        metadata: vec![
            ("name", text("test")),
            ("format", text(format)),
            ("bounds", text("-1.5,-1.25,1.5,1.25")),
            ("center", text("0.5, -0.75, 3")),
            ("minzoom", rusqlite::types::Value::Integer(0)),
            ("version", rusqlite::types::Value::Real(1.5)),
            ("description", text("quote \" backslash \\ newline\n 日本")),
        ],
        tiles,
        ext,
        header: format!(
            "{{\n  \"container\": \"mbtiles\",\n  \"tile_type\": \"{tile_type}\",\n  \
             \"tile_compression\": \"{}\",\n  \"minzoom\": {},\n  \"maxzoom\": {},\n  \
             \"bounds\": [-1.5, -1.25, 1.5, 1.25],\n  \"center\": [0.5, -0.75, 3]\n}}\n",
            if gzip { "gzip" } else { "none" },
            z(lo),
            z(hi)
        ),
    }
}

#[cfg(feature = "mbtiles")]
impl Mb {
    fn bytes(&self) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let path = dir.path().join("t.mbtiles");
        let c = rusqlite::Connection::open(&path).unwrap();
        // `value` without a type: with TEXT affinity SQLite would turn the numbers
        // into text, and the numbers are part of what is tested.
        c.execute_batch("CREATE TABLE metadata (name TEXT, value);")
            .unwrap();
        for (n, v) in &self.metadata {
            c.execute("INSERT INTO metadata VALUES (?1, ?2)", (n, v))
                .unwrap();
        }
        // MBTiles rows count from the bottom (TMS).
        let row = |t: &T| (1i64 << t.z) - 1 - i64::from(t.y);
        if self.view {
            c.execute_batch(
                "CREATE TABLE map (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_id TEXT);
                 CREATE TABLE images (tile_data BLOB, tile_id TEXT);
                 CREATE VIEW tiles AS SELECT map.zoom_level AS zoom_level,
                   map.tile_column AS tile_column, map.tile_row AS tile_row,
                   images.tile_data AS tile_data
                   FROM map JOIN images ON images.tile_id = map.tile_id;",
            )
            .unwrap();
            let mut ids: BTreeMap<&[u8], usize> = BTreeMap::new();
            for t in &self.tiles {
                let n = ids.len();
                let id = *ids.entry(&t.stored).or_insert(n);
                if id == n {
                    c.execute(
                        "INSERT INTO images VALUES (?1, ?2)",
                        (&t.stored, id.to_string()),
                    )
                    .unwrap();
                }
                c.execute(
                    "INSERT INTO map VALUES (?1, ?2, ?3, ?4)",
                    (t.z, t.x, row(t), id.to_string()),
                )
                .unwrap();
            }
        } else {
            c.execute_batch(
                "CREATE TABLE tiles (zoom_level INTEGER, tile_column INTEGER, tile_row INTEGER, tile_data BLOB);",
            )
            .unwrap();
            for t in &self.tiles {
                c.execute(
                    "INSERT INTO tiles VALUES (?1, ?2, ?3, ?4)",
                    (t.z, t.x, row(t), &t.stored),
                )
                .unwrap();
            }
        }
        drop(c);
        fs::read(path).unwrap()
    }

    /// The metadata table as `metadata.json`, by hand: sorted by name, one per line.
    fn metadata_json(&self) -> String {
        let mut m: Vec<(&str, String)> = self
            .metadata
            .iter()
            .map(|(n, v)| {
                let v = match v {
                    rusqlite::types::Value::Text(s) => format!(
                        "\"{}\"",
                        s.replace('\\', "\\\\")
                            .replace('"', "\\\"")
                            .replace('\n', "\\n")
                    ),
                    rusqlite::types::Value::Integer(i) => i.to_string(),
                    rusqlite::types::Value::Real(f) => f.to_string(),
                    _ => unreachable!(),
                };
                (*n, v)
            })
            .collect();
        m.sort();
        let body: Vec<String> = m.iter().map(|(n, v)| format!("  \"{n}\": {v}")).collect();
        if body.is_empty() {
            "{}\n".into()
        } else {
            format!("{{\n{}\n}}\n", body.join(",\n"))
        }
    }
}

/// One item of a test tree.
enum N {
    F(Vec<u8>),
    Zip(Vec<(&'static str, N)>),
    Pm(Pm),
    #[cfg(feature = "mbtiles")]
    Mb(Mb),
}

fn f(s: &str) -> N {
    N::F(s.as_bytes().to_vec())
}

fn stem(path: &str) -> &str {
    &path[..path.rfind('.').unwrap()]
}

fn container_bytes(n: &N) -> Vec<u8> {
    match n {
        N::F(d) => d.clone(),
        N::Zip(items) => {
            let mut w = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
            let opts = ::zip::write::SimpleFileOptions::default()
                .compression_method(::zip::CompressionMethod::Deflated);
            for (p, n) in items {
                w.start_file(*p, opts).unwrap();
                w.write_all(&container_bytes(n)).unwrap();
            }
            w.finish().unwrap().into_inner()
        }
        N::Pm(p) => p.bytes(),
        #[cfg(feature = "mbtiles")]
        N::Mb(m) => m.bytes(),
    }
}

fn put_containers(root: &Path, items: &[(&str, N)]) {
    for (p, n) in items {
        write(&root.join(p), &container_bytes(n));
    }
}

fn put_tiles(dir: &Path, tiles: &[T], ext: &str, decompress: bool) {
    for t in tiles {
        let data = if decompress { &t.plain } else { &t.stored };
        write(&dir.join(format!("{}/{}/{}.{ext}", t.z, t.x, t.y)), data);
    }
}

fn put_expanded(root: &Path, items: &[(&str, N)], decompress: bool) {
    for (p, n) in items {
        match n {
            N::F(d) => write(&root.join(p), d),
            N::Zip(items) => {
                let dir = root.join(stem(p));
                fs::create_dir_all(&dir).unwrap();
                put_expanded(&dir, items, decompress);
            }
            N::Pm(pm) => {
                let dir = root.join(stem(p));
                write(
                    &dir.join("header.json"),
                    pm.header_json(decompress).as_bytes(),
                );
                write(&dir.join("metadata.json"), pm.metadata.as_bytes());
                put_tiles(&dir, &pm.tiles, pm.ext(), decompress);
            }
            #[cfg(feature = "mbtiles")]
            N::Mb(mb) => {
                let dir = root.join(stem(p));
                let header = if decompress {
                    mb.header.replace("\"gzip\"", "\"none\"")
                } else {
                    mb.header.clone()
                };
                write(&dir.join("header.json"), header.as_bytes());
                write(&dir.join("metadata.json"), mb.metadata_json().as_bytes());
                put_tiles(&dir, &mb.tiles, mb.ext, decompress);
            }
        }
    }
}

const OPTION_SETS: &[&[&str]] = &[
    &[],
    &["--dedup", "archive", "--block-size", "128"],
    &[
        "--ignore-case",
        "--dedup",
        "directory",
        "--block-size",
        "100",
    ],
];

/// `pack --expand KINDS` of the tree with tilesets equals `pack` of the tree expanded
/// by hand, byte for byte, under each option set and both `--tile-compression`s.
fn same_as_by_hand(items: &[(&str, N)], kinds: &str) {
    let s = Scratch::new();
    let a = s.path("containers");
    fs::create_dir(&a).unwrap();
    put_containers(&a, items);
    for (mode, decompress) in [("keep", false), ("decompress", true)] {
        let b = s.path(&format!("by-hand-{mode}"));
        fs::create_dir(&b).unwrap();
        put_expanded(&b, items, decompress);
        for (i, opts) in OPTION_SETS.iter().enumerate() {
            let (ea, eb) = (
                s.path(&format!("out/e{mode}{i}.corfs")),
                s.path(&format!("out/h{mode}{i}.corfs")),
            );
            let mut args = vec!["--expand", kinds];
            // `keep` is the default: given once, left out once.
            if decompress || i == 1 {
                args.extend_from_slice(&["--tile-compression", mode]);
            }
            args.extend_from_slice(opts);
            let stats = s.pack_ok(&a, &ea, &args);
            s.pack_ok(&b, &eb, opts);
            if fs::read(&ea).unwrap() != fs::read(&eb).unwrap() {
                // Say which file differs, not only that the bytes do.
                let (x, y) = (read_back(&ea), read_back(&eb));
                let first = x.iter().zip(&y).find(|(p, q)| p != q);
                panic!(
                    "{mode} {opts:?}: differs from the tree expanded by hand ({} and {} \
                     files; first difference {first:?}; {stats})",
                    x.len(),
                    y.len()
                );
            }
        }
    }
    let o = s.corfs(&[&"verify", &s.path("out/ekeep0.corfs")]);
    assert!(o.status.success());
}

/// Tiles where 40 neighbours along the Hilbert curve share contents (as empty sea
/// tiles do), so that the writer stores them as one run.
fn with_runs(coords: &[(u8, u32, u32)], gzip: bool) -> Vec<T> {
    let mut v = tiles(coords, gzip);
    v.sort_by_key(|t| tile_id(t.z, t.x, t.y));
    let sea = b"sea".to_vec();
    let stored = if gzip { gz(&sea) } else { sea.clone() };
    for t in v.iter_mut().skip(3).take(40) {
        t.plain = sea.clone();
        t.stored = stored.clone();
    }
    v
}

#[test]
fn pmtiles_same_as_by_hand() {
    let coords = pyramid(0, 3);
    let mut sparse: Vec<_> = pyramid(4, 5).into_iter().step_by(7).collect();
    sparse.push((9, 511, 0));
    sparse.push((9, 0, 511));
    let mut avif = pm(
        TileType::Png,
        false,
        true,
        tiles(&[(0, 0, 0), (1, 1, 0)], false),
    );
    avif.tile_type_byte = Some(5);
    let mut empty = pm(TileType::Mvt, true, true, vec![]);
    empty.metadata = String::new();
    same_as_by_hand(
        &[
            (
                "vector.pmtiles",
                N::Pm(pm(TileType::Mvt, true, true, with_runs(&coords, true))),
            ),
            (
                "raster/png.pmtiles",
                N::Pm(pm(TileType::Png, false, false, tiles(&sparse, false))),
            ),
            (
                "raster/JPEG.PMTILES",
                N::Pm(pm(TileType::Jpeg, false, true, tiles(&coords, false))),
            ),
            (
                "raster/webp.pmtiles",
                N::Pm(pm(TileType::Webp, true, false, tiles(&sparse, true))),
            ),
            ("raster/avif.pmtiles", N::Pm(avif)),
            ("empty.pmtiles", N::Pm(empty)),
            ("vector.txt", f("beside")),
            ("raster/png.b", f("sorts before png/")),
        ],
        "pmtiles",
    );
}

#[test]
fn nested_and_mixed_tilesets() {
    let small = || tiles(&[(0, 0, 0), (2, 3, 1), (2, 1, 3)], true);
    #[allow(unused_mut)]
    let mut inner = vec![
        (
            "inner.pmtiles",
            N::Pm(pm(TileType::Mvt, true, true, small())),
        ),
        ("deeper/z.zip", N::Zip(vec![("note.txt", f("n"))])),
        ("readme.txt", f("r")),
    ];
    #[allow(unused_mut)]
    let mut kinds = "zip,pmtiles".to_string();
    #[cfg(feature = "mbtiles")]
    {
        inner.push(("inner2.mbtiles", N::Mb(mb("pbf", false, small()))));
        kinds.push_str(",mbtiles");
    }
    same_as_by_hand(
        &[
            ("outer.zip", N::Zip(inner)),
            (
                "top.pmtiles",
                N::Pm(pm(TileType::Png, false, false, tiles(&[(1, 0, 1)], false))),
            ),
            ("plain.txt", f("p")),
        ],
        &kinds,
    );
}

/// The archive's files, read back: path → bytes.
fn read_back(path: &Path) -> BTreeMap<String, Vec<u8>> {
    let a = corfs::Archive::open_mapped(path).unwrap();
    let mut out = BTreeMap::new();
    let mut e = a.entries().unwrap();
    while let Some(x) = e.next().unwrap() {
        if let corfs::Entry::File { path, .. } = x {
            let path = path.to_string();
            let data = a.get(&path).unwrap().unwrap().into_owned();
            out.insert(path, data);
        }
    }
    out
}

/// A file of the official writer (Python, `tests/data/leaves.py`) with leaf
/// directories, gzip-compressed, and a run: every tile comes out at its place with
/// its contents, computed here from its coordinates as the writer did.
#[test]
fn pmtiles_from_the_official_writer() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/data/leaves.pmtiles");
    let bytes = fs::read(fixture).unwrap();
    assert!(
        u64::from_le_bytes(bytes[48..56].try_into().unwrap()) > 0,
        "no leaves"
    );
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("leaves.pmtiles"), &bytes);
    let ar = s.path("out/leaves.corfs");
    s.pack_ok(&src, &ar, &["--expand", "pmtiles"]);
    let got = read_back(&ar);

    let mut want = BTreeMap::new();
    for (z, x, y) in pyramid(0, 7) {
        let c = (x * 73 + y * 151 + u32::from(z) * 31 + (x * y) % 7) % 251;
        want.insert(format!("leaves/{z}/{x}/{y}.png"), vec![c as u8]);
    }
    let first = tile_id(8, 0, 0);
    for id in first..first + 1000 {
        // The coordinates of an ID by the `pmtiles` crate, not by the reader tested.
        let t = TileCoord::from(TileId::new(id).unwrap());
        want.insert(
            format!("leaves/{}/{}/{}.png", t.z(), t.x(), t.y()),
            b"sea".to_vec(),
        );
    }
    want.insert(
        "leaves/header.json".into(),
        b"{\n  \"container\": \"pmtiles\",\n  \"tile_type\": \"png\",\n  \
          \"tile_compression\": \"none\",\n  \"minzoom\": 0,\n  \"maxzoom\": 8,\n  \
          \"bounds\": [-180, -90, 180, 90],\n  \"center\": [0, 0, 3]\n}\n"
            .to_vec(),
    );
    want.insert(
        "leaves/metadata.json".into(),
        br#"{"name": "leaves"}"#.to_vec(),
    );
    assert_eq!(got.len(), want.len());
    for (path, data) in &want {
        assert_eq!(got.get(path), Some(data), "{path}");
    }
}

/// pmtiles 0.16 (the version these tests write with) gets leaves wrong: the root
/// points at more leaf bytes than it writes, and the header gives the leaves no
/// length. Such a file is refused, not half read.
#[test]
fn broken_leaves_of_pmtiles_0_16_are_refused() {
    let p = pm(TileType::Mvt, false, true, tiles(&pyramid(0, 7), false));
    let bytes = p.bytes();
    assert_eq!(u64::from_le_bytes(bytes[48..56].try_into().unwrap()), 0);
    pmtiles_fails(&bytes, &[], &["leaf directory out of range"]);
}

/// Runs of the same tile become one path each; `--dedup archive` then stores their
/// contents once.
#[test]
fn run_lengths_expand_to_every_tile() {
    let p = pm(TileType::Png, false, true, with_runs(&pyramid(0, 3), false));
    let bytes = p.bytes();
    let entries = u64::from_le_bytes(bytes[80..88].try_into().unwrap());
    let addressed = u64::from_le_bytes(bytes[72..80].try_into().unwrap());
    assert!(entries < addressed, "the writer stored no runs");
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("r.pmtiles"), &bytes);
    let ar = s.path("out/r.corfs");
    let stats = s.pack_ok(&src, &ar, &["--expand", "pmtiles", "--dedup", "archive"]);
    assert_eq!(read_back(&ar).len() as u64, addressed + 2);
    // 40 tiles share one content: 39 of them are deduplicated.
    assert!(stats.contains("deduped files: 39\n"), "{stats}");
}

#[test]
fn compression_the_header_does_not_match_is_an_error() {
    // Declared gzip, stored plain (`add_raw_tile` writes the bytes as given).
    let mut p = pm(TileType::Mvt, true, true, tiles(&[(0, 0, 0)], false));
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("lie.pmtiles"), &p.bytes());
    s.pack_fails(
        &src,
        &["--expand", "pmtiles"],
        &["lie.pmtiles: 0/0/0.mvt", "not gzip-compressed"],
    );
    s.pack_fails(
        &src,
        &["--expand", "pmtiles", "--tile-compression", "decompress"],
        &["lie.pmtiles: 0/0/0.mvt"],
    );
    // Declared plain, stored gzip.
    p.gzip_tiles = false;
    p.tiles = tiles(&[(0, 0, 0)], true);
    write(&src.join("lie.pmtiles"), &p.bytes());
    s.pack_fails(
        &src,
        &["--expand", "pmtiles"],
        &["lie.pmtiles: 0/0/0.mvt", "is gzip-compressed"],
    );
}

#[test]
fn brotli_tiles_are_kept_but_not_decompressed() {
    let mut b = pm(TileType::Mvt, false, true, tiles(&[(0, 0, 0)], false)).bytes();
    b[98] = 3; // brotli
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("br.pmtiles"), &b);
    let ar = s.path("out/br.corfs");
    s.pack_ok(&src, &ar, &["--expand", "pmtiles"]);
    let got = read_back(&ar);
    let header = String::from_utf8(got["br/header.json"].clone()).unwrap();
    assert!(header.contains("\"tile_compression\": \"br\""), "{header}");
    fs::remove_file(&ar).unwrap();
    s.pack_fails(
        &src,
        &["--expand", "pmtiles", "--tile-compression", "decompress"],
        &["br.pmtiles", "compressed with br cannot be decompressed"],
    );
}

// PMTiles written byte by byte, for what the writer will not produce.

fn varint(out: &mut Vec<u8>, mut v: u64) {
    while v >= 0x80 {
        out.push((v as u8) | 0x80);
        v >>= 7;
    }
    out.push(v as u8);
}

/// A directory: (tile ID, raw offset field (0 = contiguous, else offset + 1), length,
/// run length), encoded as stored.
fn dir(entries: &[(u64, u64, u64, u64)]) -> Vec<u8> {
    let mut out = Vec::new();
    varint(&mut out, entries.len() as u64);
    let mut last = 0;
    for e in entries {
        varint(&mut out, e.0 - last);
        last = e.0;
    }
    for e in entries {
        varint(&mut out, e.3);
    }
    for e in entries {
        varint(&mut out, e.2);
    }
    for e in entries {
        varint(&mut out, e.1);
    }
    out
}

struct RawPm {
    root: Vec<u8>,
    leaves: Vec<u8>,
    data: Vec<u8>,
    metadata: Vec<u8>,
    internal: u8,
    tile_compression: u8,
    tile_type: u8,
    addressed: u64,
    entries: u64,
}

fn raw_pm(root: Vec<u8>, data: &[u8]) -> RawPm {
    RawPm {
        root,
        leaves: Vec::new(),
        data: data.to_vec(),
        metadata: b"{}".to_vec(),
        internal: 1,
        tile_compression: 1,
        tile_type: 2,
        addressed: 0,
        entries: 0,
    }
}

impl RawPm {
    fn bytes(&self) -> Vec<u8> {
        let mut h = Vec::new();
        h.extend_from_slice(b"PMTiles\x03");
        let root_at = 127u64;
        let meta_at = root_at + self.root.len() as u64;
        let leaf_at = meta_at + self.metadata.len() as u64;
        let data_at = leaf_at + self.leaves.len() as u64;
        for v in [
            root_at,
            self.root.len() as u64,
            meta_at,
            self.metadata.len() as u64,
            leaf_at,
            self.leaves.len() as u64,
            data_at,
            self.data.len() as u64,
            self.addressed,
            self.entries,
            0,
        ] {
            h.extend_from_slice(&v.to_le_bytes());
        }
        h.extend_from_slice(&[
            1,
            self.internal,
            self.tile_compression,
            self.tile_type,
            0,
            5,
        ]);
        h.resize(127, 0);
        h.extend_from_slice(&self.root);
        h.extend_from_slice(&self.metadata);
        h.extend_from_slice(&self.leaves);
        h.extend_from_slice(&self.data);
        h
    }
}

fn pmtiles_fails(bytes: &[u8], args: &[&str], needles: &[&str]) {
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("bad.pmtiles"), bytes);
    let mut a = vec!["--expand", "pmtiles"];
    a.extend_from_slice(args);
    let mut n = needles.to_vec();
    n.push("bad.pmtiles");
    s.pack_fails(&src, &a, &n);
    // Inside a ZIP too: named through both, and its temporary copy removed.
    let s = Scratch::new();
    let src = s.path("src");
    write(
        &src.join("outer.zip"),
        &container_bytes(&N::Zip(vec![("bad.pmtiles", N::F(bytes.to_vec()))])),
    );
    a[1] = "zip,pmtiles";
    n.pop();
    n.push("outer.zip: bad.pmtiles");
    s.pack_fails(&src, &a, &n);
}

#[test]
fn raw_pmtiles_read_as_written() {
    // Two tiles of zoom 1 sharing one run, one of zoom 2 with its own data; the second
    // entry's offset is "right after the first".
    let root = dir(&[(1, 1, 3, 2), (5, 0, 2, 1)]);
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("r.pmtiles"), &raw_pm(root, b"abcde").bytes());
    let ar = s.path("out/r.corfs");
    s.pack_ok(&src, &ar, &["--expand", "pmtiles"]);
    let got = read_back(&ar);
    let names: Vec<&str> = got.keys().map(|k| k.as_str()).collect();
    assert_eq!(
        names,
        [
            "r/1/0/0.png",
            "r/1/0/1.png",
            "r/2/0/0.png",
            "r/header.json",
            "r/metadata.json"
        ]
    );
    assert_eq!(got["r/1/0/0.png"], b"abc");
    assert_eq!(got["r/1/0/1.png"], b"abc");
    assert_eq!(got["r/2/0/0.png"], b"de");
}

/// Leaves nested as deep as the official reader follows (3 below the root) are read;
/// one level more, or a leaf that points at itself, is an error.
#[test]
fn leaf_depth_is_limited() {
    // Leaf k points at leaf k + 1; the last holds the tile. Leaves are laid out from
    // the deepest, so each pointer knows its target's offset.
    let chain = |levels: usize| {
        let tile = dir(&[(0, 1, 1, 1)]);
        let mut leaves = tile.clone();
        let mut at = 0u64;
        let mut len = tile.len() as u64;
        for _ in 1..levels {
            let d = dir(&[(0, at + 1, len, 0)]);
            at = leaves.len() as u64;
            len = d.len() as u64;
            leaves.extend_from_slice(&d);
        }
        let mut r = raw_pm(dir(&[(0, at + 1, len, 0)]), b"x");
        r.leaves = leaves;
        r.bytes()
    };
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("ok.pmtiles"), &chain(3));
    s.pack_ok(&src, &s.path("out/ok.corfs"), &["--expand", "pmtiles"]);
    pmtiles_fails(&chain(4), &[], &["nested more than 3 deep"]);

    let mut r = raw_pm(dir(&[(0, 1, 5, 0)]), b"x");
    r.leaves = dir(&[(0, 1, 5, 0)]);
    assert_eq!(r.leaves.len(), 5);
    pmtiles_fails(&r.bytes(), &[], &["nested more than 3 deep"]);
}

#[test]
fn damaged_pmtiles_are_errors() {
    let good = || raw_pm(dir(&[(0, 1, 2, 1)]), b"ab");
    let cases: Vec<(&str, Vec<u8>, &[&str])> = vec![
        (
            "version 2",
            {
                let mut b = b"PM\x02\x00".to_vec();
                b.resize(512, 0);
                b
            },
            &["PMTiles version 2 is not supported"],
        ),
        (
            "version 4",
            {
                let mut b = good().bytes();
                b[7] = 4;
                b
            },
            &["version 4 is not supported"],
        ),
        (
            "brotli directories",
            {
                let mut r = good();
                r.internal = 3;
                r.bytes()
            },
            &["compressed with br are not supported"],
        ),
        (
            "unknown tile type",
            {
                let mut r = good();
                r.tile_type = 0;
                r.bytes()
            },
            &["tile type 0 is unknown"],
        ),
        (
            "tile type past avif",
            {
                let mut r = good();
                r.tile_type = 9;
                r.bytes()
            },
            &["tile type 9 is unknown"],
        ),
        (
            "cut directory",
            raw_pm(dir(&[(0, 1, 2, 1), (1, 0, 2, 1)])[..6].to_vec(), b"abcd").bytes(),
            &["more entries than it holds"],
        ),
        (
            "data out of range",
            raw_pm(dir(&[(0, 1, 3, 1)]), b"ab").bytes(),
            &["data of tile 0 out of range"],
        ),
        (
            "leaf out of range",
            raw_pm(dir(&[(0, 1, 50, 0)]), b"ab").bytes(),
            &["leaf directory out of range"],
        ),
        (
            "overlapping runs",
            raw_pm(dir(&[(0, 1, 2, 3), (2, 1, 2, 1)]), b"ab").bytes(),
            &["out of order or listed twice"],
        ),
        (
            "leaf before its pointer",
            {
                let mut r = raw_pm(dir(&[(5, 1, 5, 0)]), b"ab");
                r.leaves = dir(&[(1, 1, 2, 1)]);
                r.bytes()
            },
            &["starts at tile 1"],
        ),
        (
            "entry count",
            {
                let mut r = good();
                r.entries = 2;
                r.bytes()
            },
            &["counts 2 tile entries"],
        ),
        (
            "addressed count",
            {
                let mut r = good();
                r.addressed = 7;
                r.bytes()
            },
            &["counts 7 addressed tiles"],
        ),
        (
            "section out of range",
            {
                let mut b = good().bytes();
                b[32..40].copy_from_slice(&(1u64 << 40).to_le_bytes());
                b
            },
            &["metadata out of range"],
        ),
        (
            "broken gzip directory",
            {
                let mut r = good();
                r.internal = 2;
                r.bytes()
            },
            &["root directory"],
        ),
        ("cut header", b"PMTiles\x03".to_vec(), &["too short"]),
    ];
    for (what, bytes, needles) in cases {
        eprintln!("{what}");
        pmtiles_fails(&bytes, &[], needles);
    }
}

/// Sizes that lie: a directory that inflates far beyond any real one, and counts no
/// file could hold, are refused without reserving memory for them.
#[test]
fn declared_sizes_are_not_trusted() {
    // 100 MiB of zeros gzip to about 100 KB.
    let mut e = GzEncoder::new(Vec::new(), Level::best());
    let zeros = vec![0u8; 1 << 20];
    for _ in 0..100 {
        e.write_all(&zeros).unwrap();
    }
    let mut r = raw_pm(e.finish().unwrap(), b"x");
    r.internal = 2;
    pmtiles_fails(&r.bytes(), &[], &["decompresses to more than"]);

    // 2^60 entries declared in a 12-byte directory.
    let mut root = Vec::new();
    varint(&mut root, 1 << 60);
    root.extend_from_slice(&[1; 4]);
    pmtiles_fails(
        &raw_pm(root, b"x").bytes(),
        &[],
        &["more entries than it holds"],
    );

    // A tile that inflates to 64 MiB is streamed into the archive, not buffered.
    let mut e = GzEncoder::new(Vec::new(), Level::best());
    for _ in 0..64 {
        e.write_all(&zeros).unwrap();
    }
    let bomb = e.finish().unwrap();
    let mut r = raw_pm(dir(&[(0, 1, bomb.len() as u64, 1)]), &bomb);
    r.tile_compression = 2;
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("b.pmtiles"), &r.bytes());
    let ar = s.path("out/b.corfs");
    s.pack_ok(
        &src,
        &ar,
        &["--expand", "pmtiles", "--tile-compression", "decompress"],
    );
    let a = corfs::Archive::open_mapped(&ar).unwrap();
    assert_eq!(a.get("b/0/0/0.png").unwrap().unwrap().len(), 64 << 20);
}

#[test]
fn pmtiles_refusals() {
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("fake.pmtiles"), b"just text");
    s.pack_fails(
        &src,
        &["--expand", "pmtiles"],
        &["fake.pmtiles", "not one", "--expand pmtiles"],
    );
    // Not looked at unless that kind is expanded.
    s.pack_ok(&src, &s.path("out/ok.corfs"), &["--expand", "zip"]);
    fs::remove_file(s.path("out/ok.corfs")).unwrap();

    let s = Scratch::new();
    let src = s.path("src");
    let p = pm(TileType::Png, false, true, tiles(&[(0, 0, 0)], false));
    write(&src.join("roads.pmtiles"), &p.bytes());
    write(&src.join("roads/x"), b"x");
    s.pack_fails(
        &src,
        &["--expand", "pmtiles"],
        &["roads", "expanded from", "roads.pmtiles", "the same path"],
    );
    s.pack_fails(
        &src,
        &["--expand", "zip", "--tile-compression", "keep"],
        &["--tile-compression applies to --expand pmtiles and mbtiles only"],
    );
}

#[cfg(not(feature = "mbtiles"))]
#[test]
fn mbtiles_needs_the_feature() {
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("a"), b"a");
    s.pack_fails(
        &src,
        &["--expand", "mbtiles"],
        &["without MBTiles support", "`mbtiles` cargo feature"],
    );
}

#[cfg(feature = "mbtiles")]
mod mbtiles {
    use super::*;

    #[test]
    fn mbtiles_same_as_by_hand() {
        let coords = pyramid(0, 3);
        let mut sparse: Vec<_> = pyramid(4, 5).into_iter().step_by(5).collect();
        sparse.push((9, 511, 0));
        let mut no_bounds = mb("png", false, tiles(&[(1, 0, 0)], false));
        no_bounds
            .metadata
            .retain(|(n, _)| *n != "bounds" && *n != "center");
        no_bounds.header = no_bounds
            .header
            .replace("[-1.5, -1.25, 1.5, 1.25]", "null")
            .replace("[0.5, -0.75, 3]", "null");
        let mut empty = mb("pbf", false, vec![]);
        empty.metadata.retain(|(n, _)| *n == "format");
        empty.header = empty
            .header
            .replace("[-1.5, -1.25, 1.5, 1.25]", "null")
            .replace("[0.5, -0.75, 3]", "null");
        same_as_by_hand(
            &[
                (
                    "pbf-gzip.mbtiles",
                    N::Mb(mb("pbf", false, tiles(&coords, true))),
                ),
                (
                    "pbf-plain.mbtiles",
                    N::Mb(mb("pbf", true, tiles(&sparse, false))),
                ),
                (
                    "png.mbtiles",
                    N::Mb(mb("png", true, with_runs(&coords, false))),
                ),
                (
                    "JPG.MBTILES",
                    N::Mb(mb("jpg", false, tiles(&sparse, false))),
                ),
                (
                    "webp.mbtiles",
                    N::Mb(mb("webp", false, tiles(&coords, false))),
                ),
                ("bare.mbtiles", N::Mb(no_bounds)),
                ("empty.mbtiles", N::Mb(empty)),
                ("png.txt", f("beside")),
            ],
            "mbtiles",
        );
    }

    /// MBTiles rows count from the bottom; the expanded tree counts from the top.
    #[test]
    fn rows_are_flipped_to_xyz() {
        let mut m = mb("png", false, vec![]);
        m.tiles = vec![T {
            z: 2,
            x: 1,
            y: 0,
            plain: b"top".to_vec(),
            stored: b"top".to_vec(),
        }];
        let s = Scratch::new();
        let src = s.path("src");
        write(&src.join("m.mbtiles"), &m.bytes());
        // The tile is stored at tile_row 3 (the top row of zoom 2).
        let c = rusqlite::Connection::open(src.join("m.mbtiles")).unwrap();
        let row: i64 = c
            .query_row("SELECT tile_row FROM tiles", [], |r| r.get(0))
            .unwrap();
        assert_eq!(row, 3);
        drop(c);
        let ar = s.path("out/m.corfs");
        s.pack_ok(&src, &ar, &["--expand", "mbtiles"]);
        let got = read_back(&ar);
        assert_eq!(got["m/2/1/0.png"], b"top");
    }

    /// The database is not written to: no journal, WAL or shared-memory file appears,
    /// and its bytes stay as they were, including a database in WAL mode.
    #[test]
    fn the_database_is_left_alone() {
        let s = Scratch::new();
        let src = s.path("src");
        let m = mb("pbf", false, tiles(&pyramid(0, 2), true));
        write(&src.join("m.mbtiles"), &m.bytes());
        let c = rusqlite::Connection::open(src.join("m.mbtiles")).unwrap();
        let mode: String = c
            .query_row("PRAGMA journal_mode=WAL", [], |r| r.get(0))
            .unwrap();
        assert_eq!(mode, "wal");
        drop(c);
        let names = || {
            let mut v: Vec<_> = fs::read_dir(&src)
                .unwrap()
                .map(|e| e.unwrap().file_name().into_string().unwrap())
                .collect();
            v.sort();
            v
        };
        assert_eq!(names(), ["m.mbtiles"]);
        let before = fs::read(src.join("m.mbtiles")).unwrap();
        let ar = s.path("out/m.corfs");
        s.pack_ok(&src, &ar, &["--expand", "mbtiles"]);
        assert_eq!(names(), ["m.mbtiles"]);
        assert!(fs::read(src.join("m.mbtiles")).unwrap() == before);
        fs::remove_file(ar).unwrap();

        // A write-ahead log with contents could hold tiles the main file lacks.
        write(&src.join("m.mbtiles-wal"), b"pending");
        s.pack_fails(
            &src,
            &["--expand", "mbtiles"],
            &["m.mbtiles-wal", "not empty"],
        );
    }

    fn mbtiles_fails(m: &Mb, needles: &[&str]) {
        let bytes = m.bytes();
        mbtiles_bytes_fail(&bytes, needles);
    }

    fn mbtiles_bytes_fail(bytes: &[u8], needles: &[&str]) {
        let s = Scratch::new();
        let src = s.path("src");
        write(&src.join("bad.mbtiles"), bytes);
        let mut n = needles.to_vec();
        n.push("bad.mbtiles");
        s.pack_fails(&src, &["--expand", "mbtiles"], &n);
        let s = Scratch::new();
        let src = s.path("src");
        write(
            &src.join("outer.zip"),
            &container_bytes(&N::Zip(vec![("bad.mbtiles", N::F(bytes.to_vec()))])),
        );
        n.pop();
        n.push("outer.zip: bad.mbtiles");
        s.pack_fails(&src, &["--expand", "zip,mbtiles"], &n);
    }

    /// An MBTiles file changed with SQL after it was made.
    fn altered(m: &Mb, sql: &str) -> Vec<u8> {
        let dir = tempfile::tempdir().unwrap();
        let p = dir.path().join("x.mbtiles");
        fs::write(&p, m.bytes()).unwrap();
        let c = rusqlite::Connection::open(&p).unwrap();
        c.execute_batch(sql).unwrap();
        drop(c);
        fs::read(p).unwrap()
    }

    #[test]
    fn damaged_mbtiles_are_errors() {
        let base = || mb("png", false, tiles(&[(1, 0, 0), (1, 1, 1)], false));
        let cases: Vec<(&str, &str, &[&str])> = vec![
            (
                "duplicate",
                "INSERT INTO tiles VALUES (1, 0, 1, x'00');",
                &["tile 1/0/0 (tile_row 1) is in the tiles table more than once"],
            ),
            (
                "column out of range",
                "INSERT INTO tiles VALUES (1, 2, 0, x'00');",
                &["tile_column 2 of a tile of zoom level 1 is outside 0 to 1"],
            ),
            (
                "negative row",
                "INSERT INTO tiles VALUES (1, 0, -1, x'00');",
                &["tile_row -1"],
            ),
            (
                "zoom too large",
                "INSERT INTO tiles VALUES (32, 0, 0, x'00');",
                &["zoom_level 32 is outside 0 to 31"],
            ),
            (
                "NULL zoom",
                "INSERT INTO tiles VALUES (NULL, 0, 0, x'00');",
                &["has no zoom_level"],
            ),
            (
                "NULL column",
                "INSERT INTO tiles VALUES (0, NULL, 0, x'00');",
                &["has no tile_column"],
            ),
            (
                "NULL data",
                "INSERT INTO tiles VALUES (0, 0, 0, NULL);",
                &["0/0/0.png", "tile_data is NULL"],
            ),
            (
                "text zoom",
                "INSERT INTO tiles VALUES ('one', 0, 0, x'00');",
                &["not an integer"],
            ),
            (
                "no format",
                "DELETE FROM metadata WHERE name = 'format';",
                &["has no format"],
            ),
            (
                "unknown format",
                "UPDATE metadata SET value = 'pdf' WHERE name = 'format';",
                &["format \"pdf\" is unknown"],
            ),
            (
                "duplicate metadata",
                "INSERT INTO metadata VALUES ('name', 'again');",
                &["metadata name is there more than once"],
            ),
            (
                "bad bounds",
                "UPDATE metadata SET value = '1,2,3' WHERE name = 'bounds';",
                &["metadata bounds is \"1,2,3\""],
            ),
            (
                "no tiles table",
                "DROP TABLE tiles;",
                &["no such table: tiles"],
            ),
            (
                "gzip and plain mixed",
                "INSERT INTO tiles VALUES (0, 0, 0, x'1f8b0800');",
                &["unlike the tileset's first tile"],
            ),
        ];
        for (what, sql, needles) in cases {
            eprintln!("{what}");
            mbtiles_bytes_fail(&altered(&base(), sql), needles);
        }
        let mut m = base();
        m.metadata.retain(|(n, _)| *n != "format");
        mbtiles_fails(&m, &["has no format"]);
        // Not SQLite at all, named like MBTiles.
        mbtiles_bytes_fail(b"just text", &["not one", "--expand mbtiles"]);
    }
}
