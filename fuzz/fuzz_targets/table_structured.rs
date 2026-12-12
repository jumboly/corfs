#![no_main]
//! A valid table built from generated keys must validate and behave like a sorted
//! map; then a few byte flips from the fuzzer feed the unstructured checks.
use arbitrary::{Result, Unstructured};
use corfs_core::{Extent, Table, TableBuilder};
use libfuzzer_sys::fuzz_target;
use std::collections::BTreeMap;

/// Keys over a tiny alphabet share long prefixes; a rare long key needs 2-byte varints.
fn key(u: &mut Unstructured) -> Result<Vec<u8>> {
    const ALPHABET: &[u8] = b"ab/0.\xff";
    let len = if u.ratio(1, 16)? {
        u.int_in_range(120..=4096)?
    } else {
        u.int_in_range(1..=12)?
    };
    let fill = *u.choose(ALPHABET)?;
    (0..len)
        .map(|i| {
            if i < 12 || u.ratio(1, 64)? {
                u.choose(ALPHABET).copied()
            } else {
                Ok(fill)
            }
        })
        .collect()
}

fn run(u: &mut Unstructured) -> Result<()> {
    let mut model = BTreeMap::new();
    for _ in 0..u.int_in_range(0..=80)? {
        model.insert(
            key(u)?,
            Extent {
                offset: u.arbitrary()?,
                length: u.arbitrary()?,
                crc32c: u.arbitrary()?,
            },
        );
    }
    let mut b = TableBuilder::new();
    for (k, e) in &model {
        b.push(k, *e).unwrap();
    }
    let mut bytes = b.finish();
    let t = Table::parse(&bytes).unwrap();
    t.validate().unwrap();
    let (keys, exts): (Vec<Vec<u8>>, Vec<Extent>) = model.into_iter().unzip();
    let mut probes: Vec<Vec<u8>> = (0..8).map(|_| key(u)).collect::<Result<_>>()?;
    probes.extend(
        keys.iter()
            .flat_map(|k| [k[..k.len() - 1].to_vec(), [k.as_slice(), b"\0"].concat()]),
    );
    probes.push(Vec::new());
    corfs_fuzz::check_model(&t, &keys, &exts, &probes);
    // Mutations: (position, xor) pairs; the unstructured checks must still not panic.
    for _ in 0..u.int_in_range(0..=4)? {
        let at = u.choose_index(bytes.len())?;
        bytes[at] ^= u.int_in_range(1..=255)?;
    }
    corfs_fuzz::check_table(&bytes);
    Ok(())
}

fuzz_target!(|data: &[u8]| {
    let _ = run(&mut Unstructured::new(data));
});
