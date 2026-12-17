#![no_main]
//! Whole-archive remote reader over untrusted bytes, in memory. The first byte picks
//! the mode: odd = re-seal the CRCs after mutation so the parsers behind the checksum
//! comparisons get exercised (bit 1 also flips the case-insensitive flag), even = take the
//! bytes as they are. Bit 2 caps the open's first request at the header. `crawl` also drives `stored_path` and listing by kind.
use corfs::Archive;
use corfs::remote::RemoteOptions;
use corfs_fuzz::{MemSource, crawl, fix_crcs, input_path};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let Some((&mode, archive)) = data.split_first() else {
        return;
    };
    let mut bytes = archive.to_vec();
    if mode & 1 == 1 {
        fix_crcs(&mut bytes, mode & 2 != 0);
    }
    let opts = RemoteOptions {
        block_cache_bytes: 1 << 16,
        max_root_bytes: 1 << 20,
        merge_gap_bytes: 64,
    };
    // Bit 2 makes the open's first request return only the header, so the root always
    // takes the second request and blocks and files are fetched (the paths of archives
    // larger than that request).
    let cap = if mode & 4 != 0 { 64 } else { u64::MAX };
    let Ok(ar) = Archive::open_remote(MemSource(bytes, cap), opts) else {
        return;
    };
    let _ = (
        ar.header(),
        ar.file_count(),
        ar.block_count(),
        ar.index_bytes(),
    );
    let path = input_path(data);
    crawl(&ar, &[&path]);
    let _ = ar.get_many(&[&path, "a", "dir/sub/file.txt", &path]);
});
