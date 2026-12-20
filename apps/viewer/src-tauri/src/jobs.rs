//! The four long operations as task jobs (see `tasks`). Each takes everything it needs
//! by value (its own `Archive` clone, resolved paths), so it can outlive the command
//! that started it and the archive's entry in the registry: closing an archive while a
//! job runs leaves nothing dangling (the mapping lives until the job drops its clone).

use crate::error::{AppError, ErrorKind};
use crate::extracting::{self, Note};
use crate::search::{self, Matcher};
use crate::tasks::{Ctx, Job};
use corfs::{Archive, Dedup, WriteOptions};
use serde::Deserialize;
use serde_json::json;
use std::path::PathBuf;

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum DedupChoice {
    None,
    Directory,
    Archive,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct PackOptions {
    pub dedup: DedupChoice,
    pub case_insensitive: bool,
}

/// Refuses an existing destination before a task starts, so the dialog can say so at
/// once (the library refuses it too, and never overwrites).
pub fn check_pack_dest(dst: &std::path::Path) -> Result<(), AppError> {
    if dst.symlink_metadata().is_ok() {
        return Err(AppError::new(
            ErrorKind::Exists,
            format!("{}: already exists", dst.display()),
        ));
    }
    Ok(())
}

pub fn pack(src: PathBuf, dst: PathBuf, o: PackOptions) -> Job {
    Box::new(move |ctx: &mut Ctx| {
        let opts = WriteOptions {
            dedup: match o.dedup {
                DedupChoice::None => Dedup::None,
                DedupChoice::Directory => Dedup::Directory,
                DedupChoice::Archive => Dedup::Archive,
            },
            case_insensitive: o.case_insensitive,
            ..WriteOptions::default()
        };
        let s = corfs::pack_dir_with_progress(&src, &dst, opts, |p| ctx.progress(p))?;
        Ok(json!({
            "path": dst.display().to_string(),
            "files": s.files,
            "dirs": s.dirs,
            "dataBytes": s.data_bytes,
            "dedupedFiles": s.deduped_files,
            "dedupedBytes": s.deduped_bytes,
            "indexBytes": s.index_bytes,
            "archiveBytes": s.archive_bytes,
        }))
    })
}

pub fn verify(a: Archive) -> Job {
    Box::new(move |ctx: &mut Ctx| {
        a.verify_with_progress(|p| ctx.progress(p))?;
        Ok(json!({ "files": a.file_count() }))
    })
}

pub fn extract(a: Archive, dir: String, out: PathBuf) -> Job {
    Box::new(move |ctx: &mut Ctx| {
        let (r, cleanup) = extracting::run(&a, &dir, &out, |p| ctx.progress(p));
        ctx.note(
            serde_json::to_value(Note {
                out: out.display().to_string(),
                cleanup,
            })
            .unwrap_or_default(),
        );
        let n = r?;
        Ok(json!({ "files": n, "out": out.display().to_string() }))
    })
}

pub fn search(a: Archive, scope: String, pattern: String) -> Job {
    Box::new(move |ctx: &mut Ctx| {
        let m = Matcher::new(&pattern);
        // Both callbacks need the context; a hit waits in this cell until the tick that
        // follows its entry hands it over (so it never holds more than one).
        let pending = std::cell::RefCell::new(Vec::new());
        let end = search::scan(
            &a,
            &scope,
            &m,
            search::CAP,
            |h| pending.borrow_mut().push(h),
            |scanned, path| {
                for h in pending.borrow_mut().drain(..) {
                    ctx.hit(h);
                }
                ctx.update(scanned, 0, None, path)
            },
        )?;
        for h in pending.into_inner() {
            ctx.hit(h);
        }
        Ok(serde_json::to_value(end).unwrap_or_default())
    })
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::tasks::testing::{Recorder, recorder};
    use crate::tasks::{Outcome, TaskKind, Tasks};
    use crate::testutil::{pack as pack_fixture, write_entries};
    use std::path::Path;
    use std::sync::Arc;
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::time::Duration;

    const NONE: PackOptions = PackOptions {
        dedup: DedupChoice::None,
        case_insensitive: false,
    };

    fn source(dir: &Path, n: usize, size: usize) -> PathBuf {
        let src = dir.join("src");
        for i in 0..n {
            let p = src.join(format!("d{}/f{i:04}.bin", i % 7));
            std::fs::create_dir_all(p.parent().unwrap()).unwrap();
            std::fs::write(p, vec![(i % 251) as u8; size]).unwrap();
        }
        src
    }

    fn names_in(dir: &Path) -> Vec<String> {
        let mut v: Vec<String> = std::fs::read_dir(dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        v.sort();
        v
    }

    /// A sink that cancels the task once it has seen `after` progress events.
    /// `tasks` should be `Tasks::unthrottled()`, so that every report is an event.
    fn cancelling(tasks: &Tasks, after: usize) -> (crate::tasks::Sink, Recorder) {
        let (inner, rec) = recorder();
        let t = tasks.clone();
        let seen = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let sink: crate::tasks::Sink = Arc::new(move |ev| {
            if ev.end.is_none() && seen.fetch_add(1, Ordering::SeqCst) + 1 == after {
                t.cancel(ev.id);
            }
            inner(ev);
        });
        (sink, rec)
    }

    #[test]
    fn pack_through_the_task_layer() {
        let dir = tempfile::tempdir().unwrap();
        let src = source(dir.path(), 30, 100);
        std::fs::write(src.join("dup.bin"), vec![0u8; 100]).unwrap();
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let dst = out.join("a.corfs");
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let o = PackOptions {
            dedup: DedupChoice::Archive,
            case_insensitive: true,
        };
        let id = tasks
            .start(TaskKind::Pack, None, sink, pack(src, dst.clone(), o))
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Ok, "{:?}", end.error);
        let r = end.result.unwrap();
        assert_eq!(r["files"], 31);
        assert_eq!(r["dirs"], 7);
        assert_eq!(r["dedupedFiles"], 1, "dup.bin equals f0000.bin");
        assert_eq!(r["archiveBytes"], std::fs::metadata(&dst).unwrap().len());
        let a = Archive::open_mapped(&dst).unwrap();
        assert!(a.header().case_insensitive);
        a.verify().unwrap();
        assert_eq!(names_in(&out), vec!["a.corfs"], "no temporary files left");
        // The destination exists now: refused up front, and by the library too.
        assert_eq!(check_pack_dest(&dst).unwrap_err().kind, ErrorKind::Exists);
    }

    #[test]
    fn cancelled_pack_leaves_nothing() {
        let dir = tempfile::tempdir().unwrap();
        // Large enough that the library reports several times (once per file).
        let src = source(dir.path(), 400, 2000);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let dst = out.join("a.corfs");
        let tasks = Tasks::unthrottled();
        let (sink, mut rec) = cancelling(&tasks, 2);
        let id = tasks
            .start(TaskKind::Pack, None, sink, pack(src, dst.clone(), NONE))
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Cancelled, "{:?}", end.error);
        assert_eq!(end.error.unwrap().kind, ErrorKind::Cancelled);
        assert!(!dst.exists());
        assert!(
            names_in(&out).is_empty(),
            "temp files: {:?}",
            names_in(&out)
        );
    }

    /// App exit while a pack runs: shutdown cancels it and waits, and by the time it
    /// returns the library has removed its temporary files.
    #[test]
    fn shutdown_during_pack_leaves_no_temp_files() {
        let dir = tempfile::tempdir().unwrap();
        let src = source(dir.path(), 300, 2000);
        let out = dir.path().join("out");
        std::fs::create_dir(&out).unwrap();
        let dst = out.join("a.corfs");
        let tasks = Tasks::unthrottled();
        let (inner, mut rec) = recorder();
        // Slow the job down in the sink so that it is surely mid-way at shutdown.
        let started = Arc::new(AtomicBool::new(false));
        let s2 = started.clone();
        let sink: crate::tasks::Sink = Arc::new(move |ev| {
            if ev.end.is_none() {
                s2.store(true, Ordering::SeqCst);
                std::thread::sleep(Duration::from_millis(20));
            }
            inner(ev);
        });
        let id = tasks
            .start(TaskKind::Pack, None, sink, pack(src, dst.clone(), NONE))
            .unwrap();
        while !started.load(Ordering::SeqCst) {
            std::thread::yield_now();
        }
        // Temp files exist while it runs (the test would prove nothing otherwise).
        std::thread::sleep(Duration::from_millis(30));
        assert!(tasks.shutdown(Duration::from_secs(20)));
        assert!(!dst.exists());
        assert!(
            names_in(&out).is_empty(),
            "temp files: {:?}",
            names_in(&out)
        );
        assert_eq!(rec.until_end(id).outcome, Outcome::Cancelled);
    }

    #[test]
    fn pack_errors_name_the_path() {
        let dir = tempfile::tempdir().unwrap();
        let src = source(dir.path(), 2, 10);
        std::fs::write(src.join("Same.txt"), b"1").unwrap();
        std::fs::write(src.join("same.TXT"), b"2").unwrap();
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let dst = dir.path().join("ci.corfs");
        let o = PackOptions {
            dedup: DedupChoice::None,
            case_insensitive: true,
        };
        // macOS file systems are usually case-insensitive: one file then holds both
        // writes and there is no collision to report.
        let collide = names_in(&src).len() == 4;
        let id = tasks
            .start(
                TaskKind::Pack,
                None,
                sink.clone(),
                pack(src.clone(), dst.clone(), o),
            )
            .unwrap();
        let end = rec.until_end(id);
        if collide {
            assert_eq!(end.outcome, Outcome::Failed);
            let m = end.error.unwrap().message;
            assert!(m.contains("Same.txt") && m.contains("same.TXT"), "{m}");
            assert!(!dst.exists());
        }
        #[cfg(unix)]
        {
            std::os::unix::fs::symlink("d0", src.join("link")).unwrap();
            let dst = dir.path().join("l.corfs");
            let id = tasks
                .start(TaskKind::Pack, None, sink, pack(src.clone(), dst, NONE))
                .unwrap();
            let end = rec.until_end(id);
            assert_eq!(end.outcome, Outcome::Failed);
            let m = end.error.unwrap().message;
            assert!(m.contains(&src.join("link").display().to_string()), "{m}");
            assert!(m.contains("symlink"), "{m}");
        }
    }

    #[test]
    fn verify_ok_corrupt_and_cancelled() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<(String, Vec<u8>)> = (0..50)
            .map(|i| (format!("d/f{i:02}"), vec![i as u8; 5000]))
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, d)| (p.as_str(), d.as_slice()))
            .collect();
        let p = pack_fixture(dir.path(), "a.corfs", &refs, false);
        let tasks = Tasks::unthrottled();
        let (sink, mut rec) = recorder();
        let id = tasks
            .start(
                TaskKind::Verify,
                Some(1),
                sink.clone(),
                verify(Archive::open_mapped(&p).unwrap()),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Ok);
        assert_eq!(end.result.unwrap()["files"], 50);

        // Cancelled after the first report.
        let (csink, mut crec) = cancelling(&tasks, 2);
        let id = tasks
            .start(
                TaskKind::Verify,
                Some(1),
                csink,
                verify(Archive::open_mapped(&p).unwrap()),
            )
            .unwrap();
        assert_eq!(crec.until_end(id).outcome, Outcome::Cancelled);

        // One flipped byte in a file's data: the first problem, named by path.
        let a = Archive::open_mapped(&p).unwrap();
        let Some(corfs::Stat::File(extent)) = a.stat("d/f07").unwrap() else {
            panic!("file")
        };
        drop(a);
        let mut bytes = std::fs::read(&p).unwrap();
        bytes[extent.offset as usize + 10] ^= 0xFF;
        let bad = dir.path().join("bad.corfs");
        std::fs::write(&bad, &bytes).unwrap();
        let id = tasks
            .start(
                TaskKind::Verify,
                Some(2),
                sink,
                verify(Archive::open_mapped(&bad).unwrap()),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Failed);
        let e = end.error.unwrap();
        assert_eq!(e.kind, ErrorKind::Corrupt);
        assert!(e.message.contains("d/f07"), "{}", e.message);
    }

    /// The registry closes an archive while its task still reads it (the case
    /// `close_archive` guards against by cancelling first, here without cancelling): the
    /// job's own clone keeps the mapping alive and the task finishes normally.
    #[test]
    fn a_task_outlives_the_registry_entry() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<(String, Vec<u8>)> = (0..40)
            .map(|i| (format!("f{i:02}"), vec![1u8; 1000]))
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, d)| (p.as_str(), d.as_slice()))
            .collect();
        let p = pack_fixture(dir.path(), "a.corfs", &refs, false);
        let reg = crate::registry::Registry::default();
        let (id, _) = reg.open(&p, None).unwrap();
        let tasks = Tasks::unthrottled();
        let (inner, mut rec) = recorder();
        let (closed_tx, closed_rx) = std::sync::mpsc::channel::<()>();
        let closed_rx = std::sync::Mutex::new(closed_rx);
        // The first report waits until the registry has let go of the archive.
        let sink: crate::tasks::Sink = Arc::new(move |ev| {
            if ev.end.is_none() && ev.progress.files == 1 {
                let _ = closed_rx.lock().unwrap().recv();
            }
            inner(ev);
        });
        let a = crate::source::local(&reg.get(id).unwrap().archive)
            .unwrap()
            .clone();
        let t = tasks
            .start(TaskKind::Verify, Some(id), sink, verify(a))
            .unwrap();
        assert!(reg.close(id));
        closed_tx.send(()).unwrap();
        let end = rec.until_end(t);
        assert_eq!(end.outcome, Outcome::Ok);
        assert_eq!(end.result.unwrap()["files"], 40);
    }

    #[test]
    fn extract_through_the_task_layer_with_its_note() {
        let dir = tempfile::tempdir().unwrap();
        let files: Vec<(String, Vec<u8>)> = (0..60)
            .map(|i| (format!("t/s{}/f{i:02}", i % 3), vec![i as u8; 4000]))
            .collect();
        let refs: Vec<(&str, &[u8])> = files
            .iter()
            .map(|(p, d)| (p.as_str(), d.as_slice()))
            .collect();
        let p = pack_fixture(dir.path(), "a.corfs", &refs, false);
        let tasks = Tasks::unthrottled();
        let (sink, mut rec) = recorder();
        let out = dir.path().join("x");
        let id = tasks
            .start(
                TaskKind::Extract,
                Some(1),
                sink,
                extract(
                    Archive::open_mapped(&p).unwrap(),
                    "t/s1".into(),
                    out.clone(),
                ),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Ok);
        assert_eq!(end.result.unwrap()["files"], 20);
        assert_eq!(std::fs::read(out.join("f01")).unwrap(), vec![1u8; 4000]);

        // Cancelled into a new directory: removed, and the note says so.
        let out = dir.path().join("y");
        let (csink, mut crec) = cancelling(&tasks, 2);
        let id = tasks
            .start(
                TaskKind::Extract,
                Some(1),
                csink,
                extract(
                    Archive::open_mapped(&p).unwrap(),
                    String::new(),
                    out.clone(),
                ),
            )
            .unwrap();
        let end = crec.until_end(id);
        assert_eq!(end.outcome, Outcome::Cancelled);
        assert_eq!(end.note.unwrap()["cleanup"], "removed");
        assert!(!out.exists());

        // Into an existing empty directory: kept, and said so.
        let out = dir.path().join("z");
        std::fs::create_dir(&out).unwrap();
        let (csink, mut crec) = cancelling(&tasks, 2);
        let id = tasks
            .start(
                TaskKind::Extract,
                Some(1),
                csink,
                extract(
                    Archive::open_mapped(&p).unwrap(),
                    String::new(),
                    out.clone(),
                ),
            )
            .unwrap();
        let end = crec.until_end(id);
        assert_eq!(end.outcome, Outcome::Cancelled);
        assert_eq!(end.note.unwrap()["cleanup"], "kept_preexisting");
        assert!(out.is_dir() && std::fs::read_dir(&out).unwrap().next().is_some());
    }

    #[test]
    fn search_through_the_task_layer() {
        let dir = tempfile::tempdir().unwrap();
        let names: Vec<String> = (0..300).map(|i| format!("z/tile_{i:03}.png")).collect();
        let refs: Vec<&str> = names.iter().map(String::as_str).collect();
        let p = write_entries(dir.path(), "a.corfs", &refs, &[], false, 256);
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let id = tasks
            .start(
                TaskKind::Search,
                Some(1),
                sink,
                search(
                    Archive::open_mapped(&p).unwrap(),
                    "z".into(),
                    "TILE_1?5.png".into(),
                ),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Ok);
        assert_eq!(end.result.unwrap()["hits"], 10);
        let hits: Vec<String> = rec
            .of(id)
            .iter()
            .flat_map(|e| e.hits.iter().map(|h| h.path.clone()))
            .collect();
        let want: Vec<String> = (0..10).map(|i| format!("z/tile_1{i}5.png")).collect();
        assert_eq!(hits, want, "every hit delivered once, in key order");
    }
}
