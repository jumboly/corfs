//! Golden archive: pins the version-1 byte format and shows that `spec/format.md`
//! alone is enough to write a reader.
//!
//! The fixtures `tests/fixtures/*.corfs` are the models below written by
//! `ArchiveWriter` (see `FIXTURES`), with the root at the end and at the front. Regenerate them only for an intentional format
//! change (and update the spec first):
//!
//! ```text
//! cargo test -p corfs --test golden -- --ignored regenerate_golden_fixtures
//! ```

use corfs::{Archive, ArchiveWriter, Dedup, Entry, Stat, WriteOptions};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::path::{Path, PathBuf};

type Model = BTreeMap<String, Vec<u8>>;
/// Files plus (possibly empty) directories to declare.
type Tree = (Model, Vec<&'static str>);

/// Small enough that the entries need several index blocks, large enough that one
/// block holds more than 16 entries (so a second restart point is exercised).
const GOLDEN_OPTS: WriteOptions = WriteOptions {
    dedup: Dedup::Archive,
    block_size: 500,
    case_insensitive: false,
    root_reserve: 0,
};

/// As `GOLDEN_OPTS`, with room for the root right after the header (spec §2): the root
/// is put there and part of the reservation stays unused, so a reader must locate the
/// root through the header's extent alone.
const FRONT_OPTS: WriteOptions = WriteOptions {
    root_reserve: 256,
    ..GOLDEN_OPTS
};

/// Small blocks, so that mixed-case keys land on block boundaries.
const CI_OPTS: WriteOptions = WriteOptions {
    dedup: Dedup::None,
    block_size: 160,
    case_insensitive: true,
    root_reserve: 0,
};

/// The documented input set: an empty file, a Japanese path, nested directories, two
/// files with identical content (deduplicated into one extent), empty directories
/// (one nested beside files) and enough short entries for several index blocks.
fn golden_model() -> Tree {
    let mut m = Model::new();
    m.insert("empty".into(), vec![]);
    m.insert(
        "日本語/ファイル.txt".into(),
        "こんにちは\n".as_bytes().to_vec(),
    );
    m.insert("a/b/c/deep.txt".into(), b"deep\n".to_vec());
    m.insert("a/b/note".into(), b"note\n".to_vec());
    m.insert("a.txt".into(), b"a\n".to_vec());
    m.insert("dup/one".into(), b"identical content\n".to_vec());
    m.insert("dup/two".into(), b"identical content\n".to_vec());
    for i in 0..40 {
        m.insert(format!("n/{i:02}"), format!("file {i}\n").into_bytes());
    }
    (m, vec!["void", "a/b/empty"])
}

/// A small case-insensitive archive (spec §6.4): mixed-case files and directories,
/// a name that begins another (`a`, `Ab`), non-ASCII letters that are not folded
/// (`É`/`é`, `Ａ`), all-lower-case names and an empty mixed-case directory.
fn ci_model() -> Tree {
    let mut m = Model::new();
    m.insert("README.md".into(), b"read me\n".to_vec());
    m.insert("a".into(), b"a\n".to_vec());
    m.insert("Ab".into(), b"Ab\n".to_vec());
    m.insert("Docs/Guide.TXT".into(), b"guide\n".to_vec());
    m.insert("Docs/INDEX".into(), b"index\n".to_vec());
    m.insert("Docs/Sub/x".into(), b"x\n".to_vec());
    m.insert("docs.txt".into(), b"docs\n".to_vec());
    m.insert("É.txt".into(), b"e-acute upper\n".to_vec());
    m.insert("é.txt".into(), b"e-acute lower\n".to_vec());
    m.insert("日本/Ａ.txt".into(), b"full-width A\n".to_vec());
    (m, vec!["Docs/Old"])
}

/// Spec §6.4 folding: bytes `A`..=`Z` only.
fn fold(s: &str) -> String {
    String::from_utf8(s.bytes().map(|b| b.to_ascii_lowercase()).collect()).unwrap()
}

fn fixture_path(name: &str) -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR"))
        .join("tests/fixtures")
        .join(name)
}

fn fixture(name: &str) -> Vec<u8> {
    fs::read(fixture_path(name)).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; regenerate with `cargo test -p corfs --test golden -- --ignored regenerate_golden_fixtures`",
            fixture_path(name).display()
        )
    })
}

/// Writes the model in the writer's order: by entry key for a file (parent `/` +
/// `0x00` + name, spec §6.2; `fold(parent) + 00 + fold(name) + FE [+ name]`, §6.4),
/// `path + "/"` (folded in §6.4) for a directory.
fn write(dst: &Path, opts: WriteOptions, (files, dirs): &Tree) {
    let ci = opts.case_insensitive;
    let stored = |p: &str| if ci { fold(p) } else { p.to_owned() };
    // (order key, path as given, data or `None` for a directory)
    let mut calls = Vec::new();
    for (p, d) in files {
        let at = p.rfind('/').map_or(0, |i| i + 1);
        let s = stored(p);
        let mut key = [&s.as_bytes()[..at], &[0], &s.as_bytes()[at..]].concat();
        if ci {
            key.push(0xFE);
            if s != *p {
                key.extend_from_slice(&p.as_bytes()[at..]);
            }
        }
        calls.push((key, p.as_str(), Some(d)));
    }
    for d in dirs {
        calls.push((format!("{}/", stored(d)).into_bytes(), *d, None));
    }
    calls.sort();
    let mut w = ArchiveWriter::create(dst, opts).unwrap();
    for (_, p, d) in calls {
        match d {
            Some(d) => w.add(p, &mut d.as_slice()).unwrap(),
            None => w.add_dir(p).unwrap(),
        }
    }
    w.finish().unwrap();
}

/// (file name, writer options, model) of each pinned fixture.
type Fixture = (&'static str, WriteOptions, fn() -> Tree);

const FIXTURES: [Fixture; 3] = [
    ("v1.corfs", GOLDEN_OPTS, golden_model),
    ("v1-case-insensitive.corfs", CI_OPTS, ci_model),
    ("v1-front-root.corfs", FRONT_OPTS, golden_model),
];

#[test]
#[ignore = "writes tests/fixtures/*.corfs; run only after an intentional format change"]
fn regenerate_golden_fixtures() {
    for (name, opts, model) in FIXTURES {
        let p = fixture_path(name);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        // The writer refuses to clobber, which is what we want everywhere else.
        let _ = fs::remove_file(&p);
        write(&p, opts, &model());
        let len = fs::metadata(&p).unwrap().len();
        assert!(len < 4096, "{name} grew to {len} bytes");
    }
}

#[test]
fn writer_reproduces_fixture_bytes() {
    for (name, opts, model) in FIXTURES {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join(name);
        write(&dst, opts, &model());
        let now = fs::read(&dst).unwrap();
        let pinned = fixture(name);
        // A byte diff is useless in a panic message; report where it starts.
        let first_diff = now.iter().zip(&pinned).position(|(a, b)| a != b);
        assert!(
            now == pinned,
            "{name}: writer output differs from the fixture (len {} vs {}, first difference at {first_diff:?}); \
             either the format changed (update spec + regenerate) or the writer lost determinism",
            now.len(),
            pinned.len()
        );
    }
}

/// Every directory of the model: explicit ones and all ancestors (the root excluded).
fn all_dirs((files, dirs): &Tree) -> BTreeSet<String> {
    let mut out: BTreeSet<String> = dirs.iter().map(|d| d.to_string()).collect();
    for p in files.keys().map(String::as_str).chain(dirs.iter().copied()) {
        for (i, _) in p.match_indices('/') {
            out.insert(p[..i].to_owned());
        }
    }
    out
}

#[test]
fn fixture_reads_back_through_the_library() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("v1.corfs");
    fs::write(&path, fixture("v1.corfs")).unwrap();
    let a = Archive::open_mapped(&path).unwrap();
    a.verify().unwrap();
    let model = golden_model();
    assert_eq!(a.file_count().unwrap(), model.0.len() as u64);
    assert!(
        a.block_count().unwrap() >= 3,
        "{} blocks",
        a.block_count().unwrap()
    );

    let mut seen = Model::new();
    let mut dirs = BTreeSet::new();
    let mut extents = BTreeMap::new();
    let mut e = a.entries().unwrap();
    while let Some(entry) = e.next().unwrap() {
        match entry {
            Entry::File { path, data, extent } => {
                seen.insert(path.to_owned(), data.to_vec());
                extents.insert(path.to_owned(), extent);
            }
            Entry::Dir { path } => {
                dirs.insert(path.to_owned());
            }
        }
    }
    assert_eq!(seen, model.0);
    assert_eq!(dirs, all_dirs(&model));
    for (p, d) in &model.0 {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(d.as_slice()), "{p}");
    }
    assert_eq!(
        extents["dup/one"], extents["dup/two"],
        "deduplicated files share one extent"
    );
    assert_eq!(extents["empty"].length, 0);
    assert_eq!(
        extents["empty"].crc32c, 0,
        "spec §1: CRC of an empty range is 0"
    );
    assert_eq!(a.stat("a/b").unwrap(), Some(Stat::Dir));
    assert_eq!(a.stat("a/b/empty").unwrap(), Some(Stat::Dir));
    assert_eq!(
        names(&a, ""),
        ["a.txt", "empty", "a", "dup", "n", "void", "日本語"]
    );
    assert_eq!(names(&a, "a/b"), ["note", "c", "empty"]);

    // The front-root variant reads the same through the library.
    let path = tmp.path().join("v1-front-root.corfs");
    fs::write(&path, fixture("v1-front-root.corfs")).unwrap();
    let front = Archive::open_mapped(&path).unwrap();
    front.verify().unwrap();
    assert_eq!(front.header().unwrap().root.offset, 64);
    for (p, d) in &model.0 {
        assert_eq!(front.get(p).unwrap().as_deref(), Some(d.as_slice()), "{p}");
    }

    let path = tmp.path().join("v1-case-insensitive.corfs");
    fs::write(&path, fixture("v1-case-insensitive.corfs")).unwrap();
    let a = Archive::open_mapped(&path).unwrap();
    a.verify().unwrap();
    assert!(a.header().unwrap().case_insensitive);
    let model = ci_model();
    assert!(
        a.block_count().unwrap() >= 3,
        "{} blocks",
        a.block_count().unwrap()
    );
    for (p, d) in &model.0 {
        for q in [p.clone(), fold(p), p.to_ascii_uppercase()] {
            assert_eq!(a.get(&q).unwrap().as_deref(), Some(d.as_slice()), "{q}");
        }
    }
    let (mut seen, mut dirs) = (Model::new(), BTreeSet::new());
    let mut e = a.entries().unwrap();
    while let Some(entry) = e.next().unwrap() {
        match entry {
            Entry::File { path, data, .. } => {
                seen.insert(path.to_owned(), data.to_vec());
            }
            Entry::Dir { path } => {
                dirs.insert(path.to_owned());
            }
        }
    }
    assert_eq!(seen, model.0, "entries are spelled as written");
    assert_eq!(dirs, all_dirs(&model));
    assert_eq!(a.stat("DOCS/old").unwrap(), Some(Stat::Dir));
    assert_eq!(names(&a, "docs"), ["Guide.TXT", "INDEX", "Old", "Sub"]);
}

fn names(a: &Archive, d: &str) -> Vec<String> {
    a.read_dir(d).unwrap().into_iter().map(|e| e.name).collect()
}

/// Reads the fixtures with `spec::read_all`, a decoder written from `spec/format.md`
/// alone (no `corfs`/`corfs-core`), and checks them against the models.
#[test]
fn independent_decoder_reads_fixture() {
    let bytes = fixture("v1.corfs");
    let model = golden_model();
    let archive = spec::read_all(&bytes).unwrap_or_else(|e| panic!("spec reader: {e}"));
    assert_eq!(archive.files, model.0);
    assert_eq!(archive.dirs, all_dirs(&model));
    assert!(!archive.case_insensitive);
    // The fixture must exercise what it claims to.
    assert!(archive.block_sizes.len() >= 3, "{:?}", archive.block_sizes);
    assert!(
        archive.block_sizes.iter().any(|&n| n > 16),
        "no block with a second restart point: {:?}",
        archive.block_sizes
    );
    // §4.4/§5 lookup (restart binary search + linear scan) for every path and some misses.
    for (p, d) in &model.0 {
        assert_eq!(
            spec::get(&bytes, p).unwrap().as_deref(),
            Some(d.as_slice()),
            "{p}"
        );
    }
    for miss in [
        "", "0", "a", "a/b", "dup/", "dup/on", "dup/one0", "n/40", "zzz", "\u{FFFF}", "void",
        "EMPTY",
    ] {
        assert_eq!(spec::get(&bytes, miss).unwrap(), None, "{miss}");
    }
    // §6.2 listings: files by name, then directories by name.
    let names = |d| spec::list(&bytes, d).unwrap();
    assert_eq!(
        names(""),
        [
            ("a.txt".to_owned(), false),
            ("empty".to_owned(), false),
            ("a".to_owned(), true),
            ("dup".to_owned(), true),
            ("n".to_owned(), true),
            ("void".to_owned(), true),
            ("日本語".to_owned(), true),
        ]
    );
    assert_eq!(names("a/b").len(), 3);
    assert_eq!(names("n").len(), 40);
    assert!(names("void").is_empty() && names("empty").is_empty());
    // The decoder is not vacuous: every byte is covered by some check, so any flip fails.
    for i in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[i] ^= 0x10;
        assert!(spec::read_all(&bad).is_err(), "flip at {i} accepted");
    }

    let bytes = fixture("v1-case-insensitive.corfs");
    let model = ci_model();
    let archive = spec::read_all(&bytes).unwrap_or_else(|e| panic!("spec reader: {e}"));
    assert!(archive.case_insensitive);
    assert_eq!(archive.files, model.0, "paths restored in their spelling");
    assert_eq!(archive.dirs, all_dirs(&model));
    assert!(archive.block_sizes.len() >= 3, "{:?}", archive.block_sizes);
    for (p, d) in &model.0 {
        for q in [p.clone(), fold(p), p.to_ascii_uppercase()] {
            assert_eq!(
                spec::get(&bytes, &q).unwrap().as_deref(),
                Some(d.as_slice()),
                "{q}"
            );
        }
    }
    // Only ASCII is folded (spec §6.4): `é.txt` is its own file, `ａ` is not `Ａ`.
    assert_eq!(
        spec::get(&bytes, "é.TXT").unwrap().as_deref(),
        Some(&b"e-acute lower\n"[..])
    );
    assert_eq!(spec::get(&bytes, "日本/ａ.txt").unwrap(), None);
    for miss in ["", "aa", "A b", "docs", "docs.tx", "\u{FFFF}"] {
        assert_eq!(spec::get(&bytes, miss).unwrap(), None, "{miss}");
    }
    // Listings: spellings, in key order (`Ab` before `a`).
    assert_eq!(
        names_of(spec::list(&bytes, "").unwrap()),
        [
            "Ab",
            "a",
            "docs.txt",
            "README.md",
            "É.txt",
            "é.txt",
            "Docs",
            "日本"
        ]
    );
    assert_eq!(
        names_of(spec::list(&bytes, "DOCS").unwrap()),
        ["Guide.TXT", "INDEX", "Old", "Sub"]
    );
    for i in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[i] ^= 0x10;
        assert!(
            spec::read_all(&bad).is_err(),
            "case-insensitive: flip at {i} accepted"
        );
    }
    // The same model with the root at the front (spec §2: placement is free). The
    // decoder finds it through the header extent alone; the unused rest of the
    // reservation is referenced by nothing, so flips there, and only there, pass.
    let bytes = fixture("v1-front-root.corfs");
    let model = golden_model();
    let archive = spec::read_all(&bytes).unwrap_or_else(|e| panic!("spec reader: {e}"));
    assert_eq!(archive.files, model.0);
    assert_eq!(archive.dirs, all_dirs(&model));
    assert!(archive.block_sizes.len() >= 3, "{:?}", archive.block_sizes);
    for (p, d) in &model.0 {
        assert_eq!(
            spec::get(&bytes, p).unwrap().as_deref(),
            Some(d.as_slice()),
            "{p}"
        );
    }
    assert_eq!(names("a/b").len(), 3);
    let root_offset = u64::from_le_bytes(bytes[32..40].try_into().unwrap());
    let root_len = u64::from_le_bytes(bytes[40..48].try_into().unwrap());
    assert_eq!(root_offset, 64);
    let unused = (64 + root_len) as usize..(64 + FRONT_OPTS.root_reserve) as usize;
    assert!(unused.len() > 16, "want unused reservation: {unused:?}");
    for i in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[i] ^= 0x10;
        assert_eq!(
            spec::read_all(&bad).is_err(),
            !unused.contains(&i),
            "front root: flip at {i} (unused {unused:?})"
        );
    }

    // The CRC implementation itself, against the RFC 3720 check value.
    assert_eq!(spec::crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(spec::crc32c(b""), 0);
}

fn names_of(v: Vec<(String, bool)>) -> Vec<String> {
    v.into_iter().map(|(n, _)| n).collect()
}

/// An independent reader of `spec/format.md` version 1. Plain byte slicing, its own
/// CRC-32C, its own varint and front-coding decoder; every rule the spec states for a
/// reader (and for `verify`) is checked. Section numbers refer to the spec.
mod spec {
    use std::collections::{BTreeMap, BTreeSet};

    type R<T> = Result<T, String>;

    pub struct Decoded {
        pub files: BTreeMap<String, Vec<u8>>,
        pub dirs: BTreeSet<String>,
        /// §3 flags bit 0 (§6.4).
        pub case_insensitive: bool,
        /// Entry count of each index block, in root order.
        pub block_sizes: Vec<usize>,
    }

    /// §1: CRC-32C, reflected polynomial 0x82F63B78, init and final XOR 0xFFFFFFFF.
    pub fn crc32c(data: &[u8]) -> u32 {
        let mut table = [0u32; 256];
        for (i, slot) in table.iter_mut().enumerate() {
            let mut c = i as u32;
            for _ in 0..8 {
                c = if c & 1 != 0 {
                    (c >> 1) ^ 0x82F6_3B78
                } else {
                    c >> 1
                };
            }
            *slot = c;
        }
        let mut c = 0xFFFF_FFFFu32;
        for &b in data {
            c = table[((c ^ u32::from(b)) & 0xFF) as usize] ^ (c >> 8);
        }
        c ^ 0xFFFF_FFFF
    }

    fn slice(b: &[u8], at: usize, len: usize) -> R<&[u8]> {
        at.checked_add(len)
            .and_then(|end| b.get(at..end))
            .ok_or_else(|| format!("read of {len} bytes at {at} is out of bounds"))
    }

    fn u32le(b: &[u8], at: usize) -> R<u32> {
        Ok(u32::from_le_bytes(slice(b, at, 4)?.try_into().unwrap()))
    }

    fn u64le(b: &[u8], at: usize) -> R<u64> {
        Ok(u64::from_le_bytes(slice(b, at, 8)?.try_into().unwrap()))
    }

    #[derive(Debug, Clone, Copy, PartialEq)]
    struct Extent {
        offset: u64,
        length: u64,
        crc32c: u32,
    }

    /// §1: offset u64, length u64, crc32c u32.
    fn extent(b: &[u8], at: usize) -> R<Extent> {
        Ok(Extent {
            offset: u64le(b, at)?,
            length: u64le(b, at + 8)?,
            crc32c: u32le(b, at + 16)?,
        })
    }

    /// §3 rule 6 / §5: the extent lies in [64, archive_length]; returns its bytes.
    fn bytes_of<'a>(archive: &'a [u8], e: Extent, what: &str) -> R<&'a [u8]> {
        let end = e
            .offset
            .checked_add(e.length)
            .ok_or_else(|| format!("{what}: extent overflows"))?;
        if e.offset < 64 || end > archive.len() as u64 {
            return Err(format!("{what}: extent {e:?} outside [64, archive_length]"));
        }
        Ok(&archive[e.offset as usize..end as usize])
    }

    fn checked<'a>(archive: &'a [u8], e: Extent, what: &str) -> R<&'a [u8]> {
        let b = bytes_of(archive, e, what)?;
        if crc32c(b) != e.crc32c {
            return Err(format!("{what}: CRC mismatch"));
        }
        Ok(b)
    }

    /// §3, checks in the spec's order. Returns (file_count, root extent, flag bit 0).
    fn header(a: &[u8]) -> R<(u64, Extent, bool)> {
        let h = slice(a, 0, 64).map_err(|_| "shorter than the 64-byte header".to_string())?;
        if h[..8] != [0x89, b'C', b'O', b'R', b'F', b'S', 0x0D, 0x0A] {
            return Err("bad magic".into());
        }
        let version = u32le(h, 8)?;
        if version != 1 {
            return Err(format!("unsupported version {version}"));
        }
        if crc32c(&h[..60]) != u32le(h, 60)? {
            return Err("header CRC mismatch".into());
        }
        let flags = u32le(h, 12)?;
        if flags & !1 != 0 {
            return Err(format!("unknown flags {flags:#x}"));
        }
        if h[52..60].iter().any(|&x| x != 0) {
            return Err("non-zero padding".into());
        }
        if u64le(h, 16)? != a.len() as u64 {
            return Err("archive_length does not match the real length".into());
        }
        let root = extent(h, 32)?;
        bytes_of(a, root, "root")?;
        Ok((u64le(h, 24)?, root, flags & 1 == 1))
    }

    /// §4.3 varint: LEB128, at most 2 bytes, minimal, value 0..=4096.
    fn varint(keys: &[u8], pos: &mut usize) -> R<usize> {
        let b0 = *keys.get(*pos).ok_or("varint past key region")?;
        *pos += 1;
        if b0 & 0x80 == 0 {
            return Ok(usize::from(b0));
        }
        let b1 = *keys.get(*pos).ok_or("varint past key region")?;
        *pos += 1;
        if b1 & 0x80 != 0 {
            return Err("varint longer than 2 bytes".into());
        }
        if b1 == 0 {
            return Err("non-minimal varint".into());
        }
        let v = usize::from(b0 & 0x7F) | usize::from(b1) << 7;
        if v > 4096 {
            return Err(format!("varint {v} > 4096"));
        }
        Ok(v)
    }

    fn common_prefix(a: &[u8], b: &[u8]) -> usize {
        a.iter().zip(b).take_while(|(x, y)| x == y).count()
    }

    /// §4.1 layout of a table.
    struct Layout<'a> {
        n: usize,
        extents: &'a [u8],
        restarts: &'a [u8],
        keys: &'a [u8],
    }

    fn layout(t: &[u8]) -> R<Layout<'_>> {
        let n = u32le(t, 0)? as usize;
        let k = u32le(t, 4)? as usize;
        let r = n.div_ceil(16);
        if t.len() != 8 + 20 * n + 4 * r + k {
            return Err(format!("table length {} != 8 + 20n + 4r + k", t.len()));
        }
        Ok(Layout {
            n,
            extents: &t[8..8 + 20 * n],
            restarts: &t[8 + 20 * n..8 + 20 * n + 4 * r],
            keys: &t[8 + 20 * n + 4 * r..],
        })
    }

    /// §4: every entry, with every encoding rule checked.
    fn table(t: &[u8]) -> R<Vec<(Vec<u8>, Extent)>> {
        let Layout {
            n,
            extents: ext,
            restarts: rst,
            keys,
        } = layout(t)?;
        let mut out: Vec<(Vec<u8>, Extent)> = Vec::with_capacity(n);
        let mut pos = 0;
        let mut prev: Vec<u8> = Vec::new();
        for i in 0..n {
            let restart = i % 16 == 0;
            if restart && u32le(rst, 4 * (i / 16))? as usize != pos {
                return Err(format!("restart {} does not point at key {i}", i / 16));
            }
            let shared = varint(keys, &mut pos)?;
            let unshared = varint(keys, &mut pos)?;
            if restart && shared != 0 {
                return Err(format!("key {i}: shared != 0 at a restart point"));
            }
            if shared > prev.len() {
                return Err(format!("key {i}: shared exceeds the previous key"));
            }
            let mut key = prev[..shared].to_vec();
            key.extend_from_slice(slice(keys, pos, unshared)?);
            pos += unshared;
            if !(1..=4096).contains(&key.len()) {
                return Err(format!("key {i}: length {}", key.len()));
            }
            if i > 0 && key <= prev {
                return Err(format!("key {i}: not strictly increasing"));
            }
            if !restart && shared != common_prefix(&prev, &key) {
                return Err(format!("key {i}: shared is not the longest common prefix"));
            }
            out.push((key.clone(), extent(ext, 20 * i)?));
            prev = key;
        }
        if pos != keys.len() {
            return Err("key region not used up exactly".into());
        }
        Ok(out)
    }

    /// §6.1 rules for one path.
    fn path_ok(p: &[u8]) -> R<String> {
        let s = std::str::from_utf8(p).map_err(|_| "path is not UTF-8".to_string())?;
        let bad = !(1..=4095).contains(&p.len())
            || s.starts_with('/')
            || s.ends_with('/')
            || s.contains('\0')
            || s.split('/').any(|c| c.is_empty() || c == "." || c == "..");
        if bad {
            return Err(format!("invalid path {s:?}"));
        }
        Ok(s.to_owned())
    }

    /// One decoded key: (is_dir, parent prefix as stored incl. '/', name as searched,
    /// name as spelled).
    struct Key {
        is_dir: bool,
        parent: Vec<u8>,
        name: Vec<u8>,
        spelling: String,
    }

    /// §6.2 / §6.4: the kind byte sits right after the last `/` (or at 0); with the
    /// flag, the name ends at the one 0xFE and may be followed by its spelling.
    fn decode_key(key: &[u8], ci: bool) -> R<Key> {
        let at = key.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let is_dir = match key.get(at) {
            Some(0x00) => false,
            Some(0xFF) => true,
            _ => return Err(format!("key {key:?}: no kind byte after the last '/'")),
        };
        let rest = &key[at + 1..];
        let (name, spelling) = if ci {
            if rest.iter().filter(|&&b| b == 0xFE).count() != 1 {
                return Err(format!("key {key:?}: not exactly one 0xFE"));
            }
            let end = rest.iter().position(|&b| b == 0xFE).unwrap();
            let (name, sp) = (&rest[..end], &rest[end + 1..]);
            if key[..at + 1 + end]
                .iter()
                .any(|b| (0x41..=0x5A).contains(b))
            {
                return Err(format!("key {key:?}: upper-case before 0xFE"));
            }
            if !sp.is_empty() && (sp.len() != name.len() || fold(sp) != name || sp == name) {
                return Err(format!("key {key:?}: bad spelling after 0xFE"));
            }
            (name, if sp.is_empty() { name } else { sp })
        } else {
            (rest, rest)
        };
        let path = [&key[..at], name].concat();
        path_ok(&path)?;
        Ok(Key {
            is_dir,
            parent: key[..at].to_vec(),
            name: name.to_vec(),
            spelling: path_ok(spelling)?,
        })
    }

    /// §6.4: bytes 0x41..=0x5A get 0x20 added, nothing else changes.
    fn fold(p: &[u8]) -> Vec<u8> {
        p.iter()
            .map(|&b| {
                if (0x41..=0x5A).contains(&b) {
                    b + 0x20
                } else {
                    b
                }
            })
            .collect()
    }

    /// Walks header → root → every index block → every entry (§3, §4, §5, §6) and
    /// returns the files and directories by their full spelled paths (§6.4: each
    /// directory's spelling comes from its own entry).
    pub fn read_all(a: &[u8]) -> R<Decoded> {
        let (file_count, root_ext, ci) = header(a)?;
        let root = table(checked(a, root_ext, "root")?)?;
        // Keyed by path as searched (= as stored before 0xFE): (spelled name, data).
        let mut files: BTreeMap<String, (String, Vec<u8>)> = BTreeMap::new();
        let mut dirs: BTreeMap<String, String> = BTreeMap::new();
        let mut ids = BTreeSet::new();
        let mut block_sizes = Vec::new();
        let mut last: Option<Vec<u8>> = None;
        for (bi, (root_key, be)) in root.iter().enumerate() {
            if be.length > 16 << 20 {
                return Err(format!("block {bi}: larger than 16 MiB"));
            }
            let entries = table(checked(a, *be, &format!("block {bi}"))?)?;
            let first = entries.first().ok_or(format!("block {bi}: empty"))?;
            if &first.0 != root_key {
                return Err(format!("block {bi}: first key differs from its root key"));
            }
            block_sizes.push(entries.len());
            for (key, e) in entries {
                if last.as_ref().is_some_and(|l| key <= *l) {
                    return Err("keys not increasing across blocks".into());
                }
                let k = decode_key(&key, ci)?;
                let p = String::from_utf8([k.parent.as_slice(), &k.name].concat()).unwrap();
                // §6.4: no two keys equal up to 0xFE.
                if !ids.insert((k.is_dir, p.clone())) {
                    return Err(format!("{p}: twice"));
                }
                if k.is_dir {
                    let zero = Extent {
                        offset: 0,
                        length: 0,
                        crc32c: 0,
                    };
                    if e != zero {
                        return Err(format!("directory {p}: non-zero extent"));
                    }
                    dirs.insert(p, k.spelling);
                } else {
                    let data = checked(a, e, &p)?.to_vec();
                    files.insert(p, (k.spelling, data));
                }
                last = Some(key);
            }
        }
        // §6.3 (with §6.4: judged on paths as searched), checked naively.
        if files.len() as u64 != file_count {
            return Err("file_count mismatch".into());
        }
        for p in files.keys().chain(dirs.keys()) {
            for (i, _) in p.match_indices('/') {
                if !dirs.contains_key(&p[..i]) {
                    return Err(format!("{p}: ancestor {} has no directory entry", &p[..i]));
                }
            }
        }
        if let Some(p) = files.keys().find(|p| dirs.contains_key(*p)) {
            return Err(format!("{p} is both a file and a directory"));
        }
        // The spelled path: each ancestor's spelling from its own entry.
        let spell = |p: &str, name: &str| {
            let mut out = String::new();
            for (i, _) in p.match_indices('/') {
                out.push_str(&dirs[&p[..i]]);
                out.push('/');
            }
            out.push_str(name);
            out
        };
        Ok(Decoded {
            files: files
                .iter()
                .map(|(p, (n, d))| (spell(p, n), d.clone()))
                .collect(),
            dirs: dirs.iter().map(|(p, n)| spell(p, n)).collect(),
            case_insensitive: ci,
            block_sizes,
        })
    }

    /// §4.4 `lower_bound`: binary search over restart keys (read in place, shared = 0),
    /// then a scan of at most 16 keys. Returns (index, key found exactly).
    fn lower_bound(t: &[u8], key: &[u8]) -> R<(usize, bool)> {
        let Layout {
            n,
            restarts: rst,
            keys,
            ..
        } = layout(t)?;
        let r = n.div_ceil(16);
        let restart_key = |j: usize| -> R<&[u8]> {
            let mut pos = u32le(rst, 4 * j)? as usize;
            if varint(keys, &mut pos)? != 0 {
                return Err("restart key with shared != 0".into());
            }
            let len = varint(keys, &mut pos)?;
            slice(keys, pos, len)
        };
        let (mut lo, mut hi) = (0, r);
        while lo < hi {
            let mid = (lo + hi) / 2;
            if restart_key(mid)? < key {
                lo = mid + 1;
            } else {
                hi = mid;
            }
        }
        // The first key >= `key` is in the run before restart `lo`, or is restart `lo`.
        let all = table(t)?; // decoding the run needs the preceding keys anyway
        let start = lo.saturating_sub(1) * 16;
        for (i, (k, _)) in all.iter().enumerate().skip(start).take(32) {
            if k.as_slice() >= key {
                return Ok((i, k == key));
            }
        }
        Ok((n, false))
    }

    /// §5 exact search: root floor → block (CRC-checked) → exact match.
    /// §6.4 search (with the flag): the §5 global `lower_bound`, accepting the key that
    /// starts with `q`; root key `j` is checked first, so one block is read.
    fn find(a: &[u8], q: &[u8]) -> R<Option<Extent>> {
        let (_, root_ext, ci) = header(a)?;
        let root_bytes = checked(a, root_ext, "root")?;
        let root = table(root_bytes)?;
        let (j, exact) = lower_bound(root_bytes, q)?;
        let in_block = |b: usize| -> R<Option<Extent>> {
            let block = checked(a, root[b].1, "block")?;
            let (i, exact) = lower_bound(block, q)?;
            let entries = table(block)?;
            Ok(match entries.get(i) {
                Some((k, e)) if exact || (ci && k.starts_with(q)) => Some(*e),
                _ => None,
            })
        };
        if exact || (ci && root.get(j).is_some_and(|(k, _)| k.starts_with(q))) {
            return in_block(j);
        }
        match j.checked_sub(1) {
            Some(b) => in_block(b),
            None => Ok(None),
        }
    }

    /// The search key for `path` (§6.2; with the flag §6.4: from `fold(path)`, + FE).
    fn query(a: &[u8], path: &str) -> R<Vec<u8>> {
        let (_, _, ci) = header(a)?;
        let p = if ci {
            fold(path.as_bytes())
        } else {
            path.as_bytes().to_vec()
        };
        let at = p.iter().rposition(|&b| b == b'/').map_or(0, |i| i + 1);
        let mut q = [&p[..at], &[0x00], &p[at..]].concat();
        if ci {
            q.push(0xFE);
        }
        Ok(q)
    }

    /// File `path`'s bytes (CRC-checked).
    pub fn get(a: &[u8], path: &str) -> R<Option<Vec<u8>>> {
        match find(a, &query(a, path)?)? {
            Some(e) => Ok(Some(checked(a, e, "file")?.to_vec())),
            None => Ok(None),
        }
    }

    /// Children of `dir` (§6.2): the keys with prefix `dir/` + 00, then `dir/` + FF
    /// (`dir` folded with the flag), each enumerated from the §5 global `lower_bound`.
    /// Names per §6.4: after 0xFE if not empty, else before it. Returns (name, is_dir).
    pub fn list(a: &[u8], dir: &str) -> R<Vec<(String, bool)>> {
        let (_, root_ext, ci) = header(a)?;
        let root_bytes = checked(a, root_ext, "root")?;
        let root = table(root_bytes)?;
        let d = if ci {
            fold(dir.as_bytes())
        } else {
            dir.as_bytes().to_vec()
        };
        let mut out = Vec::new();
        for kind in [0x00u8, 0xFF] {
            let mut prefix = d.clone();
            if !prefix.is_empty() {
                prefix.push(b'/');
            }
            prefix.push(kind);
            let (j, _) = lower_bound(root_bytes, &prefix)?;
            'blocks: for (_, be) in root.iter().skip(j.saturating_sub(1)) {
                for (key, _) in table(checked(a, *be, "block")?)? {
                    if key < prefix {
                        continue;
                    }
                    let Some(rest) = key.strip_prefix(prefix.as_slice()) else {
                        break 'blocks;
                    };
                    let name = match rest.iter().position(|&b| b == 0xFE) {
                        Some(i) if i + 1 < rest.len() => &rest[i + 1..],
                        Some(i) => &rest[..i],
                        None => rest,
                    };
                    let name = String::from_utf8(name.to_vec()).map_err(|e| e.to_string())?;
                    out.push((name, kind == 0xFF));
                }
            }
        }
        Ok(out)
    }
}
