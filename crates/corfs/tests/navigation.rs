//! Listing by kind, `stored_path` and `index_bytes`, local and remote, in both case modes:
//! model comparisons on random trees and pinned request counts.

mod common;

use common::{Src, Tree, blocks, dirs, pack, random_tree, swap_case};
use corfs::remote::RemoteArchive;
use corfs::{Archive, ArchiveWriter, Entry, Stat, WriteOptions};
use corfs_core::{Kind, entry_key, listing_prefix};
use std::collections::BTreeSet;
use std::ops::ControlFlow;

type Listing = Vec<(String, Stat)>;

/// What both readers offer; the tests run the same checks against each.
trait Reader {
    fn by_kind(&self, dir: &str, k: Option<Kind>, after: Option<(&str, Kind)>) -> Listing;
    fn stored_path(&self, path: &str) -> Option<String>;
    fn stat(&self, path: &str) -> Option<Stat>;
    fn data(&self, path: &str) -> Option<Vec<u8>>;
}

fn collect(
    f: impl FnOnce(&mut dyn FnMut(&str, Stat) -> ControlFlow<()>) -> corfs::Result<ControlFlow<()>>,
) -> Listing {
    let mut out = Vec::new();
    let flow = f(&mut |n, m| {
        out.push((n.to_owned(), m));
        ControlFlow::Continue(())
    })
    .unwrap();
    assert!(flow.is_continue());
    out
}

impl Reader for Archive {
    fn by_kind(&self, dir: &str, k: Option<Kind>, after: Option<(&str, Kind)>) -> Listing {
        collect(|f| self.list(dir, k, after, f))
    }
    fn stored_path(&self, path: &str) -> Option<String> {
        Archive::stored_path(self, path).unwrap()
    }
    fn stat(&self, path: &str) -> Option<Stat> {
        Archive::stat(self, path).unwrap()
    }
    fn data(&self, path: &str) -> Option<Vec<u8>> {
        self.get(path).unwrap().map(<[u8]>::to_vec)
    }
}

impl Reader for RemoteArchive {
    fn by_kind(&self, dir: &str, k: Option<Kind>, after: Option<(&str, Kind)>) -> Listing {
        collect(|f| self.list(dir, k, after, f))
    }
    fn stored_path(&self, path: &str) -> Option<String> {
        RemoteArchive::stored_path(self, path).unwrap()
    }
    fn stat(&self, path: &str) -> Option<Stat> {
        RemoteArchive::stat(self, path).unwrap()
    }
    fn data(&self, path: &str) -> Option<Vec<u8>> {
        self.get(path).unwrap()
    }
}

fn is_dir(m: &Stat) -> bool {
    *m == Stat::Dir
}

/// Listing by kind equals the full listing filtered, from every resume point.
fn check_by_kind(r: &impl Reader, dir: &str) {
    let all = r.by_kind(dir, None, None);
    let files: Listing = all.iter().filter(|(_, m)| !is_dir(m)).cloned().collect();
    let subdirs: Listing = all.iter().filter(|(_, m)| is_dir(m)).cloned().collect();
    assert_eq!(r.by_kind(dir, Some(Kind::File), None), files, "{dir}");
    assert_eq!(r.by_kind(dir, Some(Kind::Dir), None), subdirs, "{dir}");
    for (i, (name, m)) in all.iter().enumerate() {
        let rest = &all[i + 1..];
        let after = Some((name.as_str(), m.kind()));
        for (k, keep) in [
            (None, (|_: &Stat| true) as fn(&Stat) -> bool),
            (Some(Kind::File), |m| !is_dir(m)),
            (Some(Kind::Dir), is_dir),
        ] {
            let want: Listing = rest.iter().filter(|(_, m)| keep(m)).cloned().collect();
            assert_eq!(r.by_kind(dir, k, after), want, "{dir} after {name} {k:?}");
        }
    }
}

/// `stored_path` agrees with `stat`, `get` and the stored paths of `entries()`.
fn check_stored_path(
    r: &impl Reader,
    t: &Tree,
    entries: &[(String, Option<corfs::Extent>)],
    ci: bool,
) {
    assert_eq!(r.stored_path(""), Some(String::new()));
    assert_eq!(r.stat(""), Some(Stat::Dir));
    for (path, extent) in entries {
        let mut asked = vec![path.clone()];
        if ci {
            asked.push(swap_case(path));
            asked.push(path.to_ascii_lowercase());
        }
        for q in asked {
            let stored = r
                .stored_path(&q)
                .unwrap_or_else(|| panic!("{q}: not found"));
            assert_eq!(&stored, path, "stored spelling of {q}");
            match (r.stat(&q), extent) {
                (Some(Stat::File(e)), Some(want)) => {
                    assert_eq!(e, *want, "{q}");
                    assert_eq!(r.data(&q).as_deref(), t[path].as_deref(), "{q}");
                }
                (Some(Stat::Dir), None) => {}
                (f, e) => panic!("{q}: {f:?} vs {e:?}"),
            }
        }
    }
    for q in [
        "missing",
        "a/missing",
        "日本/x",
        "Deep/d0/zz",
        "a/",
        "/a",
        "a//b",
        "..",
    ] {
        assert_eq!(r.stored_path(q).is_some(), r.stat(q).is_some(), "{q}");
    }
}

fn entries_of(a: &Archive) -> Vec<(String, Option<corfs::Extent>)> {
    let mut out = Vec::new();
    let mut e = a.entries();
    while let Some(x) = e.next().unwrap() {
        out.push(match x {
            Entry::File { path, extent, .. } => (path.to_owned(), Some(extent)),
            Entry::Dir { path } => (path.to_owned(), None),
        });
    }
    out
}

#[test]
fn listing_by_kind_and_lookup_match_the_model() {
    for seed in 1..=6 {
        let t = random_tree(seed);
        for ci in [false, true] {
            let p = pack(&t, ci, 96);
            let a = &p.archive;
            assert!(a.block_count() > 3, "want a multi-block archive");
            let entries = entries_of(a);
            // The stored paths are the source tree's.
            let stored: BTreeSet<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(stored, t.keys().map(String::as_str).collect());
            let src = Src::new(std::fs::read(&p.path).unwrap());
            let remote = src.open();
            for d in dirs(&t) {
                check_by_kind(a, &d);
                check_by_kind(&remote, &d);
                if ci {
                    // A wrong-case directory lists the same children.
                    let w = swap_case(&d);
                    assert_eq!(
                        a.by_kind(&w, Some(Kind::Dir), None),
                        a.by_kind(&d, Some(Kind::Dir), None)
                    );
                    assert_eq!(
                        a.by_kind(&w, Some(Kind::File), None),
                        a.by_kind(&d, Some(Kind::File), None)
                    );
                }
            }
            check_stored_path(a, &t, &entries, ci);
            check_stored_path(&remote, &t, &entries, ci);
        }
    }
}

#[test]
fn listing_by_kind_stops_early_and_rejects_bad_dirs() {
    let t = random_tree(3);
    let p = pack(&t, true, 96);
    let mut n = 0;
    let flow = p
        .archive
        .list("", Some(Kind::Dir), None, |_, m| {
            assert_eq!(m, Stat::Dir);
            n += 1;
            ControlFlow::Break(n)
        })
        .unwrap();
    assert_eq!(flow, ControlFlow::Break(1));
    for bad in ["/", "a/", "a//b", ".."] {
        assert!(
            p.archive
                .list(bad, Some(Kind::File), None, |_, _| {
                    ControlFlow::<()>::Continue(())
                })
                .is_err(),
            "{bad}"
        );
    }
    // Missing directories and files list nothing.
    for none in ["missing", "Deep/d0/d1/zzz"] {
        assert!(p.archive.by_kind(none, None, None).is_empty());
    }
}

/// One directory `p` with 100 files and 40 subdirectories of 30 files each: its files,
/// its subtrees and its subdirectory names lie in three separate stretches of blocks.
fn wide(ci: bool) -> (tempfile::TempDir, Vec<u8>) {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("w.corfs");
    let mut paths = vec!["TOP".to_owned()];
    for i in 0..100 {
        paths.push(format!("p/F{i:03}"));
    }
    for i in 0..40 {
        for j in 0..30 {
            paths.push(format!("p/S{i:03}/f{j:02}"));
        }
    }
    paths.sort_by_key(|p| entry_key(Kind::File, p.as_bytes(), ci));
    let opts = WriteOptions {
        block_size: 512,
        case_insensitive: ci,
        ..Default::default()
    };
    let mut w = ArchiveWriter::create(&path, opts).unwrap();
    for p in &paths {
        w.add(p, &mut &b"x"[..]).unwrap();
    }
    w.finish().unwrap();
    let bytes = std::fs::read(&path).unwrap();
    (tmp, bytes)
}

/// Indices of the blocks in `log`.
fn fetched(bytes: &[u8], log: &[(u64, u64)]) -> BTreeSet<usize> {
    let b = blocks(bytes);
    log.iter()
        .map(|&(o, l)| {
            b.iter()
                .position(|(_, e)| e.offset == o && e.length == l)
                .unwrap_or_else(|| panic!("request ({o}, {l}) is not an index block"))
        })
        .collect()
}

/// The blocks a listing of `prefix` may read: from the last block starting at or
/// before it through the first block starting past its keys (which a scan reads to
/// find that the range ended there).
fn range_blocks(bytes: &[u8], prefix: &[u8]) -> BTreeSet<usize> {
    let b = blocks(bytes);
    let first = b
        .iter()
        .rposition(|(k, _)| k.as_slice() <= prefix)
        .unwrap_or(0);
    let mut last = first;
    while last + 1 < b.len() && b[last + 1].0.starts_with(prefix) {
        last += 1;
    }
    (first..=(last + 1).min(b.len() - 1)).collect()
}

#[test]
fn remote_listing_by_kind_fetches_only_that_range() {
    for ci in [false, true] {
        let (_tmp, bytes) = wide(ci);
        let src = Src::new(bytes.clone());
        let n_blocks = blocks(&bytes).len();
        assert!(n_blocks > 30, "{n_blocks} blocks");
        let mut sets = Vec::new();
        for (kind, n) in [(Kind::File, 100), (Kind::Dir, 40)] {
            let a = src.open();
            assert_eq!(
                a.by_kind(if ci { "P" } else { "p" }, Some(kind), None)
                    .len(),
                n
            );
            let got = fetched(&bytes, &src.take_log());
            let allowed = range_blocks(&bytes, &listing_prefix(kind, b"p", ci));
            assert!(
                got.is_subset(&allowed),
                "{ci} {kind:?}: {got:?} not within {allowed:?}"
            );
            // Each range is a few blocks of the many.
            assert!(got.len() <= 8, "{ci} {kind:?}: {got:?}");
            sets.push(got);
        }
        // The two ranges are far apart: the subtrees between them are never read.
        assert!(sets[0].is_disjoint(&sets[1]), "{ci}: {sets:?}");
        // Paging dirs-only from the middle reads only the rest of the range.
        let a = src.open();
        let rest = a.by_kind("p", Some(Kind::Dir), Some(("S019", Kind::Dir)));
        assert_eq!(rest.len(), 20);
        assert!(fetched(&bytes, &src.take_log()).is_subset(&sets[1]));
    }
}

#[test]
fn remote_stored_path_request_counts() {
    for ci in [false, true] {
        let (_tmp, bytes) = wide(ci);
        let src = Src::new(bytes.clone());
        let file = "p/S007/f03";
        let asked = if ci { "P/s007/F03" } else { file };

        let a = src.open();
        assert_eq!(a.stored_path(asked).unwrap().unwrap(), file);
        let log = src.take_log();
        if ci {
            // The file's block, the block with `p/S007`'s entry (among p's subdirectory
            // names) and the one with `p`'s (at the very end): one per component.
            assert_eq!(fetched(&bytes, &log).len(), 3, "{log:?}");
            assert_eq!(log.len(), 3);
        } else {
            assert_eq!(log.len(), 1, "cold file: one block, as get");
        }
        // The block is the one `get` needs: the read costs the data only.
        assert_eq!(a.get(asked).unwrap().unwrap(), b"x");
        assert_eq!(src.take_log().len(), 1);

        // A top-level file: one block in either mode (no ancestors to spell).
        let a = src.open();
        assert_eq!(a.stored_path("top").unwrap().is_some(), ci);
        assert_eq!(a.stored_path("TOP").unwrap().unwrap(), "TOP");
        assert!(src.take_log().len() <= 2);
        let a = src.open();
        a.stored_path("TOP").unwrap().unwrap();
        assert_eq!(src.take_log().len(), 1);

        // A directory: as stat, at most two blocks, plus its parent's in ci mode.
        let a = src.open();
        assert_eq!(
            a.stored_path(if ci { "p/s011" } else { "p/S011" })
                .unwrap()
                .as_deref(),
            Some("p/S011")
        );
        assert!(src.take_log().len() <= 2 + usize::from(ci));
        // Missing: one block at most for each key tried, and nothing else.
        let a = src.open();
        assert!(a.stored_path("p/S007/zz").unwrap().is_none());
        assert!(src.take_log().len() <= 2);
    }
}

#[test]
fn index_bytes_is_the_index_size_without_requests() {
    for ci in [false, true] {
        let t = random_tree(5);
        let p = pack(&t, ci, 128);
        let a = &p.archive;
        assert_eq!(a.index_bytes(), p.stats.index_bytes);
        let bytes = std::fs::read(&p.path).unwrap();
        let sum: u64 =
            blocks(&bytes).iter().map(|(_, e)| e.length).sum::<u64>() + a.header().root.length;
        assert_eq!(a.index_bytes(), sum);
        let src = Src::new(bytes);
        let r = src.open();
        assert_eq!(r.index_bytes(), p.stats.index_bytes);
        assert_eq!(src.take_log(), vec![], "index_bytes makes no request");
    }
    // An empty archive: the 8-byte root and no blocks.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("e.corfs");
    let s = ArchiveWriter::create(&path, WriteOptions::default())
        .unwrap()
        .finish()
        .unwrap();
    let a = Archive::open(&path).unwrap();
    assert_eq!((a.index_bytes(), s.index_bytes), (8, 8));
}
