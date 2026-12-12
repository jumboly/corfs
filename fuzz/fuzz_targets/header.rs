#![no_main]
//! `Header::parse` on arbitrary bytes; whatever it accepts must re-encode byte for byte.
//! An odd byte after the header re-seals the CRC so mutations reach the later checks.
use corfs_core::{HEADER_LEN, Header, crc32c};
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| {
    let mut h = data.to_vec();
    if h.len() > HEADER_LEN && h[HEADER_LEN] & 1 == 1 {
        let crc = crc32c(&h[..60]);
        h[60..64].copy_from_slice(&crc.to_le_bytes());
    }
    if let Ok(parsed) = Header::parse(&h) {
        assert_eq!(&parsed.encode()[..], &h[..HEADER_LEN]);
        assert!(parsed.root.check_within(parsed.archive_length).is_ok());
    }
});
