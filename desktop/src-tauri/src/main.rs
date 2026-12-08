#![cfg_attr(not(debug_assertions), windows_subsystem = "windows")]

#[cfg(all(windows, feature = "desktop-shell", feature = "windows-runtime"))]
fn main() { matinier_desktop::run(); }

#[cfg(not(all(windows, feature = "desktop-shell", feature = "windows-runtime")))]
fn main() {}
