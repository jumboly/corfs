//! `entries_in` and subtree extraction: model comparisons on random trees in both case
//! modes, proof that blocks outside the subtree are not read, and the error cases.

mod common;

use common::{Tree, blocks, dirs, pack, random_tree, read_tree, stored, swap_case};
use corfs::{Archive, Entry, Error, extract, extract_dir};
use std::fs;

/// `(path, file data or None)` of every entry an iterator yields.
fn collect(mut e: corfs::Entries<'_>) -> Vec<(String, Option<Vec<u8>>)> {
    let mut out = Vec::new();
    while let Some(x) = e.next().unwrap() {
        out.push(match x {
            Entry::File { path, data, .. } => (path.to_owned(), Some(data.to_vec())),
            Entry::Dir { path } => (path.to_owned(), None),
        });
    }
    out
}

#[test]
fn entries_in_is_entries_filtered_by_prefix() {
    for seed in 1..=8 {
        let t = random_tree(seed);
        for ci in [false, true] {
            let p = pack(&t, ci, 80);
            let a = &p.archive;
            assert!(a.block_count().unwrap() > 3);
            let all = collect(a.entries().unwrap());
            assert_eq!(collect(a.entries_in("").unwrap()), all);
            for d in dirs(&t).into_iter().filter(|d| !d.is_empty()) {
                // `a/` only: `a.txt`, `ab`, `a-`, `a b` and `a0` are not below `a`.
                // The entries' paths are stored ones: lower case when case is ignored.
                let below = format!(
                    "{}/",
                    if ci {
                        d.to_ascii_lowercase()
                    } else {
                        d.clone()
                    }
                );
                let want: Vec<_> = all
                    .iter()
                    .filter(|(p, _)| p.starts_with(&below))
                    .cloned()
                    .collect();
                assert_eq!(collect(a.entries_in(&d).unwrap()), want, "{d}");
                if ci {
                    // Any spelling of the directory, and the stored spelling comes back.
                    assert_eq!(collect(a.entries_in(&swap_case(&d)).unwrap()), want, "{d}");
                    assert_eq!(
                        collect(a.entries_in(&d.to_ascii_lowercase()).unwrap()),
                        want,
                        "{d}"
                    );
                }
            }
            // A file or a missing directory has nothing below it.
            for (path, v) in &t {
                if v.is_some() {
                    assert!(collect(a.entries_in(path).unwrap()).is_empty(), "{path}");
                }
            }
            for none in ["missing", "Deep/d0/zz", "a/missing/deeper"] {
                assert!(collect(a.entries_in(none).unwrap()).is_empty());
            }
            for bad in ["/", "a/", "/a", "a//b", "..", "a/./b"] {
                assert!(a.entries_in(bad).is_err(), "{bad}");
            }
            // In a case-sensitive archive a wrong-case directory is another directory.
            if !ci && t.contains_key("Deep") {
                assert!(collect(a.entries_in("deep").unwrap()).is_empty());
            }
        }
    }
}

/// Overwrites index block `i` with bytes that do not parse as a table. The local reader
/// does not CRC-check blocks, so this shows exactly which blocks a scan touches.
fn smash_block(path: &std::path::Path, i: usize) {
    let mut bytes = fs::read(path).unwrap();
    let e = blocks(&bytes)[i].1;
    bytes[e.offset as usize..(e.offset + e.length) as usize].fill(0xEE);
    fs::write(path, bytes).unwrap();
}

#[test]
fn entries_in_reads_only_the_subtree_blocks() {
    // Three big subtrees in a row; the middle one is read with its neighbours smashed.
    let mut t = Tree::new();
    for top in ["a", "b", "c"] {
        t.insert(top.into(), None);
        for i in 0..60 {
            t.insert(format!("{top}/f{i:02}"), Some(vec![i as u8; 3]));
        }
    }
    for ci in [false, true] {
        let p = pack(&t, ci, 128);
        let bytes = fs::read(&p.path).unwrap();
        let b = blocks(&bytes);
        let first_b = b.iter().position(|(k, _)| k.starts_with(b"b/")).unwrap();
        let last_b = b.iter().rposition(|(k, _)| k.starts_with(b"b/")).unwrap();
        // Blocks entirely before the subtree (not the one that may hold its start) and
        // entirely after it.
        // In a case-insensitive archive the stored spelling of `b` comes from its own
        // entry, `FF b FE`, near the end: that one lookup is outside the subtree.
        let b_entry = b
            .iter()
            .rposition(|(k, _)| k.as_slice() <= &b"\xffb\xfe"[..])
            .unwrap();
        let outside: Vec<usize> = (0..first_b.saturating_sub(1))
            .chain(last_b + 1..b.len())
            .filter(|&i| !ci || i != b_entry)
            .collect();
        assert!(outside.len() >= 4, "{outside:?} of {}", b.len());
        let want = collect(p.archive.entries_in("b").unwrap());
        assert_eq!(want.len(), 60);
        drop(p.archive);
        for &i in &outside {
            smash_block(&p.path, i);
        }
        let a = Archive::open_mapped(&p.path).unwrap();
        assert!(a.verify().is_err());
        assert!(
            collect_result(a.entries().unwrap()).is_err(),
            "the whole scan hits a smashed block"
        );
        assert_eq!(
            collect(a.entries_in(if ci { "B" } else { "b" }).unwrap()),
            want
        );
        assert!(collect_result(a.entries_in("a").unwrap()).is_err());
        assert!(collect_result(a.entries_in("c").unwrap()).is_err());
        // And a smashed block inside the subtree is an error, not a short listing.
        let p2 = pack(&t, ci, 128);
        drop(p2.archive);
        smash_block(&p2.path, (first_b + last_b) / 2);
        let a = Archive::open_mapped(&p2.path).unwrap();
        assert!(collect_result(a.entries_in("b").unwrap()).is_err());
    }
}

fn collect_result(mut e: corfs::Entries<'_>) -> corfs::Result<usize> {
    let mut n = 0;
    while e.next()?.is_some() {
        n += 1;
    }
    Ok(n)
}

/// `t` restricted to the subtree of `dir`, with paths relative to it.
fn subtree(t: &Tree, dir: &str) -> Tree {
    if dir.is_empty() {
        return t.clone();
    }
    let below = format!("{dir}/");
    t.iter()
        .filter_map(|(p, v)| Some((p.strip_prefix(&below)?.to_owned(), v.clone())))
        .collect()
}

#[test]
fn extract_dir_is_the_filtered_full_extraction() {
    for seed in [2, 7] {
        let t = random_tree(seed);
        for ci in [false, true] {
            let p = pack(&t, ci, 80);
            let a = &p.archive;
            let full = p.tmp.path().join("full");
            assert_eq!(extract(a, &full).unwrap(), a.file_count().unwrap());
            let full_tree = read_tree(&full);
            assert_eq!(full_tree, stored(&t, ci));
            for (i, d) in dirs(&t).iter().enumerate() {
                let out = p.tmp.path().join(format!("sub{i}"));
                let asked = if ci { swap_case(d) } else { d.clone() };
                let n = extract_dir(a, &asked, &out).unwrap();
                let got = read_tree(&out);
                // `diff -r full/<d> sub`, empty directories included.
                let d_stored = if ci {
                    d.to_ascii_lowercase()
                } else {
                    d.clone()
                };
                assert_eq!(got, subtree(&full_tree, &d_stored), "{d}");
                assert_eq!(n as usize, got.values().filter(|v| v.is_some()).count());
            }
        }
    }
}

#[test]
fn extract_dir_rejects_files_missing_dirs_and_used_outputs() {
    let t = random_tree(4);
    let p = pack(&t, false, 80);
    let a = &p.archive;
    let out = p.tmp.path().join("out");
    let file = t.iter().find(|(_, v)| v.is_some()).unwrap().0;
    for (dir, why) in [
        (file.as_str(), "not a directory"),
        ("missing", "no such directory"),
        ("Deep/d0/nope", "no such directory"),
        ("deep", "no such directory"),
    ] {
        let err = extract_dir(a, dir, &out).unwrap_err();
        assert!(matches!(err, Error::InvalidInput(_)), "{dir}: {err:?}");
        assert!(err.to_string().contains(why), "{dir}: {err}");
        assert!(!out.exists(), "{dir}: the output is not touched");
    }
    assert!(matches!(
        extract_dir(a, "a//b", &out),
        Err(Error::Format(_))
    ));
    // The same rules for the output as `extract`.
    fs::create_dir(&out).unwrap();
    fs::write(out.join("x"), b"").unwrap();
    assert!(extract_dir(a, "Deep", &out).is_err());
    assert_eq!(fs::read_dir(&out).unwrap().count(), 1);
    // An empty directory comes out as an empty output directory.
    let e = p.tmp.path().join("e");
    assert_eq!(extract_dir(a, "empty", &e).unwrap(), 0);
    assert_eq!(fs::read_dir(&e).unwrap().count(), 0);
    // The 12-level chain: everything below `Deep/d0/d1`, relative to it.
    let d = p.tmp.path().join("d");
    assert_eq!(extract_dir(a, "Deep/d0/d1", &d).unwrap(), 1);
    let chain: String = (2..11).map(|i| format!("d{i}/")).collect();
    assert_eq!(fs::read(d.join(format!("{chain}d11"))).unwrap(), b"bottom");
    assert!(d.join(format!("{chain}d11.empty")).is_dir());
}
