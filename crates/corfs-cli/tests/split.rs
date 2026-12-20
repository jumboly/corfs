//! `corfs pack --split-depth`: the split archives must read back, each through the
//! archive named after its directory, as exactly the source tree below the split depth
//! (the files above it are left out, and counted on stderr), and every refusal must
//! happen before anything is written (a failure while packing is the one exception: it
//! leaves the archives written so far, and says so).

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

/// Every file of `src` below the split `depth` is the file's bytes in the archive
/// named after its first `depth` components (as an application would pick it), and
/// every directory at or below the depth is a directory there; files above the depth
/// are in no archive. Returns the archives found, sorted.
fn assert_reads_back(src: &Path, out: &Path, depth: usize) -> Vec<String> {
    let archive = |rel: &str| {
        let dir: Vec<&str> = rel.split('/').take(depth).collect();
        let file = out.join(format!("{}.corfs", dir.join("/")));
        corfs::Archive::open_mapped(&file).unwrap()
    };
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
            let level = rel.split('/').count();
            if e.file_type().unwrap().is_dir() {
                if level >= depth {
                    let a = archive(&rel);
                    assert_eq!(a.stat(&rel).unwrap(), Some(corfs::Stat::Dir), "dir {rel}");
                }
                walk.push(e.path());
            } else if level > depth {
                let want = fs::read(e.path()).unwrap();
                let a = archive(&rel);
                assert_eq!(a.get(&rel).unwrap().as_deref(), Some(&want[..]), "{rel}");
                files += 1;
            }
        }
    }
    assert!(files > 0);
    archives(out)
}

/// The archives under `out`, as paths relative to it, sorted.
fn archives(out: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut walk = vec![out.to_path_buf()];
    while let Some(dir) = walk.pop() {
        for e in fs::read_dir(&dir).unwrap() {
            let e = e.unwrap();
            if e.file_type().unwrap().is_dir() {
                walk.push(e.path());
            } else {
                let path = e.path();
                let rel = path.strip_prefix(out).unwrap().to_string_lossy();
                found.push(rel.replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

#[test]
fn split_depth_two_packs_each_directory_at_it() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    tree(&src);
    let out = tmp.path().join("out");
    let run = split(&src, &out, "2", &[]);
    let err = String::from_utf8_lossy(&run.stderr).into_owned();
    let s = ok(run);
    assert!(s.contains("archives:      2"), "{s}");
    assert!(s.contains("14.corfs: 2 files"), "{s}");
    // `readme.txt` and `tiles/top.txt` are above depth 2; `empty` does not reach it.
    assert_eq!(
        err,
        "corfs: warning: 2 file(s) above depth 2 left out: only the directories at depth 2 are packed\n"
    );
    // One archive per directory at the depth, named after it; nothing else is written.
    assert_eq!(
        assert_reads_back(&src, &out, 2),
        ["tiles/14.corfs", "tiles/15.corfs"]
    );
    // A split archive holds complete paths, not paths below its directory.
    let t14 = corfs::Archive::open_mapped(&out.join("tiles/14.corfs")).unwrap();
    assert_eq!(
        t14.get("tiles/14/56/a.png").unwrap().as_deref(),
        Some(&b"a"[..])
    );
    assert_eq!(t14.get("56/a.png").unwrap(), None);
    // Nothing else: not the files above the depth, not the other split directory.
    assert_eq!(t14.get("tiles/top.txt").unwrap(), None);
    assert_eq!(t14.stat("tiles/15").unwrap(), None);
    assert_eq!(t14.read_dir("tiles").unwrap().len(), 1);
    ok(corfs(&[&"verify", &out.join("tiles/15.corfs")]));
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
    assert!(s.contains("archives:      2"), "{s}");
    assert_eq!(assert_reads_back(&src, &out, 1), ["a.corfs", "b.corfs"]);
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
    // The archives keep the names of the directories they come from; inside, the
    // paths are stored in lower case and looked up in any spelling.
    assert_eq!(archives(&out), ["A.corfs", "B.corfs"]);
    let a = corfs::Archive::open_mapped(&out.join("A.corfs")).unwrap();
    assert!(a.header().case_insensitive);
    assert_eq!(a.get("a/X.txt").unwrap().as_deref(), Some(&b"same"[..]));
    assert_eq!(a.read_dir("").unwrap()[0].name, "a");
    // `--dedup archive` stored the two equal files once.
    let s = ok(corfs(&[&"info", &out.join("A.corfs")]));
    assert!(s.contains("files:         2"), "{s}");
    let x = a.stat("a/x.txt").unwrap();
    assert_eq!(x, a.stat("a/y.txt").unwrap());
    assert!(
        corfs::Archive::open_mapped(&out.join("B.corfs"))
            .unwrap()
            .header()
            .case_insensitive
    );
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
    assert_eq!(archives(&out), ["keep.txt"]);

    // The output directory inside the source.
    let e = fail(split(&src, &src.join("out"), "2", &[]));
    assert!(e.contains("must not be inside the source"), "{e}");
    assert!(!src.join("out").exists());

    // Depth 0 would not split: an argument error, before anything is looked at.
    let out0 = tmp.path().join("out-0");
    let e = fail(split(&src, &out0, "0", &[]));
    assert!(e.contains("--split-depth 0"), "{e}");
    assert!(!out0.exists());

    // No directory reaches the depth: nothing to pack.
    for (depth, src) in [("9", src.clone()), ("1", tmp.path().join("src-e"))] {
        fs::create_dir_all(&src).unwrap();
        let out_e = tmp.path().join(format!("out-e{depth}"));
        let e = fail(split(&src, &out_e, depth, &[]));
        assert!(e.contains(&format!("no directory at depth {depth}")), "{e}");
        assert!(!out_e.exists());
    }

    // Directories that are the same path ignoring case, with --ignore-case. A
    // case-insensitive filesystem (the usual macOS and Windows volumes) cannot hold
    // the two spellings side by side in the first place (they merge into one
    // directory), so this refusal can only be exercised where the filesystem keeps
    // them apart.
    let src_ci = tmp.path().join("src-ci");
    write(&src_ci, "Tiles/a/x.txt", "x");
    if !src_ci.join("tiles").exists() {
        write(&src_ci, "tiles/a/y.txt", "y");
        let out_ci = tmp.path().join("out-ci");
        let e = fail(split(&src_ci, &out_ci, "2", &["--ignore-case"]));
        assert!(e.contains("are the same path ignoring case"), "{e}");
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

/// Any name the filesystem holds names an archive: the names are only file names.
#[test]
fn any_directory_name_is_an_archive_name() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "日本 語/z.txt", "z");
    write(&src, "root/x.txt", "x");
    let out = tmp.path().join("out");
    ok(split(&src, &out, "1", &[]));
    assert_eq!(
        assert_reads_back(&src, &out, 1),
        ["root.corfs", "日本 語.corfs"]
    );
}

#[cfg(unix)]
#[test]
fn a_failure_partway_leaves_the_archives_written() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write(&src, "a/x.txt", "x");
    write(&src, "b/y.txt", "y");
    // A symlink inside a split directory: its pack refuses it, after the archive of
    // "a" has been written (directories are packed in path order).
    std::os::unix::fs::symlink("y.txt", src.join("b/link")).unwrap();
    let out = tmp.path().join("out");
    let e = fail(split(&src, &out, "1", &[]));
    assert!(e.contains("not a regular file or directory"), "{e}");
    assert!(e.contains("1 archive(s) already written"), "{e}");
    assert_eq!(archives(&out), ["a.corfs"]);
    // And the leftovers block a second attempt until removed.
    let e = fail(split(&src, &out, "1", &[]));
    assert!(e.contains("not empty"), "{e}");
}
