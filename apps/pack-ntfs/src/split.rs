//! `--split-depth`: every directory at one depth becomes its own archive, by the rules and,
//! byte for byte, with the result of `corfs pack --split-depth` (`crates/corfs-cli/src/split.rs`
//! says why they are what they are; `tests/split.rs` compares the two).
//!
//! What can be refused is refused before anything is written.

use crate::source::NtfsSource;
use corfs::{Error, Progress, Result, Stats, WriteOptions};
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn invalid(what: String) -> Error {
    Error::InvalidInput(what)
}

/// The paths of the directories to pack: those at `depth`, or those of them in `only`
/// unless it is empty.
fn plan(
    source: &mut NtfsSource,
    depth: usize,
    only: &[String],
    ignore_case: bool,
) -> Result<Vec<String>> {
    let (mut dirs, left_out) = source.split(depth)?;
    if dirs.is_empty() {
        return Err(invalid(format!(
            "no directory at depth {depth}: nothing to pack"
        )));
    }
    if ignore_case {
        // Before `only` narrows the list: two runs with one of them each would make two
        // archives of the same paths without either run seeing both.
        let mut folded: Vec<(String, &String)> =
            dirs.iter().map(|p| (p.to_ascii_lowercase(), p)).collect();
        folded.sort();
        if let Some([a, b]) = folded.array_windows().find(|[a, b]| a.0 == b.0) {
            return Err(invalid(format!(
                "{} and {} are the same path ignoring case: with --ignore-case they \
                 would make two archives of the same paths",
                a.1, b.1
            )));
        }
    }
    if !only.is_empty() {
        if let Some(missing) = only.iter().find(|o| !dirs.contains(o)) {
            return Err(invalid(format!(
                "--only {missing}: no directory at depth {depth} with this path (give it \
                 relative to DIR, spelled as found there, with '/' between names)"
            )));
        }
        dirs.retain(|d| only.contains(d));
    }
    // The names become file names here, and come from the image: one such as `..` or `C:`
    // would put an archive outside the output directory. NTFS can hold names that Windows
    // does not allow, but the file system this writes to may read them as something else.
    if let Some(bad) = dirs
        .iter()
        .find(|d| d.split('/').any(|name| !is_file_name(name)))
    {
        return Err(invalid(format!(
            "{bad}: an archive cannot be named after this directory (Windows does not \
             allow the name)"
        )));
    }
    if left_out > 0 {
        eprintln!(
            "corfs-pack-ntfs: warning: {left_out} file(s) above depth {depth} left out: \
             only the directories at depth {depth} are packed"
        );
    }
    Ok(dirs)
}

/// Whether `name` is an ordinary file name on every system. (`.` and `..` end in a dot.)
fn is_file_name(name: &str) -> bool {
    !name.is_empty()
        && !name.ends_with(['.', ' '])
        && !name.contains(|c: char| c < ' ' || r#"<>:"/\|?*"#.contains(c))
}

/// Collects the temporary files of a pack under `dir`, down to `depth` levels.
fn find_temp(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    // What cannot be read is skipped: this only adds a hint to an error.
    for e in fs::read_dir(dir).into_iter().flatten().flatten() {
        let path = e.path();
        if e.file_type().is_ok_and(|t| t.is_dir()) {
            if depth > 1 {
                find_temp(&path, depth - 1, found);
            }
        } else if path.extension().is_some_and(|x| x == "corfs-tmp") {
            found.push(path);
        }
    }
}

/// Fails unless `out_dir` is empty or does not exist; returns whether it exists.
fn check_output(out_dir: &Path, depth: usize) -> Result<bool> {
    match fs::read_dir(out_dir) {
        Ok(mut entries) => {
            if entries.next().is_none() {
                return Ok(true);
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => return Ok(false),
        Err(e) => return Err(io_at(out_dir, e)),
    }
    let mut temp = Vec::new();
    find_temp(out_dir, depth, &mut temp);
    let hint = match temp.iter().min() {
        Some(first) => format!(
            "; it holds {} temporary file(s) (*.corfs-tmp) of a pack that was stopped or \
             is still running, such as {}: delete them if no pack is running",
            temp.len(),
            first.display()
        ),
        None => String::new(),
    };
    Err(invalid(format!(
        "{}: the output directory is not empty{hint}",
        out_dir.display()
    )))
}

/// Called with which archive is being written and of how many (from 1), and its progress.
type OnProgress<'a> = dyn FnMut((usize, usize), &Progress<'_>) -> ControlFlow<()> + 'a;

/// Packs each directory at `depth` (or just those in `only`) into its own archive under
/// `out_dir`, named after it. Returns each archive's file and statistics.
pub fn run(
    source: &mut NtfsSource,
    out_dir: &Path,
    depth: usize,
    only: &[String],
    opts: WriteOptions,
    progress: &mut OnProgress<'_>,
) -> Result<Vec<(PathBuf, Stats)>> {
    if depth == 0 {
        return Err(invalid(
            "--split-depth 0 would not split: give 1 or more, or pack without --split-depth".into(),
        ));
    }
    let out_existed = check_output(out_dir, depth)?;
    let dirs = plan(source, depth, only, opts.case_insensitive)?;

    let mut done = Vec::with_capacity(dirs.len());
    for (i, dir) in dirs.iter().enumerate() {
        let archive = out_dir.join(format!("{dir}.corfs"));
        let packed = archive
            .parent()
            .map_or(Ok(()), |d| fs::create_dir_all(d).map_err(|e| io_at(d, e)))
            .and_then(|()| {
                source.select(dir.split('/').map(str::to_owned).collect());
                corfs::pack_source(source, &archive, opts, |p| progress((i + 1, dirs.len()), p))
            });
        match packed {
            Ok(s) => done.push((archive, s)),
            Err(e) => {
                if done.is_empty() {
                    // The empty directories this run made would make the next one refuse
                    // the output directory. `remove_dir` keeps one that holds anything.
                    let below = archive.ancestors().skip(1).take_while(|d| *d != out_dir);
                    for d in below.chain((!out_existed).then_some(out_dir)) {
                        let _ = fs::remove_dir(d);
                    }
                } else {
                    eprintln!(
                        "corfs-pack-ntfs: note: {} archive(s) already written under {} \
                         remain: remove them to start over, or pack the rest into another \
                         directory with --only",
                        done.len(),
                        out_dir.display()
                    );
                }
                return Err(e);
            }
        }
    }
    Ok(done)
}
