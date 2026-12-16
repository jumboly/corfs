//! End-to-end tests through the GDAL command-line tools, with the built plugin on
//! GDAL_DRIVER_PATH. Need GDAL (gdalinfo, ogrinfo, ogr2ogr, gdal_translate, gdal);
//! skipped with a message when it is missing.

mod common;

use common::*;
use std::fs;
use std::path::{Path, PathBuf};

struct Fixture {
    _tmp: tempfile::TempDir,
    root: PathBuf,
    plugins: PathBuf,
}

impl Fixture {
    fn p(&self, rel: &str) -> String {
        self.root.join(rel).to_str().unwrap().to_owned()
    }
}

/// `src/` with a Shapefile set (and its `.cpg`), other files, two GeoTIFFs, packed
/// into `a.corfs` and extracted again into `plain/`, which is what the archive
/// results are compared against.
fn fixture() -> Fixture {
    let tmp = tempfile::tempdir().unwrap();
    let root = real_dir(tmp.path());
    let plugins = plugin_dir(&root);
    let src = root.join("src");
    fs::create_dir_all(src.join("dir/sub")).unwrap();
    fs::create_dir_all(src.join("raster")).unwrap();
    fs::write(root.join("points.geojson"), POINTS_GEOJSON).unwrap();
    shapefile(&root, &src.join("dir/roads.shp"));
    fs::write(src.join("dir/readme.txt"), "not a dataset\n").unwrap();
    fs::write(src.join("dir/sub/x.txt"), "x").unwrap();
    fs::write(src.join("top.txt"), "top").unwrap();
    write_pattern_raster(&root.join("pattern.bin"), 1000, 700);
    ok(
        None,
        &root,
        "gdal_translate",
        &[
            "-q",
            "-co",
            "TILED=NO",
            "pattern.bin",
            "src/raster/strip.tif",
        ],
    );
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
            "-co",
            "OVERVIEW_RESAMPLING=AVERAGE",
            "pattern.bin",
            "src/raster/cog.tif",
        ],
    );
    pack(&src, &root.join("a.corfs"), false);
    let a = corfs::Archive::open_mapped(&root.join("a.corfs")).unwrap();
    corfs::extract(&a, &root.join("plain")).unwrap();
    Fixture {
        _tmp: tmp,
        root,
        plugins,
    }
}

/// roads.shp/.shx/.dbf/.prj/.cpg (UTF-8) from the points GeoJSON.
fn shapefile(cwd: &Path, dst: &Path) {
    ok(
        None,
        cwd,
        "ogr2ogr",
        &[
            "-f",
            "ESRI Shapefile",
            "-lco",
            "ENCODING=UTF-8",
            dst.to_str().unwrap(),
            "points.geojson",
        ],
    );
    assert!(dst.with_extension("cpg").exists());
}

/// Stands for "GDAL says the path does not exist", whose wording varies by version.
const MISSING: &str = "<missing>";

fn pack(src: &Path, dst: &Path, case_insensitive: bool) {
    let opts = corfs::WriteOptions {
        case_insensitive,
        ..Default::default()
    };
    corfs::pack_dir(src, dst, opts).unwrap();
}

/// Same command on the archive path and on the plain path: outputs must be equal
/// once each path is replaced by a placeholder.
fn same_output(f: &Fixture, prog: &str, args: &[&str], vsi: &str, plain: &str) -> String {
    let run_with = |path: &str| {
        let mut a: Vec<&str> = args.to_vec();
        a.push(path);
        without(&ok(Some(&f.plugins), &f.root, prog, &a), path)
    };
    let got = run_with(vsi);
    let want = run_with(plain);
    assert_eq!(got, want, "{prog} output differs between {vsi} and {plain}");
    got
}

#[test]
fn plugin_is_loaded_from_gdal_driver_path() {
    if !gdal_available("plugin_is_loaded_from_gdal_driver_path") {
        return;
    }
    let f = fixture();
    let path = "/vsicorfs/a.corfs/raster/strip.tif";
    let r = run(
        Some(&f.plugins),
        &f.root,
        "gdalinfo",
        &[path],
        &[("CPL_DEBUG", "ON")],
    );
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert!(
        r.stderr.contains("gdal_corfs") && r.stderr.contains("using GDALRegister_corfs"),
        "{}",
        r.stderr
    );
    // Without the plugin GDAL does not know the prefix.
    let r = run(None, &f.root, "gdalinfo", &[path], &[]);
    assert!(r.failed_cleanly());
    assert!(says_missing(&r.messages()), "{}", r.messages());
    if !has_gdal_cli("plugin_is_loaded_from_gdal_driver_path") {
        return;
    }
    // The listing of a directory: names only, files first, then subdirectories.
    let out = ok(
        Some(&f.plugins),
        &f.root,
        "gdal",
        &["vsi", "list", "/vsicorfs/a.corfs/dir"],
    );
    let mut names: Vec<_> = out.lines().collect();
    names.sort();
    assert_eq!(
        names,
        [
            "readme.txt",
            "roads.cpg",
            "roads.dbf",
            "roads.prj",
            "roads.shp",
            "roads.shx",
            "sub"
        ]
    );
    let out = ok(
        Some(&f.plugins),
        &f.root,
        "gdal",
        &["vsi", "list", "/vsicorfs/a.corfs/"],
    );
    assert_eq!(
        out.lines().collect::<Vec<_>>(),
        ["top.txt", "dir", "raster"]
    );
}

#[test]
fn shapefile_matches_plain_files() {
    if !gdal_available("shapefile_matches_plain_files") {
        return;
    }
    let f = fixture();
    let out = same_output(
        &f,
        "ogrinfo",
        &["-al"],
        "/vsicorfs/a.corfs/dir/roads.shp",
        "plain/dir/roads.shp",
    );
    // The .cpg was found and honoured: attributes decode as UTF-8.
    assert!(
        out.contains("大阪駅") && out.contains("天王寺 ü é"),
        "{out}"
    );
    assert!(out.contains("Feature Count: 4"), "{out}");
    // Absolute archive path, and the archive given in braces.
    let abs = format!("/vsicorfs/{}/dir/roads.shp", f.p("a.corfs"));
    same_output(&f, "ogrinfo", &["-al"], &abs, "plain/dir/roads.shp");
    let braced = format!("/vsicorfs/{{{}}}/dir/roads.shp", f.p("a.corfs"));
    same_output(&f, "ogrinfo", &["-al"], &braced, "plain/dir/roads.shp");
    // A directory as the dataset: the driver lists it (read_dir) to find layers.
    let out = same_output(
        &f,
        "ogrinfo",
        &["-al"],
        "/vsicorfs/a.corfs/dir",
        "plain/dir",
    );
    assert!(out.contains("Layer name: roads"), "{out}");
    // And with a trailing slash.
    same_output(
        &f,
        "ogrinfo",
        &["-al"],
        "/vsicorfs/a.corfs/dir/",
        "plain/dir/",
    );
}

#[test]
fn rasters_match_plain_files() {
    if !gdal_available("rasters_match_plain_files") {
        return;
    }
    let f = fixture();
    for name in ["strip.tif", "cog.tif"] {
        let vsi = format!("/vsicorfs/a.corfs/raster/{name}");
        let plain = format!("plain/raster/{name}");
        let info = same_output(&f, "gdalinfo", &["-checksum"], &vsi, &plain);
        assert!(info.contains("Checksum="), "{info}");
        if name == "cog.tif" {
            assert!(info.contains("Overviews:"), "{info}");
        }
        // Full read, and a reduced one that reads the overviews of the COG.
        for (i, extra) in [&[][..], &["-outsize", "25%", "25%"][..]]
            .iter()
            .enumerate()
        {
            let png = |src: &str, out: &str| {
                let mut args = vec!["-q", "-of", "PNG"];
                args.extend_from_slice(extra);
                args.extend_from_slice(&[src, out]);
                ok(Some(&f.plugins), &f.root, "gdal_translate", &args);
                fs::read(f.root.join(out)).unwrap()
            };
            let a = png(&vsi, &format!("vsi-{i}-{name}.png"));
            let b = png(&plain, &format!("plain-{i}-{name}.png"));
            assert!(a == b, "{name} {extra:?}: PNG differs");
        }
    }
}

#[test]
fn writing_into_the_archive_fails_cleanly() {
    if !gdal_available("writing_into_the_archive_fails_cleanly") {
        return;
    }
    let f = fixture();
    let before = fs::read(f.root.join("a.corfs")).unwrap();
    let cases: [(&str, &[&str]); 3] = [
        (
            "gdal_translate",
            &["plain/raster/strip.tif", "/vsicorfs/a.corfs/new.tif"],
        ),
        (
            "gdal_translate",
            &[
                "-of",
                "COG",
                "plain/raster/strip.tif",
                "/vsicorfs/a.corfs/raster/strip.tif",
            ],
        ),
        (
            "ogr2ogr",
            &["/vsicorfs/a.corfs/dir/out.shp", "points.geojson"],
        ),
    ];
    for (prog, args) in cases {
        let r = run(Some(&f.plugins), &f.root, prog, args, &[]);
        assert!(
            r.failed_cleanly(),
            "{prog} {args:?}: {:?}\n{}",
            r.code,
            r.stderr
        );
        assert!(
            !r.messages().trim().is_empty(),
            "{prog} {args:?}: no message"
        );
        eprintln!("{prog} {args:?} -> {}", r.messages().trim());
    }
    // Updating an existing dataset in place.
    let r = run(
        Some(&f.plugins),
        &f.root,
        "ogrinfo",
        &[
            "-update",
            "-sql",
            "DELETE FROM roads",
            "/vsicorfs/a.corfs/dir/roads.shp",
        ],
        &[],
    );
    assert!(r.failed_cleanly(), "{:?}\n{}{}", r.code, r.stdout, r.stderr);
    eprintln!("ogrinfo -update -> {}", r.messages().trim());
    assert_eq!(fs::read(f.root.join("a.corfs")).unwrap(), before);
}

#[test]
fn broken_inputs_fail_with_a_message() {
    if !gdal_available("broken_inputs_fail_with_a_message") {
        return;
    }
    let f = fixture();
    let good = fs::read(f.root.join("a.corfs")).unwrap();
    fs::write(
        f.root.join("text.corfs"),
        "this is a text file, not an archive at all.......\n".repeat(4),
    )
    .unwrap();
    fs::write(f.root.join("truncated.corfs"), &good[..good.len() / 2]).unwrap();
    let header = *corfs::Archive::open_mapped(&f.root.join("a.corfs"))
        .unwrap()
        .header()
        .unwrap();
    let mut bad_root = good.clone();
    let r0 = header.root.offset as usize;
    for b in &mut bad_root[r0 + 4..r0 + 12] {
        *b ^= 0xA5;
    }
    fs::write(f.root.join("badroot.corfs"), &bad_root).unwrap();
    // The single index block is written after the file data, at the end of the
    // archive (the root sits in the reservation after the header).
    assert!(r0 < 4096 && good.len() > 8192);
    let mut bad_block = good.clone();
    let n = good.len();
    for b in &mut bad_block[n - 60..n - 20] {
        *b ^= 0x5A;
    }
    fs::write(f.root.join("badblock.corfs"), &bad_block).unwrap();
    let bb = corfs::Archive::open_mapped(&f.root.join("badblock.corfs")).unwrap();
    assert!(
        bb.verify().is_err(),
        "corruption should be in the index, not the root"
    );

    let cases: [(&str, &str, Option<&str>); 7] = [
        (
            "missing archive",
            "/vsicorfs/missing.corfs/raster/strip.tif",
            Some(MISSING),
        ),
        // GDAL stats without asking for an error message, then reports its own.
        (
            "missing inner path",
            "/vsicorfs/a.corfs/raster/nope.tif",
            Some(MISSING),
        ),
        (
            "not an archive",
            "/vsicorfs/text.corfs/raster/strip.tif",
            Some("not a readable CORFS archive"),
        ),
        (
            "truncated",
            "/vsicorfs/truncated.corfs/raster/strip.tif",
            Some("not a readable CORFS archive"),
        ),
        (
            "corrupt root",
            "/vsicorfs/badroot.corfs/raster/strip.tif",
            Some("not a readable CORFS archive"),
        ),
        (
            "corrupt index block",
            "/vsicorfs/badblock.corfs/raster/strip.tif",
            None,
        ),
        (
            // Supported since stage 2; this one simply does not exist.
            "missing archive behind /vsi",
            "/vsicorfs/{/vsimem/x.corfs}/raster/strip.tif",
            Some(MISSING),
        ),
    ];
    for (what, path, msg) in cases {
        for prog in ["gdalinfo", "ogrinfo"] {
            let r = run(Some(&f.plugins), &f.root, prog, &[path], &[]);
            assert!(
                r.failed_cleanly(),
                "{what} ({prog}): {:?}\n{}",
                r.code,
                r.stderr
            );
            let m = r.messages();
            assert!(!m.trim().is_empty(), "{what} ({prog}): no message");
            match msg {
                Some(MISSING) => assert!(
                    reports_missing(Some(&f.plugins), &f.root, prog, &[path], &m),
                    "{what} ({prog}): {m}"
                ),
                Some(want) => assert!(m.contains(want), "{what} ({prog}): {m}"),
                None => {}
            }
            eprintln!("{what} ({prog}) -> {}", m.trim().replace('\n', " | "));
        }
    }
}

#[test]
fn case_insensitive_archive() {
    if !gdal_available("case_insensitive_archive") {
        return;
    }
    let f = fixture();
    let src = f.root.join("src-ci");
    fs::create_dir_all(src.join("Dir")).unwrap();
    shapefile(&f.root, &src.join("Dir/roads.shp"));
    pack(&src, &f.root.join("ci.corfs"), true);
    // Not compared with the plain files: the layer is named after the path as typed
    // (`ROADS`), and the plain-file side would depend on the host file system's case rule.
    for path in [
        "/vsicorfs/ci.corfs/DIR/ROADS.SHP",
        "/vsicorfs/ci.corfs/dir/Roads.Shp",
    ] {
        let out = ok(Some(&f.plugins), &f.root, "ogrinfo", &["-al", path]);
        assert!(out.contains("Feature Count: 4"), "{out}");
        // Sidecars (.shx/.dbf/.prj/.cpg) were found in another case too.
        assert!(out.contains("大阪駅") && out.contains("WGS 84"), "{out}");
    }
    if !has_gdal_cli("case_insensitive_archive") {
        return;
    }
    // Listings give the stored names, in lower case: the spelling `Dir` is not kept.
    let out = ok(
        Some(&f.plugins),
        &f.root,
        "gdal",
        &["vsi", "list", "/vsicorfs/ci.corfs/"],
    );
    assert_eq!(out.trim(), "dir");
    let out = ok(
        Some(&f.plugins),
        &f.root,
        "gdal",
        &["vsi", "list", "/vsicorfs/ci.corfs/DIR"],
    );
    assert!(out.lines().any(|l| l == "roads.shp"), "{out}");
}

#[test]
fn big_directory_beyond_readdir_limit() {
    if !gdal_available("big_directory_beyond_readdir_limit") {
        return;
    }
    let f = fixture();
    let src = f.root.join("src-big");
    fs::create_dir_all(src.join("big")).unwrap();
    for i in 0..5000 {
        fs::write(src.join(format!("big/f{i:05}.txt")), i.to_string()).unwrap();
    }
    shapefile(&f.root, &src.join("big/roads.shp"));
    // A raster with an external overview file, found as a sibling.
    fs::copy(f.root.join("plain/raster/strip.tif"), src.join("big/x.tif")).unwrap();
    ok(
        None,
        &f.root,
        "gdaladdo",
        &["-q", "-ro", "src-big/big/x.tif", "2", "4"],
    );
    pack(&src, &f.root.join("big.corfs"), false);

    // The Shapefile driver (GDAL 3.12) opens its sidecars by name and does not list
    // the directory, so the limit does not come into play.
    let out = same_output(
        &f,
        "ogrinfo",
        &["-al"],
        "/vsicorfs/big.corfs/big/roads.shp",
        "src-big/big/roads.shp",
    );
    assert!(out.contains("大阪駅"), "the .cpg must be found: {out}");

    // GeoTIFF does list it. With more than GDAL_READDIR_LIMIT_ON_OPEN (1000) entries
    // GDAL drops the listing (`read_dir` returns limit + 1 names to say so) and probes
    // each candidate sidecar with stat/open instead; the .ovr is still found.
    let out = same_output(
        &f,
        "gdalinfo",
        &["-checksum"],
        "/vsicorfs/big.corfs/big/x.tif",
        "src-big/big/x.tif",
    );
    assert!(out.contains("Overviews: 500x350, 250x175"), "{out}");
    let r = run(
        Some(&f.plugins),
        &f.root,
        "gdalinfo",
        &["/vsicorfs/big.corfs/big/x.tif"],
        &[("CPL_DEBUG", "ON")],
    );
    assert_eq!(r.code, Some(0), "{}", r.stderr);
    assert!(
        r.stderr.contains("GDAL_READDIR_LIMIT_ON_OPEN reached"),
        "{}",
        r.stderr
    );
}
