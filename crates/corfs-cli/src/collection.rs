//! `corfs collection create|check` and the manifest side of `info`: writing a manifest
//! from archives (spec/collection.md), and checking one against its archives.

use corfs::collection::{MAX_MANIFEST_LEN, Manifest, Row, resolve_url};
use corfs::remote::{HttpSource, RemoteOptions};
use corfs::{Archive, Error, Result, Stat};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::io::{self, Read, Write};
use std::ops::ControlFlow;
use std::path::{Component, Path, PathBuf};

/// Longest archive reference (spec/collection.md §4).
const MAX_REFERENCE_LEN: usize = 4095;

/// How many entries outside an archive's rows `check` names.
const SHOWN: usize = 5;

/// Whether a path or URL names a collection manifest rather than an archive: it ends
/// in `.json`, ASCII case ignored; a URL (anything with `://`) is looked at before its
/// first `?` or `#`, while in a file path those are plain characters. The rule of
/// spec/collection.md §2, shared with the viewer so that both tools take the same
/// files as manifests; decided by name so that nothing is read to tell.
pub fn is_manifest(path_or_url: &str) -> bool {
    let name = if path_or_url.contains("://") {
        path_or_url.split(['?', '#']).next().unwrap_or_default()
    } else {
        path_or_url
    };
    name.len() >= 5
        && name
            .get(name.len() - 5..)
            .is_some_and(|ext| ext.eq_ignore_ascii_case(".json"))
}

/// An http(s):// URL given where an archive or manifest is expected.
pub fn as_url(p: &Path) -> Option<&str> {
    p.to_str()
        .filter(|s| s.starts_with("http://") || s.starts_with("https://"))
}

fn io_at(path: &Path, e: io::Error) -> Error {
    Error::Io(io::Error::new(e.kind(), format!("{}: {e}", path.display())))
}

fn invalid(what: impl Into<String>) -> Error {
    Error::InvalidInput(what.into())
}

/// Reads and checks the manifest at a local path or URL.
fn read_manifest(manifest: &Path) -> Result<Manifest> {
    // One byte more than the largest valid manifest, so that a larger one is refused
    // by the parser rather than read whole.
    let text = match as_url(manifest) {
        Some(url) => {
            // A fragment is never sent.
            let fetched = url.split('#').next().unwrap_or_default();
            HttpSource::new(fetched)?.get_all(MAX_MANIFEST_LEN + 1)?
        }
        None => {
            let f = fs::File::open(manifest).map_err(|e| io_at(manifest, e))?;
            let mut text = Vec::new();
            f.take(MAX_MANIFEST_LEN + 1)
                .read_to_end(&mut text)
                .map_err(|e| io_at(manifest, e))?;
            text
        }
    };
    Manifest::parse(&text).map_err(|e| match e {
        Error::Collection(s) => Error::Collection(format!("{}: {s}", manifest.display())),
        e => e,
    })
}

/// `info` of a manifest: what the rows say, without opening any archive.
pub fn info(manifest: &Path, out: &mut impl Write) -> Result<()> {
    let m = read_manifest(manifest)?;
    let archives = by_archive(&m).len();
    writeln!(
        out,
        "collection:    {} rows, {archives} archives",
        m.rows.len()
    )?;
    let case = if m.case_insensitive {
        "insensitive (ASCII A-Z; paths stored in lower case)"
    } else {
        "sensitive"
    };
    writeln!(out, "case:          {case}")?;
    for r in &m.rows {
        writeln!(out, "row:           {:?} -> {}", r.path, r.archive)?;
    }
    Ok(())
}

/// The rows of each distinct archive (spec/collection.md §4: by the reference's bytes),
/// in the order of the references.
fn by_archive(m: &Manifest) -> BTreeMap<&str, Vec<&Row>> {
    let mut by: BTreeMap<&str, Vec<&Row>> = BTreeMap::new();
    for r in &m.rows {
        by.entry(&r.archive).or_default().push(r);
    }
    by
}

/// Opens the archive `reference` names in the manifest at `manifest`, as a reader of
/// the collection would find it (spec/collection.md §4).
fn open_member(manifest: &Path, reference: &str) -> Result<Archive> {
    match as_url(manifest) {
        Some(url) => Archive::open_remote(
            HttpSource::new(&resolve_url(url, reference))?,
            RemoteOptions::for_collection(),
        ),
        None => {
            let mut p = manifest.parent().map(Path::to_path_buf).unwrap_or_default();
            p.extend(reference.split('/'));
            Archive::open_mapped(&p)
        }
    }
}

/// What `check` found.
pub struct Checked {
    pub rows: usize,
    pub archives: usize,
    /// Files verified, with `full`.
    pub files: u64,
}

/// Opens every archive of the manifest and checks it against its rows (spec/collection.md
/// §5: size, root CRC, case mode; opening also checks the archive's header and root),
/// looks for entries outside its rows (§6, the archive's extent; only the directories
/// above the rows are listed), and with `full` verifies it as `corfs verify` does. Each problem is
/// reported on stderr with its archive and rows, and fails the check at the end, so
/// that one run shows them all. Rows whose archive has nothing below their path are
/// reported as warnings only: a row may stand for a subtree that is empty for now.
pub fn check(manifest: &Path, full: bool) -> Result<Checked> {
    if full && as_url(manifest).is_some() {
        return Err(invalid(
            "--full needs a local manifest: it verifies archives through memory mappings",
        ));
    }
    let m = read_manifest(manifest)?;
    let groups = by_archive(&m);
    let mut bad = 0;
    let mut files = 0;
    for (reference, rows) in &groups {
        let paths: Vec<String> = rows.iter().map(|r| format!("{:?}", r.path)).collect();
        let s = if rows.len() > 1 { "s" } else { "" };
        let label = format!("{reference} (row{s} {})", paths.join(", "));
        let Some(&row) = rows.first() else { continue };
        match check_archive(manifest, &m, row, rows, full) {
            Ok(n) => files += n,
            Err(e) => {
                eprintln!("corfs: {label}: {e}");
                bad += 1;
            }
        }
    }
    if bad > 0 {
        return Err(Error::Collection(format!(
            "{}: {bad} of {} archives failed the check",
            manifest.display(),
            groups.len()
        )));
    }
    Ok(Checked {
        rows: m.rows.len(),
        archives: groups.len(),
        files,
    })
}

/// Checks one archive; returns the files verified (with `full`).
fn check_archive(
    manifest: &Path,
    m: &Manifest,
    row: &Row,
    rows: &[&Row],
    full: bool,
) -> Result<u64> {
    let a = open_member(manifest, &row.archive)?;
    let h = *a
        .header()
        .ok_or(Error::Unsupported("not a single archive"))?;
    let mode = |ci| if ci { "insensitive" } else { "sensitive" };
    let mut why = Vec::new();
    if h.archive_length != row.size {
        why.push(format!(
            "its size is {}, the manifest says {}",
            h.archive_length, row.size
        ));
    }
    if h.root.crc32c != row.root_crc32c {
        why.push(format!(
            "its root CRC-32C is {}, the manifest says {} (another version of the archive?)",
            h.root.crc32c, row.root_crc32c
        ));
    }
    if h.case_insensitive != m.case_insensitive {
        why.push(format!(
            "it is case-{}, the manifest says case-{}",
            mode(h.case_insensitive),
            mode(m.case_insensitive)
        ));
    }
    if !why.is_empty() {
        return Err(Error::Collection(why.join("; ")));
    }
    // One more than is shown, to tell whether there are more without reading on.
    let outside = m.out_of_place(&row.archive, &a, SHOWN + 1)?;
    if !outside.is_empty() {
        let shown: Vec<String> = outside
            .iter()
            .take(SHOWN)
            .map(|p| format!("{p:?}"))
            .collect();
        return Err(Error::Collection(format!(
            "it holds entries outside its rows (spec/collection.md §6: an archive holds \
             only what is below the rows that name it, and the directories leading \
             there): {}{}",
            shown.join(", "),
            if outside.len() > SHOWN {
                ", and more"
            } else {
                ""
            }
        )));
    }
    if full {
        a.verify()?;
    }
    for r in rows {
        if let Some(what) = hollow(&a, &r.path)? {
            eprintln!(
                "corfs: warning: row {:?}: {} has {what} (a mistyped path?)",
                r.path, r.archive
            );
        }
    }
    Ok(if full { h.file_count } else { 0 })
}

/// How a row's archive shows nothing below the row's path, if it does: the row then
/// shows an empty directory, which is legal but usually a mistyped path or archive.
/// A lookup and the first item of one listing: cheap even for a large archive.
fn hollow(a: &Archive, path: &str) -> Result<Option<&'static str>> {
    Ok(match a.stat(path)? {
        Some(Stat::Dir) => {
            let flow = a.list(path, None, None, |_, _| ControlFlow::Break(()))?;
            flow.is_continue().then_some(if path.is_empty() {
                "nothing in it"
            } else {
                "only an empty directory at the row's path"
            })
        }
        // Refused above as an entry outside the rows; kept so that the match needs no
        // reasoning about the order of the checks.
        Some(Stat::File(_)) => Some("a file at the row's path"),
        None => Some("nothing at or below the row's path"),
    })
}

/// One row as given: its path and the archive file (relative to the working directory).
type Given = (String, PathBuf);

/// `PATH=ARCHIVE`. Split at the first `=`, so a path with `=` needs `--rows-from`.
fn parse_row(arg: &str) -> Result<Given> {
    match arg.split_once('=') {
        Some((p, a)) if !a.is_empty() => Ok((p.to_owned(), PathBuf::from(a))),
        _ => Err(invalid(format!(
            "{arg:?}: a row is PATH=ARCHIVE (an empty PATH for the root)"
        ))),
    }
}

/// `--rows-from`: one row per line, `PATH<TAB>ARCHIVE` (split at the first tab); empty
/// lines are skipped and a CR before the line break is dropped.
fn read_rows(from: &Path) -> Result<Vec<Given>> {
    let mut text = String::new();
    let r = if from == Path::new("-") {
        io::stdin().read_to_string(&mut text)
    } else {
        fs::File::open(from).and_then(|mut f| f.read_to_string(&mut text))
    };
    r.map_err(|e| io_at(from, e))?;
    let mut rows = Vec::new();
    for (i, line) in text.lines().enumerate() {
        if line.is_empty() {
            continue;
        }
        match line.split_once('\t') {
            Some((p, a)) if !a.is_empty() => rows.push((p.to_owned(), PathBuf::from(a))),
            _ => {
                return Err(invalid(format!(
                    "{} line {}: expected PATH, a tab, ARCHIVE",
                    from.display(),
                    i + 1
                )));
            }
        }
    }
    Ok(rows)
}

/// The reference (spec/collection.md §4) that names `archive` from a manifest in
/// `dir` (canonical). Resolved through the file system, so `..` and symbolic links in
/// the given path count as what they lead to; the archive's own name is kept, so a
/// link to an archive is referenced as the link.
fn reference(dir: &Path, archive: &Path) -> Result<String> {
    let shown = archive.display();
    let name = archive
        .file_name()
        .ok_or_else(|| invalid(format!("{shown}: not a file name")))?;
    let parent = match archive.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let parent = fs::canonicalize(parent).map_err(|e| io_at(parent, e))?;
    let below = parent.strip_prefix(dir).map_err(|_| {
        invalid(format!(
            "{shown}: not in the manifest's directory or below it; a manifest refers to \
             its archives by relative paths without `..` (spec/collection.md §4)"
        ))
    })?;
    let mut segments = Vec::new();
    for c in below.components() {
        // `strip_prefix` of two canonical paths leaves plain names only; anything else
        // would not be a reference.
        let Component::Normal(s) = c else {
            return Err(invalid(format!("{shown}: cannot be referred to")));
        };
        segments.push(s);
    }
    segments.push(name);
    let mut r = String::new();
    for s in segments {
        let ok = s.to_str().filter(|s| {
            *s != "."
                && *s != ".."
                && !s.is_empty()
                && s.bytes()
                    .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'.' | b'_' | b'~'))
        });
        let Some(s) = ok else {
            return Err(invalid(format!(
                "{shown}: the name {:?} cannot be written in a manifest, which allows only \
                 A-Z a-z 0-9 - . _ ~ in the names of archives and their directories \
                 (spec/collection.md §4); rename it",
                s.to_string_lossy()
            )));
        };
        if !r.is_empty() {
            r.push('/');
        }
        r.push_str(s);
    }
    if r.len() > MAX_REFERENCE_LEN {
        return Err(invalid(format!(
            "{shown}: its path from the manifest is longer than {MAX_REFERENCE_LEN} bytes"
        )));
    }
    Ok(r)
}

/// `corfs collection create`: writes the manifest `out` with a row for each of `args`
/// and of `rows_from`, sizes and root CRCs read from the archives' headers. Fails
/// without writing anything for a row the manifest could not hold, and refuses to
/// replace an existing `out` (as `pack` does). After writing, the manifest is read
/// back and checked against its archives as `check` does; if that fails, `out` is
/// removed.
pub fn create(out: &Path, args: &[String], rows_from: Option<&Path>) -> Result<Checked> {
    let mut given = args
        .iter()
        .map(|a| parse_row(a))
        .collect::<Result<Vec<_>>>()?;
    if let Some(from) = rows_from {
        given.extend(read_rows(from)?);
    }
    if given.is_empty() {
        // Zero rows are a valid manifest, but its case mode would come from nowhere,
        // and an empty collection is not worth a command.
        return Err(invalid(
            "no rows: give PATH=ARCHIVE arguments or --rows-from",
        ));
    }
    let dir = match out.parent() {
        Some(p) if !p.as_os_str().is_empty() => p,
        _ => Path::new("."),
    };
    let dir = fs::canonicalize(dir).map_err(|e| io_at(dir, e))?;
    let mut headers: HashMap<String, (u64, u32, bool)> = HashMap::new();
    // The first archive and its case mode, to name both when another differs.
    let mut first: Option<(PathBuf, bool)> = None;
    let mut rows = Vec::with_capacity(given.len());
    for (path, archive) in given {
        if !path.is_empty() {
            corfs_core::validate_path(path.as_bytes())
                .map_err(|e| invalid(format!("row {path:?}: not a valid archive path: {e}")))?;
        }
        let r = reference(&dir, &archive)?;
        let (size, crc, ci) = match headers.get(&r) {
            Some(&h) => h,
            None => {
                let a = Archive::open_mapped(&archive)?;
                let h = *a
                    .header()
                    .ok_or(Error::Unsupported("not a single archive"))?;
                let v = (h.archive_length, h.root.crc32c, h.case_insensitive);
                headers.insert(r.clone(), v);
                v
            }
        };
        match &first {
            None => first = Some((archive.clone(), ci)),
            Some((a0, ci0)) if *ci0 != ci => {
                let how = |ci| if ci { "with" } else { "without" };
                return Err(invalid(format!(
                    "{} is packed {} --ignore-case and {} {}: a collection's archives must \
                     all be packed one way",
                    a0.display(),
                    how(*ci0),
                    archive.display(),
                    how(ci)
                )));
            }
            Some(_) => {}
        }
        rows.push(Row {
            path,
            archive: r,
            size,
            root_crc32c: crc,
        });
    }
    let case_insensitive = first.is_some_and(|(_, ci)| ci);
    if case_insensitive {
        // A case-insensitive manifest holds its row paths in lower case, as its
        // archives hold theirs (spec/collection.md §6); any spelling may be given.
        for r in &mut rows {
            r.path.make_ascii_lowercase();
        }
    }
    let m = Manifest {
        case_insensitive,
        rows,
    };
    let text = m.to_json();
    // The rules between rows (duplicates, also of paths equal ignoring case) are the
    // parser's; nothing is written unless it accepts the text.
    Manifest::parse(text.as_bytes())
        .map_err(|e| invalid(format!("the rows do not make a valid manifest: {e}")))?;
    let mut f = fs::OpenOptions::new()
        .write(true)
        .create_new(true)
        .open(out)
        .map_err(|e| {
            if e.kind() == io::ErrorKind::AlreadyExists {
                Error::Io(io::Error::new(
                    e.kind(),
                    format!("{}: already exists", out.display()),
                ))
            } else {
                io_at(out, e)
            }
        })?;
    // From here on a failure removes what was written: no half-made manifest is left.
    let written = f
        .write_all(text.as_bytes())
        .and_then(|()| f.sync_all())
        .map_err(|e| io_at(out, e));
    drop(f);
    // Reading the file back as a reader would proves the references resolve to the
    // archives that were read (a mistake in making them would show here).
    match written.and_then(|()| check(out, false)) {
        Ok(c) => Ok(c),
        Err(e) => {
            let _ = fs::remove_file(out);
            Err(e)
        }
    }
}

#[cfg(test)]
mod tests {
    use super::is_manifest;

    /// The same cases as the viewer's `is_manifest` test: both follow spec/collection.md §2.
    #[test]
    fn manifests_are_told_by_name() {
        for yes in [
            "/d/world.corfs.json",
            "m.JSON",
            "https://h/m.corfs.json?sig=1",
            "https://h/m.json#x",
            "/d/a#1.corfs.json",
            "/d/a?b.json",
        ] {
            assert!(is_manifest(yes), "{yes}");
        }
        for no in [
            "/d/a.corfs",
            "https://h/a.corfs?x=.json",
            "https://h/a.corfs#.json",
            "json",
            "/d/.jsonx",
            "/d/a.json#x",
        ] {
            assert!(!is_manifest(no), "{no}");
        }
    }
}
