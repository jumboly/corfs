//! Comparison of CORFS with plain files, ZIP, SQLite and PMTiles on dataset A (the tree
//! made by `corfs-benchmarks gen`). Plan: `docs/benchmark-compare-plan.md`; commands and
//! results: `docs/benchmark-compare.md`.
//!
//! Every number is printed as `key=value` lines so the shell transcript is the record.

#[path = "../../src/common.rs"]
mod common;
use common::*;

use bytes::Bytes;
use corfs::{Archive, ArchiveWriter, Dedup, Entry, Stat, WriteOptions};
use pmtiles::{DirectoryCache, HashMapCache, PmTilesReader, SyncBackend, TileCoord, TileId};
use rusqlite::{Connection, OpenFlags, Statement};
use std::collections::HashSet;
use std::fs;
use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::sync::Barrier;
use std::time::{Duration, Instant};

// ---------- dataset keys ----------

/// `tiles/{z}/{x}/{y}.png` as (z, x, y). Only dataset A is supported: PMTiles and the
/// integer-key table need tile coordinates, so any other path is a usage error.
fn tile_of(p: &str) -> (u8, u32, u32) {
    let parse = || {
        let mut it = p.strip_prefix("tiles/")?.strip_suffix(".png")?.split('/');
        let t = (
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
            it.next()?.parse().ok()?,
        );
        it.next().is_none().then_some(t)
    };
    parse().unwrap_or_else(|| panic!("{p}: not a dataset A path tiles/{{z}}/{{x}}/{{y}}.png"))
}

/// Row id of the tile-only SQLite table: z, x and y packed into bit fields (z above bit
/// 48, x above bit 24). It is a shift and an OR each way, so the key costs nothing to
/// compute or to invert, and its order (z, then x, then y, numerically) is close to the
/// path order the other methods store. The Hilbert id of PMTiles was not used because
/// the layout it implies is a Phase 3 question; here only the schema is compared.
/// x and y fit 24 bits up to z24, far beyond dataset A's z8.
fn tile_key((z, x, y): (u8, u32, u32)) -> i64 {
    assert!(z <= 24, "tile_key: z{z} does not fit");
    (i64::from(z) << 48) | (i64::from(x) << 24) | i64::from(y)
}

fn tile_id(t: (u8, u32, u32)) -> TileId {
    TileId::from(TileCoord::new(t.0, t.1, t.2).unwrap())
}

/// Dataset A is a complete pyramid up to z8, so the only absent tiles are below it: the
/// first z9 child of a present tile. Other methods miss on an absent extension instead
/// (`missing_path`); the two are not the same kind of miss (noted in the results).
fn missing_tile((z, x, y): (u8, u32, u32)) -> (u8, u32, u32) {
    (9, x << (9 - z), y << (9 - z))
}

/// Paths of the dataset in `pack_dir` order and the random reads, in every key form a
/// method needs, prepared before any timing.
struct Keys {
    tree: PathBuf,
    paths: Vec<String>,
    /// `tree/path`, for plain files.
    full: Vec<PathBuf>,
    ints: Vec<i64>,
    tids: Vec<TileId>,
    /// Indexes into `paths`: the random sequence of `corfs-benchmarks read`.
    seq: Vec<usize>,
    /// Body bytes the sequence reads, for the MB/s of the stages that do not return
    /// lengths (counting them in the timed loop would add a lookup per read).
    seq_bytes: u64,
    /// One absent key per element of `seq`.
    miss_paths: Vec<String>,
    miss_full: Vec<PathBuf>,
    miss_ints: Vec<i64>,
    miss_tids: Vec<TileId>,
}

impl Keys {
    fn new(tree: &Path, reads: usize) -> Keys {
        let mut paths = Vec::new();
        walk_sorted(tree, &mut String::new(), &mut |p, _| {
            paths.push(p.to_owned())
        });
        // Same draws as `corfs-benchmarks read` (whose paths come from the CORFS index,
        // in the same order), so both binaries read the same sequence.
        let mut rng = Rng(42);
        let seq: Vec<usize> = (0..reads)
            .map(|_| rng.below(paths.len() as u64) as usize)
            .collect();
        let tiles: Vec<_> = paths.iter().map(|p| tile_of(p)).collect();
        let full: Vec<PathBuf> = paths.iter().map(|p| tree.join(p)).collect();
        let lens: Vec<u64> = full
            .iter()
            .map(|p| fs::metadata(p).unwrap().len())
            .collect();
        let miss_paths: Vec<String> = seq.iter().map(|&i| missing_path(&paths[i])).collect();
        Keys {
            seq_bytes: seq.iter().map(|&i| lens[i]).sum(),
            full,
            ints: tiles.iter().map(|&t| tile_key(t)).collect(),
            tids: tiles.iter().map(|&t| tile_id(t)).collect(),
            miss_full: miss_paths.iter().map(|p| tree.join(p)).collect(),
            miss_ints: seq
                .iter()
                .map(|&i| tile_key(missing_tile(tiles[i])))
                .collect(),
            miss_tids: seq
                .iter()
                .map(|&i| tile_id(missing_tile(tiles[i])))
                .collect(),
            miss_paths,
            tree: tree.to_owned(),
            paths,
            seq,
        }
    }
}

// ---------- methods ----------

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum Kind {
    Plain,
    Corfs,
    Zip,
    SqliteA,
    SqliteB,
    /// Schema B read with incremental BLOB I/O instead of a `SELECT` of the value.
    SqliteBlob,
    SqliteInt,
    /// The library's own file reader: `pread` into a new buffer per read, no directory cache.
    PmFile,
    /// The file mapped and handed over as `Bytes` (reads are slices), plus a directory cache.
    PmMmap,
}

impl Kind {
    fn parse(s: &str) -> Kind {
        match s {
            "plain" => Kind::Plain,
            "corfs" => Kind::Corfs,
            "zip" => Kind::Zip,
            "sqlite-a" => Kind::SqliteA,
            "sqlite-b" => Kind::SqliteB,
            "sqlite-b-blob" => Kind::SqliteBlob,
            "sqlite-int" => Kind::SqliteInt,
            "pmtiles-file" => Kind::PmFile,
            "pmtiles-mmap" => Kind::PmMmap,
            _ => panic!(
                "kind: plain|corfs|zip|sqlite-a|sqlite-b|sqlite-b-blob|sqlite-int|pmtiles-file|pmtiles-mmap"
            ),
        }
    }

    fn name(self) -> &'static str {
        match self {
            Kind::Plain => "plain",
            Kind::Corfs => "corfs",
            Kind::Zip => "zip",
            Kind::SqliteA => "sqlite-a",
            Kind::SqliteB => "sqlite-b",
            Kind::SqliteBlob => "sqlite-b-blob",
            Kind::SqliteInt => "sqlite-int",
            Kind::PmFile => "pmtiles-file",
            Kind::PmMmap => "pmtiles-mmap",
        }
    }
}

/// One reader of one method, used by one thread. Each call is one operation of a stage;
/// `None` means the method has no such operation (the stage is left out of the output).
/// `check` asks for the method's integrity check of the body where it has one.
trait Session {
    /// Stage 1: whether the key exists, without touching the body.
    fn exists(&mut self, _i: usize) -> Option<bool> {
        None
    }
    /// Stage 2: a reference to or a read handle on the body; returns its length.
    fn handle(&mut self, _i: usize) -> Option<u64> {
        None
    }
    /// Stage 3: every byte of the body visited (checksum), without a copy into a buffer
    /// of the caller's when the method allows it; a method that can only copy reads
    /// through a fixed 64 KiB buffer.
    fn access(&mut self, i: usize, check: bool) -> Option<u64>;
    /// Stage 4: the whole body copied into the caller's (reused) buffer, then summed.
    fn copy(&mut self, i: usize, check: bool, buf: &mut Vec<u8>) -> Option<u64>;
    /// Lookup of absent key `m` (an index into `seq`); true if it was found after all.
    fn missing(&mut self, _m: usize) -> Option<bool> {
        None
    }
    /// Every file's body in storage order: (files, bytes, sum).
    fn scan(&mut self, _check: bool) -> Option<(usize, u64, u64)> {
        None
    }
    /// Every key, without bodies: (keys, a sum over them that keeps the loop honest).
    fn keys(&mut self) -> Option<(usize, u64)> {
        None
    }
    /// Immediate children of `dir` (files and subdirectories).
    fn children(&mut self, _dir: &str) -> Option<usize> {
        None
    }
    /// The files below `dir` at any depth (a method that also visits the directories
    /// does not count them, so every method reports the same number).
    fn subtree(&mut self, _dir: &str) -> Option<usize> {
        None
    }
    /// The `check` values that differ: `[false, true]` where the body can be read with
    /// and without an integrity check, else `[false]` (what the method does by default
    /// is noted in the results, plan §2).
    fn checks(&self) -> &'static [bool] {
        &[false]
    }
}

const CHUNK: usize = 64 << 10;

struct PlainS<'k> {
    k: &'k Keys,
    chunk: Vec<u8>,
}

impl Session for PlainS<'_> {
    fn exists(&mut self, i: usize) -> Option<bool> {
        Some(fs::metadata(&self.k.full[i]).is_ok_and(|m| m.is_file()))
    }
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(
            fs::File::open(&self.k.full[i])
                .unwrap()
                .metadata()
                .unwrap()
                .len(),
        )
    }
    fn access(&mut self, i: usize, _: bool) -> Option<u64> {
        let mut f = fs::File::open(&self.k.full[i]).unwrap();
        Some(read_chunks(&mut f, &mut self.chunk))
    }
    fn copy(&mut self, i: usize, _: bool, buf: &mut Vec<u8>) -> Option<u64> {
        buf.clear();
        fs::File::open(&self.k.full[i])
            .unwrap()
            .read_to_end(buf)
            .unwrap();
        Some(checksum(buf))
    }
    fn missing(&mut self, m: usize) -> Option<bool> {
        Some(fs::metadata(&self.k.miss_full[m]).is_ok())
    }
    fn scan(&mut self, _: bool) -> Option<(usize, u64, u64)> {
        Some(plain_scan(&self.k.tree))
    }
    fn keys(&mut self) -> Option<(usize, u64)> {
        // Names only: an unsorted walk of the directories, no file opened.
        let (mut n, mut b) = (0, 0);
        let mut stack = vec![self.k.tree.clone()];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                    b += e.file_name().len() as u64;
                }
            }
        }
        Some((n, b))
    }
    fn children(&mut self, dir: &str) -> Option<usize> {
        let p = self.k.tree.join(dir);
        Some(
            fs::read_dir(p)
                .unwrap()
                .map(|e| {
                    let e = e.unwrap();
                    std::hint::black_box((e.file_name(), e.file_type().unwrap()));
                })
                .count(),
        )
    }
    fn subtree(&mut self, dir: &str) -> Option<usize> {
        let mut n = 0;
        let mut stack = vec![self.k.tree.join(dir)];
        while let Some(d) = stack.pop() {
            for e in fs::read_dir(&d).unwrap() {
                let e = e.unwrap();
                if e.file_type().unwrap().is_dir() {
                    stack.push(e.path());
                } else {
                    n += 1;
                }
            }
        }
        Some(n)
    }
}

/// Reads `r` to its end through `chunk` and sums the bytes.
fn read_chunks(r: &mut dyn Read, chunk: &mut [u8]) -> u64 {
    let mut sum = 0;
    loop {
        match r.read(chunk).unwrap() {
            0 => return sum,
            n => sum += checksum(&chunk[..n]),
        }
    }
}

struct CorfsS<'k> {
    a: Archive,
    k: &'k Keys,
}

/// The CORFS reader never checks a body on a local read (spec §7; `verify` does), so
/// "check" here is the cost of computing the CRC-32C the extent holds.
fn corfs_sum(b: &[u8], check: bool) -> u64 {
    if check {
        std::hint::black_box(corfs_core::crc32c(b));
    }
    checksum(b)
}

impl Session for CorfsS<'_> {
    fn exists(&mut self, i: usize) -> Option<bool> {
        Some(matches!(
            self.a.stat(&self.k.paths[i]).unwrap(),
            Some(Stat::File(_))
        ))
    }
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(self.a.get(&self.k.paths[i]).unwrap().unwrap().len() as u64)
    }
    fn access(&mut self, i: usize, check: bool) -> Option<u64> {
        Some(corfs_sum(
            &self.a.get(&self.k.paths[i]).unwrap().unwrap(),
            check,
        ))
    }
    fn copy(&mut self, i: usize, check: bool, buf: &mut Vec<u8>) -> Option<u64> {
        buf.clear();
        buf.extend_from_slice(&self.a.get(&self.k.paths[i]).unwrap().unwrap());
        Some(corfs_sum(buf, check))
    }
    fn missing(&mut self, m: usize) -> Option<bool> {
        Some(self.a.get(&self.k.miss_paths[m]).unwrap().is_some())
    }
    fn scan(&mut self, check: bool) -> Option<(usize, u64, u64)> {
        let (mut n, mut bytes, mut sum) = (0, 0, 0);
        let mut it = self.a.entries().unwrap();
        while let Some(e) = it.next().unwrap() {
            if let Entry::File { data, .. } = e {
                n += 1;
                bytes += data.len() as u64;
                sum += corfs_sum(data, check);
            }
        }
        Some((n, bytes, sum))
    }
    fn keys(&mut self) -> Option<(usize, u64)> {
        let (mut n, mut b) = (0, 0);
        let mut it = self.a.entries().unwrap();
        while let Some(e) = it.next().unwrap() {
            if let Entry::File { path, .. } = e {
                n += 1;
                b += path.len() as u64;
            }
        }
        Some((n, b))
    }
    fn children(&mut self, dir: &str) -> Option<usize> {
        Some(self.a.read_dir(dir).unwrap().len())
    }
    fn subtree(&mut self, dir: &str) -> Option<usize> {
        let mut n = 0;
        let mut it = self.a.entries_in(dir).unwrap();
        while let Some(e) = it.next().unwrap() {
            n += matches!(e, Entry::File { .. }) as usize;
        }
        Some(n)
    }
    fn checks(&self) -> &'static [bool] {
        &[false, true]
    }
}

struct ZipS<'k> {
    z: zip::ZipArchive<fs::File>,
    k: &'k Keys,
    chunk: Vec<u8>,
}

impl ZipS<'_> {
    /// `check` is the `zip` crate's default: the CRC-32 is compared at the end of the body.
    fn open_file(&mut self, i: usize, check: bool) -> zip::read::ZipFile<'_, fs::File> {
        let idx = self.z.index_for_name(&self.k.paths[i]).unwrap();
        let opts = zip::ZipReadOptions::new().ignore_crc32(!check);
        self.z.by_index_with_options(idx, opts).unwrap()
    }
}

impl Session for ZipS<'_> {
    fn exists(&mut self, i: usize) -> Option<bool> {
        Some(self.z.index_for_name(&self.k.paths[i]).is_some())
    }
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(self.open_file(i, true).size())
    }
    fn access(&mut self, i: usize, check: bool) -> Option<u64> {
        let mut chunk = std::mem::take(&mut self.chunk);
        let sum = read_chunks(&mut self.open_file(i, check), &mut chunk);
        self.chunk = chunk;
        Some(sum)
    }
    fn copy(&mut self, i: usize, check: bool, buf: &mut Vec<u8>) -> Option<u64> {
        buf.clear();
        self.open_file(i, check).read_to_end(buf).unwrap();
        Some(checksum(buf))
    }
    fn missing(&mut self, m: usize) -> Option<bool> {
        Some(self.z.index_for_name(&self.k.miss_paths[m]).is_some())
    }
    fn scan(&mut self, check: bool) -> Option<(usize, u64, u64)> {
        let (mut bytes, mut sum, mut buf) = (0, 0, Vec::new());
        let opts = || zip::ZipReadOptions::new().ignore_crc32(!check);
        for i in 0..self.z.len() {
            buf.clear();
            self.z
                .by_index_with_options(i, opts())
                .unwrap()
                .read_to_end(&mut buf)
                .unwrap();
            bytes += buf.len() as u64;
            sum += checksum(&buf);
        }
        Some((self.z.len(), bytes, sum))
    }
    fn keys(&mut self) -> Option<(usize, u64)> {
        let (mut n, mut b) = (0, 0);
        for name in self.z.file_names() {
            n += 1;
            b += name.len() as u64;
        }
        Some((n, b))
    }
    fn checks(&self) -> &'static [bool] {
        &[false, true]
    }
}

/// Opens a database the way every reader here does: read-only, `immutable=1` (no locks,
/// no change detection), no per-connection mutex (each thread has its own connection),
/// and `PRAGMA mmap_size` from `SQLITE_MMAP` (bytes; SQLite's default 0 = no mmap).
fn sqlite_open(path: &Path) -> Connection {
    let p = path.to_str().unwrap();
    // A URI is needed for `immutable`; escape what a URI path cannot hold literally.
    let p = p
        .replace('%', "%25")
        .replace('?', "%3f")
        .replace('#', "%23");
    let flags = OpenFlags::SQLITE_OPEN_READ_ONLY
        | OpenFlags::SQLITE_OPEN_URI
        | OpenFlags::SQLITE_OPEN_NO_MUTEX;
    let c = Connection::open_with_flags(format!("file:{p}?immutable=1"), flags).unwrap();
    c.pragma_update(None, "mmap_size", sqlite_mmap()).unwrap();
    c
}

fn sqlite_mmap() -> i64 {
    std::env::var("SQLITE_MMAP").map_or(0, |v| v.parse().unwrap())
}

/// Schemas A and B (`files`, keyed by path) and the tile table (`tiles`, keyed by
/// `tile_key`), read with `SELECT`. Statements are prepared once per connection.
struct SqlS<'c, 'k> {
    int: bool,
    exists: Statement<'c>,
    get: Statement<'c>,
    k: &'k Keys,
    c: &'c Connection,
}

impl<'c, 'k> SqlS<'c, 'k> {
    fn new(c: &'c Connection, int: bool, k: &'k Keys) -> Self {
        let (t, key) = if int {
            ("tiles", "id")
        } else {
            ("files", "path")
        };
        SqlS {
            int,
            exists: c
                .prepare(&format!("SELECT 1 FROM {t} WHERE {key} = ?1"))
                .unwrap(),
            get: c
                .prepare(&format!("SELECT data FROM {t} WHERE {key} = ?1"))
                .unwrap(),
            k,
            c,
        }
    }

    /// Runs `f` on the body of key `i` as SQLite hands it over (a pointer valid until
    /// the next step; for a value that spills to overflow pages SQLite has assembled it
    /// in its own buffer by then).
    fn with_body<T>(&mut self, i: usize, f: impl FnOnce(&[u8]) -> T) -> T {
        let r = if self.int {
            self.get.query_row([self.k.ints[i]], |r| {
                Ok(f(r.get_ref(0)?.as_blob().unwrap()))
            })
        } else {
            self.get.query_row([&self.k.paths[i]], |r| {
                Ok(f(r.get_ref(0)?.as_blob().unwrap()))
            })
        };
        r.unwrap()
    }
}

impl Session for SqlS<'_, '_> {
    fn exists(&mut self, i: usize) -> Option<bool> {
        Some(if self.int {
            self.exists.exists([self.k.ints[i]]).unwrap()
        } else {
            self.exists.exists([&self.k.paths[i]]).unwrap()
        })
    }
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(self.with_body(i, |b| b.len() as u64))
    }
    fn access(&mut self, i: usize, _: bool) -> Option<u64> {
        Some(self.with_body(i, checksum))
    }
    fn copy(&mut self, i: usize, _: bool, buf: &mut Vec<u8>) -> Option<u64> {
        buf.clear();
        self.with_body(i, |b| buf.extend_from_slice(b));
        Some(checksum(buf))
    }
    fn missing(&mut self, m: usize) -> Option<bool> {
        Some(if self.int {
            self.exists.exists([self.k.miss_ints[m]]).unwrap()
        } else {
            self.exists.exists([&self.k.miss_paths[m]]).unwrap()
        })
    }
    fn scan(&mut self, _: bool) -> Option<(usize, u64, u64)> {
        let t = if self.int { "tiles" } else { "files" };
        let mut s = self.c.prepare(&format!("SELECT data FROM {t}")).unwrap();
        let mut rows = s.query([]).unwrap();
        let (mut n, mut bytes, mut sum) = (0, 0, 0);
        while let Some(r) = rows.next().unwrap() {
            let b = r.get_ref(0).unwrap().as_blob().unwrap();
            n += 1;
            bytes += b.len() as u64;
            sum += checksum(b);
        }
        Some((n, bytes, sum))
    }
    fn keys(&mut self) -> Option<(usize, u64)> {
        let sql = if self.int {
            "SELECT id FROM tiles"
        } else {
            "SELECT path FROM files"
        };
        let mut s = self.c.prepare(sql).unwrap();
        let mut rows = s.query([]).unwrap();
        let (mut n, mut b) = (0, 0u64);
        while let Some(r) = rows.next().unwrap() {
            n += 1;
            b = b.wrapping_add(if self.int {
                r.get::<_, i64>(0).unwrap() as u64
            } else {
                r.get_ref(0).unwrap().as_str().unwrap().len() as u64
            });
        }
        Some((n, b))
    }
    /// A path range: everything below `dir` is the keys from `dir/` up to `dir0` ('0'
    /// follows '/'). The immediate children alone would need another column or table.
    fn subtree(&mut self, dir: &str) -> Option<usize> {
        if self.int {
            return None;
        }
        // Prepared per call: a listing is rare next to lookups, and preparing is part
        // of what a caller pays for one.
        let mut s = self
            .c
            .prepare("SELECT path FROM files WHERE path >= ?1 AND path < ?2")
            .unwrap();
        let mut rows = s.query([format!("{dir}/"), format!("{dir}0")]).unwrap();
        let mut n = 0;
        while let Some(r) = rows.next().unwrap() {
            std::hint::black_box(r.get_ref(0).unwrap().as_str().unwrap());
            n += 1;
        }
        Some(n)
    }
}

/// Schema B through incremental BLOB I/O: the row id is looked up by path, then one
/// `sqlite3_blob` handle is moved to that row (`sqlite3_blob_reopen`) and read.
struct BlobS<'c, 'k> {
    id: Statement<'c>,
    blob: rusqlite::blob::Blob<'c>,
    rows: i64,
    k: &'k Keys,
    chunk: Vec<u8>,
}

impl<'c, 'k> BlobS<'c, 'k> {
    fn new(c: &'c Connection, k: &'k Keys) -> Self {
        let rows = c
            .query_row("SELECT max(id) FROM files", [], |r| r.get(0))
            .unwrap();
        BlobS {
            id: c.prepare("SELECT id FROM files WHERE path = ?1").unwrap(),
            blob: c
                .blob_open(rusqlite::MAIN_DB, "files", "data", 1, true)
                .unwrap(),
            rows,
            k,
            chunk: vec![0; CHUNK],
        }
    }

    fn seek(&mut self, i: usize) -> usize {
        let id: i64 = self.id.query_row([&self.k.paths[i]], |r| r.get(0)).unwrap();
        self.blob.reopen(id).unwrap();
        self.blob.len()
    }

    fn sum_chunks(&mut self, len: usize) -> u64 {
        let mut sum = 0;
        let mut at = 0;
        while at < len {
            let n = (len - at).min(CHUNK);
            self.blob.read_at_exact(&mut self.chunk[..n], at).unwrap();
            sum += checksum(&self.chunk[..n]);
            at += n;
        }
        sum
    }
}

impl Session for BlobS<'_, '_> {
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(self.seek(i) as u64)
    }
    fn access(&mut self, i: usize, _: bool) -> Option<u64> {
        let len = self.seek(i);
        Some(self.sum_chunks(len))
    }
    fn copy(&mut self, i: usize, _: bool, buf: &mut Vec<u8>) -> Option<u64> {
        let len = self.seek(i);
        buf.resize(len, 0);
        self.blob.read_at_exact(buf, 0).unwrap();
        Some(checksum(buf))
    }
    /// Row ids are 1..=rows in insertion (path) order: the build inserts every row once.
    fn scan(&mut self, _: bool) -> Option<(usize, u64, u64)> {
        let (mut bytes, mut sum) = (0, 0);
        for id in 1..=self.rows {
            self.blob.reopen(id).unwrap();
            let len = self.blob.len();
            bytes += len as u64;
            sum += self.sum_chunks(len);
        }
        Some((self.rows as usize, bytes, sum))
    }
}

struct PmS<'r, 'k, B, C> {
    r: &'r PmTilesReader<B, C>,
    k: &'k Keys,
}

impl<B, C> PmS<'_, '_, B, C>
where
    B: SyncBackend + Sync + Send,
    C: DirectoryCache + Sync + Send,
{
    fn tile(&self, t: TileId) -> Bytes {
        self.r.get_tile(t).unwrap().unwrap()
    }
}

/// No stage 1: the library has no lookup that stops before reading the tile.
impl<B, C> Session for PmS<'_, '_, B, C>
where
    B: SyncBackend + Sync + Send,
    C: DirectoryCache + Sync + Send,
{
    fn handle(&mut self, i: usize) -> Option<u64> {
        Some(self.tile(self.k.tids[i]).len() as u64)
    }
    fn access(&mut self, i: usize, _: bool) -> Option<u64> {
        Some(checksum(&self.tile(self.k.tids[i])))
    }
    fn copy(&mut self, i: usize, _: bool, buf: &mut Vec<u8>) -> Option<u64> {
        buf.clear();
        buf.extend_from_slice(&self.tile(self.k.tids[i]));
        Some(checksum(buf))
    }
    fn missing(&mut self, m: usize) -> Option<bool> {
        Some(self.r.get_tile(self.k.miss_tids[m]).unwrap().is_some())
    }
    /// The library reads a tile only by its id, so a scan in storage (tile id) order
    /// still looks each tile up.
    fn scan(&mut self, _: bool) -> Option<(usize, u64, u64)> {
        let (mut n, mut bytes, mut sum) = (0, 0, 0);
        for e in self.r.entries() {
            for t in e.unwrap().iter_coords() {
                let b = self.tile(t);
                n += 1;
                bytes += b.len() as u64;
                sum += checksum(&b);
            }
        }
        Some((n, bytes, sum))
    }
    fn keys(&mut self) -> Option<(usize, u64)> {
        let (mut n, mut b) = (0, 0u64);
        for e in self.r.entries() {
            for t in e.unwrap().iter_coords() {
                n += 1;
                b = b.wrapping_add(t.value());
            }
        }
        Some((n, b))
    }
}

type PmFile = PmTilesReader<fs::File>;
type PmMmap = PmTilesReader<Bytes, HashMapCache>;

fn pm_mmap(path: &Path) -> PmMmap {
    let f = fs::File::open(path).unwrap();
    // SAFETY: the benchmark's archives are not modified while mapped.
    let m = unsafe { memmap2::Mmap::map(&f) }.unwrap();
    PmTilesReader::try_from_source_and_cache(Bytes::from_owner(m), HashMapCache::default()).unwrap()
}

/// Readers that threads share: CORFS (cloned per thread, the clone shares the mapping)
/// and PMTiles (the reader is `Sync`; the mmap configuration's cache is shared). SQLite
/// and ZIP open one reader per thread instead.
enum Shared {
    None,
    Corfs(Archive),
    PmFile(PmFile),
    PmMmap(PmMmap),
}

impl Shared {
    fn open(kind: Kind, path: &Path) -> Shared {
        match kind {
            Kind::Corfs => Shared::Corfs(Archive::open_mapped(path).unwrap()),
            Kind::PmFile => Shared::PmFile(PmTilesReader::new_with_path(path).unwrap()),
            Kind::PmMmap => Shared::PmMmap(pm_mmap(path)),
            _ => Shared::None,
        }
    }
}

/// Runs `f` with a session of `kind`. Readers that cannot be shared are opened here, so
/// a thread pays for its own before it starts work (outside the timed part).
fn with_session<R>(
    kind: Kind,
    file: &Path,
    k: &Keys,
    shared: &Shared,
    f: impl FnOnce(&mut dyn Session) -> R,
) -> R {
    match (kind, shared) {
        (Kind::Plain, _) => f(&mut PlainS {
            k,
            chunk: vec![0; CHUNK],
        }),
        (Kind::Corfs, Shared::Corfs(a)) => f(&mut CorfsS { a: a.clone(), k }),
        (Kind::Zip, _) => f(&mut ZipS {
            z: zip::ZipArchive::new(fs::File::open(file).unwrap()).unwrap(),
            k,
            chunk: vec![0; CHUNK],
        }),
        (Kind::SqliteA | Kind::SqliteB | Kind::SqliteInt, _) => {
            let c = sqlite_open(file);
            f(&mut SqlS::new(&c, kind == Kind::SqliteInt, k))
        }
        (Kind::SqliteBlob, _) => {
            let c = sqlite_open(file);
            f(&mut BlobS::new(&c, k))
        }
        (Kind::PmFile, Shared::PmFile(r)) => f(&mut PmS { r, k }),
        (Kind::PmMmap, Shared::PmMmap(r)) => f(&mut PmS { r, k }),
        _ => unreachable!("Shared::open matches the kind"),
    }
}

// ---------- build ----------

/// The dataset to build from: listed in `pack_dir` order, and either read from the
/// tree as each file is added (`SOURCE=tree`, the default) or loaded beforehand
/// (`SOURCE=mem`), so that a build can be timed without the 87,381 file reads that
/// dominate it (plan §3.8).
struct Source {
    tree: PathBuf,
    paths: Vec<String>,
    mem: Option<Vec<Vec<u8>>>,
    buf: Vec<u8>,
}

impl Source {
    fn new(tree: &Path, mem: bool) -> Source {
        let mut paths = Vec::new();
        walk_sorted(tree, &mut String::new(), &mut |p, _| {
            paths.push(p.to_owned())
        });
        let mem = mem.then(|| {
            paths
                .iter()
                .map(|p| fs::read(tree.join(p)).unwrap())
                .collect()
        });
        Source {
            tree: tree.to_owned(),
            paths,
            mem,
            buf: Vec::new(),
        }
    }

    fn data(&mut self, i: usize) -> &[u8] {
        match &self.mem {
            Some(m) => &m[i],
            None => {
                self.buf.clear();
                fs::File::open(self.tree.join(&self.paths[i]))
                    .unwrap()
                    .read_to_end(&mut self.buf)
                    .unwrap();
                &self.buf
            }
        }
    }
}

fn from_mem() -> bool {
    match std::env::var("SOURCE").as_deref() {
        Ok("mem") => true,
        Ok("tree") | Err(_) => false,
        Ok(v) => panic!("SOURCE={v}: tree|mem"),
    }
}

/// `PAGE` (bytes) for a SQLite build; 4096 is SQLite's default.
fn page_size() -> u32 {
    std::env::var("PAGE").map_or(4096, |v| v.parse().unwrap())
}

fn build(method: &str, tree: &Path, dst: &Path) {
    assert!(!dst.exists(), "{}: already exists", dst.display());
    let mem = from_mem();
    let t = Instant::now();
    if let Some(d) = method.strip_prefix("corfs-")
        && !mem
    {
        // As `corfs-benchmarks pack`.
        let s = corfs::pack_dir(
            tree,
            dst,
            WriteOptions {
                dedup: dedup(d),
                ..Default::default()
            },
        )
        .unwrap();
        return report_build(method, "tree", t.elapsed(), s.files as usize, dst);
    }
    let mut src = Source::new(tree, mem);
    // From memory, only the writing is timed.
    let t = if mem { Instant::now() } else { t };
    let n = src.paths.len();
    match method {
        "corfs-none" | "corfs-directory" | "corfs-archive" => {
            corfs_from(&mut src, dst, dedup(&method[6..]))
        }
        "zip" => zip_from(&mut src, dst),
        "sqlite-a" | "sqlite-b" | "sqlite-int" => sqlite_from(&mut src, dst, &method[7..]),
        "pmtiles" => pmtiles_from(&mut src, dst, true),
        "pmtiles-nodedup" => pmtiles_from(&mut src, dst, false),
        _ => panic!(
            "method: corfs-none|corfs-directory|corfs-archive|zip|sqlite-a|sqlite-b|sqlite-int|pmtiles|pmtiles-nodedup"
        ),
    }
    let source = if mem { "mem" } else { "tree" };
    report_build(method, source, t.elapsed(), n, dst);
}

fn report_build(method: &str, source: &str, d: Duration, files: usize, dst: &Path) {
    let page = if method.starts_with("sqlite") {
        format!(" page_size={}", page_size())
    } else {
        String::new()
    };
    println!(
        "build {method} source={source}{page}: time_s={} files={files} bytes={} maxrss_MB={:.1} (includes fsync)",
        secs(d),
        fs::metadata(dst).unwrap().len(),
        maxrss() as f64 / 1e6
    );
}

fn dedup(s: &str) -> Dedup {
    match s {
        "none" => Dedup::None,
        "directory" => Dedup::Directory,
        "archive" => Dedup::Archive,
        _ => panic!("dedup: none|directory|archive"),
    }
}

/// `pack_dir` sizes the root reservation from a count of the tree (`root_reserve` in
/// `crates/corfs/src/writer.rs`, private). The same estimate here keeps the archive
/// built from memory byte-identical to the one `pack_dir` writes (checked with `cmp`).
fn corfs_root_reserve(entries: u64) -> u64 {
    let blocks = (entries * 29).div_ceil(64 << 10).min(entries);
    ((blocks * 34 + 8) * 2).clamp(256, (64 << 10) - 64)
}

fn corfs_from(src: &mut Source, dst: &Path, dedup: Dedup) {
    let mut dirs = HashSet::new();
    for p in &src.paths {
        for (i, _) in p.match_indices('/') {
            dirs.insert(&p[..i]);
        }
    }
    let entries = (src.paths.len() + dirs.len()) as u64;
    let opts = WriteOptions {
        dedup,
        root_reserve: corfs_root_reserve(entries),
        ..Default::default()
    };
    let mut w = ArchiveWriter::create(dst, opts).unwrap();
    for i in 0..src.paths.len() {
        let path = src.paths[i].clone();
        w.add(&path, &mut src.data(i)).unwrap();
    }
    w.finish().unwrap();
}

/// As `make_zip` in `corfs-benchmarks` (same options, order and buffer; the output is
/// byte-identical, checked with `cmp`).
fn zip_from(src: &mut Source, dst: &Path) {
    use zip::write::SimpleFileOptions;
    let f = fs::File::create_new(dst).unwrap();
    let mut w = zip::ZipWriter::new(std::io::BufWriter::with_capacity(256 << 10, f));
    let opts = SimpleFileOptions::default().compression_method(zip::CompressionMethod::Stored);
    for i in 0..src.paths.len() {
        let name = src.paths[i].clone();
        w.start_file(name, opts).unwrap();
        w.write_all(src.data(i)).unwrap();
    }
    let out = w.finish().unwrap().into_inner().unwrap();
    out.sync_all().unwrap();
}

/// One transaction, input in key order, no journal and no syncs during the build, then
/// one fsync of the file at the end, which is what `pack_dir` and the ZIP build pay
/// (plan §3.8). Schema `a`: WITHOUT ROWID; `b`: rowid + UNIQUE path; `int`: tile key.
fn sqlite_from(src: &mut Source, dst: &Path, schema: &str) {
    let c = Connection::open(dst).unwrap();
    // The page size must be set before the first table is created.
    c.execute_batch(&format!(
        "PRAGMA page_size = {}; PRAGMA journal_mode = OFF; PRAGMA synchronous = OFF; BEGIN;",
        page_size()
    ))
    .unwrap();
    let (create, insert) = match schema {
        "a" => (
            "CREATE TABLE files (path TEXT PRIMARY KEY, data BLOB NOT NULL) WITHOUT ROWID",
            "INSERT INTO files (path, data) VALUES (?1, ?2)",
        ),
        "b" => (
            "CREATE TABLE files (id INTEGER PRIMARY KEY, path TEXT NOT NULL UNIQUE, data BLOB NOT NULL)",
            "INSERT INTO files (path, data) VALUES (?1, ?2)",
        ),
        "int" => (
            "CREATE TABLE tiles (id INTEGER PRIMARY KEY, data BLOB NOT NULL)",
            "INSERT INTO tiles (id, data) VALUES (?1, ?2)",
        ),
        _ => unreachable!(),
    };
    c.execute(create, []).unwrap();
    {
        let mut ins = c.prepare(insert).unwrap();
        if schema == "int" {
            let mut order: Vec<(i64, usize)> = (0..src.paths.len())
                .map(|i| (tile_key(tile_of(&src.paths[i])), i))
                .collect();
            order.sort_unstable();
            for (id, i) in order {
                ins.execute(rusqlite::params![id, src.data(i)]).unwrap();
            }
        } else {
            for i in 0..src.paths.len() {
                // SQLite's BINARY collation is byte order; `pack_dir` order equals it on
                // dataset A, so this is the sorted input the plan asks for.
                assert!(i == 0 || src.paths[i - 1].as_bytes() < src.paths[i].as_bytes());
                let path = src.paths[i].clone();
                ins.execute(rusqlite::params![path, src.data(i)]).unwrap();
            }
        }
    }
    c.execute_batch("COMMIT").unwrap();
    c.close().unwrap();
    fs::File::open(dst).unwrap().sync_all().unwrap();
}

/// Tiles in tile id (Hilbert) order, as a PMTiles writer is meant to be fed: the archive
/// is then "clustered" and the data follows the Hilbert curve. Tile bodies are stored as
/// given (`TileType::Png` means no tile compression); directories keep the library's
/// default gzip. With `dedup` the writer finds identical tiles by hash (its default);
/// without it every tile is given no key, so each one is written.
fn pmtiles_from(src: &mut Source, dst: &Path, dedup: bool) {
    use pmtiles::{PmTilesWriter, TileType};
    let mut order: Vec<(TileId, (u8, u32, u32), usize)> = (0..src.paths.len())
        .map(|i| {
            let t = tile_of(&src.paths[i]);
            (tile_id(t), t, i)
        })
        .collect();
    order.sort_unstable_by_key(|e| e.0);
    let maxz = order.iter().map(|e| e.1.0).max().unwrap();
    let f = fs::File::create_new(dst).unwrap();
    let b = PmTilesWriter::new(TileType::Png).min_zoom(0).max_zoom(maxz);
    let coord = |t: (u8, u32, u32)| TileCoord::new(t.0, t.1, t.2).unwrap();
    if dedup {
        let mut w = b.create(&f).unwrap();
        for &(_, t, i) in &order {
            w.add_tile(coord(t), src.data(i)).unwrap();
        }
        w.finalize().unwrap();
    } else {
        let mut w = b.dedup_by_key::<u64>().create(&f).unwrap();
        for &(_, t, i) in &order {
            w.add_tile(coord(t), src.data(i), None).unwrap();
        }
        w.finalize().unwrap();
    }
    f.sync_all().unwrap();
}

// ---------- check (step 3) ----------

/// CRC-32C over every file's length and bytes in `pack_dir` order: a mismatch in any
/// body, any length or the order of lookups changes it.
#[derive(Default, PartialEq, Eq, Clone, Copy, Debug)]
struct Digest {
    files: usize,
    bytes: u64,
    sum: u64,
    crc: u32,
}

impl Digest {
    fn add(&mut self, b: &[u8]) {
        self.files += 1;
        self.bytes += b.len() as u64;
        self.sum += checksum(b);
        self.crc = corfs_core::crc32c_append(self.crc, &(b.len() as u64).to_le_bytes());
        self.crc = corfs_core::crc32c_append(self.crc, b);
    }
}

/// `kind=path` arguments; `plain` takes no path.
fn kind_args(args: &[&str]) -> Vec<(Kind, PathBuf)> {
    args.iter()
        .map(|a| match a.split_once('=') {
            Some((k, p)) => (Kind::parse(k), PathBuf::from(p)),
            None => (Kind::parse(a), PathBuf::new()),
        })
        .collect()
}

fn check(tree: &Path, args: &[&str]) {
    let k = Keys::new(tree, 0);
    let mut want = Digest::default();
    for p in &k.full {
        want.add(&fs::read(p).unwrap());
    }
    println!(
        "check tree: files={} bytes={} sum={} crc32c={:08x}",
        want.files, want.bytes, want.sum, want.crc
    );
    let mut all = true;
    for (kind, file) in kind_args(args) {
        let shared = Shared::open(kind, &file);
        let (got, listed) = with_session(kind, &file, &k, &shared, |s| {
            let mut d = Digest::default();
            let mut buf = Vec::new();
            for i in 0..k.paths.len() {
                s.copy(i, true, &mut buf).unwrap();
                d.add(&buf);
            }
            // The listing must hold no more than the dataset (scan where there is no
            // key listing: the blob reader walks row ids).
            let listed = s
                .keys()
                .map(|(n, _)| n)
                .or_else(|| s.scan(false).map(|(n, _, _)| n));
            (d, listed)
        });
        let ok = got == want && listed == Some(want.files);
        all &= ok;
        println!(
            "check {} {}: files={} bytes={} sum={} crc32c={:08x} listed={} match={ok}",
            kind.name(),
            file.display(),
            got.files,
            got.bytes,
            got.sum,
            got.crc,
            listed.map_or("-".into(), |n| n.to_string()),
        );
    }
    println!("check all_match={all}");
    if !all {
        std::process::exit(1);
    }
}

// ---------- size (step 4) ----------

fn size(tree: &Path, args: &[&str]) {
    let k = Keys::new(tree, 0);
    let body: u64 = k.full.iter().map(|p| fs::metadata(p).unwrap().len()).sum();
    let n = k.paths.len() as u64;
    println!("size dataset: files={n} body_bytes={body}");
    for (kind, file) in kind_args(args) {
        let total = fs::metadata(&file).unwrap().len();
        // Bytes of file bodies actually stored: fewer than the dataset's with dedup.
        let (stored, extra) = match kind {
            Kind::Corfs => corfs_size(&file),
            Kind::Zip => (body, String::new()),
            Kind::SqliteA | Kind::SqliteB | Kind::SqliteInt => sqlite_size(&file),
            Kind::PmFile | Kind::PmMmap => pmtiles_size(&file),
            _ => panic!("size: corfs|zip|sqlite-a|sqlite-b|sqlite-int|pmtiles-file"),
        };
        let over = total as i64 - stored as i64;
        println!(
            "size {} {}: total_bytes={total} stored_body_bytes={stored} overhead_bytes={over} overhead_per_file={:.2} total_per_file={:.2}{extra}",
            kind.name(),
            file.display(),
            over as f64 / n as f64,
            total as f64 / n as f64,
        );
    }
}

fn corfs_size(file: &Path) -> (u64, String) {
    let a = Archive::open_mapped(file).unwrap();
    let mut seen = HashSet::new();
    let mut stored = 0;
    let mut it = a.entries().unwrap();
    while let Some(e) = it.next().unwrap() {
        if let Entry::File { extent, .. } = e
            && seen.insert(extent.offset)
        {
            stored += extent.length;
        }
    }
    // A single archive (opened mapped above), which always has these.
    let h = a.header().unwrap();
    (
        stored,
        format!(
            " index_bytes={} root_bytes={} blocks={}",
            a.index_bytes().unwrap(),
            h.root.length,
            a.block_count().unwrap()
        ),
    )
}

/// Page counts per B-tree and page type (`dbstat`, compiled into the bundled SQLite):
/// shows where the overhead is, and whether bodies went to overflow pages.
fn sqlite_size(file: &Path) -> (u64, String) {
    let c = sqlite_open(file);
    let t = if c
        .query_row(
            "SELECT count(*) FROM sqlite_schema WHERE name = 'tiles'",
            [],
            |r| r.get::<_, i64>(0),
        )
        .unwrap()
        == 1
    {
        "tiles"
    } else {
        "files"
    };
    let stored: i64 = c
        .query_row(&format!("SELECT sum(length(data)) FROM {t}"), [], |r| {
            r.get(0)
        })
        .unwrap();
    let pragma = |p: &str| -> i64 { c.pragma_query_value(None, p, |r| r.get(0)).unwrap() };
    let mut extra = format!(
        " page_size={} page_count={} freelist_count={}",
        pragma("page_size"),
        pragma("page_count"),
        pragma("freelist_count")
    );
    let mut s = c
        .prepare(
            "SELECT name, pagetype, count(*), sum(payload), sum(unused) FROM dbstat \
             GROUP BY name, pagetype ORDER BY name, pagetype",
        )
        .unwrap();
    let mut rows = s.query([]).unwrap();
    while let Some(r) = rows.next().unwrap() {
        let name: String = r.get(0).unwrap();
        let ty: String = r.get(1).unwrap();
        let (pages, payload, unused): (i64, i64, i64) =
            (r.get(2).unwrap(), r.get(3).unwrap(), r.get(4).unwrap());
        extra += &format!(" [{name}/{ty}: pages={pages} payload={payload} unused={unused}]");
    }
    (stored as u64, extra)
}

/// Section lengths from the fixed 127-byte header (PMTiles v3 spec): what is not one of
/// the sections is the unused rest of the 16 KiB the writer reserves for header and root.
fn pmtiles_size(file: &Path) -> (u64, String) {
    let mut h = [0u8; 127];
    fs::File::open(file).unwrap().read_exact(&mut h).unwrap();
    assert_eq!(&h[..7], b"PMTiles");
    assert_eq!(h[7], 3, "PMTiles version");
    let u = |at: usize| u64::from_le_bytes(h[at..at + 8].try_into().unwrap());
    let (root, meta, leaves, data) = (u(16), u(32), u(48), u(64));
    let total = fs::metadata(file).unwrap().len();
    let unused = total - 127 - root - meta - leaves - data;
    (
        data,
        format!(
            " header=127 root={root} metadata={meta} leaves={leaves} tile_data={data} unused={unused} \
             addressed_tiles={} tile_entries={} tile_contents={} clustered={} internal_compression={} tile_compression={}",
            u(72),
            u(80),
            u(88),
            h[96],
            h[97],
            h[98]
        ),
    )
}

// ---------- open and read (steps 5 and 6) ----------

fn open_bench(kind: Kind, file: &Path) {
    // Each open reads what the method needs before its first lookup. SQLite reads its
    // schema lazily, so its open includes preparing the lookup statement.
    let open = || match kind {
        Kind::Corfs => drop(std::hint::black_box(Archive::open_mapped(file).unwrap())),
        Kind::Zip => drop(std::hint::black_box(
            zip::ZipArchive::new(fs::File::open(file).unwrap()).unwrap(),
        )),
        Kind::SqliteA | Kind::SqliteB | Kind::SqliteBlob | Kind::SqliteInt => {
            let c = sqlite_open(file);
            let sql = if kind == Kind::SqliteInt {
                "SELECT data FROM tiles WHERE id = ?1"
            } else {
                "SELECT data FROM files WHERE path = ?1"
            };
            drop(std::hint::black_box(c.prepare(sql).unwrap()));
        }
        Kind::PmFile => drop(std::hint::black_box(
            PmTilesReader::new_with_path(file).unwrap(),
        )),
        Kind::PmMmap => drop(std::hint::black_box(pm_mmap(file))),
        Kind::Plain => panic!("open: not for plain"),
    };
    let name = kind.name();
    let before = maxrss();
    let t = Instant::now();
    open();
    println!(
        "open {name} first: time_us={:.1} maxrss_delta_KB={}",
        t.elapsed().as_secs_f64() * 1e6,
        (maxrss() - before) / 1024
    );
    // ZIP's open parses the whole central directory (~0.14 s), so fewer repeats.
    let reps = if kind == Kind::Zip { 5 } else { 50 };
    let mut v: Vec<f64> = (0..reps)
        .map(|_| {
            let t = Instant::now();
            open();
            t.elapsed().as_secs_f64() * 1e6
        })
        .collect();
    v.sort_by(f64::total_cmp);
    println!(
        "open {name} repeat({reps}): min_us={:.1} median_us={:.1}",
        v[0],
        v[reps / 2]
    );
}

fn check_label(check: bool) -> &'static str {
    if check { "check=on" } else { "check=off" }
}

/// Runs every stage the method has, one method per process (as `corfs-benchmarks read`:
/// the copies of the dataset do not fit in this machine's page cache together, and the
/// first scan of each process is its warm-up).
fn read_bench(tree: &Path, kind: Kind, file: &Path, reads: usize) {
    let k = Keys::new(tree, reads);
    let shared = Shared::open(kind, file);
    let name = kind.name();
    let config = match kind {
        Kind::SqliteA | Kind::SqliteB | Kind::SqliteBlob | Kind::SqliteInt => {
            let c = sqlite_open(file);
            let q = |p: &str| -> i64 { c.pragma_query_value(None, p, |r| r.get(0)).unwrap() };
            format!(
                " page_size={} mmap_size={} cache_size={}",
                q("page_size"),
                q("mmap_size"),
                q("cache_size")
            )
        }
        _ => String::new(),
    };
    println!(
        "read {name} {}: files={} reads={reads}{config}",
        file.display(),
        k.paths.len()
    );
    {
        // As in `corfs-benchmarks read`: the checksum alone on resident memory.
        let v = vec![1u8; 256 << 20];
        let t = Instant::now();
        std::hint::black_box(checksum(&v));
        println!(
            "checksum only: MB_per_s={:.0}",
            v.len() as f64 / t.elapsed().as_secs_f64() / 1e6
        );
    }
    with_session(kind, file, &k, &shared, |s| stages(s, name, &k, reads));
    mt(kind, file, &k, &shared, reads);
    println!("read {name} maxrss_MB={:.1}", maxrss() as f64 / 1e6);
}

fn stages(s: &mut dyn Session, name: &str, k: &Keys, reads: usize) {
    let seq = &k.seq;
    let i0 = seq[0];
    let checks = s.checks();
    // Sequential: round 1 is the warm-up of this process.
    for &check in checks {
        for round in 1..=3 {
            let f0 = faults();
            let t = Instant::now();
            let Some((n, bytes, sum)) = s.scan(check) else {
                break;
            };
            report_rate(
                &format!("scan {name} {} round{round} sum={sum}", check_label(check)),
                n,
                bytes,
                t.elapsed(),
            );
            report_faults("faults", f0);
        }
    }
    for round in 1..=2 {
        let t = Instant::now();
        let Some((n, b)) = s.keys() else { break };
        std::hint::black_box(b);
        report_rate(&format!("keys {name} round{round}"), n, 0, t.elapsed());
    }
    let mut buf = Vec::new();
    for round in 1..=2 {
        if s.exists(i0).is_some() {
            let t = Instant::now();
            for &i in seq {
                assert!(s.exists(i).unwrap());
            }
            report_rate(
                &format!("stage1 exists {name} round{round}"),
                reads,
                0,
                t.elapsed(),
            );
        }
        if s.handle(i0).is_some() {
            let t = Instant::now();
            let mut n = 0;
            for &i in seq {
                n += s.handle(i).unwrap();
            }
            report_rate(
                &format!("stage2 handle {name} (len={n}) round{round}"),
                reads,
                0,
                t.elapsed(),
            );
        }
        for &check in checks {
            let f0 = faults();
            let t = Instant::now();
            let mut sum = 0;
            for &i in seq {
                sum += s.access(i, check).unwrap();
            }
            let d = t.elapsed();
            report_rate(
                &format!(
                    "stage3 access {name} {} round{round} sum={sum}",
                    check_label(check)
                ),
                reads,
                k.seq_bytes,
                d,
            );
            report_faults("faults", f0);
        }
        for &check in checks {
            let t = Instant::now();
            let (mut bytes, mut sum) = (0, 0);
            for &i in seq {
                sum += s.copy(i, check, &mut buf).unwrap();
                bytes += buf.len() as u64;
            }
            report_rate(
                &format!(
                    "stage4 copy {name} {} round{round} sum={sum}",
                    check_label(check)
                ),
                reads,
                bytes,
                t.elapsed(),
            );
        }
        if s.missing(0).is_some() {
            let t = Instant::now();
            for m in 0..seq.len() {
                assert!(!s.missing(m).unwrap());
            }
            report_rate(&format!("miss {name} round{round}"), reads, 0, t.elapsed());
        }
    }
    // Listings: the top directory (9 zoom directories), the largest zoom (256
    // subdirectories, 65,536 files below) and one of its columns (256 files).
    for (dir, reps) in [("tiles", 20), ("tiles/8", 20), ("tiles/8/128", 200)] {
        for round in 1..=2 {
            listing(s, name, dir, reps, round, "children", |s, d| s.children(d));
            listing(s, name, dir, reps, round, "subtree", |s, d| s.subtree(d));
        }
    }
}

fn listing(
    s: &mut dyn Session,
    name: &str,
    dir: &str,
    reps: usize,
    round: usize,
    what: &str,
    f: fn(&mut dyn Session, &str) -> Option<usize>,
) {
    let t = Instant::now();
    let Some(mut n) = f(s, dir) else { return };
    for _ in 1..reps {
        n = f(s, dir).unwrap();
    }
    println!(
        "read_dir {name} {dir} {what} round{round}: entries={n} us_per_op={:.1}",
        t.elapsed().as_secs_f64() * 1e6 / reps as f64
    );
}

/// Stage 3 (check off) on 1, 2, 4 and 6 threads, the same total number of reads each
/// time. Every thread opens its own reader first; the clock starts when all are ready.
fn mt(kind: Kind, file: &Path, k: &Keys, shared: &Shared, reads: usize) {
    for threads in [1usize, 2, 4, 6] {
        // Fewer chunks than threads when reads < threads.
        let chunks: Vec<&[usize]> = k.seq.chunks(reads.div_ceil(threads)).collect();
        let ready = Barrier::new(chunks.len() + 1);
        let d = std::thread::scope(|s| {
            let hs: Vec<_> = chunks
                .iter()
                .map(|&c| {
                    let ready = &ready;
                    s.spawn(move || {
                        with_session(kind, file, k, shared, |sess| {
                            ready.wait();
                            for &i in c {
                                std::hint::black_box(sess.access(i, false).unwrap());
                            }
                        })
                    })
                })
                .collect();
            ready.wait();
            let t = Instant::now();
            for h in hs {
                h.join().unwrap();
            }
            t.elapsed()
        });
        report_rate(
            &format!("mt {} threads={threads}", kind.name()),
            reads,
            k.seq_bytes,
            d,
        );
    }
}

fn main() {
    let args: Vec<String> = std::env::args().collect();
    let a: Vec<&str> = args.iter().map(String::as_str).collect();
    let p = |i: usize| Path::new(a[i]);
    match a.get(1).copied() {
        Some("build") => build(a[2], p(3), p(4)),
        Some("check") => check(p(2), &a[3..]),
        Some("size") => size(p(2), &a[3..]),
        Some("open") => open_bench(Kind::parse(a[2]), p(3)),
        Some("read") => read_bench(p(2), Kind::parse(a[3]), p(4), a[5].parse().unwrap()),
        _ => {
            eprintln!(
                "usage: corfs-compare build <method> <tree> <dst>\n\
                 | check <tree> <kind=file>... | size <tree> <kind=file>...\n\
                 | open <kind> <file> | read <tree> <kind> <file> <reads>\n\
                 methods: corfs-none|corfs-directory|corfs-archive|zip|sqlite-a|sqlite-b|sqlite-int|pmtiles|pmtiles-nodedup\n\
                 kinds: plain|corfs|zip|sqlite-a|sqlite-b|sqlite-b-blob|sqlite-int|pmtiles-file|pmtiles-mmap\n\
                 env: SOURCE=tree|mem (build) PAGE=4096|16384|65536 (SQLite build) SQLITE_MMAP=<bytes> (SQLite read)"
            );
            std::process::exit(2);
        }
    }
}
