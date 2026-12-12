use crate::index::{self, Index, enter_spelled};
use crate::progress::{CHUNK, Progress, Reporter};
use crate::tree::{Closed, DirTracker, join, stem};
use crate::{DirEntry, Error, Found, ListKinds, Metadata, Result, io_at};
use corfs_core::{
    Cursor, Extent, HEADER_LEN, Header, Kind, MAX_BLOCK_LEN, Table, crc32c, crc32c_append,
    decode_key, fold_ascii, name_spelling, validate_path,
};
use memmap2::Mmap;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

/// A local archive opened through one shared read-only memory mapping.
///
/// `Clone` is cheap (an `Arc`), and the value is `Send + Sync`, so threads can share it.
/// Lookups take no locks and check no CRCs; call [`verify`](Self::verify) for a full check.
///
/// **Operating condition:** the file must not be modified or truncated while it is
/// open. A read-only mapping does not stop other processes from doing so; changed
/// bytes would show through, and truncation can kill the process with `SIGBUS`.
#[derive(Clone)]
pub struct Archive {
    inner: Arc<Inner>,
}

struct Inner {
    map: Mmap,
    header: Header,
    root: (usize, usize),
}

impl Archive {
    /// Checks the header, the real file length and the root table's CRC; nothing
    /// that grows with the file count.
    pub fn open(path: &Path) -> Result<Archive> {
        let file = std::fs::File::open(path).map_err(|e| io_at(path, e))?;
        let real_len = file.metadata().map_err(|e| io_at(path, e))?.len();
        // Mapping an empty file fails on some platforms; it is truncated either way.
        if real_len < HEADER_LEN as u64 {
            return Err(corfs_core::Error::Truncated.into());
        }
        // SAFETY: memory-mapped bytes may change underneath us if the file is modified or
        // truncated by anyone while mapped (truncation can raise SIGBUS). That is the
        // documented operating condition of `Archive`; every other access is bounds-checked.
        let map = unsafe { Mmap::map(&file).map_err(|e| io_at(path, e))? };
        let header = Header::parse(&map)?;
        if header.archive_length != real_len || map.len() as u64 != real_len {
            return Err(
                corfs_core::Error::Corrupt("archive length does not match file size").into(),
            );
        }
        let root = range(&header.root, header.archive_length)?;
        let root_bytes = map
            .get(root.0..root.1)
            .ok_or(corfs_core::Error::Truncated)?;
        if crc32c(root_bytes) != header.root.crc32c {
            return Err(Error::Corrupt {
                at: "root table".into(),
                cause: corfs_core::Error::ChecksumMismatch,
            });
        }
        Table::parse(root_bytes)?;
        Ok(Archive {
            inner: Arc::new(Inner { map, header, root }),
        })
    }

    pub fn header(&self) -> &Header {
        &self.inner.header
    }

    pub fn file_count(&self) -> u64 {
        self.inner.header.file_count
    }

    /// Number of index blocks (root table entries).
    pub fn block_count(&self) -> usize {
        self.root().map_or(0, |r| r.len())
    }

    /// Bytes of the whole index: the root table plus every index block. Summed from the
    /// block extents in the root, so it costs one step per block and reads no block.
    pub fn index_bytes(&self) -> u64 {
        index::index_bytes(self)
    }

    /// File contents as a slice of the mapping, without copying.
    pub fn get(&self, path: &str) -> Result<Option<&[u8]>> {
        match index::file(self, path)? {
            Some(e) => self.data(&e).map(Some),
            None => Ok(None),
        }
    }

    /// `""` is the root directory.
    pub fn metadata(&self, path: &str) -> Result<Option<Metadata>> {
        index::metadata(self, path)
    }

    /// The entry at `path` (in any ASCII case in a case-insensitive archive) with its
    /// path as stored, and for a file its extent (offset, length, CRC-32C). `""` is the
    /// root directory.
    ///
    /// Cost: as [`metadata`](Self::metadata) in a case-sensitive archive (the stored
    /// path is the one given). In a case-insensitive archive the stored spelling of each
    /// ancestor directory is held by that directory's own entry (spec §6.4), so a path
    /// of `n` components costs `n` lookups (plus one when it is a directory).
    pub fn lookup(&self, path: &str) -> Result<Option<Found>> {
        index::lookup(self, path)
    }

    /// Immediate children of `dir`: its files, then its subdirectories, each group in
    /// key order (spec §6.2; not a mixed name order, and in a case-insensitive archive
    /// `ab` comes before `a`). Names are as spelled in the archive.
    /// A missing directory lists nothing.
    pub fn read_dir(&self, dir: &str) -> Result<Vec<DirEntry>> {
        index::read_dir(self, dir)
    }

    /// Streams the children of `dir` in [`read_dir`](Self::read_dir) order without
    /// materialising the listing; `f` returning `Break` stops it. With `after` (a name
    /// and kind from an earlier listing; a file's `len` is ignored) the listing
    /// continues right after that entry, so a long directory can be paged.
    pub fn for_each_dir_entry<B>(
        &self,
        dir: &str,
        after: Option<(&str, Metadata)>,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        index::for_each_dir_entry(self, dir, after, f)
    }

    /// [`for_each_dir_entry`](Self::for_each_dir_entry) restricted to the files or the
    /// subdirectories of `dir` (or both, which is `for_each_dir_entry`). Only the index
    /// range of the kinds asked for is read: a directory's files and its subdirectories
    /// are separate ranges (spec §6.2). `after` means what it means in the combined
    /// order, so after a directory no file follows and after a file every directory does.
    pub fn for_each_dir_entry_by_kind<B>(
        &self,
        dir: &str,
        kinds: ListKinds,
        after: Option<(&str, Metadata)>,
        f: impl FnMut(&str, Metadata) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        index::for_each_dir_entry_by_kind(self, dir, kinds, after, f)
    }

    pub fn open_file(&self, path: &str) -> Result<Option<File>> {
        let Some(e) = index::file(self, path)? else {
            return Ok(None);
        };
        let (start, end) = range(&e, self.inner.header.archive_length)?;
        Ok(Some(File {
            archive: self.clone(),
            start,
            end,
            pos: 0,
        }))
    }

    /// Every file and directory entry in key order (spec §6.2), across all blocks.
    /// Callers that want only files skip [`Entry::Dir`].
    pub fn entries(&self) -> Entries<'_> {
        Entries {
            archive: self,
            next_block: 0,
            block_len: 0,
            cursor: None,
            prefix: Vec::new(),
            seek: false,
            parent: Vec::new(),
            parent_path_len: 0,
            dir: Vec::new(),
            dir_spelled: Vec::new(),
            path: String::new(),
        }
    }

    /// [`entries`](Self::entries) restricted to everything below directory `dir` (its
    /// files and directories at any depth, not `dir` itself; `""` is the whole archive).
    /// Paths are full archive paths as stored, in key order. `dir` may be given in any
    /// ASCII case in a case-insensitive archive; a missing directory, or a file, yields
    /// nothing.
    ///
    /// The subtree is one contiguous range of keys, those starting with `dir/` (spec
    /// §6.2), so only the blocks holding it are read, plus at most the one before when
    /// the subtree starts on a block boundary (the root cannot tell whether that block
    /// still holds some of it). In a case-insensitive archive the stored spelling of
    /// each directory is looked up once as the scan enters it, as in `entries`; for
    /// `dir` and its ancestors that is a lookup outside the subtree.
    pub fn entries_in(&self, dir: &str) -> Result<Entries<'_>> {
        let mut e = self.entries();
        if dir.is_empty() {
            return Ok(e);
        }
        validate_path(dir.as_bytes())?;
        e.prefix.extend_from_slice(dir.as_bytes());
        if self.inner.header.case_insensitive {
            fold_ascii(&mut e.prefix);
        }
        e.prefix.push(b'/');
        e.next_block = self.root()?.floor(&e.prefix)?.unwrap_or(0);
        e.seek = true;
        Ok(e)
    }

    /// Full check of every structure and every byte the archive references, including
    /// the archive-wide rules of spec §5 and §6.3. Memory is bounded by the listings of
    /// the directories on the current path (see `tree`), not by the archive size.
    pub fn verify(&self) -> Result<()> {
        self.verify_with_progress(|_| ControlFlow::Continue(()))
    }

    /// [`verify`](Self::verify) with progress reports and cancellation (see
    /// [`Progress`] for when `progress` is called; `total_files` is the header's file
    /// count). Paths in the reports are as in `verify`'s messages: in a
    /// case-insensitive archive the parent directories appear folded. A cancelled
    /// check fails with an error for which [`Error::is_cancelled`] is true; the archive
    /// is only ever read.
    pub fn verify_with_progress(
        &self,
        progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut rep = Reporter::new(progress, Some(self.inner.header.file_count));
        // The current path for reports, rebuilt only when the parent changes (as in
        // `Entries`), so that reporting costs no allocation or copy of the parent per entry.
        let mut cur = String::new();
        let mut cur_parent_len = 0;
        // Messages are built only on failure: formatting one per entry would dominate.
        let at = |what: String, cause| Error::Corrupt { at: what, cause };
        let corrupt = |what: String, why| Error::Corrupt {
            at: what,
            cause: corfs_core::Error::Corrupt(why),
        };
        let root = self.root()?;
        root.validate().map_err(|c| at("root table".into(), c))?;
        let len = self.inner.header.archive_length;
        let ci = self.inner.header.case_insensitive;
        let mut roots = root.cursor(0)?;
        let mut prev: Vec<u8> = Vec::new();
        // `prev[..prev_parent]` is the previous key's parent, which decode_key accepted.
        let mut prev_parent = 0;
        // Ancestors and conflicts are judged by paths as searched (folded in a
        // case-insensitive archive, spec §6.4).
        let mut tree = DirTracker::new(ci);
        let mut closed = Vec::new();
        let mut files: u64 = 0;
        for i in 0..root.len() {
            let (root_key, be) = roots
                .next()?
                .ok_or(corfs_core::Error::Corrupt("missing root entry"))?;
            let block_at = || format!("index block {i}");
            let bytes = self.block_bytes(&be).map_err(|c| at(block_at(), c))?;
            if crc32c(bytes) != be.crc32c {
                return Err(at(block_at(), corfs_core::Error::ChecksumMismatch));
            }
            let block = Table::parse(bytes).map_err(|c| at(block_at(), c))?;
            block.validate().map_err(|c| at(block_at(), c))?;
            if block.is_empty() {
                return Err(corrupt(block_at(), "empty index block"));
            }
            let mut c = block.cursor(0)?;
            let mut first = true;
            while let Some((key, e)) = c.next()? {
                if first && key != root_key {
                    return Err(corrupt(block_at(), "first key differs from its root key"));
                }
                first = false;
                let key_at = || format!("{} (in index block {i})", key.escape_ascii());
                if !prev.is_empty() && key <= prev.as_slice() {
                    return Err(corrupt(
                        key_at(),
                        "keys not strictly increasing across blocks",
                    ));
                }
                let d = decode_key(key, ci, &prev[..prev_parent]).map_err(|c| at(key_at(), c))?;
                // Two keys equal up to 0xFE are adjacent: one folded path, twice.
                let id = &key[..d.parent.len() + 1 + stem(d.key_name).len()];
                if ci && prev.starts_with(id) {
                    return Err(corrupt(
                        key_at(),
                        "two entries with the same path ignoring case",
                    ));
                }
                let path_at = || {
                    let p = [d.parent, d.spelling.as_bytes()].concat();
                    format!("{} (in index block {i})", String::from_utf8_lossy(&p))
                };
                let conflict = |c: crate::tree::Conflict| {
                    corrupt(
                        String::from_utf8_lossy(&c.path).into_owned(),
                        "path is both a file and a directory",
                    )
                };
                tree.enter(d.parent_dir(), d.parent_dir(), &mut closed)
                    .map_err(conflict)?;
                check_closed(&mut closed)?;
                if first_of_parent(&prev, prev_parent, d.parent) {
                    cur.clear();
                    // decode_key has validated a parent it had not seen, so this is UTF-8.
                    cur.push_str(std::str::from_utf8(d.parent).unwrap_or_default());
                    cur_parent_len = cur.len();
                }
                cur.truncate(cur_parent_len);
                cur.push_str(d.spelling);
                match d.kind {
                    Kind::File => {
                        let (s, end) = range(&e, len).map_err(|c| at(path_at(), c))?;
                        let data = self
                            .inner
                            .map
                            .get(s..end)
                            .ok_or(corfs_core::Error::Truncated)?;
                        if crc_reporting(data, &mut rep, &cur, true)? != e.crc32c {
                            return Err(at(path_at(), corfs_core::Error::ChecksumMismatch));
                        }
                        tree.add_file(d.key_name);
                        files += 1;
                        rep.file(&cur)?;
                    }
                    Kind::Dir => {
                        if e != Extent::default() {
                            return Err(corrupt(
                                path_at(),
                                "directory entry with a non-zero extent",
                            ));
                        }
                        tree.add_dir_entry(d.key_name).map_err(conflict)?;
                        rep.report(&cur)?;
                    }
                }
                prev_parent = d.parent.len();
                prev.clear();
                prev.extend_from_slice(key);
            }
        }
        tree.finish(&mut closed);
        check_closed(&mut closed)?;
        if files != self.inner.header.file_count {
            return Err(corrupt(
                "header".into(),
                "file_count does not match the number of file entries",
            ));
        }
        Ok(())
    }

    fn root(&self) -> Result<Table<'_>> {
        let (s, e) = self.inner.root;
        let bytes = self
            .inner
            .map
            .get(s..e)
            .ok_or(corfs_core::Error::Truncated)?;
        Ok(Table::parse(bytes)?)
    }

    fn block_bytes(&self, e: &Extent) -> corfs_core::Result<&[u8]> {
        if e.length > MAX_BLOCK_LEN {
            return Err(corfs_core::Error::Corrupt("index block larger than 16 MiB"));
        }
        let (s, end) = range(e, self.inner.header.archive_length)?;
        self.inner
            .map
            .get(s..end)
            .ok_or(corfs_core::Error::Truncated)
    }

    fn data(&self, e: &Extent) -> Result<&[u8]> {
        let (s, end) = range(e, self.inner.header.archive_length)?;
        Ok(self
            .inner
            .map
            .get(s..end)
            .ok_or(corfs_core::Error::Truncated)?)
    }
}

impl Index for Archive {
    type Block<'a> = &'a [u8];

    fn header(&self) -> &Header {
        &self.inner.header
    }

    fn root(&self) -> Result<Table<'_>> {
        Archive::root(self)
    }

    fn block(&self, i: usize) -> Result<&[u8]> {
        Ok(self.block_bytes(&self.root()?.extent(i)?)?)
    }
}

/// Whether a key with parent `parent` is the first after keys with another parent
/// (`prev[..prev_parent]` is the previous key's parent; `prev` is empty before the first).
fn first_of_parent(prev: &[u8], prev_parent: usize, parent: &[u8]) -> bool {
    prev.is_empty() || prev.get(..prev_parent) != Some(parent)
}

/// CRC-32C of `data`, reporting between chunks so that a large file shows progress and
/// can be cancelled part way. The bytes are counted as done only if `count`.
pub(crate) fn crc_reporting<F: FnMut(&Progress<'_>) -> ControlFlow<()>>(
    data: &[u8],
    rep: &mut Reporter<F>,
    path: &str,
    count: bool,
) -> Result<u32> {
    let mut crc = 0;
    let mut chunks = data.chunks(CHUNK).peekable();
    while let Some(c) = chunks.next() {
        crc = crc32c_append(crc, c);
        rep.bytes(
            if count { c.len() } else { 0 },
            path,
            chunks.peek().is_some(),
        )?;
    }
    Ok(crc)
}

/// Every directory that has entries beneath it must have a directory entry (spec §6.3).
fn check_closed(closed: &mut Vec<Closed>) -> Result<()> {
    for c in closed.drain(..) {
        if let Some(s) = c.subdirs.iter().find(|s| c.entries.find(stem(s)).is_none()) {
            return Err(Error::Corrupt {
                at: String::from_utf8_lossy(&join(&c.path, name_spelling(s))).into_owned(),
                cause: corfs_core::Error::Corrupt("directory has entries but no directory entry"),
            });
        }
    }
    Ok(())
}

/// Checked `usize` range of an extent within the archive.
fn range(e: &Extent, archive_length: u64) -> corfs_core::Result<(usize, usize)> {
    e.check_within(archive_length)?;
    let s = usize::try_from(e.offset);
    let end = e.end().map(usize::try_from);
    match (s, end) {
        (Ok(s), Some(Ok(end))) => Ok((s, end)),
        _ => Err(corfs_core::Error::Corrupt("extent does not fit in memory")),
    }
}

/// One index entry, as yielded by [`Archive::entries`].
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Entry<'p, 'a> {
    File {
        path: &'p str,
        data: &'a [u8],
        extent: Extent,
    },
    Dir {
        path: &'p str,
    },
}

/// Sequential scan of every entry in key order; a lending iterator like [`Cursor`], so
/// paths are not allocated per entry. Every key is decoded with full validation.
///
/// Paths are as spelled in the archive. In a case-insensitive archive keys hold only
/// folded parents (spec §6.4), so each directory's spelling is looked up once each
/// time the scan enters it (one lookup per directory, not per entry).
pub struct Entries<'a> {
    archive: &'a Archive,
    next_block: usize,
    block_len: usize,
    cursor: Option<Cursor<'a>>,
    /// Only keys starting with this are yielded (`entries_in`); the scan ends at the
    /// first key past them.
    prefix: Vec<u8>,
    /// The next block loaded is the first of the scan: start at the prefix within it.
    seek: bool,
    /// Parent prefix of the previous key, already validated, and the length of its
    /// spelled form at the start of `path`: consecutive keys mostly share their parent,
    /// which then is neither validated nor copied again.
    parent: Vec<u8>,
    parent_path_len: usize,
    /// The current parent directory as searched and as spelled (equal lengths).
    dir: Vec<u8>,
    dir_spelled: Vec<u8>,
    path: String,
}

impl<'a> Entries<'a> {
    /// Ends the scan for good: later calls yield nothing either.
    fn end<T>(&mut self) -> Option<T> {
        self.next_block = usize::MAX;
        self.cursor = None;
        None
    }

    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<Entry<'_, 'a>>> {
        // Advance to a block with entries left (only an empty, corrupt block has none).
        while self
            .cursor
            .as_ref()
            .is_none_or(|c| c.index() >= self.block_len)
        {
            // Parsing the root is O(1), so it is cheaper to redo than to store with its error.
            let root = self.archive.root()?;
            if self.next_block >= root.len() {
                self.cursor = None;
                return Ok(None);
            }
            // A later block starts with its root key; if that is past the prefix, so is
            // the whole block, which then need not be read.
            if !self.seek && !self.prefix.is_empty() {
                let within = root.cursor(self.next_block).and_then(|mut c| {
                    Ok(c.next()?.is_some_and(|(k, _)| k.starts_with(&self.prefix)))
                });
                // A root key that cannot be read ends the scan too, so that a caller who
                // keeps going after the error is not handed it forever.
                if !matches!(within, Ok(true)) {
                    self.end::<()>();
                    within?;
                    return Ok(None);
                }
            }
            // Advance first so a caller that keeps going after an error cannot loop forever.
            self.next_block += 1;
            let block = Table::parse(Index::block(self.archive, self.next_block - 1)?)?;
            self.block_len = block.len();
            let start = if std::mem::take(&mut self.seek) {
                block.lower_bound(&self.prefix)?
            } else {
                0
            };
            self.cursor = Some(block.cursor(start)?);
        }
        let Some(cursor) = self.cursor.as_mut() else {
            return Ok(None);
        };
        let (key, e) = cursor
            .next()?
            .ok_or(corfs_core::Error::Corrupt("missing entry"))?;
        if !key.starts_with(&self.prefix) {
            return Ok(self.end());
        }
        let ci = self.archive.inner.header.case_insensitive;
        let d = decode_key(key, ci, &self.parent).map_err(|cause| Error::Corrupt {
            at: key.escape_ascii().to_string(),
            cause,
        })?;
        let utf8 =
            |b| std::str::from_utf8(b).map_err(|_| corfs_core::Error::Corrupt("path is not UTF-8"));
        if d.parent != self.parent.as_slice() {
            // Back to the root's (empty) state first, so that a failure below cannot
            // leave a stale prefix for the next key.
            self.parent.clear();
            self.path.clear();
            self.parent_path_len = 0;
            if ci {
                enter_spelled(
                    self.archive,
                    d.parent_dir(),
                    &mut self.dir,
                    &mut self.dir_spelled,
                )?;
                self.path.push_str(utf8(&self.dir_spelled)?);
                if !self.path.is_empty() {
                    self.path.push('/');
                }
            } else {
                self.path.push_str(utf8(d.parent)?);
            }
            self.parent_path_len = self.path.len();
            self.parent.extend_from_slice(d.parent);
        }
        self.path.truncate(self.parent_path_len);
        self.path.push_str(d.spelling);
        let path = self.path.as_str();
        Ok(Some(match d.kind {
            Kind::File => Entry::File {
                path,
                data: self.archive.data(&e)?,
                extent: e,
            },
            Kind::Dir => Entry::Dir { path },
        }))
    }
}

/// An open file: a range of the archive with its own position.
pub struct File {
    archive: Archive,
    start: usize,
    end: usize,
    pos: u64,
}

impl File {
    pub fn as_bytes(&self) -> &[u8] {
        // The range was checked against the mapping when the file was opened.
        self.archive
            .inner
            .map
            .get(self.start..self.end)
            .unwrap_or_default()
    }

    pub fn len(&self) -> u64 {
        (self.end - self.start) as u64
    }

    pub fn is_empty(&self) -> bool {
        self.end == self.start
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let bytes = self.as_bytes();
        let rest = usize::try_from(self.pos)
            .ok()
            .and_then(|p| bytes.get(p..))
            .unwrap_or_default();
        let n = rest.len().min(buf.len());
        buf[..n].copy_from_slice(&rest[..n]);
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let (base, delta) = match to {
            SeekFrom::Start(p) => (p, 0),
            SeekFrom::End(d) => (self.len(), d),
            SeekFrom::Current(d) => (self.pos, d),
        };
        self.pos = base.checked_add_signed(delta).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start or overflow")
        })?;
        Ok(self.pos)
    }
}
