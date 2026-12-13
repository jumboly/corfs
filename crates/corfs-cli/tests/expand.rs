//! `corfs pack --expand`: packing a directory with containers in it must give the same
//! bytes as packing the same directory with the containers expanded by hand, and every
//! refusal must leave nothing behind (no archive, no temporary file).

use std::fs;
use std::io::{Cursor, Write};
use std::path::{Path, PathBuf};
use std::process::{Command, Output};

/// One item of a test tree: a file, an (empty unless filled) directory, or a container
/// with its own items. Paths may have several components.
enum N {
    F(Vec<u8>),
    D,
    Zip {
        deflate: bool,
        items: Vec<(&'static str, N)>,
    },
    Corfs(Vec<(&'static str, N)>),
}

fn f(s: &str) -> N {
    N::F(s.as_bytes().to_vec())
}

fn zip(items: Vec<(&'static str, N)>) -> N {
    N::Zip {
        deflate: false,
        items,
    }
}

fn deflated(items: Vec<(&'static str, N)>) -> N {
    N::Zip {
        deflate: true,
        items,
    }
}

/// The path of a container's directory: the name without its extension.
fn stem(path: &str) -> &str {
    &path[..path.rfind('.').unwrap()]
}

/// A test case's scratch space: the temporary directory the CLI is given (`TMPDIR`,
/// `TMP`, `TEMP`), so that leftovers of nested containers can be looked for, and a
/// directory for outputs.
struct Scratch {
    tmp: tempfile::TempDir,
}

impl Scratch {
    fn new() -> Scratch {
        let tmp = tempfile::tempdir().unwrap();
        fs::create_dir(tmp.path().join("temp")).unwrap();
        fs::create_dir(tmp.path().join("out")).unwrap();
        Scratch { tmp }
    }

    fn path(&self, p: &str) -> PathBuf {
        self.tmp.path().join(p)
    }

    fn corfs(&self, args: &[&dyn AsRef<std::ffi::OsStr>]) -> Output {
        let temp = self.path("temp");
        Command::new(env!("CARGO_BIN_EXE_corfs"))
            .args(args.iter().map(|a| a.as_ref()))
            .env("TMPDIR", &temp)
            .env("TMP", &temp)
            .env("TEMP", &temp)
            .output()
            .unwrap()
    }

    /// No temporary copy of a nested container is left.
    fn assert_no_temp_left(&self) {
        let left: Vec<_> = fs::read_dir(self.path("temp")).unwrap().collect();
        assert!(left.is_empty(), "temporary files left: {left:?}");
    }

    /// `pack` with `args` fails, saying each of `needles`, and leaves nothing.
    fn pack_fails(&self, src: &Path, args: &[&str], needles: &[&str]) -> String {
        let out = self.path("out/x.corfs");
        let mut a: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"pack", &src, &out];
        a.extend(args.iter().map(|s| s as &dyn AsRef<std::ffi::OsStr>));
        let o = self.corfs(&a);
        let err = String::from_utf8(o.stderr).unwrap();
        assert!(!o.status.success(), "unexpected success");
        for n in needles {
            assert!(err.contains(n), "{n:?} not in: {err}");
        }
        assert!(
            fs::read_dir(self.path("out")).unwrap().next().is_none(),
            "output or its temporary files left"
        );
        self.assert_no_temp_left();
        err
    }

    fn pack_ok(&self, src: &Path, dst: &Path, args: &[&str]) -> String {
        let mut a: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"pack", &src, &dst];
        a.extend(args.iter().map(|s| s as &dyn AsRef<std::ffi::OsStr>));
        let o = self.corfs(&a);
        assert!(
            o.status.success(),
            "stderr: {}",
            String::from_utf8_lossy(&o.stderr)
        );
        self.assert_no_temp_left();
        String::from_utf8(o.stdout).unwrap()
    }
}

fn zip_bytes(items: &[(&str, N)], deflate: bool) -> Vec<u8> {
    let mut w = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
    let method = if deflate {
        ::zip::CompressionMethod::Deflated
    } else {
        ::zip::CompressionMethod::Stored
    };
    let opts = ::zip::write::SimpleFileOptions::default().compression_method(method);
    for (p, n) in items {
        let data = match n {
            N::D => {
                w.add_directory(format!("{p}/"), opts).unwrap();
                continue;
            }
            N::F(d) => d.clone(),
            N::Zip { deflate, items } => zip_bytes(items, *deflate),
            N::Corfs(items) => corfs_bytes(items),
        };
        w.start_file(*p, opts).unwrap();
        w.write_all(&data).unwrap();
    }
    w.finish().unwrap().into_inner()
}

fn corfs_bytes(items: &[(&str, N)]) -> Vec<u8> {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir(&src).unwrap();
    put_containers(&src, items);
    let dst = tmp.path().join("c.corfs");
    corfs::pack_dir(&src, &dst, corfs::WriteOptions::default()).unwrap();
    fs::read(dst).unwrap()
}

fn write(path: &Path, data: &[u8]) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// The tree with every container as a file.
fn put_containers(root: &Path, items: &[(&str, N)]) {
    for (p, n) in items {
        match n {
            N::F(d) => write(&root.join(p), d),
            N::D => fs::create_dir_all(root.join(p)).unwrap(),
            N::Zip { deflate, items } => write(&root.join(p), &zip_bytes(items, *deflate)),
            N::Corfs(items) => write(&root.join(p), &corfs_bytes(items)),
        }
    }
}

/// The tree with every container expanded by hand.
fn put_expanded(root: &Path, items: &[(&str, N)]) {
    for (p, n) in items {
        match n {
            N::F(d) => write(&root.join(p), d),
            N::D => fs::create_dir_all(root.join(p)).unwrap(),
            N::Zip { items, .. } | N::Corfs(items) => {
                let dir = root.join(stem(p));
                fs::create_dir_all(&dir).unwrap();
                put_expanded(&dir, items);
            }
        }
    }
}

const OPTION_SETS: &[&[&str]] = &[
    &[],
    &["--dedup", "archive", "--block-size", "128"],
    &[
        "--ignore-case",
        "--dedup",
        "directory",
        "--block-size",
        "100",
    ],
];

/// `pack --expand KINDS` of the tree with containers equals `pack` of the tree
/// expanded by hand, byte for byte, under each option set.
fn same_as_by_hand(items: &[(&str, N)], kinds: &str) {
    let s = Scratch::new();
    let (a, b) = (s.path("containers"), s.path("by-hand"));
    fs::create_dir(&a).unwrap();
    fs::create_dir(&b).unwrap();
    put_containers(&a, items);
    put_expanded(&b, items);
    for (i, opts) in OPTION_SETS.iter().enumerate() {
        let (ea, eb) = (
            s.path(&format!("out/e{i}.corfs")),
            s.path(&format!("out/h{i}.corfs")),
        );
        let mut args = vec!["--expand", kinds];
        args.extend_from_slice(opts);
        let stats = s.pack_ok(&a, &ea, &args);
        s.pack_ok(&b, &eb, opts);
        assert!(
            fs::read(&ea).unwrap() == fs::read(&eb).unwrap(),
            "{opts:?}: differs from the tree expanded by hand ({stats})"
        );
    }
    // And the archive reads back as the expanded tree.
    let o = s.corfs(&[&"verify", &s.path("out/e0.corfs")]);
    assert!(o.status.success());
}

fn photo() -> N {
    // Compressible and large enough to cross the 1 MiB progress chunk once deflated.
    N::F((0..(1 << 20) + 300).map(|i| (i % 251) as u8).collect())
}

#[test]
fn zip_stored_and_deflated() {
    for deflate in [false, true] {
        let inner = || {
            vec![
                ("x.txt", f("hello")),
                ("sub/y.txt", f("y")),
                ("sub/deeper/z.bin", photo()),
                ("empty", N::D),
                ("explicit", N::D),
                ("explicit/in.txt", f("in")),
                ("zero", N::F(Vec::new())),
                ("dup-a", f("same")),
                ("dup-b", f("same")),
            ]
        };
        same_as_by_hand(
            &[
                (
                    "tokyo/roads.zip",
                    N::Zip {
                        deflate,
                        items: inner(),
                    },
                ),
                ("tokyo/other.txt", f("other")),
                ("tokyo/roads.b", f("sorts before roads/")),
                ("a.txt", f("top")),
                (
                    "DATA.ZIP",
                    N::Zip {
                        deflate,
                        items: inner(),
                    },
                ),
                ("empty.zip", zip(vec![])),
            ],
            "zip",
        );
    }
}

#[test]
fn corfs_containers() {
    same_as_by_hand(
        &[
            (
                "data/set.corfs",
                N::Corfs(vec![
                    ("a/b/c.txt", f("c")),
                    ("a/empty", N::D),
                    ("top.txt", f("top")),
                    ("日本/語.txt", f("jp")),
                ]),
            ),
            ("data/set.txt", f("beside")),
            ("other.corfs", N::Corfs(vec![])),
        ],
        "corfs",
    );
}

#[test]
fn nested_and_mixed() {
    same_as_by_hand(
        &[
            (
                "outer.zip",
                deflated(vec![
                    ("inner.zip", zip(vec![("i.txt", f("i")), ("deep/d", N::D)])),
                    (
                        "dir/archive.corfs",
                        N::Corfs(vec![
                            ("c.txt", f("c")),
                            ("z.zip", deflated(vec![("three/levels.txt", f("3"))])),
                        ]),
                    ),
                    ("plain.txt", f("p")),
                ]),
            ),
            (
                "set.corfs",
                N::Corfs(vec![
                    ("in-corfs.zip", zip(vec![("x", f("x"))])),
                    ("note.txt", f("n")),
                ]),
            ),
            ("folder/a.zip", zip(vec![("a1", f("1"))])),
            ("folder/a.b/x", f("ab")),
            ("folder/a.txt", f("at")),
            ("folder/a0", f("a0")),
            ("folder/b.corfs", N::Corfs(vec![("b1", f("1"))])),
        ],
        "zip,corfs",
    );
}

#[test]
fn case_insensitive_names_inside_containers() {
    same_as_by_hand(
        &[
            (
                "Maps.zip",
                zip(vec![
                    ("Map/Tile.PNG", f("t")),
                    ("Map/tile2.png", f("t2")),
                    ("ab", f("ab")),
                    ("A", f("a")),
                ]),
            ),
            ("maps.txt", f("beside")),
        ],
        "zip",
    );
}

#[test]
fn without_expand_containers_stay_files() {
    let s = Scratch::new();
    let src = s.path("src");
    put_containers(&src, &[("roads.zip", zip(vec![("x", f("x"))]))]);
    let ar = s.path("out/x.corfs");
    s.pack_ok(&src, &ar, &[]);
    let o = s.corfs(&[&"list", &ar]);
    assert_eq!(String::from_utf8(o.stdout).unwrap(), "roads.zip\n");
    // Only the kinds asked for are expanded.
    let ar = s.path("out/y.corfs");
    s.pack_ok(&src, &ar, &["--expand", "corfs"]);
    let o = s.corfs(&[&"list", &ar]);
    assert_eq!(String::from_utf8(o.stdout).unwrap(), "roads.zip\n");
}

#[test]
fn progress_knows_the_expanded_total() {
    let s = Scratch::new();
    let src = s.path("src");
    put_containers(
        &src,
        &[
            ("a.zip", zip(vec![("1", f("1")), ("2", f("2"))])),
            ("b.txt", f("b")),
        ],
    );
    let o = s.corfs(&[
        &"pack",
        &src,
        &s.path("out/x.corfs"),
        &"--expand",
        &"zip",
        &"--progress",
    ]);
    assert!(o.status.success());
    let err = String::from_utf8(o.stderr).unwrap();
    assert!(err.contains("3/3 files"), "{err}");
}

// A ZIP written byte by byte, for what a ZIP writer will not produce: raw names in
// another encoding, flags, Unix modes, other methods, wrong CRCs, repeated names, and
// ZIP64 records on a small file.

struct Raw {
    name: Vec<u8>,
    data: Vec<u8>,
    method: u16,
    flags: u16,
    crc: Option<u32>,
    unix_mode: Option<u32>,
    /// The uncompressed size to declare, if not the data's length.
    size: Option<u64>,
}

fn raw(name: &[u8], data: &[u8]) -> Raw {
    Raw {
        name: name.to_vec(),
        data: data.to_vec(),
        method: 0,
        flags: 0,
        crc: None,
        unix_mode: None,
        size: None,
    }
}

fn raw_zip(entries: &[Raw], zip64: bool) -> Vec<u8> {
    let (mut out, mut cd) = (Vec::new(), Vec::new());
    let u16le = |v: &mut Vec<u8>, x: u16| v.extend_from_slice(&x.to_le_bytes());
    let u32le = |v: &mut Vec<u8>, x: u32| v.extend_from_slice(&x.to_le_bytes());
    let u64le = |v: &mut Vec<u8>, x: u64| v.extend_from_slice(&x.to_le_bytes());
    for e in entries {
        let offset = out.len() as u64;
        let crc = e.crc.unwrap_or_else(|| crc32fast::hash(&e.data));
        let len = e.data.len() as u64;
        let size = e.size.unwrap_or(len);
        let small = |x: u64| if zip64 { 0xFFFF_FFFF } else { x as u32 };
        let mut local_extra = Vec::new();
        let mut central_extra = Vec::new();
        if zip64 {
            u16le(&mut local_extra, 1);
            u16le(&mut local_extra, 16);
            u64le(&mut local_extra, size);
            u64le(&mut local_extra, len);
            u16le(&mut central_extra, 1);
            u16le(&mut central_extra, 24);
            u64le(&mut central_extra, size);
            u64le(&mut central_extra, len);
            u64le(&mut central_extra, offset);
        }
        let version = if zip64 { 45 } else { 20 };
        u32le(&mut out, 0x0403_4b50);
        u16le(&mut out, version);
        u16le(&mut out, e.flags);
        u16le(&mut out, e.method);
        u32le(&mut out, 0);
        u32le(&mut out, crc);
        u32le(&mut out, small(len));
        u32le(&mut out, small(size));
        u16le(&mut out, e.name.len() as u16);
        u16le(&mut out, local_extra.len() as u16);
        out.extend_from_slice(&e.name);
        out.extend_from_slice(&local_extra);
        out.extend_from_slice(&e.data);

        u32le(&mut cd, 0x0201_4b50);
        u16le(
            &mut cd,
            if e.unix_mode.is_some() {
                (3 << 8) | version
            } else {
                version
            },
        );
        u16le(&mut cd, version);
        u16le(&mut cd, e.flags);
        u16le(&mut cd, e.method);
        u32le(&mut cd, 0);
        u32le(&mut cd, crc);
        u32le(&mut cd, small(len));
        u32le(&mut cd, small(size));
        u16le(&mut cd, e.name.len() as u16);
        u16le(&mut cd, central_extra.len() as u16);
        u16le(&mut cd, 0);
        u16le(&mut cd, 0);
        u16le(&mut cd, 0);
        u32le(&mut cd, e.unix_mode.unwrap_or(0) << 16);
        u32le(&mut cd, small(offset));
        cd.extend_from_slice(&e.name);
        cd.extend_from_slice(&central_extra);
    }
    let cd_at = out.len() as u64;
    let (n, cd_len) = (entries.len() as u64, cd.len() as u64);
    out.extend_from_slice(&cd);
    if zip64 {
        let at = out.len() as u64;
        u32le(&mut out, 0x0606_4b50);
        u64le(&mut out, 44);
        u16le(&mut out, 45);
        u16le(&mut out, 45);
        u32le(&mut out, 0);
        u32le(&mut out, 0);
        u64le(&mut out, n);
        u64le(&mut out, n);
        u64le(&mut out, cd_len);
        u64le(&mut out, cd_at);
        u32le(&mut out, 0x0706_4b50);
        u32le(&mut out, 0);
        u64le(&mut out, at);
        u32le(&mut out, 1);
    }
    u32le(&mut out, 0x0605_4b50);
    u16le(&mut out, 0);
    u16le(&mut out, 0);
    let count = if zip64 { 0xFFFF } else { n as u16 };
    u16le(&mut out, count);
    u16le(&mut out, count);
    u32le(&mut out, if zip64 { 0xFFFF_FFFF } else { cd_len as u32 });
    u32le(&mut out, if zip64 { 0xFFFF_FFFF } else { cd_at as u32 });
    u16le(&mut out, 0);
    out
}

#[test]
fn zip64_records() {
    let entries = [raw(b"a/x.txt", b"hello"), raw(b"b/", b""), raw(b"c", b"cc")];
    let bytes = raw_zip(&entries, true);
    // The hand-made ZIP64 is valid for an independent reader too.
    let mut z = ::zip::ZipArchive::new(Cursor::new(bytes.clone())).unwrap();
    assert_eq!(z.len(), 3);
    assert_eq!(
        std::io::read_to_string(z.by_name("a/x.txt").unwrap()).unwrap(),
        "hello"
    );

    let s = Scratch::new();
    let (a, b) = (s.path("a"), s.path("b"));
    write(&a.join("big.zip"), &bytes);
    put_expanded(
        &b,
        &[(
            "big.zip",
            zip(vec![("a/x.txt", f("hello")), ("b", N::D), ("c", f("cc"))]),
        )],
    );
    let (ea, eb) = (s.path("out/a.corfs"), s.path("out/b.corfs"));
    s.pack_ok(&a, &ea, &["--expand", "zip"]);
    s.pack_ok(&b, &eb, &[]);
    assert!(fs::read(ea).unwrap() == fs::read(eb).unwrap());
}

#[test]
fn cp932_names() {
    // 表 is 0x95 0x5C in Shift_JIS: its second byte is '\' in ASCII, the classic trap.
    let sjis = |s: &str| encoding_rs::SHIFT_JIS.encode(s).0.into_owned();
    let names = ["表.txt", "日本/地図.png", "ｶﾅ"];
    let entries: Vec<Raw> = names.iter().map(|n| raw(&sjis(n), n.as_bytes())).collect();
    // Plain UTF-8 (without the flag) and ASCII names are taken as they are.
    let mut entries = entries;
    entries.push(raw("utf8-名前".as_bytes(), b"u"));
    entries.push(raw(b"ascii", b"a"));
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("jp.zip"), &raw_zip(&entries, false));

    let err = s.pack_fails(
        &src,
        &["--expand", "zip"],
        &["jp.zip", "--zip-encoding", "not UTF-8"],
    );
    assert!(err.contains("\\x95\\\\"), "the raw name is shown: {err}");
    // An encoding that cannot decode the bytes is an error too, not a garbled name.
    s.pack_fails(
        &src,
        &["--expand", "zip", "--zip-encoding", "utf-8"],
        &["jp.zip", "not valid UTF-8"],
    );
    s.pack_fails(
        &src,
        &["--expand", "zip", "--zip-encoding", "no-such-encoding"],
        &["no-such-encoding", "unknown encoding"],
    );
    s.pack_fails(
        &src,
        &["--expand", "corfs", "--zip-encoding", "cp932"],
        &["--zip-encoding applies to --expand zip only"],
    );

    let ar = s.path("out/jp.corfs");
    s.pack_ok(&src, &ar, &["--expand", "zip", "--zip-encoding", "cp932"]);
    let o = s.corfs(&[&"list", &ar]);
    assert_eq!(
        String::from_utf8(o.stdout).unwrap(),
        "jp/ascii\njp/utf8-名前\njp/表.txt\njp/ｶﾅ\njp/日本/地図.png\n"
    );
    let o = s.corfs(&[&"cat", &ar, &"jp/表.txt"]);
    assert_eq!(o.stdout, "表.txt".as_bytes());
}

#[test]
fn bad_entries_are_errors() {
    let cases: Vec<(&str, Vec<Raw>, &[&str])> = vec![
        ("dotdot", vec![raw(b"../x", b"x")], &["../x", "'.' or '..'"]),
        ("dot", vec![raw(b"a/./x", b"x")], &["a/./x", "'.' or '..'"]),
        (
            "absolute",
            vec![raw(b"/etc/x", b"x")],
            &["/etc/x", "leading or trailing"],
        ),
        (
            "empty component",
            vec![raw(b"a//b", b"x")],
            &["a//b", "empty component"],
        ),
        ("empty name", vec![raw(b"", b"x")], &["empty"]),
        ("backslash", vec![raw(b"a\\b", b"x")], &["a\\b", "'\\'"]),
        ("drive", vec![raw(b"C:/x", b"x")], &["C:/x", "drive letter"]),
        (
            "duplicate",
            vec![raw(b"d/a", b"1"), raw(b"d/a", b"2")],
            &["d/a", "the same path"],
        ),
        (
            "file and directory",
            vec![raw(b"a", b"1"), raw(b"a/b", b"2")],
            &["the same path"],
        ),
        (
            "encrypted",
            vec![Raw {
                flags: 1,
                ..raw(b"secret", b"x")
            }],
            &["secret", "encrypted"],
        ),
        (
            "symlink",
            vec![Raw {
                unix_mode: Some(0o120777),
                ..raw(b"link", b"target")
            }],
            &["link", "symbolic links"],
        ),
        (
            "method",
            vec![Raw {
                method: 12,
                ..raw(b"bz", b"x")
            }],
            &["bz", "compression method 12"],
        ),
        (
            "crc",
            vec![Raw {
                crc: Some(1),
                ..raw(b"bad-crc", b"x")
            }],
            &["bad-crc", "CRC-32 mismatch"],
        ),
        (
            "flagged UTF-8 that is not",
            vec![Raw {
                flags: 0x0800,
                ..raw(b"\xff", b"x")
            }],
            &["marked as UTF-8"],
        ),
    ];
    for (what, entries, needles) in cases {
        let s = Scratch::new();
        let src = s.path("src");
        write(&src.join("c.zip"), &raw_zip(&entries, false));
        let mut needles = needles.to_vec();
        needles.push("c.zip");
        s.pack_fails(&src, &["--expand", "zip"], &needles);
        // The same entry inside a nested ZIP: named through both, and its temporary
        // copy removed.
        let s = Scratch::new();
        let src = s.path("src");
        let outer = zip_bytes_raw_inside("inner.zip", raw_zip(&entries, false));
        write(&src.join("outer.zip"), &outer);
        needles.pop();
        needles.push("outer.zip: inner.zip");
        let err = s.pack_fails(&src, &["--expand", "zip"], &needles);
        eprintln!("{what}: {err}");
    }
}

fn zip_bytes_raw_inside(name: &str, inner: Vec<u8>) -> Vec<u8> {
    let mut w = ::zip::ZipWriter::new(Cursor::new(Vec::new()));
    let opts = ::zip::write::SimpleFileOptions::default()
        .compression_method(::zip::CompressionMethod::Deflated);
    w.start_file(name, opts).unwrap();
    w.write_all(&inner).unwrap();
    w.finish().unwrap().into_inner()
}

#[test]
fn collisions_are_errors() {
    let one = || zip(vec![("x", f("x"))]);
    // (tree, extra options, what the message must say)
    type Case = (
        Vec<(&'static str, N)>,
        &'static [&'static str],
        &'static [&'static str],
    );
    let cases: Vec<Case> = vec![
        (
            vec![("roads.zip", one()), ("roads", f("file"))],
            &[],
            &["roads", "expanded from", "roads.zip", "the same path"],
        ),
        (
            vec![("roads.zip", one()), ("roads/y", f("y"))],
            &[],
            &["expanded from", "the same path"],
        ),
        (
            vec![
                ("roads.zip", one()),
                ("roads.corfs", N::Corfs(vec![("y", f("y"))])),
            ],
            &[],
            &["roads.zip", "roads.corfs", "the same path"],
        ),
        (
            vec![("roads.zip", one()), ("Roads/y", f("y"))],
            &["--ignore-case"],
            &["Roads", "roads", "ignoring case"],
        ),
        (
            vec![("roads.zip", zip(vec![("A", f("1")), ("a", f("2"))]))],
            &["--ignore-case"],
            &["roads/A", "roads/a", "ignoring case"],
        ),
    ];
    for (items, opts, needles) in cases {
        let s = Scratch::new();
        let src = s.path("src");
        put_containers(&src, &items);
        let mut args = vec!["--expand", "zip,corfs"];
        args.extend_from_slice(opts);
        s.pack_fails(&src, &args, needles);
    }
    // Without --ignore-case, case alone keeps them apart.
    let s = Scratch::new();
    let src = s.path("src");
    put_containers(
        &src,
        &[("roads.zip", zip(vec![("A", f("1")), ("a", f("2"))]))],
    );
    s.pack_ok(&src, &s.path("out/x.corfs"), &["--expand", "zip"]);
}

#[test]
fn not_what_the_extension_says() {
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("fake.zip"), b"just text");
    s.pack_fails(
        &src,
        &["--expand", "zip"],
        &["fake.zip", "not one", "--expand zip"],
    );
    // Not looked at unless that kind is expanded.
    s.pack_ok(&src, &s.path("out/ok.corfs"), &["--expand", "corfs"]);
    fs::remove_file(s.path("out/ok.corfs")).unwrap();

    let s = Scratch::new();
    let src = s.path("src");
    write(
        &src.join("zip-inside.corfs"),
        &zip_bytes(&[("x", f("x"))], false),
    );
    s.pack_fails(
        &src,
        &["--expand", "corfs"],
        &["zip-inside.corfs", "CORFS archive"],
    );
    // Inside a container, too.
    let s = Scratch::new();
    let src = s.path("src");
    put_containers(&src, &[("o.zip", zip(vec![("tiny.zip", f("PK"))]))]);
    s.pack_fails(&src, &["--expand", "zip"], &["o.zip: tiny.zip", "not one"]);
}

#[test]
fn unknown_kind_is_an_error() {
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("a"), b"a");
    let err = s.pack_fails(&src, &["--expand", "zip,tar"], &["tar"]);
    assert!(err.contains("invalid value"), "{err}");
}

#[test]
fn nesting_depth_is_limited() {
    // A file inside `depth` ZIPs, each inside the next.
    let nested = |depth: usize| {
        let mut bytes = zip_bytes(&[("bottom.txt", f("b"))], false);
        for _ in 1..depth {
            bytes = zip_bytes_raw_inside("n.zip", bytes);
        }
        bytes
    };
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("n.zip"), &nested(8));
    let ar = s.path("out/ok.corfs");
    s.pack_ok(&src, &ar, &["--expand", "zip"]);
    let o = s.corfs(&[&"list", &ar]);
    assert_eq!(
        String::from_utf8(o.stdout).unwrap(),
        format!("{}bottom.txt\n", "n/".repeat(8))
    );

    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("n.zip"), &nested(9));
    s.pack_fails(&src, &["--expand", "zip"], &["nested more than 8 deep"]);
}

#[test]
fn broken_containers_are_errors() {
    let good = zip_bytes(&[("a.txt", f("aaaa")), ("b.txt", f("bbbb"))], false);
    let s = Scratch::new();
    let src = s.path("src");
    // Cut before the central directory ends.
    write(&src.join("cut.zip"), &good[..good.len() - 30]);
    s.pack_fails(&src, &["--expand", "zip"], &["cut.zip"]);

    // A byte of data changed: the CRC-32 catches it.
    let s = Scratch::new();
    let src = s.path("src");
    let mut bad = good.clone();
    let at = bad.windows(4).position(|w| w == b"aaaa").unwrap();
    bad[at] = b'X';
    write(&src.join("bad.zip"), &bad);
    s.pack_fails(
        &src,
        &["--expand", "zip"],
        &["bad.zip: a.txt", "CRC-32 mismatch"],
    );

    // A truncated CORFS archive, at the top and nested.
    let c = corfs_bytes(&[("x", f("x"))]);
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("cut.corfs"), &c[..c.len() - 1]);
    s.pack_fails(&src, &["--expand", "corfs"], &["cut.corfs"]);
    let s = Scratch::new();
    let src = s.path("src");
    write(
        &src.join("o.zip"),
        &zip_bytes_raw_inside("cut.corfs", c[..c.len() - 1].to_vec()),
    );
    s.pack_fails(&src, &["--expand", "zip,corfs"], &["o.zip: cut.corfs"]);

    // A file of a CORFS archive whose data no longer matches its CRC-32C.
    let mut c = corfs_bytes(&[("x", f("payload"))]);
    let at = c.windows(7).position(|w| w == b"payload").unwrap();
    c[at] = b'P';
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("d.corfs"), &c);
    s.pack_fails(
        &src,
        &["--expand", "corfs"],
        &["d.corfs: x", "CRC-32C mismatch"],
    );
}

/// Entries whose declared size is a lie (a "ZIP bomb" declares little and inflates to
/// much): the declared size is never trusted for an allocation, and reading stops as
/// soon as the data runs past it.
#[test]
fn declared_sizes_are_not_trusted() {
    use std::io::Write;
    // 64 MiB of zeros deflate to about 64 KB; declared as 1000 bytes.
    let mut enc = flate2::write::DeflateEncoder::new(Vec::new(), flate2::Compression::best());
    let zeros = vec![0u8; 1 << 20];
    for _ in 0..64 {
        enc.write_all(&zeros).unwrap();
    }
    let bomb = enc.finish().unwrap();
    assert!(bomb.len() < 200 << 10);
    let mut e = raw(b"bomb.bin", &bomb);
    e.method = 8;
    e.size = Some(1000);
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("b.zip"), &raw_zip(&[e], false));
    s.pack_fails(
        &src,
        &["--expand", "zip"],
        &["b.zip: bomb.bin", "longer than its declared size"],
    );

    // 2^50 bytes declared (ZIP64), 3 stored: reserving the declared size would abort
    // the process; instead the entry reads short and fails.
    let mut e = raw(b"huge.bin", b"abc");
    e.size = Some(1 << 50);
    let s = Scratch::new();
    let src = s.path("src");
    write(&src.join("h.zip"), &raw_zip(&[e], true));
    s.pack_fails(
        &src,
        &["--expand", "zip"],
        &["h.zip: huge.bin", "shorter than its declared size"],
    );
}
