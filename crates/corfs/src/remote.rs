//! Reading an archive through byte-range requests (e.g. HTTP Range), fetching only
//! the header, the root table, the index blocks a lookup needs, and file data.
//!
//! Unlike the local [`Archive`](crate::Archive), every index block is CRC-checked on
//! each fetch (spec §7), and [`RemoteArchive::get`] checks file data too: bytes cross a
//! network and possibly caches, so corruption is more likely than on a local disk.

#[cfg(feature = "http")]
mod http;

#[cfg(feature = "http")]
pub use http::HttpSource;

use crate::index::{self, Index};
use crate::{DirEntry, Error, Found, ListKinds, Metadata, Result};
use corfs_core::{Extent, Header, MAX_BLOCK_LEN, Table, crc32c};
use std::collections::HashMap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// The one abstraction: something that can return a byte range of an immutable object.
pub trait RangeSource: Send + Sync {
    /// Must return exactly `len` bytes starting at `offset`, or an error. Must never return more or fewer.
    fn read_range(&self, offset: u64, len: u64) -> Result<Vec<u8>>;

    /// Must return the first `min(max_len, object length)` bytes, never more than
    /// `max_len`; an object shorter than `max_len` is returned whole. Opening uses this
    /// so that one request yields the header and, usually, the root table (spec §2).
    fn read_prefix(&self, max_len: u64) -> Result<Vec<u8>>;

    /// The object's total length, if known (e.g. from an earlier response). Used to
    /// detect a truncated or replaced object at open (spec §3, check 5).
    fn total_len(&self) -> Option<u64> {
        None
    }
}

/// What `open` fetches first. The standard writer puts the root right after the header
/// when it fits its reservation, so roots up to about this size (archives up to a few
/// million entries with 64 KiB blocks) need no second request. A larger prefix would
/// spare the second request for bigger roots but costs transfer on every open.
const OPEN_PREFIX: u64 = 64 << 10;

/// Largest request [`RemoteArchive::get_many`] makes by merging files. It bounds the
/// temporary buffer that merged files share before they are sliced apart; a file
/// larger than this is still fetched whole, in a request of its own.
const MAX_MERGED_LEN: u64 = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteOptions {
    /// Upper bound on the bytes of index blocks kept in memory (LRU).
    pub block_cache_bytes: usize,
    /// Refuse archives whose root table is larger (the root stays in memory while open).
    pub max_root_bytes: u64,
    /// [`RemoteArchive::get_many`] fetches two files in one request when at most this
    /// many unneeded bytes lie between them, on the assumption that transferring them
    /// costs less than another round trip. Where that break-even lies depends on the
    /// network's latency and bandwidth; the default (64 KiB) is a guess that has not
    /// been validated by timing. 0 still merges files that are directly adjacent.
    pub merge_gap_bytes: u64,
}

impl Default for RemoteOptions {
    fn default() -> Self {
        RemoteOptions {
            block_cache_bytes: 64 << 20,
            max_root_bytes: 256 << 20,
            merge_gap_bytes: 64 << 10,
        }
    }
}

/// An archive read through a [`RangeSource`].
///
/// `Clone` is cheap (an `Arc`), and the value is `Send + Sync`. Only the header and
/// the root table are fetched at open (one request, at most two); index blocks are
/// fetched on demand and kept in a bounded LRU cache, so a lookup costs at most two
/// range requests.
#[derive(Clone)]
pub struct RemoteArchive {
    inner: Arc<Inner>,
}

struct Inner {
    source: Box<dyn RangeSource>,
    header: Header,
    root: Vec<u8>,
    cache: BlockCache,
    merge_gap: u64,
}

impl RemoteArchive {
    /// One request for the start of the object (header and, with the standard
    /// writer's front root, the root table), plus one more only for the part of the
    /// root that it did not cover. The root is CRC-checked against the header.
    pub fn open(source: impl RangeSource + 'static, opts: RemoteOptions) -> Result<RemoteArchive> {
        let source: Box<dyn RangeSource> = Box::new(source);
        let prefix = source.read_prefix(OPEN_PREFIX)?;
        let got = prefix.len() as u64;
        if got > OPEN_PREFIX {
            return Err(Error::Remote(format!(
                "range source returned {got} bytes for a prefix of at most {OPEN_PREFIX}"
            )));
        }
        let header = Header::parse(&prefix)?;
        // A short prefix is the whole object, which gives its length for free.
        let whole = (got < OPEN_PREFIX).then_some(got);
        if source
            .total_len()
            .or(whole)
            .is_some_and(|t| t != header.archive_length)
            || got > header.archive_length
        {
            return Err(corfs_core::Error::Corrupt(
                "archive length does not match the object size",
            )
            .into());
        }
        // Checked before fetching so that a corrupt or hostile header cannot make us
        // download and hold an arbitrarily large root.
        if header.root.length > opts.max_root_bytes {
            return Err(Error::Remote(format!(
                "root table is {} bytes, over the limit of {}",
                header.root.length, opts.max_root_bytes
            )));
        }
        let root = root_bytes(&*source, &prefix, &header)?;
        if crc32c(&root) != header.root.crc32c {
            return Err(Error::Corrupt {
                at: "root table".into(),
                cause: corfs_core::Error::ChecksumMismatch,
            });
        }
        Table::parse(&root)?;
        Ok(RemoteArchive {
            inner: Arc::new(Inner {
                source,
                header,
                root,
                cache: BlockCache::new(opts.block_cache_bytes),
                merge_gap: opts.merge_gap_bytes,
            }),
        })
    }

    pub fn header(&self) -> &Header {
        &self.inner.header
    }

    pub fn file_count(&self) -> u64 {
        self.inner.header.file_count
    }

    /// Number of index blocks (root table entries).
    pub fn block_count(&self) -> usize {
        self.root().map_or(0, |r| r.len())
    }

    /// As [`Archive::index_bytes`](crate::Archive::index_bytes): from the root, which is
    /// in memory, so no request is made.
    pub fn index_bytes(&self) -> u64 {
        index::index_bytes(self)
    }

    /// Whole file contents, CRC-checked against the index entry.
    pub fn get(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(e) = index::file(self, path)? else {
            return Ok(None);
        };
        // The range check against `archive_length` comes first, so a corrupt length
        // fails here instead of turning into a huge allocation.
        e.check_within(self.inner.header.archive_length)?;
        let data = read_exact(&*self.inner.source, e.offset, e.length)?;
        if crc32c(&data) != e.crc32c {
            return Err(Error::Corrupt {
                at: path.to_owned(),
                cause: corfs_core::Error::ChecksumMismatch,
            });
        }
        Ok(Some(data))
    }

    /// Whole contents of several files, in the order of `paths`; `None` where a path is
    /// not a file. The result is what [`get`](Self::get) would return for each path
    /// (same lookup, same range checks and per-file CRC check), but file data that lies
    /// close together in the archive is fetched in one request: see
    /// [`plan_ranges`] and [`RemoteOptions::merge_gap_bytes`]. A file shared by several
    /// paths (deduplicated, or a path given twice) is fetched once.
    ///
    /// Index blocks are looked up first, path by path, as `get` does. Then the planned
    /// requests are made one after another. Any failed request or CRC mismatch fails
    /// the whole call; no partial results are returned.
    ///
    /// Peak memory is the results plus one merged request buffer, which is at most
    /// 16 MiB, or the size of a single file (or overlapping files) larger than that.
    pub fn get_many(&self, paths: &[&str]) -> Result<Vec<Option<Vec<u8>>>> {
        let alen = self.inner.header.archive_length;
        let mut out = Vec::with_capacity(paths.len());
        // (position in `paths`, extent) of every file found.
        let mut found: Vec<(usize, Extent)> = Vec::new();
        for (i, path) in paths.iter().enumerate() {
            let Some(e) = index::file(self, path)? else {
                out.push(None);
                continue;
            };
            // Before any request, as in `get`: a corrupt length must fail here rather
            // than become a huge allocation.
            e.check_within(alen)?;
            out.push(Some(Vec::new()));
            found.push((i, e));
        }
        let check = |i: usize, e: &Extent, data: &[u8]| {
            if crc32c(data) == e.crc32c {
                return Ok(());
            }
            Err(Error::Corrupt {
                at: paths.get(i).copied().unwrap_or_default().to_owned(),
                cause: corfs_core::Error::ChecksumMismatch,
            })
        };
        // Empty files are in no planned request but are checked like `get` checks them.
        for (i, e) in found.iter().filter(|(_, e)| e.length == 0) {
            check(*i, e, &[])?;
        }
        let extents: Vec<Extent> = found.iter().map(|(_, e)| *e).collect();
        for r in plan_ranges(&extents, self.inner.merge_gap, MAX_MERGED_LEN)? {
            let mut buf = read_exact(&*self.inner.source, r.offset, r.len)?;
            let single = r.members.len() == 1;
            for &m in &r.members {
                let &(i, e) = found.get(m).ok_or(corfs_core::Error::Truncated)?;
                let data = slice_member(&buf, r.offset, &e)?;
                check(i, &e, data)?;
                let data = if single {
                    // The request is exactly this file: hand over the buffer instead
                    // of copying it, so a large file is not held twice.
                    std::mem::take(&mut buf)
                } else {
                    data.to_vec()
                };
                if let Some(slot) = out.get_mut(i) {
                    *slot = Some(data);
                }
            }
        }
        Ok(out)
    }

    /// `""` is the root directory. A file costs at most one block fetch (shared with a
    /// following `get`/`open_file`), a directory at most two.
    pub fn metadata(&self, path: &str) -> Result<Option<Metadata>> {
        index::metadata(self, path)
    }

    /// As [`Archive::lookup`](crate::Archive::lookup). A file in a case-sensitive
    /// archive costs at most one block fetch, as [`get`](Self::get) (and shares it with a
    /// following `get`); in a case-insensitive archive each ancestor directory adds a
    /// lookup of its own, so up to one block fetch per path component (fewer when blocks
    /// are shared or cached).
    pub fn lookup(&self, path: &str) -> Result<Option<Found>> {
        index::lookup(self, path)
    }

    /// Immediate children of `dir`: its files, then its subdirectories, each group in
    /// key order (spec §6.2; not a mixed name order, and in a case-insensitive archive
    /// `ab` comes before `a`). Names are as spelled in the archive.
    /// A missing directory lists nothing. Fetches only the blocks holding the listing.
    pub fn read_dir(&self, dir: &str) -> Result<Vec<DirEntry>> {
        index::read_dir(self, dir)
    }

    /// As [`Archive::for_each_dir_entry`](crate::Archive::for_each_dir_entry).
    pub fn for_each_dir_entry<B>(
        &self,
        dir: &str,
        after: Option<(&str, Metadata)>,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        index::for_each_dir_entry(self, dir, after, f)
    }

    /// As [`Archive::for_each_dir_entry_by_kind`](crate::Archive::for_each_dir_entry_by_kind):
    /// fetches only the blocks holding the range of the kinds asked for.
    pub fn for_each_dir_entry_by_kind<B>(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        index::for_each_dir_entry_by_kind(self, dir, kinds, after, f)
    }

    pub fn open_file(&self, path: &str) -> Result<Option<RemoteFile>> {
        let Some(e) = index::file(self, path)? else {
            return Ok(None);
        };
        e.check_within(self.inner.header.archive_length)?;
        Ok(Some(RemoteFile {
            archive: self.clone(),
            start: e.offset,
            len: e.length,
            pos: 0,
        }))
    }

    fn root(&self) -> Result<Table<'_>> {
        Ok(Table::parse(&self.inner.root)?)
    }

    /// Index block `i`, from the cache or fetched and fully checked (spec §7: remote
    /// readers check every block they fetch).
    fn fetch_block(&self, i: usize) -> Result<Arc<[u8]>> {
        let e = self.root()?.extent(i)?;
        self.inner.cache.get_or_load(i, || {
            let at = || format!("index block {i}");
            let corrupt = |cause| Error::Corrupt { at: at(), cause };
            if e.length > MAX_BLOCK_LEN {
                return Err(corrupt(corfs_core::Error::Corrupt(
                    "index block larger than 16 MiB",
                )));
            }
            e.check_within(self.inner.header.archive_length)
                .map_err(corrupt)?;
            let bytes = read_exact(&*self.inner.source, e.offset, e.length)?;
            if crc32c(&bytes) != e.crc32c {
                return Err(corrupt(corfs_core::Error::ChecksumMismatch));
            }
            Table::parse(&bytes).map_err(corrupt)?;
            Ok(Arc::from(bytes))
        })
    }
}

impl Index for RemoteArchive {
    type Block<'a> = Arc<[u8]>;

    fn header(&self) -> &Header {
        &self.inner.header
    }

    fn root(&self) -> Result<Table<'_>> {
        RemoteArchive::root(self)
    }

    fn block(&self, i: usize) -> Result<Arc<[u8]>> {
        self.fetch_block(i)
    }
}

/// One request planned by [`plan_ranges`]: `len` bytes at `offset`, holding every
/// extent listed in `members` (indices into the planner's input) entirely.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PlannedRange {
    pub offset: u64,
    pub len: u64,
    pub members: Vec<usize>,
}

/// Plans the requests that fetch `extents` (pure: no I/O), merging nearby ones so
/// that several files cost one round trip.
///
/// - The result is sorted by offset and the ranges are disjoint; each non-empty
///   extent is a member of exactly one range, which contains it whole (a file is never
///   split across requests). Empty extents need no bytes and are in no range.
/// - Identical and overlapping extents always share a range, so no byte is requested
///   twice.
/// - Neighbouring ranges merge when at most `max_gap` unneeded bytes lie between them
///   and the merged range stays within `max_len`. Only an extent (or a group of
///   overlapping extents) that is itself longer than `max_len` yields a longer range.
///
/// Fails only if an extent's end overflows `u64` (possible only with a corrupt index).
pub fn plan_ranges(extents: &[Extent], max_gap: u64, max_len: u64) -> Result<Vec<PlannedRange>> {
    let mut order = Vec::with_capacity(extents.len());
    for (i, e) in extents.iter().enumerate() {
        if e.length > 0 {
            let end = e
                .end()
                .ok_or(corfs_core::Error::Corrupt("extent overflows"))?;
            order.push((e.offset, end, i));
        }
    }
    order.sort_unstable();
    // First the groups of overlapping extents, which must not be split; then greedy
    // merging of neighbouring groups, which is where `max_gap` and `max_len` apply.
    let mut groups: Vec<(u64, u64, Vec<usize>)> = Vec::new();
    for (start, end, i) in order {
        match groups.last_mut() {
            Some((_, e, members)) if start < *e => {
                *e = (*e).max(end);
                members.push(i);
            }
            _ => groups.push((start, end, vec![i])),
        }
    }
    let mut out: Vec<PlannedRange> = Vec::new();
    for (start, end, mut members) in groups {
        if let Some(r) = out.last_mut() {
            // Groups are sorted and disjoint, so `start >= r.offset + r.len` and
            // `end > r.offset`: neither subtraction underflows, and the sum cannot
            // overflow because it is the end of an earlier extent.
            let gap = start - (r.offset + r.len);
            if gap <= max_gap && end - r.offset <= max_len {
                r.len = end - r.offset;
                r.members.append(&mut members);
                continue;
            }
        }
        out.push(PlannedRange {
            offset: start,
            len: end - start,
            members,
        });
    }
    Ok(out)
}

/// The bytes of `e` within a request buffer that starts at archive offset `at`.
fn slice_member<'a>(buf: &'a [u8], at: u64, e: &Extent) -> Result<&'a [u8]> {
    let start = e
        .offset
        .checked_sub(at)
        .and_then(|s| usize::try_from(s).ok());
    let len = usize::try_from(e.length).ok();
    start
        .zip(len)
        .and_then(|(s, l)| buf.get(s..s.checked_add(l)?))
        .ok_or_else(|| corfs_core::Error::Truncated.into())
}

/// The root table, from the prefix where it lies there and with at most one request
/// for the rest: only the missing tail if it starts inside the prefix.
fn root_bytes(source: &dyn RangeSource, prefix: &[u8], header: &Header) -> Result<Vec<u8>> {
    let r = header.root;
    let end = r
        .end()
        .ok_or(corfs_core::Error::Corrupt("root extent overflows"))?;
    let have = prefix.len() as u64;
    if r.offset >= have {
        return read_exact(source, r.offset, r.length);
    }
    // In range of the prefix, so these fit in usize.
    let (start, inside) = (r.offset as usize, end.min(have) as usize);
    let mut root = prefix
        .get(start..inside)
        .ok_or(corfs_core::Error::Truncated)?
        .to_vec();
    if end > have {
        root.extend_from_slice(&read_exact(source, have, end - have)?);
    }
    Ok(root)
}

/// One range request that enforces the [`RangeSource`] contract, so a misbehaving
/// source becomes an error rather than a wrong answer. Empty ranges are never requested.
fn read_exact(source: &dyn RangeSource, offset: u64, len: u64) -> Result<Vec<u8>> {
    if len == 0 {
        return Ok(Vec::new());
    }
    // A buffer this size could never be returned on this target (e.g. 32-bit wasm).
    if usize::try_from(len).is_err() {
        return Err(corfs_core::Error::Corrupt("extent does not fit in memory").into());
    }
    let bytes = source.read_range(offset, len)?;
    if bytes.len() as u64 != len {
        return Err(Error::Remote(format!(
            "range source returned {} bytes for a {len}-byte request",
            bytes.len()
        )));
    }
    Ok(bytes)
}

/// An open remote file with its own position. Each [`read_at`](Self::read_at) (and so
/// each `Read::read`) is one range request, so wrap it in a `BufReader` for small reads.
/// Partial reads are not CRC-checked; use [`RemoteArchive::get`] for a verified read.
pub struct RemoteFile {
    archive: RemoteArchive,
    start: u64,
    len: u64,
    pos: u64,
}

impl RemoteFile {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// Reads up to `buf.len()` bytes at `offset` within the file; `Ok(0)` at or past the end.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let left = self.len.saturating_sub(offset);
        let n = left.min(buf.len() as u64);
        if n == 0 {
            return Ok(0);
        }
        // Cannot overflow: start + len was checked against archive_length at open_file.
        let bytes = read_exact(&*self.archive.inner.source, self.start + offset, n)?;
        let dst = buf
            .get_mut(..bytes.len())
            .ok_or(corfs_core::Error::Truncated)?;
        dst.copy_from_slice(&bytes);
        Ok(bytes.len())
    }
}

impl Read for RemoteFile {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.read_at(self.pos, buf).map_err(io::Error::other)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for RemoteFile {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let (base, delta) = match to {
            SeekFrom::Start(p) => (p, 0),
            SeekFrom::End(d) => (self.len, d),
            SeekFrom::Current(d) => (self.pos, d),
        };
        self.pos = base.checked_add_signed(delta).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start or overflow")
        })?;
        Ok(self.pos)
    }
}

/// Byte-bounded LRU of index blocks with single-flight loading.
///
/// The lock is never held while loading, so one slow fetch does not block lookups
/// that hit the cache. Concurrent requests for a block being loaded wait for that
/// load instead of issuing their own.
struct BlockCache {
    cap: usize,
    state: Mutex<CacheState>,
    loaded: Condvar,
}

#[derive(Default)]
struct CacheState {
    slots: HashMap<usize, Slot>,
    bytes: usize,
    clock: u64,
}

enum Slot {
    Loading,
    Ready { data: Arc<[u8]>, last_use: u64 },
}

impl BlockCache {
    fn new(cap: usize) -> Self {
        BlockCache {
            cap,
            state: Mutex::default(),
            loaded: Condvar::new(),
        }
    }

    // The state is updated in small steps that leave it consistent, so a panic in
    // another thread (poisoning) does not make it unusable.
    fn lock(&self) -> MutexGuard<'_, CacheState> {
        self.state.lock().unwrap_or_else(PoisonError::into_inner)
    }

    fn get_or_load(
        &self,
        key: usize,
        load: impl FnOnce() -> Result<Arc<[u8]>>,
    ) -> Result<Arc<[u8]>> {
        let mut st = self.lock();
        loop {
            st.clock += 1;
            let now = st.clock;
            match st.slots.get_mut(&key) {
                Some(Slot::Ready { data, last_use }) => {
                    *last_use = now;
                    return Ok(Arc::clone(data));
                }
                Some(Slot::Loading) => {
                    st = self.loaded.wait(st).unwrap_or_else(PoisonError::into_inner);
                }
                // After a failed load the slot is gone, so a waiter ends up here and
                // retries the load itself instead of hanging or inheriting the error.
                None => break,
            }
        }
        st.slots.insert(key, Slot::Loading);
        drop(st);
        let mut pending = Pending {
            cache: self,
            key,
            data: None,
        };
        let data = load()?;
        pending.data = Some(Arc::clone(&data));
        Ok(data)
    }
}

/// Settles a `Loading` slot on drop, so that an error or a panic in the loader still
/// wakes the waiters; failures are not cached.
struct Pending<'a> {
    cache: &'a BlockCache,
    key: usize,
    data: Option<Arc<[u8]>>,
}

impl Drop for Pending<'_> {
    fn drop(&mut self) {
        let cap = self.cache.cap;
        let mut st = self.cache.lock();
        st.slots.remove(&self.key);
        // A block larger than the whole cache is returned but not kept.
        if let Some(data) = self.data.take().filter(|d| d.len() <= cap) {
            st.clock += 1;
            st.bytes += data.len();
            let last_use = st.clock;
            st.slots.insert(self.key, Slot::Ready { data, last_use });
            while st.bytes > cap {
                // O(n) scan: entries are index blocks, so there are few of them.
                let victim = st
                    .slots
                    .iter()
                    .filter_map(|(k, s)| match s {
                        Slot::Ready { last_use, .. } => Some((*last_use, *k)),
                        Slot::Loading => None,
                    })
                    .min();
                let Some((_, k)) = victim else { break };
                if let Some(Slot::Ready { data, .. }) = st.slots.remove(&k) {
                    st.bytes -= data.len();
                }
            }
        }
        drop(st);
        self.cache.loaded.notify_all();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn block(n: usize) -> Result<Arc<[u8]>> {
        Ok(Arc::from(vec![0; n]))
    }

    fn cached(c: &BlockCache) -> (Vec<usize>, usize) {
        let st = c.lock();
        let mut keys: Vec<usize> = st.slots.keys().copied().collect();
        keys.sort();
        (keys, st.bytes)
    }

    #[test]
    fn lru_bound_and_eviction() {
        let c = BlockCache::new(100);
        c.get_or_load(1, || block(40)).unwrap();
        c.get_or_load(2, || block(40)).unwrap();
        c.get_or_load(1, || panic!("cached")).unwrap(); // 2 is now least recent
        c.get_or_load(3, || block(40)).unwrap();
        assert_eq!(cached(&c), (vec![1, 3], 80));
        // Larger than the cache: returned, not kept, nothing evicted.
        assert_eq!(c.get_or_load(4, || block(101)).unwrap().len(), 101);
        assert_eq!(cached(&c), (vec![1, 3], 80));
        // Exactly the cap evicts everything else.
        c.get_or_load(5, || block(100)).unwrap();
        assert_eq!(cached(&c), (vec![5], 100));
    }

    #[test]
    fn failure_is_not_cached() {
        let c = BlockCache::new(100);
        let err = c.get_or_load(1, || Err(Error::Remote("boom".into())));
        assert!(err.is_err());
        assert_eq!(cached(&c), (vec![], 0));
        assert_eq!(c.get_or_load(1, || block(3)).unwrap().len(), 3);
    }

    #[test]
    fn panicking_loader_releases_the_slot() {
        let c = BlockCache::new(100);
        let r = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
            c.get_or_load(1, || panic!("loader panicked"))
        }));
        assert!(r.is_err());
        assert_eq!(c.get_or_load(1, || block(3)).unwrap().len(), 3);
    }
}
