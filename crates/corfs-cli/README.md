# corfs-cli

The command-line tool of [CORFS](https://github.com/jumboly/corfs) (Cloud Optimized Read-Only File Store): pack a large set of small, unchanging files into one archive, and read any file in it by its path, without extracting.

```shell
cargo install corfs-cli      # installs the command `corfs`
```

It compiles SQLite and the TLS library `ring`, so it needs a C compiler. Ready-made binaries are attached to the [releases](https://github.com/jumboly/corfs/releases).

```shell
corfs pack ./data dataset.corfs          # pack a directory into a new archive
corfs list dataset.corfs map/osaka       # one directory: files, then subdirectories (ending in /)
corfs cat dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs               # check the structure and every file's checksum
corfs extract dataset.corfs ./restored   # back to ordinary files

corfs cat https://example.com/dataset.corfs map/osaka/roads.shp > roads.shp
```

`info`, `list` and `cat` also take an `https://` or `http://` URL, but not `s3://`; for that, use the library [`corfs`](https://crates.io/crates/corfs).
All commands: `corfs --help` and [docs/cli.md](https://github.com/jumboly/corfs/blob/main/docs/cli.md) (in Japanese).

## Features

`mbtiles` (on by default): `corfs pack --expand mbtiles`, with SQLite compiled in. `--no-default-features` leaves it out.

## Stability

The archive format (version 1) is [specified](https://github.com/jumboly/corfs/blob/main/spec/format.md) (in Japanese) and frozen: later versions keep reading valid version 1 archives. The commands and their options may still change between 0.x versions.

## License

Either [MIT](https://github.com/jumboly/corfs/blob/main/LICENSE-MIT) or [Apache-2.0](https://github.com/jumboly/corfs/blob/main/LICENSE-APACHE), at your option.
