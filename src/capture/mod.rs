#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{CaptureHandle, start};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{CaptureHandle, start};

/// One captured screen frame, tightly packed BGRx (4 bytes per pixel, no row padding).
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}
