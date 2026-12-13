#![no_main]
//! `corfs pack --expand pmtiles`'s PMTiles reader over untrusted bytes: the header,
//! every directory and the metadata must give data or an error, never panic, loop or
//! allocate beyond what the bytes decompress to (at most `MAX_DIRECTORY_LEN` per
//! directory). Entries that pass must be what the packer relies on: ascending, no
//! tile twice, every tile within zoom 31 and its data within the data section.
//! The reader is the CLI's own module, compiled in here by path, as for `zip`. Needs
//! a real file, so each process rewrites one temp file under `fuzz/tmp/`.
#[allow(dead_code)]
#[path = "../../crates/corfs-cli/src/pmtiles.rs"]
mod pmtiles;

use libfuzzer_sys::fuzz_target;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

fn temp() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("pmtiles-{}.pmtiles", std::process::id()))
    })
}

fuzz_target!(|data: &[u8]| {
    std::fs::write(temp(), data).unwrap();
    let f = std::fs::File::open(temp()).unwrap();
    let Ok(h) = pmtiles::read_header(&f) else {
        return;
    };
    // The metadata streams; read a bounded amount (a gzip bomb is not buffered).
    if let Ok(m) = pmtiles::metadata(&f, &h) {
        let _ = m.take(1 << 20).read_to_end(&mut Vec::new());
    }
    let Ok(entries) = pmtiles::read_entries(&f, &h) else {
        return;
    };
    let mut end = 0u64;
    for (i, e) in entries.iter().enumerate() {
        assert!(e.run_length > 0 && e.length > 0);
        assert!(i == 0 || e.tile_id >= end, "tiles out of order or twice");
        end = e.end();
        assert!(end <= pmtiles::END_TILE_ID);
        assert!(e.offset + u64::from(e.length) <= h.data_length);
        let (z0, _, _) = pmtiles::zxy(e.tile_id).unwrap();
        let (z1, x, y) = pmtiles::zxy(end - 1).unwrap();
        assert!(z0 <= z1);
        assert!(u64::from(x) < 1 << z1 && u64::from(y) < 1 << z1);
    }
    let mut buf = Vec::new();
    for e in entries.iter().take(32) {
        buf.clear();
        let mut r = pmtiles::tile(&f, &h, e).unwrap();
        r.read_to_end(&mut buf).unwrap();
        assert_eq!(buf.len() as u64, u64::from(e.length));
    }
});
