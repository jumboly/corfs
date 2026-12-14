# CORFS — Cloud Optimized Read-Only File Store

Pack a large set of small, unchanging files into one archive, and read any file in it by its path, without extracting — from a local disk, a shared folder, or over HTTP.

English | [日本語](README.ja.md)

> Don't make the algorithm more complicated. Make the data easier to access.

## Why this exists

Some data comes as hundreds of thousands, or hundreds of millions, of small files: map tiles, folders full of Shapefiles, images cut into pieces.
Copying, uploading or deleting them takes a long time. You worry that a few files went missing or got damaged on the way, and it is not always obvious which files belong to one release.
A ZIP file solves the transfer, but usually you have to unpack it again before you can use the data.

What I wanted was one file per dataset, from which a program reads a file by giving its path, without unpacking anything, whether the archive sits on a local disk, on a file server, or in object storage behind HTTP.
CORFS is that. A useful way to think of it: the convenience PMTiles gives map tiles, for any set of files. It does not replace PMTiles (see [When not to use it](#when-to-use-it-and-when-not)).

It started with GIS data, but the format and the libraries know nothing about GIS. Game assets, static web content or machine learning datasets might fit as well, as long as the files do not change; I have not tried those.

![CORFS Viewer browsing an archive opened by URL](apps/viewer/screenshots/remote-light.png)

*The CORFS Viewer with an archive opened by URL. It browses the archive like a folder and fetches only what it needs with HTTP Range requests.
(Screenshot from the viewer's tests, with a mock backend and mock data. The viewer's UI is in Japanese only.)*

## Know this first

- **CORFS is a file format and libraries that read it, not a file system.** It does not plug into the operating system, so existing applications do not see the files inside an archive.
  A program reads them through a CORFS library or plugin. Where a program has an extension mechanism, a plugin keeps the changes small:
  with the [GDAL plugin](bindings/gdal/README.md), GDAL-based tools open paths such as `/vsicorfs/dataset.corfs/map/osaka/roads.shp` as they are.
- **Archives are read-only.** To change something, build a new archive.
- **Only paths and file contents are stored.** No timestamps, owners, permissions or symbolic links.

## Status

- Early development. The format (version 1) is a draft with no compatibility promise yet: archives written today may not be readable by a later version.
- CI passes on Linux x86_64, macOS arm64 and Windows x86_64 (MSVC) for the library and CLI, the C, C++ and .NET wrappers (including .NET Framework 4.8 on Windows) and the Python package,
  and the GDAL plugin is tested against real GDAL installations (Linux with GDAL 3.4 and the latest, macOS arm64 and x86_64, Windows). The Rust code also builds with Rust 1.85.
  The viewer has no CI.
- All data used in tests and benchmarks is synthetic. Nothing has been tried on real-world datasets yet.

## Try it

You need [Rust](https://www.rust-lang.org/tools/install). In a clone of this repository:

```shell
cargo install --path crates/corfs-cli

corfs pack ./data dataset.corfs          # pack a directory into a new archive
corfs list dataset.corfs                 # every file path
corfs list dataset.corfs map/osaka       # one directory: files, then subdirectories (ending in /)
corfs cat dataset.corfs map/osaka/roads.shp > roads.shp
corfs verify dataset.corfs               # check the structure and every file's checksum
corfs extract dataset.corfs ./restored   # back to ordinary files
```

You can always get the original files back with `extract`, empty directories included. Timestamps and permissions are not stored, so they are not restored.

Put the archive on any web server or object storage that answers HTTP Range requests (a static file is enough; there is no CORFS server), and give the commands its URL instead:

```shell
# example.com stands for your own server
corfs info https://example.com/dataset.corfs
corfs list https://example.com/dataset.corfs map/osaka
corfs cat  https://example.com/dataset.corfs map/osaka/roads.shp > roads.shp
```

All commands and options: [`docs/cli.md`](docs/cli.md) (in Japanese) and `corfs --help`.

## What you get

**Managing the data.** A dataset is one file: you copy, move, publish and delete one file.
Deleting the 87,381-file test tree took 4.3–4.7 s with `rm -rf`, and removing the archive took no measurable time ([`docs/benchmark.md`](docs/benchmark.md) A-8).
`verify` checks every file against its CRC-32C, and `diff` lists what changed between two versions.
CRC-32C detects accidental damage only. It does not protect against deliberate changes, and it cannot prove that an archive is the one you published: compare a hash of the whole file (`sha256sum`) for that.

**On a local disk.** The archive is memory-mapped and a file is read without copying. Opening takes microseconds, and reading a file opens no file in the file system.
Files are packed back to back, so small files do not each take up a file system block (the 87,381 test files took 1.87 times their size with `du`).
Measurements are under [Numbers](#numbers).

**On a shared folder (NFS, SMB).** The server sees one file instead of many, and a lookup reads part of that one file.
Open the archive with positioned reads (`open_unmapped`) there: a network failure then becomes an error instead of crashing the process, which can happen with a memory map.
I expect this to help with slow file servers, but it has **not been measured on real NFS or SMB**.

**In the cloud.** The archive is a static object read with HTTP Range requests, so it works from object storage or a CDN without a server program, and only the parts you read are transferred.
The request counts below are counted against local files; **timing on real S3 or a CDN has not been measured**.

## Numbers

### Compared with other formats

Synthetic map tiles (`tiles/{z}/{x}/{y}.png`, z0–z8): one dataset of 87,381 files (261 MB, median 3 KB), on one development machine
(Apple A18 Pro, 8 GB RAM, internal SSD, macOS), warm page cache only, library at commit 3125f0c (reads and opens re-measured at 42e64f5).
Ranges are the spread between runs. Full conditions and many more results: [`docs/benchmark-compare.md`](docs/benchmark-compare.md) (in Japanese).

| | Plain files | ZIP (stored) | SQLite | PMTiles | CORFS |
|---|---|---|---|---|---|
| Any path as the key | yes | yes | yes (a text key) | no, tiles only (z/x/y) | yes |
| List one directory | yes | by scanning all names | needs an extra column or table [^dir] | no directories | yes |
| Read over HTTP Range | one object per file | with a library that reads ZIP by ranges [^remote] | with an HTTP VFS, separately [^remote] | yes | yes |
| Overhead per file [^overhead] | — | 112 B | 562 B [^sqlite] | 1.6 B | 28 B |
| Open (repeated, median) | — | 121 ms | 32–34 µs | 10–17 µs [^pmtiles] | 14.5–17.9 µs |
| Read one file, 1 thread | 16–24 µs | 1.3–1.5 µs | 1.2–1.4 µs [^sqlite] | 0.41–0.47 µs / 55–59 µs [^pmtiles] | 0.60–0.75 µs |

[^dir]: Listing a directory's direct children (256 files): plain files 99–110 µs, CORFS 10.6–12.7 µs. SQLite as tested can only scan the whole subtree by key range.
[^remote]: Not measured here. Reading over HTTP is what PMTiles and CORFS are designed for.
[^overhead]: Archive size minus the stored file contents, divided by the number of files.
[^sqlite]: `(id INTEGER PRIMARY KEY, path TEXT UNIQUE, data BLOB)`, 4 KiB pages, `mmap_size` 1 GiB (about twice as fast as SQLite's default without mmap). Overhead for other schemas and page sizes: 198–2,838 B.
[^pmtiles]: PMTiles read through a memory map with its directories cached / with the library's default file reader, which has no directory cache and decompresses a directory on every read.

PMTiles wins on two counts, and both are real: **its index is about 18 times smaller** (1.6 vs 28 B per file), and **with one thread it reads faster**
(the whole file in 0.6–0.7 times CORFS's time, a missing tile in about 0.3 times), because it keeps its directories expanded in memory and looks up integer tile IDs, while CORFS compares path strings in the encoded index.
With 6 threads CORFS was faster (192–241 vs 253–274 ns per read, summed over threads).
ZIP looks up a name faster (21–64 ns, from a hash table built at open), and pays for it with 0.12 s and 52 MB at open.

### 100 million files

Index only: every file is empty, so these numbers are about the index, not about reading data. Same machine; [`docs/benchmark.md`](docs/benchmark.md) B and B-2 (in Japanese).

| | 100 million paths (measured) |
|---|---|
| Build time / peak memory of the writer | 21.0 s (including 5.1 s generating the paths) / 11.6 MB |
| Archive size (= index) | 2.87 GB, 28.7 B per file; root table 1.47 MB |
| `verify` | 14.1 s |
| Open over a range source | 2 requests, 1.47 MB |
| Look up one file over a range source, empty cache | 1 request, 65,548 bytes (the index block; a non-empty file adds one request for its data) |
| List a directory with 8,411 subdirectories over a range source | 5 requests, 328 KB (the earlier format needed 8,417 requests and 552 MB) |

"Over a range source" means requests counted against a local file, not over a network. The listing was counted before a later change that can save one request at the end of a listing.
For 1 billion files the index would be about 28.7 GB and the root table about 14.7 MB: **an extrapolation, not a measurement**.

### Requests over HTTP

- Opening an archive: 1 request (the first 64 KiB) when the root table is right after the header and fits in it, which the standard writer does up to a few million entries (files and directories)
  (worked out from measured root sizes); otherwise 2.
- Reading a file that is not cached: 2 requests (its index block, then its data). 1 if the index block is already cached.
- An archive no larger than the first request (64 KiB by default) arrives whole: opening it and reading a file take 1 request in total.
- `get_many` fetches files lying close together in one request: on synthetic data, the 5 files of a Shapefile in 1 request for their data, and a 4×4 block of map tiles in 4.
- Listing a directory costs requests in proportion to the size of the listing, not to the size of the archive.

These are counts (fixed in tests); the time they take on a real network has not been measured. Details: [`docs/design.md`](docs/design.md) section 5.

## When to use it, and when not

A good fit: many small files that do not change after publication, read by path, kept and shipped as one file, served from a disk, a file server or static storage.

Not a good fit:

- **Data that changes.** CORFS cannot update an archive in place. Use a database or plain files.
- **Data that needs compression.** CORFS stores each file's bytes as they are and never compresses them. Files that are already compressed (PNG, JPEG, gzip tiles) are fine.
- **Map tiles and nothing else.** PMTiles has a much smaller index, is faster with one thread, and has a large ecosystem of tools and viewers.
- **Tools that need an OS file path.** Without a CORFS library or plugin, an existing program cannot open a file inside an archive. Extract the files for it.

## Collections

Packing everything into one archive has its own problems: one region changes and you rebuild everything, or the build takes too long on one machine.
A collection is a small JSON manifest that maps paths to archives, so that several archives read as one: physically many files, logically one tree.
You replace one region by building a new archive for it, build regions in parallel, and later merge them back with `corfs merge`.
Replacing means adding the new archive under a new name and switching the manifest, never overwriting an archive.
Specification: [`spec/collection.md`](spec/collection.md); commands: [`docs/cli.md`](docs/cli.md); reader internals: [`docs/design.md`](docs/design.md) section 5 (all in Japanese).

## Components

| Component | What it is | Docs |
|---|---|---|
| CLI (`corfs`) | Pack, list, read, verify, extract, diff, merge; collection manifests | [`docs/cli.md`](docs/cli.md) |
| Rust (`corfs` crate) | Writer and reader: memory map, positioned reads, HTTP (feature `http`), collections | below; `cargo doc -p corfs --open` |
| C ABI | Shared library with a hand-written header `corfs.h` | [`bindings/c`](bindings/c/README.md) |
| C++ | Header-only C++17 wrapper over the C ABI | [`bindings/cpp`](bindings/cpp/README.md) |
| .NET | P/Invoke wrapper; `netstandard2.0` (.NET Framework 4.6.2 and later) and `net8.0` | [`bindings/dotnet`](bindings/dotnet/README.md) |
| Python | Pure Python reader written from the specification alone, not a wrapper of the Rust code. No required dependencies; an fsspec file system (`corfs://`) | [`bindings/python`](bindings/python/README.md) |
| GDAL plugin | `/vsicorfs/` virtual file system for GDAL (single archives; not collections yet) | [`bindings/gdal`](bindings/gdal/README.md) |
| Viewer | Desktop app (Tauri) to browse, preview, create, verify and extract; opens URLs and collections | [`apps/viewer`](apps/viewer/README.md) |

The component documents are in Japanese. Nothing is published to crates.io, PyPI or NuGet yet: build from this repository.

Rust:

```rust
use corfs::{Archive, WriteOptions};

corfs::pack_dir("data".as_ref(), "dataset.corfs".as_ref(), WriteOptions::default())?;

let fs = Archive::open_mapped("dataset.corfs".as_ref())?;
let bytes = fs.get("map/osaka/roads.shp")?;          // Option<Cow<[u8]>>: no copy from the mapping
for e in fs.read_dir("map/osaka")? { println!("{}", e.name); }

// Over HTTP (feature "http"): the same Archive type and methods
use corfs::remote::{HttpSource, RemoteOptions};
let fs = Archive::open_remote(HttpSource::new("https://example.com/dataset.corfs")?, RemoteOptions::default())?;
let set = fs.get_many(&["map/osaka/roads.dbf", "map/osaka/roads.shp", "map/osaka/roads.shx"])?;
```

Local files open with `open_mapped` (fastest, for local disks) or `open_unmapped` (positioned reads, for network file systems); the library does not guess which one you need.
Implementing the `RangeSource` trait (`read_range` and `read_prefix`) lets the reader use any other storage.
Operations over the whole archive (`entries`, `verify`, extract, diff) work on memory-mapped archives only.
Which reads check CRCs, and the rules for collections, are in [`docs/design.md`](docs/design.md) section 5.

Python (`pip install "git+https://github.com/jumboly/corfs#subdirectory=bindings/python"`):

```python
import corfs

with corfs.Archive.open_mapped("dataset.corfs") as a:   # or corfs.Archive.open_url("https://...")
    data = a.get("map/osaka/roads.shp")                 # bytes, or None
    for e in a.list("map/osaka"):
        print(e.name, e.size)
```

## How it works, briefly

An archive holds the file contents and an index that finds them by path: the index is split into blocks, and a small root table at the start says which block holds which paths.
A reader reads the header and the root table once, then one index block and the file's bytes per lookup. Because archives never change, there is no update path, no transactions and no free-space management.
The format is specified in [`spec/format.md`](spec/format.md) (in Japanese), and there are two independent readers: the Rust one, and the pure Python one written from the specification alone.

## Operating assumptions

- An archive is never changed after it is written. To update, write a new archive and switch whatever refers to it.
- Do not change or truncate an archive file while it is open locally. A memory-mapped archive can crash the process on truncation (SIGBUS); one opened with `open_unmapped` returns an error.
- The archives of a collection are not overwritten either. Put a new version under a new name and switch the manifest.
- Over HTTP, use immutable object names or a server that sends ETags. Without an ETag, a mix of versions is only detected on reads that check CRCs.
- An archive that arrives whole with the first request (64 KiB by default; 16 KiB per archive in a collection) is read from those bytes:
  over HTTP and with positioned reads, the reader keeps returning the contents as of opening, even if the file is replaced later.
- `corfs pack` and `corfs merge` warn when the new archive's root table is larger than what HTTP and positioned-read readers accept by default (256 MiB). The archive is still valid and reads fine through a memory map.
- CRC-32C detects accidental damage. It does not protect against deliberate changes, and two different archives can even share the same root CRC.
  To check that a copy is the archive you published, compare a hash of the whole file (`sha256sum`).
- There is a stream API, but libraries that insist on a real OS file path cannot read from an archive directly.
- `extract` depends on the file system it writes to:
  - The output directory must not exist or must be empty; nothing is overwritten.
  - On a case-insensitive or normalizing file system (macOS and Windows by default), two archive paths that differ only in case or Unicode normalization, such as `A` and `a`, collide, and `extract` stops with an error partway through.
  - Names the output file system cannot represent are errors too: on Windows, names containing `\` or `:` and reserved names such as `CON` or `NUL` are refused before writing; other names fail when the OS refuses them.
  - After a failure or cancellation, whatever was written so far stays, possibly including a partly written file. Remove the output directory before trying again.
- `corfs list` prints one path per line, so a path whose name contains a newline cannot be told apart from two paths. For processing paths by program, use the library APIs.

## Documentation

All in Japanese.

- Format specification: [`spec/format.md`](spec/format.md); collection manifest: [`spec/collection.md`](spec/collection.md)
- Design, decisions and their reasons: [`docs/design.md`](docs/design.md)
- Measurements: [`docs/benchmark.md`](docs/benchmark.md), [`docs/benchmark-compare.md`](docs/benchmark-compare.md)
- CLI reference: [`docs/cli.md`](docs/cli.md)
- Plans and status: [`docs/roadmap.md`](docs/roadmap.md), [`docs/gdal-vsi-plan.md`](docs/gdal-vsi-plan.md), [`docs/viewer-plan.md`](docs/viewer-plan.md), [`docs/mount-plan.md`](docs/mount-plan.md), [`docs/tile-collection.md`](docs/tile-collection.md)

## License

Either [MIT](LICENSE-MIT) or [Apache-2.0](LICENSE-APACHE), at your option (MIT OR Apache-2.0).
