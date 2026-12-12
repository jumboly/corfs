#![no_main]
//! `plan_ranges` on arbitrary extents and limits: no panic, and every non-empty extent
//! lies whole in exactly one range of a sorted, disjoint plan.
use corfs::Extent;
use corfs::remote::plan_ranges;
use libfuzzer_sys::fuzz_target;

fuzz_target!(|input: (Vec<(u64, u64)>, u64, u64)| {
    let (raw, max_gap, max_len) = input;
    let exts: Vec<Extent> = raw
        .iter()
        .map(|&(offset, length)| Extent {
            offset,
            length,
            crc32c: 0,
        })
        .collect();
    let Ok(plan) = plan_ranges(&exts, max_gap, max_len) else {
        assert!(exts.iter().any(|e| e.end().is_none()));
        return;
    };
    let mut seen = vec![0u8; exts.len()];
    let mut prev_end = 0u64;
    for (k, r) in plan.iter().enumerate() {
        let end = r.offset.checked_add(r.len).unwrap();
        assert!(r.len > 0 && (k == 0 || r.offset >= prev_end));
        prev_end = end;
        for &m in &r.members {
            seen[m] += 1;
            assert!(exts[m].offset >= r.offset && exts[m].end().unwrap() <= end);
        }
    }
    assert!(
        exts.iter()
            .zip(seen)
            .all(|(e, n)| n == u8::from(e.length > 0))
    );
});
