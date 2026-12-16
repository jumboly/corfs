//! `corfs pack --split-depth`: packing a tree as a collection (spec/collection.md) in
//! one run — every directory at one depth becomes its own archive and its own row,
//! the files above that depth go into an archive of the root row, and the manifest
//! that binds them is written last, by the same code as `corfs collection create`.
//!
//! An archive holds complete paths (spec/collection.md §7: a row's path is not
//! stripped), so a split directory is not packed on its own: each archive is packed
//! by walking the whole source tree through a [`PackSource`] that keeps only what
//! belongs to that archive. The walk of `corfs::pack_source` owns the order and the
//! errors, as it does for a plain directory.
//!
//! Everything that can be refused is refused before anything is written: the output
//! directory must be new or empty, every archive name must be one a manifest can
//! refer to (§4), and the planned rows must parse as a manifest. A failure while
//! packing leaves the archives already written under the output directory and no
//! manifest; a note on stderr says so, and removing them is left to the caller
//! (the next run refuses the non-empty directory, so they cannot be mixed into a
//! second attempt by accident).

use crate::collection;
use corfs::collection::{Manifest, Row};
use corfs::{DirSource, Error, PackEntry, PackSource, Progress, Result, Stats, WriteOptions};
use std::fs;
use std::io;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

/// The manifest written into the output directory.
const MANIFEST_NAME: &str = "collection.corfs.json";
/// The archive of the root row: the files above the split depth. A split directory
/// named `root` at depth 1 would plan the same file; the plan refuses that (below).
const ROOT_ARCHIVE: &str = "root.corfs";

fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn invalid(what: impl Into<String>) -> Error {
    Error::InvalidInput(what.into())
}

/// Which part of the tree one archive holds.
enum Part {
    /// The subtree at this path (its components), reached from the root: the walk
    /// keeps only the one child that leads there, then everything below it. An empty
    /// path is the whole tree (depth 0).
    Subtree(Vec<String>),
    /// Everything except the subtrees rooted at this depth: files and directories
    /// above them.
    Above(usize),
}

/// A [`DirSource`] pruned to one [`Part`] of the tree. Node paths are the source's,
/// so a node's depth is its path below the source root.
struct Pruned {
    inner: DirSource,
    src: PathBuf,
    part: Part,
}

impl Pruned {
    fn new(src: &Path, dst: &Path, part: Part) -> Result<Pruned> {
        Ok(Pruned {
            // `DirSource::new` refuses a `dst` inside `src`, as a plain pack does.
            inner: DirSource::new(src, dst)?,
            src: src.to_path_buf(),
            part,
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
        let depth = self.depth(dir);
        match &self.part {
            Part::Subtree(target) => {
                if depth < target.len() {
                    let next = &target[depth];
                    all.retain(|e| e.is_dir && &e.name == next);
                }
            }
            Part::Above(split) => {
                // A child directory at the split depth starts another archive.
                if depth + 1 >= *split {
                    all.retain(|e| !e.is_dir);
                }
            }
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

/// One planned row: its path, the archive to write and the part of the tree it holds.
struct Planned {
    path: String,
    archive: PathBuf,
    reference: String,
    part: Part,
}

/// What a finished run made, for the caller to report.
pub struct Done {
    pub manifest: PathBuf,
    pub rows: usize,
    pub archives: usize,
    /// (Row path, archive file, its statistics), in row order.
    pub stats: Vec<(String, PathBuf, Stats)>,
}

/// Finds the directories at exactly `depth` below `src` (their paths, sorted) and
/// how many entries the root row's archive would hold: every file above the split
/// depth and every directory above it (a directory at the split depth is a row, not
/// an entry of the root archive). Only directories above the split depth are read;
/// what is inside a split directory is its own pack's business.
fn discover(src: &Path, depth: usize) -> Result<(Vec<String>, u64)> {
    let mut split = Vec::new();
    let mut above = 0u64;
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
                if d + 1 < depth {
                    above += 1;
                }
                let rel = if rel.is_empty() {
                    name
                } else {
                    format!("{rel}/{name}")
                };
                stack.push((e.path(), rel, d + 1));
            } else {
                // A file above the split depth — or something a pack will refuse
                // (a symlink, say), which the root archive's pack then reports.
                above += 1;
            }
        }
    }
    split.sort();
    Ok((split, above))
}

/// Whether `name` can be one component of a manifest reference (spec/collection.md
/// §4), so that a directory the split cannot name fails before anything is written,
/// with the same advice `collection create` gives.
fn check_name(shown: &Path, name: &str) -> Result<()> {
    let ok = !name.is_empty()
        && name != "."
        && name != ".."
        && name
            .bytes()
            .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'));
    if ok {
        return Ok(());
    }
    Err(invalid(format!(
        "{}: the name {name:?} cannot be written in a manifest, which allows only \
         A-Z a-z 0-9 - . _ ~ in the names of archives and their directories \
         (spec/collection.md §4); rename it",
        shown.display()
    )))
}

/// Plans the rows of the split of `src` at `depth` into `out_dir`, refusing anything
/// the run could not finish before an archive is written.
fn plan(src: &Path, out_dir: &Path, depth: usize, case_insensitive: bool) -> Result<Vec<Planned>> {
    let (dirs, above) = discover(src, depth)?;
    let mut planned: Vec<Planned> = Vec::new();
    if depth == 0 {
        // The root itself is the one split directory; nothing is above it.
        planned.push(Planned {
            path: String::new(),
            archive: out_dir.join(ROOT_ARCHIVE),
            reference: ROOT_ARCHIVE.to_owned(),
            part: Part::Subtree(Vec::new()),
        });
    } else {
        for p in &dirs {
            let comps: Vec<String> = p.split('/').map(str::to_owned).collect();
            for c in &comps {
                check_name(&src.join(p), c)?;
            }
            planned.push(Planned {
                path: p.clone(),
                archive: out_dir.join(format!("{p}.corfs")),
                reference: format!("{p}.corfs"),
                part: Part::Subtree(comps),
            });
        }
        if above > 0 {
            planned.push(Planned {
                path: String::new(),
                archive: out_dir.join(ROOT_ARCHIVE),
                reference: ROOT_ARCHIVE.to_owned(),
                part: Part::Above(depth),
            });
        }
    }
    if planned.is_empty() {
        return Err(invalid(format!(
            "{}: nothing at depth {depth} and nothing above it: nothing to pack",
            src.display()
        )));
    }
    // Two rows planning the same file (a split directory `root` at depth 1 meets the
    // root row's archive) cannot be told apart once written.
    for (i, a) in planned.iter().enumerate() {
        if planned[i + 1..].iter().any(|b| b.archive == a.archive) {
            return Err(invalid(format!(
                "{}: rows {:?} and another row would both be written to {}; \
                 rename the directory",
                src.display(),
                a.path,
                a.archive.display()
            )));
        }
    }
    if case_insensitive {
        // The row paths as the manifest will hold them (spec/collection.md §6): in
        // lower case, as the archives hold their paths. The archives keep the names
        // of the directories they come from.
        for p in &mut planned {
            p.path.make_ascii_lowercase();
        }
    }
    planned.sort_by(|a, b| a.path.cmp(&b.path));
    // The rules between rows (duplicates, which after folding include paths equal
    // ignoring case) are the manifest parser's; the planned rows must pass it before
    // anything is written, as `collection create` checks the rows it is given.
    let m = Manifest {
        case_insensitive,
        rows: planned
            .iter()
            .map(|p| Row {
                path: p.path.clone(),
                archive: p.reference.clone(),
                size: 0,
                root_crc32c: 0,
            })
            .collect(),
    };
    Manifest::parse(m.to_json().as_bytes())
        .map_err(|e| invalid(format!("the rows do not make a valid manifest: {e}")))?;
    Ok(planned)
}

/// Packs `src` as a collection in `out_dir`, split at `depth`, and writes the
/// manifest. See the module comment for what is refused up front and what a failure
/// partway leaves behind.
pub fn run(
    src: &Path,
    out_dir: &Path,
    depth: usize,
    opts: WriteOptions,
    progress: &mut dyn FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> Result<Done> {
    // The output directory is created by this run or must be empty: what a failed
    // run left behind is never mixed into another attempt.
    match fs::read_dir(out_dir) {
        Ok(mut entries) => {
            if entries.next().is_some() {
                return Err(invalid(format!(
                    "{}: the output directory is not empty",
                    out_dir.display()
                )));
            }
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {}
        Err(e) => return Err(io_at(out_dir, e)),
    }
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
    let planned = plan(src, out_dir, depth, opts.case_insensitive)?;
    fs::create_dir_all(out_dir).map_err(|e| io_at(out_dir, e))?;

    let mut stats = Vec::with_capacity(planned.len());
    let mut written = 0usize;
    let mut pack = |planned: &[Planned]| -> Result<()> {
        for p in planned {
            if let Some(d) = p.archive.parent() {
                fs::create_dir_all(d).map_err(|e| io_at(d, e))?;
            }
            let mut source = match &p.part {
                Part::Subtree(comps) => Pruned::new(src, &p.archive, Part::Subtree(comps.clone()))?,
                Part::Above(d) => Pruned::new(src, &p.archive, Part::Above(*d))?,
            };
            let s = corfs::pack_source(&mut source, &p.archive, opts, &mut *progress)?;
            written += 1;
            stats.push((p.path.clone(), p.archive.clone(), s));
        }
        Ok(())
    };
    if let Err(e) = pack(&planned) {
        eprintln!(
            "corfs: note: {written} archive(s) already written under {} remain, \
             and no manifest was written; remove them before trying again",
            out_dir.display()
        );
        return Err(e);
    }
    // The manifest last, by the code of `collection create`, which reads the sizes
    // and root CRCs from the archives and checks the result as `check` does.
    let manifest = out_dir.join(MANIFEST_NAME);
    let rows: Vec<String> = planned
        .iter()
        .map(|p| format!("{}={}", p.path, p.archive.display()))
        .collect();
    match collection::create(&manifest, &rows, None) {
        Ok(c) => Ok(Done {
            manifest,
            rows: c.rows,
            archives: c.archives,
            stats,
        }),
        Err(e) => {
            eprintln!(
                "corfs: note: the archives written under {} remain, \
                 and no manifest was written; remove them before trying again",
                out_dir.display()
            );
            Err(e)
        }
    }
}
