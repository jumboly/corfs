//! Background tasks: pack, verify, extract and search run on worker threads of their
//! own (not on the async runtime, whose few threads serve every command), report
//! throttled progress through a [`Sink`], and stop when asked.
//!
//! Concurrency rule (docs/viewer-plan.md §3, stage 2b): at most one task of each kind
//! at a time. A second pack, verify or extract is refused with `Busy` (the user sees
//! the first one in the progress bar and can cancel it); a new search replaces the
//! running one (typing a new pattern must not wait for the old scan). Tasks of
//! different kinds run side by side.
//!
//! Every task ends with exactly one final event (`end` set), whatever happens: success,
//! cancellation, an error, or a panic in the job. Before that event is sent the task is
//! already gone from the running set, so the UI may start the next one as soon as it
//! hears the end, and [`Tasks::cancel_and_wait`] returns only after the job (and the
//! library's own cleanup, e.g. removing a pack's temporary files) has finished.

use crate::error::{AppError, AppResult, ErrorKind, guard};
use crate::registry::ArchiveId;
use crate::search::Hit;
use serde::{Deserialize, Serialize};
use serde_json::Value;
use std::collections::HashMap;
use std::ops::ControlFlow;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Condvar, Mutex, MutexGuard};
use std::time::{Duration, Instant};

pub type TaskId = u64;

/// Fastest rate of progress events (10 per second): faster is noise to a person and
/// costs IPC and re-rendering for nothing.
pub const INTERVAL: Duration = Duration::from_millis(100);

#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum TaskKind {
    Pack,
    Verify,
    Extract,
    Search,
}

#[derive(Debug, Clone, Default, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct Snapshot {
    /// Files done (for search: entries scanned).
    pub files: u64,
    pub bytes: u64,
    pub total_files: Option<u64>,
    /// The path being processed, as the library reports it.
    pub path: String,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Outcome {
    Ok,
    Cancelled,
    Failed,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct End {
    pub outcome: Outcome,
    /// What the job returned on success (statistics, counts).
    pub result: Option<Value>,
    pub error: Option<AppError>,
    /// Facts the user needs whatever the outcome (e.g. whether a partial extract was
    /// removed); set by the job with [`Ctx::note`].
    pub note: Option<Value>,
}

#[derive(Debug, Clone, PartialEq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct TaskEvent {
    pub id: TaskId,
    pub kind: TaskKind,
    pub archive: Option<ArchiveId>,
    pub progress: Snapshot,
    pub elapsed_ms: u64,
    /// Search results found since the previous event (empty for other kinds).
    pub hits: Vec<Hit>,
    /// Set on the last event of the task, and only there.
    pub end: Option<End>,
}

/// Where events go: the WebView in the app, a vector in tests.
pub type Sink = Arc<dyn Fn(TaskEvent) + Send + Sync>;

/// Time-based throttle: the first call is due, later ones once `interval` has passed.
#[derive(Debug)]
pub struct Throttle {
    last: Option<Instant>,
    interval: Duration,
}

impl Throttle {
    pub fn new(interval: Duration) -> Throttle {
        Throttle {
            last: None,
            interval,
        }
    }

    pub fn due(&mut self, now: Instant) -> bool {
        if self
            .last
            .is_some_and(|l| now.saturating_duration_since(l) < self.interval)
        {
            return false;
        }
        self.last = Some(now);
        true
    }
}

/// What a job sees: its cancel flag and the progress reporter.
pub struct Ctx {
    id: TaskId,
    kind: TaskKind,
    archive: Option<ArchiveId>,
    cancel: Arc<AtomicBool>,
    sink: Sink,
    throttle: Throttle,
    started: Instant,
    snap: Snapshot,
    hits: Vec<Hit>,
    note: Option<Value>,
}

impl Ctx {
    pub fn is_cancelled(&self) -> bool {
        self.cancel.load(Ordering::Relaxed)
    }

    /// The library's progress callback: records the numbers, sends an event when one
    /// is due, and asks the library to stop once the task is cancelled.
    pub fn progress(&mut self, p: &corfs::Progress<'_>) -> ControlFlow<()> {
        self.update(p.files, p.bytes, p.total_files, p.path)
    }

    pub fn update(
        &mut self,
        files: u64,
        bytes: u64,
        total_files: Option<u64>,
        path: &str,
    ) -> ControlFlow<()> {
        if self.is_cancelled() {
            return ControlFlow::Break(());
        }
        self.snap.files = files;
        self.snap.bytes = bytes;
        self.snap.total_files = total_files;
        // Reuses the buffer: this runs once per entry, millions of times in a search.
        self.snap.path.clear();
        self.snap.path.push_str(path);
        if self.throttle.due(Instant::now()) {
            self.emit(None);
        }
        ControlFlow::Continue(())
    }

    /// A search result; sent with the next progress event.
    pub fn hit(&mut self, h: Hit) {
        self.hits.push(h);
    }

    pub fn note(&mut self, v: Value) {
        self.note = Some(v);
    }

    fn emit(&mut self, end: Option<End>) {
        let ev = TaskEvent {
            id: self.id,
            kind: self.kind,
            archive: self.archive,
            progress: self.snap.clone(),
            elapsed_ms: u64::try_from(self.started.elapsed().as_millis()).unwrap_or(u64::MAX),
            hits: std::mem::take(&mut self.hits),
            end,
        };
        // A sink that panics (a bug) must not stop the final event of other tasks or
        // kill the worker before it reports.
        let sink = self.sink.clone();
        let _ = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| sink(ev)));
    }
}

struct Running {
    kind: TaskKind,
    archive: Option<ArchiveId>,
    cancel: Arc<AtomicBool>,
}

#[derive(Default)]
struct State {
    next: TaskId,
    running: HashMap<TaskId, Running>,
}

#[derive(Default)]
struct Inner {
    state: Mutex<State>,
    /// Signalled whenever a task leaves the running set.
    gone: Condvar,
}

#[derive(Clone)]
pub struct Tasks {
    inner: Arc<Inner>,
    interval: Duration,
}

impl Default for Tasks {
    fn default() -> Self {
        Tasks {
            inner: Arc::default(),
            interval: INTERVAL,
        }
    }
}

pub type Job = Box<dyn FnOnce(&mut Ctx) -> AppResult<Value> + Send + 'static>;

impl Tasks {
    /// Every progress report becomes an event: tests that act on events (cancel after
    /// the n-th) must not depend on how fast the machine is.
    #[cfg(test)]
    pub fn unthrottled() -> Tasks {
        Tasks {
            interval: Duration::ZERO,
            ..Tasks::default()
        }
    }

    fn state(&self) -> MutexGuard<'_, State> {
        // Every mutation is a single insert/remove, so a poisoned map is still consistent.
        self.inner.state.lock().unwrap_or_else(|p| p.into_inner())
    }

    /// Starts `job` on a new thread. Refused with `Busy` while a task of the same kind
    /// runs, except for search, which cancels the running search instead.
    pub fn start(
        &self,
        kind: TaskKind,
        archive: Option<ArchiveId>,
        sink: Sink,
        job: Job,
    ) -> AppResult<TaskId> {
        let cancel = Arc::new(AtomicBool::new(false));
        let id = {
            let mut s = self.state();
            for t in s.running.values().filter(|t| t.kind == kind) {
                if kind == TaskKind::Search {
                    t.cancel.store(true, Ordering::Relaxed);
                } else {
                    return Err(AppError::new(
                        ErrorKind::Busy,
                        format!("a {kind:?} task is already running").to_lowercase(),
                    ));
                }
            }
            s.next += 1;
            let id = s.next;
            s.running.insert(
                id,
                Running {
                    kind,
                    archive,
                    cancel: cancel.clone(),
                },
            );
            id
        };
        let mut ctx = Ctx {
            id,
            kind,
            archive,
            cancel,
            sink,
            throttle: Throttle::new(self.interval),
            started: Instant::now(),
            snap: Snapshot::default(),
            hits: Vec::new(),
            note: None,
        };
        let tasks = self.clone();
        let spawned = std::thread::Builder::new()
            .name(format!("corfs-{kind:?}-{id}").to_lowercase())
            .spawn(move || tasks.work(&mut ctx, job));
        if let Err(e) = spawned {
            self.finished(id);
            return Err(AppError::new(ErrorKind::Internal, e.to_string()));
        }
        Ok(id)
    }

    fn work(&self, ctx: &mut Ctx, job: Job) {
        // The bar appears at once, before the first library report.
        ctx.throttle.due(Instant::now());
        ctx.emit(None);
        let r = if ctx.is_cancelled() {
            Err(AppError::new(ErrorKind::Cancelled, "cancelled"))
        } else {
            guard(|| job(ctx))
        };
        let end = match r {
            Ok(v) => End {
                outcome: Outcome::Ok,
                result: Some(v),
                error: None,
                note: ctx.note.take(),
            },
            Err(e) => End {
                outcome: if e.kind == ErrorKind::Cancelled {
                    Outcome::Cancelled
                } else {
                    Outcome::Failed
                },
                result: None,
                error: Some(e),
                note: ctx.note.take(),
            },
        };
        self.finished(ctx.id);
        ctx.emit(Some(end));
    }

    fn finished(&self, id: TaskId) {
        self.state().running.remove(&id);
        self.inner.gone.notify_all();
    }

    /// Asks task `id` to stop; false when it is not running (finished, or never was).
    pub fn cancel(&self, id: TaskId) -> bool {
        match self.state().running.get(&id) {
            Some(t) => {
                t.cancel.store(true, Ordering::Relaxed);
                true
            }
            None => false,
        }
    }

    /// Cancels every task that `which` selects and waits until they have all finished,
    /// at most `timeout`. True when none of them is left.
    pub fn cancel_and_wait(
        &self,
        which: impl Fn(TaskKind, Option<ArchiveId>) -> bool,
        timeout: Duration,
    ) -> bool {
        let deadline = Instant::now() + timeout;
        let mut s = self.state();
        for t in s.running.values().filter(|t| which(t.kind, t.archive)) {
            t.cancel.store(true, Ordering::Relaxed);
        }
        loop {
            if !s.running.values().any(|t| which(t.kind, t.archive)) {
                return true;
            }
            let left = deadline.saturating_duration_since(Instant::now());
            if left.is_zero() {
                return false;
            }
            s = self
                .inner
                .gone
                .wait_timeout(s, left)
                .unwrap_or_else(|p| p.into_inner())
                .0;
        }
    }

    /// App exit: cancel everything and wait for the workers, so that a pack removes its
    /// temporary files before the process goes.
    pub fn shutdown(&self, timeout: Duration) -> bool {
        self.cancel_and_wait(|_, _| true, timeout)
    }

    #[cfg(test)]
    pub fn running(&self) -> Vec<(TaskId, TaskKind)> {
        let mut v: Vec<_> = self
            .state()
            .running
            .iter()
            .map(|(id, t)| (*id, t.kind))
            .collect();
        v.sort_by_key(|(id, _)| *id);
        v
    }
}

/// Test helpers: a sink that records events, and waiting for a task's end.
#[cfg(test)]
pub mod testing {
    use super::*;
    use std::sync::mpsc;

    pub struct Recorder {
        pub rx: mpsc::Receiver<TaskEvent>,
        pub all: Vec<TaskEvent>,
    }

    pub fn recorder() -> (Sink, Recorder) {
        let (tx, rx) = mpsc::channel();
        let tx = Mutex::new(tx);
        let sink: Sink = Arc::new(move |ev| {
            let _ = tx.lock().unwrap().send(ev);
        });
        (
            sink,
            Recorder {
                rx,
                all: Vec::new(),
            },
        )
    }

    impl Recorder {
        /// Events until the end of task `id`; panics after 30 s.
        pub fn until_end(&mut self, id: TaskId) -> End {
            // Tasks end in any order: an end may have arrived while waiting for another.
            if let Some(e) = self
                .all
                .iter()
                .find_map(|e| e.end.clone().filter(|_| e.id == id))
            {
                return e;
            }
            loop {
                let ev = self
                    .rx
                    .recv_timeout(Duration::from_secs(30))
                    .expect("task did not end");
                let end = (ev.id == id).then(|| ev.end.clone()).flatten();
                self.all.push(ev);
                if let Some(e) = end {
                    return e;
                }
            }
        }

        pub fn of(&self, id: TaskId) -> Vec<&TaskEvent> {
            self.all.iter().filter(|e| e.id == id).collect()
        }
    }
}

#[cfg(test)]
mod tests {
    use super::testing::recorder;
    use super::*;
    use std::sync::mpsc;

    fn job(f: impl FnOnce(&mut Ctx) -> AppResult<Value> + Send + 'static) -> Job {
        Box::new(f)
    }

    #[test]
    fn throttle_lets_one_event_through_per_interval() {
        let mut t = Throttle::new(INTERVAL);
        let t0 = Instant::now();
        assert!(t.due(t0), "the first one is due");
        assert!(!t.due(t0 + Duration::from_millis(1)));
        assert!(!t.due(t0 + INTERVAL - Duration::from_millis(1)));
        assert!(t.due(t0 + INTERVAL));
        assert!(!t.due(t0 + INTERVAL + Duration::from_millis(50)));
        assert!(t.due(t0 + INTERVAL * 3));
        // A clock that goes backwards does not make every call due.
        assert!(!t.due(t0));
    }

    #[test]
    fn many_updates_give_few_events_and_always_a_final_one() {
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let id = tasks
            .start(
                TaskKind::Verify,
                None,
                sink,
                job(|ctx| {
                    // 100k reports within a few milliseconds: at most a handful of events.
                    for i in 0..100_000 {
                        if ctx.update(i, i * 10, Some(100_000), "a/b").is_break() {
                            break;
                        }
                    }
                    Ok(serde_json::json!({ "n": 1 }))
                }),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Ok);
        assert_eq!(end.result, Some(serde_json::json!({ "n": 1 })));
        let evs = rec.of(id);
        assert!(evs.len() >= 2, "a start event and the final one");
        assert!(evs.len() < 50, "throttled: {} events", evs.len());
        assert!(evs[..evs.len() - 1].iter().all(|e| e.end.is_none()));
        // The final event carries the last numbers.
        let last = evs.last().unwrap();
        assert_eq!(last.progress.files, 99_999);
        assert_eq!(last.progress.total_files, Some(100_000));
        assert!(tasks.running().is_empty());
    }

    /// A job that waits for the test before it starts reporting.
    fn gated(release: mpsc::Receiver<()>, steps: u64) -> Job {
        job(move |ctx| {
            release.recv().unwrap();
            for i in 0..steps {
                if ctx.update(i, 0, None, "x").is_break() {
                    return Err(AppError::new(ErrorKind::Cancelled, "cancelled"));
                }
                std::thread::sleep(Duration::from_millis(1));
            }
            Ok(Value::Null)
        })
    }

    #[test]
    fn cancel_at_start_middle_and_end() {
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        // At the start: cancelled before the first report.
        let (go, rx) = mpsc::channel();
        let id = tasks
            .start(TaskKind::Pack, None, sink.clone(), gated(rx, 10))
            .unwrap();
        assert!(tasks.cancel(id));
        go.send(()).unwrap();
        assert_eq!(rec.until_end(id).outcome, Outcome::Cancelled);

        // In the middle: the job sees the flag at its next report.
        let (go, rx) = mpsc::channel();
        let id = tasks
            .start(TaskKind::Pack, None, sink.clone(), gated(rx, 100_000))
            .unwrap();
        go.send(()).unwrap();
        std::thread::sleep(Duration::from_millis(30));
        assert!(tasks.cancel(id));
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Cancelled);
        assert_eq!(end.error.unwrap().kind, ErrorKind::Cancelled);

        // At the end: too late, the task already succeeded.
        let (go, rx) = mpsc::channel();
        let id = tasks
            .start(TaskKind::Pack, None, sink, gated(rx, 1))
            .unwrap();
        go.send(()).unwrap();
        assert_eq!(rec.until_end(id).outcome, Outcome::Ok);
        assert!(!tasks.cancel(id), "nothing left to cancel");
    }

    #[test]
    fn one_task_per_kind_but_search_replaces() {
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let (go, rx) = mpsc::channel();
        let pack = tasks
            .start(TaskKind::Pack, None, sink.clone(), gated(rx, 1))
            .unwrap();
        let (_, rx2) = mpsc::channel::<()>();
        let e = tasks
            .start(TaskKind::Pack, None, sink.clone(), gated(rx2, 1))
            .unwrap_err();
        assert_eq!(e.kind, ErrorKind::Busy);
        // Another kind runs alongside.
        let (go_v, rx_v) = mpsc::channel();
        let verify = tasks
            .start(TaskKind::Verify, Some(1), sink.clone(), gated(rx_v, 1))
            .unwrap();
        assert_eq!(
            tasks.running(),
            vec![(pack, TaskKind::Pack), (verify, TaskKind::Verify)]
        );
        go.send(()).unwrap();
        go_v.send(()).unwrap();
        assert_eq!(rec.until_end(pack).outcome, Outcome::Ok);
        assert_eq!(rec.until_end(verify).outcome, Outcome::Ok);
        // Once ended (the final event was seen), the same kind can start again at once.
        let (go, rx) = mpsc::channel();
        let again = tasks
            .start(TaskKind::Pack, None, sink.clone(), gated(rx, 1))
            .unwrap();
        go.send(()).unwrap();
        assert_eq!(rec.until_end(again).outcome, Outcome::Ok);

        // Search: the second cancels the first.
        let s1 = tasks
            .start(
                TaskKind::Search,
                Some(1),
                sink.clone(),
                job(|ctx| {
                    while ctx.update(0, 0, None, "").is_continue() {
                        std::thread::sleep(Duration::from_millis(1));
                    }
                    Err(AppError::new(ErrorKind::Cancelled, "cancelled"))
                }),
            )
            .unwrap();
        let s2 = tasks
            .start(TaskKind::Search, Some(1), sink, job(|_| Ok(Value::Null)))
            .unwrap();
        assert_eq!(rec.until_end(s1).outcome, Outcome::Cancelled);
        assert_eq!(rec.until_end(s2).outcome, Outcome::Ok);
    }

    #[test]
    fn errors_and_panics_still_end_the_task() {
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let id = tasks
            .start(
                TaskKind::Verify,
                None,
                sink.clone(),
                job(|_| Err(AppError::new(ErrorKind::Corrupt, "index block 3: bad"))),
            )
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Failed);
        assert_eq!(end.error.unwrap().message, "index block 3: bad");
        let id = tasks
            .start(TaskKind::Verify, None, sink, job(|_| panic!("boom")))
            .unwrap();
        let end = rec.until_end(id);
        assert_eq!(end.outcome, Outcome::Failed);
        assert_eq!(end.error.unwrap().kind, ErrorKind::Internal);
        assert!(tasks.running().is_empty());
    }

    #[test]
    fn cancel_and_wait_selects_by_archive_and_waits() {
        let tasks = Tasks::default();
        let (sink, mut rec) = recorder();
        let looping = || {
            job(|ctx| {
                while ctx.update(0, 0, None, "").is_continue() {
                    std::thread::sleep(Duration::from_millis(2));
                }
                // Slow cleanup after the stop: the wait must cover it.
                std::thread::sleep(Duration::from_millis(50));
                Err(AppError::new(ErrorKind::Cancelled, "cancelled"))
            })
        };
        let a = tasks
            .start(TaskKind::Verify, Some(1), sink.clone(), looping())
            .unwrap();
        let b = tasks
            .start(TaskKind::Extract, Some(2), sink.clone(), looping())
            .unwrap();
        assert!(tasks.cancel_and_wait(|_, ar| ar == Some(1), Duration::from_secs(10)));
        assert_eq!(tasks.running(), vec![(b, TaskKind::Extract)]);
        assert_eq!(rec.until_end(a).outcome, Outcome::Cancelled);
        // A task that ignores the flag: the wait gives up at the timeout.
        let (stop, rx) = mpsc::channel::<()>();
        let (running, in_job) = mpsc::channel::<()>();
        let c = tasks
            .start(
                TaskKind::Pack,
                None,
                sink,
                job(move |_| {
                    running.send(()).unwrap();
                    let _ = rx.recv();
                    Ok(Value::Null)
                }),
            )
            .unwrap();
        in_job.recv().unwrap();
        assert!(!tasks.shutdown(Duration::from_millis(100)));
        drop(stop);
        assert!(tasks.shutdown(Duration::from_secs(10)));
        assert_eq!(rec.until_end(b).outcome, Outcome::Cancelled);
        assert_eq!(rec.until_end(c).outcome, Outcome::Ok);
    }
}
