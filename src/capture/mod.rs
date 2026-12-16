#[cfg(target_os = "linux")]
mod linux;
#[cfg(target_os = "linux")]
pub use linux::{CaptureHandle, list_sources, start, start_camera};

#[cfg(windows)]
mod camera_windows;
#[cfg(windows)]
pub use camera_windows::start_camera;
#[cfg(windows)]
mod gpu_encoder;
#[cfg(windows)]
mod priority_windows;
#[cfg(windows)]
pub use priority_windows::raise_priority;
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

use std::sync::Arc;
use std::time::Duration;

use crate::room::Shared;

/// One captured screen frame, tightly packed BGRx (4 bytes per pixel, no row padding).
pub struct Frame {
    pub width: u32,
    pub height: u32,
    pub data: Vec<u8>,
    /// Only for the local preview: the GPU already encoded and sent this frame (Windows).
    pub preview_only: bool,
}

/// H.264 access unit (Annex B) encoded by the GPU, ready for the network.
pub struct EncodedPacket {
    pub data: Vec<u8>,
    pub width: u32,
    pub height: u32,
    /// From handing the frame to the encoder until its packet came out.
    pub encode_time: Duration,
}

/// Lets the capture encode on the GPU itself and hand packets straight on (Windows; Linux ignores it).
#[cfg_attr(not(windows), allow(dead_code))]
pub struct GpuEncode {
    /// Quality and keyframe requests.
    pub shared: Arc<Shared>,
    pub on_packet: Arc<dyn Fn(EncodedPacket) + Send + Sync>,
}

/// True for a keyframe (IDR) access unit that lacks the SPS that viewers need to decode it.
/// Some hardware encoders only put SPS/PPS in the output media type, not in the stream.
#[cfg_attr(not(windows), allow(dead_code))]
fn idr_without_sps(annex_b: &[u8]) -> bool {
    let nal_types: Vec<u8> = annex_b
        .windows(4)
        .filter(|window| window[..3] == [0, 0, 1])
        .map(|window| window[3] & 0x1f)
        .collect();
    nal_types.contains(&5) && !nal_types.contains(&7)
}

#[cfg(test)]
mod tests {
    use super::idr_without_sps;

    #[test]
    fn spots_keyframes_missing_parameter_sets() {
        let sps = [0, 0, 0, 1, 0x67, 0x42];
        let pps = [0, 0, 0, 1, 0x68, 0xce];
        let idr = [0, 0, 1, 0x65, 0x88];
        let delta = [0, 0, 0, 1, 0x41, 0x9a];
        assert!(idr_without_sps(&idr));
        assert!(!idr_without_sps(&[sps.as_slice(), &pps, &idr].concat()));
        assert!(!idr_without_sps(&delta));
    }
}
