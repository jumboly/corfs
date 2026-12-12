use clap::{Parser, Subcommand, ValueEnum};
use corfs::diff::Change;
use corfs::remote::{HttpSource, RemoteArchive, RemoteOptions};
use corfs::{Archive, Dedup, Entry, Error, Metadata, Result, WriteOptions};
use std::io::{self, BufWriter, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;

#[derive(Parser)]
#[command(
    name = "corfs",
    version,
    about = "Cloud Optimized Read-Only File System archives"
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
    },
    /// Show archive summary (ARCHIVE may be an http(s):// URL)
    Info { archive: PathBuf },
    /// List every file path, or the immediate children of DIR (files first, then
    /// directories ending with '/'); ARCHIVE may be an http(s):// URL
    List {
        archive: PathBuf,
        dir: Option<String>,
    },
    /// Write one file's bytes to stdout (ARCHIVE may be an http(s):// URL)
    Cat { archive: PathBuf, path: String },
    /// Extract into a new or empty directory
    Extract { archive: PathBuf, out_dir: PathBuf },
    /// Check every checksum and structural invariant
    Verify { archive: PathBuf },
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
}

#[derive(Clone, Copy, ValueEnum)]
enum DedupArg {
    None,
    Directory,
    Archive,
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
        } => {
            let dedup = match dedup {
                DedupArg::None => Dedup::None,
                DedupArg::Directory => Dedup::Directory,
                DedupArg::Archive => Dedup::Archive,
            };
            let opts = WriteOptions {
                dedup,
                block_size,
                case_insensitive: ignore_case,
                // `pack_dir` sizes the root reservation itself.
                ..WriteOptions::default()
            };
            let s = corfs::pack_dir(&src_dir, &archive, opts)?;
            writeln!(out, "files:         {}", s.files)?;
            writeln!(out, "dirs:          {}", s.dirs)?;
            writeln!(out, "data bytes:    {}", s.data_bytes)?;
            writeln!(out, "deduped files: {}", s.deduped_files)?;
            writeln!(out, "deduped bytes: {}", s.deduped_bytes)?;
            writeln!(out, "index bytes:   {}", s.index_bytes)?;
            writeln!(out, "archive bytes: {}", s.archive_bytes)?;
        }
        Cmd::Info { archive } => {
            let (h, blocks) = match open(&archive)? {
                Opened::Local(a) => (*a.header(), a.block_count()),
                Opened::Remote(a) => (*a.header(), a.block_count()),
            };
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
            let case = if h.case_insensitive {
                "insensitive (ASCII A-Z; names keep their spelling)"
            } else {
                "sensitive"
            };
            writeln!(out, "case:          {case}")?;
        }
        Cmd::List { archive, dir: None } => match open(&archive)? {
            Opened::Local(a) => {
                let mut entries = a.entries();
                while let Some(e) = entries.next()? {
                    if let Entry::File { path, .. } = e {
                        writeln!(out, "{path}")?;
                    }
                }
            }
            Opened::Remote(a) => list_remote(&a, "", &mut out)?,
        },
        Cmd::List {
            archive,
            dir: Some(dir),
        } => {
            let a = open(&archive)?;
            let dir = dir.trim_end_matches('/');
            let kind = match &a {
                Opened::Local(a) => a.metadata(dir)?,
                Opened::Remote(a) => a.metadata(dir)?,
            };
            // `read_dir` lists nothing for a missing directory; the CLI should say so.
            if kind != Some(Metadata::Dir) {
                return Err(Error::InvalidInput(format!("{dir}: no such directory")));
            }
            let line = |name: &str, kind| {
                let slash = if kind == Metadata::Dir { "/" } else { "" };
                match writeln!(out, "{name}{slash}") {
                    Ok(()) => ControlFlow::Continue(()),
                    Err(e) => ControlFlow::Break(e),
                }
            };
            let flow = match a {
                Opened::Local(a) => a.for_each_dir_entry(dir, None, line)?,
                Opened::Remote(a) => a.for_each_dir_entry(dir, None, line)?,
            };
            if let ControlFlow::Break(e) = flow {
                return Err(e.into());
            }
        }
        Cmd::Cat { archive, path } => {
            let missing = || Error::InvalidInput(format!("{path}: no such file"));
            match open(&archive)? {
                Opened::Local(a) => out.write_all(a.get(&path)?.ok_or_else(missing)?)?,
                Opened::Remote(a) => out.write_all(&a.get(&path)?.ok_or_else(missing)?)?,
            }
        }
        Cmd::Extract { archive, out_dir } => {
            let n = corfs::extract(&Archive::open(&archive)?, &out_dir)?;
            writeln!(out, "extracted {n} files")?;
        }
        Cmd::Verify { archive } => {
            let a = Archive::open(&archive)?;
            a.verify()?;
            writeln!(out, "ok: {} files", a.file_count())?;
        }
        Cmd::Diff { old, new, exact } => {
            let n = diff(
                &Archive::open(&old)?,
                &Archive::open(&new)?,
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
    }
    out.flush()?;
    Ok(ExitCode::SUCCESS)
}

/// Prints each change of `corfs diff`; returns the counts of added, removed, modified
/// and respelled entries.
fn diff(old: &Archive, new: &Archive, exact: bool, out: &mut impl Write) -> Result<[u64; 4]> {
    let mut n = [0u64; 4];
    let slash = |k| if k == Metadata::Dir { "/" } else { "" };
    let flow = corfs::diff::diff(old, new, exact, |c| {
        let r = match c {
            Change::Added { path, kind } => {
                n[0] += 1;
                writeln!(out, "+ {path}{}", slash(kind))
            }
            Change::Removed { path, kind } => {
                n[1] += 1;
                writeln!(out, "- {path}{}", slash(kind))
            }
            Change::Modified { path, .. } => {
                n[2] += 1;
                writeln!(out, "M {path}")
            }
            Change::Respelled { old, new, kind } => {
                n[3] += 1;
                let s = slash(kind);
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

/// The archive behind `info`/`list`/`cat`, which also accept an http(s):// URL.
enum Opened {
    Local(Archive),
    Remote(RemoteArchive),
}

fn open(archive: &Path) -> Result<Opened> {
    match archive.to_str() {
        Some(url) if url.starts_with("http://") || url.starts_with("https://") => {
            Ok(Opened::Remote(RemoteArchive::open(
                HttpSource::new(url)?,
                RemoteOptions::default(),
            )?))
        }
        _ => Ok(Opened::Local(Archive::open(archive)?)),
    }
}

/// Every file path in key order, as `list` prints a local archive: a directory's files,
/// then its subtrees ordered by `name/` (spec §6.2), without an all-blocks iterator in
/// the remote API.
fn list_remote(a: &RemoteArchive, dir: &str, out: &mut impl Write) -> Result<()> {
    let join = |name: &str| {
        if dir.is_empty() {
            name.to_owned()
        } else {
            format!("{dir}/{name}")
        }
    };
    let mut subdirs = Vec::new();
    for e in a.read_dir(dir)? {
        match e.kind {
            Metadata::File { .. } => writeln!(out, "{}", join(&e.name))?,
            Metadata::Dir => subdirs.push(e.name),
        }
    }
    subdirs.sort_by_cached_key(|n| format!("{n}/"));
    for d in subdirs {
        list_remote(a, &join(&d), out)?;
    }
    Ok(())
}
