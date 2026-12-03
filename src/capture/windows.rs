//! Screen capture on Windows through Windows Graphics Capture, of a screen or window from our own list.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;

use windows_capture::capture::{Context, GraphicsCaptureApiHandler};
use windows_capture::frame::Frame as CapturedFrame;
use windows_capture::graphics_capture_api::{GraphicsCaptureApi, InternalCaptureControl};
use windows_capture::monitor::Monitor;
use windows_capture::settings::{
    ColorFormat, CursorCaptureSettings, DirtyRegionSettings, DrawBorderSettings, GraphicsCaptureItemType,
    MinimumUpdateIntervalSettings, SecondaryWindowSettings, Settings,
};
use windows_capture::window::Window;

use super::{Frame, Source};

const BYTES_PER_PIXEL: usize = 4;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// Stops the capture when dropped.
pub struct CaptureHandle {
    stop: Arc<AtomicBool>,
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
