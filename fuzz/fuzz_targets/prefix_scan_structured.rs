#![no_main]
//! A sorted key set split into blocks at fuzzer-chosen sizes: a prefix scan (with an
//! optional resume point and early stop) must equal a naive filter over all keys, in
//! at most one feed per root entry. The other mode builds a case-insensitive index
//! (spec §6.4) from mixed-case paths and checks lookups in random case variants,
//! including keys that start a block, against a model (the §5 global lower_bound).
use arbitrary::{Result, Unstructured};
use corfs_core::{
    Extent, Kind, PrefixScan, Table, TableBuilder, entry_key, find_block, find_in_block, query_key,
};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;
use std::collections::BTreeSet;
use std::ops::ControlFlow;

// Kind bytes, the separator and letters (one a UTF-8 lead byte): what listings hinge on.
const ALPHABET: &[u8] = &[0x00, 0xFF, b'/', b'.', b'a', b'b', 0xE3];

fn ext(i: usize) -> Extent {
    Extent {
        offset: 64 + i as u64,
        length: i as u64,
        crc32c: 0,
    }
}

fn bytes(u: &mut Unstructured, max: usize) -> Result<Vec<u8>> {
    (0..u.int_in_range(0..=max)?)
        .map(|_| u.choose(ALPHABET).copied())
        .collect()
}

/// Splits sorted `keys` into blocks of fuzzer-chosen sizes: (root, blocks).
fn split(u: &mut Unstructured, keys: &[Vec<u8>]) -> Result<(Vec<u8>, Vec<Vec<u8>>)> {
    let mut root = TableBuilder::new();
    let mut blocks = Vec::new();
    let mut at = 0;
    while at < keys.len() {
        let size = u.int_in_range(1..=6)?.min(keys.len() - at);
        let mut b = TableBuilder::new();
        for (i, k) in keys.iter().enumerate().skip(at).take(size) {
            b.push(k, ext(i)).unwrap();
        }
        root.push(b.first_key().unwrap(), ext(blocks.len()))
            .unwrap();
        blocks.push(b.finish());
        at += size;
    }
    Ok((root.finish(), blocks))
}

const NAMES: &[&str] = &[
    "a", "A", "ab", "aB", "Ab", "a.b", "A-b", "b", "É", "é", "Ｚ", "z0",
];

fn case_insensitive(u: &mut Unstructured) -> Result<()> {
    // Mixed-case paths, one spelling per folded path, none below a file.
    let mut by_fold: BTreeMap<String, String> = BTreeMap::new();
    for _ in 0..u.int_in_range(0..=40)? {
        let depth = u.int_in_range(1..=3)?;
        let parts: Vec<&str> = (0..depth)
            .map(|_| u.choose(NAMES).copied())
            .collect::<Result<_>>()?;
        let p = parts.join("/");
        by_fold.entry(p.to_ascii_lowercase()).or_insert(p);
    }
    let folded: Vec<String> = by_fold.keys().cloned().collect();
    let under = |p: &str, q: &str| p.starts_with(q) && p.as_bytes().get(q.len()) == Some(&b'/');
    by_fold.retain(|f, _| !folded.iter().any(|q| under(q, f)));
    let mut keys: Vec<Vec<u8>> = by_fold
        .values()
        .map(|p| entry_key(Kind::File, p.as_bytes(), true))
        .collect();
    keys.sort();
    let (root_bytes, blocks) = split(u, &keys)?;
    let root = Table::parse(&root_bytes).unwrap();
    let find = |q: &str| -> Option<Vec<u8>> {
        let qk = query_key(Kind::File, q.as_bytes(), true);
        let b = find_block(&root, &qk, true).unwrap()?;
        let block = Table::parse(&blocks[b]).unwrap();
        let (i, _) = find_in_block(&block, &qk, true).unwrap()?;
        let mut c = block.cursor(i).unwrap();
        Some(c.next().unwrap().unwrap().0.to_vec())
    };
    // Every path in a random case variant, plus probes that may or may not exist.
    let mut probes: Vec<String> = by_fold.values().cloned().collect();
    for _ in 0..8 {
        let parts: Vec<&str> = (0..u.int_in_range(1..=3)?)
            .map(|_| u.choose(NAMES).copied())
            .collect::<Result<_>>()?;
        probes.push(parts.join("/"));
    }
    for p in probes {
        let q: String = p
            .chars()
            .map(|c| match u.arbitrary::<bool>() {
                Ok(true) => c.to_ascii_uppercase(),
                _ => c.to_ascii_lowercase(),
            })
            .collect();
        let want = by_fold
            .get(&q.to_ascii_lowercase())
            .map(|p| entry_key(Kind::File, p.as_bytes(), true));
        assert_eq!(find(&q), want, "{q:?} in {:?}", by_fold.values());
    }
    Ok(())
}

fn run(u: &mut Unstructured) -> Result<()> {
    if u.arbitrary()? {
        return case_insensitive(u);
    }
    let mut set = BTreeSet::new();
    for _ in 0..u.int_in_range(0..=80)? {
        let mut k = bytes(u, 7)?;
        k.push(*u.choose(ALPHABET)?);
        set.insert(k);
    }
    let keys: Vec<Vec<u8>> = set.into_iter().collect();
    let (root_bytes, blocks) = split(u, &keys)?;
    let root = Table::parse(&root_bytes).unwrap();

    // A prefix of some key (so it usually matches), or arbitrary.
    let prefix = if !keys.is_empty() && u.arbitrary()? {
        let k = u.choose(&keys)?;
        k[..u.int_in_range(0..=k.len())?].to_vec()
    } else {
        bytes(u, 3)?
    };
    let resume = if u.arbitrary()? {
        Some([prefix.as_slice(), &bytes(u, 3)?].concat())
    } else {
        None
    };
    let limit = u.int_in_range(1..=100)?;
    let start = resume.as_deref().unwrap_or(&prefix);
    let model: Vec<(Vec<u8>, Extent)> = keys
        .iter()
        .enumerate()
        .filter(|(_, k)| k.starts_with(&prefix) && k.as_slice() >= start)
        .take(limit)
        .map(|(i, k)| (k.clone(), ext(i)))
        .collect();

    let mut scan = PrefixScan::new(&root, &prefix, resume.as_deref()).unwrap();
    let mut got = Vec::new();
    let mut feeds = 0;
    while let Some(b) = scan.next_block() {
        feeds += 1;
        assert!(feeds <= root.len());
        let block = Table::parse(&blocks[b]).unwrap();
        let flow = scan.feed(&block, |rest, e| {
            got.push(([prefix.as_slice(), rest].concat(), e));
            if got.len() >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        if flow.unwrap().is_break() {
            assert_eq!(scan.next_block(), None, "a stopped scan is over");
        }
    }
    assert_eq!(
        got, model,
        "prefix {prefix:?} resume {resume:?} keys {keys:?}"
    );
    Ok(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(&mut Unstructured::new(data));
});
