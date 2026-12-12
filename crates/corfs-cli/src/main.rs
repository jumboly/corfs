use clap::{Parser, Subcommand, ValueEnum};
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
}

#[derive(Clone, Copy, ValueEnum)]
enum DedupArg {
    None,
    Directory,
    Archive,
}

fn main() -> ExitCode {
    match run(Cli::parse().cmd) {
        Ok(()) => ExitCode::SUCCESS,
        // `corfs list | head` closes the pipe early; that is not a failure.
        Err(Error::Io(e)) if e.kind() == io::ErrorKind::BrokenPipe => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("corfs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cmd: Cmd) -> Result<()> {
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
    }
    out.flush()?;
    Ok(())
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
