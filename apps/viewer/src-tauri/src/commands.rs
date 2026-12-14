//! Tauri commands: argument plumbing around the plain modules, nothing more.
//!
//! Every command is `async` so it runs off the main thread (a dialog waits for the
//! user, a save copies a whole file), and every body runs inside `guard`, so a panic
//! becomes an error the UI shows instead of a dead app. Commands that read an archive
//! run on the blocking pool ([`blocking`]): a remote read waits on the network.

use crate::Shared;
use crate::error::{AppError, AppResult, ErrorKind, guard};
use crate::extracting;
use crate::jobs::{self, PackOptions};
use crate::listing::{self, Cursor, Kind, Page};
use crate::picks::{Picked, Role};
use crate::preview::{self, Preview, TextEncoding};
use crate::recent::{self, Recent};
use crate::registry::{ArchiveId, ArchiveInfo};
use crate::remote::{self, StatsView};
use crate::settings::{self, Settings};
use crate::sorted::{self, Sort, SortedPage};
use crate::tasks::{Sink, TaskId, TaskKind};
use serde::Serialize;
use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;
use tauri::Emitter;
use tauri::{AppHandle, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

#[derive(Serialize)]
pub struct OpenedArchive {
    id: ArchiveId,
    info: ArchiveInfo,
}

fn config_dir(app: &AppHandle) -> AppResult<PathBuf> {
    if let Some(d) = crate::selftest::config_dir() {
        return Ok(d);
    }
    app.path()
        .app_config_dir()
        .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))
}

/// Runs `f` on the async runtime's blocking pool. Async commands otherwise run on the
/// runtime's few worker threads (not the UI thread), and a remote read can wait there
/// for up to the HTTP timeouts; enough of those at once would stall every other
/// command, local ones included.
async fn blocking<T: Send + 'static>(
    app: AppHandle,
    f: impl FnOnce(&AppHandle, &Shared) -> AppResult<T> + Send + 'static,
) -> AppResult<T> {
    tauri::async_runtime::spawn_blocking(move || {
        let shared = app.state::<Shared>();
        guard(|| f(&app, &shared))
    })
    .await
    .unwrap_or_else(|e| Err(AppError::new(ErrorKind::Internal, e.to_string())))
}

fn remember(app: &AppHandle, info: ArchiveInfo, id: ArchiveId) -> OpenedArchive {
    // The list is a convenience: failing to update it must not fail the open. (It
    // keeps no URL with a query string; see `recent::add`.)
    if let Ok(dir) = config_dir(app) {
        let _ = recent::add(&dir, &info.path);
    }
    OpenedArchive { id, info }
}

/// Opens `path`, a file path or (from the recent list or the last session) a URL; with
/// `expect` (the fingerprint saved by an earlier run) an archive that is no longer the
/// same fails with `Changed` instead (restoring the last session).
#[tauri::command]
pub async fn open_archive(
    app: AppHandle,
    path: String,
    expect: Option<String>,
) -> AppResult<OpenedArchive> {
    blocking(app, move |app, shared| {
        let (id, info) = if remote::is_url(&path) {
            shared.registry.open_url(&path, expect.as_deref())?
        } else {
            shared.registry.open(Path::new(&path), expect.as_deref())?
        };
        Ok(remember(app, info, id))
    })
    .await
}

/// Opens the archive at `url` (typed by the user): anything that is not an `http://` or
/// `https://` URL fails with `InvalidUrl`, even if it would name a local file.
#[tauri::command]
pub async fn open_url(app: AppHandle, url: String) -> AppResult<OpenedArchive> {
    blocking(app, move |app, shared| {
        let (id, info) = shared.registry.open_url(&url, None)?;
        Ok(remember(app, info, id))
    })
    .await
}

/// Requests and bytes of a remote archive so far; `None` for a local one.
#[tauri::command]
pub async fn remote_stats(
    shared: State<'_, Shared>,
    id: ArchiveId,
) -> AppResult<Option<StatsView>> {
    guard(|| Ok(shared.registry.get(id)?.stats()))
}

/// Native open dialog, then open. `None` when the user cancels.
#[tauri::command]
pub async fn pick_archive(
    app: AppHandle,
    window: WebviewWindow,
    shared: State<'_, Shared>,
) -> AppResult<Option<OpenedArchive>> {
    guard(|| {
        let picked = app
            .dialog()
            .file()
            .set_parent(&window)
            // `.json`: a collection manifest (`name.corfs.json`; a filter cannot name a
            // double extension).
            .add_filter("CORFS", &["corfs", "json"])
            .blocking_pick_file();
        let Some(p) = picked else { return Ok(None) };
        let p = p
            .into_path()
            .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))?;
        let (id, info) = shared.registry.open(&p, None)?;
        Ok(Some(remember(&app, info, id)))
    })
}

/// Cancels the archive's tasks (verify, extract, search) and waits for them before
/// closing; their workers hold their own `Archive` clone, so even a task that does not
/// stop in time reads a mapping that stays valid until it drops it.
#[tauri::command]
pub async fn close_archive(shared: State<'_, Shared>, id: ArchiveId) -> AppResult<()> {
    guard(|| {
        shared
            .tasks
            .cancel_and_wait(|_, a| a == Some(id), CLOSE_WAIT);
        shared.registry.close(id);
        Ok(())
    })
}

/// Cheap poll: fails with `Changed` (and closes the archive) once the file on disk no
/// longer matches what was opened.
#[tauri::command]
pub async fn check_archive(shared: State<'_, Shared>, id: ArchiveId) -> AppResult<()> {
    guard(|| shared.registry.get(id).map(|_| ()))
}

/// A page in key order, folders first (any directory size).
#[tauri::command]
pub async fn list_dir(
    app: AppHandle,
    id: ArchiveId,
    dir: String,
    after: Option<Cursor>,
    limit: usize,
    dirs_only: bool,
) -> AppResult<Page> {
    blocking(app, move |_, shared| {
        let o = shared.registry.get(id)?;
        listing::list_dir(&o.archive, &dir, after.as_ref(), limit, dirs_only)
    })
    .await
}

/// A page of the sorted listing, or `None` when the directory has more than
/// `sorted::SORT_LIMIT` entries (the UI falls back to `list_dir`).
#[tauri::command]
pub async fn list_sorted(
    app: AppHandle,
    id: ArchiveId,
    dir: String,
    sort: Sort,
    offset: usize,
    limit: usize,
) -> AppResult<Option<SortedPage>> {
    blocking(app, move |_, shared| {
        let o = shared.registry.get(id)?;
        sorted::page(&o.snapshots, &o.archive, &dir, sort, offset, limit)
    })
    .await
}

/// Where an entry is in the list. For a sorted directory its index; for one in key
/// order a page that starts at it (its index would cost counting everything before it).
#[derive(Debug, Serialize)]
pub struct Located {
    index: Option<usize>,
    page: Option<Page>,
}

/// Finds the first entry whose name starts with `query` (type-ahead), or the entry
/// named `query` (`exact`: restoring a selection), in list order: folders first.
/// `sort` is the order of a sorted directory, `None` for key order.
#[tauri::command]
pub async fn locate(
    app: AppHandle,
    id: ArchiveId,
    dir: String,
    sort: Option<Sort>,
    query: String,
    exact: bool,
    limit: usize,
) -> AppResult<Option<Located>> {
    blocking(app, move |_, shared| {
        let o = shared.registry.get(id)?;
        let a = &o.archive;
        if let Some(sort) = sort {
            let index = sorted::position(&o.snapshots, a, &dir, sort, &query, exact)?;
            return Ok(index.map(|i| Located {
                index: Some(i),
                page: None,
            }));
        }
        let hit = if exact {
            listing::child(a, &dir, &query)?
        } else {
            match listing::seek(a, &dir, Kind::Dir, &query)? {
                Some(h) => Some(h),
                None => listing::seek(a, &dir, Kind::File, &query)?,
            }
        };
        hit.map(|h| {
            Ok(Located {
                index: None,
                page: Some(listing::page_from(a, &dir, h, limit)?),
            })
        })
        .transpose()
    })
    .await
}

#[derive(Serialize)]
pub struct FileInfo {
    kind: Kind,
    /// As stored (a case-insensitive archive may have been asked in another spelling).
    path: String,
    len: Option<u64>,
    offset: Option<u64>,
    crc32c: Option<u32>,
    /// Only for files.
    preview: Option<Preview>,
    /// Only for text previews: the encoding to start with.
    encoding: Option<TextEncoding>,
}

#[tauri::command]
pub async fn stat(app: AppHandle, id: ArchiveId, path: String) -> AppResult<FileInfo> {
    blocking(app, move |_, shared| {
        let o = shared.registry.get(id)?;
        let s = listing::stat(&o.archive, &path)?;
        let (preview, encoding) = match s.kind {
            Kind::Dir => (None, None),
            Kind::File => {
                // Only the head, and only when the type depends on it: remotely that is
                // one request of at most 64 KiB, or none.
                let head = if preview::needs_head(&s.path) {
                    match o.archive.open_file(&s.path)? {
                        Some(b) => crate::source::read(&b, 0, preview::TEXT_PREVIEW_BYTES as u64)?,
                        None => Vec::new(),
                    }
                } else {
                    Vec::new()
                };
                let (p, e) = preview::classify(&s.path, &head);
                (Some(p), e)
            }
        };
        Ok(FileInfo {
            kind: s.kind,
            path: s.path,
            len: s.len,
            offset: s.offset,
            crc32c: s.crc32c,
            preview,
            encoding,
        })
    })
    .await
}

/// Bytes per read while saving: one request each for a remote archive, so large enough
/// that a big file is not thousands of requests, small enough to hold in memory.
const SAVE_CHUNK: u64 = 8 << 20;

/// Native save dialog for file `path`, then a copy in chunks, checked against the
/// file's CRC-32C (a remote file arrives in ranges, which the library cannot check).
/// The destination never comes from the WebView, so the UI cannot write anywhere the
/// user did not choose. Returns the destination, or `None` when the user cancels.
#[tauri::command]
pub async fn save_file(
    app: AppHandle,
    window: WebviewWindow,
    id: ArchiveId,
    path: String,
) -> AppResult<Option<String>> {
    blocking(app, move |app, shared| {
        let o = shared.registry.get(id)?;
        let s = listing::stat(&o.archive, &path)?;
        let (Kind::File, Some(crc)) = (s.kind, s.crc32c) else {
            return Err(AppError::new(ErrorKind::NotAFile, path));
        };
        let src = o
            .archive
            .open_file(&s.path)?
            .ok_or_else(|| AppError::new(ErrorKind::NotFound, path.clone()))?;
        let name = s.path.rsplit('/').next().unwrap_or(&s.path).to_owned();
        // The dialog asks before replacing an existing file.
        let picked = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_file_name(name)
            .blocking_save_file();
        let Some(dest) = picked else { return Ok(None) };
        let dest = dest
            .into_path()
            .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))?;
        if let Err(e) = copy_checked(&src, crc, &dest) {
            // Do not leave a truncated or damaged copy that looks like the file.
            let _ = std::fs::remove_file(&dest);
            return Err(AppError::new(
                e.kind,
                format!("{}: {}", dest.display(), e.message),
            ));
        }
        Ok(Some(dest.display().to_string()))
    })
    .await
}

fn copy_checked(src: &corfs::File, crc: u32, dest: &Path) -> AppResult<()> {
    use std::io::Write;
    let mut out = std::fs::File::create(dest)?;
    let mut got = 0u32;
    let mut at = 0u64;
    while at < src.len() {
        let chunk = crate::source::read(src, at, SAVE_CHUNK)?;
        if chunk.is_empty() {
            return Err(AppError::new(ErrorKind::Io, "the file ended early"));
        }
        got = corfs_core::crc32c_append(got, &chunk);
        out.write_all(&chunk)?;
        at += chunk.len() as u64;
    }
    if got != crc {
        return Err(AppError::new(ErrorKind::Corrupt, "checksum mismatch"));
    }
    out.sync_all()?;
    Ok(())
}

#[tauri::command]
pub async fn recent_list(app: AppHandle) -> AppResult<Vec<Recent>> {
    guard(|| Ok(recent::list(&config_dir(&app)?)))
}

/// The path given on the command line, once (a reload must not reopen it).
#[tauri::command]
pub async fn startup_path(shared: State<'_, Shared>) -> AppResult<Option<String>> {
    guard(|| {
        Ok(shared
            .startup
            .lock()
            .unwrap_or_else(|p| p.into_inner())
            .take())
    })
}

#[tauri::command]
pub async fn settings_load(app: AppHandle) -> AppResult<Settings> {
    guard(|| Ok(settings::load(&config_dir(&app)?)))
}

#[tauri::command]
pub async fn settings_save(app: AppHandle, settings: Settings) -> AppResult<()> {
    guard(|| Ok(settings::save(&config_dir(&app)?, &settings)?))
}

// ---- Stage 2b: background tasks (see `tasks`) and the dialogs that feed them. ----

/// How long closing an archive waits for its tasks to stop. The library checks the
/// cancel flag at every entry and every MiB, so this is only reached on a stuck disk.
const CLOSE_WAIT: Duration = Duration::from_secs(5);

/// Event name of task progress and results (`tasks::TaskEvent`).
pub const TASK_EVENT: &str = "task";

pub fn sink(app: &AppHandle) -> Sink {
    let app = app.clone();
    Arc::new(move |ev| {
        let _ = app.emit(TASK_EVENT, ev);
    })
}

/// Native folder picker for a pack source or an extract destination.
#[tauri::command]
pub async fn pick_folder(
    app: AppHandle,
    window: WebviewWindow,
    shared: State<'_, Shared>,
    role: Role,
) -> AppResult<Option<Picked>> {
    guard(|| {
        if role == Role::PackDest {
            return Err(AppError::new(ErrorKind::InvalidPath, "not a folder choice"));
        }
        let picked = app
            .dialog()
            .file()
            .set_parent(&window)
            .set_can_create_directories(role == Role::ExtractParent)
            .blocking_pick_folder();
        let Some(p) = picked else { return Ok(None) };
        let p = p
            .into_path()
            .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))?;
        Ok(Some(shared.picks.issue(role, p)))
    })
}

/// Native save dialog for the archive a pack creates; `name` is the suggestion.
#[tauri::command]
pub async fn pick_pack_dest(
    app: AppHandle,
    window: WebviewWindow,
    shared: State<'_, Shared>,
    name: String,
) -> AppResult<Option<Picked>> {
    guard(|| {
        let picked = app
            .dialog()
            .file()
            .set_parent(&window)
            .add_filter("CORFS", &["corfs"])
            .set_file_name(name)
            .blocking_save_file();
        let Some(p) = picked else { return Ok(None) };
        let p = p
            .into_path()
            .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))?;
        Ok(Some(shared.picks.issue(Role::PackDest, p)))
    })
}

/// A pack-source token for a folder that was just dropped onto the window (the drop is
/// recorded by the window event in `lib.rs`, not taken from the WebView's word).
#[tauri::command]
pub async fn claim_dropped_folder(
    shared: State<'_, Shared>,
    path: String,
) -> AppResult<Option<Picked>> {
    guard(|| Ok(shared.picks.claim_dropped_folder(&path)))
}

#[tauri::command]
pub async fn start_pack(
    app: AppHandle,
    shared: State<'_, Shared>,
    source: String,
    dest: String,
    options: PackOptions,
) -> AppResult<TaskId> {
    guard(|| {
        let src = shared.picks.get(&source, Role::PackSource)?;
        let dst = shared.picks.get(&dest, Role::PackDest)?;
        jobs::check_pack_dest(&dst)?;
        shared.tasks.start(
            TaskKind::Pack,
            None,
            sink(&app),
            jobs::pack(src, dst, options),
        )
    })
}

#[tauri::command]
pub async fn start_verify(
    app: AppHandle,
    shared: State<'_, Shared>,
    id: ArchiveId,
) -> AppResult<TaskId> {
    guard(|| {
        let a = crate::source::local(&shared.registry.get(id)?.archive)?.clone();
        shared
            .tasks
            .start(TaskKind::Verify, Some(id), sink(&app), jobs::verify(a))
    })
}

/// Extracts `dir` (`""` = everything) into `parent/name`, or into `parent` itself when
/// `name` is empty (which must then be an empty folder).
#[tauri::command]
pub async fn start_extract(
    app: AppHandle,
    shared: State<'_, Shared>,
    id: ArchiveId,
    dir: String,
    parent: String,
    name: String,
) -> AppResult<TaskId> {
    guard(|| {
        let o = shared.registry.get(id)?;
        let a = crate::source::local(&o.archive)?.clone();
        listing::check_path(&dir)?;
        listing::ensure_dir(&o.archive, &dir)?;
        let mut out = shared.picks.get(&parent, Role::ExtractParent)?;
        if !name.is_empty() {
            extracting::check_child_name(&name)?;
            out.push(&name);
        }
        shared.tasks.start(
            TaskKind::Extract,
            Some(id),
            sink(&app),
            jobs::extract(a, dir, out),
        )
    })
}

/// Starts a name search, cancelling the running one (if any).
#[tauri::command]
pub async fn start_search(
    app: AppHandle,
    shared: State<'_, Shared>,
    id: ArchiveId,
    scope: String,
    pattern: String,
) -> AppResult<TaskId> {
    guard(|| {
        let a = crate::source::local(&shared.registry.get(id)?.archive)?.clone();
        shared.tasks.start(
            TaskKind::Search,
            Some(id),
            sink(&app),
            jobs::search(a, scope, pattern),
        )
    })
}

/// False when the task is not running any more.
#[tauri::command]
pub async fn cancel_task(shared: State<'_, Shared>, task: TaskId) -> AppResult<bool> {
    guard(|| Ok(shared.tasks.cancel(task)))
}
