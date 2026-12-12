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
    assert!(s.contains("deduped files: 1"), "{s}");

    let s = ok(corfs(&[&"info", &ar]));
    assert!(s.contains("files:         5"), "{s}");
    assert!(s.contains(&format!(
        "archive bytes: {}",
        fs::metadata(&ar).unwrap().len()
    )));

    assert_eq!(
        ok(corfs(&[&"list", &ar])),
        "a.txt\nd/sub/z\nd/x\nd/y\n日本/語\n"
    );
    assert_eq!(ok(corfs(&[&"list", &ar, &"d"])), "sub/\nx\ny\n");
    assert_eq!(ok(corfs(&[&"list", &ar, &""])), "a.txt\nd/\n日本/\n");
    fail(corfs(&[&"list", &ar, &"nope"]));

    assert_eq!(ok(corfs(&[&"cat", &ar, &"a.txt"])), "hello\n");
    assert!(fail(corfs(&[&"cat", &ar, &"missing"])).contains("missing"));

    assert!(ok(corfs(&[&"verify", &ar])).starts_with("ok"));

    let out = tmp.path().join("out");
    ok(corfs(&[&"extract", &ar, &out]));
    assert_eq!(fs::read_to_string(out.join("d/sub/z")).unwrap(), "zzz");
    assert_eq!(fs::read_to_string(out.join("日本/語")).unwrap(), "jp");
    fail(corfs(&[&"extract", &ar, &out])); // now non-empty

    fail(corfs(&[&"pack", &src, &ar])); // destination exists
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
    bytes[64] ^= 1;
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
            let (a, b) = range.unwrap();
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

#[test]
fn info_list_cat_over_http() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let ar = tmp.path().join("t.corfs");
    ok(corfs(&[&"pack", &src, &ar, &"--block-size", &"64"]));
    let url = serve(fs::read(&ar).unwrap());

    assert_eq!(ok(corfs(&[&"info", &url])), ok(corfs(&[&"info", &ar])));
    assert_eq!(
        ok(corfs(&[&"list", &url])),
        "a.txt\nd/sub/z\nd/x\nd/y\n日本/語\n"
    );
    assert_eq!(ok(corfs(&[&"list", &url, &"d"])), "sub/\nx\ny\n");
    assert_eq!(ok(corfs(&[&"list", &url, &""])), "a.txt\nd/\n日本/\n");
    fail(corfs(&[&"list", &url, &"nope"]));
    assert_eq!(ok(corfs(&[&"cat", &url, &"a.txt"])), "hello\n");
    assert!(fail(corfs(&[&"cat", &url, &"missing"])).contains("missing"));
}
