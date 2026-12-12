//! Tauri commands: argument plumbing around the plain modules, nothing more.
//!
//! Every command is `async` so it runs off the main thread (a dialog waits for the
//! user, a save copies a whole file), and every body runs inside `guard`, so a panic
//! becomes an error the UI shows instead of a dead app.

use crate::Shared;
use crate::error::{AppError, AppResult, ErrorKind, guard};
use crate::listing::{self, Cursor, Kind, Page};
use crate::preview::{self, Preview};
use crate::recent::{self, Recent};
use crate::registry::{ArchiveId, ArchiveInfo};
use serde::Serialize;
use std::path::{Path, PathBuf};
use tauri::{AppHandle, Manager, State, WebviewWindow};
use tauri_plugin_dialog::DialogExt;

#[derive(Serialize)]
pub struct OpenedArchive {
    id: ArchiveId,
    info: ArchiveInfo,
}

fn config_dir(app: &AppHandle) -> AppResult<PathBuf> {
    app.path()
        .app_config_dir()
        .map_err(|e| AppError::new(ErrorKind::Io, e.to_string()))
}

fn open(app: &AppHandle, shared: &Shared, path: &Path) -> AppResult<OpenedArchive> {
    let (id, info) = shared.registry.open(path)?;
    // The list is a convenience: failing to update it must not fail the open.
    if let Ok(dir) = config_dir(app) {
        let _ = recent::add(&dir, &info.path);
    }
    Ok(OpenedArchive { id, info })
}

#[tauri::command]
pub async fn open_archive(
    app: AppHandle,
    shared: State<'_, Shared>,
    path: String,
) -> AppResult<OpenedArchive> {
    guard(|| open(&app, &shared, Path::new(&path)))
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
        open(&app, &shared, &p).map(Some)
    })
}

#[tauri::command]
pub async fn close_archive(shared: State<'_, Shared>, id: ArchiveId) -> AppResult<()> {
    guard(|| {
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

#[derive(Serialize)]
pub struct FileInfo {
    kind: Kind,
    len: Option<u64>,
    /// Only for files.
    preview: Option<Preview>,
}

#[tauri::command]
pub async fn stat(shared: State<'_, Shared>, id: ArchiveId, path: String) -> AppResult<FileInfo> {
    guard(|| {
        let o = shared.registry.get(id)?;
        let s = listing::stat(&o.archive, &path)?;
        let preview = match s.kind {
            Kind::Dir => None,
            Kind::File => {
                let data = o.archive.get(&path)?.unwrap_or_default();
                let head = &data[..data.len().min(preview::TEXT_PREVIEW_BYTES)];
                Some(preview::classify(&path, head))
            }
        };
        Ok(FileInfo {
            kind: s.kind,
            len: s.len,
            preview,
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
