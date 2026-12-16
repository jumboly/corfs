//! `merge`: joining archives must give exactly the archive that packing the union of
//! their trees gives, and must refuse inputs that overlap in files.

mod common;

use common::{Rng, Tree, random_tree, write_tree};
use corfs::{Dedup, WriteOptions, merge, pack_dir};
use std::fs;
use std::ops::ControlFlow;
use std::path::{Path, PathBuf};

fn none(_: &corfs::Progress<'_>) -> ControlFlow<()> {
    ControlFlow::Continue(())
}

/// Ancestors of `path` (not itself), as directory entries.
fn with_parents(part: &mut Tree, path: &str) {
    let mut p = path;
    while let Some((parent, _)) = p.rsplit_once('/') {
        part.insert(parent.to_owned(), None);
        p = parent;
    }
}

/// Splits `t` into `k` trees whose union is `t`: each file goes to one of them, each
/// directory to one or more (so directories are shared, some empty in one part and
/// full in another), with its ancestors.
fn split(t: &Tree, k: usize, rng: &mut Rng) -> Vec<Tree> {
    let mut parts = vec![Tree::new(); k];
    for (p, v) in t {
        let mut to = vec![rng.below(k)];
        if v.is_none() && rng.below(2) == 0 {
            to.push(rng.below(k));
        }
        for i in to {
            parts[i].insert(p.clone(), v.clone());
            with_parents(&mut parts[i], p);
        }
    }
    parts
}

/// Packs each part and the union under `opts`, merges the parts, and compares.
fn check(parts: &[Tree], union: &Tree, opts: WriteOptions) {
    let tmp = tempfile::tempdir().unwrap();
    let mut inputs = Vec::new();
    for (i, part) in parts.iter().enumerate() {
        let src = tmp.path().join(format!("p{i}"));
        write_tree(&src, part);
        let ar = tmp.path().join(format!("p{i}.corfs"));
        // The inputs' own layout must not matter: pack them with other options.
        let input_opts = WriteOptions {
            dedup: Dedup::None,
            block_size: 97 + i * 50,
            ..opts
        };
        pack_dir(&src, &ar, input_opts).unwrap();
        inputs.push(ar);
    }
    let src = tmp.path().join("union");
    write_tree(&src, union);
    let packed = tmp.path().join("union.corfs");
    let ps = pack_dir(&src, &packed, opts).unwrap();
    let merged = tmp.path().join("merged.corfs");
    let ms = merge(&inputs, &merged, opts, none).unwrap();
    assert_eq!(ps, ms);
    assert!(
        fs::read(&packed).unwrap() == fs::read(&merged).unwrap(),
        "{opts:?}: merge differs from packing the union"
    );
}

const DEDUPS: [Dedup; 3] = [Dedup::None, Dedup::Directory, Dedup::Archive];

#[test]
fn merge_equals_pack_of_the_union() {
    for seed in 0..12 {
        let t = random_tree(seed);
        let mut rng = Rng::new(seed + 100);
        let k = 2 + rng.below(3);
        let mut parts = split(&t, k, &mut rng);
        // An empty input changes nothing.
        parts.insert(rng.below(parts.len() + 1), Tree::new());
        for dedup in DEDUPS {
            for case_insensitive in [false, true] {
                let opts = WriteOptions {
                    dedup,
                    block_size: 200,
                    case_insensitive,
                    ..Default::default()
                };
                check(&parts, &t, opts);
            }
        }
    }
}

/// The use the merge is for: regions packed apart, joined without changing a path.
#[test]
fn regions_sharing_directories() {
    let file = |p: &str, d: &str| (p.to_owned(), Some(d.as_bytes().to_vec()));
    let region = |y: u32| -> Tree {
        let mut t: Tree = (0..5)
            .map(|x| file(&format!("tiles/18/909/{y}/{x}.png"), "same tile"))
            .collect();
        t.insert(format!("tiles/18/909/{y}/empty"), None);
        with_parents(&mut t, &format!("tiles/18/909/{y}/x"));
        t
    };
    let mut parts = vec![region(403), region(404), region(405)];
    parts[1].insert("metadata.json".into(), Some(b"{}".to_vec()));
    let union: Tree = parts
        .iter()
        .flatten()
        .map(|(k, v)| (k.clone(), v.clone()))
        .collect();
    for dedup in DEDUPS {
        check(
            &parts,
            &union,
            WriteOptions {
                dedup,
                ..Default::default()
            },
        );
    }
}

fn pack_tree(dir: &Path, name: &str, t: &[(&str, Option<&str>)], ci: bool) -> PathBuf {
    let src = dir.join(format!("{name}-src"));
    let tree: Tree = t
        .iter()
        .map(|(p, d)| (p.to_string(), d.map(|d| d.as_bytes().to_vec())))
        .collect();
    write_tree(&src, &tree);
    let ar = dir.join(format!("{name}.corfs"));
    let opts = WriteOptions {
        case_insensitive: ci,
        ..Default::default()
    };
    pack_dir(&src, &ar, opts).unwrap();
    ar
}

/// `merge` fails saying each of `needles`, and leaves nothing in `out`.
fn merge_fails(inputs: &[PathBuf], out: &Path, needles: &[&str]) {
    let dst = out.join("m.corfs");
    let err = merge(inputs, &dst, WriteOptions::default(), none)
        .unwrap_err()
        .to_string();
    for n in needles {
        assert!(err.contains(n), "{n:?} not in: {err}");
    }
    assert!(
        fs::read_dir(out).unwrap().next().is_none(),
        "output left behind"
    );
}

#[test]
fn overlaps_are_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let d = tmp.path();
    let a = pack_tree(d, "a", &[("d/x", Some("1")), ("d/same", Some("s"))], false);
    let b = pack_tree(d, "b", &[("d/y", Some("2")), ("d/same", Some("s"))], false);
    let c = pack_tree(d, "c", &[("d/x/inner", Some("3"))], false);
    let e = pack_tree(d, "e", &[("d/z", Some("4"))], false);
    // A file in two inputs, even with the same contents.
    merge_fails(
        &[e.clone(), a.clone(), b.clone()],
        &out,
        &["d/same", "a.corfs", "b.corfs", "a file in both"],
    );
    // A file in one, a directory in the other, in either order.
    merge_fails(
        &[a.clone(), c.clone()],
        &out,
        &["d/x", "a file in", "a directory in"],
    );
    merge_fails(
        &[c.clone(), a.clone()],
        &out,
        &["d/x", "a file in", "a directory in"],
    );
    // Case-insensitive inputs hold lower-case paths: two spellings given to the
    // writers are one path, a file in both.
    let m = pack_tree(d, "m", &[("Map/a", Some("1"))], true);
    let n = pack_tree(d, "n", &[("MAP/A", Some("2"))], true);
    merge_fails(&[m.clone(), n.clone()], &out, &["map/a", "a file in both"]);
    // Different case modes.
    merge_fails(
        &[a.clone(), m.clone()],
        &out,
        &["--ignore-case", "different case modes"],
    );
    // Nothing to merge.
    merge_fails(&Vec::<PathBuf>::new(), &out, &["no archives"]);
    // An existing output is not replaced.
    let dst = out.join("m.corfs");
    fs::write(&dst, b"keep").unwrap();
    assert!(
        merge(
            std::slice::from_ref(&e),
            &dst,
            WriteOptions::default(),
            none
        )
        .is_err()
    );
    assert_eq!(fs::read(&dst).unwrap(), b"keep");
    // Directories spelled differently in case-insensitive inputs are one directory.
    let n2 = pack_tree(d, "n2", &[("mAP/b", Some("2"))], true);
    fs::remove_file(&dst).unwrap();
    merge(&[m, n2], &dst, WriteOptions::default(), none).unwrap();
    let ar = corfs::Archive::open_mapped(&dst).unwrap();
    assert!(ar.header().unwrap().case_insensitive);
    assert_eq!(ar.get("MAP/B").unwrap().as_deref(), Some(&b"2"[..]));
    let names: Vec<String> = ar
        .read_dir("map")
        .unwrap()
        .into_iter()
        .map(|e| e.name)
        .collect();
    assert_eq!(names, ["a", "b"]);
}

#[test]
fn damaged_inputs_are_errors() {
    let tmp = tempfile::tempdir().unwrap();
    let out = tmp.path().join("out");
    fs::create_dir(&out).unwrap();
    let a = pack_tree(tmp.path(), "a", &[("x", Some("payload"))], false);
    let mut bytes = fs::read(&a).unwrap();
    let at = bytes.windows(7).position(|w| w == b"payload").unwrap();
    bytes[at] = b'P';
    fs::write(&a, &bytes).unwrap();
    merge_fails(&[a], &out, &["a.corfs: x", "CRC-32C mismatch"]);

    // A header that counts a file the listing does not find (checked after the walk,
    // before anything appears at the destination).
    let b = pack_tree(tmp.path(), "b", &[("y", Some("1"))], false);
    let mut bytes = fs::read(&b).unwrap();
    bytes[24..32].copy_from_slice(&2u64.to_le_bytes());
    let crc = corfs_core::crc32c(&bytes[..60]);
    bytes[60..64].copy_from_slice(&crc.to_le_bytes());
    fs::write(&b, &bytes).unwrap();
    merge_fails(
        &[b],
        &out,
        &["hold 2 files by their headers, but 1 were found"],
    );
}
