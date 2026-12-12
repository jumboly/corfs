//! CORFS viewer, stages 1 and 2a (read-only browsing). The logic lives in plain modules that are
//! tested without a window; this file and `commands` are the thin Tauri glue.

mod commands;
mod error;
mod gdal;
mod listing;
mod natural;
mod preview;
mod protocol;
mod recent;
mod registry;
mod selftest;
mod settings;
mod sorted;
#[cfg(test)]
mod testutil;

use registry::Registry;
use std::path::PathBuf;
use std::sync::Mutex;
use tauri::Manager;

pub struct Shared {
    registry: Registry,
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
        .on_page_load(move |webview, payload| {
            if self_test && payload.event() == tauri::webview::PageLoadEvent::Finished {
                selftest::start(webview, startup.as_deref());
            }
        })
        .invoke_handler(tauri::generate_handler![
            commands::open_archive,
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
            selftest::self_test_report,
        ])
        .run(tauri::generate_context!())
        .expect("error while running the CORFS viewer");
}
