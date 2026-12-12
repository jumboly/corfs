use crate::{Archive, Error, Result};
use corfs_core::{crc32c, validate_path};
use std::fs::{self, OpenOptions};
use std::io::{self, Write};
use std::path::{Path, PathBuf};

/// Writes every file of `archive` below `out_dir` and returns the file count.
///
/// `out_dir` must not exist or must be an empty directory. Every directory and file
/// below it is then created by this function (`create_dir` / `create_new`), so nothing
/// is overwritten and no pre-existing symlink can redirect a write. On a
/// case-insensitive filesystem, two paths differing only in case therefore fail with
/// an error instead of one silently replacing the other.
pub fn extract(archive: &Archive, out_dir: &Path) -> Result<u64> {
    match fs::symlink_metadata(out_dir) {
        Ok(m) if m.is_dir() => {
            if fs::read_dir(out_dir)?.next().is_some() {
                return Err(Error::InvalidInput(format!(
                    "{}: output directory is not empty",
                    out_dir.display()
                )));
            }
        }
        Ok(_) => {
            return Err(Error::InvalidInput(format!(
                "{}: exists and is not a directory",
                out_dir.display()
            )));
        }
        Err(e) if e.kind() == io::ErrorKind::NotFound => fs::create_dir_all(out_dir)?,
        Err(e) => return Err(e.into()),
    }
    // Directories created for the previous file. Keys sharing a prefix are contiguous
    // in key order, so a directory never needs creating again once it has been left;
    // finding one that already exists means a case-insensitive clash (or interference).
    let mut made: Vec<String> = Vec::new();
    let mut count = 0;
    let mut entries = archive.entries();
    while let Some((path, data, extent)) = entries.next()? {
        let corrupt = |cause| Error::Corrupt {
            at: path.to_owned(),
            cause,
        };
        // The format already forbids these, but a corrupt archive must not escape `out_dir`.
        validate_path(path.as_bytes()).map_err(corrupt)?;
        let components: Vec<&str> = path.split('/').collect();
        if cfg!(windows) && components.iter().any(|c| !windows_safe(c)) {
            return Err(Error::InvalidInput(format!(
                "{path}: not a valid file name on Windows"
            )));
        }
        if crc32c(data) != extent.crc32c {
            return Err(corrupt(corfs_core::Error::ChecksumMismatch));
        }
        let (dirs, _) = components.split_at(components.len() - 1);
        let keep = made.iter().zip(dirs).take_while(|(a, b)| a == *b).count();
        made.truncate(keep);
        let mut target: PathBuf = out_dir.to_path_buf();
        target.extend(&made);
        for d in &dirs[keep..] {
            target.push(d);
            fs::create_dir(&target).map_err(|e| at(&target, path, e))?;
            made.push((*d).to_owned());
        }
        target.push(components[components.len() - 1]);
        let mut f = OpenOptions::new()
            .write(true)
            .create_new(true)
            .open(&target)
            .map_err(|e| at(&target, path, e))?;
        f.write_all(data).map_err(|e| at(&target, path, e))?;
        count += 1;
    }
    Ok(count)
}

fn at(target: &Path, path: &str, e: io::Error) -> Error {
    Error::Io(io::Error::new(
        e.kind(),
        format!("{} (archive path {path}): {e}", target.display()),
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
