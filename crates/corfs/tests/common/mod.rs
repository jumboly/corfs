//! Helpers shared by the tests of listing by kind, lookup, subtrees and progress:
//! random source trees with the awkward names, packing them, and an in-memory
//! `RangeSource` that logs its requests.
#![allow(dead_code)]

use corfs::remote::{RangeSource, RemoteOptions};
use corfs::{Archive, Result, Stats, WriteOptions, pack_dir};
use std::collections::{BTreeMap, HashSet};
use std::fs;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};

/// Every entry of a tree by path: file contents, or `None` for a directory.
pub type Tree = BTreeMap<String, Option<Vec<u8>>>;

pub struct Rng(pub u64);

impl Rng {
    pub fn new(seed: u64) -> Rng {
        Rng(seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1)
    }

    pub fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    pub fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

/// Names chosen to trip prefix handling: `a` is a prefix of `ab`, `a.txt`, `a-`, `a b`
/// and `a0`, some of which sort before `a/` and some after; mixed case; Japanese.
pub const NAMES: &[&str] = &[
    "a",
    "ab",
    "a.txt",
    "a b",
    "a-",
    "a0",
    "A",
    "Ab",
    "B",
    "b",
    "日本",
    "日本語",
    "ファイル.txt",
    "z",
    "Z.TXT",
    "Mixed Case.Dat",
];

pub fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// A random tree: nested directories (some empty), files of 0-60 bytes, names from
/// [`NAMES`] unique ignoring ASCII case within a directory (so the tree can be written
/// to a case-insensitive filesystem and packed in either mode), plus a 12-level chain.
pub fn random_tree(seed: u64) -> Tree {
    fn fill(rng: &mut Rng, t: &mut Tree, dir: &str, depth: usize) {
        let mut used = HashSet::new();
        for _ in 0..rng.below(7) {
            let name = NAMES[rng.below(NAMES.len())];
            if !used.insert(name.to_ascii_lowercase()) {
                continue;
            }
            let path = join(dir, name);
            if depth < 4 && rng.below(3) == 0 {
                t.insert(path.clone(), None);
                fill(rng, t, &path, depth + 1);
            } else {
                let len = rng.below(61);
                let data = (0..len).map(|_| rng.next() as u8).collect();
                t.insert(path, Some(data));
            }
        }
    }
    let mut rng = Rng::new(seed);
    let mut t = Tree::new();
    fill(&mut rng, &mut t, "", 0);
    let mut p = String::from("Deep");
    for i in 0..12 {
        t.insert(p.clone(), None);
        p = format!("{p}/d{i}");
    }
    t.insert(p.clone(), Some(b"bottom".to_vec()));
    t.insert(format!("{p}.empty"), None);
    t.insert("empty".into(), None);
    t
}

pub fn write_tree(root: &Path, t: &Tree) {
    fs::create_dir_all(root).unwrap();
    for (p, d) in t {
        let path = root.join(p);
        match d {
            Some(data) => {
                fs::create_dir_all(path.parent().unwrap()).unwrap();
                fs::write(&path, data).unwrap();
            }
            None => fs::create_dir_all(&path).unwrap(),
        }
    }
}

/// Reads a directory tree back (`diff -r` style comparisons), with `/` separators.
pub fn read_tree(root: &Path) -> Tree {
    fn go(dir: &Path, prefix: &str, t: &mut Tree) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            let path = join(prefix, &name);
            if e.file_type().unwrap().is_dir() {
                t.insert(path.clone(), None);
                go(&e.path(), &path, t);
            } else {
                t.insert(path, Some(fs::read(e.path()).unwrap()));
            }
        }
    }
    let mut t = Tree::new();
    go(root, "", &mut t);
    t
}

/// Every directory of `t`, and `""`.
pub fn dirs(t: &Tree) -> Vec<String> {
    let mut d = vec![String::new()];
    d.extend(
        t.iter()
            .filter(|(_, v)| v.is_none())
            .map(|(p, _)| p.clone()),
    );
    d
}

/// `s` with the case of every ASCII letter flipped.
/// `t` with its paths as a case-insensitive archive stores them (in lower case) when
/// `ci`, else `t` itself.
pub fn stored(t: &Tree, ci: bool) -> Tree {
    t.iter()
        .map(|(p, v)| {
            let p = if ci {
                p.to_ascii_lowercase()
            } else {
                p.clone()
            };
            (p, v.clone())
        })
        .collect()
}

pub fn swap_case(s: &str) -> String {
    s.chars()
        .map(|c| {
            if c.is_ascii_uppercase() {
                c.to_ascii_lowercase()
            } else {
                c.to_ascii_uppercase()
            }
        })
        .collect()
}

pub struct Packed {
    pub tmp: tempfile::TempDir,
    pub path: PathBuf,
    pub archive: Archive,
    pub stats: Stats,
}

/// `t` written below `tmp/src` and packed with `pack_dir` into `tmp/t.corfs`.
pub fn pack(t: &Tree, case_insensitive: bool, block_size: usize) -> Packed {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_tree(&src, t);
    let path = tmp.path().join("t.corfs");
    let opts = WriteOptions {
        block_size,
        case_insensitive,
        ..Default::default()
    };
    let stats = pack_dir(&src, &path, opts).unwrap();
    let archive = Archive::open_mapped(&path).unwrap();
    archive.verify().unwrap();
    Packed {
        tmp,
        path,
        archive,
        stats,
    }
}

/// An in-memory object that logs every request as `(offset, len)`.
#[derive(Clone)]
pub struct Src(Arc<Mem>);

struct Mem {
    data: Vec<u8>,
    log: Mutex<Vec<(u64, u64)>>,
}

impl Src {
    pub fn new(data: Vec<u8>) -> Src {
        Src(Arc::new(Mem {
            data,
            log: Mutex::new(Vec::new()),
        }))
    }

    pub fn take_log(&self) -> Vec<(u64, u64)> {
        std::mem::take(&mut *self.0.log.lock().unwrap())
    }

    /// Opens with a first request for the header only: test archives are smaller than
    /// the first request of an open and would arrive whole with it, after which nothing
    /// is fetched, while these tests look at what is.
    pub fn open(&self) -> Archive {
        let len = self.0.data.len() as u64;
        let a = Archive::open_remote(
            Capped::header_only(self.clone(), len),
            RemoteOptions::default(),
        )
        .unwrap();
        self.take_log();
        a
    }
}

/// A source whose open returns at most `cap` bytes, and tells the object's length so
/// that the short answer is not taken for the whole object. The test archives are
/// smaller than the first request of an open (64 KiB) and would arrive whole with it,
/// after which nothing is fetched; tests that look at what is fetched open through
/// this. A real source returns the whole prefix asked for; this one bends that on
/// purpose, in a way the reader accepts because the length is known.
pub struct Capped<S> {
    inner: S,
    cap: u64,
    len: u64,
}

impl<S: RangeSource> Capped<S> {
    pub fn new(inner: S, cap: u64, len: u64) -> Capped<S> {
        Capped { inner, cap, len }
    }

    /// The first request of an open reaches the 64-byte header only.
    pub fn header_only(inner: S, len: u64) -> Capped<S> {
        Capped::new(inner, 64, len)
    }
}

impl<S: RangeSource> RangeSource for Capped<S> {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.inner.read_range(offset, len)
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        self.inner
            .read_range(0, max_len.min(self.cap).min(self.len))
    }

    fn total_len(&self) -> Option<u64> {
        Some(self.len)
    }
}

impl RangeSource for Src {
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        self.0.log.lock().unwrap().push((offset, len));
        let (s, e) = (offset as usize, (offset + len) as usize);
        Ok(self.0.data[s..e].to_vec())
    }

    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>> {
        let n = (max_len as usize).min(self.0.data.len());
        self.0.log.lock().unwrap().push((0, n as u64));
        Ok(self.0.data[..n].to_vec())
    }
}

/// `(first key, extent)` of every index block of an archive file.
pub fn blocks(bytes: &[u8]) -> Vec<(Vec<u8>, corfs::Extent)> {
    let h = corfs::Header::parse(bytes).unwrap();
    let r = &bytes[h.root.offset as usize..(h.root.offset + h.root.length) as usize];
    let root = corfs_core::Table::parse(r).unwrap();
    let mut c = root.cursor(0).unwrap();
    let mut out = Vec::new();
    while let Some((k, e)) = c.next().unwrap() {
        out.push((k.to_vec(), e));
    }
    out
}
