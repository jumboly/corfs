//! `corfs::diff`: comparing two archives by their indexes, against a model computed
//! from plain maps of paths.

use corfs::diff::{Change, diff};
use corfs::{Archive, ArchiveWriter, Dedup, Entry, Error, Stat, WriteOptions, pack_dir};
use corfs_core::{Header, Kind, NAME_END, Table, crc32c, entry_key};
use std::collections::{BTreeMap, HashMap};
use std::fs;
use std::ops::ControlFlow;
use std::path::Path;

/// A tree: path → `Some(data)` for a file, `None` for a directory. Every ancestor of
/// an entry must be in it too (`tree` adds them).
type Tree = BTreeMap<String, Option<Vec<u8>>>;

fn tree(files: &[(&str, &str)], dirs: &[&str]) -> Tree {
    let mut t = Tree::new();
    for (p, d) in files {
        t.insert((*p).to_owned(), Some(d.as_bytes().to_vec()));
    }
    for d in dirs {
        t.insert((*d).to_owned(), None);
    }
    with_ancestors(t)
}

fn with_ancestors(mut t: Tree) -> Tree {
    let paths: Vec<String> = t.keys().cloned().collect();
    for p in paths {
        let mut at = 0;
        while let Some(i) = p[at..].find('/') {
            t.entry(p[..at + i].to_owned()).or_insert(None);
            at += i + 1;
        }
    }
    t
}

fn opts(ci: bool, block_size: usize) -> WriteOptions {
    WriteOptions {
        block_size,
        case_insensitive: ci,
        ..WriteOptions::default()
    }
}

fn fold(s: &str) -> String {
    s.to_ascii_lowercase()
}

/// Writes `t` in the writer's order: files by entry key, directories by `path + "/"`
/// (folded in a case-insensitive archive). Every directory is declared, which the
/// writer allows and which keeps empty ones.
fn write(dst: &Path, o: WriteOptions, t: &Tree) {
    let ci = o.case_insensitive;
    let mut items: Vec<_> = t
        .iter()
        .map(|(p, d)| {
            let k = match d {
                Some(_) => entry_key(Kind::File, p.as_bytes(), ci),
                None if ci => format!("{}/", fold(p)).into_bytes(),
                None => format!("{p}/").into_bytes(),
            };
            (k, p, d)
        })
        .collect();
    items.sort();
    let mut w = ArchiveWriter::create(dst, o).unwrap();
    for (_, p, d) in items {
        match d {
            Some(d) => w.add(p, &mut d.as_slice()).unwrap(),
            None => w.add_dir(p).unwrap(),
        }
    }
    w.finish().unwrap();
}

fn line(c: Change<'_>) -> String {
    let slash = |s: Stat| if s == Stat::Dir { "/" } else { "" };
    match c {
        Change::Added { path, stat } => format!("+ {path}{}", slash(stat)),
        Change::Removed { path, stat } => format!("- {path}{}", slash(stat)),
        Change::Modified { path, .. } => format!("M {path}"),
        Change::Respelled { old, new, stat } => {
            format!("R {old}{} -> {new}{}", slash(stat), slash(stat))
        }
    }
}

fn changes(old: &Archive, new: &Archive, exact: bool) -> Vec<String> {
    let mut out = Vec::new();
    let flow = diff(old, new, exact, |c| {
        out.push(line(c));
        ControlFlow::<()>::Continue(())
    })
    .unwrap();
    assert_eq!(flow, ControlFlow::Continue(()));
    out
}

/// Every key stored in an archive file, in order, read straight from its tables.
fn stored_keys(bytes: &[u8]) -> Vec<Vec<u8>> {
    let h = Header::parse(bytes).unwrap();
    let slice = |e: corfs_core::Extent| &bytes[e.offset as usize..(e.offset + e.length) as usize];
    let root = Table::parse(slice(h.root)).unwrap();
    let mut keys = Vec::new();
    for b in 0..root.len() {
        let t = Table::parse(slice(root.extent(b).unwrap())).unwrap();
        let mut c = t.cursor(0).unwrap();
        while let Some((k, _)) = c.next().unwrap() {
            keys.push(k.to_vec());
        }
    }
    keys
}

/// Up to and including 0xFE: the part `diff` matches by.
fn cut(k: &[u8]) -> &[u8] {
    match k.iter().position(|&b| b == NAME_END) {
        Some(i) => &k[..=i],
        None => k,
    }
}

/// The merge order of `diff` is the stored key order: the key rebuilt from each path
/// that `entries()` yields (as `diff` rebuilds it) is the key stored at that position,
/// in both case modes.
fn rebuilt_keys_are_stored_keys(path: &Path, a: &Archive) {
    let stored = stored_keys(&fs::read(path).unwrap());
    let ci = a.header().unwrap().case_insensitive;
    let mut e = a.entries().unwrap();
    let mut i = 0;
    while let Some(entry) = e.next().unwrap() {
        let k = match entry {
            Entry::File { path, .. } => entry_key(Kind::File, path.as_bytes(), ci),
            Entry::Dir { path } => entry_key(Kind::Dir, path.as_bytes(), ci),
        };
        assert_eq!(cut(&k), cut(&stored[i]), "entry {i}");
        if i > 0 {
            assert!(
                cut(&stored[i - 1]) < cut(&stored[i]),
                "cut keys keep the order"
            );
        }
        i += 1;
    }
    assert_eq!(i, stored.len());
}

/// The changes from `old` to `new`, computed from the maps alone, in the archives'
/// key order (the order `diff` promises). In a case-insensitive archive entries are
/// matched by folded path; a differently spelled name is `R`.
fn model(old: &Tree, new: &Tree, ci: bool) -> Vec<String> {
    let id = |p: &str, d: &Option<Vec<u8>>| {
        let kind = if d.is_some() { Kind::File } else { Kind::Dir };
        cut(&entry_key(kind, p.as_bytes(), ci)).to_vec()
    };
    let index = |t: &Tree| -> BTreeMap<Vec<u8>, (String, Option<Vec<u8>>)> {
        t.iter()
            .map(|(p, d)| (id(p, d), (p.clone(), d.clone())))
            .collect()
    };
    let (a, b) = (index(old), index(new));
    let mut keys: Vec<&Vec<u8>> = a.keys().chain(b.keys()).collect();
    keys.sort();
    keys.dedup();
    let slash = |d: &Option<Vec<u8>>| if d.is_none() { "/" } else { "" };
    let name = |p: &str| p.rsplit('/').next().unwrap().to_owned();
    let mut out = Vec::new();
    for k in keys {
        match (a.get(k), b.get(k)) {
            (Some((p, d)), None) => out.push(format!("- {p}{}", slash(d))),
            (None, Some((p, d))) => out.push(format!("+ {p}{}", slash(d))),
            (Some((p, d)), Some((q, e))) => {
                if name(p) != name(q) {
                    out.push(format!("R {p}{} -> {q}{}", slash(e), slash(e)));
                }
                if d != e {
                    out.push(format!("M {q}"));
                }
            }
            (None, None) => unreachable!(),
        }
    }
    out
}

/// Writes `old` and `new` as archives and checks `diff` against the model both ways
/// (and each archive against itself); returns the changes from `old` to `new`.
fn check(ci: bool, block_size: usize, old: &Tree, new: &Tree) -> Vec<String> {
    let tmp = tempfile::tempdir().unwrap();
    let (pa, pb) = (tmp.path().join("old.corfs"), tmp.path().join("new.corfs"));
    write(&pa, opts(ci, block_size), old);
    write(&pb, opts(ci, block_size), new);
    let (a, b) = (
        Archive::open_mapped(&pa).unwrap(),
        Archive::open_mapped(&pb).unwrap(),
    );
    rebuilt_keys_are_stored_keys(&pa, &a);
    rebuilt_keys_are_stored_keys(&pb, &b);
    let at = format!("ci={ci} block_size={block_size}");
    let got = changes(&a, &b, false);
    assert_eq!(got, model(old, new, ci), "{at}");
    assert_eq!(changes(&a, &b, true), got, "{at}");
    assert_eq!(changes(&b, &a, false), model(new, old, ci), "{at}");
    assert!(changes(&a, &a, false).is_empty(), "{at}");
    assert!(changes(&b, &b, true).is_empty(), "{at}");
    got
}

/// Small deterministic PRNG (xorshift); the crate has no proptest dependency.
struct Rng(u64);

impl Rng {
    fn next(&mut self) -> u64 {
        self.0 ^= self.0 << 13;
        self.0 ^= self.0 >> 7;
        self.0 ^= self.0 << 17;
        self.0
    }

    fn below(&mut self, n: usize) -> usize {
        (self.next() % n as u64) as usize
    }
}

#[test]
fn identical_archives_have_no_changes() {
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    for (p, d) in [
        ("a.txt", "same"),
        ("b.txt", "same"),
        ("d/x", "x"),
        ("d/y", "x"),
        ("d/sub/z", "zzz"),
        ("日本/語", "jp"),
    ] {
        let p = src.join(p);
        fs::create_dir_all(p.parent().unwrap()).unwrap();
        fs::write(p, d).unwrap();
    }
    fs::create_dir_all(src.join("empty/deeper")).unwrap();
    let layouts = [
        (Dedup::None, 64 << 10),
        (Dedup::None, 1),
        (Dedup::Directory, 40),
        (Dedup::Archive, 100),
    ];
    for ci in [false, true] {
        let mut archives = Vec::new();
        for (i, (dedup, block_size)) in layouts.into_iter().enumerate() {
            let p = tmp.path().join(format!("{ci}-{i}.corfs"));
            let o = WriteOptions {
                dedup,
                block_size,
                case_insensitive: ci,
                ..WriteOptions::default()
            };
            pack_dir(&src, &p, o).unwrap();
            archives.push(Archive::open_mapped(&p).unwrap());
        }
        // Packed twice the same way, then across block sizes and dedup settings.
        let again = tmp.path().join(format!("{ci}-again.corfs"));
        pack_dir(&src, &again, opts(ci, 64 << 10)).unwrap();
        archives.push(Archive::open_mapped(&again).unwrap());
        for a in &archives {
            for b in &archives {
                assert_eq!(changes(a, b, false), Vec::<String>::new());
                assert_eq!(changes(a, b, true), Vec::<String>::new());
            }
        }
    }
}

#[test]
fn changes_at_the_start_middle_and_end_across_blocks() {
    let base: Vec<(String, String)> = (0..40)
        .map(|i| (format!("d{}/f{i:02}", i / 10), format!("data {i}")))
        .collect();
    let old = with_ancestors(
        base.iter()
            .map(|(p, d)| (p.clone(), Some(d.clone().into_bytes())))
            .collect(),
    );
    let mut new = old.clone();
    new.remove("d0/f00"); // first entry
    new.remove("d2/f25"); // middle
    new.insert("d3/f40".into(), Some(b"new".to_vec())); // last file of the last dir
    new.insert("d1/f15".into(), Some(b"changed, longer".to_vec()));
    new.insert("d2/f20".into(), Some(b"DATA 20".to_vec())); // same length
    new.insert("0first".into(), Some(b"".to_vec())); // before everything
    new.insert("zz/last".into(), Some(b"".to_vec())); // after everything
    new.insert("zz".into(), None);
    for block_size in [1, 50, 64 << 10] {
        for ci in [false, true] {
            let got = check(ci, block_size, &old, &new);
            assert_eq!(got.len(), 8, "{got:?}");
            assert!(got.contains(&"M d2/f20".to_owned()), "{got:?}");
        }
    }
}

#[test]
fn equal_length_different_bytes_is_modified_via_crc() {
    let old = tree(&[("a", "abcd"), ("b", "same")], &[]);
    let new = tree(&[("a", "abce"), ("b", "same")], &[]);
    assert_eq!(check(false, 64, &old, &new), ["M a"]);
}

#[test]
fn empty_directories_count() {
    let old = tree(&[("x/f", "1")], &["e1", "x/e2"]);
    let new = tree(&[("x/f", "1")], &["e3", "x/e2/e4"]);
    for ci in [false, true] {
        assert_eq!(
            check(ci, 32, &old, &new),
            ["+ x/e2/e4/", "- e1/", "+ e3/"],
            "ci={ci}"
        );
    }
}

#[test]
fn file_directory_swap_is_removed_plus_added() {
    let old = tree(&[("p", "file"), ("q/inner", "i")], &[]);
    let new = tree(&[("p/inner", "i"), ("q", "file")], &[]);
    for ci in [false, true] {
        // Each entry at its own place in key order: root files, subtrees, root dirs.
        assert_eq!(
            check(ci, 16, &old, &new),
            ["- p", "+ q", "+ p/inner", "- q/inner", "+ p/", "- q/"],
            "ci={ci}"
        );
    }
}

/// Names whose plain string order differs from key order.
#[test]
fn names_that_stress_the_key_order() {
    let names = [
        "a",
        "a.txt",
        "a0",
        "ab/x",
        "a/b",
        "a/z",
        "日本/語",
        "日本.txt",
        "a-b",
    ];
    let all: Vec<(&str, &str)> = names.iter().map(|n| (*n, *n)).collect();
    // Every subset pair over a few masks, so each name is added, removed, kept and
    // modified in some case.
    let pick = |mask: u32, data: &str| -> Tree {
        let files: Vec<(&str, &str)> = all
            .iter()
            .enumerate()
            .filter(|(i, _)| mask & (1 << i) != 0)
            .map(|(_, (p, _))| (*p, data))
            .collect();
        // "a" is a file and "a/b" needs "a" as a directory: drop the file then.
        let files: Vec<_> = files
            .iter()
            .filter(|(p, _)| *p != "a" || !files.iter().any(|(q, _)| q.starts_with("a/")))
            .copied()
            .collect();
        tree(&files, &[])
    };
    for (m1, m2) in [
        (0x1FF, 0x0F0),
        (0x0AA, 0x155),
        (0x001, 0x1FE),
        (0x100, 0x0FF),
    ] {
        for ci in [false, true] {
            check(ci, 8, &pick(m1, "x"), &pick(m2, "x"));
            check(ci, 8, &pick(m1, "x"), &pick(m2, "y"));
        }
    }
}

/// Merging by the yielded paths as plain strings gives wrong answers here; the right
/// answer is one change.
#[test]
fn plain_string_order_is_not_the_merge_order() {
    // Key order puts a directory's files before its subtrees: `a/z` before `a/b/c`,
    // while as strings `a/b/c` < `a/z`.
    let old = tree(&[("a/z", "z"), ("a/b/c", "c")], &[]);
    let new = tree(&[("a/b/c", "c")], &[]);
    for ci in [false, true] {
        assert_eq!(check(ci, 64, &old, &new), ["- a/z"], "ci={ci}");
        assert_eq!(check(ci, 64, &new, &old), ["+ a/z"], "ci={ci}");
    }
    // Ignoring case, a name follows the longer names it begins: `ab` before `a`.
    let old = tree(&[("a", "1")], &[]);
    let new = tree(&[("ab", "2"), ("a", "1")], &[]);
    assert_eq!(check(true, 64, &old, &new), ["+ ab"]);
    assert_eq!(check(true, 64, &new, &old), ["- ab"]);
    // A naive merge would also report the directory `a` as removed here, in both
    // modes (`a` < `ab/x` as strings, but the entry `a` comes after the subtree `ab/`).
    let old = tree(&[("a/x", "1")], &[]);
    let new = tree(&[("ab/x", "2"), ("a/x", "1")], &[]);
    assert_eq!(check(true, 64, &old, &new), ["+ ab/x", "+ ab/"]);
    assert_eq!(check(false, 64, &old, &new), ["+ ab/x", "+ ab/"]);
}

#[test]
fn respelled_names_ignoring_case() {
    let old = tree(
        &[("Map/Roads.shp", "shp"), ("Map/a.dbf", "dbf")],
        &["Map/E"],
    );
    let new = tree(
        &[("map/roads.shp", "shp"), ("map/a.dbf", "DBF")],
        &["map/e"],
    );
    assert_eq!(
        check(true, 32, &old, &new),
        [
            "M map/a.dbf",
            "R Map/Roads.shp -> map/roads.shp",
            "R Map/E/ -> map/e/",
            "R Map/ -> map/",
        ]
    );
    // Respelled and modified: both.
    let old = tree(&[("README", "a")], &[]);
    let new = tree(&[("readme", "b")], &[]);
    assert_eq!(
        check(true, 32, &old, &new),
        ["R README -> readme", "M readme"]
    );
    // Case-sensitive: different paths.
    assert_eq!(check(false, 32, &old, &new), ["- README", "+ readme"]);
}

/// A random tree over names chosen to collide in key order, with files, empty
/// directories and repeated contents.
fn random_tree(rng: &mut Rng, ci: bool) -> Tree {
    const NAMES: [&str; 8] = ["a", "a.txt", "a0", "ab", "b", "日本", "x-y", "Ab"];
    const DATA: [&str; 4] = ["", "x", "y", "xy"];
    let names = if ci { &NAMES[..7] } else { &NAMES[..] };
    let mut t = Tree::new();
    for _ in 0..rng.below(12) {
        let depth = 1 + rng.below(3);
        let p: Vec<&str> = (0..depth).map(|_| names[rng.below(names.len())]).collect();
        let p = p.join("/");
        let is_file = rng.below(4) != 0;
        // A path cannot be a file and a directory: skip what would conflict.
        let conflicts = t.iter().any(|(q, d)| {
            (d.is_some() && p.starts_with(&format!("{q}/")))
                || (is_file && q.starts_with(&format!("{p}/")))
                || (q == &p && d.is_some() != is_file)
        });
        if !conflicts {
            let d = is_file.then(|| DATA[rng.below(DATA.len())].as_bytes().to_vec());
            t.insert(p, d);
        }
    }
    with_ancestors(t)
}

/// `t` with random edits: removals, additions, content changes and swaps between
/// file and directory (by the conflict rules of `random_tree`).
fn mutate(rng: &mut Rng, t: &Tree, ci: bool) -> Tree {
    let mut out = Tree::new();
    for (p, d) in t {
        let d = match d {
            None => None,
            Some(_) if rng.below(5) == 0 => continue,
            Some(d) if rng.below(4) == 0 => Some([&d[..], b"z"].concat()),
            Some(d) if rng.below(4) == 0 => Some(d.iter().map(|b| b ^ 1).collect()),
            Some(d) => Some(d.clone()),
        };
        out.insert(p.clone(), d);
    }
    // Removing a directory removes its subtree; adding from a fresh tree merges.
    let gone: Vec<String> = out
        .iter()
        .filter(|(_, d)| d.is_none())
        .filter(|_| rng.below(8) == 0)
        .map(|(p, _)| p.clone())
        .collect();
    out.retain(|p, _| {
        !gone
            .iter()
            .any(|g| p == g || p.starts_with(&format!("{g}/")))
    });
    for (p, d) in random_tree(rng, ci) {
        let conflicts = out.iter().any(|(q, e)| {
            (e.is_some() && p.starts_with(&format!("{q}/")))
                || (d.is_some() && q.starts_with(&format!("{p}/")))
                || (q == &p && e.is_some() != d.is_some())
        });
        if !conflicts {
            out.entry(p).or_insert(d);
        } else if rng.below(2) == 0 {
            // A swap: drop the conflicting entries and take the new one.
            out.retain(|q, e| {
                !((e.is_some() && p.starts_with(&format!("{q}/")))
                    || q.starts_with(&format!("{p}/"))
                    || q == &p)
            });
            out.insert(p, d);
        }
    }
    with_ancestors(out)
}

/// Spells every path of a folded tree with a consistent case per directory (as the
/// writer requires), mostly as in `base`, sometimes respelled.
fn respell(rng: &mut Rng, t: &Tree, base: &HashMap<String, String>) -> Tree {
    let mut spelled: HashMap<String, String> = HashMap::new();
    let mut spell = |folded: &str, rng: &mut Rng| -> String {
        spelled
            .entry(folded.to_owned())
            .or_insert_with(|| {
                let name = folded.rsplit('/').next().unwrap();
                match base.get(folded) {
                    Some(s) if rng.below(4) != 0 => s.clone(),
                    _ => name
                        .chars()
                        .map(|c| {
                            if rng.below(2) == 0 {
                                c.to_ascii_uppercase()
                            } else {
                                c
                            }
                        })
                        .collect(),
                }
            })
            .clone()
    };
    t.iter()
        .map(|(p, d)| {
            let parts: Vec<&str> = p.split('/').collect();
            let spelled: Vec<String> = (1..=parts.len())
                .map(|n| spell(&parts[..n].join("/"), rng))
                .collect();
            (spelled.join("/"), d.clone())
        })
        .collect()
}

/// Name spellings of a spelled tree, by folded path.
fn spellings(t: &Tree) -> HashMap<String, String> {
    t.keys()
        .map(|p| (fold(p), p.rsplit('/').next().unwrap().to_owned()))
        .collect()
}

#[test]
fn random_pairs_match_the_model() {
    let mut rng = Rng(0x2545_F491_4F6C_DD1D);
    for case in 0..300 {
        let ci = case % 2 == 1;
        let block_size = [1, 24, 200, 64 << 10][rng.below(4)];
        let old = random_tree(&mut rng, ci);
        let new = mutate(&mut rng, &old, ci);
        let (old, new) = if ci {
            // Generated folded; spell each side with mixed case, mostly agreeing.
            let old = respell(&mut rng, &old, &HashMap::new());
            let new = respell(&mut rng, &new, &spellings(&old));
            (old, new)
        } else {
            (old, new)
        };
        check(ci, block_size, &old, &new);
    }
}

/// Two different 8-byte strings with the same CRC-32C (a birthday search, ~10^5 tries).
fn crc_collision() -> ([u8; 8], [u8; 8]) {
    let mut seen: HashMap<u32, u64> = HashMap::new();
    for i in 0u64.. {
        let x = i.wrapping_mul(0x9E37_79B9_7F4A_7C15);
        if let Some(&y) = seen.get(&crc32c(&x.to_le_bytes())) {
            return (y.to_le_bytes(), x.to_le_bytes());
        }
        seen.insert(crc32c(&x.to_le_bytes()), x);
    }
    unreachable!()
}

/// The documented limit of the cheap mode: equal length and CRC-32C pass as equal.
/// Both archives are valid (`verify` accepts them); only `exact` tells them apart.
#[test]
fn exact_mode_catches_a_crc_collision() {
    let (x, y) = crc_collision();
    assert_ne!(x, y);
    assert_eq!(crc32c(&x), crc32c(&y));
    let tmp = tempfile::tempdir().unwrap();
    let (pa, pb) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    for (p, data) in [(&pa, x), (&pb, y)] {
        let mut w = ArchiveWriter::create(p, WriteOptions::default()).unwrap();
        w.add("f", &mut &data[..]).unwrap();
        w.add("g", &mut &b"same"[..]).unwrap();
        w.finish().unwrap();
    }
    let (a, b) = (
        Archive::open_mapped(&pa).unwrap(),
        Archive::open_mapped(&pb).unwrap(),
    );
    a.verify().unwrap();
    b.verify().unwrap();
    assert_eq!(changes(&a, &b, false), Vec::<String>::new());
    assert_eq!(changes(&a, &b, true), ["M f"]);
}

#[test]
fn different_case_modes_are_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let t = tree(&[("a", "1")], &[]);
    let (pa, pb) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    write(&pa, opts(false, 64), &t);
    write(&pb, opts(true, 64), &t);
    let (a, b) = (
        Archive::open_mapped(&pa).unwrap(),
        Archive::open_mapped(&pb).unwrap(),
    );
    let err = diff(&a, &b, false, |_| ControlFlow::<()>::Continue(())).unwrap_err();
    assert!(
        matches!(&err, Error::InvalidInput(m) if m.contains("--ignore-case")),
        "{err}"
    );
    assert!(diff(&b, &a, false, |_| ControlFlow::<()>::Continue(())).is_err());
}

#[test]
fn break_stops_early() {
    let tmp = tempfile::tempdir().unwrap();
    let old = tree(&[], &[]);
    let new = tree(&[("a", "1"), ("b", "2"), ("c", "3")], &[]);
    let (pa, pb) = (tmp.path().join("a.corfs"), tmp.path().join("b.corfs"));
    write(&pa, opts(false, 1), &old);
    write(&pb, opts(false, 1), &new);
    let (a, b) = (
        Archive::open_mapped(&pa).unwrap(),
        Archive::open_mapped(&pb).unwrap(),
    );
    let mut seen = Vec::new();
    let flow = diff(&a, &b, false, |c| {
        seen.push(line(c));
        if seen.len() == 2 {
            ControlFlow::Break("stopped")
        } else {
            ControlFlow::Continue(())
        }
    })
    .unwrap();
    assert_eq!(flow, ControlFlow::Break("stopped"));
    assert_eq!(seen, ["+ a", "+ b"]);
}

/// A damaged index block (the root and header still intact, so `open` succeeds) is
/// an error from `diff`, whichever side it is on, and never a panic.
#[test]
fn corrupt_index_is_an_error() {
    let tmp = tempfile::tempdir().unwrap();
    let t = with_ancestors(
        (0..50)
            .map(|i| (format!("d/f{i:02}"), Some(vec![i as u8])))
            .collect(),
    );
    let good = tmp.path().join("good.corfs");
    write(&good, opts(false, 64), &t);
    let bytes = fs::read(&good).unwrap();
    let h = Header::parse(&bytes).unwrap();
    let root =
        Table::parse(&bytes[h.root.offset as usize..(h.root.offset + h.root.length) as usize])
            .unwrap();
    let a = Archive::open_mapped(&good).unwrap();
    let mut errors = 0;
    {
        let e = root.extent(0).unwrap();
        // Damage each byte of the block in turn: some damage still decodes (a changed
        // name is a valid change), the rest must be errors.
        for at in e.offset..e.offset + e.length {
            let mut bad = bytes.clone();
            bad[at as usize] ^= 0xFF;
            let p = tmp.path().join("bad.corfs");
            fs::write(&p, &bad).unwrap();
            let bad = Archive::open_mapped(&p).unwrap();
            for (x, y) in [(&a, &bad), (&bad, &a)] {
                if diff(x, y, true, |_| ControlFlow::<()>::Continue(())).is_err() {
                    errors += 1;
                }
            }
        }
    }
    assert!(errors > 0);
}
