# CORFS — Cloud Optimized Read-Only File Store

[![CI](https://github.com/jumboly/corfs/actions/workflows/ci.yml/badge.svg?branch=main)](https://github.com/jumboly/corfs/actions/workflows/ci.yml)
[![crates.io](https://img.shields.io/crates/v/corfs)](https://crates.io/crates/corfs)
[![docs.rs](https://img.shields.io/docsrs/corfs)](https://docs.rs/corfs)
[![License: MIT OR Apache-2.0](https://img.shields.io/badge/license-MIT%20OR%20Apache--2.0-blue)](#license)

English | [日本語](README.ja.md)

Pack a large set of small, unchanging files into one archive, and read any file in it by its path, without extracting — from a local disk, a shared folder, or over HTTP.
In short: the convenience PMTiles gives map tiles, for any set of files.

![CORFS Viewer browsing an archive opened by URL](apps/viewer/screenshots/remote-light.png)

*The CORFS Viewer browsing an archive opened by URL (from the viewer's tests, with mock data).*

## Highlights

- **One file instead of many.** Hundreds of thousands to hundreds of millions of files become one file to copy, publish or delete, and it is clear what belongs to a release.
  (Deleting an 87,381-file tree took 4.3–4.7 s with `rm -rf`; deleting the archive, no measurable time.)
- **Use it without extracting.** Read one file by its path, or list one directory. `extract` gives you back the original files whenever you want them.
- **Works wherever it is stored.** The same archive is memory-mapped on a local disk (no copy), read with positioned reads on a shared folder, and read with HTTP Range requests from the cloud. No server: a static file is enough.
- **Fast on a local disk.** Reading one file takes 0.60–0.75 µs (16–24 µs as plain files); opening an archive takes 14.5–17.9 µs.
- **Few requests over HTTP.** Opening takes 1–2 requests and reading a file that is not cached takes 2. An archive of 64 KiB or less takes 1 request in total.
- **A small index that scales.** About 28 B per file. 100 million paths (empty files) were built in 21.0 s with 11.6 MB of writer memory, and the archive opens over range reads with 2 requests (1.47 MB).
- **Checkable.** Every file has a CRC-32C, and `verify` checks them all (for accidental damage).
- **Many languages, a simple open format.** Rust, C/C++, .NET, Python, a GDAL plugin and a desktop viewer. The format is [specified](spec/format.md), and there are two independent readers: Rust, and pure Python written from the specification alone.
  The design rule behind it: *don't make the algorithm more complicated, make the data easier to access* — files are laid out so that a reader needs little more than a binary search.

Numbers: synthetic data, one development machine, warm cache; request counts were counted against local files (real networks and NFS/SMB not measured). Details: [`docs/benchmark.md`](docs/benchmark.md) (in Japanese).

## Know this first

- **Not a file system.** Programs read archives through a CORFS library or plugin; existing applications do not see the files inside as they are.
  With the [GDAL plugin](bindings/gdal/README.md), GDAL-based tools open paths such as `/vsicorfs/dataset.corfs/map/osaka/roads.shp`.
- **Read-only, and only paths and contents are stored.** To change something, build a new archive. No timestamps, owners, permissions or symbolic links.
- **Early development.** The library APIs, the C ABI and the CLI may still change. The format (version 1) is frozen since 2026-12-30: later versions will keep reading valid version 1 archives ([what is guaranteed](spec/format.md), in Japanese). Archives written before that, including by v0.1.1 or earlier, may follow an older draft: check them with a current `corfs verify`, and rebuild any that it rejects. The automated tests use synthetic data; 35 archives of real data (two data sets) also passed `corfs verify`. Status: [`docs/roadmap.md`](docs/roadmap.md).
- **Operating assumptions** (updating, shared folders, HTTP caching, `extract` limits): [`docs/operations.md`](docs/operations.md).

## Quick start

Get `corfs` from [Releases](https://github.com/jumboly/corfs/releases), or build it with `cargo install corfs-cli`.
All commands: [`docs/cli.md`](docs/cli.md) (in Japanese) and `corfs --help`.

```shell
corfs pack ./data dataset.corfs          # pack a directory into a new archive
corfs list dataset.corfs                 # every file path
corfs list dataset.corfs map/osaka       # one directory: files, then subdirectories (ending in /)
corfs cat dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs               # check the structure and every file's checksum
corfs extract dataset.corfs ./restored   # back to ordinary files
```

Put the archive on any server that answers HTTP Range requests, and pass its URL instead:

```shell
corfs list https://example.com/dataset.corfs map/osaka
corfs cat  https://example.com/dataset.corfs map/osaka/roads.shp > roads.shp
```

## Compared with other formats

| | Plain files | ZIP (stored) | SQLite | PMTiles | CORFS |
|---|---|---|---|---|---|
| Any path as the key | yes | yes | yes (a text key) | no, tiles only (z/x/y) | yes |
| List one directory | yes | by scanning all names | needs an extra column or table | no directories | yes |
| Read over HTTP Range | one object per file | with a library that reads ZIP by ranges | with an HTTP VFS, separately | yes | yes |
| Overhead per file | — | 112 B | 562 B | 1.6 B | 28 B |
| Read one file, 1 thread | 16–24 µs | 1.3–1.5 µs | 1.2–1.4 µs | 0.41–0.47 µs (cached) | 0.60–0.75 µs |

Synthetic map tiles (87,381 files, 261 MB), one machine, warm cache; conditions and more results in [`docs/benchmark-compare.md`](docs/benchmark-compare.md). PMTiles "cached": memory-mapped with its directories cached (55–59 µs with the library's default file reader).
PMTiles wins on two counts: its index is about 18 times smaller, and with one thread it reads faster.

## When not to use it

- **Data that changes.** Archives cannot be updated in place; use a database or plain files.
- **Data that needs compression.** File contents are stored as they are (already compressed files such as PNG are fine).
- **Map tiles and nothing else.** PMTiles has a much smaller index and a large ecosystem.
- **Tools that need an OS file path.** Without a CORFS library or plugin, extract the files for them.

## Components

| Component | What it is | Docs (in Japanese) |
|---|---|---|
| CLI (`corfs`) | Pack, list, read, verify, extract, diff, merge; split into several archives | [`docs/cli.md`](docs/cli.md) |
| Rust (`corfs` crate) | Writer and reader: memory map, positioned reads, HTTP (feature `http`), private objects on S3 (feature `s3`) | [`crates/corfs`](crates/corfs/README.md) (in English), `cargo doc -p corfs --all-features --open` |
| C ABI | Shared library and header `corfs.h` | [`bindings/c`](bindings/c/README.md) |
| C++ | Header-only C++17 wrapper | [`bindings/cpp`](bindings/cpp/README.md) |
| .NET | `netstandard2.0` (.NET Framework 4.6.2+) and `net8.0` | [`bindings/dotnet`](bindings/dotnet/README.md) |
| Python | Pure Python reader, no required dependencies; fsspec (`corfs://`) | [`bindings/python`](bindings/python/README.md) |
| GDAL plugin | `/vsicorfs/` virtual file system (single archives) | [`bindings/gdal`](bindings/gdal/README.md) |
| Viewer | Desktop app (Tauri): browse, preview, create, verify, extract | [`apps/viewer`](apps/viewer/README.md) |

The Rust crates are on crates.io from 0.3.0: `corfs` (the library), `corfs-core` (the format, without I/O) and `corfs-cli` (the command). Their APIs may change between 0.x versions.
Nothing is published to PyPI or NuGet: for the rest, use the files attached to a [release](https://github.com/jumboly/corfs/releases) (Linux x86_64, macOS universal, Windows x86_64), or build from this repository.
The release files are not signed; to start the viewer on macOS or Windows, see [`apps/viewer`](apps/viewer/README.md#unsigned-builds).

Rust:

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;
let fs = Archive::open_mapped("dataset.corfs".as_ref())?;
let bytes = fs.get("map/osaka/roads.shp")?;          // Option<Cow<[u8]>>: no copy from the mapping
for e in fs.read_dir("map/osaka")? { println!("{}", e.name); }
```

A private object on S3 (feature `s3`; Rust only, not in the command-line tool), without a presigned URL:

```rust
let fs = Archive::open_url("s3://bucket/path/dataset.corfs")?;
```

It needs the permission `s3:GetObject` only (with SSE-KMS, also those on the key), and finds the credentials by itself on AWS Lambda, ECS and EC2, and on a PC through the login of the AWS CLI; EKS is not supported.
The order of the search, a warning about `trace` logs, and what was tried on AWS and what was not: [`docs/operations.md`](docs/operations.md#s3-の非公開オブジェクトrust-の-feature-s3) (in Japanese).

Python (`pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"`):

```python
import corfs

with corfs.Archive.open_mapped("dataset.corfs") as a:   # or corfs.Archive.open_url("https://...")
    data = a.get("map/osaka/roads.shp")                 # bytes, or None
    for e in a.list("map/osaka"):
        print(e.name, e.size)
```

## Documentation (in Japanese)

- Format: [`spec/format.md`](spec/format.md)
- Design and decisions: [`docs/design.md`](docs/design.md); operating assumptions: [`docs/operations.md`](docs/operations.md)
- Measurements: [`docs/benchmark.md`](docs/benchmark.md), [`docs/benchmark-compare.md`](docs/benchmark-compare.md)
- Plans and status: [`docs/roadmap.md`](docs/roadmap.md)

## License

Either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option.
