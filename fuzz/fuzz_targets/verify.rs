#![no_main]
//! The local mmap reader: `verify`, `entries` and the lookup API. Needs a real file,
//! so each process rewrites one temp file under `fuzz/tmp/`. Mode byte as in `archive`.
use corfs::Archive;
use corfs_fuzz::{crawl, fix_crcs, input_path};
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

fuzz_target!(|data: &[u8]| {
    let Some((&mode, archive)) = data.split_first() else {
        return;
    };
    let mut bytes = archive.to_vec();
    if mode & 1 == 1 {
        fix_crcs(&mut bytes);
    }
    std::fs::write(temp(), &bytes).unwrap();
    let Ok(ar) = Archive::open(temp()) else {
        return;
    };
    let _ = ar.verify();
    let mut entries = ar.entries();
    let mut steps = 0;
    while let Ok(Some(_)) = entries.next() {
        steps += 1;
        assert!(
            steps <= bytes.len(),
            "entries() yields more entries than bytes"
        );
    }
    crawl(&ar, &[&input_path(data)]);
});
