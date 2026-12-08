fn main() {
    #[cfg(all(windows, feature = "desktop-shell"))]
    tauri_build::try_build(tauri_build::Attributes::new().app_manifest(
        tauri_build::AppManifest::new().commands(&["desktop_start", "desktop_stop", "desktop_poll",
            "credential_setup", "credential_replace", "credential_delete", "credential_status",
            "credential_verify", "open_captions", "open_settings", "history_request", "history_poll", "history_complete", "set_display"]),
    )).expect("desktop_build_failed");
}
