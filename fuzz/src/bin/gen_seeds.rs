//! Writes seed corpora built by the real `ArchiveWriter`, so the archive targets start
//! past the CRC checks: `cargo run --release --bin gen_seeds` (from `fuzz/`).
use corfs::{ArchiveWriter, Dedup, WriteOptions};
use corfs_core::{Kind, entry_key};
use std::fs;
use std::path::Path;

/// `files` plus empty directories `dirs`, written in the writer's order.
fn archive(
    files: &[(String, Vec<u8>)],
    dirs: &[&str],
    block_size: usize,
    dedup: Dedup,
    case_insensitive: bool,
    root_reserve: u64,
) -> Vec<u8> {
    let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp/seed.corfs");
    let _ = fs::remove_file(&tmp);
    let opts = WriteOptions {
        dedup,
        block_size,
        case_insensitive,
        root_reserve,
    };
    let fold = |p: &str| {
        if case_insensitive {
            p.to_ascii_lowercase()
        } else {
            p.to_owned()
        }
    };
    // (order key of the path as stored, path as given, data or `None` for a
    // directory): a case-insensitive archive stores paths in lower case (spec §6.4).
    let mut calls: Vec<_> = files
        .iter()
        .map(|(p, d)| {
            (
                entry_key(Kind::File, fold(p).as_bytes()),
                p.as_str(),
                Some(&d[..]),
            )
        })
        .collect();
    calls.extend(
        dirs.iter()
            .map(|d| (format!("{}/", fold(d)).into_bytes(), *d, None)),
    );
    calls.sort();
    let mut w = ArchiveWriter::create(&tmp, opts).unwrap();
    for (_, p, d) in calls {
        match d {
            Some(mut d) => w.add(p, &mut d).unwrap(),
            None => w.add_dir(p).unwrap(),
        }
    }
    w.finish().unwrap();
    let bytes = fs::read(&tmp).unwrap();
    fs::remove_file(&tmp).unwrap();
    bytes
}

fn main() {
    let dir = Path::new(env!("CARGO_MANIFEST_DIR"));
    fs::create_dir_all(dir.join("tmp")).unwrap();
    let mut tree: Vec<(String, Vec<u8>)> = Vec::new();
    for (i, d) in ["a", "a-b", "a.txt", "dir", "dir/sub", "x"]
        .iter()
        .enumerate()
    {
        for j in 0..5 {
            // Empty files, duplicates (j % 2) and distinct contents.
            let data = match j {
                0 => Vec::new(),
                1 | 3 => b"same".to_vec(),
                _ => format!("{d}{i}{j}").into_bytes(),
            };
            tree.push((format!("{d}/f{j}"), data));
        }
    }
    tree.push(("top".into(), b"top".to_vec()));
    tree.push(("Mixed/Case.TXT".into(), b"mixed".to_vec()));
    let empty = ["dir/empty", "void", "a.txt/sub"];
    let single = vec![("only".to_string(), b"hello".to_vec())];
    // The last three put the root right after the header (spec §2), one of them with
    // a reservation too small for it, so the root is at the end behind unused zeros.
    let archives = [
        archive(&[], &[], 64, Dedup::None, false, 0),
        archive(&single, &[], 64, Dedup::None, false, 0),
        archive(&tree, &empty, 64, Dedup::Archive, false, 0),
        archive(&tree, &empty, 200, Dedup::Directory, false, 0),
        archive(&tree, &empty, 1, Dedup::None, false, 0),
        archive(&tree, &empty, 128, Dedup::None, true, 0),
        archive(&[], &["only/empty"], 64, Dedup::None, false, 0),
        archive(&single, &[], 64, Dedup::None, false, 64),
        archive(&tree, &empty, 64, Dedup::Archive, false, 512),
        archive(&tree, &empty, 64, Dedup::None, true, 32),
    ];
    for (i, a) in archives.iter().enumerate() {
        for (target, mode) in [
            ("archive", 0u8),
            ("archive", 1),
            ("archive", 3),
            ("verify", 0),
            ("verify", 1),
            ("verify", 3),
        ] {
            let d = dir.join("corpus").join(target);
            fs::create_dir_all(&d).unwrap();
            fs::write(
                d.join(format!("seed-{i}-{mode}")),
                [&[mode][..], a].concat(),
            )
            .unwrap();
        }
        let d = dir.join("corpus/header");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("seed-{i}")), &a[..64]).unwrap();
        // The tables: root plus each index block, and the same as a prefix_scan input.
        let h = corfs_core::Header::parse(a).unwrap();
        let slice = |e: corfs_core::Extent| &a[e.offset as usize..(e.offset + e.length) as usize];
        let root = slice(h.root);
        let t = corfs_core::Table::parse(root).unwrap();
        let mut tables = vec![root.to_vec()];
        tables.extend((0..t.len()).map(|b| slice(t.extent(b).unwrap()).to_vec()));
        let mut walk = vec![1u8];
        for (j, tb) in tables.iter().enumerate() {
            let d = dir.join("corpus/table");
            fs::create_dir_all(&d).unwrap();
            fs::write(d.join(format!("seed-{i}-{j}")), tb).unwrap();
            if let Some(fit) = corfs_fuzz::unfit_table(tb) {
                walk.extend_from_slice(&(fit.len() as u16).to_le_bytes());
                walk.extend_from_slice(&fit);
            }
        }
        let d = dir.join("corpus/prefix_scan");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("seed-{i}")), walk).unwrap();
    }
}
