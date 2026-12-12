use crate::{ConflictCheck, Error, Result};
use corfs_core::{
    Cursor, DirWalk, Extent, HEADER_LEN, Header, MAX_BLOCK_LEN, Table, crc32c, validate_path,
};
use memmap2::Mmap;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum Metadata {
    File { len: u64 },
    Dir,
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DirEntry {
    pub name: String,
    pub kind: Metadata,
}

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
        let file = std::fs::File::open(path)?;
        let real_len = file.metadata()?.len();
        // Mapping an empty file fails on some platforms; it is truncated either way.
        if real_len < HEADER_LEN as u64 {
            return Err(corfs_core::Error::Truncated.into());
        }
        // SAFETY: memory-mapped bytes may change underneath us if the file is modified or
        // truncated by anyone while mapped (truncation can raise SIGBUS). That is the
        // documented operating condition of `Archive`; every other access is bounds-checked.
        let map = unsafe { Mmap::map(&file)? };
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

    /// File contents as a slice of the mapping, without copying.
    pub fn get(&self, path: &str) -> Result<Option<&[u8]>> {
        match self.lookup(path.as_bytes())? {
            Some(e) => self.data(&e).map(Some),
            None => Ok(None),
        }
    }

    /// `""` is the root directory. Directories exist only as prefixes of file paths.
    pub fn metadata(&self, path: &str) -> Result<Option<Metadata>> {
        if path.is_empty() {
            return Ok(Some(Metadata::Dir));
        }
        if let Some(e) = self.lookup(path.as_bytes())? {
            return Ok(Some(Metadata::File { len: e.length }));
        }
        let mut q = Vec::with_capacity(path.len() + 1);
        q.extend_from_slice(path.as_bytes());
        q.push(b'/');
        // See `Table::has_prefix`: at most one block is needed.
        let root = self.root()?;
        if root.has_prefix(&q)? {
            return Ok(Some(Metadata::Dir));
        }
        if let Some(b) = root.floor(&q)? {
            if self.block(&root, b)?.has_prefix(&q)? {
                return Ok(Some(Metadata::Dir));
            }
        }
        Ok(None)
    }

    /// Immediate children of `dir` in key order. A missing directory lists nothing.
    pub fn read_dir(&self, dir: &str) -> Result<Vec<DirEntry>> {
        let mut out = Vec::new();
        self.for_each_dir_entry(dir, |name, kind| {
            out.push(DirEntry {
                name: name.to_owned(),
                kind,
            });
            Ok(())
        })?;
        Ok(out)
    }

    /// Streams the children of `dir` without materialising the listing. The first
    /// error returned by `f` stops the walk and is returned.
    pub fn for_each_dir_entry(
        &self,
        dir: &str,
        mut f: impl FnMut(&str, Metadata) -> Result<()>,
    ) -> Result<()> {
        let root = self.root()?;
        let mut walk = DirWalk::new(&root, dir.as_bytes())?;
        let mut failed = None;
        while let Some(b) = walk.next_block() {
            let block = self.block(&root, b)?;
            walk.feed(&root, &block, |name, extent| {
                if failed.is_none() {
                    let kind = extent.map_or(Metadata::Dir, |e| Metadata::File { len: e.length });
                    failed = f(name, kind).err();
                }
            })?;
            if let Some(e) = failed {
                return Err(e);
            }
        }
        Ok(())
    }

    pub fn open_file(&self, path: &str) -> Result<Option<File>> {
        let Some(e) = self.lookup(path.as_bytes())? else {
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

    /// Every file in key order, across all blocks.
    pub fn entries(&self) -> Entries<'_> {
        Entries {
            archive: self,
            next_block: 0,
            block_len: 0,
            cursor: None,
        }
    }

    /// Full check of every structure and every byte the archive references.
    pub fn verify(&self) -> Result<()> {
        let at = |what: String| move |cause| Error::Corrupt { at: what, cause };
        let root = self.root()?;
        root.validate().map_err(at("root table".into()))?;
        let len = self.inner.header.archive_length;
        let mut roots = root.cursor(0)?;
        let mut prev: Vec<u8> = Vec::new();
        let mut conflicts = ConflictCheck::default();
        let mut total: u64 = 0;
        for i in 0..root.len() {
            let (root_key, be) = roots
                .next()?
                .ok_or(corfs_core::Error::Corrupt("missing root entry"))?;
            let block_at = || format!("index block {i}");
            let bytes = self.block_bytes(&be).map_err(at(block_at()))?;
            if crc32c(bytes) != be.crc32c {
                return Err(at(block_at())(corfs_core::Error::ChecksumMismatch));
            }
            let block = Table::parse(bytes).map_err(at(block_at()))?;
            block.validate().map_err(at(block_at()))?;
            let mut c = block.cursor(0)?;
            let mut first = true;
            while let Some((key, fe)) = c.next()? {
                let path_at = || format!("{} (in index block {i})", String::from_utf8_lossy(key));
                if first && key != root_key {
                    return Err(at(block_at())(corfs_core::Error::Corrupt(
                        "first key differs from its root key",
                    )));
                }
                first = false;
                if !prev.is_empty() && key <= prev.as_slice() {
                    return Err(at(path_at())(corfs_core::Error::Corrupt(
                        "keys not strictly increasing across blocks",
                    )));
                }
                validate_path(key).map_err(at(path_at()))?;
                if conflicts.conflict(key).is_some() {
                    return Err(at(path_at())(corfs_core::Error::Corrupt(
                        "path is beneath another file",
                    )));
                }
                conflicts.push(key);
                let (s, e) = range(&fe, len).map_err(|_| {
                    at(path_at())(corfs_core::Error::Corrupt("extent out of archive range"))
                })?;
                let data = self
                    .inner
                    .map
                    .get(s..e)
                    .ok_or(corfs_core::Error::Truncated)?;
                if crc32c(data) != fe.crc32c {
                    return Err(at(path_at())(corfs_core::Error::ChecksumMismatch));
                }
                prev.clear();
                prev.extend_from_slice(key);
                total += 1;
            }
            if first {
                return Err(at(block_at())(corfs_core::Error::Corrupt(
                    "empty index block",
                )));
            }
        }
        if total != self.inner.header.file_count {
            return Err(at("header".into())(corfs_core::Error::Corrupt(
                "file_count does not match the number of entries",
            )));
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

    fn block(&self, root: &Table, i: usize) -> Result<Table<'_>> {
        Ok(Table::parse(self.block_bytes(&root.extent(i)?)?)?)
    }

    fn lookup(&self, key: &[u8]) -> Result<Option<Extent>> {
        let root = self.root()?;
        let Some(b) = root.floor(key)? else {
            return Ok(None);
        };
        Ok(self.block(&root, b)?.get(key)?)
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

/// Sequential scan of every `(path, data, extent)`; a lending iterator like
/// [`Cursor`], so paths are not allocated per entry.
pub struct Entries<'a> {
    archive: &'a Archive,
    next_block: usize,
    block_len: usize,
    cursor: Option<Cursor<'a>>,
}

impl<'a> Entries<'a> {
    #[allow(clippy::should_implement_trait)]
    pub fn next(&mut self) -> Result<Option<(&str, &'a [u8], Extent)>> {
        // Parsing the root is O(1), so it is cheaper to redo than to store with its error.
        let root = self.archive.root()?;
        // Advance to a block with entries left (only an empty, corrupt block has none).
        while self
            .cursor
            .as_ref()
            .is_none_or(|c| c.index() >= self.block_len)
        {
            if self.next_block >= root.len() {
                self.cursor = None;
                return Ok(None);
            }
            // Advance first so a caller that keeps going after an error cannot loop forever.
            self.next_block += 1;
            let block = self.archive.block(&root, self.next_block - 1)?;
            self.block_len = block.len();
            self.cursor = Some(block.cursor(0)?);
        }
        let Some(cursor) = self.cursor.as_mut() else {
            return Ok(None);
        };
        let (key, e) = cursor
            .next()?
            .ok_or(corfs_core::Error::Corrupt("missing entry"))?;
        let path =
            std::str::from_utf8(key).map_err(|_| corfs_core::Error::InvalidPath("not UTF-8"))?;
        Ok(Some((path, self.archive.data(&e)?, e)))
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
