//! Golden archive: pins the version-1 byte format and shows that `spec/format.md`
//! alone is enough to write a reader.
//!
//! The fixture `tests/fixtures/v1.corfs` is `golden_model()` written by `ArchiveWriter`
//! with `GOLDEN_OPTS`. Regenerate it only for an intentional format change (and update
//! the spec first):
//!
//! ```text
//! cargo test -p corfs --test golden -- --ignored regenerate_golden_fixture
//! ```

use corfs::{Archive, ArchiveWriter, Dedup, Metadata, WriteOptions};
use std::collections::BTreeMap;
use std::fs;
use std::path::{Path, PathBuf};

type Model = BTreeMap<String, Vec<u8>>;

/// Small enough that 45 entries need three index blocks, large enough that one block
/// holds more than 16 entries (so a second restart point is exercised).
const GOLDEN_OPTS: WriteOptions = WriteOptions {
    dedup: Dedup::Archive,
    block_size: 500,
};

/// The documented input set: an empty file, a Japanese path, nested directories, two
/// files with identical content (deduplicated into one extent) and enough short
/// entries for several index blocks.
fn golden_model() -> Model {
    let mut m = Model::new();
    m.insert("empty".into(), vec![]);
    m.insert(
        "日本語/ファイル.txt".into(),
        "こんにちは\n".as_bytes().to_vec(),
    );
    m.insert("a/b/c/deep.txt".into(), b"deep\n".to_vec());
    m.insert("dup/one".into(), b"identical content\n".to_vec());
    m.insert("dup/two".into(), b"identical content\n".to_vec());
    for i in 0..40 {
        m.insert(format!("n/{i:02}"), format!("file {i}\n").into_bytes());
    }
    m
}

fn fixture_path() -> PathBuf {
    Path::new(env!("CARGO_MANIFEST_DIR")).join("tests/fixtures/v1.corfs")
}

fn fixture() -> Vec<u8> {
    fs::read(fixture_path()).unwrap_or_else(|e| {
        panic!(
            "{}: {e}; regenerate with `cargo test -p corfs --test golden -- --ignored regenerate_golden_fixture`",
            fixture_path().display()
        )
    })
}

fn write_golden(dst: &Path) {
    let mut w = ArchiveWriter::create(dst, GOLDEN_OPTS).unwrap();
    for (p, d) in golden_model() {
        w.add(&p, &mut d.as_slice()).unwrap();
    }
    w.finish().unwrap();
}

#[test]
#[ignore = "writes tests/fixtures/v1.corfs; run only after an intentional format change"]
fn regenerate_golden_fixture() {
    let p = fixture_path();
    fs::create_dir_all(p.parent().unwrap()).unwrap();
    // The writer refuses to clobber, which is what we want everywhere else.
    let _ = fs::remove_file(&p);
    write_golden(&p);
    let len = fs::metadata(&p).unwrap().len();
    assert!(len < 4096, "fixture grew to {len} bytes");
}

#[test]
fn writer_reproduces_fixture_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("v1.corfs");
    write_golden(&dst);
    let now = fs::read(&dst).unwrap();
    let pinned = fixture();
    // A byte diff is useless in a panic message; report where it starts.
    let first_diff = now.iter().zip(&pinned).position(|(a, b)| a != b);
    assert!(
        now == pinned,
        "writer output differs from the fixture (len {} vs {}, first difference at {first_diff:?}); \
         either the format changed (update spec + regenerate) or the writer lost determinism",
        now.len(),
        pinned.len()
    );
}

#[test]
fn fixture_reads_back_through_the_library() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("v1.corfs");
    fs::write(&path, fixture()).unwrap();
    let a = Archive::open(&path).unwrap();
    a.verify().unwrap();
    let model = golden_model();
    assert_eq!(a.file_count(), model.len() as u64);
    assert!(a.block_count() >= 3, "{} blocks", a.block_count());

    let mut seen = Model::new();
    let mut extents = BTreeMap::new();
    let mut e = a.entries();
    while let Some((p, d, ext)) = e.next().unwrap() {
        seen.insert(p.to_owned(), d.to_vec());
        extents.insert(p.to_owned(), ext);
    }
    assert_eq!(seen, model);
    for (p, d) in &model {
        assert_eq!(a.get(p).unwrap(), Some(d.as_slice()), "{p}");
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
    assert_eq!(a.metadata("a/b").unwrap(), Some(Metadata::Dir));
    let names: Vec<String> = a
        .read_dir("")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["a", "dup", "empty", "n", "日本語"]);
}

/// Reads the fixture with `spec::read_all`, a decoder written from `spec/format.md`
/// alone (no `corfs`/`corfs-core`), and checks it against the model.
#[test]
fn independent_decoder_reads_fixture() {
    let bytes = fixture();
    let archive = spec::read_all(&bytes).unwrap_or_else(|e| panic!("spec reader: {e}"));
    assert_eq!(archive.files, golden_model());
    // The fixture must exercise what it claims to.
    assert!(archive.block_sizes.len() >= 3, "{:?}", archive.block_sizes);
    assert!(
        archive.block_sizes.iter().any(|&n| n > 16),
        "no block with a second restart point: {:?}",
        archive.block_sizes
    );
    // §4.4/§5 lookup (restart binary search + linear scan) for every path and some misses.
    for (p, d) in golden_model() {
        assert_eq!(
            spec::lookup(&bytes, p.as_bytes()).unwrap().as_deref(),
            Some(d.as_slice()),
            "{p}"
        );
    }
    for miss in [
        "", "0", "a", "a/b", "dup/", "dup/on", "dup/one0", "n/40", "zzz", "\u{FFFF}",
    ] {
        assert_eq!(
            spec::lookup(&bytes, miss.as_bytes()).unwrap(),
            None,
            "{miss}"
        );
    }
    // The decoder is not vacuous: every byte is covered by some check, so any flip fails.
    for i in 0..bytes.len() {
        let mut bad = bytes.clone();
        bad[i] ^= 0x10;
        assert!(spec::read_all(&bad).is_err(), "flip at {i} accepted");
    }
    // The CRC implementation itself, against the RFC 3720 check value.
    assert_eq!(spec::crc32c(b"123456789"), 0xE306_9283);
    assert_eq!(spec::crc32c(b""), 0);
}

/// An independent reader of `spec/format.md` version 1. Plain byte slicing, its own
/// CRC-32C, its own varint and front-coding decoder; every rule the spec states for a
/// reader (and for `verify`) is checked. Section numbers refer to the spec.
mod spec {
    use std::collections::BTreeMap;

    type R<T> = Result<T, String>;

    pub struct Decoded {
        pub files: BTreeMap<String, Vec<u8>>,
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

    /// §3. Returns (file_count, root extent).
    fn header(a: &[u8]) -> R<(u64, Extent)> {
        let h = slice(a, 0, 64).map_err(|_| "shorter than the 64-byte header".to_string())?;
        if h[..8] != [0x89, b'C', b'O', b'R', b'F', b'S', 0x0D, 0x0A] {
            return Err("bad magic".into());
        }
        if crc32c(&h[..60]) != u32le(h, 60)? {
            return Err("header CRC mismatch".into());
        }
        let version = u32le(h, 8)?;
        if version != 1 {
            return Err(format!("unsupported version {version}"));
        }
        if u32le(h, 12)? != 0 || h[52..60].iter().any(|&x| x != 0) {
            return Err("non-zero padding".into());
        }
        if u64le(h, 16)? != a.len() as u64 {
            return Err("archive_length does not match the real length".into());
        }
        let root = extent(h, 32)?;
        bytes_of(a, root, "root")?;
        Ok((u64le(h, 24)?, root))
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

    /// §6 rules for one path.
    fn path_ok(p: &[u8]) -> R<String> {
        let s = std::str::from_utf8(p).map_err(|_| "path is not UTF-8".to_string())?;
        let bad = !(1..=4096).contains(&p.len())
            || s.starts_with('/')
            || s.ends_with('/')
            || s.contains('\0')
            || s.split('/').any(|c| c.is_empty() || c == "." || c == "..");
        if bad {
            return Err(format!("invalid path {s:?}"));
        }
        Ok(s.to_owned())
    }

    /// Walks header → root → every index block → every file (§3, §4, §5, §6).
    pub fn read_all(a: &[u8]) -> R<Decoded> {
        let (file_count, root_ext) = header(a)?;
        let root = table(checked(a, root_ext, "root")?)?;
        let mut files = BTreeMap::new();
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
            for (key, fe) in entries {
                if last.as_ref().is_some_and(|l| key <= *l) {
                    return Err("keys not increasing across blocks".into());
                }
                let p = path_ok(&key)?;
                let data = checked(a, fe, &p)?.to_vec();
                files.insert(p, data);
                last = Some(key);
            }
        }
        if files.len() as u64 != file_count {
            return Err("file_count mismatch".into());
        }
        // §6: no path is a directory prefix of another.
        for p in files.keys() {
            for (i, _) in p.match_indices('/') {
                if files.contains_key(&p[..i]) {
                    return Err(format!("{p} is beneath the file {}", &p[..i]));
                }
            }
        }
        Ok(Decoded { files, block_sizes })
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

    /// §5: root floor → block (CRC-checked) → exact match → file bytes (CRC-checked).
    pub fn lookup(a: &[u8], path: &[u8]) -> R<Option<Vec<u8>>> {
        let (_, root_ext) = header(a)?;
        let root = checked(a, root_ext, "root")?;
        let (i, exact) = lower_bound(root, path)?;
        let b = if exact {
            i
        } else if i == 0 {
            return Ok(None);
        } else {
            i - 1
        };
        let (_, be) = table(root)?[b].clone();
        let block = checked(a, be, "block")?;
        let (j, exact) = lower_bound(block, path)?;
        if !exact {
            return Ok(None);
        }
        let (_, fe) = table(block)?[j].clone();
        Ok(Some(checked(a, fe, "file")?.to_vec()))
    }
}
