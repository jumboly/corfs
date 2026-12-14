#![no_main]
//! `PrefixScan` over a fitted root and fitted blocks with mostly-garbage key regions.
//! Input: `[selector] ([u16 len][table bytes])*`, the first table is the root.
use corfs_core::{PrefixScan, Table};
use libfuzzer_sys::fuzz_target;
use std::ops::ControlFlow;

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
    // A prefix taken from the root's first key (a listing prefix ends in a kind byte),
    // or a fixed one; bit 2 adds a resume point, bits 3.. a stop after that many keys.
    let first = root
        .cursor(0)
        .ok()
        .and_then(|mut c| c.next().ok().flatten().map(|(k, _)| k.to_vec()));
    let prefix: Vec<u8> = match (sel % 4, first) {
        (1, Some(k)) => k[..k.len().min(2)].to_vec(),
        (2, _) => vec![0xFF],
        (3, _) => b"a/\0".to_vec(),
        _ => Vec::new(),
    };
    let resume = (sel & 4 != 0).then(|| [prefix.as_slice(), b"a\0"].concat());
    let limit = usize::from(sel >> 3).max(1);
    let Ok(mut scan) = PrefixScan::new(&root, &prefix, resume.as_deref()) else {
        return;
    };
    let mut feeds = 0;
    let mut emitted = 0;
    while let Some(b) = scan.next_block() {
        assert!(b < root.len(), "next_block out of range");
        feeds += 1;
        // The documented termination bound: each feed ends the scan or moves forward.
        assert!(feeds <= root.len(), "more feeds than root entries");
        let empty = [0u8; 8];
        let block = Table::parse(blocks.get(b).map_or(&empty[..], Vec::as_slice)).unwrap();
        let r = scan.feed(&block, |_, _| {
            emitted += 1;
            if emitted >= limit {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        });
        match r {
            Ok(ControlFlow::Break(())) => assert_eq!(scan.next_block(), None),
            Ok(ControlFlow::Continue(())) => {}
            Err(_) => break, // drivers stop at the first error
        }
    }
});
