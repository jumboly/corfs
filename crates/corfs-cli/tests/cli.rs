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

// ---- Collections ------------------------------------------------------------------------

/// Serves the files under `root` with `Range` support on 127.0.0.1 (200 with the whole
/// file without `Range`, 404 for others), one request per connection; returns the base
/// URL, ending in `/`. Queries are ignored, so tests can check that a manifest's query
/// reaches its archives' URLs harmlessly.
fn serve_dir(root: std::path::PathBuf) -> String {
    use std::io::{BufRead, BufReader, Write};
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    let addr = listener.local_addr().unwrap();
    std::thread::spawn(move || {
        for mut stream in listener.incoming().flatten() {
            let mut range = None;
            let mut target = String::new();
            let mut r = BufReader::new(stream.try_clone().unwrap());
            let mut line = String::new();
            while r.read_line(&mut line).unwrap_or(0) > 0 && line != "\r\n" {
                if let Some(t) = line.strip_prefix("GET ") {
                    target = t.split(' ').next().unwrap().to_owned();
                }
                if let Some(v) = line.to_ascii_lowercase().strip_prefix("range: bytes=") {
                    let (a, b) = v.trim().split_once('-').unwrap();
                    range = Some((a.parse::<usize>().unwrap(), b.parse::<usize>().unwrap()));
                }
                line.clear();
            }
            let path = target.split('?').next().unwrap().trim_start_matches('/');
            let Ok(data) = fs::read(root.join(path)) else {
                let _ = stream.write_all(
                    b"HTTP/1.1 404 Not Found\r\nConnection: close\r\nContent-Length: 0\r\n\r\n",
                );
                continue;
            };
            // A plain GET (a manifest's) is answered whole with 200, as by a static
            // host that does not serve ranges of a compressed response.
            let Some((a, b)) = range else {
                let head = format!(
                    "HTTP/1.1 200 OK\r\nConnection: close\r\nContent-Length: {}\r\n\r\n",
                    data.len()
                );
                let _ = stream.write_all(head.as_bytes());
                let _ = stream.write_all(&data);
                continue;
            };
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
    format!("http://{addr}/")
}

/// spec/collection.md §11.1, with regions that do not overlap: `base-v1.corfs` holds
/// Tokyo and Kyoto (two rows name it), and a newer Osaka lies in a subdirectory.
fn osaka(t: &Path) -> (std::path::PathBuf, std::path::PathBuf) {
    let base = t.join("base-v1.corfs");
    pack_tree(
        t,
        &base,
        &[
            ("map/kanto/tokyo/roads.shp", "tokyo"),
            ("map/kinki/kyoto/roads.shp", "kyoto"),
        ],
        &[],
        &[],
    );
    fs::create_dir(t.join("sub")).unwrap();
    let region = t.join("sub").join("osaka-v2.corfs");
    pack_tree(
        t,
        &region,
        &[
            ("map/kinki/osaka/roads.shp", "new roads"),
            ("map/kinki/osaka/rail.shp", "rail"),
        ],
        &[],
        &[],
    );
    (base, region)
}

/// The rows of [`osaka`], as `collection create` arguments.
fn osaka_rows(base: &Path, region: &Path) -> [String; 3] {
    let row = |p: &str, a: &Path| format!("{p}={}", a.display());
    [
        row("map/kinki/osaka", region),
        row("map/kanto/tokyo", base),
        row("map/kinki/kyoto", base),
    ]
}

#[test]
fn collection_create_check_and_read() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (base, region) = osaka(t);
    let m = t.join("m.corfs.json");
    let [r_osaka, r_tokyo, r_kyoto] = osaka_rows(&base, &region);
    let s = ok(corfs(&[
        &"collection",
        &"create",
        &m,
        &r_osaka,
        &r_tokyo,
        &r_kyoto,
    ]));
    assert_eq!(s, "rows:          3\narchives:      2\n");
    let text = fs::read_to_string(&m).unwrap();
    // The reference into the subdirectory is written with '/' on every OS.
    assert!(
        text.contains(r#""archive": "sub/osaka-v2.corfs""#),
        "{text}"
    );
    let parsed = corfs::collection::Manifest::parse(text.as_bytes()).unwrap();
    assert_eq!(parsed.rows[0].path, "map/kanto/tokyo", "canonical order");
    assert_eq!(parsed.rows[0].size, fs::metadata(&base).unwrap().len());
    assert_eq!(parsed.to_json(), text);
    // The library opens and reads it.
    let a = corfs::Archive::open_collection_mapped(&m).unwrap();
    assert_eq!(
        a.get("map/kinki/osaka/roads.shp")
            .unwrap()
            .unwrap()
            .as_ref(),
        b"new roads"
    );
    assert_eq!(a.get("map/kinki/osaka/old.shp").unwrap(), None);

    // Same rows in another order, from a file (CRLF, a blank line) or stdin, relative
    // to the working directory: the same bytes.
    let m2 = t.join("m2.corfs.json");
    ok(corfs(&[
        &"collection",
        &"create",
        &m2,
        &r_kyoto,
        &r_tokyo,
        &r_osaka,
    ]));
    assert_eq!(fs::read(&m2).unwrap(), text.as_bytes());
    let list = t.join("rows.tsv");
    fs::write(
        &list,
        format!(
            "map/kinki/osaka\t{}\r\n\r\nmap/kanto/tokyo\t{}\r\nmap/kinki/kyoto\t{}\n",
            region.display(),
            base.display(),
            base.display()
        ),
    )
    .unwrap();
    let m3 = t.join("m3.corfs.json");
    ok(corfs(&[
        &"collection",
        &"create",
        &m3,
        &"--rows-from",
        &list,
    ]));
    assert_eq!(fs::read(&m3).unwrap(), text.as_bytes());
    let out = Command::new(env!("CARGO_BIN_EXE_corfs"))
        .current_dir(t)
        .args(["collection", "create", "m4.corfs.json"])
        .args([
            "map/kanto/tokyo=base-v1.corfs",
            "map/kinki/kyoto=base-v1.corfs",
        ])
        .args(["--rows-from", "-"])
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .spawn()
        .and_then(|mut c| {
            use std::io::Write;
            c.stdin
                .take()
                .unwrap()
                .write_all(b"map/kinki/osaka\tsub/osaka-v2.corfs\n")?;
            c.wait_with_output()
        })
        .unwrap();
    ok(out);
    assert_eq!(fs::read(t.join("m4.corfs.json")).unwrap(), text.as_bytes());

    // Reading commands take the manifest.
    let s = ok(corfs(&[&"info", &m]));
    assert_eq!(
        s,
        "collection:    3 rows, 2 archives\ncase:          sensitive\n\
         row:           \"map/kanto/tokyo\" -> base-v1.corfs\n\
         row:           \"map/kinki/kyoto\" -> base-v1.corfs\n\
         row:           \"map/kinki/osaka\" -> sub/osaka-v2.corfs\n"
    );
    assert_eq!(ok(corfs(&[&"list", &m, &""])), "map/\n");
    assert_eq!(ok(corfs(&[&"list", &m, &"map"])), "kanto/\nkinki/\n");
    assert_eq!(ok(corfs(&[&"list", &m, &"map/kinki"])), "kyoto/\nosaka/\n");
    assert_eq!(
        ok(corfs(&[&"list", &m, &"map/kinki/osaka"])),
        "rail.shp\nroads.shp\n"
    );
    assert_eq!(
        ok(corfs(&[&"cat", &m, &"map/kinki/osaka/roads.shp"])),
        "new roads"
    );
    assert_eq!(
        ok(corfs(&[&"cat", &m, &"map/kinki/kyoto/roads.shp"])),
        "kyoto"
    );
    assert!(fail(corfs(&[&"cat", &m, &"map/kinki/osaka/old.shp"])).contains("no such file"));

    // Whole-archive commands refuse it, saying why.
    let out_dir = t.join("out");
    let runs: [(&str, Output); 6] = [
        ("list", corfs(&[&"list", &m])),
        ("verify", corfs(&[&"verify", &m])),
        ("extract", corfs(&[&"extract", &m, &out_dir])),
        ("diff", corfs(&[&"diff", &base, &m])),
        ("merge", corfs(&[&"merge", &m, &"-o", &t.join("x.corfs")])),
        ("check", corfs(&[&"collection", &"check", &m, &"--full"])),
    ];
    for (cmd, out) in runs {
        if cmd == "check" {
            assert_eq!(ok(out), "ok: 3 rows, 2 archives, 4 files verified\n");
            continue;
        }
        let err = fails_cleanly(out, cmd);
        assert!(err.contains("a collection manifest"), "{cmd}: {err}");
    }
    assert!(!out_dir.exists());
    assert_eq!(
        ok(corfs(&[&"collection", &"check", &m])),
        "ok: 3 rows, 2 archives\n"
    );

    // Over HTTP, with a query string carried to the archives.
    let url = format!("{}m.corfs.json?sig=1", serve_dir(t.to_owned()));
    assert_eq!(ok(corfs(&[&"info", &url])), ok(corfs(&[&"info", &m])));
    assert_eq!(
        ok(corfs(&[&"list", &url, &"map/kinki/osaka"])),
        "rail.shp\nroads.shp\n"
    );
    assert_eq!(
        ok(corfs(&[&"cat", &url, &"map/kinki/osaka/roads.shp"])),
        "new roads"
    );
    assert_eq!(
        ok(corfs(&[&"collection", &"check", &url])),
        "ok: 3 rows, 2 archives\n"
    );
    assert!(fail(corfs(&[&"collection", &"check", &url, &"--full"])).contains("local"));
}

#[test]
fn collection_create_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (base, region) = osaka(t);
    let ci = t.join("ci.corfs");
    pack_tree(t, &ci, &[("q", "q")], &[], &["--ignore-case"]);
    let spaced = t.join("a b.corfs");
    fs::copy(&base, &spaced).unwrap();
    let not_corfs = t.join("text.corfs");
    fs::write(
        &not_corfs,
        "not an archive, but long enough for a header ".repeat(3),
    )
    .unwrap();
    let inner = t.join("inner");
    fs::create_dir(&inner).unwrap();
    let tsv = t.join("bad.tsv");
    fs::write(&tsv, "x\ty.corfs\nno tab here\n").unwrap();
    let m = t.join("m.corfs.json");
    let row = |p: &str, a: &Path| format!("{p}={}", a.display());
    let cases: Vec<(Vec<String>, &Path, &str)> = vec![
        (
            vec![row("", &base)],
            &inner,
            "not in the manifest's directory",
        ),
        (vec![row("", &spaced)], t, "cannot be written in a manifest"),
        (vec![row("map", &base), row("q", &ci)], t, "--ignore-case"),
        (vec![row("a//b", &base)], t, "not a valid archive path"),
        (vec![row("/a", &base)], t, "not a valid archive path"),
        (vec![row("", &t.join("missing.corfs"))], t, "missing.corfs"),
        (vec![row("", &not_corfs)], t, "not a CORFS archive"),
        (vec!["no-equals-sign".into()], t, "PATH=ARCHIVE"),
        (vec!["x=".into()], t, "PATH=ARCHIVE"),
        (vec![], t, "no rows"),
        (vec![row("a", &base), row("a", &region)], t, "same path"),
        // Rows that overlap (spec/collection.md §6), the root row included.
        (
            vec![row("", &base), row("map/kinki/osaka", &region)],
            t,
            "must not overlap",
        ),
        (
            vec![row("map/kinki", &base), row("map/kinki/osaka", &region)],
            t,
            "must not overlap",
        ),
        (
            vec!["--rows-from".into(), tsv.display().to_string()],
            t,
            "line 2",
        ),
    ];
    for (args, dir, want) in cases {
        let out_m = dir.join("m.corfs.json");
        let mut a: Vec<&dyn AsRef<std::ffi::OsStr>> = vec![&"collection", &"create", &out_m];
        for x in &args {
            a.push(x);
        }
        let err = fails_cleanly(corfs(&a), &format!("{args:?}"));
        assert!(err.contains(want), "{args:?}: {err}");
        assert!(!out_m.exists(), "{args:?} wrote a manifest");
    }
    // An existing manifest is not replaced (as `pack` does not replace an archive).
    fs::write(&m, "keep").unwrap();
    let err = fails_cleanly(
        corfs(&[&"collection", &"create", &m, &row("", &base)]),
        "exists",
    );
    assert!(err.contains("already exists"), "{err}");
    assert_eq!(fs::read_to_string(&m).unwrap(), "keep");
    // A row whose archive has nothing below it: written, with a warning.
    let empty = t.join("empty.corfs");
    pack_tree(t, &empty, &[], &[], &[]);
    let hollow = t.join("hollow.corfs.json");
    let out = corfs(&[
        &"collection",
        &"create",
        &hollow,
        &row("map/kinki/nara", &empty),
    ]);
    let err = stderr_of(&out);
    ok(out);
    assert!(
        err.contains("warning: row \"map/kinki/nara\"") && err.contains("nothing"),
        "{err}"
    );
    // A mistyped row path leaves the archive's contents outside its row: refused.
    let typo = t.join("typo.corfs.json");
    let err = fail(corfs(&[
        &"collection",
        &"create",
        &typo,
        &row("map/kinki/osak", &region),
    ]));
    assert!(
        err.contains("outside its rows") && err.contains("\"map/kinki/osaka\""),
        "{err}"
    );
    assert!(!typo.exists());
}

/// Ignoring case, `collection create` writes the row paths in lower case (a
/// case-insensitive manifest allows no upper case in them), and the archive
/// references as given.
#[test]
fn collection_create_ignoring_case_writes_lower_case_paths() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (kyoto, region) = (t.join("Kyoto.corfs"), t.join("Region.corfs"));
    let ic = ["--ignore-case"];
    pack_tree(t, &kyoto, &[("Map/Kyoto/README", "r")], &[], &ic);
    pack_tree(t, &region, &[("Map/Osaka/Roads.shp", "new")], &[], &ic);
    let m = t.join("m.corfs.json");
    let row = |p: &str, a: &Path| format!("{p}={}", a.display());
    ok(corfs(&[
        &"collection",
        &"create",
        &m,
        &row("MAP/KYOTO", &kyoto),
        &row("MAP/Osaka", &region),
    ]));
    let parsed = corfs::collection::Manifest::parse(&fs::read(&m).unwrap()).unwrap();
    assert!(parsed.case_insensitive);
    let rows: Vec<(&str, &str)> = parsed
        .rows
        .iter()
        .map(|r| (r.path.as_str(), r.archive.as_str()))
        .collect();
    assert_eq!(
        rows,
        [("map/kyoto", "Kyoto.corfs"), ("map/osaka", "Region.corfs")]
    );
    let a = corfs::Archive::open_collection_mapped(&m).unwrap();
    assert_eq!(
        a.get("Map/OSAKA/roads.SHP").unwrap().as_deref(),
        Some(&b"new"[..])
    );
    assert!(ok(corfs(&[&"info", &m])).contains("lower case"));
    // Rows that overlap only when case is ignored.
    let err = fails_cleanly(
        corfs(&[
            &"collection",
            &"create",
            &t.join("m2.corfs.json"),
            &row("Map", &kyoto),
            &row("map/osaka", &region),
        ]),
        "overlap ignoring case",
    );
    assert!(err.contains("must not overlap"), "{err}");
}

#[test]
fn collection_check_catches_missing_and_mismatched_archives() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (base, region) = osaka(t);
    let m = t.join("m.corfs.json");
    let [r_osaka, r_tokyo, r_kyoto] = osaka_rows(&base, &region);
    ok(corfs(&[
        &"collection",
        &"create",
        &m,
        &r_tokyo,
        &r_osaka,
        &r_kyoto,
    ]));
    let text = fs::read_to_string(&m).unwrap();
    let check = |m: &Path| corfs(&[&"collection", &"check", &m]);
    // Edits of the manifest: the archives stay, the rows no longer match them.
    let crc = corfs::Archive::open_mapped(&region)
        .unwrap()
        .header()
        .unwrap()
        .root
        .crc32c;
    let edits = [
        (
            format!("\"root_crc32c\": {crc}"),
            format!("\"root_crc32c\": {}", crc ^ 1),
            "sub/osaka-v2.corfs (row \"map/kinki/osaka\")",
            "root CRC-32C",
        ),
        (
            "\"case_insensitive\": false".into(),
            "\"case_insensitive\": true".into(),
            "base-v1.corfs (rows \"map/kanto/tokyo\", \"map/kinki/kyoto\")",
            "case-sensitive, the manifest says case-insensitive",
        ),
    ];
    for (i, (from, to, which, why)) in edits.iter().enumerate() {
        let e = t.join(format!("e{i}.corfs.json"));
        assert!(text.contains(from.as_str()));
        fs::write(&e, text.replace(from.as_str(), to)).unwrap();
        let err = fail(check(&e));
        assert!(
            err.contains(&format!("corfs: {which}: ")) && err.contains(why),
            "{err}"
        );
        assert!(err.contains("archives failed the check"), "{err}");
    }
    // Another archive in place of the region (another size), and the base gone: both
    // reported in one run.
    fs::rename(&region, t.join("old-region.corfs")).unwrap();
    let other = t.join("other.corfs");
    pack_tree(
        t,
        &other,
        &[("map/kinki/osaka/x", "a longer file")],
        &[],
        &[],
    );
    fs::rename(&other, &region).unwrap();
    fs::rename(&base, t.join("gone.corfs")).unwrap();
    let err = fail(check(&m));
    assert!(err.contains("its size is"), "{err}");
    assert!(
        err.contains("base-v1.corfs (rows \"map/kanto/tokyo\", \"map/kinki/kyoto\"): "),
        "{err}"
    );
    assert!(err.contains("2 of 2 archives failed the check"), "{err}");
    // A reading command fails on first use of the missing archive, not with "no file".
    let err = fails_cleanly(
        corfs(&[&"cat", &m, &"map/kinki/kyoto/roads.shp"]),
        "cat missing",
    );
    assert!(err.contains("base-v1.corfs"), "{err}");
}

/// spec/collection.md §6: an archive may hold only what is below the rows that name
/// it, and the directories leading there. `create` refuses one that holds more (and
/// leaves no manifest), and `check` refuses a manifest written any other way, naming
/// at most five entries.
#[test]
fn collection_create_and_check_reject_entries_outside_their_rows() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    // The old way of §11.1: one archive for everything, Osaka's old version included,
    // with Osaka's row now naming a new archive.
    let base = t.join("base-v1.corfs");
    pack_tree(
        t,
        &base,
        &[
            ("map/kinki/osaka/roads.shp", "old roads"),
            ("map/kinki/osaka/old.shp", "old"),
            ("map/kinki/kyoto/roads.shp", "kyoto"),
        ],
        &[],
        &[],
    );
    let region = t.join("osaka-v2.corfs");
    pack_tree(
        t,
        &region,
        &[
            ("map/kinki/osaka/roads.shp", "new roads"),
            ("map/kinki/osaka/rail.shp", "rail"),
        ],
        &[],
        &[],
    );
    let row = |p: &str, a: &Path| format!("{p}={}", a.display());
    let m = t.join("m.corfs.json");
    let err = fail(corfs(&[
        &"collection",
        &"create",
        &m,
        &row("map/kinki/kyoto", &base),
        &row("map/kinki/osaka", &region),
    ]));
    assert!(
        err.contains("base-v1.corfs (row \"map/kinki/kyoto\"): it holds entries outside its rows")
            && err.contains(": \"map/kinki/osaka\"\n"),
        "{err}"
    );
    assert!(!m.exists(), "a refused create leaves no manifest");

    // The same rows written by hand: check reports the entries outside the rows.
    let row_of = |p: &str, a: &Path| {
        let h = *corfs::Archive::open_mapped(a).unwrap().header().unwrap();
        corfs::collection::Row {
            path: p.to_owned(),
            archive: a.file_name().unwrap().to_string_lossy().into_owned(),
            size: h.archive_length,
            root_crc32c: h.root.crc32c,
        }
    };
    let write = |rows: Vec<corfs::collection::Row>| {
        let text = corfs::collection::Manifest {
            case_insensitive: false,
            rows,
        }
        .to_json();
        fs::write(&m, text).unwrap();
    };
    write(vec![
        row_of("map/kinki/kyoto", &base),
        row_of("map/kinki/osaka", &region),
    ]);
    let err = fail(corfs(&[&"collection", &"check", &m]));
    assert!(err.contains("outside its rows"), "{err}");
    assert!(err.contains("\"map/kinki/osaka\""), "{err}");
    assert!(err.contains("1 of 2 archives failed the check"), "{err}");

    // Many entries outside: five are named, and the rest is said to exist.
    let many = t.join("many.corfs");
    let files: Vec<(String, &str)> = (0..8)
        .map(|i| (format!("stray{i}.txt"), "x"))
        .chain([("keep/f".to_owned(), "f")])
        .collect();
    let files: Vec<(&str, &str)> = files.iter().map(|(p, d)| (p.as_str(), *d)).collect();
    pack_tree(t, &many, &files, &[], &[]);
    write(vec![row_of("keep", &many)]);
    let err = fail(corfs(&[&"collection", &"check", &m]));
    assert!(
        err.contains("\"stray0.txt\", \"stray1.txt\", \"stray2.txt\", \"stray3.txt\", \"stray4.txt\", and more"),
        "{err}"
    );
}

/// spec/collection.md §11.2: regions made apart, joined by `corfs merge`, the rows
/// re-pointed by a new manifest: reading gives the same.
#[test]
fn collection_regions_merged_read_the_same() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tmp.path();
    let (a, b) = (t.join("r-56.corfs"), t.join("r-57.corfs"));
    pack_tree(
        t,
        &a,
        &[
            ("tiles/14/56/25/1/2.png", "a12"),
            ("tiles/14/56/25/1/3.png", "a13"),
        ],
        &[],
        &[],
    );
    pack_tree(t, &b, &[("tiles/14/57/25/9/9.png", "b99")], &[], &[]);
    let row = |p: &str, x: &Path| format!("{p}={}", x.display());
    let m1 = t.join("v1.corfs.json");
    ok(corfs(&[
        &"collection",
        &"create",
        &m1,
        &row("tiles/14/56/25", &a),
        &row("tiles/14/57/25", &b),
    ]));
    let ab = t.join("r-14.corfs");
    ok(corfs(&[&"merge", &a, &b, &"-o", &ab]));
    let m2 = t.join("v2.corfs.json");
    ok(corfs(&[
        &"collection",
        &"create",
        &m2,
        &row("tiles/14/56/25", &ab),
        &row("tiles/14/57/25", &ab),
    ]));
    assert_eq!(
        ok(corfs(&[&"collection", &"check", &m2])),
        "ok: 2 rows, 1 archives\n"
    );
    let reads = |m: &Path| {
        let mut s = String::new();
        for dir in [
            "",
            "tiles",
            "tiles/14",
            "tiles/14/56/25/1",
            "tiles/14/57/25/9",
        ] {
            s += &ok(corfs(&[&"list", &m, &dir]));
        }
        for f in [
            "tiles/14/56/25/1/2.png",
            "tiles/14/56/25/1/3.png",
            "tiles/14/57/25/9/9.png",
        ] {
            s += &ok(corfs(&[&"cat", &m, &f]));
        }
        s
    };
    let before = reads(&m1);
    assert!(before.contains("a12a13b99"), "{before}");
    assert_eq!(reads(&m2), before);
}
