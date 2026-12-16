//! `corfs pack --split-depth`: the split archives and the manifest must read back
//! through a collection as exactly the source tree below the split depth (the files
//! above it are left out, and counted on stderr), and every refusal must happen
//! before anything is written (a failure while packing is the one exception: it
//! leaves the archives written so far and no manifest, and says so).

use std::fs;
use std::path::Path;
use std::process::{Command, Output};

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

fn write(root: &Path, p: &str, data: &str) {
    let path = root.join(p);
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// A tree with files at every level around the split depth 2, an empty directory
/// above it, and a deeper subtree below one split directory.
fn tree(root: &Path) {
    write(root, "readme.txt", "root\n");
    write(root, "tiles/top.txt", "top\n");
    write(root, "tiles/14/56/a.png", "a");
    write(root, "tiles/14/57/b.png", "b");
    write(root, "tiles/15/1/c.png", "c");
    write(root, "tiles/15/1/deep/d.png", "d");
    fs::create_dir_all(root.join("empty")).unwrap();
}

fn split(src: &Path, out: &Path, depth: &str, extra: &[&str]) -> Output {
    let mut args: Vec<&dyn AsRef<std::ffi::OsStr>> =
        vec![&"pack", &"--split-depth", &depth, &src, &out];
    args.extend(extra.iter().map(|s| s as &dyn AsRef<std::ffi::OsStr>));
    corfs(&args)
}

/// Every file of `src` below the split `depth`, read through the collection at
/// `manifest`, is the file's bytes, and every directory at or below the depth is a
/// directory there; files above the depth are not there.
fn assert_reads_back(src: &Path, manifest: &Path, depth: usize) {
    let a = corfs::Archive::open_collection_mapped(manifest).unwrap();
    let mut files = 0;
    let mut walk = vec![src.to_path_buf()];
    while let Some(dir) = walk.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            let rel = e
                .path()
                .strip_prefix(src)
                .unwrap()
                .to_string_lossy()
                .replace('\\', "/");
            let below = rel.split('/').count() > depth;
            if e.file_type().unwrap().is_dir() {
                if rel.split('/').count() >= depth {
                    assert_eq!(a.stat(&rel).unwrap(), Some(corfs::Stat::Dir), "dir {rel}");
                }
                walk.push(e.path());
            } else if below {
                let want = fs::read(e.path()).unwrap();
                assert_eq!(a.get(&rel).unwrap().as_deref(), Some(&want[..]), "{rel}");
                files += 1;
            } else {
                assert_eq!(a.stat(&rel).unwrap(), None, "left out: {rel}");
            }
        }
    }
    assert!(files > 0);
}

fn row_paths(out: &Path) -> Vec<String> {
    let m =
        corfs::collection::Manifest::parse(&fs::read(out.join("collection.corfs.json")).unwrap())
            .unwrap();
    m.rows.into_iter().map(|r| r.path).collect()
}

#[test]
fn split_depth_two_reads_everything_below_it_through_the_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let out = tmp.path().join("out");
    let run = split(&src, &out, "2", &[]);
    let err = String::from_utf8_lossy(&run.stderr).into_owned();
    let s = ok(run);
    assert!(s.contains("rows:          2"), "{s}");
    // `readme.txt` and `tiles/top.txt` are above depth 2; `empty` does not reach it.
    assert_eq!(
        err,
        "corfs: warning: 2 file(s) above depth 2 left out: only the directories at depth 2 are packed\n"
    );
    // One row per directory at the depth, none covering another; no root row.
    assert_eq!(row_paths(&out), ["tiles/14", "tiles/15"]);
    assert!(!out.join("root.corfs").exists());
    // The archives lie where the rows' references say, mirroring the split paths.
    for f in ["tiles/14.corfs", "tiles/15.corfs", "collection.corfs.json"] {
        assert!(out.join(f).is_file(), "{f}");
    }
    let m = out.join("collection.corfs.json");
    assert_reads_back(&src, &m, 2);
    let a = corfs::Archive::open_collection_mapped(&m).unwrap();
    assert_eq!(a.stat("empty").unwrap(), None);
    assert_eq!(a.read_dir("tiles").unwrap().len(), 2);
    // A split archive holds complete paths, not paths below its row.
    let t14 = corfs::Archive::open_mapped(&out.join("tiles/14.corfs")).unwrap();
    assert_eq!(
        t14.get("tiles/14/56/a.png").unwrap().as_deref(),
        Some(&b"a"[..])
    );
    assert_eq!(t14.get("56/a.png").unwrap(), None);
    // Nothing else: not the files above the depth, not the other split directory.
    assert_eq!(t14.get("tiles/top.txt").unwrap(), None);
    assert_eq!(t14.stat("tiles/15").unwrap(), None);
    let c = ok(corfs(&[&"collection", &"check", &m]));
    assert!(c.contains("ok: 2 rows, 2 archives"), "{c}");
}

#[test]
fn nothing_above_the_depth_says_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "a/x.txt", "x");
    write(&src, "b/y.txt", "y");
    let out = tmp.path().join("out");
    let run = split(&src, &out, "1", &[]);
    assert_eq!(String::from_utf8_lossy(&run.stderr), "");
    let s = ok(run);
    assert!(s.contains("rows:          2"), "{s}");
    assert_eq!(row_paths(&out), ["a", "b"]);
    assert_reads_back(&src, &out.join("collection.corfs.json"), 1);
}

#[test]
fn split_options_apply_to_every_archive() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "A/x.txt", "same");
    write(&src, "A/y.txt", "same");
    write(&src, "B/z.txt", "same");
    let out = tmp.path().join("out");
    ok(split(
        &src,
        &out,
        "1",
        &["--dedup", "archive", "--ignore-case"],
    ));
    let m =
        corfs::collection::Manifest::parse(&fs::read(out.join("collection.corfs.json")).unwrap())
            .unwrap();
    assert!(m.case_insensitive);
    // Row paths are written in lower case, as the archives store their paths.
    let rows: Vec<&str> = m.rows.iter().map(|r| r.path.as_str()).collect();
    assert_eq!(rows, ["a", "b"]);
    let a = corfs::Archive::open_collection_mapped(&out.join("collection.corfs.json")).unwrap();
    // Looked up in another spelling, as an --ignore-case collection allows.
    assert_eq!(a.get("a/X.txt").unwrap().as_deref(), Some(&b"same"[..]));
}

#[test]
fn refusals_write_nothing() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);

    // The output directory is not empty.
    let out = tmp.path().join("busy");
    fs::create_dir_all(&out).unwrap();
    fs::write(out.join("keep.txt"), "keep").unwrap();
    let e = fail(split(&src, &out, "2", &[]));
    assert!(e.contains("not empty"), "{e}");
    assert_eq!(fs::read(out.join("keep.txt")).unwrap(), b"keep");
    assert!(!out.join("collection.corfs.json").exists());

    // The output directory inside the source.
    let e = fail(split(&src, &src.join("out"), "2", &[]));
    assert!(e.contains("must not be inside the source"), "{e}");
    assert!(!src.join("out").exists());

    // Depth 0 would not split: an argument error, before anything is looked at.
    let out0 = tmp.path().join("out-0");
    let e = fail(split(&src, &out0, "0", &[]));
    assert!(e.contains("--split-depth 0"), "{e}");
    assert!(!out0.exists());

    // No directory reaches the depth: nothing to pack, and no empty collection.
    for (depth, src) in [("9", src.clone()), ("1", tmp.path().join("src-e"))] {
        fs::create_dir_all(&src).unwrap();
        let out_e = tmp.path().join(format!("out-e{depth}"));
        let e = fail(split(&src, &out_e, depth, &[]));
        assert!(e.contains(&format!("no directory at depth {depth}")), "{e}");
        assert!(!out_e.exists());
    }

    // A directory a manifest cannot name.
    let src_jp = tmp.path().join("src-jp");
    write(&src_jp, "日本/z.txt", "z");
    let out_jp = tmp.path().join("out-jp");
    let e = fail(split(&src_jp, &out_jp, "1", &[]));
    assert!(e.contains("cannot be written in a manifest"), "{e}");
    assert!(!out_jp.exists());

    // Rows whose spellings a case-insensitive manifest cannot hold. A
    // case-insensitive filesystem (the usual macOS and Windows volumes) cannot
    // hold the two spellings side by side in the first place — they merge into
    // one directory, and the rows it yields are valid — so this refusal can
    // only be exercised where the filesystem keeps them apart.
    let src_ci = tmp.path().join("src-ci");
    write(&src_ci, "Tiles/a/x.txt", "x");
    if !src_ci.join("tiles").exists() {
        write(&src_ci, "tiles/a/y.txt", "y");
        let out_ci = tmp.path().join("out-ci");
        let e = fail(split(&src_ci, &out_ci, "2", &["--ignore-case"]));
        assert!(e.contains("do not make a valid manifest"), "{e}");
        assert!(!out_ci.exists());
    }

    // --expand changes the tree's shape; the split does not take it.
    let e = fail(split(
        &src,
        &tmp.path().join("out-x"),
        "1",
        &["--expand", "zip"],
    ));
    assert!(e.contains("cannot be combined with --expand"), "{e}");
}

/// A directory named `root` is a row like any other (the root row and its
/// `root.corfs` are gone).
#[test]
fn a_directory_named_root_is_a_row() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "root/x.txt", "x");
    write(&src, "top.txt", "t");
    let out = tmp.path().join("out");
    ok(split(&src, &out, "1", &[]));
    assert_eq!(row_paths(&out), ["root"]);
    assert!(out.join("root.corfs").is_file());
    assert_reads_back(&src, &out.join("collection.corfs.json"), 1);
}

#[cfg(unix)]
#[test]
fn a_failure_partway_leaves_the_archives_and_no_manifest() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "a/x.txt", "x");
    write(&src, "b/y.txt", "y");
    // A symlink inside a split directory: its pack refuses it, after the archive of
    // row "a" has been written (rows are packed in path order).
    std::os::unix::fs::symlink("y.txt", src.join("b/link")).unwrap();
    let out = tmp.path().join("out");
    let e = fail(split(&src, &out, "1", &[]));
    assert!(e.contains("not a regular file or directory"), "{e}");
    assert!(e.contains("remain"), "{e}");
    assert!(out.join("a.corfs").is_file());
    assert!(!out.join("collection.corfs.json").exists());
    // And the leftovers block a second attempt until removed.
    let e = fail(split(&src, &out, "1", &[]));
    assert!(e.contains("not empty"), "{e}");
}
