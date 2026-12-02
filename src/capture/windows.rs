//! Screen capture on Windows through Windows Graphics Capture, with the system picker.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame as CapturedFrame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::graphics_capture_picker::GraphicsCapturePicker;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, MinimumUpdateIntervalSettings,
    SecondaryWindowSettings, Settings,
};

use super::Frame;

const BYTES_PER_PIXEL: usize = 4;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Stops the capture when dropped.
pub struct CaptureHandle {
    stop: Arc<AtomicBool>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        // Not joined on purpose: the thread may still be showing the picker.
        self.stop.store(true, Ordering::Relaxed);
    }
}

/// Opens the system screen picker and streams frames until the handle is dropped.
/// Frames are dropped (not queued) when the consumer is busy, to keep latency low.
pub fn start(
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
) -> CaptureHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let flags = Flags {
        frames,
        recycled,
        stop: stop.clone(),
    };
    thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            if let Err(error) = run(flags) {
                on_error(error);
            }
        })
        .expect("failed to spawn capture thread");
    CaptureHandle { stop }
}

fn run(flags: Flags) -> Result<(), String> {
    let picked = GraphicsCapturePicker::pick_item()
        .map_err(|error| format!("Screen picker failed: {error}"))?
        .ok_or("Screen selection was cancelled")?;
    let settings = Settings::new(
        picked,
        CursorCaptureSettings::WithCursor,
        border_setting(),
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    );
    // Blocks this thread until the capture is stopped or the captured window closes.
    Handler::start(settings).map_err(|error| format!("Screen capture failed: {error}"))
}

/// Hides the yellow capture border where Windows allows it (Windows 11); older builds always draw it.
fn border_setting() -> DrawBorderSettings {
    if GraphicsCaptureApi::is_border_settings_supported().unwrap_or(false) {
        DrawBorderSettings::WithoutBorder
    } else {
        DrawBorderSettings::Default
    }
}

struct Flags {
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    stop: Arc<AtomicBool>,
}

struct Handler {
    flags: Flags,
    spare: Option<Vec<u8>>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Flags;
    type Error = BoxError;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            flags: context.flags,
            spare: None,
        })
    }

    fn on_frame_arrived(
        &mut self,
        frame: &mut CapturedFrame,
        capture_control: InternalCaptureControl,
    ) -> Result<(), Self::Error> {
        if self.flags.stop.load(Ordering::Relaxed) {
            capture_control.stop();
            return Ok(());
        }

        let mut buffer = frame.buffer()?;
        let width = buffer.width() as usize;
        let height = buffer.height() as usize;
        let row_pitch = buffer.row_pitch() as usize;
        let row_bytes = width * BYTES_PER_PIXEL;

        let mut packed = self
            .spare
            .take()
            .or_else(|| self.flags.recycled.try_recv().ok())
            .unwrap_or_default();
        packed.clear();
        packed.reserve(row_bytes * height);
        for row in buffer.as_raw_buffer().chunks(row_pitch).take(height) {
            packed.extend_from_slice(&row[..row_bytes]);
        }

        let frame = Frame {
            width: width as u32,
            height: height as u32,
            data: packed,
        };
        match self.flags.frames.try_send(frame) {
            Ok(()) => {}
            Err(TrySendError::Full(frame)) => self.spare = Some(frame.data), // encoder busy: drop frame, keep buffer
            Err(TrySendError::Disconnected(_)) => capture_control.stop(),
        }
        Ok(())
    }
}
