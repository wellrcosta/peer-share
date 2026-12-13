//! Camera capture on Windows through Media Foundation's source reader, which also decodes MJPEG
//! and converts every camera format to 32-bit BGR for us. Frames go to the CPU encoder.

use std::sync::Arc;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::mpsc::{Receiver, SyncSender, TrySendError};
use std::thread;

use anyhow::{Context as _, Result, anyhow};
use windows::Win32::Media::MediaFoundation::*;
use windows::Win32::System::Com::{COINIT_MULTITHREADED, CoInitializeEx, CoTaskMemFree};
use windows::core::Interface;

use super::Frame;
use super::windows::CaptureHandle;

const BYTES_PER_PIXEL: usize = 4;
/// Largest camera mode picked: HD is plenty for a face and keeps CPU encoding cheap.
const MAX_WIDTH: u32 = 1280;
/// Modes slower than this look choppy; cameras often offer big modes only at 5-10 fps.
const MIN_FPS: f64 = 24.0;

/// Streams the first camera until the handle is dropped. Frames are dropped (not queued) when
/// the consumer is busy, to keep latency low.
pub fn start_camera(
    frames: SyncSender<Frame>,
    recycled: Receiver<Vec<u8>>,
    on_error: impl Fn(String) + Send + 'static,
) -> CaptureHandle {
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    thread::Builder::new()
        .name("camera".into())
        .spawn(move || {
            if let Err(error) = run(&frames, &recycled, &thread_stop) {
                on_error(format!("Camera: {error:#}"));
            }
        })
        .expect("failed to spawn camera thread");
    CaptureHandle { stop }
}

fn run(frames: &SyncSender<Frame>, recycled: &Receiver<Vec<u8>>, stop: &AtomicBool) -> Result<()> {
    unsafe {
        let _ = CoInitializeEx(None, COINIT_MULTITHREADED);
        MFStartup(MF_VERSION, MFSTARTUP_LITE).context("MFStartup")?;
    }
    let result = first_camera().and_then(|source| {
        let result = open_reader(&source).and_then(|reader| read_frames(&reader, frames, recycled, stop));
        let _ = unsafe { source.Shutdown() }; // turns the camera (and its light) off
        result
    });
    let _ = unsafe { MFShutdown() };
    result
}

fn first_camera() -> Result<IMFMediaSource> {
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(|| anyhow!("no MF attributes"))?;
        attributes.SetGUID(&MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE, &MF_DEVSOURCE_ATTRIBUTE_SOURCE_TYPE_VIDCAP_GUID)?;
        let mut list: *mut Option<IMFActivate> = std::ptr::null_mut();
        let mut count = 0;
        MFEnumDeviceSources(&attributes, &mut list, &mut count).context("listing cameras failed")?;
        if list.is_null() {
            return Err(anyhow!("No camera found"));
        }
        let devices: Vec<Option<IMFActivate>> = std::slice::from_raw_parts_mut(list, count as usize).iter_mut().map(Option::take).collect();
        CoTaskMemFree(Some(list as *const _));
        devices
            .into_iter()
            .flatten()
            .find_map(|device| device.ActivateObject::<IMFMediaSource>().ok())
            .ok_or_else(|| anyhow!("No camera found (or it is in use by another app)"))
    }
}

/// A reader of the camera's best mode, converted to RGB32 (BGRx in memory).
fn open_reader(source: &IMFMediaSource) -> Result<IMFSourceReader> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    unsafe {
        let mut attributes = None;
        MFCreateAttributes(&mut attributes, 1)?;
        let attributes = attributes.ok_or_else(|| anyhow!("no MF attributes"))?;
        attributes.SetUINT32(&MF_SOURCE_READER_ENABLE_ADVANCED_VIDEO_PROCESSING, 1)?;
        let reader = MFCreateSourceReaderFromMediaSource(source, &attributes).context("opening the camera failed")?;
        if let Some(native) = best_native_type(&reader, stream) {
            let _ = reader.SetCurrentMediaType(stream, None, &native); // else the camera's default mode
        }
        let output = MFCreateMediaType()?;
        output.SetGUID(&MF_MT_MAJOR_TYPE, &MFMediaType_Video)?;
        output.SetGUID(&MF_MT_SUBTYPE, &MFVideoFormat_RGB32)?;
        reader.SetCurrentMediaType(stream, None, &output).context("camera cannot give RGB32")?;
        Ok(reader)
    }
}

/// The largest mode up to MAX_WIDTH that runs at MIN_FPS or more; the faster one on a tie.
fn best_native_type(reader: &IMFSourceReader, stream: u32) -> Option<IMFMediaType> {
    let modes = (0..).map_while(|index| unsafe { reader.GetNativeMediaType(stream, index).ok() });
    modes
        .filter_map(|mode| {
            let (width, height) = split(unsafe { mode.GetUINT64(&MF_MT_FRAME_SIZE) }.ok()?);
            let (numerator, denominator) = split(unsafe { mode.GetUINT64(&MF_MT_FRAME_RATE) }.ok()?);
            let fps = f64::from(numerator) / f64::from(denominator.max(1));
            (width <= MAX_WIDTH && fps >= MIN_FPS).then_some(((width * height, numerator / denominator.max(1)), mode))
        })
        .max_by_key(|(score, _)| *score)
        .map(|(_, mode)| mode)
}

/// Media Foundation packs two u32 into one u64 (width and height, numerator and denominator).
fn split(packed: u64) -> (u32, u32) {
    ((packed >> 32) as u32, packed as u32)
}

fn frame_size(reader: &IMFSourceReader, stream: u32) -> Result<(u32, u32)> {
    let current = unsafe { reader.GetCurrentMediaType(stream)? };
    Ok(split(unsafe { current.GetUINT64(&MF_MT_FRAME_SIZE)? }))
}

fn read_frames(reader: &IMFSourceReader, frames: &SyncSender<Frame>, recycled: &Receiver<Vec<u8>>, stop: &AtomicBool) -> Result<()> {
    let stream = MF_SOURCE_READER_FIRST_VIDEO_STREAM.0 as u32;
    let (mut width, mut height) = frame_size(reader, stream)?;
    let mut spare = None;
    while !stop.load(Ordering::Relaxed) {
        let mut flags = 0u32;
        let mut sample = None;
        unsafe { reader.ReadSample(stream, 0, None, Some(&mut flags), None, Some(&mut sample)) }.context("reading the camera failed")?;
        if flags & MF_SOURCE_READERF_ENDOFSTREAM.0 as u32 != 0 {
            return Err(anyhow!("the camera stopped"));
        }
        if flags & MF_SOURCE_READERF_CURRENTMEDIATYPECHANGED.0 as u32 != 0 {
            (width, height) = frame_size(reader, stream)?;
        }
        let Some(sample) = sample else { continue }; // a gap in the stream
        let mut data = spare.take().or_else(|| recycled.try_recv().ok()).unwrap_or_default();
        copy_bgrx(&sample, width, height, &mut data)?;
        match frames.try_send(Frame { width, height, data, preview_only: false }) {
            Ok(()) => {}
            Err(TrySendError::Full(frame)) => spare = Some(frame.data), // encoder busy: drop frame, keep buffer
            Err(TrySendError::Disconnected(_)) => return Ok(()),
        }
    }
    Ok(())
}

/// Copies the sample into tightly packed top-down rows.
fn copy_bgrx(sample: &IMFSample, width: u32, height: u32, out: &mut Vec<u8>) -> Result<()> {
    let row_bytes = width as usize * BYTES_PER_PIXEL;
    out.clear();
    out.reserve(row_bytes * height as usize);
    let buffer = unsafe { sample.ConvertToContiguousBuffer()? };
    // A 2D buffer knows its pitch, negative for bottom-up images.
    if let Ok(buffer) = buffer.cast::<IMF2DBuffer>() {
        let mut first_row = std::ptr::null_mut();
        let mut pitch = 0i32;
        unsafe {
            buffer.Lock2D(&mut first_row, &mut pitch)?;
            for row in 0..height as isize {
                let start = first_row.offset(row * pitch as isize);
                out.extend_from_slice(std::slice::from_raw_parts(start, row_bytes));
            }
            buffer.Unlock2D()?;
        }
        return Ok(());
    }
    let mut data = std::ptr::null_mut();
    let mut length = 0u32;
    unsafe {
        buffer.Lock(&mut data, None, Some(&mut length))?;
        let bytes = std::slice::from_raw_parts(data, length as usize);
        let needed = row_bytes * height as usize;
        if bytes.len() >= needed {
            out.extend_from_slice(&bytes[..needed]);
        }
        buffer.Unlock()?;
        if bytes.len() < needed {
            return Err(anyhow!("camera frame smaller than {width}x{height}"));
        }
    }
    Ok(())
}
