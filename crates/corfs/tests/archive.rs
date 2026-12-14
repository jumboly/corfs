use corfs::Entry;
use corfs::{Archive, ArchiveWriter, Dedup, Error, Stat, WriteOptions, extract, pack_dir};
use corfs_core::{Kind, entry_key};
use std::collections::{BTreeMap, BTreeSet};
use std::fs;
use std::io::{Read, Seek, SeekFrom};
use std::path::Path;

type Model = BTreeMap<String, Vec<u8>>;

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

fn write_tree(root: &Path, model: &Model) {
    for (p, data) in model {
        let path = root.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, data).unwrap();
    }
}

/// Reads a directory tree back into a model (regular files only).
fn read_tree(root: &Path) -> Model {
    read_tree_and_dirs(root).0
}

/// Files and every directory (empty or not) below `root`.
fn read_tree_and_dirs(root: &Path) -> (Model, BTreeSet<String>) {
    fn go(dir: &Path, prefix: &str, out: &mut Model, dirs: &mut BTreeSet<String>) {
        for e in fs::read_dir(dir).unwrap() {
            let e = e.unwrap();
            let name = e.file_name().into_string().unwrap();
            let p = format!("{prefix}{name}");
            if e.file_type().unwrap().is_dir() {
                dirs.insert(p.clone());
                go(&e.path(), &format!("{p}/"), out, dirs);
            } else {
                out.insert(p, fs::read(e.path()).unwrap());
            }
        }
    }
    let mut m = Model::new();
    let mut d = BTreeSet::new();
    go(root, "", &mut m, &mut d);
    (m, d)
}

/// The model's files in the writer's order (by entry key, spec §6.2).
fn in_key_order(model: &Model) -> Vec<(&String, &Vec<u8>)> {
    let mut v: Vec<_> = model.iter().collect();
    v.sort_by_key(|(p, _)| entry_key(Kind::File, p.as_bytes(), false));
    v
}

fn write_model(dst: &Path, o: WriteOptions, model: &Model) {
    let mut w = ArchiveWriter::create(dst, o).unwrap();
    for (p, d) in in_key_order(model) {
        w.add(p, &mut d.as_slice()).unwrap();
    }
    w.finish().unwrap();
}

/// Every directory implied by the model's paths (the root excluded).
fn model_dirs(model: &Model) -> BTreeSet<String> {
    let mut d = BTreeSet::new();
    for p in model.keys() {
        for (i, _) in p.match_indices('/') {
            d.insert(p[..i].to_owned());
        }
    }
    d
}

fn sample_model() -> Model {
    let mut m = Model::new();
    m.insert("empty".into(), vec![]);
    m.insert("one".into(), vec![42]);
    m.insert("big.bin".into(), rand_bytes(1, 3 << 20));
    m.insert(
        "日本語/ファイル.txt".into(),
        "こんにちは".as_bytes().to_vec(),
    );
    m.insert("日本語/空".into(), vec![]);
    m.insert("deep/a/b/c/d/e/f/g/h/leaf".into(), b"leaf".to_vec());
    m.insert("deep/a/side".into(), b"side".to_vec());
    for p in ["a", "a.txt", "a0", "ab/x", "ab/x.y", "a-b/c"] {
        m.insert(p.into(), p.as_bytes().to_vec());
    }
    for i in 0..5200u32 {
        m.insert(
            format!("many/{:02}/f{i:05}", i % 37),
            rand_bytes(u64::from(i) + 10, (i % 50) as usize),
        );
    }
    m
}

/// Immediate children of `dir` according to the model (plus `extra_dirs`, which may be
/// empty): files by name, then directories by name.
fn model_dir_with(model: &Model, extra_dirs: &[&str], dir: &str) -> Vec<(String, (Kind, u64))> {
    let prefix = if dir.is_empty() {
        String::new()
    } else {
        format!("{dir}/")
    };
    let mut files = BTreeMap::new();
    let mut dirs = BTreeSet::new();
    for p in model
        .keys()
        .map(String::as_str)
        .chain(extra_dirs.iter().copied())
    {
        let Some(rest) = p.strip_prefix(&prefix) else {
            continue;
        };
        match rest.split_once('/') {
            Some((name, _)) => {
                dirs.insert(name.to_owned());
            }
            None if model.contains_key(p) => {
                files.insert(rest.to_owned(), model[p].len() as u64);
            }
            None => {
                dirs.insert(rest.to_owned());
            }
        }
    }
    files
        .into_iter()
        .map(|(n, len)| (n, (Kind::File, len)))
        .chain(dirs.into_iter().map(|n| (n, (Kind::Dir, 0))))
        .collect()
}

fn opts(block_size: usize) -> WriteOptions {
    WriteOptions {
        block_size,
        ..Default::default()
    }
}

fn leftovers(dir: &Path) -> Vec<String> {
    fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains("corfs-tmp"))
        .collect()
}

fn check_archive(a: &Archive, model: &Model) {
    a.verify().unwrap();
    assert_eq!(a.file_count().unwrap(), model.len() as u64);
    for (p, data) in model {
        assert_eq!(a.get(p).unwrap().as_deref(), Some(data.as_slice()), "{p}");
        let mut f = a.open_file(p).unwrap().unwrap();
        assert_eq!(f.len(), data.len() as u64);
        assert_eq!(f.as_bytes(), Some(data.as_slice()));
        let mut buf = Vec::new();
        f.read_to_end(&mut buf).unwrap();
        assert_eq!(&buf, data);
        assert_eq!(
            a.stat(p).unwrap().map(|s| (s.kind(), s.len())),
            Some((Kind::File, data.len() as u64))
        );
    }
    let mut e = a.entries().unwrap();
    let mut seen = Vec::new();
    let mut dirs = BTreeSet::new();
    while let Some(entry) = e.next().unwrap() {
        match entry {
            Entry::File { path, data, extent } => {
                assert_eq!(model.get(path).map(Vec::as_slice), Some(data), "{path}");
                assert_eq!(extent.length, data.len() as u64);
                seen.push(path.to_owned());
            }
            Entry::Dir { path } => {
                assert_eq!(a.stat(path).unwrap(), Some(Stat::Dir), "{path}");
                dirs.insert(path.to_owned());
            }
        }
    }
    let want: Vec<String> = in_key_order(model)
        .into_iter()
        .map(|(p, _)| p.clone())
        .collect();
    assert_eq!(seen, want);
    // Every implied directory has its entry; any extra ones are empty directories.
    assert!(dirs.is_superset(&model_dirs(model)), "{dirs:?}");
}

fn check_dirs(a: &Archive, model: &Model, empty: &[&str], dirs: &[&str]) {
    for d in dirs {
        let got: Vec<(String, (Kind, u64))> = a
            .read_dir(d)
            .unwrap()
            .into_iter()
            .map(|e| (e.name, (e.stat.kind(), e.stat.len())))
            .collect();
        assert_eq!(got, model_dir_with(model, empty, d), "read_dir {d:?}");
        assert_eq!(a.stat(d).unwrap(), Some(Stat::Dir), "{d}");
    }
}

#[test]
fn round_trip() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let model = sample_model();
    write_tree(&src, &model);
    // Empty directories, nested ones and one beside files are kept.
    let empty = ["void", "nest/ed/empty", "deep/a/b/void", "日本語/空き"];
    for d in empty {
        fs::create_dir_all(src.join(d)).unwrap();
    }
    let dst = tmp.path().join("out.corfs");
    let stats = pack_dir(&src, &dst, opts(512)).unwrap();
    assert_eq!(stats.files, model.len() as u64);
    let (_, src_dirs) = read_tree_and_dirs(&src);
    assert_eq!(stats.dirs, src_dirs.len() as u64);
    assert_eq!(
        stats.data_bytes,
        model.values().map(|d| d.len() as u64).sum::<u64>()
    );
    assert_eq!(stats.archive_bytes, fs::metadata(&dst).unwrap().len());
    assert!(leftovers(tmp.path()).is_empty());

    let a = Archive::open_mapped(&dst).unwrap();
    assert!(
        a.block_count().unwrap() > 100,
        "{} blocks",
        a.block_count().unwrap()
    );
    // `pack_dir` reserved room for the root after the header, the root went there,
    // and file data starts after the reservation, which is zeros up to there.
    let root = a.header().unwrap().root;
    assert_eq!(root.offset, 64);
    let data_start = first_data(&a);
    assert!(data_start > 64 + root.length, "{data_start}");
    let bytes = fs::read(&dst).unwrap();
    assert!(
        bytes[(64 + root.length) as usize..data_start as usize]
            .iter()
            .all(|&b| b == 0)
    );
    check_archive(&a, &model);
    check_dirs(
        &a,
        &model,
        &empty,
        &[
            "",
            "many",
            "many/07",
            "deep",
            "deep/a",
            "deep/a/b/c/d/e/f/g/h",
            "日本語",
            "ab",
        ],
    );
    for d in ["", "deep/a/b", "nest", "nest/ed", "日本語"] {
        assert_eq!(
            read_dir_pairs(&a, d),
            model_dir_with(&model, &empty, d),
            "{d:?}"
        );
    }
    for d in empty {
        assert_eq!(a.stat(d).unwrap(), Some(Stat::Dir), "{d}");
        assert!(a.read_dir(d).unwrap().is_empty(), "{d}");
    }
    for missing in ["nope", "many/07/zzz", "a/b", "ab/x/y", "dee", "many/0"] {
        assert_eq!(a.get(missing).unwrap(), None, "{missing}");
        assert_eq!(a.stat(missing).unwrap(), None, "{missing}");
        assert!(a.open_file(missing).unwrap().is_none());
    }
    assert!(a.read_dir("nope").unwrap().is_empty());
    assert!(a.read_dir("a").unwrap().is_empty()); // a file, not a directory
    // The name to resume after must not be empty (spec §6.5); `""` would otherwise mean
    // "before every name" here and "after every name" in a case-insensitive archive.
    for k in [Kind::File, Kind::Dir] {
        let r = a.list("", None, Some(("", k)), |_, _| {
            std::ops::ControlFlow::<()>::Continue(())
        });
        assert!(
            matches!(r, Err(Error::Format(corfs::FormatError::InvalidPath(_)))),
            "{r:?}"
        );
    }

    // Read + Seek on the large file.
    let big = &model["big.bin"];
    let mut f = a.open_file("big.bin").unwrap().unwrap();
    let mut buf = [0u8; 100];
    f.seek(SeekFrom::Start(1_000_000)).unwrap();
    f.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..], &big[1_000_000..1_000_100]);
    f.seek(SeekFrom::Current(-50)).unwrap();
    f.read_exact(&mut buf).unwrap();
    assert_eq!(&buf[..], &big[1_000_050..1_000_150]);
    assert_eq!(f.seek(SeekFrom::End(-10)).unwrap(), big.len() as u64 - 10);
    assert_eq!(f.read(&mut buf).unwrap(), 10);
    assert_eq!(f.read(&mut buf).unwrap(), 0);
    assert!(f.seek(SeekFrom::Current(-(big.len() as i64) - 1)).is_err());
    f.seek(SeekFrom::End(5)).unwrap();
    assert_eq!(f.read(&mut buf).unwrap(), 0);

    let out = tmp.path().join("extracted");
    assert_eq!(extract(&a, &out).unwrap(), model.len() as u64);
    assert_eq!(read_tree_and_dirs(&out), (model, src_dirs));
}

/// Where file data starts: the lowest offset of any file.
fn first_data(a: &Archive) -> u64 {
    let mut e = a.entries().unwrap();
    let mut start = u64::MAX;
    while let Some(entry) = e.next().unwrap() {
        if let Entry::File { extent, .. } = entry {
            start = start.min(extent.offset);
        }
    }
    start
}

fn read_dir_pairs(a: &Archive, dir: &str) -> Vec<(String, (Kind, u64))> {
    a.read_dir(dir)
        .unwrap()
        .into_iter()
        .map(|e| (e.name, (e.stat.kind(), e.stat.len())))
        .collect()
}

#[test]
fn every_block_boundary_is_found() {
    // A tiny block size closes a block after every entry or two, so every lookup crosses one.
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut model = Model::new();
    for i in 0..300u32 {
        model.insert(format!("d{}/f{i:04}", i % 7), i.to_le_bytes().to_vec());
    }
    write_model(&dst, opts(1), &model);
    let a = Archive::open_mapped(&dst).unwrap();
    // Plus one block per directory entry d0..d6.
    assert_eq!(a.block_count().unwrap(), model.len() + 7);
    check_archive(&a, &model);
    check_dirs(&a, &model, &[], &["", "d0", "d6"]);
}

#[test]
fn empty_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    let dst = tmp.path().join("e.corfs");
    let stats = pack_dir(&src, &dst, WriteOptions::default()).unwrap();
    assert_eq!((stats.files, stats.dirs), (0, 0));
    assert_eq!(stats.archive_bytes, 64 + 8);
    let a = Archive::open_mapped(&dst).unwrap();
    check_archive(&a, &Model::new());
    assert_eq!(a.block_count().unwrap(), 0);
    assert!(a.read_dir("").unwrap().is_empty());
    assert_eq!(a.stat("").unwrap(), Some(Stat::Dir));
    assert_eq!(a.stat("x").unwrap(), None);
    let out = tmp.path().join("x");
    assert_eq!(extract(&a, &out).unwrap(), 0);
    assert_eq!(read_tree_and_dirs(&out), Default::default());
}

#[test]
fn archive_of_only_empty_directories() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("only/empty/dirs")).unwrap();
    fs::create_dir_all(src.join("only/more")).unwrap();
    let dst = tmp.path().join("e.corfs");
    let stats = pack_dir(&src, &dst, WriteOptions::default()).unwrap();
    assert_eq!((stats.files, stats.dirs), (0, 4));
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    assert_eq!(a.file_count().unwrap(), 0);
    let names = |d| {
        a.read_dir(d)
            .unwrap()
            .into_iter()
            .map(|e| e.name)
            .collect::<Vec<_>>()
    };
    assert_eq!(names(""), ["only"]);
    assert_eq!(names("only"), ["empty", "more"]);
    assert_eq!(names("only/empty"), ["dirs"]);
    assert!(names("only/empty/dirs").is_empty());
    assert_eq!(a.stat("only/empty/dirs").unwrap(), Some(Stat::Dir));
    let out = tmp.path().join("x");
    assert_eq!(extract(&a, &out).unwrap(), 0);
    assert_eq!(read_tree_and_dirs(&out), read_tree_and_dirs(&src));

    // Just one empty directory, written directly.
    let dst = tmp.path().join("one.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add_dir("lonely").unwrap();
    assert_eq!(w.finish().unwrap().dirs, 1);
    let a = Archive::open_mapped(&dst).unwrap();
    a.verify().unwrap();
    assert_eq!(
        read_dir_pairs(&a, ""),
        [("lonely".to_owned(), (Kind::Dir, 0))]
    );
}

#[test]
fn deterministic() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let mut model = sample_model();
    model.remove("big.bin");
    write_tree(&src, &model);
    let o = WriteOptions {
        dedup: Dedup::Archive,
        block_size: 4096,
        ..Default::default()
    };
    pack_dir(&src, &tmp.path().join("1.corfs"), o).unwrap();
    pack_dir(&src, &tmp.path().join("2.corfs"), o).unwrap();
    assert!(
        fs::read(tmp.path().join("1.corfs")).unwrap()
            == fs::read(tmp.path().join("2.corfs")).unwrap()
    );
}

#[test]
fn dedup_scopes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    let a = rand_bytes(7, 10_000);
    let b = rand_bytes(8, 10_000);
    let mut model = Model::new();
    // Key order: d1/x, d1/y, d2/w, d2/z, e, z0
    model.insert("d1/x".into(), a.clone());
    model.insert("d1/y".into(), a.clone()); // same directory as d1/x
    model.insert("d2/w".into(), b.clone());
    model.insert("d2/z".into(), a.clone()); // other directory
    model.insert("e".into(), a.clone()); // root directory
    model.insert("z0".into(), vec![]); // empty files never count
    model.insert("z1".into(), vec![]);
    write_tree(&src, &model);
    let mut sizes = Vec::new();
    for (dedup, expect) in [(Dedup::None, 0), (Dedup::Directory, 1), (Dedup::Archive, 3)] {
        let dst = tmp.path().join(format!("{dedup:?}.corfs"));
        let s = pack_dir(
            &src,
            &dst,
            WriteOptions {
                dedup,
                block_size: 64 << 10,
                ..Default::default()
            },
        )
        .unwrap();
        assert_eq!(s.deduped_files, expect, "{dedup:?}");
        assert_eq!(s.deduped_bytes, expect * 10_000);
        assert_eq!(s.data_bytes, (5 - expect) * 10_000);
        let ar = Archive::open_mapped(&dst).unwrap();
        check_archive(&ar, &model);
        sizes.push(s.archive_bytes);
    }
    assert!(
        sizes[0] - sizes[1] == 10_000 && sizes[1] - sizes[2] == 20_000,
        "{sizes:?}"
    );
}

#[test]
fn dedup_of_last_file_truncates() {
    // The final file is a duplicate: its bytes are written, then given back. With a
    // front root the index ends the archive, so it must not keep those bytes either.
    let data = rand_bytes(3, 100_000);
    for root_reserve in [0, 100] {
        let tmp = tempfile::tempdir().unwrap();
        let dst = tmp.path().join("x.corfs");
        let mut w = ArchiveWriter::create(
            &dst,
            WriteOptions {
                dedup: Dedup::Archive,
                root_reserve,
                ..Default::default()
            },
        )
        .unwrap();
        w.add("a", &mut data.as_slice()).unwrap();
        w.add("b", &mut data.as_slice()).unwrap();
        let s = w.finish().unwrap();
        assert_eq!(s.archive_bytes, fs::metadata(&dst).unwrap().len());
        assert!(s.archive_bytes < 101_000);
        let model: Model = [("a".into(), data.clone()), ("b".into(), data.clone())].into();
        let a = Archive::open_mapped(&dst).unwrap();
        assert_eq!(a.header().unwrap().root.offset == 64, root_reserve > 0);
        check_archive(&a, &model);
    }
}

/// Adds `paths` (a trailing `/` means `add_dir`); all but the last must be accepted.
fn add(w: &mut ArchiveWriter, p: &str) -> corfs::Result<()> {
    match p.strip_suffix('/') {
        Some(d) => w.add_dir(d),
        None => w.add(p, &mut &b"x"[..]),
    }
}

fn expect_rejected(paths: &[&str]) {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    let (last, ok) = paths.split_last().unwrap();
    for p in ok {
        add(&mut w, p).unwrap();
    }
    assert!(add(&mut w, last).is_err(), "{paths:?}");
    drop(w);
    assert!(leftovers(tmp.path()).is_empty());
    assert!(!dst.exists());
}

#[test]
fn writer_rejects_bad_input() {
    expect_rejected(&["b", "a"]);
    expect_rejected(&["a", "a"]);
    expect_rejected(&["a", "a.txt", "a0", "a/b"]);
    expect_rejected(&["x/y", "x/y/z"]);
    // Files of a directory come before its subdirectories.
    expect_rejected(&["d/sub/x", "d/f"]);
    expect_rejected(&["d/sub/", "d/f"]);
    // Subtrees in `name/` order: `a.b/` < `a/`.
    expect_rejected(&["a/x", "a.b/x"]);
    // add_dir(P) sorts as `P/`: before its contents, not after.
    expect_rejected(&["a/x", "a/"]);
    expect_rejected(&["a/", "a/"]);
    // File and directory with the same path, in either declared order.
    expect_rejected(&["a", "a/"]);
    expect_rejected(&["d/a", "d/a/"]);
    for bad in ["", "/a", "a//", "a//b", "../x", "a/./b", "a\0b", "./"] {
        expect_rejected(&[bad]);
    }
}

#[test]
fn writer_errors_state_the_rule() {
    let tmp = tempfile::tempdir().unwrap();
    let mut w =
        ArchiveWriter::create(&tmp.path().join("x.corfs"), WriteOptions::default()).unwrap();
    w.add("d/sub/x", &mut &b"x"[..]).unwrap();
    let msg = w.add("d/f", &mut &b"x"[..]).unwrap_err().to_string();
    assert!(msg.contains("d/f") && msg.contains("d/sub/x"), "{msg}");
    assert!(
        msg.contains("files first") && msg.contains("name + '/'"),
        "{msg}"
    );
    w.add("e", &mut &b"x"[..]).unwrap_err();
    w.add("f/g", &mut &b"x"[..]).unwrap();
    let msg = w.add_dir("f/g").unwrap_err().to_string();
    assert!(msg.contains("both a file and a directory"), "{msg}");
}

#[test]
fn writer_stays_usable_after_rejected_path() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add("a", &mut &b"1"[..]).unwrap();
    assert!(w.add("a/b", &mut &b"2"[..]).is_err());
    assert!(w.add("0", &mut &b"2"[..]).is_err());
    w.add("b", &mut &b"3"[..]).unwrap();
    w.finish().unwrap();
    let model: Model = [("a".into(), b"1".to_vec()), ("b".into(), b"3".to_vec())].into();
    check_archive(&Archive::open_mapped(&dst).unwrap(), &model);
    assert!(leftovers(tmp.path()).is_empty());
}

#[test]
fn read_error_poisons_writer_and_cleans_up() {
    struct Failing(usize);
    impl Read for Failing {
        fn read(&mut self, buf: &mut [u8]) -> std::io::Result<usize> {
            if self.0 == 0 {
                return Err(std::io::Error::other("boom"));
            }
            self.0 -= 1;
            buf[0] = 1;
            Ok(1)
        }
    }
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    assert!(matches!(w.add("a", &mut Failing(3)), Err(Error::Io(_))));
    assert!(w.add("b", &mut &b"x"[..]).is_err());
    assert!(w.finish().is_err());
    assert!(leftovers(tmp.path()).is_empty());
    assert!(!dst.exists());
}

#[test]
fn existing_destination_is_never_clobbered() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    fs::write(&dst, b"keep").unwrap();
    assert!(ArchiveWriter::create(&dst, WriteOptions::default()).is_err());
    fs::remove_file(&dst).unwrap();
    // Appears between create and finish.
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add("a", &mut &b"x"[..]).unwrap();
    fs::write(&dst, b"keep").unwrap();
    assert!(w.finish().is_err());
    assert_eq!(fs::read(&dst).unwrap(), b"keep");
    assert!(leftovers(tmp.path()).is_empty());
}

#[test]
fn pack_dir_rejects_dst_inside_src() {
    let tmp = tempfile::tempdir().unwrap();
    fs::write(tmp.path().join("f"), b"x").unwrap();
    let dst = tmp.path().join("x.corfs");
    assert!(matches!(
        pack_dir(tmp.path(), &dst, WriteOptions::default()),
        Err(Error::InvalidInput(_))
    ));
    assert!(!dst.exists());
    assert!(leftovers(tmp.path()).is_empty());
}

#[cfg(unix)]
#[test]
fn pack_dir_rejects_symlink() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join("a"), b"x").unwrap();
    std::os::unix::fs::symlink("a", src.join("link")).unwrap();
    let dst = tmp.path().join("x.corfs");
    let err = pack_dir(&src, &dst, WriteOptions::default()).unwrap_err();
    assert!(err.to_string().contains("link"), "{err}");
    assert!(!dst.exists());
    assert!(leftovers(tmp.path()).is_empty());
}

#[cfg(target_os = "linux")]
#[test]
fn pack_dir_rejects_non_utf8_name() {
    use std::os::unix::ffi::OsStrExt;
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    fs::write(src.join(std::ffi::OsStr::from_bytes(b"\xff")), b"x").unwrap();
    let dst = tmp.path().join("x.corfs");
    assert!(pack_dir(&src, &dst, WriteOptions::default()).is_err());
    assert!(!dst.exists());
}

/// Exercises every read API; it may fail but must not panic.
fn poke(a: &Archive) {
    for p in ["a", "b/c", "b/d", "e", "f", "zz", "b"] {
        let _ = a.get(p);
        let _ = a.stat(p);
        if let Ok(Some(mut f)) = a.open_file(p) {
            let mut v = Vec::new();
            let _ = f.read_to_end(&mut v);
        }
    }
    for d in ["", "b", "b/z"] {
        let _ = a.read_dir(d);
    }
    let mut e = a.entries().unwrap();
    for _ in 0..100 {
        match e.next() {
            Ok(Some(_)) => {}
            _ => break,
        }
    }
    let _ = a.verify();
}

/// Every byte flip is caught by `open` or `verify`, except in the unused part of a
/// root reservation: nothing references those bytes, so they are not checked by design.
#[test]
fn corruption_is_detected_without_panics() {
    let tmp = tempfile::tempdir().unwrap();
    for root_reserve in [0, 200] {
        let dst = tmp.path().join(format!("x{root_reserve}.corfs"));
        let o = WriteOptions {
            root_reserve,
            ..opts(40)
        };
        let mut w = ArchiveWriter::create(&dst, o).unwrap();
        for (p, d) in [
            ("a", &b"alpha"[..]),
            ("e", b""),
            ("f", b"foxtrot"),
            ("b/c", b"charlie"),
            ("b/d", b"delta!"),
        ] {
            w.add(p, &mut &*d).unwrap();
        }
        // Directory entries (zero extents) are covered by the block CRCs too.
        w.add_dir("b/z").unwrap();
        w.finish().unwrap();
        let good = fs::read(&dst).unwrap();
        let a = Archive::open_mapped(&dst).unwrap();
        a.verify().unwrap();
        assert!(a.block_count().unwrap() >= 2);
        let root = a.header().unwrap().root;
        let unreferenced = if root_reserve > 0 {
            assert_eq!(root.offset, 64, "the root fits the reservation");
            assert_eq!(first_data(&a), 64 + root_reserve);
            64 + root.length as usize..64 + root_reserve as usize
        } else {
            0..0
        };
        drop(a);

        let bad = tmp.path().join("bad.corfs");
        for i in 0..good.len() {
            for mask in [0x01u8, 0x80, 0xff] {
                let mut bytes = good.clone();
                bytes[i] ^= mask;
                fs::write(&bad, &bytes).unwrap();
                let detected = match Archive::open_mapped(&bad) {
                    Err(_) => true,
                    Ok(a) => {
                        poke(&a);
                        a.verify().is_err()
                    }
                };
                assert_eq!(
                    detected,
                    !unreferenced.contains(&i),
                    "reserve {root_reserve}: byte {i} ^ {mask:#x} (unreferenced {unreferenced:?})"
                );
            }
        }
        for len in 0..good.len() {
            fs::write(&bad, &good[..len]).unwrap();
            assert!(Archive::open_mapped(&bad).is_err(), "truncated to {len}");
        }
        let mut longer = good.clone();
        longer.push(0);
        fs::write(&bad, &longer).unwrap();
        assert!(Archive::open_mapped(&bad).is_err());
    }
}

#[test]
fn concurrent_reads() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut model = Model::new();
    for i in 0..3000u32 {
        model.insert(
            format!("{:03}/{i}", i % 101),
            rand_bytes(u64::from(i), (i % 200) as usize),
        );
    }
    write_model(&dst, opts(1024), &model);
    let a = Archive::open_mapped(&dst).unwrap();
    let keys: Vec<&String> = model.keys().collect();
    std::thread::scope(|s| {
        for t in 0..8u64 {
            let a = a.clone();
            let (keys, model) = (&keys, &model);
            s.spawn(move || {
                let mut x = t * 7919 + 1;
                for _ in 0..5000 {
                    x = x
                        .wrapping_mul(6364136223846793005)
                        .wrapping_add(1442695040888963407);
                    let k = keys[(x >> 33) as usize % keys.len()];
                    assert_eq!(a.get(k).unwrap().as_deref(), Some(model[k].as_slice()));
                }
            });
        }
    });
}

#[test]
fn extract_refuses_non_empty_or_file_target() {
    let tmp = tempfile::tempdir().unwrap();
    let dst = tmp.path().join("x.corfs");
    let mut w = ArchiveWriter::create(&dst, WriteOptions::default()).unwrap();
    w.add("a", &mut &b"x"[..]).unwrap();
    w.finish().unwrap();
    let a = Archive::open_mapped(&dst).unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("stray"), b"").unwrap();
    assert!(extract(&a, &out).is_err());
    assert_eq!(read_tree(&out).keys().collect::<BTreeSet<_>>().len(), 1);
    assert!(extract(&a, &dst).is_err()); // a file, not a directory
    let empty = tmp.path().join("empty");
    fs::create_dir(&empty).unwrap();
    assert_eq!(extract(&a, &empty).unwrap(), 1);
}

#[test]
fn open_rejects_foreign_files() {
    let tmp = tempfile::tempdir().unwrap();
    let p = tmp.path().join("x");
    for data in [vec![], vec![0u8; 64], rand_bytes(9, 1000)] {
        fs::write(&p, data).unwrap();
        assert!(Archive::open_mapped(&p).is_err());
    }
    assert!(Archive::open_mapped(&tmp.path().join("missing")).is_err());
}
