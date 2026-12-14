use corfs_core::{
    Error, Extent, Kind, PrefixScan, Table, TableBuilder, entry_key, find_block, find_in_block,
    listing_prefix, query_key,
};
use proptest::collection::{btree_set, vec};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};
use std::ops::ControlFlow;

/// An in-memory archive index: root table plus blocks, addressed by root-entry index.
struct Index {
    root: Vec<u8>,
    blocks: Vec<Vec<u8>>,
}

fn ext(k: &[u8]) -> Extent {
    Extent {
        offset: 64,
        length: k.len() as u64,
        crc32c: corfs_core::crc32c(k),
    }
}

/// Splits sorted `keys` into blocks of the given sizes, cycling through them.
fn build(keys: &[Vec<u8>], sizes: &[usize]) -> Index {
    let mut root = TableBuilder::new();
    let mut blocks = Vec::new();
    let mut rest = keys;
    let mut s = 0;
    while !rest.is_empty() {
        let size = sizes[s % sizes.len()].clamp(1, rest.len());
        s += 1;
        let (chunk, tail) = rest.split_at(size);
        rest = tail;
        let mut b = TableBuilder::new();
        for k in chunk {
            b.push(k, ext(k)).unwrap();
        }
        let first = b.first_key().unwrap().to_vec();
        let bytes = b.finish();
        root.push(&first, Extent::default()).unwrap();
        blocks.push(bytes);
    }
    Index {
        root: root.finish(),
        blocks,
    }
}

/// Runs a scan, stopping after `limit` keys; returns the keys (prefix re-attached) and
/// the number of feeds, asserting the documented bound of one feed per root entry.
fn scan(
    ix: &Index,
    prefix: &[u8],
    resume: Option<&[u8]>,
    limit: usize,
) -> Result<(Vec<Vec<u8>>, usize), Error> {
    let root = Table::parse(&ix.root)?;
    let mut s = PrefixScan::new(&root, prefix, resume)?;
    let mut out = Vec::new();
    let mut feeds = 0;
    while let Some(b) = s.next_block() {
        feeds += 1;
        assert!(feeds <= root.len(), "more feeds than root entries");
        let block = Table::parse(&ix.blocks[b])?;
        let flow = s.feed(&block, |rest, e| {
            let k = [prefix, rest].concat();
            assert_eq!(e, ext(&k));
            out.push(k);
            if out.len() >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })?;
        if flow.is_break() {
            assert_eq!(s.next_block(), None, "a stopped scan is over");
        }
    }
    Ok((out, feeds))
}

fn model(keys: &[Vec<u8>], prefix: &[u8], resume: Option<&[u8]>, limit: usize) -> Vec<Vec<u8>> {
    let start = resume.unwrap_or(prefix);
    keys.iter()
        .filter(|k| k.starts_with(prefix) && k.as_slice() >= start)
        .take(limit)
        .cloned()
        .collect()
}

/// The entry keys of a tree given as file paths plus (possibly empty) directories:
/// every ancestor directory gets its entry (spec §6.3).
fn tree_keys(files: &[String], empty_dirs: &[String]) -> (Vec<Vec<u8>>, BTreeSet<String>) {
    let mut dirs: BTreeSet<String> = empty_dirs.iter().cloned().collect();
    for p in files.iter().chain(empty_dirs) {
        for (i, _) in p.match_indices('/') {
            dirs.insert(p[..i].to_owned());
        }
    }
    let mut keys: BTreeSet<Vec<u8>> = files
        .iter()
        .map(|p| entry_key(Kind::File, p.as_bytes(), false))
        .collect();
    keys.extend(
        dirs.iter()
            .map(|d| entry_key(Kind::Dir, d.as_bytes(), false)),
    );
    (keys.into_iter().collect(), dirs)
}

/// Children of `dir` as (name, is_dir): files by name, then directories by name.
fn model_listing(files: &[String], dirs: &BTreeSet<String>, dir: &str) -> Vec<(String, bool)> {
    let child = |p: &String| -> Option<String> {
        let rest = if dir.is_empty() {
            p.as_str()
        } else {
            p.strip_prefix(dir)?.strip_prefix('/')?
        };
        (!rest.contains('/')).then(|| rest.to_owned())
    };
    let f: BTreeSet<String> = files.iter().filter_map(child).collect();
    let d: BTreeSet<String> = dirs.iter().filter_map(child).collect();
    f.into_iter()
        .map(|n| (n, false))
        .chain(d.into_iter().map(|n| (n, true)))
        .collect()
}

/// Lists `dir` the way the readers do: two prefix scans, files then directories.
fn listing(ix: &Index, dir: &str) -> (Vec<(String, bool)>, usize) {
    let mut out = Vec::new();
    let mut feeds = 0;
    for kind in [Kind::File, Kind::Dir] {
        let prefix = listing_prefix(kind, dir.as_bytes(), false);
        let (keys, f) = scan(ix, &prefix, None, usize::MAX).unwrap();
        feeds += f;
        for k in keys {
            let name = String::from_utf8(k[prefix.len()..].to_vec()).unwrap();
            out.push((name, kind == Kind::Dir));
        }
    }
    (out, feeds)
}

fn check_tree(files: &[String], empty_dirs: &[String], sizes: &[usize]) {
    let (keys, dirs) = tree_keys(files, empty_dirs);
    let ix = build(&keys, sizes);
    for d in dirs.iter().chain([&String::new()]) {
        let (got, _) = listing(&ix, d);
        assert_eq!(
            got,
            model_listing(files, &dirs, d),
            "dir {d:?} sizes {sizes:?}"
        );
    }
    // A file or a missing directory lists nothing.
    for p in files.iter().take(10) {
        assert!(listing(&ix, p).0.is_empty(), "{p}");
        assert!(listing(&ix, &format!("{p}.missing")).0.is_empty());
    }
}

fn strings(v: &[&str]) -> Vec<String> {
    v.iter().map(|s| s.to_string()).collect()
}

#[test]
fn names_that_are_prefixes_of_each_other() {
    // '-', '.' and ' ' sort before '/', '0' right after it.
    let files = strings(&[
        "a",
        "a.txt",
        "a0",
        "ab",
        "a b",
        "a-b",
        "d/a.txt",
        "d/a/x",
        "d/a0/y",
        "d/ab",
        "d/a.d/e",
        "日本/語.txt",
        "日本語",
        "日本/a",
    ]);
    // `a` is a file at the root and a directory in `d`; also an empty `d/a-` and `日本/空`.
    let empty = strings(&["d/a-", "日本/空", "e"]);
    for sizes in [&[1][..], &[2], &[3], &[1, 2], &[100]] {
        check_tree(&files, &empty, sizes);
    }
    let (keys, _) = tree_keys(&files, &empty);
    let ix = build(&keys, &[1]);
    let names: Vec<String> = listing(&ix, "d").0.into_iter().map(|(n, _)| n).collect();
    assert_eq!(names, ["a.txt", "ab", "a", "a-", "a.d", "a0"]);
}

#[test]
fn directory_spanning_many_blocks() {
    let mut files: Vec<String> = (0..500).map(|i| format!("big/{i:04}/f")).collect();
    files.extend((0..300).map(|i| format!("big/{i:04}.bin")));
    files.extend(strings(&["a", "big0", "z/日本/語.txt"]));
    check_tree(&files, &strings(&["big/empty"]), &[1, 7, 3]);
    // Listing `big` reads only the blocks holding its 300 files and 501 directory names,
    // never the 500 subtrees in between.
    let (keys, _) = tree_keys(&files, &strings(&["big/empty"]));
    let ix = build(&keys, &[10]);
    let (got, feeds) = listing(&ix, "big");
    assert_eq!(got.len(), 801);
    assert!(feeds <= 801 / 10 + 4, "{feeds}");
}

#[test]
fn empty_index_and_bad_resume() {
    let ix = build(&[], &[1]);
    assert!(listing(&ix, "").0.is_empty());
    let root = Table::parse(&ix.root).unwrap();
    assert!(PrefixScan::new(&root, b"b", Some(b"a")).is_err());
    let keys = vec![b"a".to_vec(), b"b".to_vec()];
    let ix = build(&keys, &[1]);
    // A resume point past everything with the prefix lists nothing, without fetching.
    let root = Table::parse(&ix.root).unwrap();
    let s = PrefixScan::new(&root, b"a", Some(b"b")).unwrap();
    assert_eq!(s.next_block(), None);
}

/// A block whose root key is past the prefix is never asked for: the scan ends with the
/// last block that starts at or before the range's end, also when the range ends
/// exactly at a block boundary or holds the very last key.
#[test]
fn scan_ends_before_a_block_past_the_prefix() {
    let keys: Vec<Vec<u8>> = ["a", "b/e", "b/f", "c/f"]
        .iter()
        .map(|k| k.as_bytes().to_vec())
        .collect();
    let ix = build(&keys, &[1]);
    // `a`'s block (where `b/` would be), then `b/e` and `b/f`; not `c/f`.
    assert_eq!(
        scan(&ix, b"b/", None, usize::MAX).unwrap(),
        (keys[1..3].to_vec(), 3)
    );
    // Exactly a root key: its block only.
    assert_eq!(
        scan(&ix, b"b/f", None, usize::MAX).unwrap(),
        (keys[2..3].to_vec(), 1)
    );
    // The last block, after the one where `c` itself would be (`b/f`'s).
    assert_eq!(
        scan(&ix, b"c", None, usize::MAX).unwrap(),
        (keys[3..].to_vec(), 2)
    );
    // A prefix before every key: nothing to read.
    assert_eq!(scan(&ix, b"0", None, usize::MAX).unwrap(), (vec![], 0));
    // A prefix with nothing in it, between two blocks: only the block where it would be.
    assert_eq!(scan(&ix, b"b/0", None, usize::MAX).unwrap(), (vec![], 1));
    // All-FF prefixes have no successor: the scan may run to the last block.
    let ff = vec![vec![0xFF], vec![0xFF, 0xFF, 1], vec![0xFF, 0xFF, 0xFF]];
    let ix = build(&ff, &[1]);
    assert_eq!(
        scan(&ix, &[0xFF, 0xFF], None, usize::MAX).unwrap(),
        (ff[1..].to_vec(), 3)
    );
}

#[test]
fn resume_and_stop_match_model() {
    let files: Vec<String> = (0..200).map(|i| format!("d/{:03}", i * 7 % 200)).collect();
    let (keys, _) = tree_keys(&files, &[]);
    let ix = build(&keys, &[3, 1, 5]);
    let prefix = listing_prefix(Kind::File, b"d", false);
    for at in [0, 1, 15, 16, 17, 100, 198, 199] {
        // Continue after the `at`-th name: resume at `key + [0]`.
        let mut resume = keys[at].clone();
        resume.push(0);
        for limit in [1, 2, 50, usize::MAX] {
            let (got, _) = scan(&ix, &prefix, Some(&resume), limit).unwrap();
            assert_eq!(
                got,
                model(&keys, &prefix, Some(&resume), limit),
                "{at} {limit}"
            );
        }
    }
}

fn component() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "a",
        "a.txt",
        "a0",
        "ab",
        "a-b",
        "a b",
        "b",
        "日本",
        "日本語",
        "x.y",
        "z",
        "0",
        "_",
    ])
    .prop_map(String::from)
}

fn ci_component() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "a", "A", "ab", "aB", "Ab", "a.b", "A-b", "b", "É", "é", "Ｚ",
    ])
    .prop_map(String::from)
}

fn raw_key() -> impl Strategy<Value = Vec<u8>> {
    vec(
        prop::sample::select(vec![0u8, 0xFF, b'/', b'a', b'b', 0xE3]),
        1..8,
    )
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn listings_match_naive_model(
        raw in btree_set(vec(component(), 1..5).prop_map(|c| c.join("/")), 1..80),
        empty in btree_set(vec(component(), 1..4).prop_map(|c| c.join("/")), 0..6),
        sizes in vec(1usize..6, 1..5),
    ) {
        // Drop paths beneath a file and directories that are files (spec §6.3).
        let all: Vec<String> = raw.into_iter().collect();
        let under = |p: &str, q: &str| p.starts_with(q) && p.as_bytes().get(q.len()) == Some(&b'/');
        let files: Vec<String> = all.iter().filter(|p| !all.iter().any(|q| under(q, p))).cloned().collect();
        let empty: Vec<String> = empty.into_iter()
            .filter(|d| !files.iter().any(|f| f == d || under(d, f)))
            .collect();
        check_tree(&files, &empty, &sizes);
        check_tree(&files, &empty, &[1]);
    }

    #[test]
    fn case_insensitive_lookups_match_model(
        raw in btree_set(vec(ci_component(), 1..4).prop_map(|c| c.join("/")), 1..40),
        sizes in vec(1usize..5, 1..4),
        flips in vec(any::<bool>(), 8),
    ) {
        // One spelling per folded path, and no path below a file (spec §6.3, §6.4).
        let mut by_fold = BTreeMap::new();
        for p in raw {
            by_fold.entry(p.to_ascii_lowercase()).or_insert(p);
        }
        let all: Vec<String> = by_fold.keys().cloned().collect();
        let under = |p: &str, q: &str| p.starts_with(q) && p.as_bytes().get(q.len()) == Some(&b'/');
        let files: Vec<&String> = by_fold
            .iter()
            .filter(|(f, _)| !all.iter().any(|q| under(q, f)))
            .map(|(_, p)| p)
            .collect();
        let mut keys: Vec<Vec<u8>> = files
            .iter()
            .map(|p| entry_key(Kind::File, p.as_bytes(), true))
            .collect();
        keys.sort();
        let ix = build(&keys, &sizes);
        let root = Table::parse(&ix.root).unwrap();
        for p in &files {
            // A random case variant of the path.
            let q: String = p
                .chars()
                .zip(flips.iter().cycle())
                .map(|(c, &up)| if up { c.to_ascii_uppercase() } else { c.to_ascii_lowercase() })
                .collect();
            let qk = query_key(Kind::File, q.as_bytes(), true);
            let b = find_block(&root, &qk, true).unwrap().expect("block");
            let block = Table::parse(&ix.blocks[b]).unwrap();
            let (i, _) = find_in_block(&block, &qk, true).unwrap().expect("entry");
            let mut c = block.cursor(i).unwrap();
            let k = c.next().unwrap().unwrap().0.to_vec();
            prop_assert_eq!(k, entry_key(Kind::File, p.as_bytes(), true));
        }
    }

    #[test]
    fn raw_scans_match_model(
        keys in btree_set(raw_key(), 0..60),
        prefix in vec(prop::sample::select(vec![0u8, 0xFF, b'/', b'a']), 0..3),
        resume in proptest::option::of(raw_key()),
        sizes in vec(1usize..5, 1..4),
        limit in 1usize..80,
    ) {
        let keys: Vec<Vec<u8>> = keys.into_iter().collect();
        let ix = build(&keys, &sizes);
        let resume = resume.map(|r| [prefix.as_slice(), &r].concat());
        let (got, _) = scan(&ix, &prefix, resume.as_deref(), limit).unwrap();
        prop_assert_eq!(got, model(&keys, &prefix, resume.as_deref(), limit));
    }

    #[test]
    fn corrupt_blocks_never_panic_or_hang(
        keys in btree_set(raw_key(), 1..60),
        size in 1usize..5,
        muts in vec((any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<u8>()), 1..4),
        prefix in vec(prop::sample::select(vec![0u8, 0xFF, b'/', b'a']), 0..3),
    ) {
        let keys: Vec<Vec<u8>> = keys.into_iter().collect();
        let mut ix = build(&keys, &[size]);
        for (b, at, v) in muts {
            let nb = ix.blocks.len();
            let blk = &mut ix.blocks[b.index(nb)];
            let i = at.index(blk.len());
            blk[i] = v;
        }
        let root = Table::parse(&ix.root).unwrap();
        let mut s = PrefixScan::new(&root, &prefix, None).unwrap();
        let mut feeds = 0;
        while let Some(b) = s.next_block() {
            feeds += 1;
            prop_assert!(feeds <= root.len());
            let Ok(block) = Table::parse(&ix.blocks[b]) else { break };
            if s.feed(&block, |_, _| ControlFlow::<()>::Continue(())).is_err() {
                break;
            }
        }
    }
}

/// Case-insensitive search (spec §6.4): the wanted key only starts with the query, so
/// with any block split it may be the first key of the next block.
#[test]
fn case_insensitive_find_across_blocks() {
    let paths = [
        "A",
        "AB",
        "a.b",
        "Abc/X",
        "abc/y",
        "b",
        "Bc",
        "日本/É",
        "日本/é",
    ];
    let mut keys: Vec<Vec<u8>> = paths
        .iter()
        .map(|p| entry_key(Kind::File, p.as_bytes(), true))
        .collect();
    keys.sort();
    keys.dedup();
    for sizes in [&[1][..], &[2], &[3, 1], &[100]] {
        let ix = build(&keys, sizes);
        let root = Table::parse(&ix.root).unwrap();
        let find = |p: &str| -> Option<Vec<u8>> {
            let q = query_key(Kind::File, p.as_bytes(), true);
            let b = find_block(&root, &q, true).unwrap()?;
            let block = Table::parse(&ix.blocks[b]).unwrap();
            let (i, e) = find_in_block(&block, &q, true).unwrap()?;
            let mut c = block.cursor(i).unwrap();
            let (k, e2) = c.next().unwrap().unwrap();
            assert_eq!(e, e2);
            Some(k.to_vec())
        };
        for p in paths {
            let want = entry_key(Kind::File, p.as_bytes(), true);
            for q in [p.to_owned(), p.to_ascii_lowercase(), p.to_ascii_uppercase()] {
                assert_eq!(find(&q), Some(want.clone()), "{q} {sizes:?}");
            }
        }
        for miss in ["", "a.", "abc", "c", "日本/e", "日本", "Ａ"] {
            assert_eq!(find(miss), None, "{miss} {sizes:?}");
        }
    }
}
