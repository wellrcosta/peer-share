//! Local share: capture -> scale -> H.264 encode once -> network (same packets for every viewer).

use std::sync::atomic::Ordering;
use std::sync::mpsc::{self, Receiver, Sender};
use std::sync::{Arc, Mutex};
use std::thread;
use std::time::{Duration, Instant};

use anyhow::Result;
use fast_image_resize::images::{Image, ImageRef};
use fast_image_resize::{FilterType, PixelType, ResizeAlg, ResizeOptions, Resizer};
use openh264::OpenH264API;
use openh264::encoder::{BitRate, Encoder, EncoderConfig, FrameRate, IntraFramePeriod, UsageType};
use openh264::formats::{BgraSliceU8, YUVBuffer};

use crate::adaptive::Health;
use crate::capture::{self, CaptureHandle, EncodedPacket, Frame, GpuEncode, Source};

type StartCapture = Box<dyn FnOnce(mpsc::SyncSender<Frame>, Receiver<Vec<u8>>, Box<dyn Fn(String) + Send>, GpuEncode) -> CaptureHandle>;
use crate::net::{NetCommand, NetHandle};
use crate::room::{DecodedFrame, Shared};

const STATS_WINDOW: Duration = Duration::from_secs(1);
/// The local preview fills the stage, so it needs some detail, but not the full frame rate.
const PREVIEW_INTERVAL: Duration = Duration::from_millis(100);
const PREVIEW_MAX_WIDTH: u32 = 1280;
/// Safety net so a viewer that missed every keyframe request still recovers.
pub(crate) const KEYFRAME_INTERVAL_SECS: u32 = 10;

#[derive(Clone, Copy, PartialEq, Eq, Debug, serde::Serialize, serde::Deserialize)]
// Software H.264 tops out around 1080p30 for scrolling text (~12 ms/frame);
// 1080p60 is meant for the Windows hardware encoder. 360p/480p are for bad connections.
pub enum Quality {
    Saver360,
    SaverMotion360,
    Saver480,
    SaverMotion480,
    Text720,
    Text1080,
    Motion720,
    Motion1080,
}

/// Label, max size, fps and bitrate of one preset.
struct Spec(&'static str, (u32, u32), u32, u32);

impl Quality {
    pub const ALL: [Quality; 8] = [
        Quality::Saver360,
        Quality::SaverMotion360,
        Quality::Saver480,
        Quality::SaverMotion480,
        Quality::Text720,
        Quality::Text1080,
        Quality::Motion720,
        Quality::Motion1080,
    ];

    fn spec(self) -> Spec {
        match self {
            Quality::Saver360 => Spec("360p 30fps · data saver", (640, 360), 30, 400_000),
            Quality::SaverMotion360 => Spec("360p 60fps · data saver", (640, 360), 60, 600_000),
            Quality::Saver480 => Spec("480p 30fps · data saver", (854, 480), 30, 700_000),
            Quality::SaverMotion480 => Spec("480p 60fps · data saver", (854, 480), 60, 1_000_000),
            Quality::Text720 => Spec("720p 30fps · text", (1280, 720), 30, 1_500_000),
            Quality::Text1080 => Spec("1080p 30fps · text", (1920, 1080), 30, 3_000_000),
            Quality::Motion720 => Spec("720p 60fps · motion", (1280, 720), 60, 4_000_000),
            Quality::Motion1080 => Spec("1080p 60fps · motion", (1920, 1080), 60, 8_000_000),
        }
    }

    pub fn label(self) -> &'static str {
        self.spec().0
    }

    /// The next preset down the automatic ladder: first fewer pixels, then fewer frames.
    pub(crate) fn lower(self) -> Option<Quality> {
        match self {
            Quality::Motion1080 => Some(Quality::Motion720),
            Quality::Motion720 | Quality::Text1080 => Some(Quality::Text720),
            Quality::Text720 | Quality::SaverMotion480 => Some(Quality::Saver480),
            Quality::Saver480 | Quality::SaverMotion360 => Some(Quality::Saver360),
            Quality::Saver360 => None,
        }
    }

    pub(crate) fn max_size(self) -> (u32, u32) {
        self.spec().1
    }

    pub(crate) fn fps(self) -> u32 {
        self.spec().2
    }

    pub(crate) fn bitrate_bps(self) -> u32 {
        self.spec().3
    }
}

#[derive(Default, Clone)]
pub struct SendStats {
    pub width: u32,
    pub height: u32,
    pub fps: f32,
    pub kbps: f32,
    pub prepare_ms: f32,
    pub encode_ms: f32,
    /// Encoded by the GPU (Windows) rather than by OpenH264 on the CPU.
    pub hardware: bool,
}

impl SendStats {
    /// Low fps because each frame takes longer than its time slot, not because the screen is still.
    pub(crate) fn struggling(&self, quality: Quality) -> bool {
        let target_fps = quality.fps() as f32;
        self.fps > 0.0 && self.fps < target_fps / 2.0 && self.prepare_ms + self.encode_ms > 1000.0 / target_fps
    }
}

/// A running share. Dropping it stops capture, which ends the encoder thread.
pub struct Share {
    _capture: CaptureHandle,
}

impl Share {
    /// `source` is None where the system shows its own picker (Linux).
    pub fn start(shared: Arc<Shared>, net: NetHandle, source: Option<Source>) -> Share {
        let start_capture = Box::new(|frames, recycled, on_error, gpu| capture::start(source, frames, recycled, on_error, gpu));
        Self::spawn(shared, net, start_capture, UsageType::ScreenContentRealTime)
    }

    /// Shares the default camera instead of a screen (always encoded on the CPU).
    pub fn start_camera(shared: Arc<Shared>, net: NetHandle) -> Share {
        let start_capture = Box::new(|frames, recycled, on_error, _gpu| capture::start_camera(frames, recycled, on_error));
        Self::spawn(shared, net, start_capture, UsageType::CameraVideoRealTime)
    }

    fn spawn(shared: Arc<Shared>, net: NetHandle, start_capture: StartCapture, usage: UsageType) -> Share {
        #[cfg(windows)]
        capture::raise_priority();
        // Capacity 1 + drop-when-full in capture = always encode the newest frame.
        let (frame_tx, frame_rx) = mpsc::sync_channel::<Frame>(1);
        let (recycle_tx, recycle_rx) = mpsc::channel::<Vec<u8>>();

        let error_shared = shared.clone();
        let gpu = GpuEncode {
            shared: shared.clone(),
            on_packet: Arc::new(gpu_packet_sink(shared.clone(), net.clone())),
        };
        let on_error = Box::new(move |error| error_shared.update(|view| view.status = error));
        let capture = start_capture(frame_tx, recycle_rx, on_error, gpu);

        thread::Builder::new()
            .name("encoder".into())
            .spawn(move || {
                let result = run_encoder(frame_rx, recycle_tx, &shared, &net, usage);
                net.send(NetCommand::SetSharing(false));
                shared.update(|view| {
                    view.sharing = false;
                    view.send_stats = SendStats::default();
                    view.self_preview = None;
                    if let Err(error) = result {
                        view.status = format!("Encoder error: {error:#}");
                    }
                });
            })
            .expect("failed to spawn encoder thread");

        Share { _capture: capture }
    }
}

struct EncoderState {
    encoder: Encoder,
    yuv: YUVBuffer,
    width: u32,
    height: u32,
    quality: Quality,
}

impl EncoderState {
    fn new(width: u32, height: u32, quality: Quality, usage: UsageType) -> Result<Self> {
        let config = EncoderConfig::new()
            .usage_type(usage)
            .bitrate(BitRate::from_bps(quality.bitrate_bps()))
            .max_frame_rate(FrameRate::from_hz(quality.fps() as f32))
            .intra_frame_period(IntraFramePeriod::from_num_frames(quality.fps() * KEYFRAME_INTERVAL_SECS))
            .skip_frames(true)
            // Unsupported for screen content; disabling avoids an encoder warning per init.
            .adaptive_quantization(false)
            .background_detection(false);
        Ok(Self {
            encoder: Encoder::with_api_config(OpenH264API::from_source(), config)?,
            yuv: YUVBuffer::new(width as usize, height as usize),
            width,
            height,
            quality,
        })
    }

    fn matches(&self, width: u32, height: u32, quality: Quality) -> bool {
        self.width == width && self.height == height && self.quality == quality
    }
}

#[derive(Default)]
struct StatsWindow {
    started: Option<Instant>,
    frames: u32,
    bytes: usize,
    prepare: Duration,
    encode: Duration,
}

impl StatsWindow {
    fn record(&mut self, bytes: usize, prepare: Duration, encode: Duration) {
        self.started.get_or_insert_with(Instant::now);
        self.frames += 1;
        self.bytes += bytes;
        self.prepare += prepare;
        self.encode += encode;
    }

    /// Returns finished stats once per window.
    fn take_if_due(&mut self, width: u32, height: u32) -> Option<SendStats> {
        let elapsed = self.started?.elapsed();
        if elapsed < STATS_WINDOW || self.frames == 0 {
            return None;
        }
        let secs = elapsed.as_secs_f32();
        let frames = self.frames as f32;
        let stats = SendStats {
            width,
            height,
            fps: frames / secs,
            kbps: self.bytes as f32 * 8.0 / 1000.0 / secs,
            prepare_ms: self.prepare.as_secs_f32() * 1000.0 / frames,
            encode_ms: self.encode.as_secs_f32() * 1000.0 / frames,
            hardware: false,
        };
        *self = Self::default();
        Some(stats)
    }
}

fn run_encoder(frames: Receiver<Frame>, recycle: Sender<Vec<u8>>, shared: &Shared, net: &NetHandle, usage: UsageType) -> Result<()> {
    let mut encoder: Option<EncoderState> = None;
    let mut resizer = Resizer::new();
    let mut scaled = Vec::new();
    let mut last_encoded: Option<Instant> = None;
    let mut stats = StatsWindow::default();
    let mut last_preview: Option<Instant> = None;

    for frame in frames {
        if frame.preview_only {
            if last_preview.is_none_or(|at| at.elapsed() >= PREVIEW_INTERVAL) {
                last_preview = Some(Instant::now());
                let preview = thumbnail(&mut resizer, &frame.data, frame.width, frame.height)?;
                shared.update(|view| view.self_preview = Some(preview));
            }
            let _ = recycle.send(frame.data);
            continue;
        }
        let quality = *shared.quality.lock().unwrap();
        let min_interval = Duration::from_secs(1) / quality.fps();
        if last_encoded.is_some_and(|at| at.elapsed() < min_interval) {
            let _ = recycle.send(frame.data);
            continue;
        }
        last_encoded = Some(Instant::now());

        let prepare_start = Instant::now();
        let (width, height) = target_size(frame.width, frame.height, quality);
        let pixels = scale_frame(&mut resizer, &frame, width, height, &mut scaled)?;
        // Always made, so ticking Preview shows the screen at once even when nothing on it moves
        // (Linux sends no frames for an unchanged screen).
        if last_preview.is_none_or(|at| at.elapsed() >= PREVIEW_INTERVAL) {
            last_preview = Some(Instant::now());
            let preview = thumbnail(&mut resizer, pixels, width, height)?;
            shared.update(|view| view.self_preview = Some(preview));
        }

        if !encoder.as_ref().is_some_and(|e| e.matches(width, height, quality)) {
            encoder = Some(EncoderState::new(width, height, quality, usage)?);
        }
        let state = encoder.as_mut().expect("encoder initialized above");
        state.yuv.read_bgra8(BgraSliceU8::new(pixels, (width as usize, height as usize)));
        let _ = recycle.send(frame.data);
        let prepare_time = prepare_start.elapsed();

        if shared.keyframe_wanted.swap(false, Ordering::Relaxed) {
            state.encoder.force_intra_frame();
        }
        let encode_start = Instant::now();
        let packet = state.encoder.encode(&state.yuv)?.to_vec();
        let encode_time = encode_start.elapsed();
        if packet.is_empty() {
            continue; // rate control skipped this frame
        }

        publish(packet, (width, height), (prepare_time, encode_time), &mut stats, shared, net, false);
    }
    Ok(())
}

/// Sends one encoded packet to every viewer and refreshes the send stats once per window.
fn publish(
    packet: Vec<u8>,
    (width, height): (u32, u32),
    (prepare_time, encode_time): (Duration, Duration),
    stats: &mut StatsWindow,
    shared: &Shared,
    net: &NetHandle,
    hardware: bool,
) {
    stats.record(packet.len(), prepare_time, encode_time);
    net.send(NetCommand::Video(packet.into()));
    if let Some(window) = stats.take_if_due(width, height) {
        adapt_quality(&window, shared);
        shared.update(|view| {
            view.send_stats = SendStats { hardware, ..window };
            view.status.clear();
        });
    }
}

/// Once per stats window: lets the adapter lower or raise the quality the encoders use.
fn adapt_quality(window: &SendStats, shared: &Shared) {
    let mut quality = shared.quality.lock().unwrap();
    let health = Health {
        encoder_struggling: window.struggling(*quality),
        viewer_loss: *shared.viewer_loss.lock().unwrap(),
    };
    if let Some(adapted) = shared.adapter.lock().unwrap().tick(&health) {
        *quality = adapted;
    }
}

/// Where packets from the GPU encoder go (called on the encoder's own thread).
fn gpu_packet_sink(shared: Arc<Shared>, net: NetHandle) -> impl Fn(EncodedPacket) + Send + Sync {
    let stats = Mutex::new(StatsWindow::default());
    move |packet| {
        let size = (packet.width, packet.height);
        let times = (Duration::ZERO, packet.encode_time);
        publish(packet.data, size, times, &mut stats.lock().unwrap(), &shared, &net, true);
    }
}

/// Fits the source inside the preset's box, keeping aspect ratio, never upscaling.
/// H.264 with 4:2:0 chroma needs even dimensions.
pub(crate) fn target_size(width: u32, height: u32, quality: Quality) -> (u32, u32) {
    let (max_width, max_height) = quality.max_size();
    let scale = f64::min(1.0, f64::min(max_width as f64 / width as f64, max_height as f64 / height as f64));
    let even = |value: f64| ((value as u32) & !1).max(2);
    (even(width as f64 * scale), even(height as f64 * scale))
}

/// Returns the pixels to encode: the frame itself when no scaling is needed, `scaled` otherwise.
/// Shrinks BGRA pixels into an RGBA thumbnail for the local preview.
fn thumbnail(resizer: &mut Resizer, pixels: &[u8], width: u32, height: u32) -> Result<DecodedFrame> {
    let (thumb_width, thumb_height) = if width <= PREVIEW_MAX_WIDTH {
        (width, height)
    } else {
        (PREVIEW_MAX_WIDTH, (height * PREVIEW_MAX_WIDTH / width).max(1))
    };
    let source = ImageRef::new(width, height, pixels, PixelType::U8x4)?;
    let mut rgba = vec![0; thumb_width as usize * thumb_height as usize * 4];
    let mut target = Image::from_slice_u8(thumb_width, thumb_height, &mut rgba, PixelType::U8x4)?;
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    resizer.resize(&source, &mut target, &options)?;
    for pixel in rgba.chunks_exact_mut(4) {
        pixel.swap(0, 2); // BGRA -> RGBA
        pixel[3] = 255; // captured alpha is undefined (BGRx)
    }
    Ok(DecodedFrame {
        width: thumb_width as usize,
        height: thumb_height as usize,
        rgba,
    })
}

fn scale_frame<'a>(
    resizer: &mut Resizer,
    frame: &'a Frame,
    width: u32,
    height: u32,
    scaled: &'a mut Vec<u8>,
) -> Result<&'a [u8]> {
    if frame.width == width && frame.height == height {
        return Ok(&frame.data);
    }
    let source = ImageRef::new(frame.width, frame.height, &frame.data, PixelType::U8x4)?;
    scaled.resize(width as usize * height as usize * 4, 0);
    let mut target = Image::from_slice_u8(width, height, scaled, PixelType::U8x4)?;
    let options = ResizeOptions::new().resize_alg(ResizeAlg::Convolution(FilterType::Bilinear));
    resizer.resize(&source, &mut target, &options)?;
    Ok(scaled)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn target_size_fits_box_keeps_aspect_and_is_even() {
        assert_eq!(target_size(2560, 1440, Quality::Text1080), (1920, 1080));
        assert_eq!(target_size(2560, 1600, Quality::Text1080), (1728, 1080));
        assert_eq!(target_size(1366, 768, Quality::Text1080), (1366, 768)); // no upscale
        assert_eq!(target_size(1365, 767, Quality::Text1080), (1364, 766)); // even
        assert_eq!(target_size(3840, 2160, Quality::Text720), (1280, 720));
    }

    #[test]
    fn struggling_needs_low_fps_and_slow_frames() {
        let stats = |fps, encode_ms| SendStats { fps, encode_ms, ..Default::default() };
        assert!(stats(4.0, 130.0).struggling(Quality::Text1080));
        assert!(!stats(4.0, 5.0).struggling(Quality::Text1080)); // still screen
        assert!(!stats(29.0, 30.0).struggling(Quality::Text1080));
        assert!(!stats(0.0, 0.0).struggling(Quality::Text1080));
    }
}
