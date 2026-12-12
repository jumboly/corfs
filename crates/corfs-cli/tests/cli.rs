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

    let s = ok(corfs(&[&"info", &ar]));
    assert!(s.contains("files:         5"), "{s}");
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
    // Names keep their spelling.
    assert_eq!(ok(corfs(&[&"list", &ar, &"MAP"])), "Osaka/\n");
    assert_eq!(ok(corfs(&[&"list", &ar])), "Map/Osaka/ROADS.SHP\n");
    let url = serve(fs::read(&ar).unwrap());
    assert_eq!(ok(corfs(&[&"list", &url])), "Map/Osaka/ROADS.SHP\n");
    assert_eq!(ok(corfs(&[&"cat", &url, &"map/OSAKA/roads.shp"])), "shp");
    let out = tmp.path().join("out");
    ok(corfs(&[&"extract", &ar, &out]));
    let names: Vec<_> = fs::read_dir(&out)
        .unwrap()
        .map(|e| e.unwrap().file_name())
        .collect();
    assert_eq!(names, ["Map"]);
    let plain = tmp.path().join("p.corfs");
    ok(corfs(&[&"pack", &src, &plain]));
    assert!(ok(corfs(&[&"info", &plain])).contains("case:          sensitive"));
    fails_cleanly(
        corfs(&[&"cat", &plain, &"map/osaka/roads.shp"]),
        "cat folded",
    );
}
