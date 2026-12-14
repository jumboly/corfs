//! Shared helpers for the tests that need an installed GDAL. They are skipped (with a
//! message on the terminal) when `gdalinfo` is not on PATH, unless
//! `CORFS_GDAL_REQUIRE=1` (set in CI), which turns every skip into a failure.
#![allow(dead_code)]

pub mod dl;
pub mod http;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::sync::OnceLock;
use std::time::{Duration, Instant};

/// Reports a skipped test on stderr (bypassing the harness's capture so it is seen)
/// and returns `false`; panics instead with `CORFS_GDAL_REQUIRE=1`, so that a CI job
/// whose GDAL setup broke cannot pass by skipping everything.
pub fn skip(test: &str, why: &str) -> bool {
    if std::env::var("CORFS_GDAL_REQUIRE").as_deref() == Ok("1") {
        panic!("{test}: {why}; not skipped because CORFS_GDAL_REQUIRE=1");
    }
    let _ = writeln!(std::io::stderr(), "SKIPPED {test}: {why}");
    false
}

/// `true` if the GDAL command-line tools can be run; else [`skip`].
pub fn gdal_available(test: &str) -> bool {
    gdal_version().is_some() || skip(test, "gdalinfo not found on PATH (these tests need GDAL)")
}

/// `true` if GDAL is installed and was built with curl (`/vsicurl/`); else [`skip`].
pub fn curl_available(test: &str) -> bool {
    if !gdal_available(test) {
        return false;
    }
    static HAS: OnceLock<bool> = OnceLock::new();
    *HAS.get_or_init(gdal_has_curl) || skip(test, "this GDAL has no /vsicurl/ (built without curl)")
}

/// Whether the GDAL on PATH has `/vsicurl/`. `gdalinfo --build` says so since GDAL 3.7
/// (`CURL_ENABLED=YES`); older ones do not list curl at all (3.4.1 prints only the
/// GEOS lines), so there /vsicurl/ is asked directly: with curl it sends a request to
/// a local server, without it the path is just a missing local file.
fn gdal_has_curl() -> bool {
    let Ok(o) = Command::new("gdalinfo").arg("--build").output() else {
        return false;
    };
    let build = String::from_utf8_lossy(&o.stdout);
    if build.contains("CURL_ENABLED=") {
        return build.contains("CURL_ENABLED=YES");
    }
    let dir = tempfile::tempdir().unwrap();
    let srv = http::Server::start(dir.path());
    let url = format!("/vsicurl/{}", srv.url("probe.tif"));
    run(None, dir.path(), "gdalinfo", &[&url], &[]);
    !srv.take_log().is_empty()
}

/// `GDAL_VERSION_NUM` of the `gdalinfo` on PATH (e.g. 3120300), `None` if there is none.
pub fn gdal_version() -> Option<i64> {
    static V: OnceLock<Option<i64>> = OnceLock::new();
    *V.get_or_init(|| {
        let o = Command::new("gdalinfo").arg("--version").output().ok()?;
        // "GDAL 3.12.3 \"Chicoutimi\", released 2025/..."
        let text = String::from_utf8_lossy(&o.stdout);
        let v = text.split_whitespace().nth(1)?.trim_end_matches(',');
        let mut n = v.split('.').map(|p| p.parse::<i64>().unwrap_or(0));
        let (a, b, c) = (n.next()?, n.next().unwrap_or(0), n.next().unwrap_or(0));
        Some(a * 1_000_000 + b * 10_000 + c * 100)
    })
}

/// The `gdal` command (GDAL 3.11+), used for `gdal vsi list` / `gdal vsi copy`. Older
/// GDALs only have the classic tools; checks that need it are left out there, with a
/// note (the listing itself is also covered in-process by `tests/api.rs`).
pub fn has_gdal_cli(test: &str) -> bool {
    let ok = Command::new("gdal")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        let _ = writeln!(
            std::io::stderr(),
            "NOTE {test}: no `gdal` command (GDAL < 3.11); its checks are left out"
        );
    }
    ok
}

/// A temporary directory's path in the form GDAL is given. On Unix the real path
/// (macOS's temp dir is behind the `/var` → `/private/var` symlink); on Windows as is,
/// because `canonicalize` there returns a `\\?\C:\…` verbatim path.
pub fn real_dir(p: &Path) -> PathBuf {
    if cfg!(windows) {
        p.to_owned()
    } else {
        p.canonicalize().unwrap()
    }
}

/// Whether GDAL's output says that a path does not exist. Newer GDALs say "No such
/// file or directory"; older ones (seen in 3.4's gdalinfo) "does not exist in the file
/// system".
pub fn says_missing(s: &str) -> bool {
    s.contains("No such file") || s.contains("does not exist in the file system")
}

/// Whether `m`, the messages of `prog args…` whose last argument is a path that does
/// not exist, tell the user so: in GDAL's words for a missing file ([`says_missing`]),
/// or, where the tool names no cause at all, word for word what the same tool says
/// about a missing plain file. GDAL 3.4's `ogrinfo` is such a tool: for any path that
/// is not there it prints only "FAILURE: Unable to open datasource `…' with the
/// following drivers." and the list. The plugin reports a missing archive as a missing
/// file without a message of its own (GDAL stats many paths that do not exist, such as
/// sidecar files, and those must stay silent), so that is all such a GDAL can show.
pub fn reports_missing(
    plugins: Option<&Path>,
    cwd: &Path,
    prog: &str,
    args: &[&str],
    m: &str,
) -> bool {
    if says_missing(m) {
        return true;
    }
    let (path, head) = args.split_last().expect("a path argument");
    let plain = "no-such-dir/no-such-file.tif";
    let r = run(plugins, cwd, prog, &[head, &[plain]].concat(), &[]);
    let same = without(m, path) == without(&r.messages(), plain);
    if same {
        let _ = writeln!(
            std::io::stderr(),
            "NOTE {prog}: names no cause for a missing path (seen with GDAL 3.4's \
             ogrinfo); checked to say exactly what it says for a missing plain file"
        );
    }
    same
}

/// The plugin as cargo built it for this test run.
pub fn built_plugin() -> PathBuf {
    // `cargo build` puts the library in target/<profile>; `cargo test` builds it (as a
    // dependency of the tests) only in its build directory (target/<profile>/deps, or
    // target/<profile>/build/corfs-gdal/<hash>/out with newer cargo) and does not copy
    // it up. Take the newest copy found, and refuse one older than the sources.
    let name = format!(
        "{}corfs_gdal{}",
        std::env::consts::DLL_PREFIX,
        std::env::consts::DLL_SUFFIX
    );
    let mtime = |p: &Path| std::fs::metadata(p).and_then(|m| m.modified()).ok();
    let exe = std::env::current_exe().unwrap();
    let mut found = Vec::new();
    for d in exe.ancestors() {
        found.push(d.join(&name));
        found.push(d.join("deps").join(&name));
        if let Ok(rd) = std::fs::read_dir(d.join("build").join("corfs-gdal")) {
            found.extend(rd.flatten().map(|e| e.path().join("out").join(&name)));
        }
    }
    let newest = found
        .into_iter()
        .filter_map(|p| Some((mtime(&p)?, p)))
        .max()
        .unwrap_or_else(|| panic!("{name} not found above {}", exe.display()));
    let src = Path::new(env!("CARGO_MANIFEST_DIR")).join("src");
    for e in std::fs::read_dir(&src).unwrap().flatten() {
        assert!(
            mtime(&e.path()).is_some_and(|t| t <= newest.0),
            "{} is older than {}; run `cargo build` first",
            newest.1.display(),
            e.path().display()
        );
    }
    newest.1
}

/// A directory to use as GDAL_DRIVER_PATH, holding the plugin under the name GDAL
/// looks for (`gdal_<name>.<ext>` → `GDALRegister_<name>`).
pub fn plugin_dir(under: &Path) -> PathBuf {
    let dir = under.join("plugins");
    std::fs::create_dir_all(&dir).unwrap();
    std::fs::copy(
        built_plugin(),
        dir.join(format!("gdal_corfs{}", std::env::consts::DLL_SUFFIX)),
    )
    .unwrap();
    dir
}

pub struct Run {
    pub code: Option<i32>,
    pub stdout: String,
    pub stderr: String,
}

impl Run {
    /// Exited normally with a non-zero code (not killed by a signal = no crash). On
    /// Windows a crash is an exit code too (e.g. 0xC0000005, access violation), so those
    /// are told apart by value: NTSTATUS error codes have the top two bits set.
    pub fn failed_cleanly(&self) -> bool {
        matches!(self.code, Some(c) if c != 0 && (c as u32) < 0xC000_0000)
    }

    /// stderr then stdout: where a tool prints why it failed differs between tools and
    /// GDAL versions (older `ogrinfo` prints "FAILURE: Unable to open …" on stdout).
    pub fn messages(&self) -> String {
        format!("{}{}", self.stderr, self.stdout)
    }
}

/// Runs a GDAL tool with only our plugin directory on GDAL_DRIVER_PATH (or none),
/// killed after a timeout so a hang fails the test instead of blocking it.
pub fn run(
    plugins: Option<&Path>,
    cwd: &Path,
    prog: &str,
    args: &[&str],
    env: &[(&str, &str)],
) -> Run {
    let mut cmd = Command::new(prog);
    cmd.args(args)
        .current_dir(cwd)
        .stdin(Stdio::null())
        .stdout(Stdio::piped())
        .stderr(Stdio::piped())
        .env_remove("CPL_DEBUG");
    match plugins {
        Some(p) => cmd.env("GDAL_DRIVER_PATH", p),
        // An empty path would still search GDAL's built-in plugin directory.
        None => cmd.env("GDAL_DRIVER_PATH", "disable"),
    };
    for (k, v) in env {
        cmd.env(k, v);
    }
    let mut child = cmd.spawn().unwrap_or_else(|e| panic!("{prog}: {e}"));
    let deadline = Instant::now() + Duration::from_secs(120);
    // Pipes are drained on threads so a chatty tool cannot block on a full pipe.
    let mut so = child.stdout.take().unwrap();
    let mut se = child.stderr.take().unwrap();
    let to = std::thread::spawn(move || {
        let mut s = Vec::new();
        std::io::Read::read_to_end(&mut so, &mut s).unwrap();
        s
    });
    let te = std::thread::spawn(move || {
        let mut s = Vec::new();
        std::io::Read::read_to_end(&mut se, &mut s).unwrap();
        s
    });
    let status = loop {
        if let Some(s) = child.try_wait().unwrap() {
            break s;
        }
        if Instant::now() > deadline {
            let _ = child.kill();
            panic!("{prog} {args:?}: timed out (hang)");
        }
        std::thread::sleep(Duration::from_millis(20));
    };
    Run {
        code: status.code(),
        stdout: String::from_utf8_lossy(&to.join().unwrap()).into_owned(),
        stderr: String::from_utf8_lossy(&te.join().unwrap()).into_owned(),
    }
}

/// Runs and requires success, returning stdout.
pub fn ok(plugins: Option<&Path>, cwd: &Path, prog: &str, args: &[&str]) -> String {
    let r = run(plugins, cwd, prog, args, &[]);
    assert_eq!(
        r.code,
        Some(0),
        "{prog} {args:?} failed\nstdout:\n{}\nstderr:\n{}",
        r.stdout,
        r.stderr
    );
    // GDAL reports some failures (e.g. a missing optional callback) without failing.
    assert!(!r.stderr.contains("ERROR"), "{prog} {args:?}: {}", r.stderr);
    r.stdout
}

/// Writes a 1-band byte raster with a non-trivial pattern as ENVI (raw + header), a
/// format every GDAL build reads, so tests can derive GeoTIFF/COG from real data.
pub fn write_pattern_raster(path: &Path, w: usize, h: usize) {
    let mut data = Vec::with_capacity(w * h);
    for y in 0..h {
        for x in 0..w {
            data.push(((x * 7 + y * 13) ^ (x * y / 5)) as u8);
        }
    }
    std::fs::write(path, data).unwrap();
    std::fs::write(
        path.with_extension("hdr"),
        format!(
            "ENVI\nsamples = {w}\nlines = {h}\nbands = 1\nheader offset = 0\nfile type = ENVI Standard\ndata type = 1\ninterleave = bsq\nbyte order = 0\nmap info = {{Geographic Lat/Lon, 1, 1, 135.0, 35.0, 0.001, 0.001, WGS-84}}\n"
        ),
    )
    .unwrap();
}

/// A small GeoJSON of points with Japanese and ASCII attributes.
pub const POINTS_GEOJSON: &str = r#"{"type":"FeatureCollection","features":[
{"type":"Feature","properties":{"id":1,"name":"大阪駅","kind":"station","len":12.5},"geometry":{"type":"Point","coordinates":[135.4959,34.7025]}},
{"type":"Feature","properties":{"id":2,"name":"御堂筋","kind":"road","len":4027.0},"geometry":{"type":"Point","coordinates":[135.5009,34.6873]}},
{"type":"Feature","properties":{"id":3,"name":"Nakanoshima","kind":"park","len":0.0},"geometry":{"type":"Point","coordinates":[135.4920,34.6936]}},
{"type":"Feature","properties":{"id":4,"name":"天王寺 ü é","kind":"station","len":7.25},"geometry":{"type":"Point","coordinates":[135.5142,34.6465]}}
]}"#;

/// Replaces every occurrence of `path` by a placeholder, so that outputs of the same
/// command on the archive and on the plain files can be compared.
pub fn without(s: &str, path: &str) -> String {
    s.replace(path, "<PATH>")
}
