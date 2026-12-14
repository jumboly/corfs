//! `corfs pack --expand`: a [`PackSource`] over a directory in which containers (ZIP,
//! CORFS, PMTiles, MBTiles) read as directories named after them without the extension
//! (`roads.zip` → `roads/…`), nested containers included. A tileset reads as its tiles
//! and two JSON files (see `tiles`).
//!
//! Only what is in one directory is decided here; the order, the collisions (a
//! container's directory meeting a file or directory of the same name, or the same
//! name ignoring case) and the progress belong to the walk of `corfs::pack_source`,
//! which packs a plain directory by the same code.

use crate::tiles::{Row, TileCompression, Tileset};
use crate::zip;
use corfs::{Archive, DirSource, Error, PackEntry, PackSource, Result, Stat};
use encoding_rs::Encoding;
use std::collections::HashMap;
use std::fs::File;
use std::io::{self, Read};
use std::path::{Path, PathBuf};
use std::rc::Rc;

/// Containers inside containers deeper than this are an error (a container in the
/// source directory is depth 1). Each level open at once can hold a temporary copy of
/// its container, so the depth bounds the temporary space to the sizes along one
/// path; and a ZIP that contains itself (they exist) would otherwise never end. Real
/// data nests one or two deep.
pub const MAX_DEPTH: u32 = 8;

/// The kinds of container `--expand` takes.
#[derive(Clone, Copy, PartialEq, Eq, Debug, clap::ValueEnum)]
pub enum Kind {
    Zip,
    Corfs,
    Pmtiles,
    /// Needs the `mbtiles` cargo feature (on by default)
    Mbtiles,
}

impl Kind {
    fn extension(self) -> &'static str {
        match self {
            Kind::Zip => ".zip",
            Kind::Corfs => ".corfs",
            Kind::Pmtiles => ".pmtiles",
            Kind::Mbtiles => ".mbtiles",
        }
    }

    /// Whether `head` (the first bytes of the file) is how this kind starts.
    fn has_magic(self, head: &[u8]) -> bool {
        match self {
            // A local file header, or the end record of an empty archive.
            Kind::Zip => head.starts_with(b"PK\x03\x04") || head.starts_with(b"PK\x05\x06"),
            Kind::Corfs => head.starts_with(&corfs_core::MAGIC),
            // `PMTiles` and a version for v3, `PM` and a 16-bit version before: an old
            // version is then refused by name rather than as "not a PMTiles archive".
            Kind::Pmtiles => head.starts_with(b"PM"),
            Kind::Mbtiles => head.starts_with(b"SQLite format 3\0"),
        }
    }

    fn what(self) -> &'static str {
        match self {
            Kind::Zip => "a ZIP archive",
            Kind::Corfs => "a CORFS archive",
            Kind::Pmtiles => "a PMTiles archive",
            Kind::Mbtiles => "an MBTiles (SQLite) file",
        }
    }
}

/// The encoding for `--zip-encoding`: a WHATWG label (as `encoding_rs` knows them),
/// or `cp932`, the name Windows gives Japanese Shift_JIS, which WHATWG lacks.
pub fn encoding(label: &str) -> Result<&'static Encoding> {
    let l = if label.eq_ignore_ascii_case("cp932") {
        "windows-31j"
    } else {
        label
    };
    Encoding::for_label(l.as_bytes())
        .ok_or_else(|| Error::InvalidInput(format!("{label}: unknown encoding")))
}

pub struct Expand {
    fs: DirSource,
    kinds: Vec<Kind>,
    encoding: Option<&'static Encoding>,
    tile_compression: TileCompression,
}

impl Expand {
    pub fn new(
        src: &Path,
        dst: &Path,
        kinds: &[Kind],
        encoding: Option<&'static Encoding>,
        tile_compression: TileCompression,
    ) -> Result<Expand> {
        Ok(Expand {
            fs: DirSource::new(src, dst)?,
            kinds: kinds.to_vec(),
            encoding,
            tile_compression,
        })
    }
}

pub enum Node {
    Fs(PathBuf),
    /// A container, opened when the walk lists it.
    Container(Box<Container>),
    /// A directory in a ZIP (`""` is its root).
    ZipDir(Rc<Zip>, String),
    /// Entry `i` of a ZIP.
    ZipFile(Rc<Zip>, usize),
    CorfsDir(Rc<Corfs>, String),
    /// A file of a CORFS archive and its stored CRC-32C.
    CorfsFile(Rc<Corfs>, String, u32),
    /// The directory of a tileset: `header.json`, `metadata.json` and the zoom levels.
    Tiles(Rc<Tileset>),
    /// `header.json` (true) or `metadata.json` (false) of a tileset.
    TilesJson(Rc<Tileset>, bool),
    TilesZoom(Rc<Tileset>, u8),
    /// A column of a zoom level: its tiles are `rows[range]` of the level's table,
    /// which lives while the walk is in that level.
    TilesColumn(Rc<Tileset>, u8, Rc<Vec<Row>>, std::ops::Range<usize>),
    Tile(Rc<Tileset>, u8, Row),
}

pub struct Container {
    kind: Kind,
    depth: u32,
    /// The container file itself.
    file: Node,
}

/// An open ZIP. Its directory is held in memory whole (proportional to the number and
/// length of its names) because a ZIP lists its entries in any order, while the walk
/// asks for one directory at a time.
pub struct Zip {
    label: String,
    depth: u32,
    file: File,
    entries: Vec<zip::Entry>,
    /// Each entry's path, decoded (without the `/` of a directory entry).
    paths: Vec<String>,
    /// Directory path → (name, entry index or `None` for a directory), in ZIP order.
    dirs: HashMap<String, Vec<(String, Option<usize>)>>,
    /// Dropped after `file` (fields drop in order): Windows cannot delete an open file.
    _temp: Option<tempfile::NamedTempFile>,
}

pub struct Corfs {
    label: String,
    depth: u32,
    archive: Archive,
    /// Dropped after the mapping in `archive`, for the same reason as in `Zip`.
    _temp: Option<tempfile::NamedTempFile>,
}

/// Prefixes an error with where it happened (keeping a cancellation as it is).
fn at(label: &str, e: Error) -> Error {
    match e {
        e if e.is_cancelled() => e,
        Error::Io(io) => Error::Io(io::Error::new(io.kind(), format!("{label}: {io}"))),
        Error::Format(cause) => Error::Corrupt {
            at: label.to_owned(),
            cause,
        },
        Error::Corrupt { at, cause } => Error::Corrupt {
            at: format!("{label}: {at}"),
            cause,
        },
        Error::InvalidInput(s) => Error::InvalidInput(format!("{label}: {s}")),
        other => other,
    }
}

/// An error while the walk reads the file named `label`: its I/O errors get the label,
/// as `DirSource` names its files; the others (the writer's checks of the path, a
/// cancellation) stay as they are.
fn reading(label: &str, e: Error) -> Error {
    match e {
        e if e.is_cancelled() => e,
        Error::Io(io) => Error::Io(io::Error::new(io.kind(), format!("{label}: {io}"))),
        other => other,
    }
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

/// A ZIP entry's name as text: UTF-8 when it is (flagged or not), otherwise decoded
/// with `--zip-encoding`, otherwise an error rather than a garbled name.
fn decode(e: &zip::Entry, enc: Option<&'static Encoding>) -> std::result::Result<String, String> {
    if let Ok(s) = std::str::from_utf8(&e.name) {
        return Ok(s.to_owned());
    }
    if e.utf8 {
        return Err("marked as UTF-8 but is not UTF-8".into());
    }
    let Some(enc) = enc else {
        return Err(
            "the name is not UTF-8; give its encoding with --zip-encoding (e.g. cp932)".into(),
        );
    };
    enc.decode_without_bom_handling_and_without_replacement(&e.name)
        .map(|s| s.into_owned())
        .ok_or_else(|| format!("the name is not valid {}", enc.name()))
}

impl Zip {
    fn open(
        label: String,
        depth: u32,
        file: File,
        temp: Option<tempfile::NamedTempFile>,
        enc: Option<&'static Encoding>,
    ) -> Result<Zip> {
        let entries = zip::read_directory(&file).map_err(|e| at(&label, e.into()))?;
        let mut paths = Vec::with_capacity(entries.len());
        let mut dirs: HashMap<String, Vec<(String, Option<usize>)>> = HashMap::new();
        dirs.insert(String::new(), Vec::new());
        for (i, e) in entries.iter().enumerate() {
            let name = decode(e, enc).map_err(|why| {
                Error::InvalidInput(format!("{label}: entry {}: {why}", e.name.escape_ascii()))
            })?;
            let bad = |why: &str| Error::InvalidInput(format!("{label}: {name}: {why}"));
            if e.encrypted {
                return Err(bad("encrypted entries are not supported"));
            }
            if e.symlink {
                return Err(bad("symbolic links are not supported"));
            }
            let (path, is_dir) = match name.strip_suffix('/') {
                Some(p) => (p, true),
                None => (name.as_str(), false),
            };
            if !is_dir && e.method != zip::STORED && e.method != zip::DEFLATED {
                return Err(bad(&format!(
                    "compression method {} is not supported (only stored and deflate)",
                    e.method
                )));
            }
            // ZIP separates directories with '/' only; a '\' is a Windows path stored
            // by mistake, and taking it as part of a name would hide the directories.
            if path.contains('\\') {
                return Err(bad(
                    "contains '\\' (ZIP names separate directories with '/')",
                ));
            }
            if let Some(c) = path.split('/').next() {
                if c.len() == 2 && c.as_bytes()[0].is_ascii_alphabetic() && c.ends_with(':') {
                    return Err(bad("starts with a drive letter"));
                }
            }
            corfs_core::validate_path(path.as_bytes()).map_err(|c| bad(&c.to_string()))?;
            if is_dir {
                ensure_dir(&mut dirs, path);
            } else {
                let (parent, base) = path.rsplit_once('/').unwrap_or(("", path));
                ensure_dir(&mut dirs, parent);
                if let Some(v) = dirs.get_mut(parent) {
                    v.push((base.to_owned(), Some(i)));
                }
            }
            paths.push(path.to_owned());
        }
        Ok(Zip {
            label,
            depth,
            file,
            entries,
            paths,
            dirs,
            _temp: temp,
        })
    }
}

/// Makes `dir` and its ancestors known, each listed once in its parent: a ZIP may name
/// a directory explicitly (`a/`), only through its contents (`a/b`), or both.
fn ensure_dir(dirs: &mut HashMap<String, Vec<(String, Option<usize>)>>, dir: &str) {
    if dirs.contains_key(dir) {
        return;
    }
    dirs.insert(dir.to_owned(), Vec::new());
    let (parent, base) = dir.rsplit_once('/').unwrap_or(("", dir));
    ensure_dir(dirs, parent);
    if let Some(v) = dirs.get_mut(parent) {
        v.push((base.to_owned(), None));
    }
}

impl Expand {
    /// Where `node` is, for messages: a file system path, or a container's label and
    /// the path inside it.
    fn label(&self, node: &Node) -> String {
        match node {
            Node::Fs(p) => p.display().to_string(),
            Node::Container(c) => self.label(&c.file),
            Node::ZipDir(z, p) => format!("{}: {p}/", z.label),
            Node::ZipFile(z, i) => format!("{}: {}", z.label, z.paths[*i]),
            Node::CorfsDir(c, p) => format!("{}: {p}/", c.label),
            Node::CorfsFile(c, p, _) => format!("{}: {p}", c.label),
            Node::Tiles(t) => t.label.clone(),
            Node::TilesJson(t, header) => {
                let name = if *header {
                    "header.json"
                } else {
                    "metadata.json"
                };
                format!("{}: {name}", t.label)
            }
            Node::TilesZoom(t, z) => format!("{}: {z}/", t.label),
            Node::TilesColumn(t, z, rows, r) => {
                let x = rows.get(r.start).map_or(0, |row| row.x);
                format!("{}: {z}/{x}/", t.label)
            }
            Node::Tile(t, z, row) => format!("{}: {z}/{}/{}.{}", t.label, row.x, row.y, t.ext),
        }
    }

    /// Calls `f` with the contents of a file node (not of the file system's, which
    /// `DirSource` reads), checked: a ZIP entry against its size and CRC-32 as it is
    /// read, a CORFS file against its CRC-32C before (a local read is not checked).
    fn read_inner(
        &self,
        file: &Node,
        f: &mut dyn FnMut(&mut dyn Read) -> Result<()>,
    ) -> Result<()> {
        let label = || self.label(file);
        match file {
            Node::ZipFile(z, i) => {
                let mut r =
                    zip::open(&z.file, &z.entries[*i]).map_err(|e| at(&label(), e.into()))?;
                f(&mut r).map_err(|e| reading(&label(), e))
            }
            Node::CorfsFile(c, p, crc) => {
                let data = c
                    .archive
                    .get(p)
                    .map_err(|e| at(&label(), e))?
                    .ok_or_else(|| Error::Corrupt {
                        at: label(),
                        cause: corfs_core::Error::Corrupt("listed file not found"),
                    })?;
                if corfs_core::crc32c(&data) != *crc {
                    return Err(Error::Corrupt {
                        at: label(),
                        cause: corfs_core::Error::ChecksumMismatch,
                    });
                }
                f(&mut &data[..]).map_err(|e| reading(&label(), e))
            }
            Node::Tile(t, z, row) => t.read_tile(*z, row, f).map_err(|e| reading(&label(), e)),
            Node::TilesJson(t, true) => f(&mut t.header_json.as_bytes()),
            Node::TilesJson(t, false) => t.read_metadata(f).map_err(|e| reading(&label(), e)),
            Node::Fs(p) => {
                let mut r = File::open(p).map_err(|e| at(&label(), e.into()))?;
                f(&mut r).map_err(|e| reading(&label(), e))
            }
            _ => Err(Error::InvalidInput(format!("{}: not a file", label()))),
        }
    }

    /// A listed file: as it is, or, when its extension names a kind being expanded, a
    /// container read as a directory named without the extension. The extension
    /// alone decides, and the contents must then be of that kind: a mismatch is an
    /// error, never a file stored as it is by surprise.
    fn classify(&self, name: String, node: Node, parent_depth: u32) -> Result<PackEntry<Node>> {
        let found = self.kinds.iter().find_map(|&k| {
            let ext = k.extension();
            let cut = name.len().checked_sub(ext.len())?;
            // Nothing left before the extension (".zip") is not a container name.
            let tail = name.get(cut..).filter(|_| cut > 0)?;
            tail.eq_ignore_ascii_case(ext)
                .then(|| (k, name[..cut].to_owned()))
        });
        let Some((kind, stem)) = found else {
            return Ok(PackEntry {
                name,
                is_dir: false,
                node,
            });
        };
        let mut head = Vec::with_capacity(16);
        self.read_inner(&node, &mut |r| {
            r.take(16).read_to_end(&mut head)?;
            Ok(())
        })?;
        let label = self.label(&node);
        if !kind.has_magic(&head) {
            return Err(Error::InvalidInput(format!(
                "{label}: named like {} but is not one; it would be expanded because of \
                 --expand {}",
                kind.what(),
                &kind.extension()[1..]
            )));
        }
        let depth = parent_depth + 1;
        if depth > MAX_DEPTH {
            return Err(Error::InvalidInput(format!(
                "{label}: containers nested more than {MAX_DEPTH} deep"
            )));
        }
        Ok(PackEntry {
            name: stem,
            is_dir: true,
            node: Node::Container(Box::new(Container {
                kind,
                depth,
                file: node,
            })),
        })
    }

    /// Opens a container: in place when it is a file of the file system, otherwise
    /// from a temporary copy (a ZIP entry may be compressed, and an archive is opened
    /// by path), deleted when the last node of the container is dropped.
    fn open(&self, c: &Container) -> Result<Node> {
        let label = self.label(&c.file);
        let (path, temp) = match &c.file {
            Node::Fs(p) => (p.clone(), None),
            inner => {
                let mut t = tempfile::NamedTempFile::new().map_err(|e| at(&label, e.into()))?;
                self.read_inner(inner, &mut |r| {
                    io::copy(r, t.as_file_mut())?;
                    Ok(())
                })?;
                (t.path().to_path_buf(), Some(t))
            }
        };
        Ok(match c.kind {
            Kind::Zip => {
                let file = File::open(&path).map_err(|e| at(&label, e.into()))?;
                let z = Zip::open(label, c.depth, file, temp, self.encoding)?;
                Node::ZipDir(Rc::new(z), String::new())
            }
            Kind::Corfs => {
                let archive = Archive::open_mapped(&path).map_err(|e| at(&label, e))?;
                let c = Corfs {
                    label,
                    depth: c.depth,
                    archive,
                    _temp: temp,
                };
                Node::CorfsDir(Rc::new(c), String::new())
            }
            Kind::Pmtiles => {
                let file = File::open(&path).map_err(|e| at(&label, e.into()))?;
                let decompress = self.tile_compression == TileCompression::Decompress;
                let t = Tileset::open_pmtiles(label.clone(), file, temp, decompress)
                    .map_err(|e| at(&label, e.into()))?;
                Node::Tiles(Rc::new(t))
            }
            #[cfg(feature = "mbtiles")]
            Kind::Mbtiles => {
                let decompress = self.tile_compression == TileCompression::Decompress;
                let t = Tileset::open_mbtiles(label.clone(), &path, temp, decompress)
                    .map_err(|e| at(&label, e.into()))?;
                Node::Tiles(Rc::new(t))
            }
            // `main` refuses `--expand mbtiles` in a build without the feature.
            #[cfg(not(feature = "mbtiles"))]
            Kind::Mbtiles => return Err(Error::Unsupported("MBTiles")),
        })
    }
}

impl PackSource for Expand {
    type Node = Node;

    fn root(&self) -> Node {
        Node::Fs(self.fs.root())
    }

    fn list(&mut self, dir: &Node, out: &mut Vec<PackEntry<Node>>) -> Result<()> {
        match dir {
            Node::Fs(p) => {
                let mut v = Vec::new();
                self.fs.list(p, &mut v)?;
                for e in v {
                    let node = Node::Fs(e.node);
                    out.push(if e.is_dir {
                        PackEntry {
                            name: e.name,
                            is_dir: true,
                            node,
                        }
                    } else {
                        self.classify(e.name, node, 0)?
                    });
                }
            }
            Node::Container(c) => {
                let root = self.open(c)?;
                self.list(&root, out)?;
            }
            Node::ZipDir(z, p) => {
                for (name, i) in z.dirs.get(p).into_iter().flatten() {
                    out.push(match i {
                        None => PackEntry {
                            name: name.clone(),
                            is_dir: true,
                            node: Node::ZipDir(z.clone(), join(p, name)),
                        },
                        Some(i) => {
                            self.classify(name.clone(), Node::ZipFile(z.clone(), *i), z.depth)?
                        }
                    });
                }
            }
            Node::CorfsDir(c, p) => {
                let listing = c.archive.read_dir(p).map_err(|e| at(&c.label, e))?;
                for e in listing {
                    let path = join(p, &e.name);
                    out.push(match e.stat {
                        Stat::Dir => PackEntry {
                            name: e.name,
                            is_dir: true,
                            node: Node::CorfsDir(c.clone(), path),
                        },
                        Stat::File(x) => self.classify(
                            e.name,
                            Node::CorfsFile(c.clone(), path, x.crc32c),
                            c.depth,
                        )?,
                    });
                }
            }
            Node::Tiles(t) => {
                for header in [true, false] {
                    let name = if header {
                        "header.json"
                    } else {
                        "metadata.json"
                    };
                    out.push(PackEntry {
                        name: name.to_owned(),
                        is_dir: false,
                        node: Node::TilesJson(t.clone(), header),
                    });
                }
                for &z in &t.zooms {
                    out.push(PackEntry {
                        name: z.to_string(),
                        is_dir: true,
                        node: Node::TilesZoom(t.clone(), z),
                    });
                }
            }
            Node::TilesZoom(t, z) => {
                let rows = Rc::new(t.zoom(*z).map_err(|e| at(&self.label(dir), e.into()))?);
                let mut start = 0;
                while start < rows.len() {
                    let x = rows[start].x;
                    let end = start + rows[start..].partition_point(|r| r.x == x);
                    out.push(PackEntry {
                        name: x.to_string(),
                        is_dir: true,
                        node: Node::TilesColumn(t.clone(), *z, rows.clone(), start..end),
                    });
                    start = end;
                }
            }
            Node::TilesColumn(t, z, rows, range) => {
                for row in &rows[range.clone()] {
                    out.push(PackEntry {
                        name: format!("{}.{}", row.y, t.ext),
                        is_dir: false,
                        node: Node::Tile(t.clone(), *z, *row),
                    });
                }
            }
            Node::ZipFile(..) | Node::CorfsFile(..) | Node::TilesJson(..) | Node::Tile(..) => {}
        }
        Ok(())
    }

    fn read(&mut self, file: &Node, f: &mut dyn FnMut(&mut dyn Read) -> Result<()>) -> Result<()> {
        match file {
            Node::Fs(p) => self.fs.read(p, f),
            other => self.read_inner(other, f),
        }
    }

    fn origin(&self, node: &Node) -> Option<String> {
        match node {
            Node::Fs(_) => None,
            Node::Container(c) => Some(format!("expanded from {}", self.label(&c.file))),
            other => Some(self.label(other)),
        }
    }
}
