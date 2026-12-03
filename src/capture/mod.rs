#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{CaptureHandle, list_sources, start};

#[cfg(windows)]
mod windows;
#[cfg(windows)]
pub use windows::{CaptureHandle, list_sources, start};

/// A screen or window picked from the app's own list (Windows). Linux picks through the
/// system portal instead, which never says which app was chosen.
pub struct Source {
    pub label: String,
    /// The app whose sound goes along with a shared window; None for a whole screen.
    pub process_id: Option<u32>,
    #[cfg(windows)]
    target: windows::Target,
}

/// One captured screen frame, tightly packed BGRx (4 bytes per pixel, no row padding).
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
}
