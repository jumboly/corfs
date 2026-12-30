//! `corfs-pack-ntfs`: pack a directory straight out of an NTFS volume, reading the volume's
//! bytes from a disk image instead of going through the OS file system. Packing millions of
//! small files through the file system spends its time per file (open, close, directory walk,
//! filters), not per byte; reading the MFT in place avoids that.
//!
//! Two layers: a [`Device`] gives a volume's bytes ([`vhd::Vhd`] and [`vhdx::Vhdx`] for disk
//! images, plain files for raw disk or volume images, with [`partition`] finding the volume
//! on a disk), and [`NtfsSource`] reads NTFS from any device.

mod clean;
mod device;
mod partition;
mod source;
mod split;
mod vhd;
mod vhdx;

use clap::{Parser, ValueEnum};
use corfs::remote::RemoteOptions;
use corfs::{Dedup, Error, Progress, Result, Stats, WriteOptions};
use device::{Device, ImageFile, Slice, open_image};
use source::NtfsSource;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// Pack a directory of the NTFS volume in a disk image without mounting it. Gives the same
/// archives as `corfs pack` of that directory, or fails
#[derive(Parser)]
#[command(name = "corfs-pack-ntfs")]
struct Cli {
    /// A VHD or VHDX, or a raw disk or volume image. It must not be attached
    image: PathBuf,
    /// The directory inside the volume ('/' between names; "" for the root)
    dir: String,
    /// The archive to create, or with --split-depth the output directory (new or empty)
    out: PathBuf,
    /// Pack every directory at this depth (1 or more) below DIR into its own archive, as
    /// `corfs pack --split-depth` does
    #[arg(long, value_name = "DEPTH")]
    split_depth: Option<usize>,
    /// With --split-depth, pack only this directory (repeatable): its path below DIR,
    /// spelled as found there, with '/' between names
    #[arg(long, value_name = "PATH", requires = "split_depth")]
    only: Vec<String>,
    /// As for `corfs pack`
    #[arg(long, value_enum, default_value = "none")]
    dedup: DedupArg,
    /// Target size of an index block in bytes, as for `corfs pack`
    #[arg(long, default_value_t = WriteOptions::default().block_size)]
    block_size: usize,
    /// As for `corfs pack`
    #[arg(long)]
    ignore_case: bool,
    /// Show progress on stderr, a line every few seconds
    #[arg(long)]
    progress: bool,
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

/// The walk recurses once per directory level, and an image may hold as many levels as fit
/// in the longest path (2,048), more than the main thread's stack (1 MiB on Windows) takes.
const STACK: usize = 64 << 20;

fn main() -> ExitCode {
    let cli = Cli::parse();
    let packed = std::thread::Builder::new()
        .stack_size(STACK)
        .spawn(move || run(cli))
        .map_err(Error::from)
        .and_then(|t| {
            t.join()
                .unwrap_or_else(|_| Err(Error::InvalidInput("internal error".into())))
        });
    match packed {
        Ok(()) => ExitCode::SUCCESS,
        Err(e) => {
            eprintln!("corfs-pack-ntfs: {e}");
            ExitCode::FAILURE
        }
    }
}

fn run(cli: Cli) -> Result<()> {
    let opts = WriteOptions {
        dedup: cli.dedup.into(),
        block_size: cli.block_size,
        case_insensitive: cli.ignore_case,
        // `pack_source` sizes the root reservation itself.
        ..WriteOptions::default()
    };
    let mut source = NtfsSource::new(open_volume(&cli.image)?, &cli.dir)?;
    let mut meter = Meter::new(cli.progress);
    let mut out = io::stdout().lock();
    let done = match cli.split_depth {
        None => {
            let s = corfs::pack_source(&mut source, &cli.out, opts, |p| meter.update(None, p))?;
            vec![(cli.out, s)]
        }
        Some(depth) => split::run(
            &mut source,
            &cli.out,
            depth,
            &cli.only,
            opts,
            &mut |i, p| meter.update(Some(i), p),
        )?,
    };
    let (mut files, mut bytes) = (0, 0);
    for (file, s) in &done {
        writeln!(
            out,
            "archive: {}: {} files, {} bytes",
            file.display(),
            s.files,
            s.archive_bytes
        )?;
        warn_root(file, s);
        files += s.files;
        bytes += s.data_bytes + s.deduped_bytes;
    }
    writeln!(out, "archives:      {}", done.len())?;
    // Of the files packed, over all archives: what `robocopy /L` counts, to compare.
    writeln!(out, "files:         {files}")?;
    writeln!(out, "source bytes:  {bytes}")?;
    Ok(())
}

/// As `corfs pack` warns: the archive is valid, but whoever opens it over HTTP gets a
/// refusal, long after the build, unless told now.
fn warn_root(file: &Path, s: &Stats) {
    let limit = RemoteOptions::default().max_root_bytes;
    if s.root_bytes > limit {
        eprintln!(
            "corfs-pack-ntfs: warning: {}: the root table is {} bytes, over the {limit} \
             bytes that readers accept by default over HTTP or with positioned reads: pack \
             again with a larger --block-size or a deeper --split-depth",
            file.display(),
            s.root_bytes
        );
    }
}

/// The NTFS volume of `image`: a file holding a VHD or VHDX (fixed or dynamic) or a raw
/// disk or volume image. On a disk, the one NTFS partition is used.
fn open_volume(image: &Path) -> Result<Box<dyn Device>> {
    let at = |e: io::Error| {
        Error::Io(io::Error::new(
            e.kind(),
            format!("{}: {e}", image.display()),
        ))
    };
    let file = open_image(image).map_err(at)?;
    let mut disk: Box<dyn Device> = if vhdx::is_vhdx(&file).map_err(at)? {
        Box::new(vhdx::Vhdx::open(file).map_err(at)?)
    } else if vhd::is_vhd(&file).map_err(at)? {
        Box::new(vhd::Vhd::open(file).map_err(at)?)
    } else {
        Box::new(ImageFile::new(file).map_err(at)?)
    };
    let (start, len) = partition::find_ntfs(&mut disk).map_err(at)?;
    Ok(Box::new(Slice::new(disk, start, len).map_err(at)?))
}

/// `--progress`: which archive of how many, and its counts so far, a line every few seconds.
struct Meter {
    on: bool,
    last: Option<Instant>,
}

impl Meter {
    const EVERY: Duration = Duration::from_secs(5);

    fn new(on: bool) -> Meter {
        Meter { on, last: None }
    }

    fn update(&mut self, part: Option<(usize, usize)>, p: &Progress<'_>) -> ControlFlow<()> {
        if self.on && self.last.is_none_or(|t| t.elapsed() >= Self::EVERY) {
            self.last = Some(Instant::now());
            let part = part.map(|(i, n)| format!("[{i}/{n}] ")).unwrap_or_default();
            eprintln!("{part}{} files, {} bytes  {}", p.files, p.bytes, p.path);
        }
        ControlFlow::Continue(())
    }
}
