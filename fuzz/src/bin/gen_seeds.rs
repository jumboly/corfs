//! Writes seed corpora built by the real `ArchiveWriter`, so the archive targets start
//! past the CRC checks: `cargo run --release --bin gen_seeds` (from `fuzz/`).
use corfs::{ArchiveWriter, Dedup, WriteOptions};
use std::fs;
use std::path::Path;

fn archive(files: &[(String, Vec<u8>)], block_size: usize, dedup: Dedup) -> Vec<u8> {
    let tmp = Path::new(env!("CARGO_MANIFEST_DIR")).join("tmp/seed.corfs");
    let _ = fs::remove_file(&tmp);
    let mut w = ArchiveWriter::create(&tmp, WriteOptions { dedup, block_size }).unwrap();
    for (p, d) in files {
        w.add(p, &mut d.as_slice()).unwrap();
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
    tree.sort();
    let single = vec![("only".to_string(), b"hello".to_vec())];
    let archives = [
        archive(&[], 64, Dedup::None),
        archive(&single, 64, Dedup::None),
        archive(&tree, 64, Dedup::Archive),
        archive(&tree, 200, Dedup::Directory),
        archive(&tree, 1, Dedup::None),
    ];
    for (i, a) in archives.iter().enumerate() {
        for (target, mode) in [
            ("archive", 0u8),
            ("archive", 1),
            ("verify", 0),
            ("verify", 1),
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
        // The tables: root plus each index block, and the same as a dirwalk input.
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
        let d = dir.join("corpus/dirwalk");
        fs::create_dir_all(&d).unwrap();
        fs::write(d.join(format!("seed-{i}")), walk).unwrap();
    }
}
