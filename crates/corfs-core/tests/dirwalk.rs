use corfs_core::{DirWalk, Error, Extent, Table, TableBuilder};
use proptest::collection::{btree_set, vec};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

/// An in-memory archive index: root table plus blocks, addressed by root-entry index.
struct Index {
    root: Vec<u8>,
    blocks: Vec<Vec<u8>>,
}

/// Splits `paths` (sorted) into blocks of the given sizes, cycling through them.
fn build(paths: &[String], sizes: &[usize]) -> Index {
    let mut root = TableBuilder::new();
    let mut blocks = Vec::new();
    let mut rest = paths;
    let mut s = 0;
    while !rest.is_empty() {
        let size = sizes[s % sizes.len()].clamp(1, rest.len());
        s += 1;
        let (chunk, tail) = rest.split_at(size);
        rest = tail;
        let mut b = TableBuilder::new();
        for p in chunk {
            b.push(p.as_bytes(), file_extent(p)).unwrap();
        }
        let first = b.first_key().unwrap().to_vec();
        let bytes = b.finish();
        let i = blocks.len() as u64;
        root.push(
            &first,
            Extent {
                offset: 64 + i,
                length: bytes.len() as u64,
                crc32c: 0,
            },
        )
        .unwrap();
        blocks.push(bytes);
    }
    Index {
        root: root.finish(),
        blocks,
    }
}

fn file_extent(p: &str) -> Extent {
    Extent {
        offset: 64,
        length: p.len() as u64,
        crc32c: corfs_core::crc32c(p.as_bytes()),
    }
}

type Listing = Vec<(String, Option<Extent>)>;

/// Returns the listing and the number of block fetches.
fn list(ix: &Index, dir: &str) -> Result<(Listing, usize), Error> {
    let root = Table::parse(&ix.root)?;
    let mut walk = DirWalk::new(&root, dir.as_bytes())?;
    let mut out = Vec::new();
    let mut fetches = 0;
    while let Some(b) = walk.next_block() {
        fetches += 1;
        assert!(fetches <= ix.blocks.len(), "walk does not terminate");
        let block = Table::parse(&ix.blocks[b])?;
        walk.feed(&root, &block, |name, e| out.push((name.to_string(), e)))?;
    }
    Ok((out, fetches))
}

/// Naive model: children of `dir`, ordered as the archive orders them (dirs sort as `name/`).
fn model(paths: &[String], dir: &str) -> Listing {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut m: BTreeMap<String, (String, Option<Extent>)> = BTreeMap::new();
    for p in paths {
        let Some(rest) = p.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((name, _)) => m.insert(format!("{name}/"), (name.to_string(), None)),
            None => m.insert(rest.to_string(), (rest.to_string(), Some(file_extent(p)))),
        };
    }
    m.into_values().collect()
}

/// The "is a directory" recipe documented on `Table::has_prefix`; returns (answer, fetches).
fn is_dir(ix: &Index, dir: &str) -> (bool, usize) {
    let root = Table::parse(&ix.root).unwrap();
    let q = format!("{dir}/");
    if root.has_prefix(q.as_bytes()).unwrap() {
        return (true, 0);
    }
    match root.floor(q.as_bytes()).unwrap() {
        None => (false, 0),
        Some(b) => (
            Table::parse(&ix.blocks[b])
                .unwrap()
                .has_prefix(q.as_bytes())
                .unwrap(),
            1,
        ),
    }
}

/// Drops paths that would make another path a directory prefix (spec §6).
fn normalize(raw: BTreeSet<String>) -> Vec<String> {
    let all: Vec<String> = raw.into_iter().collect();
    all.iter()
        .filter(|p| {
            let d = format!("{p}/");
            !all.iter().any(|q| q.starts_with(&d))
        })
        .cloned()
        .collect()
}

/// Every directory that exists in the set, plus the root.
fn dirs(paths: &[String]) -> BTreeSet<String> {
    let mut d = BTreeSet::from([String::new()]);
    for p in paths {
        let mut at = 0;
        while let Some(j) = p[at..].find('/') {
            d.insert(p[..at + j].to_string());
            at += j + 1;
        }
    }
    d
}

fn check_all(paths: &[String], sizes: &[usize]) {
    let ix = build(paths, sizes);
    for d in dirs(paths) {
        let (got, _) = list(&ix, &d).unwrap();
        assert_eq!(got, model(paths, &d), "dir {d:?} sizes {sizes:?}");
        if !d.is_empty() {
            let (yes, fetches) = is_dir(&ix, &d);
            assert!(yes && fetches <= 1, "is_dir {d:?}");
        }
    }
    // Files and missing directories list nothing and are not directories.
    for p in paths.iter().take(20) {
        assert!(list(&ix, p).unwrap().0.is_empty());
        assert!(!is_dir(&ix, p).0);
        let missing = format!("{p}.missing");
        assert!(list(&ix, &missing).unwrap().0.is_empty());
        assert!(!is_dir(&ix, &missing).0);
    }
}

fn s(v: &[&str]) -> Vec<String> {
    let mut v: Vec<String> = v.iter().map(|x| x.to_string()).collect();
    v.sort();
    v
}

#[test]
fn prefix_like_names() {
    // '.' < '/' < '0' bytewise: `a.txt` sorts between `a` and `a/...`, `a0` right after them.
    let paths = s(&["a.txt", "a/x", "a/y/z", "a0", "ab/c", "b", "a-b/q", "a.d/e"]);
    for sizes in [&[1][..], &[2], &[3], &[1, 2], &[100]] {
        check_all(&paths, sizes);
    }
    let ix = build(&paths, &[1]);
    let names: Vec<String> = list(&ix, "")
        .unwrap()
        .0
        .into_iter()
        .map(|(n, _)| n)
        .collect();
    assert_eq!(names, ["a-b", "a.d", "a.txt", "a", "a0", "ab", "b"]);
}

#[test]
fn large_directory_spanning_many_blocks() {
    let mut paths: Vec<String> = (0..500).map(|i| format!("big/{i:04}/f")).collect();
    paths.extend((0..300).map(|i| format!("files/{i:04}.bin")));
    paths.extend(["a", "big0", "z/日本/語.txt"].map(String::from));
    paths.sort();
    check_all(&paths, &[1, 7, 3]);
    // Listing root skips the 500-entry subtree instead of walking it block by block.
    let ix = build(&paths, &[10]);
    let (got, fetches) = list(&ix, "").unwrap();
    assert_eq!(got.len(), 5);
    assert!(fetches <= 6, "{fetches}");
}

#[test]
fn empty_archive_and_invalid_dir() {
    let ix = build(&[], &[1]);
    assert!(list(&ix, "").unwrap().0.is_empty());
    let root = Table::parse(&ix.root).unwrap();
    assert!(DirWalk::new(&root, b"a/").is_err());
    assert!(DirWalk::new(&root, b"a//b").is_err());
    assert!(DirWalk::new(&root, b"\xff").is_err());
}

#[test]
fn non_utf8_name_is_an_error() {
    let mut b = TableBuilder::new();
    b.push(b"d/\xff", Extent::default()).unwrap();
    let block = b.finish();
    let mut r = TableBuilder::new();
    r.push(b"d/\xff", Extent::default()).unwrap();
    let root = r.finish();
    let root = Table::parse(&root).unwrap();
    let mut walk = DirWalk::new(&root, b"d").unwrap();
    assert_eq!(walk.next_block(), Some(0));
    let res = walk.feed(&root, &Table::parse(&block).unwrap(), |_, _| {});
    assert!(matches!(res, Err(Error::Corrupt(_))));
}

fn component() -> impl Strategy<Value = String> {
    prop::sample::select(vec![
        "a",
        "a.txt",
        "a0",
        "ab",
        "a-b",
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

proptest! {
    #![proptest_config(ProptestConfig::with_cases(200))]

    #[test]
    fn matches_naive_model(
        raw in btree_set(vec(component(), 1..6).prop_map(|c| c.join("/")), 1..120),
        sizes in vec(1usize..6, 1..5),
    ) {
        let paths = normalize(raw);
        check_all(&paths, &sizes);
        check_all(&paths, &[1]);
    }

    #[test]
    fn corrupt_blocks_never_panic_or_hang(
        raw in btree_set(vec(component(), 1..5).prop_map(|c| c.join("/")), 1..60),
        size in 1usize..5,
        muts in vec((any::<prop::sample::Index>(), any::<prop::sample::Index>(), any::<u8>()), 1..4),
        dir in prop::sample::select(vec!["", "a", "日本", "a/b"]),
    ) {
        let paths = normalize(raw);
        let mut ix = build(&paths, &[size]);
        for (b, at, v) in muts {
            let nb = ix.blocks.len();
            let blk = &mut ix.blocks[b.index(nb)];
            let i = at.index(blk.len());
            blk[i] = v;
        }
        let _ = list(&ix, dir);
    }
}
