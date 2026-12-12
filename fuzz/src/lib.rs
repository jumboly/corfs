//! Helpers shared by the fuzz targets. Kept deliberately small: each target is a
//! few lines on top of these.

use corfs::remote::{RangeSource, RemoteArchive};
use corfs::{DirEntry, Found, ListKinds, Metadata};
use std::ops::ControlFlow;
use corfs_core::{Extent, HEADER_LEN, MAX_BLOCK_LEN, Table, TableBuilder, crc32c};
use std::ops::Range;

/// Runs every table operation on `bytes` (must never panic) and, when `validate`
/// accepts it, checks the documented properties: the cursor yields exactly `len()`
/// strictly increasing keys, lookups agree with that sequence, and re-encoding the
/// sequence reproduces `bytes` (spec §4.3 makes the encoding canonical).
pub fn check_table(bytes: &[u8]) {
    let Ok(t) = Table::parse(bytes) else { return };
    let n = t.len();
    let valid = t.validate().is_ok();

    // Probe keys: decoded keys near a few start points plus raw slices of the key region,
    // so that the fuzzer can steer lookups through the input itself.
    let mut probes: Vec<Vec<u8>> = vec![vec![], vec![0], vec![0xff; 3], b"a/".to_vec()];
    for start in [0, 1, 15, 16, 17, n / 2, n.saturating_sub(1), n, n + 1] {
        let Ok(mut c) = t.cursor(start) else { continue };
        for _ in 0..40 {
            match c.next() {
                Ok(Some((k, _))) => probes.push(k.to_vec()),
                _ => break,
            }
        }
    }
    let tail = bytes.len().saturating_sub(64);
    probes.push(bytes.get(tail..).unwrap_or_default().to_vec());
    for p in probes.clone() {
        let mut hi = p.clone();
        hi.push(0);
        probes.push(hi);
        if let Some((_, lo)) = p.split_last() {
            probes.push(lo.to_vec());
        }
    }
    for p in &probes {
        if let Ok(i) = t.lower_bound(p) {
            assert!(i <= n, "lower_bound out of range");
        }
        if let Ok(Some(i)) = t.floor(p) {
            assert!(i < n, "floor out of range");
        }
        let _ = t.get(p);
    }
    for i in [0, n.saturating_sub(1), n, usize::MAX / 20, usize::MAX] {
        let _ = t.extent(i);
    }
    if !valid {
        return;
    }

    let mut keys: Vec<Vec<u8>> = Vec::with_capacity(n);
    let mut exts: Vec<Extent> = Vec::with_capacity(n);
    let mut c = t.cursor(0).expect("cursor(0) on a validated table");
    while let Some((k, e)) = c.next().expect("cursor on a validated table") {
        assert!(keys.len() < n, "cursor yields more than len() entries");
        keys.push(k.to_vec());
        exts.push(e);
    }
    assert_eq!(keys.len(), n, "cursor yields fewer than len() entries");
    assert!(keys.windows(2).all(|w| w[0] < w[1]), "keys not increasing");
    let mut b = TableBuilder::new();
    for (k, e) in keys.iter().zip(&exts) {
        b.push(k, *e)
            .expect("builder rejects keys accepted by validate");
    }
    assert_eq!(b.finish(), bytes, "validated table is not canonical");
    check_model(&t, &keys, &exts, &probes);
}

/// Compares lookups with a sorted-vector model of the table's contents.
pub fn check_model(t: &Table, keys: &[Vec<u8>], exts: &[Extent], probes: &[Vec<u8>]) {
    let n = keys.len();
    assert_eq!(t.len(), n);
    for (i, k) in keys.iter().enumerate() {
        assert_eq!(t.get(k).unwrap(), Some(exts[i]), "get");
        assert_eq!(t.lower_bound(k).unwrap(), i, "lower_bound of a key");
        assert_eq!(t.floor(k).unwrap(), Some(i), "floor of a key");
        assert_eq!(t.extent(i).unwrap(), exts[i]);
    }
    for p in probes {
        let lb = keys.partition_point(|k| k < p);
        assert_eq!(t.lower_bound(p).unwrap(), lb, "lower_bound {p:?}");
        let fl = keys.partition_point(|k| k <= p).checked_sub(1);
        assert_eq!(t.floor(p).unwrap(), fl, "floor {p:?}");
        let found = keys.get(lb).filter(|k| *k == p).map(|_| exts[lb]);
        assert_eq!(t.get(p).unwrap(), found, "get {p:?}");
    }
    for start in [0, 1, 16, 17, n / 2, n] {
        let mut c = t.cursor(start).unwrap();
        let mut i = start;
        while let Some((k, e)) = c.next().unwrap() {
            assert_eq!((k, e), (keys[i].as_slice(), exts[i]), "cursor({start})");
            i += 1;
        }
        assert_eq!(i, n.max(start));
    }
    assert!(t.extent(n).is_err());
}

/// Turns arbitrary bytes into a table that passes `Table::parse`: the first byte picks
/// the entry count (shrunk until it fits) and the rest is the body, so that fuzzing
/// spends its time in the decoder rather than in the length equation.
pub fn fit_table(raw: &[u8]) -> Vec<u8> {
    let Some((&sel, body)) = raw.split_first() else {
        return vec![0; 8];
    };
    let fixed = |n: usize| 20 * n + 4 * n.div_ceil(16);
    let mut n = usize::from(sel);
    while fixed(n) > body.len() {
        n -= 1;
    }
    let k = body.len() - fixed(n);
    let mut out = Vec::with_capacity(8 + body.len());
    out.extend_from_slice(&(n as u32).to_le_bytes());
    out.extend_from_slice(&(k as u32).to_le_bytes());
    out.extend_from_slice(body);
    out
}

/// Inverse of [`fit_table`] for seeds; `None` if the entry count does not fit a byte.
pub fn unfit_table(table: &[u8]) -> Option<Vec<u8>> {
    let n = u8::try_from(u32::from_le_bytes(table.get(..4)?.try_into().ok()?)).ok()?;
    let mut out = vec![n];
    out.extend_from_slice(table.get(8..)?);
    Some(out)
}

/// In-memory range source; out-of-range requests fail like a 416 would.
pub struct MemSource(pub Vec<u8>);

impl RangeSource for MemSource {
    fn read_range(&self, offset: u64, len: u64) -> corfs::Result<Vec<u8>> {
        let r = byte_range(offset, len, self.0.len() as u64)
            .ok_or_else(|| corfs::Error::Remote("range out of bounds".into()))?;
        Ok(self.0[r].to_vec())
    }

    fn read_prefix(&self, max_len: u64) -> corfs::Result<Vec<u8>> {
        let n = usize::try_from(max_len).map_or(self.0.len(), |m| m.min(self.0.len()));
        Ok(self.0[..n].to_vec())
    }
}

fn byte_range(offset: u64, len: u64, total: u64) -> Option<Range<usize>> {
    let end = offset.checked_add(len).filter(|&e| e <= total)?;
    Some(usize::try_from(offset).ok()?..usize::try_from(end).ok()?)
}

fn u64_at(a: &[u8], at: usize) -> Option<u64> {
    Some(u64::from_le_bytes(
        a.get(at..at.checked_add(8)?)?.try_into().ok()?,
    ))
}

fn u32_at(a: &[u8], at: usize) -> Option<u32> {
    Some(u32::from_le_bytes(
        a.get(at..at.checked_add(4)?)?.try_into().ok()?,
    ))
}

fn put_crc(a: &mut [u8], at: usize, crc: u32) {
    if let Some(dst) = a.get_mut(at..at + 4) {
        dst.copy_from_slice(&crc.to_le_bytes());
    }
}

/// Reads the extent stored at `at` and returns its byte range if it lies inside `a`
/// and is small enough to be an index block.
fn extent_range(a: &[u8], at: usize) -> Option<Range<usize>> {
    let (off, len) = (u64_at(a, at)?, u64_at(a, at + 8)?);
    byte_range(off, len, a.len() as u64).filter(|_| len <= MAX_BLOCK_LEN)
}

/// Re-seals a mutated archive bottom-up (file CRCs in blocks → block CRCs in the
/// root → root CRC and length in the header → header CRC) so that mutations reach
/// the table parsers instead of dying at a checksum comparison. Best effort:
/// overlapping extents can still leave a mismatch, which is fine. `toggle_ci` flips
/// the case-insensitive header flag (spec §6.4) so both lookup modes are reached.
pub fn fix_crcs(a: &mut [u8], toggle_ci: bool) {
    if a.len() < HEADER_LEN {
        return;
    }
    if toggle_ci {
        a[12] ^= 1;
    }
    let len = a.len() as u64;
    a[16..24].copy_from_slice(&len.to_le_bytes());
    if let Some(root) = extent_range(a, 32) {
        let blocks = u32_at(a, root.start).unwrap_or(0).min(64) as usize;
        for i in 0..blocks {
            let e_at = root.start + 8 + 20 * i;
            if e_at + 20 > root.end {
                break;
            }
            let Some(block) = extent_range(a, e_at) else {
                continue;
            };
            let files = u32_at(a, block.start).unwrap_or(0).min(256) as usize;
            for j in 0..files {
                let f_at = block.start + 8 + 20 * j;
                if f_at + 20 > block.end {
                    break;
                }
                if let Some(f) = extent_range(a, f_at) {
                    let crc = crc32c(&a[f]);
                    put_crc(a, f_at + 16, crc);
                }
            }
            let crc = crc32c(&a[block]);
            put_crc(a, e_at + 16, crc);
        }
        let crc = crc32c(&a[root]);
        put_crc(a, 48, crc);
    }
    let crc = crc32c(&a[..60]);
    put_crc(a, 60, crc);
}

/// The read API common to the local and remote readers, so one crawl drives both.
pub trait Reader {
    fn read_dir(&self, dir: &str) -> Option<Vec<DirEntry>>;
    fn by_kind(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
    ) -> Option<Vec<DirEntry>>;
    fn lookup(&self, path: &str) -> corfs::Result<Option<Found>>;
    fn metadata(&self, path: &str) -> corfs::Result<Option<Metadata>>;
    /// `get`, `metadata`, `lookup`, `open_file` and partial reads of one path.
    fn touch(&self, path: &str);
}

/// Collects a listing (`for_each_dir_entry_by_kind` of either reader).
fn listing(
    f: impl FnOnce(&mut dyn FnMut(&str, Metadata) -> ControlFlow<()>) -> corfs::Result<ControlFlow<()>>,
) -> Option<Vec<DirEntry>> {
    let mut out = Vec::new();
    let flow = f(&mut |name, kind| {
        out.push(DirEntry {
            name: name.to_owned(),
            kind,
        });
        ControlFlow::Continue(())
    })
    .ok()?;
    assert!(flow.is_continue());
    Some(out)
}

/// `lookup` finds what `metadata` finds, of the same kind and size, whenever both
/// succeed (in a case-insensitive archive `lookup` also reads the ancestors' entries,
/// which may fail on their own).
fn check_lookup(r: &impl Reader, path: &str) {
    let (Ok(found), Ok(meta)) = (r.lookup(path), r.metadata(path)) else {
        return;
    };
    match (found, meta) {
        (None, None) | (Some(Found::Dir { .. }), Some(Metadata::Dir)) => {}
        (Some(Found::File { extent, .. }), Some(Metadata::File { len })) => {
            assert_eq!(extent.length, len, "{path}")
        }
        (f, m) => panic!("{path}: lookup {f:?}, metadata {m:?}"),
    }
}

/// Listing by kind is the full listing filtered whenever the listings succeed: the
/// same scans of the same blocks. Resuming is only exercised here (on an index that is
/// out of order its answers are unspecified); the `verify` target checks it on archives
/// that pass `verify`.
pub fn check_by_kind(r: &impl Reader, dir: &str, all: &[DirEntry], after: &str) {
    let is_dir = |e: &&DirEntry| e.kind == Metadata::Dir;
    if let Some(files) = r.by_kind(dir, ListKinds::Files, None) {
        let want: Vec<DirEntry> = all.iter().filter(|e| !is_dir(e)).cloned().collect();
        assert_eq!(files, want, "files of {dir}");
    }
    if let Some(dirs) = r.by_kind(dir, ListKinds::Dirs, None) {
        let want: Vec<DirEntry> = all.iter().filter(is_dir).cloned().collect();
        assert_eq!(dirs, want, "subdirectories of {dir}");
    }
    if let Some(first) = all.first() {
        let _ = r.by_kind(dir, ListKinds::All, Some((&first.name, first.kind)));
    }
    for kinds in [ListKinds::Files, ListKinds::Dirs] {
        for kind in [Metadata::Dir, Metadata::File { len: 0 }] {
            let _ = r.by_kind(dir, kinds, Some((after, kind)));
        }
    }
}

impl Reader for RemoteArchive {
    fn read_dir(&self, dir: &str) -> Option<Vec<DirEntry>> {
        RemoteArchive::read_dir(self, dir).ok()
    }

    fn by_kind(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
    ) -> Option<Vec<DirEntry>> {
        listing(|f| self.for_each_dir_entry_by_kind(dir, kinds, after, f))
    }

    fn lookup(&self, path: &str) -> corfs::Result<Option<Found>> {
        RemoteArchive::lookup(self, path)
    }

    fn metadata(&self, path: &str) -> corfs::Result<Option<Metadata>> {
        RemoteArchive::metadata(self, path)
    }

    fn touch(&self, path: &str) {
        let _ = self.get(path);
        check_lookup(self, path);
        if let Ok(Some(f)) = self.open_file(path) {
            let mut buf = [0u8; 64];
            for at in [0, f.len() / 2, f.len().saturating_sub(1), u64::MAX] {
                if let Ok(k) = f.read_at(at, &mut buf) {
                    assert!(k <= buf.len());
                }
            }
        }
    }
}

/// Lists the root, then breadth-first into subdirectories, touching every file seen,
/// within a fixed budget so that a huge listing cannot make one input slow.
pub fn crawl(r: &impl Reader, extra: &[&str]) {
    for p in ["", "a", "a/b", "dir", "dir/sub/file.txt", "0", "\u{7f}"]
        .iter()
        .chain(extra)
    {
        r.touch(p);
    }
    let after = extra.first().copied().unwrap_or("a");
    let mut queue = vec![String::new()];
    let mut budget = 64usize;
    while let Some(dir) = queue.pop() {
        let Some(list) = r.read_dir(&dir) else {
            continue;
        };
        check_by_kind(r, &dir, &list, after);
        for e in list {
            let Some(b) = budget.checked_sub(1) else {
                return;
            };
            budget = b;
            let path = if dir.is_empty() {
                e.name
            } else {
                format!("{dir}/{}", e.name)
            };
            match e.kind {
                Metadata::Dir => queue.push(path),
                Metadata::File { .. } => r.touch(&path),
            }
        }
    }
}

/// Short lossy path made from the input, so the fuzzer can aim lookups.
pub fn input_path(data: &[u8]) -> String {
    let tail = data.len().saturating_sub(24);
    String::from_utf8_lossy(&data[tail..]).into_owned()
}

impl Reader for corfs::Archive {
    fn read_dir(&self, dir: &str) -> Option<Vec<DirEntry>> {
        corfs::Archive::read_dir(self, dir).ok()
    }

    fn by_kind(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
    ) -> Option<Vec<DirEntry>> {
        listing(|f| self.for_each_dir_entry_by_kind(dir, kinds, after, f))
    }

    fn lookup(&self, path: &str) -> corfs::Result<Option<Found>> {
        corfs::Archive::lookup(self, path)
    }

    fn metadata(&self, path: &str) -> corfs::Result<Option<Metadata>> {
        corfs::Archive::metadata(self, path)
    }

    fn touch(&self, path: &str) {
        use std::io::{Read, Seek, SeekFrom};
        let _ = self.get(path);
        check_lookup(self, path);
        if let Ok(Some(mut f)) = self.open_file(path) {
            let mut buf = [0u8; 64];
            let _ = f.read(&mut buf);
            let _ = f.seek(SeekFrom::End(-1)).and_then(|_| f.read(&mut buf));
            let _ = f
                .seek(SeekFrom::Start(u64::MAX))
                .and_then(|_| f.read(&mut buf));
        }
    }
}
