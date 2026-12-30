//! Reading an archive through byte-range requests (e.g. HTTP Range), fetching only
//! the header, the root table, the index blocks a lookup needs, and file data.
//!
//! [`Archive::open_remote`](crate::Archive::open_remote) opens an archive through a
//! [`RangeSource`]. Unlike a local archive, every index block is CRC-checked on each
//! fetch (spec §7), and [`Archive::get`](crate::Archive::get) checks file data too:
//! bytes cross a network and possibly caches, so corruption is more likely than on a
//! local disk.
//!
//! Sources: `HttpSource` (feature `http`) for URLs, `S3Source` (feature `s3`) for private
//! objects on S3, and [`FileSource`] for a file
//! read with positioned reads instead of a mapping (archives on network file systems).

mod file;
#[cfg(feature = "http")]
mod http;
#[cfg(feature = "s3")]
mod s3;

pub use file::FileSource;
#[cfg(feature = "http")]
pub use http::HttpSource;
#[cfg(feature = "s3")]
pub use s3::{S3Credentials, S3CredentialsFn, S3Options, S3Source};

use crate::index::{self, Index};
use crate::{Error, Result};
use corfs_core::{Extent, Header, MAX_BLOCK_LEN, Table, crc32c};
use std::collections::HashMap;
use std::sync::{Arc, Condvar, Mutex, MutexGuard, PoisonError};

/// Why a remote read failed: the `kind` of [`Error::Remote`]. The message is for people;
/// a program that reacts to a failure should look at this.
#[non_exhaustive]
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum RemoteErrorKind {
    /// The server says there is no such object (HTTP 404, 410).
    NotFound,
    /// Access was refused (HTTP 401, 403), or no credentials could be obtained. This does
    /// not say that the object exists: S3 answers 403 for a missing key too, unless the
    /// caller may list the bucket.
    Denied,
    /// The server ignored the range and answered with the whole object (HTTP 200).
    NoRange,
    /// The object was replaced since an earlier request (HTTP 412, or another `ETag` or
    /// length).
    Changed,
    /// No complete answer in time, including the time to resolve the host and connect.
    Timeout,
    /// No connection: the host name does not resolve, the connection was refused, or there
    /// is no route.
    Unreachable,
    /// Anything else: HTTP 429 and 5xx, a connection lost midway, a TLS failure, an
    /// inconsistent response, a source that breaks the [`RangeSource`] contract. Also the
    /// kind for a source that cannot tell.
    Other,
}

/// The one abstraction: something that can return a byte range of an immutable object.
///
/// A failed request should be returned as [`Error::Remote`] with its kind, which reaches
/// the caller of [`Archive`](crate::Archive) unchanged.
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

/// What `open` fetches first. The standard writer puts the root right after
/// the header when it fits its reservation, so roots up to about this size (archives up
/// to a few million entries with 64 KiB blocks) need no second request. A larger prefix
/// would spare the second request for bigger roots but costs transfer on every open.
const OPEN_PREFIX: u64 = 64 << 10;

/// Largest request [`Archive::get_many`](crate::Archive::get_many) makes by merging files. It bounds the
/// temporary buffer that merged files share before they are sliced apart; a file
/// larger than this is still fetched whole, in a request of its own.
const MAX_MERGED_LEN: u64 = 16 << 20;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct RemoteOptions {
    /// Upper bound on the bytes of index blocks kept in memory (LRU).
    pub block_cache_bytes: usize,
    /// Refuse archives whose root table is larger (the root stays in memory while open).
    pub max_root_bytes: u64,
    /// [`Archive::get_many`](crate::Archive::get_many) fetches two files in one request when at most this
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

/// The range-request backend of [`Archive`](crate::Archive).
pub(crate) struct Remote {
    source: Box<dyn RangeSource>,
    header: Header,
    root: Vec<u8>,
    /// The whole archive, when the open's first request returned all of it: every later
    /// read is served from here instead of the source (and checked as a fetched one
    /// would be). At most the first request of an open (64 KiB), kept only in that case, so a large
    /// archive holds nothing more than before. Index blocks read from it still go
    /// through the block cache, so they may be held twice; that copy stays within the
    /// cache's budget like any fetched block. Not caching them would mean checking a
    /// block's CRC on every lookup instead of once.
    whole: Option<Vec<u8>>,
    cache: BlockCache,
    merge_gap: u64,
}

impl Remote {
    pub(crate) fn open(source: Box<dyn RangeSource>, opts: RemoteOptions) -> Result<Remote> {
        let prefix = source.read_prefix(OPEN_PREFIX)?;
        let got = prefix.len() as u64;
        if got > OPEN_PREFIX {
            return Err(Error::Remote {
                kind: RemoteErrorKind::Other,
                message: format!(
                    "range source returned {got} bytes for a prefix of at most {OPEN_PREFIX}"
                ),
            });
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
            return Err(Error::Remote {
                kind: RemoteErrorKind::Other,
                message: format!(
                    "root table is {} bytes, over the limit of {}",
                    header.root.length, opts.max_root_bytes
                ),
            });
        }
        let root = root_bytes(&*source, &prefix, &header)?;
        if crc32c(&root) != header.root.crc32c {
            return Err(Error::Corrupt {
                at: "root table".into(),
                cause: corfs_core::Error::ChecksumMismatch,
            });
        }
        Table::parse(&root)?;
        // A small archive arrives whole with the prefix; asking the
        // source again for its blocks and files would only repeat round trips.
        let whole = (got == header.archive_length).then_some(prefix);
        Ok(Remote {
            source,
            header,
            root,
            whole,
            cache: BlockCache::new(opts.block_cache_bytes),
            merge_gap: opts.merge_gap_bytes,
        })
    }

    /// Whole file contents, CRC-checked against the index entry.
    pub(crate) fn get(&self, path: &str) -> Result<Option<Vec<u8>>> {
        let Some(e) = index::file(self, path)? else {
            return Ok(None);
        };
        // The range check against `archive_length` comes first, so a corrupt length
        // fails here instead of turning into a huge allocation.
        e.check_within(self.header.archive_length)?;
        let data = self.read(e.offset, e.length)?;
        if crc32c(&data) != e.crc32c {
            return Err(Error::Corrupt {
                at: path.to_owned(),
                cause: corfs_core::Error::ChecksumMismatch,
            });
        }
        Ok(Some(data))
    }

    /// See [`Archive::get_many`](crate::Archive::get_many).
    pub(crate) fn get_many(&self, paths: &[&str]) -> Result<Vec<Option<Vec<u8>>>> {
        let alen = self.header.archive_length;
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
        for r in plan_ranges(&extents, self.merge_gap, MAX_MERGED_LEN)? {
            let mut buf = self.read(r.offset, r.len)?;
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

    /// Fills `buf` from archive offset `offset` with one request (none if held whole).
    pub(crate) fn read_into(&self, offset: u64, buf: &mut [u8]) -> Result<()> {
        let bytes = self.read(offset, buf.len() as u64)?;
        buf.copy_from_slice(&bytes);
        Ok(())
    }

    fn root(&self) -> Result<Table<'_>> {
        Ok(Table::parse(&self.root)?)
    }

    /// `len` bytes at `offset`: from the whole archive if it is held, else one request.
    /// Callers have checked the range against `archive_length`, which is the held
    /// length, so a miss here means a bug or a corrupt extent and is an error.
    fn read(&self, offset: u64, len: u64) -> Result<Vec<u8>> {
        let Some(whole) = &self.whole else {
            return read_exact(&*self.source, offset, len);
        };
        if len == 0 {
            return Ok(Vec::new()); // as `read_exact`, whatever the offset
        }
        let start = usize::try_from(offset).ok();
        let n = usize::try_from(len).ok();
        start
            .zip(n)
            .and_then(|(s, n)| whole.get(s..s.checked_add(n)?))
            .map(<[u8]>::to_vec)
            .ok_or_else(|| corfs_core::Error::Truncated.into())
    }

    /// Index block `i`, from the cache or fetched and fully checked (spec §7: remote
    /// readers check every block they fetch).
    fn fetch_block(&self, i: usize) -> Result<Arc<[u8]>> {
        let e = self.root()?.extent(i)?;
        self.cache.get_or_load(i, || {
            let at = || format!("index block {i}");
            let corrupt = |cause| Error::Corrupt { at: at(), cause };
            if e.length > MAX_BLOCK_LEN {
                return Err(corrupt(corfs_core::Error::Corrupt(
                    "index block larger than 16 MiB",
                )));
            }
            e.check_within(self.header.archive_length)
                .map_err(corrupt)?;
            let bytes = self.read(e.offset, e.length)?;
            if crc32c(&bytes) != e.crc32c {
                return Err(corrupt(corfs_core::Error::ChecksumMismatch));
            }
            Table::parse(&bytes).map_err(corrupt)?;
            Ok(Arc::from(bytes))
        })
    }
}

impl Index for Remote {
    type Block<'a> = Arc<[u8]>;

    fn header(&self) -> &Header {
        &self.header
    }

    fn root(&self) -> Result<Table<'_>> {
        Remote::root(self)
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
        return Err(Error::Remote {
            kind: RemoteErrorKind::Other,
            message: format!(
                "range source returned {} bytes for a {len}-byte request",
                bytes.len()
            ),
        });
    }
    Ok(bytes)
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
        let err = c.get_or_load(1, || {
            Err(Error::Remote {
                kind: RemoteErrorKind::Other,
                message: "boom".into(),
            })
        });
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
