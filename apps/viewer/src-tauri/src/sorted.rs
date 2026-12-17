//! Sorted listings of small directories (at most [`SORT_LIMIT`] entries).
//!
//! The archive lists a directory in key order only (spec §6.2). A directory small enough
//! is read whole into a snapshot here, sorted in Rust, and paged by offset, so the
//! WebView never holds more rows than one page. Larger directories stay in key order
//! (`listing`); reading them whole would cost memory and time in proportion to their
//! size, which is what the viewer promises never to do.
//!
//! Snapshots live in a small per-archive cache ([`SnapshotCache`]): the list asks for one
//! page at a time while scrolling, and rebuilding the snapshot for every page would read
//! the directory again each time. The cache holds at most [`CACHE_DIRS`] directories
//! (least recently used goes first) and is dropped with its archive.

use crate::error::{AppError, AppResult, ErrorKind};
use crate::listing::{Item, Kind, check_path, ensure_dir};
use crate::natural;
use crate::preview::extension;
use serde::{Deserialize, Serialize};
use std::cmp::Ordering;
use std::ops::ControlFlow;
use std::sync::{Arc, Mutex};

/// Directories with more entries than this are not sorted (docs/viewer-plan.md §3,
/// "一覧の並び"). Measured: see `measure_load_and_sort` and the plan.
pub const SORT_LIMIT: usize = 100_000;

/// Snapshots kept per archive. Bounds memory at about `CACHE_DIRS * SORT_LIMIT`
/// entries (roughly 60 bytes each plus the name) whatever the user browses.
pub const CACHE_DIRS: usize = 4;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum SortKey {
    Name,
    /// The file type as the list shows it: the extension.
    Kind,
    Size,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct Sort {
    pub key: SortKey,
    pub desc: bool,
}

impl Default for Sort {
    fn default() -> Self {
        Sort {
            key: SortKey::Name,
            desc: false,
        }
    }
}

/// Order of two entries under `sort`. Folders always come first, whatever the key and
/// direction (the plan's decision); the direction applies within each group. Ties fall
/// back to the natural name order, which is itself total.
pub fn order(a: &Item, b: &Item, sort: Sort) -> Ordering {
    let group = |i: &Item| i.kind != Kind::Dir;
    group(a).cmp(&group(b)).then_with(|| {
        let o = match sort.key {
            SortKey::Name => Ordering::Equal,
            SortKey::Kind => ext_key(a).cmp(&ext_key(b)),
            SortKey::Size => a.len.cmp(&b.len),
        }
        .then_with(|| natural::compare(&a.name, &b.name));
        if sort.desc { o.reverse() } else { o }
    })
}

/// Folders have no type of their own; files without an extension sort before any.
fn ext_key(i: &Item) -> Option<String> {
    match i.kind {
        Kind::Dir => None,
        Kind::File => extension(&i.name),
    }
}

/// A sorted listing of one directory.
#[derive(Debug)]
pub struct Snapshot {
    sort: Sort,
    entries: Vec<Item>,
    /// How many of `entries` are folders (they are all first).
    dirs: usize,
}

/// Reads `dir` whole if it has at most `limit` entries, stopping as soon as it sees one
/// more: `None` means "too big to sort", found without reading the rest.
pub fn load(a: &corfs::Archive, dir: &str, limit: usize) -> AppResult<Option<Vec<Item>>> {
    check_path(dir)?;
    ensure_dir(a, dir)?;
    let mut out = Vec::new();
    let flow = a.list(dir, None, None, |name, m| {
        if out.len() == limit {
            return ControlFlow::Break(());
        }
        out.push(Item::new(name, m));
        ControlFlow::Continue(())
    })?;
    Ok(match flow {
        ControlFlow::Break(()) => None,
        ControlFlow::Continue(()) => Some(out),
    })
}

impl Snapshot {
    pub fn new(mut entries: Vec<Item>, sort: Sort) -> Snapshot {
        entries.sort_unstable_by(|a, b| order(a, b, sort));
        let dirs = entries.iter().take_while(|e| e.kind == Kind::Dir).count();
        Snapshot {
            sort,
            entries,
            dirs,
        }
    }

    pub fn resort(&mut self, sort: Sort) {
        if sort != self.sort {
            // Unstable is fine: `order` is total, so the result is the same either way.
            self.entries.sort_unstable_by(|a, b| order(a, b, sort));
            self.sort = sort;
        }
    }

    pub fn len(&self) -> usize {
        self.entries.len()
    }

    pub fn page(&self, offset: usize, limit: usize) -> &[Item] {
        let start = offset.min(self.entries.len());
        let end = start.saturating_add(limit).min(self.entries.len());
        &self.entries[start..end]
    }

    pub fn dirs(&self) -> usize {
        self.dirs
    }

    /// Position of the first entry, in the current order, that `matches`.
    pub fn position(&self, matches: impl FnMut(&Item) -> bool) -> Option<usize> {
        self.entries.iter().position(matches)
    }
}

/// What the cache knows about one directory.
#[derive(Debug, Clone)]
pub enum Cached {
    Sorted(Arc<Mutex<Snapshot>>),
    /// More than [`SORT_LIMIT`] entries: remembered so that scrolling a huge directory
    /// does not count its first 100,001 entries again for every page.
    TooBig,
}

/// Per-archive LRU of snapshots, keyed by directory path as the archive compares it
/// (folded in a case-insensitive archive, so `Map` and `map` share one).
#[derive(Debug, Default)]
pub struct SnapshotCache {
    /// Most recently used last. A `Vec` because it never holds more than a few.
    slots: Mutex<Vec<(String, Cached)>>,
}

impl SnapshotCache {
    fn slots(&self) -> std::sync::MutexGuard<'_, Vec<(String, Cached)>> {
        self.slots.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// The snapshot of `dir`, built (outside the lock: other directories stay
    /// readable meanwhile) if it is not cached.
    pub fn get(
        &self,
        a: &corfs::Archive,
        dir: &str,
        sort: Sort,
        limit: usize,
    ) -> AppResult<Cached> {
        let key = cache_key(a, dir);
        if let Some(c) = self.touch(&key) {
            return Ok(c);
        }
        let built = match load(a, dir, limit)? {
            Some(entries) => Cached::Sorted(Arc::new(Mutex::new(Snapshot::new(entries, sort)))),
            None => Cached::TooBig,
        };
        let mut slots = self.slots();
        // Another call may have built it meanwhile; keep one.
        if let Some(i) = slots.iter().position(|(k, _)| *k == key) {
            return Ok(slots[i].1.clone());
        }
        if slots.len() == CACHE_DIRS {
            slots.remove(0);
        }
        slots.push((key, built.clone()));
        Ok(built)
    }

    fn touch(&self, key: &str) -> Option<Cached> {
        let mut slots = self.slots();
        let i = slots.iter().position(|(k, _)| k == key)?;
        let slot = slots.remove(i);
        let c = slot.1.clone();
        slots.push(slot);
        Some(c)
    }

    #[cfg(test)]
    pub fn len(&self) -> usize {
        self.slots().len()
    }
}

fn cache_key(a: &corfs::Archive, dir: &str) -> String {
    if a.header().case_insensitive {
        dir.to_ascii_lowercase()
    } else {
        dir.to_owned()
    }
}

#[derive(Debug, Clone, PartialEq, Eq, Serialize)]
pub struct SortedPage {
    pub entries: Vec<Item>,
    /// Entries in the whole directory.
    pub total: usize,
    /// How many of them are folders (the first `dirs` in every order).
    pub dirs: usize,
}

/// One page of `dir` in `sort` order, or `None` when the directory is too big to sort
/// (the UI then pages it in key order).
pub fn page(
    cache: &SnapshotCache,
    a: &corfs::Archive,
    dir: &str,
    sort: Sort,
    offset: usize,
    limit: usize,
) -> AppResult<Option<SortedPage>> {
    let limit = limit.clamp(1, crate::listing::MAX_LIMIT);
    match cache.get(a, dir, sort, SORT_LIMIT)? {
        Cached::TooBig => Ok(None),
        Cached::Sorted(s) => {
            let mut s = s.lock().unwrap_or_else(|p| p.into_inner());
            s.resort(sort);
            Ok(Some(SortedPage {
                entries: s.page(offset, limit).to_vec(),
                total: s.len(),
                dirs: s.dirs(),
            }))
        }
    }
}

/// Index, in `sort` order, of the first entry whose name starts with `prefix` (ASCII
/// case ignored: type-ahead), or that equals `name` (as the archive compares names).
pub fn position(
    cache: &SnapshotCache,
    a: &corfs::Archive,
    dir: &str,
    sort: Sort,
    query: &str,
    exact: bool,
) -> AppResult<Option<usize>> {
    let ci = a.header().case_insensitive;
    match cache.get(a, dir, sort, SORT_LIMIT)? {
        Cached::TooBig => Err(AppError::new(
            ErrorKind::Internal,
            "directory is not sorted",
        )),
        Cached::Sorted(s) => {
            let mut s = s.lock().unwrap_or_else(|p| p.into_inner());
            s.resort(sort);
            Ok(s.position(|e| {
                if exact {
                    if ci {
                        e.name.eq_ignore_ascii_case(query)
                    } else {
                        e.name == query
                    }
                } else {
                    starts_with_ignore_ascii_case(&e.name, query)
                }
            }))
        }
    }
}

pub fn starts_with_ignore_ascii_case(name: &str, prefix: &str) -> bool {
    name.len() >= prefix.len()
        && name.is_char_boundary(prefix.len())
        && name[..prefix.len()].eq_ignore_ascii_case(prefix)
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::testutil::write_entries;
    use corfs::Archive;

    fn item(name: &str, len: Option<u64>) -> Item {
        Item {
            name: name.into(),
            kind: if len.is_some() { Kind::File } else { Kind::Dir },
            len,
        }
    }

    fn names(v: &[Item]) -> Vec<&str> {
        v.iter().map(|e| e.name.as_str()).collect()
    }

    fn sample() -> Vec<Item> {
        vec![
            item("img10.png", Some(5)),
            item("img2.png", Some(50)),
            item("Readme", Some(7)),
            item("data.CSV", Some(1)),
            item("dir10", None),
            item("Dir2", None),
            item("a.txt", Some(5)),
        ]
    }

    #[test]
    fn folders_first_in_every_order() {
        let s = |key, desc| {
            let snap = Snapshot::new(sample(), Sort { key, desc });
            assert_eq!(snap.dirs(), 2);
            names(snap.page(0, 100))
                .into_iter()
                .map(String::from)
                .collect::<Vec<_>>()
        };
        assert_eq!(
            s(SortKey::Name, false),
            [
                "Dir2",
                "dir10",
                "a.txt",
                "data.CSV",
                "img2.png",
                "img10.png",
                "Readme"
            ]
        );
        assert_eq!(
            s(SortKey::Name, true),
            [
                "dir10",
                "Dir2",
                "Readme",
                "img10.png",
                "img2.png",
                "data.CSV",
                "a.txt"
            ]
        );
        // No extension first, then by extension ignoring case, then by name.
        assert_eq!(
            s(SortKey::Kind, false),
            [
                "Dir2",
                "dir10",
                "Readme",
                "data.CSV",
                "img2.png",
                "img10.png",
                "a.txt"
            ]
        );
        // Size, ties by name.
        assert_eq!(
            s(SortKey::Size, false),
            [
                "Dir2",
                "dir10",
                "data.CSV",
                "a.txt",
                "img10.png",
                "Readme",
                "img2.png"
            ]
        );
        assert_eq!(
            s(SortKey::Size, true),
            [
                "dir10",
                "Dir2",
                "img2.png",
                "Readme",
                "img10.png",
                "a.txt",
                "data.CSV"
            ]
        );
    }

    #[test]
    fn resort_and_paging() {
        let mut snap = Snapshot::new(sample(), Sort::default());
        assert_eq!(names(snap.page(2, 2)), ["a.txt", "data.CSV"]);
        assert_eq!(names(snap.page(6, 10)), ["Readme"]);
        assert!(snap.page(7, 10).is_empty());
        assert!(snap.page(usize::MAX, usize::MAX).is_empty());
        snap.resort(Sort {
            key: SortKey::Size,
            desc: true,
        });
        assert_eq!(names(snap.page(2, 1)), ["img2.png"]);
        assert_eq!(snap.position(|e| e.name == "a.txt"), Some(5));
    }

    fn archive(n: usize, ci: bool) -> (tempfile::TempDir, corfs::Archive) {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<String> = (0..n).map(|i| format!("d/f{i}.txt")).collect();
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let p = write_entries(
            dir.path(),
            "a.corfs",
            &refs,
            &["d/Sub10", "d/sub9", "e"],
            ci,
            256,
        );
        let a = Archive::open_mapped(&p).unwrap();
        (dir, a)
    }

    #[test]
    fn load_stops_one_past_the_limit() {
        for ci in [false, true] {
            let (_d, a) = archive(50, ci);
            assert_eq!(load(&a, "d", 52).unwrap().unwrap().len(), 52);
            assert_eq!(load(&a, "d", 53).unwrap().unwrap().len(), 52);
            assert!(load(&a, "d", 51).unwrap().is_none());
            assert_eq!(load(&a, "e", 0).unwrap().unwrap().len(), 0);
            assert_eq!(load(&a, "nope", 5).unwrap_err().kind, ErrorKind::NotFound);
        }
    }

    #[test]
    fn pages_and_positions_through_the_cache() {
        for ci in [false, true] {
            let (_d, a) = archive(30, ci);
            let cache = SnapshotCache::default();
            let p = page(&cache, &a, "d", Sort::default(), 0, 4)
                .unwrap()
                .unwrap();
            assert_eq!(p.total, 32);
            assert_eq!(p.dirs, 2);
            // `Sub10` is stored folded in a case-insensitive archive (spec §6.4).
            let sub10 = if ci { "sub10" } else { "Sub10" };
            assert_eq!(names(&p.entries), ["sub9", sub10, "f0.txt", "f1.txt"]);
            let p = page(&cache, &a, "d", Sort::default(), 30, 4)
                .unwrap()
                .unwrap();
            assert_eq!(names(&p.entries), ["f28.txt", "f29.txt"]);
            let desc = Sort {
                key: SortKey::Name,
                desc: true,
            };
            let p = page(&cache, &a, "d", desc, 2, 2).unwrap().unwrap();
            assert_eq!(names(&p.entries), ["f29.txt", "f28.txt"]);
            assert_eq!(
                position(&cache, &a, "d", desc, "F2", false).unwrap(),
                Some(2)
            );
            assert_eq!(
                position(&cache, &a, "d", Sort::default(), "f2", false).unwrap(),
                Some(4)
            );
            assert_eq!(
                position(&cache, &a, "d", Sort::default(), "SUB10", true).unwrap(),
                if ci { Some(1) } else { None }
            );
            assert_eq!(
                position(&cache, &a, "d", Sort::default(), "x", false).unwrap(),
                None
            );
            assert_eq!(cache.len(), 1, "one snapshot served every call");
        }
    }

    #[test]
    fn cache_is_bounded_and_remembers_too_big() {
        let dir = tempfile::tempdir().unwrap();
        let mut files = Vec::new();
        for d in 0..6 {
            for i in 0..3 {
                files.push(format!("d{d}/f{i}"));
            }
        }
        let refs: Vec<&str> = files.iter().map(String::as_str).collect();
        let p = write_entries(dir.path(), "a.corfs", &refs, &[], false, 256);
        let a = Archive::open_mapped(&p).unwrap();
        let cache = SnapshotCache::default();
        for d in 0..6 {
            cache
                .get(&a, &format!("d{d}"), Sort::default(), 100)
                .unwrap();
            assert!(cache.len() <= CACHE_DIRS);
        }
        assert_eq!(cache.len(), CACHE_DIRS);
        // Least recently used went first: d0 and d1 are gone, d2..d5 are kept.
        let keys: Vec<String> = cache.slots().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(keys, ["d2", "d3", "d4", "d5"]);
        // Touching d2 makes d3 the oldest.
        cache.get(&a, "d2", Sort::default(), 100).unwrap();
        cache.get(&a, "d0", Sort::default(), 100).unwrap();
        let keys: Vec<String> = cache.slots().iter().map(|(k, _)| k.clone()).collect();
        assert_eq!(keys, ["d4", "d5", "d2", "d0"]);
        // A directory over the limit is remembered as such.
        assert!(matches!(
            cache.get(&a, "d1", Sort::default(), 2).unwrap(),
            Cached::TooBig
        ));
        assert!(matches!(
            cache.get(&a, "d1", Sort::default(), 2).unwrap(),
            Cached::TooBig
        ));
    }

    #[test]
    fn case_insensitive_spellings_share_a_snapshot() {
        let (_d, a) = archive(3, true);
        let cache = SnapshotCache::default();
        page(&cache, &a, "d", Sort::default(), 0, 10).unwrap();
        page(&cache, &a, "D", Sort::default(), 0, 10).unwrap();
        assert_eq!(cache.len(), 1);
    }

    /// The one measurement the plan asks for (docs/viewer-plan.md §3, 一覧の並び): time
    /// and peak memory to read and sort a directory of 100,000 and of 1,000,000 entries.
    /// Run once, in release: `cargo test --release --lib -- --ignored --nocapture measure`
    #[test]
    #[ignore]
    fn measure_load_and_sort() {
        for n in [100_000usize, 1_000_000] {
            let dir = tempfile::tempdir().unwrap();
            // Unpadded numbers, so natural order differs from key order.
            let mut files: Vec<String> = (0..n).map(|i| format!("d/tile_{i}.png")).collect();
            files.sort();
            let refs: Vec<&str> = files.iter().map(String::as_str).collect();
            let p = write_entries(dir.path(), "m.corfs", &refs, &[], false, 64 << 10);
            drop(files);
            let a = Archive::open_mapped(&p).unwrap();
            let heap0 = crate::testutil::reset_peak_heap();
            let t = std::time::Instant::now();
            let entries = load(&a, "d", usize::MAX).unwrap().unwrap();
            let t_load = t.elapsed();
            let t = std::time::Instant::now();
            let snap = Snapshot::new(entries, Sort::default());
            let t_sort = t.elapsed();
            let peak = crate::testutil::peak_heap() - heap0;
            assert_eq!(snap.len(), n);
            println!(
                "measure: {n} entries: load {t_load:?}, natural sort {t_sort:?}, \
                 peak heap for load+sort {:.1} MiB",
                peak as f64 / 1048576.0
            );
        }
    }
}
