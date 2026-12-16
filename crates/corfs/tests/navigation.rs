//! Listing by kind, `stored_path` and `index_bytes`, local and remote, in both case modes:
//! model comparisons on random trees and pinned request counts.

mod common;

use common::{Src, Tree, blocks, dirs, pack, random_tree, swap_case};
use corfs::{Archive, ArchiveWriter, Entry, Stat, WriteOptions};
use corfs_core::{Kind, entry_key, listing_prefix};
use std::collections::BTreeSet;
use std::ops::ControlFlow;

type Listing = Vec<(String, Stat)>;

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

/// The whole listing of `dir` (of `k` only if given, after `after` if given).
fn by_kind(r: &Archive, dir: &str, k: Option<Kind>, after: Option<(&str, Kind)>) -> Listing {
    collect(|f| r.list(dir, k, after, f))
}

fn is_dir(m: &Stat) -> bool {
    *m == Stat::Dir
}

/// Listing by kind equals the full listing filtered, from every resume point.
fn check_by_kind(r: &Archive, dir: &str) {
    let all = by_kind(r, dir, None, None);
    let files: Listing = all.iter().filter(|(_, m)| !is_dir(m)).cloned().collect();
    let subdirs: Listing = all.iter().filter(|(_, m)| is_dir(m)).cloned().collect();
    assert_eq!(by_kind(r, dir, Some(Kind::File), None), files, "{dir}");
    assert_eq!(by_kind(r, dir, Some(Kind::Dir), None), subdirs, "{dir}");
    for (i, (name, m)) in all.iter().enumerate() {
        let rest = &all[i + 1..];
        let after = Some((name.as_str(), m.kind()));
        for (k, keep) in [
            (None, (|_: &Stat| true) as fn(&Stat) -> bool),
            (Some(Kind::File), |m| !is_dir(m)),
            (Some(Kind::Dir), is_dir),
        ] {
            let want: Listing = rest.iter().filter(|(_, m)| keep(m)).cloned().collect();
            assert_eq!(by_kind(r, dir, k, after), want, "{dir} after {name} {k:?}");
        }
    }
}

/// `stored_path` agrees with `stat`, `get` and the stored paths of `entries()`.
fn check_stored_path(r: &Archive, t: &Tree, entries: &[(String, Option<corfs::Extent>)], ci: bool) {
    assert_eq!(r.stored_path("").unwrap(), Some(String::new()));
    assert_eq!(r.stat("").unwrap(), Some(Stat::Dir));
    for (path, extent) in entries {
        let mut asked = vec![path.clone()];
        if ci {
            asked.push(swap_case(path));
            asked.push(path.to_ascii_lowercase());
        }
        for q in asked {
            let stored = r
                .stored_path(&q)
                .unwrap()
                .unwrap_or_else(|| panic!("{q}: not found"));
            assert_eq!(&stored, path, "stored path of {q}");
            match (r.stat(&q).unwrap(), extent) {
                (Some(Stat::File(e)), Some(want)) => {
                    assert_eq!(e, *want, "{q}");
                    assert_eq!(r.get(&q).unwrap().as_deref(), t[path].as_deref(), "{q}");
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
        assert_eq!(
            r.stored_path(q).unwrap().is_some(),
            r.stat(q).unwrap().is_some(),
            "{q}"
        );
    }
}

fn entries_of(a: &Archive) -> Vec<(String, Option<corfs::Extent>)> {
    let mut out = Vec::new();
    let mut e = a.entries().unwrap();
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
            assert!(a.block_count().unwrap() > 3, "want a multi-block archive");
            let entries = entries_of(a);
            // The stored paths are the source tree's, in lower case when case is
            // ignored (spec/format.md 6.4).
            let stored_tree: Tree = t
                .iter()
                .map(|(p, v)| {
                    let p = if ci {
                        p.to_ascii_lowercase()
                    } else {
                        p.clone()
                    };
                    (p, v.clone())
                })
                .collect();
            let stored: BTreeSet<&str> = entries.iter().map(|(p, _)| p.as_str()).collect();
            assert_eq!(stored, stored_tree.keys().map(String::as_str).collect());
            let src = Src::new(std::fs::read(&p.path).unwrap());
            let remote = src.open();
            for d in dirs(&t) {
                check_by_kind(a, &d);
                check_by_kind(&remote, &d);
                if ci {
                    // A wrong-case directory lists the same children.
                    let w = swap_case(&d);
                    assert_eq!(
                        by_kind(a, &w, Some(Kind::Dir), None),
                        by_kind(a, &d, Some(Kind::Dir), None)
                    );
                    assert_eq!(
                        by_kind(a, &w, Some(Kind::File), None),
                        by_kind(a, &d, Some(Kind::File), None)
                    );
                }
            }
            check_stored_path(a, &stored_tree, &entries, ci);
            check_stored_path(&remote, &stored_tree, &entries, ci);
        }
    }
}

/// Every listing, local and remote, equals the one derived from a full scan of the
/// entries (which does not use prefix scans), with blocks of one to a few entries so
/// that listings start, continue and end at every kind of block boundary.
#[test]
fn listings_match_a_full_scan_with_tiny_blocks() {
    for seed in 1..=4 {
        let t = random_tree(seed);
        for ci in [false, true] {
            for block_size in [1, 40, 120] {
                let p = pack(&t, ci, block_size);
                let entries = entries_of(&p.archive);
                let src = Src::new(std::fs::read(&p.path).unwrap());
                let remote = src.open();
                let mut asked = dirs(&t);
                // Files and missing paths list nothing.
                asked.extend(["missing".into(), "Deep/d0/zz".into(), "Deep/d0/d1.x".into()]);
                asked.extend(
                    t.iter()
                        .filter(|(_, v)| v.is_some())
                        .map(|(k, _)| k.clone()),
                );
                for d in &asked {
                    // Entries are in key order, and a directory's files and its
                    // subdirectories each come in the order of their keys.
                    let child = |path: &str| {
                        let (parent, name) = path.rsplit_once('/').unwrap_or(("", path));
                        let same = if ci {
                            parent.eq_ignore_ascii_case(d)
                        } else {
                            parent == d
                        };
                        same.then(|| name.to_owned())
                    };
                    let is_dir = t.get(d.as_str()).is_some_and(Option::is_none) || d.is_empty();
                    let mut want: Listing = Vec::new();
                    for files in [true, false] {
                        for (path, extent) in &entries {
                            if extent.is_some() != files || !is_dir {
                                continue;
                            }
                            if let Some(n) = child(path) {
                                let stat = extent.map_or(Stat::Dir, Stat::File);
                                want.push((n, stat));
                            }
                        }
                    }
                    for r in [&p.archive, &remote] {
                        assert_eq!(
                            by_kind(r, d, None, None),
                            want,
                            "{seed} {ci} {block_size} {d:?}"
                        );
                    }
                }
            }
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
        assert!(by_kind(&p.archive, none, None, None).is_empty());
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
    // The writer's order: keys of the paths as stored (folded when case is ignored).
    paths.sort_by_key(|p| {
        let p = if ci {
            p.to_ascii_lowercase()
        } else {
            p.clone()
        };
        entry_key(Kind::File, p.as_bytes())
    });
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
/// before it through the last block starting with it. The block after those starts
/// past the range, which its root key already tells, so it is not read.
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
    (first..=last).collect()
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
                by_kind(&a, if ci { "P" } else { "p" }, Some(kind), None).len(),
                n
            );
            let got = fetched(&bytes, &src.take_log());
            let allowed = range_blocks(&bytes, &listing_prefix(kind, b"p"));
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
        let rest = by_kind(&a, "p", Some(Kind::Dir), Some(("S019", Kind::Dir)));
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
        // Ignoring case, the stored path is the folded one, found as `stat` finds it.
        let (asked, stored) = if ci {
            ("P/s007/F03", "p/s007/f03")
        } else {
            (file, file)
        };

        let a = src.open();
        assert_eq!(a.stored_path(asked).unwrap().unwrap(), stored);
        assert_eq!(src.take_log().len(), 1, "cold file: one block, as get");
        // The block is the one `get` needs: the read costs the data only.
        assert_eq!(a.get(asked).unwrap().as_deref(), Some(&b"x"[..]));
        assert_eq!(src.take_log().len(), 1);

        // A top-level file: one block when found.
        let a = src.open();
        assert_eq!(a.stored_path("top").unwrap().is_some(), ci);
        assert_eq!(
            a.stored_path("TOP").unwrap().unwrap(),
            if ci { "top" } else { "TOP" }
        );
        // Case-sensitive, the missing `top` may be looked for in another block.
        assert!(src.take_log().len() <= 2);
        let a = src.open();
        a.stored_path("TOP").unwrap().unwrap();
        assert_eq!(src.take_log().len(), 1);

        // A directory: as stat, at most two blocks.
        let a = src.open();
        assert_eq!(
            a.stored_path(if ci { "P/S011" } else { "p/S011" })
                .unwrap()
                .as_deref(),
            Some(if ci { "p/s011" } else { "p/S011" })
        );
        assert!(src.take_log().len() <= 2);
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
        assert_eq!(a.index_bytes().unwrap(), p.stats.index_bytes);
        assert_eq!(a.header().unwrap().root.length, p.stats.root_bytes);
        let bytes = std::fs::read(&p.path).unwrap();
        let sum: u64 = blocks(&bytes).iter().map(|(_, e)| e.length).sum::<u64>()
            + a.header().unwrap().root.length;
        assert_eq!(a.index_bytes().unwrap(), sum);
        let src = Src::new(bytes);
        let r = src.open();
        assert_eq!(r.index_bytes().unwrap(), p.stats.index_bytes);
        assert_eq!(src.take_log(), vec![], "index_bytes makes no request");
    }
    // An empty archive: the 8-byte root and no blocks.
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("e.corfs");
    let s = ArchiveWriter::create(&path, WriteOptions::default())
        .unwrap()
        .finish()
        .unwrap();
    let a = Archive::open_mapped(&path).unwrap();
    assert_eq!((a.index_bytes().unwrap(), s.index_bytes), (8, 8));
    assert_eq!(s.root_bytes, 8);
}
