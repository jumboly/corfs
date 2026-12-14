fn main() {
    // Declaring the commands makes Tauri generate `allow-<command>` permissions and
    // deny any command not granted in `capabilities/`, so the WebView can call exactly
    // what is listed there.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "open_archive",
            "open_url",
            "remote_stats",
            "pick_archive",
            "close_archive",
            "check_archive",
            "list_dir",
            "list_sorted",
            "locate",
            "stat",
            "save_file",
            "recent_list",
            "startup_path",
            "settings_load",
            "settings_save",
            "pick_folder",
            "pick_pack_dest",
            "claim_dropped_folder",
            "start_pack",
            "start_verify",
            "start_extract",
            "start_search",
            "cancel_task",
            "self_test_report",
            "self_test_pick",
            "self_test_slow_verify",
        ]),
    ))
    .expect("tauri build script failed");
}
