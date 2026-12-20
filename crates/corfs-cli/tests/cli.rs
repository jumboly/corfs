use std::fs;
use std::path::Path;
use std::process::{Command, Output, Stdio};

fn corfs(args: &[&dyn AsRef<std::ffi::OsStr>]) -> Output {
    Command::new(env!("CARGO_BIN_EXE_corfs"))
        .args(args.iter().map(|a| a.as_ref()))
        .output()
        .unwrap()
}

fn ok(out: Output) -> String {
    assert!(
        out.status.success(),
        "stderr: {}",
        String::from_utf8_lossy(&out.stderr)
    );
    String::from_utf8(out.stdout).unwrap()
}

fn fail(out: Output) -> String {
    assert!(!out.status.success());
    String::from_utf8(out.stderr).unwrap()
}

fn tree(root: &Path) {
    for (p, d) in [
        ("a.txt", "hello\n"),
        ("d/x", "x"),
        ("d/y", "x"),
        ("d/sub/z", "zzz"),
        ("日本/語", "jp"),
    ] {
        let path = root.join(p);
        fs::create_dir_all(path.parent().unwrap()).unwrap();
        fs::write(path, d).unwrap();
    }
    fs::create_dir(root.join("empty")).unwrap();
}

#[test]
fn pack_info_list_cat_verify_extract() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    let s = ok(corfs(&[
        &"pack",
        &src,
        &ar,
        &"--dedup",
        &"directory",
        &"--block-size",
        &"64",
    ]));
    assert!(s.contains("files:         5"), "{s}");
    assert!(s.contains("dirs:          4"), "{s}");
    assert!(s.contains("deduped files: 1"), "{s}");
    // What `info` reads from the header, known at the end of the build.
    let root = s.lines().find(|l| l.starts_with("root bytes:")).unwrap();

    let s = ok(corfs(&[&"info", &ar]));
    assert!(s.contains("files:         5"), "{s}");
    assert!(s.contains(&format!("{root}\n")), "{s}");
    assert!(
        s.contains("root offset:   64 (front: right after the header)\n"),
        "{s}"
    );
    assert!(s.contains(&format!(
        "archive bytes: {}",
        fs::metadata(&ar).unwrap().len()
    )));

    // Key order: a directory's files, then its subtrees.
    assert_eq!(
        ok(corfs(&[&"list", &ar])),
        "a.txt\nd/x\nd/y\nd/sub/z\n日本/語\n"
    );
    assert_eq!(ok(corfs(&[&"list", &ar, &"d"])), "x\ny\nsub/\n");
    assert_eq!(ok(corfs(&[&"list", &ar, &"empty"])), "");
    assert_eq!(
        ok(corfs(&[&"list", &ar, &""])),
        "a.txt\nd/\nempty/\n日本/\n"
    );
    fail(corfs(&[&"list", &ar, &"nope"]));

    assert_eq!(ok(corfs(&[&"cat", &ar, &"a.txt"])), "hello\n");
    assert!(fail(corfs(&[&"cat", &ar, &"missing"])).contains("missing"));

    assert!(ok(corfs(&[&"verify", &ar])).starts_with("ok"));

    let out = tmp.path().join("out");
    ok(corfs(&[&"extract", &ar, &out]));
    assert_eq!(fs::read_to_string(out.join("d/sub/z")).unwrap(), "zzz");
    assert_eq!(fs::read_to_string(out.join("日本/語")).unwrap(), "jp");
    assert!(out.join("empty").is_dir());
    fail(corfs(&[&"extract", &ar, &out])); // now non-empty

    fail(corfs(&[&"pack", &src, &ar])); // destination exists
}

/// Where `tree`'s `a.txt` (the first file `pack` writes) has its data.
fn data_of_a_txt(archive: &[u8]) -> usize {
    archive.windows(6).position(|w| w == b"hello\n").unwrap()
}

#[test]
fn errors_exit_non_zero() {
    let tmp = tempfile::tempdir().unwrap();
    let missing = tmp.path().join("missing.corfs");
    assert!(!fail(corfs(&[&"info", &missing])).is_empty());
    fail(corfs(&[&"verify", &missing]));

    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar]));
    // Corrupt one byte of file data: open succeeds (no data CRC there), verify must fail.
    let mut bytes = fs::read(&ar).unwrap();
    let at = data_of_a_txt(&bytes);
    bytes[at] ^= 1;
    fs::write(&ar, &bytes).unwrap();
    ok(corfs(&[&"info", &ar]));
    assert!(fail(corfs(&[&"verify", &ar])).contains("CRC"));
    // Corrupt the header: everything fails at open.
    bytes[20] ^= 1;
    fs::write(&ar, &bytes).unwrap();
    fail(corfs(&[&"list", &ar]));
}

#[test]
fn broken_pipe_is_quiet() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    // ~330 KB of listing output: more than a pipe buffer, so `list` must hit EPIPE.
    for i in 0..3000 {
        let d = src.join(format!("{}", i % 10));
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("{}{i}", "n".repeat(100))), "").unwrap();
    }
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar]));
    let mut child = Command::new(env!("CARGO_BIN_EXE_corfs"))
        .args(["list".as_ref(), ar.as_os_str()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    // Close the read end immediately, as `head` does after its lines.
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    assert!(out.status.success());
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

/// Serves `data` with `Range` support on 127.0.0.1, one request per connection.
fn serve(data: Vec<u8>) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut range = None;
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = v.trim().split_once('-').unwrap();
                    range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                }
                line.clear();
            }
            // Clamped to the object like a real server, so `open`'s 64 KiB prefix
            // request works on a small archive.
            let (a, b) = range.unwrap();
            let b = b.min(data.len() - 1);
            let body = &data[a..=b];
            let head = format!(
                "HTTP/1.1 206 Partial Content\r\nConnection: close\r\nETag: \"1\"\r\n\
                 Content-Range: bytes {a}-{b}/{}\r\nContent-Length: {}\r\n\r\n",
                data.len(),
                body.len()
            );
            let _ = stream.write_all(head.as_bytes());
            let _ = stream.write_all(body);
        }
    });
    format!("http://{addr}/x.corfs")
}

/// An archive from the raw writer without a root reservation has its root at the end.
#[test]
fn info_shows_an_end_root() {
    let fixture = Path::new(env!("CARGO_MANIFEST_DIR")).join("../corfs/tests/fixtures/v1.corfs");
    let len = fs::metadata(&fixture).unwrap().len();
    let s = ok(corfs(&[&"info", &fixture]));
    let root: u64 = s
        .lines()
        .find_map(|l| l.strip_prefix("root bytes:    "))
        .unwrap()
        .parse()
        .unwrap();
    assert!(
        s.contains(&format!("root offset:   {} (end)\n", len - root)),
        "{s}"
    );
}

#[test]
fn info_list_cat_over_http() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar, &"--block-size", &"64"]));
    let url = serve(fs::read(&ar).unwrap());

    assert_eq!(ok(corfs(&[&"info", &url])), ok(corfs(&[&"info", &ar])));
    assert_eq!(ok(corfs(&[&"list", &url])), ok(corfs(&[&"list", &ar])));
    assert_eq!(ok(corfs(&[&"list", &url, &"d"])), "x\ny\nsub/\n");
    assert_eq!(
        ok(corfs(&[&"list", &url, &""])),
        "a.txt\nd/\nempty/\n日本/\n"
    );
    fail(corfs(&[&"list", &url, &"nope"]));
    assert_eq!(ok(corfs(&[&"cat", &url, &"a.txt"])), "hello\n");
    assert!(fail(corfs(&[&"cat", &url, &"missing"])).contains("missing"));
}

/// The full `list` over HTTP walks directories instead of scanning the archive, and
/// must still print the local order: subtrees by `name/`, folded when the archive
/// ignores case (`a.b` before `a`, and `b` before `Z` only then).
#[test]
fn list_over_http_has_the_local_order() {
    let tmp = tempfile::tempdir().unwrap();
    let files = [
        ("Y", "1"),
        ("c", "2"),
        ("Z/f", "3"),
        ("b/f", "4"),
        ("a.b/f", "5"),
        ("a/x", "6"),
        ("a/Q/f", "7"),
        ("a/p/f", "8"),
        ("M/n/f", "9"),
    ];
    for (name, extra) in [("cs", &[][..]), ("ci", &["--ignore-case"][..])] {
        let ar = tmp.path().join(format!("{name}.corfs"));
        let mut args = vec!["--block-size", "64"];
        args.extend_from_slice(extra);
        pack_tree(tmp.path(), &ar, &files, &["a/empty"], &args);
        let local = ok(corfs(&[&"list", &ar]));
        assert_eq!(local.lines().count(), files.len(), "{name}: {local}");
        let url = serve(fs::read(&ar).unwrap());
        assert_eq!(ok(corfs(&[&"list", &url])), local, "{name}");
    }
}

/// A failure as a user sees it: non-zero exit, exactly one `corfs: ...` line on stderr,
/// and nothing that looks like a panic or a backtrace.
fn fails_cleanly(out: Output, what: &str) -> String {
    let err = String::from_utf8_lossy(&out.stderr).into_owned();
    assert!(!out.status.success(), "{what}: exited 0");
    assert!(
        !err.contains("panicked") && !err.contains("backtrace") && !err.contains("RUST_BACKTRACE"),
        "{what}: {err}"
    );
    assert_eq!(err.lines().count(), 1, "{what}: {err:?}");
    assert!(err.starts_with("corfs: "), "{what}: {err:?}");
    err
}

/// CRC-32C (bitwise; the CLI crate has no direct dependency that exposes one), used to
/// re-seal a header after editing it.
fn crc32c(data: &[u8]) -> u32 {
    let mut c = !0u32;
    for &b in data {
        c ^= u32::from(b);
        for _ in 0..8 {
            c = if c & 1 != 0 {
                (c >> 1) ^ 0x82F6_3B78
            } else {
                c >> 1
            };
        }
    }
    !c
}

#[test]
fn foreign_and_future_files_fail_cleanly() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar]));
    let good = fs::read(&ar).unwrap();
    let mut v2 = good.clone();
    v2[8..12].copy_from_slice(&2u32.to_le_bytes());
    let crc = crc32c(&v2[..60]);
    v2[60..64].copy_from_slice(&crc.to_le_bytes());
    let mut zip = b"PK\x03\x04\x14\x00\x00\x00\x00\x00".to_vec();
    zip.resize(100, 0);
    let mut png = b"\x89PNG\r\n\x1a\n\x00\x00\x00\x0dIHDR".to_vec();
    png.resize(100, 0);
    let cases: [(&str, Vec<u8>, &str); 5] = [
        ("v2", v2, "unsupported format version 2"),
        ("zip", zip, "not a CORFS archive"),
        ("png", png, "not a CORFS archive"),
        ("empty", vec![], "truncated"),
        ("63", good[..63].to_vec(), "truncated"),
    ];
    for (name, bytes, want) in cases {
        let f = tmp.path().join(name);
        fs::write(&f, &bytes).unwrap();
        let out_dir = tmp.path().join(format!("out-{name}"));
        let runs: [(&str, Output); 5] = [
            ("info", corfs(&[&"info", &f])),
            ("list", corfs(&[&"list", &f])),
            ("cat", corfs(&[&"cat", &f, &"a.txt"])),
            ("verify", corfs(&[&"verify", &f])),
            ("extract", corfs(&[&"extract", &f, &out_dir])),
        ];
        for (cmd, out) in runs {
            let err = fails_cleanly(out, &format!("{cmd} {name}"));
            assert!(err.contains(want), "{cmd} {name}: {err}");
        }
        assert!(!out_dir.exists(), "extract {name} created its output dir");
    }
}

#[test]
fn user_errors_are_one_line_messages() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar]));
    let packed = fs::read(&ar).unwrap();

    let err = fails_cleanly(corfs(&[&"cat", &ar, &"d/nope"]), "cat missing");
    assert!(
        err.contains("d/nope") && err.contains("no such file"),
        "{err}"
    );
    let err = fails_cleanly(corfs(&[&"list", &ar, &"nope/deeper"]), "list missing");
    assert!(
        err.contains("nope/deeper") && err.contains("no such directory"),
        "{err}"
    );
    // Listing a file as a directory is the same user error.
    let err = fails_cleanly(corfs(&[&"list", &ar, &"a.txt"]), "list file");
    assert!(err.contains("no such directory"), "{err}");

    // Extract into a non-empty directory: refused, and the directory is untouched.
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    fs::write(out.join("keep.txt"), b"mine").unwrap();
    let err = fails_cleanly(corfs(&[&"extract", &ar, &out]), "extract non-empty");
    assert!(err.contains("not empty"), "{err}");
    let names: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["keep.txt"]);
    assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"mine");

    // Pack onto an existing archive: refused, the archive is unchanged, no temp files.
    let err = fails_cleanly(corfs(&[&"pack", &src, &ar]), "pack existing");
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(fs::read(&ar).unwrap(), packed);
    let tmp_names: Vec<_> = fs::read_dir(tmp.path())
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .filter(|n| n.contains("corfs-tmp"))
        .collect();
    assert!(tmp_names.is_empty(), "{tmp_names:?}");

    // Corrupt file data (first data byte): verify names the file and the CRC.
    let mut bad = packed.clone();
    bad[data_of_a_txt(&packed)] ^= 1;
    let bad_ar = tmp.path().join("bad.corfs");
    fs::write(&bad_ar, &bad).unwrap();
    let err = fails_cleanly(corfs(&[&"verify", &bad_ar]), "verify corrupt");
    assert!(err.contains("CRC") && err.contains("a.txt"), "{err}");
    // Corrupt the root table (right after the header, where `pack` puts it): every
    // command fails at open.
    let mut bad = packed.clone();
    bad[64] ^= 1;
    fs::write(&bad_ar, &bad).unwrap();
    for cmd in ["info", "verify", "list"] {
        fails_cleanly(corfs(&[&cmd, &bad_ar]), cmd);
    }
}

/// An I/O error should say which path it is about; a bare "No such file or directory"
/// leaves the user guessing between the archive, the source and the destination.
#[test]
fn io_errors_name_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let missing = tmp.path().join("missing.corfs");
    let err = fails_cleanly(corfs(&[&"info", &missing]), "info missing archive");
    assert!(err.contains("missing.corfs"), "{err}");
    let err = fails_cleanly(
        corfs(&[
            &"pack",
            &tmp.path().join("nosrc"),
            &tmp.path().join("x.corfs"),
        ]),
        "pack missing source",
    );
    assert!(err.contains("nosrc"), "{err}");
    let err = fails_cleanly(
        corfs(&[&"pack", &src, &tmp.path().join("nodir/x.corfs")]),
        "pack into missing directory",
    );
    assert!(err.contains("nodir"), "{err}");
}

#[test]
fn ignore_case_pack_and_info() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    fs::create_dir_all(src.join("Map/Osaka")).unwrap();
    fs::write(src.join("Map/Osaka/ROADS.SHP"), "shp").unwrap();
    let ar = tmp.path().join("f.corfs");
    ok(corfs(&[&"pack", &src, &ar, &"--ignore-case"]));
    assert!(ok(corfs(&[&"info", &ar])).contains("case:          insensitive"));
    assert_eq!(ok(corfs(&[&"cat", &ar, &"MAP/osaka/roads.shp"])), "shp");
    // Paths are stored in lower case: the original spelling is not kept.
    assert_eq!(ok(corfs(&[&"list", &ar, &"MAP"])), "osaka/\n");
    assert_eq!(ok(corfs(&[&"list", &ar])), "map/osaka/roads.shp\n");
    let url = serve(fs::read(&ar).unwrap());
    assert_eq!(ok(corfs(&[&"list", &url])), "map/osaka/roads.shp\n");
    assert_eq!(ok(corfs(&[&"cat", &url, &"map/OSAKA/roads.shp"])), "shp");
    let out = tmp.path().join("out");
    ok(corfs(&[&"extract", &ar, &out]));
    let names: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["map"]);
    let plain = tmp.path().join("p.corfs");
    ok(corfs(&[&"pack", &src, &plain]));
    assert!(ok(corfs(&[&"info", &plain])).contains("case:          sensitive"));
    fails_cleanly(
        corfs(&[&"cat", &plain, &"map/osaka/roads.shp"]),
        "cat folded",
    );
}

/// `--ignore-case` writes what a case-sensitive pack of the same folder with its names
/// in lower case writes, but for the header's flags and its CRC: the paths are
/// folded, and nothing else differs (spec/format.md 6.4).
#[test]
fn ignore_case_is_the_lower_case_tree() {
    let tmp = tempfile::tempdir().unwrap();
    let files = [
        ("Map/Osaka/ROADS.SHP", "shp"),
        ("Map/Osaka/roads.dbf", "dbf"),
        ("Map/Kyoto/Roads.shp", "shp"),
        ("README.md", "readme"),
        ("a-B/C.txt", "c"),
        ("Ａ全角/É.txt", "non-ASCII letters stay as they are"),
        ("aB0/x", ""),
    ];
    let (mixed, lower) = (tmp.path().join("mixed"), tmp.path().join("lower"));
    for (root, fold) in [(&mixed, false), (&lower, true)] {
        for (p, d) in files {
            let p = if fold {
                p.to_ascii_lowercase()
            } else {
                p.into()
            };
            let p = root.join(p);
            fs::create_dir_all(p.parent().unwrap()).unwrap();
            fs::write(p, d).unwrap();
        }
        fs::create_dir_all(root.join(if fold { "empty/dir" } else { "Empty/DIR" })).unwrap();
    }
    let (ci, cs) = (tmp.path().join("ci.corfs"), tmp.path().join("cs.corfs"));
    let small = ["--block-size", "64"];
    ok(corfs(&[
        &"pack",
        &mixed,
        &ci,
        &"--ignore-case",
        &small[0],
        &small[1],
    ]));
    ok(corfs(&[&"pack", &lower, &cs, &small[0], &small[1]]));
    let (ci, cs) = (fs::read(&ci).unwrap(), fs::read(&cs).unwrap());
    assert_eq!(ci.len(), cs.len());
    // Header bytes 12..16 are the flags (bit 0: case-insensitive), 60..64 its CRC.
    let differ: Vec<usize> = (0..ci.len()).filter(|&i| ci[i] != cs[i]).collect();
    assert!(!differ.is_empty());
    assert!(
        differ
            .iter()
            .all(|i| (12..16).contains(i) || (60..64).contains(i)),
        "{differ:?}"
    );
    assert_eq!(ci[12] & 1, 1);
    assert_eq!(cs[12] & 1, 0);
}

/// Packs `files` (path, contents) and `dirs` into a new archive at `ar`, with `extra`
/// `pack` options.
fn pack_tree(tmp: &Path, ar: &Path, files: &[(&str, &str)], dirs: &[&str], extra: &[&str]) {
    let src = tmp.join(format!("src-{}", ar.file_stem().unwrap().to_string_lossy()));
    fs::create_dir(&src).unwrap();
    for (p, d) in files {
        let p = src.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, d).unwrap();
    }
    for d in dirs {
        fs::create_dir_all(src.join(d)).unwrap();
    }
    let mut args: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"pack", &src, &ar];
    for e in extra {
        args.push(e);
    }
    ok(corfs(&args));
}

#[test]
fn diff_output_summary_and_exit_status() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    let old = [("keep", "k"), ("gone", "g"), ("d/mod", "1"), ("swap", "f")];
    pack_tree(tmp.path(), &a, &old, &["old-empty"], &[]);
    pack_tree(
        tmp.path(),
        &b,
        &[("keep", "k"), ("new", "n"), ("d/mod", "22"), ("swap/x", "")],
        &["new-empty"],
        &["--block-size", "1", "--dedup", "archive"],
    );
    let out = corfs(&[&"diff", &a, &b]);
    assert_eq!(out.status.code(), Some(1));
    // Key order: root files, then subtrees, then root directories.
    assert_eq!(
        String::from_utf8(out.stdout).unwrap(),
        "- gone\n+ new\n- swap\nM d/mod\n+ swap/x\n+ new-empty/\n- old-empty/\n+ swap/\n"
    );
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "4 added, 3 removed, 1 modified\n"
    );

    // The same contents in another layout: identical.
    let c = tmp.path().join("c.corfs");
    let layout = ["--block-size", "1", "--dedup", "directory"];
    pack_tree(tmp.path(), &c, &old, &["old-empty"], &layout);
    let out = corfs(&[&"diff", &a, &c, &"--exact"]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "identical\n");
}

#[test]
fn diff_ignore_case_spellings_and_mixed_modes() {
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    let ic = ["--ignore-case"];
    pack_tree(tmp.path(), &a, &[("Map/ROADS.SHP", "s")], &[], &ic);
    pack_tree(tmp.path(), &b, &[("Map/roads.shp", "s")], &[], &ic);
    // Both store `map/roads.shp`: another spelling of the input is no change.
    let out = corfs(&[&"diff", &a, &b]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    assert_eq!(String::from_utf8(out.stderr).unwrap(), "identical\n");
    let c = tmp.path().join("c.corfs");
    pack_tree(tmp.path(), &c, &[("MAP/Roads.SHP", "t")], &[], &ic);
    let out = corfs(&[&"diff", &a, &c]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "M map/roads.shp\n");
    assert_eq!(
        String::from_utf8(out.stderr).unwrap(),
        "0 added, 0 removed, 1 modified\n"
    );

    let plain = tmp.path().join("plain.corfs");
    pack_tree(tmp.path(), &plain, &[("Map/ROADS.SHP", "s")], &[], &[]);
    let out = corfs(&[&"diff", &a, &plain]);
    assert_eq!(out.status.code(), Some(2));
    assert!(out.stdout.is_empty());
    let err = fails_cleanly(out, "diff across case modes");
    assert!(err.contains("--ignore-case"), "{err}");
}

/// Equal length and CRC-32C, different bytes: the default (index-only) comparison
/// cannot see the difference; `--exact` does.
#[test]
fn diff_exact_catches_a_crc_collision() {
    // Found by a birthday search over "v%07d".
    let (x, y) = ("v1371838", "v2000402");
    assert_eq!(crc32c(x.as_bytes()), crc32c(y.as_bytes()));
    let tmp = tempfile::tempdir().unwrap();
    let (a, b) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    pack_tree(tmp.path(), &a, &[("f", x)], &[], &[]);
    pack_tree(tmp.path(), &b, &[("f", y)], &[], &[]);
    ok(corfs(&[&"verify", &b]));
    let out = corfs(&[&"diff", &a, &b]);
    assert_eq!(out.status.code(), Some(0));
    assert!(out.stdout.is_empty());
    let out = corfs(&[&"diff", &a, &b, &"--exact"]);
    assert_eq!(out.status.code(), Some(1));
    assert_eq!(String::from_utf8(out.stdout).unwrap(), "M f\n");
}

#[test]
fn diff_errors_exit_2_and_name_the_path() {
    let tmp = tempfile::tempdir().unwrap();
    let a = tmp.path().join("a.corfs");
    pack_tree(tmp.path(), &a, &[("f", "x")], &[], &[]);
    let missing = tmp.path().join("missing.corfs");
    for (x, y) in [(&a, &missing), (&missing, &a)] {
        let out = corfs(&[&"diff", x, y]);
        assert_eq!(out.status.code(), Some(2));
        let err = fails_cleanly(out, "diff with a missing archive");
        assert!(err.contains("missing.corfs"), "{err}");
    }
    // Local archives only: a URL is taken as a (missing) file name.
    let out = corfs(&[&"diff", &a, &"http://127.0.0.1:1/x.corfs"]);
    assert_eq!(out.status.code(), Some(2));
}

#[test]
fn diff_broken_pipe_is_quiet() {
    let tmp = tempfile::tempdir().unwrap();
    // ~330 KB of output: more than a pipe buffer, so `diff` must hit EPIPE.
    let names: Vec<String> = (0..3000)
        .map(|i| format!("{}{i}", "n".repeat(100)))
        .collect();
    let files: Vec<(&str, &str)> = names.iter().map(|n| (n.as_str(), "")).collect();
    let (a, b) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    pack_tree(tmp.path(), &a, &[], &[], &[]);
    pack_tree(tmp.path(), &b, &files, &[], &[]);
    let mut child = Command::new(env!("CARGO_BIN_EXE_corfs"))
        .args(["diff".as_ref(), a.as_os_str(), b.as_os_str()])
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .unwrap();
    drop(child.stdout.take());
    let out = child.wait_with_output().unwrap();
    // A difference was being written when the pipe closed.
    assert_eq!(out.status.code(), Some(1));
    assert!(
        out.stderr.is_empty(),
        "{}",
        String::from_utf8_lossy(&out.stderr)
    );
}

fn stderr_of(out: &Output) -> String {
    String::from_utf8_lossy(&out.stderr).into_owned()
}

/// The last line of `--progress`. Stderr is a pipe here, not a terminal, so lines are
/// appended rather than rewritten with '\r'.
fn final_progress(err: &str) -> &str {
    assert!(!err.contains('\r') && err.ends_with('\n'), "{err:?}");
    err.lines().last().unwrap()
}

#[test]
fn extract_subtree_progress_and_index_bytes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");

    // --progress: a progress line on stderr ending with the final counts; stdout as without.
    let out = corfs(&[&"pack", &src, &ar, &"--progress"]);
    let err = stderr_of(&out);
    let s = ok(out);
    assert!(s.contains("files:         5"), "{s}");
    // Packing does not count the tree ahead, so there is no total.
    assert_eq!(final_progress(&err), "5 files, 13 bytes");
    let plain = tmp.path().join("plain.corfs");
    let out = corfs(&[&"pack", &src, &plain]);
    assert_eq!(stderr_of(&out), "", "no progress without the flag");
    assert_eq!(fs::read(&ar).unwrap(), fs::read(&plain).unwrap());

    let s = ok(corfs(&[&"info", &ar]));
    let line = s.lines().find(|l| l.starts_with("index bytes:")).unwrap();
    let pack_line = ok(corfs(&[&"pack", &src, &tmp.path().join("again.corfs")]));
    assert!(pack_line.contains(line), "{s}\n{pack_line}");

    let out = corfs(&[&"verify", &ar, &"--progress"]);
    let err = stderr_of(&out);
    assert_eq!(ok(out), "ok: 5 files\n");
    assert_eq!(final_progress(&err), "5/5 files, 13 bytes");

    // A subtree, with paths relative to it (a trailing '/' is accepted).
    let sub = tmp.path().join("sub");
    let out = corfs(&[&"extract", &ar, &sub, &"d/", &"--progress"]);
    let err = stderr_of(&out);
    assert_eq!(ok(out), "extracted 3 files\n");
    assert_eq!(final_progress(&err), "3 files, 5 bytes");
    assert_eq!(fs::read_to_string(sub.join("x")).unwrap(), "x");
    assert_eq!(fs::read_to_string(sub.join("sub/z")).unwrap(), "zzz");
    assert_eq!(fs::read_dir(&sub).unwrap().count(), 3);
    let jp = tmp.path().join("jp");
    assert_eq!(
        ok(corfs(&[&"extract", &ar, &jp, &"日本"])),
        "extracted 1 files\n"
    );
    assert_eq!(fs::read_to_string(jp.join("語")).unwrap(), "jp");
    let e = tmp.path().join("e");
    assert_eq!(
        ok(corfs(&[&"extract", &ar, &e, &"empty"])),
        "extracted 0 files\n"
    );
    assert!(e.is_dir());

    // The whole archive with progress: the header's count as the total.
    let all = tmp.path().join("all");
    let out = corfs(&[&"extract", &ar, &all, &"--progress"]);
    assert_eq!(final_progress(&stderr_of(&out)), "5/5 files, 13 bytes");
    assert_eq!(ok(out), "extracted 5 files\n");

    for (dir, why) in [("a.txt", "not a directory"), ("nope", "no such directory")] {
        let out_dir = tmp.path().join(format!("x-{dir}"));
        let err = fail(corfs(&[&"extract", &ar, &out_dir, &dir]));
        assert_eq!(err, format!("corfs: {dir}: {why}\n"));
        assert!(!out_dir.exists());
    }
}

#[test]
fn merge_joins_archives_with_paths_kept() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (a, b, c) = (t.join("a.corfs"), t.join("b.corfs"), t.join("c.corfs"));
    pack_tree(
        t,
        &a,
        &[("tiles/1/a.png", "A"), ("top", "t")],
        &["tiles/9"],
        &[],
    );
    pack_tree(t, &b, &[("tiles/2/b.png", "B")], &[], &[]);
    pack_tree(t, &c, &[], &[], &[]);
    let m = t.join("m.corfs");
    let out = corfs(&[
        &"merge",
        &a,
        &b,
        &c,
        &"-o",
        &m,
        &"--dedup",
        &"archive",
        &"--progress",
    ]);
    assert_eq!(final_progress(&stderr_of(&out)), "3/3 files, 3 bytes");
    let s = ok(out);
    assert!(s.contains("files:         3"), "{s}");
    assert_eq!(
        ok(corfs(&[&"list", &m])),
        "top\ntiles/1/a.png\ntiles/2/b.png\n"
    );
    assert_eq!(ok(corfs(&[&"list", &m, &"tiles"])), "1/\n2/\n9/\n");
    ok(corfs(&[&"verify", &m]));
    // The same as packing the union.
    let u = t.join("u.corfs");
    pack_tree(
        t,
        &u,
        &[("tiles/1/a.png", "A"), ("top", "t"), ("tiles/2/b.png", "B")],
        &["tiles/9"],
        &["--dedup", "archive"],
    );
    assert_eq!(fs::read(&m).unwrap(), fs::read(&u).unwrap());

    // Errors: one line, exit 1, nothing written.
    let x = t.join("x.corfs");
    let err = fail(corfs(&[&"merge", &a, &a, &"-o", &x]));
    assert!(
        err.starts_with("corfs: ") && err.contains("a file in both"),
        "{err}"
    );
    let ci = t.join("ci.corfs");
    pack_tree(t, &ci, &[("q", "q")], &[], &["--ignore-case"]);
    let err = fail(corfs(&[&"merge", &a, &ci, &"-o", &x]));
    assert!(err.contains("different case modes"), "{err}");
    assert!(!x.exists());
    let err = fail(corfs(&[&"merge", &"-o", &x]));
    assert!(err.contains("required"), "{err}");
}
