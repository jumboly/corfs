//! `corfs pack --split-depth`: every directory at one depth of a tree becomes its own
//! archive, in one run. Files above that depth (and directories that do not reach it)
//! are left out, with a count on stderr. Nothing binds the archives together: an
//! application that reads several picks the archive for a path itself (by its first
//! components, or computed from tile coordinates), as `docs/split-archives.md` shows.
//!
//! Each archive holds complete paths (a split directory's path is not stripped), so
//! that an archive is complete on its own and says the same thing wherever it is
//! placed. That is why a split directory is not packed on its own: each archive is
//! packed by walking the whole source tree through a [`PackSource`] that keeps only
//! the path down to its directory and everything below it. The walk of
//! `corfs::pack_source` owns the order and the errors, as it does for a plain
//! directory.
//!
//! `--only` packs some of those directories, to finish a split that was stopped or to
//! remake one archive: what it writes is, byte for byte, what the whole split writes for
//! them, and it refuses whatever the whole split refuses.
//!
//! What can be refused is refused before anything is written: the output directory
//! must be new or empty and not inside the source, there must be a directory at the
//! depth, every `--only` must name one of them, and with `--ignore-case` no two of those
//! directories may be the same path ignoring case. A failure while packing leaves the
//! archives already written under the output directory (with none written, the empty
//! directories this run made are removed); a note on stderr says so, and
//! the caller either removes them or packs the rest into another directory with `--only`
//! (the next run refuses the non-empty directory, so they cannot be mixed into a second
//! attempt by accident).

use corfs::{DirSource, Error, PackEntry, PackSource, Progress, Result, Stats, WriteOptions};
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn invalid(what: impl Into<String>) -> Error {
    Error::InvalidInput(what.into())
}

/// A [`DirSource`] pruned to one subtree, reached from the root: the walk keeps only
/// the one child that leads there, then everything below it. Node paths are the
/// source's, so a node's depth is its path below the source root.
struct Pruned {
    inner: DirSource,
    src: PathBuf,
    /// The subtree's path, by components.
    target: Vec<String>,
}

impl Pruned {
    fn new(src: &Path, dst: &Path, target: Vec<String>) -> Result<Pruned> {
        Ok(Pruned {
            // `DirSource::new` refuses a `dst` inside `src`, as a plain pack does.
            inner: DirSource::new(src, dst)?,
            src: src.to_path_buf(),
            target,
        })
    }

    /// Components of `dir` below the source root (0 for the root itself).
    fn depth(&self, dir: &Path) -> usize {
        dir.strip_prefix(&self.src)
            .map(|r| r.components().count())
            .unwrap_or(0)
    }
}

impl PackSource for Pruned {
    type Node = PathBuf;

    fn root(&self) -> PathBuf {
        self.src.clone()
    }

    fn list(&mut self, dir: &PathBuf, out: &mut Vec<PackEntry<PathBuf>>) -> Result<()> {
        let mut all = Vec::new();
        self.inner.list(dir, &mut all)?;
        if let Some(next) = self.target.get(self.depth(dir)) {
            all.retain(|e| e.is_dir && &e.name == next);
        }
        out.append(&mut all);
        Ok(())
    }

    fn read(
        &mut self,
        file: &PathBuf,
        f: &mut dyn FnMut(&mut dyn std::io::Read) -> Result<()>,
    ) -> Result<()> {
        self.inner.read(file, f)
    }
}

/// One planned archive: its file and the subtree it holds.
struct Planned {
    archive: PathBuf,
    /// The split directory's path below the source, by components.
    target: Vec<String>,
}

/// Finds the directories at exactly `depth` below `src` (their paths, sorted) and
/// how many files lie above that depth, outside them: those are left out. Only
/// directories above the split depth are read; what is inside a split directory is
/// its own pack's business.
fn discover(src: &Path, depth: usize) -> Result<(Vec<String>, u64)> {
    let mut split = Vec::new();
    let mut left_out = 0u64;
    let mut stack: Vec<(PathBuf, String, usize)> = vec![(src.to_path_buf(), String::new(), 0)];
    while let Some((dir, rel, d)) = stack.pop() {
        if d == depth {
            split.push(rel);
            continue;
        }
        for e in fs::read_dir(&dir).map_err(|e| io_at(&dir, e))? {
            let e = e.map_err(|e| io_at(&dir, e))?;
            let ft = e.file_type().map_err(|err| io_at(&e.path(), err))?;
            let name = e.file_name().into_string().map_err(|n| {
                Error::InvalidInput(format!("{}: file name is not UTF-8", dir.join(n).display()))
            })?;
            if ft.is_dir() {
                let rel = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                stack.push((e.path(), rel, d + 1));
            } else {
                // Anything but a directory (a symbolic link too, which a pack would
                // refuse) is left out here and only counted.
                left_out += 1;
            }
        }
    }
    split.sort();
    Ok((split, left_out))
}

/// Plans the archives of the split of `src` at `depth` into `out_dir` (those of the
/// directories in `only`, unless it is empty), refusing a split with nothing to pack
/// before an archive is written. Also returns how many files are left out (above the
/// depth).
fn plan(
    src: &Path,
    out_dir: &Path,
    depth: usize,
    only: &[String],
    case_insensitive: bool,
) -> Result<(Vec<Planned>, u64)> {
    let (mut dirs, left_out) = discover(src, depth)?;
    if dirs.is_empty() {
        // Succeeding with no archive would hide that nothing of the tree went in.
        return Err(invalid(format!(
            "{}: no directory at depth {depth}: nothing to pack",
            src.display()
        )));
    }
    if case_insensitive {
        // An --ignore-case archive holds its paths in lower case, so two directories
        // spelled differently in case only would make two archives of the same paths.
        // Refused here rather than when the second is written, so that nothing is, and
        // before `only` narrows the list: two runs with one of them each would make the
        // same two archives without either run seeing both.
        let mut folded: Vec<(String, &String)> =
            dirs.iter().map(|p| (p.to_ascii_lowercase(), p)).collect();
        folded.sort();
        if let Some(w) = folded.windows(2).find(|w| w[0].0 == w[1].0) {
            return Err(invalid(format!(
                "{} and {} are the same path ignoring case: with --ignore-case they \
                 would make two archives of the same paths; rename one",
                src.join(w[0].1).display(),
                src.join(w[1].1).display()
            )));
        }
    }
    if !only.is_empty() {
        // Skipping a name that matches nothing would leave an archive missing unnoticed.
        if let Some(missing) = only.iter().find(|o| !dirs.contains(o)) {
            return Err(invalid(format!(
                "--only {missing}: {} has no directory at depth {depth} with this path \
                 (give it relative to there, spelled as found, with '/' between names)",
                src.display()
            )));
        }
        dirs.retain(|d| only.contains(d));
    }
    let planned = dirs
        .iter()
        .map(|p| Planned {
            archive: out_dir.join(format!("{p}.corfs")),
            target: p.split('/').map(str::to_owned).collect(),
        })
        .collect();
    Ok((planned, left_out))
}

/// Collects the temporary files of a pack under `dir`, down to `depth` levels: a split
/// writes them beside its archives, so none of its own are deeper, and the bound keeps
/// a wrong directory given as the output from being searched whole. What cannot be
/// read is skipped, since this only adds a hint to an error.
fn find_temp(dir: &Path, depth: usize, found: &mut Vec<PathBuf>) {
    let Ok(entries) = fs::read_dir(dir) else {
        return;
    };
    for e in entries.flatten() {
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

/// The refusal of a non-empty output directory. It points out temporary files, which
/// a crash or a power cut leaves behind: they are hidden by name on Unix and easy to
/// miss elsewhere. They are not removed, since a pack still running may own them.
fn not_empty(out_dir: &Path, depth: usize) -> Error {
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
    invalid(format!(
        "{}: the output directory is not empty{hint}",
        out_dir.display()
    ))
}

/// Removes the directories made for the first `archive`, whose pack failed: left empty in
/// `out_dir`, they would make the next run refuse it as not empty. `out_dir` was empty or
/// missing (`out_existed`) when the run began, so what is below it on the way to the
/// archive is this run's. `remove_dir` keeps a directory that holds anything; a failure is
/// ignored, since the error to report is the pack's.
fn remove_made_dirs(archive: &Path, out_dir: &Path, out_existed: bool) {
    let below = archive.ancestors().skip(1).take_while(|d| *d != out_dir);
    for d in below.chain((!out_existed).then_some(out_dir)) {
        let _ = fs::remove_dir(d);
    }
}

/// Called with which archive is being written and of how many (from 1), and the progress
/// over all of them: the counts run on, so that a rate since the start stays true.
type OnProgress<'a> = dyn FnMut((usize, usize), &Progress<'_>) -> ControlFlow<()> + 'a;

/// Packs `src` split at `depth` into archives under `out_dir`, each named after its
/// directory (`tiles/14` becomes `tiles/14.corfs`), and returns each archive's file
/// and statistics in path order. With `only` not empty, just the directories it names.
/// See the module comment for what is refused up front and what a failure partway leaves
/// behind.
pub fn run(
    src: &Path,
    out_dir: &Path,
    depth: usize,
    only: &[String],
    opts: WriteOptions,
    progress: &mut OnProgress<'_>,
) -> Result<Vec<(PathBuf, Stats)>> {
    if depth == 0 {
        return Err(invalid(
            "--split-depth 0 would not split: give 1 or more, or pack without --split-depth",
        ));
    }
    // The output directory is created by this run or must be empty: what a failed
    // run left behind is never mixed into another attempt.
    let out_existed = match fs::read_dir(out_dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(not_empty(out_dir, depth));
            }
            true
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => false,
        Err(e) => return Err(io_at(out_dir, e)),
    };
    // The archives must not land inside the source (the walk would read them into
    // themselves). Compared on canonical paths, through the parent when `out_dir`
    // does not exist yet.
    let src_real = fs::canonicalize(src).map_err(|e| io_at(src, e))?;
    let parent = match out_dir.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent_real = fs::canonicalize(parent).map_err(|e| io_at(parent, e))?;
    let out_real = match out_dir.file_name() {
        Some(name) => parent_real.join(name),
        None => parent_real.clone(),
    };
    if out_real.starts_with(&src_real) {
        return Err(invalid(format!(
            "{}: the output directory must not be inside the source directory",
            out_dir.display()
        )));
    }
    let (planned, left_out) = plan(src, out_dir, depth, only, opts.case_insensitive)?;
    if left_out > 0 {
        // Not an error: the files above the depth are often a readme or an index that
        // is not meant to be split; one line says they are not in any archive.
        eprintln!(
            "corfs: warning: {left_out} file(s) above depth {depth} left out: only the \
             directories at depth {depth} are packed"
        );
    }
    fs::create_dir_all(out_dir).map_err(|e| io_at(out_dir, e))?;

    let mut stats = Vec::with_capacity(planned.len());
    let (mut files, mut bytes) = (0, 0);
    for (i, p) in planned.iter().enumerate() {
        let (files_before, bytes_before) = (files, bytes);
        let packed = p
            .archive
            .parent()
            .map_or(Ok(()), |d| fs::create_dir_all(d).map_err(|e| io_at(d, e)))
            .and_then(|()| {
                let mut source = Pruned::new(src, &p.archive, p.target.clone())?;
                corfs::pack_source(&mut source, &p.archive, opts, |now| {
                    files = files_before + now.files;
                    bytes = bytes_before + now.bytes;
                    let now = Progress {
                        files,
                        bytes,
                        ..*now
                    };
                    progress((i + 1, planned.len()), &now)
                })
            });
        match packed {
            Ok(s) => stats.push((p.archive.clone(), s)),
            Err(e) => {
                if !stats.is_empty() {
                    eprintln!(
                        "corfs: note: {} archive(s) already written under {} remain: \
                         remove them to start over, or pack the rest into another \
                         directory with --only",
                        stats.len(),
                        out_dir.display()
                    );
                } else {
                    remove_made_dirs(&p.archive, out_dir, out_existed);
                }
                return Err(e);
            }
        }
    }
    Ok(stats)
}
