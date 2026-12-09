use std::sync::{Arc, Mutex};
use std::sync::atomic::{AtomicBool, Ordering};
use std::time::{Duration, Instant};
use serde::{Deserialize, Serialize};
use tauri::{Manager, State, WebviewWindow};
use crate::audio::wasapi::NativeCapture;
use crate::backend::child::{Host, HistoryRequest, RunState, StopRequest};
use crate::backend::protocol::{Connect, Control, Intent};
use crate::backend::history::HistoryState;
use crate::credentials::{Change, CredentialStatus, WindowsNativeInput};
use crate::windows::{StopControl, Surface, TextFanout};

pub struct ShellState {
    pub host: Mutex<Host>,
    pub stop: StopControl,
    pub run: Mutex<Option<StopRequest>>,
    pub endpoint: Arc<Mutex<String>>,
    endpoint_refresh: Arc<AtomicBool>,
    endpoint_checked: Mutex<Option<std::time::Instant>>,
    verifying: AtomicBool,
    verification_at: Mutex<Option<u64>>,
    verification_config: Mutex<Option<PublicConfig>>,
    quitting: AtomicBool,
    pub text: Mutex<TextFanout>,
    pub history: Mutex<Option<HistoryRequest>>,
    pub display: Mutex<(String, String)>,
}

impl Default for ShellState {
    fn default() -> Self {
        Self { host: Mutex::new(Host::new()), stop: StopControl::default(), run: Mutex::new(None), endpoint: Arc::new(Mutex::new("正在查询默认播放设备".into())), endpoint_refresh: Arc::new(AtomicBool::new(false)), endpoint_checked: Mutex::new(None), verifying: AtomicBool::new(false), verification_at: Mutex::new(None), verification_config: Mutex::new(None), quitting: AtomicBool::new(false), text: Mutex::new(TextFanout::default()), history: Mutex::new(None), display: Mutex::new(("medium".into(), "translucent".into())) }
    }
}

#[derive(Clone, Deserialize, Serialize)]
#[serde(deny_unknown_fields)]
pub struct PublicConfig { workspace: String, region: String, source: String, target: Option<String> }

#[derive(Serialize)]
pub struct Poll { state: &'static str, endpoint: String, epoch: Option<String>, can_start: bool, events: Vec<serde_json::Value>, font_size: String, background: String, verification: Option<&'static str>, verification_at: Option<u64>, verified_config: Option<PublicConfig>, listening_error: Option<&'static str>, needs_snapshot: bool, is_verify: bool, translation_degraded: bool }

fn allowed(window: &WebviewWindow, labels: &[&str]) -> Result<(), &'static str> {
    if labels.contains(&window.label()) { Ok(()) } else { Err("request_denied") }
}

fn lock<T>(mutex: &Mutex<T>) -> std::sync::MutexGuard<'_, T> {
    mutex.lock().unwrap_or_else(|error| error.into_inner())
}

pub fn request_exit(app: &tauri::AppHandle) {
    if app.state::<ShellState>().quitting.swap(true, Ordering::AcqRel) {
        return;
    }
    let app = app.clone();
    tauri::async_runtime::spawn_blocking(move || {
        let state = app.state::<ShellState>();
        let run = lock(&state.run).clone();
        if let Some(run) = run.filter(|run| !run.release_confirmed()) {
            run.stop();
            // Allow the normal audio drain and final captions to finish first.
            let deadline = Instant::now() + Duration::from_secs(23);
            while !run.release_confirmed() && Instant::now() < deadline {
                std::thread::sleep(Duration::from_millis(20));
            }
            if !run.release_confirmed() {
                run.cancel();
                let deadline = Instant::now() + Duration::from_secs(2);
                while !run.release_confirmed() && Instant::now() < deadline {
                    std::thread::sleep(Duration::from_millis(20));
                }
            }
        }
        // The read-only Sidecar has its own bounded cleanup. Job handles
        // terminate any remaining children when the desktop process exits.
        let deadline = Instant::now() + Duration::from_secs(4);
        while lock(&state.history).as_ref().is_some_and(|request| {
            matches!(request.state(), HistoryState::Pending | HistoryState::CleanupBlocked)
        }) && Instant::now() < deadline {
            std::thread::sleep(Duration::from_millis(20));
        }
        app.exit(0);
    });
}

#[tauri::command]
pub fn desktop_stop(window: WebviewWindow, state: State<'_, ShellState>) -> Result<&'static str, &'static str> {
    allowed(&window, &["main", "captions", "settings"])?;
    state.stop.stop();
    Ok("正在停止")
}

#[tauri::command]
pub fn desktop_poll(window: WebviewWindow, state: State<'_, ShellState>) -> Result<Poll, &'static str> {
    allowed(&window, &["main", "captions", "settings"])?;
    let display = lock(&state.display).clone();
    let guard = lock(&state.run);
    let Some(run) = guard.as_ref() else {
        refresh_endpoint_if_due(&state);
        return Ok(Poll { state: "stopped", endpoint: lock(&state.endpoint).clone(), epoch: None, can_start: true, events: vec![], font_size: display.0, background: display.1, verification: None, verification_at: None, verified_config: None, listening_error: None, needs_snapshot: false, is_verify: false, translation_degraded: false });
    };
    let run_state = run.state();
    let status = match run_state {
        RunState::Preparing => "preparing", RunState::Listening(_) => "listening",
        RunState::Stopping | RunState::Finalizing => "stopping", RunState::DeviceChanged => "device_changed",
        RunState::Completed(_) | RunState::Cancelled => "stopped", _ => "error",
    };
    if run.release_confirmed() { refresh_endpoint_if_due(&state); }
    let mut events = lock(&state.text);
    while let Some(item) = run.next_text() {
        if item.kind == "caption_event" {
            if let Ok(envelope) = serde_json::from_slice::<serde_json::Value>(&item.wire) {
                if let Some(data) = envelope.get("data") {
                    events.push(data.clone());
                }
            }
        }
    }
    let surface = match window.label() { "main" => Surface::Main, "captions" => Surface::Captions, _ => Surface::Settings };
    let is_verify = state.verifying.load(Ordering::Acquire);
    let verification = if is_verify {
        Some(crate::backend::child::verification_status(run_state))
    } else { None };
    let verified_config = if window.label() == "main" && matches!(verification, Some("source_ready" | "source_and_translation_ready")) {
        lock(&state.verification_config).clone()
    } else { None };
    let listening_error = if is_verify { None } else { crate::backend::child::listening_error(run_state) };
    let mut verification_at = lock(&state.verification_at);
    if verification.is_some_and(|value| value != "pending") && verification_at.is_none() {
        *verification_at = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH).ok().map(|value| value.as_millis().min(u128::from(u64::MAX)) as u64);
    }
    use crate::backend::protocol::Translation::Degraded;
    let translation_degraded = !is_verify && matches!(run_state, RunState::Listening(Degraded) | RunState::Completed(Degraded));
    Ok(Poll { state: status, endpoint: run.endpoint_label().unwrap_or_else(|| lock(&state.endpoint).clone()), epoch: Some(run.epoch_hex()), can_start: run.release_confirmed(), events: events.read(surface), font_size: display.0, background: display.1, verification, verification_at: *verification_at, verified_config, listening_error, needs_snapshot: run.snapshot_required() || events.needs_snapshot, is_verify, translation_degraded })
}

#[tauri::command]
pub fn history_complete(window: WebviewWindow, state: State<'_, ShellState>, epoch: String) -> Result<(), &'static str> {
    allowed(&window, &["main", "captions"])?;
    let guard = lock(&state.run);
    let run = guard.as_ref().ok_or("history_unavailable")?;
    if epoch != run.epoch_hex() || !run.release_confirmed() { return Err("history_invalid"); }
    run.clear_snapshot_required();
    lock(&state.text).needs_snapshot = false;
    Ok(())
}

#[tauri::command]
pub fn set_display(window: WebviewWindow, state: State<'_, ShellState>, font_size: String, background: String) -> Result<(), &'static str> {
    allowed(&window, &["main"])?;
    if !["small","medium","large"].contains(&font_size.as_str()) || !["translucent","transparent"].contains(&background.as_str()) { return Err("invalid_display"); }
    *lock(&state.display) = (font_size, background);
    Ok(())
}

fn config(value: &PublicConfig, intent: Intent) -> Result<Connect, &'static str> {
    Connect::new(intent, &value.workspace, &value.region, &value.source, value.target.as_deref()).map_err(|_| "invalid_configuration")
}

fn start(window: &WebviewWindow, state: &ShellState, value: PublicConfig, intent: Intent) -> Result<&'static str, &'static str> {
    let config = config(&value, intent)?;
    let epoch = unsafe { windows::Win32::System::Com::CoCreateGuid() }.map_err(|_| "start_failed")?.to_u128().to_be_bytes();
    let sidecar = window.app_handle().path().resource_dir().map_err(|_| "sidecar_unavailable")?.join("sidecar");
    let mut current_run = lock(&state.run);
    if state.quitting.load(Ordering::Acquire) { return Err("shutting_down"); }
    let run = lock(&state.host).start(&sidecar, epoch, config).map_err(|_| "start_failed")?;
    state.verifying.store(intent == Intent::Verify, Ordering::Release);
    *lock(&state.verification_config) = (intent == Intent::Verify).then_some(value);
    *lock(&state.verification_at) = None;
    if intent == Intent::Start { lock(&state.text).clear(); }
    state.stop.attach(Arc::new(run.clone()));
    *current_run = Some(run);
    Ok(if intent == Intent::Verify { "正在验证连接" } else { "正在准备监听" })
}

#[tauri::command]
pub fn desktop_start(window: WebviewWindow, state: State<'_, ShellState>, config: PublicConfig) -> Result<&'static str, &'static str> {
    allowed(&window, &["main"])?;
    start(&window, &state, config, Intent::Start)
}

#[tauri::command]
pub fn credential_verify(window: WebviewWindow, state: State<'_, ShellState>, config: PublicConfig) -> Result<&'static str, &'static str> {
    allowed(&window, &["settings"])?;
    start(&window, &state, config, Intent::Verify)
}

#[tauri::command]
pub fn credential_status(window: WebviewWindow, state: State<'_, ShellState>) -> Result<&'static str, &'static str> {
    allowed(&window, &["settings"])?;
    Ok(match lock(&state.host).credential_status().map_err(|_| "credential_status_failed")? {
        CredentialStatus::Unknown => "unknown", CredentialStatus::ConfiguredLastKnown => "configured",
        CredentialStatus::Missing => "missing", CredentialStatus::Error => "error",
    })
}

fn credential_edit(window: WebviewWindow, state: State<'_, ShellState>, replace: bool) -> Result<&'static str, &'static str> {
    allowed(&window, &["settings"])?;
    let hwnd = window.hwnd().map_err(|_| "credential_input_unavailable")?;
    let mut input = WindowsNativeInput::new(windows::Win32::Foundation::HWND(hwnd.0 as _));
    let result = if replace { lock(&state.host).replace_key(&mut input) } else { lock(&state.host).setup_key(&mut input) };
    result.map(change_message).map_err(|error| error.code())
}

fn change_message(change: Change) -> &'static str {
    match change {
        Change::Saved => "密钥已保存", Change::Cancelled => "已取消", Change::Deleted => "密钥已删除",
        Change::AlreadyMissing => "没有已保存的密钥",
    }
}

#[tauri::command]
pub fn credential_setup(window: WebviewWindow, state: State<'_, ShellState>) -> Result<&'static str, &'static str> { credential_edit(window, state, false) }
#[tauri::command]
pub fn credential_replace(window: WebviewWindow, state: State<'_, ShellState>) -> Result<&'static str, &'static str> { credential_edit(window, state, true) }
#[tauri::command]
pub fn credential_delete(window: WebviewWindow, state: State<'_, ShellState>) -> Result<&'static str, &'static str> {
    allowed(&window, &["settings"])?;
    lock(&state.host).delete_key().map(change_message).map_err(|error| error.code())
}

#[tauri::command]
pub fn open_captions(window: WebviewWindow) -> Result<&'static str, &'static str> {
    allowed(&window, &["main"])?;
    let captions = window.app_handle().get_webview_window("captions").ok_or("window_unavailable")?;
    if matches!(captions.is_visible(), Ok(false)) {
        if let (Ok(Some(monitor)), Some(config)) = (
            window.current_monitor(),
            window.app_handle().config().app.windows.iter().find(|config| config.label == "captions"),
        ) {
            let area = monitor.work_area();
            let scale = monitor.scale_factor();
            let margin = (22.0 * scale).round() as u32;
            let width = ((config.width * scale).round() as u32).min(area.size.width);
            let height = ((config.height * scale).round() as u32).min(area.size.height);
            let x = area.position.x.saturating_add((area.size.width.saturating_sub(width) / 2) as i32);
            let y = area.position.y.saturating_add(area.size.height.saturating_sub(height).saturating_sub(margin) as i32);
            let _ = captions.set_position(tauri::PhysicalPosition::new(x, y));
            let _ = captions.set_size(tauri::PhysicalSize::new(width, height));
        }
    }
    captions.show().map_err(|_| "window_unavailable")?;
    Ok("字幕窗已打开")
}
#[tauri::command]
pub fn open_settings(window: WebviewWindow) -> Result<&'static str, &'static str> {
    allowed(&window, &["main"])?;
    window.app_handle().get_webview_window("settings").ok_or("window_unavailable")?.show().map_err(|_| "window_unavailable")?;
    Ok("设置已打开")
}

#[tauri::command]
pub fn history_request(window: WebviewWindow, state: State<'_, ShellState>, epoch: String,
    generation: u64, cursor: String, reference: Option<String>, offset: Option<u64>) -> Result<&'static str, &'static str> {
    allowed(&window, &["main", "captions"])?;
    if epoch.len() != 32 || !epoch.bytes().all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase()) { return Err("history_invalid"); }
    let mut raw = [0u8; 16];
    for (index, slot) in raw.iter_mut().enumerate() {
        *slot = u8::from_str_radix(&epoch[index*2..index*2+2], 16).map_err(|_| "history_invalid")?;
    }
    let request = match (reference, offset) {
        (None, None) if cursor.len() <= 256 => Control::Snapshot { generation, cursor },
        (Some(reference), Some(offset)) if cursor.is_empty() && reference.len() <= 256 => Control::TextChunk { generation, reference, offset },
        _ => return Err("history_invalid"),
    };
    let mut pending = lock(&state.history);
    if state.quitting.load(Ordering::Acquire) { return Err("shutting_down"); }
    if pending.as_ref().is_some_and(|request| !matches!(request.state(), HistoryState::Consumed)) { return Err("history_busy"); }
    let root = window.app_handle().path().resource_dir().map_err(|_| "sidecar_unavailable")?.join("sidecar");
    *pending = Some(lock(&state.host).recover_text(&root, raw, request).map_err(|_| "history_unavailable")?);
    Ok("正在读取字幕")
}

#[derive(Serialize)]
pub struct HistoryPoll { state: &'static str, data: Option<serde_json::Value> }

#[tauri::command]
pub fn history_poll(window: WebviewWindow, state: State<'_, ShellState>) -> Result<HistoryPoll, &'static str> {
    allowed(&window, &["main", "captions"])?;
    let pending = lock(&state.history);
    let Some(request) = pending.as_ref() else { return Ok(HistoryPoll { state: "idle", data: None }); };
    let result = match request.state() {
        HistoryState::Pending => HistoryPoll { state: "pending", data: None },
        HistoryState::CleanupBlocked => HistoryPoll { state: "blocked", data: None },
        HistoryState::Failed => { request.clear_failure(); HistoryPoll { state: "failed", data: None } },
        HistoryState::Available => {
            let data = request.take().and_then(|item| serde_json::from_slice::<serde_json::Value>(&item.wire).ok());
            HistoryPoll { state: if data.is_some() { "available" } else { "failed" }, data }
        },
        HistoryState::Consumed => HistoryPoll { state: "idle", data: None },
    };
    Ok(result)
}

pub fn initialize_endpoint(state: &ShellState) {
    refresh_endpoint_if_due(state);
}

fn refresh_endpoint_if_due(state: &ShellState) {
    let mut checked = lock(&state.endpoint_checked);
    if checked.is_some_and(|time| time.elapsed() < std::time::Duration::from_secs(3)) || state.endpoint_refresh.swap(true, Ordering::AcqRel) { return; }
    *checked = Some(std::time::Instant::now());
    let endpoint = Arc::clone(&state.endpoint);
    let busy = Arc::clone(&state.endpoint_refresh);
    std::thread::spawn(move || {
        *lock(&endpoint) = NativeCapture::default_endpoint_label().unwrap_or_else(|_| "无可用默认播放设备".into());
        busy.store(false, Ordering::Release);
    });
}
