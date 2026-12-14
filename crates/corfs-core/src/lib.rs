//! Sans-I/O primitives for the CORFS archive format (`spec/format.md`).
//!
//! Everything here is a pure function over byte slices so that local (mmap),
//! remote (HTTP Range) and wasm drivers share one implementation of the format.
#![forbid(unsafe_code)]

mod error;
mod header;
mod path;
mod scan;
mod table;

pub use error::{Error, Result};
pub use header::{EXTENT_LEN, Extent, HEADER_LEN, Header, MAGIC};
pub use path::{
    DecodedKey, Kind, MAX_PATH_LEN, NAME_END, decode_key, entry_key, entry_key_into, fold_ascii,
    key_name, listing_prefix, name_spelling, query_key, validate_name, validate_path,
};
pub use scan::{PrefixScan, find_block, find_in_block};
pub use table::{Cursor, MAX_KEY_LEN, RESTART_INTERVAL, Seek, Table, TableBuilder};

/// Upper bound for an index block (spec §4.5). The root table has none.
pub const MAX_BLOCK_LEN: u64 = 16 << 20;

/// CRC-32C (Castagnoli) as used for every checksum in the format.
pub fn crc32c(bytes: &[u8]) -> u32 {
    ::crc32c::crc32c(bytes)
}

/// Continues a CRC-32C over data that arrives in pieces (`crc32c_append(0, ..)` starts one).
pub fn crc32c_append(crc: u32, bytes: &[u8]) -> u32 {
    ::crc32c::crc32c_append(crc, bytes)
}

#[cfg(test)]
mod tests {
    #[test]
    fn crc32c_known_vectors() {
        assert_eq!(super::crc32c(b""), 0);
        assert_eq!(super::crc32c(b"123456789"), 0xE306_9283);
        let c = super::crc32c_append(super::crc32c_append(0, b"1234"), b"56789");
        assert_eq!(c, 0xE306_9283);
    }
}
