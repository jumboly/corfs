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
mod vhd;
mod vhdx;

use clap::{Parser, ValueEnum};
use corfs::{Dedup, Error, Progress, Result, WriteOptions};
use device::{Device, ImageFile, Slice, open_image};
use source::NtfsSource;
use std::io::{self, Write};
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::ExitCode;
use std::time::{Duration, Instant};

/// Pack a directory of the NTFS volume in a disk image without mounting it. Gives the same
/// archive as `corfs pack` of that directory, or fails
#[derive(Parser)]
#[command(name = "corfs-pack-ntfs")]
struct Cli {
    /// A VHD or VHDX, or a raw disk or volume image. It must not be attached
    image: PathBuf,
    /// The directory inside the volume ('/' between names; "" for the root)
    dir: String,
    /// The archive to create
    out: PathBuf,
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
    let s = corfs::pack_source(&mut source, &cli.out, opts, |p| meter.update(p))?;
    writeln!(out, "archive bytes: {}", s.archive_bytes)?;
    // What `robocopy /L` counts for the same directory, to compare.
    writeln!(out, "files:         {}", s.files)?;
    writeln!(out, "source bytes:  {}", s.data_bytes + s.deduped_bytes)?;
    Ok(())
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

/// `--progress`: the counts so far, a line every few seconds.
struct Meter {
    on: bool,
    last: Option<Instant>,
}

impl Meter {
    const EVERY: Duration = Duration::from_secs(5);

    fn new(on: bool) -> Meter {
        Meter { on, last: None }
    }

    fn update(&mut self, p: &Progress<'_>) -> ControlFlow<()> {
        if self.on && self.last.is_none_or(|t| t.elapsed() >= Self::EVERY) {
            self.last = Some(Instant::now());
            eprintln!("{} files, {} bytes  {}", p.files, p.bytes, p.path);
        }
        ControlFlow::Continue(())
    }
}
