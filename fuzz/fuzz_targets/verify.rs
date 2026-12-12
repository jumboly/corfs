#![no_main]
//! The local mmap reader: `verify`, `entries`, `entries_in` and the lookup API. Needs a
//! real file, so each process rewrites one temp file under `fuzz/tmp/`. Mode byte as in
//! `archive`.
use corfs::{Archive, Entry, Found, ListKinds, Metadata};
use corfs_fuzz::{Reader, crawl, fix_crcs, input_path};
use libfuzzer_sys::fuzz_target;
use std::path::PathBuf;
use std::sync::OnceLock;

fn temp() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("verify-{}.corfs", std::process::id()))
    })
}

/// `(path, extent or None for a directory)` of every entry, or `None` on an error;
/// bounded by `limit` entries.
fn collect(mut e: corfs::Entries<'_>, limit: usize) -> Option<Vec<(String, Option<corfs::Extent>)>> {
    let mut out = Vec::new();
    loop {
        match e.next() {
            Ok(Some(Entry::File { path, extent, .. })) => out.push((path.to_owned(), Some(extent))),
            Ok(Some(Entry::Dir { path })) => out.push((path.to_owned(), None)),
            Ok(None) => return Some(out),
            Err(_) => return None,
        }
        assert!(out.len() <= limit, "a scan yields more entries than bytes");
    }
}

fuzz_target!(|data: &[u8]| {
    let Some((&mode, archive)) = data.split_first() else {
        return;
    };
    let mut bytes = archive.to_vec();
    if mode & 1 == 1 {
        fix_crcs(&mut bytes, mode & 2 != 0);
    }
    std::fs::write(temp(), &bytes).unwrap();
    let Ok(ar) = Archive::open(temp()) else {
        return;
    };
    let _ = ar.index_bytes();
    let verified = ar.verify().is_ok();
    let path = input_path(data);
    let all = collect(ar.entries(), bytes.len());
    assert!(all.is_some() || !verified, "entries() fails on a verified archive");
    let ci = ar.header().case_insensitive;
    let fold = |s: &str| if ci { s.to_ascii_lowercase() } else { s.to_owned() };

    // Subtrees: of the input-derived path, and of the first directories seen.
    let mut subtrees = vec![path.clone(), "a".into(), String::new()];
    if let Some(all) = &all {
        subtrees.extend(all.iter().filter(|(_, e)| e.is_none()).take(8).map(|(p, _)| p.clone()));
    }
    for dir in &subtrees {
        let Ok(e) = ar.entries_in(dir) else {
            continue;
        };
        let got = collect(e, bytes.len());
        if !verified {
            continue;
        }
        let all = all.as_ref().expect("verified");
        // Exactly the entries below `dir`, in the same order, with the same paths.
        let below = format!("{}/", fold(dir));
        let want: Vec<_> = all
            .iter()
            .filter(|(p, _)| dir.is_empty() || fold(p).starts_with(&below))
            .cloned()
            .collect();
        assert_eq!(got.as_ref(), Some(&want), "entries_in({dir:?})");
    }

    if let (true, Some(all)) = (verified, &all) {
        for (p, extent) in all.iter().take(64) {
            // Every entry is found again by its path, with its stored path and extent.
            let asked = if ci { p.to_ascii_uppercase() } else { p.clone() };
            let found = ar.lookup(&asked).unwrap().unwrap_or_else(|| panic!("{p}"));
            assert_eq!(found.path(), p);
            match (found, extent) {
                (Found::File { extent: e, .. }, Some(want)) => {
                    assert_eq!(e, *want, "{p}");
                    assert_eq!(ar.get(p).unwrap().map(<[u8]>::len), Some(e.length as usize));
                }
                (Found::Dir { .. }, None) => {
                    assert_eq!(ar.metadata(p).unwrap(), Some(Metadata::Dir), "{p}")
                }
                (f, e) => panic!("{p}: {f:?} vs {e:?}"),
            }
        }
        // Paging: resuming after each entry of a listing yields the rest of it, for
        // every kind.
        for (dir, _) in all.iter().filter(|(_, e)| e.is_none()).take(4).chain([(String::new(), None)].iter()) {
            let Some(list) = Reader::read_dir(&ar, dir) else {
                panic!("read_dir({dir:?}) fails on a verified archive");
            };
            for (i, e) in list.iter().enumerate().take(16) {
                let rest = &list[i + 1..];
                let got = ar.by_kind(dir, ListKinds::All, Some((&e.name, e.kind)));
                assert_eq!(got.as_deref(), Some(rest), "{dir} after {}", e.name);
                let dirs: Vec<_> = rest.iter().filter(|x| x.kind == Metadata::Dir).cloned().collect();
                let got = ar.by_kind(dir, ListKinds::Dirs, Some((&e.name, e.kind)));
                assert_eq!(got, Some(dirs), "{dir} dirs after {}", e.name);
            }
        }
    }
    crawl(&ar, &[&path]);
});
