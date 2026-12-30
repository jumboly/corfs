//! `--split-depth`, `--only`, and that the archives are, byte for byte, those of `corfs pack`:
//! the volumes' contents are written out as ordinary files (from what `make-testvol.sh` put
//! there, not from what the tool reads) and packed with the code of the `corfs` command.

mod common;

/// `corfs pack --split-depth` itself. It is in a program, not a library, so its source is
/// compiled in here.
#[path = "../../../crates/corfs-cli/src/split.rs"]
mod corfs_split;

use common::{Volume, fail, ok, run, value};
use corfs::{Archive, Dedup, WriteOptions};
use std::ffi::OsStr;
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};
use std::process::Output;

fn write(path: PathBuf, data: impl AsRef<[u8]>) {
    fs::create_dir_all(path.parent().unwrap()).unwrap();
    fs::write(path, data).unwrap();
}

/// `plain` of testvol.gz.
fn plain(dir: &Path) {
    fs::create_dir_all(dir.join("empty-dir")).unwrap();
    write(dir.join("empty-file"), "");
    write(dir.join("resident"), "12345");
    write(dir.join("nonresident"), "12345".repeat(600));
    let mut sparse = vec![0; 500_005];
    sparse[..5].copy_from_slice(b"12345");
    sparse[500_000..].copy_from_slice(b"11111");
    write(dir.join("sparse"), sparse);
    let big: String = (0..20000).map(|i| format!("line {i}\n")).collect();
    write(dir.join("big"), big);
    write(dir.join("hardlink-a"), "linked");
    write(dir.join("hardlink-b"), "linked");
    write(dir.join("with-stream"), "main");
    write(dir.join("caf\u{e9}"), "caf");
    for i in 0..300 {
        write(dir.join(format!("many/f{i}")), i.to_string());
    }
}

/// All of testvol512.gz.
fn many(dir: &Path) {
    for i in 0..512 {
        write(dir.join(format!("many/{i}/f")), i.to_string());
    }
}

/// The files under `dir`, as paths relative to it, sorted.
fn files(dir: &Path) -> Vec<String> {
    let mut found = Vec::new();
    let mut walk = vec![dir.to_path_buf()];
    while let Some(d) = walk.pop() {
        for e in fs::read_dir(&d).unwrap() {
            let path = e.unwrap().path();
            if path.is_dir() {
                walk.push(path);
            } else {
                let rel = path.strip_prefix(dir).unwrap().to_string_lossy();
                found.push(rel.replace('\\', "/"));
            }
        }
    }
    found.sort();
    found
}

fn same_files(a: &Path, b: &Path) -> usize {
    let names = files(a);
    assert_eq!(names, files(b));
    for f in &names {
        assert!(
            fs::read(a.join(f)).unwrap() == fs::read(b.join(f)).unwrap(),
            "{f} differs"
        );
    }
    names.len()
}

fn split(img: &Path, dir: &str, out: &Path, depth: &str, extra: &[&str]) -> Output {
    let mut args: Vec<&dyn AsRef<OsStr>> = vec![&img, &dir, &out, &"--split-depth", &depth];
    args.extend(extra.iter().map(|s| s as &dyn AsRef<OsStr>));
    run(&args)
}

/// The options tried, as arguments and as `corfs` takes them.
fn options() -> [(&'static [&'static str], WriteOptions); 3] {
    let default = WriteOptions::default();
    [
        (&[], default),
        (
            &["--ignore-case", "--dedup", "archive"],
            WriteOptions {
                case_insensitive: true,
                dedup: Dedup::Archive,
                ..default
            },
        ),
        (
            &["--dedup", "directory", "--block-size", "512"],
            WriteOptions {
                dedup: Dedup::Directory,
                block_size: 512,
                ..default
            },
        ),
    ]
}

#[test]
fn one_archive_is_the_one_corfs_pack_makes() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let src = t.path().join("src");
    plain(&src);
    for (i, (args, opts)) in options().into_iter().enumerate() {
        let (got, want) = (
            t.path().join(format!("g{i}")),
            t.path().join(format!("w{i}")),
        );
        let mut all: Vec<&dyn AsRef<OsStr>> = vec![&img, &"plain", &got];
        all.extend(args.iter().map(|s| s as &dyn AsRef<OsStr>));
        ok(run(&all));
        corfs::pack_dir(&src, &want, opts).unwrap();
        assert!(
            fs::read(got).unwrap() == fs::read(want).unwrap(),
            "{args:?}"
        );
    }
}

#[test]
fn split_archives_are_those_corfs_pack_makes() {
    let t = tempfile::tempdir().unwrap();
    // The options once each on few archives; 512 of them take their time.
    for (vol, dir, depth, tree, count, tried) in [
        ("testvol.gz", "plain", 1, plain as fn(&Path), 2, 3),
        ("testvol512.gz", "", 1, many, 1, 3),
        ("testvol512.gz", "", 2, many, 512, 1),
    ] {
        let t = tempfile::tempdir_in(t.path()).unwrap();
        let img = Volume::open(vol).write(t.path());
        let src = t.path().join("src");
        tree(&src);
        for (i, (args, opts)) in options().into_iter().enumerate().take(tried) {
            let (got, want) = (
                t.path().join(format!("g{i}")),
                t.path().join(format!("w{i}")),
            );
            ok(split(&img, dir, &got, &depth.to_string(), args));
            corfs_split::run(&src, &want, depth, &[], opts, &mut |_, _| {
                ControlFlow::Continue(())
            })
            .unwrap();
            assert_eq!(same_files(&got, &want), count, "{vol} {depth} {args:?}");
        }
    }
}

#[test]
fn only_makes_the_same_archives_as_corfs_pack_with_only() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol512.gz").write(t.path());
    let (part, want) = (t.path().join("part"), t.path().join("want"));
    // Out of order, and one of them twice.
    let mut args = vec!["--only", "many/7", "--only", "many/10"];
    args.extend(["--only", "many/7"]);
    let s = ok(split(&img, "", &part, "2", &args));
    assert_eq!(files(&part), ["many/10.corfs", "many/7.corfs"]);
    let src = t.path().join("src");
    many(&src);
    let only = ["many/7", "many/10"].map(str::to_owned);
    let opts = WriteOptions::default();
    corfs_split::run(&src, &want, 2, &only, opts, &mut |_, _| {
        ControlFlow::Continue(())
    })
    .unwrap();
    same_files(&part, &want);
    let a = Archive::open_mapped(&part.join("many/10.corfs")).unwrap();
    assert_eq!(a.get("many/10/f").unwrap().as_deref(), Some(&b"10"[..]));
    // The counts are of all archives.
    for line in [
        "archives:      2\n",
        "files:         2\n",
        "source bytes:  3\n",
    ] {
        assert!(s.contains(line), "{s}");
    }
}

#[test]
fn only_must_name_a_directory_at_the_depth() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let out = t.path().join("out");
    for bad in [
        "nope",
        "Many",
        "many/",
        "resident",
        "plain/many",
        "many/f1",
        "",
    ] {
        // A good name beside it does not get its archive written either.
        let args = ["--only", "many", "--only", bad];
        let e = fail(split(&img, "plain", &out, "1", &args));
        assert!(e.contains(&format!("--only {bad}: no directory at")), "{e}");
        assert!(!out.exists(), "{bad}");
    }
    let run = run(&[&img, &"plain", &out, &"--only", &"many"]);
    assert_eq!(run.status.code(), Some(2));
    assert!(String::from_utf8_lossy(&run.stderr).contains("--split-depth"));
}

#[test]
fn refusals_write_nothing() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let out = t.path().join("out");
    let e = fail(split(&img, "plain", &out, "0", &[]));
    assert!(e.contains("--split-depth 0"), "{e}");
    let e = fail(split(&img, "plain", &out, "9", &[]));
    assert!(e.contains("no directory at depth 9"), "{e}");
    assert!(!out.exists());

    write(out.join("keep.txt"), "");
    let e = fail(split(&img, "plain", &out, "1", &[]));
    assert!(e.contains("not empty") && !e.contains("corfs-tmp"), "{e}");
    write(out.join("p/.a.corfs.1.0.corfs-tmp"), "");
    let e = fail(split(&img, "plain", &out, "1", &[]));
    assert!(!e.contains("corfs-tmp"), "deeper than a split writes: {e}");
    let e = fail(split(&img, "plain", &out, "2", &[]));
    assert!(e.contains("1 temporary file(s) (*.corfs-tmp)"), "{e}");
    assert_eq!(files(&out), ["keep.txt", "p/.a.corfs.1.0.corfs-tmp"]);
}

#[test]
fn directories_equal_ignoring_case_are_refused_even_with_only() {
    let t = tempfile::tempdir().unwrap();
    let mut v = Volume::open("testvol512.gz");
    v.rename("many", "10", "aB");
    v.rename("many", "11", "Ab");
    let img = v.write(t.path());
    let out = t.path().join("out");
    for only in [&[][..], &["--only", "aB"], &["--only", "Ab"]] {
        let args = [&["--ignore-case"][..], only].concat();
        let e = fail(split(&img, "many", &out, "1", &args));
        assert!(
            e.contains("Ab and aB are the same path ignoring case"),
            "{e}"
        );
        assert!(!out.exists());
    }
    // Otherwise they are two directories like any others.
    ok(split(&img, "many", &out, "1", &["--only", "aB"]));
    assert_eq!(files(&out), ["aB.corfs"]);
}

#[test]
fn a_directory_name_cannot_lead_out_of_the_output_directory() {
    let t = tempfile::tempdir().unwrap();
    for name in ["..", "C:", "a\\", "a."] {
        let mut v = Volume::open("testvol512.gz");
        v.rename("many", "10", name);
        let img = v.write(t.path());
        let out = t.path().join("out");
        let e = fail(split(&img, "many", &out, "1", &[]));
        assert!(e.contains("cannot be named after this directory"), "{e}");
        assert!(!out.exists());
    }
}

#[test]
fn files_above_the_depth_are_counted_on_stderr() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let run = split(&img, "plain", &t.path().join("a"), "1", &["--progress"]);
    let err = String::from_utf8_lossy(&run.stderr).into_owned();
    assert!(
        err.contains("warning: 9 file(s) above depth 1 left out"),
        "{err}"
    );
    assert!(err.contains("\n[1/2] "), "{err}");
    let s = ok(run);
    assert!(s.contains("files:         300\n"), "{s}");
    let run = split(&img, "compressed", &t.path().join("b"), "1", &[]);
    assert_eq!(String::from_utf8_lossy(&run.stderr), "");
}

#[test]
fn a_failure_partway_leaves_the_archives_written_and_says_so() {
    let t = tempfile::tempdir().unwrap();
    let img = Volume::open("testvol.gz").write(t.path());
    let out = t.path().join("out");
    // The root's directories in order: `compressed`, then `encrypted`, which is refused.
    let e = fail(split(&img, "", &out, "1", &[]));
    assert!(e.contains("encrypted NTFS data"), "{e}");
    assert!(e.contains("1 archive(s) already written"), "{e}");
    assert!(e.contains("with --only"), "{e}");
    assert_eq!(files(&out), ["compressed.corfs"]);
}

#[test]
fn a_failure_of_the_first_archive_leaves_nothing() {
    let t = tempfile::tempdir().unwrap();
    let mut v = Volume::open("testvol512.gz");
    v.edit(v.find("many/0/f"), |r| {
        let attributes = value(r, 0x10) + 0x20;
        r[attributes + 1] |= 0x40; // encrypted
    });
    let img = v.write(t.path());
    let out = t.path().join("out");
    let e = fail(split(&img, "", &out, "2", &[]));
    assert!(e.contains("many/0/f: encrypted"), "{e}");
    assert!(!e.contains("already written"), "{e}");
    assert!(!out.exists());
    // A directory that was there before stays, without what the run made in it.
    fs::create_dir(&out).unwrap();
    fail(split(&img, "", &out, "2", &[]));
    assert_eq!(fs::read_dir(&out).unwrap().count(), 0);
}
