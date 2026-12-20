#![no_main]
//! A sorted key set split into blocks at fuzzer-chosen sizes: a prefix scan (with an
//! optional resume point and early stop) must equal a naive filter over all keys, in
//! at most one feed per root entry.
use arbitrary::{Result, Unstructured};
use corfs_core::{Extent, PrefixScan, Table, TableBuilder};
use libfuzzer_sys::fuzz_target;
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

fn run(u: &mut Unstructured) -> Result<()> {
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
