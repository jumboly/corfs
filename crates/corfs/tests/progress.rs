//! Progress reports and cancellation of `pack_dir`, `verify` and extraction.

mod common;

use common::{Rng, Tree, random_tree, read_tree, stored, write_tree};
use corfs::{
    Archive, Progress, WriteOptions, extract_dir_with_progress, pack_dir, pack_dir_with_progress,
};
use std::fs;
use std::ops::ControlFlow;
use std::path::Path;

/// An owned copy of one report.
#[derive(Debug, Clone, PartialEq)]
struct Event {
    files: u64,
    bytes: u64,
    total: Option<u64>,
    path: String,
}

impl Event {
    fn of(p: &Progress<'_>) -> Event {
        Event {
            files: p.files,
            bytes: p.bytes,
            total: p.total_files,
            path: p.path.to_owned(),
        }
    }
}

/// Counters never go back, the total never changes, and the last report has the final
/// counts.
fn check_events(ev: &[Event], total: Option<u64>, files: u64, bytes: u64) {
    assert!(!ev.is_empty());
    for w in ev.windows(2) {
        assert!(
            w[0].files <= w[1].files && w[0].bytes <= w[1].bytes,
            "{w:?}"
        );
    }
    assert!(ev.iter().all(|e| e.total == total), "total {total:?}");
    let last = ev.last().unwrap();
    assert_eq!((last.files, last.bytes), (files, bytes));
}

const BIG: &str = "big/blob.bin";
const BIG_LEN: usize = (5 << 20) + 123;

/// A random tree plus one file of a few MiB.
fn tree_with_big(seed: u64) -> Tree {
    let mut t = random_tree(seed);
    let mut rng = Rng::new(99);
    t.insert("big".into(), None);
    t.insert(
        BIG.into(),
        Some((0..BIG_LEN).map(|_| rng.next() as u8).collect()),
    );
    t
}

fn data_bytes(t: &Tree) -> u64 {
    t.values().flatten().map(|d| d.len() as u64).sum()
}

fn file_count(t: &Tree) -> u64 {
    t.values().filter(|v| v.is_some()).count() as u64
}

/// Reports about the big file before it is done: at least one per MiB, with bytes
/// rising within the file.
fn check_mid_file(ev: &[Event], counted: bool) {
    let i = ev.iter().position(|e| e.path == BIG).unwrap();
    let files_before = ev[i].files;
    let mid: Vec<&Event> = ev[i..]
        .iter()
        .take_while(|e| e.path == BIG && e.files == files_before)
        .collect();
    assert!(mid.len() >= 4, "{} reports within the big file", mid.len());
    if counted {
        let start = ev[i - 1].bytes;
        let rising: Vec<u64> = mid.iter().map(|e| e.bytes).filter(|&b| b > start).collect();
        assert!(
            rising.len() >= 4 && rising.windows(2).all(|w| w[0] < w[1]),
            "{rising:?}"
        );
        assert!(rising.last().unwrap() - start < BIG_LEN as u64);
    }
}

#[test]
fn reports_count_everything_and_show_large_files() {
    for ci in [false, true] {
        let t = tree_with_big(11);
        let tmp = tempfile::tempdir().unwrap();
        let src = tmp.path().join("src");
        write_tree(&src, &t);
        let dst = tmp.path().join("t.corfs");
        let opts = WriteOptions {
            block_size: 128,
            case_insensitive: ci,
            ..Default::default()
        };
        let mut ev = Vec::new();
        let stats = pack_dir_with_progress(&src, &dst, opts, |p| {
            ev.push(Event::of(p));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(stats.files, file_count(&t));
        check_events(&ev, None, stats.files, data_bytes(&t));
        assert!(ev.len() as u64 >= stats.files + stats.dirs);
        // Every entry is reported by its archive path.
        for p in t.keys() {
            assert!(ev.iter().any(|e| &e.path == p), "{p}");
        }
        check_mid_file(&ev, true);
        // The same archive as without progress (byte for byte).
        let plain = tmp.path().join("plain.corfs");
        pack_dir(&src, &plain, opts).unwrap();
        assert_eq!(fs::read(&dst).unwrap(), fs::read(&plain).unwrap());

        let a = Archive::open_mapped(&dst).unwrap();
        let mut ev = Vec::new();
        a.verify_with_progress(|p| {
            ev.push(Event::of(p));
            ControlFlow::Continue(())
        })
        .unwrap();
        check_events(
            &ev,
            Some(a.file_count().unwrap()),
            a.file_count().unwrap(),
            data_bytes(&t),
        );
        check_mid_file(&ev, true);

        let out = tmp.path().join("out");
        let mut ev = Vec::new();
        let n = extract_dir_with_progress(&a, "", &out, |p| {
            ev.push(Event::of(p));
            ControlFlow::Continue(())
        })
        .unwrap();
        assert_eq!(n, a.file_count().unwrap());
        check_events(&ev, Some(n), n, data_bytes(&t));
        check_mid_file(&ev, true);
        assert_eq!(read_tree(&out), stored(&t, ci));

        // A subtree: no total, counts of the subtree only.
        let sub = tmp.path().join("sub");
        let mut ev = Vec::new();
        let n = extract_dir_with_progress(&a, "BIG", &sub, |p| {
            ev.push(Event::of(p));
            ControlFlow::Continue(())
        });
        if !ci {
            assert!(n.is_err(), "no `BIG` in a case-sensitive archive");
            continue;
        }
        assert_eq!(n.unwrap(), 1);
        check_events(&ev, None, 1, BIG_LEN as u64);
        assert!(ev.iter().all(|e| e.path == BIG));
    }
}

/// Runs `op` with a callback that asks to stop at call `stop` (1-based); returns the
/// calls made and the error.
fn stop_at(
    stop: usize,
    op: impl FnOnce(&mut dyn FnMut(&Progress<'_>) -> ControlFlow<()>) -> corfs::Result<()>,
) -> (Vec<Event>, corfs::Error) {
    let mut ev = Vec::new();
    let r = op(&mut |p| {
        ev.push(Event::of(p));
        if ev.len() == stop {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    });
    let err = r.expect_err("cancelled operation succeeded");
    assert!(err.is_cancelled(), "{err:?}");
    assert!(err.to_string().contains("cancelled"), "{err}");
    // Promptly: no call after the one that said stop.
    assert_eq!(ev.len(), stop);
    (ev, err)
}

fn names(dir: &Path) -> Vec<String> {
    let mut v: Vec<String> = fs::read_dir(dir)
        .unwrap()
        .map(|e| e.unwrap().file_name().into_string().unwrap())
        .collect();
    v.sort();
    v
}

/// Calls of an uncancelled run.
fn count_calls(op: impl FnOnce(&mut dyn FnMut(&Progress<'_>) -> ControlFlow<()>)) -> usize {
    let mut n = 0;
    op(&mut |_| {
        n += 1;
        ControlFlow::Continue(())
    });
    n
}

#[test]
fn cancel_at_first_middle_and_last_entry() {
    let t = random_tree(21);
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_tree(&src, &t);
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    let dst = work.join("t.corfs");
    let opts = WriteOptions {
        block_size: 96,
        ..Default::default()
    };

    // pack: nothing at the destination, no temporary files left.
    let n = count_calls(|f| {
        let s = pack_dir_with_progress(&src, &dst, opts, f).unwrap();
        assert!(s.files > 3);
    });
    fs::remove_file(&dst).unwrap();
    for stop in [1, n / 2, n] {
        stop_at(stop, |f| {
            pack_dir_with_progress(&src, &dst, opts, f).map(drop)
        });
        assert_eq!(
            names(&work),
            Vec::<String>::new(),
            "pack stopped at {stop} of {n}"
        );
    }
    pack_dir(&src, &dst, opts).unwrap();
    let a = Archive::open_mapped(&dst).unwrap();
    let bytes = fs::read(&dst).unwrap();

    // verify: the archive is untouched and still verifies.
    let n = count_calls(|f| a.verify_with_progress(f).unwrap());
    assert!(n as u64 > a.file_count().unwrap());
    for stop in [1, n / 2, n] {
        stop_at(stop, |f| a.verify_with_progress(f));
    }
    assert_eq!(fs::read(&dst).unwrap(), bytes);
    a.verify().unwrap();

    // extract: what was written before the stop stays, nothing more.
    let full = tmp.path().join("full");
    let n = count_calls(|f| {
        extract_dir_with_progress(&a, "", &full, f).unwrap();
    });
    for stop in [1, n / 2, n] {
        let out = tmp.path().join(format!("out{stop}"));
        let (ev, _) = stop_at(stop, |f| {
            extract_dir_with_progress(&a, "", &out, f).map(drop)
        });
        let got = read_tree(&out);
        let files = got.values().filter(|v| v.is_some()).count() as u64;
        assert_eq!(
            files,
            ev.last().unwrap().files,
            "extract stopped at {stop} of {n}"
        );
        // Each written file is complete and correct.
        for (p, v) in &got {
            if v.is_some() {
                assert_eq!(v, &t[p], "{p}");
            }
        }
        assert!(got.contains_key(&ev.last().unwrap().path));
    }
}

#[test]
fn cancel_within_a_large_file() {
    let t = tree_with_big(5);
    let tmp = tempfile::tempdir().unwrap();
    let src = tmp.path().join("src");
    write_tree(&src, &t);
    let work = tmp.path().join("work");
    fs::create_dir(&work).unwrap();
    let dst = work.join("t.corfs");
    let opts = WriteOptions::default();
    // Stop at the first report about the big file, which comes after its first MiB,
    // before it is done.
    let mut ev = Vec::new();
    let err = pack_dir_with_progress(&src, &dst, opts, |p| {
        ev.push(Event::of(p));
        if p.path == BIG {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .unwrap_err();
    assert!(err.is_cancelled(), "{err:?}");
    let [.., before, stop] = ev.as_slice() else {
        panic!("{ev:?}")
    };
    assert_eq!(stop.path, BIG);
    assert_eq!(stop.files, before.files, "stopped within the file");
    assert!(stop.bytes - before.bytes >= 1 << 20 && stop.bytes - before.bytes < BIG_LEN as u64);
    assert_eq!(names(&work), Vec::<String>::new());

    pack_dir(&src, &dst, opts).unwrap();
    let a = Archive::open_mapped(&dst).unwrap();
    let mut ev = Vec::new();
    let err = a
        .verify_with_progress(|p| {
            ev.push(Event::of(p));
            if p.path == BIG {
                ControlFlow::Break(())
            } else {
                ControlFlow::Continue(())
            }
        })
        .unwrap_err();
    assert!(err.is_cancelled());
    let [.., before, stop] = ev.as_slice() else {
        panic!("{ev:?}")
    };
    assert_eq!((stop.path.as_str(), stop.files), (BIG, before.files));
    assert!(stop.bytes - before.bytes < BIG_LEN as u64);

    // Extraction checks the CRC first, then writes: stop once part of it is written.
    let out = tmp.path().join("out");
    let mut started = None;
    let err = extract_dir_with_progress(&a, "big", &out, |p| {
        if p.path != BIG {
            return ControlFlow::Continue(());
        }
        let s = *started.get_or_insert(p.bytes);
        if p.bytes > s {
            ControlFlow::Break(())
        } else {
            ControlFlow::Continue(())
        }
    })
    .unwrap_err();
    assert!(err.is_cancelled());
    // The library leaves the partly written file in place (documented).
    let part = fs::metadata(out.join("blob.bin")).unwrap().len();
    assert!(part > 0 && part < BIG_LEN as u64, "{part}");
}
