fn main() {
    // Declaring the commands makes Tauri generate `allow-<command>` permissions and
    // deny any command not granted in `capabilities/`, so the WebView can call exactly
    // what is listed there.
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&[
            "open_archive",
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
            "self_test_report",
        ]),
    ))
    .expect("tauri build script failed");
}
