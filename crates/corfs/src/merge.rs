//! Joining archives into one, paths unchanged (`corfs merge`).

use crate::pack::{PackEntry, PackSource, pack_checked};
use crate::{Archive, Error, Progress, Result, Stat, Stats, WriteOptions};
use std::io::Read;
use std::ops::ControlFlow;
use std::path::Path;

/// Writes a new archive at `dst` holding every file and directory of `inputs` at the
/// same paths: their union. Local archives only (each is memory-mapped).
///
/// A directory may be in several inputs; its contents are joined. A file in more than
/// one input is an error naming both, even with equal contents, as is a path that is a
/// file in one input and a directory in another: an input is never silently preferred.
/// All inputs must have the same case mode (`--ignore-case` or not), which the output
/// gets too (`opts.case_insensitive` is ignored); case-insensitive inputs hold their
/// paths in lower case, so paths that differ only in case meet as the same path.
///
/// The output is built by the walk of [`pack_source`](crate::pack_source), so it is the
/// archive [`pack_dir`](crate::pack_dir) would make from a directory holding the union,
/// with the same `opts` (`root_reserve` is sized from the union as there), byte for
/// byte. Memory is the listings of the directories on the current path, as for
/// `pack_dir`, not the number of entries. Each file's CRC-32C is checked as it is
/// copied, and the number of files found is checked against the inputs' headers
/// before the output is finished (a mismatch leaves nothing at `dst`); run `verify` on
/// an input for a full check. The progress total is that sum of the headers.
pub fn merge(
    inputs: &[impl AsRef<Path>],
    dst: &Path,
    opts: WriteOptions,
    progress: impl FnMut(&Progress<'_>) -> ControlFlow<()>,
) -> Result<Stats> {
    let Some(first) = inputs.first() else {
        return Err(Error::InvalidInput("no archives to merge".into()));
    };
    let mut source = Merge { inputs: Vec::new() };
    for p in inputs {
        let p = p.as_ref();
        source.inputs.push(Input {
            archive: Archive::open_mapped(p)?,
            name: p.display().to_string(),
        });
    }
    let ci = source.inputs[0].archive.is_case_insensitive();
    if let Some(other) = source
        .inputs
        .iter()
        .find(|i| i.archive.is_case_insensitive() != ci)
    {
        let with = |ci| if ci { "with" } else { "without" };
        return Err(Error::InvalidInput(format!(
            "{} is packed {} --ignore-case and {} {} it: archives of different case modes \
             cannot be merged",
            first.as_ref().display(),
            with(ci),
            other.name,
            with(!ci)
        )));
    }
    let expected: u64 = source
        .inputs
        .iter()
        .filter_map(|i| i.archive.file_count())
        .sum();
    let opts = WriteOptions {
        case_insensitive: ci,
        ..opts
    };
    pack_checked(&mut source, dst, opts, progress, Some(expected), |found| {
        // Listing only follows directory entries; a damaged input could hide files
        // from it, which would otherwise vanish from the output without a word.
        if found == expected {
            return Ok(());
        }
        Err(Error::InvalidInput(format!(
            "the inputs hold {expected} files by their headers, but {found} were found by \
             listing them: an input is damaged (check each with `corfs verify`)"
        )))
    })
}

struct Input {
    archive: Archive,
    name: String,
}

struct Merge {
    inputs: Vec<Input>,
}

enum Node {
    /// A directory at `path` in each of the inputs `from` (indexes into `inputs`).
    Dir { path: String, from: Vec<usize> },
    /// A file at `path` in one input, with its stored CRC-32C.
    File {
        path: String,
        input: usize,
        crc: u32,
    },
}

fn join(dir: &str, name: &str) -> String {
    if dir.is_empty() {
        name.to_owned()
    } else {
        format!("{dir}/{name}")
    }
}

impl PackSource for Merge {
    type Node = Node;

    fn root(&self) -> Node {
        Node::Dir {
            path: String::new(),
            from: (0..self.inputs.len()).collect(),
        }
    }

    fn list(&mut self, dir: &Node, out: &mut Vec<PackEntry<Node>>) -> Result<()> {
        let Node::Dir { path, from } = dir else {
            return Ok(());
        };
        // (name, input, what it is there), grouped by name below; the input order is
        // kept within a name so that messages name the inputs as given.
        let mut all = Vec::new();
        for &i in from {
            for e in self.inputs[i].archive.read_dir(path)? {
                all.push((e.name, i, e.stat));
            }
        }
        all.sort_by(|a, b| (&a.0, a.1).cmp(&(&b.0, b.1)));
        for group in all.chunk_by(|a, b| a.0 == b.0) {
            let (name, input, stat) = &group[0];
            let child = join(path, name);
            let file = group.iter().position(|g| matches!(g.2, Stat::File(_)));
            if let (Some(f), true) = (file, group.len() > 1) {
                let other = if f == 0 { 1 } else { 0 };
                let (a, b) = (
                    &self.inputs[group[f].1].name,
                    &self.inputs[group[other].1].name,
                );
                return Err(Error::InvalidInput(match group[other].2 {
                    Stat::File(_) => format!("{child}: a file in both {a} and {b}"),
                    Stat::Dir => format!("{child}: a file in {a} but a directory in {b}"),
                }));
            }
            out.push(match stat {
                Stat::File(e) => PackEntry {
                    name: name.clone(),
                    is_dir: false,
                    node: Node::File {
                        path: child,
                        input: *input,
                        crc: e.crc32c,
                    },
                },
                Stat::Dir => PackEntry {
                    name: name.clone(),
                    is_dir: true,
                    node: Node::Dir {
                        path: child,
                        from: group.iter().map(|g| g.1).collect(),
                    },
                },
            });
        }
        Ok(())
    }

    fn read(&mut self, file: &Node, f: &mut dyn FnMut(&mut dyn Read) -> Result<()>) -> Result<()> {
        let Node::File { path, input, crc } = file else {
            return Ok(());
        };
        let input = &self.inputs[*input];
        let corrupt = |cause| Error::Corrupt {
            at: format!("{}: {path}", input.name),
            cause,
        };
        let data = input
            .archive
            .get(path)?
            .ok_or_else(|| corrupt(corfs_core::Error::Corrupt("listed file not found")))?;
        // A local read is not CRC-checked (only `verify` is), and a copy must not carry
        // damaged bytes into an archive whose new CRC would vouch for them.
        if corfs_core::crc32c(&data) != *crc {
            return Err(corrupt(corfs_core::Error::ChecksumMismatch));
        }
        f(&mut &data[..])
    }

    fn origin(&self, node: &Node) -> Option<String> {
        let names = |from: &[usize]| {
            let v: Vec<&str> = from.iter().map(|&i| self.inputs[i].name.as_str()).collect();
            v.join(", ")
        };
        Some(match node {
            Node::Dir { from, .. } => format!("in {}", names(from)),
            Node::File { input, .. } => format!("in {}", names(&[*input])),
        })
    }
}
