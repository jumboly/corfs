//! Archives behind `/vsis3/`, against a local S3 **mock** (moto's `moto_server`), not
//! AWS: this exercises GDAL's S3 code path (signed requests, S3 listings and errors)
//! underneath the plugin, with dummy credentials and localhost only.
//!
//! moto does not check signatures (a wrong secret is accepted) but refuses unsigned
//! requests (`403`), so it shows that requests are signed, not that the signature is
//! right; AWS itself is not covered.
//!
//! Needs `moto_server` (`pip install "moto[server]"`): from `CORFS_MOTO_SERVER` (then it
//! must work) or PATH; otherwise the tests say SKIPPED. Objects are uploaded with the
//! `curl` command (unsigned PUTs, which moto accepts).

mod common;

use common::*;
use std::io::Write as _;
use std::net::{TcpListener, TcpStream};
use std::path::{Path, PathBuf};
use std::process::{Child, Command, Stdio};
use std::time::{Duration, Instant};

const BUCKET: &str = "corfs-test";

struct Moto {
    child: Child,
    port: u16,
    tls: bool,
    /// moto's stderr: one access-log line per request.
    log: PathBuf,
    /// Empty files standing in for ~/.aws/config and ~/.aws/credentials, so that no
    /// real AWS configuration of the machine is read.
    aws_files: PathBuf,
}

impl Drop for Moto {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

/// The moto_server to use, or `None` (after saying SKIPPED) if there is none.
fn moto_program(test: &str) -> Option<PathBuf> {
    if let Some(p) = std::env::var_os("CORFS_MOTO_SERVER") {
        return Some(p.into());
    }
    let found = Command::new("moto_server")
        .arg("--help")
        .stdout(Stdio::null())
        .stderr(Stdio::null())
        .status()
        .is_ok_and(|s| s.success());
    if found {
        return Some("moto_server".into());
    }
    let _ = writeln!(
        std::io::stderr(),
        "SKIPPED {test}: no moto_server (pip install \"moto[server]\", or set CORFS_MOTO_SERVER)"
    );
    None
}

impl Moto {
    fn start(test: &str, dir: &Path, tls: bool) -> Option<Moto> {
        let prog = moto_program(test)?;
        // A free port: moto cannot report the one it picked itself.
        let port = TcpListener::bind("127.0.0.1:0")
            .unwrap()
            .local_addr()
            .unwrap()
            .port();
        let log = dir.join(format!("moto-{port}.log"));
        let mut cmd = Command::new(&prog);
        cmd.args(["-H", "127.0.0.1", "-p", &port.to_string()]);
        if tls {
            // A certificate generated on the fly: self-signed.
            cmd.arg("-s");
        }
        let child = cmd
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(std::fs::File::create(&log).unwrap())
            .spawn()
            .unwrap_or_else(|e| panic!("{}: {e}", prog.display()));
        let aws_files = dir.join("aws-empty");
        std::fs::write(&aws_files, "").unwrap();
        let mut m = Moto {
            child,
            port,
            tls,
            log,
            aws_files,
        };
        let deadline = Instant::now() + Duration::from_secs(60);
        while TcpStream::connect(("127.0.0.1", port)).is_err() {
            if let Some(st) = m.child.try_wait().unwrap() {
                panic!(
                    "moto_server exited ({st}): {}",
                    std::fs::read_to_string(&m.log).unwrap_or_default()
                );
            }
            assert!(Instant::now() < deadline, "moto_server did not start");
            std::thread::sleep(Duration::from_millis(100));
        }
        m.curl_put(BUCKET, None);
        Some(m)
    }

    fn base(&self) -> String {
        let scheme = if self.tls { "https" } else { "http" };
        format!("{scheme}://127.0.0.1:{}", self.port)
    }

    /// Unsigned `PUT /<key>` (a bucket if `file` is `None`).
    fn curl_put(&self, key: &str, file: Option<&Path>) {
        let mut cmd = Command::new("curl");
        cmd.args(["-sS", "-f", "-k", "-X", "PUT", "--noproxy", "127.0.0.1"]);
        if let Some(f) = file {
            // Not curl's default form type: moto's server would then parse the body as
            // a form and never answer.
            cmd.args(["-H", "Content-Type: application/octet-stream"]);
            cmd.arg("--data-binary").arg(format!("@{}", f.display()));
        }
        let out = cmd
            .arg(format!("{}/{key}", self.base()))
            .output()
            .expect("curl");
        assert!(
            out.status.success(),
            "PUT {key}: {}",
            String::from_utf8_lossy(&out.stderr)
        );
    }

    /// Uploads every file under `dir` as `<prefix>/<relative path>`.
    fn upload_dir(&self, dir: &Path, prefix: &str) {
        for e in std::fs::read_dir(dir).unwrap().flatten() {
            let name = e.file_name().to_string_lossy().into_owned();
            let key = format!("{prefix}/{name}");
            if e.file_type().unwrap().is_dir() {
                self.upload_dir(&e.path(), &key);
            } else {
                self.curl_put(&format!("{BUCKET}/{key}"), Some(&e.path()));
            }
        }
    }

    /// GDAL's settings for this endpoint, with dummy credentials.
    fn env(&self) -> Vec<(&'static str, String)> {
        let files = self.aws_files.to_str().unwrap().to_owned();
        vec![
            ("AWS_S3_ENDPOINT", format!("127.0.0.1:{}", self.port)),
            ("AWS_HTTPS", if self.tls { "YES" } else { "NO" }.into()),
            ("AWS_VIRTUAL_HOSTING", "FALSE".into()),
            ("AWS_ACCESS_KEY_ID", "AKIDUMMYDUMMYDUMMY00".into()),
            (
                "AWS_SECRET_ACCESS_KEY",
                "dummy-secret-not-a-real-key".into(),
            ),
            ("AWS_SESSION_TOKEN", String::new()),
            ("AWS_REGION", "us-east-1".into()),
            ("AWS_CONFIG_FILE", files.clone()),
            ("AWS_SHARED_CREDENTIALS_FILE", files),
            ("AWS_PROFILE", String::new()),
            ("GDAL_HTTP_MAX_RETRY", "0".into()),
            ("no_proxy", "127.0.0.1".into()),
            ("NO_PROXY", "127.0.0.1".into()),
        ]
    }

    /// Requests in moto's access log so far.
    fn requests(&self) -> Vec<String> {
        // Lines are written after each response; let the last ones land.
        std::thread::sleep(Duration::from_millis(300));
        let log = std::fs::read_to_string(&self.log).unwrap_or_default();
        log.lines()
            .map(strip_colours)
            .filter(|l| [r#""GET "#, r#""HEAD "#].iter().any(|m| l.contains(m)))
            .collect()
    }
}

/// Drops the terminal colour sequences (`ESC [ … m`) werkzeug puts around a request
/// line depending on its status.
fn strip_colours(line: &str) -> String {
    let mut out = String::new();
    let mut in_escape = false;
    for c in line.chars() {
        match (in_escape, c) {
            (false, '\u{1b}') => in_escape = true,
            (false, c) => out.push(c),
            (true, 'm') => in_escape = false,
            (true, _) => {}
        }
    }
    out
}

struct Data {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    plugins: PathBuf,
}

/// A Shapefile and a COG under `plain/dir`, packed into `a.corfs`.
fn data() -> Data {
    let tmp = tempfile::tempdir().unwrap();
    let root = real_dir(tmp.path());
    let plugins = plugin_dir(&root);
    let plain = root.join("plain");
    std::fs::create_dir_all(plain.join("dir")).unwrap();
    std::fs::write(root.join("points.geojson"), POINTS_GEOJSON).unwrap();
    ok(
        None,
        &root,
        "ogr2ogr",
        &[
            "-f",
            "ESRI Shapefile",
            "-lco",
            "ENCODING=UTF-8",
            plain.join("dir/roads.shp").to_str().unwrap(),
            "points.geojson",
        ],
    );
    write_pattern_raster(&root.join("pattern.bin"), 1000, 700);
    ok(
        None,
        &root,
        "gdal_translate",
        &[
            "-q",
            "-of",
            "COG",
            "-co",
            "BLOCKSIZE=256",
            "-co",
            "COMPRESS=DEFLATE",
            "pattern.bin",
            plain.join("dir/cog.tif").to_str().unwrap(),
        ],
    );
    corfs::pack_dir(&plain, &root.join("a.corfs"), Default::default()).unwrap();
    Data {
        _tmp: tmp,
        root,
        plugins,
    }
}

fn run_s3(d: &Data, m: &Moto, prog: &str, args: &[&str], extra: &[(&str, &str)]) -> Run {
    let env = m.env();
    let mut all: Vec<(&str, &str)> = env.iter().map(|(k, v)| (*k, v.as_str())).collect();
    all.extend_from_slice(extra);
    run(Some(&d.plugins), &d.root, prog, args, &all)
}

/// `/vsicorfs//vsis3/…` gives the same results as the same files as plain objects, and
/// costs fewer requests. Unsigned access is refused by the mock: a clean error that
/// names the status, not "no such file".
#[test]
fn s3_mock_matches_plain_objects() {
    if !gdal_available("s3_mock_matches_plain_objects") {
        return;
    }
    let d = data();
    let Some(m) = Moto::start("s3_mock_matches_plain_objects", &d.root, false) else {
        return;
    };
    m.upload_dir(&d.root.join("plain"), "plain");
    m.curl_put(&format!("{BUCKET}/a.corfs"), Some(&d.root.join("a.corfs")));

    let mut rows = Vec::new();
    for (prog, args, rel) in [
        ("ogrinfo", &["-al"][..], "dir/roads.shp"),
        ("gdalinfo", &["-checksum"][..], "dir/cog.tif"),
    ] {
        let mut outs = Vec::new();
        for path in [
            format!("/vsis3/{BUCKET}/plain/{rel}"),
            format!("/vsicorfs//vsis3/{BUCKET}/a.corfs/{rel}"),
        ] {
            let before = m.requests().len();
            let r = run_s3(&d, &m, prog, &[args, &[&path]].concat(), &[]);
            assert_eq!(r.code, Some(0), "{prog} {path}: {}", r.messages());
            assert!(!r.stderr.contains("ERROR"), "{prog} {path}: {}", r.stderr);
            let log = m.requests();
            let n = log.len() - before;
            // `CORFS_TEST_LOG=1`: every request, as in tests/remote.rs.
            if std::env::var_os("CORFS_TEST_LOG").is_some() {
                let _ = writeln!(std::io::stderr(), "--- {prog} {path}");
                for l in &log[before..] {
                    let _ = writeln!(std::io::stderr(), "  {l}");
                }
            }
            rows.push(format!("| {prog} {} {path} | {n} |", args.join(" ")));
            outs.push(without(&r.stdout, &path));
        }
        assert_eq!(outs[0], outs[1], "{prog} {rel}: output differs");
        if prog == "gdalinfo" {
            assert!(outs[1].contains("Checksum="), "{}", outs[1]);
        } else {
            assert!(outs[1].contains("大阪駅"), "{}", outs[1]);
        }
    }
    let _ = writeln!(
        std::io::stderr(),
        "\nRequests to the S3 mock (moto, cold process each)\n| command | requests |\n|---|---:|\n{}",
        rows.join("\n")
    );

    // Unsigned requests: the mock answers 403.
    let path = format!("/vsicorfs//vsis3/{BUCKET}/a.corfs/dir/roads.shp");
    let r = run_s3(
        &d,
        &m,
        "ogrinfo",
        &["-so", &path],
        &[("AWS_NO_SIGN_REQUEST", "YES")],
    );
    assert!(r.failed_cleanly(), "{}", r.messages());
    assert!(r.messages().contains("403"), "{}", r.messages());
    let _ = writeln!(
        std::io::stderr(),
        "unsigned -> {}",
        r.messages().trim().replace('\n', " | ")
    );
    // A missing object.
    let path = format!("/vsicorfs//vsis3/{BUCKET}/missing.corfs/dir/roads.shp");
    let args = ["-so", &path];
    let r = run_s3(&d, &m, "ogrinfo", &args, &[]);
    assert!(r.failed_cleanly(), "{}", r.messages());
    assert!(
        reports_missing(Some(&d.plugins), &d.root, "ogrinfo", &args, &r.messages()),
        "{}",
        r.messages()
    );
}

/// HTTPS with a self-signed certificate (moto's `-s`): refused by default (curl checks
/// the certificate), read with `GDAL_HTTP_UNSAFESSL=YES`.
#[test]
fn s3_mock_over_tls_with_a_self_signed_certificate() {
    let test = "s3_mock_over_tls_with_a_self_signed_certificate";
    if !gdal_available(test) {
        return;
    }
    let d = data();
    let Some(m) = Moto::start(test, &d.root, true) else {
        return;
    };
    m.curl_put(&format!("{BUCKET}/a.corfs"), Some(&d.root.join("a.corfs")));
    m.upload_dir(&d.root.join("plain"), "plain");
    let path = format!("/vsicorfs//vsis3/{BUCKET}/a.corfs/dir/cog.tif");
    let r = run_s3(&d, &m, "gdalinfo", &[&path], &[]);
    assert!(r.failed_cleanly(), "{}", r.messages());
    let _ = writeln!(
        std::io::stderr(),
        "self-signed, verified -> {}",
        r.messages().trim().replace('\n', " | ")
    );
    let unsafe_ssl = [("GDAL_HTTP_UNSAFESSL", "YES")];
    let got = run_s3(&d, &m, "gdalinfo", &["-checksum", &path], &unsafe_ssl);
    assert_eq!(got.code, Some(0), "{}", got.messages());
    let plain = format!("/vsis3/{BUCKET}/plain/dir/cog.tif");
    let want = run_s3(&d, &m, "gdalinfo", &["-checksum", &plain], &unsafe_ssl);
    assert_eq!(want.code, Some(0), "{}", want.messages());
    assert_eq!(without(&got.stdout, &path), without(&want.stdout, &plain));
}
