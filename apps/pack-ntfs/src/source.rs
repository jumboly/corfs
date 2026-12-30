//! The NTFS layer: a directory of an NTFS volume as a [`PackSource`], read with the
//! `ntfs-ng` crate from a [`Device`] and nothing else.
//!
//! It lists what packing the same directory through the file system would list, or
//! fails. Directories are listed by walking their `$I30` index from the root node, as
//! the OS lists them (not by scanning `$MFT` and joining parent references, which would
//! need rules for orphaned, deleted and unreachable records that the OS never shows):
//! entries by their Win32/POSIX names (DOS 8.3 aliases are skipped, as the OS does not
//! list them), every name of a hard-linked file as its own path. A file is its unnamed
//! data stream (alternate streams are ignored, as `File::open` reads only the main one),
//! decompressed when compressed, with sparse runs and the part past the initialized size
//! as zeros, as the OS reads them. What the file system would not give as a plain file
//! or directory, or what this reader cannot give byte for byte as the OS would, is an
//! error: reparse points (symbolic links, junctions, and any other kind, whose contents
//! the OS would produce from elsewhere), encrypted data, and any part of a stream that
//! `ntfs-ng` reports as unreadable rather than as data or zeros. So is a volume that was not
//! detached cleanly (see [`crate::clean`]).

use crate::clean;
use crate::device::{Cache, Device};
use corfs::{Error, PackEntry, PackSource, Result};
use ntfs_ng::record::{FileReference, Record};
use ntfs_ng::source::ReadAt;
use ntfs_ng::value::{
    AttributeList, FileName, IndexBlock, IndexEntry, IndexRoot, Namespace, StandardInformation,
    file_attributes, index_entry_flags, volume_flags,
};
use ntfs_ng::volume::Volume;
use ntfs_ng::volume::stream::{HoleKind, Piece, StreamReader};
use ntfs_ng::{records, types};
use std::collections::HashSet;
use std::io::{self, Read};
use std::sync::Mutex;

/// A [`Device`] as `ntfs-ng` reads it: by position, through a shared reference. The
/// lock is never contended (one thread packs); it is what `ReadAt`'s `Sync` asks for.
struct Shared(Mutex<Cache<Box<dyn Device>>>, u64);

impl ReadAt for Shared {
    fn len(&self) -> u64 {
        self.1
    }

    fn read_exact_at(&self, offset: u64, buf: &mut [u8]) -> io::Result<()> {
        self.0
            .lock()
            .map_err(|_| io::Error::other("device lock poisoned"))?
            .read_exact_at(offset, buf)
    }
}

/// A file or directory of the volume: its file record and where the walk found it.
#[derive(Debug, Clone)]
pub struct Node {
    /// The file reference its directory entry holds: record number and sequence number,
    /// which must still be the record's (else the entry is stale).
    reference: FileReference,
    /// Its path below the packed directory, for error messages.
    path: String,
}

/// The tree below one directory of an NTFS volume, optionally pruned to one subtree (see
/// [`NtfsSource::select`]).
pub struct NtfsSource {
    vol: Volume<Shared>,
    root: FileReference,
    /// The subtree to walk, by components; empty for everything.
    target: Vec<String>,
    /// The directories listed so far (their record numbers). NTFS has one name for each,
    /// so that a second listing means a malformed volume, whose tree could be endless.
    listed: HashSet<u64>,
    /// The name of directory indexes, `$I30`, in UTF-16.
    i30: Vec<u16>,
}

fn nt(at: &str, e: impl std::fmt::Display) -> Error {
    bad(at, &format!("NTFS: {e}"))
}

fn bad(at: &str, what: &str) -> Error {
    // The packed directory itself has an empty path.
    let at = if at.is_empty() { "/" } else { at };
    Error::InvalidInput(format!("{at}: {what}"))
}

fn reparse(at: &str) -> Error {
    bad(
        at,
        "a reparse point (symlinks, junctions and other reparse points are not supported)",
    )
}

fn unclean(why: &str) -> Error {
    Error::InvalidInput(format!(
        "the NTFS volume was not detached cleanly: {why}. Files could be missing or old. \
         Mount a copy of the image in Windows, detach it cleanly, and pack that copy"
    ))
}

/// The longest path an archive can hold. Checked while listing, so that directories nested
/// without end are an error before the walk runs out of stack.
const MAX_PATH_LEN: usize = 4095;
/// Bytes read from a stream at a time.
const CHUNK: u64 = 1 << 20;
/// Index entries flag of a directory in `$FILE_NAME` attributes.
const IS_DIRECTORY: u32 = file_attributes::DIRECTORY;

impl NtfsSource {
    /// The directory `dir` (components separated by `/` or `\`, matched ignoring ASCII
    /// case as Windows would; empty for the root) of the NTFS volume on `dev`. Fails when
    /// the volume was not detached cleanly.
    pub fn new(dev: Box<dyn Device>, dir: &str) -> Result<NtfsSource> {
        let len = dev.len();
        let vol =
            Volume::open(Shared(Mutex::new(Cache::new(dev)), len)).map_err(|e| nt("volume", e))?;
        check_clean(&vol)?;
        let mut buf = Vec::new();
        let root = vol
            .record(records::ROOT, &mut buf)
            .map_err(|e| nt("volume", e))?
            .reference(records::ROOT);
        let mut source = NtfsSource {
            vol,
            root,
            target: Vec::new(),
            listed: HashSet::new(),
            i30: "$I30".encode_utf16().collect(),
        };
        let mut reference = root;
        let mut at = String::new();
        for name in dir.split(['/', '\\']).filter(|c| !c.is_empty()) {
            let node = Node {
                reference,
                path: at.clone(),
            };
            let mut children = Vec::new();
            source.children(&node, &mut children)?;
            at = if at.is_empty() {
                name.to_owned()
            } else {
                format!("{at}/{name}")
            };
            let mut hits = children
                .iter()
                .filter(|c| c.name.eq_ignore_ascii_case(name) && c.is_dir);
            reference = match (hits.next(), hits.next()) {
                (Some(c), None) => c.node.reference,
                (None, _) => return Err(bad(&at, "no such directory in the volume")),
                (Some(_), Some(_)) => return Err(bad(&at, "matches several directories")),
            };
        }
        source.root = reference;
        source.listed.clear();
        Ok(source)
    }

    /// Makes the next walk keep just the path down to the subtree `target` (components
    /// below the packed directory) and everything under it, as `corfs pack --split-depth`
    /// packs one split directory. The volume stays open, so that many can be packed.
    pub fn select(&mut self, target: Vec<String>) {
        self.target = target;
        self.listed.clear();
    }

    /// The directories at exactly `depth` below the packed one (their paths, sorted) and
    /// how many files lie above that depth. Only directories above it are read.
    pub fn split(&mut self, depth: usize) -> Result<(Vec<String>, u64)> {
        self.listed.clear();
        let (mut found, mut files) = (Vec::new(), 0);
        let mut pending = vec![(self.root(), 0)];
        while let Some((dir, d)) = pending.pop() {
            if d == depth {
                found.push(dir.path);
                continue;
            }
            let mut children = Vec::new();
            self.children(&dir, &mut children)?;
            for c in children {
                if c.is_dir {
                    pending.push((c.node, d + 1));
                } else {
                    files += 1;
                }
            }
        }
        found.sort();
        Ok((found, files))
    }

    /// Reads the base record `node` refers to into `buf`, checking that it is still the
    /// one its directory entry meant (in use, a base record, the same sequence number) and
    /// nothing this reader refuses. Returns its attribute list too, if it has one.
    fn record<'b>(
        &self,
        node: &Node,
        buf: &'b mut Vec<u8>,
    ) -> Result<(Record<'b>, Option<Vec<u8>>)> {
        let at = &node.path;
        let rec = self
            .vol
            .record(node.reference.record, buf)
            .map_err(|e| nt(at, e))?;
        let h = rec.header();
        if !h.in_use() || !h.is_base() || h.sequence != node.reference.sequence {
            return Err(bad(
                at,
                "its directory entry does not match its file record (stale entry)",
            ));
        }
        let si = rec
            .find(types::STANDARD_INFORMATION)
            .ok_or_else(|| bad(at, "no $STANDARD_INFORMATION"))?;
        let si = si
            .value()
            .map_err(|e| nt(at, e))
            .and_then(|v| StandardInformation::parse(v).map_err(|e| nt(at, e)))?;
        if si.attributes & file_attributes::REPARSE_POINT != 0 {
            return Err(reparse(at));
        }
        if si.attributes & file_attributes::ENCRYPTED != 0 {
            return Err(bad(at, "encrypted NTFS data (not supported)"));
        }
        // The attribute itself too, in this record or an extension: the flag is only a
        // copy, and without it the data would be packed as if it were the file's.
        for a in rec.attributes() {
            if a.map_err(|e| nt(at, e))?.type_code() == types::REPARSE_POINT {
                return Err(reparse(at));
            }
        }
        let list = self.vol.attribute_list(&rec).map_err(|e| nt(at, e))?;
        for entry in AttributeList::new(list.as_deref().unwrap_or_default()) {
            if entry.map_err(|e| nt(at, e))?.attribute_type == types::REPARSE_POINT {
                return Err(reparse(at));
            }
        }
        Ok((rec, list))
    }

    /// The children of directory `dir`: every entry of its `$I30` index, from
    /// the root node through the index blocks its entries point to.
    fn children(&mut self, dir: &Node, out: &mut Vec<PackEntry<Node>>) -> Result<()> {
        let at = &dir.path;
        if !self.listed.insert(dir.reference.record) {
            return Err(bad(at, "the directory is in the volume's tree twice"));
        }
        let mut buf = Vec::new();
        let (rec, list) = self.record(dir, &mut buf)?;
        if !rec.is_directory() {
            return Err(bad(
                at,
                "listed as a directory but its file record is not one",
            ));
        }
        let root_attr = rec
            .attributes()
            .map_while(|a| a.ok())
            .find(|a| {
                a.type_code() == types::INDEX_ROOT && a.name().is_ok_and(|n| n.eq_units(&self.i30))
            })
            .ok_or_else(|| bad(at, "directory without an $I30 index root"))?;
        let value = root_attr.value().map_err(|e| nt(at, e))?;
        let root = IndexRoot::parse(value).map_err(|e| nt(at, e))?;
        if root.attribute_type != types::FILE_NAME {
            return Err(bad(at, "$I30 does not index file names"));
        }
        let mut pending = Vec::new();
        for entry in root.entries(value).map_err(|e| nt(at, e))? {
            let entry = entry.map_err(|e| nt(at, e))?;
            self.entry(dir, &entry, &mut pending, out)?;
        }
        if pending.is_empty() {
            return Ok(());
        }

        // The index blocks, through $INDEX_ALLOCATION (in extension records too).
        let (map, sizes) = self
            .vol
            .runs(
                dir.reference.record,
                &rec,
                list.as_deref(),
                types::INDEX_ALLOCATION,
                &self.i30,
            )
            .map_err(|e| nt(at, e))?
            .ok_or_else(|| bad(at, "large $I30 index without an index allocation"))?;
        let block = u64::from(root.index_block_size);
        if !(512..=65536).contains(&block) || !block.is_power_of_two() {
            return Err(bad(at, "bad $I30 index block size"));
        }
        // VCNs count clusters, or 512-byte units when a block is smaller than a cluster.
        let unit = if block >= self.vol.cluster_size() {
            self.vol.cluster_size()
        } else {
            512
        };
        let mut reader = StreamReader::new(&self.vol, map, sizes);
        let mut seen = HashSet::new();
        let mut node = Vec::new();
        while let Some(vcn) = pending.pop() {
            // Each block once: a malformed index could point back up the tree.
            if !seen.insert(vcn) {
                return Err(bad(at, "$I30 index refers to a block twice"));
            }
            let start = vcn
                .checked_mul(unit)
                .filter(|s| s.checked_add(block).is_some_and(|e| e <= sizes.data))
                .ok_or_else(|| bad(at, "$I30 index block past its allocation"))?;
            read_range(&mut reader, start, block, &mut node).map_err(|e| nt(at, e))?;
            let ib = IndexBlock::fixup(&mut node).map_err(|e| nt(at, e))?;
            if ib.vcn != vcn {
                return Err(bad(at, "$I30 index block is not the one referred to"));
            }
            for entry in ib.entries().map_err(|e| nt(at, e))? {
                let entry = entry.map_err(|e| nt(at, e))?;
                self.entry(dir, &entry, &mut pending, out)?;
            }
        }
        Ok(())
    }

    /// Takes one index entry of directory `dir`: its child block to `pending`, its name
    /// (unless the last entry, which has none) to `out`.
    fn entry(
        &self,
        dir: &Node,
        entry: &IndexEntry<'_>,
        pending: &mut Vec<u64>,
        out: &mut Vec<PackEntry<Node>>,
    ) -> Result<()> {
        let at = &dir.path;
        if entry.flags & index_entry_flags::NODE != 0 {
            // Skipping the child would leave out its files unnoticed.
            let vcn = entry
                .child_vcn()
                .ok_or_else(|| bad(at, "$I30 index entry with a child block but no VCN"))?;
            pending.push(vcn);
        }
        if entry.is_last() {
            return Ok(());
        }
        let key = entry
            .key()
            .ok_or_else(|| bad(at, "directory index entry without a name"))?;
        let fname = FileName::parse(key).map_err(|e| nt(at, e))?;
        if fname.parent != dir.reference {
            return Err(bad(
                at,
                "a directory entry names another directory as its parent",
            ));
        }
        if fname.namespace == Namespace::Dos {
            return Ok(());
        }
        let reference = entry.file_reference();
        // The volume's own metadata files, and the root's entry for itself (`.`), which
        // the OS does not list.
        if reference.record < records::FIRST_USER {
            return Ok(());
        }
        let mut name = String::new();
        fname
            .name
            .push_strict(&mut name)
            .map_err(|_| bad(at, "a file name is not valid UTF-16"))?;
        let path = if at.is_empty() {
            name.clone()
        } else {
            format!("{at}/{name}")
        };
        if path.len() > MAX_PATH_LEN {
            return Err(bad(&path, "longer than the 4095 bytes an archive can hold"));
        }
        // The index's copy of the attributes is enough to refuse a link early, as
        // listing a directory does; the file record is checked again when read.
        if fname.attributes & file_attributes::REPARSE_POINT != 0 {
            return Err(reparse(&path));
        }
        out.push(PackEntry {
            name,
            is_dir: fname.attributes & IS_DIRECTORY != 0,
            node: Node { reference, path },
        });
        Ok(())
    }
}

/// Fails unless the volume says that it was detached cleanly: the dirty flag of `$Volume`
/// and the restart pages of `$LogFile`.
fn check_clean(vol: &Volume<Shared>) -> Result<()> {
    let info = vol.information().map_err(|e| nt("$Volume", e))?;
    if info.flags & volume_flags::DIRTY != 0 {
        return Err(unclean("it is marked dirty (to be checked by chkdsk)"));
    }
    let at = "$LogFile";
    let mut buf = Vec::new();
    let rec = vol
        .record(records::LOG_FILE, &mut buf)
        .map_err(|e| nt(at, e))?;
    let list = vol.attribute_list(&rec).map_err(|e| nt(at, e))?;
    let (map, sizes) = vol
        .runs(records::LOG_FILE, &rec, list.as_deref(), types::DATA, &[])
        .map_err(|e| nt(at, e))?
        .ok_or_else(|| bad(at, "no data stream"))?;
    let mut reader = StreamReader::new(vol, map, sizes);
    let problem = clean::problem(sizes.data, &mut |start, len| {
        let mut out = Vec::new();
        read_range(&mut reader, start, len, &mut out)?;
        Ok(out)
    })
    .map_err(|e| nt(at, e))?;
    problem.map_or(Ok(()), |why| Err(unclean(why)))
}

/// Reads `len` bytes of a stream at `start` into `out`: the holes of a sparse or compressed
/// stream and the part past the initialized size as zeros, any other hole an error.
fn read_range(
    reader: &mut StreamReader<'_, Shared>,
    start: u64,
    len: u64,
    out: &mut Vec<u8>,
) -> io::Result<()> {
    out.clear();
    let want = usize::try_from(len).map_err(|_| io::Error::other("range too large"))?;
    // In any other stream a run without clusters is damage, not zeros.
    let holes = reader.sizes().sparse || reader.sizes().compressed;
    reader.read(
        start..start.saturating_add(len),
        None,
        &mut |offset, piece| {
            if offset != start + out.len() as u64 {
                return Err(io::Error::other("stream pieces out of order"));
            }
            match piece {
                Piece::Data(d) if d.len() <= want - out.len() => out.extend_from_slice(d),
                Piece::Hole(n, kind)
                    if (kind == HoleKind::Uninitialized || (kind == HoleKind::Sparse && holes))
                        && n <= (want - out.len()) as u64 =>
                {
                    out.resize(out.len() + n as usize, 0);
                }
                Piece::Hole(_, kind) => {
                    return Err(io::Error::new(
                        io::ErrorKind::InvalidData,
                        format!("part of the stream cannot be read ({kind:?})"),
                    ));
                }
                Piece::Data(_) => return Err(io::Error::other("stream piece past the range")),
            }
            Ok(())
        },
    )?;
    if out.len() != want {
        return Err(io::Error::new(
            io::ErrorKind::UnexpectedEof,
            "stream shorter than its size",
        ));
    }
    Ok(())
}

/// A non-resident stream as a [`Read`], a chunk at a time.
struct StreamRead<'v> {
    reader: StreamReader<'v, Shared>,
    pos: u64,
    len: u64,
    buf: Vec<u8>,
    at: usize,
}

impl Read for StreamRead<'_> {
    fn read(&mut self, out: &mut [u8]) -> io::Result<usize> {
        if self.at >= self.buf.len() {
            if self.pos >= self.len {
                return Ok(0);
            }
            let n = CHUNK.min(self.len - self.pos);
            read_range(&mut self.reader, self.pos, n, &mut self.buf)?;
            self.pos += n;
            self.at = 0;
        }
        let src = self.buf.get(self.at..).unwrap_or_default();
        let n = src.len().min(out.len());
        out[..n].copy_from_slice(&src[..n]);
        self.at += n;
        Ok(n)
    }
}

impl PackSource for NtfsSource {
    type Node = Node;

    fn root(&self) -> Node {
        Node {
            reference: self.root,
            path: String::new(),
        }
    }

    fn list(&mut self, dir: &Node, out: &mut Vec<PackEntry<Node>>) -> Result<()> {
        let depth = match dir.path.as_str() {
            "" => 0,
            path => path.split('/').count(),
        };
        let mut children = Vec::new();
        self.children(dir, &mut children)?;
        if let Some(next) = self.target.get(depth) {
            children.retain(|c| c.is_dir && &c.name == next);
        }
        out.append(&mut children);
        Ok(())
    }

    fn read(&mut self, file: &Node, f: &mut dyn FnMut(&mut dyn Read) -> Result<()>) -> Result<()> {
        let at = &file.path;
        let mut buf = Vec::new();
        let (rec, list) = self.record(file, &mut buf)?;
        if rec.is_directory() {
            return Err(bad(
                at,
                "listed as a file but its file record is a directory",
            ));
        }
        let rewrap = |e: Error| match e {
            // Rewrapping would lose the cancellation the error carries.
            e if e.is_cancelled() => e,
            Error::Io(io) => Error::Io(io::Error::new(io.kind(), format!("{at}: {io}"))),
            other => other,
        };
        let data = rec
            .attributes()
            .map_while(|a| a.ok())
            .find(|a| a.type_code() == types::DATA && a.is_unnamed());
        if let Some(a) = &data {
            if a.is_encrypted() {
                return Err(bad(at, "encrypted NTFS data (not supported)"));
            }
            if a.is_resident() {
                let mut v = a.value().map_err(|e| nt(at, e))?;
                return f(&mut v).map_err(rewrap);
            }
        }
        match self
            .vol
            .runs(
                file.reference.record,
                &rec,
                list.as_deref(),
                types::DATA,
                &[],
            )
            .map_err(|e| nt(at, e))?
        {
            Some((map, sizes)) => {
                let mut r = StreamRead {
                    reader: StreamReader::new(&self.vol, map, sizes),
                    pos: 0,
                    len: sizes.data,
                    buf: Vec::new(),
                    at: 0,
                };
                f(&mut r).map_err(rewrap)
            }
            None if data.is_none() => {
                // Not in the base record: a resident stream in an extension record.
                let list = list.ok_or_else(|| bad(at, "no data stream"))?;
                let v = self.resident_in_extension(file, &rec, &list)?;
                f(&mut v.as_slice()).map_err(rewrap)
            }
            None => Err(bad(at, "data stream that is neither resident nor mapped")),
        }
    }
}

impl NtfsSource {
    /// The value of the unnamed `$DATA`, resident in one of `rec`'s extension records.
    fn resident_in_extension(&self, file: &Node, rec: &Record<'_>, list: &[u8]) -> Result<Vec<u8>> {
        let at = &file.path;
        let base = rec.reference(file.reference.record);
        let mut buf = Vec::new();
        for entry in AttributeList::new(list) {
            let entry = entry.map_err(|e| nt(at, e))?;
            if entry.attribute_type != types::DATA || !entry.name.is_empty() {
                continue;
            }
            let ext = self
                .vol
                .extension(base, &entry, &mut buf)
                .map_err(|e| nt(at, e))?;
            let attr = ext
                .attributes()
                .map_while(|a| a.ok())
                .find(|a| a.instance() == entry.attribute_id && a.type_code() == types::DATA)
                .ok_or_else(|| bad(at, "data stream missing from its extension record"))?;
            if attr.is_encrypted() {
                return Err(bad(at, "encrypted NTFS data (not supported)"));
            }
            if !attr.is_resident() {
                return Err(bad(at, "data stream that is neither resident nor mapped"));
            }
            return Ok(attr.value().map_err(|e| nt(at, e))?.to_vec());
        }
        Err(bad(at, "no data stream"))
    }
}
