//! CORFS viewer, stages 1, 2a (browsing), 2b (pack / verify / extract and search as
//! background tasks) and 3a (archives opened by URL). The logic lives in plain modules that are tested without a window;
//! this file and `commands` are the thin Tauri glue.

mod commands;
mod error;
mod extracting;
mod gdal;
mod jobs;
mod listing;
mod natural;
mod picks;
mod preview;
mod protocol;
mod rangeserver;
mod recent;
mod registry;
mod remote;
mod search;
mod selftest;
mod settings;
mod sorted;
mod source;
mod tasks;
#[cfg(test)]
mod testutil;

use registry::Registry;
use std::path::PathBuf;
use std::sync::Mutex;
use std::time::Duration;
use tauri::Manager;

/// How long quitting waits for running tasks to stop and clean up (a pack removes its
/// temporary files, an extract the folder it created). Cancellation is checked at every
/// entry and MiB, so this is only reached when the disk itself hangs.
const EXIT_WAIT: Duration = Duration::from_secs(10);

pub struct Shared {
    registry: Registry,
    tasks: tasks::Tasks,
    picks: picks::Picks,
    /// The archive named on the command line, handed to the UI once.
    startup: Mutex<Option<String>>,
}

/// First argument that is not a flag (macOS may add `-psn_…` when launched from
/// Finder), made absolute so it does not depend on the working directory later.
fn startup_path() -> Option<String> {
    let arg = std::env::args().skip(1).find(|a| !a.starts_with('-'))?;
    let p = std::path::absolute(PathBuf::from(arg)).ok()?;
    Some(p.display().to_string())
}

pub fn run() {
    let startup = startup_path();
    let self_test = selftest::requested();
    tauri::Builder::default()
        .plugin(tauri_plugin_dialog::init())
        .manage(Shared {
            registry: Registry::default(),
            tasks: tasks::Tasks::default(),
            picks: picks::Picks::default(),
            startup: Mutex::new(startup.clone()),
        })
        .register_asynchronous_uri_scheme_protocol(protocol::SCHEME, move |ctx, req, responder| {
            let app = ctx.app_handle().clone();
            // Off the main thread: a response copies up to `MAX_BODY` bytes.
            tauri::async_runtime::spawn_blocking(move || {
                let shared = app.state::<Shared>();
                let res = std::panic::catch_unwind(std::panic::AssertUnwindSafe(|| {
                    protocol::handle(&shared.registry, &req)
                }))
                .unwrap_or_else(|_| {
                    let mut r = tauri::http::Response::new(b"internal error".to_vec());
                    *r.status_mut() = tauri::http::StatusCode::INTERNAL_SERVER_ERROR;
                    r
                });
                if self_test {
                    selftest::log_request(&req, &res);
                }
                responder.respond(res);
            });
        })
        // Dropped paths are recorded here, on the Rust side, so that a dropped folder can
        // become a pack source without the WebView naming an arbitrary path.
        .on_window_event(|window, event| {
            if let tauri::WindowEvent::DragDrop(tauri::DragDropEvent::Drop { paths, .. }) = event {
                window.state::<Shared>().picks.note_dropped(paths.clone());
            }
        })
        .on_page_load(move |webview, payload| {
            if self_test && payload.event() == tauri::webview::PageLoadEvent::Finished {
                selftest::start(webview, startup.as_deref());
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::open_archive,
            commands::open_url,
            commands::remote_stats,
            commands::pick_archive,
            commands::close_archive,
            commands::check_archive,
            commands::list_dir,
            commands::list_sorted,
            commands::locate,
            commands::stat,
            commands::save_file,
            commands::recent_list,
            commands::startup_path,
            commands::settings_load,
            commands::settings_save,
            commands::pick_folder,
            commands::pick_pack_dest,
            commands::claim_dropped_folder,
            commands::start_pack,
            commands::start_verify,
            commands::start_extract,
            commands::start_search,
            commands::cancel_task,
            selftest::self_test_report,
            selftest::self_test_pick,
            selftest::self_test_slow_verify,
        ])
        .build(tauri::generate_context!())
        .expect("error while building the CORFS viewer")
        .run(|app, event| {
            // Quitting (or closing the only window) with a task running: cancel it and
            // wait, so that nothing half-written stays behind.
            if let tauri::RunEvent::Exit = event {
                app.state::<Shared>().tasks.shutdown(EXIT_WAIT);
            }
        });
}
