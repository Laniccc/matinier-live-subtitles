//! Shared numeric limits and protocol identifiers frozen for the desktop work.

pub mod contract;
pub mod credentials;
pub mod audio;
pub mod backend;
pub mod windows;

#[cfg(all(windows, feature = "desktop-shell", feature = "windows-runtime"))]
mod commands;

#[cfg(all(windows, feature = "desktop-shell", feature = "windows-runtime"))]
pub fn run() {
    use tauri::{Manager, menu::{Menu, MenuItem}, tray::TrayIconBuilder};
    use ::windows::Win32::Foundation::{CloseHandle, GetLastError, HANDLE, ERROR_ALREADY_EXISTS, WAIT_OBJECT_0};
    use ::windows::Win32::System::Threading::{CreateEventW, CreateMutexW, INFINITE, SetEvent, WaitForSingleObject};
    use ::windows::core::w;
    use std::sync::{Arc, Mutex, atomic::{AtomicBool, Ordering}};

    fn show_main(app: &tauri::AppHandle) {
        let window = app.get_webview_window("main").or_else(|| {
            let config = app.config().app.windows.iter().find(|window| window.label == "main")?;
            tauri::WebviewWindowBuilder::from_config(app, config).ok()?.build().ok()
        });
        if let Some(window) = window {
            let _ = window.show();
            let _ = window.unminimize();
            let _ = window.set_focus();
        }
    }

    let Ok(activate) = (unsafe { CreateEventW(None, false, false, w!("Local\\MatinierDesktopActivate")) }) else { return; };
    let instance = match unsafe { CreateMutexW(None, false, w!("Local\\MatinierDesktopInstance")) } {
        Ok(handle) => handle,
        Err(_) => {
            let _ = unsafe { CloseHandle(activate) };
            return;
        }
    };
    if unsafe { GetLastError() } == ERROR_ALREADY_EXISTS {
        let _ = unsafe { SetEvent(activate) };
        let _ = unsafe { CloseHandle(activate) };
        let _ = unsafe { CloseHandle(instance) };
        return;
    }
    // The main thread owns the handle until the activation watcher has stopped.
    let activation_handle = activate.0 as usize;
    let shutdown = Arc::new(AtomicBool::new(false));
    let watcher_shutdown = Arc::clone(&shutdown);
    let watcher = Arc::new(Mutex::new(None));
    let setup_watcher = Arc::clone(&watcher);
    tauri::Builder::default()
        .plugin(tauri::plugin::Builder::<tauri::Wry, ()>::new("local-navigation").on_navigation(|webview, url| {
            crate::windows::allow_navigation(webview.label(), url.scheme(), url.host_str(), url.path(), url.query())
        }).build())
        .manage(commands::ShellState::default())
        .invoke_handler(tauri::generate_handler![commands::desktop_start, commands::desktop_stop,
            commands::desktop_poll, commands::credential_setup, commands::credential_replace,
            commands::credential_delete, commands::credential_status, commands::credential_verify,
            commands::open_captions, commands::open_settings, commands::history_request, commands::history_poll, commands::history_complete, commands::set_display])
        .setup(move |app| {
            commands::initialize_endpoint(&app.state::<commands::ShellState>());
            let open = MenuItem::with_id(app, "open", "打开主窗口", true, None::<&str>)?;
            let stop = MenuItem::with_id(app, "stop", "停止监听", true, None::<&str>)?;
            let quit = MenuItem::with_id(app, "quit", "退出 Matinier", true, None::<&str>)?;
            let menu = Menu::with_items(app, &[&open, &stop, &quit])?;
            let image = tauri::image::Image::new_owned([99, 193, 158, 255].repeat(16 * 16), 16, 16);
            TrayIconBuilder::new().menu(&menu).icon(image).tooltip("Matinier")
                .on_menu_event(move |app, event| {
                    match event.id().as_ref() {
                        "open" => show_main(app),
                        "stop" => app.state::<commands::ShellState>().stop.stop(),
                        "quit" => {
                            let _ = quit.set_text("正在退出…");
                            let _ = quit.set_enabled(false);
                            commands::request_exit(app);
                        }
                        _ => {}
                    }
                }).build(app)?;
            let app = app.handle().clone();
            let worker = std::thread::Builder::new().name("matinier-activate".into()).spawn(move || {
                let event = HANDLE(activation_handle as _);
                while unsafe { WaitForSingleObject(event, INFINITE) } == WAIT_OBJECT_0 {
                    if watcher_shutdown.load(Ordering::Acquire) { break; }
                    let ui = app.clone();
                    if app.run_on_main_thread(move || show_main(&ui)).is_err() { break; }
                }
            })?;
            *setup_watcher.lock().unwrap_or_else(|error| error.into_inner()) = Some(worker);
            Ok(())
        })
        .on_window_event(|window, event| {
            if window.label() == "captions" && matches!(event, tauri::WindowEvent::Moved(_) | tauri::WindowEvent::Resized(_) | tauri::WindowEvent::ScaleFactorChanged { .. }) {
                if let (Ok(Some(monitor)), Ok(position), Ok(size)) = (window.current_monitor(), window.outer_position(), window.outer_size()) {
                    let origin = monitor.position();
                    let bounds = monitor.size();
                    let x = crate::windows::clamp_position(position.x, size.width, origin.x, bounds.width);
                    let y = crate::windows::clamp_position(position.y, size.height, origin.y, bounds.height);
                    if x != position.x || y != position.y {
                        let _ = window.set_position(tauri::PhysicalPosition::new(x, y));
                    }
                }
            }
        })
        .build(tauri::generate_context!())
        .expect("desktop_shell_failed")
        .run(|app, event| {
            if let tauri::RunEvent::WindowEvent { label, event: tauri::WindowEvent::CloseRequested { api, .. }, .. } = event {
                app.state::<commands::ShellState>().stop.stop();
                if let Some(window) = app.get_webview_window(&label) {
                    api.prevent_close();
                    let _ = window.hide();
                }
            }
        });
    shutdown.store(true, Ordering::Release);
    let _ = unsafe { SetEvent(activate) };
    if let Some(worker) = watcher.lock().unwrap_or_else(|error| error.into_inner()).take() {
        let _ = worker.join();
    }
    let _ = unsafe { CloseHandle(activate) };
    let _ = unsafe { CloseHandle(instance) };
}
