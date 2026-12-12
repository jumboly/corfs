use crate::tree::{Conflict, DirTracker, split_parent};
use crate::{Archive, Entry, Error, Result, io_at};
use corfs_core::{crc32c, fold_ascii};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Writes every file and directory of `archive` below `out_dir` and returns the file
/// count.
///
/// `out_dir` must not exist or must be an empty directory (not a symlink to one). Every
/// directory and file below it is then created by this function (`create_dir` /
/// `create_new`), so nothing is overwritten and no pre-existing symlink can redirect a
/// write. On a case-insensitive or normalizing filesystem, two archive paths that map
/// to the same name therefore fail with an error instead of one silently replacing
/// the other.
///
/// Names are restored as spelled in the archive (also in a case-insensitive one).
///
/// A failed extract leaves whatever it wrote so far in `out_dir`; remove it before
/// retrying.
pub fn extract(archive: &Archive, out_dir: &Path) -> Result<u64> {
    match fs::symlink_metadata(out_dir) {
        Ok(m) if m.is_dir() => {
            let mut it = fs::read_dir(out_dir).map_err(|e| io_at(out_dir, e))?;
            if it.next().is_some() {
                return Err(Error::InvalidInput(format!(
                    "{}: output directory is not empty",
                    out_dir.display()
                )));
            }
        }
        Ok(m) if m.file_type().is_symlink() => {
            return Err(Error::InvalidInput(format!(
                "{}: is a symbolic link; give the directory it points to instead",
                out_dir.display()
            )));
        }
        Ok(_) => {
            return Err(Error::InvalidInput(format!(
                "{}: exists and is not a directory",
                out_dir.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => {
            fs::create_dir_all(out_dir).map_err(|e| io_at(out_dir, e))?
        }
        Err(e) => return Err(io_at(out_dir, e)),
    }
    // The same walk as the writer's: directories open along the current path are
    // created once when first entered, so finding one that exists means two archive
    // paths clash on this filesystem (or interference).
    // Tracked by path as searched (folded in a case-insensitive archive), so a
    // directory and its spelled path are matched the way the archive matches them.
    let ci = archive.header().case_insensitive;
    let mut tree = DirTracker::new(false);
    let mut closed = Vec::new();
    let mut count = 0;
    let mut entries = archive.entries();
    while let Some(entry) = entries.next()? {
        let (path, file) = match entry {
            Entry::File { path, data, extent } => (path, Some((data, extent))),
            Entry::Dir { path } => (path, None),
        };
        // `entries` has validated the path, so it cannot escape `out_dir`.
        let corrupt = |cause| Error::Corrupt {
            at: path.to_owned(),
            cause,
        };
        let conflict = |_: Conflict| {
            corrupt(corfs_core::Error::Corrupt(
                "path is both a file and a directory",
            ))
        };
        if cfg!(windows) && path.split('/').any(|c| !windows_safe(c)) {
            return Err(Error::InvalidInput(format!(
                "{path}: not a valid file name on Windows"
            )));
        }
        if let Some((data, extent)) = file {
            if crc32c(data) != extent.crc32c {
                return Err(corrupt(corfs_core::Error::ChecksumMismatch));
            }
        }
        let mut searched = path.as_bytes().to_vec();
        if ci {
            fold_ascii(&mut searched);
        }
        let (parent, name) = split_parent(path.as_bytes());
        let (s_parent, s_name) = split_parent(&searched);
        let opened = tree
            .enter(s_parent, parent, &mut closed)
            .map_err(conflict)?;
        closed.clear();
        let mut target: PathBuf = out_dir.to_path_buf();
        let dirs: Vec<&[u8]> = if parent.is_empty() {
            Vec::new()
        } else {
            parent.split(|&b| b == b'/').collect()
        };
        let first_new = dirs.len() - opened;
        for (i, d) in dirs.iter().enumerate() {
            target.push(utf8(d));
            if i >= first_new {
                fs::create_dir(&target).map_err(|e| at(&target, path, e))?;
            }
        }
        target.push(utf8(name));
        match file {
            Some((data, _)) => {
                tree.add_file(s_name);
                let mut f = OpenOptions::new()
                    .write(true)
                    .create_new(true)
                    .open(&target)
                    .map_err(|e| at(&target, path, e))?;
                f.write_all(data).map_err(|e| at(&target, path, e))?;
                count += 1;
            }
            None => {
                // A directory with entries beneath it was created when they came by.
                if !tree.has_subdir(s_name) {
                    fs::create_dir(&target).map_err(|e| at(&target, path, e))?;
                }
                tree.add_dir_entry(s_name).map_err(conflict)?;
            }
        }
    }
    Ok(count)
}

/// The parts of a validated path are UTF-8 (split at '/'), so this never loses bytes.
fn utf8(b: &[u8]) -> &str {
    std::str::from_utf8(b).unwrap_or_default()
}

fn at(target: &Path, path: &str, e: io::Error) -> Error {
    let hint = if e.kind() == io::ErrorKind::AlreadyExists {
        " (two archive paths map to the same name on this filesystem, e.g. they differ \
         only by case or Unicode normalization)"
    } else {
        ""
    };
    Error::Io(io::Error::new(
        e.kind(),
        format!("{} (archive path {path}): {e}{hint}", target.display()),
    ))
}

/// Names Windows would reinterpret: separators, drive/stream colons, reserved devices.
fn windows_safe(name: &str) -> bool {
    let stem = name
        .split('.')
        .next()
        .unwrap_or(name)
        .trim_end()
        .to_ascii_uppercase();
    let reserved = matches!(stem.as_str(), "CON" | "PRN" | "AUX" | "NUL")
        || ((stem.starts_with("COM") || stem.starts_with("LPT"))
            && stem.len() == 4
            && stem.as_bytes()[3].is_ascii_digit());
    !reserved && !name.contains(['\\', ':'])
}

#[cfg(test)]
mod tests {
    #[test]
    fn windows_safe() {
        for ok in ["a", "con1", "console", "COM", "x.con", "lpt"] {
            assert!(super::windows_safe(ok), "{ok}");
        }
        for bad in [
            "CON", "con.txt", "Nul", "com1", "LPT9.log", "a\\b", "c:", "a:b",
        ] {
            assert!(!super::windows_safe(bad), "{bad}");
        }
    }
}
