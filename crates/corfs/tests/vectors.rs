//! The test vectors of the specification (`spec/vectors/`): this file makes them and
//! checks this crate against them.
//!
//! The archives are put together here byte by byte, not by `ArchiveWriter`: most of the
//! invalid ones could not be written with it, and the valid ones include layouts that
//! the format allows but the writer never makes. `vectors.json` states the expected
//! results for readers in any language. The tests below compare the committed files with
//! what this file makes, so checking the crate against the model here is checking it
//! against `vectors.json`, without a JSON parser among the dependencies.
//!
//! After an intentional change (the spec first), regenerate with
//!
//! ```text
//! cargo test -p corfs --test vectors -- --ignored regenerate
//! ```

use corfs::{Archive, Kind, Stat};
use corfs_core::{Extent, Header, crc32c};
use std::collections::{BTreeMap, BTreeSet};
use std::fmt::Write as _;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

// ---------------------------------------------------------------------------
// Encoding

/// Entry key of `path` (spec §6.2).
fn key(kind: u8, path: &str) -> Vec<u8> {
    let at = path.rfind('/').map_or(0, |i| i + 1);
    let (parent, name) = path.as_bytes().split_at(at);
    [parent, &[kind], name].concat()
}

fn file(path: &str) -> Vec<u8> {
    key(0x00, path)
}

fn dir(path: &str) -> Vec<u8> {
    key(0xFF, path)
}

fn varint(out: &mut Vec<u8>, v: usize) {
    if v < 0x80 {
        out.push(v as u8);
    } else {
        out.extend([v as u8 | 0x80, (v >> 7) as u8]);
    }
}

/// A table (spec §4.1) from its parts, whether or not they agree with each other.
fn raw_table(n: u32, extents: &[Extent], restarts: &[u32], keys: &[u8]) -> Vec<u8> {
    let mut out = n.to_le_bytes().to_vec();
    out.extend((keys.len() as u32).to_le_bytes());
    for e in extents {
        out.extend(e.offset.to_le_bytes());
        out.extend(e.length.to_le_bytes());
        out.extend(e.crc32c.to_le_bytes());
    }
    for r in restarts {
        out.extend(r.to_le_bytes());
    }
    out.extend(keys);
    out
}

/// A table of `entries`, encoded as spec §4 says but with the keys in the order given.
fn table(entries: &[(Vec<u8>, Extent)]) -> Vec<u8> {
    let (mut keys, mut restarts) = (Vec::new(), Vec::new());
    let mut prev: &[u8] = &[];
    for (i, (k, _)) in entries.iter().enumerate() {
        let shared = if i % 16 == 0 {
            restarts.push(keys.len() as u32);
            0
        } else {
            k.iter().zip(prev).take_while(|(a, b)| a == b).count()
        };
        varint(&mut keys, shared);
        varint(&mut keys, k.len() - shared);
        keys.extend(&k[shared..]);
        prev = k;
    }
    let extents: Vec<Extent> = entries.iter().map(|(_, e)| *e).collect();
    raw_table(entries.len() as u32, &extents, &restarts, &keys)
}

fn extent(offset: u64, bytes: &[u8]) -> Extent {
    Extent {
        offset,
        length: bytes.len() as u64,
        crc32c: crc32c(bytes),
    }
}

/// Recomputes the header's CRC after a change to the header.
fn reseal(a: &mut [u8]) {
    let crc = crc32c(&a[..60]);
    a[60..64].copy_from_slice(&crc.to_le_bytes());
}

// ---------------------------------------------------------------------------
// Valid archives

type Files = Vec<(String, Vec<u8>)>;
/// (directory, name and kind to resume after, only this kind, names expected)
type Resume = (
    &'static str,
    (&'static str, Kind),
    Option<Kind>,
    Vec<&'static str>,
);

#[derive(Clone, Copy, PartialEq)]
enum Share {
    /// Every file has its own bytes.
    None,
    /// Files with the same content share one extent.
    Same,
    /// A file found inside the bytes already placed points into them.
    Within,
}

#[derive(Clone, Copy, PartialEq)]
enum Part {
    Bodies,
    Blocks,
    Root,
    /// Bytes that nothing refers to.
    Gap,
}
use Part::*;

struct Valid {
    name: &'static str,
    about: &'static str,
    case_insensitive: bool,
    /// Paths as stored.
    files: Files,
    /// Directories besides the ancestors of `files` and of each other.
    dirs: Vec<String>,
    /// Entries per index block.
    per_block: usize,
    order: &'static [Part],
    share: Share,
    /// Bodies are placed last file first, and empty files point at 64 and at the end.
    odd: bool,
    absent: Vec<&'static str>,
    /// (path asked for, path stored)
    spellings: Vec<(&'static str, &'static str)>,
    resume: Vec<Resume>,
}

impl Default for Valid {
    fn default() -> Self {
        Valid {
            name: "",
            about: "",
            case_insensitive: false,
            files: vec![],
            dirs: vec![],
            per_block: 100,
            order: &[Bodies, Blocks, Root],
            share: Share::None,
            odd: false,
            absent: vec![],
            spellings: vec![],
            resume: vec![],
        }
    }
}

fn files(v: &[(&str, &str)]) -> Files {
    v.iter()
        .map(|(p, d)| (p.to_string(), d.as_bytes().to_vec()))
        .collect()
}

impl Valid {
    /// Every directory but the root.
    fn all_dirs(&self) -> BTreeSet<String> {
        let mut out: BTreeSet<String> = self.dirs.iter().cloned().collect();
        for p in self.files.iter().map(|(p, _)| p).chain(&self.dirs) {
            out.extend(p.match_indices('/').map(|(i, _)| p[..i].to_owned()));
        }
        out
    }

    /// The listing of every directory (spec §6.5): files, then directories, by name bytes.
    fn lists(&self) -> BTreeMap<String, Vec<(String, Kind)>> {
        let split = |p: &str| match p.rsplit_once('/') {
            Some((d, n)) => (d.to_owned(), n.to_owned()),
            None => (String::new(), p.to_owned()),
        };
        let mut out = BTreeMap::from([(String::new(), vec![])]);
        out.extend(self.all_dirs().into_iter().map(|d| (d, vec![])));
        for (p, _) in &self.files {
            let (d, n) = split(p);
            out.get_mut(&d).unwrap().push((n, Kind::File));
        }
        for p in self.all_dirs() {
            let (d, n) = split(&p);
            out.get_mut(&d).unwrap().push((n, Kind::Dir));
        }
        for l in out.values_mut() {
            l.sort_by(|a, b| (a.1 == Kind::Dir, &a.0).cmp(&(b.1 == Kind::Dir, &b.0)));
        }
        out
    }

    fn bytes(&self) -> Vec<u8> {
        // Where each file's bytes are within the bodies.
        let mut bodies: Vec<u8> = Vec::new();
        let mut at: BTreeMap<&str, usize> = BTreeMap::new();
        let mut placed: Vec<(&[u8], usize)> = Vec::new();
        let mut order: Vec<&(String, Vec<u8>)> = self.files.iter().collect();
        if self.odd {
            order.reverse();
        }
        for (p, d) in order {
            let found = match self.share {
                _ if d.is_empty() => Some(bodies.len()),
                Share::None => None,
                Share::Same => placed.iter().find(|(b, _)| b == d).map(|(_, i)| *i),
                Share::Within => bodies.windows(d.len()).position(|w| w == d.as_slice()),
            };
            let i = found.unwrap_or_else(|| {
                bodies.extend(d);
                bodies.len() - d.len()
            });
            placed.push((d, i));
            at.insert(p, i);
        }
        // The sizes of the tables do not depend on the offsets in them, so a first pass
        // with offset 0 gives the layout.
        let build = |bodies_at: u64, blocks_at: u64, end: u64| {
            let mut entries: Vec<(Vec<u8>, Extent)> = Vec::new();
            let mut empties = [64, end].into_iter().cycle();
            for (p, d) in &self.files {
                let mut e = extent(bodies_at + at[p.as_str()] as u64, d);
                if self.odd && d.is_empty() {
                    e.offset = empties.next().unwrap();
                }
                entries.push((file(p), e));
            }
            entries.extend(self.all_dirs().iter().map(|d| (dir(d), Extent::default())));
            entries.sort_by(|a, b| a.0.cmp(&b.0));
            let (mut blocks, mut roots) = (Vec::new(), Vec::new());
            for c in entries.chunks(self.per_block) {
                let b = table(c);
                roots.push((c[0].0.clone(), extent(blocks_at + blocks.len() as u64, &b)));
                blocks.extend(b);
            }
            (blocks, table(&roots))
        };
        let (blocks, root) = build(0, 0, 0);
        let gap = [0xEE; 37];
        let len = |p: &Part| match p {
            Bodies => bodies.len(),
            Blocks => blocks.len(),
            Root => root.len(),
            Gap => gap.len(),
        } as u64;
        let end = 64 + self.order.iter().map(len).sum::<u64>();
        let start = |p: Part| {
            64 + self
                .order
                .iter()
                .take_while(|q| **q != p)
                .map(len)
                .sum::<u64>()
        };
        let (blocks, root) = build(start(Bodies), start(Blocks), end);
        let header = Header {
            archive_length: end,
            file_count: self.files.len() as u64,
            root: extent(start(Root), &root),
            case_insensitive: self.case_insensitive,
        };
        let mut out = header.encode().to_vec();
        for p in self.order {
            out.extend(match p {
                Bodies => &bodies[..],
                Blocks => &blocks,
                Root => &root,
                Gap => &gap,
            });
        }
        assert_eq!(out.len() as u64, end);
        out
    }
}

/// Fifteen 255-byte directories and a 255-byte name: 4095 bytes, the longest path.
fn longest_path() -> (String, String) {
    let d = vec!["d".repeat(255); 15].join("/");
    (format!("{d}/{}", "f".repeat(255)), d)
}

fn valid() -> Vec<Valid> {
    let mut numbered = files(&[
        ("a.txt", "a\n"),
        ("a/b/c/deep.txt", "deep\n"),
        ("a/b/note", "note\n"),
        ("empty", ""),
        ("日本語/ファイル.txt", "こんにちは\n"),
    ]);
    for i in 0..40 {
        numbered.push((format!("n/{i:02}"), format!("file {i}\n").into_bytes()));
    }
    let (long, long_dir) = longest_path();
    vec![
        Valid {
            name: "empty",
            about: "No entries: the root table has 0 entries and there is no index block (section 5).",
            absent: vec!["a", "a/b"],
            ..Default::default()
        },
        Valid {
            name: "tree",
            about: "Several blocks of 20 entries, so with a second restart point (4.1). The files of n/ begin in the block before the first root key under n/ (5). Empty files and directories.",
            files: numbered.clone(),
            dirs: vec!["void".into(), "a/b/empty".into()],
            per_block: 20,
            // Not paths (6.1), names in another case, prefixes and extensions of names.
            absent: vec![
                "A.TXT", "a.tx", "a.txt2", "a.txt/", "/a.txt", "a//b", "a/./b", "a/../a.txt", ".",
                "..", "/", "n/40", "n/0", "n/000", "a/b/c/deep.txt/x", "zz", "a.txt\0", "\0a.txt",
                "日本語/ファイル",
            ],
            resume: vec![
                ("n", ("36", Kind::File), None, vec!["37", "38", "39"]),
                ("n", ("365", Kind::File), None, vec!["37", "38", "39"]),
                ("n", ("39", Kind::File), None, vec![]),
                ("", ("a.txt", Kind::File), None, vec!["empty", "a", "n", "void", "日本語"]),
                ("", ("a.txt", Kind::File), Some(Kind::Dir), vec!["a", "n", "void", "日本語"]),
                ("", ("a", Kind::Dir), None, vec!["n", "void", "日本語"]),
                ("", ("a", Kind::Dir), Some(Kind::File), vec![]),
                ("", ("a/b", Kind::File), None, vec!["empty", "a", "n", "void", "日本語"]),
            ],
            ..Default::default()
        },
        Valid {
            name: "root-front",
            about: "The tree of `tree` with the root right after the header, unused bytes after it (2) and one block per entry.",
            files: numbered,
            dirs: vec!["void".into(), "a/b/empty".into()],
            per_block: 1,
            order: &[Root, Gap, Bodies, Blocks],
            ..Default::default()
        },
        Valid {
            name: "shared-extents",
            about: "Two files with the same content refer to one extent (2).",
            files: files(&[("one", "same\n"), ("three", "other\n"), ("two", "same\n")]),
            share: Share::Same,
            ..Default::default()
        },
        Valid {
            name: "layout",
            about: "A layout the standard writer does not make: blocks before the root before the bodies, unused bytes, bodies in reverse order, files that lie inside another file's bytes, and empty files at offset 64 and at the end of the archive (2, 6.2).",
            files: files(&[
                ("empty1", ""),
                ("empty2", ""),
                ("head", "hello"),
                ("tail", "world"),
                ("whole", "hello world"),
                ("x/middle", "lo wo"),
            ]),
            per_block: 3,
            order: &[Blocks, Gap, Root, Bodies],
            share: Share::Within,
            odd: true,
            ..Default::default()
        },
        Valid {
            name: "case-insensitive",
            about: "Flag bit 0 (6.4): only the bytes A-Z are folded, in the paths and in the names to resume after.",
            case_insensitive: true,
            files: files(&[
                ("a", "a\n"),
                ("ab", "Ab\n"),
                ("docs.txt", "docs\n"),
                ("docs/guide.txt", "guide\n"),
                ("docs/sub/x", "x\n"),
                ("É.txt", "upper\n"),
                ("é.txt", "lower\n"),
                ("日本/Ａ.txt", "full width\n"),
            ]),
            dirs: vec!["docs/old".into()],
            per_block: 4,
            absent: vec!["日本/ａ.txt", "DOCS/GUIDE", "/A"],
            spellings: vec![
                ("A", "a"),
                ("aB", "ab"),
                ("DOCS", "docs"),
                ("Docs/Guide.TXT", "docs/guide.txt"),
                ("É.TXT", "É.txt"),
                ("é.TXT", "é.txt"),
                ("日本/Ａ.TXT", "日本/Ａ.txt"),
            ],
            resume: vec![
                ("DOCS", ("GUIDE.TXT", Kind::File), None, vec!["old", "sub"]),
                ("Docs", ("OLD", Kind::Dir), None, vec!["sub"]),
            ],
            ..Default::default()
        },
        Valid {
            name: "longest-path",
            about: "A path of 4095 bytes, so a key of 4096 bytes (4.3, 6.1) and lengths of two bytes.",
            files: vec![(long, b"deep\n".to_vec())],
            per_block: 5,
            ..Default::default()
        },
        Valid {
            name: "names",
            about: "Names that are unusual but valid (6.1): no byte but NUL and '/' is special, and Unicode is not normalized (the two names that look like \"が\" differ).",
            files: files(&[
                ("\u{1}", "U+0001"),
                ("\u{7f}", "U+007F"),
                (" ", "space"),
                ("...", "three dots"),
                (".hidden", "leading dot"),
                ("C:\\x", "backslash"),
                ("a\nb", "newline"),
                ("dot.", "trailing dot"),
                ("d/a", "in d"),
                ("d-", "sorts before d/"),
                ("d0", "sorts after d/"),
                ("か\u{3099}", "decomposed"),
                ("が", "composed"),
                ("\u{ff}", "U+00FF"),
                ("🙂", "four bytes"),
                ("\u{10ffff}", "last code point"),
            ]),
            per_block: 3,
            absent: vec!["\\x", "x", "a", "b", "か"],
            ..Default::default()
        },
        Valid {
            name: "file-count-of-empty-dirs",
            about: "Directories only: file_count counts files, not directory entries (3).",
            dirs: vec!["a/b/c".into(), "d".into()],
            per_block: 2,
            absent: vec!["b"],
            ..Default::default()
        },
    ]
    .into_iter()
    .map(|mut v| {
        if v.name == "longest-path" {
            v.dirs.push(long_dir.clone());
        }
        v
    })
    .collect()
}

// ---------------------------------------------------------------------------
// Invalid archives

#[derive(Clone, Copy, PartialEq)]
enum Stage {
    Open,
    /// Reading this file must fail.
    Read(&'static str),
    Verify,
}
use Stage::*;

struct Invalid {
    name: &'static str,
    about: &'static str,
    stage: Stage,
    bytes: Vec<u8>,
}

const A: &[u8] = b"alpha\n";
const B: &[u8] = b"beta\n";

/// An archive of the bodies `A` and `B` followed by `blocks` (each with its root key).
fn archive(blocks: &[(Vec<u8>, Vec<u8>)], file_count: u64, case_insensitive: bool) -> Vec<u8> {
    let mut body = [A, B].concat();
    let mut roots = Vec::new();
    for (k, b) in blocks {
        roots.push((k.clone(), extent(64 + body.len() as u64, b)));
        body.extend(b);
    }
    with_root(body, &table(&roots), file_count, case_insensitive)
}

/// Header, `body`, `root`.
fn with_root(body: Vec<u8>, root: &[u8], file_count: u64, case_insensitive: bool) -> Vec<u8> {
    let root_ext = extent(64 + body.len() as u64, root);
    let header = Header {
        archive_length: 64 + (body.len() + root.len()) as u64,
        file_count,
        root: root_ext,
        case_insensitive,
    };
    [&header.encode()[..], &body, root].concat()
}

fn ext_a() -> Extent {
    extent(64, A)
}

fn ext_b() -> Extent {
    extent(64 + A.len() as u64, B)
}

/// One block of `entries`; `file_count` is the number of file keys.
fn one(entries: &[(Vec<u8>, Extent)]) -> Vec<u8> {
    let n = entries.iter().filter(|(k, _)| k.contains(&0)).count();
    archive(&[(entries[0].0.clone(), table(entries))], n as u64, false)
}

/// The valid archive that the others damage: files `a` and `d/b`, in two blocks.
fn base() -> Vec<u8> {
    let first = vec![(file("a"), ext_a())];
    let second = vec![(file("d/b"), ext_b()), (dir("d"), Extent::default())];
    archive(
        &[
            (first[0].0.clone(), table(&first)),
            (second[0].0.clone(), table(&second)),
        ],
        2,
        false,
    )
}

fn set_u32(a: &mut [u8], at: usize, v: u32) {
    a[at..at + 4].copy_from_slice(&v.to_le_bytes());
}

fn set_u64(a: &mut [u8], at: usize, v: u64) {
    a[at..at + 8].copy_from_slice(&v.to_le_bytes());
}

/// `base` with its header changed and sealed again.
fn header(f: impl FnOnce(&mut Vec<u8>)) -> Vec<u8> {
    let mut a = base();
    f(&mut a);
    reseal(&mut a);
    a
}

/// The body `A` and `B` and one block with file key `a`'s place taken by `keys`.
fn keys(n: u32, restarts: &[u32], keys: &[u8]) -> Vec<u8> {
    let extents: Vec<Extent> = [ext_a(), ext_b()].into_iter().take(n as usize).collect();
    let block = raw_table(n, &extents, restarts, keys);
    archive(&[(file("a"), block)], u64::from(n), false)
}

/// A root whose only entry, for key `a`, has the block extent `e`.
fn block_at(e: Extent) -> Vec<u8> {
    let body = [A, B, &table(&[(file("a"), ext_a())])].concat();
    with_root(body, &table(&[(file("a"), e)]), 1, false)
}

fn raw_key(k: &[u8]) -> Vec<u8> {
    one(&[(k.to_vec(), ext_a())])
}

fn invalid() -> Vec<Invalid> {
    let zero = Extent::default();
    let at = |offset, length| Extent {
        offset,
        length,
        crc32c: 0,
    };
    let b = base();
    let flip = |at: usize| {
        let mut a = base();
        a[at] ^= 1;
        a
    };
    let block = extent(64, A).end().unwrap() + B.len() as u64; // the first block of `base`
    let root_at = Header::parse(&b).unwrap().root.offset as usize;
    let small_root = |r: Vec<u8>| with_root(vec![], &r, 0, false);
    let v = |name, stage, about, bytes| Invalid {
        name,
        about,
        stage,
        bytes,
    };
    vec![
        // Header (3)
        v("zero-bytes", Open, "An empty file (3).", vec![]),
        v(
            "cut-in-version",
            Open,
            "The first 11 bytes (3).",
            b[..11].to_vec(),
        ),
        v(
            "cut-in-header",
            Open,
            "The first 63 bytes (3).",
            b[..63].to_vec(),
        ),
        v(
            "magic",
            Open,
            "One bit of the magic (3, rule 1).",
            header(|a| a[0] ^= 1),
        ),
        v(
            "version-0",
            Open,
            "Version 0 (3, rule 2).",
            header(|a| set_u32(a, 8, 0)),
        ),
        v(
            "version-2",
            Open,
            "Version 2 (3, rule 2).",
            header(|a| set_u32(a, 8, 2)),
        ),
        v(
            "header-crc",
            Open,
            "The header's CRC does not match: file_count was changed (3, rule 3).",
            flip(24),
        ),
        v(
            "unknown-flag",
            Open,
            "Flag bit 1 (3, rule 4).",
            header(|a| set_u32(a, 12, 2)),
        ),
        v(
            "unknown-high-flag",
            Open,
            "Flag bit 31 beside bit 0 (3, rule 4).",
            header(|a| set_u32(a, 12, 0x8000_0001)),
        ),
        v(
            "padding",
            Open,
            "The header's padding is not zero (3, rule 4).",
            header(|a| a[59] = 1),
        ),
        v(
            "truncated",
            Open,
            "The last byte is missing (3, rule 5).",
            b[..b.len() - 1].to_vec(),
        ),
        v(
            "appended",
            Open,
            "One byte follows the archive (3, rule 5).",
            [&b[..], &[0]].concat(),
        ),
        v(
            "root-in-header",
            Open,
            "The root's extent begins at 63 (3, rule 6).",
            header(|a| set_u64(a, 32, 63)),
        ),
        v(
            "root-past-end",
            Open,
            "The root's extent ends one byte after the archive (3, rule 6).",
            header(|a| {
                let n = u64::from_le_bytes(a[40..48].try_into().unwrap());
                set_u64(a, 40, n + 1);
            }),
        ),
        v(
            "root-overflow",
            Open,
            "offset + length of the root wraps around 2^64 to a small number (3, rule 6).",
            header(|a| {
                set_u64(a, 32, u64::MAX - 63);
                set_u64(a, 40, 200);
            }),
        ),
        // Root table (4.1, 7)
        v(
            "root-crc",
            Open,
            "The root table's CRC does not match (7).",
            flip(b.len() - 1),
        ),
        v(
            "root-too-short",
            Open,
            "A root table of 4 bytes (4.1).",
            small_root(vec![0; 4]),
        ),
        v(
            "root-length",
            Open,
            "The root table is one byte longer than its counts say (4.1).",
            small_root(vec![0; 9]),
        ),
        v(
            "root-counts-huge",
            Open,
            "A root table of 8 bytes with both counts 2^32 - 1 (4.1).",
            small_root(vec![0xFF; 8]),
        ),
        // Extents of blocks and files (5, 6.2)
        v(
            "block-in-header",
            Read("a"),
            "The block's extent begins at 0 (5).",
            block_at(at(0, 64)),
        ),
        v(
            "block-past-end",
            Read("a"),
            "The block's extent ends after the archive (5).",
            block_at(at(75, 1 << 20)),
        ),
        v(
            "block-overflow",
            Read("a"),
            "offset + length of the block wraps around 2^64 (5).",
            block_at(at(u64::MAX - 7, 80)),
        ),
        v(
            "block-length",
            Read("a"),
            "The block is one byte longer than its counts say (4.1).",
            {
                let t = [table(&[(file("a"), ext_a())]), vec![0]].concat();
                archive(&[(file("a"), t)], 1, false)
            },
        ),
        v(
            "block-counts-huge",
            Read("a"),
            "A block of 8 bytes with both counts 2^32 - 1 (4.1).",
            archive(&[(file("a"), vec![0xFF; 8])], 1, false),
        ),
        v(
            "file-in-header",
            Read("a"),
            "The file's extent begins at 0 (6.2).",
            one(&[(file("a"), extent(0, &b[..6]))]),
        ),
        v(
            "file-past-end",
            Read("a"),
            "The file's extent ends after the archive (6.2).",
            one(&[(file("a"), at(64, 1 << 20))]),
        ),
        v(
            "file-huge",
            Read("a"),
            "A file of 2^62 bytes: must not be allocated (6.2, 7).",
            one(&[(file("a"), at(64, 1 << 62))]),
        ),
        v(
            "file-overflow",
            Read("a"),
            "offset + length of the file wraps around 2^64 (6.2).",
            one(&[(file("a"), at(u64::MAX - 7, 80))]),
        ),
        // Key area (4.3)
        v(
            "varint-not-minimal",
            Read("a"),
            "`shared` is 80 00 (4.3).",
            keys(1, &[0], b"\x80\x00\x02\x00a"),
        ),
        v(
            "varint-three-bytes",
            Read("a"),
            "`unshared` is 82 80 00 (4.3).",
            keys(1, &[0], b"\x00\x82\x80\x00\x00a"),
        ),
        v(
            "varint-over-4096",
            Read("a"),
            "`unshared` is 4097 and that many bytes follow (4.3).",
            keys(1, &[0], &[&[0, 0x81, 0x20, 0][..], &[b'a'; 4096]].concat()),
        ),
        v(
            "varint-cut",
            Read("a"),
            "The key area ends inside a varint (4.3).",
            keys(1, &[0], b"\x00\x82"),
        ),
        v(
            "key-past-area",
            Read("a"),
            "The key runs past the key area (4.3).",
            keys(1, &[0], b"\x00\x03\x00a"),
        ),
        v(
            "key-empty",
            Read("a"),
            "A key of length 0 (4.3).",
            keys(1, &[0], b"\x00\x00"),
        ),
        v(
            "restart-shared",
            Read("a"),
            "`shared` is not 0 at a restart point (4.3).",
            keys(1, &[0], b"\x01\x02\x00a"),
        ),
        v(
            "shared-past-previous",
            Read("b"),
            "`shared` is larger than the previous key (4.3).",
            keys(2, &[0], b"\x00\x02\x00a\x03\x01b"),
        ),
        v(
            "restart-outside",
            Read("a"),
            "The restart point is outside the key area (4.3).",
            keys(1, &[1000], b"\x00\x02\x00a"),
        ),
        // Rules of a table that a lookup need not check (4, 7)
        v(
            "key-over-4096",
            Verify,
            "A key of 4097 bytes, 4000 of them shared (4.3).",
            {
                let long = [&[0][..], &[b'a'; 4096]].concat();
                let (k, l) = (long[..4000].to_vec(), long);
                one(&[(k, ext_a()), (l, ext_b())])
            },
        ),
        v(
            "restart-inexact",
            Verify,
            "The first restart point is not where the first key begins; a byte lies before it (4.3).",
            keys(1, &[1], b"\x00\x00\x02\x00a"),
        ),
        v(
            "key-area-rest",
            Verify,
            "A byte follows the last key (4.3).",
            keys(1, &[0], b"\x00\x02\x00a\x00"),
        ),
        v(
            "shared-not-longest",
            Verify,
            "`shared` is 0 where the keys have one byte in common (4.3).",
            keys(2, &[0], b"\x00\x02\x00a\x00\x02\x00b"),
        ),
        v(
            "empty-table-with-keys",
            Verify,
            "A root with 0 entries and a key area of one byte (4.3).",
            small_root(raw_table(0, &[], &[], &[0])),
        ),
        v(
            "keys-out-of-order",
            Verify,
            "Keys in decreasing order in a block (4.2).",
            one(&[(file("b"), ext_b()), (file("a"), ext_a())]),
        ),
        v(
            "key-twice",
            Verify,
            "The same key twice (4.2).",
            one(&[(file("a"), ext_a()), (file("a"), ext_b())]),
        ),
        // Checksums that a reader may leave to verification (7)
        v(
            "block-crc",
            Verify,
            "A block's CRC does not match: a byte of a file's CRC in it was changed (7).",
            flip(block as usize + 8 + 16),
        ),
        v(
            "file-crc",
            Verify,
            "A file's CRC does not match (7).",
            flip(64),
        ),
        v(
            "block-crc-in-root",
            Verify,
            "The root holds another CRC for the block (7).",
            {
                let mut a = base();
                a[root_at + 8 + 16] ^= 1;
                let crc = crc32c(&a[root_at..]);
                set_u32(&mut a, 48, crc);
                reseal(&mut a);
                a
            },
        ),
        // Rules across the archive (5, 6)
        v(
            "root-key",
            Verify,
            "A root key is not the first key of its block (5).",
            archive(&[(file("A"), table(&[(file("a"), ext_a())]))], 1, false),
        ),
        v(
            "blocks-overlap",
            Verify,
            "The last key of a block is larger than the first of the next (5).",
            {
                let one = table(&[(file("a"), ext_a()), (file("c"), ext_a())]);
                let two = table(&[(file("b"), ext_b())]);
                archive(&[(file("a"), one), (file("b"), two)], 3, false)
            },
        ),
        v(
            "block-empty",
            Verify,
            "A block without entries (5).",
            archive(&[(file("a"), table(&[]))], 0, false),
        ),
        v(
            "file-count",
            Verify,
            "file_count is 3 and there are 2 files (6.3).",
            header(|a| set_u64(a, 24, 3)),
        ),
        v(
            "file-count-counts-dirs",
            Verify,
            "file_count includes the directory entry (6.3).",
            archive(&[(dir("d"), table(&[(dir("d"), zero)]))], 1, false),
        ),
        v(
            "parent-missing",
            Verify,
            "`d/b` has no directory entry for `d` (6.3).",
            one(&[(file("d/b"), ext_b())]),
        ),
        v(
            "grandparent-missing",
            Verify,
            "`d/e` is a directory and `d` has no entry (6.3).",
            one(&[(dir("d/e"), zero)]),
        ),
        v(
            "file-and-dir",
            Verify,
            "`a` is a file and a directory (6.3).",
            one(&[(file("a"), ext_a()), (dir("a"), zero)]),
        ),
        v(
            "dir-extent",
            Verify,
            "A directory entry whose extent is not all zero (6.2).",
            one(&[(dir("d"), at(64, 0))]),
        ),
        v(
            "empty-file-outside",
            Verify,
            "An empty file whose offset is 0 (6.2).",
            one(&[(file("a"), zero)]),
        ),
        v(
            "no-kind-byte",
            Verify,
            "A key without a kind byte (6.2).",
            archive(
                &[(b"a".to_vec(), table(&[(b"a".to_vec(), ext_a())]))],
                1,
                false,
            ),
        ),
        v("name-empty", Verify, "An empty name (6.1).", raw_key(b"\0")),
        v("name-dot", Verify, "The name `.` (6.1).", raw_key(b"\0.")),
        v(
            "name-dot-dot",
            Verify,
            "The name `..` (6.1).",
            raw_key(b"\0.."),
        ),
        v(
            "name-with-slash",
            Verify,
            "A `/` after the kind byte (6.2).",
            raw_key(b"\0a/b"),
        ),
        v(
            "name-with-nul",
            Verify,
            "A NUL in the name (6.1).",
            raw_key(b"\0a\0b"),
        ),
        v(
            "name-not-utf8",
            Verify,
            "The name is the byte 80 (6.1).",
            raw_key(b"\0\x80"),
        ),
        v(
            "name-overlong-utf8",
            Verify,
            "The name is C1 81, an overlong `A` (6.1).",
            raw_key(b"\0\xC1\x81"),
        ),
        v(
            "name-surrogate",
            Verify,
            "The name is ED A0 80, an encoded surrogate (6.1).",
            raw_key(b"\0\xED\xA0\x80"),
        ),
        v(
            "path-absolute",
            Verify,
            "The path `/a` (6.1).",
            raw_key(b"/\0a"),
        ),
        v(
            "path-dot-dot",
            Verify,
            "The path `../a`, with its directory entry missing too (6.1).",
            raw_key(b"../\0a"),
        ),
        v(
            "path-empty-element",
            Verify,
            "The path `d//a` (6.1).",
            one(&[(b"d//\0a".to_vec(), ext_a()), (dir("d"), zero)]),
        ),
        v(
            "upper-case-stored",
            Verify,
            "`A` stored in a case-insensitive archive (6.4).",
            archive(&[(file("A"), table(&[(file("A"), ext_a())]))], 1, true),
        ),
    ]
}

// ---------------------------------------------------------------------------
// vectors.json

/// ASCII only, so that no editor or tool can normalize a name.
fn quote(s: &str) -> String {
    let mut out = String::from("\"");
    for u in s.encode_utf16() {
        match u8::try_from(u) {
            Ok(c @ (b'"' | b'\\')) => out.extend(['\\', c as char]),
            Ok(c @ 0x20..=0x7E) => out.push(c as char),
            _ => write!(out, "\\u{u:04x}").unwrap(),
        }
    }
    out.push('"');
    out
}

fn array(items: impl IntoIterator<Item = String>) -> String {
    format!("[{}]", items.into_iter().collect::<Vec<_>>().join(", "))
}

fn kind_name(k: Kind) -> &'static str {
    match k {
        Kind::File => "file",
        Kind::Dir => "dir",
    }
}

fn pair(name: &str, k: Kind) -> String {
    array([quote(name), quote(kind_name(k))])
}

/// `"name": [` one item per line `]`
fn field(out: &mut String, name: &str, items: Vec<String>) {
    write!(out, ",\n      \"{name}\": [").unwrap();
    for (i, it) in items.iter().enumerate() {
        let sep = if i == 0 { "" } else { "," };
        write!(out, "{sep}\n        {it}").unwrap();
    }
    out.push_str(if items.is_empty() { "]" } else { "\n      ]" });
}

fn json() -> String {
    let mut out = String::from("{\n  \"valid\": [");
    for (i, v) in valid().iter().enumerate() {
        out.push_str(if i == 0 { "\n" } else { ",\n" });
        write!(
            out,
            "    {{\n      \"archive\": \"valid/{}.corfs\",\n      \"about\": {},\n      \"case_insensitive\": {}",
            v.name,
            quote(v.about),
            v.case_insensitive
        )
        .unwrap();
        let hex = |d: &[u8]| d.iter().map(|b| format!("{b:02x}")).collect::<String>();
        let f = v.files.iter();
        field(
            &mut out,
            "files",
            f.map(|(p, d)| array([quote(p), quote(&hex(d))])).collect(),
        );
        let l = v
            .lists()
            .into_iter()
            .map(|(d, l)| array([quote(&d), array(l.iter().map(|(n, k)| pair(n, *k)))]));
        field(&mut out, "lists", l.collect());
        field(
            &mut out,
            "absent",
            v.absent.iter().map(|p| quote(p)).collect(),
        );
        let s = v.spellings.iter();
        field(
            &mut out,
            "spellings",
            s.map(|(a, b)| array([quote(a), quote(b)])).collect(),
        );
        let r = v.resume.iter().map(|(d, (n, k), only, want)| {
            format!(
                "{{\"dir\": {}, \"after\": {}, \"only\": {}, \"names\": {}}}",
                quote(d),
                pair(n, *k),
                only.map_or("null".into(), |k| quote(kind_name(k))),
                array(want.iter().map(|n| quote(n)))
            )
        });
        field(&mut out, "resume", r.collect());
        out.push_str("\n    }");
    }
    out.push_str("\n  ],\n  \"invalid\": [");
    for (i, v) in invalid().iter().enumerate() {
        let (stage, get) = match v.stage {
            Open => ("open", String::new()),
            Read(p) => ("read", format!(", \"get\": {}", quote(p))),
            Verify => ("verify", String::new()),
        };
        write!(
            out,
            "{}\n    {{\"archive\": \"invalid/{}.corfs\", \"refused_by\": \"{stage}\"{get}, \"about\": {}}}",
            if i == 0 { "" } else { "," },
            v.name,
            quote(v.about)
        )
        .unwrap();
    }
    out.push_str("\n  ]\n}\n");
    out
}

// ---------------------------------------------------------------------------
// Tests

fn root_dir() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("../../spec/vectors")
}

/// Every generated file by its path below `spec/vectors`.
fn generated() -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::from([("vectors.json".to_owned(), json().into_bytes())]);
    let v = valid()
        .into_iter()
        .map(|v| (format!("valid/{}.corfs", v.name), v.bytes()));
    let i = invalid()
        .into_iter()
        .map(|v| (format!("invalid/{}.corfs", v.name), v.bytes));
    for (name, bytes) in v.chain(i) {
        assert!(out.insert(name.clone(), bytes).is_none(), "{name} twice");
    }
    out
}

/// The archives and `vectors.json` that are there.
fn committed() -> BTreeMap<String, Vec<u8>> {
    let mut out = BTreeMap::new();
    let mut add = |name: String| {
        if let Ok(b) = fs::read(root_dir().join(&name)) {
            out.insert(name, b);
        }
    };
    add("vectors.json".into());
    for sub in ["valid", "invalid"] {
        for e in fs::read_dir(root_dir().join(sub)).into_iter().flatten() {
            add(format!(
                "{sub}/{}",
                e.unwrap().file_name().to_str().unwrap()
            ));
        }
    }
    out
}

#[test]
#[ignore = "writes spec/vectors; run only after an intentional change"]
fn regenerate() {
    let new = generated();
    for name in committed().keys().filter(|n| !new.contains_key(*n)) {
        fs::remove_file(root_dir().join(name)).unwrap();
    }
    for (name, bytes) in new {
        let p = root_dir().join(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, bytes).unwrap();
    }
}

#[test]
fn committed_vectors_are_the_generated_ones() {
    let (new, old) = (generated(), committed());
    let names = |m: &BTreeMap<String, Vec<u8>>| m.keys().cloned().collect::<Vec<_>>();
    assert_eq!(names(&new), names(&old));
    for (name, bytes) in new {
        assert!(
            bytes == old[&name],
            "{name} differs: see the top of this file"
        );
    }
}

/// `bytes` in a file, opened in both local ways.
fn open_both(tmp: &Path, bytes: &[u8]) -> [corfs::Result<Archive>; 2] {
    let p = tmp.join("v.corfs");
    fs::write(&p, bytes).unwrap();
    [Archive::open_mapped(&p), Archive::open_unmapped(&p)]
}

fn list(
    a: &Archive,
    d: &str,
    only: Option<Kind>,
    after: Option<(&str, Kind)>,
) -> Vec<(String, Kind)> {
    let mut out = Vec::new();
    let flow = a
        .list(d, only, after, |n, s| {
            out.push((n.to_owned(), s.kind()));
            ControlFlow::<()>::Continue(())
        })
        .unwrap();
    assert!(flow.is_continue());
    out
}

#[test]
fn valid_archives_read_as_stated() {
    for v in valid() {
        let name = v.name;
        let tmp = tempfile::tempdir().unwrap();
        for a in open_both(tmp.path(), &v.bytes()) {
            let a = a.unwrap_or_else(|e| panic!("{name}: {e}"));
            if a.is_mapped() {
                a.verify().unwrap_or_else(|e| panic!("{name}: {e}"));
            }
            assert_eq!(a.header().case_insensitive, v.case_insensitive, "{name}");
            assert_eq!(a.file_count(), v.files.len() as u64, "{name}");
            for (p, d) in &v.files {
                assert_eq!(a.get(p).unwrap().as_deref(), Some(&d[..]), "{name}: {p:?}");
                assert_eq!(a.stat(p).unwrap().unwrap().len(), d.len() as u64);
            }
            for (d, want) in v.lists() {
                assert_eq!(a.stat(&d).unwrap(), Some(Stat::Dir), "{name}: {d:?}");
                assert_eq!(a.get(&d).unwrap(), None, "{name}: {d:?}");
                assert_eq!(list(&a, &d, None, None), want, "{name}: {d:?}");
            }
            for p in &v.absent {
                assert_eq!(a.stat(p).unwrap(), None, "{name}: {p:?}");
                assert_eq!(a.get(p).unwrap(), None, "{name}: {p:?}");
            }
            for (asked, stored) in &v.spellings {
                assert_eq!(a.stored_path(asked).unwrap().as_deref(), Some(*stored));
                assert_eq!(a.stat(asked).unwrap(), a.stat(stored).unwrap());
            }
            for (d, after, only, want) in &v.resume {
                let got = list(&a, d, *only, Some(*after));
                let got: Vec<&str> = got.iter().map(|(n, _)| n.as_str()).collect();
                assert_eq!(&got, want, "{name}: {d:?} after {after:?} only {only:?}");
            }
        }
    }
}

/// What damages the archives is the damage: without it they are valid.
#[test]
fn the_undamaged_archives_are_valid() {
    let tmp = tempfile::tempdir().unwrap();
    for bytes in [
        base(),
        header(|_| ()),
        block_at(extent(75, &table(&[(file("a"), ext_a())]))),
        keys(1, &[0], b"\x00\x02\x00a"),
        keys(2, &[0], b"\x00\x02\x00a\x01\x01b"),
        with_root(vec![], &table(&[]), 0, false),
        archive(&[(file("a"), table(&[(file("a"), ext_a())]))], 1, true),
    ] {
        let [a, _] = open_both(tmp.path(), &bytes);
        a.unwrap().verify().unwrap();
    }
}

#[test]
fn invalid_archives_are_refused_where_stated() {
    for v in invalid() {
        let name = v.name;
        let tmp = tempfile::tempdir().unwrap();
        for a in open_both(tmp.path(), &v.bytes) {
            let a = match (a, v.stage) {
                (Err(_), Open) => continue,
                (Err(e), _) => panic!("{name}: refused on open already: {e}"),
                (Ok(_), Open) => panic!("{name}: opened"),
                (Ok(a), _) => a,
            };
            if let Read(p) = v.stage {
                assert!(a.get(p).is_err(), "{name}: get {p:?} did not fail");
            }
            if a.is_mapped() {
                assert!(a.verify().is_err(), "{name}: verify did not fail");
            }
            // Whatever ordinary reads answer, they must return (spec §7).
            for p in ["", "a", "b", "d", "d/b", ".", "zz"] {
                let _ = (a.stat(p), a.get(p));
                let _ = a.read_dir(p);
            }
        }
    }
}
