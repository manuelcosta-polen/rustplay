#![cfg_attr(windows, windows_subsystem = "windows")]

// The Windows interface (Win32 + Direct2D) and the Linux one (GTK 4 + libadwaita) share the
// settings, translations, history and the backend that drives the receiver and the sender.
#[cfg(windows)]
include!("main_windows.rs");

// Shared with Windows; the Linux interface does not use every part of them yet.
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod backend;
#[cfg(target_os = "linux")]
mod i18n;
#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod privacy;
#[cfg(target_os = "linux")]
#[allow(dead_code)]
mod settings;

#[cfg(target_os = "linux")]
fn main() -> std::process::ExitCode {
    linux::main()
}
