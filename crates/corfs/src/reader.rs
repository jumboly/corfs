use crate::collection::{Collection, DEFAULT_MAX_OPEN_ARCHIVES};
use crate::index::{self, Index, enter_spelled};
use crate::progress::{CHUNK, Progress, Reporter};
use crate::remote::{BlockCache, FileSource, RangeSource, Remote, RemoteOptions};
use crate::tree::{Closed, DirTracker, join, stem};
use crate::{DirEntry, Error, Result, Stat, io_at};
use corfs_core::{
    Cursor, Extent, HEADER_LEN, Header, Kind, MAX_BLOCK_LEN, Table, crc32c, crc32c_append,
    decode_key, fold_ascii, name_spelling, validate_path,
};
use memmap2::Mmap;
use std::borrow::Cow;
use std::io::{self, Read, Seek, SeekFrom};
use std::ops::ControlFlow;
use std::path::Path;
use std::sync::Arc;

/// An open archive: a local file read through one shared read-only memory mapping
/// ([`open_mapped`](Self::open_mapped)), or an object read through byte-range requests
/// ([`open_remote`](Self::open_remote)); or a collection of archives read as one
/// ([`open_collection_mapped`](Self::open_collection_mapped) and its siblings).
///
/// `Clone` is cheap (an `Arc`), and the value is `Send + Sync`, so threads can share it.
/// Lookups, listings and reads work the same way on all of them; whole-archive scans
/// ([`entries`](Self::entries), [`verify`](Self::verify), extraction, diff) need a
/// single memory-mapped archive ([`can_scan`](Self::can_scan)) and fail with
/// [`Error::Unsupported`] otherwise.
///
/// **Local:** lookups take no locks and check no CRCs; call [`verify`](Self::verify)
/// for a full check. Operating condition: the file must not be modified or truncated
/// while it is open. A read-only mapping does not stop other processes from doing so;
/// changed bytes would show through, and truncation can kill the process with `SIGBUS`.
///
/// **Remote:** only the header and the root table are fetched at open (one request, at
/// most two); index blocks are fetched on demand, CRC-checked on every fetch (spec §7),
/// and kept in a bounded LRU cache, so a lookup costs at most two range requests.
/// [`get`](Self::get) checks file data too: bytes cross a network and possibly
/// caches, so corruption is more likely than on a local disk.
///
/// **Mapped or unmapped:** a local file is opened either way, and the name says which.
/// [`open_mapped`](Self::open_mapped) is for local disks (fastest, zero-copy).
/// [`open_unmapped`](Self::open_unmapped) is for network file systems (NFS, SMB, ...):
/// a mapping that cannot be read there kills the process, positioned reads return an
/// error. The caller chooses; nothing is guessed from the path.
///
/// **Collections** (`spec/collection.md`): the manifest routes each path to one
/// archive, which is opened on first use and checked against its row (size, root
/// CRC-32C, case mode); an archive that is missing or does not match fails the
/// operation that first needs it with [`Error::Collection`]. Paths the manifest
/// answers by itself (the directories its rows make, paths no row covers) read no
/// archive. Each archive is read as one opened the same way would be; the remote
/// ones share one block cache ([`RemoteOptions::block_cache_bytes`]). Opened archives
/// stay open as long as the collection: at most one per distinct archive of the
/// manifest (unmapped, each holds a file handle).
#[derive(Clone)]
pub struct Archive {
    backend: Backend,
}

#[derive(Clone)]
enum Backend {
    Local(Arc<Local>),
    Remote(Arc<Remote>),
    Collection(Arc<Collection>),
}

/// Runs `$body` with `$ix` bound to the backend's [`Index`], or `$coll` with `$c`
/// bound to the collection: one match per call, and the body is compiled for each
/// backend, so the local path keeps its borrowed blocks.
macro_rules! with_index {
    ($archive:expr, $ix:ident => $body:expr, $c:ident => $coll:expr) => {
        match &$archive.backend {
            Backend::Local($ix) => {
                let $ix = &**$ix;
                $body
            }
            Backend::Remote($ix) => {
                let $ix = &**$ix;
                $body
            }
            Backend::Collection($c) => $coll,
        }
    };
}

impl Archive {
    /// Opens a local archive through one shared read-only memory mapping. Checks the
    /// header, the real file length and the root table's CRC; nothing that grows with
    /// the file count. The fastest way to read an archive on a local disk; on a
    /// network file system use [`open_unmapped`](Self::open_unmapped) instead.
    pub fn open_mapped(path: &Path) -> Result<Archive> {
        Ok(Archive {
            backend: Backend::Local(Arc::new(Local::open(path)?)),
        })
    }

    /// Opens a local archive with positioned reads instead of a memory mapping, for
    /// archives on network file systems (NFS, SMB, EFS, ...): there a failed read of a
    /// mapping kills the process, while a positioned read returns an error. Read like
    /// a remote archive (see [`remote::FileSource`](crate::remote::FileSource)), with
    /// [`RemoteOptions::default`]. The caller chooses between this and
    /// [`open_mapped`](Self::open_mapped); nothing is guessed from the path.
    pub fn open_unmapped(path: &Path) -> Result<Archive> {
        Self::open_remote(FileSource::open(path)?, RemoteOptions::default())
    }

    /// Opens an archive through `source`: one request for the start of the object
    /// (header and, with the standard writer's front root, the root table), plus one
    /// more only for the part of the root that it did not cover. The root is
    /// CRC-checked against the header. An archive that the first request returns whole
    /// is read from it afterwards, with no more requests (and the same checks).
    pub fn open_remote(source: impl RangeSource + 'static, opts: RemoteOptions) -> Result<Archive> {
        Ok(Archive {
            backend: Backend::Remote(Arc::new(Remote::open(Box::new(source), opts)?)),
        })
    }

    /// [`open_remote`](Self::open_remote) with the index blocks kept in a cache shared
    /// with other archives (those of a collection), under `cache_id`.
    pub(crate) fn open_remote_in(
        source: Box<dyn RangeSource>,
        opts: RemoteOptions,
        cache: Arc<BlockCache>,
        cache_id: usize,
    ) -> Result<Archive> {
        Ok(Archive {
            backend: Backend::Remote(Arc::new(Remote::open_in(source, opts, cache, cache_id)?)),
        })
    }

    /// Opens the collection whose manifest is the local file `manifest`, reading each
    /// of its archives through a memory mapping as [`open_mapped`](Self::open_mapped)
    /// does. Reads and checks the manifest (spec/collection.md §3); the archives are
    /// opened on first use. References are relative to the manifest's directory.
    pub fn open_collection_mapped(manifest: &Path) -> Result<Archive> {
        Self::open_collection_mapped_with(manifest, DEFAULT_MAX_OPEN_ARCHIVES)
    }

    /// As [`open_collection_mapped`](Self::open_collection_mapped), keeping at most
    /// `max_open_archives` archives open (see [`RemoteOptions::max_open_archives`]).
    pub fn open_collection_mapped_with(
        manifest: &Path,
        max_open_archives: usize,
    ) -> Result<Archive> {
        let c = Collection::open_mapped(manifest, max_open_archives)?;
        Ok(Self::from_collection(c))
    }

    /// As [`open_collection_mapped`](Self::open_collection_mapped), but reads each
    /// archive with positioned reads as [`open_unmapped`](Self::open_unmapped) does,
    /// with [`RemoteOptions::for_collection`] (one block cache for all of them).
    pub fn open_collection_unmapped(manifest: &Path) -> Result<Archive> {
        Self::open_collection_unmapped_with(manifest, RemoteOptions::for_collection())
    }

    /// As [`open_collection_unmapped`](Self::open_collection_unmapped), with `opts`
    /// for every archive (including how many stay open,
    /// [`RemoteOptions::max_open_archives`]).
    pub fn open_collection_unmapped_with(manifest: &Path, opts: RemoteOptions) -> Result<Archive> {
        let c = Collection::open_unmapped(manifest, opts)?;
        Ok(Self::from_collection(c))
    }

    /// Opens the collection whose manifest is `manifest` (its bytes), reading each
    /// archive through the [`RangeSource`] that `open` returns for the archive's
    /// reference as the manifest writes it (relative to the manifest's location, which
    /// `open` resolves: see spec/collection.md §4 and
    /// [`collection::resolve_url`](crate::collection::resolve_url)). `open` is called
    /// once per archive, on its first use (again after it was closed, with more
    /// archives than `max_open_archives`). `opts` applies to every archive,
    /// `block_cache_bytes` bounds their cached index blocks together, and
    /// `max_open_archives` how many stay open; [`RemoteOptions::for_collection`] is a
    /// suitable default.
    pub fn open_collection_remote<S, F>(
        manifest: &[u8],
        open: F,
        opts: RemoteOptions,
    ) -> Result<Archive>
    where
        S: RangeSource + 'static,
        F: Fn(&str) -> Result<S> + Send + Sync + 'static,
    {
        let open =
            Box::new(move |r: &str| -> Result<Box<dyn RangeSource>> { Ok(Box::new(open(r)?)) });
        Ok(Self::from_collection(Collection::open_remote(
            manifest, open, opts,
        )?))
    }

    /// Opens the collection whose manifest is at `url` (one plain GET for the manifest,
    /// so a server that answers it with 200 serves it; HTTP(S) Range requests for each
    /// archive, as for [`open_remote`](Self::open_remote)), with each archive at the URL
    /// its reference resolves to
    /// ([`collection::resolve_url`](crate::collection::resolve_url)) and
    /// [`RemoteOptions::for_collection`].
    #[cfg(feature = "http")]
    pub fn open_collection_url(url: &str) -> Result<Archive> {
        use crate::collection::{MAX_MANIFEST_LEN, resolve_url};
        use crate::remote::HttpSource;
        // A fragment is never sent (and not accepted by the HTTP client).
        let fetched = url.split('#').next().unwrap_or_default();
        // One more byte than the largest valid manifest, so a larger one is refused.
        let text = HttpSource::new(fetched)?.get_all(MAX_MANIFEST_LEN + 1)?;
        let base = url.to_owned();
        Self::open_collection_remote(
            &text,
            move |r| HttpSource::new(&resolve_url(&base, r)),
            RemoteOptions::for_collection(),
        )
    }

    fn from_collection(c: Collection) -> Archive {
        Archive {
            backend: Backend::Collection(Arc::new(c)),
        }
    }

    /// Whether file bytes are read from memory mappings: [`File::as_bytes`] then gives
    /// them without copying. True for an archive or a collection opened by
    /// `open_mapped` / `open_collection_mapped`. Whether [`get`](Self::get) lends them
    /// too is [`get_borrows`](Self::get_borrows) (not for a collection that closes
    /// archives).
    pub fn is_mapped(&self) -> bool {
        match &self.backend {
            Backend::Local(_) => true,
            Backend::Remote(_) => false,
            Backend::Collection(c) => c.is_mapped(),
        }
    }

    /// Whether the whole-archive operations are available ([`entries`](Self::entries),
    /// [`verify`](Self::verify), extraction, diff, merge): only for a single archive
    /// opened by [`open_mapped`](Self::open_mapped). They read every index block, which
    /// through range requests would cost a request per block; a collection does not
    /// offer them (run them on each of its archives).
    pub fn can_scan(&self) -> bool {
        matches!(self.backend, Backend::Local(_))
    }

    /// The number of rows of the manifest, for a collection; `None` for a single
    /// archive.
    pub fn collection_rows(&self) -> Option<usize> {
        match &self.backend {
            Backend::Collection(c) => Some(c.rows()),
            _ => None,
        }
    }

    /// Whether [`get`](Self::get) and [`get_many`](Self::get_many) lend the bytes of a
    /// memory mapping instead of copying them: a single archive opened by
    /// [`open_mapped`](Self::open_mapped), or a collection opened mapped whose archives
    /// are all kept open (no more distinct archives than
    /// [`RemoteOptions::max_open_archives`]). A mapped collection with more closes
    /// archives and so copies in `get`, while [`File::as_bytes`] still lends (see
    /// [`is_mapped`](Self::is_mapped)). The bytes read are the same either way.
    pub fn get_borrows(&self) -> bool {
        match &self.backend {
            Backend::Local(_) => true,
            Backend::Remote(_) => false,
            Backend::Collection(c) => c.is_mapped() && c.keeps_all_open(),
        }
    }

    /// The header of a single archive; `None` for a collection, which has none.
    pub fn header(&self) -> Option<&Header> {
        with_index!(self, ix => Some(ix.header()), _c => None)
    }

    /// Whether paths are looked up ignoring ASCII case (spec/format.md §6.4); for a
    /// collection, its manifest's `case_insensitive`, which all its archives share.
    pub fn is_case_insensitive(&self) -> bool {
        with_index!(self, ix => ix.header().case_insensitive, c => c.case_insensitive())
    }

    /// The header's file count; `None` for a collection (counting would open every
    /// archive).
    pub fn file_count(&self) -> Option<u64> {
        self.header().map(|h| h.file_count)
    }

    /// Number of index blocks (root table entries); `None` for a collection.
    pub fn block_count(&self) -> Option<usize> {
        with_index!(self, ix => Some(ix.root().map_or(0, |r| r.len())), _c => None)
    }

    /// Bytes of the whole index: the root table plus every index block. Summed from the
    /// block extents in the root, so it costs one step per block and reads no block
    /// (and makes no request). `None` for a collection.
    pub fn index_bytes(&self) -> Option<u64> {
        with_index!(self, ix => Some(index::index_bytes(ix)), _c => None)
    }

    /// Whole file contents; `None` if `path` is not a file. Local: a slice of the
    /// mapping, without copying. Remote: one request, CRC-checked against the index
    /// entry. Collection: as its archives are read, except that a collection with more
    /// archives than it keeps open ([`RemoteOptions::max_open_archives`]) returns
    /// copies even when mapped, since the archive may be closed afterwards
    /// ([`get_borrows`](Self::get_borrows) tells); for mapped bytes without a copy
    /// there, use [`open_file`](Self::open_file) and [`File::as_bytes`], since a
    /// `File` keeps its archive open.
    pub fn get(&self, path: &str) -> Result<Option<Cow<'_, [u8]>>> {
        match &self.backend {
            Backend::Local(l) => match index::file(&**l, path)? {
                Some(e) => Ok(Some(Cow::Borrowed(l.data(&e)?))),
                None => Ok(None),
            },
            Backend::Remote(r) => Ok(r.get(path)?.map(Cow::Owned)),
            Backend::Collection(c) => c.get(path),
        }
    }

    /// Whole contents of several files, in the order of `paths`; `None` where a path is
    /// not a file. The result is what [`get`](Self::get) would return for each path.
    ///
    /// Remote: same lookup, same range checks and per-file CRC check as `get`, but
    /// file data that lies close together in the archive is fetched in one request:
    /// see [`plan_ranges`](crate::remote::plan_ranges) and
    /// [`RemoteOptions::merge_gap_bytes`]. A file shared by several paths
    /// (deduplicated, or a path given twice) is fetched once. Index blocks are looked
    /// up first, path by path, as `get` does. Then the planned requests are made one
    /// after another. Any failed request or CRC mismatch fails the whole call; no
    /// partial results are returned. Peak memory is the results plus one merged
    /// request buffer, which is at most 16 MiB, or the size of a single file (or
    /// overlapping files) larger than that.
    pub fn get_many(&self, paths: &[&str]) -> Result<Vec<Option<Cow<'_, [u8]>>>> {
        match &self.backend {
            Backend::Local(_) => paths.iter().map(|p| self.get(p)).collect(),
            Backend::Remote(r) => Ok(r
                .get_many(paths)?
                .into_iter()
                .map(|d| d.map(Cow::Owned))
                .collect()),
            Backend::Collection(c) => c.get_many(paths),
        }
    }

    /// What `path` is, a file (with its extent) or a directory; `""` is the root
    /// directory. Remote: a file costs at most one block fetch (shared with a
    /// following `get`/`open_file`), a directory at most two.
    pub fn stat(&self, path: &str) -> Result<Option<Stat>> {
        with_index!(self, ix => index::stat(ix, path), c => c.stat(path))
    }

    /// The path of the entry at `path` as stored in the archive (which differs from
    /// `path` only in ASCII case, in a case-insensitive archive). `""` is the root
    /// directory.
    ///
    /// Cost: as [`stat`](Self::stat) in a case-sensitive archive (the stored path is
    /// the one given). In a case-insensitive archive the stored spelling of each
    /// ancestor directory is held by that directory's own entry (spec §6.4), so a path
    /// of `n` components costs `n` lookups (plus one when it is a directory); remote,
    /// up to one block fetch per path component (fewer when blocks are shared or
    /// cached).
    pub fn stored_path(&self, path: &str) -> Result<Option<String>> {
        with_index!(self, ix => index::stored_path(ix, path), c => c.stored_path(path))
    }

    /// Immediate children of `dir`: its files, then its subdirectories, each group in
    /// key order (spec §6.2; not a mixed name order, and in a case-insensitive archive
    /// `ab` comes before `a`). Names are as spelled in the archive.
    /// Remote: fetches only the blocks holding the listing.
    ///
    /// A building block that leaves the existence check to the caller (spec §6.5): a
    /// path that is not a directory (a file, or nothing) lists nothing, with no error,
    /// so that listing a directory known to exist costs no extra lookup. Use
    /// [`stat`](Self::stat) to tell an empty directory from a missing one; an API that
    /// lists a path its user gave should then fail for a missing directory, as the
    /// spec asks (an empty answer would hide a mistyped path). An invalid `dir`
    /// (neither `""` nor a valid path) is an error.
    pub fn read_dir(&self, dir: &str) -> Result<Vec<DirEntry>> {
        with_index!(self, ix => index::read_dir(ix, dir), c => c.read_dir(dir))
    }

    /// Streams the children of `dir` in [`read_dir`](Self::read_dir) order without
    /// materialising the listing; `f` returning `Break` stops it.
    ///
    /// `kinds` restricts the listing to the files or the subdirectories of `dir`
    /// (`None` lists both). Only the index range of the kinds asked for is read (or
    /// fetched): a directory's files and its subdirectories are separate ranges
    /// (spec §6.2).
    ///
    /// With `after` (a name and kind from an earlier listing) the listing continues
    /// right after that entry, so a long directory can be paged. `after` means what it
    /// means in the combined order, so after a directory no file follows and after a
    /// file every directory does. The entry need not exist any more (the name is a
    /// position, and need not even be a valid name), but an empty name is an error.
    ///
    /// As [`read_dir`](Self::read_dir), a path that is not a directory lists nothing.
    pub fn list<B>(
        &self,
        dir: &str,
        kinds: Option<Kind>,
        after: Option<(&str, Kind)>,
        f: impl FnMut(&str, Stat) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        with_index!(self, ix => index::list(ix, dir, kinds, after, f), c => c.list(dir, kinds, after, f))
    }

    /// [`list`](Self::list) of a single archive. A collection lists through its
    /// archives with this, so that `list` is not instantiated within itself.
    pub(crate) fn list_single<B>(
        &self,
        dir: &str,
        kinds: Option<Kind>,
        after: Option<(&str, Kind)>,
        f: impl FnMut(&str, Stat) -> ControlFlow<B>,
    ) -> Result<ControlFlow<B>> {
        with_index!(self, ix => index::list(ix, dir, kinds, after, f), _c => Err(Error::Collection(
            "a collection's archive is itself a collection".into(),
        )))
    }

    /// Opens file `path` for reading at any position (see [`File`]).
    pub fn open_file(&self, path: &str) -> Result<Option<File>> {
        let Some(e) =
            with_index!(self, ix => index::file(ix, path), c => return c.open_file(path))?
        else {
            return Ok(None);
        };
        match &self.backend {
            // Also checks that the range fits in memory, so that `File` can slice the
            // mapping without failing.
            Backend::Local(l) => drop(range(&e, l.header.archive_length)?),
            Backend::Remote(r) => e.check_within(Index::header(&**r).archive_length)?,
            // Returned above: a collection's file is a file of one of its archives.
            Backend::Collection(_) => return Ok(None),
        }
        Ok(Some(File {
            archive: self.clone(),
            start: e.offset,
            len: e.length,
            pos: 0,
        }))
    }

    /// Every file and directory entry in key order (spec §6.2), across all blocks.
    /// Callers that want only files skip [`Entry::Dir`]. Local archives only.
    pub fn entries(&self) -> Result<Entries<'_>> {
        Ok(Entries::new(self.local()?))
    }

    /// [`entries`](Self::entries) restricted to everything below directory `dir` (its
    /// files and directories at any depth, not `dir` itself; `""` is the whole archive).
    /// Paths are full archive paths as stored, in key order. `dir` may be given in any
    /// ASCII case in a case-insensitive archive; a missing directory, or a file, yields
    /// nothing. Local archives only.
    ///
    /// The subtree is one contiguous range of keys, those starting with `dir/` (spec
    /// §6.2), so only the blocks holding it are read, plus at most the one before when
    /// the subtree starts on a block boundary (the root cannot tell whether that block
    /// still holds some of it). In a case-insensitive archive the stored spelling of
    /// each directory is looked up once as the scan enters it, as in `entries`; for
    /// `dir` and its ancestors that is a lookup outside the subtree.
    pub fn entries_in(&self, dir: &str) -> Result<Entries<'_>> {
        let local = self.local()?;
        let mut e = Entries::new(local);
        if dir.is_empty() {
            return Ok(e);
        }
        validate_path(dir.as_bytes())?;
        e.prefix.extend_from_slice(dir.as_bytes());
        if local.header.case_insensitive {
            fold_ascii(&mut e.prefix);
        }
        e.prefix.push(b'/');
        e.next_block = local.root()?.floor(&e.prefix)?.unwrap_or(0);
        e.seek = true;
        Ok(e)
    }

    /// Full check of every structure and every byte the archive references, including
    /// the archive-wide rules of spec §5 and §6.3. Memory is bounded by the listings of
    /// the directories on the current path (see `tree`), not by the archive size.
    /// Local archives only.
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
        self.local()?.verify_with_progress(progress)
    }

    /// The local backend, or [`Error::Unsupported`]: whole-archive scans read every
    /// index block, which through range requests would cost a request per block, and
    /// a collection would have to open every archive.
    pub(crate) fn local(&self) -> Result<&Local> {
        match &self.backend {
            Backend::Local(l) => Ok(l),
            Backend::Remote(_) => Err(Error::Unsupported(
                "this operation needs a local archive, not one read through range requests",
            )),
            Backend::Collection(_) => Err(Error::Unsupported(
                "this operation needs a single archive, not a collection (run it on each of its archives)",
            )),
        }
    }
}

/// The memory-mapped backend.
pub(crate) struct Local {
    map: Mmap,
    header: Header,
    root: (usize, usize),
}

impl Local {
    fn open(path: &Path) -> Result<Local> {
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
        Ok(Local { map, header, root })
    }

    fn verify_with_progress(
        &self,
        progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
    ) -> Result<()> {
        let mut rep = Reporter::new(progress, Some(self.header.file_count));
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
        let len = self.header.archive_length;
        let ci = self.header.case_insensitive;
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
                        let data = self.map.get(s..end).ok_or(corfs_core::Error::Truncated)?;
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
        if files != self.header.file_count {
            return Err(corrupt(
                "header".into(),
                "file_count does not match the number of file entries",
            ));
        }
        Ok(())
    }

    fn root(&self) -> Result<Table<'_>> {
        let (s, e) = self.root;
        let bytes = self.map.get(s..e).ok_or(corfs_core::Error::Truncated)?;
        Ok(Table::parse(bytes)?)
    }

    fn block_bytes(&self, e: &Extent) -> corfs_core::Result<&[u8]> {
        if e.length > MAX_BLOCK_LEN {
            return Err(corfs_core::Error::Corrupt("index block larger than 16 MiB"));
        }
        let (s, end) = range(e, self.header.archive_length)?;
        self.map.get(s..end).ok_or(corfs_core::Error::Truncated)
    }

    fn data(&self, e: &Extent) -> Result<&[u8]> {
        let (s, end) = range(e, self.header.archive_length)?;
        Ok(self.map.get(s..end).ok_or(corfs_core::Error::Truncated)?)
    }
}

impl Index for Local {
    type Block<'a> = &'a [u8];

    fn header(&self) -> &Header {
        &self.header
    }

    fn root(&self) -> Result<Table<'_>> {
        Local::root(self)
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
    archive: &'a Local,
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
    fn new(archive: &'a Local) -> Self {
        Entries {
            archive,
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
        let ci = self.archive.header.case_insensitive;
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
///
/// Remote: each [`read_at`](Self::read_at) (and so each `Read::read`) is one range
/// request, so wrap it in a `BufReader` for small reads. Partial reads are not
/// CRC-checked; use [`Archive::get`] for a verified read.
pub struct File {
    archive: Archive,
    /// Checked against the archive at `open_file` (for a local archive, also to fit in
    /// memory).
    start: u64,
    len: u64,
    pos: u64,
}

impl File {
    pub fn len(&self) -> u64 {
        self.len
    }

    pub fn is_empty(&self) -> bool {
        self.len == 0
    }

    /// The whole file as a slice of the mapping, without copying; `None` for a remote
    /// archive, whose bytes are not in memory.
    pub fn as_bytes(&self) -> Option<&[u8]> {
        match &self.archive.backend {
            Backend::Local(l) => {
                let s = usize::try_from(self.start).ok();
                let end = self.start.checked_add(self.len);
                let end = end.and_then(|e| usize::try_from(e).ok());
                // The range was checked against the mapping when the file was opened.
                Some(
                    s.zip(end)
                        .and_then(|(s, end)| l.map.get(s..end))
                        .unwrap_or_default(),
                )
            }
            // A collection's `File` holds the archive it is in, never the collection.
            Backend::Remote(_) | Backend::Collection(_) => None,
        }
    }

    /// Reads up to `buf.len()` bytes at `offset` within the file; `Ok(0)` at or past the end.
    pub fn read_at(&self, offset: u64, buf: &mut [u8]) -> Result<usize> {
        let left = self.len.saturating_sub(offset);
        // At most `buf.len()`, so it fits in usize.
        let n = left.min(buf.len() as u64) as usize;
        if n == 0 {
            return Ok(0);
        }
        let dst = buf.get_mut(..n).ok_or(corfs_core::Error::Truncated)?;
        match &self.archive.backend {
            Backend::Local(_) => {
                let src = self
                    .as_bytes()
                    .and_then(|b| b.get(usize::try_from(offset).ok()?..)?.get(..n))
                    .ok_or(corfs_core::Error::Truncated)?;
                dst.copy_from_slice(src);
            }
            // Cannot overflow: start + len was checked against archive_length at open_file.
            Backend::Remote(r) => r.read_into(self.start + offset, dst)?,
            Backend::Collection(_) => {
                return Err(Error::Unsupported("a file is read from its own archive"));
            }
        }
        Ok(n)
    }
}

impl Read for File {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        let n = self.read_at(self.pos, buf).map_err(io::Error::other)?;
        self.pos += n as u64;
        Ok(n)
    }
}

impl Seek for File {
    fn seek(&mut self, to: SeekFrom) -> io::Result<u64> {
        let (base, delta) = match to {
            SeekFrom::Start(p) => (p, 0),
            SeekFrom::End(d) => (self.len, d),
            SeekFrom::Current(d) => (self.pos, d),
        };
        self.pos = base.checked_add_signed(delta).ok_or_else(|| {
            io::Error::new(io::ErrorKind::InvalidInput, "seek before start or overflow")
        })?;
        Ok(self.pos)
    }
}
