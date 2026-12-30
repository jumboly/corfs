# corfs-core

The format of [CORFS](https://github.com/jumboly/corfs) archives as functions over byte slices: parse and build the header, the index tables and their keys, without any I/O.
A CORFS archive holds a large set of small, unchanging files, each readable by its path without extracting.

**To pack or read archives, use the crate [`corfs`](https://crates.io/crates/corfs)**, which adds the files, HTTP and S3.
This crate is for a reader with I/O of its own, for example in WebAssembly. It has no `unsafe` code and one dependency (`crc32c`).

```rust
use corfs_core::{HEADER_LEN, Header};

/// Where the root table is: the first thing a reader does with the start of an archive.
fn root(start: &[u8; HEADER_LEN]) -> corfs_core::Result<(u64, u64)> {
    let header = Header::parse(start)?;
    Ok((header.root.offset, header.root.length))
}
```

The format (version 1) is [specified](https://github.com/jumboly/corfs/blob/main/spec/format.md) (in Japanese) and frozen. The API of this crate may still change between 0.x versions.

## License

Either [MIT](https://github.com/jumboly/corfs/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/jumboly/corfs/blob/main/LICENSE-APACHE), at your option.
