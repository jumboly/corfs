//! A collection opened by a relative manifest path keeps reading its archives after the
//! working directory changes. Its own test binary with one test, because the working
//! directory is the whole process's: no other test may run beside it.

use corfs::remote::RemoteOptions;
use corfs::{Archive, ArchiveWriter, WriteOptions};
use std::path::Path;

fn pack(dir: &Path, name: &str, path: &str, data: &[u8]) -> String {
    let file = dir.join(name);
    let mut w = ArchiveWriter::create(&file, WriteOptions::default()).unwrap();
    w.add(path, &mut &data[..]).unwrap();
    w.finish().unwrap();
    let h = *Archive::open_mapped(&file).unwrap().header().unwrap();
    format!(
        r#"{{"path": "{}", "archive": "{name}", "size": {}, "root_crc32c": {}}}"#,
        path.split('/').next().unwrap(),
        h.archive_length,
        h.root.crc32c
    )
}

#[test]
fn archives_are_found_after_the_working_directory_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let maps = tmp.path().join("maps");
    let elsewhere = tmp.path().join("elsewhere");
    std::fs::create_dir(&maps).unwrap();
    std::fs::create_dir(&elsewhere).unwrap();
    let rows = [
        pack(&maps, "a.corfs", "a/f", b"a"),
        pack(&maps, "b.corfs", "b/f", b"b"),
    ];
    let manifest = format!(
        r#"{{"format": "corfs-collection", "version": 1, "case_insensitive": false, "rows": [{}]}}"#,
        rows.join(", ")
    );
    std::fs::write(maps.join("m.corfs.json"), manifest).unwrap();

    let before = std::env::current_dir().unwrap();
    std::env::set_current_dir(tmp.path()).unwrap();
    let relative = Path::new("maps").join("m.corfs.json");
    // One archive open at a time, so reading `a` again after `b` reopens it.
    let opts = RemoteOptions {
        max_open_archives: 1,
        ..RemoteOptions::for_collection()
    };
    let opened = [
        Archive::open_collection_mapped_with(&relative, 1),
        Archive::open_collection_unmapped_with(&relative, opts),
    ];
    std::env::set_current_dir(&elsewhere).unwrap();
    let read = |a: &Archive, p: &str| a.get(p).map(|c| c.map(|c| c.into_owned()));
    let mut results = Vec::new();
    for a in &opened {
        let a = a.as_ref().unwrap();
        for p in ["a/f", "b/f", "a/f"] {
            results.push(read(a, p).map_err(|e| e.to_string()));
        }
    }
    // Restored before asserting, so a failure leaves nothing behind (the directory is
    // deleted with `tmp`).
    std::env::set_current_dir(before).unwrap();
    let want: Vec<_> = [b"a", b"b", b"a"]
        .repeat(2)
        .into_iter()
        .map(|d| Ok(Some(d.to_vec())))
        .collect();
    assert_eq!(results, want);
}
