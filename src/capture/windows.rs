//! Screen capture on Windows through Windows Graphics Capture, of a screen or window from our own list.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;
use std::time::{Duration, Instant};

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame as CapturedFrame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::gpu_encoder::Encoder;
use super::{Frame, GpuEncode, Source};
use crate::sender::target_size;

const BYTES_PER_PIXEL: usize = 4;
/// How often a frame is copied to the CPU for the local preview while the GPU encodes.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Stops the capture when dropped.
pub struct CaptureHandle {
    pub(super) stop: Arc<AtomicBool>,
}

impl Drop for CaptureHandle {
    fn drop(&mut self) {
        self.stop.store(true, Ordering::Relaxed);
    }
}

#[derive(Clone, Copy)]
pub(super) enum Target {
    Monitor(Monitor),
    Window(Window),
}

/// Every screen, then every app window, as the user can pick them. Our own window is left out.
pub fn list_sources() -> Option<Vec<Source>> {
    let monitors = Monitor::enumerate().unwrap_or_default().into_iter().enumerate().map(|(index, monitor)| {
        let name = monitor.name().unwrap_or_default();
        let size = format!("{}x{}", monitor.width().unwrap_or(0), monitor.height().unwrap_or(0));
        Source {
            label: format!("Screen {}: {name} ({size})", index + 1),
            process_id: None,
            target: Target::Monitor(monitor),
        }
    });
    let our_process = std::process::id();
    let windows = Window::enumerate().unwrap_or_default().into_iter().filter_map(|window| {
        let process_id = window.process_id().ok().filter(|&id| id != our_process)?;
        let title = window.title().ok().filter(|title| !title.trim().is_empty())?;
        Some(Source {
            label: title,
            process_id: Some(process_id),
            target: Target::Window(window),
        })
    });
    Some(monitors.chain(windows).collect())
}

/// Streams frames of the picked source until the handle is dropped. Windows always passes one.
/// Frames are dropped (not queued) when the consumer is busy, to keep latency low.
pub fn start(
    source: Option<Source>,
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
    gpu: GpuEncode,
) -> CaptureHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let flags = Flags {
        frames,
        recycled,
        stop: stop.clone(),
        gpu,
    };
    thread::Builder::new()
        .name("capture".into())
        .spawn(move || {
            let Some(source) = source else { return on_error("Nothing picked to share".into()) };
            if let Err(error) = run(source.target, flags) {
                on_error(error);
            }
        })
        .expect("failed to spawn capture thread");
    CaptureHandle { stop }
}

/// Blocks this thread until the capture is stopped or the captured window closes.
fn run(target: Target, flags: Flags) -> Result<(), String> {
    let result = match target {
        Target::Monitor(monitor) => Handler::start(settings(monitor, flags)),
        Target::Window(window) => Handler::start(settings(window, flags)),
    };
    result.map_err(|error| format!("Screen capture failed: {error}"))
}

fn settings<T: TryInto<GraphicsCaptureItemType>>(item: T, flags: Flags) -> Settings<Flags, T> {
    Settings::new(
        item,
        CursorCaptureSettings::WithCursor,
        border_setting(),
        SecondaryWindowSettings::Default,
        MinimumUpdateIntervalSettings::Default,
        DirtyRegionSettings::Default,
        ColorFormat::Bgra8,
        flags,
    )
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
    gpu: GpuEncode,
}

struct Handler {
    flags: Flags,
    spare: Option<Vec<u8>>,
    /// Hardware encoder; None until the first frame, and for good once it fails (CPU takes over).
    encoder: Option<Encoder>,
    gpu_failed: bool,
    last_encoded: Option<Instant>,
    last_preview: Option<Instant>,
}

impl GraphicsCaptureApiHandler for Handler {
    type Flags = Flags;
    type Error = BoxError;

    fn new(context: Context<Self::Flags>) -> Result<Self, Self::Error> {
        Ok(Self {
            flags: context.flags,
            spare: None,
            encoder: None,
            gpu_failed: false,
            last_encoded: None,
            last_preview: None,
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
        let consumer_alive = if !self.gpu_failed && self.try_gpu(frame) {
            self.send_preview_if_due(frame)?
        } else {
            self.send_pixels(frame, false)?
        };
        if !consumer_alive {
            capture_control.stop();
        }
        Ok(())
    }
}

impl Handler {
    /// False once the GPU path has failed; from then on the CPU encodes.
    fn try_gpu(&mut self, frame: &mut CapturedFrame) -> bool {
        let Err(error) = self.encode_on_gpu(frame) else { return true };
        eprintln!("[capture] hardware encoder unavailable, encoding on the CPU: {error:#}");
        self.encoder = None;
        self.gpu_failed = true;
        false
    }

    /// Hands the frame to the GPU encoder, at most at the preset's frame rate.
    fn encode_on_gpu(&mut self, frame: &mut CapturedFrame) -> anyhow::Result<()> {
        let quality = *self.flags.gpu.shared.quality.lock().unwrap();
        let min_interval = Duration::from_secs(1) / quality.fps();
        if self.last_encoded.is_some_and(|at| at.elapsed() < min_interval) {
            return Ok(());
        }
        let source_size = (frame.width(), frame.height());
        let size = target_size(source_size.0, source_size.1, quality);
        if !self.encoder.as_ref().is_some_and(|encoder| encoder.matches(source_size, size, quality)) {
            self.encoder = None; // shut the old one down first
            let on_packet = self.flags.gpu.on_packet.clone();
            self.encoder = Some(Encoder::new(frame.device(), frame.device_context(), source_size, size, quality, on_packet)?);
        }
        let encoder = self.encoder.as_mut().expect("created above");
        let keyframe = self.flags.gpu.shared.keyframe_wanted.swap(false, Ordering::Relaxed);
        if encoder.encode(frame.device_context(), frame.as_raw_texture(), keyframe)? {
            self.last_encoded = Some(Instant::now());
        } else if keyframe {
            self.flags.gpu.shared.keyframe_wanted.store(true, Ordering::Relaxed); // dropped; ask again next frame
        }
        Ok(())
    }

    fn send_preview_if_due(&mut self, frame: &mut CapturedFrame) -> Result<bool, BoxError> {
        if self.last_preview.is_some_and(|at| at.elapsed() < PREVIEW_INTERVAL) {
            return Ok(true);
        }
        self.last_preview = Some(Instant::now());
        self.send_pixels(frame, true)
    }

    /// Copies the frame to the CPU for the software encoder, or for the preview only.
    /// Returns false once nobody consumes frames any more.
    fn send_pixels(&mut self, frame: &mut CapturedFrame, preview_only: bool) -> Result<bool, BoxError> {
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
            preview_only,
        };
        match self.flags.frames.try_send(frame) {
            Ok(()) => Ok(true),
            Err(TrySendError::Full(frame)) => {
                self.spare = Some(frame.data); // encoder busy: drop frame, keep buffer
                Ok(true)
            }
            Err(TrySendError::Disconnected(_)) => Ok(false),
        }
    }
}
