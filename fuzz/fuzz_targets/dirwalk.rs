#![no_main]
//! `DirWalk` over a fitted root and fitted blocks with mostly-garbage key regions.
//! Input: `[dir selector] ([u16 len][table bytes])*`, the first table is the root.
use corfs_core::{DirWalk, Table};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&sel, mut rest)) = data.split_first() else {
        return;
    };
    let mut tables = Vec::new();
    while let [a, b, tail @ ..] = rest {
        let n = usize::from(u16::from_le_bytes([*a, *b])).min(tail.len());
        tables.push(corfs_fuzz::fit_table(&tail[..n]));
        rest = &tail[n..];
    }
    let Some((root_bytes, blocks)) = tables.split_first() else {
        return;
    };
    let root = Table::parse(root_bytes).unwrap();
    // A directory taken from the root's first key, or a fixed one.
    let first = root
        .cursor(0)
        .ok()
        .and_then(|mut c| c.next().ok().flatten().map(|(k, _)| k.to_vec()));
    let dir: Vec<u8> = match (sel % 4, first) {
        (1, Some(k)) => k.split(|&b| b == b'/').next().unwrap_or_default().to_vec(),
        (2, Some(k)) => k[..k.iter().rposition(|&b| b == b'/').unwrap_or(0)].to_vec(),
        (3, _) => b"a".to_vec(),
        _ => Vec::new(),
    };
    let Ok(mut walk) = DirWalk::new(&root, &dir) else {
        return;
    };
    let mut feeds = 0;
    while let Some(b) = walk.next_block() {
        assert!(b < root.len(), "next_block out of range");
        feeds += 1;
        // The documented termination bound: each feed moves strictly forward in the root.
        assert!(feeds <= root.len(), "more feeds than root entries");
        let empty = [0u8; 8];
        let block = Table::parse(blocks.get(b).map_or(&empty[..], Vec::as_slice)).unwrap();
        if walk
            .feed(&root, &block, |name, _| assert!(!name.is_empty()))
            .is_err()
        {
            break; // drivers stop at the first error
        }
    }
});
