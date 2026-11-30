pub mod audio;

#[cfg(windows)]
pub mod capture;
#[cfg(windows)]
pub mod gpu;
#[cfg(windows)]
pub(crate) mod mf;
#[cfg(windows)]
pub mod photo;
#[cfg(windows)]
pub mod player;
pub mod recorder;
#[cfg(windows)]
pub mod reencode;
#[cfg(windows)]
pub mod screenshot;
#[cfg(windows)]
pub mod video;

// Linux backends: GStreamer for codecs and capture, GTK 4 for windows.
#[cfg(target_os = "linux")]
pub(crate) mod gst_util;
#[cfg(target_os = "linux")]
pub mod ui;
#[cfg(target_os = "linux")]
#[path = "linux/capture.rs"]
pub mod capture;
#[cfg(target_os = "linux")]
#[path = "linux/gpu.rs"]
pub mod gpu;
#[cfg(target_os = "linux")]
#[path = "linux/photo.rs"]
pub mod photo;
#[cfg(target_os = "linux")]
#[path = "linux/player.rs"]
pub mod player;
#[cfg(target_os = "linux")]
#[path = "linux/reencode.rs"]
pub mod reencode;
#[cfg(target_os = "linux")]
#[path = "linux/screenshot.rs"]
pub mod screenshot;
#[cfg(target_os = "linux")]
#[path = "linux/video/mod.rs"]
pub mod video;

// Prepares the calling thread for media work (COM in the multithreaded apartment, Media Foundation).
#[cfg(windows)]
pub fn init_thread() -> crate::Result<()> {
    mf::ensure_started()
}

// Prepares the calling thread for media work (GStreamer initialisation).
#[cfg(target_os = "linux")]
pub fn init_thread() -> crate::Result<()> {
    gst_util::init()
}
