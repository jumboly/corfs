#![no_main]
//! Arbitrary bytes as a table: no panics, and the canonical-encoding / lookup
//! properties whenever `validate` accepts (see `corfs_fuzz::check_table`).
use libfuzzer_sys::fuzz_target;

fuzz_target!(|data: &[u8]| corfs_fuzz::check_table(data));
