#![no_main]
//! A valid path set split into blocks at fuzzer-chosen sizes: listing a directory
//! must equal a naive scan over all paths.
use arbitrary::{Result, Unstructured};
use corfs_core::{DirWalk, Extent, Table, TableBuilder};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeSet;

// '-' and '.' sort before '/', '0' right after it: the cases subtree skipping must get right.
const NAMES: &[&str] = &["a", "b", "a.txt", "a-", "a0", "ab", "0", "x y", "é"];

fn ext(i: usize) -> Extent {
    Extent {
        offset: 64 + i as u64,
        length: i as u64,
        crc32c: 0,
    }
}

fn run(u: &mut Unstructured) -> Result<()> {
    let mut set = BTreeSet::new();
    for _ in 0..u.int_in_range(0..=60)? {
        let depth = u.int_in_range(1..=4)?;
        let parts: Vec<&str> = (0..depth)
            .map(|_| u.choose(NAMES).copied())
            .collect::<Result<_>>()?;
        set.insert(parts.join("/"));
    }
    // Spec §6: drop paths beneath an earlier file (`a` then `a/b`); sorted order puts the file first.
    let mut paths: Vec<String> = Vec::new();
    for p in set {
        if !paths.iter().any(|q| p.starts_with(&format!("{q}/"))) {
            paths.push(p);
        }
    }
    let mut root = TableBuilder::new();
    let mut blocks = Vec::new();
    let mut rest = paths.iter().enumerate().collect::<Vec<_>>();
    while !rest.is_empty() {
        let size = u.int_in_range(1..=6)?.min(rest.len());
        let tail = rest.split_off(size);
        let mut b = TableBuilder::new();
        for (i, p) in &rest {
            b.push(p.as_bytes(), ext(*i)).unwrap();
        }
        root.push(b.first_key().unwrap(), ext(blocks.len()))
            .unwrap();
        blocks.push(b.finish());
        rest = tail;
    }
    let root_bytes = root.finish();
    let root = Table::parse(&root_bytes).unwrap();

    // The directory: root, an ancestor of some path, or a fuzzer-chosen name (maybe a file or missing).
    let dir = match (u.int_in_range(0..=2)?, paths.is_empty()) {
        (1, false) => {
            let parts: Vec<&str> = u.choose(&paths)?.split('/').collect();
            parts[..u.int_in_range(0..=parts.len() - 1)?].join("/")
        }
        (2, _) => u.choose(NAMES)?.to_string(),
        _ => String::new(),
    };
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut model: Vec<(String, Option<Extent>)> = Vec::new();
    for (i, p) in paths.iter().enumerate() {
        let Some(rest) = p.strip_prefix(&prefix) else {
            continue;
        };
        let child = match rest.split_once('/') {
            Some((name, _)) => (name.to_string(), None),
            None => (rest.to_string(), Some(ext(i))),
        };
        if model.last() != Some(&child) {
            model.push(child);
        }
    }

    let mut walk = DirWalk::new(&root, dir.as_bytes()).unwrap();
    let mut got = Vec::new();
    let mut feeds = 0;
    while let Some(b) = walk.next_block() {
        feeds += 1;
        assert!(feeds <= root.len());
        let block = Table::parse(&blocks[b]).unwrap();
        walk.feed(&root, &block, |name, e| got.push((name.to_string(), e)))
            .unwrap();
    }
    assert_eq!(got, model, "dir {dir:?} paths {paths:?}");
    Ok(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(&mut Unstructured::new(data));
});
