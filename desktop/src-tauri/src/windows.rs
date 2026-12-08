//! Window-independent control shared by the native shell and its tests.
use std::sync::{Arc, Mutex};
use std::collections::VecDeque;

pub trait ImmediateStop: Send + Sync {
    fn stop_now(&self);
}

#[cfg(all(windows, feature = "windows-runtime"))]
impl ImmediateStop for crate::backend::child::StopRequest {
    fn stop_now(&self) { self.stop(); }
}

#[derive(Default)]
pub struct StopControl {
    active: Mutex<Option<Arc<dyn ImmediateStop>>>,
}

impl StopControl {
    pub fn attach(&self, run: Arc<dyn ImmediateStop>) {
        *self.active.lock().unwrap_or_else(|e| e.into_inner()) = Some(run);
    }
    pub fn stop(&self) {
        let run = self.active.lock().unwrap_or_else(|e| e.into_inner()).clone();
        if let Some(run) = run { run.stop_now(); }
    }
}

#[derive(Clone, Copy, Debug, Eq, PartialEq)]
pub enum Surface { Main, Captions, Settings, Tray }

pub fn can_manage_credentials(surface: Surface) -> bool {
    surface == Surface::Settings
}

pub fn allow_navigation(label: &str, scheme: &str, host: Option<&str>, path: &str, query: Option<&str>) -> bool {
    let origin = (scheme == "tauri" && host == Some("localhost"))
        || (matches!(scheme, "http" | "https") && host == Some("tauri.localhost"));
    let page = path == "/" || path == "/index.html";
    let surface = match label {
        "main" => query.is_none(),
        "captions" => query == Some("window=captions"),
        "settings" => query == Some("window=settings"),
        _ => false,
    };
    origin && page && surface
}

#[derive(Default)]
pub struct TextFanout {
    rows: VecDeque<(serde_json::Value, usize)>,
    bytes: usize,
    pub needs_snapshot: bool,
}

impl TextFanout {
    pub fn push(&mut self, event: serde_json::Value) {
        let Ok(encoded) = serde_json::to_vec(&event) else { self.needs_snapshot = true; return; };
        let size = encoded.len();
        while self.rows.len() >= 256 || self.bytes + size > 2 * 1024 * 1024 {
            let Some((_, length)) = self.rows.pop_front() else { self.needs_snapshot = true; return; };
            self.bytes -= length;
            self.needs_snapshot = true;
        }
        self.bytes += size;
        self.rows.push_back((event, size));
    }
    pub fn read(&self, surface: Surface) -> Vec<serde_json::Value> {
        if matches!(surface, Surface::Main | Surface::Captions) {
            self.rows.iter().map(|(row, _)| row.clone()).collect()
        } else { Vec::new() }
    }
    pub fn clear(&mut self) { *self = Self::default(); }
}

pub fn clamp_position(value: i32, size: u32, start: i32, extent: u32) -> i32 {
    let maximum = i64::from(start) + i64::from(extent.saturating_sub(size));
    i64::from(value).clamp(i64::from(start), maximum).clamp(i64::from(i32::MIN), i64::from(i32::MAX)) as i32
}
