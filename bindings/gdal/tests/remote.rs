//! Archives behind `/vsicurl/`, served by the local test server (`common::http`).
//! Each GDAL command runs in a fresh process (cold caches) and the server counts the
//! requests and bytes it caused. The same files are also served plainly, so every
//! scenario compares CORFS with the baseline: tool output must be identical, and the
//! counts are printed as a table (`cargo test --test remote -- --nocapture`).
//!
//! GDAL configuration for all runs: `GDAL_HTTP_MAX_RETRY=0` (a failure is one request,
//! not a retry loop) and no proxy for 127.0.0.1; everything else at GDAL's defaults
//! (`CPL_VSIL_CURL_CHUNK_SIZE` 16 KiB, `CPL_VSIL_CURL_CACHE_SIZE`,
//! `GDAL_DISABLE_READDIR_ON_OPEN=NO`, `GDAL_HTTP_MULTIRANGE`, no `GDAL_NUM_THREADS`).

mod common;

use common::http::{Fault, Req, Server, totals};
use common::*;
use std::fmt::Write as _;
use std::fs;
use std::path::{Path, PathBuf};

const ENV: &[(&str, &str)] = &[
    ("GDAL_HTTP_MAX_RETRY", "0"),
    ("no_proxy", "127.0.0.1"),
    ("NO_PROXY", "127.0.0.1"),
];

struct Site {
    _tmp: tempfile::TempDir,
    /// Working directory of the commands (outputs, VRT files).
    root: PathBuf,
    plugins: PathBuf,
    /// Served by `srv`: `plain/…` (the files) and `a.corfs` (the same tree packed).
    www: PathBuf,
    srv: Server,
}

impl Site {
    /// `/vsicurl/` URL of a plain file.
    fn plain(&self, rel: &str) -> String {
        format!("/vsicurl/{}", self.srv.url(&format!("plain/{rel}")))
    }

    /// The same file inside the archive.
    fn corfs(&self, rel: &str) -> String {
        format!("/vsicorfs/{{/vsicurl/{}}}/{rel}", self.srv.url("a.corfs"))
    }

    fn run(&self, prog: &str, args: &[&str]) -> (Run, Vec<Req>) {
        self.run_with(prog, args, &[])
    }

    /// [`Site::run`] with more environment variables.
    fn run_with(&self, prog: &str, args: &[&str], env: &[(&str, &str)]) -> (Run, Vec<Req>) {
        self.srv.take_log();
        let env: Vec<_> = ENV.iter().chain(env).copied().collect();
        let r = run(Some(&self.plugins), &self.root, prog, args, &env);
        (r, self.srv.take_log())
    }

    fn ok(&self, prog: &str, args: &[&str]) -> (String, Vec<Req>) {
        let (r, log) = self.run(prog, args);
        assert_eq!(
            r.code,
            Some(0),
            "{prog} {args:?}\nstdout:\n{}\nstderr:\n{}",
            r.stdout,
            r.stderr
        );
        assert!(!r.stderr.contains("ERROR"), "{prog} {args:?}: {}", r.stderr);
        (r.stdout, log)
    }
}

/// Polylines with attributes, as GeoJSON: `n` features make a `.shp` of about
/// 216 bytes and a `.dbf` of about 194 bytes per feature.
fn lines_geojson(n: usize, seed: usize) -> String {
    let mut s = String::from(r#"{"type":"FeatureCollection","features":["#);
    for i in 0..n {
        let coords: Vec<String> = (0..10)
            .map(|k| {
                format!(
                    "[{:.6},{:.6}]",
                    135.0 + (i as f64) * 1e-4 + k as f64 * 1e-5,
                    34.0 + ((i * 7 + k + seed) % 100) as f64 * 1e-4
                )
            })
            .collect();
        let _ = write!(
            s,
            r#"{}{{"type":"Feature","properties":{{"id":{i},"name":"道路 {seed}-{i}","kind":"k{}","len":{}.5}},"geometry":{{"type":"LineString","coordinates":[{}]}}}}"#,
            if i > 0 { "," } else { "" },
            (i + seed) % 7,
            i * 3,
            coords.join(",")
        );
    }
    s.push_str("]}");
    s
}

fn shapefile(root: &Path, dst: &Path, n: usize, seed: usize) {
    let src = root.join(format!("lines-{n}-{seed}.geojson"));
    fs::write(&src, lines_geojson(n, seed)).unwrap();
    fs::create_dir_all(dst.parent().unwrap()).unwrap();
    ok(
        None,
        root,
        "ogr2ogr",
        &[
            "-f",
            "ESRI Shapefile",
            "-lco",
            "ENCODING=UTF-8",
            dst.to_str().unwrap(),
            src.to_str().unwrap(),
        ],
    );
}

/// `plain/dir`: a 3,000-feature Shapefile (`.shp` 648 KB, `.dbf` 582 KB) and a
/// 2000×2000 COG with overviews (4.8 MB); `plain/shapes`: ten 300-feature Shapefiles;
/// `plain/big`: the same Shapefile and COG among 5,000 small files. Packed into
/// `a.corfs` (a 6-7 MB archive).
fn site(big: bool) -> Site {
    let tmp = tempfile::tempdir().unwrap();
    let root = real_dir(tmp.path());
    let plugins = plugin_dir(&root);
    let www = root.join("www");
    let plain = www.join("plain");
    shapefile(&root, &plain.join("dir/roads.shp"), 3000, 0);
    write_pattern_raster(&root.join("pattern.bin"), 2000, 2000);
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
            "-co",
            "OVERVIEWS=AUTO",
            "pattern.bin",
            plain.join("dir/cog.tif").to_str().unwrap(),
        ],
    );
    for i in 0..10 {
        shapefile(&root, &plain.join(format!("shapes/s{i}.shp")), 300, i + 1);
    }
    if big {
        let b = plain.join("big");
        fs::create_dir_all(&b).unwrap();
        for i in 0..5000 {
            fs::write(b.join(format!("f{i:05}.txt")), i.to_string()).unwrap();
        }
        for e in fs::read_dir(plain.join("dir")).unwrap() {
            let e = e.unwrap();
            fs::copy(e.path(), b.join(e.file_name())).unwrap();
        }
    }
    corfs::pack_dir(&plain, &www.join("a.corfs"), Default::default()).unwrap();
    let srv = Server::start(&www);
    Site {
        _tmp: tmp,
        root,
        plugins,
        www,
        srv,
    }
}

struct Row {
    what: String,
    base: (usize, u64),
    corfs: (usize, u64),
}

/// Runs `prog args <path>` on the plain URL and on the archive path, requires equal
/// output (paths replaced by a placeholder), and returns the request counts.
/// `out`: the command writes this file, whose bytes are compared instead of stdout.
fn compare(s: &Site, what: &str, prog: &str, args: &[&str], rel: &str, out: Option<&str>) -> Row {
    let one = |path: &str| {
        let mut a = args.to_vec();
        a.push(path);
        if let Some(o) = out {
            a.push(o);
        }
        let (stdout, log) = s.ok(prog, &a);
        // `CORFS_TEST_LOG=1`: every request, for finding out where the counts come from.
        if std::env::var_os("CORFS_TEST_LOG").is_some() {
            eprintln!("--- {what}: {path}");
            for r in &log {
                eprintln!(
                    "  {} {} {:?} {} {}",
                    r.method, r.path, r.range, r.status, r.sent
                );
            }
        }
        let got = match out {
            Some(o) => fs::read(s.root.join(o)).unwrap(),
            None => without(&stdout, path).into_bytes(),
        };
        (got, totals(&log))
    };
    let (want, base) = one(&s.plain(rel));
    let (got, corfs) = one(&s.corfs(rel));
    assert!(
        got == want,
        "{what}: output differs\n--- plain\n{}\n--- corfs\n{}",
        String::from_utf8_lossy(&want),
        String::from_utf8_lossy(&got)
    );
    Row {
        what: what.into(),
        base,
        corfs,
    }
}

fn table(rows: &[Row]) -> String {
    let mut t = String::from(
        "| scenario | plain /vsicurl/: requests | bytes | CORFS: requests | bytes |\n|---|---:|---:|---:|---:|\n",
    );
    for r in rows {
        let _ = writeln!(
            t,
            "| {} | {} | {} | {} | {} |",
            r.what, r.base.0, r.base.1, r.corfs.0, r.corfs.1
        );
    }
    t
}

fn print(title: &str, rows: &[Row]) {
    use std::io::Write;
    let _ = writeln!(std::io::stderr(), "\n{title}\n{}", table(rows));
}

/// Scenarios a, b and d: a Shapefile, a COG, ten Shapefiles in one process.
#[test]
fn request_counts_against_plain_files() {
    if !curl_available("request_counts_against_plain_files") {
        return;
    }
    let s = site(false);
    let mut rows = vec![
        compare(
            &s,
            "a. ogrinfo -al -so roads.shp",
            "ogrinfo",
            &["-al", "-so"],
            "dir/roads.shp",
            None,
        ),
        compare(
            &s,
            "a. ogrinfo -al roads.shp",
            "ogrinfo",
            &["-al"],
            "dir/roads.shp",
            None,
        ),
        compare(
            &s,
            "b. gdalinfo cog.tif",
            "gdalinfo",
            &[],
            "dir/cog.tif",
            None,
        ),
        compare(
            &s,
            "b. gdalinfo -checksum cog.tif",
            "gdalinfo",
            &["-checksum"],
            "dir/cog.tif",
            None,
        ),
        compare(
            &s,
            "b. gdal_translate -srcwin 700 900 300 200 cog.tif",
            "gdal_translate",
            &["-q", "-srcwin", "700", "900", "300", "200"],
            "dir/cog.tif",
            Some("win.tif"),
        ),
        compare(
            &s,
            "b. gdal_translate -outsize 10% 10% cog.tif (overview)",
            "gdal_translate",
            &["-q", "-outsize", "10%", "10%"],
            "dir/cog.tif",
            Some("small.tif"),
        ),
    ];
    // d. Ten Shapefiles in one process: an OGR VRT naming them all.
    let vrt = |path: &dyn Fn(String) -> String| {
        let mut x = String::from("<OGRVRTDataSource>\n");
        for i in 0..10 {
            let _ = writeln!(
                x,
                "<OGRVRTLayer name=\"s{i}\"><SrcDataSource>{}</SrcDataSource><SrcLayer>s{i}</SrcLayer></OGRVRTLayer>",
                path(format!("shapes/s{i}.shp"))
            );
        }
        x.push_str("</OGRVRTDataSource>\n");
        x
    };
    fs::write(s.root.join("base.vrt"), vrt(&|r| s.plain(&r))).unwrap();
    fs::write(s.root.join("corfs.vrt"), vrt(&|r| s.corfs(&r))).unwrap();
    let (want, base) = s.ok("ogrinfo", &["-al", "base.vrt"]);
    let (got, corfs) = s.ok("ogrinfo", &["-al", "corfs.vrt"]);
    assert_eq!(without(&got, "corfs.vrt"), without(&want, "base.vrt"));
    assert_eq!(want.matches("Feature Count: 300").count(), 10);
    rows.push(Row {
        what: "d. ogrinfo -al on a VRT of 10 Shapefiles".into(),
        base: totals(&base),
        corfs: totals(&corfs),
    });
    // The directory itself is a dataset only through CORFS: a plain HTTP server has
    // no listing, so GDAL cannot find the layers.
    let (r, base_log) = s.run("ogrinfo", &["-al", "-so", &s.plain("shapes")]);
    assert!(r.failed_cleanly(), "{}", r.stdout);
    let (out, corfs_log) = s.ok("ogrinfo", &["-al", "-so", &s.corfs("shapes")]);
    assert_eq!(out.matches("Feature Count: 300").count(), 10, "{out}");
    rows.push(Row {
        what: "d. ogrinfo -al -so on the directory (plain: fails, no listing)".into(),
        base: totals(&base_log),
        corfs: totals(&corfs_log),
    });
    print(
        "Request counts, plain files vs CORFS over /vsicurl/ (cold, one process each)",
        &rows,
    );

    // Loose bounds only (exact counts depend on GDAL's version and heuristics): the
    // window and the overview must not turn into a download of the whole COG.
    let cog = fs::metadata(s.www.join("plain/dir/cog.tif")).unwrap().len();
    for r in &rows[4..6] {
        assert!(r.corfs.1 < cog / 4, "{}: {} bytes", r.what, r.corfs.1);
    }
}

/// Scenario c: the same datasets in a directory of 5,000 files.
#[test]
fn request_counts_in_a_big_directory() {
    if !curl_available("request_counts_in_a_big_directory") {
        return;
    }
    let s = site(true);
    let rows = vec![
        compare(
            &s,
            "c. ogrinfo -al roads.shp (5,000-file dir)",
            "ogrinfo",
            &["-al"],
            "big/roads.shp",
            None,
        ),
        compare(
            &s,
            "c. gdalinfo cog.tif (5,000-file dir)",
            "gdalinfo",
            &[],
            "big/cog.tif",
            None,
        ),
        compare(
            &s,
            "c. gdalinfo -checksum cog.tif (5,000-file dir)",
            "gdalinfo",
            &["-checksum"],
            "big/cog.tif",
            None,
        ),
        compare(
            &s,
            "c. gdal_translate -srcwin cog.tif (5,000-file dir)",
            "gdal_translate",
            &["-q", "-srcwin", "700", "900", "300", "200"],
            "big/cog.tif",
            Some("win.tif"),
        ),
    ];
    print("Request counts in a directory of 5,000 files", &rows);
    if !has_gdal_cli("request_counts_in_a_big_directory") {
        return;
    }
    // Listing the directory through CORFS works and is complete.
    let (out, _) = s.ok("gdal", &["vsi", "list", &s.corfs("big")]);
    assert_eq!(
        out.lines().count(),
        5000 + 6,
        "{}",
        &out[..200.min(out.len())]
    );
}

/// Path spellings: braces, the `.corfs` component rule, query strings, chaining.
#[test]
fn path_forms_and_chaining() {
    if !curl_available("path_forms_and_chaining") {
        return;
    }
    let s = site(false);
    let want = s
        .ok("ogrinfo", &["-al", "-so", &s.corfs("dir/roads.shp")])
        .0;
    let want = without(&want, &s.corfs("dir/roads.shp"));
    let same = |path: &str| {
        let got = s.ok("ogrinfo", &["-al", "-so", path]).0;
        assert_eq!(without(&got, path), want, "{path}");
    };
    // Without braces the archive ends at the first `.corfs` component.
    same(&format!(
        "/vsicorfs//vsicurl/{}/dir/roads.shp",
        s.srv.url("a.corfs")
    ));
    // A query string needs braces (without them `a.corfs?x=1` is not a `.corfs` name).
    same(&format!(
        "/vsicorfs/{{/vsicurl/{}?x=1}}/dir/roads.shp",
        s.srv.url("a.corfs")
    ));
    let r = s
        .run(
            "ogrinfo",
            &[
                "-so",
                &format!(
                    "/vsicorfs//vsicurl/{}?x=1/dir/roads.shp",
                    s.srv.url("a.corfs")
                ),
            ],
        )
        .0;
    assert!(r.failed_cleanly(), "{}", r.stdout);
    // The server saw the query string, so it reached GDAL verbatim.
    let (_, log) = s.ok(
        "ogrinfo",
        &[
            "-so",
            &format!(
                "/vsicorfs/{{/vsicurl/{}?x=1}}/dir/roads.shp",
                s.srv.url("a.corfs")
            ),
        ],
    );
    assert!(log.iter().any(|r| r.path == "/a.corfs?x=1"), "{log:?}");
    if !has_gdal_cli("path_forms_and_chaining") {
        return;
    }

    // Chaining the other way: a ZIP inside the archive, opened with /vsizip/.
    let zsrc = s.root.join("zsrc");
    fs::create_dir_all(&zsrc).unwrap();
    for e in fs::read_dir(s.www.join("plain/dir")).unwrap() {
        let e = e.unwrap();
        if e.file_name().to_string_lossy().starts_with("roads.") {
            fs::copy(e.path(), zsrc.join(e.file_name())).unwrap();
        }
    }
    let files: Vec<String> = fs::read_dir(&zsrc)
        .unwrap()
        .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
        .collect();
    // Built with GDAL itself (no zip dependency): /vsizip/ is writable.
    fs::create_dir_all(s.root.join("z")).unwrap();
    for f in &files {
        let dst = format!("/vsizip/{}/roads/{f}", s.root.join("z/roads.zip").display());
        ok(
            None,
            &s.root,
            "gdal",
            &["vsi", "copy", zsrc.join(f).to_str().unwrap(), &dst],
        );
    }
    let zplain = s.root.join("zplain");
    fs::create_dir_all(zplain.join("z")).unwrap();
    fs::copy(s.root.join("z/roads.zip"), zplain.join("z/roads.zip")).unwrap();
    corfs::pack_dir(&zplain, &s.www.join("z.corfs"), Default::default()).unwrap();
    let inner = format!(
        "/vsizip//vsicorfs/{{/vsicurl/{}}}/z/roads.zip/roads/roads.shp",
        s.srv.url("z.corfs")
    );
    let got = s.ok("ogrinfo", &["-al", "-so", &inner]).0;
    assert_eq!(without(&got, &inner), want);
}

/// A case-insensitive archive over `/vsicurl/`: sidecars found in any case.
#[test]
fn case_insensitive_archive_over_http() {
    if !curl_available("case_insensitive_archive_over_http") {
        return;
    }
    let s = site(false);
    let opts = corfs::WriteOptions {
        case_insensitive: true,
        ..Default::default()
    };
    corfs::pack_dir(&s.www.join("plain"), &s.www.join("ci.corfs"), opts).unwrap();
    let url = s.srv.url("ci.corfs");
    for p in ["DIR/ROADS.SHP", "dir/Roads.Shp"] {
        let path = format!("/vsicorfs/{{/vsicurl/{url}}}/{p}");
        let out = s.ok("ogrinfo", &["-al", &path]).0;
        assert!(out.contains("Feature Count: 3000"), "{out}");
        // .prj and .cpg found under another spelling: CRS and UTF-8 attributes.
        assert!(
            out.contains("WGS 84") && out.contains("道路 0-2999"),
            "{}",
            &out[..2000]
        );
    }
}

/// Server failures become clean GDAL errors: exit code, a message, no crash or hang
/// (`run` kills a command after a timeout and fails the test).
#[test]
fn server_failures_are_clean_errors() {
    if !curl_available("server_failures_are_clean_errors") {
        return;
    }
    let s = site(false);
    let shp = s.corfs("dir/roads.shp");
    let fails = |what: &str, path: &str, msg: Option<&str>| {
        for prog in ["ogrinfo", "gdalinfo"] {
            let (r, log) = s.run(prog, &[path]);
            assert!(
                r.failed_cleanly(),
                "{what} ({prog}): {:?}\n{}",
                r.code,
                r.stderr
            );
            let m = r.messages();
            assert!(!m.trim().is_empty(), "{what} ({prog}): no message");
            match msg {
                Some("No such file") => assert!(
                    reports_missing(Some(&s.plugins), &s.root, prog, &[path], &m),
                    "{what} ({prog}): {m}"
                ),
                Some(want) => assert!(m.contains(want), "{what} ({prog}): {m}"),
                None => {}
            }
            eprintln!(
                "{what} ({prog}, {} requests) -> {}",
                log.len(),
                m.trim().replace('\n', " | ")
            );
        }
    };
    // 404 for the archive: GDAL's stat says "no such file".
    fails(
        "404",
        &format!(
            "/vsicorfs/{{/vsicurl/{}}}/dir/roads.shp",
            s.srv.url("missing.corfs")
        ),
        Some("No such file"),
    );
    // Any request failing.
    s.srv.set_fault(Fault::Status(500));
    // Not "no such file": the status reaches the user.
    fails("500", &shp, Some("HTTP response code: 500"));
    // A server that ignores Range and sends `200` with the whole object. GDAL's
    // /vsicurl/ refuses such a server (it would download everything for each read).
    s.srv.set_fault(Fault::IgnoreRange);
    fails(
        "ignores Range",
        &shp,
        Some("Range downloading not supported"),
    );
    // Bodies cut short: the short read is an error, never a short answer.
    s.srv.set_fault(Fault::Truncate);
    fails("truncated body", &shp, Some("cannot read archive"));
    s.srv.set_fault(Fault::None);

    // Connection refused: a port nobody listens on.
    let dead = {
        let l = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        l.local_addr().unwrap().port()
    };
    // libcurl's own words reach the user. After "Failed to connect to 127.0.0.1…"
    // their spelling differs between libcurl versions ("Couldn't connect to server"
    // with Homebrew's GDAL on macOS, "Could not connect to server" with conda-forge's,
    // "Connection refused" with Ubuntu 22.04's), so only the shared part is required.
    fails(
        "connection refused",
        &format!("/vsicorfs/{{/vsicurl/http://127.0.0.1:{dead}/a.corfs}}/dir/roads.shp"),
        Some("Failed to connect to 127.0.0.1"),
    );
    // Shorter than a header.
    fs::write(s.www.join("tiny.corfs"), b"CORFS").unwrap();
    fails(
        "shorter than a header",
        &format!(
            "/vsicorfs/{{/vsicurl/{}}}/dir/roads.shp",
            s.srv.url("tiny.corfs")
        ),
        Some("not a readable CORFS archive"),
    );
    // Not an archive at all.
    fails(
        "not an archive",
        &format!(
            "/vsicorfs/{{/vsicurl/{}}}/dir/roads.shp",
            s.srv.url("plain/dir/roads.dbf")
        ),
        Some("not a readable CORFS archive"),
    );
}

/// An archive behind a redirect (`302` to another path, as CDNs and hosting do) and
/// behind HTTP basic authentication (`GDAL_HTTP_USERPWD`): GDAL handles both, the
/// plugin only sees the bytes. Output identical to the direct, open access.
#[test]
fn redirect_and_basic_auth() {
    if !curl_available("redirect_and_basic_auth") {
        return;
    }
    let s = site(false);
    let args = ["-al"];
    let direct = s.corfs("dir/roads.shp");
    let want = s.ok("ogrinfo", &[&args[..], &[&direct]].concat()).0;
    let want = without(&want, &direct);

    // Redirect: /moved/a.corfs -> /a.corfs.
    s.srv.redirect("/moved/", "/");
    let moved = format!(
        "/vsicorfs/{{/vsicurl/{}}}/dir/roads.shp",
        s.srv.url("moved/a.corfs")
    );
    let (got, log) = s.ok("ogrinfo", &[&args[..], &[&moved]].concat());
    assert_eq!(without(&got, &moved), want);
    let redirects = log.iter().filter(|r| r.status == 302).count();
    eprintln!(
        "redirect: {} requests ({redirects} answered 302), {} bytes",
        log.len(),
        totals(&log).1
    );
    assert!(redirects >= 1, "{log:?}");

    // Basic authentication: refused without credentials, a clean error with the status.
    s.srv.require_basic_auth("corfs", "s3cret");
    let (r, _) = s.run("ogrinfo", &["-so", &direct]);
    assert!(r.failed_cleanly(), "{}", r.messages());
    assert!(r.messages().contains("401"), "{}", r.messages());
    eprintln!(
        "no credentials -> {}",
        r.messages().trim().replace('\n', " | ")
    );
    let (r, _) = s.run_with(
        "ogrinfo",
        &["-so", &direct],
        &[("GDAL_HTTP_USERPWD", "corfs:wrong")],
    );
    assert!(
        r.failed_cleanly() && r.messages().contains("401"),
        "{}",
        r.messages()
    );
    // With them: the same output, and every request carried them.
    let (r, log) = s.run_with(
        "ogrinfo",
        &[&args[..], &[&direct]].concat(),
        &[("GDAL_HTTP_USERPWD", "corfs:s3cret")],
    );
    assert_eq!(r.code, Some(0), "{}", r.messages());
    assert_eq!(without(&r.stdout, &direct), want);
    // curl may first try without credentials and retry after the 401 challenge; then
    // only the retries are answered. What matters: nothing unauthenticated got data.
    assert!(
        log.iter().all(|r| r.status == 401 || r.auth.is_some()),
        "{log:?}"
    );
    eprintln!(
        "basic auth: {} requests ({} answered 401), {} bytes",
        log.len(),
        log.iter().filter(|r| r.status == 401).count(),
        totals(&log).1
    );
}
