//! Robustness tests beyond the happy path: foreign inputs, hostile archives, extract
//! safety, writer failure modes, boundary sizes and concurrency.
//!
//! Hostile archives are built with `corfs_core::TableBuilder`/`Header` directly, so
//! they bypass every check of `ArchiveWriter` but still carry correct CRCs.

use corfs::{Archive, ArchiveWriter, Dedup, Error, FormatError, Stat, extract, pack_dir};
use corfs::{Entry, File, WriteOptions};
use corfs_core::{Extent, Header, Kind, Table, TableBuilder, crc32c, entry_key};
use std::collections::BTreeMap;
use std::fs;
use std::io::{self, Read, Seek, SeekFrom};
use std::path::Path;
use std::sync::Arc;
use std::time::{Duration, Instant};

type Model = BTreeMap<String, Vec<u8>>;

fn opts(block_size: usize) -> WriteOptions {
    WriteOptions {
        block_size,
        ..Default::default()
    }
}

fn rand_bytes(seed: u64, len: usize) -> Vec<u8> {
    let mut x = seed.wrapping_mul(0x9E37_79B9_7F4A_7C15) | 1;
    (0..len)
        .map(|_| {
            x ^= x << 13;
            x ^= x >> 7;
            x ^= x << 17;
            x as u8
        })
        .collect()
}

/// Small deterministic PRNG (xorshift) for the stress tests.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

fn write_model(dst: &Path, o: WriteOptions, model: &Model) {
    let mut w = ArchiveWriter::create(dst, o).unwrap();
    // The writer's order is entry-key order (spec §6.2), not plain path order.
    let mut files: Vec<_> = model.iter().collect();
    files.sort_by_key(|(p, _)| entry_key(Kind::File, p.as_bytes()));
    for (p, d) in files {
        w.add(p, &mut d.as_slice()).unwrap();
    }
    w.finish().unwrap();
}

/// Names left in `dir` by the writer's temporary files.
fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains("corfs-tmp"))
        .collect()
}

/// Every name below `dir`, as relative paths (directories end with '/').
fn listing(dir: &Path) -> Vec<String> {
    fn go(dir: &Path, prefix: &str, out: &mut Vec<String>) {
        let mut names: Vec<_> = fs::read_dir(dir).unwrap().map(|e| e.unwrap()).collect();
        names.sort_by_key(|e| e.file_name());
        for e in names {
            let name = format!("{prefix}{}", e.file_name().to_string_lossy());
            if e.file_type().unwrap().is_dir() {
                out.push(format!("{name}/"));
                go(&e.path(), &format!("{name}/"), out);
            } else {
                out.push(name);
            }
        }
    }
    let mut out = Vec::new();
    go(dir, "", &mut out);
    out
}

/// Immediate children of `dir` according to the model: files by name, then
/// directories by name.
fn model_dir(model: &Model, dir: &str) -> Vec<(String, KindLen)> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut files = BTreeMap::new();
    let mut dirs = std::collections::BTreeSet::new();
    for (p, d) in model.range(prefix.clone()..) {
        let Some(rest) = p.strip_prefix(&prefix) else {
            break;
        };
        match rest.split_once('/') {
            Some((name, _)) => {
                dirs.insert(name.to_owned());
            }
            None => {
                files.insert(rest.to_owned(), d.len() as u64);
            }
        }
    }
    files
        .into_iter()
        .map(|(n, len)| (n, (Kind::File, len)))
        .chain(dirs.into_iter().map(|n| (n, (Kind::Dir, 0))))
        .collect()
}

fn read_dir_pairs(a: &Archive, dir: &str) -> Vec<(String, KindLen)> {
    a.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|e| (e.name, kl(e.stat)))
        .collect()
}

/// Every directory of the model, including the root `""`.
fn model_dirs(model: &Model) -> Vec<String> {
    let mut d = std::collections::BTreeSet::from([String::new()]);
    for p in model.keys() {
        for (i, _) in p.match_indices('/') {
            d.insert(p[..i].to_owned());
        }
    }
    d.into_iter().collect()
}

/// Root-table keys (first entry key of every index block) of an archive file.
fn root_keys(bytes: &[u8]) -> Vec<Vec<u8>> {
    let h = Header::parse(bytes).unwrap();
    let r = &bytes[h.root.offset as usize..(h.root.offset + h.root.length) as usize];
    let root = Table::parse(r).unwrap();
    let mut c = root.cursor(0).unwrap();
    let mut keys = Vec::new();
    while let Some((k, _)) = c.next().unwrap() {
        keys.push(k.to_vec());
    }
    keys
}

/// Index block extents of an archive file, in root order.
fn block_extents(bytes: &[u8]) -> Vec<Extent> {
    let h = Header::parse(bytes).unwrap();
    let r = &bytes[h.root.offset as usize..(h.root.offset + h.root.length) as usize];
    let root = Table::parse(r).unwrap();
    (0..root.len()).map(|i| root.extent(i).unwrap()).collect()
}

/// One raw index entry: a key (any bytes) and file data, or `None` for an all-zero
/// extent (a directory entry).
type Raw<'a> = (&'a [u8], Option<&'a [u8]>);

/// A CRC-correct archive whose index holds exactly `blocks`, bypassing every check the
/// writer makes. Keys within a block must be increasing (the only thing `TableBuilder`
/// insists on); `file_count` counts the entries with data.
fn raw_archive(blocks: &[&[Raw]]) -> Vec<u8> {
    let mut out = vec![0u8; 64];
    let mut file_extents = Vec::new();
    for block in blocks {
        let mut exts = Vec::new();
        for (_, data) in *block {
            exts.push(data.map(|data| {
                let e = Extent {
                    offset: out.len() as u64,
                    length: data.len() as u64,
                    crc32c: crc32c(data),
                };
                out.extend_from_slice(data);
                e
            }));
        }
        file_extents.push(exts);
    }
    let mut root = TableBuilder::new();
    let mut count = 0;
    for (block, exts) in blocks.iter().zip(file_extents) {
        let mut t = TableBuilder::new();
        for ((key, _), e) in block.iter().zip(exts) {
            t.push(key, e.unwrap_or_default()).unwrap();
            count += u64::from(e.is_some());
        }
        let bytes = t.finish();
        root.push(
            block[0].0,
            Extent {
                offset: out.len() as u64,
                length: bytes.len() as u64,
                crc32c: crc32c(&bytes),
            },
        )
        .unwrap();
        out.extend_from_slice(&bytes);
    }
    let root = root.finish();
    let root_ext = Extent {
        offset: out.len() as u64,
        length: root.len() as u64,
        crc32c: crc32c(&root),
    };
    out.extend_from_slice(&root);
    let header = Header {
        archive_length: out.len() as u64,
        file_count: count,
        root: root_ext,
        case_insensitive: false,
    };
    out[..64].copy_from_slice(&header.encode());
    out
}

// ---------------------------------------------------------------------------
// 2. Format version and foreign files

#[test]
fn future_version_is_rejected_as_unsupported() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("v.corfs");
    let mut bytes = raw_archive(&[&[(b"\0a", Some(b"x"))]]);
    bytes[8..12].copy_from_slice(&2u32.to_le_bytes());
    // Re-seal the header so that only the version is wrong.
    let crc = crc32c(&bytes[..60]);
    bytes[60..64].copy_from_slice(&crc.to_le_bytes());
    fs::write(&path, &bytes).unwrap();
    match Archive::open_mapped(&path) {
        Err(Error::Format(FormatError::UnsupportedVersion(2))) => {}
        Err(e) => panic!("wrong error: {e:?}"),
        Ok(_) => panic!("version 2 accepted"),
    }
}

/// A ZIP local file header and a PNG signature + IHDR, each padded past 64 bytes so
/// that the magic check (not the length check) is what rejects them.
fn foreign_files() -> Vec<(&'static str, Vec<u8>, FormatError)> {
    let mut zip = b"PK\x03\x04\x14\x00\x00\x00\x00\x00".to_vec();
    zip.extend_from_slice(&[0; 20]);
    zip.extend_from_slice(b"a.txthello");
    zip.resize(100, 0);
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    png.resize(100, 0);
    let valid = raw_archive(&[&[(b"\0a", Some(b"x"))]]);
    vec![
        ("zip", zip, FormatError::BadMagic),
        ("png", png, FormatError::BadMagic),
        ("empty", vec![], FormatError::Truncated),
        ("63 bytes", valid[..63].to_vec(), FormatError::Truncated),
    ]
}

#[test]
fn foreign_files_are_rejected_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let path = tmp.path().join("f");
    for (name, bytes, want) in foreign_files() {
        fs::write(&path, &bytes).unwrap();
        match Archive::open_mapped(&path) {
            Err(Error::Format(e)) => assert_eq!(e, want, "{name}"),
            Err(e) => panic!("{name}: wrong error {e:?}"),
            Ok(_) => panic!("{name}: accepted"),
        }
    }
}

// ---------------------------------------------------------------------------
// 3. Extract safety

/// Whether `dir`'s filesystem folds case (APFS and NTFS do by default).
fn case_insensitive(dir: &Path) -> bool {
    let probe = dir.join("CaseProbe");
    fs::write(&probe, b"").unwrap();
    let folded = dir.join("caseprobe").exists();
    fs::remove_file(&probe).unwrap();
    folded
}

#[test]
fn extract_case_collision_fails_without_overwriting() {
    let tmp = tempfile::tempdir().unwrap();
    if !case_insensitive(tmp.path()) {
        eprintln!("skipped: {} is case-sensitive", tmp.path().display());
        return;
    }
    // File collision ("README" < "Readme" bytewise) and directory collision ("DIR/a" vs "dir/b").
    for (first, second) in [("README", "Readme"), ("DIR/a", "dir/b")] {
        let dst = tmp
            .path()
            .join(format!("{}.corfs", first.replace('/', "_")));
        let model: Model = [
            (first.to_owned(), b"upper".to_vec()),
            (second.to_owned(), b"lower".to_vec()),
        ]
        .into();
        write_model(&dst, WriteOptions::default(), &model);
        let a = Archive::open_mapped(&dst).unwrap();
        a.verify().unwrap(); // valid per spec: paths are case-sensitive
        let out = tmp.path().join(format!("out-{}", first.replace('/', "_")));
        let err = extract(&a, &out).expect_err("case collision must fail");
        let msg = err.to_string();
        // The message names the archive path that could not be written and says why.
        assert!(msg.contains(second), "{msg}");
        assert!(
            matches!(&err, Error::Io(e) if e.kind() == io::ErrorKind::AlreadyExists),
            "{err:?}"
        );
        assert!(msg.contains("map to the same name"), "{msg}");
        // The first file was written intact; the second did not replace it.
        assert_eq!(fs::read(out.join(first)).unwrap(), b"upper", "{msg}");
        assert_eq!(listing(&out).len(), first.split('/').count(), "{msg}");
    }
}

#[test]
fn hostile_index_paths_never_escape_out_dir() {
    let x: Option<&[u8]> = Some(b"pwned");
    let ok: Raw = (b"\0-ok", Some(b"fine"));
    // (name, blocks, whether extract must fail, what verify must say). Unsorted keys
    // break only the global order, which `extract` does not check (spec §7 leaves that
    // to `verify`); every extracted path is still valid, so it is only required not to
    // escape. The same holds for the directory rules of §6.3.
    type Case<'a> = (&'a str, Vec<Vec<Raw<'a>>>, bool, &'a str);
    let cases: Vec<Case> = vec![
        ("parent", vec![vec![ok, (b"../\0evil", x)]], true, "'..'"),
        ("absolute", vec![vec![ok, (b"/\0abs", x)]], true, "empty"),
        (
            "dotdot inside",
            vec![vec![ok, (b"a/../../\0evil", x)]],
            true,
            "'..'",
        ),
        (
            "dotdot middle",
            vec![vec![ok, (b"a/../\0b", x)]],
            true,
            "'..'",
        ),
        (
            "empty component",
            vec![vec![ok, (b"a//\0b", x)]],
            true,
            "trailing '/'",
        ),
        ("dot", vec![vec![ok, (b"a/./\0b", x)]], true, "'.'"),
        ("nul in name", vec![vec![ok, (b"\0a\0b", x)]], true, "NUL"),
        ("empty name", vec![vec![ok, (b"a/\0", x)]], true, "empty"),
        (
            "0xFF inside a name",
            vec![vec![ok, (b"\0a\xffb", x)]],
            true,
            "UTF-8",
        ),
        (
            "no kind byte",
            vec![vec![ok, (b"abc", x)]],
            true,
            "no kind byte",
        ),
        (
            "two kind bytes",
            vec![vec![(b"\0\0abc", x), ok]],
            true,
            "NUL",
        ),
        (
            "kind byte in the wrong place",
            vec![vec![ok, (b"x\0y", x)]],
            true,
            "no kind byte",
        ),
        (
            "kind byte in the parent",
            vec![vec![ok, (b"a\xff/\0b", x)]],
            true,
            "UTF-8",
        ),
        (
            "missing directory entry",
            vec![vec![ok, (b"a/\0f", x)]],
            false,
            "no directory entry",
        ),
        (
            "directory entry with an extent",
            vec![vec![ok, (b"\xffa", x)]],
            false,
            "non-zero extent",
        ),
        (
            "file and directory entry",
            vec![vec![ok, (b"\0a", x), (b"\xffa", None)]],
            true,
            "both a file and a directory",
        ),
        (
            "entries beneath a file",
            vec![vec![ok, (b"\0a", x), (b"a/\0b", x), (b"\xffa", None)]],
            true,
            "both a file and a directory",
        ),
        (
            "duplicate across blocks",
            vec![vec![ok, (b"\0z", x)], vec![(b"\0z", x)]],
            true,
            "strictly increasing",
        ),
        (
            "unsorted across blocks",
            vec![vec![ok, (b"\0z", x)], vec![(b"\0y", x)]],
            false,
            "strictly increasing",
        ),
    ];
    for (name, blocks, must_fail, why) in cases {
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir(&sandbox).unwrap();
        let path = tmp.path().join("h.corfs");
        let blocks: Vec<&[Raw]> = blocks.iter().map(Vec::as_slice).collect();
        fs::write(&path, raw_archive(&blocks)).unwrap();
        let a = Archive::open_mapped(&path).unwrap_or_else(|e| panic!("{name}: open: {e}"));
        let err = a.verify().expect_err(name);
        assert!(matches!(err, Error::Corrupt { .. }), "{name}: {err:?}");
        assert!(err.to_string().contains(why), "{name}: {err}");
        for d in ["", "a", "a/b"] {
            let _ = a.read_dir(d);
            let _ = a.stat(d);
        }

        let out = sandbox.join("out");
        let r = extract(&a, &out);
        if must_fail {
            assert!(r.is_err(), "{name}: extract succeeded");
        }
        // Nothing was created next to (or above) the output directory.
        assert_eq!(listing(&sandbox)[0], "out/", "{name}");
        assert!(
            listing(&sandbox).iter().all(|p| p.starts_with("out/")),
            "{name}: {:?}",
            listing(&sandbox)
        );
        let mut top: Vec<String> = fs::read_dir(tmp.path())
            .unwrap()
            .map(|e| e.unwrap().file_name().into_string().unwrap())
            .collect();
        top.sort();
        assert_eq!(top, ["h.corfs", "sandbox"], "{name}");
        assert!(!Path::new("/abs").exists());
        // Whatever was written inside is only the benign file and the hostile ones'
        // legitimate paths, never data at a rewritten location.
        for p in listing(&out) {
            assert!(
                ["-ok", "a", "a/", "a/f", "y", "z"].contains(&p.as_str()),
                "{name}: {p}"
            );
        }
    }
}

/// The same for a subtree: `entries_in` and `extract_dir` of a directory `a` that has
/// an entry, with hostile keys inside its key range (`a/` + ...). Every one must fail
/// or stay inside the output directory, with paths relative to `a`.
#[test]
fn hostile_subtree_paths_never_escape_out_dir() {
    let x: Option<&[u8]> = Some(b"pwned");
    let ok: Raw = (b"a/\0ok", Some(b"fine"));
    let dir: Raw = (b"\xffa", None);
    let cases: Vec<(&str, Vec<Raw>)> = vec![
        ("parent", vec![ok, (b"a/../\0evil", x), dir]),
        ("deeper parent", vec![ok, (b"a/../../\0evil", x), dir]),
        ("empty component", vec![ok, (b"a//\0b", x), dir]),
        ("dot", vec![ok, (b"a/./\0b", x), dir]),
        ("dotdot name", vec![ok, (b"a/\0..", x), dir]),
        ("dotdot directory", vec![ok, (b"a/\xff..", None), dir]),
        ("nul in name", vec![ok, (b"a/\0b\0c", x), dir]),
        ("no kind byte", vec![ok, (b"a/bc", x), dir]),
        ("not UTF-8", vec![ok, (b"a/\0\xc0\xaf", x), dir]),
        (
            "file and directory",
            vec![(b"a/\0b", x), (b"a/\xffb", None), dir],
        ),
        ("beneath a file", vec![(b"a/\0b", x), (b"a/b/\0c", x), dir]),
    ];
    for (name, mut block) in cases {
        block.sort_by_key(|(k, _)| *k);
        let tmp = tempfile::tempdir().unwrap();
        let sandbox = tmp.path().join("sandbox");
        fs::create_dir(&sandbox).unwrap();
        let path = tmp.path().join("h.corfs");
        fs::write(&path, raw_archive(&[&block])).unwrap();
        let a = Archive::open_mapped(&path).unwrap_or_else(|e| panic!("{name}: open: {e}"));
        assert!(a.verify().is_err(), "{name}");
        let mut n = 0;
        if let Ok(mut e) = a.entries_in("a") {
            while let Ok(Some(entry)) = e.next() {
                let p = match entry {
                    Entry::File { path, .. } | Entry::Dir { path } => path,
                };
                assert!(
                    p.starts_with("a/") && corfs_core::validate_path(p.as_bytes()).is_ok(),
                    "{name}: {p}"
                );
                n += 1;
                assert!(n < 10, "{name}: endless");
            }
        }
        let out = sandbox.join("out");
        assert!(
            corfs::extract_dir(&a, "a", &out).is_err(),
            "{name}: extract_dir succeeded"
        );
        assert!(
            listing(&sandbox).iter().all(|p| p.starts_with("out/")),
            "{name}: {:?}",
            listing(&sandbox)
        );
        assert_eq!(fs::read_dir(tmp.path()).unwrap().count(), 2, "{name}");
        // Only the benign file, under its path relative to `a`, or `b` of the conflicts.
        for p in listing(&out) {
            assert!(["ok", "b", "b/"].contains(&p.as_str()), "{name}: {p}");
        }
    }
}

/// `extract` checks `out_dir` with `symlink_metadata`, so a symlink *as* the output
/// directory is refused (its doc: "no pre-existing symlink can redirect a write"),
/// while symlinks among its parents are followed like any other path component.
#[cfg(unix)]
#[test]
fn extract_and_symlinked_output_paths() {
    use std::os::unix::fs::symlink;
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    write_model(
        &dst,
        WriteOptions::default(),
        &[("d/f".to_owned(), b"data".to_vec())].into(),
    );
    let a = Archive::open_mapped(&dst).unwrap();

    // Output directory that is itself a symlink to an empty directory: refused, untouched.
    let real = tmp.path().join("real");
    fs::create_dir(&real).unwrap();
    let link = tmp.path().join("link");
    symlink(&real, &link).unwrap();
    let err = extract(&a, &link).expect_err("symlinked out_dir");
    assert!(matches!(err, Error::InvalidInput(_)), "{err:?}");
    assert!(err.to_string().contains("symbolic link"), "{err}");
    assert!(listing(&real).is_empty());
    assert!(
        fs::symlink_metadata(&link)
            .unwrap()
            .file_type()
            .is_symlink()
    );

    // A new output directory below a symlinked parent: created in the link's target.
    let parent_real = tmp.path().join("parent-real");
    fs::create_dir(&parent_real).unwrap();
    let parent_link = tmp.path().join("parent-link");
    symlink(&parent_real, &parent_link).unwrap();
    assert_eq!(extract(&a, &parent_link.join("new")).unwrap(), 1);
    assert_eq!(fs::read(parent_real.join("new/d/f")).unwrap(), b"data");

    // An existing empty output directory below a symlinked parent is fine too.
    fs::create_dir(parent_real.join("empty")).unwrap();
    assert_eq!(extract(&a, &parent_link.join("empty")).unwrap(), 1);
    assert_eq!(fs::read(parent_real.join("empty/d/f")).unwrap(), b"data");
}

// ---------------------------------------------------------------------------
// 4. Pack failure modes

/// Runs `f` with `path` set to `mode`, restoring 0o755 afterwards so the tempdir can be
/// removed. Returns `None` (skip) if the process can read through mode 000 (root).
#[cfg(unix)]
fn with_mode<T>(path: &Path, mode: u32, f: impl FnOnce() -> T) -> Option<T> {
    use std::os::unix::fs::PermissionsExt;
    fs::set_permissions(path, fs::Permissions::from_mode(mode)).unwrap();
    let privileged = if path.is_dir() {
        fs::read_dir(path).is_ok() && mode & 0o444 == 0
            || fs::write(path.join(".probe"), b"").is_ok() && mode & 0o222 == 0
    } else {
        fs::read(path).is_ok()
    };
    let _ = fs::remove_file(path.join(".probe"));
    let r = (!privileged).then(f);
    fs::set_permissions(path, fs::Permissions::from_mode(0o755)).unwrap();
    if privileged {
        eprintln!("skipped: running with privileges that ignore file modes");
    }
    r
}

#[cfg(unix)]
#[test]
fn pack_dir_unreadable_source_is_named() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("sub")).unwrap();
    fs::write(src.join("a"), b"a").unwrap();
    fs::write(src.join("secret"), b"s").unwrap();
    fs::write(src.join("sub/x"), b"x").unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    for (victim, name) in [(src.join("secret"), "secret"), (src.join("sub"), "sub")] {
        let dst = out.join("x.corfs");
        let Some(r) = with_mode(&victim, 0o000, || {
            pack_dir(&src, &dst, WriteOptions::default())
        }) else {
            return;
        };
        let err = r.expect_err("unreadable source must fail");
        assert!(matches!(err, Error::Io(_)), "{err:?}");
        assert!(!dst.exists());
        assert!(leftovers(&out).is_empty());
        assert!(
            err.to_string().contains(name),
            "error does not name {name}: {err}"
        );
    }
}

/// A `Read` over a real file that changes the file after its first chunk, the way a
/// file being written by another process grows or shrinks while it is packed.
type Change = Box<dyn FnOnce(&Path)>;

struct Changing {
    file: fs::File,
    path: std::path::PathBuf,
    change: Option<Change>,
    seen: Vec<u8>,
}

impl Read for Changing {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Small chunks, so the change happens while most of the file is still unread.
        let n = buf.len().min(4096);
        let n = self.file.read(&mut buf[..n])?;
        self.seen.extend_from_slice(&buf[..n]);
        if let Some(change) = self.change.take() {
            change(&self.path);
        }
        Ok(n)
    }
}

#[test]
fn source_changing_while_packed_stays_self_consistent() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let original = rand_bytes(5, 100_000);
    let grow: Change = Box::new(|p: &Path| {
        let mut f = fs::OpenOptions::new().append(true).open(p).unwrap();
        io::Write::write_all(&mut f, &rand_bytes(6, 50_000)).unwrap();
    });
    let shrink: Change = Box::new(|p: &Path| {
        fs::OpenOptions::new()
            .write(true)
            .open(p)
            .unwrap()
            .set_len(10_000)
            .unwrap();
    });
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    let mut got = Model::new();
    for (name, change) in [("grow", grow), ("shrink", shrink)] {
        let path = tmp.path().join(name);
        fs::write(&path, &original).unwrap();
        let mut r = Changing {
            file: fs::File::open(&path).unwrap(),
            path,
            change: Some(change),
            seen: Vec::new(),
        };
        w.add(name, &mut r).unwrap();
        got.insert(name.to_owned(), r.seen);
    }
    w.finish().unwrap();
    assert_eq!(got["grow"].len(), 150_000);
    assert_eq!(got["shrink"].len(), 10_000);
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    for (p, d) in &got {
        // Recorded length and CRC are those of the bytes actually read.
        assert_eq!(a.get(p).unwrap().as_deref(), Some(d.as_slice()), "{p}");
        assert_eq!(
            a.stat(p).unwrap().map(kl),
            Some((Kind::File, d.len() as u64))
        );
    }
}

/// Returns `Interrupted` on every third call and otherwise 1–7 bytes.
struct Stuttering<'a> {
    data: &'a [u8],
    calls: u64,
}

impl Read for Stuttering<'_> {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        self.calls += 1;
        if self.calls % 3 == 0 {
            return Err(io::ErrorKind::Interrupted.into());
        }
        let n = self
            .data
            .len()
            .min(buf.len())
            .min(1 + (self.calls % 7) as usize);
        buf[..n].copy_from_slice(&self.data[..n]);
        self.data = &self.data[n..];
        Ok(n)
    }
}

#[test]
fn interrupted_and_short_reads_are_handled() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let model: Model = [
        ("a".to_owned(), rand_bytes(1, 20_000)),
        ("b".to_owned(), rand_bytes(1, 20_000)), // a duplicate: exercises the dedup compare
        ("c".to_owned(), rand_bytes(2, 333)),
        ("d".to_owned(), vec![]),
    ]
    .into();
    let o = WriteOptions {
        dedup: Dedup::Archive,
        ..Default::default()
    };
    let mut w = ArchiveWriter::create(&dst, o).unwrap();
    for (p, d) in &model {
        w.add(p, &mut Stuttering { data: d, calls: 0 }).unwrap();
    }
    let stats = w.finish().unwrap();
    assert_eq!(stats.deduped_files, 1);
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    for (p, d) in &model {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(d.as_slice()), "{p}");
    }
}

#[test]
fn dst_in_missing_directory_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("f"), b"x").unwrap();
    let dst = tmp.path().join("no/such/dir/x.corfs");
    assert!(matches!(
        ArchiveWriter::create(&dst, WriteOptions::default()),
        Err(Error::Io(_))
    ));
    assert!(matches!(
        pack_dir(&src, &dst, WriteOptions::default()),
        Err(Error::Io(_))
    ));
    assert!(!tmp.path().join("no").exists());
    assert!(leftovers(tmp.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn dst_in_read_only_directory_fails_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("f"), b"x").unwrap();
    let ro = tmp.path().join("ro");
    fs::create_dir(&ro).unwrap();
    let dst = ro.join("x.corfs");
    let r = with_mode(&ro, 0o555, || {
        let w = ArchiveWriter::create(&dst, WriteOptions::default());
        let p = pack_dir(&src, &dst, WriteOptions::default());
        (w.is_err(), p)
    });
    let Some((writer_failed, packed)) = r else {
        return;
    };
    assert!(writer_failed);
    let err = packed.expect_err("read-only destination directory");
    assert!(
        matches!(&err, Error::Io(e) if e.kind() == io::ErrorKind::PermissionDenied),
        "{err:?}"
    );
    assert!(listing(&ro).is_empty());
}

#[test]
fn dropping_writer_midway_leaves_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, opts(64)).unwrap();
    // Enough to close many blocks into the index spool and write real data.
    for i in 0..5000u32 {
        w.add(
            &format!("d{:02}/f{i:05}", i / 400),
            &mut &rand_bytes(i.into(), 100)[..],
        )
        .unwrap();
    }
    assert!(
        !leftovers(tmp.path()).is_empty(),
        "temp files exist while writing"
    );
    drop(w);
    assert!(leftovers(tmp.path()).is_empty());
    assert!(!dst.exists());
    assert_eq!(listing(tmp.path()), Vec::<String>::new());
}

#[test]
fn racing_writers_never_clobber() {
    let tmp = tempfile::tempdir().unwrap();
    let models: Vec<Model> = (0..2u64)
        .map(|w| {
            (0..200u64)
                .map(|i| (format!("f{i:03}"), rand_bytes(w * 1000 + i, 300)))
                .collect()
        })
        .collect();
    for round in 0..20 {
        let dst = tmp.path().join(format!("r{round}.corfs"));
        // Both writers pass the early "dst exists" check before either publishes.
        let writers: Vec<ArchiveWriter> = models
            .iter()
            .map(|m| {
                let mut w = ArchiveWriter::create(&dst, opts(512)).unwrap();
                for (p, d) in m {
                    w.add(p, &mut d.as_slice()).unwrap();
                }
                w
            })
            .collect();
        let barrier = std::sync::Barrier::new(2);
        let results: Vec<corfs::Result<corfs::Stats>> = std::thread::scope(|s| {
            let hs: Vec<_> = writers
                .into_iter()
                .map(|w| {
                    let barrier = &barrier;
                    s.spawn(move || {
                        barrier.wait();
                        w.finish()
                    })
                })
                .collect();
            hs.into_iter().map(|h| h.join().unwrap()).collect()
        });
        let winners: Vec<usize> = (0..2).filter(|&i| results[i].is_ok()).collect();
        assert_eq!(winners.len(), 1, "round {round}: {results:?}");
        let loser = &results[1 - winners[0]];
        assert!(
            matches!(loser, Err(Error::Io(e)) if e.kind() == io::ErrorKind::AlreadyExists),
            "{loser:?}"
        );
        let a = Archive::open_mapped(&dst).unwrap();
        a.verify().unwrap();
        let mut e = a.entries().unwrap();
        let mut got = Model::new();
        while let Some(entry) = e.next().unwrap() {
            if let Entry::File { path, data, .. } = entry {
                got.insert(path.to_owned(), data.to_vec());
            }
        }
        assert_eq!(got, models[winners[0]], "round {round}");
        assert!(leftovers(tmp.path()).is_empty());
    }
}

// ---------------------------------------------------------------------------
// 5. Boundary sizes

/// Cheap deterministic content: byte `i` of the big file. Mixing in `i >> 32` makes
/// bytes on either side of the 4 GiB boundary differ from a 32-bit wraparound.
fn pattern(i: u64) -> u8 {
    (i % 251) as u8 ^ (i >> 32) as u8
}

struct Pattern {
    pos: u64,
    len: u64,
}

impl Read for Pattern {
    fn read(&mut self, buf: &mut [u8]) -> io::Result<usize> {
        // Never cross a 4 GiB boundary in one call, so `pos >> 32` is constant here;
        // this keeps the per-byte work cheap enough for a debug build.
        let to_boundary = (((self.pos >> 32) + 1) << 32) - self.pos;
        let n = (self.len - self.pos).min(buf.len() as u64).min(to_boundary) as usize;
        let hi = (self.pos >> 32) as u8;
        let mut k = (self.pos % 251) as u8;
        for b in &mut buf[..n] {
            *b = k ^ hi;
            k = if k == 250 { 0 } else { k + 1 };
        }
        self.pos += n as u64;
        Ok(n)
    }
}

/// Writes ~4 GiB to the temp directory for a few seconds:
/// `cargo test -p corfs --test robustness --release -- --ignored over_4gib`
#[test]
#[ignore = "writes ~4 GiB to disk; run with --ignored"]
fn over_4gib_file_uses_64_bit_offsets() {
    const BIG: u64 = (4 << 30) + 5;
    let t0 = Instant::now();
    // Declared first so it is dropped (and the 4 GiB deleted) last, even on panic.
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("big.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add("a/big", &mut Pattern { pos: 0, len: BIG }).unwrap();
    w.add("b/small", &mut &b"after the big one"[..]).unwrap();
    let stats = w.finish().unwrap();
    let t_write = t0.elapsed();
    assert_eq!(stats.data_bytes, BIG + 17);

    let a = Archive::open_mapped(&dst).unwrap();
    assert_eq!(
        a.get("b/small").unwrap().as_deref(),
        Some(&b"after the big one"[..])
    );
    let mut e = a.entries().unwrap();
    let mut offsets = Vec::new();
    while let Some(entry) = e.next().unwrap() {
        if let Entry::File { extent, .. } = entry {
            offsets.push(extent.offset);
        }
    }
    assert!(offsets[1] > u64::from(u32::MAX), "{offsets:?}");
    assert_eq!(a.stat("a/big").unwrap().map(kl), Some((Kind::File, BIG)));
    let mut f = a.open_file("a/big").unwrap().unwrap();
    assert_eq!(f.len(), BIG);
    for at in [
        0,
        1,
        (1 << 32) - 64 - 2,
        (1 << 32) - 1,
        1 << 32,
        (1 << 32) + 1,
        BIG - 2,
    ] {
        let mut buf = [0u8; 2];
        f.seek(SeekFrom::Start(at)).unwrap();
        f.read_exact(&mut buf).unwrap();
        assert_eq!(buf, [pattern(at), pattern(at + 1)], "at {at}");
    }
    f.seek(SeekFrom::End(-1)).unwrap();
    let mut last = [0u8; 1];
    f.read_exact(&mut last).unwrap();
    assert_eq!(last[0], pattern(BIG - 1));
    assert_eq!(f.read(&mut last).unwrap(), 0);
    let t_verify = Instant::now();
    a.verify().unwrap();
    eprintln!(
        "over_4gib: write {:.1?}, verify {:.1?}, total {:.1?}",
        t_write,
        t_verify.elapsed(),
        t0.elapsed()
    );
}

#[test]
fn path_of_4095_bytes_end_to_end_and_4096_rejected() {
    // Components of 200 bytes stay under common NAME_MAX limits (255).
    let mut parent = String::from("top");
    while parent.len() + 201 < 4095 - 50 {
        parent.push('/');
        parent.push_str(&"c".repeat(200));
    }
    let name = "f".repeat(4095 - parent.len() - 1);
    let long = format!("{parent}/{name}");
    assert_eq!(long.len(), 4095);
    let sibling = format!("{parent}/a");

    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add(&sibling, &mut &b"short"[..]).unwrap();
    w.add(&long, &mut &b"long"[..]).unwrap();
    let too_long = format!("{long}g");
    assert!(matches!(
        w.add(&too_long, &mut &b"x"[..]),
        Err(Error::Format(FormatError::InvalidPath(_)))
    ));
    w.finish().unwrap();

    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    assert_eq!(a.get(&long).unwrap().as_deref(), Some(&b"long"[..]));
    assert_eq!(a.get(&too_long).unwrap(), None);
    assert_eq!(a.stat(&long).unwrap().map(kl), Some((Kind::File, 4)));
    assert_eq!(a.stat(&parent).unwrap(), Some(Stat::Dir));
    assert_eq!(
        read_dir_pairs(&a, &parent),
        [
            ("a".to_owned(), (Kind::File, 5)),
            (name.clone(), (Kind::File, 4))
        ]
    );
    // The OS path limit (1024 on macOS, 4096 on Linux, 260 on Windows) may refuse
    // the extracted path; that must be an ordinary error, not a panic.
    let out = tmp.path().join("out");
    match extract(&a, &out) {
        Ok(n) => {
            assert_eq!(n, 2);
            assert_eq!(fs::read(out.join(&long)).unwrap(), b"long");
        }
        Err(e) => assert!(matches!(e, Error::Io(_)), "{e:?}"),
    }
}

/// Directories of 15, 16 and 17 files (around the 16-entry restart interval), each
/// exactly one index block with block boundaries on both sides of the directory.
#[test]
fn directories_on_exact_block_boundaries() {
    for n in [15usize, 16, 17] {
        let d_keys: Vec<String> = (0..n).map(|i| format!("d/f{i:02}")).collect();
        // The block closes on the first push that reaches `block_size`, so this size
        // closes it exactly after the directory's last entry (extents are fixed-size).
        let mut t = TableBuilder::new();
        for k in &d_keys {
            t.push(&entry_key(Kind::File, k.as_bytes()), Extent::default())
                .unwrap();
        }
        let block_size = t.encoded_len();
        // A single preceding entry long enough to fill a block on its own.
        let pre = format!("a/{}", "p".repeat(block_size));
        let mut model = Model::new();
        model.insert(pre.clone(), b"pre".to_vec());
        for (i, k) in d_keys.iter().enumerate() {
            model.insert(k.clone(), vec![b'x'; i]);
        }
        model.insert("e/y".into(), b"post".to_vec());
        model.insert("e/z".into(), b"post2".to_vec());

        for bs in [block_size, 1] {
            let tmp = tempfile::tempdir().unwrap();
            let dst = tmp.path().join("x.corfs");
            write_model(&dst, opts(bs), &model);
            let bytes = fs::read(&dst).unwrap();
            let keys = root_keys(&bytes);
            if bs == block_size {
                // The directory entries `a`, `d`, `e` follow in the last block.
                assert_eq!(
                    keys,
                    [
                        entry_key(Kind::File, pre.as_bytes()),
                        b"d/\0f00".to_vec(),
                        b"e/\0y".to_vec()
                    ],
                    "n={n}: block boundaries not on the directory"
                );
            } else {
                assert_eq!(keys.len(), model.len() + 3);
            }
            let a = Archive::open_mapped(&dst).unwrap();
            a.verify().unwrap();
            for d in model_dirs(&model) {
                assert_eq!(read_dir_pairs(&a, &d), model_dir(&model, &d), "n={n} {d:?}");
                assert_eq!(a.stat(&d).unwrap(), Some(Stat::Dir), "n={n} {d}");
            }
            for (p, data) in &model {
                assert_eq!(
                    a.get(p).unwrap().as_deref(),
                    Some(data.as_slice()),
                    "n={n} {p}"
                );
            }
            for miss in [
                "d/f",
                format!("d/f{n:02}").as_str(),
                "d0",
                "c",
                "e/y/z",
                "a/p",
            ] {
                assert_eq!(a.stat(miss).unwrap(), None, "n={n} {miss}");
            }
        }
    }
}

/// The writer's documented maximum `block_size` (16 MiB minus the largest single entry)
/// produces blocks the reader accepts; one byte more is refused up front.
#[test]
fn largest_block_size_is_readable_and_one_more_is_rejected() {
    const MAX_BS: usize = (16 << 20) - (20 + 4 + 4 + 4096);
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    match ArchiveWriter::create(&dst, opts(MAX_BS + 1)) {
        Err(Error::InvalidInput(m)) => assert!(m.contains(&MAX_BS.to_string()), "{m}"),
        Err(e) => panic!("{e:?}"),
        Ok(_) => panic!("block size over the maximum accepted"),
    }
    assert!(leftovers(tmp.path()).is_empty());

    // 4095-byte paths (4096-byte keys) that differ in their first bytes defeat front
    // coding, so the first block grows right up to the limit.
    let key = |i: u32| format!("{i:05}{}", "x".repeat(4090));
    let n = 4200;
    let mut w = ArchiveWriter::create(&dst, opts(MAX_BS)).unwrap();
    for i in 0..n {
        w.add(&key(i), &mut &i.to_le_bytes()[..]).unwrap();
    }
    w.finish().unwrap();
    let bytes = fs::read(&dst).unwrap();
    let blocks = block_extents(&bytes);
    assert_eq!(blocks.len(), 2);
    assert!(
        blocks[0].length >= MAX_BS as u64 && blocks[0].length <= 16 << 20,
        "{}",
        blocks[0].length
    );
    drop(bytes);
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    for i in [0, 1, 4000, n - 1] {
        assert_eq!(
            a.get(&key(i)).unwrap().as_deref(),
            Some(&i.to_le_bytes()[..])
        );
    }
}

// ---------------------------------------------------------------------------
// 6. Concurrency

fn concurrency_model() -> Model {
    let mut m = Model::new();
    for i in 0..2000u32 {
        let p = match i % 4 {
            0 => format!("top{i:04}"),
            1 => format!("d{}/f{i:04}", i % 9),
            _ => format!("d{}/s{}/f{i:04}", i % 9, i % 5),
        };
        m.insert(p, rand_bytes(u64::from(i), (i % 300) as usize));
    }
    m
}

#[test]
fn mixed_concurrent_reads_match_model() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let model = concurrency_model();
    write_model(&dst, opts(512), &model);
    let a = Archive::open_mapped(&dst).unwrap();
    let keys: Vec<&String> = model.keys().collect();
    let dirs: Vec<(String, Vec<(String, KindLen)>)> = model_dirs(&model)
        .into_iter()
        .map(|d| {
            let want = model_dir(&model, &d);
            (d, want)
        })
        .collect();
    let deadline = Instant::now() + Duration::from_millis(1500);
    let ops: u64 = std::thread::scope(|s| {
        let hs: Vec<_> = (0..8u64)
            .map(|t| {
                let (a, keys, dirs, model) = (a.clone(), &keys, &dirs, &model);
                s.spawn(move || {
                    let mut rng = Rng(t * 7919 + 1);
                    let mut ops = 0u64;
                    while Instant::now() < deadline {
                        let k = keys[rng.below(keys.len())];
                        let d = &model[k];
                        match rng.below(5) {
                            0 => assert_eq!(a.get(k).unwrap().as_deref(), Some(d.as_slice())),
                            1 => assert_eq!(
                                a.stat(k).unwrap().map(kl),
                                Some((Kind::File, d.len() as u64))
                            ),
                            2 => {
                                let (dir, want) = &dirs[rng.below(dirs.len())];
                                assert_eq!(&read_dir_pairs(&a, dir), want, "{dir}");
                                assert_eq!(a.stat(dir).unwrap(), Some(Stat::Dir));
                            }
                            3 => {
                                let mut f = a.open_file(k).unwrap().unwrap();
                                let at = rng.below(d.len() + 1);
                                f.seek(SeekFrom::Start(at as u64)).unwrap();
                                let mut buf = Vec::new();
                                f.read_to_end(&mut buf).unwrap();
                                assert_eq!(buf, d[at..], "{k}@{at}");
                            }
                            _ => {
                                let miss = format!("{k}x");
                                assert_eq!(a.get(&miss).unwrap(), None);
                                assert_eq!(a.stat(&miss).unwrap(), None);
                            }
                        }
                        ops += 1;
                    }
                    ops
                })
            })
            .collect();
        hs.into_iter().map(|h| h.join().unwrap()).sum()
    });
    assert!(ops > 1000, "only {ops} operations");
}

#[test]
fn clones_dropped_across_threads_and_files_outlive_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let model = Arc::new(concurrency_model());
    write_model(&dst, opts(512), &model);
    let a = Archive::open_mapped(&dst).unwrap();
    let handles: Vec<_> = (0..8u64)
        .map(|t| {
            // Each clone is made here and dropped on its worker thread mid-way.
            let (a, model) = (a.clone(), Arc::clone(&model));
            std::thread::spawn(move || {
                let keys: Vec<&String> = model.keys().collect();
                let mut rng = Rng(t + 11);
                let mut kept: Vec<(String, File)> = Vec::new();
                let mut a = Some(a);
                for i in 0..3000 {
                    let k = keys[rng.below(keys.len())];
                    if let Some(ar) = &a {
                        assert_eq!(ar.get(k).unwrap().as_deref(), Some(model[k].as_slice()));
                        if i % 100 == 0 {
                            kept.push((k.clone(), ar.open_file(k).unwrap().unwrap()));
                        }
                        // Drop this thread's Archive at a different point per thread.
                        if i == 500 + 300 * t as usize {
                            a = None;
                        }
                    }
                    for (p, f) in kept.iter_mut().take(3) {
                        f.seek(SeekFrom::Start(0)).unwrap();
                        let mut buf = Vec::new();
                        f.read_to_end(&mut buf).unwrap();
                        assert_eq!(&buf, &model[p.as_str()]);
                    }
                }
                kept
            })
        })
        .collect();
    // The original goes away while the workers are still reading.
    drop(a);
    let files: Vec<(String, File)> = handles
        .into_iter()
        .flat_map(|h| h.join().unwrap())
        .collect();
    assert!(!files.is_empty());
    // Every Archive value is gone now; the files keep the mapping alive.
    for (p, mut f) in files {
        let d = &model[p.as_str()];
        assert_eq!(f.as_bytes(), Some(d.as_slice()));
        f.seek(SeekFrom::End(0)).unwrap();
        assert_eq!(f.read(&mut [0u8; 4]).unwrap(), 0);
        f.seek(SeekFrom::Start(0)).unwrap();
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(&buf, d);
    }
}

/// Kind and length, the part of a `Stat` a model of the tree knows.
type KindLen = (Kind, u64);

fn kl(s: Stat) -> KindLen {
    (s.kind(), s.len())
}
