mod collection;
mod expand;
#[cfg(feature = "mbtiles")]
mod mbtiles;
mod pmtiles;
mod split;
mod tiles;
mod zip;

use clap::{Parser, Subcommand, ValueEnum};
use corfs::diff::Change;
use corfs::remote::{HttpSource, RemoteOptions};
use corfs::{Archive, Dedup, Entry, Error, Progress, Result, Stat, WriteOptions};
use std::io::{self, BufWriter, IsTerminal, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

#[derive(Parser)]
#[command(
    name = "corfs",
    version,
    about = "Cloud Optimized Read-Only File Store archives"
)]
struct Cli {
    #[command(subcommand)]
    cmd: Cmd,
}

#[derive(Subcommand)]
enum Cmd {
    /// Pack every regular file and directory under a directory into a new archive
    Pack {
        src_dir: PathBuf,
        archive: PathBuf,
        #[arg(long, value_enum, default_value = "none")]
        dedup: DedupArg,
        /// Target size of an index block in bytes
        #[arg(long, default_value_t = WriteOptions::default().block_size)]
        block_size: usize,
        /// Look paths up ignoring ASCII case (A-Z only); names keep their spelling
        #[arg(long)]
        ignore_case: bool,
        /// Show progress on stderr
        #[arg(long)]
        progress: bool,
        /// Store the contents of containers of these kinds instead of the containers:
        /// `tokyo/roads.zip` becomes the directory `tokyo/roads`, nested containers
        /// included. Chosen by extension (any case); the contents must match. A
        /// tileset becomes header.json, metadata.json and {z}/{x}/{y}.{ext} (XYZ).
        /// Not reversible: extracting gives the expanded tree
        #[arg(long, value_enum, value_delimiter = ',', value_name = "KINDS")]
        expand: Vec<expand::Kind>,
        /// Encoding of ZIP entry names that are not UTF-8, e.g. cp932 (a WHATWG
        /// encoding label). Without it such a name is an error
        #[arg(long, value_name = "ENCODING")]
        zip_encoding: Option<String>,
        /// Tiles of expanded PMTiles and MBTiles: stored as they are (keep, the
        /// default; header.json says how they are compressed), or gzip decompressed
        #[arg(long, value_enum, value_name = "HOW")]
        tile_compression: Option<tiles::TileCompression>,
        /// Pack as a collection instead of one archive: ARCHIVE is an output
        /// directory (new or empty), every directory at this depth below SRC_DIR
        /// becomes its own archive and row, the files above that depth go into an
        /// archive of the root row, and the manifest (collection.corfs.json) is
        /// written with them. Depth 0 packs the whole tree as the root row only
        #[arg(long, value_name = "DEPTH")]
        split_depth: Option<usize>,
    },
    /// Join archives into a new one with every path kept as it is (their union)
    ///
    /// A directory may be in several inputs. A file in more than one input, or a path
    /// that is a file in one and a directory in another, is an error. The inputs must
    /// all be packed with --ignore-case or all without; the output follows them. Local
    /// archives only (not URLs).
    Merge {
        #[arg(required = true)]
        inputs: Vec<PathBuf>,
        /// The archive to create
        #[arg(short, long)]
        output: PathBuf,
        #[arg(long, value_enum, default_value = "none")]
        dedup: DedupArg,
        /// Target size of an index block in bytes
        #[arg(long, default_value_t = WriteOptions::default().block_size)]
        block_size: usize,
        /// Show progress on stderr
        #[arg(long)]
        progress: bool,
    },
    /// Show archive summary, or a collection manifest's rows (ARCHIVE may be an
    /// http(s):// URL; a name ending in .json is a collection manifest)
    Info { archive: PathBuf },
    /// List every file path, or the immediate children of DIR (files first, then
    /// directories ending with '/'); ARCHIVE may be an http(s):// URL or a collection
    /// manifest (*.json), which needs DIR ("" for the root)
    List {
        archive: PathBuf,
        dir: Option<String>,
    },
    /// Write one file's bytes to stdout (ARCHIVE may be an http(s):// URL or a
    /// collection manifest, *.json)
    Cat { archive: PathBuf, path: String },
    /// Extract into a new or empty directory; with DIR, only what is below that
    /// directory of the archive, with paths relative to it
    Extract {
        archive: PathBuf,
        out_dir: PathBuf,
        dir: Option<String>,
        /// Show progress on stderr
        #[arg(long)]
        progress: bool,
    },
    /// Check every checksum and structural invariant
    Verify {
        archive: PathBuf,
        /// Show progress on stderr
        #[arg(long)]
        progress: bool,
    },
    /// Compare two local archives (not URLs) by their indexes
    ///
    /// One line per change: `+ path` added, `- path` removed, `M path` modified,
    /// `R old -> new` respelled (--ignore-case archives only); directories end with
    /// '/'. A summary goes to stderr. Both archives must be packed with --ignore-case,
    /// or both without. Exit status 0: no differences, 1: differences, 2: trouble.
    Diff {
        old: PathBuf,
        new: PathBuf,
        /// Compare the bytes of files whose size and CRC-32C match. Without it such
        /// files count as equal without reading their data, which is fast but not a
        /// proof (different contents can share a CRC-32C)
        #[arg(long)]
        exact: bool,
    },
    /// Make or check a collection manifest: several archives read as one, each row
    /// saying which archive holds everything at or below a path (spec/collection.md)
    Collection {
        #[command(subcommand)]
        cmd: CollectionCmd,
    },
}

#[derive(Subcommand)]
enum CollectionCmd {
    /// Write a new manifest (MANIFEST must not exist; name.corfs.json is the
    /// convention) with one row per PATH=ARCHIVE: everything at or below PATH (empty
    /// for the root) is read from ARCHIVE, a local archive in MANIFEST's directory or
    /// below it. Sizes and root CRCs are read from the archives, which must all be
    /// packed with --ignore-case or all without. Rows are written in path order, so
    /// the same rows give the same bytes. The new manifest is then checked as `check`
    /// does.
    Create {
        manifest: PathBuf,
        #[arg(value_name = "PATH=ARCHIVE")]
        rows: Vec<String>,
        /// Read more rows from FILE ('-' for stdin): one per line, PATH, a tab, ARCHIVE
        /// (ARCHIVE relative to the working directory, as in arguments)
        #[arg(long, value_name = "FILE")]
        rows_from: Option<PathBuf>,
    },
    /// Check that every archive of a manifest (a local file or an http(s):// URL) is
    /// there and is the version its rows name (size, root CRC, case mode). Each
    /// problem is reported with its archive and rows; rows whose archive has nothing
    /// below their path are warned about.
    Check {
        manifest: PathBuf,
        /// Also verify every archive as `corfs verify` does (local manifests only). This
        /// checks each archive's own consistency, not that it is the archive that was
        /// published: compare a hash of the whole file (sha256sum) for that
        #[arg(long)]
        full: bool,
    },
}

#[derive(Clone, Copy, ValueEnum)]
enum DedupArg {
    None,
    Directory,
    Archive,
}

impl From<DedupArg> for Dedup {
    fn from(d: DedupArg) -> Dedup {
        match d {
            DedupArg::None => Dedup::None,
            DedupArg::Directory => Dedup::Directory,
            DedupArg::Archive => Dedup::Archive,
        }
    }
}

fn main() -> ExitCode {
    let cmd = Cli::parse().cmd;
    // `diff` follows diff(1): 1 means "different", so trouble has to be 2.
    let is_diff = matches!(cmd, Cmd::Diff { .. });
    match run(cmd) {
        Ok(code) => code,
        // `corfs list | head` closes the pipe early; that is not a failure. For `diff`
        // a line was being written, so there were differences.
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => {
            ExitCode::from(u8::from(is_diff))
        }
        Err(e) => {
            eprintln!("corfs: {e}");
            ExitCode::from(if is_diff { 2 } else { 1 })
        }
    }
}

fn run(cmd: Cmd) -> Result<ExitCode> {
    let stdout = io::stdout();
    let mut out = BufWriter::new(stdout.lock());
    match cmd {
        Cmd::Pack {
            src_dir,
            archive,
            dedup,
            block_size,
            ignore_case,
            progress,
            expand,
            zip_encoding,
            tile_compression,
            split_depth,
        } => {
            let opts = WriteOptions {
                dedup: dedup.into(),
                block_size,
                case_insensitive: ignore_case,
                // `pack_dir` sizes the root reservation itself.
                ..WriteOptions::default()
            };
            let encoding = match zip_encoding {
                Some(_) if !expand.contains(&expand::Kind::Zip) => {
                    return Err(Error::InvalidInput(
                        "--zip-encoding applies to --expand zip only".into(),
                    ));
                }
                Some(label) => Some(expand::encoding(&label)?),
                None => None,
            };
            let tilesets =
                expand.contains(&expand::Kind::Pmtiles) || expand.contains(&expand::Kind::Mbtiles);
            if tile_compression.is_some() && !tilesets {
                return Err(Error::InvalidInput(
                    "--tile-compression applies to --expand pmtiles and mbtiles only".into(),
                ));
            }
            if cfg!(not(feature = "mbtiles")) && expand.contains(&expand::Kind::Mbtiles) {
                return Err(Error::InvalidInput(
                    "--expand mbtiles: this corfs was built without MBTiles support \
                     (the `mbtiles` cargo feature of corfs-cli)"
                        .into(),
                ));
            }
            if let Some(depth) = split_depth {
                if !expand.is_empty() {
                    return Err(Error::InvalidInput(
                        "--split-depth cannot be combined with --expand".into(),
                    ));
                }
                let done =
                    with_progress(progress, |p| split::run(&src_dir, &archive, depth, opts, p))?;
                for (row, file, s) in &done.stats {
                    writeln!(
                        out,
                        "archive: {} (row {row:?}): {} files, {} bytes",
                        file.display(),
                        s.files,
                        s.archive_bytes
                    )?;
                    warn_root(s);
                }
                writeln!(out, "manifest: {}", done.manifest.display())?;
                writeln!(out, "rows:          {}", done.rows)?;
                writeln!(out, "archives:      {}", done.archives)?;
                out.flush()?;
                return Ok(ExitCode::SUCCESS);
            }
            let s = with_progress(progress, |p| {
                if expand.is_empty() {
                    corfs::pack_dir_with_progress(&src_dir, &archive, opts, p)
                } else {
                    let mut source = expand::Expand::new(
                        &src_dir,
                        &archive,
                        &expand,
                        encoding,
                        tile_compression.unwrap_or_default(),
                    )?;
                    corfs::pack_source(&mut source, &archive, opts, p)
                }
            })?;
            print_stats(&mut out, &s)?;
            warn_root(&s);
        }
        Cmd::Merge {
            inputs,
            output,
            dedup,
            block_size,
            progress,
        } => {
            let opts = WriteOptions {
                dedup: dedup.into(),
                block_size,
                // `merge` takes the case mode from the inputs and sizes the root
                // reservation itself.
                ..WriteOptions::default()
            };
            for i in &inputs {
                single(i, "merge", "")?;
            }
            let s = with_progress(progress, |p| corfs::merge(&inputs, &output, opts, p))?;
            print_stats(&mut out, &s)?;
            warn_root(&s);
        }
        Cmd::Info { archive } if collection::is_manifest(&archive.to_string_lossy()) => {
            collection::info(&archive, &mut out)?;
        }
        Cmd::Info { archive } => {
            let a = open(&archive)?;
            // `open` opens single archives only, which always have these.
            let no_header = || Error::Unsupported("not a single archive");
            let h = *a.header().ok_or_else(no_header)?;
            let blocks = a.block_count().unwrap_or_default();
            let index_bytes = a.index_bytes().unwrap_or_default();
            writeln!(out, "files:         {}", h.file_count)?;
            writeln!(out, "archive bytes: {}", h.archive_length)?;
            writeln!(out, "root bytes:    {}", h.root.length)?;
            // Where the root is, from the header alone. How much of a front reservation
            // went unused is not shown: the format does not record the reservation, and
            // finding where file data starts would mean reading the index.
            // 64: the header length (spec §3).
            let at = if h.root.offset == 64 {
                " (front: right after the header)"
            } else if h.root.end() == Some(h.archive_length) {
                " (end)"
            } else {
                ""
            };
            writeln!(out, "root offset:   {}{at}", h.root.offset)?;
            writeln!(out, "index blocks:  {blocks}")?;
            writeln!(out, "index bytes:   {index_bytes}")?;
            let case = if h.case_insensitive {
                "insensitive (ASCII A-Z; names keep their spelling)"
            } else {
                "sensitive"
            };
            writeln!(out, "case:          {case}")?;
        }
        Cmd::List { archive, dir: None } => {
            let a = open(&archive)?;
            if a.collection_rows().is_some() {
                // Every file of a collection means opening every archive and walking
                // all of them, which collections do not offer (spec/collection.md §10).
                return Err(Error::InvalidInput(format!(
                    "{}: a collection manifest; list one directory at a time \
                     (`corfs list MANIFEST \"\"` for the root), or every file of each archive",
                    archive.display()
                )));
            }
            if a.can_scan() {
                let mut entries = a.entries()?;
                while let Some(e) = entries.next()? {
                    if let Entry::File { path, .. } = e {
                        writeln!(out, "{path}")?;
                    }
                }
            } else {
                list_remote(&a, "", &mut out)?;
            }
        }
        Cmd::List {
            archive,
            dir: Some(dir),
        } => {
            let a = open(&archive)?;
            let dir = dir.trim_end_matches('/');
            let kind = a.stat(dir)?;
            // `read_dir` lists nothing for a missing directory; the CLI should say so.
            if kind != Some(Stat::Dir) {
                return Err(Error::InvalidInput(format!("{dir}: no such directory")));
            }
            let line = |name: &str, stat| {
                let slash = if stat == Stat::Dir { "/" } else { "" };
                match writeln!(out, "{name}{slash}") {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(e) => ControlFlow::Break(e),
                }
            };
            let flow = a.list(dir, None, None, line)?;
            if let ControlFlow::Break(e) = flow {
                return Err(e.into());
            }
        }
        Cmd::Cat { archive, path } => {
            let missing = || Error::InvalidInput(format!("{path}: no such file"));
            out.write_all(&open(&archive)?.get(&path)?.ok_or_else(missing)?)?;
        }
        Cmd::Extract {
            archive,
            out_dir,
            dir,
            progress,
        } => {
            single(&archive, "extract", "")?;
            let a = Archive::open_mapped(&archive)?;
            let dir = dir.as_deref().unwrap_or("").trim_end_matches('/');
            let n = if progress {
                let mut m = Meter::new();
                let r = corfs::extract_dir_with_progress(&a, dir, &out_dir, |p| m.update(p));
                m.finish();
                r?
            } else {
                corfs::extract_dir(&a, dir, &out_dir)?
            };
            writeln!(out, "extracted {n} files")?;
        }
        Cmd::Verify { archive, progress } => {
            single(
                &archive,
                "verify",
                "; `corfs collection check --full` verifies them all",
            )?;
            let a = Archive::open_mapped(&archive)?;
            if progress {
                let mut m = Meter::new();
                let r = a.verify_with_progress(|p| m.update(p));
                m.finish();
                r?
            } else {
                a.verify()?
            }
            writeln!(out, "ok: {} files", a.file_count().unwrap_or_default())?;
        }
        Cmd::Diff { old, new, exact } => {
            single(&old, "diff", "")?;
            single(&new, "diff", "")?;
            let n = diff(
                &Archive::open_mapped(&old)?,
                &Archive::open_mapped(&new)?,
                exact,
                &mut out,
            )?;
            out.flush()?;
            let summary = if n == [0; 4] {
                "identical".to_owned()
            } else {
                let [a, r, m, s] = n;
                format!("{a} added, {r} removed, {m} modified, {s} respelled")
            };
            eprintln!("{summary}");
            return Ok(ExitCode::from(u8::from(n != [0; 4])));
        }
        Cmd::Collection {
            cmd:
                CollectionCmd::Create {
                    manifest,
                    rows,
                    rows_from,
                },
        } => {
            let c = collection::create(&manifest, &rows, rows_from.as_deref())?;
            writeln!(out, "rows:          {}", c.rows)?;
            writeln!(out, "archives:      {}", c.archives)?;
        }
        Cmd::Collection {
            cmd: CollectionCmd::Check { manifest, full },
        } => {
            let c = collection::check(&manifest, full)?;
            let verified = if full {
                format!(", {} files verified", c.files)
            } else {
                String::new()
            };
            writeln!(
                out,
                "ok: {} rows, {} archives{verified}",
                c.rows, c.archives
            )?;
        }
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

fn print_stats(out: &mut impl Write, s: &corfs::Stats) -> Result<()> {
    writeln!(out, "files:         {}", s.files)?;
    writeln!(out, "dirs:          {}", s.dirs)?;
    writeln!(out, "data bytes:    {}", s.data_bytes)?;
    writeln!(out, "deduped files: {}", s.deduped_files)?;
    writeln!(out, "deduped bytes: {}", s.deduped_bytes)?;
    writeln!(out, "index bytes:   {}", s.index_bytes)?;
    writeln!(out, "root bytes:    {}", s.root_bytes)?;
    writeln!(out, "archive bytes: {}", s.archive_bytes)?;
    Ok(())
}

/// Warns on stderr when the new archive's root table is over the remote reader's
/// default limit: the archive is valid and maps fine, but whoever later opens it over
/// HTTP or with positioned reads gets a refusal, long after the build, unless told now.
fn warn_root(s: &corfs::Stats) {
    // The reader's own default, so that the warning follows it if it changes.
    if let Some(w) = root_warning(s.root_bytes, RemoteOptions::default().max_root_bytes) {
        eprintln!("{w}");
    }
}

fn root_warning(root_bytes: u64, limit: u64) -> Option<String> {
    (root_bytes > limit).then(|| {
        format!(
            "corfs: warning: the root table is {root_bytes} bytes, over the {limit} bytes \
             that readers accept by default over HTTP or with positioned reads (memory \
             mapping has no limit); opened that way with default settings, the archive \
             will be refused. Pack again with a larger --block-size (the root shrinks about \
             in proportion), split the files into several archives read as one collection \
             (`corfs collection create`), or raise the reader's limit \
             (RemoteOptions::max_root_bytes)"
        )
    })
}

/// Runs `run` with a progress callback: `--progress`'s meter, or one that does nothing.
fn with_progress<T>(
    on: bool,
    run: impl FnOnce(&mut dyn FnMut(&Progress<'_>) -> ControlFlow<()>) -> Result<T>,
) -> Result<T> {
    if !on {
        return run(&mut |_| ControlFlow::Continue(()));
    }
    let mut m = Meter::new();
    let r = run(&mut |p| m.update(p));
    m.finish();
    r
}

/// Prints each change of `corfs diff`; returns the counts of added, removed, modified
/// and respelled entries.
fn diff(old: &Archive, new: &Archive, exact: bool, out: &mut impl Write) -> Result<[u64; 4]> {
    let mut n = [0u64; 4];
    let slash = |s| if s == Stat::Dir { "/" } else { "" };
    let flow = corfs::diff::diff(old, new, exact, |c| {
        let r = match c {
            Change::Added { path, stat } => {
                n[0] += 1;
                writeln!(out, "+ {path}{}", slash(stat))
            }
            Change::Removed { path, stat } => {
                n[1] += 1;
                writeln!(out, "- {path}{}", slash(stat))
            }
            Change::Modified { path, .. } => {
                n[2] += 1;
                writeln!(out, "M {path}")
            }
            Change::Respelled { old, new, stat } => {
                n[3] += 1;
                let s = slash(stat);
                writeln!(out, "R {old}{s} -> {new}{s}")
            }
        };
        match r {
            Ok(()) => ControlFlow::Continue(()),
            Err(e) => ControlFlow::Break(e),
        }
    })?;
    if let ControlFlow::Break(e) = flow {
        return Err(e.into());
    }
    Ok(n)
}

/// `--progress` on stderr, at most a few times a second (the library calls back once
/// per entry, far more often than that): one line rewritten in place with `\r` on a
/// terminal, otherwise a line appended every few seconds, since a log file or a pipe
/// would keep every `\r` rewrite.
struct Meter {
    tty: bool,
    start: Instant,
    last: Option<Instant>,
    /// Characters of the line on screen, to blank out the rest of a longer one.
    width: usize,
    /// The latest counts, for the final line.
    files: u64,
    bytes: u64,
    total: Option<u64>,
}

impl Meter {
    const EVERY: Duration = Duration::from_millis(200);
    const EVERY_LOGGED: Duration = Duration::from_secs(10);
    /// Characters of the path shown: its start (for tiles, the zoom and x) and its end
    /// (the file) tell where the walk is; the middle is elided.
    const PATH_HEAD: usize = 24;
    const PATH_TAIL: usize = 33;

    fn new() -> Meter {
        Meter {
            tty: io::stderr().is_terminal(),
            start: Instant::now(),
            last: None,
            width: 0,
            files: 0,
            bytes: 0,
            total: None,
        }
    }

    fn update(&mut self, p: &Progress<'_>) -> ControlFlow<()> {
        (self.files, self.bytes, self.total) = (p.files, p.bytes, p.total_files);
        let now = Instant::now();
        let every = if self.tty {
            Self::EVERY
        } else {
            Self::EVERY_LOGGED
        };
        if self.last.is_none_or(|t| now.duration_since(t) >= every) {
            self.last = Some(now);
            // Averaged over the whole run, which a slow start or a burst of small files
            // skews less than the last interval would.
            let secs = now.duration_since(self.start).as_secs_f64();
            let rate = if secs > 0.0 {
                format!(
                    " ({:.0} files/s, {:.0} bytes/s)",
                    self.files as f64 / secs,
                    self.bytes as f64 / secs
                )
            } else {
                String::new()
            };
            let line = format!("{}{rate}  {}", self.counts(), short_path(p.path));
            if self.tty {
                self.show(&line);
            } else {
                eprintln!("{line}");
            }
        }
        ControlFlow::Continue(())
    }

    fn counts(&self) -> String {
        let total = self.total.map(|t| format!("/{t}")).unwrap_or_default();
        format!("{}{total} files, {} bytes", self.files, self.bytes)
    }

    fn show(&mut self, line: &str) {
        let n = line.chars().count();
        let pad = self.width.saturating_sub(n);
        eprint!("\r{line}{:pad$}", "");
        self.width = n;
    }

    /// The final counts, ending the line.
    fn finish(mut self) {
        let line = self.counts();
        if self.tty {
            self.show(&line);
            eprintln!();
        } else {
            eprintln!("{line}");
        }
    }
}

/// `path` with its middle replaced by `...` when it is longer than the meter shows.
fn short_path(path: &str) -> String {
    let n = path.chars().count();
    if n <= Meter::PATH_HEAD + 3 + Meter::PATH_TAIL {
        return path.to_owned();
    }
    let head: String = path.chars().take(Meter::PATH_HEAD).collect();
    let tail: String = path.chars().skip(n - Meter::PATH_TAIL).collect();
    format!("{head}...{tail}")
}

/// The archive behind `info`/`list`/`cat`, which also accept an http(s):// URL and a
/// collection manifest (told by its name, as the viewer does).
fn open(archive: &Path) -> Result<Archive> {
    let manifest = collection::is_manifest(&archive.to_string_lossy());
    match collection::as_url(archive) {
        Some(url) if manifest => Archive::open_collection_url(url),
        Some(url) => Archive::open_remote(HttpSource::new(url)?, RemoteOptions::default()),
        None if manifest => Archive::open_collection_mapped(archive),
        None => Archive::open_mapped(archive),
    }
}

/// Refuses a collection manifest where a command reads a whole single archive: walking
/// every archive of a collection is not offered (spec/collection.md §10), and without
/// this the manifest would fail as "not a CORFS archive", which hides the reason.
fn single(path: &Path, cmd: &str, hint: &str) -> Result<()> {
    if collection::is_manifest(&path.to_string_lossy()) {
        return Err(Error::InvalidInput(format!(
            "{}: a collection manifest; `corfs {cmd}` reads a single archive \
             (run it on each archive of the collection{hint})",
            path.display()
        )));
    }
    Ok(())
}

/// Every file path in key order, as `list` prints a local archive: a directory's files,
/// then its subtrees ordered by `name/`, folded in a case-insensitive archive (spec
/// §6.2, §6.4), without an all-blocks iterator in the remote API.
fn list_remote(a: &Archive, dir: &str, out: &mut impl Write) -> Result<()> {
    let ci = a.is_case_insensitive();
    let join = |name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    let mut subdirs = Vec::new();
    for e in a.read_dir(dir)? {
        match e.stat {
            Stat::File(_) => writeln!(out, "{}", join(&e.name))?,
            Stat::Dir => subdirs.push(e.name),
        }
    }
    // Every key of a subtree starts with `dir/` + `name/` (the name folded when the
    // archive ignores case), so sorting by that order puts the subtrees in key order,
    // as a local scan reads them; the library's `listing_prefix` gives it (with a
    // kind byte after the `/`, the same for all, which does not change the order).
    subdirs.sort_by_cached_key(|n| {
        corfs_core::listing_prefix(corfs_core::Kind::File, n.as_bytes(), ci)
    });
    for d in subdirs {
        list_remote(a, &join(&d), out)?;
    }
    Ok(())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn root_warning_only_over_the_limit() {
        assert_eq!(root_warning(100, 100), None);
        let w = root_warning(101, 100).unwrap();
        assert!(w.contains("101 bytes") && w.contains("100 bytes"), "{w}");
        assert!(
            w.contains("--block-size") && w.contains("collection"),
            "{w}"
        );
    }

    #[test]
    fn short_path_keeps_both_ends() {
        assert_eq!(
            short_path("tiles/18/232831/103222.png"),
            "tiles/18/232831/103222.png"
        );
        let long = format!("tiles/18/232831/{}/103222.png", "x".repeat(100));
        let s = short_path(&long);
        assert_eq!(s.chars().count(), 60);
        assert!(
            s.starts_with("tiles/18/232831/") && s.ends_with("x/103222.png"),
            "{s}"
        );
        // Counted in characters, not bytes: no split inside a multi-byte one.
        let s = short_path(&"あ".repeat(100));
        assert_eq!(s, format!("{}...{}", "あ".repeat(24), "あ".repeat(33)));
    }
}
