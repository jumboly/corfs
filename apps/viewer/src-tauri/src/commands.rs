//! Tauri commands: argument plumbing around the plain modules, nothing more.
//!
//! Every command is `async` so it runs off the main thread (a dialog waits for the
//! user, a save copies a whole file), and every body runs inside `guard`, so a panic
//! becomes an error the UI shows instead of a dead app.

use crate::Shared;
use crate::error::{AppError, AppResult, ErrorKind, guard};
use crate::extracting;
use crate::jobs::{self, PackOptions};
use crate::listing::{self, Cursor, Kind, Page};
use crate::picks::{Picked, Role};
use crate::preview::{self, Preview, TextEncoding};
use crate::recent::{self, Recent};
use crate::registry::{ArchiveId, ArchiveInfo};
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

fn open(
    app: &AppHandle,
    shared: &Shared,
    path: &Path,
    expect: Option<&str>,
) -> AppResult<OpenedArchive> {
    let (id, info) = shared.registry.open(path, expect)?;
    // The list is a convenience: failing to update it must not fail the open.
    if let Ok(dir) = config_dir(app) {
        let _ = recent::add(&dir, &info.path);
    }
    Ok(OpenedArchive { id, info })
}

/// Opens `path`; with `expect` (the fingerprint saved by an earlier run) a file that is
/// no longer the same fails with `Changed` instead (restoring the last session).
#[tauri::command]
pub async fn open_archive(
    app: AppHandle,
    shared: State<'_, Shared>,
    path: String,
    expect: Option<String>,
) -> AppResult<OpenedArchive> {
    guard(|| open(&app, &shared, Path::new(&path), expect.as_deref()))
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
            .add_filter("CORFS", &["corfs"])
            .blocking_pick_file();
        let Some(p) = picked else { return Ok(None) };
        let p = p
            .into_path()
            .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))?;
        open(&app, &shared, &p, None).map(Some)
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
    shared: State<'_, Shared>,
    id: ArchiveId,
    dir: String,
    after: Option<Cursor>,
    limit: usize,
    dirs_only: bool,
) -> AppResult<Page> {
    guard(|| {
        let o = shared.registry.get(id)?;
        listing::list_dir(&o.archive, &dir, after.as_ref(), limit, dirs_only)
    })
}

/// A page of the sorted listing, or `None` when the directory has more than
/// `sorted::SORT_LIMIT` entries (the UI falls back to `list_dir`).
#[tauri::command]
pub async fn list_sorted(
    shared: State<'_, Shared>,
    id: ArchiveId,
    dir: String,
    sort: Sort,
    offset: usize,
    limit: usize,
) -> AppResult<Option<SortedPage>> {
    guard(|| {
        let o = shared.registry.get(id)?;
        sorted::page(&o.snapshots, &o.archive, &dir, sort, offset, limit)
    })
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
    shared: State<'_, Shared>,
    id: ArchiveId,
    dir: String,
    sort: Option<Sort>,
    query: String,
    exact: bool,
    limit: usize,
) -> AppResult<Option<Located>> {
    guard(|| {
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
pub async fn stat(shared: State<'_, Shared>, id: ArchiveId, path: String) -> AppResult<FileInfo> {
    guard(|| {
        let o = shared.registry.get(id)?;
        let s = listing::stat(&o.archive, &path)?;
        let (preview, encoding) = match s.kind {
            Kind::Dir => (None, None),
            Kind::File => {
                // A slice of the mapping: nothing is copied.
                let data = o.archive.get(&s.path)?.unwrap_or_default();
                let head = &data[..data.len().min(preview::TEXT_PREVIEW_BYTES)];
                let (p, e) = preview::classify(&s.path, head);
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
}

/// Native save dialog for file `path`, then a streamed copy. The destination never
/// comes from the WebView, so the UI cannot write anywhere the user did not choose.
/// Returns the destination, or `None` when the user cancels.
#[tauri::command]
pub async fn save_file(
    app: AppHandle,
    window: WebviewWindow,
    shared: State<'_, Shared>,
    id: ArchiveId,
    path: String,
) -> AppResult<Option<String>> {
    guard(|| {
        let o = shared.registry.get(id)?;
        listing::check_path(&path)?;
        let mut src = o
            .archive
            .open_file(&path)?
            .ok_or_else(|| AppError::new(ErrorKind::NotFound, path.clone()))?;
        let name = path.rsplit('/').next().unwrap_or(&path).to_owned();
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
        let copied = std::fs::File::create(&dest).and_then(|mut out| {
            std::io::copy(&mut src, &mut out)?;
            out.sync_all()
        });
        if let Err(e) = copied {
            // Do not leave a truncated copy that looks like the file.
            let _ = std::fs::remove_file(&dest);
            return Err(AppError::new(
                ErrorKind::Io,
                format!("{}: {e}", dest.display()),
            ));
        }
        Ok(Some(dest.display().to_string()))
    })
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
        let a = shared.registry.get(id)?.archive.clone();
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
            jobs::extract(o.archive.clone(), dir, out),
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
        let a = shared.registry.get(id)?.archive.clone();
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
