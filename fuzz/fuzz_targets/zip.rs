#![no_main]
//! `corfs pack --expand zip`'s ZIP reader over untrusted bytes: reading the central
//! directory and every entry must return data or an error, never panic, loop or
//! allocate beyond the file's size, and an entry must never yield more bytes than it
//! declares (a "ZIP bomb" stops at its declared size), nor end early without an error.
//! The reader is the CLI's own module, compiled in here by path: the CLI is a binary
//! crate, and the reader is not public API. Needs a real file, so each process
//! rewrites one temp file under `fuzz/tmp/`.
#[allow(dead_code)]
#[path = "../../crates/corfs-cli/src/zip.rs"]
mod zip;

use libfuzzer_sys::fuzz_target;
use std::io::Read;
use std::path::PathBuf;
use std::sync::OnceLock;

fn temp() -> &'static PathBuf {
    static PATH: OnceLock<PathBuf> = OnceLock::new();
    PATH.get_or_init(|| {
        let dir = PathBuf::from(env!("CARGO_MANIFEST_DIR")).join("tmp");
        std::fs::create_dir_all(&dir).unwrap();
        dir.join(format!("zip-{}.zip", std::process::id()))
    })
}

fuzz_target!(|data: &[u8]| {
    std::fs::write(temp(), data).unwrap();
    let f = std::fs::File::open(temp()).unwrap();
    let Ok(entries) = zip::read_directory(&f) else {
        return;
    };
    // At most one entry per 46-byte record of the file.
    assert!(entries.len() <= data.len() / 46);
    let mut buf = vec![0u8; 4096];
    // Entries may share their data, so the total read is bounded by entries, not bytes.
    for e in entries.iter().take(32) {
        let Ok(mut r) = zip::open(&f, e) else {
            continue;
        };
        let mut total = 0u64;
        loop {
            match r.read(&mut buf) {
                Ok(0) => {
                    assert_eq!(total, e.size, "ended early without an error");
                    break;
                }
                Ok(n) => {
                    total += n as u64;
                    assert!(total <= e.size, "read past the declared size");
                }
                Err(_) => break,
            }
        }
    }
});
