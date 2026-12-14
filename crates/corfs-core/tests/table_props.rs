use corfs_core::{Extent, Header, Seek, Table, TableBuilder};
use proptest::collection::{btree_set, vec};
use proptest::prelude::*;
use std::collections::{BTreeMap, BTreeSet};

fn ext(i: usize) -> Extent {
    Extent {
        offset: 64 + i as u64,
        length: i as u64,
        crc32c: i as u32,
    }
}

fn build(keys: &BTreeSet<Vec<u8>>) -> Vec<u8> {
    let mut b = TableBuilder::new();
    for (i, k) in keys.iter().enumerate() {
        b.push(k, ext(i)).unwrap();
    }
    b.finish()
}

/// Keys over a tiny alphabet share long prefixes, which is what stresses prefix compression.
fn key() -> impl Strategy<Value = Vec<u8>> {
    prop_oneof![
        4 => vec(prop_oneof![Just(b'a'), Just(b'b'), Just(b'/'), Just(0xE3)], 1..24),
        1 => vec(any::<u8>(), 1..8),
        1 => (1usize..=4096).prop_map(|n| vec![b'x'; n]),
    ]
}

/// Runs every read path; only panics/hangs matter, results are ignored.
fn exercise(bytes: &[u8], probes: &[Vec<u8>]) {
    let _ = Header::parse(bytes);
    let Ok(t) = Table::parse(bytes) else { return };
    let _ = t.validate();
    for p in probes {
        let _ = t.lower_bound(p);
        let _ = t.get(p);
        let _ = t.floor(p);
        let _ = t.seek(p);
    }
    // Starts spread over the table plus out-of-range ones; each cursor is bounded by
    // len() because every successful `next` advances the index.
    let n = t.len();
    for start in [
        0,
        1,
        15,
        16,
        17,
        n / 2,
        n.saturating_sub(1),
        n,
        n + 1,
        usize::MAX,
    ] {
        if let Ok(mut c) = t.cursor(start) {
            let mut steps = 0usize;
            while let Ok(Some(_)) = c.next() {
                steps += 1;
                assert!(steps <= n, "cursor ran past len");
            }
        }
    }
}

proptest! {
    #![proptest_config(ProptestConfig::with_cases(256))]

    #[test]
    fn lookups_match_model(keys in btree_set(key(), 0..120), probes in vec(key(), 0..20)) {
        let bytes = build(&keys);
        let t = Table::parse(&bytes).unwrap();
        t.validate().unwrap();
        prop_assert_eq!(t.len(), keys.len());
        let keys: Vec<Vec<u8>> = keys.into_iter().collect();
        let model: BTreeMap<&[u8], usize> = keys.iter().map(|k| k.as_slice()).zip(0..).collect();
        let mut all = probes.clone();
        all.extend(keys.iter().cloned());
        all.extend(keys.iter().map(|k| { let mut k = k.clone(); k.push(0); k }));
        all.extend(keys.iter().map(|k| k[..k.len() - 1].to_vec()));
        for p in &all {
            let lb = model.range(p.as_slice()..).next().map_or(keys.len(), |(_, &i)| i);
            prop_assert_eq!(t.lower_bound(p).unwrap(), lb);
            prop_assert_eq!(t.get(p).unwrap(), model.get(p.as_slice()).map(|&i| ext(i)));
            let fl = model.range(..=p.as_slice()).next_back().map(|(_, &i)| i);
            prop_assert_eq!(t.floor(p).unwrap(), fl);
            let rel = match keys.get(lb) {
                Some(k) if k == p => Seek::Equal,
                Some(k) if k.starts_with(p) => Seek::Extends,
                _ => Seek::Past,
            };
            prop_assert_eq!(t.seek(p).unwrap(), (lb, rel));
        }
        for start in 0..=keys.len() {
            let mut c = t.cursor(start).unwrap();
            for (i, k) in keys.iter().enumerate().skip(start) {
                let (got, e) = c.next().unwrap().unwrap();
                prop_assert_eq!(got, k.as_slice());
                prop_assert_eq!(e, ext(i));
            }
            prop_assert!(c.next().unwrap().is_none());
        }
    }

    #[test]
    fn arbitrary_bytes_never_panic(bytes in vec(any::<u8>(), 0..600), probes in vec(key(), 0..4)) {
        exercise(&bytes, &probes);
    }

    #[test]
    fn arbitrary_table_bodies_never_panic(
        n in 0u32..80,
        body in vec(any::<u8>(), 0..2000),
        probes in vec(key(), 0..4),
    ) {
        // Forge a header whose length equation holds so the bytes reach the decoders.
        let r = n.div_ceil(16) as usize;
        let fixed = 20 * n as usize + 4 * r;
        prop_assume!(body.len() >= fixed);
        let k = (body.len() - fixed) as u32;
        let mut bytes = n.to_le_bytes().to_vec();
        bytes.extend_from_slice(&k.to_le_bytes());
        bytes.extend_from_slice(&body);
        exercise(&bytes, &probes);
    }

    #[test]
    fn mutated_tables_never_panic(
        keys in btree_set(key(), 1..80),
        muts in vec((any::<prop::sample::Index>(), any::<u8>()), 1..6),
        truncate in proptest::option::of(any::<prop::sample::Index>()),
        probes in vec(key(), 0..6),
    ) {
        let mut bytes = build(&keys);
        for (at, v) in muts {
            let at = at.index(bytes.len());
            bytes[at] = v;
        }
        if let Some(t) = truncate {
            bytes.truncate(t.index(bytes.len()));
        }
        let mut all = probes;
        all.extend(keys.into_iter().take(10));
        exercise(&bytes, &all);
    }
}
