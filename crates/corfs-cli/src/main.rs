use clap::{Parser, Subcommand, ValueEnum};
use corfs::remote::{HttpSource, RemoteArchive, RemoteOptions};
use corfs::{Archive, Dedup, Error, Metadata, Result, WriteOptions};
use std::io::{self, BufWriter, Write};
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
    /// Pack every regular file under a directory into a new archive
    Pack {
        src_dir: PathBuf,
        archive: PathBuf,
        #[arg(long, value_enum, default_value = "none")]
        dedup: DedupArg,
        /// Target size of an index block in bytes
        #[arg(long, default_value_t = WriteOptions::default().block_size)]
        block_size: usize,
    },
    /// Show archive summary (ARCHIVE may be an http(s):// URL)
    Info { archive: PathBuf },
    /// List every path, or the immediate children of DIR (directories end with '/');
    /// ARCHIVE may be an http(s):// URL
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
        } => {
            let dedup = match dedup {
                DedupArg::None => Dedup::None,
                DedupArg::Directory => Dedup::Directory,
                DedupArg::Archive => Dedup::Archive,
            };
            let s = corfs::pack_dir(&src_dir, &archive, WriteOptions { dedup, block_size })?;
            writeln!(out, "files:         {}", s.files)?;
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
            writeln!(out, "index blocks:  {blocks}")?;
        }
        Cmd::List { archive, dir: None } => match open(&archive)? {
            Opened::Local(a) => {
                let mut entries = a.entries();
                while let Some((path, _, _)) = entries.next()? {
                    writeln!(out, "{path}")?;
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
            let mut line = |name: &str, kind| {
                let slash = if kind == Metadata::Dir { "/" } else { "" };
                Ok(writeln!(out, "{name}{slash}")?)
            };
            match a {
                Opened::Local(a) => a.for_each_dir_entry(dir, line)?,
                Opened::Remote(a) => {
                    for e in a.read_dir(dir)? {
                        line(&e.name, e.kind)?;
                    }
                }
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

/// Every path in key order: `read_dir` yields children in key order (a directory sorts
/// as `name/`), so a depth-first walk reproduces the archive order without an
/// all-blocks iterator in the remote API.
fn list_remote(a: &RemoteArchive, dir: &str, out: &mut impl Write) -> Result<()> {
    for e in a.read_dir(dir)? {
        let path = if dir.is_empty() {
            e.name
        } else {
            format!("{dir}/{}", e.name)
        };
        match e.kind {
            Metadata::Dir => list_remote(a, &path, out)?,
            Metadata::File { .. } => writeln!(out, "{path}")?,
        }
    }
    Ok(())
}
