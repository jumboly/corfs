//! Shared helpers for the tests that need an installed GDAL. They are skipped (with a
//! message on the terminal) when `gdalinfo` is not on PATH.
#![allow(dead_code)]

pub mod http;

use std::io::Write;
use std::path::{Path, PathBuf};
use std::process::{Command, Stdio};
use std::time::{Duration, Instant};

/// `true` if the GDAL command-line tools can be run. Otherwise says so on stderr,
/// bypassing the test harness's output capture so the skip is visible.
pub fn gdal_available(test: &str) -> bool {
    let ok = Command::new("gdalinfo")
        .arg("--version")
        .output()
        .is_ok_and(|o| o.status.success());
    if !ok {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: gdalinfo not found on PATH (these tests need GDAL)"
        );
    }
    ok
}

/// `true` if GDAL is installed and was built with curl (`/vsicurl/`); otherwise the
/// skip is reported like [`gdal_available`]'s.
pub fn curl_available(test: &str) -> bool {
    if !gdal_available(test) {
        return false;
    }
    let ok = Command::new("gdalinfo")
        .arg("--build")
        .output()
        .is_ok_and(|o| String::from_utf8_lossy(&o.stdout).contains("CURL_ENABLED=YES"));
    if !ok {
        let _ = writeln!(
            std::io::stderr(),
            "SKIPPED {test}: this GDAL has no /vsicurl/ (built without curl)"
        );
    }
    ok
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
    /// Exited normally with a non-zero code (not killed by a signal = no crash).
    pub fn failed_cleanly(&self) -> bool {
        matches!(self.code, Some(c) if c != 0)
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
